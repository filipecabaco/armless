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
