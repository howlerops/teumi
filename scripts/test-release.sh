#!/usr/bin/env bash
# Offline test of the release scripts: a fake `gh` answers from files and
# writes down what it was told to change, and a fake Apple checks the signed
# macOS programs. Run: scripts/test-release.sh
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/teumi-release-test.XXXXXX")"
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT/bin" "$ROOT/assets"
export ROOT GITHUB_REPOSITORY=o/r GH_REPO=o/r POLL_SECONDS=0
export PATH="$ROOT/bin:$PATH"

# runs.json, jobs.json, tag (its presence), release.json, SUMS: what GitHub has.
# A runs.next replaces runs.json after the first look.
cat > "$ROOT/bin/gh" <<'GH'
#!/usr/bin/env bash
set -euo pipefail
filter=.
for ((i = 1; i < $#; i++)); do
  [ "${!i}" != --jq ] || { next=$((i + 1)); filter="${!next}"; }
done
case "$1 $2" in
  "api repos/o/r/actions/workflows/ci.yml/runs?head_sha=c0ffee&per_page=1")
    jq -r "$filter" "$ROOT/runs.json"
    [ ! -f "$ROOT/runs.next" ] || mv "$ROOT/runs.next" "$ROOT/runs.json" ;;
  "api repos/o/r/actions/runs/7/jobs?per_page=100") jq -r "$filter" "$ROOT/jobs.json" ;;
  "api repos/o/r/git/ref/tags/v1.2.3") [ -f "$ROOT/tag" ] ;;
  "api repos/o/r/releases/latest") cat "$ROOT/latest" ;;
  "release view") [ -f "$ROOT/release.json" ] && jq -r "$filter" "$ROOT/release.json" ;;
  "release download") cat "$ROOT/SUMS" ;;
  "release create" | "release edit" | "release delete" | "release upload") echo "$*" >> "$ROOT/did" ;;
  *) echo "unexpected: gh $*" >&2; exit 64 ;;
esac
GH
chmod +x "$ROOT/bin/gh"

FAILED=0
# expect <name> <pass|fail> <text in the output> <command...>
expect() {
  local name="$1" want="$2" text="$3" out got=pass
  shift 3
  out="$("$@" 2>&1)" || got=fail
  if [ "$got" = "$want" ] && [[ "$out" == *"$text"* ]]; then
    echo "ok: $name"
  else
    echo "FAILED: $name (wanted $want with \"$text\", got $got)"; echo "$out"; FAILED=1
  fi
}

run() { printf '{"workflow_runs":[{"id":7,"status":"%s","conclusion":%s,"html_url":"u"}]}' "$1" "$2"; }
jobs() { # <conclusion> <name>, ...
  local rows=()
  while [ $# -gt 0 ]; do rows+=("{\"conclusion\":\"$1\",\"name\":\"$2\"}"); shift 2; done
  (IFS=,; printf '{"jobs":[%s]}' "${rows[*]}") > "$ROOT/jobs.json"
}
MAC="test + clippy + fmt (macos-15-intel)"
gate() { "$HERE/release-gate.sh" c0ffee; }
by_hand() { MAC_TESTS_BY_HAND=true gate; }

run completed '"success"' > "$ROOT/runs.json"
expect "CI passed" pass "CI passed" gate
echo '{"workflow_runs":[]}' > "$ROOT/runs.json"
expect "CI never ran" fail "never ran" gate
run in_progress null > "$ROOT/runs.json"
run completed '"success"' > "$ROOT/runs.next"
expect "waits for CI" pass "CI is in_progress" gate
run queued null > "$ROOT/runs.json"
WAIT_SECONDS=0 expect "gives up waiting" fail "still running" gate
run completed '"failure"' > "$ROOT/runs.json"
jobs success a failure b
expect "a check failed" fail "not every check passed" gate
expect "by hand is for the Mac only" fail "not every check passed" by_hand
jobs success a failure "$MAC"
expect "Mac tests that failed never pass" fail "not every check passed" by_hand
run completed '"cancelled"' > "$ROOT/runs.json"
jobs success a cancelled "$MAC"
expect "no Mac" fail "got no machine" gate
expect "no Mac, run by hand" pass "run by hand" by_hand
jobs cancelled "$MAC" failure b
expect "no Mac and a failure" fail "not every check passed" by_hand

publish() { rm -f "$ROOT/did"; "$HERE/publish-release.sh" v1.2.3 c0ffee "$ROOT/assets" && cat "$ROOT/did" 2>/dev/null || return 1; }
for f in a.tar.gz x-apple-darwin.tar.gz x-apple-darwin.tar.gz.sha256 SHA256SUMS SHA256SUMS.sig; do echo "$f" > "$ROOT/assets/$f"; done
echo v1.10.0 > "$ROOT/latest"
expect "a newer version is out" fail "v1.10.0 is out" publish
echo v1.2.2 > "$ROOT/latest"
expect "tag comes with the published draft" pass \
  "release edit v1.2.3 --draft=false --latest" publish
expect "a draft first, on the commit" pass \
  "release create v1.2.3 --draft --target c0ffee" publish
echo '{"isDraft":true}' > "$ROOT/release.json"
expect "a draft left over is replaced" pass "release delete v1.2.3 --yes" publish
echo '{"isDraft":false}' > "$ROOT/release.json"
echo other > "$ROOT/SUMS"
expect "out with other files" fail "out already, with other files" publish
cp "$ROOT/assets/SHA256SUMS" "$ROOT/SUMS"
again() { rm -f "$ROOT/did"; "$HERE/publish-release.sh" v1.2.3 c0ffee "$ROOT/assets" && [ ! -f "$ROOT/did" ]; }
expect "out with these files: nothing to do" pass "with these files" again
rm "$ROOT/release.json"; touch "$ROOT/tag"
expect "a tag without a release" fail "exists without a release" publish
echo '{"assets":[{"name":"x-apple-darwin.tar.gz"}]}' > "$ROOT/release.json"
SIGN_ONLY=true expect "sign_only replaces the macOS archives" pass \
  "x-apple-darwin.tar.gz.sha256 --clobber" publish
SIGN_ONLY=true expect "sign_only signs what is there" pass "SHA256SUMS --clobber" publish
echo '{"assets":[{"name":"SHA256SUMS"}]}' > "$ROOT/release.json"
SIGN_ONLY=true expect "sign_only again: the same files" pass "release edit v1.2.3" publish
echo other > "$ROOT/SUMS"
SIGN_ONLY=true expect "sign_only never replaces files that are out" fail "out already, with other files" publish

mkdir "$ROOT/dist"; echo cli > "$ROOT/cli"; echo app > "$ROOT/app"
"$HERE/package-release.sh" t "$ROOT/cli" "$ROOT/app" "$ROOT/dist" > /dev/null
contents() { (cd "$ROOT/dist" && shasum -a 256 -c ./*.sha256 && tar -tzf "$1-t.tar.gz" | tr '\n' ' '); }
expect "teumi archive" pass "teumi teumi-app-tui " contents teumi
expect "archive for old installs" pass "modron modron-app-tui " contents modron

# sign.sh with a made-up Apple: fake_rcodesign.py signs tiny programs for real
# as far as check.py looks, and answers from the folder $APPLE.
export RCODESIGN="$HERE/mac-on-linux/fake_rcodesign.py" APPLE="$ROOT/apple" PROGRAMS="$ROOT/programs"
SECRETS=(MAC_CERTIFICATE_PASSWORD=word APPLE_API_KEY=key APPLE_API_KEY_ID=id APPLE_API_ISSUER=issuer)
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout "$ROOT/key.pem" -out "$ROOT/cert.pem" \
  -subj "/CN=Developer ID Application: Somebody (TEAM)" 2> /dev/null
openssl pkcs12 -export -legacy -inkey "$ROOT/key.pem" -in "$ROOT/cert.pem" -passout pass:word -out "$ROOT/cert.p12"
SECRETS+=("MAC_CERTIFICATE=$(base64 < "$ROOT/cert.p12")")
# sign <release|practice> <variables...>: on fresh programs
sign() {
  local mode="$1"; shift
  rm -rf "$PROGRAMS"; mkdir -p "$PROGRAMS" "$APPLE"
  "$RCODESIGN" build "$PROGRAMS/teumi" "$PROGRAMS/teumi-app-tui"
  env "$@" WAIT_SECONDS="${WAIT_SECONDS:-60}" "$HERE/mac-on-linux/sign.sh" "$mode" v1.2.3 "$PROGRAMS"
}
check() { python3 "$HERE/mac-on-linux/check.py" "$@" "$PROGRAMS/teumi" "$PROGRAMS/teumi-app-tui"; }
apple() { rm -rf "$APPLE"; mkdir "$APPLE"; [ $# = 0 ] || echo "$1" > "$APPLE/answer"; }

apple
expect "practice needs no secret" pass "signed pages" sign practice
expect "a practice run's programs are not for a release" fail "no signature of an Apple" check --release
expect "nor is what the linker wrote" fail "not as dev.teumi.cli" eval \
  '"$RCODESIGN" build "$PROGRAMS/teumi" "$PROGRAMS/teumi-app-tui"; check --release'
expect "practice asks nobody" pass "" test ! -e "$APPLE/sent"
for name in MAC_CERTIFICATE MAC_CERTIFICATE_PASSWORD APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER; do
  expect "a release without $name" fail "::error::no $name:" sign release "${SECRETS[@]}" "$name="
done
expect "a wrong password" fail "does not open" sign release "${SECRETS[@]}" MAC_CERTIFICATE_PASSWORD=other
expect "no certificate" fail "is not base64" sign release "${SECRETS[@]}" MAC_CERTIFICATE=-----
expect "nothing went to Apple" pass "" test ! -e "$APPLE/sent"
expect "signed and accepted" pass "with a ticket for each" sign release "${SECRETS[@]}"
expect "a certificate near its end" pass "ends soon" sign release "${SECRETS[@]}"
expect "its programs are for a release" pass "signed pages" check --release
expect "and not for a practice run" fail "this is not a release" check --practice
printf x | dd of="$PROGRAMS/teumi" bs=1 seek=5000 conv=notrunc 2> /dev/null
expect "a byte changed after that" fail "does not match the signature" check --release
expect "run again: nothing is sent twice" pass "sent to Apple before" sign release "${SECRETS[@]}"
expect "one upload in all" pass "" test "$(wc -l < "$APPLE/sent")" = 1
apple Invalid
expect "Apple says no" fail "The signature is bad" sign release "${SECRETS[@]}"
apple "In Progress"
WAIT_SECONDS=0 expect "Apple takes its time" fail "has not answered yet" sign release "${SECRETS[@]}"
apple Lost
WAIT_SECONDS=0 expect "the line to Apple is down" fail "no route" sign release "${SECRETS[@]}"
apple Half
expect "a ticket for one program only" fail "made no ticket for" sign release "${SECRETS[@]}"
apple Down
expect "the service refuses the key" fail "does not take the key" sign release "${SECRETS[@]}"
apple Upload
expect "the upload breaks" fail "Start a new run" sign release "${SECRETS[@]}"

exit "$FAILED"
