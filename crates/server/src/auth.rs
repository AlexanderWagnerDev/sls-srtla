// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Authentication: publisher and player keys, API keys, stats keys, brute force.
//!
//! Everything in the media path answers from an `ArcSwap` snapshot with no DB I/O
//! and no allocation (`NFR-02`). The listen callback runs on a libsrt thread, so
//! this module must be lock-free on the read path and bounded in time.

use crate::config::AuthConfig;
use crate::db::{AuthSnapshot, Permissions, StreamDef};
use crate::secret;
use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Outcome of a publisher authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublisherAuth {
    Accepted {
        stream_id: i64,
        publisher_key: String,
        /// Set only when authentication used a legacy publisher alias.
        publisher_alias_id: Option<i64>,
        /// The stream's takeover policy, the `streams.takeover` column:
        /// 0 = never, 1 = same address, 2 = always.
        takeover: i32,
        /// Passphrase to set on the accepted socket, if the stream requires one.
        passphrase: Option<String>,
        /// The stream definition from the snapshot this handshake authenticated
        /// against, including the passphrase revision it used.
        stream: StreamDef,
    },
    /// Unknown key. Reject with 403; do not reveal whether the stream exists.
    UnknownKey,
    /// The key is valid but the stream is inactive.
    Inactive,
    /// A publisher is already live and the takeover policy refuses this one.
    Conflict,
    /// Too many failures from this address.
    Banned,
    /// The server cannot decrypt the passphrase: a configuration error, not a
    /// client error.
    PassphraseUnavailable,
}

/// Outcome of a player authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerAuth {
    Accepted {
        stream_id: i64,
        publisher_key: String,
    },
    UnknownKey,
    Banned,
}

/// Outcome of an API authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiAuth {
    Accepted {
        key_id: i64,
        permissions: Permissions,
        /// Set when the key matched an imported SLS hash: the caller stores this
        /// hash in its place, so the key uses the keyed hash from now on.
        rehash: Option<String>,
    },
    Invalid,
    Banned,
}

#[derive(Debug)]
struct Failure {
    /// Hashes of the different wrong credentials in the current window. After the
    /// threshold each further one costs a ban, which bounds the list.
    credentials: Vec<u64>,
    /// First failure in the current counting window.
    window_start: Instant,
    /// Set when `credentials` reached the threshold; the ban lasts from then.
    banned_until: Option<Instant>,
}

/// Brute-force tracking for one subject kind.
///
/// SRT handshakes, stats requests and API calls are counted separately: an
/// attacker hammering one must not lock out a legitimate sender on another.
///
/// A ban stops guessing. Other people can cause failures on an address, behind
/// carrier NAT or a proxy for example, so two valid credentials pass it: a long
/// one ([`secret::is_long`]), generated or chosen, and a short one that was used
/// successfully from the same network ([`network`]) in the last
/// `auth.remember_network`. For any other credential the caller learns nothing during a
/// ban, so a guessing run still ends.
///
/// Only different wrong credentials count: guessing needs many, while a device with
/// an outdated key repeats the same one and must not ban its neighbours.
#[derive(Debug)]
pub struct BruteForce {
    state: Mutex<Attempts>,
    /// Keys the credential hashes; random per process.
    hasher: RandomState,
    max_failures: usize,
    window: Duration,
    ban: Duration,
    long_key_length: usize,
    /// How long a network stays exempt from a ban for a credential used there.
    remember: Duration,
}

/// The network a login is remembered for: /24 for IPv4 and /48 for IPv6. A mobile
/// device often gets another address of the same one.
fn network(ip: IpAddr) -> IpAddr {
    crate::config::IpDisplay::HideLast.apply(ip)
}

/// Networks remembered per credential. The number of valid credentials bounds
/// the rest, and one credential cannot displace the networks of another.
const REMEMBERED_PER_CREDENTIAL: usize = 256;

#[derive(Debug, Default)]
struct Attempts {
    failures: HashMap<IpAddr, Failure>,
    /// Last success by credential hash and network.
    logins: HashMap<u64, HashMap<IpAddr, Instant>>,
}

impl Attempts {
    fn is_banned(&self, ip: IpAddr, now: Instant) -> bool {
        self.failures
            .get(&ip)
            .and_then(|entry| entry.banned_until)
            .is_some_and(|until| now < until)
    }

    fn remembers(&self, ip: IpAddr, credential: u64, remember: Duration, now: Instant) -> bool {
        self.logins
            .get(&credential)
            .and_then(|networks| networks.get(&network(ip)))
            .is_some_and(|at| now.saturating_duration_since(*at) < remember)
    }

    fn remember(&mut self, ip: IpAddr, credential: u64, now: Instant) {
        let network = network(ip);
        let networks = self.logins.entry(credential).or_default();
        if networks.len() >= REMEMBERED_PER_CREDENTIAL
            && !networks.contains_key(&network)
            && let Some(oldest) = networks
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(network, _)| *network)
        {
            networks.remove(&oldest);
        }
        networks.insert(network, now);
    }
}

impl BruteForce {
    /// The limits of the `[auth]` section.
    #[must_use]
    pub fn from_config(config: &AuthConfig) -> Self {
        Self {
            long_key_length: config.long_key_length,
            remember: config.remember_network,
            ..Self::new(
                config.ban_after_wrong_keys,
                config.ban_window,
                config.ban_duration,
            )
        }
    }

    /// `max_failures` different wrong credentials within `window` ban the address
    /// for `ban`, and until the window is over each further one bans it again.
    /// 0 never bans.
    #[must_use]
    pub fn new(max_failures: usize, window: Duration, ban: Duration) -> Self {
        let defaults = AuthConfig::default();
        Self {
            state: Mutex::new(Attempts::default()),
            hasher: RandomState::new(),
            max_failures,
            window,
            ban,
            long_key_length: defaults.long_key_length,
            remember: defaults.remember_network,
        }
    }

    /// Record a wrong `credential` and report whether the address is now banned.
    pub fn fail(&self, ip: IpAddr, credential: &str, now: Instant) -> bool {
        if self.max_failures == 0 {
            return false;
        }
        let hash = self.hasher.hash_one(credential);
        let mut state = self.state.lock();
        let entry = state.failures.entry(ip).or_insert(Failure {
            credentials: Vec::new(),
            window_start: now,
            banned_until: None,
        });
        if entry.banned_until.is_some_and(|until| now < until) {
            return true;
        }
        if now.saturating_duration_since(entry.window_start) > self.window {
            entry.credentials.clear();
            entry.window_start = now;
            entry.banned_until = None;
        }
        if entry.credentials.contains(&hash) {
            return false;
        }
        entry.credentials.push(hash);
        if entry.credentials.len() >= self.max_failures {
            entry.banned_until = Some(now + self.ban);
            true
        } else {
            false
        }
    }

    /// Whether the address is currently banned.
    #[must_use]
    pub fn is_banned(&self, ip: IpAddr, now: Instant) -> bool {
        self.state.lock().is_banned(ip, now)
    }

    /// Whether the address may log in with this valid `credential` now: it is not
    /// banned, or the credential passes a ban.
    #[must_use]
    pub fn admits(&self, ip: IpAddr, credential: &str, now: Instant) -> bool {
        let state = self.state.lock();
        !state.is_banned(ip, now)
            || self.passes_ban(
                &state,
                ip,
                credential,
                self.hasher.hash_one(credential),
                now,
            )
    }

    /// Whether a valid `credential` may log in during a ban of `ip`.
    fn passes_ban(
        &self,
        state: &Attempts,
        ip: IpAddr,
        credential: &str,
        hash: u64,
        now: Instant,
    ) -> bool {
        secret::is_long(credential, self.long_key_length)
            || state.remembers(ip, hash, self.remember, now)
    }

    /// Check the ban on a successful attempt with `credential`.
    ///
    /// A success neither ends a ban nor clears the failures: otherwise whoever has
    /// one valid key could log in between guesses and never be banned.
    #[must_use]
    pub fn accept(&self, ip: IpAddr, credential: &str, now: Instant) -> bool {
        let hash = self.hasher.hash_one(credential);
        let mut state = self.state.lock();
        if state.is_banned(ip, now) && !self.passes_ban(&state, ip, credential, hash, now) {
            return false;
        }
        state.remember(ip, hash, now);
        true
    }

    /// Drop expired entries. Called by the control-plane tick.
    pub fn prune(&self, now: Instant) {
        let mut state = self.state.lock();
        let keep_for = self.ban.max(self.window);
        state.failures.retain(|_, entry| {
            entry.banned_until.is_some_and(|until| now < until)
                || now.saturating_duration_since(entry.window_start) < keep_for
        });
        state.logins.retain(|_, addresses| {
            addresses.retain(|_, at| now.saturating_duration_since(*at) < self.remember);
            !addresses.is_empty()
        });
    }
}

/// The authenticator.
#[derive(Debug)]
pub struct Auth {
    snapshot: ArcSwap<AuthSnapshot>,
    srt: BruteForce,
    api: BruteForce,
    stats: BruteForce,
    secrets: RwLock<Option<secret::SecretBox>>,
}

impl Auth {
    /// Build from a snapshot and the optional passphrase key.
    #[must_use]
    pub fn new(
        snapshot: Arc<AuthSnapshot>,
        secrets: Option<secret::SecretBox>,
        srt: BruteForce,
        api: BruteForce,
        stats: BruteForce,
    ) -> Self {
        Self {
            snapshot: ArcSwap::new(snapshot),
            srt,
            api,
            stats,
            secrets: RwLock::new(secrets),
        }
    }

    /// Return the passphrase key for a write, creating it once under the
    /// cache lock when absent.
    ///
    /// Existing ciphertext depends on the first key: once loaded, a cached key
    /// is kept even if the file was replaced or removed, and concurrent first
    /// writes share one initialized key instead of racing on file creation.
    ///
    /// # Errors
    /// Fails when a key file must be created or an existing file is unreadable
    /// or malformed.
    pub fn secrets_for_write(
        &self,
        path: &std::path::Path,
    ) -> Result<secret::SecretBox, std::io::Error> {
        let cached = self.secrets.read().as_ref().cloned();
        if let Some(cached) = cached {
            return match secret::SecretBox::open_if_exists(path)? {
                Some(on_disk) if cached.same_key(&on_disk) => Ok(cached),
                Some(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the passphrase key file changed while the server is running",
                )),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the passphrase key file disappeared while the server is running",
                )),
            };
        }
        let mut guard = self.secrets.write();
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
        let secrets = secret::SecretBox::from_key_file(path)?;
        *guard = Some(secrets.clone());
        Ok(secrets)
    }

    /// Replace the snapshot. Called after every write and on external changes.
    ///
    /// Callers take the snapshot from the store and publish it here in two
    /// steps, so two of them can arrive in the wrong order. An older snapshot is
    /// ignored: it could bring back a key or alias revoked in the meantime.
    pub fn reload(&self, snapshot: Arc<AuthSnapshot>) {
        self.snapshot.rcu(|current| {
            if current.generation > snapshot.generation {
                Arc::clone(current)
            } else {
                Arc::clone(&snapshot)
            }
        });
    }

    /// Current snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<AuthSnapshot> {
        self.snapshot.load_full()
    }

    /// Authenticate a publisher handshake.
    ///
    /// `key` is the stream id after the SRT access-control prefix has been
    /// stripped; `resource` carries the original value so the caller can log a
    /// redacted form.
    #[must_use]
    pub fn publisher(&self, key: &str, ip: IpAddr, now: Instant) -> PublisherAuth {
        let banned = self.srt.is_banned(ip, now);
        let snapshot = self.snapshot.load();
        // The canonical key always wins. Only a miss may consult the optional,
        // exact alias index; disabled snapshots return before hashing the alias.
        let (stream, publisher_alias_id) = match snapshot.stream_by_publisher_indexed(key) {
            Some(stream) => (stream, None),
            None => match snapshot.stream_by_legacy_publisher_alias(key) {
                Some((alias_id, stream)) => (stream, Some(alias_id)),
                None if banned => return PublisherAuth::Banned,
                None => {
                    self.srt.fail(ip, key, now);
                    return PublisherAuth::UnknownKey;
                }
            },
        };
        if !self.srt.admits(ip, key, now) {
            return PublisherAuth::Banned;
        }
        if !stream.active {
            return PublisherAuth::Inactive;
        }
        let passphrase = match stream.passphrase_enc.as_ref() {
            None => None,
            Some(enc) => {
                let secrets = self.secrets.read();
                let Some(s) = secrets.as_ref() else {
                    return PublisherAuth::PassphraseUnavailable;
                };
                match s.open(enc) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        tracing::error!(stream = stream.id, error = %e, "cannot decrypt a stream passphrase");
                        return PublisherAuth::PassphraseUnavailable;
                    }
                }
            }
        };
        if !self.srt.accept(ip, key, now) {
            return PublisherAuth::Banned;
        }
        PublisherAuth::Accepted {
            stream_id: stream.id,
            publisher_key: stream.publisher_key.clone(),
            publisher_alias_id,
            takeover: stream.takeover,
            passphrase,
            stream: stream.clone(),
        }
    }

    /// Authenticate a player handshake.
    #[must_use]
    pub fn player(&self, key: &str, ip: IpAddr, now: Instant) -> PlayerAuth {
        let snapshot = self.snapshot.load();
        match snapshot.stream_by_player_key_indexed(key) {
            Some(stream) => {
                if !self.srt.accept(ip, key, now) {
                    return PlayerAuth::Banned;
                }
                PlayerAuth::Accepted {
                    stream_id: stream.id,
                    publisher_key: stream.publisher_key.clone(),
                }
            }
            None if self.srt.is_banned(ip, now) => PlayerAuth::Banned,
            None => {
                self.srt.fail(ip, key, now);
                PlayerAuth::UnknownKey
            }
        }
    }

    /// Authenticate an API bearer token.
    #[must_use]
    pub fn api(&self, token: &str, ip: IpAddr, now: Instant) -> ApiAuth {
        let snapshot = self.snapshot.load();
        let hash = snapshot.hash_key(token);
        if let Some(key) = snapshot.api_key(&hash).filter(|k| k.active) {
            if !self.api.accept(ip, token, now) {
                return ApiAuth::Banned;
            }
            return ApiAuth::Accepted {
                key_id: key.id,
                permissions: key.permissions,
                rehash: None,
            };
        }
        match snapshot.legacy_api_key(token) {
            Some(key) if key.active => {
                if !self.api.accept(ip, token, now) {
                    return ApiAuth::Banned;
                }
                ApiAuth::Accepted {
                    key_id: key.id,
                    permissions: key.permissions,
                    rehash: Some(hash),
                }
            }
            _ if self.api.is_banned(ip, now) => ApiAuth::Banned,
            _ => {
                self.api.fail(ip, token, now);
                ApiAuth::Invalid
            }
        }
    }

    /// Resolve a valid bearer token to its key id without recording a failure
    /// or touching the database. Used by the access-log middleware.
    #[must_use]
    pub fn api_key_id(&self, token: &str) -> Option<i64> {
        let snapshot = self.snapshot.load();
        let hash = snapshot.hash_key(token);
        if let Some(key) = snapshot.api_key(&hash).filter(|k| k.active) {
            return Some(key.id);
        }
        snapshot
            .legacy_api_key(token)
            .filter(|k| k.active)
            .map(|k| k.id)
    }

    /// Resolve a stats key to a stream (`DATABASE-AUTH-API.md` §2.1).
    ///
    /// Accepts the stream's stats key, a player's own stats key, and - when
    /// `player_key_as_stats_key` is set - a player key. Returns `None` for an
    /// unknown key. The caller answers 404 either way, so a probe cannot tell
    /// "wrong key" from "no such stream".
    #[must_use]
    pub fn stats(
        &self,
        key: &str,
        ip: IpAddr,
        now: Instant,
        player_key_as_stats_key: bool,
    ) -> Option<Arc<StreamDef>> {
        let snapshot = self.snapshot.load();
        let found = snapshot.stream_by_stats_key(key, player_key_as_stats_key);
        match found {
            Some(_) => {
                if !self.stats.accept(ip, key, now) {
                    return None;
                }
            }
            None => {
                self.stats.fail(ip, key, now);
            }
        }
        found.cloned()
    }

    /// Prune expired brute-force entries.
    pub fn prune(&self, now: Instant) {
        self.srt.prune(now);
        self.api.prune(now);
        self.stats.prune(now);
    }

    /// Total streams known to the current snapshot.
    #[must_use]
    pub fn stream_count(&self) -> usize {
        self.snapshot.load().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ApiKey, PlayerKey};

    /// One random secret for the whole test binary, shared by every test.
    fn hasher() -> Arc<secret::KeyHasher> {
        static HASHER: std::sync::OnceLock<Arc<secret::KeyHasher>> = std::sync::OnceLock::new();
        Arc::clone(HASHER.get_or_init(|| Arc::new(secret::KeyHasher::ephemeral())))
    }

    /// A player whose stats key is `sts_of_<key>`.
    fn player(key: &str) -> PlayerKey {
        PlayerKey {
            key: key.to_string(),
            stats_key_hash: hasher().hash(&format!("sts_of_{key}")),
            stats_key_hint: "sts_".into(),
        }
    }

    fn stream(id: i64, publisher: &str, players: &[&str]) -> StreamDef {
        StreamDef {
            id,
            publisher_key: publisher.to_string(),
            name: None,
            description: None,
            stats_key_hash: hasher().hash(&format!("sts_test{id}")),
            stats_key_hint: "sts_t".into(),
            passphrase_enc: None,
            max_bitrate_kbps: None,
            takeover: 1,
            active: true,
            player_keys: players.iter().map(|s| player(s)).collect(),
        }
    }

    fn auth() -> Auth {
        let mut snapshot = AuthSnapshot::default().with_hasher(hasher());
        snapshot = snapshot.with_streams(vec![stream(1, "live_test_a", &["play_a"])]);
        snapshot = snapshot.with_api_key(
            hasher().hash("ak_admin"),
            ApiKey {
                id: 7,
                name: "admin".into(),
                permissions: Permissions::Admin,
                active: true,
                last_used: None,
            },
        );
        Auth::new(
            Arc::new(snapshot),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        )
    }

    fn ip() -> IpAddr {
        "198.51.100.9".parse().unwrap()
    }

    #[test]
    fn concurrent_first_passphrase_writes_share_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("streams.key");
        let a = Arc::new(auth());
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let a = Arc::clone(&a);
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let secret = a.secrets_for_write(&path).expect("initialized key");
                    secret.seal("passphrase").unwrap()
                })
            })
            .collect();
        let sealed: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let shared = a.secrets_for_write(&path).unwrap();
        for bytes in sealed {
            assert_eq!(shared.open(&bytes).unwrap(), "passphrase");
        }
        assert_eq!(std::fs::read(&path).unwrap().len(), 32);
    }

    #[test]
    fn a_known_publisher_is_accepted() {
        let a = auth();
        match a.publisher("live_test_a", ip(), Instant::now()) {
            PublisherAuth::Accepted { stream_id, .. } => assert_eq!(stream_id, 1),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn an_unknown_publisher_key_is_rejected_without_detail() {
        let a = auth();
        assert_eq!(
            a.publisher("nope", ip(), Instant::now()),
            PublisherAuth::UnknownKey
        );
    }

    fn auth_with_alias(enabled: bool) -> Auth {
        let snapshot = AuthSnapshot::default()
            .with_hasher(hasher())
            .with_streams(vec![stream(1, "live_test_a", &["play_a"])])
            .with_legacy_publisher_aliases(enabled, vec![(1, 23, hasher().hash("live/stream1"))]);
        Auth::new(
            Arc::new(snapshot),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        )
    }

    #[test]
    fn a_stored_legacy_alias_does_not_authenticate_while_compatibility_is_disabled() {
        let a = auth_with_alias(false);
        assert!(!a.snapshot().has_legacy_publisher_alias(1, 23));
        assert_eq!(
            a.publisher("live/stream1", ip(), Instant::now()),
            PublisherAuth::UnknownKey
        );
        assert!(matches!(
            a.publisher("live_test_a", ip(), Instant::now()),
            PublisherAuth::Accepted {
                publisher_alias_id: None,
                ..
            }
        ));
    }

    #[test]
    fn an_enabled_legacy_alias_resolves_to_the_canonical_stream_exactly() {
        let a = auth_with_alias(true);
        assert!(a.snapshot().has_legacy_publisher_alias(1, 23));
        assert!(!a.snapshot().has_legacy_publisher_alias(1, 24));
        match a.publisher("live/stream1", ip(), Instant::now()) {
            PublisherAuth::Accepted {
                stream_id,
                publisher_key,
                publisher_alias_id,
                ..
            } => {
                assert_eq!(stream_id, 1);
                assert_eq!(publisher_key, "live_test_a");
                assert_eq!(publisher_alias_id, Some(23));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            a.publisher("Live/stream1", ip(), Instant::now()),
            PublisherAuth::UnknownKey
        );
        assert_eq!(
            a.publisher("live//stream1", ip(), Instant::now()),
            PublisherAuth::UnknownKey
        );
    }

    #[test]
    fn a_regular_publisher_key_wins_before_the_legacy_alias_index() {
        let snapshot = AuthSnapshot::default()
            .with_hasher(hasher())
            .with_streams(vec![
                stream(1, "live_test_a", &[]),
                stream(2, "live/stream1", &[]),
            ])
            .with_legacy_publisher_aliases(true, vec![(1, 23, hasher().hash("live/stream1"))]);
        let a = Auth::new(
            Arc::new(snapshot),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        );
        match a.publisher("live/stream1", ip(), Instant::now()) {
            PublisherAuth::Accepted {
                stream_id,
                publisher_alias_id,
                ..
            } => {
                assert_eq!(stream_id, 2);
                assert_eq!(publisher_alias_id, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_known_player_key_resolves_to_its_stream() {
        let a = auth();
        assert!(matches!(
            a.player("play_a", ip(), Instant::now()),
            PlayerAuth::Accepted { stream_id: 1, .. }
        ));
        assert_eq!(
            a.player("play_nope", ip(), Instant::now()),
            PlayerAuth::UnknownKey
        );
    }

    #[test]
    fn repeated_failures_ban_the_address() {
        let a = auth();
        let now = Instant::now();
        for n in 0..3 {
            let _ = a.publisher(&format!("wrong{n}"), ip(), now);
        }
        assert_eq!(a.publisher("live_test_a", ip(), now), PublisherAuth::Banned);
    }

    #[test]
    fn a_ban_is_per_subject_kind() {
        let a = auth();
        let now = Instant::now();
        for n in 0..3 {
            let _ = a.publisher(&format!("wrong{n}"), ip(), now);
        }
        // The API limiter is separate, so a valid token still works.
        assert!(matches!(
            a.api("ak_admin", ip(), now),
            ApiAuth::Accepted { .. }
        ));
    }

    #[test]
    fn a_success_does_not_reset_the_count_of_wrong_keys() {
        let a = auth();
        let now = Instant::now();
        for n in 0..3 {
            let _ = a.publisher(&format!("wrong{n}"), ip(), now);
            let _ = a.publisher("live_test_a", ip(), now);
        }
        assert_eq!(a.publisher("wrong", ip(), now), PublisherAuth::Banned);
    }

    #[test]
    fn the_auth_section_sets_the_ban() {
        let now = Instant::now();
        let limiter = |change: fn(&mut AuthConfig)| {
            let mut config = AuthConfig {
                ban_after_wrong_keys: 1,
                ..AuthConfig::default()
            };
            change(&mut config);
            BruteForce::from_config(&config)
        };
        let short_only = limiter(|c| c.long_key_length = 6);
        assert!(short_only.fail(ip(), "wrong", now));
        assert!(short_only.accept(ip(), "myfeed", now));
        assert!(!short_only.accept(ip(), "feed1", now));
        let off = limiter(|c| c.ban_after_wrong_keys = 0);
        assert!(!off.fail(ip(), "wrong", now));
        assert!(!off.is_banned(ip(), now));
        let forgetful = limiter(|c| c.remember_network = Duration::ZERO);
        assert!(forgetful.accept(ip(), "myfeed", now));
        assert!(forgetful.fail(ip(), "wrong", now));
        assert!(!forgetful.accept(ip(), "myfeed", now));
    }

    #[test]
    fn repeating_one_wrong_key_never_bans_the_address() {
        let a = auth();
        let now = Instant::now();
        for _ in 0..100 {
            assert_eq!(a.publisher("old", ip(), now), PublisherAuth::UnknownKey);
        }
    }

    #[test]
    fn within_the_window_each_further_wrong_key_bans_again() {
        let limiter = BruteForce::new(3, Duration::from_secs(600), Duration::from_secs(60));
        let now = Instant::now();
        assert!(!limiter.fail(ip(), "a", now));
        assert!(!limiter.fail(ip(), "b", now));
        assert!(limiter.fail(ip(), "c", now));
        let after = now + Duration::from_secs(61);
        assert!(!limiter.is_banned(ip(), after));
        assert!(!limiter.fail(ip(), "a", after), "already counted");
        assert!(limiter.fail(ip(), "d", after));
        assert!(!limiter.fail(ip(), "e", now + Duration::from_secs(601)));
    }

    #[test]
    fn a_short_key_passes_a_ban_on_another_address_of_its_network() {
        let limiter = BruteForce::new(1, Duration::from_secs(60), Duration::from_secs(60));
        let now = Instant::now();
        for (used, near, far) in [
            ("203.0.113.5", "203.0.113.200", "203.0.114.5"),
            ("2001:db8:1:2::3", "2001:db8:1:9::9", "2001:db8:2::3"),
        ] {
            let [used, near, far] = [used, near, far].map(|ip| ip.parse::<IpAddr>().unwrap());
            assert!(limiter.accept(used, "myfeed", now));
            limiter.fail(near, "wrong", now);
            limiter.fail(far, "wrong", now);
            assert!(limiter.accept(near, "myfeed", now));
            assert!(!limiter.accept(far, "myfeed", now));
        }
    }

    #[test]
    fn accept_refuses_a_banned_address_and_keeps_the_ban() {
        let a = auth();
        let now = Instant::now();
        for n in 0..3 {
            let _ = a.srt.fail(ip(), &n.to_string(), now);
        }
        assert!(
            !a.srt.accept(ip(), "live_test_a", now),
            "a token validated after a concurrent ban must not log in"
        );
        assert!(a.srt.is_banned(ip(), now));
        let fresh = auth();
        let _ = fresh.srt.fail(ip(), "wrong", now);
        assert!(fresh.srt.accept(ip(), "live_test_a", now));
        assert!(!fresh.srt.is_banned(ip(), now));
    }

    #[test]
    fn a_ban_keeps_the_credential_that_worked_from_this_address() {
        let a = auth();
        let now = Instant::now();
        assert!(matches!(
            a.publisher("live_test_a", ip(), now),
            PublisherAuth::Accepted { .. }
        ));
        for n in 0..3 {
            let _ = a.publisher(&format!("wrong{n}"), ip(), now);
        }
        assert_eq!(a.publisher("wrong", ip(), now), PublisherAuth::Banned);
        assert!(
            matches!(
                a.publisher("live_test_a", ip(), now),
                PublisherAuth::Accepted { .. }
            ),
            "the sender that was connected before can reconnect"
        );
        assert_eq!(
            a.player("play_a", ip(), now),
            PlayerAuth::Banned,
            "a valid credential that never worked from here stays refused"
        );
        assert!(
            a.srt.is_banned(ip(), now),
            "the reconnect must not end the ban for everyone else"
        );
        let other = "198.51.101.10".parse().unwrap();
        for n in 0..3 {
            let _ = a.publisher(&format!("wrong{n}"), other, now);
        }
        assert_eq!(
            a.publisher("live_test_a", other, now),
            PublisherAuth::Banned,
            "the exemption belongs to the network that logged in"
        );
    }

    #[test]
    fn a_long_key_works_from_a_banned_address_it_never_used() {
        let publisher = "my-long-feed-1".to_string();
        let player = secret::generate_stream_key(secret::StreamKeyKind::Player).unwrap();
        let token = secret::generate_key(&hasher(), secret::API_PREFIX).unwrap();
        let snapshot = AuthSnapshot::default()
            .with_hasher(hasher())
            .with_streams(vec![stream(1, &publisher, &[&player])])
            .with_api_key(
                token.hash_hex.clone(),
                ApiKey {
                    id: 7,
                    name: "panel".into(),
                    permissions: Permissions::Read,
                    active: true,
                    last_used: None,
                },
            );
        let a = Auth {
            snapshot: ArcSwap::new(Arc::new(snapshot)),
            ..auth()
        };
        let now = Instant::now();
        for n in 0..4 {
            let _ = a.publisher(&format!("wrong{n}"), ip(), now);
            let _ = a.api(&format!("wrong{n}"), ip(), now);
        }
        let unknown = secret::generate_stream_key(secret::StreamKeyKind::Publisher).unwrap();
        assert_eq!(a.publisher(&unknown, ip(), now), PublisherAuth::Banned);
        assert!(matches!(
            a.publisher(&publisher, ip(), now),
            PublisherAuth::Accepted { .. }
        ));
        assert!(matches!(
            a.player(&player, ip(), now),
            PlayerAuth::Accepted { .. }
        ));
        assert!(matches!(
            a.api(&token.plaintext, ip(), now),
            ApiAuth::Accepted { .. }
        ));
    }

    #[test]
    fn api_and_stats_clients_keep_access_during_a_ban_of_their_address() {
        let a = auth();
        let now = Instant::now();
        let api = |token: &str| a.api(token, ip(), now);
        let stats = |key: &str| a.stats(key, ip(), now, true).is_some();
        assert!(matches!(api("ak_admin"), ApiAuth::Accepted { .. }));
        assert!(stats("sts_test1"));
        for n in 0..3 {
            let _ = api(&format!("ak_wrong{n}"));
            assert!(!stats(&format!("sts_wrong{n}")));
        }
        assert_eq!(api("ak_wrong"), ApiAuth::Banned);
        assert!(matches!(api("ak_admin"), ApiAuth::Accepted { .. }));
        assert!(stats("sts_test1"));
        assert!(!stats("sts_of_play_a"), "never used from this address");
    }

    #[test]
    fn remembered_logins_are_bounded_per_credential_and_expire() {
        let limiter = BruteForce::new(1, Duration::from_secs(60), Duration::from_secs(60));
        let now = Instant::now();
        let address = |n: usize| IpAddr::from((u32::try_from(n).unwrap() << 8).to_be_bytes());
        assert!(limiter.accept(ip(), "other", now));
        for n in 0..=REMEMBERED_PER_CREDENTIAL {
            let at = now + Duration::from_millis(n as u64);
            assert!(limiter.accept(address(n), "shared", at));
        }
        let later = now + Duration::from_secs(1);
        for ip in [address(0), address(1), ip()] {
            limiter.fail(ip, "wrong", later);
        }
        assert!(!limiter.admits(address(0), "shared", later), "the oldest");
        assert!(limiter.admits(address(1), "shared", later));
        assert!(limiter.admits(ip(), "other", later));

        let expired = later + AuthConfig::default().remember_network;
        limiter.prune(expired);
        assert!(limiter.state.lock().logins.is_empty());
        limiter.fail(ip(), "wrong", expired);
        assert!(!limiter.admits(ip(), "other", expired));
    }

    #[test]
    fn a_ban_starts_when_the_threshold_is_reached() {
        let a = auth();
        let now = Instant::now();
        assert!(!a.srt.fail(ip(), "a", now));
        assert!(!a.srt.fail(ip(), "b", now + Duration::from_secs(59)));
        assert!(a.srt.fail(ip(), "c", now + Duration::from_secs(59)));
        assert!(a.srt.is_banned(ip(), now + Duration::from_secs(60)));
        a.srt.prune(now + Duration::from_secs(70));
        assert!(
            a.srt.is_banned(ip(), now + Duration::from_secs(100)),
            "a pruning tick must not end an active ban"
        );
        assert!(!a.srt.is_banned(ip(), now + Duration::from_secs(120)));
    }

    #[test]
    fn an_api_token_resolves_to_its_permissions() {
        let a = auth();
        match a.api("ak_admin", ip(), Instant::now()) {
            ApiAuth::Accepted {
                key_id,
                permissions,
                rehash,
            } => {
                assert_eq!(key_id, 7);
                assert_eq!(permissions, Permissions::Admin);
                assert_eq!(rehash, None, "a keyed hash needs no rehash");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(a.api("ak_wrong", ip(), Instant::now()), ApiAuth::Invalid);
    }

    #[test]
    fn an_imported_sls_key_is_accepted_and_asks_for_its_keyed_hash() {
        let snapshot = AuthSnapshot::default().with_hasher(hasher()).with_api_key(
            secret::legacy_sls_hash("ak_from_openirl"),
            ApiKey {
                id: 9,
                name: "panel".into(),
                permissions: Permissions::Write,
                active: true,
                last_used: None,
            },
        );
        let a = Auth::new(
            Arc::new(snapshot),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        );
        match a.api("ak_from_openirl", ip(), Instant::now()) {
            ApiAuth::Accepted { key_id, rehash, .. } => {
                assert_eq!(key_id, 9);
                assert_eq!(rehash, Some(hasher().hash("ak_from_openirl")));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            a.api("ak_other", ip(), Instant::now()),
            ApiAuth::Invalid,
            "only the imported key itself matches"
        );
    }

    #[test]
    fn the_stats_key_resolves_only_to_its_stream() {
        let a = auth();
        let s = a
            .stats("sts_test1", ip(), Instant::now(), true)
            .expect("valid key");
        assert_eq!(s.id, 1);
        assert!(a.stats("sts_test2", ip(), Instant::now(), true).is_none());
    }

    #[test]
    fn a_players_stats_key_and_its_player_key_resolve_to_the_stream() {
        let a = auth();
        assert_eq!(
            a.stats("sts_of_play_a", ip(), Instant::now(), true)
                .expect("a player's own stats key")
                .id,
            1
        );
        assert_eq!(
            a.stats("play_a", ip(), Instant::now(), true)
                .expect("the player key is a stats key by default")
                .id,
            1
        );
        assert!(
            a.stats("play_a", ip(), Instant::now(), false).is_none(),
            "api.player_key_as_stats_key=false must refuse the player key"
        );
    }

    #[test]
    fn permissions_are_ordered() {
        assert!(Permissions::Admin.allows(Permissions::Write));
        assert!(Permissions::Write.allows(Permissions::Read));
        assert!(!Permissions::Read.allows(Permissions::Write));
    }

    #[test]
    fn a_passphrase_is_decrypted_only_when_configured() {
        let box_ = secret::SecretBox::from_bytes(&[9u8; 32]);
        let mut def = stream(2, "pub2", &[]);
        def.passphrase_enc = Some(box_.seal("hunter2").unwrap());
        let snapshot = AuthSnapshot::default().with_streams(vec![def]);
        let a = Auth::new(
            Arc::new(snapshot),
            Some(box_),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        );
        match a.publisher("pub2", ip(), Instant::now()) {
            PublisherAuth::Accepted { passphrase, .. } => {
                assert_eq!(passphrase.as_deref(), Some("hunter2"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_passphrase_without_a_key_is_a_server_error_not_a_client_error() {
        let box_ = secret::SecretBox::from_bytes(&[9u8; 32]);
        let mut def = stream(2, "pub2", &[]);
        def.passphrase_enc = Some(box_.seal("hunter2").unwrap());
        let snapshot = AuthSnapshot::default().with_streams(vec![def]);
        let a = Auth::new(
            Arc::new(snapshot),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        );
        assert_eq!(
            a.publisher("pub2", ip(), Instant::now()),
            PublisherAuth::PassphraseUnavailable
        );
    }
}
