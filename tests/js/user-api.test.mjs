// The user-mode API of armless.js (`user` and its options, `user_state`, `user_asleep_ms`,
// restore_state), driving build/armless.wasm the way a page does. Self-contained: the programs
// are machine code made here (prog.mjs) and the filesystem is in memory, so it needs no
// network, toolchain or snowglobe site. Build the module first (sh build-wasm.sh), then:
//
//   node --test 'tests/js/*.test.mjs'
//
// (tests/js/user.mjs is the same API against a real program: a snowglobe site, run by hand.)
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Prog, I, D, W, X, DATA, filesystem } from "./prog.mjs";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));
const wasm = path.join(root, "build/armless.wasm"), wasm_smp = path.join(root, "build/armless-smp.wasm");
/** ARMLESS_TEST_CPUS=4: the same on several CPUs, a worker each */
const cpus = Number(process.env.ARMLESS_TEST_CPUS || 1);
if (!fs.existsSync(cpus > 1 ? wasm_smp : wasm)) throw new Error("build/ has no wasm for these tests: sh build-wasm.sh, with SMP=1 for several CPUs");

const AT_FDCWD = 0xffff_ff9c;
const TCGETS = 0x5401;
const WNOHANG = 1;
const ENOTTY = 25;
const ECHILD = 10;
const CLOCK_REALTIME = 0;
const CLOCK_MONOTONIC = 1;
/** How often the wall clock program reads it, all within a few milliseconds */
const READINGS = 50;
/** How long the clock program sleeps between its two readings of the monotonic clock */
const NAP_MS = 1000;

// ------------------------------------------------------------------ the programs

/**
 * Writes its argv and env from its initial stack, each item with its NUL, the two lists apart by
 * "|": a loop over each NULL-terminated array of pointers, a write(1) of each string
 */
function args_prog() {
  const p = new Prog();
  p.put(0x240, "|");
  p.code.push(0x910003f3, 0x91002273); // mov x19, sp; add x19, x19, #8: argv[0]'s slot
  for (const list of ["argv", "env"]) {
    const next = p.code.length;
    p.code.push(0xf8408661); // ldr x1, [x19], #8
    const end = p.code.length;
    p.code.push(0); // cbz x1, past this list, once it is known
    p.li(2, 0);
    p.code.push(0x38626823, 0x91000442, 0x35ffffc3); // ldrb w3, [x1, x2]; add x2, x2, #1; cbnz w3, back 2
    p.li(0, 1);
    p.sys(64); // write(1, x1, x2): the string and its NUL
    p.code.push((0x14000000 | ((next - p.code.length) & 0x3ffffff)) >>> 0); // b next
    p.code[end] = (0xb4000000 | ((p.code.length - end) << 5) | 1) >>> 0;
    if (list === "argv") p.sys(64, [I(1), D(0x240), I(1)]);
  }
  return p.elf();
}

/** Writes uname's nodename: the 65 bytes of its field */
function uname_prog() {
  return new Prog().sys(160, [D(0x400)]).sys(64, [I(1), D(0x400 + 65), I(65)]).elf();
}

/** Exits with what TCGETS on stdout gives: 0 for a terminal, ENOTTY's code without one */
function tty_prog() {
  return new Prog().sys(29, [I(1), I(TCGETS), D(0x300)]).exit_x0().elf();
}

/**
 * The program (pid 1000) forks A (1001), which forks B (1002) and ends at once; B sleeps 100 ms
 * and ends, an orphan. The program waits for A, then for the end of file of a pipe whose write
 * end B held (B has ended), and exits with what wait4(-1, WNOHANG) gives: B's pid when B is its
 * zombie, ECHILD when it reaps orphans.
 */
function orphans_prog() {
  const p = new Prog();
  p.timespec(0x200, 100);
  p.sys(59, [D(0x100), I(0)]); // pipe2: read end at 0x100, write end at 0x104
  const a = p.fork();
  const b = p.fork();
  p.sys(101, [D(0x200), I(0)]);
  p.parent(b);
  p.parent(a);
  p.sys(260, [I(-1), D(0x280), I(0), I(0)]);
  p.sys(57, [W(0x104)]);
  p.sys(63, [W(0x100), D(0x300), I(1)]);
  p.sys(260, [I(-1), D(0x280), I(WNOHANG), I(0)]).exit_x0();
  return p.elf();
}

/** Reads the monotonic clock, sleeps NAP_MS, reads it again and writes both timespecs (32 bytes) */
function clock_prog() {
  const p = new Prog();
  p.timespec(0x220, NAP_MS);
  p.sys(113, [I(CLOCK_MONOTONIC), D(0x200)]);
  p.sys(101, [D(0x220), I(0)]);
  p.sys(113, [I(CLOCK_MONOTONIC), D(0x210)]);
  p.sys(64, [I(1), D(0x200), I(32)]);
  return p.elf();
}

/** Reads the wall clock READINGS times in a row and writes the timespecs (16 bytes each) */
function wall_prog() {
  const p = new Prog();
  for (let i = 0; i < READINGS; i++) p.sys(113, [I(CLOCK_REALTIME), D(0x400 + 16 * i)]);
  return p.sys(64, [I(1), D(0x400), I(16 * READINGS)]).elf();
}

/** Sleeps NAP_MS, then draws 16 bytes with getrandom and writes them */
function random_prog() {
  const p = new Prog();
  p.timespec(0x220, NAP_MS);
  p.sys(101, [D(0x220), I(0)]);
  p.sys(278, [D(0x300), I(16), I(0)]);
  p.sys(64, [I(1), D(0x300), I(16)]);
  return p.elf();
}

/** Writes "out\n" to stdout and "err\n" to stderr, and exits with status 3 */
function printer_prog() {
  const p = new Prog().put(0x200, "out\nerr\n");
  p.sys(64, [I(1), D(0x200), I(4)]).sys(64, [I(2), D(0x204), I(4)]);
  return p.sys(94, [I(3)]).elf();
}

/** Reads its stdin, writes what it got, reads again (end of file: 0) and writes "EOF\n" */
function stdin_prog() {
  const p = new Prog().put(0x200, "EOF\n");
  p.sys(63, [I(0), D(0x300), I(64)]).save(0x280);
  p.sys(64, [I(1), D(0x300), X(0x280)]);
  p.sys(63, [I(0), D(0x300), I(64)]).expect(0);
  return p.sys(64, [I(1), D(0x200), I(4)]).elf();
}

/** Sleeps 60 s; its child sleeps 400 ms and writes "child\n" (a child that outlived a kill) */
function sleeper_prog() {
  const p = new Prog().put(0x200, "child\n").timespec(0x220, 400).timespec(0x240, 60000);
  const child = p.fork();
  p.sys(101, [D(0x220), I(0)]).sys(64, [I(1), D(0x200), I(6)]);
  p.parent(child);
  return p.sys(101, [D(0x240), I(0)]).elf();
}

/** Never ends, never waits: a branch to itself */
function spin_prog() {
  const p = new Prog();
  p.code.push(0x1400_0000);
  return p.elf();
}

/** Sleeps a minute: a program for a machine to run its jobs beside */
function idle_prog() {
  return new Prog().timespec(0x200, 60000).sys(101, [D(0x200), I(0)]).elf();
}

const programs = {
  printer: printer_prog(),
  stdin: stdin_prog(),
  sleeper: sleeper_prog(),
  spin: spin_prog(),
  idle: idle_prog(),
  args: args_prog(),
  uname: uname_prog(),
  tty: tty_prog(),
  orphans: orphans_prog(),
  clock: clock_prog(),
  random: random_prog(),
  wall: wall_prog(),
  // Not an executable: its exec fails once its blob has come
  junk: new TextEncoder().encode("not an ELF\n"),
};

// ------------------------------------------------------------------ helpers

const decode = (b) => new TextDecoder().decode(b);

/** A machine for these programs; `user` (or `user_state`...) among `extra`. Not running yet. */
function machine(extra) {
  return new Armless({ wasm, wasm_smp, cpus, memory_mb: 64, autostart: false, filesystem: filesystem(programs), ...extra });
}

/** Everything `vm` writes until it stops; runs it. Resolves to {stop, out} (out: bytes). */
function run_to_stop(vm, ms = 15000) {
  const chunks = [];
  const on = (b) => chunks.push(b.slice());
  vm.on("console", on);
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no stop after ${ms} ms; got ${JSON.stringify(decode(join(chunks)))}`)), ms);
    vm.on("stop", (stop) => {
      clearTimeout(timer);
      vm.off("console", on);
      resolve({ stop, out: join(chunks) });
    });
    vm.run();
  });
}

function join(chunks) {
  const out = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
  let at = 0;
  for (const c of chunks) { out.set(c, at); at += c.length; }
  return out;
}

/** Runs `user` (the options of armless.js's `user`) to its end: {code, out} */
async function exec(user, extra = {}) {
  const vm = machine({ user, ...extra });
  try {
    await vm.ready;
    const { stop, out } = await run_to_stop(vm);
    assert.equal(stop.reason, "exit", JSON.stringify(stop));
    return { code: stop.code, out };
  } finally {
    vm.destroy();
  }
}

/** The second exec of a machine whose first one threw (the public API execs once a machine) */
async function exec_again(vm, user) {
  await vm._user_exec(user);
  const { stop, out } = await run_to_stop(vm);
  assert.equal(stop.reason, "exit", JSON.stringify(stop));
  return { code: stop.code, out };
}

const nodename = (out) => decode(out).replace(/\0+$/, "");

/**
 * WebAssembly.instantiate, for the machines made in `fn`, gives an instance whose exports are a
 * copy edited by `edit(exports, memory)`: a build without an export, or one that behaves otherwise.
 */
async function with_exports(edit, fn) {
  const instantiate = WebAssembly.instantiate;
  WebAssembly.instantiate = async (...args) => {
    const instance = await instantiate.apply(WebAssembly, args);
    const exports = { ...instance.exports };
    edit(exports, instance.exports.memory ?? args[1].env.memory);
    return { exports };
  };
  try {
    return await fn();
  } finally {
    WebAssembly.instantiate = instantiate;
  }
}

/**
 * The clock program (or `program`), saved while it sleeps: {state, process}, the machine's and
 * the process's, and the filesystem it ran from.
 */
async function saved_while_sleeping(program = "/bin/clock") {
  const vm = machine({ user: { argv: [program], plain_std: true } });
  try {
    await vm.ready;
    vm.on("stop", (s) => assert.fail("stopped before it was saved: " + JSON.stringify(s)));
    vm.run();
    const begun = performance.now();
    for (;;) {
      const s = vm.user_status;
      if (s.state === "idle" && !s.waiting_on_blobs && s.wake_ms >= 0) break;
      assert.ok(performance.now() - begun < 5000, "not asleep: " + JSON.stringify(s));
      await new Promise((r) => setTimeout(r, 5));
    }
    await vm.stop();
    return { state: await vm.save_state(), process: await vm.save_process() };
  } finally {
    vm.destroy();
  }
}

/** The milliseconds between the clock program's two readings, from what it wrote */
function nap_of(out) {
  assert.equal(out.length, 32, "two timespecs");
  const v = new DataView(out.buffer, out.byteOffset, out.byteLength);
  const ms = (at) => Number(v.getBigUint64(at, true)) * 1e3 + Number(v.getBigUint64(at + 8, true)) / 1e6;
  return ms(16) - ms(0);
}

// ------------------------------------------------------------------ argv and env

test("argv and env reach the program, empty items kept", async () => {
  const { code, out } = await exec({ argv: ["/bin/args", "", "x", ""], env: ["A=1", "", "B=2"] });
  assert.equal(code, 0);
  assert.equal(decode(out), "/bin/args\0\0x\0\0|A=1\0\0B=2\0");
});

test("a NUL in an argument or a variable is refused, not split", async () => {
  for (const user of [{ argv: ["/bin/args", "a\0b"] }, { argv: ["/bin/args"], env: ["A=1\0B=2"] }]) {
    const vm = machine({ user });
    await assert.rejects(vm.ready, { message: "armless: user mode: a NUL in an argument or variable" });
    vm.destroy();
  }
});

// ------------------------------------------------------------------ plain_std and hostname

test("plain_std: stdout is no terminal; without it, it is one", async () => {
  assert.equal((await exec({ argv: ["/bin/tty"] })).code, 0);
  assert.equal((await exec({ argv: ["/bin/tty"], plain_std: true })).code, -ENOTTY);
});

test("hostname: what uname says, UTF-8, up to 64 bytes; armless by default", async () => {
  assert.equal(nodename((await exec({ argv: ["/bin/uname"] })).out), "armless");
  // plain_std: the field's bytes as they are
  for (const name of ["pod-7a", "pod-ü-ñ", "h".repeat(64)]) {
    assert.equal(nodename((await exec({ argv: ["/bin/uname"], hostname: name, plain_std: true })).out), name);
  }
});

test("hostname: one longer than 64 bytes is refused", async () => {
  // 33 characters, 66 bytes: the limit is in bytes
  for (const [name, bytes] of [["x".repeat(65), 65], ["é".repeat(33), 66]]) {
    const vm = machine({ user: { argv: ["/bin/uname"], hostname: name } });
    await assert.rejects(vm.ready, { message: `armless: user mode: hostname: ${bytes} bytes is longer than 64` });
    vm.destroy();
  }
});

test("hostname: written into the memory as it is after the call, which may have grown it", async () => {
  // A module that grows its memory in armless_user_hostname: the buffer from before is detached
  const { out } = await with_exports((e, memory) => {
    const hostname = e.armless_user_hostname;
    e.armless_user_hostname = (len) => {
      const at = hostname(len);
      memory.grow(1);
      return at;
    };
  }, () => exec({ argv: ["/bin/uname"], hostname: "grown", plain_std: true }));
  assert.equal(nodename(out), "grown");
});

test("exec options go back to the defaults after an exec that threw", async () => {
  // plain_std is set before the hostname is refused
  let vm = machine({ user: { argv: ["/bin/tty"], plain_std: true, hostname: "x".repeat(65) } });
  await assert.rejects(vm.ready, /longer than 64/);
  assert.equal((await exec_again(vm, { argv: ["/bin/tty"] })).code, 0, "stdout a terminal again");
  vm.destroy();

  // Both set while the executable is fetched, which then fails
  vm = machine({ user: { argv: ["/bin/junk"], plain_std: true, hostname: "pod-7a" } });
  await assert.rejects(vm.ready, /armless: user mode: \/bin\/junk/);
  assert.equal((await exec_again(vm, { argv: ["/bin/tty"] })).code, 0, "stdout a terminal again");
  vm.destroy();
  vm = machine({ user: { argv: ["/bin/junk"], plain_std: true, hostname: "pod-7a" } });
  await assert.rejects(vm.ready, /armless: user mode: \/bin\/junk/);
  assert.equal(nodename((await exec_again(vm, { argv: ["/bin/uname"] })).out), "armless");
  vm.destroy();
});

test("plain_std or hostname on a build without exec options is an error", async () => {
  for (const [missing, user] of [
    ["armless_user_plain_std", { argv: ["/bin/tty"], plain_std: true }],
    ["armless_user_hostname", { argv: ["/bin/uname"], hostname: "pod-7a" }],
  ]) {
    await with_exports((e) => delete e[missing], async () => {
      const vm = machine({ user });
      await assert.rejects(vm.ready, { message: "armless: this build has no exec options" });
      vm.destroy();
    });
  }
  // Without the options, such a build runs programs
  await with_exports((e) => { delete e.armless_user_plain_std; delete e.armless_user_hostname; }, async () => {
    assert.equal((await exec({ argv: ["/bin/tty"] })).code, 0);
  });
});

// ------------------------------------------------------------------ reap_orphans

test("reap_orphans: an orphan that ended is gone, not left a zombie of the first process", async () => {
  assert.equal((await exec({ argv: ["/bin/orphans"], reap_orphans: true })).code, -ECHILD);
  // Without it, the orphan (pid 1002) waits as a zombie of the first process
  assert.equal((await exec({ argv: ["/bin/orphans"] })).code, 1002);
});

test("reap_orphans on a build that cannot is an error", async () => {
  await with_exports((e) => delete e.armless_user_reap_orphans, async () => {
    const vm = machine({ user: { argv: ["/bin/orphans"], reap_orphans: true } });
    await assert.rejects(vm.ready, { message: "armless: this build cannot reap orphans" });
    vm.destroy();
    // Not asked for: it runs
    assert.equal((await exec({ argv: ["/bin/orphans"] })).code, 1002);
  });
});

// ------------------------------------------------------------------ user_asleep_ms

test("user_asleep_ms on boot: the restored process's clocks go on by it, its sleep is over", async () => {
  const { state, process } = await saved_while_sleeping();
  const vm = machine({ initial_state: state, user_state: process, user_asleep_ms: 60_000 });
  try {
    await vm.ready;
    const t = performance.now();
    const { stop, out } = await run_to_stop(vm);
    assert.deepEqual(stop.reason, "exit");
    const nap = nap_of(out);
    assert.ok(nap >= 60_000 && nap < 60_000 + NAP_MS + 5000, `slept ${nap} ms`);
    assert.ok(performance.now() - t < NAP_MS, "its sleep was due at once");
  } finally {
    vm.destroy();
  }
});

test("user_asleep_ms on restore_state, once: a restore without it resumes where it stopped", async () => {
  const { state, process } = await saved_while_sleeping();
  // Through restore_state
  let vm = machine({ initial_state: state, user_state: process });
  try {
    await vm.ready;
    await vm.restore_state(state, { user_state: process, user_asleep_ms: 3_600_000 });
    const nap = nap_of((await run_to_stop(vm)).out);
    assert.ok(nap >= 3_600_000 && nap < 3_600_000 + NAP_MS + 5000, `slept ${nap} ms`);
  } finally {
    vm.destroy();
  }
  // The boot's user_asleep_ms was for its own restore: the next one, without, is 0 and the sleep
  // runs its course
  vm = machine({ initial_state: state, user_state: process, user_asleep_ms: 60_000 });
  try {
    await vm.ready;
    await vm.restore_state(state, { user_state: process });
    const nap = nap_of((await run_to_stop(vm)).out);
    assert.ok(nap >= NAP_MS && nap < 60_000, `slept ${nap} ms`);
  } finally {
    vm.destroy();
  }
});

test("armless_user_asleep_ms is called before each restore of a process", async () => {
  const { state, process } = await saved_while_sleeping();
  const calls = [];
  await with_exports((e) => {
    const asleep = e.armless_user_asleep_ms, restore = e.armless_user_restore;
    e.armless_user_asleep_ms = (ms) => { calls.push(["asleep", ms]); return asleep(ms); };
    e.armless_user_restore = (p, n) => { calls.push(["restore"]); return restore(p, n); };
  }, async () => {
    const vm = machine({ initial_state: state, user_state: process, user_asleep_ms: 1500 });
    await vm.ready;
    await vm.restore_state(state, { user_state: process });
    await vm.restore_state(state, { user_state: process, user_asleep_ms: 42 });
    vm.destroy();
  });
  assert.deepEqual(calls, [["asleep", 1500], ["restore"], ["asleep", 0], ["restore"], ["asleep", 42], ["restore"]]);
});

// ------------------------------------------------------------------ randomness

test("every restore is seeded afresh, after the state is in", async () => {
  const { state, process } = await saved_while_sleeping("/bin/random");
  const calls = [];
  await with_exports((e, memory) => {
    const finish = e.armless_state_finish, seed = e.armless_seed;
    e.armless_state_finish = (...a) => { calls.push(["restore"]); return finish(...a); };
    e.armless_seed = (p, n) => {
      calls.push(["seed", Buffer.from(new Uint8Array(memory.buffer, p, n)).toString("hex")]);
      return seed(p, n);
    };
  }, async () => {
    const vm = machine({ initial_state: state, user_state: process });
    await vm.ready;
    await vm.restore_state(state, { user_state: process });
    await vm.restore_state(state, { user_state: process });
    vm.destroy();
  });
  assert.deepEqual(calls.map((c) => c[0]), ["restore", "seed", "restore", "seed", "restore", "seed"]);
  const seeds = calls.filter((c) => c[0] === "seed").map((c) => c[1]);
  assert.equal(new Set(seeds).size, 3, "a new seed each time: " + seeds);
  assert.ok(seeds.every((s) => s.length === 64), "32 bytes each");
});

test("the wall clock moves on between two readings, as names made from it need (mkstemp)", async () => {
  // (A terminal would write a newline among these bytes as two)
  const { out } = await exec({ argv: ["/bin/wall"], plain_std: true });
  const words = new BigUint64Array(out.slice().buffer);
  const at = Array.from({ length: READINGS }, (_, i) => words[2 * i] * 1_000_000_000n + words[2 * i + 1]);
  for (let i = 1; i < READINGS; i++) assert.ok(at[i] > at[i - 1], `reading ${i}: ${at[i]} after ${at[i - 1]}`);
  assert.ok(Math.abs(Number(at[0] / 1_000_000n) - Date.now()) < 60_000, "it is the time it is");
});

test("copies of one saved process draw their own random bytes", async () => {
  const { state, process } = await saved_while_sleeping("/bin/random");
  const draws = [];
  for (let i = 0; i < 2; i++) {
    const vm = machine({ initial_state: state, user_state: process, user_asleep_ms: 60_000 });
    try {
      await vm.ready;
      const { stop, out } = await run_to_stop(vm);
      assert.equal(stop.reason, "exit", JSON.stringify(stop));
      assert.equal(out.length, 16);
      draws.push(Buffer.from(out).toString("hex"));
    } finally {
      vm.destroy();
    }
  }
  assert.notEqual(draws[0], draws[1]);
});

// ------------------------------------------------------------------ spawn

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** A machine with a program that stays, running, to spawn beside */
async function host_machine() {
  const vm = machine({ user: { argv: ["/bin/idle"], plain_std: true } });
  await vm.ready;
  vm.on("stop", (s) => assert.fail("the main program stopped: " + JSON.stringify(s)));
  vm.run();
  return vm;
}

/** Polls `job` until it has ended: {out, err, exit} (the bytes it printed, as text) */
async function finish(job, ms = 8000) {
  let out = "", err = "";
  const begun = performance.now();
  for (;;) {
    const r = job.poll();
    out += decode(r.stdout);
    err += decode(r.stderr);
    if (r.exit !== null) return { out, err, exit: r.exit };
    assert.ok(performance.now() - begun < ms, `still running: ${JSON.stringify({ out, err })}`);
    await sleep(5);
  }
}

test("spawn: stdout, stderr and the exit status come back", async () => {
  const vm = await host_machine();
  try {
    const job = await vm.spawn({ argv: ["/bin/printer"] });
    assert.equal(typeof job.pid, "number");
    assert.deepEqual(await finish(job), { out: "out\n", err: "err\n", exit: 3 });
    job.release();
  } finally {
    vm.destroy();
  }
});

test("spawn: input written and then closed reaches the process, which sees the end of file", async () => {
  const vm = await host_machine();
  try {
    const job = await vm.spawn({ argv: ["stdin"], env: ["PATH=/bin"], cwd: "/" });
    assert.equal(job.write("pi"), true);
    assert.equal(job.write(new TextEncoder().encode("ng")), true);
    job.closeInput();
    assert.equal(job.write("late"), false, "its stdin is gone");
    assert.deepEqual(await finish(job), { out: "ping" + "EOF\n", err: "", exit: 0 });
    job.release();
  } finally {
    vm.destroy();
  }
});

test("spawn: kill ends the process and what it started, as 128 + the signal", async () => {
  const vm = await host_machine();
  try {
    const job = await vm.spawn({ argv: ["/bin/sleeper"] });
    await sleep(60);
    assert.equal(job.poll().exit, null, "still running");
    job.kill();
    const { out, exit } = await finish(job);
    assert.equal(exit, 128 + 15);
    // Its child would have written by now, if the kill had left it
    await sleep(700);
    assert.equal(out + decode(job.poll().stdout), "");
    job.release();
  } finally {
    vm.destroy();
  }
});

test("spawn: a released job is gone", async () => {
  const vm = await host_machine();
  try {
    const job = await vm.spawn({ argv: ["/bin/printer"] });
    await finish(job);
    job.release();
    assert.throws(() => job.poll(), /released/);
    assert.equal(job.write("x"), false);
    job.release();
  } finally {
    vm.destroy();
  }
});

test("spawn: a program that isn't there, or no program, is refused", async () => {
  const vm = await host_machine();
  try {
    await assert.rejects(vm.spawn({ argv: ["/bin/nothing"] }), /spawn: .*not found/);
    await assert.rejects(vm.spawn({ argv: [] }), /needs a program/);
    await assert.rejects(vm.spawn({ argv: ["/bin/printer", "a\0b"] }), /NUL/);
  } finally {
    vm.destroy();
  }
});

test("spawn: needs user mode, and a build that has it", async () => {
  const vm = new Armless({ wasm, memory_mb: 64, autostart: false, filesystem: filesystem(programs) });
  await vm.ready.catch(() => {});
  await assert.rejects(vm.spawn({ argv: ["/bin/printer"] }), /needs user mode/);
  vm.destroy();
  await with_exports((e) => { delete e.armless_user_spawn; }, async () => {
    const vm = await host_machine();
    await assert.rejects(vm.spawn({ argv: ["/bin/printer"] }), /this build has no spawn/);
    vm.destroy();
  });
});

test("spawn: the program beside it goes on while a job spins", async () => {
  const vm = machine({ user: { argv: ["/bin/clock"], plain_std: true } });
  try {
    await vm.ready;
    const job = await vm.spawn({ argv: ["/bin/spin"] });
    const { stop, out } = await run_to_stop(vm);
    assert.equal(stop.reason, "exit");
    const nap = nap_of(out);
    assert.ok(nap >= NAP_MS && nap < 3 * NAP_MS, `slept ${nap} ms`);
    assert.equal(job.poll().exit, null, "the spinner ran on");
  } finally {
    vm.destroy();
  }
});

test("spawn: a held job, waiting or ended, keeps a snapshot back until it is released", async () => {
  const vm = await host_machine();
  try {
    const job = await vm.spawn({ argv: ["/bin/stdin"] });
    await sleep(50);
    assert.equal(job.poll().exit, null, "waiting for input");
    await vm.stop();
    await assert.rejects(vm.save_process(), /not released/);
    job.closeInput();
    vm.run();
    await finish(job);
    // Ended, but held until released
    await vm.stop();
    await assert.rejects(vm.save_process(), /not released/);
    job.release();
    const state = await vm.save_process();
    assert.ok(state.length > 0);
  } finally {
    vm.destroy();
  }
});

test("spawn: the machine says once when a job has output or has ended, until it is polled", async () => {
  const vm = await host_machine();
  try {
    const events = [];
    vm.on("spawn-output", (e) => events.push(e.pid));
    const job = await vm.spawn({ argv: ["/bin/printer"] });
    const begun = performance.now();
    while (!events.length) {
      assert.ok(performance.now() - begun < 5000, "no event");
      await sleep(5);
    }
    assert.deepEqual(events, [job.pid]);
    // Said once, whatever the slices that follow: nothing is polled
    await sleep(100);
    assert.deepEqual(events, [job.pid]);
    const r = job.poll();
    assert.ok(r.stdout.length > 0 || r.exit !== null);
    // Polled and taken: quiet, even when its end comes after (the next poll says it, or an event does)
    const seen = events.length;
    const done = await finish(job);
    assert.equal(done.exit, 3);
    assert.ok(events.length >= seen);
    await sleep(100);
    const quiet = events.length;
    await sleep(100);
    assert.equal(events.length, quiet, "nothing more once it is all taken");
    job.release();
  } finally {
    vm.destroy();
  }
});

test("spawn: a job at work isn't the program going quiet, one waiting for its stdin is", async () => {
  // The program waits on the terminal for input: idle, and waiting for input
  const vm = machine({ user: { argv: ["/bin/stdin"] } });
  try {
    await vm.ready;
    vm.run();
    const until = async (fn, what) => {
      const begun = performance.now();
      while (!fn()) {
        assert.ok(performance.now() - begun < 5000, what);
        await sleep(5);
      }
    };
    await until(() => vm.user_status.waiting_for_input, "the program never waited for input");
    // A job that sleeps is work: not quiet
    const sleeper = await vm.spawn({ argv: ["/bin/sleeper"] });
    await until(() => !vm.user_status.waiting_for_input, "a sleeping job counted as quiet");
    sleeper.kill();
    await finish(sleeper);
    sleeper.release();
    await until(() => vm.user_status.waiting_for_input, "quiet again once it is gone");
    // One that only waits for the host's input to its stdin is not
    const reader = await vm.spawn({ argv: ["/bin/stdin"] });
    await sleep(100);
    assert.equal(vm.user_status.waiting_for_input, true);
    reader.closeInput();
    await finish(reader);
    reader.release();
  } finally {
    vm.destroy();
  }
});

// ------------------------------------------------------------------ the JIT

/** Calls a function on another page 5 million times, which adds 3 to x0: the exit code */
function calls_prog() {
  const p = new Prog();
  p.put(0x100, new Uint8Array(new Uint32Array([0x91000c00, 0xd65f03c0]).buffer)); // add x0, x0, #3; ret
  p.arg(1, D(0x100));
  p.li(11, 5_000_000);
  p.li(0, 0);
  p.code.push(0xd63f0020, 0xf100056b, 0x54ffffc1); // blr x1; subs x11, x11, #1; b.ne back 2
  return p.exit_x0().elf();
}

test("compiled pages go on in one another, unless jit_link is off", async () => {
  const entries = {};
  for (const jit_link of [undefined, true, "loop", false]) {
    const vm = new Armless({
      wasm, memory_mb: 64, autostart: false, jit_link, jit_threshold: 64, filesystem: filesystem({ calls: calls_prog() }),
      user: { argv: ["/bin/calls"] },
    });
    await vm.ready;
    const stopped = new Promise((r) => vm.on("stop", r));
    vm.run();
    assert.equal((await stopped).code, 15_000_000, `jit_link: ${jit_link}`);
    entries[jit_link] = vm.exports.armless_jit_stat(2);
    vm.destroy();
  }
  assert.ok(entries.true * 20 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
  assert.ok(entries.undefined * 20 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
  assert.ok(entries.loop * 20 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
});

test("a page's compiled code is kept in one module, unless jit_merge is off", async () => {
  const p = new Prog();
  // add x0, x0, #1; ret
  for (const at of [0x100, 0x200, 0x300]) p.put(at, new Uint8Array(new Uint32Array([0x91000400, 0xd65f03c0]).buffer));
  p.li(0, 0);
  for (const at of [0x100, 0x200, 0x300]) {
    p.arg(1, D(at));
    p.li(11, 3_000_000);
    p.code.push(0xd63f0020, 0xf100056b, 0x54ffffc1); // blr x1; subs x11, x11, #1; b.ne back 2
  }
  const files = filesystem({ calls: p.exit_x0().elf() }), modules = {};
  for (const jit_merge of [undefined, true, false]) {
    const vm = await run_calls({ jit_merge, jit_threshold: 64, filesystem: files }, 9_000_000);
    modules[jit_merge] = vm.exports.armless_jit_stat(8);
    vm.destroy();
  }
  assert.equal(modules.undefined, 2, JSON.stringify(modules)); // the program's page and its data's
  assert.equal(modules.true, 2, JSON.stringify(modules));
  assert.ok(modules.false > 2, JSON.stringify(modules));
});

test("code that shares an entry of the small jump cache has its own in the large one, unless jit_large_tables is off", async () => {
  const p = new Prog(), [a, b] = [0x100, 0x10120];
  // add x0, x0, #1; ret
  for (const at of [a, b]) p.put(at, new Uint8Array(new Uint32Array([0x91000400, 0xd65f03c0]).buffer));
  p.arg(1, D(a));
  p.arg(3, D(b));
  p.li(11, 2_000_000);
  p.li(0, 0);
  p.code.push(0xd63f0020, 0xd63f0060, 0xf100056b, 0x54ffffa1); // blr x1; blr x3; subs x11, x11, #1; b.ne back 3
  const files = filesystem({ calls: p.exit_x0().elf() }), entries = {};
  for (const jit_large_tables of [undefined, true, false]) {
    const vm = await run_calls({ jit_large_tables, jit_threshold: 64, filesystem: files }, 4_000_000);
    entries[jit_large_tables] = vm.exports.armless_jit_stat(2);
    vm.destroy();
  }
  assert.ok(entries.true * 20 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
  assert.ok(entries.undefined * 20 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
});

/** What the modules compiled while `fn` runs are made of */
async function compiled_bytes(fn) {
  const { instantiate } = WebAssembly, seen = [];
  WebAssembly.instantiate = (code, ...rest) => {
    if (code.byteLength) seen.push(Buffer.from(code.slice(0)));
    return instantiate.call(WebAssembly, code, ...rest);
  };
  try { await fn(); } finally { WebAssembly.instantiate = instantiate; }
  return seen;
}

test("compiled code has branch hints, unless jit_hints is off", async () => {
  for (const jit_hints of [undefined, true, false]) {
    const seen = await compiled_bytes(async () => (await run_calls({ jit_hints, jit_threshold: 64 })).destroy());
    assert.ok(seen.length > 0);
    const hinted = seen.filter((b) => b.includes("metadata.code.branch_hint")).length;
    assert.equal(hinted, jit_hints === false ? 0 : seen.length, `jit_hints: ${jit_hints}`);
  }
});

test("compiled code finds the registers in the low memory, unless low_memory is off", async () => {
  for (const low_memory of [undefined, true, false]) {
    const seen = await compiled_bytes(async () => (await run_calls({ low_memory, jit_threshold: 64 })).destroy());
    assert.ok(seen.length > 0);
    // i32.const 0; i64.load align=3 offset=(LEB128): the offsets below 28 KiB, where the CPUs are
    let low = 0;
    for (const b of seen) {
      for (let i = 0; (i = b.indexOf(Buffer.from([0x41, 0, 0x29, 3]), i)) >= 0; i += 4) {
        const at = (b[i + 4] & 127) | ((b[i + 5] & 127) << 7);
        if (b[i + 4] >= 128 && b[i + 5] < 128 && at >= 1024) low++;
      }
    }
    assert.equal(low > 0, low_memory !== false, `low_memory: ${low_memory}: ${low}`);
  }
});

test("compiled code returns to the run loop a quarter as often, unless long_runs is off", async () => {
  const entries = {};
  for (const long_runs of [undefined, true, false]) {
    const vm = await run_calls({ long_runs, jit_threshold: 64 });
    entries[long_runs] = vm.exports.armless_jit_stat(2);
    vm.destroy();
  }
  for (const on of [undefined, true]) assert.ok(entries[on] * 3 < entries.false, `entries into compiled code: ${JSON.stringify(entries)}`);
});

test("compiled code has vector instructions, unless jit_simd is off", async () => {
  const p = new Prog();
  p.li(11, 1_000_000);
  p.li(0, 7);
  p.code.push(0x4ea18400, 0xf100056b, 0x54ffffc1); // add v0.4s, v0.4s, v1.4s; subs x11, x11, #1; b.ne back 2
  const files = filesystem({ calls: p.exit_x0().elf() }), add = Buffer.from([0xfd, 0xae, 0x01]);
  for (const jit_simd of [undefined, true, false]) {
    const seen = await compiled_bytes(async () => (await run_calls({ jit_simd, jit_threshold: 64, filesystem: files }, 7)).destroy());
    assert.equal(seen.some((b) => b.includes(add)), jit_simd !== false, `jit_simd: ${jit_simd}`);
  }
});

test("a compiled square root and its flags are the interpreter's, with jit_sqrt and without", async () => {
  const p = new Prog();
  // Exact ones, before anything was inexact; then inexact, and what is no ordinary number
  const values = [4, 0, -0, 2, 9, 1e-310, 1e300, 0.1, -1, NaN, Infinity, -Infinity, 5e-324, 2.2250738585072014e-308, 3];
  p.put(0x100, new Uint8Array(new Float64Array(values).buffer));
  p.li(11, 200_000);
  p.li(0, 0);
  const round = p.code.length;
  p.li(1, DATA + 0x100n);
  p.li(2, values.length);
  p.code.push(0xd51b443f); // msr fpsr, xzr
  p.code.push(
    0xfc408420, // ldr d0, [x1], #8
    0x1e61c001, // fsqrt d1, d0
    0x9e660023, // fmov x3, d1
    0xd53b4424, // mrs x4, fpsr
    0xcac01c60, // eor x0, x3, x0, ror #7
    0x8b000080, // add x0, x4, x0
    0xf1000442, // subs x2, x2, #1
    0x54ffff21, // b.ne back 7
    0xf100056b, // subs x11, x11, #1
  );
  p.code.push((0x54000001 | ((round - p.code.length) & 0x7ffff) << 5) >>> 0); // b.ne round
  p.code.push(0xcac08000, 0x92405c00); // eor x0, x0, x0, ror #32; and x0, x0, #0xffffff
  const files = filesystem({ calls: p.exit_x0().elf() }), sqrt = Buffer.from([0xbf, 0x9f]); // f64.reinterpret_i64; f64.sqrt
  const codes = [];
  for (const o of [{ jit: false }, {}, { jit_sqrt: true }, { jit_sqrt: false }, { jit_simd: false }]) {
    const seen = await compiled_bytes(async () => {
      const vm = new Armless({ wasm, memory_mb: 64, autostart: false, jit_threshold: 64, filesystem: files, user: { argv: ["/bin/calls"] }, ...o });
      await vm.ready;
      const stopped = new Promise((r) => vm.on("stop", r));
      vm.run();
      codes.push((await stopped).code);
      vm.destroy();
    });
    assert.equal(seen.some((b) => b.includes(sqrt)), o.jit !== false && o.jit_sqrt !== false, JSON.stringify(o));
  }
  assert.ok(codes[0] > 0 && codes.every((c) => c === codes[0]), codes.join());
});

test("compiled code looks pages up in a table of 8192, unless large_tlb is off", async () => {
  const p = new Prog();
  p.put(0x100, new Uint8Array(8));
  p.arg(1, D(0x100));
  p.li(11, 100_000);
  p.li(0, 7);
  p.code.push(0xf9400022, 0xf100056b, 0x54ffffc1); // ldr x2, [x1]; subs x11, x11, #1; b.ne back 2
  const files = filesystem({ calls: p.exit_x0().elf() });
  // i32.const (entries - 1); i32.and; i32.const 5; i32.shl
  const lookup = (last) => Buffer.from([0x41, 0xff, last, 0x71, 0x41, 5, 0x74]);
  for (const large_tlb of [undefined, true, false]) {
    const seen = await compiled_bytes(async () => (await run_calls({ large_tlb, jit_threshold: 64, filesystem: files }, 7)).destroy());
    const has = (last) => seen.some((b) => b.includes(lookup(last)));
    assert.deepEqual([has(0x3f), has(0x1f)], [large_tlb !== false, large_tlb === false], `large_tlb: ${large_tlb}`);
  }
});

/** The rounds of a loop after which it runs compiled (what is compiled is there in a later slice) */
const WARM = 1_000_000;

/** Runs `p` with compiled code in each form, and interpreted: it ends with `end` each time (its exit code, or part
 *  of its fault's message), and compiled code is in the form asked for. */
async function run_in_each_form(p, end) {
  const files = filesystem({ calls: p.exit_x0().elf() });
  // i64.xor; i64.const (4096 - size), of 8 bytes and of 4; i64.le_u
  const short = [0xf8, 0xfc].map((low) => Buffer.from([0x85, 0x42, low, 0x1f, 0x58]));
  for (const o of [{}, { jit_compact: true }, { jit_compact: false }, { jit_link: "loop", jit_refresh: true }, { jit: false }]) {
    const seen = await compiled_bytes(async () => {
      const vm = new Armless({
        wasm, memory_mb: 64, autostart: false, jit_threshold: 64, filesystem: files, user: { argv: ["/bin/calls"] }, ...o,
      });
      await vm.ready;
      const stopped = new Promise((r) => vm.on("stop", r));
      vm.run();
      const { code, message } = await stopped;
      if (typeof end === "number") assert.equal(code, end, JSON.stringify(o));
      else assert.ok(message.includes(end), `${JSON.stringify(o)}: ${message}`);
      vm.destroy();
    });
    const compact = seen.some((b) => short.some((s) => b.includes(s)));
    assert.equal(compact, o.jit !== false && o.jit_compact !== false, JSON.stringify(o));
  }
}

test("compiled loads and stores that cross into the next page reach both, with jit_compact and without", async () => {
  // At the end of each page, eight bytes of which four are on the next one: read, added up, and written back
  // plus one, to be read again the next time round. The loop is compiled before it meets any of them.
  const p = new Prog(), pages = 600;
  for (let i = 0; i < pages; i++) p.put(i * 0x1000 + 0xffc, new Uint8Array(new BigUint64Array([(BigInt(i) << 32n) + BigInt(i)]).buffer));
  p.put((pages + 1) * 0x1000, new Uint8Array(8));
  p.code.push(0x1400000a); // b over the loop, x11 rounds from x1 on, x13 bytes apart
  const loop = p.code.length;
  // ldr x2, [x1]; add x0, x0, x2, lsr #32; add x0, x0, w2, uxtw; add x2, x2, #1; str x2, [x1]
  p.code.push(0xf9400022, 0x8b428000, 0x8b224000, 0x91000442, 0xf9000022);
  p.code.push(0x8b0d0021, 0xf100056b, 0x54ffff21, 0xd65f03c0); // add x1, x1, x13; subs x11, x11, #1; b.ne back 7; ret
  const run = (at, rounds, apart) => {
    p.arg(1, D(at));
    p.li(11, rounds);
    p.li(13, apart);
    p.code.push((0x94000000 | ((loop - p.code.length) & 0x3ffffff)) >>> 0); // bl loop
  };
  run((pages + 1) * 0x1000, WARM, 0);
  p.li(0, 0);
  for (let i = 0; i < 2; i++) run(0xffc, pages, 0x1000);
  await run_in_each_form(p, 2 * pages * (pages - 1) + pages);
});

test("a store-exclusive fails once the program has stored something else there, compiled or not", async () => {
  const p = new Prog();
  p.put(0x100, new Uint8Array(8));
  p.arg(1, D(0x100));
  p.li(11, WARM);
  p.li(0, 0);
  // ldxr x2, [x1]; add x3, x2, #1; str x3, [x1]; stxr w4, x2, [x1]; add x0, x0, x4: fails
  p.code.push(0xc85f7c22, 0x91000443, 0xf9000023, 0xc8047c22, 0x8b040000);
  // ldxr x2, [x1]; add x2, x2, #1; stxr w4, x2, [x1]; add x0, x0, x4: succeeds
  p.code.push(0xc85f7c22, 0x91000442, 0xc8047c22, 0x8b040000);
  p.code.push(0xf100056b, 0x54fffec1); // subs x11, x11, #1; b.ne back 10
  p.code.push(0xf9400022, 0x8b020000); // ldr x2, [x1]; add x0, x0, x2: 2 a round
  await run_in_each_form(p, 3 * WARM);
});

test("a compiled load faults where nothing is, with jit_compact and without", async () => {
  // The first ones have their last bytes past the end of the addresses, or only the low half of a good one's
  for (const nowhere of [-1n, -8n, 0n, 1n << 32n, (1n << 32n) + DATA + 0x100n]) {
    const p = new Prog();
    p.put(0x100, new Uint8Array(8));
    p.arg(1, D(0x100));
    p.li(5, nowhere);
    p.li(11, WARM);
    // ldr x2, [x1]; subs x11, x11, #1; csel x1, x5, x1, eq; b.pl back 3: x5 is the last round's address
    p.code.push(0xf9400022, 0xf100056b, 0x9a8100a1, 0x54ffffa5);
    await run_in_each_form(p, `far 0x${BigInt.asUintN(64, nowhere).toString(16)}`);
  }
});

test("code on more pages than predecode_mb keeps is never compiled; the default keeps 64 MiB", async () => {
  const p = new Prog(), pages = 1700, rounds = 100; // 24 MiB: 1535 pages
  for (let i = 0; i < pages; i++) p.put(0x100 + i * 0x1000, new Uint8Array(new Uint32Array([0x91000400, 0xd65f03c0]).buffer));
  p.li(0, 0);
  p.li(12, rounds);
  const top = p.code.length;
  p.arg(1, D(0x100));
  p.li(11, pages);
  // blr x1; add x1, x1, #4096; subs x11, x11, #1; b.ne back 3; subs x12, x12, #1
  p.code.push(0xd63f0020, 0x91400421, 0xf100056b, 0x54ffffa1, 0xf100058c);
  p.code.push((0x54000001 | (((top - p.code.length) & 0x7ffff) << 5)) >>> 0); // b.ne top
  const files = filesystem({ calls: p.exit_x0().elf() }), compiled = {};
  for (const predecode_mb of [undefined, 64, 24]) {
    const vm = await run_calls({ predecode_mb, jit_threshold: 64, filesystem: files }, pages * rounds);
    compiled[predecode_mb] = vm.exports.armless_jit_stat(0);
    vm.destroy();
  }
  assert.ok(compiled[24] < 10, `modules compiled: ${JSON.stringify(compiled)}`);
  assert.ok(compiled[64] > 100, `modules compiled: ${JSON.stringify(compiled)}`);
  assert.ok(compiled.undefined > 100, `modules compiled: ${JSON.stringify(compiled)}`);
});

/** Runs /bin/calls to its end, with exit code `code`: its machine, stopped */
async function run_calls(options, code = 15_000_000) {
  const vm = new Armless({
    wasm, memory_mb: 64, autostart: false, jit_threshold: 4096, filesystem: filesystem({ calls: calls_prog() }),
    user: { argv: ["/bin/calls"] }, ...options,
  });
  await vm.ready;
  const stopped = new Promise((r) => vm.on("stop", r));
  vm.run();
  assert.equal((await stopped).code, code);
  return vm;
}

test("an extender learned on one machine knows its code on another, wherever it is there", async () => {
  const known = (vm) => vm.exports.armless_jit_stat(7);
  const first = await run_calls({});
  assert.equal(known(first), 0);
  const learned = first.extender("calls");
  first.destroy();
  // Other RAM and arguments, so other addresses; as bytes, and next to one that knows nothing of it
  const other = new Armless({ wasm, memory_mb: 64, autostart: false });
  await other.ready;
  const empty = other.extender("nothing");
  other.destroy();
  const vm = await run_calls({ memory_mb: 96, extenders: [empty, learned], user: { argv: ["/bin/calls", "x".repeat(9000)] } });
  assert.ok(known(vm) > 0, "no page was known");
  vm.destroy();
  // Nothing to compile without the JIT
  const off = await run_calls({ jit: false, extenders: [learned] });
  assert.equal(known(off), 0);
  off.destroy();
});

test("an extender that can't be had or read is a warning, and the others still count", async () => {
  const first = await run_calls({});
  const learned = first.extender("calls");
  first.destroy();
  const { warn } = console, warnings = [];
  console.warn = (m) => warnings.push(m);
  try {
    const vm = await run_calls({ extenders: ["/nowhere/python.ext", new Uint8Array([1, 2, 3]), learned] });
    assert.ok(vm.exports.armless_jit_stat(7) > 0);
    vm.destroy();
  } finally {
    console.warn = warn;
  }
  assert.equal(warnings.length, 2, warnings.join("\n"));
  assert.match(warnings[0], /extender: .*nowhere/);
  assert.match(warnings[1], /not an extender/);
});
