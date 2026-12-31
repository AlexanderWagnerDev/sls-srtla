# Configuration reference

One TOML file. Every key is optional; the defaults below are the safe ones. Unknown keys are
rejected, so a typo is an error and not a silent default.

Validate without starting:

```bash
sls-srtla --config sls-srtla.toml --check
```

Durations are written as strings: `"500ms"`, `"10s"`, `"2m"`, `"1h"`. A bare number is seconds.

## Stream keys

A stream key is **one opaque token**, following OpenRTMP and OpenIRL:

```text
live_hsgif789
```

Every generated key carries a fixed prefix, so its role is visible at a glance:

| Key                          | Prefix  | Generated form                                 |
| ---------------------------- | ------- | ---------------------------------------------- |
| Publisher key                | `live_` | `live_` + 128 bits of CSPRNG, lowercase base32 |
| Player key                   | `play_` | `play_` + 128 bits of CSPRNG, lowercase base32 |
| Stats key (stream or player) | `sts_`  | `sts_` + 256 bits of CSPRNG, base32            |
| API key                      | `ak_`   | `ak_` + 256 bits of CSPRNG, base32             |

The server generates the publisher key, one player key, and a stats key for the stream and for each
player when you create a stream without them. You can also supply your own publisher, player and
stats keys; those need no prefix.

```bash
# Let the server generate the key.
curl -X POST http://127.0.0.1:8080/api/v1/streams \
  -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' \
  -d '{"name":"my stream"}'
# -> {"id":1,"publisher_key":"live_k3m9...","stats_key":"sts_...","player_keys":["play_..."]}
```

```bash
# Or supply your own.
curl -X POST http://127.0.0.1:8080/api/v1/streams \
  -H "authorization: Bearer $ADMIN" -H 'content-type: application/json' \
  -d '{"publisher_key":"myfeed","player_keys":["myfeed-watch"],"stats_key":"mystatskey1"}'
```

The stats key can also be replaced later with your own: `POST /api/v1/streams/{id}/rotate-stats-key`
with `{"stats_key":"…"}`, and the same per player through
`POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`.

The key is compared as **one opaque string** against `streams.publisher_key`. Nothing is parsed out
of it: no domain, no app, no separator, no normalisation.

### Rules for a supplied key

No prefix is required. Rejected with 400: a stats key shorter than 8 characters or containing `+` or
`%` (the `/stats?key=` query would decode them), empty, leading or trailing whitespace, internal
whitespace, more than 256 bytes (UTF-8), a path (any key containing `/`), and the characters
reserved inside an SRT stream id:

| Character | Why                                                           |
| --------- | ------------------------------------------------------------- |
| `/`       | a key is one token, not a path                                |
| `,`       | separates the access-control parameters (`#!::r=…,m=publish`) |
| `#`       | starts the access-control prefix                              |
| `?`, `&`  | separate query parameters in a URL-form stream id             |

### Migrating from SLS

An SLS database stores `stream_ids(publisher, player)` pairs. The import groups the players under
each publisher. A publisher id that is already a valid token is kept; a path is reissued as a token.
The old SLS publisher string is stored as the stream `name`, so `GET /api/v1/streams` shows which
key belongs to which old sender configuration.

Player keys and API-key hashes are carried over unchanged, so existing players keep working. Every
imported stream and every imported player gets a new generated `sts_` stats key.

A sender whose id was reissued has to be pointed at the new token once. The import is a one-time
migration, not a running compatibility layer.

### Why a token, not a path

A path leaks the layout (`live`, `prod`, a domain) and is guessable by walking a namespace. A token
is neither. It also survives any future change to the publishing conventions without a database
migration.

## Command line

| Flag                    | Meaning                                                                                                                                               |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `-c`, `--config <PATH>` | Configuration file. Env: `SLS_CONFIG`.                                                                                                                |
| `--dev`                 | Development defaults: create the database, bind loopback, admin key on stderr.                                                                        |
| `--check`               | Validate the file and the database without changing either, then exit. Exit 78 on failure, also when the SLS import would refuse an old publisher id. |
| `--print-config`        | Print the effective configuration and exit.                                                                                                           |
| `--api-listen <ADDR>`   | Override `api.listen`.                                                                                                                                |
| `--sls-config <PATH>`   | Translate an `sls.conf` to TOML on stdout, report on stderr, exit.                                                                                    |

## Migrating `sls.conf`

```bash
sls-srtla --sls-config /etc/sls/sls.conf > sls-srtla.toml
```

Stdout is the TOML, stderr is the report: what was applied, what was deliberately not translated
(with a reason), and what was not understood. The generated file passes `--check` if the paths in it
exist on this host.

Streams are **not** imported. `sls.conf` names domains and apps (`domain_publisher`,
`app_publisher`); SLS builds a stream id as `domain/app/stream_name` and the stream name comes from
the sender, never from the file. There is nothing to write a stream row from, so the import does not
guess. Create each stream with `POST /api/v1/streams`.

Exit code 78 (`EX_CONFIG`) means the configuration or the database is unusable. It is never a
partial start.

## `[ingest]`

| Key                    | Default          | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ---------------------- | ---------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `listen`               | `"0.0.0.0:4001"` | Publisher listener. 4001 matches an SLS deployment.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `backlog`              | `128`            | Listen backlog.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `latency_ms`           | `120`            | Minimum negotiated receiver latency. A sender requesting a higher peer latency gets more; 2000 ms or more is a common starting point for mobile uplinks.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `max_latency_ms`       | `0`              | Upper bound for the negotiated receiver latency. A publisher above it is closed right after accept, with a warning. `0` disables the check. Mirrors SLS's `latency_max`. It also sizes the receive buffers (see `max_bitrate_kbps`): with `0` they are sized for 8000 ms.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `peer_latency_ms`      | `200`            | Peer latency offered to senders.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `loss_max_ttl`         | `30`             | `SRTO_LOSSMAXTTL`: reordered packets tolerated before a NAK. BELABOX calls 10..50 a reasonable start. Lower values bias traffic to the fastest link. For a publisher that arrived through SRTLA the server raises this ceiling to at least 1000 packets while `loss_report_max_ms` is non-zero (see that row); `loss_report_max_ms = 0` or `loss_max_ttl = 0` keeps the configured count fixed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `loss_report_max_ms`   | `50`             | Target wait, in ms, before libsrt reports a gap on a publisher socket as lost. `loss_max_ttl` counts packets, so when a sender drops to a low bitrate the same packet count takes much longer and a retransmission can come too late. Once per second the server measures each publisher's rate of unique packets (duplicates do not advance libsrt's wait) and sets the socket's `SRTO_LOSSMAXTTL` to the packets that arrive in this time, at least 1 and never above `loss_max_ttl`. For an SRTLA publisher the effective target is at least **300 ms** and the ceiling at least 1000 packets, because different mobile links deliver the same stream tens to hundreds of milliseconds apart; 50 ms is what 30 packets take at about 7 Mbit/s, which is only enough for plain SRT and was the cause of premature retransmissions on bonded uplinks. It is a packet-rate-based target, not a deadline: the rate is sampled once per second and the count is rounded up to at least one packet, so at very low rates one packet's spacing can exceed it, and libsrt's own periodic NAK timer is not affected (over SRTLA, `srtla.receiver.nak_hold` filters its reports). `0` keeps `loss_max_ttl` fixed as configured for both plain SRT and SRTLA and disables the floor. Needs a restart. |
| `payload_size`         | `1316`           | `SRTO_PAYLOADSIZE`, seven MPEG-TS packets.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `max_bitrate_kbps`     | `50000`          | Sizes the SRT buffers; it does not limit the bitrate (that is `limits.max_bitrate_kbps`). Set to your highest expected stream bitrate. The buffers hold `max_bitrate_kbps` for the highest latency a publisher may negotiate (`max_latency_ms`, or 8000 ms when that is `0`), plus 400 ms for retransmissions and 25 % headroom. libsrt allocates them during the handshake, before the negotiated latency is known, so a publisher above that latency overflows them ("No room to store incoming packet") and the server warns at accept. Packet memory is taken as data arrives, so the size is a ceiling (about 75 MB per publisher at the defaults); an idle connection only holds the bookkeeping, a few MB at most.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `allow_unencrypted`    | `true`           | When `false`, an unencrypted publisher is refused, and so is every publisher of a stream that has no passphrase while `passphrase` is unset. Turn it off only after every stream has a passphrase or `passphrase` is set.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `passphrase`           | unset            | SRT passphrase for the publisher listener, for every stream that has no passphrase of its own. 10–79 bytes.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `peer_idle_timeout_ms` | unset            | `SRTO_PEERIDLETIMEO`. Unset leaves libsrt's default.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `max_streams`          | `256`            | Concurrent publishers.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |

`SLS_INGEST_PASSPHRASE` overrides `ingest.passphrase`, so the secret can come from the environment
instead of the configuration file.

### Passphrase scope

`streams.passphrase` is stored per stream, encrypted. The API accepts and changes it but never
returns it. libsrt runs the listen hook before the key exchange, on the new connection, so the hook
sets the stream's passphrase there: that stream's publishers must use it instead of
`ingest.passphrase`, and an unencrypted caller is refused even where `allow_unencrypted` is `true`.
A stream without one uses `ingest.passphrase`. The SLS 1.5.2 schema has no passphrase column, so an
import carries none.

Verified by `crates/server/tests/passphrase.rs`: the configured passphrase accepts a matching caller
and rejects a wrong one and an unencrypted one.

## `[egress]`

| Key                           | Default          | Meaning                                                                                                                                                             |
| ----------------------------- | ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `listen`                      | `"0.0.0.0:4000"` | Player listener. 4000 matches SLS.                                                                                                                                  |
| `backlog`                     | `128`            | Listen backlog.                                                                                                                                                     |
| `latency_ms`                  | `2000`           | Default player latency.                                                                                                                                             |
| `min_latency_ms`              | `120`            | Lower clamp for a player-requested latency.                                                                                                                         |
| `max_latency_ms`              | `8000`           | Upper clamp. A hostile peer cannot ask for a longer buffer. The player send buffers are sized for it.                                                               |
| `max_players_per_stream`      | `0`              | Per-stream player limit. `0` means no limit.                                                                                                                        |
| `max_players_total`           | `0`              | Player limit across all streams. `0` means no limit.                                                                                                                |
| `max_sessions_per_player_key` | `5`              | Players that may use one player key at the same time. The next one is refused; running players stay connected. The number of player keys per stream is not limited. |
| `slow_player_drop_ratio`      | `5.0`            | Percent of dropped sends above which a player is disconnected.                                                                                                      |
| `slow_player_window`          | `"10s"`          | Window for that ratio.                                                                                                                                              |

## `[srtla]`

| Key             | Default          | Meaning                                                  |
| --------------- | ---------------- | -------------------------------------------------------- |
| `enabled`       | `true`           | Enable the SRTLA receiver.                               |
| `listen`        | `"0.0.0.0:5000"` | Public UDP port. 5000 matches SLS deployments.           |
| `internal_port` | `0`              | Port of the loopback SRT listener. `0` picks a free one. |
| `log_links`     | `false`          | Log per-link events.                                     |

### `[srtla.receiver]`

| Key                     | Default | Meaning                                                                                                                                                                                                                                                                                               |
| ----------------------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `max_links_per_group`   | `32`    | Mandatory limit (`SEC-05`). The registry wants at least 8 accepted (`REG-17`).                                                                                                                                                                                                                        |
| `max_groups`            | `1024`  | Group table limit, pending and established together (`SEC-04`).                                                                                                                                                                                                                                       |
| `max_groups_per_source` | `64`    | Groups one source IP may own, pending and established together. A source above its quota cannot create a group or evict another sender's pending one; the quota isolates sources only when it is lower than `max_groups`.                                                                             |
| `link_timeout`          | `"10s"` | A link without traffic for this long is removed. At least 4 s is required (`TMO-01`), at least 10 s recommended (`TMO-05`); shorter values are rejected at startup.                                                                                                                                   |
| `group_timeout`         | `"10s"` | Same for a group created by REG1 but never joined (`TMO-04`, `TMO-06`). Also at least 4 s.                                                                                                                                                                                                            |
| `reg_burst`             | `16`    | REG1 packets one source IP may send at once (`SEC-06` is a MUST, so 0 is rejected). REG2 has its own budget, eight times as large.                                                                                                                                                                    |
| `reg_per_sec`           | `8`     | Refill rate for the burst, also eight times as large for REG2.                                                                                                                                                                                                                                        |
| `max_rate_sources`      | `1024`  | Tracked sources in the rate limiter.                                                                                                                                                                                                                                                                  |
| `ack_throttle`          | `true`  | Throttle SRTLA ACKs on links that reorder or duplicate more than their peers. It uses only local arrival order; sender-reported RTT, bitrate or window never steer it. `false` restores a fixed ACK every ten packets. See [`SRTLA.md`](SRTLA.md#ack-throttle).                                       |
| `nak_hold`              | `true`  | Hold back SRT loss reports for packets that are only late because one link of the group is slower. The wait follows the delay measured in the group, at most 300 ms and a quarter of the negotiated latency; without reordering it is zero. See [`SRTLA.md`](SRTLA.md#loss-reports-for-late-packets). |

Removed in the move to the independent receiver: `max_pending_per_ip` (pending groups are bounded by
the registration rate and `max_groups`), `max_datagram` (the driver's buffer is bounded),
`ack_batch` (the protocol fixes it at 10) and `track_duplicates` (statistics only). A configuration
that still sets them fails to parse, so nothing is silently ignored.

## `[api]`

| Key                       | Default          | Meaning                                                                                                                                                                                                                                                                                    |
| ------------------------- | ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `listen`                  | `"0.0.0.0:8080"` | Every interface, matching SLS. Firewall it or expose it through a reverse proxy.                                                                                                                                                                                                           |
| `rate_limit`              | `600`            | Requests per minute per IP for `/api/v1`, enforced by a token bucket. `0` disables it.                                                                                                                                                                                                     |
| `rate_limit_stats`        | `300`            | Requests per minute per IP for `/stats`, same bucket, separate budget.                                                                                                                                                                                                                     |
| `trust_forwarded_for`     | `false`          | Honour `X-Forwarded-For`: the last address in the last header line, which the proxy added, is the client. On only behind a proxy you control. Turn it on behind a reverse proxy: without it all clients share the proxy's address, so they share one rate limit and one brute-force block. |
| `player_key_as_stats_key` | `true`           | Accept a player key as the key on `/stats?key=`. Off requires the stream's or a player's own stats key.                                                                                                                                                                                    |
| `max_body_bytes`          | `65536`          | Maximum request body.                                                                                                                                                                                                                                                                      |
| `max_connections`         | `0`              | Maximum open HTTP connections; a connection beyond it is closed at once. `0` takes half of the process's open file limit (`LimitNOFILE`), 512 where that is unknown. One address gets at most a quarter, except loopback and, with `trust_forwarded_for`, every address.                   |
| `idle_timeout`            | `"60s"`          | A connection without a request, or whose client takes no response data, is closed after this long. At least 1 s.                                                                                                                                                                           |
| `request_timeout`         | `"30s"`          | Time for one request, its body included; a longer one answers `408`. At least 1 s.                                                                                                                                                                                                         |

The modern `/stats` routes always require a key: the stream's stats key, a player's own stats key,
or (while `player_key_as_stats_key` is on) a player key. The old `api.require_stats_key` opt-out was
removed. The opt-in legacy paths selected by `compatibility.legacy_stats_mode` are deliberately
unauthenticated compatibility endpoints; keep the API port firewalled or behind a proxy and prefer
the modern stats URLs for new setups.

A request over the limit answers `429` with `Retry-After: 1`. `/healthz`, `/readyz` and `/metrics`
are never throttled, so a monitoring scrape cannot be starved by user traffic.

## Reloading with `SIGHUP`

`SIGHUP` re-reads the configuration file. These settings take effect immediately:

- `api.rate_limit`, `api.rate_limit_stats`, `api.trust_forwarded_for`, `api.player_key_as_stats_key`
- the auth snapshot, so a stream or key added by another process becomes visible
- `server.publisher_exit_delay`, `server.idle_streams_timeout` on the next transition
- `privacy.ip_addresses`, `privacy.keys`

These need a restart, because they were consumed while binding a socket or building a listener:
every `listen` address, `srtla.enabled`, the latencies, `ingest.passphrase`, `api.max_body_bytes`,
`api.max_connections`, `api.idle_timeout`, `api.request_timeout`, `[auth]`, limits, receiver
settings, `compatibility.legacy_publisher_aliases`, `compatibility.legacy_stats_mode` and
`server.worker_threads`. Alias creation and revocation need no restart. The log names them:

```text
WARN configuration reloaded; these need a restart needs_restart="ingest.listen, srtla"
```

A file that does not parse or does not validate is refused and the running configuration is kept — a
bad `SIGHUP` cannot take the server down. Verified by sending a real `SIGHUP` to a running process
and checking the `429` arrives after lowering the limit.

## `[database]`

| Key                         | Default                     | Meaning                                                                                                                                                                    |
| --------------------------- | --------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `path`                      | `"/var/lib/sls/streams.db"` | Same path as SLS, so the import finds it.                                                                                                                                  |
| `create_if_missing`         | `false`                     | Off in production: a missing file is more often a failed mount than a first start.                                                                                         |
| `import_sls`                | `true`                      | Import an existing SLS database once.                                                                                                                                      |
| `backup_before_import`      | `true`                      | Write `streams.db.bak-<ts>` before importing.                                                                                                                              |
| `access_log_retention_days` | `30`                        | `0` keeps logs forever. Every `/stats` and `/api/v1` request is one row of about 100 bytes, so 100 requests/s for 30 days are about 25 GB; lower it if you poll that much. |
| `admin_key_file`            | unset                       | Read the admin key from a file instead of generating one. For a systemd credential or a root-only file. The file key is not printed to stderr.                             |

Two secrets live next to the database, both 32 random bytes with mode `0600`:

| File              | Created                             | Used for                           |
| ----------------- | ----------------------------------- | ---------------------------------- |
| `streams.key`     | when the first passphrase is stored | encrypting stream passphrases      |
| `streams.hashkey` | with the database                   | HMAC-SHA-256 of API and stats keys |

Back both up with the database. Without `streams.hashkey` no stored API or stats key can be checked,
so the server refuses to start (exit 78) when the file is missing but the database already holds
keys, instead of creating a new secret that would invalidate them all.

## `[server]`

| Key                    | Default | Meaning                                                                                                     |
| ---------------------- | ------- | ----------------------------------------------------------------------------------------------------------- |
| `shutdown_grace`       | `"10s"` | Time between SIGTERM and closing SRT sockets. Keep below the service manager's stop timeout. Maximum 120 s. |
| `worker_threads`       | `0`     | SRT worker threads. `0` means one per CPU, capped at 16. Maximum 64.                                        |
| `control_threads`      | `2`     | Tokio worker threads for HTTP, DB and webhooks.                                                             |
| `publisher_exit_delay` | `"60s"` | How long players stay connected after their publisher leaves, so a reconnect is seamless.                   |
| `idle_streams_timeout` | `"60s"` | Streams without a publisher or player are forgotten after this long.                                        |
| `webhook_queue`        | `10000` | Webhook queue capacity.                                                                                     |

## `[limits]`

| Key                | Default  | Meaning                                    |
| ------------------ | -------- | ------------------------------------------ |
| `max_bitrate_kbps` | `0`      | Per-stream bitrate limit. `0` disables it. |
| `bitrate_window`   | `"5s"`   | Measurement window.                        |
| `bitrate_action`   | `"warn"` | `warn` or `disconnect`.                    |

Which publisher may replace a live one is set per stream, through the stream API (see
`docs/API.md`): never, from the same source address, or always.

## `[auth]`

When wrong keys block an address. SRT handshakes, stats requests and API calls are counted
separately.

| Key                    | Default  | Meaning                                                                                                                                                              |
| ---------------------- | -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ban_after_wrong_keys` | `10`     | Different wrong keys from one address within `ban_window` that block it. Repeating one key counts once. `0` never blocks. Maximum 1000.                              |
| `ban_window`           | `"10m"`  | Window in which wrong keys are counted. After a block, each further wrong key blocks again until the window is over. 1 s to 24 h.                                    |
| `ban_duration`         | `"60s"`  | How long a block lasts. 1 s to 24 h.                                                                                                                                 |
| `long_key_length`      | `12`     | A valid key with this many characters after a prefix such as `live_` keeps working during a block. `0` lets every valid key through; short keys can then be guessed. |
| `remember_network`     | `"720h"` | A shorter key keeps working during a block from a network (IPv4 /24, IPv6 /48) where it was used within this time. Forgotten on a restart. `"0s"` turns it off.      |

## `[privacy]`

| Key            | Default    | Meaning                                                                                                                                                                                                                             |
| -------------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ip_addresses` | `"full"`   | How client addresses appear in the API (`peer_ip`), the log and the stored access log. `"full"`: `100.100.100.6`. `"hide_last"`: `100.100.100.0`. `"hide_last_two"`: `100.100.0.0`. An IPv6 address keeps its first 48 or 32 bits.  |
| `keys`         | `"masked"` | How publisher and player keys appear for `read` API keys and in webhooks: `"masked"` (`live_abcd…`) or `"full"`. Whoever sees a full key can publish or play. `write` and `admin` keys always see them in full, the log never does. |

Both change only what is shown. Bans, rate limits and the takeover policy use the full address,
which stays in memory while it is needed. Access log rows that are already stored keep their address
until `database.access_log_retention_days` removes them. libsrt's own log lines at `debug` level
contain full addresses.

Shortened addresses and a short retention reduce the personal data you store. They do not make a
setup compliant with the GDPR by themselves.

## `[compatibility]`

Both options are off by default. Omitting the table is equivalent to:

```toml
[compatibility]
legacy_publisher_aliases = false
legacy_stats_mode = "disabled"
```

| Key                        | Default      | Meaning                                                                                                     |
| -------------------------- | ------------ | ----------------------------------------------------------------------------------------------------------- |
| `legacy_publisher_aliases` | `false`      | Also accept stored path-based legacy publisher aliases as alternate credentials for their canonical stream. |
| `legacy_stats_mode`        | `"disabled"` | Restart-only opt-in legacy stats endpoints: `"disabled"`, `"legacy_sls_1_5"` or `"legacy_sls_1_0"`.         |

When `legacy_publisher_aliases` is disabled, stored aliases are never consulted for publisher
authentication. When enabled, the regular publisher key is checked first; only after a miss is the
exact, case-sensitive alias digest looked up in the in-memory `AuthSnapshot`. Changing either switch
requires a restart (a `SIGHUP` reload reports it as restart-required). Alias creation and revocation
need no restart: through the API they apply once the request succeeds, written to SQLite by another
process within about a second. If the API answers with an error after the database change was
stored, the old state can still apply; the server retries every second.

Aliases are validated separately from regular stream keys. They must contain at least one `/`, be at
most 256 bytes, and use one or more non-empty, non-dot segments made of ASCII letters, digits and
`-._` (no `~` or `:`). Empty segments, `.`/`..`, percent encoding, backslashes, whitespace, control
characters, reserved SRT characters, wildcards, UTF-8 and case folding are rejected. The regular
`validate_stream_key()` rules are unchanged.

`legacy_stats_mode` selects which unauthenticated legacy stats path is served while leaving the
modern `/stats?key=...`, `/stats/{publisher}?key=...`, `/api/v1/stats` and
`/api/v1/stats/{publisher}` routes unchanged:

- `"legacy_sls_1_5"` serves SLS 1.5.2 at `GET /stats/{player_id}` (and, while that publisher is
  connected, `GET /stats/{publisher_id}` with its current key or its old id, stored as an alias):
  the default SLS 1.5.2 body with SRTLA peers and totals, or the deprecated `publishers.live`
  camelCase body with `?legacy=1` plus `Deprecation` and `Warning` headers.
- `"legacy_sls_1_0"` serves SLS 1.0.1 at `GET /stats/{publisher_id}`, resolving an exact stored
  legacy publisher alias (or a canonical publisher key) and keying the ten-field response by the
  requested ID.
- `"disabled"` (the default) returns the modern 404 error on legacy paths.

Alias stats lookup is independent of `legacy_publisher_aliases`, which still controls alias
authentication; the SLS import stores aliases when `legacy_publisher_aliases` or either legacy stats
mode is enabled.

Both legacy modes are opt-in and unauthenticated: anyone who knows or can guess player, publisher or
alias IDs can read the corresponding stream statistics. Restrict port `8080` with a firewall or
reverse proxy, rely on `api.rate_limit_stats`, and prefer the authenticated modern endpoints. As in
the original servers, they allow any web page to read them (`Access-Control-Allow-Origin: *`); the
modern routes do not. Legacy requests accept the old `reset` parameter but deliberately ignore it so
a public request cannot reset modern cumulative counters. Access logs redact every `/stats/{...}`
credential path to `/stats`. See `docs/API.md` for exact bodies, headers, codes and the security
contract, and `docs/STATISTICS.md` for fields.

## Validation rules

Startup fails when any of these is violated. They are not warnings:

- `ingest.listen` and `egress.listen` must differ, and `srtla.listen` must differ from
  `ingest.listen` while SRTLA is enabled. Any other port clash, such as `egress.listen` and
  `srtla.listen`, fails when binding, also with exit 78.
- `ingest.max_streams` and `egress.max_sessions_per_player_key` must be above zero.
- `ingest.max_latency_ms`, when not 0, must be at least `ingest.latency_ms`.
- `ingest.passphrase` (or `SLS_INGEST_PASSPHRASE`) must be 10 to 79 bytes.
- `egress.min_latency_ms` must not exceed `egress.max_latency_ms`.
- `slow_player_drop_ratio` must be 0..=100.
- `ingest.loss_max_ttl` must not be negative.
- `server.worker_threads` must be at most 64; `control_threads` at least 1.
- `shutdown_grace` must not exceed 120 s.
- `database.path` must not be empty.
- `[srtla.receiver]`: `link_timeout` and `group_timeout` at least 4 s, `max_links_per_group`,
  `max_groups`, `max_groups_per_source`, `reg_burst` and `reg_per_sec` above zero.
