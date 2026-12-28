# Run any program

Most command-line programs for arm64 Linux run on armless as they are, with no kernel to boot. This guide takes one from a
package to a web page and to your terminal. The other guides use the same steps:

- [Media](media.md): ffmpeg and ImageMagick
- [Data](data.md): SQLite, pandas and Postgres
- [Documents](documents.md): pandoc, Tesseract and Ghostscript

## 1. Put the program in a filesystem

Write a Dockerfile with what you need. Alpine's packages are small:

```dockerfile
FROM alpine:3.22
RUN apk add --no-cache ffmpeg
```

Turn the image into [a filesystem](../getting-started.md#a-filesystem) for armless. The scripts are in this repository, and
need Python with the `zstandard` package:

```sh
docker build --platform linux/arm64 -t my-image .
mkdir -p rootfs site/filesystem
docker export "$(docker create --platform linux/arm64 my-image)" | tar -x -C rootfs

python3 tests/fs/fs2json.py --zstd --out site/filesystem.json rootfs/
python3 tests/fs/copy-to-sha256.py --zstd rootfs/ site/filesystem
```

Files are fetched when the program reads them. ffmpeg and its libraries are 111 MB unpacked and 40 MB in `site/`, and a
conversion fetches only part of that.

## 2. Run it in your terminal

```sh
export ARMLESS_JIT=native
armless-exec --fs site --plain-std ffmpeg -version
```

`--plain-std` gives the program plain output in place of a terminal, so you can send what it makes to a file:

```sh
armless-exec --fs site --cwd /root --plain-std \
  ffmpeg -loglevel error -i in.mp4 -t 5 -f gif pipe:1 > out.gif
```

Here `in.mp4` is in the filesystem. The simplest way to get it there is to copy it to `rootfs/root/` in step 1. A Rust
program can add files as it runs, [as below](#from-rust).

## 3. Run it in a page

Start a shell, so that the machine stays up, and run your program beside it with `vm.spawn()`:

```js
const env = ["PATH=/usr/bin:/bin", "HOME=/root"];
const vm = new Armless({
  wasm: "armless.wasm",
  memory_mb: 512,
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  user: { argv: ["sh"], env, cwd: "/root" },
});

// Run a program: `input` goes to its stdin, and its stdout comes back
async function run(argv, input) {
  const job = await vm.spawn({ argv, env, cwd: "/root" });
  if (input) job.write(input);
  job.closeInput();
  const out = [], err = [];
  for (;;) {
    const { stdout, stderr, exit } = job.poll();
    out.push(stdout);
    err.push(stderr);
    if (exit !== null) {
      job.release();
      if (exit !== 0) throw new Error(await new Blob(err).text());
      return new Blob(out);
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}
```

That function is all the other guides need. Files go in and out through it too:

```js
// A file the visitor picked, into the guest
await run(["sh", "-c", "cat > in.mp4"], new Uint8Array(await file.arrayBuffer()));

// A file the program made, out of it
const made = await run(["cat", "out.gif"]);
image.src = URL.createObjectURL(made);
```

Nothing is uploaded. The file goes from the page to the machine in the page.

## From Rust

`fs_write_file` puts a file into the guest before the program starts, and `read_file` takes one out:

```rust,no_run
use std::time::Duration;

use armless::dev::DeviceConfig;
use armless::native::{HostOptions, NativeHost};
use armless::{runner, Config};
use armless_user::{ExecError, ExecOptions, Process, Status, StdStreams};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let devices = DeviceConfig {
        console: false,
        fs_tag: Some("host9p".into()),
        ..Default::default()
    };
    let (mut vm, _clock) = runner::new_vm(Config { devices, ..Default::default() })?;
    vm.board.load_filesystem(&std::fs::read("site/filesystem.json")?)?;
    vm.board.fs_write_file("/root/in.mp4", &std::fs::read("in.mp4")?, 0o644)?;
    let host = HostOptions { blobs: Some("site/filesystem".into()), ..Default::default() };
    let _host = NativeHost::spawn(vm.board.clone(), host, Box::new(|_| {}));

    let args = "ffmpeg -nostdin -loglevel error -i in.mp4 -t 5 out.gif";
    let args: Vec<String> = args.split(' ').map(String::from).collect();
    let env = ["PATH=/usr/bin:/bin".to_string()];
    let options = ExecOptions { std: StdStreams::Plain, ..Default::default() };
    let (board, cpu) = (vm.board.clone(), &mut vm.cpus[0]);
    let mut program = loop {
        match Process::exec_with(cpu, board.clone(), &args, &env, "/root", &options) {
            Ok(program) => break program,
            Err(ExecError::Need(_)) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(e.to_string().into()),
        }
    };
    loop {
        match program.run(cpu, Duration::from_millis(20)) {
            Status::Running => {}
            Status::Idle(_) => std::thread::sleep(Duration::from_millis(1)),
            Status::Exited(0) => break,
            ended => return Err(format!("{ended:?}: {}", String::from_utf8_lossy(&program.take_output())).into()),
        }
    }
    let gif = board.read_file("/root/out.gif").map_err(|e| format!("{e:?}"))?;
    std::fs::write("out.gif", gif)?;
    Ok(())
}
```

## Use the GPU

A program that computes with Vulkan runs on the real GPU, in a page and natively. [Turn the GPU on](../gpu.md#turn-it-on), with `gpu: true` or `--gpu`, and armless
puts its Vulkan driver in the filesystem. The system's Vulkan loader has to be there, such as Alpine's `vulkan-loader`.

## Start faster

The first run is the slowest: files are fetched and code is compiled. Two things help:

- **A snapshot.** Start the program, let it load, save it, and start from there every time. [pandas](data.md#pandas) is the
  example: 5.5 seconds become a fraction of one.
- **An extender or a JIT profile**, which compiles hot code before it is asked for. See [Start warm](../usage.md#start-warm).

## When it doesn't run

[User mode](../user-mode.md#not-yet) lists what is missing. If your program needs one of those things, use the same filesystem
with a Linux kernel: [Boot Linux](../usage.md#boot-linux).
