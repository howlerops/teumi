"""L4-shared (long tier, ts + go): three coupled changes around a shared helper.
  1. common/money: formatMoney(cents) -> formatAmount(cents, currency) (renamed,
     new required parameter, currency-specific symbol).
  2. migrate every feature module (9 packages, 16 call sites) to formatAmount,
     passing the currency of the record being formatted.
  3. add a "change since last time" function to 4 of those modules, which needs
     a NEW shared helper formatChange(cents, currency).
Parts 2 and 3 touch the same files and part 3 extends the file part 1 rewrites.
Hidden tests cover the helper, every module (all currencies) and the 4 new
functions, and scan the sources for the old helper. Mutant: formatChange puts a
"+" on a zero change."""
import json
import re

from taskdefs import go as _go
from taskdefs import ts as _ts

TIER = "L4-shared"
LONG_LIMITS = {"max_turns": 120, "timeout_s": 1800}
SYMBOLS = {"USD": "$", "EUR": "€", "GBP": "£"}


# ------------------------------------------------------------------ model
def amount(c, cur):
    sign = "-" if c < 0 else ""
    a = abs(c)
    return f"{sign}{SYMBOLS[cur]}{a // 100:,}.{a % 100:02d}"


def change(c, cur):
    return "+" + amount(c, cur) if c > 0 else amount(c, cur)


def half_up(n, d):
    return (n * 2 + d) // (2 * d) if n >= 0 else -((-n * 2 + d) // (2 * d))


# Feature modules: name -> (record fields [(ts, go, kind)], functions)
# kinds: str, int (cents/qty), cur, items (orders), rows (reports)
MODULES = {
    "invoices": {
        "type": ("Invoice", [("id", "ID", "str"), ("totalCents", "TotalCents", "int"), ("currency", "Currency", "cur"),
                             ("due", "Due", "str")]),
        "ts": """export function invoiceLine(inv: Invoice): string {
  return `Invoice ${inv.id}: ${«inv.totalCents¦inv.currency»} due ${inv.due}`;
}
""",
        "go": """func InvoiceLine(inv Invoice) string {
	return fmt.Sprintf("Invoice %s: %s due %s", inv.ID, «inv.TotalCents¦inv.Currency», inv.Due)
}
""",
        "fns": {"invoiceLine": lambda inv: f"Invoice {inv['id']}: {amount(inv['totalCents'], inv['currency'])} due {inv['due']}"},
        "change": ("invoiceChange", "InvoiceChange", "previous", "current",
                   lambda p, c: f"Invoice {c['id']}: {change(c['totalCents'] - p['totalCents'], c['currency'])} since {p['id']}",
                   "`Invoice ${current.id}: ${formatChange(current.totalCents - previous.totalCents, current.currency)} since ${previous.id}`",
                   'fmt.Sprintf("Invoice %s: %s since %s", current.ID, money.FormatChange(current.TotalCents-previous.TotalCents, current.Currency), previous.ID)',
                   '"Invoice <current id>: <change in totalCents (current - previous)> since <previous id>"'),
    },
    "subscriptions": {
        "type": ("Subscription", [("plan", "Plan", "str"), ("monthlyCents", "MonthlyCents", "int"),
                                  ("currency", "Currency", "cur")]),
        "ts": """export function planLine(sub: Subscription): string {
  return `${sub.plan}: ${«sub.monthlyCents¦sub.currency»}/month, ${«sub.monthlyCents * 12¦sub.currency»}/year`;
}
""",
        "go": """func PlanLine(sub Subscription) string {
	return fmt.Sprintf("%s: %s/month, %s/year", sub.Plan, «sub.MonthlyCents¦sub.Currency», «sub.MonthlyCents*12¦sub.Currency»)
}
""",
        "fns": {"planLine": lambda s: f"{s['plan']}: {amount(s['monthlyCents'], s['currency'])}/month, "
                                      f"{amount(s['monthlyCents'] * 12, s['currency'])}/year"},
        "change": ("priceChange", "PriceChange", "before", "after",
                   lambda b, a: f"{a['plan']}: {change(a['monthlyCents'] - b['monthlyCents'], a['currency'])}/month",
                   "`${after.plan}: ${formatChange(after.monthlyCents - before.monthlyCents, after.currency)}/month`",
                   'fmt.Sprintf("%s: %s/month", after.Plan, money.FormatChange(after.MonthlyCents-before.MonthlyCents, after.Currency))',
                   '"<after plan>: <change in monthlyCents (after - before)>/month"'),
    },
    "wallet": {
        "type": ("Wallet", [("owner", "Owner", "str"), ("balanceCents", "BalanceCents", "int"), ("currency", "Currency", "cur")]),
        "ts": """export function balanceLine(w: Wallet): string {
  return `${w.owner} has ${«w.balanceCents¦w.currency»}`;
}
""",
        "go": """func BalanceLine(w Wallet) string {
	return fmt.Sprintf("%s has %s", w.Owner, «w.BalanceCents¦w.Currency»)
}
""",
        "fns": {"balanceLine": lambda w: f"{w['owner']} has {amount(w['balanceCents'], w['currency'])}"},
        "change": ("walletChange", "WalletChange", "before", "after",
                   lambda b, a: f"{a['owner']}: {change(a['balanceCents'] - b['balanceCents'], a['currency'])}",
                   "`${after.owner}: ${formatChange(after.balanceCents - before.balanceCents, after.currency)}`",
                   'fmt.Sprintf("%s: %s", after.Owner, money.FormatChange(after.BalanceCents-before.BalanceCents, after.Currency))',
                   '"<after owner>: <change in balanceCents (after - before)>"'),
    },
    "budgets": {
        "type": ("Budget", [("name", "Name", "str"), ("limitCents", "LimitCents", "int"), ("spentCents", "SpentCents", "int"),
                            ("currency", "Currency", "cur")]),
        "ts": """export function budgetLines(b: Budget): string[] {
  return [
    `${b.name}: spent ${«b.spentCents¦b.currency»} of ${«b.limitCents¦b.currency»}`,
    `remaining ${«b.limitCents - b.spentCents¦b.currency»}`,
  ];
}
""",
        "go": """func BudgetLines(b Budget) []string {
	return []string{
		fmt.Sprintf("%s: spent %s of %s", b.Name, «b.SpentCents¦b.Currency», «b.LimitCents¦b.Currency»),
		"remaining " + «b.LimitCents-b.SpentCents¦b.Currency»,
	}
}
""",
        "fns": {"budgetLines": lambda b: [f"{b['name']}: spent {amount(b['spentCents'], b['currency'])} of "
                                          f"{amount(b['limitCents'], b['currency'])}",
                                          f"remaining {amount(b['limitCents'] - b['spentCents'], b['currency'])}"]},
        "change": ("budgetChange", "BudgetChange", "previous", "current",
                   lambda p, c: f"{c['name']}: {change(c['spentCents'] - p['spentCents'], c['currency'])} spent since last check",
                   "`${current.name}: ${formatChange(current.spentCents - previous.spentCents, current.currency)} spent since last check`",
                   'fmt.Sprintf("%s: %s spent since last check", current.Name, money.FormatChange(current.SpentCents-previous.SpentCents, current.Currency))',
                   '"<current name>: <change in spentCents (current - previous)> spent since last check"'),
    },
    "orders": {
        "type": ("Order", [("id", "ID", "str"), ("items", "Items", "items"), ("currency", "Currency", "cur")]),
        "ts_extra": """export interface Item {
  name: string;
  qty: number;
  unitCents: number;
}

""",
        "go_extra": """type Item struct {
	Name      string
	Qty       int64
	UnitCents int64
}

""",
        "ts": """export function orderLines(o: Order): string[] {
  const lines = o.items.map((it) => `${it.qty} x ${it.name} @ ${«it.unitCents¦o.currency»}`);
  const total = sumCents(o.items.map((it) => it.qty * it.unitCents));
  return [`Order ${o.id}`, ...lines, `total ${«total¦o.currency»}`];
}
""",
        "go": """func OrderLines(o Order) []string {
	lines := []string{"Order " + o.ID}
	var amounts []int64
	for _, it := range o.Items {
		lines = append(lines, fmt.Sprintf("%d x %s @ %s", it.Qty, it.Name, «it.UnitCents¦o.Currency»))
		amounts = append(amounts, it.Qty*it.UnitCents)
	}
	return append(lines, "total "+«money.SumCents(amounts)¦o.Currency»)
}
""",
        "fns": {"orderLines": lambda o: [f"Order {o['id']}"]
                + [f"{i['qty']} x {i['name']} @ {amount(i['unitCents'], o['currency'])}" for i in o["items"]]
                + [f"total {amount(sum(i['qty'] * i['unitCents'] for i in o['items']), o['currency'])}"]},
    },
    "payroll": {
        "type": ("Payslip", [("employee", "Employee", "str"), ("grossCents", "GrossCents", "int"),
                             ("taxCents", "TaxCents", "int"), ("currency", "Currency", "cur")]),
        "ts": """export function payslip(p: Payslip): string[] {
  return [
    p.employee,
    `gross ${«p.grossCents¦p.currency»}`,
    `tax ${«p.taxCents¦p.currency»}`,
    `net ${«p.grossCents - p.taxCents¦p.currency»}`,
  ];
}
""",
        "go": """func PayslipLines(p Payslip) []string {
	return []string{
		p.Employee,
		"gross " + «p.GrossCents¦p.Currency»,
		"tax " + «p.TaxCents¦p.Currency»,
		"net " + «p.GrossCents-p.TaxCents¦p.Currency»,
	}
}
""",
        "fns": {"payslip": lambda p: [p["employee"], f"gross {amount(p['grossCents'], p['currency'])}",
                                      f"tax {amount(p['taxCents'], p['currency'])}",
                                      f"net {amount(p['grossCents'] - p['taxCents'], p['currency'])}"]},
    },
    "refunds": {
        "type": ("Refund", [("orderId", "OrderID", "str"), ("cents", "Cents", "int"), ("currency", "Currency", "cur"),
                            ("reason", "Reason", "str")]),
        "ts": """export function refundLine(r: Refund): string {
  return `Refund for ${r.orderId}: ${«r.cents¦r.currency»} (${r.reason})`;
}
""",
        "go": """func RefundLine(r Refund) string {
	return fmt.Sprintf("Refund for %s: %s (%s)", r.OrderID, «r.Cents¦r.Currency», r.Reason)
}
""",
        "fns": {"refundLine": lambda r: f"Refund for {r['orderId']}: {amount(r['cents'], r['currency'])} ({r['reason']})"},
    },
    "reports": {
        "type": ("Row", [("label", "Label", "str"), ("cents", "Cents", "int"), ("currency", "Currency", "cur")]),
        "ts": """// totalsReport(rows): one line per row, then the total of all rows.
export function totalsReport(rows: Row[]): string[] {
  const currency: Currency = rows.length > 0 ? rows[0].currency : 'USD';
  const total = sumCents(rows.map((r) => r.cents));
  return [...rows.map((r) => `${r.label}: ${«r.cents¦r.currency»}`), `TOTAL ${«total¦currency»}`];
}
""",
        "go": """// totalCurrency is the currency of the TOTAL line.
func totalCurrency(rows []Row) money.Currency {
	if len(rows) == 0 {
		return money.USD
	}
	return rows[0].Currency
}

// TotalsReport returns one line per row, then the total of all rows.
func TotalsReport(rows []Row) []string {
	var lines []string
	var amounts []int64
	for _, r := range rows {
		lines = append(lines, fmt.Sprintf("%s: %s", r.Label, «r.Cents¦r.Currency»))
		amounts = append(amounts, r.Cents)
	}
	return append(lines, "TOTAL "+«money.SumCents(amounts)¦totalCurrency(rows)»)
}
""",
        "fns": {"totalsReport": lambda rows: [f"{r['label']}: {amount(r['cents'], r['currency'])}" for r in rows]
                + [f"TOTAL {amount(sum(r['cents'] for r in rows), rows[0]['currency'] if rows else 'USD')}"]},
        "list": True,
    },
    "tips": {
        "type": None,
        "ts": """// tipLines(billCents, currency, percents): the tip for each whole percentage,
// rounded half up to whole cents.
export function tipLines(billCents: number, currency: Currency, percents: number[]): string[] {
  return percents.map((pct) => `${pct}%: ${«Math.round((billCents * pct) / 100)¦currency»}`);
}
""",
        "go": """// TipLines returns the tip for each whole percentage, rounded half up to whole
// cents.
func TipLines(billCents int64, currency money.Currency, percents []int64) []string {
	lines := []string{}
	for _, pct := range percents {
		lines = append(lines, fmt.Sprintf("%d%%: %s", pct, «(billCents*pct+50)/100¦currency»))
	}
	return lines
}
""",
        "fns": {"tipLines": lambda bill, cur, pcts: [f"{p}%: {amount(half_up(bill * p, 100), cur)}" for p in pcts]},
    },
}
CHANGE_MODULES = [m for m in MODULES if "change" in MODULES[m]]
SITE_RE = re.compile(r"«(.*?)¦(.*?)»")
CALL_SITES = sum(len(SITE_RE.findall(m["ts"])) for m in MODULES.values())


def render(src, lang, new):
    if lang == "ts":
        repl = (lambda m: f"formatAmount({m.group(1)}, {m.group(2)})") if new else (lambda m: f"formatMoney({m.group(1)})")
    else:
        repl = (lambda m: f"money.FormatAmount({m.group(1)}, {m.group(2)})") if new else (lambda m: f"money.FormatMoney({m.group(1)})")
    return SITE_RE.sub(repl, src)


# ================================================================== shared helper
TS_MONEY_OLD = """// Shared money helpers. Amounts are integer cents.

export type Currency = 'USD' | 'EUR' | 'GBP';

function grouped(n: number): string {
  return String(n).replace(/\\B(?=(\\d{3})+(?!\\d))/g, ',');
}

// formatMoney(cents): "$1,234.56"; negative amounts "-$1,234.56".
export function formatMoney(cents: number): string {
  const sign = cents < 0 ? '-' : '';
  const abs = Math.abs(cents);
  return `${sign}$${grouped(Math.floor(abs / 100))}.${String(abs % 100).padStart(2, '0')}`;
}

export function sumCents(values: number[]): number {
  return values.reduce((a, b) => a + b, 0);
}
"""

TS_MONEY_NEW = """// Shared money helpers. Amounts are integer cents.

export type Currency = 'USD' | 'EUR' | 'GBP';

const SYMBOLS: Record<Currency, string> = { USD: '$', EUR: '€', GBP: '£' };

function grouped(n: number): string {
  return String(n).replace(/\\B(?=(\\d{3})+(?!\\d))/g, ',');
}

// formatAmount(cents, currency): "$1,234.56", "€1,234.56", "£1,234.56";
// negative amounts "-€1,234.56".
export function formatAmount(cents: number, currency: Currency): string {
  const sign = cents < 0 ? '-' : '';
  const abs = Math.abs(cents);
  return `${sign}${SYMBOLS[currency]}${grouped(Math.floor(abs / 100))}.${String(abs % 100).padStart(2, '0')}`;
}

// formatChange(cents, currency): a signed change, "+$5.00" / "-$5.00"; no change is "$0.00".
export function formatChange(cents: number, currency: Currency): string {
  return cents > 0 ? `+${formatAmount(cents, currency)}` : formatAmount(cents, currency);
}

export function sumCents(values: number[]): number {
  return values.reduce((a, b) => a + b, 0);
}
"""

GO_MONEY_OLD = """// Package money has the shared money helpers. Amounts are integer cents.
package money

import (
	"fmt"
	"strconv"
)

// Currency is an ISO currency code.
type Currency string

const (
	USD Currency = "USD"
	EUR Currency = "EUR"
	GBP Currency = "GBP"
)

func grouped(n int64) string {
	s := strconv.FormatInt(n, 10)
	for i := len(s) - 3; i > 0; i -= 3 {
		s = s[:i] + "," + s[i:]
	}
	return s
}

// FormatMoney formats cents as "$1,234.56"; negative amounts "-$1,234.56".
func FormatMoney(cents int64) string {
	sign := ""
	if cents < 0 {
		sign, cents = "-", -cents
	}
	return fmt.Sprintf("%s$%s.%02d", sign, grouped(cents/100), cents%100)
}

// SumCents adds up amounts.
func SumCents(values []int64) int64 {
	var sum int64
	for _, v := range values {
		sum += v
	}
	return sum
}
"""

GO_MONEY_NEW = """// Package money has the shared money helpers. Amounts are integer cents.
package money

import (
	"fmt"
	"strconv"
)

// Currency is an ISO currency code.
type Currency string

const (
	USD Currency = "USD"
	EUR Currency = "EUR"
	GBP Currency = "GBP"
)

var symbols = map[Currency]string{USD: "$", EUR: "€", GBP: "£"}

func grouped(n int64) string {
	s := strconv.FormatInt(n, 10)
	for i := len(s) - 3; i > 0; i -= 3 {
		s = s[:i] + "," + s[i:]
	}
	return s
}

// FormatAmount formats cents as "$1,234.56", "€1,234.56" or "£1,234.56";
// negative amounts "-€1,234.56".
func FormatAmount(cents int64, currency Currency) string {
	sign := ""
	if cents < 0 {
		sign, cents = "-", -cents
	}
	return fmt.Sprintf("%s%s%s.%02d", sign, symbols[currency], grouped(cents/100), cents%100)
}

// FormatChange formats a signed change: "+$5.00" / "-$5.00"; no change is "$0.00".
func FormatChange(cents int64, currency Currency) string {
	if cents > 0 {
		return "+" + FormatAmount(cents, currency)
	}
	return FormatAmount(cents, currency)
}

// SumCents adds up amounts.
func SumCents(values []int64) int64 {
	var sum int64
	for _, v := range values {
		sum += v
	}
	return sum
}
"""

TS_MUTANT_FIND = "return cents > 0 ? `+${formatAmount(cents, currency)}` : formatAmount(cents, currency);"
TS_MUTANT_REPL = "return cents >= 0 ? `+${formatAmount(cents, currency)}` : formatAmount(cents, currency);"
GO_MUTANT_FIND = "\tif cents > 0 {\n\t\treturn \"+\" + FormatAmount(cents, currency)"
GO_MUTANT_REPL = "\tif cents >= 0 {\n\t\treturn \"+\" + FormatAmount(cents, currency)"
assert TS_MONEY_NEW.count(TS_MUTANT_FIND) == 1 and GO_MONEY_NEW.count(GO_MUTANT_FIND) == 1


# ================================================================== feature files
def ts_type(name, fields):
    kinds = {"str": "string", "int": "number", "cur": "Currency", "items": "Item[]"}
    return f"export interface {name} {{\n" + "".join(f"  {f}: {kinds[k]};\n" for f, _g, k in fields) + "}\n\n"


def go_type(name, fields):
    kinds = {"str": "string", "int": "int64", "cur": "money.Currency", "items": "[]Item"}
    width = max(len(g) for _f, g, _k in fields)
    return f"type {name} struct {{\n" + "".join(f"\t{g.ljust(width)} {kinds[k]}\n" for _f, g, k in fields) + "}\n\n"


def ts_feature(name, mod, new):
    body = render(mod["ts"], "ts", new)
    helpers = (["formatAmount"] if new else ["formatMoney"])
    if "sumCents(" in body:
        helpers.append("sumCents")
    extra = ""
    if new and "change" in mod:
        fn, _gofn, a, b, _model, ts_expr, _go_expr, _doc = mod["change"]
        helpers.append("formatChange")
        tname = mod["type"][0]
        extra = f"\nexport function {fn}({a}: {tname}, {b}: {tname}): string {{\n  return {ts_expr};\n}}\n"
    imports = f"import {{ {', '.join(sorted(helpers))} }} from '../common/money.ts';\n"
    if "Currency" in body or mod.get("type") and any(k == "cur" for *_x, k in mod["type"][1]):
        imports += "import type { Currency } from '../common/money.ts';\n"
    types = mod.get("ts_extra", "") + (ts_type(*mod["type"]) if mod["type"] else "")
    return f"{imports}\n{types}{body}{extra}"


def go_feature(name, mod, new):
    body = render(mod["go"], "go", new)
    extra = ""
    if new and "change" in mod:
        _fn, gofn, a, b, _model, _ts_expr, go_expr, _doc = mod["change"]
        tname = mod["type"][0]
        extra = f"\nfunc {gofn}({a}, {b} {tname}) string {{\n\treturn {go_expr}\n}}\n"
    imports = ['"evaltask/common/money"']
    if "fmt." in body + extra:
        imports.insert(0, '"fmt"')
        imp = "import (\n\t\"fmt\"\n\n\t\"evaltask/common/money\"\n)\n"
    else:
        imp = 'import "evaltask/common/money"\n'
    types = mod.get("go_extra", "") + (go_type(*mod["type"]) if mod["type"] else "")
    return f"// Package {name} formats {name} for display.\npackage {name}\n\n{imp}\n{types}{body}{extra}"


# ================================================================== test data
INV1 = {"id": "INV-1", "totalCents": 123456, "currency": "EUR", "due": "2024-01-31"}
INV2 = {"id": "INV-2", "totalCents": 120000, "currency": "EUR", "due": "2024-02-29"}
CASES = {
    "invoices": [("invoiceLine", [INV1]),
                 ("invoiceLine", [{"id": "INV-9", "totalCents": 5, "currency": "USD", "due": "2025-12-01"}]),
                 ("invoiceLine", [{"id": "INV-7", "totalCents": 100000000, "currency": "GBP", "due": "2024-06-30"}])],
    "subscriptions": [("planLine", [{"plan": "Pro", "monthlyCents": 1999, "currency": "GBP"}]),
                      ("planLine", [{"plan": "Team", "monthlyCents": 99900, "currency": "EUR"}]),
                      ("planLine", [{"plan": "Free", "monthlyCents": 0, "currency": "USD"}])],
    "wallet": [("balanceLine", [{"owner": "ada", "balanceCents": -2550, "currency": "EUR"}]),
               ("balanceLine", [{"owner": "bob", "balanceCents": 1000000, "currency": "USD"}])],
    "budgets": [("budgetLines", [{"name": "Travel", "limitCents": 50000, "spentCents": 62550, "currency": "GBP"}]),
                ("budgetLines", [{"name": "Food", "limitCents": 30000, "spentCents": 12345, "currency": "USD"}])],
    "orders": [("orderLines", [{"id": "O-1", "currency": "EUR", "items": [{"name": "pen", "qty": 3, "unitCents": 250},
                                                                          {"name": "desk", "qty": 1, "unitCents": 129900}]}]),
               ("orderLines", [{"id": "O-2", "currency": "GBP", "items": []}])],
    "payroll": [("payslip", [{"employee": "Grace", "grossCents": 512345, "taxCents": 128086, "currency": "GBP"}]),
                ("payslip", [{"employee": "Linus", "grossCents": 100, "taxCents": 250, "currency": "USD"}])],
    "refunds": [("refundLine", [{"orderId": "O-1", "cents": 250, "currency": "EUR", "reason": "damaged"}]),
                ("refundLine", [{"orderId": "O-3", "cents": 1234567, "currency": "USD", "reason": "duplicate"}])],
    "reports": [("totalsReport", [[{"label": "Q1", "cents": 100050, "currency": "GBP"},
                                   {"label": "Q2", "cents": 99950, "currency": "GBP"}]]),
                ("totalsReport", [[]]),
                ("totalsReport", [[{"label": "Refunds", "cents": -5000, "currency": "EUR"}]])],
    "tips": [("tipLines", [4250, "EUR", [10, 15, 18]]), ("tipLines", [999, "GBP", [12, 0]]), ("tipLines", [100, "USD", []])],
}
CHANGE_CASES = {
    "invoices": [(INV1, INV2), (INV2, INV1), (INV1, dict(INV1, id="INV-1b"))],
    "subscriptions": [({"plan": "Pro", "monthlyCents": 1999, "currency": "GBP"},
                       {"plan": "Pro Plus", "monthlyCents": 2499, "currency": "GBP"})],
    "wallet": [({"owner": "ada", "balanceCents": 1000, "currency": "USD"}, {"owner": "ada", "balanceCents": 0, "currency": "USD"}),
               ({"owner": "bob", "balanceCents": 0, "currency": "EUR"}, {"owner": "bob", "balanceCents": 123456789, "currency": "EUR"})],
    "budgets": [({"name": "Travel", "limitCents": 50000, "spentCents": 100, "currency": "USD"},
                 {"name": "Travel", "limitCents": 50000, "spentCents": 100, "currency": "USD"})],
}
HELPER_CASES = [("formatAmount", 0, "USD"), ("formatAmount", 5, "EUR"), ("formatAmount", 99, "GBP"),
                ("formatAmount", 100000, "USD"), ("formatAmount", 123456789, "EUR"), ("formatAmount", -1, "GBP"),
                ("formatAmount", -100000000, "USD"), ("formatChange", 500, "USD"), ("formatChange", -500, "EUR"),
                ("formatChange", 0, "GBP"), ("formatChange", 123456, "GBP")]
VISIBLE = {"helper": [("formatAmount", 123456, "EUR"), ("formatAmount", -2550, "GBP")],
           "invoices": [("invoiceLine", [INV1])], "change": [("invoices", INV1, INV2)],
           "wallet": [("balanceLine", [{"owner": "ada", "balanceCents": 1999, "currency": "USD"}])]}


def model(mod, fn, args):
    return MODULES[mod]["fns"][fn](*args)


def helper_model(fn, cents, cur):
    return amount(cents, cur) if fn == "formatAmount" else change(cents, cur)


# ------------------------------------------------------------------ literals
def ts_lit(v):
    return json.dumps(v, ensure_ascii=False)


def go_record(mod, rec):
    tname, fields = MODULES[mod]["type"]
    parts = []
    for f, g, k in fields:
        v = rec[f]
        if k == "str":
            parts.append(f"{g}: {json.dumps(v)}")
        elif k == "int":
            parts.append(f"{g}: {v}")
        elif k == "cur":
            parts.append(f"{g}: money.{v}")
        elif k == "items":
            items = ", ".join(f"{{Name: {json.dumps(i['name'])}, Qty: {i['qty']}, UnitCents: {i['unitCents']}}}" for i in v)
            parts.append(f"{g}: []{mod}.Item{{{items}}}")
    return f"{mod}.{tname}{{{', '.join(parts)}}}"


def go_call(mod, fn, args):
    gofn = {"payslip": "PayslipLines"}.get(fn, fn[0].upper() + fn[1:])
    if mod == "reports":
        rows = ", ".join(go_record(mod, r)[len("reports.Row"):] for r in args[0])
        return f"reports.TotalsReport([]reports.Row{{{rows}}})"
    if mod == "tips":
        bill, cur, pcts = args
        return f"tips.TipLines({bill}, money.{cur}, []int64{{{', '.join(map(str, pcts))}}})"
    return f"{mod}.{gofn}({go_record(mod, args[0])})"


def as_list(v):
    return v if isinstance(v, list) else [v]


# ================================================================== tests
def ts_tests():
    def imports(root, mods, change_mods):
        out = f"import {{ formatAmount, formatChange }} from '{root}/src/common/money.ts';\n"
        for m in mods:
            names = sorted({fn for fn, _a in CASES[m]} | ({MODULES[m]["change"][0]} if m in change_mods else set()))
            out += f"import {{ {', '.join(names)} }} from '{root}/src/{m}/{m}.ts';\n"
        return out

    head = "import { test } from 'node:test';\nimport assert from 'node:assert/strict';\n"
    vis = head + imports("..", ["invoices", "wallet"], ["invoices"]).replace("formatAmount, formatChange", "formatAmount")
    vis += "\ntest('formatAmount', () => {\n" + "".join(
        f"  assert.equal(formatAmount({c}, '{cur}'), {ts_lit(helper_model(fn, c, cur))});\n" for fn, c, cur in VISIBLE["helper"]) + "});\n"
    for m in ("invoices", "wallet"):
        vis += f"\ntest('{m}', () => {{\n" + "".join(
            f"  assert.deepEqual({fn}({', '.join(ts_lit(a) for a in args)}), {ts_lit(model(m, fn, args))});\n"
            for fn, args in VISIBLE[m]) + "});\n"
    m, a, b = VISIBLE["change"][0]
    fn, *_r = MODULES[m]["change"]
    vis += f"\ntest('invoiceChange', () => {{\n  assert.equal({fn}({ts_lit(a)}, {ts_lit(b)}), {ts_lit(MODULES[m]['change'][4](a, b))});\n}});\n"

    hid = head + "import { readdirSync, readFileSync } from 'node:fs';\nimport { join } from 'node:path';\n" + imports(
        "../..", list(MODULES), CHANGE_MODULES)
    hid += "\ntest('hidden: shared helpers', () => {\n" + "".join(
        f"  assert.equal({fn}({c}, '{cur}'), {ts_lit(helper_model(fn, c, cur))});\n" for fn, c, cur in HELPER_CASES) + "});\n"
    for m in MODULES:
        lines = [f"  assert.deepEqual({fn}({', '.join(ts_lit(a) for a in args)}), {ts_lit(model(m, fn, args))});"
                 for fn, args in CASES[m]]
        if m in CHANGE_CASES:
            cfn, _g, _a, _b, cmodel, *_rest = MODULES[m]["change"]
            lines += [f"  assert.equal({cfn}({ts_lit(x)}, {ts_lit(y)}), {ts_lit(cmodel(x, y))});" for x, y in CHANGE_CASES[m]]
        hid += f"\ntest('hidden: {m}', () => {{\n" + "\n".join(lines) + "\n});\n"
    hid += """
test('hidden: the old helper is gone', () => {
  const root = new URL('../../src/', import.meta.url).pathname;
  const files = readdirSync(root, { recursive: true }).map(String).filter((f) => f.endsWith('.ts'));
  assert.ok(files.length >= 10, `expected the src tree, found ${files.length} files`);
  const offenders = files.filter((f) => /\\bformatMoney\\b/.test(readFileSync(join(root, f), 'utf8')));
  assert.deepEqual(offenders, []);
});
"""
    return vis, hid


def go_tests():
    common = """
func same(t *testing.T, label string, got any, want any) {
	t.Helper()
	if fmt.Sprintf("%q", got) != fmt.Sprintf("%q", want) {
		t.Errorf("%s:\\n got %q\\nwant %q", label, got, want)
	}
}
"""

    def want(v):
        return json.dumps(v, ensure_ascii=False) if isinstance(v, str) else \
            "[]string{" + ", ".join(json.dumps(x, ensure_ascii=False) for x in v) + "}"

    vis = ('package evaltask\n\nimport (\n\t"fmt"\n\t"testing"\n\n\t"evaltask/common/money"\n\t"evaltask/invoices"\n'
           '\t"evaltask/wallet"\n)\n' + common)
    vis += "\nfunc TestVisibleFormatAmount(t *testing.T) {\n" + "".join(
        f"\tsame(t, \"FormatAmount\", money.FormatAmount({c}, money.{cur}), {want(helper_model(fn, c, cur))})\n"
        for fn, c, cur in VISIBLE["helper"]) + "}\n"
    for m in ("invoices", "wallet"):
        vis += f"\nfunc TestVisible{m.capitalize()}(t *testing.T) {{\n" + "".join(
            f"\tsame(t, {json.dumps(fn)}, {go_call(m, fn, args)}, {want(model(m, fn, args))})\n" for fn, args in VISIBLE[m]) + "}\n"
    m, a, b = VISIBLE["change"][0]
    _fn, gofn, *_r = MODULES[m]["change"]
    vis += (f"\nfunc TestVisibleInvoiceChange(t *testing.T) {{\n\tsame(t, \"InvoiceChange\", "
            f"invoices.{gofn}({go_record(m, a)}, {go_record(m, b)}), {want(MODULES[m]['change'][4](a, b))})\n}}\n")

    hid = ('package evaltask\n\nimport (\n\t"os"\n\t"path/filepath"\n\t"regexp"\n\t"strings"\n\t"testing"\n\n'
           + "".join(f'\t"evaltask/{p}"\n' for p in ["common/money"] + list(MODULES)) + ")\n")
    hid += "\nfunc TestHiddenSharedHelpers(t *testing.T) {\n" + "".join(
        f"\tsame(t, \"{fn} {c} {cur}\", money.{fn[0].upper() + fn[1:]}({c}, money.{cur}), {want(helper_model(fn, c, cur))})\n"
        for fn, c, cur in HELPER_CASES) + "}\n"
    for m in MODULES:
        lines = [f"\tsame(t, {json.dumps(fn)}, {go_call(m, fn, args)}, {want(model(m, fn, args))})" for fn, args in CASES[m]]
        if m in CHANGE_CASES:
            _cfn, gofn, _a, _b, cmodel, *_rest = MODULES[m]["change"]
            lines += [f"\tsame(t, {json.dumps(gofn)}, {m}.{gofn}({go_record(m, x)}, {go_record(m, y)}), {want(cmodel(x, y))})"
                      for x, y in CHANGE_CASES[m]]
        hid += f"\nfunc TestHidden{m.capitalize()}(t *testing.T) {{\n" + "\n".join(lines) + "\n}\n"
    hid += """
func TestHiddenOldHelperIsGone(t *testing.T) {
	old := regexp.MustCompile(`\\bFormatMoney\\b`)
	seen := 0
	err := filepath.WalkDir(".", func(path string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return err
		}
		seen++
		src, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		if old.Match(src) {
			t.Errorf("%s still mentions FormatMoney", path)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if seen < 10 {
		t.Fatalf("expected the source tree, found %d files", seen)
	}
}
"""
    return vis, hid


# ================================================================== spec
SPEC = """# Multi-currency amounts

Amounts in this app are integer cents and every record already carries its
currency (`USD`, `EUR` or `GBP`), but everything is still printed in dollars.
This change has three parts. All of them are required; the hidden tests check
each one.

## 1. Shared helper: {money_file}

- Replace {old_fn} with {new_fn}. It formats exactly as before
  (grouping with "," every three digits, two decimals, a leading "-" for
  negative amounts) except that the symbol depends on the currency:
  USD "$", EUR "€", GBP "£" (e.g. "€1,234.56", "-£0.01").
- {old_fn} must be gone: nothing in the code base may define or call it any more.

## 2. Migrate every feature module

Every feature module ({features}) must use {new_fn_short} instead of the old
helper. Which currency to pass is fixed:

- An amount that belongs to a record (an invoice, a wallet, a budget, an order,
  ...) uses that record's `currency` field (for an order's items and total, the
  order's currency).
- `{reports}` formats each row in the row's own currency and the TOTAL line in
  the currency of the first row, or in USD when there are no rows.
- `{tips}` already receives a currency parameter: use it.

Nothing else changes: every function keeps its name, signature, wording,
arithmetic and line order, and only the currency symbol in its output can differ
from today.

## 3. Show changes since the previous value

Add the shared helper {change_fn}: a positive change gets a leading "+"
("+$5.00"), a negative one keeps its "-" ("-€5.00"), and no change is printed
without a sign ("$0.00"). Then add these functions, each taking two records of
the module's own type and using the currency of the second (newer) record:

{change_list}
"""


def spec(lang):
    if lang == "ts":
        items = []
        for m in CHANGE_MODULES:
            fn, _g, a, b, _model, _ts, _go, doc = MODULES[m]["change"]
            items.append(f"- `src/{m}/{m}.ts`: `{fn}({a}, {b})` returns {doc}")
        return SPEC.format(money_file="`src/common/money.ts`", old_fn="`formatMoney(cents)`",
                           new_fn="`formatAmount(cents, currency)`", new_fn_short="`formatAmount`",
                           features=", ".join(f"src/{m}/" for m in MODULES), reports="totalsReport", tips="tipLines",
                           change_fn="`formatChange(cents, currency)` in src/common/money.ts", change_list="\n".join(items))
    items = []
    for m in CHANGE_MODULES:
        _fn, gofn, a, b, _model, _ts, _go, doc = MODULES[m]["change"]
        items.append(f"- package `{m}`: `{gofn}({a}, {b} {MODULES[m]['type'][0]}) string` returns {doc}")
    return SPEC.format(money_file="package `evaltask/common/money`", old_fn="`FormatMoney(cents)`",
                       new_fn="`FormatAmount(cents int64, currency Currency) string`", new_fn_short="`FormatAmount`",
                       features=", ".join(MODULES), reports="reports.TotalsReport", tips="tips.TipLines",
                       change_fn="`FormatChange(cents int64, currency Currency) string` in package money",
                       change_list="\n".join(items))


PROMPT = ("Make the app print amounts in their own currency: SPEC.md describes three parts (a new shared money "
          "helper API, migrating all {n} feature modules to it, and new change-since-previous functions in {k} "
          "modules). {cmd} must pass; every module and the shared helper will be checked against SPEC.md more "
          "thoroughly than the visible tests. Do not change the tests.")


def _task(lang):
    repo, ref = {}, {}
    if lang == "ts":
        repo["src/common/money.ts"], ref["src/common/money.ts"] = TS_MONEY_OLD, TS_MONEY_NEW
        for m, mod in MODULES.items():
            repo[f"src/{m}/{m}.ts"], ref[f"src/{m}/{m}.ts"] = ts_feature(m, mod, False), ts_feature(m, mod, True)
        vis, hid = ts_tests()
        typecheck = _ts.CHECK["typecheck"][2].replace("src/*.ts", "src/*/*.ts")
        repo.update({"test/money.test.ts": vis, "package.json": _ts.PKG.replace("src/*.ts", "src/*/*.ts"),
                     "SPEC.md": spec("ts")})
        mutant = {"src/common/money.ts": TS_MONEY_NEW.replace(TS_MUTANT_FIND, TS_MUTANT_REPL)}
        return {"prompt": PROMPT.format(n=len(MODULES), k=len(CHANGE_MODULES), cmd="npm test (and npm run typecheck)"),
                "repo": repo, "hidden": {"money.hidden.test.ts": hid}, "ref": ref, "mutant": mutant,
                "check": {**_ts.CHECK, "typecheck": ["sh", "-c", typecheck],
                          "protected": ["test", "package.json", "SPEC.md"], **LONG_LIMITS}}
    repo["common/money/money.go"], ref["common/money/money.go"] = GO_MONEY_OLD, GO_MONEY_NEW
    for m, mod in MODULES.items():
        repo[f"{m}/{m}.go"], ref[f"{m}/{m}.go"] = go_feature(m, mod, False), go_feature(m, mod, True)
    vis, hid = go_tests()
    repo.update({"doc.go": "// Package evaltask holds the cross-package tests; the code is in the subpackages.\npackage evaltask\n",
                 "visible_test.go": vis, "go.mod": _go.GO_MOD, "SPEC.md": spec("go")})
    mutant = {"common/money/money.go": GO_MONEY_NEW.replace(GO_MUTANT_FIND, GO_MUTANT_REPL)}
    return {"prompt": PROMPT.format(n=len(MODULES), k=len(CHANGE_MODULES), cmd="go test ./..."),
            "repo": repo, "hidden": {"hidden_test.go": hid}, "ref": ref, "mutant": mutant,
            "check": {**_go.CHECK, "protected": ["visible_test.go", "go.mod", "SPEC.md"], **LONG_LIMITS}}


TASKS = {"ts": _task("ts"), "go": _task("go")}
HIDDEN_COUNT = len(HELPER_CASES) + sum(len(v) for v in CASES.values()) + sum(len(v) for v in CHANGE_CASES.values())
