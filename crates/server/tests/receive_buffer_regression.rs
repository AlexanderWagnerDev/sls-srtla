//! Real libsrt receive-buffer regression with deterministic UDP impairments.
//!
//! Use the server's actual ingest options, an SRT caller and a receiver socket
//! whose counters we can sample directly (stats.v1's pkt_dropped_total counts
//! worker-pool drops, not libsrt drops). The bonded case also exercises the
//! production SRTLA bridge with two registered links. No root or external
//! sender is required.
use server::Config;
use server::srtla_glue::{RealPeer, SrtlaHandle, SrtlaStatus};
use srt::{Listener, Socket, Stats, ffi};
use srtla::packet::{self, Datagram};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing_subscriber::layer::Context;

const PAYLOAD: usize = 1316;
const LOST_ID: u32 = 250;

// Each test has its own sockets. Serial execution also makes it possible to
// attribute native libsrt warnings (process-global logging) to one profile.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
static OVERFLOWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LOG_INIT: std::sync::Once = std::sync::Once::new();

struct OverflowLog;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for OverflowLog {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        struct Visitor;
        impl tracing::field::Visit for Visitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    let message = format!("{value:?}");
                    if message.contains("No room to store incoming packet")
                        || message.contains("SEQUENCE DISCREPANCY")
                    {
                        OVERFLOWS.fetch_add(1, Ordering::Relaxed);
                        eprintln!("{message}");
                    }
                }
            }
        }
        event.record(&mut Visitor);
    }
}

fn init_log() {
    LOG_INIT.call_once(|| {
        use tracing_subscriber::prelude::*;
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(OverflowLog))
            .unwrap();
        srt::init().unwrap();
        srt::install_log_bridge(tracing::Level::WARN);
    });
    OVERFLOWS.store(0, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug)]
enum Impairment {
    None,
    Reorder,
    PermanentLoss,
}

#[derive(Debug, Default)]
struct Injected {
    forwarded: [usize; 2],
    swaps: usize,
    discarded: usize,
}

fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn udp_link(target: SocketAddr) -> UdpSocket {
    let link = UdpSocket::bind(loopback()).unwrap();
    link.connect(target).unwrap();
    link.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    link
}

// The test sender only implements the registration and UDP relay needed here,
// not a production sender's congestion control. Return SRT control from the
// first link only (the receiver fans the same controls out to both links).
fn register_links(links: &[UdpSocket]) {
    let mut reply = [0; 2048];
    links[0]
        .send(&packet::reg1(&[0x42; packet::ID_LEN], &[0; packet::ID_LEN]))
        .unwrap();
    let n = links[0].recv(&mut reply).unwrap();
    assert_eq!(n, packet::REG_LEN);
    assert_eq!(&reply[..2], &packet::TYPE_REG2.to_be_bytes());
    for link in links {
        link.send(&reply[..n]).unwrap();
        let mut reg3 = [0; 2048];
        let n = link.recv(&mut reg3).unwrap();
        assert_eq!(&reg3[..n], &packet::REG3);
    }
}

struct Relay {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Injected>>,
    bridge: Option<SrtlaHandle>,
}

impl Relay {
    fn start(target: SocketAddr, bonded: bool, impairment: Impairment) -> Self {
        let bridge = bonded.then(|| {
            server::srtla_glue::spawn(
                loopback(),
                target,
                srtla::Config::default(),
                Arc::new(SrtlaStatus::default()),
                RealPeer::new(),
            )
            .unwrap()
        });
        let mut relay = Self {
            addr: loopback(),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            bridge,
        };
        let target = relay
            .bridge
            .as_ref()
            .map_or(target, |bridge| bridge.upstream_addr);
        let link_count = if bonded { 2 } else { 1 };
        let links: Vec<_> = (0..link_count).map(|_| udp_link(target)).collect();
        if bonded {
            register_links(&links);
        }
        for link in &links {
            link.set_nonblocking(true).unwrap();
        }
        let public = UdpSocket::bind(loopback()).unwrap();
        public.set_nonblocking(true).unwrap();
        relay.addr = public.local_addr().unwrap();
        let stop = Arc::clone(&relay.stop);
        relay.thread = Some(thread::spawn(move || {
            forward(&public, &links, bonded, impairment, &stop)
        }));
        relay
    }

    fn finish(mut self) -> Injected {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(bridge) = self.bridge.take() {
            bridge.shutdown();
        }
    }
}

fn forward_return_path(
    public: &UdpSocket,
    links: &[UdpSocket],
    client: Option<SocketAddr>,
    buf: &mut [u8],
) {
    for (index, link) in links.iter().enumerate() {
        for _ in 0..64 {
            let n = match link.recv(buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("relay return path: {e}"),
            };
            if index == 0
                && matches!(packet::classify(&buf[..n]), Datagram::SrtControl(_))
                && let Some(client) = client
            {
                public.send_to(&buf[..n], client).unwrap();
            }
        }
    }
}

fn forward(
    public: &UdpSocket,
    links: &[UdpSocket],
    bonded: bool,
    impairment: Impairment,
    stop: &AtomicBool,
) -> Injected {
    let mut injected = Injected::default();
    let mut client = None;
    let mut buf = [0; 2048];
    let mut held: Option<(usize, Vec<u8>, Instant)> = None;
    let mut reordered = HashSet::new();
    let mut keepalive = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Bound each drain so that return-path ACKs can't be starved.
        for _ in 0..64 {
            let (n, from) = match public.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("relay ingress: {e}"),
            };
            client = Some(from);
            let data = &buf[..n];
            let Datagram::SrtData(_) = packet::classify(data) else {
                links[0].send(data).unwrap();
                continue;
            };
            // The test caller sends unencrypted, one-message/one-packet payloads
            // containing the application sequence number immediately after the
            // SRT header. Retransmissions carry the same ID.
            assert_eq!(n, PAYLOAD + packet::SRT_HEADER_LEN);
            let id = u32::from_be_bytes(data[16..20].try_into().unwrap());
            let link = (id as usize) % links.len();
            if matches!(impairment, Impairment::PermanentLoss) && id == LOST_ID {
                injected.discarded += 1;
                continue;
            }
            if matches!(impairment, Impairment::Reorder)
                && id % 97 == 15
                && held.is_none()
                && reordered.insert(id)
            {
                held = Some((link, data.to_vec(), Instant::now()));
                continue;
            }
            links[link].send(data).unwrap();
            injected.forwarded[link] += 1;
            if let Some((link, held, _)) = held.take() {
                links[link].send(&held).unwrap();
                injected.forwarded[link] += 1;
                injected.swaps += 1;
            }
        }
        // Never strand a selected packet if the sender stops or stalls.
        if held
            .as_ref()
            .is_some_and(|(_, _, start)| start.elapsed() >= Duration::from_millis(10))
            && let Some((link, held, _)) = held.take()
        {
            links[link].send(&held).unwrap();
            injected.forwarded[link] += 1;
        }
        forward_return_path(public, links, client, &mut buf);
        if bonded && keepalive.elapsed() >= Duration::from_secs(1) {
            for link in links {
                link.send(&packet::keepalive_bare()).unwrap();
            }
            keepalive = Instant::now();
        }
        thread::sleep(Duration::from_micros(100));
    }
    injected
}

#[derive(Debug, Default)]
struct Measurements {
    samples: usize,
    buffer_samples: usize,
    peak_packets: i64,
    peak_bytes: i64,
    peak_ms: i64,
    min_available_bytes: Option<i64>,
    reorder_distance: i64,
    reorder_tolerance: i64,
    last: Stats,
}

impl Measurements {
    fn sample(&mut self, socket: &Socket) {
        self.record(socket.stats().unwrap());
    }

    fn record(&mut self, stats: Stats) {
        self.samples += 1;
        // libsrt's CUDT::bstats (srtcore/core.cpp) uses tryEnterCS on
        // m_ConnectionLock. If it cannot acquire the lock it zeroes ALL
        // send/receive buffer gauges, even while the socket is healthy.
        // A genuine full receive buffer (zero free bytes with other buffer
        // gauges populated) must still contribute a zero minimum.
        let unavailable = stats.udp_rcv_buffer_avail == 0
            && stats.pkt_rcv_buf == 0
            && stats.byte_rcv_buf == 0
            && stats.ms_rcv_buf == 0
            && stats.udp_snd_buffer_avail == 0
            && stats.pkt_snd_buf == 0
            && stats.byte_snd_buf == 0
            && stats.ms_snd_buf == 0;
        if !unavailable {
            self.buffer_samples += 1;
            self.peak_packets = self.peak_packets.max(stats.pkt_rcv_buf);
            self.peak_bytes = self.peak_bytes.max(stats.byte_rcv_buf);
            self.peak_ms = self.peak_ms.max(stats.ms_rcv_buf);
            let available = stats.udp_rcv_buffer_avail;
            self.min_available_bytes = Some(
                self.min_available_bytes
                    .map_or(available, |minimum| minimum.min(available)),
            );
        }
        self.reorder_distance = self.reorder_distance.max(stats.pkt_reorder_distance);
        self.reorder_tolerance = self.reorder_tolerance.max(stats.pkt_reorder_tolerance);
        self.last = stats;
    }
}

fn receive_buffer_profile(bonded: bool, impairment: Impairment, latency_ms: i32, count: u32) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    init_log();
    let config = Config::default();
    let opts = config.ingest_options();
    let listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener.bind_addr(&loopback(), 8).unwrap();
    let relay = Relay::start(listener.local_addr().unwrap(), bonded, impairment);

    let caller = Socket::new().unwrap();
    caller.set_int(ffi::SRTO_TRANSTYPE, ffi::SRTT_LIVE).unwrap();
    caller.set_int(ffi::SRTO_LATENCY, latency_ms).unwrap();
    caller
        .set_int(ffi::SRTO_PAYLOADSIZE, PAYLOAD as i32)
        .unwrap();
    caller.connect(&relay.addr).unwrap();
    caller.set_bool(ffi::SRTO_SNDSYN, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let receiver = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.is(ffi::SRT_EASYNCRCV) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    };
    receiver.set_bool(ffi::SRTO_RCVSYN, false).unwrap();
    assert_eq!(receiver.get_int(ffi::SRTO_RCVLATENCY).unwrap(), latency_ms);

    // 1316 bytes every 650 us ~= 16.2 Mbit/s, below the configured maximum
    // of 50 Mbit/s. At 2 s latency this fills well beyond the old 1234-slot
    // buffer even though the listener's latency minimum is still 120 ms.
    let interval = Duration::from_micros(650);
    let start = Instant::now();
    let end = start + Duration::from_secs(15);
    let mut next = start;
    let mut next_sample = start;
    let mut sent = 0u32;
    let mut received = Vec::new();
    let mut payload = [0x47; PAYLOAD];
    let mut buf = [0; 2048];
    let mut metrics = Measurements::default();
    let permanent_loss = matches!(impairment, Impairment::PermanentLoss);
    let expected = count as usize - if permanent_loss { 1 } else { 0 };
    while Instant::now() < end {
        let now = Instant::now();
        if sent < count && now >= next {
            payload[..4].copy_from_slice(&sent.to_be_bytes());
            match caller.send(&payload) {
                Ok(n) => {
                    assert_eq!(n, PAYLOAD);
                    sent += 1;
                    // Cap catch-up after a scheduler pause: don't turn the
                    // workload into an unbounded burst on a busy CI runner.
                    next = (next + interval).max(now - interval);
                }
                Err(e) if e.is(ffi::SRT_EASYNCSND) => {}
                Err(e) => panic!("send failed: {e}; {metrics:?}"),
            }
        }
        if now >= next_sample {
            metrics.sample(&receiver);
            next_sample = now + Duration::from_millis(20);
        }
        loop {
            match receiver.recv(&mut buf) {
                Ok(n) => {
                    assert_eq!(n, PAYLOAD);
                    assert!(buf[4..n].iter().all(|&b| b == 0x47));
                    received.push(u32::from_be_bytes(buf[..4].try_into().unwrap()));
                }
                Err(e) if e.is(ffi::SRT_EASYNCRCV) => break,
                Err(e) => panic!("receive failed: {e}; {metrics:?}"),
            }
        }
        if sent == count && received.len() >= expected {
            break;
        }
        thread::sleep(Duration::from_micros(100));
    }
    metrics.sample(&receiver);
    let injected = relay.finish();
    let overflows = OVERFLOWS.load(Ordering::Relaxed);
    println!(
        "{}",
        serde_json::json!({
            "profile": format!("{impairment:?}"),
            "transport": if bonded { "srtla" } else { "srt" },
            "libsrt": srt::version_string(srt::version().unwrap()),
            "listener_latency_ms": opts.latency_ms,
            "negotiated_latency_ms": latency_ms,
            "configured_flight_window_packets": opts.buffers.flight_window,
            "configured_receive_buffer_bytes": opts.buffers.recv_buffer,
            "sent": sent,
            "received": received.len(),
            "relay_forwarded_per_link": injected.forwarded,
            "relay_swaps": injected.swaps,
            "relay_discarded": injected.discarded,
            "sample_count": metrics.samples,
            "buffer_sample_count": metrics.buffer_samples,
            "unavailable_buffer_sample_count": metrics.samples - metrics.buffer_samples,
            "peak_receive_buffer_packets": metrics.peak_packets,
            "peak_receive_buffer_bytes": metrics.peak_bytes,
            "peak_receive_buffer_ms": metrics.peak_ms,
            "min_available_receive_buffer_bytes": metrics.min_available_bytes,
            "max_reorder_distance_packets": metrics.reorder_distance,
            "max_reorder_tolerance_packets": metrics.reorder_tolerance,
            "receive_loss_total": metrics.last.pkt_rcv_loss_total,
            "receive_drop_total": metrics.last.pkt_rcv_drop_total,
            "receive_drop_bytes_total": metrics.last.byte_rcv_drop_total,
            "receive_retransmissions": metrics.last.pkt_rcv_retrans,
            "receive_belated": metrics.last.pkt_rcv_belated,
            "buffer_overflow_warnings": overflows,
        })
    );

    assert_eq!(sent, count, "sender did not complete");
    let expected: Vec<_> = (0..count)
        .filter(|&id| !permanent_loss || id != LOST_ID)
        .collect();
    assert_eq!(received, expected, "missing, corrupt or reordered messages");
    assert!(metrics.samples > 1, "{metrics:?}");
    assert!(
        metrics.peak_packets > 0 && metrics.peak_bytes > 0,
        "{metrics:?}"
    );
    assert!(metrics.peak_ms > 0, "{metrics:?}");
    assert!(
        metrics.min_available_bytes.is_some_and(|bytes| bytes > 0),
        "{metrics:?}"
    );
    assert_eq!(
        overflows, 0,
        "libsrt rejected data outside its receive buffer"
    );
    if latency_ms == 2000 {
        assert!(
            metrics.peak_packets > 1234,
            "workload never exceeded the previous broken buffer size: {metrics:?}"
        );
    }
    if bonded {
        assert!(injected.forwarded.iter().all(|&n| n > 0), "{injected:?}");
    }
    match impairment {
        Impairment::None => {
            assert_eq!(metrics.last.pkt_rcv_drop_total, 0, "{metrics:?}");
            assert_eq!(metrics.last.pkt_rcv_loss_total, 0, "{metrics:?}");
        }
        Impairment::Reorder => {
            assert!(injected.swaps > 0, "{injected:?}");
            assert!(metrics.reorder_distance > 0, "{metrics:?}");
            assert_eq!(metrics.last.pkt_rcv_drop_total, 0, "{metrics:?}");
        }
        Impairment::PermanentLoss => {
            assert!(injected.discarded > 0, "{injected:?}");
            assert!(metrics.last.pkt_rcv_loss_total > 0, "{metrics:?}");
            assert!(metrics.last.pkt_rcv_drop_total > 0, "{metrics:?}");
        }
    }
}

#[test]
fn receive_buffer_regression_unavailable_snapshot_does_not_zero_minimum() {
    let mut metrics = Measurements::default();
    metrics.record(Stats {
        pkt_rcv_loss_total: 1,
        ..Stats::default()
    });
    assert_eq!(metrics.buffer_samples, 0);
    assert_eq!(metrics.min_available_bytes, None);
    assert_eq!(metrics.last.pkt_rcv_loss_total, 1);

    metrics.record(Stats {
        udp_rcv_buffer_avail: 25_302_000,
        pkt_rcv_buf: 3078,
        byte_rcv_buf: 4_050_648,
        ms_rcv_buf: 2000,
        udp_snd_buffer_avail: 30_487_500,
        ..Stats::default()
    });
    metrics.record(Stats {
        pkt_rcv_loss_total: 42,
        pkt_reorder_distance: 1,
        ..Stats::default()
    });
    assert_eq!(metrics.samples, 3);
    assert_eq!(metrics.buffer_samples, 1);
    assert_eq!(metrics.min_available_bytes, Some(25_302_000));
    assert_eq!(metrics.peak_packets, 3078);
    assert_eq!(metrics.last.pkt_rcv_loss_total, 42);
    assert_eq!(metrics.reorder_distance, 1);
}

#[test]
fn receive_buffer_regression_real_zero_available_bytes_is_retained() {
    let mut metrics = Measurements::default();
    metrics.record(Stats {
        udp_rcv_buffer_avail: 1500,
        ..Stats::default()
    });
    metrics.record(Stats {
        udp_snd_buffer_avail: 30_487_500,
        pkt_rcv_buf: 19_946,
        ..Stats::default()
    });
    // A later unavailable snapshot must not erase genuine exhaustion.
    metrics.record(Stats::default());
    assert_eq!(metrics.buffer_samples, 2);
    assert_eq!(metrics.min_available_bytes, Some(0));
}

#[test]
fn receive_buffer_regression_clean_srt_at_negotiated_latency() {
    receive_buffer_profile(false, Impairment::None, 2000, 4000);
}

#[test]
fn receive_buffer_regression_clean_srtla_at_negotiated_latency() {
    receive_buffer_profile(true, Impairment::None, 2000, 4000);
}

#[test]
fn receive_buffer_regression_reordered_srt_at_negotiated_latency() {
    receive_buffer_profile(false, Impairment::Reorder, 2000, 4000);
}

#[test]
fn receive_buffer_regression_reordered_srtla_at_negotiated_latency() {
    receive_buffer_profile(true, Impairment::Reorder, 2000, 4000);
}

#[test]
fn receive_buffer_regression_permanent_loss_is_counted_as_a_drop() {
    receive_buffer_profile(false, Impairment::PermanentLoss, 120, 1000);
}
