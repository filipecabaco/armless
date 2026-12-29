# Design notes

How the machine is built, for people changing it or writing a host for it. [How it works](how-it-works.md) is the short version, and [Where things are](map.md) says which file holds what.

## The address map

![The guest's physical addresses: RAM at 0, at most 3 GiB; the PCI devices' memory at 0xE0000000; interrupts, serial port and clock at 0xF0000000; PCI configuration at 0xF1000000; the rest of RAM at 0x100000000.](img/address-map.svg)

```text
0x0000_0000 .. low           RAM, at most 3 GiB (the kernel at 0x0020_0000; device tree and initrd at its top)
0x1_0000_0000 ..             the rest of RAM, if there is more than 3 GiB (up to 63 GiB in all)
0xE000_0000 .. 0xEFFF_FFFF   PCI MMIO window (virtio BARs, 0x10000 per slot)
0xF000_0000                  GICv2 distributor     0xF001_0000  GICv2 CPU interface
0xF010_0000                  16550 UART (ttyS0)    0xF011_0000  PL031 RTC
0xF012_0000                  VM generation ID (16 bytes, SPI 40, edge)
0xF100_0000 .. +0x10_0000    PCI ECAM, bus 0
```

RAM is addressed by physical address everywhere (`ram.rs`). Natively it is one host buffer as long as RAM's end, and the part under the hole is never touched. A machine with RAM above 4 GiB has two `memory` ranges in its
device tree and tells the guest it has 36-bit physical addresses. A smaller one has one range and 32 bits.

**Booting.** Linux boots the arm64 way: the kernel at a 2 MiB-aligned base, x0 pointing at the device tree, the MMU off, at EL1h. A kernel can be a raw `Image`, gzip, zstd or EFI zboot (`kernel.rs`). It comes from the
host, or from `/boot` in the filesystem (`Vm::boot_from_fs`).

**PCI slots** are fixed, so that snapshots line up:

| slot | device |
|---|---|
| 1 | console |
| 2 | 9p filesystem, tag `host9p` |
| 3 | network |
| 4 | free page reporting |

Each is a modern virtio-pci function with one memory BAR and a legacy INTx line. The device tree marks the bus `linux,pci-probe-only`, so Linux keeps the addresses armless assigned.

## Host interface

The machine never calls the host and waits. What the host has to do is queued as an `Event`, and the host answers through `Board`:

| event | answer |
|---|---|
| `Serial(bytes)`, `Console(bytes)` | show it |
| `Blob(name)` | `provide_blob(name, contents)` or `blob_failed(name)` |
| `HttpRequest { id, method, url, headers, body }` | `http_respond`, `http_body` as often as needed, `http_end`; or `http_fail` |
| `WsOpen { id, url, protocols }` | `ws_accept(id, protocol)` or `http_fail`, then `ws_send` and `ws_close` |
| `WsMessage`, `WsClose` | pass it to the other end |
| `TcpOpen { id, host, port }` | `tcp_accept(id)` or `tcp_refuse(id)`, then `tcp_send` and `tcp_close` |
| `TcpData`, `TcpEof`, `TcpClosed` | pass it to the other end. With flow control, `tcp_consumed(id, n)` once the data is sent on |
| `TcpConnected { id }` | the host's own connection into the guest, from `tcp_connect(port)`, is up |

Input goes in through `console_input`, `console_resize` and `serial_input`. Console input waits until the guest has room for it, so none is dropped.

Natively, `NativeHost` does all of this. In a page, `armless.js` does.

## The filesystem

`filesystem.json` is v86's format 3. `fsroot` lists `[name, size, mtime, mode, uid, gid, target]`. The `target` is a directory's children, a symlink's target, or the name of the blob with a file's contents. A large file can be a list
of chunks instead, whose lengths add up to its size:

```json
["big.bin", 8388608, 0, 33188, 0, 0, [["0e2c9a7d41.bin.zst", 878612], ["91ab03cc5e.bin.zst", 7509996]]]
```

A read fetches only the chunks it covers, and a write copies only the chunks it touches into memory. `tests/fs/cdc.py` cuts chunks where the contents say (256 KiB to 4 MiB, about 1 MiB), so inserting something changes only the
chunks around it, and files that share chunks share blobs.

A request that needs a blob waits, and is answered once every blob it needs has arrived. In a page, blobs are cached up to 256 MiB and the oldest go first. A native host decompresses each blob once into an unlinked temporary file and reads from
there, so it takes no heap. If the temporary directory is in memory, or fills up, it uses the cache instead.

## The network

The guest is 192.168.86.100/24. The router, 192.168.86.1, answers ARP, DHCP, DNS and ping. DNS gives every name an address of its own in 10.0.0.0/8, so the machine always knows which name a connection is for. The addresses
are kept in snapshots.

### The web relay

Browsers and most sandboxes let only HTTP out. So connections to port 80 end inside the machine, and those to 443 too once `Board::set_tls` gave it a CA (`dev/web`). The host sees whole requests with full URLs.

- **TLS 1.3** (`tls.rs`), with TLS_AES_128_GCM_SHA256 and X25519 or P-256. Each name gets an ECDSA P-256 certificate signed by the site's CA, which the guest must trust. There is no HelloRetryRequest, and no 0-RTT.
- **Resumption.** A client that comes back within a day skips the certificate but still makes a fresh key exchange. Tickets are sealed with a key from the host's seed, so copies of a snapshot can't use each other's.
- **HTTP/1.1** (`mod.rs`), with connections kept open, chunked bodies and `Expect: 100-continue`. Requests are answered one at a time. Malformed ones get a 400: they are parsed strictly because the host passes them on. A body
  may be 64 MiB at most (413 past that).
- **WebSockets** become `WsOpen` and messages. armless answers pings. A message over 64 MiB closes the connection with 1009.
- **An HTTP proxy** at `proxy.internal:3128`, for ports 80 and 443. Programs that check what a name resolves to, as Go's do, refuse the machine's private addresses. With `HTTPS_PROXY=http://proxy.internal:3128` they leave
  names to the proxy.

What each host does with a request:

| | in a page | natively |
|---|---|---|
| made with | `fetch()` and `WebSocket` | `native::Egress`, an HTTP/1.1 and WebSocket client on rustls |
| on an https page | asks for https:// and wss:// | |
| a proxy | the browser's | the environment's |
| private addresses | refused unless allowed, by name | refused unless allowed. Every address a name resolves to is checked, and only those are dialled |
| redirects | followed by the browser. The guest gets a 307 to where a GET ended | go back to the guest |

### Other TCP

Other ports reach the host as `TcpOpen`. A native host connects directly or through the proxy. A page refuses unless it takes the connection itself or has a tunnel for it.

- **Tunnels** carry a name and port over a WebSocket, one for each connection, with the stream in binary messages. The guest's connection waits until the WebSocket is open. A WebSocket can't half-close, so when the guest ends its side the
  whole connection closes.
- **Flow control** (`Board::set_tcp_flow_control`, which both hosts turn on). The host says when it has passed data on. The guest may have 64 KiB outstanding, so a slow receiver slows the guest and nothing piles up in the host. A host that turns
  this on and never calls `tcp_consumed` stalls its connections.
- **A limit** of 1024 connections at once. Past it new ones are reset, so a guest can't make the host open them without end.

The link to the guest never drops frames. A retransmit timer (`Board::tick`) covers what the guest's own stack drops. Connections are not in snapshots: after a restore the guest gets a reset for any it still has.

### Randomness

TLS keys come from the host's seed (`Board::seed`): `crypto.getRandomValues` in a page, `/dev/urandom` natively. The machine is seeded again after every restore.

The seed also gives the guest a new VM generation ID (`microsoft,vmgenid` in the device tree) and raises its interrupt, and Linux reseeds its random generator at once. Without it, every restore of a snapshot would draw the same
"random" numbers.

## Threads

Each CPU runs in a host thread or Web Worker of its own. Devices run on whichever thread touches them, under one lock. An idle CPU sleeps on a wake counter (`Atomics.wait` in workers) until its timer or an interrupt. When a device writes to a page that holds
compiled code, that code is dropped on every CPU.

**Atomics.** A store-exclusive succeeds if memory still holds what the load-exclusive read, by a host compare-and-swap, as in QEMU. The LSE atomics are compare-and-swap loops. 128-bit pairs take one lock for the machine. Unaligned atomics fault. Both JITs leave
atomics to the interpreter.

**Snapshots** pause every CPU between slices of instructions. A paused CPU counts as idle, so nobody waits for it.

### Waiting for another CPU

A CPU waits for another in three places: after it invalidates a page everywhere (until each running CPU did it), in the guest's `WFE`, and in armless's own spin locks. `Machine::policy` says how:

- **Adaptive**, the default. Spin for 50 µs, then give up the host thread now and then. If three waits took 2 ms or more, the CPU waited for had no host core, and from then on waits give up their thread almost at once.
- **Spin-count**, armless 0.12's way. Spin a set number of times, fewer when the host has no more cores than the machine has CPUs.

`smp_report()` says what the waits cost.

## Snapshots

```text
"ARMLESS\x03"  u64 RAM size  u32 CPUs  u64 meta length
meta: CPUs, GIC, timers, RTC, then the devices (UART, PCI, virtio queues, console, the filesystem tree with
      the files the guest wrote, open files, waiting requests, network names), then tagged extensions
RAM:  (u32 page, 4096 bytes) for every non-zero page, then u32 0xffffffff
```

`StateLoader` streams this, zstd-compressed or not, straight into guest memory. Pages are numbered by physical address. Blobs are not saved, so files the guest didn't change are fetched again. Extensions
(a u32 tag and data) come last, so snapshots without them still load.

**Fewer CPUs than it was made with.** `save_state_cpus(n)` saves a machine as its first `n` CPUs, once the guest took the others offline (`echo 0 > /sys/devices/system/cpu/cpuN/online`). snowglobe warms a site on more CPUs than it ships
with this way.

**Free page reporting.** Memory a guest freed still holds what it held, and a snapshot would carry it. With `free_page_reporting` the guest's kernel tells a virtio-balloon what it freed, a couple of seconds later, and armless zeroes it. A
guest that wrote and freed 200 MiB had a snapshot of 227.4 MB without it and 59.5 MB with it (`tests/linux/free-pages.sh`). It is off by default because a snapshot restores only onto the devices it was made with. The kernel needs
`CONFIG_VIRTIO_BALLOON` and `CONFIG_PAGE_REPORTING`.

## RAM above 4 GiB in the browser

One wasm memory holds 4 GiB, and Rust can only reach the first memory. RAM above 4 GiB is therefore in memories of its own, 4 GiB each, called banks. The machine makes a small module (`banks.rs`) that imports them and exports loads, stores,
copies and atomics. `armless.js` puts those functions in the function table, where `Ram` calls them for high addresses.

The CPU's table of pages keeps a high page with its bank in the 12 bits a page address leaves free. Compiled code reaches only the first memory: it checks those bits and calls a helper for a high page. A browser without
WebAssembly multi-memory refuses such a machine.

## Several CPUs in the browser

`armless-smp.wasm` is built with atomics and imports a shared memory. The page's instance makes the machine and serves host calls. Each worker instantiates the same module on that memory, with its own stack and JIT function table, and calls
`armless_run` (`armless_user_run` for a program with no kernel) in a loop. A shared control block parks every worker for a snapshot.

A worker compiles JIT code in place, with `new WebAssembly.Module`, so it never waits for its event loop. That matters in Safari, where one turn of a worker's event loop took about 25 ms on an iPhone, against well under a
millisecond in Chrome. Only code the browser refuses to compile that way is compiled asynchronously, and only then does the worker yield, every 4 ms.

## User mode

[User mode](user-mode.md) has a page of its own.
