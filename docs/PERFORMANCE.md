# Measured performance

What was measured, how, and what the numbers actually mean. Every figure here came from running the
benchmark on this machine; nothing is extrapolated.

## How to reproduce

```bash
cargo build --release -p sls-srtla --example bench_throughput
BENCH_PPS=1000 ./target/release/examples/bench_throughput 30 1 4
bash scripts/bench-sweep.sh
```

The benchmark is a real loopback: a real SRT publisher, the real server with one worker thread, and
a real SRT player. It is not a mock and it is not a microbench.

## Environment

| Item      | Value                                     |
| --------- | ----------------------------------------- |
| CPU       | x86_64, shared development machine (WSL2) |
| Build     | `--release`, thin LTO, one codegen unit   |
| Transport | Loopback, no `tc` shaping                 |
| Latency   | 500 ms on both listeners                  |
| Payload   | 752 B (4 MPEG-TS packets) unless stated   |

A shared WSL2 host makes absolute throughput environment-dependent. These figures describe this run,
not a guaranteed production lower bound.

## Results

Paced sender, 4 TS packets per message, one player:

| Send rate  | Sent  | Received | Delivery |
| ---------- | ----- | -------- | -------- |
| 500 pkt/s  | 3000  | 2750     | 91.7 %   |
| 1000 pkt/s | 6000  | 5499     | 91.7 %   |
| 3000 pkt/s | 17998 | 16514    | 91.8 %   |
| 6000 pkt/s | 36145 | 33131    | 91.7 %   |

The same 91.7 % at every rate is the tell: a **fixed** shortfall, not congestion. Lengthening the
run proves it:

| Duration | Sent  | Received | Delivery |
| -------- | ----- | -------- | -------- |
| 3 s      | 3001  | 2503     | 83.4 %   |
| 6 s      | 6001  | 5500     | 91.6 %   |
| 15 s     | 15000 | 14500    | 96.7 %   |
| 30 s     | 30000 | 29493    | 98.3 %   |

The shortfall is roughly constant at ~500 packets. That is 500 ms of stream at 1000 pkt/s: the
interval between the sender starting and the player's handshake completing. The observed shortfall
is consistent with startup timing; proving zero loss after both endpoints are ready requires
sequence-aware measurements.

## Throughput ceiling, unpaced

An unpaced sender reaches about 8500–9000 `send` calls per second on this host and then blocks on
its own send buffer. That is the sender loop's ceiling, not the server's: the same figure appears
for 188 B and 1316 B payloads, which means the loop is syscall-bound rather than bandwidth-bound.

| Payload       | Unpaced rate | Mbit/s |
| ------------- | ------------ | ------ |
| 188 B (1 TS)  | ~8800 pkt/s  | ~13    |
| 752 B (4 TS)  | ~8700 pkt/s  | ~52    |
| 1316 B (7 TS) | ~9100 pkt/s  | ~96    |

At 96 Mbit/s through one publisher, one worker and one player on a shared VM, the server is not the
constraining factor. A production measurement on dedicated hardware with `tc netem` is still needed
before quoting a capacity number, and is listed as D-8 in the status file.

### Re-run after the independent SRTLA receiver

The same benchmark (`BENCH_PPS=20000 ... -- 15 1 4`) after the server moved to `crates/srtla`:

```text
sent         99713 packets     39.99 Mbit/s  6648 pkt/s
recv         94394 packets     37.86 Mbit/s  6293 pkt/s  (1 player(s))
delivery 94.67 % of the packets a perfect fan-out would deliver
```

The SRTLA receiver is not in this media path (the benchmark drives a libsrt publisher to a libsrt
player), so the difference to the ~8700 pkt/s above is VM variance, not the swap. It was not
separated by a controlled A/B on the same boot, so no improvement or regression is claimed either
way.

## Memory

| Component                 | Size                              | Source               |
| ------------------------- | --------------------------------- | -------------------- |
| Packet pool per worker    | 256 × 1500 B = 375 KiB            | `media::POOL_SIZE`   |
| Round buffer per worker   | 64 × 1500 B = 94 KiB              | `round::RoundBuffer` |
| SRT buffers per publisher | computed from bitrate and latency | `BufferPlan`         |
| SRT buffers per player    | same plan                         | `BufferPlan`         |

For 6 Mbit/s at 2000 ms latency and 100 ms RTT the plan is ~1567 packets, about 2.3 MiB per socket,
against libsrt's default flight window of 8192 packets. That difference is the reason the buffers
are computed rather than left at the default: 1000 sockets at libsrt's default would address more
than 10 GiB.

Measured peak RSS during the 30 s run: **62 MB** for one publisher, one player, one worker.

## Receive buffer regression

Run the deterministic loopback suite against the repository's linked libsrt:

```bash
cargo test --locked -p sls-srtla --test receive_buffer_regression -- --nocapture --test-threads=1
```

It creates listeners using `Config::default().ingest_options()` (120 ms minimum, 50 Mbit/s maximum)
and real SRT callers. The clean and reordered profiles exercise both plain SRT and two registered
links through the actual SRTLA bridge. The caller negotiates 2000 ms and sends 4000 numbered
1316-byte messages, paced at about 16.2 Mbit/s. A rootless UDP relay swaps selected adjacent data
packets without impairing SRT control traffic. A separate 120 ms plain SRT profile permanently
discards one numbered message including all retransmissions, proving that the drop counter is
observable.

The tests require exact in-order payload delivery (except the deliberately discarded message),
positive receive-buffer samples, available buffer space, zero native buffer-overflow warnings and
zero libsrt drops in the clean and reordered profiles. The high-latency profiles must exceed the
previous broken buffer's 1234 packets in the receive buffer, and reordered profiles must show
nonzero libsrt reorder distance; the loss profile must report loss and drops.

Each profile prints one JSON record with the linked libsrt version, negotiated latency, buffer plan,
peak receive buffer (packets, bytes, ms), minimum available receive-buffer bytes, maximum observed
reorder distance/tolerance, loss, too-late drops, retransmissions, belated packets and delivery
counts. The free-byte gauge is libsrt's `byteAvailRcvBuf`, not OS UDP socket memory. When libsrt
cannot acquire its connection lock while sampling statistics, it sets every send and receive buffer
gauge to zero. Such unavailable snapshots are excluded from the peak/minimum calculations and
counted separately as `unavailable_buffer_sample_count`; `buffer_sample_count` reports usable
snapshots. A real zero free-byte measurement with other buffer gauges populated still fails the
availability assertion, and no usable snapshots also fails. Loss, reorder and drop counters are
sampled independently of buffer availability. `pktRcvDropTotal` is read directly from the native
statistics; it is **not** the API's `pkt_dropped_total` worker-pool counter. CI preserves the test
log as `receive-buffer-regression-<runner>` on each Linux architecture, including failed runs when a
log exists.

Initial baseline: libsrt 1.5.7,
[Ubuntu ARM64 CI run](https://github.com/AlexanderWagnerDev/sls-srtla/actions/runs/50696488554/job/156435365220).
All five profiles passed (19.24 s total). These are observed values, not fixed assertion thresholds:

| Profile              | Peak buffered packets | Max reorder distance | Detected loss | Too-late drops | Delivered |
| -------------------- | --------------------: | -------------------: | ------------: | -------------: | --------: |
| Clean SRT            |                  3078 |                    0 |             0 |              0 | 4000/4000 |
| Clean SRTLA          |                  3074 |                    0 |             0 |              0 | 4000/4000 |
| Reordered SRT        |                  3068 |                    1 |            42 |              0 | 4000/4000 |
| Reordered SRTLA      |                  3077 |                    1 |            42 |              0 | 4000/4000 |
| Permanent loss (SRT) |                   185 |                    0 |             1 |              1 |  999/1000 |

All profiles observed zero buffer-overflow warnings. Both reordered profiles injected 42 swaps and
received 14 retransmissions; all media was recovered.

Compare these records across libsrt upgrades. No production settings are changed and no
timing-sensitive exact reorder/loss-recovery count is required. This is a deterministic functional
regression, not a reconstruction of actual mobile uplink conditions or a throughput benchmark.

## Statistics requests

How many `/stats` and `/api/v1/stats` requests the server answers, and what they do to running
streams.

```bash
cargo build --release -p sls-srtla --bins --examples
python3 scripts/bench-stats.py --repeat 3 > results.jsonl         # all scenarios
python3 scripts/bench-stats.py --only idle-max,mixed-max          # some of them
python3 scripts/bench-stats.py --compare --repeat 3 > both.jsonl  # against an older build
python3 scripts/bench-stats.py --soak 1h --soak-load 5000         # long run
```

The script starts the server with its own database and rate limits off, publishes and plays real SRT
and SRTLA streams (`media_load`) and sends the requests (`stats_load`) on a fixed schedule. A
latency counts from the moment the request was due, so a server that falls behind cannot hide it.
For `--compare`, copy the older `sls-srtla` to `target/baseline/sls-srtla`; both builds then take
turns in every scenario.

Measured on 4 vCPUs (Intel Xeon 2.1 GHz, shared with both load generators), Linux 6.18, against
0.1.3 with the two builds taking turns. Median of three runs, lowest and highest in brackets:

| Load                             |                      | Before                 | After                    |
| -------------------------------- | -------------------- | ---------------------- | ------------------------ |
| 100 clients, 1 000/s             | p99                  | 9.1 ms (6.0–11.1)      | 2.6 ms (2.5–2.9)         |
| 500 clients, 5 000/s             | p99                  | 52 ms (28–739)         | 12 ms (6–17)             |
| 1 000 clients, 10 000/s          | p99                  | 990 ms (914–1 038)     | 29 ms (21–34)            |
| 5 000 clients, 50 000/s          | answered/s           | 6 560 (5 873–7 968)    | 49 490 (49 290–49 617)   |
| 64 clients, no pause             | answered/s           | 13 690 (12 583–18 198) | 99 990 (91 004–113 326)  |
| the same, 500 streams configured | answered/s           | 6 191 (5 441–6 938)    | 100 400 (96 004–106 659) |
| the same, 10 streams running     | answered/s           | 10 490 (8 662–11 580)  | 65 920 (65 319–67 267)   |
| the same, `/api/v1/stats`        | answered/s           | 6 046 (5 326–7 028)    | 21 500 (20 165–22 084)   |
| 64 clients, no pause             | HTTP CPU per request | 101 µs (81–109)        | 20 µs (17–21)            |

The streams were not affected in either build: with ten SRT and SRTLA streams and HTTP at its
maximum, no message was lost and the p99.9 latency through the server stayed at 413 ms before and
420 ms after, of which 400 ms are the two configured SRT latencies; repeated runs of one build
differ by more than that. Memory was the same or up to 3 MB lower, and 5 MB higher with 5 000
clients, which are now all served.

One hour with 500 clients, 5 000 requests/s and ten running streams answered all 17.7 million
requests. The p99 stayed between 2.4 and 3.3 ms, memory was 65 MB after 5 minutes, 64 MB after 30
and 66 MB at the end, and no message was lost (p99.9 latency 405 ms). Ten seconds after the load
every client socket was closed, the HTTP threads used no CPU, and memory was down to 32 MB. The
access log had grown by 1.5 GB, see [CONFIGURATION.md](CONFIGURATION.md).

What each change is worth, measured by switching one off:

| Without                                | Effect                                                                                    |
| -------------------------------------- | ----------------------------------------------------------------------------------------- |
| the access log queue                   | 90 000 → 15 000 requests/s                                                                |
| the stats key index                    | 90 000 → 45 000 requests/s, 8 000 with 500 streams                                        |
| the longer accept queue                | p99 with 1 000 new clients 29 → 827 ms                                                    |
| the cached webhook subscriptions       | an event on a media thread waits up to 13 ms (p99 8.9 ms, now 0.05 ms) while HTTP is busy |
| the topology check in the SRTLA thread | its CPU rises from 6.2 to 7.4 % of a core with five bonded streams                        |

The opt-in legacy stats routes (`compatibility.legacy_stats_mode`) use the same precomputed O(1)
snapshot indexes and serializers, so they add no SQLite query per request and no linear scan over
streams; they are rate-limited by the same per-IP `Stats` bucket as modern stats. The test suite
exercises them with real plain-SRT and bonded-SRTLA publishers while 16 readers poll concurrently,
and checks access-log redaction.

The rest of a request is HTTP itself: of about 8 µs in the server's own code, 1.4 µs are JSON. Two
threads serve HTTP (`server.control_threads`); at the maximum they are the limit.

## What is not measured yet

- Throughput on dedicated hardware with `tc netem` for loss, jitter and delay.
- 50 publishers + 100 players (the phase 5 criterion).
- The 24/72/168 h soak and long-term RSS drift (the status file records a separate 10-minute run).
- Reordering over physical mobile uplinks beyond the controlled loopback netem baseline (three
  impaired links; recorded in [`IMPLEMENTATION-STATUS.md`](IMPLEMENTATION-STATUS.md)).
- The loopback CPU share at 500 SRTLA groups (`B-06`).

These are measurements that need hardware or a long run, not code. They are tracked in
[`IMPLEMENTATION-STATUS.md`](IMPLEMENTATION-STATUS.md) so no one mistakes an unmeasured claim for a
measured one.
