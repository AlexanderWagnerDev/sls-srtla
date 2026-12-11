<!-- SPDX-License-Identifier: MIT -->
# HTTP API

Two shapes live side by side:

- `/api/v1/...` — the server's own REST API, bearer-authenticated.
- `/stats?key=<stats_key>` — one SLS-compatible route for NOALBS.

Plus `/healthz`, `/readyz` and `/metrics`.

## Authentication

`Authorization: Bearer <api_key>`, where the key starts with `ak_`. Keys are
stored as SHA-256 hex and compared in constant time. Permissions are ordered:
`read` < `write` < `admin`.

The first start prints an admin key to stderr, once. `database.admin_key_file`
reads it from a file instead, for a secret mount.

Ten failed authentications from one address within a minute block that address for
a minute. SRT handshakes, stats requests and API calls count separately, so an
attacker hammering the API cannot lock out a sender.

## Errors

RFC 9457 `application/problem+json`:

```json
{"type":"about:blank","title":"not found","status":404,"detail":"stream does not exist"}
```

| Status | When |
|---|---|
| 400 | Invalid request body or parameters. |
| 401 | No token, or an unknown token. |
| 403 | The token lacks the required permission. |
| 404 | The resource does not exist. |
| 409 | A publisher key already exists. |
| 429 | Rate limited, or too many failed authentications. |
| 500 | Internal error. |
| 503 | Draining, or the database is unavailable. |

## Server

### `GET /healthz`

No authentication. Returns 200 while serving, 503 while draining.

```json
{"status":"ok","version":"0.1.0","libsrt":"1.5.7","schema":"stats.v1","uptime_s":68}
```

### `GET /readyz`

No authentication. 200 `ready` only when the database answers and the server is
not draining; 503 otherwise. Use this for load-balancer readiness.

### `GET /metrics`

No authentication. Prometheus text format, version 0.0.4. Every metric has a
`HELP` and a `TYPE` line. Labels are numeric stream ids, never user input.

### `GET /api/v1/server`

Requires `read`. Version, libsrt version, uptime, limits, listener addresses and
SRTLA group counts.

## Streams

A stream is a publisher definition with its player keys.

### `GET /api/v1/streams`

Requires `read`. Returns every active definition with its runtime state.

```json
[{"id":1,"publisher_key":"live_hsgif789","name":"Feed 1","description":null,
  "stats_key_hint":"7f3a","max_bitrate_kbps":null,"max_players":null,
  "takeover":1,"active":true,"player_keys":["play_feed1"],
  "state":"live","players":1}]
```

`state` is `reserved`, `live`, `draining` or `gone`.

### `POST /api/v1/streams`

Requires `write`. The `stats_key` is returned exactly once.

```json
{"name":"Feed 1","player_keys":["play_feed1"],
 "max_bitrate_kbps":8000,"max_players":4,"takeover":1,
 "passphrase":"optional-srt-passphrase"}
```

Every key has a fixed prefix, whether the server generates it or you supply it:

| Field | Prefix | Omitted | Supplied |
|---|---|---|---|
| `publisher_key` | `live_` | generated, `live_` + 26 base32 characters | must start with `live_`, at least one character after it |
| `player_keys` | `play_` | one key is generated; send `[]` for no players | each must start with `play_`, at least one character after it |
| `stats_key` | `sts_` | generated, `sts_` + 52 base32 characters | must start with `sts_`, at least 8 characters after it |

A supplied key must be one token (see
[stream keys](CONFIGURATION.md#stream-keys)); a path, whitespace or `, # ? &` is
rejected with 400, and so is a key without its prefix. A publisher key, player key
or stats key that another stream already uses answers 409. The request is checked
before anything is written, so a rejected request creates nothing.

```json
{"publisher_key":"live_myown123","stats_key":"sts_mystatskey1",
 "player_keys":["play_myown123"]}
```

`passphrase` is stored per stream, encrypted, and returned by `GET`. It does **not**
configure the listener: the SRT passphrase is one secret per listening port
(`ingest.passphrase`), because libsrt does the key exchange before a stream is known.
A value here is stored and returned, but it does not gate the handshake. Use
`ingest.passphrase` or `SLS_INGEST_PASSPHRASE` for that.

```json
{"id":1,"publisher_key":"live_hsgif789",
 "stats_key":"sts_…","player_keys":["play_feed1"]}
```

`takeover`: `0` never, `1` same source IP, `2` always.

### `GET /api/v1/streams/{id}`

Requires `read`.

### `PATCH /api/v1/streams/{id}`

Requires `write`. Any subset of `name`, `description`, `max_bitrate_kbps`,
`max_players`, `takeover`, `passphrase`. Send `null` to clear a value.

### `DELETE /api/v1/streams/{id}`

Requires `admin`. Deactivates the stream, drops its player keys and kicks the
publisher.

### `POST /api/v1/streams/{id}/players`

Requires `write`. Replaces the player key list. Each key must start with `play_`
and follow the same token rules; a key that belongs to another stream answers 409.
Send `{}` (no `player_keys` field) to replace the list with one generated key.

```json
{"player_keys":["play_feed1","play_feed1-low"]}
```

### `POST /api/v1/streams/{id}/rotate-stats-key`

Requires `write`. The new key is returned once; the old one stops working
immediately. Without a body the server generates the key. To set your own, send
it; it must start with `sts_` followed by at least 8 characters, and must not be
used by another stream (409).

```json
{"stats_key":"sts_mystatskey2"}
```

```json
{"id":1,"stats_key":"sts_…"}
```

## Sessions

### `GET /api/v1/sessions`

Requires `read`. Live publishers and players.

### `GET /api/v1/sessions/{id}`

Requires `read`. One stream's session.

### `POST /api/v1/sessions/{id}/kick`

Requires `write`. Closes the publisher and every player of the stream.

### `POST /api/v1/sessions/{id}/players/{player}/kick`

Requires `write`. Closes one player.

## Statistics

### `GET /api/v1/stats/{publisher}`

Requires `read`. `stats.v1` for one stream. Only measured values are reported;
anything unknown is `null`, never `0`.

### `GET /api/v1/stats`

Requires `admin`. Every stream.

## The stats route (`/stats`)

### `GET /stats?key=<stats_key>`

No bearer token. The key is the stream's own `sts_…` key in the query string.
Without a flag the body is `stats.v1`, this server's own format, the one a new
stats client would be written against:

```json
{"schema":"stats.v1","publisher":"live_hsgif789","stream_id":1,
 "bitrate_kbps":1699,"throughput_kbps":1706,"pkt_loss_total":0,
 "pkt_loss_rate":0.0,"pkt_dropped_total":0,"pkt_retrans_total":0,
 "pkt_reorder_distance":0,"rtt_ms":41.2,"latency_ms":2000,"buffer_ms":120,
 "uptime_s":68,"players":1,"state":"live","publisher_connected":true,
 "health":0.9}
```

`&slsstats` returns the classic SLS shape instead, the one NOALBS'
`SrtLiveServer` adapter reads:

```json
{"status":"ok","publishers":{"live_hsgif789":{
  "bitrate":1699,"pktRcvLoss":0,"pktRcvDrop":0,"bytesRcvLoss":0,
  "bytesRcvDrop":0,"mbpsRecvRate":1.7,"rtt":41.2,"msRcvBuf":120,
  "mbpsBandwidth":8.4,"throughput":1706,"uptime":68,"latency":120}}}
```

Offline publisher in the SLS shape:

```json
{"status":"ok","message":"Publisher is currently not streaming","publishers":{}}
```

`&openirlstats` returns OpenIRL's default shape, the one NOALBS' `OpenIRL`
adapter reads:

```json
{"status":"ok","publisher":{"dropped_pkts":0,"rtt":41.2,"buffer":120,
 "bitrate":1699,"throughput":1706,"uptime":68,"latency":2000,
 "peers":[{"connection_id":"0a1b2c3d","bitrate":900,"throughput":1000,
 "jitter":0.4,"uptime":60}]}}
```

`peers` appears only for an SRTLA publisher. If both flags are given,
`slsstats` wins. Both flags work on `/stats/{publisher}` too.

For NOALBS today, use a flag: `SrtLiveServer` needs `&slsstats` plus the
`publisher` key, `OpenIRL` needs `&openirlstats` and no publisher field.
These are compatibility formats, not native NOALBS support or proof of
end-to-end compatibility. See [NOALBS integration plan](NOALBS-INTEGRATION.md).
Existing NOALBS adapters may log the full stats URL on errors; treat their logs
as sensitive.

**With the default `api.require_stats_key = true`, without a valid key the answer is 404, not 401.** A 401 would confirm that a
publisher exists. A wrong key and an unknown stream are indistinguishable.

This deliberately differs from SLS, which serves `/stats` without authentication
and returns the connected publisher for a player key. Setting
`api.require_stats_key = false` explicitly exposes the aggregate SLS response on
`/stats` regardless of the requested format; it is not appropriate for a
public endpoint or native NOALBS integration.

### `GET /stats/{publisher}?key=<stats_key>`

The same body when `{publisher}` is the one that owns the key; 404 otherwise.

## API keys

### `GET /api/v1/api-keys`

Requires `admin`. Names, permissions and last use. The keys themselves are never
listed.

### `POST /api/v1/api-keys`

Requires `admin`. The key is returned once.

```json
{"name":"panel","permissions":"write"}
```

### `DELETE /api/v1/api-keys/{id}`

Requires `admin`. A key cannot delete itself, so an operator cannot lock
themselves out with one request.

## Webhooks

### `GET /api/v1/webhooks`

Requires `read`.

### `POST /api/v1/webhooks`

Requires `admin`.

```json
{"url":"http://127.0.0.1:9000/hook","events":"stream.live,stream.offline","secret":"hmac-key"}
```

Events: `publisher.connected`, `publisher.disconnected`, `player.connected`,
`player.disconnected`, `stream.live`, `stream.offline`, `srtla.link.up`,
`srtla.link.down`, `server.shutdown`, or `*`.

**The URL must be `http://`.** The build has no TLS client, so accepting an `https`
URL would mean accepting a subscription that never delivers anything. Point the
webhook at a local relay that terminates TLS. See [`OPERATIONS.md`](OPERATIONS.md).

Delivery carries `X-Timestamp` and `X-Signature: sha256=<hex>` over
`"<timestamp>.<body>"`, so a receiver can reject a replay.

### `DELETE /api/v1/webhooks/{id}`

Requires `admin`.

## Reading logs safely

Every log line, error message and metric label passes the request path through
`redacted_url()`, which strips the query string. A stats key can never reach a log.
