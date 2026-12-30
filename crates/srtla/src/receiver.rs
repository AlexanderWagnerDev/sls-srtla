// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev

//! Sans-IO receiver core.
//!
//! [`Receiver`] keeps groups, links, registration state, keepalive echo, ACK
//! batching, timeouts and limits. It never touches a socket: [`Receiver::handle`]
//! consumes one incoming datagram and appends [`Action`]s, [`Receiver::tick`]
//! expires state, and [`Receiver::handle_upstream`] handles what the SRT endpoint
//! sends back.

use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use crate::nak::{NakHold, Verdict};
use crate::packet::{self, Datagram, ID_LEN, Keepalive, SrtlaPacket};

/// Default lifetime of a pending group: within the 4 to 10 second range the
/// specification requires.
pub const DEFAULT_PENDING_GROUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Default link timeout.
///
/// The specification requires at least 4 s (MUST NOT remove earlier) and
/// recommends at least 10 s (SHOULD NOT remove earlier). 10 s satisfies both,
/// and matches what was measured on an existing receiver (about 11 s).
pub const DEFAULT_LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default bound on the number of groups. A single source IP can own at most
/// this many, so it cannot fill the whole group table and deny other senders.
pub const DEFAULT_MAX_GROUPS: usize = 1024;
/// Default per-source group quota (pending and established).
pub const DEFAULT_MAX_GROUPS_PER_SOURCE: usize = 64;

/// Default bound on links per group. The specification wants at least 8.
pub const DEFAULT_MAX_LINKS_PER_GROUP: usize = 32;

/// Default registration burst per source IP.
pub const DEFAULT_REGISTRATION_BURST: u32 = 16;

/// Default sustained registration rate per source IP, per second.
pub const DEFAULT_REGISTRATION_PER_SECOND: u32 = 8;

/// REG2 budget of a source IP, as a multiple of its REG1 budget.
///
/// One group takes a single REG1 but a REG2 for every link, plus the probes
/// before it, and the specification wants room for 8 links behind one address.
const REG2_PER_REG1: u32 = 8;

/// Default size of the direct-mapped rate limit table.
pub const DEFAULT_RATE_LIMIT_SLOTS: usize = 1024;

/// Settings that the wire format does not fix.
#[derive(Debug, Clone)]
pub struct Config {
    /// How long a group created by REG1 survives without a REG2 or SRT data.
    pub pending_group_timeout: Duration,
    /// How long a link survives without an SRT datagram or KEEPALIVE.
    pub link_timeout: Duration,
    /// Hard bound on groups (pending and established together).
    pub max_groups: usize,
    /// Hard bound on groups one source IP may own (pending and established).
    pub max_groups_per_source: usize,
    /// Hard bound on links per group.
    pub max_links_per_group: usize,
    /// REG1 packets a new source IP may send at once. REG2 has its own budget,
    /// eight times as large.
    pub registration_burst: u32,
    /// REG1 packets a source IP regains per second; eight times that for REG2.
    pub registration_per_second: u32,
    /// Slots in each of the direct-mapped registration rate tables.
    pub rate_limit_slots: usize,
    /// Throttle SRTLA ACKs on links that reorder or duplicate more than their
    /// peers. Local measurements only; sender-reported values never steer it.
    pub ack_throttle: bool,
    /// Hold back SRT loss reports for packets that are only late because the
    /// links of a group differ in delay. Uses local arrival times only.
    pub nak_hold: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pending_group_timeout: DEFAULT_PENDING_GROUP_TIMEOUT,
            link_timeout: DEFAULT_LINK_TIMEOUT,
            max_groups: DEFAULT_MAX_GROUPS,
            max_groups_per_source: DEFAULT_MAX_GROUPS_PER_SOURCE,
            max_links_per_group: DEFAULT_MAX_LINKS_PER_GROUP,
            registration_burst: DEFAULT_REGISTRATION_BURST,
            registration_per_second: DEFAULT_REGISTRATION_PER_SECOND,
            rate_limit_slots: DEFAULT_RATE_LIMIT_SLOTS,
            ack_throttle: true,
            nak_hold: true,
        }
    }
}

/// Identifier the receiver assigns to a group.
///
/// It is an internal handle, not the 128-byte group ID of the protocol, so it
/// is safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupKey(u64);

impl GroupKey {
    /// The numeric value, for metrics and logs.
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// An SRTLA ACK being assembled for one link.
#[derive(Debug)]
struct AckBatch {
    sequence_numbers: [u32; packet::ACK_MAX_SEQS],
    len: usize,
}

impl AckBatch {
    const fn new() -> Self {
        Self {
            sequence_numbers: [0; packet::ACK_MAX_SEQS],
            len: 0,
        }
    }

    /// Record one sequence number. Returns the finished ACK when the batch is full.
    fn push(&mut self, sequence: u32) -> Option<Vec<u8>> {
        if self.len >= packet::ACK_MAX_SEQS {
            return None;
        }
        self.sequence_numbers[self.len] = sequence;
        self.len += 1;
        if self.len == packet::ACK_MAX_SEQS {
            let ack = packet::ack(&self.sequence_numbers[..self.len]);
            self.len = 0;
            ack
        } else {
            None
        }
    }
}

/// Sequence numbers tracked per link for duplicate detection.
const DUPLICATE_WINDOW_BITS: usize = 1024;

/// Words of the duplicate bitmap.
const DUPLICATE_WINDOW_WORDS: usize = DUPLICATE_WINDOW_BITS / 64;

/// Sequence numbers the unique window keeps room for behind its first
/// observation, so a packet arriving just before it is still credited.
const UNIQUE_BACKWARD: usize = DUPLICATE_WINDOW_BITS / 2;

/// Distance behind the highest number at which a window re-anchors.
///
/// That far back the number cannot be a reorder of the current SRT session:
/// a sender keeps its SRTLA group and links when its SRT caller reconnects,
/// and the new session starts at a random sequence number.
const UNIQUE_REANCHOR: i64 = DUPLICATE_WINDOW_BITS as i64;

/// Packets after an SRT HANDSHAKE during which a window may re-anchor.
///
/// Distance alone does not prove a new session: SRT may retransmit a packet
/// that lies further back than [`UNIQUE_REANCHOR`]. So a window re-anchors
/// only shortly after a handshake passed through its group, when the next
/// packets are expected to start a new sequence space. The span also covers
/// stragglers of the old session still in flight on slower links.
const REANCHOR_ARMED: u16 = 1024;

/// The SRT sequence space is 31 bits wide.
pub(crate) const SRT_SEQUENCE_MASK: u32 = 0x7FFF_FFFF;

/// Minimum elapsed time before the throughput window is closed and the
/// estimate updated.
const THROUGHPUT_WINDOW: Duration = Duration::from_secs(1);

/// RFC 3550 smoothing gain for inter-arrival jitter: J += (|D| - J) / 16.
const JITTER_GAIN: f64 = 16.0;

/// Data packets per SRTLA ACK on a healthy link: one full batch.
pub const ACK_EVERY: u32 = 10;

/// Longest ACK interval a throttled link may reach: four batches.
const ACK_STRIDE_MAX: u32 = ACK_EVERY * 4;

/// How often a link's local quality is evaluated.
const QUALITY_PERIOD: Duration = Duration::from_secs(5);

/// A link is never throttled during its first seconds; a fresh path has no
/// history and a penalty would only slow its startup.
const QUALITY_GRACE: Duration = Duration::from_secs(10);

/// Minimum packets in one window before its ratios mean anything.
const QUALITY_MIN_PACKETS: u64 = 100;

/// Silence after which a link that sends again is treated as recovering.
const RECOVERY_GAP: Duration = Duration::from_secs(5);

/// How long a recovered link is exempt from the ACK throttle.
const RECOVERY_PERIOD: Duration = Duration::from_secs(10);

/// How a sequence number arrived, from the point of view of one link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrival {
    /// The next expected number or a gap that is new: normal delivery.
    New,
    /// A number this link already delivered.
    Duplicate,
    /// A number older than one this link already delivered.
    Reordered,
}

/// A sliding bitmap of the last [`DUPLICATE_WINDOW_BITS`] SRT sequence numbers.
///
/// Bit `p` stands for `base + p` in the 31-bit sequence space; the window only
/// moves forward. It is a fixed array, so a link pays the same memory whatever
/// it receives, and observing a number allocates nothing.
#[derive(Debug)]
pub(crate) struct SequenceWindow {
    base: u32,
    /// Highest number delivered on this link, for reordering detection.
    highest: u32,
    words: [u64; DUPLICATE_WINDOW_WORDS],
    initialized: bool,
    /// Observations left in which a far-behind number re-anchors the window;
    /// set by [`Self::arm`] when an SRT handshake passes.
    armed: u16,
}

impl SequenceWindow {
    pub(crate) const fn new() -> Self {
        Self {
            base: 0,
            highest: 0,
            words: [0; DUPLICATE_WINDOW_WORDS],
            initialized: false,
            armed: 0,
        }
    }

    /// An SRT handshake passed: a new session may start a new sequence space.
    fn arm(&mut self) {
        self.armed = REANCHOR_ARMED;
    }

    /// Whether `sequence` starts a new sequence space: far behind the highest
    /// number, shortly after a handshake, and not a retransmission - a new
    /// session does not open with one. Uses up one armed observation.
    fn starts_new_space(&mut self, sequence: u32, retransmission: bool) -> bool {
        if self.armed == 0 {
            return false;
        }
        self.armed -= 1;
        !retransmission && sequence_distance(sequence, self.highest) < -UNIQUE_REANCHOR
    }

    /// Record one sequence number and classify it.
    ///
    /// A number older than the window is `Reordered`: with a bounded window it
    /// cannot be classified any more, but it did arrive late.
    fn observe(&mut self, sequence: u32, retransmission: bool) -> Arrival {
        let sequence = sequence & SRT_SEQUENCE_MASK;
        if !self.initialized {
            self.initialized = true;
            self.base = sequence;
            self.highest = sequence;
            self.set_bit(0);
            return Arrival::New;
        }
        // A new SRT session on a retained link, not a reorder: start over
        // there, as the unique window does.
        if self.starts_new_space(sequence, retransmission) {
            self.anchor(sequence);
            return Arrival::New;
        }
        let late = sequence_distance(sequence, self.highest) < 0;
        if sequence_distance(sequence, self.highest) > 0 {
            self.highest = sequence;
        }
        let distance = sequence_distance(sequence, self.base);
        if distance < 0 {
            return Arrival::Reordered;
        }
        let position = self.advance_to(usize::try_from(distance).unwrap_or(usize::MAX));
        let seen = self.get_bit(position);
        self.set_bit(position);
        if seen {
            Arrival::Duplicate
        } else if late {
            Arrival::Reordered
        } else {
            Arrival::New
        }
    }

    /// Record one sequence number for cross-link deduplication.
    ///
    /// Returns `true` only for the first arrival of a number inside the
    /// window, whether it was in order or late. A number that already left the
    /// window is unknown - unless it lies a whole window behind the highest
    /// number shortly after an SRT handshake: then it belongs to a new SRT
    /// sequence space on a retained group, and the window re-anchors on it
    /// instead of staying useless.
    pub(crate) fn observe_unique(&mut self, sequence: u32, retransmission: bool) -> bool {
        let sequence = sequence & SRT_SEQUENCE_MASK;
        if !self.initialized {
            self.anchor(sequence);
            return true;
        }
        let new_space = self.starts_new_space(sequence, retransmission);
        if sequence_distance(sequence, self.highest) > 0 {
            self.highest = sequence;
        }
        let distance = sequence_distance(sequence, self.base);
        if distance < 0 {
            if new_space {
                self.anchor(sequence);
                return true;
            }
            return false;
        }
        let position = self.advance_to(usize::try_from(distance).unwrap_or(usize::MAX));
        let seen = self.get_bit(position);
        self.set_bit(position);
        !seen
    }

    /// Start the window on `sequence`, with room behind it for late packets.
    fn anchor(&mut self, sequence: u32) {
        self.initialized = true;
        self.base = sequence.wrapping_sub(UNIQUE_BACKWARD as u32) & SRT_SEQUENCE_MASK;
        self.highest = sequence;
        self.words = [0; DUPLICATE_WINDOW_WORDS];
        self.armed = 0;
        self.set_bit(UNIQUE_BACKWARD);
    }

    /// Move the window forward until `position` is inside it; returns the
    /// adjusted position.
    fn advance_to(&mut self, mut position: usize) -> usize {
        if position >= DUPLICATE_WINDOW_BITS {
            let shift = position - (DUPLICATE_WINDOW_BITS - 1);
            self.shift_right(shift);
            self.base = self.base.wrapping_add(shift as u32) & SRT_SEQUENCE_MASK;
            position -= shift;
        }
        position
    }

    fn get_bit(&self, position: usize) -> bool {
        self.words
            .get(position / 64)
            .is_some_and(|word| word & (1u64 << (position % 64)) != 0)
    }

    fn set_bit(&mut self, position: usize) {
        if let Some(word) = self.words.get_mut(position / 64) {
            *word |= 1u64 << (position % 64);
        }
    }

    /// Drop the lowest `shift` bits, moving the window forward.
    fn shift_right(&mut self, shift: usize) {
        if shift >= DUPLICATE_WINDOW_BITS {
            self.words = [0; DUPLICATE_WINDOW_WORDS];
            return;
        }
        let word_shift = shift / 64;
        let bit_shift = shift % 64;
        if word_shift > 0 {
            for index in 0..DUPLICATE_WINDOW_WORDS {
                self.words[index] = self.words.get(index + word_shift).copied().unwrap_or(0);
            }
        }
        if bit_shift > 0 {
            for index in 0..DUPLICATE_WINDOW_WORDS {
                let high = self.words.get(index + 1).copied().unwrap_or(0) << (64 - bit_shift);
                self.words[index] = (self.words[index] >> bit_shift) | high;
            }
        }
    }
}

/// Signed distance from `base` to `sequence` in the 31-bit sequence space.
pub(crate) fn sequence_distance(sequence: u32, base: u32) -> i64 {
    let forward = sequence.wrapping_sub(base) & SRT_SEQUENCE_MASK;
    if forward > SRT_SEQUENCE_MASK / 2 {
        i64::from(forward) - i64::from(SRT_SEQUENCE_MASK) - 1
    } else {
        i64::from(forward)
    }
}

/// One UDP path inside a group.
#[derive(Debug)]
struct Link {
    last_seen: Instant,
    first_seen: Instant,
    ack: AckBatch,
    /// SRT data packets received on this link.
    packets: u64,
    /// Packets the sender marked as retransmissions (SRT MSGNO bit 26).
    retrans: u64,
    /// Round-trip estimate the sender reported in an extended KEEPALIVE.
    rtt_ms: Option<f64>,
    /// Repeated SRT sequence numbers, counted over `sequence_window`.
    duplicates: u64,
    /// Sequence numbers that arrived behind one already delivered.
    reordered: u64,
    /// Non-retransmission packets in the quality window.
    quality_packets: u64,
    quality_reordered: u64,
    quality_duplicates: u64,
    /// The last [`DUPLICATE_WINDOW_BITS`] SRT sequence numbers of this link.
    sequence_window: SequenceWindow,
    /// RFC 3550 inter-arrival jitter, smoothed, in milliseconds.
    jitter_ms: Option<f64>,
    /// Arrival time of the previous data packet.
    last_data: Option<Instant>,
    /// Interval between the two previous data packets.
    last_interval: Option<Duration>,
    /// SRT data bytes received since `throughput_start`.
    throughput_bytes: u64,
    /// Bytes of packets no other link delivered first, since `throughput_start`.
    unique_bytes: u64,
    /// Start of the current throughput window.
    throughput_start: Instant,
    /// The last completed throughput estimate, in kbit/s.
    throughput_kbit_s: Option<f64>,
    /// The last completed estimate of first-delivered traffic, in kbit/s.
    unique_kbit_s: Option<f64>,
    /// First-delivered bytes since the group's share window opened.
    share_bytes: u64,
    /// Share of the group's first-delivered bytes in the last completed
    /// window, in percent.
    share_pct: Option<f64>,
    /// Last raw one-way delay: local monotonic ms minus the sender's timestamp.
    owd_raw_ms: Option<i64>,
    /// Start of the current quality window.
    eval_at: Instant,
    /// `packets`, `reordered` and `duplicates` when the quality window opened.
    eval_quality_packets: u64,
    eval_quality_reordered: u64,
    eval_quality_duplicates: u64,
    /// Data packets per SRTLA ACK: `ACK_EVERY` on a healthy link.
    ack_stride: u32,
    /// ACK batch credit accumulated since the last ACK.
    ack_credit: u32,
    /// End of the post-resume exemption from the ACK throttle.
    recovery_until: Option<Instant>,
}

impl Link {
    fn new(now: Instant) -> Self {
        Self {
            last_seen: now,
            first_seen: now,
            ack: AckBatch::new(),
            packets: 0,
            retrans: 0,
            rtt_ms: None,
            duplicates: 0,
            reordered: 0,
            quality_packets: 0,
            quality_reordered: 0,
            quality_duplicates: 0,
            sequence_window: SequenceWindow::new(),
            jitter_ms: None,
            last_data: None,
            last_interval: None,
            throughput_bytes: 0,
            unique_bytes: 0,
            throughput_start: now,
            throughput_kbit_s: None,
            unique_kbit_s: None,
            share_bytes: 0,
            share_pct: None,
            owd_raw_ms: None,
            eval_at: now,
            eval_quality_packets: 0,
            eval_quality_reordered: 0,
            eval_quality_duplicates: 0,
            ack_stride: ACK_EVERY,
            ack_credit: 0,
            recovery_until: None,
        }
    }

    /// Account one SRT data packet: duplicates, reordering, inter-arrival
    /// jitter and the lazy throughput window.
    ///
    /// A retransmission still enters the sequence window (later duplicates must
    /// be recognised) but not the quality counters: it is expected to arrive
    /// late or repeated, and counting it would demote a healthy path.
    /// `unique` is true when this link was the first in its group to deliver
    /// the sequence number; only then do the bytes count as unique traffic.
    fn observe_data(
        &mut self,
        bytes: usize,
        sequence: u32,
        now: Instant,
        retransmission: bool,
        unique: bool,
    ) {
        if let Some(previous) = self.last_data
            && now.saturating_duration_since(previous) >= RECOVERY_GAP
        {
            // A link that comes back after a real outage gets a clean slate
            // and a short exemption, so it can rejoin load balancing.
            self.recovery_until = Some(now + RECOVERY_PERIOD);
            self.ack_stride = ACK_EVERY;
            self.ack_credit = 0;
            self.close_quality_window(now);
        }
        self.packets += 1;
        let arrival = self.sequence_window.observe(sequence, retransmission);
        match arrival {
            Arrival::Duplicate => self.duplicates += 1,
            Arrival::Reordered => self.reordered += 1,
            Arrival::New => {}
        }
        if !retransmission {
            self.quality_packets += 1;
            match arrival {
                Arrival::Duplicate => self.quality_duplicates += 1,
                Arrival::Reordered => self.quality_reordered += 1,
                Arrival::New => {}
            }
        }
        if let Some(previous) = self.last_data {
            let interval = now.saturating_duration_since(previous);
            if let Some(last) = self.last_interval {
                let delta_ms = (interval.as_secs_f64() - last.as_secs_f64()).abs() * 1000.0;
                self.jitter_ms = Some(match self.jitter_ms {
                    Some(jitter) => jitter + (delta_ms - jitter) / JITTER_GAIN,
                    None => delta_ms / JITTER_GAIN,
                });
            }
            self.last_interval = Some(interval);
        }
        self.last_data = Some(now);
        self.throughput_bytes = self.throughput_bytes.saturating_add(bytes as u64);
        if unique {
            self.unique_bytes = self.unique_bytes.saturating_add(bytes as u64);
        }
        let elapsed = now.saturating_duration_since(self.throughput_start);
        if elapsed >= THROUGHPUT_WINDOW {
            let seconds = elapsed.as_secs_f64();
            self.throughput_kbit_s = Some(self.throughput_bytes as f64 * 8.0 / seconds / 1000.0);
            self.unique_kbit_s = Some(self.unique_bytes as f64 * 8.0 / seconds / 1000.0);
            self.throughput_bytes = 0;
            self.unique_bytes = 0;
            self.throughput_start = now;
        }
    }

    /// Account a full ACK batch; `true` when the throttle lets it go out.
    ///
    /// Each batch adds `ACK_EVERY` credit and one ACK costs `ack_stride`, so a
    /// stride of 20 sends every second batch. Dropping a batch is the throttle:
    /// the sender's in-flight count for this link drains more slowly.
    fn ack_due(&mut self) -> bool {
        self.ack_credit += ACK_EVERY;
        if self.ack_credit >= self.ack_stride {
            self.ack_credit -= self.ack_stride;
            true
        } else {
            false
        }
    }

    /// Apply a quality penalty (0 to 3) and close the measurement window.
    fn set_ack_penalty(&mut self, penalty: u32, now: Instant) {
        let stride = (ACK_EVERY * (1 + penalty.min(3))).min(ACK_STRIDE_MAX);
        if stride != self.ack_stride {
            self.ack_stride = stride;
            self.ack_credit = 0;
        }
        self.close_quality_window(now);
    }

    /// Advance the measurement window without changing the penalty.
    fn close_quality_window(&mut self, now: Instant) {
        self.eval_at = now;
        self.eval_quality_packets = self.quality_packets;
        self.eval_quality_reordered = self.quality_reordered;
        self.eval_quality_duplicates = self.quality_duplicates;
    }
}

/// Pending groups wait for a REG2 or SRT data; established groups have links.
#[derive(Debug)]
enum GroupState {
    Pending { deadline: Instant, from: SocketAddr },
    Established,
}

/// One SRTLA group.
#[derive(Debug)]
struct Group {
    /// The sender IP that created the group, for the per-source group quota.
    source_ip: IpAddr,
    /// The sender's half of the group id, as sent in REG1.
    ///
    /// A REG2 must carry both halves. The receiver id travels in the clear to
    /// the sender, so matching only that half would let anyone who saw it join.
    sender_id: [u8; ID_LEN],
    receiver_id: ReceiverId,
    state: GroupState,
    links: HashMap<SocketAddr, Link>,
    /// Links in registration order; `primary()` and `peer_ip` mean the first
    /// registered link, which a randomized HashMap iteration would not keep.
    link_order: Vec<SocketAddr>,
    /// SRT sequence numbers any link of this group already delivered, for
    /// unique bitrate attribution.
    unique_window: SequenceWindow,
    /// Keeps loss reports for late packets away from the sender.
    nak_hold: NakHold,
    /// Start of the share window, common to every link of the group.
    share_start: Instant,
}

impl Group {
    /// Close the common share window when it is at least one second old.
    ///
    /// All links are divided by the same window, so the shares are ratios of
    /// one interval, not of separately timed estimates. A link that joined
    /// after the window opened gets no share for it - its bytes cover only
    /// part of the interval - but they still count in the denominator, so the
    /// others are not inflated.
    fn close_share_window(&mut self, now: Instant) {
        if now.saturating_duration_since(self.share_start) < THROUGHPUT_WINDOW {
            return;
        }
        let start = self.share_start;
        // The denominator is every link's first-delivered bytes. A link that
        // joined inside the window still carried part of the group's traffic;
        // leaving it out would inflate the others.
        let total: u64 = self.links.values().map(|link| link.share_bytes).sum();
        for link in self.links.values_mut() {
            link.share_pct = if total > 0 && link.first_seen <= start {
                Some(link.share_bytes as f64 * 100.0 / total as f64)
            } else {
                None
            };
            link.share_bytes = 0;
        }
        self.share_start = now;
    }
}

/// The 128-byte group identifier.
///
/// Equality is a full-width constant-time comparison and `Debug` never prints
/// the bytes: the ID is a secret, not a log field.
#[derive(Clone, Copy, Eq)]
struct ReceiverId([u8; ID_LEN]);

impl PartialEq for ReceiverId {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.0, &other.0)
    }
}

impl Hash for ReceiverId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl fmt::Debug for ReceiverId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReceiverId(<redacted>)")
    }
}

/// Compare two identifiers without an early exit.
fn constant_time_eq(left: &[u8; ID_LEN], right: &[u8; ID_LEN]) -> bool {
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// One action the receiver wants the I/O layer to perform.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Send this datagram to the group's SRT endpoint.
    Forward {
        /// The group the datagram belongs to.
        group: GroupKey,
        /// The datagram, unchanged except that a header-only KEEPALIVE,
        /// SHUTDOWN or ACKACK carries the zero word libsrt requires (see
        /// [`packet::srt_for_libsrt`]).
        datagram: Vec<u8>,
    },
    /// Send these bytes to this address.
    Send {
        /// Destination, a sender link.
        to: SocketAddr,
        /// The complete UDP payload.
        datagram: Vec<u8>,
    },
    /// A group became established: open its upstream socket.
    OpenGroup {
        /// The group.
        group: GroupKey,
    },
    /// A group is gone: close its upstream socket.
    CloseGroup {
        /// The group.
        group: GroupKey,
    },
    /// Send this datagram to every link of the group.
    Fanout {
        /// The group whose links receive the datagram.
        group: GroupKey,
        /// The datagram from the SRT endpoint, unchanged.
        datagram: Vec<u8>,
    },
}

/// A buffer of [`Action`]s produced by one call into the receiver.
#[derive(Debug, Default)]
pub struct Actions {
    items: Vec<Action>,
}

impl Actions {
    /// An empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one action.
    pub fn push(&mut self, action: Action) {
        self.items.push(action);
    }

    /// The actions produced so far.
    pub fn as_slice(&self) -> &[Action] {
        &self.items
    }

    /// Whether nothing was produced.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many actions were produced.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Remove and return all actions.
    pub fn take(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.items)
    }
}

impl IntoIterator for Actions {
    type Item = Action;
    type IntoIter = std::vec::IntoIter<Action>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

/// A direct-mapped token bucket per source IP.
///
/// The table is fixed-size, so an attacker cannot grow it. Two addresses that
/// map to the same slot evict each other, and the newcomer starts with a full
/// burst: alternating between them gets more than one address's budget. The
/// index comes from a randomly keyed hash, so such a pair cannot be chosen on
/// purpose, and an attacker cannot aim at a victim's bucket either.
#[derive(Debug)]
struct RateLimiter {
    slots: Vec<Option<RateSlot>>,
    mask: usize,
    hash: RandomState,
    tokens_per_second: f64,
    burst: f64,
}

#[derive(Debug, Clone, Copy)]
struct RateSlot {
    ip: IpAddr,
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    fn new(slots: usize, per_second: u32, burst: u32) -> Self {
        let capacity = slots.clamp(1, 1 << 16).next_power_of_two();
        Self {
            slots: vec![None; capacity],
            mask: capacity - 1,
            hash: RandomState::new(),
            tokens_per_second: f64::from(per_second),
            burst: f64::from(burst),
        }
    }

    fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        let index = (self.hash.hash_one(ip) as usize) & self.mask;
        let (rate, burst) = (self.tokens_per_second, self.burst);
        let Some(entry) = self.slots.get_mut(index) else {
            return false;
        };
        if !entry.as_ref().is_some_and(|slot| slot.ip == ip) {
            *entry = Some(RateSlot {
                ip,
                tokens: burst,
                last: now,
            });
        }
        let Some(slot) = entry.as_mut() else {
            return false;
        };
        let elapsed = now.saturating_duration_since(slot.last).as_secs_f64();
        slot.tokens = (slot.tokens + elapsed * rate).min(burst);
        slot.last = now;
        if slot.tokens >= 1.0 {
            slot.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Running totals of what the receiver did.
///
/// Every field is a count of events, so a snapshot is cheap to copy and cannot
/// go backwards while the receiver runs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub datagrams: u64,
    pub bad_length: u64,
    pub unregistered: u64,
    pub rate_limited: u64,
    pub groups_created: u64,
    pub groups_removed: u64,
    pub links_added: u64,
    pub links_removed: u64,
    pub data_forwarded: u64,
    pub control_forwarded: u64,
    /// Header-only SRT control packets (KEEPALIVE, SHUTDOWN, ACKACK) that got
    /// the four zero bytes libsrt requires before they were forwarded.
    pub control_padded: u64,
    pub acks_sent: u64,
    /// ACK batches the throttle held back.
    pub acks_throttled: u64,
    /// SRT NAKs dropped or shortened because their gaps were too young.
    pub naks_held: u64,
    pub keepalives_sent: u64,
}

/// Whether a link is currently delivering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Active,
    /// No datagram for at least half the link timeout: the values are frozen.
    Stale,
}

/// What one link of a group looks like right now.
///
/// Gauges (RTT, jitter, throughput, relative delay) are `None` while a link is
/// stale or before the first measurement; counters keep their totals.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkStats {
    /// Stable hash of the address, never the address itself.
    pub link_id: u64,
    pub state: LinkState,
    /// Time since the last datagram on this link.
    pub age_ms: u64,
    /// Time since the link joined the group.
    pub uptime_ms: u64,
    /// Packets the sender marked as retransmissions.
    pub retrans_pkts: u64,
    /// Round-trip estimate the sender reported, if it sent an extended KEEPALIVE.
    pub rtt_ms: Option<f64>,
    /// Repeated SRT sequence numbers: a packet whose 31-bit sequence was
    /// already seen in the last 1024 numbers on this link.
    pub duplicate_pkts: u64,
    /// SRT data rate over the last completed window of at least one second,
    /// in kbit/s. It is an estimate that only updates when data arrives.
    pub throughput_kbit_s: Option<f64>,
    /// The part of that rate this link delivered first, in kbit/s: a sequence
    /// number counts only on the link where it arrived first, not on a copy.
    pub unique_kbit_s: Option<f64>,
    /// This link's share of the group's first-delivered bytes in the last
    /// completed window, in percent.
    pub share_pct: Option<f64>,
    /// Inter-arrival jitter of SRT data packets, RFC 3550 EWMA with 1/16 gain,
    /// in milliseconds. It measures arrival-spacing variation, not network
    /// delay.
    pub jitter_ms: Option<f64>,
    /// One-way delay relative to the fastest link of the group, in
    /// milliseconds, from the sender's KEEPALIVE timestamp. The unknown clock
    /// offset between sender and receiver cancels; the absolute delay does not
    /// exist here.
    pub owd_rel_ms: Option<u64>,
    /// Data packets per SRTLA ACK: 10 unless the ACK throttle demoted the link.
    pub ack_stride: u32,
}

impl LinkStats {
    /// Whether the ACK throttle demoted this link.
    #[must_use]
    pub fn ack_throttled(&self) -> bool {
        self.ack_stride > ACK_EVERY
    }
}

/// The SRTLA receiver state machine.
#[derive(Debug)]
pub struct Receiver {
    config: Config,
    groups: HashMap<GroupKey, Group>,
    by_receiver_id: HashMap<ReceiverId, GroupKey>,
    registered: HashMap<SocketAddr, GroupKey>,
    /// Pending groups by the address of their REG1, the latest attempt last.
    pending_sources: HashMap<SocketAddr, Vec<GroupKey>>,
    /// REG1 budget per source IP.
    reg1_rate: RateLimiter,
    /// REG2 budget per source IP.
    reg2_rate: RateLimiter,
    next_key: u64,
    counters: Counters,
    /// Bumped with every change of the groups or their links.
    topology: u64,
    /// Monotonic origin for the relative one-way delay clock.
    started: Instant,
    /// Earliest moment of the next quality evaluation.
    quality_at: Instant,
}

impl Receiver {
    /// Create a receiver with the given settings.
    pub fn new(config: Config) -> Self {
        let reg1_rate = RateLimiter::new(
            config.rate_limit_slots,
            config.registration_per_second,
            config.registration_burst,
        );
        let reg2_rate = RateLimiter::new(
            config.rate_limit_slots,
            config.registration_per_second.saturating_mul(REG2_PER_REG1),
            config.registration_burst.saturating_mul(REG2_PER_REG1),
        );
        let now = Instant::now();
        Self {
            config,
            groups: HashMap::new(),
            by_receiver_id: HashMap::new(),
            registered: HashMap::new(),
            pending_sources: HashMap::new(),
            reg1_rate,
            reg2_rate,
            next_key: 0,
            counters: Counters::default(),
            topology: 0,
            started: now,
            quality_at: now + QUALITY_PERIOD,
        }
    }

    /// A snapshot of the running totals.
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Every group the receiver knows, pending and established.
    pub fn groups(&self) -> Vec<GroupKey> {
        self.groups.keys().copied().collect()
    }

    /// Number of groups, pending ones included.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Changes whenever a group or a link is added or removed, so a caller can
    /// keep what it derived from them until then.
    pub fn topology(&self) -> u64 {
        self.topology
    }

    /// How many links a group has.
    pub fn link_count(&self, group: GroupKey) -> usize {
        self.groups.get(&group).map_or(0, |group| group.links.len())
    }

    /// Links currently demoted by the ACK throttle.
    pub fn throttled_links(&self) -> usize {
        self.groups
            .values()
            .flat_map(|group| group.links.values())
            .filter(|link| link.ack_stride > ACK_EVERY)
            .count()
    }

    /// Per-link statistics for a group.
    ///
    /// Every value is measured locally from observed traffic: arrival times,
    /// sequence numbers, the SRT header and the sender's KEEPALIVE fields. The
    /// relative one-way delay is only comparable within one group, and the
    /// jitter is inter-arrival jitter, not a network delay measurement.
    pub fn link_stats(&self, group: GroupKey, now: Instant) -> Vec<LinkStats> {
        let Some(group) = self.groups.get(&group) else {
            return Vec::new();
        };
        let stale_after = self.config.link_timeout / 2;
        let is_active = |link: &Link| now.saturating_duration_since(link.last_seen) < stale_after;
        // The unknown clock offset between sender and receiver is the same for
        // every link of the group, so the smallest raw delay is the reference.
        let fastest = group
            .links
            .values()
            .filter(|link| is_active(link))
            .filter_map(|link| link.owd_raw_ms)
            .min();
        group
            .links
            .iter()
            .map(|(address, link)| {
                let age = now.saturating_duration_since(link.last_seen);
                let active = age < stale_after;
                let owd_rel_ms = if active {
                    match (link.owd_raw_ms, fastest) {
                        (Some(raw), Some(fastest)) => {
                            Some(u64::try_from(raw.saturating_sub(fastest)).unwrap_or(0))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                LinkStats {
                    link_id: address_hash(*address),
                    state: if active {
                        LinkState::Active
                    } else {
                        LinkState::Stale
                    },
                    age_ms: u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
                    uptime_ms: u64::try_from(
                        now.saturating_duration_since(link.first_seen).as_millis(),
                    )
                    .unwrap_or(u64::MAX),
                    retrans_pkts: link.retrans,
                    // A stale link keeps its last value but must not present it
                    // as current.
                    rtt_ms: if active { link.rtt_ms } else { None },
                    duplicate_pkts: link.duplicates,
                    throughput_kbit_s: if active { link.throughput_kbit_s } else { None },
                    unique_kbit_s: if active { link.unique_kbit_s } else { None },
                    share_pct: if active { link.share_pct } else { None },
                    jitter_ms: if active { link.jitter_ms } else { None },
                    owd_rel_ms,
                    ack_stride: link.ack_stride,
                }
            })
            .collect()
    }

    /// The settings in use.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Consume one datagram that arrived on the public SRTLA socket.
    pub fn handle(
        &mut self,
        from: SocketAddr,
        datagram: &[u8],
        now: Instant,
        actions: &mut Actions,
    ) {
        self.counters.datagrams += 1;
        match packet::classify(datagram) {
            Datagram::SrtData(bytes) => self.on_srt(from, bytes, true, now, actions),
            Datagram::SrtControl(bytes) => self.on_srt(from, bytes, false, now, actions),
            Datagram::Srtla(packet) => self.on_srtla(from, packet, now, actions),
            Datagram::Drop => {
                self.counters.bad_length += 1;
            }
        }
    }

    /// Consume one datagram that arrived from the SRT endpoint of a group.
    ///
    /// Only SRT control packets are meaningful in this direction; they are
    /// passed to every link of the group unchanged. The exception is a NAK that
    /// reports packets which are only late, see [`Config::nak_hold`].
    pub fn handle_upstream(
        &mut self,
        group: GroupKey,
        datagram: &[u8],
        now: Instant,
        actions: &mut Actions,
    ) {
        let Some(state) = self.groups.get_mut(&group) else {
            return;
        };
        if !matches!(packet::classify(datagram), Datagram::SrtControl(_)) {
            return;
        }
        let mut datagram = datagram.to_vec();
        if self.config.nak_hold {
            if packet::is_srt_nak(&datagram) {
                match state.nak_hold.filter(&datagram, now) {
                    Verdict::Forward => {}
                    Verdict::Shortened(shorter) => {
                        self.counters.naks_held += 1;
                        datagram = shorter;
                    }
                    Verdict::Hold => {
                        self.counters.naks_held += 1;
                        return;
                    }
                }
            } else if let Some(session) = packet::srt_accepted_session(&datagram) {
                state.nak_hold.start_session(session);
            }
        }
        actions.push(Action::Fanout { group, datagram });
    }

    /// Expire links and pending groups.
    pub fn tick(&mut self, now: Instant, actions: &mut Actions) {
        let link_timeout = self.config.link_timeout;

        let mut expired_groups = Vec::new();
        let mut expired_links = Vec::new();
        for (key, group) in &self.groups {
            if let GroupState::Pending { deadline, .. } = group.state
                && now >= deadline
            {
                expired_groups.push(*key);
                continue;
            }
            for (address, link) in &group.links {
                if now.duration_since(link.last_seen) >= link_timeout {
                    expired_links.push((*key, *address));
                }
            }
        }

        for (key, address) in expired_links {
            if let Some(group) = self.groups.get_mut(&key) {
                group.links.remove(&address);
                group.link_order.retain(|a| *a != address);
                // With one link left, throttling could not move traffic
                // anywhere: undo it now, not at the next quality pass.
                if group.links.len() == 1
                    && let Some(link) = group.links.values_mut().next()
                {
                    link.set_ack_penalty(0, now);
                }
            }
            self.registered.remove(&address);
            self.counters.links_removed += 1;
            self.topology += 1;
        }

        let empty_groups: Vec<GroupKey> = self
            .groups
            .iter()
            .filter(|(_, group)| {
                matches!(group.state, GroupState::Established) && group.links.is_empty()
            })
            .map(|(key, _)| *key)
            .collect();
        expired_groups.extend(empty_groups);

        for key in expired_groups {
            self.remove_group(key, actions);
        }

        self.evaluate_quality(now);
    }

    /// Re-weight every link from local measurements, once per quality period.
    ///
    /// Links are compared with their peers in the same group, never with an
    /// absolute number: when every path reorders equally there is no better path
    /// to move traffic to, so nothing is throttled. Reordering and duplicates
    /// are both measured here from arrival order. Sender-reported values (RTT,
    /// bitrate, window) are statistics and never control input.
    fn evaluate_quality(&mut self, now: Instant) {
        if !self.config.ack_throttle || now < self.quality_at {
            return;
        }
        self.quality_at = now + QUALITY_PERIOD;
        for group in self.groups.values_mut() {
            if group.links.len() < 2 {
                for link in group.links.values_mut() {
                    link.set_ack_penalty(0, now);
                }
                continue;
            }
            let mut samples = Vec::new();
            let mut reset = Vec::new();
            for (address, link) in &group.links {
                if now.saturating_duration_since(link.first_seen) < QUALITY_GRACE
                    || now.saturating_duration_since(link.eval_at) < QUALITY_PERIOD
                {
                    continue;
                }
                // An idle or recovering link has no fresh evidence against it:
                // close its window with no penalty instead of carrying old
                // counters into the next one.
                if now.saturating_duration_since(link.last_seen) >= QUALITY_PERIOD
                    || link.recovery_until.is_some_and(|until| now < until)
                {
                    reset.push(*address);
                    continue;
                }
                let packets = link.quality_packets - link.eval_quality_packets;
                if packets < QUALITY_MIN_PACKETS {
                    // Too little traffic to judge: close the window as clean
                    // rather than letting a penalty outlive its evidence.
                    reset.push(*address);
                    continue;
                }
                let reorder =
                    (link.quality_reordered - link.eval_quality_reordered) as f64 / packets as f64;
                let duplicate = (link.quality_duplicates - link.eval_quality_duplicates) as f64
                    / packets as f64;
                samples.push((*address, reorder, duplicate));
            }
            for address in reset {
                if let Some(link) = group.links.get_mut(&address) {
                    link.set_ack_penalty(0, now);
                }
            }
            if samples.len() < 2 {
                // No peer to compare with: no evidence, no penalty.
                for (address, _, _) in &samples {
                    if let Some(link) = group.links.get_mut(address) {
                        link.set_ack_penalty(0, now);
                    }
                }
                continue;
            }
            let mut penalties = Vec::with_capacity(samples.len());
            for (index, sample) in samples.iter().enumerate() {
                // Compare each link with its peers, not with itself: in a
                // two-link group the median including the sample would sit
                // between the two and hide the outlier.
                let mut reorders: Vec<f64> = samples
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, peer)| peer.1)
                    .collect();
                let mut duplicates: Vec<f64> = samples
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, peer)| peer.2)
                    .collect();
                let penalty = quality_penalty(sample.1, median(&mut reorders))
                    + quality_penalty(sample.2, median(&mut duplicates));
                penalties.push((sample.0, penalty));
            }
            for (address, penalty) in penalties {
                if let Some(link) = group.links.get_mut(&address) {
                    link.set_ack_penalty(penalty, now);
                }
            }
        }
    }

    /// The earliest moment at which [`Receiver::tick`] would do something.
    pub fn next_deadline(&self) -> Option<Instant> {
        let pending = self.groups.values().filter_map(|group| match group.state {
            GroupState::Pending { deadline, .. } => Some(deadline),
            GroupState::Established => None,
        });
        let links = self
            .groups
            .values()
            .flat_map(|group| group.links.values())
            .filter_map(|link| link.last_seen.checked_add(self.config.link_timeout));
        let quality = if self.config.ack_throttle && !self.groups.is_empty() {
            Some(self.quality_at)
        } else {
            None
        };
        pending.chain(links).chain(quality).min()
    }

    /// The addresses of every link in a group. Used to fan out upstream
    /// datagrams.
    pub fn link_addresses(&self, group: GroupKey) -> impl Iterator<Item = SocketAddr> + '_ {
        self.groups
            .get(&group)
            .into_iter()
            .flat_map(|group| group.link_order.iter().copied())
    }

    fn on_srt(
        &mut self,
        from: SocketAddr,
        bytes: &[u8],
        is_data: bool,
        now: Instant,
        actions: &mut Actions,
    ) {
        let group_key = match self.registered.get(&from).copied() {
            Some(key) => key,
            None => {
                if !is_data {
                    self.counters.unregistered += 1;
                    return;
                }
                match self.establish_from_pending(from, now, actions) {
                    Some(key) => key,
                    None => {
                        self.counters.unregistered += 1;
                        return;
                    }
                }
            }
        };
        let Some(group) = self.groups.get_mut(&group_key) else {
            return;
        };
        if !group.links.contains_key(&from) {
            return;
        }
        if !is_data && packet::is_srt_handshake(bytes) {
            // The caller (re)starts its SRT session; the group and its links
            // stay, so their windows may meet a new sequence space next.
            group.unique_window.arm();
            for link in group.links.values_mut() {
                link.sequence_window.arm();
            }
        }
        // Cross-link deduplication comes before the link is borrowed: the
        // first link to deliver a sequence number owns its bytes.
        // SRT marks a retransmitted packet with bit 26 of the message-number
        // word, which is bit 2 of byte 4 (third_party/srt/srtcore/packet.h).
        let retransmission = is_data && bytes.get(4).is_some_and(|b| b & 0x04 != 0);
        let unique = is_data
            && group
                .unique_window
                .observe_unique(srt_sequence(bytes), retransmission);
        let Some(link) = group.links.get_mut(&from) else {
            return;
        };
        link.last_seen = now;
        if is_data {
            if retransmission {
                link.retrans += 1;
            }
            let sequence = srt_sequence(bytes);
            group.nak_hold.observe_data(sequence, retransmission, now);
            link.observe_data(bytes.len(), sequence, now, retransmission, unique);
            if unique {
                link.share_bytes = link.share_bytes.saturating_add(bytes.len() as u64);
            }
            if let Some(ack) = link.ack.push(sequence) {
                if link.ack_due() {
                    self.counters.acks_sent += 1;
                    actions.push(Action::Send {
                        to: from,
                        datagram: ack,
                    });
                } else {
                    self.counters.acks_throttled += 1;
                }
            }
            group.close_share_window(now);
            self.counters.data_forwarded += 1;
        } else {
            self.counters.control_forwarded += 1;
            if packet::is_header_only_control(bytes) {
                self.counters.control_padded += 1;
            }
        }
        actions.push(Action::Forward {
            group: group_key,
            datagram: packet::srt_for_libsrt(bytes),
        });
    }

    /// A data packet from the address that created a pending group completes
    /// the registration, as the specification infers.
    fn establish_from_pending(
        &mut self,
        from: SocketAddr,
        now: Instant,
        actions: &mut Actions,
    ) -> Option<GroupKey> {
        let key = *self.pending_sources.get(&from)?.last()?;
        let group = self.groups.get_mut(&key)?;
        if !matches!(group.state, GroupState::Pending { .. }) {
            return None;
        }
        if group.links.len() >= self.config.max_links_per_group {
            return None;
        }
        group.links.insert(from, Link::new(now));
        self.topology += 1;
        group.link_order.push(from);
        group.state = GroupState::Established;
        self.forget_pending(from, key);
        self.registered.insert(from, key);
        actions.push(Action::OpenGroup { group: key });
        Some(key)
    }

    fn on_srtla(
        &mut self,
        from: SocketAddr,
        packet: SrtlaPacket<'_>,
        now: Instant,
        actions: &mut Actions,
    ) {
        match packet {
            SrtlaPacket::Keepalive(keepalive) => self.on_keepalive(from, keepalive, now, actions),
            SrtlaPacket::Reg1 { sender_id } => self.on_reg1(from, sender_id, now, actions),
            SrtlaPacket::Reg2 {
                sender_id,
                receiver_id,
            } => {
                self.on_reg2(from, sender_id, receiver_id, now, actions);
            }
            // The receiver never expects these directions; REG_NAK is reserved
            // and is never answered, let alone sent.
            SrtlaPacket::Ack(_)
            | SrtlaPacket::Reg3
            | SrtlaPacket::RegErr
            | SrtlaPacket::RegNgp
            | SrtlaPacket::RegNak => {}
        }
    }

    fn on_keepalive(
        &mut self,
        from: SocketAddr,
        keepalive: Keepalive<'_>,
        now: Instant,
        actions: &mut Actions,
    ) {
        let Some(key) = self.registered.get(&from).copied() else {
            self.counters.unregistered += 1;
            return;
        };
        let now_ms = now.saturating_duration_since(self.started).as_millis();
        if let Some(group) = self.groups.get_mut(&key)
            && let Some(link) = group.links.get_mut(&from)
        {
            link.last_seen = now;
            // Only forms that carry a timestamp, and only after the length
            // check inside `timestamp`.
            if let Some(timestamp) = keepalive.timestamp() {
                link.owd_raw_ms = Some(one_way_delay_raw(now_ms, timestamp));
            }
            // The extended form carries the sender's RTT estimate. `stats`
            // returns it only after the magic and version were checked.
            if let Some(stats) = keepalive.stats() {
                link.rtt_ms = Some(f64::from(stats.rtt));
            }
        }
        self.counters.keepalives_sent += 1;
        actions.push(Action::Send {
            to: from,
            datagram: keepalive.raw().to_vec(),
        });
    }

    fn on_reg1(
        &mut self,
        from: SocketAddr,
        sender_id: &[u8; ID_LEN],
        now: Instant,
        actions: &mut Actions,
    ) {
        // First of all: a refusal is an answer too and must stay limited.
        if !self.reg1_rate.allow(from.ip(), now) {
            self.counters.rate_limited += 1;
            return;
        }
        if self.registered.contains_key(&from) {
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG_ERR.to_vec(),
            });
            return;
        }
        let deadline = now
            .checked_add(self.config.pending_group_timeout)
            .unwrap_or(now);
        // A repeated REG1 means the REG2 was lost or is late. Repeating that
        // REG2 keeps both copies valid. Another sender ID is a new attempt and
        // gets its own group; the earlier one stays until its deadline, because
        // its REG2 may still be under way.
        if let Some(attempts) = self.pending_sources.get_mut(&from)
            && let Some(index) = attempts.iter().position(|key| {
                self.groups
                    .get(key)
                    .is_some_and(|group| constant_time_eq(&group.sender_id, sender_id))
            })
            && let Some(group) = self.groups.get_mut(&attempts[index])
        {
            group.state = GroupState::Pending { deadline, from };
            // It is the latest attempt again.
            attempts[index..].rotate_left(1);
            actions.push(Action::Send {
                to: from,
                datagram: packet::reg2(sender_id, &group.receiver_id.0).to_vec(),
            });
            return;
        }
        // A source that already owns its quota of groups cannot create another.
        if self
            .groups
            .values()
            .filter(|group| group.source_ip == from.ip())
            .count()
            >= self.config.max_groups_per_source
        {
            return;
        }
        if self.groups.len() >= self.config.max_groups {
            let victim = self
                .groups
                .iter()
                .find(|(_, group)| matches!(group.state, GroupState::Pending { .. }))
                .map(|(key, _)| *key);
            match victim {
                Some(key) => self.remove_group(key, actions),
                None => return,
            }
        }
        let mut receiver_id = [0u8; ID_LEN];
        if getrandom::fill(&mut receiver_id).is_err() {
            return;
        }
        let receiver_id = ReceiverId(receiver_id);
        let key = GroupKey(self.next_key);
        self.next_key = self.next_key.wrapping_add(1);
        match self.by_receiver_id.entry(receiver_id) {
            std::collections::hash_map::Entry::Occupied(_) => return,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(key);
            }
        }
        self.groups.insert(
            key,
            Group {
                source_ip: from.ip(),
                sender_id: *sender_id,
                receiver_id,
                state: GroupState::Pending { deadline, from },
                links: HashMap::new(),
                link_order: Vec::new(),
                unique_window: SequenceWindow::new(),
                nak_hold: NakHold::new(),
                share_start: now,
            },
        );
        self.pending_sources.entry(from).or_default().push(key);
        self.counters.groups_created += 1;
        self.topology += 1;
        actions.push(Action::Send {
            to: from,
            datagram: packet::reg2(sender_id, &receiver_id.0).to_vec(),
        });
    }

    fn on_reg2(
        &mut self,
        from: SocketAddr,
        sender_id: &[u8; ID_LEN],
        receiver_id: &[u8; ID_LEN],
        now: Instant,
        actions: &mut Actions,
    ) {
        if !self.reg2_rate.allow(from.ip(), now) {
            self.counters.rate_limited += 1;
            return;
        }
        let id = ReceiverId(*receiver_id);
        // The group id is both halves. A REG2 that knows only the receiver half
        // (it is sent in the clear to the sender) must not join.
        let sender_matches = self
            .by_receiver_id
            .get(&id)
            .and_then(|key| self.groups.get(key))
            .is_some_and(|group| constant_time_eq(&group.sender_id, sender_id));
        if !sender_matches {
            // The same answer whether the group does not exist or only half of
            // the id is right: the sender is not told which.
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG_NGP.to_vec(),
            });
            return;
        }
        let Some(key) = self.by_receiver_id.get(&id).copied() else {
            return;
        };
        if let Some(&other) = self.registered.get(&from)
            && other != key
        {
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG_ERR.to_vec(),
            });
            return;
        }
        let link_limit = self.config.max_links_per_group;
        let Some(group) = self.groups.get_mut(&key) else {
            return;
        };
        // The first link (which becomes the primary uplink used for publisher
        // authentication) must be the address that sent REG1, not a spoofed
        // REG2 source. Later links may come from other addresses as usual.
        if let GroupState::Pending {
            from: pending_from, ..
        } = group.state
            && from != pending_from
        {
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG_ERR.to_vec(),
            });
            return;
        }
        if group.links.contains_key(&from) {
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG3.to_vec(),
            });
            return;
        }
        if group.links.len() >= link_limit {
            actions.push(Action::Send {
                to: from,
                datagram: packet::REG_ERR.to_vec(),
            });
            return;
        }
        group.links.insert(from, Link::new(now));
        group.link_order.push(from);
        self.counters.links_added += 1;
        self.topology += 1;
        let pending_from = match group.state {
            GroupState::Pending { from, .. } => Some(from),
            GroupState::Established => None,
        };
        group.state = GroupState::Established;
        if let Some(pending_from) = pending_from {
            self.forget_pending(pending_from, key);
        }
        self.registered.insert(from, key);
        if pending_from.is_some() {
            actions.push(Action::OpenGroup { group: key });
        }
        actions.push(Action::Send {
            to: from,
            datagram: packet::REG3.to_vec(),
        });
    }

    fn remove_group(&mut self, key: GroupKey, actions: &mut Actions) {
        let Some(group) = self.groups.remove(&key) else {
            return;
        };
        self.counters.groups_removed += 1;
        self.topology += 1;
        self.by_receiver_id.remove(&group.receiver_id);
        for address in group.links.keys() {
            self.registered.remove(address);
        }
        if let GroupState::Pending { from, .. } = group.state {
            self.forget_pending(from, key);
        }
        actions.push(Action::CloseGroup { group: key });
    }

    /// Drop one group from the pending attempts of its REG1 address.
    fn forget_pending(&mut self, from: SocketAddr, key: GroupKey) {
        if let Some(attempts) = self.pending_sources.get_mut(&from) {
            attempts.retain(|attempt| *attempt != key);
            if attempts.is_empty() {
                self.pending_sources.remove(&from);
            }
        }
    }
}

/// The SRT sequence number of a data packet: the first four bytes with the top
/// bit masked off.
fn srt_sequence(datagram: &[u8]) -> u32 {
    let mut head = [0u8; 4];
    let len = datagram.len().min(4);
    head[..len].copy_from_slice(&datagram[..len]);
    u32::from_be_bytes(head) & 0x7FFF_FFFF
}

/// Median of the values, after sorting. Zero for an empty slice.
fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

/// Points for a ratio that is clearly worse than the group's median.
///
/// The absolute floors keep a tiny median (say 0.1 %) from making an ordinary
/// value look like an outlier.
fn quality_penalty(ratio: f64, median: f64) -> u32 {
    if ratio >= (median * 4.0).max(0.15) {
        2
    } else if ratio >= (median * 2.0).max(0.05) {
        1
    } else {
        0
    }
}

/// `local_ms - sender_ms`, saturating on hostile timestamps.
///
/// The two clocks are unrelated, so the value contains an unknown offset; it is
/// only meaningful when two links of the same group are compared.
fn one_way_delay_raw(local_ms: u128, sender_ms: u64) -> i64 {
    let local = i128::try_from(local_ms).unwrap_or(i128::MAX);
    let raw = local.saturating_sub(i128::from(sender_ms));
    raw.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// A stable 64-bit id for an address: FNV-1a over its text form.
///
/// The address itself is never exposed, so a statistics consumer cannot turn a
/// stream's link list into a list of the operator's networks. FNV is chosen
/// because it is deterministic across runs and processes, unlike `DefaultHasher`.
fn address_hash(address: SocketAddr) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in address.to_string().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::KeepaliveStats;
    use std::collections::BTreeSet;

    const SENDER_ID: [u8; ID_LEN] = [0x11; ID_LEN];

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn addr6(port: u16) -> SocketAddr {
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port))
    }

    fn harness() -> (Receiver, Instant) {
        (Receiver::new(Config::default()), Instant::now())
    }

    fn handle(receiver: &mut Receiver, from: SocketAddr, datagram: &[u8], now: Instant) -> Actions {
        let mut actions = Actions::new();
        receiver.handle(from, datagram, now, &mut actions);
        actions
    }

    fn tick(receiver: &mut Receiver, now: Instant) -> Actions {
        let mut actions = Actions::new();
        receiver.tick(now, &mut actions);
        actions
    }

    fn sends(actions: &Actions) -> Vec<(SocketAddr, Vec<u8>)> {
        actions
            .as_slice()
            .iter()
            .filter_map(|action| match action {
                Action::Send { to, datagram } => Some((*to, datagram.clone())),
                _ => None,
            })
            .collect()
    }

    fn forwards(actions: &Actions) -> Vec<(GroupKey, Vec<u8>)> {
        actions
            .as_slice()
            .iter()
            .filter_map(|action| match action {
                Action::Forward { group, datagram } => Some((*group, datagram.clone())),
                _ => None,
            })
            .collect()
    }

    fn has_close(actions: &Actions) -> bool {
        actions
            .as_slice()
            .iter()
            .any(|action| matches!(action, Action::CloseGroup { .. }))
    }

    fn only_group(receiver: &Receiver) -> GroupKey {
        *receiver.groups.keys().next().expect("one group")
    }

    /// Send REG1 and return the receiver ID from the REG2 answer.
    fn register_link(receiver: &mut Receiver, from: SocketAddr, now: Instant) -> [u8; ID_LEN] {
        let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
        let actions = handle(receiver, from, &request, now);
        let answers = sends(&actions);
        assert_eq!(
            answers.len(),
            1,
            "REG1 must be answered with exactly one REG2"
        );
        match SrtlaPacket::parse(&answers[0].1) {
            Ok(SrtlaPacket::Reg2 {
                sender_id,
                receiver_id,
            }) => {
                assert_eq!(sender_id, &SENDER_ID, "the sender ID is echoed");
                *receiver_id
            }
            other => panic!("expected REG2, got {other:?}"),
        }
    }

    /// Send REG2 with a known receiver ID from one address.
    fn join_link(
        receiver: &mut Receiver,
        from: SocketAddr,
        receiver_id: &[u8; ID_LEN],
        now: Instant,
    ) -> Actions {
        let request = packet::reg2(&SENDER_ID, receiver_id);
        handle(receiver, from, &request, now)
    }

    /// Register and join one link, returning its group.
    fn one_link(receiver: &mut Receiver, from: SocketAddr, now: Instant) -> GroupKey {
        let id = register_link(receiver, from, now);
        let _ = join_link(receiver, from, &id, now);
        only_group(receiver)
    }

    fn data_packet(sequence: u32) -> Vec<u8> {
        let mut datagram = vec![0u8; 16];
        datagram[0..4].copy_from_slice(&(sequence & 0x7FFF_FFFF).to_be_bytes());
        datagram
    }

    #[test]
    fn topology_moves_with_groups_and_links_but_not_with_media() {
        let (mut receiver, now) = harness();
        let mut seen = receiver.topology();
        let mut moved = |receiver: &Receiver| {
            let before = std::mem::replace(&mut seen, receiver.topology());
            before != receiver.topology()
        };
        let id = register_link(&mut receiver, addr(1), now);
        assert!(moved(&receiver), "a new group");
        let _ = join_link(&mut receiver, addr(1), &id, now);
        assert!(moved(&receiver), "its first link");
        let _ = join_link(&mut receiver, addr(2), &id, now);
        assert!(moved(&receiver), "a second link");
        for sequence in 0..20 {
            let _ = handle(&mut receiver, addr(1), &data_packet(sequence), now);
        }
        receiver.tick(now, &mut Actions::default());
        assert!(!moved(&receiver), "media and ticks");
        assert_eq!(receiver.group_count(), 1);
        receiver.tick(now + Duration::from_secs(3600), &mut Actions::default());
        assert!(moved(&receiver), "everything timed out");
        assert_eq!(receiver.group_count(), 0);
    }

    #[test]
    fn link_stats_report_measured_retransmissions_and_rtt() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);

        // A normal data packet, then one with the SRT rexmit bit (MSGNO bit 26,
        // byte 4 bit 2).
        let _ = handle(&mut receiver, from, &data_packet(1), now);
        let mut rexmit = data_packet(2);
        rexmit[4] |= 0x04;
        let _ = handle(&mut receiver, from, &rexmit, now);

        let stats = receiver.link_stats(group, now);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].retrans_pkts, 1, "only the rexmit-marked packet");
        assert_eq!(stats[0].rtt_ms, None, "no keepalive yet, so no rtt");

        // The extended keepalive carries the sender's RTT estimate.
        let ka = packet::keepalive_extended(&crate::packet::KeepaliveStats {
            timestamp: 1,
            connection_id: 2,
            window: 3,
            in_flight: 4,
            rtt: 41,
            nak_count: 0,
            bitrate: 0,
        });
        let _ = handle(&mut receiver, from, &ka, now);
        let stats = receiver.link_stats(group, now);
        assert_eq!(stats[0].rtt_ms, Some(41.0));

        // Once the link is stale the value is not presented as current.
        let late = now + DEFAULT_LINK_TIMEOUT;
        let stats = receiver.link_stats(group, late);
        assert_eq!(stats[0].state, LinkState::Stale);
        assert_eq!(stats[0].rtt_ms, None);
    }

    #[test]
    fn link_addresses_keep_registration_order() {
        for _ in 0..8 {
            let (mut receiver, now) = harness();
            let links: Vec<_> = (1..=6).map(addr).collect();
            let id = register_link(&mut receiver, links[0], now);
            for link in &links {
                let _ = join_link(&mut receiver, *link, &id, now);
            }
            let group = only_group(&receiver);
            let order: Vec<_> = receiver.link_addresses(group).collect();
            assert_eq!(
                order, links,
                "the first registered link must stay the group's primary uplink"
            );
        }
    }

    fn data_packet_of_len(sequence: u32, len: usize) -> Vec<u8> {
        let mut datagram = vec![0u8; len.max(16)];
        datagram[0..4].copy_from_slice(&(sequence & 0x7FFF_FFFF).to_be_bytes());
        datagram
    }

    #[test]
    fn a_retransmission_does_not_count_as_reordering() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let _ = handle(&mut receiver, from, &data_packet(10), now);
        let mut rexmit = data_packet(5);
        rexmit[4] |= 0x04;
        let _ = handle(&mut receiver, from, &rexmit, now);
        assert_eq!(receiver.link_stats(group, now)[0].retrans_pkts, 1);
        let state = link_state(&receiver, group, from);
        assert_eq!(state.reordered, 1, "the public counter still sees it");
        assert_eq!(state.quality_reordered, 0, "quality ignores it");
        assert_eq!(state.quality_packets, 1, "and the denominator excludes it");
        assert_eq!(state.packets, 2, "both packets arrived");
    }

    #[test]
    fn link_stats_report_throughput_per_second() {
        let (mut receiver, start) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, start);

        let _ = handle(&mut receiver, from, &data_packet_of_len(1, 1250), start);
        assert_eq!(
            receiver.link_stats(group, start)[0].throughput_kbit_s,
            None,
            "no window has completed yet"
        );

        // 2500 bytes over the two seconds since the window started: 10 kbit/s.
        let later = start + Duration::from_secs(2);
        let _ = handle(&mut receiver, from, &data_packet_of_len(2, 1250), later);
        let throughput = receiver.link_stats(group, later)[0]
            .throughput_kbit_s
            .expect("a completed window");
        assert!((throughput - 10.0).abs() < 1e-9, "got {throughput} kbit/s");

        // A stale link must not present the old estimate as current.
        let stale = later + DEFAULT_LINK_TIMEOUT;
        assert_eq!(receiver.link_stats(group, stale)[0].throughput_kbit_s, None);
    }

    #[test]
    fn link_stats_count_duplicate_sequence_numbers() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        for sequence in [1, 2, 3, 2, 2, 4] {
            let _ = handle(&mut receiver, from, &data_packet(sequence), now);
        }
        assert_eq!(
            receiver.link_stats(group, now)[0].duplicate_pkts,
            2,
            "1 2 3 2 2 4 has two repeats"
        );
    }

    #[test]
    fn duplicate_window_is_bounded_and_slides() {
        let mut window = SequenceWindow::new();
        assert_eq!(window.observe(100, false), Arrival::New);
        assert_eq!(window.observe(100, false), Arrival::Duplicate);
        let ahead = 100 + DUPLICATE_WINDOW_BITS as u32;
        assert_eq!(
            window.observe(ahead, false),
            Arrival::New,
            "a new number ahead of the window"
        );
        assert_eq!(
            window.observe(100, false),
            Arrival::Reordered,
            "a number that left the window is late, not a claimed duplicate"
        );
        assert_eq!(window.observe(ahead, false), Arrival::Duplicate);
    }

    #[test]
    fn duplicate_window_handles_sequence_wraparound() {
        let mut window = SequenceWindow::new();
        for sequence in [0x7FFF_FFFE, 0x7FFF_FFFF, 0, 1, 2] {
            assert_eq!(window.observe(sequence, false), Arrival::New);
        }
        assert_eq!(window.observe(0x7FFF_FFFF, false), Arrival::Duplicate);
        assert_eq!(window.observe(0, false), Arrival::Duplicate);
        assert_eq!(
            window.observe(0x7FFF_FFFD, false),
            Arrival::Reordered,
            "older than the window"
        );
    }

    #[test]
    fn unique_window_counts_each_number_once() {
        let mut window = SequenceWindow::new();
        assert!(window.observe_unique(100, false));
        assert!(!window.observe_unique(100, false), "a repeat is not unique");
        assert!(window.observe_unique(105, false));
        assert!(
            window.observe_unique(102, false),
            "a late but unseen number is still the first delivery"
        );
        assert!(!window.observe_unique(102, false));
    }

    #[test]
    fn unique_window_handles_sequence_wraparound() {
        let mut window = SequenceWindow::new();
        for sequence in [0x7FFF_FFFE, 0x7FFF_FFFF, 0, 1] {
            assert!(window.observe_unique(sequence, false), "{sequence} is new");
        }
        assert!(
            !window.observe_unique(0, false),
            "0 was delivered before the wrap"
        );
        assert!(!window.observe_unique(0x7FFF_FFFF, false));
        assert!(window.observe_unique(2, false));
    }

    #[test]
    fn unique_window_is_bounded_and_claims_nothing_it_cannot_prove() {
        let mut window = SequenceWindow::new();
        assert!(window.observe_unique(10, false));
        let ahead = 10 + DUPLICATE_WINDOW_BITS as u32 + 5;
        assert!(window.observe_unique(ahead, false));
        assert!(
            !window.observe_unique(15, false),
            "a number that left the window is unknown, not claimed"
        );
        assert!(
            !window.observe_unique(ahead, false),
            "the window still remembers"
        );
    }

    #[test]
    fn unique_window_keeps_room_behind_the_first_sequence() {
        let mut window = SequenceWindow::new();
        assert!(window.observe_unique(100, false));
        assert!(
            window.observe_unique(99, false),
            "a late number behind the first is still the first delivery"
        );
        assert!(!window.observe_unique(99, false), "its repeat is not");
    }

    #[test]
    fn unique_window_reanchors_on_a_new_sequence_space() {
        let mut window = SequenceWindow::new();
        assert!(window.observe_unique(1_000_000, false));
        assert!(!window.observe_unique(1_000_000, false));
        // A reconnected SRT caller starts at a random sequence number, far
        // behind the retained window of the SRTLA group.
        window.arm();
        assert!(
            window.observe_unique(5_000, false),
            "a new session is credited"
        );
        assert!(
            !window.observe_unique(5_000, false),
            "duplicates still rejected"
        );
        assert!(window.observe_unique(5_001, false));
    }

    #[test]
    fn link_window_reanchors_on_a_new_sequence_space() {
        // The SRTLA group and its links outlive an SRT reconnect; the new SRT
        // session's numbers must not all count as reordered on the link.
        let mut window = SequenceWindow::new();
        for sequence in 1_000_000..1_000_010 {
            assert_eq!(window.observe(sequence, false), Arrival::New);
        }
        window.arm();
        assert_eq!(window.observe(5_000, false), Arrival::New, "a new session");
        assert_eq!(window.observe(5_001, false), Arrival::New);
        assert_eq!(window.observe(5_001, false), Arrival::Duplicate);
        assert_eq!(
            window.observe(4_990, false),
            Arrival::Reordered,
            "late in the new session"
        );
        // A reorder within the window is still one.
        assert_eq!(window.observe(5_003, false), Arrival::New);
        assert_eq!(window.observe(5_002, false), Arrival::Reordered);
    }

    #[test]
    fn an_old_retransmission_does_not_reset_the_windows() {
        // SRT may retransmit further back than the re-anchor distance; without
        // a handshake that is a late packet of the same session.
        let mut link = SequenceWindow::new();
        let mut unique = SequenceWindow::new();
        for sequence in 100_000..=104_000 {
            link.observe(sequence, false);
            unique.observe_unique(sequence, false);
        }
        assert_eq!(link.observe(101_500, false), Arrival::Reordered);
        assert_eq!(link.observe(104_000, false), Arrival::Duplicate);
        assert!(!unique.observe_unique(101_500, false));
        assert!(!unique.observe_unique(104_000, false), "still a duplicate");
    }

    #[test]
    fn a_retransmission_does_not_reanchor_an_armed_window() {
        // Shortly after a handshake, a marked retransmission far behind is
        // still a late packet: a new session never opens with one.
        let mut link = SequenceWindow::new();
        let mut unique = SequenceWindow::new();
        link.arm();
        unique.arm();
        for sequence in [5_000, 6_100] {
            link.observe(sequence, false);
            unique.observe_unique(sequence, false);
        }
        assert_eq!(link.observe(5_000, true), Arrival::Reordered);
        assert_eq!(link.observe(6_100, false), Arrival::Duplicate);
        assert!(!unique.observe_unique(5_000, true));
        assert!(!unique.observe_unique(6_100, false));
    }

    #[test]
    fn a_handshake_arms_every_window_of_its_group() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        for sequence in 1_000_000..1_000_010 {
            handle(&mut receiver, from, &data_packet(sequence), now);
        }
        let mut handshake = vec![0u8; packet::SRT_HEADER_LEN + 48];
        handshake[0] = 0x80;
        handle(&mut receiver, from, &handshake, now);
        handle(&mut receiver, from, &data_packet(5_000), now);
        handle(&mut receiver, from, &data_packet(5_001), now);
        let group = &receiver.groups[&group];
        let link = &group.links[&from];
        assert_eq!(link.reordered, 0, "the new session is not a reorder");
        assert_eq!(link.duplicates, 0);
    }

    #[test]
    fn link_stats_report_unique_bitrate_and_share() {
        let (mut receiver, start) = harness();
        let first = addr(1);
        let second = addr(2);
        let id = register_link(&mut receiver, first, start);
        let _ = join_link(&mut receiver, first, &id, start);
        let _ = join_link(&mut receiver, second, &id, start);
        let group = only_group(&receiver);

        // 1250-byte packets. `first` delivers 10 first and gets a copy of 11 as
        // a retransmission; `second` gets the copy of 10 and delivers 11 first.
        let _ = handle(&mut receiver, first, &data_packet_of_len(10, 1250), start);
        let _ = handle(&mut receiver, second, &data_packet_of_len(10, 1250), start);
        let _ = handle(&mut receiver, second, &data_packet_of_len(11, 1250), start);
        let mut rexmit = data_packet_of_len(11, 1250);
        rexmit[4] |= 0x04;
        let _ = handle(&mut receiver, first, &rexmit, start);

        // Two seconds later one packet per link closes both windows.
        let later = start + Duration::from_secs(2);
        let _ = handle(&mut receiver, first, &data_packet_of_len(12, 1250), later);
        let _ = handle(&mut receiver, second, &data_packet_of_len(12, 1250), later);

        let stats = receiver.link_stats(group, later);
        let by_link = |address: SocketAddr| {
            stats
                .iter()
                .find(|stat| stat.link_id == address_hash(address))
                .cloned()
                .expect("the link is in the snapshot")
        };
        let first_stats = by_link(first);
        let second_stats = by_link(second);

        // first: 3 packets in 2 s = 15 kbit/s, 2 of them unique = 10 kbit/s.
        // second: 3 packets = 15 kbit/s, 1 unique = 5 kbit/s.
        assert_eq!(first_stats.throughput_kbit_s.map(f64::round), Some(15.0));
        assert_eq!(second_stats.throughput_kbit_s.map(f64::round), Some(15.0));
        assert_eq!(first_stats.unique_kbit_s.map(f64::round), Some(10.0));
        assert_eq!(second_stats.unique_kbit_s.map(f64::round), Some(5.0));
        assert_eq!(first_stats.share_pct.map(f64::round), Some(67.0));
        assert_eq!(second_stats.share_pct.map(f64::round), Some(33.0));

        // A stale link presents neither value as current.
        let stale = later + DEFAULT_LINK_TIMEOUT;
        assert!(
            receiver
                .link_stats(group, stale)
                .iter()
                .all(|stat| stat.unique_kbit_s.is_none() && stat.share_pct.is_none())
        );
    }

    #[test]
    fn a_link_that_joined_mid_window_gets_no_share_for_it() {
        let (mut receiver, start) = harness();
        let first = addr(1);
        let second = addr(2);
        let id = register_link(&mut receiver, first, start);
        let _ = join_link(&mut receiver, first, &id, start);
        let _ = handle(&mut receiver, first, &data_packet_of_len(1, 1000), start);

        // The second link joins half a second into the share window.
        let joined = start + Duration::from_millis(500);
        let _ = join_link(&mut receiver, second, &id, joined);
        let _ = handle(&mut receiver, second, &data_packet_of_len(2, 1000), joined);

        // One second after the window opened, the next packet closes it.
        let close = start + Duration::from_secs(1);
        let _ = handle(&mut receiver, first, &data_packet_of_len(3, 1000), close);

        let stats = receiver.link_stats(only_group(&receiver), close);
        let share = |address: SocketAddr| {
            stats
                .iter()
                .find(|stat| stat.link_id == address_hash(address))
                .and_then(|stat| stat.share_pct)
                .map(f64::round)
        };
        assert_eq!(share(first), Some(67.0), "2000 of the group's 3000 bytes");
        assert_eq!(share(second), None, "it covered half of the window");
    }

    #[test]
    fn link_stats_report_inter_arrival_jitter() {
        let (mut receiver, start) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, start);
        // Arrivals at 0, 100, 300, 400 ms give intervals 100, 200, 100 ms.
        // |200-100| = 100 -> 100/16 = 6.25
        // |100-200| = 100 -> 6.25 + (100-6.25)/16 = 12.109375
        for offset in [0u64, 100, 300, 400] {
            let at = start + Duration::from_millis(offset);
            let _ = handle(&mut receiver, from, &data_packet(offset as u32), at);
        }
        let at = start + Duration::from_millis(400);
        let jitter = receiver.link_stats(group, at)[0]
            .jitter_ms
            .expect("jitter after two intervals");
        assert!((jitter - 12.109_375).abs() < 1e-9, "got {jitter} ms");
    }

    #[test]
    fn link_stats_report_relative_one_way_delay() {
        let mut receiver = Receiver::new(Config::default());
        let start = receiver.started;
        let first = addr(1);
        let second = addr(2);
        let id = register_link(&mut receiver, first, start);
        let _ = join_link(&mut receiver, first, &id, start);
        let _ = join_link(&mut receiver, second, &id, start);
        // The same sender timestamp arrives 100 ms and 150 ms after the
        // receiver started: raw delays 100 and 150, so the difference is 50.
        let _ = handle(
            &mut receiver,
            first,
            &packet::keepalive_timestamp(1000),
            start + Duration::from_millis(1100),
        );
        let at = start + Duration::from_millis(1150);
        let _ = handle(
            &mut receiver,
            second,
            &packet::keepalive_timestamp(1000),
            at,
        );
        let stats = receiver.link_stats(only_group(&receiver), at);
        let owd = |address: SocketAddr| {
            stats
                .iter()
                .find(|stat| stat.link_id == address_hash(address))
                .and_then(|stat| stat.owd_rel_ms)
        };
        assert_eq!(owd(first), Some(0), "the fastest link is the reference");
        assert_eq!(owd(second), Some(50));
    }

    #[test]
    fn owd_requires_a_timestamped_keepalive() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let _ = handle(&mut receiver, from, &packet::keepalive_bare(), now);
        assert_eq!(receiver.link_stats(group, now)[0].owd_rel_ms, None);
        let later = now + Duration::from_millis(5);
        let _ = handle(&mut receiver, from, &packet::keepalive_timestamp(0), later);
        assert!(receiver.link_stats(group, later)[0].owd_rel_ms.is_some());
    }

    #[test]
    fn reg_reg2_with_the_wrong_sender_half_does_not_join() {
        // The receiver id is sent in the clear to the sender, so matching only
        // that half would let anyone who saw it join a group.
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let _ = join_link(&mut receiver, from, &id, now);
        let group = only_group(&receiver);
        let forged = packet::reg2(&[0xEE; ID_LEN], &id);
        let actions = handle(&mut receiver, from, &forged, now);
        let answers = sends(&actions);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].1, packet::REG_NGP.to_vec());
        assert_eq!(receiver.link_count(group), 1, "no second link may be added");
    }

    #[test]
    fn reg_first_link_must_come_from_the_reg1_source() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let actions = join_link(&mut receiver, addr(2), &id, now);
        let answers = sends(&actions);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].1, packet::REG_ERR.to_vec());
        assert!(
            receiver
                .groups()
                .iter()
                .all(|g| receiver.link_count(*g) == 0),
            "a spoofed REG2 source must not become the primary link"
        );
        let actions = join_link(&mut receiver, addr(1), &id, now);
        assert!(
            sends(&actions)
                .iter()
                .any(|(to, data)| *to == addr(1) && data == &packet::REG3.to_vec())
        );
        assert_eq!(receiver.link_count(only_group(&receiver)), 1);
    }

    #[test]
    fn reg_reg2_with_the_wrong_sender_half_from_a_pending_address_gets_reg_ngp() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let forged = packet::reg2(&[0xEE; ID_LEN], &id);
        let actions = handle(&mut receiver, from, &forged, now);
        let answers = sends(&actions);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].1, packet::REG_NGP.to_vec());
    }

    fn control_packet() -> Vec<u8> {
        let mut datagram = vec![0u8; 20];
        datagram[0..2].copy_from_slice(&0x8002u16.to_be_bytes());
        datagram
    }

    fn acked_sequences(actions: &Actions) -> Vec<u32> {
        let mut sequences = Vec::new();
        for (_, datagram) in sends(actions) {
            if let Ok(SrtlaPacket::Ack(ack)) = SrtlaPacket::parse(&datagram) {
                sequences.extend(ack.sequence_numbers());
            }
        }
        sequences
    }

    // --- classification and unknown sources (ERR-01/ERR-02) ---

    #[test]
    fn reg_01_packets_from_unknown_addresses_are_ignored() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        for datagram in [
            packet::keepalive_bare().to_vec(),
            data_packet(1),
            packet::REG3.to_vec(),
            packet::ack(&[1, 2, 3]).expect("ack"),
        ] {
            let actions = handle(&mut receiver, from, &datagram, now);
            assert!(actions.is_empty(), "unknown source must get nothing");
        }
    }

    #[test]
    fn reg_02_short_datagrams_are_dropped() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let short_data = [0u8; 15];
        let mut short_control = vec![0u8; 15];
        short_control[0] = 0x80;
        for datagram in [short_data.to_vec(), short_control] {
            let actions = handle(&mut receiver, from, &datagram, now);
            assert!(
                actions.is_empty(),
                "a datagram shorter than 16 bytes is dropped"
            );
        }
    }

    // --- registration formats (FMT-01/02) ---

    #[test]
    fn reg_fmt_01_reg1_with_wrong_length_creates_no_group() {
        let (mut receiver, now) = harness();
        let valid = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
        let mut cases = Vec::new();
        cases.push(vec![0x92]);
        cases.push(valid[..1].to_vec());
        cases.push(valid[..257].to_vec());
        let mut long = valid.to_vec();
        long.push(0);
        cases.push(long);
        for datagram in cases {
            let actions = handle(&mut receiver, addr(1), &datagram, now);
            assert!(
                actions.is_empty(),
                "a REG1 that is not 258 bytes is ignored"
            );
        }
        assert!(receiver.groups.is_empty(), "no group may be created");
    }

    #[test]
    fn reg_fmt_02_reg2_with_wrong_length_is_ignored() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let valid = packet::reg2(&SENDER_ID, &id);
        let mut long = valid.to_vec();
        long.push(0);
        let cases = vec![vec![0x92], valid[..2].to_vec(), valid[..257].to_vec(), long];
        for datagram in cases {
            let actions = handle(&mut receiver, addr(2), &datagram, now);
            assert!(
                !sends(&actions)
                    .iter()
                    .any(|(_, answer)| answer == &packet::REG3),
                "a REG2 that is not 258 bytes must not register a link"
            );
        }
    }

    // --- registration state machine (REG-05/07/08/09/10) ---

    #[test]
    fn reg_05_reg2_before_reg1_gets_reg_ngp() {
        let (mut receiver, now) = harness();
        let unknown = [0x99; ID_LEN];
        let actions = join_link(&mut receiver, addr(1), &unknown, now);
        assert_eq!(sends(&actions), vec![(addr(1), packet::REG_NGP.to_vec())]);
    }

    #[test]
    fn reg_05_unknown_id_from_registered_address_gets_reg_ngp() {
        // Observed on BELABOX: a REG2 for an unknown group from a registered
        // address is answered REG_NGP, not with silence. Silence would leave a
        // reconnecting sender waiting.
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let actions = join_link(&mut receiver, from, &[0x99; ID_LEN], now);
        assert_eq!(sends(&actions), vec![(from, packet::REG_NGP.to_vec())]);
    }

    #[test]
    fn reg_05_unknown_id_from_a_pending_address_gets_reg_ngp() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let actions = join_link(&mut receiver, from, &[0x99; ID_LEN], now);
        assert_eq!(sends(&actions), vec![(from, packet::REG_NGP.to_vec())]);
        // The probe did not cost the address its own pending group.
        let actions = join_link(&mut receiver, from, &id, now);
        assert_eq!(sends(&actions), vec![(from, packet::REG3.to_vec())]);
    }

    #[test]
    fn reg_07_reg2_with_known_id_adds_link_and_answers_reg3() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let actions = join_link(&mut receiver, from, &id, now);
        assert_eq!(sends(&actions), vec![(from, packet::REG3.to_vec())]);
        let group = only_group(&receiver);
        assert_eq!(receiver.link_addresses(group).count(), 1);
    }

    #[test]
    fn reg_08_repeated_reg2_answers_reg3_without_duplicate_link() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let first = join_link(&mut receiver, from, &id, now);
        let second = join_link(&mut receiver, from, &id, now);
        assert_eq!(sends(&first), vec![(from, packet::REG3.to_vec())]);
        assert_eq!(sends(&second), vec![(from, packet::REG3.to_vec())]);
        let group = only_group(&receiver);
        assert_eq!(receiver.link_addresses(group).count(), 1);
    }

    #[test]
    fn reg_09_reg1_from_registered_address_gets_reg_err() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let actions = handle(
            &mut receiver,
            from,
            &packet::reg1(&SENDER_ID, &[0u8; ID_LEN]),
            now,
        );
        assert_eq!(sends(&actions), vec![(from, packet::REG_ERR.to_vec())]);
    }

    #[test]
    fn reg_10_reg2_from_another_group_gets_reg_err() {
        let (mut receiver, now) = harness();
        let first = register_link(&mut receiver, addr(1), now);
        let _ = join_link(&mut receiver, addr(1), &first, now);
        let second = register_link(&mut receiver, addr(2), now);
        let _ = join_link(&mut receiver, addr(2), &second, now);
        let actions = join_link(&mut receiver, addr(2), &first, now);
        assert_eq!(sends(&actions), vec![(addr(2), packet::REG_ERR.to_vec())]);
    }

    // --- pending groups (TMO-04/06, SEC-04) ---

    #[test]
    fn reg_tmo_04_pending_group_expires() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let actions = tick(&mut receiver, now + DEFAULT_PENDING_GROUP_TIMEOUT);
        assert!(has_close(&actions), "the pending group must be dropped");
        let actions = join_link(
            &mut receiver,
            addr(1),
            &id,
            now + DEFAULT_PENDING_GROUP_TIMEOUT,
        );
        assert_eq!(sends(&actions), vec![(addr(1), packet::REG_NGP.to_vec())]);
    }

    #[test]
    fn reg_tmo_04_pending_group_survives_just_under_timeout() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let almost = now + DEFAULT_PENDING_GROUP_TIMEOUT - Duration::from_millis(1);
        let actions = join_link(&mut receiver, addr(1), &id, almost);
        assert_eq!(sends(&actions), vec![(addr(1), packet::REG3.to_vec())]);
    }

    #[test]
    fn reg_tmo_06_default_pending_timeout_is_within_spec() {
        let config = Config::default();
        assert!(config.pending_group_timeout >= Duration::from_secs(4));
        assert!(config.pending_group_timeout <= Duration::from_secs(10));
    }

    #[test]
    fn reg_tmo_04_repeated_reg1_repeats_the_same_reg2() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let first = register_link(&mut receiver, from, now);
        let later = now + Duration::from_secs(1);
        let second = register_link(&mut receiver, from, later);
        assert_eq!(first, second, "a late first REG2 must stay valid");
        assert_eq!(receiver.groups.len(), 1, "a repeat creates no state");
        assert_eq!(receiver.counters().groups_created, 1);
        // The repeat is a fresh request: it gets the whole pending time again.
        let almost = later + DEFAULT_PENDING_GROUP_TIMEOUT - Duration::from_millis(1);
        let _ = tick(&mut receiver, almost);
        let actions = join_link(&mut receiver, from, &first, almost);
        assert_eq!(sends(&actions), vec![(from, packet::REG3.to_vec())]);
    }

    #[test]
    fn reg_tmo_04_reg1_with_another_sender_id_keeps_the_first_group() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let first = register_link(&mut receiver, from, now);
        let actions = handle(
            &mut receiver,
            from,
            &packet::reg1(&[0x22; ID_LEN], &[0u8; ID_LEN]),
            now,
        );
        let answer = sends(&actions).remove(0).1;
        assert_eq!(answer[2..2 + ID_LEN], [0x22; ID_LEN], "REG-16");
        assert_eq!(receiver.groups.len(), 2);
        assert!(!has_close(&actions), "the first group is not removed");
        let actions = join_link(&mut receiver, from, &first, now);
        assert_eq!(sends(&actions), vec![(from, packet::REG3.to_vec())]);
        // The unused group goes at its own deadline and leaves the link alone.
        let at = now + DEFAULT_PENDING_GROUP_TIMEOUT;
        let _ = handle(
            &mut receiver,
            from,
            &packet::keepalive_bare(),
            at - Duration::from_secs(1),
        );
        let _ = tick(&mut receiver, at);
        assert_eq!(receiver.groups.len(), 1);
        assert_eq!(receiver.link_count(only_group(&receiver)), 1);
        assert!(receiver.pending_sources.is_empty());
    }

    #[test]
    fn reg_tmo_04_repeated_reg1_finds_an_earlier_attempt() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let first = register_link(&mut receiver, from, now);
        let other = packet::reg1(&[0x22; ID_LEN], &[0u8; ID_LEN]);
        let _ = handle(&mut receiver, from, &other, now + Duration::from_secs(1));
        let repeat = now + Duration::from_secs(9);
        assert_eq!(register_link(&mut receiver, from, repeat), first);
        assert_eq!(receiver.groups.len(), 2, "no third group");
        // Past the first deadline, the repeated attempt is still there, and it
        // is the one that SRT data completes.
        let later = now + Duration::from_secs(12);
        let _ = tick(&mut receiver, later);
        assert_eq!(receiver.groups.len(), 1);
        let actions = handle(&mut receiver, from, &data_packet(1), later);
        assert_eq!(forwards(&actions).len(), 1);
        let actions = join_link(&mut receiver, from, &first, later);
        assert_eq!(sends(&actions), vec![(from, packet::REG3.to_vec())]);
        assert!(receiver.pending_sources.is_empty());
    }

    #[test]
    fn reg_sec_04_pending_groups_of_one_source_are_bounded() {
        let config = Config {
            max_groups: 3,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        for id in 0..10u8 {
            let request = packet::reg1(&[id; ID_LEN], &[0u8; ID_LEN]);
            assert_eq!(
                sends(&handle(&mut receiver, addr(1), &request, now)).len(),
                1
            );
            assert!(receiver.groups.len() <= 3);
        }
        let _ = tick(&mut receiver, now + DEFAULT_PENDING_GROUP_TIMEOUT);
        assert!(receiver.groups.is_empty());
        assert!(receiver.pending_sources.is_empty());
    }

    #[test]
    fn reg_pending_group_is_completed_by_srt_data() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let _id = register_link(&mut receiver, from, now);
        let datagram = data_packet(7);
        let actions = handle(&mut receiver, from, &datagram, now);
        assert_eq!(forwards(&actions).len(), 1);
        assert!(
            actions
                .as_slice()
                .iter()
                .any(|action| matches!(action, Action::OpenGroup { .. })),
            "establishing a group opens its upstream"
        );
        let keepalive = packet::keepalive_bare();
        let actions = handle(&mut receiver, from, &keepalive, now);
        assert_eq!(sends(&actions), vec![(from, keepalive.to_vec())]);
    }

    // --- link timeout (TMO-01/03/05) ---

    #[test]
    fn reg_tmo_01_link_is_not_removed_before_timeout() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let just_before = now + DEFAULT_LINK_TIMEOUT - Duration::from_millis(1);
        let actions = tick(&mut receiver, just_before);
        assert!(!has_close(&actions));
        let keepalive = packet::keepalive_bare();
        let actions = handle(&mut receiver, from, &keepalive, just_before);
        assert_eq!(sends(&actions), vec![(from, keepalive.to_vec())]);
    }

    #[test]
    fn reg_tmo_01_link_is_removed_after_timeout() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let actions = tick(&mut receiver, now + DEFAULT_LINK_TIMEOUT);
        assert!(has_close(&actions));
        let actions = handle(
            &mut receiver,
            from,
            &packet::keepalive_bare(),
            now + DEFAULT_LINK_TIMEOUT,
        );
        assert!(actions.is_empty(), "a timed-out link is not answered");
    }

    #[test]
    fn reg_ka_02_keepalive_of_any_length_is_echoed_and_counts_as_activity() {
        for len in [2usize, 3, 9, 10, 11, 16, 31, 32, 33, 38, 39, 100, 1472] {
            let (mut receiver, now) = harness();
            let from = addr(1);
            one_link(&mut receiver, from, now);
            let mut keepalive = vec![0xA5; len];
            keepalive[..2].copy_from_slice(&packet::TYPE_KEEPALIVE.to_be_bytes());
            let at = now + DEFAULT_LINK_TIMEOUT - Duration::from_millis(1);
            let actions = handle(&mut receiver, from, &keepalive, at);
            assert_eq!(sends(&actions), vec![(from, keepalive)], "{len} bytes");
            let actions = tick(&mut receiver, now + DEFAULT_LINK_TIMEOUT);
            assert!(!has_close(&actions), "{len} bytes must keep the link");
        }
    }

    #[test]
    fn reg_tmo_01_keepalive_counts_as_activity() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let _ = handle(
            &mut receiver,
            from,
            &packet::keepalive_bare(),
            now + Duration::from_secs(3),
        );
        // Relative to the configured timeout, not a hard-coded 4 s.
        let actions = tick(
            &mut receiver,
            now + Duration::from_secs(3) + DEFAULT_LINK_TIMEOUT - Duration::from_millis(100),
        );
        assert!(
            !has_close(&actions),
            "activity at 3 s extends the link by the whole timeout"
        );
        let actions = tick(
            &mut receiver,
            now + Duration::from_secs(3) + DEFAULT_LINK_TIMEOUT + Duration::from_millis(100),
        );
        assert!(has_close(&actions));
    }

    #[test]
    fn reg_tmo_01_srt_datagram_counts_as_activity() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let _ = handle(
            &mut receiver,
            from,
            &control_packet(),
            now + Duration::from_secs(3),
        );
        let actions = tick(
            &mut receiver,
            now + Duration::from_secs(3) + DEFAULT_LINK_TIMEOUT - Duration::from_millis(100),
        );
        assert!(!has_close(&actions), "an SRT datagram extends the link");
        let actions = tick(
            &mut receiver,
            now + Duration::from_secs(3) + DEFAULT_LINK_TIMEOUT + Duration::from_millis(100),
        );
        assert!(has_close(&actions));
    }

    #[test]
    fn reg_tmo_03_group_is_removed_when_last_link_is_gone() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let id = register_link(&mut receiver, from, now);
        let _ = join_link(&mut receiver, from, &id, now);
        let after = now + DEFAULT_LINK_TIMEOUT;
        let actions = tick(&mut receiver, after);
        assert!(has_close(&actions));
        let actions = join_link(&mut receiver, from, &id, after);
        assert_eq!(sends(&actions), vec![(from, packet::REG_NGP.to_vec())]);
    }

    // --- keepalive (KA-02/03, FMT-07) ---

    #[test]
    fn reg_ka_02_keepalive_is_answered_on_the_same_link() {
        let (mut receiver, now) = harness();
        let first = addr(1);
        let second = addr(2);
        let id = register_link(&mut receiver, first, now);
        let _ = join_link(&mut receiver, first, &id, now);
        let _ = join_link(&mut receiver, second, &id, now);
        let actions = handle(&mut receiver, first, &packet::keepalive_bare(), now);
        assert_eq!(
            sends(&actions),
            vec![(first, packet::keepalive_bare().to_vec())],
            "the answer goes to the link that sent the KEEPALIVE"
        );
    }

    #[test]
    fn reg_ka_03_keepalive_echo_is_byte_identical() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let stats = KeepaliveStats {
            timestamp: 0x0102_0304_0506_0708,
            connection_id: 9,
            window: 10,
            in_flight: 11,
            rtt: 12,
            nak_count: 13,
            bitrate: 14,
        };
        let forms = [
            packet::keepalive_bare().to_vec(),
            packet::keepalive_timestamp(0x0102_0304_0506_0708).to_vec(),
            packet::keepalive_extended(&stats).to_vec(),
        ];
        for form in forms {
            let actions = handle(&mut receiver, from, &form, now);
            assert_eq!(sends(&actions), vec![(from, form.clone())]);
        }
    }

    #[test]
    fn reg_ka_unregistered_keepalive_is_not_answered() {
        let (mut receiver, now) = harness();
        let actions = handle(&mut receiver, addr(1), &packet::keepalive_bare(), now);
        assert!(actions.is_empty());
    }

    #[test]
    fn reg_fmt_07_keepalive_timestamp_does_not_change_behaviour() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        for timestamp in [0, u64::MAX, 123_456] {
            let datagram = packet::keepalive_timestamp(timestamp);
            let actions = handle(&mut receiver, from, &datagram, now);
            assert_eq!(
                sends(&actions),
                vec![(from, datagram.to_vec())],
                "the timestamp is the sender's clock, never compared locally"
            );
        }
    }

    // --- data path (DATA-02/03/06) ---

    #[test]
    fn reg_data_02_srt_data_is_forwarded_unchanged() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let mut datagram = data_packet(0x1234);
        datagram.extend_from_slice(b"payload");
        let actions = handle(&mut receiver, from, &datagram, now);
        assert_eq!(forwards(&actions), vec![(group, datagram)]);
    }

    #[test]
    fn reg_data_02_srt_control_from_sender_is_forwarded() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let datagram = control_packet();
        let actions = handle(&mut receiver, from, &datagram, now);
        assert_eq!(forwards(&actions), vec![(group, datagram)]);
        assert!(acked_sequences(&actions).is_empty(), "control is not ACKed");
    }

    #[test]
    fn reg_data_02_short_srt_data_is_not_forwarded() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let actions = handle(&mut receiver, from, &[0u8; 15], now);
        assert!(forwards(&actions).is_empty());
    }

    #[test]
    fn reg_data_03_upstream_control_is_fanned_out_to_every_link() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let _ = join_link(&mut receiver, addr(1), &id, now);
        let _ = join_link(&mut receiver, addr(2), &id, now);
        let group = only_group(&receiver);
        let datagram = control_packet();
        let mut actions = Actions::new();
        receiver.handle_upstream(group, &datagram, now, &mut actions);
        assert_eq!(
            actions.as_slice(),
            &[Action::Fanout {
                group,
                datagram: datagram.clone()
            }]
        );
        let addresses: BTreeSet<SocketAddr> = receiver.link_addresses(group).collect();
        assert_eq!(addresses, BTreeSet::from([addr(1), addr(2)]));
    }

    #[test]
    fn reg_data_06_upstream_bytes_are_not_modified() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let mut datagram = control_packet();
        datagram.extend_from_slice(&[0xAA; 32]);
        let mut actions = Actions::new();
        receiver.handle_upstream(group, &datagram, now, &mut actions);
        match &actions.as_slice()[0] {
            Action::Fanout { datagram: sent, .. } => assert_eq!(sent, &datagram),
            other => panic!("expected fanout, got {other:?}"),
        }
    }

    #[test]
    fn a_nak_for_a_late_packet_is_held_unless_the_hold_is_off() {
        for nak_hold in [true, false] {
            let (_, now) = harness();
            let mut receiver = Receiver::new(Config {
                nak_hold,
                ..Config::default()
            });
            let id = register_link(&mut receiver, addr(1), now);
            let _ = join_link(&mut receiver, addr(1), &id, now);
            let _ = join_link(&mut receiver, addr(2), &id, now);
            let group = only_group(&receiver);

            // The SRT endpoint accepts: latency 2000 ms, periodic NAK.
            let mut accepted = vec![0u8; 64];
            accepted[0] = 0x80;
            accepted[36..40].fill(0xFF);
            for word in [0x0002_0003u32, 0x0001_0507, 0xBF, 2000 << 16] {
                accepted.extend_from_slice(&word.to_be_bytes());
            }
            receiver.handle_upstream(group, &accepted, now, &mut Actions::new());

            // The second link is 40 ms behind the first.
            let at = |ms| now + Duration::from_millis(ms);
            handle(&mut receiver, addr(1), &data_packet(10), at(0));
            handle(&mut receiver, addr(1), &data_packet(12), at(10));
            handle(&mut receiver, addr(2), &data_packet(11), at(50));
            handle(&mut receiver, addr(1), &data_packet(14), at(60));

            let mut nak = vec![0u8; packet::SRT_HEADER_LEN];
            nak[..2].copy_from_slice(&[0x80, 0x03]);
            nak.extend_from_slice(&13u32.to_be_bytes());
            let mut actions = Actions::new();
            receiver.handle_upstream(group, &nak, at(70), &mut actions);
            assert_eq!(actions.is_empty(), nak_hold);
            assert_eq!(receiver.counters().naks_held, u64::from(nak_hold));

            // Still missing after the usual delay: now it is requested.
            let mut actions = Actions::new();
            receiver.handle_upstream(group, &nak, at(160), &mut actions);
            assert_eq!(
                actions.as_slice(),
                &[Action::Fanout {
                    group,
                    datagram: nak
                }]
            );
        }
    }

    #[test]
    fn ctrl_header_only_ackack_from_a_link_reaches_srt_with_a_zero_word() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let mut ackack = vec![0u8; packet::SRT_HEADER_LEN];
        ackack[0..2].copy_from_slice(&0x8006u16.to_be_bytes());
        ackack[4..8].copy_from_slice(&7u32.to_be_bytes());
        let forwarded = forwards(&handle(&mut receiver, from, &ackack, now));
        let mut expected = ackack.clone();
        expected.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(forwarded, vec![(group, expected)]);
        assert_eq!(receiver.counters().control_padded, 1);
        // A control packet with a payload passes unchanged and is not counted.
        let forwarded = forwards(&handle(&mut receiver, from, &control_packet(), now));
        assert_eq!(forwarded, vec![(group, control_packet())]);
        assert_eq!(receiver.counters().control_padded, 1);
    }

    #[test]
    fn reg_data_upstream_srt_data_is_not_fanned_out() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let mut actions = Actions::new();
        receiver.handle_upstream(group, &data_packet(1), now, &mut actions);
        assert!(actions.is_empty(), "only control packets are fanned out");
    }

    // --- ACK batching (ACK-01/02/05/06/07) ---

    #[test]
    fn reg_ack_01_repeats_are_counted() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let mut acked = Vec::new();
        for _ in 0..10 {
            acked = acked_sequences(&handle(&mut receiver, from, &data_packet(42), now));
        }
        assert_eq!(acked, vec![42; 10]);
    }

    #[test]
    fn reg_ack_02_ack_after_ten_packets() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        for sequence in 0..9 {
            let actions = handle(&mut receiver, from, &data_packet(sequence), now);
            assert!(acked_sequences(&actions).is_empty(), "no ACK before 10");
        }
        let actions = handle(&mut receiver, from, &data_packet(9), now);
        assert_eq!(acked_sequences(&actions), (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn reg_ack_05_one_sequence_number_per_packet() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let mut sequences = Vec::new();
        let mut acked = Vec::new();
        for round in 0..10u32 {
            sequences.push(1000 + round);
            acked = acked_sequences(&handle(
                &mut receiver,
                from,
                &data_packet(1000 + round),
                now,
            ));
        }
        assert_eq!(acked, sequences);
        assert_eq!(acked.len(), 10);
    }

    #[test]
    fn reg_ack_06_ack_is_sent_in_the_same_call_as_the_tenth_packet() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        for sequence in 0..9 {
            let _ = handle(&mut receiver, from, &data_packet(sequence), now);
        }
        // No time passes: the ACK must be emitted by the tenth call itself.
        let actions = handle(&mut receiver, from, &data_packet(9), now);
        assert_eq!(acked_sequences(&actions).len(), 10);
    }

    #[test]
    fn reg_ack_07_sequence_numbers_in_arrival_order() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let order = [9u32, 3, 7, 1, 8, 0, 6, 2, 5, 4];
        let mut acked = Vec::new();
        for sequence in order {
            acked = acked_sequences(&handle(&mut receiver, from, &data_packet(sequence), now));
        }
        assert_eq!(acked, order.to_vec());
    }

    #[test]
    fn reg_ack_is_sent_only_on_the_acknowledged_link() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        let _ = join_link(&mut receiver, addr(1), &id, now);
        let _ = join_link(&mut receiver, addr(2), &id, now);
        let mut acked = Vec::new();
        for sequence in 0..10u32 {
            let actions = handle(&mut receiver, addr(2), &data_packet(sequence), now);
            acked.extend(acked_sequences(&actions));
            for (to, datagram) in sends(&actions) {
                if matches!(SrtlaPacket::parse(&datagram), Ok(SrtlaPacket::Ack(_))) {
                    assert_eq!(to, addr(2), "an ACK goes only to the link it acknowledges");
                }
            }
        }
        assert_eq!(acked.len(), 10);
    }

    #[test]
    fn reg_ack_partial_batch_stays_pending() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        for sequence in 0..5 {
            let _ = handle(&mut receiver, from, &data_packet(sequence), now);
        }
        let actions = tick(&mut receiver, now + Duration::from_secs(1));
        assert!(
            acked_sequences(&actions).is_empty(),
            "no timer flush is required"
        );
        let mut acked = Vec::new();
        for sequence in 5..10 {
            acked = acked_sequences(&handle(&mut receiver, from, &data_packet(sequence), now));
        }
        assert_eq!(acked, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn next_deadline_includes_the_quality_pass() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        assert_eq!(receiver.next_deadline(), Some(receiver.quality_at));
        assert!(receiver.quality_at <= now + Duration::from_secs(5));
    }

    #[test]
    fn reg_ack_sequence_masks_top_bit() {
        assert_eq!(srt_sequence(&[0xFF, 0xFF, 0xFF, 0xFF]), 0x7FFF_FFFF);
        assert_eq!(srt_sequence(&[0x7F, 0xFF, 0xFF, 0xFE]), 0x7FFF_FFFE);
        assert_eq!(srt_sequence(&[0x00]), 0);
    }

    // --- limits (SEC-01/02/05/06/07, groups bounded) ---

    #[test]
    fn reg_sec_05_at_least_eight_links_are_accepted() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr(1), now);
        for port in 1..=8 {
            let actions = join_link(&mut receiver, addr(port), &id, now);
            assert_eq!(sends(&actions), vec![(addr(port), packet::REG3.to_vec())]);
        }
        let group = only_group(&receiver);
        assert_eq!(receiver.link_addresses(group).count(), 8);
    }

    #[test]
    fn reg_sec_05_links_per_group_are_limited() {
        let config = Config {
            max_links_per_group: 2,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        let id = register_link(&mut receiver, addr(1), now);
        let _ = join_link(&mut receiver, addr(1), &id, now);
        let _ = join_link(&mut receiver, addr(2), &id, now);
        let actions = join_link(&mut receiver, addr(3), &id, now);
        assert_eq!(sends(&actions), vec![(addr(3), packet::REG_ERR.to_vec())]);
    }

    #[test]
    fn reg_groups_are_bounded() {
        let config = Config {
            max_groups: 4,
            registration_burst: 100,
            registration_per_second: 100,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        for port in 1..=20 {
            let _ = register_link(&mut receiver, addr(port), now);
            assert!(receiver.groups.len() <= 4, "groups stay bounded");
        }
        assert_eq!(receiver.groups.len(), 4);
    }

    #[test]
    fn reg_one_source_cannot_own_more_than_its_group_quota() {
        let config = Config {
            max_groups: 8,
            max_groups_per_source: 2,
            registration_burst: 100,
            registration_per_second: 100,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
        let mut answered = 0;
        for port in 1..=8 {
            let actions = handle(&mut receiver, addr(port), &request, now);
            if !sends(&actions).is_empty() {
                answered += 1;
            }
        }
        assert_eq!(answered, 2, "only the quota of REG1 gets a REG2");
        assert_eq!(receiver.group_count(), 2);
        // Another source still has its own quota.
        let actions = handle(&mut receiver, addr6(9), &request, now);
        assert_eq!(sends(&actions).len(), 1);
        assert_eq!(receiver.group_count(), 3);
    }

    #[test]
    fn reg_groups_are_bounded_when_established() {
        let config = Config {
            max_groups: 4,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        for port in 1..=4 {
            let id = register_link(&mut receiver, addr(port), now);
            let _ = join_link(&mut receiver, addr(port), &id, now);
        }
        assert_eq!(receiver.groups.len(), 4);
        let actions = handle(
            &mut receiver,
            addr(5),
            &packet::reg1(&SENDER_ID, &[0u8; ID_LEN]),
            now,
        );
        assert!(
            sends(&actions).is_empty(),
            "with no pending group to evict, REG1 is not answered"
        );
    }

    #[test]
    fn reg_sec_06_registration_rate_is_limited_per_source_ip() {
        let config = Config {
            registration_burst: 2,
            registration_per_second: 0,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        let _ = register_link(&mut receiver, addr(1), now);
        let _ = register_link(&mut receiver, addr(2), now);
        let actions = handle(
            &mut receiver,
            addr(3),
            &packet::reg1(&SENDER_ID, &[0u8; ID_LEN]),
            now,
        );
        assert!(
            sends(&actions).is_empty(),
            "the third registration is limited"
        );
        // Another IP has its own bucket.
        let other = SocketAddr::from(([10, 0, 0, 1], 1));
        let _ = register_link(&mut receiver, other, now);
    }

    #[test]
    fn reg_sec_06_reg2_is_limited_per_source_ip() {
        let (mut receiver, now) = harness();
        let answered = (0..2000)
            .filter(|_| {
                let actions = join_link(&mut receiver, addr(1), &[0x99; ID_LEN], now);
                !sends(&actions).is_empty()
            })
            .count();
        let budget = DEFAULT_REGISTRATION_BURST * REG2_PER_REG1;
        assert_eq!(answered, budget as usize);
        assert_eq!(receiver.counters().rate_limited, 2000 - u64::from(budget));
        // Another IP has its own budget, and this one's REG1 budget is untouched.
        let other = SocketAddr::from(([10, 0, 0, 1], 1));
        let actions = join_link(&mut receiver, other, &[0x99; ID_LEN], now);
        assert_eq!(sends(&actions), vec![(other, packet::REG_NGP.to_vec())]);
        let _ = register_link(&mut receiver, addr(1), now);
    }

    #[test]
    fn reg_sec_06_refused_reg1_counts_towards_the_limit() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
        let answered = (0..2000)
            .filter(|_| !sends(&handle(&mut receiver, from, &request, now)).is_empty())
            .count();
        // One token went to the REG1 that created the group.
        assert_eq!(answered, DEFAULT_REGISTRATION_BURST as usize - 1);
    }

    #[test]
    fn reg_sec_06_leaves_room_for_several_eight_link_senders_behind_one_nat() {
        let (mut receiver, now) = harness();
        for sender in 0..4u16 {
            let links: Vec<_> = (0..8).map(|link| addr(100 * (sender + 1) + link)).collect();
            for link in &links {
                let probe = join_link(&mut receiver, *link, &[0x99; ID_LEN], now);
                assert_eq!(sends(&probe), vec![(*link, packet::REG_NGP.to_vec())]);
            }
            let id = register_link(&mut receiver, links[0], now);
            for link in &links {
                let join = join_link(&mut receiver, *link, &id, now);
                assert_eq!(sends(&join), vec![(*link, packet::REG3.to_vec())]);
            }
        }
    }

    #[test]
    fn reg_sec_06_registration_rate_refills() {
        let config = Config {
            registration_burst: 1,
            registration_per_second: 1,
            ..Config::default()
        };
        let (mut receiver, now) = (Receiver::new(config), Instant::now());
        let _ = register_link(&mut receiver, addr(1), now);
        let actions = handle(
            &mut receiver,
            addr(2),
            &packet::reg1(&SENDER_ID, &[0u8; ID_LEN]),
            now,
        );
        assert!(sends(&actions).is_empty());
        let later = now + Duration::from_secs(1);
        let _ = register_link(&mut receiver, addr(3), later);
    }

    #[test]
    fn reg_sec_07_answers_are_not_longer_than_requests() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
        let actions = handle(&mut receiver, from, &request, now);
        let answer = sends(&actions).remove(0).1;
        assert!(answer.len() <= request.len());
        let id = match SrtlaPacket::parse(&answer) {
            Ok(SrtlaPacket::Reg2 { receiver_id, .. }) => *receiver_id,
            other => panic!("expected REG2, got {other:?}"),
        };
        let request = packet::reg2(&SENDER_ID, &id);
        let actions = join_link(&mut receiver, from, &id, now);
        let answer = sends(&actions).remove(0).1;
        assert!(answer.len() <= request.len());
        let keepalive = packet::keepalive_timestamp(1);
        let actions = handle(&mut receiver, from, &keepalive, now);
        let answer = sends(&actions).remove(0).1;
        assert_eq!(answer.len(), keepalive.len());
    }

    #[test]
    fn reg_sec_01_group_id_is_redacted_in_debug_output() {
        let id = ReceiverId([0xAB; ID_LEN]);
        let text = format!("{id:?}");
        assert_eq!(text, "ReceiverId(<redacted>)");
        assert!(!text.contains("171"));
        assert!(!text.to_lowercase().contains("ab"));
    }

    #[test]
    fn reg_sec_02_id_comparison_is_constant_time_over_all_bytes() {
        let zero = [0u8; ID_LEN];
        assert!(constant_time_eq(&zero, &zero));
        let mut first = zero;
        first[0] = 1;
        assert!(!constant_time_eq(&first, &zero));
        let mut last = zero;
        last[ID_LEN - 1] = 1;
        assert!(
            !constant_time_eq(&last, &zero),
            "a difference in the last byte must still be found"
        );
    }

    #[test]
    fn reg_v4_and_v6_links_can_join_one_group() {
        let (mut receiver, now) = harness();
        let id = register_link(&mut receiver, addr6(1), now);
        let v6 = join_link(&mut receiver, addr6(1), &id, now);
        let v4 = join_link(&mut receiver, addr(2), &id, now);
        assert_eq!(sends(&v6), vec![(addr6(1), packet::REG3.to_vec())]);
        assert_eq!(sends(&v4), vec![(addr(2), packet::REG3.to_vec())]);
    }

    #[test]
    fn reg_13_receiver_id_is_128_random_bytes() {
        let (mut receiver, now) = harness();
        let first = register_link(&mut receiver, addr(1), now);
        let second = register_link(&mut receiver, addr(2), now);
        assert_ne!(first, second, "each REG2 answer carries a fresh random ID");
        assert_ne!(first, [0u8; ID_LEN]);
    }

    #[test]
    fn reg_fmt_04_reg_nak_is_never_sent() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        one_link(&mut receiver, from, now);
        for sender in [from, addr(2)] {
            let actions = handle(&mut receiver, sender, &[0x92, 0x12], now);
            assert!(actions.is_empty(), "REG_NAK is reserved and never answered");
        }
    }

    // --- ACK throttle ---

    fn two_links(receiver: &mut Receiver, now: Instant) -> GroupKey {
        let id = register_link(receiver, addr(1), now);
        let _ = join_link(receiver, addr(1), &id, now);
        let _ = join_link(receiver, addr(2), &id, now);
        only_group(receiver)
    }

    fn link_state(receiver: &Receiver, group: GroupKey, address: SocketAddr) -> &Link {
        &receiver.groups[&group].links[&address]
    }

    fn feed(
        receiver: &mut Receiver,
        from: SocketAddr,
        sequences: impl IntoIterator<Item = u32>,
        now: Instant,
    ) {
        for sequence in sequences {
            let _ = handle(receiver, from, &data_packet(sequence), now);
        }
    }

    /// 20 % of link 1's packets arrive late; link 2 is in order.
    fn reordering_load(receiver: &mut Receiver, at: Instant) {
        feed(receiver, addr(1), 1..=100, at);
        feed(receiver, addr(1), 200..=300, at);
        feed(receiver, addr(1), 101..=150, at);
        feed(receiver, addr(2), 1000..=1250, at);
    }

    #[test]
    fn ack_throttle_keeps_full_rate_for_balanced_links() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        feed(&mut receiver, addr(1), 1..=250, at);
        feed(&mut receiver, addr(2), 1000..=1250, at);
        let _ = tick(&mut receiver, at);
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, ACK_EVERY);
        assert_eq!(link_state(&receiver, group, addr(2)).ack_stride, ACK_EVERY);
        assert_eq!(receiver.counters().acks_throttled, 0);
    }

    #[test]
    fn ack_throttle_disabled_keeps_the_full_rate() {
        let mut receiver = Receiver::new(Config {
            ack_throttle: false,
            ..Config::default()
        });
        let now = Instant::now();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, ACK_EVERY);
        assert_eq!(receiver.counters().acks_throttled, 0);
    }

    #[test]
    fn ack_throttle_demotes_a_reordering_link() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert!(
            link_state(&receiver, group, addr(1)).ack_stride > ACK_EVERY,
            "the link that reorders is throttled"
        );
        assert_eq!(
            link_state(&receiver, group, addr(2)).ack_stride,
            ACK_EVERY,
            "its clean peer is not"
        );
        let stats = receiver.link_stats(group, at);
        assert_eq!(
            stats.iter().filter(|link| link.ack_throttled()).count(),
            1,
            "exactly the reordering link is reported as throttled"
        );
        assert_eq!(receiver.throttled_links(), 1);
    }

    #[test]
    fn ack_throttle_drops_batches_and_counts_them() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, 30);
        let sent = receiver.counters().acks_sent;
        let throttled = receiver.counters().acks_throttled;
        feed(&mut receiver, addr(1), 400..=429, at);
        assert_eq!(receiver.counters().acks_sent, sent + 1, "one in three");
        assert_eq!(receiver.counters().acks_throttled, throttled + 2);
    }

    #[test]
    fn ack_throttle_recovers_when_reordering_stops() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert!(link_state(&receiver, group, addr(1)).ack_stride > ACK_EVERY);
        let later = at + Duration::from_secs(4);
        feed(&mut receiver, addr(1), 400..=650, later);
        feed(&mut receiver, addr(2), 2000..=2250, later);
        let _ = tick(&mut receiver, at + Duration::from_secs(6));
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, ACK_EVERY);
    }

    #[test]
    fn ack_throttle_waits_out_the_grace_period() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(6);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, ACK_EVERY);
    }

    #[test]
    fn ack_throttle_leaves_the_only_link_alone() {
        let (mut receiver, now) = harness();
        let from = addr(1);
        let group = one_link(&mut receiver, from, now);
        let at = now + Duration::from_secs(12);
        feed(&mut receiver, from, 1..=100, at);
        feed(&mut receiver, from, 200..=300, at);
        feed(&mut receiver, from, 101..=150, at);
        let _ = tick(&mut receiver, at);
        assert_eq!(link_state(&receiver, group, from).ack_stride, ACK_EVERY);
    }

    #[test]
    fn a_resumed_link_is_exempt_from_the_throttle_for_a_while() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert!(link_state(&receiver, group, addr(1)).ack_stride > ACK_EVERY);
        let resume = at + RECOVERY_GAP;
        let _ = handle(&mut receiver, addr(1), &data_packet(700), resume);
        assert_eq!(
            link_state(&receiver, group, addr(1)).ack_stride,
            ACK_EVERY,
            "a resumed link starts clean"
        );
        feed(&mut receiver, addr(1), 800..=1000, resume);
        feed(&mut receiver, addr(1), 701..=750, resume);
        feed(&mut receiver, addr(2), 3000..=3250, resume);
        let _ = tick(&mut receiver, resume + Duration::from_secs(6));
        assert_eq!(
            link_state(&receiver, group, addr(1)).ack_stride,
            ACK_EVERY,
            "reordering inside the recovery period does not re-penalize"
        );
    }

    #[test]
    fn a_link_without_a_peer_sample_is_not_throttled() {
        let (mut receiver, now) = harness();
        let group = two_links(&mut receiver, now);
        let at = now + Duration::from_secs(12);
        reordering_load(&mut receiver, at);
        let _ = tick(&mut receiver, at);
        assert!(link_state(&receiver, group, addr(1)).ack_stride > ACK_EVERY);
        // Peer 2 stops delivering: the next window has only one sample. The
        // 4 s feed gap stays below RECOVERY_GAP, so the sole-sample branch,
        // not silence recovery, must clear the penalty.
        let feed_at = at + Duration::from_secs(4);
        feed(&mut receiver, addr(1), 400..=650, feed_at);
        let _ = tick(&mut receiver, at + Duration::from_secs(6));
        assert_eq!(link_state(&receiver, group, addr(1)).ack_stride, ACK_EVERY);
    }

    #[test]
    fn ack_credit_sends_every_second_batch_at_stride_twenty() {
        let mut link = Link::new(Instant::now());
        link.ack_stride = ACK_EVERY * 2;
        assert!(!link.ack_due());
        assert!(link.ack_due());
        assert!(!link.ack_due());
        assert!(link.ack_due());
    }
}
