# Migrating from srt-live-server

The server is **migratable, not drop-in**. Ports stay the same, an existing `streams.db` is imported
once, and the one SLS route NOALBS uses is served in its format. Everything else is this server's
own API.

## Before you start

1. **Stop the old server.** One process must own the database while it is imported.
2. **Copy the database.** Even though the import backs up first, take your own copy of `streams.db`.
   The import is one-way. For a container: `docker cp <container>:/var/lib/sls/streams.db .` (copy
   the whole directory if it contains `streams.key` and `streams.hashkey` from an earlier sls-srtla
   run).
3. **Note the SLS version.** The importer handles the 1.5.2 schema: `stream_ids`, `api_keys`,
   `access_logs`.
4. **The API port.** It listens on `0.0.0.0:8080` by default, like SLS, so a panel or NOALBS in
   another container can reach it. Firewall the port or put a reverse proxy in front.

## Check the database first

`--check` only reads. It reports how many publishers and API keys the first start would import, and
writes no backup, schema or admin key:

```sh
sls-srtla --config sls-srtla.toml --check
```

With a compatibility option on (see
[Opt-in legacy publisher aliases](#opt-in-legacy-publisher-aliases)), it also exits with 78 and
lists every old publisher id the import would refuse, by its `stream_ids.id`: an id with unsupported
characters, or a path that is a publisher id and a player id at once. Change those in the old server
before you switch, or import with the compatibility options off.

## What the import does

On first start, when `database.path` names an existing SLS database and `database.import_sls` is on:

| Step | Effect                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ---- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1    | `streams.db.bak-<unix seconds>` is written next to the database using SQLite's online backup API.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| 2    | The schema is detected: a `stream_ids` table and `user_version = 0` mean SLS.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| 3    | `stream_ids` rows are grouped by publisher. Each publisher becomes one `streams` row. The old id is kept as the publisher key when it is already a valid token, so existing senders need no reconfiguration; a path or an id with reserved characters is reissued as a `live_…` token. With `compatibility.legacy_publisher_aliases = true` or an enabled `compatibility.legacy_stats_mode`, each such reissued legacy id is also stored as an HMAC-SHA-256-hashed publisher alias for that canonical stream (the alias table holds only the hash and a masked hint; the plaintext id remains in the stream `name`, which API keys with `read` can list, and in the untouched SLS tables, so treat both as credentials). An unsupported legacy id or a credential conflict aborts the import transaction and rolls everything back with a redacted error. The old string is stored as the stream `name` either way, and its players become `player_keys` rows, carried over unchanged. |
| 4    | `api_keys` rows keep their SLS SHA-256 hash, marked as legacy, so **existing API keys keep working**. The first successful use of each key replaces that hash with this server's HMAC-SHA-256; a key never used stays on SHA-256 until it is.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| 5    | Each imported stream gets a new per-stream `stats_key` (`sts_…`), and each imported player gets its own `stats_key` too. Only hashes and hints are stored; the plaintext is discarded.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| 6    | An import marker is written to `schema_meta`, so a restart never imports again.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| 7    | The SLS tables are left in place and untouched.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |

The import never writes to the SLS tables. After it, the direction is one-way: this server reads and
writes its own schema.

## What keeps working

- **Ports** 4000 (players), 4001 (publishers), 5000/udp (SRTLA).
- **Player keys.** The stream ids are the same strings, including imported path-based keys with `/`
  (percent-encoded as `%2F` in API paths and `%2F`-encoded in SRT player URLs).
- **Existing path-based publisher stream ids** only when
  `compatibility.legacy_publisher_aliases = true` is enabled before the import: they become aliases
  of the reissued canonical publisher key. With an enabled `compatibility.legacy_stats_mode` those
  aliases are stored for the legacy stats lookup even when alias authentication stays off. This is
  not a general legacy API compatibility mode.
- **Existing API keys and their permissions.**
- **The `/stats` shape NOALBS reads**, with the publisher entry under the fixed key `live`; legacy
  SLS 1.5.2 and 1.0.1 stats paths are available only through the explicit opt-in modes below.

### Stats keys after the import

Every imported player gets its own new stats key, and the old player key keeps working as a stats
key (`api.player_key_as_stats_key`, on by default). An existing SLS stats URL can therefore stay
with one proxy rewrite (recommended, keeps authentication):

```nginx
location ~ ^/stats/(?<player>.+)$ {
    proxy_pass http://127.0.0.1:8080/stats?key=$player&openirlstats;
}
```

The plaintext of the new player stats keys is not stored: the import generates them and keeps only
the hash and a hint. To hand a client its own key, use
`POST /api/v1/streams/{id}/players/{player}/rotate-stats-key`; the answer contains the new key once.
A player key containing `/` is sent as `%2F` in that path.

## What changes

| SLS                                                 | This server                                                                                                                                                                                                                                                                                  |
| --------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Publisher stream ids                                | Kept when they are already a valid token; paths are reissued as `live_…` tokens, and the old string becomes the stream name. With opt-in legacy compatibility the old path also keeps authenticating as a hashed alias. Endpoints and panel APIs are not otherwise made SLS-compatible       |
| `/stats/{player}`                                   | `/stats?key=<stats_key>`: the stream stats key, a player stats key, or (by default) the player key. Opt-in `compatibility.legacy_stats_mode = "legacy_sls_1_5"` or `"legacy_sls_1_0"` serves the reference legacy paths and shapes; modern endpoints stay unchanged                          |
| `/stats/{player}` without auth                      | 404 without a valid key by default; there is no implicit unauthenticated mode. Opt-in legacy modes deliberately serve unauthenticated compatibility stats endpoints; see below and [`API.md`](API.md)                                                                                        |
| `publishers["<streamid>"]`                          | `publishers["live"]` (fixed key) on modern `&slsstats`; legacy routes use `publishers.live` or the originally requested ID in 1.0.1 mode                                                                                                                                                     |
| `/health`                                           | Not served. Use `/healthz` (liveness) or `/readyz` (readiness); `/healthz` has a different JSON body and no `service` field. No legacy health compatibility endpoint is implemented                                                                                                          |
| `/api/stream-ids` (`GET`, `POST`, `DELETE`)         | Not served; use `/api/v1/streams`. No legacy write admin API is implemented                                                                                                                                                                                                                  |
| `/api/keys` (`POST`)                                | Not served; use `/api/v1/api-keys`. No legacy write admin API is implemented                                                                                                                                                                                                                 |
| `sls.conf`                                          | a TOML file; `sls-srtla --sls-config sls.conf` translates the settings. Streams are not in `sls.conf` and stay an explicit API step. `latency_min`/`latency_max` keep their SLS meaning for publishers: they become `ingest.latency_ms`/`ingest.max_latency_ms` as well as the player clamp. |
| Panel endpoints (`/api/stream-ids`, `/api/keys`)    | `/api/v1/streams`, `/api/v1/api-keys`; panels use `/api/v1` and feature-detect capabilities from `/api/v1/server`                                                                                                                                                                            |
| Falls back to `/tmp/streams.db` on a database error | exits 78                                                                                                                                                                                                                                                                                     |

The legacy SLS panel endpoints are deliberately outside the current roadmap. slspanel
(`slspanel-docker` and `irl4-gwlxm-slspanel-docker`) uses `/api/v1` instead: point `SLS_API_URL` at
this server's API port (`8080`) and set `SLS_API_KEY` to an API key with `write` permission (`admin`
to delete streams). A panel release that still calls `/api/stream-ids` does not work against this
server. The legacy `/health`, `/api/stream-ids` and `/api/keys` write/admin routes are deliberately
not implemented without explicit approval; this server only offers the opt-in read-only stats
compatibility paths below.

The `/stats` difference is deliberate and documented in [`API.md`](API.md): a player key in a URL is
a credential every encoder can see, so the statistics key exists separately, per stream and per
player. The player key itself is still accepted as a stats key by default
(`api.player_key_as_stats_key`), which is what keeps SLS-style stats URLs working; turn that off to
require the stats keys.

## Opt-in legacy stats compatibility

For older clients that hard-code SLS-style legacy stats paths, set one restart-level mode in
`config.toml`:

```toml
[compatibility]
legacy_stats_mode = "legacy_sls_1_5"   # or "legacy_sls_1_0"; default "disabled"
```

The default is `"disabled"`, and existing configurations keep working unchanged. Changing the mode
requires a restart (a `SIGHUP` reload reports `compatibility.legacy_stats_mode` as
restart-required). Modern `/stats?key=…`, `&slsstats`, `&openirlstats`, `/stats/{publisher}?key=…`,
`/api/v1/stats` and `/api/v1/stats/{publisher}` stay unchanged; an explicit modern selector always
takes the authenticated path, and a wrong modern key never falls back to a legacy route.

- **`"legacy_sls_1_5"`** serves `GET /stats/{player_id}` with the default SLS 1.5.2 body (including
  SRTLA peers and summed peer totals) or, with `?legacy=1`, the deprecated `publishers.live`
  camelCase body plus `Deprecation`/`Warning` headers. A player key resolves even while offline; a
  publisher key or an old publisher id stored as an alias works only while that publisher is
  connected, as in SLS 1.5.2. Invalid or unsafe IDs answer 404
  `{"status":"error","message":"Invalid player key"}`. This is the compatibility mode for old
  NOALBS/SLS 1.5.2 SLS clients.
- **`"legacy_sls_1_0"`** serves `GET /stats/{publisher_id}` with the SLS 1.0.1 ten-field body keyed
  by the requested ID. It resolves exact stored legacy publisher aliases (including those created by
  SLS import when this mode was set before import, or aliases added through the API later) to their
  canonical stream's stats, independently of whether `legacy_publisher_aliases` enables alias
  authentication. Unknown or offline safe paths answer HTTP 200 `{"status":"ok","publishers":{}}`;
  unsafe paths answer 404 `{"status":"error"}`.

**Security and limitations.** Legacy modes are opt-in, unauthenticated compatibility endpoints:
anyone who knows or guesses player, publisher or alias IDs can read that stream's stats. Keep port
`8080` firewalled or behind a trusted reverse proxy, keep `api.rate_limit_stats` enabled (legacy
requests use the same per-IP `Stats` bucket), and prefer modern keyed URLs for new setups. As in the
original SLS servers, legacy paths are percent-decoded once (`%2F` and `/` name the same ID; double
encoding, traversal and other unsafe IDs are rejected) and legacy answers carry
`Access-Control-Allow-Origin: *` (including 404 and 429; `OPTIONS` preflight returns 204) so any web
page can read them; modern routes send no CORS headers. Responses never disclose a canonical
publisher key the caller did not send or another stream's credential. The SLS 1.0.1 body repeats the
requested ID, so a saved response can contain a publisher key or alias. Access logs and metrics
redact `/stats/{…}` paths to `/stats` and strip query strings. The old `?reset` parameter is
accepted but deliberately ignored on legacy routes so a public request cannot reset modern
cumulative counters; this is a documented limitation. No legacy write/admin API (`/api/stream-ids`,
`/api/keys`) is added.

Panels detect `capabilities.legacy_stats` from `/api/v1/server` and show legacy stats URLs only when
`supported` and `enabled` are true with a recognized `mode`, always next to the recommended modern
URLs. An older server without the capability hides legacy URLs. A key that HTTP clients would encode
or normalize (such as `.`, `..` or an empty/dot path segment) suppresses its legacy URL while the
modern keyed URL stays visible. All four panel branches fetch stored aliases in one
`GET /api/v1/publisher-aliases` request instead of one request per stream (N+1).

## Opt-in legacy publisher aliases

Older senders may be configured with path-based IDs such as `srt-handy/live_123456`, `group/stream1`
or `domain/app/stream`. New streams still accept only single-token publisher keys. To keep existing
senders without rekeying every client:

1. Stop the server and back up the database plus `streams.key` and `streams.hashkey`.
2. Set the following in `config.toml` **before** importing an SLS database, if the automatic import
   should create aliases:

   ```toml
   [compatibility]
   legacy_publisher_aliases = true
   # Optional: either legacy stats mode also creates aliases for its route.
   # legacy_stats_mode = "legacy_sls_1_5"
   ```

   Enabling or disabling either switch requires a restart. The default is `false` / `"disabled"`; in
   that mode the import behavior is unchanged and aliases never authenticate or resolve in stats. An
   enabled `legacy_stats_mode` stores aliases for stats lookup without turning on alias
   authentication; `legacy_publisher_aliases = true` still enables publisher authentication
   separately.

3. Start the server. During SLS import, each replaced legacy publisher id is stored as a hashed
   alias, transactionally with its stream and players. The import log and startup report count the
   aliases created. The backup written before import is `streams.db.bak-<unix seconds>`.
4. Verify the automatic aliases:

   ```sh
   curl -H "Authorization: Bearer $SLS_API_KEY" \
     http://127.0.0.1:8080/api/v1/streams/1/publisher-aliases
   ```

   Only numeric ids, masked hints and creation times are returned. The old sender can keep its
   path-based ID; it resolves to the same canonical stream, limits, takeover, passphrase, stats,
   players, webhooks, NOALBS route and SRTLA link binding as the regular publisher key.

5. If an invalid or conflicting legacy id stopped the import, nothing was committed and the marker
   was not written. The error names only a redacted hint and the `stream_ids` row, never the full
   credential; `--check` shows the same list beforehand. Fix or explicitly decide those streams,
   then retry the import with the original database unchanged.

A server that was already migrated earlier does **not** need to re-import the old SLS database.
Enable the compatibility switch, restart, and add aliases to the existing canonical stream, either
in the panel or through the API:

```sh
curl -X POST -H "Authorization: Bearer $SLS_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"alias":"srt-handy/live_123456"}' \
  http://127.0.0.1:8080/api/v1/streams/1/publisher-aliases
```

Revoke an alias immediately with `DELETE /api/v1/streams/{id}/publisher-aliases/{alias_id}`.
Deletion swaps the in-memory auth snapshot before answering, so new connections cannot use a revoked
alias, and disconnects a publisher that authenticated with that alias. Deleting a stream also
deletes its aliases; recreating the same stream never revives them. A restart never duplicates
aliases.

Supported aliases are exact, case-sensitive, `/`-separated path segments up to 256 bytes with ASCII
letters, digits and `-._` (no `~` or `:`). Unsafe or ambiguous forms are rejected, never normalized
(see `docs/CONFIGURATION.md` and `docs/API.md`). Player keys are unchanged; imported player keys
containing `/` remain valid and must be percent-encoded in API paths. There are no player aliases.
With an enabled `legacy_stats_mode`, stored aliases also resolve `GET /stats/{alias}` for stats
without enabling alias authentication (in `legacy_sls_1_5` only while the publisher is connected);
that route is unauthenticated compatibility mode and must be exposed intentionally.

Security and performance notes: only HMAC-SHA-256 digests and masked hints are stored; aliases are
indexed by digest in the existing `AuthSnapshot`, so publisher authentication adds no SQLite query
per connection and no lookup in the media path. Every existing ban, brute-force, passphrase, IP,
limit and takeover check still applies. A missing `streams.hashkey` alongside stored aliases fails
startup; a replaced hash secret cannot match stored alias digests, so alias authentication fails
closed. HTTP API clients must feature-detect `capabilities.legacy_publisher_aliases` in
`/api/v1/server`; this is not full legacy SLS API compatibility.

Rollback for an alias-only change does not require restoring the database: delete the aliases
through the API or set `compatibility.legacy_publisher_aliases = false` and restart. For a migration
rollback, stop the server and restore the pre-import backup (and its matching hash/encryption key
files), accepting that API changes made after import are lost.

Versions before 0.1.5 can open the same database but do not know aliases. If you run one of them for
a while, a stream deleted and recreated there under the same publisher key gets its old aliases back
after the next upgrade. Delete the aliases before such a downgrade. Otherwise start the upgraded
server with `legacy_publisher_aliases = false`, delete the aliases that no longer belong to their
stream, and only then turn the option on.

## NOALBS

Until native NOALBS support is implemented and verified (see the
[NOALBS integration plan](NOALBS-INTEGRATION.md)), configure the existing SLS adapter with its
explicit format flag (recommended, authenticated):

```json
{
  "type": "SrtLiveServer",
  "statsUrl": "http://host:8080/stats?key=sts_…&slsstats",
  "publisher": "live"
}
```

The SLS shape always uses the fixed publisher key `live`. Get the stats key from
`POST /api/v1/streams` when you create the stream, or from
`POST /api/v1/streams/{id}/rotate-stats-key` if it was imported.

The OpenIRL adapter is another fallback: use `/stats?key=<stats_key>&openirlstats` without a
publisher field. These formats are implemented, but actual NOALBS end-to-end behavior remains to be
verified.

Alternatively, older NOALBS/SLS clients that cannot change their stats URL can use the opt-in
`compatibility.legacy_stats_mode` routes: `"legacy_sls_1_5"` serves `/stats/{player}` and
`/stats/{player}?legacy=1`, and `"legacy_sls_1_0"` serves `/stats/{publisher}` including stored
legacy aliases. These legacy modes are unauthenticated compatibility endpoints and should be limited
to trusted networks with firewall, proxy and rate limits; modern keyed URLs remain recommended.

`/stats` always requires a valid key on the modern routes — the stream's stats key, a player's stats
key, or (by default) a player key — and answers 404 without one unless a legacy stats mode is
explicitly enabled. The existing NOALBS adapters may log the entire URL on errors, so keep logs
private and rotate a leaked key. The server redacts `/stats/{...}` credentials from its own access
logs and metrics, but cannot redact client-side logs.

## Rolling back

There is no automatic rollback, and the import marker is one-way by design. What you can do:

1. Stop this server.
2. Restore `streams.db` from the `.bak-<ts>` file the import wrote, or from your own copy.
3. Start SLS as before.

Any changes made through this server's API after the import (new streams, rotated keys, new API
keys) are lost by that rollback. That is why the migration guide asks for a copy first and why a
rollback is a one-time escape hatch, not a routine operation.

## Checklist

- [ ] Copy of `streams.db` taken, old server stopped.
- [ ] `sls-srtla --sls-config /etc/sls/sls.conf > sls-srtla.toml` run; the stderr report reviewed.
- [ ] `database.path` points at the existing database.
- [ ] `database.create_if_missing` is off.
- [ ] `database.import_sls` is on.
- [ ] Admin key recorded from the first-start output, or `database.admin_key_file` configured.
- [ ] `sls-srtla --config … --check` passes and reports the expected stream and key counts.
- [ ] The import logged "imported the SLS database into the server schema" on the first start.
- [ ] New publisher keys read from `GET /api/v1/streams`; the `name` is the old SLS string and
      `publisher_key` is the new token.
- [ ] One sender reconfigured with its `live_…` key connects; one player plays with its carried-over
      key.
- [ ] Optional legacy compatibility enabled before import;
      `GET     /api/v1/streams/{id}/publisher-aliases` (or `/api/v1/publisher-aliases`) shows the
      expected masked aliases, and an unchanged path-based SRT/SRTLA publisher connects to the
      canonical stream. Revocation blocks the next connection.
- [ ] If legacy stats mode is intentionally enabled, `GET /api/v1/server` reports the expected
      `capabilities.legacy_stats.mode`; `GET /stats/{player}` (1.5.2) or `GET /stats/{publisher}`
      (1.0.1) returns the reference shape, the port is firewalled/proxied, rate limits are set, and
      modern `/stats?key=…` still works. Otherwise the legacy paths return 404.
- [ ] NOALBS switched to the new `statsUrl` with `"publisher": "live"`, and shows the stream.
- [ ] API keys still authenticate against `/api/v1`.
- [ ] `/healthz` and `/readyz` are used instead of the absent legacy `/health`; `/api/stream-ids`
      and `/api/keys` are replaced by `/api/v1/streams` and `/api/v1/api-keys`.
