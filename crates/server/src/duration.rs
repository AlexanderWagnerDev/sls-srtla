// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Serde helper for durations written as `"500ms"`, `"10s"`, `"2m"` or `"1h"`.
//!
//! A bare number is read as seconds, so `latency = 2000` and
//! `latency = "2000ms"` mean the same thing. Written as its own module so the
//! configuration format does not depend on a protocol crate.

use serde::{Deserialize, Deserializer, Serializer};
use std::time::Duration;

/// Serialise a duration as a string with a unit.
///
/// # Errors
/// Propagates the serialiser's error.
pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&to_string(*value))
}

/// Deserialise a duration from a string with a unit or a number of seconds.
///
/// # Errors
/// Returns an error naming the accepted forms when the value cannot be read.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Seconds(u64),
    }
    match Raw::deserialize(deserializer)? {
        Raw::Seconds(s) => Ok(Duration::from_secs(s)),
        Raw::Text(text) => parse(&text).map_err(serde::de::Error::custom),
    }
}

/// The shortest exact string for a duration.
fn to_string(value: Duration) -> String {
    let ms = value.as_millis();
    if ms != 0 && ms.is_multiple_of(3_600_000) {
        format!("{}h", ms / 3_600_000)
    } else if ms != 0 && ms.is_multiple_of(60_000) {
        format!("{}m", ms / 60_000)
    } else if ms != 0 && ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

/// Read `"<number><unit>"`, the unit being `ms`, `s`, `m` or `h`.
fn parse(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let (number, unit) = if let Some(rest) = text.strip_suffix("ms") {
        (rest, "ms")
    } else if let Some(rest) = text.strip_suffix('s') {
        (rest, "s")
    } else if let Some(rest) = text.strip_suffix('m') {
        (rest, "m")
    } else if let Some(rest) = text.strip_suffix('h') {
        (rest, "h")
    } else {
        // No unit: seconds, like a bare number.
        (text, "s")
    };
    let value: u64 = number
        .trim()
        .parse()
        .map_err(|_| format!("`{text}` is not a duration (try `500ms`, `10s`, `2m`, `1h`)"))?;
    let seconds = |factor: u64| {
        value
            .checked_mul(factor)
            .map(Duration::from_secs)
            .ok_or_else(|| format!("`{text}` is too large for a duration"))
    };
    match unit {
        "ms" => Ok(Duration::from_millis(value)),
        "s" => Ok(Duration::from_secs(value)),
        "m" => seconds(60),
        _ => seconds(3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct Holder {
        #[serde(with = "crate::duration")]
        value: Duration,
    }

    fn roundtrip(text: &str) -> Duration {
        let parsed: Holder = toml::from_str(&format!("value = {text}")).unwrap();
        let written = toml::to_string(&parsed).unwrap();
        let again: Holder = toml::from_str(&written).unwrap();
        assert_eq!(parsed, again, "roundtrip through {written}");
        parsed.value
    }

    #[test]
    fn every_unit_is_read() {
        assert_eq!(roundtrip("\"500ms\""), Duration::from_millis(500));
        assert_eq!(roundtrip("\"10s\""), Duration::from_secs(10));
        assert_eq!(roundtrip("\"2m\""), Duration::from_secs(120));
        assert_eq!(roundtrip("\"1h\""), Duration::from_secs(3600));
    }

    #[test]
    fn a_bare_number_is_seconds() {
        assert_eq!(roundtrip("30"), Duration::from_secs(30));
    }

    #[test]
    fn a_bad_value_names_the_accepted_forms() {
        let err = toml::from_str::<Holder>("value = \"soon\"").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("500ms"), "{msg}");
    }

    #[test]
    fn an_overflowing_value_is_an_error_not_a_wrapped_duration() {
        for text in ["\"18446744073709551615m\"", "\"5124095576030432h\""] {
            let err = toml::from_str::<Holder>(&format!("value = {text}")).unwrap_err();
            assert!(err.to_string().contains("too large"), "{text}: {err}");
        }
        // The largest values that still fit are read exactly.
        assert_eq!(
            parse("307445734561825860m").unwrap(),
            Duration::from_secs(307_445_734_561_825_860 * 60)
        );
    }

    #[test]
    fn the_shortest_form_is_written() {
        assert_eq!(to_string(Duration::from_secs(10)), "10s");
        assert_eq!(to_string(Duration::from_millis(1500)), "1500ms");
        assert_eq!(to_string(Duration::from_secs(120)), "2m");
        assert_eq!(to_string(Duration::from_secs(3600)), "1h");
    }
}
