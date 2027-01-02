# HTTP API

Two shapes live side by side:

- `/api/v1/...` — the server's own REST API, bearer-authenticated.
- `/stats?key=<stats_key>` — one SLS-compatible route for NOALBS.

Plus `/healthz`, `/readyz` and `/metrics`. With `compatibility.legacy_stats_mode` enabled,
`/stats/{...}` additionally serves the opt-in legacy SLS 1.5.2 or 1.0.1 endpoints described below.

What each statistics field means, where it comes from and which values are not measured yet is in
[`STATISTICS.md`](STATISTICS.md).

## Authentication

`Authorization: Bearer <api_key>`, where the key starts with `ak_`. Keys are stored as HMAC-SHA-256
under the server's hashing secret (`streams.hashkey`, see
[`CONFIGURATION.md`](CONFIGURATION.md#database)) and compared in constant time. An API key imported
from SLS is accepted against its old SHA-256 hash once; that first use replaces the stored hash with
the keyed one. Permissions are ordered: `read` < `write` < `admin`.

The first start prints an admin key to stderr, once. `database.admin_key_file` reads it from a file
instead, for a secret mount.

Ten different wrong keys from one address within ten minutes block that address for one minute.
Until the ten minutes are over, each further wrong key blocks it again. A device that repeats one
outdated key counts once and does not block its address.

Valid keys with 12 or more characters (not counting a prefix such as `live_`) keep working during
the block, whether the server generated them or you chose them. A shorter key such as `myfeed` can
be guessed: it works during a block only from a network (IPv4 /24, IPv6 /48) where it worked in the
last 30 days, and since the last restart. The values are the defaults of
[`[auth]`](CONFIGURATION.md#auth). SRT handshakes, stats requests and API calls count separately, so
an attacker hammering the API cannot lock out a sender.

## Legacy compatibility (off by default)

Two restart-level settings under `[compatibility]` are opt-in and disabled by default:
`legacy_publisher_aliases = false` keeps stored path-based publisher aliases from authenticating,
and `legacy_stats_mode = "disabled"` keeps the legacy SLS 1.5.2/1.0.1 stats paths returning 404. An
empty or missing `[compatibility]` table is valid. See
[`CONFIGURATION.md`](CONFIGURATION.md#compatibility), [`API.md`](API.md), and
[`STATISTICS.md`](STATISTICS.md) for endpoints, shapes and security notes.

## Errors

RFC 9457 `application/problem+json`:

```json
{ "type": "about:blank", "title": "not found", "status": 404, "detail": "stream does not exist" }
```

| Status | When                                                                                      |
| ------ | ----------------------------------------------------------------------------------------- |
| 400    | Invalid request body or parameters.                                                       |
| 401    | No token, or an unknown token.                                                            |
| 403    | The token lacks the required permission.                                                  |
| 404    | The resource does not exist.                                                              |
| 409    | A publisher, player, stats or alias key is already used, or a credential conflict exists. |
| 429    | Rate limited, or too many failed authentications.                                         |
| 413    | The request body is larger than `api.max_body_bytes`.                                     |
| 500    | Internal error.                                                                           |
| 503    | Draining, or the database is unavailable.                                                 |

## Server

### `GET /healthz`

No authentication. Returns 200 while serving, 503 while draining.

```json
{ "status": "ok", "version": "0.2.0", "libsrt": "1.5.7", "schema": "stats.v1", "uptime_s": 68 }
```

### `GET /readyz`

No authentication. 200 `ready` only when the database answers, the SRTLA receiver works (if enabled)
and the server is not draining; 503 otherwise. Use this for load-balancer readiness.

### `GET /metrics`

No authentication. Prometheus text format, version 0.0.4. Every metric has a `HELP` and a `TYPE`
line. Labels are numeric stream ids, never user input.

### `GET /api/v1/server`

Requires `read`. Version, libsrt version, uptime, limits, listener addresses and SRTLA group counts.

```json
{
  "version": "0.2.0",
  "libsrt": "1.5.7",
  "schema": "stats.v1",
  "uptime_s": 68,
  "draining": false,
  "limits": {
    "max_streams": 256,
    "max_players_per_stream": 0,
    "max_players_total": 0,
    "max_sessions_per_player_key": 5,
    "max_bitrate_kbps": 0
  },
  "srt": { "ingest": "0.0.0.0:4001", "egress": "0.0.0.0:4000", "latency_ms": 120 },
  "srtla": { "enabled": true, "groups": 1, "links": 3, "listen": "0.0.0.0:5000" },
  "capabilities": {
    "legacy_publisher_aliases": { "supported": true, "enabled": false },
    "legacy_stats": { "supported": true, "enabled": false, "mode": "disabled" }
  }
}
```

`srtla` is `null` when the SRTLA receiver is disabled. `capabilities` is the feature-detection
contract for clients: `supported` means the build implements the feature, and `enabled` reflects the
restart-level configuration. `legacy_publisher_aliases.enabled` mirrors
`compatibility.legacy_publisher_aliases`; `legacy_stats.enabled` is `true` only when `mode` is
`legacy_sls_1_5` or `legacy_sls_1_0` (the configured `compatibility.legacy_stats_mode` string).
Clients must not infer this from the version number; an older server omits the objects. Panels show
legacy stats URLs only for a reported enabled mode and offer the modern authenticated URLs as the
recommended default.

## Streams

A stream is a publisher definition with its player keys.

### `GET /api/v1/streams`

Requires `read`. Returns every active definition with its runtime state.

```json
[
  {
    "id": 1,
    "publisher_key": "live_hsgif789",
    "name": "Feed 1",
    "description": null,
    "stats_key_hint": "7f3a",
    "max_bitrate_kbps": null,
    "takeover": 1,
    "active": true,
    "player_keys": ["play_feed1"],
    "player_stats_key_hints": [{ "player_key": "play_feed1", "stats_key_hint": "9c1d" }],
    "state": "live",
    "players": 1
  }
]
```

`state` is `reserved`, `live`, `draining` or `gone` (see [`STATISTICS.md`](STATISTICS.md#statsv1));
`players` is the number connected right now. `stats_key_hint` is the first four characters of the
stats key, after `sts_` if it has one; the key itself is never returned again.
`player_stats_key_hints` gives the same hint for each player's own stats key.

A caller with a `read` key gets every `publisher_key` and `player_key` masked, as in `live_hsgi…`,
here and under [sessions](#sessions): whoever has the full key can publish or play. `write` and
`admin` keys see them in full. [`privacy.keys`](CONFIGURATION.md#privacy) `= "full"` shows them in
full to `read` keys too. Identify a stream by its `id`, not by its key.

### `POST /api/v1/streams`

Requires `write`. Answers 201. The `stats_key` is returned exactly once.

```json
{
  "name": "Feed 1",
  "player_keys": ["play_feed1"],
  "max_bitrate_kbps": 8000,
  "takeover": 1,
  "passphrase": "optional-srt-passphrase",
  "publisher_aliases": ["srt-handy/live_123456"]
}
```

Omit a key to have it generated; generated keys always carry their prefix. Supply a key to use your
own; it needs no prefix:

| Field               | Omitted                                                  | Supplied                                                 |
| ------------------- | -------------------------------------------------------- | -------------------------------------------------------- |
| `publisher_key`     | generated, `live_` + 26 base32 characters                | any token                                                |
| `player_keys`       | one key is generated, `play_…`; send `[]` for no players | any tokens                                               |
| `stats_key`         | generated, `sts_` + 52 base32 characters                 | any token of at least 8 characters, without `+` or `%`   |
| `publisher_aliases` | none                                                     | up to 64 legacy aliases per stream, validated separately |

An entry of `player_keys` is either the player key itself or an object
`{"player_key":"play_feed1","stats_key":"sts_…"}`. Every player gets its own stats key: the supplied
one, or a generated `sts_…`. All of them are shown once in the `player_stats_keys` map of the
answer.

A supplied key must be one token (see [stream keys](CONFIGURATION.md#stream-keys)) of at most 256
bytes in UTF-8; a longer key, a path, whitespace or `, # ? &` is rejected with 400. A publisher key,
player key or stats key that another stream already uses answers 409. The request is checked before
anything is written, so a rejected request creates nothing. Optional `publisher_aliases` are stored
in the same transaction as the stream and its players; an invalid, duplicate or conflicting alias
rolls the whole request back. Aliases wait in storage until `compatibility.legacy_publisher_aliases`
is enabled, and never replace the canonical publisher key.

```json
{ "publisher_key": "myfeed", "stats_key": "mystatskey1", "player_keys": ["myfeed-watch"] }
```

`passphrase` is stored per stream, encrypted. It is never returned: `GET` does not show it. A
publisher of this stream must use it: the listen hook sets it on the connection before libsrt's key
exchange, in place of `ingest.passphrase`, and refuses an unencrypted caller even where
`ingest.allow_unencrypted` is `true`. A stream without one uses `ingest.passphrase`. It must be
10..79 bytes (libsrt's limit); an empty string or `null` clears it.

```json
{
  "id": 1,
  "publisher_key": "live_hsgif789",
  "stats_key": "sts_…",
  "player_keys": ["play_feed1"],
  "player_stats_keys": { "play_feed1": "sts_…" }
}
```

`takeover`: `0` never, `1` same source IP, `2` always.

### `GET /api/v1/streams/{id}`

Requires `read`. One stream in the same shape as the list.

### `PATCH /api/v1/streams/{id}`

Requires `write`. Any subset of `name`, `description`, `max_bitrate_kbps`, `takeover`, `passphrase`.
Send `null` to clear a value. Changing or clearing `passphrase` disconnects the running publisher;
players stay connected. Answers with the updated stream.

### `DELETE /api/v1/streams/{id}`

Requires `admin`. Deactivates the stream, drops its player keys and legacy publisher aliases, and
kicks the publisher. Answers 204. Recreating a stream with the same publisher key never reactivates
aliases revoked with the old one.

### `GET /api/v1/publisher-aliases`

Requires `read`. Returns all stored aliases of active streams in one flat list, ordered by
`stream_id` then numeric alias `id`, so a panel does not need one request per stream (N+1). Only
`stream_id`, `id`, the masked `alias_hint` and `created_at` are returned; full aliases and their
HMAC-SHA-256 digests are never exposed.

```json
[
  { "stream_id": 7, "id": 11, "alias_hint": "demo…one1", "created_at": "2026-12-27 10:00:00" },
  { "stream_id": 8, "id": 12, "alias_hint": "demo…two2", "created_at": "2026-12-27 10:00:01" }
]
```

The per-stream endpoint below remains available for one stream.

### `GET /api/v1/streams/{id}/publisher-aliases`

Requires `read`. Lists stored aliases for an active stream, ordered by numeric alias id. Only `id`,
a masked non-reversible `alias_hint` and `created_at` are returned; the full alias and its
HMAC-SHA-256 digest are never exposed.

```json
[{ "id": 1, "alias_hint": "…3456", "created_at": "2026-12-27 12:00:00" }]
```

Unknown or inactive streams answer 404. This endpoint works while compatibility is disabled so
operators can prepare or revoke aliases before a restart.

### `POST /api/v1/streams/{id}/publisher-aliases`

Requires `write`. Adds one exact, case-sensitive legacy alias and answers 201 with
`{id, alias_hint, created_at}`. Each stream may hold at most 64 aliases.

```json
{ "alias": "srt-handy/live_123456" }
```

Aliases must contain at least one `/`, be at most 256 bytes, and consist of non-empty, non-dot path
segments made of ASCII letters, digits and `-._` (no `~` or `:`). Empty segments, `.`/`..`, percent
encoding, backslashes, whitespace, control characters, SRT-reserved `, # ? &`, wildcards, UTF-8 and
case folding are rejected with 400. Nothing is normalized or silently rewritten. A duplicate or
conflict with any existing publisher, player, stats or alias credential answers 409; checks run in
the same immediate SQLite transaction as the insert.

When compatibility is enabled, an SRT, SRTLA or supported SRT access-control publisher (for example
`#!::r=srt-handy/live_123456,m=publish`) may present the alias. The canonical stream, sessions,
stats, webhooks, NOALBS, limits, takeover and SRTLA links stay tied to the regular publisher key.
All existing passphrase, IP, rate-limit, ban and resource checks apply unchanged. Unknown aliases
count as failed publisher authentications.

### `DELETE /api/v1/streams/{id}/publisher-aliases/{alias_id}`

Requires `write`. Revokes one alias by numeric stream and alias ids and answers 204 (404 if that
stream has no such alias). The snapshot is swapped before the response, so the next publisher
connection cannot use it, and a live publisher that authenticated with the alias is disconnected.
Aliases are not reactivated when a stream is deleted and recreated.

### `POST /api/v1/streams/{id}/players`

Requires `write`. Replaces the player key list. Each key needs no prefix but must follow the same
token rules; a key that belongs to another stream answers 409. An entry is a player key or
`{"player_key":…,"stats_key":…}`, as on stream creation. A player that stays in the list keeps its
stats key unless a new one is supplied; `player_stats_keys` holds the keys generated or set by this
request, once. Players removed from the list lose both their stats key and their player key as a
stats key immediately, and their running sessions are disconnected. Send `{}` (no `player_keys`
field) to replace the list with one generated `play_` key.

```json
{ "player_keys": ["play_feed1", { "player_key": "play_feed1-low", "stats_key": "sts_myown1" }] }
```

```json
{
  "id": 1,
  "player_keys": ["play_feed1", "play_feed1-low"],
  "player_stats_keys": { "play_feed1": "sts_…", "play_feed1-low": "sts_myown1" }
}
```

### `PUT /api/v1/streams/{id}/players/{player}`

Requires `write`. Adds exactly this player without touching the others, so concurrent requests
cannot overwrite each other like the list replace. The optional body sets the player's own stats
key; without it a new player gets a generated `sts_…` key and an existing one keeps its key. 201
when the player was added (or moved into the stream), 200 when it already belonged to it. A key
owned by another stream answers 409; with `?move=1` it is moved into this stream in the same
transaction, keeps its stats key, and its running session on the old stream is disconnected. The
answer carries the stats key only when this request set or generated it (`null` otherwise). A player
key that contains `/` is addressed with `%2F`. A player key admits
`egress.max_sessions_per_player_key` players at the same time (default 5); the next connection is
refused.

```json
{ "stats_key": "sts_myown1" }
```

```json
{ "id": 1, "player_key": "play_feed1", "stats_key": "sts_…" }
```

### `DELETE /api/v1/streams/{id}/players/{player}`

Requires `write`. Removes exactly this player, disconnects its running session and invalidates its
stats key. Answers 204, or 404 when the player is not on this stream.

### `POST /api/v1/streams/{id}/rotate-stats-key`

Requires `write`. The new key is returned once; the old one stops working immediately. Without a
body the server generates the key. To set your own, send it; it needs no prefix, must be at least 8
characters without `+` or `%`, and must not be used by another stream (409).

```json
{ "stats_key": "mystatskey2" }
```

```json
{ "id": 1, "stats_key": "sts_…" }
```

### `POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`

Requires `write`. Replaces one player's own stats key only: the player key stays a stats key
(`api.player_key_as_stats_key`) and the other players are untouched. Body and validation are the
same as for the stream's rotate; without a body the key is generated. A player key that contains `/`
(possible after an SLS import) is addressed with `%2F`.

```json
{ "id": 1, "player_key": "play_feed1", "stats_key": "sts_…" }
```

## Sessions

A session is the runtime view of one stream: its publisher and its players. `{id}` is the stream id.

### `GET /api/v1/sessions`

Requires `read`. Every stream the server currently knows at runtime.

```json
[
  {
    "stream_id": 1,
    "publisher_key": "live_hsgif789",
    "state": "live",
    "publisher": {
      "stream_id": 1,
      "publisher_key": "live_hsgif789",
      "peer_ip": "203.0.113.7",
      "uptime_s": 68,
      "worker": 0,
      "bytes_received": 14450000
    },
    "players": [
      {
        "id": 1,
        "stream_id": 1,
        "player_key": "play_feed1",
        "peer_ip": "198.51.100.4",
        "uptime_s": 40,
        "latency_ms": 2000,
        "bytes_sent": 8500000,
        "packets_dropped": 0
      }
    ]
  }
]
```

| Field                       | Meaning                                                                                                                   |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `publisher`                 | `null` when no publisher is connected.                                                                                    |
| `publisher.peer_ip`         | The sender's address. For SRTLA, the IP of the group's first link when the SRT handshake arrived, never the loopback hop. |
| `publisher.worker`          | Index of the worker thread serving the stream.                                                                            |
| `publisher.bytes_received`  | Payload bytes since this publisher connected.                                                                             |
| `players[].id`              | Runtime player session id, matching `player_drops[].id` in `stats.v1`; not stable across reconnects.                      |
| `players[].latency_ms`      | The player's latency after clamping to `egress.min_latency_ms`..`max_latency_ms`.                                         |
| `players[].bytes_sent`      | Payload bytes sent to this player.                                                                                        |
| `players[].packets_dropped` | Packets not sent because the player was behind; drives the slow-player eviction.                                          |

Keys are masked for a `read` caller, as in the stream list. The responses contain client IP
addresses, so give `read` keys only to tools that need them.
[`privacy.ip_addresses`](CONFIGURATION.md#privacy) shortens them.

### `GET /api/v1/sessions/{id}`

Requires `read`. One stream's session, same shape; 404 when the stream is not known at runtime.

### `POST /api/v1/sessions/{id}/kick`

Requires `write`. Closes the publisher and every player of the stream. Answers 204.

### `POST /api/v1/sessions/{id}/players/{player}/kick`

Requires `write`. Closes one player; `{player}` is its player key. Answers 204.

## Statistics

The fields, units, sources and the SLS/OpenIRL mappings are described in
[`STATISTICS.md`](STATISTICS.md).

### `GET /api/v1/stats/{publisher}`

Requires `read`. `stats.v1` for the stream whose publisher key is `{publisher}`; 404 when no active
stream has that key.

### `GET /api/v1/stats`

Requires `admin`. An array of `stats.v1`, one per active stream, each with a top-level `stream_id`
so the entries stay attributable. The publisher key is not included. The single-stream bodies
(`/stats` and `/api/v1/stats/{publisher}`) carry no `stream_id` and no publisher key.

## The stats route (`/stats`)

### `GET /stats?key=<stats_key>`

No bearer token. The key is one of:

- the stream's own stats key,
- a player's own stats key (`sts_…`, one per player),
- a player key, while `api.player_key_as_stats_key` is on (the default).

All of them resolve to the stream that owns the key. The body never contains the publisher key or
the stream's internal database id, so a player or stats key cannot be used to learn the publishing
credential. Without a flag the body is `stats.v1`, this server's own format, the one a new stats
client would be written against:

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

An SRTLA publisher also has a `links` array, one entry per link. The libsrt values are sampled when
a bitrate window closes, so they are `null` or `0` in a publisher's first window (5 s by default);
see [`STATISTICS.md`](STATISTICS.md).

`&slsstats` returns the classic SLS shape instead, the one NOALBS' `SrtLiveServer` adapter reads:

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

Offline publisher in the SLS shape:

```json
{ "status": "ok", "message": "Publisher is currently not streaming", "publishers": {} }
```

`&openirlstats` returns OpenIRL's default shape, the one NOALBS' `OpenIRL` adapter reads:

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

`peers` appears only for an SRTLA publisher. Offline, the `publisher` object is absent and the
answer is exactly what SLS 1.5.2 sends, with HTTP 200:
`{"status":"ok","message":"Publisher is currently not streaming"}`. If both flags are given,
`slsstats` wins. The flags need no value, and both work on `/stats/{publisher}` too.

For NOALBS today, use a flag: `SrtLiveServer` needs `&slsstats` and `"publisher": "live"`, `OpenIRL`
needs `&openirlstats` and no publisher field. These are compatibility formats, not native NOALBS
support or proof of end-to-end compatibility. See [NOALBS integration plan](NOALBS-INTEGRATION.md).
Existing NOALBS adapters may log the full stats URL on errors; treat their logs as sensitive.

**Without a valid key the answer is 404 with the body `{"status":"error"}`, not 401.** A 401 would
confirm that a publisher exists. A wrong key and an unknown stream are indistinguishable. Too many
wrong keys block the address for a minute ([Authentication](#authentication)); it then gets the same
404 with a short valid key that is new to its network.

This deliberately differs from SLS, which serves `/stats` without authentication and returns the
connected publisher for a player key. The modern routes have no unauthenticated mode; a player key
is accepted as the credential itself (`api.player_key_as_stats_key`), so an SLS-style stats URL
keeps working. Separate, explicitly opt-in legacy compatibility endpoints are described below; by
default `compatibility.legacy_stats_mode` is `disabled`.

### `GET /stats/{publisher}?key=<stats_key>`

When any modern selector is present — `key`, `slsstats` or `openirlstats`, even empty or wrong — the
request always takes the authenticated modern path: the same body when `{publisher}` is the one that
owns the key, 404 otherwise. An invalid explicit key never falls back to a legacy endpoint. Without
any modern selector, `compatibility.legacy_stats_mode` selects the legacy handler below, or the same
`404 {"status":"error"}` when the mode is disabled.

### Opt-in legacy SLS stats routes

These routes are served only when `compatibility.legacy_stats_mode` is enabled at startup (restart
required). **They are unauthenticated compatibility endpoints.** Anyone who knows or guesses a
player ID, publisher key or stored alias can read that stream's stats; the bodies never include a
canonical publisher key the caller did not send or another stream's credential. The SLS 1.0.1 body
repeats the requested ID, so a saved response can contain a publisher key or alias. Restrict the API
port with a firewall or reverse proxy, use `api.rate_limit_stats` (the same per-IP bucket as the
modern stats routes), and prefer the modern keyed URLs for new setups. Access logs and metrics never
contain the credential path or query string (see [Reading logs safely](#reading-logs-safely)).

Common path rules: the path after `/stats/` is percent-decoded exactly once, as in the original
servers, so `srt-handy%2Flive_123456` and `srt-handy/live_123456` are the same ID. The decoded ID
must be 1..256 bytes and must not contain `%` (double encoding), a backslash, a control character or
whitespace, or an empty, `.` or `..` segment.

As in the original servers, any web page may read these routes: every answer, including 404 and 429,
carries `Access-Control-Allow-Origin: *`, and an `OPTIONS` preflight answers 204. Requests with a
modern selector and all other routes send no CORS headers.

Modern selectors win as described above. The old `?reset` parameter is accepted but **deliberately
ignored** on legacy requests: public legacy callers cannot reset modern cumulative counters (a
limitation of safe compatibility).

#### SLS 1.5.2 (`legacy_stats_mode = "legacy_sls_1_5"`)

`GET /stats/{player_id}` requires no key. `{player_id}` resolves to a stream by an exact player key,
including path-based player keys imported from SLS, even when that publisher is offline. If it is
not a player key, a publisher key or an exact stored legacy publisher alias (the old publisher id)
is accepted as a direct fallback while that publisher is connected, as in SLS 1.5.2. The alias
lookup is independent of alias authentication.

Default body (HTTP 200, SLS 1.5.2 field names and types):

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

`rtt` is always a number (`0.0` before the first closed window). For a plain SRT publisher
`throughput` is `mbpsRecvRate * 1000` from libsrt's cached measurement. For an SRTLA publisher
`bitrate` is the sum of peer bitrates, `throughput` is the sum of peer throughputs, and `peers`
lists every peer; a plain SRT publisher omits `peers`. A known player key whose publisher is not
streaming answers HTTP 200 `{"status":"ok","message":"Publisher is currently not streaming"}`. An
unknown player key, an offline direct publisher key or alias, an unsafe path or a mismatch returns
HTTP 404 `{"status":"error","message":"Invalid player key"}`.

`GET /stats/{player_id}?legacy=1` (only the exact value `1`) returns the deprecated classic SLS body
under fixed `publishers.live`, with camelCase fields, numeric defaults instead of `null`, no `peers`
and no inner `status`. The byte-loss, byte-drop, receive-rate and bandwidth fields are libsrt's
cached measurements, not invented constants or `throughput_kbps`/1000 approximations:

```json
{
  "status": "ok",
  "publishers": {
    "live": {
      "pktRcvLoss": 12,
      "pktRcvDrop": 0,
      "bytesRcvLoss": 15840,
      "bytesRcvDrop": 0,
      "mbpsRecvRate": 1.699,
      "rtt": 41.2,
      "msRcvBuf": 1986,
      "mbpsBandwidth": 1.706,
      "bitrate": 1699,
      "throughput": 1699,
      "uptime": 68,
      "latency": 2000
    }
  }
}
```

The response carries `Deprecation: true` and
`Warning: 299 - "The legacy stats format is deprecated and will be removed in a future release. Use the default stats format."`.
When offline it is HTTP 200
`{"status":"ok","message":"Publisher is currently not streaming","publishers":{}}`. Other `legacy`
values are ignored and return the default body. Old NOALBS SLS adapters accept these numeric fields;
see [`STATISTICS.md`](STATISTICS.md).

#### SLS 1.0.1 (`legacy_stats_mode = "legacy_sls_1_0"`)

`GET /stats/{publisher_id}` requires no key. `{publisher_id}` resolves first as an exact stored
legacy publisher alias for its canonical stream (only active streams, from the in-memory hash index,
independent of whether `legacy_publisher_aliases` allows alias authentication), or as a canonical
publisher key. The response is keyed by the original requested ID, not the canonical key:

```json
{
  "status": "ok",
  "publishers": {
    "srt-handy/live_123456": {
      "pktRcvLoss": 12,
      "pktRcvDrop": 0,
      "bytesRcvLoss": 15840,
      "bytesRcvDrop": 0,
      "mbpsRecvRate": 1.699,
      "rtt": 41.2,
      "msRcvBuf": 1986,
      "mbpsBandwidth": 1.706,
      "bitrate": 1699,
      "uptime": 68
    }
  }
}
```

There are exactly ten fields: no `throughput`, `latency`, `peers` or inner `status`.
`pktRcvLoss`/`pktRcvDrop` are the receive loss/drop totals and `bytesRcvLoss`/`bytesRcvDrop` the
same in bytes, without packets that only arrived out of order (see
[`STATISTICS.md`](STATISTICS.md#loss)); `mbpsRecvRate`/`mbpsBandwidth` are its cached receive-rate
and bandwidth estimates; `bitrate` is the server's last closed bitrate window. Before the first
closed window these numeric fields are `0`/`0.0`. A known stream whose publisher is offline, and any
unknown safe path, answers HTTP 200 `{"status":"ok","publishers":{}}`. An unsafe path (rules above)
answers HTTP 404 `{"status":"error"}`. SLS import stores legacy aliases when this mode or
`legacy_publisher_aliases` is enabled.

### Legacy SLS admin endpoints not implemented

The legacy write/admin APIs are intentionally not implemented and no compatibility write path exists
without explicit approval:

- `/health` (SLS/OpenIRL liveness with `service`/`version`) is not served; use `GET /healthz` (and
  `/readyz` for readiness). The bodies differ: `/healthz` returns `status`, `version`, `libsrt`,
  `schema`, `uptime_s`.
- `/api/stream-ids` (`GET`, `POST`, `DELETE`) is not served; use `/api/v1/streams`.
- `/api/keys` (`POST`) is not served; use `/api/v1/api-keys`.

The panel branches use `/api/v1` and feature detection from `/api/v1/server`; see
[`MIGRATION.md`](MIGRATION.md).

## API keys

### `GET /api/v1/api-keys`

Requires `admin`. Names, permissions and last use. The keys themselves are never listed.

```json
[
  {
    "id": 1,
    "name": "admin",
    "permissions": "admin",
    "active": true,
    "last_used": "2026-12-12 21:40:03"
  }
]
```

### `POST /api/v1/api-keys`

Requires `admin`. Answers 201; the key is returned once. `permissions` is `read`, `write` or
`admin`.

```json
{ "name": "panel", "permissions": "write" }
```

```json
{ "id": 3, "name": "panel", "permissions": "write", "key": "ak_…" }
```

`id` is the one `GET /api/v1/api-keys` lists and `DELETE` takes.

### `DELETE /api/v1/api-keys/{id}`

Requires `admin`. A key cannot delete itself, so an operator cannot lock themselves out with one
request. Answers 204.

## Webhooks

### `GET /api/v1/webhooks`

Requires `read`. The secret is never returned.

```json
[
  {
    "id": 1,
    "url": "http://127.0.0.1:9000/hook",
    "events": ["stream.live", "stream.offline"],
    "active": true
  }
]
```

### `POST /api/v1/webhooks`

Requires `admin`. Answers 201 with the webhook in the list shape. `events` is a comma-separated
string; `secret` is optional, and without it deliveries are unsigned.

```json
{
  "url": "http://127.0.0.1:9000/hook",
  "events": "stream.live,stream.offline",
  "secret": "hmac-key"
}
```

Events: `publisher.connected`, `publisher.disconnected`, `player.connected`, `player.disconnected`,
`stream.live`, `stream.offline`, `srtla.link.up`, `srtla.link.down`, `server.shutdown`, or `*`. An
unknown name answers 400.

`srtla.link.up` is sent for every SRTLA link of a stream once its publisher is accepted, and when a
silent link delivers again. `srtla.link.down` is sent when nothing arrived on a link for half of
`srtla.receiver.link_timeout` (5 s by default; the link is `stale` in `stats.v1`), or when it is
removed with its group. When the publisher disconnects, its links are reported down too, even if the
sender keeps them open. A server shutdown sends no link events. Links are compared four times a
second, so a change that is undone within that time, such as an immediate reconnect, sends nothing.

Each delivery is a `POST` with a JSON body:

```json
{
  "event": "stream.live",
  "timestamp": 1765575600,
  "stream": "live_hsgi…",
  "stream_id": 1,
  "peer": null,
  "detail": null
}
```

| Field       | Meaning                                                                                                                                                        |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `event`     | The event name.                                                                                                                                                |
| `timestamp` | Unix seconds when the event happened.                                                                                                                          |
| `stream`    | The publisher key, masked unless [`privacy.keys`](CONFIGURATION.md#privacy) is `"full"`; `null` for `server.shutdown`. Use `stream_id` to identify the stream. |
| `stream_id` | The stream id; `null` for `server.shutdown`.                                                                                                                   |
| `peer`      | Reserved, currently always `null`.                                                                                                                             |
| `detail`    | The `link_id` from `stats.v1` for `srtla.link.up` and `srtla.link.down`, otherwise `null`.                                                                     |

**The URL must be `http://`.** The build has no TLS client, so accepting an `https` URL would mean
accepting a subscription that never delivers anything. Point the webhook at a local relay that
terminates TLS. See [`OPERATIONS.md`](OPERATIONS.md).

Delivery carries `X-Timestamp` and `X-Signature: sha256=<hex>` over `"<timestamp>.<body>"`
(HMAC-SHA256 with the webhook's secret), so a receiver can reject a replay. A delivery that fails or
times out (10 s) is retried after 2, 4, 8 and 16 s, five attempts in all; see
[`OPERATIONS.md`](OPERATIONS.md#webhooks).

### `DELETE /api/v1/webhooks/{id}`

Requires `admin`. Answers 204.

## Reading logs safely

Every log line, error message and metric label passes the request path through `redacted_url()`,
which strips the query string. In addition, every path under `/stats/` is reduced to `/stats`, so
`/stats/{player_id}`, `/stats/{publisher_key}`, `/stats/srt-handy/live_123456` and `?legacy=1` all
log as `GET /stats`. A stats key, player key, publisher key or legacy alias in a `/stats` URL can
never reach an access log row, log line or metric label. Other paths are kept: access log rows for
`/api/v1/stats/{publisher}` and the player routes contain the key from the path, so treat them as
sensitive. Legacy routes add no per-request database queries.
