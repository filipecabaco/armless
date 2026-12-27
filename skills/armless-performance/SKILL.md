---
name: armless-performance
description: Use when armless is slow, when choosing or tuning its speed options (jit_threshold, jit_link, jit_merge, jit_refresh, jit_compact, jit_simd, jit_sqrt, jit_smp_stores, long_runs, large_tlb, write_filter, low_memory, jit_profile, extenders), when comparing it across browsers or versions, or when changing its JIT, interpreter or memory code for speed. Covers which lever to try first, measuring fairly, and what a change must prove. For a snowglobe site use snowglobe-tuning.
---

# armless and speed

## Making a machine faster without changing armless

In the order it pays:

1. The newest release.
2. User mode instead of a kernel, if it is one program: its system calls cost a tenth or less.
3. With `initial_state` and one CPU, a `jit_profile` of a run like the real one (`vm.jit_profile()`): its code is compiled at the start.
4. `extenders` (`vm.extender(name)`, or `armless-run --learn`), for code that profile doesn't have, or with no snapshot. They know a program by its code: the same build of it only.
5. The options below. The defaults are what measured best, so expect a few percent at most: tuned for two sites they gained 4% and nothing.

| Option | Worth trying |
|---|---|
| `jit_threshold` | The one that depends on the program: 512 to 8192 (default 2048). Lower compiles sooner and more, higher less. |
| `jit_link` | `"loop"` or `false`, to compare or to work around a browser. Don't force `true`: Safari 27.0 to 27.2 can crash on it; the default knows. |
| `jit_refresh` | On by default in Firefox only, which needs it. |
| `jit_merge`, `jit_compact`, `jit_simd`, `jit_sqrt`, `jit_smp_stores`, `long_runs`, `jit_hints`, `jit_large_tables`, `large_tlb`, `write_filter`, `low_memory` | On by default and better on. Turn one off to find out whether it causes a problem. |

What each does is in the Readme's options. None of them changes what the guest computes: if one does, that is a bug to report, with the option that shows it.

A snapshot keeps the CPU features its machine started with. One made before armless had the AES and SHA instructions keeps programs from using them: make it again.

## Measuring

- **Take turns**: default, candidate, default, candidate. A computer that gets busy half way otherwise looks like a result.
- Confirm a winner in fresh runs: the best of a dozen noisy tries looks better than it is.
- Compare in the browser that matters. Node is V8, as Chrome is; Firefox and Safari behave otherwise.
- Leave out the first run, or report it apart: it includes compiling.
- Use a real program. The benchmark guest runs long loops and hides what entering and leaving compiled code costs.
- The benchmark comment on a pull request is one shared x86_64 runner: 5 to 15% there has turned out to be nothing. Run `cargo bench` on both versions, in turns, before believing or dismissing it.

Tools, all in docs/profiling.md: `armless-run --stats` (what compiled, what didn't), `--fallbacks` (instructions the JIT hands to the interpreter), `bench/run.exs` with `--save` and `--compare`, `bench/sites.exs` (real programs), `cargo bench`.

## Changing armless for speed

1. Find where the time goes first. docs/profiling.md also lists what was tried and did not pay: read it before trying it again.
2. Give a change to the browser's JIT an option that turns it off, on by default where it helps. Add it to `jit_settings` and `jit_setup` in js/armless.js (the page and its workers both use them), to the Readme's options with what it gained, and to the variants in tests/js/browser.mjs.
3. Leave native runs as they were, or measure them too: `bench/run.exs --modes native,wasm`, and `sh tests/linux/native.sh DIR jit` and `hv`.
4. Prove it in Chrome, Firefox and Safari: what helps one can slow or crash another.
5. Results stay the same with the option on and off: the self-tests, Linux, and `tests/difftest` against QEMU. For SIMD, a new translation gets a family in `tests/js/simd-fuzz.mjs`, which runs random programs compiled and interpreted.
6. Write down what did not pay as well, in docs/profiling.md, with the numbers.
