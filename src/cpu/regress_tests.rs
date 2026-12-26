//! Regression tests of what a review found: TLBI and pointer tags, the ordering and atomicity
//! guests rely on between CPUs, faulting cache maintenance, and table walks.
//!
//! The tests of several CPUs run them on threads. On a host with one core they pass whatever the
//! code does; on more they failed by thousands before the fixes.

use std::sync::Arc;

use super::{Cpu, Exit, StopReason};
use crate::board::Host;
use crate::smp::Machine;

#[derive(Default)]
struct TestHost {
    mmio_reads: u32,
}

impl Host for TestHost {
    fn mmio_read(&mut self, _: u64, _: u32) -> Option<u64> {
        self.mmio_reads += 1;
        Some(0)
    }
    fn mmio_write(&mut self, _: u64, _: u32, _: u64) -> bool {
        false
    }
    fn now_ns(&mut self) -> u64 {
        0
    }
    fn wall_clock_secs(&mut self) -> u64 {
        0
    }
}

type C = Cpu<TestHost>;

/// T0SZ 25 (39-bit VAs, walked from level 1), 4 KiB granules.
const TCR: u64 = 25 | (25 << 16) | (2 << 30);
const TBI0: u64 = 1 << 37;
const TABLE: u64 = 0x10_0000;
const CODE: u64 = 0x1000;
const AF: u64 = 1 << 10;

fn put(c: &C, at: u64, v: u64) {
    assert!(c.mem.write(at, &v.to_le_bytes()));
}

fn program(m: &Machine, at: u64, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        assert!(m.mem.write(at + 4 * i as u64, &w.to_le_bytes()));
    }
}

fn mmu_on(c: &mut C, tcr: u64) {
    c.sys.tcr = tcr;
    c.sys.ttbr0 = TABLE;
    c.sys.sctlr |= 1;
    c.tlb_flush();
}

/// The first GiB of VAs on itself, EL1's to read, write and execute.
fn identity(c: &mut C, tcr: u64) {
    put(c, TABLE, 1 | AF);
    mmu_on(c, tcr);
}

// ------------------------------------------------------------- TLBI and pointer tags

#[test]
fn tlbi_by_va_drops_fast_entries_of_tagged_pointers() {
    const VA: u64 = 0x4000_1000;
    const TAGGED: u64 = VA | 0x5a << 56;
    // A page: valid, accessed, AP = 01, not global
    const PAGE: u64 = 3 | AF | (1 << 6) | (1 << 11);
    let mut c = C::new(16 << 20, TestHost::default());
    let pte = TABLE + 0x2000 + 8 * ((VA >> 12) & 0x1ff);
    put(&c, TABLE + 8 * (VA >> 30), (TABLE + 0x1000) | 3);
    put(
        &c,
        TABLE + 0x1000 + 8 * ((VA >> 21) & 0x1ff),
        (TABLE + 0x2000) | 3,
    );
    put(&c, pte, 0x20_0000 | PAGE);
    put(&c, 0x20_0000, 0xaaaa);
    put(&c, 0x30_0000, 0xbbbb);
    mmu_on(&mut c, TCR | TBI0);
    // Only the tagged address: an untagged access would take over its slot
    assert_eq!(c.read(TAGGED, 8, false).ok(), Some(0xaaaa));
    assert!(c.write(TAGGED + 8, 8, 1, false).is_ok());

    put(&c, pte, 0x30_0000 | PAGE);
    c.tlb_flush_page(VA >> 12);
    assert!(c.write(TAGGED + 8, 8, 2, false).is_ok());
    assert_eq!(
        c.mem.load(0x30_0008, 8),
        2,
        "the write goes to the new page"
    );
    assert_eq!(c.mem.load(0x20_0008, 8), 1, "not to the old one");
    assert_eq!(c.read(TAGGED, 8, false).ok(), Some(0xbbbb));

    put(&c, pte, 0);
    c.tlb_flush_page(VA >> 12);
    assert!(c.read(TAGGED, 8, false).is_err());
    assert!(c.write(TAGGED, 8, 3, false).is_err());
}

#[test]
fn branches_to_tagged_addresses_go_to_the_clean_ones() {
    // blr x1; subs x11, x11, #1; b.ne .-8; hlt #1
    const CALLER: [u32; 4] = [0xd63f_0020, 0xf100_056b, 0x54ff_ffc1, 0xd440_0020];
    // adr x2, .; mov x3, x30; ret
    const TARGET: [u32; 3] = [0x1000_0002, 0xaa1e_03e3, 0xd65f_03c0];
    const AT: u64 = 0x3000;
    for jit in [false, true] {
        let mut c = C::new(16 << 20, TestHost::default());
        program(&c.machine, CODE, &CALLER);
        program(&c.machine, AT, &TARGET);
        identity(&mut c, TCR | TBI0);
        enable(&mut c, jit);
        c.pc = CODE;
        c.x[1] = AT | 0x5a << 56;
        c.x[11] = 20_000;
        c.trap_undefined = true; // a lost branch stops rather than spins
        assert_eq!(run(&mut c), StopReason::Halt(1), "jit={jit}");
        assert_eq!((c.x[2], c.x[3]), (AT, CODE + 4), "jit={jit}");

        // Without TBI the tag is part of the address, which is no address
        c.sys.vbar = 0x8000;
        c.sys.tcr = TCR;
        c.tlb_flush();
        c.pc = CODE;
        c.x[11] = 1;
        let _ = c.step();
        let _ = c.step();
        assert_eq!(c.sys.esr >> 26, crate::cpu::ec::IABT_CUR as u64);
        assert_eq!(c.sys.far, AT | 0x5a << 56);
    }
}

// ------------------------------------------------------------- code that goes from module to module

/// blr x1; subs x11, x11, #1; b.ne .-8; hlt #1
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
const CALLS: [u32; 4] = [0xd63f_0020, 0xf100_056b, 0x54ff_ffc1, 0xd440_0020];
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
const RET: u32 = 0xd65f_03c0;

/// `CALLS` at CODE, `n` times round, until what it runs is compiled and goes on by itself.
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn calls(c: &mut C, n: u64) {
    c.pc = CODE;
    c.x[11] = n;
    c.jit_entry = true;
    assert_eq!(run(c), StopReason::Halt(1));
    c.wait_native_jit();
}

/// A machine that ran `CALLS` into the page at VA 0x4000_5000, mapped to 0x20_0000, until both pages
/// were compiled and called each other without the run loop. Its PTE is at the address returned.
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn linked() -> Option<(C, u64, u64)> {
    // (not in the jump cache entry of CODE, which would drop it each time)
    const VA: u64 = 0x4000_5000;
    assert_ne!(crate::jit::gen::jc_index(VA, 4096), crate::jit::gen::jc_index(CODE, 4096));
    let mut c = C::new(16 << 20, TestHost::default());
    // The first GiB on itself; VA's page: valid, accessed, not global
    put(&c, TABLE, 1 | AF);
    put(&c, TABLE + 8 * (VA >> 30), (TABLE + 0x1000) | 3);
    put(&c, TABLE + 0x1000 + 8 * ((VA >> 21) & 0x1ff), (TABLE + 0x2000) | 3);
    let pte = TABLE + 0x2000 + 8 * ((VA >> 12) & 0x1ff);
    put(&c, pte, 0x20_0000 | 3 | AF | 1 << 11);
    mmu_on(&mut c, TCR);
    program(&c.machine, CODE, &CALLS);
    program(&c.machine, 0x20_0000, &[0xd280_0022, RET]); // mov x2, #1
    program(&c.machine, 0x30_0000, &[0xd280_0042, RET]); // mov x2, #2
    if !c.enable_native_jit() {
        return None;
    }
    c.jit.threshold = 4;
    c.x[1] = VA;
    for _ in 0..4 {
        calls(&mut c, 100);
    }
    let runs = c.jit.block_runs;
    calls(&mut c, 100);
    assert!(c.jit.block_runs - runs < 20, "{} runs: not linked", c.jit.block_runs - runs);
    assert_eq!(c.x[2], 1);
    Some((c, VA, pte))
}

/// What compiled code goes on in is what its address translates to now, not what it did.
#[test]
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn linked_code_goes_where_the_address_is_mapped_now() {
    let Some((mut c, va, pte)) = linked() else { return };
    // Mapped to the other page
    put(&c, pte, 0x30_0000 | 3 | AF | 1 << 11);
    c.tlb_flush_page(va >> 12);
    calls(&mut c, 1);
    assert_eq!(c.x[2], 2);
    for _ in 0..4 {
        calls(&mut c, 100);
    }
    assert_eq!(c.x[2], 2);
    // Another address space, whose tables have the first page there
    put(&c, pte, 0x20_0000 | 3 | AF | 1 << 11);
    c.tlb_flush();
    calls(&mut c, 100);
    assert_eq!(c.x[2], 1);
    // Mapped nowhere: a fault
    put(&c, pte, 0);
    c.tlb_flush_page(va >> 12);
    c.sys.vbar = 0x8000;
    program(&c.machine, 0x8200, &[0xd440_0040]); // hlt #2
    (c.pc, c.x[11], c.jit_entry) = (CODE, 3, true);
    assert_eq!(run(&mut c), StopReason::Halt(2));
    assert_eq!((c.sys.esr >> 26, c.sys.far), (crate::cpu::ec::IABT_CUR as u64, va));
}

/// With `Jit::merge`, a page whose code gets hot bit by bit has one module, and else several for a while.
#[test]
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn a_page_that_gets_hot_bit_by_bit_is_merged_into_one_module() {
    const PAGE: u64 = 0x3000;
    for merge in [true, false] {
        let mut c = C::new(16 << 20, TestHost::default());
        program(&c.machine, CODE, &CALLS);
        for i in 0..3 {
            // mov x2, #i; ret
            program(&c.machine, PAGE + 0x100 * i, &[0xd280_0002 | (i as u32) << 5, RET]);
        }
        if !c.enable_native_jit() {
            return;
        }
        (c.jit.threshold, c.jit.merge) = (4, merge);
        for i in 0..3 {
            c.x[1] = PAGE + 0x100 * i;
            for _ in 0..4 {
                calls(&mut c, 100);
                assert_eq!(c.x[2], i, "merge={merge}");
            }
        }
        // (the caller's page has one as well)
        assert_eq!(c.jit.modules() == 2, merge, "{} modules", c.jit.modules());
        // What was compiled first still runs
        c.x[1] = PAGE;
        calls(&mut c, 100);
        assert_eq!(c.x[2], 0, "merge={merge}");
    }
}

/// Two hot entries that share one place in the lookup table (and in the jump cache) both run compiled:
/// each takes it from the other, and is found again.
#[test]
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn entries_that_share_a_lookup_entry_both_run_compiled() {
    use crate::jit::{gen::jc_index, hash, Jit};
    const A: u64 = 0x20_0000;
    // blr x1; blr x3; subs x11, x11, #1; b.ne .-12; hlt #1
    const BOTH: [u32; 5] = [0xd63f_0020, 0xd63f_0060, 0xf100_056b, 0x54ff_ffa1, 0xd440_0020];
    for large in [false, true] {
        let mut c = C::new(16 << 20, TestHost::default());
        let at = |pa: u64| (hash(Jit::key(pa, 1, true), 1 << 17), jc_index(pa, 1 << 15));
        let b = (A + 0x1000..15 << 20).step_by(4).find(|&b| at(b) == at(A)).unwrap();
        program(&c.machine, CODE, &BOTH);
        program(&c.machine, A, &[0x9100_0442, RET]); // add x2, x2, #1; ret
        program(&c.machine, b, &[0x9100_0842, RET]); // add x2, x2, #2; ret
        if !c.enable_native_jit() {
            return;
        }
        c.jit.set_large_tables(large);
        c.jit.threshold = 4;
        (c.x[1], c.x[3]) = (A, b);
        for _ in 0..6 {
            calls(&mut c, 100);
        }
        let (all, compiled) = (c.insn_count, c.jit.block_insns);
        c.x[2] = 0;
        calls(&mut c, 10_000);
        assert_eq!(c.x[2], 30_000, "large={large}");
        let interpreted = (c.insn_count - all) - (c.jit.block_insns - compiled);
        assert!(interpreted < 1_000, "large={large}: {interpreted} instructions interpreted");
    }
}

/// Nor does it go on in code that was rewritten since.
#[test]
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn linked_code_goes_on_in_what_was_written_last() {
    let Some((mut c, _, _)) = linked() else { return };
    program(&c.machine, 0x20_0000, &[0xd280_0062]); // mov x2, #3
    c.jit.code_written(0x20_0000, 4);
    calls(&mut c, 1);
    assert_eq!(c.x[2], 3);
    for _ in 0..4 {
        calls(&mut c, 100);
        assert_eq!(c.x[2], 3);
    }
}

/// EL1's code is not found from EL0, in particular through an address with the low bits set, which a
/// cache of code tagged with them and the exception level would take for one of EL1's.
#[test]
#[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
fn linked_code_of_el1_is_not_reached_from_el0() {
    const AT: u64 = 0x3000;
    let mut c = C::new(16 << 20, TestHost::default());
    program(&c.machine, CODE, &CALLS);
    // mrs x2, TPIDR_EL1, which EL0 can't; ret
    program(&c.machine, AT, &[0xd538_d082, RET]);
    program(&c.machine, 0x4000, &[0x9100_0442, RET]); // add x2, x2, #1; ret
    if !c.enable_native_jit() {
        return;
    }
    c.jit.threshold = 4;
    c.sys.tpidr_el1 = 0x5ec2e7;
    c.x[1] = AT;
    for _ in 0..4 {
        calls(&mut c, 100);
    }
    assert_eq!(c.x[2], 0x5ec2e7);
    let el0 = |c: &mut C| (c.el, c.spsel) = (0, false);
    for low in 0..4 {
        // The caller compiled and linked at EL0
        c.x[1] = 0x4000;
        c.sys.vbar = 0x8000;
        for _ in 0..4 {
            el0(&mut c);
            calls(&mut c, 100);
        }
        // Then what it may not run, or may not even go to
        el0(&mut c);
        (c.x[1], c.x[2]) = (AT | low, 0);
        program(&c.machine, 0x8400, &[0xd440_0040]); // hlt #2
        (c.pc, c.x[11], c.jit_entry) = (CODE, 3, true);
        assert_eq!(run(&mut c), StopReason::Halt(2), "low bits {low}");
        let ec = if low == 0 { crate::cpu::ec::UNKNOWN } else { crate::cpu::ec::PC_ALIGN };
        assert_eq!((c.sys.esr >> 26, c.sys.elr), (ec as u64, AT | low), "low bits {low}");
        assert_eq!(c.x[2], 0, "low bits {low}");
    }
}

// ------------------------------------------------------------- walks

#[test]
fn a_walk_of_tables_outside_ram_reads_no_device() {
    let mut c = C::new(16 << 20, TestHost::default());
    mmu_on(&mut c, TCR);
    c.sys.ttbr0 = 0x4000_0000; // past RAM: the host's device
    assert!(c.read(0x1000, 8, false).is_err());
    assert_eq!(c.host.mmio_reads, 0);
}

// ------------------------------------------------------------- cache maintenance

#[test]
fn ic_ivau_of_an_address_that_does_not_translate_faults() {
    const IC_IVAU_X0: u32 = 0xd50b_7520;
    let m = Arc::new(Machine::new(16 << 20, 2));
    let mut c = C::new_smp(m.clone(), 0, TestHost::default());
    program(&m, CODE, &[IC_IVAU_X0]);
    // The second GiB: the first again, its access flag clear
    put(&c, TABLE + 8, 1);
    identity(&mut c, TCR);
    c.sys.vbar = 0x8000;
    // (address, fault status: translation and access flag faults at level 1)
    for (va, fsc) in [(0x8000_0000u64, 0x05), (0x4000_0000, 0x09)] {
        c.el = 1;
        c.pc = CODE;
        c.x[0] = va;
        let _ = c.step();
        assert_eq!(c.sys.esr >> 26, crate::cpu::ec::DABT_CUR as u64, "{va:#x}");
        // CM and WnR, as cache maintenance by VA
        assert_eq!(c.sys.esr & 0x1ff_ffff, fsc | 1 << 8 | 1 << 6, "{va:#x}");
        assert_eq!((c.sys.far, c.sys.elr, c.pc), (va, CODE, 0x8200));
    }
    // A mapped one does not
    c.pc = CODE;
    c.x[0] = CODE;
    assert!(c.step().is_ok());
    assert_eq!(c.pc, CODE + 4);
}

/// Whether IC IVAU of an address EL0 may not read faults is the implementation's to choose, and
/// the ones Linux and its programs know do not: code may be execute-only.
#[test]
fn ic_ivau_of_a_page_el0_may_not_read_does_not_fault() {
    const IC_IVAU_X0: u32 = 0xd50b_7520;
    const EL0: u64 = 1 << 6;
    let m = Arc::new(Machine::new(16 << 20, 2));
    let mut c = C::new_smp(m.clone(), 0, TestHost::default());
    program(&m, CODE, &[IC_IVAU_X0]);
    identity(&mut c, TCR);
    // The first GiB EL0's to run, and at the second GiB again, for EL0 to execute but not to read
    put(&c, TABLE, 1 | AF | EL0);
    put(&c, TABLE + 8, 1 | AF);
    c.tlb_flush();
    c.sys.sctlr |= 1 << 26; // UCI
    c.sys.vbar = 0x8000;
    for va in [0x4000_0000 + CODE, CODE] {
        c.el = 0;
        c.pc = CODE;
        c.x[0] = va;
        let held = &m.code_pages[(CODE >> 12) as usize];
        held.store(1, std::sync::atomic::Ordering::Relaxed);
        assert!(c.step().is_ok());
        assert_eq!((c.pc, c.el, c.sys.esr), (CODE + 4, 0, 0), "{va:#x}");
        // and the invalidation was made
        assert_eq!(held.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}

// ------------------------------------------------------------- between CPUs

fn enable(c: &mut C, jit: bool) {
    #[cfg(all(not(target_arch = "wasm32"), feature = "native-jit"))]
    if jit {
        c.enable_native_jit();
    }
    let _ = (c, jit);
}

fn run(c: &mut C) -> StopReason {
    loop {
        match c.run(1_000_000) {
            Exit::Budget => {},
            Exit::Stop(r) => return r,
            e => panic!("{e:?}"),
        }
    }
}

/// Two CPUs of `m`, on threads of their own, each set up by `set` and run until it halts.
fn two_cpus(m: &Arc<Machine>, jit: bool, set: impl Fn(usize, &mut C)) {
    let cpus: Vec<C> = (0..2)
        .map(|i| C::new_smp(m.clone(), i, TestHost::default()))
        .collect();
    m.power_on(1);
    let threads: Vec<_> = cpus
        .into_iter()
        .enumerate()
        .map(|(i, mut c)| {
            c.timers = false;
            set(i, &mut c);
            std::thread::spawn(move || {
                enable(&mut c, jit);
                assert_eq!(run(&mut c), StopReason::Halt(1));
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// Dekker's: each CPU store-releases its own flag and load-acquires the other's, round after
/// round, the two starting each round together. Arm never lets both miss the other's store.
fn both_miss(load_acquire: u32, jit: bool) -> u64 {
    const ROUNDS: u64 = 100_000;
    #[rustfmt::skip]
    let code = [
        0x5280_0026,  // mov w6, #1
        0x5280_0049,  // mov w9, #2
        0xb8e6_00ea,  // loop: ldaddal w6, w10, [x7]
        0xb940_00ea,  // wait: ldr w10, [x7]
        0x6b09_015f,  //       cmp w10, w9
        0x54ff_ffcb,  //       b.lt wait
        0x889f_fc06,  // stlr w6, [x0]
        load_acquire, // ldar/ldaxr w5, [x1]
        0xb800_4445,  // str w5, [x2], #4
        0x9101_0000,  // add x0, x0, #64
        0x9101_0021,  // add x1, x1, #64
        0x1100_0929,  // add w9, w9, #2
        0x7100_056b,  // subs w11, w11, #1
        0x54ff_fea1,  // b.ne loop
        0xd440_0020,  // hlt #1
    ];
    let (a, b, seen_a, seen_b, barrier) =
        (0x100_0000, 0x180_0000, 0x200_0000, 0x210_0000, 0x220_0000);
    let m = Arc::new(Machine::new(48 << 20, 2));
    program(&m, CODE, &code);
    two_cpus(&m, jit, |i, c| {
        let (mine, other, seen) = if i == 0 { (a, b, seen_a) } else { (b, a, seen_b) };
        c.pc = CODE;
        c.x[0] = mine;
        c.x[1] = other;
        c.x[2] = seen;
        c.x[7] = barrier;
        c.x[11] = ROUNDS;
    });
    (0..ROUNDS)
        .filter(|i| m.mem.load(seen_a + 4 * i, 4) == 0 && m.mem.load(seen_b + 4 * i, 4) == 0)
        .count() as u64
}

#[test]
fn a_load_acquire_is_not_reordered_with_an_earlier_store_release() {
    const LDAR_W5_X1: u32 = 0x88df_fc25;
    const LDAXR_W5_X1: u32 = 0x885f_fc25;
    for jit in [false, true] {
        assert_eq!(both_miss(LDAR_W5_X1, jit), 0, "stlr; ldar, jit={jit}");
        assert_eq!(both_miss(LDAXR_W5_X1, jit), 0, "stlr; ldaxr, jit={jit}");
    }
}

/// The same with atomics that acquire: the store-release is before what they read, too.
#[test]
fn an_acquiring_atomic_is_not_reordered_with_an_earlier_store_release() {
    // CASA's compare value is w5: what an earlier round read, mostly not what is there
    #[rustfmt::skip]
    let atomics = [
        ("ldaddal wzr, w5, [x1]", 0xb8ff_0025),
        ("ldadda wzr, w5, [x1]", 0xb8bf_0025),
        ("casal w5, wzr, [x1]", 0x88e5_fc3f),
        ("casa w5, wzr, [x1]", 0x88e5_7c3f),
    ];
    for jit in [false, true] {
        for (name, insn) in atomics {
            assert_eq!(both_miss(insn, jit), 0, "stlr; {name}, jit={jit}");
        }
    }
}

/// CPU 0 counts in the high half of 16 bytes with `pair`, a loop of `x11` rounds that leaves the
/// low half as it found it, while CPU 1 counts in the low half with LDADD: no count may be lost.
fn pairs_and_adds(pair: &[u32]) {
    const ROUNDS: u64 = 200_000;
    const AT: u64 = 0x10_0000;
    // ldadd x6, x10, [x7]; subs x11, x11, #1; b.ne .-8; hlt #1
    let adds = [0xf826_00ea, 0xf100_056b, 0x54ff_ffc1, 0xd440_0020];
    let m = Arc::new(Machine::new(16 << 20, 2));
    program(&m, CODE, pair);
    program(&m, CODE + 0x1000, &adds);
    two_cpus(&m, false, |i, c| {
        c.pc = CODE + 0x1000 * i as u64;
        c.x[6] = 1;
        c.x[7] = AT;
        c.x[11] = ROUNDS;
    });
    assert_eq!(m.mem.load(AT, 8), ROUNDS, "LDADDs lost");
    // CASP fails, and counts nothing, when an LDADD got in between: at most ROUNDS
    let high = m.mem.load(AT + 8, 8);
    assert!(high > 0 && high <= ROUNDS, "{high}");
}

#[test]
fn casp_is_atomic_against_other_atomics() {
    // ldp x2, x3, [x7]; mov x4, x2; add x5, x3, #1; casp x2, x3, x4, x5, [x7];
    // subs x11, x11, #1; b.ne .-20; hlt #1
    pairs_and_adds(&[
        0xa940_0ce2,
        0xaa02_03e4,
        0x9100_0465,
        0x4822_7ce4,
        0xf100_056b,
        0x54ff_ff61,
        0xd440_0020,
    ]);
}

#[test]
fn stxp_is_atomic_against_other_atomics() {
    // ldxp x2, x3, [x7]; add x3, x3, #1; stxp w4, x2, x3, [x7]; cbnz w4, .-12;
    // subs x11, x11, #1; b.ne .-20; hlt #1
    pairs_and_adds(&[
        0xc87f_0ce2,
        0x9100_0463,
        0xc824_0ce2,
        0x35ff_ffa4,
        0xf100_056b,
        0x54ff_ff61,
        0xd440_0020,
    ]);
}

#[test]
fn the_16_byte_compare_and_swap_returns_what_was_there() {
    let ram = crate::ram::Ram::zeroed(4096);
    if !crate::ram::has_cas128() {
        return assert_eq!(ram.cmpxchg128(0, 0, 1), None);
    }
    let v = 7u128 << 64 | 9;
    assert_eq!(ram.cmpxchg128(16, 0, v), Some(0));
    assert_eq!((ram.load(16, 8), ram.load(24, 8)), (9, 7));
    assert_eq!(
        ram.cmpxchg128(16, 0, 1),
        Some(v),
        "no match: nothing stored"
    );
    assert_eq!(ram.cmpxchg128(16, v, 1), Some(v));
    assert_eq!(ram.load(16, 8), 1);
    assert_eq!(ram.cmpxchg128(8, 0, 1), None, "unaligned");
    assert_eq!(ram.cmpxchg128(4096, 0, 1), None, "past RAM");
}

/// CPU 1 patches an instruction (a NOP and a branch over the next two, by turns: what may be
/// patched while it runs) and invalidates it, as CPU 0 decodes its page anew. Once both are done,
/// CPU 0 runs what was written.
#[test]
fn an_instruction_patched_as_another_cpu_decodes_it_is_not_missed() {
    const ROUNDS: u64 = 200_000;
    const PATCHED: u64 = 0x5000;
    const NOP: u32 = 0xd503_201f;
    const B_12: u32 = 0x1400_0003;
    const STALE: u64 = 0x20_0000;
    // The two meet: ldaddal x6, x10, [x7]; ldr x10, [x7]; cmp x10, x9; b.lt .-8; add x9, x9, #2
    const MEET: [u32; 5] = [0xf8e6_00ea, 0xf940_00ea, 0xeb09_015f, 0x54ff_ffcb, 0x9100_0929];
    const BLR_X0: u32 = 0xd63f_0000;
    const IC_IVAU_X0: u32 = 0xd50b_7520;
    const DSB_ISH: u32 = 0xd503_3b9f;
    const ISB: u32 = 0xd503_3fdf;
    let mut reader = vec![IC_IVAU_X0, DSB_ISH, ISB];
    reader.extend(MEET);
    reader.push(BLR_X0);
    reader.extend(MEET);
    reader.extend([ISB, BLR_X0]);
    // cmp x5, x12; cinc x13, x13, ne; eor x12, x12, #3; subs x11, x11, #1; b.ne reader;
    // str x13, [x2]; hlt #1
    reader.extend([
        0xeb0c_00bf, 0x9a8d_05ad, 0xd240_058c, 0xf100_056b, 0x54ff_fd81, 0xf900_004d, 0xd440_0020,
    ]);
    let mut writer = MEET.to_vec();
    // A little later each round: and x14, x11, #63; subs x14, x14, #1; b.pl .-4
    writer.extend([0x9240_156e, 0xf100_05ce, 0x54ff_ffe5]);
    // str w3, [x0]; dsb ish; ic ivau, x0; dsb ish; eor w3, w3, w4
    writer.extend([0xb900_0003, DSB_ISH, IC_IVAU_X0, DSB_ISH, 0x4a04_0063]);
    writer.extend(MEET);
    // subs x11, x11, #1; b.ne writer; hlt #1
    writer.extend([0xf100_056b, 0x54ff_fda1, 0xd440_0020]);
    let m = Arc::new(Machine::new(16 << 20, 2));
    program(&m, CODE, &reader);
    program(&m, CODE + 0x1000, &writer);
    // nop; mov x5, #1; ret; mov x5, #2; ret
    program(&m, PATCHED, &[NOP, 0xd280_0025, 0xd65f_03c0, 0xd280_0045, 0xd65f_03c0]);
    two_cpus(&m, false, |i, c| {
        c.pc = CODE + 0x1000 * i as u64;
        c.x[0] = PATCHED;
        c.x[2] = STALE;
        c.x[3] = B_12 as u64;
        c.x[4] = (B_12 ^ NOP) as u64;
        c.x[6] = 1;
        c.x[7] = 0x21_0000;
        c.x[9] = 2;
        c.x[11] = ROUNDS;
        c.x[12] = 2;
    });
    assert_eq!(m.mem.load(STALE, 8), 0, "ran the instruction before the patch");
}
