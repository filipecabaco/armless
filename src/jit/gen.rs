//! Translate the hot entry points of one physical code page into a wasm
//! function.
//!
//! Each entry point gets the basic block starting there. The function takes
//! the virtual PC of an entry, dispatches to it with a `br_table` and runs
//! blocks until control leaves the compiled entries of the page: a branch to
//! an entry further on goes straight there, one back loops to the dispatch as
//! long as the instruction budget (`Layout::limit`) lasts and no interrupt
//! state changed (`irq_dirty`). Under the same conditions, a branch to
//! another page's code is a tail call to its function, if the jump cache
//! (`Layout::jc`) has it. It returns a status:
//!   0 = done, cpu.pc holds the next PC
//!   1 = an interpreted instruction redirected control (cpu.pc holds it)
//!   2 = an exception or stop is pending (cpu.pc = the faulting instruction)
//!   3 = WFI executed (cpu.pc = the next instruction)
//!
//! Guest registers live in the CPU struct in linear memory, where every write
//! goes at once (a local may have a copy, `Options::regs`). The flags, which
//! most code sets far more often than it reads, are noted in locals if nothing
//! reads them, and written where control leaves (`Flags`). So state is precise
//! wherever anything outside the function can see it.
//! Instructions without a translation call back into the interpreter.

mod fp;
mod mem;
mod simd;
mod vector;

use super::wasm::{Code, FuncType, Import, BLOCK_TYPE, EMPTY, I32, I64};
use crate::bits::{bit, decode_bit_masks, field, sext};
use crate::sysreg::sr;

/// Addresses the generated code uses: linear-memory addresses (wasm32 pointers) in the browser,
/// host addresses natively.
#[derive(Clone, Copy, Debug, Default)]
pub struct Layout {
    pub x: u64,
    /// The stack pointer selected by this block's EL and SPSel.
    pub sp: u64,
    pub pc: u64,
    pub n: u64,
    pub z: u64,
    pub c: u64,
    pub v: u64,
    pub insn_count: u64,
    pub pending: u64,
    /// Non-zero while the exclusive monitor is armed: stores must go
    /// through the helper so they clear it.
    pub excl_armed: u64,
    /// u64: blocks stop chaining once insn_count reaches this.
    pub limit: u64,
    /// u64: physical address watched by the exclusive monitor.
    pub excl_addr: u64,
    /// u64: what the load-exclusive saw there.
    pub excl_value: u64,
    /// System registers translated inline (u64 each; DAIF is u32).
    pub tpidr_el0: u64,
    pub tpidr_el1: u64,
    pub tpidrro_el0: u64,
    pub sp_el0: u64,
    pub daif: u64,
    /// The SIMD&FP registers (32 x u128) and CPACR_EL1 (u64, FPEN gates them).
    pub vreg: u64,
    pub cpacr: u64,
    /// FPCR and FPSR (u64 each).
    pub fpcr: u64,
    pub fpsr: u64,
    /// Values (not addresses): the exception level and SPSel of this code.
    pub el: u64,
    pub spsel: u64,
    /// Non-zero with several CPUs: exclusives and DSB stay interpreted.
    pub smp: u64,
    /// Value: non-zero when a spin loop's YIELDs are counted (`Cpu::yield_idles`), in the interpreter.
    pub yields: u64,
    /// Byte: non-zero when interrupt state must be re-examined.
    pub irq_dirty: u64,
    /// Guest RAM base.
    pub mem: u64,
    /// The fast TLB of this block's EL, for loads and for stores.
    pub read: FastTable,
    pub write: FastTable,
    /// Value: non-zero when RAM goes on above 4 GiB, whose pages' fast entries hold their bank
    /// (`ram::fast_base`) and are served by the helpers, not inline.
    pub banks: u64,
    /// The jump cache of this EL and SPSel (`Jit::jc`): where code leaves its module for a PC that has
    /// one, it goes there by a tail call. 0: every exit returns to the run loop.
    pub jc: u64,
    /// Its entries, a power of two.
    pub jc_entries: usize,
    /// Value: the slots of the fast TLB in use, less one (`FastTlb::mask`).
    pub fast_mask: usize,
}

/// Where the fast TLB's first entry has what a load, or a store, needs of it (`cpu::FastPage`).
#[derive(Clone, Copy, Debug, Default)]
pub struct FastTable {
    /// u64: the page's tag (`cpu::page_tag`).
    pub tag: u64,
    /// u32: its offset in RAM.
    pub base: u64,
    /// u32: what added to a guest address in it gives the linear-memory address.
    pub add: u64,
}

/// The entry for `pc` of a jump cache of `entries` (a power of two): 16 bytes each, the PC (u64::MAX:
/// none) and the function that has it (the table index in the browser, the address natively). `translate_page_code` emits the same sum.
#[inline(always)]
pub fn jc_index(pc: u64, entries: usize) -> usize {
    (((pc >> 2) ^ (pc >> 13)) as usize) & (entries - 1)
}

// What a block returns, and what the interpreter helper returns to it (a non-zero one ends the
// block with that status)
/// Ran to its end, or to the next block's PC.
pub const STATUS_DONE: i32 = 0;
/// The helper changed the control flow or state the block depends on: continue at `cpu.pc`.
pub const STATUS_REDIRECT: i32 = 1;
/// An exception is pending (`jit_pending`), at `cpu.pc`.
pub const STATUS_PENDING: i32 = 2;
/// WFI: wait for an interrupt.
pub const STATUS_WFI: i32 = 3;

// Imported helpers (function indices).
const H_READ: u32 = 0;
const H_WRITE: u32 = 1;
const H_INTERP: u32 = 2;
const H_FP3: u32 = 3;
const H_FLAGS: u32 = 4;
const H_CRYPTO: u32 = 5;

pub fn imports() -> Vec<Import> {
    vec![
        Import {
            name: "armless_jit_read",
            ty: FuncType {
                params: vec![I64, I32],
                results: vec![I64],
            },
        },
        Import {
            name: "armless_jit_write",
            ty: FuncType {
                params: vec![I64, I32, I64],
                results: vec![],
            },
        },
        Import {
            name: "armless_jit_interp",
            ty: FuncType {
                params: vec![I32, I64],
                results: vec![I32],
            },
        },
        Import {
            name: "armless_jit_fp3",
            ty: FuncType {
                params: vec![I32, I64, I64, I64],
                results: vec![I64],
            },
        },
        Import {
            name: "armless_jit_flags",
            ty: FuncType {
                params: vec![I32, I64, I64, I64],
                results: vec![],
            },
        },
        Import {
            name: "armless_jit_crypto",
            ty: FuncType {
                params: vec![I32],
                results: vec![],
            },
        },
    ]
}

// Locals: 0 = pc (param); 1..=8 i64 temps; 9..=12 i32 temps.
const L_PC: u32 = 0;
const T0: u32 = 1;
const T1: u32 = 2;
const T2: u32 = 3;
const T3: u32 = 4;
const T4: u32 = 5;
const VA: u32 = 6;
const PAGE: u32 = 7;
const DATA: u32 = 8;
const IDX: u32 = 9;
const ST: u32 = 10;

/// i32: 0 while the flags in memory are the program's; else how to work them out (`Fused::code`)
/// from the operands and the result of what set them last, in the i64s that follow.
const FK: u32 = 13;
const F0: u32 = 14;
const F1: u32 = 15;
const F2: u32 = 16;
/// Instructions run in this module that `insn_count` doesn't have yet.
const CNT: u32 = 17;
/// `insn_count` as `Gen::count` left it, with `Options::compact`.
const TOTAL: u32 = 18;
/// X0 to X30, then SP (`Gen::valid`): only code compiled with `Options::regs` uses them.
const L_X: u32 = 19;

#[cfg_attr(any(target_arch = "wasm32", not(feature = "native-jit")), allow(dead_code))]
pub(crate) const LOCALS: &[(u32, u8)] = &[(8, I64), (5, I32), (5, I64)];
/// `LOCALS` for `Options::regs`.
pub(crate) const LOCALS_REGS: &[(u32, u8)] = &[(8, I64), (5, I32), (5, I64), (32, I64)];

/// How the code is going to be compiled.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The most instructions of a block.
    pub max_block: usize,
    /// For the native JIT, which has a fused multiply-add (`Code::f64_fma`), and whose functions are
    /// addresses rather than table indexes.
    pub native: bool,
    /// Keep the general registers and SP in locals within a block (`LOCALS_REGS`), so that a read after
    /// a read or write loads nothing. The native JIT does it itself (`native::Cached`).
    pub regs: bool,
    /// Fewer machine instructions a guest instruction, for the browser: see `Gen::compact`.
    pub compact: bool,
    /// SIMD instructions as WebAssembly's (`gen::vector`), which the native JIT does not read.
    pub simd: bool,
    /// Double-precision square roots inline, for the browser (`Gen::fp_sqrt_double`).
    pub sqrt: bool,
    /// With several CPUs too, plain stores leave the exclusive monitor alone (`Gen::tlb_probe_unarmed`).
    pub smp_stores: bool,
    /// Return the next module's table index to who called (`Cpu::jit_run`, which calls it) where there would be
    /// a tail call.
    pub no_tail_calls: bool,
}

/// What set the flags last in this block, whose operands are in F0 and F1 (a compare or an addition,
/// truncated to its size) and whose result is in F2.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fused {
    Sub(bool),
    Add(bool),
    Logical(bool),
}

impl Fused {
    /// What `FK` holds for it.
    fn code(self) -> i32 {
        match self {
            Fused::Sub(sf) => 1 | (sf as i32) << 2,
            Fused::Add(sf) => 2 | (sf as i32) << 2,
            Fused::Logical(sf) => 3 | (sf as i32) << 2,
        }
    }

    /// Whether `Gen::cond` can work `cond` out from the operands and the result.
    fn has(self, cond: u32) -> bool {
        match self {
            Fused::Sub(_) => !matches!(cond >> 1, 3),
            Fused::Add(_) => matches!(cond >> 1, 0 | 2),
            Fused::Logical(_) => matches!(cond >> 1, 0 | 2 | 5 | 6),
        }
    }
}

/// NZCV as `code` (`Fused::code`) says to work them out, from two operands and a result.
pub fn flags_of(code: i32, x: u64, y: u64, r: u64) -> (bool, bool, bool, bool) {
    let top = if code & 4 != 0 { 63 } else { 31 };
    let (c, v) = match code & 3 {
        1 => (x >= y, (x ^ y) & (x ^ r)),
        2 => (r < x, (x ^ r) & (y ^ r)),
        _ => (false, 0),
    };
    (r >> top & 1 != 0, r == 0, c, v >> top & 1 != 0)
}

/// Where the program's flags are at a point of the code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flags {
    /// In memory (FK is 0).
    Memory,
    /// Wherever FK says: a block that has not set them yet, whose code never reads them then.
    Either,
    /// In F0 to F2, as this says.
    Locals(Fused),
}

/// What an instruction does with NZCV.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FlagUse {
    /// Writes all of it, reading none.
    Sets,
    /// Reads what a condition needs, and nothing more.
    Cond(u32),
    /// Reads what a condition needs, then writes all of it.
    CondSets(u32),
    /// Neither.
    None,
    /// May read it: everything not known to do otherwise.
    Reads,
}

fn flag_use(insn: u32) -> FlagUse {
    let sets = |s: bool| if s { FlagUse::Sets } else { FlagUse::None };
    let cond = |c: u32| if c >= 14 { FlagUse::None } else { FlagUse::Cond(c) };
    match (insn >> 25) & 0xf {
        // Data processing (immediate): ADDS, SUBS, ANDS
        0b1000 | 0b1001 => {
            if insn & 0x1f80_0000 == 0x1100_0000 {
                sets(bit(insn, 29))
            } else {
                sets(insn & 0x7f80_0000 == 0x7200_0000)
            }
        },
        // Data processing (register)
        0b0101 | 0b1101 => match insn & 0x1f00_0000 {
            0x0a00_0000 => sets(field(insn, 29, 2) == 3),
            0x0b00_0000 => sets(bit(insn, 29)),
            0x1b00_0000 => FlagUse::None,
            _ => match insn & 0x3fe0_0000 {
                0x1a80_0000 => cond(field(insn, 12, 4)),
                // CCMN, CCMP (AL compares always, but is rare)
                0x3a40_0000 => FlagUse::CondSets(field(insn, 12, 4)),
                // Data-processing, one source and two
                0x1ac0_0000 => FlagUse::None,
                _ => FlagUse::Reads,
            },
        },
        // Loads and stores
        0b0100 | 0b0110 | 0b1100 | 0b1110 => FlagUse::None,
        // SIMD and floating point: FCMP and FCMPE set it, FCCMP and FCSEL read it
        0b0111 | 0b1111 => {
            if insn & 0xff20_fc07 == 0x1e20_2000 {
                FlagUse::Sets
            } else if insn & 0xff20_0400 == 0x1e20_0400 {
                FlagUse::Reads
            } else {
                FlagUse::None
            }
        },
        // B, BL, CBZ, TBZ; B.cond; NOP and other hints that never wait, DMB
        0b1010 | 0b1011 => {
            if insn & 0xff00_0010 == 0x5400_0000 {
                cond(insn & 0xf)
            } else if insn & 0x7c00_0000 == 0x1400_0000
                || insn & 0x7c00_0000 == 0x3400_0000
                || insn & 0xffff_f0ff == 0xd503_30bf
                || insn & 0xffff_f01f == 0xd503_201f && !matches!(field(insn, 5, 7), 2 | 3)
            {
                FlagUse::None
            } else {
                FlagUse::Reads
            }
        },
        _ => FlagUse::Reads,
    }
}

/// Where a branch other than through a register goes, as bytes from it, and whether it can fall
/// through. None for any other instruction.
fn branch_target(insn: u32) -> Option<(i64, bool)> {
    let at = |lsb, width| sext(field(insn, lsb, width) as u64, width) << 2;
    if insn & 0x7c00_0000 == 0x1400_0000 {
        Some((at(0, 26), false))
    } else if insn & 0x7e00_0000 == 0x3400_0000 {
        Some((at(5, 19), true))
    } else if insn & 0x7e00_0000 == 0x3600_0000 {
        Some((at(5, 14), true))
    } else if insn & 0xff00_0010 == 0x5400_0000 {
        Some((at(5, 19), insn & 0xf < 14))
    } else {
        None
    }
}

/// The instructions looked at past a block for whether they overwrite the flags it leaves.
const FLAGS_AHEAD: usize = 48;

/// Whether an instruction ends a block: branches, exception generation and
/// WFI/WFE. Other system instructions don't: the interpreter helper ends the
/// block when one changed state that translated code depends on.
pub fn ends_block(insn: u32) -> bool {
    let op0 = (insn >> 25) & 0xf;
    if op0 != 0b1010 && op0 != 0b1011 {
        return false;
    }
    if insn & 0xffc0_0000 == 0xd500_0000 {
        return insn & 0xffff_f01f == 0xd503_201f && matches!(field(insn, 5, 7), 2 | 3);
    }
    true
}

/// Code the generator emits later (a branch's condition).
type Emit<'g> = Box<dyn Fn(&mut Gen<'g>)>;

struct Gen<'a> {
    l: &'a Layout,
    c: Code,
    /// Byte offset of the current instruction from the block start.
    off: i64,
    /// Index of the current instruction in the block.
    k: u32,
    /// Byte offsets (within the page) of the entries compiled in this module.
    entries: &'a [u16],
    /// Which of `entries` is being translated, and its page offset (L_PC is its virtual address).
    index: usize,
    entry_off: i64,
    /// Branch depth of the dispatch loop from the entry's top level.
    depth_top: u32,
    /// Extra structured-control nesting at the current emission point.
    nest: u32,
    /// The block is in a loop of its own, for its branch back to its start.
    self_loop: bool,
    options: Options,
    /// The page's instruction words, and those of the current block.
    words: &'a [u32],
    insns: &'a [u32],
    /// With `Options::regs`, the registers whose local holds their value here (bit 31: SP). Stores go
    /// to memory too, so the CPU's state there is always current.
    valid: u32,
    /// Nesting of the block's straight-line code: only there do locals become valid.
    base: u32,
    /// What set the flags last, while a condition can be worked out from F0 to F2.
    fused: Option<Fused>,
    flags: Flags,
    /// This block made sure that SIMD&FP may be used (`Gen::fp_checked`).
    fp_ok: bool,
}

/// A point in the code to go back to (`Gen::rewind`), when what was emitted since is no use.
#[derive(Clone, Copy)]
struct Mark {
    len: usize,
    depth: u32,
    valid: u32,
    fused: Option<Fused>,
    flags: Flags,
    fp_ok: bool,
}

impl Gen<'_> {
    fn mark(&self) -> Mark {
        Mark {
            len: self.c.b.len(),
            depth: self.c.depth,
            valid: self.valid,
            fused: self.fused,
            flags: self.flags,
            fp_ok: self.fp_ok,
        }
    }

    fn rewind(&mut self, m: Mark) {
        self.c.b.truncate(m.len);
        self.c.depth = m.depth;
        self.valid = m.valid;
        self.fused = m.fused;
        self.flags = m.flags;
        self.fp_ok = m.fp_ok;
    }

    /// Push register `i` (31: SP), whose field is at `addr`.
    fn rload(&mut self, i: u32, addr: u64) {
        if self.valid & (1 << i) != 0 {
            self.c.get(L_X + i);
            return;
        }
        self.c.i32c(0);
        self.c.i64_load(addr);
        if self.options.regs && self.c.depth == self.base {
            self.c.tee(L_X + i);
            self.valid |= 1 << i;
        }
    }

    /// Store the value on the stack, pushed over the constant address 0, to register `i` (31: SP),
    /// whose field is at `addr`.
    fn rstore(&mut self, i: u32, addr: u64) {
        if self.options.regs {
            if self.c.depth == self.base {
                self.c.tee(L_X + i);
                self.valid |= 1 << i;
            } else {
                self.valid &= !(1 << i);
            }
        }
        self.c.i64_store(addr);
    }
    // ------------------------------------------------------------- helpers

    fn pc_at(&mut self, delta: i64) {
        self.c.get(L_PC);
        if delta != 0 {
            self.c.i64c(delta);
            self.c.i64_add();
        }
    }

    /// `n` more instructions ran, and with those of `CNT` they are in `insn_count`.
    fn count(&mut self, n: u32) {
        self.c.i32c(0);
        self.c.i32c(0);
        self.c.i64_load(self.l.insn_count);
        self.c.get(CNT);
        self.c.i64_add();
        if n != 0 {
            self.c.i64c(n as i64);
            self.c.i64_add();
        }
        if self.options.compact {
            self.c.tee(TOTAL);
        }
        self.c.i64_store(self.l.insn_count);
        self.c.i64c(0);
        self.c.set(CNT);
    }

    /// Push `insn_count`, right after `count`.
    fn total(&mut self) {
        if self.options.compact {
            self.c.get(TOTAL);
        } else {
            self.c.i32c(0);
            self.c.i64_load(self.l.insn_count);
        }
    }

    /// cpu.pc = value on stack (emitted by `f`).
    fn store_pc(&mut self, f: impl FnOnce(&mut Self)) {
        self.c.i32c(0);
        f(self);
        self.c.i64_store(self.l.pc);
    }

    /// Exit with `status`, counting `n` executed instructions.
    fn exit(&mut self, status: i32, n: u32) {
        self.count(n);
        self.c.i32c(status);
        self.c.ret();
    }

    /// Go on in the module the jump cache has for L_PC, if there is time left and nothing due: by a tail call,
    /// or for a host without them by returning it to who called (`Options::no_tail_calls`).
    fn go_on(&mut self) {
        let l = *self.l;
        self.c.get(L_PC);
        self.c.i64c(2);
        self.c.i64_shr_u();
        self.c.get(L_PC);
        self.c.i64c(13);
        self.c.i64_shr_u();
        self.c.i64_xor();
        self.c.i32_wrap_i64();
        self.c.i32c(l.jc_entries as i32 - 1);
        self.c.i32_and();
        self.c.i32c(4);
        self.c.i32_shl();
        self.c.tee(IDX);
        self.c.i64_load(l.jc);
        self.c.get(L_PC);
        self.c.i64_eq();
        self.c.i32c(0);
        self.c.i64_load(l.insn_count);
        self.c.i32c(0);
        self.c.i64_load(l.limit);
        self.c.i64_lt_u();
        self.c.i32_and();
        self.c.i32c(0);
        self.c.i32_load8_u(l.irq_dirty);
        self.c.i32_eqz();
        self.c.i32_and();
        self.c.if_hint(EMPTY, true);
        if self.options.no_tail_calls {
            self.store_pc(|g| g.c.get(L_PC));
            self.c.get(IDX);
            self.c.i32_load(l.jc + 8);
            self.c.ret();
        } else {
            self.c.get(L_PC);
            self.c.get(IDX);
            if self.options.native {
                self.c.i64_load(l.jc + 8);
            } else {
                self.c.i32_load(l.jc + 8);
            }
            self.c.return_call_indirect(BLOCK_TYPE);
        }
        self.c.end();
    }

    /// Continue at L_PC + `delta`, counting `n` instructions: chain to the
    /// entry there if this module has one, else return to the run loop.
    fn goto(&mut self, delta: i64, n: u32) {
        let l = *self.l;
        let target = self.entry_off + delta;
        let entry = u16::try_from(target).ok().and_then(|t| self.entries.binary_search(&t).ok());
        let chain = entry.is_some();
        if let (false, Flags::Locals(kind)) = (chain, self.flags) {
            // (the state after this is another path's)
            self.store_flags(kind, F0, F1, F2);
            self.c.i32c(0);
            self.c.set(FK);
        }
        if !chain && l.jc != 0 {
            // $miss looks for the module that has it
            self.count(n);
            self.pc_at(delta);
            self.c.set(L_PC);
            self.c.br(self.depth_top - 1 + self.nest);
            return;
        }
        if !chain {
            if self.flags == Flags::Either {
                self.flush_flags();
            }
            self.store_pc(|g| g.pc_at(delta));
            self.exit(STATUS_DONE, n);
            return;
        }
        if let Some(ahead) = entry.and_then(|e| e.checked_sub(self.index)).filter(|&a| a > 0) {
            // Its code follows, at the end of a block that is open here: no dispatch. Nor is the
            // budget checked, or interrupts: a page of code only goes ahead so far.
            self.c.get(CNT);
            self.c.i64c(n as i64);
            self.c.i64_add();
            self.c.set(CNT);
            self.pc_at(delta);
            self.c.set(L_PC);
            self.c.br(ahead as u32 + self.nest);
            return;
        }
        self.count(n);
        self.pc_at(delta);
        self.c.set(L_PC);
        self.total();
        self.c.i32c(0);
        self.c.i64_load(l.limit);
        self.c.i64_lt_u();
        self.c.i32c(0);
        self.c.i32_load8_u(l.irq_dirty);
        self.c.i32_eqz();
        self.c.i32_and();
        // The budget and interrupts are checked on every back edge, a tight loop's included: a
        // guest's loop can't keep the thread past its slice, nor run on code a write dropped.
        // Back to this block's own start: its `loop $self`, no dispatch; elsewhere: $top's.
        self.c.br_if(if delta == 0 && self.self_loop { self.nest } else { self.depth_top + self.nest });
        self.flush_flags();
        self.store_pc(|g| g.c.get(L_PC));
        self.c.i32c(STATUS_DONE);
        self.c.ret();
    }

    fn xr(&mut self, r: u32) {
        if r == 31 {
            self.c.i64c(0);
        } else {
            self.rload(r, self.l.x + 8 * r as u64);
        }
    }

    fn xs(&mut self, r: u32) {
        if r == 31 {
            self.rload(31, self.l.sp);
        } else {
            self.xr(r);
        }
    }

    /// Write the value produced by `f` to Xr (31 = XZR: value discarded).
    fn wr(&mut self, r: u32, f: impl FnOnce(&mut Self)) {
        if r == 31 {
            f(self);
            self.c.drop_();
        } else {
            self.c.i32c(0);
            f(self);
            self.rstore(r, self.l.x + 8 * r as u64);
        }
    }

    /// Write to Xr where 31 is SP.
    fn ws(&mut self, r: u32, f: impl FnOnce(&mut Self)) {
        self.c.i32c(0);
        f(self);
        self.rstore(r, if r == 31 { self.l.sp } else { self.l.x + 8 * r as u64 });
    }

    fn trunc32(&mut self, sf: bool) {
        if !sf {
            self.c.i64c(0xffff_ffff);
            self.c.i64_and();
        }
    }

    fn set_flag(&mut self, addr: u64, f: impl FnOnce(&mut Self)) {
        self.c.i32c(0);
        f(self);
        self.c.i32_store8(addr);
    }

    /// What becomes of the flags the current instruction, `kind`, sets: whether something reads them
    /// from memory, and whether a condition in this block is worked out from the operands instead.
    ///
    /// Flags that every path from here overwrites first are only noted in locals (`Flags::Locals`), and
    /// put in memory where control leaves the module after all: for a fault, an interrupt, the
    /// interpreter.
    fn flags_fate(&self, kind: Fused) -> (bool, bool) {
        let (mut stored, mut fused) = (false, false);
        for &insn in &self.insns[self.k as usize + 1..] {
            let (cond, sets) = match flag_use(insn) {
                FlagUse::Sets => return (stored, fused),
                FlagUse::Cond(c) => (c, false),
                FlagUse::CondSets(c) => (c, true),
                FlagUse::None => continue,
                FlagUse::Reads => {
                    stored = true;
                    continue;
                },
            };
            if kind.has(cond) {
                fused = true;
            } else {
                stored = true;
            }
            if sets {
                return (stored, fused);
            }
        }
        (stored || !self.flags_dead_past_block(), fused)
    }

    /// Whether every path from the end of this block overwrites the flags before it reads them, as far
    /// as the page's code shows (`FLAGS_AHEAD` instructions of it at most).
    fn flags_dead_past_block(&self) -> bool {
        let last = self.insns.len() - 1;
        let start = self.entry_off / 4;
        let mut todo = Vec::new();
        let next = |at: i64, insn: u32, todo: &mut Vec<i64>| match branch_target(insn) {
            Some((delta, falls)) => {
                todo.push(at + delta / 4);
                if falls {
                    todo.push(at + 1);
                }
                true
            },
            None if ends_block(insn) => false,
            None => {
                todo.push(at + 1);
                true
            },
        };
        if !next(start + last as i64, self.insns[last], &mut todo) {
            return false;
        }
        let mut seen = [0u64; 16];
        let mut left = FLAGS_AHEAD;
        while let Some(at) = todo.pop() {
            let Some(&insn) = usize::try_from(at).ok().and_then(|i| self.words.get(i)) else {
                return false;
            };
            let (w, b) = (at as usize / 64, 1u64 << (at % 64));
            if seen[w] & b != 0 {
                continue;
            }
            if left == 0 {
                return false;
            }
            left -= 1;
            seen[w] |= b;
            match flag_use(insn) {
                FlagUse::Sets => {},
                FlagUse::None => {
                    if !next(at, insn, &mut todo) {
                        return false;
                    }
                },
                _ => return false,
            }
        }
        true
    }

    /// The flags of the instruction being translated, whose operands (truncated; for `Logical`, unused)
    /// are in locals `x` and `y` and result (truncated) in `r`.
    fn set_flags(&mut self, kind: Fused, x: u32, y: u32, r: u32) {
        let (stored, fused) = self.flags_fate(kind);
        if fused || !stored {
            if !matches!(kind, Fused::Logical(_)) {
                self.c.get(x);
                self.c.set(F0);
                self.c.get(y);
                self.c.set(F1);
            }
            self.c.get(r);
            self.c.set(F2);
        }
        if stored {
            self.store_flags(kind, x, y, r);
            self.flags_in_memory();
        } else {
            self.c.i32c(kind.code());
            self.c.set(FK);
            self.flags = Flags::Locals(kind);
        }
        self.fused = fused.then_some(kind);
    }

    fn store_flags(&mut self, kind: Fused, x: u32, y: u32, r: u32) {
        match kind {
            Fused::Sub(sf) => self.flags_addsub(x, y, r, None, true, sf),
            Fused::Add(sf) => self.flags_addsub(x, y, r, None, false, sf),
            Fused::Logical(sf) => self.flags_logical(r, sf),
        }
    }

    /// The current instruction put its flags in memory.
    fn flags_in_memory(&mut self) {
        if self.flags != Flags::Memory {
            self.c.i32c(0);
            self.c.set(FK);
            self.flags = Flags::Memory;
        }
        self.fused = None;
    }

    /// Put the flags in memory where control leaves the module, rarely, or the interpreter is called.
    fn flush_flags(&mut self) {
        if self.flags == Flags::Memory {
            return;
        }
        let either = self.flags == Flags::Either;
        if either {
            self.c.get(FK);
            self.c.if_(EMPTY);
        }
        for l in [FK, F0, F1, F2] {
            self.c.get(l);
        }
        self.c.call(H_FLAGS);
        if either {
            self.c.end();
        }
    }

    /// N and Z from the result in local `r` (already truncated), C = V = 0.
    fn flags_logical(&mut self, r: u32, sf: bool) {
        let l = *self.l;
        self.set_flag(l.n, |g| {
            g.c.get(r);
            g.c.i64c(if sf { 63 } else { 31 });
            g.c.i64_shr_u();
            g.c.i32_wrap_i64();
            g.c.i32c(1);
            g.c.i32_and();
        });
        self.set_flag(l.z, |g| {
            g.c.get(r);
            g.c.i64_eqz();
        });
        self.set_flag(l.c, |g| g.c.i32c(0));
        self.set_flag(l.v, |g| g.c.i32c(0));
    }

    /// NZCV for x +/- y = r (locals; x and y already truncated for 32-bit,
    /// r truncated). `wide`: the untruncated sum, whose bit 32 is the carry of a 32-bit one that had a
    /// carry in; without a carry in, a sum that carried is below x.
    fn flags_addsub(&mut self, x: u32, y: u32, r: u32, wide: Option<u32>, sub: bool, sf: bool) {
        let l = *self.l;
        let top = if sf { 63 } else { 31 };
        self.set_flag(l.n, |g| {
            g.c.get(r);
            g.c.i64c(top);
            g.c.i64_shr_u();
            g.c.i32_wrap_i64();
            g.c.i32c(1);
            g.c.i32_and();
        });
        self.set_flag(l.z, |g| {
            g.c.get(r);
            g.c.i64_eqz();
        });
        self.set_flag(l.c, |g| {
            if sub {
                g.c.get(x);
                g.c.get(y);
                g.c.i64_ge_u();
            } else if sf || wide.is_none() {
                g.c.get(r);
                g.c.get(x);
                g.c.i64_lt_u();
            } else if let Some(wide) = wide {
                g.c.get(wide);
                g.c.i64c(32);
                g.c.i64_shr_u();
                g.c.i32_wrap_i64();
                g.c.i32c(1);
                g.c.i32_and();
            }
        });
        self.set_flag(l.v, |g| {
            // add: (x ^ r) & (y ^ r); sub: (x ^ y) & (x ^ r)
            if sub {
                g.c.get(x);
                g.c.get(y);
                g.c.i64_xor();
                g.c.get(x);
                g.c.get(r);
                g.c.i64_xor();
            } else {
                g.c.get(x);
                g.c.get(r);
                g.c.i64_xor();
                g.c.get(y);
                g.c.get(r);
                g.c.i64_xor();
            }
            g.c.i64_and();
            g.c.i64c(top);
            g.c.i64_shr_u();
            g.c.i32_wrap_i64();
            g.c.i32c(1);
            g.c.i32_and();
        });
    }

    /// Push the i32 truth value of condition `cond`.
    fn cond(&mut self, cond: u32) {
        if let Some(kind) = self.fused.filter(|kind| kind.has(cond)) {
            return self.cond_fused(cond, kind);
        }
        let l = *self.l;
        let ld = |g: &mut Self, a: u64| {
            g.c.i32c(0);
            g.c.i32_load8_u(a);
        };
        match cond >> 1 {
            0 => ld(self, l.z),
            1 => ld(self, l.c),
            2 => ld(self, l.n),
            3 => ld(self, l.v),
            4 => {
                ld(self, l.c);
                ld(self, l.z);
                self.c.i32_eqz();
                self.c.i32_and();
            },
            5 => {
                ld(self, l.n);
                ld(self, l.v);
                self.c.i32_eq();
            },
            6 => {
                ld(self, l.n);
                ld(self, l.v);
                self.c.i32_eq();
                ld(self, l.z);
                self.c.i32_eqz();
                self.c.i32_and();
            },
            _ => self.c.i32c(1),
        }
        if cond & 1 != 0 && cond != 0xf {
            self.c.i32_eqz();
        }
    }

    /// `cond` from the operands and the result of what set the flags (`Fused::has` says it can be).
    fn cond_fused(&mut self, cond: u32, kind: Fused) {
        let (sub, sf) = match kind {
            Fused::Sub(sf) => (true, sf),
            Fused::Add(sf) | Fused::Logical(sf) => (false, sf),
        };
        let push = |g: &mut Self, local: u32, signed: bool| {
            g.c.get(local);
            if signed && !sf {
                g.c.i64_extend32_s();
            }
        };
        // The even condition; the odd one is its negation
        match cond >> 1 {
            0 => {
                push(self, F2, false);
                self.c.i64_eqz();
            },
            2 => {
                push(self, F2, true);
                self.c.i64c(0);
                self.c.i64_lt_s();
            },
            c => {
                let signed = c >= 5;
                if sub {
                    push(self, F0, signed);
                    push(self, F1, signed);
                } else {
                    // Logical: V is 0, so the result against 0
                    push(self, F2, true);
                    self.c.i64c(0);
                }
                match c {
                    1 => self.c.i64_ge_u(),
                    4 => self.c.i64_gt_u(),
                    5 => self.c.i64_ge_s(),
                    _ => self.c.i64_gt_s(),
                }
            },
        }
        if cond & 1 != 0 {
            self.c.i32_eqz();
        }
    }

    /// Shift the i64 on the stack (LSL/LSR/ASR/ROR) by a constant at size `sf`.
    fn shift_const(&mut self, kind: u32, amount: u32, sf: bool) {
        if amount == 0 {
            return;
        }
        if sf {
            self.c.i64c(amount as i64);
            match kind {
                0 => self.c.i64_shl(),
                1 => self.c.i64_shr_u(),
                2 => self.c.i64_shr_s(),
                _ => self.c.i64_rotr(),
            }
        } else {
            match kind {
                0 => {
                    self.c.i64c(amount as i64);
                    self.c.i64_shl();
                    self.trunc32(false);
                },
                1 => {
                    self.trunc32(false);
                    self.c.i64c(amount as i64);
                    self.c.i64_shr_u();
                },
                2 => {
                    self.c.i64_extend32_s();
                    self.c.i64c(amount as i64);
                    self.c.i64_shr_s();
                    self.trunc32(false);
                },
                _ => {
                    // 32-bit rotate: (x >> a) | (x << (32 - a)) on the low word
                    self.trunc32(false);
                    self.c.set(T4);
                    self.c.get(T4);
                    self.c.i64c(amount as i64);
                    self.c.i64_shr_u();
                    self.c.get(T4);
                    self.c.i64c(32 - amount as i64);
                    self.c.i64_shl();
                    self.c.i64_or();
                    self.trunc32(false);
                },
            }
        }
    }

    /// After a helper call: if an exception is pending, exit at this instruction.
    fn check_pending(&mut self) {
        let l = *self.l;
        self.c.i32c(0);
        self.c.i32_load8_u(l.pending);
        self.c.if_hint(EMPTY, false);
        self.flush_flags();
        let off = self.off;
        self.store_pc(|g| g.pc_at(off));
        let k = self.k;
        self.exit(STATUS_PENDING, k);
        self.c.end();
    }

    // -------------------------------------------------------- instructions

    /// Emit an interpreter call for one instruction; exits on non-zero status.
    fn interp(&mut self, insn: u32) {
        self.flush_flags();
        if self.flags != Flags::Memory {
            self.c.i32c(0);
            self.c.set(FK);
            // (elsewhere another path joins this one after it, where they may be in locals still)
            if self.c.depth == self.base {
                self.flags = Flags::Memory;
            }
        }
        if flag_use(insn) != FlagUse::None {
            self.fused = None;
        }
        self.c.i32c(insn as i32);
        let off = self.off;
        self.pc_at(off);
        self.c.call(H_INTERP);
        self.valid = 0;
        self.c.tee(ST);
        self.c.if_hint(EMPTY, false);
        let k = self.k + 1;
        self.count(k);
        self.c.get(ST);
        self.c.ret();
        self.c.end();
    }

    /// Translate one instruction. Returns false if it needs the interpreter.
    fn insn(&mut self, insn: u32) -> bool {
        if insn >> 24 == 0xd5 {
            self.fp_ok = false; // (it may write CPACR_EL1)
        }
        match (insn >> 25) & 0xf {
            0b1000 | 0b1001 => {
                let start = self.mark();
                self.dp_imm(insn) || {
                    self.rewind(start);
                    self.dp_extra(insn)
                }
            },
            0b0101 | 0b1101 => {
                let start = self.mark();
                self.dp_reg(insn) || {
                    self.rewind(start);
                    self.dp_extra(insn)
                }
            },
            0b1010 | 0b1011 => self.branch(insn) || self.system(insn),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.ldst(insn),
            0b0111 | 0b1111 => self.simd(insn),
            _ => false,
        }
    }

    fn dp_imm(&mut self, insn: u32) -> bool {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        match field(insn, 23, 3) {
            0b000 | 0b001 => {
                let immlo = field(insn, 29, 2) as u64;
                let immhi = field(insn, 5, 19) as u64;
                let imm = sext((immhi << 2) | immlo, 21);
                let off = self.off;
                if bit(insn, 31) {
                    self.wr(rd, |g| {
                        g.pc_at(off);
                        g.c.i64c(!0xfff);
                        g.c.i64_and();
                        g.c.i64c(imm << 12);
                        g.c.i64_add();
                    });
                } else {
                    self.wr(rd, |g| g.pc_at(off + imm));
                }
                true
            },
            0b010 => {
                let sub = bit(insn, 30);
                let set = bit(insn, 29);
                let mut imm = field(insn, 10, 12) as i64;
                if bit(insn, 22) {
                    imm <<= 12;
                }
                if !set {
                    self.ws(rd, |g| {
                        g.xs(rn);
                        g.c.i64c(imm);
                        if sub {
                            g.c.i64_sub();
                        } else {
                            g.c.i64_add();
                        }
                        g.trunc32(sf);
                    });
                    return true;
                }
                self.xs(rn);
                self.trunc32(sf);
                self.c.set(T0);
                self.c.i64c(imm);
                self.c.set(T1);
                self.addsub_flags(sub, sf, rd);
                true
            },
            0b100 => {
                let opc = field(insn, 29, 2);
                let nbit = field(insn, 22, 1);
                if !sf && nbit == 1 {
                    return false;
                }
                let Some(imm) = decode_bit_masks(nbit, field(insn, 10, 6), field(insn, 16, 6), sf)
                else {
                    return false;
                };
                let body = |g: &mut Self| {
                    g.xr(rn);
                    g.c.i64c(imm as i64);
                    match opc {
                        0 | 3 => g.c.i64_and(),
                        1 => g.c.i64_or(),
                        _ => g.c.i64_xor(),
                    }
                    g.trunc32(sf);
                };
                if opc == 3 {
                    body(self);
                    self.c.set(T2);
                    self.set_flags(Fused::Logical(sf), T2, T2, T2);
                    self.wr(rd, |g| g.c.get(T2));
                } else {
                    self.ws(rd, body);
                }
                true
            },
            0b101 => {
                let opc = field(insn, 29, 2);
                let hw = field(insn, 21, 2);
                if !sf && hw > 1 {
                    return false;
                }
                let shift = hw * 16;
                let imm = (field(insn, 5, 16) as u64) << shift;
                match opc {
                    0 => {
                        let v = if sf { !imm } else { !imm & 0xffff_ffff };
                        self.wr(rd, |g| g.c.i64c(v as i64));
                    },
                    2 => self.wr(rd, |g| g.c.i64c(imm as i64)),
                    3 => self.wr(rd, |g| {
                        g.xr(rd);
                        g.c.i64c(!(0xffffu64 << shift) as i64);
                        g.c.i64_and();
                        g.c.i64c(imm as i64);
                        g.c.i64_or();
                        g.trunc32(sf);
                    }),
                    _ => return false,
                }
                true
            },
            0b110 => {
                // SBFM / UBFM / BFM
                let opc = field(insn, 29, 2);
                if bit(insn, 22) != sf || opc == 3 {
                    return false;
                }
                let immr = field(insn, 16, 6);
                let imms = field(insn, 10, 6);
                if !sf && (immr >= 32 || imms >= 32) {
                    return false;
                }
                let size = if sf { 64 } else { 32 };
                if opc == 1 {
                    // BFM: Rn's field replaces the same bits of Rd (BFXIL / BFI)
                    let (width, pos, shr) = if imms >= immr {
                        (imms - immr + 1, 0, immr)
                    } else {
                        (imms + 1, size - immr, 0)
                    };
                    let field_mask = (u64::MAX >> (64 - width)) << pos;
                    self.wr(rd, |g| {
                        g.xr(rd);
                        g.c.i64c(!field_mask as i64);
                        g.c.i64_and();
                        g.xr(rn);
                        if shr > 0 {
                            g.c.i64c(shr as i64);
                            g.c.i64_shr_u();
                        }
                        if pos > 0 {
                            g.c.i64c(pos as i64);
                            g.c.i64_shl();
                        }
                        g.c.i64c(field_mask as i64);
                        g.c.i64_and();
                        g.c.i64_or();
                        g.trunc32(sf);
                    });
                    return true;
                }
                let signed = opc == 0;
                self.wr(rd, |g| {
                    // Move the field to the top of an i64, then shift it down
                    // (arithmetically for SBFM) into its final position.
                    g.xr(rn);
                    if imms >= immr {
                        // extract bits [imms:immr] to the bottom
                        let width = imms - immr + 1;
                        g.c.i64c((64 - (imms + 1)) as i64);
                        g.c.i64_shl();
                        g.c.i64c((64 - width) as i64);
                        if signed {
                            g.c.i64_shr_s();
                        } else {
                            g.c.i64_shr_u();
                        }
                    } else {
                        // insert the low imms+1 bits at size-immr
                        let width = imms + 1;
                        let pos = size - immr;
                        g.c.i64c((64 - width) as i64);
                        g.c.i64_shl();
                        g.c.i64c((64 - width - pos) as i64);
                        if signed {
                            g.c.i64_shr_s();
                        } else {
                            g.c.i64_shr_u();
                        }
                    }
                    g.trunc32(sf);
                });
                true
            },
            _ => false,
        }
    }

    /// ADDS/SUBS core: operands in T0 (x) and T1 (y), result to Rd.
    fn addsub_flags(&mut self, sub: bool, sf: bool, rd: u32) {
        if !sf {
            self.c.get(T1);
            self.trunc32(false);
            self.c.set(T1);
        }
        self.c.get(T0);
        self.c.get(T1);
        if sub {
            self.c.i64_sub();
        } else {
            self.c.i64_add();
        }
        self.trunc32(sf);
        self.c.set(T2);
        let kind = if sub { Fused::Sub(sf) } else { Fused::Add(sf) };
        self.set_flags(kind, T0, T1, T2);
        self.wr(rd, |g| g.c.get(T2));
    }

    fn dp_reg(&mut self, insn: u32) -> bool {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if insn & 0x1f00_0000 == 0x0a00_0000 {
            // Logical (shifted register)
            let opc = field(insn, 29, 2);
            let imm6 = field(insn, 10, 6);
            if !sf && imm6 >= 32 {
                return false;
            }
            let kind = field(insn, 22, 2);
            let invert = bit(insn, 21);
            let body = |g: &mut Self| {
                g.xr(rn);
                g.xr(rm);
                g.shift_const(kind, imm6, sf);
                if invert {
                    g.c.i64c(-1);
                    g.c.i64_xor();
                }
                match opc {
                    0 | 3 => g.c.i64_and(),
                    1 => g.c.i64_or(),
                    _ => g.c.i64_xor(),
                }
                g.trunc32(sf);
            };
            if opc == 3 {
                body(self);
                self.c.set(T2);
                self.set_flags(Fused::Logical(sf), T2, T2, T2);
                self.wr(rd, |g| g.c.get(T2));
            } else {
                self.wr(rd, body);
            }
            return true;
        }
        if insn & 0x1f20_0000 == 0x0b00_0000 {
            // ADD/SUB (shifted register)
            let kind = field(insn, 22, 2);
            let imm6 = field(insn, 10, 6);
            if kind == 3 || (!sf && imm6 >= 32) {
                return false;
            }
            let sub = bit(insn, 30);
            if !bit(insn, 29) {
                self.wr(rd, |g| {
                    g.xr(rn);
                    g.xr(rm);
                    g.shift_const(kind, imm6, sf);
                    if sub {
                        g.c.i64_sub();
                    } else {
                        g.c.i64_add();
                    }
                    g.trunc32(sf);
                });
                return true;
            }
            self.xr(rn);
            self.trunc32(sf);
            self.c.set(T0);
            self.xr(rm);
            self.shift_const(kind, imm6, sf);
            self.c.set(T1);
            self.addsub_flags(sub, sf, rd);
            return true;
        }
        if insn & 0x1f20_0000 == 0x0b20_0000 {
            // ADD/SUB (extended register)
            let imm3 = field(insn, 10, 3);
            if imm3 > 4 || field(insn, 22, 2) != 0 {
                return false;
            }
            let option = field(insn, 13, 3);
            let sub = bit(insn, 30);
            let set = bit(insn, 29);
            let ext = |g: &mut Self| {
                g.xr(rm);
                match option {
                    0 => {
                        g.c.i64c(0xff);
                        g.c.i64_and();
                    },
                    1 => {
                        g.c.i64c(0xffff);
                        g.c.i64_and();
                    },
                    2 => g.trunc32(false),
                    4 => g.c.i64_extend8_s(),
                    5 => g.c.i64_extend16_s(),
                    6 => g.c.i64_extend32_s(),
                    _ => {},
                }
                if imm3 != 0 {
                    g.c.i64c(imm3 as i64);
                    g.c.i64_shl();
                }
            };
            if !set {
                self.ws(rd, |g| {
                    g.xs(rn);
                    ext(g);
                    if sub {
                        g.c.i64_sub();
                    } else {
                        g.c.i64_add();
                    }
                    g.trunc32(sf);
                });
                return true;
            }
            self.xs(rn);
            self.trunc32(sf);
            self.c.set(T0);
            ext(self);
            self.c.set(T1);
            self.addsub_flags(sub, sf, rd);
            return true;
        }
        if insn & 0x1fe0_0000 == 0x1a80_0000 {
            // CSEL/CSINC/CSINV/CSNEG
            if bit(insn, 29) || bit(insn, 11) {
                return false;
            }
            let op = bit(insn, 30);
            let o2 = bit(insn, 10);
            let cond = field(insn, 12, 4);
            self.wr(rd, |g| {
                g.xr(rn);
                g.xr(rm);
                match (op, o2) {
                    (false, false) => {},
                    (false, true) => {
                        g.c.i64c(1);
                        g.c.i64_add();
                    },
                    (true, false) => {
                        g.c.i64c(-1);
                        g.c.i64_xor();
                    },
                    (true, true) => {
                        g.c.set(T4);
                        g.c.i64c(0);
                        g.c.get(T4);
                        g.c.i64_sub();
                    },
                }
                g.cond(cond);
                g.c.select();
                g.trunc32(sf);
            });
            return true;
        }
        if insn & 0x1fe0_0000 == 0x1a40_0000 {
            // CCMP/CCMN (register or immediate)
            if !bit(insn, 29) || bit(insn, 10) || bit(insn, 4) {
                return false;
            }
            let cond = field(insn, 12, 4);
            let sub = bit(insn, 30);
            let nzcv = insn & 0xf;
            let imm = bit(insn, 11);
            self.cond(cond);
            self.c.if_(EMPTY);
            {
                self.xr(rn);
                self.trunc32(sf);
                self.c.set(T0);
                if imm {
                    self.c.i64c(rm as i64);
                } else {
                    self.xr(rm);
                }
                self.c.set(T1);
                if !sf {
                    self.c.get(T1);
                    self.trunc32(false);
                    self.c.set(T1);
                }
                self.c.get(T0);
                self.c.get(T1);
                if sub {
                    self.c.i64_sub();
                } else {
                    self.c.i64_add();
                }
                self.trunc32(sf);
                self.c.set(T2);
                self.flags_addsub(T0, T1, T2, None, sub, sf);
            }
            self.c.else_();
            {
                let l = *self.l;
                self.set_flag(l.n, |g| g.c.i32c((nzcv >> 3 & 1) as i32));
                self.set_flag(l.z, |g| g.c.i32c((nzcv >> 2 & 1) as i32));
                self.set_flag(l.c, |g| g.c.i32c((nzcv >> 1 & 1) as i32));
                self.set_flag(l.v, |g| g.c.i32c((nzcv & 1) as i32));
            }
            self.c.end();
            self.flags_in_memory();
            return true;
        }
        if insn & 0x1f00_0000 == 0x1b00_0000 {
            // MADD/MSUB only
            if field(insn, 29, 2) != 0 || field(insn, 21, 3) != 0 {
                return false;
            }
            let ra = field(insn, 10, 5);
            let o0 = bit(insn, 15);
            self.wr(rd, |g| {
                g.xr(ra);
                g.xr(rn);
                g.xr(rm);
                g.c.i64_mul();
                if o0 {
                    g.c.i64_sub();
                } else {
                    g.c.i64_add();
                }
                g.trunc32(sf);
            });
            return true;
        }
        if insn & 0x5fe0_0000 == 0x1ac0_0000 {
            // Variable shifts (LSLV/LSRV/ASRV/RORV); division stays interpreted
            if bit(insn, 29) {
                return false;
            }
            let kind = match field(insn, 10, 6) {
                0b001000 => 0,
                0b001001 => 1,
                0b001010 => 2,
                0b001011 => 3,
                _ => return false,
            };
            self.wr(rd, |g| {
                g.xr(rn);
                if !sf {
                    match kind {
                        2 => g.c.i64_extend32_s(),
                        0 => {},
                        _ => g.trunc32(false),
                    }
                }
                g.xr(rm);
                g.c.i64c(if sf { 63 } else { 31 });
                g.c.i64_and();
                if !sf && kind == 3 {
                    // 32-bit rotate: (x >> s) | (x << ((32 - s) & 31)), x zero-extended
                    g.c.set(T4);
                    g.c.set(T3);
                    g.c.get(T3);
                    g.c.get(T4);
                    g.c.i64_shr_u();
                    g.c.get(T3);
                    g.c.i64c(32);
                    g.c.get(T4);
                    g.c.i64_sub();
                    g.c.i64c(31);
                    g.c.i64_and();
                    g.c.i64_shl();
                    g.c.i64_or();
                } else {
                    match kind {
                        0 => g.c.i64_shl(),
                        1 => g.c.i64_shr_u(),
                        2 => g.c.i64_shr_s(),
                        _ => g.c.i64_rotr(),
                    }
                }
                g.trunc32(sf);
            });
            return true;
        }
        false
    }

    fn branch(&mut self, insn: u32) -> bool {
        let off = self.off;
        let k = self.k + 1;
        if insn & 0x7c00_0000 == 0x1400_0000 {
            // B / BL
            let target = off + (sext((insn & 0x3ff_ffff) as u64, 26) << 2);
            if bit(insn, 31) {
                self.wr(30, |g| g.pc_at(off + 4));
            }
            self.goto(target, k);
            return true;
        }
        if insn & 0x7e00_0000 == 0x3400_0000
            || insn & 0x7e00_0000 == 0x3600_0000
            || insn & 0xff00_0010 == 0x5400_0000
        {
            // CBZ/CBNZ, TBZ/TBNZ, B.cond: taken -> target, else fall through
            let (target, cond_fn): (i64, Emit) = if insn & 0x7e00_0000 == 0x3400_0000 {
                let sf = bit(insn, 31);
                let rt = insn & 31;
                let nz = bit(insn, 24);
                (
                    off + (sext(field(insn, 5, 19) as u64, 19) << 2),
                    Box::new(move |g: &mut Self| {
                        g.xr(rt);
                        g.trunc32(sf);
                        g.c.i64_eqz();
                        if nz {
                            g.c.i32_eqz();
                        }
                    }),
                )
            } else if insn & 0x7e00_0000 == 0x3600_0000 {
                let b = (field(insn, 31, 1) << 5) | field(insn, 19, 5);
                let rt = insn & 31;
                let nz = bit(insn, 24);
                (
                    off + (sext(field(insn, 5, 14) as u64, 14) << 2),
                    Box::new(move |g: &mut Self| {
                        g.xr(rt);
                        g.c.i64c(b as i64);
                        g.c.i64_shr_u();
                        g.c.i64c(1);
                        g.c.i64_and();
                        g.c.i32_wrap_i64();
                        if !nz {
                            g.c.i32_eqz();
                        }
                    }),
                )
            } else {
                let cond = insn & 0xf;
                (
                    off + (sext(field(insn, 5, 19) as u64, 19) << 2),
                    Box::new(move |g: &mut Self| g.cond(cond)),
                )
            };
            cond_fn(self);
            self.c.if_(EMPTY);
            self.nest += 1;
            self.goto(target, k);
            self.nest -= 1;
            self.c.end();
            self.goto(off + 4, k);
            return true;
        }
        if insn & 0xfe00_0000 == 0xd600_0000 {
            // BR / BLR / RET (ERET and others are interpreted)
            let opc = field(insn, 21, 4);
            if field(insn, 16, 5) != 31 || field(insn, 10, 6) != 0 || insn & 31 != 0 || opc > 2 {
                return false;
            }
            let rn = field(insn, 5, 5);
            self.xr(rn);
            self.c.set(T0);
            if opc == 1 {
                self.wr(30, |g| g.pc_at(off + 4));
            }
            self.count(k);
            // A target on this page, aligned, continues through this module's dispatch (as `goto`
            // does for a direct branch; one that is no entry leaves through $miss), while the
            // budget lasts and no interrupt is due. Anything else returns to the run loop.
            let l = *self.l;
            self.c.get(T0);
            self.c.get(L_PC);
            self.c.i64_xor();
            self.c.i64c(!0xffc);
            self.c.i64_and();
            self.c.i64_eqz();
            if self.options.compact && l.jc != 0 {
                // Another page: $miss looks at the budget
                self.c.get(T0);
                self.c.set(L_PC);
                self.c.i32_eqz();
                self.c.br_if(self.depth_top - 1 + self.nest);
                self.c.i32c(1);
            }
            self.total();
            self.c.i32c(0);
            self.c.i64_load(l.limit);
            self.c.i64_lt_u();
            self.c.i32_and();
            self.c.i32c(0);
            self.c.i32_load8_u(l.irq_dirty);
            self.c.i32_eqz();
            self.c.i32_and();
            // (L_PC only matters on the way back to $top)
            self.c.get(T0);
            self.c.set(L_PC);
            self.c.br_if(self.depth_top + self.nest);
            if l.jc != 0 {
                self.c.br(self.depth_top - 1 + self.nest);
                return true;
            }
            self.store_pc(|g| g.c.get(T0));
            self.c.i32c(STATUS_DONE);
            self.c.ret();
            return true;
        }
        if insn & 0xffff_f01f == 0xd503_201f {
            // Hints (NOP, YIELD, SEV, BTI, PAC* in the hint space) other than
            // WFI/WFE, a YIELD that is counted, and with several CPUs other than SEV/SEVL
            let crm_op2 = field(insn, 5, 7);
            return crm_op2 != 2
                && crm_op2 != 3
                && !(self.l.yields != 0 && crm_op2 == 1)
                && !(self.l.smp != 0 && matches!(crm_op2, 1 | 4 | 5));
        }
        false
    }

    // ------------------------------------------------- system instructions

    /// Barriers (no-ops on one core) and MRS/MSR of registers kept in the
    /// CPU struct. Everything else in the system space is interpreted.
    fn system(&mut self, insn: u32) -> bool {
        if insn & 0xffff_ffe0 == 0xd50b_7420 {
            // DC ZVA: the 64-byte block (DCZID_EL0) holding Xt zeroed, as eight stores. The
            // block never crosses a page, so a fault comes at the first one, before any is made.
            let rt = insn & 31;
            self.xr(rt);
            self.c.i64c(!63);
            self.c.i64_and();
            self.c.set(VA);
            self.c.i64c(0);
            self.c.set(DATA);
            for i in 0..8 {
                if i != 0 {
                    self.va_add(8);
                }
                self.store(8);
            }
            return true;
        }
        if insn & 0xffff_f0ff == 0xd503_30df {
            // ISB (any CRm): a context synchronization. Code this CPU wrote and invalidated
            // before it must run as written, so if a write dropped compiled code (which set
            // irq_dirty, `Cpu::code_written`), leave here for the run loop rather than go on
            // with the rest of a block that may have been compiled from the old instructions.
            let l = *self.l;
            self.c.i32c(0);
            self.c.i32_load8_u(l.irq_dirty);
            self.c.if_(EMPTY);
            self.flush_flags();
            let off = self.off + 4;
            self.store_pc(|g| g.pc_at(off));
            let k = self.k + 1;
            self.exit(STATUS_DONE, k);
            self.c.end();
            return true;
        }
        if insn & 0xffff_f01f == 0xd503_301f
            && matches!(field(insn, 5, 3), 4..=6)
            && insn & 0xf00 != 0
        {
            // DSB/DMB (CRm != 0). With several CPUs a DSB may have to
            // wait for TLB shootdowns (interpreted) and a DMB orders memory
            // for the other threads (a fence).
            if self.l.smp != 0 {
                match field(insn, 5, 3) {
                    4 => return false,
                    5 => self.c.atomic_fence(),
                    _ => {},
                }
            }
            return true;
        }
        let l = *self.l;
        let mrs = insn & 0xfff0_0000 == 0xd530_0000;
        let msr = insn & 0xfff0_0000 == 0xd510_0000;
        if !mrs && !msr {
            return false;
        }
        let key = field(insn, 5, 16);
        let rt = insn & 31;
        let el1 = l.el == 1;
        if mrs && key == crate::sysreg::DCZID_EL0 {
            // A constant: DC ZVA permitted, 64-byte blocks
            self.wr(rt, |g| g.c.i64c(crate::sysreg::id::DCZID as i64));
            return true;
        }
        let (addr, wide) = match key {
            k if k == sr(3, 3, 13, 0, 2) => (l.tpidr_el0, true),
            k if k == sr(3, 3, 13, 0, 3) && (mrs || el1) => (l.tpidrro_el0, true),
            k if k == sr(3, 0, 13, 0, 4) && el1 => (l.tpidr_el1, true),
            k if k == sr(3, 0, 4, 1, 0) && el1 && l.spsel != 0 => (l.sp_el0, true),
            k if k == sr(3, 3, 4, 2, 1) && el1 && mrs => (l.daif, false),
            _ => return false,
        };
        if mrs {
            self.wr(rt, |g| {
                g.c.i32c(0);
                if wide {
                    g.c.i64_load(addr);
                } else {
                    g.c.i64_load32_u(addr);
                }
            });
        } else {
            self.c.i32c(0);
            self.xr(rt);
            self.c.i64_store(addr);
        }
        true
    }

    // ------------------------------------------------ more data processing

    /// EXTR/ROR, CLZ, REV*, UDIV/SDIV, UMULH/SMULH, [SU]M{ADD,SUB}L.
    fn dp_extra(&mut self, insn: u32) -> bool {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if insn & 0x7fa0_0000 == 0x1380_0000 {
            // EXTR (N must equal sf; imms < 32 for 32-bit)
            let n = bit(insn, 22);
            let lsb = field(insn, 10, 6);
            if n != sf || (!sf && lsb >= 32) {
                return false;
            }
            let width = if sf { 64 } else { 32 };
            self.wr(rd, |g| {
                if lsb == 0 {
                    g.xr(rm);
                    g.trunc32(sf);
                } else {
                    g.xr(rm);
                    g.trunc32(sf);
                    g.c.i64c(lsb as i64);
                    g.c.i64_shr_u();
                    g.xr(rn);
                    g.c.i64c((width - lsb) as i64);
                    g.c.i64_shl();
                    g.c.i64_or();
                    g.trunc32(sf);
                }
            });
            return true;
        }
        if insn & 0x7fff_c000 == 0x5ac0_0000 {
            // Data-processing (1 source): RBIT/REV16/REV/REV32/CLZ/CLS
            let opc = field(insn, 10, 6);
            match (opc, sf) {
                (0, _) => {
                    // RBIT: bits swapped within each byte (1, 2, 4 at a time), then the bytes
                    // reversed as REV reverses them (within the low word for 32 bits)
                    self.xr(rn);
                    self.c.set(T0);
                    self.swap_units(T0, 1, 0x5555_5555_5555_5555);
                    self.swap_units(T0, 2, 0x3333_3333_3333_3333);
                    self.swap_units(T0, 4, 0x0f0f_0f0f_0f0f_0f0f);
                    self.swap_units(T0, 8, 0x00ff_00ff_00ff_00ff);
                    self.swap_units(T0, 16, 0x0000_ffff_0000_ffff);
                    if sf {
                        self.c.get(T0);
                        self.c.i64c(32);
                        self.c.i64_rotr();
                        self.c.set(T0);
                    }
                    self.wr(rd, |g| {
                        g.c.get(T0);
                        g.trunc32(sf);
                    });
                },
                (5, _) => {
                    // CLS: leading bits equal to the sign bit, the sign bit itself not counted:
                    // CLZ(x ^ (x >> 1, arithmetic)) - 1
                    // (a 32-bit value is sign-extended: 32 more of the same bits in front of it)
                    self.xr(rn);
                    if !sf {
                        self.c.i64_extend32_s();
                    }
                    self.c.set(T0);
                    self.wr(rd, |g| {
                        g.c.get(T0);
                        g.c.get(T0);
                        g.c.i64c(1);
                        g.c.i64_shr_s();
                        g.c.i64_xor();
                        g.c.i64_clz();
                        g.c.i64c(if sf { 1 } else { 33 });
                        g.c.i64_sub();
                    });
                },
                (4, _) => {
                    // CLZ
                    self.wr(rd, |g| {
                        g.xr(rn);
                        if sf {
                            g.c.i64_clz();
                        } else {
                            g.c.i32_wrap_i64();
                            g.c.i32_clz();
                            g.c.i64_extend_i32_u();
                        }
                    });
                },
                (1, _) | (2, _) | (3, true) => {
                    // REV16 (1), REV32 / REV(32-bit) (2), REV (64-bit) (3)
                    self.xr(rn);
                    self.c.set(T0);
                    // swap bytes within 16-bit units
                    self.swap_units(T0, 8, 0x00ff_00ff_00ff_00ff);
                    if opc >= 2 {
                        self.swap_units(T0, 16, 0x0000_ffff_0000_ffff);
                    }
                    if opc == 3 {
                        self.c.get(T0);
                        self.c.i64c(32);
                        self.c.i64_rotr();
                        self.c.set(T0);
                    }
                    self.wr(rd, |g| {
                        g.c.get(T0);
                        g.trunc32(sf);
                    });
                },
                _ => return false,
            }
            return true;
        }
        if insn & 0x1fe0_fc00 == 0x1a00_0000 {
            // ADC / ADCS / SBC / SBCS (NGC, NGCS): Rn + Rm (or ~Rm) + C
            let (sub, set_flags) = (bit(insn, 30), bit(insn, 29));
            let l = *self.l;
            self.xr(rn);
            self.trunc32(sf);
            self.c.set(T0);
            self.xr(rm);
            if sub {
                self.c.i64c(-1);
                self.c.i64_xor();
            }
            self.trunc32(sf);
            self.c.set(T1);
            self.c.i32c(0);
            self.c.i32_load8_u(l.c);
            self.c.i64_extend_i32_u();
            self.c.set(T2);
            // the sum, in 64 bits: for 32-bit operands bit 32 is the carry out
            self.c.get(T0);
            self.c.get(T1);
            self.c.i64_add();
            self.c.get(T2);
            self.c.i64_add();
            self.c.set(T3);
            if set_flags {
                self.c.get(T3);
                self.trunc32(sf);
                self.c.set(T4);
                self.flags_in_memory();
                self.flags_addsub(T0, T1, T4, Some(T3), false, sf);
                if sf {
                    // The carry out of x + y + c: the sum wrapped below x, or equals it with a
                    // carry in (y + c wrapped to 0)
                    self.set_flag(l.c, |g| {
                        g.c.get(T4);
                        g.c.get(T0);
                        g.c.i64_lt_u();
                        g.c.get(T4);
                        g.c.get(T0);
                        g.c.i64_eq();
                        g.c.get(T2);
                        g.c.i32_wrap_i64();
                        g.c.i32_and();
                        g.c.i32_or();
                    });
                }
            }
            self.wr(rd, |g| {
                g.c.get(T3);
                g.trunc32(sf);
            });
            return true;
        }
        if insn & 0x7fe0_f800 == 0x1ac0_0800 {
            // UDIV / SDIV (division by zero gives 0; INT_MIN / -1 wraps)
            let signed = bit(insn, 10);
            self.xr(rn);
            self.ext_operand(sf, signed);
            self.c.set(T0);
            self.xr(rm);
            self.ext_operand(sf, signed);
            self.c.set(T1);
            self.wr(rd, |g| {
                g.c.get(T1);
                g.c.i64_eqz();
                g.c.if_(I64);
                g.c.i64c(0);
                g.c.else_();
                if signed {
                    g.c.get(T1);
                    g.c.i64c(-1);
                    g.c.i64_eq();
                    g.c.if_(I64);
                    g.c.i64c(0);
                    g.c.get(T0);
                    g.c.i64_sub();
                    g.c.else_();
                    g.c.get(T0);
                    g.c.get(T1);
                    g.c.i64_div_s();
                    g.c.end();
                } else {
                    g.c.get(T0);
                    g.c.get(T1);
                    g.c.i64_div_u();
                }
                g.c.end();
                g.trunc32(sf);
            });
            return true;
        }
        if insn & 0xff60_8000 == 0x9b40_0000 && field(insn, 10, 5) == 31 {
            // UMULH (U=1) / SMULH
            let unsigned = bit(insn, 23);
            self.xr(rn);
            self.c.set(T0);
            self.xr(rm);
            self.c.set(T1);
            self.umulh(T0, T1);
            if !unsigned {
                // signed high = unsigned high - (a < 0 ? b : 0) - (b < 0 ? a : 0)
                self.c.get(T1);
                self.c.i64c(0);
                self.c.get(T0);
                self.c.i64c(0);
                self.c.i64_lt_s();
                self.c.select();
                self.c.i64_sub();
                self.c.get(T0);
                self.c.i64c(0);
                self.c.get(T1);
                self.c.i64c(0);
                self.c.i64_lt_s();
                self.c.select();
                self.c.i64_sub();
            }
            self.c.set(T2);
            self.wr(rd, |g| g.c.get(T2));
            return true;
        }
        if insn & 0xff60_0000 == 0x9b20_0000 {
            // SMADDL/SMSUBL (U=0), UMADDL/UMSUBL (U=1): Xa +/- Wn * Wm
            let unsigned = bit(insn, 23);
            let sub = bit(insn, 15);
            let ra = field(insn, 10, 5);
            self.wr(rd, |g| {
                g.xr(ra);
                g.xr(rn);
                g.ext_operand(false, !unsigned);
                g.xr(rm);
                g.ext_operand(false, !unsigned);
                g.c.i64_mul();
                if sub {
                    g.c.i64_sub();
                } else {
                    g.c.i64_add();
                }
            });
            return true;
        }
        false
    }

    /// For 32-bit operations, reduce the i64 on the stack to its low 32 bits,
    /// sign- or zero-extended.
    fn ext_operand(&mut self, sf: bool, signed: bool) {
        if !sf {
            if signed {
                self.c.i64_extend32_s();
            } else {
                self.c.i64c(0xffff_ffff);
                self.c.i64_and();
            }
        }
    }

    /// Push the high 64 bits of the unsigned product of locals a and b.
    /// Uses T2..T4 and DATA as scratch.
    fn umulh(&mut self, a: u32, b: u32) {
        let lo = |g: &mut Self, x: u32| {
            g.c.get(x);
            g.c.i64c(0xffff_ffff);
            g.c.i64_and();
        };
        let hi = |g: &mut Self, x: u32| {
            g.c.get(x);
            g.c.i64c(32);
            g.c.i64_shr_u();
        };
        // T2 = lo(a)*hi(b), T3 = hi(a)*lo(b)
        lo(self, a);
        hi(self, b);
        self.c.i64_mul();
        self.c.set(T2);
        hi(self, a);
        lo(self, b);
        self.c.i64_mul();
        self.c.set(T3);
        // T4 = (lo(a)*lo(b) >> 32) + lo(T2) + lo(T3)   (the middle column)
        lo(self, a);
        lo(self, b);
        self.c.i64_mul();
        self.c.i64c(32);
        self.c.i64_shr_u();
        lo(self, T2);
        self.c.i64_add();
        lo(self, T3);
        self.c.i64_add();
        self.c.set(T4);
        // hi(a)*hi(b) + hi(T2) + hi(T3) + hi(T4)
        hi(self, a);
        hi(self, b);
        self.c.i64_mul();
        hi(self, T2);
        self.c.i64_add();
        hi(self, T3);
        self.c.i64_add();
        hi(self, T4);
        self.c.i64_add();
    }

}

/// Whether the last of a block's instructions is a direct branch to the first.
fn goes_back_to_start(insns: &[u32]) -> bool {
    let Some(&insn) = insns.last() else { return false };
    let back = if insn & 0x7c00_0000 == 0x1400_0000 {
        sext(field(insn, 0, 26) as u64, 26)
    } else if insn & 0x7e00_0000 == 0x3600_0000 {
        sext(field(insn, 5, 14) as u64, 14)
    } else if insn & 0x7e00_0000 == 0x3400_0000 || insn & 0xff00_0010 == 0x5400_0000 {
        sext(field(insn, 5, 19) as u64, 19)
    } else {
        return false;
    };
    back == 1 - insns.len() as i64
}

/// The instructions of the block starting at word `start` of a page.
pub fn block_insns(words: &[u32], start: usize, max: usize) -> &[u32] {
    let mut end = start;
    while end < words.len() && end - start < max {
        let insn = words[end];
        end += 1;
        if ends_block(insn) {
            break;
        }
    }
    &words[start..end]
}

/// Translate the blocks at `entries` (sorted, distinct byte offsets) of the page whose instruction
/// words are `words`: the body of a function `(pc: i64) -> i32` with `LOCALS` (or `LOCALS_REGS`), which
/// the JIT puts in a wasm module (`wasm::module`) or the native JIT compiles directly.
pub fn translate_page_code(
    layout: &Layout,
    words: &[u32],
    entries: &[u16],
    options: Options,
) -> Code {
    let n_entries = entries.len() as u32;
    let mut g = Gen {
        l: layout,
        c: Code::new(),
        off: 0,
        k: 0,
        entries,
        index: 0,
        entry_off: 0,
        depth_top: 0,
        nest: 0,
        self_loop: true,
        options,
        words,
        insns: &[],
        valid: 0,
        base: 0,
        fused: None,
        flags: Flags::Either,
        fp_ok: false,
    };
    // loop $top { block $miss { block $e[N-1] ... { block $e0 { br_table } e0 } ... } miss }
    g.c.loop_(EMPTY);
    g.c.block(EMPTY);
    for _ in 0..n_entries {
        g.c.block(EMPTY);
    }
    let first = entries[0] as u32 / 4;
    let last = entries[entries.len() - 1] as u32 / 4;
    let mut targets = vec![n_entries; (last - first + 1) as usize];
    for (i, &e) in entries.iter().enumerate() {
        targets[(e as u32 / 4 - first) as usize] = i as u32;
    }
    g.c.get(L_PC);
    g.c.i32_wrap_i64();
    g.c.i32c(0xfff);
    g.c.i32_and();
    g.c.i32c(2);
    g.c.i32_shr_u();
    if first != 0 {
        g.c.i32c(first as i32);
        g.c.i32_sub();
    }
    g.c.br_table(&targets, n_entries);
    for (i, &e) in entries.iter().enumerate() {
        g.c.end(); // block $e_i: entry i's code follows
        // loop $self: a branch back to the block's own start (a tight loop) goes here directly,
        // not through $top's dispatch (`goto`)
        g.insns = block_insns(words, e as usize / 4, options.max_block);
        g.self_loop = !options.compact || goes_back_to_start(g.insns);
        if g.self_loop {
            g.c.loop_(EMPTY);
        } else {
            // (V8 looks for an interrupt at the head of every loop)
            g.c.block(EMPTY);
        }
        g.index = i;
        g.entry_off = e as i64;
        g.depth_top = n_entries - i as u32 + 1;
        g.nest = 0;
        g.valid = 0;
        g.fp_ok = false;
        (g.fused, g.flags) = (None, Flags::Either);
        g.base = g.c.depth;
        translate_block(&mut g);
        g.c.end(); // $self (never reached: every block ends in a branch or a return)
    }
    g.c.end(); // $miss: the PC is not an entry of this module
    g.flags = Flags::Either;
    g.flush_flags();
    if layout.jc != 0 {
        g.go_on();
    }
    g.store_pc(|g| g.c.get(L_PC));
    g.c.i32c(STATUS_DONE);
    g.c.ret();
    g.c.end(); // $top
    g.c.i32c(STATUS_DONE);
    g.c
}

fn translate_block(g: &mut Gen) {
    let insns = g.insns;
    let mut n = 0;
    for (k, &insn) in insns.iter().enumerate() {
        g.k = k as u32;
        g.off = 4 * k as i64;
        n = k as u32 + 1;
        // Branches end the block inside `insn()`; system instructions and
        // exception generation go to the interpreter and also end it.
        let start = g.mark();
        if g.insn(insn) {
            if ends_block(insn) {
                return;
            }
        } else {
            g.rewind(start);
            g.interp(insn);
            if ends_block(insn) {
                // Interpreted control flow fell through: continue after it
                let off = g.off + 4;
                g.goto(off, n);
                return;
            }
        }
    }
    let off = 4 * n as i64;
    g.goto(off, n);
}
