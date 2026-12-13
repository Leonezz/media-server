import assert from 'node:assert/strict';
import test from 'node:test';
import { applyPage, readEventPages } from '../src/core/event-feed.ts';
import { RingSeriesRegistry } from '../src/core/ring-series.ts';

const initial = { generation: 3, eventCursor: null, events: [] };
const first = { runtime_id: 'a', seq: '9007199254740992' };
const second = { runtime_id: 'a', seq: '9007199254740993' };
const bootstrap = { cursor: 'first', events: [first, second], status: 'ok' };

test('commit only a contiguous page in the current view, preserving 64-bit identities', () => {
  const loaded = applyPage(initial, 3, null, bootstrap);
  assert.deepEqual(loaded.events, [second, first]);
  const replay = applyPage(loaded, 3, 'first', { ...bootstrap, cursor: 'next' });
  assert.deepEqual(replay.events, loaded.events);
  assert.equal(applyPage(replay, 2, 'next', bootstrap), replay);
  assert.equal(applyPage(replay, 3, null, bootstrap), replay);
  assert.throws(() => applyPage(replay, 3, 'next', { ...bootstrap, events: [first, { seq: 1 }] }));
  assert.equal(replay.eventCursor, 'next');
});

test('gap and reset replace stale history even if a sequence is reused by another runtime', () => {
  const loaded = applyPage(initial, 3, null, bootstrap);
  for (const status of ['gap', 'reset']) {
    const current = { ...first, runtime_id: 'b' };
    const next = applyPage(loaded, 3, 'first', { cursor: 'new', status, events: [current] });
    assert.deepEqual(next.events, [current]);
    assert.equal(next.eventCursor, 'new');
  }
});

test('SSE applies complete UTF-8 frames across arbitrary chunks, ignoring interrupted frames', async () => {
  const page = { ...bootstrap, cursor: '完整' };
  const bytes = new TextEncoder().encode(': heartbeat\r\n\r\ndata: ' + JSON.stringify(page) + '\r\n\r\ndata: {"cursor":');
  const applied = [];
  await readEventPages(new ReadableStream({
    start(controller) {
      for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
      controller.close();
    },
  }), (batch) => applied.push(batch));
  assert.deepEqual(applied, [page]);
});

test('recreated stream never inherits the time series of a previous instance', () => {
  const registry = new RingSeriesRegistry();
  registry.bindInstance('stream:a', 'old');
  registry.record('stream:a', 1, { rate: 1 });
  registry.bindInstance('stream:a', 'old');
  assert.ok(registry.get('stream:a'));
  registry.bindInstance('stream:a', 'new');
  assert.equal(registry.get('stream:a'), undefined);
});
