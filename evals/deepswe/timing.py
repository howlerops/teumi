"""Where Teumi's time and cache misses went, from the logs of a finished bench run. Reads only; prints numbers and task names.
   python3 evals/deepswe/timing.py [~/teumi-bench/results]"""
import glob, json, os, sys
root = os.path.expanduser(sys.argv[1] if len(sys.argv) > 1 else "~/teumi-bench/results")
P = lambda i, c, o: (4.0 * i + 0.2 * c + 20.0 * o) / 1e6
tot = dict(model=0, tools=0, out=0, usd=0, late=0, late_tok=0, comp=0, comp_tok=0, other=0, other_tok=0, long=0, prompt=0, new=0, n=0, sums=0, warm=0, helpers=0, wrote=0, kept=0)
print("%-34s %5s %6s %6s %6s %5s %6s %6s | %s" % ("task", "turns", "model", "tools", "output", "helper", "peak", "written", "cache lost: after >5 min / after compaction / other"))
for run in sorted(glob.glob(os.path.join(root, "r*-teumi"))):
    turns, helpers, sums = [], [0, 0], []
    paid = dict(all=[0, 0, 0], sums=[0, 0, 0], warm=[0, 0, 0], helpers=[0, 0, 0])  # calls, input, input not from the cache
    for f in sorted(glob.glob(os.path.join(run, "sessions", "teumi", "*.jsonl"))):
        rows = []
        for l in open(f, errors="replace"):
            try: rows.append(json.loads(l))
            except ValueError: pass
        lead = any(r.get("type") == "task" and str(r.get("text", "")).startswith("The project is in the current folder") for r in rows[:3])
        before = None
        for r in rows:  # every paid call is a usage event; a helper's calls are in its own file, and only named in the lead's
            if r.get("type") == "usage" and "subagent" not in str(r.get("model")):
                u = r["usage"]
                kind = "helpers" if not lead else "sums" if before == "compaction" else "warm" if u["output_tokens"] <= 1 else None
                for k in ("all", kind) if kind else ("all",):
                    paid[k][0] += 1; paid[k][1] += u["input_tokens"]; paid[k][2] += u["input_tokens"] - u["cached_input_tokens"]
            before = r.get("type")
        if not lead:
            for r in rows:
                if r.get("type") == "usage": helpers[0] += 1; helpers[1] += r["usage"]["output_tokens"]
            continue
        wall, compacted, done_at = 0, False, None
        for r in rows:
            t = r.get("type") or ""
            if t == "tool_result": wall += (((r.get("outcome") or {}).get("meta") or {}).get("timing") or {}).get("wall_us", 0) / 1e6
            elif "compact" in t: compacted = True; sums.append(len(r.get("summary") or ""))
            elif t == "turn_trace" and r.get("usage") and r.get("latency_ms") is not None:
                u = r["usage"]
                if turns: turns[-1]["tools"] = wall
                turns.append(dict(lat=r["latency_ms"] / 1000, i=u["input_tokens"], c=u["cached_input_tokens"], o=u["output_tokens"], comp=compacted, tools=0, model=r.get("model")))
                wall, compacted = 0, False
            elif t == "message" and (r.get("message") or {}).get("role") == "assistant" and not r["message"].get("tool_calls") and done_at is None and turns: done_at = len(turns)
        if turns: turns[-1]["tools"] = wall
    if not turns: continue
    lost = dict(late=[0, 0], comp=[0, 0], other=[0, 0])
    for a, b in zip(turns, turns[1:]):
        if b["model"] == a["model"] and b["c"] < 0.7 * a["i"]:
            k = "comp" if b["comp"] else "late" if a["lat"] + a["tools"] > 290 else "other"
            lost[k][0] += 1; lost[k][1] += min(a["i"], b["i"]) - b["c"]
    m, w, o = sum(t["lat"] for t in turns), sum(t["tools"] for t in turns), sum(t["o"] for t in turns)
    written = paid["all"][2]
    print("%-34s %5d %5dm %5dm %5dk %4d/%dk %5dk %6dk | %s" % (os.path.basename(run)[3:-6][:34], len(turns), m / 60, w / 60, o / 1000, helpers[0], helpers[1] / 1000, max(t["i"] for t in turns) / 1000, written / 1000,
          "  ".join("%s %dx %dk" % (k, *v[:1], v[1] / 1000) for k, v in lost.items())))
    if done_at and done_at < len(turns): print("%-34s went on after its first finished answer: %d turns, %.0f min, %dk output (its own checks)" % ("", len(turns) - done_at, sum(t["lat"] + t["tools"] for t in turns[done_at:]) / 60, sum(t["o"] for t in turns[done_at:]) / 1000))
    if sums: print("%-34s compacted %d times; letters in each summary it kept: %s" % ("", len(sums), sums))
    print("%-34s paid calls: %d, of which %s" % ("", paid["all"][0], ", ".join("%d %s with %dk not from cache" % (paid[k][0], name, paid[k][2] / 1000) for k, name in (("sums", "summaries of a shortened history"), ("warm", "to keep the cache"), ("helpers", "by helpers")))))
    big = sorted(turns, key=lambda t: -t["lat"])[:3]
    print("%-34s longest answers: %s" % ("", ", ".join("%.0f min for %dk output" % (t["lat"] / 60, t["o"] / 1000) for t in big)))
    long = [(a["o"], min(max(b["i"] - a["i"], 0), a["o"])) for a, b in zip(turns, turns[1:]) if a["o"] >= 8000 and b["model"] == a["model"] and not b["comp"]]
    wrote, kept = sum(o for o, _ in long), sum(k for _, k in long)
    if long: print("%-34s answers over 8k output: %d with %dk; the next prompt grew by at most %dk of it (%d%%)" % ("", len(long), wrote / 1000, kept / 1000, 100 * kept / wrote))
    tot["wrote"] += wrote; tot["kept"] += kept
    tot["n"] += 1; tot["model"] += m; tot["tools"] += w; tot["out"] += o; tot["long"] += sum(t["lat"] > 300 for t in turns); tot["new"] += written; tot["prompt"] += paid["all"][1]
    for k in ("sums", "warm", "helpers"): tot[k] += paid[k][2]
    for k in lost: tot[k] += lost[k][0]; tot[k + "_tok"] += lost[k][1]
n = max(tot["n"], 1)
print("\naverage of %d runs: model %.1f min, tools %.1f min, output %dk; answers over 5 min: %.1f a run" % (tot["n"], tot["model"] / 60 / n, tot["tools"] / 60 / n, tot["out"] / 1000 / n, tot["long"] / n))
new = max(tot["new"], 1)
parts = [("after more than 5 min", tot["late_tok"]), ("after a shortened history", tot["comp_tok"]), ("other losses", tot["other_tok"]), ("summaries", tot["sums"]), ("keeping the cache", tot["warm"]), ("helpers", tot["helpers"])]
print("not from cache: %d%% of input, %dk a run. Of that: %s, new to the conversation %d%%" % (
    100 * tot["new"] / max(tot["prompt"], 1), tot["new"] / 1000 / n, ", ".join("%s %d%%" % (k, 100 * v / new) for k, v in parts), 100 * (tot["new"] - sum(v for _, v in parts)) / new))
if tot["wrote"]: print("answers over 8k output: at most %d%% of what they held was in the next prompt (thinking that is sent back counts here, dropped thinking doesn't)" % (100 * tot["kept"] / tot["wrote"]))
