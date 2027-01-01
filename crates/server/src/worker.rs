// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! The SRT media worker: one epoll loop per shard, publisher to player fan-out.
//!
//! A worker owns one libsrt epoll instance, a wake pipe, a packet pool and a local
//! map of streams. Publishers and players of the same stream are always placed on
//! the same worker (`hash(stream_key) % N`), so the fan-out needs no cross-thread
//! handoff and no lock (`SERVER-ARCHITECTURE` §1, §3).
//!
//! The loop is deliberately synchronous. libsrt already has its own threads; adding
//! an async runtime on top would add wakers and cross-thread wakeups on the hot
//! path for no benefit (ADR-0005).

use crate::loss_ttl::LossTtl;
use crate::media::{BitrateMeter, PacketPool, SlowPlayer};
use crate::registry::{PlayerSession, PublisherSession, Registry, StreamEntry};
use crate::stats::StreamCounters;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use srt::{Epoll, Socket, Waker};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Tolerance applied to the epoll wait so a kick or a shutdown is noticed quickly
/// without a busy loop.
const POLL_TIMEOUT_MS: i64 = 200;
/// Packets read from one publisher before yielding to the rest of the epoll set.
const BATCH_PER_PUBLISHER: usize = 64;

/// A command from the control plane to a worker.
#[derive(Debug)]
pub enum Command {
    /// Take a newly accepted publisher socket and start reading it.
    AddPublisher {
        entry: Arc<StreamEntry>,
        session: Arc<PublisherSession>,
        socket: Socket,
        counters: Arc<StreamCounters>,
        /// Arrived through the internal SRTLA listener.
        via_srtla: bool,
    },
    /// Take a newly accepted player socket.
    AddPlayer {
        entry: Arc<StreamEntry>,
        session: Arc<PlayerSession>,
        socket: Socket,
    },
    /// Close the publisher socket of a stream.
    DropPublisher { stream_id: i64 },
    /// Close one player.
    DropPlayer { stream_id: i64, player_key: String },
    /// Close everything and return from [`Worker::run`].
    Shutdown,
}

/// Worker startup data.
#[derive(Debug)]
pub struct WorkerConfig {
    /// Shard index, for logs and placement.
    pub index: usize,
    /// Configured latency for accepted player sockets.
    pub player_latency_ms: u32,
    /// Drop ratio above which a slow player is disconnected.
    pub slow_player_drop_ratio: f64,
    pub slow_player_window: Duration,
    /// Per-publisher bitrate limit; 0 disables it.
    pub max_bitrate_kbps: u32,
    pub bitrate_window: Duration,
    /// Disconnect instead of only warning on a bitrate violation.
    pub disconnect_on_bitrate: bool,
    /// `ingest.loss_max_ttl`, the value publisher sockets start with.
    pub loss_max_ttl: i32,
    /// `ingest.loss_report_max_ms`: the time target [`LossTtl`] aims for.
    pub loss_report_max: Duration,
}

/// Why a socket left the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removal {
    Closed,
    Kicked,
    Evicted,
}

#[derive(Debug)]
struct PublisherConn {
    socket: Socket,
    session: Arc<PublisherSession>,
    entry: Arc<StreamEntry>,
    counters: Arc<StreamCounters>,
    meter: BitrateMeter,
    loss_ttl: LossTtl,
}

#[derive(Debug)]
struct PlayerConn {
    socket: Socket,
    session: Arc<PlayerSession>,
    entry: Arc<StreamEntry>,
    slow: SlowPlayer,
}

/// One media worker.
pub struct Worker {
    index: usize,
    epoll: Epoll,
    waker: std::sync::Arc<Waker>,
    commands: Receiver<Command>,
    registry: Arc<Registry>,
    pool: PacketPool,
    publishers: HashMap<i64, PublisherConn>,
    players: HashMap<i64, Vec<PlayerConn>>,
    /// Reverse lookup from a raw socket id to its stream, filled when added.
    publisher_by_fd: HashMap<i32, i64>,
    player_by_fd: HashMap<i32, (i64, usize)>,
    cfg: WorkerConfig,
    round: crate::round::RoundBuffer,
    running: bool,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("index", &self.index)
            .field("publishers", &self.publishers.len())
            .field("streams_with_players", &self.players.len())
            .finish()
    }
}

/// Handle the control plane uses to talk to a worker.
#[derive(Debug, Clone)]
pub struct WorkerHandle {
    pub index: usize,
    pub tx: Sender<Command>,
    waker: std::sync::Arc<Waker>,
}

impl WorkerHandle {
    /// Send a command, logging when the worker is gone.
    pub fn send(&self, cmd: Command) {
        if let Err(e) = self.tx.send(cmd) {
            tracing::warn!(worker = self.index, error = %e, "worker command channel closed");
        } else {
            self.waker.wake();
        }
    }
}

/// Spawn a worker thread. Returns its handle and join handle.
///
/// # Errors
/// Fails when the epoll instance or the wake pipe cannot be created.
pub fn spawn(
    cfg: WorkerConfig,
    registry: Arc<Registry>,
) -> std::io::Result<(WorkerHandle, std::thread::JoinHandle<()>)> {
    let (tx, rx) = crossbeam_channel::bounded(256);
    let index = cfg.index;
    let mut worker = Worker::new(cfg, registry, rx)?;
    let handle = WorkerHandle {
        index,
        tx,
        waker: std::sync::Arc::clone(&worker.waker),
    };
    let thread = std::thread::Builder::new()
        .name(format!("srt-io-{index}"))
        .spawn(move || {
            if let Err(e) = worker.run() {
                tracing::error!(worker = index, error = %e, "media worker stopped");
            }
        })?;
    Ok((handle, thread))
}

impl Worker {
    /// Build a worker. Not public: use [`spawn`].
    fn new(
        cfg: WorkerConfig,
        registry: Arc<Registry>,
        commands: Receiver<Command>,
    ) -> std::io::Result<Self> {
        let epoll = Epoll::new().map_err(|e| std::io::Error::other(e.to_string()))?;
        let waker = std::sync::Arc::new(Waker::new()?);
        epoll
            .add_system(waker.read_fd(), srt::ffi::SRT_EPOLL_IN)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self {
            index: cfg.index,
            epoll,
            waker,
            commands,
            registry,
            pool: PacketPool::new(crate::media::POOL_SIZE),
            publishers: HashMap::new(),
            players: HashMap::new(),
            publisher_by_fd: HashMap::new(),
            player_by_fd: HashMap::new(),
            cfg,
            round: crate::round::RoundBuffer::new(BATCH_PER_PUBLISHER, crate::media::BUFFER_SIZE),
            running: true,
        })
    }

    /// The loop: wait, handle commands, read publishers, fan out.
    ///
    /// # Errors
    /// Only when libsrt reports an unrecoverable epoll failure.
    pub fn run(&mut self) -> std::io::Result<()> {
        let mut events = Vec::with_capacity(64);
        let mut system = Vec::with_capacity(8);
        while self.running {
            // Commands first: a new socket becomes visible to this round's epoll.
            self.drain_commands();

            match self
                .epoll
                .wait_with_system(POLL_TIMEOUT_MS, &mut events, &mut system)
            {
                Ok(_) => {}
                Err(e) if e.major.is_transient() => continue,
                Err(e) => {
                    return Err(std::io::Error::other(format!("srt epoll failed: {e}")));
                }
            }

            if !system.is_empty() {
                self.waker.drain();
                self.drain_commands();
            }

            // Fan out one readable publisher at a time. A socket may also report
            // writability; the send path is non-blocking, so only readiness of the
            // publisher matters for data flow.
            let indexes: Vec<usize> = (0..events.len()).filter(|&i| events[i].readable).collect();
            for i in indexes {
                let fd = events[i].socket;
                if let Some(stream_id) = self.publisher_by_fd.get(&fd).copied() {
                    self.pump_publisher(stream_id);
                }
            }

            self.check_kicks();
            self.tick();
        }
        Ok(())
    }

    fn drain_commands(&mut self) {
        loop {
            match self.commands.try_recv() {
                Ok(Command::AddPublisher {
                    entry,
                    session,
                    socket,
                    counters,
                    via_srtla,
                }) => self.add_publisher(entry, session, socket, counters, via_srtla),
                Ok(Command::AddPlayer {
                    entry,
                    session,
                    socket,
                }) => self.add_player(entry, session, socket),
                Ok(Command::DropPublisher { stream_id }) => self.drop_publisher(stream_id),
                Ok(Command::DropPlayer {
                    stream_id,
                    player_key,
                }) => {
                    self.drop_player_by_key(stream_id, &player_key);
                }
                Ok(Command::Shutdown) => {
                    self.shutdown();
                    self.running = false;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.shutdown();
                    self.running = false;
                    break;
                }
            }
        }
        // A new socket must be visible to the epoll before the next wait.
        if let Some(conn) = self.publishers.values().last() {
            let _ = conn;
        }
    }

    fn add_publisher(
        &mut self,
        entry: Arc<StreamEntry>,
        session: Arc<PublisherSession>,
        socket: Socket,
        counters: Arc<StreamCounters>,
        via_srtla: bool,
    ) {
        // A hand-off can be overtaken by another publisher's handshake before
        // this command runs. Only the session the registry currently holds may
        // enter the worker; an older one must not evict its replacement and
        // leave the registry live without a socket.
        let still_current = match self.registry.get(entry.stream_id) {
            Some(current_entry) if Arc::ptr_eq(&current_entry, &entry) => current_entry
                .publisher
                .read()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &session)),
            _ => false,
        };
        if !still_current {
            tracing::debug!(stream = entry.stream_id, "stale publisher hand-off ignored");
            let _ = socket.close();
            return;
        }
        // The socket may already be closed: a publisher that disconnects between
        // `srt_accept` and this call must not leave the registry believing the
        // stream is live. Check before registering anything.
        if !socket.is_connected() && socket.state() != srt::ffi::SRTS_CONNECTING {
            tracing::debug!(
                stream = entry.stream_id,
                "publisher closed before the worker took it"
            );
            self.registry.clear_publisher_if_current(&entry, &session);
            let _ = socket.close();
            return;
        }
        let fd = socket.as_raw();
        if let Err(e) = self.epoll.add(&socket, srt::ffi::SRT_EPOLL_IN) {
            tracing::warn!(error = %e, stream = entry.stream_id, "cannot watch publisher socket");
            self.registry.clear_publisher_if_current(&entry, &session);
            let _ = socket.close();
            return;
        }
        let now = Instant::now();
        self.publisher_by_fd.insert(fd, entry.stream_id);
        // A takeover replaces the connection under the same stream id: the old
        // socket leaves the epoll and the fd map with it, or the map grows on
        // every takeover and a reused fd is attributed to the old stream.
        if let Some(old) = self.publishers.remove(&entry.stream_id) {
            let _ = self.epoll.remove(&old.socket);
            self.publisher_by_fd.remove(&old.socket.as_raw());
        }
        let (loss_max_ttl, loss_report_max) = if via_srtla {
            crate::loss_ttl::srtla_policy(self.cfg.loss_max_ttl, self.cfg.loss_report_max)
        } else {
            (self.cfg.loss_max_ttl, self.cfg.loss_report_max)
        };
        self.publishers.insert(
            entry.stream_id,
            PublisherConn {
                socket,
                session,
                entry,
                counters,
                meter: BitrateMeter::new(self.cfg.max_bitrate_kbps, self.cfg.bitrate_window, now),
                loss_ttl: LossTtl::new(loss_max_ttl, loss_report_max),
            },
        );
        // The wake pipe may still hold the byte written by the accepting thread.
        self.waker.drain();
    }

    fn add_player(&mut self, entry: Arc<StreamEntry>, session: Arc<PlayerSession>, socket: Socket) {
        let fd = socket.as_raw();
        // libsrt rejects most option changes on a connected socket ("Cannot do
        // this operation on a CONNECTED or LISTENING socket"). The player latency
        // and too-late-drop behaviour are therefore configured on the listener and
        // inherited by every accepted player; only the send-sync flag can still be
        // changed here.
        if let Err(e) = socket.set_bool(srt::ffi::SRTO_SNDSYN, false) {
            // Usually a player that left between accept and hand-off. Its slot
            // was taken at admission and must be given back; the socket closes
            // when it is dropped here.
            tracing::warn!(error = %e, "cannot make a player socket non-blocking");
            self.registry.remove_player(&entry, &session);
            return;
        }
        let now = Instant::now();
        let stream_id = entry.stream_id;
        let list = self.players.entry(stream_id).or_default();
        let idx = list.len();
        let slow = SlowPlayer::new(
            self.cfg.slow_player_window,
            self.cfg.slow_player_drop_ratio,
            now,
        );
        list.push(PlayerConn {
            socket,
            session,
            entry,
            slow,
        });
        self.player_by_fd.insert(fd, (stream_id, idx));
        self.waker.drain();
    }

    /// Read up to a batch from one publisher and fan it out.
    fn pump_publisher(&mut self, stream_id: i64) {
        if self
            .publishers
            .get(&stream_id)
            .is_some_and(|c| c.session.kick.load(Ordering::Relaxed))
        {
            return;
        }
        let mut read = 0usize;
        let mut read_error = None;
        let mut batch: Vec<(usize, usize)> = Vec::with_capacity(BATCH_PER_PUBLISHER);

        for _ in 0..BATCH_PER_PUBLISHER {
            let Some(buf) = self.pool.take() else {
                // The pool is exhausted: the worker is behind. Counting a drop is
                // more honest than growing the pool under memory pressure.
                if let Some(conn) = self.publishers.get(&stream_id) {
                    conn.counters
                        .packets_dropped
                        .fetch_add(1, Ordering::Relaxed);
                }
                break;
            };
            let Some(conn) = self.publishers.get(&stream_id) else {
                self.pool.release();
                break;
            };
            // A peer that closed cleanly also raises EPOLL_ERR/EPOLL_IN with no
            // data. Check the state before and after a failed read so a closed
            // publisher is removed instead of being polled forever.
            if !conn.socket.is_connected() && conn.socket.state() != srt::ffi::SRTS_CONNECTING {
                self.pool.release();
                read_error = Some(srt::SrtError::from_code(srt::ffi::SRT_ECONNLOST));
                break;
            }
            match conn.socket.recv(buf) {
                Ok(n) if n > 0 => {
                    read += 1;
                    conn.counters.bytes.fetch_add(n as u64, Ordering::Relaxed);
                    conn.counters.packets.fetch_add(1, Ordering::Relaxed);
                    conn.session
                        .bytes_received
                        .fetch_add(n as u64, Ordering::Relaxed);
                    conn.session
                        .packets_received
                        .fetch_add(1, Ordering::Relaxed);
                    if let Some(conn) = self.publishers.get_mut(&stream_id) {
                        conn.meter.add(n);
                    }
                    // The payload is copied once into a per-round buffer slot;
                    // without that, the pool borrow and the fan-out borrow would
                    // overlap. One copy per packet is the cost of keeping the pool
                    // free of aliasing, and it stays in L1.
                    let slot = self.round.buffer();
                    if slot.len() < n {
                        // The round is full; the next round continues.
                        self.pool.release();
                        break;
                    }
                    slot[..n].copy_from_slice(&buf[..n]);
                    let offset = self.round.push(n);
                    batch.push((offset, n));
                    self.pool.release();
                }
                Ok(_) => {
                    self.pool.release();
                    break;
                }
                Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) => {
                    self.pool.release();
                    // A closed peer often leaves the queue empty rather than
                    // raising an error; the state is the reliable signal.
                    if !conn.socket.is_connected() {
                        read_error = Some(srt::SrtError::from_code(srt::ffi::SRT_ECONNLOST));
                    }
                    break;
                }
                Err(e) => {
                    self.pool.release();
                    read_error = Some(e);
                    break;
                }
            }
        }

        self.fan_out_batch(stream_id, batch);

        if let Some(e) = read_error {
            tracing::debug!(stream = stream_id, error = %e, "publisher read failed");
            self.remove_publisher(stream_id, Removal::Closed);
            return;
        }
        if read == 0 && !self.publishers.contains_key(&stream_id) {
            return;
        }
        self.check_bitrate(stream_id);
    }

    /// Fan out a staged read batch from the round buffer to every player.
    ///
    /// The payload slice and the player map are disjoint fields of `self`, so
    /// the borrows are split explicitly instead of going through a method call.
    /// A publisher kicked while its batch was being read must not forward the
    /// rest of it.
    fn fan_out_batch(&mut self, stream_id: i64, batch: Vec<(usize, usize)>) {
        let publishers = &self.publishers;
        let round = &self.round;
        let players = &mut self.players;
        for (offset, len) in batch {
            if publishers
                .get(&stream_id)
                .is_some_and(|c| c.session.kick.load(Ordering::Relaxed))
            {
                break;
            }
            let Some(list) = players.get_mut(&stream_id) else {
                continue;
            };
            let data = round.slice(offset, len);
            for player in list.iter_mut() {
                if player.session.kick.load(Ordering::Relaxed) {
                    continue;
                }
                match player.socket.send(data) {
                    Ok(_) => {
                        player.slow.sent();
                        player
                            .session
                            .bytes_sent
                            .fetch_add(data.len() as u64, Ordering::Relaxed);
                    }
                    Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {
                        // This player is behind. Dropping the packet is the
                        // documented policy; the publisher is never slowed down.
                        player.slow.dropped();
                        player
                            .session
                            .packets_dropped
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        player.session.kick.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        self.round.clear();
    }

    fn check_bitrate(&mut self, stream_id: i64) {
        let now = Instant::now();
        let Some(conn) = self.publishers.get_mut(&stream_id) else {
            return;
        };
        let Some(kbps) = conn.meter.close(now) else {
            return;
        };
        // One cheap ioctl per closed window: libsrt always has an RTT estimate
        // for a connected socket (the SLS adapter NOALBS uses needs a number,
        // not null), and its receive counters give the window's loss and drops.
        match conn.socket.stats() {
            Ok(s) => {
                conn.session
                    .rtt_ms
                    .store(s.ms_rtt.to_bits(), Ordering::Relaxed);
                conn.session.srt.record(&s, conn.meter.window(), now);
            }
            Err(e) => {
                tracing::debug!(stream = stream_id, error = %e, "cannot read publisher stats")
            }
        }
        conn.session.bitrate.record(kbps, conn.meter.window(), now);
        if !conn.meter.over_limit(kbps) {
            return;
        }
        tracing::warn!(
            stream = stream_id,
            kbps,
            limit = self.cfg.max_bitrate_kbps,
            "bitrate limit exceeded"
        );
        if self.cfg.disconnect_on_bitrate {
            self.remove_publisher(stream_id, Removal::Evicted);
        }
    }

    fn check_kicks(&mut self) {
        let kicked_publishers: Vec<i64> = self
            .publishers
            .values()
            .filter(|c| c.session.kick.load(Ordering::Relaxed))
            .map(|c| c.entry.stream_id)
            .collect();
        for id in kicked_publishers {
            self.remove_publisher(id, Removal::Kicked);
        }

        let mut evicted: Vec<(i64, usize)> = Vec::new();
        let now = Instant::now();
        for (stream_id, list) in self.players.iter_mut() {
            for (idx, player) in list.iter_mut().enumerate() {
                if player.session.kick.load(Ordering::Relaxed) {
                    evicted.push((*stream_id, idx));
                } else if player.slow.evaluate(now) {
                    tracing::info!(
                        stream = *stream_id,
                        player = %crate::secret::redact(&player.session.player_key),
                        "disconnecting a slow player"
                    );
                    player.session.kick.store(true, Ordering::Relaxed);
                    evicted.push((*stream_id, idx));
                }
            }
        }
        // Remove from the back so indices stay valid.
        evicted.sort_unstable_by(|a, b| b.cmp(a));
        for (stream_id, idx) in evicted {
            self.remove_player_at(stream_id, idx);
        }
    }

    fn tick(&mut self) {
        // A publisher that was closed by the peer may never produce another epoll
        // event, so liveness is also checked on the timeout path. This runs once
        // per poll timeout (200 ms), which is fast enough to free the stream for a
        // reconnect and slow enough to cost nothing.
        let closed: Vec<i64> = self
            .publishers
            .iter()
            .filter(|(_, c)| {
                let state = c.socket.state();
                !c.session.kick.load(Ordering::Relaxed)
                    && state != srt::ffi::SRTS_CONNECTED
                    && state != srt::ffi::SRTS_CONNECTING
            })
            .map(|(id, _)| *id)
            .collect();
        for id in closed {
            self.remove_publisher(id, Removal::Closed);
        }
        // The same for players: a disconnected player must free its slot.
        let dead_players: Vec<(i64, usize)> = self
            .players
            .iter()
            .flat_map(|(id, list)| {
                list.iter()
                    .enumerate()
                    .filter(|(_, p)| p.socket.state() != srt::ffi::SRTS_CONNECTED)
                    .map(move |(i, _)| (*id, i))
            })
            .collect();
        for (stream_id, idx) in dead_players.into_iter().rev() {
            self.remove_player_at(stream_id, idx);
        }
        self.bound_loss_reports();
    }

    /// Aim for `ingest.loss_report_max_ms` by adapting each publisher's
    /// `SRTO_LOSSMAXTTL` to its packet rate, see [`LossTtl`].
    fn bound_loss_reports(&mut self) {
        let now = Instant::now();
        for (stream_id, conn) in &mut self.publishers {
            if !conn.loss_ttl.due(now) {
                continue;
            }
            let stats = match conn.socket.stats() {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(stream = *stream_id, error = %e, "cannot read publisher stats");
                    continue;
                }
            };
            // Only packets libsrt stores move its loss-report countdown; a
            // duplicate (an SRTLA copy or a repeated retransmission) is
            // rejected before it, so the unique counter is the right rate.
            let Some(ttl) = conn.loss_ttl.observe(stats.pkt_recv_unique_total, now) else {
                continue;
            };
            match conn.socket.set_int(srt::ffi::SRTO_LOSSMAXTTL, ttl) {
                Ok(()) => {
                    conn.loss_ttl.applied(ttl);
                    tracing::debug!(stream = *stream_id, ttl, "loss report wait adapted");
                }
                Err(e) => {
                    tracing::debug!(stream = *stream_id, error = %e, "cannot set SRTO_LOSSMAXTTL")
                }
            }
        }
    }

    fn drop_publisher(&mut self, stream_id: i64) {
        self.remove_publisher(stream_id, Removal::Kicked);
    }

    fn drop_player_by_key(&mut self, stream_id: i64, player_key: &str) {
        let idx = self
            .players
            .get(&stream_id)
            .and_then(|list| list.iter().position(|p| p.session.player_key == player_key));
        if let Some(idx) = idx {
            self.remove_player_at(stream_id, idx);
        }
    }

    fn remove_publisher(&mut self, stream_id: i64, why: Removal) {
        if let Some(conn) = self.publishers.remove(&stream_id) {
            let _ = self.epoll.remove(&conn.socket);
            self.publisher_by_fd.remove(&conn.socket.as_raw());
            self.registry
                .clear_publisher_if_current(&conn.entry, &conn.session);
            tracing::debug!(stream = stream_id, ?why, "publisher socket closed");
        }
    }

    fn remove_player_at(&mut self, stream_id: i64, idx: usize) {
        let Some(list) = self.players.get_mut(&stream_id) else {
            return;
        };
        if idx >= list.len() {
            return;
        }
        let player = list.remove(idx);
        let _ = self.epoll.remove(&player.socket);
        self.player_by_fd.remove(&player.socket.as_raw());
        self.registry.remove_player(&player.entry, &player.session);
        if list.is_empty() {
            self.players.remove(&stream_id);
        }
        // Indices shifted; rebuild the reverse index for this stream.
        self.reindex_players(stream_id);
    }

    fn reindex_players(&mut self, stream_id: i64) {
        let Some(list) = self.players.get(&stream_id) else {
            return;
        };
        let fds: Vec<(i32, usize)> = list
            .iter()
            .enumerate()
            .map(|(i, p)| (p.socket.as_raw(), i))
            .collect();
        for (fd, idx) in fds {
            self.player_by_fd.insert(fd, (stream_id, idx));
        }
    }

    fn shutdown(&mut self) {
        for (_, conn) in self.publishers.drain() {
            let _ = conn.socket.close();
            self.registry
                .clear_publisher_if_current(&conn.entry, &conn.session);
        }
        for (_, list) in self.players.drain() {
            for player in list {
                let _ = player.socket.close();
                self.registry.remove_player(&player.entry, &player.session);
            }
        }
        self.publisher_by_fd.clear();
        self.player_by_fd.clear();
    }

    /// Wake the worker from another thread.
    pub fn wake(&self) {
        self.waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;
    use srt::{Listener, LiveOptions};
    use std::time::Duration;

    fn worker_config(index: usize) -> WorkerConfig {
        WorkerConfig {
            index,
            player_latency_ms: 120,
            slow_player_drop_ratio: 5.0,
            slow_player_window: Duration::from_secs(10),
            max_bitrate_kbps: 0,
            bitrate_window: Duration::from_secs(5),
            disconnect_on_bitrate: false,
            loss_max_ttl: 30,
            loss_report_max: Duration::from_millis(50),
        }
    }

    /// A connected SRT pair: the accepted socket and the caller that keeps the
    /// connection open for as long as it lives.
    fn connected_sockets() -> (Socket, Socket) {
        let opts = LiveOptions {
            latency_ms: 120,
            peer_latency_ms: 120,
            ..LiveOptions::default()
        };
        let listener = Listener::builder().unwrap();
        opts.apply_listener(listener.socket()).unwrap();
        listener
            .bind_addr(&"127.0.0.1:0".parse().unwrap(), 8)
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let caller = std::thread::spawn(move || {
            let s = Socket::new().unwrap();
            s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
                .unwrap();
            s.set_int(srt::ffi::SRTO_RCVLATENCY, 120).unwrap();
            s.set_int(srt::ffi::SRTO_PEERLATENCY, 120).unwrap();
            s.set_string(srt::ffi::SRTO_STREAMID, "publish/x").unwrap();
            // SAFETY is inside srt; the server crate forbids unsafe, so the test
            // connects through the safe wrapper.
            s.connect(&addr).expect("connect");
            s
        });
        // `srt_accept` returns EASYNCRCV until the handshake completed; polling is
        // what the server's accept loop does too.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (accepted, _) = loop {
            match listener.accept() {
                Ok(v) => break v,
                Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        let caller = caller.join().unwrap();
        caller.set_bool(srt::ffi::SRTO_SNDSYN, false).unwrap();
        accepted.set_bool(srt::ffi::SRTO_RCVSYN, false).unwrap();
        (accepted, caller)
    }

    fn test_session(stream_id: i64) -> Arc<PublisherSession> {
        Arc::new(PublisherSession {
            stream_id,
            publisher_key: "publish/x".into(),
            peer_ip: "127.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: std::sync::atomic::AtomicU64::new(0),
            packets_received: std::sync::atomic::AtomicU64::new(0),
            rtt_ms: std::sync::atomic::AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        })
    }

    /// Start a caller, a listener, and hand the accepted socket to a worker.
    fn connected_pair(stream_id: i64) -> (Socket, Socket, Arc<StreamEntry>, WorkerHandle) {
        let (accepted, caller) = connected_sockets();
        let registry = Arc::new(Registry::new(
            100,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(stream_id, "publish/x");
        let (handle, thread) = spawn(worker_config(0), Arc::clone(&registry)).unwrap();
        // The thread owns the worker; this test only exercises the command path.
        drop(thread);
        (accepted, caller, entry, handle)
    }

    #[test]
    fn a_worker_starts_and_stops_on_command() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let (handle, thread) = spawn(worker_config(0), registry).unwrap();
        handle.send(Command::Shutdown);
        thread.join().unwrap();
    }

    #[test]
    fn a_dropped_command_channel_stops_the_worker() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let (handle, thread) = spawn(worker_config(1), registry).unwrap();
        drop(handle);
        thread.join().unwrap();
    }

    #[test]
    fn a_publisher_socket_is_accepted_and_closed_again() {
        let (_accepted, _caller, entry, handle) = connected_pair(1);
        let session = Arc::new(PublisherSession {
            stream_id: 1,
            publisher_key: "publish/x".into(),
            peer_ip: "127.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id: None,
            passphrase_enc: None,
            bytes_received: std::sync::atomic::AtomicU64::new(0),
            packets_received: std::sync::atomic::AtomicU64::new(0),
            rtt_ms: std::sync::atomic::AtomicU64::new(0),
            latency_ms: None,
            kick: std::sync::atomic::AtomicBool::new(false),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        let counters = Arc::new(StreamCounters::default());
        handle.send(Command::AddPublisher {
            entry,
            session,
            socket: _accepted,
            counters,
            via_srtla: false,
        });
        std::thread::sleep(Duration::from_millis(100));
        handle.send(Command::DropPublisher { stream_id: 1 });
        std::thread::sleep(Duration::from_millis(100));
        handle.send(Command::Shutdown);
    }

    #[test]
    fn a_publisher_takeover_leaves_no_stale_fd_entry() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let (_tx, rx) = crossbeam_channel::bounded(4);
        let mut worker = Worker::new(worker_config(4), Arc::clone(&registry), rx).unwrap();
        let (first, _caller_one) = connected_sockets();
        let first_session = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&first_session));
        worker.add_publisher(
            Arc::clone(&entry),
            first_session,
            first,
            Arc::new(StreamCounters::default()),
            false,
        );
        let (second, _caller_two) = connected_sockets();
        let second_session = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&second_session));
        worker.add_publisher(
            Arc::clone(&entry),
            second_session,
            second,
            Arc::new(StreamCounters::default()),
            false,
        );
        assert_eq!(worker.publishers.len(), 1);
        assert_eq!(
            worker.publisher_by_fd.len(),
            1,
            "the replaced socket's fd must not stay in the reverse map"
        );
        worker.shutdown();
    }

    #[test]
    fn a_stale_handoff_cannot_replace_the_registered_publisher() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let current = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&current));
        let stale = test_session(1);
        let (_tx, rx) = crossbeam_channel::bounded(4);
        let mut worker = Worker::new(worker_config(3), Arc::clone(&registry), rx).unwrap();
        let (socket, _caller) = connected_sockets();
        worker.add_publisher(
            Arc::clone(&entry),
            stale,
            socket,
            Arc::new(StreamCounters::default()),
            false,
        );
        assert!(
            !worker.publishers.contains_key(&1),
            "a superseded hand-off must not enter the worker"
        );
        assert!(
            Arc::ptr_eq(entry.publisher.read().as_ref().unwrap(), &current),
            "the registered publisher must not be replaced by a stale hand-off"
        );
        worker.shutdown();
    }

    #[test]
    fn a_kicked_publisher_is_reaped_on_the_poll_timeout_without_traffic() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let session = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&session));
        let (socket, _caller) = connected_sockets();
        let (handle, thread) = spawn(worker_config(6), Arc::clone(&registry)).unwrap();
        handle.send(Command::AddPublisher {
            entry: Arc::clone(&entry),
            session: Arc::clone(&session),
            socket,
            counters: Arc::new(StreamCounters::default()),
            via_srtla: false,
        });
        session.kick.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        while entry.publisher.read().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            entry.publisher.read().is_none(),
            "a kicked publisher must be reaped on the poll timeout, without media events"
        );
        handle.send(Command::Shutdown);
        thread.join().unwrap();
    }

    #[test]
    fn an_srtla_publisher_gets_the_bonded_loss_ttl_floor_not_plain_srt() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let (_tx, rx) = crossbeam_channel::bounded(4);
        let mut worker = Worker::new(worker_config(5), Arc::clone(&registry), rx).unwrap();
        let (socket, _caller) = connected_sockets();
        let session = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&session));
        worker.add_publisher(
            Arc::clone(&entry),
            session,
            socket,
            Arc::new(StreamCounters::default()),
            true,
        );
        assert_eq!(
            worker
                .publishers
                .get(&1)
                .expect("publisher registered")
                .loss_ttl
                .current(),
            crate::loss_ttl::SRTLA_MIN_LOSS_MAX_TTL,
            "an SRTLA publisher must not start at the plain SRT 30-packet cap"
        );
        worker.shutdown();
    }

    #[test]
    fn a_kicked_publisher_forwards_no_queued_media_batch() {
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let session = test_session(1);
        registry.set_publisher(&entry, Arc::clone(&session));
        let (_tx, rx) = crossbeam_channel::bounded(4);
        let mut worker = Worker::new(worker_config(7), Arc::clone(&registry), rx).unwrap();
        let (socket, caller) = connected_sockets();
        worker.add_publisher(
            Arc::clone(&entry),
            Arc::clone(&session),
            socket,
            Arc::new(StreamCounters::default()),
            false,
        );
        let payload = vec![0x47u8; 1316];
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buffered = false;
        while Instant::now() < deadline {
            match caller.send(&payload) {
                Ok(_) => {}
                Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {}
                Err(e) => panic!("send failed: {e}"),
            }
            buffered = worker
                .publishers
                .get(&1)
                .and_then(|c| c.socket.stats().ok())
                .is_some_and(|s| s.pkt_rcv_buf > 0);
            if buffered {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(buffered, "the queued media packet did not arrive in time");
        session.kick.store(true, Ordering::Relaxed);
        worker.pump_publisher(1);
        assert_eq!(
            session.bytes_received.load(Ordering::Relaxed),
            0,
            "a kicked publisher must not forward one more queued batch"
        );
        assert_eq!(session.packets_received.load(Ordering::Relaxed), 0);
        worker.shutdown();
    }

    #[test]
    fn a_player_whose_socket_cannot_be_set_up_leaves_the_registry() {
        let registry = Arc::new(Registry::new(
            100,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let entry = registry.entry(1, "publish/x");
        let session = registry
            .add_player(&entry, "play_x", "127.0.0.1".parse().unwrap(), 120, 0, 10)
            .unwrap();
        assert_eq!(registry.player_total(), 1);
        // A closed socket refuses every option change, like one whose peer left
        // between accept and hand-off.
        let socket = Socket::new().unwrap();
        socket.close();
        let (handle, thread) = spawn(worker_config(2), Arc::clone(&registry)).unwrap();
        handle.send(Command::AddPlayer {
            entry,
            session,
            socket,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while registry.player_total() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            registry.player_total(),
            0,
            "a player the worker could not take must not stay in the registry"
        );
        handle.send(Command::Shutdown);
        thread.join().unwrap();
    }
}
