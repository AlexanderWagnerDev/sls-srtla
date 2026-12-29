// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! SQLite storage: own schema, one-time SLS import, fail-closed startup.
//!
//! `DATABASE-AUTH-API.md` §1 is the contract. Three rules drive the design:
//!
//! 1. **Fail closed.** A missing, unreadable or corrupt database aborts startup with
//!    exit code 78. SLS' habit of falling back to `/tmp/streams.db` is the failure
//!    this replaces.
//! 2. **Read-only import.** The SLS schema is read once and never written. After
//!    the import the direction is one-way.
//! 3. **No I/O in the media path.** The media threads only ever touch the
//!    `AuthSnapshot`; this module owns the single writer.

use crate::audit::AuditLog;
use crate::config::LegacyStatsMode;
use crate::secret::{self, API_PREFIX, GeneratedKey, STATS_PREFIX, SecretBox, SecretError};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Schema version this binary understands.
///
/// Stays at 1 during pre-release: there is no production database whose schema
/// is a compatibility contract yet. New columns are added in place on open.
pub const SCHEMA_VERSION: i64 = 1;
/// Key in `schema_meta` that records a completed SLS import.
pub const IMPORT_MARKER: &str = "sls_import";

/// A stream definition, as the auth layer needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDef {
    pub id: i64,
    pub publisher_key: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub stats_key_hash: String,
    pub stats_key_hint: String,
    /// Encrypted passphrase; decrypted only inside the listen callback.
    pub passphrase_enc: Option<Vec<u8>>,
    pub max_bitrate_kbps: Option<u32>,
    pub max_players: Option<usize>,
    pub takeover: i32,
    pub active: bool,
    pub player_keys: Vec<PlayerKey>,
}

/// One player key with the stats key that belongs to it.
///
/// The stats key itself is never stored: only its HMAC-SHA-256 hash and a short
/// hint for display, exactly like the stream's stats key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerKey {
    /// The player key. It is also accepted as a stats key when
    /// `api.player_key_as_stats_key` is on.
    pub key: String,
    pub stats_key_hash: String,
    pub stats_key_hint: String,
}

impl PlayerKey {
    /// Build a player entry with a freshly generated stats key.
    ///
    /// Returns the entry and the generated key, whose plaintext is shown once
    /// and never stored.
    ///
    /// # Errors
    /// Returns an error when the OS CSPRNG is unavailable.
    pub fn generated(
        hasher: &secret::KeyHasher,
        key: &str,
    ) -> Result<(Self, GeneratedKey), SecretError> {
        let stats = secret::generate_key(hasher, STATS_PREFIX)?;
        let entry = Self {
            key: key.to_string(),
            stats_key_hash: stats.hash_hex.clone(),
            stats_key_hint: stats.hint.clone(),
        };
        Ok((entry, stats))
    }

    /// Like [`PlayerKey::generated`], but the plaintext is discarded: for
    /// imports, backfills, tests and benchmarks, which never show it.
    ///
    /// # Errors
    /// Returns an error when the OS CSPRNG is unavailable.
    pub fn with_generated_stats(
        hasher: &secret::KeyHasher,
        key: &str,
    ) -> Result<Self, SecretError> {
        Self::generated(hasher, key).map(|(entry, _)| entry)
    }
}

/// Upper bound on aliases kept for one stream.
pub const MAX_PUBLISHER_ALIASES_PER_STREAM: usize = 64;

/// A stored legacy publisher alias, safe for management responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherAlias {
    pub id: i64,
    pub alias_hint: String,
    pub created_at: String,
}

impl StreamDef {
    /// Whether the definition has a player key with this value.
    #[must_use]
    pub fn has_player(&self, key: &str) -> bool {
        self.player_keys.iter().any(|p| p.key == key)
    }
}

/// An API key row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub id: i64,
    pub name: String,
    pub permissions: Permissions,
    pub active: bool,
    pub last_used: Option<String>,
}

/// Permission level, matching SLS' `api_keys.permissions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permissions {
    Read,
    Write,
    Admin,
}

impl Permissions {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Permissions::Read),
            "write" => Some(Permissions::Write),
            "admin" => Some(Permissions::Admin),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Permissions::Read => "read",
            Permissions::Write => "write",
            Permissions::Admin => "admin",
        }
    }

    /// True when `self` is at least `required`.
    #[must_use]
    pub fn allows(self, required: Self) -> bool {
        self >= required
    }
}

/// The in-memory snapshot the media path reads (`DB-004`).
#[derive(Debug)]
pub struct AuthSnapshot {
    /// Hashes presented API and stats keys the way the stored ones were hashed.
    hasher: Arc<secret::KeyHasher>,
    streams: Vec<Arc<StreamDef>>,
    stats_keys: Vec<(String, i64)>,
    /// Stats-key hashes of the players, each resolving to its stream.
    player_stats_keys: Vec<(String, i64)>,
    api_keys: Vec<(String, ApiKey)>,
    /// What a presented stats key resolves to, see [`StatsIndex`].
    stats_index: StatsIndex,
    /// Whether legacy publisher aliases are consulted after regular keys miss.
    legacy_publisher_aliases_enabled: bool,
    /// Whether the legacy `/stats/{id}` routes may resolve stored aliases
    /// without enabling alias authentication.
    legacy_stats_publisher_aliases_enabled: bool,
    /// Exact, case-sensitive alias digests resolving to canonical streams.
    legacy_publisher_aliases: HashMap<secret::KeyDigest, LegacyAliasTarget>,
    /// Stored rows retained so a hasher or stream rebuild can reindex them.
    legacy_publisher_alias_rows: Vec<(i64, i64, String)>,
    /// `PRAGMA data_version` at the time of the snapshot.
    pub data_version: i64,
    /// Position in the order the store built its snapshots, so that a late
    /// publication cannot put an older one back (see `Auth::reload`).
    pub(crate) generation: u64,
}

#[derive(Debug)]
struct LegacyAliasTarget {
    id: i64,
    stream: Arc<StreamDef>,
}

/// Streams by the keyed hash of every key `/stats` accepts.
///
/// The lookup key is the HMAC-SHA-256 of the presented key under the server's
/// secret ([`secret::KeyHasher`]). A caller cannot predict that value, so how
/// long the map takes to compare it tells nothing about a stored key, and one
/// lookup, unlike a scan, does not take longer with more streams.
#[derive(Debug, Default)]
struct StatsIndex {
    /// Stream stats keys and the players' own stats keys.
    stats_keys: HashMap<secret::KeyDigest, Arc<StreamDef>>,
    /// The player keys themselves (`api.player_key_as_stats_key` and the
    /// SLS 1.5.2 legacy stats lookup).
    player_keys: HashMap<secret::KeyDigest, Arc<StreamDef>>,
    /// Canonical publisher keys for O(1) stats lookups.
    publisher_keys: HashMap<secret::KeyDigest, Arc<StreamDef>>,
}

impl StatsIndex {
    fn build(hasher: &secret::KeyHasher, streams: &[Arc<StreamDef>]) -> Self {
        let mut index = Self::default();
        // Stream keys first: a player's entry wins if a hash is there twice.
        for stream in streams {
            if let Some(digest) = secret::parse_digest(&stream.stats_key_hash) {
                index.stats_keys.insert(digest, Arc::clone(stream));
            }
            index
                .publisher_keys
                .insert(hasher.digest(&stream.publisher_key), Arc::clone(stream));
        }
        for stream in streams {
            for player in &stream.player_keys {
                if let Some(digest) = secret::parse_digest(&player.stats_key_hash) {
                    index.stats_keys.insert(digest, Arc::clone(stream));
                }
                index
                    .player_keys
                    .insert(hasher.digest(&player.key), Arc::clone(stream));
            }
        }
        index
    }
}

impl Default for AuthSnapshot {
    /// An empty snapshot with a throwaway hashing secret: nothing hashed with
    /// it is ever stored. [`Store`] builds its snapshots with its own secret.
    fn default() -> Self {
        Self {
            hasher: Arc::new(secret::KeyHasher::ephemeral()),
            streams: Vec::new(),
            stats_keys: Vec::new(),
            player_stats_keys: Vec::new(),
            api_keys: Vec::new(),
            stats_index: StatsIndex::default(),
            legacy_publisher_aliases_enabled: false,
            legacy_stats_publisher_aliases_enabled: false,
            legacy_publisher_aliases: HashMap::new(),
            legacy_publisher_alias_rows: Vec::new(),
            data_version: 0,
            generation: 0,
        }
    }
}

impl AuthSnapshot {
    /// The hasher the stored key hashes were made with.
    #[must_use]
    pub fn hasher(&self) -> &secret::KeyHasher {
        &self.hasher
    }

    /// Use another hashing secret (tests and [`Store::reload`]).
    #[must_use]
    pub fn with_hasher(mut self, hasher: Arc<secret::KeyHasher>) -> Self {
        self.hasher = hasher;
        self.stats_index = StatsIndex::build(&self.hasher, &self.streams);
        self.rebuild_legacy_publisher_aliases();
        self
    }

    /// Hash a key the way this snapshot's stored hashes were made.
    #[must_use]
    pub fn hash_key(&self, key: &str) -> String {
        self.hasher.hash(key)
    }

    /// Find a stream by its publisher key.
    #[must_use]
    pub fn stream_by_publisher(&self, key: &str) -> Option<&StreamDef> {
        self.streams
            .iter()
            .find(|s| s.publisher_key == key)
            .map(Arc::as_ref)
    }

    /// Find a stream by its canonical publisher key through the precomputed
    /// digest index (O(1), no scan over streams).
    #[must_use]
    pub fn stream_by_publisher_indexed(&self, key: &str) -> Option<&StreamDef> {
        self.stats_index
            .publisher_keys
            .get(&self.hasher.digest(key))
            .map(Arc::as_ref)
    }

    /// Find a stream by one of its player keys through the precomputed digest
    /// index. Used by the SLS 1.5.2 legacy stats lookup.
    #[must_use]
    pub fn stream_by_player_key_indexed(&self, key: &str) -> Option<&StreamDef> {
        self.stats_index
            .player_keys
            .get(&self.hasher.digest(key))
            .map(Arc::as_ref)
    }

    /// Find a stream by an exact legacy publisher alias and return its row id too.
    /// Disabled compatibility returns before hashing or touching the index.
    #[must_use]
    pub fn stream_by_legacy_publisher_alias(&self, key: &str) -> Option<(i64, &StreamDef)> {
        if !self.legacy_publisher_aliases_enabled {
            return None;
        }
        let digest = self.hasher.digest(key);
        self.legacy_publisher_aliases
            .get(&digest)
            .map(|target| (target.id, target.stream.as_ref()))
    }

    /// Whether a legacy publisher alias row still resolves for `stream_id`.
    ///
    /// The accept path rechecks a hook result against this before handing the
    /// publisher to a worker, so revoking an alias during the handshake refuses
    /// the pending connection.
    #[must_use]
    pub fn has_legacy_publisher_alias(&self, stream_id: i64, alias_id: i64) -> bool {
        self.legacy_publisher_alias_rows
            .iter()
            .any(|(sid, aid, _)| *sid == stream_id && *aid == alias_id)
    }

    /// Resolve a legacy publisher alias for the opt-in legacy stats routes.
    /// This is gated by `legacy_stats_mode`, independent of whether
    /// aliases are accepted as publisher credentials.
    #[must_use]
    pub fn stream_by_legacy_publisher_alias_for_stats(&self, key: &str) -> Option<&StreamDef> {
        if !self.legacy_stats_publisher_aliases_enabled {
            return None;
        }
        let digest = self.hasher.digest(key);
        self.legacy_publisher_aliases
            .get(&digest)
            .map(|target| target.stream.as_ref())
    }

    /// Find a stream by one of its player keys.
    #[must_use]
    pub fn stream_by_player(&self, key: &str) -> Option<&StreamDef> {
        self.streams
            .iter()
            .find(|s| s.has_player(key))
            .map(Arc::as_ref)
    }

    /// The stream a key presented on `/stats` belongs to: its stats key, a
    /// player's own stats key or, with `player_keys`, a player key.
    #[must_use]
    pub fn stream_by_stats_key(&self, key: &str, player_keys: bool) -> Option<&Arc<StreamDef>> {
        let digest = self.hasher.digest(key);
        // Both maps are always asked, so which kind of key matched does not show.
        let stats = self.stats_index.stats_keys.get(&digest);
        let player = self.stats_index.player_keys.get(&digest);
        player.filter(|_| player_keys).or(stats)
    }

    /// Resolve a stats key hash to the stream id.
    ///
    /// The caller passes an already-computed hash; comparing it through
    /// `KeyHasher::verify` would hash it a second time and never match.
    #[must_use]
    pub fn stats_stream_id(&self, hash_hex: &str) -> Option<i64> {
        self.stats_keys
            .iter()
            .find(|(h, _)| secret::constant_time_eq(h, hash_hex))
            .map(|(_, id)| *id)
    }

    /// Resolve a player's own stats key hash to the stream id.
    #[must_use]
    pub fn player_stats_stream_id(&self, hash_hex: &str) -> Option<i64> {
        self.player_stats_keys
            .iter()
            .find(|(h, _)| secret::constant_time_eq(h, hash_hex))
            .map(|(_, id)| *id)
    }

    /// Resolve an API key hash to its record.
    #[must_use]
    pub fn api_key(&self, hash_hex: &str) -> Option<&ApiKey> {
        self.api_keys
            .iter()
            .find(|(h, _)| secret::constant_time_eq(h, hash_hex))
            .map(|(_, k)| k)
    }

    /// Resolve a presented key against the API keys imported from SLS, whose
    /// stored hash is still the plain SHA-256 form ([`secret::LEGACY_SLS_PREFIX`]).
    /// Every legacy entry is compared, so the count cannot leak through timing.
    #[must_use]
    pub fn legacy_api_key(&self, presented: &str) -> Option<&ApiKey> {
        if !self
            .api_keys
            .iter()
            .any(|(h, _)| h.starts_with(secret::LEGACY_SLS_PREFIX))
        {
            return None;
        }
        let legacy = secret::legacy_sls_hash(presented);
        let mut found = None;
        for (h, k) in &self.api_keys {
            if secret::constant_time_eq(h, &legacy) && found.is_none() {
                found = Some(k);
            }
        }
        found
    }

    /// Every stream definition.
    #[must_use]
    pub fn streams(&self) -> &[Arc<StreamDef>] {
        &self.streams
    }

    /// Stream count, for metrics.
    #[must_use]
    pub fn len(&self) -> usize {
        self.streams.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// Replace the stream definitions (builders for tests and `reload`).
    #[must_use]
    pub fn with_streams(mut self, streams: Vec<StreamDef>) -> Self {
        self.stats_keys = streams
            .iter()
            .map(|s| (s.stats_key_hash.clone(), s.id))
            .collect();
        self.player_stats_keys = streams
            .iter()
            .flat_map(|s| {
                s.player_keys
                    .iter()
                    .map(move |p| (p.stats_key_hash.clone(), s.id))
            })
            .collect();
        self.streams = streams.into_iter().map(Arc::new).collect();
        self.stats_index = StatsIndex::build(&self.hasher, &self.streams);
        self.rebuild_legacy_publisher_aliases();
        self
    }

    /// Replace the exact legacy alias rows. Each tuple is stream id, alias id
    /// and the stored HMAC-SHA-256 hex; no plaintext alias enters a snapshot.
    #[must_use]
    pub fn with_legacy_publisher_aliases(
        mut self,
        enabled: bool,
        rows: Vec<(i64, i64, String)>,
    ) -> Self {
        self.legacy_publisher_aliases_enabled = enabled;
        self.legacy_publisher_alias_rows = if enabled { rows } else { Vec::new() };
        self.rebuild_legacy_publisher_aliases();
        self
    }

    /// Enable alias resolution only for the legacy stats modes. It does not
    /// enable alias authentication.
    #[must_use]
    pub fn with_legacy_stats_publisher_aliases(mut self, rows: Vec<(i64, i64, String)>) -> Self {
        self.legacy_stats_publisher_aliases_enabled = true;
        self.legacy_publisher_alias_rows = rows;
        self.rebuild_legacy_publisher_aliases();
        self
    }

    fn rebuild_legacy_publisher_aliases(&mut self) {
        self.legacy_publisher_aliases.clear();
        if !(self.legacy_publisher_aliases_enabled || self.legacy_stats_publisher_aliases_enabled) {
            return;
        }
        for (stream_id, alias_id, hash) in &self.legacy_publisher_alias_rows {
            let Some(stream) = self.streams.iter().find(|s| s.id == *stream_id) else {
                continue;
            };
            let Some(digest) = secret::parse_digest(hash) else {
                continue;
            };
            self.legacy_publisher_aliases.insert(
                digest,
                LegacyAliasTarget {
                    id: *alias_id,
                    stream: Arc::clone(stream),
                },
            );
        }
    }

    /// Add one API key.
    #[must_use]
    pub fn with_api_key(mut self, hash_hex: String, key: ApiKey) -> Self {
        self.api_keys.push((hash_hex, key));
        self
    }

    /// Raw (hash, key) pairs. The hash never leaves the process; the API only uses
    /// the record.
    #[must_use]
    pub fn raw_api_keys(&self) -> Vec<(String, ApiKey)> {
        self.api_keys.clone()
    }
}

/// Storage failures.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("{path}: {source}")]
    Open {
        path: PathBuf,
        source: rusqlite::Error,
    },
    #[error("database {path} does not exist and create_if_missing is off")]
    Missing { path: PathBuf },
    #[error("the parent directory of {path} does not exist")]
    NoDirectory { path: PathBuf },
    #[error("database integrity check failed: {0}")]
    Corrupt(String),
    #[error("database schema version {found} is newer than this binary ({expected})")]
    TooNew { found: i64, expected: i64 },
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Secret(#[from] SecretError),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
}

/// Result of opening the database.
#[derive(Debug, Clone)]
pub struct OpenReport {
    /// The file existed before this process created it.
    pub existed: bool,
    /// An SLS database was imported during this start.
    pub imported_sls: bool,
    /// Number of streams after the import.
    pub streams: usize,
    /// Number of API keys after the import.
    pub api_keys: usize,
    /// Legacy publisher aliases written during the SLS import.
    pub legacy_aliases_imported: usize,
    /// Backup file written before the import.
    pub backup: Option<PathBuf>,
    /// A freshly generated admin key, to be printed exactly once.
    pub admin_key: Option<GeneratedKey>,
}

/// What `--check` found. It never changes the database.
#[derive(Debug, Default)]
pub struct CheckReport {
    /// The file was missing and `create_if_missing` is on.
    pub would_create: bool,
    /// Streams in this server's schema, when it exists.
    pub streams: usize,
    /// API keys in this server's schema, when it exists.
    pub api_keys: usize,
    /// The one-way SLS import already ran.
    pub imported_sls: bool,
    /// Starting would import the SLS tables now.
    pub sls_import_pending: bool,
    /// Publishers and API keys the import would carry over.
    pub sls_publishers: usize,
    pub sls_api_keys: usize,
}

/// Inspect a database without creating, migrating or importing anything.
///
/// [`Store::open`] performs the one-way SLS import and mints the admin key, so
/// `--check` must not use it. This function only reads.
///
/// # Errors
/// Same conditions as [`Store::open`]: a missing file (unless it would be
/// created), corruption, a schema newer than this binary, or, with
/// `import_legacy_aliases`, SLS publisher ids the pending import would refuse.
pub fn check(
    path: &Path,
    create_if_missing: bool,
    import_sls: bool,
    import_legacy_aliases: bool,
) -> Result<CheckReport, DbError> {
    if !path.exists() {
        if create_if_missing {
            return Ok(CheckReport {
                would_create: true,
                ..CheckReport::default()
            });
        }
        return Err(DbError::Missing {
            path: path.to_path_buf(),
        });
    }

    // Read-only first. A WAL database whose -shm is gone needs a read-write
    // handle; SQLite then recreates the index file, but no data is written.
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .or_else(|_| Connection::open(path))
    .map_err(|source| DbError::Open {
        path: path.to_path_buf(),
        source,
    })?;

    let integrity: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(DbError::Corrupt(integrity));
    }
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if user_version > SCHEMA_VERSION {
        return Err(DbError::TooNew {
            found: user_version,
            expected: SCHEMA_VERSION,
        });
    }

    let count = |table: &str| -> Result<usize, rusqlite::Error> {
        if table_exists(&conn, table)? {
            let n: i64 =
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            Ok(n as usize)
        } else {
            Ok(0)
        }
    };

    let imported_sls = if table_exists(&conn, "schema_meta")? {
        conn.query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            params![IMPORT_MARKER],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .is_some()
    } else {
        false
    };
    let sls_import_pending =
        import_sls && table_exists(&conn, "stream_ids")? && !imported_sls && user_version == 0;

    let mut report = CheckReport {
        would_create: false,
        streams: count("streams")?,
        api_keys: count("api_keys")?,
        imported_sls,
        sls_import_pending,
        sls_publishers: 0,
        sls_api_keys: 0,
    };
    if sls_import_pending {
        ensure_sls_credentials_importable(&conn)?;
        if import_legacy_aliases {
            ensure_sls_aliases_importable(&conn)?;
        }
        report.sls_publishers = conn.query_row(
            "SELECT COUNT(DISTINCT publisher) FROM stream_ids",
            [],
            |r| r.get::<_, i64>(0),
        )? as usize;
        report.sls_api_keys = count("api_keys")?;
    }
    Ok(report)
}

/// Access log rows deleted per step of the retention.
const PRUNE_STEP: u32 = 5_000;

/// The store: one connection behind a mutex, plus a swappable snapshot.
#[derive(Debug)]
pub struct Store {
    /// Access log rows and `last_used` updates, written in the background. First,
    /// so that dropping the store finishes them before the connection closes.
    audit: AuditLog,
    /// When each API key's `last_used` was last queued.
    keys_used: Mutex<HashMap<i64, Instant>>,
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
    /// Hashes API and stats keys; its secret lives next to the database.
    hasher: Arc<secret::KeyHasher>,
    snapshot: arc_swap::ArcSwap<AuthSnapshot>,
    /// Restart-level compatibility switch; alias rows live in SQLite either way.
    legacy_publisher_aliases_enabled: AtomicBool,
    /// Restart-level legacy stats mode selected at startup.
    legacy_stats_mode: LegacyStatsMode,
    /// The active webhook rows, so that an event on a media thread neither
    /// waits for the database lock nor reads the disk.
    webhooks: arc_swap::ArcSwap<Vec<Arc<WebhookRow>>>,
    /// The last read of the webhook rows failed, so `webhooks` may be outdated.
    webhooks_stale: AtomicBool,
    /// The last rebuild of `snapshot` failed, so a committed change (a revoked
    /// alias, say) may be missing from it.
    auth_stale: AtomicBool,
    /// Counts the snapshots built, see [`AuthSnapshot::generation`].
    auth_generation: AtomicU64,
}

/// An active webhook as stored, its secret still encrypted.
#[derive(Debug)]
struct WebhookRow {
    subscription: crate::webhooks::Subscription,
    secret_enc: Option<Vec<u8>>,
}

impl WebhookRow {
    fn new(id: i64, url: String, events: &str, secret_enc: Option<Vec<u8>>) -> Self {
        Self {
            subscription: crate::webhooks::Subscription {
                id,
                url,
                events: events.split(',').map(str::to_string).collect(),
                active: true,
            },
            secret_enc,
        }
    }
}

impl Store {
    /// Open (or refuse) the database and migrate it.
    ///
    /// # Errors
    /// Fails when the file is missing and `create_if_missing` is off, when the
    /// directory is missing, when SQLite reports corruption, or when the schema is
    /// newer than this binary.
    pub fn open(
        path: &Path,
        create_if_missing: bool,
        import_sls: bool,
        backup_before_import: bool,
        admin_key_file: Option<&Path>,
    ) -> Result<(Arc<Self>, OpenReport), DbError> {
        Self::open_with_compatibility(
            path,
            create_if_missing,
            import_sls,
            backup_before_import,
            admin_key_file,
            false,
        )
    }

    /// Open the database with the restart-level legacy alias compatibility mode.
    ///
    /// # Errors
    /// Same as [`Store::open`].
    pub fn open_with_compatibility(
        path: &Path,
        create_if_missing: bool,
        import_sls: bool,
        backup_before_import: bool,
        admin_key_file: Option<&Path>,
        legacy_publisher_aliases: bool,
    ) -> Result<(Arc<Self>, OpenReport), DbError> {
        Self::open_with_legacy_compatibility(
            path,
            create_if_missing,
            import_sls,
            backup_before_import,
            admin_key_file,
            legacy_publisher_aliases,
            LegacyStatsMode::Disabled,
        )
    }

    /// Open the database with the restart-level legacy stat and alias modes.
    ///
    /// # Errors
    /// Same as [`Store::open`].
    pub fn open_with_legacy_compatibility(
        path: &Path,
        create_if_missing: bool,
        import_sls: bool,
        backup_before_import: bool,
        admin_key_file: Option<&Path>,
        legacy_publisher_aliases: bool,
        legacy_stats_mode: LegacyStatsMode,
    ) -> Result<(Arc<Self>, OpenReport), DbError> {
        let existed = path.exists();
        if !existed {
            if !create_if_missing {
                return Err(DbError::Missing {
                    path: path.to_path_buf(),
                });
            }
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                return Err(DbError::NoDirectory {
                    path: path.to_path_buf(),
                });
            }
        }

        if !existed {
            ensure_private_new_file(path)?;
        }
        let conn = Connection::open(path).map_err(|source| DbError::Open {
            path: path.to_path_buf(),
            source,
        })?;
        conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;")?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(DbError::Corrupt(check));
        }

        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version > SCHEMA_VERSION {
            return Err(DbError::TooNew {
                found: user_version,
                expected: SCHEMA_VERSION,
            });
        }

        let mut report = OpenReport {
            existed,
            imported_sls: false,
            streams: 0,
            api_keys: 0,
            legacy_aliases_imported: 0,
            backup: None,
            admin_key: None,
        };

        // An SLS database has `stream_ids` and no `schema_meta`. Check every
        // refusal before changing anything on disk: even the persistent WAL
        // switch and the key file are side effects a refused database must not
        // get.
        let has_schema_meta = table_exists(&conn, "schema_meta")?;
        let has_sls = table_exists(&conn, "stream_ids")?;
        let already_imported = if has_schema_meta {
            conn.query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![IMPORT_MARKER],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some()
        } else {
            false
        };
        let import_sls_now = import_sls && has_sls && !already_imported && user_version == 0;
        // Both legacy stats modes resolve the old publisher paths. Store
        // those aliases for them too, while only the alias switch enables
        // alias authentication.
        let import_legacy_aliases = legacy_publisher_aliases || legacy_stats_mode.is_enabled();
        if import_sls_now {
            ensure_sls_credentials_importable(&conn)?;
            if import_legacy_aliases {
                ensure_sls_aliases_importable(&conn)?;
            }
        }

        // `journal_mode` returns the mode, so it cannot use `execute`.
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(DbError::Invalid(format!(
                "could not enable WAL (SQLite answered {mode}); the database is on a filesystem that does not support it"
            )));
        }
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;

        // The key-hashing secret belongs to the database: created with it, and
        // never recreated under one that already holds our keys (that would
        // silently invalidate every API and stats key).
        let hash_key_path = path.with_extension("hashkey");
        let had_own_schema = has_schema_meta;
        let (hasher, hasher_created) = secret::KeyHasher::from_key_file(&hash_key_path, true)?;
        if hasher_created && had_own_schema {
            let stored_keys: i64 = conn.query_row(
                "SELECT (SELECT COUNT(*) FROM api_keys) + (SELECT COUNT(*) FROM streams)",
                [],
                |r| r.get(0),
            )?;
            let aliases: i64 = if table_exists(&conn, "publisher_aliases")? {
                conn.query_row("SELECT COUNT(*) FROM publisher_aliases", [], |r| r.get(0))?
            } else {
                0
            };
            if stored_keys + aliases > 0 {
                let _ = std::fs::remove_file(&hash_key_path);
                return Err(DbError::Invalid(format!(
                    "{} is missing but {} already holds API, stats or publisher alias keys hashed with it; \
                     restore the file from the backup of this database",
                    hash_key_path.display(),
                    path.display()
                )));
            }
        }
        let hasher = Arc::new(hasher);

        if import_sls_now {
            // Before anything is written: a refused database stays usable by
            // the old server, down to its own `access_logs` table.
            if backup_before_import && existed {
                report.backup = Some(backup_database(path)?);
            }
            create_schema(&conn)?;
            // The rows and the marker in one transaction: a failure in the middle
            // (a corrupt row, a full disk) must leave the SLS database as it was,
            // so the next start retries instead of tripping over a half import.
            let tx = conn.unchecked_transaction()?;
            let (streams, keys, aliases) = import_sls_rows(&tx, &hasher, import_legacy_aliases)?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta(key, value) VALUES (?1, ?2)",
                params![IMPORT_MARKER, format!("sls-imported:{streams}:{keys}")],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('origin', 'sls-1.5.2')",
                [],
            )?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            report.imported_sls = true;
            report.legacy_aliases_imported = aliases;
            tracing::info!(
                streams,
                api_keys = keys,
                legacy_aliases = aliases,
                "imported the SLS database into the server schema"
            );
        } else {
            create_schema(&conn)?;
            if user_version < SCHEMA_VERSION {
                conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
        }

        // A database from an older version, or one whose player rows predate
        // the per-player stats key, gets one generated per player here. The
        // plaintext is discarded by design.
        let backfilled = backfill_player_stats_keys(&conn, &hasher)?;
        if backfilled > 0 {
            tracing::info!(
                players = backfilled,
                "generated a stats key for existing players"
            );
        }

        // First start with no API key at all: generate an admin key and show it
        // once. A configured key file wins, so the service manager can inject a secret.
        let api_key_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM api_keys", [], |r| r.get(0))?;
        if api_key_count == 0 {
            let generated = match admin_key_file {
                Some(file) => {
                    let text = std::fs::read_to_string(file)?;
                    let plaintext = text.trim().to_string();
                    if plaintext.len() < 24 {
                        return Err(DbError::Invalid(format!(
                            "{}: admin key is shorter than 24 characters",
                            file.display()
                        )));
                    }
                    GeneratedKey {
                        hash_hex: hasher.hash(&plaintext),
                        hint: plaintext.chars().take(6).collect(),
                        plaintext,
                    }
                }
                None => secret::generate_key(&hasher, API_PREFIX)?,
            };
            conn.execute(
                "INSERT INTO api_keys(key_hash, name, permissions, active) VALUES (?1, 'admin', 'admin', 1)",
                params![generated.hash_hex],
            )?;
            // A key loaded from admin_key_file is not freshly generated: never
            // expose it through the one-time stderr print.
            if admin_key_file.is_none() {
                report.admin_key = Some(generated);
            }
        }

        report.streams =
            conn.query_row("SELECT COUNT(*) FROM streams", [], |r| r.get::<_, i64>(0))? as usize;
        report.api_keys =
            conn.query_row("SELECT COUNT(*) FROM api_keys", [], |r| r.get::<_, i64>(0))? as usize;

        let conn = Arc::new(Mutex::new(conn));
        let store = Arc::new(Self {
            audit: AuditLog::spawn(Arc::clone(&conn))?,
            keys_used: Mutex::new(HashMap::new()),
            conn,
            path: path.to_path_buf(),
            hasher,
            snapshot: arc_swap::ArcSwap::from_pointee(AuthSnapshot::default()),
            legacy_publisher_aliases_enabled: AtomicBool::new(legacy_publisher_aliases),
            legacy_stats_mode,
            webhooks: arc_swap::ArcSwap::default(),
            webhooks_stale: AtomicBool::new(false),
            auth_stale: AtomicBool::new(false),
            auth_generation: AtomicU64::new(0),
        });
        // The snapshot must be built *after* the admin key insert above, otherwise
        // the first start would hand out a key that the running process cannot
        // authenticate.
        store.reload()?;
        Ok((store, report))
    }

    /// Rebuild everything held in memory from the database.
    ///
    /// # Errors
    /// Propagates SQLite failures. What could be read counts even so: a revoked
    /// key must not stay valid because the webhooks cannot be read.
    pub fn reload(&self) -> Result<(), DbError> {
        let auth = self.reload_auth();
        let webhooks = self.reload_webhooks();
        self.webhooks_stale
            .store(webhooks.is_err(), Ordering::Relaxed);
        auth.and(webhooks)
    }

    /// Whether the webhook rows still have to be read again.
    #[must_use]
    pub fn webhooks_stale(&self) -> bool {
        self.webhooks_stale.load(Ordering::Relaxed)
    }

    /// Whether the snapshot of streams and keys still has to be built again.
    #[must_use]
    pub fn auth_stale(&self) -> bool {
        self.auth_stale.load(Ordering::Relaxed)
    }

    /// Rebuild the snapshot of streams and keys; the previous one stays on error
    /// and is marked stale, so the maintenance tick tries again.
    fn reload_auth(&self) -> Result<(), DbError> {
        // Held to the end: snapshots are built, numbered and marked in one order.
        let conn = self.conn.lock();
        let built = self.build_auth(&conn);
        self.auth_stale.store(built.is_err(), Ordering::Relaxed);
        built
    }

    fn build_auth(&self, conn: &Connection) -> Result<(), DbError> {
        let data_version: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;

        let mut streams: Vec<StreamDef> = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT id, publisher_key, name, description, stats_key_hash, stats_key_hint, \
                 passphrase_enc, max_bitrate_kbps, max_players, takeover, active \
                 FROM streams WHERE active = 1 ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(StreamDef {
                    id: r.get(0)?,
                    publisher_key: r.get(1)?,
                    name: r.get(2)?,
                    description: r.get(3)?,
                    stats_key_hash: r.get(4)?,
                    stats_key_hint: r.get(5)?,
                    passphrase_enc: r.get(6)?,
                    max_bitrate_kbps: r.get::<_, Option<i64>>(7)?.map(|v| v as u32),
                    max_players: r.get::<_, Option<i64>>(8)?.map(|v| v as usize),
                    takeover: r.get(9)?,
                    active: r.get::<_, i64>(10)? != 0,
                    player_keys: Vec::new(),
                })
            })?;
            for row in rows {
                streams.push(row?);
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT stream_id, player_key, stats_key_hash, stats_key_hint \
                 FROM player_keys ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    PlayerKey {
                        key: r.get(1)?,
                        stats_key_hash: r.get(2)?,
                        stats_key_hint: r.get(3)?,
                    },
                ))
            })?;
            for row in rows {
                let (stream_id, player) = row?;
                if let Some(s) = streams.iter_mut().find(|s| s.id == stream_id) {
                    s.player_keys.push(player);
                }
            }
        }
        let stats_keys: Vec<(String, i64)> = {
            let mut stmt =
                conn.prepare("SELECT stats_key_hash, id FROM streams WHERE active = 1")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        let player_stats_keys: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT pk.stats_key_hash, pk.stream_id FROM player_keys pk \
                 JOIN streams s ON s.id = pk.stream_id WHERE s.active = 1",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        let api_keys: Vec<(String, ApiKey)> = {
            let mut stmt = conn
                .prepare("SELECT key_hash, id, name, permissions, active, last_used FROM api_keys WHERE active = 1")?;
            let rows = stmt.query_map([], |r| {
                let permissions: String = r.get(3)?;
                Ok((
                    r.get::<_, String>(0)?,
                    ApiKey {
                        id: r.get(1)?,
                        name: r.get(2)?,
                        permissions: Permissions::parse(&permissions).unwrap_or(Permissions::Read),
                        active: r.get::<_, i64>(4)? != 0,
                        last_used: r.get(5)?,
                    },
                ))
            })?;
            rows.collect::<Result<_, _>>()?
        };

        let legacy_publisher_aliases_enabled = self
            .legacy_publisher_aliases_enabled
            .load(Ordering::Relaxed);
        let legacy_stats_publisher_aliases_enabled = self.legacy_stats_mode.is_enabled();
        let legacy_publisher_alias_rows: Vec<(i64, i64, String)> =
            if legacy_publisher_aliases_enabled || legacy_stats_publisher_aliases_enabled {
                let mut stmt = conn.prepare(
                    "SELECT pa.stream_id, pa.id, pa.alias_hash FROM publisher_aliases pa \
                     JOIN streams s ON s.id = pa.stream_id WHERE s.active = 1 ORDER BY pa.id",
                )?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                rows.collect::<Result<_, _>>()?
            } else {
                Vec::new()
            };

        let streams: Vec<_> = streams.into_iter().map(Arc::new).collect();
        let mut snapshot = AuthSnapshot {
            hasher: Arc::clone(&self.hasher),
            stats_index: StatsIndex::build(&self.hasher, &streams),
            streams,
            stats_keys,
            player_stats_keys,
            api_keys,
            legacy_publisher_aliases_enabled,
            legacy_stats_publisher_aliases_enabled,
            legacy_publisher_aliases: HashMap::new(),
            legacy_publisher_alias_rows,
            data_version,
            generation: self.auth_generation.fetch_add(1, Ordering::Relaxed) + 1,
        };
        snapshot.rebuild_legacy_publisher_aliases();
        self.snapshot.store(Arc::new(snapshot));
        Ok(())
    }

    /// Set the restart-level legacy alias switch and rebuild the snapshot.
    ///
    /// # Errors
    /// Propagates SQLite failures; the previous switch and snapshot stay on error.
    pub fn set_legacy_publisher_aliases_enabled(&self, enabled: bool) -> Result<(), DbError> {
        let previous = self
            .legacy_publisher_aliases_enabled
            .swap(enabled, Ordering::Relaxed);
        if previous == enabled {
            return Ok(());
        }
        if let Err(e) = self.reload_auth() {
            self.legacy_publisher_aliases_enabled
                .store(previous, Ordering::Relaxed);
            let _ = self.reload_auth();
            return Err(e);
        }
        Ok(())
    }

    /// Whether the snapshot currently consults legacy publisher aliases.
    #[must_use]
    pub fn legacy_publisher_aliases_enabled(&self) -> bool {
        self.legacy_publisher_aliases_enabled
            .load(Ordering::Relaxed)
    }

    /// Current snapshot. Cheap; the media path holds it for the duration of one
    /// accept.
    #[must_use]
    pub fn snapshot(&self) -> Arc<AuthSnapshot> {
        self.snapshot.load_full()
    }

    /// The database path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `PRAGMA data_version`, to detect writes from another process (a panel).
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn data_version(&self) -> Result<i64, DbError> {
        let conn = self.conn.lock();
        Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Create a stream definition and its stats key.
    ///
    /// # Errors
    /// Fails for a duplicate publisher key or a database error.
    pub fn create_stream(
        &self,
        publisher_key: &str,
        name: Option<&str>,
        description: Option<&str>,
        max_bitrate_kbps: Option<u32>,
        max_players: Option<usize>,
        takeover: i32,
        passphrase: Option<&str>,
        secrets: Option<&SecretBox>,
    ) -> Result<(i64, GeneratedKey), DbError> {
        let stats = secret::generate_key(&self.hasher, STATS_PREFIX)?;
        self.create_stream_with_stats_key(
            publisher_key,
            name,
            description,
            max_bitrate_kbps,
            max_players,
            takeover,
            passphrase,
            secrets,
            stats,
            &[],
        )
    }

    /// Create a stream definition with a given stats key, generated or supplied
    /// by the operator (see [`secret::supplied_stats_key`]).
    ///
    /// # Errors
    /// Fails for a publisher key that an active stream already uses, a stats
    /// key another active stream already uses, a player key another stream
    /// owns, or a database error. Nothing is written when it fails. An
    /// inactive stream with the same publisher key is reactivated and
    /// overwritten instead of failing.
    #[allow(clippy::too_many_arguments)]
    pub fn create_stream_with_stats_key(
        &self,
        publisher_key: &str,
        name: Option<&str>,
        description: Option<&str>,
        max_bitrate_kbps: Option<u32>,
        max_players: Option<usize>,
        takeover: i32,
        passphrase: Option<&str>,
        secrets: Option<&SecretBox>,
        stats: GeneratedKey,
        player_keys: &[PlayerKey],
    ) -> Result<(i64, GeneratedKey), DbError> {
        self.create_stream_with_stats_key_and_aliases(
            publisher_key,
            name,
            description,
            max_bitrate_kbps,
            max_players,
            takeover,
            passphrase,
            secrets,
            stats,
            player_keys,
            &[],
        )
    }

    /// Create a stream with its player keys and optional legacy publisher aliases
    /// in one transaction.
    ///
    /// # Errors
    /// Same as [`Store::create_stream_with_stats_key`], plus invalid, duplicate or
    /// conflicting aliases.
    #[allow(clippy::too_many_arguments)]
    pub fn create_stream_with_stats_key_and_aliases(
        &self,
        publisher_key: &str,
        name: Option<&str>,
        description: Option<&str>,
        max_bitrate_kbps: Option<u32>,
        max_players: Option<usize>,
        takeover: i32,
        passphrase: Option<&str>,
        secrets: Option<&SecretBox>,
        stats: GeneratedKey,
        player_keys: &[PlayerKey],
        publisher_aliases: &[String],
    ) -> Result<(i64, GeneratedKey), DbError> {
        if publisher_key.trim().is_empty() {
            return Err(DbError::Invalid("publisher_key must not be empty".into()));
        }
        validate_publisher_aliases(publisher_aliases)?;
        let passphrase_enc = seal_passphrase(passphrase, secrets)?;
        // One transaction for the stream and its player keys: a taken player key
        // rolls the stream back instead of leaving it behind without players.
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A deleted stream keeps its publisher key (UNIQUE even when inactive),
        // so a POST with the same key reuses that row instead of a 409. Its old
        // players go first: they would otherwise block their own stats keys.
        let inactive: Option<i64> = tx
            .query_row(
                "SELECT id FROM streams WHERE publisher_key = ?1 AND active = 0",
                params![publisher_key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = inactive {
            tx.execute("DELETE FROM player_keys WHERE stream_id = ?1", params![id])?;
            // A recreated stream never inherits aliases revoked with the old one.
            tx.execute(
                "DELETE FROM publisher_aliases WHERE stream_id = ?1",
                params![id],
            )?;
        }
        // The publisher key is a credential on the ingest listener: the same
        // text must not be a player or stats key of another stream (docs/API.md).
        let publisher_hash = self.hasher.hash(publisher_key);
        ensure_publisher_key_unused(&tx, &self.hasher, publisher_key)?;
        ensure_stats_key_unused(&tx, &self.hasher, &stats.hash_hex, None)?;
        // The stream row does not exist yet, so the two checks above cannot see
        // each other when both keys are supplied in this request.
        if secret::constant_time_eq(&stats.hash_hex, &publisher_hash) {
            return Err(DbError::Conflict(
                "publisher_key and stats_key must differ".into(),
            ));
        }
        let id = match inactive {
            Some(id) => {
                tx.execute(
                    "UPDATE streams SET name = ?1, description = ?2, stats_key_hash = ?3, \
                     stats_key_hint = ?4, passphrase_enc = ?5, max_bitrate_kbps = ?6, \
                     max_players = ?7, takeover = ?8, active = 1, updated_at = datetime('now') \
                     WHERE id = ?9",
                    params![
                        name,
                        description,
                        stats.hash_hex,
                        stats.hint,
                        passphrase_enc,
                        max_bitrate_kbps.map(i64::from),
                        max_players.map(|v| v as i64),
                        takeover,
                        id
                    ],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO streams(publisher_key, name, description, stats_key_hash, stats_key_hint, \
                     passphrase_enc, max_bitrate_kbps, max_players, takeover, active) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)",
                    params![
                        publisher_key,
                        name,
                        description,
                        stats.hash_hex,
                        stats.hint,
                        passphrase_enc,
                        max_bitrate_kbps.map(i64::from),
                        max_players.map(|v| v as i64),
                        takeover
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };
        for player in player_keys {
            if player.key.trim().is_empty() {
                return Err(DbError::Invalid("a player key must not be empty".into()));
            }
            let player_key_hash = self.hasher.hash(&player.key);
            if secret::constant_time_eq(&player.stats_key_hash, &player_key_hash) {
                return Err(DbError::Conflict(
                    "a player's stats_key must differ from its player_key".into(),
                ));
            }
            ensure_stats_key_unused(&tx, &self.hasher, &player.stats_key_hash, None)?;
            // The player key itself is a stats key, so it must not collide
            // with another one either.
            ensure_stats_key_unused(&tx, &self.hasher, &player_key_hash, None)?;
            tx.execute(
                "INSERT INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, player.key, player.stats_key_hash, player.stats_key_hint],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(_, Some(ref msg)) if msg.contains("UNIQUE") => {
                    DbError::Conflict(format!("player key `{}` already exists", player.key))
                }
                other => DbError::Sqlite(other),
            })?;
        }
        for alias in publisher_aliases {
            let alias_hash = self.hasher.hash(alias);
            ensure_alias_unused(&tx, &self.hasher, &alias_hash)?;
            tx.execute(
                "INSERT INTO publisher_aliases(stream_id, alias_hash, alias_hint) \
                 VALUES (?1, ?2, ?3)",
                params![id, alias_hash, secret::publisher_alias_hint(alias)],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(_, Some(ref msg)) if msg.contains("UNIQUE") => {
                    DbError::Conflict("legacy publisher alias already exists".into())
                }
                other => DbError::Sqlite(other),
            })?;
        }
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok((id, stats))
    }

    /// Replace the player keys of a stream.
    ///
    /// Every row gets its own stats key; a removed player's stats key and
    /// player key stop resolving at the reload.
    ///
    /// # Errors
    /// Fails for an unknown stream or a duplicate player key.
    pub fn set_player_keys(&self, stream_id: i64, players: &[PlayerKey]) -> Result<(), DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM player_keys WHERE stream_id = ?1",
            params![stream_id],
        )?;
        for player in players {
            if player.key.trim().is_empty() {
                return Err(DbError::Invalid("a player key must not be empty".into()));
            }
            let player_key_hash = self.hasher.hash(&player.key);
            if secret::constant_time_eq(&player.stats_key_hash, &player_key_hash) {
                return Err(DbError::Conflict(
                    "a player's stats_key must differ from its player_key".into(),
                ));
            }
            ensure_stats_key_unused(&tx, &self.hasher, &player.stats_key_hash, None)?;
            // The player key itself is a stats key, so it must not collide
            // with another one either.
            ensure_stats_key_unused(&tx, &self.hasher, &player_key_hash, None)?;
            tx.execute(
                "INSERT INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    stream_id,
                    player.key,
                    player.stats_key_hash,
                    player.stats_key_hint
                ],
            )?;
        }
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// Replace the player keys, generating a stats key per player and
    /// discarding the plaintexts. For callers that never show them (tests,
    /// benchmarks).
    ///
    /// # Errors
    /// Fails like [`Store::set_player_keys`].
    pub fn set_player_keys_generated<S: AsRef<str>>(
        &self,
        stream_id: i64,
        keys: &[S],
    ) -> Result<(), DbError> {
        let players = keys
            .iter()
            .map(|k| PlayerKey::with_generated_stats(&self.hasher, k.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        self.set_player_keys(stream_id, &players)
    }

    /// Set a player's own stats key from an already validated value.
    ///
    /// # Errors
    /// Fails for an unknown player or a stats key that is already in use.
    pub fn set_player_stats_key(
        &self,
        stream_id: i64,
        player_key: &str,
        stats: GeneratedKey,
    ) -> Result<GeneratedKey, DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT stats_key_hash FROM player_keys WHERE stream_id = ?1 AND player_key = ?2",
                params![stream_id, player_key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            return Err(DbError::NotFound(format!(
                "stream {stream_id} has no player with that key"
            )));
        };
        if current != stats.hash_hex {
            ensure_stats_key_unused(&tx, &self.hasher, &stats.hash_hex, None)?;
        }
        tx.execute(
            "UPDATE player_keys SET stats_key_hash = ?1, stats_key_hint = ?2 \
             WHERE stream_id = ?3 AND player_key = ?4",
            params![stats.hash_hex, stats.hint, stream_id, player_key],
        )?;
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(stats)
    }

    /// Add one player to a stream, or update the stats key of a player that
    /// already belongs to it.
    ///
    /// Returns whether the player was added to the stream (inserted or moved
    /// from another stream), the stats key this call set or generated, if
    /// any, and the previous owner stream when the key was moved.
    ///
    /// # Errors
    /// Fails for an unknown stream, a player key owned by another stream
    /// without `move_player`, a stats key another active stream or player
    /// already uses, or a database error. Nothing is written when it fails.
    pub fn put_player(
        &self,
        stream_id: i64,
        player_key: &str,
        stats: Option<GeneratedKey>,
        move_player: bool,
    ) -> Result<(bool, Option<GeneratedKey>, Option<i64>), DbError> {
        if player_key.trim().is_empty() {
            return Err(DbError::Invalid("a player key must not be empty".into()));
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stream: Option<i64> = tx
            .query_row(
                "SELECT id FROM streams WHERE id = ?1 AND active = 1",
                params![stream_id],
                |r| r.get(0),
            )
            .optional()?;
        if stream.is_none() {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        let existing: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT id, stream_id, stats_key_hash FROM player_keys WHERE player_key = ?1",
                params![player_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (added, stats, previous_owner) = match existing {
            Some((row_id, owner, current_hash)) => {
                if owner != stream_id && !move_player {
                    return Err(DbError::Conflict(format!(
                        "player key `{player_key}` already belongs to another stream"
                    )));
                }
                let stats = match stats {
                    Some(stats) => {
                        // Setting the key it already has is a no-op, not a
                        // collision with itself.
                        if stats.hash_hex != current_hash {
                            ensure_stats_key_unused(&tx, &self.hasher, &stats.hash_hex, None)?;
                        }
                        tx.execute(
                            "UPDATE player_keys SET stream_id = ?1, stats_key_hash = ?2, \
                             stats_key_hint = ?3 WHERE id = ?4",
                            params![stream_id, stats.hash_hex, stats.hint, row_id],
                        )?;
                        Some(stats)
                    }
                    None => {
                        tx.execute(
                            "UPDATE player_keys SET stream_id = ?1 WHERE id = ?2",
                            params![stream_id, row_id],
                        )?;
                        None
                    }
                };
                (
                    owner != stream_id,
                    stats,
                    (owner != stream_id).then_some(owner),
                )
            }
            None => {
                let stats = match stats {
                    Some(stats) => stats,
                    None => secret::generate_key(&self.hasher, STATS_PREFIX)?,
                };
                secret::validate_stream_key(player_key).map_err(DbError::Invalid)?;
                let player_key_hash = self.hasher.hash(player_key);
                if secret::constant_time_eq(&stats.hash_hex, &player_key_hash) {
                    return Err(DbError::Conflict(
                        "a player's stats_key must differ from its player_key".into(),
                    ));
                }
                ensure_stats_key_unused(&tx, &self.hasher, &stats.hash_hex, None)?;
                // The player key itself is a stats key, so it must not collide
                // with another one either.
                ensure_stats_key_unused(&tx, &self.hasher, &player_key_hash, None)?;
                tx.execute(
                    "INSERT INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![stream_id, player_key, stats.hash_hex, stats.hint],
                )?;
                (true, Some(stats), None)
            }
        };
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok((added, stats, previous_owner))
    }

    /// Remove one player from a stream.
    ///
    /// # Errors
    /// Fails for an unknown stream, a player that is not on that stream, or a
    /// database error.
    pub fn delete_player(&self, stream_id: i64, player_key: &str) -> Result<(), DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stream: Option<i64> = tx
            .query_row(
                "SELECT id FROM streams WHERE id = ?1 AND active = 1",
                params![stream_id],
                |r| r.get(0),
            )
            .optional()?;
        if stream.is_none() {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        let changed = tx.execute(
            "DELETE FROM player_keys WHERE stream_id = ?1 AND player_key = ?2",
            params![stream_id, player_key],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(format!(
                "player `{player_key}` on stream {stream_id}"
            )));
        }
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// The stream that owns a player key, if any.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn player_key_owner(&self, key: &str) -> Result<Option<i64>, DbError> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT stream_id FROM player_keys WHERE player_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Rotate a stream's stats key; the new key is returned exactly once.
    ///
    /// # Errors
    /// Fails for an unknown stream.
    pub fn rotate_stats_key(&self, stream_id: i64) -> Result<GeneratedKey, DbError> {
        let stats = secret::generate_key(&self.hasher, STATS_PREFIX)?;
        self.set_stats_key(stream_id, stats)
    }

    /// Replace a stream's stats key with a given one, generated or supplied by
    /// the operator. The old key stops working immediately.
    ///
    /// # Errors
    /// Fails for an unknown stream or a stats key another active stream uses.
    pub fn set_stats_key(
        &self,
        stream_id: i64,
        stats: GeneratedKey,
    ) -> Result<GeneratedKey, DbError> {
        // IMMEDIATE takes the write lock before the check, so a panel writing to
        // the same file cannot slip the same key in between check and update.
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_stats_key_unused(&tx, &self.hasher, &stats.hash_hex, Some(stream_id))?;
        let changed = tx.execute(
            "UPDATE streams SET stats_key_hash = ?1, stats_key_hint = ?2, updated_at = datetime('now') WHERE id = ?3",
            params![stats.hash_hex, stats.hint, stream_id],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(stats)
    }

    /// Deactivate a stream and drop its player keys.
    ///
    /// # Errors
    /// Fails for an unknown stream.
    pub fn delete_stream(&self, stream_id: i64) -> Result<(), DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE streams SET active = 0 WHERE id = ?1",
            params![stream_id],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        tx.execute(
            "DELETE FROM player_keys WHERE stream_id = ?1",
            params![stream_id],
        )?;
        tx.execute(
            "DELETE FROM publisher_aliases WHERE stream_id = ?1",
            params![stream_id],
        )?;
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// List stored legacy publisher aliases for an active stream.
    ///
    /// # Errors
    /// Fails for an unknown or inactive stream, or SQLite failures.
    pub fn list_publisher_aliases(&self, stream_id: i64) -> Result<Vec<PublisherAlias>, DbError> {
        let conn = self.conn.lock();
        let active: Option<i64> = conn
            .query_row(
                "SELECT id FROM streams WHERE id = ?1 AND active = 1",
                params![stream_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.is_none() {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        let mut stmt = conn.prepare(
            "SELECT id, alias_hint, created_at FROM publisher_aliases \
             WHERE stream_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![stream_id], |r| {
            Ok(PublisherAlias {
                id: r.get(0)?,
                alias_hint: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        rows.collect::<Result<_, _>>().map_err(DbError::from)
    }

    /// List all stored aliases of active streams in one query. Used by the
    /// panels so rendering N streams does not issue N alias requests.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn list_all_publisher_aliases(&self) -> Result<Vec<(i64, PublisherAlias)>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT pa.stream_id, pa.id, pa.alias_hint, pa.created_at \
             FROM publisher_aliases pa \
             JOIN streams s ON s.id = pa.stream_id \
             WHERE s.active = 1 ORDER BY pa.stream_id, pa.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                PublisherAlias {
                    id: r.get(1)?,
                    alias_hint: r.get(2)?,
                    created_at: r.get(3)?,
                },
            ))
        })?;
        rows.collect::<Result<_, _>>().map_err(DbError::from)
    }

    /// Add one legacy publisher alias to an active stream.
    ///
    /// # Errors
    /// Fails for an invalid, duplicate or conflicting alias, an unknown stream,
    /// or when the per-stream alias limit is reached.
    pub fn create_publisher_alias(
        &self,
        stream_id: i64,
        alias: &str,
    ) -> Result<PublisherAlias, DbError> {
        secret::validate_legacy_publisher_alias(alias).map_err(DbError::Invalid)?;
        let alias_hash = self.hasher.hash(alias);
        let alias_hint = secret::publisher_alias_hint(alias);
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: Option<i64> = tx
            .query_row(
                "SELECT id FROM streams WHERE id = ?1 AND active = 1",
                params![stream_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.is_none() {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM publisher_aliases WHERE stream_id = ?1",
            params![stream_id],
            |r| r.get(0),
        )?;
        if count as usize >= MAX_PUBLISHER_ALIASES_PER_STREAM {
            return Err(DbError::Conflict(format!(
                "a stream may have at most {MAX_PUBLISHER_ALIASES_PER_STREAM} legacy publisher aliases"
            )));
        }
        ensure_alias_unused(&tx, &self.hasher, &alias_hash)?;
        tx.execute(
            "INSERT INTO publisher_aliases(stream_id, alias_hash, alias_hint) \
             VALUES (?1, ?2, ?3)",
            params![stream_id, alias_hash, alias_hint],
        )
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(_, Some(ref msg)) if msg.contains("UNIQUE") => {
                DbError::Conflict("legacy publisher alias already exists".into())
            }
            other => DbError::Sqlite(other),
        })?;
        let id = tx.last_insert_rowid();
        let created_at: String = tx.query_row(
            "SELECT created_at FROM publisher_aliases WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(PublisherAlias {
            id,
            alias_hint,
            created_at,
        })
    }

    /// Revoke one legacy publisher alias by numeric stream and alias ids.
    ///
    /// # Errors
    /// Fails for an unknown stream or alias, or SQLite failures.
    pub fn delete_publisher_alias(&self, stream_id: i64, alias_id: i64) -> Result<(), DbError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: Option<i64> = tx
            .query_row(
                "SELECT id FROM streams WHERE id = ?1 AND active = 1",
                params![stream_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.is_none() {
            return Err(DbError::NotFound(format!("stream {stream_id}")));
        }
        let changed = tx.execute(
            "DELETE FROM publisher_aliases WHERE id = ?1 AND stream_id = ?2",
            params![alias_id, stream_id],
        )?;
        if changed == 0 {
            return Err(DbError::NotFound(format!(
                "publisher alias {alias_id} on stream {stream_id}"
            )));
        }
        tx.commit()?;
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// Create an API key and return its row id with the key.
    ///
    /// # Errors
    /// Fails for an invalid permission name.
    pub fn create_api_key(
        &self,
        name: &str,
        permissions: Permissions,
    ) -> Result<(i64, GeneratedKey), DbError> {
        let key = secret::generate_key(&self.hasher, API_PREFIX)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO api_keys(key_hash, name, permissions, active) VALUES (?1, ?2, ?3, 1)",
            params![key.hash_hex, name, permissions.as_str()],
        )?;
        let id = conn.last_insert_rowid();
        drop(conn);
        self.reload_auth()?;
        Ok((id, key))
    }

    /// Delete an API key.
    ///
    /// # Errors
    /// Fails for an unknown id.
    pub fn delete_api_key(&self, id: i64) -> Result<(), DbError> {
        let conn = self.conn.lock();
        // An imported SLS access_logs table still references api_keys(id) with
        // no ON DELETE action; detach its rows so the key can be revoked.
        if table_exists(&conn, "sls_access_logs_legacy")?
            && column_exists(&conn, "sls_access_logs_legacy", "api_key_id")?
        {
            conn.execute(
                "UPDATE sls_access_logs_legacy SET api_key_id = NULL WHERE api_key_id = ?1",
                params![id],
            )?;
        }
        let changed = conn.execute("DELETE FROM api_keys WHERE id = ?1", params![id])?;
        if changed == 0 {
            return Err(DbError::NotFound(format!("api key {id}")));
        }
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// When each API key was last used, as stored: the uses are written in the
    /// background, so a snapshot can be older than the row.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn api_keys_last_used(&self) -> Result<HashMap<i64, Option<String>>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached("SELECT id, last_used FROM api_keys")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>().map_err(DbError::from)
    }

    /// The access log queue.
    #[must_use]
    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// Delete access log rows older than `days`.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn prune_access_logs(&self, days: u32) -> Result<usize, DbError> {
        if days == 0 {
            return Ok(0);
        }
        // In steps, so that a day's worth of statistics polls does not keep every
        // other user of the connection waiting for the whole delete.
        let mut removed = 0;
        {
            let conn = self.conn.lock();
            if table_exists(&conn, "sls_access_logs_legacy")?
                && column_exists(&conn, "sls_access_logs_legacy", "timestamp")?
            {
                removed += conn.execute(
                    "DELETE FROM sls_access_logs_legacy WHERE timestamp < datetime('now', ?1)",
                    params![format!("-{days} days")],
                )?;
            }
        }
        loop {
            let conn = self.conn.lock();
            let step = conn.execute(
                "DELETE FROM access_logs WHERE id IN (SELECT id FROM access_logs \
                 WHERE at < datetime('now', ?1) ORDER BY at LIMIT ?2)",
                params![format!("-{days} days"), PRUNE_STEP],
            )?;
            MutexGuard::unlock_fair(conn);
            removed += step;
            if step < PRUNE_STEP as usize {
                return Ok(removed);
            }
        }
    }

    /// The hasher for API and stats keys, so a caller can hash a key it
    /// generates or receives the way this database stores it.
    #[must_use]
    pub fn hasher(&self) -> &secret::KeyHasher {
        &self.hasher
    }

    /// Replace an imported SLS key's SHA-256 hash with this server's hash,
    /// after the key was presented and matched. Only a legacy row is changed.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn rehash_api_key(&self, id: i64, hash_hex: &str) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE api_keys SET key_hash = ?1 WHERE id = ?2 AND key_hash LIKE ?3",
            params![hash_hex, id, format!("{}%", secret::LEGACY_SLS_PREFIX)],
        )?;
        drop(conn);
        self.reload_auth()
    }

    /// Mark an API key as used, at most once per minute per key.
    pub fn api_key_used(&self, id: i64, now: Instant) {
        const INTERVAL: Duration = Duration::from_secs(60);
        let mut used = self.keys_used.lock();
        let due = used
            .get(&id)
            .is_none_or(|at| now.saturating_duration_since(*at) >= INTERVAL);
        if due {
            used.insert(id, now);
            drop(used);
            self.audit.key_used(id);
        }
    }

    /// Update the editable fields of a stream.
    ///
    /// # Errors
    /// Fails for an unknown stream.
    pub fn update_stream(
        &self,
        id: i64,
        name: Option<Option<&str>>,
        description: Option<Option<&str>>,
        max_bitrate_kbps: Option<Option<u32>>,
        max_players: Option<Option<usize>>,
        takeover: Option<i32>,
        passphrase: Option<Option<&str>>,
        secrets: Option<&SecretBox>,
    ) -> Result<(), DbError> {
        // An empty patch is a no-op, not "the stream does not exist": the caller
        // answers with the current view (and 404s an unknown id itself).
        if name.is_none()
            && description.is_none()
            && max_bitrate_kbps.is_none()
            && max_players.is_none()
            && takeover.is_none()
            && passphrase.is_none()
        {
            return Ok(());
        }
        // Validate before anything is written: a refused passphrase must not
        // leave the other fields of the same request applied.
        let passphrase = passphrase
            .map(|v| seal_passphrase(v, secrets))
            .transpose()?;
        let conn = self.conn.lock();
        let mut changed = 0;
        if let Some(v) = name {
            changed += conn.execute(
                "UPDATE streams SET name = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![v, id],
            )?;
        }
        if let Some(v) = description {
            changed += conn.execute(
                "UPDATE streams SET description = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![v, id],
            )?;
        }
        if let Some(v) = max_bitrate_kbps {
            changed += conn.execute("UPDATE streams SET max_bitrate_kbps = ?1, updated_at = datetime('now') WHERE id = ?2", params![v.map(i64::from), id])?;
        }
        if let Some(v) = max_players {
            changed += conn.execute(
                "UPDATE streams SET max_players = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![v.map(|x| x as i64), id],
            )?;
        }
        if let Some(v) = takeover {
            changed += conn.execute(
                "UPDATE streams SET takeover = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![v, id],
            )?;
        }
        if let Some(enc) = passphrase {
            changed += conn.execute("UPDATE streams SET passphrase_enc = ?1, updated_at = datetime('now') WHERE id = ?2", params![enc, id])?;
        }
        if changed == 0 {
            return Err(DbError::NotFound(format!("stream {id}")));
        }
        drop(conn);
        self.reload_auth()?;
        Ok(())
    }

    /// Fetch one stream definition by id.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn stream(&self, id: i64) -> Result<Option<StreamDef>, DbError> {
        let snapshot = self.snapshot();
        let stream = snapshot.streams.iter().find(|s| s.id == id);
        Ok(stream.map(|s| StreamDef::clone(s)))
    }

    /// Flush the write-ahead log into the main database.
    ///
    /// Called during shutdown so the next start does not have to recover it.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn checkpoint(&self) -> Result<(), DbError> {
        let conn = self.conn.lock();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }

    /// Number of webhook subscriptions, for `/metrics`.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn webhook_count(&self) -> Result<usize, DbError> {
        let conn = self.conn.lock();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM webhooks WHERE active = 1", [], |r| {
            r.get(0)
        })?;
        Ok(n as usize)
    }

    /// Raw (hash, key) pairs, for the API listing. The hash is never returned to a
    /// client; this exists so the listing can show names and permissions.
    #[must_use]
    pub fn api_key_pairs(&self) -> Vec<(String, ApiKey)> {
        self.snapshot().api_keys.clone()
    }

    /// Create a webhook subscription.
    ///
    /// # Errors
    /// Fails when the URL cannot be stored or a secret cannot be encrypted.
    pub fn create_webhook(
        &self,
        url: &str,
        events: &[String],
        secret: Option<&str>,
    ) -> Result<i64, DbError> {
        let secret_enc = match secret {
            Some(s) if !s.is_empty() => {
                let key_path = self.path.with_extension("key");
                let box_ = SecretBox::from_key_file(&key_path)?;
                Some(box_.seal(s)?)
            }
            _ => None,
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO webhooks(url, secret_enc, events, active) VALUES (?1, ?2, ?3, 1)",
            params![url, secret_enc, events.join(",")],
        )?;
        let id = conn.last_insert_rowid();
        // The change goes into the copy in memory as it is: reading the table
        // again could fail after the row was committed.
        let row = Arc::new(WebhookRow::new(
            id,
            url.into(),
            &events.join(","),
            secret_enc,
        ));
        self.webhooks.rcu(|rows| {
            let mut rows = Vec::clone(rows);
            rows.push(Arc::clone(&row));
            rows
        });
        Ok(id)
    }

    /// List webhook subscriptions.
    ///
    /// # Errors
    /// Propagates SQLite failures.
    pub fn list_webhooks(&self) -> Result<Vec<crate::webhooks::Subscription>, DbError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT id, url, events, active FROM webhooks ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            let events: String = r.get(2)?;
            Ok(crate::webhooks::Subscription {
                id: r.get(0)?,
                url: r.get(1)?,
                events: events.split(',').map(str::to_string).collect(),
                active: r.get::<_, i64>(3)? != 0,
            })
        })?;
        rows.collect::<Result<_, _>>().map_err(DbError::from)
    }

    /// Delete a webhook subscription.
    ///
    /// # Errors
    /// Fails for an unknown id.
    pub fn delete_webhook(&self, id: i64) -> Result<(), DbError> {
        let conn = self.conn.lock();
        let changed = conn.execute("DELETE FROM webhooks WHERE id = ?1", params![id])?;
        if changed == 0 {
            return Err(DbError::NotFound(format!("webhook {id}")));
        }
        self.webhooks.rcu(|rows| {
            let mut rows = Vec::clone(rows);
            rows.retain(|w| w.subscription.id != id);
            rows
        });
        Ok(())
    }

    fn reload_webhooks(&self) -> Result<(), DbError> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT id, url, secret_enc, events FROM webhooks WHERE active = 1")?;
        let rows = stmt.query_map([], |r| {
            let events: String = r.get(3)?;
            let row = WebhookRow::new(r.get(0)?, r.get(1)?, &events, r.get(2)?);
            Ok(Arc::new(row))
        })?;
        let rows = rows.collect::<Result<_, _>>()?;
        self.webhooks.store(Arc::new(rows));
        Ok(())
    }

    /// Webhooks that want an event, with their secret decrypted.
    ///
    /// Called on the media and accept threads, so it does not touch the database.
    /// A subscription another process adds to the file counts from the next
    /// [`Self::reload`], like a stream does.
    ///
    /// A subscription whose secret cannot be decrypted is skipped and logged: a
    /// webhook that would be delivered unsigned must not be delivered at all.
    #[must_use]
    pub fn webhooks_for(
        &self,
        kind: crate::webhooks::EventKind,
    ) -> Vec<(i64, String, Option<Vec<u8>>)> {
        let webhooks = self.webhooks.load();
        let wanted: Vec<&WebhookRow> = webhooks
            .iter()
            .map(|row| &**row)
            .filter(|row| row.subscription.wants(kind))
            .collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        // Never create the key here: an unsigned webhook needs none, and a
        // missing key just means encrypted secrets cannot be opened.
        let box_ = if wanted.iter().any(|row| row.secret_enc.is_some()) {
            SecretBox::open_if_exists(&self.path.with_extension("key"))
                .ok()
                .flatten()
        } else {
            None
        };
        let mut out = Vec::new();
        for row in wanted {
            let WebhookRow {
                subscription,
                secret_enc,
            } = row;
            let secret = match (secret_enc, &box_) {
                (None, _) => None,
                (Some(enc), Some(b)) => match b.open(enc) {
                    Ok(s) => Some(s.into_bytes()),
                    Err(e) => {
                        tracing::warn!(webhook = subscription.id, error = %e, "webhook secret cannot be decrypted; skipping");
                        continue;
                    }
                },
                (Some(_), None) => {
                    tracing::warn!(
                        webhook = subscription.id,
                        "webhook secret present but no key file; skipping"
                    );
                    continue;
                }
            };
            out.push((subscription.id, subscription.url.clone(), secret));
        }
        out
    }

    /// Whether a webhook subscription is still active in the in-memory cache.
    ///
    /// The delivery worker checks this before every send or retry, so a revoked
    /// subscription receives no queued delivery or retry after deletion.
    #[must_use]
    pub fn webhook_active(&self, id: i64) -> bool {
        self.webhooks
            .load()
            .iter()
            .any(|row| row.subscription.id == id)
    }
}

/// Encrypt a stream passphrase for storage; an empty one clears it.
///
/// The listen hook sets it on the publisher's connection, so it must be one
/// libsrt accepts (10..79 bytes): a stream with another length could never
/// connect.
fn seal_passphrase(
    passphrase: Option<&str>,
    secrets: Option<&SecretBox>,
) -> Result<Option<Vec<u8>>, DbError> {
    let Some(p) = passphrase.filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    if !(10..=79).contains(&p.len()) {
        return Err(DbError::Invalid(
            "passphrase must be 10..79 bytes (libsrt's limit)".into(),
        ));
    }
    let Some(s) = secrets else {
        return Err(DbError::Invalid(
            "a passphrase needs an encryption key (secret.key_file)".into(),
        ));
    };
    Ok(Some(s.seal(p)?))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

pub(crate) fn validate_publisher_aliases(aliases: &[String]) -> Result<(), DbError> {
    if aliases.len() > MAX_PUBLISHER_ALIASES_PER_STREAM {
        return Err(DbError::Invalid(format!(
            "a stream may have at most {MAX_PUBLISHER_ALIASES_PER_STREAM} legacy publisher aliases"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for alias in aliases {
        secret::validate_legacy_publisher_alias(alias).map_err(DbError::Invalid)?;
        if !seen.insert(alias.as_str()) {
            return Err(DbError::Conflict(
                "legacy publisher alias is listed twice".into(),
            ));
        }
    }
    Ok(())
}

/// Refuse an alias whose digest already belongs to any credential role.
fn ensure_alias_unused(
    conn: &Connection,
    hasher: &secret::KeyHasher,
    alias_hash: &str,
) -> Result<(), DbError> {
    ensure_stats_key_unused(conn, hasher, alias_hash, None)?;
    // Inactive streams retain their publisher key and can be recreated later;
    // reject that future collision now.
    let mut stmt = conn.prepare("SELECT publisher_key FROM streams")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let publisher_key: String = row.get(0)?;
        if secret::constant_time_eq(&hasher.hash(&publisher_key), alias_hash) {
            return Err(DbError::Conflict(
                "legacy publisher alias is already used as a publisher key".into(),
            ));
        }
    }
    Ok(())
}

/// Refuse a stats key that another active stream or player already uses:
/// `/stats?key=` resolves a key to exactly one stream, so a shared key would be
/// ambiguous. Player keys are accepted as stats keys too, so a stats key must
/// not carry the same text as one either.
fn ensure_stats_key_unused(
    conn: &Connection,
    hasher: &secret::KeyHasher,
    hash_hex: &str,
    except: Option<i64>,
) -> Result<(), DbError> {
    let taken: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM streams WHERE stats_key_hash = ?1 AND active = 1 \
             AND id != COALESCE(?2, -1) \
             UNION ALL SELECT 1 FROM player_keys WHERE stats_key_hash = ?1 LIMIT 1",
            params![hash_hex, except],
            |r| r.get(0),
        )
        .optional()?;
    if taken.is_some() {
        return Err(DbError::Conflict(
            "stats_key is already used by another stream".into(),
        ));
    }
    let alias_taken: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM publisher_aliases WHERE alias_hash = ?1 LIMIT 1",
            params![hash_hex],
            |r| r.get(0),
        )
        .optional()?;
    if alias_taken.is_some() {
        return Err(DbError::Conflict(
            "the key is already used as a legacy publisher alias".into(),
        ));
    }
    // A player key is a stats key by default, so a stats key equal to one
    // would resolve to two streams. Player keys are stored in clear, the
    // candidate only as a hash: hash each and compare.
    let mut stmt = conn.prepare(
        "SELECT pk.player_key FROM player_keys pk JOIN streams s ON s.id = pk.stream_id \
         WHERE s.active = 1",
    )?;
    let mut rows = stmt.query([])?;
    let mut collides = false;
    while let Some(row) = rows.next()? {
        let player_key: String = row.get(0)?;
        if secret::constant_time_eq(&hasher.hash(&player_key), hash_hex) {
            collides = true;
        }
    }
    if collides {
        return Err(DbError::Conflict(
            "stats_key is already used by a player key".into(),
        ));
    }
    // A publisher key is a credential on the ingest listener too: a stats or
    // player key with the same text would authenticate in two roles.
    let mut stmt = conn.prepare("SELECT publisher_key FROM streams WHERE active = 1")?;
    let mut rows = stmt.query([])?;
    let mut collides = false;
    while let Some(row) = rows.next()? {
        let publisher_key: String = row.get(0)?;
        if secret::constant_time_eq(&hasher.hash(&publisher_key), hash_hex) {
            collides = true;
        }
    }
    if collides {
        return Err(DbError::Conflict(
            "the key is already used as a publisher key".into(),
        ));
    }
    Ok(())
}

/// Refuse a publisher key that is already a player or stats key of another
/// stream: one token must not authenticate in two roles.
fn ensure_publisher_key_unused(
    conn: &Connection,
    hasher: &secret::KeyHasher,
    publisher_key: &str,
) -> Result<(), DbError> {
    let taken: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM player_keys WHERE player_key = ?1 LIMIT 1",
            params![publisher_key],
            |r| r.get(0),
        )
        .optional()?;
    if taken.is_some() {
        return Err(DbError::Conflict(
            "publisher_key is already used as a player key".into(),
        ));
    }
    ensure_stats_key_unused(conn, hasher, &hasher.hash(publisher_key), None)
}

/// Create the own schema and additive migrations.
fn create_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    // SLS ships `access_logs` with a `timestamp` column. `CREATE TABLE IF NOT
    // EXISTS` would keep it, and the index on `at` would fail, so the
    // incompatible legacy table is renamed first. Its rows are kept.
    if table_exists(conn, "access_logs")? && !column_exists(conn, "access_logs", "at")? {
        conn.execute_batch("ALTER TABLE access_logs RENAME TO sls_access_logs_legacy;")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS streams (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             publisher_key TEXT NOT NULL UNIQUE,
             name TEXT,
             description TEXT,
             stats_key_hash TEXT NOT NULL,
             stats_key_hint TEXT NOT NULL,
             passphrase_enc BLOB,
             max_bitrate_kbps INTEGER,
             max_players INTEGER,
             takeover INTEGER NOT NULL DEFAULT 1,
             active INTEGER NOT NULL DEFAULT 1,
             created_at TEXT NOT NULL DEFAULT (datetime('now')),
             updated_at TEXT NOT NULL DEFAULT (datetime('now'))
         );
         CREATE TABLE IF NOT EXISTS player_keys (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             stream_id INTEGER NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
             player_key TEXT NOT NULL UNIQUE,
             stats_key_hash TEXT NOT NULL,
             stats_key_hint TEXT NOT NULL,
             created_at TEXT NOT NULL DEFAULT (datetime('now'))
         );
         CREATE TABLE IF NOT EXISTS publisher_aliases (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             stream_id INTEGER NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
             alias_hash TEXT NOT NULL UNIQUE,
             alias_hint TEXT NOT NULL,
             created_at TEXT NOT NULL DEFAULT (datetime('now'))
         );
         CREATE INDEX IF NOT EXISTS publisher_aliases_stream ON publisher_aliases(stream_id);
         CREATE TABLE IF NOT EXISTS api_keys (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             key_hash TEXT NOT NULL UNIQUE,
             name TEXT NOT NULL,
             permissions TEXT NOT NULL,
             created_at TEXT NOT NULL DEFAULT (datetime('now')),
             last_used TEXT,
             active INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE IF NOT EXISTS access_logs (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             api_key_id INTEGER REFERENCES api_keys(id) ON DELETE SET NULL,
             endpoint TEXT NOT NULL,
             method TEXT NOT NULL,
             ip_address TEXT,
             status INTEGER NOT NULL,
             at TEXT NOT NULL DEFAULT (datetime('now'))
         );
         CREATE TABLE IF NOT EXISTS schema_meta (
             key TEXT PRIMARY KEY,
             value TEXT
         );
         CREATE INDEX IF NOT EXISTS player_keys_stream ON player_keys(stream_id);
         CREATE INDEX IF NOT EXISTS access_logs_at ON access_logs(at);
         CREATE TABLE IF NOT EXISTS webhooks (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             url TEXT NOT NULL,
             secret_enc BLOB,
             events TEXT NOT NULL,
             active INTEGER NOT NULL DEFAULT 1,
             created_at TEXT NOT NULL DEFAULT (datetime('now'))
         );",
    )?;
    // Additive migration of a v1 database: the player rows get their own stats
    // key. SQLite cannot add NOT NULL columns without a default, so they stay
    // nullable here and are backfilled by the caller; every new row sets them.
    if !column_exists(conn, "player_keys", "stats_key_hash")? {
        conn.execute_batch("ALTER TABLE player_keys ADD COLUMN stats_key_hash TEXT;")?;
    }
    if !column_exists(conn, "player_keys", "stats_key_hint")? {
        conn.execute_batch("ALTER TABLE player_keys ADD COLUMN stats_key_hint TEXT;")?;
    }
    Ok(())
}

/// Give every player row without a stats key a fresh one.
///
/// The plaintext is not kept: after an upgrade or an SLS import the new key
/// cannot be shown, only rotated. The player key itself keeps working as a
/// stats key (`api.player_key_as_stats_key`).
fn backfill_player_stats_keys(
    conn: &Connection,
    hasher: &secret::KeyHasher,
) -> Result<usize, DbError> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, player_key FROM player_keys \
             WHERE stats_key_hash IS NULL OR stats_key_hint IS NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let count = rows.len();
    for (id, player_key) in rows {
        let stats = secret::generate_key(hasher, STATS_PREFIX)?;
        conn.execute(
            "UPDATE player_keys SET stats_key_hash = ?1, stats_key_hint = ?2 WHERE id = ?3",
            params![stats.hash_hex, stats.hint, id],
        )?;
        // Only the hint reaches a log; the key is never printed.
        tracing::debug!(player = %secret::redact(&player_key), "backfilled a player stats key");
    }
    Ok(count)
}

/// Refuse a publisher id that is a player key of another stream.
///
/// A valid canonical publisher key and a player key authenticate on two
/// different listeners; the same string must not grant both roles. Legacy path
/// ids are handled with the alias rules below.
fn ensure_sls_credentials_importable(conn: &Connection) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "SELECT MIN(s.id), s.publisher \
         FROM stream_ids s \
         WHERE EXISTS ( \
             SELECT 1 FROM stream_ids p \
             WHERE p.player = s.publisher AND p.publisher <> s.publisher \
         ) \
         GROUP BY s.publisher ORDER BY MIN(s.id)",
    )?;
    let mut rows = stmt.query([])?;
    let mut problems = Vec::new();
    while let Some(row) = rows.next()? {
        let publisher: String = row.get(1)?;
        if secret::validate_stream_key(&publisher).is_err() {
            continue;
        }
        problems.push(format!(
            "stream_ids row {} ({}): publisher id is also a player id of another stream",
            row.get::<_, i64>(0)?,
            secret::redact(&publisher)
        ));
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(DbError::Invalid(format!(
        "{} SLS credential conflict(s); nothing was imported:\n  {}",
        problems.len(),
        problems.join("\n  ")
    )))
}

/// Refuse SLS publisher ids that must be kept as aliases but cannot be.
///
/// Shared by the import and `--check`, so that a check before the migration
/// names the same rows the first start would stop at. All of them are listed at
/// once, by their `stream_ids.id` and a redacted id.
fn ensure_sls_aliases_importable(conn: &Connection) -> Result<(), DbError> {
    let mut stmt = conn.prepare(
        "SELECT MIN(id), publisher, \
                EXISTS(SELECT 1 FROM stream_ids p WHERE p.player = s.publisher) \
         FROM stream_ids s GROUP BY publisher ORDER BY MIN(id)",
    )?;
    let mut rows = stmt.query([])?;
    let mut problems = Vec::new();
    while let Some(row) = rows.next()? {
        let publisher: String = row.get(1)?;
        if secret::validate_stream_key(&publisher).is_ok() {
            continue;
        }
        let reason = match secret::validate_legacy_publisher_alias(&publisher) {
            Err(e) => e,
            // Whoever may watch would hold a credential to publish.
            Ok(()) if row.get(2)? => "the same id is also a player id".into(),
            Ok(()) => continue,
        };
        problems.push(format!(
            "stream_ids row {} ({}): {reason}",
            row.get::<_, i64>(0)?,
            secret::redact(&publisher)
        ));
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(DbError::Invalid(format!(
        "{} SLS publisher id(s) cannot be imported as a legacy alias; nothing was imported. \
         Change them in the old server, or import with the compatibility options off:\n  {}",
        problems.len(),
        problems.join("\n  ")
    )))
}

/// Copy rows from an SLS 1.5.2 database into the own schema.
///
/// SLS stores `stream_ids(publisher, player)` pairs and `api_keys(key_hash, ...)`.
///
/// The import groups players under their publisher and carries player keys over
/// unchanged. API-key hashes are carried over verbatim, so imported API keys keep
/// working without being reissued. A publisher id that is already a valid token is
/// kept; a path (often `domain/app/stream`) or an id with reserved characters is
/// **reissued as a `live_` token**. The SLS publisher string becomes the stream
/// name either way, so the mapping from the old sender configuration to the key is
/// visible in `GET /api/v1/streams`. Imported keys are not forced onto the
/// `live_`/`play_` prefixes, so migrated senders and players keep working.
fn import_sls_rows(
    conn: &Connection,
    hasher: &secret::KeyHasher,
    legacy_aliases_enabled: bool,
) -> Result<(usize, usize, usize), DbError> {
    let has_stream_ids = table_exists(conn, "stream_ids")?;
    let mut streams = 0usize;
    let mut pending_aliases: Vec<(i64, String)> = Vec::new();
    if has_stream_ids {
        let mut stmt =
            conn.prepare("SELECT publisher, player, description FROM stream_ids ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        // One stream per publisher string. The map replaces a query per row and
        // keeps the grouping local to this one-shot import.
        let mut by_publisher: HashMap<String, i64> = HashMap::new();
        // A publisher id that is already a valid token is kept, so existing
        // senders need no reconfiguration. Only paths and ids with reserved
        // characters are reissued.
        let mut used_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for row in rows {
            let (publisher, player, description) = row?;
            let stream_id = match by_publisher.get(&publisher) {
                Some(id) => *id,
                None => {
                    let regular_ok = secret::validate_stream_key(&publisher).is_ok()
                        && !used_keys.contains(&publisher);
                    let legacy_alias =
                        (legacy_aliases_enabled && !regular_ok).then(|| publisher.clone());
                    let key = if regular_ok {
                        publisher.clone()
                    } else {
                        secret::generate_stream_key(secret::StreamKeyKind::Publisher).map_err(
                            |_| {
                                rusqlite::Error::InvalidParameterName(
                                    "no CSPRNG for the imported publisher key".into(),
                                )
                            },
                        )?
                    };
                    used_keys.insert(key.clone());
                    let stats = secret::generate_key(hasher, STATS_PREFIX).map_err(|_| {
                        rusqlite::Error::InvalidParameterName(
                            "no CSPRNG for the imported stats key".into(),
                        )
                    })?;
                    conn.execute(
                        "INSERT INTO streams(publisher_key, name, description, stats_key_hash, stats_key_hint) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![key, publisher, description, stats.hash_hex, stats.hint],
                    )?;
                    streams += 1;
                    let id = conn.last_insert_rowid();
                    if let Some(alias) = legacy_alias {
                        pending_aliases.push((id, alias));
                    }
                    by_publisher.insert(publisher, id);
                    id
                }
            };
            // A duplicate player row in SLS is possible; ignore the conflict and
            // keep the first, which is what SLS itself would have resolved to.
            // Each imported player gets its own stats key; its plaintext is not
            // kept, so only a rotation can show one later.
            let stats = secret::generate_key(hasher, STATS_PREFIX).map_err(|_| {
                rusqlite::Error::InvalidParameterName(
                    "no CSPRNG for the imported player stats key".into(),
                )
            })?;
            let _ = conn.execute(
                "INSERT OR IGNORE INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![stream_id, player, stats.hash_hex, stats.hint],
            );
        }
    }

    let mut aliases = 0usize;
    for (stream_id, alias) in pending_aliases {
        let alias_hash = hasher.hash(&alias);
        ensure_alias_unused(conn, hasher, &alias_hash)?;
        conn.execute(
            "INSERT INTO publisher_aliases(stream_id, alias_hash, alias_hint) \
             VALUES (?1, ?2, ?3)",
            params![stream_id, alias_hash, secret::publisher_alias_hint(&alias)],
        )?;
        aliases += 1;
    }

    let mut keys = 0usize;
    if table_exists(conn, "api_keys")? {
        // Hash column name differs between SLS versions; probe for both.
        let hash_col = if column_exists(conn, "api_keys", "key_hash")? {
            "key_hash"
        } else if column_exists(conn, "api_keys", "key")? {
            "key"
        } else {
            ""
        };
        if !hash_col.is_empty() {
            let sql = format!(
                "INSERT OR IGNORE INTO api_keys(key_hash, name, permissions, active, last_used) \
                 SELECT {hash_col}, name, COALESCE(permissions, 'read'), COALESCE(active, 1), last_used FROM api_keys"
            );
            conn.execute(&sql, [])?;
            // SLS uses the same table name, so its rows are usually in place
            // already and the statement above inserts none. Count the rows.
            keys = conn.query_row("SELECT COUNT(*) FROM api_keys", [], |r| r.get::<_, i64>(0))?
                as usize;
            // SLS stores plain SHA-256 hex. Mark those hashes so they are
            // accepted once and replaced by this server's keyed hash on first use.
            conn.execute(
                "UPDATE api_keys SET key_hash = ?1 || lower(key_hash) WHERE key_hash NOT LIKE ?2",
                params![
                    secret::LEGACY_SLS_PREFIX,
                    format!("{}%", secret::LEGACY_SLS_PREFIX)
                ],
            )?;
            // An unknown permission string would silently become `read` in the
            // snapshot; say so instead of letting a panel key lose its rights.
            let mut stmt =
                conn.prepare("SELECT DISTINCT COALESCE(permissions, 'read') FROM api_keys")?;
            let values = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for value in values {
                let value = value?;
                if Permissions::parse(&value).is_none() {
                    tracing::warn!(
                        permissions = %value,
                        "unknown SLS permission; that API key gets read access"
                    );
                }
            }
        }
    }
    Ok((streams, keys, aliases))
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Create a new database file owner-only before SQLite opens it.
///
/// On Unix `Connection::open` would apply the process umask to a new file; the
/// database holds plaintext stream credentials. An existing file is left as the
/// operator created it, except for a backup file overwritten under a known name.
fn ensure_private_new_file(path: &Path) -> Result<(), DbError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Copy the database next to itself with SQLite's online backup API.
fn backup_database(path: &Path) -> Result<PathBuf, DbError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("streams.db");
    let backup = path.with_file_name(format!("{name}.bak-{stamp}"));
    ensure_private_new_file(&backup)?;
    let source = Connection::open(path)?;
    // The backup API copies pages consistently while the source is in use.
    let mut dest = Connection::open(&backup)?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut dest)?;
        backup.run_to_completion(64, std::time::Duration::from_millis(10), None)?;
    }
    tracing::info!(path = %backup.display(), "wrote database backup before import");
    Ok(backup)
}
