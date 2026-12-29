// User mode on several CPUs in a page: each CPU is a worker, and the program's processes and threads run at once
// (user-api.test.mjs has the whole API on several CPUs, with ARMLESS_TEST_CPUS=4). Build both modules first
// (sh build-wasm.sh, SMP=1 sh build-wasm.sh).
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Prog, I, D, filesystem, forks } from "./prog.mjs";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));
const wasm = path.join(root, "build/armless.wasm"), wasm_smp = path.join(root, "build/armless-smp.wasm");
const missing = ![wasm, wasm_smp].every((f) => fs.existsSync(f)) && "needs both build/armless.wasm and build/armless-smp.wasm";

/** Sleeps 300 ms and exits with 7 */
function nap() {
  return new Prog().timespec(0x200, 300).sys(101, [D(0x200), I(0)]).sys(94, [I(7)]).elf();
}
/** Counts for ever */
function spin() {
  const p = new Prog();
  p.code.push(0x1400_0000);
  return p.elf();
}
const programs = { forks: forks(4, 200_000_000), nap: nap(), spin: spin() };

const machine = (cpus, extra) => new Armless({
  wasm, wasm_smp, cpus, memory_mb: 64, console: false, autostart: false, filesystem: filesystem(programs), ...extra,
});
const stopped = (vm, ms = 30_000) => new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error(`no stop after ${ms} ms: ${JSON.stringify(vm.user_status)}`)), ms);
  vm.on("stop", (s) => { clearTimeout(timer); resolve(s); });
  vm.run();
});
const until = async (what, f) => {
  for (const t0 = performance.now(); !f(); await new Promise((r) => setTimeout(r, 5))) {
    assert.ok(performance.now() - t0 < 10_000, "never: " + what);
  }
};

test("processes run at once, a CPU each", { skip: missing }, async () => {
  const vm = machine(4, { user: { argv: ["/bin/forks"] } });
  try {
    await vm.ready;
    const stop = await stopped(vm);
    assert.deepEqual([stop.reason, stop.code], ["exit", 4]);
    const ran = vm.smp_report().workers.map((w) => w.run_ms);
    assert.ok(ran.filter((ms) => ms > Math.max(...ran) / 4).length >= 2, `one CPU did it all: ${ran} ms`);
  } finally {
    vm.destroy();
  }
  assert.deepEqual(vm.user_status, { state: "exited", code: 4 }, "still said once its workers are gone");
});

test("a program saved on one CPU goes on on four", { skip: missing }, async () => {
  const from = machine(1, { user: { argv: ["/bin/nap"] } });
  let state, user_state;
  try {
    await from.ready;
    from.run();
    await until("asleep", () => from.user_status.state === "idle" && from.user_status.wake_ms >= 0);
    await from.stop();
    [state, user_state] = [await from.save_state(), await from.save_process()];
  } finally {
    from.destroy();
  }
  const to = machine(4, { initial_state: state, user_state });
  try {
    await to.ready;
    const stop = await stopped(to);
    assert.deepEqual([stop.reason, stop.code], ["exit", 7]);
  } finally {
    to.destroy();
  }
});

test("a machine restored with no process runs none, and with one again runs it", { skip: missing }, async () => {
  const vm = machine(2, { user: { argv: ["/bin/nap"] } });
  try {
    await vm.ready;
    vm.run();
    await until("asleep", () => vm.user_status.state === "idle" && vm.user_status.wake_ms >= 0);
    await vm.stop();
    const state = await vm.save_state(), user_state = await vm.save_process();
    await vm.restore_state(state);
    assert.equal(vm.user_status, null);
    await vm.restore_state(state, { user_state });
    const stop = await stopped(vm);
    assert.deepEqual([stop.reason, stop.code], ["exit", 7]);
  } finally {
    vm.destroy();
  }
});

test("after a CPU crashed, calls on the program return: its lock may be held for ever", { skip: missing }, async () => {
  const vm = machine(2, { user: { argv: ["/bin/spin"] } });
  try {
    await vm.ready;
    vm.on("error", () => {});
    vm.run();
    await until("running", () => vm.smp_report().workers.some((w) => w.run_ms > 0));
    vm._worker_message(0, { t: "error", msg: "unreachable" });
    vm.console_input("x");
    vm.console_resize(100, 40);
    vm.user_kill?.(2);
    assert.deepEqual(vm.user_status, { state: "fault" });
    await assert.rejects(vm.save_process(), /crashed/);
  } finally {
    vm.destroy();
  }
});
