// Unit tests for the harness itself: `node --test e2e/lib.test.mjs`.
// No serve, bridge or browser is started.
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

process.env.E2E_SCRATCH ||= mkdtempSync(join(tmpdir(), 'e2e-lib-'));
const { Local } = await import('./lib.mjs');

function local(auto) {
  const l = new Local({ ws: 'ws://unused' });
  l.sent = [];
  l.send = (obj) => { l.sent.push(obj); return 0; };
  l.auto = auto;
  return l;
}

const call = { id: 'c4', name: 'write', arguments: { path: 'demo-output.txt' } };
const snapshotWith = (pa) => ({
  id: 103, session: 's1', seq: 26, type: 'snapshot', session_id: 's1', last_seq: 26, events: [],
  live: { running: true, ...(pa ? { pending_approval: pa } : {}) },
});

test('an approval that only a snapshot reports (attach raced the run) is answered', () => {
  const l = local(true);
  l.onFrame(snapshotWith({ request_id: 'req-1', call, deadline_ms: 1 }));
  assert.deepEqual(l.sent, [{ type: 'approve', request_id: 'req-1', decision: 'allow_once' }]);
});

test('a snapshot with no pending approval asks nothing', () => {
  const l = local(true);
  l.onFrame(snapshotWith(null));
  assert.deepEqual(l.sent, []);
});

test('an approval seen live and again in a snapshot is answered once', () => {
  const l = local(true);
  l.onFrame({ type: 'approval_requested', session: 's1', request_id: 'req-2', call });
  l.onFrame(snapshotWith({ request_id: 'req-2', call }));
  assert.equal(l.sent.length, 1);
});

test('without auto-approve a snapshot approval is held for the scenario to answer', () => {
  const l = local(false);
  l.onFrame(snapshotWith({ request_id: 'req-3', call }));
  assert.deepEqual(l.sent, []);
  assert.ok(l.pending.has('req-3'));
  l.setAuto(true);
  assert.equal(l.sent.length, 1);
});
