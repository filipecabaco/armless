//! What a program can do with its system calls to the host that answers them: its epolls, its
//! mapped files, files it removes while it holds them, what it makes the host queue, and numbers
//! chosen to overflow the host's arithmetic (which panics in a build with overflow checks).

mod prog;

use std::time::Duration;

use armless::vm::{Config, Vm};
use armless_user::{Process, Status};
use prog::{ok, run, start, Prog, BASE, CODE, D, DATA, I, W, X};

type Machine = Vm<armless::platform::NativePlatform>;

const EPERM_EAGAIN: i64 = -11;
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
    let config = Config {
        memory_size: 128 << 20,
        cpus: 1,
        devices: armless::dev::DeviceConfig {
            console: false,
            net: true,
            fs_tag: Some("host9p".into()),
            ..Default::default()
        },
    };
    let vm = armless::runner::new_vm(config).unwrap().0;
    vm.board.load_filesystem(br#"{"version":3,"fsroot":[]}"#).unwrap();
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
    p.sys(64, &[I(4), D(0x118), I(8)]).expect(EPERM_EAGAIN);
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
