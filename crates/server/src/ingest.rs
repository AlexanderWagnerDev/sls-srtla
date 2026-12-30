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
use crate::handshake::{PENDING_TTL, Pending};
use crate::registry::{PublisherSession, Registry, SlotClaim, Takeover};
use crate::srtla_glue::RealPeer;
use crate::stats::StreamCounters;
use crate::worker::WorkerHandle;
use srt::listener::{HandshakeInfo, Listener};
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
    /// Row id of the legacy publisher alias used to authenticate, if any.
    pub publisher_alias_id: Option<i64>,
    /// True when the publisher arrived through the internal SRTLA listener;
    /// its socket uses the bonded reorder hold floor.
    pub via_srtla: bool,
    /// Loopback port of the internal SRTLA connection, when `via_srtla`.
    pub loopback_port: Option<u16>,
    /// `SRTO_RCVLATENCY` negotiated on the accepted socket, in milliseconds.
    /// `None` when it could not be read; the stats then use the configured value.
    pub negotiated_latency_ms: Option<u32>,
    /// Registry claim to release when the hook result cannot be queued.
    slot_claim: Option<(Arc<Registry>, i32)>,
}

impl crate::handshake::Admitted for AcceptedPublisher {
    /// The stream's own passphrase, if it has one, replaces the listener's
    /// (`ingest.passphrase`) for this publisher's key exchange.
    fn passphrase(&self) -> Option<&str> {
        self.passphrase.as_deref()
    }

    fn release_rejected_claim(&self) {
        if let Some((registry, socket)) = &self.slot_claim {
            registry.release_publisher_slot(*socket);
        }
    }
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
    /// `ingest.max_streams`: streams with a live publisher or an accepted
    /// handshake, counted in the registry so the public and the internal
    /// listener share one limit.
    max_streams: usize,
    /// Refuse a stream without a passphrase of its own, see
    /// [`PublisherGate::with_stream_passphrase_required`].
    require_stream_passphrase: bool,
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
            max_streams,
            require_stream_passphrase: false,
        }
    }

    /// Refuse publishers of streams without a passphrase of their own.
    ///
    /// Set when `ingest.allow_unencrypted` is off and the listener has no
    /// passphrase: libsrt enforces encryption only on a socket that has one, so
    /// it would let such a publisher in unencrypted.
    #[must_use]
    pub fn with_stream_passphrase_required(mut self, required: bool) -> Self {
        self.require_stream_passphrase = required;
        self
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
        let (peer_ip, via_srtla, loopback_port) = match self.kind {
            GateKind::Public => (peer.ip(), false, None),
            GateKind::Internal => {
                // The internal listener is loopback-only; anything else reaching
                // it would mean a misconfiguration, and is refused.
                if !peer.ip().is_loopback() {
                    return Err(RejectReason::Forbidden);
                }
                match self.real_peer.primary(peer) {
                    Some(ip) => (ip, true, Some(peer.port())),
                    // A loopback peer with no group is a local process abusing the
                    // internal port, not an SRTLA publisher.
                    None => return Err(RejectReason::Forbidden),
                }
            }
        };

        match self.auth.publisher(resource, peer_ip, Instant::now()) {
            PublisherAuth::Accepted {
                stream,
                publisher_alias_id,
                takeover,
                passphrase,
                ..
            } => {
                if self.require_stream_passphrase && passphrase.is_none() {
                    tracing::warn!(
                        stream = stream.id,
                        peer = %self.registry.shown_ip(peer_ip),
                        "rejecting publisher: ingest.allow_unencrypted is false and neither \
                         the stream nor the listener has a passphrase"
                    );
                    return Err(RejectReason::Forbidden);
                }
                // Re-check against the registry: the snapshot may be older than the
                // registry state, and a conflict must not be resolved by luck.
                let entry = self.registry.entry(stream.id, &stream.publisher_key);
                // The handshake holds an `ingest.max_streams` slot from here
                // until its publisher is registered or its connection closed.
                let takeover = match self.registry.claim_publisher_slot(
                    &entry,
                    info.socket,
                    peer_ip,
                    takeover,
                    self.max_streams,
                    PENDING_TTL,
                ) {
                    SlotClaim::Conflict => return Err(RejectReason::Conflict),
                    SlotClaim::Full => return Err(RejectReason::TooManyRequests),
                    SlotClaim::Granted(t) => t == Takeover::Replace,
                };
                // Bind the group's port to the stream only after the handshake
                // is accepted below, so a refused key exchange or latency check
                // cannot leave stale link statistics behind.
                Ok(AcceptedPublisher {
                    display_key: if via_srtla {
                        format!("srtla:{}", stream.publisher_key)
                    } else {
                        stream.publisher_key.clone()
                    },
                    stream,
                    peer_ip,
                    takeover,
                    passphrase,
                    publisher_alias_id,
                    via_srtla,
                    loopback_port,
                    negotiated_latency_ms: None,
                    slot_claim: Some((Arc::clone(&self.registry), info.socket)),
                })
            }
            PublisherAuth::UnknownKey => Err(RejectReason::Forbidden),
            PublisherAuth::Inactive => Err(RejectReason::Forbidden),
            PublisherAuth::Conflict => Err(RejectReason::Conflict),
            PublisherAuth::Banned => Err(RejectReason::TooManyRequests),
            PublisherAuth::PassphraseUnavailable => Err(RejectReason::Unavailable),
        }
    }
}

impl PublisherGate {
    /// Give back the `ingest.max_streams` slot of the handshake on `socket`,
    /// once its publisher is registered (it then counts as live) or its
    /// connection was closed after accept.
    pub fn release_slot(&self, socket: i32) {
        self.registry.release_publisher_slot(socket);
    }

    /// Attribute an accepted internal SRTLA connection to its stream.
    fn bind_stream(&self, loopback_port: u16, stream_id: i64) {
        if let Some(status) = &self.srtla_status {
            status.bind_stream(loopback_port, stream_id);
        }
    }

    /// The authenticator, for callers that must recheck after registration.
    #[must_use]
    pub fn auth(&self) -> &Arc<Auth> {
        &self.auth
    }
}

/// A bound publisher listener plus the gate that guards it.
pub struct Ingest {
    listener: Listener,
    gate: Arc<PublisherGate>,
    /// Reject a publisher whose negotiated latency is above this; 0 = no limit.
    max_latency_ms: u32,
    /// The latency the listener's receive buffers are sized for.
    buffer_latency_ms: u32,
    /// What the hook authenticated, by the socket id of the handshake.
    pending: Arc<Pending<AcceptedPublisher>>,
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

        // Keyed by socket, not by order: libsrt may run several hooks before an
        // accept returns, and may refuse a handshake after its hook accepted it.
        let hook_gate = Arc::clone(&gate);
        let hook_registry = Arc::clone(&gate.registry);
        let pending = crate::handshake::install_hook(&mut listener, hook_registry, move |info| {
            hook_gate.authenticate(info)
        })
        .inspect_err(|e| tracing::error!(error = %e, "SRT listen callback failed"))?;
        listener
            .listen(backlog)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "SRT listen failed"))?;
        Ok(Self {
            listener,
            gate,
            max_latency_ms,
            buffer_latency_ms: opts.buffers.sized_for_latency_ms,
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
            let Some(mut accepted) = self.pending.take(socket.as_raw()) else {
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
                            peer = %self.gate.registry.shown_ip(accepted.peer_ip),
                            latency_ms = ms,
                            max_latency_ms = self.max_latency_ms,
                            "rejecting publisher: latency {ms} ms exceeds maximum {} ms",
                            self.max_latency_ms
                        );
                        self.gate.release_slot(socket.as_raw());
                        let _ = socket.close();
                        continue;
                    }
                    if ms > self.buffer_latency_ms {
                        tracing::warn!(
                            peer = %self.gate.registry.shown_ip(accepted.peer_ip),
                            latency_ms = ms,
                            buffer_latency_ms = self.buffer_latency_ms,
                            "publisher latency {ms} ms exceeds the {} ms the receive buffer is \
                             sized for; expect dropped packets (raise ingest.max_latency_ms)",
                            self.buffer_latency_ms
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        peer = %self.gate.registry.shown_ip(accepted.peer_ip),
                        error = %e,
                        "could not read the negotiated latency; accepting"
                    );
                }
            }
            if !publisher_still_current(&self.gate.auth.snapshot(), &accepted) {
                tracing::info!(
                    peer = %self.gate.registry.shown_ip(accepted.peer_ip),
                    stream = accepted.stream.id,
                    "publisher credential changed before accept; closing the connection"
                );
                self.gate.release_slot(socket.as_raw());
                let _ = socket.close();
                continue;
            }
            if let Some(port) = accepted.loopback_port {
                self.gate.bind_stream(port, accepted.stream.id);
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

/// Whether the stream and the alias used by a hook result are still current.
fn publisher_still_current(
    snapshot: &crate::db::AuthSnapshot,
    accepted: &AcceptedPublisher,
) -> bool {
    snapshot
        .stream_by_publisher_indexed(&accepted.stream.publisher_key)
        .is_some_and(|s| {
            s.id == accepted.stream.id
                && s.active
                && s.passphrase_enc == accepted.stream.passphrase_enc
        })
        && accepted.publisher_alias_id.is_none_or(|alias_id| {
            snapshot.has_legacy_publisher_alias(accepted.stream.id, alias_id)
        })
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
        via_srtla: accepted.via_srtla,
        publisher_alias_id: accepted.publisher_alias_id,
        passphrase_enc: accepted.stream.passphrase_enc.clone(),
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
    auth: &Auth,
) {
    let worker = worker_of(&accepted.stream.publisher_key, workers.len());
    let entry = registry.entry(accepted.stream.id, &accepted.stream.publisher_key);
    let session = publisher_session(accepted, worker, &counters);
    if !registry.try_set_publisher(
        &entry,
        Arc::clone(&session),
        accepted.peer_ip,
        accepted.stream.takeover,
    ) {
        let _ = socket.close();
        return;
    }
    // A revocation can reload auth and scan the registry between the accept
    // recheck and this insertion; recheck the inserted session and drop it.
    if !publisher_still_current(&auth.snapshot(), accepted) {
        tracing::info!(
            peer = %registry.shown_ip(accepted.peer_ip),
            stream = accepted.stream.id,
            "publisher credential changed during hand-off; closing the connection"
        );
        registry.clear_publisher_if_current(&entry, &session);
        let _ = socket.close();
        return;
    }
    if let Some(handle) = workers.get(worker) {
        handle.send(crate::worker::Command::AddPublisher {
            entry,
            session,
            socket,
            counters,
            via_srtla: accepted.via_srtla,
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

    fn test_stream() -> StreamDef {
        StreamDef {
            id: 1,
            publisher_key: "live_test".into(),
            name: None,
            description: None,
            stats_key_hash: "0".repeat(64),
            stats_key_hint: "sts_".into(),
            passphrase_enc: None,
            max_bitrate_kbps: None,
            takeover: 1,
            active: true,
            player_keys: Vec::new(),
        }
    }

    fn test_publisher(stream: StreamDef) -> AcceptedPublisher {
        AcceptedPublisher {
            stream,
            peer_ip: "127.0.0.1".parse().unwrap(),
            takeover: false,
            passphrase: None,
            display_key: "live_test".into(),
            publisher_alias_id: Some(7),
            via_srtla: false,
            loopback_port: None,
            negotiated_latency_ms: None,
            slot_claim: None,
        }
    }

    #[test]
    fn a_publisher_handshake_is_rechecked_against_the_current_snapshot() {
        let stream = test_stream();
        let accepted = test_publisher(stream.clone());
        let alias = "a".repeat(64);
        let current = crate::db::AuthSnapshot::default()
            .with_streams(vec![stream.clone()])
            .with_legacy_publisher_aliases(true, vec![(1, 7, alias.clone())]);
        assert!(publisher_still_current(&current, &accepted));
        let alias_revoked = crate::db::AuthSnapshot::default()
            .with_streams(vec![stream.clone()])
            .with_legacy_publisher_aliases(true, Vec::new());
        assert!(!publisher_still_current(&alias_revoked, &accepted));
        let stream_revoked = crate::db::AuthSnapshot::default()
            .with_streams(Vec::new())
            .with_legacy_publisher_aliases(true, vec![(1, 7, alias)]);
        assert!(!publisher_still_current(&stream_revoked, &accepted));
        let mut old_stream = stream;
        old_stream.passphrase_enc = Some(vec![1, 2, 3]);
        let with_passphrase = AcceptedPublisher {
            stream: old_stream.clone(),
            publisher_alias_id: None,
            ..accepted
        };
        let mut changed = old_stream;
        changed.passphrase_enc = Some(vec![4, 5, 6]);
        let passphrase_changed = crate::db::AuthSnapshot::default().with_streams(vec![changed]);
        assert!(
            !publisher_still_current(&passphrase_changed, &with_passphrase),
            "a handshake authenticated with the old passphrase must not register after a change"
        );
    }

    #[test]
    fn hand_off_drops_a_publisher_revoked_after_its_handshake() {
        use crate::auth::BruteForce;
        use crate::registry::Registry;
        use std::time::Duration;

        let accepted = test_publisher(test_stream());
        let bf = || BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60));
        let auth = Auth::new(
            Arc::new(crate::db::AuthSnapshot::default()),
            None,
            bf(),
            bf(),
            bf(),
        );
        let registry = Registry::new(10, Duration::from_secs(5), Duration::from_secs(30));
        let counters = Arc::new(StreamCounters::default());
        hand_off(
            &[],
            &accepted,
            Socket::new().unwrap(),
            &registry,
            counters,
            &auth,
        );
        let entry = registry.get(1).expect("entry");
        assert!(
            entry.publisher.read().is_none(),
            "a publisher revoked before hand-off must not stay registered"
        );
    }
}
