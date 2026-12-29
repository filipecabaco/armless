// Guest-to-host flow control in armless.js: what the page did with each connection's data goes
// back to the machine (armless_tcp_consumed), which opens the guest's window again. Driven through
// _event with a stand-in for the wasm side: no module needed.
//
//   node --test 'tests/js/*.test.mjs'
import { test } from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));

function machine(network = {}) {
  const vm = Object.create(Armless.prototype);
  const consumed = [];
  const calls = [];
  vm._conns = new Map();
  vm._web = new Map();
  vm._listeners = new Map();
  vm._call = (name, ...args) => {
    calls.push([name, ...args]);
    if (name === "armless_tcp_consumed") consumed.push(args);
    return 0;
  };
  vm._with_bytes = (bytes, fn) => fn(0, bytes.length);
  vm._poke = () => {};
  vm._drain = () => {};
  vm._web_options = Armless._web_options(network);
  return { vm, consumed, calls };
}

const open = (vm, id, host, port) => vm._event(4, id, port, new TextEncoder().encode(host));

test("data a listener takes is consumed at once; data for no connection too", () => {
  const { vm, consumed } = machine();
  const got = [];
  vm.on("tcp-connection", (c) => { c.accept(); c.on("data", (d) => got.push(d.length)); });
  open(vm, 3, "db.example", 5432);
  vm._event(6, 3, 0, new Uint8Array(1000));
  vm._event(6, 3, 0, new Uint8Array(24));
  assert.deepEqual(got, [1000, 24]);
  assert.deepEqual(consumed, [[3, 1000], [3, 24]]);
  // A connection that is gone: dropped, consumed
  vm._event(6, 99, 0, new Uint8Array(7));
  assert.deepEqual(consumed.at(-1), [99, 7]);
});

test("a tunnel's data is consumed as its WebSocket sends it", async () => {
  const sockets = [];
  class FakeSocket {
    constructor(url) { this.url = url; this.readyState = 0; this.bufferedAmount = 0; this.sent = []; sockets.push(this); }
    send(b) { this.sent.push(b.length); this.bufferedAmount += b.length; }
    close() { this.readyState = 3; }
  }
  const { vm, consumed } = machine({ WebSocket: FakeSocket, tunnels: [{ port: 5432, url: "wss://gw.example/db" }] });
  open(vm, 5, "db.example", 5432);
  await new Promise((r) => setTimeout(r, 0)); // the tunnel's URL is settled first
  const ws = sockets[0];
  ws.readyState = 1;
  ws.onopen();
  vm._event(6, 5, 0, new Uint8Array(3000));
  // Still in the WebSocket's buffer: not consumed
  assert.deepEqual(ws.sent, [3000]);
  assert.deepEqual(consumed, []);
  // The WebSocket sends some, then the rest
  ws.bufferedAmount = 1000;
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(consumed, [[5, 2000]]);
  ws.bufferedAmount = 0;
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(consumed, [[5, 2000], [5, 1000]]);
});

test("a tunnel whose URL can't be made is refused, whether its function throws or rejects", async () => {
  const no_token = () => { throw new Error("no token"); };
  const { vm, calls } = machine({ tunnels: [{ port: 5432, url: no_token }, { port: 5433, url: async () => no_token() }] });
  open(vm, 5, "db.example", 5432);
  open(vm, 6, "db.example", 5433);
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(calls, [["armless_tcp_refuse", 5], ["armless_tcp_refuse", 6]]);
});

test("a restore ends the page's connections, and nothing late reaches a new one of the same id", async () => {
  const sockets = [];
  class FakeSocket {
    constructor() { this.readyState = 0; this.bufferedAmount = 0; sockets.push(this); }
    send(b) { this.bufferedAmount += b.length; }
    close() { this.readyState = 2; }
  }
  const { vm, calls, consumed } = machine({ WebSocket: FakeSocket, tunnels: [{ port: 5432, url: "wss://gw.example/db" }] });
  vm.ready = Promise.resolve();
  vm._exclusive = (fn) => fn();
  vm._restore = async () => {};
  vm._seed = () => {};
  let old;
  const closed = [];
  vm.on("tcp-connection", (c) => { if (c.port !== 80) return; c.accept(); old ??= c; c.on("close", () => closed.push(c.id)); });
  open(vm, 5, "db.example", 5432); // its WebSocket opens
  open(vm, 6, "db.example", 5432); // its WebSocket is still connecting
  open(vm, 7, "page.example", 80);
  await new Promise((r) => setTimeout(r, 0));
  sockets[0].readyState = 1;
  sockets[0].onopen();
  vm._event(6, 5, 0, new Uint8Array(3000));
  const web = { socket: new FakeSocket() };
  vm._web.set(8, web);

  await vm.restore_state(new Uint8Array(8));
  assert.deepEqual(closed, [7]);
  assert.deepEqual(sockets.map((s) => s.readyState), [2, 2, 2]);
  assert.equal(vm._web.size, 0);

  // The restored machine gives the same ids to its own connections
  vm._event(4, 7, 80, new TextEncoder().encode("page.example"));
  const now = vm._conns.get(7);
  assert.notEqual(now, old);
  calls.length = consumed.length = 0;
  old.write("late");
  old.close();
  for (const s of sockets.slice(0, 2)) {
    s.readyState = 3;
    s.bufferedAmount = 0;
    s.onclose({ code: 1005 });
  }
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(calls, []);
  assert.equal(vm._conns.get(7), now);
});

// The machine's events come out at the end of a slice, after the slice said how long the guest sleeps
for (const [mode, run, wake] of [["a kernel", "armless_run", "armless_wake_ms"], ["user mode", "armless_user_run", "armless_user_wake_ms"]]) {
  test(`a guest whose data the page answers at the end of a slice isn't left asleep (${mode})`, () => {
    const { vm } = machine();
    const delays = [];
    let events = [];
    Object.assign(vm, {
      cpus: 1, running: true, user: mode === "user mode", options: {}, _user_idle: true, _wake_at: 0,
      exports: { [run]: () => 1, [wake]: () => -1 },
      _poke: Armless.prototype._poke,
      _schedule: (delay) => delays.push(delay),
      _drain() { for (const e of events.splice(0)) this._event(...e); },
      _spawn_events() {},
    });
    const slice = (...e) => { events = e; delays.length = 0; vm._slice(); return delays; };
    const [asleep, ...more] = slice();
    assert.ok(asleep > 10 && !more.length, "nothing happened: it sleeps");

    vm.on("tcp-connection", (c) => (c.port === 1 ? c.refuse() : c.accept()));
    const host = new TextEncoder().encode("db.example");
    assert.deepEqual(slice([4, 3, 5432, host]), [0], "accepted");
    assert.deepEqual(slice([6, 3, 0, new Uint8Array(9)]), [0], "its data consumed");
    assert.deepEqual(slice([4, 4, 1, host]), [0], "refused");
    assert.deepEqual(slice(), [asleep], "and sleeps again");
  });
}
