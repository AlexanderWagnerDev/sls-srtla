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
    server_with_streams(passphrase, &["live_pass_test"])
}

/// Start a server whose publisher listener requires `passphrase`, with one
/// stream per publisher key.
fn server_with_streams(passphrase: &str, keys: &[&str]) -> (Server, SocketAddr) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pass.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    for key in keys {
        store
            .create_stream(key, None, None, None, None, 1, None, None)
            .unwrap();
    }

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
    connect_as(addr, "live_pass_test", passphrase).is_some()
}

/// Connect with `stream_id`; the socket is returned while it is connected.
fn connect_as(addr: SocketAddr, stream_id: &str, passphrase: Option<&str>) -> Option<Socket> {
    let s = Socket::new().ok()?;
    let setup = (|| -> Result<(), srt::SrtError> {
        s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)?;
        s.set_int(srt::ffi::SRTO_RCVLATENCY, 200)?;
        s.set_int(srt::ffi::SRTO_PEERLATENCY, 200)?;
        s.set_string(srt::ffi::SRTO_STREAMID, stream_id)?;
        if let Some(p) = passphrase {
            s.set_string(srt::ffi::SRTO_PASSPHRASE, p)?;
            s.set_int(srt::ffi::SRTO_PBKEYLEN, 32)?;
        }
        s.set_bool(srt::ffi::SRTO_SNDSYN, false)?;
        s.set_bool(srt::ffi::SRTO_RCVSYN, false)?;
        Ok(())
    })();
    if setup.is_err() {
        return None;
    }
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    if rc != 0 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match s.state() {
            srt::ffi::SRTS_CONNECTED => return Some(s),
            srt::ffi::SRTS_BROKEN | srt::ffi::SRTS_CLOSED => return None,
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    None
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

#[test]
fn a_handshake_refused_after_the_hook_does_not_lend_its_stream_to_the_next_publisher() {
    // The listen hook authenticates `live_pass_a`, then libsrt refuses the key
    // exchange because the passphrase is wrong: that handshake never reaches
    // `accept`. The next publisher, for `live_pass_b`, must still be published
    // as `live_pass_b`.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_streams("correct horse battery", &["live_pass_a", "live_pass_b"]);
    assert!(
        connect_as(addr, "live_pass_a", Some("wrong horse battery")).is_none(),
        "a wrong passphrase must not connect"
    );
    let _b = connect_as(addr, "live_pass_b", Some("correct horse battery"))
        .expect("the correct passphrase must connect");
    let registry = &srv.shared().registry;
    let deadline = Instant::now() + Duration::from_secs(5);
    while registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let live: Vec<String> = registry
        .all()
        .into_iter()
        .filter(|e| e.state() == server::registry::StreamState::Live)
        .map(|e| e.publisher_key.clone())
        .collect();
    assert_eq!(live, vec!["live_pass_b".to_string()]);
    srv.shutdown();
}
