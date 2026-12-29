//! WebAssembly exports and imports: the boundary to `armless.js`.
//!
//! One machine per instance (per shared memory, with several CPUs). The JS
//! side only provides time, the JIT's code loader and a wake-up for host
//! events; everything else — devices included — runs here. Host input goes
//! in through the exports below, and what the host has to act on comes out
//! of `armless_events` as a byte stream:
//!
//! ```text
//! u8 type, u32 id, u32 port, u32 length, bytes
//! 1 serial output   2 console output   3 blob wanted (name)
//! 4 tcp open (host) 5 tcp connected    6 tcp data
//! 7 tcp eof         8 tcp closed
//! 9 http request: method, url, headers (each a u32-length-prefixed string, headers after a
//!   u32 count as name/value pairs), then the body
//! 10 websocket open: url (u32-length-prefixed), then the protocols joined with ","
//! 11 websocket message (port: 1 text, 0 binary)   12 websocket close (port: code)
//! ```
//!
//! With several CPUs (`armless-smp.wasm`) every vCPU worker instantiates the
//! module on the shared memory and attaches to its CPU; the main thread's
//! instance serves host calls, and pauses the workers for snapshots.

use std::sync::atomic::Ordering;

use crate::board::{BoardHost, Platform};
use crate::cpu::{Cpu, Exit, StopReason};
use crate::dev::{DeviceConfig, Event};
use crate::jit::Link;
use crate::vm::{BootError, Config, StateLoader, StateSaver, Vm};

// SAFETY: armless.js provides these, with these signatures. None has preconditions: they take
// numbers, and `jit_compile` only reads the bytes it is given.
#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
unsafe extern "C" {
    /// Monotonic milliseconds.
    safe fn microtick() -> f64;
    /// Milliseconds since the Unix epoch (`Date.now()`).
    safe fn wall_clock_ms() -> f64;
    /// Compile the JIT module at ptr/len into table slot `table_index`
    /// (asynchronously; JS calls armless_jit_ready). Returns 0 if unsupported.
    safe fn jit_compile(table_index: u32, ptr: u32, len: u32) -> u32;
    /// Events are waiting (called once until they are drained).
    safe fn host_notify();
}

// Native stand-ins so `cargo check --features wasm-api` type-checks this file.
#[cfg(not(target_arch = "wasm32"))]
fn microtick() -> f64 {
    0.0
}
#[cfg(not(target_arch = "wasm32"))]
fn wall_clock_ms() -> f64 {
    0.0
}
#[cfg(not(target_arch = "wasm32"))]
fn jit_compile(_table_index: u32, _ptr: u32, _len: u32) -> u32 {
    0
}
#[cfg(not(target_arch = "wasm32"))]
extern "C" fn host_notify() {}

pub struct JsPlatform;

impl Platform for JsPlatform {
    fn now_ns(&mut self) -> u64 {
        (microtick() * 1e6) as u64
    }

    fn wall_clock_secs(&mut self) -> u64 {
        (wall_clock_ms() / 1000.0) as u64
    }

    fn jit_compile(&mut self, table_index: u32, wasm: &[u8]) -> bool {
        COMPILES.with(|c| c.set(c.get().wrapping_add(1)));
        jit_compile(
            table_index,
            wasm.as_ptr() as usize as u32,
            wasm.len() as u32,
        ) != 0
    }

    fn yield_now(&mut self) {
        // vCPU workers may block: sleep ~20 µs so the vCPU we wait for can run.
        crate::smp::pause_thread();
    }
}

// For crates that add exports of their own to the same module (armless-user, whose cdylib is
// armless.wasm): the clocks JavaScript gives, the machine, and the plumbing of the exports below.

/// Monotonic milliseconds (`performance.now()`): the clock `armless_wake_ms` is in.
pub fn now_ms() -> f64 {
    microtick()
}

/// Milliseconds since the Unix epoch (`Date.now()`).
pub fn wall_ms() -> f64 {
    wall_clock_ms()
}

/// How many blocks this instance has had compiled: a worker marks them ready between runs, so a run that asked
/// for some is better short.
pub fn compiles() -> u32 {
    COMPILES.with(|c| c.get())
}

/// The CPU this instance drives (`armless_smp_attach`)
pub fn current_cpu() -> usize {
    CURRENT.with(|c| c.get())
}

/// Has the host look for events now (`host_notify`).
pub fn notify_host() {
    host_notify();
}

fn js_clock() -> u64 {
    (wall_clock_ms() / 1000.0) as u64
}

pub type JsCpu = Cpu<BoardHost<JsPlatform>>;

/// The size of a piece of `armless_save_next`
const SAVE_PIECE: usize = 1 << 20;

/// The machine, shared by every instance on the same memory: null until `armless_create` leaks one
/// into it.
static VM: std::sync::atomic::AtomicPtr<Vm<JsPlatform>> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

std::thread_local! {
    /// Blocks this instance's CPU gave to be compiled (`compiles`)
    static COMPILES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The CPU this instance drives (`armless_smp_attach`); CPU 0 by default.
    static CURRENT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Each instance's own results, read back by the JavaScript that made the call: with several
    // CPUs, one worker per CPU shares the memory, and a static here would be every worker's
    /// Output of the last call that returned a length.
    static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The pages of the JIT profile still to compile (`armless_jit_prewarm`), the next one last.
    static PROFILE: std::cell::RefCell<Vec<crate::jit::profile::Page>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Last error message.
    static ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// A snapshot being restored (on the main thread), and its decompressor.
    static LOADER: std::cell::RefCell<Option<(StateLoader, Option<crate::zstd::Stream>)>> =
        const { std::cell::RefCell::new(None) };
    /// A snapshot being saved in pieces (on the main thread).
    static SAVER: std::cell::RefCell<Option<StateSaver>> = const { std::cell::RefCell::new(None) };
    /// When `armless_run` returned 1: when to run again, in microtick() ms, or -1.
    static WAKE_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(-1.0) };
}

pub fn vm() -> &'static mut Vm<JsPlatform> {
    let vm = VM.load(Ordering::Acquire);
    assert!(!vm.is_null(), "armless_create not called");
    // SAFETY: not null, so a leaked box (`armless_create`), never freed. `armless_create` sets
    // it before any other export runs, and nothing replaces it. Each instance (a thread) uses its
    // own CPU of it, and the main thread touches the rest only while the workers are paused
    // (snapshots) or through the board's locks.
    unsafe { &mut *vm }
}

fn cpu() -> &'static mut JsCpu {
    let i = CURRENT.with(|c| c.get());
    &mut vm().cpus[i]
}

pub fn set_error(e: impl Into<String>) {
    ERROR.with_borrow_mut(|err| *err = e.into());
}

/// 0, or -1 with the error kept for `armless_error`.
fn status<T>(r: Result<T, String>) -> i32 {
    match r {
        Ok(_) => 0,
        Err(e) => {
            set_error(e);
            -1
        },
    }
}

/// `status` of providing the blob `name`: one that can't be had fails the reads that wait for it.
fn blob_status(name: &str, r: Result<(), String>) -> i32 {
    if r.is_err() {
        vm().board.blob_failed(name);
    }
    status(r)
}

/// Puts `data` where `armless_buf` points and returns its length.
pub fn out(data: Vec<u8>) -> u32 {
    BUF.with_borrow_mut(|buf| {
        *buf = data;
        buf.len() as u32
    })
}

/// The bytes JavaScript wrote at `ptr` (in memory it got from `armless_alloc`).
///
/// # Safety
/// `ptr..ptr + len` is memory of this instance that nothing changes while the slice lives.
pub unsafe fn slice<'a>(ptr: u32, len: u32) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        // SAFETY: the caller's promise
        unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) }
    }
}

/// # Safety
/// As for `slice`.
pub unsafe fn string(ptr: u32, len: u32) -> String {
    // SAFETY: the caller's promise
    String::from_utf8_lossy(unsafe { slice(ptr, len) }).into_owned()
}

/// Device flags for `armless_create`.
pub const DEV_CONSOLE: u32 = 1;
pub const DEV_FS: u32 = 2;
pub const DEV_NET: u32 = 4;
/// virtio-balloon with free page reporting (`DeviceConfig::free_page_reporting`)
pub const DEV_BALLOON: u32 = 8;

/// Create the machine: `memory_mb` MiB of RAM, `ncpus` CPUs (more than one
/// needs armless-smp.wasm), devices per DEV_* flags; `mac_ptr` points to 6
/// bytes (0 = default MAC). Returns 0, or -1 (see `armless_error`).
///
/// # Safety
/// `mac_ptr` must be 0 or point to 6 readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_create(
    memory_mb: u32,
    ncpus: u32,
    flags: u32,
    mac_ptr: u32,
) -> i32 {
    if ncpus > 1 && !cfg!(target_feature = "atomics") {
        set_error("several CPUs need armless-smp.wasm");
        return -1;
    }
    let mut devices = DeviceConfig {
        console: flags & DEV_CONSOLE != 0,
        fs_tag: (flags & DEV_FS != 0).then(|| "host9p".to_string()),
        net: flags & DEV_NET != 0,
        free_page_reporting: flags & DEV_BALLOON != 0,
        ..Default::default()
    };
    if mac_ptr != 0 {
        devices.mac.copy_from_slice(slice(mac_ptr, 6));
    }
    let memory_size = (memory_mb as u64) << 20;
    let config = Config {
        memory_size,
        cpus: ncpus as usize,
        devices,
    };
    match Vm::new(config, js_clock, |_| JsPlatform) {
        Ok(v) => {
            #[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
            {
                let m = v.board.machine().clone();
                // SAFETY: notifies (wakes) waiters on an atomic of the machine, which `m` keeps.
                m.clone().set_waker(Box::new(move |cpu| unsafe {
                    // Wake the worker waiting (Atomics.wait) on this CPU's counter.
                    core::arch::wasm32::memory_atomic_notify(
                        m.cpus[cpu].wake.as_ptr() as *mut i32,
                        u32::MAX,
                    );
                }));
            }
            v.board.set_notify(Box::new(|| host_notify()));
            // armless.js says what it did with each connection's data (armless_tcp_consumed)
            v.board.set_tcp_flow_control(true);
            v.board.set_local_relay(true);
            VM.store(Box::into_raw(Box::new(v)), Ordering::Release);
            0
        },
        Err(e) => {
            set_error(e);
            -1
        },
    }
}

/// The 9p filesystem's budget for decompressed file contents, in MiB.
#[no_mangle]
pub extern "C" fn armless_set_fs_cache(mb: u32) {
    vm().board.set_fs_cache((mb as usize) << 20);
}

/// Holds what the guest's writes keep in the module's memory to `bytes` more than they keep now
/// (negative: no limit, as by default); see `Board::set_fs_write_limit`. It stays across restores
/// and `armless_fs_load`. 0, or -1 if the machine has no filesystem.
#[no_mangle]
pub extern "C" fn armless_set_fs_write_limit(bytes: f64) -> i32 {
    let limit = (bytes >= 0.0).then_some(bytes as u64);
    if vm().board.set_fs_write_limit(limit) {
        0
    } else {
        set_error("this machine has no 9p filesystem");
        -1
    }
}

/// The most each CPU keeps of pre-decoded instructions, in MiB (24 by default, 64 at most). Set before the machine runs:
/// what a CPU allocated past it stays.
#[no_mangle]
pub extern "C" fn armless_set_predecode(mb: u32) {
    for c in vm().cpus.iter_mut() {
        c.jit.pre.set_limit((mb as usize) << 20);
    }
}

/// Last error message: pointer (length from `armless_error_len`).
#[no_mangle]
pub extern "C" fn armless_error() -> u32 {
    ERROR.with_borrow(|e| e.as_ptr() as u32)
}

#[no_mangle]
pub extern "C" fn armless_error_len() -> u32 {
    ERROR.with_borrow(|e| e.len() as u32)
}

/// Output of the last call that returned a length.
#[no_mangle]
pub extern "C" fn armless_buf() -> u32 {
    BUF.with_borrow(|b| b.as_ptr() as u32)
}

// ------------------------------------------------------------ RAM banks

/// The memories RAM of `memory_mb` MiB needs above 4 GiB (`crate::banks`): 0 for a machine of at
/// most 3 GiB, which this module's memory holds.
#[no_mangle]
pub extern "C" fn armless_banks_needed(memory_mb: u32) -> u32 {
    crate::banks::needed((memory_mb as u64) << 20)
}

/// The module that reaches `banks` memories for this one (at `armless_buf`, its length returned):
/// shared ones if `shared`.
#[no_mangle]
pub extern "C" fn armless_bank_module(banks: u32, shared: u32) -> u32 {
    out(crate::banks::module(banks, shared != 0))
}

/// The host made `banks` memories and put the bank module's functions in the table at
/// `banks::SLOT_BASE`; where that is, for it to check.
#[no_mangle]
pub extern "C" fn armless_set_banks(banks: u32) -> u32 {
    #[cfg(target_arch = "wasm32")]
    crate::banks::call::BANKS.store(banks, std::sync::atomic::Ordering::Relaxed);
    let _ = banks;
    crate::banks::SLOT_BASE
}

// ------------------------------------------------------------------ SMP

/// Make this instance (a vCPU worker) drive CPU `index`.
#[no_mangle]
pub extern "C" fn armless_smp_attach(index: u32) -> i32 {
    if (index as usize) < vm().cpus.len() {
        CURRENT.with(|c| c.set(index as usize));
        // A worker may block (Atomics.wait), which a page's own thread may not
        crate::smp::set_may_block();
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn armless_smp_ncpus() -> u32 {
    vm().cpus.len() as u32
}

/// Address of CPU `index`'s wake counter: a worker whose CPU is idle waits
/// on it with Atomics.wait (read it before armless_run, wait while unchanged).
#[no_mangle]
pub extern "C" fn armless_smp_wake_addr(index: u32) -> u32 {
    vm().machine().cpus[index as usize].wake.as_ptr() as u32
}

/// How many host cores the vCPU workers can use (navigator.hardwareConcurrency).
#[no_mangle]
pub extern "C" fn armless_smp_host_cores(n: u32) {
    vm().machine().host_cores.store(n, Ordering::Relaxed);
}

/// How waiting CPUs behave: 0 adaptive (the default), 1 by spin count as in armless 0.12. Returns
/// the policy before, or -1 for another value.
#[no_mangle]
pub extern "C" fn armless_smp_policy(policy: u32) -> i32 {
    if policy > crate::smp::POLICY_SPIN_COUNT {
        return -1;
    }
    let m = vm().machine();
    let before = m.policy.swap(policy, Ordering::Relaxed);
    // A policy starts with nothing learned
    m.slow_waits.store(0, Ordering::Relaxed);
    before as i32
}

/// Ask every CPU to stop (power off); workers' armless_run then returns 2.
#[no_mangle]
pub extern "C" fn armless_smp_stop() {
    vm().machine().request_stop(crate::smp::STOP_POWER_OFF);
}

/// Mark this instance's CPU idle while its worker is paused (so CPUs still
/// running don't wait for it to acknowledge TLB invalidations).
#[no_mangle]
pub extern "C" fn armless_smp_parked() {
    let i = CURRENT.with(|c| c.get());
    vm().machine().cpus[i]
        .run_state
        .store(crate::smp::RUN_IDLE, Ordering::SeqCst);
}

/// SMP statistics: 0 broadcast TLBIs, 1 DSB waits, 2 IC invalidations, 3 kicks.
#[no_mangle]
pub extern "C" fn armless_smp_stat(which: u32) -> f64 {
    vm().machine()
        .stats
        .get(which as usize)
        .map_or(0.0, |s| s.load(Ordering::Relaxed) as f64)
}

// ------------------------------------------------------------- memory

/// Scratch allocation for passing data in.
#[no_mangle]
pub extern "C" fn armless_alloc(len: u32) -> u32 {
    let mut v = vec![0u8; len as usize].into_boxed_slice();
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p as u32
}

/// # Safety
/// `ptr`/`len` must come from `armless_alloc`.
#[no_mangle]
pub unsafe extern "C" fn armless_free(ptr: u32, len: u32) {
    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
        ptr as *mut u8,
        len as usize,
    )));
}

/// Aligned allocation that is never freed (vCPU worker stacks and TLS blocks): 0 if there is no
/// memory, or `align` is not a power of two.
#[no_mangle]
pub extern "C" fn armless_alloc_aligned(len: u32, align: u32) -> u32 {
    let Ok(layout) =
        std::alloc::Layout::from_size_align(len.max(1) as usize, align.max(1) as usize)
    else {
        return 0;
    };
    // SAFETY: never zero-sized (`max(1)`); never freed.
    unsafe { std::alloc::alloc_zeroed(layout) as u32 }
}

/// Gives back the big blocks that the allocator keeps to hand out again (see heap.rs): the host calls it when the
/// machine is up and its memory is about to be measured.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn armless_heap_flush() {
    crate::heap::flush();
}

/// What the instance's memory holds, as JSON (the length; the text is at `armless_buf`): the guest's RAM, the heap (what
/// the allocator has handed out, its peak, the big blocks, the freed ones it keeps) and the file system's contents, with
/// the size of the whole linear memory. The memory of a wasm instance never shrinks and the host cannot see inside it,
/// so this is how a host tells what the part of it outside the guest's RAM is made of.
#[no_mangle]
pub extern "C" fn armless_mem_report() -> u32 {
    let vm = vm();
    let fs = vm.board.devices.lock().fs_stats();
    // [live, peak, large, kept]; a native build has no wasm memory and no counting allocator
    #[cfg(target_arch = "wasm32")]
    let (memory, heap) = {
        let h = crate::heap::stats();
        (
            (core::arch::wasm32::memory_size::<0>() as u64) << 16,
            (h.live, h.peak, h.large, h.kept),
        )
    };
    #[cfg(not(target_arch = "wasm32"))]
    let (memory, heap) = (0u64, (0usize, 0usize, 0usize, 0usize));
    let j = &vm.cpus[0].jit;
    // Every CPU has a pre-decoded cache and JIT tables of its own
    let (mut pre_slots, mut pre_bytes, mut jit_bytes, mut jit_pages) = (0usize, 0usize, 0usize, 0usize);
    for c in vm.cpus.iter() {
        let (s, b) = c.jit.pre.bytes();
        pre_slots += s;
        pre_bytes += b;
        let (jb, jp) = c.jit.bytes();
        jit_bytes += jb;
        jit_pages += jp;
    }
    out(format!(
        concat!(
            "{{\"memory\":{},\"guest_ram\":{},\"guest_ram_at\":{},",
            "\"heap\":{{\"live\":{},\"peak\":{},\"large\":{},\"kept\":{}}},",
            "\"fs\":{{\"inodes\":{},\"cached_blobs\":{},\"cached_bytes\":{},\"cache_limit\":{},",
            "\"written_buffers\":{},\"written_bytes\":{},\"written_capacity\":{}}},",
            "\"jit\":{{\"compiled\":{},\"flushes\":{},\"cpus\":{},\"table_bytes\":{},\"pages\":{}}},",
            "\"predecode\":{{\"slots\":{},\"bytes\":{}}},\"smp\":{}}}"
        ),
        memory,
        vm.board.io.mem.len(),
        // Where the RAM is in the memory; `armless_mem_ptr` also marks it written, which a report must not do
        vm.board.io.mem.as_ptr() as usize,
        heap.0,
        heap.1,
        heap.2,
        heap.3,
        fs.inodes,
        fs.cached_blobs,
        fs.cached_bytes,
        fs.cache_limit,
        fs.written_buffers,
        fs.written_bytes,
        fs.written_capacity,
        j.compiled,
        j.flushes,
        vm.cpus.len(),
        jit_bytes,
        jit_pages,
        pre_slots,
        pre_bytes,
        vm.machine().report_json(&vm.cpus.iter().map(|c| c.insn_count).collect::<Vec<_>>()),
    ).into_bytes())
}

#[no_mangle]
pub extern "C" fn armless_mem_ptr() -> u32 {
    // The page may write RAM through it
    vm().board.io.mem.mark_written();
    vm().board.io.mem.as_ptr() as u32
}

#[no_mangle]
pub extern "C" fn armless_mem_size() -> u32 {
    // In MiB-sized machines, RAM below 4 GiB: what `armless_mem_ptr` points at
    crate::board::ram_low(vm().board.io.mem.len()) as u32
}

// --------------------------------------------------------------- boot

/// Boot a kernel (raw Image, gzip, zstd or EFI zboot) with an optional
/// initrd. Returns 0, or -1 (see `armless_error`).
///
/// # Safety
/// Pointers must reference `len` readable bytes in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn armless_boot_linux(
    k: u32,
    k_len: u32,
    rd: u32,
    rd_len: u32,
    cmd: u32,
    cmd_len: u32,
) -> i32 {
    let initrd = (rd_len > 0).then(|| slice(rd, rd_len));
    status(vm().boot_linux(slice(k, k_len), initrd, &string(cmd, cmd_len)))
}

/// Boot the kernel and initrd under /boot in the 9p filesystem. Returns 0
/// when booted, 1 when files are still being fetched (blob events were
/// raised: provide them, then call again), -1 on failure.
///
/// # Safety
/// `cmd` must reference `cmd_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_boot_from_fs(cmd: u32, cmd_len: u32) -> i32 {
    match vm().boot_from_fs(&string(cmd, cmd_len)) {
        Ok(_) => 0,
        Err(BootError::Need(blobs)) => {
            for b in blobs {
                if !vm().board.has_blob(&b) {
                    vm().board.io.out.push(Event::Blob(b));
                }
            }
            1
        },
        Err(BootError::Fail(e)) => {
            set_error(e);
            -1
        },
    }
}

/// Load a raw binary at `addr` and start there (bare-metal tests).
///
/// # Safety
/// `ptr` must reference `len` readable bytes in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn armless_boot_raw(ptr: u32, len: u32, addr: u32) -> i32 {
    status(crate::boot_raw(&mut vm().cpus[0], slice(ptr, len), addr as u64))
}

// ---------------------------------------------------------------- run

/// Run up to `budget` instructions on this instance's CPU. Returns:
/// 0 = budget used, 1 = idle (see `armless_wake_ms`), 2 = power off,
/// 3 = reset, 4 = halt instruction, 5 = other stop (see `armless_pc`).
#[no_mangle]
pub extern "C" fn armless_run(budget: u32) -> i32 {
    match cpu().run(budget as u64) {
        Exit::Budget => 0,
        Exit::Idle { wake_ns } => {
            WAKE_MS.set(wake_ns.map_or(-1.0, |n| n as f64 / 1e6));
            1
        },
        Exit::Stop(StopReason::PowerOff) => 2,
        Exit::Stop(StopReason::Reset) => 3,
        Exit::Stop(StopReason::Halt(_)) => 4,
        Exit::Stop(_) => 5,
    }
}

/// After `armless_run` returned 1: microtick() time at which to resume, or -1
/// if only an interrupt can wake the guest.
#[no_mangle]
pub extern "C" fn armless_wake_ms() -> f64 {
    WAKE_MS.get()
}

#[no_mangle]
pub extern "C" fn armless_pc() -> f64 {
    cpu().pc as f64
}

/// The exact PC (`armless_pc` is a double, which loses the low bits of an address in the kernel's half
/// of the address space), for a host that samples where the guest is.
#[no_mangle]
pub extern "C" fn armless_pc64() -> i64 {
    cpu().pc as i64
}

/// The current exception level: 0 (user) or 1 (kernel).
#[no_mangle]
pub extern "C" fn armless_el() -> i32 {
    cpu().el as i32
}

#[no_mangle]
pub extern "C" fn armless_insn_count() -> f64 {
    vm().cpus.iter().map(|c| c.insn_count).sum::<u64>() as f64
}

// ------------------------------------------------------------- events

/// Serialise and drain pending events; returns the length (see `armless_buf`).
#[no_mangle]
pub extern "C" fn armless_events() -> u32 {
    let mut b = Vec::new();
    let mut put = |ty: u8, id: u32, port: u32, data: &[u8]| {
        b.push(ty);
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&port.to_le_bytes());
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(data);
    };
    for e in vm().board.events() {
        match e {
            Event::Serial(d) => put(1, 0, 0, &d),
            Event::Console(d) => put(2, 0, 0, &d),
            Event::Blob(n) => put(3, 0, 0, n.as_bytes()),
            Event::TcpOpen { id, host, port } => put(4, id, port as u32, host.as_bytes()),
            Event::TcpConnected { id } => put(5, id, 0, &[]),
            Event::TcpData { id, data } => put(6, id, 0, &data),
            Event::TcpEof { id } => put(7, id, 0, &[]),
            Event::TcpClosed { id } => put(8, id, 0, &[]),
            Event::HttpRequest {
                id,
                method,
                url,
                headers,
                body,
            } => {
                let mut d = Vec::new();
                let s = |d: &mut Vec<u8>, v: &str| {
                    d.extend_from_slice(&(v.len() as u32).to_le_bytes());
                    d.extend_from_slice(v.as_bytes());
                };
                s(&mut d, &method);
                s(&mut d, &url);
                d.extend_from_slice(&(headers.len() as u32).to_le_bytes());
                for (k, v) in &headers {
                    s(&mut d, k);
                    s(&mut d, v);
                }
                d.extend_from_slice(&body);
                put(9, id, 0, &d)
            },
            Event::WsOpen { id, url, protocols } => {
                let mut d = (url.len() as u32).to_le_bytes().to_vec();
                d.extend_from_slice(url.as_bytes());
                d.extend_from_slice(protocols.join(",").as_bytes());
                put(10, id, 0, &d)
            },
            Event::WsMessage { id, text, data } => put(11, id, text as u32, &data),
            Event::WsClose { id, code } => put(12, id, code as u32, &[]),
        }
    }
    out(b)
}

// --------------------------------------------------------- host input

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_console_input(ptr: u32, len: u32) {
    vm().board.console_input(slice(ptr, len));
}

#[no_mangle]
pub extern "C" fn armless_console_pending() -> u32 {
    vm().board.console_pending() as u32
}

#[no_mangle]
pub extern "C" fn armless_console_resize(cols: u32, rows: u32) {
    vm().board.console_resize(cols as u16, rows as u16);
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_serial_input(ptr: u32, len: u32) {
    vm().board.serial_input(slice(ptr, len));
}

/// Load v86's filesystem.json. Returns 0 or -1.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_fs_load(ptr: u32, len: u32) -> i32 {
    status(vm().board.load_filesystem(slice(ptr, len)))
}

/// Which build of the Vulkan driver the guest's programs can load: 1 for musl, 2 for glibc, 0 for none.
#[no_mangle]
pub extern "C" fn armless_guest_libc() -> u32 {
    match vm().board.guest_libc() {
        None => 0,
        Some(crate::vm::GuestLibc::Musl) => 1,
        Some(crate::vm::GuestLibc::Gnu) => 2,
    }
}

/// Put the Vulkan driver (zstd or raw) into the guest's filesystem, before it starts. Returns 0 or -1.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_vulkan_driver(ptr: u32, len: u32) -> i32 {
    status(vm().board.install_vulkan_driver(slice(ptr, len)))
}

/// Provide a blob (zstd or raw). Returns 0 or -1.
///
/// # Safety
/// Pointers must reference readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_blob(name: u32, name_len: u32, data: u32, data_len: u32) -> i32 {
    let n = string(name, name_len);
    blob_status(&n, vm().board.provide_blob(&n, slice(data, data_len).to_vec()))
}

/// Room for a blob that the host decompresses itself: `len` bytes that are not cleared, for the host to fill
/// (up to `len`, which a frame that does not state its size makes an upper bound) and then hand to
/// `armless_blob_raw`, which takes the block over (nothing copies it); a host that does not use it gives the block
/// back with `armless_free`.
#[no_mangle]
pub extern "C" fn armless_blob_buf(len: u32) -> u32 {
    // A Vec of bytes has exactly the capacity asked for, so this is the block `Vec::from_raw_parts`
    // takes back in `armless_blob_raw` (and `armless_free` frees: the same size, alignment 1).
    let mut block = std::mem::ManuallyDrop::new(Vec::<u8>::with_capacity(len.max(1) as usize));
    block.as_mut_ptr() as u32
}

/// Provide a blob that is already decompressed, in a block from `armless_blob_buf(data_cap)` of which the first
/// `data_len` bytes are written. The block becomes the blob's contents, cut to `data_len` (the tail goes back to
/// the allocator). Returns 0 or -1.
///
/// # Safety
/// `data` must come from `armless_blob_buf(data_cap)`, with `data_len <= data_cap`, and must not be used or freed
/// afterwards; `name` must reference `name_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_blob_raw(
    name: u32,
    name_len: u32,
    data: u32,
    data_len: u32,
    data_cap: u32,
) -> i32 {
    let n = string(name, name_len);
    // The block was allocated with the size max(cap, 1): a Vec of capacity 0 frees nothing, so the byte of an
    // empty blob stays (there is no such blob in an image)
    let mut raw = Vec::from_raw_parts(data as *mut u8, data_len as usize, data_cap as usize);
    raw.shrink_to_fit();
    blob_status(&n, vm().board.provide_raw_blob(&n, raw))
}

/// # Safety
/// `name` must reference `name_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_blob_failed(name: u32, name_len: u32) {
    vm().board.blob_failed(&string(name, name_len));
}

/// # Safety
/// `name` must reference `name_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_has_blob(name: u32, name_len: u32) -> u32 {
    vm().board.has_blob(&string(name, name_len)) as u32
}

#[no_mangle]
pub extern "C" fn armless_tcp_accept(id: u32) {
    vm().board.tcp_accept(id);
}

#[no_mangle]
pub extern "C" fn armless_tcp_refuse(id: u32) {
    vm().board.tcp_refuse(id);
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_tcp_send(id: u32, ptr: u32, len: u32) {
    vm().board.tcp_send(id, slice(ptr, len));
}

/// The page is done with `n` bytes of connection `id`'s data (flow control: `Board::tcp_consumed`).
#[no_mangle]
pub extern "C" fn armless_tcp_consumed(id: u32, n: u32) {
    vm().board.tcp_consumed(id, n as usize);
}

#[no_mangle]
pub extern "C" fn armless_tcp_buffered(id: u32) -> u32 {
    vm().board.tcp_buffered(id) as u32
}

#[no_mangle]
pub extern "C" fn armless_tcp_close(id: u32) {
    vm().board.tcp_close(id);
}

#[no_mangle]
pub extern "C" fn armless_tcp_abort(id: u32) {
    vm().board.tcp_abort(id);
}

/// Connect to the guest's TCP `port`: returns the connection id (0 = no network).
#[no_mangle]
pub extern "C" fn armless_tcp_connect(port: u32) -> u32 {
    vm().board.tcp_connect(port as u16).unwrap_or(0)
}

/// The site's CA (`tls.json`): HTTPS on port 443 is terminated in the machine. 0 or -1.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_tls(ptr: u32, len: u32) -> i32 {
    status(vm().board.set_tls(slice(ptr, len)))
}

/// Randomness (from crypto.getRandomValues) for TLS.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_seed(ptr: u32, len: u32) {
    vm().board.seed(slice(ptr, len));
}

/// Answer an HTTP request event: status, reason, headers as "name\0value\0..." pairs.
///
/// # Safety
/// Pointers must reference readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_http_respond(
    id: u32,
    status: u32,
    reason: u32,
    reason_len: u32,
    hdrs: u32,
    hdrs_len: u32,
) {
    let text = string(hdrs, hdrs_len);
    let parts: Vec<&str> = text.split('\0').collect();
    let headers: Vec<(String, String)> = parts
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[k, v]| (k.to_string(), v.to_string()))
        .collect();
    vm().board
        .http_respond(id, status as u16, &string(reason, reason_len), &headers);
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_http_body(id: u32, ptr: u32, len: u32) {
    vm().board.http_body(id, slice(ptr, len));
}

#[no_mangle]
pub extern "C" fn armless_http_end(id: u32) {
    vm().board.http_end(id);
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_http_fail(id: u32, ptr: u32, len: u32) {
    vm().board.http_fail(id, &string(ptr, len));
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_ws_accept(id: u32, ptr: u32, len: u32) {
    vm().board.ws_accept(id, &string(ptr, len));
}

/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_ws_send(id: u32, text: u32, ptr: u32, len: u32) {
    vm().board.ws_send(id, text != 0, slice(ptr, len));
}

#[no_mangle]
pub extern "C" fn armless_ws_close(id: u32, code: u32) {
    vm().board.ws_close(id, code as u16);
}

#[no_mangle]
pub extern "C" fn armless_tick(now_ms: f64) {
    vm().board.tick(now_ms as u64);
}

// -------------------------------------------------------------- state

/// Snapshot of the whole machine (CPUs stopped); returns its length (see
/// `armless_buf`). Uncompressed.
#[no_mangle]
pub extern "C" fn armless_save_state() -> u32 {
    let v = vm();
    let mut cpus: Vec<&mut JsCpu> = v.cpus.iter_mut().collect();
    out(crate::vm::save_state(&v.board, &mut cpus))
}

/// Start a snapshot that the host reads in pieces with `armless_save_next`, instead of the one
/// buffer of `armless_save_state` (whose size is the snapshot's: the host's memory has to hold
/// it, and a wasm heap does not shrink again). The CPUs must stay stopped until the end. 0 or -1.
#[no_mangle]
pub extern "C" fn armless_save_begin() -> i32 {
    let v = vm();
    let mut cpus: Vec<&mut JsCpu> = v.cpus.iter_mut().collect();
    let n = cpus.len();
    status(StateSaver::new(&v.board, &mut cpus, n).map(|saver| SAVER.set(Some(saver))))
}

/// The next piece (about 1 MiB) of the snapshot of `armless_save_begin`: its length (see
/// `armless_buf`), or 0 when the snapshot has been given out. The bytes are those of
/// `armless_save_state`, in order.
#[no_mangle]
pub extern "C" fn armless_save_next() -> u32 {
    SAVER.with_borrow_mut(|s| {
        let Some(saver) = s.as_mut() else {
            return 0;
        };
        let more = BUF.with_borrow_mut(|buf| {
            buf.clear();
            buf.reserve_exact(SAVE_PIECE + 8192);
            saver
                .next(&vm().board, buf, SAVE_PIECE)
                .then_some(buf.len() as u32)
        });
        if more.is_none() {
            *s = None;
        }
        more.unwrap_or(0)
    })
}

/// Drop the snapshot of `armless_save_begin` before it was all given out (the host could not write
/// what it got): its header and state are freed, which only the last piece does otherwise.
#[no_mangle]
pub extern "C" fn armless_save_abort() {
    SAVER.set(None);
}

/// Move the guest's clocks forward by `ms` milliseconds (call after a restore, with the time the
/// machine was not running; see `Board::advance_clock`).
#[no_mangle]
pub extern "C" fn armless_clock_advance(ms: f64) {
    vm().board.advance_clock((ms * 1e6) as u64);
}

/// Start restoring a snapshot; `compressed` = the data fed is zstd.
#[no_mangle]
pub extern "C" fn armless_state_begin(compressed: u32) {
    let loader = StateLoader::new(&vm().board);
    let stream = (compressed != 0).then(crate::zstd::Stream::new);
    LOADER.set(Some((loader, stream)));
}

/// Feed snapshot bytes. Returns 0 or -1 (see `armless_error`).
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_state_feed(ptr: u32, len: u32) -> i32 {
    // SAFETY: the caller's promise, passed on
    LOADER.with_borrow_mut(|l| unsafe { state_feed(l, ptr, len) })
}

/// # Safety
/// As for `armless_state_feed`.
unsafe fn state_feed(
    l: &mut Option<(StateLoader, Option<crate::zstd::Stream>)>,
    ptr: u32,
    len: u32,
) -> i32 {
    let Some((loader, stream)) = l.as_mut() else {
        return -1;
    };
    let board = &vm().board;
    let data = slice(ptr, len);
    let result = match stream {
        Some(s) => {
            let mut err = Ok(());
            let ok = s.feed(data, &mut |chunk| {
                if err.is_ok() {
                    err = loader.feed(board, chunk);
                }
            });
            if !ok {
                Err("corrupt zstd snapshot".to_string())
            } else {
                err
            }
        },
        None => loader.feed(board, data),
    };
    if result.is_err() {
        *l = None;
    }
    status(result)
}

/// Apply the snapshot (all CPUs stopped). Returns 0 or -1.
#[no_mangle]
pub extern "C" fn armless_state_finish() -> i32 {
    let Some((loader, _)) = LOADER.take() else {
        return -1;
    };
    let v = vm();
    let mut cpus: Vec<&mut JsCpu> = v.cpus.iter_mut().collect();
    status(loader.finish(&v.board, &mut cpus))
}

// ------------------------------------------------------------------- JIT

/// Load helper for JIT blocks (fast-TLB miss path).
#[no_mangle]
pub extern "C" fn armless_jit_read(va: i64, size: i32) -> i64 {
    cpu().jit_helper_read(va as u64, size as u32) as i64
}

/// Store helper for JIT blocks (fast-TLB miss path).
#[no_mangle]
pub extern "C" fn armless_jit_write(va: i64, size: i32, value: i64) {
    cpu().jit_helper_write(va as u64, size as u32, value as u64)
}

/// One lane of a floating-point vector instruction for a JIT block (`Cpu::jit_helper_fp3`).
#[no_mangle]
pub extern "C" fn armless_jit_fp3(op: i32, x: i64, y: i64, d: i64) -> i64 {
    cpu().jit_helper_fp3(op as u32, x as u64, y as u64, d as u64) as i64
}

/// The flags a JIT block kept in locals, where it leaves (`Cpu::jit_helper_flags`).
#[no_mangle]
pub extern "C" fn armless_jit_flags(code: i32, x: i64, y: i64, r: i64) {
    cpu().jit_helper_flags(code, x as u64, y as u64, r as u64)
}

/// The AES and SHA instructions and PMULL, for a JIT block (`Cpu::jit_helper_crypto`).
#[no_mangle]
pub extern "C" fn armless_jit_crypto(op: i32) {
    cpu().jit_helper_crypto(op as u32)
}

/// Interpret one instruction on behalf of a JIT block.
#[no_mangle]
pub extern "C" fn armless_jit_interp(insn: i32, pc: i64) -> i32 {
    cpu().jit_helper_interp(insn as u32, pc as u64)
}

/// JS finished compiling the module for `table_index`.
#[no_mangle]
pub extern "C" fn armless_jit_ready(table_index: u32) {
    cpu().jit.ready(table_index)
}

/// Turn the JIT on or off; `threshold` = executions before a block compiles.
#[no_mangle]
pub extern "C" fn armless_jit_config(enabled: u32, threshold: u32) {
    let c = cpu();
    c.jit.enabled = enabled != 0;
    if threshold > 0 {
        c.jit.threshold = threshold;
    }
    c.jit.flush_all();
}

/// How compiled code goes on in another module (`jit::Link`): 0 off, as it is until turned on, 1 by tail calls,
/// only where WebAssembly has them, 2 by a loop.
#[no_mangle]
pub extern "C" fn armless_jit_link(how: u32) {
    cpu().jit.set_link(match how {
        0 => Link::Off,
        1 => Link::TailCalls,
        _ => Link::Loop,
    });
}

/// Whether a page's compiled code is kept in one module (`Jit::merge`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_jit_merge(on: u32) {
    cpu().jit.merge = on != 0;
}

/// Keep the CPUs' state out of the low memory, where compiled code reaches it with fewer instructions
/// (`heap::low`). Before `armless_create`.
#[no_mangle]
pub extern "C" fn armless_no_low_memory() {
    #[cfg(target_arch = "wasm32")]
    crate::heap::no_low_memory();
}

/// Whether the modules compiled from now on have branch hints (`Jit::hints`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_jit_hints(on: u32) {
    cpu().jit.hints = on != 0;
}

/// Whether the modules compiled from now on are made of what V8 needs the fewest machine instructions for
/// (`gen::Options::compact`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_jit_compact(on: u32) {
    cpu().jit.options.compact = on != 0;
}

/// Whether the modules compiled from now on have WebAssembly's vector instructions (`gen::Options::simd`). On until
/// turned off, as armless.js does where there are none.
#[no_mangle]
pub extern "C" fn armless_jit_simd(on: u32) {
    cpu().jit.options.simd = on != 0;
}

/// Whether the modules compiled from now on have double-precision square roots (`gen::Options::sqrt`). On until turned
/// off.
#[no_mangle]
pub extern "C" fn armless_jit_sqrt(on: u32) {
    cpu().jit.options.sqrt = on != 0;
}

/// Whether, with several CPUs, stores in the modules compiled from now on leave the exclusive monitor alone
/// (`gen::Options::smp_stores`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_jit_smp_stores(on: u32) {
    cpu().jit.options.smp_stores = on != 0;
}

/// Whether the CPU looks at the clock every 4096 instructions or 1024 (`Cpu::set_long_runs`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_long_runs(on: u32) {
    cpu().set_long_runs(on != 0);
}

/// Whether the CPU looks for a physical page in its table of pages only if it was written since the table was last
/// empty (`FastTlb::set_write_filter`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_write_filter(on: u32) {
    cpu().fast.iter_mut().for_each(|f| f.set_write_filter(on != 0));
}

/// Whether the CPU's table of pages has 8192 entries or 4096 (`FastTlb::set_large`). On until turned off, before
/// anything is compiled.
#[no_mangle]
pub extern "C" fn armless_large_tlb(on: u32) {
    cpu().fast.iter_mut().for_each(|f| f.set_large(on != 0));
}

/// Whether compiled code is found through the larger tables (`Jit::set_large_tables`). On until turned off.
#[no_mangle]
pub extern "C" fn armless_jit_large_tables(on: u32) {
    cpu().jit.set_large_tables(on != 0);
}

/// Take a JIT profile (`jit::profile::write`) to compile with `armless_jit_prewarm_some`, in place of
/// one taken before. Returns its pages, or -1.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_jit_prewarm(ptr: u32, len: u32) -> i32 {
    match crate::jit::profile::read(slice(ptr, len)) {
        Ok(mut pages) => {
            let n = pages.len();
            pages.reverse(); // taken from the end
            PROFILE.set(pages);
            n as i32
        },
        Err(e) => {
            set_error(e);
            -1
        },
    }
}

/// Compile the next `pages` pages of the profile taken, those that hold the code they were profiled
/// with (`Cpu::jit_prewarm`). Returns how many pages are left: translating them all at once would hold
/// up the page's thread.
#[no_mangle]
pub extern "C" fn armless_jit_prewarm_some(pages: u32) -> u32 {
    PROFILE.with_borrow_mut(|left| {
        let mut now = left.split_off(left.len().saturating_sub(pages as usize));
        now.reverse();
        cpu().jit_prewarm(&now);
        left.len() as u32
    })
}

/// What every CPU compiled and ran, all of them held still.
fn profile_of_run() -> Vec<crate::jit::profile::Page> {
    crate::jit::profile::of_cpus(vm().cpus.iter().map(|c| c.jit_profile()))
}

/// The JIT profile of what the CPUs compiled and ran (at `armless_buf`, its length returned).
#[no_mangle]
pub extern "C" fn armless_jit_profile() -> u32 {
    out(crate::jit::profile::write(&profile_of_run()))
}

/// Have every CPU compile what an extender (`extender::Extender::write`) knows (`Vm::extend`), on top
/// of the ones given before. Returns the pages it knows, or -1.
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_extend(ptr: u32, len: u32) -> i32 {
    match crate::extender::Extender::read(slice(ptr, len)) {
        Ok(e) => {
            vm().extend(std::slice::from_ref(&e));
            e.code.len() as i32
        },
        Err(e) => {
            set_error(e);
            -1
        },
    }
}

/// An extender of what the CPUs compiled and ran, called what the bytes at `ptr` say (at
/// `armless_buf`, its length returned).
///
/// # Safety
/// `ptr` must reference `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn armless_extender(ptr: u32, len: u32) -> u32 {
    let name = String::from_utf8_lossy(slice(ptr, len));
    out(crate::extender::Extender::from_profile(&name, &profile_of_run()).write())
}

/// Testing aid: return from armless_run after each JIT compile request.
#[no_mangle]
pub extern "C" fn armless_jit_sync(on: u32) {
    cpu().jit.sync_compile = on != 0;
}

/// [blocks compiled, blocks invalidated, block executions, ...]
#[no_mangle]
pub extern "C" fn armless_jit_stat(which: u32) -> f64 {
    let j = &cpu().jit;
    (match which {
        0 => j.compiled,
        1 => j.invalidated,
        3 => j.flushes,
        4 => j.page_invalidations,
        5 => j.block_insns,
        6 => j.helper_interps,
        7 => j.known_compiled,
        8 => j.modules(),
        _ => j.block_runs,
    }) as f64
}
