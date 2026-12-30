//! Migration and startup behaviour: the one-way SLS import, fail-closed opening,
//! the export shape the API returns, and the constraints that must never be
//! silently weakened.
//!
//! The SLS fixture is built with SQL, byte for byte as SLS 1.5.2 ships it, so the
//! importer is tested against the real schema rather than a guess.

use rusqlite::Connection;
use server::auth::{Auth, BruteForce};
use server::config::LegacyStatsMode;
use server::db::{AuthSnapshot, DbError, Permissions, Store};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The auth layer over a snapshot, for resolving stats keys in tests.
fn auth_for(snapshot: Arc<AuthSnapshot>) -> Auth {
    let bf = || BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60));
    Auth::new(snapshot, None, bf(), bf(), bf())
}

/// Whether `key` is accepted on `/stats` and resolves to a stream.
fn stats_resolves(auth: &Auth, key: &str, player_key_mode: bool) -> bool {
    auth.stats(
        key,
        "127.0.0.1".parse().unwrap(),
        Instant::now(),
        player_key_mode,
    )
    .is_some()
}

/// Create an SLS 1.5.2 `streams.db` as `SLSDatabase.cpp` does.
fn sls_fixture(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE stream_ids (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             publisher TEXT NOT NULL,
             player TEXT NOT NULL UNIQUE,
             description TEXT,
             created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
             updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
             UNIQUE(publisher, player)
         );
         CREATE TABLE api_keys (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             key_hash TEXT UNIQUE NOT NULL,
             name TEXT NOT NULL,
             permissions TEXT NOT NULL,
             created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
             last_used DATETIME,
             active BOOLEAN DEFAULT 1
         );
         CREATE TABLE access_logs (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             api_key_id INTEGER,
             endpoint TEXT NOT NULL,
             method TEXT NOT NULL,
             ip_address TEXT NOT NULL,
             timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
             response_code INTEGER,
             FOREIGN KEY (api_key_id) REFERENCES api_keys(id)
         );
         CREATE INDEX idx_access_logs_timestamp ON access_logs(timestamp);
         INSERT INTO stream_ids (publisher, player, description) VALUES
             ('publish/live/feed1', 'play/feed1', 'main feed'),
             ('publish/live/feed1', 'play/feed1-low', 'low latency'),
             ('publish/live/feed2', 'play/feed2', NULL),
             ('live_existing_token', 'play/token', NULL);",
    )
    .unwrap();
    // SLS stores the SHA-256 hex of the key.
    conn.execute(
        "INSERT INTO api_keys (key_hash, name, permissions, active) VALUES (?1, 'panel', 'admin', 1)",
        [server::secret::legacy_sls_hash("ak_sls_existing")
            .strip_prefix(server::secret::LEGACY_SLS_PREFIX)
            .unwrap()
            .to_string()],
    )
    .unwrap();
    // A real SLS database always has access_logs rows; the import must cope
    // with the table and its different schema.
    conn.execute(
        "INSERT INTO access_logs (api_key_id, endpoint, method, ip_address, response_code) \
         VALUES (1, '/api/stream-ids', 'GET', '127.0.0.1', 200)",
        [],
    )
    .unwrap();
}

#[test]
fn an_sls_database_is_imported_once_and_only_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);

    let (store, report) = Store::open(&path, false, true, true, None).unwrap();
    assert!(report.existed);
    assert!(report.imported_sls);
    assert_eq!(report.streams, 3, "three publishers");
    assert_eq!(report.api_keys, 1);
    assert_eq!(
        report.legacy_aliases_imported, 0,
        "disabled mode imports no aliases"
    );
    assert!(
        report.backup.is_some(),
        "a backup must exist before the import"
    );
    assert!(report.backup.as_ref().unwrap().exists());

    let snapshot = store.snapshot();
    // Players are grouped under their publisher, not duplicated. Publisher keys are
    // reissued as tokens; the SLS publisher string becomes the stream name so the
    // operator can map the old sender configuration to the new key.
    let all = snapshot.streams();
    let feed1 = all
        .iter()
        .find(|s| s.name.as_deref() == Some("publish/live/feed1"))
        .expect("feed1, found by its old SLS publisher string");
    assert!(
        feed1.publisher_key.starts_with("live_"),
        "{}",
        feed1.publisher_key
    );
    assert!(
        !feed1.publisher_key.contains('/'),
        "{}",
        feed1.publisher_key
    );
    assert_eq!(feed1.player_keys.len(), 2);
    assert!(feed1.has_player("play/feed1"));
    assert_eq!(feed1.description.as_deref(), Some("main feed"));
    let feed2 = all
        .iter()
        .find(|s| s.name.as_deref() == Some("publish/live/feed2"))
        .expect("feed2, found by its old SLS publisher string");
    assert_ne!(feed1.publisher_key, feed2.publisher_key);
    assert_eq!(
        feed2
            .player_keys
            .iter()
            .map(|p| p.key.as_str())
            .collect::<Vec<_>>(),
        vec!["play/feed2"]
    );
    assert_eq!(feed2.description, None);
    // A publisher id that is already a valid token is kept: the sender needs no
    // reconfiguration. Only paths are reissued.
    let token = all
        .iter()
        .find(|s| s.name.as_deref() == Some("live_existing_token"))
        .expect("the token publisher");
    assert_eq!(token.publisher_key, "live_existing_token");

    // Every imported player got its own stats key, and every old player key
    // still works as a stats key: an SLS stats URL only needs a proxy rewrite.
    let auth = auth_for(Arc::clone(&snapshot));
    let mut stats_hashes = std::collections::HashSet::new();
    for stream in all {
        for player in &stream.player_keys {
            assert_eq!(player.stats_key_hash.len(), 64, "{}", player.key);
            assert!(!player.stats_key_hint.is_empty(), "{}", player.key);
            assert_eq!(
                snapshot.player_stats_stream_id(&player.stats_key_hash),
                Some(stream.id),
                "{}",
                player.key
            );
            stats_hashes.insert(player.stats_key_hash.clone());
        }
        for player in &stream.player_keys {
            assert!(
                stats_resolves(&auth, &player.key, true),
                "{} must work as a stats key",
                player.key
            );
        }
    }
    let player_total: usize = all.iter().map(|s| s.player_keys.len()).sum();
    assert_eq!(player_total, 4, "one row per SLS player");
    assert_eq!(
        stats_hashes.len(),
        player_total,
        "every player has a different stats key"
    );
    assert!(
        !stats_resolves(&auth, "play/feed1", false),
        "api.player_key_as_stats_key = false refuses the player key"
    );

    // The imported API key keeps working: its SHA-256 hash is kept, marked as
    // legacy, and matches the presented key until it is rehashed.
    assert_eq!(report.api_keys, 1);
    let legacy = snapshot
        .legacy_api_key("ak_sls_existing")
        .expect("the SLS key must survive the import");
    assert_eq!(legacy.permissions, Permissions::Admin);
    assert!(
        report.admin_key.is_none(),
        "an imported admin key means no new one is minted"
    );
    // After its first use the key carries this server's keyed hash, and the
    // SHA-256 form no longer matches.
    let keyed = snapshot.hash_key("ak_sls_existing");
    store.rehash_api_key(legacy.id, &keyed).unwrap();
    let snapshot = store.snapshot();
    assert!(snapshot.api_key(&keyed).is_some());
    assert!(snapshot.legacy_api_key("ak_sls_existing").is_none());

    // The SLS tables are still present and untouched: the import only reads.
    let conn = Connection::open(&path).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM stream_ids", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 4, "the source rows must not be modified");

    // SLS's `access_logs` has a `timestamp` column, which is incompatible with
    // the own table's `at`. It must be renamed, not dropped, so the import can
    // create its own table and the old rows stay readable.
    let legacy: i64 = conn
        .query_row("SELECT COUNT(*) FROM sls_access_logs_legacy", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(legacy, 1, "the SLS log rows must survive the rename");
    let own: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM access_logs WHERE at IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        own, 0,
        "the own access_logs table is empty and has an `at` column"
    );

    drop(conn);
    drop(store);

    // A second open must not import again.
    let (store2, report2) = Store::open(&path, false, true, true, None).unwrap();
    assert!(
        !report2.imported_sls,
        "the import marker must prevent a second run"
    );
    assert_eq!(store2.snapshot().len(), 3);
}

#[test]
fn enabled_compatibility_imports_legacy_publisher_ids_as_aliases_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let (store, report) =
        Store::open_with_compatibility(&path, false, true, true, None, true).unwrap();
    assert!(report.imported_sls);
    assert_eq!(report.legacy_aliases_imported, 2);
    assert!(report.backup.as_ref().is_some_and(|p| p.exists()));

    let snapshot = store.snapshot();
    let auth = auth_for(Arc::clone(&snapshot));
    let ip = "127.0.0.1".parse().unwrap();
    for old in ["publish/live/feed1", "publish/live/feed2"] {
        match auth.publisher(old, ip, Instant::now()) {
            server::auth::PublisherAuth::Accepted {
                stream_id,
                publisher_key,
                ..
            } => {
                let stream = snapshot
                    .streams()
                    .iter()
                    .find(|s| s.id == stream_id)
                    .unwrap();
                assert_eq!(publisher_key, stream.publisher_key);
                assert!(!publisher_key.contains('/'));
                assert_eq!(stream.name.as_deref(), Some(old));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(matches!(
        auth.publisher("live_existing_token", ip, Instant::now()),
        server::auth::PublisherAuth::Accepted { .. }
    ));
    assert_eq!(
        snapshot
            .streams()
            .iter()
            .find(|s| s.publisher_key == "live_existing_token")
            .unwrap()
            .name
            .as_deref(),
        Some("live_existing_token")
    );
    let feed1 = snapshot
        .streams()
        .iter()
        .find(|s| s.name.as_deref() == Some("publish/live/feed1"))
        .unwrap();
    assert_eq!(store.list_publisher_aliases(feed1.id).unwrap().len(), 1);

    drop(store);
    let (reopened, report2) =
        Store::open_with_compatibility(&path, false, true, true, None, true).unwrap();
    assert!(!report2.imported_sls);
    assert_eq!(report2.legacy_aliases_imported, 0);
    assert_eq!(
        reopened.list_publisher_aliases(feed1.id).unwrap().len(),
        1,
        "a restart must not duplicate aliases"
    );
}

/// Every object of a database with its definition.
fn schema(path: &std::path::Path) -> Vec<(String, Option<String>)> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT name, sql FROM sqlite_master ORDER BY name")
        .unwrap();
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn unsupported_legacy_id_leaves_the_database_to_the_old_server() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO stream_ids (publisher, player, description) \
         VALUES ('unsupported,id', 'play/unsupported', NULL)",
        [],
    )
    .unwrap();
    drop(conn);
    let before = schema(&path);
    let conn = Connection::open(&path).unwrap();
    let journal_before: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    let hash_key = path.with_extension("hashkey");
    let hash_key_before = hash_key.exists();
    let err = Store::open_with_compatibility(&path, false, true, true, None, true).unwrap_err();
    assert!(matches!(err, DbError::Invalid(_)), "{err}");
    assert!(
        err.to_string()
            .contains("cannot be imported as a legacy alias"),
        "{err}"
    );
    assert!(!err.to_string().contains("unsupported,id"), "{err}");
    // The old server could go on with this file: no table was added or renamed.
    assert_eq!(schema(&path), before);
    // The persistent journal mode and the key file are side effects too.
    let conn = Connection::open(&path).unwrap();
    let journal_after: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    assert_eq!(
        journal_after, journal_before,
        "a refused import must leave the journal mode unchanged"
    );
    assert_eq!(
        hash_key.exists(),
        hash_key_before,
        "a refused import must not create a hash key file"
    );
    let backups = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().contains(".bak-")
        })
        .count();
    assert_eq!(backups, 0);
    // Disabled compatibility preserves the original migration behavior.
    let (_store, report) = Store::open(&path, false, true, false, None).unwrap();
    assert!(report.imported_sls);
}

#[test]
fn a_refused_valid_publisher_id_that_is_another_streams_player_id_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DELETE FROM stream_ids; \
         INSERT INTO stream_ids (publisher, player) VALUES \
         ('live_shared', 'play_one'), \
         ('publish/other', 'live_shared');",
    )
    .unwrap();
    drop(conn);

    let checked = server::db::check(&path, false, true, false).unwrap_err();
    let text = checked.to_string();
    assert!(text.contains("credential conflict"), "{text}");
    assert!(!text.contains("live_shared"), "{text}");
    assert!(matches!(
        Store::open_with_compatibility(&path, false, true, false, None, false),
        Err(DbError::Invalid(_))
    ));
    assert!(matches!(
        Store::open_with_compatibility(&path, false, true, false, None, true),
        Err(DbError::Invalid(_))
    ));
}

#[cfg(unix)]
#[test]
fn a_new_database_and_its_import_backup_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.db");
    let (_store, _) = Store::open(&path, true, false, false, None).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600,
        "a new database must be owner-only"
    );
    drop(_store);

    let sls = dir.path().join("sls.db");
    sls_fixture(&sls);
    let original_mode = std::fs::metadata(&sls).unwrap().permissions().mode() & 0o777;
    let (store, report) =
        Store::open_with_compatibility(&sls, false, true, true, None, false).unwrap();
    let backup = report.backup.expect("the import wrote a backup");
    assert_eq!(
        std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600,
        "a pre-import backup must be owner-only"
    );
    drop(store);
    assert_eq!(
        std::fs::metadata(&sls).unwrap().permissions().mode() & 0o777,
        original_mode,
        "an existing operator-owned database keeps its own mode"
    );
}

#[test]
fn a_missing_database_is_refused_when_creation_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.db");
    match Store::open(&path, false, false, false, None) {
        Err(DbError::Missing { path: p }) => assert_eq!(p, path),
        other => panic!("expected Missing, got {other:?}"),
    }
    assert!(!path.exists(), "the refused open must not create the file");
}

#[test]
fn a_missing_directory_is_refused_even_with_creation_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-such-dir").join("streams.db");
    // Without the directory, creation must fail: it is more often a mount problem
    // than a first start, which is exactly the SLS failure this design avoids.
    assert!(Store::open(&path, true, false, false, None).is_err());
}

#[test]
fn a_corrupt_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt.db");
    std::fs::write(&path, b"this is not a sqlite database, not even close").unwrap();
    let result = Store::open(&path, true, false, false, None);
    assert!(result.is_err(), "a corrupt file must not open");
}

#[test]
fn a_schema_newer_than_the_binary_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.db");
    {
        let (store, _) = Store::open(&path, true, false, false, None).unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 999).unwrap();
    }
    match Store::open(&path, true, false, false, None) {
        Err(DbError::TooNew { found, expected }) => {
            assert_eq!(found, 999);
            assert_eq!(expected, server::db::SCHEMA_VERSION);
        }
        other => panic!("expected TooNew, got {other:?}"),
    }
}

#[test]
fn a_database_without_player_stats_columns_is_upgraded_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    let (id, stream_stats) = {
        let (store, _) = Store::open(&path, true, false, false, None).unwrap();
        let (id, stats) = store
            .create_stream("live_v1", None, None, None, None, 1, None, None)
            .unwrap();
        store.set_player_keys_generated(id, &["play_v1"]).unwrap();
        (id, stats)
    };

    // Simulate a pre-release database written before the per-player stats key:
    // the two columns do not exist. The schema version is unchanged (still 1).
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE player_keys DROP COLUMN stats_key_hash;
             ALTER TABLE player_keys DROP COLUMN stats_key_hint;",
        )
        .unwrap();
    }

    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let snapshot = store.snapshot();
    let stream = snapshot
        .streams()
        .iter()
        .find(|s| s.id == id)
        .expect("the stream row survived");
    assert_eq!(stream.player_keys.len(), 1, "the player row survived");
    let player = &stream.player_keys[0];
    assert_eq!(player.key, "play_v1");
    assert_eq!(player.stats_key_hash.len(), 64, "backfilled");
    assert!(!player.stats_key_hint.is_empty(), "backfilled");
    assert_eq!(
        snapshot.stats_stream_id(&stream_stats.hash_hex),
        Some(id),
        "the stream stats key is unchanged"
    );
    let auth = auth_for(Arc::clone(&snapshot));
    assert!(stats_resolves(&auth, "play_v1", true));
    assert!(stats_resolves(&auth, &stream_stats.plaintext, true));

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, server::db::SCHEMA_VERSION);
    drop(conn);

    // A second start must not rotate the backfilled key.
    let first = player.stats_key_hash.clone();
    drop(snapshot);
    drop(store);
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    assert_eq!(
        store.snapshot().streams()[0].player_keys[0].stats_key_hash,
        first
    );
}

#[test]
fn a_first_start_generates_exactly_one_admin_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.db");
    let (store, report) = Store::open(&path, true, false, false, None).unwrap();
    let key = report
        .admin_key
        .expect("a fresh database must produce an admin key");
    assert!(key.plaintext.starts_with("ak_"));
    // The key works immediately, without a restart.
    let hash = store.snapshot().hash_key(&key.plaintext);
    assert!(store.snapshot().api_key(&hash).is_some());

    // Reopening must not mint another one.
    drop(store);
    let (_store2, report2) = Store::open(&path, true, false, false, None).unwrap();
    assert!(report2.admin_key.is_none());
}

#[test]
fn an_admin_key_file_is_used_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.db");
    let keyfile = dir.path().join("admin.key");
    std::fs::write(&keyfile, "ak_from_a_docker_secret_1234567890\n").unwrap();
    let (store, report) = Store::open(&path, true, false, false, Some(&keyfile)).unwrap();
    assert!(
        report.admin_key.is_none(),
        "a key loaded from admin_key_file must never be exposed for printing"
    );
    let hash = store
        .snapshot()
        .hash_key("ak_from_a_docker_secret_1234567890");
    assert!(
        store.snapshot().api_key(&hash).is_some(),
        "the file key is stored verbatim"
    );
}

#[test]
fn a_short_admin_key_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.db");
    let keyfile = dir.path().join("admin.key");
    std::fs::write(&keyfile, "short\n").unwrap();
    assert!(Store::open(&path, true, false, false, Some(&keyfile)).is_err());
}

#[test]
fn an_imported_api_key_with_legacy_access_logs_can_be_deleted_and_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let (store, report) = Store::open(&path, false, true, true, None).unwrap();
    assert!(report.imported_sls);
    let key_id = store
        .snapshot()
        .legacy_api_key("ak_sls_existing")
        .expect("the SLS key is imported")
        .id;
    store
        .delete_api_key(key_id)
        .expect("a legacy FK must not block revoking an imported key");
    assert!(store.snapshot().legacy_api_key("ak_sls_existing").is_none());
    let conn = Connection::open(&path).unwrap();
    let detached: Option<i64> = conn
        .query_row(
            "SELECT api_key_id FROM sls_access_logs_legacy LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(detached.is_none(), "the key reference is cleared");
    conn.execute(
        "UPDATE sls_access_logs_legacy SET timestamp = datetime('now', '-10 days')",
        [],
    )
    .unwrap();
    drop(conn);
    assert_eq!(store.prune_access_logs(1).unwrap(), 1);
    let conn = Connection::open(&path).unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM sls_access_logs_legacy", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        remaining, 0,
        "legacy access logs follow the retention policy"
    );
}

#[test]
fn streams_players_and_keys_roundtrip_through_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crud.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();

    let (id, stats) = store
        .create_stream(
            "live_roundtrip",
            Some("Feed A"),
            Some("description"),
            Some(8000),
            Some(4),
            2,
            None,
            None,
        )
        .unwrap();
    assert!(stats.plaintext.starts_with("sts_"));
    assert_eq!(stats.hash_hex.len(), 64);

    store.set_player_keys_generated(id, &["p1", "p2"]).unwrap();
    let snapshot = store.snapshot();
    let stream = snapshot.stream_by_publisher("live_roundtrip").unwrap();
    assert_eq!(stream.player_keys.len(), 2);
    assert_eq!(stream.max_bitrate_kbps, Some(8000));
    assert_eq!(stream.max_players, Some(4));
    assert_eq!(stream.takeover, 2);

    // The stats key hash resolves to the stream.
    assert_eq!(snapshot.stats_stream_id(&stats.hash_hex), Some(id));
    // A different key does not.
    assert_eq!(
        snapshot.stats_stream_id(&snapshot.hash_key("sts_other")),
        None
    );

    // Rotation invalidates the old key and returns a new one.
    let rotated = store.rotate_stats_key(id).unwrap();
    assert_ne!(rotated.hash_hex, stats.hash_hex);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.stats_stream_id(&rotated.hash_hex), Some(id));
    assert_eq!(snapshot.stats_stream_id(&stats.hash_hex), None);

    // Deleting a stream removes it from the snapshot and frees the player keys.
    store.delete_stream(id).unwrap();
    let snapshot = store.snapshot();
    assert!(snapshot.stream_by_publisher("live_roundtrip").is_none());
    assert!(snapshot.stream_by_player("p1").is_none());
}

#[test]
fn a_duplicate_publisher_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("d.db"), true, false, false, None).unwrap();
    store
        .create_stream("dup", None, None, None, None, 1, None, None)
        .unwrap();
    assert!(
        store
            .create_stream("dup", None, None, None, None, 1, None, None)
            .is_err()
    );
}

#[test]
fn a_passphrase_is_required_to_be_encrypted_not_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    // A passphrase without a SecretBox must fail rather than store it in clear.
    let result = store.create_stream(
        "live_passphrase",
        None,
        None,
        None,
        None,
        1,
        Some("hunter2 hunter2"),
        None,
    );
    assert!(
        result.is_err(),
        "a passphrase must not be stored unencrypted"
    );
    let conn = Connection::open(&path).unwrap();
    let plain: Option<Vec<u8>> = conn
        .query_row(
            "SELECT passphrase_enc FROM streams WHERE publisher_key = 'live_passphrase'",
            [],
            |r| r.get(0),
        )
        .ok();
    assert!(plain.is_none(), "no row should have been written");
}

#[test]
fn a_stream_passphrase_outside_libsrts_length_is_refused() {
    // The listen hook sets the stream's passphrase on the connection; one that
    // libsrt refuses would leave the stream unable to ever connect.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("len.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let secrets = server::secret::SecretBox::from_bytes(&[3u8; 32]);
    let create = |key: &str, pass: &str| {
        store.create_stream(key, None, None, None, None, 1, Some(pass), Some(&secrets))
    };
    assert!(create("live_short", "too short").is_err(), "9 bytes");
    assert!(create("live_long", &"x".repeat(80)).is_err(), "80 bytes");
    assert!(create("live_min", "ten bytes!").is_ok(), "10 bytes");
    assert!(create("live_max", &"x".repeat(79)).is_ok(), "79 bytes");
}

#[test]
fn a_refused_passphrase_leaves_the_rest_of_the_update_unapplied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("atomic.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let secrets = server::secret::SecretBox::from_bytes(&[3u8; 32]);
    let (id, _) = store
        .create_stream(
            "live_atomic",
            None,
            None,
            None,
            None,
            1,
            None,
            Some(&secrets),
        )
        .unwrap();
    let refused = store.update_stream(
        id,
        None,
        None,
        None,
        None,
        Some(2),
        Some(Some("short")),
        Some(&secrets),
    );
    assert!(refused.is_err());
    let conn = Connection::open(&path).unwrap();
    let takeover: i32 = conn
        .query_row("SELECT takeover FROM streams WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(takeover, 1, "the takeover change must not be committed");
}

#[test]
fn access_logs_are_written_and_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    for _ in 0..5 {
        store.audit().access(server::audit::AccessRow::now(
            "/api/v1/streams".into(),
            "GET".into(),
            "127.0.0.1".parse().unwrap(),
            200,
        ));
    }
    store.audit().flush();
    assert_eq!(
        store.prune_access_logs(0).unwrap(),
        0,
        "retention 0 keeps everything"
    );
    // Everything is newer than 0 days, so a positive retention removes nothing yet.
    assert_eq!(store.prune_access_logs(30).unwrap(), 0);
    // A zero-day window would remove everything but is treated as "keep forever".
    let conn = Connection::open(&path).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM access_logs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 5);
}

/// The retention works in steps of 5000 rows; more than one step is due here.
#[test]
fn the_retention_removes_every_expired_row_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prune.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let conn = Connection::open(&path).unwrap();
    for (days, rows) in [(40, 12_345), (29, 3)] {
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
             INSERT INTO access_logs(endpoint, method, status, at) \
             SELECT '/stats', 'GET', 200, datetime('now', ?2) FROM n",
            rusqlite::params![rows, format!("-{days} days")],
        )
        .unwrap();
    }
    assert_eq!(store.prune_access_logs(30).unwrap(), 12_345);
    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM access_logs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 3);
}

/// The reads of the webhook table fail; what was committed must still count.
#[test]
fn unreadable_webhooks_hold_up_neither_a_revocation_nor_a_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wh.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let live = server::webhooks::EventKind::StreamLive;
    let events = [live.as_str().to_string()];
    let gone = store
        .create_webhook("https://a.example/", &events, None)
        .unwrap();
    store
        .create_webhook("https://b.example/", &events, None)
        .unwrap();
    assert_eq!(store.webhooks_for(live).len(), 2);
    let (key, _) = store.create_api_key("x", Permissions::Admin).unwrap();
    // A BLOB where text belongs cannot be read as a webhook.
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE webhooks SET url = x'ff' WHERE id != ?1", [gone])
        .unwrap();

    store.delete_webhook(gone).unwrap();
    let left = store.webhooks_for(live);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].1, "https://b.example/");
    assert!(left[0].0 > gone);
    assert_eq!(left[0].2, None);

    store.delete_api_key(key).unwrap();
    let known = |id| {
        store
            .snapshot()
            .raw_api_keys()
            .iter()
            .any(|(_, k)| k.id == id)
    };
    assert!(!known(key));

    // A key another process deletes is gone too, and the read is due again.
    let (key, _) = store.create_api_key("y", Permissions::Admin).unwrap();
    let other = Connection::open(&path).unwrap();
    other
        .execute("DELETE FROM api_keys WHERE id = ?1", [key])
        .unwrap();
    assert!(store.reload().is_err());
    assert!(!known(key));
    assert!(store.webhooks_stale());
    other.execute("DELETE FROM webhooks", []).unwrap();
    store.reload().unwrap();
    assert!(!store.webhooks_stale());
    assert!(store.webhooks_for(live).is_empty());
}

#[test]
fn the_webhook_secret_is_encrypted_at_rest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wh.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let id = store
        .create_webhook(
            "https://example.invalid/hook",
            &["stream.live".to_string()],
            Some("hmac-secret"),
        )
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    let stored: Vec<u8> = conn
        .query_row("SELECT secret_enc FROM webhooks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        !stored.windows(11).any(|w| w == b"hmac-secret"),
        "the secret must be encrypted"
    );

    let list = store.list_webhooks().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].events, vec!["stream.live".to_string()]);

    let for_event = store.webhooks_for(server::webhooks::EventKind::StreamLive);
    assert_eq!(for_event.len(), 1);
    assert_eq!(for_event[0].0, id);
    assert_eq!(for_event[0].1, "https://example.invalid/hook");
    assert_eq!(for_event[0].2.as_deref(), Some(b"hmac-secret".as_slice()));

    assert!(
        store
            .webhooks_for(server::webhooks::EventKind::StreamOffline)
            .is_empty()
    );

    store.delete_webhook(id).unwrap();
    assert!(
        store
            .webhooks_for(server::webhooks::EventKind::StreamLive)
            .is_empty(),
        "a deleted webhook gets no further event"
    );
    assert!(store.list_webhooks().unwrap().is_empty());
}

#[test]
fn an_api_key_can_be_created_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("k.db"), true, false, false, None).unwrap();
    let (id, key) = store.create_api_key("ci", Permissions::Read).unwrap();
    let hash = store.snapshot().hash_key(&key.plaintext);
    let record = store.snapshot().api_key(&hash).cloned().unwrap();
    assert_eq!(record.permissions, Permissions::Read);
    assert_eq!(record.id, id, "the returned id is the row's id");
    store.delete_api_key(record.id).unwrap();
    assert!(store.snapshot().api_key(&hash).is_none());
}

#[test]
fn check_names_every_id_the_alias_import_would_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DELETE FROM stream_ids; \
         INSERT INTO stream_ids (id, publisher, player) VALUES \
         (11, 'token', 'token'), (12, 'app/fine', 'play_fine'), \
         (13, 'app/colon:id', 'play_colon'), (14, 'app/same', 'app/same'), \
         (15, 'app/first', 'play_first'), (16, 'other', 'app/first');",
    )
    .unwrap();
    drop(conn);

    let checked = server::db::check(&path, false, true, true).unwrap_err();
    let text = checked.to_string();
    for row in ["row 13 ", "row 14 ", "row 15 "] {
        assert!(text.contains(row), "{text}");
    }
    for row in ["row 11 ", "row 12 ", "row 16 "] {
        assert!(!text.contains(row), "{text}");
    }
    for id in ["app/colon:id", "app/same", "app/first"] {
        assert!(!text.contains(id), "{text}");
    }
    // The start stops at the same rows, and changes nothing.
    let refused = Store::open_with_compatibility(&path, false, true, false, None, true);
    assert_eq!(refused.unwrap_err().to_string(), text);

    // Without aliases nothing is in the way: every player keeps its stream.
    assert!(server::db::check(&path, false, true, false).is_ok());
    let (store, report) = Store::open(&path, false, true, false, None).unwrap();
    assert!(report.imported_sls);
    assert_eq!(store.snapshot().streams().len(), 6);
}

#[test]
fn check_reads_and_never_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);

    let report = server::db::check(&path, false, true, true).unwrap();
    assert!(report.sls_import_pending);
    assert_eq!(report.sls_publishers, 3);
    assert_eq!(report.sls_api_keys, 1);
    assert!(!report.imported_sls);

    // Nothing was imported or migrated, no backup and no key file was written.
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 0, "check must not migrate");
    let own_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
             AND name IN ('schema_meta', 'streams', 'player_keys')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(own_tables, 0, "check must not create the server schema");
    drop(conn);

    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains(".bak-")), "{names:?}");
    assert!(!names.contains(&"streams.key".to_string()), "{names:?}");
}

#[test]
fn check_reports_a_missing_database_without_creating_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.db");
    assert!(matches!(
        server::db::check(&path, false, true, false),
        Err(DbError::Missing { .. })
    ));
    assert!(!path.exists());
    assert!(
        server::db::check(&path, true, true, false)
            .unwrap()
            .would_create
    );
    assert!(!path.exists(), "check must not create the file");
}

#[test]
fn a_taken_player_key_rolls_back_the_whole_stream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("atomic.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let stats =
        || server::secret::generate_key(store.hasher(), server::secret::STATS_PREFIX).unwrap();
    let players = |keys: &[&str]| {
        keys.iter()
            .map(|k| server::db::PlayerKey::with_generated_stats(store.hasher(), k).unwrap())
            .collect::<Vec<_>>()
    };
    store
        .create_stream_with_stats_key(
            "live_first",
            None,
            None,
            None,
            None,
            1,
            None,
            None,
            stats(),
            &players(&["watch"]),
        )
        .unwrap();
    // The second stream asks for the same player key: nothing may be written.
    let err = store
        .create_stream_with_stats_key(
            "live_second",
            None,
            None,
            None,
            None,
            1,
            None,
            None,
            stats(),
            &players(&["own", "watch"]),
        )
        .unwrap_err();
    assert!(matches!(err, server::db::DbError::Conflict(_)), "{err}");
    assert!(
        store
            .snapshot()
            .stream_by_publisher("live_second")
            .is_none()
    );
    assert!(store.player_key_owner("own").unwrap().is_none());
    // The publisher key is still free.
    store
        .create_stream_with_stats_key(
            "live_second",
            None,
            None,
            None,
            None,
            1,
            None,
            None,
            stats(),
            &players(&["own"]),
        )
        .unwrap();
}

#[test]
fn a_lost_hashing_secret_refuses_to_start_instead_of_invalidating_every_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    drop(store);
    let secret = dir.path().join("streams.hashkey");
    assert!(secret.exists(), "the secret is created with the database");
    std::fs::remove_file(&secret).unwrap();
    let err = Store::open(&path, true, false, false, None).unwrap_err();
    assert!(err.to_string().contains("streams.hashkey"), "{err}");
    assert!(!secret.exists(), "no new secret is left behind");
}

#[test]
fn keys_still_verify_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    let (store, report) = Store::open(&path, true, false, false, None).unwrap();
    let admin = report.admin_key.unwrap().plaintext;
    drop(store);
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let snapshot = store.snapshot();
    assert!(snapshot.api_key(&snapshot.hash_key(&admin)).is_some());
}

#[test]
fn a_stats_key_equal_to_a_player_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("c.db"), true, false, false, None).unwrap();
    let (id, stream_stats) = store
        .create_stream("live_collision", None, None, None, None, 1, None, None)
        .unwrap();
    store
        .set_player_keys_generated(id, &["play_collision"])
        .unwrap();

    // A player key is accepted as a stats key, so a stats key with the same
    // text would resolve to two streams: the stream one and the player one.
    let stats = server::secret::supplied_stats_key(store.hasher(), "play_collision").unwrap();
    let err = store.set_stats_key(id, stats).unwrap_err();
    assert!(matches!(err, DbError::Conflict(_)), "{err}");
    let stats = server::secret::supplied_stats_key(store.hasher(), "play_collision").unwrap();
    let err = store
        .set_player_stats_key(id, "play_collision", stats)
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict(_)), "{err}");

    // The other direction: a player key equal to an existing stats key.
    let err = store
        .set_player_keys_generated(id, &[stream_stats.plaintext.as_str()])
        .unwrap_err();
    assert!(matches!(err, DbError::Conflict(_)), "{err}");

    // Nothing was written by the refused calls.
    assert!(
        store
            .snapshot()
            .stream_by_player("play_collision")
            .is_some()
    );
}

/// A failed SLS import is rolled back as a whole: the database keeps the SLS
/// state, so the next start imports again instead of tripping over the rows of
/// a half-finished one.
#[test]
fn a_failed_sls_import_is_rolled_back_and_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    // One row the importer cannot read: a BLOB is not text (a number would be
    // converted by the column's TEXT affinity and read fine).
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO stream_ids (publisher, player, description) \
         VALUES ('publish/live/poison', 'play/poison', x'00ff')",
        [],
    )
    .unwrap();
    drop(conn);

    let err = Store::open(&path, false, true, false, None).unwrap_err();
    assert!(matches!(err, DbError::Sqlite(_)), "{err}");

    // Nothing of the failed import is left behind: no rows, no marker.
    let conn = Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("streams"), 0, "a half import must not persist");
    assert_eq!(count("player_keys"), 0);
    // The SLS `api_keys` table is reused by the own schema, so it still holds
    // the fixture's row - but its hash must not have been re-marked as legacy.
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM api_keys WHERE key_hash LIKE 'sls-sha256:%'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "the legacy mark is written with the import"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM schema_meta WHERE key = 'sls_import'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0,
        "the import marker is written only with the rows"
    );
    // Remove the row that broke the import: the retry succeeds.
    conn.execute(
        "DELETE FROM stream_ids WHERE publisher = 'publish/live/poison'",
        [],
    )
    .unwrap();
    drop(conn);
    let (store, report) = Store::open(&path, false, true, false, None).unwrap();
    assert!(report.imported_sls);
    assert_eq!(report.streams, 3);
    assert_eq!(store.snapshot().streams().len(), 3);
}

#[test]
fn legacy_stats_modes_import_aliases_for_stats_without_enabling_alias_auth() {
    for mode in [LegacyStatsMode::LegacySls15, LegacyStatsMode::LegacySls10] {
        imports_aliases_for_stats_only(mode);
    }
}

fn imports_aliases_for_stats_only(mode: LegacyStatsMode) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("streams.db");
    sls_fixture(&path);
    let (store, report) =
        Store::open_with_legacy_compatibility(&path, false, true, true, None, false, mode).unwrap();
    assert!(report.imported_sls);
    assert_eq!(report.legacy_aliases_imported, 2);
    assert!(report.backup.as_ref().is_some_and(|p| p.exists()));
    let snapshot = store.snapshot();
    assert!(
        snapshot
            .stream_by_legacy_publisher_alias_for_stats("publish/live/feed1")
            .is_some(),
        "the legacy stats route resolves the imported alias"
    );
    let auth = auth_for(Arc::clone(&snapshot));
    assert!(matches!(
        auth.publisher(
            "publish/live/feed1",
            "127.0.0.1".parse().unwrap(),
            Instant::now()
        ),
        server::auth::PublisherAuth::UnknownKey
    ));
    assert!(!stats_resolves(&auth, "publish/live/feed1", true));
    drop(store);
    let (reopened, report2) =
        Store::open_with_legacy_compatibility(&path, false, true, true, None, false, mode).unwrap();
    assert!(!report2.imported_sls);
    assert_eq!(report2.legacy_aliases_imported, 0);
    assert_eq!(reopened.list_all_publisher_aliases().unwrap().len(), 2);
}
