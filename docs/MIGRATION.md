<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 AlexanderWagnerDev -->
# Migrating from srt-live-server

The server is **migratable, not drop-in**. Ports stay the same, an existing
`streams.db` is imported once, and the one SLS route NOALBS uses is served in its
format. Everything else is this server's own API.

## Before you start

1. **Stop the old server.** One process must own the database while it is
   imported.
2. **Copy the database.** Even though the import backs up first, take your own copy
   of `streams.db`. The import is one-way. For a container:
   `docker cp <container>:/var/lib/sls/streams.db .` (copy the whole directory if it
   contains `streams.key` and `streams.hashkey` from an earlier sls-srtla run).
3. **Note the SLS version.** The importer handles the 1.5.2 schema: `stream_ids`,
   `api_keys`, `access_logs`.
4. **The API port.** It listens on `0.0.0.0:8080` by default, like SLS, so a
   panel or NOALBS in another container can reach it. Firewall the port or put a
   reverse proxy in front.

## `--check` is not a dry run

`--check` opens the database with the configured import settings. It performs the
one-way import, writes the backup and generates the admin key when none exists.
Take your copy first, and capture stderr: the admin key is printed only there.

## What the import does

On first start, when `database.path` names an existing SLS database and
`database.import_sls` is on:

| Step | Effect |
|---|---|
| 1 | `streams.db.bak-<unix seconds>` is written next to the database using SQLite's online backup API. |
| 2 | The schema is detected: a `stream_ids` table and `user_version = 0` mean SLS. |
| 3 | `stream_ids` rows are grouped by publisher. Each publisher becomes one `streams` row. The old id is kept as the publisher key when it is already a valid token, so existing senders need no reconfiguration; a path or an id with reserved characters is reissued as a `live_…` token. The old string is stored as the stream `name` either way, and its players become `player_keys` rows, carried over unchanged. |
| 4 | `api_keys` rows keep their SLS SHA-256 hash, marked as legacy, so **existing API keys keep working**. The first successful use of each key replaces that hash with this server's HMAC-SHA-256; a key never used stays on SHA-256 until it is. |
| 5 | Each imported stream gets a new per-stream `stats_key` (`sts_…`), and each imported player gets its own `stats_key` too. Only hashes and hints are stored; the plaintext is discarded. |
| 6 | An import marker is written to `schema_meta`, so a restart never imports again. |
| 7 | The SLS tables are left in place and untouched. |

The import never writes to the SLS tables. After it, the direction is one-way: this
server reads and writes its own schema.

## What keeps working

- **Ports** 4000 (players), 4001 (publishers), 5000/udp (SRTLA).
- **Player keys.** The stream ids are the same strings.
- **Existing API keys and their permissions.**
- **The `/stats` shape NOALBS reads**, with the publisher entry under the fixed key `live`.

### Stats keys after the import

Every imported player gets its own new stats key, and the old player key keeps
working as a stats key (`api.player_key_as_stats_key`, on by default). An
existing SLS stats URL can therefore stay with one proxy rewrite:

```nginx
location ~ ^/stats/(?<player>.+)$ {
    proxy_pass http://127.0.0.1:8080/stats?key=$player&openirlstats;
}
```

The plaintext of the new player stats keys is not stored: the import generates
them and keeps only the hash and a hint. To hand a client its own key, use
`POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`; the answer
contains the new key once. A player key containing `/` is sent as `%2F` in that
path.

## What changes

| SLS | This server |
|---|---|
| Publisher stream ids | Kept when they are already a valid token; paths are reissued as `live_…` tokens, and the old string becomes the stream name |
| `/stats/{player}` | `/stats?key=<stats_key>`: the stream stats key, a player stats key, or (by default) the player key |
| `/stats` without auth | 404 without a valid key; there is no unauthenticated mode |
| `publishers["<streamid>"]` | `publishers["live"]` (fixed key) |
| `sls.conf` | a TOML file; `sls-srtla --sls-config sls.conf` translates the settings. Streams are not in `sls.conf` and stay an explicit API step. `latency_min`/`latency_max` keep their SLS meaning for publishers: they become `ingest.latency_ms`/`ingest.max_latency_ms` as well as the player clamp. |
| Panel endpoints (`/api/stream-ids`, `/api/keys`) | `/api/v1/streams`, `/api/v1/api-keys` |
| Falls back to `/tmp/streams.db` on a database error | exits 78 |

The legacy SLS panel endpoints are deliberately outside the current roadmap. slspanel (`slspanel-docker`
and `irl4-gwlxm-slspanel-docker`) uses `/api/v1` instead: point `SLS_API_URL` at
this server's API port (`8080`) and set `SLS_API_KEY` to an API key with `write`
permission (`admin` to delete streams). A panel release that still calls
`/api/stream-ids` does not work against this server.

The `/stats` difference is deliberate and documented in [`API.md`](API.md): a
player key in a URL is a credential every encoder can see, so the statistics key
exists separately, per stream and per player. The player key itself is still
accepted as a stats key by default (`api.player_key_as_stats_key`), which is what
keeps SLS-style stats URLs working; turn that off to require the stats keys.

## NOALBS
Until native NOALBS support is implemented and verified (see the
[NOALBS integration plan](NOALBS-INTEGRATION.md)), configure the existing
SLS adapter with its explicit format flag:

```json
{"type":"SrtLiveServer",
 "statsUrl":"http://host:8080/stats?key=sts_…&slsstats",
 "publisher":"live"}
```

The SLS shape always uses the fixed publisher key `live`. Get the stats key from
`POST /api/v1/streams` when you create the stream, or from
`POST /api/v1/streams/{id}/rotate-stats-key` if it was imported.

The OpenIRL adapter is another fallback: use
`/stats?key=<stats_key>&openirlstats` without a publisher field. These formats
are implemented, but actual NOALBS end-to-end behavior remains to be verified.

`/stats` always requires a valid key - the stream's stats key, a player's stats
key, or (by default) a player key - and answers 404 without one. The
existing NOALBS adapters can treat this as offline and may log the entire URL on
errors, so keep logs private and rotate a leaked key.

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

- [ ] Copy of `streams.db` taken, old server stopped.
- [ ] `sls-srtla --sls-config /etc/sls/sls.conf > sls-srtla.toml`
      run; the stderr report reviewed.
- [ ] `database.path` points at the existing database.
- [ ] `database.create_if_missing` is off.
- [ ] `database.import_sls` is on.
- [ ] Admin key recorded from the `--check`/first-start output, or
      `database.admin_key_file` configured.
- [ ] `sls-srtla --config … --check` passes and reports the expected stream
      and key counts.
- [ ] The import logged "imported the SLS database into the server schema"
      (during `--check` or the first start).
- [ ] New publisher keys read from `GET /api/v1/streams`; the `name` is the old SLS
      string and `publisher_key` is the new token.
- [ ] One sender reconfigured with its `live_…` key connects; one player plays with
      its carried-over key.
- [ ] NOALBS switched to the new `statsUrl` with `"publisher": "live"`, and shows
      the stream.
- [ ] API keys still authenticate against `/api/v1`.
