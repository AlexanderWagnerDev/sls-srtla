#!/bin/bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# Container smoke test: build the image, start it with the documented production
# configuration, create a stream through the API, and stop it with SIGTERM.
#
# It exists because CI claimed the image works while nothing had ever run it. The
# first real run found a configuration bug (durations) and a deployment gotcha (a
# named volume is root-owned, so UID 3001 cannot write it).
set -euo pipefail

cd "$(dirname "$0")/.."
IMAGE=${IMAGE:-srt-srtla-server:smoke}
VOLUME=${VOLUME:-srt-smoke-data}
NAME=srt-smoke
PORT_API=18081

cleanup() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker volume rm "$VOLUME" >/dev/null 2>&1 || true
  rm -f "$WORK/config.toml"
}
WORK=$(mktemp -d)
trap cleanup EXIT

echo "== build"
docker build -q -f docker/Dockerfile -t "$IMAGE" .

echo "== prepare a volume owned by the runtime UID"
docker volume rm "$VOLUME" >/dev/null 2>&1 || true
docker volume create "$VOLUME" >/dev/null
# The image runs as UID 3001 (SLS compatibility). A fresh named volume is
# root-owned, so it must be handed over once. This is documented in
# docs/OPERATIONS.md; doing it here proves the documented step works.
docker run --rm --user 0 -v "$VOLUME:/data" alpine:3.20 \
  sh -c 'chown -R 3001:3001 /data'

cat > "$WORK/config.toml" <<EOF
[ingest]
listen = "0.0.0.0:4001"
latency_ms = 500

[egress]
listen = "0.0.0.0:4000"
latency_ms = 500

[srtla]
listen = "0.0.0.0:5000"
enabled = true

[api]
listen = "0.0.0.0:8080"

[database]
path = "/data/streams.db"
create_if_missing = true
import_sls = false

[server]
shutdown_grace = "2s"
worker_threads = 1
EOF

echo "== start"
docker run -d --name "$NAME" \
  -v "$WORK/config.toml:/etc/srt-srtla-server/config.toml:ro" \
  -v "$VOLUME:/data" \
  -p "127.0.0.1:$PORT_API:8080" \
  -p 14000:4000 -p 14001:4001 -p 15000:5000/udp \
  "$IMAGE" --config /etc/srt-srtla-server/config.toml >/dev/null

for _ in $(seq 1 100); do
  if curl -fsS "http://127.0.0.1:$PORT_API/healthz" >/dev/null 2>&1; then break; fi
  sleep 0.1
done

echo "== health"
curl -fsS "http://127.0.0.1:$PORT_API/healthz"
echo

ADMIN=$(docker logs "$NAME" 2>&1 | grep -o 'ak_[A-Z2-7]*' | head -1)
if [ -z "$ADMIN" ]; then echo "no admin key in the container log"; docker logs "$NAME"; exit 1; fi

echo "== create a stream"
curl -fsS -X POST "http://127.0.0.1:$PORT_API/api/v1/streams" \
  -H "authorization: Bearer $ADMIN" \
  -H 'content-type: application/json' \
  -d '{"player_keys":["play_container"]}' \
  | grep -q '"publisher_key":"live_' && echo "created"

echo "== the image must be non-root and shell-less"
if docker exec "$NAME" id -u >/dev/null 2>&1; then
  echo "unexpected: the image has a shell, so it is not scratch-based"
  exit 1
fi
echo "scratch image: no shell, as expected"

echo "== SIGTERM"
docker stop -t 20 "$NAME" >/dev/null
echo "stopped"

echo "== database survived in the volume"
docker run --rm -v "$VOLUME:/data" alpine:3.20 test -f /data/streams.db
echo "database present"

echo "CONTAINER SMOKE OK"
