# Speed

armless emulates a CPU, so a program runs slower in it than on the computer underneath. This page says
how much slower, in a page and natively, and what you can do about it.

## Native and browser

There are three ways to run the same guest:

| | what runs its code | where |
|---|---|---|
| **In a page** | the JIT, to WebAssembly, which the browser compiles again | any recent browser |
| **Native JIT** | the JIT, to the computer's own instructions | any computer. Set `ARMLESS_JIT=native` |
| **On the hardware** | the CPU itself | [Apple silicon, or arm64 Linux with KVM](hypervisor.md). Needs a guest kernel |

The same Python script on each, in milliseconds. Less is better:

<!-- chart: ms; Milliseconds, less is better. -->

| Python 3 under Linux | in Chrome | native JIT | on the hardware |
|---|---|---|---|
| a loop of 600,000 steps | 420 | 417 | 18 |
| JSON, there and back 4 times | 158 | 191 | 8 |
| a regular expression, 4 times | 27 | 27 | 1 |
| SHA-256 of 8 MiB | 29 | 110 | 3 |
| 20,000 `os.stat` calls | 484 | 604 | 192 |

And with [no kernel](user-mode.md), where armless answers the system calls:

<!-- chart: ms; Milliseconds, less is better. -->

| Python 3 in user mode | in Chrome | native JIT |
|---|---|---|
| a loop of 600,000 steps | 406 | 428 |
| JSON, there and back 4 times | 139 | 171 |
| a regular expression, 4 times | 25 | 25 |
| SHA-256 of 8 MiB | 29 | 112 |
| 20,000 `os.stat` calls | 136 | 160 |

What to take from them:

- **A page is as fast as the native JIT.** For ordinary code they are within about a quarter of each other.
- **Crypto is faster in a page**, about 4 times here. The browser build has Rust functions for AES and SHA, and
  the native JIT still hands those instructions to the interpreter.
- **The hardware is in another class.** It ran Python code about 20 times faster than either JIT, and SHA-256 11 times faster than Chrome. If you have it and your
  guest has a kernel, use it.
- **User mode makes system calls cheap.** `os.stat` took about a quarter of the time it takes under a kernel.
- **The first run is slower**, while code is still being compiled. The first JSON run took twice as long as the best one,
  both in Chrome and natively. A [JIT profile](#making-a-machine-faster) helps with that.

Measured with armless 0.40.1 on an Apple M5 Pro with macOS 26.7, on 2026-12-28, in Chrome 159 (headless) and with one CPU. Each
figure is the best of 6 rounds inside the guest, and the median of 3 machines. Python is Alpine's, on Linux 6.18.

### Which to choose

| you want | use |
|---|---|
| visitors to run it with nothing to install | a page |
| a server or a command to run guests, anywhere | the native JIT |
| the most speed, on Apple silicon or arm64 Linux | the hardware |
| more than one program at a time in a page | several `cpus`, with a kernel |

They mix. A snapshot saved natively resumes in a page, so you can prepare a machine on a server and hand it to the browser.

## Next to no emulation at all

Node's own crypto and text functions, in a guest in Chrome and directly on the same computer. MB/s, more is better:

<!-- chart: MB/s; MB/s, more is better. -->

| | in the page | on the computer |
|---|---|---|
| SHA-256 | 239 | 3,096 |
| SHA-512 | 203 | 1,738 |
| AES-128-GCM | 93 | 5,070 |
| base64, there and back | 111 | 3,792 |
| UTF-8 decoded | 194 | 2,743 |

This is the hardest case for an emulator: on the computer, each of these is a few instructions made for the job.

## Making a machine faster

Try these in order. The first ones gain the most.

1. **Use the newest release**, and make the snapshot again with it. A snapshot keeps the CPU features it was started with, so an old
   one can't use the AES and SHA instructions.
2. **Drop the kernel** if you run one program: [user mode](user-mode.md).
3. **Add a JIT profile** if you start from a snapshot. Do once what your visitors will do, save what was compiled, and give it to every
   machine restored from that snapshot.
4. **Add an extender** for programs the profile didn't cover, or if you have no snapshot. It recognises a program by its code, so it
   works in any machine with the same build of that program.
5. **Tune the options** last. The defaults are what measured best. `jit_threshold` is the only one that depends on the program, and tuning it and
   others gained 4% on one site and nothing on another.

In a page:

```js
// Once, after running what visitors run
const profile = await vm.jit_profile();
const extender = await vm.extender("python");

// Then, in every page
new Armless({
  wasm: "armless.wasm",
  initial_state: "state.bin.zst",
  jit_profile: "jit-profile.bin",
  extenders: ["python.ext"],
});
```

Natively:

```sh
export ARMLESS_JIT=native
armless-exec --fs site --learn python.ext python3 train.py
armless-exec --fs site --extender python.ext python3 app.py
```

None of this changes what the guest computes, and all of it can be [turned off](browser-api.md#speed-options).

## From 0.39.1 to 0.40.0

Two sites on two CPUs, built with [snowglobe](https://github.com/filipecabaco/snowglobe) on each release, in Chrome on an Apple M5 Pro.
Medians of 5 runs, taken in turns, on 2026-12-27:

<!-- chart landing: ; Less is better. -->

| | 0.39.1 | 0.40.0 | |
|---|---|---|---|
| Supabase: sign up | 981 ms | 788 ms | 20% less |
| Supabase: add three notes | 866 ms | 617 ms | 29% less |
| Supabase: search them three times | 707 ms | 487 ms | 31% less |
| Java: count 480,000 strings in a map | 2,357 ms | 1,781 ms | 24% less |
| Java: match 60,000 strings | 1,609 ms | 1,124 ms | 30% less |

The Supabase commands are like the ones its profile was recorded from, so they gain the most from it.

[Measuring](profiling.md) says how to time your own guest, and what was tried that did not pay.
