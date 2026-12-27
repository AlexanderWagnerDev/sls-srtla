//! A publisher key is one opaque token, and the handshake must compare it exactly.
//!
//! Keys are generated as `live_…` (OpenRTMP, OpenIRL) and compared to one database
//! column. Nothing is parsed out of a key, no prefix authenticates, and the SRT
//! access-control wrapper must not change it. Tested through libsrt rather than the
//! API because the handshake is where a key could be mangled.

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

/// Start a server with one stream whose publisher key is `key`.
fn server_with(key: &str) -> (server::runtime::Server, SocketAddr) {
    server_with_alias(key, None, false)
}

fn server_with_alias(
    key: &str,
    alias: Option<&str>,
    compatibility_enabled: bool,
) -> (server::runtime::Server, SocketAddr) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keys.db");
    let (store, _) = server::db::Store::open_with_compatibility(
        &path,
        true,
        false,
        false,
        None,
        compatibility_enabled,
    )
    .unwrap();
    let (id, _) = store
        .create_stream(key, None, None, None, None, 1, None, None)
        .unwrap();
    if let Some(alias) = alias {
        store.create_publisher_alias(id, alias).unwrap();
    }

    let mut config = server::config::Config::default();
    config.compatibility.legacy_publisher_aliases = compatibility_enabled;
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.enabled = false;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(20);
    config.ingest.latency_ms = 200;
    config.validate().unwrap();

    let auth = Arc::new(server::auth::Auth::new(
        store.snapshot(),
        None,
        server::auth::BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        server::auth::BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        server::auth::BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let srv = server::runtime::Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    )
    .unwrap();
    let (ingest, _) = srv.listen_addrs();
    let addr = ingest.unwrap();
    // Keep the database alive for the server's lifetime.
    std::mem::forget(dir);
    (srv, addr)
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
fn a_generated_token_publishes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let key = server::secret::generate_stream_key(server::secret::StreamKeyKind::Publisher)
        .expect("a generated key");
    assert!(
        !key.contains('/'),
        "a generated key must be one token: {key}"
    );
    let (srv, addr) = server_with(&key);
    let publisher = connect(addr, &key).expect("a generated token must publish");
    // The registry knows it under exactly that key.
    let deadline = Instant::now() + Duration::from_secs(3);
    while srv.shared().registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let entry = srv.shared().registry.all().into_iter().next().unwrap();
    assert_eq!(entry.publisher_key, key);
    drop(publisher);
    srv.shutdown();
}

#[test]
fn a_key_is_matched_exactly_never_case_folded() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with("live_hsgif789");
    assert!(
        connect(addr, "LIVE_HSGIF789").is_err(),
        "case must not be folded: it would change the key"
    );
    assert!(
        connect(addr, "live_HSGIF789").is_err(),
        "the token part is case-sensitive"
    );
    srv.shutdown();
}

#[test]
fn a_shortened_key_is_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with("live_hsgif789");
    // A prefix or a longer lookalike must not authenticate; there is no pattern
    // matching, only equality against one stored string.
    assert!(
        connect(addr, "live_hsgif78").is_err(),
        "a prefix of a key must not publish"
    );
    assert!(
        connect(addr, "live_hsgif7890").is_err(),
        "a key must match exactly, not as a prefix"
    );
    srv.shutdown();
}

#[test]
fn a_token_survives_the_srt_access_control_prefix() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with("live_hsgif789");
    // SRT access control wraps the stream id as `#!::r=<id>,m=publish`. The token
    // has to survive that unwrapping unchanged.
    let publisher = connect(addr, "#!::r=live_hsgif789,m=publish")
        .expect("a token must survive the access-control prefix");
    let deadline = Instant::now() + Duration::from_secs(3);
    while srv.shared().registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let entry = srv.shared().registry.all().into_iter().next().unwrap();
    assert_eq!(entry.publisher_key, "live_hsgif789");
    drop(publisher);
    srv.shutdown();
}

#[test]
fn disabled_compatibility_does_not_accept_an_alias_but_keeps_the_regular_key() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_alias("live_regular", Some("srt-handy/live_123456"), false);
    assert!(connect(addr, "srt-handy/live_123456").is_err());
    let publisher = connect(addr, "live_regular").expect("the regular key still publishes");
    drop(publisher);
    srv.shutdown();
}

#[test]
fn an_enabled_alias_publishes_the_canonical_stream_exact_case_and_access_control() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_alias("live_canonical", Some("srt-handy/live_123456"), true);
    assert!(connect(addr, "SRT-HANDY/live_123456").is_err());
    assert!(connect(addr, "srt-handy//live_123456").is_err());
    assert!(connect(addr, "srt-handy/live_other").is_err());
    let publisher = connect(addr, "srt-handy/live_123456").expect("the alias must publish");
    let deadline = Instant::now() + Duration::from_secs(3);
    while srv.shared().registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let entries = srv.shared().registry.all();
    assert_eq!(
        entries.len(),
        1,
        "the alias must not create a parallel stream"
    );
    assert_eq!(entries[0].publisher_key, "live_canonical");
    drop(publisher);
    srv.shutdown();

    let (wrapped_srv, wrapped_addr) =
        server_with_alias("live_canonical", Some("srt-handy/live_123456"), true);
    let wrapped = connect(wrapped_addr, "#!::r=srt-handy/live_123456,m=publish")
        .expect("supported SRT access control must resolve the alias");
    drop(wrapped);
    wrapped_srv.shutdown();
}

#[test]
fn a_revoked_alias_stops_authenticating_while_the_canonical_key_remains() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (srv, addr) = server_with_alias("live_canonical", Some("group/stream1"), true);
    let id = srv.shared().store.snapshot().streams()[0].id;
    let alias = srv.shared().store.list_publisher_aliases(id).unwrap()[0].id;
    srv.shared()
        .store
        .delete_publisher_alias(id, alias)
        .unwrap();
    srv.shared().auth.reload(srv.shared().store.snapshot());
    assert!(connect(addr, "group/stream1").is_err());
    let publisher = connect(addr, "live_canonical").expect("regular key stays valid");
    drop(publisher);
    srv.shutdown();
}
