// armless-gpu.js's sessions on a stand-in device: what a connection holds, and gives back.
import { test } from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { _internal: { Session, Enc, Op, budget } } = require(path.join(root, "js/armless-gpu.js"));

function stand_in() {
  const dev = {
    destroyed: false, limits: {}, features: new Set(), lost: new Promise(() => {}), addEventListener() {},
    pushErrorScope() {}, popErrorScope: async () => null, destroy() { dev.destroyed = true; },
    createBuffer: (d) => ({ size: d.size, destroy() {} }), queue: { submit() {}, writeBuffer() {} },
  };
  const adapter = Promise.resolve({ limits: {}, features: new Set(), requestDevice: async () => dev });
  return { dev, adapter };
}
const conn = () => ({ write() {}, abort() {}, close() {} });
const op = (o) => new Enc().u8(o);
const tick = () => new Promise((r) => setTimeout(r, 10));

test("a connection closed while its device opens holds nothing", async () => {
  const { dev, adapter } = stand_in();
  const b = budget({ max_memory: 1 << 20 });
  const s = new Session(conn(), adapter, { budget: b });
  s.data(op(Op.CreateBuffer).u32(1).u64(1 << 20).u32(0x80).frame());
  s.close();
  await tick();
  assert.deepEqual([b.memory, b.objects, dev.destroyed], [0, 0, true]);
});

test("long frames still coming are bounded across a guest's connections", async () => {
  const b = budget({ max_pending: 3 << 20 });
  const taken = [0, 0];
  const sessions = [0, 1].map((i) => new Session(conn(), stand_in().adapter, { budget: b, consume: (n) => { taken[i] += n; } }));
  const frame = op(Op.WriteBuffer).u32(1).u64(0).bytes(new Uint8Array(2 << 20)).frame();
  sessions[0].data(frame.subarray(0, 1000));
  sessions[1].data(frame.subarray(0, 1000));
  assert.deepEqual(taken, [1000, 0], "the second waits for room");
  sessions[0].data(frame.subarray(1000));
  await tick();
  assert.deepEqual(taken, [frame.length, 1000], "and has it once the first's frame has run");
  sessions[1].close();
  sessions[0].close();
  assert.deepEqual([b.pending, b.waiting.size], [0, 0]);
});

test("in Firefox, which looks for finished work when more is submitted, empty submissions follow until it is done", async () => {
  for (const nudge of [true, false]) {
    const { dev, adapter } = stand_in();
    let empty = 0, finish, replies = 0;
    dev.queue.submit = (list) => { empty += list.length === 0; };
    dev.queue.onSubmittedWorkDone = () => new Promise((r) => { finish = r; });
    const s = new Session({ ...conn(), write() { replies++; } }, adapter, { budget: budget({}), nudge });
    s.data(op(Op.Finish).frame());
    await new Promise((r) => setTimeout(r, 50));
    assert.equal(empty > 1, nudge);
    finish();
    await tick();
    const then = empty;
    await new Promise((r) => setTimeout(r, 30));
    assert.deepEqual([empty, replies], [then, 1], "and none after");
    s.close();
  }
});
