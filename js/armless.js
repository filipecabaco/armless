// armless.js — run the armless AArch64 machine (armless.wasm) in a page or in Node.
//
//   const vm = new Armless({
//     wasm: "armless.wasm", wasm_smp: "armless-smp.wasm",   // the second for cpus > 1
//     memory_mb: 512, cpus: 1,
//     filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
//     initial_state: "state.bin.zst",       // or boot: { kernel, initrd, cmdline }, or
//                                           // boot: { cmdline } (kernel from /boot in the filesystem)
//     network: true,
//     gpu: true,                            // the page's GPU, for Vulkan programs (armless-gpu.js)
//   });
//   vm.on("console", bytes => term.write(bytes));
//   term.onData(text => vm.console_input(text));
//
// User mode (no guest kernel): a Linux program from the filesystem runs on the machine's CPU
// and its system calls are answered in armless, with the console as its terminal. Instead of
// `boot`, `user: { argv: ["python3"], env: ["PATH=/usr/bin", ...], cwd: "/", cols, rows, reap_orphans }`
// starts one; `user_state` (URL or bytes, a process saved with save_process() or natively,
// system/user.bin of a snowglobe site) restores one next to `initial_state`, with `user_asleep_ms`
// (default 0) the time it was saved for, which its clocks and deadlines go on by. The events and
// console_input/console_resize are the same; "stop" says {reason: "exit", code} when it exits,
// and "idle" when it has gone quiet waiting for input.
//
// Everything the machine does runs in WebAssembly, devices included. This file only
// loads things, runs the CPUs (here, or one Web Worker per CPU) and answers the
// machine's requests: files of the 9p filesystem (fetched from `baseurl` the first
// time the guest reads them) and the guest's TCP connections ("tcp-connection"
// events; port 80 goes out through fetch() unless a listener takes it).
//
// Events: "ready", "console", "serial", "progress" ({file, loaded, total}),
// "blob" (name), "tcp-connection" (Connection), "stop" ({reason}), "error", and in user mode
// "idle" and "spawn-output" ({pid}: a job started with spawn() has output or ended, to poll).
(function (root) {
  "use strict";

  const IS_NODE = typeof process !== "undefined" && !!(process.versions && process.versions.node) &&
    typeof window === "undefined";
  const JIT_SLOT_BASE = 1024;
  const JIT_SLOTS = 4096;
  const TABLE_SIZE = JIT_SLOT_BASE + JIT_SLOTS;
  const STACK_SIZE = 1 << 20;
  const BUDGET = 200000;
  const DEV_CONSOLE = 1, DEV_FS = 2, DEV_NET = 4, DEV_BALLOON = 8;
  const STOP_REASONS = { 2: "poweroff", 3: "reset", 4: "halt", 5: "fault" };
  // User mode: how long a program runs in one go (ms), and the longest it sleeps idle before it
  // is looked at again (input, a resize and blobs wake it at once)
  const USER_SLICE_MS = 10;
  const USER_IDLE_MS = 1000;
  // A JIT profile is compiled in slices of about this long, as long apart (the guest runs meanwhile),
  // this many of its pages at a time
  const PREWARM_SLICE_MS = 4, PREWARM_PAGES = 4;
  // SMP control block (Int32Array over a SharedArrayBuffer)
  const CTRL_PAUSE = 0, CTRL_PARKED = 1, CTRL_QUIT = 2, CTRL_EXITED = 3,
    // The JIT profile the CPUs compile (`_give_profile`): where it is (0: none yet), its length, how many of them
    // have yet to read it, and whether a restore made it another state's
    CTRL_PROFILE = 4, CTRL_PROFILE_LEN = 5, CTRL_PROFILE_READERS = 6, CTRL_PROFILE_DROPPED = 7,
    // Whether the CPUs run a program with no kernel (user mode), which a restore may change
    CTRL_USER = 8, CTRL_WORDS = 9;
  // What each vCPU worker's time went on (a Float64Array over a SharedArrayBuffer, STAT_WORDS a
  // CPU, each written by its worker alone): running the guest, waiting idle, letting the worker's
  // other tasks run (JIT compilations), slices run, idle waits, events posted to the page, times
  // it let them run, JIT compilations it asked for
  const STAT_RUN_MS = 0, STAT_IDLE_MS = 1, STAT_YIELD_MS = 2, STAT_SLICES = 3, STAT_IDLE_WAITS = 4,
    STAT_EVENTS = 5, STAT_YIELDS = 6, STAT_COMPILES = 7, STAT_WORDS = 8;
  const SMP_POLICIES = { adaptive: 0, "spin-count": 1 };
  // Bytes buffered towards the guest before a sender waits
  const TCP_BACKLOG = 1 << 20;

  const utf8 = new TextEncoder();
  // With the `debug` option: how often the memory is sampled, and how many samples are kept
  const DEBUG_SAMPLE_MS = 5000;
  const DEBUG_SAMPLES = 400;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  class Emitter {
    constructor() { this._listeners = new Map(); }
    on(name, fn) {
      if (!this._listeners.has(name)) this._listeners.set(name, new Set());
      this._listeners.get(name).add(fn);
      return this;
    }
    off(name, fn) { this._listeners.get(name)?.delete(fn); return this; }
    // v86-style names
    add_listener(name, fn) { return this.on(name, fn); }
    remove_listener(name, fn) { return this.off(name, fn); }
    emit(name, ...args) {
      for (const fn of [...(this._listeners.get(name) || [])]) {
        try { fn(...args); } catch (e) { console.error(e); }
      }
    }
  }

  // ---------------------------------------------------------------- loading

  async function node_import(name) {
    return typeof require === "function" ? require(name) : import(name);
  }

  function is_url(s) { return /^(https?|blob|data):/i.test(s); }

  // Milliseconds to wait before each new try of a blob fetch that failed
  const BLOB_RETRIES = [500, 2000, 5000];

  async function request(src) {
    const response = await fetch(src);
    if (!response.ok) throw new Error(`${src}: ${response.status} ${response.statusText}`);
    return response;
  }

  /** A response's body, chunk by chunk. */
  async function read_body(response, on_chunk, on_progress) {
    const total = Number(response.headers.get("content-length")) || 0;
    const reader = response.body.getReader();
    let loaded = 0;
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      loaded += value.length;
      on_progress?.(loaded, total);
      on_chunk(value);
    }
  }

  /** Bytes of a URL (or, in Node, a path), reporting progress. */
  async function load(src, on_progress) {
    if (src instanceof ArrayBuffer) return new Uint8Array(src);
    if (ArrayBuffer.isView(src)) return new Uint8Array(src.buffer, src.byteOffset, src.byteLength);
    if (IS_NODE && !is_url(src)) {
      const fs = await node_import("node:fs/promises");
      const data = new Uint8Array(await fs.readFile(src));
      on_progress?.(data.length, data.length);
      return data;
    }
    const response = await request(src);
    if (!response.body?.getReader || !on_progress) return new Uint8Array(await response.arrayBuffer());
    const parts = [];
    await read_body(response, (chunk) => parts.push(chunk), on_progress);
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let at = 0;
    for (const p of parts) { out.set(p, at); at += p.length; }
    return out;
  }

  /** JSON given as an object, or the bytes of where it is. */
  async function json_bytes(src) {
    const object = typeof src === "object" && !(src instanceof ArrayBuffer) && !ArrayBuffer.isView(src);
    return object ? utf8.encode(JSON.stringify(src)) : load(src);
  }

  /** Stream a URL's (or path's) chunks to `on_chunk`. */
  async function stream(src, on_chunk, on_progress) {
    if (typeof src !== "string" || (IS_NODE && !is_url(src))) {
      const data = await load(src, on_progress);
      for (let i = 0; i < data.length; i += 1 << 20) on_chunk(data.subarray(i, i + (1 << 20)));
      return;
    }
    const response = await request(src);
    if (!response.body?.getReader) {
      const data = new Uint8Array(await response.arrayBuffer());
      on_progress?.(data.length, data.length);
      on_chunk(data);
      return;
    }
    await read_body(response, on_chunk, on_progress);
  }

  async function compile(src) {
    if (src instanceof WebAssembly.Module) return src;
    if (typeof src === "string" && !IS_NODE && WebAssembly.compileStreaming) {
      try { return await WebAssembly.compileStreaming(fetch(src)); } catch { /* wrong MIME type: below */ }
    }
    return WebAssembly.compile(await load(src));
  }

  /**
   * The `n` bytes at `at` of a machine's memory, as they are. Where another thread has just grown a shared memory,
   * `memory.buffer` may still be the shorter one from before; growing it by nothing brings it up to date.
   * (Also in the workers' source: it uses nothing around it.)
   */
  function bytes_at(memory, at, n) {
    if (at + n > memory.buffer.byteLength) memory.grow(0);
    return new Uint8Array(memory.buffer, at, n);
  }

  // ------------------------------------------------------------ vCPU worker

  // Runs in a Worker (or a Node worker thread). Stringified: must not use anything
  // from outside itself.
  function vcpu_worker(node_port) {
    const post = (msg) => node_port ? node_port.postMessage(msg) : self.postMessage(msg);
    const listen = (fn) => node_port ? node_port.on("message", fn) : (self.onmessage = (e) => fn(e.data));
    const yield_now = typeof setImmediate === "function" ?
      () => new Promise((r) => setImmediate(r)) :
      () => new Promise((r) => { const ch = new MessageChannel(); ch.port1.onmessage = () => r(); ch.port2.postMessage(0); });

    // A trap (or anything thrown) ends this CPU: said to the page, and counted as exited so a pause
    // doesn't wait for it. In a browser a rejected promise would never reach worker.onerror.
    listen((msg) => {
      if (!msg || !msg.module) return;
      const ctrl = new Int32Array(msg.ctrl);
      let dead = false;
      const crashed = (err) => {
        if (dead) return;
        dead = true;
        post({ t: "error", msg: `armless: CPU ${msg.index} crashed: ${err && err.stack || err}` });
        Atomics.add(ctrl, 3, 1);
        Atomics.notify(ctrl, 3);
      };
      cpu(msg, ctrl, crashed).catch(crashed);
    });

    async function cpu(msg, ctrl, crashed) {
      const { memory, index } = msg;
      // This CPU's words of the shared statistics (same layout as STAT_*: this is stringified)
      const stat = new Float64Array(msg.stats, index * 8 * 8, 8);
      const offset = performance.timeOrigin - msg.time_origin;
      const now = () => performance.now() + offset;
      // JIT compilations under way: they finish only when the worker lets its event loop run
      let compiling = 0;
      // Blocks compiled at once, to be marked ready once armless_run returns (not within it)
      const compiled = [];
      const table = new WebAssembly.Table({ element: "anyfunc", initial: msg.table_size });
      const jit_functions = jit_table(table, msg.jit.refresh);
      let exports = null;
      const jit_imports = { m: memory, t: table };
      const env = {
        memory,
        __indirect_function_table: table,
        microtick: now,
        wall_clock_ms: () => Date.now(),
        // When it was posted: the page counts how long such a message takes to reach it
        host_notify: () => { stat[5]++; post({ t: "events", at: now() }); },
        // A browser cannot give back the pages of a shared memory: the heap keeps them.
        heap_release: () => {},
        jit_compile: (slot, ptr, len) => {
          const code = bytes_at(memory, ptr >>> 0, len >>> 0).slice();
          stat[7]++;
          // A worker may compile and instantiate at once (a page's own thread only small modules):
          // the block is ready as soon as armless_run returns, with no turn of the event loop,
          // which costs tens of ms in Safari
          try {
            const instance = new WebAssembly.Instance(new WebAssembly.Module(code), { e: jit_imports });
            jit_functions.set(slot, instance.exports.f);
            compiled.push(slot);
            return 1;
          } catch {
            // Refused (or failed): compiled as a page's are, on the event loop
          }
          compiling++;
          WebAssembly.instantiate(code, { e: jit_imports }).then((r) => {
            compiling--;
            try {
              jit_functions.set(slot, r.instance.exports.f);
              exports.armless_jit_ready(slot);
            } catch (err) {
              crashed(err);
            }
          }, (err) => {
            compiling--;
            post({ t: "log", msg: `armless: JIT module failed on CPU ${index}: ${err}` });
          });
          return 1;
        },
      };
      const instance = new WebAssembly.Instance(msg.module, { env });
      exports = instance.exports;
      // RAM above 4 GiB: this thread's own instance of the module that reaches it, in the slots
      // the page's has (the machine calls them by slot)
      if (msg.banks) {
        const b = msg.banks;
        const imports = { m0: memory };
        b.memories.forEach((m, i) => { imports["m" + (i + 1)] = m; });
        const fns = new WebAssembly.Instance(b.module, { e: imports }).exports;
        if (table.length < b.base + b.count) table.grow(b.base + b.count - table.length);
        for (let i = 0; i < b.count; i++) table.set(b.base + i, fns["f" + i]);
      }
      exports.__stack_pointer.value = msg.stack_top;
      exports.__wasm_init_tls(msg.tls);
      exports.armless_smp_attach(index);
      jit_setup(exports, jit_imports, msg.jit);
      const wake = exports.armless_smp_wake_addr(index) >>> 2;
      const mem32 = new Int32Array(bytes_at(memory, wake * 4, 4).buffer);

      // Pages of the JIT profile this CPU has still to compile (-1: it has no profile yet)
      let profile_left = -1, last_profile = 0;
      // Compile some of it: until `until`, or `stop` says so
      const prewarm = (until, stop) => {
        do profile_left = exports.armless_jit_prewarm_some(1); while (profile_left > 0 && now() < until && !stop());
        while (compiled.length) exports.armless_jit_ready(compiled.pop());
        last_profile = now();
      };

      let last_yield = now();
      let user = Atomics.load(ctrl, 8) !== 0;
      for (;;) {
        if (Atomics.load(ctrl, 2)) break;
        if (Atomics.load(ctrl, 0)) {
          if (user) exports.armless_user_park();
          exports.armless_smp_parked();
          Atomics.add(ctrl, 1, 1);
          Atomics.notify(ctrl, 1);
          while (Atomics.load(ctrl, 0) && !Atomics.load(ctrl, 2)) Atomics.wait(ctrl, 0, 1, 50);
          Atomics.sub(ctrl, 1, 1);
          user = Atomics.load(ctrl, 8) !== 0;
          continue;
        }
        if (profile_left < 0 && Atomics.load(ctrl, 4)) {
          const ptr = Atomics.load(ctrl, 4), len = Atomics.load(ctrl, 5);
          profile_left = exports.armless_jit_prewarm(ptr, len);
          if (profile_left < 0) {
            profile_left = 0;
            post({ t: "log", msg: `armless: JIT profile: CPU ${index} can't read it` });
          }
          if (Atomics.sub(ctrl, 6, 1) === 1) exports.armless_free(ptr, len);
        }
        if (profile_left > 0 && Atomics.load(ctrl, 7)) profile_left = 0;
        jit_functions.refresh();
        const woken = Atomics.load(mem32, wake);
        const t0 = now();
        const result = user ? exports.armless_user_run(msg.user_ms) : exports.armless_run(msg.budget);
        while (compiled.length) exports.armless_jit_ready(compiled.pop());
        const t1 = now();
        stat[0] += t1 - t0;
        stat[3]++;
        if (result === 0 || result === 1) {
          if (result === 1) {
            const w = user ? exports.armless_user_wake_ms() : exports.armless_wake_ms();
            const timeout = w < 0 ? 20 : Math.min(20, Math.max(0, w - t1));
            // Nothing to run: time for the profile, until there is
            if (timeout > 0 && profile_left > 0) {
              prewarm(t1 + timeout, () => Atomics.load(mem32, wake) !== woken);
              stat[0] += now() - t1;
            } else if (timeout > 0) {
              Atomics.wait(mem32, wake, woken, timeout);
              stat[1] += now() - t1;
              stat[4]++;
            }
          }
          // A CPU that is never idle compiles some of the profile now and then
          if (result === 0 && profile_left > 0 && t1 - last_profile > 8) {
            prewarm(t1 + 2, () => false);
            stat[0] += now() - t1;
          }
          // Let JIT compilations under way complete now and then. Only then: a turn of the
          // worker's event loop costs well under a millisecond in Chrome but tens in Safari,
          // where a CPU yielding every few ms spent most of its time there (and the other CPU
          // waited for it)
          if (compiling > 0 && now() - last_yield > 4) {
            const t2 = now();
            await yield_now();
            stat[2] += now() - t2;
            stat[6]++;
            last_yield = now();
          }
          continue;
        }
        const text = () => new TextDecoder().decode(bytes_at(memory, exports.armless_error() >>> 0, exports.armless_error_len()).slice());
        post({ t: "stop", result, pc: exports.armless_pc(), message: user && result === 3 ? text() : null });
        break;
      }
      Atomics.add(ctrl, 3, 1);
      Atomics.notify(ctrl, 3);
    }
  }

  /** How JIT modules go on in one another (`armless_jit_link`) */
  const NO_LINKS = 0, TAIL_CALLS = 1, LOOP = 2;

  /**
   * How they do for the `jit_link` option: by tail calls where they work, else each returns which one is next
   * to a loop that calls it. WebKit of Safari 27.0 to 27.2 could crash on a tail call into another instance
   * (https://bugs.webkit.org/show_bug.cgi?id=325447), so not there. Only Safari says which WebKit it is: an iPhone's
   * other browsers and apps have the system's, and say "iOS 18_7" on any later one, so not in those either.
   */
  function jit_links(option) {
    if (option === false) return NO_LINKS;
    if (option === "loop") return LOOP;
    // (module (type (func)) (func (type 0) (return_call 0)))
    const tail_calls = WebAssembly.validate(new Uint8Array(
      [0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 6, 1, 4, 0, 18, 0, 11]));
    if (!tail_calls) return LOOP;
    if (option === true) return TAIL_CALLS;
    const agent = globalThis.navigator?.userAgent ?? "";
    // (Chrome and those made of it say AppleWebKit/537.36)
    if (!/\bAppleWebKit\/(?!537\.36\b)/.test(agent)) return TAIL_CALLS;
    const safari = /\bVersion\/(\d+\.\d+)\S* (Mobile\/\S+ )?Safari\/\S+$/.exec(agent);
    return !safari || /^27\.[0-2]$/.test(safari[1]) ? LOOP : TAIL_CALLS;
  }

  /** Whether compiled functions are put in the table again now and then (the `jit_refresh` option, `jit_table`) */
  function jit_refreshes(option) {
    return option ?? /\bFirefox\//.test(globalThis.navigator?.userAgent ?? "");
  }

  /**
   * The compiled code in the function table. Firefox compiles a function quickly at first and better once it is
   * hot, but what the table holds goes on into the quick one, which passes every call on: Postgres queries took
   * 1.2 to 1.4 times as long. A function put there again is the better one, so with `refreshed` they all are,
   * twice a second. (Also in the workers' source: it uses nothing around it.)
   */
  function jit_table(table, refreshed) {
    const functions = new Map();
    let last = 0;
    return {
      set(slot, f) {
        table.set(slot, f);
        if (refreshed) functions.set(slot, f);
      },
      refresh() {
        if (!refreshed || performance.now() - last < 500) return;
        for (const [slot, f] of functions) table.set(slot, f);
        last = performance.now();
      },
    };
  }

  /** Whether WebAssembly has vector instructions here: a module with one is valid */
  function has_simd() {
    return WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1, 96, 0, 1, 123, 3, 2, 1, 0, 10, 10, 1, 8, 0, 65, 0, 253, 15, 253, 98, 11]));
  }

  /** What the options say about compiling, for `jit_table` and `jit_setup`: the page's CPU and each worker's */
  function jit_settings(o) {
    return {
      on: !!o.jit,
      threshold: o.jit_threshold | 0,
      link: o.jit ? jit_links(o.jit_link) : NO_LINKS,
      refresh: jit_refreshes(o.jit_refresh),
      merge: o.jit_merge !== false,
      large_tables: o.jit_large_tables !== false,
      hints: o.jit_hints !== false,
      compact: o.jit_compact !== false,
      simd: o.jit_simd !== false && has_simd(),
      sqrt: o.jit_sqrt !== false,
      smp_stores: o.jit_smp_stores !== false,
      long_runs: o.long_runs !== false,
      large_tlb: o.large_tlb !== false,
      write_filter: o.write_filter !== false,
    };
  }

  /**
   * Has a CPU compile as `settings` say, and gives the modules it compiles what they import from it.
   * (Also in the workers' source: it uses nothing around it.)
   */
  function jit_setup(exports, imports, settings) {
    for (const name of ["read", "write", "flags", "interp", "fp3", "crypto"]) {
      imports["armless_jit_" + name] = exports["armless_jit_" + name];
    }
    // (on unless turned off)
    if (!settings.large_tables) exports.armless_jit_large_tables(0);
    if (!settings.hints) exports.armless_jit_hints(0);
    if (!settings.compact) exports.armless_jit_compact(0);
    if (!settings.simd) exports.armless_jit_simd(0);
    if (!settings.sqrt) exports.armless_jit_sqrt(0);
    if (!settings.smp_stores) exports.armless_jit_smp_stores(0);
    if (!settings.long_runs) exports.armless_long_runs(0);
    if (!settings.large_tlb) exports.armless_large_tlb(0);
    if (!settings.write_filter) exports.armless_write_filter(0);
    exports.armless_jit_link(settings.link);
    exports.armless_jit_merge(settings.merge ? 1 : 0);
    exports.armless_jit_config(settings.on ? 1 : 0, settings.threshold);
  }

  function worker_source() {
    return "var node_port = typeof self === 'undefined' ? require('worker_threads').parentPort : null;\n" +
      bytes_at.toString() + "\n" + jit_table.toString() + "\n" + jit_setup.toString() + "\n(" + vcpu_worker.toString() + ")(node_port);\n";
  }

  async function spawn_worker(on_message) {
    if (IS_NODE) {
      const { Worker } = await node_import("node:worker_threads");
      const w = new Worker(worker_source(), { eval: true });
      w.on("message", on_message);
      w.on("error", (e) => on_message({ t: "error", msg: String(e && e.stack || e) }));
      return { post: (m) => w.postMessage(m), terminate: () => w.terminate() };
    }
    const url = URL.createObjectURL(new Blob([worker_source()], { type: "text/javascript" }));
    const w = new Worker(url);
    w.onmessage = (e) => on_message(e.data);
    w.onerror = (e) => on_message({ t: "error", msg: String(e && e.message || e) });
    return { post: (m) => w.postMessage(m), terminate: () => w.terminate() };
  }

  // ------------------------------------------------------------ connections

  /** A TCP connection between the guest and this page. */
  class Connection extends Emitter {
    constructor(vm, id, host, port) {
      super();
      this.vm = vm;
      this.id = id;
      /** The name (or address) the guest connected to, and the port */
      this.host = host;
      this.port = port;
      this.sport = port; // v86 name
      this.state = "new"; // new | open | closed
      this.decided = false;
      this.held = false;
    }
    /** Decide later: the guest's SYN waits until accept() or refuse(). */
    hold() {
      if (this.decided) return;
      this.decided = true;
      this.held = true;
    }
    accept() {
      if (this.state === "closed" || (this.decided && !this.held)) return;
      this.decided = true;
      this.held = false;
      this.state = "open";
      this.vm._call("armless_tcp_accept", this.id);
      this.vm._poke();
    }
    refuse() {
      if (this.state === "closed" || (this.decided && !this.held)) return;
      this.decided = true;
      this.held = false;
      this.state = "closed";
      this.vm._call("armless_tcp_refuse", this.id);
      this.vm._conns.delete(this.id);
      this.vm._poke();
    }
    write(data) {
      if (this.state === "closed") return;
      const bytes = typeof data === "string" ? utf8.encode(data) : new Uint8Array(data);
      for (let i = 0; i < bytes.length; i += 1 << 20) {
        const part = bytes.subarray(i, i + (1 << 20));
        this.vm._with_bytes(part, (p, n) => this.vm._call("armless_tcp_send", this.id, p, n));
      }
      // A guest waiting for this (in user mode, asleep until its next deadline) runs now
      this.vm._poke();
    }
    /** Resolves once the guest has taken most of what was written. */
    async drain() {
      while (this.state !== "closed" && this.vm._call("armless_tcp_buffered", this.id) > TCP_BACKLOG) await sleep(5);
    }
    /** Close our side (after what was written). */
    close() {
      if (this.state === "closed") return;
      this.vm._call("armless_tcp_close", this.id);
      this.vm._poke();
    }
    abort() {
      if (this.state === "closed") return;
      this.state = "closed";
      this.vm._call("armless_tcp_abort", this.id);
      this.vm._conns.delete(this.id);
      this.emit("close");
    }
  }

  // -------------------------------------------------------------- web relay

  // The guest's connections to ports 80 and 443 end inside the machine (HTTPS terminated with
  // the site's CA); what comes out is a request to make or a WebSocket to open, done here with
  // the page's own fetch() and WebSocket.

  const HTTP_SKIP = /^(content-encoding|content-length|transfer-encoding|keep-alive|connection)$/i;
  // How a request for a range goes: past the browser's HTTP cache, to the server. Chrome answers a
  // range from a cached response the server compressed by the compressed bytes' length
  // (Content-Range: bytes 0-0/3743 for a file of 11343) and hands back the decoded body, so a
  // client sizing a download by it (Ollama) wrote only the first 3743 bytes. A server doesn't
  // compress the range it sends, so its answer is in the body's own bytes.
  const RANGE_CACHE = "no-store";

  function web_options(network) {
    const o = typeof network === "object" && network ? network : {};
    return {
      fetch: o.fetch || ((...a) => fetch(...a)),
      WebSocket: o.WebSocket || globalThis.WebSocket,
      // Pages on https:// may not fetch http:// (nor open ws://): ask for the same over TLS
      upgrade_https: o.upgrade_https ?? (typeof location !== "undefined" && location.protocol === "https:"),
      tls: o.tls,
      // Guest TCP destinations carried over a WebSocket: [{ host?, port, url }]
      tunnels: (o.tunnels || []).map((t) => ({ ...t, host: t.host?.toLowerCase() })),
      // What the guest's requests and WebSockets may reach: `allow({ url, host, port, kind })`
      // (true, false or a promise of one) decides alone; otherwise private, loopback and
      // link-local destinations are refused unless `allow_private`.
      // In a browser fetch() follows redirects out of sight: `allow` can't stop the request a
      // redirect makes, only (asked again, with where it ended) keep the answer from the guest
      allow: typeof o.allow === "function" ? o.allow : null,
      allow_private: !!o.allow_private,
    };
  }

  // ------------------------------------------------- what the guest may reach

  // A server-side runtime (Node, Bun, Deno): no browser stands between the guest and the host's
  // network, and fetch() there hands back redirects instead of following them out of sight
  const SERVER_SIDE = !!globalThis.process?.versions?.node || typeof globalThis.Deno !== "undefined";

  function v4_private(a, b, c) {
    return a === 0 || a === 10 || a === 127 || a >= 224 // this network, private, loopback, multicast, reserved
      || a === 100 && (b & 0xc0) === 64 // carrier-grade NAT
      || a === 169 && b === 254 // link-local, cloud metadata
      || a === 172 && (b & 0xf0) === 16
      || a === 192 && b === 168
      || a === 192 && b === 0 && c === 0
      || a === 198 && (b & 0xfe) === 18; // benchmarking: local proxies' fake addresses
  }

  /** The eight 16-bit groups of an IPv6 address (no brackets, no zone), or null. */
  function v6_groups(h) {
    let tail = null;
    const v4 = h.match(/^(.*:)(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
    if (v4) {
      const b = v4.slice(2).map(Number);
      if (b.some((x) => x > 255)) return null;
      h = v4[1] + "0:0";
      tail = [b[0] << 8 | b[1], b[2] << 8 | b[3]];
    }
    const halves = h.split("::");
    if (halves.length > 2) return null;
    const part = (x) => (x === "" ? [] : x.split(":").map((g) => (/^[0-9a-f]{1,4}$/i.test(g) ? parseInt(g, 16) : NaN)));
    const head = part(halves[0]);
    const rest = halves.length === 2 ? part(halves[1]) : [];
    const fill = halves.length === 2 ? 8 - head.length - rest.length : 0;
    if (fill < 0) return null;
    const g = [...head, ...new Array(fill).fill(0), ...rest];
    if (g.length !== 8 || g.some(Number.isNaN)) return null;
    if (tail) g.splice(6, 2, ...tail);
    return g;
  }

  /**
   * Whether a host is private: loopback, private, link-local or multicast, `localhost`, or an
   * IPv6 form that carries such an IPv4 address. `host` is a URL's hostname (IPv4 in dotted
   * form whatever shorthand the guest wrote, IPv6 in brackets) or an address a lookup gave.
   */
  function private_host(host) {
    let h = String(host).toLowerCase().replace(/\.$/, "");
    if (h.startsWith("[") && h.endsWith("]")) h = h.slice(1, -1);
    h = h.replace(/%.*$/, "");
    if (h === "" || h === "localhost" || h.endsWith(".localhost")) return true;
    const v4 = h.match(/^(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
    if (v4) {
      const b = v4.slice(1).map(Number);
      return b.some((x) => x > 255) || v4_private(b[0], b[1], b[2]);
    }
    if (!h.includes(":")) return false; // a name
    const g = v6_groups(h);
    if (!g) return true; // no address anyone should be dialling
    const low = () => v4_private(g[6] >> 8, g[6] & 0xff, g[7] >> 8);
    const zero = (from, to) => g.slice(from, to).every((x) => x === 0);
    return zero(0, 8) // unspecified
      || zero(0, 7) && g[7] === 1 // loopback
      || (g[0] & 0xfe00) === 0xfc00 // unique local
      || (g[0] & 0xffc0) === 0xfe80 || (g[0] & 0xffc0) === 0xfec0 // link- and site-local
      || (g[0] & 0xff00) === 0xff00 // multicast
      || zero(0, 5) && (g[5] === 0xffff || g[5] === 0) && low() // IPv4-mapped and -compatible
      || g[0] === 0x64 && g[1] === 0xff9b && (g[2] === 1 || zero(2, 6) && low()) // NAT64
      || g[0] === 0x2002 && v4_private(g[1] >> 8, g[1] & 0xff, g[2] >> 8) // 6to4
      || g[0] === 0x2001 && g[1] === 0; // Teredo
  }

  /**
   * Why the guest may not reach `url` (a request's or WebSocket's, as it will be made), or null
   * if it may. `kind` is "http" or "websocket".
   */
  async function egress_refusal(o, url, kind) {
    let u;
    try {
      u = new URL(url);
    } catch {
      return `${url} is not a URL`;
    }
    const host = u.hostname.replace(/^\[|\]$/g, "");
    const secure = u.protocol === "https:" || u.protocol === "wss:";
    const port = u.port ? Number(u.port) : secure ? 443 : 80;
    if (o.allow) {
      let ok = false;
      try {
        ok = await o.allow({ url: u.href, host, port, kind });
      } catch { /* refused */ }
      return ok ? null : `${u.host} is not allowed for the guest`;
    }
    if (o.allow_private) return null;
    // The page's own origin: what the page serves, the guest may have too (without the
    // visitor's cookies, which are never sent)
    if (!SERVER_SIDE && typeof location !== "undefined"
      && location.origin === `${secure ? "https" : "http"}://${u.host}`) return null;
    if (private_host(u.hostname)) return `${host} is a private address: not reachable from the guest`;
    // A name, where no browser stands in the way: what it resolves to. (fetch() looks it up
    // again, so a name whose answer changes in between gets past this: a host that must be sure
    // runs the native host, whose Egress dials only the addresses it checked, or sets `allow`.)
    const dns = SERVER_SIDE && !host.includes(":") && !/^[\d.]+$/.test(host)
      ? globalThis.process?.getBuiltinModule?.("node:dns") : null;
    if (dns) {
      try {
        const found = await dns.promises.lookup(host, { all: true });
        const bad = found.find((a) => private_host(a.address));
        if (bad) return `${host} is a private address (${bad.address}): not reachable from the guest`;
      } catch { /* fetch() reports a name that doesn't resolve */ }
    }
    return null;
  }

  function tunnel_for(tunnels, host, port) {
    host = host.toLowerCase();
    return tunnels.find((t) => t.port === port && (t.host == null || t.host === host));
  }

  /** Ends what the page does for one of the guest's requests or WebSockets. */
  function end_web(w) {
    w.abort?.abort();
    if (w.socket && w.socket.readyState <= 1) w.socket.close();
  }

  function read_str(dv, bytes, at) {
    const n = dv.getUint32(at, true);
    return [new TextDecoder().decode(bytes.subarray(at + 4, at + 4 + n)), at + 4 + n];
  }

  // ---------------------------------------------------------------- Armless

  class Armless extends Emitter {
    constructor(options) {
      super();
      this.options = options = { memory_mb: 512, cpus: 1, console: true, jit: true, autostart: true, ...options };
      // The GPU is reached over the network card: with no network of its own the guest gets out nowhere
      if (options.gpu && !options.network) options.network = { allow: () => false };
      this.cpus = options.cpus | 0 || 1;
      // The CPUs are to run (they may be held still by a save or a restore: see _exclusive)
      this.running = false;
      this.stopped = false;
      this.destroyed = false;
      // A CPU trapped: the machine can't run, be saved or restored
      this.crashed = false;
      // A restore failed part way: the machine can't run until one succeeds
      this._partial = false;
      this._held = false;
      this._queue = Promise.resolve();
      // Running a program with no kernel (the `user` or `user_state` option)
      this.user = false;
      // Its exit code, for once its workers are gone (several CPUs)
      this._exit_code = -1;
      this._conns = new Map();
      this._blobs_in_flight = new Set();
      this._workers = [];
      // With several CPUs: what each worker's time went on, and how late their events reached this thread
      this._stats = null;
      this._event_delay = { count: 0, ms: 0, max_ms: 0 };
      this._timer = null;
      this._interval = null;
      this._draining = false;
      this.ready = this._init().catch((e) => {
        // What fails because destroy() came first is no one's error
        if (this.destroyed) return this;
        this.emit("error", e);
        throw e;
      });
    }

    // -------------------------------------------------------------- set up

    async _init() {
      const o = this.options;
      const smp = this.cpus > 1;
      const user = !!(o.user || o.user_state);
      if (smp && typeof SharedArrayBuffer === "undefined") {
        throw new Error("armless: several CPUs need SharedArrayBuffer (a cross-origin isolated page)");
      }
      if (o.gpu && !root.ArmlessGPU) throw new Error("armless: the gpu option needs armless-gpu.js, loaded before the machine is made");
      const src = smp ? (o.wasm_smp || String(o.wasm || "armless.wasm").replace(/armless\.wasm$/, "armless-smp.wasm")) :
        (o.wasm || "armless.wasm");
      // (small files, wanted before anything gets hot)
      const extenders = Promise.allSettled((o.jit && o.extenders || []).map((x) => load(x.url ?? x)));
      this.module = await compile(src);
      if (this.destroyed) return this;
      this.table = new WebAssembly.Table({ element: "anyfunc", initial: TABLE_SIZE });
      const jit = jit_settings(o);
      this._jit_functions = jit_table(this.table, jit.refresh);
      const env = {
        __indirect_function_table: this.table,
        microtick: () => performance.now(),
        wall_clock_ms: () => Date.now(),
        host_notify: () => this._notified(),
        heap_release: () => {},
        jit_compile: (slot, ptr, len) => this._jit_compile(slot, ptr, len),
      };
      if (smp) {
        // Room above guest RAM for the machine's own data (cached files, JIT, ...)
        const pages = Math.min(65536, Math.ceil((o.memory_mb + 1024) * 16));
        this.memory = new WebAssembly.Memory({ initial: 256, maximum: pages, shared: true });
        env.memory = this.memory;
      }
      this.instance = await WebAssembly.instantiate(this.module, { env });
      if (this.destroyed) return this;
      const e = this.exports = this.instance.exports;
      if (!smp) this.memory = e.memory;
      if (e.__wasm_init_tls) {
        e.__wasm_init_tls(e.armless_alloc_aligned(e.__tls_size.value, e.__tls_align.value));
      }

      // RAM past 3 GiB goes on above 4 GiB, in memories of its own (4 GiB each)
      const banks = e.armless_banks_needed ? e.armless_banks_needed(o.memory_mb) : 0;
      if (banks) await this._make_banks(banks, smp);
      if (this.destroyed) return this;

      const flags = (o.console !== false ? DEV_CONSOLE : 0) | (o.filesystem ? DEV_FS : 0) | (o.network ? DEV_NET : 0)
        | (o.free_page_reporting ? DEV_BALLOON : 0);
      let mac = 0;
      if (o.mac) mac = this._copy_in(Uint8Array.from(o.mac.split(":").map((x) => parseInt(x, 16))));
      if (o.low_memory === false) e.armless_no_low_memory();
      if (e.armless_create(o.memory_mb, this.cpus, flags, mac) !== 0) throw new Error("armless: " + this._error());
      this._jit_imports = { m: this.memory, t: this.table };
      jit_setup(e, this._jit_imports, jit);
      if (o.debug) {
        // Off by default: samples of the memory, every few seconds and where it moves (see memory_report)
        this.debug = { samples: [] };
        this._debug_sample("created");
        this._debug_timer = setInterval(() => this._debug_sample("tick"), DEBUG_SAMPLE_MS);
      }
      // Decompressed file contents kept in this page (the guest caches what it uses itself)
      if (o.fs_cache_mb != null) e.armless_set_fs_cache(o.fs_cache_mb >>> 0);
      // What the guest's writes to the filesystem may keep in this page (no limit by default)
      if (o.fs_write_limit_mb != null) this.set_fs_write_limit(o.fs_write_limit_mb * 2 ** 20);
      // Pre-decoded instructions each CPU keeps, in MiB: what the interpreter runs from, and counts in what
      // to compile, so code whose pages don't fit is never compiled. (Several CPUs share one 4 GiB memory)
      if (e.armless_set_predecode) e.armless_set_predecode((o.predecode_mb ?? (this.cpus > 1 ? 24 : 64)) >>> 0);
      // Testing aid: every block is compiled before it first runs
      if (o.jit_sync) e.armless_jit_sync(1);
      this._jit_pending = new Set();
      // The machine is as right without them: one that can't be had or read only costs its head start
      for (const { value, reason } of await extenders) {
        if (this.destroyed) return this;
        try {
          if (!value) throw reason;
          this._with_bytes(value, (p, n) => {
            if (e.armless_extend(p, n) < 0) throw new Error(this._error());
          });
        } catch (err) {
          console.warn("armless: extender: " + (err && err.message || err));
        }
      }
      if (smp) e.armless_smp_host_cores(typeof navigator !== "undefined" && navigator.hardwareConcurrency || 0);
      if (smp && o.smp_policy != null) this.set_smp_policy(o.smp_policy);

      if (o.filesystem) {
        const fsj = o.filesystem.json ?? o.filesystem.basefs;
        const json = await (fsj?.url === undefined ? json_bytes(fsj) : load(fsj.url));
        if (this.destroyed) return this;
        this._with_bytes(json, (p, n) => {
          if (e.armless_fs_load(p, n) !== 0) throw new Error("armless: filesystem: " + this._error());
        });
      }

      if (o.gpu) {
        root.ArmlessGPU.attach(this, o.gpu === true ? {} : o.gpu);
        // (A restored machine has the driver it was saved with)
        if (o.filesystem && !o.initial_state) await this._vulkan_driver(o.gpu.driver, src);
        if (this.destroyed) return this;
      }

      // Fresh randomness for the guest (a new VM generation ID) and for TLS: after a restore,
      // whose state it replaces, and before a boot, which hands it to Linux as /chosen/rng-seed
      if (user && !e.armless_user_exec) throw new Error("armless: this build has no user mode");
      if (o.initial_state) {
        // (fetched with the snapshot; the machine starts without waiting for it)
        const profile = o.jit_profile && o.jit ? load(o.jit_profile.url ?? o.jit_profile) : null;
        profile?.catch(() => {});
        await this._restore(o.initial_state.url ?? o.initial_state);
        if (this.destroyed) return this;
        this._seed();
        if (o.user_state) await this._user_restore(o.user_state.url ?? o.user_state, o.user_asleep_ms);
        if (profile) this._take_profile(profile);
      } else {
        this._seed();
        if (o.user) await this._user_exec(o.user);
        else if (o.boot) await this._boot(o.boot);
      }
      if (this.destroyed) return this;
      if (o.network) {
        this._web_options = web_options(o.network);
        this._web = new Map();
        if (this._web_options.tls) {
          const json = await json_bytes(this._web_options.tls);
          if (this.destroyed) return this;
          this._with_bytes(json, (p, n) => {
            if (e.armless_tls(p, n) !== 0) throw new Error("armless: tls: " + this._error());
          });
        }
        this._interval = setInterval(() => this._call("armless_tick", performance.now()), 250);
      }
      this._drain();
      this.emit("ready");
      this.emit("emulator-loaded");
      if (o.autostart) this.run();
      return this;
    }

    /**
     * Puts the Vulkan driver the guest's programs need, for the C library they use, into its
     * filesystem before it starts. `driver` (the gpu option's) is { musl, gnu }, URLs or bytes, or
     * false for a guest that is to keep its own; else they are beside `wasm`. Without it the guest
     * still runs, and finds no GPU through Vulkan.
     */
    async _vulkan_driver(driver, wasm) {
      const e = this.exports;
      if (driver === false) return;
      if (!e.armless_guest_libc) throw new Error("armless: this armless.wasm is older than armless.js's gpu option");
      const libc = [null, "musl", "gnu"][e.armless_guest_libc()];
      if (!libc) return;
      const file = `armless-vulkan-${libc}.so.zst`;
      const beside = typeof wasm === "string" || wasm instanceof URL ? String(wasm).replace(/[^/?#]*(?=$|[?#])/, file) : file;
      try {
        const bytes = await load(driver?.[libc] ?? beside);
        if (this.destroyed) return;
        this._with_bytes(bytes, (p, n) => {
          if (e.armless_vulkan_driver(p, n) !== 0) throw new Error(this._error());
        });
      } catch (err) {
        if (!this.destroyed) console.warn(`armless: no Vulkan driver for the guest (${file}): ` + (err && err.message || err));
      }
    }

    /**
     * What this page's memory holds, as far as armless can tell it apart. The linear memory of a machine never shrinks
     * and the browser reports one number for the page, so a host that wants to know why it is big needs the pieces:
     *
     *   memory      bytes of the whole linear memory (what `memory.buffer.byteLength` says)
     *   guest_ram   the guest's RAM, and `guest_ram_at` where it starts in the memory
     *   heap        what the host side of the machine allocated: `live` bytes now, the `peak`, how much of `live` is in
     *               big blocks (`large`) and how much of it is freed blocks kept to be handed out again (`kept`)
     *   fs          what the 9p file system holds: the blobs it fetched (`cached_bytes` of at most `cache_limit`) and
     *               the files the guest wrote (`written_bytes`, in buffers made at `written_capacity` bytes)
     *   jit         blocks compiled and how many times the cache was flushed
     *   pages       with `scan` (the default), the 4 KiB pages of the memory that hold a non-zero byte, for the parts
     *               before the RAM, the RAM and after it. A page that was never written, or was given back (the big
     *               blocks that are freed are discarded to zeros), is zero, so this is the memory the machine really
     *               uses, as opposed to `memory`, which is only as far as it has grown. It reads the memory (a few ms
     *               for 100 MB).
     */
    memory_report({ scan = true } = {}) {
      const e = this.exports;
      if (!e.armless_mem_report) throw new Error("armless: this build has no memory report");
      const r = JSON.parse(new TextDecoder().decode(this._read_buf(e.armless_mem_report())));
      // The memory may have grown since the report was made: its size now
      r.memory = this.memory.buffer.byteLength;
      if (scan) {
        const buf = this.memory.buffer;
        const words = new Uint32Array(buf);
        const count = (from, to) => {
          let pages = 0, used = 0;
          for (let w = from >>> 2, end = to >>> 2; w < end; w += 1024, pages++) {
            const stop = Math.min(w + 1024, end);
            for (let i = w; i < stop; i++) {
              if (words[i] !== 0) { used++; break; }
            }
          }
          return { bytes: pages * 4096, used: used * 4096 };
        };
        const at = Math.min(r.guest_ram_at, r.memory), end = Math.min(r.guest_ram_at + r.guest_ram, r.memory);
        r.pages = { before_ram: count(0, at), guest_ram: count(at, end), after_ram: count(end, r.memory) };
      }
      if (r.smp) Object.assign(r.smp, this._smp_js());
      return r;
    }

    /**
     * With several CPUs, what they did and what their waits for one another cost: the CPUs'
     * instructions, each kind of wait (a TLB invalidation, the guest's WFE, a lock), how waiting
     * CPUs behave (`policy`) and what was learned (`slow_waits`), and, from the workers, where their
     * time went and how late their device events reached this thread. null with one CPU.
     */
    smp_report() {
      if (this.cpus < 2) return null;
      return this.memory_report({ scan: false }).smp ?? null;
    }

    _smp_js() {
      const s = this._stats;
      const workers = [];
      for (let i = 0; s && i < this.cpus; i++) {
        const w = s.subarray(i * STAT_WORDS, (i + 1) * STAT_WORDS);
        const round = (x) => Math.round(x * 10) / 10;
        workers.push({
          run_ms: round(w[STAT_RUN_MS]), idle_ms: round(w[STAT_IDLE_MS]), yield_ms: round(w[STAT_YIELD_MS]),
          slices: w[STAT_SLICES], idle_waits: w[STAT_IDLE_WAITS], events: w[STAT_EVENTS],
          yields: w[STAT_YIELDS], compiles: w[STAT_COMPILES],
        });
      }
      const d = this._event_delay;
      return {
        workers,
        event_delay: { count: d.count, ms: Math.round(d.ms * 10) / 10, max_ms: Math.round(d.max_ms * 10) / 10 },
      };
    }

    /**
     * How waiting CPUs behave: "adaptive" (the default: they spin a little, then give up their
     * thread now and then, and learn when the host has fewer cores free than it says) or
     * "spin-count" (as armless 0.12: spin a set number of times, more when the host reports more
     * cores than CPUs). Returns the policy before. Also the `smp_policy` option.
     */
    set_smp_policy(policy) {
      const e = this.exports;
      const n = SMP_POLICIES[policy];
      if (n === undefined) throw new Error(`armless: smp_policy is "adaptive" or "spin-count", not ${JSON.stringify(policy)}`);
      if (!e.armless_smp_policy || this.cpus < 2) return null;
      const before = e.armless_smp_policy(n);
      return Object.keys(SMP_POLICIES).find((k) => SMP_POLICIES[k] === before) ?? null;
    }

    /**
     * Holds what the guest's writes to the filesystem keep in this page to `bytes` more than they
     * keep now (null or negative: no limit, the default): a write past it fails in the guest. The
     * limit stays across restores. Also the `fs_write_limit_mb` option.
     */
    set_fs_write_limit(bytes) {
      const e = this.exports;
      if (!e.armless_set_fs_write_limit) throw new Error("armless: this build has no filesystem write limit");
      if (e.armless_set_fs_write_limit(bytes ?? -1) !== 0) throw new Error("armless: " + this._error());
    }

    /** A sample of the memory without the scan (cheap), when `debug` is on: kept in `this.debug.samples`, the last 400. */
    _debug_sample(label) {
      if (!this.debug) return;
      let r;
      try { r = this.memory_report({ scan: false }); } catch { return; }
      const s = { t: Math.round(performance.now()), label, memory: r.memory, heap: r.heap, fs: r.fs };
      const samples = this.debug.samples;
      samples.push(s);
      if (samples.length > DEBUG_SAMPLES) samples.splice(0, samples.length - DEBUG_SAMPLES);
      this.emit("memory", s);
    }

    async _restore(src) {
      const e = this.exports;
      let begun = false;
      // The first bytes, kept until there are enough to tell zstd from not: a network's first
      // chunk can be shorter than zstd's magic number
      let head = new Uint8Array(0);
      const file = typeof src === "string" ? src : "initial_state";
      const feed = (bytes) => this._with_bytes(bytes, (p, n) => {
        if (e.armless_state_feed(p, n) !== 0) throw new Error("armless: snapshot: " + this._error());
      });
      const begin = () => {
        begun = true;
        const zstd = head[0] === 0x28 && head[1] === 0xb5 && head[2] === 0x2f && head[3] === 0xfd;
        e.armless_state_begin(zstd ? 1 : 0);
        // From here the machine may be part old, part new, until armless_state_finish
        this._partial = true;
        feed(head);
      };
      await stream(src, (chunk) => {
        if (this.destroyed) throw new Error("armless: destroyed");
        if (begun) return feed(chunk);
        const joined = new Uint8Array(head.length + chunk.length);
        joined.set(head);
        joined.set(chunk, head.length);
        head = joined;
        if (head.length >= 4) begin();
      }, (loaded, total) => {
        this.emit("progress", { file, loaded, total });
        this.emit("download-progress", { file_name: file, loaded, total, lengthComputable: total > 0 });
      });
      if (!begun) begin();
      if (e.armless_state_finish() !== 0) throw new Error("armless: snapshot: " + this._error());
      this._partial = false;
      this._debug_sample("restored");
    }

    async _boot(boot) {
      const e = this.exports;
      const cmdline = utf8.encode(boot.cmdline || "console=ttyS0");
      if (boot.raw) {
        // A bare-metal binary at `addr` (tests)
        const bin = await load(boot.raw.url ?? boot.raw);
        if (this._with_bytes(bin, (p, n) => e.armless_boot_raw(p, n, boot.addr ?? 0x200000)) !== 0) {
          throw new Error("armless: boot: " + this._error());
        }
        return;
      }
      if (boot.kernel) {
        const kernel = await load(boot.kernel.url ?? boot.kernel);
        const initrd = boot.initrd ? await load(boot.initrd.url ?? boot.initrd) : new Uint8Array(0);
        const k = this._copy_in(kernel), rd = this._copy_in(initrd), c = this._copy_in(cmdline);
        const r = e.armless_boot_linux(k, kernel.length, rd, initrd.length, c, cmdline.length);
        e.armless_free(k, kernel.length); e.armless_free(rd, initrd.length); e.armless_free(c, cmdline.length);
        if (r !== 0) throw new Error("armless: boot: " + this._error());
        return;
      }
      // The kernel and initrd under /boot in the filesystem
      for (;;) {
        const r = this._with_bytes(cmdline, (p, n) => e.armless_boot_from_fs(p, n));
        if (r === 0) return;
        if (r < 0) throw new Error("armless: boot: " + this._error());
        this._drain();
        await this._blobs_settled();
        if (this.destroyed) return;
      }
    }

    async _blobs_settled() {
      while (this._blobs_in_flight.size) await sleep(5);
    }

    // ------------------------------------------------------------ user mode

    /**
     * Calls `start` with argv, env and cwd as the machine takes them, again each time the files it
     * asked for have come. It returns -1 on failure, -2 while files are on their way, else (the
     * result of this) what it started. `what` it is for begins the errors.
     */
    async _start_program(what, argv, env, cwd, start) {
      // argv and env as lists of NUL-terminated items (one with a NUL in it would be two: execve
      // can't pass one either)
      const list = (items) => {
        const s = items.map(String);
        if (s.some((x) => x.includes("\0"))) throw new Error(`armless: ${what}: a NUL in an argument or variable`);
        return utf8.encode(s.map((x) => x + "\0").join(""));
      };
      const parts = [list(argv), list(env || []), utf8.encode(cwd || "/")];
      const ptrs = parts.map((b) => this._copy_in(b));
      try {
        for (;;) {
          const r = Number(start(ptrs[0], parts[0].length, ptrs[1], parts[1].length, ptrs[2], parts[2].length));
          if (r >= 0) return r;
          if (r === -1) throw new Error(`armless: ${what}: ` + this._error());
          this._drain();
          await this._blobs_settled();
        }
      } finally {
        ptrs.forEach((p, i) => this.exports.armless_free(p, parts[i].length));
      }
    }

    /**
     * Start a program from the filesystem with no kernel: { argv, env, cwd, cols, rows, plain_std, hostname,
     * reap_orphans }. `plain_std` gives it the standard streams of a container without a terminal (stdin reads end of
     * file, stdout and stderr are no terminal); `hostname` is what uname says (default "armless").
     */
    async _user_exec(user) {
      const e = this.exports;
      const argv = typeof user.argv === "string" ? [user.argv] : user.argv || [];
      if (!argv.length) throw new Error("armless: user mode needs a program (user.argv)");
      if (user.reap_orphans && !e.armless_user_reap_orphans) throw new Error("armless: this build cannot reap orphans");
      const name = utf8.encode(user.hostname || "");
      if ((user.plain_std && !e.armless_user_plain_std) || (name.length && !e.armless_user_hostname)) {
        throw new Error("armless: this build has no exec options");
      }
      try {
        // The exec options stay set while its executable and loader are fetched
        if (user.plain_std) e.armless_user_plain_std(1);
        if (name.length) {
          const at = e.armless_user_hostname(name.length);
          if (!at) throw new Error("armless: user mode: " + this._error());
          // read the memory after the call: it may have grown
          bytes_at(this.memory, at, name.length).set(name);
        }
        await this._start_program("user mode", argv, user.env, user.cwd, (...args) => {
          const r = e.armless_user_exec(...args);
          return r > 0 ? -2 : r; // 1: its files are on their way
        });
      } finally {
        // Back to the defaults however it ended (a fetch that failed leaves them set otherwise)
        if (e.armless_user_plain_std) e.armless_user_plain_std(0);
        if (e.armless_user_hostname) e.armless_user_hostname(0);
      }
      this.user = true;
      if (user.reap_orphans) e.armless_user_reap_orphans(1);
      e.armless_user_resize(user.cols || 80, user.rows || 24);
    }

    /**
     * The process of a snapshot, on the machine `initial_state` restored (URL or bytes). `asleep_ms`
     * is how long it was saved for: its clocks go on by that much, and what was due in it is due now.
     */
    async _user_restore(src, asleep_ms = 0) {
      const file = typeof src === "string" ? src : "user_state";
      const bytes = await load(src, (loaded, total) => this.emit("progress", { file, loaded, total }));
      this.exports.armless_user_asleep_ms(asleep_ms ?? 0);
      if (this._with_bytes(bytes, (p, n) => this.exports.armless_user_restore(p, n)) !== 0) {
        throw new Error("armless: user state: " + this._error());
      }
      this.user = true;
    }

    /** User mode: run the program a slice, and come back when it has more to do. */
    _user_slice() {
      const e = this.exports;
      const result = e.armless_user_run(USER_SLICE_MS);
      this._user_waiting = result === 1;
      this._drain();
      this._spawn_events();
      if (result === 0) {
        this._user_idle = false;
        return this._schedule(0);
      }
      if (result === 1) {
        const w = e.armless_user_wake_ms();
        // Waiting for input, not sleeping or waiting for files on their way: said once until it
        // runs again
        if (!this._user_idle && e.armless_user_waiting_for_input()) {
          this._user_idle = true;
          this.emit("idle");
        }
        return this._schedule(this._poked ? 0 : w < 0 ? USER_IDLE_MS : Math.min(USER_IDLE_MS, w - performance.now()));
      }
      if (result === 2) return this._stopped(2, { reason: "exit", code: e.armless_user_exit_code() });
      this._stopped(5, { reason: "fault", message: this._error() });
    }

    /** User mode on several CPUs: what a worker had to say (as `_user_slice` says it after a slice). */
    _user_events() {
      const e = this.exports;
      this._spawn_events();
      this._user_waiting = e.armless_user_all_idle() !== 0;
      if (!this._user_waiting) this._user_idle = false;
      else if (!this._user_idle && e.armless_user_waiting_for_input()) {
        this._user_idle = true;
        this.emit("idle");
      }
    }

    /**
     * User mode: what the program is doing. state: "running", "idle" (every thread waits:
     * `waiting_for_input` says whether for input (a REPL at its prompt) rather than only for time,
     * `waiting_on_blobs` whether on files being fetched, `wake_ms` is the performance.now() time
     * of its next deadline or -1), "exited" (with `code`) or "fault".
     */
    get user_status() {
      if (!this.user) return null;
      const e = this.exports;
      const code = e.armless_user_exit_code(), smp = this.cpus > 1;
      const waiting = smp ? e.armless_user_all_idle() !== 0 : this._user_waiting;
      if (this.stopped) return code >= 0 ? { state: "exited", code } : { state: "fault" };
      return {
        state: waiting ? "idle" : "running",
        waiting_for_input: e.armless_user_waiting_for_input() !== 0,
        waiting_on_blobs: e.armless_user_waiting_on_blobs() !== 0,
        wake_ms: !waiting ? -1 : smp ? e.armless_user_all_wake_ms() : e.armless_user_wake_ms(),
      };
    }

    /** User mode: end the program's input (its reads past what is left return 0). */
    close_input() {
      if (!this.user) return;
      this.exports.armless_user_close_input();
      this._poke();
    }

    /** User mode: a signal for the program, as kill(2) sends it (default 2, SIGINT: what Ctrl-C
     *  raises from the terminal, for a stop button that doesn't go through it). */
    kill(sig = 2) {
      if (!this.user) return;
      this.exports.armless_user_kill(sig);
      this._poke();
    }

    /**
     * User mode: the process's state (uncompressed). It goes with the machine's (save_state_pieces,
     * save_state) as `user_state` goes with `initial_state`, and has the bytes of a native host's
     * Process::save. Take both while the machine is stopped. Refused while a process started with
     * spawn() is held (not released): a snapshot keeps no host end of a job's pipes.
     */
    async save_process() {
      await this.ready;
      return this._exclusive(() => {
        if (!this.user) throw new Error("armless: no user-mode process");
        const e = this.exports;
        const n = e.armless_user_save();
        if (n === 0) throw new Error("armless: " + this._error());
        return this._read_buf(n);
      });
    }

    /**
     * User mode: start a process beside the program, as `Process::spawn` does natively: `{ argv, env, cwd }`
     * (`argv[0]` is found by PATH from `env` when it has no slash; `cwd` defaults to "/"). It runs as root, in a
     * session of its own with no parent, while the machine runs (run(); a stopped machine runs nothing), with
     * pipes for stdin, stdout and stderr the returned job holds the other ends of:
     *
     *   job.pid
     *   job.write(bytesOrString)  true if accepted, false once its stdin is gone (closed, or the job released)
     *   job.closeInput()          its reads past what is written return 0
     *   job.poll()                what it printed since the last poll: { stdout, stderr: Uint8Array, exit }, exit
     *                             being null while it runs, else 0..255 (128 + the signal for one a signal ended).
     *                             Throws once the job is released. The machine emits "spawn-output" ({ pid }) once
     *                             when a job has something to poll (output, or its end), until it is polled.
     *   job.kill(sig = 15)        a signal for its process group: it and what it started
     *   job.release()             done with it: its pipes let go and, once it ended, the process taken away
     *
     * Its program's files that the filesystem hasn't got yet are fetched first, as for `user`. Throws when the
     * machine isn't in user mode or the build has no spawn.
     */
    async spawn({ argv, env = [], cwd = "/" } = {}) {
      await this.ready;
      if (!this.user) throw new Error("armless: spawn needs user mode");
      const e = this.exports;
      if (!e.armless_user_spawn) throw new Error("armless: this build has no spawn");
      argv = typeof argv === "string" ? [argv] : argv || [];
      if (!argv.length) throw new Error("armless: spawn needs a program (argv)");
      const pid = await this._start_program("spawn", argv, env, cwd, (...args) => e.armless_user_spawn(...args));
      this._poke();
      return this._job(pid);
    }

    /** Spawned jobs with something to poll, said once each until polled: "spawn-output" ({ pid }). */
    _spawn_events() {
      const e = this.exports;
      if (!this._jobs?.size || !e.armless_user_spawn_pending) return;
      const n = e.armless_user_spawn_pending();
      if (!n) return;
      const v = new DataView(this._read_buf(n).buffer);
      for (let i = 0; i + 8 <= n; i += 8) {
        const pid = Number(v.getBigInt64(i, true));
        const job = this._jobs.get(pid);
        if (job && !job.notified) {
          job.notified = true;
          this.emit("spawn-output", { pid });
        }
      }
    }

    _job(pid) {
      const vm = this;
      const big = BigInt(pid);
      let released = false;
      const state = { notified: false };
      (this._jobs ??= new Map()).set(pid, state);
      return {
        pid,
        write(data) {
          if (released) return false;
          const b = typeof data === "string" ? utf8.encode(data) : data;
          const ok = vm._with_bytes(b, (p, n) => vm.exports.armless_user_spawn_input(big, p, n)) !== 0;
          vm._poke();
          return ok;
        },
        closeInput() {
          if (released) return;
          vm.exports.armless_user_spawn_close_input(big);
          vm._poke();
        },
        poll() {
          const e = vm.exports;
          if (released || e.armless_user_spawn_poll(big) < 0) throw new Error(`armless: spawn: process ${pid} is released or unknown`);
          const stdout = vm._read_buf(e.armless_user_spawn_stdout());
          const stderr = vm._read_buf(e.armless_user_spawn_stderr());
          state.notified = false;
          const code = e.armless_user_spawn_exit();
          // (A writer that was waiting on a full pipe goes on)
          if (stdout.length || stderr.length) vm._poke();
          return { stdout, stderr, exit: code < 0 ? null : code };
        },
        kill(sig = 15) {
          if (released) return;
          vm.exports.armless_user_spawn_kill(big, sig);
          vm._poke();
        },
        release() {
          if (released) return;
          released = true;
          vm._jobs.delete(pid);
          vm.exports.armless_user_spawn_release(big);
          vm._poke();
        },
      };
    }

    // ------------------------------------------------------------ running

    /** Start (or continue) running the machine. */
    run() {
      // (During a restore the machine is partial and held: it runs once the restore succeeds)
      if (this.running || this.stopped || (this._partial && !this._held)) return;
      this.running = true;
      // Held still by a save or a restore: it starts them when it is done
      if (!this._held) this._start();
      this.emit("emulator-started");
      this.emit("started");
    }

    /** Pause the machine (it can be continued with run()). */
    async stop() {
      if (this.destroyed || this.crashed) return;
      this.running = false;
      this._cancel();
      if (this.cpus === 1) return;
      // Several CPUs: resolves once each has parked (after a save or a restore under way)
      try {
        await this._exclusive(() => {});
      } catch (e) {
        if (!this.destroyed && !this.crashed) throw e;
      }
    }

    _start() {
      if (this.cpus > 1) this._start_workers().catch((e) => this._fail(e));
      else {
        this._schedule(0);
        this._prewarm();
      }
    }

    /**
     * Runs `fn` with the CPUs held still, one at a time: saves, restores and pauses never overlap.
     * The CPUs go on afterwards if they are to run then (`running`, as run() and stop() left it).
     */
    _exclusive(fn) {
      const alive = () => {
        if (this.destroyed) throw new Error("armless: destroyed");
        if (this.crashed) throw new Error("armless: the machine has crashed");
      };
      const done = this._queue.then(async () => {
        alive();
        this._held = true;
        try {
          this._cancel();
          if (this.cpus > 1) await this._pause();
          alive();
          return await fn();
        } finally {
          this._held = false;
          if (this.running && !this.stopped && !this._partial) this._start();
        }
      });
      this._queue = done.then(() => {}, () => {});
      return done;
    }

    /** A CPU trapped (or the loader failed running it): the machine stops for good. */
    _fail(err) {
      if (this.crashed || this.destroyed) return;
      this.crashed = true;
      this._halt();
      const message = String(err && err.message || err);
      this.emit("error", err instanceof Error ? err : new Error(message));
      let pc;
      try {
        this._drain();
        pc = this.exports.armless_pc();
      } catch { /* the instance may be unusable */ }
      this.emit("stop", { reason: "fault", pc, message });
    }

    /** Nothing runs any more, for good. */
    _halt() {
      this.running = false;
      this.stopped = true;
      this._cancel();
      clearInterval(this._interval);
      clearInterval(this._debug_timer);
      if (this._ctrl) {
        Atomics.store(this._ctrl, CTRL_QUIT, 1);
        Atomics.notify(this._ctrl, CTRL_PAUSE);
      }
      // Terminated too: one may be spinning on a lock a crashed CPU holds
      for (const w of this._workers) w.terminate();
      this._workers = [];
      // The process's lock is one: the page would wait for it for ever. No process answers from here on
      if (this.cpus > 1 && this.user) {
        const none = Object.keys(this.exports).filter((k) => k.startsWith("armless_user_"))
          .map((k) => [k, () => (/_(run|exit|exec|spawn|poll|restore|wake_ms)$/.test(k) ? -1 : 0)]);
        this.exports = { ...this.exports, ...Object.fromEntries(none), armless_user_exit_code: () => this._exit_code };
      }
    }

    _cancel() {
      if (this._timer === null) return;
      // A posted message can't be taken back: _on_message ignores it once _timer moved on
      if (this._immediate === "message") {}
      else if (this._immediate) clearImmediate(this._timer);
      else clearTimeout(this._timer);
      this._timer = null;
    }

    // Browsers clamp nested setTimeout(0) to 4 ms, which left one CPU idle about a third of
    // the time between 10 ms slices. A posted message runs as soon as the page has handled
    // input and painted, with no clamp.
    _post_slice() {
      if (!this._channel) {
        this._channel = new MessageChannel();
        this._channel.port1.onmessage = ({ data }) => {
          if (this._timer === "message" && data === this._posted) this._slice();
        };
      }
      this._posted = (this._posted | 0) + 1;
      this._timer = "message";
      this._immediate = "message";
      this._channel.port2.postMessage(this._posted);
    }

    _schedule(delay) {
      if (!this.running || this._held || this.cpus > 1) return;
      this._cancel();
      if (delay <= 0 && typeof setImmediate === "function") {
        this._timer = setImmediate(() => this._slice());
        this._immediate = true;
      } else if (delay <= 0 && typeof MessageChannel === "function") {
        this._post_slice();
      } else {
        this._timer = setTimeout(() => this._slice(), Math.max(0, delay));
        this._immediate = false;
      }
      this._wake_at = performance.now() + Math.max(0, delay);
    }

    /** Something happened that the idle guest should see now. */
    _poke() {
      // In a slice (the machine's events are handled at its end): it chose how long to sleep before
      // this happened, so it doesn't
      if (this._slicing) this._poked = true;
      else if (this.cpus === 1 && this.running && this._wake_at > performance.now() + 1) this._schedule(0);
      else if (this.cpus > 1 && this.user) this.exports.armless_user_poke();
    }

    _slice() {
      this._timer = null;
      if (!this.running || this._held) return;
      this._jit_functions?.refresh();
      this._slicing = true;
      this._poked = false;
      try {
        this._run_slice();
      } catch (e) {
        this._fail(e);
      } finally {
        this._slicing = false;
      }
    }

    _run_slice() {
      if (this.user) return this._user_slice();
      const e = this.exports;
      const t0 = performance.now();
      let result;
      do {
        result = e.armless_run(BUDGET);
      } while (result === 0 && performance.now() - t0 < 10);
      this._drain();
      if (result === 0 && this.options.jit_sync && this._jit_pending.size) {
        Promise.all([...this._jit_pending]).then(() => this._schedule(0));
        return;
      }
      if (result === 0) return this._schedule(0);
      if (result === 1) {
        const w = e.armless_wake_ms();
        return this._schedule(this._poked ? 0 : w < 0 ? 100 : Math.min(100, w - performance.now()));
      }
      this._stopped(result);
    }

    _stopped(result, info) {
      this.running = false;
      this.stopped = true;
      const reason = STOP_REASONS[result] || "fault";
      // Let the last output out first
      this._drain();
      this.emit("stop", { reason, pc: this.exports.armless_pc(), ...info });
    }

    async _start_workers() {
      const e = this.exports;
      if (this._ctrl) {
        // Paused: continue
        Atomics.store(this._ctrl, CTRL_USER, this.user ? 1 : 0);
        Atomics.store(this._ctrl, CTRL_PAUSE, 0);
        Atomics.notify(this._ctrl, CTRL_PAUSE);
        return;
      }
      this._ctrl = new Int32Array(new SharedArrayBuffer(CTRL_WORDS * 4));
      this._ctrl[CTRL_USER] = this.user ? 1 : 0;
      this._stats = new Float64Array(new SharedArrayBuffer(this.cpus * STAT_WORDS * 8));
      this._give_profile();
      for (let i = 0; i < this.cpus; i++) {
        const stack = e.armless_alloc_aligned(STACK_SIZE, 16);
        const tls = e.armless_alloc_aligned(e.__tls_size.value, e.__tls_align.value);
        const w = await spawn_worker((msg) => this._worker_message(i, msg));
        // destroy() (or a crash) came while it started
        if (this.destroyed || this.crashed) return w.terminate();
        this._workers.push(w);
        w.post({
          module: this.module, memory: this.memory, index: i,
          stack_top: stack + STACK_SIZE, tls, ctrl: this._ctrl.buffer, stats: this._stats.buffer,
          time_origin: performance.timeOrigin, table_size: TABLE_SIZE,
          jit: jit_settings(this.options), budget: BUDGET, banks: this._banks || null,
          user_ms: this.options.user_slice_ms ?? USER_SLICE_MS,
        });
      }
    }

    // RAM above 4 GiB: `count` memories of up to 4 GiB each (shared with the vCPU workers if
    // `shared`), and the module the machine reaches them through, its functions in the table where
    // the machine calls them. A browser without WebAssembly's multi-memory can't compile that
    // module: the machine is then refused, as larger than it can hold.
    async _make_banks(count, shared) {
      const e = this.exports;
      const high = this.options.memory_mb * 2 ** 20 - 3 * 2 ** 30;
      const memories = [];
      for (let k = 0; k < count; k++) {
        const pages = Math.ceil(Math.min(2 ** 32, high - k * 2 ** 32) / 65536);
        memories.push(new WebAssembly.Memory({ initial: pages, maximum: pages, shared }));
      }
      const bytes = this._read_buf(e.armless_bank_module(count, shared ? 1 : 0));
      let module;
      try {
        module = await WebAssembly.compile(bytes);
      } catch {
        return;
      }
      const imports = { m0: this.memory };
      memories.forEach((m, i) => { imports["m" + (i + 1)] = m; });
      const fns = (await WebAssembly.instantiate(module, { e: imports })).exports;
      let functions = 0;
      while (fns["f" + functions]) functions++;
      const base = e.armless_set_banks(0);
      if (this.table.length < base + functions) this.table.grow(base + functions - this.table.length);
      for (let i = 0; i < functions; i++) this.table.set(base + i, fns["f" + i]);
      e.armless_set_banks(count);
      this._banks = { module, memories, base, count: functions };
    }

    _worker_message(i, msg) {
      switch (msg.t) {
        case "events": {
          // How long the message took to reach this thread: a device request waits that long
          if (msg.at != null) {
            const late = Math.max(0, performance.now() - msg.at);
            const d = this._event_delay;
            d.count++;
            d.ms += late;
            if (late > d.max_ms) d.max_ms = late;
          }
          this._drain();
          if (this.user) this._user_events();
          break;
        }
        case "log": console.warn(msg.msg); break;
        case "error": this._fail(new Error(msg.msg)); break;
        case "stop":
          if (this.user && !this.stopped && !this.destroyed) {
            // The program ended (every CPU says so): the others leave their loops
            Atomics.store(this._ctrl, CTRL_QUIT, 1);
            this._drain();
            this._spawn_events();
            if (msg.result === 2) {
              this._exit_code = this.exports.armless_user_exit_code();
              this._stopped(2, { reason: "exit", code: this._exit_code });
            } else this._stopped(5, { reason: "fault", message: msg.message });
          } else if (!this.stopped && !this.destroyed) {
            this.exports.armless_smp_stop();
            this._stopped(msg.result, { pc: msg.pc });
          }
          break;
      }
    }

    /** Park every vCPU worker between instruction slices. */
    async _pause() {
      const ctrl = this._ctrl;
      if (!ctrl) return;
      Atomics.store(ctrl, CTRL_PAUSE, 1);
      for (let i = 0; i < this.cpus; i++) {
        const wake = this.exports.armless_smp_wake_addr(i) >>> 0;
        Atomics.notify(new Int32Array(bytes_at(this.memory, wake, 4).buffer), wake >>> 2);
      }
      while (!this.destroyed && !this.crashed &&
        Atomics.load(ctrl, CTRL_PARKED) + Atomics.load(ctrl, CTRL_EXITED) < this.cpus) await sleep(1);
    }

    // --------------------------------------------------------- host input

    /** Type into the virtio console (hvc0): a string or bytes. Nothing is dropped. */
    console_input(data) {
      const bytes = typeof data === "string" ? utf8.encode(data) : new Uint8Array(data);
      if (this.user) this._user_idle = false;
      this._with_bytes(bytes, (p, n) => this._call(this.user ? "armless_user_input" : "armless_console_input", p, n));
      this._poke();
    }

    /** Tell the guest its console size. */
    console_resize(cols, rows) {
      this._call(this.user ? "armless_user_resize" : "armless_console_resize", cols, rows);
      this._poke();
    }

    serial_input(data) {
      const bytes = typeof data === "string" ? utf8.encode(data) : new Uint8Array(data);
      this._with_bytes(bytes, (p, n) => this._call("armless_serial_input", p, n));
      this._poke();
    }

    /** Hand the filesystem a blob before the guest asks (zstd or raw contents). */
    provide_blob(name, data) {
      const n = utf8.encode(name);
      const np = this._copy_in(n);
      try {
        this._with_bytes(new Uint8Array(data), (p, len) => this._call("armless_blob", np, n.length, p, len));
      } finally {
        this.exports.armless_free(np, n.length);
      }
      this._settle();
    }

    has_blob(name) {
      const n = utf8.encode(name);
      return this._with_bytes(n, (p, len) => this._call("armless_has_blob", p, len)) !== 0;
    }

    /** Open a TCP connection to the guest's `port`; "connect" or "close" follows. */
    connect(port) {
      const id = this._call("armless_tcp_connect", port);
      if (!id) throw new Error("armless: no network device");
      const conn = new Connection(this, id, "guest", port);
      conn.decided = true;
      this._conns.set(id, conn);
      this._poke();
      return conn;
    }

    /**
     * A snapshot of the machine (uncompressed), in pieces of about 1 MiB, in order: the machine
     * hands it out a piece at a time, so its memory (which never shrinks again) holds one piece
     * of it, not the whole, and a host that writes or compresses the pieces as it goes never
     * holds the whole either. The CPUs stay stopped while it is taken.
     */
    async save_state_pieces() {
      await this.ready;
      return this._exclusive(() => {
        if (this._partial) throw new Error("armless: snapshot: a restore failed, the machine is incomplete");
        const e = this.exports;
        // A machine built before the snapshot came in pieces: the one buffer
        if (!e.armless_save_begin) return [this._read_buf(e.armless_save_state())];
        this._debug_sample("save begins");
        if (e.armless_save_begin() !== 0) throw new Error("armless: snapshot: " + this._error());
        // No await until the last piece: nothing runs the machine in between
        const pieces = [];
        try {
          for (let n; (n = e.armless_save_next()) !== 0;) pieces.push(this._read_buf(n));
        } catch (err) {
          e.armless_save_abort();
          throw err;
        }
        this._debug_sample("save ends");
        return pieces;
      });
    }

    /** A snapshot of the machine (uncompressed), in one buffer (see save_state_pieces). */
    async save_state() {
      const pieces = await this.save_state_pieces();
      if (pieces.length === 1) return pieces[0];
      const state = new Uint8Array(pieces.reduce((n, p) => n + p.length, 0));
      let at = 0;
      for (let i = 0; i < pieces.length; i++) {
        state.set(pieces[i], at);
        at += pieces[i].length;
        pieces[i] = null; // each piece can go as soon as it is in
      }
      return state;
    }

    /**
     * Replace the machine's state with a snapshot (ArrayBuffer, bytes or URL), and in user mode the
     * process with `user_state`, saved with it (without one, no process runs: a kernel would).
     * `user_asleep_ms` is how long they were saved for (see `user_state` above).
     *
     * If it fails before the machine was touched (a snapshot that doesn't fit it), the machine
     * goes on as it was. If it fails later, part of the old state is gone: the machine stays
     * stopped, and run() does nothing until a restore succeeds.
     */
    async restore_state(src, { user_state, user_asleep_ms } = {}) {
      await this.ready;
      return this._exclusive(async () => {
        const was_partial = this._partial;
        try {
          // (the profile was of the state it was made with)
          this._profile = this._profile_bytes = null;
          this._prewarm_left = 0;
          if (this._ctrl) Atomics.store(this._ctrl, CTRL_PROFILE_DROPPED, 1);
          await this._restore(src);
          this._drop_connections();
          this._seed();
          this.user = false;
          this._user_idle = false;
          if (user_state) {
            this._partial = true;
            await this._user_restore(user_state.url ?? user_state, user_asleep_ms);
            this._partial = false;
          }
        } catch (e) {
          // Refused by the snapshot's header (src/vm.rs, StateLoader): nothing was written yet
          if (!was_partial && /not an armless snapshot|was saved with|restore it onto RAM/.test(e.message)) this._partial = false;
          if (this._partial) this.running = false;
          throw e;
        }
        this._drain();
      });
    }

    destroy() {
      if (this.destroyed) return;
      this.destroyed = true;
      this._channel?.port1.close();
      if (this._ctrl) this.exports.armless_smp_stop();
      this._halt();
      this._drop_connections();
    }

    /**
     * The machine's connections are gone (it is, or a restore replaced it): what holds something
     * for one (a WebSocket, a GPU device) lets it go, and nothing late reaches a new one of its id.
     */
    _drop_connections() {
      for (const conn of [...this._conns.values()]) {
        if (conn.state === "closed") continue;
        conn.state = "closed";
        conn.emit("close");
      }
      this._conns.clear();
      for (const w of this._web?.values() || []) {
        w.dropped = true;
        end_web(w);
      }
      this._web?.clear();
    }

    /** Instructions executed so far. */
    get instruction_count() {
      return this.exports.armless_insn_count();
    }

    // ------------------------------------------------------------ plumbing

    _call(name, ...args) {
      return this.exports[name](...args);
    }

    _error() {
      const e = this.exports;
      return new TextDecoder().decode(bytes_at(this.memory, e.armless_error() >>> 0, e.armless_error_len()).slice());
    }

    /** The `n` bytes the machine has just left for the page, copied out. */
    _read_buf(n) {
      return bytes_at(this.memory, this.exports.armless_buf() >>> 0, n).slice();
    }

    _copy_in(bytes) {
      const p = (this.exports.armless_alloc(bytes.length) >>> 0);
      bytes_at(this.memory, p, bytes.length).set(bytes);
      return p;
    }

    _with_bytes(bytes, fn) {
      const p = this._copy_in(bytes);
      try {
        return fn(p, bytes.length);
      } finally {
        this.exports.armless_free(p, bytes.length);
      }
    }

    // Compile what earlier runs of the restored snapshot ran (see jit_profile()), rather than
    // interpreting it until it gets hot: once the machine runs, a little at a time, so that it holds
    // up neither the start nor the page. The machine is as right without: a profile that can't be
    // had or read only costs the head start.
    async _take_profile(profile) {
      this._profile = profile;
      try {
        const bytes = await profile;
        // (replaced since: a restore put another state in the machine)
        if (this.destroyed || this._profile !== profile) return;
        if (this.cpus > 1) {
          this._profile_bytes = bytes;
          return this._give_profile();
        }
        this._with_bytes(bytes, (p, n) => {
          const pages = this.exports.armless_jit_prewarm(p, n);
          if (pages < 0) throw new Error(this._error());
          this._prewarm_left = pages;
        });
        this._prewarm();
      } catch (err) {
        console.warn("armless: JIT profile: " + (err && err.message || err));
      }
    }

    // With several CPUs each compiles the profile itself, in its worker, mostly while it has nothing to run
    _give_profile() {
      const ctrl = this._ctrl, bytes = this._profile_bytes;
      if (!ctrl || !bytes) return;
      this._profile_bytes = null;
      Atomics.store(ctrl, CTRL_PROFILE_LEN, bytes.length);
      Atomics.store(ctrl, CTRL_PROFILE_READERS, this.cpus);
      // (the last to read it frees it)
      Atomics.store(ctrl, CTRL_PROFILE, this._copy_in(bytes));
    }

    _prewarm() {
      if (!this._prewarm_left || this._prewarm_timer || !this.running || this._held) return;
      this._prewarm_timer = setTimeout(async () => {
        try {
          // (stopped, or held by a save: _start() goes on with it)
          if (!this._prewarm_left || !this.running || this._held) return;
          const until = performance.now() + PREWARM_SLICE_MS;
          do {
            this._prewarm_left = this.exports.armless_jit_prewarm_some(PREWARM_PAGES);
          } while (this._prewarm_left && performance.now() < until);
          // The browser compiles these before it gets more: code the guest needs now doesn't queue behind them
          await Promise.all([...this._jit_pending]);
        } catch (e) {
          this._fail(e);
        } finally {
          this._prewarm_timer = null;
          this._prewarm();
        }
      }, PREWARM_SLICE_MS);
    }

    /**
     * The JIT profile of this machine: the code it compiled and ran since it was made or restored, for the
     * `jit_profile` option of machines restored from the same snapshot. A promise of it with several CPUs,
     * which are held still for it.
     */
    jit_profile() {
      const take = () => this._read_buf(this.exports.armless_jit_profile());
      return this.cpus > 1 ? this._exclusive(take) : take();
    }

    /**
     * An extender called `name` of what this machine compiled and ran, for the `extenders` option of any
     * machine that runs the same programs. A promise of it with several CPUs, as `jit_profile()`.
     */
    extender(name = "") {
      const take = () => this._read_buf(this._with_bytes(utf8.encode(name), (p, len) => this.exports.armless_extender(p, len)));
      return this.cpus > 1 ? this._exclusive(take) : take();
    }

    _jit_compile(slot, ptr, len) {
      const code = bytes_at(this.memory, ptr >>> 0, len >>> 0).slice();
      const p = WebAssembly.instantiate(code, { e: this._jit_imports }).then((r) => {
        this._jit_functions.set(slot, r.instance.exports.f);
        this.exports.armless_jit_ready(slot);
      }, (err) => console.warn("armless: JIT module failed to compile: " + err))
        .finally(() => this._jit_pending.delete(p));
      this._jit_pending.add(p);
      return 1;
    }

    _notified() {
      // Called from inside the machine: drain once the call returns.
      if (this._drain_queued) return;
      this._drain_queued = true;
      queueMicrotask(() => {
        this._drain_queued = false;
        this._drain();
      });
    }

    /** After the page gave the guest something: takes the machine's events, and lets an idle guest see it now. */
    _settle() {
      this._drain();
      this._poke();
    }

    _drain() {
      if (this._draining || !this.exports) return;
      this._draining = true;
      try {
        for (;;) {
          const n = this.exports.armless_events();
          if (!n) break;
          const buf = this._read_buf(n);
          const dv = new DataView(buf.buffer);
          for (let at = 0; at < n;) {
            const type = buf[at];
            const id = dv.getUint32(at + 1, true);
            const port = dv.getUint32(at + 5, true);
            const len = dv.getUint32(at + 9, true);
            const data = buf.subarray(at + 13, at + 13 + len);
            at += 13 + len;
            this._event(type, id, port, data);
          }
        }
      } finally {
        this._draining = false;
      }
    }

    _event(type, id, port, data) {
      const text = () => new TextDecoder().decode(data);
      switch (type) {
        case 1: this.emit("serial", data); this.emit("serial0-output-bytes", data); break;
        case 2: if (this.user) this._user_idle = false; this.emit("console", data); this.emit("virtio-console0-output-bytes", data); break;
        case 3: this._fetch_blob(text()); break;
        case 4: {
          const conn = new Connection(this, id, text(), port);
          this._conns.set(id, conn);
          const t = this._web_options && tunnel_for(this._web_options.tunnels, conn.host, port);
          if (t) this._tunnel(conn, t.url);
          else this.emit("tcp-connection", conn);
          // Ports other than 80 and 443: raw TCP, which a page can't make
          if (!conn.decided) conn.refuse();
          break;
        }
        case 5: {
          const c = this._conns.get(id);
          if (c) { c.state = "open"; c.emit("connect"); }
          break;
        }
        case 6: {
          // The guest's data for a connection: once it has gone where it goes, the guest may
          // send more (flow control). A listener takes it at once; a tunnel once its WebSocket
          // sent it (`consume_later`); a connection no longer here drops it.
          const c = this._conns.get(id);
          if (c) c.emit("data", data);
          if (!c?.consume_later) {
            this._call("armless_tcp_consumed", id, data.length);
            this._poke();
          }
          break;
        }
        case 7: this._conns.get(id)?.emit("end"); break;
        case 8: {
          const c = this._conns.get(id);
          this._conns.delete(id);
          if (c && c.state !== "closed") { c.state = "closed"; c.emit("close"); }
          const w = this._web?.get(id);
          if (w) {
            this._web.delete(id);
            end_web(w);
          }
          break;
        }
        case 9: {
          const dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
          let at = 0, method, url, k, v;
          [method, at] = read_str(dv, data, at);
          [url, at] = read_str(dv, data, at);
          const n = dv.getUint32(at, true);
          at += 4;
          const headers = [];
          for (let i = 0; i < n; i++) {
            [k, at] = read_str(dv, data, at);
            [v, at] = read_str(dv, data, at);
            headers.push([k, v]);
          }
          this._http(id, method, url, headers, data.slice(at));
          break;
        }
        case 10: {
          const dv = new DataView(data.buffer, data.byteOffset, data.byteLength);
          const [url, at] = read_str(dv, data, 0);
          const protocols = new TextDecoder().decode(data.subarray(at)).split(",").filter(Boolean);
          this._websocket(id, url, protocols);
          break;
        }
        case 11: {
          // A guest's WebSocket message: the guest may send more once it has left the socket's
          // buffer (or at once when there is no open socket to take it). An empty one counts 1.
          const w = this._web?.get(id);
          const n = Math.max(data.length, 1);
          if (w?.socket?.readyState !== 1) {
            this._call("armless_tcp_consumed", id, n);
            break;
          }
          w.socket.send(port ? new TextDecoder().decode(data) : data.slice());
          (w.sent ??= this._consume_when_sent(w.socket, id, () => !w.dropped))(n);
          break;
        }
        case 12: {
          const socket = this._web?.get(id)?.socket;
          this._web?.delete(id);
          if (socket && socket.readyState <= 1) socket.close(port === 1000 || (port >= 3000 && port < 5000) ? port : 1000);
          break;
        }
      }
    }

    _seed() {
      const r = new Uint8Array(32);
      globalThis.crypto.getRandomValues(r);
      this._with_bytes(r, (p, n) => this._call("armless_seed", p, n));
    }

    _str_call(name, id, s, ...rest) {
      this._with_bytes(utf8.encode(s), (p, n) => this._call(name, id, ...rest, p, n));
    }

    // The length of what's at a URL, from a request for its first byte (Content-Range: bytes 0-0/N),
    // or null when the server doesn't say. Asked of the server, not the browser's cache (RANGE_CACHE)
    async _http_length(url, headers, w) {
      const h = new Headers(headers);
      h.set("range", "bytes=0-0");
      try {
        const r = await this._web_options.fetch(url, {
          method: "GET", headers: h, signal: w.abort?.signal,
          // As for the request itself: followed only where a browser does it out of sight
          credentials: "omit", referrerPolicy: "no-referrer", redirect: SERVER_SIDE ? "manual" : "follow", cache: RANGE_CACHE,
        });
        if (!SERVER_SIDE && r.redirected && r.url && await egress_refusal(this._web_options, r.url, "http")) {
          r.body?.cancel().catch(() => {});
          return null;
        }
        const total = r.status === 206 ? /\/(\d+)\s*$/.exec(r.headers.get("content-range") || "")?.[1] : null;
        r.body?.cancel().catch(() => {});
        return total ?? null;
      } catch {
        return null;
      }
    }

    /** One of the guest's requests or WebSockets came to nothing: `message` says why. */
    _web_fail(id, message) {
      this._web.delete(id);
      this._str_call("armless_http_fail", id, message);
      this._settle();
    }

    /** The head of a request's response; `pairs` are its headers: a name, its value, the next name... */
    _http_respond(id, status, reason, pairs) {
      const r = utf8.encode(reason);
      const rp = this._copy_in(r);
      this._with_bytes(utf8.encode(pairs.join("\0")), (p, n) => this._call("armless_http_respond", id, status, rp, r.length, p, n));
      this.exports.armless_free(rp, r.length);
    }

    _http_end(id) {
      this._web.delete(id);
      this._call("armless_http_end", id);
      this._settle();
    }

    /** One of the guest's HTTP(S) requests, made with fetch(). */
    async _http(id, method, url, headers, body) {
      const o = this._web_options;
      const w = { abort: typeof AbortController === "function" ? new AbortController() : null };
      this._web.set(id, w);
      const fail = (message) => {
        if (this._web.get(id) === w) this._web_fail(id, message);
      };
      let target = url;
      if (o.upgrade_https && target.startsWith("http:")) target = "https:" + target.slice(5);
      const refused = await egress_refusal(o, target, "http");
      if (refused) return fail(refused);
      if (this._web.get(id) !== w) return;
      const h = new Headers();
      for (const [k, v] of headers) {
        try { h.append(k, v); } catch { /* a header the browser won't send */ }
      }
      let response;
      try {
        response = await o.fetch(target, {
          method,
          headers: h,
          body: /^(GET|HEAD)$/i.test(method) ? undefined : body,
          signal: w.abort?.signal,
          // Never the visitor's cookies, HTTP authentication or referrer: the guest's requests
          // are its own, not the page's
          credentials: "omit",
          referrerPolicy: "no-referrer",
          // Where fetch() hands back redirects (not in a browser, which hides them), they go to
          // the guest, whose next request is checked as this one was
          redirect: SERVER_SIDE ? "manual" : "follow",
          // A range of the server's bytes, not the browser's cache's (RANGE_CACHE)
          ...(h.has("range") ? { cache: RANGE_CACHE } : {}),
        });
        // (The `fetch` option may be anyone's)
        if (!response) throw new Error("no response");
      } catch (err) {
        return fail(`the browser could not fetch ${target} (the server must allow CORS): ${err}`);
      }
      if (this._web.get(id) !== w) return;
      // A browser follows redirects itself, so `allow` (or the private-address rule) can't stop
      // the request to where one leads: what it answered is checked here, and kept from the guest
      if (!SERVER_SIDE && response.redirected && response.url) {
        const refused_end = await egress_refusal(o, response.url, "http");
        if (refused_end) {
          w.abort?.abort();
          return fail(refused_end);
        }
        if (this._web.get(id) !== w) return;
      }
      // A redirect the browser followed (it hides each one): the guest is told where it ended, as
      // a 307 to there, rather than handed the end's response as the first URL's. Clients that
      // need to see the redirect (Ollama's downloads take the Location of a registry's blob URL)
      // see one, and the rest follow it to the same place.
      // (A HEAD gets the end's headers: what it asks for is the body's length, which a redirect
      // with none would say is 0)
      if (!SERVER_SIDE && response.redirected && response.url && response.url !== target && /^GET$/i.test(method)) {
        w.abort?.abort();
        this._http_respond(id, 307, "Temporary Redirect", ["location", response.url, "content-length", "0"]);
        return this._http_end(id);
      }
      const pairs = [];
      response.headers.forEach((v, k) => { if (!HTTP_SKIP.test(k)) pairs.push(k, v); });
      // The body's length, which the machine frames the guest's response by (and a HEAD's says),
      // unless the browser decoded the body (Content-Encoding): then it isn't the bytes that come
      let length = response.headers.get("content-length");
      if (response.headers.get("content-encoding")) length = null;
      // Another site's response shows a page its length and hides its Content-Encoding: that length
      // may be the compressed body's, and would cut the guest's short, so it isn't passed on. (Not
      // for a range, which browsers ask for uncompressed)
      const hidden = response.type === "cors" && !h.has("range") ? length : null;
      if (hidden !== null) length = null;
      // A HEAD whose body the server would compress has no length the guest can use (the browser
      // asks for compression, and a page can't stop it), yet a HEAD is how clients size a download:
      // Ollama sizes each blob by it, and downloads nothing for a blob that says none. One byte of
      // the same URL is never compressed, and its Content-Range says the whole length
      if (length === null && /^HEAD$/i.test(method) && response.status === 200) {
        length = await this._http_length(response.url || target, h, w) ?? hidden;
        if (this._web.get(id) !== w) return;
      }
      if (length !== null) pairs.push("content-length", length);
      this._http_respond(id, response.status || 200, response.statusText || "OK", pairs);
      this._settle();
      if (response.body) {
        try {
          const reader = response.body.getReader(); // (throws when it has been read already)
          for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            if (this._web.get(id) !== w) return reader.cancel();
            this._with_bytes(value, (p, n) => this._call("armless_http_body", id, p, n));
            this._poke();
            while (this._web.get(id) === w && this._call("armless_tcp_buffered", id) > TCP_BACKLOG) await sleep(5);
          }
        } catch {
          return fail("the transfer broke");
        }
      }
      if (this._web.get(id) === w) this._http_end(id);
    }

    /**
     * A guest TCP connection carried over a WebSocket to `url`, as binary messages. The guest's
     * SYN waits until the WebSocket opens, so an unreachable tunnel is refused like a port.
     */
    _tunnel(conn, url) {
      conn.hold();
      // A function gives each connection its own URL (a fresh access token, say)
      Promise.resolve().then(() => (typeof url === "function" ? url({ host: conn.host, port: conn.port }) : url)).then(
        (u) => this._tunnel_open(conn, u),
        () => { conn.refuse(); this._poke(); },
      );
    }

    _tunnel_open(conn, url) {
      const o = this._web_options;
      let target = String(url);
      if (o.upgrade_https && target.startsWith("ws:")) target = "wss:" + target.slice(3);
      let socket;
      try {
        socket = new o.WebSocket(target);
      } catch {
        conn.refuse();
        return this._poke();
      }
      socket.binaryType = "arraybuffer";
      let opened = false;
      socket.onopen = () => {
        opened = true;
        conn.accept();
        this._poke();
      };
      socket.onmessage = ({ data }) => {
        conn.write(typeof data === "string" ? utf8.encode(data) : data);
        this._poke();
      };
      socket.onclose = () => {
        if (opened) conn.close();
        else conn.refuse();
        this._poke();
      };
      // A WebSocket can't half-close: the guest finishing its side closes it
      conn.consume_later = true;
      const sent = this._consume_when_sent(socket, conn.id, () => conn.state !== "closed");
      conn.on("data", (bytes) => {
        if (socket.readyState === 1) socket.send(bytes);
        sent(bytes.length);
      });
      conn.on("end", () => socket.readyState <= 1 && socket.close(1000));
      conn.on("close", () => socket.readyState <= 1 && socket.close(1000));
    }

    /**
     * Flow control for bytes handed to a WebSocket's send(): the function returned takes their
     * count, and says them consumed (the guest's window opens again) once they have left the
     * socket's buffer, or the socket has closed.
     */
    _consume_when_sent(socket, id, wanted = () => true) {
      let unsent = 0; // bytes sent to the WebSocket, not yet said consumed
      let waiting = false; // a settle() is scheduled
      const settle = () => {
        if (this.destroyed || this.crashed) return;
        const left = socket.readyState === 1 ? socket.bufferedAmount || 0 : 0;
        const done = unsent - Math.min(unsent, left);
        if (done > 0) {
          unsent -= done;
          if (wanted()) this._call("armless_tcp_consumed", id, done);
          this._poke();
        }
        if (unsent > 0 && !waiting) {
          waiting = true;
          setTimeout(() => { waiting = false; settle(); }, 5);
        }
      };
      return (n) => {
        unsent += n;
        settle();
      };
    }

    /** One of the guest's WebSockets, opened with the page's WebSocket. */
    _websocket(id, url, protocols) {
      const o = this._web_options;
      let target = url;
      if (o.upgrade_https && target.startsWith("ws:")) target = "wss:" + target.slice(3);
      const w = { socket: null };
      this._web.set(id, w);
      egress_refusal(o, target, "websocket").then((refused) => {
        if (this._web.get(id) !== w) return; // the guest gave up meanwhile
        if (refused) this._web_fail(id, refused);
        else this._websocket_open(id, w, target, protocols);
      });
    }

    _websocket_open(id, w, target, protocols) {
      const o = this._web_options;
      let socket;
      try {
        socket = new o.WebSocket(target, protocols);
      } catch (err) {
        return this._web_fail(id, `the browser could not open ${target}: ${err}`);
      }
      socket.binaryType = "arraybuffer";
      w.socket = socket;
      let opened = false;
      socket.onopen = () => {
        opened = true;
        this._str_call("armless_ws_accept", id, socket.protocol || "");
        this._settle();
      };
      socket.onmessage = ({ data }) => {
        const text = typeof data === "string";
        const bytes = text ? utf8.encode(data) : new Uint8Array(data);
        this._with_bytes(bytes, (p, n) => this._call("armless_ws_send", id, text ? 1 : 0, p, n));
        this._settle();
      };
      socket.onclose = ({ code }) => {
        if (this._web.get(id) !== w) return;
        if (!opened) return this._web_fail(id, `the browser could not open ${target}`);
        this._web.delete(id);
        this._call("armless_ws_close", id, code || 1005);
        this._settle();
      };
    }

    async _fetch_blob(name) {
      // A blob's name is a file name (a hash, an extension): anything else, which a snapshot
      // from elsewhere could hold, would resolve to another path or another site
      if (!/^[A-Za-z0-9_~-][A-Za-z0-9._~-]*$/.test(name) || name.includes("..")) {
        console.warn(`armless: refused a blob named ${JSON.stringify(name)}`);
        const n = utf8.encode(name);
        this._with_bytes(n, (p, len) => this._call("armless_blob_failed", p, len));
        this._settle();
        return;
      }
      if (this._blobs_in_flight.has(name)) return;
      this._blobs_in_flight.add(name);
      this.emit("blob", name);
      const fsopt = this.options.filesystem || {};
      try {
        const base = fsopt.baseurl || "";
        const url = IS_NODE && !is_url(base) ? base + name :
          String(new URL(name, typeof location !== "undefined" ? new URL(base, location.href) : base));
        // A burst of first reads can be throttled or dropped by the server: try again, waiting longer
        // each time, before the guest's read is failed
        let data;
        for (let attempt = 0; ; attempt++) {
          try {
            data = fsopt.fetch_blob ? await fsopt.fetch_blob(name) : await load(url);
            break;
          } catch (err) {
            if (attempt >= BLOB_RETRIES.length) throw err;
            await new Promise((resolve) => setTimeout(resolve, BLOB_RETRIES[attempt]));
          }
        }
        this.provide_blob(name, data);
      } catch (err) {
        console.warn(`armless: could not load ${name}: ${err}`);
        const n = utf8.encode(name);
        this._with_bytes(n, (p, len) => this._call("armless_blob_failed", p, len));
        this._drain();
      } finally {
        this._blobs_in_flight.delete(name);
        this._poke();
      }
    }
  }

  Armless.Connection = Connection;
  Armless.load = load;
  // What the guest may reach, for hosts that build their own `allow` on it
  Armless.private_host = private_host;
  Armless._web_options = web_options; // for tests

  Object.assign(Armless, { _jit_links: jit_links, _jit_refreshes: jit_refreshes, _jit_table: jit_table }); // (for their tests)
  root.Armless = Armless;
  if (typeof module === "object" && module.exports) module.exports = { Armless };
})(typeof globalThis !== "undefined" ? globalThis : this);
