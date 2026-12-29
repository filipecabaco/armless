//! AArch64 CPU state, the run loop, exceptions, interrupts and the physical bus.
//!
//! The instruction semantics live in `a64.rs`, address translation in `mmu.rs`.

use std::mem::offset_of;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use crate::board::{self, Host};
use crate::jit::gen::FastTable;
use crate::mmu::Tlb;
use crate::smp::{self, Machine};

#[allow(unsafe_code, unsafe_op_in_unsafe_fn)]
mod interp;
#[cfg(test)]
mod regress_tests;
#[cfg(armless_hvf)]
mod hv;
#[cfg(armless_hw)]
mod hw;
#[cfg(armless_hw)]
pub use hw::hypervisor_probe;
#[cfg(armless_kvm)]
mod kvm;
#[cfg(armless_hvf)]
pub(crate) use hv::exit_vcpu as hv_exit;
#[cfg(armless_kvm)]
pub(crate) use kvm::exit_vcpu as hv_exit;

/// Exception classes used in ESR_EL1.EC.
pub mod ec {
    pub const UNKNOWN: u32 = 0x00;
    pub const WFX: u32 = 0x01;
    pub const FP_ACCESS: u32 = 0x07;
    pub const ILLEGAL_STATE: u32 = 0x0e;
    pub const SVC64: u32 = 0x15;
    pub const HVC64: u32 = 0x16;
    pub const SMC64: u32 = 0x17;
    pub const SYS64: u32 = 0x18;
    pub const IABT_LOW: u32 = 0x20;
    pub const IABT_CUR: u32 = 0x21;
    pub const PC_ALIGN: u32 = 0x22;
    pub const DABT_LOW: u32 = 0x24;
    pub const DABT_CUR: u32 = 0x25;
    pub const SP_ALIGN: u32 = 0x26;
    pub const BRK64: u32 = 0x3c;
}

/// Why the CPU stopped for good (or until the host intervenes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// PSCI SYSTEM_OFF / CPU_OFF.
    PowerOff,
    /// PSCI SYSTEM_RESET.
    Reset,
    /// HLT #imm — used by bare-metal tests to signal the end of a run.
    Halt(u16),
    /// Undefined instruction while `trap_undefined` is set (debugging aid).
    Undefined { pc: u64, insn: u32 },
    /// An exception was taken while VBAR_EL1 is 0 and the MMU is off; with no
    /// vector table this would just spin, so the core stops and reports it.
    UnhandledException { esr: u64, elr: u64, far: u64 },
}

/// Result of a `run` slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// The instruction budget ran out; call `run` again.
    Budget,
    /// The guest executed WFI with nothing pending. The host should wait until
    /// `wake_ns` (host clock) or until a device raises an interrupt.
    Idle {
        wake_ns: Option<u64>,
    },
    Stop(StopReason),
}

/// The YIELDs of a spin loop (`Cpu::yield_idles`): more than the locks make that spin a little before
/// they block (glibc's 100, Go's 120).
pub(crate) const SPIN_YIELDS: u32 = 256;

/// Control-flow outcomes of executing one instruction other than "fall through".
#[derive(Debug)]
pub enum Event {
    /// Synchronous exception to EL1. `ret_next` selects the preferred return
    /// address: the next instruction (SVC/HVC/SMC) or this one (faults).
    Sync {
        ec: u32,
        iss: u32,
        far: Option<u64>,
        ret_next: bool,
    },
    Wfi,
    Stop(StopReason),
}

pub type Res<T> = Result<T, Event>;

impl Event {
    pub fn undefined() -> Event {
        Event::Sync {
            ec: ec::UNKNOWN,
            iss: 0,
            far: None,
            ret_next: false,
        }
    }
}

/// EL1 system registers held in fields; anything else lives in `other`.
#[derive(Clone, Default)]
pub struct SysRegs {
    pub sctlr: u64,
    pub actlr: u64,
    pub cpacr: u64,
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub tcr: u64,
    pub spsr: u64,
    pub elr: u64,
    pub esr: u64,
    pub far: u64,
    pub par: u64,
    pub mair: u64,
    pub amair: u64,
    pub vbar: u64,
    pub contextidr: u64,
    pub tpidr_el1: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub cntkctl: u64,
    pub cntv_ctl: u64,
    pub cntv_cval: u64,
    pub cntp_ctl: u64,
    pub cntp_cval: u64,
    pub mdscr: u64,
    pub csselr: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub afsr0: u64,
    pub afsr1: u64,
    pub other: std::collections::BTreeMap<u32, u64>,
}

/// A guest's wait in WFE, over the many WFEs of its loop: since when, until when it last waited,
/// and what it took.
#[derive(Default, Clone, Copy)]
pub(crate) struct WfeWait {
    pub start_ns: u64,
    pub last_ns: u64,
    pub last_insn: u64,
    pub spins: u64,
    pub yields: u64,
}

/// More instructions than this between two WFEs that found nothing changed: the guest did other
/// work, so the second begins another wait.
const WFE_GAP_INSNS: u64 = 4096;

/// When a CPU's wait began, and the clock as last read while it spins (read every 64 polls).
#[derive(Default)]
struct SpinWait {
    start: u64,
    last: u64,
}

impl SpinWait {
    fn start<H: Host>(&mut self, host: &mut H) {
        self.start = host.now_ns();
        self.last = self.start;
    }

    fn elapsed<H: Host>(&mut self, host: &mut H) -> u64 {
        self.last = host.now_ns();
        self.last.saturating_sub(self.start)
    }

    /// Still within `limit` ns of the start.
    fn within<H: Host>(&mut self, host: &mut H, spins: u64, limit: u64) -> bool {
        if spins.is_multiple_of(64) {
            self.last = host.now_ns();
        }
        self.last.saturating_sub(self.start) < limit
    }
}

pub struct Cpu<H: Host> {
    /// X0..X30. Register 31 is SP or XZR depending on the instruction. Slot 31 is a zero that nothing
    /// writes and slot 32 a sink that nothing reads, which the pre-decoded loop (`interp`) reads and
    /// writes as XZR.
    pub x: [u64; 33],
    pub pc: u64,
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    /// PSTATE.DAIF in its SPSR position (bits 9..6).
    pub daif: u32,
    /// Current exception level: 0 or 1.
    pub el: u8,
    /// PSTATE.SPSel at EL1: true = SP_EL1, false = SP_EL0.
    pub spsel: bool,
    pub sys: SysRegs,
    /// SIMD&FP registers V0..V31.
    pub vreg: [u128; 32],

    /// Guest physical RAM, starting at physical address 0.
    /// An alias of `machine.mem`. Crate-private: the fast-TLB hit paths access it
    /// unchecked, so it must not be replaced behind their back (see `mem()`).
    pub(crate) mem: crate::ram::Ram,
    /// What the CPUs share (GIC, RTC, timer, power and TLB coordination).
    pub machine: Arc<Machine>,
    /// This CPU's number (MPIDR Aff0, GIC CPU interface).
    pub index: usize,
    /// `machine.cpus[index].attn`, the "look at shared state" flag.
    attn: *const AtomicU8,
    pub host: H,
    pub(crate) tlb: Tlb,
    /// Host fast paths (RAM pages only), one set per exception level:
    /// a direct-mapped read and write TLB, and the current code page.
    pub(crate) fast: [FastTlb; 2],

    /// Exclusive monitor: armed (non-zero) by a load-exclusive of physical
    /// address `excl_addr`. Plain fields so JIT-generated code can use them.
    pub(crate) excl_armed: u8,
    /// See `run_length`. (Not natively, where it never changes: with it system calls took 3% longer.)
    #[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
    run_length: u64,
    pub(crate) excl_addr: u64,
    /// What the load saw: a store-exclusive succeeds only if memory still holds it.
    pub(crate) excl_value: u64,
    pub(crate) excl_value2: u64,
    /// TLB generation that a DSB must wait for every CPU to apply (0: none).
    pub(crate) tlb_sync_gen: u64,
    /// The guest's wait in WFE that is going on, if any (`wfe`).
    pub(crate) wfe_wait: Option<WfeWait>,
    /// Instruction-cache invalidations (Machine::code_inval) applied so far.
    pub(crate) code_seen: u64,
    /// Size of the last load-exclusive (what WFE watches), and the WFE event
    /// register (set by SEVL/SEV).
    pub(crate) excl_size: u32,
    pub(crate) event_register: bool,
    /// With one CPU, a loop of YIELDs waits for something only another thread, or the host, can do:
    /// after SPIN_YIELDS of them `run` leaves with `Exit::Idle`, for the host to run what is waited
    /// for. Off for a guest with a kernel, which knows it has one CPU. Set before anything runs.
    pub yield_idles: bool,
    /// YIELDs since `run` was called (`yield_idles`)
    pub(crate) spin_yields: u32,
    /// The PC is a block entry (target of a taken branch, exception or
    /// return, or the instruction after a JIT block): only there does the
    /// JIT look for or count blocks.
    pub(crate) jit_entry: bool,
    /// insn_count at which a JIT module stops chaining blocks.
    pub(crate) jit_limit: u64,
    pub(crate) next_pc: u64,
    /// Instructions retired since reset.
    pub insn_count: u64,
    /// Basic-block JIT state (enabled only where the host can compile wasm).
    pub jit: crate::jit::Jit,
    /// Exception raised inside a JIT helper, and its flag (read by blocks).
    pub(crate) jit_pending: Option<Event>,
    pub(crate) jit_pending_flag: u8,
    /// Stop instead of raising an exception on undefined instructions.
    pub trap_undefined: bool,
    /// Stop (`StopReason::UnhandledException`) at every synchronous exception instead of taking
    /// it, whatever VBAR and the MMU say: for a host that answers them itself (user mode, whose
    /// page tables may be on with no vector table).
    pub stop_on_exceptions: bool,
    /// The generic timers drive interrupts: off where nothing can arm them (user mode, whose
    /// CNTKCTL lets EL0 read the counters but not program the timers, and which has no interrupt
    /// controller to raise), so that entering `run` (after each system call there) reads no host
    /// clock and takes no lock for them.
    pub timers: bool,
    /// Whether the CPU runs in hardware (`hv`).
    #[cfg(armless_hw)]
    pub(crate) hv: hw::Backend,
    /// Last undefined instruction seen (for diagnostics), as (pc, insn).
    pub last_undefined: Option<(u64, u32)>,
}

// SAFETY: a CPU moves to its host thread once; the raw pointer it holds (`attn`) points into its
// own `machine`, which it keeps alive, at an atomic.
#[allow(unsafe_code)]
unsafe impl<H: Host + Send> Send for Cpu<H> {}

/// `pc` is in the page `page` (a page number) and aligned. A misaligned PC never is, so it
/// takes the slow fetch, and its alignment fault. In one comparison: rotated, the PC's low bits
/// land above any page number.
#[inline(always)]
fn same_aligned_page(pc: u64, page: u64) -> bool {
    pc.rotate_right(2) >> 10 == page
}

/// Entries of each fast table (a power of two; compiled code indexes them with it, too), and in the browser of
/// a small one (`FastTlb::set_large`). Two pages whose numbers have the same low bits push each other out at
/// every access: one of a Postgres query's did 26 million times, up to half of its first run.
pub(crate) const FAST_ENTRIES: usize = if cfg!(target_arch = "wasm32") { 8192 } else { SMALL_FAST_ENTRIES };
const SMALL_FAST_ENTRIES: usize = 4096;
/// Executable pages remembered besides the current one (`code_page`).
const CODE_ENTRIES: usize = 64;
/// Read and write slots a fast table remembers filling exactly, so that a flush clears only those;
/// past this many it clears the chunks of slots filled since (`FastTlb::chunks`).
const FILLED_MAX: usize = 64;
/// Slots per chunk: the table in 64 chunks, one bit each of a u64.
const CHUNK: usize = FAST_ENTRIES / 64;
/// The most instructions `step_page` runs in a row, so that `run` looks at the interrupts and at what
/// other CPUs asked of this one at least that often.
const PAGE_RUN: u64 = 256;
/// Instructions between two looks at the clock, and the most that compiled code runs before it returns. In the browser
/// the clock is a call to JavaScript, so it is looked at less often: every few microseconds.
const RUN: u64 = if cfg!(target_arch = "wasm32") { LONG_RUN } else { SHORT_RUN };
const SHORT_RUN: u64 = 0x400;
#[cfg_attr(not(any(target_arch = "wasm32", feature = "wasm-api")), allow(dead_code))]
const LONG_RUN: u64 = 0x1000;

/// The fast-table slots that may hold an entry: the `filled` ones while there are at most
/// FILLED_MAX, else every slot of the `chunks` filled since the last flush.
fn each_filled(filled: &[u16], chunks: u64, mut f: impl FnMut(usize)) {
    if filled.len() <= FILLED_MAX {
        filled.iter().for_each(|&i| f(i as usize));
        return;
    }
    let mut chunks = chunks;
    while chunks != 0 {
        let c = chunks.trailing_zeros() as usize;
        chunks &= chunks - 1;
        (c * CHUNK..(c + 1) * CHUNK).for_each(&mut f);
    }
}

/// An entry of the fast tables: a page the guest reads and one it writes, of the same low bits. The
/// tags are virtual pages as `page_tag` has them (`no_page`: none). One entry is one line of the cache, and compiled
/// code finds all of it with one index.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
pub(crate) struct FastPage {
    pub(crate) read_tag: u64,
    pub(crate) write_tag: u64,
    /// RAM pages, as `ram::fast_base` keeps them (u32 in every build: the JIT's code reads them
    /// as 4-byte entries).
    pub(crate) read_base: u32,
    pub(crate) write_base: u32,
    /// What to add to a guest address of the page for its linear-memory address (mod 2^32), for compiled code in
    /// the browser. Not of use for RAM above 4 GiB.
    pub(crate) read_add: u32,
    pub(crate) write_add: u32,
}

/// The tag of virtual page `page`: in the browser its address, so that one XOR with an address in it leaves
/// the offset, natively its number.
#[inline(always)]
pub(crate) const fn page_tag(page: u64) -> u64 {
    if cfg!(target_arch = "wasm32") { page << 12 } else { page }
}

/// The tag of slot `i` while it is empty: in the browser that of a page that has another slot, as any address
/// could be of a page the code looks for (the last one, u64::MAX, is that of an error number used as a pointer).
#[inline(always)]
const fn no_page(i: usize) -> u64 {
    if cfg!(target_arch = "wasm32") { page_tag(another_slot(i)) } else { u64::MAX }
}

/// A page whose slot is neither `i` nor the one after, where compiled code looks for the last byte of an access
/// that crosses into the next page, with a table of either size.
const fn another_slot(i: usize) -> u64 {
    (i ^ (SMALL_FAST_ENTRIES / 2)) as u64
}

impl FastPage {
    const fn none(i: usize) -> FastPage {
        FastPage { read_tag: no_page(i), write_tag: no_page(i), read_base: 0, write_base: 0, read_add: 0, write_add: 0 }
    }
}

/// `FastTlb::written` is kept: in the browser (and where it is tested), for native runs to be as they were.
const WRITE_FILTER: bool = cfg!(any(target_arch = "wasm32", test));
/// Words of `FastTlb::written`.
const WRITTEN: usize = 64;

/// Virtual page -> the RAM page it maps to, for pages known to be RAM
/// with the needed permission at one exception level.
pub(crate) struct FastTlb {
    pub(crate) pages: Vec<FastPage>,
    pub(crate) code_page: u64,
    pub(crate) code_base: u64,
    code_tag: Vec<u64>,
    code_bases: Vec<u64>,
    /// Read and write slots filled since the last flush (repeats possible), while there are at
    /// most FILLED_MAX of them.
    filled: Vec<u16>,
    /// Chunks with a slot filled since the last flush, one bit per CHUNK slots. Addresses a
    /// process uses cluster (text, heap, stack, libraries), so a flush after many fills still
    /// clears a few chunks, not the whole table.
    chunks: u64,
    /// Physical pages with a write entry filled since the last flush, by a hash (`written_bit`).
    written: [u64; WRITTEN],
    /// Whether `forget_write_page` looks there first (`set_write_filter`); natively it never does.
    write_filter: bool,
    /// See `mask()`.
    mask: usize,
    /// The linear-memory address of the RAM, in the browser.
    pub(crate) ram: u32,
}

impl FastTlb {
    fn new() -> FastTlb {
        #[cfg(not(target_arch = "wasm32"))]
        let mut pages = Vec::with_capacity(FAST_ENTRIES);
        #[cfg(target_arch = "wasm32")]
        let mut pages = crate::heap::low(crate::heap::low_table(), crate::heap::LOW_END, FAST_ENTRIES);
        pages.extend((0..FAST_ENTRIES).map(FastPage::none));
        FastTlb {
            pages,
            code_page: u64::MAX,
            code_base: 0,
            code_tag: vec![u64::MAX; CODE_ENTRIES],
            code_bases: vec![0; CODE_ENTRIES],
            filled: Vec::with_capacity(FILLED_MAX + 1),
            chunks: 0,
            written: [0; WRITTEN],
            write_filter: true,
            mask: FAST_ENTRIES - 1,
            ram: 0,
        }
    }

    /// The slot of virtual page `page`.
    #[inline(always)]
    pub(crate) fn index(&self, page: u64) -> usize {
        page as usize & self.mask()
    }

    /// The slots in use, less one.
    #[inline(always)]
    pub(crate) fn mask(&self) -> usize {
        // (No field to read natively, where it is always the same)
        if cfg!(target_arch = "wasm32") { self.mask & (FAST_ENTRIES - 1) } else { FAST_ENTRIES - 1 }
    }

    /// Use the whole table, or its first SMALL_FAST_ENTRIES slots. Drops the entries; compiled code has the
    /// size in it, so there may be none yet.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn set_large(&mut self, on: bool) {
        self.flush();
        self.mask = if on { FAST_ENTRIES } else { SMALL_FAST_ENTRIES } - 1;
    }

    /// Whether `forget_write_page` first asks `written`.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn set_write_filter(&mut self, on: bool) {
        self.write_filter = on;
    }

    /// See `FastPage::read_add`.
    #[inline(always)]
    fn add(&self, page: u64, base: u64) -> u32 {
        self.ram.wrapping_add(base as u32).wrapping_sub((page << 12) as u32)
    }

    /// Serve reads of virtual page `page` from the RAM page at `base`.
    #[inline]
    fn fill_read(&mut self, page: u64, base: u64) {
        let i = self.index(page);
        self.pages[i].read_tag = page_tag(page);
        self.pages[i].read_base = crate::ram::fast_base(base);
        self.pages[i].read_add = self.add(page, base);
        self.filled(i);
    }

    /// Serve writes to virtual page `page` from the RAM page at `base`.
    #[inline]
    fn fill_write(&mut self, page: u64, base: u64) {
        let i = self.index(page);
        self.pages[i].write_tag = page_tag(page);
        self.pages[i].write_base = crate::ram::fast_base(base);
        if WRITE_FILTER {
            let (word, bit) = Self::written_bit(base);
            self.written[word] |= bit;
        }
        self.pages[i].write_add = self.add(page, base);
        self.filled(i);
    }

    #[inline]
    fn filled(&mut self, i: usize) {
        self.chunks |= 1 << (i / CHUNK);
        if self.filled.len() <= FILLED_MAX {
            self.filled.push(i as u16); // one past FILLED_MAX marks the list as overflowed
        }
    }

    pub(crate) fn flush(&mut self) {
        // Only filled slots hold entries: a context switch clears what it filled, not the table
        each_filled(&self.filled, self.chunks, |i| {
            self.pages[i].read_tag = no_page(i);
            self.pages[i].write_tag = no_page(i);
        });
        self.filled.clear();
        self.chunks = 0;
        self.code_page = u64::MAX;
        self.code_tag.fill(u64::MAX);
        if WRITE_FILTER {
            self.written = [0; WRITTEN];
        }
    }

    /// Remove entries for the virtual page `page` (compared under `mask`).
    pub(crate) fn forget_page(&mut self, page: u64, mask: u64) {
        let i = self.index(page);
        // The slot is chosen by the low page bits, which `mask` keeps.
        let (tag, mask_tag) = (page_tag(page), page_tag(mask));
        if self.pages[i].read_tag & mask_tag == tag {
            self.pages[i].read_tag = no_page(i);
        }
        if self.pages[i].write_tag & mask_tag == tag {
            self.pages[i].write_tag = no_page(i);
        }
        if self.code_page & mask == page {
            self.code_page = u64::MAX;
        }
        let c = page as usize & (CODE_ENTRIES - 1);
        if self.code_tag[c] & mask == page {
            self.code_tag[c] = u64::MAX;
        }
    }

    /// Where `written` has the physical page at `base` (and others).
    #[inline(always)]
    fn written_bit(base: u64) -> (usize, u64) {
        let page = (base >> 12) as usize;
        (page / 64 % WRITTEN, 1 << (page % 64))
    }

    /// Remove write entries mapping to the physical page at `base`.
    pub(crate) fn forget_write_page(&mut self, base: u64) {
        if WRITE_FILTER && self.write_filter {
            let (word, bit) = Self::written_bit(base);
            if self.written[word] & bit == 0 {
                return; // no entry since the last flush was for it
            }
        }
        let base = crate::ram::fast_base(base);
        // Only filled slots can hold an entry
        each_filled(&self.filled, self.chunks, |i| {
            if self.pages[i].write_tag != no_page(i) && self.pages[i].write_base == base {
                self.pages[i].write_tag = no_page(i);
            }
        });
    }

    /// Where compiled code finds what loads need, and what stores need.
    pub(crate) fn tables(&self) -> [FastTable; 2] {
        let at = |offset: usize| (self.pages.as_ptr() as usize + offset) as u64;
        [
            FastTable {
                tag: at(offset_of!(FastPage, read_tag)),
                base: at(offset_of!(FastPage, read_base)),
                add: at(offset_of!(FastPage, read_add)),
            },
            FastTable {
                tag: at(offset_of!(FastPage, write_tag)),
                base: at(offset_of!(FastPage, write_base)),
                add: at(offset_of!(FastPage, write_add)),
            },
        ]
    }

    /// The table compiled code reads, as (start, bytes). It is allocated once and never moves.
    #[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
    pub(crate) fn table(&self) -> (u64, u64) {
        (self.pages.as_ptr() as u64, std::mem::size_of_val(&self.pages[..]) as u64)
    }
}

const DAIF_ALL: u32 = 0xf << 6;
const DAIF_I: u32 = 1 << 7;

impl<H: Host> Cpu<H> {
    /// Arm or clear the exclusive monitor (keeps the JIT's mirror in sync).
    #[inline]
    pub(crate) fn set_excl(&mut self, e: Option<u64>) {
        self.excl_armed = e.is_some() as u8;
        self.excl_addr = e.unwrap_or(0);
    }

    /// Another thread's registers go into this CPU: an exclusive access the one before began is over.
    pub fn clear_exclusive(&mut self) {
        self.set_excl(None);
    }

    /// The monitored physical address, if the exclusive monitor is armed.
    #[inline(always)]
    pub(crate) fn excl(&self) -> Option<u64> {
        if self.excl_armed != 0 {
            Some(self.excl_addr)
        } else {
            None
        }
    }

    /// A store to physical address `pa` disarms the exclusive monitor if it is on the same 64 bytes.
    #[inline(always)]
    fn clear_excl_at(&mut self, pa: u64) {
        if self.excl().is_some_and(|e| e & !0x3f == pa & !0x3f) {
            self.set_excl(None);
        }
    }

    /// Guest physical RAM. Read-only from outside the crate: replacing it would
    /// leave fast-TLB entries pointing into the old RAM.
    #[inline]
    pub fn mem(&self) -> &crate::ram::Ram {
        &self.mem
    }

    /// A single-CPU machine.
    pub fn new(memory_size: usize, host: H) -> Cpu<H> {
        assert!(
            memory_size as u64 <= board::RAM_MAX,
            "more RAM than a machine has"
        );
        Self::new_smp(Arc::new(Machine::new(memory_size, 1)), 0, host)
    }

    /// CPU `index` of `machine`. CPU 0 resets the machine and starts
    /// running; the others stay off until PSCI CPU_ON.
    pub fn new_smp(machine: Arc<Machine>, index: usize, host: H) -> Cpu<H> {
        assert!(index < machine.ncpus);
        // Tables by physical page go to RAM's end
        let memory_size = machine.mem.end();
        let attn = &machine.cpus[index].attn as *const AtomicU8;
        let mut cpu = Cpu {
            x: [0; 33],
            pc: 0,
            sp_el0: 0,
            sp_el1: 0,
            n: false,
            z: false,
            c: false,
            v: false,
            daif: DAIF_ALL,
            el: 1,
            spsel: true,
            sys: SysRegs::default(),
            vreg: [0; 32],
            mem: machine.mem.alias(),
            machine,
            index,
            attn,
            host,
            tlb: Tlb::new(),
            fast: [FastTlb::new(), FastTlb::new()],
            excl_armed: 0,
            #[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
            run_length: RUN,
            excl_addr: 0,
            excl_value: 0,
            excl_value2: 0,
            tlb_sync_gen: 0,
            wfe_wait: None,
            code_seen: 0,
            excl_size: 8,
            event_register: false,
            yield_idles: false,
            spin_yields: 0,
            jit_entry: true,
            jit_limit: 0,
            next_pc: 0,
            insn_count: 0,
            trap_undefined: false,
            stop_on_exceptions: false,
            timers: true,
            #[cfg(armless_hw)]
            hv: hw::Backend::Off,
            last_undefined: None,
            jit: crate::jit::Jit::new(memory_size),
            jit_pending: None,
            jit_pending_flag: 0,
        };
        for f in &mut cpu.fast {
            f.ram = cpu.mem.as_ptr() as usize as u32;
        }
        cpu.reset();
        cpu
    }

    /// Checked before every instruction: a pointer saves the walk through `machine.cpus`.
    #[inline(always)]
    #[allow(unsafe_code)]
    fn attn(&self) -> &AtomicU8 {
        // SAFETY: points into `self.machine`, which this CPU keeps alive.
        unsafe { &*self.attn }
    }

    /// The guest wrote `size` bytes at `pa` on a page with code. If that dropped compiled code,
    /// the block running (perhaps the one that made the write, on the same page) must not go on
    /// running what it was compiled from: it leaves at its next chained branch or ISB, as it does
    /// for an interrupt, and the run loop finds what the page holds now.
    pub(crate) fn code_written(&mut self, pa: u64, size: u32) {
        if self.jit.code_written(pa, size) {
            self.set_irq_dirty();
        }
    }

    /// Re-evaluate interrupts (and shared state) before the next instruction.
    #[inline(always)]
    pub(crate) fn set_irq_dirty(&self) {
        self.attn().store(1, Ordering::Relaxed);
    }

    pub(crate) fn attn_ptr(&self) -> *const u8 {
        self.attn as *const u8
    }

    /// Tell the CPUs in `mask` that their interrupt state may have changed.
    pub(crate) fn kick(&self, mask: u32) {
        if mask & (1 << self.index) != 0 {
            self.set_irq_dirty();
        }
        if mask & !(1 << self.index) != 0 {
            self.machine.kick_mask(mask, self.index);
        }
    }

    /// Whether this CPU's IRQ input is asserted.
    pub(crate) fn irq_asserted(&self) -> bool {
        self.machine.gic.lock().irq_asserted(self.index)
    }

    /// Architectural reset into EL1h with the MMU off. CPU 0 also resets
    /// what the CPUs share (GIC, timer, power state of the others).
    pub fn reset(&mut self) {
        if self.index == 0 {
            let m = &self.machine;
            *m.gic.lock() = crate::gic::Gic::new(m.ncpus);
            m.timer_ns_base.store(self.host.now_ns(), Ordering::SeqCst);
            m.timer_cnt_base.store(0, Ordering::SeqCst);
            m.stop.store(smp::STOP_NONE, Ordering::SeqCst);
            for (i, c) in m.cpus.iter().enumerate().take(m.ncpus) {
                c.power.store(
                    if i == 0 { smp::POWER_ON } else { smp::POWER_OFF },
                    Ordering::SeqCst,
                );
            }
        }
        self.reset_local();
    }

    /// Reset this CPU's own state only.
    fn reset_local(&mut self) {
        self.x = [0; 33];
        self.vreg = [0; 32];
        self.pc = board::RAM_BASE;
        self.sp_el0 = 0;
        self.sp_el1 = 0;
        self.n = false;
        self.z = false;
        self.c = false;
        self.v = false;
        self.daif = DAIF_ALL;
        self.el = 1;
        self.spsel = true;
        self.sys = SysRegs {
            // RES1 bits of SCTLR_EL1 as reset by firmware; MMU and caches off.
            sctlr: 0x30d0_0800,
            ..SysRegs::default()
        };
        self.tlb_flush();
        self.jit.flush_all();
        self.set_excl(None);
        self.tlb_sync_gen = 0;
        self.wfe_wait = None;
        self.machine.cpus[self.index].tlb_seen.store(
            self.machine.tlb_gen.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        self.set_irq_dirty();
    }

    // ---------------------------------------------------------------- registers

    /// Read Xn where 31 is XZR.
    #[inline(always)]
    pub fn xr(&self, r: u32) -> u64 {
        if r == 31 {
            0
        } else {
            self.x[r as usize]
        }
    }

    /// Read Xn where 31 is SP.
    #[inline(always)]
    pub fn xs(&self, r: u32) -> u64 {
        if r == 31 {
            self.sp()
        } else {
            self.x[r as usize]
        }
    }

    /// Write Xn where 31 is XZR (discarded).
    #[inline(always)]
    pub fn wr(&mut self, r: u32, v: u64) {
        if r != 31 {
            self.x[r as usize] = v;
        }
    }

    /// Write Xn where 31 is SP.
    #[inline(always)]
    pub fn ws(&mut self, r: u32, v: u64) {
        if r == 31 {
            self.set_sp(v);
        } else {
            self.x[r as usize] = v;
        }
    }

    #[inline(always)]
    pub fn sp(&self) -> u64 {
        if self.el == 0 || !self.spsel {
            self.sp_el0
        } else {
            self.sp_el1
        }
    }

    #[inline(always)]
    pub fn set_sp(&mut self, v: u64) {
        if self.el == 0 || !self.spsel {
            self.sp_el0 = v;
        } else {
            self.sp_el1 = v;
        }
    }

    pub fn nzcv(&self) -> u64 {
        ((self.n as u64) << 31)
            | ((self.z as u64) << 30)
            | ((self.c as u64) << 29)
            | ((self.v as u64) << 28)
    }

    pub fn set_nzcv(&mut self, v: u64) {
        self.n = v & (1 << 31) != 0;
        self.z = v & (1 << 30) != 0;
        self.c = v & (1 << 29) != 0;
        self.v = v & (1 << 28) != 0;
    }

    /// PSTATE in SPSR format.
    pub fn pstate(&self) -> u64 {
        let m = if self.el == 0 { 0 } else { 4 | self.spsel as u64 };
        self.nzcv() | self.daif as u64 | m
    }

    fn set_pstate(&mut self, spsr: u64) {
        self.set_nzcv(spsr);
        self.daif = (spsr as u32) & DAIF_ALL;
        match spsr & 0xf {
            0b0000 => {
                self.el = 0;
            },
            0b0100 => {
                self.el = 1;
                self.spsel = false;
            },
            0b0101 => {
                self.el = 1;
                self.spsel = true;
            },
            _ => {
                // Illegal return (EL2/EL3 or AArch32): stay at EL1h.
                self.el = 1;
                self.spsel = true;
            },
        }
        self.set_irq_dirty();
    }

    // -------------------------------------------------------------- exceptions

    /// Enter EL1 at `VBAR_EL1 + offset`, saving state the architectural way.
    /// `kind`: 0 sync, 1 IRQ, 2 FIQ, 3 SError.
    pub(crate) fn take_exception(&mut self, kind: u64, ret: u64) {
        let offset = if self.el == 0 {
            0x400
        } else if self.spsel {
            0x200
        } else {
            0
        };
        self.sys.spsr = self.pstate();
        self.sys.elr = ret;
        self.el = 1;
        self.spsel = true;
        self.daif = DAIF_ALL;
        self.set_excl(None);
        self.pc = self.sys.vbar.wrapping_add(offset + kind * 0x80);
        self.set_irq_dirty();
    }

    pub(crate) fn sync_exception(
        &mut self,
        ec: u32,
        iss: u32,
        far: Option<u64>,
        ret: u64,
    ) -> Result<(), StopReason> {
        self.sys.esr = ((ec as u64) << 26) | (1 << 25) | (iss as u64 & 0x1ff_ffff);
        if let Some(f) = far {
            self.sys.far = f;
        }
        if self.stop_on_exceptions || (self.sys.vbar == 0 && self.sys.sctlr & 1 == 0) {
            // Nothing installed a vector table: report rather than spin.
            self.sys.elr = ret;
            return Err(StopReason::UnhandledException {
                esr: self.sys.esr,
                elr: ret,
                far: self.sys.far,
            });
        }
        self.take_exception(0, ret);
        Ok(())
    }

    pub(crate) fn eret(&mut self) {
        let spsr = self.sys.spsr;
        let elr = self.sys.elr;
        self.set_pstate(spsr);
        self.next_pc = elr;
        self.set_excl(None);
    }

    // --------------------------------------------------------------- timers

    /// Generic timer counter value (CNTPCT/CNTVCT; CNTVOFF is zero).
    pub fn counter(&mut self) -> u64 {
        let now = self.host.now_ns();
        let m = &self.machine;
        let ns = now.wrapping_sub(m.timer_ns_base.load(Ordering::Relaxed));
        m.timer_cnt_base
            .load(Ordering::Relaxed)
            .wrapping_add(m.ticks_in_ns(ns))
    }

    /// Recompute timer ISTATUS bits and the PPI lines into the GIC.
    pub fn update_timers(&mut self) {
        if !self.timers {
            return;
        }
        let cnt = self.counter();
        let fire = |ctl: &mut u64, cval: u64| -> bool {
            let status = *ctl & 1 != 0 && cnt >= cval;
            if status {
                *ctl |= 4;
            } else {
                *ctl &= !4;
            }
            status && *ctl & 2 == 0
        };
        let v = fire(&mut self.sys.cntv_ctl, self.sys.cntv_cval);
        let p = fire(&mut self.sys.cntp_ctl, self.sys.cntp_cval);
        let changed = {
            let mut g = self.machine.gic.lock();
            g.set_line(self.index, board::PPI_VIRT_TIMER, v)
                | g.set_line(self.index, board::PPI_PHYS_TIMER, p)
        };
        // Only a timer line that changed can change what is pending: re-examining interrupts on
        // every poll (a lock and a scan of every line, each 1024 instructions) found nothing new
        // almost always. Everything else that can make an interrupt deliverable (DAIF, the GIC's
        // registers, devices) raises the flag itself.
        self.kick(changed);
    }

    /// Whether the clock is looked at every LONG_RUN instructions, and compiled code may run as many, or SHORT_RUN.
    #[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
    pub(crate) fn set_long_runs(&mut self, on: bool) {
        self.run_length = if on { LONG_RUN } else { SHORT_RUN };
    }

    /// Instructions between two looks at the clock, and the most compiled code runs before it returns.
    #[inline(always)]
    pub(crate) fn run_length(&self) -> u64 {
        #[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
        return self.run_length;
        #[cfg(not(any(target_arch = "wasm32", feature = "wasm-api")))]
        RUN
    }

    /// Host time at which the earliest armed timer will fire.
    pub fn next_timer_deadline_ns(&mut self) -> Option<u64> {
        let cnt = self.counter();
        let now = self.host.now_ns();
        let mut best: Option<u64> = None;
        for (ctl, cval) in [
            (self.sys.cntv_ctl, self.sys.cntv_cval),
            (self.sys.cntp_ctl, self.sys.cntp_cval),
        ] {
            if ctl & 1 != 0 && ctl & 2 == 0 {
                let ns = if cval <= cnt {
                    now
                } else {
                    now.saturating_add(self.machine.ns_for_ticks(cval - cnt))
                };
                best = Some(best.map_or(ns, |b: u64| b.min(ns)));
            }
        }
        best
    }

    /// Raise or lower a GIC input line (SPI numbers are GIC INTIDs, >= 32).
    pub fn set_irq_line(&mut self, intid: u32, level: bool) {
        let mask = self.machine.gic.lock().set_line(self.index, intid, level);
        self.kick(mask);
        self.set_irq_dirty();
    }

    pub(crate) fn sync_host_irqs(&mut self) {
        let index = self.index;
        let mut mask = 0;
        {
            let mut gic = self.machine.gic.lock();
            self.host
                .sync_irqs(&mut |intid, level| mask |= gic.set_line(index, intid, level));
        }
        if mask != 0 {
            self.kick(mask);
        }
    }

    fn irq_masked(&self) -> bool {
        self.daif & DAIF_I != 0
    }

    // --------------------------------------------------------------- run loop

    /// Execute up to `budget` instructions.
    pub fn run(&mut self, budget: u64) -> Exit {
        if !self.machine.started.load(Ordering::Relaxed) {
            self.machine.started.store(true, Ordering::Relaxed);
        }
        #[cfg(armless_hw)]
        if self.runs_in_hardware() {
            return self.run_hw(budget);
        }
        // Compiled code stores into RAM through its pointer, not through `Ram`
        self.mem.mark_written();
        self.machine.cpus[self.index]
            .run_state
            .store(smp::RUN_RUNNING, Ordering::SeqCst);
        if let Some(exit) = self.check_shared() {
            return self.leave(exit);
        }
        self.update_timers();
        self.spin_yields = 0;
        let mut executed = 0;
        let mut last_poll = 0;
        // The guest pc lives here between instructions rather than being read back from `self.pc`
        // (which `step_page` keeps up to date); whatever else may move it reloads it.
        let mut pc = self.pc;
        while executed < budget {
            if self.attn().load(Ordering::Relaxed) != 0 {
                self.attn().store(0, Ordering::Relaxed);
                if let Some(exit) = self.check_shared() {
                    return self.leave(exit);
                }
                self.sync_host_irqs();
                if !self.irq_masked() && self.irq_asserted() {
                    let ret = self.pc;
                    self.take_exception(1, ret);
                    self.jit_entry = true;
                }
                pc = self.pc;
            }
            if self.jit.enabled && self.jit_entry {
                let dispatched = self.jit_dispatch(&mut executed, budget);
                pc = self.pc;
                match dispatched {
                    Some(Some(exit)) => return self.leave(exit),
                    Some(None) => {
                        if executed - last_poll >= self.run_length() {
                            last_poll = executed;
                            self.update_timers();
                        }
                        continue;
                    },
                    None => {},
                }
            }
            // A run ends at the next timer poll too (`last_poll + 0x400`), as the straight-line runs of upstream do; a JIT
            // dispatch may have gone past it, and a run is at least one instruction, which `budget` still allows.
            let limit = budget.min(last_poll + self.run_length());
            self.jit.last_ran_block = false;
            let (r, n) = self.step_page(pc, limit.saturating_sub(executed).clamp(1, PAGE_RUN));
            executed += n;
            match r {
                Ok(next) => pc = next,
                Err(Event::Wfi) => {
                    self.update_timers();
                    self.sync_host_irqs();
                    if let Some(exit) = self.check_shared() {
                        return self.leave(exit);
                    }
                    if !self.irq_asserted() {
                        let wake_ns = self.next_timer_deadline_ns();
                        return self.leave(Exit::Idle { wake_ns });
                    }
                    pc = self.pc;
                },
                Err(Event::Stop(r)) => return self.leave(Exit::Stop(r)),
                Err(Event::Sync { .. }) => unreachable!("handled in step"),
            }
            // Poll the timer every so often; it is cheap but not free.
            if executed - last_poll >= self.run_length() {
                last_poll = executed;
                self.update_timers();
            }
        }
        self.leave(Exit::Budget)
    }

    /// Bookkeeping when `run` returns: an idle CPU holds no translations in
    /// flight, so TLB shootdowns need not wait for it; and it waits in WFE no
    /// more (whatever ended that wait, its idle time is no part of it).
    pub(crate) fn leave(&mut self, exit: Exit) -> Exit {
        if matches!(exit, Exit::Idle { .. }) {
            self.machine.cpus[self.index]
                .run_state
                .store(smp::RUN_IDLE, Ordering::SeqCst);
            self.close_wfe_wait();
        }
        exit
    }

    /// The guest's WFE wait (if one is followed) ended when it last waited: count it so.
    fn close_wfe_wait(&mut self) {
        if let Some(w) = self.wfe_wait.take() {
            self.machine
                .waited(smp::WAIT_WFE, w.spins, w.yields, w.last_ns.saturating_sub(w.start_ns));
        }
    }

    /// Act on what other CPUs asked of this one: machine stops, power
    /// changes, TLB shootdowns. Returns an exit if `run` must return.
    pub(crate) fn check_shared(&mut self) -> Option<Exit> {
        let m = self.machine.clone();
        match m.stop.load(Ordering::SeqCst) {
            smp::STOP_NONE => {},
            smp::STOP_RESET => return Some(Exit::Stop(StopReason::Reset)),
            _ => return Some(Exit::Stop(StopReason::PowerOff)),
        }
        let me = &m.cpus[self.index];
        match me.power.load(Ordering::SeqCst) {
            smp::POWER_ON => {},
            smp::POWER_ON_PENDING => {
                let entry = me.entry.load(Ordering::SeqCst);
                let context = me.context.load(Ordering::SeqCst);
                self.reset_local();
                self.pc = entry;
                self.x[0] = context;
                self.jit_entry = true;
                me.power.store(smp::POWER_ON, Ordering::SeqCst);
            },
            _ => {
                // Off: wait to be kicked (by CPU_ON).
                return Some(Exit::Idle { wake_ns: None });
            },
        }
        self.apply_tlb_shootdowns();
        self.apply_code_invalidations();
        if me.preempt.swap(false, Ordering::SeqCst) {
            return Some(Exit::Budget);
        }
        None
    }

    /// Drop JIT code that another CPU's IC instructions invalidated.
    pub(crate) fn apply_code_invalidations(&mut self) {
        let m = self.machine.clone();
        let c = m.code_inval.lock();
        if c.gen == self.code_seen {
            return;
        }
        if c.gen - self.code_seen > smp::CODE_RING as u64 {
            self.jit.flush_all();
        } else {
            for n in self.code_seen..c.gen {
                match c.ring[n as usize % smp::CODE_RING] {
                    smp::CODE_ALL => self.jit.flush_all(),
                    page => self
                        .jit
                        .invalidate_page_by(page as usize, crate::jit::Inval::Remote),
                }
            }
        }
        self.code_seen = c.gen;
    }

    /// Flush the TLB if another CPU broadcast an invalidation since we last did.
    pub(crate) fn apply_tlb_shootdowns(&mut self) {
        if self.machine.ncpus == 1 {
            return;
        }
        let m = self.machine.clone();
        let seen = m.cpus[self.index].tlb_seen.load(Ordering::Relaxed);
        if m.tlb_gen.load(Ordering::SeqCst) == seen {
            return;
        }
        let ring = m.tlb_ring.lock();
        let gen = m.tlb_gen.load(Ordering::SeqCst);
        self.replay_tlb_ring(&ring, seen, gen);
        drop(ring);
        m.cpus[self.index].tlb_seen.store(gen, Ordering::SeqCst);
    }

    /// Make the invalidations broadcast from number `seen` up to `gen`: all of them if the ring
    /// no longer holds the first.
    fn replay_tlb_ring(&mut self, ring: &[u64; smp::TLB_RING], seen: u64, gen: u64) {
        if gen - seen > smp::TLB_RING as u64 {
            self.tlb_flush();
            return;
        }
        for n in seen..gen {
            match ring[n as usize % smp::TLB_RING] {
                smp::TLB_ALL => {
                    self.tlb_flush();
                    break;
                },
                page => self.tlb_flush_page(page),
            }
        }
    }

    /// A TLBI ... IS: invalidate here and on every other CPU. The other CPUs
    /// flush at their next instruction boundary; a later DSB waits for that.
    /// `page`: the VA page (TLBI by VA), or TLB_ALL.
    pub(crate) fn tlbi_broadcast(&mut self, page: u64) {
        if page == smp::TLB_ALL {
            self.tlb_flush();
        } else {
            self.tlb_flush_page(page);
        }
        if self.machine.ncpus == 1 {
            return;
        }
        let m = self.machine.clone();
        m.stats[0].fetch_add(1, Ordering::Relaxed);
        let gen = {
            let mut ring = m.tlb_ring.lock();
            let n = m.tlb_gen.load(Ordering::SeqCst);
            // Apply what other CPUs broadcast since we last looked, under the
            // lock, so recording ours as seen skips nothing.
            let seen = m.cpus[self.index].tlb_seen.load(Ordering::Relaxed);
            self.replay_tlb_ring(&ring, seen, n);
            ring[n as usize % smp::TLB_RING] = page;
            m.tlb_gen.store(n + 1, Ordering::SeqCst);
            n + 1
        };
        m.cpus[self.index].tlb_seen.store(gen, Ordering::SeqCst);
        self.tlb_sync_gen = gen;
        self.machine.poke_others(self.index);
    }

    /// What user mode (no guest kernel) needs of the TLBs of a machine of several CPUs: drop the
    /// translations of `pages` (each a VA >> 12), or `all` of them, here and on every other CPU,
    /// and wait until every CPU that runs guest code has (`tlbi_broadcast`, `tlb_sync`).
    pub fn tlb_shootdown(&mut self, pages: &[u64], all: bool) {
        if all {
            self.tlbi_broadcast(smp::TLB_ALL);
        } else {
            for &p in pages {
                self.tlbi_broadcast(p);
            }
        }
        self.tlb_sync();
    }

    /// Drops every translation here and has every other CPU drop all of its own when it next
    /// runs, without waiting: for when no CPU runs guest code (a CPU that wasn't run since the
    /// machine was made or restored counts as running, so `tlb_shootdown` would wait for it)
    pub fn tlb_flush_everywhere(&mut self) {
        self.tlbi_broadcast(smp::TLB_ALL);
        self.tlb_sync_gen = 0;
    }

    /// Whoever runs this CPU stopped running guest code on it (until its next `run`): a TLB
    /// shootdown doesn't wait for it, nor does user mode, which waits for a CPU to have left the
    /// guest before it frees what that CPU ran (`Machine::preempt`).
    pub fn left_guest(&self) {
        self.machine.cpus[self.index]
            .run_state
            .store(smp::RUN_IDLE, Ordering::SeqCst);
    }

    /// DSB after a broadcast TLBI: wait until every other running CPU applied it.
    pub(crate) fn tlb_sync(&mut self) {
        let gen = std::mem::take(&mut self.tlb_sync_gen);
        if gen == 0 {
            return;
        }
        let m = self.machine.clone();
        let mut spins = 0u64;
        let mut yields = 0u64;
        let mut wait = SpinWait::default();
        loop {
            // Apply other CPUs' shootdowns too, so two waiting CPUs can't deadlock.
            self.apply_tlb_shootdowns();
            let done = (0..m.ncpus).all(|i| {
                let c = &m.cpus[i];
                i == self.index
                    || c.run_state.load(Ordering::SeqCst) != smp::RUN_RUNNING
                    || c.power.load(Ordering::SeqCst) != smp::POWER_ON
                    || c.tlb_seen.load(Ordering::SeqCst) >= gen
            });
            if done || m.stop.load(Ordering::SeqCst) != smp::STOP_NONE {
                if spins > 0 {
                    let ns = wait.elapsed(&mut self.host);
                    m.waited(smp::WAIT_TLB, spins, yields, ns);
                }
                return;
            }
            // The CPUs we wait for may not have a host core right now.
            if spins == 0 {
                m.stats[1].fetch_add(1, Ordering::Relaxed);
                wait.start(&mut self.host);
            }
            spins += 1;
            let spin = if m.adaptive() {
                // Spin for SPIN_NS (64 polls when oversubscribed), then give the thread up now and then
                spins < 64 || !m.oversubscribed() && wait.within(&mut self.host, spins, smp::SPIN_NS)
            } else {
                spins < if m.oversubscribed() { 64 } else { 100_000 }
            };
            if spin {
                std::hint::spin_loop();
            } else {
                self.host.yield_now();
                yields += 1;
            }
        }
    }

    /// Execute exactly one instruction, taking any exception it raises.
    #[inline(always)]
    pub fn step(&mut self) -> Res<()> {
        self.step_page(self.pc, 1).0.map(|_| ())
    }

    /// `step` for the instruction at `pc` (which is `self.pc`) and then, for as long as they go on in
    /// the same decoded code page (see `predecode`), the instructions after it: at most `max` in all (and at
    /// least one). Returns what `step` leaves for the last of them, as the new pc also stored in `self.pc`
    /// unless the CPU stops or waits, and how many were run: all of them are counted in `insn_count`. It
    /// sets `jit_entry`, whether the last one went anywhere but to the next instruction.
    ///
    /// The ops of the page run in `run_ops` (see `interp`), which stores nothing but the registers the guest
    /// sees between two instructions: not the pc, not the count, and `attn` is not looked at, so a run is at
    /// most `PAGE_RUN` instructions, however many pages it goes through: a taken branch to a page that the
    /// fetch path holds and the cache has ops for goes on there (`enter_page`). It ends at the end of a page,
    /// at an instruction that is not decoded yet (`run` decodes it), at a taken branch to a page that is not
    /// held (which the next call fetches, translates and decodes, and raises what that raises), at one that
    /// `jit_step` has to count, and at an instruction it does not run itself, which `exec_slow` runs with `pc`
    /// and `next_pc` stored first. An instruction that stores into a page drops its decoded ops, which the
    /// next run decodes again.
    #[inline(never)]
    #[allow(unsafe_code)]
    fn step_page(&mut self, start: u64, max: u64) -> (Res<u64>, u64) {
        debug_assert_eq!(start, self.pc);
        let mut start = start;
        let idx = ((start & 0xfff) >> 2) as usize;
        // The ops of the page `start` is in, if it is the current one of the cache (`Cache::current`).
        let f = &self.fast[self.el as usize];
        let mut ops = if same_aligned_page(start, f.code_page) {
            self.jit.pre.current(f.code_base)
        } else {
            std::ptr::null_mut()
        };
        // SAFETY: `ops` is the current page's ops, which stay allocated (see `Cache::drop_page`), and `idx`
        // is an index in the page.
        if ops.is_null() || unsafe { (*ops.add(idx)).k } == crate::predecode::K::Miss {
            // Not decoded yet, dropped by a store, or not the page of the last fetch. A branch
            // to a tagged address lands here too (no tag of the fetch path holds one), and goes
            // on at the clean one (`clean_pc`; the offset in the page is the same).
            start = self.clean_pc(start);
            self.pc = start;
            match self.fetch_decoded_slow(start) {
                Ok(p) => ops = p,
                Err(x) => {
                    return self.end_step(Err(x), 1, start);
                },
            }
            if ops.is_null() {
                return self.step_undecoded(start);
            }
        }
        // SAFETY: `ops` is the ops of the current page of the cache, the one `start` is in, and `idx` is an
        // index in it.
        let (result, n, last) = unsafe { self.run_ops(ops, start & !0xfff, idx, max) };
        self.end_step(result, n, last)
    }

    /// The end of a run of `n` instructions, the last of them at `last`: `result` is where it goes on, or the
    /// event that ended it.
    #[inline(always)]
    fn end_step(&mut self, result: Res<u64>, n: u64, last: u64) -> (Res<u64>, u64) {
        self.insn_count = self.insn_count.wrapping_add(n);
        let result = match result {
            Ok(next) => {
                self.pc = next;
                Ok(next)
            },
            Err(ev) => self.step_event(last, ev),
        };
        self.jit_entry = self.pc != last.wrapping_add(4);
        (result, n)
    }

    /// The ops of the code page of `va`, for a run that goes on there: what `fetch_decoded_slow` finds when the
    /// fetch path holds the page (a tag of `code_tag`, which what changes the translation or the permissions
    /// clears, see `FastTlb::flush`) and the page has a slot, and then the same state: the page is the current
    /// one of the fetch path and of the cache. Null, and nothing changed, if it holds none, or no slot: the run
    /// ends, and `step_page` fetches, translates (and raises what the fetch raises) and decodes the page as ever.
    #[inline(always)]
    fn enter_page(&mut self, va: u64) -> *mut crate::predecode::Op {
        let el = self.el as usize;
        let f = &mut self.fast[el];
        let page = va >> 12;
        let i = page as usize & (CODE_ENTRIES - 1);
        if f.code_tag[i] != page {
            return std::ptr::null_mut();
        }
        let base = f.code_bases[i];
        let ops = self.jit.pre.enter(base);
        if !ops.is_null() {
            f.code_page = page;
            f.code_base = base;
        }
        ops
    }

    /// `step_page` for an instruction in a page that is not kept decoded (it ends past RAM, see `fetch_slow`):
    /// that instruction only.
    #[cold]
    #[inline(never)]
    fn step_undecoded(&mut self, pc: u64) -> (Res<u64>, u64) {
        let result = match self.fetch(pc) {
            Ok(insn) => {
                self.next_pc = pc.wrapping_add(4);
                self.exec_slow(crate::predecode::entry(insn))
                    .map(|()| self.next_pc)
            },
            Err(x) => Err(x),
        };
        self.end_step(result, 1, pc)
    }

    /// What `step` does with the event that ended the instruction at `pc`: take the exception, or say
    /// why the CPU stops or waits (see `step_page`).
    #[cold]
    #[inline(never)]
    fn step_event(&mut self, pc: u64, ev: Event) -> Res<u64> {
        match ev {
            Event::Sync {
                ec,
                iss,
                far,
                ret_next,
            } => {
                let ret = if ret_next { self.next_pc } else { pc };
                if ec == ec::UNKNOWN {
                    if let Ok(insn) = self.fetch(pc) {
                        self.last_undefined = Some((pc, insn));
                        if self.trap_undefined {
                            return Err(Event::Stop(StopReason::Undefined { pc, insn }));
                        }
                    }
                }
                self.sync_exception(ec, iss, far, ret)
                    .map_err(Event::Stop)?;
                Ok(self.pc)
            },
            Event::Wfi => {
                self.pc = self.next_pc;
                Err(Event::Wfi)
            },
            e => Err(e),
        }
    }

    #[inline(always)]
    fn fetch(&mut self, pc: u64) -> Res<u32> {
        let f = &self.fast[self.el as usize];
        if same_aligned_page(pc, f.code_page) {
            // The current code page lies in RAM (see `fetch_slow`).
            return Ok(self.ram_load(f.code_base + (pc & 0xffc), 4) as u32);
        }
        self.fetch_slow(pc)
    }

    /// The ops of the code page of the instruction at `pc`, decoded at least from there to the end of its
    /// block (see `predecode`), fetching and decoding them; null if the page is not one the fetch path keeps
    /// (it ends past RAM, see `fetch_slow`).
    #[inline(never)]
    #[allow(unsafe_code)]
    pub(crate) fn fetch_decoded_slow(&mut self, pc: u64) -> Res<*mut crate::predecode::Op> {
        self.fetch(pc)?;
        let f = &self.fast[self.el as usize];
        if pc >> 12 != f.code_page {
            return Ok(std::ptr::null_mut());
        }
        let base = f.code_base;
        let page = (base >> 12) as usize;
        let mut slot = self.jit.pre.slot(page);
        if slot == crate::predecode::NONE {
            slot = self.jit.pre.alloc(page);
            self.jit.code_page[page] |= 2;
            // Stores to the page, here or by a device, must drop what was decoded from it.
            self.machine.hold_code(page);
            for f in self.fast.iter_mut() {
                f.forget_write_page(base);
            }
        }
        self.jit.pre.set_current(base, slot);
        let ops = self.jit.pre.cur_ptr;
        let i = ((pc & 0xfff) >> 2) as usize;
        // SAFETY: `ops` is the ops of the page at `base`, which `set_current` just made the current one, and
        // `i` is an index in the page.
        unsafe {
            if (*ops.add(i)).k == crate::predecode::K::Miss {
                self.fill_ops(ops, i);
            }
        }
        Ok(ops)
    }

    #[inline(never)]
    pub(crate) fn fetch_slow(&mut self, pc: u64) -> Res<u32> {
        if pc & 3 != 0 {
            return Err(Event::Sync {
                ec: ec::PC_ALIGN,
                iss: 0,
                far: Some(pc),
                ret_next: false,
            });
        }
        let f = &mut self.fast[self.el as usize];
        let i = (pc >> 12) as usize & (CODE_ENTRIES - 1);
        if f.code_tag[i] == pc >> 12 {
            f.code_page = pc >> 12;
            f.code_base = f.code_bases[i];
            let a = f.code_base + (pc & 0xffc);
            return Ok(self.mem.load(a, 4) as u32);
        }
        let pa = self.translate(pc, crate::mmu::Access::Exec, false)?;
        let a = pa;
        if self.mem.holds(a, 4) {
            let page = pa & !0xfff;
            if self.mem.holds(page, 0x1000) {
                let f = &mut self.fast[self.el as usize];
                f.code_page = pc >> 12;
                f.code_base = page;
                f.code_tag[i] = pc >> 12;
                f.code_bases[i] = page;
            }
            Ok(self.mem.load(a, 4) as u32)
        } else {
            // Executing from MMIO is not supported: synchronous external abort.
            Err(Event::Sync {
                ec: if self.el == 0 { ec::IABT_LOW } else { ec::IABT_CUR },
                iss: 0x10,
                far: Some(pc),
                ret_next: false,
            })
        }
    }

    // --------------------------------------------------------------- memory

    /// Physical read. `None` = nothing there.
    pub fn phys_read(&mut self, pa: u64, size: u32) -> Option<u64> {
        if self.mem.holds(pa, size as u64) {
            return Some(self.mem.load(pa, size));
        }
        self.mmio_read(pa, size)
    }

    pub fn phys_write(&mut self, pa: u64, size: u32, value: u64) -> bool {
        if self.mem.holds(pa, size as u64) {
            self.mem.store(pa, size, value);
            return true;
        }
        self.mmio_write(pa, size, value)
    }

    fn mmio_read(&mut self, pa: u64, size: u32) -> Option<u64> {
        if (board::GICD_BASE..board::GICD_BASE + board::GICD_SIZE).contains(&pa) {
            return Some(self.machine.gic.lock().dist_read(
                self.index,
                pa - board::GICD_BASE,
                size,
            ));
        }
        if (board::GICC_BASE..board::GICC_BASE + board::GICC_SIZE).contains(&pa) {
            let (v, mask) = self
                .machine
                .gic
                .lock()
                .cpu_read(self.index, pa - board::GICC_BASE);
            self.kick(mask);
            self.set_irq_dirty();
            return Some(v);
        }
        if (board::RTC_BASE..board::RTC_BASE + board::RTC_SIZE).contains(&pa) {
            let now = self.host.wall_clock_secs();
            return Some(self.machine.rtc.lock().read(pa - board::RTC_BASE, now));
        }
        self.host.mmio_read(pa, size)
    }

    fn mmio_write(&mut self, pa: u64, size: u32, value: u64) -> bool {
        if (board::GICD_BASE..board::GICD_BASE + board::GICD_SIZE).contains(&pa) {
            let mask =
                self.machine
                    .gic
                    .lock()
                    .dist_write(self.index, pa - board::GICD_BASE, size, value);
            self.kick(mask);
            self.set_irq_dirty();
            return true;
        }
        if (board::GICC_BASE..board::GICC_BASE + board::GICC_SIZE).contains(&pa) {
            let mask = self
                .machine
                .gic
                .lock()
                .cpu_write(self.index, pa - board::GICC_BASE, value);
            self.kick(mask);
            self.set_irq_dirty();
            return true;
        }
        if (board::RTC_BASE..board::RTC_BASE + board::RTC_SIZE).contains(&pa) {
            let now = self.host.wall_clock_secs();
            let line = self
                .machine
                .rtc
                .lock()
                .write(pa - board::RTC_BASE, value, now);
            self.set_irq_line(board::SPI_RTC, line);
            return true;
        }
        let ok = self.host.mmio_write(pa, size, value);
        // Device writes may raise interrupts through the host.
        self.set_irq_dirty();
        ok
    }

    /// Load `size` bytes of RAM at `a`, which every caller has checked lies in RAM (a page the
    /// fast tables hold, with the access inside it, or a range compared with the RAM size).
    #[inline(always)]
    fn ram_load(&self, a: u64, size: u32) -> u64 {
        self.mem.load(a, size)
    }

    /// Store `size` bytes of RAM at `a`, which the caller has checked lies in RAM.
    #[inline(always)]
    fn ram_store(&mut self, a: u64, size: u32, value: u64) {
        self.mem.store(a, size, value)
    }

    /// `ram_load` for a fast read entry's page: `a` is the entry's base plus an offset with the
    /// access inside the page.
    ///
    /// # Safety
    ///
    /// `a + size` must not pass the end of the page of a fast read entry. `fill_read` only
    /// takes pages RAM `holds`, and RAM never changes, so the access is then in RAM.
    #[allow(unsafe_code)]
    #[inline(always)]
    unsafe fn ram_load_in_page(&self, a: u64, size: u32) -> u64 {
        // SAFETY: in RAM (the caller's promise).
        unsafe { self.mem.load_in_page(a, size) }
    }

    /// `ram_store` for a fast write entry's page, without `mark_written`.
    ///
    /// # Safety
    ///
    /// `a + size` must not pass the end of the page of a fast write entry, as for
    /// `ram_load_in_page`. `write_slow` marks RAM written when it fills a write entry, before any
    /// store can go through it.
    #[allow(unsafe_code)]
    #[inline(always)]
    unsafe fn ram_store_in_page(&mut self, a: u64, size: u32, value: u64) {
        // SAFETY: in RAM (the caller's promise), and marked written when the entry was filled.
        unsafe { self.mem.store_in_page(a, size, value) }
    }

    /// WFE with several CPUs: wait until something may have changed what the
    /// guest waits for (the location it load-exclusived was written, an
    /// interrupt or other request, SEV), polling briefly. Returning early is
    /// always allowed; the guest re-checks and waits again.
    ///
    /// A guest waits with WFE in a loop, so one wait is many WFEs: it is followed in `wfe_wait`
    /// from the first WFE that found nothing changed to the one that did. With the adaptive policy
    /// a wait that has spun for SPIN_NS gives up the host thread at each WFE, so the CPU it waits
    /// for (holding a lock, say) can run if it shares the host core.
    pub(crate) fn wfe(&mut self) {
        if std::mem::take(&mut self.event_register) {
            self.end_wfe_wait();
            return;
        }
        let m = self.machine.clone();
        let sev = m.sev.load(Ordering::Relaxed);
        let watch = self
            .excl()
            .filter(|&pa| self.mem.holds(pa, self.excl_size as u64));
        let oversubscribed = m.oversubscribed();
        let spins = if oversubscribed { 32 } else { 4000 };
        for _ in 0..spins {
            if self.attn().load(Ordering::Relaxed) != 0 || m.sev.load(Ordering::Relaxed) != sev {
                self.end_wfe_wait();
                return;
            }
            if let Some(pa) = watch {
                if self.ram_load(pa, self.excl_size) != self.excl_value {
                    self.end_wfe_wait();
                    return;
                }
            }
            std::hint::spin_loop();
        }
        // Nothing changed: the wait goes on, or one begins (the guest did other work since the last)
        let now = self.host.now_ns();
        let insn = self.insn_count;
        if self
            .wfe_wait
            .is_some_and(|w| insn.wrapping_sub(w.last_insn) > WFE_GAP_INSNS)
        {
            self.close_wfe_wait();
        }
        let w = self.wfe_wait.get_or_insert(WfeWait {
            start_ns: now,
            ..Default::default()
        });
        w.last_ns = now;
        w.last_insn = insn;
        w.spins += spins;
        let give_up = if m.adaptive() {
            oversubscribed || now.saturating_sub(w.start_ns) >= smp::SPIN_NS
        } else {
            oversubscribed
        };
        if give_up {
            w.yields += 1;
            self.host.yield_now();
        }
    }

    /// The guest's WFE wait (if one is followed) is over: count it.
    fn end_wfe_wait(&mut self) {
        if let Some(w) = self.wfe_wait.take() {
            let ns = self.host.now_ns().saturating_sub(w.start_ns);
            self.machine.waited(smp::WAIT_WFE, w.spins, w.yields, ns);
        }
    }

    /// SEV: set the event register on every CPU.
    pub(crate) fn sev(&mut self) {
        self.event_register = true;
        self.machine.sev.fetch_add(1, Ordering::SeqCst);
    }

    /// Atomic compare-and-swap of guest RAM at an aligned physical address
    /// (STXR with several CPUs). None if `pa` is not RAM or not aligned.
    pub(crate) fn ram_cmpxchg(&self, pa: u64, size: u32, expected: u64, new: u64) -> Option<bool> {
        self.mem.cmpxchg(pa, size, expected, new)
    }

    /// The machine, for a narrow atomic to take `pair_lock` of: only where a 16-byte one needs it.
    #[inline]
    pub(crate) fn pair_locked(&self) -> Option<Arc<Machine>> {
        (!crate::ram::has_cas128()).then(|| self.machine.clone())
    }

    /// The 16-byte compare-and-swap of RAM at the aligned physical address `pa` (CASP and STXP with
    /// several CPUs): what was there, `new` stored if that is `expected`.
    pub(crate) fn ram_cmpxchg_pair(&mut self, pa: u64, expected: u128, new: u128) -> u128 {
        let old = match self.mem.cmpxchg128(pa, expected, new) {
            Some(old) => old,
            None => {
                let m = self.machine.clone();
                let _guard = m.pair_lock(pa).lock();
                let old = self.ram_load_atomic(pa, 8) as u128
                    | (self.ram_load_atomic(pa + 8, 8) as u128) << 64;
                if old == expected {
                    self.mem.store(pa, 8, new as u64);
                    self.mem.store(pa + 8, 8, (new >> 64) as u64);
                }
                old
            },
        };
        if old == expected {
            self.code_written(pa, 16);
            self.clear_excl_at(pa);
        }
        old
    }

    /// Atomic load of guest RAM at an aligned physical address that lies in RAM.
    fn ram_load_atomic(&self, pa: u64, size: u32) -> u64 {
        self.mem.load_atomic(pa, size).unwrap_or(0)
    }

    /// An atomic read-modify-write of `size` bytes at `va` (the LSE instructions): `f` maps the
    /// old value to the new one, or to None to leave memory as it is (a CAS whose compare fails).
    /// Returns the old value. Unaligned addresses take an alignment fault; the access needs
    /// write permission even if nothing is written.
    pub(crate) fn atomic_rmw(
        &mut self,
        va: u64,
        size: u32,
        f: impl Fn(u64) -> Option<u64>,
    ) -> Res<u64> {
        if !va.is_multiple_of(size as u64) {
            return Err(self.alignment_fault(va));
        }
        let pa = self.translate(va, crate::mmu::Access::Write, false)?;
        if self.machine.ncpus > 1 && self.mem.holds(pa, size as u64) {
            // Several CPUs: compare-and-swap until no other CPU got in between.
            let locked = self.pair_locked();
            let _guard = locked.as_ref().map(|m| m.pair_lock(pa).lock());
            let mut old = self.ram_load_atomic(pa, size);
            loop {
                let Some(new) = f(old) else {
                    return Ok(old);
                };
                if self.ram_cmpxchg(pa, size, old, new) == Some(true) {
                    break;
                }
                old = self.ram_load_atomic(pa, size);
            }
            self.code_written(pa, size);
            self.clear_excl_at(pa);
            return Ok(old);
        }
        // One CPU, or not RAM: an ordinary read and write.
        let old = self.read(va, size, false)?;
        if let Some(new) = f(old) {
            self.write(va, size, new, false)?;
        }
        Ok(old)
    }

    /// The Data Abort for an unaligned atomic access (a write, as a read-modify-write is).
    pub(crate) fn alignment_fault(&self, va: u64) -> Event {
        self.alignment_fault_as(va, true)
    }

    /// The Data Abort for an unaligned access that must be aligned (exclusives, acquire and
    /// release): DFSC 0x21, and WnR for a write.
    pub(crate) fn alignment_fault_as(&self, va: u64, write: bool) -> Event {
        self.data_abort(va, 0x21, write)
    }

    /// The Data Abort for an access to `va` from this EL: `dfsc` says why, WnR that it was a write.
    pub(crate) fn data_abort(&self, va: u64, dfsc: u32, write: bool) -> Event {
        Event::Sync {
            ec: if self.el == 0 { ec::DABT_LOW } else { ec::DABT_CUR },
            iss: dfsc | (write as u32) << 6,
            far: Some(va),
            ret_next: false,
        }
    }

    /// Virtual read of `size` bytes with the current (or EL0, if `unpriv`) permissions.
    #[inline(always)]
    pub fn read(&mut self, va: u64, size: u32, unpriv: bool) -> Res<u64> {
        if !unpriv {
            if let Some(v) = self.read_hit(va, size) {
                return Ok(v);
            }
        }
        self.read_slow(va, size, unpriv)
    }

    /// Where in RAM the `len` bytes at `va` are, if they are in one page and the fast tables hold it for reads.
    #[inline(always)]
    fn read_hit_at(&self, va: u64, len: u64) -> Option<u64> {
        let off = va & 0xfff;
        if off + len <= 0x1000 {
            let f = &self.fast[self.el as usize];
            let i = f.index(va >> 12);
            if f.pages[i].read_tag == page_tag(va >> 12) {
                return Some(crate::ram::fast_page(f.pages[i].read_base) + off);
            }
        }
        None
    }

    /// `read` if the fast tables serve it (not unprivileged, in one page, the page in them): the value. Else
    /// None, and nothing is done.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub(crate) fn read_hit(&self, va: u64, size: u32) -> Option<u64> {
        let a = self.read_hit_at(va, size as u64)?;
        // SAFETY: a read hit of `size` bytes.
        Some(unsafe { self.ram_load_in_page(a, size) })
    }

    /// Two reads of `size` bytes, at `va` and right after it, if the fast tables serve both with one page.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub(crate) fn read_pair_hit(&self, va: u64, size: u32) -> Option<(u64, u64)> {
        let a = self.read_hit_at(va, 2 * size as u64)?;
        // SAFETY: a read hit of `2 * size` bytes.
        Some(unsafe {
            (
                self.ram_load_in_page(a, size),
                self.ram_load_in_page(a + size as u64, size),
            )
        })
    }

    #[inline(never)]
    fn read_slow(&mut self, va: u64, size: u32, unpriv: bool) -> Res<u64> {
        if (va & 0xfff) + size as u64 <= 0x1000 {
            let pa = self.translate(va, crate::mmu::Access::Read, unpriv)?;
            let page = pa & !0xfff;
            if !unpriv && self.mem.holds(page, 0x1000) {
                self.fast[self.el as usize].fill_read(va >> 12, page);
            }
            return self
                .phys_read(pa, size)
                .ok_or_else(|| self.external_abort(va, false));
        }
        // Crosses a page boundary: go byte by byte.
        let mut v = 0u64;
        for i in 0..size as u64 {
            let b = self.read(va.wrapping_add(i), 1, unpriv)?;
            v |= b << (8 * i);
        }
        Ok(v)
    }

    #[inline(always)]
    pub fn write(&mut self, va: u64, size: u32, value: u64, unpriv: bool) -> Res<()> {
        if !unpriv && self.write_hit(va, size, value) {
            return Ok(());
        }
        self.write_slow(va, size, value, unpriv)
    }

    /// Where in RAM the `len` bytes at `va` are, if they are in one page, the fast tables hold it for writes and
    /// no exclusive monitor is armed.
    #[inline(always)]
    fn write_hit_at(&self, va: u64, len: u64) -> Option<u64> {
        let off = va & 0xfff;
        if off + len <= 0x1000 && self.excl_armed == 0 {
            let f = &self.fast[self.el as usize];
            let i = f.index(va >> 12);
            if f.pages[i].write_tag == page_tag(va >> 12) {
                return Some(crate::ram::fast_page(f.pages[i].write_base) + off);
            }
        }
        None
    }

    /// `write` if the fast tables serve it (not unprivileged, in one page, the page in them, no exclusive monitor
    /// armed): true once it is done. Else false, and nothing is done.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub(crate) fn write_hit(&mut self, va: u64, size: u32, value: u64) -> bool {
        let Some(a) = self.write_hit_at(va, size as u64) else {
            return false;
        };
        // SAFETY: a write hit of `size` bytes.
        unsafe { self.ram_store_in_page(a, size, value) };
        true
    }

    /// Two writes of `size` bytes, at `va` and right after it, if the fast tables serve both with one page: true
    /// once they are done. Else false, and nothing is done.
    #[allow(unsafe_code)]
    #[inline(always)]
    pub(crate) fn write_pair_hit(&mut self, va: u64, size: u32, first: u64, second: u64) -> bool {
        let Some(a) = self.write_hit_at(va, 2 * size as u64) else {
            return false;
        };
        // SAFETY: a write hit of `2 * size` bytes.
        unsafe {
            self.ram_store_in_page(a, size, first);
            self.ram_store_in_page(a + size as u64, size, second);
        }
        true
    }

    #[inline(never)]
    fn write_slow(&mut self, va: u64, size: u32, value: u64, unpriv: bool) -> Res<()> {
        if (va & 0xfff) + size as u64 <= 0x1000 {
            let pa = self.translate(va, crate::mmu::Access::Write, unpriv)?;
            let page = pa & !0xfff;
            let has_code = self.jit.code_page.get((page >> 12) as usize).is_some_and(|&b| b != 0);
            if has_code {
                self.code_written(pa, size);
            } else if !unpriv && self.mem.holds(page, 0x1000) {
                // Stores through the entry skip `mark_written` (`ram_store_in_page`): mark it
                // here, before the first one. RAM never becomes fresh again.
                self.mem.mark_written();
                self.fast[self.el as usize].fill_write(va >> 12, page);
            }
            self.clear_excl_at(pa);
            return if self.phys_write(pa, size, value) {
                Ok(())
            } else {
                Err(self.external_abort(va, true))
            };
        }
        // Translate every byte first so a fault leaves memory untouched.
        for i in 0..size as u64 {
            self.translate(va.wrapping_add(i), crate::mmu::Access::Write, unpriv)?;
        }
        for i in 0..size as u64 {
            self.write(va.wrapping_add(i), 1, (value >> (8 * i)) & 0xff, unpriv)?;
        }
        Ok(())
    }

    fn external_abort(&self, va: u64, write: bool) -> Event {
        self.data_abort(va, 0x10, write)
    }

    // ------------------------------------------------------------------ PSCI

    /// Handle an HVC/SMC as a PSCI firmware call, like QEMU's virt board does.
    pub(crate) fn psci_call(&mut self) -> Res<()> {
        const NOT_SUPPORTED: u64 = (-1i64) as u64;
        const INVALID_PARAMETERS: u64 = (-2i64) as u64;
        const ALREADY_ON: u64 = (-4i64) as u64;
        const ON_PENDING: u64 = (-5i64) as u64;
        let m = self.machine.clone();
        let fid = self.x[0] as u32;
        // MPIDR -> CPU number (Aff0; higher affinity levels must be zero)
        let target = |mpidr: u64| -> Option<usize> {
            let aff = mpidr & 0xff_00ff_ffff;
            (aff < m.ncpus as u64).then_some(aff as usize)
        };
        let ret = match fid {
            0x8400_0000 => 0x0001_0000, // PSCI_VERSION: 1.0
            0x8400_0002 => {
                // CPU_OFF
                if m.ncpus == 1 {
                    return Err(Event::Stop(StopReason::PowerOff));
                }
                m.cpus[self.index]
                    .power
                    .store(smp::POWER_OFF, Ordering::SeqCst);
                self.set_irq_dirty();
                return Err(Event::Wfi);
            },
            0x8400_0003 | 0xC400_0003 => {
                // CPU_ON(target, entry, context)
                match target(self.x[1]) {
                    None => INVALID_PARAMETERS,
                    Some(t) => {
                        let c = &m.cpus[t];
                        c.entry.store(self.x[2], Ordering::SeqCst);
                        c.context.store(self.x[3], Ordering::SeqCst);
                        match c.power.compare_exchange(
                            smp::POWER_OFF,
                            smp::POWER_ON_PENDING,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(_) => {
                                m.kick(t);
                                0
                            },
                            Err(smp::POWER_ON_PENDING) => ON_PENDING,
                            Err(_) => ALREADY_ON,
                        }
                    },
                }
            },
            0x8400_0004 | 0xC400_0004 => {
                // AFFINITY_INFO(target, level)
                match target(self.x[1]) {
                    Some(t) if self.x[2] == 0 => m.cpus[t].power.load(Ordering::SeqCst) as u64,
                    _ => INVALID_PARAMETERS,
                }
            },
            0x8400_0006 => 2, // MIGRATE_INFO_TYPE: not required
            0x8400_0008 => {
                m.request_stop(smp::STOP_POWER_OFF);
                return Err(Event::Stop(StopReason::PowerOff));
            },
            0x8400_0009 => {
                m.request_stop(smp::STOP_RESET);
                return Err(Event::Stop(StopReason::Reset));
            },
            0x8400_000A => match self.x[1] as u32 {
                0x8400_0000 | 0x8400_0002 | 0x8400_0003 | 0xC400_0003 | 0x8400_0004
                | 0xC400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000A => 0,
                _ => NOT_SUPPORTED,
            },
            _ => NOT_SUPPORTED,
        };
        self.x[0] = ret;
        Ok(())
    }
}

#[cfg(test)]
mod fast_tlb_tests {
    use super::*;

    /// Fill `pages` (read and write) at `base`; every slot must hold its entry.
    fn fill(f: &mut FastTlb, pages: impl Iterator<Item = u64>, base: u64) -> Vec<u64> {
        let pages: Vec<u64> = pages.collect();
        for &p in &pages {
            f.fill_read(p, base);
            f.fill_write(p, base);
        }
        pages
    }

    fn empty(f: &FastTlb) -> bool {
        f.pages.iter().enumerate().all(|(i, p)| p.read_tag == no_page(i) && p.write_tag == no_page(i))
    }

    /// A flush leaves no entry whether the fills were few (the exact list), many and clustered,
    /// or spread over every chunk, and the next flush starts the bookkeeping afresh.
    #[test]
    fn a_flush_clears_every_filled_slot() {
        let mut f = FastTlb::new();
        let few = (0x4_0000u64..).step_by(7).take(FILLED_MAX);
        let cluster = 0x8_0000u64..0x8_0000 + 3 * CHUNK as u64;
        let spread = (0u64..).map(|k| 0x10_0000 + k * 977).take(FAST_ENTRIES);
        for pages in [few.collect::<Vec<_>>(), cluster.collect(), spread.collect()] {
            fill(&mut f, pages.into_iter(), 0x1000);
            assert!(!empty(&f));
            f.flush();
            assert!(empty(&f));
        }
    }

    /// What an empty slot holds is no page that is looked for there, with a table of either size.
    #[test]
    fn an_empty_slot_has_no_page_of_its_own_or_the_next() {
        for size in [SMALL_FAST_ENTRIES, 2 * SMALL_FAST_ENTRIES] {
            for i in 0..size {
                let slot = another_slot(i) as usize & (size - 1);
                assert!(slot != i && slot != (i + 1) & (size - 1), "slot {i} of {size}");
            }
        }
    }

    /// A page written has its entries dropped, by the filter and without; one that wasn't keeps the others', and is
    /// found again when it was written after a flush.
    #[test]
    fn a_written_page_is_forgotten_with_the_filter_and_without() {
        for filter in [true, false] {
            let mut f = FastTlb::new();
            f.set_write_filter(filter);
            let written = |f: &FastTlb, page: u64| f.pages[f.index(page)].write_tag == page_tag(page);
            // 0x40_1000 and the page 4096 pages on have the same bit
            let (a, b, c) = (0x4000_1000, 0x4100_1000, 0x4000_2000);
            for round in 0..2 {
                f.fill_write(5, a);
                f.fill_write(6, a);
                f.fill_write(7, c);
                f.forget_write_page(b);
                assert!(written(&f, 5) && written(&f, 6) && written(&f, 7), "{filter} {round}");
                f.forget_write_page(a);
                assert!(!written(&f, 5) && !written(&f, 6) && written(&f, 7), "{filter} {round}");
                f.flush();
                assert!(!written(&f, 7));
            }
        }
    }

    /// A table made smaller or larger has nothing left of before, and its slots are within its size.
    #[test]
    fn a_table_of_another_size_starts_empty() {
        let mut f = FastTlb::new();
        for on in [false, true] {
            fill(&mut f, 0x4_0000u64..0x4_0000 + FAST_ENTRIES as u64, 0x1000);
            f.set_large(on);
            assert!(empty(&f));
            assert_eq!(f.index(u64::MAX >> 12), f.mask());
            assert!(f.mask() < FAST_ENTRIES);
        }
    }

    /// forget_write_page drops only the write entries of that physical page, past the exact list.
    #[test]
    fn forget_write_page_finds_entries_past_the_list() {
        let mut f = FastTlb::new();
        let a = fill(&mut f, 0x2_0000u64..0x2_0000 + 2 * FILLED_MAX as u64, 0x5000);
        let b = fill(&mut f, 0x9_0800u64..0x9_0808, 0x6000); // slots apart from a's
        f.forget_write_page(0x5000);
        let slot = |p: u64| f.index(p);
        assert!(a.iter().all(|&p| f.pages[slot(p)].write_tag == no_page(slot(p)) && f.pages[slot(p)].read_tag == page_tag(p)));
        assert!(b.iter().all(|&p| f.pages[slot(p)].write_tag == page_tag(p)));
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// A host whose clock moves `step` ns each time it is read, and further when the CPU gives up
    /// its thread; it counts those.
    struct Clock {
        now: Arc<AtomicU64>,
        step: u64,
        yields: Arc<AtomicU64>,
    }

    impl Host for Clock {
        fn mmio_read(&mut self, _: u64, _: u32) -> Option<u64> {
            None
        }
        fn mmio_write(&mut self, _: u64, _: u32, _: u64) -> bool {
            false
        }
        fn now_ns(&mut self) -> u64 {
            self.now.fetch_add(self.step, Ordering::Relaxed) + self.step
        }
        fn wall_clock_secs(&mut self) -> u64 {
            0
        }
        fn yield_now(&mut self) {
            self.yields.fetch_add(1, Ordering::Relaxed);
            self.now.fetch_add(20_000, Ordering::Relaxed);
        }
    }

    /// CPU 0 of a two-CPU machine on a host with `cores` cores, under `policy`, with nothing
    /// asking for its attention (so WFE waits).
    fn cpu0(cores: u32, policy: u32, step: u64) -> (Cpu<Clock>, Arc<Machine>, Arc<AtomicU64>) {
        let m = Arc::new(Machine::new(1 << 20, 2));
        m.host_cores.store(cores, Ordering::Relaxed);
        m.policy.store(policy, Ordering::Relaxed);
        let yields = Arc::new(AtomicU64::new(0));
        let host = Clock {
            now: Arc::new(AtomicU64::new(1_000_000)),
            step,
            yields: yields.clone(),
        };
        let cpu = Cpu::new_smp(m.clone(), 0, host);
        m.cpus[0].attn.store(0, Ordering::Relaxed);
        (cpu, m, yields)
    }

    /// A WFE wait that goes on: the adaptive policy gives up the host thread once it has spun for
    /// SPIN_NS, even with cores to spare, and an interrupt ends the wait, which is counted once.
    #[test]
    fn a_long_wfe_wait_gives_up_the_thread_and_is_counted_once() {
        let (mut cpu, m, yields) = cpu0(8, smp::POLICY_ADAPTIVE, 10_000);
        for _ in 0..20 {
            cpu.wfe();
        }
        // 10 µs a WFE: the first few spin, the rest give up the thread
        let given = yields.load(Ordering::Relaxed);
        assert!((10..20).contains(&given), "{given} yields");
        assert_eq!(m.waits[smp::WAIT_WFE].waits.load(Ordering::Relaxed), 0, "still waiting");
        // An interrupt (a kick) ends it
        m.cpus[0].attn.store(1, Ordering::SeqCst);
        cpu.wfe();
        let w = &m.waits[smp::WAIT_WFE];
        assert_eq!(w.waits.load(Ordering::Relaxed), 1);
        assert_eq!(w.yields.load(Ordering::Relaxed), given);
        assert_eq!(w.spins.load(Ordering::Relaxed), 20 * 4000);
        assert!(w.ns.load(Ordering::Relaxed) >= smp::SPIN_NS);
    }

    /// The spin-count policy (armless 0.12) never gives up the thread while the host has cores
    /// to spare, and does at each WFE when it hasn't.
    #[test]
    fn the_spin_count_policy_yields_only_when_oversubscribed() {
        let (mut cpu, _, yields) = cpu0(8, smp::POLICY_SPIN_COUNT, 10_000);
        for _ in 0..20 {
            cpu.wfe();
        }
        assert_eq!(yields.load(Ordering::Relaxed), 0);
        let (mut cpu, _, yields) = cpu0(2, smp::POLICY_SPIN_COUNT, 10_000);
        for _ in 0..20 {
            cpu.wfe();
        }
        assert_eq!(yields.load(Ordering::Relaxed), 20);
    }

    /// Work between two WFEs that found nothing changed ends one wait and begins another.
    #[test]
    fn work_between_wfes_begins_another_wait() {
        let (mut cpu, m, _) = cpu0(8, smp::POLICY_ADAPTIVE, 1_000);
        cpu.wfe();
        cpu.wfe();
        cpu.insn_count += WFE_GAP_INSNS + 1;
        cpu.wfe();
        assert_eq!(m.waits[smp::WAIT_WFE].waits.load(Ordering::Relaxed), 1);
        cpu.event_register = true;
        cpu.wfe();
        assert_eq!(m.waits[smp::WAIT_WFE].waits.load(Ordering::Relaxed), 2);
        assert!(cpu.wfe_wait.is_none());
    }

    /// A CPU that goes idle waits in WFE no more: its idle time is no part of the wait, and its
    /// next WFE begins another (so a long sleep doesn't look like a slow wait).
    #[test]
    fn going_idle_ends_a_wfe_wait_without_its_idle_time() {
        let (mut cpu, m, _) = cpu0(8, smp::POLICY_ADAPTIVE, 1_000);
        cpu.wfe();
        cpu.wfe();
        cpu.leave(Exit::Idle { wake_ns: None });
        let w = &m.waits[smp::WAIT_WFE];
        assert_eq!(w.waits.load(Ordering::Relaxed), 1);
        assert_eq!(w.ns.load(Ordering::Relaxed), 1_000, "from the first WFE to the second");
        // Asleep for a second, then the next wait
        cpu.host.now.fetch_add(1_000_000_000, Ordering::Relaxed);
        cpu.wfe();
        cpu.event_register = true;
        cpu.wfe();
        assert_eq!(w.waits.load(Ordering::Relaxed), 2);
        assert!(w.max_ns.load(Ordering::Relaxed) < smp::SLOW_WAIT_NS);
        assert_eq!(m.slow_waits.load(Ordering::Relaxed), 0);
    }

    /// A DSB waiting for another CPU to apply a broadcast TLBI is counted, and gives up the thread
    /// after SPIN_NS; one that lasts SLOW_WAIT_NS or more is noted as slow.
    #[test]
    fn a_tlb_wait_is_counted_and_a_slow_one_noted() {
        let (mut cpu, m, yields) = cpu0(8, smp::POLICY_ADAPTIVE, 1_000);
        m.cpus[1].power.store(smp::POWER_ON, Ordering::SeqCst);
        m.cpus[1].run_state.store(smp::RUN_RUNNING, Ordering::SeqCst);
        cpu.tlbi_broadcast(0x1234);
        let gen = cpu.tlb_sync_gen;
        // CPU 1 applies it a while later
        let other = m.clone();
        let applier = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            other.cpus[1].tlb_seen.store(gen, Ordering::SeqCst);
        });
        cpu.tlb_sync();
        applier.join().unwrap();
        let w = &m.waits[smp::WAIT_TLB];
        assert_eq!(w.waits.load(Ordering::Relaxed), 1);
        assert!(yields.load(Ordering::Relaxed) > 0);
        assert_eq!(w.yields.load(Ordering::Relaxed), yields.load(Ordering::Relaxed));
        // Each yield moves this clock 20 µs: a 5 ms wait is a slow one
        assert!(w.ns.load(Ordering::Relaxed) >= smp::SLOW_WAIT_NS, "{} ns", w.ns.load(Ordering::Relaxed));
        assert_eq!(m.slow_waits.load(Ordering::Relaxed), 1);
    }
}
