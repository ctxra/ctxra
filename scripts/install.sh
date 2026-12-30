#!/bin/sh
# Installs the ctxra binary:
#   curl -fsSL https://raw.githubusercontent.com/ctxra/ctxra/main/scripts/install.sh | sh
#
# CTXRA_VERSION       version to install, such as 0.1.0 (default: latest)
# CTXRA_INSTALL_DIR   where to put it (default: ~/.local/bin)
# CTXRA_DOWNLOAD_URL  folder to download from instead of GitHub (a mirror, or a test)
set -eu

fail() {
  echo "ctxra: $1" >&2
  exit 1
}

# Everything runs from main, so a download that stops halfway runs nothing.
main() {
  command -v curl >/dev/null || fail "curl is required"
  command -v tar >/dev/null || fail "tar is required"

  system=$(uname -s) machine=$(uname -m)
  # A shell running under Rosetta reports x86_64 on Apple silicon.
  if [ "$system" = Darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then machine=arm64; fi
  case "$system $machine" in
    "Darwin arm64") target=aarch64-apple-darwin ;;
    "Darwin x86_64") target=x86_64-apple-darwin ;;
    "Linux x86_64") target=x86_64-unknown-linux-gnu ;;
    *) fail "no binary for $system $machine yet. Build from source: https://github.com/ctxra/ctxra/tree/main/engine" ;;
  esac

  if [ -n "${CTXRA_DOWNLOAD_URL:-}" ]; then
    url=$CTXRA_DOWNLOAD_URL
  elif [ -n "${CTXRA_VERSION:-}" ]; then
    url="https://github.com/ctxra/ctxra/releases/download/v${CTXRA_VERSION#v}"
  else
    url="https://github.com/ctxra/ctxra/releases/latest/download"
  fi
  dir=${CTXRA_INSTALL_DIR:-$HOME/.local/bin}
  file="ctxra-$target.tar.gz"

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' INT TERM
  curl -fsSL "$url/$file" -o "$work/$file" || fail "could not download $url/$file"
  curl -fsSL "$url/$file.sha256" -o "$work/$file.sha256" || fail "could not download the checksum"

  if command -v sha256sum >/dev/null; then
    actual=$(sha256sum "$work/$file")
  else
    actual=$(shasum -a 256 "$work/$file")
  fi
  expected=$(cat "$work/$file.sha256")
  [ -n "${expected%% *}" ] && [ "${actual%% *}" = "${expected%% *}" ] || fail "checksum mismatch, nothing was installed"

  tar -xzf "$work/$file" -C "$work"
  "$work/ctxra" --version >/dev/null || fail "this binary does not run here (on Linux it needs glibc 2.35 or newer)"
  mkdir -p "$dir"
  # Move into place in one step, so a running ctxra is never half-written.
  cp "$work/ctxra" "$dir/.ctxra.new"
  chmod 755 "$dir/.ctxra.new"
  mv -f "$dir/.ctxra.new" "$dir/ctxra"

  echo "Installed ctxra $("$dir/ctxra" --version) to $dir/ctxra"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "Add it to your PATH:  export PATH=\"$dir:\$PATH\"" ;;
  esac
}

main "$@"
