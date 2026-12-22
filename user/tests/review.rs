//! What a program can do with its system calls to the host that answers them: its epolls, its
//! mapped files, files it removes while it holds them, what it makes the host queue, and numbers
//! chosen to overflow the host's arithmetic (which panics in a build with overflow checks).

mod prog;

use std::time::Duration;

use armless::vm::{Config, Vm};
use armless_user::{Process, Status};
use prog::{ok, run, start, Prog, BASE, CODE, D, DATA, I, W, X};

type Machine = Vm<armless::platform::NativePlatform>;

const EAGAIN: i64 = -11;
const ENOENT: i64 = -2;
const EFAULT: i64 = -14;
const EEXIST: i64 = -17;
const EINVAL: i64 = -22;
const EFBIG: i64 = -27;
const ELOOP: i64 = -40;
const ENOBUFS: i64 = -105;

const AT_FDCWD: u64 = -100i64 as u64;
const O_CREAT_RDWR: u64 = 0x42;
const ADD: u64 = 1;
const DEL: u64 = 2;
const MOD: u64 = 3;
const RW: u64 = 3;
const SHARED_FIXED: u64 = 0x11;
const PRIVATE_FIXED: u64 = 0x12;
const MAP: u64 = 0x1000_0000;
const MAP2: u64 = 0x2000_0000;

/// A machine with an empty filesystem
fn machine() -> Machine {
    machine_of(1, br#"{"version":3,"fsroot":[]}"#)
}

/// A machine of `cpus` CPUs with the filesystem `tree`
fn machine_of(cpus: usize, tree: &[u8]) -> Machine {
    let config = Config {
        memory_size: 128 << 20,
        cpus,
        devices: armless::dev::DeviceConfig {
            console: false,
            net: true,
            fs_tag: Some("host9p".into()),
            ..Default::default()
        },
    };
    let vm = armless::runner::new_vm(config).unwrap().0;
    vm.board.load_filesystem(tree).unwrap();
    vm
}

fn go(p: Prog) -> (Vec<u8>, Status) {
    let mut vm = machine();
    let mut proc = start(&mut vm, p);
    run(&mut proc, &mut vm)
}

/// struct epoll_event: the events, and the data
fn event(events: u32, data: u64) -> Vec<u8> {
    let mut b = events.to_le_bytes().to_vec();
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&data.to_le_bytes());
    b
}

/// openat(AT_FDCWD, the path at `off`, O_CREAT | O_RDWR, 0644)
fn open(p: &mut Prog, off: u32, path: &str, fd: i64) {
    p.put(off, format!("{path}\0").as_bytes());
    p.sys(56, &[I(AT_FDCWD), D(off), I(O_CREAT_RDWR), I(0o644)]).expect(fd);
}

/// mmap(at, len, PROT_READ | PROT_WRITE, flags, fd, off)
fn map(p: &mut Prog, at: u64, len: u64, flags: u64, fd: u64) {
    p.sys(222, &[I(at), I(len), I(RW), I(flags), I(fd), I(0)]).expect_wide(at);
}

#[test]
fn an_epoll_cannot_watch_itself_or_one_that_watches_it() {
    let mut p = Prog::default();
    p.put(0x100, &event(1, 7));
    for fd in 3..10 {
        p.sys(20, &[I(0)]).expect(fd);
    }
    p.sys(21, &[I(3), I(ADD), I(3), D(0x100)]).expect(EINVAL);
    p.sys(21, &[I(3), I(ADD), I(4), D(0x100)]).expect(0);
    p.sys(21, &[I(4), I(ADD), I(3), D(0x100)]).expect(ELOOP);
    // Through a duplicate of itself too
    p.sys(23, &[I(3)]).expect(10);
    p.sys(21, &[I(3), I(ADD), I(10), D(0x100)]).expect(EINVAL);
    // A chain of epolls, only so long
    p.sys(21, &[I(4), I(ADD), I(5), D(0x100)]).expect(0);
    p.sys(21, &[I(5), I(ADD), I(6), D(0x100)]).expect(0);
    p.sys(21, &[I(6), I(ADD), I(7), D(0x100)]).expect(0);
    p.sys(21, &[I(7), I(ADD), I(8), D(0x100)]).expect(ELOOP);
    p.sys(22, &[I(3), D(0x200), I(4), I(0), I(0), I(8)]).expect(0);
    ok(&go(p).1);
}

#[test]
fn epoll_ctl_answers_for_what_is_and_is_not_watched() {
    let mut p = Prog::default();
    p.put(0x100, &event(1, 7));
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(20, &[I(0)]).expect(5);
    p.sys(21, &[I(5), I(MOD), I(3), D(0x100)]).expect(ENOENT);
    p.sys(21, &[I(5), I(DEL), I(3), D(0x100)]).expect(ENOENT);
    p.sys(21, &[I(5), I(ADD), I(3), D(0x100)]).expect(0);
    p.sys(21, &[I(5), I(ADD), I(3), D(0x100)]).expect(EEXIST);
    p.sys(21, &[I(5), I(MOD), I(3), D(0x100)]).expect(0);
    p.sys(21, &[I(5), I(DEL), I(3), D(0x100)]).expect(0);
    ok(&go(p).1);
}

#[test]
fn a_watch_goes_with_the_last_descriptor_of_what_it_watches() {
    let mut p = Prog::default();
    p.put(0x100, &event(1, 7)).put(0x140, b"x");
    p.sys(20, &[I(0)]).expect(3);
    // Held by a duplicate: closing the number watched leaves the watch
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(21, &[I(3), I(ADD), W(0), D(0x100)]).expect(0);
    p.sys(23, &[W(0)]).expect(6);
    p.sys(57, &[W(0)]).expect(0);
    p.sys(64, &[W(4), D(0x140), I(1)]).expect(1);
    p.sys(22, &[I(3), D(0x200), I(4), I(0), I(0), I(8)]).expect(1);
    // The last one gone, its number taken by another pipe: nothing of the old watch
    p.sys(57, &[I(6)]).expect(0);
    p.sys(57, &[W(4)]).expect(0);
    p.sys(59, &[D(8), I(0)]).expect(0);
    p.sys(64, &[W(12), D(0x140), I(1)]).expect(1);
    p.sys(22, &[I(3), D(0x200), I(4), I(0), I(0), I(8)]).expect(0);
    p.sys(21, &[I(3), I(ADD), W(8), D(0x100)]).expect(0);
    ok(&go(p).1);
}

#[test]
fn a_shared_mapping_and_its_file_are_the_same_bytes() {
    let mut p = Prog::default();
    p.put(0x100, b"one").put(0x108, b"two").put(0x110, b"xyz");
    open(&mut p, 0x140, "/f", 3);
    p.sys(46, &[I(3), I(4096)]).expect(0);
    map(&mut p, MAP, 4096, SHARED_FIXED, 3);
    // A write to the file is seen in the mapping
    p.sys(68, &[I(3), D(0x100), I(3), I(0)]).expect(3);
    p.sys(64, &[I(1), I(MAP), I(3)]).expect(3);
    // A store into the mapping (a pipe read into it) is seen by a read of the file
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(64, &[W(4), D(0x108), I(3)]).expect(3);
    p.sys(63, &[W(0), I(MAP + 8), I(3)]).expect(3);
    p.sys(67, &[I(3), D(0x200), I(3), I(8)]).expect(3);
    p.out(0x200, 3);
    // What is written after the store stays when the mapping goes
    p.sys(68, &[I(3), D(0x110), I(3), I(8)]).expect(3);
    p.sys(68, &[I(3), D(0x110), I(3), I(100)]).expect(3);
    p.sys(215, &[I(MAP), I(4096)]).expect(0);
    p.sys(67, &[I(3), D(0x200), I(3), I(8)]).expect(3);
    p.sys(67, &[I(3), D(0x204), I(3), I(100)]).expect(3);
    p.out(0x200, 3).out(0x204, 3);
    let (out, status) = go(p);
    ok(&status);
    assert_eq!(out, b"onetwoxyzxyz");
}

#[test]
fn a_mapping_of_a_file_cut_short_reads_zeros_past_its_end() {
    let mut p = Prog::default();
    p.put(0x100, b"abc");
    open(&mut p, 0x140, "/f", 3);
    p.sys(46, &[I(3), I(4096)]).expect(0);
    p.sys(68, &[I(3), D(0x100), I(3), I(10)]).expect(3);
    map(&mut p, MAP, 4096, SHARED_FIXED, 3);
    p.sys(64, &[I(1), I(MAP + 10), I(3)]).expect(3);
    p.sys(46, &[I(3), I(0)]).expect(0);
    p.sys(46, &[I(3), I(4096)]).expect(0);
    p.sys(64, &[I(1), I(MAP + 10), I(3)]).expect(3);
    let (out, status) = go(p);
    ok(&status);
    assert_eq!(out, b"abc\0\0\0");
}

/// What a mapping of a removed file holds is not the next file's, and the other way around
fn removed_and_mapped(flags: u64) {
    let mut p = Prog::default();
    p.put(0x100, b"AAAA").put(0x108, b"BBBB").put(0x110, b"CC");
    open(&mut p, 0x140, "/a", 3);
    p.sys(64, &[I(3), D(0x100), I(4)]).expect(4);
    map(&mut p, MAP, 4096, flags, 3);
    p.sys(64, &[I(1), I(MAP), I(4)]).expect(4);
    p.sys(57, &[I(3)]).expect(0);
    p.sys(35, &[I(AT_FDCWD), D(0x140), I(0)]).expect(0);
    open(&mut p, 0x150, "/b", 3);
    p.sys(64, &[I(3), D(0x108), I(4)]).expect(4);
    // A store to the removed file's mapping
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(64, &[W(4), D(0x110), I(2)]).expect(2);
    p.sys(63, &[W(0), I(MAP), I(2)]).expect(2);
    p.sys(215, &[I(MAP), I(4096)]).expect(0);
    p.sys(67, &[I(3), D(0x200), I(4), I(0)]).expect(4);
    p.out(0x200, 4);
    let (out, status) = go(p);
    ok(&status);
    assert_eq!(out, b"AAAABBBB");
}

#[test]
fn a_removed_files_shared_pages_are_not_the_next_files() {
    removed_and_mapped(SHARED_FIXED);
}

#[test]
fn a_removed_files_private_pages_are_not_the_next_files() {
    removed_and_mapped(PRIVATE_FIXED);
}

#[test]
fn a_removed_working_directory_takes_no_new_files() {
    let mut p = Prog::default();
    p.put(0x100, b"/d\0").put(0x110, b"x\0").put(0x118, b"/e\0").put(0x120, b".\0");
    p.sys(34, &[I(AT_FDCWD), D(0x100), I(0o755)]).expect(0);
    p.sys(49, &[D(0x100)]).expect(0);
    p.sys(35, &[I(AT_FDCWD), D(0x100), I(0x200)]).expect(0);
    p.sys(34, &[I(AT_FDCWD), D(0x118), I(0o755)]).expect(0);
    p.sys(56, &[I(AT_FDCWD), D(0x110), I(O_CREAT_RDWR), I(0o644)]).expect(ENOENT);
    p.sys(17, &[D(0x200), I(256)]).expect(ENOENT);
    // It is still there to be had as "."
    p.sys(56, &[I(AT_FDCWD), D(0x120), I(0), I(0)]).expect(3);
    // Nothing went into the directory made since
    p.sys(35, &[I(AT_FDCWD), D(0x118), I(0x200)]).expect(0);
    ok(&go(p).1);
}

#[test]
fn a_shared_mapping_grown_has_the_file() {
    for flags in [SHARED_FIXED, PRIVATE_FIXED] {
        let mut p = Prog::default();
        p.put(0x100, b"first").put(0x108, b"second");
        open(&mut p, 0x140, "/f", 3);
        p.sys(68, &[I(3), D(0x100), I(5), I(0)]).expect(5);
        p.sys(68, &[I(3), D(0x108), I(6), I(4096)]).expect(6);
        map(&mut p, MAP, 4096, flags, 3);
        p.sys(64, &[I(1), I(MAP), I(5)]).expect(5);
        // mremap(MAP, 4096, 8192, MREMAP_MAYMOVE | MREMAP_FIXED, MAP2)
        p.sys(216, &[I(MAP), I(4096), I(8192), I(3), I(MAP2)]).expect_wide(MAP2);
        p.sys(64, &[I(1), I(MAP2), I(5)]).expect(5);
        p.sys(64, &[I(1), I(MAP2 + 4096), I(6)]).expect(6);
        // Where it was is gone
        p.sys(64, &[I(1), I(MAP), I(1)]).expect(EFAULT);
        let (out, status) = go(p);
        ok(&status);
        assert_eq!(out, b"firstfirstsecond");
    }
}

#[test]
fn netlink_replies_nobody_reads_are_bounded() {
    let mut p = Prog::default();
    // RTM_GETLINK dumps, 100 to a send
    let mut request = [0u8; 32];
    request[0..4].copy_from_slice(&32u32.to_le_bytes());
    request[4..6].copy_from_slice(&18u16.to_le_bytes());
    request[6..8].copy_from_slice(&0x301u16.to_le_bytes());
    p.put(0x100, &request.repeat(100));
    p.sys(198, &[I(16), I(3), I(0)]).expect(3);
    p.sys(206, &[I(3), D(0x100), I(3200), I(0), I(0), I(0)]).expect(3200);
    for _ in 0..18 {
        p.sys(206, &[I(3), D(0x100), I(3200), I(0), I(0), I(0)]).expect_valid();
    }
    p.sys(206, &[I(3), D(0x100), I(3200), I(0), I(0), I(0)]).expect(ENOBUFS);
    ok(&go(p).1);
}

#[test]
fn numbers_that_overflow_are_refused() {
    let mut p = Prog::default();
    let max = i64::MAX as u64;
    p.put(0x108, &u64::MAX.to_le_bytes()).put(0x110, &(u64::MAX - 1).to_le_bytes());
    p.put(0x118, &5u64.to_le_bytes()).put(0x120, &event(1, 7));
    open(&mut p, 0x140, "/f", 3);
    p.sys(64, &[I(3), D(0x140), I(2)]).expect(2);
    // lseek past what a position holds
    p.sys(62, &[I(3), I(max), I(0)]).expect_valid();
    p.sys(62, &[I(3), I(100), I(1)]).expect(EINVAL);
    p.sys(62, &[I(3), I(max), I(2)]).expect(EINVAL);
    p.sys(64, &[I(3), D(0x140), I(2)]).expect(EFBIG);
    p.sys(67, &[I(3), D(0x200), I(2), I(u64::MAX - 1)]).expect_valid();
    p.sys(68, &[I(3), D(0x200), I(2), I(u64::MAX - 1)]).expect_valid();
    p.sys(47, &[I(3), I(0), I(max), I(max)]).expect(EFBIG);
    p.sys(71, &[I(1), I(3), D(0x108), I(10)]).expect_valid();
    // mmap whose offset and length overflow
    p.sys(222, &[I(0), I(8192), I(RW), I(1), I(3), I(u64::MAX - 4095)]).expect_valid();
    p.sys(222, &[I(MAP), I(4096), I(RW), I(SHARED_FIXED), I(3), I(u64::MAX - 4095)]).expect_valid();
    p.sys(64, &[I(1), I(MAP), I(1)]).expect(EFAULT);
    // An eventfd's count
    p.sys(19, &[I(0), I(0x800)]).expect(4);
    p.sys(64, &[I(4), D(0x108), I(8)]).expect(EINVAL);
    p.sys(64, &[I(4), D(0x110), I(8)]).expect(8);
    p.sys(64, &[I(4), D(0x118), I(8)]).expect(EAGAIN);
    // utimensat's times at the end of memory
    p.sys(88, &[I(AT_FDCWD), D(0x140), I(u64::MAX - 3), I(0)]).expect(EFAULT);
    // epoll_wait's events at the end of memory, with two to give
    p.sys(20, &[I(0)]).expect(5);
    p.sys(21, &[I(5), I(ADD), I(1), D(0x120)]).expect_valid();
    p.sys(21, &[I(5), I(ADD), I(4), D(0x120)]).expect(0);
    p.sys(19, &[I(1), I(0)]).expect(6);
    p.sys(21, &[I(5), I(ADD), I(6), D(0x120)]).expect(0);
    p.sys(22, &[I(5), I(u64::MAX - 7), I(4), I(0), I(0), I(8)]).expect_valid();
    // sendmmsg and recvmmsg of messages at the end of memory
    p.sys(269, &[I(3), I(u64::MAX - 7), I(4), I(0)]).expect_valid();
    // clone3 whose stack wraps
    let mut args = [0u64; 11];
    args[4] = 17;
    args[5] = u64::MAX - 7;
    args[6] = 4096;
    p.put(0x300, &args.map(u64::to_le_bytes).concat());
    p.sys(435, &[D(0x300), I(88)]).expect(EINVAL);
    ok(&go(p).1);
}

/// A signal delivered to a handler with no stack to put its frame on kills the program
fn no_stack_for_the_signal(sp: u64, altstack: Option<(u64, u64)>) {
    let mut p = Prog::default();
    let flags: u64 = if altstack.is_some() { 0x0800_0000 } else { 0 };
    p.put(0x100, &[BASE + CODE, flags, 0, 0].map(u64::to_le_bytes).concat());
    p.sys(134, &[I(10), D(0x100), I(0), I(8)]).expect(0);
    if let Some((at, size)) = altstack {
        p.put(0x140, &[at, 0, size].map(u64::to_le_bytes).concat());
        p.sys(132, &[D(0x140), I(0)]).expect(0);
    }
    p.sys(172, &[]).save(0x180);
    p.li(0, sp);
    p.code.push(0x9100_001f); // mov sp, x0
    p.sys(129, &[X(0x180), I(10)]);
    let (_, status) = go(p);
    assert!(matches!(status, Status::Fault(_)), "{status:?}");
}

#[test]
fn a_signal_with_the_stack_pointer_at_nothing_is_a_fault() {
    no_stack_for_the_signal(0, None);
    no_stack_for_the_signal(64, None);
    no_stack_for_the_signal(DATA, Some((u64::MAX - 64, 1 << 20)));
}

#[test]
fn an_executable_whose_headers_overflow_is_refused() {
    let elf = Prog::default().elf();
    // e_type at 16, e_entry at 24, e_phoff at 32; the PT_LOAD at 64: offset at 72, vaddr at 80,
    // memsz at 104
    let cases: &[&[(usize, u64)]] = &[
        &[(32, u64::MAX - 8)],
        &[(80, u64::MAX - 100)],
        &[(104, u64::MAX - 100)],
        &[(72, u64::MAX - 100)],
        &[(16, 3 | 183 << 16 | 1 << 32), (80, u64::MAX - 0x1000)],
        &[(16, 3 | 183 << 16 | 1 << 32), (24, u64::MAX)],
    ];
    for case in cases {
        let mut bad = elf.clone();
        for &(at, v) in *case {
            bad[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        let mut vm = machine();
        let board = Some(vm.board.clone());
        // Refused, or loaded as something that faults: the host stays up
        if let Ok(mut p) = Process::exec_bytes(&mut vm.cpus[0], board, &bad, &["p".into()], &[]) {
            run(&mut p, &mut vm);
        }
    }
}

#[test]
fn a_restored_program_keeps_its_watches_and_its_files() {
    let mut p = Prog::default();
    p.put(0x100, &event(1, 7)).put(0x140, b"AAAA").put(0x148, b"BBBB");
    p.put(0x150, &[0u64, 200_000_000].map(u64::to_le_bytes).concat());
    open(&mut p, 0x180, "/a", 3);
    p.sys(64, &[I(3), D(0x140), I(4)]).expect(4);
    map(&mut p, MAP, 4096, SHARED_FIXED, 3);
    p.sys(64, &[I(1), I(MAP), I(4)]).expect(4);
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(20, &[I(0)]).expect(6);
    p.sys(21, &[I(6), I(ADD), W(0), D(0x100)]).expect(0);
    // nanosleep: the state is saved in it
    p.sys(101, &[D(0x150), I(0)]).expect(0);
    p.sys(21, &[I(6), I(ADD), W(0), D(0x100)]).expect(EEXIST);
    p.sys(57, &[I(3)]).expect(0);
    p.sys(35, &[I(AT_FDCWD), D(0x180), I(0)]).expect(0);
    open(&mut p, 0x190, "/b", 3);
    p.sys(64, &[I(3), D(0x148), I(4)]).expect(4);
    p.sys(64, &[I(1), I(MAP), I(4)]).expect(4);
    p.sys(215, &[I(MAP), I(4096)]).expect(0);
    p.sys(67, &[I(3), D(0x200), I(4), I(0)]).expect(4);
    p.out(0x200, 4);

    let mut vm = machine();
    let mut proc = start(&mut vm, p);
    let mut out = Vec::new();
    loop {
        let status = proc.run_on(&mut vm.cpus, Duration::from_millis(20));
        out.extend(proc.take_output());
        match status {
            Status::Idle(_) => break,
            Status::Running => {},
            s => panic!("it did not sleep: {s:?}"),
        }
    }
    let saved = proc.save(&vm.cpus[0]);
    let state = vm.save_state();
    drop(proc);
    vm.load_state(&state).unwrap();
    let board = Some(vm.board.clone());
    let mut proc = Process::restore(&mut vm.cpus[0], board, &saved, Duration::ZERO).unwrap();
    let (rest, status) = run(&mut proc, &mut vm);
    out.extend(rest);
    ok(&status);
    assert_eq!(out, b"AAAAAAAABBBB");
}

#[test]
fn a_restored_program_still_reads_a_file_it_unlinked() {
    let mut p = Prog::default();
    p.put(0x140, b"AAAA");
    p.put(0x150, &[0u64, 200_000_000].map(u64::to_le_bytes).concat());
    open(&mut p, 0x180, "/a", 3);
    p.sys(64, &[I(3), D(0x140), I(4)]).expect(4);
    p.sys(35, &[I(AT_FDCWD), D(0x180), I(0)]).expect(0);
    // nanosleep: the state is saved in it
    p.sys(101, &[D(0x150), I(0)]).expect(0);
    p.sys(67, &[I(3), D(0x200), I(4), I(0)]).expect(4);
    p.out(0x200, 4);

    let mut vm = machine();
    let mut proc = start(&mut vm, p);
    loop {
        match proc.run_on(&mut vm.cpus, Duration::from_millis(20)) {
            Status::Idle(_) => break,
            Status::Running => {},
            s => panic!("it did not sleep: {s:?}"),
        }
    }
    let saved = proc.save(&vm.cpus[0]);
    let state = vm.save_state();
    drop(proc);
    vm.load_state(&state).unwrap();
    let board = Some(vm.board.clone());
    let mut proc = Process::restore(&mut vm.cpus[0], board, &saved, Duration::ZERO).unwrap();
    let (out, status) = run(&mut proc, &mut vm);
    ok(&status);
    assert_eq!(out, b"AAAA");
}

/// Maps a file of the code `mov w0, #42; ret` at MAP with the protection `prot`, untouched, and
/// makes `ic ivau` on it
fn invalidate_untouched(prot: u64) -> Prog {
    let mut p = Prog::default();
    p.put(0x140, &[0x5280_0540u32, 0xd65f_03c0].map(u32::to_le_bytes).concat());
    open(&mut p, 0x180, "/code", 3);
    p.sys(64, &[I(3), D(0x140), I(8)]).expect(8);
    p.sys(222, &[I(MAP), I(4096), I(prot), I(SHARED_FIXED), I(3), I(0)]).expect_wide(MAP);
    p.li(9, MAP);
    p.code.push(0xd50b_7529); // ic ivau, x9
    p.code.extend([0xd503_3b9f, 0xd503_3fdf]); // dsb ish; isb
    p
}

/// Runs `p` on several CPUs for at most this long
fn on_two(p: Prog) -> Option<Status> {
    let mut vm = machine_of(2, br#"{"version":3,"fsroot":[]}"#);
    let mut proc = start(&mut vm, p);
    let begun = std::time::Instant::now();
    while begun.elapsed() < Duration::from_secs(5) {
        match proc.run_on(&mut vm.cpus, Duration::from_millis(20)) {
            Status::Running | Status::Idle(_) => {},
            s => return Some(s),
        }
    }
    None
}

#[test]
fn code_is_invalidated_on_a_page_not_yet_touched() {
    // Read and execute (a JIT's other mapping of its code), and execute alone
    for prot in [5, 4] {
        let mut p = invalidate_untouched(prot);
        for _ in 0..2 {
            p.li(9, MAP);
            p.code.push(0xd63f_0120); // blr x9
            p.expect(42);
            // Again, with the page mapped
            p.li(9, MAP);
            p.code.push(0xd50b_7529);
        }
        let status = on_two(p);
        assert!(matches!(status, Some(Status::Exited(0))), "{prot}: {status:?}");
    }
}

#[test]
fn a_page_mapped_only_to_execute_can_be_read() {
    // As Linux has it on a CPU without enhanced PAN: PROT_EXEC gives reads too
    let mut p = invalidate_untouched(4);
    p.li(9, MAP);
    p.code.push(0xd63f_0120); // blr x9
    p.expect(42);
    p.li(9, MAP);
    p.code.push(0xb940_0120); // ldr w0, [x9]
    p.expect_wide(0x5280_0540);
    let status = on_two(p);
    assert!(matches!(status, Some(Status::Exited(0))), "{status:?}");
}

#[test]
fn invalidating_code_where_nothing_can_be_read_is_a_segfault() {
    let status = on_two(invalidate_untouched(0));
    assert!(!matches!(status, None | Some(Status::Exited(0))), "{status:?}");
    let mut p = Prog::default();
    p.li(9, MAP);
    p.code.push(0xd50b_7529);
    let status = on_two(p);
    assert!(!matches!(status, None | Some(Status::Exited(0))), "{status:?}");
}

const EBADF: i64 = -9;

#[test]
fn epoll_pwait_refuses_what_is_no_epoll() {
    let mut p = Prog::default();
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(20, &[I(0)]).expect(5);
    p.sys(22, &[I(77), D(0x200), I(4), I(0), I(0), I(8)]).expect(EBADF);
    p.sys(22, &[I(3), D(0x200), I(4), I(0), I(0), I(8)]).expect(EINVAL);
    p.sys(22, &[I(5), D(0x200), I(0), I(0), I(0), I(8)]).expect(EINVAL);
    p.sys(22, &[I(5), D(0x200), I(-1i32 as u32 as u64), I(0), I(0), I(8)]).expect(EINVAL);
    ok(&go(p).1);
}

#[test]
fn an_edge_there_was_no_room_to_report_is_reported_next() {
    let mut p = Prog::default();
    // EPOLLIN | EPOLLET
    p.put(0x100, &event(1 | 1 << 31, 7)).put(0x140, &1u64.to_le_bytes());
    p.sys(20, &[I(0)]).expect(3);
    for fd in [4, 5] {
        p.sys(19, &[I(0), I(0)]).expect(fd);
        p.sys(21, &[I(3), I(ADD), I(fd as u64), D(0x100)]).expect(0);
    }
    let write = |p: &mut Prog| {
        for fd in [4, 5] {
            p.sys(64, &[I(fd), D(0x140), I(8)]).expect(8);
        }
    };
    let wait = |p: &mut Prog, max: u64, n: i64| {
        p.sys(22, &[I(3), D(0x200), I(max), I(0), I(0), I(8)]).expect(n);
    };
    write(&mut p);
    wait(&mut p, 4, 2);
    wait(&mut p, 4, 0);
    // Again, neither read meanwhile, and told one at a time
    write(&mut p);
    wait(&mut p, 1, 1);
    wait(&mut p, 1, 1);
    wait(&mut p, 1, 0);
    ok(&go(p).1);
}

#[test]
fn select_clears_its_sets_when_its_time_is_up() {
    let mut p = Prog::default();
    p.put(0x150, &[0u64, 20_000_000].map(u64::to_le_bytes).concat());
    p.put(0x300, &(1u64 << 3).to_le_bytes()).put(0x380, &(1u64 << 3).to_le_bytes());
    p.sys(59, &[D(0), I(0)]).expect(0);
    p.sys(72, &[I(4), D(0x300), I(0), D(0x380), D(0x150), I(0)]).expect(0);
    p.is(0x300, 0);
    p.is(0x380, 0);
    ok(&go(p).1);
}

#[test]
fn a_raw_terminal_read_waits_as_long_as_vtime_says() {
    let mut p = Prog::default();
    // struct termios: raw (no ICANON), VTIME (cc[5]) 2 tenths of a second, VMIN (cc[6]) 0
    let mut termios = vec![0u8; 36];
    termios[17 + 5] = 2;
    p.put(0x100, &termios);
    p.put(0x140, &[0, 0, 0, 0, 1, 0, 0, 0]);
    p.put(0x150, &[0u8; 16]);
    p.sys(29, &[I(0), I(0x5402), D(0x100)]).expect(0);
    // Nothing typed: poll has nothing to say, and the read gives nothing in the end
    p.sys(73, &[D(0x140), I(1), D(0x150), I(0)]).expect(0);
    p.sys(63, &[I(0), D(0x200), I(16)]).expect(0);
    let begun = std::time::Instant::now();
    ok(&go(p).1);
    assert!(begun.elapsed() >= Duration::from_millis(200), "it did not wait");
}

#[test]
fn the_break_does_not_grow_over_a_mapping() {
    let mut p = Prog::default();
    p.sys(214, &[I(0)]).save(0x300);
    let at = |p: &mut Prog, pages: u32, slot: u32| {
        p.arg(0, X(0x300));
        p.code.push(0x9140_0000 | pages << 10); // add x0, x0, #pages, lsl #12
        p.save(slot);
    };
    at(&mut p, 2, 0x308);
    at(&mut p, 4, 0x310);
    at(&mut p, 1, 0x318);
    p.sys(222, &[X(0x308), I(4096), I(RW), I(PRIVATE_FIXED | 0x20), I(!0), I(0)]);
    p.sys(214, &[X(0x310)]).save(0x320);
    p.sys(214, &[X(0x318)]).save(0x328);
    p.out(0x300, 48);
    let (out, status) = go(p);
    ok(&status);
    let v: Vec<u64> = out.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(v[4], v[0], "it grew over the mapping");
    assert_eq!(v[5], v[3]);
}

/// A machine with a file /lazy of one page, "lazy" and zeros, in a blob
fn lazy_machine() -> Machine {
    machine_of(1, br#"{"version":3,"fsroot":[["lazy",4096,0,33188,0,0,"lazy-blob"]]}"#)
}

/// Runs to its end, or until it waits for something else than a blob, giving it those it asks for
fn run_serving(proc: &mut Process, vm: &mut Machine) -> (Vec<u8>, Status) {
    let mut out = Vec::new();
    let begun = std::time::Instant::now();
    loop {
        let status = proc.run_on(&mut vm.cpus, Duration::from_millis(20));
        out.extend(proc.take_output());
        for e in vm.board.events() {
            if let armless::Event::Blob(name) = e {
                let mut page = b"lazy".to_vec();
                page.resize(4096, 0);
                vm.board.provide_raw_blob(&name, page).unwrap();
            }
        }
        match status {
            Status::Running => {},
            Status::Idle(_) if proc.waiting_on_blobs() => {},
            s => return (out, s),
        }
        assert!(begun.elapsed() < Duration::from_secs(10), "still waiting");
    }
}

#[test]
fn what_a_shared_mapping_wrote_outlives_a_restore_that_has_not_the_files_blob() {
    let mut p = Prog::default();
    p.put(0x140, b"MINE");
    p.put(0x150, &[0u64, 200_000_000].map(u64::to_le_bytes).concat());
    open(&mut p, 0x180, "/lazy", 3);
    map(&mut p, MAP, 4096, SHARED_FIXED, 3);
    p.sys(67, &[I(3), I(MAP + 4), I(4), I(0)]).expect(4);
    // nanosleep: the state is saved in it
    p.sys(101, &[D(0x150), I(0)]).expect(0);
    p.sys(215, &[I(MAP), I(4096)]).expect(0);
    p.sys(67, &[I(3), D(0x200), I(8), I(0)]).expect(8);
    p.out(0x200, 8);

    let mut vm = lazy_machine();
    let mut proc = start(&mut vm, p);
    let (_, status) = run_serving(&mut proc, &mut vm);
    assert!(matches!(status, Status::Idle(_)), "it did not sleep: {status:?}");
    let saved = proc.save(&vm.cpus[0]);
    let state = vm.save_state();
    drop((proc, vm));
    let mut vm = lazy_machine();
    vm.load_state(&state).unwrap();
    let board = Some(vm.board.clone());
    let mut proc = Process::restore(&mut vm.cpus[0], board, &saved, Duration::ZERO).unwrap();
    let mut out = Vec::new();
    let mut status = Status::Running;
    while !matches!(status, Status::Exited(_) | Status::Fault(_)) {
        let (o, s) = run_serving(&mut proc, &mut vm);
        out.extend(o);
        status = s;
    }
    ok(&status);
    assert_eq!(out, b"lazylazy");
}

#[test]
fn requests_and_messages_are_made_once_though_a_later_one_waits_for_a_blob() {
    let mut p = Prog::default();
    open(&mut p, 0x180, "/lazy", 3);
    open(&mut p, 0x190, "/out", 4);
    p.sys(222, &[I(MAP), I(4096), I(1), I(PRIVATE_FIXED), I(3), I(0)]).expect_wide(MAP);
    // Two struct iocb, IOCB_CMD_PWRITE to /out: of memory that is there, and of the mapping
    for (i, buf) in [DATA + 0x180, MAP].into_iter().enumerate() {
        let mut b = vec![0u8; 64];
        b[16] = 1;
        b[20] = 4;
        b[24..32].copy_from_slice(&buf.to_le_bytes());
        b[32] = 4;
        p.put(0x400 + 64 * i as u32, &b);
    }
    p.put(0x500, &[DATA + 0x400, DATA + 0x440].map(u64::to_le_bytes).concat());
    p.sys(0, &[I(8), D(0x510)]).expect(0);
    p.sys(2, &[X(0x510), I(2), D(0x500)]).expect(1);
    p.sys(2, &[X(0x510), I(1), D(0x508)]).expect(1);
    p.sys(4, &[X(0x510), I(0), I(8), D(0x600), I(0)]).expect(2);
    ok(&{
        let mut vm = lazy_machine();
        let mut proc = start(&mut vm, p);
        run_serving(&mut proc, &mut vm).1
    });

    // sendmmsg: the same of two datagrams
    let mut p = Prog::default();
    open(&mut p, 0x180, "/lazy", 3);
    p.sys(222, &[I(MAP), I(4096), I(1), I(PRIVATE_FIXED), I(3), I(0)]).expect_wide(MAP);
    p.sys(199, &[I(1), I(2), I(0), D(0)]).expect(0);
    for (i, buf) in [DATA + 0x180, MAP].into_iter().enumerate() {
        let iov = 0x500 + 16 * i as u32;
        p.put(iov, &[buf, 4].map(u64::to_le_bytes).concat());
        let mut m = vec![0u8; 64];
        m[16..24].copy_from_slice(&(DATA + iov as u64).to_le_bytes());
        m[24] = 1;
        p.put(0x400 + 64 * i as u32, &m);
    }
    p.sys(269, &[W(0), D(0x400), I(2), I(0)]).expect(1);
    p.sys(269, &[W(0), D(0x440), I(1), I(0)]).expect(1);
    for got in [4, 4, EAGAIN] {
        p.sys(207, &[W(4), D(0x600), I(16), I(0x40), I(0), I(0)]).expect(got);
    }
    ok(&{
        let mut vm = lazy_machine();
        let mut proc = start(&mut vm, p);
        run_serving(&mut proc, &mut vm).1
    });
}

#[test]
fn a_shared_segment_with_no_room_for_its_page_tables_keeps_none_of_its_frames() {
    // Frames for all of the segment, but not for the tables that would map it (`left` of them)
    let prog = |size: u64| {
        let mut p = Prog::default();
        p.sys(194, &[I(0), I(size), I(0o1600)]).expect(0); // shmget(IPC_PRIVATE)
        p.sys(196, &[I(0), I(0), I(0)]).expect(-12); // shmat: ENOMEM
        p.sys(194, &[I(0), I(16 << 20), I(0o1600)]).expect(1);
        p.sys(196, &[I(1), I(0), I(0)]).save(0x100);
        p.sys(197, &[X(0x100)]).expect(0); // shmdt: it was attached
        p
    };
    let used = start(&mut machine(), prog(1 << 20)).frames_in_use();
    let left = 24;
    let (_, status) = go(prog((128 << 20) - (used + left) * 4096));
    ok(&status);
}
