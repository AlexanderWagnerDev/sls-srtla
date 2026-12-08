<!-- SPDX-License-Identifier: MIT -->
# SRTLA: what this receiver implements

The protocol specification is
[`architecture/SRTLA-PROTOCOL-SPEC.md`](architecture/SRTLA-PROTOCOL-SPEC.md); the
source ranking is [`architecture/SRTLA-SOURCES.md`](architecture/SRTLA-SOURCES.md).
This page describes the implementation: which rules are enforced, where, and what
is measured.

## Wire format

| Packet | Type | Length | Direction |
|---|---|---|---|
| KEEPALIVE | `0x9000` | any | sender → receiver → echo |
| ACK | `0x9100` | `4 + 4n`, n = 1..10 | receiver → sender |
| REG1 | `0x9200` | exactly 258 | sender → receiver |
| REG2 | `0x9201` | exactly 258 | both |
| REG3 | `0x9202` | 2 | receiver → sender |
| REG_ERR | `0x9210` | 2 | receiver → sender |
| REG_NGP | `0x9211` | 2 | receiver → sender |
| REG_NAK | `0x9212` | 2 + optional text | parsed, **never sent** |

Bytes 0 and 1 are the big-endian type. For an ACK, bytes 2 and 3 are `Reserved`
and must be zero; a nonzero value is a malformed packet, not an extension point.

The SRTLA range is `0x9000..=0x92FF`. A type in that range that the receiver does
not implement is counted and dropped, never forwarded as an SRT packet.

## Registration

```
sender → REG1(sender_id: 256 bytes, first 128 are the sender's)
receiver → REG2(full_id: sender's 128 bytes + 128 bytes of CSPRNG)
sender → REG2(full_id)              ← the first link
receiver → REG3
sender (other links) → REG2(full_id)
receiver → REG3
```

Only the **first 128 bytes** of REG1 are the sender id; BELABOX copies
`SRTLA_ID_LEN/2` and so does this receiver. Taking all 256 would make the ids
differ from every existing sender.

Rules enforced in `crates/srtla/src/receiver.rs`:

| Rule | Behaviour |
|---|---|
| `R-2` | The receiver's half comes from `getrandom`, never a counter. |
| `R-4` | A REG2 with a known id adds a link. |
| `R-5` | REG2 with an unknown id gets REG_NGP. |
| `R-6` | An address that belongs to a group cannot join another one, and cannot start a second group. |
| `R-7` | A repeated REG2 from a registered link is idempotent and answers REG3. |
| `R-8` | Packets from unregistered addresses are dropped with no answer, keepalives included. |
| `R-10` | Group ids compare in constant time. |
| `R-11` | Group ids never appear in a log; only an 8-hex SHA-256 fingerprint. |

## Data path

Every SRT data packet on a registered link is forwarded **unchanged** to the group's
upstream socket, and every tenth one produces a 44-byte SRTLA ACK on the same link.

**Retransmissions count.** `D-6` is the rule implementations get wrong: a
retransmitted SRT packet is a new packet on that link and must enter the ACK batch.
Counting only unique packets shifts the sender's link weighting. The test
`retransmissions_count_towards_the_ack_batch` pins this.

Duplicates and reordering are tracked for statistics only. Forwarding is never
suppressed, because SRT does its own deduplication and a receiver-side filter would
add latency for no gain.

## Return path

- An SRT ACK (`0x8002`) from the upstream goes to **every** link, so the
  retransmission request takes whichever path is fastest.
- Every other upstream packet goes to the link that delivered data most recently.

## Keepalive

Every KEEPALIVE on a registered link is echoed back **on that link, byte for byte**.
Lengths 2, 10, 32 and 38 are all valid and all echoed. The extended form's RTT
field is read into link statistics and never used for control: a value the peer
reports must not steer the receiver.

## Timeouts and limits

| Limit | Default | Enforced as |
|---|---|---|
| Links per group | 16 | A REG2 beyond it gets REG_ERR. |
| Groups | 4096 | A REG1 beyond it gets REG_ERR. |
| Pending groups per IP | 4 | A REG1 beyond it gets REG_ERR. |
| Registrations per IP per second | 4, burst 4 | Silently dropped (`SEC-06` is a MUST; 0 is rejected at startup). |
| Link timeout | 10 s | Minimum 4 s; a lower value is rejected at startup. |
| Group timeout | 10 s | Same. |
| Datagram size | 1500 | Larger datagrams are counted and dropped. |

## Statistics

Per link: `link_id` (a stable hash, never the address), state, age, uptime, bytes,
packets, ACKs sent, retransmissions, duplicates, reordering, jitter, relative
one-way delay and the sender-reported RTT when present.

Two things the receiver cannot measure and does not pretend to:

- **Per-link packet loss.** The sender distributes packets however it likes, so a
  gap on one link is not a loss. Loss is reported only for the whole stream.
- **Per-link RTT.** The ACK/ACKACK exchange happens at the sender. A receiver-side
  estimate from ACK timing is marked `_est` with its method, or left `null`.

## What is not implemented

- The sender side (weighting, congestion control).
- SRTLA v1, which registers differently.
- Encryption of SRTLA itself; it has none. SRT's own encryption rides through
  unchanged.
- Cluster forwarding.

## Testing

| Level | What it proves |
|---|---|
| `crates/srtla/tests/receiver_rules.rs` | 37 behavioural rules, one per spec clause |
| `crates/srtla/tests/properties.rs` | 12 properties: no panic on random input, no reply longer than its request |
| `crates/srtla/tests/driver_e2e.rs` | 3 tests over real UDP sockets |
| `crates/srtla/fuzz` | `classify`, driving the whole receiver, not just the parser |
| `crates/server/tests/srtla_e2e.rs` | 2 tests: a two-link sender through the server, and a local process refused |

The interop tests against BELABOX `srtla_send`, irlserver and CERALIVE are not
written yet; they need those binaries in a container and are listed as D-3 in
[`IMPLEMENTATION-STATUS.md`](IMPLEMENTATION-STATUS.md).
