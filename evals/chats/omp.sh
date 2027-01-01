#!/usr/bin/env bash
# Is Teumi as fast as oh-my-pi in everyday chats? This checkout's Teumi next to the installed oh-my-pi, every chat three times.
#
#   evals/chats/omp.sh [MOST_USD]      60 when you give none: a hard stop over all rounds together, at list prices
#
# It builds Teumi (only the first time), plays every chat for free with a stand-in model, and then starts the real run. After each
# round it shows how the two stand, after the last one what that means; gap.py holds the bars. Ctrl-C stops it, and the same command
# goes on where it stopped. Nothing else should run on the computer, because this is about minutes.
# SEALED=FILE names the chats that are kept apart (~/Downloads/sealed_chats.py), SEALED= plays without them. ROUNDS=5 plays more rounds, also
# after three are done. REHEARSE=1 stops after the free part.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-60}
rounds=${ROUNDS:-3}
sealed=${SEALED-$HOME/Downloads/sealed_chats.py}
. "$repo/evals/chats/builds.sh"

if [ -n "$sealed" ] && [ ! -f "$sealed" ]; then echo "The chats that are kept apart aren't at $sealed. Say where with SEALED=FILE, or leave them out with SEALED= in front." >&2; exit 1; fi
chats=$repo/evals/chats/chats.py
# The commit is in the name, so results of two builds never end up in one comparison.
name=omp-$(git -C "$repo" rev-parse --short=8 HEAD)
new=$(build HEAD)
with=(--agents teumi,omp --teumi-bin "$new" --name "$name" ${sealed:+--sealed "$sealed"})

if [ ! -s "${TEUMI_BENCH_DIR:-$HOME/teumi-bench}/$name/results.jsonl" ]; then python3 "$chats" rehearse "${with[@]}"; fi
if [ -n "${REHEARSE:-}" ]; then exit; fi
for n in $(seq "$rounds"); do
  python3 "$chats" run "${with[@]}" --rounds "$n" --max-usd "$most"
  python3 "$repo/evals/chats/gap.py" "$name" "$rounds"
done
