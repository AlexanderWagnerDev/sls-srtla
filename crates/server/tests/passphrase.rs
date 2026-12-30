//! The publisher listener's SRT passphrase must actually be enforced.
//!
//! A configured passphrase that the server never applies is worse than none: the
//! operator believes the stream is protected. This drives real libsrt handshakes
//! against a real listener, so it covers the whole path from configuration to the
//! key exchange.
//!
//! `ingest.passphrase` is the listener's secret. A stream with a passphrase of its
//! own uses that one instead: the listen hook sets it on the new connection,
//! before libsrt's key exchange.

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
    let streams: Vec<(&str, Option<&str>)> = keys.iter().map(|k| (*k, None)).collect();
    start(Some(passphrase), false, &streams)
}

/// Start a server with `listener` as `ingest.passphrase` and one stream per
/// publisher key, each with its own passphrase or none.
fn start(
    listener: Option<&str>,
    allow_unencrypted: bool,
    streams: &[(&str, Option<&str>)],
) -> (Server, SocketAddr) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pass.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let secrets = server::secret::SecretBox::from_bytes(&[7u8; 32]);
    for (key, passphrase) in streams {
        store
            .create_stream(key, None, None, None, 1, *passphrase, Some(&secrets))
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
    config.ingest.passphrase = listener.map(str::to_string);
    config.ingest.allow_unencrypted = allow_unencrypted;
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        Some(secrets),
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
fn a_legacy_alias_obeys_the_streams_passphrase_checks() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = start(
        None,
        false,
        &[("live_pass_alias", Some("correct horse battery"))],
    );
    let shared = srv.shared();
    let id = shared.store.snapshot().streams()[0].id;
    shared
        .store
        .set_legacy_publisher_aliases_enabled(true)
        .unwrap();
    shared
        .store
        .create_publisher_alias(id, "group/secure")
        .unwrap();
    shared.auth.reload(shared.store.snapshot());
    assert!(connect_as(addr, "group/secure", Some("correct horse battery")).is_some());
    assert!(connect_as(addr, "group/secure", Some("wrong horse battery")).is_none());
    assert!(connect_as(addr, "group/secure", None).is_none());
    srv.shutdown();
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
    let (srv, addr) = start(None, true, &[("live_pass_test", None)]);
    assert!(
        connect(addr, None),
        "without a configured passphrase an unencrypted caller must connect"
    );
    srv.shutdown();
}

#[test]
fn without_any_passphrase_allow_unencrypted_false_refuses_the_publisher() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = start(
        None,
        false,
        &[
            ("live_pass_test", None),
            ("live_pass_own", Some("correct horse battery")),
        ],
    );
    assert!(!connect(addr, None));
    assert!(!connect(addr, Some("correct horse battery")));
    assert!(
        connect_as(addr, "live_pass_own", Some("correct horse battery")).is_some(),
        "a stream with its own passphrase still publishes"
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

#[test]
fn a_streams_own_passphrase_replaces_the_listeners_for_that_stream() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = start(
        Some("listener secret pass"),
        false,
        &[
            ("live_pass_own", Some("stream secret pass")),
            ("live_pass_shared", None),
        ],
    );
    assert!(
        connect_as(addr, "live_pass_own", Some("stream secret pass")).is_some(),
        "the stream's passphrase must connect to that stream"
    );
    assert!(
        connect_as(addr, "live_pass_own", Some("listener secret pass")).is_none(),
        "the listener's passphrase must not open a stream that has its own"
    );
    assert!(
        connect_as(addr, "live_pass_shared", Some("stream secret pass")).is_none(),
        "one stream's passphrase must not open another stream"
    );
    assert!(
        connect_as(addr, "live_pass_shared", Some("listener secret pass")).is_some(),
        "a stream without its own passphrase keeps the listener's"
    );
    srv.shutdown();
}

#[test]
fn a_streams_passphrase_is_required_even_where_unencrypted_publishers_are_allowed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = start(
        None,
        true,
        &[
            ("live_pass_own", Some("stream secret pass")),
            ("live_pass_open", None),
        ],
    );
    assert!(
        connect_as(addr, "live_pass_own", None).is_none(),
        "an unencrypted caller must not reach a stream with a passphrase"
    );
    assert!(
        connect_as(addr, "live_pass_own", Some("stream secret pass")).is_some(),
        "the stream's passphrase must connect"
    );
    assert!(
        connect_as(addr, "live_pass_open", None).is_some(),
        "a stream without a passphrase stays open on an open listener"
    );
    srv.shutdown();
}
