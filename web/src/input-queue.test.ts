import { test } from 'node:test';
import assert from 'node:assert/strict';
import { InputQueue, MAX_BATCH, MAX_WHEEL_DELTA, canMergeWheel, type InputEvent, type InputTransport } from './input-queue.ts';

const key = (k: string, event: 'down' | 'up', extra: Partial<InputEvent> = {}): InputEvent =>
  ({ type: 'key', event, key: k, code: `Key${k.toUpperCase()}`, key_code: 65, text: event === 'down' ? k : '', repeat: false, modifiers: 0, ...extra }) as InputEvent;
const wheel = (dy: number, x = 10, y = 10): InputEvent => ({ type: 'wheel', x, y, dx: 0, dy });

function transport(opts: { unsupported?: boolean; failBatch?: boolean } = {}) {
  const log: string[] = [];
  let release: (() => void) | null = null;
  const t: InputTransport & { log: string[]; gate: () => void; hold: boolean } = {
    log,
    hold: true,
    gate: () => { const r = release; release = null; r?.(); },
    async batch(tab, events) {
      if (opts.unsupported) return 'unsupported';
      log.push(`batch:${tab}:` + events.map(e => e.type === 'key' ? `${e.event}${e.key}${e.repeat ? 'R' : ''}${e.modifiers}` : `w${e.dy}`).join(','));
      if (t.hold) await new Promise<void>(r => (release = r));
      if (opts.failBatch) throw new Error('network');
      return 'ok';
    },
    async single(tab, e) {
      log.push(`single:${tab}:` + (e.type === 'key' ? `${e.event}${e.key}` : `w${e.dy}`));
    },
  };
  return t;
}
const tick = () => new Promise(r => setTimeout(r, 0));

test('keys batch in order while one request is in flight, keeping repeat and modifiers', async () => {
  const t = transport();
  const q = new InputQueue(t);
  q.push(1, key('a', 'down'));
  await tick();
  q.push(1, key('a', 'up'));
  q.push(1, key('B', 'down', { modifiers: 8 }));
  q.push(1, key('B', 'down', { modifiers: 8, repeat: true }));
  q.push(1, key('B', 'up', { modifiers: 8 }));
  t.gate(); await tick(); t.gate(); await q.idle();
  assert.deepEqual(t.log, ['batch:1:downa0', 'batch:1:upa0,downB8,downBR8,upB8']);
});

test('waiting wheel ticks merge at the same anchor; keys and other anchors split them', async () => {
  const t = transport();
  const q = new InputQueue(t);
  q.push(1, wheel(1));
  await tick();
  // w1 is in flight and must not absorb anything.
  q.push(1, wheel(10)); q.push(1, wheel(15)); q.push(1, key('x', 'down'));
  q.push(1, wheel(3)); q.push(1, wheel(4, 11, 10));
  t.gate(); await tick(); t.gate(); await q.idle();
  assert.deepEqual(t.log, ['batch:1:w1', 'batch:1:w25,downx0,w3,w4']);
});

test('wheel merge never cancels opposite ticks or exceeds the cap', async () => {
  assert.equal(canMergeWheel({ x: 5, y: 5, dx: 0, dy: 100 }, { x: 5, y: 5, dx: 0, dy: -100 }), false);
  assert.equal(canMergeWheel({ x: 5, y: 5, dx: 30, dy: 0 }, { x: 5, y: 5, dx: 0, dy: 40 }), true);
  assert.equal(canMergeWheel({ x: 5, y: 5, dx: -30, dy: 0 }, { x: 5, y: 5, dx: 10, dy: 0 }), false);
  assert.equal(canMergeWheel({ x: 5, y: 5, dx: 0, dy: MAX_WHEEL_DELTA }, { x: 5, y: 5, dx: 0, dy: 1 }), false);
  const t = transport();
  const q = new InputQueue(t);
  q.push(1, wheel(1));
  await tick();
  q.push(1, wheel(100)); q.push(1, wheel(-100)); q.push(1, wheel(-50));
  q.push(1, wheel(MAX_WHEEL_DELTA)); q.push(1, wheel(MAX_WHEEL_DELTA));
  t.gate(); await tick(); t.gate(); await q.idle();
  assert.deepEqual(t.log, ['batch:1:w1', `batch:1:w100,w-150,w${MAX_WHEEL_DELTA},w${MAX_WHEEL_DELTA}`]);
});

test('handover done is a barrier: typing queued before it is sent first, typing after waits', async () => {
  const t = transport();
  const q = new InputQueue(t);
  q.push(1, key('a', 'down'));
  await tick(); // 'a' down in flight
  q.push(1, key('a', 'up')); q.push(1, key('b', 'down'));
  const done = q.barrier(async () => { t.log.push('handover-done'); });
  q.push(1, key('b', 'up'));
  t.gate(); await tick(); t.gate(); await done; await tick(); t.gate(); await q.idle();
  assert.deepEqual(t.log, ['batch:1:downa0', 'batch:1:upa0,downb0', 'handover-done', 'batch:1:upb0']);
});

test('barriers keep click order and are not merged across', async () => {
  const t = transport(); t.hold = false;
  const q = new InputQueue(t);
  q.push(1, wheel(5));
  const click = q.barrier(async () => { t.log.push('click'); return 7; });
  q.push(1, wheel(5));
  q.push(1, key('k', 'down'));
  assert.equal(await click, 7);
  await q.idle();
  assert.deepEqual(t.log, ['batch:1:w5', 'click', 'batch:1:w5,downk0']);
});

test('older daemon falls back to single events once, in order', async () => {
  const t = transport({ unsupported: true });
  const q = new InputQueue(t);
  q.push(2, key('a', 'down')); q.push(2, key('a', 'up'));
  await q.idle();
  q.push(2, wheel(3));
  await q.idle();
  assert.deepEqual(t.log, ['single:2:downa', 'single:2:upa', 'single:2:w3']);
});

test('a failed batch is never resent', async () => {
  const t = transport({ failBatch: true }); t.hold = false;
  const q = new InputQueue(t);
  q.push(1, key('a', 'down'));
  await q.idle();
  q.push(1, key('a', 'up'));
  await q.idle();
  assert.deepEqual(t.log, ['batch:1:downa0', 'batch:1:upa0']);
});

test('batches are capped and split by tab', async () => {
  const t = transport(); t.hold = false;
  const q = new InputQueue(t);
  const block = q.barrier(() => new Promise<void>(r => setTimeout(r, 5)));
  for (let i = 0; i < MAX_BATCH + 3; i++) q.push(1, key('a', i % 2 ? 'up' : 'down'));
  q.push(2, key('z', 'down'));
  await block; await q.idle();
  assert.equal(t.log.length, 3);
  assert.equal(t.log[0].split(',').length, MAX_BATCH);
  assert.equal(t.log[1].split(',').length, 3);
  assert.ok(t.log[2].startsWith('batch:2:'));
});
