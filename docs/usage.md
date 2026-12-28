# Using armless

Common tasks, each done in a page and natively. The page examples assume `armless.js` is loaded and
`term` is a terminal such as [xterm.js](https://xtermjs.org). The commands assume a
[release build](getting-started.md#natively) and `ARMLESS_JIT=native` in the environment.

Everything about the names used here is in the [Browser API](browser-api.md) and the
[Native API](native-api.md). The [examples](https://armless.dev/examples) are live machines you can try.

## Boot Linux

**In a page**

```js
const vm = new Armless({
  wasm: "armless.wasm",
  memory_mb: 512,
  // More than one needs armless-smp.wasm beside armless.wasm, and a
  // cross-origin isolated page
  cpus: 2,
  boot: { kernel: "Image.gz", initrd: "initrd.cpio", cmdline: "console=hvc0" },
});
vm.on("console", (bytes) => term.write(bytes));
term.onData((text) => vm.console_input(text));
vm.on("ready", () => vm.console_resize(term.cols, term.rows));
```

**Natively**

```sh
armless-run --kernel Image.gz --initrd initrd.cpio \
  --append "console=hvc0" -m 512 --smp 2
```

**In Rust**

```rust,no_run
use std::io::Write;

use armless::native::{HostOptions, NativeHost};
use armless::runner::{self, Runner};
use armless::{Config, Event};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config { memory_size: 512 << 20, cpus: 2, ..Default::default() };
    let (mut vm, clock) = runner::new_vm(config)?;
    let kernel = std::fs::read("Image.gz")?;
    let initrd = std::fs::read("initrd.cpio")?;
    vm.boot_linux(&kernel, Some(&initrd), "console=hvc0")?;

    // Shows the guest's output. Keep it: dropping it stops it.
    let _host = NativeHost::spawn(
        vm.board.clone(),
        HostOptions::default(),
        Box::new(|event| {
            if let Event::Console(bytes) = event {
                let _ = std::io::stdout().write_all(bytes);
                let _ = std::io::stdout().flush();
            }
        }),
    );
    let mut runner = Runner::new(vm, clock, false);
    runner.start();
    println!("{:?}", runner.wait(None)); // until the guest powers off
    Ok(())
}
```

## Run one program with no kernel

The program and its files come from a [filesystem](getting-started.md#a-filesystem).

**In a page**

```js
const vm = new Armless({
  wasm: "armless.wasm",
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  user: {
    argv: ["python3"],
    env: ["PATH=/usr/bin:/bin", "HOME=/root", "TERM=xterm-256color"],
    cwd: "/root",
  },
});
vm.on("console", (bytes) => term.write(bytes));
term.onData((text) => vm.console_input(text));
vm.on("stop", ({ reason, code }) => console.log(reason, code)); // "exit" 0
```

**Natively**

```sh
armless-exec --fs site python3 -c 'print(6 * 7)'
```

**In Rust**

```rust,no_run
use std::io::Write;
use std::time::Duration;

use armless::dev::DeviceConfig;
use armless::native::{HostOptions, NativeHost};
use armless::{runner, Config};
use armless_user::{ExecError, Process, Status};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let devices = DeviceConfig {
        console: false,
        fs_tag: Some("host9p".into()),
        ..Default::default()
    };
    let (mut vm, _clock) = runner::new_vm(Config { devices, ..Default::default() })?;
    vm.board.load_filesystem(&std::fs::read("site/filesystem.json")?)?;
    let host = HostOptions { blobs: Some("site/filesystem".into()), ..Default::default() };
    let _host = NativeHost::spawn(vm.board.clone(), host, Box::new(|_| {}));

    let args = ["python3", "-c", "print(6 * 7)"].map(String::from);
    let env = ["PATH=/usr/bin:/bin", "HOME=/root"].map(String::from);
    let (board, cpu) = (vm.board.clone(), &mut vm.cpus[0]);
    let mut program = loop {
        match Process::exec(cpu, board.clone(), &args, &env, "/") {
            Ok(program) => break program,
            // Its files are on their way: ask again
            Err(ExecError::Need(_)) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(e.to_string().into()),
        }
    };
    loop {
        let status = program.run(cpu, Duration::from_millis(20));
        std::io::stdout().write_all(&program.take_output())?;
        match status {
            Status::Running => {}
            Status::Idle(_) => std::thread::sleep(Duration::from_millis(1)),
            Status::Exited(code) => std::process::exit(code),
            Status::Fault(why) => return Err(why.into()),
        }
    }
}
```

## Save a machine and resume it

A snapshot is the whole machine. Restore it onto a machine made the same way: the same memory, CPUs,
filesystem and devices. A snapshot saved natively resumes in a page, and the other way round.

**In a page**

```js
const state = await vm.save_state();

const later = new Armless({
  wasm: "armless.wasm",
  memory_mb: 512,
  cpus: 2,
  initial_state: state, // or a URL. zstd-compressed is fine
});
```

**Natively**

```sh
# Boot, save once the guest prints "ready", and compress
armless-run --kernel Image.gz --initrd initrd.cpio \
  --append "console=hvc0" -m 512 --smp 2 \
  --save state.bin --save-after "ready"
zstd -19 state.bin

armless-run --restore state.bin.zst -m 512 --smp 2
```

**In Rust**, with a `runner` as in [Boot Linux](#boot-linux):

```rust,ignore
std::fs::write("state.bin", runner.save_state())?;

// Later, on a new machine: in place of boot_linux
runner.load_state(&std::fs::read("state.bin")?)?;
runner.start();
```

In user mode a snapshot has two parts, the machine and the program. Save both while the machine is
stopped:

```js
await vm.stop();
const [state, program] = [await vm.save_state(), await vm.save_process()];

const later = new Armless({
  wasm: "armless.wasm",
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  initial_state: state,
  user_state: program,
});
```

```sh
armless-exec --fs site --stop-after "ready" --save snap server
armless-exec --fs site --restore snap
```

To open a snapshot from `armless-exec` in a page, use the same `memory_mb` and add `console: false`: `armless-exec` has no
console device, and a page's machine has one unless told otherwise.

## Give the guest a network

The guest gets DHCP, DNS and ping from armless. Its HTTP and HTTPS requests are made by the page or the
native host.

**In a page**

```js
const allowed = new Set(["api.github.com"]);
const vm = new Armless({
  wasm: "armless.wasm",
  boot: { kernel: "Image.gz", initrd: "initrd.cpio", cmdline: "console=hvc0" },
  network: {
    tls: "tls.json", // for HTTPS: a CA the guest trusts
    allow: ({ host }) => allowed.has(host) && !Armless.private_host(host),
    tunnels: [{ host: "db.internal", port: 5432, url: "wss://proxy.example.com/db" }],
  },
});
```

`allow` decides about every request. Leave it out and the guest reaches any public address, and no private
one. The servers it calls must allow cross-origin requests (CORS).

**Natively**

```sh
armless-run --kernel Image.gz --initrd initrd.cpio --net \
  --tunnel db.internal:5432=wss://proxy.example.com/db
```

**In Rust**, when you make the host:

```rust,ignore
let options = HostOptions {
    network: true,
    egress: Egress { ports: vec![443], ..Egress::from_env() }, // HTTPS only
    tunnels: vec![Tunnel::parse("db.internal:5432=wss://proxy.example.com/db").unwrap()],
    ..Default::default()
};
```

The machine needs a network card too: `DeviceConfig { net: true, ..Default::default() }`.

## Talk to a server in the guest

**In a page**, on a machine with `network` on:

```js
const conn = vm.connect(80); // port 80 in the guest
const text = new TextDecoder();
conn.on("connect", () => conn.write("GET / HTTP/1.0\r\n\r\n"));
conn.on("data", (bytes) => console.log(text.decode(bytes, { stream: true })));
conn.on("close", () => console.log("closed, or nothing listens there"));
```

**Natively**

```sh
# then open http://localhost:8080
armless-exec --fs site --net --publish 8080:80 server
```

**In Rust**, with the `host` from `NativeHost::spawn`:

```rust,ignore
let listener = std::net::TcpListener::bind("127.0.0.1:8080")?;
for stream in listener.incoming() {
    host.forward(stream?, 80); // carried to port 80 in the guest
}
```

## Run a command beside a program

In user mode you can start more programs next to the first one.

**In a page**

```js
const job = await vm.spawn({
  argv: ["/bin/sh", "-c", "ls -l /"],
  env: ["PATH=/usr/bin:/bin"],
});
job.closeInput();
const text = new TextDecoder();
vm.on("spawn-output", ({ pid }) => {
  if (pid !== job.pid) return;
  const { stdout, stderr, exit } = job.poll();
  console.log(text.decode(stdout), text.decode(stderr));
  if (exit !== null) job.release();
});
```

**Natively**

```sh
armless-exec --fs site --spawn "ls -l /" python3
```

In Rust it is [`Process::spawn`](native-api.md#user-mode).

## Start warm

A restored machine has no compiled code yet. A JIT profile tells it what an earlier run compiled, so it
can compile the same code in the background as it starts. See [Speed](speed.md#making-a-machine-faster).

**In a page**

```js
// Once, after running what your visitors will run
const profile = await vm.jit_profile();

// Then in every page, with the same snapshot
new Armless({
  wasm: "armless.wasm",
  initial_state: "state.bin.zst",
  jit_profile: "profile.bin",
});
```

**Natively**

```sh
armless-exec --fs site --learn python.ext python3 train.py    # learn from a run
armless-exec --fs site --extender python.ext python3 app.py   # use it
```

**In Rust**

```rust,ignore
use armless::jit::profile;

std::fs::write("profile.bin", profile::write(&runner.jit_profile()))?;

// Later, after load_state
runner.jit_prewarm(&profile::read(&std::fs::read("profile.bin")?)?);
```

## Use the GPU

A program that computes with Vulkan runs as it is, with [armless's driver](gpu.md#programs-that-use-vulkan) in its filesystem.

**In a page**

```html
<script src="armless.js"></script>
<script src="armless-gpu.js"></script>
<script>
  const vm = new Armless({
    wasm: "armless.wasm",
    filesystem: { json: "filesystem.json", baseurl: "blobs/" }, // the program and the driver
    network: { allow: () => false }, // a network card for the GPU, and nothing let out
    user: { argv: ["vulkaninfo", "--summary"], env: ["PATH=/usr/bin:/bin"] },
  });
  ArmlessGPU.attach(vm);
</script>
```

**Natively**

```sh
cargo build --release -p armless-user --features gpu
ARMLESS_JIT=native build/release/armless-exec --gpu --fs FS /usr/bin/vulkaninfo --summary
```
