# Measuring

How to find out where the time goes before you change anything, from the quickest look to real programs. [Speed](speed.md) has the results most people want.

## Which tool

| to know | use |
|---|---|
| what one run did | [`armless-run --stats`](#one-run) |
| whether a change to the JIT or the CPU helped | [`bench/run.exs`](#the-benchmark-guest) |
| whether real programs got faster | [`bench/sites.exs`](#real-programs) |
| what a system call costs | [the system call benchmarks](#system-calls) |
| what one instruction, compile or snapshot costs | [`cargo bench`](#small-costs) |

## Measuring fairly

- **Take turns**: old, new, old, new. A computer that gets busy half way otherwise looks like a result.
- **Close other tabs** that run a machine. They take its CPU.
- **Leave out the first run**, or report it apart. It includes compiling.
- **Use a real program.** The benchmark guest runs long loops, which hides what entering and leaving compiled code costs.
- **Set `ARMLESS_JIT=native`** for native runs. Without it you are timing the interpreter.

## One run

`armless-run --stats` says what a run did as it ends:

```text
armless-run: 383995665 instructions on 1 CPU(s) in 1.13s (340.0 MIPS)
armless-run: cpu0: 383995665 instructions, 99.3% in compiled code (10140528 block runs, 37.6 instructions each), 9.66% of those handed to the interpreter
armless-run: cpu0: 28 modules compiled (28 natively, 0 failed, 25.1 ms compiling, 137 KiB of code), 0 pages invalidated, 2 flushes
```

| | |
|---|---|
| **in compiled code** | low means code that never got hot, or that kept being thrown away |
| **block runs, instructions each** | how often compiled code is entered. Each time costs a few nanoseconds, so short blocks add up |
| **handed to the interpreter** | instructions the JIT doesn't translate. Each is several times slower |
| **failed** | should be 0 |
| **pages invalidated, flushes** | compiled code dropped because the guest changed it, and all of it dropped at once |

`--fallbacks` also lists the instructions handed to the interpreter, most common first. It slows the run, so don't time with it. `--stats-json FILE` writes everything as JSON.

## The benchmark guest

```sh
elixir bench/run.exs                       # 5 runs with the interpreter and the native JIT
elixir bench/run.exs --modes native,wasm   # the native JIT, and the browser's in Node
elixir bench/run.exs --save before         # keep the results
elixir bench/run.exs --compare before      # after a change, compare with them
elixir bench/run.exs --profile native      # where the host's time goes (needs samply)
```

It builds `armless-run` and a small guest (`guest/bench.c`), whose phases each stress one thing:

| phase | |
|---|---|
| `int` | integer arithmetic, branches, byte stores |
| `mem` | loads and stores in order |
| `tlb` | random accesses over 16 MiB |
| `call` | indirect calls and returns |
| `fp64`, `fp32` | multiply-add loops |
| `u-*` | one instruction, 8 million times |
| `u-ttbr`, `u-isb` | a context switch, and the same without one |

The report has each phase's median and spread. With `--compare`, a change within the spread or 2% is marked `~`: that is noise. `tlb` is the noisiest, around 10%, so give it more `--runs`.

### Where the host's time goes

`--profile` records one run with [samply](https://github.com/mstange/samply) and lists the functions the CPU's thread spends its time in:

| | |
|---|---|
| `(JIT-compiled guest code)` | compiled code |
| `native_interp` | instructions handed to the interpreter |
| `native_read`, `native_write` | memory accesses that missed the fast table |

`samply load build/bench/profile-native.json` opens the whole profile. `--summarize P.json --thread vcpu0` summarizes any samply profile.

| variable | |
|---|---|
| `ARMLESS_JIT_PERF_MAP=1` | writes `/tmp/perf-<pid>.map`, so that samply can name compiled guest code |
| `ARMLESS_JIT_INVAL_STATS=1` | says at the end why compiled code was dropped |
| `ARMLESS_JIT_HELPER_STATS=1` | counts what is handed to the interpreter |
| `ARMLESS_JIT_CODE_DUMP=DIR` | writes the compiled code to `DIR`, to disassemble |
| `ARMLESS_EXEC_TRACE=1` | `armless-exec` prints every system call. `ARMLESS_EXEC_TRACE_NR=131,133` prints only those |
| `ARMLESS_EXEC_WAITS=1` | `armless-exec` says what each thread waits for when it stops |

## Real programs

```sh
elixir bench/sites.exs ../snowglobe                   # every site built in ../snowglobe/dist
elixir bench/sites.exs ../snowglobe --save main
elixir bench/sites.exs ../snowglobe --compare main    # after a change
elixir bench/sites.exs ../snowglobe --sites clojure --profile
```

This runs [snowglobe](https://github.com/filipecabaco/snowglobe) sites with their own commands, on the native JIT: Python, Clojure, Elixir, Postgres, Supabase, Node, Rust and shell tools. It reports each site's time, what the JIT compiled, and which
instructions still go to the interpreter.

Runs start cold, because snowglobe learns from every run and later ones would be faster by themselves. `--warm` starts them all from the same profile. `--armless DIR` measures another checkout.

Programs with a JIT of their own, such as Java, Elixir and Node, keep writing new code. armless drops what it compiled from those pages and interprets the new code until it is hot. On short commands a third to half of the time is in the interpreter.

## System calls

What four calls cost, on one cloud container on 2026-11-17:

| | user mode, native | user mode, Node | with a kernel, native | with a kernel, Node |
|---|---|---|---|---|
| `getppid` | 164 ns | 175 ns | 0.89 µs | 0.88 µs |
| read 64 bytes of `/dev/zero` | 257 ns | 262 ns | 1.6 µs | 1.6 µs |
| write and read a byte through a pipe | 475 ns | 586 ns | 5.7 µs | 5.4 µs |
| fork, exit, wait | 18 µs | 8.6 µs | 0.59 ms | 0.84 ms |

Under a kernel they cost 5 to 100 times as much, because armless also emulates the kernel's own work. The kernel matters too: Ubuntu's generic one took 2.5 to 3 times as long as the test kernel.

```sh
cargo bench -p armless-user --bench syscalls      # user mode, natively
node bench/syscalls.mjs                           # user mode, in Node
sh bench/machine-syscalls.sh KERNEL --wasm        # with a kernel, natively and in Node
```

## Small costs

```sh
cargo bench --bench machine     # an instruction interpreted and compiled, a page's compile, a snapshot
cargo bench --bench zstd        # the zstd decoder
```

`-- --save-baseline NAME` and `-- --baseline NAME` compare runs. A pull request runs all of these before and after its change, and comments with a table. That is one shared machine, so check a surprising result yourself.

## In tests

Some tests fail if code quietly goes back to the interpreter:

- The fuzzers in `src/jit/native.rs` and the bare-metal suite under the native JIT, if a block doesn't compile or fewer than 95% of the fuzzed blocks ran compiled.
- `translated_groups_never_reach_the_interpreter`, for instructions real programs use a lot.
- `benchmark_guest_stays_compiled`, for the benchmark guest as a whole.

## What helped

**Compiled pages that go on in one another** (2026-12-25). CPython ran 17 instructions each time it entered compiled code, and spent a quarter of its time finding the next block. CPython 3.14 on calls, dicts and string joins, on an Apple M5 Pro, in ms:

<!-- chart: ms; Milliseconds, less is better. -->

| | wasm JIT (Node 26) | native JIT |
|---|---|---|
| before | 311 | 218 |
| linked, with registers in locals (wasm) | 205 | - |
| and flags worked out only where read, one look per pair | 191 | 157 |
| and branches ahead in a page without the dispatch | 170 | 145 |

**Vector instructions in the browser** (2026-12-27), with Rust functions for AES, SHA and PMULL. In Node on Linux, in Chrome on an Apple M5 Pro, in MB/s:

<!-- chart: MB/s; MB/s, more is better. -->

| | before | after | on the computer |
|---|---|---|---|
| SHA-256 | 30 | 239 | 3,096 |
| SHA-512 | 29 | 203 | 1,738 |
| AES-128-GCM | 5 | 93 | 5,070 |
| ChaCha20-Poly1305 | 8 | 80 | 1,981 |
| base64, there and back | 8 | 36 | 3,792 |
| UTF-8 decoded | 10 | 194 | 2,743 |

Compiling LD3, ST4 and the like later that day took base64 to 111.

**Looking at the clock less often** (2026-12-27). In the browser, every 4096 instructions instead of 1024 took about 8% off Postgres and Python. 16384 took off no more. Timers were as punctual as before.

**Extenders** (2026-12-26). Programs started cold in user mode on an Apple M5 Pro, with extenders learned only from *other* programs of the same language. Medians of 5 runs, or 11 to 17 natively:

| | Node | Chrome 159 | native JIT |
|---|---|---|---|
| Python: nothing (startup) | −10% | −10% | −5% |
| Python: a loop | −17% | −18% | 0% |
| Python: JSON, regex, MD5 | −14% | −3% | −4% |
| Python: asyncio, dataclasses | −8% | −8% | −3% |
| Node: nothing (startup) | −27% | | |
| Node: a loop | −16% | | |
| Node: JSON | −9% | | |
| Node: SHA-256, gzip | −16% | | |

They also help a machine that already has a JIT profile: a loop got 14% faster, JSON 7% and asyncio 3%. Natively an extender adds only the 8 entry points nearest to the hot one, since hot code waits for Cranelift. With 32 the loop was 6% slower than with
none, and with 160, 12%.

## What did not pay

Read this before you try one of them again.

| tried | result |
|---|---|
| a lower compile threshold, natively | every site slower |
| a lower `jit_threshold` in the browser | 1024 was about 5% slower than 2048 on JSON and regular expressions, and 8% on starting Python |
| blocks that go on past a conditional branch (2026-11-17) | the benchmark guest about 11% slower |
| keeping guest registers in host registers round a loop (2026-11-17) | no gain on the loop, and the benchmark guest 4 to 15% slower |
| Cranelift's `opt_level=none` | 30% less compile time and Java, Elixir and Python 1 to 4% faster, but tight loops 7 to 23% slower |
| Cranelift's `single_pass` register allocator | every site 21 to 31% slower |
| compiling a page an extender knows sooner | Python's startup up to 14% slower. The gain is in compiling a page whole, not early |
| compiled atomics in the browser | a loop on a lock twice as fast, real programs 0 to 4% |
| `wasm-opt -O3` on `armless.wasm` | nothing |
| joining a compare with its branch while still storing the flags | nothing |

A block that branches to its own start does loop in place, which made one compiled loop 17% faster.
