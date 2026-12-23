#!/usr/bin/env bash
# Offline test of install.sh: a fake `curl` serves release assets from a
# fixture directory, so the repo fallback (howlerops/teumi -> jbeck018/modron)
# and the archive fallback (teumi-<target> -> modron-<target>) can be checked
# without a network. Run: scripts/test-install.sh
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
INSTALL_SH="$HERE/../install.sh"
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/teumi-install-test.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT

case "$(uname -s)" in Darwin) OS=apple-darwin ;; Linux) OS=unknown-linux-gnu ;; *) echo "skip: unsupported OS"; exit 0 ;; esac
case "$(uname -m)" in arm64|aarch64) ARCH=aarch64 ;; x86_64) ARCH=x86_64 ;; *) echo "skip: unsupported arch"; exit 0 ;; esac
TARGET="$ARCH-$OS"

sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

# fake curl: maps https://github.com/<owner>/<repo>/releases/.../<file> to
# $FIXTURES/<owner>_<repo>/<file>; 200 + body when present, 404 otherwise.
mkdir -p "$ROOT/bin"
cat > "$ROOT/bin/curl" <<'CURL'
#!/usr/bin/env bash
out="" ; write="" ; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) write="$2"; shift 2 ;;
    --proto|--proto-redir) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
path="${url#https://github.com/}"
repo="${path%%/releases/*}"; repo="${repo//\//_}"
file="${path##*/}"
src="$FIXTURES/$repo/$file"
if [ -f "$src" ]; then
  [ -n "$out" ] && cp "$src" "$out"
  [ -n "$write" ] && printf '200'
  exit 0
fi
[ -n "$write" ] && printf '404' && exit 0
exit 22
CURL
chmod +x "$ROOT/bin/curl"

# A release dir for repo $1 with archive family $2 (teumi|modron).
make_release() {
  local repo_dir="$FIXTURES/$1" family="$2" stage
  mkdir -p "$repo_dir"
  stage="$(mktemp -d "$ROOT/stage.XXXXXX")"
  local bin="$family" app="$family-app-tui"
  printf '#!/bin/sh\necho "%s 9.9.9"\n' "$bin" > "$stage/$bin"
  printf '#!/bin/sh\necho "%s 9.9.9"\n' "$app" > "$stage/$app"
  chmod +x "$stage/$bin" "$stage/$app"
  tar -czf "$repo_dir/$family-$TARGET.tar.gz" -C "$stage" "$bin" "$app"
  (cd "$repo_dir" && sha "$family"-*.tar.gz > SHA256SUMS)
}

fail() { echo "FAIL: $1" >&2; exit 1; }

# The cases before the last are about other things than the signature, and
# nobody here has the release key: they run the script without one.
grep -q '^RELEASE_KEY="ssh-ed25519 ' "$INSTALL_SH" || fail "install.sh has no release key"
sed 's|^RELEASE_KEY=.*|RELEASE_KEY=""|' "$INSTALL_SH" > "$ROOT/install-unsigned.sh"
INSTALL_SH="$ROOT/install-unsigned.sh"
run_install() { PATH="$ROOT/bin:$PATH" FIXTURES="$FIXTURES" TEUMI_INSTALL_DIR="$INSTALL" bash "$INSTALL_SH" >"$ROOT/out.txt" 2>&1 || { cat "$ROOT/out.txt" >&2; fail "install.sh exited non-zero ($1)"; }; }

# 1. New repo, teumi archive: teumi + teumi-app-tui + a modron link.
FIXTURES="$ROOT/f1"; INSTALL="$ROOT/i1"; make_release howlerops_teumi teumi
run_install "new repo"
[ "$("$INSTALL/teumi")" = "teumi 9.9.9" ] || fail "teumi not installed"
[ -x "$INSTALL/teumi-app-tui" ] || fail "teumi-app-tui not installed"
[ "$(readlink "$INSTALL/modron")" = "teumi" ] || fail "modron is not a link to teumi"
echo "ok: new repo, teumi archive"

# 2. Only the old repo has the release: the fallback finds it.
FIXTURES="$ROOT/f2"; INSTALL="$ROOT/i2"; make_release jbeck018_modron teumi
run_install "old repo"
[ "$("$INSTALL/teumi")" = "teumi 9.9.9" ] || fail "fallback repo not used"
grep -q "no teumi-$TARGET.tar.gz in howlerops/teumi" "$ROOT/out.txt" || fail "no note about the missing first repo"
echo "ok: fallback to jbeck018/modron"

# 3. A release from before the rename (modron archive only): installed as-is.
FIXTURES="$ROOT/f3"; INSTALL="$ROOT/i3"; make_release jbeck018_modron modron
run_install "pre-rename release"
[ "$("$INSTALL/modron")" = "modron 9.9.9" ] || fail "modron not installed"
[ -x "$INSTALL/modron-app-tui" ] || fail "modron-app-tui not installed"
[ ! -e "$INSTALL/teumi" ] || fail "teumi must not appear from a pre-rename release"
echo "ok: pre-rename release installed under its own names"

# 4. A plain old `modron` file is replaced by the link.
FIXTURES="$ROOT/f4"; INSTALL="$ROOT/i4"; make_release howlerops_teumi teumi
mkdir -p "$INSTALL"; printf 'old' > "$INSTALL/modron"
run_install "replace old file"
[ "$(readlink "$INSTALL/modron")" = "teumi" ] || fail "old modron file not replaced by the link"
echo "ok: old modron file replaced by the link"

# 5. A tampered archive is fatal, never skipped.
FIXTURES="$ROOT/f5"; INSTALL="$ROOT/i5"; make_release howlerops_teumi teumi
printf 'tamper' >> "$FIXTURES/howlerops_teumi/teumi-$TARGET.tar.gz"
if PATH="$ROOT/bin:$PATH" FIXTURES="$FIXTURES" TEUMI_INSTALL_DIR="$INSTALL" bash "$INSTALL_SH" >"$ROOT/out.txt" 2>&1; then
  fail "a checksum mismatch must fail the install"
fi
grep -q "checksum mismatch" "$ROOT/out.txt" || fail "no checksum message"
[ ! -e "$INSTALL/teumi" ] || fail "tampered archive was installed"
echo "ok: checksum mismatch refuses to install"
# 6. With a release key in the script, only a release signed with it installs.
if command -v ssh-keygen >/dev/null 2>&1; then
  for who in ours theirs; do ssh-keygen -q -t ed25519 -N '' -C "$who" -f "$ROOT/$who"; done
  sed "s|^RELEASE_KEY=.*|RELEASE_KEY=\"$(cat "$ROOT/ours.pub")\"|" "$INSTALL_SH" > "$ROOT/install-signed.sh"
  INSTALL_SH="$ROOT/install-signed.sh"
  FIXTURES="$ROOT/f6"; make_release howlerops_teumi teumi
  SUMS="$FIXTURES/howlerops_teumi/SHA256SUMS"
  refused() {
    if PATH="$ROOT/bin:$PATH" FIXTURES="$FIXTURES" TEUMI_INSTALL_DIR="$ROOT/i6" bash "$INSTALL_SH" >"$ROOT/out.txt" 2>&1; then
      fail "$1 was installed"
    fi
    grep -q "not signed" "$ROOT/out.txt" || { cat "$ROOT/out.txt" >&2; fail "$1: no word about the signature"; }
    [ ! -e "$ROOT/i6/teumi" ] || fail "$1 left a binary"
  }
  refused "an unsigned release"
  ssh-keygen -q -Y sign -f "$ROOT/theirs" -n teumi-release "$SUMS" 2>/dev/null
  refused "a release signed by someone else"
  rm "$SUMS.sig"; ssh-keygen -q -Y sign -f "$ROOT/ours" -n teumi-release "$SUMS" 2>/dev/null
  INSTALL="$ROOT/i6"; run_install "signed release"
  [ "$("$INSTALL/teumi")" = "teumi 9.9.9" ] || fail "signed release not installed"
  echo "ok: only a release signed with the key installs"
else
  echo "skip: no ssh-keygen, signatures not tested"
fi
echo "all install.sh checks passed"
