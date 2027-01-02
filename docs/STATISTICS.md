# Statistics

How the stats are built: where each value comes from, its unit, when it is `null`, and which values
are not measured yet. [`API.md`](API.md) lists the routes; this document describes the bodies.

## Where statistics are served

| Route                                                                              | Auth                                                                                              | Body                                                                              |
| ---------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `GET /stats?key=<stats_key>`                                                       | the stream's stats key, a player's own stats key, or a player key (`api.player_key_as_stats_key`) | `stats.v1`                                                                        |
| `GET /stats?key=<stats_key>&slsstats`                                              | as above                                                                                          | [SLS shape](#sls-shape-slsstats)                                                  |
| `GET /stats?key=<stats_key>&openirlstats`                                          | as above                                                                                          | [OpenIRL shape](#openirl-shape-openirlstats)                                      |
| `GET /stats/{publisher}?key=<stats_key>`                                           | as above, and `{publisher}` must be the key's own publisher                                       | as above                                                                          |
| `GET /stats/{player_id}` (`compatibility.legacy_stats_mode = "legacy_sls_1_5"`)    | none (opt-in compatibility)                                                                       | [legacy SLS 1.5.2](#opt-in-legacy-sls-endpoints) default or `?legacy=1` SLS shape |
| `GET /stats/{publisher_id}` (`compatibility.legacy_stats_mode = "legacy_sls_1_0"`) | none (opt-in compatibility)                                                                       | [legacy SLS 1.0.1](#opt-in-legacy-sls-endpoints) shape                            |
| `GET /api/v1/stats/{publisher}`                                                    | bearer, `read`                                                                                    | `stats.v1`                                                                        |
| `GET /api/v1/stats`                                                                | bearer, `admin`                                                                                   | array of `stats.v1` with `stream_id`, one per active stream                       |
| `GET /metrics`                                                                     | none                                                                                              | Prometheus text, see [`OPERATIONS.md`](OPERATIONS.md#monitoring)                  |

`{publisher}` on the modern keyed route is always the stream's publisher key. The format flags only
need to be present; their value is ignored. With both flags, `slsstats` wins. Any modern selector
(`key`, `slsstats` or `openirlstats`) takes the authenticated modern path even if empty or wrong;
legacy endpoints are used only when none is present and `compatibility.legacy_stats_mode` is
enabled.

Every body is computed when it is requested, from counters the media path updates. The libsrt values
(`rtt_ms`, the `pkt_*` counters except `pkt_dropped_total`, `buffer_ms`, `health`) are sampled from
the publisher's SRT socket each time a bitrate window closes (`limits.bitrate_window`, default 5 s),
so they are `null` or `0` until the first window has closed. `pkt_dropped_total` is a worker counter
and `player_drops` reads the connected players' counters. The worker closes windows only while media
arrives: when no window has closed for three window lengths (measured from connection time before
the first window), `bitrate_kbps` reads `0` and `pkt_loss_rate`, `buffer_ms` and `health` read
`null` until the next window closes. The `_total` counters keep their values. Nothing is cached
between requests, and nothing is stored in the database.

## Rules

1. Only measured values are reported as measurements. A value that cannot be determined is `null`,
   never an invented number.
2. A link that stopped delivering is marked `stale`; its timing values become `null` instead of
   repeating the last sample.
3. The schema is versioned by the `schema` field. Fields are never renamed or given another unit.
   The early 0.1 releases also carried `publisher` and `stream_id`; both were removed because the
   publisher key is a publishing credential and the stream id is internal.

## `stats.v1`

```json
{
  "schema": "stats.v1",
  "bitrate_kbps": 1699,
  "throughput_kbps": 1706,
  "pkt_loss_total": 12,
  "pkt_loss_rate": 0.4,
  "pkt_rcv_drop_total": 0,
  "pkt_dropped_total": 0,
  "pkt_retrans_total": 11,
  "pkt_reorder_distance": 2,
  "pkt_reorder_tolerance": 2,
  "pkt_belated_total": 1,
  "belated_avg_ms": 14.2,
  "rtt_ms": 41.2,
  "latency_ms": 2000,
  "buffer_ms": 1986,
  "uptime_s": 68,
  "players": 1,
  "player_drops": [{ "id": 1, "packets_dropped": 0 }],
  "state": "live",
  "publisher_connected": true,
  "health": 0.99
}
```

| Field                   | Type              | Unit       | Meaning and source                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| ----------------------- | ----------------- | ---------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `schema`                | string            |            | Always `"stats.v1"`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `bitrate_kbps`          | integer or `null` | kbit/s     | Payload bitrate of the current publisher over the **last closed bitrate window** (`limits.bitrate_window`, default 5 s). `null` during initial warm-up and while no publisher is connected. `0` when the connected publisher has not closed a window for three configured window lengths (at least 3 s), measured from connection time before the first window and from the last closed window thereafter.                                                                                                                                                |
| `throughput_kbps`       | integer or `null` | kbit/s     | Average payload bitrate of the current publisher **since it connected**: bytes received × 8 / connected time. `null` in the publisher's first second and without a publisher. It is not a total including duplicates; for SRTLA, duplicates are already removed before the SRT socket.                                                                                                                                                                                                                                                                    |
| `pkt_loss_total`        | integer           | packets    | Packets missing since the current publisher connected, without packets that only arrived out of order, see [Loss](#loss). Most are recovered by retransmission; the ones that are not show up as too-late drops. `0` until the first window has closed.                                                                                                                                                                                                                                                                                                   |
| `pkt_loss_rate`         | number or `null`  | percent    | Missing packets in the **last closed window** as a share of the packets expected in it: lost / (received unique + lost) × 100. `null` before the first window, without a publisher, when the window expected no packets, and when no window has closed for three window lengths.                                                                                                                                                                                                                                                                          |
| `pkt_rcv_drop_total`    | integer           | packets    | Packets libsrt discarded because they arrived after their delivery time (`pktRcvDropTotal`), since the current publisher connected. These are packets a viewer misses. `0` until the first window has closed.                                                                                                                                                                                                                                                                                                                                             |
| `pkt_dropped_total`     | integer           | packets    | Packets the server itself dropped because a worker's buffer pool was exhausted (the worker was behind). Counted per stream since the process started, across publisher reconnects. It does not count libsrt's too-late drops (`pkt_rcv_drop_total`) or packets dropped for a slow player (`player_drops`).                                                                                                                                                                                                                                                |
| `pkt_retrans_total`     | integer           | packets    | Retransmitted packets received since the current publisher connected (`pktRcvRetrans`). Per-link retransmissions are in `links[].retrans_pkts`. `0` until the first window has closed.                                                                                                                                                                                                                                                                                                                                                                    |
| `pkt_reorder_distance`  | integer           | packets    | The largest reorder distance libsrt has seen on the publisher socket (`pktReorderDistance`). `0` until the first window has closed.                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `pkt_reorder_tolerance` | integer           | packets    | How many further packets libsrt currently waits for before it reports a gap as lost (`pktReorderTolerance`). libsrt raises it up to `SRTO_LOSSMAXTTL` when it sees reordered packets and lowers it again when it does not; the server lowers that ceiling at low packet rates, see `ingest.loss_report_max_ms` in [`CONFIGURATION.md`](CONFIGURATION.md#ingest). `0` until the first window has closed.                                                                                                                                                   |
| `pkt_belated_total`     | integer           | packets    | Packets that arrived after libsrt had already acknowledged or delivered their place and were discarded (`pktRcvBelated`), since the current publisher connected. Over SRTLA a second copy of a packet that arrives after the first was acknowledged counts here too, so the value can grow on a healthy redundant uplink with `pkt_loss_total` at `0`. Together with retransmissions (`pkt_retrans_total`) it can hint that gaps were requested before the reordered packet arrived; on its own it proves nothing. `0` until the first window has closed. |
| `belated_avg_ms`        | number or `null`  | ms         | libsrt's smoothed lateness of those packets behind their delivery time (`pktRcvAvgBelatedTime`, IIR with gain 0.2). `null` until the first window has closed and while `pkt_belated_total` is `0`, because libsrt reports `0` then, which is no measurement.                                                                                                                                                                                                                                                                                              |
| `rtt_ms`                | number or `null`  | ms         | libsrt's smoothed round-trip time (`SRT_TRACEBSTATS.msRTT`) of the publisher's SRT socket, read each time a bitrate window closes. `null` without a publisher and until the first window has closed. See [RTT](#rtt).                                                                                                                                                                                                                                                                                                                                     |
| `latency_ms`            | integer           | ms         | The receiver latency negotiated with the current publisher (`SRTO_RCVLATENCY`, the larger of `ingest.latency_ms` and the sender's request). The configured `ingest.latency_ms` only when no publisher is connected or the socket did not report a value.                                                                                                                                                                                                                                                                                                  |
| `buffer_ms`             | integer or `null` | ms         | Timespan of acknowledged data in the receive buffer (`msRcvBuf`). With SRT's timestamp-based delivery this sits near `latency_ms` while the stream is healthy; a value well below it means data arrives late. `null` until the first window has closed, without a publisher, and when no window has closed for three window lengths.                                                                                                                                                                                                                      |
| `uptime_s`              | integer           | s          | Time since the current publisher connected; `0` without a publisher.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `players`               | integer           |            | Players connected right now.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `player_drops`          | array             |            | One entry per connected player, ordered by `id`: `{"id": 1, "packets_dropped": 0}`. `id` is the runtime player session id, the same `id` as in [`/api/v1/sessions`](API.md#sessions); the player's connection key is never included. `packets_dropped` counts packets not sent because that player was behind, since it connected. Empty without players.                                                                                                                                                                                                 |
| `state`                 | string            |            | `reserved` (a publisher passed authentication and is connecting), `live` (a publisher is sending), `draining` (the publisher left, players are kept for `server.publisher_exit_delay` so a reconnect is seamless), `gone` (nothing is connected).                                                                                                                                                                                                                                                                                                         |
| `publisher_connected`   | boolean           |            | `true` only when `state` is `live` and a publisher session exists. The SLS and OpenIRL shapes use it to decide between the online and the offline body.                                                                                                                                                                                                                                                                                                                                                                                                   |
| `links`                 | array             |            | One entry per SRTLA link, see [below](#links). The field is **absent** (not `null`) for a plain SRT publisher and while the stream has no SRTLA group.                                                                                                                                                                                                                                                                                                                                                                                                    |
| `health`                | number or `null`  | 0.0 to 1.0 | Derived from the last closed window, see [Health](#health). `null` whenever `pkt_loss_rate` is `null`.                                                                                                                                                                                                                                                                                                                                                                                                                                                    |

### `links[]`

One entry per link of the SRTLA group the stream is bound to. The SRTLA thread refreshes the
snapshot on every pass of its loop; the API reads the latest one.

```json
{
  "link_id": "0a1b2c3d",
  "state": "active",
  "stale": false,
  "age_ms": 12,
  "uptime_s": 60,
  "throughput_kbps": 1000,
  "unique_kbps": 900,
  "share_pct": 60.0,
  "dup_pkts": 0,
  "retrans_pkts": 3,
  "jitter_ms": 0.4,
  "owd_rel_ms": 0.0,
  "rtt_est_ms": 42.0,
  "rtt_est_method": "keepalive",
  "ack_stride": 10
}
```

| Field             | Type              | Unit    | Meaning and source                                                                                                                                                                                                                                                                                                                                                                                                               |
| ----------------- | ----------------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `link_id`         | string            |         | 8 hex characters, a stable hash of the link's address. The address itself is never exposed.                                                                                                                                                                                                                                                                                                                                      |
| `state`           | string            |         | `active`, or `stale` when no datagram arrived for half of `srtla.receiver.link_timeout` (5 s by default). A link silent for the full `link_timeout` is removed.                                                                                                                                                                                                                                                                  |
| `stale`           | boolean           |         | `true` when `state` is `stale`.                                                                                                                                                                                                                                                                                                                                                                                                  |
| `age_ms`          | integer           | ms      | Time since the last datagram on this link.                                                                                                                                                                                                                                                                                                                                                                                       |
| `uptime_s`        | integer           | s       | Time since the link joined the group.                                                                                                                                                                                                                                                                                                                                                                                            |
| `throughput_kbps` | integer or `null` | kbit/s  | SRT data rate of this link over its last completed window of at least one second, duplicates included. Only updates when data arrives. `null` while stale.                                                                                                                                                                                                                                                                       |
| `unique_kbps`     | integer or `null` | kbit/s  | The part of `throughput_kbps` this link delivered first, over the same window: a sequence number counts only on the link where it arrived first, a copy on another link does not. Deduplication is bounded to 1024 sequence numbers per group, so a number that left the window is not attributed; a new SRT session on a retained group re-anchors it (after its SRT handshake). `null` while stale or before the first window. |
| `share_pct`       | number or `null`  | percent | This link's share of the group's first-delivered bytes in the last completed share window, in percent. The window is common to all links of the group and at least one second long, so the shares are ratios of one interval. A link that joined inside the window gets no share for it, but its bytes still count in the denominator. `null` while stale or until the first window closed.                                      |
| `dup_pkts`        | integer           | packets | SRT data packets whose 31-bit sequence number was already seen among the last 1024 on this link.                                                                                                                                                                                                                                                                                                                                 |
| `retrans_pkts`    | integer           | packets | Packets the sender marked as retransmissions.                                                                                                                                                                                                                                                                                                                                                                                    |
| `jitter_ms`       | number or `null`  | ms      | Inter-arrival jitter of SRT data packets (RFC 3550 EWMA, gain 1/16). It measures arrival-spacing variation, not network delay. `null` while stale.                                                                                                                                                                                                                                                                               |
| `owd_rel_ms`      | number or `null`  | ms      | One-way delay relative to the fastest link of the group, from the timestamp in the sender's KEEPALIVE. It is not an absolute delay. `null` while stale or without a timestamped KEEPALIVE.                                                                                                                                                                                                                                       |
| `rtt_est_ms`      | number or `null`  | ms      | The RTT **the sender reported** in an extended KEEPALIVE. The receiver cannot measure a per-link RTT itself. `null` while stale or when the sender sends only plain KEEPALIVEs.                                                                                                                                                                                                                                                  |
| `rtt_est_method`  | string or `null`  |         | `"keepalive"` when `rtt_est_ms` is set, otherwise `null`.                                                                                                                                                                                                                                                                                                                                                                        |
| `ack_stride`      | integer           | packets | Data packets per SRTLA ACK. `10` normally; above 10 means the ACK throttle demoted the link (see [`SRTLA.md`](SRTLA.md#ack-throttle)).                                                                                                                                                                                                                                                                                           |

Per-link packet loss is not reported: the sender spreads packets over the links however it likes, so
a gap on one link is not a loss.

### Loss

libsrt's own loss counter (`pktRcvLossTotal`) goes up by every gap in the sequence numbers and is
not taken back when the packets arrive a moment later. Over SRTLA the links have different delays,
so it can report 30 % loss on a stream that misses nothing. A packet that is really missing is
either retransmitted or dropped as too late, so `pkt_loss_total` adds up:

- retransmissions received (`pktRcvRetrans`), minus every surplus copy of a packet that arrived more
  than once, because then the retransmission was not needed, and
- packets dropped as too late (`pktRcvDropTotal`).

It is never higher than `pktRcvLossTotal`. `pkt_loss_rate`, `health`, and the loss fields of the SLS
shapes follow from it.

- A missing packet counts when its retransmission arrives or when it is dropped, not when the gap
  opens.
- Packets repaired by SRT FEC without a retransmission do not count.
- libsrt does not tell a surplus copy from a packet that arrived after it was dropped as too late.
  While packets are dropped, recovered losses of the same window can be missing from the count, at
  most one per dropped packet.
- A sender that deliberately sends packets twice over different links hides recovered losses;
  packets a viewer misses still count.

### Health

`health` is a policy, not a measurement. It starts at 1.0 and loses up to half for each of two
signals of the last closed window:

- **Loss:** `pkt_loss_rate` / 20 %, capped at 0.5. Lost packets can still be recovered by
  retransmission, so loss alone never drives health below 0.5.
- **Too-late drops:** the share of packets libsrt dropped because they arrived after their delivery
  time (the window's increase in `pkt_rcv_drop_total`, libsrt's `pktRcvDrop`, same base as the loss
  rate) / 2 %, capped at 0.5. These are the packets a viewer misses.

So 0 % loss gives 1.0, 4 % loss without drops 0.9, 20 % loss and 2 % drops 0.0. The receive buffer
is not an input, because with timestamp-based delivery it holds about the latency by design. The
thresholds are `HEALTH_LOSS_FULL_PCT` and `HEALTH_DROP_FULL_PCT` in `crates/server/src/stats.rs`.

### RTT

`rtt_ms` comes from libsrt on the server's receiving socket, which times the SRT ACK/ACKACK exchange
with the sender.

- **Plain SRT:** the round trip between sender and server.
- **SRTLA:** the publisher socket sits on the loopback listener behind the SRTLA receiver, but the
  SRT ACKs it sends are fanned out to every link and the sender's ACKACK comes back over one of
  them. The value therefore covers the mobile path, roughly the round trip of the fastest link, not
  only loopback.

`links[].rtt_est_ms` is a different value: what the sender itself reports per link.

## SLS shape (`&slsstats`)

The classic SLS body, the one NOALBS' `SrtLiveServer` adapter reads. The publisher entry uses the
fixed key `live`, which is what NOALBS is configured with.

```json
{
  "status": "ok",
  "publishers": {
    "live": {
      "bitrate": 1699,
      "pktRcvLoss": 12,
      "pktRcvDrop": 0,
      "bytesRcvLoss": 0,
      "bytesRcvDrop": 0,
      "mbpsRecvRate": 1.699,
      "rtt": 41.2,
      "msRcvBuf": 1986,
      "mbpsBandwidth": 1.706,
      "throughput": 1706,
      "uptime": 68,
      "latency": 2000,
      "status": "ok"
    }
  }
}
```

| SLS field       | From `stats.v1`          | When unknown |
| --------------- | ------------------------ | ------------ |
| `bitrate`       | `bitrate_kbps`           | `0`          |
| `pktRcvLoss`    | `pkt_loss_total`         |              |
| `pktRcvDrop`    | `pkt_rcv_drop_total`     |              |
| `bytesRcvLoss`  | always `0`               |              |
| `bytesRcvDrop`  | always `0`               |              |
| `mbpsRecvRate`  | `bitrate_kbps` / 1000    | `null`       |
| `rtt`           | `rtt_ms`                 | `null`       |
| `msRcvBuf`      | `buffer_ms`              | `0`          |
| `mbpsBandwidth` | `throughput_kbps` / 1000 | `null`       |
| `throughput`    | `throughput_kbps`        | `0`          |
| `uptime`        | `uptime_s`               |              |
| `latency`       | `latency_ms`             |              |
| `status`        | always `"ok"`            |              |

When `publisher_connected` is `false`:

```json
{ "status": "ok", "message": "Publisher is currently not streaming", "publishers": {} }
```

NOALBS' `SrtLiveServer` adapter needs `rtt` to be a number. It is `null` in the first bitrate window
after a publisher connects (5 s by default), so the adapter can treat a freshly connected stream as
offline for that long.

## OpenIRL shape (`&openirlstats`)

OpenIRL's default body, the one NOALBS' `OpenIRL` adapter reads.

```json
{
  "status": "ok",
  "publisher": {
    "dropped_pkts": 0,
    "rtt": 41.2,
    "buffer": 1986,
    "bitrate": 1699,
    "throughput": 1706,
    "uptime": 68,
    "latency": 2000,
    "peers": [
      {
        "connection_id": "0a1b2c3d",
        "bitrate": 1000,
        "throughput": 1000,
        "jitter": 0.4,
        "uptime": 60
      }
    ]
  }
}
```

| OpenIRL field           | From `stats.v1`                                       | When unknown  |
| ----------------------- | ----------------------------------------------------- | ------------- |
| `dropped_pkts`          | `pkt_rcv_drop_total`                                  |               |
| `rtt`                   | `rtt_ms`                                              | field omitted |
| `buffer`                | `buffer_ms`                                           | `0`           |
| `bitrate`               | `bitrate_kbps`                                        | `0`           |
| `throughput`            | `throughput_kbps`                                     | `0`           |
| `uptime`                | `uptime_s`                                            |               |
| `latency`               | `latency_ms`, capped at 65535                         |               |
| `peers[].connection_id` | `links[].link_id`                                     |               |
| `peers[].bitrate`       | `links[].unique_kbps`, else `links[].throughput_kbps` | `0`           |
| `peers[].throughput`    | `links[].throughput_kbps`                             | `0`           |
| `peers[].jitter`        | `links[].jitter_ms`                                   | `0`           |
| `peers[].uptime`        | `links[].uptime_s`                                    |               |

`peers` is omitted for a plain SRT publisher. When `publisher_connected` is `false` the `publisher`
object is absent, which is how the adapter detects offline:

```json
{ "status": "ok", "message": "Publisher is currently not streaming" }
```

That offline body, with HTTP 200, is exactly what SLS 1.5.2 answers (`generate_json_for_publisher`):
it sets `status` to `ok` before looking for the publisher, so the message is not an error status.
The SLS shape keeps its own offline body above.

## Opt-in legacy SLS endpoints

When `compatibility.legacy_stats_mode` is `legacy_sls_1_5` or `legacy_sls_1_0`, the legacy routes
serve the exact reference field sets below. They are **unauthenticated opt-in compatibility
endpoints**: anyone who knows or guesses a player key, publisher key or stored alias can read that
stream's stats. Restrict the API port or proxy, keep `api.rate_limit_stats` enabled, and prefer the
authenticated modern routes. As in the original SLS servers, the path after `/stats/` is
percent-decoded exactly once (so `%2F` and `/` name the same ID; double encoding, traversal,
backslashes, whitespace and empty/dot segments are rejected), and every legacy answer including 404
and 429 carries `Access-Control-Allow-Origin: *`; an `OPTIONS` preflight answers 204. Modern
selectors and all other routes send no CORS headers. The modern `&slsstats` and `&openirlstats`
flags above stay byte-for-byte unchanged; for example `&openirlstats` omits an unknown `rtt` and
does not apply SRTLA totals, while the legacy SLS 1.5.2 route does both. The legacy `reset`
parameter is ignored so a public request cannot reset modern cumulative counters.

### SLS 1.5.2 (`legacy_stats_mode = "legacy_sls_1_5"`)

`GET /stats/{player_id}` resolves an exact player key (even while the publisher is offline) or,
while connected, a publisher key or a stored alias (the old publisher id). The default body matches
SLS 1.5.2 `create_json_stats_for_publisher`:

| Field          | From `stats.v1`                                                                                                                                                                                   | When unknown                 |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| `dropped_pkts` | `pkt_rcv_drop_total`                                                                                                                                                                              |                              |
| `rtt`          | `rtt_ms`                                                                                                                                                                                          | `0.0` (always a JSON number) |
| `buffer`       | `buffer_ms`                                                                                                                                                                                       | `0`                          |
| `bitrate`      | `bitrate_kbps`, overridden by the sum of `peers[].bitrate` when SRTLA peers exist                                                                                                                 | `0`                          |
| `throughput`   | libsrt `mbpsRecvRate` × 1000 (cached with the last closed window), overridden by the sum of `peers[].throughput` when SRTLA peers exist                                                           | `0`                          |
| `uptime`       | `uptime_s`                                                                                                                                                                                        |                              |
| `latency`      | `latency_ms`, capped at 65535                                                                                                                                                                     |                              |
| `peers[]`      | `links[]`; fields `connection_id`, `bitrate` (`unique_kbps` else `throughput_kbps`), `throughput` (`throughput_kbps`), `jitter` (`jitter_ms`), `uptime` (`uptime_s`), with `0`/`0.0` when unknown | omitted for plain SRT        |

`GET /stats/{player_id}?legacy=1` (only the exact value `1`) returns the deprecated classic SLS body
and adds `Deprecation: true` and the `Warning: 299` header. Its fixed `publishers.live` object has
exactly these camelCase numeric fields:

| Field           | From `stats.v1`                                                                          | When unknown |
| --------------- | ---------------------------------------------------------------------------------------- | ------------ |
| `pktRcvLoss`    | `pkt_loss_total`                                                                         |              |
| `pktRcvDrop`    | `pkt_rcv_drop_total`                                                                     |              |
| `bytesRcvLoss`  | libsrt `byteRcvLossTotal` (including headers), reduced like `pkt_loss_total`             | `0`          |
| `bytesRcvDrop`  | libsrt `byteRcvDropTotal` (estimated dropped bytes), cached at the last closed window    | `0`          |
| `mbpsRecvRate`  | libsrt `mbpsRecvRate` (Mbit/s), cached at the last closed window                         | `0.0`        |
| `rtt`           | `rtt_ms`                                                                                 | `0.0`        |
| `msRcvBuf`      | `buffer_ms`                                                                              | `0`          |
| `mbpsBandwidth` | libsrt `mbpsBandwidth` (estimated bandwidth in Mbit/s), cached at the last closed window | `0.0`        |
| `bitrate`       | `bitrate_kbps`                                                                           | `0`          |
| `throughput`    | libsrt `mbpsRecvRate` × 1000 (kbit/s, truncated like the historical `uint32_t` cast)     | `0`          |
| `uptime`        | `uptime_s`                                                                               |              |
| `latency`       | `latency_ms`, capped at 65535                                                            |              |

The legacy object has no `peers` and no inner `status`. A known player key with no connected
publisher answers HTTP 200 with
`{"status":"ok","message":"Publisher is currently not streaming","publishers":{}}`; an unknown
player, an offline direct publisher, or an unsafe path answers HTTP 404
`{"status":"error","message":"Invalid player key"}`.

### SLS 1.0.1 (`legacy_stats_mode = "legacy_sls_1_0"`)

`GET /stats/{publisher_id}` resolves an exact stored legacy publisher alias for an active stream (in
the in-memory digest index, independent of alias authentication) or a canonical publisher key. The
single `publishers` entry is keyed by the requested ID (the canonical key only if that was
requested), and has exactly ten camelCase fields matching SLS 1.0.1
`create_json_stats_for_publisher`:

| Field           | From `stats.v1`                                             | When unknown |
| --------------- | ----------------------------------------------------------- | ------------ |
| `pktRcvLoss`    | `pkt_loss_total`                                            |              |
| `pktRcvDrop`    | `pkt_rcv_drop_total`                                        |              |
| `bytesRcvLoss`  | libsrt `byteRcvLossTotal`, reduced like `pkt_loss_total`    | `0`          |
| `bytesRcvDrop`  | libsrt `byteRcvDropTotal`, cached at the last closed window | `0`          |
| `mbpsRecvRate`  | libsrt `mbpsRecvRate`, cached at the last closed window     | `0.0`        |
| `rtt`           | `rtt_ms`                                                    | `0.0`        |
| `msRcvBuf`      | `buffer_ms`                                                 | `0`          |
| `mbpsBandwidth` | libsrt `mbpsBandwidth`, cached at the last closed window    | `0.0`        |
| `bitrate`       | `bitrate_kbps`                                              | `0`          |
| `uptime`        | `uptime_s`                                                  |              |

There is no `throughput`, `latency`, `peers` or inner `status`. A known stream whose publisher is
offline and any unknown safe path answer HTTP 200 `{"status":"ok","publishers":{}}`. An unsafe path
answers HTTP 404 `{"status":"error"}`. Lookup is O(1) in `AuthSnapshot`; no per-request SQLite
query, libsrt call or media-path lookup is added. The byte-loss, byte-drop, receive-rate and
bandwidth values come from the existing cached `SrtSample` refreshed when a bitrate window closes;
before the first closed window the numeric legacy defaults are `0`/`0.0`, matching the field type
contract. `pktRcvLoss` is `pkt_loss_total` (see [Loss](#loss)), `bytesRcvLoss` is reduced by the
same share, and `pktRcvDrop` is the cumulative libsrt drop total sampled in that cache. `stats.v1`
itself is unchanged.

## Errors on `/stats`

On the modern routes, a missing key, a wrong key, an unknown stream and, on
`/stats/{publisher}?key=`, a key that belongs to another publisher all answer the same:

```text
HTTP/1.1 404 Not Found
{"status":"error"}
```

A 401 would confirm that a publisher exists, so the modern routes never send one. Ten different
wrong stats keys from one address within ten minutes block that address for a minute; while blocked,
it gets the same 404 with a short valid key that is new to its network, see
[`API.md`](API.md#authentication). Over `api.rate_limit_stats` (300 requests per minute per IP by
default) the answer is 429 with `Retry-After: 1`, for modern and legacy stats requests alike (same
per-IP bucket). Legacy `legacy_sls_1_5` invalid player/unsafe path answers 404 with
`{"status":"error","message":"Invalid player key"}`; `legacy_sls_1_0` unsafe path answers 404
`{"status":"error"}`. Legacy offline/unknown responses stay HTTP 200 as documented above. When
`legacy_stats_mode = "disabled"` (the default), a request without a modern selector returns the same
404 `{"status":"error"}`.
