// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! `stats.v1`: honest, versioned statistics.
//!
//! Rules from `docs/STATISTICS.md` that the code enforces:
//!
//! 1. Only measured values are reported as measurements. Estimates carry an
//!    `_est` suffix and the method that produced them.
//! 2. A value that cannot be determined is `null`, never `0`.
//! 3. A frozen value from a dead link is never reported as current: the link
//!    carries `state` and `stale`.
//! 4. Rates use fixed sliding windows on a monotonic clock.
//!
//! The schema is versioned by the `schema` field and only ever gains fields.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The public name of an SRTLA link: a hash of its address, never the address.
#[must_use]
pub fn link_id(hash: u64) -> String {
    format!("{:08x}", hash as u32)
}

/// Schema identifier.
pub const SCHEMA: &str = "stats.v1";

/// One stream's live statistics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreamStats {
    /// Always `stats.v1`.
    pub schema: Cow<'static, str>,
    /// Payload bitrate over the last window, in kbit/s.
    pub bitrate_kbps: Option<u64>,
    /// Average payload bitrate since the publisher connected, in kbit/s.
    pub throughput_kbps: Option<u64>,
    pub pkt_loss_total: u64,
    /// Loss rate over the last five seconds, in percent.
    pub pkt_loss_rate: Option<f64>,
    /// Packets libsrt discarded as too late since the publisher connected
    /// (`pktRcvDropTotal`).
    pub pkt_rcv_drop_total: u64,
    pub pkt_dropped_total: u64,
    pub pkt_retrans_total: u64,
    pub pkt_reorder_distance: u64,
    /// Reorder tolerance libsrt applies right now, in packets.
    pub pkt_reorder_tolerance: u64,
    /// Packets that came too late to be used and were discarded.
    pub pkt_belated_total: u64,
    /// Smoothed lateness of those packets, in ms; `null` until one arrived.
    pub belated_avg_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub latency_ms: u32,
    pub buffer_ms: Option<u32>,
    pub uptime_s: u64,
    pub players: u32,
    /// Packets dropped for each connected player because it was behind.
    pub player_drops: Vec<PlayerDrops>,
    pub state: Cow<'static, str>,
    /// Whether the publisher is currently connected.
    pub publisher_connected: bool,
    /// Link statistics for an SRTLA publisher; `None` for plain SRT.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<LinkStats>>,
    /// A derived health value in 0.0..=1.0; `null` when it cannot be computed.
    pub health: Option<f64>,
}

/// One connected player's drop counter, without its connection key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlayerDrops {
    /// Runtime player session id, the same `id` as in `/api/v1/sessions`.
    pub id: u64,
    /// Packets not sent because this player was behind, since it connected.
    pub packets_dropped: u64,
}

/// One SRTLA link.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LinkStats {
    /// Stable 8-hex identifier, never the address.
    pub link_id: String,
    pub state: Cow<'static, str>,
    /// True when the values are frozen because the link stopped delivering.
    pub stale: bool,
    pub age_ms: u64,
    pub uptime_s: u64,
    pub throughput_kbps: Option<u64>,
    pub unique_kbps: Option<u64>,
    /// Share of the total unique bitrate in percent.
    pub share_pct: Option<f64>,
    pub dup_pkts: u64,
    pub retrans_pkts: u64,
    pub jitter_ms: Option<f64>,
    /// Relative one-way delay against the fastest link. Never a RTT.
    pub owd_rel_ms: Option<f64>,
    /// Round-trip time the sender reported in an extended KEEPALIVE.
    pub rtt_est_ms: Option<f64>,
    pub rtt_est_method: Option<Cow<'static, str>>,
    /// Data packets per SRTLA ACK; above 10 means the ACK throttle demoted
    /// the link.
    pub ack_stride: u32,
}

/// The SLS-compatible subset that NOALBS reads (`docs/STATISTICS.md`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SlsStats {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub publishers: serde_json::Map<String, serde_json::Value>,
}

impl SlsStats {
    /// The "not streaming" body SLS itself sends.
    #[must_use]
    pub fn offline() -> Self {
        Self {
            status: "ok".into(),
            message: Some("Publisher is currently not streaming".into()),
            publishers: serde_json::Map::new(),
        }
    }
}

/// Convert a stream snapshot into the SLS shape NOALBS expects.
///
/// The publisher entry uses the fixed key `live`, which is what NOALBS is
/// configured with, and the values are camelCase because that is what the
/// adapter deserialises.
#[must_use]
pub fn to_sls(stats: &StreamStats) -> SlsStats {
    if !stats.publisher_connected {
        return SlsStats::offline();
    }
    let bitrate = stats.bitrate_kbps.unwrap_or(0);
    let mbps_recv = stats.bitrate_kbps.map(|v| (v as f64) / 1000.0);
    let mut publisher = serde_json::Map::new();
    publisher.insert("bitrate".into(), serde_json::json!(bitrate));
    publisher.insert("pktRcvLoss".into(), serde_json::json!(stats.pkt_loss_total));
    publisher.insert(
        "pktRcvDrop".into(),
        serde_json::json!(stats.pkt_rcv_drop_total),
    );
    publisher.insert("bytesRcvLoss".into(), serde_json::json!(0u64));
    publisher.insert("bytesRcvDrop".into(), serde_json::json!(0u64));
    publisher.insert(
        "mbpsRecvRate".into(),
        match mbps_recv {
            Some(v) => serde_json::json!(v),
            None => serde_json::Value::Null,
        },
    );
    publisher.insert(
        "rtt".into(),
        stats
            .rtt_ms
            .map_or(serde_json::Value::Null, |v| serde_json::json!(v)),
    );
    publisher.insert(
        "msRcvBuf".into(),
        serde_json::json!(stats.buffer_ms.unwrap_or(0)),
    );
    publisher.insert(
        "mbpsBandwidth".into(),
        stats.throughput_kbps.map_or(serde_json::Value::Null, |v| {
            serde_json::json!(v as f64 / 1000.0)
        }),
    );
    publisher.insert(
        "throughput".into(),
        serde_json::json!(stats.throughput_kbps.unwrap_or(0)),
    );
    publisher.insert("uptime".into(), serde_json::json!(stats.uptime_s));
    publisher.insert("latency".into(), serde_json::json!(stats.latency_ms));
    publisher.insert("status".into(), serde_json::json!("ok"));
    let mut publishers = serde_json::Map::new();
    publishers.insert("live".into(), serde_json::Value::Object(publisher));
    SlsStats {
        status: "ok".into(),
        message: None,
        publishers,
    }
}

/// The OpenIRL default stats shape, the one NOALBS' `OpenIRL` adapter reads.
///
/// Same fields as OpenIRL's `create_json_stats_for_publisher`: a top-level
/// `publisher` object (absent while offline) with the SRT counters and, for a
/// bonded publisher, one entry per link under `peers`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenIrlStats {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Absent means offline: that is how the NOALBS adapter detects it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<OpenIrlPublisher>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenIrlPublisher {
    pub dropped_pkts: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt: Option<f64>,
    pub buffer: u32,
    pub bitrate: u64,
    pub throughput: u64,
    pub uptime: u64,
    pub latency: u16,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<OpenIrlPeer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenIrlPeer {
    pub connection_id: String,
    pub bitrate: u64,
    pub throughput: u64,
    pub jitter: f64,
    pub uptime: u64,
}

impl OpenIrlStats {
    /// The offline body. NOALBS returns `None` when `publisher` is absent.
    #[must_use]
    pub fn offline() -> Self {
        Self {
            status: "ok".into(),
            message: Some("Publisher is currently not streaming".into()),
            publisher: None,
        }
    }
}

/// Convert a stream snapshot into the OpenIRL default shape.
#[must_use]
pub fn to_openirl(stats: &StreamStats) -> OpenIrlStats {
    if !stats.publisher_connected {
        return OpenIrlStats::offline();
    }
    let peers = stats
        .links
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|l| OpenIrlPeer {
            connection_id: l.link_id.clone(),
            bitrate: l.unique_kbps.or(l.throughput_kbps).unwrap_or(0),
            throughput: l.throughput_kbps.unwrap_or(0),
            jitter: l.jitter_ms.unwrap_or(0.0),
            uptime: l.uptime_s,
        })
        .collect();
    OpenIrlStats {
        status: "ok".into(),
        message: None,
        publisher: Some(OpenIrlPublisher {
            dropped_pkts: stats.pkt_rcv_drop_total,
            rtt: stats.rtt_ms,
            buffer: stats.buffer_ms.unwrap_or(0),
            bitrate: stats.bitrate_kbps.unwrap_or(0),
            throughput: stats.throughput_kbps.unwrap_or(0),
            uptime: stats.uptime_s,
            latency: u16::try_from(stats.latency_ms).unwrap_or(u16::MAX),
            peers,
        }),
    }
}

// ---------------------------------------------------------------------------
// Opt-in legacy SLS endpoint adapters
// ---------------------------------------------------------------------------

/// Actual libsrt receive measurements cached with each closed bitrate window.
///
/// The historical SLS serializers expose libsrt's byte-loss, byte-drop,
/// receive-rate and bandwidth-estimate fields instead of approximations. They
/// are read from the existing [`SrtSample`] cache, never from a new libsrt call
/// per HTTP request.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LegacyMetrics {
    pub bytes_rcv_loss: u64,
    pub bytes_rcv_drop: u64,
    pub mbps_recv_rate: f64,
    pub mbps_bandwidth: f64,
}

impl LegacyMetrics {
    /// Project the cached libsrt sample into the legacy measurement fields.
    /// Missing or non-finite values stay zero, matching the historical
    /// numeric-only JSON fields before the first closed window.
    #[must_use]
    pub fn from_sample(sample: Option<SrtSample>) -> Self {
        match sample {
            Some(sample) => Self {
                bytes_rcv_loss: sample.bytes_loss,
                bytes_rcv_drop: sample.bytes_drop,
                mbps_recv_rate: sample.recv_rate_mbps,
                mbps_bandwidth: sample.bandwidth_mbps,
            },
            None => Self::default(),
        }
    }
}

fn legacy_throughput_kbps(metrics: &LegacyMetrics) -> u64 {
    let mbps = metrics.mbps_recv_rate;
    if !mbps.is_finite() || mbps <= 0.0 {
        return 0;
    }
    // Reference: static_cast<uint32_t>(stats.mbpsRecvRate * 1000).
    (mbps * 1000.0).min(f64::from(u32::MAX)) as u64
}

/// SLS 1.5.2 `GET /stats/{player_id}` response.
///
/// Mirrors `CSLSManager::generate_json_for_publisher` in tag 1.5.2: a numeric
/// `rtt` (older NOALBS builds require it), SRTLA total overrides and peers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacySls15Stats {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<LegacySls15Publisher>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacySls15Publisher {
    pub dropped_pkts: u64,
    pub rtt: f64,
    pub buffer: u32,
    pub bitrate: u64,
    pub throughput: u64,
    pub uptime: u64,
    pub latency: u16,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<OpenIrlPeer>,
}

impl LegacySls15Stats {
    /// Offline body used for a known player whose publisher is not streaming.
    #[must_use]
    pub fn offline() -> Self {
        Self {
            status: "ok".into(),
            message: Some("Publisher is currently not streaming".into()),
            publisher: None,
        }
    }
}

/// Build the SLS 1.5.2 default stats body.
///
/// `append_srtla_peers` in SLS 1.5.2 overrides publisher bitrate and
/// throughput with the SRTLA totals and attaches the peer array when a bonded
/// publisher has links. `links` is only `Some` for an SRTLA publisher.
#[must_use]
pub fn to_legacy_sls_15(stats: &StreamStats, metrics: &LegacyMetrics) -> LegacySls15Stats {
    if !stats.publisher_connected {
        return LegacySls15Stats::offline();
    }
    let peers: Vec<OpenIrlPeer> = stats
        .links
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|l| OpenIrlPeer {
            connection_id: l.link_id.clone(),
            bitrate: l.unique_kbps.or(l.throughput_kbps).unwrap_or(0),
            throughput: l.throughput_kbps.unwrap_or(0),
            jitter: l.jitter_ms.unwrap_or(0.0),
            uptime: l.uptime_s,
        })
        .collect();
    let mut bitrate = stats.bitrate_kbps.unwrap_or(0);
    let mut throughput = legacy_throughput_kbps(metrics);
    if !peers.is_empty() {
        bitrate = peers.iter().map(|p| p.bitrate).sum();
        throughput = peers.iter().map(|p| p.throughput).sum();
    }
    LegacySls15Stats {
        status: "ok".into(),
        message: None,
        publisher: Some(LegacySls15Publisher {
            dropped_pkts: stats.pkt_rcv_drop_total,
            rtt: stats.rtt_ms.unwrap_or(0.0),
            buffer: stats.buffer_ms.unwrap_or(0),
            bitrate,
            throughput,
            uptime: stats.uptime_s,
            latency: u16::try_from(stats.latency_ms).unwrap_or(u16::MAX),
            peers,
        }),
    }
}

/// Publisher object inside SLS 1.5.2 `?legacy=1` and SLS 1.0.1.
///
/// Field names are camelCase here because the reference C++ implementation
/// emits `pktRcvLoss`, `mbpsRecvRate`, ... in `SLSManager.cpp` (the API.md
/// spelling is wrong). Types are numeric, as required by NOALBS SLS adapters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LegacySlsPublisher {
    pub pkt_rcv_loss: u64,
    pub pkt_rcv_drop: u64,
    pub bytes_rcv_loss: u64,
    pub bytes_rcv_drop: u64,
    pub mbps_recv_rate: f64,
    pub rtt: f64,
    pub ms_rcv_buf: u32,
    pub mbps_bandwidth: f64,
    pub bitrate: u64,
    pub throughput: u64,
    pub uptime: u64,
    pub latency: u16,
}

/// SLS 1.5.2 `?legacy=1` response (`publishers.live`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacySls15ClassicStats {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub publishers: std::collections::BTreeMap<String, LegacySlsPublisher>,
}

/// Build the deprecated SLS 1.5.2 `?legacy=1` / classic SLS body.
///
/// Uses the fixed `live` key NOALBS configures, omits `peers` and uses the
/// reference camelCase fields. The existing `to_sls` modern flag is left
/// untouched so its golden bytes do not change.
#[must_use]
pub fn to_legacy_sls_15_classic(
    stats: &StreamStats,
    metrics: &LegacyMetrics,
) -> LegacySls15ClassicStats {
    let mut publishers = std::collections::BTreeMap::new();
    if !stats.publisher_connected {
        return LegacySls15ClassicStats {
            status: "ok".into(),
            message: Some("Publisher is currently not streaming".into()),
            publishers,
        };
    }
    publishers.insert("live".into(), legacy_sls_publisher(stats, metrics));
    LegacySls15ClassicStats {
        status: "ok".into(),
        message: None,
        publishers,
    }
}

fn legacy_sls_publisher(stats: &StreamStats, metrics: &LegacyMetrics) -> LegacySlsPublisher {
    LegacySlsPublisher {
        pkt_rcv_loss: stats.pkt_loss_total,
        pkt_rcv_drop: stats.pkt_rcv_drop_total,
        bytes_rcv_loss: metrics.bytes_rcv_loss,
        bytes_rcv_drop: metrics.bytes_rcv_drop,
        mbps_recv_rate: metrics.mbps_recv_rate,
        rtt: stats.rtt_ms.unwrap_or(0.0),
        ms_rcv_buf: stats.buffer_ms.unwrap_or(0),
        mbps_bandwidth: metrics.mbps_bandwidth,
        bitrate: stats.bitrate_kbps.unwrap_or(0),
        throughput: legacy_throughput_kbps(metrics),
        uptime: stats.uptime_s,
        latency: u16::try_from(stats.latency_ms).unwrap_or(u16::MAX),
    }
}

/// Publisher object of SLS 1.0.1 (`GET /stats/{publisher_id}`).
///
/// The 1.0.1 implementation has no throughput, latency or SRTLA peers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LegacySls10Publisher {
    pub pkt_rcv_loss: u64,
    pub pkt_rcv_drop: u64,
    pub bytes_rcv_loss: u64,
    pub bytes_rcv_drop: u64,
    pub mbps_recv_rate: f64,
    pub rtt: f64,
    pub ms_rcv_buf: u32,
    pub mbps_bandwidth: f64,
    pub bitrate: u64,
    pub uptime: u64,
}

/// SLS 1.0.1 response, keyed by the requested publisher ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LegacySls10Stats {
    pub status: String,
    pub publishers: std::collections::BTreeMap<String, LegacySls10Publisher>,
}

impl LegacySls10Stats {
    /// Unknown or offline publisher: the reference 1.0.1 server answers an
    /// empty `publishers` object with HTTP 200 and status ok.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            status: "ok".into(),
            publishers: std::collections::BTreeMap::new(),
        }
    }
}

/// Build the SLS 1.0.1 body for the requested publisher ID.
#[must_use]
pub fn to_legacy_sls_10(
    stats: &StreamStats,
    metrics: &LegacyMetrics,
    publisher_id: &str,
) -> LegacySls10Stats {
    if !stats.publisher_connected {
        return LegacySls10Stats::empty();
    }
    let legacy = legacy_sls_publisher(stats, metrics);
    let mut publishers = std::collections::BTreeMap::new();
    publishers.insert(
        publisher_id.to_string(),
        LegacySls10Publisher {
            pkt_rcv_loss: legacy.pkt_rcv_loss,
            pkt_rcv_drop: legacy.pkt_rcv_drop,
            bytes_rcv_loss: legacy.bytes_rcv_loss,
            bytes_rcv_drop: legacy.bytes_rcv_drop,
            mbps_recv_rate: legacy.mbps_recv_rate,
            rtt: legacy.rtt,
            ms_rcv_buf: legacy.ms_rcv_buf,
            mbps_bandwidth: legacy.mbps_bandwidth,
            bitrate: legacy.bitrate,
            uptime: legacy.uptime,
        },
    );
    LegacySls10Stats {
        status: "ok".into(),
        publishers,
    }
}

/// A fixed-window rate over byte or packet counters.
///
/// `push` is called once per second with the cumulative counter value; the rate is
/// the delta across the window divided by its length in seconds.
#[derive(Debug, Clone)]
pub struct RateWindow {
    samples: VecDeque<(Instant, u64)>,
    window: Duration,
}

impl RateWindow {
    /// Window length, default 5 s if zero is given.
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self {
            samples: VecDeque::with_capacity(8),
            window: if window.is_zero() {
                Duration::from_secs(5)
            } else {
                window
            },
        }
    }

    /// Add a cumulative counter value.
    pub fn push(&mut self, now: Instant, cumulative: u64) {
        self.samples.push_back((now, cumulative));
        while let Some((at, _)) = self.samples.front() {
            if now.saturating_duration_since(*at) > self.window {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Rate in units per second over the window.
    ///
    /// `None` until at least two samples spanning 500 ms exist: reporting a rate
    /// from a single sample would be a guess, and the schema forbids guesses
    /// without the `_est` suffix.
    #[must_use]
    pub fn rate(&self) -> Option<f64> {
        let (first_at, first) = self.samples.front()?;
        let (last_at, last) = self.samples.back()?;
        let secs = last_at.saturating_duration_since(*first_at).as_secs_f64();
        if secs < 0.5 || self.samples.len() < 2 {
            return None;
        }
        let delta = last.saturating_sub(*first);
        Some(delta as f64 / secs)
    }

    /// Bytes per second as kbit/s.
    #[must_use]
    pub fn kbps(&self) -> Option<u64> {
        self.rate().map(|v| (v * 8.0 / 1000.0) as u64)
    }
}

/// Aggregate counters the media path publishes lock-free.
#[derive(Debug, Default)]
pub struct StreamCounters {
    pub bytes: std::sync::atomic::AtomicU64,
    pub packets: std::sync::atomic::AtomicU64,
    pub packets_dropped: std::sync::atomic::AtomicU64,
    pub packets_lost: std::sync::atomic::AtomicU64,
    pub packets_retransmitted: std::sync::atomic::AtomicU64,
}

/// One publisher's last closed bitrate window: its kbit/s, when it closed
/// (`clock_ms`, 0 = never) and how long it was. It lives on the publisher's
/// session, not on the stream, so a publisher that is being replaced cannot
/// report its rate for its successor.
#[derive(Debug, Default)]
pub struct BitrateWindow {
    kbps: std::sync::atomic::AtomicU64,
    closed_ms: std::sync::atomic::AtomicU64,
    len_ms: std::sync::atomic::AtomicU64,
}

/// Milliseconds on a process-wide monotonic clock, never 0.
fn clock_ms(at: Instant) -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(at.saturating_duration_since(epoch).as_millis())
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1)
}

impl BitrateWindow {
    /// Record a closed bitrate window.
    pub fn record(&self, kbps: u64, window: Duration, now: Instant) {
        use std::sync::atomic::Ordering::Relaxed;
        self.kbps.store(kbps, Relaxed);
        self.len_ms.store(
            u64::try_from(window.as_millis()).unwrap_or(u64::MAX),
            Relaxed,
        );
        // Release: a reader that sees this close time also sees the rate
        // and length stored above (Acquire in `kbps`).
        self.closed_ms
            .store(clock_ms(now), std::sync::atomic::Ordering::Release);
    }

    /// Current bitrate including the initial warm-up of this publisher.
    /// A session with no closed window expires after three configured windows,
    /// using the same minimum window length as the existing stale-sample rule.
    #[must_use]
    pub fn kbps_since(&self, now: Instant, started: Instant, window: Duration) -> Option<u64> {
        self.kbps(now).or_else(|| {
            let limit = window.max(Duration::from_secs(1)).saturating_mul(3);
            (now.saturating_duration_since(started) > limit).then_some(0)
        })
    }

    /// kbit/s of the last closed window. `None` before the first one;
    /// `Some(0)` when no window has closed for three window lengths, because
    /// the worker closes windows only when media arrives.
    #[must_use]
    pub fn kbps(&self, now: Instant) -> Option<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let closed = self.closed_ms.load(std::sync::atomic::Ordering::Acquire);
        if closed == 0 {
            return None;
        }
        let len = self.len_ms.load(Relaxed).max(1000);
        if clock_ms(now).saturating_sub(closed) > len.saturating_mul(3) {
            return Some(0);
        }
        Some(self.kbps.load(Relaxed))
    }
}

impl StreamCounters {
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[must_use]
    pub fn packets(&self) -> u64 {
        self.packets.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Per-stream counters shared by the accept loops, the workers and the API.
///
/// The accept path creates a stream's entry the first time a publisher
/// arrives, including streams created through the API while running; every
/// later publisher of the same stream reuses it. Readers (API, metrics) see
/// the same `Arc` the worker counts into.
#[derive(Debug, Default)]
pub struct CounterMap {
    inner: parking_lot::RwLock<std::collections::HashMap<i64, std::sync::Arc<StreamCounters>>>,
}

impl CounterMap {
    /// The counters for `stream_id`, created on first use.
    pub fn get_or_create(&self, stream_id: i64) -> std::sync::Arc<StreamCounters> {
        if let Some(c) = self.inner.read().get(&stream_id) {
            return std::sync::Arc::clone(c);
        }
        std::sync::Arc::clone(self.inner.write().entry(stream_id).or_default())
    }

    /// The counters for `stream_id`, if a publisher of it ever arrived.
    #[must_use]
    pub fn get(&self, stream_id: i64) -> Option<std::sync::Arc<StreamCounters>> {
        self.inner.read().get(&stream_id).cloned()
    }

    /// Every stream's counters, ordered by stream id.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(i64, std::sync::Arc<StreamCounters>)> {
        let mut all: Vec<_> = self
            .inner
            .read()
            .iter()
            .map(|(id, c)| (*id, std::sync::Arc::clone(c)))
            .collect();
        all.sort_by_key(|(id, _)| *id);
        all
    }
}

/// Loss rate at which the loss term of [`health`] has used up its half.
pub const HEALTH_LOSS_FULL_PCT: f64 = 20.0;
/// Too-late drop rate at which the drop term of [`health`] has used up its half.
pub const HEALTH_DROP_FULL_PCT: f64 = 2.0;

/// Derive a health value from the last window's loss and drop rates.
///
/// The weightings are a policy, not a measurement, so the result is documented
/// as derived. Each term costs at most half: loss up to
/// [`HEALTH_LOSS_FULL_PCT`] (lost packets that ARQ can still recover), and
/// too-late drops up to [`HEALTH_DROP_FULL_PCT`] (packets that never reached
/// the player, which a viewer sees). Without a loss rate there is no window to
/// judge, so the result is `None` rather than a misleading number. The receive
/// buffer is not an input: with TSBPD it holds about the latency by design.
#[must_use]
pub fn health(loss_rate_pct: Option<f64>, drop_rate_pct: Option<f64>) -> Option<f64> {
    let loss = loss_rate_pct?;
    let drop = drop_rate_pct.unwrap_or(0.0);
    let score = 1.0
        - (loss / HEALTH_LOSS_FULL_PCT).clamp(0.0, 1.0) * 0.5
        - (drop / HEALTH_DROP_FULL_PCT).clamp(0.0, 1.0) * 0.5;
    Some(score.clamp(0.0, 1.0))
}

/// The cumulative libsrt receive counters one window starts from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SrtTotals {
    pub recv_unique: u64,
    /// Packets really missing so far, see [`Self::after`].
    pub loss: u64,
    pub drop: u64,
    pub retrans: u64,
    /// Received copies that filled no slot: duplicates and late arrivals.
    pub surplus: u64,
}

impl SrtTotals {
    /// The counters of one `srt_bistats` snapshot, continued from the previous
    /// window's (the default at connect). Negative values, which libsrt never
    /// reports for these counters, read as 0.
    ///
    /// libsrt counts every jump in the sequence numbers as loss and never takes
    /// it back when the packets arrive late (`CUDT::processData`), so links of
    /// unequal delay look like heavy loss. A packet that is really missing
    /// either comes back as a retransmission or is dropped as too late. A
    /// retransmission of a packet that arrived anyway leaves a surplus copy, so
    /// those are taken off.
    ///
    /// libsrt does not tell a surplus copy from an original that arrived after
    /// its slot was dropped. Taking them off window by window keeps such late
    /// originals from hiding the recovered losses of later windows.
    #[must_use]
    pub fn after(previous: Self, stats: &srt::Stats) -> Self {
        let n = |v: i64| u64::try_from(v).unwrap_or(0);
        // Copies that came off the network, without FEC control packets, and
        // packets accepted from the network, without those FEC rebuilt.
        let copies = n(stats.pkt_recv_total).saturating_sub(n(stats.pkt_rcv_filter_extra_total));
        let accepted =
            n(stats.pkt_recv_unique_total).saturating_sub(n(stats.pkt_rcv_filter_supply_total));
        let surplus = copies.saturating_sub(accepted);
        let retrans = n(stats.pkt_rcv_retrans);
        let drop = n(stats.pkt_rcv_drop_total);
        let recovered = retrans
            .saturating_sub(previous.retrans)
            .saturating_sub(surplus.saturating_sub(previous.surplus));
        let missing = recovered.saturating_add(drop.saturating_sub(previous.drop));
        let gaps = n(stats.pkt_rcv_loss_total);
        Self {
            recv_unique: n(stats.pkt_recv_unique_total),
            loss: previous
                .loss
                .saturating_add(missing)
                .min(gaps)
                .max(previous.loss),
            drop,
            retrans,
            surplus,
        }
    }
}

/// What libsrt reports about a publisher socket, sampled when a bitrate window
/// closes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SrtSample {
    /// Packets missing since the publisher connected: `pktRcvLossTotal`
    /// without packets that only arrived out of order, see [`SrtTotals::after`].
    /// Retransmission may have recovered them.
    pub loss_total: u64,
    /// Packets libsrt discarded as too late since the publisher connected
    /// (`pktRcvDropTotal`).
    pub drop_total: u64,
    /// Retransmitted packets received since the publisher connected
    /// (`pktRcvRetrans`).
    pub retrans_total: u64,
    /// Largest reorder distance libsrt observed, in packets
    /// (`pktReorderDistance`).
    pub reorder_distance: u64,
    /// Reorder tolerance libsrt currently applies before it reports a gap,
    /// in packets (`pktReorderTolerance`). It moves between 0 and
    /// `SRTO_LOSSMAXTTL` as libsrt sees reordered packets.
    pub reorder_tolerance: u64,
    /// Packets that arrived after their sequence number was already
    /// acknowledged or delivered and were discarded (`pktRcvBelated`).
    pub belated_total: u64,
    /// libsrt's smoothed lateness of those packets behind their delivery time
    /// (`pktRcvAvgBelatedTime`), in ms; `None` while no packet was belated,
    /// because libsrt reports 0 then, which is not a measurement.
    pub belated_avg_ms: Option<f64>,
    /// Timespan of acknowledged data in the receive buffer (`msRcvBuf`).
    pub buffer_ms: u32,
    /// Missing packets in this window as a percentage of the packets expected
    /// in it; `None` when the window expected none.
    pub loss_rate_pct: Option<f64>,
    /// Packets dropped as too late in this window, same base; `None` like the
    /// loss rate.
    pub drop_rate_pct: Option<f64>,
    /// Bytes of [`Self::loss_total`]: libsrt's `byteRcvLossTotal`, header bytes
    /// included, reduced by the same share as the packets.
    pub bytes_loss: u64,
    /// Bytes libsrt discarded as too late since the publisher connected
    /// (`byteRcvDropTotal`), the estimate libsrt reports.
    pub bytes_drop: u64,
    /// libsrt's receive rate in Mbit/s (`mbpsRecvRate`) at this window close.
    pub recv_rate_mbps: f64,
    /// libsrt's estimated bandwidth in Mbit/s (`mbpsBandwidth`) at this
    /// window close.
    pub bandwidth_mbps: f64,
    /// The counters the next window starts from.
    pub totals: SrtTotals,
}

fn nonnegative_finite(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

/// `byteRcvLossTotal` scaled from libsrt's packet loss total to `loss` packets.
fn bytes_of_loss(stats: &srt::Stats, loss: u64) -> u64 {
    let raw = u64::try_from(stats.pkt_rcv_loss_total).unwrap_or(0);
    if raw == 0 {
        return 0;
    }
    let bytes = u128::from(stats.byte_rcv_loss_total) * u128::from(loss) / u128::from(raw);
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

impl SrtSample {
    /// A sample from a snapshot and the totals the window started from
    /// (`None` for the first window: it starts at connect, where libsrt's
    /// counters start too).
    #[must_use]
    pub fn from_window(stats: &srt::Stats, previous: Option<SrtTotals>) -> Self {
        let prev = previous.unwrap_or_default();
        let now = SrtTotals::after(prev, stats);
        let unique = now.recv_unique.saturating_sub(prev.recv_unique);
        let loss = now.loss.saturating_sub(prev.loss);
        let drop = now.drop.saturating_sub(prev.drop);
        let expected = unique.saturating_add(loss);
        let pct = |part: u64| (expected > 0).then_some(part as f64 * 100.0 / expected as f64);
        let n = |v: i64| u64::try_from(v).unwrap_or(0);
        Self {
            loss_total: now.loss,
            drop_total: now.drop,
            retrans_total: n(stats.pkt_rcv_retrans),
            reorder_distance: n(stats.pkt_reorder_distance),
            reorder_tolerance: n(stats.pkt_reorder_tolerance),
            belated_total: n(stats.pkt_rcv_belated),
            belated_avg_ms: (stats.pkt_rcv_belated > 0
                && stats.ms_rcv_avg_belated_time.is_finite())
            .then_some(stats.ms_rcv_avg_belated_time),
            buffer_ms: u32::try_from(stats.ms_rcv_buf.max(0)).unwrap_or(u32::MAX),
            loss_rate_pct: pct(loss),
            drop_rate_pct: pct(drop),
            bytes_loss: bytes_of_loss(stats, now.loss),
            bytes_drop: stats.byte_rcv_drop_total,
            recv_rate_mbps: nonnegative_finite(stats.mbps_recv_rate),
            bandwidth_mbps: nonnegative_finite(stats.mbps_bandwidth),
            totals: now,
        }
    }

    /// The health value of this window, see [`health`].
    #[must_use]
    pub fn health(&self) -> Option<f64> {
        health(self.loss_rate_pct, self.drop_rate_pct)
    }
}

/// The latest [`SrtSample`] of one publisher, written by its worker and read by
/// the API. It lives on the publisher's session, like [`BitrateWindow`], so a
/// replaced publisher cannot report for its successor.
///
/// Swapped as a whole, so the media worker never waits for an API thread that is
/// reading, and a reader never sees half of a sample.
#[derive(Debug, Default)]
pub struct SrtReceive {
    latest: arc_swap::ArcSwapOption<Recorded>,
}

#[derive(Debug, Clone, Copy)]
struct Recorded {
    sample: SrtSample,
    at: Instant,
    window: Duration,
}

/// A sample as the API reads it. `fresh` is false once no window has closed
/// for three window lengths (the rule [`BitrateWindow::kbps`] uses): the
/// worker closes windows only when media arrives, so a publisher that keeps
/// its connection but stops sending would otherwise report its last window's
/// rates, buffer and health forever.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SrtReading {
    pub sample: SrtSample,
    pub fresh: bool,
}

impl SrtReading {
    /// Loss rate of the last window, `None` once it is no longer current.
    #[must_use]
    pub fn loss_rate_pct(&self) -> Option<f64> {
        self.sample.loss_rate_pct.filter(|_| self.fresh)
    }

    /// Receive buffer of the last window, `None` once it is no longer current.
    #[must_use]
    pub fn buffer_ms(&self) -> Option<u32> {
        self.fresh.then_some(self.sample.buffer_ms)
    }

    /// Health of the last window, `None` once it is no longer current.
    #[must_use]
    pub fn health(&self) -> Option<f64> {
        if self.fresh {
            self.sample.health()
        } else {
            None
        }
    }
}

impl SrtReceive {
    /// Sample a snapshot against the previous one and keep the result, with
    /// the window length and the moment it closed.
    pub fn record(&self, stats: &srt::Stats, window: Duration, now: Instant) -> SrtSample {
        let previous = self.latest.load().as_ref().map(|r| r.sample.totals);
        let sample = SrtSample::from_window(stats, previous);
        self.latest.store(Some(std::sync::Arc::new(Recorded {
            sample,
            at: now,
            window,
        })));
        sample
    }

    /// The latest sample; `None` before the first window closed.
    #[must_use]
    pub fn latest(&self) -> Option<SrtSample> {
        self.latest.load().as_ref().map(|r| r.sample)
    }

    /// The latest sample and whether its window is still current at `now`.
    #[must_use]
    pub fn read(&self, now: Instant) -> Option<SrtReading> {
        self.latest.load().as_ref().map(|r| {
            let limit = r.window.max(Duration::from_secs(1)).saturating_mul(3);
            SrtReading {
                sample: r.sample,
                fresh: now.saturating_duration_since(r.at) <= limit,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_map_hands_every_publisher_of_a_stream_the_same_counters() {
        let map = CounterMap::default();
        let first = map.get_or_create(7);
        first
            .bytes
            .fetch_add(100, std::sync::atomic::Ordering::Relaxed);
        let second = map.get_or_create(7);
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(map.get(7).map(|c| c.bytes()), Some(100));
    }

    #[test]
    fn counter_map_knows_a_stream_only_after_a_publisher_arrived() {
        let map = CounterMap::default();
        assert!(map.get(3).is_none());
        let _ = map.get_or_create(9);
        let _ = map.get_or_create(3);
        let ids: Vec<i64> = map.snapshot().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![3, 9], "snapshot is ordered by stream id");
    }

    #[test]
    fn bitrate_is_the_last_window_not_the_average_since_connect() {
        let w = BitrateWindow::default();
        let start = Instant::now();
        let len = Duration::from_secs(2);
        // 60 s at 2500 kbit/s, then a window at 100 kbit/s: the average would
        // still be near 2500, the last window says 100.
        w.record(2500, len, start + Duration::from_secs(60));
        w.record(100, len, start + Duration::from_secs(62));
        assert_eq!(w.kbps(start + Duration::from_secs(63)), Some(100));
    }

    #[test]
    fn bitrate_is_unknown_until_a_window_closed() {
        let w = BitrateWindow::default();
        assert_eq!(w.kbps(Instant::now()), None);
    }

    #[test]
    fn initial_bitrate_expires_using_the_configured_session_window() {
        let w = BitrateWindow::default();
        let start = Instant::now();
        let len = Duration::from_secs(7);
        assert_eq!(w.kbps_since(start + len * 3, start, len), None);
        let expired = start + len * 3 + Duration::from_millis(1);
        assert_eq!(w.kbps_since(expired, start, len), Some(0));
        w.record(1700, len, expired);
        assert_eq!(w.kbps_since(expired, start, len), Some(1700));
        let next = BitrateWindow::default();
        assert_eq!(next.kbps_since(expired, expired, len), None);
    }

    #[test]
    fn bitrate_is_zero_when_no_window_closed_for_three_window_lengths() {
        let w = BitrateWindow::default();
        let t0 = Instant::now();
        w.record(2500, Duration::from_secs(2), t0 + Duration::from_secs(2));
        assert_eq!(w.kbps(t0 + Duration::from_secs(7)), Some(2500));
        assert_eq!(
            w.kbps(t0 + Duration::from_secs(9)),
            Some(0),
            "no media for > 6 s"
        );
    }

    #[test]
    fn a_rate_is_unknown_until_the_window_has_two_samples() {
        let mut w = RateWindow::new(Duration::from_secs(5));
        let t0 = Instant::now();
        w.push(t0, 0);
        assert_eq!(w.rate(), None);
        w.push(t0, 100);
        assert_eq!(w.rate(), None, "a single instant is not a window");
        w.push(t0 + Duration::from_secs(1), 1000);
        let r = w.rate().unwrap();
        assert!((r - 1000.0).abs() < 1e-6, "{r}");
    }

    #[test]
    fn kbps_converts_bytes_per_second() {
        let mut w = RateWindow::new(Duration::from_secs(5));
        let t0 = Instant::now();
        w.push(t0, 0);
        w.push(t0 + Duration::from_secs(2), 250_000);
        // 125000 B/s = 1000 kbit/s
        assert_eq!(w.kbps(), Some(1000));
    }

    #[test]
    fn old_samples_leave_the_window() {
        let mut w = RateWindow::new(Duration::from_secs(2));
        let t0 = Instant::now();
        w.push(t0, 0);
        w.push(t0 + Duration::from_secs(10), 100);
        // Only the newest sample remains, so no rate is known.
        assert_eq!(w.rate(), None);
    }

    #[test]
    fn sls_output_has_the_shape_noalbs_indexes() {
        let stats = StreamStats {
            schema: SCHEMA.into(),
            bitrate_kbps: Some(1700),
            throughput_kbps: Some(1800),
            pkt_loss_total: 2,
            pkt_loss_rate: Some(0.1),
            pkt_rcv_drop_total: 5,
            pkt_dropped_total: 3,
            pkt_retrans_total: 4,
            pkt_reorder_distance: 0,
            pkt_reorder_tolerance: 0,
            pkt_belated_total: 0,
            belated_avg_ms: None,
            rtt_ms: Some(41.2),
            latency_ms: 2000,
            buffer_ms: Some(120),
            uptime_s: 68,
            players: 1,
            player_drops: vec![PlayerDrops {
                id: 1,
                packets_dropped: 2,
            }],
            state: "live".into(),
            publisher_connected: true,
            links: None,
            health: Some(0.9),
        };
        let v = serde_json::to_value(to_sls(&stats)).unwrap();
        assert_eq!(v["status"], "ok");
        let p = &v["publishers"]["live"];
        assert_eq!(p["bitrate"], 1700);
        assert_eq!(p["pktRcvLoss"], 2);
        assert_eq!(
            p["pktRcvDrop"], 5,
            "SLS pktRcvDrop is libsrt's too-late drop total, not worker pool drops"
        );
        assert_eq!(p["msRcvBuf"], 120);
        assert_eq!(p["rtt"], 41.2);
        // camelCase is what the NOALBS adapter deserialises.
        assert!(p.get("bytesRcvDrop").is_some());
    }

    #[test]
    fn openirl_output_has_the_shape_noalbs_openirl_adapter_indexes() {
        let stats = StreamStats {
            schema: SCHEMA.into(),
            bitrate_kbps: Some(1700),
            throughput_kbps: Some(1800),
            pkt_loss_total: 2,
            pkt_loss_rate: Some(0.1),
            pkt_rcv_drop_total: 3,
            pkt_dropped_total: 9,
            pkt_retrans_total: 4,
            pkt_reorder_distance: 0,
            pkt_reorder_tolerance: 0,
            pkt_belated_total: 0,
            belated_avg_ms: None,
            rtt_ms: Some(41.2),
            latency_ms: 2000,
            buffer_ms: Some(120),
            uptime_s: 68,
            players: 1,
            player_drops: vec![],
            state: "live".into(),
            publisher_connected: true,
            links: Some(vec![LinkStats {
                link_id: "0a1b2c3d".into(),
                state: "active".into(),
                stale: false,
                age_ms: 12,
                uptime_s: 60,
                throughput_kbps: Some(1000),
                unique_kbps: Some(900),
                share_pct: Some(50.0),
                dup_pkts: 0,
                retrans_pkts: 3,
                jitter_ms: Some(0.4),
                owd_rel_ms: Some(0.0),
                rtt_est_ms: Some(42.0),
                rtt_est_method: Some("ackack".into()),
                ack_stride: 10,
            }]),
            health: Some(0.9),
        };
        let v = serde_json::to_value(to_openirl(&stats)).unwrap();
        assert_eq!(v["status"], "ok");
        let p = &v["publisher"];
        assert_eq!(p["bitrate"], 1700);
        assert_eq!(
            p["dropped_pkts"], 3,
            "OpenIRL dropped_pkts is libsrt's too-late drop total, not worker pool drops"
        );
        assert_eq!(p["buffer"], 120);
        assert_eq!(p["latency"], 2000);
        assert_eq!(p["peers"][0]["connection_id"], "0a1b2c3d");
        assert_eq!(p["peers"][0]["bitrate"], 900);
        assert_eq!(p["peers"][0]["throughput"], 1000);

        // Offline: no publisher object, which is what the adapter detects.
        let mut offline = stats;
        offline.publisher_connected = false;
        let v = serde_json::to_value(to_openirl(&offline)).unwrap();
        assert!(v.get("publisher").is_none());
    }

    #[test]
    fn an_offline_stream_uses_the_sls_message() {
        let stats = StreamStats {
            schema: SCHEMA.into(),
            bitrate_kbps: None,
            throughput_kbps: None,
            pkt_loss_total: 0,
            pkt_loss_rate: None,
            pkt_rcv_drop_total: 0,
            pkt_dropped_total: 0,
            pkt_retrans_total: 0,
            pkt_reorder_distance: 0,
            pkt_reorder_tolerance: 0,
            pkt_belated_total: 0,
            belated_avg_ms: None,
            rtt_ms: None,
            latency_ms: 2000,
            buffer_ms: None,
            uptime_s: 0,
            players: 0,
            player_drops: vec![],
            state: "gone".into(),
            publisher_connected: false,
            links: None,
            health: None,
        };
        let sls = to_sls(&stats);
        assert!(sls.publishers.is_empty());
        assert_eq!(sls.status, "ok");
        assert!(sls.message.is_some());
    }

    #[test]
    fn unknown_values_stay_null_not_zero() {
        let stats = StreamStats {
            schema: SCHEMA.into(),
            bitrate_kbps: None,
            throughput_kbps: None,
            pkt_loss_total: 0,
            pkt_loss_rate: None,
            pkt_rcv_drop_total: 0,
            pkt_dropped_total: 0,
            pkt_retrans_total: 0,
            pkt_reorder_distance: 0,
            pkt_reorder_tolerance: 0,
            pkt_belated_total: 0,
            belated_avg_ms: None,
            rtt_ms: None,
            latency_ms: 2000,
            buffer_ms: None,
            uptime_s: 0,
            players: 0,
            player_drops: vec![],
            state: "live".into(),
            publisher_connected: true,
            links: None,
            health: None,
        };
        let v = serde_json::to_value(&stats).unwrap();
        assert!(v["bitrate_kbps"].is_null());
        assert!(v["rtt_ms"].is_null());
        assert!(v["health"].is_null());
        // The publisher key is a publishing credential and the stream id is
        // internal: neither belongs in a stats body.
        assert!(v.get("publisher").is_none());
        assert!(v.get("stream_id").is_none());
    }

    #[test]
    fn health_is_unknown_without_a_window_and_falls_with_loss_and_drops() {
        assert_eq!(health(None, None), None);
        assert_eq!(
            health(None, Some(5.0)),
            None,
            "a drop rate alone is no window"
        );
        assert_eq!(health(Some(0.0), Some(0.0)), Some(1.0));
        let lossy = health(Some(8.0), Some(0.0)).unwrap();
        let dropping = health(Some(0.0), Some(1.0)).unwrap();
        assert!(lossy < 1.0 && dropping < 1.0);
        assert!(
            (health(Some(HEALTH_LOSS_FULL_PCT), Some(0.0)).unwrap() - 0.5).abs() < 1e-9,
            "loss alone costs at most half"
        );
        assert_eq!(health(Some(100.0), Some(100.0)), Some(0.0));
    }

    fn srt_stats(unique: i64, loss: i64, drop: i64) -> srt::Stats {
        srt::Stats {
            pkt_recv_unique_total: unique,
            pkt_rcv_loss_total: loss,
            pkt_rcv_drop_total: drop,
            byte_rcv_loss_total: 123_456,
            byte_rcv_drop_total: 7_890,
            mbps_recv_rate: 4.75,
            mbps_bandwidth: 9.5,
            pkt_rcv_retrans: loss.saturating_sub(drop),
            pkt_reorder_distance: 3,
            pkt_reorder_tolerance: 12,
            pkt_rcv_belated: 4,
            ms_rcv_avg_belated_time: 35.5,
            ms_rcv_buf: 1980,
            ..srt::Stats::default()
        }
    }

    #[test]
    fn belated_average_is_null_until_a_packet_was_belated() {
        let stats = srt::Stats {
            pkt_rcv_belated: 0,
            ms_rcv_avg_belated_time: 0.0,
            ..srt::Stats::default()
        };
        let sample = SrtSample::from_window(&stats, None);
        assert_eq!(sample.belated_total, 0);
        assert_eq!(sample.belated_avg_ms, None);
    }

    #[test]
    fn srt_sample_rates_cover_only_the_last_window() {
        let rx = SrtReceive::default();
        assert_eq!(rx.latest(), None, "nothing before the first window");
        // First window: 990 received, 10 missing, nothing dropped -> 1 % loss.
        let t0 = Instant::now();
        let w = Duration::from_secs(5);
        let first = rx.record(&srt_stats(990, 10, 0), w, t0);
        assert!((first.loss_rate_pct.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(first.drop_rate_pct, Some(0.0));
        // Second window: 1000 more received, no new loss, 0 % even though the
        // totals still carry the first window's loss.
        let second = rx.record(&srt_stats(1990, 10, 0), w, t0);
        assert_eq!(second.loss_rate_pct, Some(0.0));
        assert_eq!(second.loss_total, 10);
        assert_eq!(second.drop_total, 0);
        assert_eq!(second.retrans_total, 10);
        assert_eq!(second.reorder_distance, 3);
        assert_eq!(second.reorder_tolerance, 12);
        assert_eq!(second.belated_total, 4);
        assert_eq!(second.belated_avg_ms, Some(35.5));
        assert_eq!(second.buffer_ms, 1980);
        assert_eq!(second.bytes_loss, 123_456);
        assert_eq!(second.bytes_drop, 7_890);
        assert_eq!(second.recv_rate_mbps, 4.75);
        assert_eq!(second.bandwidth_mbps, 9.5);
        assert_eq!(second.health(), Some(1.0));
        let metrics = LegacyMetrics::from_sample(Some(second));
        assert_eq!(metrics.bytes_rcv_loss, 123_456);
        assert_eq!(metrics.bytes_rcv_drop, 7_890);
        assert_eq!(metrics.mbps_recv_rate, 4.75);
        assert_eq!(metrics.mbps_bandwidth, 9.5);
        assert_eq!(LegacyMetrics::from_sample(None), LegacyMetrics::default());
        assert_eq!(rx.latest(), Some(second));
    }

    #[test]
    fn an_srt_sample_stops_reporting_window_values_after_three_windows_without_media() {
        let rx = SrtReceive::default();
        let t0 = Instant::now();
        let w = Duration::from_secs(5);
        assert_eq!(rx.read(t0), None);
        rx.record(&srt_stats(990, 10, 0), w, t0);
        let current = rx.read(t0 + Duration::from_secs(15)).unwrap();
        assert!(current.fresh, "three window lengths is still current");
        assert_eq!(current.buffer_ms(), Some(current.sample.buffer_ms));
        assert!(current.loss_rate_pct().is_some());
        assert!(current.health().is_some());
        // A publisher that stopped sending: no window closes any more.
        let old = rx.read(t0 + Duration::from_secs(16)).unwrap();
        assert!(!old.fresh);
        assert_eq!(old.loss_rate_pct(), None);
        assert_eq!(old.buffer_ms(), None);
        assert_eq!(old.health(), None);
        // The totals since connect stay true.
        assert_eq!(old.sample.loss_total, 10);
        // The next window brings the values back.
        rx.record(&srt_stats(1990, 10, 0), w, t0 + Duration::from_secs(20));
        assert!(rx.read(t0 + Duration::from_secs(20)).unwrap().fresh);
    }

    #[test]
    fn srt_sample_rate_is_unknown_when_the_window_expected_no_packets() {
        let prev = SrtTotals::after(SrtTotals::default(), &srt_stats(500, 2, 0));
        let idle = SrtSample::from_window(&srt_stats(500, 2, 0), Some(prev));
        assert_eq!(idle.loss_rate_pct, None);
        assert_eq!(idle.drop_rate_pct, None);
        assert_eq!(idle.health(), None);
    }

    #[test]
    fn srt_sample_counts_too_late_drops_against_the_window() {
        let prev = SrtTotals::after(SrtTotals::default(), &srt_stats(1000, 0, 0));
        let s = SrtSample::from_window(&srt_stats(1990, 10, 5), Some(prev));
        assert!((s.loss_rate_pct.unwrap() - 1.0).abs() < 1e-9);
        assert!((s.drop_rate_pct.unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(s.drop_total, 5, "the cumulative too-late drop count");
        assert!(s.health().unwrap() < 1.0);
    }

    #[test]
    fn packets_that_only_arrived_out_of_order_are_not_loss() {
        // Two bonded links: libsrt saw 455 gaps, all filled by late originals.
        let reordered = srt::Stats {
            pkt_recv_unique_total: 1000,
            pkt_rcv_loss_total: 455,
            byte_rcv_loss_total: 455 * 1360,
            ..srt::Stats::default()
        };
        let s = SrtSample::from_window(&reordered, None);
        assert_eq!((s.loss_total, s.bytes_loss), (0, 0));
        assert_eq!(s.loss_rate_pct, Some(0.0));
        assert_eq!(s.health(), Some(1.0));

        // Next window, same reordering plus 20 packets really missing: 15
        // retransmitted, 5 dropped as too late.
        let lossy = srt::Stats {
            pkt_recv_unique_total: 1980,
            pkt_rcv_loss_total: 900,
            byte_rcv_loss_total: 900 * 1360,
            pkt_rcv_retrans: 15,
            pkt_rcv_drop_total: 5,
            ..srt::Stats::default()
        };
        let s = SrtSample::from_window(&lossy, Some(s.totals));
        assert_eq!((s.loss_total, s.bytes_loss), (20, 20 * 1360));
        assert!((s.loss_rate_pct.unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn a_retransmission_of_a_packet_that_arrived_anyway_is_not_loss() {
        // 50 packets lost and sent again, 30 more sent again although their
        // originals were only late.
        let stats = srt::Stats {
            pkt_recv_total: 1030,
            pkt_recv_unique_total: 1000,
            pkt_rcv_loss_total: 400,
            pkt_rcv_retrans: 80,
            ..srt::Stats::default()
        };
        assert_eq!(SrtTotals::after(SrtTotals::default(), &stats).loss, 50);
        // FEC: 100 control packets are no copies, 20 rebuilt packets never
        // came off the network.
        let fec = srt::Stats {
            pkt_recv_total: 1030 + 100 - 20,
            pkt_rcv_filter_extra_total: 100,
            pkt_rcv_filter_supply_total: 20,
            ..stats
        };
        assert_eq!(SrtTotals::after(SrtTotals::default(), &fec).loss, 50);
    }

    #[test]
    fn duplicated_originals_never_hide_a_packet_the_viewer_missed() {
        let stats = srt::Stats {
            pkt_recv_total: 2000,
            pkt_recv_unique_total: 1000,
            pkt_rcv_loss_total: 30,
            pkt_rcv_retrans: 20,
            pkt_rcv_drop_total: 4,
            ..srt::Stats::default()
        };
        assert_eq!(SrtTotals::after(SrtTotals::default(), &stats).loss, 4);
    }

    #[test]
    fn late_originals_do_not_hide_the_recovered_losses_of_later_windows() {
        // 100 originals arrived after their slots were dropped: received, but
        // never accepted.
        let late = srt::Stats {
            pkt_recv_total: 1000,
            pkt_recv_unique_total: 900,
            pkt_rcv_loss_total: 100,
            pkt_rcv_drop_total: 100,
            ..srt::Stats::default()
        };
        let first = SrtSample::from_window(&late, None);
        assert_eq!(first.loss_total, 100);
        // Then 100 packets are lost and recovered.
        let recovered = srt::Stats {
            pkt_recv_total: 2000,
            pkt_recv_unique_total: 1900,
            pkt_rcv_loss_total: 200,
            pkt_rcv_retrans: 100,
            ..late
        };
        let second = SrtSample::from_window(&recovered, Some(first.totals));
        assert_eq!(second.loss_total, 200);
        assert!(second.loss_rate_pct.unwrap() > 9.0);
    }

    #[test]
    fn the_loss_total_does_not_fall_when_a_late_original_arrives() {
        let before = srt::Stats {
            pkt_recv_total: 1000,
            pkt_recv_unique_total: 1000,
            pkt_rcv_loss_total: 10,
            pkt_rcv_retrans: 10,
            ..srt::Stats::default()
        };
        let first = SrtSample::from_window(&before, None);
        let after = srt::Stats {
            pkt_recv_total: 1502,
            pkt_recv_unique_total: 1500,
            ..before
        };
        let second = SrtSample::from_window(&after, Some(first.totals));
        assert_eq!(second.loss_total, 10);
        assert_eq!(second.loss_rate_pct, Some(0.0));
    }

    #[test]
    fn link_stats_serialise_with_a_string_id_and_stale_flag() {
        let link = LinkStats {
            link_id: "0a1b2c3d".into(),
            state: "active".into(),
            stale: false,
            age_ms: 12,
            uptime_s: 60,
            throughput_kbps: Some(1000),
            unique_kbps: Some(900),
            share_pct: Some(50.0),
            dup_pkts: 0,
            retrans_pkts: 3,
            jitter_ms: Some(0.4),
            owd_rel_ms: Some(0.0),
            rtt_est_ms: Some(42.0),
            rtt_est_method: Some("ackack".into()),
            ack_stride: 10,
        };
        let v = serde_json::to_value(&link).unwrap();
        assert_eq!(v["link_id"], "0a1b2c3d");
        assert_eq!(v["rtt_est_method"], "ackack");
        assert_eq!(v["stale"], false);
        assert_eq!(v["ack_stride"], 10);
    }

    fn legacy_fixture() -> StreamStats {
        StreamStats {
            schema: SCHEMA.into(),
            bitrate_kbps: Some(6000),
            throughput_kbps: Some(6200),
            pkt_loss_total: 5,
            pkt_loss_rate: Some(0.1),
            pkt_rcv_drop_total: 2,
            pkt_dropped_total: 9,
            pkt_retrans_total: 4,
            pkt_reorder_distance: 0,
            pkt_reorder_tolerance: 0,
            pkt_belated_total: 0,
            belated_avg_ms: None,
            rtt_ms: Some(30.5),
            latency_ms: 2000,
            buffer_ms: Some(120),
            uptime_s: 3600,
            players: 1,
            player_drops: vec![],
            state: "live".into(),
            publisher_connected: true,
            links: Some(vec![LinkStats {
                link_id: "0a1b2c3d".into(),
                state: "active".into(),
                stale: false,
                age_ms: 12,
                uptime_s: 3600,
                throughput_kbps: Some(3200),
                unique_kbps: Some(3000),
                share_pct: Some(50.0),
                dup_pkts: 0,
                retrans_pkts: 3,
                jitter_ms: Some(1.2),
                owd_rel_ms: Some(0.0),
                rtt_est_ms: Some(42.0),
                rtt_est_method: Some("keepalive".into()),
                ack_stride: 10,
            }]),
            health: Some(0.9),
        }
    }

    fn legacy_metrics_fixture() -> LegacyMetrics {
        LegacyMetrics {
            bytes_rcv_loss: 12_345,
            bytes_rcv_drop: 678,
            mbps_recv_rate: 6.2,
            mbps_bandwidth: 7.4,
        }
    }

    #[test]
    fn legacy_sls_1_5_adapter_matches_reference_fields_and_srtla_totals() {
        let mut stats = legacy_fixture();
        stats.links = None;
        let v = serde_json::to_value(to_legacy_sls_15(&stats, &legacy_metrics_fixture())).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v.as_object().unwrap().len(), 2);
        let p = &v["publisher"];
        assert_eq!(p["dropped_pkts"], 2);
        assert_eq!(p["rtt"], 30.5);
        assert_eq!(p["buffer"], 120);
        assert_eq!(p["bitrate"], 6000);
        assert_eq!(p["throughput"], 6200);
        assert_eq!(p["uptime"], 3600);
        assert_eq!(p["latency"], 2000);
        assert!(p.get("peers").is_none());
        assert!(p["rtt"].is_f64());

        stats.links = legacy_fixture().links;
        let v = serde_json::to_value(to_legacy_sls_15(&stats, &legacy_metrics_fixture())).unwrap();
        let p = &v["publisher"];
        // SRTLA overrides publisher totals with the sum of the peers.
        assert_eq!(p["bitrate"], 3000);
        assert_eq!(p["throughput"], 3200);
        assert_eq!(p["peers"][0]["connection_id"], "0a1b2c3d");
        assert_eq!(p["peers"][0]["bitrate"], 3000);
        assert_eq!(p["peers"][0]["throughput"], 3200);
        assert_eq!(p["peers"][0]["jitter"], 1.2);
        assert_eq!(p["peers"][0]["uptime"], 3600);
    }

    #[test]
    fn legacy_sls_1_5_legacy_adapter_matches_cpp_camel_case_shape() {
        let v = serde_json::to_value(to_legacy_sls_15_classic(
            &legacy_fixture(),
            &legacy_metrics_fixture(),
        ))
        .unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v.as_object().unwrap().len(), 2);
        let p = &v["publishers"]["live"];
        assert_eq!(
            p.as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "bitrate",
                "bytesRcvDrop",
                "bytesRcvLoss",
                "latency",
                "mbpsBandwidth",
                "mbpsRecvRate",
                "msRcvBuf",
                "pktRcvDrop",
                "pktRcvLoss",
                "rtt",
                "throughput",
                "uptime"
            ]
            .into_iter()
            .map(String::from)
            .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(p["pktRcvLoss"], 5);
        assert_eq!(p["pktRcvDrop"], 2);
        assert_eq!(p["bytesRcvLoss"], 12_345);
        assert_eq!(p["bytesRcvDrop"], 678);
        assert_eq!(p["bitrate"], 6000);
        assert_eq!(p["throughput"], 6200);
        assert_eq!(p["mbpsRecvRate"], 6.2);
        assert_eq!(p["mbpsBandwidth"], 7.4);
        assert_eq!(p["rtt"], 30.5);
        assert_eq!(p["msRcvBuf"], 120);
        assert_eq!(p["uptime"], 3600);
        assert_eq!(p["latency"], 2000);
        assert!(p["rtt"].is_f64());
        assert!(p["pktRcvLoss"].is_u64());
        assert!(p.get("peers").is_none());
        assert!(p.get("status").is_none());

        let mut offline = legacy_fixture();
        offline.publisher_connected = false;
        let v = serde_json::to_value(to_legacy_sls_15_classic(
            &offline,
            &legacy_metrics_fixture(),
        ))
        .unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["message"], "Publisher is currently not streaming");
        assert_eq!(v["publishers"], serde_json::json!({}));
        // The modern ?openirlstats serializer stays untouched.
        let modern = serde_json::to_value(to_openirl(&offline)).unwrap();
        assert!(modern.get("publisher").is_none());
    }

    #[test]
    fn legacy_sls_1_0_adapter_uses_requested_id_and_reference_field_set() {
        let v = serde_json::to_value(to_legacy_sls_10(
            &legacy_fixture(),
            &legacy_metrics_fixture(),
            "srt-handy/live_123456",
        ))
        .unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v.as_object().unwrap().len(), 2);
        assert_eq!(
            v["publishers"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec!["srt-handy/live_123456"]
        );
        let p = &v["publishers"]["srt-handy/live_123456"];
        assert_eq!(p.as_object().unwrap().len(), 10);
        for field in [
            "pktRcvLoss",
            "pktRcvDrop",
            "bytesRcvLoss",
            "bytesRcvDrop",
            "mbpsRecvRate",
            "rtt",
            "msRcvBuf",
            "mbpsBandwidth",
            "bitrate",
            "uptime",
        ] {
            assert!(p.get(field).is_some(), "missing {field}: {v}");
        }
        assert!(p.get("throughput").is_none());
        assert!(p.get("latency").is_none());
        assert_eq!(p["bitrate"], 6000);
        assert_eq!(p["rtt"], 30.5);
        assert_eq!(p["uptime"], 3600);
        assert_eq!(p["bytesRcvLoss"], 12_345);
        assert_eq!(p["bytesRcvDrop"], 678);
        assert_eq!(p["mbpsRecvRate"], 6.2);
        assert_eq!(p["mbpsBandwidth"], 7.4);

        let mut offline = legacy_fixture();
        offline.publisher_connected = false;
        assert_eq!(
            serde_json::to_value(to_legacy_sls_10(
                &offline,
                &legacy_metrics_fixture(),
                "srt-handy/live_123456"
            ))
            .unwrap(),
            serde_json::json!({"status": "ok", "publishers": {}})
        );
    }
}
