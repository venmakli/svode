#!/bin/sh
# Svode standalone installer for the current user, from a local archive made
# by scripts/standalone-archive.mjs. Installs the runtime into ~/.svode and
# adds ~/.svode/bin to PATH; with Svode Desktop installed its runtime stays
# active. Running it again with a newer archive updates the runtime.
#
#   sh install.sh <svode-<version>-<target>.tar.gz>
#   sh install.sh --delivered <svode-<version>-<target>.tar.gz> <expected SHA-256>
#   sh install.sh --uninstall
set -eu

usage() {
  echo "usage: sh install.sh <svode archive .tar.gz> | --delivered <archive .tar.gz> <expected SHA-256> | --delivered-stdin <expected SHA-256> <consent digest> | --uninstall" >&2
  exit 2
}

invalid_digest() {
  echo "The expected SHA-256 must contain 64 hexadecimal digits." >&2
  exit 2
}

expected=
consent=
streamed=no
case "${1-}" in
  --uninstall)
    [ "$#" -eq 1 ] || usage
    # The installation code of the active runtime, or of the standalone
    # runtime a removed desktop app left behind.
    for installer in "$HOME/.svode/current/bin/svode-launcher" \
      "$HOME/.svode/standalone/bin/svode-launcher"; do
      if [ -x "$installer" ]; then
        exec "$installer" uninstall
      fi
    done
    echo "No standalone Svode runtime is installed." >&2
    exit 1
    ;;
  --delivered)
    [ "$#" -eq 3 ] || usage
    archive=$2
    expected=$3
    ;;
  --delivered-stdin)
    [ "$#" -eq 3 ] || usage
    streamed=yes
    archive=stdin
    expected=$2
    consent=$3
    [ "${#consent}" -eq 64 ] || invalid_digest
    case "$consent" in
      *[!0123456789abcdef]*) invalid_digest ;;
    esac
    ;;
  *)
    [ "$#" -eq 1 ] || usage
    archive=$1
    ;;
esac

if [ "$streamed" = yes ] || [ "${1-}" = --delivered ]; then
  [ "${#expected}" -eq 64 ] || invalid_digest
  case "$expected" in
    *[!0123456789abcdefABCDEF]*) invalid_digest ;;
  esac
  expected=$(printf '%s' "$expected" | tr 'ABCDEF' 'abcdef')
fi
[ "$streamed" = yes ] || [ -f "$archive" ] || usage
workdir=$(mktemp -d "${TMPDIR:-/tmp}/svode-install.XXXXXX")
trap 'rm -rf "$workdir"' EXIT

input=$archive
if [ -n "$expected" ]; then
  # Verify a private copy so changing the delivered file cannot change what tar reads.
  input=$workdir/archive.tar.gz
  if [ "$streamed" = yes ]; then
    cat > "$input"
  else
    cat < "$archive" > "$input"
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    checksum=$(sha256sum < "$input")
  elif command -v shasum >/dev/null 2>&1; then
    checksum=$(shasum -a 256 < "$input")
  else
    echo "SHA-256 verification requires sha256sum or shasum." >&2
    exit 1
  fi
  if [ "${checksum%% *}" != "$expected" ]; then
    echo "SHA-256 mismatch for $archive." >&2
    exit 1
  fi
fi

unpacked=$workdir/unpacked
mkdir "$unpacked"
tar -xzf "$input" -C "$unpacked"
for root in "$unpacked"/svode-*; do
  if [ -x "$root/bin/svode-launcher" ]; then
    if [ -n "$consent" ]; then
      "$root/bin/svode-launcher" install --delivered --consent "$consent"
    elif [ -n "$expected" ]; then
      "$root/bin/svode-launcher" install --delivered
    else
      "$root/bin/svode-launcher" install
    fi
    exit
  fi
done
echo "$archive is not a Svode runtime archive." >&2
exit 1
