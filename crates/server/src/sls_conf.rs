// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! Import an `sls.conf` into this server's TOML configuration.
//!
//! SLS Configuration is a brace-delimited directive language, not TOML. Only the
//! keys with an exact counterpart here are translated; everything else is reported
//! so an operator sees what was dropped instead of discovering it later.
//!
//! What `sls.conf` does **not** contain is stream names. SLS identifies a stream as
//! `domain_publisher/app_publisher/stream_name`, and `sls.conf` only holds the
//! domains and apps. The import therefore cannot create streams; it writes the
//! settings, and streams stay an explicit API step. That is why the migration guide
//! is written around `POST /api/v1/streams`.

use crate::config::Config;

/// One directive that was read but has no counterpart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignored {
    pub key: String,
    pub value: String,
    pub why: String,
}

/// The result of translating an `sls.conf`.
#[derive(Debug, Clone)]
pub struct ImportReport {
    /// Settings that were applied.
    pub applied: Vec<String>,
    /// Directives deliberately skipped, with a reason.
    pub ignored: Vec<Ignored>,
    /// Directives that were not understood at all.
    pub unknown: Vec<String>,
}

/// Parse `sls.conf` text and apply what maps cleanly onto `config`.
///
/// # Errors
/// Returns the reason when a mapped value cannot be parsed; the caller then keeps
/// the original configuration rather than starting with a half-applied one.
pub fn apply(text: &str, config: &mut Config) -> Result<ImportReport, String> {
    let directives = parse_directives(text);
    let mut report = ImportReport {
        applied: Vec::new(),
        ignored: Vec::new(),
        unknown: Vec::new(),
    };

    for (key, value) in directives {
        match key.as_str() {
            // Ports. SLS uses `listen_player`, `listen_publisher`,
            // `listen_publisher_srtla` as bare ports; the host is not configurable.
            "listen_player" => {
                config.egress.listen = bind_with_port(config.egress.listen, &value)?;
                report
                    .applied
                    .push(format!("egress.listen = {}", config.egress.listen));
            }
            "listen_publisher" => {
                config.ingest.listen = bind_with_port(config.ingest.listen, &value)?;
                report
                    .applied
                    .push(format!("ingest.listen = {}", config.ingest.listen));
            }
            "listen_publisher_srtla" => {
                config.srtla.enabled = true;
                config.srtla.listen = bind_with_port(config.srtla.listen, &value)?;
                report
                    .applied
                    .push(format!("srtla.listen = {}", config.srtla.listen));
            }
            "http_port" => {
                config.api.listen = bind_with_port(config.api.listen, &value)?;
                report
                    .applied
                    .push(format!("api.listen = {}", config.api.listen));
                // SLS listens on every interface; this server binds loopback and
                // expects a reverse proxy. Saying so is the difference between a
                // documented change and a surprise after the migration.
                report.ignored.push(Ignored {
                    key: "http_port (bind address)".into(),
                    value: value.clone(),
                    why: format!(
                        "SLS binds all interfaces; this server binds all interfaces too ({}), firewall the port or put a reverse proxy in front of it",
                        config.api.listen
                    ),
                });
            }
            // Latency. SLS has one value per latency direction; this server has a
            // receiver latency per listener. `latency_min`/`latency_max` are the
            // publisher's negotiated latency in SLS (SRTO_LATENCY on the listener,
            // reject above the maximum), so they set the ingest pair as well as the
            // egress clamp.
            "latency" => {
                let ms: u32 = parse_num(&key, &value)?;
                config.ingest.latency_ms = ms;
                report.applied.push(format!("ingest.latency_ms = {ms}"));
            }
            "latency_min" => {
                let ms: u32 = parse_num(&key, &value)?;
                config.egress.min_latency_ms = ms;
                config.ingest.latency_ms = ms;
                report.applied.push(format!("egress.min_latency_ms = {ms}"));
                report.applied.push(format!("ingest.latency_ms = {ms}"));
            }
            "latency_max" => {
                let ms: u32 = parse_num(&key, &value)?;
                config.egress.max_latency_ms = ms;
                config.ingest.max_latency_ms = ms;
                report.applied.push(format!("egress.max_latency_ms = {ms}"));
                report.applied.push(format!("ingest.max_latency_ms = {ms}"));
            }
            "backlog" => {
                let n: i32 = parse_num(&key, &value)?;
                config.ingest.backlog = n;
                config.egress.backlog = n;
                report.applied.push(format!("backlog = {n}"));
            }
            "idle_streams_timeout" => {
                let s: i64 = parse_num(&key, &value)?;
                if s < 0 {
                    // SLS: -1 means unlimited. This server has no "never expire".
                    report.ignored.push(Ignored {
                        key,
                        value,
                        why: "SLS uses -1 for unlimited; this server always expires, so the default is kept".into(),
                    });
                } else {
                    config.server.idle_streams_timeout =
                        std::time::Duration::from_secs(s.unsigned_abs());
                    report
                        .applied
                        .push(format!("server.idle_streams_timeout = {s}s"));
                }
            }
            "publisher_exit_delay" => {
                let s: u64 = parse_num(&key, &value)?;
                config.server.publisher_exit_delay = std::time::Duration::from_secs(s);
                report
                    .applied
                    .push(format!("server.publisher_exit_delay = {s}s"));
            }
            "worker_threads" => {
                let n: usize = parse_num(&key, &value)?;
                config.server.worker_threads = n;
                report.applied.push(format!("server.worker_threads = {n}"));
            }
            // Rate limits. The SLS values are per minute and so are these.
            "rate_limit_api" => {
                let n: u32 = parse_num(&key, &value)?;
                config.api.rate_limit = n;
                report.applied.push(format!("api.rate_limit = {n}"));
            }
            "rate_limit_stats" => {
                let n: u32 = parse_num(&key, &value)?;
                config.api.rate_limit_stats = n;
                report.applied.push(format!("api.rate_limit_stats = {n}"));
            }
            "database_path" => {
                config.database.path = std::path::PathBuf::from(&value);
                report.applied.push(format!(
                    "database.path = {}",
                    config.database.path.display()
                ));
            }
            "log_level" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "logging is configured through RUST_LOG".into(),
                });
            }
            "log_file" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "logs go to stderr; the service manager collects them".into(),
                });
            }
            "cors_header" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "only the opt-in legacy stats routes send CORS headers, for any origin"
                        .into(),
                });
            }
            "rate_limit_config" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "there is no configuration API to rate-limit".into(),
                });
            }
            k if k.starts_with("record_hls") => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "recording is a non-goal".into(),
                });
            }
            "domain_publisher" | "domain_player" | "app_publisher" | "app_player" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "streams are explicit rows here, not domain/app namespaces".into(),
                });
            }
            "worker_connections" => {
                report.ignored.push(Ignored {
                    key,
                    value,
                    why: "this server sizes its worker pool from server.worker_threads".into(),
                });
            }
            "stat_post_url" | "stat_post_interval" | "on_event_url" | "vod" | "server" | "srt"
            | "app" | "relay" => {
                report.unknown.push(format!("{key} {value}"));
            }
            _ => report.unknown.push(format!("{key} {value}")),
        }
    }
    Ok(report)
}

/// Read `key value;` pairs out of the SLS brace language, ignoring `#` comments.
fn parse_directives(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        // Strip a trailing comment. SLS has no quoting that would contain `#`.
        let line = match line.find('#') {
            Some(i) => &line[..i],
            None => line,
        };
        for part in line.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            // A brace separates directives even without a `;`: `server { listen_player
            // 4000` is two things. Replacing it with `;` keeps that split correct,
            // whereas a space would glue the block name onto the directive inside it.
            let cleaned: String = part
                .chars()
                .map(|c| if c == '{' || c == '}' { ';' } else { c })
                .collect();
            for sub in cleaned.split(';') {
                let sub = sub.trim();
                if sub.is_empty() {
                    continue;
                }
                let mut tokens = sub.split_whitespace();
                let Some(key) = tokens.next() else { continue };
                let rest: Vec<&str> = tokens.collect();
                if rest.is_empty() {
                    // A bare block name (`server`, `srt`), not a directive.
                    continue;
                }
                out.push((key.to_string(), rest.join(" ")));
            }
        }
    }
    out
}

fn parse_num<T: std::str::FromStr>(key: &str, value: &str) -> Result<T, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("{key}: `{value}` is not a number"))
}

/// Replace only the port, keeping the configured host.
fn bind_with_port(
    current: std::net::SocketAddr,
    value: &str,
) -> Result<std::net::SocketAddr, String> {
    let port: u16 = value
        .trim()
        .parse()
        .map_err(|_| format!("`{value}` is not a TCP/UDP port"))?;
    let mut addr = current;
    addr.set_port(port);
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The production `sls.conf` from `CURRENT-INFRASTRUCTURE`, verbatim.
    const PRODUCTION: &str = "\
worker_threads 1; worker_connections 1024; http_port 8080; cors_header *;
database_path /var/lib/sls/streams.db; log_file /dev/stdout; log_level warn;
rate_limit_api 1000; rate_limit_stats 1000; rate_limit_config 1000;
server { listen_player 4000; listen_publisher 4001; listen_publisher_srtla 5000;
         latency_min 200; latency_max 5000; backlog 100; idle_streams_timeout 15;
         publisher_exit_delay 10; record_hls off; record_hls_segment_duration 10; }
";

    #[test]
    fn the_production_file_is_translated() {
        let mut config = Config::default();
        let report = apply(PRODUCTION, &mut config).unwrap();
        assert_eq!(config.server.worker_threads, 1);
        assert_eq!(config.api.listen.port(), 8080);
        assert_eq!(
            config.database.path.to_string_lossy(),
            "/var/lib/sls/streams.db"
        );
        assert_eq!(config.api.rate_limit, 1000);
        assert_eq!(config.api.rate_limit_stats, 1000);
        assert_eq!(config.egress.listen.port(), 4000);
        assert_eq!(config.ingest.listen.port(), 4001);
        assert_eq!(config.srtla.listen.port(), 5000);
        assert_eq!(config.egress.min_latency_ms, 200);
        assert_eq!(config.egress.max_latency_ms, 5000);
        // SLS sets latency_min as SRTO_LATENCY on the publisher listener and
        // rejects above latency_max, so the ingest pair follows too.
        assert_eq!(config.ingest.latency_ms, 200);
        assert_eq!(config.ingest.max_latency_ms, 5000);
        assert_eq!(config.ingest.backlog, 100);
        assert_eq!(config.server.idle_streams_timeout.as_secs(), 15);
        assert_eq!(config.server.publisher_exit_delay.as_secs(), 10);
        // Nothing that matters was silently dropped.
        let unknown: Vec<&str> = report.unknown.iter().map(String::as_str).collect();
        assert!(
            unknown.is_empty(),
            "every directive must be applied or explained: {unknown:?}"
        );
        // The host part of the addresses is preserved.
        assert_eq!(config.ingest.listen.ip().to_string(), "0.0.0.0");
    }

    #[test]
    fn non_goals_are_reported_not_silently_dropped() {
        let mut config = Config::default();
        let report = apply(PRODUCTION, &mut config).unwrap();
        let keys: Vec<&str> = report.ignored.iter().map(|i| i.key.as_str()).collect();
        assert!(keys.contains(&"record_hls"));
        assert!(keys.contains(&"record_hls_segment_duration"));
        assert!(keys.contains(&"cors_header"));
        assert!(keys.contains(&"log_file"));
        // The bind-address difference is called out, not left to be discovered.
        assert!(keys.iter().any(|k| k.starts_with("http_port")));
        // Every ignored directive carries a reason.
        assert!(report.ignored.iter().all(|i| !i.why.is_empty()));
    }

    #[test]
    fn an_unlimited_idle_timeout_is_explained_not_guessed() {
        let mut config = Config::default();
        let report = apply("idle_streams_timeout -1;", &mut config).unwrap();
        assert_eq!(
            config.server.idle_streams_timeout,
            Config::default().server.idle_streams_timeout,
            "the default is kept: this server has no unlimited mode"
        );
        assert!(
            report
                .ignored
                .iter()
                .any(|i| i.key == "idle_streams_timeout")
        );
    }

    #[test]
    fn a_bad_number_is_an_error_not_a_default() {
        let mut config = Config::default();
        let err = apply("http_port not-a-port;", &mut config).unwrap_err();
        assert!(err.contains("not-a-port"), "{err}");
    }

    #[test]
    fn the_http_port_note_matches_the_generated_bind_address() {
        let mut config = Config::default();
        let report = apply("http_port 8080;", &mut config).unwrap();
        assert_eq!(config.api.listen.to_string(), "0.0.0.0:8080");
        let note = report
            .ignored
            .iter()
            .find(|i| i.key.starts_with("http_port"))
            .expect("http_port note");
        assert!(
            note.why.contains("all interfaces") && !note.why.contains("loopback"),
            "{}",
            note.why
        );
    }

    #[test]
    fn comments_and_braces_are_ignored() {
        let mut config = Config::default();
        let report = apply(
            "# a comment with http_port 1;\nserver {\n  listen_player 4100; # trailing\n}\n",
            &mut config,
        )
        .unwrap();
        assert_eq!(config.egress.listen.port(), 4100);
        assert_eq!(config.api.listen.port(), 8080, "the comment must not apply");
        assert!(report.unknown.is_empty(), "{:?}", report.unknown);
    }
}
