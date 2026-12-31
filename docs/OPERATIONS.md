# Operations

## Deployment shape

One process, four ports:

| Port | Protocol | Purpose                                                                                                                                                                                                                                                       |
| ---- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 4000 | UDP      | Players.                                                                                                                                                                                                                                                      |
| 4001 | UDP      | Publishers.                                                                                                                                                                                                                                                   |
| 5000 | UDP      | SRTLA.                                                                                                                                                                                                                                                        |
| 8080 | TCP      | HTTP API. It binds every interface by default; firewall it or put a reverse proxy in front. With `compatibility.legacy_stats_mode` enabled it also serves unauthenticated legacy stats paths; keep that opt-in behind the same firewall/proxy and rate limit. |

Run it as an unprivileged user that owns the database directory. The default `database.path` is
`/var/lib/sls/streams.db`, the same path an SLS deployment uses, so an existing database is found
and imported. Note that the legacy SLS `/health`, `/api/stream-ids` and `/api/keys` endpoints are
not implemented; use `/healthz`, `/readyz`, `/api/v1/streams` and `/api/v1/api-keys`.

### systemd

```ini
[Unit]
Description=sls-srtla SRT/SRTLA server
After=network-online.target
Wants=network-online.target

[Service]
User=sls
Group=sls
ExecStart=/usr/local/bin/sls-srtla --config /etc/sls-srtla/config.toml
Restart=on-failure
RestartSec=2
LimitNOFILE=16384
TimeoutStopSec=20

[Install]
WantedBy=multi-user.target
```

Create the user and directories. UID 3001 matches the OpenIRL/SLS deployment, so an existing
`/var/lib/sls` stays writable without a `chown`; a fresh directory is created with the right owner:

```bash
useradd --system --uid 3001 --home /var/lib/sls --shell /usr/sbin/nologin sls
install -d -o sls -g sls /var/lib/sls /etc/sls-srtla
```

If UID 3001 is already taken on this host, drop `--uid 3001` and run `chown -R sls:sls /var/lib/sls`
once instead.

## First start

1. The database is opened. A missing file, a missing directory or a corrupt file aborts with
   exit 78. Set `database.create_if_missing = true` only when you really are creating the database.
2. An existing SLS `streams.db` is backed up and imported once. The import marker in `schema_meta`
   prevents a second run.
3. If no API key exists, an admin key is generated and printed to stderr **once**. Set
   `database.admin_key_file` to read it from a root-only file instead.
4. Listeners bind, then the API starts.

Record the admin key. It is not recoverable from the database.

## Required tuning

### Sender side

SRTLA needs the sender to spread packets over links and to tolerate reordering. Two settings matter:

- `lossmaxttl` between 10 and 50. BELABOX calls this mandatory: too small and the link aggregation
  collapses onto one link, too large and retransmissions arrive too late.
- `latency` large enough to cover link skew plus a retransmission. 2000 ms is the usual starting
  point for mobile uplinks.

The server sets `SRTO_LOSSMAXTTL` on its side too (`ingest.loss_max_ttl`), but the sender's own
setting is what governs its NAK behaviour. Because that value counts packets, the server also aims
for a wait in time (`ingest.loss_report_max_ms`, 50 ms default): when a publisher's packet rate
falls, its socket's `SRTO_LOSSMAXTTL` is lowered to the packets that arrive in that time. An SRTLA
publisher gets a floor of 300 ms and 1000 packets regardless of the configured 50 ms / 30 packets,
because the spread between bonded links exceeds the plain SRT wait at normal bitrates. This is a
target derived from the sampled rate, not a hard deadline. `pkt_reorder_tolerance` and
`pkt_belated_total` in `stats.v1` help to judge whether the wait fits the links.

### Kernel buffers

The public SRTLA socket needs a large receive buffer or bursts are dropped in the kernel before the
receiver ever sees them:

```text
net.core.rmem_max = 16777216
net.core.rmem_default = 4194304
net.core.wmem_max = 16777216
net.core.wmem_default = 4194304
```

The server requests a 4 MiB send and receive buffer on the public SRTLA socket (`UDP_BUFFER_BYTES`
in `crates/srtla/src/driver.rs`); the per-group upstream sockets keep the OS default. The kernel
caps the request at `net.core.rmem_max` and `net.core.wmem_max`. Raise both host limits as above.
Verify with `ss -unm 'sport = :5000'` and look at the receive and send queues.

### File descriptors

Publishers and players connected over SRT need no descriptor of their own: libsrt serves all of them
through the listener's UDP socket (measured: 33 descriptors with 0 and with 100 players). Each SRTLA
group (at most `max_groups`, 1024 by default) uses one for its upstream socket, and each open HTTP
connection uses one. The limit comes from the operating system, often 1024. With
`api.max_connections = 0` (the default) HTTP connections take at most half of it, so they cannot use
up what SRTLA needs. A value you set yourself is used as it is and must leave room for SRTLA. A
service limit of 16384 leaves ample room:

```ini
[Service]
LimitNOFILE=16384
```

## Webhooks

Webhook delivery is plain HTTP only. The build has no TLS client, so the API rejects an `https://`
URL instead of accepting a subscription that could never deliver. When TLS is required, run a small
relay on loopback that terminates it:

```text
sls-srtla  →  http://127.0.0.1:9000/hook  →  relay (TLS)  →  https endpoint
```

Delivery carries `X-Timestamp` and `X-Signature: sha256=<hex>` over `"<timestamp>.<body>"`. Verify
the signature and reject a timestamp older than a minute; the timestamp is covered by the HMAC
precisely so a replay fails. The timestamp is the time of the event, so a retry carries the original
one. The body is described in [`API.md`](API.md#webhooks).

Each attempt has a 10 s timeout. Retry schedule: 2, 4, 8 and 16 seconds after a failed attempt, five
attempts in all; then the event is given up and counted in `srt_webhook_events_failed_total`. The
queue is bounded, and events are dropped and counted (`srt_webhook_events_dropped_total`) rather
than growing the process. Delivery is best effort by design: a notification must never block a
handshake or an API response.

## Monitoring

`GET /metrics` exposes Prometheus text. The `stream` label is the numeric stream id, never a key.
Per-stream values for one stream as JSON are in [`STATISTICS.md`](STATISTICS.md).

| Metric                                                     | Type    | Meaning                                                                                                          |
| ---------------------------------------------------------- | ------- | ---------------------------------------------------------------------------------------------------------------- |
| `srt_server_up`                                            | gauge   | 1 while the process serves.                                                                                      |
| `srt_server_uptime_seconds`                                | counter | Seconds since start.                                                                                             |
| `srt_server_draining`                                      | gauge   | 1 once shutdown has started.                                                                                     |
| `srt_streams`                                              | gauge   | Streams known to the runtime registry.                                                                           |
| `srt_streams_live`                                         | gauge   | Streams with a connected publisher.                                                                              |
| `srt_streams_configured`                                   | gauge   | Stream definitions in the database.                                                                              |
| `srt_players`                                              | gauge   | Connected players, all streams.                                                                                  |
| `srt_stream_bytes_received_total{stream}`                  | counter | Payload bytes received per stream since the process started.                                                     |
| `srt_stream_packets_dropped_total{stream}`                 | counter | Packets dropped per stream because a worker was behind.                                                          |
| `srt_webhook_events_queued_total`                          | counter | Webhook events queued.                                                                                           |
| `srt_webhook_events_delivered_total`                       | counter | Webhook events delivered.                                                                                        |
| `srt_webhook_events_failed_total`                          | counter | Webhook events that exhausted their retries.                                                                     |
| `srt_webhook_events_dropped_total`                         | counter | Webhook events dropped because the queue was full.                                                               |
| `srtla_groups`                                             | gauge   | SRTLA groups, pending and established.                                                                           |
| `srtla_links`                                              | gauge   | SRTLA links.                                                                                                     |
| `srtla_links_throttled`                                    | gauge   | Links whose ACK rate the throttle reduced.                                                                       |
| `srtla_datagrams_total`                                    | counter | Datagrams received on the SRTLA port.                                                                            |
| `srtla_bad_length_total`                                   | counter | Malformed datagrams.                                                                                             |
| `srtla_unregistered_total`                                 | counter | Datagrams from addresses that are not a registered link.                                                         |
| `srtla_rate_limited_total`                                 | counter | Registrations refused by the rate limiter.                                                                       |
| `srtla_groups_created_total`, `srtla_groups_removed_total` | counter | Group churn.                                                                                                     |
| `srtla_links_added_total`, `srtla_links_removed_total`     | counter | Link churn.                                                                                                      |
| `srtla_data_forwarded_total`                               | counter | Data packets forwarded to the SRT listener.                                                                      |
| `srtla_acks_sent_total`                                    | counter | SRTLA ACKs sent.                                                                                                 |
| `srtla_acks_throttled_total`                               | counter | ACK batches held back by the link throttle.                                                                      |
| `srtla_naks_held_total`                                    | counter | SRT loss reports dropped or shortened because their gaps were younger than the measured delay between the links. |
| `srtla_keepalives_total`                                   | counter | Keepalives echoed.                                                                                               |

The `srt_webhook_*` lines appear only when webhook delivery started, the `srtla_*` lines only when
SRTLA is enabled. Per-stream lines appear once a publisher of that stream has connected.

Suggested alerts:

| Condition                                                          | Meaning                                                                                                       |
| ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| `srt_server_draining == 1` for more than a minute                  | The shutdown is stuck.                                                                                        |
| `srt_server_up == 0`                                               | The process is gone.                                                                                          |
| `rate(srtla_unregistered_total[5m]) > 10`                          | Something is sending to the SRTLA port without registering. Usually a misconfigured sender, sometimes a scan. |
| `rate(srtla_bad_length_total[5m]) > 0`                             | A peer disagrees about the protocol, or something is probing.                                                 |
| `srt_stream_packets_dropped_total` rising                          | A worker is behind; check CPU.                                                                                |
| `srt_webhook_events_failed_total` or `_dropped_total` rising       | The webhook receiver is down or too slow.                                                                     |
| `rate(srtla_links_removed_total[5m])` high while streams stay live | Links flap; check the sender's uplinks.                                                                       |

`GET /healthz` is for liveness, `GET /readyz` for readiness. Readiness requires the database to
answer and the SRTLA receiver to work, so a degraded instance leaves the rotation instead of failing
requests. The legacy SLS `/health` path is not served; update probes to `/healthz` or `/readyz`.

## Logging

`RUST_LOG` selects the level; the default is `info`. Useful values:

```text
RUST_LOG=info                       # normal operation
RUST_LOG=server=debug               # stream and link transitions
RUST_LOG=server=debug,libsrt=debug  # libsrt internals, very loud
RUST_LOG=server::worker=trace       # per-socket detail
```

Client addresses appear as [`privacy.ip_addresses`](CONFIGURATION.md#privacy) says. libsrt's own
lines are an exception: with `debug` they contain full addresses.

Keys are never logged in full; at most a masked form such as `play_abcd…` appears. A stats key in a
query string and every credential path under `/stats/` are stripped before the line is written, so
`GET /stats?key=sts_…`, `GET /stats/play_feed1` and `GET /stats/srt-handy/live_123456?legacy=1` all
appear as `GET /stats`. Access-log rows and Prometheus labels contain only `/stats` or numeric
stream ids, including for the opt-in legacy stats endpoints. Client software (such as NOALBS) can
still log URLs it sends; treat those logs as sensitive.

## Troubleshooting

### A publisher is rejected

The SRT rejection reason carries an HTTP-like status:

| Status | Cause                                                                                                                                                                                                                                                                                                            |
| ------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 401    | No stream id.                                                                                                                                                                                                                                                                                                    |
| 403    | Unknown publisher key, unknown/revoked legacy alias (or compatibility disabled), inactive stream, a player key used on the ingest port, or a stream without a passphrase while `ingest.allow_unencrypted` is `false` and `ingest.passphrase` is unset (the log says so).                                         |
| 404    | A player asked with an unknown key, or for a stream that is not live (never published since start, publisher gone, or still connecting).                                                                                                                                                                         |
| 409    | A second publisher with the same key from a different IP, when the stream's takeover policy is `0` (never) or `1` (same source address).                                                                                                                                                                         |
| 429    | The stream limit, the player limit, the limit of sessions per player key or the brute-force ban (ten different wrong keys from one address in ten minutes, for a minute; a valid key with 12 or more characters after its prefix still works, a shorter one if it worked from that network in the last 30 days). |
| 503    | A passphrase is configured but the encryption key is missing. The server also logs an error then.                                                                                                                                                                                                                |

A player that keeps retrying an offline stream produces one 404 per attempt. That is expected and
logged at debug level only (`handshake rejected` with the peer and the status); libsrt's own two
lines about it are lowered to debug too.

### libsrt warns "No room to store incoming packet"

The publisher's receive buffer is full and libsrt drops the packet; the picture breaks. The buffers
are sized from `ingest.max_bitrate_kbps` and the highest latency a publisher may negotiate
(`ingest.max_latency_ms`, or 8000 ms when it is `0`). The warning's `timespan` is the latency that
data actually spans. When the server also logged "publisher latency … exceeds the … ms the receive
buffer is sized for", raise `ingest.max_latency_ms`; otherwise the publisher sends more than
`ingest.max_bitrate_kbps`, so raise that.

### Players connect but see no picture

1. Is the stream `live`? `GET /api/v1/sessions`.
2. Is the player's key in the stream's `player_keys`?
3. Is the publisher actually sending? `srt_stream_bytes_received_total{stream}`.
4. Is the player being evicted for being slow? Check the logs for "disconnecting a slow player" and
   the player's `packets_dropped`.

### SRTLA links register but traffic goes over one link

This is the `lossmaxttl` symptom. Raise the sender's `lossmaxttl` and its `latency`. Also confirm
the receiver's ACKs reach the sender: a middlebox dropping UDP in the return direction looks exactly
like this.

### Legacy stats routes return 404

With `compatibility.legacy_stats_mode = "disabled"` (the default), requests such as
`/stats/play_feed1` or `/stats/srt-handy/live_123456` without a modern
`key`/`slsstats`/`openirlstats` selector return `404 {"status":"error"}`. To use old SLS/NOALBS path
URLs, set `"legacy_sls_1_5"` (player-key lookup, the publisher key or alias while connected, and the
`?legacy=1` SLS shape) or `"legacy_sls_1_0"` (publisher-key/alias lookup) in the `[compatibility]`
table, restart, and keep the HTTP port firewalled or behind a trusted proxy. Legacy paths are
percent-decoded once (`%2F` equals `/`; double encoding and unsafe IDs are rejected) and reply with
`Access-Control-Allow-Origin: *` so any web page can read them; modern routes send no CORS headers.
Panels suppress a legacy URL for keys that would need URL encoding or client normalization (for
example `.`, `..` or empty/dot path segments) while keeping the modern keyed URL. The SLS import
only creates aliases when a legacy stats mode (or `legacy_publisher_aliases`) was enabled before the
import; existing deployments can add aliases through `/api/v1/streams/{id}/publisher-aliases`.
Legacy requests intentionally ignore `?reset=1`. See
[`API.md`](API.md#opt-in-legacy-sls-stats-routes) and
[`STATISTICS.md`](STATISTICS.md#opt-in-legacy-sls-endpoints).

### A legacy publisher alias is rejected

Check `/api/v1/server` first: `capabilities.legacy_publisher_aliases` must report
`supported: true, enabled: true` (the default is `false`; changing it requires a restart). Then
confirm the exact, case-sensitive alias exists as a masked hint in
`GET /api/v1/streams/{id}/publisher-aliases` or `GET /api/v1/publisher-aliases`. Aliases require at
least one `/`, are limited to 256 bytes, and allow only ASCII letters, digits and `-._` per
non-empty non-dot segment (`~`, `:`, percent encoding, wildcards and whitespace are rejected). A
rejected alias counts as a failed publisher authentication and is subject to the normal brute-force
ban.

### "publisher closed before the worker took it" in the log

A sender disconnected between the handshake and the worker taking the socket. It is a debug line,
not an error, and it exists so the stream does not stay marked live.

### Startup exits 78

That is `EX_CONFIG`: the configuration or the database is unusable. The message on stderr names the
file and the problem. Common causes:

- `database.path` points at a directory that is not mounted.
- `database.create_if_missing` is off and the file is absent.
- Two listeners share an address.
- A duration has an unknown unit (`"10sec"`); use `ms`, `s`, `m` or `h`. A bare number is read as
  seconds, so `10` is valid.

## Backup and restore

The database and its two secrets belong together:

```text
/var/lib/sls/streams.db
/var/lib/sls/streams.key       # passphrase encryption
/var/lib/sls/streams.hashkey   # API and stats key hashing
```

Losing `streams.hashkey` makes every API and stats key unusable and also makes stored legacy
publisher aliases unmatchable (including the hash index used by the legacy stats routes); when
streams, API keys or aliases exist the server refuses to start (exit 78) rather than mint a new
secret. Replacing it with a different secret likewise prevents stored hashes from matching, so
aliases fail closed. Back up and restore the three files together. An alias-only change can be
rolled back by revoking the aliases or setting `compatibility.legacy_publisher_aliases = false`
and/or `compatibility.legacy_stats_mode = "disabled"` and restarting; no database restore is needed.
A migration rollback uses the pre-import `.bak-*` copy plus matching `streams.key` and
`streams.hashkey`.

Use SQLite's own backup (`sqlite3 streams.db ".backup copy.db"`) or stop the server; a plain file
copy while it runs is not consistent because of the WAL. The server checkpoints the WAL on shutdown,
so a copy after a clean stop is safe.

## Graceful shutdown

`SIGTERM` starts the drain:

1. `/healthz` and `/readyz` report `draining`.
2. Listeners stop accepting.
3. Clients get `server.shutdown_grace` (10 s default).
4. Sockets close, the SRTLA map clears, the WAL checkpoints, exit 0.
5. A second `SIGTERM` is not needed: the process exits by itself. Keep the service manager's stop
   timeout above the grace period plus a margin (`TimeoutStopSec` in systemd).
