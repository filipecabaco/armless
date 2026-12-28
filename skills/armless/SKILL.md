---
name: armless
description: Use when embedding or running armless, the AArch64 emulator (armless.js, `new Armless({...})`, armless.wasm, `armless-run`, `armless-exec`, the Rust crate), or when finding your way in its repository. Covers starting a machine in a page, in Node and natively, and the usual mistakes. Speed is armless-performance; turning a Docker image into a page is snowglobe.
---

# armless

An arm64 machine in Rust: compiled to WebAssembly it runs in a page through `js/armless.js`, natively it is a crate and two commands. It runs in one of two modes:

| Mode | Runs | Start it with |
|---|---|---|
| Machine | a Linux kernel (or a bare-metal binary) and all above it | `boot`, or `initial_state` (a snapshot) |
| User | one arm64 Linux program with no kernel: smaller and faster, one CPU in a page | `user`, or `initial_state` with `user_state` |

For a page that runs an app from a Docker image, use snowglobe: it makes the filesystem, the snapshot and the page. Use armless itself for anything else.

## In a page

Take the files from a release (`gh release download -R filipecabaco/armless -p armless-web.tar.gz`) or build them (`sh build-wasm.sh`, and `SMP=1 sh build-wasm.sh` for more than one CPU).

```js
const vm = new Armless({
  wasm: "armless.wasm", memory_mb: 512,
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  user: { argv: ["python3"], env: ["PATH=/usr/bin:/bin", "TERM=xterm-256color"], cwd: "/" },
});
vm.on("console", (bytes) => term.write(bytes));
vm.on("error", (e) => console.error(e));
await vm.ready;
```

## Natively

```sh
cargo run --release --bin armless-run -- --kernel Image --initrd initrd.cpio --smp 2
cargo run --release --bin armless-exec -- --fs site/system python3      # a program, no kernel
```

Both interpret unless asked for more: `ARMLESS_JIT=native` compiles hot code, and a build with `--features hypervisor` run with `ARMLESS_HV=1` puts a kernel on the computer's own cores where it can (Apple silicon, signed for it; Linux arm64 with KVM): docs/hypervisor.md.

## The GPU

A guest program that computes with Vulkan (llama.cpp, for one) runs on the real GPU with armless's driver in its filesystem: unpack `armless-vulkan-musl.tar.gz` (Alpine) or `armless-vulkan-gnu.tar.gz` (glibc) from the release into the guest's root, and install the system's Vulkan loader there. In a page load `armless-gpu.js`, set `network` and call `ArmlessGPU.attach(vm)`; natively add `--gpu` to a build with `--features gpu`. Compute only: no images, graphics pipelines or windows. docs/gpu.md has the rest.

## Usual mistakes

- `armless.js`, `armless.wasm` and `armless-smp.wasm` go together: take all from one release.
- More than one CPU needs `armless-smp.wasm` beside the other and a cross-origin isolated page (COOP `same-origin`, COEP `require-corp` or `credentialless`).
- A snapshot restores only onto the machine it was saved from: the same `memory_mb`, `cpus`, `filesystem`, and `console`, `network` and `free_page_reporting` on or off.
- No network without `network`. In a page the guest's HTTP goes out as `fetch()`, so servers must allow CORS; other TCP needs `tunnels`; private addresses need `allow_private`.
- Listen to `error` and `stop`: a machine that ends says why only there.
- `vm.destroy()` when done, or its memory stays.

## In the repository

| For | Read |
|---|---|
| Examples, in a page and natively | docs/usage.md |
| Options, events and calls of armless.js | docs/browser-api.md |
| The commands and the Rust crates | docs/native-api.md |
| Which file does what | docs/map.md |
| The GPU and the Vulkan driver | docs/gpu.md |
| How it works | docs/how-it-works.md, then docs/armless.md and docs/user-mode.md |
| Speed | the skill armless-performance, docs/profiling.md |
| How each check is run | `.github/workflows/ci.yml` |

The tests that need nothing else: `cargo test --release --workspace`, `node --test 'tests/js/*.test.mjs'` (after both wasm builds). In real browsers: `node tests/js/browser.mjs --browser chrome|firefox|safari GUEST_DIR` (Safari opens a tab in the person's own).
