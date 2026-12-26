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
