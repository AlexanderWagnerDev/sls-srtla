// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! A time target for libsrt's loss report on a publisher socket.
//!
//! libsrt waits for `SRTO_LOSSMAXTTL` further packets before it reports a gap
//! as lost, so a packet that merely took a slower bonded link is not requested
//! again. That wait is counted in **packets**, not time. At a high packet rate
//! 30 packets pass in a few milliseconds; when the sender's bitrate control has
//! fallen to its minimum, the same 30 packets can take hundreds of
//! milliseconds, and the lost packet is requested so late that the
//! retransmission misses its delivery time.
//!
//! [`LossTtl`] turns a time budget into a packet count: it measures the packet
//! rate arriving on the socket and sets `SRTO_LOSSMAXTTL` to the number of
//! packets that arrive within the budget, never above the configured
//! `ingest.loss_max_ttl`. libsrt accepts this option on a connected socket.
//! Nothing in libsrt is changed; the server only adjusts a public option.
//!
//! The budget is a target, not a deadline: the rate is sampled once per
//! second, the count is rounded up and is at least one packet, so at a very
//! low rate one packet's spacing can exceed it. libsrt's separate periodic NAK
//! timer is not affected; over SRTLA, the receiver filters its reports.

use std::time::{Duration, Instant};

/// Minimum spacing of two rate measurements. Shorter windows hold too few
/// packets at low rates to give a usable rate.
pub const MEASURE_EVERY: Duration = Duration::from_secs(1);

/// Minimum loss-report wait for a bonded SRTLA publisher.
///
/// Different mobile links deliver the same stream tens to hundreds of
/// milliseconds apart. Stock libsrt reports a reordered packet lost after
/// `SRTO_LOSSMAXTTL` packets: 30 packets is about 40 ms at 8 Mbit/s, far below
/// the link spread. Premature NAKs then trigger retransmissions that compete
/// with the media for the uplink. Measured with three impaired links (40, 90
/// and 180 ms RTT, jitter 20-50 ms, 1-3 % loss) against the forked receiver's
/// 100..500 ms hold, 50 ms collapsed at 338 continuity errors while 300 ms
/// delivered every packet; see `docs/CONFIGURATION.md`.
pub const SRTLA_MIN_LOSS_REPORT: Duration = Duration::from_millis(300);

/// Packet ceiling that covers [`SRTLA_MIN_LOSS_REPORT`] up to about 35 Mbit/s
/// (3300 packets/s); above that the ceiling shortens the wait.
pub const SRTLA_MIN_LOSS_MAX_TTL: i32 = 1000;

/// Effective `(loss_max_ttl, loss_report_max)` for one publisher.
///
/// Plain SRT keeps the configured values. An SRTLA publisher gets a wait long
/// enough for the bonded links' spread whenever the time target is enabled;
/// `loss_report_max_ms = 0` or `loss_max_ttl = 0` keeps the configured values
/// fixed.
#[must_use]
pub fn srtla_policy(cap: i32, budget: Duration) -> (i32, Duration) {
    if budget.is_zero() || cap == 0 {
        (cap, budget)
    } else {
        (
            cap.max(SRTLA_MIN_LOSS_MAX_TTL),
            budget.max(SRTLA_MIN_LOSS_REPORT),
        )
    }
}

/// Adapts `SRTO_LOSSMAXTTL` of one publisher socket to its packet rate.
#[derive(Debug, Clone)]
pub struct LossTtl {
    /// The configured upper bound (`ingest.loss_max_ttl`).
    cap: i32,
    /// The target time a gap waits for reordered packets.
    budget: Duration,
    /// The value set on the socket now.
    current: i32,
    /// Cumulative received packets and when they were read.
    last: Option<(i64, Instant)>,
}

impl LossTtl {
    /// A socket that starts with the configured `cap`, which libsrt inherited
    /// from the listener.
    #[must_use]
    pub fn new(cap: i32, budget: Duration) -> Self {
        Self {
            cap,
            budget,
            current: cap,
            last: None,
        }
    }

    /// Whether this socket needs measurements at all: not when the bound is
    /// off (`budget` 0) or libsrt does not wait anyway (`cap` 0).
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.cap > 0 && !self.budget.is_zero()
    }

    /// Whether a measurement is due at `now`.
    #[must_use]
    pub fn due(&self, now: Instant) -> bool {
        self.enabled()
            && self
                .last
                .is_none_or(|(_, at)| now.saturating_duration_since(at) >= MEASURE_EVERY)
    }

    /// The value set on the socket now.
    #[must_use]
    pub fn current(&self) -> i32 {
        self.current
    }

    /// Feed libsrt's cumulative counter of unique received packets
    /// (`pktRecvUniqueTotal`). libsrt counts down a gap's wait only for
    /// packets it stores, not for duplicates, so the total including
    /// duplicates would overstate the rate and stretch the wait.
    ///
    /// Returns the proposed `SRTO_LOSSMAXTTL` when the socket should change.
    /// Call [`Self::applied`] only after the socket accepts it. A
    /// smaller value is applied at once, so a falling rate shortens the wait
    /// immediately. A larger value is applied only when it is at least a
    /// quarter above the current one: libsrt resets its adaptive tolerance
    /// whenever the option is set, and a rate that wobbles by a few percent
    /// must not do that every second.
    pub fn observe(&mut self, recv_total: i64, now: Instant) -> Option<i32> {
        if !self.enabled() {
            return None;
        }
        let previous = self.last.replace((recv_total, now));
        let (before, at) = previous?;
        let elapsed = now.saturating_duration_since(at);
        let packets = recv_total.saturating_sub(before);
        if packets <= 0 || elapsed.is_zero() {
            // An idle publisher gives no rate; keep what is set.
            return None;
        }
        let target = self.target(packets, elapsed);
        // At least a quarter more: 4 * target >= 5 * current, in i64 so the
        // products cannot overflow.
        let grows_enough = 4 * i64::from(target) >= 5 * i64::from(self.current);
        let change = target < self.current || grows_enough;
        if change && target != self.current {
            Some(target)
        } else {
            None
        }
    }

    /// Record a successful socket option update. Failed updates leave the
    /// applied value unchanged, so the next measurement can retry them.
    pub fn applied(&mut self, ttl: i32) {
        self.current = ttl;
    }

    /// The packets that arrive within the budget at the measured rate, rounded
    /// up and kept within 1..=cap. At least one packet of reordering is always
    /// tolerated, so two links that swap neighbours do not cause a request.
    fn target(&self, packets: i64, elapsed: Duration) -> i32 {
        let per_budget = packets as f64 * self.budget.as_secs_f64() / elapsed.as_secs_f64();
        let wanted = per_budget.ceil();
        if wanted >= f64::from(self.cap) {
            self.cap
        } else {
            (wanted as i32).max(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Duration = Duration::from_millis(50);

    /// Feed one second at `pps` packets per second, starting from `total`.
    fn second(ttl: &mut LossTtl, total: &mut i64, at: &mut Instant, pps: i64) -> Option<i32> {
        *total += pps;
        *at += Duration::from_secs(1);
        let target = ttl.observe(*total, *at);
        if let Some(value) = target {
            ttl.applied(value);
        }
        target
    }

    fn started(cap: i32) -> (LossTtl, i64, Instant) {
        let mut ttl = LossTtl::new(cap, BUDGET);
        let at = Instant::now();
        assert_eq!(
            ttl.observe(0, at),
            None,
            "the first reading is only a baseline"
        );
        (ttl, 0, at)
    }

    #[test]
    fn failed_socket_update_leaves_applied_value_and_can_retry() {
        let (mut ttl, _, at) = started(30);
        assert_eq!(ttl.observe(100, at + MEASURE_EVERY), Some(5));
        assert_eq!(ttl.current(), 30);
        assert_eq!(ttl.observe(200, at + MEASURE_EVERY * 2), Some(5));
        ttl.applied(5);
        assert_eq!(ttl.current(), 5);
        assert_eq!(ttl.observe(300, at + MEASURE_EVERY * 3), None);
    }

    #[test]
    fn loss_ttl_keeps_the_cap_while_the_cap_fits_in_the_budget() {
        // 1000 packets/s: 50 ms hold 50 packets, more than the cap of 30.
        let (mut ttl, mut total, mut at) = started(30);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 1000), None);
        assert_eq!(ttl.current(), 30);
    }

    #[test]
    fn loss_ttl_shrinks_at_once_when_the_rate_falls() {
        // 100 packets/s: 50 ms hold 5 packets.
        let (mut ttl, mut total, mut at) = started(30);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 100), Some(5));
        assert_eq!(ttl.current(), 5);
    }

    #[test]
    fn loss_ttl_rounds_up_and_never_goes_below_one_packet() {
        let (mut ttl, mut total, mut at) = started(30);
        // 30 packets/s: 1.5 packets in 50 ms, rounded up to 2.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 30), Some(2));
        // 2 packets/s: 0.1 packets in 50 ms, still 1.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 2), Some(1));
    }

    #[test]
    fn loss_ttl_grows_back_only_by_a_clear_step() {
        let (mut ttl, mut total, mut at) = started(30);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 200), Some(10));
        // 240/s asks for 12: 20 % more, under a quarter, so nothing is set.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 240), None);
        // 260/s asks for 13: 30 % more, so it is set.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 260), Some(13));
        // Back at full rate the cap returns.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 2000), Some(30));
    }

    #[test]
    fn loss_ttl_does_not_grow_by_one_packet_from_a_small_value() {
        // 5 -> 6 is 20 %: one packet more must not reset libsrt's tolerance.
        let (mut ttl, mut total, mut at) = started(30);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 100), Some(5));
        assert_eq!(second(&mut ttl, &mut total, &mut at, 120), None);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 100), None);
        assert_eq!(ttl.current(), 5);
        // 5 -> 7 is 40 %, so it is set.
        assert_eq!(second(&mut ttl, &mut total, &mut at, 140), Some(7));
    }

    #[test]
    fn loss_ttl_keeps_its_value_while_the_publisher_is_idle() {
        let (mut ttl, mut total, mut at) = started(30);
        assert_eq!(second(&mut ttl, &mut total, &mut at, 100), Some(5));
        assert_eq!(second(&mut ttl, &mut total, &mut at, 0), None);
        assert_eq!(ttl.current(), 5);
    }

    #[test]
    fn loss_ttl_is_off_with_a_zero_budget_or_a_zero_cap() {
        for (cap, budget) in [(30, Duration::ZERO), (0, BUDGET)] {
            let mut ttl = LossTtl::new(cap, budget);
            let at = Instant::now();
            assert!(!ttl.due(at));
            assert_eq!(ttl.observe(0, at), None);
            assert_eq!(ttl.observe(10, at + Duration::from_secs(1)), None);
        }
    }

    #[test]
    fn loss_ttl_measures_at_most_once_per_second() {
        let mut ttl = LossTtl::new(30, BUDGET);
        let at = Instant::now();
        assert!(ttl.due(at));
        ttl.observe(0, at);
        assert!(!ttl.due(at + Duration::from_millis(999)));
        assert!(ttl.due(at + MEASURE_EVERY));
    }

    #[test]
    fn srtla_policy_raises_short_wait_and_keeps_fixed_zero() {
        let (cap, budget) = srtla_policy(30, Duration::from_millis(50));
        assert_eq!(cap, SRTLA_MIN_LOSS_MAX_TTL);
        assert_eq!(budget, SRTLA_MIN_LOSS_REPORT);
        // Fixed TTL is the explicit opt-out and stays untouched.
        assert_eq!(srtla_policy(30, Duration::ZERO), (30, Duration::ZERO));
        assert_eq!(
            srtla_policy(0, Duration::from_millis(50)),
            (0, Duration::from_millis(50))
        );
        // Values above the floor are operator choices and pass through.
        let longer = Duration::from_millis(500);
        assert_eq!(srtla_policy(2000, longer), (2000, longer));
    }
}
