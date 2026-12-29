# User mode (experimental)

User mode runs a Linux program with no kernel. The program is an ordinary arm64 Linux binary, and armless answers its system calls. There is nothing to boot, snapshots are
smaller and system calls are cheap.

Go, Python 3.14, DuckDB, Java, Erlang and Elixir, Node, Postgres and Supabase's whole stack run this way from their own images, natively and in a page.

## Start a program

In a page:

```js
const vm = new Armless({
  wasm: "armless.wasm",
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  user: { argv: ["python3"], env: ["PATH=/usr/bin:/bin"], cwd: "/" },
});
```

Natively:

```sh
armless-exec --fs site python3
```

More: [examples](usage.md#run-one-program-with-no-kernel), the [`user` option](browser-api.md#the-user-option) and the [`armless-user` crate](native-api.md#user-mode).

## What a program gets

| | |
|---|---|
| **Programs** | static or dynamically linked, and `#!` scripts. The loader and libraries come from the filesystem |
| **Files** | the machine's filesystem, fetched as it is read. `/dev/null`, `zero`, `urandom`, `tty` and `shm`, `/proc`, and the parts of `/sys` runtimes look at |
| **File locks** | `fcntl`, open file description and `flock` locks |
| **Terminal** | line editing, raw mode, Ctrl-C and window size. Or none, with `plain_std` |
| **Processes** | `fork`, `vfork`, `clone`, `execve`, `wait`, process groups, pidfds |
| **Threads** | with futexes, also across processes |
| **Signals** | handlers, masks, alternate stacks, interrupted and restarted calls, `signalfd` |
| **Waiting** | `poll`, `select`, `epoll`, pipes, `eventfd` |
| **Time** | clocks, sleeps, interval and POSIX timers, `timerfd` |
| **Memory** | 512 GiB of address space for each process, protections, copy on write, shared memory (`MAP_SHARED`, POSIX and System V) |
| **Sockets** | Unix sockets, with descriptor passing. TCP and UDP on the loopback. TCP to the outside through the host, and DNS |
| **Users** | user and group ids, so `su` and `pg_ctl` work. File permissions are not enforced |
| **Other** | AIO, scheduler calls (kept and reported only), network interfaces through netlink |

## How it works

The CPU runs the program at EL0, the level for ordinary programs. Every exception stops the CPU, a system call included. armless reads the call from the registers, answers it, and lets the program go on.

![With a kernel, a system call goes to Linux, whose code is emulated too, and on to armless for a device: getppid takes 890 ns. In user mode it goes straight to armless: 164 ns.](img/syscall.svg)

**Calls that wait.** A read with no input, a wait for a child or a file still being fetched parks its thread. The thread runs the call again when something changes. So a snapshot can be taken whatever the program is
waiting for.

**Memory on demand.** A page of memory gets RAM when the program first touches it. A reservation costs nothing, however large: V8 reserves 8 GiB on a machine of 128 MiB. Files are mapped the same way, so a snapshot holds the pages
a program used and not every library it loaded. A program that touches more than the RAM there is gets stopped.

**Shared pages.** A `MAP_SHARED` page of a file is one page for every process that maps it. It is written back to the file once nobody maps it.

**Memory reports.** `/proc/<pid>/status`, `statm`, `getrusage` and `/proc/meminfo` count the pages that are really there. File pages come out lower than under Linux, which also maps the pages around the one
touched.

**CPU time.** It is all reported as user time.

### Several CPUs

A program can use up to 8 CPUs: `--cpus` or `Process::run_on` natively, and the `cpus` option in a page, which must be [cross-origin isolated](getting-started.md#more-than-one-cpu). Each runs guest code on a thread
of its own (in a page, a Web Worker) with no lock held, and takes the process's lock only to answer a system call or a page fault. A CPU makes the others stop first when it changes memory they share, ends
their process or signals their thread.

With one CPU a program is still told of 4, so that Go or Java starts several threads. They take turns, and one that waits in a loop of `YIELD` instructions gives way to the next.

Natively on four CPUs, four Python processes ran 3.6 times as fast as on one, and a DuckDB table scan 3.7 times. In a page, four Python processes took 12.1 s on one CPU, 7.2 s on two and 4.7 s on four
(Chrome on an Apple M5 Pro). A start that waits on itself gains little: Supabase's stack was ready in 23 s, not 25 s.

### Sockets and the host

A connection to an address outside the guest is given to the host, as from a guest with a kernel. The host reaches a server in the guest with `Board::tcp_connect`, `--publish` or `vm.connect(port)`.
In a page, which can't open connections of its own, HTTP, HTTPS and WebSockets go through the web relay as they do for a guest with a kernel: the page makes each request with `fetch()`. HTTPS needs the relay's certificate among those the program trusts.
Connections to the host don't survive a snapshot: after a restore they read as closed.

### Orphans

A process whose parent ended becomes a child of the first process, which should wait for it. A container's program often doesn't. With `reap_orphans` armless cleans them up, and the first process never hears of them.

## Snapshots

A snapshot has two parts: the machine (`save_state`), with its memory and files, and the program (`save_process` or `Process::save`), a few tens of KB. Restore the machine first. A pair saved natively restores in a page,
and the other way round. The number of CPUs may differ.

Say how long the pair was saved for, with `user_asleep_ms` or `Process::restore`'s `asleep`. The program's clocks go on by that much, and a timer that came due fires at once. A repeating timer signals once and counts what it missed.
The wall clock is always the host's. `armless-exec --restore` uses the age of the file.

A program started beside the first one (`spawn`) must be released before a save, since a snapshot can't keep the host's end of its pipes.

States saved by armless 0.14 and later still load.

## What it saves

A Go program with eight goroutines, as a snowglobe site on macOS:

<!-- chart: ; Less is better. -->

| | user mode | a stripped Linux | Alpine's `linux-virt` |
|---|---|---|---|
| snapshot | 2.5 MB | 22.1 MB | 50.6 MB |
| compressed | 0.6 MB | 3.6 MB | 10.2 MB |
| the machine's memory | 22 MB | 57 MB | 136 MB |

A Python prompt saved with its state restores in 120 ms. For speed, see [Native and browser](speed.md#native-and-browser), and
[what a system call costs](profiling.md#system-calls).

## Not yet

- A handler for the program's own faults: a fault ends the process, and SIGSEGV is not delivered.
- Running on [the hardware](hypervisor.md).
- Job control (stop and continue), queued real-time signals, namespaces.
- Descriptors, signal actions and directories shared by `clone` between processes. They are copied.
- `SOCK_SEQPACKET`, raw sockets, and UDP or IPv6 to the outside.
- Per-process I/O counts and `smaps` in `/proc`.

## The wasm exports

`armless.js` calls these for you. They matter only if you write a host of your own. Both `armless.wasm` and `armless-smp.wasm` are built from the `armless-user` crate, so
they have the machine's exports and these.

Make the machine as for Linux (`armless_create`, `armless_fs_load`, `armless_seed`). Then, in place of a boot:

| export | |
|---|---|
| `armless_user_exec(argv, len, env, len, cwd, len)` | start a program. `argv` and `env` are items that each end with a NUL. 0: started. 1: its files are being fetched, call again. -1: failed |
| `armless_user_plain_std(on)`, `armless_user_hostname(len)` | options for the next exec. The second returns where to write the name, at most 64 bytes |
| `armless_user_reap_orphans(on)` | see [Orphans](#orphans) |
| `armless_user_asleep_ms(ms)`, `armless_user_restore(ptr, len)` | restore a program, after `armless_state_*` restored the machine |
| `armless_user_save()` | the program's state, at `armless_buf`: its length, or 0 on failure |
| `armless_user_run(budget_ms)` | run it. 0: time ran out. 1: idle. 2: exited. 3: faulted, and `armless_error` says why. -1: no program |
| `armless_user_wake_ms()` | when an idle program is next due, or negative |
| `armless_user_waiting_for_input()`, `armless_user_waiting_on_blobs()` | why it is idle |
| `armless_user_exit_code()` | its status, or negative while it runs |
| `armless_user_input(ptr, len)`, `armless_user_close_input()`, `armless_user_resize(cols, rows)` | its terminal |
| `armless_user_kill(signal)` | signal it |
| `armless_user_spawn(...)` and `armless_user_spawn_*` | programs beside it: input, output, end, signal and release |

What the program prints and the files it needs come out of `armless_events`, as they do for Linux. [`user/src/wasm.rs`](../user/src/wasm.rs) documents each export.

With several CPUs, each worker calls `armless_user_run` for its own CPU. It returns 1 when that CPU has nothing to run, and the worker waits at `armless_smp_wake_addr`. The page's thread calls the others, while the CPUs run:

| export | |
|---|---|
| `armless_user_all_idle()`, `armless_user_all_wake_ms()` | whether no CPU has anything to run, and when the program is next due |
| `armless_user_poke()` | CPUs with nothing to run look again, after the page gave the machine a file or data |
| `armless_user_park()` | called by a worker before it stops for a snapshot |
