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
| 3 | `stream_ids` rows are grouped by publisher. Each publisher becomes one `streams` row. The old id is kept as the publisher key when it is already a valid token, so existing senders need no reconfiguration; a path or an id with reserved characters is reissued as a `live_…` token. With `compatibility.legacy_publisher_aliases = true`, each such reissued legacy id is also stored as an HMAC-SHA-256-hashed publisher alias for that canonical stream (the plaintext alias is not stored; only a masked hint). An unsupported legacy id or a credential conflict aborts the import transaction and rolls everything back with a redacted error. The old string is stored as the stream `name` either way, and its players become `player_keys` rows, carried over unchanged. |
| 4 | `api_keys` rows keep their SLS SHA-256 hash, marked as legacy, so **existing API keys keep working**. The first successful use of each key replaces that hash with this server's HMAC-SHA-256; a key never used stays on SHA-256 until it is. |
| 5 | Each imported stream gets a new per-stream `stats_key` (`sts_…`), and each imported player gets its own `stats_key` too. Only hashes and hints are stored; the plaintext is discarded. |
| 6 | An import marker is written to `schema_meta`, so a restart never imports again. |
| 7 | The SLS tables are left in place and untouched. |

The import never writes to the SLS tables. After it, the direction is one-way: this
server reads and writes its own schema.

## What keeps working

- **Ports** 4000 (players), 4001 (publishers), 5000/udp (SRTLA).
- **Player keys.** The stream ids are the same strings, including imported path-based keys with `/` (percent-encoded as `%2F` in API paths and `%2F`-encoded in SRT player URLs).
- **Existing path-based publisher stream ids** only when `compatibility.legacy_publisher_aliases = true` is enabled before the import: they become aliases of the reissued canonical publisher key. This is not a general legacy API compatibility mode.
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
| Publisher stream ids | Kept when they are already a valid token; paths are reissued as `live_…` tokens, and the old string becomes the stream name. With opt-in legacy compatibility the old path also keeps authenticating as a hashed alias; endpoints, stats shapes and panel APIs are not otherwise made SLS-compatible |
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

## Opt-in legacy publisher aliases

Older senders may be configured with path-based IDs such as
`srt-handy/live_123456`, `group/stream1` or `domain/app/stream`. New streams
still accept only single-token publisher keys. To keep existing senders without
rekeying every client:

1. Stop the server and back up the database plus `streams.key` and
   `streams.hashkey`.
2. Set the following in `config.toml` **before** importing an SLS database, if
   the automatic import should create aliases:

   ```toml
   [compatibility]
   legacy_publisher_aliases = true
   ```

   Enabling or disabling this switch requires a restart. The default is
   `false`; in that mode the import behavior is unchanged and aliases never
   authenticate.
3. Start the server. During SLS import, each replaced legacy publisher id is
   stored as a hashed alias, transactionally with its stream and players. The
   import log and startup report count the aliases created. The backup written
   before import is `streams.db.bak-<unix seconds>`.
4. Verify the automatic aliases:

   ```sh
   curl -H "Authorization: Bearer $SLS_API_KEY" \
     http://127.0.0.1:8080/api/v1/streams/1/publisher-aliases
   ```

   Only numeric ids, masked hints and creation times are returned. The old
   sender can keep its path-based ID; it resolves to the same canonical stream,
   limits, takeover, passphrase, stats, players, webhooks, NOALBS route and
   SRTLA link binding as the regular publisher key.
5. If an invalid or conflicting legacy id stopped the import, nothing was
   committed and the marker was not written. The error names only a redacted
   hint, never the full credential. Fix or explicitly decide that stream, then
   retry the import with the original database unchanged.

A server that was already migrated earlier does **not** need to re-import the
old SLS database. Enable the compatibility switch, restart, and add aliases to
the existing canonical stream, either in the panel or through the API:

```sh
curl -X POST -H "Authorization: Bearer $SLS_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"alias":"srt-handy/live_123456"}' \
  http://127.0.0.1:8080/api/v1/streams/1/publisher-aliases
```

Revoke an alias immediately with
`DELETE /api/v1/streams/{id}/publisher-aliases/{alias_id}`. Deletion swaps the
in-memory auth snapshot before answering, so new connections cannot use a
revoked alias. Deleting a stream also deletes its aliases; recreating the same
stream never revives them. A restart never duplicates aliases.

Supported aliases are exact, case-sensitive, `/`-separated path segments up to
256 bytes with ASCII letters, digits and `-._~:`. Unsafe or ambiguous forms are
rejected, never normalized (see `docs/CONFIGURATION.md` and `docs/API.md`).
Player keys are unchanged; imported player keys containing `/` remain valid and
must be percent-encoded in API paths. There are no player aliases.

Security and performance notes: only HMAC-SHA-256 digests and masked hints are
stored; aliases are indexed by digest in the existing `AuthSnapshot`, so
publisher authentication adds no SQLite query per connection and no lookup in
the media path. Every existing ban, brute-force, passphrase, IP, limit and
takeover check still applies. A missing `streams.hashkey` alongside stored
aliases fails startup; a replaced hash secret cannot match stored alias digests,
so alias authentication fails closed. HTTP API clients must feature-detect
`capabilities.legacy_publisher_aliases` in `/api/v1/server`; this is not full
legacy SLS API compatibility.

Rollback for an alias-only change does not require restoring the database:
delete the aliases through the API or set
`compatibility.legacy_publisher_aliases = false` and restart. For a migration
rollback, stop the server and restore the pre-import backup (and its matching
hash/encryption key files), accepting that API changes made after import are
lost.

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
- [ ] Optional legacy compatibility enabled before import; `GET
      /api/v1/streams/{id}/publisher-aliases` shows the expected masked aliases,
      and an unchanged path-based SRT/SRTLA publisher connects to the canonical
      stream. Revocation blocks the next connection.
- [ ] NOALBS switched to the new `statsUrl` with `"publisher": "live"`, and shows
      the stream.
- [ ] API keys still authenticate against `/api/v1`.
