# How it works

armless is a program that behaves like an arm64 computer. It has CPUs, memory and devices, all of them Rust code, and the guest can't tell it isn't real hardware. Each part is
explained here in a few lines. The [design notes](armless.md) have the details.

## The big picture

![The guest, Linux and its programs or one program with no kernel, runs on armless: CPUs, memory, console, files, network and snapshots. armless sends the host events, and the host, a web page or a native program, sends answers when they are ready.](img/machine.svg)

armless never waits for the host. When it needs something, such as a file or a web request, it puts an event in a queue and goes on. The host answers when it can. That is what lets the
same machine live in a web page, where nothing may block.

## Running code

The guest's instructions are for arm64, and a browser only runs WebAssembly. armless closes that gap in two steps:

1. **It interprets.** New code is decoded once and run one instruction at a time. It starts at once, but it is slow.
2. **It compiles.** Code that runs often is translated, a 4 KiB page at a time, to WebAssembly in a page or to the computer's own instructions natively. This is the JIT.

![The guest's arm64 code is interpreted at once. A page that ran often is compiled, and then runs compiled, page after page. A rare instruction, or code the guest changed, goes back to the interpreter.](img/code.svg)

Compiled pages go straight on in one another, without returning to the main loop. Rare instructions are left to the interpreter. If the guest changes code that was compiled, armless throws the
compiled version away.

"Often" is 2048 times in a page and 1024 natively. The native JIT is off until you set `ARMLESS_JIT=native`.

### Starting warm

A machine that was just restored has nothing compiled. Two kinds of file give it a head start:

- A **JIT profile** lists what an earlier run of the same snapshot compiled.
- An **extender** knows a program by its code, so it works in any machine that runs the same build.

Both are only hints. A wrong one costs a little time and never changes a result.

### On the hardware

Where the computer has an arm64 CPU, a guest with a kernel can skip emulation. armless then uses Apple's Hypervisor.framework or Linux's KVM for the CPUs and keeps its own devices. See
[Hardware virtualization](hypervisor.md).

## Memory

The guest's RAM is one block of the host's memory. Programs in the guest use virtual addresses, so every load and store has to be translated. armless walks the guest's page tables as a real
CPU would, and remembers the answers in a table (a TLB). Compiled code checks that table itself, in a few instructions.

In a page, WebAssembly memory can grow but never shrink. So armless works to keep peaks low: the file cache has a limit, a restore only touches the pages the snapshot has, and a snapshot is
saved a piece at a time.

## Several CPUs

Each CPU runs on a thread of its own, which in a page is a Web Worker. They share the guest's memory, and atomic instructions are the host's own atomics. Devices run on whichever
thread touches them, under one lock.

## Files

The guest's root filesystem is a list of names, sizes and content hashes. The contents are separate files named by those hashes, and each is fetched when the guest first reads it. Large
files are split into chunks, so a read fetches only what it needs. What the guest writes stays in memory.

## Network

The guest has a network card, and armless plays the router: it answers DHCP, DNS and ping itself. A page can't open raw connections, so web traffic is handled one level up:

1. The guest connects to a site on port 80 or 443.
2. The connection ends inside armless, HTTPS included, with a certificate authority the guest trusts.
3. armless hands the request to the host. A page makes it with `fetch()`, and a native host with its own client.

Other connections are up to the host. A page can carry them over a WebSocket tunnel. A native host can connect directly.

## Snapshots

A snapshot has the CPUs, the devices, the files the guest wrote, and every page of RAM that isn't all zeroes. It is the same format everywhere, so a machine saved on a server resumes in a
browser. Files the guest didn't change are fetched again.

![A native host boots the guest, gets it ready and saves it. The snapshot has the CPUs and devices, the RAM that isn't zero and the files the guest wrote. A page, another page and a native host each go on from there.](img/snapshot.svg)

Every restore gets fresh randomness and tells Linux about it. Otherwise two copies of one snapshot would draw the same "random" keys.

## User mode

A kernel is a lot to boot for one program. In user mode there is none. The program runs on the same CPU, and when it makes a system call the CPU stops and armless answers, as Linux would.
It covers files, processes, threads, signals, sockets and more: enough for Python, Node, Java and Postgres. See [User mode](user-mode.md).

## GPU

A guest program computes with Vulkan, and armless's driver in the guest sends its work to the host. A page runs it with WebGPU, and a computer with Metal, Vulkan, DX12 or GL. See [GPU](gpu.md).
