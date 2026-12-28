# Native API

There are two commands and two crates. Use a command to run a guest from a shell, and a crate to put
one in your own Rust program.

| | a machine with a kernel | one program, no kernel |
|---|---|---|
| command | [`armless-run`](#armless-run) | [`armless-exec`](#armless-exec) |
| crate | `armless` | `armless-user`, on top of `armless` |

[Getting started](getting-started.md#natively) says how to build them, and [Using armless](usage.md) has
whole programs to copy.

## armless-run

```sh
ARMLESS_JIT=native armless-run --kernel Image --initrd initrd.cpio \
  --append "console=hvc0" -m 512 --smp 2
```

| option | |
|---|---|
| `--kernel FILE`, `--initrd FILE` | the kernel (`Image`, gzip, zstd or EFI zboot) and initramfs |
| `--append TEXT` | the kernel's command line |
| `--raw FILE[@ADDR]` | a bare-metal binary instead of a kernel |
| `-m MB`, `--smp N` | RAM (512) and CPUs (1) |
| `--fs DIR` | [a filesystem](getting-started.md#a-filesystem). `--boot-fs` boots the kernel under its `/boot` |
| `--net` | a network. `--tunnel [HOST:]PORT=URL` carries TCP over a WebSocket or to another address, and `--allow-private` permits private addresses |
| `--gpu` | [the host's GPU](gpu.md), in a build with that feature |
| `--save FILE`, `--save-after TEXT` | save a snapshot when `--timeout` ends the run, or once the guest prints `TEXT` |
| `--restore FILE` | start from a snapshot, with the same `-m`, `--smp` and devices |
| `--learn FILE`, `--extender FILE` | remember what a run compiled, and use it in another |
| `--console-input TEXT`, `--console-after TEXT` | type `TEXT`, once the guest prints something, for scripts |
| `--timeout SECS` | stop after this long |
| `--stats`, `--fallbacks` | what the JIT did: see [Measuring](profiling.md) |

`armless-run --help` lists the rest.

## armless-exec

```sh
ARMLESS_JIT=native armless-exec --fs site --net --publish 8080:80 server
```

Without `--fs` the program is a static arm64 Linux binary on your disk. It shares `--fs`, `--net`, `--tunnel`,
`--allow-private`, `--gpu`, `--learn`, `--extender`, `-m` and `--timeout` with `armless-run`, and has:

| option | |
|---|---|
| `--cpus N` | CPUs (1, at most 8) |
| `--cwd DIR`, `--env NAME=VALUE`, `--hostname NAME` | where and how the program starts |
| `--publish [ADDR:]HOSTPORT:PORT` | reach the program's `PORT` at `HOSTPORT` here. Needs `--net` |
| `--keys TEXT` | type `TEXT` once it waits for input |
| `--spawn CMD` | run a shell command beside it once it waits |
| `--plain-std` | no terminal |
| `--save DIR`, `--stop-after TEXT` | save the machine and the program when it stops, or once it prints `TEXT` |
| `--restore DIR` | go on from there |

## Environment

| variable | |
|---|---|
| `ARMLESS_JIT=native` | turn on the JIT. Off by default |
| `ARMLESS_HV=1` | run on [the hardware](hypervisor.md), in a build with the `hypervisor` feature |
| `ARMLESS_JIT_THRESHOLD` | how often code runs before it is compiled (1024) |
| `ARMLESS_JIT_CODE_MB` | compiled code each CPU keeps (16) |
| `ARMLESS_JIT_LINK=0` | compiled pages don't go straight on in one another |
| `ARMLESS_JIT_MERGE=1` | one module for each page of code: long runs get faster and short ones slower |
| `ARMLESS_GPU_MEMORY_MB` | GPU memory a guest may use (4096) |
| `ARMLESS_VULKAN` | the folder with the [Vulkan drivers](gpu.md#natively) `--gpu` gives to guests, in place of those the build has |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | the proxy the guest's traffic goes through |
| `SSL_CERT_FILE` | the certificate roots to trust |

They work for the commands and for your own program, if it uses `runner::new_vm` and `Egress::from_env`.

## The armless crate

Four types do the work:

| type | |
|---|---|
| `Vm` | the machine: its CPUs and its board. Boot or fill it, then hand it to a `Runner` |
| `Runner` | runs it: a thread for each CPU, and snapshots |
| `NativeHost` | answers what the guest asks for: files and the network. It also shows you every event |
| `Board` | the devices. Keep a clone of `vm.board` to type into the console, write files and more |

This restores a snapshot that has a filesystem and a network:

```rust,no_run
use std::io::Write;

use armless::dev::DeviceConfig;
use armless::native::{Egress, HostOptions, NativeHost};
use armless::runner::{self, Runner};
use armless::{Config, Event};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. The machine. For a snapshot, make it as the saved one was.
    let (vm, clock) = runner::new_vm(Config {
        memory_size: 512 << 20,
        cpus: 2,
        devices: DeviceConfig {
            fs_tag: Some("host9p".into()),
            net: true,
            ..Default::default()
        },
    })?;
    let board = vm.board.clone();
    board.load_filesystem(&std::fs::read("site/filesystem.json")?)?;
    board.set_tls(&std::fs::read("site/tls.json")?)?; // the guest's HTTPS

    // 2. What answers it. Keep it as long as the machine runs.
    let options = HostOptions {
        blobs: Some("site/filesystem".into()),
        network: true,
        egress: Egress::from_env(),
        ..Default::default()
    };
    let _host = NativeHost::spawn(
        board.clone(),
        options,
        Box::new(|event| {
            if let Event::Console(bytes) = event {
                let _ = std::io::stdout().write_all(bytes);
            }
        }),
    );

    // 3. Run it.
    let mut runner = Runner::new(vm, clock, false);
    runner.load_state(&std::fs::read("site/state.bin.zst")?)?;
    runner.start();
    board.console_input(b"uname -a\n");
    println!("{:?}", runner.wait(None));
    Ok(())
}
```

### Vm and Config

| | |
|---|---|
| `runner::new_vm(config)` | a machine and its clock. Reads `ARMLESS_JIT` and `ARMLESS_HV` |
| `Config { memory_size, cpus, devices }` | 512 MiB, one CPU and a console by default |
| `DeviceConfig { console, fs_tag, net, mac, fs_cache, free_page_reporting }` | which devices it has. Set `fs_tag` to `"host9p"` for a filesystem |
| `boot_linux(kernel, initrd, cmdline)` | load a kernel to start |
| `boot_from_fs(cmdline)` | the kernel under `/boot` in the filesystem. Call it again after giving it the blobs `BootError::Need` names |
| `extend(&[Extender])` | use [extenders](speed.md#making-a-machine-faster) |
| `cpus[i].enable_native_jit()` | turn on the JIT from code |

### Runner

| | |
|---|---|
| `Runner::new(vm, clock, skip_idle)` | takes the machine. `skip_idle` jumps over idle time, for tests |
| `start()`, `shutdown()` | start the CPU threads, or stop them |
| `wait(timeout)` | why it stopped: `PowerOff`, `Reset`, `Halt(code)` or `Fault(message)`. `None` if the time ran out first |
| `stopped()` | the same, without waiting |
| `save_state()` | a snapshot |
| `save_state_cpus(n)` | a snapshot for a machine with the first `n` CPUs. The guest must have taken the others offline |
| `load_state(bytes)` | restore one, zstd-compressed or not |
| `load_state_from(reader)` | restore one as it arrives, already decompressed |
| `jit_profile()`, `jit_prewarm(pages)` | what was compiled, and compiling it ahead. `jit::profile` has `read`, `write` and `merge` |
| `pause()`, `with_cpu(i, f)` | hold every CPU still, to look at them |

A restored machine gets fresh randomness, so two copies of one snapshot don't draw the same numbers.

### Board

| | |
|---|---|
| `console_input(bytes)`, `console_resize(cols, rows)`, `serial_input(bytes)` | type into the guest |
| `load_filesystem(json)` | the filesystem's tree |
| `set_tls(json)` | the CA for the guest's HTTPS |
| `fs_write_file(path, data, mode)`, `fs_mkdir(path)` | put files into the guest. Do it before the guest looks in that directory |
| `fs_read_tree(path)` | read back what the guest wrote there |
| `set_fs_cache(bytes)` | how much file content is kept in memory |
| `set_fs_write_limit(Some(bytes))` | how much the guest may write from now on. Past it, writes fail with "no space left". `fs_write_budget()` says how much is used |

### NativeHost

`NativeHost::spawn(board, options, observer)` starts a thread that answers the guest until you drop it. Its options:

| | |
|---|---|
| `blobs` | the folder with the files' contents |
| `blob_source` | or a function that returns them by name, from an archive say |
| `network` | whether the guest reaches anything outside. Off by default |
| `egress` | [what it may reach](#egress) |
| `tunnels` | TCP destinations to carry elsewhere: `Tunnel::parse("db.internal:5432=wss://example.com/db")` |

| | |
|---|---|
| `forward(stream, port)` | connect a socket of yours to a port in the guest |
| `set_links(tunnels)` | destinations your program chose, reached whatever `egress` says. For linking two machines |

The observer sees every `Event` first. These are the ones to look for:

| event | |
|---|---|
| `Console(bytes)`, `Serial(bytes)` | output |
| `Blob(name)` | a file is being read |
| `HttpRequest { method, url, .. }`, `WsOpen { url, .. }`, `TcpOpen { host, port, .. }` | the guest is reaching out |

To answer events yourself, without a `NativeHost`, see [the host interface](armless.md#host-interface).

### Egress

`Egress` decides what the guest reaches. `Egress::from_env()` uses the proxy your environment names, if any, and
checks TLS against the system's roots.

| field | |
|---|---|
| `allow_private` | allow loopback and private addresses. Off by default |
| `ports` | only these TCP ports. `vec![443]` is HTTPS and nothing else |
| `deny_all` | nothing goes out, except to links |
| `https_proxy`, `http_proxy`, `no_proxy` | the proxy |

The address is checked after the name is looked up, and only that address is dialled. Through a proxy, which looks up
names itself, only addresses and `localhost` names that are private as written can be refused.

You can also use it to make a request of your own, as [`examples/fetch.rs`](../examples/fetch.rs) does.

## User mode

The `armless-user` crate runs a program with no kernel, on a machine from the `armless` crate.
[Using armless](usage.md#run-one-program-with-no-kernel) has a whole program. Unlike a `Runner`, a `Process` runs only
when you call it:

| | |
|---|---|
| `Process::exec(cpu, board, args, env, cwd)` | start a program from the filesystem. On `ExecError::Need`, its files are on their way: call it again |
| `Process::exec_with(.., &ExecOptions { std, hostname })` | the same, without a terminal or with a hostname |
| `Process::exec_bytes(cpu, board, elf, args, env)` | start a static binary you have in memory |
| `run(cpu, budget)` | run it for up to `budget`: `Running`, `Idle(until)`, `Exited(code)` or `Fault(message)` |
| `run_on(cpus, budget)` | the same on several CPUs |
| `take_output()`, `input(bytes)`, `close_input()`, `resize(cols, rows)` | its terminal |
| `kill(signal)` | send it a signal |
| `waiting_for_input()`, `waiting_on_blobs()` | why it is idle |
| `save(cpu)`, `Process::restore(cpu, board, data, asleep)` | the program's half of a snapshot. `Vm::save_state` and `Vm::load_state` are the other half |

To run a second program beside it:

| | |
|---|---|
| `spawn(args, env, cwd, creds)` | start it, as root unless `creds` says otherwise: its pid |
| `spawn_input(pid, bytes)`, `spawn_close_input(pid)` | its stdin |
| `spawn_poll(pid)` | its `stdout`, `stderr` and `exit` since the last poll |
| `spawn_kill(pid, signal)`, `spawn_release(pid)` | signal it, and let go of it |

It runs when you call `run`, like the first program.

## Without a kernel or a filesystem

The smallest use of the crates runs a static binary from disk:

```rust,no_run
use std::io::Write;
use std::time::Duration;

use armless::{runner, Config};
use armless_user::{Process, Status};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (mut vm, _clock) = runner::new_vm(Config::default())?;
    let cpu = &mut vm.cpus[0];
    let args = ["hello".to_string()];
    let mut program = Process::exec_bytes(cpu, None, &std::fs::read("hello")?, &args, &[])
        .map_err(|e| e.to_string())?;
    let status = loop {
        match program.run(cpu, Duration::from_millis(20)) {
            Status::Running | Status::Idle(_) => {
                std::io::stdout().write_all(&program.take_output())?
            }
            ended => break ended,
        }
    };
    std::io::stdout().write_all(&program.take_output())?;
    println!("{status:?}"); // Exited(0)
    Ok(())
}
```
