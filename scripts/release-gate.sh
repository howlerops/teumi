#!/bin/sh
# Passes when CI (.github/workflows/ci.yml) passed on this exact commit, waits
# while it runs, and fails otherwise. The release runs no tests of its own: a
# test that fails by chance then fails before a release, never halfway into one.
#
#   scripts/release-gate.sh <commit>
#
# MAC_TESTS_BY_HAND=true accepts a macOS test job that never got a machine,
# after the tests ran on somebody's Mac. It never accepts one that failed.
# Needs gh (GH_TOKEN with actions: read) and GITHUB_REPOSITORY.
set -eu

COMMIT="${1:?usage: scripts/release-gate.sh <commit>}"
API="repos/$GITHUB_REPOSITORY/actions"
END=$(($(date +%s) + ${WAIT_SECONDS:-3600}))
MAC="test + clippy + fmt (macos"

while :; do
    # A branch and its pull request both run CI on a commit: the newest counts.
    RUN="$(gh api "$API/workflows/ci.yml/runs?head_sha=$COMMIT&per_page=1" \
        --jq '.workflow_runs[0] // empty | "\(.id) \(.status) \(.conclusion) \(.html_url)"')"
    [ -n "$RUN" ] || { echo "::error::CI never ran on $COMMIT"; exit 1; }
    read -r ID STATUS CONCLUSION URL <<EOF
$RUN
EOF
    [ "$STATUS" != completed ] || break
    [ "$(date +%s)" -lt "$END" ] || { echo "::error::CI is still running: $URL"; exit 1; }
    echo "CI is $STATUS: $URL"
    sleep "${POLL_SECONDS:-30}"
done

if [ "$CONCLUSION" = success ]; then
    echo "CI passed on $COMMIT: $URL"
    exit 0
fi

JOBS="$(gh api "$API/runs/$ID/jobs?per_page=100" \
    --jq '.jobs[] | select(.conclusion != "success" and .conclusion != "skipped") | "\(.conclusion)\t\(.name)"')"
echo "CI ended as $CONCLUSION: $URL"
echo "$JOBS"
case "$JOBS" in
    "cancelled	$MAC"*)
        if [ "$(echo "$JOBS" | wc -l)" -eq 1 ]; then
            if [ "${MAC_TESTS_BY_HAND:-}" = true ]; then
                echo "::warning::the macOS tests got no machine and were run by hand"
                exit 0
            fi
            echo "::error::the macOS tests got no machine. Run that job again, or run the tests on a Mac (docs/RELEASING.md)"
            exit 1
        fi ;;
esac
echo "::error::not every check passed on $COMMIT. Nothing was tagged or published"
exit 1
