// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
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
use server::db::{AuthSnapshot, Permissions, PlayerKey, StreamDef};
use server::ingest::{GateKind, PublisherGate};
use server::registry::Registry;
use server::srtla_glue::RealPeer;
use srt::HandshakeInfo;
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
    let snapshot = AuthSnapshot::default().with_streams(vec![stream()]);
    let auth = Arc::new(Auth::new(
        Arc::new(snapshot),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let registry = Arc::new(Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    PublisherGate::new(auth, registry, real_peer, kind, 10)
}

fn info(peer: &str, stream_id: &str) -> HandshakeInfo {
    HandshakeInfo {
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

#[test]
fn releasing_without_a_taken_slot_does_not_wrap_the_counter() {
    let g = gate(GateKind::Public, RealPeer::new());
    assert_eq!(g.in_flight(), 0);
    g.release();
    assert_eq!(
        g.in_flight(),
        0,
        "an underflow to u64::MAX would refuse every publisher"
    );
}
