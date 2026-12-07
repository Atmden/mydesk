#!/bin/sh
# Publishes the landing page (site/) together with dist/mydesk.exe to a host running
# nginx with deploy/nginx/mydesk-site.conf.example. Version, size, date and SHA-256 of
# the exe are filled into the page. The upload replaces /var/www/mydesk-site atomically.
#   deploy/build-windows.sh && deploy/deploy-site.sh [<ssh-host>]
# The host defaults to MYDESK_SSH_HOST from deploy/local.env; MYDESK_UPDATE_URL must be
# compiled into the exe, MYDESK_SITE_SERVER is shown in the footer.
# Running clients check latest.json and offer the update when its version is higher than
# theirs, so raise `version` in Cargo.toml for every release.
set -eu

cd "$(dirname "$0")/.."
. deploy/load-env.sh
HOST=${1:-${MYDESK_SSH_HOST:-}}
[ -n "$HOST" ] || { echo "usage: deploy/deploy-site.sh <ssh-host> (or MYDESK_SSH_HOST in deploy/local.env)" >&2; exit 1; }
EXE=dist/mydesk.exe
[ -f "$EXE" ] || { echo "$EXE not found: run deploy/build-windows.sh first" >&2; exit 1; }
# Without the update address compiled in, installed clients would never update again.
[ -n "${MYDESK_UPDATE_URL:-}" ] || { echo "MYDESK_UPDATE_URL is not set (deploy/local.env)" >&2; exit 1; }
if ! grep -aqF "$MYDESK_UPDATE_URL" "$EXE"; then
  echo "$EXE is built without the update address $MYDESK_UPDATE_URL: rebuild it" >&2
  echo "with deploy/build-windows.sh and the same deploy/local.env" >&2
  exit 1
fi

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
SHA256=$(sha256sum "$EXE" | cut -d' ' -f1)
BYTES=$(stat -c %s "$EXE")
SIZE=$(awk -v b="$BYTES" 'BEGIN { printf "%.1f МБ", b / 1048576 }')
DATE=$(date +%d.%m.%Y)

# Installed clients update only to a higher version: a different exe under the
# published version would never reach them.
PUBLISHED=$(ssh -o BatchMode=yes "$HOST" cat /var/www/mydesk-site/download/latest.json 2>/dev/null || true)
PUB_VERSION=$(printf '%s' "$PUBLISHED" | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')
PUB_SHA256=$(printf '%s' "$PUBLISHED" | sed -n 's/.*"sha256":"\([^"]*\)".*/\1/p')
if [ "$PUB_VERSION" = "$VERSION" ] && [ "$PUB_SHA256" != "$SHA256" ] && [ -z "${MYDESK_FORCE:-}" ]; then
  echo "version $VERSION is already published with another exe: raise version in Cargo.toml" >&2
  echo "(clients do not update to the same version) or set MYDESK_FORCE=1" >&2
  exit 1
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
cp -r site/. "$STAGE/"
mkdir -p "$STAGE/download"
cp "$EXE" "$STAGE/download/mydesk.exe"
sed -i -e "s/{{VERSION}}/$VERSION/g" -e "s/{{SHA256}}/$SHA256/g" \
  -e "s/{{SIZE}}/$SIZE/g" -e "s/{{DATE}}/$DATE/g" "$STAGE/index.html"
SERVER=$(printf '%s' "${MYDESK_SITE_SERVER:-}" | tr -cd 'A-Za-z0-9.:-')
if [ -n "$SERVER" ]; then
  sed -i "s/{{SERVER}}/$SERVER/g" "$STAGE/index.html"
else
  sed -i '/{{SERVER}}/d' "$STAGE/index.html"
fi
printf '{"version":"%s","sha256":"%s","size":%s,"date":"%s","url":"/download/mydesk.exe"}\n' \
  "$VERSION" "$SHA256" "$BYTES" "$DATE" > "$STAGE/download/latest.json"

tar -C "$STAGE" -czf - . | ssh -o BatchMode=yes "$HOST" 'sh -c "
set -e
sudo -n rm -rf /var/www/mydesk-site.new && sudo -n mkdir -p /var/www/mydesk-site.new
sudo -n tar -xzf - -C /var/www/mydesk-site.new --no-same-owner
sudo -n chmod -R a+rX /var/www/mydesk-site.new
[ -d /var/www/mydesk-site ] && sudo -n mv /var/www/mydesk-site /var/www/mydesk-site.old
sudo -n mv /var/www/mydesk-site.new /var/www/mydesk-site
sudo -n rm -rf /var/www/mydesk-site.old
"'
echo "published MyDesk $VERSION ($SIZE, sha256 $SHA256)"
