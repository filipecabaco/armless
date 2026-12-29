# Browser API

`armless.js` gives you one class, `Armless`. Make one with options, listen to its events and call its
methods. It works in a page, and in Node with file paths in place of URLs.

```js
const vm = new Armless({
  wasm: "armless.wasm",
  memory_mb: 512,
  boot: { kernel: "Image.gz", initrd: "initrd.cpio", cmdline: "console=hvc0" },
});
vm.on("console", (bytes) => term.write(bytes)); // what the guest prints
term.onData((text) => vm.console_input(text));  // what the user types
vm.on("error", (e) => console.error(e));

await vm.ready; // set up
vm.destroy();   // done with it: its memory can go
```

[Using armless](usage.md) has more examples.

## Options

Where an option takes a file it can be a URL or bytes.

### The machine

| option | default | |
|---|---|---|
| `wasm` | `"armless.wasm"` | the wasm to load: a URL, bytes or a `WebAssembly.Module` |
| `wasm_smp` | beside `wasm` | the wasm for several CPUs. By default `wasm` with `armless.wasm` replaced by `armless-smp.wasm` |
| `memory_mb` | 512 | the guest's RAM |
| `cpus` | 1 | how many CPUs. More than one needs a [cross-origin isolated page](getting-started.md#more-than-one-cpu) |
| `console` | on | the virtio console (`hvc0`) |
| `network` | off | a network card: `true`, or [its options](#network-options) |
| `gpu` | off | the visitor's GPU for the guest's Vulkan programs: `true`, or [its options](#the-gpu). Needs `armless-gpu.js` |
| `mac` | | its MAC address, `"aa:bb:cc:dd:ee:ff"` |
| `free_page_reporting` | off | zeroes memory the guest frees, so snapshots leave it out. The guest's kernel needs `CONFIG_VIRTIO_BALLOON` and `CONFIG_PAGE_REPORTING` |
| `autostart` | on | run as soon as it is set up. Off, call `run()` |
| `debug` | off | samples memory every few seconds into `vm.debug.samples` and the `memory` event |

### What it starts

Give one of `boot`, `user` or `initial_state`.

| option | |
|---|---|
| `boot` | `{ kernel, initrd, cmdline }` boots Linux. `cmdline` is `console=ttyS0` by default. Without `kernel`, it uses the one under `/boot` in the filesystem. `{ raw, addr }` runs a bare-metal binary |
| `user` | `{ argv, env, cwd, ... }` runs a program with no kernel: see [below](#the-user-option) |
| `initial_state` | a snapshot to restore, zstd-compressed or not. The machine must be made as the saved one was: the same `memory_mb`, `cpus` and `filesystem`, and `console`, `network` and `free_page_reporting` on or off |
| `user_state` | the program that goes with `initial_state` in user mode, from `save_process()` or a native `Process::save` |
| `user_asleep_ms` | how long `user_state` was saved for. Its clocks go on by that much, and timers that came due fire at once (default 0) |

### The user option

| key | default | |
|---|---|---|
| `argv` | | the program and its arguments. Found by `PATH` from `env` when it has no slash |
| `env` | none | `["NAME=value", ...]` |
| `cwd` | `"/"` | the working directory |
| `cols`, `rows` | 80, 24 | the terminal's size |
| `plain_std` | off | no terminal, as in a container without one: stdin is empty and `isatty` is false |
| `hostname` | `"armless"` | what `uname` says |
| `reap_orphans` | off | clean up processes whose parent ended, as a container's first process should |

User mode runs on several CPUs too, with the `cpus` option: the program's processes and threads run at once. See [Several CPUs](user-mode.md#several-cpus).

### Files

| option | default | |
|---|---|---|
| `filesystem` | none | `{ json, baseurl }`: [the root filesystem](getting-started.md#a-filesystem). `json` lists the tree, and file contents are fetched from `baseurl`. With `fetch_blob: async (name) => bytes`, they come from your function instead |
| `fs_cache_mb` | 256 | how much file content the page keeps |
| `fs_write_limit_mb` | none | how much the guest may write. Past it, writes fail in the guest with "no space left" |

### Speed options

The defaults are what measured best, so leave these alone unless you are comparing or working around
a browser. [Speed](speed.md) says what to try first.

| option | default | |
|---|---|---|
| `jit_profile` | none | with `initial_state`: what an earlier run of the same snapshot compiled, from `vm.jit_profile()`. Compiled in the background as the machine starts |
| `extenders` | none | a list of files from `vm.extender(name)`: what earlier runs of a program compiled. They work in any machine with the same build of that program |
| `jit` | on | the JIT |
| `jit_threshold` | 2048 | how often code runs before it is compiled |
| `predecode_mb` | 64 | decoded instructions kept for each CPU, 64 at most. 24 by default with several CPUs. Less makes programs with much code slower: Supabase took about a quarter longer with 24 |
| `smp_policy` | `"adaptive"` | how a CPU waits for another: spin briefly, then give up the thread. `"spin-count"` always spins a fixed count |

These are on by default. Each can be set to `false` to find out whether it causes a problem:

| option | what it does | off, it costs |
|---|---|---|
| `jit_link` | compiled pages call each other directly. `true` forces tail calls and `"loop"` avoids them. The default knows which browsers crash on them | Postgres queries take twice as long |
| `jit_simd` | uses WebAssembly's vector instructions, and Rust for AES and SHA | `tsc` 1.2 to 1.3×, gzip 2.4×, AES-GCM 3×, SHA-256 10× |
| `jit_merge` | keeps a page's compiled code in one module | Postgres queries take about a fifth longer |
| `jit_compact` | finds a memory page in the fewest instructions. Not used above 4 GiB of RAM | Postgres queries take about a tenth longer |
| `jit_sqrt` | compiles square roots | a loop of them takes about twice as long |
| `jit_smp_stores` | with several CPUs, keeps stores fast after a lock | regular expressions in Java take about a tenth longer |
| `long_runs` | runs 4096 instructions between looks at the clock, not 1024 | Postgres and Python take 4 to 12% longer |
| `large_tlb` | 8192 entries in the table of memory pages, not 4096 | the first run of a PL/pgSQL loop takes 1.3 to 2× as long |
| `write_filter` | skips table lookups that can't matter when new code is found | Supabase's commands take up to a tenth longer |
| `jit_large_tables` | larger tables for finding compiled code: 3.5 MB, not 0.5 | large programs lose compiled code more often |
| `jit_hints` | tells the browser which branches are rare | |
| `low_memory` | keeps the CPU's registers where a browser reaches them with fewer instructions | |
| `jit_refresh` | on in Firefox only, which otherwise keeps calling its slower first version of each function | in Firefox, Postgres queries take 1.2 to 1.4× as long |

## Network options

| option | |
|---|---|
| `tls` | the CA that ends the guest's HTTPS inside the machine, as an object or a URL of `tls.json`: `caSubject`, `caKeyId`, `leafSpki`, `caKey` and `leafKey`, in base64 DER. The guest must trust it. Without it, port 443 is plain TCP |
| `allow` | `({ url, host, port, kind }) => boolean`, or a promise of one. Decides alone which requests (`kind` is `"http"`) and WebSockets (`"websocket"`) go out |
| `allow_private` | lets the guest reach private and loopback addresses. Off by default |
| `upgrade_https` | asks for `https://` when the guest uses `http://`. On by default on https pages |
| `tunnels` | `[{ host, port, url }]`: carries TCP connections to `host` and `port` over a WebSocket to `url`, as websockify and Neon's wsproxy speak it. Leave out `host` to match any name |
| `fetch`, `WebSocket` | used in place of the page's own |

**Private addresses.** By default the guest can reach any public address and the page's own origin, but not
`localhost` or a private network. With `allow` you decide alone, so check them yourself with
`Armless.private_host(host)`.

**Redirects.** A browser follows redirects by itself, so `allow` can't stop the request a redirect makes. It is
asked again with the final address, and a refusal keeps the answer from the guest. In Node, Bun and Deno
a redirect goes back to the guest, and its next request is checked like any other. There, a name that
resolves to a private address is refused too.

**What is sent.** Requests never carry the visitor's cookies, HTTP authentication or referrer. Servers must allow
cross-origin requests (CORS).

**Tunnel tokens.** `url` can be a function of `{ host, port }` that returns a URL or a promise of one, called for
each connection. Use it to add a fresh access token. The guest chooses the destination, so check it before
you hand out a credential. If the function throws, the connection is refused.

## Events

Subscribe with `vm.on(name, fn)`, and stop with `vm.off(name, fn)`.

| event | gets | when |
|---|---|---|
| `ready` | | the machine is set up |
| `console` | bytes | the guest printed to its console, or in user mode to its terminal |
| `serial` | bytes | the guest printed to its serial port |
| `stop` | `{ reason, code, message }` | it ended. `reason` is `"poweroff"`, `"reset"`, `"halt"` or `"fault"`, and in user mode `"exit"` with a `code`, or `"fault"` with a `message` |
| `error` | an `Error` | it could not start, or crashed |
| `progress` | `{ file, loaded, total }` | a snapshot is loading |
| `blob` | a name | a file's contents are being fetched |
| `tcp-connection` | a [`Connection`](#connections) | the guest connected to a port nothing else handles |
| `idle` | | user mode: the program is waiting for input |
| `spawn-output` | `{ pid }` | user mode: a [job](#jobs) has output or ended |
| `memory` | a sample | with `debug` |

Always listen to `error` and `stop`. They are the only place a machine says why it ended.

## Calls

### Running

| call | |
|---|---|
| `vm.ready` | a promise that resolves once the machine is set up |
| `run()`, `stop()` | run it, or hold it still |
| `destroy()` | end it and free what it holds |
| `vm.instruction_count` | instructions run so far |

### Input and files

| call | |
|---|---|
| `console_input(data)` | type into the console: a string or bytes |
| `console_resize(cols, rows)` | tell the guest its terminal's size |
| `serial_input(data)` | type into the serial port |
| `provide_blob(name, data)` | give the filesystem a file's contents before it asks |
| `has_blob(name)` | whether it has them |
| `set_fs_write_limit(bytes)` | change how much the guest may write, counted from now |

### Snapshots

| call | |
|---|---|
| `save_state()` | the machine, as one buffer |
| `save_state_pieces()` | the same in pieces of about 1 MiB. Better for a large guest: compress or write each piece, and the page never holds the whole |
| `restore_state(src, { user_state, user_asleep_ms })` | replace the machine's state |
| `save_process()` | user mode: the program, which goes with `save_state()`. Take both while the machine is stopped |

### User mode

| call | |
|---|---|
| `kill(signal = 2)` | send the program a signal. 2 is Ctrl-C |
| `close_input()` | end its input, as Ctrl-D does |
| `user_status` | `{ state, waiting_for_input, waiting_on_blobs, wake_ms, code }`. `state` is `"running"`, `"idle"`, `"exited"` or `"fault"` |
| `spawn({ argv, env, cwd })` | start another program beside it: a promise of a [job](#jobs) |

### Speed and reports

| call | |
|---|---|
| `jit_profile()` | what this machine compiled, for the `jit_profile` option. A promise with several CPUs |
| `extender(name)` | the same as an extender, for `extenders`. A promise with several CPUs |
| `memory_report({ scan })` | what the page's memory holds: the guest's RAM, armless's own data, the files and the JIT. `scan` (on by default) counts the RAM in use |
| `smp_report()` | what each CPU did and what waiting for the others cost, or null with one CPU |
| `set_smp_policy(name)` | change `smp_policy` while it runs |

## Connections

`vm.connect(port)` opens a connection to a server in the guest. The `tcp-connection` event gives you one
the guest opened. Both are a `Connection`:

| | |
|---|---|
| `host`, `port` | where the guest connected to |
| `accept()`, `refuse()` | answer the guest |
| `hold()` | answer later |
| `write(data)`, `close()` | send, and end your side |
| `drain()` | a promise that resolves once the guest took most of what you wrote |
| events | `connect`, `data` (bytes), `end`, `close` |

Answer in the event's listener, or call `hold()` there. A connection nobody answers is refused, because a page can't
make TCP connections of its own:

```js
// An echo server the guest reaches at echo.internal:7
vm.on("tcp-connection", (conn) => {
  if (conn.host !== "echo.internal" || conn.port !== 7) return;
  conn.accept();
  conn.on("data", (bytes) => conn.write(bytes));
  conn.on("end", () => conn.close());
});
```

A slow receiver slows the guest down. armless doesn't pile up its data in the page.

## The GPU

With `gpu` on and `armless-gpu.js` loaded after `armless.js`, the guest's Vulkan programs compute on the visitor's GPU, through WebGPU:

```js
const vm = new Armless({ wasm: "armless.wasm", filesystem, user, gpu: { max_memory: 1 << 30 } });
```

armless puts its Vulkan driver into the guest's filesystem before the program starts. [GPU](gpu.md#in-a-page) lists the options.

## Jobs

`vm.spawn()` starts a program beside the first one, as root, with pipes instead of a terminal:

| | |
|---|---|
| `pid` | its process id |
| `write(data)` | send to its stdin. `false` once that is closed |
| `closeInput()` | end its stdin |
| `poll()` | `{ stdout, stderr, exit }` since the last poll. `exit` is null while it runs, then its status, or 128 plus the signal that ended it |
| `kill(signal = 15)` | signal it and what it started |
| `release()` | done with it. `save_process()` fails while a job is held |
