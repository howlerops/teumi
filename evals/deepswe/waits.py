"""How the shell commands of each turn lined up in a finished bench run, for Teumi and oh-my-pi. Reads only.
Prints task names, counts, seconds and the kind of each command; no command, no code, no answer.
   python3 evals/deepswe/waits.py [~/teumi-bench/results]"""
import collections, glob, hashlib, json, os, re, sys
from datetime import datetime
root = os.path.expanduser(sys.argv[1] if len(sys.argv) > 1 else "~/teumi-bench/results")
TESTS = re.compile(r"\b(pytest|vitest|jest|mocha|tox|unittest|go test|cargo (?:test|nextest)|(?:npm|pnpm|yarn|bun)(?: run| -\S+(?: \S+)?)* test[\w:.-]*|make [\w-]*test)\b")
CHECKS = re.compile(r"\b(go vet|cargo (?:check|clippy)|mypy|pyright|ruff|flake8|eslint|tsc)\b")
BUILD = re.compile(r"\b(go build|cargo build|make|(?:npm|pnpm|yarn|bun)(?: run)? [\w:.-]*build[\w:.-]*)\b")
def rows(f):
    for l in open(f, errors="replace"):
        try: yield json.loads(l)
        except ValueError: pass
def when(s): return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
def text(o): return o if isinstance(o, str) else "".join(b.get("text", "") for b in o if isinstance(b, dict)) if isinstance(o, list) else ""
def kind(cmd):
    if re.match(r"\s*wait\b", cmd): return "wait"
    k = "test" if TESTS.search(cmd) else "check" if CHECKS.search(cmd) else "build" if BUILD.search(cmd) else "script" if re.search(r"\b(python3?|node|sh|bash|go run|cargo run)\b|\./\w", cmd) else "git" if re.search(r"\bgit\b", cmd) else "look"
    return k + "".join(n for n, p in (("+file", r"<<|>\s*[\w$/.\"]"), ("+loop", r"\b(for|while|until)\b"), ("+sleep", r"\bsleep\b"), ("+kill", r"\bp?kill"), ("+limit", r"\btimeout \d|ulimit")) if re.search(p, re.sub(r"\d?>&\d|&?\d?>\s*/dev/null", "", cmd)))
def back(t):
    m = re.search(r"silent for (\d+) s, with no CPU|silent for the last (\d+) s", t)
    if m: return " given back after silence"
    if "at work, but silent for" in t: return " given back, busy"
    if re.search(r"still running after \d+ (?:ms|s)", t): return " given back at its limit"
    if "started in the background as" in t: return " started in background"
    if "proc://" in t: return " in background"
    return ""
def teumi(run):
    for f in sorted(glob.glob(os.path.join(run, "sessions", "teumi", "*.jsonl"))):
        rs = list(rows(f))
        if any(r.get("type") == "task" and str(r.get("text", "")).startswith("The project is in the current folder") for r in rs[:3]): break
    else: return [], []
    names, calls, notes, turn = {}, [], [], 0
    for r in rs:
        t = r.get("type")
        if t == "message":
            m = r["message"]
            if m.get("role") == "assistant" and m.get("tool_calls"):
                turn += 1
                for c in m["tool_calls"]: names[c["id"]] = (turn, c["name"], c.get("arguments") or {})
            elif m.get("role") == "user":
                n = re.match(r"\[background command (bg\d+) (finished|ended by a signal|stopped)\D*(?:exit code: (\d+))?.*?after (\d+)s", str(m.get("content", "")))
                if n: notes.append("%s %s%s after %s s, told in turn %d" % (n[1], n[2], " with exit " + n[3] if n[3] else "", n[4], turn))
        elif t == "tool_result" and r.get("call_id") in names:
            o = r.get("outcome") or {}
            calls.append(names.pop(r["call_id"]) + (((o.get("meta") or {}).get("timing") or {}).get("wall_us", 0) / 1e6, text(o.get("content"))))
    return calls, notes
def omp(run):
    open_, calls, turn = {}, [], 0
    for f in sorted(glob.glob(os.path.join(run, "sessions", "*.jsonl"))):
        for r in rows(f):
            if r.get("type") != "message": continue
            m, ts = r.get("message") or {}, when(r["timestamp"])
            if m.get("role") == "assistant":
                cs = [c for c in m.get("content") or [] if c.get("type") == "toolCall"]
                turn += bool(cs)
                for c in cs: open_[c["id"]] = (turn, c["name"], c.get("arguments") or {}, ts)
            elif m.get("role") == "toolResult" and m.get("toolCallId") in open_:
                t, n, a, at = open_.pop(m["toolCallId"]); w = (m.get("details") or {}).get("wallTimeMs")
                calls.append((t, n, a, w / 1000 if isinstance(w, (int, float)) else max(ts - at, 0), text(m.get("content"))))
    return calls, []
def line_up(calls, side_by_side):
    """Seconds of one turn when the calls that Teumi lets overlap run at once (crates/teumi-core/src/shell_class.rs, roughly)."""
    total = wave = 0
    first = True; ran = tests = False  # in the wave so far
    for _, n, a, s, _ in calls:
        k = "script" if a.get("independent") is True else kind(str(a.get("command", ""))) if n == "bash" else "look" if n in ("read", "grep", "glob") else "edit"
        base, marks = k.split("+")[0], k.split("+")[1:]
        if side_by_side or a.get("independent") is True: known = base in ("look", "check", "test", "script") and "kill" not in marks
        else: known = base in ("look", "check", "test") and not marks
        alone = not known or (base == "look" and ran) or (base == "test" and tests and not side_by_side)
        if alone or first: total += wave; wave, ran, tests = 0, False, False
        wave = max(wave, s); first = not known
        ran |= base in ("test", "script"); tests |= base == "test"
    return total + wave
def patch(run):
    t = c = 0; test = False
    for f in glob.glob(os.path.join(run, "change.diff")):
        for l in open(f, errors="replace"):
            if l.startswith("diff --git "): test = bool(re.search(r"test|spec|fixtures", l.split(" b/")[-1], re.I))
            elif l.startswith("+") and not l.startswith("+++"): t += test; c += not test
    return t, c
total = collections.defaultdict(lambda: [0] * 6)
for run in sorted(glob.glob(os.path.join(root, "r*-teumi")) + glob.glob(os.path.join(root, "r*-omp"))):
    agent = run.rsplit("-", 1)[1]; calls, notes = (teumi if agent == "teumi" else omp)(run)
    if not calls: continue
    per = collections.OrderedDict()
    for c in calls: per.setdefault(c[0], []).append(c)
    added, longest = sum(c[3] for c in calls), sum(max(c[3] for c in cs) for cs in per.values())
    new, all_ = (sum(line_up(cs, r) for cs in per.values()) for r in (False, True))
    runs = [(hashlib.sha1(re.sub(r"\s+|\| *(tail|head|grep).*", " ", str(c[2].get("command", ""))).encode()).hexdigest()[:4], c[3]) for c in calls if c[1] == "bash" and kind(str(c[2].get("command", ""))).startswith("test")]
    long = [r for r in runs if r[1] >= 60]
    tl, cl = patch(run)
    print("\n%s: %d calls in %d turns | tool minutes: one by one %.1f, longest of each turn %.1f, with the new rule %.1f, with commands side by side %.1f" % (os.path.basename(run)[3:], len(calls), len(per), added / 60, longest / 60, new / 60, all_ / 60))
    print("  test runs %d (%.1f min), different ones %d, of 60 s or more %d (%.1f min) | called independent %d | lines added: tests %d, other %d" % (len(runs), sum(r[1] for r in runs) / 60, len({r[0] for r in runs}), len(long), sum(r[1] for r in long) / 60, sum(c[2].get("independent") is True for c in calls), tl, cl))
    for t, cs in per.items():
        if sum(c[3] for c in cs) >= 40 or (len(cs) > 1 and sum(c[3] for c in cs) - max(c[3] for c in cs) >= 10):
            print("  turn %d: %s" % (t, " | ".join("%s %.0fs%s%s" % (kind(str(c[2].get("command", ""))) if c[1] == "bash" else c[1], c[3], (" independent" if c[2].get("independent") is True else "") + (" (limit %d s)" % (c[2]["timeout_ms"] / 1000) if isinstance(c[2].get("timeout_ms"), (int, float)) else ""), back(c[4])) for c in cs)))
    for n in notes: print("  " + n)
    for i, v in enumerate((added, longest, new, all_, tl, cl)): total[agent][i] += v
print()
for a, v in total.items(): print("%s in all: tool minutes one by one %.1f, longest of each turn %.1f, new rule %.1f, side by side %.1f; lines added: tests %d, other %d" % (a, *(x / 60 for x in v[:4]), *v[4:]))
