# sls-srtla

SRT Live Server with integrated SRT Link Aggregation: a single Rust binary that
accepts SRT and bonded SRTLA publishers, merges the links of each bonded group,
and serves the stream to SRT players. Built on Haivision's libsrt.

It is compatible with an SLS deployment: the same ports, the same
`streams.db` (imported once), one process instead of a supervisor.

**Status: working, pre-release.** Ingest, egress, SRTLA, the media path, the
database and the API work and are tested against real libsrt sockets. What is
missing is measurement on real hardware; see
[`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md).

## What it does

- **SRT ingest** on `:4001` with per-stream authentication in the pre-accept
  callback, a listener passphrase, takeover protection and bitrate limits.
- **SRT egress** on `:4000` with player keys mapped to publishers, per-stream
  latency, slow-player eviction, and players kept through a publisher reconnect.
- **SRTLA** on `:5000/udp`: registration with 256-byte group ids, link
  aggregation with ACK batching, keepalive echo, per-link statistics, and a
  loopback-only internal SRT listener that only accepts known groups.
- **HTTP API** on `127.0.0.1:8080`: `/api/v1` for streams, sessions, keys,
  webhooks and statistics; `/stats?key=…` in the SLS format NOALBS reads;
  `/healthz`, `/readyz`, `/metrics`, and an OpenAPI document.
- **SQLite** with a one-way import of an existing SLS `streams.db`, fail-closed
  startup, and encrypted stream passphrases.

## Quick start

```bash
cargo build --release

# A development instance: creates a database, binds loopback, prints an admin key.
./target/release/srt-srtla-server --dev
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
`live_hsgif789`) and the `stats_key`, both shown once. Then publish and play:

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
| [`docs/SRTLA.md`](docs/SRTLA.md) | What the receiver implements and why |
| [`docs/OPERATIONS.md`](docs/OPERATIONS.md) | Deployment, limits, troubleshooting |
| [`docs/MIGRATION.md`](docs/MIGRATION.md) | Moving from SLS, and rolling back |
| [`docs/IMPLEMENTATION-STATUS.md`](docs/IMPLEMENTATION-STATUS.md) | What works, what is open |

## Configuration

One TOML file, validated at startup, no silent fallbacks:

```bash
./srt-srtla-server --config srt-srtla-server.toml --check
```

See [`examples/config/production.toml`](examples/config/production.toml) for a
commented reference. Durations are written `"10s"`, `"500ms"`, `"2m"` or `"1h"`.

## Docker

```bash
docker build -f docker/Dockerfile -t sls-srtla .
docker compose -f examples/docker-compose/compose.yaml up
```

The image is `scratch` with one static binary, runs as UID 3001, and uses the same
`/var/lib/sls` volume an SLS deployment uses, so an existing database is found and
imported.

## Build requirements

- Rust stable (2024 edition, 1.85 or newer).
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
