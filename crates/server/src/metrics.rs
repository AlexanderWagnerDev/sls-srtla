// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Prometheus text exposition, written by hand.
//!
//! The plan explicitly allows this: a metrics dependency would add a tree of
//! crates for a format that is a few hundred lines of `format!`. Labels are
//! static strings or numbers derived from counters, never user input, which is
//! what keeps cardinality bounded.
//!
//! Labelled values that could contain a secret are filtered through
//! `secret::redacted_url` before they reach this module.

use crate::registry::Registry;
use crate::runtime::Shared;
use crate::stats::StreamCounters;
use std::fmt::Write;
use std::sync::Arc;

/// Render the full exposition.
#[must_use]
pub fn render(shared: &Shared) -> String {
    let mut out = String::with_capacity(4096);
    let uptime = shared.started.elapsed().as_secs();

    metric(
        &mut out,
        "srt_server_up",
        "gauge",
        "1 when the process is serving",
        |w| {
            let _ = writeln!(w, "srt_server_up 1");
        },
    );
    metric(
        &mut out,
        "srt_server_uptime_seconds",
        "counter",
        "Seconds since start",
        |w| {
            let _ = writeln!(w, "srt_server_uptime_seconds {uptime}");
        },
    );
    metric(
        &mut out,
        "srt_server_draining",
        "gauge",
        "1 once shutdown has started",
        |w| {
            let v = u8::from(shared.draining.load(std::sync::atomic::Ordering::Relaxed));
            let _ = writeln!(w, "srt_server_draining {v}");
        },
    );
    metric(
        &mut out,
        "srt_streams",
        "gauge",
        "Streams known to the registry",
        |w| {
            let _ = writeln!(w, "srt_streams {}", shared.registry.all().len());
        },
    );
    metric(
        &mut out,
        "srt_streams_live",
        "gauge",
        "Streams with a connected publisher",
        |w| {
            let _ = writeln!(w, "srt_streams_live {}", shared.registry.live_count());
        },
    );
    metric(&mut out, "srt_players", "gauge", "Connected players", |w| {
        let _ = writeln!(w, "srt_players {}", shared.registry.player_total());
    });
    metric(
        &mut out,
        "srt_streams_configured",
        "gauge",
        "Stream definitions in the database",
        |w| {
            let _ = writeln!(w, "srt_streams_configured {}", shared.auth.stream_count());
        },
    );

    metric(
        &mut out,
        "srt_stream_bytes_received_total",
        "counter",
        "Payload bytes received per stream",
        |w| {
            for (id, c) in shared.counters.snapshot() {
                let _ = writeln!(
                    w,
                    "srt_stream_bytes_received_total{{stream=\"{id}\"}} {}",
                    c.bytes()
                );
            }
        },
    );
    metric(
        &mut out,
        "srt_stream_packets_dropped_total",
        "counter",
        "Packets dropped per stream because a worker was behind",
        |w| {
            for (id, c) in shared.counters.snapshot() {
                let v = c.packets_dropped.load(std::sync::atomic::Ordering::Relaxed);
                let _ = writeln!(w, "srt_stream_packets_dropped_total{{stream=\"{id}\"}} {v}");
            }
        },
    );

    if let Some(webhooks) = &shared.webhooks {
        let (queued, delivered, failed, dropped) = webhooks.counters().snapshot();
        metric(
            &mut out,
            "srt_webhook_events_queued_total",
            "counter",
            "Events queued for delivery",
            |w| {
                let _ = writeln!(w, "srt_webhook_events_queued_total {queued}");
            },
        );
        metric(
            &mut out,
            "srt_webhook_events_delivered_total",
            "counter",
            "Events delivered",
            |w| {
                let _ = writeln!(w, "srt_webhook_events_delivered_total {delivered}");
            },
        );
        metric(
            &mut out,
            "srt_webhook_events_failed_total",
            "counter",
            "Events that exhausted their retries",
            |w| {
                let _ = writeln!(w, "srt_webhook_events_failed_total {failed}");
            },
        );
        metric(
            &mut out,
            "srt_webhook_events_dropped_total",
            "counter",
            "Events dropped because the queue was full",
            |w| {
                let _ = writeln!(w, "srt_webhook_events_dropped_total {dropped}");
            },
        );
    }

    if let Some(status) = &shared.srtla {
        let c = status.counters();
        metric(&mut out, "srtla_groups", "gauge", "SRTLA groups", |w| {
            let _ = writeln!(w, "srtla_groups {}", status.groups());
        });
        metric(&mut out, "srtla_links", "gauge", "SRTLA links", |w| {
            let _ = writeln!(w, "srtla_links {}", status.links());
        });
        metric(
            &mut out,
            "srtla_links_throttled",
            "gauge",
            "SRTLA links with a throttled ACK rate",
            |w| {
                let _ = writeln!(w, "srtla_links_throttled {}", status.throttled_links());
            },
        );
        let pairs: [(&str, &str, u64); 13] = [
            ("srtla_datagrams_total", "Datagrams received", c.datagrams),
            (
                "srtla_bad_length_total",
                "Malformed datagrams",
                c.bad_length,
            ),
            (
                "srtla_unregistered_total",
                "Datagrams from unregistered addresses",
                c.unregistered,
            ),
            (
                "srtla_rate_limited_total",
                "Registrations refused by the rate limiter",
                c.rate_limited,
            ),
            (
                "srtla_groups_created_total",
                "Groups created",
                c.groups_created,
            ),
            (
                "srtla_groups_removed_total",
                "Groups removed",
                c.groups_removed,
            ),
            ("srtla_links_added_total", "Links added", c.links_added),
            (
                "srtla_links_removed_total",
                "Links removed",
                c.links_removed,
            ),
            (
                "srtla_data_forwarded_total",
                "Data packets forwarded upstream",
                c.data_forwarded,
            ),
            ("srtla_acks_sent_total", "SRTLA ACKs sent", c.acks_sent),
            (
                "srtla_acks_throttled_total",
                "SRTLA ACK batches held back by the link throttle",
                c.acks_throttled,
            ),
            (
                "srtla_naks_held_total",
                "SRT loss reports dropped or shortened because their gaps were younger than the measured delay between the links",
                c.naks_held,
            ),
            (
                "srtla_keepalives_total",
                "Keepalives echoed",
                c.keepalives_sent,
            ),
        ];
        for (name, help, value) in pairs {
            metric(&mut out, name, "counter", help, |w| {
                let _ = writeln!(w, "{name} {value}");
            });
        }
    }

    out
}

/// Write one metric with its `HELP` and `TYPE` lines.
fn metric(out: &mut String, name: &str, kind: &str, help: &str, body: impl FnOnce(&mut String)) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    body(out);
}

/// Convenience for the runtime to build the counters map.
#[must_use]
pub fn counters_for(
    registry: &Registry,
    known: &crate::stats::CounterMap,
) -> Vec<(i64, Arc<StreamCounters>)> {
    registry
        .all()
        .into_iter()
        .map(|e| {
            let id = e.stream_id;
            let c = known.get(id).unwrap_or_default();
            (id, c)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Auth, BruteForce};
    use crate::config::Config;
    use crate::db::AuthSnapshot;
    use std::time::Duration;

    fn shared() -> Shared {
        let config = Config::default();
        let registry = Arc::new(Registry::new(
            10,
            Duration::from_secs(5),
            Duration::from_secs(30),
        ));
        let auth = Arc::new(Auth::new(
            Arc::new(AuthSnapshot::default()),
            None,
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
            BruteForce::new(3, Duration::from_secs(60), Duration::from_secs(60)),
        ));
        // The Store is not needed for the exposition; a placeholder is avoided by
        // opening a temporary database.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let (store, _) = crate::db::Store::open(&path, true, false, false, None).unwrap();
        let runtime = Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::config::ApiRuntime::from_config(&config),
        ));
        Shared {
            config,
            store,
            auth,
            registry,
            real_peer: crate::srtla_glue::RealPeer::new(),
            counters: Arc::new(crate::stats::CounterMap::default()),
            started: std::time::Instant::now(),
            draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            srtla: None,
            webhooks: None,
            stream_lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            api_runtime: runtime,
        }
    }

    #[test]
    fn the_exposition_has_help_and_type_for_every_metric() {
        let text = render(&shared());
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let name = line.split(['{', ' ']).next().unwrap();
            assert!(
                text.contains(&format!("# TYPE {name} ")),
                "{name} has no TYPE line"
            );
        }
    }

    #[test]
    fn a_value_line_never_contains_a_query_string() {
        // Labels are numeric stream ids, but this guards against a future change
        // that adds a user-controlled label.
        let text = render(&shared());
        assert!(!text.contains("?key="));
    }

    #[test]
    fn draining_is_reflected() {
        let s = shared();
        assert!(render(&s).contains("srt_server_draining 0"));
        s.draining.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(render(&s).contains("srt_server_draining 1"));
    }
}
