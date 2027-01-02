# Changelog

All notable changes to this project. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html) as described in
[`VERSIONING.md`](VERSIONING.md).

Every pull request that changes behaviour adds a line under `[Unreleased]`. At release time that
heading becomes `## [X.Y.Z] - YYYY-MM-DD`; the release workflow publishes exactly that section as
the release notes.

## [Unreleased]

### Fixed

- `stats`: packets that only arrive out of order, as they do over bonded links, are no longer
  reported as lost. `pkt_loss_total`, `pkt_loss_rate`, `health`, `pktRcvLoss` and `bytesRcvLoss`
  showed about 30 % loss and health 0.5 on a healthy two-link SRTLA stream.

## [0.2.0] - 2026-12-31

### Breaking changes

- `api`: a `read` API key gets publisher and player keys only masked (`live_abcd…`) from
  `/api/v1/streams` and `/api/v1/sessions`. A tool that needs the full keys needs a `write` key, or
  set `privacy.keys = "full"`.
- `webhooks`: the `stream` field carries the publisher key masked. Identify the stream by
  `stream_id`, which is unchanged, or set `privacy.keys = "full"`.
- `ingest`: with `ingest.allow_unencrypted = false` and no `ingest.passphrase`, a publisher of a
  stream without a passphrase is refused, as documented. Give the stream a passphrase or set
  `ingest.passphrase`.

### Added

- `api`: `api.max_connections` limits the open HTTP connections. The default `0` takes half of the
  process's open file limit. One address gets at most a quarter of them, except loopback and, with
  `api.trust_forwarded_for`, every address.
- `auth`: the new `[auth]` section sets when wrong keys block an address and which valid keys keep
  working there.
- `api`: `api.idle_timeout` (default 60 s) and `api.request_timeout` (default 30 s).
- `privacy`: `privacy.ip_addresses` shortens client addresses in the API, the log and the access log
  to `100.100.100.0` (`"hide_last"`) or `100.100.0.0` (`"hide_last_two"`). The default `"full"`
  shows them as before.
- `privacy`: `privacy.keys = "full"` shows publisher and player keys in full to `read` API keys and
  in webhooks. The default is `"masked"`.

### Changed

- `api`: an HTTP connection that is idle or whose client does not read the response is closed, and a
  request that takes too long answers 408.
- `auth`: ten different wrong keys within ten minutes block an address for a minute, instead of ten
  failed attempts within one minute. A device that repeats one outdated key no longer blocks its
  address.
- `auth`: while an address is blocked, valid keys with 12 or more characters after the prefix keep
  working there. A shorter key keeps working if it worked from the same network (IPv4 /24, IPv6 /48)
  in the last 30 days.
- `api`: `/readyz` answers 503 while the SRTLA receiver does not work.

### Fixed

- `srtla`: the receiver keeps running after an interrupted or failed poll.
- `worker`: the log line about a slow player masks the player key.

### Security

- `api`: idle or stalled HTTP connections can no longer use up the process's open files.
- `api`: with `api.trust_forwarded_for`, a client can no longer choose the address used for rate
  limits and blocks when the proxy adds its own `X-Forwarded-For` header line.
- `auth`: a successful login no longer resets the count of wrong keys of its address.

## [0.1.6] - 2026-12-30

### Added

- `srtla`: `srtla.receiver.max_groups_per_source` (default 64) limits how many SRTLA groups one
  source IP may own, pending and established together. A REG1 beyond it gets no answer. Raise it if
  more than 64 bonded senders share one public address.
- `egress`: `egress.max_sessions_per_player_key` (default 5) limits how many players may use one
  player key at the same time. `GET /api/v1/server` reports it under `limits`.
- `webhooks`: `srtla.link.up` and `srtla.link.down` are sent when an SRTLA link of a stream starts
  or stops delivering, with the `link_id` in `detail`. A `*` subscription receives them too.

### Changed

- `player`: one player key admits at most five players at the same time; the next connection is
  refused and running players stay connected. Raise `egress.max_sessions_per_player_key` if more
  players share a key.
- `egress`: the number of players is no longer limited by default. `egress.max_players_per_stream`
  (was 16) and `egress.max_players_total` (was 1024) now default to 0, which means no limit. A value
  set in the configuration file still applies; set one if the uplink cannot carry every player.
- `api`: revoking a credential now also ends the sessions that use it. Replacing a player key list
  and moving or deleting a player key disconnect the affected players; revoking a legacy publisher
  alias or changing or clearing a stream passphrase disconnects the publisher.
- `database`: an SLS import is refused when a publisher ID that is a valid stream key is also a
  player ID on another stream, even with all `compatibility` options off. A path-form ID such as
  `publish/shared` is still refused only with one on.

### Removed

- `api`: the `max_players` field of a stream. It was stored but never enforced. Requests that still
  send it are accepted and the field is ignored.

### Security

- `database`: new databases and pre-import backups are readable only by their owner on Unix.
- `server`: a key read from `database.admin_key_file` is no longer printed at startup.
- `auth`: a successful login rechecks a ban that a concurrent request set.
- `srtla`: the first link of a pending group must come from the address that sent its REG1.
- `ingest`: pending handshake results are capped per source address, and accepted publisher
  handshakes that are not registered yet are bounded.

### Fixed

- `server`: `/healthz` and `/readyz` keep answering `draining` during the shutdown grace period.
- `database`: an SLS import refused by the checks before it starts leaves the old database
  unchanged. If a later step fails, restore the pre-import backup before going back to the old
  server.
- `api`: imported SLS API keys can be revoked, and their legacy access logs follow the configured
  retention. Over-long strings in access-log rows are cut.
- `player`: players still connected when a stream's exit delay ends are disconnected.
- `webhooks`: a deleted webhook gets no further queued deliveries.
- `srtla`: a closed group no longer stays bound to its stream in the status.
- `srtla`: the registration rate limit now covers every REG1 and REG2 from a source IP, also when
  the answer is REG_ERR or REG_NGP (`SEC-06`). REG2 has its own budget, eight times `reg_burst` and
  `reg_per_sec`.
- `srtla`: a KEEPALIVE of any length on a registered link is echoed and keeps the link alive;
  before, only 2, 10, 32 and 38 bytes were (`KA-02`, `TMO-01`).
- `srtla`: a REG2 with an unknown group ID gets REG_NGP also from an address whose own group is
  still pending; before, it got REG_ERR (`REG-05`).
- `srtla`: a repeated REG1 no longer discards the pending group, so a late REG2 still works. The
  same sender ID gets the same REG2 again, another one gets a second group (`TMO-04`).
- `srtla`: a slower link no longer makes the sender repeat packets that are only late. libsrt's
  periodic loss report lists them as missing; the receiver now holds such reports back for the delay
  it measures between the links (`srtla.receiver.nak_hold`, default on; metric
  `srtla_naks_held_total`).

## [0.1.5] - 2026-12-27

### Added

- `compatibility`: opt-in `compatibility.legacy_publisher_aliases` (default `false`) accepts stored
  path-based legacy SLS publisher IDs for existing canonical streams over SRT, SRTLA and supported
  SRT access-control stream IDs. Aliases are validated separately, stored as HMAC-SHA-256 digests
  plus masked hints, indexed by digest in `AuthSnapshot`, and managed transactionally through
  `GET`/`POST /api/v1/streams/{id}/publisher-aliases` and
  `DELETE /api/v1/streams/{id}/publisher-aliases/{alias_id}` or optional `publisher_aliases` on
  stream creation. `/api/v1/server` advertises `capabilities.legacy_publisher_aliases.supported` and
  `.enabled`. Existing keys, stats, players, takeover, passphrases, limits and NOALBS behavior stay
  canonical. When enabled, SLS import additionally preserves supported legacy publisher IDs as
  aliases and reports the count; unsupported IDs or conflicts roll the import back. See
  `docs/API.md` and `docs/MIGRATION.md`.

- `compatibility`: opt-in `compatibility.legacy_stats_mode` (restart-level, default `"disabled"`,
  values `"legacy_sls_1_5"` and `"legacy_sls_1_0"`) serves the legacy SLS stats paths without
  changing the modern authenticated `/stats?key=…`, `&slsstats`, `&openirlstats`,
  `/stats/{publisher}?key=…`, `/api/v1/stats` or `/api/v1/stats/{publisher}` routes.
  `"legacy_sls_1_5"` serves `GET /stats/{player_id}` (default SLS 1.5.2 body with SRTLA
  peers/totals, or deprecated `publishers.live` camelCase body with `?legacy=1` plus
  `Deprecation`/`Warning` headers); as in SLS 1.5.2, a connected publisher's key or old id (stored
  alias) works on that path too; `"legacy_sls_1_0"` serves `GET /stats/{publisher_id}` keyed by the
  requested ID, resolving exact stored legacy aliases in O(1) independent of alias authentication.
  Responses preserve online/offline, invalid-ID HTTP codes, numeric types and units; legacy
  byte-loss, byte-drop, receive-rate and bandwidth fields come from the cached libsrt `SrtSample`
  (`byteRcvLossTotal`, `byteRcvDropTotal`, `mbpsRecvRate`, `mbpsBandwidth`), and `throughput` uses
  `mbpsRecvRate * 1000` (SRTLA peers override it on 1.5.2). `reset` is accepted but ignored so
  public legacy requests cannot reset modern cumulative counters. `/api/v1/server` advertises
  `capabilities.legacy_stats.{supported,enabled,mode}`. Legacy modes are opt-in unauthenticated
  compatibility endpoints with documented firewall/rate-limit requirements. See `docs/API.md`,
  `docs/STATISTICS.md`, `docs/CONFIGURATION.md` and `docs/MIGRATION.md`.
- `api`: `GET /api/v1/publisher-aliases` (requires `read`) lists aliases of all active streams in
  one flat request (`stream_id`, `id`, `alias_hint`, `created_at`), ordered by `stream_id` and alias
  id. Panels use it once instead of one alias request per stream (N+1 fix); per-stream alias
  endpoints remain.
- `panels`: all public and private panel branches feature-detect `capabilities.legacy_stats` from
  `/api/v1/server` and show mode-dependent legacy stats URLs (`legacy_sls_1_5`: player default plus
  `?legacy=1` URLs; `legacy_sls_1_0`: publisher URL) alongside the recommended modern authenticated
  URLs. Old or disabled backends hide legacy URLs; IDs that HTTP clients would encode or normalize
  (such as `.`, `..` or empty segments) suppress the legacy URL while keeping the modern URL. Alias
  validation and messages drop `~` and `:`.

- `ci`: databases created by the original OpenIRL 1.5.2 server and by every earlier release are
  migrated with real streams on each change (`scripts/migration-check.py`).

### Changed

- `compatibility`: legacy publisher aliases now accept only ASCII letters, digits and `-._` per
  non-empty non-dot path segment plus `/`; `~` and `:` are rejected. The regular
  `validate_stream_key()` rules are unchanged.
- `api`: legacy stats paths are percent-decoded once and answer with
  `Access-Control-Allow-Origin: *`, both as in the original SLS servers; modern routes send no CORS
  headers. Path validation rejects double encoding, backslashes, control characters, whitespace and
  empty/dot segments; lookup uses the precomputed O(1) `AuthSnapshot` indexes, so no SQLite query is
  added per request or media packet. Tests cover real SRT/SRTLA publishers, concurrent legacy
  polling, offline/invalid IDs and modern-selector precedence.

### Security

- `api`: access logs, log lines and metrics redact `/stats/{credential}` paths to `/stats` in
  addition to stripping query strings, so legacy aliases, player keys, publisher keys and stats keys
  in those paths never reach logs. Legacy stats bodies never disclose a canonical publisher key the
  caller did not send or another stream's credential (the 1.0.1 body repeats the requested ID);
  legacy modes require explicit opt-in and no unauthenticated stats route exists by default.
- `auth`: a write that finishes late can no longer replace a newer auth snapshot, which could bring
  a just revoked key or alias back, and a snapshot rebuild that fails after a committed write is
  retried every second.

### Fixed

- `database`: an SLS publisher path that is also a player id stopped the import with aliases on by
  an error about a stats key that named no stream. The start now lists every id it cannot keep as an
  alias, by its `stream_ids` row, and `--check` reports the same list before the migration instead
  of passing. A refused start leaves the file as it was; it used to rename the old `access_logs`
  table and add empty ones.
- `database`: the import log counts the SLS API keys it carried over; it always said `api_keys=0`.
- `docs`: `--check` only reads. The migration guide still described it as performing the import.
- `panels`: legacy SLS stats URLs are suppressed for IDs that HTTP clients would normalize or
  require encoding for (such as `.`), while the modern authenticated URL remains shown. A failed
  stream creation keeps the legacy publisher alias field, and player management API error logs
  redact player keys from the path and exception text.
- `release`: pushing a `v*` tag skipped every job after the tag and version check, so the run
  reported success without building or publishing a release. The tag-ensure job now runs on tag
  pushes too, and a tag still has to match `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` and lie on
  the default branch.

## [0.1.4] - 2026-12-25

### Changed

- `stats`: `/stats` and `/api/v1/stats` answer without waiting for the database or for a media
  thread. On a 4-core machine the server went from 13 700 to 100 000 `/stats` requests/s, and CPU
  time per request from 101 to 20 µs; the bodies are byte for byte the same and still computed for
  every request. See [PERFORMANCE.md](docs/PERFORMANCE.md#statistics-requests).
- `database`: access log rows are written in batches about 100 ms after their request instead of
  during it. Every request keeps its own row; a crash can lose the rows of the last moment, a normal
  stop writes them. While the database cannot be written, up to 200 000 rows wait and further ones
  are dropped with a warning.
- `api`: `api.rate_limit_stats` defaults to 300 requests per minute and address instead of 120.
  NOALBS asks once a second and reads a 429 as offline, so three instances behind one address could
  switch to the offline scene during a running stream. A value set in the configuration file still
  applies.
- `srtla`: the receiver thread rebuilds its uplink map only when a group or a link changed, not
  after every poll.

### Fixed

- `player`: a player's `latency=` request was parsed, clamped and reported in `/api/v1/sessions` but
  never applied to its socket; libsrt only accepts `SRTO_LATENCY` before the handshake completes.
  The stream-id lookup now strips the query and the listen hook sets the latency on the player's
  socket.
- `worker`: libsrt reports `SRT_ETIMEOUT` from `srt_epoll_wait` as `-1`, so the media worker skipped
  `check_kicks()` and `tick()` on every idle timeout and a kicked publisher stayed registered
  without traffic. A timeout is an empty event set now, and sending a command wakes the worker's
  poll.
- `registry`: two handshakes for a free stream could both pass the takeover policy before either
  registered, letting the second bypass `takeover = 0` and `1`; the policy is re-checked under the
  registry lock and a stale worker hand-off cannot replace the registered publisher. A stream's idle
  timeout is measured from when its publisher left, not from the end of the exit delay.
- `egress`: new players were accepted while a stream was draining, although there was nothing to
  send; only a live stream admits players now.
- `srtla`: an upstream socket's group binding is published when it opens and removed before it
  closes; a failed upstream socket is logged and skipped instead of stopping the SRTLA thread; a
  plain-SRT publisher no longer shows stale SRTLA links in stats. The first registered link, not a
  random hash-map entry, is the group's primary for `peer_ip`, bans and takeover.
- `server`: `SIGHUP` now reports every consumed setting (latency fields, `api.max_body_bytes`,
  limits, receiver and database options) and applies the registry timers as documented.
- `api`: player keys containing `/` work on `PUT /api/v1/streams/{id}/players/{player}`; rotating a
  key to itself answers 200; missing PATCH/DELETE resources answer 404; `streams.key` is created
  only when a passphrase is first stored, and a stored passphrase applies without a restart; API and
  metrics reflect `srtla.enabled`; API and stats rate limits have separate buckets; key listings
  show current `last_used`; a per-stream passphrase outside libsrt's 10 to 79 bytes is refused with
  400; a changed or missing `streams.key` while the server runs fails the write instead of sealing
  with a new key.
- `auth`: a stream's publisher, player and stats keys must differ from each other as well as from
  other streams' keys, on every write path; an active brute-force ban can no longer be pruned; a
  webhook URL needs a valid HTTP(S) host; redaction never shows a whole short key; access logs
  record the API key id and the client address used for rate limiting.
- `config`: equal explicit `ingest.listen` and `egress.listen` addresses (or an SRTLA listener on
  the ingest address) fail validation; port 0 is exempt. `--sls-config` reports the actual
  `http_port` bind.
- `scripts` and CI: the audit run-2 hardening fixes interop cleanup and port reservation, pins the
  Moblin download to the selected tag, makes Android staging pick the real version, extends the
  conformance, docs and YAML checks, checks the release branch before pushing a tag, and adds
  advisories, REUSE, conformance and the script self-tests to `verify-all.sh`.
- `api`: when more than 128 clients connected at once, the kernel dropped handshakes and those
  clients waited a second or more. The accept queue is now as long as the system allows
  (`net.core.somaxconn`), up to 4096.
- `api`: a client that vanished without closing its connection kept a socket until the server
  stopped. TCP keepalive now finds it after a few minutes; idle and slow clients are not cut off.
- `webhooks`: an event no longer makes a media or accept thread wait for the database.

## [0.1.3] - 2026-12-22

### Security

- `/stats` and the single-stream `stats.v1` bodies no longer include the stream's `publisher` key or
  its internal `stream_id`. The publisher key is the credential that allows publishing, so anyone
  holding a stats key, a player stats key or (by default) a player key could read it from the stats
  body and take over the stream. The admin-only `GET /api/v1/stats` list keeps a top-level
  `stream_id` so its entries stay attributable.

### Added

- `stats`: `stats.v1` now exposes libsrt's cumulative too-late drops as `pkt_rcv_drop_total`
  (`pktRcvDropTotal`) and each connected player's drop counter as `player_drops` (`id`,
  `packets_dropped`), without exposing player keys; `/api/v1/sessions` players include the matching
  `id`. SLS `pktRcvDrop` and OpenIRL `dropped_pkts` now carry the libsrt too-late drop total instead
  of the worker pool drop counter `pkt_dropped_total`.

### Changed

- `ingest`: the default of `ingest.max_bitrate_kbps` rises from 20000 to 50000, so a publisher well
  above 20 Mbit/s at a high latency no longer overflows its receive buffer. The value only sizes the
  SRT buffers and limits nothing. A buffer that fills up completely can now take about 75 MB instead
  of 30 MB per connection; set the old value to keep the lower ceiling.

### Fixed

- `ingest`: a bonded SRTLA publisher kept the 30-packet / 50 ms loss-report wait, about 40 ms at 8
  Mbit/s, far below the spread between mobile links, so packets that crossed slower links were
  requested again too early and the retransmissions competed with the media. SRTLA publishers now
  get a floor of 300 ms and 1000 packets on the internal listener and worker
  (`loss_report_max_ms = 0` or `loss_max_ttl = 0` still keeps a fixed packet count). In a 15 s
  three-link netem run (40/90/180 ms RTT, jitter 20-50 ms, 1-3 % loss, 6/5/4 Mbit/s caps, 7.4 Mbit/s
  video + AAC, 3000 ms sender latency), MPEG-TS continuity errors fell from 338 to 0 and decoded
  audio from 11.712 s to 11.947 s, matching the OpenIRL fork receiver.
- `ingest`: a passphrase of 64 to 79 bytes was stored one byte longer than a standard SRT sender
  sends it (the NUL terminator was counted), so the key exchange failed for exactly those
  passphrases. Shorter ones were unaffected.
- `database`: a failed import of an SLS `streams.db` left the rows of the half import behind without
  the import marker, so the next start failed on the publisher UNIQUE constraint instead of
  retrying. The import is one transaction now; after a failure, start again.
- `api`: one token could be a publisher key of one stream and a player or stats key of another, so
  it authenticated on both listeners. Creating such a key answers 409 now, as documented; an
  existing database with a collision is not changed, reissue the affected key.
- `api`: `PATCH /api/v1/streams/{id}` with an empty body answered 400 "stream does not exist"; it
  returns the unchanged stream now, and 404 for an unknown id.
- `registry`: the cleanup of a replaced publisher could report its successor offline, admit a third
  publisher and free its slot. The state transition is atomic with the removal now.
- `worker`: a publisher takeover left the old socket's descriptor in the worker's reverse map, which
  grew with every takeover.
- `server`: `server.publisher_exit_delay` and `server.idle_streams_timeout` take effect on `SIGHUP`
  as documented; before they stayed at their startup values although the reload reported success.

## [0.1.2] - 2026-12-19

### Fixed

- `egress`: the player listener was configured with `ingest.latency_ms` instead of
  `egress.latency_ms`. libsrt refuses latency changes on an accepted socket, so every player
  inherited the publisher's (much lower) latency and the documented default player latency and the
  per-player clamp never reached the socket. The listener now carries `egress.latency_ms`; an
  integration test reads `SRTO_RCVLATENCY` back from the bound listener.
- `api`: the rate limiter keyed on the proxy's address even with `api.trust_forwarded_for` on, so
  all clients behind the proxy shared one bucket, while authentication already used
  `X-Forwarded-For`. Both now use the same client address, and that address is the rightmost
  `X-Forwarded-For` entry - the one the trusted proxy appended. The entries left of it are the
  client's own claim and would let it pick a fresh bucket per request.
- `runtime`: a write to the database by another process (a panel sharing the file) was never picked
  up, although `PRAGMA data_version` polling is documented and the snapshot already carried the
  version. The auth snapshot is now reloaded when another connection changed the file.
- `main` (Windows): the interrupt stub dropped the only sender of the signal channel, so the main
  loop saw it disconnected and the server shut down right after startup. The handler is now kept for
  the life of the process. Type checked for the Windows target; CI does not build Windows.

## [0.1.1] - 2026-12-18

### Fixed

- Publisher receive buffers were sized for `ingest.latency_ms` (the minimum, 120 ms by default)
  instead of the latency a publisher actually negotiates. At 1 s or more libsrt dropped packets with
  "No room to store incoming packet". They are now sized for `ingest.max_latency_ms`, or 8000 ms
  when that is `0`, and the server warns when a publisher negotiates more than that.
- Player send buffers are sized for `egress.max_latency_ms` instead of the publisher's minimum
  latency.
- A player for a stream that has not been published since start (or was idle long enough to be
  dropped) is refused with 404 like any stream that is not live, not with 503.
- Refused handshakes no longer log two libsrt warnings each; the server logs the decision at debug
  level.

## [0.1.0] - 2026-12-18

First release: the first working implementation, alpha quality. Ingest, egress, SRTLA, the database,
the API and the stats are tested on real sockets and with real clients; measurement on dedicated
hardware and long soaks are still open. See `docs/IMPLEMENTATION-STATUS.md` for what is measured and
what is not.

### Breaking changes

- `/stats` always requires the stream's stats key. The unauthenticated aggregate mode and the
  `api.require_stats_key` setting are gone, and a config file that still contains the key stops the
  start (unknown fields are rejected). Create the streams with a stats key and query
  `/stats?key=<stats_key>`.
- The SLS-compatible body (`&slsstats`) keys its publisher entry by the fixed name `live`, not by
  the stream's publisher key. A NOALBS instance must use `live` as its publisher name; the publisher
  key stays in `stats.v1` and in the API routes.
- `limits.takeover` is gone. It was never read: the takeover policy is the stream's own (`takeover`
  in the stream API). A config file that still contains the key stops the start.
- A stream's own passphrase is now enforced (see Changed); a stream passphrase outside 10..79 bytes
  is refused by the API. A stream that already stores one outside that range refuses every publisher
  until it gets a new passphrase, or `""` / `null`, through `PATCH /api/v1/streams/{id}`; the API
  never returns the stored value, so set it again rather than look it up.

### Added

**Native SRT**

- Vendored Haivision libsrt 1.5.7 (MPL-2.0, unmodified) with a CMake build.
- Hand-written FFI for the subset the server uses; no `bindgen` at build time.
- A compile-time ABI probe that refuses a fork or a different release.
- libsrt is shut down by an `atexit` handler registered after `srt_startup`, before its global
  destructor runs, so the process does not corrupt the heap at exit (seen as
  `double free or corruption` after a test binary passed).
- Safe wrapper: RAII sockets, listener with a panic-safe pre-accept hook, epoll with a self-pipe
  wake path, statistics mapping, computed buffers.

**SRTLA**

- An independent SRTLA receiver in `crates/srtla`: packet layer, sans-IO core and a mio driver.
- Registration with 256-byte group ids, link aggregation, 10-packet ACK batching, keepalive echo,
  timeouts, bounded tables and per-IP rate limiting.
- Link-quality ACK throttle: a link that reorders or duplicates more than its peers gets fewer SRTLA
  ACKs (`[srtla.receiver] ack_throttle`, default on). It uses local arrival order only;
  sender-reported values never steer it.
- The public SRTLA socket requests 4 MiB send and receive buffers (the kernel may cap them), so
  bonded bursts are not dropped before the receiver sees them.
- Link recovery: a link that resumes after 5 s of silence gets a clean throttle window and 10 s at
  full ACK rate.
- Exact upstream NAK repeats within 10 ms are forwarded once per group.
- Header-only SRT KEEPALIVE, SHUTDOWN and ACKACK packets from a sender get the four zero bytes
  libsrt requires before they are forwarded, so senders that leave the filler out keep their RTT
  measurement (`control_padded` counter).
- `srtla_links_throttled` gauge, and `ack_stride` in the per-link statistics.
- Per-link statistics: state, age, uptime, retransmissions, RTT, throughput, inter-arrival jitter,
  relative one-way delay and duplicates.
- Unique link bitrate and link share: a group-wide, bounded sequence window attributes each SRT
  packet to the link that delivered it first, so `links[].unique_kbps` is not inflated by copies on
  other links and `share_pct` shows how the group's payload splits over one window common to all
  links. A sequence number older than the window is not attributed. The OpenIRL `peers[].bitrate`
  uses the unique rate.
- A fuzz target that drives the classifier and the receiver.

**Server**

- SRT ingest with pre-accept authentication, takeover policies, a listener passphrase and bitrate
  limits.
- `ingest.max_latency_ms`: a publisher whose negotiated receive latency exceeds it is closed after
  accept with a warning (`0`, the default, disables the check). `latency_min`/`latency_max` from an
  `sls.conf` set it together with the publisher latency floor, so a migrated configuration keeps
  SLS's behaviour.
- SRT egress with player admission, latency clamping and slow-player eviction.
- Media worker per stream shard: packet pool, single-copy fan-out, reaping.
- SRTLA integrated through a loopback-only internal listener with the group-to-uplink map, so the
  real client address reaches the listen callback.
- SQLite with WAL, fail-closed startup, a one-way SLS import with backup, and an import marker.
- An imported SLS player gets its own stats key; its old player key keeps working as a stats key, so
  existing stats URLs survive a proxy rewrite.
- Encrypted stream passphrases with a key file next to the database.
- Per-stream stats keys, SLS-compatible `/stats`, `stats.v1`.
- `stats.v1` reports `pkt_reorder_tolerance`, `pkt_belated_total` and `belated_avg_ms` from libsrt's
  reorder tolerance and belated-packet counters.
- `ingest.loss_report_max_ms` (default 50 ms) sets a target for how long a gap waits for reordered
  packets: at low packet rates the worker lowers a publisher's `SRTO_LOSSMAXTTL` to the packets that
  arrive in that time, never above `ingest.loss_max_ttl`.
- Player-level stats keys: every player has its own `sts_` key, stored as HMAC hash plus hint in
  `player_keys` (added in place; an existing pre-release database gets a generated key per player
  row). It can be supplied or is generated on stream creation and on
  `POST /api/v1/streams/{id}/players` (a player that stays keeps its key), rotated with
  `POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`, and is shown once. `GET` responses
  show only its hint; a removed player's key and stats key stop resolving immediately.
- `/stats?key=` accepts the stream's stats key, any player's stats key, and any player key
  (`api.player_key_as_stats_key`, default on) in all three formats.
- Fixed prefixes for generated keys: publisher keys `live_…`, player keys `play_…`, stats keys
  `sts_…` (was `sk_…`; existing stats keys keep working, since only their hash is stored). Keys
  supplied through the API need no prefix.
- Own keys through the API: `stats_key` on `POST /api/v1/streams` and an optional `{"stats_key":…}`
  body on `rotate-stats-key`, next to the existing `publisher_key` and `player_keys`. A stream
  created without `player_keys` gets one generated `play_` key; `[]` still creates one without
  players.
- `POST /api/v1/streams/{id}/players` validates its keys like stream creation (before, any string,
  including a path, was stored), answers 404 for an unknown stream and 409 for a key another stream
  owns. A taken player key on `POST /api/v1/streams` no longer leaves a stream behind without its
  players.
- Atomic player endpoints: `PUT /api/v1/streams/{id}/players/{player}` adds or updates exactly one
  player (201 when added or moved, 200 when it already belongs to the stream, 409 for another
  stream's key unless `?move=1`), and `DELETE /api/v1/streams/{id}/players/{player}` removes exactly
  one and disconnects its session. Both run in one database transaction, so concurrent requests
  cannot lose a player like the list replace can.
- REST API v1 with RFC 9457 errors, ordered permissions and rate limiting.
- Webhook signing, retry and delivery.
- Hand-written Prometheus text.
- Graceful shutdown with a documented order, and `SIGHUP` reload.
- `--sls-config`: translate an `sls.conf` into this server's TOML.

**Tooling**

- `scripts/smoke-test.sh`: drives the real binary end to end.
- `scripts/conformance-check.sh`: probes a running server and asserts the protocol rules.
- `scripts/verify-all.sh`: every local gate in one command.
- `scripts/matrix-srtla-send.sh --self-test`: pins the sender command line for every `SENDER_KIND`.
- Plain SRT is tested like SRTLA: `SENDER_KIND=direct|ffmpeg` publish straight to the ingest port,
  `TRANSPORT=srt` for the loss test, a `transport` axis (`srtla`, `srt`) in the interop matrix (apps
  included) and the soak test, a `srt-interop` CI job. Every verdict checks that the publisher took
  the intended path.
- CI: fmt, clippy, tests on two runners, interop against `irlserver/srtla_send` and BELABOX
  `srtla_send`, protocol conformance, loss resilience, Miri, fuzzing, SBOM, REUSE and `cargo-deny`.
- `abi-matrix` workflow: builds and links `sls-srtla` in an Alpine container for all eight shipped
  platforms (amd64, arm64/v8, riscv64, 386, s390x, arm/v7, arm/v6, ppc64le) whenever the SRT layer
  or the lockfile changes.
- `VERSIONING.md`: the version scheme, what counts as a breaking change, and the release procedure.
- Release workflow (`.github/workflows/release.yml`): a `v*` tag, or a manual run that creates the
  tag, verifies the tree and publishes a GitHub Release with the source tarball, SHA-256 checksums,
  an SBOM and the CHANGELOG section as notes. No binaries or container images; nothing is published
  to crates.io.
- `scripts/release-check.py`: checks that a tag matches `Cargo.toml`, `Cargo.lock` and
  `CHANGELOG.md`, and extracts the release notes.
- `docs/STATISTICS.md`: how `stats.v1`, the SLS and the OpenIRL bodies are built, field by field,
  with units, sources, `null` rules and the values that are not measured yet.

### Changed

- Release workflow: a release no longer builds or publishes Linux binaries, and there are no
  container images. A GitHub Release carries the source tarball, the SBOM, SHA-256 checksums and the
  CHANGELOG section; operators build `sls-srtla` from source.
- `ingest`: a stream's passphrase is applied. The listen hook sets it on the publisher's connection
  before libsrt's key exchange, in place of `ingest.passphrase`, and an unencrypted caller is
  refused for that stream even where `allow_unencrypted` is `true`. Before, it was stored but never
  used.

### Fixed

- `api`: `POST /api/v1/streams` with the publisher key of a deleted stream answered 409, because
  `DELETE` only deactivates the row and the key stays UNIQUE. The inactive row is now reused: it is
  activated again, name, description, limits, passphrase and stats key are replaced, and the given
  player keys (with their stats keys) are recreated. The response is the same as for a new stream.
  An active publisher key still answers 409.

- CI: the NOALBS checks (`noalbs-stats`, `noalbs-live`) read the SLS body under the publisher name
  `live`. After the switch to `live` they still used the stream's publisher key, so the stats check
  failed and NOALBS read the stream as offline.

- `stats`: `pkt_loss_total`, `pkt_loss_rate`, `pkt_retrans_total`, `pkt_reorder_distance` and
  `buffer_ms` were fixed placeholders (`0` or `null`) and `health` a constant `1.0`. The worker now
  samples libsrt's receive counters with each closed bitrate window; the loss rate covers that
  window, and `health` is derived from its loss and too-late drop rates. The SLS
  `pktRcvLoss`/`msRcvBuf` and OpenIRL `buffer` fields carry the real values too.
- `stats`: `latency_ms`, and with it the SLS `latency` and OpenIRL `latency` fields, reported the
  configured `ingest.latency_ms` instead of the value negotiated with the connected publisher. The
  negotiated `SRTO_RCVLATENCY` is now stored on the publisher session at accept and reported; the
  configured value is only the fallback when nothing was read.
- `api`: `POST /api/v1/api-keys` answered with `"id": 0`; it now returns the new key's id.
- `secret`: API and stats keys are stored as HMAC-SHA-256 under a server secret (`streams.hashkey`,
  created with the database) instead of plain SHA-256, so a copy of the database alone cannot test a
  key. API keys imported from SLS keep their SHA-256 hash, marked as legacy, until their first use
  rehashes them. A missing secret next to a database that holds keys stops the start with exit 78.

- `db`: importing an SLS database no longer fails on its `access_logs` table. SLS ships
  `access_logs` with a `timestamp` column, so `CREATE TABLE IF NOT EXISTS` kept it and the own index
  on `at` aborted the first start with exit 78. The legacy table is renamed to
  `sls_access_logs_legacy` (rows kept) before the own schema is created; the import test fixture now
  ships the real SLS table.

- `srt-sys`: the ABI check no longer compares against x86_64 constants. The Rust field lists now
  generate C mirror structs and the C compiler asserts every field's offset and size against
  `srt.h`, so 32-bit x86 (where `i64` is 4-byte aligned) and every other shipped architecture build
  again. The check is compile-time only and needs no runnable target binary, so native, QEMU and
  cross builds validate the same way.
- `srt-sys`: 32-bit ARM links `libatomic`. On armv6, g++ lowers libsrt's 64-bit atomics to
  `__atomic_load_8`/`__atomic_store_8`, which the final link did not resolve (the arm/v6 Docker
  build failed with `undefined reference`).
- `docs`: stale references removed: `SRTLA.md` listed test files that no longer exist (now the real
  test layout and counts), `ARCHITECTURE.md` linked a planning directory that is not in the
  repository, and `REUSE.toml` still called the vendored libsrt a submodule.

- `ingest`/`egress`: the listen hook's result is matched to the accepted socket by its id instead of
  by order. A handshake that libsrt refused after the hook (a wrong passphrase) left its result in
  the queue, and the next publisher or player was given that stream.
- `egress`: `egress.max_players_total` counted every player ever admitted and never gave a slot
  back, so after that many connections every player was refused with 429. It now counts the live
  players.
- `ingest`: `ingest.max_streams` was never enforced (its counter was never increased). It now counts
  the streams with a live publisher or an accepted handshake, shared by the public and the SRTLA
  listener; a reconnect that replaces a live publisher needs no new slot but keeps the stream's one.
- `ingest`: `streams.takeover = 2` ("always") behaved like `1` ("same address"), so a publisher
  reconnecting from another address was refused.
- `srtla`: the 32-byte KEEPALIVE that `SRTLA.md` lists as valid is echoed instead of dropped, and an
  unimplemented type in the SRTLA range `0x9000..=0x92FF` is dropped instead of forwarded to libsrt
  as SRT control.
- `srt-sys`: `SRT_EPOLL_ET` was `1` (the value of `SRT_EPOLL_IN`) instead of `1 << 31`. Unused so
  far.
- `server`: an HTTP API port that cannot be bound stops the start with exit 78 before the "ready"
  line; before, the server ran on without an API.
- `config`: a duration such as `"400000000000000000m"` that overflows is an error instead of a
  wrapped value (release) or a panic (debug).
- `worker`: a player that left between accept and hand-off stayed in the registry and kept its slot.
- Webhooks: `server.shutdown` was lost. The queue was shut down only if its `Arc` could be
  unwrapped, which never happened, so the process exited before the event was sent. Shutdown now
  delivers what is queued, for at most 5 s.
- `srtla`: after an SRT reconnect on a retained group, a link's sequence window did not move to the
  new SRT session, so every packet could count as reordered and demote the link. Both windows now
  re-anchor on a far-behind number only shortly after an SRT handshake passed through the group, and
  never on a marked retransmission, so an old retransmission no longer resets the group's unique
  window either.
- Webhooks: shutdown waits at most 5 s also when an endpoint stalls; a request in flight is cut off
  at the drain deadline.
- API: a stream update with a refused passphrase no longer applies the other fields of the same
  request.
- API: `null` in a stream `PATCH` now clears the field, as documented; before, it was read as an
  omitted field and changed nothing.
- `srtla`: the public socket is read in batches of 256 datagrams, so a flood cannot starve the
  timers and the return path.
- Docs: what happens at `max_groups`, the ACK reserved field and the registration rate limiter's
  collision behaviour now match the code.

### Known gaps

- The `srtla.link.up` and `srtla.link.down` webhook events are accepted but not emitted yet.
- Throughput on dedicated hardware with `tc netem`, a long soak, and the reordering measurement are
  still open; see `docs/IMPLEMENTATION-STATUS.md`.

[Unreleased]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.6...v0.2.0
[0.1.6]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/AlexanderWagnerDev/sls-srtla/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/AlexanderWagnerDev/sls-srtla/releases/tag/v0.1.0
