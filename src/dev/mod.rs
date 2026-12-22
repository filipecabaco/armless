//! The board's devices, all in Rust: a 16550 UART, and virtio devices on a
//! PCI (ECAM) bus — a console, a 9p filesystem and a network card with its
//! own user-mode network.
//!
//! Devices run on whichever thread touches them (a vCPU doing MMIO, or the
//! host delivering input), under one lock. What the host has to act on —
//! output, files to fetch, network connections — is queued in the
//! [`Outbox`]; the host drains it and answers through [`crate::vm::Vm`].

pub mod balloon;
pub mod console;
pub mod fs;
pub mod json;
pub mod net;
pub mod netstack;
pub mod p9;
pub mod pci;
pub mod uart;
pub mod virtio;
pub mod web;

use std::collections::VecDeque;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::board;
use crate::ram::Ram;
use crate::ser::{R, W};
use crate::smp::{Machine, SpinLock};

/// Something the host has to act on.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Bytes the guest wrote to the serial port (ttyS0).
    Serial(Vec<u8>),
    /// Bytes the guest wrote to the virtio console (hvc0).
    Console(Vec<u8>),
    /// The filesystem needs this blob (a file under `baseurl`); answer with
    /// `Vm::provide_blob` or `Vm::blob_failed`.
    Blob(String),
    /// The guest opened a TCP connection to `host` (a name it resolved, or
    /// the dotted address) port `port`. Answer with `tcp_accept`/`tcp_refuse`.
    TcpOpen { id: u32, host: String, port: u16 },
    /// A connection the host opened into the guest (`tcp_connect`) is up.
    TcpConnected { id: u32 },
    /// Data from the guest.
    TcpData { id: u32, data: Vec<u8> },
    /// The guest closed its sending side.
    TcpEof { id: u32 },
    /// The guest made an HTTP(S) request (ports 80 and 443 end in the machine's web relay).
    /// Answer with `http_respond`, `http_body`… and `http_end`, or `http_fail`. `id` is the
    /// connection's: the next request on it comes only after `http_end`.
    HttpRequest {
        id: u32,
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// The guest opened a WebSocket (ws:// or wss:// URL): `ws_accept` or `ws_fail`.
    WsOpen {
        id: u32,
        url: String,
        protocols: Vec<String>,
    },
    /// A message from the guest's WebSocket.
    WsMessage { id: u32, text: bool, data: Vec<u8> },
    /// The guest closed its WebSocket.
    WsClose { id: u32, code: u16 },
    /// The connection is gone (closed both ways, reset, refused, or given up on;
    /// not after the host's own `tcp_abort`). Every `TcpOpen` ends with one.
    TcpClosed { id: u32 },
}

type Notify = Box<dyn Fn() + Send + Sync>;

/// The most console and serial output waits for the host before more is dropped.
pub const MAX_OUTPUT: usize = 16 << 20;

/// Events for the host, in order.
pub struct Outbox {
    queue: SpinLock<VecDeque<Event>>,
    notified: AtomicBool,
    notify: SpinLock<Option<Notify>>,
    /// Console and serial output queued, in bytes
    output: AtomicUsize,
    /// Console and serial output dropped because the host wasn't taking it
    dropped: AtomicU64,
}

impl Default for Outbox {
    fn default() -> Self {
        Outbox {
            queue: SpinLock::new(VecDeque::new()),
            notified: AtomicBool::new(false),
            notify: SpinLock::new(None),
            output: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }
}

impl Outbox {
    /// Called (once, until the queue is drained) when an event is queued.
    pub fn set_notify(&self, f: Notify) {
        *self.notify.lock() = Some(f);
    }

    pub fn push(&self, e: Event) {
        {
            let mut q = self.queue.lock();
            // Output the host isn't taking (a page in a background tab, a host that stopped
            // reading) can't pile up without end: past MAX_OUTPUT what the guest writes is dropped,
            // and counted, until the host drains the queue
            if let Event::Console(b) | Event::Serial(b) = &e {
                let queued = self.output.load(Ordering::Relaxed);
                if queued + b.len() > MAX_OUTPUT {
                    self.dropped.fetch_add(b.len() as u64, Ordering::Relaxed);
                    return;
                }
                self.output.store(queued + b.len(), Ordering::Relaxed);
            }
            // Output arrives a byte or a line at a time: merge it.
            match (q.back_mut(), &e) {
                (Some(Event::Console(a)), Event::Console(b))
                | (Some(Event::Serial(a)), Event::Serial(b)) => {
                    a.extend_from_slice(b);
                },
                (Some(Event::TcpData { id: a_id, data: a }), Event::TcpData { id, data: b })
                    if a_id == id && a.len() < 1 << 20 =>
                {
                    a.extend_from_slice(b);
                },
                _ => q.push_back(e),
            }
        }
        if !self.notified.swap(true, Ordering::SeqCst) {
            if let Some(f) = self.notify.lock().as_ref() {
                f();
            }
        }
    }

    pub fn drain(&self) -> Vec<Event> {
        self.notified.store(false, Ordering::SeqCst);
        let mut q = self.queue.lock();
        self.output.store(0, Ordering::Relaxed);
        q.drain(..).collect()
    }

    /// Bytes of console and serial output dropped so far because more than MAX_OUTPUT waited
    /// for the host.
    pub fn dropped_output(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.queue.lock().is_empty()
    }
}

/// What devices need from the machine: guest RAM (DMA), interrupt lines and
/// the outbox.
pub struct Io {
    pub machine: Arc<Machine>,
    pub mem: Ram,
    pub out: Outbox,
    /// Seconds since the Unix epoch.
    pub clock: fn() -> u64,
}

impl Io {
    pub fn new(machine: Arc<Machine>, clock: fn() -> u64) -> Io {
        Io {
            mem: machine.mem.alias(),
            machine,
            out: Outbox::default(),
            clock,
        }
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn set_irq(&self, intid: u32, level: bool) {
        if self.machine.gic_v3.load(Ordering::Relaxed) {
            if let Some(sink) = self.machine.irq_sink.get() {
                return sink(intid, level);
            }
        }
        let mask = self.machine.gic.lock().set_line(0, intid, level);
        if mask != 0 {
            self.machine.kick_mask(mask, usize::MAX);
        }
    }

    /// Copy guest memory out. False if the range is not RAM.
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        self.mem.read(addr, buf)
    }

    /// Copy into guest memory (DMA), dropping JIT code of the pages written.
    pub fn write(&self, addr: u64, data: &[u8]) -> bool {
        if !self.mem.write(addr, data) {
            return false;
        }
        self.drop_code(addr, data.len() as u64);
        true
    }

    /// Zero `len` bytes of guest memory at `addr`, giving the host back the memory under them
    /// where it can (`Ram::discard`), and drop JIT code of those pages on every CPU. False, and
    /// nothing done, if the range is not all RAM.
    pub fn discard(&self, addr: u64, len: u64) -> bool {
        if !self.mem.discard(addr, len) {
            return false;
        }
        self.drop_code(addr, len);
        true
    }

    /// Drop what CPUs compiled or decoded from the pages of [addr, addr + len), which is RAM.
    fn drop_code(&self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        // What was written is seen before the flags are read (`Machine::hold_code`)
        fence(Ordering::SeqCst);
        let first = addr >> 12;
        let last = (addr + len - 1) >> 12;
        for p in first..=last {
            let flag = &self.machine.code_pages[p as usize];
            if flag.load(Ordering::Relaxed) != 0 {
                flag.store(0, Ordering::Relaxed);
                self.machine.invalidate_code(p as u32, usize::MAX);
            }
        }
    }

    pub fn read_u16(&self, addr: u64) -> u16 {
        let mut b = [0; 2];
        self.read(addr, &mut b);
        u16::from_le_bytes(b)
    }
    pub fn read_u32(&self, addr: u64) -> u32 {
        let mut b = [0; 4];
        self.read(addr, &mut b);
        u32::from_le_bytes(b)
    }
    pub fn read_u64(&self, addr: u64) -> u64 {
        let mut b = [0; 8];
        self.read(addr, &mut b);
        u64::from_le_bytes(b)
    }
    /// Ring bookkeeping writes (not code).
    pub fn write_u16(&self, addr: u64, v: u16) {
        self.mem.write(addr, &v.to_le_bytes());
    }
    pub fn write_u32(&self, addr: u64, v: u32) {
        self.mem.write(addr, &v.to_le_bytes());
    }
}

/// Which devices a machine has.
#[derive(Clone, Debug)]
pub struct DeviceConfig {
    /// virtio console (hvc0)
    pub console: bool,
    /// 9p filesystem with this mount tag
    pub fs_tag: Option<String>,
    /// Bytes of decompressed file contents the 9p filesystem keeps on the host (the guest's
    /// page cache keeps what it uses often): a cap on what reading files costs the host
    pub fs_cache: usize,
    /// virtio-net with the user-mode network
    pub net: bool,
    pub mac: [u8; 6],
    /// virtio-balloon with free page reporting: the guest's kernel reports memory it freed, and
    /// it is zeroed, so snapshots leave it out (off by default: the machine's devices are part of
    /// what a snapshot must match, and the guest's kernel needs CONFIG_VIRTIO_BALLOON and
    /// CONFIG_PAGE_REPORTING)
    pub free_page_reporting: bool,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        DeviceConfig {
            console: true,
            fs_tag: None,
            fs_cache: fs::DEFAULT_CACHE,
            net: false,
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            free_page_reporting: false,
        }
    }
}

pub struct Devices {
    pub uart: uart::Uart,
    pub pci: pci::Bus,
    /// The VM generation ID (see `Board::seed`)
    pub vmgenid: [u8; 16],
}

/// PCI slots: fixed, so snapshots line up.
pub const SLOT_CONSOLE: u8 = 1;
pub const SLOT_FS: u8 = 2;
/// Snapshot extension: the 9p fids' owners
const EXT_P9_OWNERS: u32 = u32::from_le_bytes(*b"P9OW");
/// Snapshot extension: the VM generation ID
const EXT_VMGENID: u32 = u32::from_le_bytes(*b"VGID");
pub const SLOT_NET: u8 = 3;
pub const SLOT_BALLOON: u8 = 4;

impl Devices {
    pub fn new(cfg: &DeviceConfig) -> Devices {
        let mut pci = pci::Bus::default();
        if cfg.console {
            pci.add(
                SLOT_CONSOLE,
                virtio::Device::Console(console::Console::default()),
            );
        }
        if let Some(tag) = &cfg.fs_tag {
            pci.add(
                SLOT_FS,
                virtio::Device::P9(p9::P9::new(tag, {
                    let mut f = fs::Fs::empty();
                    f.set_cache_limit(cfg.fs_cache);
                    f
                })),
            );
        }
        if cfg.net {
            pci.add(SLOT_NET, virtio::Device::Net(net::Net::new(cfg.mac)));
        }
        if cfg.free_page_reporting {
            pci.add(SLOT_BALLOON, virtio::Device::Balloon(balloon::Balloon::default()));
        }
        Devices {
            uart: uart::Uart::default(),
            pci,
            vmgenid: [0; 16],
        }
    }

    pub fn mmio_read(&mut self, io: &Io, addr: u64, size: u32) -> Option<u64> {
        if (board::UART_BASE..board::UART_BASE + board::UART_SIZE).contains(&addr) {
            return Some(self.uart.read(io, (addr - board::UART_BASE) & 7) as u64);
        }
        if (board::VMGENID_BASE..board::VMGENID_BASE + board::VMGENID_SIZE).contains(&addr) {
            let off = (addr - board::VMGENID_BASE) as usize;
            let mut v = 0u64;
            for i in (0..size as usize).rev() {
                v = v << 8 | *self.vmgenid.get(off + i).unwrap_or(&0) as u64;
            }
            return Some(v);
        }
        if (board::PCI_ECAM_BASE..board::PCI_ECAM_BASE + board::PCI_ECAM_SIZE).contains(&addr) {
            return Some(self.pci.config_read(addr - board::PCI_ECAM_BASE, size) as u64);
        }
        if (board::PCI_MMIO_BASE..board::PCI_MMIO_BASE + board::PCI_MMIO_SIZE).contains(&addr) {
            if size == 8 {
                let lo = self.pci.bar_read(io, addr, 4) as u64;
                let hi = self.pci.bar_read(io, addr + 4, 4) as u64;
                return Some(lo | hi << 32);
            }
            return Some(self.pci.bar_read(io, addr, size) as u64);
        }
        if (board::PCI_PIO_BASE..board::PCI_PIO_BASE + board::PCI_PIO_SIZE).contains(&addr) {
            return Some(crate::bits::ones(size * 8));
        }
        None
    }

    pub fn mmio_write(&mut self, io: &Io, addr: u64, size: u32, value: u64) -> bool {
        if (board::VMGENID_BASE..board::VMGENID_BASE + board::VMGENID_SIZE).contains(&addr) {
            return true; // read-only
        }
        if (board::UART_BASE..board::UART_BASE + board::UART_SIZE).contains(&addr) {
            self.uart
                .write(io, (addr - board::UART_BASE) & 7, value as u8);
            return true;
        }
        if (board::PCI_ECAM_BASE..board::PCI_ECAM_BASE + board::PCI_ECAM_SIZE).contains(&addr) {
            self.pci
                .config_write(addr - board::PCI_ECAM_BASE, size, value as u32);
            return true;
        }
        if (board::PCI_MMIO_BASE..board::PCI_MMIO_BASE + board::PCI_MMIO_SIZE).contains(&addr) {
            if size == 8 {
                self.pci.bar_write(io, addr, 4, value as u32);
                self.pci.bar_write(io, addr + 4, 4, (value >> 32) as u32);
            } else {
                self.pci.bar_write(io, addr, size, value as u32);
            }
            return true;
        }
        (board::PCI_PIO_BASE..board::PCI_PIO_BASE + board::PCI_PIO_SIZE).contains(&addr)
    }

    pub fn console(&mut self) -> Option<(&mut virtio::Transport, &mut console::Console)> {
        match self.pci.slot_mut(SLOT_CONSOLE) {
            Some((t, virtio::Device::Console(c))) => Some((t, c)),
            _ => None,
        }
    }

    pub fn p9(&mut self) -> Option<(&mut virtio::Transport, &mut p9::P9)> {
        match self.pci.slot_mut(SLOT_FS) {
            Some((t, virtio::Device::P9(c))) => Some((t, c)),
            _ => None,
        }
    }

    pub fn net(&mut self) -> Option<(&mut virtio::Transport, &mut net::Net)> {
        match self.pci.slot_mut(SLOT_NET) {
            Some((t, virtio::Device::Net(c))) => Some((t, c)),
            _ => None,
        }
    }

    /// An upper bound of what the 9p filesystem adds to `save` into `w` (the rest is small)
    pub fn save_size_hint(&self, w: &W) -> usize {
        match self.pci.slot(SLOT_FS) {
            Some((_, virtio::Device::P9(p))) => p.fs.save_size_hint(w),
            _ => 0,
        }
    }

    /// What the 9p filesystem holds in host memory (none: there is no file system).
    pub fn fs_stats(&self) -> fs::Stats {
        match self.pci.slot(SLOT_FS) {
            Some((_, virtio::Device::P9(p))) => p.fs.stats(),
            _ => fs::Stats::default(),
        }
    }

    /// What `save` left out of a writer that leaves contents out (ser::Later): from the 9p filesystem
    pub fn saved_contents(&self, ino: u64, chunk: Option<usize>) -> Option<&[u8]> {
        match self.pci.slot(SLOT_FS) {
            Some((_, virtio::Device::P9(p))) => p.fs.saved_contents(ino, chunk),
            _ => None,
        }
    }

    pub fn save(&self, w: &mut W) {
        self.uart.save(w);
        self.pci.save(w);
        // Additions to the format go last, each tagged, so older snapshots (which end here)
        // still load
        if let Some((_, virtio::Device::P9(p))) = self.pci.slot(SLOT_FS) {
            w.u32(EXT_P9_OWNERS);
            p.save_owners(w);
        }
        w.u32(EXT_VMGENID);
        w.bytes(&self.vmgenid);
    }

    pub fn load(&mut self, r: &mut R) -> Option<()> {
        self.uart.load(r)?;
        self.pci.load(r)?;
        while r.0.len() >= 4 {
            match r.u32()? {
                EXT_P9_OWNERS => self.p9()?.1.load_owners(r)?,
                EXT_VMGENID => self.vmgenid = r.bytes()?.try_into().ok()?,
                _ => return None,
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::*;

    #[test]
    fn output_the_host_is_not_taking_is_bounded_and_counted() {
        let out = Outbox::default();
        let line = vec![b'x'; 1 << 20];
        for _ in 0..(MAX_OUTPUT >> 20) + 4 {
            out.push(Event::Console(line.clone()));
            out.push(Event::TcpClosed { id: 1 }); // interleaved: no merging to hide behind
        }
        let queued: usize = out
            .drain()
            .iter()
            .map(|e| match e {
                Event::Console(b) => b.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(queued, MAX_OUTPUT);
        assert_eq!(out.dropped_output(), 4 << 20);
        // Drained, there is room again
        out.push(Event::Serial(b"after".to_vec()));
        assert!(matches!(&out.drain()[..], [Event::Serial(b)] if b == b"after"));
    }
}

#[cfg(test)]
mod io_tests {
    use super::*;

    /// Code a device writes as a CPU reads it to keep it: the CPU is told, or read what was written
    #[test]
    fn a_cpu_that_kept_code_from_before_a_device_wrote_it_is_told() {
        const ROUNDS: u64 = 200_000;
        const AT: u64 = 0x3000;
        let io = Io::new(Arc::new(crate::smp::Machine::new(1 << 20, 2)), || 0);
        let turn = AtomicU64::new(0);
        let read = AtomicU64::new(0);
        let gen = || io.machine.code_inval.lock().gen;
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 1..=ROUNDS {
                    while turn.load(Ordering::Acquire) != 2 * i - 1 {
                        std::hint::spin_loop();
                    }
                    io.machine.hold_code((AT >> 12) as usize);
                    read.store(io.mem.load(AT, 8), Ordering::Relaxed);
                    turn.store(2 * i, Ordering::Release);
                }
            });
            let mut stale = 0;
            for i in 1..=ROUNDS {
                let before = gen();
                turn.store(2 * i - 1, Ordering::Release);
                // (At every distance from the other thread's read)
                for n in 0..i % 256 {
                    std::hint::black_box(n);
                }
                io.write(AT, &i.to_le_bytes());
                while turn.load(Ordering::Acquire) != 2 * i {
                    std::hint::spin_loop();
                }
                stale += u32::from(read.load(Ordering::Relaxed) != i && gen() == before);
                io.machine.code_pages[(AT >> 12) as usize].store(0, Ordering::Relaxed);
            }
            assert_eq!(stale, 0, "rounds of {ROUNDS} that left the CPU with old code");
        });
    }

    /// What the guest reports free is zeroed and loses its compiled code everywhere; a range
    /// that isn't all RAM is refused, untouched.
    #[test]
    fn discard_zeroes_ram_and_drops_its_code() {
        let io = Io::new(Arc::new(crate::smp::Machine::new(1 << 20, 1)), || 0);
        io.write(0x3000, &[0xab; 0x2000]);
        io.machine.code_pages[4].store(1, Ordering::Relaxed);
        let gen = io.machine.code_inval.lock().gen;
        assert!(io.discard(0x3000, 0x2000));
        let mut back = vec![1u8; 0x2000];
        io.read(0x3000, &mut back);
        assert!(back.iter().all(|&b| b == 0));
        assert_eq!(io.machine.code_pages[4].load(Ordering::Relaxed), 0);
        assert!(io.machine.code_inval.lock().gen > gen, "the other CPUs were not told");
        // Past RAM, or wrapping: nothing done
        io.write(0xf_f000, &[0xcd; 0x1000]);
        assert!(!io.discard(0xf_f000, 0x2000));
        assert!(!io.discard(u64::MAX - 0xfff, 0x2000));
        let mut b = [0u8; 1];
        io.read(0xf_f000, &mut b);
        assert_eq!(b[0], 0xcd);
    }
}
