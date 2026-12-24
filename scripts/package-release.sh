#!/bin/sh
# Packs one platform's two programs the way install.sh, `teumi upgrade` and the
# Homebrew formula expect them:
#
#   scripts/package-release.sh <target> <teumi> <teumi-app-tui> <output folder>
#
# `teumi-<target>.tar.gz` holds `teumi` and `teumi-app-tui`. For installs from
# before the rename, `modron-<target>.tar.gz` holds the same two files under
# their old names: that is what `modron upgrade` downloads. Each archive gets a
# `.sha256` next to it. Keep the names in sync with install.sh and
# crates/teumi-cli/src/upgrade.rs.
set -eu

[ $# = 4 ] || { echo "usage: $0 <target> <teumi> <teumi-app-tui> <output folder>" >&2; exit 2; }
TARGET=$1 CLI=$2 APP=$3 OUT=$4
export COPYFILE_DISABLE=1 # or a Mac's tar adds a ._ file for each program

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/teumi" "$STAGE/modron" "$OUT"
install -m 755 "$CLI" "$STAGE/teumi/teumi"
install -m 755 "$APP" "$STAGE/teumi/teumi-app-tui"
install -m 755 "$CLI" "$STAGE/modron/modron"
install -m 755 "$APP" "$STAGE/modron/modron-app-tui"
for name in teumi modron; do
    tar -czf "$OUT/$name-$TARGET.tar.gz" -C "$STAGE/$name" "$name" "$name-app-tui"
    (cd "$OUT" && shasum -a 256 "$name-$TARGET.tar.gz" | tee "$name-$TARGET.tar.gz.sha256")
done
