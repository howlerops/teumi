"""Tests of this kit, without a model: python3 evals/router/test_router.py"""
import os
import tomllib
import unittest

import everyday
import paid
import picks
import turns


def row(first, usd):
    return {"first_time": first, "usd": usd}


class Kit(unittest.TestCase):
    def test_no_message_is_one_the_picker_learned_from(self):
        with open(os.path.join(picks.ROOT, "crates/teumi-router/src/corpus.toml"), "rb") as f:
            corpus = tomllib.load(f)
        learned = {e["text"].lower() for part in ("cheap", "strong") for e in corpus[part]}
        self.assertEqual([c["text"] for c in picks.cases() + picks.fresh() if c["text"].lower() in learned], [])

    def test_labels(self):
        self.assertEqual({c["need"] for c in picks.cases()}, {"cheap", "strong", "either"})
        known = {(c["chat"], c["n"]) for c in everyday.cases()}
        self.assertLessEqual(everyday.WORKED_OUT | everyday.SMALL, known)

    def test_score(self):
        rows = [{"need": "strong"}, {"need": "cheap"}, {"need": "either"}]
        self.assertEqual(dict(picks.score(rows, lambda r: "cheap")), {"n": 2, "strong": 1, "cheap": 1, "right": 1, "weak": 1, "waste": 0})

    def test_each_model_has_a_cache_of_its_own(self):
        opus, haiku = "claude-opus-5-6", "claude-haiku-5-5"
        chat = [{"model": m, "in": 1000 * n, "out": 0} for n, m in ((1, opus), (2, haiku), (3, opus))]
        alone, mixed = turns.cost(chat, lambda t: opus), turns.cost(chat, lambda t: t["model"])
        self.assertAlmostEqual(alone, (3000 * 5 + 3000 * 0.2) / 1e6)  # 1000 new each time, 0 + 1000 + 2000 read again
        self.assertAlmostEqual(mixed, (1000 * 5 + 2000 * 0.125 + 2000 * 5 + 1000 * 0.2) / 1e6)

    def test_verdict(self):
        strong = row(True, 0.10)
        self.assertEqual(paid.verdict([(strong, row(True, 0.07))] * 42)[0], "PAYS")
        self.assertEqual(paid.verdict([(strong, row(True, 0.09))] * 42)[0], "HARMLESS")
        self.assertEqual(paid.verdict([(strong, row(i > 2, 0.05)) for i in range(42)])[0], "HURTS")
        self.assertEqual(paid.verdict([(row(i != 9, 0.1), row(i > 3, 0.05)) for i in range(42)])[0], "NOT SETTLED")
        self.assertEqual(paid.verdict([(strong, row(i > 9, 0.05)) for i in range(42)])[0], "HURTS")


if __name__ == "__main__":
    unittest.main()
