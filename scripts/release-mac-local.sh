#!/bin/sh
# Fallback for a release whose macOS job in release.yml could not get a hosted
# runner. Run on an Apple Silicon Mac from a clean checkout of the release tag:
#
#   git checkout v0.1.8 && scripts/release-mac-local.sh v0.1.8
#
# It builds and packages exactly like release.yml's build job (teumi-<target>
# and the transition modron-<target> archives, each with a .sha256), uploads
# them to the existing GitHub release, then rebuilds SHA256SUMS over every
# archive on the release (the checksums job is skipped when a build leg fails).
# Needs: rustup toolchain 1.99.1, gh (authenticated), shasum.
set -eu

TAG="${1:?usage: scripts/release-mac-local.sh <tag, e.g. v0.1.8>}"
TARGET=aarch64-apple-darwin
REPO="${REPO:-$(gh repo view --json nameWithOwner -q .nameWithOwner)}"

[ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] || {
    echo "run this on an Apple Silicon Mac" >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "working tree is not clean" >&2; exit 1; }
[ "$(git rev-parse HEAD)" = "$(git rev-parse "$TAG^{commit}")" ] || {
    echo "HEAD is not $TAG: git checkout $TAG first" >&2; exit 1; }
gh release view "$TAG" --repo "$REPO" >/dev/null || {
    echo "release $TAG does not exist on $REPO yet" >&2; exit 1; }

cargo +1.99.1 build --release --locked --target "$TARGET" -p teumi-cli
cargo +1.99.1 build --release --locked --manifest-path app/Cargo.toml --bin teumi-app-tui

OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
mkdir -p "$OUT/stage" "$OUT/stage-legacy" "$OUT/assets"
cp "target/$TARGET/release/teumi" "$OUT/stage/teumi"
cp app/target/release/teumi-app-tui "$OUT/stage/teumi-app-tui"
cp "$OUT/stage/teumi" "$OUT/stage-legacy/modron"
cp "$OUT/stage/teumi-app-tui" "$OUT/stage-legacy/modron-app-tui"
(
    cd "$OUT"
    tar -czf "teumi-$TARGET.tar.gz" -C stage teumi teumi-app-tui
    tar -czf "modron-$TARGET.tar.gz" -C stage-legacy modron modron-app-tui
    shasum -a 256 "teumi-$TARGET.tar.gz" > "teumi-$TARGET.tar.gz.sha256"
    shasum -a 256 "modron-$TARGET.tar.gz" > "modron-$TARGET.tar.gz.sha256"
)
gh release upload "$TAG" --repo "$REPO" --clobber \
    "$OUT/teumi-$TARGET.tar.gz" "$OUT/teumi-$TARGET.tar.gz.sha256" \
    "$OUT/modron-$TARGET.tar.gz" "$OUT/modron-$TARGET.tar.gz.sha256"

gh release download "$TAG" --repo "$REPO" --dir "$OUT/assets" \
    --pattern 'teumi-*.tar.gz' --pattern 'modron-*.tar.gz'
(cd "$OUT/assets" && shasum -a 256 teumi-*.tar.gz modron-*.tar.gz > SHA256SUMS && cat SHA256SUMS)
gh release upload "$TAG" --repo "$REPO" --clobber "$OUT/assets/SHA256SUMS"
echo "uploaded macOS archives and SHA256SUMS to $TAG"
