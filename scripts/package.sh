#!/bin/sh
# Packs one binary for a release: package.sh <binary> <target> <out folder>
set -eu
binary=$1 target=$2 out=$3
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
cp "$binary" "$staging/ctxra"
chmod 755 "$staging/ctxra"
cp "$(dirname "$0")/../LICENSE" "$staging/"
mkdir -p "$out"
COPYFILE_DISABLE=1 tar -czf "$out/ctxra-$target.tar.gz" -C "$staging" ctxra LICENSE
cd "$out"
if command -v sha256sum >/dev/null; then sha256sum "ctxra-$target.tar.gz"; else shasum -a 256 "ctxra-$target.tar.gz"; fi > "ctxra-$target.tar.gz.sha256"
