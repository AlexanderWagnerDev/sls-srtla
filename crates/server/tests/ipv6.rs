// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! IPv6 listeners (FR-11).
//!
//! `crates/srt` proves the address conversion and a v6 accept in isolation. The
//! server itself has never been started on `::1`, which is what FR-11 asks for. This
//! test does that: both listeners on IPv6 loopback, a publisher and a player over
//! `::1`, media through the path.
//!
//! When the environment has no IPv6 loopback the test skips: a missing kernel module
//! in CI is not a server defect, and a silent pass would be dishonest.

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::Store;
use server::runtime::Server;
use srt::{AddrStorage, Socket};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn v6_available() -> bool {
    std::net::UdpSocket::bind("[::1]:0").is_ok()
}

fn free_v6_port() -> u16 {
    std::net::UdpSocket::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn connect(addr: SocketAddr, streamid: &str) -> Result<Socket, srt::SrtError> {
    let s = Socket::new()?;
    s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)?;
    s.set_int(srt::ffi::SRTO_RCVLATENCY, 200)?;
    s.set_int(srt::ffi::SRTO_PEERLATENCY, 200)?;
    s.set_string(srt::ffi::SRTO_STREAMID, streamid)?;
    s.set_bool(srt::ffi::SRTO_SNDSYN, false)?;
    s.set_bool(srt::ffi::SRTO_RCVSYN, false)?;
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    let mut err = if rc == 0 {
        Ok(())
    } else {
        Err(srt::SrtError::last())
    };
    // A rejection is asynchronous in caller mode.
    if err.is_ok() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let state = s.state();
            if state == srt::ffi::SRTS_CONNECTED {
                break;
            }
            if state == srt::ffi::SRTS_BROKEN || state == srt::ffi::SRTS_CLOSED {
                err = Err(srt::SrtError::from_code(srt::ffi::SRT_ECONNREJ));
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if err.is_ok() && s.state() != srt::ffi::SRTS_CONNECTED {
            err = Err(srt::SrtError::from_code(srt::ffi::SRT_ETIMEOUT));
        }
    }
    err.map(|()| s)
}

#[test]
fn media_flows_over_ipv6_loopback() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !v6_available() {
        eprintln!("skip: no IPv6 loopback in this environment");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v6.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let (id, _) = store
        .create_stream("live_ipv6test", None, None, None, None, 1, None, None)
        .unwrap();
    store.set_player_keys_generated(id, &["play_v6"]).unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, free_v6_port()));
    config.egress.listen = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, free_v6_port()));
    config.srtla.enabled = true;
    config.srtla.listen = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, free_v6_port()));
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(50);
    config.ingest.latency_ms = 200;
    config.egress.latency_ms = 200;
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let server = match Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    ) {
        Ok(s) => s,
        Err(e) => panic!("the server must bind an IPv6 listener: {e}"),
    };
    let (ingest, egress) = server.listen_addrs();
    let (ingest, egress) = (ingest.unwrap(), egress.unwrap());
    assert!(ingest.is_ipv6(), "ingest listener is {ingest}");
    assert!(egress.is_ipv6(), "egress listener is {egress}");

    // The internal SRTLA listener follows the ingest family.
    let internal = server.internal_addr().expect("internal listener");
    assert!(internal.is_ipv6(), "internal listener is {internal}");

    let publisher = connect(ingest, "live_ipv6test").expect("publisher over IPv6");
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.shared().registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.shared().registry.live_count(), 1);

    let player = connect(egress, "play_v6").expect("player over IPv6");

    let payload = vec![0x47u8; 1316];
    let mut buf = vec![0u8; 2048];
    let mut received = 0;
    let mut sent = 0u32;
    let stop = Instant::now() + Duration::from_secs(10);
    while Instant::now() < stop && received < 10 {
        if sent < 100 && publisher.send(&payload).is_ok() {
            sent += 1;
        }
        if let Ok(n) = player.recv(&mut buf) {
            assert_eq!(buf[0], 0x47);
            assert!(n >= 1316);
            received += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        received >= 10,
        "only {received} packets arrived over IPv6 (sent {sent})"
    );

    server.shutdown();
}

#[test]
fn an_ipv6_stream_is_rejected_with_an_unknown_key() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !v6_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("v6b.db"), true, false, false, None).unwrap();
    store
        .create_stream("live_ipv6test", None, None, None, None, 1, None, None)
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, free_v6_port()));
    config.egress.listen = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, free_v6_port()));
    config.srtla.enabled = false;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(20);
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let server = Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    )
    .unwrap();
    let (ingest, _) = server.listen_addrs();
    assert!(
        connect(ingest.unwrap(), "live_wrongkey").is_err(),
        "an unknown key must be refused over IPv6 too"
    );
    server.shutdown();
}
