# Getting started

There are two ways to run armless: in a web page, or on your own computer. There are also two
kinds of machine:

| | runs | start it with |
|---|---|---|
| **A machine with a kernel** | Linux and everything above it | `boot` in a page, `armless-run` natively |
| **User mode** | one Linux program, with armless in place of the kernel | `user` in a page, `armless-exec` natively |

User mode starts faster and uses less memory. Pick a kernel when you need a whole system.

## In a page

Take these files from the [latest release](https://github.com/filipecabaco/armless/releases). They
belong together, so always take all of them from one release:

| file | |
|---|---|
| `armless.js` | the API |
| `armless.wasm` | the machine, with one CPU |
| `armless-smp.wasm` | the machine with several CPUs, if you want more than one |
| `armless-gpu.js` | [the GPU](gpu.md), if the guest needs it |
| `armless-vulkan-musl.tar.gz`, `armless-vulkan-gnu.tar.gz` | [the Vulkan driver](gpu.md#programs-that-use-vulkan), to unpack into the guest's filesystem |

```sh
gh release download -R filipecabaco/armless -p armless-web.tar.gz
tar xzf armless-web.tar.gz
```

Serve them with a kernel (`Image` or `Image.gz`) and an initramfs, and start the machine:

```html
<script src="armless.js"></script>
<script>
  const vm = new Armless({
    wasm: "armless.wasm",
    memory_mb: 512,
    boot: { kernel: "Image.gz", initrd: "initrd.cpio", cmdline: "console=hvc0" },
  });
  const text = new TextDecoder();
  vm.on("console", (bytes) => console.log(text.decode(bytes, { stream: true })));
  vm.on("error", (e) => console.error(e));
  vm.on("stop", ({ reason }) => console.log("stopped:", reason));
</script>
```

`console=hvc0` sends the kernel's output to the `console` event. Without a `cmdline` it goes to the
serial port, and to the `serial` event.

### More than one CPU

CPUs share memory between Web Workers, and browsers allow that only on a cross-origin isolated page.
Send these two headers with the page, then set `cpus`:

```text
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Embedder-Policy: require-corp
```

## Natively

You need Rust 1.97 or newer.

```sh
git clone https://github.com/filipecabaco/armless
cd armless
cargo build --release --workspace

# A machine with a kernel
ARMLESS_JIT=native build/release/armless-run \
  --kernel Image --initrd initrd.cpio --smp 2

# One program with no kernel: a static arm64 Linux binary
ARMLESS_JIT=native build/release/armless-exec ./hello
```

`ARMLESS_JIT=native` turns on the JIT. Without it everything is interpreted, which is slower.
`--help` on either command lists its options.

To use armless from your own Rust program, add the crate from a release's tag. It is not on
crates.io:

```toml
[dependencies]
armless = { git = "https://github.com/filipecabaco/armless", tag = "armless-v0.41.0" }
# only for user mode
armless-user = { git = "https://github.com/filipecabaco/armless", tag = "armless-v0.41.0" }
```

## A filesystem

A guest can have a root filesystem of its own. It is one JSON file that lists the tree, and a folder
of file contents named by their hash. Make one from any directory:

```sh
mkdir -p site
python3 tests/fs/fs2json.py --zstd --out site/filesystem.json rootfs/
python3 tests/fs/copy-to-sha256.py --zstd rootfs/ site/filesystem
```

Give it to a page as `filesystem: { json: "filesystem.json", baseurl: "filesystem/" }`, and to the
commands as `--fs site`. A file is fetched when the guest first reads it, so a large filesystem costs
nothing until it is used.

[snowglobe](https://github.com/filipecabaco/snowglobe) does all of this from a Docker image.

## Building the wasm files

```sh
rustup target add wasm32-unknown-unknown
rustup component add rust-src     # for the second build
sh build-wasm.sh                  # build/armless.wasm
SMP=1 sh build-wasm.sh            # build/armless-smp.wasm
```

You also need clang and lld, for the zstd decoder in [`lib/zstd`](../lib/zstd). `js/armless.js` is used
as it is.

## Cargo features

| feature | |
|---|---|
| `native-jit` | the native JIT, built with Cranelift. On by default |
| `hypervisor` | run guests [on the hardware](hypervisor.md) |
| `gpu` | `--gpu`: [the host's GPU](gpu.md) for the guest |
| `wasm-api` | compiles the browser's exports natively, to type-check them |

`armless-user` has `native-jit`, `gpu` and `wasm-api` too. To build with no Cranelift, turn off default
features on both crates.
