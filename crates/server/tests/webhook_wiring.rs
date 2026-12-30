//! Webhook events actually leave the process.
//!
//! The unit tests prove the signing and the queue. This test proves the wiring: a
//! registry transition installed by the server must reach a real HTTP endpoint. A
//! missing hook would leave every webhook silently dead, which no unit test catches.

#[allow(dead_code)] // Shared helper: this test uses only part of it.
mod relay;

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::Store;
use server::registry::{Registry, TransitionKind};
use server::webhooks::EventKind;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::{Duration, Instant};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

struct Received {
    request: String,
}

/// Accept one HTTP request, answer 200, return the raw request text.
fn one_shot_server(listener: TcpListener) -> std::thread::JoinHandle<Received> {
    slow_one_shot_server(listener, Duration::ZERO)
}

/// Like [`one_shot_server`], but answer only after `delay`.
fn slow_one_shot_server(
    listener: TcpListener,
    delay: Duration,
) -> std::thread::JoinHandle<Received> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap();
        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
        std::thread::sleep(delay);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .unwrap();
        Received { request }
    })
}

/// Start a server on free loopback ports over `store`.
fn start_server(store: &Arc<Store>) -> server::runtime::Server {
    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.enabled = false;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(50);
    start_with(config, store)
}

fn start_with(config: Config, store: &Arc<Store>) -> server::runtime::Server {
    config.validate().unwrap();
    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    server::runtime::Server::start(
        config,
        Arc::clone(store),
        auth,
        server::srtla_glue::RealPeer::new(),
    )
    .unwrap()
}

#[test]
fn a_publisher_transition_reaches_a_real_endpoint() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
    let received = one_shot_server(listener);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wh.db");
    let (store, _) = Store::open(&path, true, false, false, None).unwrap();
    store
        .create_webhook(
            &hook_url,
            &["publisher.connected".to_string()],
            Some("s3cret"),
        )
        .unwrap();

    let mut server = start_server(&store);
    // This installs the registry transition hook.
    let _shared = server.start_webhooks();

    // A real registry transition, exactly as a handshake would produce.
    let registry: Arc<Registry> = Arc::clone(&_shared.registry);
    let entry = registry.entry(1, "live_hooked");
    let session = Arc::new(server::registry::PublisherSession {
        stream_id: 1,
        publisher_key: "live_hooked".into(),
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
        bitrate: server::stats::BitrateWindow::default(),
        srt: server::stats::SrtReceive::default(),
    });
    registry.set_publisher(&entry, session);

    let delivered = received.join().unwrap();
    let lower = delivered.request.to_ascii_lowercase();
    assert!(
        lower.starts_with("post /hook http/1.1"),
        "{}",
        delivered.request
    );
    assert!(
        lower.contains("x-signature: sha256="),
        "{}",
        delivered.request
    );
    let body_start = delivered.request.find("\r\n\r\n").expect("headers end");
    let body = &delivered.request[body_start + 4..];
    assert!(body.contains("publisher.connected"), "{body}");
    assert!(body.contains("live_hook…"), "{body}");
    assert!(
        !body.contains("live_hooked"),
        "the key is a credential: {body}"
    );

    // The signature must verify against the secret with the body that was sent.
    let timestamp_header = delivered
        .request
        .to_ascii_lowercase()
        .lines()
        .find(|l| l.starts_with("x-timestamp:"))
        .map(|l| l["x-timestamp:".len()..].trim().to_string())
        .expect("x-timestamp header");
    let signature = delivered
        .request
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("x-signature:"))
        .map(|l| l["x-signature:".len()..].trim().to_string())
        .expect("x-signature header");
    let ts: u64 = timestamp_header.parse().expect("numeric timestamp");
    assert!(
        server::webhooks::verify(b"s3cret", ts, body.as_bytes(), &signature),
        "the signature must verify over the exact body"
    );

    server.shutdown();
}

#[test]
fn an_offline_transition_is_published_too() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
    let received = one_shot_server(listener);

    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("o.db"), true, false, false, None).unwrap();
    store
        .create_webhook(&hook_url, &["stream.offline".to_string()], None)
        .unwrap();

    let mut server = start_server(&store);
    let shared = server.start_webhooks();

    // A publisher that arrives and leaves must produce `stream.offline`.
    let entry = shared.registry.entry(1, "live_flap");
    let session = Arc::new(server::registry::PublisherSession {
        stream_id: 1,
        publisher_key: "live_flap".into(),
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
        bitrate: server::stats::BitrateWindow::default(),
        srt: server::stats::SrtReceive::default(),
    });
    shared.registry.set_publisher(&entry, session);
    shared.registry.clear_publisher(&entry);

    let delivered = received.join().unwrap();
    assert!(
        delivered.request.contains("stream.offline"),
        "{}",
        delivered.request
    );
    let _ = EventKind::StreamOffline;
    let _ = TransitionKind::StreamOffline;
    server.shutdown();
}

#[test]
fn the_server_shutdown_event_is_delivered_on_shutdown() {
    // The webhook handle is shared with the API state and the registry hook,
    // as in the binary; shutting down must still send `server.shutdown`.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
    // A receiver that takes its time: shutdown must wait for its answer.
    let received = slow_one_shot_server(listener, Duration::from_millis(500));

    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("s.db"), true, false, false, None).unwrap();
    store
        .create_webhook(&hook_url, &["server.shutdown".to_string()], None)
        .unwrap();
    let mut server = start_server(&store);
    let shared = server.start_webhooks();
    server.shutdown();

    // The binary exits right after `shutdown` returns: the event must have
    // been delivered by then, not merely queued.
    let webhooks = shared.webhooks.as_ref().expect("webhooks started");
    assert_eq!(
        webhooks.counters().snapshot().1,
        1,
        "server.shutdown was not delivered before shutdown returned"
    );
    let request = received.join().unwrap().request;
    assert!(request.contains("server.shutdown"), "{request}");
    drop(shared);
}

/// Accept requests until `count` arrived and return their JSON bodies. Fails
/// with the ones that did arrive when the rest is not there after 30 s.
fn collect_events(
    listener: TcpListener,
    count: usize,
) -> std::thread::JoinHandle<Vec<serde_json::Value>> {
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut events = Vec::new();
        while events.len() < count {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "only {} of {count} events arrived: {events:?}",
                        events.len()
                    );
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => panic!("accept: {e}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 8192];
            let event = loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some(body) = text.split_once("\r\n\r\n").map(|(_, body)| body)
                    && let Ok(event) = serde_json::from_str(body)
                {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .unwrap();
                    break event;
                }
                assert!(n > 0, "the request ended early: {text}");
            };
            events.push(event);
        }
        events
    })
}

#[test]
fn srtla_links_that_fall_silent_are_reported_down() {
    // The relay stops, the caller stays connected.
    let events = link_events(Duration::from_secs(4), 4, |server, relay, caller| {
        relay.finish();
        (server, caller)
    });
    assert_links_went_up_and_down(&events);
}

#[test]
fn srtla_links_are_reported_down_when_their_publisher_disconnects() {
    // The links stay registered and are far from their timeout.
    let events = link_events(Duration::from_secs(120), 4, |server, relay, caller| {
        drop(caller);
        (server, relay)
    });
    assert_links_went_up_and_down(&events);
}

#[test]
fn a_server_shutdown_does_not_report_links_down() {
    let events = link_events(Duration::from_secs(120), 3, |server, relay, caller| {
        server.request_stop();
        // The publisher is gone for longer than the link check needs.
        drop(caller);
        std::thread::sleep(Duration::from_millis(700));
        server.shutdown();
        relay
    });
    assert_eq!(
        event_field(&events, "event"),
        ["srtla.link.up", "srtla.link.up", "server.shutdown"]
    );
}

fn event_field<'a>(events: &'a [serde_json::Value], name: &str) -> Vec<&'a serde_json::Value> {
    events.iter().map(|event| &event[name]).collect()
}

fn assert_links_went_up_and_down(events: &[serde_json::Value]) {
    assert_eq!(
        event_field(events, "event"),
        [
            "srtla.link.up",
            "srtla.link.up",
            "srtla.link.down",
            "srtla.link.down"
        ]
    );
    let ids = event_field(events, "detail");
    assert!(
        ids.iter()
            .all(|v| v.as_str().is_some_and(|id| id.len() == 8))
    );
    assert_ne!(ids[0], ids[1], "two links, two ids");
    assert_eq!(ids[..2], ids[2..], "the same links go down");
    for name in ["stream", "stream_id"] {
        assert!(events.iter().all(|e| e[name] == events[0][name]));
    }
}

/// The first `count` link and shutdown events of a server with a real publisher
/// over two links, which `stop` ends. What `stop` returns lives until then.
fn link_events<T>(
    link_timeout: Duration,
    count: usize,
    stop: impl FnOnce(server::runtime::Server, relay::Relay, srt::Socket) -> T,
) -> Vec<serde_json::Value> {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_url = format!("http://{}/hook", listener.local_addr().unwrap());
    let events = collect_events(listener, count);

    let dir = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(&dir.path().join("l.db"), true, false, false, None).unwrap();
    let (stream_id, _) = store
        .create_stream("live_links", None, None, None, 1, None, None)
        .unwrap();
    store
        .create_webhook(
            &hook_url,
            &["srtla.link.up", "srtla.link.down", "server.shutdown"].map(String::from),
            None,
        )
        .unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(50);
    let mut server = start_with(config, &store);
    let receiver = srtla::Config {
        link_timeout,
        ..srtla::Config::default()
    };
    let handle = server::srtla_glue::spawn(
        relay::loopback(),
        server.internal_addr().unwrap(),
        receiver,
        server.srtla_status(),
        Arc::clone(&server.shared().real_peer),
    )
    .unwrap();
    let srtla_addr = handle.upstream_addr;
    server.attach_srtla(handle);
    let _shared = server.start_webhooks();

    // A real SRT publisher over two bonded links.
    let relay = relay::Relay::start(srtla_addr, true, relay::Impairment::None);
    let caller = srt::Socket::new().unwrap();
    caller
        .set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    caller
        .set_string(srt::ffi::SRTO_STREAMID, "live_links")
        .unwrap();
    caller.connect(&relay.addr).unwrap();
    // Long enough for the link check.
    std::thread::sleep(Duration::from_secs(1));
    let _alive = stop(server, relay, caller);

    let events = events.join().unwrap();
    assert_eq!(events[0]["stream"], "live_link…");
    assert_eq!(events[0]["stream_id"], stream_id);
    events
}
