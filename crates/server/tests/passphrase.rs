// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! The publisher listener's SRT passphrase must actually be enforced.
//!
//! A configured passphrase that the server never applies is worse than none: the
//! operator believes the stream is protected. This drives real libsrt handshakes
//! against a real listener, so it covers the whole path from configuration to the
//! key exchange.
//!
//! The passphrase is a listener-wide secret, not a per-stream one, because libsrt
//! performs the key exchange on the listening socket. `passphrase_probe` in
//! `crates/srt/examples` records that behaviour.

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::Store;
use server::runtime::Server;
use srt::{AddrStorage, Socket};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Start a server whose publisher listener requires `passphrase`.
fn server_with_passphrase(passphrase: &str) -> (Server, SocketAddr) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pass.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    store
        .create_stream("live_pass_test", None, None, None, None, 1, None, None)
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.enabled = false;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(20);
    config.ingest.latency_ms = 200;
    config.ingest.peer_latency_ms = 200;
    config.ingest.passphrase = Some(passphrase.to_string());
    config.ingest.allow_unencrypted = false;
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let srv = Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    )
    .unwrap();
    let (ingest, _) = srv.listen_addrs();
    std::mem::forget(dir);
    (srv, ingest.unwrap())
}

fn connect(addr: SocketAddr, passphrase: Option<&str>) -> bool {
    let Ok(s) = Socket::new() else { return false };
    let setup = (|| -> Result<(), srt::SrtError> {
        s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)?;
        s.set_int(srt::ffi::SRTO_RCVLATENCY, 200)?;
        s.set_int(srt::ffi::SRTO_PEERLATENCY, 200)?;
        s.set_string(srt::ffi::SRTO_STREAMID, "live_pass_test")?;
        if let Some(p) = passphrase {
            s.set_string(srt::ffi::SRTO_PASSPHRASE, p)?;
            s.set_int(srt::ffi::SRTO_PBKEYLEN, 32)?;
        }
        s.set_bool(srt::ffi::SRTO_SNDSYN, false)?;
        s.set_bool(srt::ffi::SRTO_RCVSYN, false)?;
        Ok(())
    })();
    if setup.is_err() {
        return false;
    }
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    if rc != 0 {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match s.state() {
            srt::ffi::SRTS_CONNECTED => return true,
            srt::ffi::SRTS_BROKEN | srt::ffi::SRTS_CLOSED => return false,
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    false
}

#[test]
fn a_configured_passphrase_is_actually_enforced() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_passphrase("correct horse battery");
    // The matching passphrase connects; this is what proves the server applied it
    // rather than merely storing it.
    assert!(
        connect(addr, Some("correct horse battery")),
        "the correct passphrase must connect"
    );
    srv.shutdown();
}

#[test]
fn a_wrong_passphrase_is_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_passphrase("correct horse battery");
    assert!(
        !connect(addr, Some("wrong horse battery")),
        "a wrong passphrase must not connect"
    );
    srv.shutdown();
}

#[test]
fn a_caller_without_a_passphrase_is_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_passphrase("correct horse battery");
    assert!(
        !connect(addr, None),
        "an unencrypted caller must not reach a passphrase-protected listener"
    );
    srv.shutdown();
}

#[test]
fn a_listener_without_a_passphrase_accepts_an_unencrypted_caller() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("open.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    store
        .create_stream("live_pass_test", None, None, None, None, 1, None, None)
        .unwrap();
    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.enabled = false;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(20);
    config.ingest.latency_ms = 200;
    config.validate().unwrap();
    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let srv = Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    )
    .unwrap();
    let (ingest, _) = srv.listen_addrs();
    let addr = ingest.unwrap();
    std::mem::forget(dir);
    assert!(
        connect(addr, None),
        "without a configured passphrase an unencrypted caller must connect"
    );
    srv.shutdown();
}
