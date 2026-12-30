//! The internal gate's decision logic, tested directly.
//!
//! `srtla_e2e` proves the wiring: a loopback caller from an unknown port is refused.
//! This file proves the *rules* the internal gate applies, which the end-to-end test
//! cannot isolate: a known group port resolves to the uplink address, a loopback
//! port that is not a group is refused, a non-loopback peer on the internal listener
//! is refused, and the public gate ignores the map entirely.
//!
//! The distinction matters because the two gates share all their code except
//! [`GateKind`]; a bug in the branch would either let a local process publish or
//! refuse every SRTLA sender, and both are production failures.

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::{AuthSnapshot, Permissions, PlayerKey, StreamDef};
use server::egress::{Egress, PlayerGate};
use server::ingest::{GateKind, PublisherGate};
use server::registry::Registry;
use server::srtla_glue::RealPeer;
use srt::{HandshakeInfo, Socket};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

fn stream() -> StreamDef {
    StreamDef {
        id: 1,
        publisher_key: "live_test_a".into(),
        name: None,
        description: None,
        stats_key_hash: server::secret::KeyHasher::ephemeral().hash("sts_test"),
        stats_key_hint: "sts_t".into(),
        passphrase_enc: None,
        max_bitrate_kbps: None,
        max_players: None,
        takeover: 1,
        active: true,
        player_keys: vec![
            PlayerKey::with_generated_stats(&server::secret::KeyHasher::ephemeral(), "play_a")
                .unwrap(),
        ],
    }
}

fn gate(kind: GateKind, real_peer: Arc<RealPeer>) -> PublisherGate {
    gate_with(vec![stream()], 10, kind, real_peer).0
}

/// Authentication over `streams`, with limits no test reaches.
fn auth_over(streams: Vec<StreamDef>) -> Arc<Auth> {
    let snapshot = AuthSnapshot::default().with_streams(streams);
    Arc::new(Auth::new(
        Arc::new(snapshot),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ))
}

/// A gate of `kind` over `streams` with `max_streams` publishers, and its registry.
fn gate_with(
    streams: Vec<StreamDef>,
    max_streams: usize,
    kind: GateKind,
    real_peer: Arc<RealPeer>,
) -> (PublisherGate, Arc<Registry>) {
    let auth = auth_over(streams);
    let registry = Arc::new(Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let gate = PublisherGate::new(auth, Arc::clone(&registry), real_peer, kind, max_streams);
    (gate, registry)
}

fn info(peer: &str, stream_id: &str) -> HandshakeInfo {
    on(0, peer, stream_id)
}

/// The handshake of socket `socket`.
fn on(socket: i32, peer: &str, stream_id: &str) -> HandshakeInfo {
    HandshakeInfo {
        socket,
        peer: Some(peer.parse::<SocketAddr>().unwrap()),
        stream_id: stream_id.into(),
        hs_version: 5,
    }
}

#[test]
fn the_internal_gate_resolves_a_known_group_port_to_its_uplink() {
    let real_peer = RealPeer::new();
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    let g = gate(GateKind::Internal, Arc::clone(&real_peer));
    match g.authenticate(&info("127.0.0.1:40001", "live_test_a")) {
        Ok(accepted) => assert_eq!(
            accepted.peer_ip.to_string(),
            "203.0.113.7",
            "the real client address must reach the registry and the ban list"
        ),
        Err(e) => panic!("the internal gate refused a known group: {e}"),
    }
}

#[test]
fn the_internal_gate_refuses_a_loopback_port_that_is_not_a_group() {
    let real_peer = RealPeer::new();
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    let g = gate(GateKind::Internal, real_peer);
    assert!(
        g.authenticate(&info("127.0.0.1:40002", "live_test_a"))
            .is_err(),
        "a local process on an unrelated port must not publish"
    );
}

#[test]
fn the_internal_gate_refuses_a_non_loopback_peer() {
    let real_peer = RealPeer::new();
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    let g = gate(GateKind::Internal, real_peer);
    assert!(
        g.authenticate(&info("198.51.100.9:40001", "live_test_a"))
            .is_err(),
        "the internal listener must never accept a remote peer"
    );
}

#[test]
fn the_public_gate_uses_the_peer_address_as_is() {
    let real_peer = RealPeer::new();
    // A group exists, but the public gate must not consult it: a direct SRT
    // publisher from any address is authenticated by its own key.
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    let g = gate(GateKind::Public, real_peer);
    match g.authenticate(&info("198.51.100.9:5000", "live_test_a")) {
        Ok(accepted) => assert_eq!(accepted.peer_ip.to_string(), "198.51.100.9"),
        Err(e) => panic!("the public gate refused a direct publisher: {e}"),
    }
}

#[test]
fn the_public_gate_accepts_a_loopback_publisher_without_a_group() {
    // The documented test setup runs a publisher on loopback. It must work, which is
    // exactly why the two gates cannot share the loopback rule.
    let g = gate(GateKind::Public, RealPeer::new());
    assert!(
        g.authenticate(&info("127.0.0.1:5000", "live_test_a"))
            .is_ok(),
        "a loopback publisher on the public listener is legitimate"
    );
}

#[test]
fn an_unknown_key_is_refused_by_both_gates() {
    let real_peer = RealPeer::new();
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    for kind in [GateKind::Public, GateKind::Internal] {
        let g = gate(kind, Arc::clone(&real_peer));
        let peer = if kind == GateKind::Internal {
            "127.0.0.1:40001"
        } else {
            "198.51.100.9:5000"
        };
        assert!(
            g.authenticate(&info(peer, "live_nope")).is_err(),
            "{kind:?} accepted an unknown key"
        );
    }
}

#[test]
fn a_player_key_cannot_publish_on_either_listener() {
    let real_peer = RealPeer::new();
    real_peer.bind(40001, vec!["203.0.113.7".parse().unwrap()]);
    for kind in [GateKind::Public, GateKind::Internal] {
        let g = gate(kind, Arc::clone(&real_peer));
        let peer = if kind == GateKind::Internal {
            "127.0.0.1:40001"
        } else {
            "198.51.100.9:5000"
        };
        assert!(
            g.authenticate(&info(peer, "play_a")).is_err(),
            "{kind:?} let a player key publish"
        );
    }
}

#[test]
fn the_publish_mode_from_the_access_control_prefix_is_required() {
    use server::ingest::*;
    let real_peer = RealPeer::new();
    let g = gate(GateKind::Public, real_peer);
    // With `m=publish` it passes; with `m=play` it must not.
    assert!(
        g.authenticate(&info("198.51.100.9:5000", "#!::r=live_test_a,m=publish"))
            .is_ok()
    );
    assert!(
        g.authenticate(&info("198.51.100.9:5000", "#!::r=live_test_a,m=play"))
            .is_err(),
        "a caller claiming the play mode must not publish"
    );
    let _ = Permissions::Read;
}

fn stream_with(id: i64, key: &str, takeover: i32) -> StreamDef {
    StreamDef {
        id,
        publisher_key: key.into(),
        takeover,
        player_keys: Vec::new(),
        ..stream()
    }
}

/// A public gate over `streams` with `max_streams` publishers, and its registry.
fn gate_over(streams: Vec<StreamDef>, max_streams: usize) -> (PublisherGate, Arc<Registry>) {
    gate_with(streams, max_streams, GateKind::Public, RealPeer::new())
}

/// Make the stream of `accepted` live in `registry`, as the accept loop does.
fn go_live(
    registry: &Registry,
    accepted: &server::ingest::AcceptedPublisher,
) -> Arc<server::registry::StreamEntry> {
    let entry = registry.entry(accepted.stream.id, &accepted.stream.publisher_key);
    let counters = Arc::new(server::stats::StreamCounters::default());
    registry.set_publisher(
        &entry,
        server::ingest::publisher_session(accepted, 0, &counters),
    );
    entry
}

#[test]
fn the_publisher_limit_counts_the_live_publishers_of_the_registry() {
    let (g, registry) = gate_over(
        vec![
            stream_with(1, "live_test_a", 1),
            stream_with(2, "live_test_b", 1),
        ],
        1,
    );
    let a = g
        .authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
        .expect("the first publisher is within the limit");
    let entry = go_live(&registry, &a);
    g.release_slot(1);
    assert!(
        matches!(
            g.authenticate(&info("198.51.100.10:5000", "live_test_b")),
            Err(srt::RejectReason::TooManyRequests)
        ),
        "a second stream beyond ingest.max_streams must be refused"
    );
    // A reconnect of the live stream replaces it and does not need a new slot.
    assert!(
        g.authenticate(&on(2, "198.51.100.9:5001", "live_test_a"))
            .is_ok()
    );
    g.release_slot(2);
    registry.clear_publisher(&entry);
    assert!(
        g.authenticate(&info("198.51.100.10:5000", "live_test_b"))
            .is_ok(),
        "a publisher that left frees its slot"
    );
}

#[test]
fn the_streams_takeover_policy_is_applied_unchanged() {
    // 2 = always: a publisher from another address replaces the live one.
    let (g, registry) = gate_over(vec![stream_with(1, "live_test_a", 2)], 10);
    let first = g
        .authenticate(&info("198.51.100.9:5000", "live_test_a"))
        .unwrap();
    go_live(&registry, &first);
    let second = g
        .authenticate(&info("203.0.113.50:5000", "live_test_a"))
        .expect("takeover = 2 lets any authenticated publisher in");
    assert!(second.takeover, "the new publisher replaces the old one");

    // 1 = same address: another address is a conflict.
    let (g, registry) = gate_over(vec![stream_with(1, "live_test_a", 1)], 10);
    let first = g
        .authenticate(&info("198.51.100.9:5000", "live_test_a"))
        .unwrap();
    go_live(&registry, &first);
    assert!(matches!(
        g.authenticate(&info("203.0.113.50:5000", "live_test_a")),
        Err(srt::RejectReason::Conflict)
    ));
    assert!(
        g.authenticate(&info("198.51.100.9:5001", "live_test_a"))
            .unwrap()
            .takeover
    );
}

#[test]
fn two_handshakes_in_flight_cannot_both_take_the_last_publisher_slot() {
    // Neither publisher is registered yet when the second hook runs: the first
    // one's slot must already count.
    let (g, _registry) = gate_over(
        vec![
            stream_with(1, "live_test_a", 1),
            stream_with(2, "live_test_b", 1),
        ],
        1,
    );
    assert!(
        g.authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
            .is_ok()
    );
    assert!(matches!(
        g.authenticate(&on(2, "198.51.100.10:5000", "live_test_b")),
        Err(srt::RejectReason::TooManyRequests)
    ));
    // A repeated handshake of the same stream does not take a second slot.
    assert!(
        g.authenticate(&on(3, "198.51.100.9:5001", "live_test_a"))
            .is_ok()
    );
    // Connections closed after accept give their slots back.
    g.release_slot(1);
    g.release_slot(3);
    assert!(
        g.authenticate(&info("198.51.100.10:5000", "live_test_b"))
            .is_ok()
    );
}

#[test]
fn the_public_and_the_internal_gate_share_the_publisher_slots() {
    // Both gates of a server sit on one registry; a slot one of them holds for
    // an accepted handshake is not free for the other.
    let streams = vec![
        stream_with(1, "live_test_a", 1),
        stream_with(2, "live_test_b", 1),
    ];
    let (public, registry) = gate_over(streams.clone(), 1);
    let other = PublisherGate::new(
        auth_over(streams),
        registry,
        RealPeer::new(),
        GateKind::Public,
        1,
    );
    assert!(
        public
            .authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
            .is_ok()
    );
    assert!(matches!(
        other.authenticate(&on(2, "198.51.100.10:5000", "live_test_b")),
        Err(srt::RejectReason::TooManyRequests)
    ));
}

#[test]
fn closing_one_handshake_keeps_the_slot_of_another_handshake_of_the_same_stream() {
    let (g, _registry) = gate_over(
        vec![
            stream_with(1, "live_test_a", 1),
            stream_with(2, "live_test_b", 1),
        ],
        1,
    );
    assert!(
        g.authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
            .is_ok()
    );
    assert!(
        g.authenticate(&on(2, "198.51.100.9:5001", "live_test_a"))
            .is_ok()
    );
    // The first connection fails its latency check and is closed.
    g.release_slot(1);
    assert!(
        matches!(
            g.authenticate(&on(3, "198.51.100.10:5000", "live_test_b")),
            Err(srt::RejectReason::TooManyRequests)
        ),
        "the second handshake of the stream still holds its slot"
    );
}

#[test]
fn a_replacement_keeps_the_slot_when_the_old_publisher_leaves_first() {
    let (g, registry) = gate_over(
        vec![
            stream_with(1, "live_test_a", 1),
            stream_with(2, "live_test_b", 1),
        ],
        1,
    );
    let a = g
        .authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
        .unwrap();
    let entry = go_live(&registry, &a);
    g.release_slot(1);
    let again = g
        .authenticate(&on(2, "198.51.100.9:5001", "live_test_a"))
        .expect("a reconnect from the same address replaces the publisher");
    assert!(again.takeover);
    // The old publisher drops before the replacement is registered.
    registry.clear_publisher(&entry);
    assert!(
        matches!(
            g.authenticate(&on(3, "198.51.100.10:5000", "live_test_b")),
            Err(srt::RejectReason::TooManyRequests)
        ),
        "the replacement holds the stream's slot"
    );
}

#[test]
fn a_replacement_keeps_the_slot_while_the_old_publisher_leaves_during_the_check() {
    // The old publisher drops and comes back on another thread while stream B
    // is checked: at every moment stream A holds the one slot, either live or
    // through its replacement's claim.
    let (g, registry) = gate_over(
        vec![
            stream_with(1, "live_test_a", 1),
            stream_with(2, "live_test_b", 1),
        ],
        1,
    );
    let a = g
        .authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
        .unwrap();
    let entry = go_live(&registry, &a);
    g.release_slot(1);
    assert!(
        g.authenticate(&on(2, "198.51.100.9:5001", "live_test_a"))
            .unwrap()
            .takeover
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flapper = {
        let (registry, entry, stop) =
            (Arc::clone(&registry), Arc::clone(&entry), Arc::clone(&stop));
        let counters = Arc::new(server::stats::StreamCounters::default());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                registry.clear_publisher(&entry);
                registry.set_publisher(&entry, server::ingest::publisher_session(&a, 0, &counters));
            }
        })
    };
    for socket in 3..20_003 {
        let b = g.authenticate(&on(socket, "198.51.100.10:5000", "live_test_b"));
        assert!(
            matches!(b, Err(srt::RejectReason::TooManyRequests)),
            "stream B got the slot that stream A holds"
        );
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    flapper.join().unwrap();
}

#[test]
fn concurrent_free_handshakes_do_not_bypass_the_takeover_policy() {
    for policy in [0, 1] {
        let (g, registry) = gate_over(vec![stream_with(1, "live_takeover", policy)], 10);
        // Both hooks run while no publisher is registered yet.
        let first = g
            .authenticate(&on(1, "198.51.100.9:5000", "live_takeover"))
            .unwrap();
        let second = g
            .authenticate(&on(2, "198.51.100.10:5000", "live_takeover"))
            .unwrap();
        let counters = Arc::new(server::stats::StreamCounters::default());
        server::ingest::hand_off(
            &[],
            &first,
            srt::Socket::new().unwrap(),
            &registry,
            Arc::clone(&counters),
            g.auth(),
        );
        server::ingest::hand_off(
            &[],
            &second,
            srt::Socket::new().unwrap(),
            &registry,
            Arc::clone(&counters),
            g.auth(),
        );
        let entry = registry.get(1).expect("entry");
        let current = entry
            .publisher
            .read()
            .as_ref()
            .cloned()
            .expect("the first publisher must stay registered");
        assert_eq!(
            current.peer_ip.to_string(),
            "198.51.100.9",
            "policy {policy} must not be bypassed by two in-flight handshakes"
        );
        assert!(!current.kick.load(std::sync::atomic::Ordering::Relaxed));
    }
}

/// A player for a stream that is not live is told 404, whether the stream was
/// never published since start or its publisher has left. 503 is reserved for a
/// server-side fault, so a player retrying an offline stream does not look like
/// one in the logs.
#[test]
fn a_player_for_a_stream_that_is_not_live_gets_404() {
    let auth = auth_over(vec![stream()]);
    let registry = Arc::new(Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let players = PlayerGate::new(auth, Arc::clone(&registry), 10, 2000, 120, 8000, 10);
    let handshake = info("203.0.113.9:5000", "play_a");

    // Never published: the registry has no entry for the stream.
    let never = players.authenticate(&handshake).unwrap_err();
    assert_eq!(never.status(), 404);

    // Published once and gone: the entry exists but is not live.
    let _ = registry.entry(1, "live_test_a");
    let gone = players.authenticate(&handshake).unwrap_err();
    assert_eq!(gone.status(), 404);
}

/// The player listener must carry `egress.latency_ms`, not the publisher's
/// `ingest.latency_ms`: libsrt refuses latency changes on an accepted socket, so
/// every player inherits the listener's value.
#[test]
fn the_player_listener_carries_the_configured_player_latency() {
    let mut config = Config::default();
    config.ingest.latency_ms = 120;
    config.egress.latency_ms = 2000;
    let registry = Arc::new(Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let gate = PlayerGate::new(
        auth_over(Vec::new()),
        registry,
        config.egress.max_players_total,
        config.egress.latency_ms,
        config.egress.min_latency_ms,
        config.egress.max_latency_ms,
        config.egress.max_players_per_stream,
    );
    let egress = Egress::bind(
        "127.0.0.1:0".parse().unwrap(),
        &config.egress_options(),
        8,
        Arc::new(gate),
    )
    .expect("the player listener binds");
    assert_eq!(
        egress.socket().get_int(srt::ffi::SRTO_RCVLATENCY).unwrap(),
        config.egress.latency_ms as i32,
        "the listener must carry egress.latency_ms, not ingest.latency_ms"
    );
}

/// A player's `latency=` request must reach the socket before its handshake
/// completes; changing latency on an accepted socket is refused by libsrt.
#[test]
fn a_player_latency_request_reaches_the_accepted_socket() {
    let config = Config::default();
    assert_eq!(config.egress.latency_ms, 2000);
    let auth = auth_over(vec![stream()]);
    let registry = Arc::new(Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let publisher_gate = PublisherGate::new(
        Arc::clone(&auth),
        Arc::clone(&registry),
        RealPeer::new(),
        GateKind::Public,
        10,
    );
    let accepted = publisher_gate
        .authenticate(&on(1, "198.51.100.9:5000", "live_test_a"))
        .unwrap();
    let _entry = go_live(&registry, &accepted);
    let players = Arc::new(PlayerGate::new(
        auth,
        Arc::clone(&registry),
        10,
        config.egress.latency_ms,
        config.egress.min_latency_ms,
        config.egress.max_latency_ms,
        10,
    ));
    let egress = Egress::bind(
        "127.0.0.1:0".parse().unwrap(),
        &config.egress_options(),
        8,
        players,
    )
    .expect("player listener binds");
    let addr = egress.local_addr().unwrap();

    let caller = Socket::new().unwrap();
    caller
        .set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    caller.set_int(srt::ffi::SRTO_RCVLATENCY, 120).unwrap();
    caller.set_int(srt::ffi::SRTO_PEERLATENCY, 120).unwrap();
    caller
        .set_string(srt::ffi::SRTO_STREAMID, "play_a?latency=1000")
        .unwrap();
    caller.set_bool(srt::ffi::SRTO_RCVSYN, false).unwrap();
    caller.set_bool(srt::ffi::SRTO_SNDSYN, false).unwrap();
    caller.set_int(srt::ffi::SRTO_CONNTIMEO, 2000).unwrap();
    caller.connect(&addr).expect("connect syscall failed");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let (socket, accepted, _) = loop {
        match egress.accept() {
            Ok(accepted) => break accepted,
            Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    };
    assert_eq!(accepted.player_key, "play_a");
    assert_eq!(accepted.latency_ms, 1000);
    assert_eq!(
        socket.get_int(srt::ffi::SRTO_RCVLATENCY).unwrap(),
        1000,
        "the requested player latency must be set on the accepted socket"
    );
    assert_eq!(socket.get_int(srt::ffi::SRTO_PEERLATENCY).unwrap(), 1000);
}
