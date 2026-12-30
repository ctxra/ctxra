#!/bin/sh
# Installs from a local folder with a stand-in binary: success, a wrong checksum, and a missing file.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

case "$(uname -s) $(uname -m)" in
  "Darwin arm64") target=aarch64-apple-darwin ;;
  "Darwin x86_64") target=x86_64-apple-darwin ;;
  *) target=x86_64-unknown-linux-gnu ;;
esac
printf '#!/bin/sh\necho 9.9.9\n' > "$work/ctxra"
sh "$here/package.sh" "$work/ctxra" "$target" "$work/release"

install() { CTXRA_DOWNLOAD_URL="file://$work/$1" CTXRA_INSTALL_DIR="$work/$2" sh < "$here/install.sh"; }

install release bin
[ "$("$work/bin/ctxra" --version)" = 9.9.9 ]

cp -R "$work/release" "$work/tampered"
echo "changed" >> "$work/tampered/ctxra-$target.tar.gz"
if install tampered bad 2>/dev/null; then echo "installed a tampered file" >&2; exit 1; fi
[ ! -e "$work/bad/ctxra" ]
if install missing bad 2>/dev/null; then echo "a missing file did not fail" >&2; exit 1; fi

for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
  sh "$here/package.sh" "$work/ctxra" "$t" "$work/release"
done
sh "$here/formula.sh" 9.9.9 "$work/release" | grep -c 'sha256 "[0-9a-f]\{64\}"' | grep -qx 3
echo "install script: ok"
