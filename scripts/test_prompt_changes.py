"""Offline tests of prompt_changes.py: python3 scripts/test_prompt_changes.py"""
import contextlib
import hashlib
import io
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import prompt_changes as pc  # noqa: E402

NOTE = {"type": "message", "message": {"role": "user", "content": pc.NOTE + " my-secret-server. They join.)"}}
SUMMED = {"type": "compaction", "summary": "private words", "summarized_events": 3}


def step(turn, mark, tokens, cached=0, ms=1000, model="private-model"):
    usage = {"input_tokens": tokens, "output_tokens": 9, "cached_input_tokens": cached}
    return {"type": "turn_trace", "turn": turn, "provider": "p", "model": model, "latency_ms": ms, "usage": usage,
            "prompt_hash": hashlib.sha256(mark.encode()).hexdigest()}


def tool(seconds):
    return {"type": "tool_result", "call_id": "c", "outcome": {"content": "private words", "meta": {"timing": {"wall_us": seconds * 1e6}}}}


class Counts(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.dir = folder.name

    def log(self, name, *events, **meta):
        with open(os.path.join(self.dir, name + ".jsonl"), "w") as file:
            file.writelines(json.dumps(e) + "\n" for e in events)
        with open(os.path.join(self.dir, name + ".meta.json"), "w") as file:
            json.dump(meta, file)

    def count(self):
        return pc.count([self.dir, self.dir + "/"])

    def test_a_late_server_counts_by_the_size_of_the_chat(self):
        self.log("new", NOTE, step(1, "a", 9_000), step(2, "b", 10_000, 1_000))
        self.log("mid", step(1, "b", 60_000), NOTE, step(1, "a", 61_000), step(2, "b", 62_000, 60_000))
        self.log("long", NOTE, step(1, "a", 199_000), step(2, "b", 200_000, 0), step(3, "b", 201_000, 200_000))
        out = self.count()
        self.assertEqual(out["late"], [1, 1, 1])
        self.assertEqual(out["again"], [9_000, 2_000, 200_000])
        self.assertEqual((out["first"], out["picked_up"], out["back"]), (2, 1, 1))
        self.assertEqual((out["next"], out["other"], out["left_out"]), ([0, 1, 0], [0] * 3, [0] * 3))
        self.assertEqual((out["messages"], out["waited"]), ([1, 2, 1], [1, 1, 1]))

    def test_other_causes_stay_apart(self):
        self.log("summed", NOTE, step(1, "a", 160_000), SUMMED, step(2, "b", 20_000))
        self.log("model", step(1, "a", 60_000), step(2, "b", 60_000, model="other"))
        self.log("unknown", step(1, "a", 60_000), step(2, "b", 60_000))
        out = self.count()
        self.assertEqual((out["late"], out["left_out"], out["other"]), ([0] * 3, [1, 1, 0], [0, 1, 0]))

    def test_a_server_that_was_there_by_the_next_message_is_none(self):
        self.log("chat", NOTE, step(1, "a", 60_000), step(1, "b", 60_000), step(2, "c", 60_000))
        out = self.count()
        self.assertEqual((out["late"], out["next"], out["other"]), ([0] * 3, [0, 1, 0], [0, 1, 0]))

    def test_when_the_server_was_ready(self):
        self.log("soon", NOTE, step(1, "a", 1), tool(1), step(2, "b", 1))
        self.log("maybe", NOTE, step(1, "a", 1), tool(5), step(2, "b", 1))
        self.log("late", NOTE, step(1, "a", 1), tool(5), step(2, "a", 1), step(3, "b", 1))
        out = self.count()
        self.assertEqual((out["in_time"], out["unclear"], out["too_late"], out["at_2"]), (1, 1, 1, 2))

    def test_a_fork_is_not_counted_twice_and_a_helper_is_told_apart(self):
        chat = [NOTE, step(1, "a", 70_000), step(2, "b", 70_001)]
        self.log("parent", *chat)
        self.log("fork", *chat, step(1, "c", 70_002), forked_from={"parent": "parent", "turn": 1})
        self.log("helper", NOTE, step(1, "a", 2), step(2, "b", 3), agent_of="parent")
        out = self.count()
        self.assertEqual((out["late"], out["next"], out["steps"]), ([1, 1, 0], [0, 1, 0], 5))
        self.assertEqual((out["chats"], out["helpers"], out["helper_late"]), (2, 1, 1))

    def test_odd_logs_do_not_stop_it(self):
        self.log("odd", 7, {"type": "turn_trace"}, {"type": "message", "message": None}, {"type": "tool_result", "outcome": None}, step(1, "a", None))
        with open(os.path.join(self.dir, "broken.jsonl"), "wb") as file:
            file.write(b'{"type": \xff\n\n[1]\n')
        self.assertEqual(self.count()["steps"], 1)

    def test_it_prints_numbers_and_its_own_words_and_changes_nothing(self):
        self.log("0f-private-id", {"type": "task", "text": "private words"}, NOTE, step(1, "a", 160_000), tool(1), step(2, "b", 160_000))
        before = {n: os.stat(os.path.join(self.dir, n)).st_mtime_ns for n in os.listdir(self.dir)}
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            self.assertEqual(pc.main([self.dir]), 0)
        said = said.getvalue()
        self.assertIn("chats over 50,000 tokens: 1\n", said)
        for private in ("private", "secret", self.dir, hashlib.sha256(b"a").hexdigest()[:8]):
            self.assertNotIn(private, said)
        self.assertEqual(before, {n: os.stat(os.path.join(self.dir, n)).st_mtime_ns for n in os.listdir(self.dir)})
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pc.main([os.path.join(self.dir, "nothing")]), 1)


if __name__ == "__main__":
    unittest.main()
