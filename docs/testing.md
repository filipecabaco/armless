# Testing and releases

## Run the tests

These need nothing but the repository:

```sh
cargo test --release --workspace      # the CPU, the devices, user mode, and the Rust in these docs
sh build-wasm.sh && SMP=1 sh build-wasm.sh
node --test 'tests/js/*.test.mjs'     # armless.js, on that wasm
```

The rest compare armless with something else, or need a kernel, a browser or a filesystem:

| | |
|---|---|
| `tests/difftest/run.sh CLASS N SEED` | random instructions against QEMU. `CLASS` is `int`, `fp`, `simd`, `simds`, `ldst`, `crypto` or `lse`. `DUT=jit` tests the wasm JIT |
| `tests/linux/boot.sh`, `userspace.sh`, `smp.sh` | Linux on `armless-run`, with its output compared with QEMU's |
| `tests/linux/free-pages.sh` | free page reporting makes a snapshot smaller |
| `ARMLESS_9PFS=DIR cargo test --release --test vm` | a filesystem, a console, a snapshot and a restore, natively |
| `node tests/js/flow.mjs DIR [CPUS]` | the same through `armless.js`, with HTTP and port forwarding |
| `node tests/js/boot.mjs`, `run-bare.mjs`, `alpine.mjs` | kernels, bare-metal binaries and a real Alpine through `armless.js` |
| `node tests/js/browser.mjs --browser chrome GUEST_DIR` | the self-tests in a real browser: `chrome`, `firefox` or `safari` |
| `node tests/js/user.mjs SITE` | a real program in user mode, by hand |
| `elixir vulkan/tests/khronos/run.exs` | the Vulkan driver against [Khronos's tests](gpu.md#how-it-is-tested) |
| `ARMLESS_TEST_CPUS=4 cargo test --release -p armless-user` | user mode on four CPUs |
| `ARMLESS_TEST_CPUS=4 node --test tests/js/user-api.test.mjs` | the same through `armless.js` |

[Where things are](map.md#tests) says what each test file checks, and [Measuring](profiling.md) has the benchmarks.

## Test filesystems

The scripts under [`tests/fs`](../tests/fs) make them:

| | |
|---|---|
| `make-9pfs.sh` | a test image |
| `alpine/` | a real Alpine |
| `fs2json.py`, `copy-to-sha256.py` | [any directory](getting-started.md#a-filesystem). Files of 2 MiB and more are split into chunks (`--chunk-threshold`, or `--no-chunks`) |

## What CI runs

[`ci.yml`](../.github/workflows/ci.yml) runs the unit tests with and without overflow checks, the lints, the wasm builds and the `armless.js` tests. It boots Linux natively, with the native JIT, through `armless.js` and on the hardware where
the runner has it, and compares the output with QEMU. The self-tests and a kernel also run in Chrome, Firefox and Safari.

[`bench.yml`](../.github/workflows/bench.yml) benchmarks a pull request before and after its change, and comments with the comparison.

## Releases

A push to `main` that changes the version in `Cargo.toml` publishes a release called `armless-v<version>`. It has:

| file | |
|---|---|
| `armless.js`, `armless.wasm`, `armless-smp.wasm` | the machine for a page |
| `armless-gpu.js` | the GPU for a page |
| `armless-vulkan-musl.so.zst`, `armless-vulkan-gnu.so.zst` | the Vulkan driver a host puts into its guests, made by `vulkan/guest/package.sh` |
| `armless-vulkan-musl.tar.gz`, `armless-vulkan-gnu.tar.gz` | the same, to unpack into a guest whose files armless doesn't serve |
| `armless-web.tar.gz` | the page's files, with the licenses and the docs |

The crates are not on crates.io. Native programs use them as [git dependencies](getting-started.md#natively) on the release's tag.
