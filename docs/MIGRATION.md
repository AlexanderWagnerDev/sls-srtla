<!-- SPDX-License-Identifier: MIT -->
# Migrating from srt-live-server

The server is **migratable, not drop-in**. Ports stay the same, an existing
`streams.db` is imported once, and the one SLS route NOALBS uses is served in its
format. Everything else is this server's own API.

## Before you start

1. **Copy the database.** Even though the import backs up first, take your own copy
   of `streams.db`. The import is one-way.
2. **Note the SLS version.** The importer handles the 1.5.2 schema: `stream_ids`,
   `api_keys`, `access_logs`.
3. **Plan the reverse proxy.** The API defaults to `127.0.0.1:8080`. If your panel
   reaches SLS on a public port, point it at the proxy, not directly at the API.

## What the import does

On first start, when `database.path` names an existing SLS database and
`database.import_sls` is on:

| Step | Effect |
|---|---|
| 1 | `streams.db.bak-<unix seconds>` is written next to the database using SQLite's online backup API. |
| 2 | The schema is detected: a `stream_ids` table and `user_version = 0` mean SLS. |
| 3 | `stream_ids` rows are grouped by publisher. Each publisher becomes one `streams` row with a **newly generated token key**; the old publisher string is stored as the stream `name`, and its players become `player_keys` rows, carried over unchanged. |
| 4 | `api_keys` rows are copied with their SHA-256 hex unchanged, so **existing API keys keep working**. |
| 5 | Each imported stream gets a new per-stream `stats_key`. |
| 6 | An import marker is written to `schema_meta`, so a restart never imports again. |
| 7 | The SLS tables are left in place and untouched. |

The import never writes to the SLS tables. After it, the direction is one-way: this
server reads and writes its own schema.

## What keeps working

- **Ports** 4000 (players), 4001 (publishers), 5000/udp (SRTLA).
- **Player keys.** The stream ids are the same strings.
- **Existing API keys and their permissions.**
- **The `/stats` shape NOALBS reads**, keyed by the publisher's current key.

## What changes

| SLS | This server |
|---|---|
| Publisher stream ids | Reissued as `live_…` tokens; the old string becomes the stream name |
| `/stats/{player}` | `/stats?key=<stats_key>` — the stats key, not the player key |
| `/stats` without auth | 404 without a valid key |
| `publishers["live"]` | `publishers["<publisher key>"]` |
| `sls.conf` | a TOML file; `srt-srtla-server --sls-config sls.conf` translates the settings. Streams are not in `sls.conf` and stay an explicit API step. |
| Panel endpoints (`/api/stream-ids`, `/api/keys`) | `/api/v1/streams`, `/api/v1/api-keys` |
| Falls back to `/tmp/streams.db` on a database error | exits 78 |

The `/stats` difference is deliberate and documented in [`API.md`](API.md): a
player key in a URL is a credential every encoder can see, so the statistics key is
separate and per stream.

## NOALBS
NOALBS needs one configuration change, its `statsUrl`:

```json
{"type":"SrtLiveServer",
 "statsUrl":"http://host:8080/stats?key=sk_…",
 "publisher":"live_hsgif789"}
```

`publisher` is the stream's current publisher key. After an import, read it from
`GET /api/v1/streams`: the old SLS string is the stream `name` and `publisher_key`
is the new token. Get the stats key from `POST /api/v1/streams` when you create the
stream, or from `POST /api/v1/streams/{id}/rotate-stats-key` if it was imported.

The adapter reads `publishers[publisher]`, which is why the value is the publisher
key and not SLS's literal `"live"`. SLS itself only worked with NOALBS when its
config field was the word `live`; this server indexes by the real publisher, so
several streams are distinguishable.

Our `/stats` answers 404 without a valid key, so a NOALBS instance with an old or
missing key will show the stream as offline rather than failing loudly. Set
`RUST_LOG=server=debug` during the migration to see the request.

## Rolling back

There is no automatic rollback, and the import marker is one-way by design. What
you can do:

1. Stop this server.
2. Restore `streams.db` from the `.bak-<ts>` file the import wrote, or from your
   own copy.
3. Start SLS as before.

Any changes made through this server's API after the import (new streams, rotated
keys, new API keys) are lost by that rollback. That is why the migration guide asks
for a copy first and why a rollback is a one-time escape hatch, not a routine
operation.

## Checklist

- [ ] Copy of `streams.db` taken.
- [ ] `srt-srtla-server --sls-config /etc/sls/sls.conf > srt-srtla-server.toml`
      run; the stderr report reviewed.
- [ ] `database.path` points at the existing database.
- [ ] `database.create_if_missing` is off.
- [ ] `database.import_sls` is on.
- [ ] Admin key recorded, or `database.admin_key_file` configured.
- [ ] `srt-srtla-server --config … --check` passes and reports the expected stream
      and key counts.
- [ ] First start logged "imported the SLS database into the server schema".
- [ ] New publisher keys read from `GET /api/v1/streams`; the `name` is the old SLS
      string and `publisher_key` is the new token.
- [ ] One sender reconfigured with its `live_…` key connects; one player plays with
      its carried-over key.
- [ ] NOALBS switched to the new `statsUrl` and the `publisher` token, and shows the
      stream.
- [ ] API keys still authenticate against `/api/v1`.
