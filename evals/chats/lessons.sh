#!/usr/bin/env bash
# Does Teumi stop making the same mistake once it may remember the fix, and does oh-my-pi? Three projects with six chats in a row each,
# played by Teumi with and without lessons, by oh-my-pi as it is installed, and by oh-my-pi with its memory on.
#
#   evals/chats/lessons.sh [MOST_USD]      20 when you give none: a hard stop over everything in it, at list prices
#
# It builds this checkout's Teumi (only the first time), plays it all for free with a stand-in model, and then starts the real run. After
# the first round it stops by itself when Teumi hardly makes these mistakes: then there is nothing to gain. lessons.py holds the bars.
# Ctrl-C stops it, and the same command goes on where it stopped. REHEARSE=1 stops after the free part, ROUNDS=3 plays one more round.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-20}
. "$repo/evals/chats/builds.sh"

chats=$repo/evals/chats/chats.py
name=lessons-$(git -C "$repo" rev-parse --short=8 HEAD)
with=(--only lessons --agents teumi,teumi4,omp,omp2 --teumi-bin "$(build HEAD)" --name "$name")

if [ ! -s "${TEUMI_BENCH_DIR:-$HOME/teumi-bench}/$name/results.jsonl" ]; then python3 "$chats" rehearse "${with[@]}"; fi
if [ -n "${REHEARSE:-}" ]; then exit; fi
python3 "$chats" run "${with[@]}" --max-usd "$most"
python3 "$repo/evals/chats/lessons.py" room "$name"
python3 "$chats" run "${with[@]}" --max-usd "$most" --rounds "${ROUNDS:-2}"
python3 "$repo/evals/chats/lessons.py" verdict "$name"
