#!/usr/bin/env bash
# What a wrong pick costs on real answers: the 42 everyday chats with the cheap model alone, with the strong model alone, with the model
# picker, and with the picker as it was before it was made careful.
#
#   evals/router/paid.sh [MOST_USD]      25 when you give none: a hard stop over all four together, at list prices
#
# It builds both versions of Teumi (only the first time), plays twelve chats each way for free with a stand-in model, and then starts the
# real run. Ctrl-C stops it, and the same command goes on where it stopped. REHEARSE=1 stops after the free part. SMALL=1 plays twelve
# chats only. OLD=COMMIT takes another version to compare with.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-25}
. "$repo/evals/chats/builds.sh"

careful=$(git -C "$repo" log --diff-filter=A --format=%H -1 -- crates/teumi-router/src/lookup.rs)
new=$(build HEAD)
old=$(build "${OLD:-$careful^}")
if cmp -s "$old" "$new"; then echo "Both versions are the same program. Set OLD." >&2; exit 1; fi
chats=$repo/evals/chats/chats.py
strong=${STRONG:-claude-opus-5-6}
cheap=${CHEAP:-claude-haiku-5-5}
ways=("cheap one $cheap 0.10 $new" "strong one $strong 0.30 $new" "new picker $strong 0.30 $new" "old picker $strong 0.30 $old")

play() { # rehearse or run, then one of the ways
  local do=$1 name pick model share bin with
  read -r name pick model share bin <<<"$2"
  with=(--agents teumi --teumi-bin "$bin" --pick "$pick" --model "$model" --cheap-model "$cheap")
  if [ "$do" = rehearse ]; then
    python3 "$chats" rehearse --small "${with[@]}"
  else
    python3 "$chats" run ${SMALL:+--small} "${with[@]}" --name "router-$name" --max-usd "$(python3 -c "print(round($most * $share, 2))")"
  fi
}
for way in "${ways[@]}"; do play rehearse "$way"; done
if [ -n "${REHEARSE:-}" ]; then exit; fi
for way in "${ways[@]}"; do play run "$way"; done
python3 "$repo/evals/router/paid.py"
for name in new old; do
  python3 "$repo/evals/router/turns.py" "${TEUMI_BENCH_DIR:-$HOME/teumi-bench}/router-$name"
done
