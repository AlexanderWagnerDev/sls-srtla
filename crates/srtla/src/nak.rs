// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev

//! Holds back SRT loss reports for packets that are only late.
//!
//! Bonded links deliver one SRT stream with different delays, so a packet on
//! the slower link looks missing until it arrives. libsrt waits for a number of
//! packets (`SRTO_LOSSMAXTTL`) before its first report of a gap, but its
//! *periodic* NAK lists every open gap, however young. The sender then repeats
//! packets that are still on their way.
//!
//! [`NakHold`] measures how late first-time packets really arrive in this group
//! and removes younger gaps from a NAK before it reaches the sender. Nothing is
//! lost by that: libsrt repeats the periodic NAK until the gap is closed, so a
//! packet that is really missing is requested once the gap is old enough. The
//! filter therefore only acts on a session whose handshake shows a periodic NAK
//! and no packet filter, and without reordering the wait is zero.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::packet::{SRT_HEADER_LEN, SrtSession};
use crate::receiver::{SRT_SEQUENCE_MASK, SequenceWindow, sequence_distance};

/// Longest time a gap is held back, whatever the links do.
const MAX_HOLD: Duration = Duration::from_millis(300);

/// The hold never exceeds this fraction of the negotiated latency, so that a
/// retransmission still has time to arrive.
const LATENCY_FRACTION: u32 = 4;

/// Added to the measured delay, together with a quarter of it.
const MARGIN: Duration = Duration::from_millis(10);

/// Resolution of the progress log.
const MARK_EVERY: Duration = Duration::from_millis(5);

/// Marks kept: together they cover more than [`MAX_HOLD`].
const MAX_MARKS: usize = 64;

/// A measured delay counts for one to two of these windows.
const DELAY_WINDOW: Duration = Duration::from_secs(5);

/// Bit that marks the first word of a range in an SRT loss list.
const RANGE_BIT: u32 = 0x8000_0000;

/// What to do with one NAK.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Forward it unchanged.
    Forward,
    /// Forward this one, which leaves out the young gaps.
    Shortened(Vec<u8>),
    /// Every gap in it is young: drop it.
    Hold,
}

/// The loss-report filter of one group.
#[derive(Debug)]
pub(crate) struct NakHold {
    /// Longest hold for the current SRT session; zero while the filter is off.
    limit: Duration,
    /// Highest data sequence number so far.
    highest: Option<u32>,
    /// When the highest number moved on: the number it left and the time, at
    /// most one entry per [`MARK_EVERY`], oldest first.
    marks: VecDeque<(u32, Instant)>,
    /// Numbers whose original packet arrived, so that a second copy of it does
    /// not count as late. A retransmission does not enter: the original it
    /// overtook still shows how late its link is.
    originals: SequenceWindow,
    /// Largest delay in the current window and in the one before.
    delay: Duration,
    previous_delay: Duration,
    window_start: Option<Instant>,
}

impl NakHold {
    pub(crate) const fn new() -> Self {
        Self {
            limit: Duration::ZERO,
            highest: None,
            marks: VecDeque::new(),
            originals: SequenceWindow::new(),
            delay: Duration::ZERO,
            previous_delay: Duration::ZERO,
            window_start: None,
        }
    }

    /// The SRT endpoint accepted a session: start over with its settings.
    pub(crate) fn start_session(&mut self, session: SrtSession) {
        *self = Self::new();
        if session.periodic_nak && !session.packet_filter {
            let latency = Duration::from_millis(u64::from(session.latency_ms));
            self.limit = MAX_HOLD.min(latency / LATENCY_FRACTION);
        }
    }

    /// Account one SRT data packet from any link of the group.
    pub(crate) fn observe_data(&mut self, sequence: u32, retransmission: bool, now: Instant) {
        if self.limit.is_zero() {
            return;
        }
        let first_original = !retransmission && self.originals.observe_unique(sequence, false);
        let Some(highest) = self.highest else {
            self.highest = Some(sequence);
            return;
        };
        let distance = sequence_distance(sequence, highest);
        if distance > 0 {
            if self
                .marks
                .back()
                .is_none_or(|(_, at)| now.saturating_duration_since(*at) >= MARK_EVERY)
            {
                if self.marks.len() == MAX_MARKS {
                    self.marks.pop_front();
                }
                self.marks.push_back((highest, now));
            }
            self.highest = Some(sequence);
        } else if distance < 0
            && first_original
            && let Some(passed) = self.passed_at(sequence)
        {
            let delay = now.saturating_duration_since(passed);
            // Waiting only pays off when the hold can cover the delay. A longer
            // one would slow down real loss reports and save nothing.
            if delay <= self.limit {
                self.rotate(now);
                self.delay = self.delay.max(delay);
            }
        }
    }

    /// When the stream moved past `sequence`, if the log still covers it.
    fn passed_at(&self, sequence: u32) -> Option<Instant> {
        self.marks
            .iter()
            .rev()
            .find(|(left, _)| sequence_distance(sequence, *left) >= 0)
            .map(|(_, at)| *at)
    }

    fn rotate(&mut self, now: Instant) {
        let start = *self.window_start.get_or_insert(now);
        let elapsed = now.saturating_duration_since(start);
        if elapsed < DELAY_WINDOW {
            return;
        }
        self.previous_delay = if elapsed < DELAY_WINDOW * 2 {
            self.delay
        } else {
            Duration::ZERO
        };
        self.delay = Duration::ZERO;
        self.window_start = Some(now);
    }

    /// How long a gap must be open before it may be reported.
    fn hold(&mut self, now: Instant) -> Duration {
        self.rotate(now);
        let delay = self.delay.max(self.previous_delay);
        if delay.is_zero() {
            Duration::ZERO
        } else {
            (delay + delay / 4 + MARGIN).min(self.limit)
        }
    }

    /// Judge one NAK from the SRT endpoint.
    pub(crate) fn filter(&mut self, datagram: &[u8], now: Instant) -> Verdict {
        if self.limit.is_zero() {
            return Verdict::Forward;
        }
        let hold = self.hold(now);
        // Everything from this number on was passed less than `hold` ago.
        let Some(young) = self
            .marks
            .iter()
            .find(|(_, at)| now.saturating_duration_since(*at) < hold)
            .map(|(left, _)| *left)
        else {
            return Verdict::Forward;
        };
        let Some((header, list)) = datagram.split_at_checked(SRT_HEADER_LEN) else {
            return Verdict::Forward;
        };
        let (words, rest) = list.as_chunks::<4>();
        if words.is_empty() || !rest.is_empty() {
            return Verdict::Forward;
        }

        let is_old = |sequence: u32| sequence_distance(sequence, young) < 0;
        let mut kept = header.to_vec();
        let mut changed = false;
        let mut words = words.iter().map(|word| u32::from_be_bytes(*word));
        while let Some(word) = words.next() {
            let first = word & SRT_SEQUENCE_MASK;
            if word & RANGE_BIT == 0 {
                if is_old(first) {
                    kept.extend_from_slice(&first.to_be_bytes());
                } else {
                    changed = true;
                }
                continue;
            }
            // A range without its end is not a loss list we understand.
            let Some(last) = words.next() else {
                return Verdict::Forward;
            };
            if !is_old(first) {
                changed = true;
                continue;
            }
            let mut end = last & SRT_SEQUENCE_MASK;
            if !is_old(end) {
                changed = true;
                end = young.wrapping_sub(1) & SRT_SEQUENCE_MASK;
            }
            if end == first {
                kept.extend_from_slice(&first.to_be_bytes());
            } else {
                kept.extend_from_slice(&word.to_be_bytes());
                kept.extend_from_slice(&end.to_be_bytes());
            }
        }
        if !changed {
            Verdict::Forward
        } else if kept.len() == SRT_HEADER_LEN {
            Verdict::Hold
        } else {
            Verdict::Shortened(kept)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SESSION: SrtSession = SrtSession {
        latency_ms: 2000,
        periodic_nak: true,
        packet_filter: false,
    };

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn nak(words: &[u32]) -> Vec<u8> {
        let mut datagram = vec![0u8; SRT_HEADER_LEN];
        datagram[..2].copy_from_slice(&[0x80, 0x03]);
        for word in words {
            datagram.extend_from_slice(&word.to_be_bytes());
        }
        datagram
    }

    /// Even numbers arrive every 2 ms, odd ones `skew` later, until `count`.
    /// Returns the filter and the time of the last arrival.
    fn skewed(session: SrtSession, base: u32, count: u32, skew: u64) -> (NakHold, Instant) {
        let start = Instant::now();
        let mut hold = NakHold::new();
        hold.start_session(session);
        let mut arrivals: Vec<(u64, u32)> = (0..count)
            .map(|n| (u64::from(n) * 2 + u64::from(n % 2) * skew, n))
            .collect();
        arrivals.sort_unstable();
        let end = u64::from(count) * 2;
        for (at, n) in arrivals.into_iter().filter(|(at, _)| *at <= end) {
            hold.observe_data(
                base.wrapping_add(n) & SRT_SEQUENCE_MASK,
                false,
                start + ms(at),
            );
        }
        (hold, start + ms(end))
    }

    #[test]
    fn a_young_gap_is_held_and_an_old_one_is_reported() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 50);
        // 499 was due 2 ms ago on the slow link, 400 two hundred ms ago.
        assert_eq!(hold.filter(&nak(&[497]), now), Verdict::Hold);
        assert_eq!(hold.filter(&nak(&[400]), now), Verdict::Forward);
        assert_eq!(
            hold.filter(&nak(&[400, 497]), now),
            Verdict::Shortened(nak(&[400]))
        );
    }

    #[test]
    fn a_held_gap_is_reported_once_it_is_older_than_the_measured_delay() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 50);
        assert_eq!(hold.filter(&nak(&[497]), now), Verdict::Hold);
        assert_eq!(hold.filter(&nak(&[497]), now + ms(100)), Verdict::Forward);
    }

    #[test]
    fn a_range_is_cut_at_the_first_young_number() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 50);
        let Verdict::Shortened(cut) = hold.filter(&nak(&[RANGE_BIT | 400, 498]), now) else {
            panic!("the range must be shortened");
        };
        let words: Vec<u32> = cut[SRT_HEADER_LEN..]
            .chunks(4)
            .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(words[0], RANGE_BIT | 400);
        assert!((440..480).contains(&words[1]), "{words:?}");
    }

    #[test]
    fn sequence_wraparound_does_not_confuse_young_and_old() {
        let base = SRT_SEQUENCE_MASK - 450;
        let (mut hold, now) = skewed(SESSION, base, 500, 50);
        let at = |n: u32| base.wrapping_add(n) & SRT_SEQUENCE_MASK;
        assert_eq!(hold.filter(&nak(&[at(497)]), now), Verdict::Hold);
        assert_eq!(hold.filter(&nak(&[at(400)]), now), Verdict::Forward);
    }

    #[test]
    fn without_reordering_every_nak_passes_at_once() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 0);
        assert_eq!(hold.filter(&nak(&[498]), now), Verdict::Forward);
    }

    #[test]
    fn a_retransmission_does_not_count_as_a_late_packet() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 0);
        hold.observe_data(450, true, now);
        assert_eq!(hold.filter(&nak(&[498]), now), Verdict::Forward);
    }

    #[test]
    fn a_second_copy_of_a_packet_does_not_count_as_late() {
        let start = Instant::now();
        let mut hold = NakHold::new();
        hold.start_session(SESSION);
        for (sequence, at) in [(1, 0), (2, 10), (1, 200), (4, 210)] {
            hold.observe_data(sequence, false, start + ms(at));
        }
        assert_eq!(hold.filter(&nak(&[3]), start + ms(220)), Verdict::Forward);
    }

    #[test]
    fn an_original_overtaken_by_its_retransmission_still_counts_as_late() {
        let start = Instant::now();
        let mut hold = NakHold::new();
        hold.start_session(SESSION);
        for (sequence, retransmission, at) in [
            (1, false, 0),
            (3, false, 10),
            (2, true, 30),
            (2, false, 60),
            (5, false, 70),
        ] {
            hold.observe_data(sequence, retransmission, start + ms(at));
        }
        assert_eq!(hold.filter(&nak(&[4]), start + ms(80)), Verdict::Hold);
    }

    #[test]
    fn the_hold_ends_after_the_links_stop_reordering() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 50);
        let later = now + DELAY_WINDOW * 3;
        hold.observe_data(600, false, later);
        assert_eq!(hold.filter(&nak(&[550]), later), Verdict::Forward);
    }

    #[test]
    fn the_hold_never_exceeds_a_quarter_of_the_latency() {
        let short = SrtSession {
            latency_ms: 240,
            ..SESSION
        };
        // 55 ms measured plus margin would be more than 60 ms.
        let (mut hold, now) = skewed(short, 0, 500, 50);
        assert_eq!(hold.hold(now), ms(60));
        // A delay the hold cannot cover is not waited for.
        let (mut hold, now) = skewed(short, 0, 500, 100);
        assert_eq!(hold.hold(now), Duration::ZERO);
    }

    #[test]
    fn a_session_that_does_not_repeat_its_naks_is_never_filtered() {
        for session in [
            SrtSession {
                periodic_nak: false,
                ..SESSION
            },
            SrtSession {
                packet_filter: true,
                ..SESSION
            },
        ] {
            let (mut hold, now) = skewed(session, 0, 500, 50);
            assert_eq!(hold.filter(&nak(&[497]), now), Verdict::Forward);
        }
    }

    #[test]
    fn a_loss_list_that_is_not_understood_passes_unchanged() {
        let (mut hold, now) = skewed(SESSION, 0, 500, 50);
        assert_eq!(hold.filter(&nak(&[]), now), Verdict::Forward);
        assert_eq!(hold.filter(&nak(&[RANGE_BIT | 497]), now), Verdict::Forward);
        let mut odd = nak(&[497]);
        odd.push(0);
        assert_eq!(hold.filter(&odd, now), Verdict::Forward);
        assert_eq!(hold.filter(&[0x80, 0x03], now), Verdict::Forward);
    }

    proptest! {
        #[test]
        fn a_filtered_nak_is_never_longer(words in prop::collection::vec(any::<u32>(), 0..64)) {
            let (mut hold, now) = skewed(SESSION, 0, 200, 50);
            let datagram = nak(&words);
            if let Verdict::Shortened(cut) = hold.filter(&datagram, now) {
                prop_assert!(cut.len() <= datagram.len());
                prop_assert!(cut.len() > SRT_HEADER_LEN);
            }
        }
    }
}
