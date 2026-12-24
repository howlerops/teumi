#!/usr/bin/env bash
# Offline test of the release scripts: a fake `gh` answers from files and
# writes down what it was told to change. Run: scripts/test-release.sh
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
for f in a.tar.gz SHA256SUMS SHA256SUMS.sig; do echo "$f" > "$ROOT/assets/$f"; done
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
SIGN_ONLY=true expect "sign_only signs what is there" pass "release upload v1.2.3" publish

mkdir "$ROOT/dist"; echo cli > "$ROOT/cli"; echo app > "$ROOT/app"
"$HERE/package-release.sh" t "$ROOT/cli" "$ROOT/app" "$ROOT/dist" > /dev/null
contents() { (cd "$ROOT/dist" && shasum -a 256 -c ./*.sha256 && tar -tzf "$1-t.tar.gz" | tr '\n' ' '); }
expect "teumi archive" pass "teumi teumi-app-tui " contents teumi
expect "archive for old installs" pass "modron modron-app-tui " contents modron

exit "$FAILED"
