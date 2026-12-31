# Security policy

## Reporting a vulnerability

Report privately through GitHub's "Report a vulnerability" on this repository. Do not open a public
issue for a suspected vulnerability.

Include: the version or commit, what you did, what happened, and the impact you believe it has. A
reproducer is worth more than a description. You will get an answer within seven days.

## Supported versions

Before 1.0, only the latest 0.x release and the tip of `main` receive fixes; a fix ships as a new
patch or minor release. Once a 1.0 is tagged, the latest minor version receives fixes.

## Threat model

The design assumes:

| Trust boundary | Assumption                                                                                                                |
| -------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Publisher      | Untrusted. The stream id is a credential, checked before accept.                                                          |
| Player         | Untrusted. The player key is a credential, checked before accept.                                                         |
| SRTLA sender   | Untrusted. The receiver authenticates nothing; the stream id check happens in the SRT layer with the real client address. |
| API client     | Untrusted. Bearer token, constant-time comparison, per-subject rate limits.                                               |
| Database       | Trusted content, untrusted availability.                                                                                  |
| Operator       | Trusted.                                                                                                                  |

### What an attacker can do without credentials

- Send arbitrary UDP to the SRTLA port. The receiver answers only REG1, REG2, keepalives from
  registered links, and ACKs to registered links; everything else is dropped with a counter.
- Open an SRT handshake to either listener and be rejected. Brute-force attempts are counted per
  source IP and produce a temporary ban. Others can cause a ban on a shared or forged address, so a
  valid key passes it if it has at least 12 characters after its prefix or if it already worked from
  that network. Generated keys have at least 128 bits; a long key made of common words can still be
  guessed.
- Reach the HTTP API and get 401, 404 or 429.

### What an attacker cannot do

- Publish with an unknown or inactive key: the listen callback refuses before the socket is
  accepted, so no media path exists for it.
- Play a stream without a player key: keys map to exactly one publisher.
- Reach the internal SRT listener from off-host: it binds loopback only, and the hook rejects any
  loopback peer whose port is not a live SRTLA group. A local process with a stolen stream id is
  still refused.
- Learn whether a stream exists from `/stats`: a wrong key and an unknown stream both answer 404.
- Recover or test a key from the database alone: API and stats keys are stored as HMAC-SHA-256 under
  a secret in its own file (`streams.hashkey`), and stream passphrases are encrypted with
  ChaCha20-Poly1305 under a key file (`streams.key`). API keys imported from SLS keep their SHA-256
  hash only until their first use.
- Find a key in a log: every request path is stripped of its query string before a log line or
  metric label is written.
- Grow memory without bound: the SRTLA group, link, pending-group and rate-source tables are all
  capped, and the registration rate is enforced per source IP. HTTP connections are capped in total
  and per source IP, and idle ones are closed.

### Opt-in legacy compatibility

Both compatibility features default to off:

- `compatibility.legacy_publisher_aliases = false`: stored legacy path aliases are never consulted
  for publisher authentication and disabled snapshots skip alias hashing. When enabled, the regular
  publisher key is still checked first; aliases are exact, case-sensitive, HMAC-SHA-256 digest
  lookups in `AuthSnapshot`, bounded per stream, validated separately from regular keys (ASCII
  letters, digits, `-._` per segment plus `/`), and never returned in plaintext or logged. Unknown
  aliases count as failed publisher authentications. Deleting an alias swaps the snapshot before
  answering 204 (if that swap fails, the request fails and the server retries every second), and a
  missing or replaced `streams.hashkey` fails closed.
- `compatibility.legacy_stats_mode = "disabled"` by default. Only the explicit `"legacy_sls_1_5"`
  and `"legacy_sls_1_0"` values enable the legacy routes; there is no implicit global
  unauthenticated stats mode. When enabled, those routes intentionally expose one stream's
  statistics to anyone who knows or guesses a player key, publisher key or stored alias, subject to
  strict path validation (decoded once, no traversal/double encoding/backslash/whitespace), the
  existing per-IP `api.rate_limit_stats` bucket, and the rule that any explicit modern selector
  (`key`, `slsstats`, `openirlstats`) never falls back to legacy authentication. Legacy bodies never
  disclose a canonical publisher key the caller did not send; the 1.0.1 body key echoes the
  requested ID. These routes also send `Access-Control-Allow-Origin: *`, so any web page a visitor
  opens can read them through that visitor's network; modern routes send no CORS headers. Legacy
  `/stats/...` paths are redacted to `/stats` in access logs and metric labels, and query strings
  are stripped. The `reset` parameter is ignored so public legacy requests cannot alter modern
  cumulative counters. Legacy write/admin APIs (`/health`, `/api/stream-ids`, `/api/keys`) are not
  implemented.

Deployers enabling a legacy stats mode must treat the API port as a public statistics surface:
firewall it or reverse-proxy it, keep rate limits enabled, and prefer the authenticated modern
`/stats?key=…` routes for new clients.

### Explicit non-goals

- SRTLA has no authentication or encryption of its own. It never had; SRT's own encryption rides
  through unchanged.
- Legacy stats modes are compatibility endpoints, not a sandbox; enabling them deliberately makes
  that stream's statistics public. They are disabled by default and documented with operational
  precautions.
- The server does not defend against a denial of service that saturates the link. Rate limits bound
  the _work_ per request, not the bytes on the wire.
- A compromised operator account can do anything an operator can do.

## Implementation rules that the tests enforce

- `#![forbid(unsafe_code)]` in `crates/srtla` and `crates/server`. All FFI is in `crates/srt` and
  `crates/srt-sys`.
- No `unwrap`/`expect` on external input. The SRTLA parser is a pure function over a byte slice and
  is fuzzed.
- Constant-time comparison for every credential: group ids, API keys, stats keys.
- Passphrases are encrypted at rest; a passphrase without a key file is refused rather than stored
  in clear.
- Fail closed on configuration or database errors: exit 78, never a fallback path.

## Dependency policy

`deny.toml` denies copyleft licences the project cannot ship under, unknown registries, and the
known-wrong libsrt bindings. Advisories are never ignored; a finding that cannot be fixed becomes a
documented, time-boxed exception with an owner. See `LICENSING.md` and `deny.toml`.

## Disclosure

Fixes ship in a patch release with a note in `CHANGELOG.md`. Credit is given unless you ask
otherwise.
