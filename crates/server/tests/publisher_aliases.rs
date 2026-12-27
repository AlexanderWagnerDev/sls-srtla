//! Legacy publisher aliases stay stored hashes, resolve to canonical streams,
//! and cannot leak across deletion, restart or credential conflicts.

use server::auth::{Auth, BruteForce, PublisherAuth};
use server::db::{DbError, MAX_PUBLISHER_ALIASES_PER_STREAM, Store};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn ip() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

fn open(path: &std::path::Path, enabled: bool) -> Arc<Store> {
    Store::open_with_compatibility(path, true, false, false, None, enabled)
        .unwrap()
        .0
}

fn auth(store: &Store) -> Auth {
    let bf = || BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60));
    Auth::new(store.snapshot(), None, bf(), bf(), bf())
}

#[test]
fn disabled_compatibility_keeps_aliases_stored_but_never_authenticates_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("a.db"), false);
    let (id, _) = store
        .create_stream("live_regular", None, None, None, None, 1, None, None)
        .unwrap();
    let alias = store
        .create_publisher_alias(id, "srt-handy/live_123456")
        .unwrap();
    assert_eq!(alias.alias_hint, "…3456");
    assert!(!alias.alias_hint.contains("srt-handy"));
    assert_eq!(store.list_publisher_aliases(id).unwrap().len(), 1);

    let auth = auth(&store);
    assert_eq!(
        auth.publisher("srt-handy/live_123456", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
    assert!(matches!(
        auth.publisher("live_regular", ip(), Instant::now()),
        PublisherAuth::Accepted { .. }
    ));
}

#[test]
fn enabled_aliases_resolve_exactly_to_one_canonical_stream() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("a.db"), true);
    let (id, _) = store
        .create_stream("live_canonical", None, None, None, None, 1, None, None)
        .unwrap();
    store
        .create_publisher_alias(id, "srt-handy/live_123456")
        .unwrap();
    store.create_publisher_alias(id, "group/stream1").unwrap();
    let auth = auth(&store);
    for alias in ["srt-handy/live_123456", "group/stream1"] {
        match auth.publisher(alias, ip(), Instant::now()) {
            PublisherAuth::Accepted {
                stream_id,
                publisher_key,
                publisher_alias_id,
                ..
            } => {
                assert_eq!(stream_id, id);
                assert_eq!(publisher_key, "live_canonical");
                assert!(publisher_alias_id.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(
        auth.publisher("Group/stream1", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
    assert_eq!(
        auth.publisher("group//stream1", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
}

#[test]
fn revocation_and_stream_deletion_take_effect_on_the_next_connection() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("a.db"), true);
    let (id, _) = store
        .create_stream("live_revoked", None, None, None, None, 1, None, None)
        .unwrap();
    let first = store.create_publisher_alias(id, "group/first").unwrap();
    let second = store.create_publisher_alias(id, "group/second").unwrap();
    let auth = auth(&store);
    assert!(matches!(
        auth.publisher("group/first", ip(), Instant::now()),
        PublisherAuth::Accepted { .. }
    ));
    store.delete_publisher_alias(id, first.id).unwrap();
    auth.reload(store.snapshot());
    assert_eq!(
        auth.publisher("group/first", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
    assert!(matches!(
        auth.publisher("group/second", ip(), Instant::now()),
        PublisherAuth::Accepted { .. }
    ));

    store.delete_stream(id).unwrap();
    auth.reload(store.snapshot());
    assert_eq!(
        auth.publisher("group/second", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
    assert!(store.list_publisher_aliases(id).is_err());
    let (new_id, _) = store
        .create_stream("live_revoked", None, None, None, None, 1, None, None)
        .unwrap();
    auth.reload(store.snapshot());
    assert_ne!(new_id, 0);
    assert_eq!(
        auth.publisher("group/second", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
    assert!(store.list_publisher_aliases(new_id).unwrap().is_empty());
    assert!(second.id > first.id);
}

#[test]
fn aliases_persist_across_restart_and_fail_closed_when_the_hash_secret_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("persist.db");
    {
        let store = open(&path, true);
        let (id, _) = store
            .create_stream("live_persist", None, None, None, None, 1, None, None)
            .unwrap();
        store.create_publisher_alias(id, "group/persisted").unwrap();
    }
    {
        let store = open(&path, true);
        assert_eq!(store.list_publisher_aliases(1).unwrap().len(), 1);
        let auth = auth(&store);
        assert!(matches!(
            auth.publisher("group/persisted", ip(), Instant::now()),
            PublisherAuth::Accepted {
                ref publisher_key,
                ..
            } if publisher_key == "live_persist"
        ));
    }
    let hash_key = path.with_extension("hashkey");
    assert!(hash_key.exists());
    std::fs::remove_file(&hash_key).unwrap();
    let err = Store::open_with_compatibility(&path, true, false, false, None, true).unwrap_err();
    assert!(
        err.to_string()
            .contains("publisher alias keys hashed with it"),
        "{err}"
    );
    assert!(!hash_key.exists(), "a missing key must not be recreated");

    // A replaced secret cannot match stored alias digests; authentication fails closed.
    std::fs::write(&hash_key, [9u8; 32]).unwrap();
    let store = open(&path, true);
    let auth = auth(&store);
    assert_eq!(
        auth.publisher("group/persisted", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
}

#[test]
fn alias_conflicts_are_rejected_without_partial_streams_or_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conflict.db");
    let store = open(&path, true);
    let (first, _) = store
        .create_stream("live_one", None, None, None, None, 1, None, None)
        .unwrap();
    let (second, _) = store
        .create_stream("live_two", None, None, None, None, 1, None, None)
        .unwrap();
    store.create_publisher_alias(first, "shared/alias").unwrap();
    assert!(matches!(
        store.create_publisher_alias(second, "shared/alias"),
        Err(DbError::Conflict(_))
    ));

    // An imported slash-containing player key occupies that credential text.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
         VALUES (?1, 'legacy/player', '00', 'hint')",
        [second],
    )
    .unwrap();
    drop(conn);
    assert!(matches!(
        store.create_publisher_alias(first, "legacy/player"),
        Err(DbError::Conflict(_))
    ));

    for _ in 0..MAX_PUBLISHER_ALIASES_PER_STREAM {
        if store.list_publisher_aliases(first).unwrap().len() >= MAX_PUBLISHER_ALIASES_PER_STREAM {
            break;
        }
        let n = store.list_publisher_aliases(first).unwrap().len();
        store
            .create_publisher_alias(first, &format!("bulk/alias{n}"))
            .unwrap();
    }
    assert!(matches!(
        store.create_publisher_alias(first, "bulk/one-too-many"),
        Err(DbError::Conflict(_))
    ));
}

#[test]
fn creating_a_stream_and_its_aliases_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("tx.db"), true);
    let (id, _) = store
        .create_stream("live_existing", None, None, None, None, 1, None, None)
        .unwrap();
    store.create_publisher_alias(id, "taken/alias").unwrap();
    let player = server::db::PlayerKey::with_generated_stats(store.hasher(), "player_tx").unwrap();
    let stats = server::secret::generate_key(store.hasher(), server::secret::STATS_PREFIX).unwrap();
    let result = store.create_stream_with_stats_key_and_aliases(
        "live_rolled_back",
        None,
        None,
        None,
        None,
        1,
        None,
        None,
        stats,
        &[player],
        &["taken/alias".to_string()],
    );
    assert!(matches!(result, Err(DbError::Conflict(_))));
    let snapshot = store.snapshot();
    assert!(
        snapshot
            .streams()
            .iter()
            .all(|s| s.publisher_key != "live_rolled_back")
    );
    assert_eq!(snapshot.streams().len(), 1);
}

#[test]
fn regular_and_alias_publishers_share_the_streams_takeover_policy() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("takeover.db"), true);
    let (id, _) = store
        .create_stream("live_takeover", None, None, None, None, 1, None, None)
        .unwrap();
    store.create_publisher_alias(id, "group/takeover").unwrap();
    let auth = Arc::new(auth(&store));
    let registry = Arc::new(server::registry::Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let real_peer = server::srtla_glue::RealPeer::new();
    let gate = server::ingest::PublisherGate::new(
        Arc::clone(&auth),
        Arc::clone(&registry),
        real_peer,
        server::ingest::GateKind::Public,
        10,
    );
    let info = |socket, peer: &str, stream_id: &str| srt::listener::HandshakeInfo {
        socket,
        peer: Some(peer.parse().unwrap()),
        stream_id: stream_id.into(),
        hs_version: 5,
    };
    let alias = gate
        .authenticate(&info(1, "198.51.100.9:5000", "group/takeover"))
        .unwrap();
    let entry = registry.entry(alias.stream.id, &alias.stream.publisher_key);
    let counters = Arc::new(server::stats::StreamCounters::default());
    registry.set_publisher(
        &entry,
        server::ingest::publisher_session(&alias, 0, &counters),
    );
    assert!(matches!(
        gate.authenticate(&info(2, "203.0.113.50:5000", "live_takeover")),
        Err(srt::RejectReason::Conflict)
    ));
    assert!(
        gate.authenticate(&info(3, "198.51.100.9:5001", "live_takeover"))
            .expect("same source takeover replaces the alias publisher")
            .takeover
    );
    assert_eq!(
        registry.all().len(),
        1,
        "both credentials share one session"
    );
}

#[test]
fn srtla_internal_gate_accepts_an_alias_for_the_canonical_stream() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("gate.db"), true);
    let (id, _) = store
        .create_stream(
            "live_srtla_canonical",
            None,
            None,
            None,
            None,
            1,
            None,
            None,
        )
        .unwrap();
    store
        .create_publisher_alias(id, "srt-handy/live_123456")
        .unwrap();
    let auth = Arc::new(auth(&store));
    let registry = Arc::new(server::registry::Registry::new(
        10,
        Duration::from_secs(5),
        Duration::from_secs(30),
    ));
    let real_peer = server::srtla_glue::RealPeer::new();
    real_peer.bind(5000, vec!["203.0.113.7".parse().unwrap()]);
    let gate = server::ingest::PublisherGate::new(
        auth,
        registry,
        real_peer,
        server::ingest::GateKind::Internal,
        10,
    );
    let info = srt::listener::HandshakeInfo {
        socket: 1,
        peer: Some("127.0.0.1:5000".parse().unwrap()),
        stream_id: "srt-handy/live_123456".into(),
        hs_version: 5,
    };
    let accepted = gate
        .authenticate(&info)
        .expect("the SRTLA internal gate must resolve the alias");
    assert_eq!(accepted.stream.id, id);
    assert_eq!(accepted.stream.publisher_key, "live_srtla_canonical");
    assert!(accepted.via_srtla);
    assert_eq!(accepted.peer_ip, "203.0.113.7".parse::<IpAddr>().unwrap());
}

#[test]
fn a_late_older_snapshot_does_not_bring_a_revoked_alias_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("a.db"), true);
    let (id, _) = store
        .create_stream("live_race", None, None, None, None, 1, None, None)
        .unwrap();
    let alias = store.create_publisher_alias(id, "group/old").unwrap();
    let auth = auth(&store);
    // Another request took this snapshot and publishes it only after the delete.
    let late = store.snapshot();
    store.delete_publisher_alias(id, alias.id).unwrap();
    auth.reload(store.snapshot());
    auth.reload(late);
    assert_eq!(
        auth.publisher("group/old", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
}

#[test]
fn a_failed_rebuild_after_a_revocation_is_marked_for_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.db");
    let store = open(&path, true);
    let (id, _) = store
        .create_stream("live_stale", None, None, None, None, 1, None, None)
        .unwrap();
    let (broken, _) = store
        .create_stream("live_broken", None, None, None, None, 1, None, None)
        .unwrap();
    let alias = store.create_publisher_alias(id, "group/old").unwrap();
    let auth = auth(&store);
    assert!(!store.auth_stale());

    // An unreadable row fails the rebuild after the delete is committed.
    let other = rusqlite::Connection::open(&path).unwrap();
    let set_name = |value: &str| {
        other
            .execute(
                &format!("UPDATE streams SET name = {value} WHERE id = ?1"),
                [broken],
            )
            .unwrap();
    };
    set_name("x'ff'");
    assert!(store.delete_publisher_alias(id, alias.id).is_err());
    assert!(store.list_publisher_aliases(id).unwrap().is_empty());
    assert!(store.auth_stale());

    set_name("NULL");
    store.reload().unwrap();
    assert!(!store.auth_stale());
    auth.reload(store.snapshot());
    assert_eq!(
        auth.publisher("group/old", ip(), Instant::now()),
        PublisherAuth::UnknownKey
    );
}
