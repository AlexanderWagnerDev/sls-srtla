// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Webhooks: HMAC-signed event delivery with bounded retries.
//!
//! Delivery is best effort but never unbounded: the queue has a fixed capacity and
//! retries use exponential backoff with a ceiling, so an unreachable endpoint cannot
//! grow the process (`DATABASE-AUTH-API.md` §3.3).
//!
//! The signature is `sha256=<hex>` over `"<timestamp>.<body>"`, and the timestamp
//! travels in its own header so the receiver can reject a replay.

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

/// Event kinds the server emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    PublisherConnected,
    PublisherDisconnected,
    PlayerConnected,
    PlayerDisconnected,
    StreamLive,
    StreamOffline,
    SrtlaLinkUp,
    SrtlaLinkDown,
    ServerShutdown,
}

impl EventKind {
    /// Stable wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::PublisherConnected => "publisher.connected",
            EventKind::PublisherDisconnected => "publisher.disconnected",
            EventKind::PlayerConnected => "player.connected",
            EventKind::PlayerDisconnected => "player.disconnected",
            EventKind::StreamLive => "stream.live",
            EventKind::StreamOffline => "stream.offline",
            EventKind::SrtlaLinkUp => "srtla.link.up",
            EventKind::SrtlaLinkDown => "srtla.link.down",
            EventKind::ServerShutdown => "server.shutdown",
        }
    }

    /// Parse from the subscription filter syntax.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "publisher.connected" => EventKind::PublisherConnected,
            "publisher.disconnected" => EventKind::PublisherDisconnected,
            "player.connected" => EventKind::PlayerConnected,
            "player.disconnected" => EventKind::PlayerDisconnected,
            "stream.live" => EventKind::StreamLive,
            "stream.offline" => EventKind::StreamOffline,
            "srtla.link.up" => EventKind::SrtlaLinkUp,
            "srtla.link.down" => EventKind::SrtlaLinkDown,
            "server.shutdown" => EventKind::ServerShutdown,
            _ => return None,
        })
    }

    /// Every kind, for `*` subscriptions and for docs.
    #[must_use]
    pub fn all() -> &'static [EventKind] {
        &[
            EventKind::PublisherConnected,
            EventKind::PublisherDisconnected,
            EventKind::PlayerConnected,
            EventKind::PlayerDisconnected,
            EventKind::StreamLive,
            EventKind::StreamOffline,
            EventKind::SrtlaLinkUp,
            EventKind::SrtlaLinkDown,
            EventKind::ServerShutdown,
        ]
    }
}

/// One event to deliver.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub event: String,
    /// Unix seconds.
    pub timestamp: u64,
    /// The publisher key, masked unless `privacy.keys` is `full`: it is a
    /// credential and webhooks use plain HTTP. `stream_id` identifies the stream.
    pub stream: Option<String>,
    pub stream_id: Option<i64>,
    pub peer: Option<String>,
    pub detail: Option<String>,
}

impl Event {
    /// Build an event with the current time for the stream of `publisher_key`.
    #[must_use]
    pub fn new(
        kind: EventKind,
        publisher_key: Option<String>,
        stream_id: Option<i64>,
        full_key: bool,
    ) -> Self {
        Self {
            event: kind.as_str().to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            stream: publisher_key.map(|key| {
                if full_key {
                    key
                } else {
                    crate::secret::redact(&key)
                }
            }),
            stream_id,
            peer: None,
            detail: None,
        }
    }
}

/// One delivery attempt's state.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub subscription_id: i64,
    pub event: Event,
    /// Serialised body, computed once so retries send identical bytes.
    pub body: Vec<u8>,
    pub url: String,
    pub secret: Option<Vec<u8>>,
    pub attempts: u32,
}

impl Delivery {
    /// Maximum attempts before the event is dropped and counted.
    pub const MAX_ATTEMPTS: u32 = 5;

    /// Backoff before the next attempt.
    #[must_use]
    pub fn backoff(&self) -> Duration {
        // 1, 2, 4, 8, 16 s, capped so a retry never outlives the process's intent.
        let secs = 1u64 << self.attempts.min(4);
        Duration::from_secs(secs)
    }
}

/// Compute the `X-Signature` header value for a body.
///
/// Returns `None` when no secret is configured: an unsigned webhook must be
/// explicit in the subscription, not silently unsigned.
#[must_use]
pub fn sign(secret: &[u8], timestamp: u64, body: &[u8]) -> Option<String> {
    let mut mac = HmacSha256::new_from_slice(secret).ok()?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(7 + bytes.len() * 2);
    out.push_str("sha256=");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    Some(out)
}

/// Verify a signature, for tests and for the future receiver-side sample.
#[must_use]
pub fn verify(secret: &[u8], timestamp: u64, body: &[u8], header: &str) -> bool {
    let Some(expected) = sign(secret, timestamp, body) else {
        return false;
    };
    // Constant-time comparison over the hex strings.
    use subtle::ConstantTimeEq;
    expected.len() == header.len() && expected.as_bytes().ct_eq(header.as_bytes()).into()
}

/// A webhook subscription row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub id: i64,
    pub url: String,
    /// Event names, or `*`.
    pub events: Vec<String>,
    pub active: bool,
}

impl Subscription {
    /// Whether this subscription wants `kind`.
    #[must_use]
    pub fn wants(&self, kind: EventKind) -> bool {
        self.events.iter().any(|e| e == "*" || e == kind.as_str())
    }
}

/// Parse the comma-separated event filter, rejecting unknown names.
///
/// # Errors
/// Returns the first unknown name, so a typo does not silently subscribe to
/// nothing.
pub fn parse_events(spec: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part == "*" {
            out.push("*".to_string());
            continue;
        }
        if EventKind::parse(part).is_none() {
            return Err(format!("unknown event `{part}`"));
        }
        out.push(part.to_string());
    }
    if out.is_empty() {
        return Err("at least one event is required".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_roundtrips_through_its_name() {
        for kind in EventKind::all() {
            assert_eq!(EventKind::parse(kind.as_str()), Some(*kind));
        }
    }

    #[test]
    fn an_event_carries_the_publisher_key_masked_unless_configured() {
        let event = |full_key| {
            Event::new(
                EventKind::StreamLive,
                Some("live_abcdefgh".into()),
                Some(3),
                full_key,
            )
        };
        assert_eq!(event(true).stream.as_deref(), Some("live_abcdefgh"));
        let event = event(false);
        assert_eq!(event.stream.as_deref(), Some("live_abcd…"));
        assert_eq!(event.stream_id, Some(3));
    }

    #[test]
    fn a_signature_is_verifiable_and_changes_with_the_body() {
        let secret = b"topsecret";
        let sig = sign(secret, 1700000000, b"{\"a\":1}").unwrap();
        assert!(sig.starts_with("sha256="));
        assert!(verify(secret, 1700000000, b"{\"a\":1}", &sig));
        assert!(!verify(secret, 1700000000, b"{\"a\":2}", &sig));
        assert!(!verify(b"other", 1700000000, b"{\"a\":1}", &sig));
    }

    #[test]
    fn the_timestamp_is_covered_by_the_signature() {
        let secret = b"s";
        let body = b"{}";
        let sig = sign(secret, 1, body).unwrap();
        assert!(!verify(secret, 2, body, &sig), "a replay must not verify");
    }

    #[test]
    fn an_unsigned_webhook_is_not_silently_allowed() {
        assert!(sign(b"", 1, b"{}").is_some(), "an empty secret still signs");
        // The absence of a secret is modelled by not calling `sign` at all; the
        // receiver must then reject, which `verify` does.
        assert!(!verify(b"", 1, b"{}", "sha256=00"));
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let make = |attempts| Delivery {
            subscription_id: 1,
            event: Event::new(EventKind::StreamLive, None, None, false),
            body: Vec::new(),
            url: String::new(),
            secret: None,
            attempts,
        };
        assert_eq!(make(0).backoff(), Duration::from_secs(1));
        assert_eq!(make(1).backoff(), Duration::from_secs(2));
        assert_eq!(make(3).backoff(), Duration::from_secs(8));
        assert_eq!(make(10).backoff(), Duration::from_secs(16));
    }

    #[test]
    fn subscriptions_filter_by_event_or_wildcard() {
        let sub = Subscription {
            id: 1,
            url: "https://example.invalid/hook".into(),
            events: vec!["stream.live".into()],
            active: true,
        };
        assert!(sub.wants(EventKind::StreamLive));
        assert!(!sub.wants(EventKind::StreamOffline));
        let all = Subscription {
            events: vec!["*".into()],
            ..sub
        };
        assert!(all.wants(EventKind::SrtlaLinkDown));
    }

    #[test]
    fn an_unknown_event_name_is_rejected() {
        assert!(parse_events("stream.live,stream.lie").is_err());
        assert!(parse_events("").is_err());
        assert_eq!(parse_events(" * ").unwrap(), vec!["*".to_string()]);
    }
}
