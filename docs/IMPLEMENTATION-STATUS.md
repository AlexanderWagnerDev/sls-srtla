# Implementation status

What works, what is verified by running, and what is still open. The honest short version, as of
0.2.0 (alpha): the server works and is tested on real sockets and with real clients; NOALBS reads it
through its existing SLS and OpenIRL adapters. A native NOALBS adapter and dedicated-hardware
measurements remain open.

## Project scope

A standalone SRT Live Server with integrated SRTLA reception, SRT playback, stream management,
authentication, statistics and operational tooling. Cluster coordination and forwarding, external
panel-specific legacy APIs, encoder/sender implementations, other streaming protocols and OBS scene
automation itself are not part of this server. NOALBS is an external consumer, not a bundled
service. Compatibility is explicit; it does not mean implementing every endpoint of other projects.

## Components

| Component                                                                   | State           | Evidence                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| --------------------------------------------------------------------------- | --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `srt-sys` and `srt`                                                         | done            | vendored libsrt 1.5.7, generated C ABI check against `srt.h`, RAII wrapper                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `srtla` receiver                                                            | done            | 152 tests: unit, proptest, UDP loopback (IPv4 and IPv6); ACK throttle from locally measured reordering and duplicate ratios                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| SRTLA in the server                                                         | done            | interop with `irlserver` and BELABOX `srtla_send`, 2 links, media to a player                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| SRT ingest and egress                                                       | done            | end-to-end tests through libsrt                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Publisher gates                                                             | done            | rule-by-rule tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Player stats keys                                                           | done            | every player has its own `sts_` key (hash + hint in `player_keys`, added in place with a backfill for pre-release databases), `/stats?key=` accepts the stream stats key, a player stats key and (by default) the player key, a rotate endpoint per player, and the SLS import gives every player a key; unit, API, migration and end-to-end tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Atomic player endpoints                                                     | added           | `PUT`/`DELETE /api/v1/streams/{id}/players/{player}` change exactly one player in one transaction: idempotent add (200/201), 409 for another stream's key unless `?move=1` (moves and keeps the stats key), delete disconnects the player's session; API tests including two parallel adds that keep both players                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Publisher latency                                                           | fixed           | `sls.conf`'s `latency_min` only reached the player clamp, so the publisher kept the 2000 ms default and a sender asking for more was capped by it; no maximum existed. `latency_min`/`latency_max` now also set `ingest.latency_ms`/`ingest.max_latency_ms` (0 = no limit), a publisher above the maximum is closed after accept with a warning, and `stats.v1`, SLS `latency` and OpenIRL `latency` report the negotiated value. Unit and end-to-end tests over plain SRT and the internal SRTLA listener.                                                                                                                                                                                                                                                                                                                                                                |
| SRT buffer sizing                                                           | fixed           | publisher receive buffers were sized for `ingest.latency_ms` (the minimum, 120 ms), so at 20 Mbit/s they held 1234 packets and a sender at about 1.3 s overflowed them ("No room to store incoming packet"). libsrt allocates them during the handshake, so they are now sized for `ingest.max_latency_ms` (8000 ms when 0); a publisher above that is warned about at accept. Player send buffers follow `egress.max_latency_ms`. Unit tests for both plans; not measured on real uplinks yet                                                                                                                                                                                                                                                                                                                                                                             |
| Player rejection for an offline stream                                      | fixed           | a stream never published since start (or dropped as idle) answered 503, others 404; now 404 throughout, as documented. libsrt's two warnings per application rejection are lowered to debug, the listener logs `handshake rejected` at debug; gate and log-level tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| Media worker, fan-out, slow player                                          | done            | unit and end-to-end                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| Registry, takeover, limits                                                  | done            | unit tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| SQLite, fail-closed startup, SLS import                                     | done            | tests against a real SLS schema                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Legacy publisher aliases                                                    | added           | opt-in `compatibility.legacy_publisher_aliases` (default off, restart to toggle), separate strict path validator, HMAC-hashed SQLite aliases with FK/unique/index and transactional CRUD/stream creation, constant-time digest index in `AuthSnapshot`, atomic SRT/SRTLA/access-control auth with canonical stream identity, capability in `/api/v1/server`, opt-in SLS import with rollback/report, panels updated across all target branches, `GET /api/v1/publisher-aliases` aggregate listing replacing panel N+1 calls; unit/API/store/migration/lib-SRT tests. Validator now accepts only ASCII letters, digits and `-._` per non-empty non-dot segment plus `/` (`~` and `:` rejected) in backend and panels                                                                                                                                                        |
| Legacy stats compatibility                                                  | added           | opt-in restart-level `compatibility.legacy_stats_mode` (`disabled`/`legacy_sls_1_5`/`legacy_sls_1_0`, default disabled); `legacy_sls_1_5` serves `GET /stats/{player_id}` SLS 1.5.2 default + SRTLA totals/peers or `?legacy=1` camelCase `publishers.live` with `Deprecation`/`Warning`, also by publisher key or stored alias while connected; `legacy_sls_1_0` serves `GET /stats/{publisher_id}` ten-field response keyed by requested ID resolving exact stored aliases in O(1) independent of alias auth; explicit modern selectors always auth; `reset` ignored; strict path safety after one percent-decoding, CORS for any origin on the legacy routes only; capability `legacy_stats`; no per-request DB; access-log redaction; unit/API/store/runtime + real SRT and bonded SRTLA end-to-end and concurrent-load tests; golden modern bodies unchanged          |
| SLS import with an existing `access_logs`                                   | fixed           | SLS's `access_logs` (`timestamp`) made the own schema's index on `at` fail, so a first start on an upgraded SLS volume exited 78; it is renamed to `sls_access_logs_legacy` (rows kept) before the schema is created, and the import fixture now ships the real table                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Auth, keys, brute force                                                     | done            | unit tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Key prefixes and own keys                                                   | done            | `live_` publisher, `play_` player, `sts_` stats key, for generated keys; own keys through the API need no prefix (token rules, stats key at least 8 characters); API tests for each rule                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| API v1, SLS/OpenIRL stats, metrics                                          | done            | API and serialization tests; the NOALBS v2.21.3 release reads the SLS and OpenIRL shapes from a live server in CI (`noalbs-live`, see below)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| SLS stats publisher key                                                     | changed         | the SLS body uses the fixed key `live`, matching the NOALBS config, instead of the stream's publisher key                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Stats body identity leak                                                    | fixed           | `stats.v1` returned the stream's publisher key (the publishing credential) and internal `stream_id`, so a stats key, player stats key or player key could read the publisher key and publish to the stream. Both fields are removed from the single-stream bodies; the admin-only `/api/v1/stats` list wraps each snapshot with a top-level `stream_id`. API and end-to-end tests cover both                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Unauthenticated `/stats` mode                                               | removed         | `api.require_stats_key` is gone; modern `/stats` always needs the per-stream stats key. Only explicit opt-in `compatibility.legacy_stats_mode` serves the legacy SLS 1.5.2/1.0.1 compatibility paths (default disabled, documented security caveats)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| Stream-level loss, retransmission, reorder, buffer and health in `stats.v1` | fixed           | were fixed `0`/`null`/`1.0`; now sampled from libsrt with each closed bitrate window (`SrtSample`), loss rate per window, `health` from loss and too-late drops; unit tests for the window maths and an end-to-end test over a real libsrt socket                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Too-late drops and per-player drops in `stats.v1`                           | done            | `pkt_rcv_drop_total` carries libsrt's cumulative `pktRcvDropTotal`, and `player_drops` lists each connected player's `packets_dropped` without its connection key; `/api/v1/sessions` players carry the matching `id`. SLS `pktRcvDrop` and OpenIRL `dropped_pkts` map to `pkt_rcv_drop_total` instead of the worker pool drop counter; unit tests pin the serializers and an API test checks `stats.v1` and `/api/v1/sessions`                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Key hashing                                                                 | changed         | API and stats keys as HMAC-SHA-256 under `streams.hashkey`; imported SLS API keys verified once against SHA-256, then rehashed; tests for the secret file, a lost secret, restart and the rehash                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `POST /api/v1/api-keys` id                                                  | fixed           | answered `"id": 0`; now the row id, tested against the list and `DELETE`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Stream create after delete                                                  | fixed           | `DELETE /api/v1/streams/{id}` only sets `active = 0` and the publisher key stays UNIQUE, so a later `POST` with the same key answered 409; the inactive row is now reused (activated, name, description, limits, passphrase and stats key replaced, the given player keys with their stats keys recreated) and an active key still conflicts; API test for delete → create with the same publisher, player and stats key                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Reorder tolerance and belated packets in `stats.v1`                         | done            | `pkt_reorder_tolerance`, `pkt_belated_total` and `belated_avg_ms` from libsrt's `pktReorderTolerance`, `pktRcvBelated` and `pktRcvAvgBelatedTime`, sampled with each closed bitrate window; the average is `null` while no packet was belated; unit tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Header-only KEEPALIVE, SHUTDOWN, ACKACK over SRTLA                          | done            | the receiver appends the four zero bytes libsrt requires before it forwards them, so a sender that omits the filler keeps its RTT measurement; other types and packets with a payload pass unchanged; unit tests in `packet.rs` and `receiver.rs`. Plain SRT publishers are not covered: their packets reach libsrt directly, and libsrt stays unmodified                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Time target for the loss report                                             | done            | `ingest.loss_report_max_ms` (50 ms): once per second the worker turns each publisher's packet rate into a packet count and sets the socket's `SRTO_LOSSMAXTTL` to it, at most `ingest.loss_max_ttl`; smaller values at once, larger ones only a quarter above the current one; failed socket updates leave the applied value unchanged and can be retried. A target, not a deadline (sampled once per second, at least one packet). Uses only the public socket option, no libsrt patch. Unit tests for the rule and a libsrt loopback test that the option applies on a connected socket                                                                                                                                                                                                                                                                                  |
| SRTLA reorder wait under impairment                                         | fixed           | stock libsrt reported a reordered packet lost after 30 packets / 50 ms, about 40 ms at 7.4 Mbit/s, below the spread of bonded mobile links; premature NAKs then competed with media. An SRTLA publisher now gets a floor of 300 ms and 1000 packets (`SRTLA_MIN_LOSS_REPORT`, `SRTLA_MIN_LOSS_MAX_TTL`) on the internal listener and worker; `loss_report_max_ms = 0` or `loss_max_ttl = 0` still keeps a fixed count. Unit tests pin the policy and the real libsrt listener option. 15 s loopback netem run, three links (40/90/180 ms RTT, jitter 20-50 ms, 1-3 % loss, 6/5/4 Mbit/s caps), 7.4 Mbit/s video + AAC, 3000 ms sender latency: before 338 continuity errors and 11.712 s decoded audio; after 0 errors and 11.947 s, matching the OpenIRL fork (0 errors, 11.947 s); a 25 s repeat gave 0 errors and 21.845 s. Not yet repeated on physical mobile uplinks |
| Loss reports for late SRTLA packets                                         | fixed           | libsrt's periodic NAK lists gaps that are still inside the reorder wait, so a slower link caused needless retransmissions. The receiver holds back gaps younger than the measured delay (`srtla.receiver.nak_hold`). Loopback run with a stock libsrt caller, packets alternating over two links 50 ms apart, 5.3 Mbit/s: without loss 4271 retransmissions for 9000 packets before, 0 after; with 2 % loss 4472 before, 281 after. Unit tests and a real libsrt test (`a_slower_link_does_not_cause_retransmissions_over_srtla`). Not measured on mobile uplinks yet                                                                                                                                                                                                                                                                                                      |
| Webhook events `srtla.link.up` / `srtla.link.down`                          | done            | sent when a link of a bound stream starts or stops delivering, with the `link_id` in `detail`; end-to-end test with a real publisher over two links                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| Statistics documentation                                                    | done            | [`STATISTICS.md`](STATISTICS.md) checked against `stats.rs` and `api.rs`; `docs-check.sh` fails when a documented `stats.v1` field is missing from the struct                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| Native NOALBS `SlsSrtla` adapter                                            | not implemented | see [NOALBS integration plan](NOALBS-INTEGRATION.md)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `sls.conf` translation                                                      | implemented     | CLI and parser tests; stream creation remains explicit                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| SRTLA link metrics                                                          | done            | jitter, relative delay, throughput, RTT, unique bitrate and share; unique bitrate from a group-wide bounded sequence window (first arrival owns the bytes), share over one window common to the group; tested for duplicates across links, retransmissions, late arrivals, mid-window joins, sequence wrap and the window bound                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Webhooks                                                                    | done            | delivered to a real endpoint with a verifiable signature                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Hook result to accepted socket                                              | fixed           | results were queued in handshake order, so a handshake that libsrt refused after the hook (wrong passphrase) gave its stream to the next connection; now kept by the socket id libsrt passes to the hook and returns from `srt_accept`, with expiry and a cap; end-to-end test with a refused and a following publisher                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| Player and publisher limits                                                 | fixed           | `egress.max_players_total` counted admissions and never released them (every player refused after that many connections), `ingest.max_streams` was never enforced; both now count the registry's live players or publishers (plus, for publishers, handshakes accepted but not yet registered, shared by both listeners); end-to-end and gate tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `streams.takeover = 2`                                                      | fixed           | was reduced to a boolean and acted like `1`; gate test for both policies                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Per-stream passphrase                                                       | done            | set on the connection in the listen hook, before libsrt's key exchange; replaces `ingest.passphrase` for that stream and enforces encryption; end-to-end tests with real handshakes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `server.shutdown` webhook                                                   | fixed           | was never sent; shutdown now delivers the queue (at most 5 s); test against a slow endpoint                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| SRTLA link window after an SRT reconnect                                    | fixed           | re-anchors on a new sequence space shortly after an SRT handshake, so a link is not judged by the old session and an old retransmission does not reset it; unit tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Protocol conformance                                                        | done            | scripted probe with assertions                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| macOS build and listeners                                                   | fixed           | `sockaddr` is read with the platform layout (`sa_len` + 8-bit family, `AF_INET6 = 30`); before, every `local_addr()` failed with SRT error 5003                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| libsrt log bridge                                                           | done            | the server installs it at startup (before, libsrt wrote straight to stderr); libsrt logs at warning, or debug when tracing is at debug; the idle `srt_accept` poll ("no pending connection") is forwarded at debug, so it no longer floods the server log                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| Per-stream stats and metrics                                                | fixed           | the stream counters were an empty, read-only map: `bitrate_kbps` in `/stats` and `/api/v1/stats` was always null and `/metrics` had no per-stream lines. Now the accept path creates each stream's counters on first use (`CounterMap`), and `bitrate_kbps` is the current publisher's last closed bitrate window (`limits.bitrate_window`, the window the limit is checked on; 0 after three windows without media, including before the first sample), kept on the publisher's session so a publisher being taken over cannot report its rate for its successor, `throughput_kbps` its average since it connected                                                                                                                                                                                                                                                        |

| Player latency | fixed | `egress_options()` inherited `ingest.latency_ms`, so the player listener
carried the publisher's latency (120 ms by default): the documented `egress.latency_ms` (2000 ms)
and the per-player clamp never reached the socket, and libsrt refuses latency changes on an accepted
socket. The listener now carries `egress.latency_ms`; an integration test reads `SRTO_RCVLATENCY`
back from the bound listener | | Rate limit behind a proxy | fixed | with `api.trust_forwarded_for`
on, authentication used `X-Forwarded-For` but the rate limiter still keyed on the proxy address, so
one client could exhaust the bucket every client behind the proxy shares. Both use the same client
address now - the rightmost entry, which the trusted proxy appended, not the client-controlled
prefix; router tests with two forwarded clients and with a spoofed prefix | | Default `/stats` rate
limit | changed | `api.rate_limit_stats` is 300 instead of 120 per minute and address: NOALBS polls
once a second and reads a 429 as offline, so three instances behind one address exceeded the old
default; test with five | | External database writes | fixed | `PRAGMA data_version` polling is
documented but never ran: writes by another process (a panel on the same SQLite file) stayed
invisible until SIGHUP or a restart. The maintenance tick now reloads the auth snapshot when another
connection changed the file; unit test with a second connection | | Windows signal handling | fixed
| the non-Unix stub dropped the only sender of the signal channel, so the main loop ended
immediately after startup. The handler is now kept for the process lifetime. Type checked for the
Windows target; CI has no Windows job, so it is not run | | Windows target build | open |
`crates/srt/src/epoll.rs` calls `libc::pipe(fds)` and `libc::fcntl` with
`F_GETFL`/`F_SETFL`/`O_NONBLOCK`; libc provides none of these for Windows (its `pipe` takes three
arguments), so the workspace cannot compile for Windows. A compiler check of the exact calls against
libc 0.2.191 for `x86_64-pc-windows-msvc` reports E0425/E0061. A platform-specific wake mechanism is
needed before the Windows signal path can be type checked | | SLS import atomicity | fixed | a
failed import left the rows of the half import in the own schema without the marker, so the next
start re-imported and failed on the publisher UNIQUE constraint; the rows, the marker and
`user_version` are now one transaction; migration test with a corrupt SLS row that fails the import,
checks that nothing persisted and retries after removing it | | Passphrase length on the C API |
fixed | `Socket::set_string` passed the NUL-terminated length, but libsrt stores exactly `optlen`
bytes: a 64..79-byte passphrase derived a different key than a standard sender (below 64 bytes
HMAC's zero padding hides it). Now the content length; loopback test with a 70-byte passphrase that
the caller sets at `strlen` length | | Publisher replacement cleanup | fixed | the worker's removal
of a kicked publisher cleared whatever session the registry held, which could be its replacement,
registered by the accept thread in between; it is now cleared only while the session is still the
registered one (`Arc::ptr_eq`); registry unit test | | Publisher fd map on takeover | fixed |
`add_publisher` replaced the connection under the same stream id but kept the old socket's fd in
`publisher_by_fd`; the old connection now leaves the epoll and the map first; worker unit test | |
Cross-role key uniqueness | fixed | a publisher key could equal another stream's player or stats key
(and the reverse), so one token authenticated on both listeners; the store refuses it now, like the
existing stats/player collision, as `docs/API.md` promises (409); API test for the three directions
| | Statistics under load | done | a request no longer writes to SQLite, scans all keys or shares a
lock with a media thread: access log queue (`audit`), stats keys indexed by their HMAC, webhook
subscriptions and SRTLA links in `ArcSwap`, uplink map rebuilt on change only. Unit tests, a golden
test recorded from 0.1.3 that pins the four bodies byte for byte, and `tests/stats_load.rs`: polling
next to SRT and reordered SRTLA streams, drop counters, publishers and players coming and going,
slow and aborted clients, memory. Measured by `scripts/bench-stats.py`, see
[PERFORMANCE.md](PERFORMANCE.md#statistics-requests) | | HTTP connection bursts and dead clients |
fixed | the accept queue held 128 connections, so a burst lost handshakes for a second or more; now
`net.core.somaxconn`, up to 4096. TCP keepalive (60 s, then every 15 s) closes connections of
vanished clients. Router-level tests | | `SIGHUP` for registry timers | fixed |
`server.publisher_exit_delay` and `server.idle_streams_timeout` are documented as reloadable but
were fixed at startup; the registry reads reloadable fields and `apply_reload` updates them; unit
test | | Empty `PATCH /api/v1/streams/{id}` | fixed | an all-omitted patch hit `changed == 0` and
answered 400 "stream does not exist"; it is a no-op returning the current view now (an unknown id is
still 404); API test | | Player per-stream latency request | fixed | a player's `latency=` request
was parsed, clamped and reported in `/api/v1/sessions`, but never applied to its socket; the player
stream-id lookup now strips the query and the listen hook sets `SRTO_LATENCY` before the handshake
completes, where libsrt still accepts it; unit and libsrt loopback test | | Worker poll timeout and
command wakeup | fixed | libsrt reports `SRT_ETIMEOUT` from `srt_epoll_wait` as `-1`, so the media
worker `continue`d and skipped `check_kicks()`/`tick()` on every idle timeout (a kicked publisher
stayed registered without traffic). A timeout is now an empty event set and `WorkerHandle::send`
writes the wake pipe; worker and epoll tests | | Concurrent publisher takeover | fixed | two
handshakes for a free stream could both pass the policy check before either registered, letting the
second bypass `takeover = 0`/`1`; policy is now re-checked under the registry lock in
`try_set_publisher`, a stale worker hand-off cannot replace the registered publisher, and the worker
rejects it while closing its socket; gate and worker tests | | SRTLA primary uplink order | fixed |
links were kept in a `HashMap`, so the first registered link (primary for `peer_ip`, bans and
takeover) was random; groups now also keep registration order; receiver test | | Player refusal
while draining | fixed | `PlayerGate` accepted new players during `Draining` although there is
nothing to send, contradicting the module doc and operations guide; only `Live` is accepted and
admission re-checks state; end-to-end test | | SRTLA bindings and upstream errors | fixed | an
upstream socket's group binding is now published immediately when it opens and removed before the
socket closes, `bind_stream` runs only after the publisher passes accept/latency checks, plain-SRT
publishers hide stale SRTLA links in stats, and one group's upstream socket error is logged and
skipped instead of stopping the SRTLA thread; gate/end-to-end tests | | `SIGHUP` startup-only
reporting | fixed | reload now reports every consumed setting (including latency fields,
`api.max_body_bytes`, limits, receiver and database options) and applies the registry timers;
runtime test | | API, auth and persistence fixes | fixed | player path keys with `/` work on
`PUT /players/{player}`; rotating a key to itself answers 200; missing PATCH/DELETE resources answer
404; `streams.key` is created only when a passphrase is first stored and a stored passphrase applies
without restart; API/metrics reflect `srtla.enabled`; API and stats rate-limit buckets are
independent; an active brute-force ban cannot be pruned; cross-role key collisions are refused;
webhook URLs require a valid HTTP(S) host; access logs record the API key id and real client IP;
API-key listings read current `last_used`; equal ingest/egress listen addresses fail validation;
`--sls-config` reports the actual `http_port` bind; `secret::redact` never exposes a whole short
key; API/auth/config/db/runtime/secret tests | | Script and CI hardening (audit run 2) | fixed |
`deny.toml` scopes the LGPL exception to `r-efi` and wildcard bans to external crates; license
workflow runs advisories and does not cancel manual release gates; release branch ancestry is
checked before tag push; Moblin Mac download pins the selected tag; staging picks the real version
and retries transient plain-name failures; conformance probe asserts ACK wrap/repeats/fanout and
unknown-id REG_NGP; loss test kills/cleans per level and has a default byte floor; docs-check parses
the example TOML and scopes keys/routes; production example marks non-defaults; Moblin patches are
idempotent; interop cleans generated source and reserves distinct ports; Android driver checks
descriptions and quotes shell text; smoke/NOALBS scripts survive missing admin keys and SIGPIPE;
yaml-check covers scripts and Dependabot; verify-all includes advisories, REUSE, conformance and
self-tests; `patch-moblin-vrmkit.py` also rewrites VRMKit's rest-bounds SIMD expression with
explicit types and a loop so the pinned Moblin build passes the Swift type checker | | Audit run 3:
lifecycle, credentials and resource bounds | fixed | shutdown keeps the API alive through the grace
period so `/healthz` and `/readyz` report draining; a refused SLS import leaves the journal mode,
schema and hash key untouched; SLS imports refuse cross-role publisher/player collisions; new
databases and pre-import backups are owner-only (0600 on Unix); media key lookups use the
keyed-digest index; a deleted stream refuses late handshakes and a revoked alias is rechecked after
accept; player admission rechecks revocation and players are kicked when Draining becomes Gone; a
kicked publisher forwards no further batch; accepted-handshake slots are bounded; SRTLA caps groups
per source IP and requires the first link to come from the REG1 source; rate-limited requests skip
token hashing and access-log queueing; access-log strings are bounded; deleted webhooks receive no
queued retry; cargo tool installs are pinned; Android staging drops remote control characters;
smoke, API, migration, registry, webhook and SRTLA tests | | Audit run 3: session revocation
follow-up | fixed | `admin_key_file` keys are not exposed through the one-time admin print;
replacing a player list, moving or deleting a player key and changing a stream passphrase close
affected live sessions, a passphrase change kicks only the previous credential revision and leaves a
replacement on the new passphrase connected, publisher admission carries the revision from the
authenticating snapshot, and PATCH reconciles stale revisions even after an identical retry;
publisher, player and alias admission recheck after registry insertion against a revocation that
races it, deleting a player reloads auth before the kick scan, a rejected handshake releases its
claimed publisher slot; a player key admits `egress.max_sessions_per_player_key` sessions
(default 5) and refuses the next, so one key cannot fill a stream; revoking a legacy publisher alias
kicks the publisher that used it; imported SLS API keys can be deleted despite legacy access-log
foreign keys and legacy logs follow retention; closed SRTLA groups clear stream status bindings;
successful authentication rechecks a ban that a concurrent request set; pending handshake results
are capped per source address; API, migration, auth, registry, SRTLA and migration tests | |
Hardening of listeners, bans and key visibility | done | HTTP connections are capped
(`api.max_connections`, a quarter per address except for loopback and behind a trusted proxy) and
closed when idle; ten different wrong keys in ten minutes block an address (`[auth]`), which keeps
long keys and the short keys that worked from its network; the SRTLA receiver survives a failed poll
and `/readyz` reports it; `allow_unencrypted = false` refuses a stream without any passphrase; the
last `X-Forwarded-For` line counts; `read` API keys, webhooks and logs get stream keys only masked;
unit, end-to-end and smoke tests | | Privacy settings | done | `[privacy]`, reloadable:
`ip_addresses` shortens client addresses in the API, the log and the access log, `keys` decides
whether `read` API keys and webhooks get stream keys in full; bans and takeover use the full
address; unit tests | | Player limits per key only by default | done |
`egress.max_sessions_per_player_key` (5) refuses the next player of a key,
`egress.max_players_per_stream` and `egress.max_players_total` default to 0 (no limit), the never
enforced `max_players` stream field is gone from the API; its database column stays unused for a
return to an earlier release; unit and end-to-end tests | | SRTLA2 rule gaps | fixed | checked
against the SRTLA2 draft of 2026-12-05: every REG1 and REG2 is rate limited (`SEC-06`), a KEEPALIVE
of any length is echoed (`KA-02`, `TMO-01`), an unknown group gets REG_NGP from a pending address
too (`REG-05`), a repeated REG1 keeps the pending group (`TMO-04`); unit tests. Known deviations
that stay: the ACK throttle (`ACK-02`, `ACK-05`) and the filler for header-only control packets
(`DATA-02`) |

## Verified by running

- Migration CI (2027-01-02): the pinned OpenIRL 1.5.2 logger uses buffered C stdout when redirected
  to a file. The real-database migration fixture now starts OpenIRL through `stdbuf -oL -eL` (GNU
  coreutils), with its duplicate file-log sink disabled, so the one-time admin key is available to
  the test before the process exits. All database/API/media checks remain enabled. A local C
  stdout-buffering reproduction failed before the change and passed after it; the full migration CI
  result for this change still needs verification.

- Legacy publisher aliases and opt-in legacy stats compatibility (2026-12-27, feature branches):
  Rust 1.95 Linux container — `cargo test -p sls-srtla --all-targets --locked` passes 262 library
  tests plus 19 e2e, 19 access-control, 2 IPv6, 30 migration, 8 passphrase, 10 publisher-alias, 7
  publisher-key, 7 receive-buffer, 3 SRTLA e2e, 6 stats-load including real SRT/SRTLA legacy
  endpoints under concurrent polling, and 3 webhook tests. Repeated full local runs occasionally hit
  the pre-existing intermittent libsrt setup error (`SrtError(1002 Setup)` in one `e2e` or
  `publisher_keys` test); both binaries passed standalone reruns. Coverage includes new real-SRT SLS
  1.5.2 and 1.0.1 stats with actual libsrt byte-loss/drop/rate/ bandwidth values, loss-byte stats,
  bonded-SRTLA totals/peers, offline/404, stats-only alias import for both legacy modes, 1.5
  publisher-alias lookup while connected, stale auth snapshot guards, percent-decoded legacy IDs,
  legacy-only CORS including 404/429 and preflight, modern-selector precedence, alias-not-stats-key
  checks, concurrent legacy polling and access-log redaction tests;
  `cargo clippy -p sls-srtla --all-targets --no-deps --locked -- -D warnings`,
  `cargo fmt --all -- --check` and `scripts/docs-check.sh` passed. Panel Django suites: 103 tests
  each on `slspanel-docker` main/beta/own and 92 on `irl4-gwlxm-slspanel-docker` passed, including
  real URL preparation checks, suppression of unsafe legacy URLs, preserving the alias field after a
  failed create and redacting player keys from API error logs; `.po` catalogs checked for new msgids
  and stale alias text. Private-panel SonarCloud automatic analysis failed whenever executable
  Django test lines changed, including after removing the `streams/tests.py` exclusion as a probe;
  the documented exclusion was restored and the final head passed SonarCloud while all 92 Django
  tests still run locally. Workspace-wide `cargo test --workspace --all-targets --locked` was rerun
  twice: the server library and all integration binaries passed on the server-only run, while
  workspace runs hit pre-existing intermittent libsrt setup failures in `e2e`/`publisher_keys` (the
  same binaries passed in the server-only all-targets run; `publisher_keys` also passed when rerun
  alone); no production database was touched, no legacy Docker config was activated while `v0.1.5`
  is unpublished (Dockerfile remains pinned to `v0.1.4`), and no release was published.
- Legacy publisher aliases (branch `feat/legacy-publisher-aliases`, 2026-12-27): Rust 1.95 Linux
  container - `cargo test --workspace --all-targets -- --skip receive_buffer_regression` and
  `cargo test --workspace --doc` all green, including new alias
  store/API/auth/import/SRT/SRTLA-gate/access-control/passphrase tests;
  `cargo clippy -p sls-srtla --all-targets --no-deps -- -D warnings`, `cargo fmt --all -- --check`,
  `scripts/docs-check.sh` and `scripts/release-check.py --tag v0.1.5` passed. Existing
  caches/instances were empty or synthetic test databases only; no production database was touched.
- Audit run-2 (branch `audit/run-2-fixes`, rebased on `e06f680`, 2026-12-25): Linux x86_64 WSL
  (Ubuntu, rustc 1.100.1) — `cargo test --workspace --no-fail-fast` all green,
  `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`,
  `cargo deny check`, `scripts/docs-check.sh`, `scripts/yaml-check.py` (+ self-test), the six script
  self-tests, `scripts/conformance-check.sh` and `scripts/smoke-test.sh` passed. Locally inspected
  only: listener-hook replacement lifetime, access-log path-key redaction, and JSON extractor error
  shape remain open (see the run-2 audit ledger; not published). Platform coverage here is Linux
  loopback only, not mobile uplinks or macOS/Windows builds.
- The multi-arch CI matrix (`.github/workflows/abi-matrix.yml`, Alpine container per platform)
  builds and links the server for all eight shipped Docker architectures: amd64, arm64/v8, riscv64,
  386, s390x, arm/v7, arm/v6 and ppc64le. The `srt-sys` ABI check is a set of C static assertions
  against `srt.h`, so it needs no runnable target binary and gives the same verdict for native,
  QEMU-emulated and cross builds.
- A real encoder publishes through `srtla_send` into the server and a real player receives the
  media.
- The SRTLA handshake answers REG2/REG3/REG_NGP/REG_ERR as specified and the keepalive is echoed
  byte for byte.
- Under 0, 5, 10, 20 and 30 % uplink loss the player still receives its stream; SRT retransmits.
- A short soak (10 min) showed a 1.5 % RSS drift.
- The loss test (over SRTLA and over plain SRT) and the conformance probe run in CI.
- The receive-buffer regression runs real libsrt sockets with the production ingest options, both
  directly and through two registered SRTLA links. It measures clean and deterministically reordered
  uplinks at negotiated 2000 ms, plus a permanent-loss positive control at 120 ms. It checks
  sequence delivery, reorder distance, native buffer-overflow warnings and libsrt drop counters; the
  CI test job retains the measured peak buffer and counter values as a log artifact for each
  architecture. See [PERFORMANCE.md](PERFORMANCE.md#receive-buffer-regression). This is a loopback
  regression, not the real-uplink reordering measurement D-1.
- The README demo session (`docs/screenshots/quickstart-demo.png`), recorded by hand from the 0.2.0
  release build with `--dev` on loopback: health check, stream creation, and `/stats` while ffmpeg
  publishes at 5 Mbit/s through `irlserver/srtla_send` over two links and one player reads. Both
  links were active with about half of the traffic each.
- Plain SRT, the same way as SRTLA (job `srt-interop` in `ci.yml`): ffmpeg with libsrt publishes
  straight to the ingest port both live and over the limit, the paced encoder publishes live, and
  the loss test puts the lossy proxy in front of the ingest port. Verified locally: ffmpeg and the
  paced encoder live at 200/500/2000 ms and evicted over the limit, 20 % loss still delivers the
  stream to an ffmpeg player.
- Every interop verdict also checks the path through `srtla_links_added_total`: a plain SRT cell is
  red when an SRTLA link was opened, an SRTLA cell is red when none was (verified locally with a
  plain SRT publisher in an SRTLA cell, which fails).
- Interop matrix (`.github/workflows/interop-matrix.yml`, job `interop`): the transports `srtla` and
  `srt`, the clients `srtla_send` (irlserver) and BELABOX `srtla_send` (SRTLA only), `srt-caller`
  and `ffmpeg` (plain SRT only), IRLwhatever, IRL Pro, IRL4YOU Cam and Moblin (both transports; in
  `srt` the apps are pointed at the ingest port with `srt://`), each with the profiles `low-latency`
  (200 ms), `default` (500 ms), `high-latency` (2000 ms) and `over-limit`. In `over-limit` the
  client sends more than `limits.max_bitrate_kbps`; the cell passes only when the publisher arrived
  and the server disconnected it (`scripts/interop-server.sh`): the warning `bitrate limit exceeded`
  and the worker's own record of the removal (`why=Evicted`) are both required. The limit is 300
  kbit/s, 100 for IRL Pro (its emulated camera streams about 280 kbit/s) and IRL4YOU Cam (it
  streamed 330 to 970 kbit/s in the matrix) and 40 for Moblin (black frames in the simulator).
  IRL4YOU Cam is configured through its own connection share link (`irl4youcam://c/`, raw-deflated
  JSON in base64url, built by `scripts/android-app-stream.py`, which checks it with `--self-test` in
  CI); the profile latency goes into the server URL (`?latency=`), because the app's latency menu
  starts at 500 ms. It needs a camera that records 1920x1080. The API 34 emulator's default camera,
  the emulated rear one, has no 1920x1080 size (largest 1856x1392); its emulated front camera has
  one, so these cells start the emulator with `-camera-front emulated` and the script switches the
  app to the front camera when Start reports no 1080p camera (the other apps keep the default).
  IRL4YOU Cam verified by running: commit fe9b470, app 1.1.53, API 34 emulator, all 8 cells green
  (both transports, all four profiles; 2 SRTLA links in the live cells, `over-limit` evicted at 100
  kbit/s). Run 51775681171 reported "Connection closed" on the IRL4YOU Cam plain-SRT high-latency
  cell before any publisher reached the server. For live profiles the driver now gives an explicit
  startup connection failure time to reconnect, then attempts one restart if the error persists or
  the app is back at Ready. If still connecting with the error, the driver stops the stream and
  waits for Ready before starting again. The over-limit profile never retries an expected
  disconnect. Script self-tests cover these branches; the emulator result for the change remains to
  be verified. IRLwhatever v2 alpha.31 changed its initial setup screen: the previous driver tapped
  the explanatory "ADD ONE" text instead of the relay card and never configured a publisher (all
  eight IRLwhatever cells failed in run 50710725618). Its v2 driver now uses the connection preset
  format generated by the official IRLwhatever preset builder, carries the test URL, key and
  latency, handles the relay/Paste path, and refuses to start without a configured connection. Run
  50878224859 reached the real import review screen with the expected preset preselected; this now
  confirms the selected connection using "ADD 1" before going live. Script self-tests cover the
  import encoding, wizard navigation, the observed import review and failure cases; the full
  publisher result still needs verification in the next emulator run. The server-side media,
  transport and bitrate-limit assertions are unchanged. Fork pull requests skip this workflow (no
  secrets for the app packages). macOS runners are used only for Moblin. The app cells over plain
  SRT are new and verified only in CI. All cells start at once: each Moblin cell builds the pinned
  Moblin itself, so no cell waits for a separate build job. A `live` cell waits up to 30 s for the
  client's encoder plus three bitrate windows (2 s each in the matrix config) for the server's first
  measurement; a reconnect in that phase does not end the wait early. Moblin gets 120 s and may lose
  up to five connections, because the simulator freezes for seconds on the hosted macOS runner and
  Moblin drops a connection after 5 s without a packet; the final 5 s of uninterrupted media are
  required all the same. Its `live` cells encode 640x360 at 15 fps to keep the load down. Verified
  locally for `srtla_send` on Linux, including the negative checks (an over-limit publisher in a
  `live` profile and a client that never publishes are both red). The app cells are verified only in
  CI.
- A `live` cell needs media, not only a connection: the server must measure at least 50 kbit/s from
  the publisher (10 for Moblin, see below) and the stream must stay live for 5 s after that first
  measured window. Before this rule Moblin cells were green with 0 kbit/s: the iOS simulator has no
  camera and Moblin connected without sending anything. The pinned test build of Moblin therefore
  starts with camera "None" (`patch-moblin-source.py`); Moblin then encodes black frames. Its
  MPEG-TS writer also needs an audio format before it writes anything, and the simulator's
  microphone delivers no samples on the runner (a virtual input device, BlackHole, did not change
  that). The test build therefore seeds Moblin's existing "silence while the microphone is
  interrupted" path with one silent 48 kHz buffer when capture starts, simulator only. Moblin's own
  streaming code is not changed.
- `srtla_send` also runs the matrix profile `link-flap`: its two uplinks drop out in turn for 15 s
  (iptables on loopback) and come back. The stream must be live in every sample, the server must
  remove the silent link (10 s link timeout) and accept it again. Verified locally: 2 drop-outs in
  90 s, live in 16 of 16 samples, links added 4, removed 2. Every uplink must drop out and come back
  at least once (`MIN_FLAPS`, default: the number of uplinks). The removal baseline is read before
  the uplink goes down, the outage is timed from when the DROP rules are in place, and a sample
  whose answer arrives after the planned end is dropped.
- Soak test (`.github/workflows/soak-test.yml`, manual only): 1 to 5 hours of `srtla_send` per
  scenario (`steady`, `high-bitrate`, `link-flap`), and the same paced encoder over plain SRT
  (`steady`, `high-bitrate`), sampled every 30 s; red on any non-live sample, an early disconnect or
  RSS growth above the given percentage. Runnable once the file is on `main` (`workflow_dispatch`
  needs it there).
- Pinned test targets: the Moblin and `srtla_send` commits and the Appium and XCUITest driver
  versions sit in the workflows with a `# renovate:` comment; `renovate.json` (`customManagers`)
  opens update PRs for them, and the PR runs the interop matrix. Not covered by Renovate: the IRL
  apps (private APK packages; `scripts/stage-android-app.py` takes any `.apk`/`.xapk` name: a plain
  name such as `IRLwhatever.apk`, `IRL+Pro.xapk` or `IRL4YOU.apk` wins, otherwise the highest
  version matching `IRLwhatever*`, `IRL*Pro*` or `IRL4YOU*`, read from the directory URL's listing:
  HTML index, JSON index or S3 ListBucket, downloaded from the listed href or full S3 key; a listed
  name is reduced to its file name (no path escape) and only http(s) URLs are fetched, redirects
  included; without a listing the step logs the host's HTTP status and server; a failed request is
  repeated up to three times over 100 s), Xcode 26.3 (held back: the newest Xcode crashes the Swift
  compiler on Moblin) and the emulator's Android API level.
- NOALBS stats compatibility (`scripts/noalbs-stats-check.sh`, CI job `noalbs-stats`): the default,
  SLS and OpenIRL shapes are fetched from a live server with real media and validated with the field
  types NOALBS's adapters deserialize, plain SRT and bonded through `irlserver/srtla_send` (the
  per-uplink link fields included).
- NOALBS from its release (`scripts/noalbs-live-check.sh`, CI job `noalbs-live`): the v2.21.3 Linux
  release binary runs against a live server with an obs-websocket mock; both the SLS and the OpenIRL
  adapter parsed the stats (`type: Normal`) from the expected server entry. NOALBS's switcher only
  polls once OBS is connected, which the mock covers.

## Versioning and releases

- [`VERSIONING.md`](../VERSIONING.md) defines the scheme (SemVer, one workspace version, tags
  `vX.Y.Z[-alpha.N|-beta.N|-rc.N]`), what counts as a breaking change, and the release procedure.
  The crates are `publish = false`; nothing goes to crates.io.
- `.github/workflows/release.yml` builds a GitHub Release from a tag (or a manual run that creates
  it): tag, `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` are checked by `scripts/release-check.py`
  (self-test in the CI `docs` job; a workspace member that resolves outside the repository is
  rejected), then fmt, clippy, tests, the live smoke test and the license gate run on the tagged
  commit; the source archive, an SBOM and checksums go into a draft that is published only when
  every file is there. No binaries or container images are built. Run end to end for v0.1.0.

## Open work

| ID   | Priority | Item                                              | Acceptance evidence                                                                                                                                                            |
| ---- | -------- | ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| D-4  | P0       | Native NOALBS support and end-to-end verification | [Implementation plan](NOALBS-INTEGRATION.md); upstream adapter, actual consumer, direct SRT and SRTLA, LIVE/LOW/OFFLINE transitions, and regression tests for existing formats |
| D-13 | P0       | Release pipeline validation                       | successful real tagged release with the source archive, checksums and SBOM                                                                                                     |
| D-2  | P1       | Loopback CPU share at 500 SRTLA groups            | reproducible CPU/RSS and delivery measurements with active traffic                                                                                                             |
| D-8  | P1       | Dedicated-hardware throughput and scaling         | loss, jitter and delay via `tc netem`; include 50 publishers + 100 players, per-stream fairness and delivery                                                                   |
| D-5  | P1       | Long soak                                         | 24/72/168 h; current manual workflow supports 1–5 h per run, so longer uninterrupted execution is still required                                                               |
| D-9  | P1       | ThreadSanitizer                                   | compatible instrumented libsrt/Rust build, documented findings and reproducible commands                                                                                       |
| D-14 | P1       | Remaining client interoperability                 | verify CERALIVE sender fork with real media; preserve existing client matrix evidence and distinguish simulator from physical-device results                                   |

P0 denotes proposed pre-release integration/packaging priorities, not proof of completion. P1 covers
remaining reliability and measurement work; release claims must reflect the evidence actually
available. Old external-project tasks D-10 and D-11 are retired rather than deferred. IDs are
retained for existing work and not reused.

No task is complete merely because a serializer, endpoint, test script or CI workflow exists. Record
the tested commit, platform, client version and result; distinguish code inspection, automated
tests, actual runs and missing evidence.

## How to resume

```bash
bash scripts/verify-all.sh          # every CI gate, locally
cargo test --workspace
cargo build --release --bin sls-srtla
bash scripts/smoke-test.sh target/release/sls-srtla
bash scripts/conformance-check.sh target/release/sls-srtla
```
