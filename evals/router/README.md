# The model picker: does it pick well, and is it worth it?

Teumi can choose between a strong and a cheap model by itself (`[router]` in the config). This kit checks that choice. What came out is
in [PERFORMANCE.md](../PERFORMANCE.md#the-model-picker-jan-2-2027). Everything but `paid.sh` is free and asks no model.

```sh
cargo build -p teumi-router --example picks      # once: the picker itself, for the scripts below
python3 evals/router/picks.py                    # right and wrong picks, by kind of message
python3 evals/router/picks.py wrong              # each wrong pick and the reason the picker gave
python3 evals/router/picks.py steady             # the same request in twelve wordings
python3 evals/router/picks.py who                # when the picker answers at all with default settings
python3 evals/router/test_router.py              # the kit's own tests

python3 evals/chats/chats.py rehearse --agents teumi --pick picker       # 42 whole chats with a stand-in model
python3 evals/router/turns.py ~/teumi-bench/chats-rehearsal              # who did what in them, and the price
python3 evals/router/turns.py                                            # the same for your own chats: counts only, no text
```

## The messages

`cases.tsv` has 207 messages written for this, by kind: first requests, short follow-ups, vague ones, requests that look easy or hard and
aren't, nine other languages, pasted errors. `everyday.py` adds the 135 messages of [the everyday chats](../chats/README.md), which nobody
wrote with the picker in mind.

| Label | The right answer |
|---|---|
| `cheap` | looks something up, lists, counts, sums up, or runs one known command. Nothing changes |
| `strong` | writes, changes, fixes, plans, reviews, finds a cause or weighs a risk. A "yes" counts as the work it sets off |
| `either` | a change so small that both models get it right. Not scored |

The labels say what the picker itself was built to tell apart. They don't prove that the cheap model fails at the hard ones; `paid.sh` tests that.

**Never copy one of these messages into `crates/teumi-router/src/corpus.toml`,** which the picker learns from. One that was used to change the
picker is no test any more: take it out and write another.

## With real models

```sh
evals/router/paid.sh 20        # stops at $20 at list prices, all parts together
```

The 42 everyday chats three ways: the strong model alone, the picker, the cheap model alone. About $9 and 75 minutes, going by the
runs of Jan 1. `paid.py` prints a verdict whose bars were fixed beforehand. The cheap model alone shows which messages really need the strong
one, and so how far the labels above hold. `SMALL=1` plays 12 chats each way for about $3.
