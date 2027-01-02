//! Real libsrt receive-buffer regression with deterministic UDP impairments.
//!
//! Use the server's actual ingest options, an SRT caller and a receiver socket
//! whose counters we can sample directly (stats.v1's pkt_dropped_total counts
//! worker-pool drops, not libsrt drops). The bonded case also exercises the
//! production SRTLA bridge with two registered links. No root or external
//! sender is required.
mod relay;

use relay::{Impairment, LOST_ID, PAYLOAD, Relay, loopback};
use server::Config;
use server::srtla_glue::{RealPeer, SrtlaHandle, SrtlaStatus};
use srt::{Listener, Socket, Stats, ffi};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use tracing_subscriber::layer::Context;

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

/// The production SRTLA receiver in front of the listener.
struct Bridge(Option<SrtlaHandle>);

impl Bridge {
    fn start(target: SocketAddr) -> Self {
        let handle = server::srtla_glue::spawn(
            loopback(),
            target,
            srtla::Config::default(),
            Arc::new(SrtlaStatus::default()),
            RealPeer::new(),
        );
        Self(Some(handle.unwrap()))
    }

    fn addr(&self) -> SocketAddr {
        self.0.as_ref().unwrap().upstream_addr
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.shutdown();
        }
    }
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

/// What libsrt must have counted for each impairment.
fn assert_impairment(
    impairment: Impairment,
    count: u32,
    metrics: &Measurements,
    injected: &relay::Injected,
) {
    // What `/stats` makes of these counters.
    let reported_loss =
        i64::try_from(server::stats::SrtSample::from_window(&metrics.last, None).loss_total)
            .unwrap();
    match impairment {
        Impairment::None => {
            assert_eq!(metrics.last.pkt_rcv_drop_total, 0, "{metrics:?}");
            assert_eq!(metrics.last.pkt_rcv_loss_total, 0, "{metrics:?}");
        }
        Impairment::Reorder => {
            assert!(injected.swaps > 0, "{injected:?}");
            assert!(metrics.reorder_distance > 0, "{metrics:?}");
            assert_eq!(metrics.last.pkt_rcv_drop_total, 0, "{metrics:?}");
            assert!(
                reported_loss < metrics.last.pkt_rcv_loss_total,
                "{metrics:?}"
            );
        }
        Impairment::Skew => {
            assert!(metrics.reorder_distance > 0, "{metrics:?}");
            assert_eq!(metrics.last.pkt_rcv_drop_total, 0, "{metrics:?}");
            // Half the packets are late, none is lost. Before the first late
            // one arrived a few reports may pass; without the hold about half
            // of all packets were sent twice.
            assert!(
                metrics.last.pkt_rcv_retrans < i64::from(count) / 20,
                "late packets were requested again: {metrics:?}"
            );
            // libsrt itself counts the late half as lost.
            assert!(
                metrics.last.pkt_rcv_loss_total > i64::from(count) / 4,
                "{metrics:?}"
            );
            assert!(
                reported_loss < i64::from(count) / 20,
                "late packets were reported as lost: {metrics:?}"
            );
        }
        Impairment::PermanentLoss => {
            assert!(injected.discarded > 0, "{injected:?}");
            assert!(reported_loss > 0, "{metrics:?}");
            assert!(metrics.last.pkt_rcv_drop_total > 0, "{metrics:?}");
        }
    }
}

fn accept_one(listener: &Listener) -> Socket {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((socket, _)) => return socket,
            Err(e) if e.is(ffi::SRT_EASYNCRCV) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

fn receive_buffer_profile(bonded: bool, impairment: Impairment, latency_ms: i32, count: u32) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    init_log();
    let config = Config::default();
    let opts = if bonded {
        config.srtla_ingest_options()
    } else {
        config.ingest_options()
    };
    let listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener.bind_addr(&loopback(), 8).unwrap();
    let target = listener.local_addr().unwrap();
    let bridge = bonded.then(|| Bridge::start(target));
    let target = bridge.as_ref().map_or(target, Bridge::addr);
    let relay = Relay::start(target, bonded, impairment);

    let caller = Socket::new().unwrap();
    caller.set_int(ffi::SRTO_TRANSTYPE, ffi::SRTT_LIVE).unwrap();
    caller.set_int(ffi::SRTO_LATENCY, latency_ms).unwrap();
    caller
        .set_int(ffi::SRTO_PAYLOADSIZE, PAYLOAD as i32)
        .unwrap();
    caller.connect(&relay.addr).unwrap();
    caller.set_bool(ffi::SRTO_SNDSYN, false).unwrap();
    let receiver = accept_one(&listener);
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
        // Send every packet that is due, not one per sleep: a short timer sleep
        // on a busy runner would otherwise cap the sender below the workload's
        // intended rate. Bound the catch-up burst after a scheduler pause.
        for _ in 0..32 {
            if sent >= count || now < next {
                break;
            }
            payload[..4].copy_from_slice(&sent.to_be_bytes());
            match caller.send(&payload) {
                Ok(n) => {
                    assert_eq!(n, PAYLOAD);
                    sent += 1;
                    next += interval;
                }
                Err(e) if e.is(ffi::SRT_EASYNCSND) => break,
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
    assert_impairment(impairment, count, &metrics, &injected);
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
fn a_slower_link_does_not_cause_retransmissions_over_srtla() {
    receive_buffer_profile(true, Impairment::Skew, 2000, 4000);
}

#[test]
fn receive_buffer_regression_permanent_loss_is_counted_as_a_drop() {
    receive_buffer_profile(false, Impairment::PermanentLoss, 120, 1000);
}
