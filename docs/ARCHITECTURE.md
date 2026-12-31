# Architecture

This document describes what the code actually does.

## 1. Process model

One process, one binary. Two planes with no shared runtime:

```text
┌─ sls-srtla ────────────────────────────────────────────────┐
│ CONTROL PLANE (Tokio, 2 threads)                                  │
│  HTTP (axum)  Auth (ArcSwap)  SQLite writer (mutex)  Webhooks     │
└───────────────────┬──────────────────────────────────────────────┘
                    │ crossbeam channels + wake pipes
┌───────────────────┴──────────────────────────────────────────────┐
│ DATA PLANE (OS threads, no async)                                 │
│  srtla-rx   one UDP socket :5000, one socket per group → loopback │
│  srt-io-N   one libsrt epoll each, streams sharded by key hash    │
│  accept-ingest / accept-egress / accept-internal                  │
└───────────────────────────────────────────────────────────────────┘
```

Why not async on the media path: libsrt already runs its own threads and its own epoll. Adding Tokio
there buys wakers and cross-thread wakeups on the hot path and nothing else.

## 2. Modules

| Module       | Responsibility                                       |
| ------------ | ---------------------------------------------------- |
| `config`     | TOML schema, validation, documented defaults         |
| `runtime`    | Threads, signals, shutdown order, shared state       |
| `ingest`     | Publisher listener, pre-accept gate                  |
| `egress`     | Player listener, admission gate                      |
| `worker`     | SRT epoll loop, fan-out, slow-player policy, reaping |
| `media`      | Packet pool, slow-player tracker, bitrate meter      |
| `round`      | Per-round staging buffer between read and fan-out    |
| `registry`   | Stream states, takeover, limits                      |
| `srtla_glue` | Group→uplink map, internal listener, SRTLA thread    |
| `auth`       | Key checks, brute force, passphrase decryption       |
| `db`         | SQLite, migrations, SLS import, snapshot             |
| `audit`      | Access log queue, batched by its own thread          |
| `secret`     | Key generation, hashing, passphrase encryption       |
| `api`        | REST v1, SLS stats route, health, metrics            |
| `stats`      | `stats.v1` shapes, rate windows, SLS conversion      |
| `webhooks`   | HMAC signing, retry policy                           |
| `metrics`    | Prometheus text                                      |
| `duration`   | Duration parsing for the config                      |

## 3. Publisher path

```text
SRT handshake
  → libsrt calls the listen hook (its own thread)
      → resolve the stream id and the real peer
      → auth snapshot lookup, no DB, no lock held long
      → registry takeover check
      → accept with a passphrase if the stream has one, else reject
  → srt_accept on the accept thread
  → the hook's result is taken from a queue
  → WorkerHandle::send(AddPublisher) + wake
  → the worker adds the socket to its epoll
```

The hook result travels in a queue, not a shared slot: libsrt may run two hooks before either
`srt_accept` returns, and a slot hands one publisher the other's result. This was a real bug in the
first version.

## 4. Media path

```text
worker epoll round
  → up to 64 × recvmsg2 into pool buffers
  → copy each payload once into the round buffer
  → release the pool buffers
  → for each player of the stream: sendmsg2 (non-blocking)
       EASYNCSND → count a drop for that player, never slow the publisher
```

The single copy exists because the pool buffer and the player map are both fields of the same
struct; splitting the borrow keeps the pool free of aliases and keeps the copy in L1. A ring buffer
per stream would be worse: the plan forbids it and libsrt copies into its send buffer anyway.

A worker reaps a publisher whose socket is no longer `CONNECTED` on the poll timeout, because a peer
that closed cleanly does not always produce another epoll event.

## 5. SRTLA path

```text
sender link → :5000/udp → srtla::Receiver (sans-IO)
              registration, ACK batching, keepalive echo
              → per-group connected UDP socket → 127.0.0.1:<internal>
              → internal SRT listener (loopback only)
              → listen hook resolves the group's real uplink address
              → same publisher path as plain SRT
```

Model B: libsrt is unmodified and sees a loopback peer. Two invariants keep it safe:

1. The internal listener binds loopback only.
2. The hook refuses any loopback peer whose port is not a live group, so a local process cannot
   publish with a stolen stream id.

The group→uplink map is brought up to date by the SRTLA thread whenever a group or a link came or
went (`Driver::topology`), before it polls again, and cleared on shutdown, so a reused port cannot
authorise anything.

## 6. Control plane

- **Auth snapshot**: `ArcSwap<AuthSnapshot>`, rebuilt after every write and by `PRAGMA data_version`
  polling. The media path only ever reads it. With legacy compatibility enabled, `publisher_aliases`
  rows are indexed by exact HMAC-SHA-256 digest to the canonical `Arc<StreamDef>`; the regular
  publisher lookup wins first and disabled snapshots skip alias hashing entirely. No database query
  runs per publisher handshake or media packet, and alias CRUD swaps a fresh snapshot after its
  transaction commits.
- **SQLite**: one connection behind a mutex, WAL, `busy_timeout`, foreign keys on. Fail-closed: a
  missing, unreadable or corrupt database aborts startup with exit 78 instead of falling back to
  `/tmp`.
- **API**: axum, bearer tokens with constant-time hash comparison, RFC 9457 problems, rate limits
  per subject kind.
- **Stats keys**: one per stream and one per player, generated as `sts_…` or supplied by the
  operator without a prefix, stored as HMAC-SHA-256 under the server's hashing secret. `/stats` also
  accepts a player key by default (`api.player_key_as_stats_key`). Generated publisher keys are
  `live_…`, generated player keys `play_…`. A wrong key and an unknown stream both answer 404, so a
  probe learns nothing. Opt-in `compatibility.legacy_stats_mode` routes reuse the same
  `AuthSnapshot` indexes: player keys and canonical publisher keys are resolved as O(1) digest
  lookups, and both modes resolve stored legacy aliases from the same digest-indexed alias map
  (independent of alias authentication). They add no SQLite query per request and no database lookup
  on the media path; their path safety and modern-selector precedence are checked before lookup.
  Access-log rows for all `/stats/...` paths record `/stats` only, and the precomputed response
  adapters (`stats.rs`) keep the modern serializers untouched.

### What a statistics request touches

`/stats` can be polled by many clients at any rate, so nothing it does may hold up the media:

| Data                                 | Written by                                       | Read by HTTP                                  |
| ------------------------------------ | ------------------------------------------------ | --------------------------------------------- |
| Which stream a key belongs to        | snapshot rebuild                                 | one hash map lookup in the auth snapshot      |
| Bitrate, bytes, RTT, drops           | media worker, atomics                            | atomic loads                                  |
| libsrt receive sample (`SrtReceive`) | media worker, once per bitrate window            | `ArcSwap` load; libsrt itself is never called |
| SRTLA links (`SrtlaStatus`)          | SRTLA thread, after every poll                   | `ArcSwap` load                                |
| Current publisher, players           | accept threads and workers, on connect and leave | short `RwLock` read, no work under it         |
| Access log row, `last_used`          | `audit` thread, batched                          | pushed to a queue                             |

- The answer is computed and serialised from these for every request. There is no time-based cache.
- The map is keyed by the HMAC of the presented key under the server's secret, so a lookup reveals
  nothing about stored keys through its timing.
- The access log keeps one row per request. A row reaches SQLite about 100 ms after its request; a
  crash can lose the rows of that time, a normal stop writes them. A write that fails is tried
  again. Meanwhile 200 000 entries wait, and further ones are dropped with a warning.
- Webhook subscriptions are read from memory: an event is published on a media or accept thread,
  which must not wait for the database.

## 7. Shutdown

`SIGTERM` → `/healthz` reports `draining` → accept threads join → grace period → workers close every
socket → SRTLA thread stops and clears its map → access log queue is written → WAL checkpoint →
exit 0.

The order matters: dropping a listener while an accept thread still calls `srt_accept` on it is a
segmentation fault in libsrt, not an error. `Drop` repeats the safe part of the sequence so a
panicking test cannot leak a thread into a freed handle.

## 8. Deliberate deviations from the plan

| Plan                      | Code                                        | Why                                                                                                                              |
| ------------------------- | ------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| libsrt as a git submodule | vendored tree                               | this repository uses SHA-256 git objects; git refuses a SHA-1 submodule ("cannot add a submodule of a different hash algorithm") |
| Webhook delivery worker   | implemented and started by the runtime      | delivery wiring tests exist                                                                                                      |
| External auth (SRV-021)   | not implemented                             | not committed to the current roadmap; revisit only with an explicit use case                                                     |
| `sls.conf` import (FR-13) | CLI translates supported directives to TOML | stream definitions are created separately                                                                                        |
| MPL reordering patch      | not needed                                  | SRTLA-021b baseline: the server-side 300 ms / 1000-packet SRTLA floor delivered clean over three impaired links; no libsrt patch |

See [Implementation status](IMPLEMENTATION-STATUS.md) for the current scope and remaining work; this
table is not a completeness claim.
