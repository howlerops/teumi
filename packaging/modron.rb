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
  version "0.1.4"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/jbeck018/modron/releases/download/v0.1.4/modron-aarch64-apple-darwin.tar.gz"
      sha256 "e5221e924a77b7ec31c1024bfaba650bab7e9f5d8ec2624350c332fd84a83bbf"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jbeck018/modron/releases/download/v0.1.4/modron-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "fab344d5d5893594f8add2ff810ab09b6bb12801a0584b7560e92dbf0964b1eb"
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
