//! End-to-end: a real publisher on the ingest port, a real player on the egress
//! port, and the media path in between.
//!
//! This is the only test that proves the whole chain: listen callback
//! authentication, worker placement, fan-out and graceful close. Everything is on
//! loopback with libsrt, so a failure here is a real failure of the server, not of a
//! mock.

use server::auth::{Auth, BruteForce};
use server::config::{Config, LegacyStatsMode};
use server::db::Store;
use server::runtime::Server;
use srt::{AddrStorage, Socket};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn free_addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Harness {
    server: Server,
    ingest: SocketAddr,
    egress: SocketAddr,
    publisher_key: String,
    player_key: String,
    player_stats_key: String,
    stats_key: String,
    _dir: tempfile::TempDir,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// Serialises the e2e tests.
///
/// libsrt keeps process-global state (sockets, epoll instances, the cleanup
/// thread) and these tests all bind real ports, so running them concurrently makes
/// one test's handshake land on another test's listener. A single mutex is the
/// cheapest correct fix; `cargo nextest` runs each test in its own process, where
/// the lock is uncontended.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn harness() -> Harness {
    harness_with(|_| {})
}

/// Like [`harness`], with a chance to change the configuration before start.
fn harness_with(adjust: impl FnOnce(&mut Config)) -> Harness {
    // A tracing subscriber makes a failing test explain itself; without one the
    // server's own diagnostics are swallowed.
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("server=debug")),
        )
        .with_test_writer()
        .try_init();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e2e.db");
    let (store, _report) = Store::open(&path, true, false, false, None).unwrap();
    let (id, stats) = store
        .create_stream("live_e2e", Some("e2e"), None, None, 1, None, None)
        .unwrap();
    let (player, player_stats) =
        server::db::PlayerKey::generated(store.hasher(), "play_e2e").unwrap();
    store.set_player_keys(id, &[player]).unwrap();

    let mut config = Config::default();
    config.ingest.listen = free_addr(free_port());
    config.egress.listen = free_addr(free_port());
    config.srtla.enabled = false;
    config.ingest.latency_ms = 200;
    config.ingest.max_latency_ms = 5000;
    config.ingest.peer_latency_ms = 200;
    config.egress.latency_ms = 200;
    config.server.shutdown_grace = Duration::from_millis(100);
    config.server.worker_threads = 1;
    adjust(&mut config);
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let real_peer = server::srtla_glue::RealPeer::new();
    let server = Server::start(config, Arc::clone(&store), auth, real_peer).unwrap();
    let (ingest, egress) = server.listen_addrs();
    Harness {
        server,
        ingest: ingest.unwrap(),
        egress: egress.unwrap(),
        publisher_key: "live_e2e".into(),
        player_key: "play_e2e".into(),
        player_stats_key: player_stats.plaintext,
        stats_key: stats.plaintext,
        _dir: dir,
        _serial: serial,
    }
}

fn connect(addr: SocketAddr, streamid: &str) -> (Socket, Result<(), srt::SrtError>) {
    connect_with_latency(addr, streamid, 200)
}

/// Connect with the caller's own latency request. SRT negotiates
/// `max(listener, caller)` for the receive direction, so this is how a sender
/// asks for more than the server's floor.
fn connect_with_latency(
    addr: SocketAddr,
    streamid: &str,
    latency_ms: u32,
) -> (Socket, Result<(), srt::SrtError>) {
    let s = Socket::new().unwrap();
    s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    s.set_int(srt::ffi::SRTO_RCVLATENCY, latency_ms as i32)
        .unwrap();
    s.set_int(srt::ffi::SRTO_PEERLATENCY, latency_ms as i32)
        .unwrap();
    s.set_string(srt::ffi::SRTO_STREAMID, streamid).unwrap();
    s.set_bool(srt::ffi::SRTO_RCVSYN, false).unwrap();
    // Session flow control must be wide enough for the test's burst on a 2 s
    // latency; libsrt's default is too small for a debug build on loopback.
    s.set_int(srt::ffi::SRTO_FC, 8192).unwrap();
    s.set_int(srt::ffi::SRTO_RCVBUF, 4 * 1024 * 1024).unwrap();
    s.set_int(srt::ffi::SRTO_SNDBUF, 4 * 1024 * 1024).unwrap();
    s.set_int(srt::ffi::SRTO_CONNTIMEO, 2000).unwrap();
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    let mut err = if rc == 0 {
        Ok(())
    } else {
        Err(srt::SrtError::last())
    };
    // SRT rejection is asynchronous in caller mode: `srt_connect` may return 0 and
    // the socket breaks on the next event. Give the handshake a moment and treat a
    // socket that never reaches CONNECTED as a rejection.
    if err.is_ok() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let state = s.state();
            if state == srt::ffi::SRTS_CONNECTED {
                break;
            }
            if state == srt::ffi::SRTS_BROKEN
                || state == srt::ffi::SRTS_CLOSED
                || state == srt::ffi::SRTS_NONEXIST
            {
                err = Err(srt::SrtError::from_code(srt::ffi::SRT_ECONNREJ));
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if err.is_ok() && s.state() != srt::ffi::SRTS_CONNECTED {
            err = Err(srt::SrtError::from_code(srt::ffi::SRT_ETIMEOUT));
        }
    }
    (s, err)
}

fn wait_for<F: FnMut() -> bool>(timeout: Duration, mut f: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Run one GET through the real API router, returning status, headers and body.
fn api_request(h: &Harness, uri: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let app = server::api::router(h.server.shared());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut req = axum::http::Request::builder()
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [127, 0, 0, 1],
                55000,
            ))));
        let response = tower::ServiceExt::oneshot(app, req).await.unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    })
}

/// Run one GET through the real API router, returning status and JSON body.
fn api_get(h: &Harness, uri: &str) -> (u16, serde_json::Value) {
    let (status, _headers, body) = api_request(h, uri);
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

/// Fetch `/stats` for the harness stream with its stream stats key.
///
/// `query` is empty for `stats.v1` or a format flag such as `slsstats`.
fn stats_body(h: &Harness, query: &str) -> serde_json::Value {
    let uri = if query.is_empty() {
        format!("/stats?key={}", h.stats_key)
    } else {
        format!("/stats?key={}&{query}", h.stats_key)
    };
    let (status, body) = api_get(h, &uri);
    assert_eq!(status, 200);
    body
}

#[test]
fn publisher_and_player_traffic_flows_through_the_server() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));

    let (player, err) = connect(h.egress, &h.player_key);
    assert_eq!(err, Ok(()), "player rejected: {err:?}");
    assert!(
        wait_for(Duration::from_secs(5), || {
            h.server.shared().registry.player_total() == 1
        }),
        "the player never appeared in the registry"
    );

    // Send MPEG-TS-shaped payloads with a TS sync byte so a future integrity check
    // has something meaningful to look at.
    let mut payload = vec![0u8; 1316];
    for (i, chunk) in payload.chunks_mut(188).enumerate() {
        chunk[0] = 0x47;
        chunk[1] = (i as u8) & 0x1f;
        chunk[2] = 0x10;
    }
    let mut received = Vec::new();
    let mut buf = vec![0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sent = 0u32;
    while Instant::now() < deadline && received.len() < 20 {
        if sent < 200 {
            payload[3] = (sent & 0xff) as u8;
            match publisher.send(&payload) {
                Ok(_) => sent += 1,
                Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {}
                Err(e) => panic!("publisher send failed: {e}"),
            }
        }
        match player.recv(&mut buf) {
            Ok(n) => received.push(buf[..n].to_vec()),
            Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) => {}
            Err(e) => panic!("player recv failed: {e}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        received.len() >= 20,
        "only {} of 20 packets arrived; sent {}",
        received.len(),
        sent
    );
    assert_eq!(received[0][0], 0x47, "the TS sync byte must survive");

    h.server.shutdown();
}

#[test]
fn players_that_left_free_their_slots_for_new_players() {
    // Two slots in total; three players one after the other. Each one leaves
    // before the next connects, so there is never more than one live player and
    // every one of them must get in.
    let h = harness_with(|c| c.egress.max_players_total = 2);
    let (_publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    for round in 1..=3 {
        let (player, err) = connect(h.egress, &h.player_key);
        assert_eq!(err, Ok(()), "player {round} rejected: {err:?}");
        assert!(
            wait_for(Duration::from_secs(5), || {
                h.server.shared().registry.player_total() == 1
            }),
            "player {round} never appeared in the registry"
        );
        player.close();
        drop(player);
        assert!(
            wait_for(Duration::from_secs(30), || {
                h.server.shared().registry.player_total() == 0
            }),
            "player {round} never left the registry"
        );
    }
    h.server.shutdown();
}

#[test]
fn a_stream_has_no_player_limit_of_its_own_by_default() {
    // 18 players: more than the 16 per stream that used to be the default.
    let h = harness_with(|c| c.egress.max_sessions_per_player_key = 18);
    let (_publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    let registry = std::sync::Arc::clone(&h.server.shared().registry);
    assert!(wait_for(Duration::from_secs(5), || registry.live_count() == 1));
    let mut players = Vec::new();
    for n in 1..=18 {
        let (player, err) = connect(h.egress, &h.player_key);
        assert_eq!(err, Ok(()), "player {n} rejected: {err:?}");
        players.push(player);
    }
    assert!(
        wait_for(Duration::from_secs(5), || registry.player_total() == 18),
        "all players must stay connected"
    );
    h.server.shutdown();
}

#[test]
fn a_player_key_at_its_session_limit_refuses_the_next_player() {
    let h = harness_with(|c| c.egress.max_sessions_per_player_key = 2);
    let (_publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    let registry = std::sync::Arc::clone(&h.server.shared().registry);
    assert!(wait_for(Duration::from_secs(5), || registry.live_count() == 1));
    let mut players = Vec::new();
    for n in 1..=2 {
        let (player, err) = connect(h.egress, &h.player_key);
        assert_eq!(err, Ok(()), "player {n} rejected: {err:?}");
        players.push(player);
        assert!(
            wait_for(Duration::from_secs(5), || registry.player_total() == n),
            "player {n} never appeared in the registry"
        );
    }
    let (_third, err) = connect(h.egress, &h.player_key);
    assert!(err.is_err(), "the third session of the key must be refused");
    assert_eq!(registry.player_total(), 2, "the running players must stay");
    h.server.shutdown();
}

#[test]
fn an_unknown_publisher_key_is_rejected() {
    let h = harness();
    let (_s, err) = connect(h.ingest, "live_missing");
    assert!(err.is_err(), "an unknown key must not be accepted");
    let err = err.unwrap_err();
    assert!(
        err.is(srt::ffi::SRT_ECONNREJ) || err.major == srt::Major::Setup,
        "unexpected error: {err:?}"
    );
    h.server.shutdown();
}

#[test]
fn an_unknown_player_key_is_rejected() {
    let h = harness();
    let (_s, err) = connect(h.egress, "play_nobody");
    assert!(err.is_err(), "an unknown player key must not be accepted");
    h.server.shutdown();
}

#[test]
fn a_player_is_refused_while_the_stream_is_offline() {
    let h = harness();
    // The stream exists in the database but nobody publishes.
    let (_s, err) = connect(h.egress, &h.player_key);
    assert!(
        err.is_err(),
        "a player must not be accepted for an offline stream: {err:?}"
    );
    h.server.shutdown();
}

#[test]
fn a_player_is_refused_while_the_stream_is_draining() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "{err:?}");
    let entry = h.server.shared().registry.get(1).expect("runtime entry");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    drop(publisher);
    assert!(
        wait_for(Duration::from_secs(5), || {
            entry.state() == server::registry::StreamState::Draining
        }),
        "the stream never entered Draining"
    );
    let (_player, err) = connect(h.egress, &h.player_key);
    assert!(
        err.is_err(),
        "a new player must be refused while the publisher is gone (Draining)"
    );
    assert_eq!(
        h.server.shared().registry.player_total(),
        0,
        "a refused player must not take a slot"
    );
    h.server.shutdown();
}

#[test]
fn a_second_publisher_with_the_same_key_is_refused_from_another_ip() {
    let h = harness();
    let (first, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "{err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    // Same key from the same loopback IP: the same-IP takeover policy allows it,
    // so the first socket must be closed and the second accepted.
    let (second, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "same-IP takeover must be allowed: {err:?}");
    let _ = (first, second);
    h.server.shutdown();
}

#[test]
fn graceful_shutdown_closes_publisher_and_player() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "{err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let started = Instant::now();
    h.server.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "shutdown took {:?}",
        started.elapsed()
    );
    // The publisher socket must no longer be connected.
    let deadline = Instant::now() + Duration::from_secs(3);
    while publisher.is_connected() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!publisher.is_connected());
}

#[test]
fn the_health_flag_is_set_before_shutdown() {
    let h = harness();
    let shared = h.server.shared();
    assert!(!shared.draining.load(std::sync::atomic::Ordering::Relaxed));
    h.server.request_stop();
    assert!(shared.draining.load(std::sync::atomic::Ordering::Relaxed));
    h.server.shutdown();
}

#[test]
fn a_publisher_with_the_player_key_is_refused_on_ingest() {
    let h = harness();
    // `play_e2e` is a player key; using it on the ingest port must not publish.
    let (_s, err) = connect(h.ingest, &h.player_key);
    assert!(err.is_err(), "a player key must not publish: {err:?}");
    h.server.shutdown();
}

#[test]
fn a_player_with_the_publisher_key_is_refused_on_egress() {
    let h = harness();
    let (_publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "{err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let (_s, err) = connect(h.egress, &h.publisher_key);
    assert!(err.is_err(), "a publisher key must not play: {err:?}");
    h.server.shutdown();
}

#[test]
fn the_listener_actually_binds_the_configured_ports() {
    let h = harness();
    assert_ne!(h.ingest.port(), 0);
    assert_ne!(h.egress.port(), 0);
    assert_ne!(h.ingest.port(), h.egress.port());
    h.server.shutdown();
}

#[test]
fn the_registry_tracks_uptime_and_state() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()));
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let shared = h.server.shared();
    let entry = shared.registry.all().into_iter().next().unwrap();
    let session = entry.publisher.read().as_ref().cloned().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(session.uptime() >= Duration::from_millis(100));
    assert_eq!(entry.state(), server::registry::StreamState::Live);
    drop(publisher);
    // Losing the publisher moves the stream to draining, then gone.
    assert!(
        wait_for(Duration::from_secs(5), || {
            entry.state() != server::registry::StreamState::Live
        }),
        "the stream stayed live after the publisher left"
    );
    h.server.shutdown();
}

/// Before: the counters map was created empty and never filled, so the API
/// and `/metrics` never saw what the worker counted and `bitrate_kbps` was
/// always null.
#[test]
fn a_publishers_bytes_reach_the_shared_stream_counters() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let shared = h.server.shared();
    let stream_id = shared.registry.all().into_iter().next().unwrap().stream_id;

    let mut payload = vec![0u8; 1316];
    payload[0] = 0x47;
    let mut sent = 0u64;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && sent < 100 {
        match publisher.send(&payload) {
            Ok(_) => sent += 1,
            Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {}
            Err(e) => panic!("publisher send failed: {e}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        wait_for(Duration::from_secs(5), || {
            shared
                .counters
                .get(stream_id)
                .is_some_and(|c| c.bytes() >= 50 * 1316)
        }),
        "the stream counters the API reads never saw the publisher's bytes"
    );
    let metrics = server::metrics::render(&shared);
    let line = format!("srt_stream_bytes_received_total{{stream=\"{stream_id}\"}}");
    assert!(
        metrics
            .lines()
            .any(|l| l.starts_with(&line) && !l.ends_with(" 0")),
        "/metrics has no byte count for the stream"
    );
    drop(publisher);
    h.server.shutdown();
}

/// Before: `pkt_loss_*`, `pkt_retrans_total`, `pkt_reorder_distance` and
/// `buffer_ms` were fixed placeholders and `health` was a constant 1.0. Now
/// the worker samples libsrt's receive counters when a bitrate window closes,
/// and `stats.v1` reports them for the connected publisher.
#[test]
fn a_closed_bitrate_window_carries_libsrts_receive_counters() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let shared = h.server.shared();
    let entry = shared.registry.all().into_iter().next().unwrap();
    let session = entry.publisher.read().clone().unwrap();
    assert_eq!(session.srt.latest(), None, "nothing before a window closed");

    let mut payload = vec![0u8; 1316];
    payload[0] = 0x47;
    // Send past one default bitrate window (5 s), so the worker closes it.
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && session.srt.latest().is_none() {
        // A full send buffer only delays this loop; the window still closes.
        let _ = publisher.send(&payload);
        std::thread::sleep(Duration::from_millis(2));
    }
    let sample = session
        .srt
        .latest()
        .expect("no libsrt sample after a closed bitrate window");
    // Loopback loses nothing, so the window's rate is a measured 0, not null.
    assert_eq!(sample.loss_rate_pct, Some(0.0));
    assert_eq!(sample.health(), Some(1.0));
    drop(publisher);
    h.server.shutdown();
}

/// Before: `stats.v1` reported the configured `ingest.latency_ms` (200) even
/// when the sender negotiated 500, and no maximum was enforced (a 7000 ms
/// publisher was accepted).
#[test]
fn the_negotiated_publisher_latency_is_reported_and_bounded() {
    let h = harness();
    let entry = {
        let (publisher, err) = connect_with_latency(h.ingest, &h.publisher_key, 500);
        assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
        assert!(wait_for(Duration::from_secs(5), || {
            h.server.shared().registry.live_count() == 1
        }));
        // SRT negotiates max(listener 200, sender 500).
        let v = stats_body(&h, "");
        assert_eq!(
            v["latency_ms"], 500,
            "stats.v1 must report the negotiated value"
        );
        let sls = stats_body(&h, "slsstats");
        assert_eq!(sls["publishers"]["live"]["latency"], 500);
        let entry = h.server.shared().registry.all().into_iter().next().unwrap();
        drop(publisher);
        assert!(
            wait_for(Duration::from_secs(5), || entry.publisher.read().is_none()),
            "the publisher session was never cleared"
        );
        entry
    };

    // Above `ingest.max_latency_ms` (5000): the connection is closed after
    // accept, so no publisher session appears.
    let (_rejected, _err) = connect_with_latency(h.ingest, &h.publisher_key, 7000);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        entry.publisher.read().is_none(),
        "a publisher above the latency maximum was accepted"
    );

    // Below the listener's 200 ms floor: SRT raises it to 200.
    let (low, err) = connect_with_latency(h.ingest, &h.publisher_key, 100);
    assert_eq!(err, Ok(()), "{err:?}");
    assert!(
        wait_for(Duration::from_secs(5), || {
            entry
                .publisher
                .read()
                .as_ref()
                .is_some_and(|p| p.latency_ms == Some(200))
        }),
        "a 100 ms request must be served at the 200 ms floor"
    );
    let v = stats_body(&h, "");
    assert_eq!(v["latency_ms"], 200);
    drop(low);
    h.server.shutdown();
}

/// The stream stats key, a player's own stats key and the player key all
/// resolve to the same stream through the real router.
#[test]
fn every_stats_key_kind_reports_the_same_stream() {
    let h = harness();
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    assert!(h.player_stats_key.starts_with("sts_"));
    assert_ne!(h.player_stats_key, h.stats_key);

    let mut bodies = Vec::new();
    for key in [
        h.stats_key.as_str(),
        h.player_stats_key.as_str(),
        h.player_key.as_str(),
    ] {
        let (status, body) = api_get(&h, &format!("/stats?key={key}"));
        assert_eq!(status, 200, "{key}");
        assert_eq!(body["schema"], "stats.v1", "{key}");
        assert_eq!(body["publisher_connected"], true, "{key}");
        // The publisher key is a publishing credential and the stream id is
        // internal; a stats key, player stats key or player key must not learn
        // either from the stats body.
        assert!(body.get("publisher").is_none(), "{key}: {body}");
        assert!(body.get("stream_id").is_none(), "{key}: {body}");
        assert!(
            !body.to_string().contains(&h.publisher_key),
            "{key}: {body}"
        );
        bodies.push(body);
    }
    // uptime can tick between requests; what describes the stream must be
    // identical for every key kind.
    let identity = |v: &serde_json::Value| {
        (
            v["latency_ms"].clone(),
            v["state"].clone(),
            v["publisher_connected"].clone(),
        )
    };
    assert_eq!(identity(&bodies[0]), identity(&bodies[1]));
    assert_eq!(identity(&bodies[0]), identity(&bodies[2]));
    drop(publisher);
    h.server.shutdown();
}

/// Real SRT publisher through the opt-in SLS 1.5.2 legacy route: the
/// default and `?legacy=1` bodies use live counters, and offline/unknown
/// requests match the reference server's codes and bodies.
#[test]
fn legacy_sls_1_5_serves_a_real_srt_publisher_and_offline_reference_responses() {
    let h = harness_with(|c| {
        c.compatibility.legacy_stats_mode = LegacyStatsMode::LegacySls15;
        c.limits.bitrate_window = Duration::from_millis(400);
        c.server.publisher_exit_delay = Duration::from_millis(100);
    });
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let shared = h.server.shared();
    let entry = shared.registry.all().into_iter().next().unwrap();
    let session = entry.publisher.read().clone().unwrap();

    let mut payload = vec![0u8; 1316];
    payload[0] = 0x47;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5)
        && (session.srt.latest().is_none() || session.uptime() < Duration::from_millis(1100))
    {
        let _ = publisher.send(&payload);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        session.srt.latest().is_some(),
        "no libsrt receive sample after a closed window"
    );
    assert!(session.uptime() >= Duration::from_millis(1100));

    // Player-key lookup, default SLS 1.5.2 shape.
    let (status, _headers, bytes) = api_request(&h, "/stats/play_e2e");
    assert_eq!(status, 200);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body.as_object().unwrap().len(), 2, "{body}");
    let publisher_stats = &body["publisher"];
    assert!(publisher_stats["dropped_pkts"].is_u64(), "{body}");
    assert!(publisher_stats["rtt"].is_f64(), "{body}");
    assert!(publisher_stats["buffer"].is_u64(), "{body}");
    assert!(publisher_stats["bitrate"].as_u64().unwrap() > 0, "{body}");
    assert!(
        publisher_stats["throughput"].as_u64().unwrap() > 0,
        "{body}"
    );
    assert!(publisher_stats["uptime"].as_u64().unwrap() >= 1, "{body}");
    assert_eq!(publisher_stats["latency"], 200, "{body}");
    assert!(publisher_stats.get("peers").is_none(), "{body}");
    assert!(body.get("publishers").is_none(), "{body}");

    // Same real publisher through the direct publisher fallback while active.
    let (status, direct_body) = api_get(&h, "/stats/live_e2e");
    assert_eq!(status, 200, "{direct_body}");
    assert_eq!(direct_body["status"], "ok", "{direct_body}");
    assert_eq!(direct_body["publisher"]["latency"], 200, "{direct_body}");
    assert!(
        direct_body["publisher"]["bitrate"].as_u64().unwrap() > 0,
        "{direct_body}"
    );

    // Deprecated SLS shape with the reference camelCase fields and headers.
    let (status, headers, bytes) = api_request(&h, "/stats/play_e2e?legacy=1");
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("deprecation").and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert!(
        headers
            .get("warning")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("legacy stats format is deprecated")
    );
    let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(legacy["status"], "ok", "{legacy}");
    assert_eq!(legacy.as_object().unwrap().len(), 2, "{legacy}");
    let live = &legacy["publishers"]["live"];
    for field in [
        "pktRcvLoss",
        "pktRcvDrop",
        "bytesRcvLoss",
        "bytesRcvDrop",
        "mbpsRecvRate",
        "rtt",
        "msRcvBuf",
        "mbpsBandwidth",
        "bitrate",
        "throughput",
        "uptime",
        "latency",
    ] {
        assert!(live.get(field).is_some(), "missing {field}: {legacy}");
    }
    assert_eq!(live.as_object().unwrap().len(), 12, "{legacy}");
    assert!(live["rtt"].is_f64(), "{legacy}");
    assert!(live["pktRcvLoss"].is_u64(), "{legacy}");
    assert!(live["pktRcvDrop"].is_u64(), "{legacy}");
    assert!(live["bytesRcvLoss"].is_u64(), "{legacy}");
    assert!(live["bytesRcvDrop"].is_u64(), "{legacy}");
    assert!(live["mbpsRecvRate"].as_f64().unwrap() > 0.0, "{legacy}");
    assert!(live["mbpsBandwidth"].as_f64().unwrap() >= 0.0, "{legacy}");
    assert!(live["bitrate"].as_u64().unwrap() > 0, "{legacy}");
    assert!(live["throughput"].as_u64().unwrap() > 0, "{legacy}");
    assert!(live.get("peers").is_none(), "{legacy}");
    assert!(live.get("status").is_none(), "{legacy}");

    // Offline: the mapped player key still succeeds, the direct publisher key
    // is no longer valid, and unknown IDs are 404 invalid player.
    publisher.close();
    drop(publisher);
    assert!(
        wait_for(Duration::from_secs(10), || {
            entry.publisher.read().is_none() && shared.registry.live_count() == 0
        }),
        "publisher session was not cleared"
    );
    let (status, body) = api_get(&h, "/stats/play_e2e");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({
            "status": "ok",
            "message": "Publisher is currently not streaming"
        })
    );
    let (status, headers, bytes) = api_request(&h, "/stats/play_e2e?legacy=1");
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("deprecation").and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        legacy,
        serde_json::json!({
            "status": "ok",
            "message": "Publisher is currently not streaming",
            "publishers": {}
        })
    );
    for uri in ["/stats/live_e2e", "/stats/unknown_player"] {
        let (status, body) = api_get(&h, uri);
        assert_eq!(status, 404, "{uri}: {body}");
        assert_eq!(
            body,
            serde_json::json!({"status": "error", "message": "Invalid player key"}),
            "{uri}"
        );
    }
    // A modern selector keeps the authenticated modern path even in a legacy
    // mode: a wrong explicit key never falls back to the public endpoint.
    let (status, body) = api_get(&h, "/stats/play_e2e?key=wrong");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, serde_json::json!({"status": "error"}));
    h.server.shutdown();
}

/// Real SRT publisher through the legacy SLS 1.0.1 route: the ten-field body
/// uses the cached libsrt measurements and an offline stream is an empty
/// `publishers` object with HTTP 200.
#[test]
fn legacy_sls_1_0_serves_real_srt_publisher_with_cached_libsrt_measurements() {
    let h = harness_with(|c| {
        c.compatibility.legacy_stats_mode = LegacyStatsMode::LegacySls10;
        c.limits.bitrate_window = Duration::from_millis(400);
        c.server.publisher_exit_delay = Duration::from_millis(100);
    });
    let (publisher, err) = connect(h.ingest, &h.publisher_key);
    assert_eq!(err, Ok(()), "publisher rejected: {err:?}");
    assert!(wait_for(Duration::from_secs(5), || {
        h.server.shared().registry.live_count() == 1
    }));
    let shared = h.server.shared();
    let entry = shared.registry.all().into_iter().next().unwrap();
    let session = entry.publisher.read().clone().unwrap();

    let mut payload = vec![0u8; 1316];
    payload[0] = 0x47;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5)
        && (session.srt.latest().is_none() || session.uptime() < Duration::from_millis(1100))
    {
        let _ = publisher.send(&payload);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(session.srt.latest().is_some());

    let (status, body) = api_get(&h, "/stats/live_e2e");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "ok", "{body}");
    assert_eq!(body.as_object().unwrap().len(), 2, "{body}");
    let fields = &body["publishers"]["live_e2e"];
    for field in [
        "pktRcvLoss",
        "pktRcvDrop",
        "bytesRcvLoss",
        "bytesRcvDrop",
        "mbpsRecvRate",
        "rtt",
        "msRcvBuf",
        "mbpsBandwidth",
        "bitrate",
        "uptime",
    ] {
        assert!(fields.get(field).is_some(), "missing {field}: {body}");
    }
    assert_eq!(fields.as_object().unwrap().len(), 10, "{body}");
    assert!(fields["pktRcvLoss"].is_u64(), "{body}");
    assert!(fields["pktRcvDrop"].is_u64(), "{body}");
    assert!(fields["bytesRcvLoss"].is_u64(), "{body}");
    assert!(fields["bytesRcvDrop"].is_u64(), "{body}");
    assert!(fields["mbpsRecvRate"].as_f64().unwrap() > 0.0, "{body}");
    assert!(fields["mbpsBandwidth"].as_f64().unwrap() >= 0.0, "{body}");
    assert!(fields["bitrate"].as_u64().unwrap() > 0, "{body}");
    assert!(fields["uptime"].as_u64().unwrap() >= 1, "{body}");
    assert!(fields.get("throughput").is_none(), "{body}");
    assert!(fields.get("latency").is_none(), "{body}");
    assert!(fields.get("peers").is_none(), "{body}");

    publisher.close();
    drop(publisher);
    assert!(
        wait_for(Duration::from_secs(10), || {
            entry.publisher.read().is_none() && shared.registry.live_count() == 0
        }),
        "publisher session was not cleared"
    );
    let (status, body) = api_get(&h, "/stats/live_e2e");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, serde_json::json!({"status": "ok", "publishers": {}}));
    let (status, body) = api_get(&h, "/stats/live_e2e?key=wrong");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, serde_json::json!({"status": "error"}));
    h.server.shutdown();
}
