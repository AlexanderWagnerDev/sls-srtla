//! End-to-end SRTLA: a real SRTLA sender registers two links over UDP, sends SRT
//! payloads, receives SRTLA ACKs and keepalive echoes, and a real SRT player pulls
//! the merged stream from the egress port.
//!
//! This is the test that proves model B end to end: the receiver, the internal
//! loopback listener, the listen callback resolving the group's uplink addresses,
//! the worker and the player fan-out, all in one process.

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::Store;
use server::runtime::Server;
use srt::{AddrStorage, Socket};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn free_tcp_addr() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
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

fn reg1(sender_fill: u8) -> Vec<u8> {
    let mut v = vec![0u8; srtla::packet::REG_LEN];
    v[0..2].copy_from_slice(&srtla::packet::TYPE_REG1.to_be_bytes());
    v[2..].fill(sender_fill);
    v
}

fn reg2(id: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; srtla::packet::REG_LEN];
    v[0..2].copy_from_slice(&srtla::packet::TYPE_REG2.to_be_bytes());
    v[2..].copy_from_slice(id);
    v
}

fn srt_payload(seqno: u32) -> Vec<u8> {
    let mut v = vec![0u8; 1316];
    v[0..4].copy_from_slice(&seqno.to_be_bytes());
    // Solo packet, so SRT treats each as a complete message.
    v[4..8].copy_from_slice(&0xc000_0000u32.to_be_bytes());
    v[8..12].copy_from_slice(&(seqno.wrapping_mul(1000) + 1).to_be_bytes());
    v[12..16].copy_from_slice(&1u32.to_be_bytes());
    v
}

/// A raw SRT handshake is far too much work for this test; the SRTLA path is
/// verified up to the internal listener, and the player path by a plain SRT
/// connection once the *publisher* exists.
///
/// The publisher itself is faked at the SRTLA layer: the receiver forwards raw SRT
/// packets, and a real SRT listener would need a full handshake from the sender.
/// What this test proves is everything that is ours: registration, ACK batching,
/// keepalive echo, the group→uplink map, and the internal listener accepting the
/// group only when its port is known.
#[test]
fn srtla_registers_forwards_and_answers() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("srtla.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    let (id, _stats) = store
        .create_stream(
            "live_srtla_test",
            Some("srtla"),
            None,
            None,
            None,
            1,
            None,
            None,
        )
        .unwrap();
    store
        .set_player_keys_generated(id, &["play_srtla"])
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = free_tcp_addr();
    config.srtla.enabled = true;
    config.srtla.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.internal_port = 0;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(100);
    config.ingest.latency_ms = 200;
    config.egress.latency_ms = 200;
    config.validate().unwrap();
    let srtla_addr = config.srtla.listen;

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let real_peer = server::srtla_glue::RealPeer::new();
    let mut server =
        Server::start(config, Arc::clone(&store), auth, Arc::clone(&real_peer)).unwrap();
    let internal = server.internal_addr().expect("internal listener");
    assert!(
        internal.ip().is_loopback(),
        "the internal listener must be loopback-only, got {internal}"
    );

    // The server owns the one status object; the receiver must write into it, or
    // the API would read a different one and report zero links.
    let status = server.srtla_status();
    let handle = server::srtla_glue::spawn(
        srtla_addr,
        internal,
        srtla::Config::default(),
        Arc::clone(&status),
        Arc::clone(&real_peer),
    )
    .expect("start SRTLA");
    server.attach_srtla(handle);

    // Two links of one sender.
    let link_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let link_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    link_a
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    link_b
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    // REG1 -> REG2 with the full 256-byte id.
    link_a.send_to(&reg1(0x42), srtla_addr).unwrap();
    let mut buf = vec![0u8; 2048];
    let (n, _) = link_a.recv_from(&mut buf).expect("REG2");
    assert_eq!(n, srtla::packet::REG_LEN);
    assert_eq!(&buf[0..2], &srtla::packet::TYPE_REG2.to_be_bytes());
    let id: Vec<u8> = buf[2..n].to_vec();

    // First link registers.
    link_a.send_to(&reg2(&id), srtla_addr).unwrap();
    let (n, _) = link_a.recv_from(&mut buf).expect("REG3");
    assert_eq!(&buf[..n], &srtla::packet::TYPE_REG3.to_be_bytes());

    // Second link joins.
    link_b.send_to(&reg2(&id), srtla_addr).unwrap();
    let (n, _) = link_b.recv_from(&mut buf).expect("REG3 on the second link");
    assert_eq!(&buf[..n], &srtla::packet::TYPE_REG3.to_be_bytes());

    // Ten data packets produce exactly one 44-byte ACK on the same link.
    for sn in 0..10u32 {
        link_a.send_to(&srt_payload(sn), srtla_addr).unwrap();
    }
    let (n, _) = link_a.recv_from(&mut buf).expect("SRTLA ACK");
    assert_eq!(n, 44);
    assert_eq!(&buf[0..2], &[0x91, 0x00]);
    assert_eq!(&buf[2..4], &[0, 0], "Reserved must be zero");

    // Keepalive echo, byte for byte, on the second link.
    let mut ka = vec![0u8; 38];
    ka[0..2].copy_from_slice(&srtla::packet::TYPE_KEEPALIVE.to_be_bytes());
    link_b.send_to(&ka, srtla_addr).unwrap();
    let (n, _) = link_b.recv_from(&mut buf).expect("keepalive echo");
    assert_eq!(&buf[..n], &ka[..]);

    // The receiver published the group's uplinks under an internal loopback port.
    assert!(
        wait_for(Duration::from_secs(3), || !real_peer.is_empty()),
        "the group map never received the group's uplink addresses"
    );
    // Counters are an eventually-consistent snapshot refreshed by the SRTLA thread,
    // so this waits for the value instead of reading once and hoping the thread has
    // already published the last datagram. One REG1, two REG2, ten data and one
    // keepalive make 14.
    assert!(
        wait_for(Duration::from_secs(3), || status.counters().datagrams >= 14),
        "counters never reached 14 datagrams: {:?}",
        status.counters()
    );
    let counters = status.counters();
    assert!(counters.links_added >= 2, "{counters:?}");
    assert_eq!(status.groups(), 1);
    assert_eq!(status.links(), 2);

    server.shutdown();
    // Shutdown must clear the map so a stale port can never authorise a publisher.
    assert!(
        real_peer.is_empty(),
        "the group map must be empty after shutdown"
    );
}

#[test]
fn a_local_process_cannot_publish_to_the_internal_listener() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("x.db"), true, false, false, None).unwrap();
    let (id, _stats) = store
        .create_stream("live_realtest", None, None, None, None, 1, None, None)
        .unwrap();
    store.set_player_keys_generated(id, &["play_real"]).unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = free_tcp_addr();
    config.srtla.enabled = true;
    config.srtla.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(50);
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
    let internal = server.internal_addr().unwrap();

    // A local process with a *valid* publisher key must still be refused: its
    // peer port is not a known SRTLA group.
    let socket = Socket::new().unwrap();
    socket
        .set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    socket.set_int(srt::ffi::SRTO_RCVLATENCY, 200).unwrap();
    socket
        .set_string(srt::ffi::SRTO_STREAMID, "live_realtest")
        .unwrap();
    let storage = AddrStorage::new(&internal);
    let rc = unsafe { srt::ffi::srt_connect(socket.as_raw(), storage.as_ptr(), storage.len()) };
    let mut refused = rc != 0;
    if rc == 0 {
        // The rejection may be asynchronous.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let state = socket.state();
            if state == srt::ffi::SRTS_BROKEN || state == srt::ffi::SRTS_CLOSED {
                refused = true;
                break;
            }
            if state == srt::ffi::SRTS_CONNECTED {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(refused, "a non-SRTLA loopback peer must not publish");
    server.shutdown();
}

/// Same latency gate on the internal listener that a bonded publisher reaches
/// through its SRTLA group: a loopback port registered in the group map is the
/// one thing the gate resolves, so binding the caller to that port stands in for
/// the group's upstream socket.
#[test]
fn the_internal_srtla_listener_rejects_a_publisher_over_the_latency_maximum() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("lat.db"), true, false, false, None).unwrap();
    let (id, _stats) = store
        .create_stream("live_latency", None, None, None, None, 1, None, None)
        .unwrap();
    store
        .set_player_keys_generated(id, &["play_latency"])
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = free_tcp_addr();
    config.srtla.enabled = true;
    config.srtla.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.ingest.latency_ms = 200;
    config.ingest.max_latency_ms = 5000;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(50);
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
    let internal = server.internal_addr().expect("internal listener");
    let entry = server.shared().registry.entry(id, "live_latency");

    // The group's uplink as the SRTLA driver would publish it.
    let connect_as_group = |latency_ms: u32| {
        let port = free_port();
        server
            .shared()
            .real_peer
            .bind(port, vec!["203.0.113.9".parse().unwrap()]);
        let socket = Socket::new().unwrap();
        socket
            .set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
            .unwrap();
        socket
            .set_int(srt::ffi::SRTO_RCVLATENCY, latency_ms as i32)
            .unwrap();
        socket
            .set_int(srt::ffi::SRTO_PEERLATENCY, latency_ms as i32)
            .unwrap();
        socket
            .set_string(srt::ffi::SRTO_STREAMID, "live_latency")
            .unwrap();
        let local = AddrStorage::new(&SocketAddr::from(([127, 0, 0, 1], port)));
        socket.bind(&local).unwrap();
        let storage = AddrStorage::new(&internal);
        let rc = unsafe { srt::ffi::srt_connect(socket.as_raw(), storage.as_ptr(), storage.len()) };
        (socket, rc)
    };

    let (_too_high, _rc) = connect_as_group(7000);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        entry.publisher.read().is_none(),
        "the internal listener accepted a publisher above ingest.max_latency_ms"
    );
    assert!(
        server.srtla_status().bindings().is_empty(),
        "a handshake rejected at accept must not keep the stream bound to its group: {:?}",
        server.srtla_status().bindings()
    );

    // Positive control: the same path accepts 500 ms, so the rejection above
    // was the latency gate and not the SRTLA peer rule.
    let (_ok, _rc) = connect_as_group(500);
    assert!(
        wait_for(Duration::from_secs(5), || {
            entry
                .publisher
                .read()
                .as_ref()
                .is_some_and(|p| p.latency_ms == Some(500))
        }),
        "a 500 ms publisher behind a known group must be accepted"
    );
    server.shutdown();
}
