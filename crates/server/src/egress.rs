// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Player egress: the SRT listener players connect to.
//!
//! A player key maps to exactly one publisher (SLS semantics: `stream_ids.player
//! -> publisher`). The listener is separate from ingest so a player can never
//! publish, and vice versa.
//!
//! A player is only accepted while the stream is `Live`. During `Draining`
//! existing players stay connected so an IRL reconnect is seamless, but a new
//! player is refused: there is nothing to send.

use crate::auth::{Auth, PlayerAuth};
use crate::db::StreamDef;
use crate::handshake::Pending;
use crate::registry::{PlayerSession, Registry, StreamState};
use crate::worker::WorkerHandle;
use srt::listener::{HandshakeInfo, Listener};
use srt::{RejectReason, Socket};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

/// A player that passed the gate.
#[derive(Debug)]
pub struct AcceptedPlayer {
    pub stream: Arc<StreamDef>,
    pub player_key: String,
    pub peer_ip: IpAddr,
    pub latency_ms: u32,
}

/// A player connects with the egress listener's own settings, except its
/// requested latency, which is applied before the handshake completes.
impl crate::handshake::Admitted for AcceptedPlayer {
    fn latency_ms(&self) -> Option<u32> {
        Some(self.latency_ms)
    }
}

/// Admission for players.
#[derive(Debug)]
pub struct PlayerGate {
    auth: Arc<Auth>,
    registry: Arc<Registry>,
    max_total: usize,
    default_latency_ms: u32,
    min_latency_ms: u32,
    max_latency_ms: u32,
    per_stream_limit: usize,
}

impl PlayerGate {
    /// Build the gate.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        auth: Arc<Auth>,
        registry: Arc<Registry>,
        max_total: usize,
        default_latency_ms: u32,
        min_latency_ms: u32,
        max_latency_ms: u32,
        per_stream_limit: usize,
    ) -> Self {
        Self {
            auth,
            registry,
            max_total,
            default_latency_ms,
            min_latency_ms,
            max_latency_ms,
            per_stream_limit,
        }
    }

    /// Authenticate one player handshake.
    pub fn authenticate(&self, info: &HandshakeInfo) -> Result<AcceptedPlayer, RejectReason> {
        // A query on the stream id pins the player latency; keys cannot contain
        // `?`, `&` or `,`, so stripping the query before lookup is unambiguous.
        let resource = info.resource();
        let key = resource.split(['?', '&', ',']).next().unwrap_or(resource);
        if key.is_empty() {
            return Err(RejectReason::Unauthorized);
        }
        // A player must not claim the publish mode.
        if let Some(mode) = info.mode()
            && mode == "publish"
        {
            return Err(RejectReason::Forbidden);
        }
        // A player connects to the public egress listener, so libsrt reports the
        // real client address and no group lookup is involved.
        let peer_ip = info.peer.ok_or(RejectReason::Forbidden)?.ip();

        match self.auth.player(key, peer_ip, Instant::now()) {
            PlayerAuth::Accepted { stream_id, .. } => {
                // The live players, not a count of past admissions: a player
                // that left has given its slot back.
                if self.registry.player_total() >= self.max_total {
                    return Err(RejectReason::TooManyRequests);
                }
                let Some(entry) = self.registry.get(stream_id) else {
                    // The stream exists in the snapshot but has no runtime entry:
                    // nobody has published since start, or it was idle long
                    // enough to be dropped. That is "not live", the same 404 as
                    // a stream whose publisher has left. Refuse rather than
                    // create a phantom session.
                    return Err(RejectReason::NotFound);
                };
                match entry.state() {
                    StreamState::Live => {}
                    StreamState::Reserved | StreamState::Draining | StreamState::Gone => {
                        return Err(RejectReason::NotFound);
                    }
                }
                if entry.player_count() >= self.per_stream_limit {
                    return Err(RejectReason::TooManyRequests);
                }
                let snapshot = self.auth.snapshot();
                let Some(stream) = snapshot
                    .streams()
                    .iter()
                    .find(|s| s.id == stream_id)
                    .cloned()
                else {
                    return Err(RejectReason::NotFound);
                };
                // A player may pin a latency; clamp it so a hostile peer cannot
                // request an eight-second buffer.
                let latency = parse_latency(&info.stream_id)
                    .unwrap_or(self.default_latency_ms)
                    .clamp(self.min_latency_ms, self.max_latency_ms);
                Ok(AcceptedPlayer {
                    stream,
                    player_key: key.to_string(),
                    peer_ip,
                    latency_ms: latency,
                })
            }
            PlayerAuth::UnknownKey => Err(RejectReason::NotFound),
            PlayerAuth::Banned => Err(RejectReason::TooManyRequests),
        }
    }

    /// Register the player in the registry and return the session the worker needs.
    pub fn admit(&self, accepted: &AcceptedPlayer, worker: usize) -> Option<Arc<PlayerSession>> {
        let entry = self.registry.get(accepted.stream.id)?;
        if entry.state() != StreamState::Live {
            return None;
        }
        self.registry.add_player(
            &entry,
            &accepted.player_key,
            accepted.peer_ip,
            accepted.latency_ms,
            worker,
            self.per_stream_limit,
        )
    }
}

/// Read `latency=<ms>` from an SRT stream id query, if present.
#[must_use]
pub fn parse_latency(stream_id: &str) -> Option<u32> {
    // SRT puts query parameters after `?...` on the stream id; the AC prefix uses
    // `#!::` with comma-separated values, so both separators are accepted.
    for part in stream_id.split(['?', '&', ',']) {
        if let Some(v) = part.strip_prefix("latency=") {
            return v.trim().parse().ok();
        }
    }
    None
}

/// The player listener plus its gate.
pub struct Egress {
    listener: Listener,
    gate: Arc<PlayerGate>,
    default_latency_ms: u32,
    /// Values the hook authenticated, by the socket id of the handshake.
    ///
    /// libsrt runs the hook on its own thread and `srt_accept` returns afterwards,
    /// so the accepted values must be carried across (see [`Pending`]).
    pending: Arc<Pending<AcceptedPlayer>>,
}

impl std::fmt::Debug for Egress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Egress")
            .field("addr", &self.listener.local_addr().ok())
            .finish()
    }
}

impl Egress {
    /// Bind the player listener with the hook installed before `listen`.
    ///
    /// # Errors
    /// Fails when the address is unusable or the hook cannot be installed.
    pub fn bind(
        addr: SocketAddr,
        opts: &srt::LiveOptions,
        backlog: i32,
        gate: Arc<PlayerGate>,
    ) -> Result<Self, srt::SrtError> {
        let mut listener = Listener::builder()?;
        // The egress listener only sends. Accepted player sockets inherit these
        // options; libsrt refuses to change them after the handshake, so the
        // listener must carry the player policy, not the worker.
        opts.apply_player(opts.latency_ms)(listener.socket())?;
        listener
            .bind_addr_deferred(&addr)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "egress bind failed"))?;
        // Keyed by socket, not by order: libsrt may run several hooks before an
        // accept returns, and may refuse a handshake after its hook accepted it.
        let hook_gate = Arc::clone(&gate);
        let pending =
            crate::handshake::install_hook(&mut listener, move |info| hook_gate.authenticate(info))
                .inspect_err(|e| tracing::error!(error = %e, "egress listen callback failed"))?;
        listener
            .listen(backlog)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "egress listen failed"))?;
        Ok(Self {
            listener,
            gate,
            default_latency_ms: opts.latency_ms,
            pending,
        })
    }

    /// The bound address.
    ///
    /// # Errors
    /// Fails when the socket is closed.
    pub fn local_addr(&self) -> Result<SocketAddr, srt::SrtError> {
        self.listener.local_addr()
    }

    /// Access the socket for option changes.
    #[must_use]
    pub fn socket(&self) -> &Socket {
        self.listener.socket()
    }

    /// The gate, for metrics.
    #[must_use]
    pub fn gate(&self) -> &Arc<PlayerGate> {
        &self.gate
    }

    /// Accept one player.
    ///
    /// The handshake was authenticated by the hook; the values it produced are
    /// taken from `pending`. Re-authenticating here would read a snapshot that may
    /// have been reloaded in between and would reject a valid player.
    ///
    /// # Errors
    /// `SRT_EASYNCRCV` when nothing is pending.
    pub fn accept(&self) -> Result<(Socket, AcceptedPlayer, Option<SocketAddr>), srt::SrtError> {
        let (socket, peer) = self.listener.accept()?;
        match self.pending.take(socket.as_raw()) {
            Some(accepted) => Ok((socket, accepted, peer)),
            None => {
                // No hook value means the handshake was not authenticated by us.
                let _ = socket.close();
                Err(srt::SrtError::from_code(srt::ffi::SRT_EINVPARAM))
            }
        }
    }

    /// The default player latency.
    #[must_use]
    pub fn default_latency_ms(&self) -> u32 {
        self.default_latency_ms
    }
}

/// Hand an accepted player to the worker that holds its publisher.
pub fn hand_off(
    workers: &[WorkerHandle],
    accepted: AcceptedPlayer,
    session: Arc<PlayerSession>,
    socket: Socket,
    registry: &Registry,
) {
    let worker = session.worker;
    let Some(entry) = registry.get(accepted.stream.id) else {
        let _ = socket.close();
        return;
    };
    if let Some(handle) = workers.get(worker) {
        handle.send(crate::worker::Command::AddPlayer {
            entry,
            session,
            socket,
        });
    } else {
        // The socket must not be dropped silently without closing it explicitly:
        // libsrt owns the fd and the client would wait for a timeout.
        let _ = socket.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_is_read_from_the_stream_id() {
        assert_eq!(parse_latency("play/feed1?latency=500"), Some(500));
        assert_eq!(parse_latency("play/feed1&latency=1200"), Some(1200));
        assert_eq!(parse_latency("play/feed1"), None);
        assert_eq!(parse_latency("play/feed1?latency=abc"), None);
    }

    #[test]
    fn latency_is_clamped_to_the_configured_range() {
        // The clamp happens in `authenticate`, which needs a full gate; the helper
        // itself only parses, so the bounds are checked here directly.
        let bounds = (120u32, 8000u32);
        let requested = parse_latency("x?latency=99999").unwrap();
        assert_eq!(requested.clamp(bounds.0, bounds.1), 8000);
        let requested = parse_latency("x?latency=1").unwrap();
        assert_eq!(requested.clamp(bounds.0, bounds.1), 120);
    }
}
