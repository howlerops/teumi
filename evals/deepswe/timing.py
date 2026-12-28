"""Where Teumi's time and cache misses went, from the logs of a finished bench run. Reads only; prints numbers and task names.
   python3 evals/deepswe/timing.py [~/teumi-bench/results]"""
import glob, json, os, sys
root = os.path.expanduser(sys.argv[1] if len(sys.argv) > 1 else "~/teumi-bench/results")
P = lambda i, c, o: (4.0 * i + 0.2 * c + 20.0 * o) / 1e6
tot = dict(model=0, tools=0, out=0, usd=0, late=0, late_tok=0, comp=0, comp_tok=0, other=0, other_tok=0, long=0, prompt=0, new=0, n=0)
print("%-34s %5s %6s %6s %6s %5s %6s %6s | %s" % ("task", "turns", "model", "tools", "output", "helper", "peak", "written", "cache lost: after >5 min / after compaction / other"))
for run in sorted(glob.glob(os.path.join(root, "r*-teumi"))):
    turns, helpers, sums = [], [0, 0], []
    for f in sorted(glob.glob(os.path.join(run, "sessions", "teumi", "*.jsonl"))):
        rows = []
        for l in open(f, errors="replace"):
            try: rows.append(json.loads(l))
            except ValueError: pass
        lead = any(r.get("type") == "task" and str(r.get("text", "")).startswith("The project is in the current folder") for r in rows[:3])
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
    written = sum(t["i"] - t["c"] for t in turns)
    print("%-34s %5d %5dm %5dm %5dk %4d/%dk %5dk %6dk | %s" % (os.path.basename(run)[3:-6][:34], len(turns), m / 60, w / 60, o / 1000, helpers[0], helpers[1] / 1000, max(t["i"] for t in turns) / 1000, written / 1000,
          "  ".join("%s %dx %dk" % (k, *v[:1], v[1] / 1000) for k, v in lost.items())))
    if done_at and done_at < len(turns): print("%-34s went on after its first finished answer: %d turns, %.0f min, %dk output (its own checks)" % ("", len(turns) - done_at, sum(t["lat"] + t["tools"] for t in turns[done_at:]) / 60, sum(t["o"] for t in turns[done_at:]) / 1000))
    if sums: print("%-34s compacted %d times; letters in each summary it kept: %s" % ("", len(sums), sums))
    big = sorted(turns, key=lambda t: -t["lat"])[:3]
    print("%-34s longest answers: %s" % ("", ", ".join("%.0f min for %dk output" % (t["lat"] / 60, t["o"] / 1000) for t in big)))
    tot["n"] += 1; tot["model"] += m; tot["tools"] += w; tot["out"] += o; tot["long"] += sum(t["lat"] > 300 for t in turns); tot["new"] += written; tot["prompt"] += sum(t["i"] for t in turns)
    for k in lost: tot[k] += lost[k][0]; tot[k + "_tok"] += lost[k][1]
n = max(tot["n"], 1)
print("\naverage of %d runs: model %.1f min, tools %.1f min, output %dk; answers over 5 min: %.1f a run" % (tot["n"], tot["model"] / 60 / n, tot["tools"] / 60 / n, tot["out"] / 1000 / n, tot["long"] / n))
print("not from cache: %d%% of input. Of that, lost after more than 5 min %d%%, after a compaction %d%%, other losses %d%%, really new %d%%" % (
    100 * tot["new"] / max(tot["prompt"], 1), *(100 * tot[k + "_tok"] / max(tot["new"], 1) for k in ("late", "comp", "other")), 100 * (tot["new"] - tot["late_tok"] - tot["comp_tok"] - tot["other_tok"]) / max(tot["new"], 1)))
