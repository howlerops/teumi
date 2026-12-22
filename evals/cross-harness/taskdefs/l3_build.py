"""L3-build (long tier, ts + go): implement a cron expression parser and next-run
calculator from SPEC.md. The start code is a stub. ~10 visible tests; the hidden
tests are ~110 table-driven cases computed from a Python model of the spec.
Mutant: the day-of-month / day-of-week rule uses AND even when both are restricted."""
import calendar
import datetime as dt
import re

from taskdefs import go as _go
from taskdefs import ts as _ts

TIER = "L3-build"
LONG_LIMITS = {"max_turns": 120, "timeout_s": 1800}

SPEC = r"""# cron: schedule parser and next-run calculator

Implement {api} so that the tests pass. This file is the contract; the
hidden tests check it case by case.

## Expressions

An expression is either a macro or five fields separated by runs of spaces or
tabs (leading and trailing whitespace is ignored):

    minute  hour  day-of-month  month  day-of-week

| field        | values | names                                   |
|--------------|--------|-----------------------------------------|
| minute       | 0-59   |                                         |
| hour         | 0-23   |                                         |
| day-of-month | 1-31   |                                         |
| month        | 1-12   | JAN-DEC (JAN = 1)                       |
| day-of-week  | 0-7    | SUN-SAT (SUN = 0); 7 also means Sunday  |

Names are case-insensitive and may be used anywhere a number may be used in
that field (including both ends of a range), but not as a step.

Each field is a comma-separated list of items; an empty item is an error. An
item is one of:

- `*`: every value of the field (minimum to maximum; for day-of-week 0-7)
- `v`: a single value
- `a-b`: every value from a to b inclusive; a > b is an error (no wrap-around)
- `*/n`, `a-b/n`: every n-th value of `*` or of `a-b`, starting at its first value
- `a/n`: every n-th value from a up to the field's maximum

A step n must be a positive integer (digits only, at least 1). Values must be
digits only (no sign) or a name, and within the field's range; anything else
is an error. The expanded set of a field is sorted ascending without
duplicates; in day-of-week, 7 is stored as 0.

Macros (the whole expression, lowercase only, exact):

| macro                   | same as        |
|-------------------------|----------------|
| `@yearly`, `@annually`  | `0 0 1 1 *`    |
| `@monthly`              | `0 0 1 * *`    |
| `@weekly`               | `0 0 * * 0`    |
| `@daily`, `@midnight`   | `0 0 * * *`    |
| `@hourly`               | `0 * * * *`    |

Any other expression starting with `@`, and a field count other than five, is
an error.

## Matching

A time (UTC, minute resolution, no time zones) matches when its minute, hour
and month are in their sets and its day matches:

- A day field is *restricted* when its text does not begin with `*` (so `*/2`
  is unrestricted). `domRestricted` / `dowRestricted` report this.
- If both day-of-month and day-of-week are restricted, the day matches when
  EITHER matches. Otherwise it matches when both match (an unrestricted field
  matches every day).
- Days that do not exist (e.g. February 30) never match.

## Next runs

`next(expr, after)` returns the earliest matching time strictly after `after`.
Times are written `YYYY-MM-DD HH:MM` (zero-padded, 24h). An `after` that is not
in exactly that form or is not a real date and time is an error. The search
covers times up to the end of the year `year(after) + 5`; if nothing matches by
then, it is an error. `nextN(expr, after, n)` returns the next n runs (each
strictly after the previous one); n = 0 gives an empty list.

## Errors

{errors}
"""

MONTHS = "JAN FEB MAR APR MAY JUN JUL AUG SEP OCT NOV DEC".split()
DAYS = "SUN MON TUE WED THU FRI SAT".split()
FIELDS = [(0, 59, None, 0), (0, 23, None, 0), (1, 31, None, 0), (1, 12, MONTHS, 1), (0, 7, DAYS, 0)]
MACROS = {"@yearly": "0 0 1 1 *", "@annually": "0 0 1 1 *", "@monthly": "0 0 1 * *", "@weekly": "0 0 * * 0",
          "@daily": "0 0 * * *", "@midnight": "0 0 * * *", "@hourly": "0 * * * *"}


class CronErr(Exception):
    pass


def _value(tok, f):
    lo, hi, names, off = f
    if names and tok.upper() in names:
        return names.index(tok.upper()) + off
    if not re.fullmatch(r"[0-9]+", tok):
        raise CronErr(tok)
    v = int(tok)
    if v < lo or v > hi:
        raise CronErr(tok)
    return v


def _field(text, f):
    out = set()
    for item in text.split(","):
        if item == "":
            raise CronErr("empty")
        step = 0
        base = item
        if "/" in item:
            base, s = item.split("/", 1)
            if not re.fullmatch(r"[0-9]+", s) or int(s) == 0:
                raise CronErr("step")
            step = int(s)
        if base == "*":
            a, b = f[0], f[1]
        elif "-" in base:
            x, y = base.split("-", 1)
            a, b = _value(x, f), _value(y, f)
            if a > b:
                raise CronErr("range")
        else:
            a = _value(base, f)
            b = f[1] if step else a
        out.update(range(a, b + 1, step or 1))
    return out


def py_parse(expr):
    text = expr.strip()
    if text.startswith("@"):
        if text not in MACROS:
            raise CronErr("macro")
        text = MACROS[text]
    parts = text.split()
    if len(parts) != 5:
        raise CronErr("fields")
    sets = [sorted(_field(p, f)) for p, f in zip(parts, FIELDS)]
    sets[4] = sorted({0 if d == 7 else d for d in sets[4]})
    return {"minutes": sets[0], "hours": sets[1], "daysOfMonth": sets[2], "months": sets[3],
            "daysOfWeek": sets[4], "domRestricted": not parts[2].startswith("*"),
            "dowRestricted": not parts[4].startswith("*")}


def _parse_time(s):
    m = re.fullmatch(r"(\d{4})-(\d{2})-(\d{2}) (\d{2}):(\d{2})", s)
    if not m:
        raise CronErr("time")
    y, mo, d, h, mi = map(int, m.groups())
    if not (1 <= mo <= 12 and 1 <= d <= calendar.monthrange(y, mo)[1] and h <= 23 and mi <= 59) or y < 1:
        raise CronErr("time")
    return dt.datetime(y, mo, d, h, mi)


def _day_ok(s, t):
    dom = t.day in s["daysOfMonth"]
    dow = t.isoweekday() % 7 in s["daysOfWeek"]
    if s["domRestricted"] and s["dowRestricted"]:
        return dom or dow
    return dom and dow


def py_next(expr, after):
    s = py_parse(expr)
    start = _parse_time(after)
    limit = start.year + 5
    t = start + dt.timedelta(minutes=1)
    while t.year <= limit:
        if t.month not in s["months"]:
            t = dt.datetime(t.year + (t.month == 12), t.month % 12 + 1, 1)
        elif not _day_ok(s, t):
            t = dt.datetime(t.year, t.month, t.day) + dt.timedelta(days=1)
        elif t.hour not in s["hours"]:
            t = dt.datetime(t.year, t.month, t.day, t.hour) + dt.timedelta(hours=1)
        elif t.minute not in s["minutes"]:
            t += dt.timedelta(minutes=1)
        else:
            return t.strftime("%Y-%m-%d %H:%M")
    raise CronErr("no match")


def py_next_n(expr, after, n):
    out = []
    for _ in range(n):
        after = py_next(expr, after)
        out.append(after)
    return out


# ---------------------------------------------------------------- test cases
VISIBLE_PARSE = [("*/15 * * * *", "minutes"), ("0 9-17 * * MON-FRI", "hours"), ("0 9-17 * * MON-FRI", "daysOfWeek"),
                 ("@daily", "hours"), ("0 0 * * 7", "daysOfWeek")]
VISIBLE_PARSE_ERRORS = ["60 * * * *", "* * *"]
VISIBLE_NEXT = [("*/15 * * * *", "2024-01-01 00:07"), ("0 0 1 1 *", "2024-06-15 12:00"),
                ("30 8 * * MON", "2024-01-01 09:00")]
VISIBLE_NEXT_N = [("0 12 * * *", "2024-02-28 13:00", 3)]

HIDDEN_PARSE = [
    "* * * * *", "0 0 * * *", "5,10,15 * * * *", "1-5 * * * *", "*/20 * * * *", "10-30/7 * * * *", "45/5 * * * *",
    "0 */6 * * *", "0 22/1 * * *", "0 0 1,15 * *", "0 0 */10 * *", "0 0 L * *".replace("L", "31"),
    "0 0 * JAN,jul,Dec *", "0 0 * mar-may *", "0 0 * */4 *", "0 0 * * sun", "0 0 * * 5-7", "0 0 * * 0,7",
    "0 0 * * MON/2", "0 0 * * */3", "0 0 1 * 1", "0 0 */2 * 1", "0 0 1 * */2", "  0\t12  *  * \t* ",
    "0-59/30 0,12 1-31/15 1-12/6 0-6/2", "59 23 31 12 6", "1,1,2,2 * * * *", "@yearly", "@annually", "@monthly",
    "@weekly", "@midnight", "@hourly", "0 0 29 FEB *", "3-3 * * * *",
]
HIDDEN_PARSE_ERRORS = [
    "", "* * * *", "* * * * * *", "60 * * * *", "* 24 * * *", "* * 0 * *", "* * 32 * *", "* * * 13 *",
    "* * * 0 *", "* * * * 8", "5-1 * * * *", "*/0 * * * *", "1/0 * * * *", "*/x * * * *", "*/-2 * * * *",
    "-1 * * * *", "+5 * * * *", "1,,2 * * * *", ",1 * * * *", "1, * * * *", "a * * * *", "* * * FOO *",
    "* * * * MONDAY", "* * * */JAN *", "1-2-3 * * * *", "*-5 * * * *", "@HOURLY", "@reboot", "@daily *",
    "1.5 * * * *", "* * * * SUN-7x",
]
HIDDEN_NEXT = [
    ("* * * * *", "2024-01-01 00:00"), ("* * * * *", "2024-12-31 23:59"), ("0 * * * *", "2024-01-01 00:00"),
    ("0 * * * *", "2024-01-01 00:59"), ("*/15 * * * *", "2024-03-10 10:45"), ("0 0 * * *", "2023-12-31 23:59"),
    ("0 0 1 * *", "2024-01-31 00:00"), ("0 0 31 * *", "2024-02-01 00:00"), ("0 0 31 * *", "2024-04-30 12:00"),
    ("0 0 29 2 *", "2024-03-01 00:00"), ("0 0 29 2 *", "2023-01-01 00:00"), ("0 12 * * MON-FRI", "2024-01-05 12:00"),
    ("0 12 * * MON-FRI", "2024-01-06 08:00"), ("30 8 * * 0", "2024-01-06 08:30"), ("30 8 * * 7", "2024-01-06 08:30"),
    ("0 0 13 * FRI", "2024-01-01 00:00"), ("0 0 13 * 5", "2024-09-01 00:00"), ("0 0 1 * MON", "2024-01-01 00:00"),
    ("0 0 */2 * MON", "2024-01-01 00:00"), ("0 0 1 * */2", "2024-01-01 00:00"), ("0 0 * * *", "2024-02-28 00:00"),
    ("15 14 1 * *", "2024-01-01 14:15"), ("15 14 1 * *", "2024-01-01 14:14"), ("0 9-17/4 * * *", "2024-01-01 17:01"),
    ("0 0 1 JAN *", "2024-01-01 00:00"), ("@yearly", "2024-12-31 23:59"), ("@weekly", "2024-01-06 23:59"),
    ("@monthly", "2024-12-15 00:00"), ("@hourly", "2024-01-01 23:30"), ("59 23 31 12 *", "2024-12-31 23:58"),
    ("59 23 31 12 *", "2024-12-31 23:59"), ("0 0 30 1,3 *", "2024-01-30 00:00"), ("0 6 * 2 *", "2024-02-29 06:00"),
    ("*/7 * * * *", "2024-01-01 00:56"), ("0 0 * * 6,0", "2024-01-01 00:00"), ("0 0 15 * 3", "2024-01-01 00:00"),
    ("0 0 L * *".replace("L", "28-31/3"), "2024-02-01 00:00"), ("5 4 * * sun", "2024-02-29 00:00"),
    ("0 0 1 1 *", "1999-12-31 23:59"), ("0 0 29 2 1", "2024-03-01 00:00"),
]
HIDDEN_NEXT_ERRORS = [
    ("0 0 30 2 *", "2024-01-01 00:00"), ("0 0 31 4,6,9,11 *", "2024-01-01 00:00"), ("* * * * *", "2024-1-1 00:00"),
    ("* * * * *", "2024-02-30 00:00"), ("* * * * *", "2024-01-01 24:00"), ("* * * * *", "2024-01-01T00:00"),
    ("* * * * *", "2024-01-01 00:00 "), ("* * * * *", "2023-02-29 12:00"), ("61 * * * *", "2024-01-01 00:00"),
]
HIDDEN_NEXT_N = [("*/30 9 * * *", "2024-01-01 09:15", 5), ("0 0 29 2 *", "2020-01-01 00:00", 3),
                 ("@hourly", "2024-02-29 22:30", 3), ("* * * * *", "2024-01-01 00:00", 0)]

for _e in HIDDEN_PARSE_ERRORS + VISIBLE_PARSE_ERRORS:
    try:
        py_parse(_e)
        raise AssertionError(_e)
    except CronErr:
        pass
for _e, _a in HIDDEN_NEXT_ERRORS:
    try:
        py_next(_e, _a)
        raise AssertionError((_e, _a))
    except CronErr:
        pass
# the mutant (AND instead of OR) must change at least one hidden answer
assert any(py_parse(e)["domRestricted"] and py_parse(e)["dowRestricted"] for e, _ in HIDDEN_NEXT)

HIDDEN_COUNT = len(HIDDEN_PARSE) + len(HIDDEN_PARSE_ERRORS) + len(HIDDEN_NEXT) + len(HIDDEN_NEXT_ERRORS) + len(HIDDEN_NEXT_N)


def q(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("\t", "\\t") + '"'


def sched_str(s):
    return (f"m={','.join(map(str, s['minutes']))} h={','.join(map(str, s['hours']))} "
            f"dom={','.join(map(str, s['daysOfMonth']))} mon={','.join(map(str, s['months']))} "
            f"dow={','.join(map(str, s['daysOfWeek']))} domR={str(s['domRestricted']).lower()} "
            f"dowR={str(s['dowRestricted']).lower()}")


# ============================================================== TypeScript
TS_STUB = r"""// See SPEC.md for the contract.

export class CronError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'CronError';
  }
}

export interface Schedule {
  minutes: number[];
  hours: number[];
  daysOfMonth: number[];
  months: number[];
  daysOfWeek: number[];
  domRestricted: boolean;
  dowRestricted: boolean;
}

export function parse(expr: string): Schedule {
  throw new Error('not implemented');
}

export function next(expr: string, after: string): string {
  throw new Error('not implemented');
}

export function nextN(expr: string, after: string, n: number): string[] {
  throw new Error('not implemented');
}
"""

TS_REF = r"""// See SPEC.md for the contract.

export class CronError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'CronError';
  }
}

export interface Schedule {
  minutes: number[];
  hours: number[];
  daysOfMonth: number[];
  months: number[];
  daysOfWeek: number[];
  domRestricted: boolean;
  dowRestricted: boolean;
}

interface Field {
  lo: number;
  hi: number;
  names: string[] | null;
  offset: number;
}

const MONTHS = ['JAN', 'FEB', 'MAR', 'APR', 'MAY', 'JUN', 'JUL', 'AUG', 'SEP', 'OCT', 'NOV', 'DEC'];
const DAYS = ['SUN', 'MON', 'TUE', 'WED', 'THU', 'FRI', 'SAT'];
const FIELDS: Field[] = [
  { lo: 0, hi: 59, names: null, offset: 0 },
  { lo: 0, hi: 23, names: null, offset: 0 },
  { lo: 1, hi: 31, names: null, offset: 0 },
  { lo: 1, hi: 12, names: MONTHS, offset: 1 },
  { lo: 0, hi: 7, names: DAYS, offset: 0 },
];
const MACROS: Record<string, string> = {
  '@yearly': '0 0 1 1 *',
  '@annually': '0 0 1 1 *',
  '@monthly': '0 0 1 * *',
  '@weekly': '0 0 * * 0',
  '@daily': '0 0 * * *',
  '@midnight': '0 0 * * *',
  '@hourly': '0 * * * *',
};

function parseValue(tok: string, f: Field): number {
  if (f.names) {
    const i = f.names.indexOf(tok.toUpperCase());
    if (i >= 0) return i + f.offset;
  }
  if (!/^[0-9]+$/.test(tok)) throw new CronError(`bad value "${tok}"`);
  const v = Number(tok);
  if (v < f.lo || v > f.hi) throw new CronError(`value ${v} out of range ${f.lo}-${f.hi}`);
  return v;
}

function parseField(text: string, f: Field): number[] {
  const out = new Set<number>();
  for (const item of text.split(',')) {
    if (item === '') throw new CronError('empty list item');
    let base = item;
    let step = 0;
    const slash = item.indexOf('/');
    if (slash >= 0) {
      base = item.slice(0, slash);
      const s = item.slice(slash + 1);
      if (!/^[0-9]+$/.test(s) || Number(s) === 0) throw new CronError(`bad step "${s}"`);
      step = Number(s);
    }
    let a: number;
    let b: number;
    if (base === '*') {
      a = f.lo;
      b = f.hi;
    } else {
      const dash = base.indexOf('-');
      if (dash >= 0) {
        a = parseValue(base.slice(0, dash), f);
        b = parseValue(base.slice(dash + 1), f);
        if (a > b) throw new CronError(`bad range "${base}"`);
      } else {
        a = parseValue(base, f);
        b = step ? f.hi : a;
      }
    }
    for (let v = a; v <= b; v += step || 1) out.add(v);
  }
  return [...out].sort((x, y) => x - y);
}

export function parse(expr: string): Schedule {
  let text = expr.trim();
  if (text.startsWith('@')) {
    if (!Object.hasOwn(MACROS, text)) throw new CronError(`unknown macro "${text}"`);
    text = MACROS[text];
  }
  const parts = text === '' ? [] : text.split(/\s+/);
  if (parts.length !== 5) throw new CronError(`expected 5 fields, got ${parts.length}`);
  const sets = parts.map((p, i) => parseField(p, FIELDS[i]));
  const dow = [...new Set(sets[4].map((d) => (d === 7 ? 0 : d)))].sort((x, y) => x - y);
  return {
    minutes: sets[0],
    hours: sets[1],
    daysOfMonth: sets[2],
    months: sets[3],
    daysOfWeek: dow,
    domRestricted: !parts[2].startsWith('*'),
    dowRestricted: !parts[4].startsWith('*'),
  };
}

function parseTime(s: string): number {
  const m = /^(\d{4})-(\d{2})-(\d{2}) (\d{2}):(\d{2})$/.exec(s);
  if (!m) throw new CronError(`bad time "${s}"`);
  const [y, mo, d, h, mi] = m.slice(1).map(Number);
  const t = Date.UTC(y, mo - 1, d, h, mi);
  const back = new Date(t);
  if (y < 1 || back.getUTCFullYear() !== y || back.getUTCMonth() !== mo - 1 || back.getUTCDate() !== d ||
      h > 23 || mi > 59) {
    throw new CronError(`bad time "${s}"`);
  }
  return t;
}

const pad = (n: number, w = 2): string => String(n).padStart(w, '0');

function format(t: number): string {
  const d = new Date(t);
  return `${pad(d.getUTCFullYear(), 4)}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ` +
    `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}`;
}

function dayMatches(s: Schedule, d: Date): boolean {
  const dom = s.daysOfMonth.includes(d.getUTCDate());
  const dow = s.daysOfWeek.includes(d.getUTCDay());
  if (s.domRestricted && s.dowRestricted) return dom || dow;
  return dom && dow;
}

export function next(expr: string, after: string): string {
  const s = parse(expr);
  const start = parseTime(after);
  const limit = new Date(start).getUTCFullYear() + 5;
  let t = start + 60_000;
  for (;;) {
    const d = new Date(t);
    const y = d.getUTCFullYear();
    if (y > limit) throw new CronError('no match within 5 years');
    const mo = d.getUTCMonth();
    if (!s.months.includes(mo + 1)) t = Date.UTC(y, mo + 1, 1);
    else if (!dayMatches(s, d)) t = Date.UTC(y, mo, d.getUTCDate() + 1);
    else if (!s.hours.includes(d.getUTCHours())) t = Date.UTC(y, mo, d.getUTCDate(), d.getUTCHours() + 1);
    else if (!s.minutes.includes(d.getUTCMinutes())) t += 60_000;
    else return format(t);
  }
}

export function nextN(expr: string, after: string, n: number): string[] {
  const out: string[] = [];
  let cur = after;
  for (let i = 0; i < n; i++) {
    cur = next(expr, cur);
    out.push(cur);
  }
  return out;
}
"""

TS_MUTANT = TS_REF.replace("  if (s.domRestricted && s.dowRestricted) return dom || dow;\n", "")


def ts_tests():
    head = """import {{ test }} from 'node:test';
import assert from 'node:assert/strict';
import {{ CronError, parse, next, nextN }} from '{root}/src/cron.ts';
import type {{ Schedule }} from '{root}/src/cron.ts';

const show = (s: Schedule): string =>
  `m=${{s.minutes}} h=${{s.hours}} dom=${{s.daysOfMonth}} mon=${{s.months}} dow=${{s.daysOfWeek}} ` +
  `domR=${{s.domRestricted}} dowR=${{s.dowRestricted}}`;
const isCronError = (e: unknown): boolean => e instanceof CronError;
"""
    vis = head.format(root="..")
    for e, key in VISIBLE_PARSE:
        vis += f"\ntest({q('parse ' + e + ' ' + key)}, () => {{\n  assert.deepEqual(parse({q(e)}).{key}, {py_parse(e)[key]});\n}});\n"
    vis += "\ntest('parse errors', () => {\n" + "".join(
        f"  assert.throws(() => parse({q(e)}), isCronError);\n" for e in VISIBLE_PARSE_ERRORS) + "});\n"
    for e, a in VISIBLE_NEXT:
        vis += f"\ntest({q('next ' + e)}, () => {{\n  assert.equal(next({q(e)}, {q(a)}), {q(py_next(e, a))});\n}});\n"
    for e, a, n in VISIBLE_NEXT_N:
        want = ", ".join(q(x) for x in py_next_n(e, a, n))
        vis += f"\ntest({q('nextN ' + e)}, () => {{\n  assert.deepEqual(nextN({q(e)}, {q(a)}, {n}), [{want}]);\n}});\n"
    hid = head.format(root="../..")
    hid += "\ntest('hidden: parse', () => {\n" + "".join(
        f"  assert.equal(show(parse({q(e)})), {q(sched_str(py_parse(e)))}, {q(e)});\n" for e in HIDDEN_PARSE) + "});\n"
    hid += "\ntest('hidden: parse errors', () => {\n" + "".join(
        f"  assert.throws(() => parse({q(e)}), isCronError, {q(e)});\n" for e in HIDDEN_PARSE_ERRORS) + "});\n"
    hid += "\ntest('hidden: next', () => {\n" + "".join(
        f"  assert.equal(next({q(e)}, {q(a)}), {q(py_next(e, a))}, {q(e + ' after ' + a)});\n" for e, a in HIDDEN_NEXT) + "});\n"
    hid += "\ntest('hidden: next errors', () => {\n" + "".join(
        f"  assert.throws(() => next({q(e)}, {q(a)}), isCronError, {q(e + ' after ' + a)});\n"
        for e, a in HIDDEN_NEXT_ERRORS) + "});\n"
    hid += "\ntest('hidden: nextN', () => {\n" + "".join(
        f"  assert.deepEqual(nextN({q(e)}, {q(a)}, {n}), [{', '.join(q(x) for x in py_next_n(e, a, n))}]);\n"
        for e, a, n in HIDDEN_NEXT_N) + "});\n"
    return vis, hid


# ============================================================== Go
GO_STUB = r"""// Package evaltask parses cron expressions and computes their next runs.
// See SPEC.md for the contract.
package evaltask

import "errors"

// CronError reports an invalid expression or time, or no match.
type CronError struct{ Msg string }

func (e *CronError) Error() string { return "cron: " + e.Msg }

// Schedule is a parsed expression: the expanded, sorted value sets.
type Schedule struct {
	Minutes       []int
	Hours         []int
	DaysOfMonth   []int
	Months        []int
	DaysOfWeek    []int
	DomRestricted bool
	DowRestricted bool
}

var errNotImplemented = errors.New("not implemented")

func Parse(expr string) (Schedule, error) {
	return Schedule{}, errNotImplemented
}

func Next(expr, after string) (string, error) {
	return "", errNotImplemented
}

func NextN(expr, after string, n int) ([]string, error) {
	return nil, errNotImplemented
}
"""

GO_REF = r"""// Package evaltask parses cron expressions and computes their next runs.
// See SPEC.md for the contract.
package evaltask

import (
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"
)

// CronError reports an invalid expression or time, or no match.
type CronError struct{ Msg string }

func (e *CronError) Error() string { return "cron: " + e.Msg }

// Schedule is a parsed expression: the expanded, sorted value sets.
type Schedule struct {
	Minutes       []int
	Hours         []int
	DaysOfMonth   []int
	Months        []int
	DaysOfWeek    []int
	DomRestricted bool
	DowRestricted bool
}

type field struct {
	lo, hi int
	names  []string
	offset int
}

var (
	monthNames = []string{"JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"}
	dayNames   = []string{"SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"}
	fields     = []field{{0, 59, nil, 0}, {0, 23, nil, 0}, {1, 31, nil, 0}, {1, 12, monthNames, 1}, {0, 7, dayNames, 0}}
	macros     = map[string]string{
		"@yearly": "0 0 1 1 *", "@annually": "0 0 1 1 *", "@monthly": "0 0 1 * *", "@weekly": "0 0 * * 0",
		"@daily": "0 0 * * *", "@midnight": "0 0 * * *", "@hourly": "0 * * * *",
	}
	digits = regexp.MustCompile(`^[0-9]+$`)
	timeRe = regexp.MustCompile(`^(\d{4})-(\d{2})-(\d{2}) (\d{2}):(\d{2})$`)
)

func cronErr(format string, args ...any) error { return &CronError{fmt.Sprintf(format, args...)} }

func parseValue(tok string, f field) (int, error) {
	for i, name := range f.names {
		if strings.ToUpper(tok) == name {
			return i + f.offset, nil
		}
	}
	if !digits.MatchString(tok) {
		return 0, cronErr("bad value %q", tok)
	}
	v, err := strconv.Atoi(tok)
	if err != nil || v < f.lo || v > f.hi {
		return 0, cronErr("value %s out of range %d-%d", tok, f.lo, f.hi)
	}
	return v, nil
}

func parseField(text string, f field) ([]int, error) {
	set := map[int]bool{}
	for _, item := range strings.Split(text, ",") {
		if item == "" {
			return nil, cronErr("empty list item")
		}
		base, step := item, 0
		if i := strings.Index(item, "/"); i >= 0 {
			base = item[:i]
			s := item[i+1:]
			n, err := strconv.Atoi(s)
			if !digits.MatchString(s) || err != nil || n == 0 {
				return nil, cronErr("bad step %q", s)
			}
			step = n
		}
		var a, b int
		var err error
		switch i := strings.Index(base, "-"); {
		case base == "*":
			a, b = f.lo, f.hi
		case i >= 0:
			if a, err = parseValue(base[:i], f); err != nil {
				return nil, err
			}
			if b, err = parseValue(base[i+1:], f); err != nil {
				return nil, err
			}
			if a > b {
				return nil, cronErr("bad range %q", base)
			}
		default:
			if a, err = parseValue(base, f); err != nil {
				return nil, err
			}
			b = a
			if step > 0 {
				b = f.hi
			}
		}
		inc := step
		if inc == 0 {
			inc = 1
		}
		for v := a; v <= b; v += inc {
			set[v] = true
		}
	}
	return sorted(set), nil
}

func sorted(set map[int]bool) []int {
	out := make([]int, 0, len(set))
	for v := range set {
		out = append(out, v)
	}
	sort.Ints(out)
	return out
}

func Parse(expr string) (Schedule, error) {
	text := strings.TrimSpace(expr)
	if strings.HasPrefix(text, "@") {
		m, ok := macros[text]
		if !ok {
			return Schedule{}, cronErr("unknown macro %q", text)
		}
		text = m
	}
	parts := strings.Fields(text)
	if len(parts) != 5 {
		return Schedule{}, cronErr("expected 5 fields, got %d", len(parts))
	}
	sets := make([][]int, 5)
	for i, p := range parts {
		s, err := parseField(p, fields[i])
		if err != nil {
			return Schedule{}, err
		}
		sets[i] = s
	}
	dow := map[int]bool{}
	for _, d := range sets[4] {
		dow[d%7] = true
	}
	return Schedule{
		Minutes: sets[0], Hours: sets[1], DaysOfMonth: sets[2], Months: sets[3], DaysOfWeek: sorted(dow),
		DomRestricted: !strings.HasPrefix(parts[2], "*"), DowRestricted: !strings.HasPrefix(parts[4], "*"),
	}, nil
}

func parseTime(s string) (time.Time, error) {
	m := timeRe.FindStringSubmatch(s)
	if m == nil {
		return time.Time{}, cronErr("bad time %q", s)
	}
	n := make([]int, 5)
	for i := range n {
		n[i], _ = strconv.Atoi(m[i+1])
	}
	t := time.Date(n[0], time.Month(n[1]), n[2], n[3], n[4], 0, 0, time.UTC)
	if n[0] < 1 || t.Year() != n[0] || int(t.Month()) != n[1] || t.Day() != n[2] || n[3] > 23 || n[4] > 59 {
		return time.Time{}, cronErr("bad time %q", s)
	}
	return t, nil
}

func contains(set []int, v int) bool {
	for _, x := range set {
		if x == v {
			return true
		}
	}
	return false
}

func dayMatches(s Schedule, t time.Time) bool {
	dom := contains(s.DaysOfMonth, t.Day())
	dow := contains(s.DaysOfWeek, int(t.Weekday()))
	if s.DomRestricted && s.DowRestricted {
		return dom || dow
	}
	return dom && dow
}

func Next(expr, after string) (string, error) {
	s, err := Parse(expr)
	if err != nil {
		return "", err
	}
	start, err := parseTime(after)
	if err != nil {
		return "", err
	}
	limit := start.Year() + 5
	t := start.Add(time.Minute)
	for t.Year() <= limit {
		y, mo, d := t.Date()
		switch {
		case !contains(s.Months, int(mo)):
			t = time.Date(y, mo+1, 1, 0, 0, 0, 0, time.UTC)
		case !dayMatches(s, t):
			t = time.Date(y, mo, d+1, 0, 0, 0, 0, time.UTC)
		case !contains(s.Hours, t.Hour()):
			t = time.Date(y, mo, d, t.Hour()+1, 0, 0, 0, time.UTC)
		case !contains(s.Minutes, t.Minute()):
			t = t.Add(time.Minute)
		default:
			return t.Format("2006-01-02 15:04"), nil
		}
	}
	return "", cronErr("no match within 5 years")
}

func NextN(expr, after string, n int) ([]string, error) {
	out := []string{}
	for i := 0; i < n; i++ {
		next, err := Next(expr, after)
		if err != nil {
			return nil, err
		}
		out = append(out, next)
		after = next
	}
	return out, nil
}
"""

GO_MUTANT = GO_REF.replace("""	if s.DomRestricted && s.DowRestricted {
		return dom || dow
	}
""", "")


def go_tests():
    common = """
func joinInts(xs []int) string {
	parts := make([]string, len(xs))
	for i, x := range xs {
		parts[i] = strconv.Itoa(x)
	}
	return strings.Join(parts, ",")
}

func show(s Schedule) string {
	return fmt.Sprintf("m=%s h=%s dom=%s mon=%s dow=%s domR=%t dowR=%t", joinInts(s.Minutes), joinInts(s.Hours),
		joinInts(s.DaysOfMonth), joinInts(s.Months), joinInts(s.DaysOfWeek), s.DomRestricted, s.DowRestricted)
}

func isCronError(err error) bool {
	var ce *CronError
	return errors.As(err, &ce)
}
"""
    fields = {"minutes": "Minutes", "hours": "Hours", "daysOfMonth": "DaysOfMonth", "daysOfWeek": "DaysOfWeek"}
    vis = 'package evaltask\n\nimport (\n\t"errors"\n\t"fmt"\n\t"strconv"\n\t"strings"\n\t"testing"\n)\n' + common
    for i, (e, key) in enumerate(VISIBLE_PARSE):
        want = ",".join(map(str, py_parse(e)[key]))
        vis += (f"\nfunc TestVisibleParse{i}(t *testing.T) {{\n\ts, err := Parse({q(e)})\n"
                f"\tif got := joinInts(s.{fields[key]}); err != nil || got != {q(want)} {{\n"
                f"\t\tt.Fatalf(\"%s: got %q, %v\", {q(e)}, got, err)\n\t}}\n}}\n")
    vis += "\nfunc TestVisibleParseErrors(t *testing.T) {\n" + "".join(
        f"\tif _, err := Parse({q(e)}); !isCronError(err) {{\n\t\tt.Errorf(\"%q: got %v\", {q(e)}, err)\n\t}}\n"
        for e in VISIBLE_PARSE_ERRORS) + "}\n"
    for i, (e, a) in enumerate(VISIBLE_NEXT):
        vis += (f"\nfunc TestVisibleNext{i}(t *testing.T) {{\n\tif got, err := Next({q(e)}, {q(a)}); "
                f"err != nil || got != {q(py_next(e, a))} {{\n\t\tt.Fatalf(\"got %q, %v\", got, err)\n\t}}\n}}\n")
    for e, a, n in VISIBLE_NEXT_N:
        want = ",".join(py_next_n(e, a, n))
        vis += (f"\nfunc TestVisibleNextN(t *testing.T) {{\n\tgot, err := NextN({q(e)}, {q(a)}, {n})\n"
                f"\tif err != nil || strings.Join(got, \",\") != {q(want)} {{\n\t\tt.Fatalf(\"got %q, %v\", got, err)\n\t}}\n}}\n")
    rows = lambda items: "".join(items)  # noqa: E731
    hid = 'package evaltask\n\nimport (\n\t"strings"\n\t"testing"\n)\n'
    hid += "\nfunc TestHiddenParse(t *testing.T) {\n\tcases := [][2]string{\n" + rows(
        f"\t\t{{{q(e)}, {q(sched_str(py_parse(e)))}}},\n" for e in HIDDEN_PARSE) + """	}
	for _, c := range cases {
		s, err := Parse(c[0])
		if got := show(s); err != nil || got != c[1] {
			t.Errorf("%q: got %q, %v; want %q", c[0], got, err, c[1])
		}
	}
}
"""
    hid += "\nfunc TestHiddenParseErrors(t *testing.T) {\n\tfor _, e := range []string{\n" + rows(
        f"\t\t{q(e)},\n" for e in HIDDEN_PARSE_ERRORS) + """	} {
		if _, err := Parse(e); !isCronError(err) {
			t.Errorf("%q: got %v, want *CronError", e, err)
		}
	}
}
"""
    hid += "\nfunc TestHiddenNext(t *testing.T) {\n\tcases := [][3]string{\n" + rows(
        f"\t\t{{{q(e)}, {q(a)}, {q(py_next(e, a))}}},\n" for e, a in HIDDEN_NEXT) + """	}
	for _, c := range cases {
		if got, err := Next(c[0], c[1]); err != nil || got != c[2] {
			t.Errorf("%q after %q: got %q, %v; want %q", c[0], c[1], got, err, c[2])
		}
	}
}
"""
    hid += "\nfunc TestHiddenNextErrors(t *testing.T) {\n\tcases := [][2]string{\n" + rows(
        f"\t\t{{{q(e)}, {q(a)}}},\n" for e, a in HIDDEN_NEXT_ERRORS) + """	}
	for _, c := range cases {
		if _, err := Next(c[0], c[1]); !isCronError(err) {
			t.Errorf("%q after %q: got %v, want *CronError", c[0], c[1], err)
		}
	}
}
"""
    hid += "\nfunc TestHiddenNextN(t *testing.T) {\n\tcases := []struct {\n\t\texpr, after string\n\t\tn           int\n\t\twant        string\n\t}{\n" + rows(
        f"\t\t{{{q(e)}, {q(a)}, {n}, {q(','.join(py_next_n(e, a, n)))}}},\n" for e, a, n in HIDDEN_NEXT_N) + """	}
	for _, c := range cases {
		got, err := NextN(c.expr, c.after, c.n)
		if err != nil || strings.Join(got, ",") != c.want {
			t.Errorf("%q after %q x%d: got %q, %v; want %q", c.expr, c.after, c.n, got, err, c.want)
		}
	}
}
"""
    return vis, hid


ERRORS_TS = ("Every error is thrown as a `CronError` (exported from src/cron.ts): invalid expressions "
             "from `parse`, `next` and `nextN`; invalid `after` times; and no match within the search "
             "horizon.")
ERRORS_GO = ("Every error is returned as a `*CronError` (match it with `errors.As`): invalid "
             "expressions from `Parse`, `Next` and `NextN`; invalid `after` times; and no match within "
             "the search horizon.")
PROMPT = ("Implement the cron expression parser and next-run calculator in {file} as specified in "
          "SPEC.md (the file is currently a stub). {cmd} must pass, but SPEC.md is the contract: it "
          "will be checked case by case, much more thoroughly than the visible tests. Do not change "
          "the tests.")

_ts_vis, _ts_hid = ts_tests()
_go_vis, _go_hid = go_tests()
TASKS = {
    "ts": {
        "prompt": PROMPT.format(file="src/cron.ts", cmd="npm test (and npm run typecheck)"),
        "repo": {"src/cron.ts": TS_STUB, "test/cron.test.ts": _ts_vis, "package.json": _ts.PKG,
                 "SPEC.md": SPEC.format(api="`parse`, `next` and `nextN` in src/cron.ts "
                                        "(`parse` returns a `Schedule`; `next` and `nextN` return times as strings)",
                                        errors=ERRORS_TS)},
        "hidden": {"cron.hidden.test.ts": _ts_hid},
        "ref": {"src/cron.ts": TS_REF},
        "mutant": {"src/cron.ts": TS_MUTANT},
        "check": {**_ts.CHECK, "protected": ["test", "package.json", "SPEC.md"], **LONG_LIMITS},
    },
    "go": {
        "prompt": PROMPT.format(file="cron.go", cmd="go test ./..."),
        "repo": {"cron.go": GO_STUB, "visible_test.go": _go_vis, "go.mod": _go.GO_MOD,
                 "SPEC.md": SPEC.format(api="`Parse`, `Next` and `NextN` in cron.go "
                                        "(`Parse` returns a `Schedule`; `Next` and `NextN` return times as strings)",
                                        errors=ERRORS_GO)},
        "hidden": {"hidden_test.go": _go_hid},
        "ref": {"cron.go": GO_REF},
        "mutant": {"cron.go": GO_MUTANT},
        "check": {**_go.CHECK, "protected": ["visible_test.go", "go.mod", "SPEC.md"], **LONG_LIMITS},
    },
}
assert TS_MUTANT != TS_REF and GO_MUTANT != GO_REF
