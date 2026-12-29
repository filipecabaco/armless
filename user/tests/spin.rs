//! Threads that wait for each other in a loop of YIELDs, on one CPU: the wait is over only when
//! what is waited for has run, so the loop gives way rather than run its slice out.

mod prog;

use std::time::{Duration, Instant};

use armless::vm::{Config, Vm};
use armless_user::{Process, Status};
use prog::*;

const SHARED: u64 = 0x5000_0000;
/// How often the word changes hands, two at a time
const TURNS: u32 = 4000;

/// Whose turn it is, a word: waits for `first`, gives the word on, and again two turns later.
fn take_turns(p: &mut Prog, first: u64) {
    p.li(19, SHARED);
    p.li(20, first);
    p.code.extend([
        0x88df_fe60,                    // spin: ldar w0, [x19]
        0x6b14_001f,                    // cmp w0, w20
        0x5400_0060,                    // b.eq go
        0xd503_203f,                    // yield
        0x17ff_fffc,                    // b spin
        0x1100_0680,                    // go: add w0, w20, #1
        0x889f_fe60,                    // stlr w0, [x19]
        0x1100_0a94,                    // add w20, w20, #2
        0x7100_029f | TURNS << 10,      // cmp w20, #TURNS
        0x54ff_fee3,                    // b.lo spin
    ]);
}

fn start(p: Prog) -> (Vm<armless::platform::NativePlatform>, Process) {
    let config = Config {
        memory_size: 128 << 20,
        cpus: 1,
        devices: armless::dev::DeviceConfig {
            console: false,
            ..Default::default()
        },
    };
    let mut vm = armless::runner::new_vm(config).unwrap().0;
    let process = Process::exec_bytes(&mut vm.cpus[0], None, &p.elf(), &["spin".into()], &[]).unwrap();
    (vm, process)
}

fn shared_page() -> Prog {
    let mut p = Prog::default();
    // mmap(SHARED, a page, read and write, shared and anonymous and fixed)
    p.sys(222, &[I(SHARED), I(0x1000), I(3), I(0x31), I(u64::MAX), I(0)]).expect_wide(SHARED);
    p
}

#[test]
fn processes_that_spin_for_each_other_take_turns() {
    let mut p = shared_page();
    let at = p.fork();
    take_turns(&mut p, 1);
    p.parent(at);
    take_turns(&mut p, 0);
    let (mut vm, mut process) = start(p);
    let begun = Instant::now();
    let status = loop {
        match process.run(&mut vm.cpus[0], Duration::from_millis(50)) {
            Status::Running => assert!(begun.elapsed() < Duration::from_secs(20), "still running"),
            s => break s,
        }
    };
    assert!(matches!(status, Status::Exited(0)), "{status:?}");
    // A slice each (2^20 instructions) would be 4 thousand million
    let insns = vm.cpus[0].insn_count;
    assert!(insns < TURNS as u64 * 5000, "{insns} instructions");
}

#[test]
fn a_program_that_only_spins_gives_the_host_its_turn() {
    let mut p = shared_page();
    take_turns(&mut p, 1); // (the word is 0, and stays so)
    let (mut vm, mut process) = start(p);
    let begun = Instant::now();
    for _ in 0..20 {
        let status = process.run(&mut vm.cpus[0], Duration::from_secs(5));
        assert!(matches!(status, Status::Running), "{status:?}");
    }
    assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
}
