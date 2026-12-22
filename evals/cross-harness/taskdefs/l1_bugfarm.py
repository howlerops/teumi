"""L1-bugfarm (long tier, ts + go): 12 small independent modules, each with 2-3
seeded bugs and its own visible test file (every visible file fails at start).
Hidden tests add edge cases from each module's contract comment.
Mutant: intervals with only "touching intervals are not merged" reintroduced."""
from taskdefs import go as _go
from taskdefs import ts as _ts

TIER = "L1-bugfarm"
LONG_LIMITS = {"max_turns": 120, "timeout_s": 1800}
ERR = object()  # expected: the call fails (TS throws, Go returns an error)

MODULES = {}


def module(name, doc, ts_ref, go_ref, bugs_ts, bugs_go, visible, hidden, script=None):
    MODULES[name] = dict(doc=doc, ts=ts_ref, go=go_ref, bugs_ts=bugs_ts, bugs_go=bugs_go,
                         visible=visible, hidden=hidden, script=script)


def comment(doc, prefix="//", go_style=False):
    lines = doc.strip("\n").split("\n")
    if go_style:  # gofmt's doc-comment list layout, with a blank line after a list
        out = []
        for i, line in enumerate(lines):
            item = line.startswith(("- ", "  "))
            out.append("  " + line if item else line)
            if item and i + 1 < len(lines) and not lines[i + 1].startswith(("- ", "  ")):
                out.append("")
        lines = out
    return "\n".join((prefix + " " + line).rstrip() for line in lines) + "\n"


# ------------------------------------------------------------------ signatures
# name: (ts name, go name, [arg types], return type, go returns error)
SIGS = {
    "isLeapYear": ("isLeapYear", "IsLeapYear", ["int"], "bool", False),
    "daysInMonth": ("daysInMonth", "DaysInMonth", ["int", "int"], "int", False),
    "addDays": ("addDays", "AddDays", ["string", "int"], "string", True),
    "dayOfYear": ("dayOfYear", "DayOfYear", ["string"], "int", True),
    "toRoman": ("toRoman", "ToRoman", ["int"], "string", True),
    "fromRoman": ("fromRoman", "FromRoman", ["string"], "int", True),
    "tokenize": ("tokenize", "Tokenize", ["string"], "[]string", True),
    "multiply": ("multiply", "Multiply", ["[][]int", "[][]int"], "[][]int", True),
    "transpose": ("transpose", "Transpose", ["[][]int"], "[][]int", True),
    "identity": ("identity", "Identity", ["int"], "[][]int", True),
    "parseQuery": ("parseQuery", "ParseQuery", ["string"], "[][2]string", True),
    "buildQuery": ("buildQuery", "BuildQuery", ["[][2]string"], "string", False),
    "splitMoney": ("splitMoney", "SplitMoney", ["int", "[]int"], "[]int", True),
    "mergeIntervals": ("mergeIntervals", "MergeIntervals", ["[][2]int"], "[][2]int", True),
    "wrap": ("wrap", "Wrap", ["string", "int"], "[]string", True),
    "b64encode": ("b64encode", "B64Encode", ["[]byte"], "string", False),
    "b64decode": ("b64decode", "B64Decode", ["string"], "[]byte", True),
}


def q(s):
    return '"' + "".join({"\\": "\\\\", '"': '\\"', "\n": "\\n", "\t": "\\t", "\r": "\\r"}.get(c, c) for c in s) + '"'


def ts_lit(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (list, tuple)):
        return "[" + ", ".join(ts_lit(x) for x in v) + "]"
    if isinstance(v, str):
        return q(v)
    return str(v)


def go_lit(v, t):
    if t in ("int", "byte"):
        return str(v)
    if t == "bool":
        return "true" if v else "false"
    if t == "string":
        return q(v)
    if t in ("[]int", "[]string", "[]byte"):
        return t + "{" + ", ".join(go_lit(x, t[2:]) for x in v) + "}"
    if t == "[][]int":
        return "[][]int{" + ", ".join("{" + ", ".join(map(str, r)) + "}" for r in v) + "}"
    if t in ("[][2]int", "[][2]string"):
        inner = t[5:]
        return t + "{" + ", ".join("{" + ", ".join(go_lit(x, inner) for x in r) + "}" for r in v) + "}"
    raise ValueError(t)


def go_verb(t):
    return "%q" if "string" in t else "%v"


# ================================================================== modules
module("dates", """
dates: calendar arithmetic on ISO dates "YYYY-MM-DD" (proleptic Gregorian).
- isLeapYear(y): divisible by 4, except centuries, except multiples of 400.
- daysInMonth(y, m): days in month m (1-12) of year y.
- addDays(date, n): the date n days later (n may be negative or 0).
- dayOfYear(date): 1 for January 1st, up to 365 or 366.
A date string must be exactly YYYY-MM-DD and name a real day; anything else is
an error (TS: RangeError; Go: a non-nil error).
""", r"""export function isLeapYear(y: number): boolean {
  return (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0;
}

const DAYS = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

export function daysInMonth(y: number, m: number): number {
  return m === 2 && isLeapYear(y) ? 29 : DAYS[m - 1];
}

function parseDate(s: string): [number, number, number] {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(s);
  if (!m) throw new RangeError(`bad date: ${s}`);
  const y = Number(m[1]);
  const mo = Number(m[2]);
  const d = Number(m[3]);
  if (mo < 1 || mo > 12 || d < 1 || d > daysInMonth(y, mo)) throw new RangeError(`bad date: ${s}`);
  return [y, mo, d];
}

const pad = (n: number, w: number): string => String(n).padStart(w, '0');

export function addDays(date: string, n: number): string {
  let [y, m, d] = parseDate(date);
  d += n;
  while (d > daysInMonth(y, m)) {
    d -= daysInMonth(y, m);
    m++;
    if (m > 12) {
      m = 1;
      y++;
    }
  }
  while (d < 1) {
    m--;
    if (m < 1) {
      m = 12;
      y--;
    }
    d += daysInMonth(y, m);
  }
  return `${pad(y, 4)}-${pad(m, 2)}-${pad(d, 2)}`;
}

export function dayOfYear(date: string): number {
  const [y, m, d] = parseDate(date);
  let n = d;
  for (let i = 1; i < m; i++) n += daysInMonth(y, i);
  return n;
}
""", r"""package evaltask

import (
	"fmt"
	"regexp"
	"strconv"
)

func IsLeapYear(y int) bool {
	return (y%4 == 0 && y%100 != 0) || y%400 == 0
}

var monthDays = []int{31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31}

func DaysInMonth(y, m int) int {
	if m == 2 && IsLeapYear(y) {
		return 29
	}
	return monthDays[m-1]
}

var dateRe = regexp.MustCompile(`^(\d{4})-(\d{2})-(\d{2})$`)

func parseDate(s string) (int, int, int, error) {
	m := dateRe.FindStringSubmatch(s)
	if m == nil {
		return 0, 0, 0, fmt.Errorf("bad date: %s", s)
	}
	y, _ := strconv.Atoi(m[1])
	mo, _ := strconv.Atoi(m[2])
	d, _ := strconv.Atoi(m[3])
	if mo < 1 || mo > 12 || d < 1 || d > DaysInMonth(y, mo) {
		return 0, 0, 0, fmt.Errorf("bad date: %s", s)
	}
	return y, mo, d, nil
}

func AddDays(date string, n int) (string, error) {
	y, m, d, err := parseDate(date)
	if err != nil {
		return "", err
	}
	d += n
	for d > DaysInMonth(y, m) {
		d -= DaysInMonth(y, m)
		m++
		if m > 12 {
			m = 1
			y++
		}
	}
	for d < 1 {
		m--
		if m < 1 {
			m = 12
			y--
		}
		d += DaysInMonth(y, m)
	}
	return fmt.Sprintf("%04d-%02d-%02d", y, m, d), nil
}

func DayOfYear(date string) (int, error) {
	y, m, d, err := parseDate(date)
	if err != nil {
		return 0, err
	}
	n := d
	for i := 1; i < m; i++ {
		n += DaysInMonth(y, i)
	}
	return n, nil
}
""",
    bugs_ts=[("leap rule", "return (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0;", "return y % 4 === 0;"),
             ("backward roll uses the wrong month", "    m--;\n    if (m < 1) {\n      m = 12;\n      y--;\n    }\n    d += daysInMonth(y, m);\n",
              "    d += daysInMonth(y, m);\n    m--;\n    if (m < 1) {\n      m = 12;\n      y--;\n    }\n"),
             ("day of year", "for (let i = 1; i < m; i++) n += daysInMonth(y, i);",
              "for (let i = 1; i <= m; i++) n += daysInMonth(y, i);")],
    bugs_go=[("leap rule", "return (y%4 == 0 && y%100 != 0) || y%400 == 0", "return y%4 == 0"),
             ("backward roll uses the wrong month", "\t\tm--\n\t\tif m < 1 {\n\t\t\tm = 12\n\t\t\ty--\n\t\t}\n\t\td += DaysInMonth(y, m)\n",
              "\t\td += DaysInMonth(y, m)\n\t\tm--\n\t\tif m < 1 {\n\t\t\tm = 12\n\t\t\ty--\n\t\t}\n"),
             ("day of year", "for i := 1; i < m; i++ {", "for i := 1; i <= m; i++ {")],
    visible=[("isLeapYear", [1900], False), ("addDays", ["2024-03-01", -1], "2024-02-29"),
             ("dayOfYear", ["2023-03-01"], 60)],
    hidden=[("isLeapYear", [2000], True), ("isLeapYear", [2100], False), ("isLeapYear", [2024], True),
            ("isLeapYear", [2023], False), ("daysInMonth", [2023, 2], 28), ("daysInMonth", [2024, 2], 29),
            ("daysInMonth", [2023, 4], 30), ("daysInMonth", [2023, 12], 31),
            ("addDays", ["2023-12-31", 1], "2024-01-01"), ("addDays", ["2024-01-30", 1], "2024-01-31"),
            ("addDays", ["2023-03-01", -1], "2023-02-28"), ("addDays", ["2024-01-01", 366], "2025-01-01"),
            ("addDays", ["2024-05-15", 0], "2024-05-15"), ("addDays", ["2024-01-31", 30], "2024-03-01"),
            ("addDays", ["2025-01-01", -365], "2024-01-02"), ("addDays", ["2024-04-30", 1], "2024-05-01"),
            ("addDays", ["2024-02-30", 1], ERR), ("addDays", ["24-01-01", 1], ERR),
            ("dayOfYear", ["2024-12-31"], 366), ("dayOfYear", ["2023-12-31"], 365),
            ("dayOfYear", ["2024-03-01"], 61), ("dayOfYear", ["2023-01-01"], 1), ("dayOfYear", ["2023-13-01"], ERR)])

module("roman", """
roman: Roman numerals for 1..3999 in canonical form (I V X L C D M with the
subtractive pairs IV IX XL XC CD CM; e.g. 1994 = MCMXCIV).
- toRoman(n): the canonical numeral; n outside 1..3999 is an error.
- fromRoman(s): the value of s, which must be a non-empty, uppercase, canonical
  numeral (exactly what toRoman would produce); anything else ("IIII", "IC",
  "VV", "mcm", "") is an error.
Errors: TS throws RangeError; Go returns a non-nil error.
""", r"""const TABLE: [number, string][] = [
  [1000, 'M'],
  [900, 'CM'],
  [500, 'D'],
  [400, 'CD'],
  [100, 'C'],
  [90, 'XC'],
  [50, 'L'],
  [40, 'XL'],
  [10, 'X'],
  [9, 'IX'],
  [5, 'V'],
  [4, 'IV'],
  [1, 'I'],
];

export function toRoman(n: number): string {
  if (!Number.isInteger(n) || n < 1 || n > 3999) throw new RangeError(`out of range: ${n}`);
  let out = '';
  for (const [value, numeral] of TABLE) {
    while (n >= value) {
      out += numeral;
      n -= value;
    }
  }
  return out;
}

const VALUES: Record<string, number> = { I: 1, V: 5, X: 10, L: 50, C: 100, D: 500, M: 1000 };

export function fromRoman(s: string): number {
  let total = 0;
  for (let i = 0; i < s.length; i++) {
    if (!Object.hasOwn(VALUES, s[i])) throw new RangeError(`bad numeral: ${s}`);
    const value = VALUES[s[i]];
    const next = i + 1 < s.length && Object.hasOwn(VALUES, s[i + 1]) ? VALUES[s[i + 1]] : 0;
    total += value < next ? -value : value;
  }
  if (total < 1 || total > 3999 || toRoman(total) !== s) throw new RangeError(`not canonical: ${s}`);
  return total;
}
""", r"""package evaltask

import (
	"fmt"
	"strings"
)

var romanTable = []struct {
	value   int
	numeral string
}{
	{1000, "M"},
	{900, "CM"},
	{500, "D"},
	{400, "CD"},
	{100, "C"},
	{90, "XC"},
	{50, "L"},
	{40, "XL"},
	{10, "X"},
	{9, "IX"},
	{5, "V"},
	{4, "IV"},
	{1, "I"},
}

func ToRoman(n int) (string, error) {
	if n < 1 || n > 3999 {
		return "", fmt.Errorf("out of range: %d", n)
	}
	var b strings.Builder
	for _, e := range romanTable {
		for n >= e.value {
			b.WriteString(e.numeral)
			n -= e.value
		}
	}
	return b.String(), nil
}

var romanValues = map[byte]int{'I': 1, 'V': 5, 'X': 10, 'L': 50, 'C': 100, 'D': 500, 'M': 1000}

func FromRoman(s string) (int, error) {
	total := 0
	for i := 0; i < len(s); i++ {
		value, ok := romanValues[s[i]]
		if !ok {
			return 0, fmt.Errorf("bad numeral: %s", s)
		}
		next := 0
		if i+1 < len(s) {
			next = romanValues[s[i+1]]
		}
		if value < next {
			total -= value
		} else {
			total += value
		}
	}
	if total < 1 || total > 3999 {
		return 0, fmt.Errorf("not canonical: %s", s)
	}
	if canonical, _ := ToRoman(total); canonical != s {
		return 0, fmt.Errorf("not canonical: %s", s)
	}
	return total, nil
}
""",
    bugs_ts=[("missing CM", "  [900, 'CM'],\n", ""),
             ("no canonical check", "if (total < 1 || total > 3999 || toRoman(total) !== s) throw",
              "if (total < 1 || total > 3999) throw"),
             ("range", "n < 1 || n > 3999) throw", "n < 1 || n > 4000) throw")],
    bugs_go=[("missing CM", "\t{900, \"CM\"},\n", ""),
             ("no canonical check", "\tif canonical, _ := ToRoman(total); canonical != s {\n\t\treturn 0, fmt.Errorf(\"not canonical: %s\", s)\n\t}\n", ""),
             ("range", "if n < 1 || n > 3999 {", "if n < 1 || n > 4000 {")],
    visible=[("toRoman", [1994], "MCMXCIV"), ("fromRoman", ["IIII"], ERR)],
    hidden=[("toRoman", [1], "I"), ("toRoman", [4], "IV"), ("toRoman", [9], "IX"), ("toRoman", [14], "XIV"),
            ("toRoman", [40], "XL"), ("toRoman", [90], "XC"), ("toRoman", [400], "CD"), ("toRoman", [900], "CM"),
            ("toRoman", [3999], "MMMCMXCIX"), ("toRoman", [0], ERR), ("toRoman", [4000], ERR), ("toRoman", [-1], ERR),
            ("fromRoman", ["MCMXCIV"], 1994), ("fromRoman", ["XLII"], 42), ("fromRoman", ["MMMCMXCIX"], 3999),
            ("fromRoman", [""], ERR), ("fromRoman", ["IC"], ERR), ("fromRoman", ["VV"], ERR),
            ("fromRoman", ["mcm"], ERR), ("fromRoman", ["MMMM"], ERR), ("fromRoman", ["XM"], ERR),
            ("fromRoman", ["CMM"], ERR)])

module("ledger", """
ledger: bank accounts with integer cent balances.
- open(id): new account with balance 0; an existing id is DUPLICATE_ACCOUNT.
- deposit(id, cents) / withdraw(id, cents): cents must be a positive integer
  (BAD_AMOUNT); withdraw needs cents <= balance (INSUFFICIENT_FUNDS); an
  account may be emptied to exactly 0.
- transfer(from, to, cents): from == to is SAME_ACCOUNT; then both accounts must
  exist (UNKNOWN_ACCOUNT), then the amount is checked as for withdraw. A
  transfer is all-or-nothing: a failed transfer changes nothing.
- balance(id), history(id): history lists every successful change in order as
  signed cents (+ deposit / transfer in, - withdraw / transfer out). It returns a
  copy: changing it does not change the ledger.
Unknown ids are UNKNOWN_ACCOUNT. Checks happen in the order above; a failed
operation changes nothing. TS throws LedgerError; Go returns *LedgerError; the
Code field holds the code.
""", r"""export type LedgerCode =
  | 'UNKNOWN_ACCOUNT'
  | 'DUPLICATE_ACCOUNT'
  | 'BAD_AMOUNT'
  | 'INSUFFICIENT_FUNDS'
  | 'SAME_ACCOUNT';

export class LedgerError extends Error {
  readonly code: LedgerCode;

  constructor(code: LedgerCode) {
    super(code);
    this.name = 'LedgerError';
    this.code = code;
  }
}

interface Account {
  balance: number;
  history: number[];
}

export class Ledger {
  private readonly accounts = new Map<string, Account>();

  open(id: string): void {
    if (this.accounts.has(id)) throw new LedgerError('DUPLICATE_ACCOUNT');
    this.accounts.set(id, { balance: 0, history: [] });
  }

  private account(id: string): Account {
    const account = this.accounts.get(id);
    if (!account) throw new LedgerError('UNKNOWN_ACCOUNT');
    return account;
  }

  private checkAmount(cents: number): void {
    if (!Number.isInteger(cents) || cents <= 0) throw new LedgerError('BAD_AMOUNT');
  }

  deposit(id: string, cents: number): void {
    const account = this.account(id);
    this.checkAmount(cents);
    account.balance += cents;
    account.history.push(cents);
  }

  withdraw(id: string, cents: number): void {
    const account = this.account(id);
    this.checkAmount(cents);
    if (cents > account.balance) throw new LedgerError('INSUFFICIENT_FUNDS');
    account.balance -= cents;
    account.history.push(-cents);
  }

  transfer(from: string, to: string, cents: number): void {
    if (from === to) throw new LedgerError('SAME_ACCOUNT');
    const src = this.account(from);
    const dst = this.account(to);
    this.checkAmount(cents);
    if (cents > src.balance) throw new LedgerError('INSUFFICIENT_FUNDS');
    src.balance -= cents;
    src.history.push(-cents);
    dst.balance += cents;
    dst.history.push(cents);
  }

  balance(id: string): number {
    return this.account(id).balance;
  }

  history(id: string): number[] {
    return [...this.account(id).history];
  }
}
""", r"""package evaltask

// LedgerError carries one of the codes UNKNOWN_ACCOUNT, DUPLICATE_ACCOUNT,
// BAD_AMOUNT, INSUFFICIENT_FUNDS, SAME_ACCOUNT.
type LedgerError struct{ Code string }

func (e *LedgerError) Error() string { return e.Code }

type account struct {
	balance int
	history []int
}

type Ledger struct {
	accounts map[string]*account
}

func NewLedger() *Ledger { return &Ledger{accounts: map[string]*account{}} }

func (l *Ledger) Open(id string) error {
	if _, ok := l.accounts[id]; ok {
		return &LedgerError{"DUPLICATE_ACCOUNT"}
	}
	l.accounts[id] = &account{}
	return nil
}

func (l *Ledger) account(id string) (*account, error) {
	a, ok := l.accounts[id]
	if !ok {
		return nil, &LedgerError{"UNKNOWN_ACCOUNT"}
	}
	return a, nil
}

func checkAmount(cents int) error {
	if cents <= 0 {
		return &LedgerError{"BAD_AMOUNT"}
	}
	return nil
}

func (l *Ledger) Deposit(id string, cents int) error {
	a, err := l.account(id)
	if err != nil {
		return err
	}
	if err := checkAmount(cents); err != nil {
		return err
	}
	a.balance += cents
	a.history = append(a.history, cents)
	return nil
}

func (l *Ledger) Withdraw(id string, cents int) error {
	a, err := l.account(id)
	if err != nil {
		return err
	}
	if err := checkAmount(cents); err != nil {
		return err
	}
	if cents > a.balance {
		return &LedgerError{"INSUFFICIENT_FUNDS"}
	}
	a.balance -= cents
	a.history = append(a.history, -cents)
	return nil
}

func (l *Ledger) Transfer(from, to string, cents int) error {
	if from == to {
		return &LedgerError{"SAME_ACCOUNT"}
	}
	src, err := l.account(from)
	if err != nil {
		return err
	}
	dst, err := l.account(to)
	if err != nil {
		return err
	}
	if err := checkAmount(cents); err != nil {
		return err
	}
	if cents > src.balance {
		return &LedgerError{"INSUFFICIENT_FUNDS"}
	}
	src.balance -= cents
	src.history = append(src.history, -cents)
	dst.balance += cents
	dst.history = append(dst.history, cents)
	return nil
}

func (l *Ledger) Balance(id string) (int, error) {
	a, err := l.account(id)
	if err != nil {
		return 0, err
	}
	return a.balance, nil
}

func (l *Ledger) History(id string) ([]int, error) {
	a, err := l.account(id)
	if err != nil {
		return nil, err
	}
	return append([]int(nil), a.history...), nil
}
""",
    bugs_ts=[("cannot empty", "if (cents > account.balance) throw", "if (cents >= account.balance) throw"),
             ("transfer not atomic",
              "    if (cents > src.balance) throw new LedgerError('INSUFFICIENT_FUNDS');\n    src.balance -= cents;\n    src.history.push(-cents);\n    dst.balance += cents;\n    dst.history.push(cents);\n",
              "    dst.balance += cents;\n    dst.history.push(cents);\n    if (cents > src.balance) throw new LedgerError('INSUFFICIENT_FUNDS');\n    src.balance -= cents;\n    src.history.push(-cents);\n"),
             ("history alias", "return [...this.account(id).history];", "return this.account(id).history;")],
    bugs_go=[("cannot empty", "\tif cents > a.balance {", "\tif cents >= a.balance {"),
             ("transfer not atomic",
              "\tif cents > src.balance {\n\t\treturn &LedgerError{\"INSUFFICIENT_FUNDS\"}\n\t}\n\tsrc.balance -= cents\n\tsrc.history = append(src.history, -cents)\n\tdst.balance += cents\n\tdst.history = append(dst.history, cents)\n",
              "\tdst.balance += cents\n\tdst.history = append(dst.history, cents)\n\tif cents > src.balance {\n\t\treturn &LedgerError{\"INSUFFICIENT_FUNDS\"}\n\t}\n\tsrc.balance -= cents\n\tsrc.history = append(src.history, -cents)\n"),
             ("history alias", "return append([]int(nil), a.history...), nil", "return a.history, nil")],
    visible=[(["open a", "deposit a 500", "withdraw a 500", "balance a", "open b", "transfer a b 100", "balance b"],
              ["ok", "ok", "ok", "0", "ok", "error INSUFFICIENT_FUNDS", "0"])],
    hidden=[(["open a", "open a", "deposit a 0", "deposit a -5", "deposit x 5", "withdraw a 1", "balance a",
              "history a"],
             ["ok", "error DUPLICATE_ACCOUNT", "error BAD_AMOUNT", "error BAD_AMOUNT", "error UNKNOWN_ACCOUNT",
              "error INSUFFICIENT_FUNDS", "0", ""]),
            (["open a", "open b", "deposit a 500", "withdraw a 200", "transfer a b 100", "transfer a a 1",
              "transfer a x 1", "transfer x a 1", "transfer a b 0", "transfer a b 201", "transfer a b 200",
              "history a", "history b", "balance a", "balance b"],
             ["ok", "ok", "ok", "ok", "ok", "error SAME_ACCOUNT", "error UNKNOWN_ACCOUNT", "error UNKNOWN_ACCOUNT",
              "error BAD_AMOUNT", "error INSUFFICIENT_FUNDS", "ok", "500,-200,-100,-200", "100,200", "0", "300"]),
            (["open a", "deposit a 7", "mutate a", "history a", "balance a", "history z", "withdraw a 7",
              "balance a", "history a"],
             ["ok", "ok", "ok", "7", "7", "error UNKNOWN_ACCOUNT", "ok", "0", "7,-7"])],
    script=True)

module("lru", """
lru: a least-recently-used cache of string keys and values with a fixed
capacity (an integer >= 0).
- get(key): the value, or a miss; a hit makes the key the most recently used.
- put(key, value): inserts or updates the key and makes it the most recently
  used. If that leaves more than `capacity` keys, the least recently used key
  is evicted. Updating an existing key never evicts another key. With
  capacity 0 nothing is ever stored.
- size(): the number of keys; keys(): keys from most to least recently used.
""", r"""export class LRU {
  private readonly capacity: number;
  private readonly map = new Map<string, string>(); // insertion order = recency (oldest first)

  constructor(capacity: number) {
    this.capacity = capacity;
  }

  get(key: string): string | undefined {
    const value = this.map.get(key);
    if (value === undefined) return undefined;
    this.map.delete(key);
    this.map.set(key, value);
    return value;
  }

  put(key: string, value: string): void {
    if (this.capacity <= 0) return;
    this.map.delete(key);
    this.map.set(key, value);
    if (this.map.size > this.capacity) {
      const oldest = this.map.keys().next().value;
      if (oldest !== undefined) this.map.delete(oldest);
    }
  }

  size(): number {
    return this.map.size;
  }

  keys(): string[] {
    return [...this.map.keys()].reverse();
  }
}
""", r"""package evaltask

type lruEntry struct{ key, value string }

// LRU keeps entries ordered by recency, least recently used first.
type LRU struct {
	capacity int
	entries  []lruEntry
}

func NewLRU(capacity int) *LRU { return &LRU{capacity: capacity} }

func (c *LRU) find(key string) int {
	for i, e := range c.entries {
		if e.key == key {
			return i
		}
	}
	return -1
}

func (c *LRU) Get(key string) (string, bool) {
	i := c.find(key)
	if i < 0 {
		return "", false
	}
	e := c.entries[i]
	c.entries = append(c.entries[:i], c.entries[i+1:]...)
	c.entries = append(c.entries, e)
	return e.value, true
}

func (c *LRU) Put(key, value string) {
	if c.capacity <= 0 {
		return
	}
	if i := c.find(key); i >= 0 {
		c.entries = append(c.entries[:i], c.entries[i+1:]...)
	}
	c.entries = append(c.entries, lruEntry{key, value})
	if len(c.entries) > c.capacity {
		c.entries = c.entries[1:]
	}
}

func (c *LRU) Size() int { return len(c.entries) }

func (c *LRU) Keys() []string {
	out := make([]string, len(c.entries))
	for i, e := range c.entries {
		out[len(c.entries)-1-i] = e.key
	}
	return out
}
""",
    bugs_ts=[("get does not refresh", "    if (value === undefined) return undefined;\n    this.map.delete(key);\n    this.map.set(key, value);\n",
              "    if (value === undefined) return undefined;\n"),
             ("put evicts before updating", """    if (this.capacity <= 0) return;
    this.map.delete(key);
    this.map.set(key, value);
    if (this.map.size > this.capacity) {
      const oldest = this.map.keys().next().value;
      if (oldest !== undefined) this.map.delete(oldest);
    }""", """    if (this.map.size >= this.capacity) {
      const oldest = this.map.keys().next().value;
      if (oldest !== undefined) this.map.delete(oldest);
    }
    this.map.set(key, value);""")],
    bugs_go=[("get does not refresh", "\te := c.entries[i]\n\tc.entries = append(c.entries[:i], c.entries[i+1:]...)\n\tc.entries = append(c.entries, e)\n\treturn e.value, true",
              "\treturn c.entries[i].value, true"),
             ("put evicts before updating", """	if c.capacity <= 0 {
		return
	}
	if i := c.find(key); i >= 0 {
		c.entries = append(c.entries[:i], c.entries[i+1:]...)
	}
	c.entries = append(c.entries, lruEntry{key, value})
	if len(c.entries) > c.capacity {
		c.entries = c.entries[1:]
	}""", """	if len(c.entries) >= c.capacity && len(c.entries) > 0 {
		c.entries = c.entries[1:]
	}
	if i := c.find(key); i >= 0 {
		c.entries[i].value = value
		return
	}
	c.entries = append(c.entries, lruEntry{key, value})""")],
    visible=[(["new 2", "put a 1", "put b 2", "get a", "put c 3", "get b", "keys"],
              ["ok", "ok", "ok", "1", "ok", "miss", "c,a"])],
    hidden=[(["new 2", "put a 1", "put b 2", "put a 9", "size", "get b", "get a", "keys"],
             ["ok", "ok", "ok", "ok", "2", "2", "9", "a,b"]),
            (["new 0", "put a 1", "get a", "size", "keys"], ["ok", "ok", "miss", "0", ""]),
            (["new 1", "put a 1", "put b 2", "get a", "get b", "put b 3", "get b", "size"],
             ["ok", "ok", "ok", "miss", "2", "ok", "3", "1"]),
            (["new 3", "put a 1", "put b 2", "put c 3", "get x", "get a", "put d 4", "keys", "get b"],
             ["ok", "ok", "ok", "ok", "miss", "1", "ok", "d,a,c", "miss"])],
    script=True)

module("tokenizer", """
tokenizer: splits source text into tokens, returned as "kind:text" strings.
- Spaces, tabs, newlines and carriage returns separate tokens and are dropped.
- num: digits, optionally followed by "." and at least one more digit ("2.50");
  a "." not followed by a digit is an error; a leading "." is an error.
- id: a letter or "_" followed by letters, digits or "_".
- str: a double-quoted string; the token text is the decoded content. Escapes:
  \\" \\\\ \\n \\t; any other escape, or a missing closing quote, is an error.
- op: the two-character operators == != <= >= && || (always preferred over a
  single character), else one of + - * / % = < > ! ( ) { } , ;
- Any other character is an error.
Errors: TS throws SyntaxError; Go returns a non-nil error.
""", r"""const TWO = ['==', '!=', '<=', '>=', '&&', '||'];
const ONE = '+-*/%=<>!(){},;';
const ESCAPES: Record<string, string> = { '"': '"', '\\': '\\', n: '\n', t: '\t' };

const isDigit = (c: string): boolean => c >= '0' && c <= '9';
const isIdentStart = (c: string): boolean => (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c === '_';
const isIdentPart = (c: string): boolean => isIdentStart(c) || isDigit(c);

export function tokenize(src: string): string[] {
  const out: string[] = [];
  let i = 0;
  const fail = (at: number): never => {
    throw new SyntaxError(`unexpected input at ${at}`);
  };
  while (i < src.length) {
    const c = src[i];
    if (c === ' ' || c === '\t' || c === '\n' || c === '\r') {
      i++;
    } else if (isDigit(c)) {
      let j = i;
      while (j < src.length && isDigit(src[j])) j++;
      if (j < src.length && src[j] === '.') {
        j++;
        if (j >= src.length || !isDigit(src[j])) fail(j);
        while (j < src.length && isDigit(src[j])) j++;
      }
      out.push('num:' + src.slice(i, j));
      i = j;
    } else if (isIdentStart(c)) {
      let j = i + 1;
      while (j < src.length && isIdentPart(src[j])) j++;
      out.push('id:' + src.slice(i, j));
      i = j;
    } else if (c === '"') {
      let j = i + 1;
      let text = '';
      for (;;) {
        if (j >= src.length) fail(i);
        const ch = src[j];
        if (ch === '"') break;
        if (ch === '\\') {
          const e = j + 1 < src.length ? src[j + 1] : '';
          if (!Object.hasOwn(ESCAPES, e)) fail(j);
          text += ESCAPES[e];
          j += 2;
        } else {
          text += ch;
          j++;
        }
      }
      out.push('str:' + text);
      i = j + 1;
    } else if (TWO.includes(src.slice(i, i + 2))) {
      out.push('op:' + src.slice(i, i + 2));
      i += 2;
    } else if (ONE.includes(c)) {
      out.push('op:' + c);
      i++;
    } else {
      fail(i);
    }
  }
  return out;
}
""", r"""package evaltask

import (
	"fmt"
	"strings"
)

var (
	twoCharOps = []string{"==", "!=", "<=", ">=", "&&", "||"}
	oneCharOps = "+-*/%=<>!(){},;"
	escapes    = map[byte]string{'"': "\"", '\\': "\\", 'n': "\n", 't': "\t"}
)

func isDigit(c byte) bool      { return c >= '0' && c <= '9' }
func isIdentStart(c byte) bool { return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' }
func isIdentPart(c byte) bool  { return isIdentStart(c) || isDigit(c) }

func isTwoCharOp(s string) bool {
	for _, op := range twoCharOps {
		if s == op {
			return true
		}
	}
	return false
}

func Tokenize(src string) ([]string, error) {
	out := []string{}
	fail := func(at int) ([]string, error) { return nil, fmt.Errorf("unexpected input at %d", at) }
	i := 0
	for i < len(src) {
		c := src[i]
		switch {
		case c == ' ' || c == '\t' || c == '\n' || c == '\r':
			i++
		case isDigit(c):
			j := i
			for j < len(src) && isDigit(src[j]) {
				j++
			}
			if j < len(src) && src[j] == '.' {
				j++
				if j >= len(src) || !isDigit(src[j]) {
					return fail(j)
				}
				for j < len(src) && isDigit(src[j]) {
					j++
				}
			}
			out = append(out, "num:"+src[i:j])
			i = j
		case isIdentStart(c):
			j := i + 1
			for j < len(src) && isIdentPart(src[j]) {
				j++
			}
			out = append(out, "id:"+src[i:j])
			i = j
		case c == '"':
			var b strings.Builder
			j := i + 1
			for {
				if j >= len(src) {
					return fail(i)
				}
				if src[j] == '"' {
					break
				}
				if src[j] == '\\' {
					if j+1 >= len(src) {
						return fail(j)
					}
					e, ok := escapes[src[j+1]]
					if !ok {
						return fail(j)
					}
					b.WriteString(e)
					j += 2
				} else {
					b.WriteByte(src[j])
					j++
				}
			}
			out = append(out, "str:"+b.String())
			i = j + 1
		case i+2 <= len(src) && isTwoCharOp(src[i:i+2]):
			out = append(out, "op:"+src[i:i+2])
			i += 2
		case strings.IndexByte(oneCharOps, c) >= 0:
			out = append(out, "op:"+string(c))
			i++
		default:
			return fail(i)
		}
	}
	return out, nil
}
""",
    bugs_ts=[("single-char ops first", """    } else if (TWO.includes(src.slice(i, i + 2))) {
      out.push('op:' + src.slice(i, i + 2));
      i += 2;
    } else if (ONE.includes(c)) {
      out.push('op:' + c);
      i++;
    } else {""", """    } else if (ONE.includes(c)) {
      out.push('op:' + c);
      i++;
    } else if (TWO.includes(src.slice(i, i + 2))) {
      out.push('op:' + src.slice(i, i + 2));
      i += 2;
    } else {"""),
             ("no \\\" escape", "const ESCAPES: Record<string, string> = { '\"': '\"', '\\\\': '\\\\', n: '\\n', t: '\\t' };",
              "const ESCAPES: Record<string, string> = { '\\\\': '\\\\', n: '\\n', t: '\\t' };"),
             ("digits not allowed in identifiers", "while (j < src.length && isIdentPart(src[j])) j++;",
              "while (j < src.length && isIdentStart(src[j])) j++;")],
    bugs_go=[("single-char ops first", """		case i+2 <= len(src) && isTwoCharOp(src[i:i+2]):
			out = append(out, "op:"+src[i:i+2])
			i += 2
		case strings.IndexByte(oneCharOps, c) >= 0:
			out = append(out, "op:"+string(c))
			i++""", """		case strings.IndexByte(oneCharOps, c) >= 0:
			out = append(out, "op:"+string(c))
			i++
		case i+2 <= len(src) && isTwoCharOp(src[i:i+2]):
			out = append(out, "op:"+src[i:i+2])
			i += 2"""),
             ("no \\\" escape", "escapes    = map[byte]string{'\"': \"\\\"\", '\\\\': \"\\\\\", 'n': \"\\n\", 't': \"\\t\"}",
              "escapes    = map[byte]string{'\\\\': \"\\\\\", 'n': \"\\n\", 't': \"\\t\"}"),
             ("digits not allowed in identifiers", "for j < len(src) && isIdentPart(src[j]) {",
              "for j < len(src) && isIdentStart(src[j]) {")],
    visible=[("tokenize", ["x <= 10"], ["id:x", "op:<=", "num:10"]),
             ("tokenize", ['say("a\\"b")'], ["id:say", "op:(", 'str:a"b', "op:)"])],
    hidden=[("tokenize", ["a1_b == 2.50"], ["id:a1_b", "op:==", "num:2.50"]),
            ("tokenize", ["!a && b || !c"], ["op:!", "id:a", "op:&&", "id:b", "op:||", "op:!", "id:c"]),
            ("tokenize", ["a=b==c"], ["id:a", "op:=", "id:b", "op:==", "id:c"]),
            ("tokenize", [">=>"], ["op:>=", "op:>"]), ("tokenize", ["f(x, y);"], ["id:f", "op:(", "id:x", "op:,", "id:y", "op:)", "op:;"]),
            ("tokenize", ['"tab\\there\\n"'], ["str:tab\there\n"]), ("tokenize", ['"\\\\"'], ["str:\\"]),
            ("tokenize", ['""'], ["str:"]), ("tokenize", [""], []), ("tokenize", [" \t\r\n "], []),
            ("tokenize", ["{x%2}"], ["op:{", "id:x", "op:%", "num:2", "op:}"]), ("tokenize", ["_x9"], ["id:_x9"]),
            ("tokenize", ['x = "q\\"q"'], ["id:x", "op:=", 'str:q"q']),
            ("tokenize", ["12ab"], ["num:12", "id:ab"]), ("tokenize", ["1."], ERR), ("tokenize", [".5"], ERR),
            ("tokenize", ["1.x"], ERR), ("tokenize", ['"unterminated'], ERR), ('tokenize', ['"bad \\q"'], ERR),
            ("tokenize", ['"x\\'], ERR), ("tokenize", ["a @ b"], ERR), ("tokenize", ["a & b"], ERR)])

module("matrix", """
matrix: integer matrices as arrays of rows.
A matrix has at least one row, at least one column, and rows of equal length;
anything else passed in is an error.
- transpose(a): the r x c matrix becomes c x r.
- multiply(a, b): the matrix product; a's column count must equal b's row
  count, else an error.
- identity(n): the n x n identity matrix; n must be >= 1, else an error.
Errors: TS throws RangeError; Go returns a non-nil error.
""", r"""function dims(a: number[][], name: string): [number, number] {
  if (a.length === 0 || a[0].length === 0 || a.some((row) => row.length !== a[0].length)) {
    throw new RangeError(`${name} is not a matrix`);
  }
  return [a.length, a[0].length];
}

export function transpose(a: number[][]): number[][] {
  const [rows, cols] = dims(a, 'a');
  return Array.from({ length: cols }, (_, j) => Array.from({ length: rows }, (_, i) => a[i][j]));
}

export function multiply(a: number[][], b: number[][]): number[][] {
  const [n, m] = dims(a, 'a');
  const [m2, p] = dims(b, 'b');
  if (m !== m2) throw new RangeError(`cannot multiply ${n}x${m} by ${m2}x${p}`);
  return Array.from({ length: n }, (_, i) =>
    Array.from({ length: p }, (_, j) => {
      let sum = 0;
      for (let k = 0; k < m; k++) sum += a[i][k] * b[k][j];
      return sum;
    }),
  );
}

export function identity(n: number): number[][] {
  if (!Number.isInteger(n) || n < 1) throw new RangeError(`bad size ${n}`);
  return Array.from({ length: n }, (_, i) => Array.from({ length: n }, (_, j) => (i === j ? 1 : 0)));
}
""", r"""package evaltask

import "fmt"

func dims(a [][]int, name string) (int, int, error) {
	if len(a) == 0 || len(a[0]) == 0 {
		return 0, 0, fmt.Errorf("%s is not a matrix", name)
	}
	for _, row := range a {
		if len(row) != len(a[0]) {
			return 0, 0, fmt.Errorf("%s is not a matrix", name)
		}
	}
	return len(a), len(a[0]), nil
}

func Transpose(a [][]int) ([][]int, error) {
	rows, cols, err := dims(a, "a")
	if err != nil {
		return nil, err
	}
	out := make([][]int, cols)
	for j := range out {
		out[j] = make([]int, rows)
		for i := 0; i < rows; i++ {
			out[j][i] = a[i][j]
		}
	}
	return out, nil
}

func Multiply(a, b [][]int) ([][]int, error) {
	n, m, err := dims(a, "a")
	if err != nil {
		return nil, err
	}
	m2, p, err := dims(b, "b")
	if err != nil {
		return nil, err
	}
	if m != m2 {
		return nil, fmt.Errorf("cannot multiply %dx%d by %dx%d", n, m, m2, p)
	}
	out := make([][]int, n)
	for i := range out {
		out[i] = make([]int, p)
		for j := 0; j < p; j++ {
			for k := 0; k < m; k++ {
				out[i][j] += a[i][k] * b[k][j]
			}
		}
	}
	return out, nil
}

func Identity(n int) ([][]int, error) {
	if n < 1 {
		return nil, fmt.Errorf("bad size %d", n)
	}
	out := make([][]int, n)
	for i := range out {
		out[i] = make([]int, n)
		out[i][i] = 1
	}
	return out, nil
}
""",
    bugs_ts=[("transpose shape", "return Array.from({ length: cols }, (_, j) => Array.from({ length: rows }, (_, i) => a[i][j]));",
              "return Array.from({ length: rows }, (_, j) => Array.from({ length: rows }, (_, i) => a[i][j]));"),
             ("dimension check", "if (m !== m2) throw", "if (n !== m2) throw"),
             ("ragged rows", "if (a.length === 0 || a[0].length === 0 || a.some((row) => row.length !== a[0].length)) {",
              "if (a.length === 0 || a[0].length === 0) {")],
    bugs_go=[("transpose shape", "\tout := make([][]int, cols)\n\tfor j := range out {\n\t\tout[j] = make([]int, rows)\n\t\tfor i := 0; i < rows; i++ {\n\t\t\tout[j][i] = a[i][j]",
              "\tout := make([][]int, rows)\n\tfor j := range out {\n\t\tout[j] = make([]int, rows)\n\t\tfor i := 0; i < rows && j < cols; i++ {\n\t\t\tout[j][i] = a[i][j]"),
             ("dimension check", "\tif m != m2 {", "\tif n != m2 {"),
             ("ragged rows", "\tfor _, row := range a {\n\t\tif len(row) != len(a[0]) {\n\t\t\treturn 0, 0, fmt.Errorf(\"%s is not a matrix\", name)\n\t\t}\n\t}\n", "")],
    visible=[("transpose", [[[1, 2, 3], [4, 5, 6]]], [[1, 4], [2, 5], [3, 6]]),
             ("multiply", [[[1, 2, 3]], [[1], [2], [3]]], [[14]])],
    hidden=[("multiply", [[[1, 2], [3, 4]], [[5, 6], [7, 8]]], [[19, 22], [43, 50]]),
            ("multiply", [[[1, 2, 3], [4, 5, 6]], [[7, 8], [9, 10], [11, 12]]], [[58, 64], [139, 154]]),
            ("multiply", [[[2, -1]], [[3], [4]]], [[2]]), ("multiply", [[[1, 2]], [[1, 2]]], ERR),
            ("multiply", [[[1, 0], [0, 1]], [[9, 8], [7, 6]]], [[9, 8], [7, 6]]),
            ("multiply", [[[1, 2], [3]], [[1], [1]]], ERR), ("multiply", [[], [[1]]], ERR),
            ("transpose", [[[1]]], [[1]]), ("transpose", [[[1, 2], [3, 4]]], [[1, 3], [2, 4]]),
            ("transpose", [[[1], [2], [3]]], [[1, 2, 3]]), ("transpose", [[[1, 2], [3]]], ERR),
            ("transpose", [[]], ERR), ("transpose", [[[]]], ERR),
            ("identity", [3], [[1, 0, 0], [0, 1, 0], [0, 0, 1]]), ("identity", [1], [[1]]), ("identity", [0], ERR)])

module("pqueue", """
pqueue: a min-priority queue of string values with integer priorities.
- push(value, priority); pop() removes and returns the value with the lowest
  priority; peek() returns it without removing it; size().
- Values with equal priority come out in the order they were pushed (FIFO).
- pop() and peek() on an empty queue report "empty" (TS: undefined; Go:
  ok == false).
""", r"""interface Item {
  value: string;
  priority: number;
  seq: number;
}

export class PriorityQueue {
  private readonly heap: Item[] = [];
  private seq = 0;

  size(): number {
    return this.heap.length;
  }

  push(value: string, priority: number): void {
    this.heap.push({ value, priority, seq: this.seq++ });
    this.up(this.heap.length - 1);
  }

  peek(): string | undefined {
    return this.heap.length > 0 ? this.heap[0].value : undefined;
  }

  pop(): string | undefined {
    if (this.heap.length === 0) return undefined;
    const top = this.heap[0];
    const last = this.heap.pop() as Item;
    if (this.heap.length > 0) {
      this.heap[0] = last;
      this.down(0);
    }
    return top.value;
  }

  private less(i: number, j: number): boolean {
    const a = this.heap[i];
    const b = this.heap[j];
    return a.priority < b.priority || (a.priority === b.priority && a.seq < b.seq);
  }

  private swap(i: number, j: number): void {
    [this.heap[i], this.heap[j]] = [this.heap[j], this.heap[i]];
  }

  private up(i: number): void {
    while (i > 0) {
      const parent = (i - 1) >> 1;
      if (!this.less(i, parent)) return;
      this.swap(i, parent);
      i = parent;
    }
  }

  private down(i: number): void {
    const n = this.heap.length;
    for (;;) {
      const l = 2 * i + 1;
      const r = l + 1;
      let m = i;
      if (l < n && this.less(l, m)) m = l;
      if (r < n && this.less(r, m)) m = r;
      if (m === i) return;
      this.swap(i, m);
      i = m;
    }
  }
}
""", r"""package evaltask

type pqItem struct {
	value    string
	priority int
	seq      int
}

type PriorityQueue struct {
	heap []pqItem
	seq  int
}

func NewPriorityQueue() *PriorityQueue { return &PriorityQueue{} }

func (q *PriorityQueue) Size() int { return len(q.heap) }

func (q *PriorityQueue) Push(value string, priority int) {
	q.heap = append(q.heap, pqItem{value, priority, q.seq})
	q.seq++
	q.up(len(q.heap) - 1)
}

func (q *PriorityQueue) Peek() (string, bool) {
	if len(q.heap) == 0 {
		return "", false
	}
	return q.heap[0].value, true
}

func (q *PriorityQueue) Pop() (string, bool) {
	if len(q.heap) == 0 {
		return "", false
	}
	top := q.heap[0]
	last := len(q.heap) - 1
	q.heap[0] = q.heap[last]
	q.heap = q.heap[:last]
	if len(q.heap) > 0 {
		q.down(0)
	}
	return top.value, true
}

func (q *PriorityQueue) less(i, j int) bool {
	a, b := q.heap[i], q.heap[j]
	return a.priority < b.priority || (a.priority == b.priority && a.seq < b.seq)
}

func (q *PriorityQueue) up(i int) {
	for i > 0 {
		parent := (i - 1) / 2
		if !q.less(i, parent) {
			return
		}
		q.heap[i], q.heap[parent] = q.heap[parent], q.heap[i]
		i = parent
	}
}

func (q *PriorityQueue) down(i int) {
	n := len(q.heap)
	for {
		l, r, m := 2*i+1, 2*i+2, i
		if l < n && q.less(l, m) {
			m = l
		}
		if r < n && q.less(r, m) {
			m = r
		}
		if m == i {
			return
		}
		q.heap[i], q.heap[m] = q.heap[m], q.heap[i]
		i = m
	}
}
""",
    bugs_ts=[("right child ignored", "      if (r < n && this.less(r, m)) m = r;\n", ""),
             ("ties not FIFO", "return a.priority < b.priority || (a.priority === b.priority && a.seq < b.seq);",
              "return a.priority < b.priority;")],
    bugs_go=[("right child ignored", "\t\tif r < n && q.less(r, m) {\n\t\t\tm = r\n\t\t}\n", ""),
             ("ties not FIFO", "return a.priority < b.priority || (a.priority == b.priority && a.seq < b.seq)",
              "return a.priority < b.priority")],
    visible=[(["push a 5", "push b 1", "push c 3", "push d 2", "pop", "pop", "pop", "pop", "pop"],
              ["ok", "ok", "ok", "ok", "b", "d", "c", "a", "empty"]),
             (["push x 1", "push y 1", "push z 1", "pop", "pop", "pop"], ["ok", "ok", "ok", "x", "y", "z"])],
    hidden=[(["peek", "pop", "size"], ["empty", "empty", "0"]),
            (["push a 3", "push b 1", "push c 2", "push d 0", "push e 4", "pop", "push f -1", "pop", "pop",
              "peek", "size", "pop", "pop", "pop", "pop"],
             ["ok", "ok", "ok", "ok", "ok", "d", "ok", "f", "b", "c", "3", "c", "a", "e", "empty"]),
            ([f"push v{i} {10 - i}" for i in range(10)] + ["pop"] * 10,
             ["ok"] * 10 + [f"v{9 - i}" for i in range(10)]),
            (["push a 2", "push b 1", "push c 2", "push d 1", "push e 2", "push f 1", "pop", "pop", "pop", "pop",
              "pop", "pop"], ["ok"] * 6 + ["b", "d", "f", "a", "c", "e"]),
            (["push a 1", "push b 5", "push c 5", "push d 2", "push e 4", "push f 3", "push g 6", "pop", "pop",
              "pop", "pop", "pop", "pop", "pop"], ["ok"] * 7 + ["a", "d", "f", "e", "b", "c", "g"])],
    script=True)

module("query", """
query: URL query strings as ordered lists of [key, value] pairs.
- parseQuery(qs): one leading "?" is ignored; the rest is split on "&"; empty
  segments are skipped; each segment splits at its FIRST "=" (no "=" means the
  value is ""). Then key and value are each decoded: "+" becomes a space and
  %XX escapes are decoded as UTF-8 bytes. A malformed escape (not two hex
  digits) or bytes that are not valid UTF-8 are an error.
- buildQuery(pairs): "key=value" pairs joined with "&"; letters, digits and the
  characters "-", "_", ".", "~" are kept, a space becomes "+", and every other
  byte of the UTF-8 encoding becomes %XX with uppercase hex.
Errors: TS throws URIError; Go returns a non-nil error.
""", r"""function decode(s: string): string {
  try {
    return decodeURIComponent(s.replace(/\+/g, ' '));
  } catch {
    throw new URIError(`malformed: ${s}`);
  }
}

function encode(s: string): string {
  return encodeURIComponent(s)
    .replace(/[!'()*]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())
    .replace(/%20/g, '+');
}

export function parseQuery(qs: string): [string, string][] {
  const text = qs.startsWith('?') ? qs.slice(1) : qs;
  const out: [string, string][] = [];
  for (const segment of text.split('&')) {
    if (segment === '') continue;
    const eq = segment.indexOf('=');
    const key = eq < 0 ? segment : segment.slice(0, eq);
    const value = eq < 0 ? '' : segment.slice(eq + 1);
    out.push([decode(key), decode(value)]);
  }
  return out;
}

export function buildQuery(pairs: [string, string][]): string {
  return pairs.map(([key, value]) => `${encode(key)}=${encode(value)}`).join('&');
}
""", r"""package evaltask

import (
	"fmt"
	"net/url"
	"strings"
	"unicode/utf8"
)

func decodeComponent(s string) (string, error) {
	out, err := url.QueryUnescape(s)
	if err != nil || !utf8.ValidString(out) {
		return "", fmt.Errorf("malformed: %s", s)
	}
	return out, nil
}

func encodeComponent(s string) string {
	return url.QueryEscape(s)
}

func ParseQuery(qs string) ([][2]string, error) {
	text := strings.TrimPrefix(qs, "?")
	out := [][2]string{}
	for _, segment := range strings.Split(text, "&") {
		if segment == "" {
			continue
		}
		key, value := segment, ""
		if eq := strings.Index(segment, "="); eq >= 0 {
			key, value = segment[:eq], segment[eq+1:]
		}
		k, err := decodeComponent(key)
		if err != nil {
			return nil, err
		}
		v, err := decodeComponent(value)
		if err != nil {
			return nil, err
		}
		out = append(out, [2]string{k, v})
	}
	return out, nil
}

func BuildQuery(pairs [][2]string) string {
	parts := make([]string, len(pairs))
	for i, p := range pairs {
		parts[i] = encodeComponent(p[0]) + "=" + encodeComponent(p[1])
	}
	return strings.Join(parts, "&")
}
""",
    bugs_ts=[("plus not decoded", "return decodeURIComponent(s.replace(/\\+/g, ' '));", "return decodeURIComponent(s);"),
             ("last '='", "const eq = segment.indexOf('=');", "const eq = segment.lastIndexOf('=');"),
             ("space as %20", "\n    .replace(/%20/g, '+');", ";")],
    bugs_go=[("plus not decoded", "out, err := url.QueryUnescape(s)", "out, err := url.PathUnescape(s)"),
             ("last '='", "if eq := strings.Index(segment, \"=\"); eq >= 0 {", "if eq := strings.LastIndex(segment, \"=\"); eq >= 0 {"),
             ("space as %20", "return url.QueryEscape(s)", "return strings.ReplaceAll(url.QueryEscape(s), \"+\", \"%20\")")],
    visible=[("parseQuery", ["?a=1&b=x+y&c=1=2"], [["a", "1"], ["b", "x y"], ["c", "1=2"]]),
             ("buildQuery", [[["q", "a b"]]], "q=a+b")],
    hidden=[("parseQuery", ["x=%26&y=%3D%3D"], [["x", "&"], ["y", "=="]]),
            ("parseQuery", ["&&a=1&&"], [["a", "1"]]), ("parseQuery", ["flag&k="], [["flag", ""], ["k", ""]]),
            ("parseQuery", ["?"], []), ("parseQuery", [""], []), ("parseQuery", ["??a=1"], [["?a", "1"]]),
            ("parseQuery", ["caf%C3%A9=cr%C3%A8me+br%C3%BBl%C3%A9e"], [["café", "crème brûlée"]]),
            ("parseQuery", ["a+b=c%2Bd"], [["a b", "c+d"]]),
            ("parseQuery", ["k=a=b&j=="], [["k", "a=b"], ["j", "="]]), ("parseQuery", ["a=%zz"], ERR),
            ("parseQuery", ["a=%C3"], ERR), ("parseQuery", ["a=%"], ERR), ("parseQuery", ["%4=1"], ERR),
            ("buildQuery", [[["a", "1"], ["b", "x&y=z"]]], "a=1&b=x%26y%3Dz"),
            ("buildQuery", [[["name", "café crème"]]], "name=caf%C3%A9+cr%C3%A8me"),
            ("buildQuery", [[["k", "-_.~!*'()"]]], "k=-_.~%21%2A%27%28%29"), ("buildQuery", [[]], ""),
            ("buildQuery", [[["", ""]]], "="), ("buildQuery", [[["a+b", "100%"]]], "a%2Bb=100%25")])

module("moneysplit", """
moneysplit: split an amount of cents in proportion to integer weights.
- splitMoney(total, weights): every share is floor(total * w / sum(weights));
  the cents left over go one each to the shares with the largest remainders
  (total * w mod sum), ties going to the earlier share. Shares sum to total.
- total must be >= 0; weights must be non-empty, every weight >= 0, and the
  weights must not all be 0. Anything else is an error.
Errors: TS throws RangeError; Go returns a non-nil error.
""", r"""export function splitMoney(total: number, weights: number[]): number[] {
  if (!Number.isInteger(total) || total < 0) throw new RangeError(`bad total ${total}`);
  if (weights.length === 0 || weights.some((w) => !Number.isInteger(w) || w < 0)) {
    throw new RangeError('bad weights');
  }
  const sum = weights.reduce((a, b) => a + b, 0);
  if (sum === 0) throw new RangeError('weights sum to 0');
  const shares = weights.map((w) => Math.floor((total * w) / sum));
  const remainders = weights.map((w) => (total * w) % sum);
  let left = total - shares.reduce((a, b) => a + b, 0);
  const order = weights.map((_, i) => i).sort((a, b) => remainders[b] - remainders[a] || a - b);
  for (const i of order) {
    if (left === 0) break;
    shares[i]++;
    left--;
  }
  return shares;
}
""", r"""package evaltask

import (
	"errors"
	"sort"
)

func SplitMoney(total int, weights []int) ([]int, error) {
	if total < 0 {
		return nil, errors.New("bad total")
	}
	if len(weights) == 0 {
		return nil, errors.New("bad weights")
	}
	sum := 0
	for _, w := range weights {
		if w < 0 {
			return nil, errors.New("bad weights")
		}
		sum += w
	}
	if sum == 0 {
		return nil, errors.New("weights sum to 0")
	}
	shares := make([]int, len(weights))
	remainders := make([]int, len(weights))
	left := total
	for i, w := range weights {
		shares[i] = total * w / sum
		remainders[i] = total * w % sum
		left -= shares[i]
	}
	order := make([]int, len(weights))
	for i := range order {
		order[i] = i
	}
	sort.SliceStable(order, func(a, b int) bool { return remainders[order[a]] > remainders[order[b]] })
	for _, i := range order {
		if left == 0 {
			break
		}
		shares[i]++
		left--
	}
	return shares, nil
}
""",
    bugs_ts=[("first shares get the cents",
              "const order = weights.map((_, i) => i).sort((a, b) => remainders[b] - remainders[a] || a - b);",
              "const order = weights.map((_, i) => i);"),
             ("zero sum allowed", "  if (sum === 0) throw new RangeError('weights sum to 0');\n", ""),
             ("negative weights allowed", "weights.some((w) => !Number.isInteger(w) || w < 0)",
              "weights.some((w) => !Number.isInteger(w))")],
    bugs_go=[("first shares get the cents",
              "\tsort.SliceStable(order, func(a, b int) bool { return remainders[order[a]] > remainders[order[b]] })\n", "\t_ = sort.SliceStable\n"),
             ("zero sum allowed", "\tif sum == 0 {\n\t\treturn nil, errors.New(\"weights sum to 0\")\n\t}\n", ""),
             ("negative weights allowed", "\t\tif w < 0 {\n\t\t\treturn nil, errors.New(\"bad weights\")\n\t\t}\n", "")],
    visible=[("splitMoney", [100, [1, 3, 3]], [14, 43, 43])],
    hidden=[("splitMoney", [100, [1, 1, 1]], [34, 33, 33]), ("splitMoney", [10, [1, 2, 2]], [2, 4, 4]),
            ("splitMoney", [0, [1, 2]], [0, 0]), ("splitMoney", [7, [0, 1]], [0, 7]),
            ("splitMoney", [5, [1, 1, 1, 1, 1, 1]], [1, 1, 1, 1, 1, 0]), ("splitMoney", [1, [1, 1]], [1, 0]),
            ("splitMoney", [101, [50, 50, 1]], [50, 50, 1]), ("splitMoney", [100, [3, 3, 1]], [43, 43, 14]),
            ("splitMoney", [1000, [1, 2, 3, 4]], [100, 200, 300, 400]), ("splitMoney", [10, [3, 3, 3]], [4, 3, 3]),
            ("splitMoney", [100, [2, 1, 1]], [50, 25, 25]), ("splitMoney", [9, [1, 4, 4]], [1, 4, 4]),
            ("splitMoney", [11, [1, 4, 4]], [1, 5, 5]), ("splitMoney", [5, []], ERR), ("splitMoney", [5, [0, 0]], ERR),
            ("splitMoney", [5, [-1, 2]], ERR), ("splitMoney", [-5, [1]], ERR)])

module("intervals", """
intervals: merge half-open integer intervals [start, end).
- mergeIntervals(list): returns the union as a list of disjoint intervals
  sorted by start. Overlapping intervals merge, and so do touching ones
  ([1, 3) and [3, 5) become [1, 5)). Empty intervals (start == end) are dropped.
  An interval with start > end is an error.
Errors: TS throws RangeError; Go returns a non-nil error.
""", r"""export function mergeIntervals(list: [number, number][]): [number, number][] {
  for (const [start, end] of list) {
    if (start > end) throw new RangeError(`bad interval [${start}, ${end})`);
  }
  const sorted = list.filter(([start, end]) => start < end).sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  const out: [number, number][] = [];
  for (const [start, end] of sorted) {
    const last = out[out.length - 1];
    if (last !== undefined && start <= last[1]) {
      last[1] = Math.max(last[1], end);
    } else {
      out.push([start, end]);
    }
  }
  return out;
}
""", r"""package evaltask

import (
	"fmt"
	"sort"
)

func MergeIntervals(list [][2]int) ([][2]int, error) {
	var sorted [][2]int
	for _, iv := range list {
		if iv[0] > iv[1] {
			return nil, fmt.Errorf("bad interval [%d, %d)", iv[0], iv[1])
		}
		if iv[0] < iv[1] {
			sorted = append(sorted, iv)
		}
	}
	sort.Slice(sorted, func(i, j int) bool {
		if sorted[i][0] != sorted[j][0] {
			return sorted[i][0] < sorted[j][0]
		}
		return sorted[i][1] < sorted[j][1]
	})
	out := [][2]int{}
	for _, iv := range sorted {
		if n := len(out); n > 0 && iv[0] <= out[n-1][1] {
			if iv[1] > out[n-1][1] {
				out[n-1][1] = iv[1]
			}
		} else {
			out = append(out, iv)
		}
	}
	return out, nil
}
""",
    bugs_ts=[("not sorted", ".filter(([start, end]) => start < end).sort((a, b) => a[0] - b[0] || a[1] - b[1]);",
              ".filter(([start, end]) => start < end);"),
             ("touching not merged", "if (last !== undefined && start <= last[1]) {", "if (last !== undefined && start < last[1]) {"),
             ("empty kept", "list.filter(([start, end]) => start < end)", "list.filter(([start, end]) => start <= end)")],
    bugs_go=[("not sorted", "\tsort.Slice(sorted, func(i, j int) bool {\n\t\tif sorted[i][0] != sorted[j][0] {\n\t\t\treturn sorted[i][0] < sorted[j][0]\n\t\t}\n\t\treturn sorted[i][1] < sorted[j][1]\n\t})\n", "\t_ = sort.Slice\n"),
             ("touching not merged", "n > 0 && iv[0] <= out[n-1][1] {", "n > 0 && iv[0] < out[n-1][1] {"),
             ("empty kept", "\t\tif iv[0] < iv[1] {\n\t\t\tsorted = append(sorted, iv)\n\t\t}", "\t\tsorted = append(sorted, iv)")],
    visible=[("mergeIntervals", [[[5, 7], [1, 3], [2, 4]]], [[1, 4], [5, 7]])],
    hidden=[("mergeIntervals", [[[1, 3], [3, 5]]], [[1, 5]]), ("mergeIntervals", [[[1, 10], [2, 3]]], [[1, 10]]),
            ("mergeIntervals", [[[4, 4], [1, 2]]], [[1, 2]]), ("mergeIntervals", [[]], []),
            ("mergeIntervals", [[[3, 1]]], ERR), ("mergeIntervals", [[[1, 2], [2, 2], [2, 3]]], [[1, 3]]),
            ("mergeIntervals", [[[0, 1], [5, 6], [2, 3]]], [[0, 1], [2, 3], [5, 6]]),
            ("mergeIntervals", [[[-5, -1], [-1, 0]]], [[-5, 0]]), ("mergeIntervals", [[[2, 2]]], []),
            ("mergeIntervals", [[[1, 5], [2, 3], [4, 8], [10, 12], [9, 10]]], [[1, 8], [9, 12]])])

module("wordwrap", """
wordwrap: greedy word wrapping.
- wrap(text, width): words are the runs of non-whitespace characters (spaces,
  tabs and newlines all separate words). A word longer than width is cut into
  pieces of width characters (the last piece may be shorter), which then act as
  separate words. Lines are filled greedily: the next word joins the current
  line (with one space) when the result is at most width characters, otherwise
  it starts a new line. Returns the lines; no words gives no lines.
- width must be >= 1, else an error (TS: RangeError; Go: a non-nil error).
Texts are ASCII.
""", r"""export function wrap(text: string, width: number): string[] {
  if (!Number.isInteger(width) || width < 1) throw new RangeError(`bad width ${width}`);
  const words = text.split(/\s+/).filter((w) => w !== '');
  const pieces: string[] = [];
  for (const word of words) {
    for (let i = 0; i < word.length; i += width) pieces.push(word.slice(i, i + width));
  }
  const lines: string[] = [];
  let line = '';
  for (const piece of pieces) {
    if (line === '') line = piece;
    else if (line.length + 1 + piece.length <= width) line += ' ' + piece;
    else {
      lines.push(line);
      line = piece;
    }
  }
  if (line !== '') lines.push(line);
  return lines;
}
""", r"""package evaltask

import (
	"fmt"
	"strings"
)

func Wrap(text string, width int) ([]string, error) {
	if width < 1 {
		return nil, fmt.Errorf("bad width %d", width)
	}
	var pieces []string
	for _, word := range strings.Fields(text) {
		for i := 0; i < len(word); i += width {
			end := i + width
			if end > len(word) {
				end = len(word)
			}
			pieces = append(pieces, word[i:end])
		}
	}
	lines := []string{}
	line := ""
	for _, piece := range pieces {
		switch {
		case line == "":
			line = piece
		case len(line)+1+len(piece) <= width:
			line += " " + piece
		default:
			lines = append(lines, line)
			line = piece
		}
	}
	if line != "" {
		lines = append(lines, line)
	}
	return lines, nil
}
""",
    bugs_ts=[("off by one", "else if (line.length + 1 + piece.length <= width)", "else if (line.length + 1 + piece.length < width)"),
             ("long words kept", "for (let i = 0; i < word.length; i += width) pieces.push(word.slice(i, i + width));",
              "pieces.push(word);"),
             ("only spaces separate", "const words = text.split(/\\s+/).filter((w) => w !== '');",
              "const words = text.split(' ').filter((w) => w !== '');")],
    bugs_go=[("off by one", "case len(line)+1+len(piece) <= width:", "case len(line)+1+len(piece) < width:"),
             ("long words kept", "\t\tfor i := 0; i < len(word); i += width {\n\t\t\tend := i + width\n\t\t\tif end > len(word) {\n\t\t\t\tend = len(word)\n\t\t\t}\n\t\t\tpieces = append(pieces, word[i:end])\n\t\t}\n",
              "\t\tpieces = append(pieces, word)\n"),
             ("only spaces separate", "for _, word := range strings.Fields(text) {",
              "for _, word := range strings.Split(text, \" \") {\n\t\tif word == \"\" {\n\t\t\tcontinue\n\t\t}")],
    visible=[("wrap", ["the quick brown fox", 9], ["the quick", "brown fox"]),
             ("wrap", ["abcdefghij", 4], ["abcd", "efgh", "ij"])],
    hidden=[("wrap", ["a bcdefgh i", 3], ["a", "bcd", "efg", "h i"]), ("wrap", ["one two", 7], ["one two"]),
            ("wrap", ["one two", 6], ["one", "two"]), ("wrap", ["a b c d", 1], ["a", "b", "c", "d"]),
            ("wrap", ["  lots   of\tspace\nhere  ", 8], ["lots of", "space", "here"]), ("wrap", ["", 5], []),
            ("wrap", ["   ", 5], []), ("wrap", ["word", 0], ERR), ("wrap", ["abc", 1], ["a", "b", "c"]),
            ("wrap", ["xx yyyyyy zz", 4], ["xx", "yyyy", "yy", "zz"])])

module("base64", """
base64: standard Base64 (RFC 4648 alphabet A-Z a-z 0-9 + /, "=" padding).
- b64encode(bytes): the padded encoding ("" for no bytes).
- b64decode(text): the bytes. The length must be a multiple of 4; only
  alphabet characters are allowed, plus "=" as the last one or two characters
  of the final block. Anything else is an error (TS: Error; Go: a non-nil
  error).
""", r"""const ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

export function b64encode(bytes: number[]): string {
  let out = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    const n = (bytes[i] << 16) | (b1 << 8) | b2;
    out += ALPHABET[(n >> 18) & 63] + ALPHABET[(n >> 12) & 63];
    out += i + 1 < bytes.length ? ALPHABET[(n >> 6) & 63] : '=';
    out += i + 2 < bytes.length ? ALPHABET[n & 63] : '=';
  }
  return out;
}

export function b64decode(text: string): number[] {
  if (text.length % 4 !== 0) throw new Error('length is not a multiple of 4');
  const out: number[] = [];
  for (let i = 0; i < text.length; i += 4) {
    const block = text.slice(i, i + 4);
    const pad = block.endsWith('==') ? 2 : block.endsWith('=') ? 1 : 0;
    if (pad > 0 && i + 4 !== text.length) throw new Error('padding before the end');
    let n = 0;
    for (let j = 0; j < 4; j++) {
      const v = j >= 4 - pad ? 0 : ALPHABET.indexOf(block[j]);
      if (v < 0) throw new Error(`bad character ${block[j]}`);
      n = (n << 6) | v;
    }
    out.push((n >> 16) & 255);
    if (pad < 2) out.push((n >> 8) & 255);
    if (pad < 1) out.push(n & 255);
  }
  return out;
}
""", r"""package evaltask

import (
	"errors"
	"strings"
)

const b64Alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

func B64Encode(data []byte) string {
	var b strings.Builder
	for i := 0; i < len(data); i += 3 {
		var b1, b2 int
		if i+1 < len(data) {
			b1 = int(data[i+1])
		}
		if i+2 < len(data) {
			b2 = int(data[i+2])
		}
		n := int(data[i])<<16 | b1<<8 | b2
		b.WriteByte(b64Alphabet[n>>18&63])
		b.WriteByte(b64Alphabet[n>>12&63])
		if i+1 < len(data) {
			b.WriteByte(b64Alphabet[n>>6&63])
		} else {
			b.WriteByte('=')
		}
		if i+2 < len(data) {
			b.WriteByte(b64Alphabet[n&63])
		} else {
			b.WriteByte('=')
		}
	}
	return b.String()
}

func B64Decode(text string) ([]byte, error) {
	if len(text)%4 != 0 {
		return nil, errors.New("length is not a multiple of 4")
	}
	out := []byte{}
	for i := 0; i < len(text); i += 4 {
		block := text[i : i+4]
		pad := 0
		if strings.HasSuffix(block, "==") {
			pad = 2
		} else if strings.HasSuffix(block, "=") {
			pad = 1
		}
		if pad > 0 && i+4 != len(text) {
			return nil, errors.New("padding before the end")
		}
		n := 0
		for j := 0; j < 4; j++ {
			v := 0
			if j < 4-pad {
				v = strings.IndexByte(b64Alphabet, block[j])
			}
			if v < 0 {
				return nil, errors.New("bad character")
			}
			n = n<<6 | v
		}
		out = append(out, byte(n>>16))
		if pad < 2 {
			out = append(out, byte(n>>8))
		}
		if pad < 1 {
			out = append(out, byte(n))
		}
	}
	return out, nil
}
""",
    bugs_ts=[("url-safe alphabet", "0123456789+/';", "0123456789-_';"),
             ("single padding", "out += i + 1 < bytes.length ? ALPHABET[(n >> 6) & 63] : '=';",
              "out += i + 1 < bytes.length ? ALPHABET[(n >> 6) & 63] : '';"),
             ("padding mid-text accepted", "    if (pad > 0 && i + 4 !== text.length) throw new Error('padding before the end');\n", "")],
    bugs_go=[("url-safe alphabet", "0123456789+/\"", "0123456789-_\""),
             ("single padding", "\t\t\tb.WriteByte(b64Alphabet[n>>6&63])\n\t\t} else {\n\t\t\tb.WriteByte('=')\n\t\t}",
              "\t\t\tb.WriteByte(b64Alphabet[n>>6&63])\n\t\t}"),
             ("padding mid-text accepted", "\t\tif pad > 0 && i+4 != len(text) {\n\t\t\treturn nil, errors.New(\"padding before the end\")\n\t\t}\n", "")],
    visible=[("b64encode", [[77]], "TQ=="), ("b64encode", [[251, 255]], "+/8=")],
    hidden=[("b64encode", [[]], ""), ("b64encode", [[77, 97]], "TWE="), ("b64encode", [[77, 97, 110]], "TWFu"),
            ("b64encode", [[0, 0, 0, 255, 255, 255]], "AAAA////"), ("b64encode", [[62 << 2]], "+A=="),
            ("b64decode", ["TWFu"], [77, 97, 110]), ("b64decode", ["TQ=="], [77]), ("b64decode", ["TWE="], [77, 97]),
            ("b64decode", [""], []), ("b64decode", ["+/8="], [251, 255]), ("b64decode", ["TQ="], ERR),
            ("b64decode", ["T@=="], ERR), ("b64decode", ["TQ==TWFu"], ERR), ("b64decode", ["A==="], ERR),
            ("b64decode", ["===="], ERR), ("b64decode", ["TW-u"], ERR)])

assert len(MODULES) == 12


# ================================================================== script drivers
TS_DRIVERS = {
    "ledger": """import {{ Ledger, LedgerError }} from '{root}/src/ledger.ts';

function run(ops: string[]): string[] {{
  const ledger = new Ledger();
  return ops.map((op) => {{
    const [cmd, a, b, c] = op.split(' ');
    try {{
      switch (cmd) {{
        case 'open':
          ledger.open(a);
          return 'ok';
        case 'deposit':
          ledger.deposit(a, Number(b));
          return 'ok';
        case 'withdraw':
          ledger.withdraw(a, Number(b));
          return 'ok';
        case 'transfer':
          ledger.transfer(a, b, Number(c));
          return 'ok';
        case 'balance':
          return String(ledger.balance(a));
        case 'history':
          return ledger.history(a).join(',');
        case 'mutate': {{
          const h = ledger.history(a);
          if (h.length > 0) h[0] = 999;
          h.push(999);
          return 'ok';
        }}
      }}
    }} catch (e) {{
      if (e instanceof LedgerError) return `error ${{e.code}}`;
      throw e;
    }}
    throw new Error(`bad op ${{op}}`);
  }});
}}
""",
    "lru": """import {{ LRU }} from '{root}/src/lru.ts';

function run(ops: string[]): string[] {{
  let cache = new LRU(0);
  return ops.map((op) => {{
    const [cmd, a, b] = op.split(' ');
    switch (cmd) {{
      case 'new':
        cache = new LRU(Number(a));
        return 'ok';
      case 'put':
        cache.put(a, b);
        return 'ok';
      case 'get':
        return cache.get(a) ?? 'miss';
      case 'size':
        return String(cache.size());
      case 'keys':
        return cache.keys().join(',');
    }}
    throw new Error(`bad op ${{op}}`);
  }});
}}
""",
    "pqueue": """import {{ PriorityQueue }} from '{root}/src/pqueue.ts';

function run(ops: string[]): string[] {{
  const queue = new PriorityQueue();
  return ops.map((op) => {{
    const [cmd, a, b] = op.split(' ');
    switch (cmd) {{
      case 'push':
        queue.push(a, Number(b));
        return 'ok';
      case 'pop':
        return queue.pop() ?? 'empty';
      case 'peek':
        return queue.peek() ?? 'empty';
      case 'size':
        return String(queue.size());
    }}
    throw new Error(`bad op ${{op}}`);
  }});
}}
""",
}

GO_DRIVERS = {
    "ledger": """func runLedger(ops []string) []string {
	l := NewLedger()
	out := make([]string, len(ops))
	for i, op := range ops {
		f := append(strings.Fields(op), "", "", "")
		n := func(s string) int { v, _ := strconv.Atoi(s); return v }
		var err error
		res := "ok"
		switch f[0] {
		case "open":
			err = l.Open(f[1])
		case "deposit":
			err = l.Deposit(f[1], n(f[2]))
		case "withdraw":
			err = l.Withdraw(f[1], n(f[2]))
		case "transfer":
			err = l.Transfer(f[1], f[2], n(f[3]))
		case "balance":
			var b int
			b, err = l.Balance(f[1])
			res = strconv.Itoa(b)
		case "history":
			var h []int
			h, err = l.History(f[1])
			parts := make([]string, len(h))
			for j, v := range h {
				parts[j] = strconv.Itoa(v)
			}
			res = strings.Join(parts, ",")
		case "mutate":
			var h []int
			h, err = l.History(f[1])
			if len(h) > 0 {
				h[0] = 999
			}
		default:
			panic("bad op " + op)
		}
		var le *LedgerError
		if errors.As(err, &le) {
			res = "error " + le.Code
		} else if err != nil {
			panic(err)
		}
		out[i] = res
	}
	return out
}
""",
    "lru": """func runLRU(ops []string) []string {
	c := NewLRU(0)
	out := make([]string, len(ops))
	for i, op := range ops {
		f := append(strings.Fields(op), "", "")
		switch f[0] {
		case "new":
			n, _ := strconv.Atoi(f[1])
			c = NewLRU(n)
			out[i] = "ok"
		case "put":
			c.Put(f[1], f[2])
			out[i] = "ok"
		case "get":
			v, ok := c.Get(f[1])
			if !ok {
				v = "miss"
			}
			out[i] = v
		case "size":
			out[i] = strconv.Itoa(c.Size())
		case "keys":
			out[i] = strings.Join(c.Keys(), ",")
		default:
			panic("bad op " + op)
		}
	}
	return out
}
""",
    "pqueue": """func runPQueue(ops []string) []string {
	q := NewPriorityQueue()
	out := make([]string, len(ops))
	for i, op := range ops {
		f := append(strings.Fields(op), "", "")
		switch f[0] {
		case "push":
			p, _ := strconv.Atoi(f[2])
			q.Push(f[1], p)
			out[i] = "ok"
		case "pop", "peek":
			var v string
			var ok bool
			if f[0] == "pop" {
				v, ok = q.Pop()
			} else {
				v, ok = q.Peek()
			}
			if !ok {
				v = "empty"
			}
			out[i] = v
		case "size":
			out[i] = strconv.Itoa(q.Size())
		default:
			panic("bad op " + op)
		}
	}
	return out
}
""",
}
GO_DRIVER_NAMES = {"ledger": "runLedger", "lru": "runLRU", "pqueue": "runPQueue"}


def title(name):
    return {"lru": "LRU", "pqueue": "PQueue", "moneysplit": "MoneySplit", "wordwrap": "WordWrap",
            "base64": "Base64"}.get(name, name.capitalize())


# ================================================================== test emitters
def ts_test(name, mod, cases, hidden):
    root = "../.." if hidden else ".."
    label = "hidden: " if hidden else ""
    lines = ["import { test } from 'node:test';", "import assert from 'node:assert/strict';"]
    if mod["script"]:
        lines.append(TS_DRIVERS[name].format(root=root))
        for i, (ops, want) in enumerate(cases):
            lines.append(f"test('{label}{name} script {i + 1}', () => {{\n  assert.deepEqual(run({ts_lit(ops)}), {ts_lit(want)});\n}});\n")
        return "\n".join(lines)
    fns = sorted({c[0] for c in cases})
    lines.append(f"import {{ {', '.join(fns)} }} from '{root}/src/{name}.ts';\n")
    body = []
    for fn, args, want in cases:
        call = f"{fn}({', '.join(ts_lit(a) for a in args)})"
        if want is ERR:
            body.append(f"  assert.throws(() => {call}, {q(call)});")
        else:
            body.append(f"  assert.deepEqual({call}, {ts_lit(want)}, {q(call)});")
    lines.append(f"test('{label}{name}', () => {{\n" + "\n".join(body) + "\n});\n")
    return "\n".join(lines)


def go_test(name, mod, cases, hidden):
    kind = "Hidden" if hidden else "Visible"
    if mod["script"]:
        driver = GO_DRIVER_NAMES[name]
        out = "package evaltask\n\n"
        if not hidden:
            imports = ['"errors"', '"reflect"', '"strconv"', '"strings"', '"testing"'] if name == "ledger" else \
                      ['"reflect"', '"strconv"', '"strings"', '"testing"']
            out += "import (\n" + "".join(f"\t{i}\n" for i in imports) + ")\n\n" + GO_DRIVERS[name] + "\n"
        else:
            out += 'import (\n\t"reflect"\n\t"testing"\n)\n\n'
        for i, (ops, want) in enumerate(cases):
            out += (f"func Test{kind}{title(name)}Script{i + 1}(t *testing.T) {{\n"
                    f"\tgot := {driver}({go_lit(ops, '[]string')})\n"
                    f"\twant := {go_lit(want, '[]string')}\n"
                    f"\tif !reflect.DeepEqual(got, want) {{\n\t\tt.Fatalf(\"got %q, want %q\", got, want)\n\t}}\n}}\n\n")
        return out.rstrip("\n") + "\n"
    body = []
    for fn, args, want in cases:
        _ts_name, go_name, arg_types, ret, fallible = SIGS[fn]
        call = f"{go_name}({', '.join(go_lit(a, t) for a, t in zip(args, arg_types))})"
        label = q(call)
        verb = go_verb(ret)
        if want is ERR:
            body.append(f"\tif _, err := {call}; err == nil {{\n\t\tt.Errorf(\"%s: expected an error\", {label})\n\t}}")
        elif fallible:
            body.append(f"\tif got, err := {call}; err != nil || fmt.Sprintf(\"{verb}\", got) != fmt.Sprintf(\"{verb}\", {go_lit(want, ret)}) {{\n"
                        f"\t\tt.Errorf(\"%s: got {verb}, %v\", {label}, got, err)\n\t}}")
        else:
            body.append(f"\tif got := {call}; fmt.Sprintf(\"{verb}\", got) != fmt.Sprintf(\"{verb}\", {go_lit(want, ret)}) {{\n"
                        f"\t\tt.Errorf(\"%s: got {verb}\", {label}, got)\n\t}}")
    imports = ['"fmt"', '"testing"'] if any(w is not ERR for _f, _a, w in cases) else ['"testing"']
    return ("package evaltask\n\nimport (\n" + "".join(f"\t{i}\n" for i in imports) + ")\n\n"
            f"func Test{kind}{title(name)}(t *testing.T) {{\n" + "\n".join(body) + "\n}\n")


def _apply(src, bugs, name):
    for desc, good, bad in bugs:
        assert src.count(good) == 1, (name, desc)
        src = src.replace(good, bad)
    return src


PROMPT = ("This repository has 12 small, independent modules ({files}). Each one has bugs: "
          "its tests fail, and the comment at the top of each module describes the intended "
          "behaviour. Fix all the modules. {cmd} must pass, and every module will also be checked "
          "against further edge cases from its comment. Do not change the tests.")


def _task(lang):
    repo, hidden, ref, mutant = {}, {}, {}, {}
    protected = []
    for name, mod in MODULES.items():
        if lang == "ts":
            path = f"src/{name}.ts"
            src = comment(mod["doc"]) + "\n" + mod["ts"]
            repo[path] = _apply(src, mod["bugs_ts"], name)
            ref[path] = src
            repo[f"test/{name}.test.ts"] = ts_test(name, mod, mod["visible"], False)
            hidden[f"{name}.hidden.test.ts"] = ts_test(name, mod, mod["hidden"], True)
        else:
            path = f"{name}.go"
            src = comment(mod["doc"], go_style=True) + mod["go"]
            repo[path] = _apply(src, mod["bugs_go"], name)
            ref[path] = src
            repo[f"{name}_visible_test.go"] = go_test(name, mod, mod["visible"], False)
            protected.append(f"{name}_visible_test.go")
            hidden[f"{name}_hidden_test.go"] = go_test(name, mod, mod["hidden"], True)
        if name == "intervals":
            bugs = mod["bugs_ts"] if lang == "ts" else mod["bugs_go"]
            mutant[path] = _apply(src, [b for b in bugs if b[0] == "touching not merged"], name)
    if lang == "ts":
        files = ", ".join(f"src/{n}.ts" for n in MODULES)
        return {"prompt": PROMPT.format(files=files, cmd="npm test (and npm run typecheck)"),
                "repo": {**repo, "package.json": _ts.PKG}, "hidden": hidden, "ref": ref, "mutant": mutant,
                "check": {**_ts.CHECK, **LONG_LIMITS}}
    files = ", ".join(f"{n}.go" for n in MODULES)
    return {"prompt": PROMPT.format(files=files, cmd="go test ./..."),
            "repo": {**repo, "go.mod": _go.GO_MOD}, "hidden": hidden, "ref": ref, "mutant": mutant,
            "check": {**_go.CHECK, "protected": protected + ["go.mod"], **LONG_LIMITS}}


TASKS = {"ts": _task("ts"), "go": _task("go")}
HIDDEN_COUNT = sum(len(m["hidden"]) for m in MODULES.values())
