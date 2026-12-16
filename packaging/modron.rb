# Homebrew formula: installs the prebuilt release binaries. Each release
# archive (.github/workflows/release.yml) carries `modron` and
# `modron-app-tui`; both are installed. The sha256 values are the release's
# SHA256SUMS entries. Release archives exist for Apple silicon macOS and
# x86_64 Linux only.
#
# There is no tap yet. To install from this file, put it in a local tap:
#   brew tap-new jbeck018/local
#   cp packaging/modron.rb "$(brew --repository jbeck018/local)/Formula/"
#   brew install jbeck018/local/modron
class Modron < Formula
  desc "Token-efficient Rust AI coding agent harness"
  homepage "https://github.com/jbeck018/modron"
  version "0.1.6"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jbeck018/modron/releases/download/v0.1.6/modron-aarch64-apple-darwin.tar.gz"
      sha256 "d846464535326f13ecd8bea9d769549c556cc9d9a278c55e64183effa7c834f8"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jbeck018/modron/releases/download/v0.1.6/modron-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5a818c3b65563533a416fb6619d58b8f28d343bb8cb8cecab7628b13207a7939"
    end
  end

  def install
    # Both binaries go into the same bin/: `modron` looks for
    # modron-app-tui next to itself.
    bin.install "modron", "modron-app-tui"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/modron --version")
    assert_predicate bin/"modron-app-tui", :executable?
    system bin/"modron", "smoke", "--provider", "mock"
  end
end
