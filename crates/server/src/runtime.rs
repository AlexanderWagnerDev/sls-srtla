// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Process lifecycle: thread startup, accept loops, signals and shutdown.
//!
//! The runtime owns every thread and every listener. Shutdown is a coordinated
//! sequence (`SERVER-ARCHITECTURE` §8): health starts reporting `draining`, the
//! listeners stop accepting, publishers and players are closed, the database gets a
//! WAL checkpoint, and the process exits 0. A second SIGTERM skips the grace period.
//!
//! The accept loops run on their own threads because `srt_accept` blocks on the
//! listener's accept queue, not on the epoll. Each loop is a small state machine
//! with a wake pipe so shutdown never waits for a handshake.

use crate::auth::Auth;
use crate::config::Config;
use crate::db::Store;
use crate::egress::{self, Egress, PlayerGate};
use crate::ingest::{self, Ingest, PublisherGate};
use crate::registry::Registry;
use crate::srtla_glue::RealPeer;
use crate::stats::{CounterMap, StreamCounters};
use crate::worker::{self, WorkerConfig, WorkerHandle};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often the runtime wakes to poll listeners and tick the registry.
const TICK: Duration = Duration::from_millis(50);

/// Everything the HTTP layer and the webhooks need at runtime.
#[derive(Debug)]
pub struct Shared {
    pub config: Config,
    pub store: Arc<Store>,
    pub auth: Arc<Auth>,
    pub registry: Arc<Registry>,
    pub real_peer: Arc<RealPeer>,
    pub counters: Arc<CounterMap>,
    pub started: Instant,
    /// True once shutdown has begun; `/healthz` reports `draining`.
    pub draining: Arc<AtomicBool>,
    pub srtla: Option<Arc<crate::srtla_glue::SrtlaStatus>>,
    /// Webhook queue. `None` only in tests that do not start one.
    pub webhooks: Option<Arc<crate::webhook_delivery::WebhookHandle>>,
    /// Serialises stream row changes with their registry lifecycle transition.
    pub stream_lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// Settings a `SIGHUP` may change while the server runs.
    pub api_runtime: Arc<arc_swap::ArcSwap<crate::config::ApiRuntime>>,
}

/// The running server.
#[derive(Debug)]
pub struct Server {
    pub shared: Arc<Shared>,
    workers: Vec<WorkerHandle>,
    worker_threads: Vec<std::thread::JoinHandle<()>>,
    accept_threads: Vec<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    ingest: Option<Arc<Ingest>>,
    internal: Option<Arc<Ingest>>,
    egress: Option<Arc<Egress>>,
    srtla: Option<crate::srtla_glue::SrtlaHandle>,
    counters: Arc<CounterMap>,
    webhooks: Option<Arc<crate::webhook_delivery::WebhookHandle>>,
    /// The one status object the internal gate writes and the API reads.
    srtla_status: Arc<crate::srtla_glue::SrtlaStatus>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // A panicking test or an early return must not leave accept threads
        // calling into a closed libsrt handle. `shutdown` consumes self and cannot
        // run here, so the safe ordering is repeated: stop, join the accept loops,
        // then let the listeners drop.
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.accept_threads.drain(..) {
            let _ = thread.join();
        }
        for worker in &self.workers {
            worker.send(crate::worker::Command::Shutdown);
        }
        for thread in self.worker_threads.drain(..) {
            let _ = thread.join();
        }
        if let Some(handle) = self.srtla.take() {
            handle.shutdown();
        }
        self.ingest.take();
        self.internal.take();
        self.egress.take();
    }
}

/// Startup failures.
#[derive(Debug)]
pub enum StartError {
    Srt(String),
    Srtla(String),
    Io(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::Srt(m) => write!(f, "SRT listener: {m}"),
            StartError::Srtla(m) => write!(f, "SRTLA receiver: {m}"),
            StartError::Io(m) => write!(f, "runtime: {m}"),
        }
    }
}

impl std::error::Error for StartError {}

impl Server {
    /// Start every data-plane component.
    ///
    /// # Errors
    /// Fails when a listener cannot bind or a worker thread cannot start. A
    /// partially started server is shut down before the error is returned, so no
    /// socket is leaked.
    pub fn start(
        config: Config,
        store: Arc<Store>,
        auth: Arc<Auth>,
        real_peer: Arc<RealPeer>,
    ) -> Result<Self, StartError> {
        let registry = Arc::new(
            Registry::new(
                config.egress.max_players_total,
                config.server.publisher_exit_delay,
                config.server.idle_streams_timeout,
            )
            .with_sessions_per_player_key(config.egress.max_sessions_per_player_key),
        );
        registry.set_privacy(config.privacy);
        let stop = Arc::new(AtomicBool::new(false));
        let draining = Arc::new(AtomicBool::new(false));
        let counters: Arc<CounterMap> = Arc::new(CounterMap::default());
        // Created before the gates so the internal one can bind groups to streams.
        let srtla_status = Arc::new(crate::srtla_glue::SrtlaStatus::default());

        // Workers first: the accept loops need their handles.
        let worker_count = config.worker_count();
        let mut workers = Vec::with_capacity(worker_count);
        let mut worker_threads = Vec::with_capacity(worker_count);
        for index in 0..worker_count {
            let cfg = WorkerConfig {
                index,
                player_latency_ms: config.egress.latency_ms,
                slow_player_drop_ratio: config.egress.slow_player_drop_ratio,
                slow_player_window: config.egress.slow_player_window,
                max_bitrate_kbps: config.limits.max_bitrate_kbps,
                bitrate_window: config.limits.bitrate_window,
                disconnect_on_bitrate: config.limits.bitrate_action
                    == crate::config::BitrateAction::Disconnect,
                loss_max_ttl: config.ingest.loss_max_ttl,
                loss_report_max: Duration::from_millis(u64::from(config.ingest.loss_report_max_ms)),
            };
            let (handle, thread) = worker::spawn(cfg, Arc::clone(&registry))
                .map_err(|e| StartError::Io(e.to_string()))?;
            workers.push(handle);
            worker_threads.push(thread);
        }

        // Ingest listener. The public listener sees real client addresses, so the
        // gate uses them directly.
        let gate = Arc::new(
            PublisherGate::new(
                Arc::clone(&auth),
                Arc::clone(&registry),
                Arc::clone(&real_peer),
                crate::ingest::GateKind::Public,
                config.ingest.max_streams,
            )
            .with_stream_passphrase_required(config.stream_passphrase_required()),
        );
        let ingest = Ingest::bind(
            config.ingest.listen,
            &config.ingest_options(),
            config.ingest.backlog,
            gate,
            config.ingest.max_latency_ms,
        )
        .map_err(|e| StartError::Srt(e.to_string()))?;
        let ingest = Arc::new(ingest);
        let ingest_addr = ingest
            .local_addr()
            .map_err(|e| StartError::Srt(format!("ingest local address: {e}")))?;

        // Player listener.
        let player_gate = Arc::new(PlayerGate::new(
            Arc::clone(&auth),
            Arc::clone(&registry),
            config.egress.max_players_total,
            config.egress.latency_ms,
            config.egress.min_latency_ms,
            config.egress.max_latency_ms,
            config.egress.max_players_per_stream,
        ));
        let egress = Egress::bind(
            config.egress.listen,
            &config.egress_options(),
            config.egress.backlog,
            player_gate,
        )
        .map_err(|e| StartError::Srt(e.to_string()))?;
        let egress = Arc::new(egress);
        let egress_addr = egress
            .local_addr()
            .map_err(|e| StartError::Srt(format!("egress local address: {e}")))?;

        // Internal listener for SRTLA groups. Loopback only, and every peer must be
        // a known group port: a local process cannot impersonate a publisher.
        // Bound after the public listeners: on an ephemeral port it could
        // otherwise take the port configured for one of them.
        let internal = if config.srtla.enabled {
            let port = if config.srtla.internal_port == 0 {
                0
            } else {
                config.srtla.internal_port
            };
            let bind = if config.ingest.listen.is_ipv6() {
                SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))
            } else {
                SocketAddr::from(([127, 0, 0, 1], port))
            };
            let internal_gate = Arc::new(
                PublisherGate::new(
                    Arc::clone(&auth),
                    Arc::clone(&registry),
                    Arc::clone(&real_peer),
                    crate::ingest::GateKind::Internal,
                    config.ingest.max_streams,
                )
                .with_stream_passphrase_required(config.stream_passphrase_required())
                .with_srtla_status(Arc::clone(&srtla_status)),
            );
            let listener = Ingest::bind(
                bind,
                &config.srtla_ingest_options(),
                config.ingest.backlog,
                internal_gate,
                config.ingest.max_latency_ms,
            )
            .map_err(|e| StartError::Srt(format!("internal SRTLA listener: {e}")))?;
            let addr = listener
                .local_addr()
                .map_err(|e| StartError::Srt(format!("internal SRTLA local address: {e}")))?;
            tracing::info!(addr = %addr, "internal SRTLA listener bound");
            Some((Arc::new(listener), addr))
        } else {
            None
        };

        tracing::info!(
            ingest = %ingest_addr,
            egress = %egress_addr,
            workers = worker_count,
            "SRT listeners bound"
        );

        // Accept loops.
        let mut accept_threads = Vec::new();
        accept_threads.push(spawn_accept_ingest(
            Arc::clone(&ingest),
            workers.clone(),
            Arc::clone(&registry),
            Arc::clone(&counters),
            Arc::clone(&stop),
            Arc::clone(&auth),
        )?);
        if let Some((internal_listener, _addr)) = &internal {
            accept_threads.push(spawn_accept_ingest(
                Arc::clone(internal_listener),
                workers.clone(),
                Arc::clone(&registry),
                Arc::clone(&counters),
                Arc::clone(&stop),
                Arc::clone(&auth),
            )?);
        }
        accept_threads.push(spawn_accept_egress(
            Arc::clone(&egress),
            workers.clone(),
            Arc::clone(&registry),
            Arc::clone(&stop),
        )?);

        let api_runtime = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::config::ApiRuntime::from_config(&config),
        ));
        let shared_srtla = config.srtla.enabled.then(|| Arc::clone(&srtla_status));

        Ok(Self {
            shared: Arc::new(Shared {
                config,
                store,
                auth,
                registry,
                real_peer,
                counters: Arc::clone(&counters),
                started: Instant::now(),
                draining,
                srtla: shared_srtla,
                webhooks: None,
                stream_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
                api_runtime,
            }),
            workers,
            worker_threads,
            accept_threads,
            stop,
            ingest: Some(ingest),
            internal: internal.map(|(l, _)| l),
            egress: Some(egress),
            srtla: None,
            counters,
            webhooks: None,
            srtla_status,
        })
    }

    /// Apply a reloaded configuration to the parts that can change at runtime.
    ///
    /// Returns the fields that need a restart, so the caller can log them instead of
    /// pretending the change took effect. Listen addresses, latencies and worker
    /// counts were consumed while binding; changing them under live sockets would
    /// require a rebind.
    pub fn apply_reload(&self, next: &Config) -> Vec<&'static str> {
        let before = self.shared.config.clone();
        self.shared
            .api_runtime
            .store(Arc::new(crate::config::ApiRuntime::from_config(next)));
        // Documented as taking effect on the next transition, so apply them
        // instead of only logging that a restart is needed.
        self.shared.registry.set_timers(
            next.server.publisher_exit_delay,
            next.server.idle_streams_timeout,
        );
        self.shared.registry.set_privacy(next.privacy);

        let mut needs_restart = Vec::new();
        if next.ingest.listen != before.ingest.listen {
            needs_restart.push("ingest.listen");
        }
        if next.egress.listen != before.egress.listen {
            needs_restart.push("egress.listen");
        }
        if next.srtla.listen != before.srtla.listen
            || next.srtla.enabled != before.srtla.enabled
            || next.srtla.internal_port != before.srtla.internal_port
        {
            needs_restart.push("srtla");
        }
        if next.api.listen != before.api.listen {
            needs_restart.push("api.listen");
        }
        if next.api.max_body_bytes != before.api.max_body_bytes {
            needs_restart.push("api.max_body_bytes");
        }
        if next.api.max_connections != before.api.max_connections {
            needs_restart.push("api.max_connections");
        }
        if next.api.idle_timeout != before.api.idle_timeout
            || next.api.request_timeout != before.api.request_timeout
        {
            needs_restart.push("api timeouts");
        }
        if next.auth != before.auth {
            needs_restart.push("auth");
        }
        if next.ingest.latency_ms != before.ingest.latency_ms
            || next.ingest.max_latency_ms != before.ingest.max_latency_ms
            || next.ingest.peer_latency_ms != before.ingest.peer_latency_ms
            || next.egress.latency_ms != before.egress.latency_ms
            || next.egress.min_latency_ms != before.egress.min_latency_ms
            || next.egress.max_latency_ms != before.egress.max_latency_ms
            || next.ingest.passphrase != before.ingest.passphrase
        {
            needs_restart.push("latency or passphrase");
        }
        if next.ingest.loss_max_ttl != before.ingest.loss_max_ttl
            || next.ingest.loss_report_max_ms != before.ingest.loss_report_max_ms
        {
            needs_restart.push("ingest.loss_max_ttl or ingest.loss_report_max_ms");
        }
        if next.ingest.max_bitrate_kbps != before.ingest.max_bitrate_kbps
            || next.ingest.payload_size != before.ingest.payload_size
            || next.ingest.allow_unencrypted != before.ingest.allow_unencrypted
            || next.ingest.peer_idle_timeout_ms != before.ingest.peer_idle_timeout_ms
            || next.ingest.max_streams != before.ingest.max_streams
            || next.ingest.backlog != before.ingest.backlog
            || next.egress.backlog != before.egress.backlog
        {
            needs_restart.push("ingest listener options or backlog");
        }
        if next.egress.max_players_per_stream != before.egress.max_players_per_stream
            || next.egress.max_players_total != before.egress.max_players_total
            || next.egress.max_sessions_per_player_key != before.egress.max_sessions_per_player_key
            || next.egress.slow_player_drop_ratio != before.egress.slow_player_drop_ratio
            || next.egress.slow_player_window != before.egress.slow_player_window
        {
            needs_restart.push("egress limits");
        }
        if next.limits.max_bitrate_kbps != before.limits.max_bitrate_kbps
            || next.limits.bitrate_window != before.limits.bitrate_window
            || next.limits.bitrate_action != before.limits.bitrate_action
        {
            needs_restart.push("limits");
        }
        if next.server.worker_threads != before.server.worker_threads {
            needs_restart.push("server.worker_threads");
        }
        if next.compatibility.legacy_publisher_aliases
            != before.compatibility.legacy_publisher_aliases
        {
            needs_restart.push("compatibility.legacy_publisher_aliases");
        }
        if next.compatibility.legacy_stats_mode != before.compatibility.legacy_stats_mode {
            needs_restart.push("compatibility.legacy_stats_mode");
        }
        if next.server.control_threads != before.server.control_threads
            || next.server.shutdown_grace != before.server.shutdown_grace
            || next.server.webhook_queue != before.server.webhook_queue
        {
            needs_restart.push("server thread or shutdown settings");
        }
        let receiver_changed = next.srtla.receiver.max_links_per_group
            != before.srtla.receiver.max_links_per_group
            || next.srtla.receiver.max_groups != before.srtla.receiver.max_groups
            || next.srtla.receiver.max_groups_per_source
                != before.srtla.receiver.max_groups_per_source
            || next.srtla.receiver.link_timeout != before.srtla.receiver.link_timeout
            || next.srtla.receiver.group_timeout != before.srtla.receiver.group_timeout
            || next.srtla.receiver.reg_burst != before.srtla.receiver.reg_burst
            || next.srtla.receiver.reg_per_sec != before.srtla.receiver.reg_per_sec
            || next.srtla.receiver.max_rate_sources != before.srtla.receiver.max_rate_sources
            || next.srtla.receiver.ack_throttle != before.srtla.receiver.ack_throttle
            || next.srtla.receiver.nak_hold != before.srtla.receiver.nak_hold
            || next.srtla.log_links != before.srtla.log_links;
        if receiver_changed {
            needs_restart.push("srtla.receiver");
        }
        if next.database.path != before.database.path
            || next.database.create_if_missing != before.database.create_if_missing
            || next.database.import_sls != before.database.import_sls
            || next.database.backup_before_import != before.database.backup_before_import
            || next.database.access_log_retention_days != before.database.access_log_retention_days
            || next.database.admin_key_file != before.database.admin_key_file
        {
            needs_restart.push("database");
        }
        needs_restart
    }

    /// The SRTLA status object the internal gate writes.
    ///
    /// `main` passes this to the receiver thread so the group-to-stream binding and
    /// the link statistics land in the object the API reads.
    #[must_use]
    pub fn srtla_status(&self) -> Arc<crate::srtla_glue::SrtlaStatus> {
        Arc::clone(&self.srtla_status)
    }

    /// Address of the internal SRTLA listener, if one was bound.
    #[must_use]
    pub fn internal_addr(&self) -> Option<SocketAddr> {
        self.internal.as_ref().and_then(|l| l.local_addr().ok())
    }

    /// Bound addresses of the two SRT listeners.
    #[must_use]
    pub fn listen_addrs(&self) -> (Option<SocketAddr>, Option<SocketAddr>) {
        (
            self.ingest.as_ref().and_then(|i| i.local_addr().ok()),
            self.egress.as_ref().and_then(|e| e.local_addr().ok()),
        )
    }

    /// Attach a running SRTLA receiver.
    pub fn attach_srtla(&mut self, handle: crate::srtla_glue::SrtlaHandle) {
        self.srtla = Some(handle);
    }

    /// The shared state.
    #[must_use]
    pub fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Start the webhook delivery thread and publish it.
    ///
    /// Also installs the registry transition hook, so a state change caused by a
    /// handshake, a timeout or a kick is published the same way.
    ///
    /// Returns the shared state the HTTP layer should use. It is a new `Arc`
    /// because `Shared` is immutable to readers.
    #[must_use]
    pub fn start_webhooks(&mut self) -> Arc<Shared> {
        match crate::webhook_delivery::spawn(
            self.shared.config.server.webhook_queue,
            Arc::clone(&self.shared.store),
            std::time::Duration::from_secs(10),
        ) {
            Ok(handle) => {
                let handle = Arc::new(handle);
                self.webhooks = Some(Arc::clone(&handle));

                let store = Arc::clone(&self.shared.store);
                let publisher = Arc::clone(&handle);
                // Weak: the registry owns this hook.
                let hook_registry = Arc::downgrade(&self.shared.registry);
                self.shared.registry.set_transition_hook(Arc::new(
                    move |t: crate::registry::Transition| {
                        use crate::registry::TransitionKind;
                        let kind = match t.kind {
                            TransitionKind::StreamLive => crate::webhooks::EventKind::StreamLive,
                            TransitionKind::StreamOffline => {
                                crate::webhooks::EventKind::StreamOffline
                            }
                            TransitionKind::PublisherConnected => {
                                crate::webhooks::EventKind::PublisherConnected
                            }
                            TransitionKind::PublisherDisconnected => {
                                crate::webhooks::EventKind::PublisherDisconnected
                            }
                            TransitionKind::PlayerConnected => {
                                crate::webhooks::EventKind::PlayerConnected
                            }
                            TransitionKind::PlayerDisconnected => {
                                crate::webhooks::EventKind::PlayerDisconnected
                            }
                        };
                        let full_keys = hook_registry
                            .upgrade()
                            .is_some_and(|registry| registry.shows_full_keys());
                        publisher.publish(
                            &store,
                            crate::webhooks::Event::new(
                                kind,
                                Some(t.publisher_key),
                                Some(t.stream_id),
                                full_keys,
                            ),
                        );
                    },
                ));

                let store = Arc::clone(&self.shared.store);
                let publisher = Arc::clone(&handle);
                let registry = Arc::clone(&self.shared.registry);
                let publishers = Arc::clone(&self.shared.registry);
                let has_publisher = move |stream_id| {
                    publishers.get(stream_id).is_some_and(|entry| {
                        entry.publisher.read().as_ref().is_some_and(|p| p.via_srtla)
                    })
                };
                let draining = Arc::clone(&self.shared.draining);
                let report = move |change: crate::srtla_glue::LinkChange| {
                    // Shutdown closes the publishers first; that is no link event.
                    if draining.load(Ordering::Relaxed) {
                        return;
                    }
                    let kind = if change.up {
                        crate::webhooks::EventKind::SrtlaLinkUp
                    } else {
                        crate::webhooks::EventKind::SrtlaLinkDown
                    };
                    let stream = registry
                        .get(change.stream_id)
                        .map(|entry| entry.publisher_key.clone());
                    let mut event = crate::webhooks::Event::new(
                        kind,
                        stream,
                        Some(change.stream_id),
                        registry.shows_full_keys(),
                    );
                    event.detail = Some(crate::stats::link_id(change.link_id));
                    publisher.publish(&store, event);
                };
                self.srtla_status
                    .set_link_hook(crate::srtla_glue::LinkHook {
                        has_publisher: Box::new(has_publisher),
                        report: Box::new(report),
                    });

                let old = &self.shared;
                Arc::new(Shared {
                    config: old.config.clone(),
                    store: Arc::clone(&old.store),
                    auth: Arc::clone(&old.auth),
                    registry: Arc::clone(&old.registry),
                    real_peer: Arc::clone(&old.real_peer),
                    counters: Arc::clone(&old.counters),
                    started: old.started,
                    draining: Arc::clone(&old.draining),
                    // The runtime owns the status object from the start, so the API
                    // sees the same one the internal gate writes to.
                    srtla: old.srtla.clone(),
                    webhooks: Some(handle),
                    stream_lifecycle: Arc::clone(&old.stream_lifecycle),
                    api_runtime: Arc::clone(&old.api_runtime),
                })
            }
            Err(e) => {
                tracing::warn!(error = %e, "webhook delivery is disabled");
                self.shared()
            }
        }
    }

    /// Publish an event to every webhook that wants it.
    pub fn publish(
        &self,
        kind: crate::webhooks::EventKind,
        stream: Option<String>,
        stream_id: Option<i64>,
    ) {
        if let Some(handle) = &self.webhooks {
            handle.publish(
                &self.shared.store,
                crate::webhooks::Event::new(
                    kind,
                    stream,
                    stream_id,
                    self.shared.registry.shows_full_keys(),
                ),
            );
        }
    }

    /// Counters for one stream, created on first use.
    pub fn counters_for(&self, stream_id: i64) -> Arc<StreamCounters> {
        self.counters.get_or_create(stream_id)
    }

    /// Spawn the periodic control tick: registry state machine, log retention,
    /// brute-force pruning.
    pub fn spawn_maintenance(&self) -> std::thread::JoinHandle<()> {
        let registry = Arc::clone(&self.shared.registry);
        let auth = Arc::clone(&self.shared.auth);
        let store = Arc::clone(&self.shared.store);
        let stop = Arc::clone(&self.stop);
        let retention = self.shared.config.database.access_log_retention_days;
        std::thread::Builder::new()
            .name("control-tick".into())
            .spawn(move || {
                let mut last_prune = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(1));
                    registry.tick();
                    auth.prune(Instant::now());
                    sync_external_changes(&store, &auth);
                    if last_prune.elapsed() > Duration::from_secs(3600) {
                        last_prune = Instant::now();
                        if let Err(e) = store.prune_access_logs(retention) {
                            tracing::warn!(error = %e, "access log retention failed");
                        }
                    }
                }
            })
            .expect("spawn control tick")
    }

    /// Stop everything in the documented order.
    ///
    /// Idempotent. Returning means every worker thread has finished.
    ///
    /// Order matters: the accept loops must be joined *before* the listeners are
    /// dropped, otherwise `srt_accept` runs on a closed handle. libsrt answers that
    /// with a segmentation fault, not an error.
    pub fn shutdown(mut self) {
        self.shared.draining.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);

        // 1. Stop accepting. The loops poll every few milliseconds, so joining is
        // bounded by that interval, not by a handshake.
        for thread in self.accept_threads.drain(..) {
            let _ = thread.join();
        }

        // 2. Give clients the configured grace period before closing sockets.
        let grace = self.shared.config.server.shutdown_grace;
        tracing::info!(
            grace_ms = grace.as_millis() as u64,
            "draining publishers and players"
        );
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            std::thread::sleep(TICK.min(Duration::from_millis(100)));
        }

        // 3. Close every socket.
        for worker in &self.workers {
            worker.send(crate::worker::Command::Shutdown);
        }
        for thread in self.worker_threads.drain(..) {
            let _ = thread.join();
        }
        if let Some(handle) = self.srtla.take() {
            handle.shutdown();
        }
        // A `server.shutdown` webhook goes out before the queue is closed.
        self.publish(crate::webhooks::EventKind::ServerShutdown, None, None);
        if let Some(queue) = self.webhooks.take() {
            // The queue delivers what it holds, then the thread returns. The
            // handle is shared with the API and the registry's hook, so it is
            // shut down through this `Arc`, not unwrapped.
            queue.shutdown();
        }

        // 4. Only now may the listeners go: no thread can reach them any more.
        drop(self.ingest.take());
        drop(self.internal.take());
        drop(self.egress.take());

        // 5. Store the queued access log rows, then checkpoint the WAL so a restart does not have to recover it.
        if !self.shared.store.audit().flush() {
            tracing::error!("the last access log rows are not stored");
        }
        if let Err(e) = self.shared.store.checkpoint() {
            tracing::warn!(error = %e, "WAL checkpoint failed");
        }
        tracing::info!("shutdown complete");
    }

    /// Signal shutdown without consuming the server; used by the signal handler.
    pub fn request_stop(&self) {
        self.shared.draining.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn spawn_accept_ingest(
    ingest: Arc<Ingest>,
    workers: Vec<WorkerHandle>,
    registry: Arc<Registry>,
    counters: Arc<CounterMap>,
    stop: Arc<AtomicBool>,
    auth: Arc<Auth>,
) -> Result<std::thread::JoinHandle<()>, StartError> {
    std::thread::Builder::new()
        .name("srt-accept-ingest".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match ingest.accept() {
                    Ok((socket, accepted, _peer)) => {
                        let handshake = socket.as_raw();
                        let stream_counters = counters.get_or_create(accepted.stream.id);
                        ingest::hand_off(
                            &workers,
                            &accepted,
                            socket,
                            &registry,
                            stream_counters,
                            &auth,
                        );
                        // Registered now: the publisher holds the slot from here on.
                        ingest.gate().release_slot(handshake);
                    }
                    Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "ingest accept failed");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .map_err(|e| StartError::Io(e.to_string()))
}

fn spawn_accept_egress(
    egress: Arc<Egress>,
    workers: Vec<WorkerHandle>,
    registry: Arc<Registry>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>, StartError> {
    std::thread::Builder::new()
        .name("srt-accept-egress".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match egress.accept() {
                    Ok((socket, accepted, _peer)) => {
                        // The worker is the one that holds the publisher, so the
                        // player must join the same shard.
                        let worker =
                            crate::ingest::worker_of(&accepted.stream.publisher_key, workers.len());
                        match egress.gate().admit(&accepted, worker) {
                            Some(session) => {
                                egress::hand_off(&workers, accepted, session, socket, &registry);
                            }
                            None => {
                                let _ = socket.close();
                            }
                        }
                    }
                    Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "egress accept failed");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .map_err(|e| StartError::Io(e.to_string()))
}

/// Reload the auth snapshot when another connection wrote the database, or when
/// an earlier reload failed after a committed write.
///
/// `PRAGMA data_version` changes only for writes made by another connection (a
/// panel sharing the SQLite file), never for this process's own, so this cannot
/// reload in a loop. The media path only ever reads the swapped snapshot.
fn sync_external_changes(store: &Store, auth: &Auth) {
    match store.data_version() {
        Ok(version) => {
            if version != auth.snapshot().data_version
                || store.webhooks_stale()
                || store.auth_stale()
            {
                let reloaded = store.reload();
                // Also after an error: the keys may have been read.
                auth.reload(store.snapshot());
                match reloaded {
                    Ok(()) => {
                        tracing::info!(
                            "database changed or an earlier reload failed; auth reloaded"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot reload the auth snapshot; retrying");
                    }
                }
            }
        }
        Err(e) => tracing::debug!(error = %e, "cannot read the database data version"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_force() -> crate::auth::BruteForce {
        crate::auth::BruteForce::from_config(&crate::config::AuthConfig::default())
    }

    #[test]
    fn the_shared_srtla_status_matches_whether_srtla_is_enabled() {
        for enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.db");
            let (store, _) = Store::open(&path, true, false, false, None).unwrap();
            let auth = Arc::new(Auth::new(
                store.snapshot(),
                None,
                brute_force(),
                brute_force(),
                brute_force(),
            ));
            let mut config = Config::default();
            let free_port = || {
                std::net::UdpSocket::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port()
            };
            config.ingest.listen = format!("127.0.0.1:{}", free_port()).parse().unwrap();
            config.egress.listen = format!("127.0.0.1:{}", free_port()).parse().unwrap();
            config.srtla.enabled = enabled;
            config.srtla.listen = format!("127.0.0.1:{}", free_port()).parse().unwrap();
            config.server.worker_threads = 1;
            config.server.shutdown_grace = Duration::ZERO;
            config.validate().unwrap();
            let mut server =
                Server::start(config, store, auth, crate::srtla_glue::RealPeer::new()).unwrap();
            assert_eq!(server.shared().srtla.is_some(), enabled);
            let shared = server.start_webhooks();
            assert_eq!(
                shared.srtla.is_some(),
                enabled,
                "the API's shared state must match srtla.enabled"
            );
            let mut next = server.shared().config.clone();
            next.ingest.peer_latency_ms += 1;
            next.egress.min_latency_ms += 1;
            next.api.max_body_bytes += 1;
            next.auth.ban_after_wrong_keys += 1;
            next.limits.max_bitrate_kbps += 1;
            next.compatibility.legacy_publisher_aliases = true;
            next.compatibility.legacy_stats_mode = crate::config::LegacyStatsMode::LegacySls15;
            next.privacy.ip_addresses = crate::config::IpDisplay::HideLast;
            next.privacy.keys = crate::config::KeyDisplay::Full;
            let needs_restart = server.apply_reload(&next);
            assert_eq!(
                shared.registry.shown_ip("192.0.2.7".parse().unwrap()),
                "192.0.2.0".parse::<std::net::IpAddr>().unwrap(),
                "the privacy settings apply without a restart"
            );
            assert!(shared.registry.shows_full_keys());
            assert!(
                needs_restart.iter().any(|name| name.contains("latency")),
                "a latency change must be reported: {needs_restart:?}"
            );
            assert!(needs_restart.contains(&"auth"), "{needs_restart:?}");
            assert!(
                needs_restart.contains(&"api.max_body_bytes"),
                "a body limit change must be reported: {needs_restart:?}"
            );
            assert!(
                needs_restart.iter().any(|name| name.contains("limits")),
                "a limit change must be reported: {needs_restart:?}"
            );
            assert!(
                needs_restart.contains(&"compatibility.legacy_publisher_aliases"),
                "an alias compatibility change must be reported: {needs_restart:?}"
            );
            assert!(
                needs_restart.contains(&"compatibility.legacy_stats_mode"),
                "a legacy stats mode change must be reported: {needs_restart:?}"
            );
            server.shutdown();
        }
    }

    #[test]
    fn an_external_database_write_is_picked_up_by_the_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("external.db");
        let (store, _) = Store::open(&path, true, false, false, None).unwrap();
        let auth = Auth::new(
            store.snapshot(),
            None,
            brute_force(),
            brute_force(),
            brute_force(),
        );

        // A second connection on the same file, like a panel.
        let (panel, _) = Store::open(&path, false, false, false, None).unwrap();
        panel
            .create_stream("live_panel", None, None, None, 1, None, None)
            .unwrap();
        assert!(
            auth.snapshot().stream_by_publisher("live_panel").is_none(),
            "not visible before the sync"
        );

        sync_external_changes(&store, &auth);
        assert!(
            auth.snapshot().stream_by_publisher("live_panel").is_some(),
            "the external write must reach the media path's snapshot"
        );

        // No change: no new snapshot is built.
        let before = auth.snapshot();
        sync_external_changes(&store, &auth);
        assert!(Arc::ptr_eq(&before, &auth.snapshot()));
    }
}
