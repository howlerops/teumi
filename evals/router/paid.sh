#!/usr/bin/env bash
# What a wrong pick costs on real answers: the 42 everyday chats with the strong model alone, with the model picker, and with the cheap
# model alone.
#
#   evals/router/paid.sh [MOST_USD]      20 when you give none: a hard stop over all three together, at list prices
#
# It builds Teumi from this checkout, plays twelve chats each way for free with a stand-in model, and then starts the real run.
# Ctrl-C stops it, and the same command goes on where it stopped. REHEARSE=1 stops after the free part. SMALL=1 plays twelve chats only.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-20}
. "$repo/evals/chats/builds.sh"

bin=$(build HEAD)
chats=$repo/evals/chats/chats.py
strong=${STRONG:-claude-opus-5-6}
cheap=${CHEAP:-claude-haiku-5-5}
for way in "strong one $strong 0.50" "picker picker $strong 0.40" "cheap one $cheap 0.10"; do
  read -r name pick model share <<<"$way"
  with=(--agents teumi --teumi-bin "$bin" --pick "$pick" --model "$model" --cheap-model "$cheap")
  python3 "$chats" rehearse --small "${with[@]}"
  if [ -n "${REHEARSE:-}" ]; then continue; fi
  limit=$(python3 -c "print(round($most * $share, 2))")
  python3 "$chats" run ${SMALL:+--small} "${with[@]}" --name "router-$name" --max-usd "$limit"
done
if [ -n "${REHEARSE:-}" ]; then exit; fi
python3 "$repo/evals/router/paid.py"
python3 "$repo/evals/router/turns.py" "${TEUMI_BENCH_DIR:-$HOME/teumi-bench}/router-picker"
