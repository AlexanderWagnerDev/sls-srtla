// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! HTTP API: `/api/v1`, the `/stats` route, health and metrics.
//!
//! Two shapes live here on purpose (`DATABASE-AUTH-API.md` §3):
//!
//! * `/api/v1/...` is the server's own REST API, bearer-authenticated, with
//!   RFC 9457 problem responses.
//! * `/stats?key=<stats_key>` answers in this server's own `stats.v1` by default,
//!   or in the SLS (`&slsstats`) and OpenIRL (`&openirlstats`) shapes NOALBS reads.
//!   It answers 404 for anything but a valid key, because a 401 would confirm
//!   that a publisher exists.
//!
//! Everything is built from `axum` extractors; no handler touches the database
//! directly except through the store's methods, which serialise writes.

use crate::audit::AccessRow;
use crate::config::LegacyStatsMode;
use crate::db::{Permissions, PlayerKey, StreamDef};
use crate::registry::StreamState;
use crate::runtime::Shared;
use crate::stats::{self, SCHEMA};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

/// Shared handler state.
#[derive(Clone, Debug)]
pub struct ApiState {
    pub shared: Arc<Shared>,
    /// Per-IP request buckets, see [`RateLimiter`].
    pub limiter: Arc<RateLimiter>,
}

/// Token buckets for the HTTP API, one per client address and endpoint class.
///
/// This is what `api.rate_limit` and `api.rate_limit_stats` configure. Without it
/// those keys were documentation only. Refilling is lazy: a bucket is computed from
/// the time elapsed since its last request, so there is no timer thread.
#[derive(Debug)]
pub struct RateLimiter {
    /// Per-IP buckets. The limits themselves live in `Shared::api_runtime`, so a
    /// `SIGHUP` changes them without rebuilding the router.
    entries: parking_lot::Mutex<std::collections::HashMap<IpAddr, Entry>>,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    api: Bucket,
    stats: Bucket,
}

/// One endpoint class's bucket. Each class refills from its own last update,
/// so a request on `/stats` cannot consume the elapsed time of `/api/v1`.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: Option<f64>,
    updated: Instant,
}

impl Bucket {
    fn new(now: Instant) -> Self {
        Self {
            tokens: None,
            updated: now,
        }
    }

    fn allow(&mut self, capacity: f64, per_second: f64, now: Instant) -> bool {
        let tokens = match self.tokens {
            Some(tokens) => (tokens
                + now.saturating_duration_since(self.updated).as_secs_f64() * per_second)
                .min(capacity),
            None => capacity,
        };
        self.updated = now;
        if tokens >= 1.0 {
            self.tokens = Some(tokens - 1.0);
            true
        } else {
            self.tokens = Some(tokens);
            false
        }
    }
}

impl RateLimiter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Take one token for `ip` at `per_minute`. Returns `false` when empty.
    ///
    /// `per_minute == 0` disables the limit. The limit is passed in, not stored, so
    /// a `SIGHUP` takes effect immediately.
    fn allow(&self, ip: IpAddr, class: Class, per_minute: u32, now: Instant) -> bool {
        if per_minute == 0 {
            return true;
        }
        let capacity = f64::from(per_minute);
        let per_second = capacity / 60.0;
        let mut entries = self.entries.lock();
        // Bound the table: a flood from many addresses must not grow it without
        // limit. Evicting everything is safe, it only refills the buckets.
        if entries.len() > 65_536 {
            entries.clear();
        }
        let entry = entries.entry(ip).or_insert(Entry {
            api: Bucket::new(now),
            stats: Bucket::new(now),
        });
        let bucket = match class {
            Class::Api => &mut entry.api,
            Class::Stats => &mut entry.stats,
        };
        bucket.allow(capacity, per_second, now)
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

/// Which rate limit applies to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Api,
    Stats,
}

impl Class {
    fn of_path(path: &str) -> Option<Self> {
        // `/healthz`, `/readyz` and `/metrics` are unauthenticated and cheap; they
        // are left alone so a monitoring scrape cannot be throttled by user traffic.
        if path.starts_with("/stats") {
            Some(Self::Stats)
        } else if path.starts_with("/api/") {
            Some(Self::Api)
        } else {
            None
        }
    }
}

impl ApiState {
    /// Client IP, honouring `X-Forwarded-For` only when configured.
    ///
    /// The rightmost entry is the address the trusted proxy appended. Anything
    /// left of it is whatever the client sent, so using the first entry would
    /// let a client pick its own bucket (and its own brute-force counter). The
    /// proxy may append its address as a header line of its own, so the last line
    /// counts.
    fn client_ip(&self, conn: &SocketAddr, headers: &HeaderMap) -> IpAddr {
        if self.shared.api_runtime.load().trust_forwarded_for
            && let Some(v) = headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()
                .and_then(|v| v.to_str().ok())
            && let Some(appended) = v.rsplit(',').next()
            && let Ok(ip) = appended.trim().parse()
        {
            return ip;
        }
        conn.ip()
    }
}

/// Build the router.
#[must_use]
pub fn router(shared: Arc<Shared>) -> Router {
    let request_timeout = shared.config.api.request_timeout;
    let limiter = Arc::new(RateLimiter::new());
    let state = ApiState { shared, limiter };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/stats", get(sls_stats))
        .route("/stats/{*publisher}", get(sls_stats_for))
        .route("/api/v1/server", get(server_info))
        .route("/api/v1/streams", get(list_streams).post(create_stream))
        .route("/api/v1/publisher-aliases", get(list_all_publisher_aliases))
        .route(
            "/api/v1/streams/{id}",
            get(get_stream).patch(patch_stream).delete(delete_stream),
        )
        .route(
            "/api/v1/streams/{id}/publisher-aliases",
            get(list_publisher_aliases).post(create_publisher_alias),
        )
        .route(
            "/api/v1/streams/{id}/publisher-aliases/{alias_id}",
            delete(delete_publisher_alias),
        )
        .route("/api/v1/streams/{id}/players", post(add_players))
        .route(
            "/api/v1/streams/{id}/players/{player}",
            put(put_player).delete(delete_player),
        )
        .route(
            "/api/v1/streams/{id}/players/{player}/rotate-stats-key",
            post(rotate_player_stats_key),
        )
        .route(
            "/api/v1/streams/{id}/rotate-stats-key",
            post(rotate_stats_key),
        )
        .route("/api/v1/sessions", get(list_sessions))
        .route("/api/v1/sessions/{id}", get(get_session))
        .route("/api/v1/sessions/{id}/kick", post(kick_session))
        .route(
            "/api/v1/sessions/{id}/players/{player}/kick",
            post(kick_player),
        )
        .route("/api/v1/stats", get(all_stats))
        .route("/api/v1/stats/{publisher}", get(stats_for))
        .route("/api/v1/api-keys", get(list_api_keys).post(create_api_key))
        .route("/api/v1/api-keys/{id}", delete(delete_api_key))
        .route("/api/v1/webhooks", get(list_webhooks).post(create_webhook))
        .route("/api/v1/webhooks/{id}", delete(delete_webhook))
        // Inside the rate limit: an over-limit request costs no token hash and no
        // access-log row. The rate limit sits inside the legacy CORS layer so a
        // browser can still read a 429.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            record_access,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            rate_limit,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            legacy_stats_cors,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            state.shared.config.api.max_body_bytes,
        ))
        // A client that never finishes its body must not hold its connection.
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .with_state(state)
}

/// Let any web page read the opt-in legacy stats routes, as SLS did by default.
///
/// Browser overlays fetch those URLs from another origin. Only the legacy
/// routes get the headers: a request with a modern selector, every other route
/// and a server with `legacy_stats_mode = "disabled"` stay without them.
async fn legacy_stats_cors(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mode = state.shared.config.compatibility.legacy_stats_mode;
    let legacy = mode.is_enabled()
        && request.uri().path().starts_with("/stats/")
        && Query::<StatsQuery>::try_from_uri(request.uri())
            .is_ok_and(|query| !query.has_modern_selector());
    if !legacy {
        return next.run(request).await;
    }
    let mut response = if request.method() == axum::http::Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    for (name, value) in [
        ("access-control-allow-origin", "*"),
        ("access-control-allow-methods", "GET, OPTIONS"),
        (
            "access-control-allow-headers",
            "Content-Type, Authorization",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Enforce `api.rate_limit` and `api.rate_limit_stats`.
///
/// Runs before the handler, so an over-limit request costs no database work.
async fn rate_limit(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    if let Some(class) = Class::of_path(path) {
        let ip = request
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            // The same client address as authentication: behind a trusted
            // proxy the forwarded one, otherwise the connection's.
            .map(|c| state.client_ip(&c.0, request.headers()));
        if let Some(ip) = ip {
            let runtime = state.shared.api_runtime.load();
            let per_minute = match class {
                Class::Api => runtime.rate_limit,
                Class::Stats => runtime.rate_limit_stats,
            };
            drop(runtime);
            if !state.limiter.allow(ip, class, per_minute, Instant::now()) {
                let mut response = Problem::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate limited",
                    "too many requests from this address",
                )
                .into_response();
                response
                    .headers_mut()
                    .insert("retry-after", axum::http::HeaderValue::from_static("1"));
                return response;
            }
        }
    }
    next.run(request).await
}

/// Write one access-log row per API request.
///
/// The authentication happens inside the handlers, so the middleware looks up
/// the bearer token's key id without side effects and queues that id with the
/// same client address authentication and rate limiting used. Queuing the row
/// never waits and never fails the request (`DB-006`): an audit table problem
/// must not take the API down.
async fn record_access(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let api_key_id =
        bearer(request.headers()).and_then(|token| state.shared.auth.api_key_id(token));
    let ip = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| state.client_ip(&c.0, request.headers()));
    let response = next.run(request).await;
    if let Some(ip) = ip {
        // Only authenticated endpoints are logged: `/healthz` and `/metrics` are
        // not part of the audit trail and would only add noise.
        if path.starts_with("/api/v1") || path.starts_with("/stats") {
            // Query strings and `/stats/{credential}` path segments are redacted.
            let mut row = AccessRow::now(
                crate::secret::redacted_url(&path).to_owned(),
                method,
                state.shared.registry.shown_ip(ip),
                response.status().as_u16(),
            );
            row.api_key_id = api_key_id;
            state.shared.store.audit().access(row);
        }
    }
    response
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// An RFC 9457 problem response.
#[derive(Debug, Serialize)]
pub struct Problem {
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub status: u16,
    pub detail: String,
}

impl Problem {
    fn new(status: StatusCode, title: &str, detail: impl Into<String>) -> Self {
        Self {
            kind: "about:blank".into(),
            title: title.into(),
            status: status.as_u16(),
            detail: detail.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid bearer token is required",
        )
    }

    fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "the token lacks the required permission",
        )
    }

    fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not found",
            format!("{what} does not exist"),
        )
    }

    fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid request", detail)
    }

    fn server(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error", detail)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, Json(self)).into_response();
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

/// Bind the API port.
///
/// TCP keepalive is set on the listener, and accepted connections inherit it. A
/// client that vanished without closing (a phone that lost its network) would
/// otherwise keep its socket and its task for as long as the server runs. The
/// probes are answered by the peer's kernel; [`crate::http::serve`] closes
/// connections that are only idle.
///
/// The accept queue is as long as the kernel allows (`net.core.somaxconn`, 4096
/// on Linux), up to 4096. `TcpListener::bind` asks for 128: when more clients than that
/// connect at once, for example after a restart, the kernel drops their
/// handshakes and they wait a second or more for the retransmission.
///
/// # Errors
/// Fails when the address cannot be bound.
pub fn bind(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    const IDLE: std::time::Duration = std::time::Duration::from_secs(60);
    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
    const BACKLOG: u32 = 4096;
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    // A restart must not wait for old connections in TIME_WAIT. Windows gives
    // the option another meaning: it would let two servers share the port.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    let listener = socket.listen(BACKLOG)?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(IDLE)
        .with_interval(INTERVAL);
    if let Err(e) = socket2::SockRef::from(&listener).set_tcp_keepalive(&keepalive) {
        tracing::warn!(error = %e, "no TCP keepalive on the HTTP API");
    }
    Ok(listener)
}

/// An authenticated caller.
#[derive(Debug, Clone, Copy)]
struct Caller {
    key_id: i64,
    /// Sees publisher and player keys in full.
    full_keys: bool,
}

impl Caller {
    /// A publisher or player key as this caller may see it. Whoever has one can
    /// publish or play, so a `read` key gets it masked unless `privacy.keys` is
    /// `full`.
    fn stream_key(&self, key: &str) -> String {
        if self.full_keys {
            key.to_owned()
        } else {
            crate::secret::redact(key)
        }
    }
}

/// Extract and verify the bearer token.
fn authenticate(
    state: &ApiState,
    conn: &SocketAddr,
    headers: &HeaderMap,
    required: Permissions,
) -> Result<Caller, Problem> {
    let ip = state.client_ip(conn, headers);
    let Some(token) = bearer(headers) else {
        return Err(Problem::unauthorized());
    };
    match state.shared.auth.api(token, ip, Instant::now()) {
        crate::auth::ApiAuth::Accepted {
            key_id,
            permissions,
            rehash,
        } => {
            // An imported SLS key matched its old SHA-256 hash: store the keyed
            // hash now, so the old form stops being accepted. Best effort; it is
            // retried on the next request if it fails.
            if let Some(hash) = rehash {
                match state.shared.store.rehash_api_key(key_id, &hash) {
                    Ok(()) => state.shared.auth.reload(state.shared.store.snapshot()),
                    Err(e) => {
                        tracing::warn!(key_id, error = %e, "could not rehash an imported API key")
                    }
                }
            }
            if !permissions.allows(required) {
                return Err(Problem::forbidden());
            }
            state.shared.store.api_key_used(key_id, Instant::now());
            Ok(Caller {
                key_id,
                full_keys: permissions.allows(Permissions::Write)
                    || state.shared.registry.shows_full_keys(),
            })
        }
        crate::auth::ApiAuth::Invalid => Err(Problem::unauthorized()),
        crate::auth::ApiAuth::Banned => Err(Problem::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many attempts",
            "too many failed authentications from this address",
        )),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Health and metrics
// ---------------------------------------------------------------------------

async fn healthz(State(state): State<ApiState>) -> Response {
    let draining = state
        .shared
        .draining
        .load(std::sync::atomic::Ordering::Relaxed);
    let body = serde_json::json!({
        "status": if draining { "draining" } else { "ok" },
        "version": crate::VERSION,
        "libsrt": srt::version().map(srt::version_string),
        "schema": SCHEMA,
        "uptime_s": state.shared.started.elapsed().as_secs(),
    });
    let code = if draining {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (code, Json(body)).into_response()
}

async fn readyz(State(state): State<ApiState>) -> Response {
    // Readiness requires the database to answer a cheap query and SRTLA to work; a
    // degraded instance must leave the rotation instead of failing requests.
    match state.shared.store.data_version() {
        Ok(_)
            if !state
                .shared
                .draining
                .load(std::sync::atomic::Ordering::Relaxed) =>
        {
            if state.shared.srtla.as_ref().is_some_and(|s| s.failed()) {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "srtla receiver unavailable",
                )
                    .into_response();
            }
            (StatusCode::OK, "ready").into_response()
        }
        Ok(_) => (StatusCode::SERVICE_UNAVAILABLE, "draining").into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("database unavailable: {e}"),
        )
            .into_response(),
    }
}

async fn metrics(State(state): State<ApiState>) -> Response {
    let body = crate::metrics::render(&state.shared);
    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        body,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// SLS-compatible stats (NOALBS fallback)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct StatsQuery {
    key: Option<String>,
    /// `&openirlstats`: answer in the OpenIRL default shape.
    openirlstats: Option<String>,
    /// `&slsstats`: answer in the SLS classic shape.
    slsstats: Option<String>,
    /// SLS 1.5.2 `?legacy=1`: answer in the classic `publishers.live` shape.
    legacy: Option<String>,
    /// Old `?reset` parameter. Deliberately ignored: public legacy requests must
    /// not mutate modern cumulative statistics.
    #[allow(dead_code)]
    reset: Option<String>,
}

impl StatsQuery {
    /// SLS format when requested; it wins if both flags are given.
    fn wants_sls(&self) -> bool {
        self.slsstats.is_some()
    }

    /// OpenIRL format when requested and SLS was not.
    fn wants_openirl(&self) -> bool {
        self.openirlstats.is_some() && !self.wants_sls()
    }

    /// Any explicit modern selector (even an empty/invalid key) keeps the modern
    /// authentication path; it never falls back to a legacy public route.
    fn has_modern_selector(&self) -> bool {
        self.key.is_some() || self.slsstats.is_some() || self.openirlstats.is_some()
    }

    /// SLS 1.5.2 only treats the exact value `1` as legacy format.
    fn wants_legacy_shape(&self) -> bool {
        self.legacy.as_deref() == Some("1")
    }
}

/// The stats body in the requested shape. Without a flag it is `stats.v1`, this
/// server's own format, so a stats client can be written against it.
fn stats_body(stats: &stats::StreamStats, query: &StatsQuery) -> Response {
    if query.wants_sls() {
        (StatusCode::OK, Json(stats::to_sls(stats))).into_response()
    } else if query.wants_openirl() {
        (StatusCode::OK, Json(stats::to_openirl(stats))).into_response()
    } else {
        (StatusCode::OK, Json(stats)).into_response()
    }
}

fn stats_error_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"status": "error"})),
    )
        .into_response()
}

#[derive(Debug, Serialize)]
struct LegacyPlayerError {
    status: &'static str,
    message: &'static str,
}

fn add_legacy_deprecation_headers(response: &mut Response) {
    response
        .headers_mut()
        .insert("deprecation", HeaderValue::from_static("true"));
    response.headers_mut().insert(
        "warning",
        HeaderValue::from_static(
            "299 - \"The legacy stats format is deprecated and will be removed in a future release. Use the default stats format.\"",
        ),
    );
}

fn legacy_15_invalid_player_response(legacy: bool) -> Response {
    let mut response = (
        StatusCode::NOT_FOUND,
        Json(LegacyPlayerError {
            status: "error",
            message: "Invalid player key",
        }),
    )
        .into_response();
    if legacy {
        add_legacy_deprecation_headers(&mut response);
    }
    response
}

fn legacy_15_response(body: impl Serialize, legacy: bool) -> Response {
    let mut response = (StatusCode::OK, Json(body)).into_response();
    if legacy {
        add_legacy_deprecation_headers(&mut response);
    }
    response
}

/// Reject unsafe ids before a legacy route resolves a credential-like path.
///
/// `id` is the path after `/stats/`, percent-decoded exactly once by the router
/// as in the original servers, so `%2F` and `/` name the same id. A `%` left
/// over means double encoding. Traversal, empty segments, backslashes, control
/// characters and whitespace never reach a lookup, however they were written.
fn legacy_id_is_safe(id: &str) -> bool {
    id.len() <= 256
        && !id.contains(['%', '\\'])
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
        && !id
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
}

fn legacy_sls_15(state: &ApiState, player_id: &str, query: &StatsQuery) -> Response {
    if !legacy_id_is_safe(player_id) {
        return legacy_15_invalid_player_response(query.wants_legacy_shape());
    }
    let shared = &state.shared;
    let snapshot = shared.auth.snapshot();
    // SLS 1.5.2 maps player keys to publishers, then falls back to a
    // directly named active publisher, by its current key or by the old id
    // stored as an alias. `player_stream` decides whether a valid mapping
    // exists even while the publisher is offline.
    let player_stream = snapshot.stream_by_player_key_indexed(player_id);
    let stream = match player_stream {
        Some(stream) => stream,
        None => match snapshot
            .stream_by_publisher_indexed(player_id)
            .or_else(|| snapshot.stream_by_legacy_publisher_alias_for_stats(player_id))
        {
            Some(stream) => stream,
            None => return legacy_15_invalid_player_response(query.wants_legacy_shape()),
        },
    };
    let (stats, legacy) = stream_snapshot(shared, stream);
    if !stats.publisher_connected && player_stream.is_none() {
        // A direct publisher id only works while the reference server has the
        // publisher in its active map; an offline one is an invalid id.
        return legacy_15_invalid_player_response(query.wants_legacy_shape());
    }
    if query.wants_legacy_shape() {
        legacy_15_response(stats::to_legacy_sls_15_classic(&stats, &legacy), true)
    } else {
        legacy_15_response(stats::to_legacy_sls_15(&stats, &legacy), false)
    }
}

fn legacy_sls_10(state: &ApiState, publisher_id: &str) -> Response {
    if !legacy_id_is_safe(publisher_id) {
        return stats_error_response();
    }
    let shared = &state.shared;
    let snapshot = shared.auth.snapshot();
    let mut stream = None;
    if crate::secret::validate_legacy_publisher_alias(publisher_id).is_ok() {
        stream = snapshot.stream_by_legacy_publisher_alias_for_stats(publisher_id);
    }
    if stream.is_none() && crate::secret::validate_stream_key(publisher_id).is_ok() {
        stream = snapshot.stream_by_publisher_indexed(publisher_id);
    }
    let Some(stream) = stream else {
        return (StatusCode::OK, Json(stats::LegacySls10Stats::empty())).into_response();
    };
    let (stats, legacy) = stream_snapshot(shared, stream);
    (
        StatusCode::OK,
        Json(stats::to_legacy_sls_10(&stats, &legacy, publisher_id)),
    )
        .into_response()
}

/// `GET /stats?key=<stats_key>`: exactly one publisher, SLS field names.
async fn sls_stats(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<StatsQuery>,
) -> Response {
    let ip = state.client_ip(&conn, &headers);
    let Some(key) = &query.key else {
        // No key is indistinguishable from a wrong key: 404, never 401.
        return stats_error_response();
    };
    let Some(stream) = state.shared.auth.stats(
        key,
        ip,
        Instant::now(),
        state.shared.api_runtime.load().player_key_as_stats_key,
    ) else {
        return stats_error_response();
    };
    let stats = stream_stats(&state.shared, &stream);
    stats_body(&stats, &query)
}

/// `GET /stats/{publisher}?key=<stats_key>` (modern), plus the opt-in legacy
/// SLS stats routes on the same wildcard path. A modern selector (`key`,
/// `slsstats`, `openirlstats`) always takes the authenticated modern path,
/// even if the key is empty or wrong; legacy mode is only considered when none
/// of them is present.
async fn sls_stats_for(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(publisher): Path<String>,
    Query(query): Query<StatsQuery>,
) -> Response {
    if query.has_modern_selector() {
        let ip = state.client_ip(&conn, &headers);
        let Some(key) = &query.key else {
            return stats_error_response();
        };
        let Some(stream) = state.shared.auth.stats(
            key,
            ip,
            Instant::now(),
            state.shared.api_runtime.load().player_key_as_stats_key,
        ) else {
            return stats_error_response();
        };
        if stream.publisher_key != publisher {
            // The key does not own this publisher; same 404 as an unknown key.
            return stats_error_response();
        }
        let stats = stream_stats(&state.shared, &stream);
        return stats_body(&stats, &query);
    }
    match state.shared.config.compatibility.legacy_stats_mode {
        LegacyStatsMode::Disabled => stats_error_response(),
        LegacyStatsMode::LegacySls15 => legacy_sls_15(&state, &publisher, &query),
        LegacyStatsMode::LegacySls10 => legacy_sls_10(&state, &publisher),
    }
}

/// Average kbit/s of the current publisher since it connected; `None` in its
/// first second, where the average would be noise.
fn average_kbps(bytes: u64, uptime: std::time::Duration) -> Option<u64> {
    let ms = u64::try_from(uptime.as_millis()).unwrap_or(u64::MAX);
    if ms < 1000 {
        return None;
    }
    // bytes * 8 / 1000 per second = bytes * 8 / ms.
    Some(bytes.saturating_mul(8) / ms)
}

/// Build a `stats.v1` snapshot for one stream.
fn stream_stats(shared: &Shared, stream: &StreamDef) -> stats::StreamStats {
    stream_snapshot(shared, stream).0
}

/// Build a `stats.v1` snapshot and the cached libsrt receive measurements used
/// by the opt-in legacy serializers. Both come from the same session snapshot;
/// no extra libsrt query or database access happens here.
fn stream_snapshot(
    shared: &Shared,
    stream: &StreamDef,
) -> (stats::StreamStats, stats::LegacyMetrics) {
    use std::sync::atomic::Ordering::Relaxed;
    let entry = shared.registry.get(stream.id);
    let counters = shared.counters.get(stream.id);
    // The publisher and the state change together under the publisher lock, so
    // both are read under it. Everything else is read from the session after the
    // lock is gone: the worker and the accept threads need it for a reconnect.
    let (publisher, state) = match &entry {
        Some(e) => {
            let publisher = e.publisher.read();
            (publisher.clone(), e.state())
        }
        None => (None, StreamState::Gone),
    };
    let publisher = publisher.as_deref();
    let publisher_is_plain = publisher.is_some_and(|p| !p.via_srtla);
    let publisher_connected = state == StreamState::Live && publisher.is_some();
    let now = Instant::now();
    let uptime = publisher.map_or(std::time::Duration::ZERO, |p| p.uptime());
    // libsrt's receive counters, sampled with each bitrate window. A sample
    // belongs to the connected publisher only.
    let srt = publisher
        .filter(|_| publisher_connected)
        .and_then(|p| p.srt.read(now));
    let mut player_drops: Vec<stats::PlayerDrops> = entry
        .as_ref()
        .map(|e| {
            let players = e.players.read();
            let drops = players.iter().map(|(id, p)| stats::PlayerDrops {
                id: *id,
                packets_dropped: p.packets_dropped.load(Relaxed),
            });
            drops.collect()
        })
        .unwrap_or_default();
    player_drops.sort_unstable_by_key(|p| p.id);
    // SRTLA link statistics, when the receiver knows this stream. A plain SRT
    // publisher has no links, so the field stays `None` rather than an empty list:
    // the schema distinguishes "not applicable" from "none currently".
    let links = if publisher_is_plain {
        None
    } else {
        shared
            .srtla
            .as_ref()
            .and_then(|s| s.links_for(stream.id))
            .map(|stats| stats.iter().map(stats_to_link_stats).collect())
    };
    let legacy_metrics = stats::LegacyMetrics::from_sample(srt.map(|reading| reading.sample));
    let snapshot = stats::StreamStats {
        schema: SCHEMA.into(),
        // The last bitrate window the worker closed for this publisher.
        bitrate_kbps: publisher.and_then(|p| {
            p.bitrate
                .kbps_since(now, p.started, shared.config.limits.bitrate_window)
        }),
        // The average since it connected.
        throughput_kbps: publisher
            .and_then(|p| average_kbps(p.bytes_received.load(Relaxed), uptime)),
        pkt_loss_total: srt.map_or(0, |s| s.sample.loss_total),
        pkt_loss_rate: srt.and_then(|s| s.loss_rate_pct()),
        pkt_rcv_drop_total: srt.map_or(0, |s| s.sample.drop_total),
        pkt_dropped_total: counters.map_or(0, |c| c.packets_dropped.load(Relaxed)),
        pkt_retrans_total: srt.map_or(0, |s| s.sample.retrans_total),
        pkt_reorder_distance: srt.map_or(0, |s| s.sample.reorder_distance),
        pkt_reorder_tolerance: srt.map_or(0, |s| s.sample.reorder_tolerance),
        pkt_belated_total: srt.map_or(0, |s| s.sample.belated_total),
        belated_avg_ms: srt.and_then(|s| s.sample.belated_avg_ms),
        // libsrt's own RTT estimate, refreshed by the worker with each bitrate
        // window, so it is present whenever a publisher is.
        rtt_ms: publisher.and_then(|p| p.rtt_ms()),
        // The negotiated latency of the current publisher; the configured value
        // only when the socket could not report one (or nobody is connected).
        latency_ms: publisher
            .and_then(|p| p.latency_ms)
            .unwrap_or(shared.config.ingest.latency_ms),
        buffer_ms: srt.and_then(|s| s.buffer_ms()),
        uptime_s: uptime.as_secs(),
        players: player_drops.len() as u32,
        player_drops,
        state: state.as_str().into(),
        publisher_connected,
        links,
        health: srt.and_then(|s| s.health()),
    };
    (snapshot, legacy_metrics)
}

/// Convert one SRTLA link snapshot into the API shape.
///
/// The link id is already a stable hash, never the address. `stale` is set from the
/// state so a consumer cannot mistake a frozen value for a current one; the
/// receiver already reports the timing fields of a stale link as `None`.
fn stats_to_link_stats(l: &srtla::receiver::LinkStats) -> stats::LinkStats {
    let stale = matches!(l.state, srtla::receiver::LinkState::Stale);
    stats::LinkStats {
        link_id: crate::stats::link_id(l.link_id),
        state: if stale { "stale" } else { "active" }.into(),
        stale,
        age_ms: l.age_ms,
        uptime_s: l.uptime_ms / 1000,
        // Fields the receiver measures, mapped one to one. Nothing is invented:
        // a value it does not measure stays null.
        throughput_kbps: l.throughput_kbit_s.map(|v| v as u64),
        unique_kbps: l.unique_kbit_s.map(|v| v as u64),
        share_pct: l.share_pct,
        dup_pkts: l.duplicate_pkts,
        retrans_pkts: l.retrans_pkts,
        jitter_ms: l.jitter_ms,
        owd_rel_ms: l.owd_rel_ms.map(|v| v as f64),
        rtt_est_ms: l.rtt_ms,
        rtt_est_method: l.rtt_ms.map(|_| "keepalive".into()),
        ack_stride: l.ack_stride,
    }
}

// ---------------------------------------------------------------------------
// Server info
// ---------------------------------------------------------------------------

async fn server_info(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let shared = &state.shared;
    Ok(Json(serde_json::json!({
        "version": crate::VERSION,
        "libsrt": srt::version().map(srt::version_string),
        "schema": SCHEMA,
        "uptime_s": shared.started.elapsed().as_secs(),
        "draining": shared.draining.load(std::sync::atomic::Ordering::Relaxed),
        "limits": {
            "max_streams": shared.config.ingest.max_streams,
            "max_players_per_stream": shared.config.egress.max_players_per_stream,
            "max_players_total": shared.config.egress.max_players_total,
            "max_sessions_per_player_key": shared.config.egress.max_sessions_per_player_key,
            "max_bitrate_kbps": shared.config.limits.max_bitrate_kbps,
        },
        "srt": {
            "ingest": shared.config.ingest.listen.to_string(),
            "egress": shared.config.egress.listen.to_string(),
            "latency_ms": shared.config.ingest.latency_ms,
        },
        "srtla": shared.srtla.as_ref().map(|s| serde_json::json!({
            "enabled": true,
            "groups": s.groups(),
            "links": s.links(),
            "listen": shared.config.srtla.listen.to_string(),
        })),
        "capabilities": {
            "legacy_publisher_aliases": {
                "supported": true,
                "enabled": shared.config.compatibility.legacy_publisher_aliases,
            },
            "legacy_stats": {
                "supported": true,
                "enabled": shared.config.compatibility.legacy_stats_mode.is_enabled(),
                "mode": shared.config.compatibility.legacy_stats_mode.as_str(),
            },
        },
    })))
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct StreamView {
    id: i64,
    publisher_key: String,
    name: Option<String>,
    description: Option<String>,
    stats_key_hint: String,
    max_bitrate_kbps: Option<u32>,
    takeover: i32,
    active: bool,
    player_keys: Vec<String>,
    /// Per player, only the hint of its own stats key. The key is never shown.
    player_stats_key_hints: Vec<PlayerStatsHint>,
    state: String,
    players: usize,
}

#[derive(Debug, Serialize)]
struct PlayerStatsHint {
    player_key: String,
    stats_key_hint: String,
}

impl StreamView {
    fn from(shared: &Shared, s: &StreamDef, caller: &Caller) -> Self {
        let (state, players) = match shared.registry.get(s.id) {
            Some(e) => (e.state().as_str().to_string(), e.player_count()),
            None => ("gone".to_string(), 0),
        };
        Self {
            id: s.id,
            publisher_key: caller.stream_key(&s.publisher_key),
            name: s.name.clone(),
            description: s.description.clone(),
            stats_key_hint: s.stats_key_hint.clone(),
            max_bitrate_kbps: s.max_bitrate_kbps,
            takeover: s.takeover,
            active: s.active,
            player_keys: s
                .player_keys
                .iter()
                .map(|p| caller.stream_key(&p.key))
                .collect(),
            player_stats_key_hints: s
                .player_keys
                .iter()
                .map(|p| PlayerStatsHint {
                    player_key: caller.stream_key(&p.key),
                    stats_key_hint: p.stats_key_hint.clone(),
                })
                .collect(),
            state,
            players,
        }
    }
}

async fn list_streams(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<StreamView>>, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let snapshot = state.shared.auth.snapshot();
    Ok(Json(
        snapshot
            .streams()
            .iter()
            .map(|s| StreamView::from(&state.shared, s, &caller))
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
struct CreateStream {
    /// The publisher key. Omit it to have one generated.
    ///
    /// A generated key is a single token (`live_…`), following OpenRTMP and
    /// OpenIRL. A supplied key is validated and must be a token too; it needs no
    /// prefix.
    publisher_key: Option<String>,
    /// The stats key. Omit it to have one generated (`sts_…`). A supplied key needs
    /// no prefix, must be at least 8 characters, and is shown back once.
    stats_key: Option<String>,
    name: Option<String>,
    description: Option<String>,
    max_bitrate_kbps: Option<u32>,
    takeover: Option<i32>,
    /// SRT passphrase; encrypted at rest.
    passphrase: Option<String>,
    /// Player keys, any tokens. Omit the field to have one generated (`play_…`);
    /// send `[]` for a stream without players. An entry is either the player key
    /// or `{"player_key": …, "stats_key": …}`; each player then gets its own
    /// stats key (generated when omitted) and every one is shown once in the
    /// response.
    player_keys: Option<Vec<PlayerInput>>,
    /// Optional legacy path-based publisher aliases for this stream.
    publisher_aliases: Option<Vec<String>>,
}

/// One player in a request body.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PlayerInput {
    /// A bare player key: its stats key is generated.
    Key(String),
    /// A player key with an optional own stats key.
    WithStats {
        player_key: String,
        stats_key: Option<String>,
    },
}

impl PlayerInput {
    fn key(&self) -> &str {
        match self {
            Self::Key(key) => key,
            Self::WithStats { player_key, .. } => player_key,
        }
    }

    fn stats_key(&self) -> Option<&str> {
        match self {
            Self::Key(_) => None,
            Self::WithStats { stats_key, .. } => stats_key.as_deref(),
        }
    }
}

#[derive(Debug, Serialize)]
struct CreatedStream {
    id: i64,
    publisher_key: String,
    /// Shown exactly once.
    stats_key: String,
    player_keys: Vec<String>,
    /// Player key to its own stats key, shown exactly once.
    player_stats_keys: std::collections::BTreeMap<String, String>,
}

/// Validate supplied player keys: token rules, no duplicate in
/// the list, and none owned by another stream (`own` is the stream being
/// changed, whose current keys may be kept).
fn check_player_keys(shared: &Shared, keys: &[String], own: Option<i64>) -> Result<(), Problem> {
    let mut seen = std::collections::HashSet::new();
    for key in keys {
        crate::secret::validate_stream_key(key).map_err(Problem::bad_request)?;
        if !seen.insert(key.as_str()) {
            return Err(Problem::bad_request(format!(
                "player key `{key}` is listed twice"
            )));
        }
        let owner = shared
            .store
            .player_key_owner(key)
            .map_err(|e| Problem::server(e.to_string()))?;
        if let Some(owner) = owner
            && Some(owner) != own
        {
            return Err(Problem::new(
                StatusCode::CONFLICT,
                "conflict",
                format!("player key `{key}` already belongs to another stream"),
            ));
        }
    }
    Ok(())
}

fn generated_player_key() -> Result<Vec<String>, Problem> {
    crate::secret::generate_stream_key(crate::secret::StreamKeyKind::Player)
        .map(|k| vec![k])
        .map_err(|e| Problem::server(e.to_string()))
}

/// Validate the requested players and build the rows to store.
///
/// Every player gets a stats key: the supplied one (validated like a stream
/// stats key), the one it already had on this stream, or a generated `sts_…`.
/// Replacing a stream's player list must not rotate the keys of players that
/// stay. Returns the rows and the plaintext keys for the one-time response,
/// keyed by player.
fn resolve_players(
    shared: &Shared,
    inputs: Vec<PlayerInput>,
    own: Option<i64>,
) -> Result<(Vec<PlayerKey>, std::collections::BTreeMap<String, String>), Problem> {
    let keys: Vec<String> = inputs.iter().map(|p| p.key().to_string()).collect();
    check_player_keys(shared, &keys, own)?;
    let hasher = shared.store.hasher();
    let existing: std::collections::HashMap<String, PlayerKey> = own
        .and_then(|id| {
            shared
                .auth
                .snapshot()
                .streams()
                .iter()
                .find(|s| s.id == id)
                .cloned()
        })
        .map(|s| {
            s.player_keys
                .iter()
                .map(|p| (p.key.clone(), p.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut players = Vec::new();
    let mut plaintext = std::collections::BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for input in inputs {
        if input.stats_key().is_none()
            && let Some(old) = existing.get(input.key())
        {
            if !seen.insert(old.stats_key_hash.clone()) {
                return Err(Problem::bad_request(format!(
                    "player `{}` uses the same stats key as another player",
                    input.key()
                )));
            }
            players.push(old.clone());
            continue;
        }
        let stats = match input.stats_key() {
            Some(key) => {
                crate::secret::supplied_stats_key(hasher, key).map_err(Problem::bad_request)?
            }
            None => crate::secret::generate_key(hasher, crate::secret::STATS_PREFIX)
                .map_err(|e| Problem::server(e.to_string()))?,
        };
        if !seen.insert(stats.hash_hex.clone()) {
            return Err(Problem::bad_request(format!(
                "player `{}` uses the same stats key as another player",
                input.key()
            )));
        }
        plaintext.insert(input.key().to_string(), stats.plaintext.clone());
        players.push(PlayerKey {
            key: input.key().to_string(),
            stats_key_hash: stats.hash_hex,
            stats_key_hint: stats.hint,
        });
    }
    Ok((players, plaintext))
}

fn store_problem(e: crate::db::DbError) -> Problem {
    match e {
        crate::db::DbError::Conflict(msg) => Problem::new(StatusCode::CONFLICT, "conflict", msg),
        crate::db::DbError::Sqlite(rusqlite::Error::SqliteFailure(_, Some(msg)))
            if msg.contains("UNIQUE") =>
        {
            Problem::new(StatusCode::CONFLICT, "conflict", "the key already exists")
        }
        crate::db::DbError::Invalid(msg) => Problem::bad_request(msg),
        crate::db::DbError::NotFound(msg) => Problem::not_found(&msg),
        other => Problem::server(other.to_string()),
    }
}

async fn create_stream(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<CreateStream>,
) -> Result<(StatusCode, Json<CreatedStream>), Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    // A generated key is the norm, following OpenRTMP and OpenIRL: one token, no
    // path. A supplied key is validated the same way; only generated keys carry
    // the `live_` prefix.
    let publisher_key = match body.publisher_key.as_deref() {
        Some(key) => {
            crate::secret::validate_stream_key(key).map_err(Problem::bad_request)?;
            key.to_string()
        }
        None => crate::secret::generate_stream_key(crate::secret::StreamKeyKind::Publisher)
            .map_err(|e| Problem::server(e.to_string()))?,
    };
    let publisher_aliases = body.publisher_aliases.unwrap_or_default();
    crate::db::validate_publisher_aliases(&publisher_aliases).map_err(store_problem)?;
    let stats = match body.stats_key.as_deref() {
        Some(key) => crate::secret::supplied_stats_key(state.shared.store.hasher(), key)
            .map_err(Problem::bad_request)?,
        None => {
            crate::secret::generate_key(state.shared.store.hasher(), crate::secret::STATS_PREFIX)
                .map_err(|e| Problem::server(e.to_string()))?
        }
    };
    let takeover = body.takeover.unwrap_or(1);
    if !(0..=2).contains(&takeover) {
        return Err(Problem::bad_request("takeover must be 0, 1 or 2"));
    }
    // Player keys are checked up front for a clear error, and written in the same
    // transaction as the stream, so a taken one never leaves a stream behind.
    let player_inputs = match body.player_keys {
        Some(entries) => entries,
        None => generated_player_key()?
            .into_iter()
            .map(PlayerInput::Key)
            .collect(),
    };
    let (players, player_stats_keys) = resolve_players(&state.shared, player_inputs, None)?;
    let player_keys: Vec<String> = players.iter().map(|p| p.key.clone()).collect();
    let key_path = state.shared.config.database.path.with_extension("key");
    if let Some(passphrase) = body.passphrase.as_deref().filter(|p| !p.is_empty()) {
        crate::secret::validate_passphrase(passphrase).map_err(Problem::bad_request)?;
    }
    let needs_key = body
        .passphrase
        .as_deref()
        .is_some_and(|passphrase| !passphrase.is_empty());
    let secrets = if needs_key {
        Some(
            state
                .shared
                .auth
                .secrets_for_write(&key_path)
                .map_err(|e| {
                    Problem::server(format!(
                        "cannot use the passphrase encryption key {}: {e}",
                        key_path.display()
                    ))
                })?,
        )
    } else {
        None
    };
    let (id, key) = {
        let _lifecycle = state.shared.stream_lifecycle.lock().await;
        let (id, key) = state
            .shared
            .store
            .create_stream_with_stats_key_and_aliases(
                &publisher_key,
                body.name.as_deref(),
                body.description.as_deref(),
                body.max_bitrate_kbps,
                takeover,
                body.passphrase.as_deref(),
                secrets.as_ref(),
                stats,
                &players,
                &publisher_aliases,
            )
            .map_err(|e| match e {
                crate::db::DbError::Sqlite(rusqlite::Error::SqliteFailure(_, Some(msg)))
                    if msg.contains("UNIQUE") =>
                {
                    Problem::new(
                        StatusCode::CONFLICT,
                        "conflict",
                        "publisher_key already exists",
                    )
                }
                other => store_problem(other),
            })?;
        state.shared.auth.reload(state.shared.store.snapshot());
        // A deleted stream may have been reactivated under the same row id; clear
        // the retirement flag set when it was deleted.
        state.shared.registry.reactivate_stream(id);
        (id, key)
    };
    Ok((
        StatusCode::CREATED,
        Json(CreatedStream {
            id,
            publisher_key,
            stats_key: key.plaintext,
            player_keys,
            player_stats_keys,
        }),
    ))
}

async fn get_stream(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<StreamView>, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let snapshot = state.shared.auth.snapshot();
    let stream = snapshot
        .streams()
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| Problem::not_found("stream"))?;
    Ok(Json(StreamView::from(&state.shared, stream, &caller)))
}

/// A PATCH body: an omitted field stays as it is, `null` clears it.
#[derive(Debug, Deserialize)]
struct PatchStream {
    #[serde(default, deserialize_with = "present")]
    name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    max_bitrate_kbps: Option<Option<u32>>,
    takeover: Option<i32>,
    #[serde(default, deserialize_with = "present")]
    passphrase: Option<Option<String>>,
}

/// A field that is present in the body, `null` included. Plain serde reads
/// `null` as an absent field, which would make `null` mean "leave as is".
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn patch_stream(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<PatchStream>,
) -> Result<Json<StreamView>, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    if let Some(t) = body.takeover
        && !(0..=2).contains(&t)
    {
        return Err(Problem::bad_request("takeover must be 0, 1 or 2"));
    }
    let key_path = state.shared.config.database.path.with_extension("key");
    if let Some(passphrase) = body
        .passphrase
        .as_ref()
        .and_then(|v| v.as_deref())
        .filter(|p| !p.is_empty())
    {
        crate::secret::validate_passphrase(passphrase).map_err(Problem::bad_request)?;
    }
    let needs_key = body
        .passphrase
        .as_ref()
        .and_then(|v| v.as_deref())
        .is_some_and(|passphrase| !passphrase.is_empty());
    let secrets = if needs_key {
        Some(
            state
                .shared
                .auth
                .secrets_for_write(&key_path)
                .map_err(|e| {
                    Problem::server(format!(
                        "cannot use the passphrase encryption key {}: {e}",
                        key_path.display()
                    ))
                })?,
        )
    } else {
        None
    };
    let _lifecycle = state.shared.stream_lifecycle.lock().await;
    let old_passphrase_enc = state
        .shared
        .auth
        .snapshot()
        .streams()
        .iter()
        .find(|s| s.id == id)
        .and_then(|s| s.passphrase_enc.clone());
    let passphrase_changed = match body.passphrase.as_ref() {
        None => false,
        Some(value) => {
            let requested = value.as_deref().filter(|p| !p.is_empty());
            match (old_passphrase_enc.as_deref(), requested) {
                (None, None) => false,
                (Some(_), None) | (None, Some(_)) => true,
                (Some(enc), Some(text)) => {
                    secrets.as_ref().and_then(|s| s.open(enc).ok()).as_deref() != Some(text)
                }
            }
        }
    };
    let passphrase_update = if passphrase_changed {
        body.passphrase.as_ref().map(|v| v.as_deref())
    } else {
        None
    };
    let update_result = state.shared.store.update_stream(
        id,
        body.name.as_ref().map(|v| v.as_deref()),
        body.description.as_ref().map(|v| v.as_deref()),
        body.max_bitrate_kbps,
        body.takeover,
        passphrase_update,
        secrets.as_ref(),
    );
    state.shared.auth.reload(state.shared.store.snapshot());
    // Reconcile the live publisher with the committed revision even when the
    // store reload failed or an identical PATCH retried after a failed reload.
    let snapshot = state.shared.auth.snapshot();
    if let Some(current) = snapshot.streams().iter().find(|s| s.id == id) {
        state
            .shared
            .registry
            .kick_publisher_stale_passphrase(id, current.passphrase_enc.as_deref());
    }
    update_result.map_err(store_problem)?;
    let snapshot = state.shared.auth.snapshot();
    let stream = snapshot
        .streams()
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| Problem::not_found("stream"))?;
    Ok(Json(StreamView::from(&state.shared, stream, &caller)))
}

async fn delete_stream(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    {
        let _lifecycle = state.shared.stream_lifecycle.lock().await;
        state.shared.registry.kick_stream(id);
        state
            .shared
            .store
            .delete_stream(id)
            .map_err(store_problem)?;
        state.shared.auth.reload(state.shared.store.snapshot());
        // A handshake that authenticated an older snapshot may still be in flight;
        // retiring the entry makes try_set_publisher refuse it after the delete.
        state.shared.registry.retire_stream(id);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
struct PublisherAliasView {
    id: i64,
    alias_hint: String,
    created_at: String,
}

impl From<crate::db::PublisherAlias> for PublisherAliasView {
    fn from(value: crate::db::PublisherAlias) -> Self {
        Self {
            id: value.id,
            alias_hint: value.alias_hint,
            created_at: value.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
struct StreamPublisherAliasView {
    stream_id: i64,
    id: i64,
    alias_hint: String,
    created_at: String,
}

/// `GET /api/v1/publisher-aliases`: all aliases of active streams in one
/// request, so panels do not issue one request per stream (N+1).
async fn list_all_publisher_aliases(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<StreamPublisherAliasView>>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let aliases = state
        .shared
        .store
        .list_all_publisher_aliases()
        .map_err(store_problem)?;
    Ok(Json(
        aliases
            .into_iter()
            .map(|(stream_id, alias)| StreamPublisherAliasView {
                stream_id,
                id: alias.id,
                alias_hint: alias.alias_hint,
                created_at: alias.created_at,
            })
            .collect(),
    ))
}

async fn list_publisher_aliases(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<Vec<PublisherAliasView>>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let aliases = state
        .shared
        .store
        .list_publisher_aliases(id)
        .map_err(store_problem)?;
    Ok(Json(
        aliases.into_iter().map(PublisherAliasView::from).collect(),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePublisherAlias {
    alias: String,
}

async fn create_publisher_alias(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<CreatePublisherAlias>,
) -> Result<(StatusCode, Json<PublisherAliasView>), Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    crate::secret::validate_legacy_publisher_alias(&body.alias).map_err(Problem::bad_request)?;
    let alias = state
        .shared
        .store
        .create_publisher_alias(id, &body.alias)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    Ok((StatusCode::CREATED, Json(PublisherAliasView::from(alias))))
}

async fn delete_publisher_alias(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, alias_id)): Path<(i64, i64)>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    state
        .shared
        .store
        .delete_publisher_alias(id, alias_id)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    // A revoked alias must stop the publisher that authenticated with it too.
    state.shared.registry.kick_publisher_alias(id, alias_id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct PlayerKeys {
    /// The new list, any tokens. Omit the field to replace the list with one
    /// generated `play_` key. An entry is a player key or
    /// `{"player_key": …, "stats_key": …}`.
    player_keys: Option<Vec<PlayerInput>>,
}

#[derive(Debug, Serialize)]
struct PlayerKeysResult {
    id: i64,
    player_keys: Vec<String>,
    /// Player key to its own stats key, shown exactly once.
    player_stats_keys: std::collections::BTreeMap<String, String>,
}

async fn add_players(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<PlayerKeys>,
) -> Result<Json<PlayerKeysResult>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    if !state
        .shared
        .auth
        .snapshot()
        .streams()
        .iter()
        .any(|s| s.id == id)
    {
        return Err(Problem::not_found("stream"));
    }
    let player_inputs = match body.player_keys {
        Some(entries) => entries,
        None => generated_player_key()?
            .into_iter()
            .map(PlayerInput::Key)
            .collect(),
    };
    let (players, player_stats_keys) = resolve_players(&state.shared, player_inputs, Some(id))?;
    let player_keys: Vec<String> = players.iter().map(|p| p.key.clone()).collect();
    let _lifecycle = state.shared.stream_lifecycle.lock().await;
    state
        .shared
        .store
        .set_player_keys(id, &players)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    state.shared.registry.kick_removed_players(id, &player_keys);
    Ok(Json(PlayerKeysResult {
        id,
        player_keys,
        player_stats_keys,
    }))
}

#[derive(Debug, Deserialize)]
struct PutPlayerBody {
    /// Your own stats key for this player, any token of at least 8 characters.
    /// Omit it to keep an existing key or to have a new one generated.
    stats_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MovePlayer {
    /// `?move=1` takes a player key away from another stream instead of 409.
    #[serde(rename = "move")]
    move_player: Option<u8>,
}

#[derive(Debug, Serialize)]
struct PutPlayerResult {
    id: i64,
    player_key: String,
    /// The stats key this request set or generated; `null` when the player
    /// kept its own.
    stats_key: Option<String>,
}

/// `PUT /api/v1/streams/{id}/players/{player}`.
///
/// Adds exactly one player without touching the others: two concurrent
/// requests cannot overwrite each other like the list replace does.
async fn put_player(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, player)): Path<(i64, String)>,
    Query(query): Query<MovePlayer>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<PutPlayerResult>), Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    let stats = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<PutPlayerBody>(&body)
            .map_err(|e| Problem::bad_request(format!("invalid JSON body: {e}")))?
            .stats_key
            .as_deref()
            .map(|key| crate::secret::supplied_stats_key(state.shared.store.hasher(), key))
            .transpose()
            .map_err(Problem::bad_request)?
    };
    let move_player = query.move_player == Some(1);
    let _lifecycle = state.shared.stream_lifecycle.lock().await;
    let (added, stats, previous_owner) = state
        .shared
        .store
        .put_player(id, &player, stats, move_player)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    // A moved key stops authenticating on its old stream; close its session there.
    if let Some(old) = previous_owner
        && old != id
    {
        state.shared.registry.kick_player(old, &player);
    }
    Ok((
        if added {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(PutPlayerResult {
            id,
            player_key: player,
            stats_key: stats.map(|s| s.plaintext),
        }),
    ))
}

/// `DELETE /api/v1/streams/{id}/players/{player}`.
///
/// Removes exactly one player and disconnects its running session.
async fn delete_player(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, player)): Path<(i64, String)>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    let _lifecycle = state.shared.stream_lifecycle.lock().await;
    state
        .shared
        .store
        .delete_player(id, &player)
        .map_err(store_problem)?;
    // Reload before the kick scan: admission rechecks after insertion and the
    // scan then catches every session registered before the reload.
    state.shared.auth.reload(state.shared.store.snapshot());
    state.shared.registry.kick_player(id, &player);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct RotateStatsKey {
    /// Your own stats key, any token of at least 8 characters. Omit it, or send
    /// no body, to have one generated (`sts_…`).
    stats_key: Option<String>,
}

#[derive(Debug, Serialize)]
struct RotatedKey {
    id: i64,
    stats_key: String,
}

async fn rotate_stats_key(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> Result<Json<RotatedKey>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    if !state
        .shared
        .auth
        .snapshot()
        .streams()
        .iter()
        .any(|s| s.id == id)
    {
        return Err(Problem::not_found("stream"));
    }
    let stats = rotated_stats_key(&state.shared, &body)?;
    let key = state
        .shared
        .store
        .set_stats_key(id, stats)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    Ok(Json(RotatedKey {
        id,
        stats_key: key.plaintext,
    }))
}

/// Parse the optional `{"stats_key": …}` body of a rotate request.
///
/// An empty body rotates to a generated key; a supplied one is validated like
/// any stats key.
fn rotated_stats_key(shared: &Shared, body: &[u8]) -> Result<crate::secret::GeneratedKey, Problem> {
    let supplied = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        serde_json::from_slice::<RotateStatsKey>(body)
            .map_err(|e| Problem::bad_request(format!("invalid JSON body: {e}")))?
            .stats_key
    };
    match supplied.as_deref() {
        Some(key) => crate::secret::supplied_stats_key(shared.store.hasher(), key)
            .map_err(Problem::bad_request),
        None => crate::secret::generate_key(shared.store.hasher(), crate::secret::STATS_PREFIX)
            .map_err(|e| Problem::server(e.to_string())),
    }
}

#[derive(Debug, Serialize)]
struct RotatedPlayerKey {
    id: i64,
    player_key: String,
    stats_key: String,
}

/// `POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`.
///
/// Replaces only the player's own stats key. The player key stays valid as a
/// stats key, and other players of the stream are untouched.
async fn rotate_player_stats_key(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, player)): Path<(i64, String)>,
    body: axum::body::Bytes,
) -> Result<Json<RotatedPlayerKey>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    let snapshot = state.shared.auth.snapshot();
    let Some(stream) = snapshot.streams().iter().find(|s| s.id == id) else {
        return Err(Problem::not_found("stream"));
    };
    if !stream.has_player(&player) {
        return Err(Problem::not_found("player"));
    }
    drop(snapshot);
    let stats = rotated_stats_key(&state.shared, &body)?;
    let key = state
        .shared
        .store
        .set_player_stats_key(id, &player, stats)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    Ok(Json(RotatedPlayerKey {
        id,
        player_key: player,
        stats_key: key.plaintext,
    }))
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct PublisherView {
    stream_id: i64,
    publisher_key: String,
    peer_ip: String,
    uptime_s: u64,
    worker: usize,
    bytes_received: u64,
}

#[derive(Debug, Serialize)]
struct SessionView {
    stream_id: i64,
    publisher_key: String,
    state: String,
    publisher: Option<PublisherView>,
    players: Vec<PlayerView>,
}

#[derive(Debug, Serialize)]
struct PlayerView {
    id: u64,
    stream_id: i64,
    player_key: String,
    peer_ip: String,
    uptime_s: u64,
    latency_ms: u32,
    bytes_sent: u64,
    packets_dropped: u64,
}

async fn list_sessions(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<SessionView>>, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    Ok(Json(
        state
            .shared
            .registry
            .all()
            .into_iter()
            .map(|e| session_view(&e, &caller, &state.shared.registry))
            .collect(),
    ))
}

fn session_view(
    e: &Arc<crate::registry::StreamEntry>,
    caller: &Caller,
    registry: &crate::registry::Registry,
) -> SessionView {
    let publisher = e.publisher.read().as_ref().map(|p| PublisherView {
        stream_id: p.stream_id,
        publisher_key: caller.stream_key(&p.publisher_key),
        peer_ip: registry.shown_ip(p.peer_ip).to_string(),
        uptime_s: p.uptime().as_secs(),
        worker: p.worker,
        bytes_received: p.bytes_received.load(std::sync::atomic::Ordering::Relaxed),
    });
    let mut players: Vec<PlayerView> = e
        .players
        .read()
        .iter()
        .map(|(id, p)| PlayerView {
            id: *id,
            stream_id: p.stream_id,
            player_key: caller.stream_key(&p.player_key),
            peer_ip: registry.shown_ip(p.peer_ip).to_string(),
            uptime_s: p.uptime().as_secs(),
            latency_ms: p.latency_ms,
            bytes_sent: p.bytes_sent.load(std::sync::atomic::Ordering::Relaxed),
            packets_dropped: p.packets_dropped.load(std::sync::atomic::Ordering::Relaxed),
        })
        .collect();
    players.sort_by_key(|p| p.id);
    SessionView {
        stream_id: e.stream_id,
        publisher_key: caller.stream_key(&e.publisher_key),
        state: e.state().as_str().to_string(),
        publisher,
        players,
    }
}

async fn get_session(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<SessionView>, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let entry = state
        .shared
        .registry
        .get(id)
        .ok_or_else(|| Problem::not_found("session"))?;
    Ok(Json(session_view(&entry, &caller, &state.shared.registry)))
}

async fn kick_session(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    if !state.shared.registry.kick_stream(id) {
        return Err(Problem::not_found("session"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn kick_player(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, player)): Path<(i64, String)>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Write)?;
    if !state.shared.registry.kick_player(id, &player) {
        return Err(Problem::not_found("player"));
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/// One entry of the admin aggregate: the `stats.v1` body plus the stream id so
/// measurements stay attributable without exposing the publisher key.
#[derive(Debug, Serialize)]
struct AdminStreamStats {
    stream_id: i64,
    #[serde(flatten)]
    stats: stats::StreamStats,
}

async fn all_stats(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminStreamStats>>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    let snapshot = state.shared.auth.snapshot();
    Ok(Json(
        snapshot
            .streams()
            .iter()
            .map(|s| AdminStreamStats {
                stream_id: s.id,
                stats: stream_stats(&state.shared, s),
            })
            .collect(),
    ))
}

async fn stats_for(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(publisher): Path<String>,
) -> Result<Json<stats::StreamStats>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let snapshot = state.shared.auth.snapshot();
    let stream = snapshot
        .stream_by_publisher_indexed(&publisher)
        .ok_or_else(|| Problem::not_found("stream"))?;
    Ok(Json(stream_stats(&state.shared, stream)))
}

// ---------------------------------------------------------------------------
// API keys
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct ApiKeyView {
    id: i64,
    name: String,
    permissions: String,
    active: bool,
    last_used: Option<String>,
}

async fn list_api_keys(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeyView>>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    let snapshot = state.shared.auth.snapshot();
    let mut last_used = state
        .shared
        .store
        .api_keys_last_used()
        .map_err(|e| Problem::server(e.to_string()))?;
    let mut out = Vec::new();
    for (_, key) in snapshot.raw_api_keys() {
        out.push(ApiKeyView {
            id: key.id,
            name: key.name,
            permissions: key.permissions.as_str().to_string(),
            active: key.active,
            last_used: last_used.remove(&key.id).flatten(),
        });
    }
    Ok(Json(out))
}

#[derive(Debug, Deserialize)]
struct CreateApiKey {
    name: String,
    permissions: String,
}

#[derive(Debug, Serialize)]
struct CreatedApiKey {
    id: i64,
    name: String,
    permissions: String,
    /// Shown exactly once.
    key: String,
}

async fn create_api_key(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<CreateApiKey>,
) -> Result<(StatusCode, Json<CreatedApiKey>), Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    let permissions = Permissions::parse(&body.permissions)
        .ok_or_else(|| Problem::bad_request("permissions must be read, write or admin"))?;
    if body.name.trim().is_empty() {
        return Err(Problem::bad_request("name must not be empty"));
    }
    let (id, key) = state
        .shared
        .store
        .create_api_key(&body.name, permissions)
        .map_err(|e| Problem::server(e.to_string()))?;
    state.shared.auth.reload(state.shared.store.snapshot());
    Ok((
        StatusCode::CREATED,
        Json(CreatedApiKey {
            id,
            name: body.name,
            permissions: permissions.as_str().to_string(),
            key: key.plaintext,
        }),
    ))
}

async fn delete_api_key(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    if caller.key_id == id {
        return Err(Problem::bad_request("a key cannot delete itself"));
    }
    state
        .shared
        .store
        .delete_api_key(id)
        .map_err(store_problem)?;
    state.shared.auth.reload(state.shared.store.snapshot());
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Webhooks
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct WebhookView {
    id: i64,
    url: String,
    events: Vec<String>,
    active: bool,
}

async fn list_webhooks(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<WebhookView>>, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Read)?;
    let list = state
        .shared
        .store
        .list_webhooks()
        .map_err(|e| Problem::server(e.to_string()))?;
    Ok(Json(
        list.into_iter()
            .map(|s| WebhookView {
                id: s.id,
                url: s.url,
                events: s.events,
                active: s.active,
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
struct CreateWebhook {
    url: String,
    events: String,
    secret: Option<String>,
}

async fn create_webhook(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<CreateWebhook>,
) -> Result<(StatusCode, Json<WebhookView>), Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    // Only plain HTTP is delivered: the build has no TLS client, and accepting an
    // `https` URL would mean silently never delivering. The deployment guide says
    // to point at a local relay when TLS is required.
    if !body.url.starts_with("http://") {
        return Err(Problem::bad_request(
            "url must be http://; TLS is not implemented, use a local relay",
        ));
    }
    let uri: axum::http::Uri = body
        .url
        .parse()
        .map_err(|_| Problem::bad_request("url is not a valid http:// URL"))?;
    if uri.scheme_str() != Some("http")
        || uri
            .authority()
            .is_none_or(|authority| authority.host().is_empty())
    {
        return Err(Problem::bad_request("url must contain a host"));
    }
    let events =
        crate::webhooks::parse_events(&body.events).map_err(|e| Problem::bad_request(e))?;
    let id = state
        .shared
        .store
        .create_webhook(&body.url, &events, body.secret.as_deref())
        .map_err(|e| Problem::bad_request(e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(WebhookView {
            id,
            url: body.url,
            events,
            active: true,
        }),
    ))
}

async fn delete_webhook(
    State(state): State<ApiState>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, Problem> {
    let _caller = authenticate(&state, &conn, &headers, Permissions::Admin)?;
    state
        .shared
        .store
        .delete_webhook(id)
        .map_err(store_problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::{Auth, BruteForce};
    use crate::config::Config;
    use crate::registry::Registry;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// Recorded from the server before the statistics were made concurrent.
    const GOLDEN: [(&str, &str); 4] = [
        (
            "/stats?key=sts_golden_body",
            "{\"schema\":\"stats.v1\",\"bitrate_kbps\":5012,\"throughput_kbps\":99,\
             \"pkt_loss_total\":10,\"pkt_loss_rate\":1.0,\"pkt_rcv_drop_total\":1,\
             \"pkt_dropped_total\":4,\"pkt_retrans_total\":9,\"pkt_reorder_distance\":7,\
             \"pkt_reorder_tolerance\":3,\"pkt_belated_total\":2,\"belated_avg_ms\":1.5,\
             \"rtt_ms\":41.25,\"latency_ms\":2000,\"buffer_ms\":1987,\"uptime_s\":100,\"players\":0,\
             \"player_drops\":[],\"state\":\"live\",\"publisher_connected\":true,\
             \"links\":[{\"link_id\":\"0000beef\",\"state\":\"active\",\"stale\":false,\"age_ms\":3,\
             \"uptime_s\":99,\"throughput_kbps\":2512,\"unique_kbps\":2500,\"share_pct\":100.0,\
             \"dup_pkts\":1,\"retrans_pkts\":7,\"jitter_ms\":1.25,\"owd_rel_ms\":3.0,\
             \"rtt_est_ms\":41.5,\"rtt_est_method\":\"keepalive\",\"ack_stride\":10}],\
             \"health\":0.95}",
        ),
        (
            "/stats?key=sts_golden_body&slsstats=1",
            "{\"status\":\"ok\",\"publishers\":{\"live\":{\"bitrate\":5012,\"bytesRcvDrop\":0,\
             \"bytesRcvLoss\":0,\"latency\":2000,\"mbpsBandwidth\":0.099,\"mbpsRecvRate\":5.012,\
             \"msRcvBuf\":1987,\"pktRcvDrop\":1,\"pktRcvLoss\":10,\"rtt\":41.25,\"status\":\"ok\",\
             \"throughput\":99,\"uptime\":100}}}",
        ),
        (
            "/stats?key=sts_golden_body&openirlstats=1",
            "{\"status\":\"ok\",\"publisher\":{\"dropped_pkts\":1,\"rtt\":41.25,\"buffer\":1987,\
             \"bitrate\":5012,\"throughput\":99,\"uptime\":100,\"latency\":2000,\
             \"peers\":[{\"connection_id\":\"0000beef\",\"bitrate\":2500,\"throughput\":2512,\
             \"jitter\":1.25,\"uptime\":99}]}}",
        ),
        (
            "/api/v1/stats",
            "[{\"stream_id\":1,\"schema\":\"stats.v1\",\"bitrate_kbps\":5012,\"throughput_kbps\":99,\
             \"pkt_loss_total\":10,\"pkt_loss_rate\":1.0,\"pkt_rcv_drop_total\":1,\
             \"pkt_dropped_total\":4,\"pkt_retrans_total\":9,\"pkt_reorder_distance\":7,\
             \"pkt_reorder_tolerance\":3,\"pkt_belated_total\":2,\"belated_avg_ms\":1.5,\
             \"rtt_ms\":41.25,\"latency_ms\":2000,\"buffer_ms\":1987,\"uptime_s\":100,\"players\":0,\
             \"player_drops\":[],\"state\":\"live\",\"publisher_connected\":true,\
             \"links\":[{\"link_id\":\"0000beef\",\"state\":\"active\",\"stale\":false,\"age_ms\":3,\
             \"uptime_s\":99,\"throughput_kbps\":2512,\"unique_kbps\":2500,\"share_pct\":100.0,\
             \"dup_pkts\":1,\"retrans_pkts\":7,\"jitter_ms\":1.25,\"owd_rel_ms\":3.0,\
             \"rtt_est_ms\":41.5,\"rtt_est_method\":\"keepalive\",\"ack_stride\":10}],\
             \"health\":0.95}]",
        ),
    ];

    #[test]
    fn api_and_stats_buckets_refill_independently() {
        let limiter = RateLimiter::new();
        let ip = "198.51.100.1".parse().unwrap();
        let t0 = Instant::now();
        assert!(limiter.allow(ip, Class::Api, 1, t0));
        assert!(!limiter.allow(ip, Class::Api, 1, t0));
        assert!(limiter.allow(ip, Class::Stats, 1, t0 + std::time::Duration::from_secs(61)));
        assert!(
            limiter.allow(ip, Class::Api, 1, t0 + std::time::Duration::from_secs(61)),
            "a stats request must not swallow the API bucket's refill"
        );
    }

    #[test]
    fn a_patch_tells_null_apart_from_an_omitted_field() {
        let body: PatchStream =
            serde_json::from_str(r#"{"passphrase":null,"max_bitrate_kbps":null}"#).unwrap();
        assert_eq!(body.passphrase, Some(None), "null clears");
        assert_eq!(body.max_bitrate_kbps, Some(None), "null clears");
        assert_eq!(body.name, None, "omitted stays as it is");
        let body: PatchStream = serde_json::from_str(r#"{"name":"Feed"}"#).unwrap();
        assert_eq!(body.name, Some(Some("Feed".to_string())));
        assert_eq!(body.passphrase, None);
    }

    pub(crate) fn app() -> (Router, Arc<Shared>, String, tempfile::TempDir) {
        app_with_compatibility(false)
    }

    fn app_with_compatibility(
        legacy_publisher_aliases: bool,
    ) -> (Router, Arc<Shared>, String, tempfile::TempDir) {
        app_with_legacy_modes(legacy_publisher_aliases, LegacyStatsMode::Disabled)
    }

    fn app_with_legacy_modes(
        legacy_publisher_aliases: bool,
        legacy_stats_mode: LegacyStatsMode,
    ) -> (Router, Arc<Shared>, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.db");
        let (store, report) = crate::db::Store::open_with_legacy_compatibility(
            &path,
            true,
            false,
            false,
            None,
            legacy_publisher_aliases,
            legacy_stats_mode,
        )
        .unwrap();
        let admin = report
            .admin_key
            .expect("fresh database has an admin key")
            .plaintext;
        let auth = Arc::new(Auth::new(
            store.snapshot(),
            None,
            BruteForce::new(
                10,
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(60),
            ),
            BruteForce::new(
                10,
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(60),
            ),
            BruteForce::new(
                10,
                std::time::Duration::from_secs(60),
                std::time::Duration::from_secs(60),
            ),
        ));
        let shared = Arc::new(Shared {
            config: {
                let mut config = Config::default();
                config.database.path = path.clone();
                config.compatibility.legacy_publisher_aliases = legacy_publisher_aliases;
                config.compatibility.legacy_stats_mode = legacy_stats_mode;
                config
            },
            store,
            auth,
            registry: Arc::new(Registry::new(
                10,
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(30),
            )),
            real_peer: crate::srtla_glue::RealPeer::new(),
            counters: Arc::new(crate::stats::CounterMap::default()),
            started: Instant::now(),
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            srtla: None,
            webhooks: None,
            stream_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            api_runtime: Arc::new(arc_swap::ArcSwap::from_pointee(
                crate::config::ApiRuntime::from_config(&Config::default()),
            )),
        });
        // The TempDir is returned so the database is not deleted when this helper
        // returns; a test that reads the file afterwards needs it alive.
        (router(Arc::clone(&shared)), shared, admin, dir)
    }

    async fn call(router: &Router, request: Request<Body>) -> (StatusCode, String) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn with_conn(builder: axum::http::request::Builder) -> Request<Body> {
        attach_conn(builder.body(Body::empty()).unwrap())
    }

    fn attach_conn(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        req
    }

    fn test_publisher_session(
        stream_id: i64,
        publisher_key: &str,
        publisher_alias_id: Option<i64>,
        passphrase_enc: Option<Vec<u8>>,
    ) -> Arc<crate::registry::PublisherSession> {
        Arc::new(crate::registry::PublisherSession {
            stream_id,
            publisher_key: publisher_key.into(),
            peer_ip: "127.0.0.1".parse().unwrap(),
            started: Instant::now(),
            worker: 0,
            via_srtla: false,
            publisher_alias_id,
            passphrase_enc,
            bytes_received: 0.into(),
            packets_received: 0.into(),
            rtt_ms: 0.into(),
            latency_ms: None,
            kick: false.into(),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        })
    }

    #[tokio::test]
    async fn a_vanished_client_is_found_by_tcp_keepalive() {
        let listener = bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        assert!(socket2::SockRef::from(&accepted).keepalive().unwrap());
    }

    /// The kernel finishes a handshake as long as the accept queue has room, so
    /// these connect although nothing accepts them. With a queue of 128 the rest
    /// would time out. Linux only: other systems cap the queue at 128.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_burst_of_new_clients_does_not_overflow_the_accept_queue() {
        let listener = bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let connect_all = async {
            let mut clients = Vec::new();
            for _ in 0..400 {
                clients.push(tokio::net::TcpStream::connect(addr).await.unwrap());
            }
            clients.len()
        };
        let wait = std::time::Duration::from_secs(30);
        let connected = tokio::time::timeout(wait, connect_all).await;
        assert_eq!(connected, Ok(400));
    }

    /// A bonded publisher with fixed values, seen through the real router.
    #[tokio::test]
    async fn the_stats_bodies_stay_byte_for_byte_what_clients_parse() {
        use std::time::Duration;
        let (_, mut shared, admin, _dir) = app();
        let hasher = shared.store.hasher().clone();
        let key = crate::secret::supplied_stats_key(&hasher, "sts_golden_body").unwrap();
        let (id, _) = shared
            .store
            .create_stream_with_stats_key("live_golden", None, None, None, 1, None, None, key, &[])
            .unwrap();

        shared.auth.reload(shared.store.snapshot());

        let now = Instant::now();
        let session = Arc::new(crate::registry::PublisherSession {
            stream_id: id,
            publisher_key: "live_golden".into(),
            peer_ip: "192.0.2.1".parse().unwrap(),
            started: now.checked_sub(Duration::from_secs(100)).unwrap(),
            worker: 0,
            via_srtla: true,
            publisher_alias_id: None,
            passphrase_enc: None,
            // 99.99 kbit/s after 100 s: still 99 if the test takes a second.
            bytes_received: 1_249_875.into(),
            packets_received: 950.into(),
            rtt_ms: 41.25f64.to_bits().into(),
            latency_ms: Some(2000),
            kick: false.into(),
            bitrate: crate::stats::BitrateWindow::default(),
            srt: crate::stats::SrtReceive::default(),
        });
        session.bitrate.record(5012, Duration::from_secs(60), now);
        let sample = srt::Stats {
            pkt_recv_unique_total: 990,
            pkt_rcv_loss_total: 10,
            pkt_rcv_drop_total: 1,
            pkt_rcv_retrans: 9,
            pkt_reorder_distance: 7,
            pkt_reorder_tolerance: 3,
            pkt_rcv_belated: 2,
            ms_rcv_avg_belated_time: 1.5,
            ms_rcv_buf: 1987,
            ..srt::Stats::default()
        };
        session.srt.record(&sample, Duration::from_secs(60), now);
        let entry = shared.registry.entry(id, "live_golden");
        shared.registry.set_publisher(&entry, session);
        shared
            .counters
            .get_or_create(id)
            .packets_dropped
            .store(4, std::sync::atomic::Ordering::Relaxed);
        let link = srtla::receiver::LinkStats {
            link_id: 0xBEEF,
            state: srtla::receiver::LinkState::Active,
            age_ms: 3,
            uptime_ms: 99_500,
            retrans_pkts: 7,
            rtt_ms: Some(41.5),
            duplicate_pkts: 1,
            throughput_kbit_s: Some(2512.3),
            unique_kbit_s: Some(2500.1),
            share_pct: Some(100.0),
            jitter_ms: Some(1.25),
            owd_rel_ms: Some(3),
            ack_stride: 10,
        };
        let status = Arc::new(crate::srtla_glue::SrtlaStatus::default());
        status.set_per_stream(std::iter::once((id, Arc::new(vec![link]))).collect());
        Arc::get_mut(&mut shared).unwrap().srtla = Some(status);
        let app = router(shared);

        let bearer = format!("Bearer {admin}");
        for (uri, body) in GOLDEN {
            let request = Request::builder().uri(uri).header("authorization", &bearer);
            assert_eq!(
                call(&app, with_conn(request)).await,
                (StatusCode::OK, body.to_string()),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn health_is_ok_and_reports_the_schema() {
        let (app, _, _, _dir) = app();
        let (status, body) = call(&app, with_conn(Request::builder().uri("/healthz"))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("stats.v1"), "{body}");
    }

    #[tokio::test]
    async fn health_reports_draining_with_503() {
        let (app, shared, _, _dir) = app();
        shared
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (status, body) = call(&app, with_conn(Request::builder().uri("/healthz"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("draining"));
    }

    #[tokio::test]
    async fn the_api_requires_a_bearer_token() {
        let (app, _, _, _dir) = app();
        let (status, body) = call(&app, with_conn(Request::builder().uri("/api/v1/streams"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(
            body.contains("problem+json") || body.contains("unauthorized"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_valid_admin_token_lists_streams() {
        let (app, _, admin, _dir) = app();
        let req = with_conn(
            Request::builder()
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.trim(), "[]");
    }

    #[tokio::test]
    async fn creating_a_stream_returns_the_stats_key_once() {
        let (app, _, admin, _dir) = app();
        let req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        let mut req = req;
        *req.body_mut() = Body::from(r#"{"publisher_key":"live_a","player_keys":["play_a"]}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("\"stats_key\":\"sts_"), "{body}");
        assert!(body.contains("\"player_keys\":[\"play_a\"]"));
    }

    #[tokio::test]
    async fn the_admin_stats_list_identifies_streams_without_publisher_keys() {
        let (app, shared, admin, _dir) = app();
        let create = r#"{"publisher_key":"live_stats","stats_key":"sts_stats123","player_keys":["play_stats"]}"#;
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", create).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());

        let (status, body) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri("/api/v1/stats")
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let entries = list.as_array().unwrap();
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["stream_id"], id, "{body}");
        assert_eq!(entries[0]["schema"], "stats.v1", "{body}");
        assert!(entries[0].get("publisher").is_none(), "{body}");
        assert!(!body.contains("live_stats"), "{body}");
    }

    #[tokio::test]
    async fn a_duplicate_publisher_key_is_a_conflict() {
        let (app, _, admin, _dir) = app();
        let mut statuses = Vec::new();
        for _ in 0..2 {
            let mut req = with_conn(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}"))
                    .header("content-type", "application/json"),
            );
            *req.body_mut() = Body::from(r#"{"publisher_key":"live_dup"}"#);
            statuses.push(call(&app, req).await.0);
        }
        assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    }

    #[tokio::test]
    async fn a_deleted_streams_publisher_player_and_stats_keys_can_be_created_again() {
        let (app, _, admin, _dir) = app();
        let create = r#"{"publisher_key":"live_again","stats_key":"sts_again123","player_keys":[{"player_key":"play_again","stats_key":"sts_player123"}]}"#;
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", create).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();

        let uri = format!("/api/v1/streams/{id}");
        let (status, body) = send_json(&app, &admin, "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", create).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "a deleted stream's keys must be usable again: {body}"
        );
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            created["id"].as_i64(),
            Some(id),
            "the inactive row is reused: {body}"
        );
        assert_eq!(created["publisher_key"], "live_again", "{body}");
        assert_eq!(created["stats_key"], "sts_again123", "{body}");
        assert_eq!(created["player_keys"], serde_json::json!(["play_again"]));
        assert_eq!(created["player_stats_keys"]["play_again"], "sts_player123");
    }

    #[tokio::test]
    async fn stats_without_a_key_is_404_not_401() {
        let (app, _, _, _dir) = app();
        let (status, _) = call(&app, with_conn(Request::builder().uri("/stats"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stats_with_a_wrong_key_is_404() {
        let (app, _, _, _dir) = app();
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=sts_wrong")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_read_only_key_cannot_create_a_stream() {
        let (app, shared, admin, _dir) = app();
        let (_, readonly) = shared
            .store
            .create_api_key("ro", Permissions::Read)
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {}", readonly.plaintext))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(r#"{"publisher_key":"x"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let _ = admin;
    }

    #[tokio::test]
    async fn a_new_api_key_is_returned_once_and_never_listed_again() {
        let (app, _, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/api-keys")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(r#"{"name":"ci","permissions":"read"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("\"key\":\"ak_"), "{body}");

        let req = with_conn(
            Request::builder()
                .uri("/api/v1/api-keys")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, list) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list.contains("\"name\":\"ci\""));
        assert!(
            !list.contains("ak_"),
            "the key itself must never be listed: {list}"
        );
    }

    #[tokio::test]
    async fn the_key_list_shows_a_use_stored_after_the_last_reload() {
        let (app, shared, admin, _dir) = app();
        let list = async || {
            let req = with_conn(
                Request::builder()
                    .uri("/api/v1/api-keys")
                    .header("authorization", format!("Bearer {admin}")),
            );
            let (_, body) = call(&app, req).await;
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        list().await;
        assert!(shared.store.audit().flush());
        assert!(list().await[0]["last_used"].is_string());
    }

    #[tokio::test]
    async fn a_new_api_key_answers_with_the_id_it_is_listed_and_deleted_by() {
        let (app, _, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/api-keys")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(r#"{"name":"panel","permissions":"write"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id = created["id"].as_i64().unwrap();
        assert!(id > 0, "the response carries the real row id: {body}");

        let req = with_conn(
            Request::builder()
                .uri("/api/v1/api-keys")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (_, list) = call(&app, req).await;
        let list: serde_json::Value = serde_json::from_str(&list).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["name"] == "panel")
            .unwrap();
        assert_eq!(listed["id"].as_i64(), Some(id));

        let req = with_conn(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/api-keys/{id}"))
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    #[tokio::test]
    async fn metrics_are_served_as_prometheus_text() {
        let (app, _, _, _dir) = app();
        let (status, body) = call(&app, with_conn(Request::builder().uri("/metrics"))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("# TYPE srt_server_up gauge"), "{body}");
    }

    #[tokio::test]
    async fn api_requests_are_written_to_the_access_log() {
        let (app, shared, admin, _dir) = app();
        let req = with_conn(
            Request::builder()
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, _) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        // The middleware writes after the response, so give it a moment.
        for _ in 0..50 {
            let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM access_logs WHERE endpoint = '/api/v1/streams'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if n >= 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the request never reached the access log");
    }

    #[tokio::test]
    async fn an_unauthenticated_api_call_is_logged_without_a_key() {
        let (app, shared, _, _dir) = app();
        let (status, _) = call(&app, with_conn(Request::builder().uri("/api/v1/streams"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        for _ in 0..50 {
            let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM access_logs WHERE endpoint = '/api/v1/streams' AND api_key_id IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if n >= 1 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("an unauthenticated request must still be logged");
    }

    #[tokio::test]
    async fn health_and_metrics_are_not_in_the_audit_trail() {
        let (app, shared, _, _dir) = app();
        let _ = call(&app, with_conn(Request::builder().uri("/healthz"))).await;
        let _ = call(&app, with_conn(Request::builder().uri("/metrics"))).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM access_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "operational endpoints must not fill the audit table");
    }

    #[test]
    fn average_kbps_is_unknown_in_the_first_second() {
        assert_eq!(
            average_kbps(10_000, std::time::Duration::from_millis(999)),
            None
        );
    }

    #[test]
    fn average_kbps_is_bits_over_the_publishers_uptime() {
        // 2.5 Mbit/s for 4 s: 1_250_000 bytes.
        assert_eq!(
            average_kbps(1_250_000, std::time::Duration::from_secs(4)),
            Some(2500)
        );
    }

    #[test]
    fn srtla_link_statistics_reach_the_api_shape() {
        use srtla::receiver::{ACK_EVERY, LinkState, LinkStats};

        let active = stats_to_link_stats(&LinkStats {
            link_id: 0x0a1b2c3d,
            state: LinkState::Active,
            age_ms: 10,
            uptime_ms: 60_000,
            retrans_pkts: 2,
            rtt_ms: Some(41.0),
            duplicate_pkts: 3,
            throughput_kbit_s: Some(1200.0),
            unique_kbit_s: Some(900.0),
            share_pct: Some(75.0),
            jitter_ms: Some(0.25),
            owd_rel_ms: Some(7),
            ack_stride: ACK_EVERY,
        });
        assert_eq!(
            active.link_id, "0a1b2c3d",
            "the id is a hash, never an address"
        );
        assert_eq!(active.state, "active");
        assert!(!active.stale);
        assert_eq!(active.uptime_s, 60);
        assert_eq!(active.retrans_pkts, 2);
        assert_eq!(active.dup_pkts, 3);
        assert_eq!(active.throughput_kbps, Some(1200));
        assert_eq!(active.unique_kbps, Some(900));
        assert_eq!(active.share_pct, Some(75.0));
        assert_eq!(active.jitter_ms, Some(0.25));
        assert_eq!(active.owd_rel_ms, Some(7.0));
        assert_eq!(active.rtt_est_ms, Some(41.0));
        assert_eq!(active.rtt_est_method.as_deref(), Some("keepalive"));

        // A stale link is labelled as such so a consumer cannot mistake a frozen
        // value for a current one.
        let stale = stats_to_link_stats(&LinkStats {
            link_id: 1,
            state: LinkState::Stale,
            age_ms: 12_000,
            uptime_ms: 5_000,
            retrans_pkts: 0,
            rtt_ms: None,
            duplicate_pkts: 0,
            throughput_kbit_s: None,
            unique_kbit_s: None,
            share_pct: None,
            jitter_ms: None,
            owd_rel_ms: None,
            ack_stride: ACK_EVERY,
        });
        assert_eq!(stale.state, "stale");
        assert!(stale.stale);
        assert_eq!(stale.jitter_ms, None);
        assert_eq!(stale.unique_kbps, None);
        assert_eq!(stale.share_pct, None);
        assert_eq!(stale.age_ms, 12_000, "age is still meaningful");
    }

    #[tokio::test]
    async fn a_token_key_resolves_on_the_stats_path_route() {
        let (app, shared, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        // The OpenRTMP/OpenIRL style: one opaque token.
        *req.body_mut() = Body::from(r#"{"publisher_key":"live_hsgif789"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let key = body
            .split("\"stats_key\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap()
            .to_string();
        shared.auth.reload(shared.store.snapshot());

        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/live_hsgif789?key={key}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={key}"))),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the key-only form must work as well"
        );
        // No flag: this server's own format, the one a new adapter would read.
        assert!(body.contains("\"schema\":\"stats.v1\""), "{body}");

        // Format selection: the OpenIRL shape has no `publishers` map, the SLS
        // shape (the default) does. The stream is offline here, so OpenIRL
        // answers the offline message instead of a publisher object.
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={key}&openirlstats"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("not streaming"), "{body}");
        assert!(!body.contains("\"publishers\""), "{body}");
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={key}&slsstats"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"publishers\""), "{body}");
    }

    #[tokio::test]
    async fn creating_a_stream_without_a_key_generates_a_token() {
        let (app, _, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        // No publisher_key: the server generates one, OpenRTMP/OpenIRL style.
        *req.body_mut() = Body::from(r#"{"name":"generated"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("live_"), "expected a token key: {body}");
        assert!(
            !body.contains("publisher_key\":\"live_") || !body.contains('/'),
            "a generated key must not be a path: {body}"
        );
        assert!(body.contains("\"stats_key\":\"sts_"), "{body}");
    }

    #[tokio::test]
    async fn a_key_with_a_comma_is_rejected() {
        let (app, _, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        // A comma is reserved inside an SRT stream id.
        *req.body_mut() = Body::from(r#"{"publisher_key":"bad,key"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("reserved"), "{body}");
    }

    /// NOALBS asks once a second and reads a 429 as offline.
    #[test]
    fn five_noalbs_behind_one_address_stay_under_the_default_stats_limit() {
        let limiter = RateLimiter::new();
        let limit = crate::config::ApiConfig::default().rate_limit_stats;
        let ip = IpAddr::from([192, 0, 2, 1]);
        let start = Instant::now();
        for second in 0..600 {
            let now = start + std::time::Duration::from_secs(second);
            for _ in 0..5 {
                assert!(
                    limiter.allow(ip, Class::Stats, limit, now),
                    "second {second}"
                );
            }
        }
    }

    #[tokio::test]
    async fn the_api_rate_limit_is_enforced_and_reports_429() {
        let (_app, shared, admin, _dir) = app();
        // Lower the limit at runtime, exactly as a SIGHUP would.
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.rate_limit = 2;
        shared.api_runtime.store(Arc::new(runtime));
        let app = router(shared);
        let mut statuses = Vec::new();
        for _ in 0..4 {
            let req = with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}")),
            );
            let (status, _) = call(&app, req).await;
            statuses.push(status);
        }
        assert_eq!(statuses[0], StatusCode::OK, "{statuses:?}");
        assert!(
            statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
            "a request past the limit must be throttled: {statuses:?}"
        );
    }

    #[tokio::test]
    async fn a_rate_limited_request_is_not_written_to_the_access_log() {
        let (_app, shared, admin, _dir) = app();
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.rate_limit = 1;
        shared.api_runtime.store(Arc::new(runtime));
        let app = router(Arc::clone(&shared));
        let mut statuses = Vec::new();
        for _ in 0..2 {
            let req = with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}")),
            );
            statuses.push(call(&app, req).await.0);
        }
        assert_eq!(
            statuses,
            [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS],
            "{statuses:?}"
        );
        assert!(shared.store.audit().flush());
        let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT status FROM access_logs WHERE endpoint = '/api/v1/streams' ORDER BY id",
            )
            .unwrap();
        let logged: Vec<u16> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            logged,
            [200],
            "over-limit requests must not reach the access log"
        );
    }

    #[tokio::test]
    async fn the_rate_limit_keys_on_the_forwarded_client_when_trusted() {
        let (_app, shared, admin, _dir) = app();
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.rate_limit = 1;
        runtime.trust_forwarded_for = true;
        shared.api_runtime.store(Arc::new(runtime));
        let app = router(shared);
        let request = |forwarded: &str| {
            with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}"))
                    .header("x-forwarded-for", forwarded),
            )
        };
        // Behind a proxy every request shares its address; the buckets must be
        // the clients' or one client exhausts the limit for all of them.
        for forwarded in ["198.51.100.1", "198.51.100.2"] {
            let (status, _) = call(&app, request(forwarded)).await;
            assert_eq!(status, StatusCode::OK, "{forwarded}");
        }
        // The same client has spent its token.
        let (status, _) = call(&app, request("198.51.100.1")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn a_client_cannot_evade_the_rate_limit_by_prefixing_x_forwarded_for() {
        let (_app, shared, admin, _dir) = app();
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.rate_limit = 1;
        runtime.trust_forwarded_for = true;
        shared.api_runtime.store(Arc::new(runtime));
        let app = router(shared);
        let request = |forwarded: &str| {
            with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}"))
                    .header("x-forwarded-for", forwarded),
            )
        };
        // A proxy appends the address it saw: the left part is the client's own
        // claim and must not select the bucket.
        let (status, _) = call(&app, request("203.0.113.99, 198.51.100.1")).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&app, request("203.0.113.100, 198.51.100.1")).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "the appended address is the client, not the spoofable prefix"
        );
    }

    #[tokio::test]
    async fn the_last_x_forwarded_for_line_is_the_proxys() {
        let (_app, shared, _admin, _dir) = app();
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.rate_limit = 1;
        runtime.trust_forwarded_for = true;
        shared.api_runtime.store(Arc::new(runtime));
        let app = router(shared);
        // Some proxies add a header line instead of extending the client's.
        let request = |claimed: &str| {
            with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("x-forwarded-for", claimed)
                    .header("x-forwarded-for", "198.51.100.1"),
            )
        };
        let (status, _) = call(&app, request("203.0.113.99")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(&app, request("203.0.113.100")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn a_read_key_sees_stream_and_player_keys_only_masked() {
        let (app, shared, admin, _dir) = app();
        let (id, _) = shared
            .store
            .create_stream("live_abcdefgh", None, None, None, 1, None, None)
            .unwrap();
        shared
            .store
            .set_player_keys_generated(id, &["play_abcdefgh"])
            .unwrap();
        let token = |permissions| {
            let (_, key) = shared.store.create_api_key("test", permissions).unwrap();
            key.plaintext
        };
        let (read, write) = (token(Permissions::Read), token(Permissions::Write));
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(id, "live_abcdefgh");
        shared.registry.set_publisher(
            &entry,
            test_publisher_session(id, "live_abcdefgh", None, None),
        );
        let ip = "127.0.0.1".parse().unwrap();
        shared
            .registry
            .add_player(&entry, "play_abcdefgh", ip, 120, 0, 10)
            .unwrap();
        for path in [
            "/api/v1/streams".to_string(),
            format!("/api/v1/streams/{id}"),
            "/api/v1/sessions".to_string(),
            format!("/api/v1/sessions/{id}"),
        ] {
            for (token, visible) in [(&read, false), (&write, true), (&admin, true)] {
                let request = Request::builder()
                    .uri(&path)
                    .header("authorization", format!("Bearer {token}"));
                let (status, body) = call(&app, with_conn(request)).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                assert_eq!(body.contains("live_abcdefgh"), visible, "{path}: {body}");
                assert!(body.contains("live_abcd"), "{path}: {body}");
                assert_eq!(body.contains("play_abcdefgh"), visible, "{path}: {body}");
                assert!(body.contains("play_abcd"), "{path}: {body}");
            }
        }
    }

    #[tokio::test]
    async fn the_privacy_settings_apply_to_sessions_streams_and_the_access_log() {
        let (app, shared, admin, _dir) = app();
        let (id, _) = shared
            .store
            .create_stream("live_abcdefgh", None, None, None, 1, None, None)
            .unwrap();
        let (_, read) = shared
            .store
            .create_api_key("test", Permissions::Read)
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(id, "live_abcdefgh");
        shared.registry.set_publisher(
            &entry,
            test_publisher_session(id, "live_abcdefgh", None, None),
        );
        let get = |path: String, token: &str| {
            let request = Request::builder()
                .uri(path)
                .header("authorization", format!("Bearer {token}"));
            call(&app, with_conn(request))
        };
        let session = || format!("/api/v1/sessions/{id}");
        let full_ip = entry.publisher.read().as_ref().unwrap().peer_ip.to_string();
        assert!(get(session(), &admin).await.1.contains(&full_ip));

        shared.registry.set_privacy(crate::config::PrivacyConfig {
            ip_addresses: crate::config::IpDisplay::HideLastTwo,
            keys: crate::config::KeyDisplay::Full,
        });
        for path in [session(), "/api/v1/sessions".to_string()] {
            let (_, body) = get(path, &admin).await;
            assert!(!body.contains(&full_ip), "{body}");
            assert!(body.contains(".0.0\""), "{body}");
        }
        for path in [session(), format!("/api/v1/streams/{id}")] {
            let (_, body) = get(path, &read.plaintext).await;
            assert!(body.contains("live_abcdefgh"), "{body}");
        }

        shared.store.audit().flush();
        let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
        let stored: String = conn
            .query_row(
                "SELECT ip_address FROM access_logs ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.ends_with(".0.0"), "{stored}");
        assert_eq!(
            entry.publisher.read().as_ref().unwrap().peer_ip.to_string(),
            full_ip,
            "the takeover check keeps the full address"
        );
    }

    #[tokio::test]
    async fn readiness_fails_while_the_srtla_receiver_does_not_work() {
        let (router_of_app, shared, _admin, _dir) = app();
        drop(router_of_app);
        let mut shared = Arc::into_inner(shared).unwrap();
        let status = Arc::new(crate::srtla_glue::SrtlaStatus::default());
        shared.srtla = Some(Arc::clone(&status));
        let app = router(Arc::new(shared));
        let ready = || call(&app, with_conn(Request::builder().uri("/readyz")));
        assert_eq!(ready().await.0, StatusCode::OK);
        status.set_failed(true);
        assert_eq!(ready().await.0, StatusCode::SERVICE_UNAVAILABLE);
        status.set_failed(false);
        assert_eq!(ready().await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unknown_route_is_404() {
        let (app, _, admin, _dir) = app();
        let req = with_conn(
            Request::builder()
                .uri("/api/v1/nope")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, _) = call(&app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn kicking_an_unknown_session_is_404() {
        let (app, _, admin, _dir) = app();
        let req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sessions/999/kick")
                .header("authorization", format!("Bearer {admin}")),
        );
        let (status, _) = call(&app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn replacing_the_player_list_disconnects_removed_players() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_players_remove","player_keys":["play_keep1","play_remove1"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(id, "live_players_remove");
        *entry.state.write() = StreamState::Live;
        let ip = "127.0.0.1".parse().unwrap();
        let kept = shared
            .registry
            .add_player(&entry, "play_keep1", ip, 1000, 0, 10)
            .unwrap();
        let removed = shared
            .registry
            .add_player(&entry, "play_remove1", ip, 1000, 0, 10)
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players"),
            r#"{"player_keys":["play_keep1"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            removed.kick.load(std::sync::atomic::Ordering::Relaxed),
            "a removed player key must close its running session"
        );
        assert!(
            !kept.kick.load(std::sync::atomic::Ordering::Relaxed),
            "a kept player key must stay connected"
        );
    }

    #[tokio::test]
    async fn moving_a_player_key_disconnects_its_old_stream_session() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_move_old","player_keys":["play_move1"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let old_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_move_new","player_keys":["play_move_b"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let new_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(old_id, "live_move_old");
        *entry.state.write() = StreamState::Live;
        let old_session = shared
            .registry
            .add_player(
                &entry,
                "play_move1",
                "127.0.0.1".parse().unwrap(),
                1000,
                0,
                10,
            )
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "PUT",
            &format!("/api/v1/streams/{new_id}/players/play_move1?move=1"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(
            old_session.kick.load(std::sync::atomic::Ordering::Relaxed),
            "moving a player key must close its session on the old stream"
        );
    }

    #[tokio::test]
    async fn revoking_a_legacy_alias_kicks_the_publisher_that_used_it() {
        let (app, shared, admin, _dir) = app_with_compatibility(true);
        let bearer = format!("Bearer {admin}");
        let create = Request::builder()
            .method("POST")
            .uri("/api/v1/streams")
            .header("authorization", &bearer)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"publisher_key":"live_alias_kick","player_keys":[],"publisher_aliases":["group/kick1"]}"#,
            ))
            .unwrap();
        let (status, body) = call(&app, attach_conn(create)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let list = Request::builder()
            .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(list)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let alias_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()[0]["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(id, "live_alias_kick");
        *entry.state.write() = StreamState::Live;
        let session = test_publisher_session(id, "live_alias_kick", Some(alias_id), None);
        shared.registry.set_publisher(&entry, Arc::clone(&session));
        let delete = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/streams/{id}/publisher-aliases/{alias_id}"))
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(delete)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert!(
            session.kick.load(std::sync::atomic::Ordering::Relaxed),
            "a publisher authenticated by the revoked alias must be kicked"
        );
    }

    #[tokio::test]
    async fn changing_a_passphrase_kicks_the_running_publisher() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_pass_kick","player_keys":["play_pass1"],"passphrase":"old-passphrase-12345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let old_passphrase_enc = shared
            .auth
            .snapshot()
            .streams()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.passphrase_enc.clone());
        assert!(
            old_passphrase_enc.is_some(),
            "the stream needs a passphrase"
        );
        let entry = shared.registry.entry(id, "live_pass_kick");
        *entry.state.write() = StreamState::Live;
        let publisher = test_publisher_session(id, "live_pass_kick", None, old_passphrase_enc);
        shared
            .registry
            .set_publisher(&entry, Arc::clone(&publisher));
        let player = shared
            .registry
            .add_player(
                &entry,
                "play_pass1",
                "127.0.0.1".parse().unwrap(),
                1000,
                0,
                10,
            )
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "PATCH",
            &format!("/api/v1/streams/{id}"),
            r#"{"passphrase":"new-passphrase-12345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            publisher.kick.load(std::sync::atomic::Ordering::Relaxed),
            "changing the passphrase must disconnect the running publisher"
        );
        assert!(
            !player.kick.load(std::sync::atomic::Ordering::Relaxed),
            "changing the passphrase must not disconnect players"
        );
    }

    #[tokio::test]
    async fn an_unchanged_passphrase_keeps_the_publisher_connected() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_pass_same","passphrase":"same-passphrase-12345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let old_passphrase_enc = shared
            .auth
            .snapshot()
            .streams()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.passphrase_enc.clone());
        let entry = shared.registry.entry(id, "live_pass_same");
        *entry.state.write() = StreamState::Live;
        let publisher = test_publisher_session(id, "live_pass_same", None, old_passphrase_enc);
        shared
            .registry
            .set_publisher(&entry, Arc::clone(&publisher));
        let (status, body) = send_json(
            &app,
            &admin,
            "PATCH",
            &format!("/api/v1/streams/{id}"),
            r#"{"passphrase":"same-passphrase-12345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !publisher.kick.load(std::sync::atomic::Ordering::Relaxed),
            "re-sending the same passphrase must not disconnect the publisher"
        );
        let stale = test_publisher_session(id, "live_pass_same", None, Some(vec![9, 9, 9]));
        shared.registry.set_publisher(&entry, Arc::clone(&stale));
        let (status, body) = send_json(
            &app,
            &admin,
            "PATCH",
            &format!("/api/v1/streams/{id}"),
            r#"{"passphrase":"same-passphrase-12345"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            stale.kick.load(std::sync::atomic::Ordering::Relaxed),
            "a publisher on a revoked revision is kicked even when the retry changes nothing"
        );
    }

    #[tokio::test]
    async fn a_webhook_with_an_unknown_event_is_refused() {
        let (app, _, admin, _dir) = app();
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() =
            Body::from(r#"{"url":"https://example.invalid/h","events":"stream.lie"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused() {
        let (app, _, admin, _dir) = app();
        let big = "x".repeat(200_000);
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(format!("{{\"publisher_key\":\"{big}\"}}"));
        let (status, _) = call(&app, req).await;
        assert!(status.is_client_error(), "{status}");
    }

    #[tokio::test]
    async fn the_stats_key_route_rejects_a_mismatched_publisher() {
        let (app, shared, admin, _dir) = app();
        // Create a stream and capture its stats key from the response.
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(r#"{"publisher_key":"live_a"}"#);
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let key = body
            .split("\"stats_key\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap()
            .to_string();
        shared.auth.reload(shared.store.snapshot());

        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={key}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/live_other?key={key}"))),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn send_json(
        app: &Router,
        admin: &str,
        method: &str,
        uri: &str,
        json: &str,
    ) -> (StatusCode, String) {
        let mut req = with_conn(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json"),
        );
        *req.body_mut() = Body::from(json.to_string());
        call(app, req).await
    }

    fn field(body: &str, name: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v[name].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn generated_keys_are_live_play_and_sts() {
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(field(&body, "publisher_key").starts_with("live_"), "{body}");
        assert!(field(&body, "stats_key").starts_with("sts_"), "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let players = v["player_keys"].as_array().unwrap();
        assert_eq!(players.len(), 1, "one player key is generated: {body}");
        assert!(players[0].as_str().unwrap().starts_with("play_"), "{body}");
    }

    #[tokio::test]
    async fn an_empty_player_list_creates_a_stream_without_players() {
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"player_keys":[]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("\"player_keys\":[]"), "{body}");
    }

    #[tokio::test]
    async fn manual_keys_need_no_prefix() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"mine","stats_key":"mystatskey","player_keys":["watch1","watch1-low"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(field(&body, "publisher_key"), "mine");
        assert_eq!(field(&body, "stats_key"), "mystatskey");
        assert!(body.contains("\"watch1-low\""), "{body}");
        shared.auth.reload(shared.store.snapshot());
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=mystatskey")),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the supplied stats key must work: {body}"
        );
        // A prefixed own key is just as fine.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_mine","stats_key":"sts_mystatskey1","player_keys":["play_mine"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn manual_keys_that_break_a_stream_id_are_rejected() {
        let (app, _, admin, _dir) = app();
        for (json, reason) in [
            (r#"{"publisher_key":"a/b"}"#, "token"),
            (r#"{"player_keys":["play/feed1"]}"#, "token"),
            (r#"{"player_keys":["a,b"]}"#, "reserved"),
            (r#"{"stats_key":"short"}"#, "at least"),
            (r#"{"stats_key":"has space1"}"#, "whitespace"),
        ] {
            let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", json).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{json}: {body}");
            assert!(body.contains(reason), "{json}: {body}");
        }
        // Nothing was created by the rejected requests.
        let (_, body) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri("/api/v1/streams")
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert_eq!(body, "[]");
    }

    #[tokio::test]
    async fn a_taken_player_key_is_a_conflict_and_creates_nothing() {
        let (app, _, admin, _dir) = app();
        let (status, _) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_one","player_keys":["play_shared"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_two","player_keys":["play_shared"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        // live_two must not exist without its players.
        let (status, _) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_two","player_keys":["play_two"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn putting_a_player_is_idempotent_and_keeps_its_stats_key() {
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_put"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let uri = format!("/api/v1/streams/{id}/players/play_put");

        let (status, body) = send_json(&app, &admin, "PUT", &uri, "").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let first = field(&body, "stats_key");
        assert!(first.starts_with("sts_"), "{body}");

        // Again: 200, no new key, the old one still resolves.
        let (status, body) = send_json(&app, &admin, "PUT", &uri, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"stats_key\":null"), "{body}");
        for key in [first.as_str(), "play_put"] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key={key}"))),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{key}");
        }

        // A supplied key replaces it; the old one stops working.
        let (status, body) = send_json(
            &app,
            &admin,
            "PUT",
            &uri,
            r#"{"stats_key":"sts_putmyown1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(field(&body, "stats_key"), "sts_putmyown1");
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={first}"))),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_player_of_another_stream_needs_move() {
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_owner","player_keys":[{"player_key":"play_shared","stats_key":"sts_sharedkey1"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let owner = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let (_, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_mover"}"#,
        )
        .await;
        let target = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let uri = format!("/api/v1/streams/{target}/players/play_shared");

        // Without move: 409, nothing changes.
        let (status, body) = send_json(&app, &admin, "PUT", &uri, "").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // With move=1: moved, keeps its stats key.
        let (status, body) = send_json(&app, &admin, "PUT", &format!("{uri}?move=1"), "").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("\"stats_key\":null"), "{body}");
        let header = format!("Bearer {admin}");
        let (_, view) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri(format!("/api/v1/streams/{owner}"))
                    .header("authorization", &header),
            ),
        )
        .await;
        assert!(!view.contains("play_shared"), "{view}");
        let (_, view) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri(format!("/api/v1/streams/{target}"))
                    .header("authorization", &header),
            ),
        )
        .await;
        assert!(view.contains("play_shared"), "{view}");
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=sts_sharedkey1")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // The move is done; repeating the PUT is the idempotent case.
        let (status, _) = send_json(&app, &admin, "PUT", &uri, "").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn deleting_one_player_leaves_the_other() {
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_del","player_keys":["play_del1","play_del2"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let uri = format!("/api/v1/streams/{id}/players/play_del1");
        let (status, body) = send_json(&app, &admin, "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (_, view) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri(format!("/api/v1/streams/{id}"))
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert!(
            !view.contains("play_del1") && view.contains("play_del2"),
            "{view}"
        );
        let (status, _) = send_json(&app, &admin, "DELETE", &uri, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn two_parallel_player_adds_keep_both() {
        let (app, _, admin, _dir) = app();
        let (_, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_par"}"#,
        )
        .await;
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let a = format!("/api/v1/streams/{id}/players/play_par_a");
        let b = format!("/api/v1/streams/{id}/players/play_par_b");
        let (one, two) = tokio::join!(
            send_json(&app, &admin, "PUT", &a, ""),
            send_json(&app, &admin, "PUT", &b, ""),
        );
        assert_eq!(one.0, StatusCode::CREATED, "{}", one.1);
        assert_eq!(two.0, StatusCode::CREATED, "{}", two.1);
        let (_, view) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri(format!("/api/v1/streams/{id}"))
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert!(
            view.contains("play_par_a") && view.contains("play_par_b"),
            "one add must not overwrite the other: {view}"
        );
    }

    #[tokio::test]
    async fn a_taken_stats_key_is_a_conflict() {
        let (app, _, admin, _dir) = app();
        let one = r#"{"publisher_key":"live_one","stats_key":"sts_samestats1"}"#;
        let two = r#"{"publisher_key":"live_two","stats_key":"sts_samestats1"}"#;
        assert_eq!(
            send_json(&app, &admin, "POST", "/api/v1/streams", one)
                .await
                .0,
            StatusCode::CREATED
        );
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", two).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn the_player_list_is_validated_and_can_be_generated() {
        let (app, _, admin, _dir) = app();
        let (_, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let uri = format!("/api/v1/streams/{id}/players");
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &uri,
            r#"{"player_keys":["play/feed1"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &uri,
            r#"{"player_keys":["play_feed1","play_feed1-low"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("play_feed1-low"), "{body}");
        let (status, body) = send_json(&app, &admin, "POST", &uri, "{}").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"player_keys\":[\"play_"), "{body}");
        let (status, _) =
            send_json(&app, &admin, "POST", "/api/v1/streams/999/players", "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_stats_key_can_be_rotated_to_a_generated_or_own_key() {
        let (app, shared, admin, _dir) = app();
        let (_, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let old = field(&body, "stats_key");
        let uri = format!("/api/v1/streams/{id}/rotate-stats-key");
        // No body: a generated key, as before.
        let mut req = with_conn(
            Request::builder()
                .method("POST")
                .uri(&uri)
                .header("authorization", format!("Bearer {admin}")),
        );
        *req.body_mut() = Body::empty();
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let generated = field(&body, "stats_key");
        assert!(generated.starts_with("sts_") && generated != old, "{body}");
        // An own key.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &uri,
            r#"{"stats_key":"sts_rotatedown1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(field(&body, "stats_key"), "sts_rotatedown1");
        let (status, _) = send_json(&app, &admin, "POST", &uri, r#"{"stats_key":"short"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        shared.auth.reload(shared.store.snapshot());
        for (key, expected) in [
            (old.as_str(), StatusCode::NOT_FOUND),
            (generated.as_str(), StatusCode::NOT_FOUND),
            ("sts_rotatedown1", StatusCode::OK),
        ] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key={key}"))),
            )
            .await;
            assert_eq!(status, expected, "{key}");
        }
    }

    #[tokio::test]
    async fn every_player_gets_its_own_stats_key_shown_once_and_only_as_a_hint() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_ps1","player_keys":["play_ps1","play_ps2"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id = created["id"].as_i64().unwrap();
        let p1 = created["player_stats_keys"]["play_ps1"]
            .as_str()
            .unwrap()
            .to_string();
        let p2 = created["player_stats_keys"]["play_ps2"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(p1.starts_with("sts_") && p2.starts_with("sts_"), "{body}");
        assert_ne!(p1, p2, "each player gets its own key");
        let stream_stats = created["stats_key"].as_str().unwrap().to_string();

        // The stream stats key, a player stats key and the player key all
        // resolve to the stream.
        for key in [stream_stats.as_str(), p1.as_str(), "play_ps1"] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key={key}"))),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{key}");
        }
        // And every format accepts a player key.
        for flag in ["slsstats", "openirlstats"] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key=play_ps1&{flag}"))),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{flag}");
        }

        // api.player_key_as_stats_key = false refuses only the player key.
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.player_key_as_stats_key = false;
        shared.api_runtime.store(Arc::new(runtime));
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=play_ps1")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={p1}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the player stats key still works");

        // GET shows the hint, never the key.
        let (status, body) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri(format!("/api/v1/streams/{id}"))
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.contains(&p1) && !body.contains(&p2),
            "a stats key must never be returned again: {body}"
        );
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        let hints = view["player_stats_key_hints"].as_array().unwrap();
        assert_eq!(hints.len(), 2);
        let hint = hints
            .iter()
            .find(|h| h["player_key"] == "play_ps1")
            .unwrap()["stats_key_hint"]
            .as_str()
            .unwrap();
        assert_eq!(hint, &p1.strip_prefix("sts_").unwrap()[..4]);
    }

    #[tokio::test]
    async fn a_player_stats_key_is_rotated_and_dropped_with_its_player() {
        let (app, _shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_r1","player_keys":[{"player_key":"play_r1","stats_key":"sts_myownplayer1"},{"player_key":"play_r2"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id = created["id"].as_i64().unwrap();
        assert_eq!(created["player_stats_keys"]["play_r1"], "sts_myownplayer1");
        let r2 = created["player_stats_keys"]["play_r2"]
            .as_str()
            .unwrap()
            .to_string();

        let uri = format!("/api/v1/streams/{id}/players/play_r1/rotate-stats-key");
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &uri,
            r#"{"stats_key":"sts_rotated1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(field(&body, "stats_key"), "sts_rotated1");
        // No body: a generated key.
        let (status, body) = send_json(&app, &admin, "POST", &uri, "{}").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rotated = field(&body, "stats_key");
        assert!(
            rotated.starts_with("sts_") && rotated != "sts_rotated1",
            "{body}"
        );
        let (status, _) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players/play_none/rotate-stats-key"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A supplied key that duplicates a kept player's key is a 400, not a
        // store-level 409 after a partial write.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players"),
            &format!(
                r#"{{"player_keys":[{{"player_key":"play_r1","stats_key":"{r2}"}},"play_r2"]}}"#
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // The replaced keys are gone, the player key and the other player stay.
        for (key, expected) in [
            ("sts_myownplayer1", StatusCode::NOT_FOUND),
            ("sts_rotated1", StatusCode::NOT_FOUND),
            (rotated.as_str(), StatusCode::OK),
            ("play_r1", StatusCode::OK),
            (r2.as_str(), StatusCode::OK),
        ] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key={key}"))),
            )
            .await;
            assert_eq!(status, expected, "{key}");
        }

        // Removing play_r1 from the list invalidates its two keys; play_r2 keeps
        // its stats key because it stays.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players"),
            r#"{"player_keys":["play_r2"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let kept: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            kept["player_stats_keys"].get("play_r2").is_none(),
            "a kept player keeps its key, so nothing is returned for it: {body}"
        );
        for (key, expected) in [
            (rotated.as_str(), StatusCode::NOT_FOUND),
            ("play_r1", StatusCode::NOT_FOUND),
            (r2.as_str(), StatusCode::OK),
            ("play_r2", StatusCode::OK),
        ] {
            let (status, _) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats?key={key}"))),
            )
            .await;
            assert_eq!(status, expected, "{key}");
        }
    }

    #[tokio::test]
    async fn a_player_key_with_a_slash_is_addressed_percent_encoded() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_slash"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        // The SLS import carries player keys unchanged, so `play/feed1` can
        // exist even though a newly created key may not contain a slash.
        shared
            .store
            .set_player_keys_generated(id, &["play/feed1"])
            .unwrap();
        shared.auth.reload(shared.store.snapshot());

        // A raw slash is a path separator and does not reach the route...
        let (status, _) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players/play/feed1/rotate-stats-key"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // ...`%2F` keeps it one segment, and the extractor decodes it again.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players/play%2Ffeed1/rotate-stats-key"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(field(&body, "stats_key").starts_with("sts_"), "{body}");
    }

    #[tokio::test]
    async fn an_empty_patch_is_a_no_op_and_a_missing_stream_is_404() {
        let (app, _, admin, _dir) = app();
        let (_, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        // "Any subset" includes the empty one: it must not claim the stream is gone.
        let (status, body) = send_json(
            &app,
            &admin,
            "PATCH",
            &format!("/api/v1/streams/{id}"),
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = send_json(&app, &admin, "PATCH", "/api/v1/streams/999", "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_key_that_another_stream_uses_in_another_role_is_a_conflict() {
        // docs/API.md: "A publisher key, player key or stats key that another
        // stream already uses answers 409" - across roles too, because a player
        // key is a stats key and every key is one token in the same handshake.
        let (app, _, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_one","player_keys":["play_shared"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        for body in [
            // A publisher key equal to another stream's player key.
            r#"{"publisher_key":"play_shared","player_keys":[]}"#,
            // A player key equal to another stream's publisher key.
            r#"{"publisher_key":"live_two","player_keys":["live_one"]}"#,
            // A stats key equal to another stream's publisher key.
            r#"{"publisher_key":"live_three","stats_key":"live_one"}"#,
        ] {
            let (status, answer) = send_json(&app, &admin, "POST", "/api/v1/streams", body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}: {answer}");
        }
    }

    #[tokio::test]
    async fn creating_a_stream_without_a_passphrase_does_not_create_the_passphrase_key() {
        let (app, shared, admin, _dir) = app();
        let key_path = shared.config.database.path.with_extension("key");
        assert!(!key_path.exists());
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(
            !key_path.exists(),
            "a stream without a passphrase must not create streams.key"
        );
        let passphrase = "test-passphrase-".repeat(2);
        let request = format!(r#"{{"passphrase":"{passphrase}"}}"#);
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", &request).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(
            key_path.exists(),
            "the first stored passphrase creates the key file"
        );
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let publisher_key = created["publisher_key"].as_str().unwrap();
        assert!(
            matches!(
                shared
                    .auth
                    .publisher(publisher_key, "127.0.0.1".parse().unwrap(), Instant::now()),
                crate::auth::PublisherAuth::Accepted {
                    passphrase: Some(_),
                    ..
                }
            ),
            "the passphrase stored by the API must be decryptable without a restart"
        );
    }

    #[tokio::test]
    async fn a_supplied_player_key_is_no_longer_validated_once_imported_with_a_slash() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(&app, &admin, "POST", "/api/v1/streams", "{}").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared
            .store
            .set_player_keys_generated(id, &["play/feed1"])
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let (status, body) = send_json(
            &app,
            &admin,
            "PUT",
            &format!("/api/v1/streams/{id}/players/play%2Ffeed1"),
            r#"{"stats_key":"sts_slashkey1"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(field(&body, "stats_key"), "sts_slashkey1");
        let (status, _) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=sts_slashkey1")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn rotating_a_player_stats_key_to_its_current_key_is_idempotent() {
        let (app, _shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_same","player_keys":[{"player_key":"play_same","stats_key":"sts_samekey1"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players/play_same/rotate-stats-key"),
            r#"{"stats_key":"sts_samekey1"}"#,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the player's own current key is not 'another stream': {body}"
        );
        assert_eq!(field(&body, "stats_key"), "sts_samekey1");
    }

    #[tokio::test]
    async fn a_missing_stream_or_resource_is_404_for_delete_and_non_empty_patch() {
        let (app, _shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "PATCH",
            "/api/v1/streams/999",
            r#"{"name":"x"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        for uri in [
            "/api/v1/streams/999",
            "/api/v1/api-keys/999",
            "/api/v1/webhooks/999",
        ] {
            let (status, body) = send_json(&app, &admin, "DELETE", uri, "").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn keys_in_different_roles_must_differ_within_one_request_too() {
        let (app, _, admin, _dir) = app();
        // The new stream is not inserted yet, so neither check sees the other.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"samekey1","stats_key":"samekey1","player_keys":[]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // A player key and its own generated/supplied stats key are separate
        // roles; the player row is not inserted yet when its own key is checked.
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_selfcreate","player_keys":[{"player_key":"play_self1","stats_key":"play_self1"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (_, created) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_selfput","player_keys":[]}"#,
        )
        .await;
        let id = serde_json::from_str::<serde_json::Value>(&created).unwrap()["id"]
            .as_i64()
            .unwrap();
        let (status, body) = send_json(
            &app,
            &admin,
            "PUT",
            &format!("/api/v1/streams/{id}/players/play_self2"),
            r#"{"stats_key":"play_self2"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            &format!("/api/v1/streams/{id}/players"),
            r#"{"player_keys":[{"player_key":"play_self3","stats_key":"play_self3"}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn a_webhook_url_without_a_host_is_refused() {
        let (app, _, admin, _dir) = app();
        for url in ["http://", "http:// bad"] {
            let body = format!(r#"{{"url":"{url}","events":"stream.live"}}"#);
            let (status, answer) = send_json(&app, &admin, "POST", "/api/v1/webhooks", &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {answer}");
        }
    }

    #[tokio::test]
    async fn authenticated_requests_log_the_key_id_and_forwarded_client() {
        let (app, shared, admin, _dir) = app();
        let admin_id = shared
            .auth
            .snapshot()
            .raw_api_keys()
            .into_iter()
            .find(|(_, k)| k.name == "admin")
            .map(|(_, k)| k.id)
            .unwrap();
        let mut runtime = *shared.api_runtime.load().as_ref();
        runtime.trust_forwarded_for = true;
        shared.api_runtime.store(Arc::new(runtime));
        let req = with_conn(
            Request::builder()
                .uri("/api/v1/streams")
                .header("authorization", format!("Bearer {admin}"))
                .header("x-forwarded-for", "198.51.100.23"),
        );
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for _ in 0..50 {
            let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
            let row: Option<(Option<i64>, Option<String>)> = conn
                .query_row(
                    "SELECT api_key_id, ip_address FROM access_logs \
                     WHERE endpoint = '/api/v1/streams' ORDER BY id DESC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if let Some((key_id, ip)) = row {
                assert_eq!(key_id, Some(admin_id));
                assert_eq!(ip.as_deref(), Some("198.51.100.23"));
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the authenticated request never reached the access log");
    }

    #[tokio::test]
    async fn the_openirl_offline_body_matches_openirl_sls() {
        let (app, _shared, admin, _dir) = app();
        let (_, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_off"}"#,
        )
        .await;
        let stats_key = field(&body, "stats_key");
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={stats_key}&openirlstats"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Exactly what SLS 1.5.2 sends: status is set to ok before the
        // publisher lookup, and the route answers 200 for it.
        assert_eq!(
            body,
            r#"{"status":"ok","message":"Publisher is currently not streaming"}"#
        );
    }

    #[tokio::test]
    async fn stats_v1_lists_player_drops_by_session_id_without_player_keys() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_drops","stats_key":"sts_drops123","player_keys":["play_d1","play_d2"]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let entry = shared.registry.entry(id, "live_drops");
        let first = shared
            .registry
            .add_player(&entry, "play_d1", "127.0.0.1".parse().unwrap(), 120, 0, 10)
            .unwrap();
        let second = shared
            .registry
            .add_player(&entry, "play_d2", "127.0.0.1".parse().unwrap(), 120, 0, 10)
            .unwrap();
        first
            .packets_dropped
            .store(7, std::sync::atomic::Ordering::Relaxed);
        second
            .packets_dropped
            .store(0, std::sync::atomic::Ordering::Relaxed);

        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri("/stats?key=sts_drops123")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stats: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(stats["players"], 2, "{body}");
        assert_eq!(
            stats["player_drops"],
            serde_json::json!([
                {"id": 1, "packets_dropped": 7},
                {"id": 2, "packets_dropped": 0}
            ]),
            "{body}"
        );
        assert!(!body.contains("play_d1"), "{body}");
        assert!(!body.contains("play_d2"), "{body}");

        let (status, sessions) = call(
            &app,
            with_conn(
                Request::builder()
                    .uri("/api/v1/sessions")
                    .header("authorization", format!("Bearer {admin}")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{sessions}");
        let sessions: serde_json::Value = serde_json::from_str(&sessions).unwrap();
        assert_eq!(sessions[0]["players"][0]["id"], 1, "{sessions}");
        assert_eq!(sessions[0]["players"][1]["id"], 2, "{sessions}");
        assert_eq!(sessions[0]["players"][0]["packets_dropped"], 7);
    }

    #[tokio::test]
    async fn server_info_reports_legacy_publisher_alias_capabilities() {
        for (enabled, expected) in [(false, false), (true, true)] {
            let (app, _shared, admin, _dir) = app_with_compatibility(enabled);
            let (status, body) = call(
                &app,
                with_conn(
                    Request::builder()
                        .uri("/api/v1/server")
                        .header("authorization", format!("Bearer {admin}")),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body["capabilities"]["legacy_publisher_aliases"],
                serde_json::json!({"supported": true, "enabled": expected}),
                "{body}"
            );
            assert_eq!(
                body["capabilities"]["legacy_stats"],
                serde_json::json!({
                    "supported": true,
                    "enabled": false,
                    "mode": "disabled"
                }),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn server_info_reports_legacy_stats_modes() {
        for mode in [
            LegacyStatsMode::Disabled,
            LegacyStatsMode::LegacySls15,
            LegacyStatsMode::LegacySls10,
        ] {
            let (app, _shared, admin, _dir) = app_with_legacy_modes(false, mode);
            let (status, body) = call(
                &app,
                with_conn(
                    Request::builder()
                        .uri("/api/v1/server")
                        .header("authorization", format!("Bearer {admin}")),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body["capabilities"]["legacy_stats"],
                serde_json::json!({
                    "supported": true,
                    "enabled": mode.is_enabled(),
                    "mode": mode.as_str(),
                }),
                "{mode:?}: {body}"
            );
            assert_eq!(
                body["capabilities"]["legacy_publisher_aliases"],
                serde_json::json!({"supported": true, "enabled": false}),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn legacy_publisher_aliases_are_created_listed_authenticated_and_deleted() {
        let (app, shared, admin, _dir) = app_with_compatibility(true);
        let bearer = format!("Bearer {admin}");
        let create = Request::builder()
            .method("POST")
            .uri("/api/v1/streams")
            .header("authorization", &bearer)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"publisher_key":"live_alias_api","player_keys":[],"publisher_aliases":["srt-handy/live_123456","group/stream1"]}"#,
            ))
            .unwrap();
        let (status, body) = call(&app, attach_conn(create)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let stream: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id = stream["id"].as_i64().unwrap();

        let list = Request::builder()
            .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(list)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let aliases: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(aliases.as_array().unwrap().len(), 2, "{body}");
        assert!(aliases[0]["id"].is_i64(), "{body}");
        assert!(aliases[0]["alias_hint"].as_str().unwrap().starts_with('…'));
        assert!(aliases[0]["created_at"].is_string(), "{body}");
        assert!(!body.contains("srt-handy/live_123456"), "{body}");
        assert!(!body.contains("alias_hash"), "{body}");
        assert!(
            !body.contains(shared.store.hasher().hash("group/stream1").as_str()),
            "{body}"
        );

        let ip = "127.0.0.1".parse().unwrap();
        assert!(matches!(
            shared.auth.publisher("group/stream1", ip, Instant::now()),
            crate::auth::PublisherAuth::Accepted {
                stream_id,
                ref publisher_key,
                publisher_alias_id: Some(_),
                ..
            } if stream_id == id && publisher_key == "live_alias_api"
        ));

        let add = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
            .header("authorization", &bearer)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"alias":"domain/app/stream"}"#))
            .unwrap();
        let (status, body) = call(&app, attach_conn(add)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let third: serde_json::Value = serde_json::from_str(&body).unwrap();
        let third_id = third["id"].as_i64().unwrap();

        for (alias, expected) in [
            ("group/stream1", StatusCode::CONFLICT),
            ("../escape", StatusCode::BAD_REQUEST),
        ] {
            let duplicate = Request::builder()
                .method("POST")
                .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
                .header("authorization", &bearer)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"alias": alias}).to_string()))
                .unwrap();
            let (status, body) = call(&app, attach_conn(duplicate)).await;
            assert_eq!(status, expected, "{alias}: {body}");
        }

        let delete = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/streams/{id}/publisher-aliases/{third_id}"))
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(delete)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert!(matches!(
            shared
                .auth
                .publisher("domain/app/stream", ip, Instant::now()),
            crate::auth::PublisherAuth::UnknownKey
        ));
        assert!(matches!(
            shared.auth.publisher("group/stream1", ip, Instant::now()),
            crate::auth::PublisherAuth::Accepted { .. }
        ));

        let (read_id, read_key) = shared
            .store
            .create_api_key("reader", Permissions::Read)
            .unwrap();
        assert!(read_id > 0);
        shared.auth.reload(shared.store.snapshot());
        let read_list = Request::builder()
            .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
            .header("authorization", format!("Bearer {}", read_key.plaintext))
            .body(Body::empty())
            .unwrap();
        assert_eq!(call(&app, attach_conn(read_list)).await.0, StatusCode::OK);
        let read_add = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/streams/{id}/publisher-aliases"))
            .header("authorization", format!("Bearer {}", read_key.plaintext))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"alias":"read/denied"}"#))
            .unwrap();
        assert_eq!(
            call(&app, attach_conn(read_add)).await.0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn stream_creation_with_a_conflicting_alias_rolls_back_the_stream() {
        let (app, _shared, admin, _dir) = app_with_compatibility(true);
        let bearer = format!("Bearer {admin}");
        let create = |publisher: &str, alias: &str| {
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", &bearer)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "publisher_key": publisher,
                        "player_keys": [],
                        "publisher_aliases": [alias],
                    })
                    .to_string(),
                ))
                .unwrap();
            attach_conn(request)
        };
        let (status, body) = call(&app, create("live_first", "shared/alias")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = call(&app, create("live_second", "shared/alias")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let list = Request::builder()
            .uri("/api/v1/streams")
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(list)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let streams: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(streams.as_array().unwrap().len(), 1, "{body}");
        assert_eq!(streams[0]["publisher_key"], "live_first", "{body}");
    }

    #[tokio::test]
    async fn deleting_and_recreating_a_stream_never_reactivates_its_alias() {
        let (app, shared, admin, _dir) = app_with_compatibility(true);
        let bearer = format!("Bearer {admin}");
        let post = |body: serde_json::Value| {
            attach_conn(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/streams")
                    .header("authorization", &bearer)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        let (status, body) = call(
            &app,
            post(serde_json::json!({
                "publisher_key": "live_recreate",
                "player_keys": [],
                "publisher_aliases": ["old/path"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let delete = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/streams/{id}"))
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            call(&app, attach_conn(delete)).await.0,
            StatusCode::NO_CONTENT
        );
        let (status, body) = call(
            &app,
            post(serde_json::json!({"publisher_key": "live_recreate", "player_keys": []})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(matches!(
            shared
                .auth
                .publisher("old/path", "127.0.0.1".parse().unwrap(), Instant::now()),
            crate::auth::PublisherAuth::UnknownKey
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_delete_and_create_wait_for_the_stream_lifecycle_lock() {
        let (app, shared, admin, _dir) = app();
        let (status, body) = send_json(
            &app,
            &admin,
            "POST",
            "/api/v1/streams",
            r#"{"publisher_key":"live_lock_one"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_i64()
            .unwrap();
        let guard = shared.stream_lifecycle.lock().await;
        let delete = {
            let app = app.clone();
            let admin = admin.clone();
            let uri = format!("/api/v1/streams/{id}");
            tokio::spawn(async move { send_json(&app, &admin, "DELETE", &uri, "").await })
        };
        let create = {
            let app = app.clone();
            let admin = admin.clone();
            tokio::spawn(async move {
                send_json(
                    &app,
                    &admin,
                    "POST",
                    "/api/v1/streams",
                    r#"{"publisher_key":"live_lock_two"}"#,
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !delete.is_finished(),
            "delete must wait for the stream lifecycle lock"
        );
        assert!(
            !create.is_finished(),
            "create must wait for the stream lifecycle lock"
        );
        drop(guard);
        let (delete_status, delete_body) =
            tokio::time::timeout(std::time::Duration::from_secs(5), delete)
                .await
                .unwrap()
                .unwrap();
        let (create_status, create_body) =
            tokio::time::timeout(std::time::Duration::from_secs(5), create)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(delete_status, StatusCode::NO_CONTENT, "{delete_body}");
        assert_eq!(create_status, StatusCode::CREATED, "{create_body}");
    }

    #[tokio::test]
    async fn all_publisher_aliases_are_listed_in_one_readable_request() {
        let (app, shared, admin, _dir) = app_with_compatibility(true);
        let bearer = format!("Bearer {admin}");
        let mut ids = Vec::new();
        for (publisher, alias) in [
            ("live_list_a", "srt-handy/live_a"),
            ("live_list_b", "srt-group/live_b"),
        ] {
            let create = Request::builder()
                .method("POST")
                .uri("/api/v1/streams")
                .header("authorization", &bearer)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "publisher_key": publisher,
                        "player_keys": [],
                        "publisher_aliases": [alias],
                    })
                    .to_string(),
                ))
                .unwrap();
            let (status, body) = call(&app, attach_conn(create)).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            ids.push(
                serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
                    .as_i64()
                    .unwrap(),
            );
        }
        let request = Request::builder()
            .uri("/api/v1/publisher-aliases")
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(request)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let rows = list.as_array().unwrap();
        assert_eq!(rows.len(), 2, "{body}");
        assert_eq!(rows[0]["stream_id"].as_i64(), Some(ids[0]), "{body}");
        assert_eq!(rows[1]["stream_id"].as_i64(), Some(ids[1]), "{body}");
        assert!(rows[0]["id"].is_i64(), "{body}");
        assert!(rows[0]["alias_hint"].is_string(), "{body}");
        assert!(rows[0]["created_at"].is_string(), "{body}");
        assert!(!body.contains("live_a"), "aliases must stay masked: {body}");

        let (_, read_key) = shared
            .store
            .create_api_key("alias reader", Permissions::Read)
            .unwrap();
        shared.auth.reload(shared.store.snapshot());
        let read_request = Request::builder()
            .uri("/api/v1/publisher-aliases")
            .header("authorization", format!("Bearer {}", read_key.plaintext))
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(&app, attach_conn(read_request)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let anonymous = with_conn(Request::builder().uri("/api/v1/publisher-aliases"));
        assert_eq!(call(&app, anonymous).await.0, StatusCode::UNAUTHORIZED);
    }

    const LEGACY_STATS_KEY: &str = "sts_legacy_stats1";
    const LEGACY_PUBLISHER: &str = "live_legacy";
    const LEGACY_PLAYER: &str = "play_legacy";
    const LEGACY_ALIAS: &str = "srt-handy/live_123456";
    const LEGACY_SLASH_PLAYER: &str = "srt-handy/play_legacy";

    /// Seed one stream, player, alias and optionally a live SRT/SRTLA publisher.
    #[allow(clippy::too_many_arguments)]
    fn legacy_stats_app(
        mode: LegacyStatsMode,
        alias_auth: bool,
        online: bool,
        with_srtla: bool,
        slash_player: bool,
    ) -> (Router, Arc<Shared>, String, tempfile::TempDir) {
        use std::time::Duration;
        let (_, mut shared, admin, dir) = app_with_legacy_modes(alias_auth, mode);
        let hasher = shared.store.hasher().clone();
        let key = crate::secret::supplied_stats_key(&hasher, LEGACY_STATS_KEY).unwrap();
        let player = crate::db::PlayerKey::with_generated_stats(&hasher, LEGACY_PLAYER).unwrap();
        let (id, _) = shared
            .store
            .create_stream_with_stats_key_and_aliases(
                LEGACY_PUBLISHER,
                None,
                None,
                None,
                1,
                None,
                None,
                key,
                &[player],
                &[LEGACY_ALIAS.to_string()],
            )
            .unwrap();
        if slash_player {
            // Imported SLS player keys may contain path separators; the store
            // rejects them on API input, so seed it like an SLS migration would.
            let slash_player =
                crate::db::PlayerKey::with_generated_stats(&hasher, LEGACY_SLASH_PLAYER).unwrap();
            let conn = rusqlite::Connection::open(shared.store.path()).unwrap();
            conn.execute(
                "INSERT INTO player_keys(stream_id, player_key, stats_key_hash, stats_key_hint) \
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    id,
                    slash_player.key,
                    slash_player.stats_key_hash,
                    slash_player.stats_key_hint
                ],
            )
            .unwrap();
        }
        shared.store.reload().unwrap();
        shared.auth.reload(shared.store.snapshot());

        if online {
            let now = Instant::now();
            let session = Arc::new(crate::registry::PublisherSession {
                stream_id: id,
                publisher_key: LEGACY_PUBLISHER.into(),
                peer_ip: "192.0.2.1".parse().unwrap(),
                started: now.checked_sub(Duration::from_secs(100)).unwrap(),
                worker: 0,
                via_srtla: with_srtla,
                publisher_alias_id: None,
                passphrase_enc: None,
                bytes_received: 68_750_000.into(),
                packets_received: 1000.into(),
                rtt_ms: 30.0f64.to_bits().into(),
                latency_ms: Some(2000),
                kick: false.into(),
                bitrate: crate::stats::BitrateWindow::default(),
                srt: crate::stats::SrtReceive::default(),
            });
            session.bitrate.record(5000, Duration::from_secs(60), now);
            let sample = srt::Stats {
                pkt_recv_unique_total: 997,
                pkt_rcv_loss_total: 3,
                pkt_rcv_retrans: 2,
                pkt_rcv_drop_total: 1,
                byte_rcv_loss_total: 4_321,
                byte_rcv_drop_total: 876,
                mbps_recv_rate: 6.2,
                mbps_bandwidth: 7.8,
                ms_rcv_buf: 1200,
                ..srt::Stats::default()
            };
            session.srt.record(&sample, Duration::from_secs(60), now);
            let entry = shared.registry.entry(id, LEGACY_PUBLISHER);
            shared.registry.set_publisher(&entry, session);
            if with_srtla {
                let link = srtla::receiver::LinkStats {
                    link_id: 0xBEEF,
                    state: srtla::receiver::LinkState::Active,
                    age_ms: 3,
                    uptime_ms: 99_500,
                    retrans_pkts: 7,
                    rtt_ms: Some(41.5),
                    duplicate_pkts: 1,
                    throughput_kbit_s: Some(6200.0),
                    unique_kbit_s: Some(6000.0),
                    share_pct: Some(100.0),
                    jitter_ms: Some(1.25),
                    owd_rel_ms: Some(3),
                    ack_stride: 10,
                };
                let status = Arc::new(crate::srtla_glue::SrtlaStatus::default());
                status.set_per_stream(std::iter::once((id, Arc::new(vec![link]))).collect());
                Arc::get_mut(&mut shared).unwrap().srtla = Some(status);
            }
        }
        let app = router(Arc::clone(&shared));
        (app, shared, admin, dir)
    }

    #[tokio::test]
    async fn legacy_stats_routes_are_disabled_by_default_and_keep_modern_stats() {
        let (app, _shared, admin, _dir) =
            legacy_stats_app(LegacyStatsMode::Disabled, true, true, false, false);
        for uri in [
            format!("/stats/{LEGACY_PLAYER}"),
            format!("/stats/{LEGACY_PLAYER}?legacy=1"),
            format!("/stats/{LEGACY_ALIAS}"),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"error"}"#, "{uri}");
        }
        let modern = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={LEGACY_STATS_KEY}"))),
        )
        .await;
        assert_eq!(modern.0, StatusCode::OK, "{}", modern.1);
        assert!(modern.1.contains("\"schema\":\"stats.v1\""), "{}", modern.1);
        let (_, admin_body) = send_json(&app, &admin, "GET", "/api/v1/server", "").await;
        let info: serde_json::Value = serde_json::from_str(&admin_body).unwrap();
        assert_eq!(
            info["capabilities"]["legacy_stats"],
            serde_json::json!({"supported": true, "enabled": false, "mode": "disabled"}),
            "{admin_body}"
        );
    }

    #[tokio::test]
    async fn legacy_sls_1_5_serves_player_stats_legacy_shape_online_and_offline() {
        let (app, _shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls15, true, true, false, true);
        let request = with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}")));
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "ok");
        let publisher = &body["publisher"];
        assert_eq!(publisher["dropped_pkts"], 1, "{body}");
        assert_eq!(publisher["rtt"], 30.0, "{body}");
        assert_eq!(publisher["buffer"], 1200, "{body}");
        assert_eq!(publisher["bitrate"], 5000, "{body}");
        assert!(publisher["throughput"].as_u64().unwrap_or(0) > 0, "{body}");
        assert_eq!(publisher["uptime"], 100, "{body}");
        assert_eq!(publisher["latency"], 2000, "{body}");
        assert!(publisher.get("peers").is_none(), "{body}");
        assert_eq!(publisher.as_object().unwrap().len(), 7, "{body}");
        assert!(body.get("publishers").is_none(), "{body}");

        // A path-based player ID resolves exactly like a plain player key.
        let (status, slash_body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_SLASH_PLAYER}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{slash_body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&slash_body).unwrap()["publisher"]["bitrate"],
            5000
        );

        // ?legacy=1 uses the classic publishers.live body, camelCase fields and
        // deprecation headers, without peers or an inner status field.
        let request = Request::builder().uri(format!("/stats/{LEGACY_PLAYER}?legacy=1"));
        let response = app
            .clone()
            .oneshot(attach_conn(request.body(Body::empty()).unwrap()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("deprecation")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        assert!(
            response
                .headers()
                .get("warning")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .contains("legacy stats format is deprecated")
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy["status"], "ok", "{legacy}");
        assert_eq!(legacy.as_object().unwrap().len(), 2, "{legacy}");
        let entry = &legacy["publishers"]["live"];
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
            "throughput",
            "uptime",
            "latency",
        ] {
            assert!(entry.get(field).is_some(), "missing {field}: {legacy}");
        }
        assert_eq!(entry["pktRcvLoss"], 3, "{legacy}");
        assert_eq!(entry["pktRcvDrop"], 1, "{legacy}");
        assert_eq!(entry["bytesRcvLoss"], 4_321, "{legacy}");
        assert_eq!(entry["bytesRcvDrop"], 876, "{legacy}");
        assert_eq!(entry["bitrate"], 5000, "{legacy}");
        assert_eq!(entry["rtt"], 30.0, "{legacy}");
        assert_eq!(entry["msRcvBuf"], 1200, "{legacy}");
        assert_eq!(entry["latency"], 2000, "{legacy}");
        assert_eq!(entry["uptime"], 100, "{legacy}");
        assert_eq!(entry["mbpsRecvRate"], 6.2, "{legacy}");
        assert_eq!(entry["mbpsBandwidth"], 7.8, "{legacy}");
        assert_eq!(entry["throughput"], 6200, "{legacy}");
        assert!(entry.get("status").is_none(), "{legacy}");
        assert!(entry.get("peers").is_none(), "{legacy}");
        assert_eq!(entry.as_object().unwrap().len(), 12, "{legacy}");

        // ?reset=1 must not reset the modern cumulative counters.
        let reset = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}?reset=1"))),
        )
        .await;
        assert_eq!(reset.0, StatusCode::OK, "{}", reset.1);
        let modern = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={LEGACY_STATS_KEY}"))),
        )
        .await;
        assert_eq!(modern.0, StatusCode::OK, "{}", modern.1);
        let modern: serde_json::Value = serde_json::from_str(&modern.1).unwrap();
        assert_eq!(modern["pkt_loss_total"], 3, "{modern}");
        assert_eq!(modern["pkt_rcv_drop_total"], 1, "{modern}");

        for uri in [
            "/stats/unknown_player".to_string(),
            "/stats/../play_legacy".to_string(),
            "/stats/%2e%2e/play_legacy".to_string(),
            "/stats/play%255Flegacy".to_string(),
            "/stats/srt-handy%252Fplay_legacy".to_string(),
            "/stats/srt-handy%2F%2Fplay_legacy".to_string(),
            "/stats/play_legacy%20".to_string(),
            "/stats/srt-handy%5Cplay_legacy".to_string(),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(
                body, r#"{"status":"error","message":"Invalid player key"}"#,
                "{uri}"
            );
        }
        // Explicit modern selectors never fall back to the legacy route.
        for uri in [
            "/stats/play_legacy?key=".to_string(),
            "/stats/play_legacy?key=wrong".to_string(),
            "/stats/play_legacy?slsstats=1".to_string(),
            "/stats/play_legacy?openirlstats=1".to_string(),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"error"}"#, "{uri}");
        }
        // Canonical publisher key fallback works while the publisher is online.
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PUBLISHER}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"publisher\""));
    }

    #[tokio::test]
    async fn legacy_sls_1_5_supports_srtla_peers_and_totals() {
        let (app, _shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls15, false, true, true, false);
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let publisher = &response["publisher"];
        assert_eq!(publisher["bitrate"], 6000, "{body}");
        assert_eq!(publisher["throughput"], 6200, "{body}");
        let peers = publisher["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 1, "{body}");
        assert_eq!(peers[0]["connection_id"], "0000beef");
        assert_eq!(peers[0]["bitrate"], 6000);
        assert_eq!(peers[0]["throughput"], 6200);
        assert_eq!(peers[0]["jitter"], 1.25);
        assert_eq!(peers[0]["uptime"], 99);
        assert_eq!(peers[0].as_object().unwrap().len(), 5);

        // The classic ?legacy=1 response has no peers and no SRTLA override.
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}?legacy=1"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let entry = &response["publishers"]["live"];
        assert_eq!(entry["bitrate"], 5000, "{body}");
        assert!(entry.get("peers").is_none(), "{body}");
        assert!(entry.get("throughput").is_some(), "{body}");
    }

    #[tokio::test]
    async fn legacy_sls_1_5_offline_player_is_ok_and_bad_player_is_404() {
        let (app, _shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls15, false, false, false, false);
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            r#"{"status":"ok","message":"Publisher is currently not streaming"}"#
        );
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}?legacy=1"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let legacy: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(legacy["status"], "ok");
        assert_eq!(legacy["message"], "Publisher is currently not streaming");
        assert!(legacy["publishers"].as_object().unwrap().is_empty());
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri("/stats/unknown_player")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, r#"{"status":"error","message":"Invalid player key"}"#);
        // The direct publisher fallback is only valid while it is active, by its
        // current key and by its old id alike.
        for id in [LEGACY_PUBLISHER, LEGACY_ALIAS] {
            let (status, body) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats/{id}"))),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
            assert_eq!(
                body, r#"{"status":"error","message":"Invalid player key"}"#,
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn legacy_ids_are_percent_decoded_exactly_once() {
        for mode in [LegacyStatsMode::LegacySls15, LegacyStatsMode::LegacySls10] {
            let (app, _shared, _admin, _dir) = legacy_stats_app(mode, false, true, true, true);
            let ids: &[(&str, &str)] = match mode {
                LegacyStatsMode::LegacySls10 => &[
                    (LEGACY_ALIAS, "srt-handy%2Flive_123456"),
                    (LEGACY_ALIAS, "srt-handy%2flive%5F123456"),
                ],
                _ => &[
                    (LEGACY_PLAYER, "play%5Flegacy"),
                    (LEGACY_SLASH_PLAYER, "srt-handy%2Fplay_legacy"),
                    (LEGACY_ALIAS, "srt-handy%2flive_123456"),
                ],
            };
            for (plain, encoded) in ids {
                let get = |id: &str| {
                    let request = Request::builder().uri(format!("/stats/{id}"));
                    call(&app, with_conn(request))
                };
                let expected = get(plain).await;
                assert_eq!(expected.0, StatusCode::OK, "{plain}: {}", expected.1);
                assert!(expected.1.contains("\"bitrate\""), "{}", expected.1);
                assert_eq!(get(encoded).await, expected, "{mode:?} {encoded}");
            }
        }
    }

    #[tokio::test]
    async fn only_legacy_stats_routes_send_cors_headers() {
        use tower::ServiceExt;
        for mode in [
            LegacyStatsMode::Disabled,
            LegacyStatsMode::LegacySls15,
            LegacyStatsMode::LegacySls10,
        ] {
            let (app, _shared, _admin, _dir) = legacy_stats_app(mode, true, true, false, false);
            let send = |method: &str, uri: String| {
                let app = app.clone();
                let request = with_conn(Request::builder().method(method).uri(uri));
                async move {
                    let response = app.oneshot(request).await.unwrap();
                    let origin = response.headers().get("access-control-allow-origin");
                    (response.status(), origin.cloned())
                }
            };
            let any = mode.is_enabled().then(|| HeaderValue::from_static("*"));
            for id in [LEGACY_PUBLISHER, "../unsafe"] {
                assert_eq!(send("GET", format!("/stats/{id}")).await.1, any, "{mode:?}");
            }
            let (status, origin) = send("OPTIONS", format!("/stats/{LEGACY_PUBLISHER}")).await;
            assert_eq!(status == StatusCode::NO_CONTENT, mode.is_enabled());
            assert_eq!(origin, any, "{mode:?}");
            for uri in [
                format!("/stats?key={LEGACY_STATS_KEY}"),
                format!("/stats/{LEGACY_PUBLISHER}?key={LEGACY_STATS_KEY}"),
                format!("/stats/{LEGACY_PUBLISHER}?slsstats"),
                "/api/v1/stats".to_string(),
                "/healthz".to_string(),
            ] {
                assert_eq!(send("GET", uri.clone()).await.1, None, "{mode:?} {uri}");
                assert_eq!(send("OPTIONS", uri.clone()).await.1, None, "{mode:?} {uri}");
            }
            // The default limit is 300 a minute; the refusal is readable too.
            let mut limited = None;
            for _ in 0..400 {
                let answer = send("GET", format!("/stats/{LEGACY_PUBLISHER}")).await;
                if answer.0 == StatusCode::TOO_MANY_REQUESTS {
                    limited = Some(answer.1);
                    break;
                }
            }
            assert_eq!(limited, Some(any), "{mode:?}");
        }
    }

    #[tokio::test]
    async fn legacy_sls_1_5_serves_the_old_publisher_id_while_live_without_alias_auth() {
        let (app, shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls15, false, true, true, false);
        assert!(matches!(
            shared.auth.publisher(
                LEGACY_ALIAS,
                "198.51.100.1".parse().unwrap(),
                Instant::now()
            ),
            crate::auth::PublisherAuth::UnknownKey
        ));
        for query in ["", "?legacy=1"] {
            let by_player = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats/{LEGACY_PLAYER}{query}"))),
            )
            .await;
            let by_alias = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats/{LEGACY_ALIAS}{query}"))),
            )
            .await;
            assert_eq!(by_alias.0, StatusCode::OK, "{}", by_alias.1);
            assert_eq!(by_alias, by_player, "{query}");
            assert!(!by_alias.1.contains(LEGACY_PUBLISHER), "{}", by_alias.1);
        }
        // Exact and case-sensitive, like the original map lookup.
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri("/stats/SRT-HANDY/LIVE_123456")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn legacy_sls_1_0_resolves_alias_to_canonical_stream_without_alias_auth() {
        let (app, shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls10, false, true, true, false);
        // Alias authentication remains off even though the 1.0.1 stats route
        // resolves the stored alias hash.
        assert!(matches!(
            shared.auth.publisher(
                LEGACY_ALIAS,
                "198.51.100.1".parse().unwrap(),
                Instant::now()
            ),
            crate::auth::PublisherAuth::UnknownKey
        ));

        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_ALIAS}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["status"], "ok", "{body}");
        assert_eq!(response.as_object().unwrap().len(), 2, "{body}");
        assert_eq!(
            response["publishers"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec![LEGACY_ALIAS],
            "{body}"
        );
        let entry = &response["publishers"][LEGACY_ALIAS];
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
            assert!(entry.get(field).is_some(), "missing {field}: {body}");
        }
        assert_eq!(entry.as_object().unwrap().len(), 10, "{body}");
        assert_eq!(entry["pktRcvLoss"], 3);
        assert_eq!(entry["pktRcvDrop"], 1);
        assert_eq!(entry["bytesRcvLoss"], 4_321);
        assert_eq!(entry["bytesRcvDrop"], 876);
        assert_eq!(entry["mbpsRecvRate"], 6.2);
        assert_eq!(entry["mbpsBandwidth"], 7.8);
        assert_eq!(entry["bitrate"], 5000);
        assert_eq!(entry["rtt"], 30.0);
        assert_eq!(entry["msRcvBuf"], 1200);
        assert_eq!(entry["uptime"], 100);
        assert!(entry.get("throughput").is_none(), "{body}");
        assert!(entry.get("latency").is_none(), "{body}");
        assert!(entry.get("peers").is_none(), "{body}");

        // The canonical key also works; player key and unknown alias return the
        // reference empty object with HTTP 200, not an error.
        let (status, canonical) = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats/{LEGACY_PUBLISHER}"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{canonical}");
        let canonical: serde_json::Value = serde_json::from_str(&canonical).unwrap();
        assert_eq!(canonical["publishers"][LEGACY_PUBLISHER]["bitrate"], 5000);
        for uri in [
            format!("/stats/{LEGACY_PLAYER}"),
            "/stats/unknown/publisher".to_string(),
            "/stats/SRT-HANDY/LIVE_123456".to_string(),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"ok","publishers":{}}"#, "{uri}");
        }
        for uri in [
            "/stats/../publisher".to_string(),
            "/stats/srt-handy%252Flive_123456".to_string(),
            "/stats/srt-handy/%2e%2e/live".to_string(),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"error"}"#, "{uri}");
        }

        // Modern authenticated routes and explicit selectors are unchanged and
        // an invalid key never falls back to the legacy alias.
        let modern = call(
            &app,
            with_conn(Request::builder().uri(format!("/stats?key={LEGACY_STATS_KEY}"))),
        )
        .await;
        assert_eq!(modern.0, StatusCode::OK, "{}", modern.1);
        assert!(modern.1.contains("\"schema\":\"stats.v1\""), "{}", modern.1);
        let modern_path = call(
            &app,
            with_conn(
                Request::builder().uri(format!("/stats/{LEGACY_PUBLISHER}?key={LEGACY_STATS_KEY}")),
            ),
        )
        .await;
        assert_eq!(modern_path.0, StatusCode::OK, "{}", modern_path.1);
        for uri in [
            format!("/stats/{LEGACY_ALIAS}?key=wrong"),
            format!("/stats/{LEGACY_PUBLISHER}?key=wrong"),
            format!("/stats/{LEGACY_ALIAS}?key="),
            format!("/stats/{LEGACY_ALIAS}?slsstats=1"),
            format!("/stats/{LEGACY_ALIAS}?openirlstats=1"),
            format!("/stats/{LEGACY_ALIAS}?key=wrong&legacy=1"),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"error"}"#, "{uri}");
        }
    }

    #[tokio::test]
    async fn legacy_sls_1_0_offline_unknown_and_missing_alias_are_empty_ok() {
        let (app, _shared, _admin, _dir) =
            legacy_stats_app(LegacyStatsMode::LegacySls10, false, false, false, false);
        for uri in [
            format!("/stats/{LEGACY_ALIAS}"),
            format!("/stats/{LEGACY_PUBLISHER}"),
            "/stats/unknown/path".to_string(),
        ] {
            let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(body, r#"{"status":"ok","publishers":{}}"#, "{uri}");
        }
        // The alias resolver does not accept aliases with ':'/'~' any more.
        let (status, body) = call(
            &app,
            with_conn(Request::builder().uri("/stats/domain.example:8080/feed~1")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, r#"{"status":"ok","publishers":{}}"#);
    }
    #[tokio::test]
    async fn legacy_aliases_are_not_stats_keys_and_modern_formats_survive_every_mode() {
        for mode in [
            LegacyStatsMode::Disabled,
            LegacyStatsMode::LegacySls15,
            LegacyStatsMode::LegacySls10,
        ] {
            let (app, _shared, _admin, _dir) = legacy_stats_app(mode, true, true, false, false);
            let modern_ok = [
                format!("/stats?key={LEGACY_STATS_KEY}"),
                format!("/stats?key={LEGACY_STATS_KEY}&slsstats"),
                format!("/stats?key={LEGACY_STATS_KEY}&openirlstats"),
                format!("/stats/{LEGACY_PUBLISHER}?key={LEGACY_STATS_KEY}"),
            ];
            for uri in modern_ok {
                let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
                assert_eq!(status, StatusCode::OK, "{mode:?} {uri}: {body}");
            }
            let modern_bad = [
                format!("/stats?key={LEGACY_ALIAS}"),
                format!("/stats?key={LEGACY_ALIAS}&slsstats"),
                format!("/stats?key={LEGACY_ALIAS}&openirlstats"),
                format!("/stats/{LEGACY_PUBLISHER}?key={LEGACY_ALIAS}"),
                format!("/stats/{LEGACY_ALIAS}?key={LEGACY_ALIAS}"),
                format!("/stats/{LEGACY_ALIAS}?key=wrong"),
                format!("/stats/{LEGACY_ALIAS}?slsstats=1"),
                format!("/stats/{LEGACY_ALIAS}?openirlstats=1"),
            ];
            for uri in modern_bad {
                let (status, body) = call(&app, with_conn(Request::builder().uri(&uri))).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{mode:?} {uri}: {body}");
                assert_eq!(body, r#"{"status":"error"}"#, "{mode:?} {uri}");
            }
            // The historical SLS route is the only place an alias may resolve,
            // and only in a legacy mode.
            let (status, body) = call(
                &app,
                with_conn(Request::builder().uri(format!("/stats/{LEGACY_ALIAS}"))),
            )
            .await;
            match mode {
                LegacyStatsMode::LegacySls10 => {
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert!(body.contains("\"publishers\""), "{body}");
                }
                LegacyStatsMode::LegacySls15 => {
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert!(body.contains("\"publisher\""), "{body}");
                    assert!(!body.contains(LEGACY_PUBLISHER), "{body}");
                }
                LegacyStatsMode::Disabled => {
                    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
                }
            }
        }
    }
}
