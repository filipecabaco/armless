// armless.js's lifecycle and relays, without the wasm: a machine whose exports are stand-ins.
//
//   node --test tests/js/loader.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const within = (promise, ms = 3000) =>
  Promise.race([promise, sleep(ms).then(() => assert.fail(`not settled in ${ms} ms`))]);

/** A machine as the constructor leaves it, with `exports` standing in for the wasm. */
function machine(Class, { exports = {}, ...state } = {}) {
  const m = Object.create(Class.prototype);
  let at = 16;
  Object.assign(m, {
    cpus: 1, running: false, stopped: false, destroyed: false, crashed: false, _partial: false,
    _held: false, _queue: Promise.resolve(), _timer: null, _workers: [], _conns: new Map(), _web: new Map(),
    _listeners: new Map(), _event_delay: { count: 0, ms: 0, max_ms: 0 }, options: {}, ready: Promise.resolve(),
    memory: { buffer: new ArrayBuffer(1 << 16) },
    exports: {
      armless_alloc: (n) => (at += n) - n, armless_free() {}, armless_events: () => 0,
      armless_error: () => 0, armless_error_len: () => 0, armless_smp_stop() {}, ...exports,
    },
    ...state,
  });
  return m;
}

/** Two "CPUs" that park and go on as vcpu_worker does, counting the steps they run. */
async function two_cpus(t) {
  const ctrl = new Int32Array(new SharedArrayBuffer(9 * 4)); // (CTRL_WORDS)
  const steps = new Int32Array(new SharedArrayBuffer(4));
  const src = `const { workerData } = require("worker_threads");
    const ctrl = new Int32Array(workerData.ctrl), steps = new Int32Array(workerData.steps);
    for (;;) {
      if (Atomics.load(ctrl, 2)) break;
      if (Atomics.load(ctrl, 0)) {
        Atomics.add(ctrl, 1, 1);
        while (Atomics.load(ctrl, 0) && !Atomics.load(ctrl, 2)) Atomics.wait(ctrl, 0, 1, 50);
        Atomics.sub(ctrl, 1, 1);
      } else Atomics.add(steps, 0, 1);
    }`;
  const workers = [0, 1].map(() => new Worker(src, { eval: true, workerData: { ctrl: ctrl.buffer, steps: steps.buffer } }));
  /** How many steps the CPUs run in the next few milliseconds. */
  const ran = () => {
    const before = Atomics.load(steps, 0);
    for (const end = performance.now() + 3; performance.now() < end;);
    return Atomics.load(steps, 0) - before;
  };
  await Promise.all(workers.map((w) => new Promise((r) => w.once("online", r))));
  let saves = 0;
  const m = machine(Armless, {
    cpus: 2, running: true, _ctrl: ctrl, memory: { buffer: new SharedArrayBuffer(1024) },
    exports: { armless_smp_wake_addr: () => 0, armless_buf: () => 0, armless_save_state: () => (saves++, assert.equal(ran(), 0), 0) },
  });
  t.after(() => {
    m.destroy();
    workers.forEach((w) => w.terminate());
  });
  return { m, ctrl, ran, saves: () => saves };
}

/** A machine whose wasm takes a profile of `pages` pages, noting the calls that compile them. */
function profiled(pages, state = {}) {
  const calls = [];
  let left = 0;
  const m = machine(Armless, { ...state, _jit_pending: new Set(), exports: {
    armless_jit_prewarm: (p, n) => (n === 4 ? -1 : (left = pages)),
    armless_jit_prewarm_some: (n) => { calls.push(n); return (left = Math.max(0, left - n)); },
  } });
  return { m, calls };
}

test("a JIT profile that can't be had or read is a warning, and the machine goes on", async (t) => {
  const warnings = [];
  t.mock.method(console, "warn", (w) => warnings.push(w));
  const { m, calls } = profiled(8, { running: true });
  await m._take_profile(Promise.resolve(new Uint8Array(4)));
  await m._take_profile(Promise.reject(new Error("404")));
  await sleep(20);
  assert.equal(calls.length, 0);
  assert.equal(warnings.length, 2);
  assert.match(warnings[1], /JIT profile: 404/);
});

test("a JIT profile compiles only while the machine runs, each part once the last is compiled", async () => {
  const { m, calls } = profiled(1000);
  m.exports.armless_jit_prewarm_some = ((some) => (n) => {
    for (const end = performance.now() + 5; performance.now() < end;);
    return some(n);
  })(m.exports.armless_jit_prewarm_some);
  await m._take_profile(Promise.resolve(new Uint8Array(3)));
  await sleep(20);
  assert.equal(calls.length, 0, "not before it runs");
  let compiled;
  m._jit_pending.add(new Promise((r) => { compiled = r; }));
  m.running = true;
  m._prewarm();
  await sleep(40);
  assert.equal(calls.length, 1, "the browser is still compiling the first part");
  m._jit_pending.clear();
  compiled();
  await sleep(40);
  assert.ok(calls.length > 1);
  m.running = false;
  await sleep(20);
  const stopped = calls.length;
  await sleep(40);
  assert.equal(calls.length, stopped, "not while it is stopped");
  m.running = true;
  m._prewarm();
  await sleep(40);
  assert.ok(calls.length > stopped, "it goes on when the machine does");
  m.destroy();
});

test("a restore drops the JIT profile of the state before it", async () => {
  const { m, calls } = profiled(1000, { running: true });
  let had;
  const taking = m._take_profile(new Promise((r) => { had = r; }));
  m._profile = null; // as restore_state() does
  had(new Uint8Array(3));
  await taking;
  await sleep(20);
  assert.equal(calls.length, 0);
});

test("saves that overlap each wait their turn, with the CPUs still", async (t) => {
  const { m, ctrl, saves } = await two_cpus(t);
  for (let i = 0; i < 20; i++) await within(Promise.all([m.save_state(), m.save_state(), m.save_state()]));
  assert.equal(saves(), 60);
  assert.equal(Atomics.load(ctrl, 0), 0, "they go on afterwards");
});

test("stop() during a save leaves the CPUs still", async (t) => {
  const { m, ran } = await two_cpus(t);
  const saved = m.save_state();
  await within(Promise.all([saved, m.stop()]));
  assert.equal(m.running, false);
  await sleep(20);
  assert.equal(ran(), 0);
});

test("a CPU that dies stops the machine, and stop() still resolves", async (t) => {
  // A module with nothing in it: the worker throws as it sets it up
  const m = machine(Armless, {
    cpus: 2, module: new WebAssembly.Module(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0)),
    memory: new WebAssembly.Memory({ initial: 1, maximum: 1, shared: true }),
    exports: { armless_alloc_aligned: () => 0, __tls_size: { value: 0 }, __tls_align: { value: 1 }, armless_smp_wake_addr: () => 0 },
  });
  t.after(() => m.destroy());
  const errors = [];
  m.on("error", (e) => errors.push(e.message));
  const stop = new Promise((r) => m.on("stop", r));
  m.run();
  assert.equal((await within(stop)).reason, "fault");
  assert.match(errors[0], /CPU \d crashed/);
  await within(m.stop());
  await assert.rejects(m.save_state(), /crashed/);
});

test("a trap on the one CPU is a fault, not a machine that goes quiet", async () => {
  const m = machine(Armless, { running: true, exports: { armless_run: () => { throw new Error("unreachable"); }, armless_pc: () => 0 } });
  const events = [];
  m.on("error", (e) => events.push(e.message));
  m.on("stop", (s) => events.push(s.reason));
  m._slice();
  assert.deepEqual(events, ["unreachable", "fault"]);
  assert.equal(m.running, false);
});

test("destroy() while the CPUs start leaves no worker behind", async () => {
  const m = machine(Armless, {
    cpus: 4, running: true, module: null,
    exports: { armless_alloc_aligned: () => 0, __tls_size: { value: 0 }, __tls_align: { value: 1 } },
  });
  const started = m._start_workers();
  m.destroy();
  await started;
  assert.equal(m._workers.length, 0);
});

test("destroy() closes the guest's connections", () => {
  const m = machine(Armless);
  let closed = 0;
  m._conns.set(1, { state: "open", emit: (name) => { if (name === "close") closed++; } });
  m.destroy();
  assert.equal(closed, 1);
});

test("a zstd snapshot is told apart however the network cuts it", async (t) => {
  const real = globalThis.fetch;
  t.after(() => { globalThis.fetch = real; });
  for (const [bytes, zstd] of [[[0x28, 0xb5, 0x2f, 0xfd, 1, 2], 1], [[1, 2, 3, 4, 5], 0]]) {
    globalThis.fetch = async () => new Response(new ReadableStream({
      start(c) { for (const b of bytes) c.enqueue(Uint8Array.of(b)); c.close(); },
    }));
    let begun = null;
    const fed = [];
    const m = machine(Armless, { exports: {
      armless_state_begin: (z) => { begun = z; },
      armless_state_feed: (p, n) => { fed.push(...new Uint8Array(m.memory.buffer, p, n)); return 0; },
      armless_state_finish: () => 0,
    } });
    await m._restore("https://example.test/state");
    assert.equal(begun, zstd);
    assert.deepEqual(fed, bytes);
  }
});

test("a restore refused by the header leaves the machine to go on; one that fails later does not", async () => {
  const run = async (message) => {
    const m = machine(Armless, { exports: {
      armless_state_begin() {}, armless_state_feed: () => -1, armless_state_finish: () => -1, armless_seed() {},
      armless_error: () => 1024, armless_error_len: () => message.length,
    } });
    new Uint8Array(m.memory.buffer).set(new TextEncoder().encode(message), 1024);
    let starts = 0;
    m._start = () => { starts++; };
    m.running = true;
    await assert.rejects(m.restore_state(new Uint8Array(8)), new RegExp(message));
    return { m, starts };
  };
  const refused = await run("not an armless snapshot");
  assert.deepEqual([refused.m.running, refused.starts], [true, 1]);
  const broken = await run("corrupt snapshot");
  assert.deepEqual([broken.m.running, broken.starts], [false, 0]);
  broken.m.run();
  assert.equal(broken.m.running, false);
});

test("a WebSocket message is consumed once it has left the socket", async () => {
  const consumed = [];
  const socket = { readyState: 1, bufferedAmount: 0, send(d) { this.bufferedAmount += d.length; } };
  const m = machine(Armless, { exports: { armless_tcp_consumed: (id, n) => consumed.push([id, n]) } });
  m._web.set(7, { socket });
  m._event(11, 7, 0, new Uint8Array(100));
  assert.deepEqual(consumed, []);
  socket.bufferedAmount = 0;
  await sleep(30);
  assert.deepEqual(consumed, [[7, 100]]);
  m._event(11, 7, 0, new Uint8Array(0)); // an empty one counts 1
  m._event(11, 8, 0, new Uint8Array(5)); // no socket: dropped at once
  assert.deepEqual(consumed.slice(1), [[7, 1], [8, 5]]);
});

/** armless.js as a page loads it: no `process`, so redirects are the browser's to follow. */
function page(more = {}) {
  const context = vm.createContext({
    WebAssembly, ...more,
    URL, Headers, TextEncoder, TextDecoder, AbortController, setTimeout, clearTimeout, console, queueMicrotask,
    location: { protocol: "https:", origin: "https://page.test", href: "https://page.test/" },
  });
  vm.runInContext(fs.readFileSync(path.join(root, "js/armless.js"), "utf8"), context);
  return context.Armless;
}

test("compiled code is linked by tail calls where they work, else by a loop", () => {
  const NO_LINKS = 0, TAIL_CALLS = 1, LOOP = 2;
  const safari = (version, os = "Macintosh; Intel Mac OS X 10_15_7") =>
    `Mozilla/5.0 (${os}) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/${version} Safari/605.1.15`;
  const links = (userAgent, option, wasm = WebAssembly) =>
    page({ navigator: { userAgent }, WebAssembly: wasm })._jit_links(option);
  const chrome = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
  for (const agent of [chrome, safari("18.2"), safari("26.4"), safari("27.3"), safari("27.10")]) assert.equal(links(agent), TAIL_CALLS, agent);
  // WebKit bug 325447
  for (const version of ["27.0", "27.1", "27.2", "27.2.1"]) assert.equal(links(safari(version)), LOOP, version);
  const iphone = (rest, os = "18_7") => `Mozilla/5.0 (iPhone; CPU iPhone OS ${os} like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) ${rest}`;
  assert.equal(links(iphone("Version/27.2 Mobile/15E148 Safari/604.1")), LOOP);
  assert.equal(links(iphone("Version/27.3 Mobile/15E148 Safari/604.1")), TAIL_CALLS);
  // (another browser on iOS has the system's WebKit, and doesn't say which)
  for (const agent of [
    iphone("CriOS/143.0 Mobile/15E148 Safari/604.1"),
    iphone("CriOS/143.0 Mobile/15E148 Safari/604.1", "27_1"),
    iphone("FxiOS/146.0 Mobile/15E148 Safari/605.1.15"),
    iphone("Version/18.0 EdgiOS/143.0 Mobile/15E148 Safari/604.1"),
    iphone("Mobile/15E148"),
  ]) assert.equal(links(agent), LOOP, agent);
  const android = "Mozilla/5.0 (Linux; Android 16; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/143.0.0.0 Mobile Safari/537.36";
  assert.equal(links(android), TAIL_CALLS);
  assert.equal(links(safari("27.1"), true), TAIL_CALLS, "asked for");
  assert.equal(links(chrome, false), NO_LINKS, "asked not to");
  assert.equal(links(chrome, "loop"), LOOP, "asked for");
  const none = { validate: () => false };
  assert.equal(links(chrome, undefined, none), LOOP, "no tail calls");
  assert.equal(links(chrome, true, none), LOOP, "no tail calls, though asked for");
});

test("compiled functions go in the table again twice a second in Firefox, and only there", () => {
  const refreshes = (userAgent, option) => page({ navigator: { userAgent } })._jit_refreshes(option);
  const firefox = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:146.0) Gecko/20100101 Firefox/146.0";
  const chrome = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
  assert.deepEqual([refreshes(firefox), refreshes(firefox, false), refreshes(chrome), refreshes(chrome, true)], [true, false, false, true]);
  let now = 1000;
  const Page = page({ performance: { now: () => now } }), sets = [];
  const table = Page._jit_table({ set: (slot, f) => sets.push([slot, f]) }, true);
  table.set(1024, "a");
  table.set(1025, "b");
  table.set(1024, "c");
  sets.length = 0;
  table.refresh();
  assert.deepEqual(sets, [[1024, "c"], [1025, "b"]]);
  now += 400;
  table.refresh();
  assert.equal(sets.length, 2, "not yet");
  now += 100;
  table.refresh();
  assert.equal(sets.length, 4);
});

test("in a browser, what a redirect to a refused place answered stays from the guest", async () => {
  const Page = page();
  const calls = [];
  const m = machine(Page, { exports: {
    armless_http_fail: () => calls.push("fail"), armless_http_respond: () => calls.push("respond"),
    armless_http_end: () => calls.push("end"),
  } });
  m._web_options = Page._web_options({ fetch: async () => ({ redirected: true, url: "https://10.0.0.1/secret", status: 200, headers: new Headers() }) });
  await m._http(1, "GET", "https://example.test/", [], new Uint8Array(0));
  assert.deepEqual(calls, ["fail"]);
});

test("under Node the length of a download is asked without following redirects", async () => {
  let asked;
  const m = machine(Armless);
  m._web_options = { fetch: async (url, init) => { asked = init; return { status: 302, headers: new Headers() }; } };
  assert.equal(await m._http_length("https://example.test/x", new Headers(), {}), null);
  assert.equal(asked.redirect, "manual");
});
