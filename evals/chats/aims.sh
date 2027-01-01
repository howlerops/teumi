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
before=${BEFORE:-50da8fb1}
. "$repo/evals/chats/builds.sh"

old=$(build "$before")
new=$(build HEAD)
if cmp -s "$old" "$new"; then echo "Both versions are the same program. Set BEFORE." >&2; exit 1; fi
chats=$repo/evals/chats/chats.py
with=(--aims --teumi-bin "$new" --teumi2-bin "$old")
python3 "$chats" rehearse "${with[@]}"
python3 "$chats" run "${with[@]}" --max-usd "$most"
