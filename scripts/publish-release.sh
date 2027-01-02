#!/bin/sh
# The last step of a release: puts the signed files of a folder on GitHub and
# makes them the latest release.
#
#   scripts/publish-release.sh <tag> <commit> <folder with the archives, SHA256SUMS and SHA256SUMS.sig>
#
# The files go on a draft first. A draft has no tag and only maintainers see
# it, so the tag, the release and "latest" appear together, with everything on
# it. Safe to run again: a draft left by a run that failed is replaced.
# SIGN_ONLY=true does it for a release that is there already, put there by hand.
# Needs gh (GH_TOKEN with contents: write, GH_REPO).
set -eu

[ $# = 3 ] || { echo "usage: $0 <tag> <commit> <folder>" >&2; exit 2; }
TAG=$1 COMMIT=$2 DIR=$3
NOTES="docs/releases/$TAG.md"
[ -f "$NOTES" ] || NOTES=

# A run can wait for Apple for days and then go on.
LATEST="$(gh api "repos/$GH_REPO/releases/latest" --jq .tag_name 2>/dev/null || true)"
if [ "$(printf '%s\n' "$LATEST" "$TAG" | sort -V | tail -n 1)" != "$TAG" ]; then
    echo "::error::$LATEST is out, and $TAG is older"; exit 1
fi

if [ "${SIGN_ONLY:-}" = true ]; then
    # Somebody may have installed these files: others never take their place.
    FILES="$(gh release view "$TAG" --json assets --jq '.assets[].name')"
    if echo "$FILES" | grep -qx SHA256SUMS; then
        gh release download "$TAG" --pattern SHA256SUMS --output - | cmp -s - "$DIR/SHA256SUMS" || {
            echo "::error::$TAG is out already, with other files"; exit 1; }
    fi
    # The macOS archives got Apple's signature on the way here. SHA256SUMS comes
    # last: it makes the release installable.
    gh release upload "$TAG" "$DIR"/*-apple-darwin.tar.gz "$DIR"/*-apple-darwin.tar.gz.sha256 --clobber
    gh release upload "$TAG" "$DIR/SHA256SUMS.sig" "$DIR/SHA256SUMS" --clobber
    gh release edit "$TAG" --draft=false --latest ${NOTES:+--notes-file "$NOTES"}
    exit 0
fi

case "$(gh release view "$TAG" --json isDraft --jq .isDraft 2>/dev/null || true)" in
    true) gh release delete "$TAG" --yes ;;
    false)
        gh release download "$TAG" --pattern SHA256SUMS --output - | cmp -s - "$DIR/SHA256SUMS" || {
            echo "::error::$TAG is out already, with other files"; exit 1; }
        echo "$TAG is out already, with these files"
        exit 0 ;;
esac
# An existing tag would win over --target.
if gh api "repos/$GH_REPO/git/ref/tags/$TAG" > /dev/null 2>&1; then
    echo "::error::the tag $TAG exists without a release"; exit 1
fi

if [ -n "$NOTES" ]; then set -- --notes-file "$NOTES"; else set -- --generate-notes; fi
gh release create "$TAG" --draft --target "$COMMIT" --title "$TAG" "$@" "$DIR"/*
gh release edit "$TAG" --draft=false --latest
