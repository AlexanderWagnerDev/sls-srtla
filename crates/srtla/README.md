# srtla

An independent SRTLA receiver in Rust, written from the SRTLA wire observations and the public
protocol checklist that `docs/SRTLA.md` describes.

The crate is `#![forbid(unsafe_code)]`. It has three layers:

| Module     | What it is                                                                                                              |
| ---------- | ----------------------------------------------------------------------------------------------------------------------- |
| `packet`   | The SRTLA wire format: classification, zero-copy parsing, construction. Every length is validated before it is indexed. |
| `receiver` | The sans-IO state machine: groups, links, registration, keepalive echo, per-link ACK batching, timeouts, limits.        |
| `driver`   | A mio event loop: one public UDP socket, one connected upstream UDP socket per group.                                   |

## Public API

### `srtla::packet`

```rust
pub fn classify(datagram: &[u8]) -> Datagram<'_>;
// Datagram::{SrtData, SrtControl, Srtla, Drop}

pub enum SrtlaPacket<'a> { Keepalive(Keepalive<'a>), Ack(Ack<'a>),
    Reg1 { sender_id: &'a [u8; 128] },
    Reg2 { sender_id: &'a [u8; 128], receiver_id: &'a [u8; 128] },
    Reg3, RegErr, RegNgp, RegNak }
impl SrtlaPacket<'_> { pub fn parse(datagram: &[u8]) -> Result<SrtlaPacket<'_>, ParseError>; }

impl Keepalive<'_> { pub fn raw(self) -> &[u8]; pub fn timestamp(self) -> Option<u64>;
                    pub fn stats(self) -> Option<KeepaliveStats>; }
impl Ack<'_> { pub fn reserved(self) -> u16; pub fn count(self) -> usize;
               pub fn sequence_numbers(self) -> impl Iterator<Item = u32>; }

pub fn reg1(sender_id: &[u8; 128], filler: &[u8; 128]) -> [u8; 258];
pub fn reg2(sender_id: &[u8; 128], receiver_id: &[u8; 128]) -> [u8; 258];
pub fn ack(sequence_numbers: &[u32]) -> Option<Vec<u8>>;  // 1..=10 numbers
pub fn keepalive_bare() -> [u8; 2];
pub fn keepalive_timestamp(timestamp: u64) -> [u8; 10];
pub fn keepalive_extended(stats: &KeepaliveStats) -> [u8; 38];
pub const REG3: [u8; 2]; pub const REG_ERR: [u8; 2]; pub const REG_NGP: [u8; 2];
```

There is deliberately **no** builder for `REG_NAK`: a receiver must never send it.

### `srtla::receiver`

```rust
pub struct Config { pending_group_timeout, link_timeout, max_groups,
    max_groups_per_source, max_links_per_group, registration_burst,
    registration_per_second, rate_limit_slots, ack_throttle,
    nak_hold }
// Default: 10 s, 10 s, 1024, 64, 32, burst 16, 8/s, 1024 slots, true, true

pub struct Receiver;
impl Receiver {
    pub fn new(config: Config) -> Receiver;
    pub fn handle(&mut self, from: SocketAddr, datagram: &[u8], now: Instant, actions: &mut Actions);
    pub fn handle_upstream(&mut self, group: GroupKey, datagram: &[u8], now: Instant, actions: &mut Actions);
    pub fn tick(&mut self, now: Instant, actions: &mut Actions);   // timeouts
    pub fn next_deadline(&self) -> Option<Instant>;
    pub fn link_addresses(&self, group: GroupKey) -> impl Iterator<Item = SocketAddr> + '_;
    pub fn link_stats(&self, group: GroupKey, now: Instant) -> Vec<LinkStats>;
}

pub struct LinkStats { link_id, state, age_ms, uptime_ms, retrans_pkts, rtt_ms,
    duplicate_pkts, throughput_kbit_s, unique_kbit_s, share_pct, jitter_ms,
    owd_rel_ms, ack_stride }

pub enum Action { Forward { group, datagram: Vec<u8> },
                  Send { to: SocketAddr, datagram: Vec<u8> },
                  OpenGroup { group }, CloseGroup { group },
                  Fanout { group, datagram: Vec<u8> } }
pub struct Actions;  // new, push, as_slice, is_empty, len, take
pub struct GroupKey; // opaque internal handle, never the protocol group ID
```

The core is fully testable without sockets: feed it datagrams and a fake `Instant`, inspect the
`Action`s.

### `srtla::driver`

```rust
pub struct Driver;
impl Driver {
    pub fn new(listen: SocketAddr, upstream: SocketAddr, config: Config) -> io::Result<Driver>;
    pub fn local_addr(&self) -> io::Result<SocketAddr>;
    pub fn receiver(&self) -> &Receiver;
    pub fn poll_once(&mut self, timeout: Option<Duration>) -> io::Result<()>;
    pub fn run(&mut self) -> io::Result<()>;
}
```

Upstream sockets are connected UDP sockets, one per group, opened when a group becomes established
and closed when it is removed. Per-datagram socket errors are logged and skipped; only event-loop
failures are returned.

## Spec rule to test map

Every normative statement has a test whose name carries the rule ID. Unit tests live next to the
code; `udp_*` tests are in `tests/udp_loopback.rs`.

| Rule      | Statement                                      | Test                                                                                                                                                                                                                                                                                                                      |
| --------- | ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ERR-01    | No answer to anything from an unknown address  | `reg_01_packets_from_unknown_addresses_are_ignored`                                                                                                                                                                                                                                                                       |
| ERR-02    | Datagram < 16 bytes is dropped                 | `reg_02_short_datagrams_are_dropped`, `reg_data_02_short_srt_data_is_not_forwarded`                                                                                                                                                                                                                                       |
| FMT-01    | REG1 of another length creates no group        | `reg_fmt_01_reg1_with_wrong_length_creates_no_group`, `reg_fmt_01_reg1_roundtrip`, `reg_fmt_01_reg1_wrong_length_is_rejected`                                                                                                                                                                                             |
| FMT-02/08 | REG2 of another length: no link, no REG3       | `reg_fmt_02_reg2_with_wrong_length_is_ignored`, `reg_fmt_02_reg2_roundtrip`, `reg_fmt_02_reg2_wrong_length_is_rejected`                                                                                                                                                                                                   |
| FMT-03    | KEEPALIVE echoed, never normalised             | `reg_fmt_03_keepalive_forms_roundtrip`, `reg_ka_03_keepalive_echo_is_byte_identical`                                                                                                                                                                                                                                      |
| FMT-04    | A receiver never sends REG_NAK                 | `reg_fmt_04_reg_nak_is_never_sent`, `reg_fmt_04_reg_nak_is_recognised`                                                                                                                                                                                                                                                    |
| FMT-05    | ACK reserved is `0x0000`                       | `reg_fmt_05_ack_reserved_field_is_zero`                                                                                                                                                                                                                                                                                   |
| FMT-06    | ACK is exactly `4 + 4·N`, N = 1..10            | `reg_fmt_06_ack_length_is_4_plus_4n`, `reg_fmt_06_ack_with_misaligned_length_is_rejected`, `reg_fmt_06_ack_with_zero_or_eleven_sequences_is_rejected`                                                                                                                                                                     |
| FMT-07    | KEEPALIVE timestamp never changes behaviour    | `reg_fmt_07_keepalive_timestamp_does_not_change_behaviour`, `reg_fmt_07_keepalive_timestamp_is_opaque`                                                                                                                                                                                                                    |
| EXT-01    | Extended stats only after length/magic/version | `reg_ext_01_stats_require_magic_and_version`                                                                                                                                                                                                                                                                              |
| REG-05    | Unknown receiver ID gets REG_NGP               | `reg_05_reg2_before_reg1_gets_reg_ngp`, `reg_05_unknown_id_from_a_pending_address_gets_reg_ngp`, `reg_05_unknown_id_from_registered_address_gets_reg_ngp`                                                                                                                                                                 |
| REG-07    | Known ID from unknown address: add link, REG3  | `reg_07_reg2_with_known_id_adds_link_and_answers_reg3`                                                                                                                                                                                                                                                                    |
| REG-08    | Already in group: REG3 again, no duplicate     | `reg_08_repeated_reg2_answers_reg3_without_duplicate_link`                                                                                                                                                                                                                                                                |
| REG-09    | REG1 from registered address gets REG_ERR      | `reg_09_reg1_from_registered_address_gets_reg_err`                                                                                                                                                                                                                                                                        |
| REG-10    | REG2 from another group gets REG_ERR           | `reg_10_reg2_from_another_group_gets_reg_err`                                                                                                                                                                                                                                                                             |
| REG-13    | Receiver ID is 128 random bytes                | `reg_13_receiver_id_is_128_random_bytes`                                                                                                                                                                                                                                                                                  |
| TMO-01    | Link not removed before the timeout            | `reg_tmo_01_link_is_not_removed_before_timeout`                                                                                                                                                                                                                                                                           |
| TMO-01    | Link removed after the timeout                 | `reg_tmo_01_link_is_removed_after_timeout`                                                                                                                                                                                                                                                                                |
| TMO-01    | KEEPALIVE and SRT datagrams count as activity  | `reg_tmo_01_keepalive_counts_as_activity`, `reg_tmo_01_srt_datagram_counts_as_activity`                                                                                                                                                                                                                                   |
| TMO-03    | Last link gone removes the group               | `reg_tmo_03_group_is_removed_when_last_link_is_gone`                                                                                                                                                                                                                                                                      |
| TMO-04    | Pending group expires in the 4..10 s range     | `reg_tmo_04_pending_group_expires`, `reg_tmo_04_pending_group_survives_just_under_timeout`, `reg_tmo_04_repeated_reg1_repeats_the_same_reg2`, `reg_tmo_04_repeated_reg1_finds_an_earlier_attempt`, `reg_tmo_04_reg1_with_another_sender_id_keeps_the_first_group`, `reg_tmo_06_default_pending_timeout_is_within_spec`    |
| KA-02     | KEEPALIVE answered on the same link            | `reg_ka_02_keepalive_is_answered_on_the_same_link`, `reg_ka_02_keepalive_of_any_length_is_echoed_and_counts_as_activity`, `reg_ka_02_keepalive_of_unknown_length_is_accepted_but_opaque`                                                                                                                                  |
| KA-03     | KEEPALIVE echoed byte for byte                 | `reg_ka_03_keepalive_echo_is_byte_identical`                                                                                                                                                                                                                                                                              |
| KA (OBS)  | Unregistered KEEPALIVE gets no answer          | `reg_ka_unregistered_keepalive_is_not_answered`                                                                                                                                                                                                                                                                           |
| DATA-02   | SRT data forwarded byte for byte               | `reg_data_02_srt_data_is_forwarded_unchanged`, `reg_data_02_srt_control_from_sender_is_forwarded`                                                                                                                                                                                                                         |
| DATA-03   | Upstream control on every registered link      | `reg_data_03_upstream_control_is_fanned_out_to_every_link`, `udp_upstream_control_reaches_every_link`                                                                                                                                                                                                                     |
| DATA-06   | Upstream bytes unmodified                      | `reg_data_06_upstream_bytes_are_not_modified`                                                                                                                                                                                                                                                                             |
| ACK-01    | Repeats and retransmissions are counted        | `reg_ack_01_repeats_are_counted`                                                                                                                                                                                                                                                                                          |
| ACK-02    | ACK after 10 packets, without waiting          | `reg_ack_02_ack_after_ten_packets`, `udp_ack_batches_ten_packets`                                                                                                                                                                                                                                                         |
| ACK-05    | One sequence number per packet, with repeats   | `reg_ack_05_one_sequence_number_per_packet`                                                                                                                                                                                                                                                                               |
| ACK-06    | ACK sent within one second                     | `reg_ack_06_ack_is_sent_in_the_same_call_as_the_tenth_packet`                                                                                                                                                                                                                                                             |
| ACK-07    | Arrival order                                  | `reg_ack_07_sequence_numbers_in_arrival_order`                                                                                                                                                                                                                                                                            |
| ACK (OBS) | ACK only on the acknowledged link              | `reg_ack_is_sent_only_on_the_acknowledged_link`                                                                                                                                                                                                                                                                           |
| ACK (OBS) | Partial batch stays pending                    | `reg_ack_partial_batch_stays_pending`                                                                                                                                                                                                                                                                                     |
| ACK (SRT) | Sequence is bytes 0..3 with the top bit masked | `reg_ack_sequence_masks_top_bit`                                                                                                                                                                                                                                                                                          |
| SEC-01    | Group ID never logged in readable form         | `reg_sec_01_group_id_is_redacted_in_debug_output`                                                                                                                                                                                                                                                                         |
| SEC-02    | ID comparison constant-time                    | `reg_sec_02_id_comparison_is_constant_time_over_all_bytes`                                                                                                                                                                                                                                                                |
| SEC-04    | Pending groups bounded                         | `reg_sec_04_pending_groups_of_one_source_are_bounded`, `reg_groups_are_bounded`                                                                                                                                                                                                                                           |
| SEC-05    | Links per group limited, at least 8 accepted   | `reg_sec_05_at_least_eight_links_are_accepted`, `reg_sec_05_links_per_group_are_limited`, `udp_links_per_group_are_limited`                                                                                                                                                                                               |
| SEC-06    | Registration rate limited per source IP        | `reg_sec_06_registration_rate_is_limited_per_source_ip`, `reg_sec_06_registration_rate_refills`, `reg_sec_06_reg2_is_limited_per_source_ip`, `reg_sec_06_refused_reg1_counts_towards_the_limit`, `reg_sec_06_leaves_room_for_several_eight_link_senders_behind_one_nat`, `udp_registration_is_rate_limited_per_source_ip` |
| SEC-07    | Answer never longer than the request           | `reg_sec_07_answers_are_not_longer_than_requests`                                                                                                                                                                                                                                                                         |
| §8        | Groups bounded                                 | `reg_groups_are_bounded`, `reg_groups_are_bounded_when_established`                                                                                                                                                                                                                                                       |
| §10       | IPv4 and IPv6 links in one group               | `reg_v4_and_v6_links_can_join_one_group`                                                                                                                                                                                                                                                                                  |
| §2        | Classification by the first bit                | `classification_follows_the_first_bit`, `srtla_type_codes_roundtrip`                                                                                                                                                                                                                                                      |

### Per-link statistics

| Measurement                             | Field                    | Test                                                                                                                                    |
| --------------------------------------- | ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| Retransmissions and sender RTT          | `retrans_pkts`, `rtt_ms` | `link_stats_report_measured_retransmissions_and_rtt`                                                                                    |
| Throughput, lazy one-second window      | `throughput_kbit_s`      | `link_stats_report_throughput_per_second`                                                                                               |
| Duplicate sequence numbers, 1024-window | `duplicate_pkts`         | `link_stats_count_duplicate_sequence_numbers`, `duplicate_window_is_bounded_and_slides`, `duplicate_window_handles_sequence_wraparound` |
| Inter-arrival jitter                    | `jitter_ms`              | `link_stats_report_inter_arrival_jitter`                                                                                                |
| Relative one-way delay                  | `owd_rel_ms`             | `link_stats_report_relative_one_way_delay`, `owd_requires_a_timestamped_keepalive`                                                      |

Robustness: `every_prefix_of_a_valid_packet_is_handled_without_panic` and the proptest cases
`arbitrary_datagrams_never_panic`, `parsed_reg2_rebuilds_identically`,
`parsed_ack_rebuilds_identically` feed truncated and arbitrary input through every parser.

Integration coverage: `udp_registration_handshake`, `udp_keepalive_is_echoed`,
`udp_ack_batches_ten_packets`, `udp_upstream_control_reaches_every_link`,
`udp_link_timeout_removes_the_group`, `udp_pending_group_timeout_expires`,
`udp_links_per_group_are_limited`, `udp_registration_is_rate_limited_per_source_ip`.

## What is not measured

Every `LinkStats` field documents what it actually measures. The honest limits:

- **Absolute one-way delay.** `owd_rel_ms` only compares links of one group: the clock offset
  between sender and receiver is unknown and cancels only in the difference. It is `None` for a link
  that never sent a timestamped KEEPALIVE.
- **True network jitter or loss.** `jitter_ms` is inter-arrival jitter (RFC 3550 EWMA, 1/16 gain) of
  SRT data packets. It includes sender scheduling and aggregation effects, not only the path. Packet
  loss is not counted; only repeats the receiver saw (`duplicate_pkts`) and retransmissions the
  sender marked (`retrans_pkts`).
- **RTT.** `rtt_ms` is the sender's estimate from an extended KEEPALIVE. The receiver does not
  measure round-trip time itself.
- **Throughput.** `throughput_kbit_s` is the SRT data rate over the last completed window of at
  least one second, updated only when data arrives. It excludes SRTLA overhead and SRT control
  packets.
- **Gauges on a stale link.** `rtt_ms`, `jitter_ms`, `throughput_kbit_s` and `owd_rel_ms` are
  reported as `None` once a link is stale (no datagram for half the link timeout): the last value is
  kept internally but not presented as current. Counters (`duplicate_pkts`, `retrans_pkts`) and
  `uptime_ms` keep their totals.

## Choices for the [OPEN] items

1. **REG2 from an address registered in another group.** Answered with REG_ERR, following the
   registry's intent. Test: `reg_10_reg2_from_another_group_gets_reg_err`.
2. **Pending group removal.** A pending group has no links, so it is removed by its own pending
   timeout, not by a link timeout. Once established, the group is removed when its last link times
   out. Default pending timeout is 10 s.
3. **ACK timer flush.** Not implemented: a partial batch waits for more packets. The specification
   permits this (the observed sender tolerated five unacknowledged packets). A batch that is never
   completed is lost with the link.
4. **16+ links.** `max_links_per_group` defaults to 32 and is configurable. A link that would exceed
   it receives REG_ERR.
5. **ACK throttle.** A completed ACK batch may be held back on a link whose reordering or duplicate
   ratio is an outlier against the other links of its group. The window is 5 s, the grace 10 s, at
   least 100 packets are required, and a link is never throttled below one ACK per 40 packets or
   when it is the group's only link. A link that resumes after 5 s of silence is exempt for 10 s. It
   steers the sender's per-link window using measurements made here; sender-reported values are
   never control input. `Config::ack_throttle` (default `true`); set it to `false` to disable it.
   Tests: `ack_throttle_*`, `ack_credit_*`.
6. **Upstream NAK dedup.** An exact NAK repeat within 10 ms is forwarded once per group; SRT's own
   retries are spaced further apart. The window remembers at most 64 distinct NAKs of at most 512
   bytes, so a larger control packet or a bigger burst is forwarded again rather than falsely
   suppressed. Tests: `identical_naks_within_the_window_are_suppressed`,
   `an_interleaved_repeat_is_still_suppressed`, `every_live_nak_is_remembered`,
   `a_different_nak_or_other_control_is_never_suppressed`.
7. **Late packets in a NAK.** Gaps younger than the delay measured between the links are removed
   from an upstream NAK, or the NAK is dropped when nothing is left. Only for sessions with periodic
   NAK and without a packet filter, at most 300 ms and a quarter of the latency. `Config::nak_hold`
   (default `true`). Tests: `nak::tests`, `a_nak_for_a_late_packet_is_held_unless_the_hold_is_off`.

## Other decisions where the spec is silent or ambiguous

- **Link timeout default.** 10 s: TMO-01 requires at least 4 s and TMO-05 recommends at least 10 s.
  It is configurable.
- **Second REG1 from a pending address.** With the same sender ID it gets the same REG2 again and
  the group a new deadline, so a late first REG2 stays valid. With another sender ID it gets a
  second group; the first one stays until its deadline (TMO-04). Both are bounded by the REG1 rate
  and `max_groups`. Each source IP may own at most `max_groups_per_source` groups; when that quota
  is lower than `max_groups`, one source cannot fill the table and deny other senders.
- **Pending group completed by SRT data.** The [INF] rule "pending until an SRT data packet or a
  REG2 arrives" is implemented as: SRT data from the REG1 source registers that address and
  establishes the group (`reg_pending_group_is_completed_by_srt_data`). Only data packets do this,
  not SRT control.
- **KEEPALIVE lengths.** Any length from 2 bytes is echoed and counts as activity (KA-02, TMO-01). A
  timestamp is read only from 10, 32 and 38 bytes.
- **REG_NAK received.** Dropped; it is reserved and has no semantics.
- **Upstream SRT data.** Only SRT control packets from the endpoint are fanned out
  (`reg_data_upstream_srt_data_is_not_fanned_out`). Reverse-direction SRT data is not described by
  the specification.
- **REG2 sender ID.** Both halves of the group ID must match. A wrong half gets REG_NGP, like an
  unknown group.
- **Link activity.** Any forwarded SRT datagram of at least 16 bytes (data or control) or a
  KEEPALIVE refreshes a link. REG1/REG2 do not.
- **Rate limiting** applies to every REG1 and REG2, whatever the answer would be. REG2 has its own
  budget, eight times the configured REG1 one, so an 8-link sender with probes and several senders
  behind one NAT fit.
- **Randomness failure.** If `getrandom` fails, the REG1 is not answered rather than creating a
  group with a weak ID.
- **Constant-time comparison.** `ReceiverId::eq` folds over all 128 bytes with no early exit, and
  the hash map is keyed by a randomly seeded SipHash. This is a source-level guarantee, not a timing
  proof; the test checks completeness of the comparison, not timing.
- **INTEGRATION TEST CLOCK.** The driver uses `Instant::now()`; timeout tests configure sub-second
  timeouts and wait in real time.

## License

MIT: this crate and the repository's own code. Only `third_party/srt/` (Haivision libsrt) is not
MIT, it is MPL-2.0.
