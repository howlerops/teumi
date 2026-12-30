# DEPRECATED alias formula: Modron was renamed to Teumi (2026-12). This
# formula installs nothing of its own; it depends on howlerops/tap/teumi, which
# provides the `modron` command as a link to `teumi`.
# Keep it in the tap for a transition period so `brew install modron` and
# `brew upgrade` keep landing on the new tool, then delete it.
#
# In an official tap the rename belongs in formula_renames.json instead:
#   { "modron": "teumi" }
class Modron < Formula
  desc "Renamed to Teumi: install `teumi` (this formula only depends on it)"
  homepage "https://github.com/howlerops/teumi"
  # Platform-neutral stub payload (nothing from it is installed).
  url "https://github.com/howlerops/teumi/archive/refs/tags/v0.1.22.tar.gz"
  sha256 "fa402d8a79c9a6572151d3cb3a1b3f4b7b16770a5ee27c92ecd7895b66098629"
  license "MIT"

  deprecate! date: "2026-12-19", because: "was renamed to teumi (brew install teumi)"

  depends_on "howlerops/tap/teumi"

  def install
    # Nothing to install: the dependency provides bin/teumi and bin/modron.
    (prefix/"RENAMED").write "modron is now teumi; this formula only depends on it.\n"
  end

  test do
    assert_match version.to_s, shell_output("#{formula_opt_bin("howlerops/tap/teumi")}/teumi --version")
  end
end
