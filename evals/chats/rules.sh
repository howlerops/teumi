#!/usr/bin/env bash
# Is the stricter check of stated rules worth having? Teumi without it and with it, on five jobs that state a count, a limit or a
# list, and on four that state none, where it must not get in the way.
#
#   evals/chats/rules.sh [MOST_USD]      25 when you give none: a hard stop over all parts together, at list prices
#
# It builds both versions from this repository (only the first time), plays every job for free with a stand-in model, and then starts
# the real run. After four rounds it stops by itself when the version without the check hardly ever goes wrong: then there is nothing
# to show. Ctrl-C stops it, and the same command goes on where it stopped. The last lines say whether to merge the check or to drop it.
# BEFORE=COMMIT takes another version to compare with, REHEARSE=1 stops after the free part.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
most=${1:-25}
. "$repo/evals/chats/builds.sh"

old=$(build "${BEFORE:-71f0ac61}")
new=$(build HEAD)
if cmp -s "$old" "$new"; then echo "Both versions are the same program. Set BEFORE." >&2; exit 1; fi
chats=$repo/evals/chats/chats.py
# Sonnet at medium effort, as in the run that showed the fault: a stronger model gets these jobs right more often, and then no check can help.
with=(--agents teumi,teumi2 --teumi-bin "$new" --teumi2-bin "$old" --model claude-sonnet-5-5 --effort medium --name rules)
others=plain,careful-clean-up,moved-file,one-line-fix

python3 "$chats" rehearse --only "limits,$others" "${with[@]}"
if [ -n "${REHEARSE:-}" ]; then exit; fi
play() { python3 "$chats" run "${with[@]}" --max-usd "$most" "$@"; }
play --only limits --rounds 4 --jobs 3
python3 "$repo/evals/chats/rules.py" room
play --only limits --rounds 8 --jobs 3
play --only "$others" --rounds 4
python3 "$repo/evals/chats/rules.py" verdict
