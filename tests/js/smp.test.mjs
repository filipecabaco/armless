// Several CPUs through armless.js, on bare-metal guests made here as machine code.
//
//   node --test 'tests/js/*.test.mjs'
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));
const wasm_smp = path.join(root, "build/armless-smp.wasm");

// Another thread may have grown the memory a moment ago: `buffer` is the old one until this thread asks
test("what lies where another CPU has just grown the memory is read, not out of bounds", () => {
  const now = new Uint8Array(1 << 17);
  now.set([1, 2, 3], 70000);
  let buffer = new ArrayBuffer(1 << 16);
  const memory = { get buffer() { return buffer; }, grow(n) { assert.equal(n, 0); buffer = now.buffer; } };
  const read = Armless.prototype._read_buf.call({ memory, exports: { armless_buf: () => 70000 } }, 3);
  assert.deepEqual([...read], [1, 2, 3]);
});

// CPU 0 turns CPU 1 on (PSCI CPU_ON) at the last instruction, a hlt, and waits
const BASE = 0x200000;
const HLT_ON_CPU_1 = new Uint32Array([
  0xd2800060, 0xf2b88000, // x0 = 0xc4000003, CPU_ON
  0xd2800021, // x1 = 1, the CPU
  0xd2a00402, 0x91009042, // x2 = BASE + 0x24, where it starts
  0xd2800003, 0xd4000002, // x3 = 0; hvc #0
  0xd503207f, 0x17ffffff, // wfi, forever
  0xd4400020, // hlt #1
]);

test("stop says where the CPU that stopped was", { skip: !fs.existsSync(wasm_smp) && "no build/armless-smp.wasm" }, async () => {
  const vm = new Armless({
    wasm_smp, memory_mb: 64, cpus: 2, console: false,
    boot: { raw: new Uint8Array(HLT_ON_CPU_1.buffer), addr: BASE },
  });
  const stop = await new Promise((resolve, reject) => {
    vm.on("stop", resolve);
    vm.ready.catch(reject);
  });
  vm.destroy();
  assert.equal(stop.reason, "halt");
  assert.equal(stop.pc.toString(16), (BASE + 0x24).toString(16));
});

// Both CPUs, 200,000 times each: take a lock (x19), add one to a count beside it with plain loads and stores, release
// it; then a store-exclusive after a store of its own to the same place, which must fail, and one after a store
// elsewhere, which must not. In the end CPU 0 checks the count: hlt #1 at 0xc0, or #2 at 0xc4 where anything is wrong
const LOCKS = new Uint32Array([
  0xd2a00433, // mov x19, #0x210000
  0xd53800b4, // mrs x20, MPIDR_EL1
  0x92401e94, // and x20, x20, #0xff
  0xb50000f4, // cbnz x20, 0x28 <work>
  0xd2800060, // mov x0, #0x3
  0xf2b88000, // movk x0, #0xc400, lsl #16
  0xd2800021, // mov x1, #0x1
  0xd2a00402, // mov x2, #0x200000
  0xd2800003, // mov x3, #0x0
  0xd4000002, // hvc #0
  0xd281a815, // mov x21, #0xd40
  0xf2a00075, // movk x21, #0x3, lsl #16
  0x52800025, // mov w5, #0x1
  0x885ffe66, // ldaxr w6, [x19]
  0x35ffffe6, // cbnz w6, 0x34 <take>
  0x88077e65, // stxr w7, w5, [x19]
  0x35ffffa7, // cbnz w7, 0x34 <take>
  0xf9402268, // ldr x8, [x19, #0x40]
  0x91000508, // add x8, x8, #0x1
  0xf9002268, // str x8, [x19, #0x40]
  0x889ffe7f, // stlr wzr, [x19]
  0x91020269, // add x9, x19, #0x80
  0x8b141929, // add x9, x9, x20, lsl #6
  0xc85f7d2a, // ldxr x10, [x9]
  0x9100054b, // add x11, x10, #0x1
  0xf900012b, // str x11, [x9]
  0xc80c7d2a, // stxr w12, x10, [x9]
  0x340002cc, // cbz w12, 0xc4 <bad>
  0xc85f7d2a, // ldxr x10, [x9]
  0xf900812a, // str x10, [x9, #0x100]
  0xc80c7d2a, // stxr w12, x10, [x9]
  0x3500024c, // cbnz w12, 0xc4 <bad>
  0xf10006b5, // subs x21, x21, #0x1
  0x54fffd61, // b.ne 0x30 <again>
  0x91080269, // add x9, x19, #0x200
  0xc85f7d2a, // ldxr x10, [x9]
  0x9100054a, // add x10, x10, #0x1
  0xc80c7d2a, // stxr w12, x10, [x9]
  0x35ffffac, // cbnz w12, 0x8c <one>
  0xb5000174, // cbnz x20, 0xc8 <sleep>
  0xc8dffd2a, // ldar x10, [x9]
  0xf100095f, // cmp x10, #0x2
  0x54ffffc1, // b.ne 0xa0 <both>
  0xf9402268, // ldr x8, [x19, #0x40]
  0xd2835015, // mov x21, #0x1a80
  0xf2a000d5, // movk x21, #0x6, lsl #16
  0xeb15011f, // cmp x8, x21
  0x54000041, // b.ne 0xc4 <bad>
  0xd4400020, // hlt #0x1
  0xd4400040, // hlt #0x2
  0xd503207f, // wfi
  0x17ffffff, // b 0xc8 <sleep>
]);

test("a lock keeps two CPUs apart, and stores between exclusives count, with jit_smp_stores and without", { skip: !fs.existsSync(wasm_smp) && "no build/armless-smp.wasm" }, async () => {
  for (const o of [{}, { jit_smp_stores: false }, { long_runs: false }, { jit_compact: false }, { jit: false }]) {
    const vm = new Armless({
      wasm_smp, memory_mb: 64, cpus: 2, console: false, jit_threshold: 16, boot: { raw: new Uint8Array(LOCKS.buffer), addr: BASE }, ...o,
    });
    const stop = await new Promise((resolve, reject) => {
      vm.on("stop", resolve);
      vm.ready.catch(reject);
    });
    vm.destroy();
    assert.deepEqual([stop.reason, stop.pc.toString(16)], ["halt", (BASE + 0xc0).toString(16)], JSON.stringify(o));
  }
});

// Each CPU on a page of its own: a loop that ends, then one that doesn't. The first is over when the snapshot is made
const LOOPS = new Uint32Array(0x3000 / 4);
LOOPS.set([
  0xd2800060, 0xf2b88000, // x0 = 0xc4000003, CPU_ON
  0xd2800021, // x1 = 1, the CPU
  0xd2a00402, 0x91400842, // x2 = BASE + 0x2000, where it starts
  0xd2800003, 0xd4000002, // x3 = 0; hvc #0
  0x140003f9, // b 0x1000
]);
for (const page of [0x1000, 0x2000]) {
  LOOPS.set([
    0xd2a00041, // mov x1, #0x20000
    0xf1000421, // subs x1, x1, #1
    0x54ffffe1, // b.ne 0x4
    0x91000442, // add x2, x2, #1
    0x17ffffff, // b 0xc
  ], page / 4);
}

test("every CPU compiles the JIT profile of an earlier run, which several CPUs have too", { skip: !fs.existsSync(wasm_smp) && "no build/armless-smp.wasm" }, async () => {
  const options = { wasm_smp, memory_mb: 64, cpus: 2, console: false };
  // What the CPUs compiled and ran, once it is as long as `length` (or a second has gone by)
  const profile_of = async (vm, length = Infinity) => {
    let p;
    for (const end = performance.now() + 1000; performance.now() < end;) {
      p = (await vm.jit_profile()).slice();
      if (p.length >= length) break;
      await new Promise((r) => setTimeout(r, 20));
    }
    return p;
  };
  const first = new Armless({ ...options, boot: { raw: new Uint8Array(LOOPS.buffer), addr: BASE } });
  await first.ready;
  const jit_profile = await profile_of(first);
  const extender = await first.extender("loops");
  const initial_state = await first.save_state();
  first.destroy();
  assert.equal(new TextDecoder().decode(extender.subarray(0, 8)), "ARMEXT01");

  const run = async (o, length) => {
    const vm = new Armless({ ...options, initial_state, ...o });
    await vm.ready;
    const p = await profile_of(vm, length);
    vm.destroy();
    return p;
  };
  const [cold, warm] = [await run({}), await run({ jit_profile }, jit_profile.length)];
  assert.ok(cold.length < jit_profile.length, "the first loops don't run again");
  assert.deepEqual(warm, jit_profile);
});
