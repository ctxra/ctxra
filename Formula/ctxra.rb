# Builds from source until the first release. The release workflow writes the
# version with prebuilt binaries (scripts/formula.sh) and attaches it to the release.
class Ctxra < Formula
  desc "Local proxy that meters and caps what coding agents spend"
  homepage "https://github.com/ctxra/ctxra"
  license "Apache-2.0"
  head "https://github.com/ctxra/ctxra.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args(path: "engine")
  end

  test do
    assert_match "Ctxra", shell_output("#{bin}/ctxra --help")
  end
end
