// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! `sls-srtla`: SRT ingest and egress with SRTLA link aggregation.
//!
//! The crate is one binary. Internally it keeps the two planes apart as the
//! architecture requires:
//!
//! * **Data plane** — OS threads driving libsrt epoll loops, one worker per stream
//!   shard, plus the single SRTLA thread. No async, no locks, no allocation per
//!   packet.
//! * **Control plane** — Tokio for HTTP, SQLite, webhooks and the statistics
//!   aggregator.
//!
//! The crate itself forbids `unsafe`: every FFI call is inside `srt`/`srtla`.

#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]
// The workspace lints are tuned for a workspace that ships a library; this one
// also carries a binary and integration tests whose shape is not a public API.
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

pub mod api;
pub mod audit;
pub mod auth;
pub mod config;
pub mod db;
pub mod duration;
pub mod egress;
pub mod handshake;
pub mod http;
pub mod ingest;
pub mod loss_ttl;
pub mod media;
pub mod metrics;
pub mod registry;
pub mod round;
pub mod runtime;
pub mod secret;
pub mod sls_conf;
pub mod srtla_glue;
pub mod stats;
pub mod webhook_delivery;
pub mod webhooks;
pub mod worker;

pub use config::Config;
pub use db::Store;

/// Version reported by the API and `/healthz`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit code for a configuration or database failure (`EX_CONFIG`).
pub const EXIT_CONFIG: u8 = 78;
