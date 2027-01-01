// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! Server configuration: TOML file, validation, and safe defaults.
//!
//! Every default is the safe one (`NFR-04`): the database is not created
//! implicitly, stats keys are required, and the API binds to loopback unless the
//! operator says otherwise. A configuration error is fatal at startup, never a
//! silent fallback (`NFR-03`).

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Root configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Publisher listener: SRT ingest on this address.
    pub ingest: IngestConfig,
    /// Player listener: SRT egress.
    pub egress: EgressConfig,
    /// SRTLA receiver.
    pub srtla: SrtlaConfig,
    /// HTTP API.
    pub api: ApiConfig,
    /// Database.
    pub database: DatabaseConfig,
    /// Logging and shutdown behaviour.
    pub server: ServerConfig,
    /// Bitrate and player limits applied to every stream unless overridden.
    pub limits: LimitsConfig,
    /// When wrong keys block an address.
    pub auth: AuthConfig,
    /// How much of addresses and keys is shown.
    pub privacy: PrivacyConfig,
    /// Optional compatibility with legacy publisher stream IDs.
    pub compatibility: CompatibilityConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ingest: IngestConfig::default(),
            egress: EgressConfig::default(),
            srtla: SrtlaConfig::default(),
            api: ApiConfig::default(),
            database: DatabaseConfig::default(),
            server: ServerConfig::default(),
            limits: LimitsConfig::default(),
            auth: AuthConfig::default(),
            privacy: PrivacyConfig::default(),
            compatibility: CompatibilityConfig::default(),
        }
    }
}

/// Compatibility with path-based publisher stream IDs from legacy SLS senders.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct CompatibilityConfig {
    /// Resolve stored aliases only after the regular publisher key did not match.
    /// Changing this switch takes effect after a restart; alias CRUD is immediate.
    pub legacy_publisher_aliases: bool,
    /// Opt-in, unauthenticated legacy stats routes. Disabled by default and
    /// restart-level, like the publisher alias switch.
    pub legacy_stats_mode: LegacyStatsMode,
}

/// Which legacy SLS statistics endpoint is served on `/stats/{id}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyStatsMode {
    /// Modern authenticated stats routes only.
    #[default]
    Disabled,
    /// SLS 1.5.2: `/stats/{player_id}` and `?legacy=1`.
    #[serde(rename = "legacy_sls_1_5")]
    LegacySls15,
    /// SLS 1.0.1: `/stats/{publisher_id}`.
    #[serde(rename = "legacy_sls_1_0")]
    LegacySls10,
}

impl LegacyStatsMode {
    /// Stable name used in `/api/v1/server` capabilities and docs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::LegacySls15 => "legacy_sls_1_5",
            Self::LegacySls10 => "legacy_sls_1_0",
        }
    }

    /// Whether a legacy stats endpoint is active.
    #[must_use]
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Settings that can change at runtime without rebinding a socket.
///
/// Swapped as a whole on `SIGHUP`. Everything else (listen addresses, latencies,
/// worker counts) was consumed while binding, so it cannot change under a live
/// stream; the reload reports those differences instead of pretending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApiRuntime {
    pub rate_limit: u32,
    pub rate_limit_stats: u32,
    pub trust_forwarded_for: bool,
    pub player_key_as_stats_key: bool,
}

impl ApiRuntime {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            rate_limit: config.api.rate_limit,
            rate_limit_stats: config.api.rate_limit_stats,
            trust_forwarded_for: config.api.trust_forwarded_for,
            player_key_as_stats_key: config.api.player_key_as_stats_key,
        }
    }
}

/// Publisher ingest.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct IngestConfig {
    /// Address the SRT publisher listener binds to. Port 4001 matches SLS.
    pub listen: SocketAddr,
    /// Listen backlog.
    pub backlog: i32,
    /// Negotiated receiver latency in milliseconds.
    pub latency_ms: u32,
    /// Upper bound for the negotiated receiver latency; 0 means no limit.
    /// A publisher whose negotiated latency is above it is closed after
    /// accept, matching SLS's `latency_max`.
    pub max_latency_ms: u32,
    /// Peer latency offered to senders.
    pub peer_latency_ms: u32,
    /// `SRTO_LOSSMAXTTL`: how many reordered packets SRT tolerates before NAK.
    /// BELABOX calls 10..50 a reasonable start; 30 is the default here.
    pub loss_max_ttl: i32,
    /// Target time a gap waits for reordered packets before libsrt reports it,
    /// in milliseconds. It is a target, not a deadline: the rate is sampled
    /// once per second and the packet count is rounded up to at least one. `loss_max_ttl` counts packets, so at a low packet rate
    /// the wait would grow with it; the worker lowers `SRTO_LOSSMAXTTL` of a
    /// publisher socket to the packets that arrive in this time (never above
    /// `loss_max_ttl`). 0 keeps `loss_max_ttl` fixed.
    pub loss_report_max_ms: u32,
    /// `SRTO_PAYLOADSIZE`; 1316 is seven MPEG-TS packets.
    pub payload_size: i32,
    /// Assumed maximum bitrate per publisher; sizes the buffers, limits nothing.
    pub max_bitrate_kbps: u32,
    /// Unencrypted connections are refused unless explicitly allowed.
    pub allow_unencrypted: bool,
    /// SRT passphrase for the publisher listener.
    ///
    /// It applies to every stream that has no passphrase of its own; a stream's
    /// own passphrase replaces it for that stream's publishers. The
    /// environment variable `SLS_INGEST_PASSPHRASE` overrides it, which keeps
    /// the secret out of the configuration file.
    pub passphrase: Option<String>,
    /// Peer idle timeout; 0 leaves libsrt's default.
    pub peer_idle_timeout_ms: Option<i32>,
    /// Maximum concurrent publishers.
    pub max_streams: usize,
}

impl IngestConfig {
    /// The effective passphrase, with the environment taking precedence.
    #[must_use]
    pub fn effective_passphrase(&self) -> Option<String> {
        std::env::var("SLS_INGEST_PASSPHRASE")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| self.passphrase.clone())
    }
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:4001".parse().expect("static address"),
            backlog: 128,
            latency_ms: 120,
            max_latency_ms: 0,
            peer_latency_ms: 200,
            loss_max_ttl: 30,
            loss_report_max_ms: 50,
            payload_size: 1316,
            max_bitrate_kbps: 50_000,
            allow_unencrypted: true,
            passphrase: None,
            peer_idle_timeout_ms: None,
            max_streams: 256,
        }
    }
}

/// Latency the publisher buffers are sized for when `ingest.max_latency_ms` is
/// 0 (no limit). Mobile and bonded uplinks commonly negotiate 1 to 5 s; this
/// matches the default player clamp (`egress.max_latency_ms`).
pub const UNBOUNDED_INGEST_BUFFER_LATENCY_MS: u32 = 8000;

/// Round-trip time the buffers reserve for retransmissions.
const BUFFER_RTT_MS: u32 = 200;

/// Player egress.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct EgressConfig {
    /// Address the SRT player listener binds to. Port 4000 matches SLS.
    pub listen: SocketAddr,
    pub backlog: i32,
    /// Default latency for players whose key does not request one.
    pub latency_ms: u32,
    /// Player latency is clamped into this range.
    pub min_latency_ms: u32,
    pub max_latency_ms: u32,
    /// Maximum players per stream; 0 means no limit.
    pub max_players_per_stream: usize,
    /// Maximum players across all streams; 0 means no limit.
    pub max_players_total: usize,
    /// Maximum simultaneous sessions of one player key.
    pub max_sessions_per_player_key: usize,
    /// Drop ratio over the window that disconnects a player (percent).
    pub slow_player_drop_ratio: f64,
    /// Window for the drop ratio above.
    #[serde(with = "crate::duration")]
    pub slow_player_window: Duration,
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:4000".parse().expect("static address"),
            backlog: 128,
            latency_ms: 2000,
            min_latency_ms: 120,
            max_latency_ms: 8000,
            max_players_per_stream: 0,
            max_players_total: 0,
            max_sessions_per_player_key: crate::registry::DEFAULT_SESSIONS_PER_PLAYER_KEY,
            slow_player_drop_ratio: 5.0,
            slow_player_window: Duration::from_secs(10),
        }
    }
}

/// SRTLA receiver.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SrtlaConfig {
    /// Whether SRTLA ingest is enabled at all.
    pub enabled: bool,
    /// Public UDP port for SRTLA; 5000 matches SLS deployments.
    pub listen: SocketAddr,
    /// Link and group timeouts, limits, registration rate.
    pub receiver: SrtlaReceiverConfig,
    /// Override for the internal SRT listener port; 0 picks a free one.
    pub internal_port: u16,
    /// Log per-link events.
    pub log_links: bool,
}

/// The receiver's tunables.
///
/// The wire format fixes none of these; the defaults are within the bounds the
/// protocol checklist requires (link timeout at least 4 s, pending group at least
/// 4 s).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct SrtlaReceiverConfig {
    /// Maximum links one group may have.
    pub max_links_per_group: usize,
    /// Hard bound on groups, pending and established together.
    pub max_groups: usize,
    /// Hard bound on groups one source IP may own.
    pub max_groups_per_source: usize,
    /// A link is dropped after this much silence.
    #[serde(with = "crate::duration")]
    pub link_timeout: Duration,
    /// A group created by REG1 is dropped after this long without REG2 or data.
    #[serde(with = "crate::duration")]
    pub group_timeout: Duration,
    /// REG1 packets one source IP may send at once; eight times that for REG2.
    pub reg_burst: u32,
    /// REG1 packets one source IP regains per second; eight times that for REG2.
    pub reg_per_sec: u32,
    /// Slots in each registration rate table.
    pub max_rate_sources: usize,
    /// Throttle SRTLA ACKs on links that reorder or duplicate more than their
    /// peers, from local measurements only.
    pub ack_throttle: bool,
    /// Hold back loss reports for packets that are only late, because one link
    /// of a group is slower than another.
    pub nak_hold: bool,
}

impl SrtlaReceiverConfig {
    /// Convert to the receiver crate's own configuration.
    #[must_use]
    pub fn to_receiver_config(&self) -> srtla::Config {
        srtla::Config {
            pending_group_timeout: self.group_timeout,
            link_timeout: self.link_timeout,
            max_groups: self.max_groups,
            max_groups_per_source: self.max_groups_per_source,
            max_links_per_group: self.max_links_per_group,
            registration_burst: self.reg_burst,
            registration_per_second: self.reg_per_sec,
            rate_limit_slots: self.max_rate_sources,
            ack_throttle: self.ack_throttle,
            nak_hold: self.nak_hold,
        }
    }
}

impl Default for SrtlaReceiverConfig {
    fn default() -> Self {
        let base = srtla::Config::default();
        Self {
            max_links_per_group: base.max_links_per_group,
            max_groups: base.max_groups,
            max_groups_per_source: base.max_groups_per_source,
            link_timeout: base.link_timeout,
            group_timeout: base.pending_group_timeout,
            reg_burst: base.registration_burst,
            reg_per_sec: base.registration_per_second,
            max_rate_sources: base.rate_limit_slots,
            ack_throttle: base.ack_throttle,
            nak_hold: base.nak_hold,
        }
    }
}

impl Default for SrtlaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "0.0.0.0:5000".parse().expect("static address"),
            receiver: SrtlaReceiverConfig::default(),
            internal_port: 0,
            log_links: false,
        }
    }
}

/// HTTP API.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ApiConfig {
    /// Bind address. Every interface by default, matching an SLS deployment;
    /// firewall the port or put a reverse proxy in front of it.
    pub listen: SocketAddr,
    /// Requests per minute per IP for the authenticated API.
    pub rate_limit: u32,
    /// Requests per minute per IP for the stats endpoint.
    pub rate_limit_stats: u32,
    /// Trust `X-Forwarded-For` from a reverse proxy. Off by default: a client can
    /// set the header otherwise.
    pub trust_forwarded_for: bool,
    /// Accept a player key as a stats key on `/stats?key=`. On by default, so
    /// the SLS `/stats/<player>` URLs keep working after a rewrite.
    pub player_key_as_stats_key: bool,
    /// Maximum request body.
    pub max_body_bytes: usize,
    /// Maximum open HTTP connections; 0 takes half of the process's file limit.
    pub max_connections: usize,
    /// A connection without a request is closed after this long.
    #[serde(with = "crate::duration")]
    pub idle_timeout: Duration,
    /// Time for one request, its body included.
    #[serde(with = "crate::duration")]
    pub request_timeout: Duration,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".parse().expect("static address"),
            rate_limit: 600,
            rate_limit_stats: 300,
            trust_forwarded_for: false,
            player_key_as_stats_key: true,
            max_body_bytes: 64 * 1024,
            max_connections: 0,
            idle_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(30),
        }
    }
}

/// Database.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct DatabaseConfig {
    /// Path to the SQLite file. Default matches an SLS deployment so the migration
    /// can find the existing database.
    pub path: PathBuf,
    /// Create the database when it does not exist. Off in production: a missing
    /// file is more often a mount failure than a first start.
    pub create_if_missing: bool,
    /// Import an existing SLS `streams.db` on first start.
    pub import_sls: bool,
    /// Keep an SLS `.bak-<timestamp>` before importing.
    pub backup_before_import: bool,
    /// Access log retention in days; 0 keeps them forever.
    pub access_log_retention_days: u32,
    /// File holding the admin API key, for a secret mount.
    pub admin_key_file: Option<PathBuf>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("/var/lib/sls/streams.db"),
            create_if_missing: false,
            import_sls: true,
            backup_before_import: true,
            access_log_retention_days: 30,
            admin_key_file: None,
        }
    }
}

/// Process behaviour.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    /// Seconds between SIGTERM and the forced close of SRT sockets.
    #[serde(with = "crate::duration")]
    pub shutdown_grace: Duration,
    /// SRT epoll worker threads; 0 means one per CPU, capped at 16.
    pub worker_threads: usize,
    /// Tokio worker threads for the control plane.
    pub control_threads: usize,
    /// How long a player stays connected after its publisher leaves.
    #[serde(with = "crate::duration")]
    pub publisher_exit_delay: Duration,
    /// Streams without a publisher are forgotten after this long.
    #[serde(with = "crate::duration")]
    pub idle_streams_timeout: Duration,
    /// Webhook queue capacity.
    pub webhook_queue: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            shutdown_grace: Duration::from_secs(10),
            worker_threads: 0,
            control_threads: 2,
            publisher_exit_delay: Duration::from_secs(60),
            idle_streams_timeout: Duration::from_secs(60),
            webhook_queue: 10_000,
        }
    }
}

/// When wrong keys block an address, and which valid keys still work there.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// Different wrong keys from one address within `ban_window` that block it;
    /// 0 never blocks.
    pub ban_after_wrong_keys: usize,
    /// Window in which wrong keys are counted.
    #[serde(with = "crate::duration")]
    pub ban_window: Duration,
    /// How long a block lasts.
    #[serde(with = "crate::duration")]
    pub ban_duration: Duration,
    /// Characters after a prefix such as `live_` from which a valid key works
    /// during a block; 0 lets every valid key through.
    pub long_key_length: usize,
    /// How long a shorter key keeps working during a block from a network where it
    /// was used.
    #[serde(with = "crate::duration")]
    pub remember_network: Duration,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            ban_after_wrong_keys: 10,
            ban_window: Duration::from_secs(10 * 60),
            ban_duration: Duration::from_secs(60),
            long_key_length: 12,
            remember_network: Duration::from_secs(30 * 24 * 60 * 60),
        }
    }
}

/// How much of client addresses and stream keys the server shows.
///
/// Reloadable. Only for output: authentication, bans, rate limits and the
/// takeover check always use the full values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct PrivacyConfig {
    /// Client addresses in the API, the log and the stored access log.
    pub ip_addresses: IpDisplay,
    /// Publisher and player keys for `read` API keys and in webhooks. `write` and
    /// `admin` keys always see them in full, the log never does.
    pub keys: KeyDisplay,
}

/// How a publisher or player key is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyDisplay {
    /// `live_abcd…`
    #[default]
    Masked,
    /// The whole key. Whoever reads it can publish or play.
    Full,
}

/// How much of a client IP address is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IpDisplay {
    /// `100.100.100.6`
    #[default]
    Full,
    /// `100.100.100.0`; an IPv6 address keeps its first 48 bits.
    HideLast,
    /// `100.100.0.0`; an IPv6 address keeps its first 32 bits.
    HideLastTwo,
}

impl IpDisplay {
    /// The address to show for `ip`.
    #[must_use]
    pub fn apply(self, ip: IpAddr) -> IpAddr {
        let (v4_bits, v6_bits) = match self {
            Self::Full => return ip,
            Self::HideLast => (24, 48),
            Self::HideLastTwo => (16, 32),
        };
        // An IPv4 client of a dual-stack listener arrives as `::ffff:a.b.c.d`,
        // where the first 48 bits say nothing.
        match ip.to_canonical() {
            IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from_bits(
                v4.to_bits() & (u32::MAX << (32 - v4_bits)),
            )),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(
                v6.to_bits() & (u128::MAX << (128 - v6_bits)),
            )),
        }
    }
}

/// Defaults for per-stream limits.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    /// Maximum publisher bitrate; 0 disables the check.
    pub max_bitrate_kbps: u32,
    /// Window over which the bitrate is measured.
    #[serde(with = "crate::duration")]
    pub bitrate_window: Duration,
    /// What to do when the limit is exceeded.
    pub bitrate_action: BitrateAction,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_bitrate_kbps: 0,
            bitrate_window: Duration::from_secs(5),
            bitrate_action: BitrateAction::Warn,
        }
    }
}

/// Reaction to a bitrate limit violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BitrateAction {
    Warn,
    Disconnect,
}

/// A configuration problem.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    /// Load and validate a configuration file.
    ///
    /// # Errors
    /// Fails when the file is unreadable, is not valid TOML, or violates a rule.
    pub fn load(path: &std::path::Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let cfg: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Reject combinations that cannot work or would weaken a requirement.
    ///
    /// # Errors
    /// Returns the first violation with a message naming the offending value.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // The protocol checklist lower bounds: a receiver must not drop a link or
        // a pending group before 4 s. A shorter value would be a protocol violation
        // that only shows up as mysteriously dying streams.
        let receiver = &self.srtla.receiver;
        if receiver.link_timeout < Duration::from_secs(4) {
            return Err(ConfigError::Invalid(
                "srtla.receiver.link_timeout must be at least 4s".into(),
            ));
        }
        if receiver.group_timeout < Duration::from_secs(4) {
            return Err(ConfigError::Invalid(
                "srtla.receiver.group_timeout must be at least 4s".into(),
            ));
        }
        if receiver.max_links_per_group == 0
            || receiver.max_groups == 0
            || receiver.max_groups_per_source == 0
        {
            return Err(ConfigError::Invalid(
                "srtla.receiver.max_links_per_group, max_groups and max_groups_per_source must be > 0"
                    .into(),
            ));
        }
        // A zero rate never refills its bucket, so every registration after the
        // first burst is refused: a configuration that looks valid and kills streams.
        if receiver.reg_per_sec == 0 || receiver.reg_burst == 0 {
            return Err(ConfigError::Invalid(
                "srtla.receiver.reg_burst and reg_per_sec must be > 0".into(),
            ));
        }

        if self.ingest.listen.port() != 0 && self.egress.listen == self.ingest.listen {
            return Err(ConfigError::Invalid(
                "ingest.listen and egress.listen are the same address".into(),
            ));
        }
        if self.srtla.enabled
            && self.ingest.listen.port() != 0
            && self.srtla.listen == self.ingest.listen
        {
            return Err(ConfigError::Invalid(
                "srtla.listen collides with ingest.listen".into(),
            ));
        }
        if self.ingest.max_streams == 0 {
            return Err(ConfigError::Invalid(
                "ingest.max_streams must be > 0".into(),
            ));
        }
        // The listener's own latency is the floor of every negotiation, so a
        // maximum below it would reject every publisher.
        if self.ingest.max_latency_ms != 0 && self.ingest.max_latency_ms < self.ingest.latency_ms {
            return Err(ConfigError::Invalid(
                "ingest.max_latency_ms is below ingest.latency_ms".into(),
            ));
        }
        // libsrt refuses a passphrase shorter than 10 or longer than 79 bytes, and
        // the failure would only surface at the handshake. Reject it at startup.
        if let Some(pass) = self.ingest.effective_passphrase()
            && !(10..=79).contains(&pass.len())
        {
            return Err(ConfigError::Invalid(
                "ingest.passphrase must be 10..79 bytes (libsrt's limit)".into(),
            ));
        }
        if self.egress.max_sessions_per_player_key == 0 {
            return Err(ConfigError::Invalid(
                "egress.max_sessions_per_player_key must be > 0".into(),
            ));
        }
        if self.egress.min_latency_ms > self.egress.max_latency_ms {
            return Err(ConfigError::Invalid(
                "egress.min_latency_ms is above egress.max_latency_ms".into(),
            ));
        }
        if !(0.0..=100.0).contains(&self.egress.slow_player_drop_ratio) {
            return Err(ConfigError::Invalid(
                "egress.slow_player_drop_ratio must be 0..=100".into(),
            ));
        }
        if self.ingest.loss_max_ttl < 0 {
            return Err(ConfigError::Invalid(
                "ingest.loss_max_ttl must not be negative".into(),
            ));
        }
        if self.database.path.as_os_str().is_empty() {
            return Err(ConfigError::Invalid("database.path must be set".into()));
        }
        // Both bound the wrong keys kept per address: after the threshold each
        // further one costs a block.
        const BAN: std::ops::RangeInclusive<Duration> =
            Duration::from_secs(1)..=Duration::from_secs(24 * 60 * 60);
        if !BAN.contains(&self.auth.ban_window) || !BAN.contains(&self.auth.ban_duration) {
            return Err(ConfigError::Invalid(
                "auth.ban_window and auth.ban_duration must be 1s..=24h".into(),
            ));
        }
        if self.auth.ban_after_wrong_keys > 1000 {
            return Err(ConfigError::Invalid(
                "auth.ban_after_wrong_keys must be at most 1000".into(),
            ));
        }
        if self.api.idle_timeout < Duration::from_secs(1)
            || self.api.request_timeout < Duration::from_secs(1)
        {
            return Err(ConfigError::Invalid(
                "api.idle_timeout and api.request_timeout must be at least 1s".into(),
            ));
        }
        if self.server.worker_threads > 64 {
            return Err(ConfigError::Invalid(
                "server.worker_threads above 64 is not useful".into(),
            ));
        }
        if self.server.control_threads == 0 {
            return Err(ConfigError::Invalid(
                "server.control_threads must be > 0".into(),
            ));
        }
        if self.server.shutdown_grace > Duration::from_secs(120) {
            return Err(ConfigError::Invalid(
                "server.shutdown_grace above 120 s risks a container kill".into(),
            ));
        }
        Ok(())
    }

    /// Whether a publisher needs a passphrase of its stream: unencrypted ingest is
    /// off and the listener has no passphrase that covers every stream.
    #[must_use]
    pub fn stream_passphrase_required(&self) -> bool {
        !self.ingest.allow_unencrypted && self.ingest.effective_passphrase().is_none()
    }

    /// Effective SRT options for the publisher listener.
    #[must_use]
    pub fn ingest_options(&self) -> srt::LiveOptions {
        srt::LiveOptions {
            latency_ms: self.ingest.latency_ms,
            peer_latency_ms: self.ingest.peer_latency_ms,
            loss_max_ttl: self.ingest.loss_max_ttl,
            payload_size: self.ingest.payload_size,
            max_bitrate_kbps: self.ingest.max_bitrate_kbps,
            passphrase: self.ingest.effective_passphrase(),
            pbkeylen: 32,
            enforced_encryption: !self.ingest.allow_unencrypted,
            peer_idle_timeout_ms: self.ingest.peer_idle_timeout_ms,
            buffers: srt::BufferPlan::compute(
                self.ingest.max_bitrate_kbps,
                self.ingest_buffer_latency_ms(),
                BUFFER_RTT_MS,
            ),
        }
    }

    /// The latency the publisher receive buffers are sized for.
    ///
    /// The negotiated latency is the larger of `ingest.latency_ms` and the
    /// sender's own latency, and libsrt allocates the receive buffer during the
    /// handshake from the listener's options. So the buffer must fit the
    /// highest latency a publisher may negotiate, not the configured minimum:
    /// `ingest.max_latency_ms`, or [`UNBOUNDED_INGEST_BUFFER_LATENCY_MS`] when
    /// that is 0.
    #[must_use]
    pub fn ingest_buffer_latency_ms(&self) -> u32 {
        let ceiling = if self.ingest.max_latency_ms > 0 {
            self.ingest.max_latency_ms
        } else {
            UNBOUNDED_INGEST_BUFFER_LATENCY_MS
        };
        ceiling.max(self.ingest.latency_ms)
    }

    /// Effective SRT options for the internal SRTLA listener.
    ///
    /// The listener's `SRTO_LOSSMAXTTL` is inherited by every accepted socket
    /// before the worker's time-target adaptation runs, so it carries the same
    /// floor a bonded publisher needs (`SRTLA_MIN_LOSS_MAX_TTL`). With
    /// `loss_report_max_ms = 0` or `loss_max_ttl = 0` the configured fixed
    /// packet count is kept.
    #[must_use]
    pub fn srtla_ingest_options(&self) -> srt::LiveOptions {
        let mut opts = self.ingest_options();
        let budget = Duration::from_millis(u64::from(self.ingest.loss_report_max_ms));
        opts.loss_max_ttl = crate::loss_ttl::srtla_policy(opts.loss_max_ttl, budget).0;
        opts
    }

    /// Effective SRT options for the player listener.
    ///
    /// The same as [`Config::ingest_options`], with the send buffers sized for
    /// the longest latency a player may use (`egress.max_latency_ms`) and the
    /// latency set to `egress.latency_ms`: libsrt refuses to change it on an
    /// accepted socket, so the listener's value is the floor every player
    /// inherits.
    #[must_use]
    pub fn egress_options(&self) -> srt::LiveOptions {
        srt::LiveOptions {
            latency_ms: self.egress.latency_ms,
            buffers: srt::BufferPlan::compute(
                self.ingest.max_bitrate_kbps,
                self.egress.max_latency_ms.max(self.egress.latency_ms),
                BUFFER_RTT_MS,
            ),
            ..self.ingest_options()
        }
    }

    /// Number of SRT worker threads actually used.
    #[must_use]
    pub fn worker_count(&self) -> usize {
        if self.server.worker_threads > 0 {
            return self.server.worker_threads.min(64);
        }
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        cpus.clamp(1, 16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::default()
            .validate()
            .expect("defaults must be usable");
    }

    #[test]
    fn irl_timing_defaults_are_consistent() {
        for cfg in [Config::default(), toml::from_str::<Config>("").unwrap()] {
            assert_eq!(cfg.ingest.latency_ms, 120);
            assert_eq!(cfg.server.publisher_exit_delay, Duration::from_secs(60));
            assert_eq!(cfg.server.idle_streams_timeout, Duration::from_secs(60));
        }
    }

    #[test]
    fn ban_and_timeout_values_are_validated() {
        let check = |text: &str| toml::from_str::<Config>(text).unwrap().validate();
        assert!(check("[auth]\nban_after_wrong_keys = 0\nban_window = \"5m\"\n").is_ok());
        for bad in [
            "[auth]\nban_window = \"0s\"\n",
            "[auth]\nban_duration = \"25h\"\n",
            "[auth]\nban_after_wrong_keys = 1001\n",
            "[api]\nidle_timeout = \"0s\"\n",
            "[api]\nrequest_timeout = \"500ms\"\n",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn privacy_defaults_and_values() {
        let default = toml::from_str::<Config>("").unwrap().privacy;
        assert_eq!(default.ip_addresses, IpDisplay::Full);
        assert_eq!(default.keys, KeyDisplay::Masked);
        let set = "[privacy]\nip_addresses = \"hide_last_two\"\nkeys = \"full\"\n";
        let set = toml::from_str::<Config>(set).unwrap().privacy;
        assert_eq!(set.ip_addresses, IpDisplay::HideLastTwo);
        assert_eq!(set.keys, KeyDisplay::Full);
        assert!(toml::from_str::<Config>("[privacy]\nip_addresses = \"none\"\n").is_err());
    }

    #[test]
    fn a_shown_address_loses_its_last_parts() {
        for (ip, last, last_two) in [
            ("100.100.100.6", "100.100.100.0", "100.100.0.0"),
            ("::ffff:100.100.100.6", "100.100.100.0", "100.100.0.0"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1::", "2001:db8::"),
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(IpDisplay::Full.apply(ip), ip);
            assert_eq!(IpDisplay::HideLast.apply(ip).to_string(), last);
            assert_eq!(IpDisplay::HideLastTwo.apply(ip).to_string(), last_two);
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = toml::from_str::<Config>("[api]\nnot_a_key = 1\n").unwrap_err();
        assert!(err.to_string().contains("not_a_key"), "{err}");
    }

    #[test]
    fn legacy_publisher_aliases_are_disabled_unless_explicitly_enabled() {
        let disabled = toml::from_str::<Config>("").unwrap();
        assert!(!disabled.compatibility.legacy_publisher_aliases);
        let enabled =
            toml::from_str::<Config>("[compatibility]\nlegacy_publisher_aliases = true\n").unwrap();
        assert!(enabled.compatibility.legacy_publisher_aliases);
        let roundtrip = toml::from_str::<Config>(&toml::to_string(&enabled).unwrap()).unwrap();
        assert!(roundtrip.compatibility.legacy_publisher_aliases);
    }

    #[test]
    fn legacy_stats_mode_defaults_to_disabled_and_parses_only_supported_modes() {
        let default = toml::from_str::<Config>("").unwrap();
        assert_eq!(
            default.compatibility.legacy_stats_mode,
            LegacyStatsMode::Disabled
        );
        for (text, mode) in [
            ("disabled", LegacyStatsMode::Disabled),
            ("legacy_sls_1_5", LegacyStatsMode::LegacySls15),
            ("legacy_sls_1_0", LegacyStatsMode::LegacySls10),
        ] {
            let parsed = toml::from_str::<Config>(&format!(
                "[compatibility]\nlegacy_stats_mode = \"{text}\"\n"
            ))
            .unwrap();
            assert_eq!(parsed.compatibility.legacy_stats_mode, mode);
            let roundtrip = toml::from_str::<Config>(&toml::to_string(&parsed).unwrap()).unwrap();
            assert_eq!(roundtrip.compatibility.legacy_stats_mode, mode);
        }
        assert_eq!(LegacyStatsMode::default().as_str(), "disabled");
        assert_eq!(LegacyStatsMode::LegacySls15.as_str(), "legacy_sls_1_5");
        assert_eq!(LegacyStatsMode::LegacySls10.as_str(), "legacy_sls_1_0");
        assert!(!LegacyStatsMode::Disabled.is_enabled());
        assert!(LegacyStatsMode::LegacySls15.is_enabled());
        assert!(
            toml::from_str::<Config>("[compatibility]\nlegacy_stats_mode = \"unknown\"\n").is_err()
        );
    }

    #[test]
    fn legacy_publisher_aliases_and_stats_modes_can_be_set_independently() {
        let config = toml::from_str::<Config>(
            "[compatibility]\nlegacy_publisher_aliases = false\nlegacy_stats_mode = \"legacy_sls_1_5\"\n",
        )
        .unwrap();
        assert!(!config.compatibility.legacy_publisher_aliases);
        assert_eq!(
            config.compatibility.legacy_stats_mode,
            LegacyStatsMode::LegacySls15
        );
        let old =
            toml::from_str::<Config>("[compatibility]\nlegacy_publisher_aliases = true\n").unwrap();
        assert_eq!(
            old.compatibility.legacy_stats_mode,
            LegacyStatsMode::Disabled
        );
    }

    #[test]
    fn a_port_collision_is_refused() {
        let mut cfg = Config::default();
        cfg.srtla.listen = cfg.ingest.listen;
        assert!(cfg.validate().is_err());
        let mut cfg = Config::default();
        cfg.ingest.listen = "127.0.0.1:4001".parse().unwrap();
        cfg.egress.listen = cfg.ingest.listen;
        assert!(
            cfg.validate().is_err(),
            "equal explicit listeners are a clash"
        );
    }

    #[test]
    fn equal_ephemeral_listeners_are_not_a_collision() {
        let mut cfg = Config::default();
        cfg.ingest.listen = "127.0.0.1:0".parse().unwrap();
        cfg.egress.listen = cfg.ingest.listen;
        cfg.srtla.listen = cfg.ingest.listen;
        cfg.validate()
            .expect("port 0 is assigned a distinct port by the OS per listener");
    }

    #[test]
    fn the_srtla_limits_are_validated_through_the_server_config() {
        let mut cfg = Config::default();
        cfg.srtla.receiver.reg_per_sec = 0;
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("srtla.receiver"), "{err}");
        let mut cfg = Config::default();
        cfg.srtla.receiver.max_groups_per_source = 0;
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("max_groups_per_source"), "{err}");
    }

    #[test]
    fn a_negative_loss_max_ttl_is_refused() {
        let mut cfg = Config::default();
        cfg.ingest.loss_max_ttl = -1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn a_publisher_latency_maximum_below_the_listener_latency_is_refused() {
        let mut cfg = Config::default();
        cfg.ingest.latency_ms = 2000;
        cfg.ingest.max_latency_ms = 1500;
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("ingest.max_latency_ms"), "{err}");
    }

    #[test]
    fn zero_or_equal_publisher_latency_maximum_is_valid() {
        let mut cfg = Config::default();
        cfg.ingest.latency_ms = 2000;
        cfg.ingest.max_latency_ms = 0;
        cfg.validate().expect("0 means no limit");
        cfg.ingest.max_latency_ms = 2000;
        cfg.validate()
            .expect("equal to the listener latency is the floor");
    }

    #[test]
    fn buffer_plan_scales_with_the_configured_bitrate() {
        let mut cfg = Config::default();
        cfg.ingest.max_bitrate_kbps = 40_000;
        let plan = cfg.ingest_options().buffers;
        let low = {
            cfg.ingest.max_bitrate_kbps = 5_000;
            cfg.ingest_options().buffers
        };
        assert!(plan.flight_window > low.flight_window);
    }

    #[test]
    fn ingest_buffers_fit_the_highest_negotiable_latency() {
        // The old plan sized for `latency_ms` alone: 120 ms + 2 x 200 ms RTT at
        // 20 Mbit/s gave 1234 packets, which overflowed at a negotiated 1.3 s.
        let mut cfg = Config::default();
        assert_eq!(
            cfg.ingest_buffer_latency_ms(),
            UNBOUNDED_INGEST_BUFFER_LATENCY_MS
        );
        let unbounded = cfg.ingest_options().buffers;
        assert_eq!(
            unbounded.sized_for_latency_ms,
            UNBOUNDED_INGEST_BUFFER_LATENCY_MS
        );
        assert!(unbounded.flight_window > 1234 * 5, "{unbounded:?}");

        cfg.ingest.max_latency_ms = 3000;
        assert_eq!(cfg.ingest_buffer_latency_ms(), 3000);
        let bounded = cfg.ingest_options().buffers;
        // (3000 + 400) ms at 6.25 MB/s with 25 % headroom, in 1316-byte packets.
        assert!(
            (20_180..=20_190).contains(&bounded.flight_window),
            "{bounded:?}"
        );

        cfg.ingest.latency_ms = 4000;
        cfg.ingest.max_latency_ms = 0;
        assert_eq!(
            cfg.ingest_buffer_latency_ms(),
            UNBOUNDED_INGEST_BUFFER_LATENCY_MS
        );
        cfg.ingest.latency_ms = 9000;
        assert_eq!(
            cfg.ingest_buffer_latency_ms(),
            9000,
            "never below the minimum"
        );
    }

    #[test]
    fn srtla_listener_gets_the_bonded_loss_ttl_floor_not_plain_srt() {
        let mut cfg = Config::default();
        assert_eq!(cfg.ingest_options().loss_max_ttl, 30);
        assert_eq!(
            cfg.srtla_ingest_options().loss_max_ttl,
            crate::loss_ttl::SRTLA_MIN_LOSS_MAX_TTL
        );
        // The option is applied to a real libsrt listener before bind.
        let listener = srt::Listener::builder().unwrap();
        cfg.srtla_ingest_options()
            .apply_listener(listener.socket())
            .unwrap();
        assert_eq!(
            listener
                .socket()
                .get_int(srt::ffi::SRTO_LOSSMAXTTL)
                .unwrap(),
            crate::loss_ttl::SRTLA_MIN_LOSS_MAX_TTL
        );
        // A fixed TTL is an explicit operator choice and stays as configured.
        cfg.ingest.loss_report_max_ms = 0;
        cfg.ingest.loss_max_ttl = 200;
        assert_eq!(cfg.ingest_options().loss_max_ttl, 200);
        assert_eq!(cfg.srtla_ingest_options().loss_max_ttl, 200);
    }

    #[test]
    fn egress_buffers_fit_the_player_latency_clamp() {
        let mut cfg = Config::default();
        cfg.ingest.max_latency_ms = 1000;
        let egress = cfg.egress_options();
        assert_eq!(
            egress.buffers.sized_for_latency_ms,
            cfg.egress.max_latency_ms
        );
        assert_eq!(
            egress.latency_ms, cfg.egress.latency_ms,
            "the player listener carries the player latency, not the ingest one"
        );
    }

    #[test]
    fn worker_count_is_bounded() {
        let mut cfg = Config::default();
        cfg.server.worker_threads = 0;
        assert!((1..=16).contains(&cfg.worker_count()));
        cfg.server.worker_threads = 100;
        cfg.validate().unwrap_err();
    }

    #[test]
    fn roundtrip_through_toml_keeps_values() {
        let cfg = Config::default();
        let text = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.ingest.listen, cfg.ingest.listen);
        assert_eq!(back.server.shutdown_grace, cfg.server.shutdown_grace);
    }
}
