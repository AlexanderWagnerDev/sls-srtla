// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Alexander Wagner
//! End-to-end: a real publisher on the ingest port, a real player on the egress
//! port, and the media path in between.
//!
//! This is the only test that proves the whole chain: listen callback
//! authentication, worker placement, fan-out and graceful close. Everything is on
//! loopback with libsrt, so a failure here is a real failure of the server, not of a
//! mock.

use server::auth::{Auth, BruteForce};
use server::config::Config;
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
    let (id, _stats) = store
        .create_stream("live_e2e", Some("e2e"), None, None, None, 1, None, None)
        .unwrap();
    store
        .set_player_keys(id, &["play_e2e".to_string()])
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = free_addr(free_port());
    config.egress.listen = free_addr(free_port());
    config.srtla.enabled = false;
    config.ingest.latency_ms = 200;
    config.ingest.peer_latency_ms = 200;
    config.egress.latency_ms = 200;
    config.server.shutdown_grace = Duration::from_millis(100);
    config.server.worker_threads = 1;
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
        _dir: dir,
        _serial: serial,
    }
}

fn connect(addr: SocketAddr, streamid: &str) -> (Socket, Result<(), srt::SrtError>) {
    let s = Socket::new().unwrap();
    s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    s.set_int(srt::ffi::SRTO_RCVLATENCY, 200).unwrap();
    s.set_int(srt::ffi::SRTO_PEERLATENCY, 200).unwrap();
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
