#!/bin/sh
# Cross-compiles mydesk.exe on Linux inside a throwaway Docker container (MinGW
# toolchain, nothing is installed on the host) and puts it into dist/mydesk.exe.
#   deploy/build-windows.sh
# Settings come from the environment or deploy/local.env (see deploy/local.env.example):
#   MYDESK_DEFAULT_SERVER, MYDESK_UPDATE_URL  compiled into the exe; without them the exe
#                                             has no built-in server and no updates;
#   MYDESK_SIGN_PFX, MYDESK_SIGN_PASSWORD_FILE  sign the exe with osslsigncode
#                                             (RFC 3161 timestamp: MYDESK_SIGN_TIMESTAMP_URL).
set -eu
cd "$(dirname "$0")/.."
. deploy/load-env.sh

[ -n "${MYDESK_DEFAULT_SERVER:-}" ] ||
  echo "WARNING: MYDESK_DEFAULT_SERVER is not set: the exe has no built-in server" >&2
[ -n "${MYDESK_UPDATE_URL:-}" ] ||
  echo "WARNING: MYDESK_UPDATE_URL is not set: the exe never checks for updates" >&2

mkdir -p dist .build-windows
docker run --rm \
  -v "$PWD":/src:ro -v "$PWD/.build-windows":/out -w /src \
  -e MYDESK_DEFAULT_SERVER="${MYDESK_DEFAULT_SERVER:-}" \
  -e MYDESK_UPDATE_URL="${MYDESK_UPDATE_URL:-}" \
  rust:1-bookworm sh -c '
set -e
apt-get update -qq >/dev/null && apt-get install -y -qq gcc-mingw-w64-x86-64 >/dev/null
rustup target add x86_64-pc-windows-gnu >/dev/null 2>&1
[ -n "$MYDESK_DEFAULT_SERVER" ] || unset MYDESK_DEFAULT_SERVER
[ -n "$MYDESK_UPDATE_URL" ] || unset MYDESK_UPDATE_URL
CARGO_TARGET_DIR=/out/target CARGO_HOME=/out/cargo \
  cargo build --release -p mydesk --target x86_64-pc-windows-gnu
chown -R '"$(id -u):$(id -g)"' /out'
cp .build-windows/target/x86_64-pc-windows-gnu/release/mydesk.exe dist/mydesk.exe

if [ -n "${MYDESK_SIGN_PFX:-}" ]; then
  : "${MYDESK_SIGN_PASSWORD_FILE:?MYDESK_SIGN_PASSWORD_FILE must name the file with the PFX password}"
  [ -f "$MYDESK_SIGN_PFX" ] || { echo "$MYDESK_SIGN_PFX not found" >&2; exit 1; }
  [ -f "$MYDESK_SIGN_PASSWORD_FILE" ] || { echo "$MYDESK_SIGN_PASSWORD_FILE not found" >&2; exit 1; }
  # The password is read from a file, never passed on a command line.
  docker run --rm \
    -v "$PWD/dist":/dist \
    -v "$(realpath "$MYDESK_SIGN_PFX")":/sign/cert.pfx:ro \
    -v "$(realpath "$MYDESK_SIGN_PASSWORD_FILE")":/sign/password:ro \
    -e TS="${MYDESK_SIGN_TIMESTAMP_URL:-http://timestamp.digicert.com}" \
    debian:bookworm-slim sh -c '
set -e
apt-get update -qq >/dev/null && apt-get install -y -qq osslsigncode ca-certificates >/dev/null
osslsigncode sign -pkcs12 /sign/cert.pfx -readpass /sign/password -h sha256 \
  -n MyDesk -i https://github.com/Atmden/mydesk -ts "$TS" \
  -in /dist/mydesk.exe -out /dist/mydesk.signed.exe
osslsigncode verify -in /dist/mydesk.signed.exe || { rm -f /dist/mydesk.signed.exe; exit 1; }
mv /dist/mydesk.signed.exe /dist/mydesk.exe
chown '"$(id -u):$(id -g)"' /dist/mydesk.exe'
  echo "signed dist/mydesk.exe"
else
  echo "WARNING: mydesk.exe is not signed (MYDESK_SIGN_PFX is not set)" >&2
fi
ls -la dist/mydesk.exe
