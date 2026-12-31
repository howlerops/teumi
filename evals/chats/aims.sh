#!/usr/bin/env bash
# What goals and plan reviews are worth: the same 13 chats with Teumi before them, with them, and with them but plans not reviewed.
#
#   evals/chats/aims.sh [MOST_USD]      40 when you give none
#
# It builds both versions from this repository (only the first time), plays every chat for free with a stand-in model,
# and then starts the real run. Ctrl-C stops it, and the same command goes on where it stopped.
# BEFORE=COMMIT takes another version to compare with.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-40}
before=${BEFORE:-f5acbd8a}
kept=${XDG_CACHE_HOME:-$HOME/.cache}/teumi-aims   # not in the bench folder: agents can't read that, their own program included
mkdir -p "$kept"

build() {
  local commit out tree
  commit=$(git -C "$repo" rev-parse --short=12 "$1^{commit}")
  out=$kept/teumi-$commit
  if [ ! -x "$out" ]; then
    echo "Building Teumi at $commit" >&2
    # A build folder for each: two versions in one could pass each other's parts off as fresh.
    tree=$(mktemp -d)/teumi
    git -C "$repo" worktree add --quiet --detach "$tree" "$commit" >&2
    (cd "$tree" && CARGO_TARGET_DIR="$tree-target" cargo build --release --locked -p teumi-cli >&2)
    cp "$tree-target/release/teumi" "$out"
    git -C "$repo" worktree remove --force "$tree" >&2
    rm -rf "${tree:?}-target"
  fi
  echo "$out"
}

old=$(build "$before")
new=$(build HEAD)
if cmp -s "$old" "$new"; then echo "Both versions are the same program. Set BEFORE." >&2; exit 1; fi
chats=$repo/evals/chats/chats.py
with=(--aims --teumi-bin "$new" --teumi2-bin "$old")
python3 "$chats" rehearse "${with[@]}"
python3 "$chats" run "${with[@]}" --max-usd "$most"
