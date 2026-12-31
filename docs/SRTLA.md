# SRTLA: what this receiver implements

This page describes the protocol as implemented: which rules are enforced, where, and what is
measured. The wire format below is the reference.

## Wire format

| Packet    | Type     | Length              | Direction                |
| --------- | -------- | ------------------- | ------------------------ |
| KEEPALIVE | `0x9000` | any                 | sender → receiver → echo |
| ACK       | `0x9100` | `4 + 4n`, n = 1..10 | receiver → sender        |
| REG1      | `0x9200` | exactly 258         | sender → receiver        |
| REG2      | `0x9201` | exactly 258         | both                     |
| REG3      | `0x9202` | 2                   | receiver → sender        |
| REG_ERR   | `0x9210` | 2                   | receiver → sender        |
| REG_NGP   | `0x9211` | 2                   | receiver → sender        |
| REG_NAK   | `0x9212` | 2 + optional text   | parsed, **never sent**   |

Bytes 0 and 1 are the big-endian type. For an ACK, bytes 2 and 3 are `Reserved`; the receiver always
sends zero there. The parser does not check the field, and an ACK that reaches the receiver is
dropped whatever it holds, since ACKs only go from receiver to sender.

The SRTLA range is `0x9000..=0x92FF`. A type in that range that the receiver does not implement is
counted and dropped, never forwarded as an SRT packet.

## Registration

```text
sender → REG1(sender_id: 256 bytes, first 128 are the sender's)
receiver → REG2(full_id: sender's 128 bytes + 128 bytes of CSPRNG)
sender → REG2(full_id)              ← the first link
receiver → REG3
sender (other links) → REG2(full_id)
receiver → REG3
```

Only the **first 128 bytes** of REG1 are the sender id; BELABOX copies `SRTLA_ID_LEN/2` and so does
this receiver. Taking all 256 would make the ids differ from every existing sender.

Rules enforced in `crates/srtla/src/receiver.rs`:

| Rule   | Behaviour                                                                                                                   |
| ------ | --------------------------------------------------------------------------------------------------------------------------- |
| `R-2`  | The receiver's half comes from `getrandom`, never a counter.                                                                |
| `R-4`  | A REG2 with a known id adds a link.                                                                                         |
| `R-5`  | REG2 with an unknown id gets REG_NGP, also from an address whose own group is still pending.                                |
| `R-6`  | An address that belongs to a group cannot join another one, and cannot start a second group.                                |
| `R-7`  | A repeated REG2 from a registered link is idempotent and answers REG3.                                                      |
| `R-8`  | Packets from unregistered addresses are dropped with no answer, keepalives included.                                        |
| `R-10` | Group ids compare in constant time.                                                                                         |
| `R-11` | Group ids never appear in a log; only an 8-hex SHA-256 fingerprint.                                                         |
| `R-12` | The first link of a pending group must come from the address that sent its REG1; later links may join from other addresses. |

## Data path

Every SRT data packet on a registered link is forwarded **unchanged** to the group's upstream
socket, and every tenth one produces a 44-byte SRTLA ACK on the same link.

**Retransmissions count.** `D-6` is the rule implementations get wrong: a retransmitted SRT packet
is a new packet on that link and must enter the ACK batch. Counting only unique packets shifts the
sender's link weighting. The test `retransmissions_count_towards_the_ack_batch` pins this.

Duplicates and reordering are tracked for statistics only. Forwarding is never suppressed, because
SRT does its own deduplication and a receiver-side filter would add latency for no gain.

## ACK throttle

An SRTLA ACK feeds the sender's per-link in-flight count, so how often a link is ACKed influences
how much traffic the sender gives it. The receiver therefore throttles ACKs on a link that is
clearly worse than its peers:

- Every 5 s it compares each link's **reordering** and **duplicate** ratios with the median of the
  other links in the same group. Both come from arrival order only.
- Each ratio scores on its own: at twice the peer median (at least 5 %) one point, at four times (at
  least 15 %) two. The points add and are capped at three, so one bad ratio gives stride 20 or 30
  and both give 40.
- A group with one link is never throttled: there is nowhere to move traffic.
- A link is not throttled for its first 10 s, needs 100 packets in a window before its ratios count,
  and gets a clean window when it goes idle.
- A link that resumes after at least 5 s of silence is exempt for 10 s, so it can rejoin the load
  balance instead of staying demoted.
- Recovery is automatic: the next clean window restores one ACK per 10 packets.

Sender-reported values from an extended KEEPALIVE (RTT, window, bitrate) are statistics and never
control input; see "Keepalive" above. This is a heuristic for the sender's link choice, not a
reliability mechanism: SRT's own ACK/NAK path is unaffected. Disable it with
`[srtla.receiver] ack_throttle = false`.

## Header-only SRT control packets

The SRT specification (draft-sharabayko-srt, section 3.2) gives KEEPALIVE (`0x8001`), SHUTDOWN
(`0x8005`) and ACKACK (`0x8006`) no control information field: everything they carry is in the
16-byte header. libsrt sends four zero bytes after the header anyway and discards any received
control packet whose payload is empty. A sender that sends these three types as a bare header would
lose its ACKACKs on the SRT socket, and with them libsrt's RTT measurement.

The receiver therefore appends four zero bytes to a control packet of exactly 16 bytes with one of
these three types before it forwards it upstream. The header is not touched, and every other packet,
including an empty ACK, NAK, handshake or DROPREQ (which need their payload), passes unchanged. The
counter `control_padded` counts the packets this applied to. This covers publishers that come in
over SRTLA; a plain SRT publisher talks to libsrt directly.

## Return path

- An SRT ACK (`0x8002`) from the upstream goes to **every** link, so the retransmission request
  takes whichever path is fastest.
- Every other upstream control packet is fanned out to every link as well.
- A NAK is shortened or dropped when it reports packets that may only be late, see below.
- An exact NAK repeat within 10 ms is forwarded once per group, up to 64 distinct NAKs of at most
  512 bytes. SRT's deliberate retries are spaced further apart and still get through.

## Loss reports for late packets

When one link is slower than another, its packets look missing until they arrive. `SRTO_LOSSMAXTTL`
delays libsrt's first report of a gap, but not its periodic NAK, which lists every open gap. With
two links 50 ms apart and no loss, about half of all packets were sent twice.

The receiver therefore measures how late first-time packets arrive in the group and removes gaps
from a NAK that are younger than that:

- The wait is the largest delay of the last 5 to 10 s plus a quarter and 10 ms, at most 300 ms and
  at most a quarter of the negotiated latency. Without reordering it is zero and every NAK passes at
  once.
- A delay beyond that maximum is not waited for.
- A packet that is really missing is requested later, not never: libsrt repeats the periodic NAK
  while the gap is open. The later request leaves less of the latency for the retransmission, which
  is why the wait is capped.
- The filter is off for a session without periodic NAK or with an SRT packet filter (FEC), where a
  report may come only once. Both are read from the handshake.

`srtla_naks_held_total` counts the affected NAKs. Disable it with
`[srtla.receiver] nak_hold = false`.

## Keepalive

Every KEEPALIVE on a registered link is echoed back **on that link, byte for byte**. Any length from
2 bytes is echoed and counts as activity. A timestamp is read only from the forms of 10, 32 and 38
bytes; any other payload is opaque. The extended form's RTT field is read into link statistics and
never used for control: a value the peer reports must not steer the receiver.

## Timeouts and limits

| Limit                      | Default           | Enforced as                                                                                                                                                                                                      |
| -------------------------- | ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Links per group            | 32                | A REG2 beyond it gets REG_ERR.                                                                                                                                                                                   |
| Groups                     | 1024              | A REG1 beyond it replaces a group that is still pending; when every group is established, it is dropped without an answer.                                                                                       |
| Groups per source IP       | 64                | A REG1 beyond it is dropped without an answer.                                                                                                                                                                   |
| Pending groups per address | no separate limit | A repeated REG1 with the same sender ID gets the same REG2 again and a new deadline. Another sender ID gets its own group; the first one stays until its deadline. Bounded by the REG1 rate and the group limit. |
| REG1 per IP per second     | 8, burst 16       | Silently dropped (`SEC-06` is a MUST; 0 is rejected at startup). REG1 that would get REG_ERR counts too.                                                                                                         |
| REG2 per IP per second     | 64, burst 128     | Always eight times the REG1 values: one REG2 per link plus probes, and several senders can share an address. Repeated and refused REG2 count too.                                                                |
| Link timeout               | 10 s              | Minimum 4 s; a lower value is rejected at startup.                                                                                                                                                               |
| Group timeout              | 10 s              | Same.                                                                                                                                                                                                            |

## Statistics

Per link, the native API (`stats.v1` → `links[]`) reports: `link_id` (a stable hash, never the
address), state and `stale`, age, uptime, throughput, unique bitrate and percentage share of the
group, duplicates, sender-marked retransmissions, inter-arrival jitter, relative one-way delay, the
sender-reported RTT when present, and the ACK stride. The field list with units is in
[`STATISTICS.md`](STATISTICS.md#links). Totals over all links (datagrams, ACKs sent, keepalives,
group and link churn) are in `/metrics`.

Two things the receiver cannot measure and does not pretend to:

- **Per-link packet loss.** The sender distributes packets however it likes, so a gap on one link is
  not a loss. Per-link loss is not reported.
- **Per-link RTT.** The ACK/ACKACK exchange happens at the sender. The only per-link RTT is the one
  the sender puts into an extended KEEPALIVE; it is reported as `rtt_est_ms` with
  `rtt_est_method: "keepalive"`, or left `null`.

Unique bitrate is attributed by first arrival: a sequence number counts on the link that delivered
it first, not on a copy. The window is bounded, so a number that left it is not attributed at all.
Percentage share is measured over one window common to all links of the group; a link that joined
inside it gets no share for that window. Relative one-way delay is not an absolute end-to-end delay.

## Out of scope

- The sender side (weighting, congestion control).
- SRTLA v1, which registers differently.
- Encryption of SRTLA itself; it has none. SRT's own encryption rides through unchanged.
- Multi-server cluster coordination and forwarding.

## Testing

| Level                                           | What it proves                                                                                                                                  |
| ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/srtla/src` (142 unit tests)             | packet format and receiver rules, one per spec clause, plus proptest properties (no panic on arbitrary input, no reply longer than its request) |
| `crates/srtla/tests/udp_loopback.rs` (10 tests) | registration, keepalive echo, ACK batching, timeouts and rate limits over real UDP sockets, IPv4 and IPv6                                       |
| `crates/srtla/fuzz`                             | `classify`, driving the whole receiver, not just the parser                                                                                     |
| `crates/server/tests/srtla_e2e.rs` (2 tests)    | a two-link sender through the server, and a local process refused                                                                               |

The interop test against `irlserver/srtla_send` runs in CI (`scripts/interop-srtla-send.sh`), and
BELABOX `srtla_send` runs through the matrix driver (`scripts/matrix-srtla-send.sh` with
`SENDER_KIND=belabox`). Moblin's sender is not a standalone binary and is not tested directly.
