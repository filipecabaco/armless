//! User mode for armless: a Linux program on an armless CPU with no guest kernel. The CPU runs it
//! at EL0 with no vector table, and every exception it takes stops the CPU
//! (`StopReason::UnhandledException`, `Cpu::stop_on_exceptions`) and is answered here: system
//! calls by a Linux personality, a touch of a page that has no frame yet by giving it one (mm.rs),
//! other faults by stopping the process.
//!
//! What it gives a program: static or dynamically linked executables (the dynamic loader comes
//! from the filesystem, as execve has it), the machine's filesystem (armless's, the one the 9p
//! device serves a Linux guest), a terminal (termios, the window size, a line discipline), pipes,
//! sockets (net.rs: AF_UNIX, and TCP and UDP on the loopback in memory, a network at the host for
//! the rest), threads (clone, futexes), processes (fork, vfork, execve, wait4, kill: proc.rs,
//! exec.rs), epoll, poll and select, clocks, sleeps and timers (timer.rs). Blocking calls park
//! their thread and run again when something changes, so a snapshot can be taken whatever it
//! waits on.
//!
//! Signals are delivered as Linux delivers them (`signal`): handlers on the frame the kernel
//! builds, masks, alternate stacks, blocking calls interrupted (EINTR, or restarted with
//! SA_RESTART), and the terminal's Ctrl-C, Ctrl-\ and window size as SIGINT, SIGQUIT and
//! SIGWINCH. A host signals the process with `kill`.
//!
//! Memory is virtual (mm.rs): the MMU is on, with page tables of the process's own, and a page
//! has a frame of RAM when the program first touches it. Files are mapped lazily: the
//! executable's segments, its loader's, and mmap of a file get a page's contents when it is
//! first touched, so a snapshot holds only the pages a program used. Protections hold
//! (PROT_NONE, read-only and no-execute pages fault). The address space (512 GiB) has nothing to
//! do with the RAM: what a program maps costs frames only where it touches, so a reservation far
//! larger than the RAM is fine, and a fork shares its pages copy on write.
//!
//! On one CPU, the threads of all processes take turns (`Process::run`); on several, they run at
//! the same time, each CPU taking the next thread no other CPU has (`Smp`).

// No `unsafe` but in the exports JavaScript calls (`wasm`: raw pointers into the wasm memory)
#![deny(unsafe_code)]

mod aio;
mod creds;
mod elf;
mod errno;
mod exec;
mod files;
mod loadavg;
mod locks;
pub mod host;
mod mm;
mod net;
mod netlink;
mod proc;
mod procfs;
mod sched;
mod ser;
mod shm;
mod timerfd;
mod signal;
mod smp;
mod spawn;
mod sys;
mod timer;
mod tty;
#[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
#[allow(unsafe_code)]
pub mod wasm;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use crate::files::Kind;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use armless::cpu::{Cpu, Exit, StopReason};
use armless::dev::fs::{Fs, Ino, ROOT};
use armless::{Board, Host, Ram};

use errno::{EAGAIN, EFAULT, EINVAL, ETIMEDOUT};
use files::Files;
use host::Instant;
pub use smp::Smp;
pub use spawn::SpawnPoll;
use ser::{R, W};
use signal::{Signals, ThreadSig};
use timer::Timers;
use tty::Tty;

pub(crate) const PAGE: u64 = 4096;
/// The pid of the first process, the program the machine runs: when it ends, the machine does
pub(crate) const INIT: i64 = 1000;
/// Instructions a guest thread runs before the next one gets the CPU.
pub(crate) const SLICE: u64 = 1 << 20;
/// What an answered system call costs of a slice, in instructions (as unkernel charges each
/// syscall and fault 1000 of its slice): a thread that polls (a zero-timeout poll, an EAGAIN read,
/// the clock) spends its slice in the host, not in instructions, and must still give way, and the
/// slice still ends often enough for `schedule` to see the run's wall-time budget.
pub(crate) const SYSCALL_COST: u64 = 1000;
const STACK_SIZE: u64 = 8 << 20;
const BRK_SIZE: u64 = 64 << 20;
/// The most one read or write moves, as Linux's: a page short of 2 GiB
pub(crate) const MAX_RW_COUNT: u64 = 0x7fff_f000;
/// The most iovecs one call takes (UIO_MAXIOV)
pub(crate) const UIO_MAXIOV: u64 = 1024;
/// Where a position-independent executable is loaded
const PIE_BASE: u64 = 0x10_0000;

// ---------------------------------------------------------------- guest threads

#[derive(Clone)]
pub(crate) struct Ctx {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: [bool; 4],
    pub v: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
    pub tpidr: u64,
}

impl Ctx {
    /// The registers a program starts with: at `entry`, its stack at `sp`, the rest zero
    pub(crate) fn start(entry: u64, sp: u64) -> Ctx {
        Ctx {
            x: [0; 31],
            sp,
            pc: entry,
            nzcv: [false; 4],
            v: [0; 32],
            fpcr: 0,
            fpsr: 0,
            tpidr: 0,
        }
    }

    pub(crate) fn save<H: Host>(cpu: &Cpu<H>) -> Ctx {
        let mut x = [0; 31];
        x.copy_from_slice(&cpu.x[..31]);
        Ctx {
            x,
            sp: cpu.sp_el0,
            pc: cpu.pc,
            nzcv: [cpu.n, cpu.z, cpu.c, cpu.v],
            v: cpu.vreg,
            fpcr: cpu.sys.fpcr,
            fpsr: cpu.sys.fpsr,
            tpidr: cpu.sys.tpidr_el0,
        }
    }

    pub(crate) fn load<H: Host>(&self, cpu: &mut Cpu<H>) {
        cpu.x[..31].copy_from_slice(&self.x);
        cpu.sp_el0 = self.sp;
        cpu.pc = self.pc;
        [cpu.n, cpu.z, cpu.c, cpu.v] = self.nzcv;
        cpu.vreg = self.v;
        cpu.sys.fpcr = self.fpcr;
        cpu.sys.fpsr = self.fpsr;
        cpu.sys.tpidr_el0 = self.tpidr;
        // (Compiled code leaves the monitor alone at a plain store, `Gen::tlb_probe_unarmed`)
        cpu.clear_exclusive();
    }
}

/// The `on_timeout` of a call that runs again at its deadline (io_getevents)
pub(crate) const RETRY_AT_DEADLINE: i64 = i64::MIN;

/// What a parked thread waits for.
#[derive(Clone, Debug)]
pub(crate) enum Wait {
    /// A futex wake (x0 0), or its deadline (ETIMEDOUT)
    Futex { addr: u64, mask: u32 },
    /// Its deadline (x0 0)
    Sleep,
    /// Anything that may let its call complete (input, a pipe, an eventfd, a close): the call,
    /// rewound to its svc, runs again. At its deadline it returns `on_timeout` instead, or with
    /// `RETRY_AT_DEADLINE` runs once more (its `resume_deadline` passed) to give what it has.
    Retry { on_timeout: i64 },
    /// Blobs of the filesystem: the call runs again once they have all arrived
    Blobs(Vec<String>),
    /// A child made by vfork, until it execs or exits (its pid): x0 is then the child's pid
    Vfork(i64),
}

pub(crate) struct Thread {
    pub tid: i64,
    /// The process it belongs to
    pub pid: i64,
    pub ctx: Ctx,
    pub clear_tid: u64,
    pub wait: Option<(Wait, Option<Instant>)>,
    /// The deadline a retried call had when it was parked, for it to keep
    pub resume_deadline: Option<Instant>,
    pub exited: bool,
    /// Its call, parked to run again (`Wait::Retry`), waits on the terminal: a read of it, or a
    /// poll, select or epoll with it in its set (`waiting_for_input`). Not kept in a snapshot: a
    /// restore runs every such call again, which says it anew.
    pub tty_wait: bool,
    /// A call parked to run again (`Wait::Retry`) that was woken for it and hasn't run yet: its pc
    /// is still at its svc. A signal delivered meanwhile interrupts that call, as one delivered
    /// while it waited would (sigsuspend returns EINTR rather than waiting again for a signal the
    /// handler took). Cleared when the thread runs.
    pub rerun: Option<(Wait, Option<Instant>)>,
    pub sig: ThreadSig,
    pub sched: sched::Sched,
}

impl Thread {
    /// A thread that runs from `ctx`, waiting for nothing
    pub(crate) fn new(tid: i64, pid: i64, ctx: Ctx, sig: ThreadSig, sched: sched::Sched) -> Thread {
        Thread {
            tid,
            pid,
            ctx,
            clear_tid: 0,
            wait: None,
            resume_deadline: None,
            exited: false,
            tty_wait: false,
            rerun: None,
            sig,
            sched,
        }
    }
}

/// What a syscall does to the thread that made it.
pub(crate) enum Ret {
    Val(i64),
    /// Park with the call done (futexes, sleeps): its wait sets x0
    Block(Wait, Option<Instant>),
    /// Park and run the call again when something changes, or at the deadline return `on_timeout`
    Retry {
        deadline: Option<Instant>,
        on_timeout: i64,
    },
    /// Park until these blobs arrive, then run the call again
    Need(Vec<String>),
    Yield,
    /// The thread ends (exit), with this exit code if it is the process's last
    ThreadExit(i32),
    GroupExit(i32),
}

impl Ret {
    /// Parks until something changes, then runs the call again
    pub(crate) fn wait() -> Ret {
        Ret::Retry {
            deadline: None,
            on_timeout: 0,
        }
    }

    /// `wait`, or EAGAIN for a call that never waits (`nonblock`)
    pub(crate) fn wait_unless(nonblock: bool) -> Ret {
        if nonblock {
            Ret::Val(-EAGAIN)
        } else {
            Ret::wait()
        }
    }
}

/// Why exec failed: blobs of the filesystem to wait for (call it again once they arrived), or
/// a reason.
#[derive(Debug)]
pub enum ExecError {
    Need(Vec<String>),
    Fail(String),
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecError::Need(b) => write!(f, "waiting for {} blob(s) of the filesystem", b.len()),
            ExecError::Fail(s) => f.write_str(s),
        }
    }
}

/// What the first process's descriptors 0, 1 and 2 are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StdStreams {
    /// The terminal, as a program started from a shell has them (`isatty` is true, `input` types
    /// into it, `close_input` ends it)
    #[default]
    Terminal,
    /// As a container started without a terminal has them: stdin is /dev/null (it reads end of
    /// file), stdout and stderr are not terminals (no line discipline: no `\n` to `\r\n`) and
    /// write to the same output (`take_output`)
    Plain,
}

/// How `Process::exec_with` starts a program, beyond what execve takes. The default is what
/// `Process::exec` does.
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    pub std: StdStreams,
    /// What uname and /proc/sys/kernel/hostname say (at most 64 bytes; default "armless")
    pub hostname: Option<String>,
}

/// What a process has of its own: its place in the process tree, address space, descriptors,
/// working directory, signal actions. The process that runs (`Process::p`) has its descriptors in
/// `Process::files`, the others in here (`Process::switch_to` swaps them).
pub(crate) struct Proc {
    pub pid: i64,
    pub ppid: i64,
    /// Process group and session
    pub pgid: i64,
    pub sid: i64,
    pub mm: mm::SharedMm,
    /// fd -> (description, close on exec): empty while this is the process that runs
    pub fds: BTreeMap<i32, (u32, bool)>,
    /// The signal its parent gets when it ends (0: none)
    pub exit_signal: u32,
    /// Its wait status once it has ended and no one has waited for it
    pub zombie: Option<i32>,
    /// Nobody will wait for it (its parent ignores its end): it goes once it is not the current one
    pub reap: bool,
    /// Its parent ended and it went to the first process, which reaps such children
    /// (`Process::reap_orphans`): the first process's wait does not see it, it gets no exit signal
    /// and it goes as it ends
    pub orphan: bool,
    pub cwd: Ino,
    pub umask: u32,
    /// The executable's path, for /proc/self/exe
    pub exe: Vec<u8>,
    /// Its arguments, each followed by a NUL, as /proc/<pid>/cmdline gives them (ps, pgrep)
    pub cmdline: Vec<u8>,
    pub sig: Signals,
    pub creds: Creds,
    /// Supplementary groups (creds.rs)
    pub groups: Vec<u32>,
    /// AIO contexts by id (aio.rs)
    pub aio: BTreeMap<u64, aio::Aio>,
    /// The most (kB) any of its children that ended had resident, for getrusage(RUSAGE_CHILDREN)
    pub child_maxrss: u64,
    /// The CPU time (ns) its children that ended used, theirs and their own children's: what
    /// /proc/<pid>/stat's cutime, times() and getrusage(RUSAGE_CHILDREN) report
    pub child_cpu: u64,
    /// When it started, on the monotonic clock (ns): /proc/<pid>/stat's starttime
    pub started: u64,
    /// Its environment as it was given at exec, each string with its NUL (/proc/<pid>/environ)
    pub environ: Vec<u8>,
    /// Its auxiliary vector as it was given at exec, (type, value) pairs to AT_NULL's
    /// (/proc/<pid>/auxv)
    pub auxv: Vec<u8>,
}

/// Who a process is: its real, effective and saved user and group ids. A program starts as root;
/// su, pg_ctl and the like become another user with setuid and setgid, and Postgres refuses to
/// run as root, so what they set is kept, given to children and to what the process execs, and
/// owns the files it makes. Permissions aren't checked by them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Creds {
    /// Real, effective, saved
    pub uid: [u32; 3],
    pub gid: [u32; 3],
}

impl Creds {
    pub(crate) fn euid(&self) -> u32 {
        self.uid[1]
    }

    pub(crate) fn egid(&self) -> u32 {
        self.gid[1]
    }

    fn save(&self, w: &mut W) {
        for v in self.uid.iter().chain(&self.gid) {
            w.u(*v as u64);
        }
    }

    fn load(r: &mut R) -> Result<Creds, String> {
        let mut c = Creds::default();
        for v in c.uid.iter_mut().chain(c.gid.iter_mut()) {
            *v = r.u()? as u32;
        }
        Ok(c)
    }
}

/// A program's process: its threads, memory map, descriptors, terminal and clock. A snapshot
/// carries it (`save`, `restore`) next to the machine's own state, which holds its memory, the
/// CPU and the filesystem.
pub struct Process {
    pub(crate) ram: Ram,
    pub(crate) ram_size: u64,
    pub(crate) board: Option<Arc<Board>>,
    /// The frames of RAM the address spaces are made of (mm.rs)
    pub(crate) frames: RefCell<mm::Frames>,
    /// The next ASID to hand out, and the generation they are from
    pub(crate) asids: Cell<(u64, u64)>,
    /// Blobs a host access to the program's memory needs and hasn't got (collected by `syscall_lazily`)
    pub(crate) need: RefCell<Vec<String>>,
    /// Pages of files read into frames so far
    pub(crate) filled: Cell<u64>,
    /// The pages of files mapped MAP_SHARED, one frame each whoever maps them: (file, offset)
    /// -> frame, which this holds a reference on (mm.rs `populate`)
    pub(crate) file_pages: RefCell<BTreeMap<(Ino, u64), u64>>,
    /// Those of `file_pages` a mapping could have written: what is written back to the files,
    /// and what read(2) takes from the frames. Not saved: a restore takes them all.
    pub(crate) file_pages_written: RefCell<BTreeSet<(Ino, u64)>>,
    /// The pages of files mapped MAP_PRIVATE that were read into a frame: (file, offset, bytes
    /// read, the file's data generation) -> frame, which this holds a reference on. Another mapping
    /// of the same page of the same bytes maps that frame read-only (a write copies it, for the
    /// table's reference is one more than its own); `trim_file_pages` lets go of those nothing
    /// maps. Not saved: a snapshot is taken without it.
    pub(crate) page_cache: RefCell<BTreeMap<(Ino, u64, u32, u64), u64>>,
    /// The process that runs
    pub(crate) p: Proc,
    /// The other processes (zombies too), by pid
    pub(crate) procs: BTreeMap<i64, Proc>,
    /// The threads of every process, in the order they take turns
    pub(crate) threads: Vec<Thread>,
    /// The next pid or tid: they are one number space
    pub(crate) next_id: i64,
    /// Something was signalled or a mask changed: what is pending may be deliverable now
    pub(crate) sig_dirty: bool,
    /// The descriptions every process shares, and the current process's descriptors
    pub(crate) files: Files,
    pub(crate) tty: Tty,
    /// The monotonic clock reads `mono_base` ns at `start`, and goes on from there across a
    /// snapshot and its restores.
    pub(crate) start: Instant,
    pub(crate) mono_base: u64,
    pub(crate) output: Vec<u8>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) fault: Option<String>,
    /// Something changed that parked calls may wait on: they run again
    pub(crate) poked: bool,
    /// How many times something changed (`poke`): an edge-triggered epoll watch on a descriptor
    /// still ready is reported again when this has moved since it was last reported
    pub(crate) epoch: u64,
    /// The thread whose turn it is on the CPU that answers (`cpu`): the one whose call is
    /// answered, or where its round robin goes on from.
    pub(crate) cur: usize,
    /// The CPU whose thread is answered: one at a time, under `smp::Smp`'s lock (0 with one CPU)
    pub(crate) cpu: usize,
    /// Per CPU, the thread whose registers are on it
    pub(crate) on_cpu: Vec<Option<usize>>,
    /// Turns in a row that ended with the thread only waiting for others (`Exit::Idle`)
    spinning: usize,
    /// Per CPU, where its round robin goes on from while another CPU answers (`cur`)
    pub(crate) cpu_cur: Vec<usize>,
    /// The machine's CPUs, to stop one (`take_off_cpus`)
    pub(crate) machine: Arc<armless::Machine>,
    /// The deadline the current call had when it was last parked (Thread::resume_deadline)
    pub(crate) resume_deadline: Option<Instant>,
    /// The machine's System V shared memory (shm.rs)
    pub(crate) shm: shm::Shm,
    /// The interval and POSIX timers, and the CPU time they count (timer.rs)
    pub(crate) timers: Timers,
    /// The processes the host started (spawn.rs), and its ends of their pipes. Not saved.
    pub(crate) spawned: BTreeMap<i64, spawn::Spawned>,
    /// The hostname, one for every process (`ExecOptions::hostname`)
    pub(crate) hostname: String,
    /// Whether there is a terminal (`ExecOptions::std`): with `Plain`, /dev/tty is no device
    pub(crate) std: StdStreams,
    /// The first process reaps its orphans, as init does and a container's program must when it
    /// is pid 1: the children of a process that ended (not its own) go as they end, with no
    /// SIGCHLD, and its `wait` and `waitid` never report them. Set it before the program runs; it
    /// holds for those that end after. Saved.
    pub reap_orphans: bool,
    /// Print every syscall to stderr.
    pub trace: bool,
    /// With `trace`, only these system calls (empty: all of them)
    pub trace_only: Vec<u64>,
    pub stats: Stats,
}

/// What the program asked of its kernel, for reports.
#[derive(Default, Debug)]
pub struct Stats {
    pub syscalls: BTreeMap<u64, u64>,
    pub unknown: BTreeMap<u64, u64>,
    pub opens: Vec<String>,
    /// Signals dropped: ignored, by their action or by default
    pub signals_ignored: u64,
    /// Signals whose handler ran
    pub signals_delivered: u64,
    pub switches: u64,
    /// What a process that is not the first faulted on: it died of SIGSEGV
    pub faults: Vec<String>,
}

/// What a run of the process ended with.
#[derive(Debug)]
pub enum Status {
    /// Its time ran out: run it again.
    Running,
    /// Every thread waits: until this instant, or (None) for input or blobs only.
    Idle(Option<Instant>),
    Exited(i32),
    Fault(String),
}

pub(crate) fn page_up(v: u64) -> u64 {
    // (A length a program got wrong saturates: what uses it then finds it past everything)
    v.saturating_add(PAGE - 1) & !(PAGE - 1)
}

/// Where an executable's pieces go: its segments, the stack, the break and the mmap area.
struct Layout {
    loaded: elf::Loaded,
    segs: Vec<elf::Seg>,
    stack_top: u64,
    brk_start: u64,
    mmap_top: u64,
}

impl Layout {
    /// `image`'s layout: its headers are read from wherever they are in its file (`board`'s).
    fn of(image: &mm::Image, board: Option<&Board>) -> Result<Layout, ExecError> {
        let main = elf::parse(image, board)?;
        let base = if main.header().dyn_ { PIE_BASE } else { 0 };
        let (loaded, segs) = elf::plan(&main, mm::VA_END, base).map_err(ExecError::Fail)?;
        let stack_top = mm::VA_END - PAGE;
        let brk_start = page_up(loaded.end);
        let mmap_top = stack_top - STACK_SIZE - PAGE;
        if brk_start + BRK_SIZE >= mmap_top {
            return Err(ExecError::Fail(
                "the program is too big for the address space".into(),
            ));
        }
        Ok(Layout {
            loaded,
            segs,
            stack_top,
            brk_start,
            mmap_top,
        })
    }

    /// An empty address space for it: the stack, and nothing else.
    fn space(&self, frames: &mut mm::Frames) -> Result<mm::Mm, ExecError> {
        let mut mm = mm::Mm::new(
            frames,
            self.brk_start,
            self.brk_start + BRK_SIZE,
            self.mmap_top,
        )
        .ok_or_else(|| ExecError::Fail("no memory for the program".into()))?;
        let bottom = self.stack_top - STACK_SIZE;
        mm.insert(
            bottom,
            self.stack_top,
            mm::Vma {
                end: self.stack_top,
                prot: mm::PROT_READ | mm::PROT_WRITE,
                shared: false,
                file: None,
            },
        );
        Ok(mm)
    }
}

/// EL0, interrupts masked and no vector table: every exception the program takes stops the CPU,
/// for the process to answer. The MMU is switched on with the process's tables (`sync_mmu`).
pub(crate) fn setup_cpu<H: Host>(cpu: &mut Cpu<H>) {
    cpu.el = 0;
    cpu.spsel = false;
    cpu.daif = 0xf << 6;
    cpu.sys.vbar = 0;
    // UCT (CTR_EL0), DZE (DC ZVA), nTWI, nTWE, UCI at EL0; FP at EL0; EL0 may read the counters
    cpu.sys.sctlr =
        (cpu.sys.sctlr & !1) | (1 << 15) | (1 << 14) | (1 << 16) | (1 << 18) | (1 << 26);
    cpu.sys.cpacr = 3 << 20;
    cpu.sys.cntkctl = 3;
    cpu.stop_on_exceptions = true;
    cpu.timers = false;
    // Threads take turns on one CPU, though the program is told of more (`ncpus_reported`)
    cpu.yield_idles = cpu.machine.ncpus == 1;
    // In no guest code yet, nor are the others when a
    // program starts or is restored (CPU 0's call), for TLB shootdowns not to wait for them
    if cpu.index == 0 {
        for c in 0..cpu.machine.ncpus {
            cpu.machine.out_of_guest(c);
        }
    }
    start_cpu(cpu);
}

/// The CPU is on, with no guest kernel to start it, and in no guest code yet.
fn start_cpu<H: Host>(cpu: &mut Cpu<H>) {
    cpu.left_guest();
    cpu.machine.power_on(cpu.index);
}

/// `setup_cpu` by a page's worker, for its CPU: others may be in the guest already. (CPU 0 was set up as the
/// program was started or restored.)
#[cfg(any(target_arch = "wasm32", feature = "wasm-api"))]
pub(crate) fn setup_worker_cpu<H: Host>(cpu: &mut Cpu<H>) {
    if cpu.index == 0 {
        start_cpu(cpu);
    } else {
        setup_cpu(cpu);
    }
}

impl Process {
    // ------------------------------------------------------------ guest memory

    /// `len` bytes of the program's at `addr`: never more than its RAM, which no buffer of the
    /// program's can be past (a length from a program is not an allocation to make)
    pub(crate) fn bytes_at(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        if len as u64 > self.ram_size {
            return None;
        }
        let mut b = vec![0; len];
        self.read(addr, &mut b).then_some(b)
    }

    /// The count a read or write of `n` bytes moves at most: MAX_RW_COUNT, as Linux, and no more
    /// than the RAM, which bounds what a call holds on the host while it copies
    pub(crate) fn rw_count(&self, n: u64) -> usize {
        n.min(MAX_RW_COUNT).min(self.ram_size) as usize
    }

    pub(crate) fn u32_at(&self, addr: u64) -> Option<u32> {
        let mut b = [0; 4];
        self.read(addr, &mut b).then(|| u32::from_le_bytes(b))
    }

    pub(crate) fn u64_at(&self, addr: u64) -> Option<u64> {
        let mut b = [0; 8];
        self.read(addr, &mut b).then(|| u64::from_le_bytes(b))
    }

    pub(crate) fn put_u64(&self, addr: u64, v: u64) -> bool {
        self.write(addr, &v.to_le_bytes())
    }

    pub(crate) fn put_u32(&self, addr: u64, v: u32) -> bool {
        self.write(addr, &v.to_le_bytes())
    }

    /// A NUL-terminated string of the program's (at most 4 KiB)
    pub(crate) fn cstr(&self, addr: u64) -> Vec<u8> {
        let mut s = Vec::new();
        let mut at = addr;
        while s.len() < 4096 {
            let n = (PAGE - at % PAGE) as usize;
            let mut b = vec![0u8; n];
            if !self.read(at, &mut b) {
                break;
            }
            match b.iter().position(|&c| c == 0) {
                Some(i) => {
                    s.extend_from_slice(&b[..i]);
                    return s;
                },
                None => s.extend_from_slice(&b),
            }
            at += n as u64;
        }
        s.truncate(4096);
        s
    }

    // ------------------------------------------------------------ clocks

    pub(crate) fn now_ns(&self, clock: u64) -> u64 {
        match clock {
            // CLOCK_REALTIME, CLOCK_REALTIME_COARSE, CLOCK_TAI (with no offset)
            0 | 5 | 11 => host::wall_ns(),
            // CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID: the host time they held the CPU
            2 => self.timers.proc_cpu_ns(self.p.pid),
            3 => self
                .threads
                .get(self.cur)
                .map_or(0, |t| self.timers.thread_cpu_ns(t.tid)),
            // Monotonic: from a second before the program started, on across snapshots
            _ => self.mono_base + self.start.elapsed().as_nanos() as u64,
        }
    }

    /// The struct timespec at `addr`: -EFAULT where nothing is mapped, and -EINVAL for negative
    /// seconds or nanoseconds outside a second, as Linux checks them.
    pub(crate) fn timespec(&self, addr: u64) -> Result<Duration, i64> {
        let (Some(s), Some(ns)) = (self.u64_at(addr), self.u64_at(addr.wrapping_add(8))) else {
            return Err(-EFAULT);
        };
        if (s as i64) < 0 || ns >= 1_000_000_000 {
            return Err(-EINVAL);
        }
        Ok(Duration::new(s, ns as u32))
    }

    /// The host instant at which `clock` reads `abs` (one far enough to be never, past what
    /// a u64 of nanoseconds holds).
    pub(crate) fn deadline_at(&self, clock: u64, abs: Duration) -> Instant {
        let now = self.now_ns(clock);
        let abs = abs.as_nanos().min(u64::MAX as u128) as u64;
        Instant::now() + Duration::from_nanos(abs.saturating_sub(now))
    }

    /// The filesystem's time now, for what a program creates or writes
    pub(crate) fn now_secs(&self) -> u64 {
        self.now_ns(0) / 1_000_000_000
    }

    // ------------------------------------------------------------ the filesystem

    /// Runs `f` on the machine's filesystem; None when the machine has none.
    pub(crate) fn fs<T>(&self, f: impl FnOnce(&mut Fs) -> T) -> Option<T> {
        self.board.as_ref()?.with_fs(f)
    }

    pub(crate) fn want_blobs(&self, names: &[String]) {
        if let Some(b) = &self.board {
            b.want_blobs(names);
        }
    }

    // ------------------------------------------------------------ exec

    /// Starts `args[0]`, found in the machine's filesystem (by PATH from `env` when it has no
    /// slash), as execve would: a dynamically linked one with its loader (PT_INTERP) from the
    /// filesystem too, and a `#!` script with its interpreter (an image's command is often a
    /// script: Postgres's start-postgres, Supabase's launcher). `cwd` is the working directory.
    pub fn exec<H: Host>(
        cpu: &mut Cpu<H>,
        board: Arc<Board>,
        args: &[String],
        env: &[String],
        cwd: &str,
    ) -> Result<Process, ExecError> {
        Process::exec_with(cpu, board, args, env, cwd, &ExecOptions::default())
    }

    /// `exec` with `opts`: the standard streams and the hostname it starts with.
    pub fn exec_with<H: Host>(
        cpu: &mut Cpu<H>,
        board: Arc<Board>,
        args: &[String],
        env: &[String],
        cwd: &str,
        opts: &ExecOptions,
    ) -> Result<Process, ExecError> {
        Process::exec_script(cpu, board, args, env, cwd, opts, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_script<H: Host>(
        cpu: &mut Cpu<H>,
        board: Arc<Board>,
        args: &[String],
        env: &[String],
        cwd: &str,
        opts: &ExecOptions,
        depth: usize,
    ) -> Result<Process, ExecError> {
        let fail = |s: String| ExecError::Fail(s);
        let name = args.first().ok_or_else(|| fail("no program".into()))?;
        let path_var = env
            .iter()
            .find_map(|e| e.strip_prefix("PATH="))
            .unwrap_or("/usr/local/bin:/usr/bin:/bin");
        let candidates: Vec<String> = if name.contains('/') {
            vec![name.clone()]
        } else {
            path_var.split(':').map(|d| format!("{d}/{name}")).collect()
        };
        let found = board
            .with_fs(|fs| {
                let cwd_ino = files::resolve(fs, ROOT, cwd.as_bytes(), true).unwrap_or(ROOT);
                candidates.iter().find_map(|p| {
                    let ino = files::resolve(fs, cwd_ino, p.as_bytes(), true).ok()?;
                    fs.get(ino)
                        .filter(|i| !i.is_dir())
                        .map(|_| (p.clone(), ino, cwd_ino))
                })
            })
            .ok_or_else(|| fail("the machine has no filesystem".into()))?;
        let (path, ino, cwd_ino) = found.ok_or_else(|| fail(format!("{name}: not found")))?;
        board.with_fs(dev_shm);
        let image = mm::Image::of(&board, ino)?;
        // A script: its interpreter, the interpreter's argument, the script's path, then what
        // the script was given after its own name (as execve does)
        if let Some((interp, arg)) = exec::shebang(image.head()) {
            if depth >= exec::MAX_SCRIPT_DEPTH {
                return Err(fail(format!("{name}: too many levels of #! interpreters")));
            }
            let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            let mut next = vec![s(&interp)];
            next.extend(arg.as_deref().map(s));
            next.push(path);
            next.extend(args[1..].iter().cloned());
            return Process::exec_script(cpu, board, &next, env, cwd, opts, depth + 1);
        }
        let exe = board
            .with_fs(|fs| files::canonical(fs, cwd_ino, path.as_bytes()).ok())
            .flatten();
        let mut p = Process::start(cpu, Some(board), image, path.as_bytes(), args, env, opts)?;
        p.p.cwd = cwd_ino;
        p.fs(|fs| fs.add_ref(cwd_ino));
        // /proc/self/exe: the file itself, symlinks resolved (exec.rs says why)
        if let Some(exe) = exe {
            p.p.exe = exe;
        }
        Ok(p)
    }

    /// Starts a program given as bytes, with no filesystem (a static one) or with the machine's.
    pub fn exec_bytes<H: Host>(
        cpu: &mut Cpu<H>,
        board: Option<Arc<Board>>,
        elf: &[u8],
        args: &[String],
        env: &[String],
    ) -> Result<Process, ExecError> {
        Process::exec_bytes_with(cpu, board, elf, args, env, &ExecOptions::default())
    }

    /// `exec_bytes` with `opts`.
    pub fn exec_bytes_with<H: Host>(
        cpu: &mut Cpu<H>,
        board: Option<Arc<Board>>,
        elf: &[u8],
        args: &[String],
        env: &[String],
        opts: &ExecOptions,
    ) -> Result<Process, ExecError> {
        let exe = args
            .first()
            .map_or(b"/program".to_vec(), |a| a.as_bytes().to_vec());
        Process::start(cpu, board, mm::Image::Bytes(elf.into()), &exe, args, env, opts)
    }

    fn start<H: Host>(
        cpu: &mut Cpu<H>,
        board: Option<Arc<Board>>,
        image: mm::Image,
        exe: &[u8],
        args: &[String],
        env: &[String],
        opts: &ExecOptions,
    ) -> Result<Process, ExecError> {
        let hostname = opts.hostname.clone().unwrap_or_else(|| "armless".into());
        if !valid_hostname(&hostname) {
            return Err(ExecError::Fail(format!("{hostname:?}: not a hostname")));
        }
        let ram = cpu.mem().alias();
        let ram_size = ram.len();
        let layout = Layout::of(&image, board.as_deref())?;
        // What the CPUs decoded from a page of RAM is dropped when its frame is freed or the host
        // writes it
        let purge = mm::purge_code(cpu);
        // A machine restored from a snapshot holds the saved program's memory: a program started
        // on it instead (a fresh one, on the snapshot's filesystem) gets RAM that is zero, as
        // the frames take every frame they never handed out to be, and none of what the CPUs
        // decoded from the old, nor of the translations the CPUs kept from it (a process restored
        // there ran before it, under the address space ids this one starts with again)
        if cpu.machine.restored.load(Ordering::SeqCst) {
            ram.discard(0, ram.len());
            for page in 0..cpu.machine.code_pages.len() {
                purge(page as u64);
            }
            cpu.tlb_flush_everywhere();
        }
        let mut frames = mm::Frames::new(ram.alias(), purge);
        let mm = layout.space(&mut frames)?;
        let mut p = Process {
            ram,
            ram_size,
            board,
            frames: RefCell::new(frames),
            asids: Cell::new((1, 0)),
            need: RefCell::new(Vec::new()),
            filled: Cell::new(0),
            file_pages: RefCell::new(BTreeMap::new()),
            file_pages_written: RefCell::new(BTreeSet::new()),
            page_cache: RefCell::new(BTreeMap::new()),
            p: Proc {
                pid: INIT,
                ppid: 1,
                pgid: INIT,
                sid: INIT,
                mm: mm::SharedMm::new(mm),
                fds: BTreeMap::new(),
                exit_signal: 0,
                zombie: None,
                reap: false,
                orphan: false,
                cwd: ROOT,
                umask: 0o022,
                exe: exe.to_vec(),
                cmdline: Vec::new(),
                sig: Signals::default(),
                creds: Creds::default(),
                groups: Vec::new(),
                aio: BTreeMap::new(),
                child_maxrss: 0,
                child_cpu: 0,
                // (The monotonic clock's reading as the machine starts: `mono_base`)
                started: 1_000_000_000,
                environ: Vec::new(),
                auxv: Vec::new(),
            },
            procs: BTreeMap::new(),
            threads: Vec::new(),
            next_id: INIT + 1,
            sig_dirty: false,
            files: Files::standard(opts.std),
            tty: Tty::new(INIT),
            start: Instant::now(),
            mono_base: 1_000_000_000,
            output: Vec::new(),
            exit_code: None,
            fault: None,
            poked: false,
            epoch: 0,
            cur: 0,
            cpu: 0,
            on_cpu: vec![None; cpu.machine.ncpus],
            spinning: 0,
            cpu_cur: vec![0; cpu.machine.ncpus],
            machine: cpu.machine.clone(),
            resume_deadline: None,
            reap_orphans: false,
            trace: false,
            trace_only: Vec::new(),
            stats: Stats::default(),
            shm: shm::Shm::default(),
            timers: Timers::default(),
            spawned: BTreeMap::new(),
            hostname,
            std: opts.std,
        };
        p.net_attach();
        let (entry, sp) = match p.load_image(&image, &layout, args, env, exe) {
            Ok(r) => r,
            Err(e) => {
                // What it took of RAM goes back to zero, for a start that runs again
                p.teardown();
                return Err(e);
            },
        };
        setup_cpu(cpu);
        p.sync_mmu(cpu);
        p.threads.push(Thread::new(
            INIT,
            INIT,
            Ctx::start(entry, sp),
            ThreadSig::default(),
            Default::default(),
        ));
        Ok(p)
    }

    /// `image`, its loader if it has one, and the initial stack placed in the address space
    /// `layout` made (`self.p.mm`): where it starts, and the stack pointer.
    fn load_image(
        &mut self,
        image: &mm::Image,
        layout: &Layout,
        args: &[String],
        env: &[String],
        exe: &[u8],
    ) -> Result<(u64, u64), ExecError> {
        let fail = ExecError::Fail;
        let loaded = &layout.loaded;
        // The dynamic loader's first, so what waits for blobs does before anything is mapped
        let ld = match &loaded.interp {
            None => None,
            Some(path) => {
                let board = self.board.clone().ok_or_else(|| {
                    fail("dynamically linked: needs the machine's filesystem".into())
                })?;
                let ino = board
                    .with_fs(|fs| files::resolve(fs, ROOT, path, true).ok())
                    .flatten()
                    .ok_or_else(|| {
                        fail(format!(
                            "its loader {} is not in the filesystem",
                            String::from_utf8_lossy(path)
                        ))
                    })?;
                Some(mm::Image::of(&board, ino)?)
            },
        };
        self.place(image, &layout.segs)?;
        // The dynamic loader, at a base of its own from the top of the mmap area
        let (entry, interp_base) = match ld {
            None => (loaded.entry, 0),
            Some(ld) => {
                let parsed = elf::parse(&ld, self.board.as_deref())?;
                let at = self
                    .p
                    .mm
                    .borrow_mut()
                    .alloc(parsed.header().span)
                    .ok_or_else(|| fail("no room for the loader".into()))?;
                let (l, segs) = elf::plan(&parsed, mm::VA_END, at).map_err(fail)?;
                self.place(&ld, &segs)?;
                (l.entry, at)
            },
        };
        let mut random = [0u8; 16];
        random.copy_from_slice(&host::random_bytes(16));
        let ok = std::cell::Cell::new(true);
        let sp = {
            let write = |a: u64, d: &[u8]| {
                let w = self.write_any(a, d);
                ok.set(ok.get() && w);
                w
            };
            elf::stack(
                &write,
                layout.stack_top,
                args,
                env,
                loaded,
                interp_base,
                exe,
                &random,
            )
        };
        if !ok.get() {
            return Err(fail("no memory for the stack".into()));
        }
        // (Every program image is loaded here: the first, execve's, the host's own processes)
        self.p.cmdline = args.iter().flat_map(|a| a.bytes().chain([0])).collect();
        self.p.environ = env.iter().flat_map(|e| e.bytes().chain([0])).collect();
        // The auxiliary vector, as the stack has it: after argc, argv's pointers and NULL, and
        // envp's pointers and NULL, pairs up to AT_NULL's
        let mut at = sp + 8 * (args.len() + env.len() + 3) as u64;
        self.p.auxv.clear();
        for _ in 0..64 {
            let (Some(k), Some(v)) = (self.u64_at(at), self.u64_at(at + 8)) else {
                break;
            };
            self.p.auxv.extend_from_slice(&k.to_le_bytes());
            self.p.auxv.extend_from_slice(&v.to_le_bytes());
            at += 16;
            if k == 0 {
                break;
            }
        }
        Ok((entry, sp))
    }

    /// After a restore: the filesystem's snapshot keeps no references, so each description,
    /// working directory, bound socket and mapping takes its own again, and then the removed files
    /// that nothing took are freed (the machine's load leaves them for this). A file that is not
    /// there (a machine's state from elsewhere) is nobody else's: what referred to it now refers to
    /// no file, so that the next file given its number is not taken for it.
    fn retake_refs(&mut self) {
        let Some(board) = self.board.clone() else {
            return;
        };
        board.with_fs(|fs| {
            let mut take = |ino: &mut Ino, hold: bool| {
                if fs.get(*ino).is_none() {
                    // (A number no inode has, its own, so that two such files stay two)
                    if *ino < Ino::MAX / 2 {
                        *ino = Ino::MAX - *ino;
                    }
                } else if hold {
                    fs.add_ref(*ino);
                }
            };
            for d in self.files.descs.values_mut() {
                if let Kind::File { ino, .. } | Kind::Dir { ino, .. } = &mut d.kind {
                    take(ino, true);
                }
            }
            for ino in self.files.net.bound_inos() {
                take(ino, true);
            }
            let mut spaces: Vec<mm::SharedMm> = Vec::new();
            for p in std::iter::once(&mut self.p).chain(self.procs.values_mut()) {
                if p.zombie.is_none() {
                    take(&mut p.cwd, true);
                    if !spaces.iter().any(|m| mm::SharedMm::ptr_eq(m, &p.mm)) {
                        spaces.push(p.mm.clone());
                    }
                }
            }
            for m in spaces {
                m.borrow_mut().retake_refs(&mut take);
            }
            let pages = std::mem::take(&mut *self.file_pages.borrow_mut());
            let mut table = self.file_pages.borrow_mut();
            let mut written = self.file_pages_written.borrow_mut();
            written.clear();
            for ((mut ino, off), pa) in pages {
                take(&mut ino, true);
                table.insert((ino, off), pa);
                written.insert((ino, off));
            }
            fs.collect();
        });
    }

    /// Gives the address space back: everything in it, its frames zeroed.
    fn teardown(&mut self) {
        self.destroy_space(&self.p.mm.clone());
    }

    /// Gives back everything in the address space `mm`, whose last user is done with it.
    pub(crate) fn destroy_space(&mut self, mm: &mm::SharedMm) {
        let (refs, attached) = {
            let mut m = mm.borrow_mut();
            m.destroy(&mut self.frames.borrow_mut());
            (m.take_refs(), std::mem::take(&mut m.shm))
        };
        self.shm_detach(attached.into_values());
        self.settle_refs(refs);
        self.trim_file_pages();
    }

    // ------------------------------------------------------------ the host's side

    /// Bytes typed into the terminal (keys: the line discipline echoes and edits them as termios
    /// says, and Ctrl-C and the like are signals).
    pub fn input(&mut self, data: &[u8]) {
        let typed = self.tty.input(data);
        if typed.flush_output {
            // What the program wrote that the host hasn't taken yet goes, as Linux flushes it
            self.output.clear();
        }
        self.output.extend_from_slice(&typed.echo);
        for sig in typed.signals {
            self.signal_foreground(sig);
        }
        self.poke();
    }

    /// The host calls (its input, a signal, `spawn`) while every CPU runs, CPU 0 too: it answers as one more
    /// (`host_cpu`), which never has a thread, so that what CPU 0 runs is another CPU's to it.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn add_host_cpu(&mut self) {
        self.on_cpu.push(None);
        self.cpu_cur.push(0);
    }

    /// Something changed that parked calls may wait on.
    pub(crate) fn poke(&mut self) {
        self.poked = true;
        self.epoch += 1;
    }

    /// `what` changed (data in or out of a pipe, an eventfd's count): it wakes the parked calls
    /// that wait on it, and those that may wait on anything (a poll, an epoll wait), not every
    /// call (`Woken`).
    pub(crate) fn poke_on(&mut self, what: files::WaitOn) {
        self.epoch += 1;
        if !self.files.woken.changed.contains(&what) {
            self.files.woken.changed.push(what);
        }
    }

    /// What system call `nr` with `a`, parked to run again, waits on, if that is one thing
    /// `poke_on` tells: a read or write of a pipe or an eventfd.
    fn waits_on(&self, nr: u64, a: [u64; 5]) -> Option<files::WaitOn> {
        if !matches!(
            nr,
            sys::nr::READ | sys::nr::READV | sys::nr::WRITE | sys::nr::WRITEV
        ) {
            return None;
        }
        let d = self.files.desc_of(i32::try_from(a[0] as i64).ok()?)?;
        match self.files.descs.get(&d)?.kind {
            files::Kind::PipeRead(p) | files::Kind::PipeWrite(p) => Some(files::WaitOn::Pipe(p)),
            files::Kind::Event { .. } => Some(files::WaitOn::Desc(d)),
            _ => None,
        }
    }

    /// Whether a change parked calls may wait on is not looked at yet (`wake`), and a parked
    /// call it would wake: something for an idle CPU to do.
    pub(crate) fn retry_due(&self) -> bool {
        let all = self.poked || self.files.woken.all;
        if !all && self.files.woken.changed.is_empty() {
            return false;
        }
        self.threads.iter().any(|t| {
            !t.exited
                && matches!(t.wait, Some((Wait::Retry { .. }, _)))
                && (all
                    || self
                        .files
                        .woken
                        .parked
                        .get(&t.tid)
                        .is_none_or(|k| self.files.woken.changed.contains(k)))
        })
    }

    /// A signal for the first process from outside it (`kill`: SIGINT for an interrupt the
    /// host's user asked for outside the terminal, say). Delivered when the process next runs: a
    /// thread waiting in a call is woken for it, so run it after.
    pub fn kill(&mut self, sig: u32) {
        self.raise_in(INIT, sig, None, signal::SI_KERNEL);
    }

    /// The end of the terminal's input: reads past what is left return 0.
    pub fn close_input(&mut self) {
        self.tty.closed = true;
        self.poke();
    }

    /// The terminal's size changed.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        if (self.tty.cols, self.tty.rows) != (cols, rows) {
            self.tty.cols = cols;
            self.tty.rows = rows;
            self.signal_foreground(signal::SIGWINCH);
        }
    }

    /// What the program wrote to its terminal since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// The live threads of all processes.
    pub fn threads(&self) -> usize {
        self.threads.iter().filter(|t| !t.exited).count()
    }

    /// The processes that haven't ended.
    pub fn processes(&self) -> usize {
        self.proc_list().filter(|p| p.zombie.is_none()).count()
    }

    /// Whether a thread waits on contents of the filesystem the host hasn't given yet (blobs).
    /// When every thread waits (`Status::Idle`), this tells a program that is busy reading files
    /// from one that waits for input: a host that answers when the program is done (a REPL's
    /// answer, up to its next prompt) must not take the first for the second.
    pub fn waiting_on_blobs(&self) -> bool {
        self.threads
            .iter()
            .any(|t| !t.exited && matches!(t.wait, Some((Wait::Blobs(_), _))))
    }

    /// Whether the program waits for input: a thread is parked in a call that input could
    /// complete (a read of the terminal or a pipe, poll, select, epoll), and none waits on blobs.
    /// When every thread waits (`Status::Idle`), this tells a REPL at its prompt from a program
    /// that only sleeps (`time.sleep` in the middle of a command, whose threads wait on their
    /// deadlines or on each other) — both are idle, only the first is done.
    pub fn waiting_for_input(&self) -> bool {
        // (Not a call on a pipe or a socket: Python's subprocess reading what pip prints, pip
        // waiting on the network. Nor a parent waiting for its child, wait4 and waitid.)
        !self.waiting_on_blobs()
            && self.threads.iter().any(|t| {
                !t.exited && t.tty_wait && matches!(t.wait, Some((Wait::Retry { .. }, _)))
            })
    }

    /// What process `p` has of memory (/proc/<pid>/status, statm and stat): its areas' sizes,
    /// pages resident by kind, and the peak resident count. An ended process has none.
    pub(crate) fn mem_of(&self, p: &Proc) -> (mm::MemStats, u64, u64) {
        let m = p.mm.borrow();
        let stack = (
            mm::VA_END - PAGE - STACK_SIZE,
            mm::VA_END - PAGE,
        );
        let (rss, hwm) = m.resident();
        (m.stats(&self.frames.borrow(), stack), rss, hwm)
    }

    /// Bytes of RAM not held by a frame (pages, page tables)
    pub(crate) fn ram_free(&self) -> u64 {
        self.ram_size.saturating_sub(self.frames_in_use() * PAGE)
    }

    /// Frames of RAM in use: the pages of every process that has one, and their page tables.
    pub fn frames_in_use(&self) -> u64 {
        self.frames.borrow().live
    }

    /// Guest pages that hold anything: what of RAM a snapshot carries. (Reads all of RAM.)
    pub fn guest_pages(&self) -> u64 {
        (0..self.ram_size / PAGE)
            .filter(|&i| !self.ram.is_zero(i * PAGE, PAGE))
            .count() as u64
    }

    // ------------------------------------------------------------ running

    /// Run the program for up to `budget` of wall time, or until every thread waits.
    pub fn run<H: Host>(&mut self, cpu: &mut Cpu<H>, budget: Duration) -> Status {
        let until = Instant::now() + budget;
        loop {
            let start = match self.schedule(cpu, until) {
                Ok(start) => start,
                Err(status) => return status,
            };
            // Run it until it blocks, faults, or its slice ends: syscalls answered on the way
            // count against the slice (SYSCALL_COST each), so a thread that polls the clock
            // cannot keep the CPU.
            let mut calls = 0;
            loop {
                let used = cpu.insn_count - start + calls * SYSCALL_COST;
                if used >= SLICE {
                    self.end_slice();
                    break;
                }
                let exit = cpu.run(SLICE - used);
                if !self.answer(cpu, exit) {
                    break;
                }
                calls += 1;
            }
        }
    }

    /// Whether every thread that could run only spins, each having had its turn: what they wait for
    /// comes from the host, which is given its turn.
    fn all_spin(&mut self) -> bool {
        let ready = self.threads.iter().filter(|t| !t.exited && t.wait.is_none()).count();
        let all = self.spinning > 0 && self.spinning >= ready;
        if all {
            self.spinning = 0;
        }
        all
    }

    /// The next thread of the CPU's (`self.cpu`) round robin
    pub(crate) fn end_slice(&mut self) {
        self.cur = (self.cur + 1) % self.threads.len().max(1);
    }

    /// Whether thread `i` has its registers on a CPU other than the one answering
    pub(crate) fn on_other_cpu(&self, i: usize) -> bool {
        self.on_cpu
            .iter()
            .enumerate()
            .any(|(c, &t)| c != self.cpu && t == Some(i))
    }

    /// The threads `which` picks that run on other CPUs stop running there: their CPUs leave the
    /// guest before this returns, and look for another thread (theirs end: their process ended,
    /// or exec'd). What frees their memory waits for this.
    pub(crate) fn take_off_cpus(&mut self, which: impl Fn(&Thread) -> bool) {
        let mut stopped = Vec::new();
        for c in 0..self.on_cpu.len() {
            match self.on_cpu[c] {
                Some(t) if c != self.cpu && which(&self.threads[t]) => {
                    self.on_cpu[c] = None;
                    self.machine.preempt(c);
                    stopped.push(c);
                },
                _ => {},
            }
        }
        for c in stopped {
            while self.machine.in_guest(c) {
                // (std's yield does nothing in WebAssembly)
                armless::pause_thread();
            }
        }
    }

    /// What CPU `cpu` (`self.cpu`) runs next: the next thread that can run (one no other CPU
    /// has), on the CPU with its address space, and where its slice starts (`cpu.insn_count`);
    /// or, when there is none, what the host is told.
    pub(crate) fn schedule<H: Host>(
        &mut self,
        cpu: &mut Cpu<H>,
        until: Instant,
    ) -> Result<u64, Status> {
        loop {
            self.charge_cpu();
            if let Some(c) = self.exit_code {
                self.net_exit();
                return Err(Status::Exited(c));
            }
            if let Some(f) = &self.fault {
                return Err(Status::Fault(f.clone()));
            }
            if Instant::now() >= until || self.all_spin() {
                return Err(Status::Running);
            }
            // Timers that are due signal (timer.rs)
            self.fire_timers();
            // timerfds that fired wake what waits on them
            self.timerfds_due();
            // Signals first: a call a handler interrupts ends rather than runs again
            self.deliver_signals(cpu);
            if self.exit_code.is_some() || self.fault.is_some() {
                continue;
            }
            self.compact();
            // (What a process that ended left for the host's side: its sockets)
            self.flush_net();
            self.wake();
            // The next runnable thread, round robin, starting with the current one
            let n = self.threads.len();
            let cur = self.cur % n.max(1);
            let Some(next) = (0..n).map(|i| (cur + i) % n).find(|&i| {
                !self.threads[i].exited && self.threads[i].wait.is_none() && !self.on_other_cpu(i)
            }) else {
                if self.threads.is_empty() {
                    // Only the first process ends the machine (`end_process`), so this is a
                    // state that can't be
                    self.exit_code = Some(0);
                    continue;
                }
                return Err(Status::Idle(
                    self.threads
                        .iter()
                        .filter_map(|t| t.wait.as_ref().and_then(|(_, d)| *d))
                        .chain(self.timer_wake())
                        .chain(self.next_timerfd())
                        .min(),
                ));
            };
            // (It runs: a call woken to run again does, so no signal interrupts it in between)
            self.threads[next].rerun = None;
            if self.on_cpu[self.cpu] != Some(next) {
                self.park(cpu);
                self.threads[next].ctx.load(cpu);
                self.on_cpu[self.cpu] = Some(next);
                self.stats.switches += 1;
            }
            self.cur = next;
            // Its process's address space (and descriptors)
            let pid = self.threads[next].pid;
            self.switch_to(pid);
            self.sync_mmu(cpu);
            self.begin_slice(pid, self.threads[next].tid);
            return Ok(cpu.insn_count);
        }
    }

    /// The CPU's thread stopped (`exit`): its system call is answered, its fault handled. Whether
    /// it runs on (true), or the CPU looks for the next thread (false).
    pub(crate) fn answer<H: Host>(&mut self, cpu: &mut Cpu<H>, exit: Exit) -> bool {
        // (None: another CPU took it off this one, its process having ended)
        let Some(cur) = self.on_cpu[self.cpu] else {
            return false;
        };
        self.cur = cur;
        // Its process (another CPU may have answered another's since)
        let pid = self.threads[cur].pid;
        if self.p.pid != pid {
            self.switch_to(pid);
            self.sync_mmu(cpu);
        }
        match exit {
            Exit::Budget => {
                self.spinning = 0;
                self.end_slice();
                false
            },
            // It only waits (WFI, or a loop of YIELDs)
            Exit::Idle { .. } => {
                self.spinning += 1;
                self.end_slice();
                false
            },
            Exit::Stop(StopReason::UnhandledException { esr, elr, far }) => {
                self.spinning = 0;
                if esr >> 26 != 0x15 {
                    // A lazy page (filled: on), or a fault
                    return self.abort(cpu, esr, elr, far);
                }
                cpu.pc = elr;
                self.resume_deadline = self.threads[cur].resume_deadline.take();
                let (nr, a0, a1, a2) = (cpu.x[8], cpu.x[0], cpu.x[1], cpu.x[2]);
                // (A call on a path: its path, read before the call, which may change it)
                let path = match nr {
                    _ if !self.trace => None,
                    34 | 35 | 38 | 48 | 53 | 54 | 56 | 78 | 79 | 276 | 291 | 437 => Some(self.cstr(a1)),
                    // execve: its path is the first argument
                    221 => Some(self.cstr(a0)),
                    _ => None,
                }
                .map(|p| String::from_utf8_lossy(&p).into_owned());
                let ret = self.syscall_lazily(cpu, cur);
                self.flush_net();
                if self.trace && (self.trace_only.is_empty() || self.trace_only.contains(&nr)) {
                    let r = match &ret {
                        Ret::Val(r) => format!("{r:#x}"),
                        Ret::Block(w, d) => format!(
                            "block {w:?} {:?}",
                            d.map(|d| d.saturating_duration_since(Instant::now()))
                        ),
                        Ret::Retry { deadline, .. } => format!(
                            "wait {:?}",
                            deadline.map(|d| d.saturating_duration_since(Instant::now()))
                        ),
                        Ret::Need(b) => format!("needs {} blob(s)", b.len()),
                        Ret::Yield => "yield".into(),
                        Ret::ThreadExit(c) => format!("thread exit {c}"),
                        Ret::GroupExit(c) => format!("exit {c}"),
                    };
                    eprintln!(
                        "[{}] sys {nr}({a0:#x}, {a1:#x}, {a2:#x}) = {r}{}",
                        self.threads.get(cur).map_or(0, |t| t.tid),
                        path.map_or(String::new(), |p| format!(" {p:?}"))
                    );
                }
                let next = (cur + 1) % self.threads.len().max(1);
                match ret {
                    Ret::Val(r) => {
                        cpu.x[0] = r as u64;
                        // (Its thread may be gone: its process ended)
                        // (No clock read here: the slice, which each call is charged against, ends
                        // within ~1000 calls, and `schedule` checks the run's budget)
                        let on = self.on_cpu[self.cpu] == Some(cur)
                            && self.exit_code.is_none()
                            && self.fault.is_none()
                            && !self.signal_ready();
                        if on && self.p.pid != self.threads[cur].pid {
                            // (A call that went to another process's state, as kill's end of one)
                            self.switch_to(self.threads[cur].pid);
                            self.sync_mmu(cpu);
                        }
                        on
                    },
                    Ret::Yield => {
                        cpu.x[0] = 0;
                        self.cur = next;
                        false
                    },
                    Ret::Block(w, d) => {
                        self.park(cpu);
                        self.threads[cur].wait = Some((w, d));
                        self.cur = next;
                        false
                    },
                    Ret::Retry {
                        deadline,
                        on_timeout,
                    } => {
                        cpu.pc = elr - 4;
                        let args = [cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.x[4]];
                        self.threads[cur].tty_wait = self.waits_on_tty(cpu.x[8], args);
                        let tid = self.threads[cur].tid;
                        match self.waits_on(cpu.x[8], args) {
                            Some(k) => self.files.woken.parked.insert(tid, k),
                            None => self.files.woken.parked.remove(&tid),
                        };
                        self.park(cpu);
                        self.threads[cur].wait = Some((Wait::Retry { on_timeout }, deadline));
                        self.cur = next;
                        false
                    },
                    Ret::Need(blobs) => {
                        self.want_blobs(&blobs);
                        cpu.pc = elr - 4;
                        self.park(cpu);
                        self.threads[cur].wait = Some((Wait::Blobs(blobs), None));
                        self.cur = next;
                        false
                    },
                    Ret::ThreadExit(code) => {
                        self.thread_exit(cur, code);
                        false
                    },
                    Ret::GroupExit(code) => {
                        let pid = self.p.pid;
                        self.end_process(pid, proc::End::Exit(code));
                        false
                    },
                }
            },
            Exit::Stop(r) => {
                self.crash(format!("stopped: {r:?}"));
                false
            },
        }
    }

    /// Wakes the parked threads whose wait is over: deadlines passed, blobs arrived, and (when
    /// something changed) the calls that retry.
    fn wake(&mut self) {
        let now = Instant::now();
        if self.net_changed() {
            self.poke();
        }
        let poked = std::mem::take(&mut self.poked) | std::mem::take(&mut self.files.woken.all);
        let changed = std::mem::take(&mut self.files.woken.changed);
        let blobs_in: Vec<bool> = self
            .threads
            .iter()
            .map(|t| match &t.wait {
                Some((Wait::Blobs(names), _)) => self
                    .fs(|fs| names.iter().all(|n| fs.has_blob(n)))
                    .unwrap_or(true),
                _ => false,
            })
            .collect();
        let parked = &mut self.files.woken.parked;
        for (t, blobs_in) in self.threads.iter_mut().zip(blobs_in) {
            let Some((w, deadline)) = t.wait.clone() else {
                continue;
            };
            let expired = deadline.is_some_and(|d| d <= now);
            match w {
                Wait::Futex { .. } if expired => {
                    t.ctx.x[0] = -ETIMEDOUT as u64;
                    t.wait = None;
                },
                Wait::Sleep if expired => {
                    t.ctx.x[0] = 0;
                    t.wait = None;
                },
                Wait::Retry { on_timeout } if expired && on_timeout != RETRY_AT_DEADLINE => {
                    // Its call returns rather than run again: past its svc
                    t.ctx.pc += 4;
                    t.ctx.x[0] = on_timeout as u64;
                    t.wait = None;
                },
                Wait::Retry { .. }
                    if poked
                        || expired
                        || !changed.is_empty()
                            && parked.get(&t.tid).is_none_or(|k| changed.contains(k)) =>
                {
                    t.resume_deadline = deadline;
                    t.rerun = t.wait.take();
                },
                Wait::Blobs(_) if blobs_in => t.wait = None,
                _ => {},
            }
        }
        // (What threads that are gone, or now wait otherwise, were parked on)
        if parked.len() > self.threads.len() {
            let retrying: std::collections::BTreeSet<i64> = self
                .threads
                .iter()
                .filter(|t| matches!(t.wait, Some((Wait::Retry { .. }, _))))
                .map(|t| t.tid)
                .collect();
            parked.retain(|tid, _| retrying.contains(tid));
        }
    }

    /// Wakes up to `n` threads waiting on the futex `addr` (`futex_key`'s): of the process that
    /// runs, or of any process for a shared one (a frame's).
    pub(crate) fn futex_wake(&mut self, addr: u64, n: u64, mask: u32) -> i64 {
        let pid = self.p.pid;
        let shared = addr & mm::SHARED_FUTEX != 0;
        let mut woken = 0;
        for t in self.threads.iter_mut() {
            if woken >= n {
                break;
            }
            if t.pid != pid && !shared {
                continue;
            }
            if let Some((Wait::Futex { addr: a, mask: m }, _)) = t.wait {
                if a == addr && m & mask != 0 {
                    t.wait = None;
                    t.ctx.x[0] = 0;
                    woken += 1;
                }
            }
        }
        woken as i64
    }

    /// FUTEX_REQUEUE: wakes up to `nwake` threads waiting on `addr`, then moves up to `nrequeue`
    /// of the rest to wait on `addr2` (a thread keeps its deadline and mask). Returns the number
    /// of threads woken and the number moved.
    pub(crate) fn futex_requeue(
        &mut self,
        addr: u64,
        nwake: u64,
        addr2: u64,
        nrequeue: u64,
    ) -> (u64, u64) {
        let woken = self.futex_wake(addr, nwake, u32::MAX) as u64;
        let pid = self.p.pid;
        let shared = addr & mm::SHARED_FUTEX != 0;
        let mut moved = 0;
        for t in self.threads.iter_mut() {
            if moved >= nrequeue {
                break;
            }
            if t.pid != pid && !shared {
                continue;
            }
            if let Some((Wait::Futex { addr: a, .. }, _)) = &mut t.wait {
                if *a == addr {
                    *a = addr2;
                    moved += 1;
                }
            }
        }
        (woken, moved)
    }

    /// Takes the registers of the thread on the CPU back into the process, so that every thread
    /// is in the process's state and none in the CPU's.
    pub fn park<H: Host>(&mut self, cpu: &Cpu<H>) {
        if let Some(i) = self.on_cpu[self.cpu].take() {
            self.threads[i].ctx = Ctx::save(cpu);
        }
    }

    // ------------------------------------------------------------ snapshots

    /// `save`, refused while a process the host started (`spawn`) is held: a snapshot keeps no
    /// host end of its pipes, so one taken then would be a job half done, silently.
    pub fn save_checked<H: Host>(&mut self, cpu: &Cpu<H>) -> Result<Vec<u8>, String> {
        let held = self.spawned.len();
        if held != 0 {
            return Err(format!(
                "{held} spawned process(es) not released: a snapshot doesn't keep the host's ends of their pipes"
            ));
        }
        Ok(self.save(cpu))
    }

    /// The processes' state for a snapshot (the machine's own snapshot holds its memory and
    /// filesystem): every process (its address space, descriptors, signals) and thread, its
    /// waits as time left, the descriptions the descriptors refer to, the terminal, the clock.
    pub fn save<H: Host>(&mut self, cpu: &Cpu<H>) -> Vec<u8> {
        self.park(cpu);
        self.compact();
        // The saved reference counts must not include the page cache's (a restore would leak them)
        self.drop_page_cache();
        let now = Instant::now();
        let mut w = W(MAGIC.to_vec());
        w.u(self.ram_size);
        self.frames.borrow_mut().save(&mut w);
        w.u(self.asids.get().0);
        w.u(self.filled.get());
        w.u(self.next_id as u64);
        w.u(self.now_ns(1));
        w.u(self.cur as u64);
        self.files.save(&mut w);
        self.tty.save(&mut w);
        // The address spaces, one each whoever shares it (an ended process has none)
        let mut spaces: Vec<&mm::SharedMm> = Vec::new();
        for p in self.proc_list().filter(|p| p.zombie.is_none()) {
            if !spaces.iter().any(|m| mm::SharedMm::ptr_eq(m, &p.mm)) {
                spaces.push(&p.mm);
            }
        }
        w.u(spaces.len() as u64);
        for m in &spaces {
            m.borrow().save(&mut w);
        }
        // The processes (an ended one that nobody waits for is gone)
        let kept: Vec<&Proc> = self.proc_list().filter(|p| !p.reap).collect();
        w.u(kept.len() as u64);
        for p in kept {
            w.u(p.pid as u64);
            w.u(p.ppid as u64);
            w.u(p.pgid as u64);
            w.u(p.sid as u64);
            w.u(p.exit_signal as u64);
            w.u(p.zombie.is_some() as u64);
            w.u(p.zombie.unwrap_or(0) as u32 as u64);
            w.u(spaces
                .iter()
                .position(|m| mm::SharedMm::ptr_eq(m, &p.mm))
                .map_or(u64::MAX, |i| i as u64));
            Files::save_fds(
                if p.pid == self.p.pid { &self.files.fds } else { &p.fds },
                &mut w,
            );
            w.u(p.cwd);
            w.u(p.umask as u64);
            w.b(&p.exe);
            p.sig.save(&mut w);
            p.creds.save(&mut w);
            self.timers.save_real(&mut w, p.pid, now);
            creds::save_groups(&p.groups, &mut w);
            aio::save(&p.aio, &mut w);
            w.b(&p.cmdline);
            w.u(p.orphan as u64);
        }
        w.u(self.threads.len() as u64);
        for t in &self.threads {
            w.u(t.tid as u64);
            w.u(t.pid as u64);
            w.u(t.clear_tid);
            w.u(t.exited as u64);
            let c = &t.ctx;
            c.x.iter().for_each(|&x| w.u(x));
            w.u(c.sp);
            w.u(c.pc);
            w.u(c
                .nzcv
                .iter()
                .enumerate()
                .fold(0, |a, (i, &b)| a | (b as u64) << i));
            for v in c.v {
                w.u(v as u64);
                w.u((v >> 64) as u64);
            }
            w.u(c.fpcr);
            w.u(c.fpsr);
            w.u(c.tpidr);
            let left = |d: Option<Instant>| {
                d.map_or(u64::MAX, |d| {
                    d.saturating_duration_since(now).as_nanos() as u64
                })
            };
            match &t.wait {
                None => w.u(0),
                Some((Wait::Futex { addr, mask }, _)) => {
                    w.u(1);
                    w.u(*addr);
                    w.u(*mask as u64);
                },
                Some((Wait::Sleep, _)) => w.u(2),
                Some((Wait::Retry { on_timeout }, _)) => {
                    w.u(3);
                    w.u(*on_timeout as u64);
                },
                Some((Wait::Blobs(names), _)) => {
                    w.u(4);
                    w.u(names.len() as u64);
                    names.iter().for_each(|n| w.b(n.as_bytes()));
                },
                Some((Wait::Vfork(child), _)) => {
                    w.u(5);
                    w.u(*child as u64);
                },
            }
            w.u(left(t.wait.as_ref().and_then(|(_, d)| *d)));
            w.u(left(t.resume_deadline));
            t.sig.save(&mut w);
            t.sched.save(&mut w);
        }
        // (Those of a space that processes share are each one's)
        let mut attached = Vec::new();
        for p in self.proc_list().filter(|p| p.zombie.is_none()) {
            attached.extend(p.mm.borrow().shm.iter().map(|(&at, &(id, len))| (p.pid, at, id, len)));
        }
        attached.sort_unstable();
        self.shm.save(&attached, &mut w);
        let pages = self.file_pages.borrow();
        w.u(pages.len() as u64);
        for (&(ino, off), &pa) in pages.iter() {
            w.u(ino);
            w.u(off);
            w.u(pa);
        }
        drop(pages);
        self.files.net.save_rights(&mut w);
        self.files.net.save_cm(&mut w);
        self.timers.save(&mut w, now);
        self.files.locks.save(&mut w);
        w.u(self.reap_orphans as u64);
        w.u((self.std == StdStreams::Plain) as u64);
        w.b(self.hostname.as_bytes());
        // ARMLUSRC's section, then its length
        let mut sec = W(Vec::new());
        let kept: Vec<&Proc> = self.proc_list().filter(|p| !p.reap).collect();
        sec.u(kept.len() as u64);
        for p in kept {
            sec.u(p.pid as u64);
            sec.u(p.started);
            sec.u(p.child_cpu);
            sec.b(&p.environ);
            sec.b(&p.auxv);
        }
        let len = sec.0.len() as u64;
        w.0.extend_from_slice(&sec.0);
        w.u(len);
        w.0
    }

    /// The process from its `save`, on a CPU the machine's snapshot was restored to (and the
    /// machine, for its filesystem). `asleep` is how long it was saved for: the monotonic clocks
    /// have gone on by that much, and what was due in it is due now (a timer that repeats counts
    /// each period it missed). The wall clock is the host's, and the CPU time stands still.
    pub fn restore<H: Host>(
        cpu: &mut Cpu<H>,
        board: Option<Arc<Board>>,
        data: &[u8],
        asleep: Duration,
    ) -> Result<Process, String> {
        // (At most the longest a timer is set for, so the clocks it moves don't overflow)
        let asleep = timer::clamp(asleep.as_nanos());
        // Which format it is (MAGIC says what each adds): 5 to 12
        let Some((ver, rest)) = MAGICS
            .iter()
            .enumerate()
            .find_map(|(i, m)| data.strip_prefix(&m[..]).map(|rest| (5 + i, rest)))
        else {
            return Err("not a process state".into());
        };
        let v6 = ver >= 6;
        let mut r = R(rest);
        let ram = cpu.mem().alias();
        let ram_size = r.u()?;
        if ram_size != ram.len() {
            return Err(format!(
                "the process had {ram_size} bytes of RAM, the machine {}",
                ram.len()
            ));
        }
        let purge = mm::purge_code(cpu);
        let mut frames = mm::Frames::new(ram.alias(), purge);
        frames.load(&mut r)?;
        let _asid = r.u()?;
        let filled = r.u()?;
        let next_id = r.u()? as i64;
        let mono_base = r.u()?.saturating_add(asleep);
        let cur = r.u()? as usize;
        let mut files = Files::load(&mut r, asleep)?;
        let tty = Tty::load(&mut r)?;
        let mut spaces = Vec::new();
        for _ in 0..r.u()? {
            spaces.push(mm::SharedMm::new(mm::Mm::load(&mut r, ram_size)?));
        }
        let mut all = BTreeMap::new();
        let mut timers = Timers::default();
        for _ in 0..r.u()? {
            let (pid, ppid, pgid, sid) =
                (r.u()? as i64, r.u()? as i64, r.u()? as i64, r.u()? as i64);
            let exit_signal = r.u()? as u32;
            let (ended, status) = (r.u()? != 0, r.u()? as u32 as i32);
            let space = r.u()?;
            let mm = match (ended, spaces.get(space as usize)) {
                (false, Some(m)) => m.clone(),
                (true, _) => mm::SharedMm::new(mm::Mm::husk()),
                (false, None) => return Err("a process has no address space".into()),
            };
            let fds = Files::load_fds(&mut r)?;
            let (cwd, umask) = (r.u()?, r.u()? as u32);
            let exe = r.b()?.to_vec();
            let sig = Signals::load(&mut r)?;
            // Before ARMLUSR6 every process was root
            let creds = if v6 { Creds::load(&mut r)? } else { Creds::default() };
            if v6 {
                timers.load_real(&mut r, pid, Instant::now(), asleep)?;
            }
            // Before ARMLUSR7 there were no groups nor AIO contexts
            let groups = if ver >= 7 { creds::load_groups(&mut r)? } else { Vec::new() };
            let aio = if ver >= 7 { aio::load(&mut r)? } else { BTreeMap::new() };
            // Before ARMLUSR9 no command line was kept: /proc gives the executable's path
            let cmdline = if ver >= 9 { r.b()?.to_vec() } else { Vec::new() };
            // Before ARMLUSRA nothing reaped orphans
            let orphan = ver >= 10 && r.u()? != 0;
            all.insert(
                pid,
                Proc {
                    pid,
                    ppid,
                    pgid,
                    sid,
                    mm,
                    fds,
                    exit_signal,
                    zombie: ended.then_some(status),
                    reap: false,
                    orphan,
                    cwd,
                    umask,
                    exe,
                    cmdline,
                    sig,
                    creds,
                    groups,
                    aio,
                    child_maxrss: 0,
                    // (ARMLUSRC's section at the end has these)
                    child_cpu: 0,
                    started: 1_000_000_000,
                    environ: Vec::new(),
                    auxv: Vec::new(),
                },
            );
        }
        let now = Instant::now();
        let at = |left: u64| {
            (left != u64::MAX).then(|| now + Duration::from_nanos(left.saturating_sub(asleep)))
        };
        let mut threads = Vec::new();
        for _ in 0..r.u()? {
            let (tid, pid, clear_tid, exited) = (r.u()? as i64, r.u()? as i64, r.u()?, r.u()? != 0);
            let mut x = [0; 31];
            for v in x.iter_mut() {
                *v = r.u()?;
            }
            let (sp, pc, flags) = (r.u()?, r.u()?, r.u()?);
            let mut v = [0u128; 32];
            for q in v.iter_mut() {
                *q = r.u()? as u128 | (r.u()? as u128) << 64;
            }
            let ctx = Ctx {
                x,
                sp,
                pc,
                nzcv: [
                    flags & 1 != 0,
                    flags & 2 != 0,
                    flags & 4 != 0,
                    flags & 8 != 0,
                ],
                v,
                fpcr: r.u()?,
                fpsr: r.u()?,
                tpidr: r.u()?,
            };
            let wait = match r.u()? {
                0 => None,
                1 => Some(Wait::Futex {
                    addr: r.u()?,
                    mask: r.u()? as u32,
                }),
                2 => Some(Wait::Sleep),
                3 => Some(Wait::Retry {
                    on_timeout: r.u()? as i64,
                }),
                4 => {
                    let n = r.u()?;
                    let names = (0..n)
                        .map(|_| r.b().map(|b| String::from_utf8_lossy(b).into_owned()))
                        .collect::<Result<_, _>>()?;
                    Some(Wait::Blobs(names))
                },
                5 => Some(Wait::Vfork(r.u()? as i64)),
                t => return Err(format!("unknown wait {t}")),
            };
            let deadline = at(r.u()?);
            let resume_deadline = at(r.u()?);
            if !all.contains_key(&pid) {
                return Err(format!("a thread of process {pid}, which is not there"));
            }
            threads.push(Thread {
                tid,
                pid,
                ctx,
                clear_tid,
                wait: wait.map(|w| (w, deadline)),
                resume_deadline,
                exited,
                tty_wait: false,
                rerun: None,
                sig: ThreadSig::load(&mut r)?,
                sched: if ver >= 7 { sched::Sched::load(&mut r)? } else { sched::Sched::default() },
            });
        }
        // Before ARMLUSR6 there was no System V shared memory
        let (mut shm, attached) = if v6 { shm::Shm::load(&mut r)? } else { Default::default() };
        let mut file_pages = BTreeMap::new();
        if v6 {
            for _ in 0..r.u()? {
                let (ino, off, pa) = (r.u()?, r.u()?, r.u()?);
                file_pages.insert((ino, off), pa);
            }
            files.net.load_rights(&mut r, ver)?;
        }
        let held: Vec<_> = spaces.iter().map(|m| m.borrow()).collect();
        mm::check_frames(
            &frames,
            held.iter().map(|m| &**m),
            shm.frames().chain(file_pages.values().copied()),
        )?;
        for m in &held {
            m.recount(&frames);
        }
        drop(held);
        shm.attach_all(&attached, &spaces, &frames);
        files.net.load_cm(&mut r, ver)?;
        // Before ARMLUSR7 only ITIMER_REAL was kept
        if ver >= 7 {
            timers.load(&mut r, now, asleep)?;
        }
        // File locks from ARMLUSR8 (before, every lock was granted and none kept)
        if ver >= 8 {
            files.locks = locks::Locks::load(&mut r)?;
        }
        let reap_orphans = ver >= 10 && r.u()? != 0;
        // Whether it has a terminal, and the hostname, from ARMLUSRB (before, the terminal and
        // "armless")
        let std = match if ver >= 11 { r.u()? } else { 0 } {
            0 => StdStreams::Terminal,
            1 => StdStreams::Plain,
            _ => return Err("bad standard streams".into()),
        };
        let hostname = if ver >= 11 {
            let name = String::from_utf8(r.b()?.to_vec()).map_err(|_| "bad hostname")?;
            if !valid_hostname(&name) {
                return Err("bad hostname".into());
            }
            name
        } else {
            "armless".into()
        };
        // ARMLUSRC's section: each process's start time, children's CPU time, environment and
        // auxiliary vector (before, the machine's start, none, and nothing), then its length
        if ver >= 12 {
            let before = r.0.len();
            for _ in 0..r.u()? {
                let pid = r.u()? as i64;
                let (started, child_cpu) = (r.u()?, r.u()?);
                let (environ, auxv) = (r.b()?.to_vec(), r.b()?.to_vec());
                let p = all.get_mut(&pid).ok_or("the section of a process that isn't there")?;
                p.started = started;
                p.child_cpu = child_cpu;
                p.environ = environ;
                p.auxv = auxv;
            }
            let read = (before - r.0.len()) as u64;
            if r.u()? != read {
                return Err("a section of the wrong length".into());
            }
        }
        files.check_refs(all.values().map(|p| &p.fds))?;
        // Watches of a state that did not say which description they are of: the one the number
        // is now, in the first process that has both it and the epoll instance
        files.resolve_watches(all.values().map(|p| &p.fds));
        // The first process is the one that runs
        let mut first = all.remove(&INIT).ok_or("no first process")?;
        files.fds = std::mem::take(&mut first.fds);
        setup_cpu(cpu);
        let mut p = Process {
            ram,
            ram_size,
            board,
            frames: RefCell::new(frames),
            asids: Cell::new((1, 0)),
            need: RefCell::new(Vec::new()),
            filled: Cell::new(filled),
            file_pages_written: RefCell::new(file_pages.keys().copied().collect()),
            file_pages: RefCell::new(file_pages),
            page_cache: RefCell::new(BTreeMap::new()),
            p: first,
            procs: all,
            threads,
            next_id,
            sig_dirty: true,
            files,
            tty,
            start: now,
            mono_base,
            output: Vec::new(),
            exit_code: None,
            fault: None,
            // Whatever waited on blobs asks for them again: the host that restores may not have them
            poked: true,
            epoch: 0,
            cur,
            cpu: 0,
            on_cpu: vec![None; cpu.machine.ncpus],
            spinning: 0,
            cpu_cur: vec![0; cpu.machine.ncpus],
            machine: cpu.machine.clone(),
            resume_deadline: None,
            reap_orphans,
            trace: false,
            trace_only: Vec::new(),
            stats: Stats::default(),
            shm,
            timers,
            spawned: BTreeMap::new(),
            hostname,
            std,
        };
        p.shm_reap_all();
        p.retake_refs();
        p.net_attach();
        let wanted: Vec<String> = p
            .threads
            .iter()
            .filter_map(|t| match &t.wait {
                Some((Wait::Blobs(b), _)) => Some(b.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        p.want_blobs(&wanted);
        p.sync_mmu(cpu);
        Ok(p)
    }
}

/// /dev/shm, where shm_open makes POSIX shared memory (glibc's and musl's): on Linux a tmpfs, here
/// a directory of the machine's filesystem anyone may write in, made if the image has none
/// (Supabase's Postgres keeps its dynamic shared memory there).
fn dev_shm(fs: &mut Fs) {
    use armless::dev::fs::S_IFDIR;
    let dev = match fs.lookup(ROOT, b"dev") {
        Ok(d) => d,
        Err(_) => match fs.create(ROOT, b"dev", S_IFDIR | 0o755, 0, 0, 0) {
            Ok(d) => d,
            Err(_) => return,
        },
    };
    if fs.lookup(dev, b"shm").is_err() {
        let _ = fs.create(dev, b"shm", S_IFDIR | 0o1777, 0, 0, 0);
    }
}

/// A whole file of the machine's filesystem, for exec (its blobs asked for when they aren't there).
pub(crate) fn read_all(board: &Board, ino: Ino) -> Result<Vec<u8>, ExecError> {
    exec_read(board, |fs| fs.read_all(ino))
}

/// What `read` gives of the machine's filesystem, for an exec: the blobs it needs are asked for.
pub(crate) fn exec_read<T>(
    board: &Board,
    read: impl FnOnce(&mut Fs) -> armless::dev::fs::Res<T>,
) -> Result<T, ExecError> {
    match board.with_fs(|fs| files::got(read(fs))) {
        Some(files::Got::Ok(v)) => Ok(v),
        Some(files::Got::Need(blobs)) => {
            board.want_blobs(&blobs);
            Err(ExecError::Need(blobs))
        },
        Some(files::Got::Err(e)) => Err(ExecError::Fail(format!("reading it: errno {}", -e))),
        None => Err(ExecError::Fail("the machine has no filesystem".into())),
    }
}

/// Whether `name` fits what a hostname is kept in: utsname's fields are 65 bytes, each with its
/// NUL. Checked for the one `exec` is given and the one a saved state has.
fn valid_hostname(name: &str) -> bool {
    name.len() <= 64 && !name.contains('\0')
}

/// The process state's format: ARMLUSRC (0.26) has, at the very end, a section with each process's start
/// time, its children's CPU time, its environment and auxiliary vector, followed by the section's
/// length (so a state cut back to ARMLUSRB is what is before it), and descriptions of directories
/// made here (files.rs, kind 16); ARMLUSRB (0.20) has whether there is a terminal and the hostname
/// (at the end, after whether orphans are reaped); ARMLUSRA has whether the first process reaps
/// orphans (at the end, after the file locks) and each process's orphan flag (after its command
/// line); ARMLUSR9 (0.19) has each process's command line (after its AIO contexts); ARMLUSR8
/// (0.17) has the file locks (locks.rs, at the end); ARMLUSR7 (0.16) has
/// each thread's scheduling (sched.rs) and the timers but ITIMER_REAL, with the CPU time they
/// count (timer.rs, at the end); ARMLUSR6 (0.15) has none of that; ARMLUSR5 (0.14) has neither
/// the ids, timers, shared memory, shared file pages nor descriptors in flight of 0.15. Each
/// still loads.
const MAGIC: &[u8; 8] = b"ARMLUSRC";
const MAGICS: [&[u8; 8]; 8] = [
    b"ARMLUSR5", b"ARMLUSR6", b"ARMLUSR7", b"ARMLUSR8", b"ARMLUSR9", b"ARMLUSRA", b"ARMLUSRB",
    MAGIC,
];

const _: () = {
    const fn send<T: Send>() {}
    send::<Process>();
};

/// The Rust programs in the docs, compiled by `cargo test` so that they stay right.
#[cfg(doctest)]
mod docs {
    #[doc = include_str!("../../docs/usage.md")]
    struct Usage;
    #[doc = include_str!("../../docs/native-api.md")]
    struct NativeApi;
    #[doc = include_str!("../../docs/guides/programs.md")]
    struct Programs;
}
