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

has_route() {
  local route=$1
  python3 - "$route" <<'PY'
import re, sys
text = open("crates/server/src/api.rs", encoding="utf-8").read()
route = sys.argv[1]
sys.exit(0 if re.search(r'\.route\(\s*"' + re.escape(route) + r'"\s*,', text) else 1)
PY
}

echo "== documented routes exist in the router"
for route in /healthz /readyz /metrics /stats /stats/{*publisher} \
             /api/v1/streams /api/v1/sessions /api/v1/stats \
             /api/v1/api-keys /api/v1/webhooks /api/v1/server \
             /api/v1/publisher-aliases \
             /api/v1/streams/{id}/publisher-aliases \
             /api/v1/streams/{id}/publisher-aliases/{alias_id} \
             /api/v1/streams/{id}/players/{player}/rotate-stats-key \
             /api/v1/streams/{id}/rotate-stats-key; do
  check "route $route" has_route "$route"
done

echo
echo "== documented config keys exist in their schema struct"
has_struct_key() {
  local struct=$1
  local key=$2
  python3 - "$struct" "$key" <<'PY'
import re, sys
text = open("crates/server/src/config.rs", encoding="utf-8").read()
struct, key = sys.argv[1], sys.argv[2]
m = re.search(r"pub struct " + re.escape(struct) + r"\s*\{(.*?)\n\}", text, re.S)
sys.exit(0 if m and re.search(r"\bpub\s+" + re.escape(key) + r"\s*:", m.group(1)) else 1)
PY
}

check_struct_keys() {
  local struct=$1
  shift
  local key
  for key in "$@"; do
    check "key $struct.$key" has_struct_key "$struct" "$key"
  done
}

check_struct_keys IngestConfig listen backlog latency_ms max_latency_ms \
  peer_latency_ms loss_max_ttl loss_report_max_ms payload_size max_bitrate_kbps \
  allow_unencrypted passphrase peer_idle_timeout_ms max_streams
check_struct_keys EgressConfig listen backlog latency_ms min_latency_ms \
  max_latency_ms max_players_per_stream max_players_total \
  max_sessions_per_player_key \
  slow_player_drop_ratio slow_player_window
check_struct_keys SrtlaConfig enabled listen receiver internal_port log_links
check_struct_keys SrtlaReceiverConfig max_links_per_group max_groups \
  max_groups_per_source link_timeout \
  group_timeout reg_burst reg_per_sec max_rate_sources ack_throttle nak_hold
check_struct_keys ApiConfig listen rate_limit rate_limit_stats \
  trust_forwarded_for player_key_as_stats_key max_body_bytes max_connections \
  idle_timeout request_timeout
check_struct_keys AuthConfig ban_after_wrong_keys ban_window ban_duration \
  long_key_length remember_network
check_struct_keys DatabaseConfig path create_if_missing import_sls \
  backup_before_import access_log_retention_days admin_key_file
check_struct_keys ServerConfig shutdown_grace worker_threads control_threads \
  publisher_exit_delay idle_streams_timeout webhook_queue
check_struct_keys LimitsConfig max_bitrate_kbps bitrate_window bitrate_action
check_struct_keys PrivacyConfig ip_addresses keys
check_struct_keys CompatibilityConfig legacy_publisher_aliases legacy_stats_mode

# limits.takeover was removed: the policy is per stream, set through the API.
check "removed key limits.takeover has no table row" \
  bash -c "! grep -qE '^\| \`takeover\`' docs/CONFIGURATION.md"

# Keys that were removed must not be documented as if they still worked. A note
# that explains the removal is fine; a table row is not.
for gone in max_pending_per_ip max_datagram ack_batch track_duplicates; do
  check "removed key srtla.$gone has no table row" \
    bash -c "! grep -qE '^\| \`$gone\`' docs/CONFIGURATION.md"
done

echo
echo "== the example configuration parses and matches the schema"
example_config_ok() {
  python3 - <<'PY'
import re, sys, tomllib
text = open("crates/server/src/config.rs", encoding="utf-8").read()
structs = {}
for m in re.finditer(r"pub struct (\w+)\s*\{(.*?)\n\}", text, re.S):
    structs[m.group(1)] = set(re.findall(r"\bpub\s+([a-z_][a-z0-9_]*)\s*:", m.group(2)))
with open("examples/config/production.toml", "rb") as f:
    cfg = tomllib.load(f)
top = {
    "ingest": "IngestConfig",
    "egress": "EgressConfig",
    "srtla": "SrtlaConfig",
    "api": "ApiConfig",
    "database": "DatabaseConfig",
    "server": "ServerConfig",
    "limits": "LimitsConfig",
    "auth": "AuthConfig",
    "privacy": "PrivacyConfig",
    "compatibility": "CompatibilityConfig",
}
errors = []
def walk(table, struct, path):
    allowed = structs.get(struct)
    if allowed is None:
        errors.append(f"{path}: no struct {struct}")
        return
    for key, value in table.items():
        full = f"{path}.{key}" if path else key
        if key not in allowed:
            errors.append(f"{full}: unknown key for {struct}")
        elif key == "receiver" and struct == "SrtlaConfig":
            if not isinstance(value, dict):
                errors.append(f"{full}: must be a table")
            else:
                walk(value, "SrtlaReceiverConfig", full)
        elif isinstance(value, dict):
            errors.append(f"{full}: unexpected table")
for key, value in cfg.items():
    if key not in top:
        errors.append(f"{key}: unknown top-level key")
    elif not isinstance(value, dict):
        errors.append(f"{key}: must be a table")
    else:
        walk(value, top[key], key)
if errors:
    print("\n".join(errors), file=sys.stderr)
    sys.exit(1)
PY
}
check "examples/config/production.toml" example_config_ok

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
stream_fields=$(doc_fields '/^## `stats.v1`/,/^### `links\[\]`/p')
check "STATISTICS.md lists StreamStats fields" test -n "$stream_fields"
for field in $stream_fields; do
  check "StreamStats.$field" grep -qE "pub $field:" <<<"$stream_body"
done
link_body=$(struct_body LinkStats)
link_fields=$(doc_fields '/^### `links\[\]`/,/^### Health/p')
check "STATISTICS.md lists LinkStats fields" test -n "$link_fields"
for field in $link_fields; do
  check "LinkStats.$field" grep -qE "pub $field:" <<<"$link_body"
done

echo
if [[ "$fail" -ne 0 ]]; then
  echo "docs-check: $fail claim(s) do not match the code"
  exit 1
fi
echo "docs-check: every checked claim matches the code"
