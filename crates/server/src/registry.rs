// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! Stream registry: the control-plane view of who is publishing what.
//!
//! The media path never touches this. Each worker keeps its own local map, and the
//! registry is the shared, lock-protected view used by the API, the takeover check
//! and the statistics aggregator (`SERVER-ARCHITECTURE` §5).
//!
//! States: `Reserved -> Live -> Draining -> Gone`. `Draining` is what makes an IRL
//! reconnect seamless: players stay connected for `publisher_exit_delay` after the
//! publisher leaves, so a new publisher takes over the same player sockets.

use crate::config::{KeyDisplay, PrivacyConfig};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Stream state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// A publisher passed authentication and is about to connect.
    Reserved,
    /// A publisher is sending.
    Live,
    /// The publisher left; players are kept for a possible reconnect.
    Draining,
    /// Nothing is connected.
    Gone,
}

impl StreamState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            StreamState::Reserved => "reserved",
            StreamState::Live => "live",
            StreamState::Draining => "draining",
            StreamState::Gone => "gone",
        }
    }
}

/// A live publisher session.
#[derive(Debug)]
pub struct PublisherSession {
    pub stream_id: i64,
    pub publisher_key: String,
    /// Source IP of the publisher, or of the SRTLA group's first link.
    pub peer_ip: IpAddr,
    pub started: Instant,
    /// Set once the pump thread has the socket.
    pub worker: usize,
    /// Arrived through the internal SRTLA listener.
    pub via_srtla: bool,
    /// Legacy publisher alias used to authenticate, if any.
    pub publisher_alias_id: Option<i64>,
    /// Encrypted passphrase revision this publisher authenticated with.
    pub passphrase_enc: Option<Vec<u8>>,
    pub bytes_received: AtomicU64,
    pub packets_received: AtomicU64,
    /// libsrt's round-trip time estimate for the publisher socket, as f64 bits.
    /// Zero until the worker has refreshed it from `SRT_TRACEBSTATS.msRTT`.
    pub rtt_ms: AtomicU64,
    /// `SRTO_RCVLATENCY` negotiated with this publisher, in milliseconds;
    /// `None` when it could not be read at accept.
    pub latency_ms: Option<u32>,
    /// Requests a kick; the worker closes the socket at the next epoll round.
    pub kick: std::sync::atomic::AtomicBool,
    /// This publisher's last closed bitrate window.
    pub bitrate: crate::stats::BitrateWindow,
    /// libsrt's receive counters, sampled with each closed bitrate window.
    pub srt: crate::stats::SrtReceive,
}

impl PublisherSession {
    #[must_use]
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// The publisher socket's round-trip time in milliseconds, once measured.
    #[must_use]
    pub fn rtt_ms(&self) -> Option<f64> {
        let rtt = f64::from_bits(self.rtt_ms.load(Ordering::Relaxed));
        (rtt > 0.0).then_some(rtt)
    }
}

/// A connected player.
#[derive(Debug)]
pub struct PlayerSession {
    pub stream_id: i64,
    pub player_key: String,
    pub peer_ip: IpAddr,
    pub started: Instant,
    pub latency_ms: u32,
    pub worker: usize,
    pub bytes_sent: AtomicU64,
    pub packets_dropped: AtomicU64,
    pub kick: std::sync::atomic::AtomicBool,
}

impl PlayerSession {
    #[must_use]
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }
}

/// One stream's runtime entry.
#[derive(Debug)]
pub struct StreamEntry {
    pub stream_id: i64,
    pub publisher_key: String,
    pub state: RwLock<StreamState>,
    pub publisher: RwLock<Option<Arc<PublisherSession>>>,
    pub players: RwLock<HashMap<u64, Arc<PlayerSession>>>,
    pub last_change: RwLock<Instant>,
    /// Set when the stream was deleted; no late handshake may publish it.
    retired: AtomicBool,
    /// Monotonic id for player sessions.
    next_player: AtomicU64,
}

impl StreamEntry {
    #[must_use]
    pub fn player_count(&self) -> usize {
        self.players.read().len()
    }

    /// Live sessions that use `player_key`.
    #[must_use]
    pub fn player_key_sessions(&self, player_key: &str) -> usize {
        self.players
            .read()
            .values()
            .filter(|player| player.player_key == player_key)
            .count()
    }

    #[must_use]
    pub fn state(&self) -> StreamState {
        *self.state.read()
    }
}

/// Takeover decision (`SERVER-ARCHITECTURE` §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takeover {
    /// No publisher is live; the connection is accepted.
    Free,
    /// Same source IP may replace the running publisher.
    Replace,
    /// Refuse with 409.
    Conflict,
}

/// Outcome of [`Registry::claim_publisher_slot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotClaim {
    /// The takeover check passed; the handshake holds a slot from now on.
    Granted(Takeover),
    /// The stream's takeover policy refuses this publisher.
    Conflict,
    /// Every `ingest.max_streams` slot is live or held by another handshake.
    Full,
}

/// Read a player limit from the configuration, where 0 means no limit.
pub(crate) fn limit_or_unlimited(limit: usize) -> usize {
    if limit == 0 { usize::MAX } else { limit }
}

/// Default of `egress.max_sessions_per_player_key`.
pub const DEFAULT_SESSIONS_PER_PLAYER_KEY: usize = 5;

/// The registry.
pub struct Registry {
    streams: RwLock<HashMap<i64, Arc<StreamEntry>>>,
    by_publisher_key: RwLock<HashMap<String, i64>>,
    max_players_total: usize,
    max_sessions_per_player_key: usize,
    /// `server.publisher_exit_delay` and `server.idle_streams_timeout`, read
    /// together so a SIGHUP cannot mix an old and a new value; reloadable.
    timers: RwLock<(Duration, Duration)>,
    /// The `[privacy]` section; reloadable.
    privacy: RwLock<PrivacyConfig>,
    /// Called on every state transition a webhook cares about.
    ///
    /// The registry does not know about webhooks; the server installs a callback.
    /// Keeping the hook here rather than in the accept loops means a transition
    /// caused by a timeout is published exactly like one caused by a handshake.
    on_transition: parking_lot::Mutex<Option<Arc<dyn Fn(Transition) + Send + Sync>>>,
    /// `ingest.max_streams` slots held by handshakes the hook accepted and whose
    /// publisher is not registered yet: socket id of the handshake to its stream
    /// and the time of the claim. Kept here, not in a gate, so the public and the
    /// internal listener share one limit.
    slots: parking_lot::Mutex<HashMap<i32, (i64, Instant)>>,
}

/// A state transition worth a webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub stream_id: i64,
    pub publisher_key: String,
    pub kind: TransitionKind,
}

/// Which transition happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    StreamLive,
    StreamOffline,
    PublisherConnected,
    PublisherDisconnected,
    PlayerConnected,
    PlayerDisconnected,
}

impl Registry {
    /// Build a registry with the configured limits.
    #[must_use]
    pub fn new(
        max_players_total: usize,
        publisher_exit_delay: Duration,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            streams: RwLock::new(HashMap::new()),
            by_publisher_key: RwLock::new(HashMap::new()),
            max_players_total: limit_or_unlimited(max_players_total),
            max_sessions_per_player_key: DEFAULT_SESSIONS_PER_PLAYER_KEY,
            timers: RwLock::new((publisher_exit_delay, idle_timeout)),
            privacy: RwLock::new(PrivacyConfig::default()),
            on_transition: parking_lot::Mutex::new(None),
            slots: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// Set how many live sessions one player key may have.
    #[must_use]
    pub fn with_sessions_per_player_key(mut self, limit: usize) -> Self {
        self.max_sessions_per_player_key = limit;
        self
    }

    /// How many live sessions one player key may have.
    #[must_use]
    pub fn max_sessions_per_player_key(&self) -> usize {
        self.max_sessions_per_player_key
    }

    /// Install the transition callback.
    pub fn set_transition_hook(&self, hook: Arc<dyn Fn(Transition) + Send + Sync>) {
        *self.on_transition.lock() = Some(hook);
    }

    fn notify(&self, stream_id: i64, publisher_key: &str, kind: TransitionKind) {
        let hook = self.on_transition.lock().clone();
        if let Some(hook) = hook {
            hook(Transition {
                stream_id,
                publisher_key: publisher_key.to_string(),
                kind,
            });
        }
    }

    /// Find or create the entry for a stream definition.
    pub fn entry(&self, stream_id: i64, publisher_key: &str) -> Arc<StreamEntry> {
        if let Some(e) = self.streams.read().get(&stream_id) {
            return Arc::clone(e);
        }
        let mut streams = self.streams.write();
        // Re-check under the write lock: another thread may have inserted it.
        if let Some(e) = streams.get(&stream_id) {
            return Arc::clone(e);
        }
        let entry = Arc::new(StreamEntry {
            stream_id,
            publisher_key: publisher_key.to_string(),
            state: RwLock::new(StreamState::Gone),
            publisher: RwLock::new(None),
            players: RwLock::new(HashMap::new()),
            last_change: RwLock::new(Instant::now()),
            retired: AtomicBool::new(false),
            next_player: AtomicU64::new(1),
        });
        streams.insert(stream_id, Arc::clone(&entry));
        self.by_publisher_key
            .write()
            .insert(publisher_key.to_string(), stream_id);
        entry
    }

    /// Decide whether a publisher may connect.
    ///
    /// `takeover` mirrors the per-stream configuration: `Never` refuses a second
    /// publisher, `SameIp` allows a reconnect from the same source address, and
    /// `Always` accepts any authenticated publisher.
    #[must_use]
    pub fn takeover(&self, entry: &StreamEntry, peer_ip: IpAddr, policy: i32) -> Takeover {
        let guard = entry.publisher.read();
        let Some(current) = guard.as_ref() else {
            return Takeover::Free;
        };
        if current.kick.load(Ordering::Relaxed) {
            return Takeover::Replace;
        }
        match policy {
            // 0 = never, 1 = same ip, 2 = always (the `streams.takeover` column).
            0 => Takeover::Conflict,
            2 => Takeover::Replace,
            _ => {
                if current.peer_ip == peer_ip {
                    Takeover::Replace
                } else {
                    Takeover::Conflict
                }
            }
        }
    }

    /// Run the takeover check for the handshake on `socket` and, if it passes,
    /// hold an `ingest.max_streams` slot for it, in one step.
    ///
    /// The check and the claim happen under one lock, so two handshakes cannot
    /// both see the last slot free. A replacement holds a slot too: if the old
    /// publisher leaves before the new one is registered, the stream keeps its
    /// slot. A slot is given back with [`Self::release_publisher_slot`]; one whose
    /// handshake libsrt refused after the hook expires after `ttl`.
    pub fn claim_publisher_slot(
        &self,
        entry: &StreamEntry,
        socket: i32,
        peer_ip: IpAddr,
        policy: i32,
        max_streams: usize,
        ttl: Duration,
    ) -> SlotClaim {
        let now = Instant::now();
        let mut slots = self.slots.lock();
        slots.retain(|_, (_, at)| now.saturating_duration_since(*at) < ttl);
        // Accepted-but-unfinished handshakes wait at most `ttl`; bound the map
        // anyway so a valid key cannot grow it without limit while it runs.
        let slot_limit = max_streams.saturating_mul(2).max(64);
        if !slots.contains_key(&socket) && slots.len() >= slot_limit {
            return SlotClaim::Full;
        }
        let takeover = self.takeover(entry, peer_ip, policy);
        match takeover {
            Takeover::Conflict => return SlotClaim::Conflict,
            // The stream already holds a slot through its live publisher.
            Takeover::Replace => {}
            Takeover::Free => {
                if self.streams_holding_a_slot(&slots, entry.stream_id) >= max_streams {
                    return SlotClaim::Full;
                }
            }
        }
        slots.insert(socket, (entry.stream_id, now));
        SlotClaim::Granted(takeover)
    }

    /// Streams other than `except` that hold an `ingest.max_streams` slot: a
    /// live publisher or a claim of an accepted handshake.
    ///
    /// Each stream's publisher is read once, so a publisher that leaves while
    /// this runs is counted either as live or by its stream's claim, never as
    /// neither. `clear_publisher` does not take the slot lock.
    fn streams_holding_a_slot(&self, slots: &HashMap<i32, (i64, Instant)>, except: i64) -> usize {
        let claimed: std::collections::HashSet<i64> = slots
            .values()
            .map(|(id, _)| *id)
            .filter(|id| *id != except)
            .collect();
        let entries: Vec<_> = self
            .streams
            .read()
            .iter()
            .map(|(id, e)| (*id, Arc::clone(e)))
            .collect();
        let held = entries
            .iter()
            .filter(|(id, e)| {
                *id != except && (claimed.contains(id) || e.publisher.read().is_some())
            })
            .count();
        // A claimed stream whose entry is gone still holds its slot.
        let gone = claimed
            .iter()
            .filter(|id| !entries.iter().any(|(e, _)| e == *id))
            .count();
        held + gone
    }

    /// Give back the slot of the handshake on `socket`: its publisher is
    /// registered (and counts as live) or its connection was closed. Other
    /// handshakes of the same stream keep theirs.
    pub fn release_publisher_slot(&self, socket: i32) {
        self.slots.lock().remove(&socket);
    }

    /// Mark a publisher as live and return the previous session, if it is being
    /// replaced.
    pub fn set_publisher(
        &self,
        entry: &StreamEntry,
        session: Arc<PublisherSession>,
    ) -> Option<Arc<PublisherSession>> {
        let (previous, was_empty) = {
            let mut publisher = entry.publisher.write();
            let previous = publisher.replace(session);
            let was_empty = previous.is_none();
            // The state follows under the same lock as a removal's transition:
            // a cleanup that already took the old session cannot mark this
            // stream offline after the replacement was registered.
            *entry.state.write() = StreamState::Live;
            *entry.last_change.write() = Instant::now();
            (previous, was_empty)
        };
        if let Some(prev) = &previous {
            // The old socket must be closed by its worker.
            prev.kick.store(true, Ordering::Relaxed);
        }
        self.notify(
            entry.stream_id,
            &entry.publisher_key,
            TransitionKind::PublisherConnected,
        );
        if was_empty {
            self.notify(
                entry.stream_id,
                &entry.publisher_key,
                TransitionKind::StreamLive,
            );
        }
        previous
    }

    /// Check the takeover policy and register `session` atomically.
    ///
    /// Returns `false` when the stream's policy refuses this publisher; the
    /// caller then closes the accepted socket. Holding the registry read lock
    /// keeps a concurrent idle-timeout removal from detaching the entry between
    /// the check and the registration.
    #[must_use]
    pub fn try_set_publisher(
        &self,
        entry: &StreamEntry,
        session: Arc<PublisherSession>,
        peer_ip: IpAddr,
        policy: i32,
    ) -> bool {
        let streams = self.streams.read();
        let registered = streams
            .get(&entry.stream_id)
            .is_some_and(|e| std::ptr::eq(Arc::as_ptr(e), entry));
        if !registered {
            return false;
        }
        let (previous, was_empty) = {
            let mut publisher = entry.publisher.write();
            if entry.retired.load(Ordering::Acquire) {
                return false;
            }
            if let Some(current) = publisher.as_ref()
                && !current.kick.load(Ordering::Relaxed)
            {
                let allowed = match policy {
                    // 0 = never, 1 = same ip, 2 = always.
                    0 => false,
                    2 => true,
                    _ => current.peer_ip == peer_ip,
                };
                if !allowed {
                    return false;
                }
            }
            let previous = publisher.replace(session);
            let was_empty = previous.is_none();
            *entry.state.write() = StreamState::Live;
            *entry.last_change.write() = Instant::now();
            (previous, was_empty)
        };
        drop(streams);
        if let Some(prev) = &previous {
            prev.kick.store(true, Ordering::Relaxed);
        }
        self.notify(
            entry.stream_id,
            &entry.publisher_key,
            TransitionKind::PublisherConnected,
        );
        if was_empty {
            self.notify(
                entry.stream_id,
                &entry.publisher_key,
                TransitionKind::StreamLive,
            );
        }
        true
    }

    /// Mark the publisher as gone and start the draining timer.
    ///
    /// Unconditional variant for tests and fixtures; the worker uses
    /// [`Self::clear_publisher_if_current`].
    pub fn clear_publisher(&self, entry: &StreamEntry) {
        // The guard must end before the write lock below: parking_lot's RwLock
        // is not reentrant and a held read guard would deadlock the writer.
        let current = entry.publisher.read().as_ref().cloned();
        if let Some(current) = current {
            self.clear_publisher_if_current(entry, &current);
        }
    }

    /// Mark the publisher as gone only when `session` is still the registered
    /// one, and start the draining timer.
    ///
    /// A takeover replaces the session before the old connection is cleaned up
    /// (the accept thread registers the replacement, then the worker wakes and
    /// removes the kicked socket). Clearing unconditionally would drop the
    /// replacement, report the stream offline and free its slot for a third
    /// publisher. The check and the removal are one step under the lock.
    pub fn clear_publisher_if_current(&self, entry: &StreamEntry, session: &Arc<PublisherSession>) {
        let mut publisher = entry.publisher.write();
        if !publisher
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            return;
        }
        publisher.take();
        // Under the same lock as set_publisher: a replacement registered in
        // between would otherwise be reported offline by this transition.
        *entry.state.write() = StreamState::Draining;
        *entry.last_change.write() = Instant::now();
        drop(publisher);
        self.notify(
            entry.stream_id,
            &entry.publisher_key,
            TransitionKind::PublisherDisconnected,
        );
        self.notify(
            entry.stream_id,
            &entry.publisher_key,
            TransitionKind::StreamOffline,
        );
    }

    /// Register a player.
    ///
    /// Returns `None` when the global limit, the per-stream limit or the limit of
    /// sessions per player key is reached; the caller rejects the handshake with
    /// 429. Running sessions are never replaced.
    pub fn add_player(
        &self,
        entry: &StreamEntry,
        player_key: &str,
        peer_ip: IpAddr,
        latency_ms: u32,
        worker: usize,
        per_stream_limit: usize,
    ) -> Option<Arc<PlayerSession>> {
        // Keep the registry read lock across the membership check and the
        // insertion: tick() removes idle entries under the write lock, so this
        // ordering prevents adding a player to an entry that was removed.
        let streams = self.streams.read();
        if !streams
            .get(&entry.stream_id)
            .is_some_and(|e| std::ptr::eq(Arc::as_ptr(e), entry))
        {
            return None;
        }
        let total_other: usize = streams
            .iter()
            .filter(|(id, _)| **id != entry.stream_id)
            .map(|(_, e)| e.players.read().len())
            .sum();
        let session = {
            let mut players = entry.players.write();
            // Counted under the write lock, so two connections cannot both take
            // the last slot of the key or the stream.
            let same_key = players
                .values()
                .filter(|p| p.player_key == player_key)
                .count();
            if players.len() >= per_stream_limit
                || total_other + players.len() >= self.max_players_total
                || same_key >= self.max_sessions_per_player_key
            {
                return None;
            }
            let id = entry.next_player.fetch_add(1, Ordering::Relaxed);
            let session = Arc::new(PlayerSession {
                stream_id: entry.stream_id,
                player_key: player_key.to_string(),
                peer_ip,
                started: Instant::now(),
                latency_ms,
                worker,
                bytes_sent: AtomicU64::new(0),
                packets_dropped: AtomicU64::new(0),
                kick: std::sync::atomic::AtomicBool::new(false),
            });
            players.insert(id, Arc::clone(&session));
            // A tick that turned the stream Gone before this insert could not kick
            // the new session; close that race here.
            if entry.state() == StreamState::Gone {
                session.kick.store(true, Ordering::Relaxed);
            }
            session
        };
        drop(streams);
        self.notify(
            entry.stream_id,
            &entry.publisher_key,
            TransitionKind::PlayerConnected,
        );
        Some(session)
    }

    /// Remove a player session.
    pub fn remove_player(&self, entry: &StreamEntry, session: &Arc<PlayerSession>) {
        let mut players = entry.players.write();
        let before = players.len();
        players.retain(|_, p| !Arc::ptr_eq(p, session));
        let removed = players.len() != before;
        drop(players);
        if removed {
            self.notify(
                entry.stream_id,
                &entry.publisher_key,
                TransitionKind::PlayerDisconnected,
            );
        }
    }

    /// Total player count.
    #[must_use]
    pub fn player_total(&self) -> usize {
        let entries: Vec<_> = self.streams.read().values().cloned().collect();
        entries.iter().map(|e| e.players.read().len()).sum()
    }

    /// Streams that have a publisher right now.
    #[must_use]
    pub fn publisher_count(&self) -> usize {
        let entries: Vec<_> = self.streams.read().values().cloned().collect();
        entries
            .iter()
            .filter(|e| e.publisher.read().is_some())
            .count()
    }

    /// Live stream count.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.streams
            .read()
            .values()
            .filter(|e| e.state() == StreamState::Live)
            .count()
    }

    /// One entry by stream id.
    #[must_use]
    pub fn get(&self, stream_id: i64) -> Option<Arc<StreamEntry>> {
        self.streams.read().get(&stream_id).cloned()
    }

    /// Every entry.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<StreamEntry>> {
        self.streams.read().values().cloned().collect()
    }

    /// Advance the state machine: `Draining -> Gone` after the exit delay, and
    /// entries idle past the timeout are dropped.
    pub fn tick(&self) -> Vec<i64> {
        let now = Instant::now();
        // One snapshot: a reload between the two values would mix them.
        let (exit_delay, idle_timeout) = *self.timers.read();
        let mut candidates = Vec::new();
        // Collect first, mutate after: taking the streams read lock while writing
        // `state`/`last_change` would be a lock-order inversion (write inside
        // read), which deadlocks as soon as a writer waits between the two.
        let entries: Vec<_> = self.streams.read().values().cloned().collect();
        for entry in &entries {
            let state = entry.state();
            let since = now.saturating_duration_since(*entry.last_change.read());
            if state == StreamState::Draining && since >= exit_delay {
                // Re-check under the state lock: set_publisher() and
                // clear_publisher_if_current() change it under the same lock.
                // Keep `last_change`: the idle timeout counts from when the
                // stream lost its publisher, not from the draining transition.
                let mut current = entry.state.write();
                if *current == StreamState::Draining {
                    *current = StreamState::Gone;
                }
                drop(current);
                if entry.state() == StreamState::Gone {
                    for player in entry.players.read().values() {
                        player.kick.store(true, Ordering::Relaxed);
                    }
                }
            }
            let state_now = entry.state();
            let since_now = now.saturating_duration_since(*entry.last_change.read());
            if state_now == StreamState::Gone
                && entry.player_count() == 0
                && entry.publisher.read().is_none()
                && since_now >= idle_timeout
            {
                candidates.push(entry.stream_id);
            }
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        let mut streams = self.streams.write();
        let mut by_key = self.by_publisher_key.write();
        for id in candidates {
            // Re-check while holding the write lock: a publisher or player may
            // have arrived while this tick scanned the entries.
            let removable = streams.get(&id).is_some_and(|entry| {
                entry.state() == StreamState::Gone
                    && entry.player_count() == 0
                    && entry.publisher.read().is_none()
                    && now.saturating_duration_since(*entry.last_change.read()) >= idle_timeout
            });
            if removable && let Some(entry) = streams.remove(&id) {
                by_key.remove(&entry.publisher_key);
                removed.push(id);
            }
        }
        removed
    }

    /// Replace the two timers a `SIGHUP` may change
    /// (`docs/CONFIGURATION.md` › Reloading with `SIGHUP`).
    pub fn set_timers(&self, publisher_exit_delay: Duration, idle_timeout: Duration) {
        *self.timers.write() = (publisher_exit_delay, idle_timeout);
    }

    /// Set how much of addresses and keys is shown, at start and on `SIGHUP`.
    pub fn set_privacy(&self, privacy: PrivacyConfig) {
        *self.privacy.write() = privacy;
    }

    /// Whether `read` API keys and webhooks get stream keys in full.
    #[must_use]
    pub fn shows_full_keys(&self) -> bool {
        self.privacy.read().keys == KeyDisplay::Full
    }

    /// The form of a client address for the API, the log and the access log.
    #[must_use]
    pub fn shown_ip(&self, ip: IpAddr) -> IpAddr {
        self.privacy.read().ip_addresses.apply(ip)
    }

    /// Kick every player of a stream and the publisher.
    pub fn kick_stream(&self, stream_id: i64) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        if let Some(p) = entry.publisher.read().as_ref() {
            p.kick.store(true, Ordering::Relaxed);
        }
        for player in entry.players.read().values() {
            player.kick.store(true, Ordering::Relaxed);
        }
        true
    }

    /// Mark only the live publisher of a stream for kick.
    pub fn kick_publisher(&self, stream_id: i64) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let publisher = entry.publisher.read();
        let Some(p) = publisher.as_ref() else {
            return false;
        };
        p.kick.store(true, Ordering::Relaxed);
        true
    }

    /// Kick the live publisher of a stream when it authenticated with a
    /// passphrase revision other than `current_enc`.
    pub fn kick_publisher_stale_passphrase(
        &self,
        stream_id: i64,
        current_enc: Option<&[u8]>,
    ) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let publisher = entry.publisher.read();
        let Some(p) = publisher.as_ref() else {
            return false;
        };
        if p.passphrase_enc.as_deref() == current_enc {
            return false;
        }
        p.kick.store(true, Ordering::Relaxed);
        true
    }

    /// Kick the live publisher of a stream only if it authenticated with
    /// `passphrase_enc`, the encrypted revision that was revoked.
    pub fn kick_publisher_passphrase(&self, stream_id: i64, passphrase_enc: Option<&[u8]>) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let publisher = entry.publisher.read();
        let Some(p) = publisher.as_ref() else {
            return false;
        };
        if p.passphrase_enc.as_deref() != passphrase_enc {
            return false;
        }
        p.kick.store(true, Ordering::Relaxed);
        true
    }

    /// Kick the live publisher of a stream only if it authenticated with `alias_id`.
    pub fn kick_publisher_alias(&self, stream_id: i64, alias_id: i64) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let publisher = entry.publisher.read();
        let Some(p) = publisher.as_ref() else {
            return false;
        };
        if p.publisher_alias_id != Some(alias_id) {
            return false;
        }
        p.kick.store(true, Ordering::Relaxed);
        true
    }

    /// Permanently refuse new publishers for a deleted stream and kick what is
    /// connected now. The flag stays until the stream row is reactivated.
    pub fn retire_stream(&self, stream_id: i64) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        entry.retired.store(true, Ordering::Release);
        if let Some(p) = entry.publisher.read().as_ref() {
            p.kick.store(true, Ordering::Relaxed);
        }
        for player in entry.players.read().values() {
            player.kick.store(true, Ordering::Relaxed);
        }
        true
    }

    /// Clear the deletion flag after the stream row is created/reactivated.
    pub fn reactivate_stream(&self, stream_id: i64) {
        if let Some(entry) = self.get(stream_id) {
            entry.retired.store(false, Ordering::Release);
        }
    }

    /// No socket is left connected: every player was closed by the server.
    pub fn drop_all_players(&self) {
        for entry in self.streams.read().values() {
            for player in entry.players.read().values() {
                player.kick.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Kick every running player session of a stream whose key is not in `keep`.
    pub fn kick_removed_players(&self, stream_id: i64, keep: &[String]) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let mut kicked = false;
        for player in entry.players.read().values() {
            if !keep.iter().any(|key| key == &player.player_key) {
                player.kick.store(true, Ordering::Relaxed);
                kicked = true;
            }
        }
        kicked
    }

    /// Kick every session using a player key. A key can have several sessions.
    pub fn kick_player(&self, stream_id: i64, player_key: &str) -> bool {
        let Some(entry) = self.get(stream_id) else {
            return false;
        };
        let mut kicked = false;
        for player in entry.players.read().values() {
            if player.player_key == player_key {
                player.kick.store(true, Ordering::Relaxed);
                kicked = true;
            }
        }
        kicked
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("streams", &self.streams.read().len())
            .field("players_total", &self.player_total())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        Registry::new(10, Duration::from_secs(5), Duration::from_secs(30))
    }

    fn test_session() -> Arc<PublisherSession> {
        test_session_with_credential(None, None)
    }

    fn test_session_with_alias(publisher_alias_id: Option<i64>) -> Arc<PublisherSession> {
        test_session_with_credential(publisher_alias_id, None)
    }

    fn test_session_with_credential(
        publisher_alias_id: Option<i64>,
        passphrase_enc: Option<Vec<u8>>,
    ) -> Arc<PublisherSession> {
        Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id,
            passphrase_enc,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        })
    }

    #[test]
    fn a_free_stream_accepts_a_publisher() {
        let r = registry();
        let e = r.entry(1, "pub");
        assert_eq!(
            r.takeover(&e, "10.0.0.1".parse().unwrap(), 1),
            Takeover::Free
        );
    }

    #[test]
    fn a_live_stream_refuses_a_second_publisher_under_never() {
        let r = registry();
        let e = r.entry(1, "pub");
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, s);
        assert_eq!(e.state(), StreamState::Live);
        assert_eq!(
            r.takeover(&e, "10.0.0.2".parse().unwrap(), 0),
            Takeover::Conflict
        );
        assert_eq!(
            r.takeover(&e, "10.0.0.1".parse().unwrap(), 0),
            Takeover::Conflict
        );
    }

    #[test]
    fn same_ip_takeover_and_a_different_ip_conflict() {
        let r = registry();
        let e = r.entry(1, "pub");
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, s);
        assert_eq!(
            r.takeover(&e, "10.0.0.1".parse().unwrap(), 1),
            Takeover::Replace
        );
        assert_eq!(
            r.takeover(&e, "10.0.0.9".parse().unwrap(), 1),
            Takeover::Conflict
        );
    }

    #[test]
    fn always_lets_any_publisher_take_over() {
        let r = registry();
        let e = r.entry(1, "pub");
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, s);
        assert_eq!(
            r.takeover(&e, "203.0.113.5".parse().unwrap(), 2),
            Takeover::Replace
        );
    }

    #[test]
    fn replacing_a_publisher_marks_the_old_session_for_kick() {
        let r = registry();
        let e = r.entry(1, "pub");
        let make = || {
            Arc::new(PublisherSession {
                stream_id: 1,
                publisher_key: "pub".into(),
                peer_ip: "10.0.0.1".parse().unwrap(),
                started: Instant::now(),
                worker: 0,
                via_srtla: false,
                publisher_alias_id: None,
                passphrase_enc: None,
                bytes_received: AtomicU64::new(0),
                packets_received: AtomicU64::new(0),
                rtt_ms: AtomicU64::new(0),
                latency_ms: None,
                kick: std::sync::atomic::AtomicBool::new(false),
                bitrate: crate::stats::BitrateWindow::default(),
                srt: crate::stats::SrtReceive::default(),
            })
        };
        let first = make();
        r.set_publisher(&e, Arc::clone(&first));
        let _ = r.set_publisher(&e, make());
        assert!(first.kick.load(Ordering::Relaxed));
    }

    #[test]
    fn a_replaced_publisher_is_not_cleared_by_the_old_connections_cleanup() {
        // The accept thread registers the replacement and kicks the old session;
        // the worker then wakes and removes the old socket. That cleanup must
        // not clear the replacement, or the stream is reported offline, a third
        // publisher may take over, and the slot is double-counted.
        let r = registry();
        let e = r.entry(1, "pub");
        let old = test_session();
        r.set_publisher(&e, Arc::clone(&old));
        let new = test_session();
        r.set_publisher(&e, Arc::clone(&new));

        r.clear_publisher_if_current(&e, &old);
        assert!(
            e.publisher.read().is_some(),
            "the replacement must survive the old connection's cleanup"
        );
        assert_eq!(e.state(), StreamState::Live);

        r.clear_publisher_if_current(&e, &new);
        assert!(e.publisher.read().is_none());
        assert_eq!(e.state(), StreamState::Draining);
    }

    #[test]
    fn player_limits_are_enforced_per_stream_and_in_total() {
        let r = Registry::new(2, Duration::from_secs(5), Duration::from_secs(30));
        let a = r.entry(1, "a");
        let b = r.entry(2, "b");
        assert!(
            r.add_player(&a, "p1", "10.0.0.1".parse().unwrap(), 1000, 0, 10)
                .is_some()
        );
        assert!(
            r.add_player(&a, "p2", "10.0.0.1".parse().unwrap(), 1000, 0, 10)
                .is_some()
        );
        assert!(
            r.add_player(&b, "p3", "10.0.0.1".parse().unwrap(), 1000, 0, 10)
                .is_none(),
            "the global limit of 2 must apply"
        );
    }

    #[test]
    fn a_total_player_limit_of_zero_means_unlimited() {
        let r = Registry::new(0, Duration::from_secs(5), Duration::from_secs(30));
        let e = r.entry(1, "a");
        *e.state.write() = StreamState::Live;
        for n in 0..1100 {
            let key = format!("p{n}");
            assert!(
                r.add_player(&e, &key, "10.0.0.1".parse().unwrap(), 1000, 0, usize::MAX)
                    .is_some(),
                "player {n} was refused"
            );
        }
        assert_eq!(r.player_total(), 1100);
    }

    #[test]
    fn the_per_stream_player_limit_is_enforced() {
        let r = registry();
        let a = r.entry(1, "a");
        assert!(
            r.add_player(&a, "p1", "10.0.0.1".parse().unwrap(), 1000, 0, 1)
                .is_some()
        );
        assert!(
            r.add_player(&a, "p2", "10.0.0.1".parse().unwrap(), 1000, 0, 1)
                .is_none()
        );
    }

    #[test]
    fn removing_a_player_frees_a_slot() {
        let r = registry();
        let a = r.entry(1, "a");
        let p = r
            .add_player(&a, "p1", "10.0.0.1".parse().unwrap(), 1000, 0, 1)
            .unwrap();
        assert_eq!(r.player_total(), 1);
        r.remove_player(&a, &p);
        assert_eq!(r.player_total(), 0);
        assert!(
            r.add_player(&a, "p2", "10.0.0.1".parse().unwrap(), 1000, 0, 1)
                .is_some()
        );
    }

    #[test]
    fn draining_becomes_gone_after_the_exit_delay() {
        let r = Registry::new(10, Duration::from_millis(20), Duration::from_secs(30));
        let e = r.entry(1, "pub");
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, s);
        let player = r
            .add_player(&e, "pl", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        r.clear_publisher(&e);
        assert_eq!(e.state(), StreamState::Draining);
        assert!(!player.kick.load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(40));
        r.tick();
        assert_eq!(e.state(), StreamState::Gone);
        assert!(
            player.kick.load(Ordering::Relaxed),
            "players kept through the exit delay must be kicked when the stream is Gone"
        );
    }

    #[test]
    fn a_player_added_after_the_stream_is_gone_is_kicked() {
        let r = registry();
        let e = r.entry(1, "pub");
        assert_eq!(e.state(), StreamState::Gone);
        let player = r
            .add_player(&e, "pl", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        assert!(
            player.kick.load(Ordering::Relaxed),
            "a session inserted after the Gone transition must not stay"
        );
    }

    #[test]
    fn accepted_publisher_handshakes_have_a_slot_map_bound() {
        let r = registry();
        let e = r.entry(1, "pub");
        let ip = "10.0.0.1".parse().unwrap();
        let ttl = Duration::from_secs(30);
        let limit = 1usize.saturating_mul(2).max(64);
        for socket in 0..limit as i32 {
            assert!(
                matches!(
                    r.claim_publisher_slot(&e, socket, ip, 1, 1, ttl),
                    SlotClaim::Granted(_)
                ),
                "socket {socket} must be within the bound"
            );
        }
        assert_eq!(
            r.claim_publisher_slot(&e, limit as i32, ip, 1, 1, ttl),
            SlotClaim::Full,
            "a handshake beyond the pending slot cap is refused"
        );
    }

    #[test]
    fn a_retired_stream_refuses_a_new_publisher_until_reactivated() {
        let r = registry();
        let e = r.entry(1, "pub");
        let first = test_session();
        r.set_publisher(&e, Arc::clone(&first));
        assert!(r.retire_stream(1));
        assert!(first.kick.load(Ordering::Relaxed));
        assert!(
            !r.try_set_publisher(&e, test_session(), "10.0.0.1".parse().unwrap(), 2),
            "a deleted stream must refuse a late handshake"
        );
        r.reactivate_stream(1);
        assert!(
            r.try_set_publisher(&e, test_session(), "10.0.0.1".parse().unwrap(), 2),
            "reactivating the row clears the deletion flag"
        );
    }

    #[test]
    fn kicking_a_stream_marks_publisher_and_players() {
        let r = registry();
        let e = r.entry(1, "pub");
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, Arc::clone(&s));
        let p = r
            .add_player(&e, "pl", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        assert!(r.kick_stream(1));
        assert!(s.kick.load(Ordering::Relaxed));
        assert!(p.kick.load(Ordering::Relaxed));
    }

    #[test]
    fn kicking_a_publisher_leaves_players_connected() {
        let r = registry();
        let e = r.entry(1, "pub");
        let s = test_session();
        r.set_publisher(&e, Arc::clone(&s));
        let p = r
            .add_player(&e, "pl", "10.1.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        assert!(r.kick_publisher(1));
        assert!(s.kick.load(Ordering::Relaxed));
        assert!(!p.kick.load(Ordering::Relaxed));
    }

    #[test]
    fn revoking_a_passphrase_kicks_only_the_previous_revision() {
        let r = registry();
        let e = r.entry(1, "pub");
        let old_enc = [1u8];
        let old = test_session_with_credential(None, Some(old_enc.to_vec()));
        r.set_publisher(&e, Arc::clone(&old));
        assert!(r.kick_publisher_passphrase(1, Some(&old_enc)));
        assert!(old.kick.load(Ordering::Relaxed));
        let new_enc = [2u8];
        let replacement = test_session_with_credential(None, Some(new_enc.to_vec()));
        r.set_publisher(&e, Arc::clone(&replacement));
        assert!(!r.kick_publisher_passphrase(1, Some(&old_enc)));
        assert!(
            !replacement.kick.load(Ordering::Relaxed),
            "a replacement authenticated with the new passphrase must stay"
        );
        assert!(
            !r.kick_publisher_stale_passphrase(1, Some(&new_enc)),
            "a publisher already on the current revision is stale only against another one"
        );
        r.set_publisher(&e, Arc::clone(&old));
        assert!(r.kick_publisher_stale_passphrase(1, Some(&new_enc)));
        assert!(old.kick.load(Ordering::Relaxed));
    }

    #[test]
    fn revoking_an_alias_kicks_only_the_publisher_that_used_it() {
        let r = registry();
        let e = r.entry(1, "pub");
        let aliased = test_session_with_alias(Some(23));
        r.set_publisher(&e, Arc::clone(&aliased));
        assert!(r.kick_publisher_alias(1, 23));
        assert!(aliased.kick.load(Ordering::Relaxed));
        let other = r.entry(2, "pub2");
        let canonical = test_session_with_alias(None);
        r.set_publisher(&other, Arc::clone(&canonical));
        assert!(!r.kick_publisher_alias(2, 23));
        assert!(!canonical.kick.load(Ordering::Relaxed));
    }

    #[test]
    fn kicking_a_player_key_marks_every_session_using_it() {
        let r = registry();
        let e = r.entry(1, "pub");
        *e.state.write() = StreamState::Live;
        let first = r
            .add_player(&e, "pl", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        let second = r
            .add_player(&e, "pl", "10.0.0.3".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        let other = r
            .add_player(&e, "other", "10.0.0.3".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        assert!(r.kick_player(1, "pl"));
        assert!(first.kick.load(Ordering::Relaxed));
        assert!(second.kick.load(Ordering::Relaxed));
        assert!(
            !other.kick.load(Ordering::Relaxed),
            "another player key must stay connected"
        );
    }

    #[test]
    fn a_player_key_admits_sessions_up_to_its_limit_and_refuses_the_next() {
        let r = registry();
        let e = r.entry(1, "pub");
        *e.state.write() = StreamState::Live;
        let add = |key: &str| r.add_player(&e, key, "10.0.0.2".parse().unwrap(), 1000, 0, 16);
        let sessions: Vec<_> = (0..DEFAULT_SESSIONS_PER_PLAYER_KEY)
            .map(|_| add("pl").expect("the key has a free session"))
            .collect();
        assert!(add("pl").is_none(), "one session too many must be refused");
        assert!(
            sessions.iter().all(|s| !s.kick.load(Ordering::Relaxed)),
            "a refused connection must not disturb the running sessions"
        );
        assert_eq!(e.player_key_sessions("pl"), DEFAULT_SESSIONS_PER_PLAYER_KEY);
        assert!(add("other").is_some(), "another key has its own sessions");
        r.remove_player(&e, &sessions[0]);
        assert!(add("pl").is_some(), "a session that ended frees its slot");
    }

    #[test]
    fn removed_player_keys_are_kicked_while_kept_ones_stay() {
        let r = registry();
        let e = r.entry(1, "pub");
        *e.state.write() = StreamState::Live;
        let kept = r
            .add_player(&e, "kept", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        let removed = r
            .add_player(&e, "removed", "10.0.0.2".parse().unwrap(), 1000, 0, 4)
            .unwrap();
        assert!(r.kick_removed_players(1, &["kept".to_string()]));
        assert!(removed.kick.load(Ordering::Relaxed));
        assert!(
            !kept.kick.load(Ordering::Relaxed),
            "a kept player must stay connected"
        );
    }

    #[test]
    fn a_stream_is_removed_at_idle_timeout_measured_from_publisher_disconnect() {
        let r = Registry::new(10, Duration::from_millis(5), Duration::from_millis(20));
        let e = r.entry(1, "pub");
        r.set_publisher(&e, test_session());
        r.clear_publisher(&e);
        // Past both the exit delay and the idle timeout since the publisher left.
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(r.tick(), vec![1]);
        assert!(r.get(1).is_none());
    }

    #[test]
    fn the_exit_delay_can_be_changed_at_runtime() {
        // docs/CONFIGURATION.md: publisher_exit_delay and idle_streams_timeout
        // take effect on the next transition after a SIGHUP.
        let r = Registry::new(10, Duration::from_secs(3600), Duration::from_secs(3600));
        let e = r.entry(1, "pub");
        r.set_publisher(&e, test_session());
        r.clear_publisher(&e);
        assert_eq!(e.state(), StreamState::Draining);
        r.set_timers(Duration::from_millis(1), Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));
        r.tick();
        assert_eq!(
            e.state(),
            StreamState::Gone,
            "the reloaded exit delay must apply to the next transition"
        );
    }

    #[test]
    fn metrics_counters_reflect_state() {
        let r = registry();
        let e = r.entry(1, "pub");
        assert_eq!(r.live_count(), 0);
        let s = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "pub".into(),
            peer_ip: "10.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: AtomicU64::new(0),
            packets_received: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        r.set_publisher(&e, s);
        assert_eq!(r.live_count(), 1);
    }
}
