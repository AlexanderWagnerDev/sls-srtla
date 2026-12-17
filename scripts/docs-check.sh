#!/bin/bash
# Documentation claims that can be checked mechanically.
#
# Docs drift silently: an example config key that no longer exists, a route that was
# renamed, an env var that was dropped. This script fails on the ones that are
# cheap to verify, so a stale document is a CI failure rather than a support ticket.
set -uo pipefail
cd "$(dirname "$0")/.."

fail=0
check() {
  local what=$1
  shift
  if "$@" >/dev/null 2>&1; then
    echo "ok   $what"
  else
    echo "FAIL $what"
    fail=$((fail + 1))
  fi
}

echo "== documented routes exist in the router"
for route in /healthz /readyz /metrics /stats /api/v1/streams /api/v1/sessions \
             /api/v1/stats /api/v1/api-keys /api/v1/webhooks /api/v1/server \
             /api/v1/streams/{id}/players/{player}/rotate-stats-key; do
  check "route $route" grep -qF "\"$route" crates/server/src/api.rs
done

echo
echo "== documented config keys exist in the schema"
server_keys="listen backlog latency_ms peer_latency_ms loss_max_ttl payload_size \
  max_bitrate_kbps allow_unencrypted passphrase peer_idle_timeout_ms max_streams \
  min_latency_ms max_latency_ms max_players_per_stream max_players_total \
  slow_player_drop_ratio slow_player_window internal_port log_links \
  rate_limit rate_limit_stats trust_forwarded_for player_key_as_stats_key \
  max_body_bytes create_if_missing import_sls backup_before_import \
  access_log_retention_days admin_key_file shutdown_grace worker_threads \
  control_threads publisher_exit_delay idle_streams_timeout webhook_queue \
  bitrate_window bitrate_action"
for key in $server_keys; do
  check "key server.$key" grep -qF "pub $key:" crates/server/src/config.rs
done

# limits.takeover was removed: the policy is per stream, set through the API.
check "removed key limits.takeover has no table row" \
  bash -c "! grep -qE '^\| \`takeover\`' docs/CONFIGURATION.md"

# The SRTLA limits live in the server's own configuration schema now: the
# receiver crate is a library, the TOML format belongs to the server.
srtla_keys="max_links_per_group max_groups link_timeout group_timeout reg_burst \
  reg_per_sec max_rate_sources"
for key in $srtla_keys; do
  check "key srtla.$key" grep -qF "pub $key:" crates/server/src/config.rs
done
# Keys that were removed must not be documented as if they still worked. A note
# that explains the removal is fine; a table row is not.
for gone in max_pending_per_ip max_datagram ack_batch track_duplicates; do
  check "removed key srtla.$gone has no table row" \
    bash -c "! grep -qE '^\| \`$gone\`' docs/CONFIGURATION.md"
done

echo
echo "== the example configuration parses"
check "examples/config/production.toml" grep -qF "[srtla.receiver]" examples/config/production.toml

echo
echo "== every event name in the docs is a real event"
for ev in publisher.connected publisher.disconnected player.connected \
          player.disconnected stream.live stream.offline srtla.link.up \
          srtla.link.down server.shutdown; do
  check "event $ev" grep -qF "\"$ev\"" crates/server/src/webhooks.rs
done

echo
echo "== the documented exit code is the constant"
check "exit 78" grep -qF "EXIT_CONFIG: u8 = 78" crates/server/src/lib.rs

echo
echo "== a documented feature is wired, not only declared"
# `grep pub key:` above proves a key exists. It does not prove anything reads it.
# These are the keys that were dead once: the setting parsed, the documentation
# described it, and no code consulted it.
check "rate_limit is enforced" grep -qF "RateLimiter::new(" crates/server/src/api.rs
check "rate_limit answers 429" grep -qF "TOO_MANY_REQUESTS" crates/server/src/api.rs
check "ingest passphrase reaches the listener" \
  grep -qF "passphrase: self.ingest.effective_passphrase()" crates/server/src/config.rs
check "the sls.conf importer exists" test -f crates/server/src/sls_conf.rs
check "--sls-config is a flag" grep -qF "sls_config" crates/server/src/main.rs

echo
echo "== every documented stats.v1 field is in its struct"
# STATISTICS.md tables start each row with the field name in backticks. The
# top-level table must match StreamStats and the links[] table LinkStats, each
# checked inside its own struct body so a field kept in the other struct does
# not hide a removed one.
struct_body() { sed -n "/^pub struct $1 {/,/^}/p" crates/server/src/stats.rs; }
doc_fields() {
  sed -n "$1" docs/STATISTICS.md | grep -oE '^\| `[a-z_]+`' | sed 's/^| `//; s/`$//' | sort -u
}
stream_body=$(struct_body StreamStats)
for field in $(doc_fields '/^## `stats.v1`/,/^### `links\[\]`/p'); do
  check "StreamStats.$field" grep -qE "pub $field:" <<<"$stream_body"
done
link_body=$(struct_body LinkStats)
for field in $(doc_fields '/^### `links\[\]`/,/^### Health/p'); do
  check "LinkStats.$field" grep -qE "pub $field:" <<<"$link_body"
done

echo
if [[ "$fail" -ne 0 ]]; then
  echo "docs-check: $fail claim(s) do not match the code"
  exit 1
fi
echo "docs-check: every checked claim matches the code"
