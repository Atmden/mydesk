#!/bin/sh
# Deploys mydesk-server to a Docker host over SSH without building on it: the image is
# built locally, streamed with `docker save | docker load`, and started from
# /opt/mydesk/docker-compose.yml. Then a full session is checked through the server.
#   deploy/deploy-server.sh [<ssh-host> <public-host>]
# Defaults: MYDESK_SSH_HOST and MYDESK_PUBLIC_HOST from deploy/local.env. Relay limits:
# MYDESK_RELAY_MAX_MINUTES (60), MYDESK_RELAY_RATE_KBIT (4000), MYDESK_RELAY_PER_ID (3),
# 0 disables a limit. IDs without limits: /opt/mydesk/unlimited_ids.txt on the host.
set -eu

cd "$(dirname "$0")/.."
. deploy/load-env.sh
USAGE="usage: deploy/deploy-server.sh <ssh-host> <public-host> (or MYDESK_SSH_HOST and MYDESK_PUBLIC_HOST in deploy/local.env)"
HOST=${1:-${MYDESK_SSH_HOST:-}}
PUBLIC=${2:-${MYDESK_PUBLIC_HOST:-}}
[ -n "$HOST" ] && [ -n "$PUBLIC" ] || { echo "$USAGE" >&2; exit 1; }
MAX_MINUTES=${MYDESK_RELAY_MAX_MINUTES:-60}
RATE_KBIT=${MYDESK_RELAY_RATE_KBIT:-4000}
PER_ID=${MYDESK_RELAY_PER_ID:-3}
for n in "$MAX_MINUTES" "$RATE_KBIT" "$PER_ID"; do
  case "$n" in ''|*[!0-9]*) echo "relay limits must be numbers: $n" >&2; exit 1 ;; esac
done
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

docker build -f deploy/Dockerfile -t "mydesk-server:$VERSION" -t mydesk-server:latest .
docker save "mydesk-server:$VERSION" mydesk-server:latest | gzip -1 |
  ssh -o BatchMode=yes "$HOST" 'sh -c "gunzip | docker load"'
# The remote login shell may not be POSIX (fish): run everything through `sh -s`.
ssh -o BatchMode=yes "$HOST" "sh -s '$VERSION' '$MAX_MINUTES' '$RATE_KBIT' '$PER_ID'" <<'REMOTE'
set -eu
mkdir -p /opt/mydesk
# IDs exempt from the relay limits, one per line; edited on the host, never overwritten.
[ -f /opt/mydesk/unlimited_ids.txt ] ||
  printf '# MyDesk IDs without relay limits, one per line (# starts a comment)\n' \
    > /opt/mydesk/unlimited_ids.txt
chmod 644 /opt/mydesk/unlimited_ids.txt
cat > /opt/mydesk/docker-compose.yml <<YML
# MyDesk rendezvous + relay server. Image is built elsewhere and loaded with docker load.
services:
  mydesk-server:
    image: mydesk-server:$1
    container_name: mydesk-server
    restart: unless-stopped
    ports:
      - "21116:21116"   # rendezvous: ID registration and signalling
      - "21117:21117"   # relay
    environment:
      RUST_LOG: info
      MYDESK_RELAY_MAX_MINUTES: "$2"
      MYDESK_RELAY_RATE_KBIT: "$3"
      MYDESK_RELAY_PER_ID: "$4"
      MYDESK_UNLIMITED_FILE: /etc/mydesk/unlimited_ids.txt
    volumes:
      - mydesk-data:/data
      # The directory, not the file: edits that replace the file stay visible.
      - /opt/mydesk:/etc/mydesk:ro
    mem_limit: 256m
    logging:
      driver: json-file
      options: { max-size: "10m", max-file: "3" }
volumes:
  mydesk-data:
YML
cd /opt/mydesk && docker compose up -d
docker image prune -f >/dev/null
REMOTE
cargo run -q -p mydesk-core --example check_server -- "$PUBLIC"
