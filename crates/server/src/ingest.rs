// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Publisher ingest: the SRT listener and its pre-accept authentication.
//!
//! The listen callback runs on a libsrt thread and must be fast. It reads the
//! `ArcSwap` auth snapshot, asks the registry about a takeover and either accepts
//! or rejects with an SRT rejection reason and an HTTP-like status. Nothing here
//! touches the database or a lock that the API could hold for long.
//!
//! The stream lookup is an O(n) scan over the snapshot's stream list. At the
//! documented scale (hundreds of streams) that is a few microseconds; a hash map
//! would add an allocation per snapshot rebuild for no measurable gain.

use crate::auth::{Auth, PublisherAuth};
use crate::db::StreamDef;
use crate::registry::{PublisherSession, Registry, Takeover};
use crate::srtla_glue::RealPeer;
use crate::stats::StreamCounters;
use crate::worker::WorkerHandle;
use srt::listener::{Decision, HandshakeInfo, Listener};
use srt::{RejectReason, Socket};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// Result of authenticating one publisher handshake.
#[derive(Debug)]
pub struct AcceptedPublisher {
    pub stream: StreamDef,
    pub peer_ip: IpAddr,
    pub takeover: bool,
    pub passphrase: Option<String>,
    pub display_key: String,
    /// `SRTO_RCVLATENCY` negotiated on the accepted socket, in milliseconds.
    /// `None` when it could not be read; the stats then use the configured value.
    pub negotiated_latency_ms: Option<u32>,
}

/// Which listener a gate protects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateKind {
    /// The public ingest listener. libsrt reports the real client address, so the
    /// address is used as-is.
    Public,
    /// The internal SRTLA listener, bound to loopback. The peer must be a known
    /// SRTLA group port; the uplink address is resolved from the group map.
    Internal,
}

/// Decides whether a publisher handshake may proceed.
#[derive(Debug)]
pub struct PublisherGate {
    auth: Arc<Auth>,
    registry: Arc<Registry>,
    real_peer: Arc<RealPeer>,
    kind: GateKind,
    /// Set for the internal gate: where to record the group-to-stream binding so
    /// `stats.v1` can attribute links to a stream.
    srtla_status: Option<Arc<crate::srtla_glue::SrtlaStatus>>,
    /// Accepted count, for the stream limit.
    accepted: AtomicU64,
    max_streams: usize,
}

impl PublisherGate {
    #[must_use]
    pub fn new(
        auth: Arc<Auth>,
        registry: Arc<Registry>,
        real_peer: Arc<RealPeer>,
        kind: GateKind,
        max_streams: usize,
    ) -> Self {
        Self {
            auth,
            registry,
            real_peer,
            kind,
            srtla_status: None,
            accepted: AtomicU64::new(0),
            max_streams,
        }
    }

    /// Attach the SRTLA status sink, so a group's links can be attributed to the
    /// stream it carries. Only the internal gate uses it.
    #[must_use]
    pub fn with_srtla_status(mut self, status: Arc<crate::srtla_glue::SrtlaStatus>) -> Self {
        self.srtla_status = Some(status);
        self
    }

    /// Authenticate one handshake.
    ///
    /// For an internal (SRTLA) listener the peer address that libsrt reports is
    /// loopback; `real_peer` maps it back to the group's uplink addresses so the
    /// ban list and the takeover check see the real client.
    pub fn authenticate(&self, info: &HandshakeInfo) -> Result<AcceptedPublisher, RejectReason> {
        let resource = info.resource();
        if resource.is_empty() {
            return Err(RejectReason::Unauthorized);
        }
        // SRT access control uses `m=publish` for a publisher. A player must not
        // be able to open the ingest port.
        if let Some(mode) = info.mode()
            && mode != "publish"
            && !mode.is_empty()
        {
            return Err(RejectReason::Forbidden);
        }

        let peer = info.peer.ok_or(RejectReason::Forbidden)?;
        let (peer_ip, via_srtla) = match self.kind {
            GateKind::Public => (peer.ip(), false),
            GateKind::Internal => {
                // The internal listener is loopback-only; anything else reaching
                // it would mean a misconfiguration, and is refused.
                if !peer.ip().is_loopback() {
                    return Err(RejectReason::Forbidden);
                }
                match self.real_peer.primary(peer) {
                    Some(ip) => (ip, true),
                    // A loopback peer with no group is a local process abusing the
                    // internal port, not an SRTLA publisher.
                    None => return Err(RejectReason::Forbidden),
                }
            }
        };

        match self.auth.publisher(resource, peer_ip, Instant::now()) {
            PublisherAuth::Accepted {
                stream_id,
                publisher_key,
                takeover,
                passphrase,
            } => {
                if self.accepted.load(std::sync::atomic::Ordering::Relaxed) as usize
                    >= self.max_streams
                {
                    return Err(RejectReason::TooManyRequests);
                }
                // Re-check against the registry: the snapshot may be older than the
                // registry state, and a conflict must not be resolved by luck.
                let entry = self.registry.entry(stream_id, &publisher_key);
                match self.registry.takeover(&entry, peer_ip, i32::from(takeover)) {
                    Takeover::Conflict => Err(RejectReason::Conflict),
                    Takeover::Free | Takeover::Replace => {
                        let snapshot = self.auth.snapshot();
                        let stream = snapshot
                            .stream_by_publisher(&publisher_key)
                            .cloned()
                            .ok_or(RejectReason::NotFound)?;
                        // Bind the group's port to the stream so `stats.v1` can
                        // report its links. Only the internal gate reaches here with
                        // `via_srtla`, and only then is the port meaningful.
                        if via_srtla && let Some(status) = &self.srtla_status {
                            status.bind_stream(peer.port(), stream.id);
                        }
                        Ok(AcceptedPublisher {
                            stream,
                            peer_ip,
                            takeover: matches!(
                                self.registry.takeover(&entry, peer_ip, i32::from(takeover)),
                                Takeover::Replace
                            ),
                            passphrase,
                            display_key: if via_srtla {
                                format!("srtla:{publisher_key}")
                            } else {
                                publisher_key
                            },
                            negotiated_latency_ms: None,
                        })
                    }
                }
            }
            PublisherAuth::UnknownKey => Err(RejectReason::Forbidden),
            PublisherAuth::Inactive => Err(RejectReason::Forbidden),
            PublisherAuth::Conflict => Err(RejectReason::Conflict),
            PublisherAuth::Banned => Err(RejectReason::TooManyRequests),
            PublisherAuth::PassphraseUnavailable => Err(RejectReason::Unavailable),
        }
    }

    /// Release one of the accepted slots.
    ///
    /// Saturating: a connection rejected after accept may already have been
    /// counted out, and wrapping to `u64::MAX` would refuse every publisher.
    pub fn release(&self) {
        // A compare-exchange loop instead of `fetch_update`: that helper is
        // deprecated on new toolchains and its replacement is younger than the
        // declared MSRV.
        let mut current = self.accepted.load(std::sync::atomic::Ordering::Relaxed);
        while current > 0 {
            match self.accepted.compare_exchange_weak(
                current,
                current - 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Current accepted count.
    #[must_use]
    pub fn in_flight(&self) -> u64 {
        self.accepted.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A bound publisher listener plus the gate that guards it.
pub struct Ingest {
    listener: Listener,
    gate: Arc<PublisherGate>,
    /// Reject a publisher whose negotiated latency is above this; 0 = no limit.
    max_latency_ms: u32,
    /// Set when the last handshake succeeded; the accept loop reads it.
    last: Arc<parking_lot::Mutex<std::collections::VecDeque<AcceptedPublisher>>>,
}

impl std::fmt::Debug for Ingest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ingest")
            .field("addr", &self.listener.local_addr().ok())
            .finish()
    }
}

impl Ingest {
    /// Bind the publisher listener and install the hook.
    ///
    /// # Errors
    /// Fails when the address is unusable or the hook cannot be installed.
    pub fn bind(
        addr: SocketAddr,
        opts: &srt::LiveOptions,
        backlog: i32,
        gate: Arc<PublisherGate>,
        max_latency_ms: u32,
    ) -> Result<Self, srt::SrtError> {
        let mut listener = Listener::builder()?;
        opts.apply_listener(listener.socket())?;
        listener
            .bind_addr_deferred(&addr)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "SRT bind failed"))?;

        // One slot per handshake, in order: libsrt may run two hooks before either
        // accept returns, and a single slot would hand one publisher the other's
        // authentication result.
        let last = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new()));
        let hook_gate = Arc::clone(&gate);
        let hook_last = Arc::clone(&last);
        listener
            .set_hook(Arc::new(move |info: &HandshakeInfo| {
                match hook_gate.authenticate(info) {
                    Ok(accepted) => {
                        hook_last.lock().push_back(accepted);
                        Decision::Accept
                    }
                    Err(reason) => Decision::Reject(reason),
                }
            }))
            .inspect_err(|e| tracing::error!(error = %e, "SRT listen callback failed"))?;
        listener
            .listen(backlog)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "SRT listen failed"))?;
        Ok(Self {
            listener,
            gate,
            max_latency_ms,
            last,
        })
    }

    /// The bound address.
    ///
    /// # Errors
    /// Fails when the socket is closed.
    pub fn local_addr(&self) -> Result<SocketAddr, srt::SrtError> {
        self.listener.local_addr()
    }

    /// Access the listener's socket for option changes.
    #[must_use]
    pub fn socket(&self) -> &Socket {
        self.listener.socket()
    }

    /// Accept one connection.
    ///
    /// Returns the socket, the publisher that the hook authenticated, and libsrt's
    /// peer address. The hook runs during the handshake, so a successful accept
    /// always has a matching `AcceptedPublisher`.
    ///
    /// Reads the negotiated receive latency (`SRTO_RCVLATENCY`) and closes the
    /// connection when it exceeds `ingest.max_latency_ms`, like SLS's
    /// `latency_max` check after accept. A rejected connection is not returned;
    /// the call continues with the next pending one.
    ///
    /// # Errors
    /// `SRT_EASYNCRCV` when nothing is pending.
    pub fn accept(&self) -> Result<(Socket, AcceptedPublisher, Option<SocketAddr>), srt::SrtError> {
        loop {
            let (socket, peer) = self.listener.accept()?;
            let Some(mut accepted) = self.last.lock().pop_front() else {
                // Cannot happen unless the hook was bypassed; refuse rather than
                // let an unauthenticated socket into the media path.
                let _ = socket.close();
                return Err(srt::SrtError::from_code(srt::ffi::SRT_EINVPARAM));
            };
            match socket.get_int(srt::ffi::SRTO_RCVLATENCY) {
                Ok(ms) => {
                    let ms = u32::try_from(ms).unwrap_or(0);
                    accepted.negotiated_latency_ms = Some(ms);
                    if self.max_latency_ms > 0 && ms > self.max_latency_ms {
                        tracing::warn!(
                            peer = %accepted.peer_ip,
                            latency_ms = ms,
                            max_latency_ms = self.max_latency_ms,
                            "rejecting publisher: latency {ms} ms exceeds maximum {} ms",
                            self.max_latency_ms
                        );
                        let _ = socket.close();
                        self.gate.release();
                        continue;
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        peer = %accepted.peer_ip,
                        error = %e,
                        "could not read the negotiated latency; accepting"
                    );
                }
            }
            return Ok((socket, accepted, peer));
        }
    }

    /// The gate, for metrics.
    #[must_use]
    pub fn gate(&self) -> &Arc<PublisherGate> {
        &self.gate
    }
}

/// Build the publisher session record a worker needs.
#[must_use]
pub fn publisher_session(
    accepted: &AcceptedPublisher,
    worker: usize,
    counters: &Arc<StreamCounters>,
) -> Arc<PublisherSession> {
    let _ = counters;
    Arc::new(PublisherSession {
        stream_id: accepted.stream.id,
        publisher_key: accepted.stream.publisher_key.clone(),
        peer_ip: accepted.peer_ip,
        started: Instant::now(),
        worker,
        bytes_received: AtomicU64::new(0),
        packets_received: AtomicU64::new(0),
        rtt_ms: AtomicU64::new(0),
        kick: std::sync::atomic::AtomicBool::new(false),
        bitrate: crate::stats::BitrateWindow::default(),
        srt: crate::stats::SrtReceive::default(),
        latency_ms: accepted.negotiated_latency_ms,
    })
}

/// Choose the worker for a stream key: stable across restarts for the same key.
#[must_use]
pub fn worker_of(key: &str, workers: usize) -> usize {
    if workers <= 1 {
        return 0;
    }
    // FNV-1a: cheap, no dependency, and stable between runs so a reconnect lands
    // on the same shard as before.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % workers as u64) as usize
}

/// Hand an accepted publisher to its worker.
pub fn hand_off(
    workers: &[WorkerHandle],
    accepted: &AcceptedPublisher,
    socket: Socket,
    registry: &Registry,
    counters: Arc<StreamCounters>,
) {
    let worker = worker_of(&accepted.stream.publisher_key, workers.len());
    let entry = registry.entry(accepted.stream.id, &accepted.stream.publisher_key);
    let session = publisher_session(accepted, worker, &counters);
    registry.set_publisher(&entry, Arc::clone(&session));
    if let Some(handle) = workers.get(worker) {
        handle.send(crate::worker::Command::AddPublisher {
            entry,
            session,
            socket,
            counters,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_selection_is_stable_and_bounded() {
        for key in ["a", "live_feed1", "", "ünïcode"] {
            let first = worker_of(key, 8);
            assert!(first < 8);
            assert_eq!(first, worker_of(key, 8), "must be deterministic");
        }
        assert_eq!(worker_of("anything", 1), 0);
    }

    #[test]
    fn different_keys_spread_over_the_shards() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..64 {
            seen.insert(worker_of(&format!("live_test_{i}"), 8));
        }
        assert!(seen.len() > 4, "FNV distributes poorly: {seen:?}");
    }
}
