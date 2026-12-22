# Homebrew formula: installs the prebuilt release binaries. Each release
# archive (.github/workflows/release.yml) carries `teumi` and `teumi-app-tui`;
# both are installed, plus a `modron` link to `teumi` for scripts written
# before the rename (Teumi was called Modron until 2026-12). The sha256
# values are the release's SHA256SUMS entries for teumi-<target>.tar.gz.
# Release archives exist for Apple silicon macOS and x86_64 Linux only.
#
# On each release: set `version`, the two urls follow it, and paste the two
# teumi-* lines of the release's SHA256SUMS into the sha256 fields. The first
# release that carries teumi archives is the one after v0.1.7.
#
# There is no tap yet. To install from this file, put it in a local tap:
#   brew tap-new jbeck018/local
#   cp packaging/teumi.rb "$(brew --repository jbeck018/local)/Formula/"
#   brew install jbeck018/local/teumi
# `brew install modron` keeps working through packaging/modron.rb, a
# deprecated formula that only depends on this one.
class Teumi < Formula
  desc "Token-efficient Rust AI coding agent harness"
  homepage "https://github.com/howlerops/teumi"
  version "0.1.8"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/howlerops/teumi/releases/download/v0.1.8/teumi-aarch64-apple-darwin.tar.gz"
      sha256 "b2fb078ba39fb12afcfc792fd4a5602a6d85cc40a40b81b51a9a90a66af56ecf"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/howlerops/teumi/releases/download/v0.1.8/teumi-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "8a65947c689e107ea232aa803182f3c66bb7e408169364b5dfb2ec4183f89193"
    end
  end

  # Replaces the deprecated modron formula; `brew upgrade` moves an old
  # install over (the link below takes the old command's place).
  link_overwrite "bin/modron"

  def install
    # Both binaries go into the same bin/: `teumi` looks for teumi-app-tui
    # next to itself.
    bin.install "teumi", "teumi-app-tui"
    # The old command name keeps working.
    bin.install_symlink "teumi" => "modron"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/teumi --version")
    assert_predicate bin/"teumi-app-tui", :executable?
    assert_predicate bin/"modron", :symlink?
    system bin/"teumi", "smoke", "--provider", "mock"
  end
end
