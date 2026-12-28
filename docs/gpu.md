# GPU (experimental)

An arm64 Linux program in the guest can use the real GPU: the visitor's in a page, the computer's natively. It uses Vulkan, as on any Linux, and
armless brings the driver. The program doesn't know whether a browser or a native host does the work.

This covers compute: language models, simulations, renderers that draw with compute shaders. It doesn't cover graphics pipelines, images or windows.
The guest's kernel needs no changes, and user mode works too.

Try it: [one Vulkan program, natively and in a tab](https://armless.dev/examples/gpu), [a shader you edit while it draws](https://armless.dev/examples/shader)
and [llama.cpp](https://armless.dev/examples/llama).

## How it works

![A Vulkan program, the Vulkan loader and armless's driver run in the guest. The driver's work goes to the page's WebGPU, or to wgpu on a computer](img/gpu.svg)

1. armless puts its driver into the guest as the machine starts. The program loads Vulkan, and the system's loader finds the driver as it would any other.
2. The driver turns the program's SPIR-V shaders into WGSL, WebGPU's language, and sends its commands to `gpu.internal:7070`, an address only armless answers.
3. The page runs them with WebGPU, or the native host with [wgpu](https://wgpu.rs) on Metal, Vulkan, DX12 or GL.

The guest's CPU is still emulated, and only the shaders run on the GPU. Everything sent goes through the guest's network card, so uploading large buffers is the
slow part. A program can also skip Vulkan and [speak to that address itself](#without-vulkan).

## Programs that use Vulkan

[Turn the GPU on](#turn-it-on), and armless puts its driver into the guest's filesystem before the program starts: the build for the C library it finds there,
musl (Alpine) or glibc (Debian and most others). The guest needs only the Vulkan loader, as on any Linux: `vulkan-loader` on Alpine, `libvulkan1` on Debian.
Ask what a program will find:

```sh
apk add vulkan-loader vulkan-tools   # in the guest, or as its filesystem is made
vulkaninfo --summary   # the GPU's name, driverName = armless, and WebGPU, Metal or Vulkan behind it
```

- A machine restored from a snapshot has the driver it was saved with. Save it with the GPU on.
- armless can do this where it serves the guest's files: in user mode, and for a Linux with `filesystem`. For a guest on an initramfs or a disk of its own,
  unpack `armless-vulkan-musl.tar.gz` or `armless-vulkan-gnu.tar.gz` from the [release](https://github.com/filipecabaco/armless/releases) into its root.

llama.cpp from Alpine's packages, with nothing changed, gives the same text on the emulated CPU, on Metal and on WebGPU.

What the driver has:

- Vulkan 1.2's compute: storage and uniform buffers, arrays of them, push constants, specialization constants, indirect dispatch, copies, fills, fences, events
  and timeline semaphores.
- 8-bit and 16-bit numbers in buffers, and any layout Vulkan allows. WGSL has neither, so the driver rewrites the shader to use 32-bit words.
- No images, no graphics pipelines and no windows. A program that asks for them is told they aren't supported.
- No dispatch from a workgroup other than 0, and no order between workgroups' reads and writes within one dispatch, which WebGPU doesn't have.

The driver turns SPIR-V shaders into WGSL with [naga](https://github.com/gfx-rs/wgpu/tree/trunk/naga). `ARMLESS_VK_LOG=1` in the guest's environment prints the
Vulkan functions a program asks for that the driver lacks, and `ARMLESS_VK_DUMP=1` prints each shader's WGSL.

### How it is tested

The Khronos Group, which makes Vulkan, publishes its own tests. The ones about compute, buffers and memory run on the driver, once against wgpu and once against
the browser's code on Dawn, Chrome's WebGPU:

| of 117,445 tests | natively (wgpu) | WebGPU (Dawn) |
|---|---|---|
| pass | 15,015 | 15,009 |
| fail | 323 | 326 |
| skipped, because they need a feature the driver says it lacks | 102,107 | 102,110 |

That was on an Apple M5 Pro. Three tests pass natively and not on WebGPU, which is stricter about barriers and pointers. All but about 40 of the failures come
from tests that also draw a picture. [`known.txt`](../vulkan/tests/khronos/known.txt) lists each one with its reason, and
[`run.exs`](../vulkan/tests/khronos/run.exs) runs them again, with one line of the tests patched as it explains. This isn't Khronos's conformance process, and the driver hasn't been through it.

## Turn it on

### In a page

Load `armless-gpu.js` after `armless.js`, and set `gpu`:

```html
<script src="armless.js"></script>
<script src="armless-gpu.js"></script>
<script>
  const vm = new Armless({
    wasm: "armless.wasm",
    filesystem: { json: "filesystem.json", baseurl: "blobs/" },
    user: { argv: ["vulkaninfo", "--summary"], env: ["PATH=/usr/bin:/bin"] },
    gpu: true,
  });
</script>
```

Serve `armless-vulkan-musl.so.zst` and `armless-vulkan-gnu.so.zst` from the release beside `armless.wasm`. A page fetches the one its guest needs, about 0.6 MB, and
only with `gpu` on.

The guest reaches the GPU over a network card. Without a `network` of its own it gets one that lets nothing else out.

The browser must have WebGPU, and the page must be on https or localhost. Without it the guest's connection is refused, and the program can say so or use
the CPU.

`gpu` can also be an object:

| option | default | |
|---|---|---|
| `max_memory` | 2 GiB | bytes of buffers the guest may hold |
| `max_objects` | 1,048,576 | buffers, shaders, pipelines and bind groups it may hold |
| `max_connections` | 16 | connections it may have open |
| `adapter` | high performance | what to pass to `requestAdapter` |
| `gpu` | `navigator.gpu` | another WebGPU, such as Dawn's in Node |
| `host`, `port` | `gpu.internal`, 7070 | where the guest finds it |
| `nudge` | in Firefox | send empty work while a read waits. Firefox otherwise notices finished work only every 100 ms or so |
| `log` | `console.warn` | where warnings go |
| `driver` | beside `wasm` | `{ musl, gnu }`: where the drivers are, URLs or bytes. `false` leaves the guest with its own |

`ArmlessGPU.attach(vm, options)` takes the same options but `driver` for a machine that is already made with a `network`, and puts no driver in. It returns a function
that stops answering new connections.

### Natively

Build with the `gpu` feature and add `--gpu`:

```sh
cargo build --release -p armless-user --features gpu
ARMLESS_JIT=native build/release/armless-exec --gpu --fs FS /usr/bin/vulkaninfo --summary

cargo build --release --bin armless-run --features gpu
ARMLESS_JIT=native build/release/armless-run \
  --gpu --kernel Image --initrd initrd.cpio
```

The driver is an arm64 Linux library, which cargo can't build along with the host. Get it in one of two ways:

```sh
# from the release, found as armless runs
gh release download -R filipecabaco/armless -p 'armless-vulkan-*.so.zst' -D driver
export ARMLESS_VULKAN=$PWD/driver

# or from the repository, before cargo build, which then embeds it. Needs Zig, jq and zstd
rustup target add aarch64-unknown-linux-musl aarch64-unknown-linux-gnu
sh vulkan/guest/package.sh
```

With `--gpu` alone the guest reaches the GPU and nothing else. Add `--net` for a network as well. `ARMLESS_GPU_MEMORY_MB` changes how much GPU
memory it may use (4096).

In your own program, link `gpu.internal` to a `Gpu` from the `armless-gpu` crate:

```rust,ignore
use std::sync::Arc;
use armless_gpu::server::{self, Gpu};

let gpu = Arc::new(Gpu::new().ok_or("no GPU")?);
let (name, port, url) = armless_gpu::link_spec();
host.set_links(vec![Tunnel { host: Some(name), port, url }]);
host.set_link_dialer(Arc::new(move |_| Some(server::connect(gpu.clone()))));

// The Vulkan driver, once the filesystem is loaded and before the guest starts
if let Some(libc) = board.guest_libc() {
    if let Some(driver) = armless_gpu::driver::load(libc.name())? {
        board.install_vulkan_driver(&driver)?;
    }
}
```

The machine needs `net: true` in its `DeviceConfig`, and the host `network: true`. `Egress { deny_all: true, .. }` keeps everything but the GPU out of
reach.

To share a GPU from another process, run `armless-gpu-server` and reach it through a tunnel:

```sh
cargo build --release -p armless-gpu
build/release/armless-gpu-server 127.0.0.1:7070 &
build/release/armless-exec --net --allow-private \
  --tunnel gpu.internal:7070=tcp://127.0.0.1:7070 ./my-gpu-program
```

## How fast it is

Alpine's llama.cpp with its Vulkan backend, run by `armless-exec --gpu` with the native JIT on an Apple M5 Pro (Metal), on 2026-12-28, beside the same program on the
guest's emulated CPU with one thread:

<!-- chart: ; Milliseconds a token. Less is better. -->

| | on the GPU | on the emulated CPU |
|---|---|---|
| smollm2, 135 million weights (271 MB) | 51 ms | 2,031 ms |
| stories15M, 15 million weights (19 MB) | 17 ms | 44 ms |

The GPU is hardly busy with models this small: most of each token is the guest's CPU recording commands, so a larger model gains more.

[The room on the site](https://armless.dev/examples/gpu), 640 by 400 with 24 rays a pixel, takes 9 ms a frame, which includes bringing each picture back into the guest.

## Run a language model

With Alpine's packages (3.25 or later) in the guest and [the GPU on](#turn-it-on):

```sh
apk add llama-completion libggml-vulkan libggml-cpu vulkan-loader
llama-completion -m model.gguf -ngl 99 -t 1 -p "Hello"
```

`-ngl 99` puts every layer on the GPU. `-t 1` matters: llama.cpp's other CPU threads only wait, and on emulated CPUs that takes time from everything else.
Its first run compiles its shaders, which takes a few seconds.

snowglobe's `examples/ollama` serves Ollama's models with Ollama's API, over llama.cpp's WebGPU backend.

## Without Vulkan

A program can send its WebGPU commands to `gpu.internal:7070` itself. It then needs no driver and no shader translation, and its shaders are WGSL text.

### In C++

`gpu/guest/include/webgpu/webgpu_cpp.h` is a single header with the parts of Dawn's WebGPU API that compute needs. Code written for Dawn builds against
it:

```cpp
#include <webgpu/webgpu_cpp.h>

wgpu::Instance instance = wgpu::CreateInstance(); // connects to gpu.internal:7070
instance.RequestAdapter(nullptr, wgpu::CallbackMode::WaitAnyOnly, on_adapter);
// then as usual: a device, a shader, a pipeline, a dispatch, a buffer mapped back
```

Build it as a static arm64 Linux program. Zig is an easy cross compiler:

```sh
zig c++ -target aarch64-linux-musl -O2 -s -static -std=c++17 \
  -I gpu/guest/include program.cpp -o program
```

[`gpu/guest/tests/transfers.cpp`](../gpu/guest/tests/transfers.cpp) is a whole program. llama.cpp's WebGPU backend builds against this header too, unchanged:
`gpu/guest/build-llama.sh LLAMA_CPP_SRC` makes a static arm64 build. It needs a GPU with `shader-f16`, and uses the CPU without one.

### In Rust

The `armless-gpu` crate without its default features is a small client with no dependencies:

```rust,ignore
use armless_gpu::wire::{usage, Client};

let mut gpu = Client::new(stream); // a TcpStream to gpu.internal:7070, buffered
println!("{}", gpu.hello()?.adapter);

let input = gpu.create_buffer(bytes, usage::STORAGE | usage::COPY_DST)?;
let output = gpu.create_buffer(bytes, usage::STORAGE | usage::COPY_SRC)?;
gpu.write_buffer(input, 0, &data)?;

let shader = gpu.create_shader(DOUBLE)?; // the WGSL below
let pipeline = gpu.create_pipeline(shader, "main")?;
let group = gpu.create_bind_group(pipeline, 0, &[(0, input, 0, 0), (1, output, 0, 0)])?;
gpu.dispatch(pipeline, &[(0, group)], workgroups, 1, 1)?;
let result = gpu.read_buffer(output, 0, bytes)?;
```

```wgsl
@group(0) @binding(0) var<storage, read> input: array<f32>;
@group(0) @binding(1) var<storage, read_write> output: array<f32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
  if (id.x < arrayLength(&output)) { output[id.x] = input[id.x] * 2.0; }
}
```

[`gpu/examples/vecadd.rs`](../gpu/examples/vecadd.rs) is a whole program that adds two vectors:

```sh
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release -p armless-gpu \
  --example vecadd --no-default-features --target aarch64-unknown-linux-musl
build/release/armless-exec --gpu build/aarch64-unknown-linux-musl/release/examples/vecadd
```

### Errors

A command that fails without a reply of its own, such as a shader that doesn't compile, is reported at the next reply. The connection goes on. A page and a native
host report the same errors at the same points, though their wording differs.

## Limits

Each guest has one budget for all its connections, so opening more of them gets it no more of the GPU:

| | in a page | natively |
|---|---|---|
| memory in buffers | 2 GiB | 4 GiB |
| objects | 1,048,576 | 1,048,576 |
| connections | 16 | 16 |
| one message | 256 MiB | 256 MiB |
| one shader | 256 KiB | 256 KiB, 4,096 operators in a statement and 1,024 `else if`s |

Change them with `gpu`'s options in a page, and with `Gpu::with_limits` or `ARMLESS_GPU_MEMORY_MB` natively.

- A buffer past the budget is an error at the next reply. Destroying a buffer, or closing the connection that made it, gives the memory back.
- A connection past the limit is refused.
- A guest that sends faster than the GPU works is made to wait. In a page at most 32 MiB of whole messages wait to run.
- Everything that connects to one `armless-gpu-server` shares one budget.

## The protocol

You need this only to write a client of your own. [`gpu/src/wire.rs`](../gpu/src/wire.rs) has every message.

- Numbers are little-endian. A message is a `u32` length, then that many bytes. A command's first byte says which it is.
- The guest numbers its own objects, so only `Hello`, `ReadBuffer` and `Finish` wait for a reply.
- A reply starts with a status byte: 0, or 1 and the first error since the last reply.
- Buffer usages are WebGPU's `GPUBufferUsage` bits.

Both hosts gather dispatches and copies and submit them together: before a write, a read or `Finish`, and after every 64 dispatches. One very long submission could
make the operating system take the GPU away. If that happens, every later reply says the device was lost.

The C++ header follows WebGPU's order. Commands are recorded in the guest and sent by `Submit`, and writes go at once. A buffer map sends its command at once and waits only
when the program does, so the CPU and the GPU work at the same time. Large buffers go in pieces of 64 MiB.

## Testing it

| | |
|---|---|
| `cargo test --release -p armless-vulkan` | the driver, on wgpu. With `ARMLESS_GPU=HOST:PORT`, on what answers there, such as `node tests/js/gpu-server.mjs` (Dawn) |
| `elixir vulkan/tests/khronos/run.exs` | [Khronos's tests](#how-it-is-tested) on the driver |
| `node --test tests/js/gpu-driver.test.mjs` | the driver put into a guest, for its C library |
| `node --test tests/js/gpu.test.mjs` | the protocol, in Node on Dawn. In CI, on Mesa's software Vulkan |
| `node tests/js/gpu-browser.mjs` | the same in headless Chromium, and a guest program |
| `node tests/js/gpu-llama.mjs` | llama.cpp through the browser's code, in Node |

With `ARMLESS_GPU_TEST_REQUIRE=1` a missing GPU is a failure.

## Not yet

- Images in Vulkan, which more programs ask for even to compute.
- Subgroups natively. wgpu doesn't take `enable subgroups;` yet, so llama.cpp uses its kernels without them. Browsers offer them.
- Reading buffers straight from the guest's RAM, so that uploads skip the network.
- The official Ollama program, whose build has no WebGPU backend.
