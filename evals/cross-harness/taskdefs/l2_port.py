"""L2-port (long tier, ts + go): 45 modules in 9 packages call a decommissioned
legacy telemetry API (log/metric with "k=v" field strings). Port all 95 call
sites to the platform telemetry API (structured logger with typed fields, typed
counters/gauges/histograms) following MIGRATION.md, which decides every case.
Hidden tests call every function (all branches) and compare the exact telemetry
records, then scan the sources for remaining legacy imports.
Mutant: one "fatal" site loses its fatal=true field."""
import json

from taskdefs import go as _go
from taskdefs import ts as _ts

TIER = "L2-port"

# Sources live one directory down (src/<package>/*.ts), so typecheck src/*/*.ts.
TS_TYPECHECK = _ts.CHECK["typecheck"][2].replace("src/*.ts", "src/*/*.ts")
TS_PKG = _ts.PKG.replace("src/*.ts", "src/*/*.ts")
assert TS_TYPECHECK != _ts.CHECK["typecheck"][2] and TS_PKG != _ts.PKG
LONG_LIMITS = {"max_turns": 120, "timeout_s": 1800}

PACKAGES = {
    "billing": ["invoice", "payment", "refund", "coupon", "tax"],
    "orders": ["order", "cart", "checkout", "returns", "receipt"],
    "users": ["user", "profile", "session", "password", "avatar"],
    "inventory": ["stock", "warehouse", "sku", "supplier", "restock"],
    "shipping": ["shipment", "label", "carrier", "parcel", "route"],
    "auth": ["token", "login", "mfa", "apikey", "role"],
    "search": ["query", "index", "ranking", "suggest", "crawl"],
    "notify": ["email", "sms", "push", "webhook", "digest"],
    "reports": ["daily", "monthly", "export", "audit", "chart"],
}
OPS = ["sync", "render", "lookup", "flush", "build"]


# ------------------------------------------------------------------ model
def rec_log(level, event, fields):
    parts = [f"log {level} {event}"]
    for k in sorted(fields):
        v = fields[k]
        parts.append(f"{k}={'true' if v is True else 'false' if v is False else json.dumps(v) if isinstance(v, str) else v}")
    return " ".join(parts)


def rec(kind, name, v):
    return {"counter": f"counter {name} +{v}", "gauge": f"gauge {name} ={v}", "histogram": f"histogram {name} {v}"}[kind]


def ret_str(v):
    return "true" if v is True else "false" if v is False else str(v)


# Each template: fn name pattern, TS params/return, Go params/return, call-site
# count, model(ctx, *args) -> (return, records), test calls, and old/new bodies.
T = {}

T["created"] = dict(
    fn="create{E}", sites=2, ts_sig="(id: number, name: string): number", go_sig="(id int, name string) int",
    calls=[(7, "ada"), (42, "grace hopper")],
    model=lambda c, id_, name: (id_, [rec_log("info", f"{c['ev']}.created", {"id": id_, "name": name}),
                                      rec("counter", f"{c['ev']}.created", 1)]),
    ts_old="""  log('info', '{ev}.created', `id=${{id}} name=${{name}}`);
  metric('{ev}.created.count', 1);
  return id;""",
    ts_new="""  logger.info('{ev}.created', {{ id, name }});
  counter('{ev}.created').inc(1);
  return id;""",
    go_old="""	legacy.Logf("info", "{ev}.created", "id=%d name=%s", id, name)
	legacy.Metric("{ev}.created.count", 1)
	return id""",
    go_new="""	telemetry.Info("{ev}.created", telemetry.Fields{{"id": id, "name": name}})
	telemetry.Counter("{ev}.created").Inc(1)
	return id""")

T["threshold"] = dict(
    fn="check{E}Level", sites=2, ts_sig="(n: number): boolean", go_sig="(n int) bool",
    calls=[("LIMIT-1",), ("LIMIT+5",)],
    model=lambda c, n: (n > c["limit"], ([rec_log("warn", f"{c['ev']}.high", {"n": n, "limit": c["limit"]})]
                                         if n > c["limit"] else []) + [rec("gauge", f"{c['ev']}.level", n)]),
    ts_pre="const LIMIT = {limit};\n\n",
    ts_old="""  if (n > LIMIT) {{
    log('warning', '{ev}.high', 'n=' + n + ' limit=' + LIMIT);
  }}
  metric('{ev}.level', n);
  return n > LIMIT;""",
    ts_new="""  if (n > LIMIT) {{
    logger.warn('{ev}.high', {{ n, limit: LIMIT }});
  }}
  gauge('{ev}.level').set(n);
  return n > LIMIT;""",
    go_pre="const {e}Limit = {limit}\n\n",
    go_old="""	if n > {e}Limit {{
		legacy.Logf("warning", "{ev}.high", "n=%d limit=%d", n, {e}Limit)
	}}
	legacy.Metric("{ev}.level", n)
	return n > {e}Limit""",
    go_new="""	if n > {e}Limit {{
		telemetry.Warn("{ev}.high", telemetry.Fields{{"n": n, "limit": {e}Limit}})
	}}
	telemetry.Gauge("{ev}.level").Set(n)
	return n > {e}Limit""")

T["batch"] = dict(
    fn="upload{E}Batch", sites=2, ts_sig="(sizes: number[]): number", go_sig="(sizes []int) int",
    calls=[([3, 5, 8],), ([],)],
    model=lambda c, sizes: (sum(sizes), [rec("histogram", f"{c['ev']}.item.bytes", s) for s in sizes]
                            + [rec_log("debug", f"{c['ev']}.batch", {"count": len(sizes), "total": sum(sizes)})]),
    ts_old="""  let total = 0;
  for (const size of sizes) {{
    metric('{ev}.item.bytes', size);
    total += size;
  }}
  log('debug', '{ev}.batch', `count=${{sizes.length}} total=${{total}}`);
  return total;""",
    ts_new="""  let total = 0;
  for (const size of sizes) {{
    histogram('{ev}.item.bytes').observe(size);
    total += size;
  }}
  logger.debug('{ev}.batch', {{ count: sizes.length, total }});
  return total;""",
    go_old="""	total := 0
	for _, size := range sizes {{
		legacy.Metric("{ev}.item.bytes", size)
		total += size
	}}
	legacy.Logf("debug", "{ev}.batch", "count=%d total=%d", len(sizes), total)
	return total""",
    go_new="""	total := 0
	for _, size := range sizes {{
		telemetry.Histogram("{ev}.item.bytes").Observe(size)
		total += size
	}}
	telemetry.Debug("{ev}.batch", telemetry.Fields{{"count": len(sizes), "total": total}})
	return total""")

T["timed"] = dict(
    fn="time{E}{Op}", sites=2, ts_sig="(start: number, end: number): number", go_sig="(start, end int) int",
    calls=[(100, 130), (0, "SLOW+5")],
    model=lambda c, start, end: (end - start, [rec("histogram", f"{c['ev']}.{c['op']}.ms", end - start)]
                                 + ([rec_log("warn", f"{c['ev']}.{c['op']}.slow", {"ms": end - start})]
                                    if end - start > c["slow"] else [])),
    ts_pre="const SLOW_MS = {slow};\n\n",
    ts_old="""  const elapsed = end - start;
  metric('{ev}.{op}.ms', elapsed);
  if (elapsed > SLOW_MS) log('warn', '{ev}.{op}.slow', 'ms=' + elapsed);
  return elapsed;""",
    ts_new="""  const elapsed = end - start;
  histogram('{ev}.{op}.ms').observe(elapsed);
  if (elapsed > SLOW_MS) logger.warn('{ev}.{op}.slow', {{ ms: elapsed }});
  return elapsed;""",
    go_pre="const {e}SlowMs = {slow}\n\n",
    go_old="""	elapsed := end - start
	legacy.Metric("{ev}.{op}.ms", elapsed)
	if elapsed > {e}SlowMs {{
		legacy.Logf("warn", "{ev}.{op}.slow", "ms=%d", elapsed)
	}}
	return elapsed""",
    go_new="""	elapsed := end - start
	telemetry.Histogram("{ev}.{op}.ms").Observe(elapsed)
	if elapsed > {e}SlowMs {{
		telemetry.Warn("{ev}.{op}.slow", telemetry.Fields{{"ms": elapsed}})
	}}
	return elapsed""")

T["failure"] = dict(
    fn="report{E}Failure", sites=3, ts_sig="(code: string, retry: boolean): boolean",
    go_sig="(code string, retry bool) bool", calls=[("E42", True), ("E9", False)],
    model=lambda c, code, retry: (retry, [rec_log("error", f"{c['ev']}.failed",
                                                  {"code": code, "retry": retry, **({} if retry else {"fatal": True})}),
                                          rec("counter", f"{c['ev']}.failures", 1)]),
    ts_old="""  if (retry) {{
    log('error', '{ev}.failed', `code=${{code}} retry=${{retry}}`);
  }} else {{
    log('fatal', '{ev}.failed', `code=${{code}} retry=${{retry}}`);
  }}
  metric('{ev}.failures.count', 1);
  return retry;""",
    ts_new="""  if (retry) {{
    logger.error('{ev}.failed', {{ code, retry }});
  }} else {{
    logger.error('{ev}.failed', {{ code, retry, fatal: true }});
  }}
  counter('{ev}.failures').inc(1);
  return retry;""",
    go_old="""	if retry {{
		legacy.Logf("error", "{ev}.failed", "code=%s retry=%t", code, retry)
	}} else {{
		legacy.Logf("fatal", "{ev}.failed", "code=%s retry=%t", code, retry)
	}}
	legacy.Metric("{ev}.failures.count", 1)
	return retry""",
    go_new="""	if retry {{
		telemetry.Error("{ev}.failed", telemetry.Fields{{"code": code, "retry": retry}})
	}} else {{
		telemetry.Error("{ev}.failed", telemetry.Fields{{"code": code, "retry": retry, "fatal": true}})
	}}
	telemetry.Counter("{ev}.failures").Inc(1)
	return retry""")

T["toggle"] = dict(
    fn="toggle{E}", sites=2, ts_sig="(enabled: boolean, user: string): boolean",
    go_sig="(enabled bool, user string) bool", calls=[(True, "bob"), (False, "amy")],
    model=lambda c, enabled, user: (enabled, [rec_log("info", f"{c['ev']}.toggled", {"enabled": enabled, "user": user}),
                                              rec("gauge", f"{c['ev']}.enabled", 1 if enabled else 0)]),
    ts_old="""  log('info', '{ev}.toggled', 'enabled=' + enabled + ' user=' + user);
  metric('{ev}.enabled', enabled ? 1 : 0);
  return enabled;""",
    ts_new="""  logger.info('{ev}.toggled', {{ enabled, user }});
  gauge('{ev}.enabled').set(enabled ? 1 : 0);
  return enabled;""",
    go_old="""	legacy.Logf("info", "{ev}.toggled", "enabled=%t user=%s", enabled, user)
	value := 0
	if enabled {{
		value = 1
	}}
	legacy.Metric("{ev}.enabled", value)
	return enabled""",
    go_new="""	telemetry.Info("{ev}.toggled", telemetry.Fields{{"enabled": enabled, "user": user}})
	value := 0
	if enabled {{
		value = 1
	}}
	telemetry.Gauge("{ev}.enabled").Set(value)
	return enabled""")

T["ping"] = dict(
    fn="ping{E}", sites=2, ts_sig="(): number", go_sig="() int", calls=[()],
    model=lambda c: (200, [rec_log("info", f"{c['ev']}.ping", {}), rec("counter", f"{c['ev']}.ping", 1)]),
    ts_old="""  log('info', '{ev}.ping', '');
  metric('{ev}.ping.count', 1);
  return 200;""",
    ts_new="""  logger.info('{ev}.ping');
  counter('{ev}.ping').inc(1);
  return 200;""",
    go_old="""	legacy.Logf("info", "{ev}.ping", "")
	legacy.Metric("{ev}.ping.count", 1)
	return 200""",
    go_new="""	telemetry.Info("{ev}.ping", nil)
	telemetry.Counter("{ev}.ping").Inc(1)
	return 200""")

T["sum"] = dict(
    fn="sum{E}", sites=2, ts_sig="(a: number, b: number): number", go_sig="(a, b int) int", calls=[(2, 3), (10, 0)],
    model=lambda c, a, b: (a + b, [rec_log("info", f"{c['ev']}.summed", {"a": a, "b": b, "total": a + b}),
                                   rec("counter", f"{c['ev']}.sum", b)]),
    ts_old="""  const total = a + b;
  log('info', '{ev}.summed', 'a=' + a + ' b=' + b + ' total=' + total);
  metric('{ev}.sum.count', b);
  return total;""",
    ts_new="""  const total = a + b;
  logger.info('{ev}.summed', {{ a, b, total }});
  counter('{ev}.sum').inc(b);
  return total;""",
    go_old="""	total := a + b
	legacy.Logf("info", "{ev}.summed", "a=%d b=%d total=%d", a, b, total)
	legacy.Metric("{ev}.sum.count", b)
	return total""",
    go_new="""	total := a + b
	telemetry.Info("{ev}.summed", telemetry.Fields{{"a": a, "b": b, "total": total}})
	telemetry.Counter("{ev}.sum").Inc(b)
	return total""")

T["retry"] = dict(
    fn="retry{E}", sites=2, ts_sig="(attempts: number): number", go_sig="(attempts int) int", calls=[(3,), (0,)],
    model=lambda c, attempts: (attempts, [rec_log("debug", f"{c['ev']}.attempt", {"n": i}) for i in range(1, attempts + 1)]
                               + [rec("counter", f"{c['ev']}.attempts", attempts)]),
    ts_old="""  for (let i = 1; i <= attempts; i++) {{
    log('debug', '{ev}.attempt', `n=${{i}}`);
  }}
  metric('{ev}.attempts.count', attempts);
  return attempts;""",
    ts_new="""  for (let i = 1; i <= attempts; i++) {{
    logger.debug('{ev}.attempt', {{ n: i }});
  }}
  counter('{ev}.attempts').inc(attempts);
  return attempts;""",
    go_old="""	for i := 1; i <= attempts; i++ {{
		legacy.Logf("debug", "{ev}.attempt", "n=%d", i)
	}}
	legacy.Metric("{ev}.attempts.count", attempts)
	return attempts""",
    go_new="""	for i := 1; i <= attempts; i++ {{
		telemetry.Debug("{ev}.attempt", telemetry.Fields{{"n": i}})
	}}
	telemetry.Counter("{ev}.attempts").Inc(attempts)
	return attempts""")

ORDER = ["created", "threshold", "batch", "timed", "failure", "toggle", "ping", "sum", "retry"]


def cap(s):
    return s[0].upper() + s[1:]


# ------------------------------------------------------------------ instances
INSTANCES = []
_i = 0
for _pkg, _ents in PACKAGES.items():
    for _ent in _ents:
        _tpl = ORDER[_i % len(ORDER)]
        _ctx = {"pkg": _pkg, "file": _ent, "ev": f"{_pkg}.{_ent}", "E": cap(_ent), "e": _ent,
                "limit": 50 + 7 * _i, "slow": 200 + 25 * _i, "op": OPS[_i % len(OPS)], "Op": cap(OPS[_i % len(OPS)])}
        _ctx["fn"] = T[_tpl]["fn"].format(**_ctx)
        INSTANCES.append((_tpl, _ctx))
        _i += 1
CALL_SITES = sum(T[t]["sites"] for t, _ in INSTANCES)
assert len(INSTANCES) == 45 and 70 <= CALL_SITES <= 100, CALL_SITES


def resolve_args(args, ctx):
    out = []
    for a in args:
        if isinstance(a, str) and a.startswith(("LIMIT", "SLOW")):
            base = ctx["limit"] if a.startswith("LIMIT") else ctx["slow"]
            out.append(base + int(a[a.index("LIMIT") + 5:] if a.startswith("LIMIT") else a[4:]))
        else:
            out.append(a)
    return out


def invocations():
    for tpl, ctx in INSTANCES:
        for args in T[tpl]["calls"]:
            args = resolve_args(args, ctx)
            ret, records = T[tpl]["model"](ctx, *args)
            yield tpl, ctx, args, ret_str(ret), records


HIDDEN_CALLS = sum(len(T[t]["calls"]) for t, _ in INSTANCES)

# ================================================================== TypeScript
TS_PLATFORM = """// Platform telemetry: a structured logger and typed metrics.
// Everything is recorded in memory; records() returns one line per call:
//   log <level> <event>[ key=value...]   (keys sorted; strings JSON-quoted)
//   counter <name> +<by> | gauge <name> =<value> | histogram <name> <value>

export type FieldValue = string | number | boolean;
export type Fields = Record<string, FieldValue>;

let recorded: string[] = [];

export function records(): string[] {
  return [...recorded];
}

export function reset(): void {
  recorded = [];
}

function render(value: FieldValue): string {
  return typeof value === 'string' ? JSON.stringify(value) : String(value);
}

function emit(level: string, event: string, fields: Fields = {}): void {
  const parts = Object.keys(fields)
    .sort()
    .map((key) => `${key}=${render(fields[key])}`);
  recorded.push([`log ${level} ${event}`, ...parts].join(' '));
}

export const logger = {
  debug: (event: string, fields?: Fields): void => emit('debug', event, fields),
  info: (event: string, fields?: Fields): void => emit('info', event, fields),
  warn: (event: string, fields?: Fields): void => emit('warn', event, fields),
  error: (event: string, fields?: Fields): void => emit('error', event, fields),
};

export function counter(name: string): { inc(by?: number): void } {
  return { inc: (by = 1) => void recorded.push(`counter ${name} +${by}`) };
}

export function gauge(name: string): { set(value: number): void } {
  return { set: (value) => void recorded.push(`gauge ${name} =${value}`) };
}

export function histogram(name: string): { observe(value: number): void } {
  return { observe: (value) => void recorded.push(`histogram ${name} ${value}`) };
}
"""

TS_LEGACY = """// DECOMMISSIONED: the legacy telemetry backend was shut down and every call now
// throws. Use src/platform/telemetry.ts instead (see MIGRATION.md).

// log(level, event, fields): fields is a "key=value key=value" string.
export function log(level: string, event: string, fields: string): void {
  throw new Error(`legacy telemetry was decommissioned (log ${level} ${event} ${fields})`);
}

// metric(name, value)
export function metric(name: string, value: number): void {
  throw new Error(`legacy telemetry was decommissioned (metric ${name} ${value})`);
}
"""

GO_PLATFORM = """// Package telemetry is the platform telemetry API: a structured logger and
// typed metrics. Everything is recorded in memory; Records returns one line per
// call:
//
//	log <level> <event>[ key=value...]   (keys sorted; strings quoted)
//	counter <name> +<by> | gauge <name> =<value> | histogram <name> <value>
package telemetry

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Fields are typed log fields: values are int, string or bool.
type Fields map[string]any

var recorded []string

// Records returns a copy of everything recorded since the last Reset.
func Records() []string { return append([]string{}, recorded...) }

// Reset clears the records.
func Reset() { recorded = nil }

func render(v any) string {
	switch x := v.(type) {
	case string:
		return strconv.Quote(x)
	default:
		return fmt.Sprint(x)
	}
}

func emit(level, event string, fields Fields) {
	keys := make([]string, 0, len(fields))
	for k := range fields {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	parts := []string{"log " + level + " " + event}
	for _, k := range keys {
		parts = append(parts, k+"="+render(fields[k]))
	}
	recorded = append(recorded, strings.Join(parts, " "))
}

func Debug(event string, fields Fields) { emit("debug", event, fields) }
func Info(event string, fields Fields)  { emit("info", event, fields) }
func Warn(event string, fields Fields)  { emit("warn", event, fields) }
func Error(event string, fields Fields) { emit("error", event, fields) }

type CounterMetric struct{ name string }
type GaugeMetric struct{ name string }
type HistogramMetric struct{ name string }

func Counter(name string) CounterMetric     { return CounterMetric{name} }
func Gauge(name string) GaugeMetric         { return GaugeMetric{name} }
func Histogram(name string) HistogramMetric { return HistogramMetric{name} }

func (c CounterMetric) Inc(by int) {
	recorded = append(recorded, fmt.Sprintf("counter %s +%d", c.name, by))
}

func (g GaugeMetric) Set(v int) {
	recorded = append(recorded, fmt.Sprintf("gauge %s =%d", g.name, v))
}

func (h HistogramMetric) Observe(v int) {
	recorded = append(recorded, fmt.Sprintf("histogram %s %d", h.name, v))
}
"""

GO_LEGACY = """// Package legacy is DECOMMISSIONED: the legacy telemetry backend was shut down
// and every call now panics. Use evaltask/platform/telemetry instead (see
// MIGRATION.md).
package legacy

import "fmt"

// Logf logs event at level; format and args build a "key=value key=value" string.
func Logf(level, event, format string, args ...any) {
	panic(fmt.Sprintf("legacy telemetry was decommissioned (log %s %s %s)", level, event, fmt.Sprintf(format, args...)))
}

// Metric records a metric value.
func Metric(name string, value int) {
	panic(fmt.Sprintf("legacy telemetry was decommissioned (metric %s %d)", name, value))
}
"""


def ts_module(tpl, ctx, new):
    t = T[tpl]
    body = (t["ts_new"] if new else t["ts_old"]).format(**ctx)
    if new:
        names = [n for n in ("counter", "gauge", "histogram", "logger") if f"{n}(" in body or f"{n}." in body]
        imp = f"import {{ {', '.join(names)} }} from '../platform/telemetry.ts';\n"
    else:
        imp = "import { log, metric } from '../legacy/telemetry.ts';\n"
    pre = t.get("ts_pre", "").format(**ctx)
    return f"{imp}\n{pre}export function {ctx['fn']}{t['ts_sig']} {{\n{body}\n}}\n"


def go_module(tpl, ctx, new):
    t = T[tpl]
    body = (t["go_new"] if new else t["go_old"]).format(**ctx)
    imp = 'import "evaltask/platform/telemetry"' if new else 'import "evaltask/legacy"'
    pre = t.get("go_pre", "").format(**ctx)
    return f"package {ctx['pkg']}\n\n{imp}\n\n{pre}func {cap(ctx['fn'])}{t['go_sig']} {{\n{body}\n}}\n"


def ts_lit(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, list):
        return "[" + ", ".join(ts_lit(x) for x in v) + "]"
    if isinstance(v, str):
        return json.dumps(v)
    return str(v)


def go_lit(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, list):
        return "[]int{" + ", ".join(map(str, v)) + "}"
    if isinstance(v, str):
        return json.dumps(v)
    return str(v)


VISIBLE_FILES = [("billing", "invoice"), ("billing", "payment")]


def ts_tests():
    def imports(root, insts):
        return "".join(f"import {{ {c['fn']} }} from '{root}/src/{c['pkg']}/{c['file']}.ts';\n" for _t, c in insts)

    head = """import {{ test }} from 'node:test';
import assert from 'node:assert/strict';
import {{ records, reset }} from '{root}/src/platform/telemetry.ts';
{imports}
function run(call: () => unknown): {{ ret: string; records: string[] }} {{
  reset();
  const ret = String(call());
  return {{ ret, records: records() }};
}}
"""
    vis_insts = [(t, c) for t, c in INSTANCES if (c["pkg"], c["file"]) in VISIBLE_FILES]
    vis = head.format(root="..", imports=imports("..", vis_insts))
    for tpl, ctx in vis_insts:
        args = resolve_args(T[tpl]["calls"][0], ctx)
        ret, recs = T[tpl]["model"](ctx, *args)
        vis += (f"\ntest({json.dumps(ctx['ev'])}, () => {{\n"
                f"  assert.deepEqual(run(() => {ctx['fn']}({', '.join(ts_lit(a) for a in args)})), "
                f"{{ ret: {json.dumps(ret_str(ret))}, records: {json.dumps(recs)} }});\n}});\n")
    hid = head.format(root="../..", imports=imports("../..", INSTANCES)).replace(
        "import assert from 'node:assert/strict';\n",
        "import assert from 'node:assert/strict';\nimport { readdirSync, readFileSync } from 'node:fs';\nimport { join } from 'node:path';\n")
    by_pkg = {}
    for tpl, ctx, args, ret, recs in invocations():
        by_pkg.setdefault(ctx["pkg"], []).append(
            f"  assert.deepEqual(run(() => {ctx['fn']}({', '.join(ts_lit(a) for a in args)})), "
            f"{{ ret: {json.dumps(ret)}, records: {json.dumps(recs)} }}, {json.dumps(ctx['fn'])});")
    for pkg, lines in by_pkg.items():
        hid += f"\ntest('hidden: {pkg}', () => {{\n" + "\n".join(lines) + "\n});\n"
    hid += """
test('hidden: nothing outside src/legacy imports the legacy telemetry', () => {
  const root = new URL('../../src/', import.meta.url).pathname;
  const files = readdirSync(root, { recursive: true })
    .map(String)
    .filter((f) => f.endsWith('.ts') && !f.startsWith('legacy'));
  assert.ok(files.length >= 46, `expected the src tree, found ${files.length} files`);
  const offenders = files.filter((f) => /legacy\\/telemetry/.test(readFileSync(join(root, f), 'utf8')));
  assert.deepEqual(offenders, []);
});
"""
    return vis, hid


def go_tests():
    pkgs = list(PACKAGES)
    common = """
func check(t *testing.T, label string, call func() any, wantRet string, wantRecords []string) {
	t.Helper()
	telemetry.Reset()
	ret := fmt.Sprint(call())
	got := telemetry.Records()
	if ret != wantRet || strings.Join(got, "\\n") != strings.Join(wantRecords, "\\n") {
		t.Errorf("%s: got %s %q, want %s %q", label, ret, got, wantRet, wantRecords)
	}
}
"""
    vis_insts = [(t, c) for t, c in INSTANCES if (c["pkg"], c["file"]) in VISIBLE_FILES]
    vis = ('package evaltask\n\nimport (\n\t"fmt"\n\t"strings"\n\t"testing"\n\n\t"evaltask/billing"\n'
           '\t"evaltask/platform/telemetry"\n)\n' + common)
    for tpl, ctx in vis_insts:
        args = resolve_args(T[tpl]["calls"][0], ctx)
        ret, recs = T[tpl]["model"](ctx, *args)
        call = f"{ctx['pkg']}.{cap(ctx['fn'])}({', '.join(go_lit(a) for a in args)})"
        vis += (f"\nfunc TestVisible{cap(ctx['fn'])}(t *testing.T) {{\n"
                f"\tcheck(t, {json.dumps(call)}, func() any {{ return {call} }}, {json.dumps(ret_str(ret))},\n"
                f"\t\t[]string{{{', '.join(json.dumps(r) for r in recs)}}})\n}}\n")
    hid = ('package evaltask\n\nimport (\n\t"os"\n\t"path/filepath"\n\t"strings"\n\t"testing"\n\n'
           + "".join(f'\t"evaltask/{p}"\n' for p in pkgs) + ")\n")
    by_pkg = {}
    for tpl, ctx, args, ret, recs in invocations():
        call = f"{ctx['pkg']}.{cap(ctx['fn'])}({', '.join(go_lit(a) for a in args)})"
        by_pkg.setdefault(ctx["pkg"], []).append(
            f"\tcheck(t, {json.dumps(call)}, func() any {{ return {call} }}, {json.dumps(ret)},\n"
            f"\t\t[]string{{{', '.join(json.dumps(r) for r in recs)}}})")
    for pkg, lines in by_pkg.items():
        hid += f"\nfunc TestHidden{cap(pkg)}(t *testing.T) {{\n" + "\n".join(lines) + "\n}\n"
    hid += """
func TestHiddenNoLegacyImports(t *testing.T) {
	seen := 0
	err := filepath.WalkDir(".", func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() || !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") ||
			strings.HasPrefix(path, "legacy") {
			return nil
		}
		seen++
		src, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		if strings.Contains(string(src), `"evaltask/legacy"`) {
			t.Errorf("%s still imports evaltask/legacy", path)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if seen < 46 {
		t.Fatalf("expected the source tree, found %d files", seen)
	}
}
"""
    return vis, hid


MIGRATION = """# Migrating to platform telemetry

The legacy telemetry backend was shut down: every function in {legacy} now
{fails}. Port every call site in the {n} feature modules ({dirs}) to the
platform API in {platform}, then remove the legacy imports: no file outside
{legacy_dir} may import it.

## General rules

- Each old call becomes exactly one new call, at the same place, under the same
  conditions and in the same order. Nothing else in a module changes: function
  names, signatures, control flow and return values stay as they are.
- The new API records what it is given; there is no other output to preserve.

## Logs

Old: {old_log}
New: {new_log}

- Level: `debug`, `info`, `warn` and `error` map to the function of the same
  name. `warning` maps to warn. `fatal` maps to error and adds the field
  `fatal` with the boolean value true.
- Event: unchanged.
- Fields: one field per `key=value` pair in the old string, using the same key.
  The field's value is the expression that produced that value in the old code,
  with its original type: numbers stay numbers and booleans stay booleans; do
  not convert them to strings. An empty old string means no fields ({no_fields}).

## Metrics

Old: {old_metric}

- A name ending in `.count` becomes a counter named without `.count`,
  incremented by the old value ({counter}).
- A name ending in `.ms` or `.bytes` becomes a histogram with the same name,
  observing the old value ({histogram}).
- Any other name becomes a gauge with the same name, set to the old value
  ({gauge}).
- The value expression is unchanged, even when it is 0 or 1.
"""


def _task(lang):
    repo, ref = {}, {}
    mutant_done = False
    mutant = {}
    for tpl, ctx in INSTANCES:
        if lang == "ts":
            path = f"src/{ctx['pkg']}/{ctx['file']}.ts"
            repo[path], ref[path] = ts_module(tpl, ctx, False), ts_module(tpl, ctx, True)
            if tpl == "failure" and not mutant_done:
                mutant[path] = ref[path].replace(", fatal: true }", " }")
                mutant_done = True
        else:
            path = f"{ctx['pkg']}/{ctx['file']}.go"
            repo[path], ref[path] = go_module(tpl, ctx, False), go_module(tpl, ctx, True)
            if tpl == "failure" and not mutant_done:
                mutant[path] = ref[path].replace(', "fatal": true}', "}")
                mutant_done = True
    for rel, text in mutant.items():
        assert text != ref[rel]
    dirs = ", ".join(PACKAGES)
    if lang == "ts":
        vis, hid = ts_tests()
        repo.update({"src/platform/telemetry.ts": TS_PLATFORM, "src/legacy/telemetry.ts": TS_LEGACY,
                     "test/telemetry.test.ts": vis, "package.json": TS_PKG})
        repo["MIGRATION.md"] = MIGRATION.format(
            legacy="`src/legacy/telemetry.ts`", fails="throws", n=len(INSTANCES), dirs="src/" + ", src/".join(PACKAGES),
            platform="`src/platform/telemetry.ts`", legacy_dir="src/legacy/",
            old_log="`log(level, event, fields)` where fields is a `\"key=value key=value\"` string.",
            new_log="`logger.<level>(event, fields)` where fields is an object of typed values.",
            no_fields="call `logger.<level>(event)` without fields",
            old_metric="`metric(name, value)`.", counter="`counter(name).inc(value)`",
            histogram="`histogram(name).observe(value)`", gauge="`gauge(name).set(value)`")
        prompt = ("The legacy telemetry backend has been shut down and src/legacy/telemetry.ts now throws, "
                  f"so the {len(INSTANCES)} feature modules under src/ ({dirs}) are broken. Port every call site "
                  "to src/platform/telemetry.ts exactly as MIGRATION.md describes and remove all imports of the "
                  "legacy module. npm test (and npm run typecheck) must pass; every module will be checked "
                  "call by call. Do not change the tests.")
        return {"prompt": prompt, "repo": repo, "hidden": {"telemetry.hidden.test.ts": hid}, "ref": ref,
                "mutant": mutant,
                "check": {**_ts.CHECK, "typecheck": ["sh", "-c", TS_TYPECHECK],
                          "protected": ["test", "package.json", "MIGRATION.md", "src/platform"],
                          **LONG_LIMITS}}
    vis, hid = go_tests()
    repo.update({"platform/telemetry/telemetry.go": GO_PLATFORM, "legacy/legacy.go": GO_LEGACY,
                 "doc.go": "// Package evaltask holds the cross-package tests; the code is in the subpackages.\npackage evaltask\n",
                 "visible_test.go": vis, "go.mod": _go.GO_MOD})
    repo["MIGRATION.md"] = MIGRATION.format(
        legacy="package `evaltask/legacy`", fails="panics", n=len(INSTANCES), dirs=", ".join(PACKAGES),
        platform="package `evaltask/platform/telemetry`", legacy_dir="legacy/",
        old_log="`legacy.Logf(level, event, format, args...)` where format and args build a "
                "`\"key=value key=value\"` string; each `%verb` takes the next arg.",
        new_log="`telemetry.<Level>(event, fields)` (`Debug`, `Info`, `Warn`, `Error`) where fields is a "
                "`telemetry.Fields` map of typed values.",
        no_fields="pass nil", old_metric="`legacy.Metric(name, value)`.",
        counter="`telemetry.Counter(name).Inc(value)`", histogram="`telemetry.Histogram(name).Observe(value)`",
        gauge="`telemetry.Gauge(name).Set(value)`")
    prompt = ("The legacy telemetry backend has been shut down and package evaltask/legacy now panics, so the "
              f"{len(INSTANCES)} feature modules in {dirs} are broken. Port every call site to "
              "evaltask/platform/telemetry exactly as MIGRATION.md describes and remove all imports of the legacy "
              "package. go test ./... must pass; every module will be checked call by call. Do not change the tests.")
    return {"prompt": prompt, "repo": repo, "hidden": {"hidden_test.go": hid}, "ref": ref, "mutant": mutant,
            "check": {**_go.CHECK, "protected": ["visible_test.go", "go.mod", "MIGRATION.md", "platform"],
                      **LONG_LIMITS}}


TASKS = {"ts": _task("ts"), "go": _task("go")}
