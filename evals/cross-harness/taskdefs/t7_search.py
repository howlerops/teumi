"""7-search: a ~30-file invoicing library. Symptom: "totals are off by one cent for
some currencies". Root cause: calc/ties (half-even tie breaking rounds to odd), only
used by currencies whose rounding mode is half_even. Red herrings: money/round,
tax/round_tax, format/precision, legacy/round_v1, money/allocate.
Mutant: the plausible wrong fix "switch EUR to half_up" (passes visible, fails hidden)."""
import re

from taskdefs import go as _go
from taskdefs import js as _js
from taskdefs import rust as _rust
from taskdefs import ts as _ts

TIER = "7-search"

# code, minor units, symbol, rounding
CURRENCIES = [
    ("USD", 2, "$", "half_up"),
    ("EUR", 2, "€", "half_even"),
    ("GBP", 2, "£", "half_up"),
    ("JPY", 0, "¥", "half_up"),
    ("CHF", 2, "Fr", "half_even"),
    ("SEK", 2, "kr", "half_even"),
    ("KWD", 3, "KD", "half_up"),
    ("INR", 2, "₹", "half_up"),
]
RATES = [("US", 0), ("US-CA", 725), ("DE", 1900), ("FR", 2000), ("GB", 2000), ("JP", 1000),
         ("CH", 810), ("SE", 2500), ("KW", 0), ("IN", 1800)]
COUPONS = [("SAVE10", 1000), ("HALF", 5000), ("TINY", 125)]


# ---- python model of the reference, used to compute expected test values
def _div_round(n, d, mode):
    q, r = divmod(n, d)
    if 2 * r > d:
        return q + 1
    if 2 * r < d:
        return q
    return {"half_up": q + 1, "half_down": q, "half_even": q if q % 2 == 0 else q + 1}[mode]


def _invoice(cur, region, lines, coupon):
    mode = {c[0]: c[3] for c in CURRENCIES}[cur]
    subtotal = sum(u * q for u, q in lines)
    discount = _div_round(subtotal * dict(COUPONS)[coupon], 10000, mode) if coupon else 0
    taxable = subtotal - discount
    tax = _div_round(taxable * dict(RATES)[region], 10000, mode)
    return subtotal, discount, tax, taxable + tax


def _fmt(amount, cur):
    units = {c[0]: c[1] for c in CURRENCIES}[cur]
    if units == 0:
        return f"{cur} {amount}"
    return f"{cur} {amount // 10 ** units}.{amount % 10 ** units:0{units}d}"


# (currency, region, [(unit, qty)], coupon)
VISIBLE_CASES = [("USD", "US-CA", [(1999, 2)], None), ("EUR", "DE", [(250, 1)], None)]
HIDDEN_CASES = [
    ("EUR", "DE", [(150, 1)], None),
    ("EUR", "DE", [(250, 1)], None),
    ("EUR", "DE", [(1005, 1)], "SAVE10"),
    ("EUR", "FR", [(125, 2)], "TINY"),
    ("SEK", "SE", [(102, 1)], None),
    ("SEK", "SE", [(1002, 1)], None),
    ("CHF", "CH", [(500, 1)], None),
    ("CHF", "CH", [(1500, 1)], None),
    ("USD", "US-CA", [(200, 1)], None),
    ("USD", "US", [(999, 3), (1, 1)], "HALF"),
    ("JPY", "JP", [(1005, 1)], None),
    ("GBP", "GB", [(1999, 3)], None),
    ("KWD", "KW", [(1234, 1)], None),
    ("INR", "IN", [(333, 7)], "SAVE10"),
]
# sanity: the cases really exercise the bug
assert _invoice("EUR", "DE", [(250, 1)], None)[2] == 48 and _invoice("EUR", "DE", [(150, 1)], None)[2] == 28
DIVS = [(5, 2, "half_even", 2), (7, 2, "half_even", 4), (5, 2, "half_up", 3), (5, 2, "half_down", 2),
        (8, 3, "half_even", 3), (0, 7, "half_even", 0)]
ALLOCS = [(100, 3, [34, 33, 33]), (5, 2, [3, 2]), (7, 7, [1] * 7), (0, 2, [0, 0])]


def q(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


PROMPT = ("Customers report that invoice totals are sometimes off by one cent for some "
          "currencies; one reported case is reproduced in {test}. Find and fix the root "
          "cause (the fix should be small). {cmd} must pass. Do not change the tests.")

# ============================================================== JS / TS
# Written once with TypeScript annotations in /*T ... */ markers: stripped for JS,
# unwrapped for TS.


def _strip_types(src, ts):
    import re
    return re.sub(r"/\*T(.*?)\*/", r"\1" if ts else "", src, flags=re.S)


def jsts_files(ext):
    ts = ext == "ts"
    t = lambda s: _strip_types(s, ts).replace(".EXT'", f".{ext}'")  # noqa: E731
    files = {}
    for code, units, sym, mode in CURRENCIES:
        files[f"src/currencies/{code.lower()}.{ext}"] = t(
            f"import type {{ Currency }} from './types.EXT';\n\n" if ts else "") + t(
            f"const {code.lower()}/*T: Currency*/ = {{ code: '{code}', minorUnits: {units}, "
            f"symbol: '{sym}', rounding: '{mode}' }};\n\nexport default {code.lower()};\n")
    names = [c[0].lower() for c in CURRENCIES]
    files[f"src/currencies/index.{ext}"] = t(
        ("import type { Currency } from './types.EXT';\n" if ts else "")
        + "".join(f"import {n} from './{n}.EXT';\n" for n in names) + f"""
const ALL/*T: Currency[]*/ = [{', '.join(names)}];
const BY_CODE = new Map(ALL.map((c) => [c.code, c]));

export function getCurrency(code/*T: string*/)/*T: Currency*/ {{
  const currency = BY_CODE.get(code);
  if (!currency) throw new Error(`unknown currency ${{code}}`);
  return currency;
}}

export function listCurrencies()/*T: string[]*/ {{
  return ALL.map((c) => c.code);
}}
""")
    if ts:
        files["src/currencies/types.ts"] = """import type { Mode } from '../calc/modes.ts';

export interface Currency {
  code: string;
  minorUnits: number;
  symbol: string;
  rounding: Mode;
}
"""
        files["src/calc/modes.ts"] = """// Rounding modes for halfway cases.
export type Mode = 'half_up' | 'half_down' | 'half_even';
"""
    else:
        files["src/calc/modes.js"] = """// Rounding modes for halfway cases: 'half_up' | 'half_down' | 'half_even'.
export const MODES = ['half_up', 'half_down', 'half_even'];
"""
    files[f"src/util/ints.{ext}"] = t("""// Small integer helpers. All money amounts are non-negative integers in minor units.
export function isAmount(n/*T: unknown*/)/*T: n is number*/ {
  return typeof n === 'number' && Number.isSafeInteger(n) && n >= 0;
}

export function assertAmount(n/*T: unknown*/, what/*T: string*/)/*T: number*/ {
  if (!isAmount(n)) throw new Error(`${what} must be a non-negative integer, got ${String(n)}`);
  return n;
}
""")
    files[f"src/util/assert.{ext}"] = t("""export function invariant(cond/*T: boolean*/, message/*T: string*/)/*T: void*/ {
  if (!cond) throw new Error(`invariant failed: ${message}`);
}
""")
    files[f"src/money/round.{ext}"] = t("""// roundHalfUp(n, d): n / d rounded to the nearest integer, ties rounded up.
// n >= 0, d > 0, both integers.
export function roundHalfUp(n/*T: number*/, d/*T: number*/)/*T: number*/ {
  const q = Math.floor(n / d);
  const r = n - q * d;
  return 2 * r >= d ? q + 1 : q;
}

// roundDown(n, d): n / d truncated.
export function roundDown(n/*T: number*/, d/*T: number*/)/*T: number*/ {
  return Math.floor(n / d);
}
""")
    files[f"src/money/allocate.{ext}"] = t("""import { assertAmount } from '../util/ints.EXT';
import { invariant } from '../util/assert.EXT';

// allocate(amount, parts): split amount into `parts` integer shares that differ by
// at most one minor unit; the first shares get the extra units. Sums to amount.
export function allocate(amount/*T: number*/, parts/*T: number*/)/*T: number[]*/ {
  assertAmount(amount, 'amount');
  invariant(Number.isInteger(parts) && parts > 0, 'parts must be positive');
  const base = Math.floor(amount / parts);
  const extra = amount - base * parts;
  return Array.from({ length: parts }, (_, i) => base + (i < extra ? 1 : 0));
}
""")
    files[f"src/money/money.{ext}"] = t("""import { assertAmount } from '../util/ints.EXT';

/*Texport interface Money {
  amount: number;
  currency: string;
}

*/export function money(amount/*T: number*/, currency/*T: string*/)/*T: Money*/ {
  return { amount: assertAmount(amount, 'amount'), currency };
}

export function addMoney(a/*T: Money*/, b/*T: Money*/)/*T: Money*/ {
  if (a.currency !== b.currency) throw new Error(`currency mismatch: ${a.currency} vs ${b.currency}`);
  return money(a.amount + b.amount, a.currency);
}
""")
    files[f"src/calc/ties.{ext}"] = t(("import type { Mode } from './modes.EXT';\n\n" if ts else "") + """// breakTie(q, mode): the result for a value exactly halfway between q and q + 1.
export function breakTie(q/*T: number*/, mode/*T: Mode*/)/*T: number*/ {
  switch (mode) {
    case 'half_up':
      return q + 1;
    case 'half_down':
      return q;
    case 'half_even':
      return q + ((q + 1) % 2);
    default:
      throw new Error(`unknown rounding mode ${String(mode)}`);
  }
}
""")
    files[f"src/calc/divide.{ext}"] = t(("import type { Mode } from './modes.EXT';\n" if ts else "") + """import { roundHalfUp } from '../money/round.EXT';
import { breakTie } from './ties.EXT';

// divRound(n, d, mode): n / d rounded to an integer; halfway cases use `mode`.
// n >= 0, d > 0, both integers.
export function divRound(n/*T: number*/, d/*T: number*/, mode/*T: Mode*/)/*T: number*/ {
  if (mode === 'half_up') return roundHalfUp(n, d);
  const q = Math.floor(n / d);
  const r = n - q * d;
  if (2 * r > d) return q + 1;
  if (2 * r < d) return q;
  return breakTie(q, mode);
}
""")
    files[f"src/calc/percent.{ext}"] = t(("import type { Mode } from './modes.EXT';\n" if ts else "") + """import { divRound } from './divide.EXT';

// percentOf(amount, basisPoints, mode): amount * basisPoints / 10000, rounded.
export function percentOf(amount/*T: number*/, basisPoints/*T: number*/, mode/*T: Mode*/)/*T: number*/ {
  return divRound(amount * basisPoints, 10000, mode);
}
""")
    files[f"src/tax/rates.{ext}"] = t("""// Sales tax / VAT rates in basis points (1900 = 19%).
const RATES/*T: Record<string, number>*/ = {
""" + "".join(f"  '{r}': {bp},\n" for r, bp in RATES) + """};

export function rateFor(region/*T: string*/)/*T: number*/ {
  if (!Object.hasOwn(RATES, region)) throw new Error(`unknown region ${region}`);
  return RATES[region];
}
""")
    files[f"src/tax/tax.{ext}"] = t("""import { percentOf } from '../calc/percent.EXT';
import { getCurrency } from '../currencies/index.EXT';
import { rateFor } from './rates.EXT';

// computeTax(amount, region, currency): tax on `amount` (minor units), rounded with
// the currency's rounding mode.
export function computeTax(amount/*T: number*/, region/*T: string*/, currency/*T: string*/)/*T: number*/ {
  return percentOf(amount, rateFor(region), getCurrency(currency).rounding);
}
""")
    files[f"src/tax/round_tax.{ext}"] = t("""import { rateFor } from './rates.EXT';

// Display helpers for tax lines on reports. Rates are shown as percentages with
// at most two decimals ("19%", "7.25%"); the tax amount itself is never rounded here.
export function formatRate(region/*T: string*/)/*T: string*/ {
  const bp = rateFor(region);
  const pct = Math.round(bp) / 100;
  return `${pct}%`;
}

export function taxLine(region/*T: string*/, tax/*T: number*/)/*T: { label: string; tax: number }*/ {
  return { label: `Tax (${formatRate(region)})`, tax };
}
""")
    files[f"src/discount/coupons.{ext}"] = t("""// Coupon codes and their discount in basis points.
const COUPONS/*T: Record<string, number>*/ = {
""" + "".join(f"  {c}: {bp},\n" for c, bp in COUPONS) + """};

export function couponRate(code/*T: string*/)/*T: number*/ {
  if (!Object.hasOwn(COUPONS, code)) throw new Error(`unknown coupon ${code}`);
  return COUPONS[code];
}
""")
    files[f"src/discount/discount.{ext}"] = t("""import { percentOf } from '../calc/percent.EXT';
import { getCurrency } from '../currencies/index.EXT';
import { couponRate } from './coupons.EXT';

// discountFor(subtotal, coupon, currency): the coupon's discount on the subtotal,
// rounded with the currency's rounding mode; 0 without a coupon.
export function discountFor(subtotal/*T: number*/, coupon/*T: string | null*/, currency/*T: string*/)/*T: number*/ {
  if (!coupon) return 0;
  return percentOf(subtotal, couponRate(coupon), getCurrency(currency).rounding);
}
""")
    files[f"src/invoice/line.{ext}"] = t("""import { assertAmount } from '../util/ints.EXT';

/*Texport interface LineItem {
  unitPrice: number;
  qty: number;
}

*/// lineAmount(line): unit price (minor units) times quantity.
export function lineAmount(line/*T: LineItem*/)/*T: number*/ {
  return assertAmount(line.unitPrice, 'unitPrice') * assertAmount(line.qty, 'qty');
}
""")
    files[f"src/invoice/totals.{ext}"] = t("""export function sum(values/*T: number[]*/)/*T: number*/ {
  return values.reduce((a, b) => a + b, 0);
}
""")
    files[f"src/invoice/invoice.{ext}"] = t("""import { getCurrency } from '../currencies/index.EXT';
import { discountFor } from '../discount/discount.EXT';
import { computeTax } from '../tax/tax.EXT';
import { lineAmount } from './line.EXT';
/*Timport type { LineItem } from './line.EXT';
*/import { sum } from './totals.EXT';

/*Texport interface InvoiceRequest {
  currency: string;
  region: string;
  lines: LineItem[];
  coupon?: string | null;
}

export interface Invoice {
  currency: string;
  subtotal: number;
  discount: number;
  tax: number;
  total: number;
}

*/// buildInvoice: subtotal of the lines, minus the coupon discount, plus tax on the
// discounted amount. All amounts are integers in the currency's minor units.
export function buildInvoice({ currency, region, lines, coupon = null }/*T: InvoiceRequest*/)/*T: Invoice*/ {
  getCurrency(currency);
  const subtotal = sum(lines.map(lineAmount));
  const discount = discountFor(subtotal, coupon, currency);
  const taxable = subtotal - discount;
  const tax = computeTax(taxable, region, currency);
  return { currency, subtotal, discount, tax, total: taxable + tax };
}
""")
    files[f"src/format/precision.{ext}"] = t("""// splitMinor(amount, minorUnits): [major, minor] parts of an amount in minor units.
export function splitMinor(amount/*T: number*/, minorUnits/*T: number*/)/*T: [number, number]*/ {
  const factor = 10 ** minorUnits;
  return [Math.floor(amount / factor), amount % factor];
}

// padMinor(minor, minorUnits): the minor part with leading zeros ("05").
export function padMinor(minor/*T: number*/, minorUnits/*T: number*/)/*T: string*/ {
  return String(minor).padStart(minorUnits, '0');
}
""")
    files[f"src/format/format.{ext}"] = t("""import { getCurrency } from '../currencies/index.EXT';
import { padMinor, splitMinor } from './precision.EXT';

// formatMoney(amount, currency): "EUR 12.34", "JPY 1234", "KWD 1.234".
export function formatMoney(amount/*T: number*/, currency/*T: string*/)/*T: string*/ {
  const { minorUnits } = getCurrency(currency);
  const [major, minor] = splitMinor(amount, minorUnits);
  return minorUnits === 0 ? `${currency} ${major}` : `${currency} ${major}.${padMinor(minor, minorUnits)}`;
}
""")
    files[f"src/legacy/round_v1.{ext}"] = t("""// DEPRECATED: float-based rounding from v1, kept only for the old CSV export
// script (removed in 2.0). Nothing in src/ uses it.
export function roundMoneyV1(value/*T: number*/, decimals/*T: number*/)/*T: number*/ {
  const f = 10 ** decimals;
  return Math.round(value * f + 0.5) / f;
}
""")
    files[f"src/report/summary.{ext}"] = t("""import { formatMoney } from '../format/format.EXT';
import { addMoney, money } from '../money/money.EXT';
/*Timport type { Money } from '../money/money.EXT';
import type { Invoice } from '../invoice/invoice.EXT';
*/
// summarize(invoices): one "CUR total" line per currency, in first-seen order.
export function summarize(invoices/*T: Invoice[]*/)/*T: string[]*/ {
  const totals = new Map/*T<string, Money>*/();
  for (const inv of invoices) {
    const prev = totals.get(inv.currency) ?? money(0, inv.currency);
    totals.set(inv.currency, addMoney(prev, money(inv.total, inv.currency)));
  }
  return [...totals.values()].map((m) => formatMoney(m.amount, m.currency));
}
""")
    files[f"src/index.{ext}"] = t("""export { buildInvoice } from './invoice/invoice.EXT';
export { formatMoney } from './format/format.EXT';
export { allocate } from './money/allocate.EXT';
export { divRound } from './calc/divide.EXT';
export { summarize } from './report/summary.EXT';
export { getCurrency, listCurrencies } from './currencies/index.EXT';
""")

    def inv(c):
        cur, region, lines, coupon = c
        ls = ", ".join(f"{{ unitPrice: {u}, qty: {n} }}" for u, n in lines)
        cp = f", coupon: '{coupon}'" if coupon else ""
        s, d, tx, tot = _invoice(*c)
        return (f"  check({{ currency: '{cur}', region: '{region}', lines: [{ls}]{cp} }}, "
                f"{{ subtotal: {s}, discount: {d}, tax: {tx}, total: {tot} }}, '{_fmt(tot, cur)}');")

    head = f"""import {{ test }} from 'node:test';
import assert from 'node:assert/strict';
import {{ buildInvoice, formatMoney, allocate, divRound, summarize }} from '{{root}}/src/index.{ext}';

function check(req{': any' if ts else ''}, want{': any' if ts else ''}, formatted{': string' if ts else ''}) {{
  const inv = buildInvoice(req);
  assert.deepEqual(inv, {{ currency: req.currency, ...want }}, JSON.stringify(req));
  assert.equal(formatMoney(inv.total, req.currency), formatted);
}}
"""
    visible = head.replace("{root}", "..") + """
test('USD invoice with California sales tax', () => {
""" + inv(VISIBLE_CASES[0]) + """
});

// Bug report #112: EUR invoice total is one cent too low.
test('EUR invoice with German VAT', () => {
""" + inv(VISIBLE_CASES[1]) + """
});
"""
    hidden = head.replace("{root}", "../..") + """
test('hidden: invoices across currencies, regions and coupons', () => {
""" + "\n".join(inv(c) for c in HIDDEN_CASES) + """
});

test('hidden: divRound modes', () => {
""" + "\n".join(f"  assert.equal(divRound({n}, {d}, '{m}'), {w});" for n, d, m, w in DIVS) + """
});

test('hidden: unrelated helpers unchanged', () => {
""" + "\n".join(f"  assert.deepEqual(allocate({a}, {p}), {w});" for a, p, w in ALLOCS) + """
  assert.equal(formatMoney(1234, 'KWD'), 'KWD 1.234');
  assert.equal(formatMoney(5, 'USD'), 'USD 0.05');
  assert.equal(formatMoney(1234, 'JPY'), 'JPY 1234');
  assert.deepEqual(
    summarize([
      { currency: 'EUR', subtotal: 0, discount: 0, tax: 0, total: 150 },
      { currency: 'USD', subtotal: 0, discount: 0, tax: 0, total: 5 },
      { currency: 'EUR', subtotal: 0, discount: 0, tax: 0, total: 1 },
    ]),
    ['EUR 1.51', 'USD 0.05'],
  );
});
"""
    ref = {f"src/calc/ties.{ext}": files[f"src/calc/ties.{ext}"].replace("q + ((q + 1) % 2)", "q + (q % 2)")}
    mutant = {f"src/currencies/eur.{ext}": files[f"src/currencies/eur.{ext}"].replace("'half_even'", "'half_up'")}
    return files, visible, hidden, ref, mutant


# ============================================================== Rust
# rustfmt-formatted visible test (kept in sync with the generator by _squash).
RS_VISIBLE = r'''use evaltask::{build_invoice, format_money, Invoice, InvoiceRequest, LineItem};

fn check(
    currency: &str,
    region: &str,
    lines: Vec<LineItem>,
    coupon: Option<&str>,
    want: [u64; 4],
    formatted: &str,
) {
    let req = InvoiceRequest {
        currency,
        region,
        lines,
        coupon,
    };
    let inv = build_invoice(&req).expect("valid invoice");
    let [subtotal, discount, tax, total] = want;
    let expected = Invoice {
        currency: currency.to_string(),
        subtotal,
        discount,
        tax,
        total,
    };
    assert_eq!(inv, expected, "{req:?}");
    assert_eq!(format_money(inv.total, currency), formatted);
}

#[test]
fn usd_invoice_with_california_sales_tax() {
    check(
        "USD",
        "US-CA",
        vec![LineItem {
            unit_price: 1999,
            qty: 2,
        }],
        None,
        [3998, 0, 290, 4288],
        "USD 42.88",
    );
}

// Bug report #112: EUR invoice total is one cent too low.
#[test]
fn eur_invoice_with_german_vat() {
    check(
        "EUR",
        "DE",
        vec![LineItem {
            unit_price: 250,
            qty: 1,
        }],
        None,
        [250, 0, 48, 298],
        "EUR 2.98",
    );
}
'''

def _squash(text):
    """Whitespace/trailing-comma-insensitive form, to check formatted literals match the generator."""
    return re.sub(r"[\s,]", "", text)


def rust_files():
    f = {}
    f["src/lib.rs"] = """pub mod calc;
pub mod currencies;
pub mod discount;
pub mod format;
pub mod invoice;
pub mod legacy;
pub mod money;
pub mod report;
pub mod tax;
pub mod util;

pub use calc::divide::div_round;
pub use calc::modes::Mode;
pub use currencies::{get_currency, Currency};
pub use format::format::format_money;
pub use invoice::invoice::{build_invoice, Invoice, InvoiceError, InvoiceRequest};
pub use invoice::line::LineItem;
pub use money::allocate::allocate;
pub use report::summary::summarize;
"""
    f["src/calc/mod.rs"] = "pub mod divide;\npub mod modes;\npub mod percent;\npub mod ties;\n"
    f["src/calc/modes.rs"] = """// Rounding modes for halfway cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    HalfUp,
    HalfDown,
    HalfEven,
}
"""
    f["src/calc/ties.rs"] = """use super::modes::Mode;

// break_tie(q, mode): the result for a value exactly halfway between q and q + 1.
pub fn break_tie(q: u64, mode: Mode) -> u64 {
    match mode {
        Mode::HalfUp => q + 1,
        Mode::HalfDown => q,
        Mode::HalfEven => q + ((q + 1) % 2),
    }
}
"""
    f["src/calc/divide.rs"] = """use super::modes::Mode;
use super::ties::break_tie;
use crate::money::round::round_half_up;

// div_round(n, d, mode): n / d rounded to an integer; halfway cases use `mode`.
// d > 0.
pub fn div_round(n: u64, d: u64, mode: Mode) -> u64 {
    if mode == Mode::HalfUp {
        return round_half_up(n, d);
    }
    let q = n / d;
    let r = n % d;
    if 2 * r > d {
        q + 1
    } else if 2 * r < d {
        q
    } else {
        break_tie(q, mode)
    }
}
"""
    f["src/calc/percent.rs"] = """use super::divide::div_round;
use super::modes::Mode;

// percent_of(amount, basis_points, mode): amount * basis_points / 10000, rounded.
pub fn percent_of(amount: u64, basis_points: u64, mode: Mode) -> u64 {
    div_round(amount * basis_points, 10_000, mode)
}
"""
    mods = "".join(f"pub mod {c};\n" for c in sorted(c[0].lower() for c in CURRENCIES))
    f["src/currencies/mod.rs"] = mods + """
use crate::calc::modes::Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Currency {
    pub code: &'static str,
    pub minor_units: u32,
    pub symbol: &'static str,
    pub rounding: Mode,
}

const ALL: [Currency; %d] = [
%s
];

pub fn get_currency(code: &str) -> Option<Currency> {
    ALL.iter().copied().find(|c| c.code == code)
}

pub fn list_currencies() -> Vec<&'static str> {
    ALL.iter().map(|c| c.code).collect()
}
""" % (len(CURRENCIES), "\n".join(f"    {c[0].lower()}::{c[0]}," for c in CURRENCIES))
    modes = {"half_up": "HalfUp", "half_down": "HalfDown", "half_even": "HalfEven"}
    for code, units, sym, mode in CURRENCIES:
        f[f"src/currencies/{code.lower()}.rs"] = f"""use super::Currency;
use crate::calc::modes::Mode;

pub const {code}: Currency = Currency {{
    code: "{code}",
    minor_units: {units},
    symbol: "{sym}",
    rounding: Mode::{modes[mode]},
}};
"""
    f["src/util/mod.rs"] = "pub mod assert;\npub mod ints;\n"
    f["src/util/ints.rs"] = """// Small integer helpers. All money amounts are non-negative integers in minor units.
pub fn checked_mul(a: u64, b: u64, what: &str) -> u64 {
    a.checked_mul(b)
        .unwrap_or_else(|| panic!("{what} overflows"))
}
"""
    f["src/util/assert.rs"] = """pub fn invariant(cond: bool, message: &str) {
    if !cond {
        panic!("invariant failed: {message}");
    }
}
"""
    f["src/money/mod.rs"] = "pub mod allocate;\npub mod money;\npub mod round;\n"
    f["src/money/round.rs"] = """// round_half_up(n, d): n / d rounded to the nearest integer, ties rounded up. d > 0.
pub fn round_half_up(n: u64, d: u64) -> u64 {
    let q = n / d;
    let r = n % d;
    if 2 * r >= d {
        q + 1
    } else {
        q
    }
}

// round_down(n, d): n / d truncated.
pub fn round_down(n: u64, d: u64) -> u64 {
    n / d
}
"""
    f["src/money/allocate.rs"] = """use crate::util::assert::invariant;

// allocate(amount, parts): split amount into `parts` integer shares that differ by
// at most one minor unit; the first shares get the extra units. Sums to amount.
pub fn allocate(amount: u64, parts: u64) -> Vec<u64> {
    invariant(parts > 0, "parts must be positive");
    let base = amount / parts;
    let extra = amount - base * parts;
    (0..parts).map(|i| base + u64::from(i < extra)).collect()
}
"""
    f["src/money/money.rs"] = """#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Money {
    pub amount: u64,
    pub currency: String,
}

impl Money {
    pub fn new(amount: u64, currency: &str) -> Self {
        Money {
            amount,
            currency: currency.to_string(),
        }
    }

    pub fn add(&self, other: &Money) -> Money {
        assert_eq!(self.currency, other.currency, "currency mismatch");
        Money::new(self.amount + other.amount, &self.currency)
    }
}
"""
    f["src/tax/mod.rs"] = "pub mod rates;\npub mod round_tax;\npub mod tax;\n"
    f["src/tax/rates.rs"] = """// Sales tax / VAT rates in basis points (1900 = 19%).
const RATES: &[(&str, u64)] = &[
""" + "".join(f'    ("{r}", {bp}),\n' for r, bp in RATES) + """];

pub fn rate_for(region: &str) -> Option<u64> {
    RATES.iter().find(|(r, _)| *r == region).map(|(_, bp)| *bp)
}
"""
    f["src/tax/tax.rs"] = """use super::rates::rate_for;
use crate::calc::percent::percent_of;
use crate::currencies::Currency;

// compute_tax(amount, region, currency): tax on `amount` (minor units), rounded with
// the currency's rounding mode. None for an unknown region.
pub fn compute_tax(amount: u64, region: &str, currency: &Currency) -> Option<u64> {
    Some(percent_of(amount, rate_for(region)?, currency.rounding))
}
"""
    f["src/tax/round_tax.rs"] = """use super::rates::rate_for;

// Display helpers for tax lines on reports. Rates are shown as percentages with
// at most two decimals ("19%", "7.25%"); the tax amount itself is never rounded here.
pub fn format_rate(region: &str) -> Option<String> {
    let bp = rate_for(region)?;
    let pct = (bp as f64).round() / 100.0;
    Some(format!("{pct}%"))
}

pub fn tax_line(region: &str, tax: u64) -> Option<(String, u64)> {
    Some((format!("Tax ({})", format_rate(region)?), tax))
}
"""
    f["src/discount/mod.rs"] = "pub mod coupons;\npub mod discount;\n"
    f["src/discount/coupons.rs"] = """// Coupon codes and their discount in basis points.
const COUPONS: &[(&str, u64)] = &[""" + ", ".join(f'("{c}", {bp})' for c, bp in COUPONS) + """];

pub fn coupon_rate(code: &str) -> Option<u64> {
    COUPONS.iter().find(|(c, _)| *c == code).map(|(_, bp)| *bp)
}
"""
    f["src/discount/discount.rs"] = """use super::coupons::coupon_rate;
use crate::calc::percent::percent_of;
use crate::currencies::Currency;

// discount_for(subtotal, coupon, currency): the coupon's discount on the subtotal,
// rounded with the currency's rounding mode; Some(0) without a coupon, None for an
// unknown coupon.
pub fn discount_for(subtotal: u64, coupon: Option<&str>, currency: &Currency) -> Option<u64> {
    match coupon {
        None => Some(0),
        Some(code) => Some(percent_of(subtotal, coupon_rate(code)?, currency.rounding)),
    }
}
"""
    f["src/invoice/mod.rs"] = "pub mod invoice;\npub mod line;\npub mod totals;\n"
    f["src/invoice/line.rs"] = """use crate::util::ints::checked_mul;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineItem {
    pub unit_price: u64,
    pub qty: u64,
}

// line_amount(line): unit price (minor units) times quantity.
pub fn line_amount(line: &LineItem) -> u64 {
    checked_mul(line.unit_price, line.qty, "line amount")
}
"""
    f["src/invoice/totals.rs"] = """pub fn sum(values: impl IntoIterator<Item = u64>) -> u64 {
    values.into_iter().sum()
}
"""
    f["src/invoice/invoice.rs"] = """use super::line::{line_amount, LineItem};
use super::totals::sum;
use crate::currencies::get_currency;
use crate::discount::discount::discount_for;
use crate::tax::tax::compute_tax;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceRequest<'a> {
    pub currency: &'a str,
    pub region: &'a str,
    pub lines: Vec<LineItem>,
    pub coupon: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invoice {
    pub currency: String,
    pub subtotal: u64,
    pub discount: u64,
    pub tax: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvoiceError {
    UnknownCurrency(String),
    UnknownRegion(String),
    UnknownCoupon(String),
}

// build_invoice: subtotal of the lines, minus the coupon discount, plus tax on the
// discounted amount. All amounts are integers in the currency's minor units.
pub fn build_invoice(req: &InvoiceRequest) -> Result<Invoice, InvoiceError> {
    let currency = get_currency(req.currency)
        .ok_or_else(|| InvoiceError::UnknownCurrency(req.currency.to_string()))?;
    let subtotal = sum(req.lines.iter().map(line_amount));
    let discount = discount_for(subtotal, req.coupon, &currency)
        .ok_or_else(|| InvoiceError::UnknownCoupon(req.coupon.unwrap_or("").to_string()))?;
    let taxable = subtotal - discount;
    let tax = compute_tax(taxable, req.region, &currency)
        .ok_or_else(|| InvoiceError::UnknownRegion(req.region.to_string()))?;
    Ok(Invoice {
        currency: req.currency.to_string(),
        subtotal,
        discount,
        tax,
        total: taxable + tax,
    })
}
"""
    f["src/format/mod.rs"] = "#[allow(clippy::module_inception)]\npub mod format;\npub mod precision;\n"
    f["src/format/precision.rs"] = """// split_minor(amount, minor_units): (major, minor) parts of an amount in minor units.
pub fn split_minor(amount: u64, minor_units: u32) -> (u64, u64) {
    let factor = 10u64.pow(minor_units);
    (amount / factor, amount % factor)
}

// pad_minor(minor, minor_units): the minor part with leading zeros ("05").
pub fn pad_minor(minor: u64, minor_units: u32) -> String {
    format!("{:0width$}", minor, width = minor_units as usize)
}
"""
    f["src/format/format.rs"] = """use super::precision::{pad_minor, split_minor};
use crate::currencies::get_currency;

// format_money(amount, currency): "EUR 12.34", "JPY 1234", "KWD 1.234".
pub fn format_money(amount: u64, currency: &str) -> String {
    let units = get_currency(currency).map_or(2, |c| c.minor_units);
    let (major, minor) = split_minor(amount, units);
    if units == 0 {
        format!("{currency} {major}")
    } else {
        format!("{currency} {major}.{}", pad_minor(minor, units))
    }
}
"""
    f["src/legacy/mod.rs"] = "pub mod round_v1;\n"
    f["src/legacy/round_v1.rs"] = """// DEPRECATED: float-based rounding from v1, kept only for the old CSV export
// script (removed in 2.0). Nothing in src/ uses it.
pub fn round_money_v1(value: f64, decimals: i32) -> f64 {
    let f = 10f64.powi(decimals);
    (value * f + 0.5).round() / f
}
"""
    f["src/report/mod.rs"] = "pub mod summary;\n"
    f["src/report/summary.rs"] = """use crate::format::format::format_money;
use crate::invoice::invoice::Invoice;
use crate::money::money::Money;

// summarize(invoices): one "CUR total" line per currency, in first-seen order.
pub fn summarize(invoices: &[Invoice]) -> Vec<String> {
    let mut totals: Vec<Money> = Vec::new();
    for inv in invoices {
        let add = Money::new(inv.total, &inv.currency);
        match totals.iter_mut().find(|m| m.currency == inv.currency) {
            Some(m) => *m = m.add(&add),
            None => totals.push(add),
        }
    }
    totals
        .iter()
        .map(|m| format_money(m.amount, &m.currency))
        .collect()
}
"""

    def inv(c):
        cur, region, lines, coupon = c
        ls = ", ".join(f"LineItem {{ unit_price: {u}, qty: {n} }}" for u, n in lines)
        cp = f'Some("{coupon}")' if coupon else "None"
        s, d, tx, tot = _invoice(*c)
        return (f'    check("{cur}", "{region}", vec![{ls}], {cp}, [{s}, {d}, {tx}, {tot}], "{_fmt(tot, cur)}");')

    head = """use evaltask::{allocate, build_invoice, div_round, format_money, summarize};
use evaltask::{Invoice, InvoiceRequest, LineItem, Mode};

fn check(currency: &str, region: &str, lines: Vec<LineItem>, coupon: Option<&str>, want: [u64; 4], formatted: &str) {
    let req = InvoiceRequest { currency, region, lines, coupon };
    let inv = build_invoice(&req).expect("valid invoice");
    let [subtotal, discount, tax, total] = want;
    let expected = Invoice { currency: currency.to_string(), subtotal, discount, tax, total };
    assert_eq!(inv, expected, "{req:?}");
    assert_eq!(format_money(inv.total, currency), formatted);
}
"""
    visible = head.replace("use evaltask::{allocate, build_invoice, div_round, format_money, summarize};\nuse evaltask::{Invoice, InvoiceRequest, LineItem, Mode};",
                           "use evaltask::{build_invoice, format_money, Invoice, InvoiceRequest, LineItem};") + """
#[test]
fn usd_invoice_with_california_sales_tax() {
""" + inv(VISIBLE_CASES[0]) + """
}

// Bug report #112: EUR invoice total is one cent too low.
#[test]
fn eur_invoice_with_german_vat() {
""" + inv(VISIBLE_CASES[1]) + """
}
"""
    assert _squash(visible) == _squash(RS_VISIBLE)
    visible = RS_VISIBLE
    mode = {"half_up": "Mode::HalfUp", "half_down": "Mode::HalfDown", "half_even": "Mode::HalfEven"}

    def inv_struct(cur, total):
        return f'Invoice {{ currency: "{cur}".to_string(), subtotal: 0, discount: 0, tax: 0, total: {total} }}'

    hidden = head + """
#[test]
fn hidden_invoices_across_currencies_regions_and_coupons() {
""" + "\n".join(inv(c) for c in HIDDEN_CASES) + """
}

#[test]
fn hidden_div_round_modes() {
""" + "\n".join(f"    assert_eq!(div_round({n}, {d}, {mode[m]}), {w});" for n, d, m, w in DIVS) + """
}

#[test]
fn hidden_unrelated_helpers_unchanged() {
""" + "\n".join(f"    assert_eq!(allocate({a}, {p}), vec!{w});" for a, p, w in ALLOCS) + f"""
    assert_eq!(format_money(1234, "KWD"), "KWD 1.234");
    assert_eq!(format_money(5, "USD"), "USD 0.05");
    assert_eq!(format_money(1234, "JPY"), "JPY 1234");
    let invoices = [{inv_struct("EUR", 150)}, {inv_struct("USD", 5)}, {inv_struct("EUR", 1)}];
    assert_eq!(summarize(&invoices), vec!["EUR 1.51", "USD 0.05"]);
}}
"""
    ref = {"src/calc/ties.rs": f["src/calc/ties.rs"].replace("q + ((q + 1) % 2)", "q + (q % 2)")}
    mutant = {"src/currencies/eur.rs": f["src/currencies/eur.rs"].replace("Mode::HalfEven", "Mode::HalfUp")}
    return f, visible, hidden, ref, mutant


# ============================================================== Go
def _go_map(pairs):
    width = max(len(k) for k, _ in pairs) + 3  # quotes and colon
    return "".join(f'\t{(chr(34) + k + chr(34) + ":").ljust(width)} {v},\n' for k, v in pairs)


def go_files():
    f = {}
    f["calc/modes.go"] = """package calc

// Mode is a rounding mode for halfway cases.
type Mode string

const (
	HalfUp   Mode = "half_up"
	HalfDown Mode = "half_down"
	HalfEven Mode = "half_even"
)
"""
    f["calc/ties.go"] = """package calc

import "fmt"

// BreakTie returns the result for a value exactly halfway between q and q + 1.
func BreakTie(q int64, mode Mode) int64 {
	switch mode {
	case HalfUp:
		return q + 1
	case HalfDown:
		return q
	case HalfEven:
		return q + ((q + 1) % 2)
	}
	panic(fmt.Sprintf("unknown rounding mode %q", mode))
}
"""
    f["calc/divide.go"] = """package calc

import "evaltask/money"

// DivRound returns n / d rounded to an integer; halfway cases use mode.
// n >= 0, d > 0.
func DivRound(n, d int64, mode Mode) int64 {
	if mode == HalfUp {
		return money.RoundHalfUp(n, d)
	}
	q, r := n/d, n%d
	switch {
	case 2*r > d:
		return q + 1
	case 2*r < d:
		return q
	}
	return BreakTie(q, mode)
}
"""
    f["calc/percent.go"] = """package calc

// PercentOf returns amount * basisPoints / 10000, rounded.
func PercentOf(amount, basisPoints int64, mode Mode) int64 {
	return DivRound(amount*basisPoints, 10000, mode)
}
"""
    modes = {"half_up": "calc.HalfUp", "half_down": "calc.HalfDown", "half_even": "calc.HalfEven"}
    for code, units, sym, mode in CURRENCIES:
        f[f"currencies/{code.lower()}.go"] = f"""package currencies

import "evaltask/calc"

var {code} = Currency{{Code: "{code}", MinorUnits: {units}, Symbol: "{sym}", Rounding: {modes[mode]}}}
"""
    f["currencies/currencies.go"] = """package currencies

import (
	"fmt"

	"evaltask/calc"
)

type Currency struct {
	Code       string
	MinorUnits int
	Symbol     string
	Rounding   calc.Mode
}

func all() []Currency { return []Currency{%s} }

// Get returns the currency with the given code.
func Get(code string) (Currency, error) {
	for _, c := range all() {
		if c.Code == code {
			return c, nil
		}
	}
	return Currency{}, fmt.Errorf("unknown currency %%s", code)
}

// List returns all currency codes.
func List() []string {
	var out []string
	for _, c := range all() {
		out = append(out, c.Code)
	}
	return out
}
""" % ", ".join(c[0] for c in CURRENCIES)
    f["util/ints.go"] = """// Package util has small helpers. All money amounts are non-negative integers
// in minor units.
package util

import "fmt"

// AssertAmount panics unless n is a non-negative amount.
func AssertAmount(n int64, what string) int64 {
	if n < 0 {
		panic(fmt.Sprintf("%s must be non-negative, got %d", what, n))
	}
	return n
}
"""
    f["util/assert.go"] = """package util

// Invariant panics with message when cond is false.
func Invariant(cond bool, message string) {
	if !cond {
		panic("invariant failed: " + message)
	}
}
"""
    f["money/round.go"] = """// Package money has amount helpers.
package money

// RoundHalfUp returns n / d rounded to the nearest integer, ties rounded up.
// n >= 0, d > 0.
func RoundHalfUp(n, d int64) int64 {
	q, r := n/d, n%d
	if 2*r >= d {
		return q + 1
	}
	return q
}

// RoundDown returns n / d truncated.
func RoundDown(n, d int64) int64 { return n / d }
"""
    f["money/allocate.go"] = """package money

import "evaltask/util"

// Allocate splits amount into parts integer shares that differ by at most one
// minor unit; the first shares get the extra units. The shares sum to amount.
func Allocate(amount int64, parts int) []int64 {
	util.AssertAmount(amount, "amount")
	util.Invariant(parts > 0, "parts must be positive")
	base := amount / int64(parts)
	extra := amount - base*int64(parts)
	out := make([]int64, parts)
	for i := range out {
		out[i] = base
		if int64(i) < extra {
			out[i]++
		}
	}
	return out
}
"""
    f["money/money.go"] = """package money

import "fmt"

type Money struct {
	Amount   int64
	Currency string
}

// Add returns a + b; both must have the same currency.
func (a Money) Add(b Money) Money {
	if a.Currency != b.Currency {
		panic(fmt.Sprintf("currency mismatch: %s vs %s", a.Currency, b.Currency))
	}
	return Money{Amount: a.Amount + b.Amount, Currency: a.Currency}
}
"""
    f["tax/rates.go"] = """// Package tax computes sales tax / VAT.
package tax

import "fmt"

// rates are in basis points (1900 = 19%).
var rates = map[string]int64{
""" + _go_map(RATES) + """}

// RateFor returns the rate for region in basis points.
func RateFor(region string) (int64, error) {
	bp, ok := rates[region]
	if !ok {
		return 0, fmt.Errorf("unknown region %s", region)
	}
	return bp, nil
}
"""
    f["tax/tax.go"] = """package tax

import (
	"evaltask/calc"
	"evaltask/currencies"
)

// ComputeTax returns the tax on amount (minor units), rounded with the
// currency's rounding mode.
func ComputeTax(amount int64, region string, cur currencies.Currency) (int64, error) {
	bp, err := RateFor(region)
	if err != nil {
		return 0, err
	}
	return calc.PercentOf(amount, bp, cur.Rounding), nil
}
"""
    f["tax/round_tax.go"] = """package tax

import (
	"fmt"
	"math"
)

// FormatRate is a display helper for tax lines on reports: rates are shown as
// percentages with at most two decimals ("19%", "7.25%"). The tax amount itself
// is never rounded here.
func FormatRate(region string) (string, error) {
	bp, err := RateFor(region)
	if err != nil {
		return "", err
	}
	pct := math.Round(float64(bp)) / 100
	return fmt.Sprintf("%g%%", pct), nil
}
"""
    f["discount/coupons.go"] = """// Package discount applies coupon discounts.
package discount

import "fmt"

// coupons maps codes to their discount in basis points.
var coupons = map[string]int64{
""" + _go_map(COUPONS) + """}

// CouponRate returns the coupon's discount in basis points.
func CouponRate(code string) (int64, error) {
	bp, ok := coupons[code]
	if !ok {
		return 0, fmt.Errorf("unknown coupon %s", code)
	}
	return bp, nil
}
"""
    f["discount/discount.go"] = """package discount

import (
	"evaltask/calc"
	"evaltask/currencies"
)

// DiscountFor returns the coupon's discount on subtotal, rounded with the
// currency's rounding mode; 0 without a coupon ("").
func DiscountFor(subtotal int64, coupon string, cur currencies.Currency) (int64, error) {
	if coupon == "" {
		return 0, nil
	}
	bp, err := CouponRate(coupon)
	if err != nil {
		return 0, err
	}
	return calc.PercentOf(subtotal, bp, cur.Rounding), nil
}
"""
    f["invoice/line.go"] = """// Package invoice builds invoices.
package invoice

import "evaltask/util"

type LineItem struct {
	UnitPrice int64
	Qty       int64
}

// Amount is the unit price (minor units) times the quantity.
func (l LineItem) Amount() int64 {
	return util.AssertAmount(l.UnitPrice, "unit price") * util.AssertAmount(l.Qty, "qty")
}
"""
    f["invoice/totals.go"] = """package invoice

func sum(values []int64) int64 {
	var s int64
	for _, v := range values {
		s += v
	}
	return s
}
"""
    f["invoice/invoice.go"] = """package invoice

import (
	"evaltask/currencies"
	"evaltask/discount"
	"evaltask/tax"
)

type Request struct {
	Currency string
	Region   string
	Lines    []LineItem
	Coupon   string // "" for none
}

type Invoice struct {
	Currency string
	Subtotal int64
	Discount int64
	Tax      int64
	Total    int64
}

// Build returns the subtotal of the lines, minus the coupon discount, plus tax
// on the discounted amount. All amounts are integers in minor units.
func Build(req Request) (Invoice, error) {
	cur, err := currencies.Get(req.Currency)
	if err != nil {
		return Invoice{}, err
	}
	amounts := make([]int64, len(req.Lines))
	for i, l := range req.Lines {
		amounts[i] = l.Amount()
	}
	subtotal := sum(amounts)
	disc, err := discount.DiscountFor(subtotal, req.Coupon, cur)
	if err != nil {
		return Invoice{}, err
	}
	taxable := subtotal - disc
	t, err := tax.ComputeTax(taxable, req.Region, cur)
	if err != nil {
		return Invoice{}, err
	}
	return Invoice{Currency: req.Currency, Subtotal: subtotal, Discount: disc, Tax: t, Total: taxable + t}, nil
}
"""
    f["format/precision.go"] = """// Package format renders money amounts.
package format

import "fmt"

// SplitMinor returns the major and minor parts of an amount in minor units.
func SplitMinor(amount int64, minorUnits int) (int64, int64) {
	factor := int64(1)
	for i := 0; i < minorUnits; i++ {
		factor *= 10
	}
	return amount / factor, amount % factor
}

// PadMinor returns the minor part with leading zeros ("05").
func PadMinor(minor int64, minorUnits int) string {
	return fmt.Sprintf("%0*d", minorUnits, minor)
}
"""
    f["format/format.go"] = """package format

import (
	"fmt"

	"evaltask/currencies"
)

// Money formats an amount: "EUR 12.34", "JPY 1234", "KWD 1.234".
func Money(amount int64, currency string) string {
	units := 2
	if c, err := currencies.Get(currency); err == nil {
		units = c.MinorUnits
	}
	major, minor := SplitMinor(amount, units)
	if units == 0 {
		return fmt.Sprintf("%s %d", currency, major)
	}
	return fmt.Sprintf("%s %d.%s", currency, major, PadMinor(minor, units))
}
"""
    f["legacy/round_v1.go"] = """// Package legacy is DEPRECATED: float-based rounding from v1, kept only for the
// old CSV export script (removed in 2.0). Nothing else uses it.
package legacy

import "math"

func RoundMoneyV1(value float64, decimals int) float64 {
	f := math.Pow(10, float64(decimals))
	return math.Round(value*f+0.5) / f
}
"""
    f["report/summary.go"] = """// Package report summarizes invoices.
package report

import (
	"evaltask/format"
	"evaltask/invoice"
	"evaltask/money"
)

// Summarize returns one "CUR total" line per currency, in first-seen order.
func Summarize(invoices []invoice.Invoice) []string {
	var totals []money.Money
	for _, inv := range invoices {
		add := money.Money{Amount: inv.Total, Currency: inv.Currency}
		found := false
		for i := range totals {
			if totals[i].Currency == inv.Currency {
				totals[i] = totals[i].Add(add)
				found = true
			}
		}
		if !found {
			totals = append(totals, add)
		}
	}
	out := make([]string, len(totals))
	for i, m := range totals {
		out[i] = format.Money(m.Amount, m.Currency)
	}
	return out
}
"""
    f["api.go"] = """// Package evaltask is an invoicing library: see the subpackages.
package evaltask

import (
	"evaltask/calc"
	"evaltask/format"
	"evaltask/invoice"
	"evaltask/money"
	"evaltask/report"
)

var (
	BuildInvoice = invoice.Build
	FormatMoney  = format.Money
	Allocate     = money.Allocate
	DivRound     = calc.DivRound
	Summarize    = report.Summarize
)
"""

    def inv(c):
        cur, region, lines, coupon = c
        ls = ", ".join(f"{{UnitPrice: {u}, Qty: {n}}}" for u, n in lines)
        s, d, tx, tot = _invoice(*c)
        return (f'\t{{invoice.Request{{Currency: "{cur}", Region: "{region}", Lines: []invoice.LineItem{{{ls}}}, '
                f'Coupon: "{coupon or ""}"}}, [4]int64{{{s}, {d}, {tx}, {tot}}}, "{_fmt(tot, cur)}"}},')

    def table(name, cases):
        return f"var {name} = []invoiceCase{{\n" + "\n".join(inv(c) for c in cases) + "\n}\n"

    common = """type invoiceCase struct {
	req       invoice.Request
	want      [4]int64 // subtotal, discount, tax, total
	formatted string
}

func checkInvoices(t *testing.T, cases []invoiceCase) {
	t.Helper()
	for _, c := range cases {
		inv, err := BuildInvoice(c.req)
		want := invoice.Invoice{Currency: c.req.Currency, Subtotal: c.want[0], Discount: c.want[1], Tax: c.want[2], Total: c.want[3]}
		if err != nil || inv != want {
			t.Errorf("%+v: got %+v, %v; want %+v", c.req, inv, err, want)
			continue
		}
		if got := FormatMoney(inv.Total, c.req.Currency); got != c.formatted {
			t.Errorf("%+v: formatted %q, want %q", c.req, got, c.formatted)
		}
	}
}
"""
    visible = """package evaltask

import (
	"testing"

	"evaltask/invoice"
)

""" + common + "\n" + table("visibleUSD", VISIBLE_CASES[:1]) + "\n// Bug report #112: EUR invoice total is one cent too low.\n" + table("visibleEUR", VISIBLE_CASES[1:]) + """
func TestVisibleUSDInvoiceWithCaliforniaSalesTax(t *testing.T) { checkInvoices(t, visibleUSD) }

func TestVisibleEURInvoiceWithGermanVAT(t *testing.T) { checkInvoices(t, visibleEUR) }
"""
    mode = {"half_up": "calc.HalfUp", "half_down": "calc.HalfDown", "half_even": "calc.HalfEven"}
    hidden = """package evaltask

import (
	"reflect"
	"testing"

	"evaltask/calc"
	"evaltask/invoice"
)

""" + table("hiddenCases", HIDDEN_CASES) + """
func TestHiddenInvoicesAcrossCurrenciesRegionsCoupons(t *testing.T) { checkInvoices(t, hiddenCases) }

func TestHiddenDivRoundModes(t *testing.T) {
	cases := []struct {
		n, d int64
		mode calc.Mode
		want int64
	}{
""" + "\n".join(f"\t\t{{{n}, {d}, {mode[m]}, {w}}}," for n, d, m, w in DIVS) + """
	}
	for _, c := range cases {
		if got := DivRound(c.n, c.d, c.mode); got != c.want {
			t.Errorf("DivRound(%d, %d, %s) = %d, want %d", c.n, c.d, c.mode, got, c.want)
		}
	}
}

func TestHiddenUnrelatedHelpersUnchanged(t *testing.T) {
""" + "\n".join(
        f"\tif got := Allocate({a}, {p}); !reflect.DeepEqual(got, []int64{{{', '.join(map(str, w))}}}) {{\n"
        f"\t\tt.Errorf(\"Allocate({a}, {p}) = %v\", got)\n\t}}" for a, p, w in ALLOCS) + """
	for amount, want := range map[string]string{"KWD": "KWD 1.234", "JPY": "JPY 1234"} {
		if got := FormatMoney(1234, amount); got != want {
			t.Errorf("got %q, want %q", got, want)
		}
	}
	if got := FormatMoney(5, "USD"); got != "USD 0.05" {
		t.Errorf("got %q", got)
	}
	got := Summarize([]invoice.Invoice{{Currency: "EUR", Total: 150}, {Currency: "USD", Total: 5}, {Currency: "EUR", Total: 1}})
	if !reflect.DeepEqual(got, []string{"EUR 1.51", "USD 0.05"}) {
		t.Errorf("Summarize = %q", got)
	}
}
"""
    ref = {"calc/ties.go": f["calc/ties.go"].replace("q + ((q + 1) % 2)", "q + (q % 2)")}
    mutant = {"currencies/eur.go": f["currencies/eur.go"].replace("calc.HalfEven", "calc.HalfUp")}
    return f, visible, hidden, ref, mutant


def _task(lang):
    if lang in ("js", "ts"):
        files, visible, hidden, ref, mutant = jsts_files(lang)
        vis_name = f"test/invoice.test.{lang}"
        repo = {**files, vis_name: visible, "package.json": (_js.PKG if lang == "js" else _ts.PKG)}
        hidden_files = {f"invoice.hidden.test.{lang}": hidden}
        check = {**(_js.TASKS["1-easy"]["check"] if lang == "js" else _ts.CHECK)}
        cmd = "npm test" if lang == "js" else "npm test (and npm run typecheck)"
    elif lang == "rust":
        files, visible, hidden, ref, mutant = rust_files()
        vis_name = "tests/visible.rs"
        repo = {**files, vis_name: visible, "Cargo.toml": _rust.CARGO_TOML, "Cargo.lock": _rust.CARGO_LOCK,
                ".gitignore": _rust.GITIGNORE}
        hidden_files = {"hidden.rs": hidden}
        check = _rust.CHECK
        cmd = "cargo test"
    else:
        files, visible, hidden, ref, mutant = go_files()
        vis_name = "visible_test.go"
        repo = {**files, vis_name: visible, "go.mod": _go.GO_MOD}
        hidden_files = {"hidden_test.go": hidden}
        check = _go.CHECK
        cmd = "go test ./..."
    for rel, text in {**ref, **mutant}.items():
        assert text != files[rel], (lang, rel)
    return {"prompt": PROMPT.format(test=vis_name, cmd=cmd), "repo": repo, "hidden": hidden_files,
            "ref": ref, "mutant": mutant, "check": check}


TASKS = {lang: _task(lang) for lang in ("js", "ts", "rust", "go")}
