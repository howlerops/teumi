# Teumi (https://github.com/howlerops/teumi): prebuilt release binaries.
# brew install howlerops/tap/teumi
#
# Each release archive carries `teumi` and `teumi-app-tui`; both are installed,
# plus a `modron` link to `teumi` for scripts written before the rename (Teumi
# was called Modron until 2026-12). Archives exist for Apple silicon macOS and
# x86_64 Linux. On each release: bump the version in the two urls and paste
# the two teumi-* lines of the release's SHA256SUMS into the sha256 fields.
# Published as teumi.rb in howlerops/homebrew-tap (brew install
# howlerops/tap/teumi); copy this file there on each release.
class Teumi < Formula
  desc "Token-efficient Rust AI coding agent harness"
  homepage "https://github.com/howlerops/teumi"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/howlerops/teumi/releases/download/v0.1.17/teumi-aarch64-apple-darwin.tar.gz"
      sha256 "36f7c1790dc50ff7ee739c7b2d8e484bc4d275cebaa75f2899bc7038b12b9709"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/howlerops/teumi/releases/download/v0.1.17/teumi-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "997d60b8b3af21def1a2917f045ff94dd7f2c976da66c9e8dbe2949943994c53"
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
    # --approve-all: brew test attaches a terminal, where smoke would
    # otherwise ask before its sandboxed bash/write steps.
    system bin/"teumi", "--approve-all", "smoke", "--provider", "mock"
  end
end
