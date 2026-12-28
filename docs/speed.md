# Speed

armless emulates a CPU, so a program runs slower in it than on the machine underneath. This page has
what narrows the gap, what a page can do about it, and how large it still is.

## What armless does

- **Compiles what runs often.** Code starts in an interpreter. A page of it that gets hot is compiled,
  to WebAssembly in a browser and to the host's instructions natively, and compiled pages go straight
  on in one another.
- **Uses the browser's vector instructions.** In a page, the guest's integer and byte SIMD becomes
  WebAssembly's SIMD. AES, SHA and PMULL, which WebAssembly has no instructions for, are functions of armless's.
- **Starts warm.** A restored machine can compile what an earlier run used before it is asked for, on
  every CPU.
- **Runs on the host's cores where it may.** Natively, on Apple silicon and arm64 Linux, a guest with a
  kernel can run on the hardware itself: [hardware virtualization](hypervisor.md).

## Making a machine faster

In the order it pays:

1. **The newest release**, with the snapshot made again. A snapshot keeps the CPU features its machine
   started with, so programs in an old one don't use the AES and SHA instructions.
2. **No kernel**, if it is one program: with `user` in place of `boot`, armless answers its system
   calls itself.
3. **A JIT profile**, with a snapshot: run what your visitors will, keep what was compiled, and give it
   to every machine restored from that snapshot.
4. **An extender**, for programs the profile didn't run, or with no snapshot. It knows a program by its
   code, so it works in any machine with the same build of it.
5. **The options.** The defaults are what measured best. `jit_threshold` is the one that depends on the
   program, and tuning two sites with it and others gained 4% and nothing.

```js
// Once, after running what visitors run
const profile = await vm.jit_profile();
const extender = await vm.extender("python");

// Then, in every page
new Armless({
  initial_state: "state.bin.zst",
  jit_profile: "jit-profile.bin",
  extenders: ["python.ext"]
});
```

None of these changes what the guest computes. Every one can be turned off, to compare or to work
around a browser: see the [options](../Readme.md#options).

## 0.39.1 and 0.40.0

Two sites on two CPUs, each built afresh with [snowglobe](https://github.com/filipecabaco/snowglobe) on
both releases, in Chrome on an Apple M5 Pro. Medians of 5 runs, in turns, on 2026-12-27:

| | 0.39.1 | 0.40.0 | |
|---|---|---|---|
| Supabase: sign up | 981 ms | 788 ms | 20% less |
| Supabase: add three notes | 866 ms | 617 ms | 29% less |
| Supabase: search them three times | 707 ms | 487 ms | 31% less |
| Java: count 480,000 strings in a map | 2,357 ms | 1,781 ms | 24% less |
| Java: match 60,000 strings | 1,609 ms | 1,124 ms | 30% less |

The Supabase commands are like those its build recorded a profile from, so they gain the most from it.

## Next to native

Node's own crypto and text functions in a guest, in the same browser and on the same computer, in MB/s:

| | in the page | native |
|---|---|---|
| SHA-256 | 239 | 3,096 |
| SHA-512 | 203 | 1,738 |
| AES-128-GCM | 93 | 5,070 |
| base64, there and back | 111 | 3,792 |
| UTF-8 decoded | 194 | 2,743 |

These are the hardest case: natively, each is a few instructions made for it. How to measure your own, and
what was tried that did not pay, is in [Measuring](profiling.md).
