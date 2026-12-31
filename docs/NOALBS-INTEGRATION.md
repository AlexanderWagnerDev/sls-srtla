# Native NOALBS integration plan

Status: **planned, not implemented or end-to-end verified** (D-4). Goal: a first-class stream server
type in NOALBS, consuming this server's native versioned statistics without pretending to be OpenIRL
or SRT Live Server. NOALBS remains a separate application; no OBS or chat automation belongs inside
sls-srtla.

## 1. Baseline and contract

Upstream: [NOALBS](https://github.com/NOALBS/nginx-obs-automatic-low-bitrate-switching) (default
branch `v2`). Existing source references:
[`mod.rs`](https://github.com/NOALBS/nginx-obs-automatic-low-bitrate-switching/blob/v2/src/stream_servers/mod.rs),
[`openrtmp.rs`](https://github.com/NOALBS/nginx-obs-automatic-low-bitrate-switching/blob/v2/src/stream_servers/openrtmp.rs),
[`sls.rs`](https://github.com/NOALBS/nginx-obs-automatic-low-bitrate-switching/blob/v2/src/stream_servers/sls.rs),
and
[`openirl.rs`](https://github.com/NOALBS/nginx-obs-automatic-low-bitrate-switching/blob/v2/src/stream_servers/openirl.rs).
Upstream is MIT; preserve notices and verify dependency policy. Pin exact commits for validation.
Check for an existing upstream issue/PR before opening another.

The server already provides `GET /stats?key=<stats_key>` (default `stats.v1`), and explicit
`&slsstats` / `&openirlstats` formats. Use native stats for the new integration. No separate
NOALBS-only HTTP route or server process is required unless contract testing establishes a need.
Older NOALBS/SLS clients that require the original path-based URLs can use the explicitly opt-in
`compatibility.legacy_stats_mode` (`legacy_sls_1_5` serves `/stats/{player_id}` and `?legacy=1`,
also with the publisher key or stored alias while connected; `legacy_sls_1_0` serves
`/stats/{publisher_id}` with stored aliases). Those routes are unauthenticated compatibility
endpoints, default disabled, and are documented in [`API.md`](API.md) and
[`STATISTICS.md`](STATISTICS.md).

| Native field                                                                               | Consumer meaning                                                                |
| ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------- |
| schema                                                                                     | require supported `stats.v1`; reject incompatible schemas safely                |
| publisher_connected, state                                                                 | session availability; an HTTP 200 alone does not mean live                      |
| bitrate_kbps                                                                               | current media bitrate in decimal kbit/s, not lifetime throughput                |
| throughput_kbps                                                                            | diagnostic average, never substitute silently for current bitrate               |
| rtt_ms                                                                                     | optional RTT; distinguish internal loopback from meaningful network RTT         |
| latency_ms, buffer_ms, pkt_loss_total, pkt_rcv_drop_total, pkt_dropped_total, player_drops | optional diagnostics, with documented units                                     |
| SRTLA link statistics                                                                      | optional diagnostics; only measured values, no fabricated RTT or unique bitrate |

Inspect actual live/offline responses and generated schema before finalizing the adapter. Document
missing versus null versus measured zero; permit additional fields for forwards compatibility. Audit
compatibility serializers for required numeric fields (notably OpenIRL buffer and SLS RTT), integer
ranges and missing-value handling. Do not change their contracts silently. Determine whether native
bonded RTT represents the external path or only the internal SRT socket; if no trustworthy network
RTT exists, omit it from switching decisions. Use measured link estimates only with explicit
provenance and freshness. Link unique bitrate/share improvements are separate D-12 work.

## 2. Implement the native NOALBS stream server

Proposed upstream type name: `SlsSrtla` (confirm naming with upstream). Proposed configuration, not
usable until a NOALBS build includes the adapter:

```json
{
  "streamServer": {
    "type": "SlsSrtla",
    "statsUrl": "https://relay.example/stats?key=sts_REPLACE_ME"
  },
  "name": "sls-srtla",
  "priority": 0,
  "enabled": true
}
```

- [ ] Create an independent `src/stream_servers/sls_srtla.rs` in the NOALBS repository, not here;
      register the module/re-export and the typetag implementations of `SwitchLogic`,
      `StreamServersCommands` and `Bsl`.
- [ ] Use typed serde models, optional measured values, checked finite numeric conversions, a
      bounded HTTP timeout and the existing shared HTTP-client policy. Handle HTTP errors and
      malformed or unsupported payloads without panic.
- [ ] Apply existing `Triggers` semantics (offline and RTT-offline before low and RTT-low);
      distinguish disconnected, startup/no sample, connected without media and valid live rates.
      Confirm thresholds and zero/unknown behavior against upstream switcher conventions. A
      persistent zero/no media must not leave the scene live forever. Do not reimplement global
      retry, hysteresis, dependency or scene selection in the adapter.
- [ ] Implement bitrate and source-info commands from measured native values; omit unknown values
      rather than inventing video metadata or RTT.
- [ ] Never log the full URL, response body containing secrets, or reqwest errors with embedded
      credentials. Redact query/fragment/userinfo. Use scoped stats keys, TLS outside trusted local
      networks and existing secure defaults; do not require admin keys or disable authentication.
- [ ] Add config deserialization and round-trip tests, public usage docs and changelog updates where
      upstream requires them. Test unknown schema, malformed JSON, 404/429/5xx, timeout, missing and
      zero bitrate, exact thresholds, null RTT, valid direct and bonded responses, and reconnect.

## 3. Real interoperability and CI

- [ ] Build sls-srtla and the pinned real NOALBS binary from source or verified releases. Provision
      two isolated streams and separate stats keys.
- [ ] Run real SRT media via FFmpeg and real SRTLA media via pinned `srtla_send` with at least two
      links. Verify a player receives media.
- [ ] With controlled bitrate changes above and below configured thresholds, observe actual NOALBS
      decisions and recovery using the real switcher and an OBS WebSocket test peer. Test one actual
      OBS instance where practical; label mock-peer and real-OBS evidence separately.
- [ ] Exercise startup, normal, low, offline, recovery, loss/RTT where valid, one-link loss,
      all-links loss, publisher reconnect/takeover, wrong/rotated key, server restart and
      simultaneous independent streams.
- [ ] Assert expected transitions with bounded deadlines accounting for the configured server
      bitrate window and NOALBS retry/recovery settings. Check that stale stats cannot report live
      after disconnect; verify link flap alone does not force offline when sufficient media
      survives.
- [ ] Also run the unmodified upstream SLS and OpenIRL adapters against their explicit compatibility
      formats, including offline and invalid keys. Fix demonstrated contract issues with regression
      tests.
- [ ] Add a reproducible script and dedicated CI job (proposed `scripts/noalbs-interop.sh`,
      `.github/workflows/noalbs-interop.yml`). Use temporary config/DB, dynamic ports, cleanup
      traps, bounded runtime, pinned versions, redacted logs and nonzero exit on failed assertions.
      No external accounts or private credentials needed. Keep real OBS GUI validation separate if
      CI cannot run it.
- [ ] Verify native and fallback behavior on Linux first; document supported NOALBS versions and
      additional platform results if tested.

## 4. Upstream submission and release

- [ ] Submit the native adapter as a separate PR to upstream NOALBS (no changes to its unrelated
      server types). Include contract, examples, tests and actual run evidence. Upstream
      merge/release is maintainer-controlled.
- [ ] In this repository, land any necessary stats fixes, CI and documentation. Link the upstream PR
      and pin the tested revision; until accepted, describe native support as available only in the
      tested fork/branch if one exists.
- [ ] Retain the SLS/OpenIRL formats as documented fallbacks. Existing released NOALBS versions must
      not be described as supporting the new type.
- [ ] Mark D-4 complete only with actual binary test evidence and clear upstream availability
      status. Native support in an official release is a separate milestone; record the version when
      released.

## Non-goals

No cluster control API, cross-server forwarding, bundled NOALBS/OBS, legacy panel endpoints,
additional streaming protocols or mandatory external service. No speculative libsrt patch to satisfy
NOALBS.

## Reproducible evidence

For every test record sls-srtla and NOALBS commit/version, build/platform, sender version,
configuration (redacted), bitrate window, thresholds, observed transitions with timestamps, player
delivery and pass/fail. Unexecuted scenarios stay open.
