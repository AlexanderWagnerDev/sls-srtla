# sls-srtla

SRT Live Server with integrated SRT Link Aggregation: a single Rust binary that accepts SRT and
bonded SRTLA publishers, merges the links of each bonded group, and serves the stream to SRT
players. Built on Haivision's libsrt.

It is compatible with an SLS deployment: the same ports, the same `streams.db` (imported once), one
process instead of a supervisor.

![sls-srtla demo: starting the server, then curl against the real HTTP API: health check, creating a stream, and reading its stats with two bonded SRTLA links](docs/screenshots/quickstart-demo.png)

_A real terminal session: `sls-srtla --dev`, then `curl` against the live HTTP API: health check,
`POST /api/v1/streams`, and `/stats?key=…` before and after an encoder (here ffmpeg) publishes over
two SRTLA links with `srtla_send`._

**Status: 0.2.0, alpha.** Ingest, egress, SRTLA, the media path, the database and the API work and
are tested against real libsrt sockets and real clients. What is missing includes a native NOALBS
adapter (NOALBS works today through its SLS and OpenIRL adapters) and measurement on real hardware;
see [`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md).

## What it does

- **SRT ingest** on `:4001` with per-stream authentication in the pre-accept callback, a listener
  passphrase, takeover protection and bitrate limits.
- **SRT egress** on `:4000` with player keys mapped to publishers, per-stream latency, slow-player
  eviction, and players kept through a publisher reconnect.
- **SRTLA** on `:5000/udp`: registration with 256-byte group ids, link aggregation with ACK
  batching, keepalive echo, per-link statistics, and a loopback-only internal SRT listener that only
  accepts known groups.
- **HTTP API** on `0.0.0.0:8080`: `/api/v1` for streams, sessions, keys, webhooks and statistics;
  `/stats?key=…` with `stats.v1` by default and the SLS/OpenIRL shapes on request (fields described
  in [`docs/STATISTICS.md`](docs/STATISTICS.md)); optional unauthenticated legacy SLS 1.5.2 and
  1.0.1 stats paths via `compatibility.legacy_stats_mode`; `/healthz`, `/readyz` and `/metrics`.
- **SQLite** with a one-way import of an existing SLS `streams.db`, fail-closed startup, and
  encrypted stream passphrases.

## Quick start

```bash
cargo build --release

# A development instance: creates a database, binds loopback, prints an admin key.
./target/release/sls-srtla --dev
```

The first start prints an admin API key to stderr, once. Use it to create a stream:

```bash
curl -X POST http://127.0.0.1:8080/api/v1/streams \
  -H "authorization: Bearer $ADMIN_KEY" \
  -H 'content-type: application/json' \
  -d '{"name":"my stream","player_keys":["play_feed1"]}'
```

The response contains the generated `publisher_key` (a token such as `live_hsgif789`) and the
`stats_key` (`sts_…`, shown once). Generated keys always carry their prefix: `live_` for publishers,
`play_` for players, `sts_` for stats. Omit a key to have it generated, or supply your own without
any prefix (see [`docs/API.md`](docs/API.md#post-apiv1streams)). Then publish and play:

```bash
ffmpeg -re -i input.mp4 -c copy -f mpegts 'srt://127.0.0.1:4001?streamid=live_hsgif789'
ffplay 'srt://127.0.0.1:4000?streamid=play_feed1'
```

With SRTLA, point a sender (`srtla_send`, Moblin, IRL Pro, BELABOX) at UDP port 5000; the receiver
merges its links into the same publisher stream.

## Documentation

| Document                                                         | Content                                                                        |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)                   | Process model, modules, data flow                                              |
| [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md)                 | Every configuration key                                                        |
| [`docs/API.md`](docs/API.md)                                     | REST endpoints, errors, the SLS stats route                                    |
| [`docs/STATISTICS.md`](docs/STATISTICS.md)                       | How the stats are built: every field, unit and source; SLS and OpenIRL mapping |
| [`docs/SRTLA.md`](docs/SRTLA.md)                                 | What the receiver implements and why                                           |
| [`docs/OPERATIONS.md`](docs/OPERATIONS.md)                       | Deployment, limits, troubleshooting                                            |
| [`docs/MIGRATION.md`](docs/MIGRATION.md)                         | Moving from SLS, and rolling back                                              |
| [`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md) | What works, what is open                                                       |
| [`docs/NOALBS-INTEGRATION.md`](docs/NOALBS-INTEGRATION.md)       | Native NOALBS adapter and end-to-end test plan                                 |
| [`VERSIONING.md`](VERSIONING.md)                                 | Version scheme, compatibility promise, release procedure                       |
| [`CHANGELOG.md`](CHANGELOG.md)                                   | Changes per version                                                            |

## Configuration

One TOML file, validated at startup, no silent fallbacks:

```bash
./sls-srtla --config sls-srtla.toml --check
```

See [`examples/config/production.toml`](examples/config/production.toml) for a commented reference.
Durations are written `"10s"`, `"500ms"`, `"2m"` or `"1h"`.

## Legacy SLS compatibility

Both compatibility features are **off by default** and require a restart to change. Existing
configurations without a `[compatibility]` table keep working unchanged:

```toml
[compatibility]
legacy_publisher_aliases = false
legacy_stats_mode = "disabled"
```

| Setting                    | Default      | What it enables                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------- | ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `legacy_publisher_aliases` | `false`      | Accept stored path-based legacy publisher IDs such as `srt-handy/live_123456` as additional credentials for an existing canonical stream. Regular publisher keys, players, stats, takeover, passphrases, limits and NOALBS behavior stay canonical. Manage aliases through `/api/v1/streams/{id}/publisher-aliases` or `publisher_aliases` on stream creation; SLS import preserves replaced legacy IDs when enabled before import.                                                                                    |
| `legacy_stats_mode`        | `"disabled"` | Serve the legacy SLS stats paths in addition to the unchanged modern routes: `"legacy_sls_1_5"` serves `GET /stats/{player_id}` (default SLS 1.5.2 body with SRTLA peers/totals, or deprecated `publishers.live` camelCase body with `?legacy=1` and `Deprecation`/`Warning` headers); a connected publisher's key or old id (stored alias) works there too; `"legacy_sls_1_0"` serves `GET /stats/{publisher_id}` with the ten-field SLS 1.0.1 body keyed by the requested ID, resolving exact stored legacy aliases. |

Modern authenticated `/stats?key=…`, `&slsstats`, `&openirlstats`, `/stats/{publisher}?key=…`,
`/api/v1/stats` and `/api/v1/stats/{publisher}` are unchanged and recommended for new setups. Any
explicit modern selector (`key`, `slsstats` or `openirlstats`) always takes the authenticated modern
path; an invalid explicit key never falls back to a legacy route. With
`legacy_stats_mode = "disabled"` (the default), legacy paths return `404 {"status":"error"}`.

Legacy stats modes are opt-in **unauthenticated compatibility endpoints**: anyone who knows or
guesses a player ID, publisher key or stored alias can read that stream's stats. Do not expose them
to the public internet; firewall or reverse-proxy the API port, keep `api.rate_limit_stats` enabled,
and prefer the modern keyed URLs. As in the original SLS servers, legacy paths are percent-decoded
once (so `%2F` and `/` name the same ID; double encoding, traversal and other unsafe IDs are
rejected) and every legacy answer, including 404 and 429, carries `Access-Control-Allow-Origin: *`
so any web page can read it; modern routes send no CORS headers. The legacy `reset` query parameter
is accepted but ignored so a public request cannot reset modern cumulative counters. Access logs,
log lines and metrics redact `/stats/{…}` credential paths to `/stats` and strip query strings.
Legacy `/health`, `/api/stream-ids` and `/api/keys` write/admin APIs are not implemented; use
`/healthz`/`/readyz`, `/api/v1/streams` and `/api/v1/api-keys`. See
[`docs/CONFIGURATION.md`](docs/CONFIGURATION.md#compatibility),
[`docs/API.md`](docs/API.md#opt-in-legacy-sls-stats-routes),
[`docs/STATISTICS.md`](docs/STATISTICS.md#opt-in-legacy-sls-endpoints) and
[`docs/MIGRATION.md`](docs/MIGRATION.md#opt-in-legacy-publisher-aliases).

## Deployment

One binary, one TOML file. It listens on 4000 (players), 4001 (publishers), 5000/udp (SRTLA) and
8080 (API). See [`docs/OPERATIONS.md`](docs/OPERATIONS.md) for a systemd unit, kernel limits and the
first start.

## Build requirements

- Rust stable (2024 edition, 1.95 or newer).
- A C++ toolchain and CMake 3.16+: libsrt is compiled from the vendored tree.
- OpenSSL development headers: libsrt uses them for stream encryption.

No network access is needed at build time beyond fetching Rust crates; libsrt is part of the
repository.

## Licence

- Own code is **MIT** (`LICENSE`).
- Vendored Haivision libsrt is **MPL-2.0** and unmodified; see [`LICENSING.md`](LICENSING.md).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`AGENTS.md`](AGENTS.md).
