"""6-feature: add partial refunds to a tiny order service (money, errors, model,
store, service, format, cli). The feature crosses every layer. Visible tests hit
the service; hidden tests drive the CLI end to end plus the spec's edge cases."""
from taskdefs import go as _go
from taskdefs import js as _js
from taskdefs import rust as _rust
from taskdefs import ts as _ts

TIER = "6-feature"

SPEC = r"""# Partial refunds

Paid orders can be refunded in one or more parts. Amounts are integer cents
internally; the CLI takes dollar amounts in the same format as prices
("5", "5.5", "5.25").

## Data

A refund has an id, an amount in cents and a reason. An order keeps its refunds
in creation order. Refund ids are "r1", "r2", ... per order. The order's refunded
total is the sum of its refunds.

## Service: refund(orderId, amountCents, reason) -> the new refund

Checks, in this order (the first failing one wins):

1. unknown order: NOT_FOUND
2. amountCents is not a positive integer: BAD_AMOUNT
3. status is not paid or partially_refunded: NOT_REFUNDABLE
4. amountCents exceeds the remaining amount (order total minus refunds so far):
   EXCEEDS_REMAINING

On success the refund is recorded and the status becomes "refunded" when nothing
remains, otherwise "partially_refunded". A failed refund changes nothing and does
not use up an id. Refunded orders cannot be paid again (NOT_PAYABLE, as today).

## CLI: refund <orderId> <amount> [reason words...]

- Fewer than two arguments: usage error (exit 2), like the other commands.
- The order is looked up before the amount is parsed, so `refund 99 abc` on an
  unknown order reports NOT_FOUND. An amount that does not parse is BAD_AMOUNT.
- The reason is the remaining arguments joined with single spaces, or
  "no reason" when there are none.
- Success prints one line and exits 0:
  `refunded r1 $5.00 on order 1 (remaining $15.00)`
- Errors print `error: <CODE>` and exit 1, like the other commands.

## Output changes

`show <id>`: when the order has refunds, after the existing `total` line add one
line per refund, then the refunded total:

    refund r1 -$5.00 damaged box
    refunded $5.00

`receipt <id>`: when the order has refunds, between the `TOTAL` line and the
`Status:` line add one line per refund, then the net amount paid:

    Refund r1 (damaged box): -$5.00
    Net paid: $15.00

Orders without refunds print exactly as before.
"""

# ============================================================== JS
JS = {
    "src/errors.js": r"""export class OrderError extends Error {
  constructor(code, message = code) {
    super(message);
    this.name = 'OrderError';
    this.code = code;
  }
}
""",
    "src/money.js": r"""import { OrderError } from './errors.js';

// Parses a dollar amount like "12", "12.5" or "12.34" into integer cents.
export function parseAmount(text) {
  const m = /^(\d+)(?:\.(\d{1,2}))?$/.exec(text);
  if (!m) throw new OrderError('BAD_AMOUNT', `bad amount: ${text}`);
  return Number(m[1]) * 100 + Number((m[2] ?? '').padEnd(2, '0'));
}

// Formats integer cents as "$12.34" (negative: "-$12.34").
export function formatCents(cents) {
  const sign = cents < 0 ? '-' : '';
  const abs = Math.abs(cents);
  return `${sign}$${Math.floor(abs / 100)}.${String(abs % 100).padStart(2, '0')}`;
}
""",
    "src/model.js": r"""// An order: { id, lines: [{ sku, qty, priceCents }], status, refunds }.
// Statuses: 'open' -> 'paid'; refunds add 'partially_refunded' and 'refunded'.
// A refund: { id, amountCents, reason } (see SPEC.md).
export function newOrder(id, lines) {
  return { id, lines, status: 'open', refunds: [] };
}

export function lineTotal(line) {
  return line.qty * line.priceCents;
}

export function orderTotal(order) {
  return order.lines.reduce((sum, line) => sum + lineTotal(line), 0);
}

// Total refunded so far, in cents.
export function refundedCents(order) {
  return 0; // TODO: partial refunds (SPEC.md)
}
""",
    "src/store.js": r"""import { newOrder } from './model.js';

// In-memory order storage with sequential ids starting at 1.
export class OrderStore {
  constructor() {
    this.orders = new Map();
    this.nextId = 1;
  }
  create(lines) {
    const order = newOrder(this.nextId++, lines);
    this.orders.set(order.id, order);
    return order;
  }
  get(id) {
    return this.orders.get(id);
  }
  save(order) {
    this.orders.set(order.id, order);
  }
}
""",
    "src/service.js": r"""import { OrderError } from './errors.js';

export class OrderService {
  constructor(store) {
    this.store = store;
  }

  create(lines) {
    if (lines.length === 0) throw new OrderError('BAD_LINE');
    for (const line of lines) {
      if (!Number.isInteger(line.qty) || line.qty <= 0) throw new OrderError('BAD_QTY');
    }
    return this.store.create(lines.map((line) => ({ ...line })));
  }

  get(id) {
    const order = this.store.get(id);
    if (!order) throw new OrderError('NOT_FOUND');
    return order;
  }

  pay(id) {
    const order = this.get(id);
    if (order.status !== 'open') throw new OrderError('NOT_PAYABLE');
    order.status = 'paid';
    this.store.save(order);
    return order;
  }

  // refund(id, amountCents, reason) -> { id, amountCents, reason }: see SPEC.md.
  refund(id, amountCents, reason) {
    throw new Error('not implemented');
  }
}
""",
    "src/format.js": r"""import { formatCents } from './money.js';
import { lineTotal, orderTotal } from './model.js';

// Lines printed by `show <id>`.
export function orderSummary(order) {
  return [
    `order ${order.id} ${order.status}`,
    ...order.lines.map(
      (l) => `  ${l.qty} x ${l.sku} @ ${formatCents(l.priceCents)} = ${formatCents(lineTotal(l))}`,
    ),
    `total ${formatCents(orderTotal(order))}`,
  ];
}

// Lines printed by `receipt <id>`.
export function receipt(order) {
  return [
    `RECEIPT #${order.id}`,
    ...order.lines.map((l) => `${l.sku} x${l.qty}  ${formatCents(lineTotal(l))}`),
    `TOTAL  ${formatCents(orderTotal(order))}`,
    `Status: ${order.status}`,
  ];
}
""",
    "src/cli.js": r"""import { OrderError } from './errors.js';
import { formatCents, parseAmount } from './money.js';
import { orderTotal } from './model.js';
import { OrderService } from './service.js';
import { OrderStore } from './store.js';
import { orderSummary, receipt } from './format.js';

export function createApp() {
  return { service: new OrderService(new OrderStore()) };
}

const USAGE = { code: 2, out: 'error: USAGE\n' };

function ok(lines) {
  return { code: 0, out: lines.map((line) => line + '\n').join('') };
}

function parseId(text) {
  return /^\d+$/.test(text) ? Number(text) : -1;
}

// "sku:qty:price", e.g. "widget:2:5.50"
function parseLine(text) {
  const parts = text.split(':');
  if (parts.length !== 3 || parts[0] === '') throw new OrderError('BAD_LINE');
  if (!/^\d+$/.test(parts[1])) throw new OrderError('BAD_QTY');
  return { sku: parts[0], qty: Number(parts[1]), priceCents: parseAmount(parts[2]) };
}

// run(app, args) -> { code, out }: one CLI invocation against the app's state.
export function run(app, args) {
  const [cmd, ...rest] = args;
  try {
    switch (cmd) {
      case 'create': {
        if (rest.length === 0) return USAGE;
        const order = app.service.create(rest.map(parseLine));
        return ok([`created order ${order.id}`]);
      }
      case 'pay': {
        if (rest.length !== 1) return USAGE;
        const order = app.service.pay(parseId(rest[0]));
        return ok([`paid order ${order.id} ${formatCents(orderTotal(order))}`]);
      }
      case 'show':
        if (rest.length !== 1) return USAGE;
        return ok(orderSummary(app.service.get(parseId(rest[0]))));
      case 'receipt':
        if (rest.length !== 1) return USAGE;
        return ok(receipt(app.service.get(parseId(rest[0]))));
      default:
        return USAGE;
    }
  } catch (e) {
    if (e instanceof OrderError) return { code: 1, out: `error: ${e.code}\n` };
    throw e;
  }
}
""",
}

JS_VISIBLE = r"""import { test } from 'node:test';
import assert from 'node:assert/strict';
import { OrderStore } from '../src/store.js';
import { OrderService } from '../src/service.js';
import { refundedCents } from '../src/model.js';
import { createApp, run } from '../src/cli.js';

test('create, pay and show through the cli', () => {
  const app = createApp();
  assert.deepEqual(run(app, ['create', 'widget:2:5']), { code: 0, out: 'created order 1\n' });
  assert.deepEqual(run(app, ['pay', '1']), { code: 0, out: 'paid order 1 $10.00\n' });
  assert.deepEqual(run(app, ['show', '1']), {
    code: 0,
    out: 'order 1 paid\n  2 x widget @ $5.00 = $10.00\ntotal $10.00\n',
  });
});

test('partial refund through the service', () => {
  const svc = new OrderService(new OrderStore());
  const order = svc.create([{ sku: 'widget', qty: 2, priceCents: 500 }]);
  svc.pay(order.id);
  assert.deepEqual(svc.refund(order.id, 300, 'scratched'), { id: 'r1', amountCents: 300, reason: 'scratched' });
  assert.equal(svc.get(order.id).status, 'partially_refunded');
  assert.equal(refundedCents(svc.get(order.id)), 300);
});
"""

# Hidden tests are written once against a tiny `cli(...)` helper and rendered per
# language: each step is (args, exit code, output).
FLOW = [
    (["create", "widget:2:5", "gadget:1:10"], 0, "created order 1\n"),
    (["pay", "1"], 0, "paid order 1 $20.00\n"),
    (["refund", "1", "5", "damaged", "box"], 0, "refunded r1 $5.00 on order 1 (remaining $15.00)\n"),
    (["show", "1"], 0, "order 1 partially_refunded\n  2 x widget @ $5.00 = $10.00\n  1 x gadget @ $10.00 = $10.00\ntotal $20.00\nrefund r1 -$5.00 damaged box\nrefunded $5.00\n"),
    (["refund", "1", "14.99"], 0, "refunded r2 $14.99 on order 1 (remaining $0.01)\n"),
    (["refund", "1", "0.01", "rest"], 0, "refunded r3 $0.01 on order 1 (remaining $0.00)\n"),
    (["show", "1"], 0, "order 1 refunded\n  2 x widget @ $5.00 = $10.00\n  1 x gadget @ $10.00 = $10.00\ntotal $20.00\nrefund r1 -$5.00 damaged box\nrefund r2 -$14.99 no reason\nrefund r3 -$0.01 rest\nrefunded $20.00\n"),
    (["refund", "1", "0.01"], 1, "error: NOT_REFUNDABLE\n"),
    (["pay", "1"], 1, "error: NOT_PAYABLE\n"),
]
RECEIPT = [
    (["create", "widget:3:2.50"], 0, "created order 1\n"),
    (["pay", "1"], 0, "paid order 1 $7.50\n"),
    (["refund", "1", "2.5", "wrong", "size"], 0, "refunded r1 $2.50 on order 1 (remaining $5.00)\n"),
    (["receipt", "1"], 0, "RECEIPT #1\nwidget x3  $7.50\nTOTAL  $7.50\nRefund r1 (wrong size): -$2.50\nNet paid: $5.00\nStatus: partially_refunded\n"),
    (["create", "pen:1:1"], 0, "created order 2\n"),
    (["receipt", "2"], 0, "RECEIPT #2\npen x1  $1.00\nTOTAL  $1.00\nStatus: open\n"),
]
ERRORS = [
    (["create", "widget:1:10"], 0, "created order 1\n"),
    (["refund", "1", "5"], 1, "error: NOT_REFUNDABLE\n"),
    (["pay", "1"], 0, "paid order 1 $10.00\n"),
    (["refund", "99", "5"], 1, "error: NOT_FOUND\n"),
    (["refund", "99", "abc"], 1, "error: NOT_FOUND\n"),
    (["refund", "x", "5"], 1, "error: NOT_FOUND\n"),
    (["refund", "1", "0"], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", "-1"], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", "1.234"], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", "abc"], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", ""], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", ".5"], 1, "error: BAD_AMOUNT\n"),
    (["refund", "1", "10.01"], 1, "error: EXCEEDS_REMAINING\n"),
    (["refund", "1"], 2, "error: USAGE\n"),
    (["refund"], 2, "error: USAGE\n"),
    (["show", "1"], 0, "order 1 paid\n  1 x widget @ $10.00 = $10.00\ntotal $10.00\n"),
    (["refund", "1", "4"], 0, "refunded r1 $4.00 on order 1 (remaining $6.00)\n"),
    (["refund", "1", "6.01"], 1, "error: EXCEEDS_REMAINING\n"),
    (["refund", "1", "6"], 0, "refunded r2 $6.00 on order 1 (remaining $0.00)\n"),
    (["receipt", "1"], 0, "RECEIPT #1\nwidget x1  $10.00\nTOTAL  $10.00\nRefund r1 (no reason): -$4.00\nRefund r2 (no reason): -$6.00\nNet paid: $0.00\nStatus: refunded\n"),
]
SCENARIOS = [("refund flow end to end", "flow", FLOW), ("receipt shows refunds and net", "receipt", RECEIPT),
             ("refund errors change nothing", "errors", ERRORS)]


def q(s):
    """A string literal valid in JS, TS, Rust and Go (double quotes, \\n escapes)."""
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n") + '"'


def js_hidden(ext):
    out = [f"""import {{ test }} from 'node:test';
import assert from 'node:assert/strict';
import {{ createApp, run }} from '../../src/cli.{ext}';
"""]
    for title, _slug, steps in SCENARIOS:
        out.append(f"test('hidden: {title}', () => {{\n  const app = createApp();")
        for args, code, text in steps:
            out.append(f"  assert.deepEqual(run(app, [{', '.join(q(a) for a in args)}]), {{ code: {code}, out: {q(text)} }});")
        out.append("});\n")
    return "\n".join(out)


JS_REF = {
    "src/model.js": JS["src/model.js"].replace(
        "  return 0; // TODO: partial refunds (SPEC.md)\n",
        "  return order.refunds.reduce((sum, r) => sum + r.amountCents, 0);\n"),
    "src/service.js": JS["src/service.js"].replace(
        "import { OrderError } from './errors.js';\n",
        "import { OrderError } from './errors.js';\nimport { orderTotal, refundedCents } from './model.js';\n").replace(
        """  refund(id, amountCents, reason) {
    throw new Error('not implemented');
  }""", """  refund(id, amountCents, reason) {
    const order = this.get(id);
    if (!Number.isInteger(amountCents) || amountCents <= 0) throw new OrderError('BAD_AMOUNT');
    if (order.status !== 'paid' && order.status !== 'partially_refunded') {
      throw new OrderError('NOT_REFUNDABLE');
    }
    const remaining = orderTotal(order) - refundedCents(order);
    if (amountCents > remaining) throw new OrderError('EXCEEDS_REMAINING');
    const refund = { id: `r${order.refunds.length + 1}`, amountCents, reason };
    order.refunds.push(refund);
    order.status = amountCents === remaining ? 'refunded' : 'partially_refunded';
    this.store.save(order);
    return refund;
  }"""),
    "src/format.js": JS["src/format.js"].replace(
        "import { lineTotal, orderTotal } from './model.js';",
        "import { lineTotal, orderTotal, refundedCents } from './model.js';").replace(
        """    `total ${formatCents(orderTotal(order))}`,
  ];""", """    `total ${formatCents(orderTotal(order))}`,
    ...order.refunds.map((r) => `refund ${r.id} ${formatCents(-r.amountCents)} ${r.reason}`),
    ...(order.refunds.length ? [`refunded ${formatCents(refundedCents(order))}`] : []),
  ];""").replace(
        """    `TOTAL  ${formatCents(orderTotal(order))}`,
    `Status""", """    `TOTAL  ${formatCents(orderTotal(order))}`,
    ...order.refunds.map((r) => `Refund ${r.id} (${r.reason}): ${formatCents(-r.amountCents)}`),
    ...(order.refunds.length ? [`Net paid: ${formatCents(orderTotal(order) - refundedCents(order))}`] : []),
    `Status"""),
    "src/cli.js": JS["src/cli.js"].replace(
        """      default:
        return USAGE;""", """      case 'refund': {
        if (rest.length < 2) return USAGE;
        const order = app.service.get(parseId(rest[0]));
        const cents = parseAmount(rest[1]);
        const reason = rest.slice(2).join(' ') || 'no reason';
        const refund = app.service.refund(order.id, cents, reason);
        const remaining = orderTotal(order) - refundedCents(order);
        return ok([`refunded ${refund.id} ${formatCents(cents)} on order ${order.id} (remaining ${formatCents(remaining)})`]);
      }
      default:
        return USAGE;""").replace(
        "import { orderTotal } from './model.js';", "import { orderTotal, refundedCents } from './model.js';"),
}
# mutant: EXCEEDS_REMAINING compares against the order total, ignoring earlier refunds
JS_MUTANT = {"src/service.js": JS_REF["src/service.js"].replace(
    "if (amountCents > remaining) throw", "if (amountCents > orderTotal(order)) throw")}

# ============================================================== TS
TS = {
    "src/errors.ts": r"""export type ErrorCode = 'BAD_LINE' | 'BAD_QTY' | 'BAD_AMOUNT' | 'NOT_FOUND' | 'NOT_PAYABLE';

export class OrderError extends Error {
  readonly code: ErrorCode;

  constructor(code: ErrorCode, message: string = code) {
    super(message);
    this.name = 'OrderError';
    this.code = code;
  }
}
""",
    "src/money.ts": r"""import { OrderError } from './errors.ts';

// Parses a dollar amount like "12", "12.5" or "12.34" into integer cents.
export function parseAmount(text: string): number {
  const m = /^(\d+)(?:\.(\d{1,2}))?$/.exec(text);
  if (!m) throw new OrderError('BAD_AMOUNT', `bad amount: ${text}`);
  return Number(m[1]) * 100 + Number((m[2] ?? '').padEnd(2, '0'));
}

// Formats integer cents as "$12.34" (negative: "-$12.34").
export function formatCents(cents: number): string {
  const sign = cents < 0 ? '-' : '';
  const abs = Math.abs(cents);
  return `${sign}$${Math.floor(abs / 100)}.${String(abs % 100).padStart(2, '0')}`;
}
""",
    "src/model.ts": r"""// Statuses: 'open' -> 'paid'; refunds add 'partially_refunded' and 'refunded'.
export type Status = 'open' | 'paid' | 'partially_refunded' | 'refunded';

export interface Line {
  sku: string;
  qty: number;
  priceCents: number;
}

// See SPEC.md.
export interface Refund {
  id: string;
  amountCents: number;
  reason: string;
}

export interface Order {
  id: number;
  lines: Line[];
  status: Status;
  refunds: Refund[];
}

export function newOrder(id: number, lines: Line[]): Order {
  return { id, lines, status: 'open', refunds: [] };
}

export function lineTotal(line: Line): number {
  return line.qty * line.priceCents;
}

export function orderTotal(order: Order): number {
  return order.lines.reduce((sum, line) => sum + lineTotal(line), 0);
}

// Total refunded so far, in cents.
export function refundedCents(order: Order): number {
  return 0; // TODO: partial refunds (SPEC.md)
}
""",
    "src/store.ts": r"""import { newOrder } from './model.ts';
import type { Line, Order } from './model.ts';

// In-memory order storage with sequential ids starting at 1.
export class OrderStore {
  private readonly orders = new Map<number, Order>();
  private nextId = 1;

  create(lines: Line[]): Order {
    const order = newOrder(this.nextId++, lines);
    this.orders.set(order.id, order);
    return order;
  }
  get(id: number): Order | undefined {
    return this.orders.get(id);
  }
  save(order: Order): void {
    this.orders.set(order.id, order);
  }
}
""",
    "src/service.ts": r"""import { OrderError } from './errors.ts';
import type { Line, Order, Refund } from './model.ts';
import type { OrderStore } from './store.ts';

export class OrderService {
  private readonly store: OrderStore;

  constructor(store: OrderStore) {
    this.store = store;
  }

  create(lines: Line[]): Order {
    if (lines.length === 0) throw new OrderError('BAD_LINE');
    for (const line of lines) {
      if (!Number.isInteger(line.qty) || line.qty <= 0) throw new OrderError('BAD_QTY');
    }
    return this.store.create(lines.map((line) => ({ ...line })));
  }

  get(id: number): Order {
    const order = this.store.get(id);
    if (!order) throw new OrderError('NOT_FOUND');
    return order;
  }

  pay(id: number): Order {
    const order = this.get(id);
    if (order.status !== 'open') throw new OrderError('NOT_PAYABLE');
    order.status = 'paid';
    this.store.save(order);
    return order;
  }

  // See SPEC.md.
  refund(id: number, amountCents: number, reason: string): Refund {
    throw new Error('not implemented');
  }
}
""",
    "src/format.ts": r"""import { formatCents } from './money.ts';
import { lineTotal, orderTotal } from './model.ts';
import type { Order } from './model.ts';

// Lines printed by `show <id>`.
export function orderSummary(order: Order): string[] {
  return [
    `order ${order.id} ${order.status}`,
    ...order.lines.map(
      (l) => `  ${l.qty} x ${l.sku} @ ${formatCents(l.priceCents)} = ${formatCents(lineTotal(l))}`,
    ),
    `total ${formatCents(orderTotal(order))}`,
  ];
}

// Lines printed by `receipt <id>`.
export function receipt(order: Order): string[] {
  return [
    `RECEIPT #${order.id}`,
    ...order.lines.map((l) => `${l.sku} x${l.qty}  ${formatCents(lineTotal(l))}`),
    `TOTAL  ${formatCents(orderTotal(order))}`,
    `Status: ${order.status}`,
  ];
}
""",
    "src/cli.ts": r"""import { OrderError } from './errors.ts';
import { formatCents, parseAmount } from './money.ts';
import { orderTotal } from './model.ts';
import type { Line } from './model.ts';
import { OrderService } from './service.ts';
import { OrderStore } from './store.ts';
import { orderSummary, receipt } from './format.ts';

export interface App {
  service: OrderService;
}

export interface Result {
  code: number;
  out: string;
}

export function createApp(): App {
  return { service: new OrderService(new OrderStore()) };
}

const USAGE: Result = { code: 2, out: 'error: USAGE\n' };

function ok(lines: string[]): Result {
  return { code: 0, out: lines.map((line) => line + '\n').join('') };
}

function parseId(text: string): number {
  return /^\d+$/.test(text) ? Number(text) : -1;
}

// "sku:qty:price", e.g. "widget:2:5.50"
function parseLine(text: string): Line {
  const parts = text.split(':');
  if (parts.length !== 3 || parts[0] === '') throw new OrderError('BAD_LINE');
  if (!/^\d+$/.test(parts[1])) throw new OrderError('BAD_QTY');
  return { sku: parts[0], qty: Number(parts[1]), priceCents: parseAmount(parts[2]) };
}

// One CLI invocation against the app's state.
export function run(app: App, args: string[]): Result {
  const [cmd, ...rest] = args;
  try {
    switch (cmd) {
      case 'create': {
        if (rest.length === 0) return USAGE;
        const order = app.service.create(rest.map(parseLine));
        return ok([`created order ${order.id}`]);
      }
      case 'pay': {
        if (rest.length !== 1) return USAGE;
        const order = app.service.pay(parseId(rest[0]));
        return ok([`paid order ${order.id} ${formatCents(orderTotal(order))}`]);
      }
      case 'show':
        if (rest.length !== 1) return USAGE;
        return ok(orderSummary(app.service.get(parseId(rest[0]))));
      case 'receipt':
        if (rest.length !== 1) return USAGE;
        return ok(receipt(app.service.get(parseId(rest[0]))));
      default:
        return USAGE;
    }
  } catch (e) {
    if (e instanceof OrderError) return { code: 1, out: `error: ${e.code}\n` };
    throw e;
  }
}
""",
}

TS_VISIBLE = JS_VISIBLE.replace(".js'", ".ts'")

TS_REF = {
    "src/errors.ts": TS["src/errors.ts"].replace(
        "'NOT_FOUND' | 'NOT_PAYABLE';",
        "'NOT_FOUND' | 'NOT_PAYABLE'\n  | 'NOT_REFUNDABLE' | 'EXCEEDS_REMAINING';"),
    "src/model.ts": TS["src/model.ts"].replace(
        "  return 0; // TODO: partial refunds (SPEC.md)\n",
        "  return order.refunds.reduce((sum, r) => sum + r.amountCents, 0);\n"),
    "src/service.ts": TS["src/service.ts"].replace(
        "import type { Line, Order, Refund } from './model.ts';\n",
        "import { orderTotal, refundedCents } from './model.ts';\nimport type { Line, Order, Refund } from './model.ts';\n").replace(
        """  refund(id: number, amountCents: number, reason: string): Refund {
    throw new Error('not implemented');
  }""", """  refund(id: number, amountCents: number, reason: string): Refund {
    const order = this.get(id);
    if (!Number.isInteger(amountCents) || amountCents <= 0) throw new OrderError('BAD_AMOUNT');
    if (order.status !== 'paid' && order.status !== 'partially_refunded') {
      throw new OrderError('NOT_REFUNDABLE');
    }
    const remaining = orderTotal(order) - refundedCents(order);
    if (amountCents > remaining) throw new OrderError('EXCEEDS_REMAINING');
    const refund: Refund = { id: `r${order.refunds.length + 1}`, amountCents, reason };
    order.refunds.push(refund);
    order.status = amountCents === remaining ? 'refunded' : 'partially_refunded';
    this.store.save(order);
    return refund;
  }"""),
    "src/format.ts": JS_REF["src/format.js"].replace("'./money.js'", "'./money.ts'").replace(
        "import { lineTotal, orderTotal, refundedCents } from './model.js';",
        "import { lineTotal, orderTotal, refundedCents } from './model.js';\nimport type { Order } from './model.ts';").replace(
        "'./model.js'", "'./model.ts'").replace(
        "export function orderSummary(order) {", "export function orderSummary(order: Order): string[] {").replace(
        "export function receipt(order) {", "export function receipt(order: Order): string[] {"),
    "src/cli.ts": TS["src/cli.ts"].replace(
        """      default:
        return USAGE;""", """      case 'refund': {
        if (rest.length < 2) return USAGE;
        const order = app.service.get(parseId(rest[0]));
        const cents = parseAmount(rest[1]);
        const reason = rest.slice(2).join(' ') || 'no reason';
        const refund = app.service.refund(order.id, cents, reason);
        const remaining = orderTotal(order) - refundedCents(order);
        return ok([`refunded ${refund.id} ${formatCents(cents)} on order ${order.id} (remaining ${formatCents(remaining)})`]);
      }
      default:
        return USAGE;""").replace(
        "import { orderTotal } from './model.ts';", "import { orderTotal, refundedCents } from './model.ts';"),
}
TS_MUTANT = {"src/service.ts": TS_REF["src/service.ts"].replace(
    "if (amountCents > remaining) throw", "if (amountCents > orderTotal(order)) throw")}

# ============================================================== Rust
RS = {
    "src/lib.rs": r"""pub mod cli;
pub mod errors;
pub mod format;
pub mod model;
pub mod money;
pub mod service;
pub mod store;

pub use cli::{run, App};
pub use errors::OrderError;
pub use model::{Order, Refund, Status};
pub use service::OrderService;
pub use store::OrderStore;
""",
    "src/errors.rs": r"""use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderError {
    BadLine,
    BadQty,
    BadAmount,
    NotFound,
    NotPayable,
}

impl OrderError {
    // The code printed by the CLI as `error: <CODE>`.
    pub fn code(&self) -> &'static str {
        match self {
            OrderError::BadLine => "BAD_LINE",
            OrderError::BadQty => "BAD_QTY",
            OrderError::BadAmount => "BAD_AMOUNT",
            OrderError::NotFound => "NOT_FOUND",
            OrderError::NotPayable => "NOT_PAYABLE",
        }
    }
}

impl fmt::Display for OrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for OrderError {}
""",
    "src/money.rs": r"""use crate::errors::OrderError;

// Parses a dollar amount like "12", "12.5" or "12.34" into integer cents.
pub fn parse_amount(text: &str) -> Result<u64, OrderError> {
    let (whole, frac) = match text.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (text, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || frac.is_some_and(|f| !digits(f) || f.len() > 2) {
        return Err(OrderError::BadAmount);
    }
    let whole: u64 = whole.parse().map_err(|_| OrderError::BadAmount)?;
    let frac = match frac {
        Some(f) if f.len() == 1 => f.parse::<u64>().unwrap() * 10,
        Some(f) => f.parse::<u64>().unwrap(),
        None => 0,
    };
    Ok(whole * 100 + frac)
}

// Formats integer cents as "$12.34" (negative: "-$12.34").
pub fn format_cents(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}
""",
    "src/model.rs": r"""#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    Paid,
    // used by refunds (SPEC.md)
    PartiallyRefunded,
    Refunded,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Paid => "paid",
            Status::PartiallyRefunded => "partially_refunded",
            Status::Refunded => "refunded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub sku: String,
    pub qty: u64,
    pub price_cents: u64,
}

impl Line {
    pub fn total(&self) -> u64 {
        self.qty * self.price_cents
    }
}

// See SPEC.md.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refund {
    pub id: String,
    pub amount_cents: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub lines: Vec<Line>,
    pub status: Status,
    pub refunds: Vec<Refund>,
}

impl Order {
    pub fn new(id: u64, lines: Vec<Line>) -> Self {
        Order {
            id,
            lines,
            status: Status::Open,
            refunds: Vec::new(),
        }
    }

    pub fn total(&self) -> u64 {
        self.lines.iter().map(Line::total).sum()
    }

    // Total refunded so far, in cents.
    pub fn refunded_cents(&self) -> u64 {
        0 // TODO: partial refunds (SPEC.md)
    }
}
""",
    "src/store.rs": r"""use std::collections::HashMap;

use crate::model::{Line, Order};

// In-memory order storage with sequential ids starting at 1.
#[derive(Debug, Default)]
pub struct OrderStore {
    orders: HashMap<u64, Order>,
    next_id: u64,
}

impl OrderStore {
    pub fn new() -> Self {
        OrderStore {
            orders: HashMap::new(),
            next_id: 1,
        }
    }

    pub fn create(&mut self, lines: Vec<Line>) -> Order {
        let order = Order::new(self.next_id, lines);
        self.next_id += 1;
        self.orders.insert(order.id, order.clone());
        order
    }

    pub fn get(&self, id: u64) -> Option<Order> {
        self.orders.get(&id).cloned()
    }

    pub fn save(&mut self, order: Order) {
        self.orders.insert(order.id, order);
    }
}
""",
    "src/service.rs": r"""use crate::errors::OrderError;
use crate::model::{Line, Order, Refund, Status};
use crate::store::OrderStore;

#[derive(Debug, Default)]
pub struct OrderService {
    store: OrderStore,
}

impl OrderService {
    pub fn new(store: OrderStore) -> Self {
        OrderService { store }
    }

    pub fn create(&mut self, lines: Vec<Line>) -> Result<Order, OrderError> {
        if lines.is_empty() {
            return Err(OrderError::BadLine);
        }
        if lines.iter().any(|l| l.qty == 0) {
            return Err(OrderError::BadQty);
        }
        Ok(self.store.create(lines))
    }

    pub fn get(&self, id: u64) -> Result<Order, OrderError> {
        self.store.get(id).ok_or(OrderError::NotFound)
    }

    pub fn pay(&mut self, id: u64) -> Result<Order, OrderError> {
        let mut order = self.get(id)?;
        if order.status != Status::Open {
            return Err(OrderError::NotPayable);
        }
        order.status = Status::Paid;
        self.store.save(order.clone());
        Ok(order)
    }

    // See SPEC.md.
    pub fn refund(
        &mut self,
        id: u64,
        amount_cents: u64,
        reason: &str,
    ) -> Result<Refund, OrderError> {
        todo!()
    }
}
""",
    "src/format.rs": r"""use crate::model::Order;
use crate::money::format_cents;

fn money(cents: u64) -> String {
    format_cents(cents as i64)
}

// Lines printed by `show <id>`.
pub fn order_summary(order: &Order) -> Vec<String> {
    let mut out = vec![format!("order {} {}", order.id, order.status.as_str())];
    for l in &order.lines {
        out.push(format!(
            "  {} x {} @ {} = {}",
            l.qty,
            l.sku,
            money(l.price_cents),
            money(l.total())
        ));
    }
    out.push(format!("total {}", money(order.total())));
    out
}

// Lines printed by `receipt <id>`.
pub fn receipt(order: &Order) -> Vec<String> {
    let mut out = vec![format!("RECEIPT #{}", order.id)];
    for l in &order.lines {
        out.push(format!("{} x{}  {}", l.sku, l.qty, money(l.total())));
    }
    out.push(format!("TOTAL  {}", money(order.total())));
    out.push(format!("Status: {}", order.status.as_str()));
    out
}
""",
    "src/cli.rs": r"""use crate::errors::OrderError;
use crate::format::{order_summary, receipt};
use crate::model::Line;
use crate::money::{format_cents, parse_amount};
use crate::service::OrderService;
use crate::store::OrderStore;

#[derive(Debug, Default)]
pub struct App {
    pub service: OrderService,
}

impl App {
    pub fn new() -> Self {
        App {
            service: OrderService::new(OrderStore::new()),
        }
    }
}

const USAGE: (i32, &str) = (2, "error: USAGE\n");

fn usage() -> (i32, String) {
    (USAGE.0, USAGE.1.to_string())
}

fn ok(lines: Vec<String>) -> (i32, String) {
    (0, lines.iter().map(|l| format!("{l}\n")).collect())
}

fn parse_id(text: &str) -> u64 {
    // 0 is never a valid id, so it reads as NOT_FOUND
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().unwrap_or(0)
    } else {
        0
    }
}

// "sku:qty:price", e.g. "widget:2:5.50"
fn parse_line(text: &str) -> Result<Line, OrderError> {
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 3 || parts[0].is_empty() {
        return Err(OrderError::BadLine);
    }
    if parts[1].is_empty() || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return Err(OrderError::BadQty);
    }
    Ok(Line {
        sku: parts[0].to_string(),
        qty: parts[1].parse().map_err(|_| OrderError::BadQty)?,
        price_cents: parse_amount(parts[2])?,
    })
}

fn dispatch(app: &mut App, cmd: &str, rest: &[&str]) -> Result<(i32, String), OrderError> {
    match cmd {
        "create" => {
            if rest.is_empty() {
                return Ok(usage());
            }
            let lines = rest
                .iter()
                .map(|t| parse_line(t))
                .collect::<Result<Vec<_>, _>>()?;
            let order = app.service.create(lines)?;
            Ok(ok(vec![format!("created order {}", order.id)]))
        }
        "pay" => {
            if rest.len() != 1 {
                return Ok(usage());
            }
            let order = app.service.pay(parse_id(rest[0]))?;
            let total = format_cents(order.total() as i64);
            Ok(ok(vec![format!("paid order {} {}", order.id, total)]))
        }
        "show" => {
            if rest.len() != 1 {
                return Ok(usage());
            }
            Ok(ok(order_summary(&app.service.get(parse_id(rest[0]))?)))
        }
        "receipt" => {
            if rest.len() != 1 {
                return Ok(usage());
            }
            Ok(ok(receipt(&app.service.get(parse_id(rest[0]))?)))
        }
        _ => Ok(usage()),
    }
}

// One CLI invocation against the app's state: (exit code, output).
pub fn run(app: &mut App, args: &[&str]) -> (i32, String) {
    let Some((cmd, rest)) = args.split_first() else {
        return usage();
    };
    match dispatch(app, cmd, rest) {
        Ok(result) => result,
        Err(e) => (1, format!("error: {}\n", e.code())),
    }
}
""",
}

RS_VISIBLE = r"""use evaltask::model::Line;
use evaltask::{run, App, OrderService, OrderStore, Refund, Status};

#[test]
fn create_pay_and_show_through_the_cli() {
    let mut app = App::new();
    assert_eq!(
        run(&mut app, &["create", "widget:2:5"]),
        (0, "created order 1\n".to_string())
    );
    assert_eq!(
        run(&mut app, &["pay", "1"]),
        (0, "paid order 1 $10.00\n".to_string())
    );
    assert_eq!(
        run(&mut app, &["show", "1"]),
        (
            0,
            "order 1 paid\n  2 x widget @ $5.00 = $10.00\ntotal $10.00\n".to_string()
        )
    );
}

#[test]
fn partial_refund_through_the_service() {
    let mut svc = OrderService::new(OrderStore::new());
    let line = Line {
        sku: "widget".to_string(),
        qty: 2,
        price_cents: 500,
    };
    let order = svc.create(vec![line]).unwrap();
    svc.pay(order.id).unwrap();
    let refund = svc.refund(order.id, 300, "scratched").unwrap();
    assert_eq!(
        refund,
        Refund {
            id: "r1".to_string(),
            amount_cents: 300,
            reason: "scratched".to_string()
        }
    );
    let order = svc.get(order.id).unwrap();
    assert_eq!(order.status, Status::PartiallyRefunded);
    assert_eq!(order.refunded_cents(), 300);
}
"""


def rs_hidden():
    out = ["use evaltask::{run, App};\n"]
    for title, slug, steps in SCENARIOS:
        out.append(f"// {title}\n#[test]\nfn hidden_{slug}() {{\n    let mut app = App::new();")
        for args, code, text in steps:
            out.append(f"    assert_eq!(\n        run(&mut app, &[{', '.join(q(a) for a in args)}]),\n"
                       f"        ({code}, {q(text)}.to_string())\n    );")
        out.append("}\n")
    return "\n".join(out)


RS_REF = {
    "src/errors.rs": RS["src/errors.rs"].replace(
        "    NotPayable,\n}", "    NotPayable,\n    NotRefundable,\n    ExceedsRemaining,\n}").replace(
        '            OrderError::NotPayable => "NOT_PAYABLE",\n',
        '            OrderError::NotPayable => "NOT_PAYABLE",\n'
        '            OrderError::NotRefundable => "NOT_REFUNDABLE",\n'
        '            OrderError::ExceedsRemaining => "EXCEEDS_REMAINING",\n'),
    "src/model.rs": RS["src/model.rs"].replace(
        "        0 // TODO: partial refunds (SPEC.md)\n",
        "        self.refunds.iter().map(|r| r.amount_cents).sum()\n"),
    "src/service.rs": RS["src/service.rs"].replace(
        """    pub fn refund(
        &mut self,
        id: u64,
        amount_cents: u64,
        reason: &str,
    ) -> Result<Refund, OrderError> {
        todo!()
    }""", """    pub fn refund(
        &mut self,
        id: u64,
        amount_cents: u64,
        reason: &str,
    ) -> Result<Refund, OrderError> {
        let mut order = self.get(id)?;
        if amount_cents == 0 {
            return Err(OrderError::BadAmount);
        }
        if !matches!(order.status, Status::Paid | Status::PartiallyRefunded) {
            return Err(OrderError::NotRefundable);
        }
        let remaining = order.total() - order.refunded_cents();
        if amount_cents > remaining {
            return Err(OrderError::ExceedsRemaining);
        }
        let refund = Refund {
            id: format!("r{}", order.refunds.len() + 1),
            amount_cents,
            reason: reason.to_string(),
        };
        order.refunds.push(refund.clone());
        order.status = if amount_cents == remaining {
            Status::Refunded
        } else {
            Status::PartiallyRefunded
        };
        self.store.save(order);
        Ok(refund)
    }"""),
    "src/format.rs": RS["src/format.rs"].replace(
        """    out.push(format!("total {}", money(order.total())));
    out""", """    out.push(format!("total {}", money(order.total())));
    for r in &order.refunds {
        out.push(format!("refund {} -{} {}", r.id, money(r.amount_cents), r.reason));
    }
    if !order.refunds.is_empty() {
        out.push(format!("refunded {}", money(order.refunded_cents())));
    }
    out""").replace(
        """    out.push(format!("TOTAL  {}", money(order.total())));
""", """    out.push(format!("TOTAL  {}", money(order.total())));
    for r in &order.refunds {
        out.push(format!("Refund {} ({}): -{}", r.id, r.reason, money(r.amount_cents)));
    }
    if !order.refunds.is_empty() {
        let net = order.total() - order.refunded_cents();
        out.push(format!("Net paid: {}", money(net)));
    }
"""),
    "src/cli.rs": RS["src/cli.rs"].replace(
        """        _ => Ok(usage()),""", """        "refund" => {
            if rest.len() < 2 {
                return Ok(usage());
            }
            let order = app.service.get(parse_id(rest[0]))?;
            let cents = parse_amount(rest[1])?;
            let reason = if rest.len() > 2 {
                rest[2..].join(" ")
            } else {
                "no reason".to_string()
            };
            let refund = app.service.refund(order.id, cents, &reason)?;
            let order = app.service.get(order.id)?;
            let remaining = format_cents((order.total() - order.refunded_cents()) as i64);
            Ok(ok(vec![format!(
                "refunded {} {} on order {} (remaining {})",
                refund.id,
                format_cents(cents as i64),
                order.id,
                remaining
            )]))
        }
        _ => Ok(usage()),"""),
}
RS_MUTANT = {"src/service.rs": RS_REF["src/service.rs"].replace(
    "        if amount_cents > remaining {", "        if amount_cents > order.total() {")}

# ============================================================== Go
GO = {
    "errors.go": r"""package evaltask

import "errors"

// Each error's message is the code the CLI prints as "error: <CODE>".
var (
	ErrBadLine    = errors.New("BAD_LINE")
	ErrBadQty     = errors.New("BAD_QTY")
	ErrBadAmount  = errors.New("BAD_AMOUNT")
	ErrNotFound   = errors.New("NOT_FOUND")
	ErrNotPayable = errors.New("NOT_PAYABLE")
)

// orderErrors are the errors the CLI reports as "error: <CODE>" (exit 1).
var orderErrors = []error{ErrBadLine, ErrBadQty, ErrBadAmount, ErrNotFound, ErrNotPayable}

// errorCode returns the CLI code for a known order error.
func errorCode(err error) (string, bool) {
	for _, known := range orderErrors {
		if errors.Is(err, known) {
			return known.Error(), true
		}
	}
	return "", false
}
""",
    "money.go": r"""package evaltask

import (
	"fmt"
	"regexp"
	"strconv"
)

var amountRe = regexp.MustCompile(`^(\d+)(?:\.(\d{1,2}))?$`)

// ParseAmount parses a dollar amount like "12", "12.5" or "12.34" into cents.
func ParseAmount(text string) (int64, error) {
	m := amountRe.FindStringSubmatch(text)
	if m == nil {
		return 0, ErrBadAmount
	}
	whole, err := strconv.ParseInt(m[1], 10, 64)
	if err != nil {
		return 0, ErrBadAmount
	}
	frac := int64(0)
	if m[2] != "" {
		frac, _ = strconv.ParseInt(m[2], 10, 64)
		if len(m[2]) == 1 {
			frac *= 10
		}
	}
	return whole*100 + frac, nil
}

// FormatCents formats integer cents as "$12.34" (negative: "-$12.34").
func FormatCents(cents int64) string {
	sign := ""
	if cents < 0 {
		sign, cents = "-", -cents
	}
	return fmt.Sprintf("%s$%d.%02d", sign, cents/100, cents%100)
}
""",
    "model.go": r"""package evaltask

// Status values: "open" -> "paid"; refunds add "partially_refunded" and "refunded".
type Status string

const (
	StatusOpen              Status = "open"
	StatusPaid              Status = "paid"
	StatusPartiallyRefunded Status = "partially_refunded"
	StatusRefunded          Status = "refunded"
)

type Line struct {
	SKU        string
	Qty        int64
	PriceCents int64
}

func (l Line) Total() int64 { return l.Qty * l.PriceCents }

// Refund is one partial refund (see SPEC.md).
type Refund struct {
	ID          string
	AmountCents int64
	Reason      string
}

type Order struct {
	ID      int64
	Lines   []Line
	Status  Status
	Refunds []Refund
}

func (o *Order) Total() int64 {
	var sum int64
	for _, l := range o.Lines {
		sum += l.Total()
	}
	return sum
}

// RefundedCents is the total refunded so far, in cents.
func (o *Order) RefundedCents() int64 {
	return 0 // TODO: partial refunds (SPEC.md)
}
""",
    "store.go": r"""package evaltask

// OrderStore is in-memory order storage with sequential ids starting at 1.
type OrderStore struct {
	orders map[int64]*Order
	nextID int64
}

func NewOrderStore() *OrderStore {
	return &OrderStore{orders: map[int64]*Order{}, nextID: 1}
}

func (s *OrderStore) Create(lines []Line) *Order {
	o := &Order{ID: s.nextID, Lines: lines, Status: StatusOpen}
	s.nextID++
	s.orders[o.ID] = o
	return o
}

func (s *OrderStore) Get(id int64) (*Order, bool) {
	o, ok := s.orders[id]
	return o, ok
}

func (s *OrderStore) Save(o *Order) { s.orders[o.ID] = o }
""",
    "service.go": r"""package evaltask

import "errors"

type OrderService struct {
	store *OrderStore
}

func NewOrderService(store *OrderStore) *OrderService { return &OrderService{store: store} }

func (s *OrderService) Create(lines []Line) (*Order, error) {
	if len(lines) == 0 {
		return nil, ErrBadLine
	}
	for _, l := range lines {
		if l.Qty <= 0 {
			return nil, ErrBadQty
		}
	}
	return s.store.Create(append([]Line(nil), lines...)), nil
}

func (s *OrderService) Get(id int64) (*Order, error) {
	o, ok := s.store.Get(id)
	if !ok {
		return nil, ErrNotFound
	}
	return o, nil
}

func (s *OrderService) Pay(id int64) (*Order, error) {
	o, err := s.Get(id)
	if err != nil {
		return nil, err
	}
	if o.Status != StatusOpen {
		return nil, ErrNotPayable
	}
	o.Status = StatusPaid
	s.store.Save(o)
	return o, nil
}

// Refund records a partial refund: see SPEC.md.
func (s *OrderService) Refund(id int64, amountCents int64, reason string) (Refund, error) {
	return Refund{}, errors.New("not implemented")
}
""",
    "format.go": r"""package evaltask

import "fmt"

// OrderSummary returns the lines printed by `show <id>`.
func OrderSummary(o *Order) []string {
	out := []string{fmt.Sprintf("order %d %s", o.ID, o.Status)}
	for _, l := range o.Lines {
		out = append(out, fmt.Sprintf("  %d x %s @ %s = %s", l.Qty, l.SKU, FormatCents(l.PriceCents), FormatCents(l.Total())))
	}
	out = append(out, "total "+FormatCents(o.Total()))
	return out
}

// Receipt returns the lines printed by `receipt <id>`.
func Receipt(o *Order) []string {
	out := []string{fmt.Sprintf("RECEIPT #%d", o.ID)}
	for _, l := range o.Lines {
		out = append(out, fmt.Sprintf("%s x%d  %s", l.SKU, l.Qty, FormatCents(l.Total())))
	}
	out = append(out, "TOTAL  "+FormatCents(o.Total()))
	out = append(out, fmt.Sprintf("Status: %s", o.Status))
	return out
}
""",
    "cli.go": r"""package evaltask

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
)

type App struct {
	Service *OrderService
}

func NewApp() *App { return &App{Service: NewOrderService(NewOrderStore())} }

var digitsRe = regexp.MustCompile(`^\d+$`)

func usage() (int, string) { return 2, "error: USAGE\n" }

func ok(lines []string) (int, string) {
	var b strings.Builder
	for _, l := range lines {
		b.WriteString(l + "\n")
	}
	return 0, b.String()
}

// parseID returns -1 (never a valid id) for anything that is not a number.
func parseID(text string) int64 {
	if !digitsRe.MatchString(text) {
		return -1
	}
	id, err := strconv.ParseInt(text, 10, 64)
	if err != nil {
		return -1
	}
	return id
}

// parseLine parses "sku:qty:price", e.g. "widget:2:5.50".
func parseLine(text string) (Line, error) {
	parts := strings.Split(text, ":")
	if len(parts) != 3 || parts[0] == "" {
		return Line{}, ErrBadLine
	}
	if !digitsRe.MatchString(parts[1]) {
		return Line{}, ErrBadQty
	}
	qty, err := strconv.ParseInt(parts[1], 10, 64)
	if err != nil {
		return Line{}, ErrBadQty
	}
	price, err := ParseAmount(parts[2])
	if err != nil {
		return Line{}, err
	}
	return Line{SKU: parts[0], Qty: qty, PriceCents: price}, nil
}

func dispatch(app *App, cmd string, rest []string) (int, string, error) {
	switch cmd {
	case "create":
		if len(rest) == 0 {
			code, out := usage()
			return code, out, nil
		}
		var lines []Line
		for _, t := range rest {
			l, err := parseLine(t)
			if err != nil {
				return 0, "", err
			}
			lines = append(lines, l)
		}
		o, err := app.Service.Create(lines)
		if err != nil {
			return 0, "", err
		}
		code, out := ok([]string{fmt.Sprintf("created order %d", o.ID)})
		return code, out, nil
	case "pay":
		if len(rest) != 1 {
			code, out := usage()
			return code, out, nil
		}
		o, err := app.Service.Pay(parseID(rest[0]))
		if err != nil {
			return 0, "", err
		}
		code, out := ok([]string{fmt.Sprintf("paid order %d %s", o.ID, FormatCents(o.Total()))})
		return code, out, nil
	case "show", "receipt":
		if len(rest) != 1 {
			code, out := usage()
			return code, out, nil
		}
		o, err := app.Service.Get(parseID(rest[0]))
		if err != nil {
			return 0, "", err
		}
		render := OrderSummary
		if cmd == "receipt" {
			render = Receipt
		}
		code, out := ok(render(o))
		return code, out, nil
	}
	code, out := usage()
	return code, out, nil
}

// Run performs one CLI invocation against the app's state and returns the exit
// code and output.
func Run(app *App, args []string) (int, string) {
	if len(args) == 0 {
		return usage()
	}
	code, out, err := dispatch(app, args[0], args[1:])
	if err != nil {
		if c, known := errorCode(err); known {
			return 1, "error: " + c + "\n"
		}
		panic(err)
	}
	return code, out
}
""",
}

GO_VISIBLE = r"""package evaltask

import "testing"

func TestVisibleCreatePayShowThroughCLI(t *testing.T) {
	app := NewApp()
	steps := []struct {
		args []string
		code int
		out  string
	}{
		{[]string{"create", "widget:2:5"}, 0, "created order 1\n"},
		{[]string{"pay", "1"}, 0, "paid order 1 $10.00\n"},
		{[]string{"show", "1"}, 0, "order 1 paid\n  2 x widget @ $5.00 = $10.00\ntotal $10.00\n"},
	}
	for _, s := range steps {
		if code, out := Run(app, s.args); code != s.code || out != s.out {
			t.Fatalf("%v: got (%d, %q), want (%d, %q)", s.args, code, out, s.code, s.out)
		}
	}
}

func TestVisiblePartialRefundThroughService(t *testing.T) {
	svc := NewOrderService(NewOrderStore())
	o, err := svc.Create([]Line{{SKU: "widget", Qty: 2, PriceCents: 500}})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := svc.Pay(o.ID); err != nil {
		t.Fatal(err)
	}
	r, err := svc.Refund(o.ID, 300, "scratched")
	if err != nil || r != (Refund{ID: "r1", AmountCents: 300, Reason: "scratched"}) {
		t.Fatalf("got %+v, %v", r, err)
	}
	o, _ = svc.Get(o.ID)
	if o.Status != StatusPartiallyRefunded || o.RefundedCents() != 300 {
		t.Fatalf("got status %s, refunded %d", o.Status, o.RefundedCents())
	}
}
"""


def go_hidden():
    out = ["""package evaltask

import "testing"

type hiddenStep struct {
	args []string
	code int
	out  string
}

func hiddenRunSteps(t *testing.T, steps []hiddenStep) {
	t.Helper()
	app := NewApp()
	for _, s := range steps {
		if code, out := Run(app, s.args); code != s.code || out != s.out {
			t.Fatalf("%q: got (%d, %q), want (%d, %q)", s.args, code, out, s.code, s.out)
		}
	}
}
"""]
    for title, slug, steps in SCENARIOS:
        name = "".join(w.capitalize() for w in slug.split("_"))
        out.append(f"// {title}\nfunc TestHidden{name}(t *testing.T) {{\n\thiddenRunSteps(t, []hiddenStep{{")
        for args, code, text in steps:
            out.append(f"\t\t{{[]string{{{', '.join(q(a) for a in args)}}}, {code}, {q(text)}}},")
        out.append("\t})\n}\n")
    return "\n".join(out)


GO_REF = {
    "errors.go": GO["errors.go"].replace(
        """	ErrBadLine    = errors.New("BAD_LINE")
	ErrBadQty     = errors.New("BAD_QTY")
	ErrBadAmount  = errors.New("BAD_AMOUNT")
	ErrNotFound   = errors.New("NOT_FOUND")
	ErrNotPayable = errors.New("NOT_PAYABLE")
)""", """	ErrBadLine          = errors.New("BAD_LINE")
	ErrBadQty           = errors.New("BAD_QTY")
	ErrBadAmount        = errors.New("BAD_AMOUNT")
	ErrNotFound         = errors.New("NOT_FOUND")
	ErrNotPayable       = errors.New("NOT_PAYABLE")
	ErrNotRefundable    = errors.New("NOT_REFUNDABLE")
	ErrExceedsRemaining = errors.New("EXCEEDS_REMAINING")
)""").replace(
        "ErrNotFound, ErrNotPayable}", "ErrNotFound, ErrNotPayable,\n\tErrNotRefundable, ErrExceedsRemaining}"),
    "model.go": GO["model.go"].replace(
        "	return 0 // TODO: partial refunds (SPEC.md)\n",
        "	var sum int64\n	for _, r := range o.Refunds {\n		sum += r.AmountCents\n	}\n	return sum\n"),
    "service.go": GO["service.go"].replace('import "errors"\n\n', "import \"fmt\"\n\n").replace(
        """func (s *OrderService) Refund(id int64, amountCents int64, reason string) (Refund, error) {
	return Refund{}, errors.New("not implemented")
}""", """func (s *OrderService) Refund(id int64, amountCents int64, reason string) (Refund, error) {
	o, err := s.Get(id)
	if err != nil {
		return Refund{}, err
	}
	if amountCents <= 0 {
		return Refund{}, ErrBadAmount
	}
	if o.Status != StatusPaid && o.Status != StatusPartiallyRefunded {
		return Refund{}, ErrNotRefundable
	}
	remaining := o.Total() - o.RefundedCents()
	if amountCents > remaining {
		return Refund{}, ErrExceedsRemaining
	}
	r := Refund{ID: fmt.Sprintf("r%d", len(o.Refunds)+1), AmountCents: amountCents, Reason: reason}
	o.Refunds = append(o.Refunds, r)
	if amountCents == remaining {
		o.Status = StatusRefunded
	} else {
		o.Status = StatusPartiallyRefunded
	}
	s.store.Save(o)
	return r, nil
}"""),
    "format.go": GO["format.go"].replace(
        """	out = append(out, "total "+FormatCents(o.Total()))
	return out""", """	out = append(out, "total "+FormatCents(o.Total()))
	for _, r := range o.Refunds {
		out = append(out, fmt.Sprintf("refund %s %s %s", r.ID, FormatCents(-r.AmountCents), r.Reason))
	}
	if len(o.Refunds) > 0 {
		out = append(out, "refunded "+FormatCents(o.RefundedCents()))
	}
	return out""").replace(
        """	out = append(out, "TOTAL  "+FormatCents(o.Total()))
""", """	out = append(out, "TOTAL  "+FormatCents(o.Total()))
	for _, r := range o.Refunds {
		out = append(out, fmt.Sprintf("Refund %s (%s): %s", r.ID, r.Reason, FormatCents(-r.AmountCents)))
	}
	if len(o.Refunds) > 0 {
		out = append(out, "Net paid: "+FormatCents(o.Total()-o.RefundedCents()))
	}
"""),
    "cli.go": GO["cli.go"].replace(
        """	}
	code, out := usage()
	return code, out, nil
}""", """	case "refund":
		if len(rest) < 2 {
			code, out := usage()
			return code, out, nil
		}
		o, err := app.Service.Get(parseID(rest[0]))
		if err != nil {
			return 0, "", err
		}
		cents, err := ParseAmount(rest[1])
		if err != nil {
			return 0, "", err
		}
		reason := strings.Join(rest[2:], " ")
		if reason == "" {
			reason = "no reason"
		}
		r, err := app.Service.Refund(o.ID, cents, reason)
		if err != nil {
			return 0, "", err
		}
		code, out := ok([]string{fmt.Sprintf("refunded %s %s on order %d (remaining %s)",
			r.ID, FormatCents(cents), o.ID, FormatCents(o.Total()-o.RefundedCents()))})
		return code, out, nil
	}
	code, out := usage()
	return code, out, nil
}"""),
}
GO_MUTANT = {"service.go": GO_REF["service.go"].replace(
    "	if amountCents > remaining {", "	if amountCents > o.Total() {")}


def _check_all_replaced(name, ref, base):
    for rel, text in ref.items():
        assert text != base.get(rel), f"{name}: ref for {rel} did not change anything"


for _n, _r, _b in (("js", JS_REF, JS), ("ts", TS_REF, TS), ("rust", RS_REF, RS), ("go", GO_REF, GO)):
    _check_all_replaced(_n, _r, _b)
for _n, _m, _r in (("js", JS_MUTANT, JS_REF), ("ts", TS_MUTANT, TS_REF), ("rust", RS_MUTANT, RS_REF),
                   ("go", GO_MUTANT, GO_REF)):
    for _rel, _text in _m.items():
        assert _text != _r[_rel], f"{_n}: mutant for {_rel} did not change anything"


def spec(lang_note):
    return SPEC.replace("# Partial refunds\n", "# Partial refunds\n\n" + lang_note + "\n", 1)


PROMPT = ("Implement partial refunds as specified in SPEC.md. The feature touches several "
          "layers of the app ({files}). {cmd} must pass, but SPEC.md is the contract: the "
          "feature will be checked end to end through the CLI more thoroughly than the "
          "visible tests. Do not change the tests.")

TASKS = {
    "js": {
        "prompt": PROMPT.format(files="src/model.js, src/service.js, src/format.js, src/cli.js, ...",
                                cmd="npm test"),
        "repo": {**JS, "test/orders.test.js": JS_VISIBLE, "package.json": _js.PKG,
                 "SPEC.md": spec("API: `OrderService#refund(id, amountCents, reason)`, "
                                 "`refundedCents(order)` in src/model.js, CLI `run(app, args)` in src/cli.js.")},
        "hidden": {"orders.hidden.test.js": js_hidden("js")},
        "ref": JS_REF,
        "mutant": JS_MUTANT,
        "check": {**_js.TASKS["1-easy"]["check"], "protected": ["test", "package.json", "SPEC.md"]},
    },
    "ts": {
        "prompt": PROMPT.format(files="src/model.ts, src/service.ts, src/format.ts, src/cli.ts, ...",
                                cmd="npm test (and npm run typecheck)"),
        "repo": {**TS, "test/orders.test.ts": TS_VISIBLE, "package.json": _ts.PKG,
                 "SPEC.md": spec("API: `OrderService#refund(id, amountCents, reason): Refund`, "
                                 "`refundedCents(order)` in src/model.ts, CLI `run(app, args)` in src/cli.ts.")},
        "hidden": {"orders.hidden.test.ts": js_hidden("ts")},
        "ref": TS_REF,
        "mutant": TS_MUTANT,
        "check": {**_ts.CHECK, "protected": ["test", "package.json", "SPEC.md"]},
    },
    "rust": {
        "prompt": PROMPT.format(files="src/errors.rs, src/model.rs, src/service.rs, src/format.rs, src/cli.rs, ...",
                                cmd="cargo test"),
        "repo": {**RS, "tests/visible.rs": RS_VISIBLE, "Cargo.toml": _rust.CARGO_TOML,
                 "Cargo.lock": _rust.CARGO_LOCK, ".gitignore": _rust.GITIGNORE,
                 "SPEC.md": spec("API: `OrderService::refund(&mut self, id, amount_cents, reason) -> "
                                 "Result<Refund, OrderError>`, `Order::refunded_cents()`, CLI `run(&mut app, args)`. "
                                 "Error codes are the `OrderError::code()` strings.")},
        "hidden": {"hidden.rs": rs_hidden()},
        "ref": RS_REF,
        "mutant": RS_MUTANT,
        "check": {**_rust.CHECK, "protected": ["tests/visible.rs", "Cargo.toml", "SPEC.md"]},
    },
    "go": {
        "prompt": PROMPT.format(files="errors.go, model.go, service.go, format.go, cli.go, ...",
                                cmd="go test ./..."),
        "repo": {**GO, "visible_test.go": GO_VISIBLE, "go.mod": _go.GO_MOD,
                 "SPEC.md": spec("API: `(*OrderService).Refund(id, amountCents, reason) (Refund, error)`, "
                                 "`(*Order).RefundedCents()`, CLI `Run(app, args)`. Error codes are the "
                                 "error messages of the sentinel errors in errors.go.")},
        "hidden": {"hidden_test.go": go_hidden()},
        "ref": GO_REF,
        "mutant": GO_MUTANT,
        "check": {**_go.CHECK, "protected": ["visible_test.go", "go.mod", "SPEC.md"]},
    },
}
