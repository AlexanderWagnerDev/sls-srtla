//! `/stats` under load, over real TCP, next to real SRT and SRTLA streams.
//!
//! These tests state rules, not speeds: every answer is correct, the media is
//! untouched and everything is released afterwards. How fast it is depends on the
//! machine and is measured by `scripts/bench-stats.py`.
mod relay;

use relay::{Impairment, Injected, LOST_ID, PAYLOAD, Relay, loopback};
use serde_json::Value;
use server::auth::{Auth, BruteForce};
use server::config::{Config, LegacyStatsMode};
use server::db::Store;
use server::runtime::Server;
use srt::{Socket, ffi};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);
/// Room for a debug build on a busy CI runner: a late packet would be a drop.
const LATENCY_MS: i32 = 1000;

/// libsrt is process-global and the tests count sockets and memory.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Harness {
    // Dropped first: its threads serve requests from the server below.
    http: Option<tokio::runtime::Runtime>,
    server: Option<Server>,
    store: Arc<Store>,
    api: SocketAddr,
    srtla: SocketAddr,
    admin: String,
    _dir: tempfile::TempDir,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// Stream `live_0` and `live_1`, with the stats keys `sts_load0` and `sts_load1`
/// and one player key each.
fn harness() -> Harness {
    harness_with(|_| {})
}

fn harness_with(adjust: impl FnOnce(&mut Config)) -> Harness {
    let serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let (store, report) =
        Store::open(&dir.path().join("load.db"), true, false, false, None).unwrap();
    for n in 0..2 {
        let stats =
            server::secret::supplied_stats_key(store.hasher(), &format!("sts_load{n}")).unwrap();
        let publisher = format!("live_{n}");
        let (id, _) = store
            .create_stream_with_stats_key(
                &publisher,
                None,
                None,
                None,
                None,
                1,
                None,
                None,
                stats,
                &[],
            )
            .unwrap();
        store
            .set_player_keys_generated(id, &[&format!("play_{n}")])
            .unwrap();
    }

    let udp = || UdpSocket::bind(loopback()).unwrap().local_addr().unwrap();
    let mut config = Config::default();
    config.ingest.listen = udp();
    config.egress.listen = udp();
    config.srtla.enabled = true;
    config.srtla.listen = udp();
    config.srtla.internal_port = 0;
    config.server.shutdown_grace = Duration::from_millis(100);
    config.limits.bitrate_window = Duration::from_secs(1);
    // What is tested is the server, not the limiter in front of it.
    config.api.rate_limit = 0;
    config.api.rate_limit_stats = 0;
    adjust(&mut config);
    config.validate().unwrap();
    let srtla = config.srtla.listen;

    let bans = || BruteForce::new(100, Duration::from_secs(60), Duration::from_secs(60));
    let auth = Arc::new(Auth::new(store.snapshot(), None, bans(), bans(), bans()));
    let real_peer = server::srtla_glue::RealPeer::new();
    let mut server =
        Server::start(config, Arc::clone(&store), auth, Arc::clone(&real_peer)).unwrap();
    let bridge = server::srtla_glue::spawn(
        srtla,
        server.internal_addr().unwrap(),
        srtla::Config::default(),
        server.srtla_status(),
        real_peer,
    )
    .unwrap();
    server.attach_srtla(bridge);
    let shared = server.start_webhooks();

    // As `main` serves it: two threads, the default of `server.control_threads`.
    let http = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = http
        .block_on(async { server::api::bind(loopback()) })
        .unwrap();
    let api = listener.local_addr().unwrap();
    let service = server::api::router(shared).into_make_service_with_connect_info::<SocketAddr>();
    http.spawn(async move { axum::serve(listener, service).await });
    Harness {
        http: Some(http),
        server: Some(server),
        store,
        api,
        srtla,
        admin: report.admin_key.unwrap().plaintext,
        _dir: dir,
        _serial: serial,
    }
}

impl Harness {
    fn client(&self) -> Client {
        let stream = TcpStream::connect(self.api).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        Client {
            stream: BufReader::new(stream),
            admin: self.admin.clone(),
        }
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    /// Publish `live_{n}`, bonded over SRTLA or plain, through a relay.
    fn publish(&self, n: usize, bonded: bool, impairment: Impairment) -> (Relay, Socket) {
        let (ingest, _) = self.server().listen_addrs();
        let target = if bonded { self.srtla } else { ingest.unwrap() };
        let relay = Relay::start(target, bonded, impairment);
        let socket = connect(relay.addr, &format!("live_{n}"));
        self.wait(n, "live", |s| s["publisher_connected"] == true);
        (relay, socket)
    }

    fn play(&self, n: usize) -> Socket {
        let (_, egress) = self.server().listen_addrs();
        let socket = connect(egress.unwrap(), &format!("play_{n}"));
        self.wait(n, "a player", |s| s["players"] == 1);
        socket
    }

    /// Poll the stats of `live_{n}` until they satisfy `done`.
    fn wait(&self, n: usize, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut client = self.client();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let stats = client.json(&stats_path(n));
            if done(&stats) {
                return stats;
            }
            assert!(Instant::now() < deadline, "waiting for {what}: {stats}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn shutdown(mut self) {
        // Streaming must stop cleanly while HTTP is still up, as in `main`.
        self.server.take().unwrap().shutdown();
        self.http.take().unwrap().shutdown_timeout(TIMEOUT);
    }
}

fn stats_path(n: usize) -> String {
    format!("/stats?key=sts_load{n}")
}

/// One keep-alive connection.
struct Client {
    stream: BufReader<TcpStream>,
    admin: String,
}

impl Client {
    fn send(&mut self, path: &str) {
        let head = format!(
            "GET {path} HTTP/1.1\r\nhost: test\r\nauthorization: Bearer {}\r\n\r\n",
            self.admin
        );
        self.stream.get_mut().write_all(head.as_bytes()).unwrap();
    }

    fn json(&mut self, path: &str) -> Value {
        self.send(path);
        let mut line = String::new();
        self.stream.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200 "), "{path}: {line:?}");
        let mut length = 0;
        while line != "\r\n" {
            line.clear();
            self.stream.read_line(&mut line).unwrap();
            if let Some(value) = line.strip_prefix("content-length: ") {
                length = value.trim().parse().unwrap();
            }
        }
        assert!(length <= 1 << 20, "{path}: {length} bytes");
        let mut body = vec![0; length];
        self.stream.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }
}

fn connect(addr: SocketAddr, streamid: &str) -> Socket {
    let socket = Socket::new().unwrap();
    socket.set_int(ffi::SRTO_TRANSTYPE, ffi::SRTT_LIVE).unwrap();
    socket.set_int(ffi::SRTO_LATENCY, LATENCY_MS).unwrap();
    socket.set_string(ffi::SRTO_STREAMID, streamid).unwrap();
    socket.connect(&addr).unwrap();
    socket.set_bool(ffi::SRTO_SNDSYN, false).unwrap();
    socket.set_bool(ffi::SRTO_RCVSYN, false).unwrap();
    socket
}

/// Send `count` numbered messages at about 8 Mbit/s and return what arrives at
/// the player; it is done once `expected` have, or when [`TIMEOUT`] has passed.
fn stream(publisher: &Socket, player: &Socket, count: u32, expected: usize) -> Vec<u32> {
    let interval = Duration::from_micros(1300);
    let start = Instant::now();
    let (mut next, mut sent, mut received) = (start, 0, Vec::new());
    let mut payload = [0x47; PAYLOAD];
    let mut buf = [0; 2048];
    while received.len() < expected && start.elapsed() < TIMEOUT {
        let now = Instant::now();
        if sent < count && now >= next {
            payload[..4].copy_from_slice(&sent.to_be_bytes());
            match publisher.send(&payload) {
                Ok(_) => {
                    sent += 1;
                    // No burst to catch up after a scheduler pause.
                    next = (next + interval).max(now - interval);
                }
                Err(e) if e.is(ffi::SRT_EASYNCSND) => {}
                Err(e) => panic!("send failed after {sent}: {e}"),
            }
        }
        match player.recv(&mut buf) {
            Ok(n) => {
                assert_eq!(n, PAYLOAD);
                received.push(u32::from_be_bytes(buf[..4].try_into().unwrap()));
            }
            Err(e) if e.is(ffi::SRT_EASYNCRCV) => thread::sleep(Duration::from_micros(100)),
            Err(e) => panic!("receive failed after {}: {e}", received.len()),
        }
    }
    received
}

/// What must hold in every single answer, whatever happens at the same time.
fn assert_consistent(stats: &Value) {
    assert_eq!(stats["schema"], "stats.v1", "{stats}");
    let connected = stats["publisher_connected"] == true;
    assert_eq!(connected, stats["state"] == "live", "{stats}");
    if !connected {
        // Nothing of a publisher that left is reported for the next one.
        assert_eq!(stats["buffer_ms"], Value::Null, "{stats}");
        assert_eq!(stats["health"], Value::Null, "{stats}");
        assert_eq!(stats["pkt_loss_total"], 0, "{stats}");
    }
    let drops = stats["player_drops"].as_array().unwrap();
    assert_eq!(stats["players"], drops.len(), "{stats}");
}

/// Poll everything there is over `clients` connections while `work` runs.
fn while_polling<T>(h: &Harness, clients: usize, work: impl FnOnce() -> T) -> (T, usize) {
    let stop = AtomicBool::new(false);
    let answers = AtomicUsize::new(0);
    let poll = |mut client: Client| {
        while !stop.load(Ordering::Relaxed) {
            for n in 0..2 {
                assert_consistent(&client.json(&stats_path(n)));
                let sls = client.json(&format!("{}&slsstats=1", stats_path(n)));
                assert_eq!(sls["status"], "ok", "{sls}");
            }
            let all = client.json("/api/v1/stats");
            let all = all.as_array().unwrap();
            assert_eq!(all.len(), 2);
            all.iter().for_each(assert_consistent);
            answers.fetch_add(5, Ordering::Relaxed);
        }
    };
    let result = thread::scope(|scope| {
        // Ends the pollers even if `work` panics; the scope would wait forever.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        for _ in 0..clients {
            let client = h.client();
            scope.spawn(|| poll(client));
        }
        work()
    });
    (result, answers.into_inner())
}

/// Both transports with a player each, polled by 32 clients without a pause.
#[test]
fn polling_without_a_pause_leaves_srt_and_srtla_media_complete_and_in_order() {
    const COUNT: u32 = 2000;
    let h = harness();
    let (srt_relay, srt) = h.publish(0, false, Impairment::None);
    let (srtla_relay, srtla) = h.publish(1, true, Impairment::Reorder);
    let (srt_player, srtla_player) = (h.play(0), h.play(1));

    let everything: Vec<u32> = (0..COUNT).collect();
    let (received, answers) = while_polling(&h, 32, || {
        thread::scope(|scope| {
            let bonded = scope.spawn(|| stream(&srtla, &srtla_player, COUNT, COUNT as usize));
            let plain = stream(&srt, &srt_player, COUNT, COUNT as usize);
            [plain, bonded.join().unwrap()]
        })
    });
    assert!(answers > 0);
    assert_eq!(received[0], everything, "plain SRT");
    assert_eq!(received[1], everything, "SRTLA");

    let plain = h.wait(0, "a window", |s| s["health"] != Value::Null);
    let bonded = h.wait(1, "a window", |s| s["health"] != Value::Null);
    for stats in [&plain, &bonded] {
        assert_eq!(stats["pkt_rcv_drop_total"], 0, "{stats}");
        assert_eq!(stats["pkt_dropped_total"], 0, "{stats}");
        assert_eq!(stats["player_drops"][0]["packets_dropped"], 0, "{stats}");
    }
    assert_eq!(plain["pkt_loss_total"], 0, "{plain}");
    assert_eq!(plain["links"], Value::Null, "plain SRT has no links");
    assert_eq!(bonded["links"].as_array().unwrap().len(), 2, "{bonded}");
    assert!(
        bonded["pkt_reorder_distance"].as_u64() > Some(0),
        "{bonded}"
    );

    let injected: Injected = srtla_relay.finish();
    assert!(injected.swaps > 0, "{injected:?}");
    assert!(injected.forwarded.iter().all(|n| *n > 0), "{injected:?}");
    drop((srt, srtla, srt_player, srtla_player, srt_relay));
    h.shutdown();
}

/// The values are libsrt's own, also while other clients read them.
#[test]
fn one_lost_packet_is_reported_as_exactly_one_drop() {
    const COUNT: u32 = 1500;
    let h = harness_with(|config| {
        config.compatibility.legacy_stats_mode = LegacyStatsMode::LegacySls15;
    });
    let (relay, publisher) = h.publish(0, false, Impairment::PermanentLoss);
    let player = h.play(0);
    let expected: Vec<u32> = (0..COUNT).filter(|id| *id != LOST_ID).collect();
    let (received, _) = while_polling(&h, 8, || stream(&publisher, &player, COUNT, expected.len()));
    assert_eq!(received, expected);

    let stats = h.wait(0, "the drop", |s| s["pkt_rcv_drop_total"] != 0);
    assert_eq!(stats["pkt_rcv_drop_total"], 1, "{stats}");
    assert!(stats["pkt_loss_total"].as_u64() >= Some(1), "{stats}");
    assert_eq!(stats["latency_ms"], LATENCY_MS, "{stats}");
    assert!(stats["rtt_ms"].as_f64() > Some(0.0), "{stats}");
    let shared = h.server().shared();
    let entry = shared.registry.get(1).unwrap();
    let bytes = entry
        .publisher
        .read()
        .as_ref()
        .map(|p| p.bytes_received.load(Ordering::Relaxed));
    assert_eq!(bytes, Some((expected.len() * PAYLOAD) as u64));

    // The opt-in legacy SLS classic route reports the actual libsrt byte loss
    // and byte drop counters plus its cached receive rate, not zero placeholders.
    let mut client = h.client();
    let deadline = Instant::now() + TIMEOUT;
    let legacy = loop {
        let body = client.json("/stats/play_0?legacy=1");
        if body["publishers"]["live"]["pktRcvDrop"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break body;
        }
        assert!(Instant::now() < deadline, "no legacy drop stats: {body}");
        thread::sleep(Duration::from_millis(20));
    };
    let live = &legacy["publishers"]["live"];
    assert!(live["pktRcvLoss"].as_u64().unwrap_or(0) >= 1, "{legacy}");
    assert_eq!(live["pktRcvDrop"], 1, "{legacy}");
    assert!(
        live["bytesRcvLoss"].as_u64().unwrap_or(0) > 0,
        "actual libsrt byteRcvLoss must be reported: {legacy}"
    );
    assert!(
        live["bytesRcvDrop"].as_u64().unwrap_or(0) > 0,
        "actual libsrt byteRcvDrop must be reported: {legacy}"
    );
    assert!(
        live["mbpsRecvRate"].as_f64().unwrap_or(0.0) > 0.0,
        "{legacy}"
    );
    assert!(
        live["mbpsBandwidth"].as_f64().unwrap_or(0.0) >= 0.0,
        "{legacy}"
    );
    assert!(relay.finish().discarded > 0);
    drop((publisher, player, client));
    h.shutdown();
}

/// Finishing at all is part of the rule: a lock order mistake would hang here.
#[test]
fn publishers_and_players_come_and_go_while_every_answer_stays_consistent() {
    let h = harness();
    let ((), answers) = while_polling(&h, 16, || {
        thread::scope(|scope| {
            for (n, bonded) in [(0, false), (1, true)] {
                let h = &h;
                scope.spawn(move || {
                    for _ in 0..4 {
                        let (relay, publisher) = h.publish(n, bonded, Impairment::None);
                        let player = h.play(n);
                        assert_eq!(stream(&publisher, &player, 20, 20).len(), 20);
                        drop(player);
                        // The server finds out with the next media it sends.
                        h.wait(n, "no player", |s| {
                            let _ = publisher.send(&[0x47; PAYLOAD]);
                            s["players"] == 0
                        });
                        drop(publisher);
                        h.wait(n, "offline", |s| s["publisher_connected"] == false);
                        drop(relay);
                    }
                });
            }
        });
    });
    assert!(answers > 0);
    h.shutdown();
}

/// Half a request, answers nobody reads, and connections cut off in between.
#[test]
fn slow_and_aborted_clients_hold_up_nobody_and_leave_nothing_behind() {
    let h = harness();
    let mut client = h.client();
    client.json(&stats_path(0));
    let before = open_files();

    let mut stuck: Vec<Client> = (0..150).map(|_| h.client()).collect();
    for (n, client) in stuck.iter_mut().enumerate() {
        match n % 3 {
            0 => client
                .stream
                .get_mut()
                .write_all(b"GET /stats?key=sts_lo")
                .unwrap(),
            1 => (0..50).for_each(|_| client.send("/api/v1/stats")),
            _ => client.send(&stats_path(1)),
        }
    }
    for _ in 0..200 {
        assert_consistent(&client.json(&stats_path(0)));
    }
    // Closing with unread answers resets the connection.
    drop(stuck);
    let deadline = Instant::now() + TIMEOUT;
    while open_files() > before {
        assert!(
            Instant::now() < deadline,
            "sockets of closed clients remain"
        );
        client.json(&stats_path(0));
        thread::sleep(Duration::from_millis(20));
    }
    h.shutdown();
}

/// A leak of 4 KB per request would show as 20 MB.
#[test]
fn polls_are_all_logged_and_leave_no_memory_behind() {
    let h = harness();
    let polls = |count: usize| {
        thread::scope(|scope| {
            for _ in 0..10 {
                scope.spawn(|| {
                    let mut client = h.client();
                    for n in 0..count / 10 {
                        client.json(&stats_path(n % 2));
                    }
                });
            }
        });
        h.store.audit().flush();
    };
    // Threads, arenas and SQLite's page cache fill up first.
    polls(5000);
    let before = resident_kb();
    polls(5000);
    let grown = resident_kb().saturating_sub(before);
    assert!(grown < 12 * 1024, "{grown} KB more after 5000 polls");

    assert_eq!(h.store.audit().dropped(), 0);
    let rows: i64 = rusqlite::Connection::open(h.store.path())
        .unwrap()
        .query_row("SELECT COUNT(*) FROM access_logs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 10_000);
    h.shutdown();
}

/// File descriptors of this process: client and server ends.
fn open_files() -> usize {
    std::fs::read_dir(if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    })
    .unwrap()
    .count()
}

/// Resident memory; 0, and so never growing, where `/proc` does not exist.
fn resident_kb() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().trim_end_matches(" kB").parse().ok())
        .unwrap_or_default()
}

/// Real plain-SRT and bonded-SRTLA publishers served by the opt-in OpenIRL
/// 1.5.2 legacy routes while many readers poll concurrently. Legacy SRTLA
/// totals come from peers, and access logs never store a credential path.
#[test]
fn legacy_sls_stats_serve_real_srt_and_srtla_publishers_under_concurrent_load() {
    const COUNT: u32 = 1200;
    const READERS: usize = 16;
    let h = harness_with(|config| {
        config.compatibility.legacy_stats_mode = LegacyStatsMode::LegacySls15;
    });
    let (srt_relay, srt) = h.publish(0, false, Impairment::None);
    let (srtla_relay, srtla) = h.publish(1, true, Impairment::None);
    let (srt_player, srtla_player) = (h.play(0), h.play(1));
    let stop = AtomicBool::new(false);
    let checks = AtomicUsize::new(0);
    let received: [Vec<u32>; 2] = {
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        thread::scope(|scope| {
            // Inside the scope: it waits for the pollers before a panic leaves it.
            let _stop = Stop(&stop);
            let pollers: Vec<_> = (0..READERS)
                .map(|_| {
                    scope.spawn(|| {
                        let mut client = h.client();
                        while !stop.load(Ordering::Relaxed) {
                            let plain = client.json("/stats/play_0");
                            assert_eq!(plain["status"], "ok", "{plain}");
                            let p = &plain["publisher"];
                            assert!(p["dropped_pkts"].is_u64(), "{plain}");
                            assert!(p["rtt"].is_f64(), "{plain}");
                            assert!(p["buffer"].is_u64(), "{plain}");
                            assert!(p["bitrate"].is_u64(), "{plain}");
                            assert!(p["throughput"].is_u64(), "{plain}");
                            assert!(p["uptime"].is_u64(), "{plain}");
                            assert!(p["latency"].is_u64(), "{plain}");
                            assert!(p.get("peers").is_none(), "{plain}");

                            let legacy = client.json("/stats/play_0?legacy=1");
                            assert_eq!(legacy["status"], "ok", "{legacy}");
                            assert_eq!(legacy.as_object().unwrap().len(), 2, "{legacy}");
                            let live = &legacy["publishers"]["live"];
                            assert_eq!(live.as_object().unwrap().len(), 12, "{legacy}");
                            assert!(live["pktRcvLoss"].is_u64(), "{legacy}");
                            assert!(live["pktRcvDrop"].is_u64(), "{legacy}");
                            assert!(live["rtt"].is_f64(), "{legacy}");
                            assert!(live["mbpsRecvRate"].is_f64(), "{legacy}");
                            assert!(live["mbpsBandwidth"].is_f64(), "{legacy}");
                            assert!(live.get("peers").is_none(), "{legacy}");
                            assert!(live.get("status").is_none(), "{legacy}");

                            let bonded = client.json("/stats/play_1");
                            assert_eq!(bonded["status"], "ok", "{bonded}");
                            let p = &bonded["publisher"];
                            assert!(p["dropped_pkts"].is_u64(), "{bonded}");
                            if let Some(peers) = p.get("peers").and_then(Value::as_array) {
                                assert!(!peers.is_empty(), "{bonded}");
                                let total_bitrate: u64 = peers
                                    .iter()
                                    .map(|peer| {
                                        assert_eq!(peer.as_object().unwrap().len(), 5, "{bonded}");
                                        assert!(peer["connection_id"].is_string(), "{bonded}");
                                        assert!(peer["bitrate"].is_u64(), "{bonded}");
                                        assert!(peer["throughput"].is_u64(), "{bonded}");
                                        assert!(peer["jitter"].is_f64(), "{bonded}");
                                        assert!(peer["uptime"].is_u64(), "{bonded}");
                                        peer["bitrate"].as_u64().unwrap()
                                    })
                                    .sum();
                                let total_throughput: u64 = peers
                                    .iter()
                                    .map(|peer| peer["throughput"].as_u64().unwrap())
                                    .sum();
                                assert_eq!(p["bitrate"].as_u64(), Some(total_bitrate), "{bonded}");
                                assert_eq!(
                                    p["throughput"].as_u64(),
                                    Some(total_throughput),
                                    "{bonded}"
                                );
                            }

                            // Direct publisher fallback stays available while live.
                            let direct = client.json("/stats/live_1");
                            assert_eq!(direct["status"], "ok", "{direct}");
                            assert!(direct["publisher"].is_object(), "{direct}");
                            checks.fetch_add(5, Ordering::Relaxed);
                        }
                    })
                })
                .collect();
            let received = thread::scope(|inner| {
                let bonded = inner.spawn(|| stream(&srtla, &srtla_player, COUNT, COUNT as usize));
                let plain = stream(&srt, &srt_player, COUNT, COUNT as usize);
                [plain, bonded.join().unwrap()]
            });
            stop.store(true, Ordering::Relaxed);
            for poller in pollers {
                poller.join().unwrap();
            }
            received
        })
    };
    assert!(
        checks.load(Ordering::Relaxed) >= READERS,
        "legacy pollers made no progress"
    );
    let everything: Vec<u32> = (0..COUNT).collect();
    assert_eq!(received[0], everything, "plain SRT");
    assert_eq!(received[1], everything, "SRTLA");

    let modern_bonded = h.wait(1, "a closed SRTLA window", |s| s["health"] != Value::Null);
    assert_eq!(
        modern_bonded["links"].as_array().unwrap().len(),
        2,
        "{modern_bonded}"
    );
    let mut client = h.client();
    let bonded = client.json("/stats/play_1");
    let p = &bonded["publisher"];
    let peers = p["peers"]
        .as_array()
        .expect("real SRTLA publisher must report peers");
    assert_eq!(peers.len(), 2, "{bonded}");
    for peer in peers {
        assert_eq!(peer.as_object().unwrap().len(), 5, "{bonded}");
        assert_eq!(peer["connection_id"].as_str().unwrap().len(), 8, "{bonded}");
        assert!(peer["jitter"].is_f64(), "{bonded}");
    }
    let total_bitrate: u64 = peers
        .iter()
        .map(|peer| peer["bitrate"].as_u64().unwrap())
        .sum();
    let total_throughput: u64 = peers
        .iter()
        .map(|peer| peer["throughput"].as_u64().unwrap())
        .sum();
    assert_eq!(p["bitrate"].as_u64(), Some(total_bitrate), "{bonded}");
    assert_eq!(p["throughput"].as_u64(), Some(total_throughput), "{bonded}");
    let legacy = client.json("/stats/play_1?legacy=1");
    let live = &legacy["publishers"]["live"];
    assert!(live.get("peers").is_none(), "{legacy}");
    assert!(live["bitrate"].is_u64(), "{legacy}");
    assert!(live["throughput"].is_u64(), "{legacy}");

    // Every legacy credential path is redacted before reaching the access log.
    h.store.audit().flush();
    let conn = rusqlite::Connection::open(h.store.path()).unwrap();
    let paths: Vec<String> = conn
        .prepare("SELECT endpoint FROM access_logs WHERE endpoint LIKE '/stats%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!paths.is_empty(), "no stats access logs");
    assert!(paths.iter().all(|path| path == "/stats"), "{paths:?}");
    let leaked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM access_logs WHERE endpoint LIKE '%play_%' \
             OR endpoint LIKE '%legacy=1%' OR endpoint LIKE '%live_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0, "credential leaked into access log");

    drop((
        srt,
        srtla,
        srt_player,
        srtla_player,
        srt_relay,
        srtla_relay,
        client,
    ));
    h.shutdown();
}
