"""What Teumi and oh-my-pi did step by step in a finished bench run: tool time by kind, repeated work, extra rounds, helpers.
Reads only. Prints counts, minutes, tool and program names and task names; no code, no answers.
   python3 evals/deepswe/steps.py [~/teumi-bench/results]"""
import collections, glob, json, os, re, sys
from datetime import datetime
root = os.path.expanduser(sys.argv[1] if len(sys.argv) > 1 else "~/teumi-bench/results")
C = collections.Counter
ROUNDS = (("Before you finish: these places", "shortcuts"), ("Spec check:", "spec check"), ("Before finishing: silently", "self-check"),
          ("An independent review", "review"), ("The verification command failed", "verify failed"), ("Verification passed", "verify passed"))
TESTS = re.compile(r"\b(pytest|vitest|jest|mocha|tox|nox|unittest|go test|cargo (?:test|nextest)|(?:npm|pnpm|yarn|bun)(?: run)? [\w:.-]*test[\w:.-]*|make [\w-]*test)\b")
BUILD = re.compile(r"\b(tsc|go (?:build|vet)|cargo (?:build|check|clippy)|mypy|pyright|ruff|eslint|biome|prettier|gofmt|golangci-lint|make|(?:npm|pnpm|yarn|bun)(?: run)? [\w:.-]*(?:build|lint|type|check)[\w:.-]*)\b")
def kind(cmd):
    if TESTS.search(cmd): return "tests"
    if BUILD.search(cmd): return "build/lint"
    if re.search(r"\bgit\b", cmd): return "git"
    if re.search(r"\b(rg|grep|sed -n|cat|head|tail|ls|find|wc|tree)\b", cmd): return "look"
    if re.search(r"\b(python3?|node|tsx|deno|bun)\b", cmd): return "script"
    return "other"
def rows(f):
    for l in open(f, errors="replace"):
        try: yield json.loads(l)
        except ValueError: pass
def when(s): return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
def show(title, cnt, mins, chars=None, n=9):
    print("   %-22s %s" % (title, ", ".join("%s %dx %.1fm%s" % (k, cnt[k], mins[k] / 60, " %dk" % (chars[k] / 4000) if chars and chars[k] > 4000 else "") for k in sorted(cnt, key=lambda k: (-mins[k], -cnt[k]))[:n])))
total = {a: dict(cnt=C(), mins=C(), chars=C(), n=0, back=0, again=0, solo=0, calls=0, elapsed=0) for a in ("teumi", "omp")}
def tally(agent, calls, turns):
    """calls: [(turn, name, args, seconds)] in order"""
    t = total[agent]; cnt, mins, chars, seen, cmds = C(), C(), C(), {}, C()
    edits = back = again = 0
    for turn, name, args, secs in calls:
        k = name
        if name == "bash":
            cmd = str(args.get("command", "")); k = "bash:" + kind(cmd); key = (cmd, edits)
            if key in cmds: again += 1
            cmds[key] += 1
        elif re.search("edit|write|patch", name): edits += 1
        elif name == "read":
            p = re.split(r"[:#]", str(args.get("path") or args.get("file_path") or ""))[0]
            if p in seen: back += 1
            seen[p] = turn
        cnt[k] += 1; mins[k] += secs; chars[k] += len(json.dumps(args))
    per = C(c[0] for c in calls)
    t["n"] += 1; t["back"] += back; t["again"] += again; t["calls"] += len(calls); t["solo"] += sum(1 for v in per.values() if v == 1)
    for a, b in (("cnt", cnt), ("mins", mins), ("chars", chars)): t[a].update(b)
    return cnt, mins, chars, back, again, per
for run in sorted(glob.glob(os.path.join(root, "r*-teumi"))):
    lead, kids = None, []
    for f in sorted(glob.glob(os.path.join(run, "sessions", "teumi", "**", "*.jsonl"), recursive=True)):
        rs = list(rows(f))
        if any(r.get("type") == "task" and str(r.get("text", "")).startswith("The project is in the current folder") for r in rs[:3]): lead = rs
        elif rs: kids.append(rs)
    if not lead: continue
    calls, names, turn, rounds, asked, plans = [], {}, 0, [], None, 0
    use = C(); extra = C()
    for r in lead:
        t = r.get("type")
        if t == "turn_trace":
            turn += 1
            if asked: rounds.append([asked, turn, 0, 0]); asked = None
            if rounds: rounds[-1][2] += (r.get("latency_ms") or 0) / 1000; rounds[-1][3] += (r.get("usage") or {}).get("output_tokens", 0)
        elif t == "usage":
            u = r["usage"]; use["in"] += u["input_tokens"] - u["cached_input_tokens"]; use["out"] += u["output_tokens"]
        elif t == "message":
            m = r["message"]
            if m.get("role") == "assistant":
                for c in m.get("tool_calls") or []: names[c["id"]] = (turn, c["name"], c.get("arguments") or {})
            elif m.get("role") == "user":
                for start, label in ROUNDS:
                    if str(m.get("content", "")).startswith(start): asked = label
        elif t == "tool_result" and r.get("call_id") in names:
            timing = ((r["outcome"].get("meta") or {}).get("timing") or {})
            s = timing.get("wall_us", 0) / 1e6
            calls.append(names.pop(r["call_id"]) + (s,))
            if rounds: extra[rounds[-1][0]] += s
    print("\n%s: %d turns, %d tool calls" % (os.path.basename(run)[3:], turn, len(calls)))
    cnt, mins, chars, back, again, per = tally("teumi", calls, turn)
    show("tools (count, minutes)", cnt, mins, chars)
    slow = sorted(calls, key=lambda c: -c[3])[:4]
    print("   slowest calls          %s" % ", ".join("%s %.1fm" % (n if n != "bash" else "bash:" + kind(str(a.get("command", ""))), s / 60) for _, n, a, s in slow))
    print("   files read again %d, same command again with no edit between %d, turns with a single call %d of %d" % (back, again, sum(1 for v in per.values() if v == 1), len(per)))
    for label, at, lat, out in rounds: print("   extra round            %s from turn %d: model %.1fm, %dk output, tools %.1fm" % (label, at, lat / 60, out / 1000, extra[label] / 60))
    hs = C()
    for rs in kids:
        m = next((r.get("model") for r in rs if r.get("type") == "turn_trace"), "?")
        hs[m, "sessions"] += 1; hs[m, "turns"] += sum(r.get("type") == "turn_trace" for r in rs)
        for r in rs:
            if r.get("type") == "turn_trace": hs[m, "secs"] += (r.get("latency_ms") or 0) / 1000
            if r.get("type") == "usage": u = r["usage"]; hs[m, "in"] += u["input_tokens"] - u["cached_input_tokens"]; hs[m, "out"] += u["output_tokens"]
    for m in sorted({k[0] for k in hs}, key=str): print("   helpers on %-12s %d sessions, %d turns, model %.1fm, %dk new input, %dk output" % (m, hs[m, "sessions"], hs[m, "turns"], hs[m, "secs"] / 60, hs[m, "in"] / 1000, hs[m, "out"] / 1000))
    print("   all calls of the lead  %dk new input, %dk output (this counts summaries of shortened history too)" % (use["in"] / 1000, use["out"] / 1000))
for run in sorted(glob.glob(os.path.join(root, "r*-omp"))):
    calls, turn, open_, first, last, ntext = [], 0, {}, None, None, 0
    for f in sorted(glob.glob(os.path.join(run, "sessions", "*.jsonl"))):
        for r in rows(f):
            m = r.get("message") or {}
            if r.get("type") != "message": continue
            ts = when(r["timestamp"]); first = first or ts; last = ts
            if m.get("role") == "assistant":
                turn += 1
                for c in m.get("content") or []:
                    if c.get("type") == "toolCall": open_[c["id"]] = (turn, c["name"], c.get("arguments") or {}, ts)
            elif m.get("role") == "toolResult" and m.get("toolCallId") in open_:
                t, n, a, at = open_.pop(m["toolCallId"]); w = (m.get("details") or {}).get("wallTimeMs")
                calls.append((t, n, a, w / 1000 if isinstance(w, (int, float)) else max(ts - at, 0)))
    if not calls: continue
    print("\n%s: %d turns, %d tool calls" % (os.path.basename(run)[3:], turn, len(calls)))
    cnt, mins, chars, back, again, per = tally("omp", calls, turn); show("tools (count, minutes)", cnt, mins, chars)
    print("   files read again %d, same command again with no edit between %d, turns with a single call %d of %d" % (back, again, sum(1 for v in per.values() if v == 1), len(per)))
print("\nAverage of a run (count, minutes, thousand tokens written in the call)")
for a, t in total.items():
    n = t["n"]
    if n: print(" %-6s %d runs, %.0f calls, read again %.1f, command again %.1f, single-call turns %.1f\n        %s" % (a, n, t["calls"] / n, t["back"] / n, t["again"] / n, t["solo"] / n,
        ", ".join("%s %.1fx %.1fm %.1fk" % (k, t["cnt"][k] / n, t["mins"][k] / 60 / n, t["chars"][k] / 4000 / n) for k in sorted(t["cnt"], key=lambda k: (-t["mins"][k], -t["cnt"][k]))[:16])))
