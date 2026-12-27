# sls-srtla

SRT Live Server with integrated SRT Link Aggregation: a single Rust binary that
accepts SRT and bonded SRTLA publishers, merges the links of each bonded group,
and serves the stream to SRT players. Built on Haivision's libsrt.

It is compatible with an SLS deployment: the same ports, the same
`streams.db` (imported once), one process instead of a supervisor.

**Status: 0.1.5, alpha.** Ingest, egress, SRTLA, the media path, the
database and the API work and are tested against real libsrt sockets and real
clients. What is missing includes a native NOALBS adapter (NOALBS works today
through its SLS and OpenIRL adapters) and measurement on real hardware; see
[`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md).

## What it does

- **SRT ingest** on `:4001` with per-stream authentication in the pre-accept
  callback, a listener passphrase, takeover protection and bitrate limits.
- **SRT egress** on `:4000` with player keys mapped to publishers, per-stream
  latency, slow-player eviction, and players kept through a publisher reconnect.
- **SRTLA** on `:5000/udp`: registration with 256-byte group ids, link
  aggregation with ACK batching, keepalive echo, per-link statistics, and a
  loopback-only internal SRT listener that only accepts known groups.
- **HTTP API** on `0.0.0.0:8080`: `/api/v1` for streams, sessions, keys,
  webhooks and statistics; `/stats?key=…` with `stats.v1` by default and the
  SLS/OpenIRL shapes on request (fields described in
  [`docs/STATISTICS.md`](docs/STATISTICS.md)); optional unauthenticated legacy
  OpenIRL 1.5.2 and 1.0.1 stats paths via `compatibility.legacy_stats_mode`;
  `/healthz`, `/readyz` and `/metrics`.
- **SQLite** with a one-way import of an existing SLS `streams.db`, fail-closed
  startup, and encrypted stream passphrases.

## Quick start

```bash
cargo build --release

# A development instance: creates a database, binds loopback, prints an admin key.
./target/release/sls-srtla --dev
```

The first start prints an admin API key to stderr, once. Use it to create a
stream:

```bash
curl -X POST http://127.0.0.1:8080/api/v1/streams \
  -H "authorization: Bearer $ADMIN_KEY" \
  -H 'content-type: application/json' \
  -d '{"name":"my stream","player_keys":["play_feed1"]}'
```

The response contains the generated `publisher_key` (a token such as
`live_hsgif789`) and the `stats_key` (`sts_…`, shown once). Generated keys always
carry their prefix: `live_` for publishers, `play_` for players, `sts_` for stats.
Omit a key to have it generated, or supply your own without any prefix (see
[`docs/API.md`](docs/API.md#post-apiv1streams)). Then publish and play:

```bash
ffmpeg -re -i input.mp4 -c copy -f mpegts 'srt://127.0.0.1:4001?streamid=live_hsgif789'
ffplay 'srt://127.0.0.1:4000?streamid=play_feed1'
```

With SRTLA, point a sender (`srtla_send`, Moblin, IRL Pro, BELABOX) at UDP port
5000; the receiver merges its links into the same publisher stream.

## Documentation

| Document | Content |
|---|---|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Process model, modules, data flow |
| [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md) | Every configuration key |
| [`docs/API.md`](docs/API.md) | REST endpoints, errors, the SLS stats route |
| [`docs/STATISTICS.md`](docs/STATISTICS.md) | How the stats are built: every field, unit and source; SLS and OpenIRL mapping |
| [`docs/SRTLA.md`](docs/SRTLA.md) | What the receiver implements and why |
| [`docs/OPERATIONS.md`](docs/OPERATIONS.md) | Deployment, limits, troubleshooting |
| [`docs/MIGRATION.md`](docs/MIGRATION.md) | Moving from SLS, and rolling back |
| [`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md) | What works, what is open |
| [`docs/NOALBS-INTEGRATION.md`](docs/NOALBS-INTEGRATION.md) | Native NOALBS adapter and end-to-end test plan |
| [`VERSIONING.md`](VERSIONING.md) | Version scheme, compatibility promise, release procedure |
| [`CHANGELOG.md`](CHANGELOG.md) | Changes per version |

## Configuration

One TOML file, validated at startup, no silent fallbacks:

```bash
./sls-srtla --config sls-srtla.toml --check
```

See [`examples/config/production.toml`](examples/config/production.toml) for a
commented reference. Durations are written `"10s"`, `"500ms"`, `"2m"` or `"1h"`.

`[compatibility] legacy_publisher_aliases` (default `false`) optionally accepts
stored legacy path-based publisher IDs such as `srt-handy/live_123456` as
additional credentials for an existing canonical stream. Regular publisher keys
and all existing token rules are unchanged. The option requires a restart;
alias creation and revocation through `/api/v1/streams/{id}/publisher-aliases`
take effect immediately.

`[compatibility] legacy_stats_mode` (default `"disabled"`) optionally serves
the legacy OpenIRL SLS 1.5.2 (`"openirl_1_5"`) or 1.0.1 (`"openirl_1_0"`)
unauthenticated stats endpoints for older clients. Modern authenticated
`/stats?key=…` and `/api/v1/stats` endpoints stay unchanged and are recommended
for new setups; legacy modes require a restart and expose stream statistics
without a key. See [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md#compatibility),
[`docs/API.md`](docs/API.md), and [`docs/MIGRATION.md`](docs/MIGRATION.md#opt-in-legacy-publisher-aliases).

## Deployment

One binary, one TOML file. It listens on 4000 (players), 4001 (publishers),
5000/udp (SRTLA) and 8080 (API). See [`docs/OPERATIONS.md`](docs/OPERATIONS.md)
for a systemd unit, kernel limits and the first start.

## Build requirements

- Rust stable (2024 edition, 1.95 or newer).
- A C++ toolchain and CMake 3.16+: libsrt is compiled from the vendored tree.
- OpenSSL development headers: libsrt uses them for stream encryption.

No network access is needed at build time beyond fetching Rust crates; libsrt is
part of the repository.

## Licence

- Own code is **MIT** (`LICENSE`).
- Vendored Haivision libsrt is **MPL-2.0** and unmodified; see
  [`LICENSING.md`](LICENSING.md).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`AGENTS.md`](AGENTS.md).
