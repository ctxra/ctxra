#!/bin/sh
# Prints the Homebrew formula for a release: formula.sh <version> <folder with the .sha256 files>
set -eu
version=$1 dir=$2
sum() {
  value=$(cut -d' ' -f1 "$dir/ctxra-$1.tar.gz.sha256")
  [ ${#value} -eq 64 ] || { echo "no checksum for $1" >&2; exit 1; }
  echo "$value"
}
mac_arm=$(sum aarch64-apple-darwin)
mac_intel=$(sum x86_64-apple-darwin)
linux=$(sum x86_64-unknown-linux-gnu)
url="https://github.com/ctxra/ctxra/releases/download/v$version"
cat <<EOF
class Ctxra < Formula
  desc "Local proxy that meters and caps what coding agents spend"
  homepage "https://github.com/ctxra/ctxra"
  version "$version"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "$url/ctxra-aarch64-apple-darwin.tar.gz"
      sha256 "$mac_arm"
    end
    on_intel do
      url "$url/ctxra-x86_64-apple-darwin.tar.gz"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_intel do
      url "$url/ctxra-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "$linux"
    end
  end

  def install
    bin.install "ctxra"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/ctxra --version")
  end
end
EOF
