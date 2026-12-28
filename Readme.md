# armless

armless is an arm64 computer written in Rust. It boots unmodified arm64 Linux in a browser tab,
as WebAssembly, and on your own machine, as a Rust crate or the `armless-run` command. It can also
run a single Linux program with no kernel at all.

The whole machine is Rust, devices included. The page or program around it only provides the time,
the files and the other end of network connections.

[snowglobe](https://github.com/filipecabaco/snowglobe) uses armless to turn Docker images into
static sites that restore a running app in the visitor's browser in about a second. armless started
as a fork of [v86](https://github.com/copy/v86).

## What it has

| | |
|---|---|
| **CPU** | ARMv8-A with floating point, SIMD, the crypto instructions and atomics. Up to 8 CPUs, each a Web Worker or a thread |
| **Speed** | An interpreter, and a JIT that compiles hot code to WebAssembly in a page and to host code natively. On Apple silicon and arm64 Linux a guest can also run [on the hardware itself](docs/hypervisor.md) |
| **Devices** | A serial port, a console, a 9p filesystem, a network card, a clock and an interrupt controller |
| **Files** | A root filesystem whose files are fetched when the guest first reads them |
| **Network** | HTTP, HTTPS and WebSockets go out through the page's `fetch()` or the native host. Other TCP can go through a WebSocket tunnel |
| **Snapshots** | Save the whole machine and restore it later or somewhere else: saved natively, it resumes in a page |
| **User mode** (experimental) | One Linux program with no kernel: Python, Node, Go, Java, Postgres and others run this way. See [User mode](docs/user-mode.md) |
| **GPU** (experimental) | Vulkan programs compute on the real GPU: through WebGPU in a page, through Metal, Vulkan, DX12 or GL natively. See [GPU](docs/gpu.md) |

## Quick start

In a page, with the files from a [release](https://github.com/filipecabaco/armless/releases):

```html
<script src="armless.js"></script>
<script>
  const vm = new Armless({
    wasm: "armless.wasm",
    memory_mb: 512,
    boot: { kernel: "Image.gz", initrd: "initrd.cpio", cmdline: "console=hvc0" },
  });
  // term is a terminal, such as xterm.js
  vm.on("console", (bytes) => term.write(bytes));
  term.onData((text) => vm.console_input(text));
</script>
```

Natively, from a checkout:

```sh
cargo build --release
ARMLESS_JIT=native build/release/armless-run --kernel Image --initrd initrd.cpio
```

[Getting started](docs/getting-started.md) explains both, and [Using armless](docs/usage.md) has an
example of each common task, for the browser and natively.

## Documentation

The same pages are at [armless.dev/docs](https://armless.dev/docs).

| To | Read |
|---|---|
| install it and start a first machine | [Getting started](docs/getting-started.md) |
| copy an example | [Using armless](docs/usage.md) |
| run ffmpeg, SQLite, pandas, pandoc or another program | [Run any program](docs/guides/programs.md), [Media](docs/guides/media.md), [Data](docs/guides/data.md), [Documents](docs/guides/documents.md) |
| look up an option, event or call | [Browser API](docs/browser-api.md), [Native API](docs/native-api.md) |
| make a machine faster | [Speed](docs/speed.md) |
| compute on the GPU | [GPU](docs/gpu.md) |
| understand it | [How it works](docs/how-it-works.md), then the [design notes](docs/armless.md) |
| change it | [Where things are](docs/map.md), [Testing and releases](docs/testing.md), [Measuring](docs/profiling.md) |

Coding agents can install [skills](skills/) for embedding armless and for its speed:
`npx skills add filipecabaco/armless`.

## License

BSD 2-Clause, see [LICENSE](LICENSE).
