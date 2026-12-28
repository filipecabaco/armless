//! What a program makes on the device, and how its command buffers run.

use std::alloc::Layout;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use armless_gpu::wire::{usage, Enc, Op};
use ash::vk;

use crate::link::{bad, Info, Link, PUSH_BYTES};
use crate::shader::{Binding, From};

/// What binding offsets are a multiple of, and the size of a block of push constants.
pub const ALIGN: u64 = 256;
/// The page mapped memory is compared by.
const PAGE: usize = 4096;
/// What the loader looks for where it will put its dispatch table.
const LOADER_MAGIC: usize = 0x01CD_C0DE;

/// The start of every dispatchable object: the loader writes over the first word.
#[repr(C)]
pub struct Dispatchable {
    loader: usize,
}

impl Dispatchable {
    pub fn new() -> Self {
        Dispatchable {
            loader: LOADER_MAGIC,
        }
    }
}

#[repr(C)]
pub struct Instance {
    pub d: Dispatchable,
    pub gpu: Box<PhysicalDevice>,
}

#[repr(C)]
pub struct PhysicalDevice {
    pub d: Dispatchable,
    pub info: Info,
}

#[repr(C)]
pub struct Queue {
    pub d: Dispatchable,
    pub device: u64,
}

#[repr(C)]
pub struct Device {
    pub d: Dispatchable,
    pub queue: Box<Queue>,
    state: Mutex<State>,
    /// What waits for a semaphore the program has yet to signal, in order
    waiting: Mutex<VecDeque<Submission<'static>>>,
    /// Timeline semaphores' values, and a call when one changes or nothing waits any more
    pub times: Mutex<HashMap<u64, u64>>,
    pub changed: Condvar,
}

/// Command buffers to run once semaphores have their values, and what to say after.
pub struct Submission<'a> {
    pub waits: Vec<(u64, u64)>,
    pub lists: Vec<Cow<'a, [Command]>>,
    pub signals: Vec<(u64, u64)>,
    /// A fence, or 0
    pub fence: u64,
}

struct State {
    link: Link,
    /// What of it the GPU may have written since the program last waited: from, bytes
    written: Vec<(u64, u64, u64)>,
    /// Whether anything was submitted since then
    busy: bool,
    /// Buffers for copies of what one dispatch both reads and writes, with their sizes
    spare: Vec<(u32, u64)>,
}

/// An allocation: one buffer of WebGPU's, whatever Vulkan buffers are placed in it.
pub struct Memory {
    pub id: u32,
    pub size: u64,
    /// The guest's own memory for the host-visible type; none for the GPU's
    pub host: Option<Host>,
}

pub struct Host {
    pub at: *mut u8,
    pub layout: Layout,
    /// What of it the GPU has
    seen: Mutex<Vec<u8>>,
}

pub struct Buffer {
    pub size: u64,
    /// The memory it is placed in, and where
    pub place: OnceLock<(u64, u64)>,
}

/// A piece of memory: the allocation, from, bytes.
#[derive(Clone, Copy)]
struct Piece<'a> {
    memory: &'a Memory,
    at: u64,
    bytes: u64,
}

pub struct Event(pub AtomicBool);

pub struct SetLayout {
    /// By binding: how many descriptors, and whether their offsets come with the set
    pub bindings: BTreeMap<u32, (u32, bool)>,
}

/// A descriptor: its binding, and its place in an array of them.
pub type Slot = (u32, u32);

pub struct Set {
    /// The buffer in each, from, bytes
    pub bound: Mutex<BTreeMap<Slot, (u64, u64, u64)>>,
    pub bindings: BTreeMap<u32, (u32, bool)>,
}

pub struct Pipeline {
    pub id: u32,
    pub bindings: Vec<Binding>,
}

/// By set number: the set and its dynamic offsets.
pub type Sets = BTreeMap<u32, (u64, Vec<u32>)>;

/// What a dispatch binds: a buffer's id, from, bytes.
type Bound = (u32, u64, u64);

#[repr(C)]
pub struct CommandBuffer {
    pub d: Dispatchable,
    pub commands: Vec<Command>,
    pub pipeline: u64,
    pub sets: Sets,
    pub push: Vec<u8>,
}

/// How many workgroups: as many as recorded, or as a buffer says when the commands run.
#[derive(Clone, Copy)]
pub enum Groups {
    Given([u32; 3]),
    In { buffer: u64, at: u64 },
}

#[derive(Clone)]
pub enum Command {
    Dispatch {
        pipeline: u64,
        sets: Sets,
        push: Vec<u8>,
        groups: Groups,
    },
    Copy {
        from: u64,
        to: u64,
        region: vk::BufferCopy,
    },
    Fill {
        buffer: u64,
        at: u64,
        bytes: u64,
        word: u32,
    },
    Event {
        event: u64,
        set: bool,
    },
    Update {
        buffer: u64,
        at: u64,
        data: Vec<u8>,
    },
}

pub struct Fence(pub AtomicBool);

/// The object a handle is.
///
/// # Safety
/// `h` came from `handle` of a `T` that is not freed. Vulkan has programs keep to that, and to
/// one thread at a time where an object is not locked here.
pub unsafe fn object<'a, T>(h: u64) -> &'a T {
    &*(h as *const T)
}

/// # Safety
/// As `object`, and nothing else uses it meanwhile (command buffers, which Vulkan has programs
/// synchronize themselves).
pub unsafe fn object_mut<'a, T>(h: u64) -> &'a mut T {
    &mut *(h as *mut T)
}

pub fn handle<T>(v: T) -> u64 {
    Box::into_raw(Box::new(v)) as u64
}

/// # Safety
/// `h` is 0 or came from `handle` of a `T`, and is not used again.
pub unsafe fn free<T>(h: u64) {
    if h != 0 {
        drop(Box::from_raw(h as *mut T));
    }
}

/// Whether two pieces are equal, words at a time: musl's memcmp goes byte by byte.
fn same(a: &[u8], b: &[u8]) -> bool {
    let ((x, xs), (y, ys)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let differ = |(p, q): (&[[u8; 8]], &[[u8; 8]])| {
        let bits = p
            .iter()
            .zip(q)
            .map(|(p, q)| u64::from_ne_bytes(*p) ^ u64::from_ne_bytes(*q));
        bits.fold(0, |d, b| d | b) != 0
    };
    xs == ys && !x.chunks(8).zip(y.chunks(8)).any(differ)
}

impl Set {
    /// The descriptors whose offsets come as the set is bound, in the order they come in.
    pub fn dynamic(&self) -> impl Iterator<Item = Slot> + '_ {
        let bindings = self.bindings.iter().filter(|(_, (_, dynamic))| *dynamic);
        bindings.flat_map(|(b, (n, _))| (0..*n).map(|k| (*b, k)))
    }

    /// The descriptor `k` after (or at) one: those past a binding's last are the next one's.
    pub fn after(&self, (binding, element): Slot, k: u32) -> Slot {
        let mut left = element + k;
        for (b, (n, _)) in self.bindings.range(binding..) {
            if left < *n {
                return (*b, left);
            }
            left -= n;
        }
        (binding, element + k)
    }
}

impl Host {
    pub fn new(at: *mut u8, layout: Layout) -> Host {
        Host {
            at,
            layout,
            seen: Mutex::new(vec![0; layout.size()]),
        }
    }
}

impl Buffer {
    /// Places it in memory.
    ///
    pub fn bind(&self, memory: u64, at: u64) {
        let _ = self.place.set((memory, at));
    }

    /// `bytes` of it from `at` on, or all there are.
    unsafe fn piece(&self, at: u64, bytes: u64) -> io::Result<Piece<'_>> {
        let (memory, start) = self
            .place
            .get()
            .ok_or_else(|| bad("a buffer with no memory"))?;
        let bytes = if bytes == vk::WHOLE_SIZE { self.size.saturating_sub(at) } else { bytes };
        Ok(Piece {
            memory: object(*memory),
            at: start + at,
            bytes,
        })
    }
}

impl Binding {
    /// The memory its descriptor is of, or none if it is the push constants'.
    unsafe fn piece<'a>(&self, sets: &Sets) -> Option<io::Result<Piece<'a>>> {
        let From::Descriptor {
            set,
            binding,
            element,
        } = self.from
        else {
            return None;
        };
        let find = || {
            let (set, offsets) = sets
                .get(&set)
                .ok_or_else(|| bad("a descriptor set is not bound"))?;
            let set: &Set = object(*set);
            let slot = (binding, element);
            let (buffer, mut at, bytes) = *set
                .bound
                .lock()
                .unwrap()
                .get(&slot)
                .ok_or_else(|| bad("a descriptor was not written"))?;
            if let Some(i) = set.dynamic().position(|s| s == slot) {
                at += offsets.get(i).copied().unwrap_or(0) as u64;
            }
            object::<Buffer>(buffer).piece(at, bytes)
        };
        Some(find())
    }
}

impl Command {
    /// Calls `f` with each piece of memory it reads or writes. (What it cannot find is an error
    /// as it runs.)
    unsafe fn uses(&self, mut f: impl FnMut(Piece)) {
        let mut piece = |buffer: u64, at, bytes| {
            if let Ok(p) = object::<Buffer>(buffer).piece(at, bytes) {
                f(p);
            }
        };
        match self {
            Command::Dispatch {
                pipeline,
                sets,
                groups,
                ..
            } => {
                if let Groups::In { buffer, at } = groups {
                    piece(*buffer, *at, 12);
                }
                let bindings = &object::<Pipeline>(*pipeline).bindings;
                for p in bindings.iter().filter_map(|b| b.piece(sets)?.ok()) {
                    f(p);
                }
            },
            Command::Copy { from, to, region } => {
                piece(*from, region.src_offset, region.size);
                piece(*to, region.dst_offset, region.size);
            },
            Command::Fill {
                buffer, at, bytes, ..
            } => piece(*buffer, *at, *bytes),
            Command::Update { buffer, at, data } => piece(*buffer, *at, data.len() as u64),
            Command::Event { .. } => {},
        }
    }
}

impl State {
    /// Sends what the program wrote into memory these commands use since the GPU last had it.
    /// Programs share far more memory with the GPU than one submission uses.
    unsafe fn upload<'a>(&mut self, commands: impl Iterator<Item = &'a Command>) -> io::Result<()> {
        let mut used = vec![];
        for c in commands {
            c.uses(|p| {
                if let Some(h) = &p.memory.host {
                    // Whole pages: an allocation is of those
                    let from = p.at as usize / PAGE * PAGE;
                    let to = (p.at + p.bytes).next_multiple_of(PAGE as u64) as usize;
                    used.push((
                        p.memory as *const Memory as u64,
                        from,
                        to.min(h.layout.size()),
                    ));
                }
            });
        }
        used.sort_unstable();
        let mut last = (0, 0);
        for (memory, from, to) in used {
            // What the one before it looked at is done
            let mut at = if last.0 == memory { from.max(last.1) } else { from };
            last = (memory, at.max(to));
            let m: &Memory = object(memory);
            let Some(h) = &m.host else { continue };
            let now = std::slice::from_raw_parts(h.at, h.layout.size());
            while at < to {
                let mut seen = h.seen.lock().unwrap();
                let mut end = at;
                while end < to && !same(&now[end..end + PAGE], &seen[end..end + PAGE]) {
                    end += PAGE;
                }
                if end == at {
                    at += PAGE;
                    continue;
                }
                // Where the GPU wrote to these pages too, its part comes back first
                let both = |(w, start, n): &(u64, u64, u64)| {
                    *w == memory && (*start as usize) < end && (start + n) as usize > at
                };
                if self.written.iter().any(both) {
                    drop(seen);
                    self.sync()?;
                    continue;
                }
                seen[at..end].copy_from_slice(&now[at..end]);
                self.link.write(m.id, at as u64, &seen[at..end])?;
                at = end;
            }
        }
        Ok(())
    }

    /// Notes that the GPU writes a piece of memory.
    fn wrote(&mut self, p: &Piece) {
        if p.memory.host.is_some() && p.bytes > 0 {
            let (from, to) = (p.at & !3, (p.at + p.bytes).next_multiple_of(4));
            self.written
                .push((p.memory as *const Memory as u64, from, to - from));
        }
    }

    /// Waits for everything submitted, and brings what the GPU wrote back into memory the program
    /// sees.
    unsafe fn sync(&mut self) -> io::Result<()> {
        if !self.busy {
            return Ok(());
        }
        let mut written = std::mem::take(&mut self.written);
        written.sort();
        written.dedup();
        if written.is_empty() {
            self.link.finish()?;
        }
        for (m, at, bytes) in written {
            let m: &Memory = object(m);
            let Some(h) = &m.host else { continue };
            let now = &mut h.seen.lock().unwrap()[at as usize..][..bytes as usize];
            self.link.read(m.id, at, now)?;
            std::ptr::copy_nonoverlapping(now.as_ptr(), h.at.add(at as usize), now.len());
        }
        self.busy = false;
        Ok(())
    }

    unsafe fn run(&mut self, c: &Command) -> io::Result<()> {
        match c {
            Command::Dispatch {
                pipeline,
                sets,
                push,
                groups,
            } => {
                let groups = match *groups {
                    Groups::Given(n) => n,
                    Groups::In { buffer, at } => {
                        let v = self.read(&object::<Buffer>(buffer).piece(at, 12)?)?;
                        let word = |k: usize| u32::from_le_bytes(v[k..k + 4].try_into().unwrap());
                        [word(0), word(4), word(8)]
                    },
                };
                self.dispatch(object(*pipeline), sets, push, groups)
            },
            Command::Copy { from, to, region } => {
                let from = object::<Buffer>(*from).piece(region.src_offset, region.size)?;
                let to = object::<Buffer>(*to).piece(region.dst_offset, region.size)?;
                self.copy(&from, &to)?;
                self.wrote(&to);
                Ok(())
            },
            Command::Fill {
                buffer,
                at,
                bytes,
                word,
            } => {
                let mut to = object::<Buffer>(*buffer).piece(*at, *bytes)?;
                to.bytes &= !3;
                let piece = word
                    .to_le_bytes()
                    .repeat(to.bytes.min(1 << 20) as usize / 4);
                let mut done = 0;
                while done < to.bytes {
                    let n = (to.bytes - done).min(piece.len() as u64);
                    self.link
                        .write(to.memory.id, to.at + done, &piece[..n as usize])?;
                    done += n;
                }
                self.wrote(&to);
                Ok(())
            },
            Command::Update { buffer, at, data } => {
                let to = object::<Buffer>(*buffer).piece(*at, data.len() as u64)?;
                self.link.write(to.memory.id, to.at, data)?;
                self.wrote(&to);
                Ok(())
            },
            Command::Event { event, set } => {
                object::<Event>(*event).0.store(*set, Ordering::Release);
                Ok(())
            },
        }
    }

    /// Copies as many bytes. WebGPU copies whole words between two buffers; bytes besides those go
    /// by way of the guest, which waits for them.
    fn copy(&mut self, a: &Piece, b: &Piece) -> io::Result<()> {
        let words = if (a.at | b.at).is_multiple_of(4) { a.bytes & !3 } else { 0 };
        if words > 0 && a.memory.id == b.memory.id {
            let t = self.link.create(words, usage::COPY_SRC | usage::COPY_DST)?;
            self.link.copy((a.memory.id, a.at), (t, 0), words)?;
            self.link.copy((t, 0), (b.memory.id, b.at), words)?;
            self.link.destroy(t)?;
        } else if words > 0 {
            self.link
                .copy((a.memory.id, a.at), (b.memory.id, b.at), words)?;
        }
        if words == a.bytes {
            return Ok(());
        }
        let rest = |p: &Piece| (p.at + words, p.bytes - words);
        let ((from, bytes), (to, _)) = (rest(a), rest(b));
        let v = self.read(&Piece {
            at: from,
            bytes,
            ..*a
        })?;
        let (start, end) = (to & !3, (to + bytes).next_multiple_of(4));
        let mut around = self.read(&Piece {
            at: start,
            bytes: end - start,
            ..*b
        })?;
        around[(to - start) as usize..][..v.len()].copy_from_slice(&v);
        self.link.write(b.memory.id, start, &around)
    }

    /// The bytes of a piece as the commands before this leave it.
    fn read(&mut self, p: &Piece) -> io::Result<Vec<u8>> {
        let start = p.at & !3;
        let mut v = vec![0; ((p.at + p.bytes).next_multiple_of(4) - start) as usize];
        self.link.read(p.memory.id, start, &mut v)?;
        Ok(v[(p.at - start) as usize..][..p.bytes as usize].to_vec())
    }

    unsafe fn dispatch(
        &mut self,
        p: &Pipeline,
        sets: &Sets,
        push: &[u8],
        groups: [u32; 3],
    ) -> io::Result<()> {
        let mut bound = vec![];
        for b in &p.bindings {
            let Some(to) = b.piece(sets) else {
                bound.push(self.constants(push)?);
                continue;
            };
            let to = to?;
            if b.writes {
                self.wrote(&to);
            }
            // A uniform buffer has a size; the end of one that grows is where it is bound to
            let bytes =
                if b.writable { to.bytes.next_multiple_of(4).max(b.least) } else { b.least };
            bound.push((to.memory.id, to.at, bytes.min(to.memory.size - to.at)));
        }
        self.part(&p.bindings, &mut bound)?;

        let mut group = None;
        if !bound.is_empty() {
            let id = self.link.id();
            let e = Enc::op(Op::CreateBindGroup).u32(id).u32(p.id).u32(0);
            let mut e = e.u32(bound.len() as u32);
            for (k, (buffer, at, bytes)) in bound.iter().enumerate() {
                e = e.u32(k as u32).u32(*buffer).u64(*at).u64(*bytes);
            }
            self.link.send(e)?;
            group = Some(id);
        }
        let mut e = Enc::op(Op::Dispatch).u32(p.id).u32(group.is_some() as u32);
        if let Some(id) = group {
            e = e.u32(0).u32(id);
        }
        self.link
            .send(e.u32(groups[0]).u32(groups[1]).u32(groups[2]))?;
        group.map_or(Ok(()), |id| self.link.destroy(id))
    }

    /// Writes a dispatch's push constants into a block of their own.
    fn constants(&mut self, push: &[u8]) -> io::Result<Bound> {
        if self.link.push_at + ALIGN > PUSH_BYTES {
            self.link.push_at = 0;
        }
        let (at, buffer) = (self.link.push_at, self.link.push);
        self.link.push_at += ALIGN;
        let mut block = push.to_vec();
        block.resize(ALIGN as usize, 0);
        self.link.write(buffer, at, &block)?;
        Ok((buffer, at, ALIGN))
    }

    /// WebGPU binds no memory twice in a dispatch where one side may write, nor a buffer both as
    /// one a shader may write and as one it may not. What the shader only reads of such memory it
    /// is given a copy of.
    fn part(&mut self, bindings: &[Binding], bound: &mut [Bound]) -> io::Result<()> {
        let mut order: Vec<usize> = (0..bound.len()).collect();
        order.sort_by_key(|k| (!bindings[*k].writes, !bindings[*k].writable));
        let mut kept: Vec<usize> = vec![];
        let mut copies = 0;
        for k in order {
            let (id, at, bytes) = bound[k];
            let clash = |x: &usize| {
                let (i, from, n) = bound[*x];
                let overlap = from < at + bytes && at < from + n;
                i == id
                    && (overlap && bindings[*x].writable
                        || bindings[*x].writable != bindings[k].writable)
            };
            if !kept.iter().any(clash) {
                kept.push(k);
                continue;
            }
            if bindings[k].writes {
                return Err(bad(
                    "a shader that writes the same memory through two bindings is not supported",
                ));
            }
            if self.spare.get(copies).is_none_or(|s| s.1 < bytes) {
                let kind = usage::STORAGE | usage::UNIFORM | usage::COPY_DST;
                let made = (self.link.create(bytes, kind)?, bytes);
                if copies < self.spare.len() {
                    let old = std::mem::replace(&mut self.spare[copies], made);
                    self.link.destroy(old.0)?;
                } else {
                    self.spare.push(made);
                }
            }
            let copy = self.spare[copies].0;
            copies += 1;
            self.link.copy((id, at), (copy, 0), bytes)?;
            bound[k] = (copy, 0, bytes);
        }
        Ok(())
    }
}

impl Device {
    pub fn new(link: Link) -> Device {
        Device {
            d: Dispatchable::new(),
            queue: Box::new(Queue {
                d: Dispatchable::new(),
                device: 0,
            }),
            state: Mutex::new(State {
                link,
                written: vec![],
                busy: false,
                spare: vec![],
            }),
            waiting: Mutex::default(),
            times: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Runs `f` on the connection.
    pub fn link<T>(&self, f: impl FnOnce(&mut Link) -> io::Result<T>) -> io::Result<T> {
        f(&mut self.state().link)
    }

    /// Forgets memory, once what uses it has run.
    ///
    /// # Safety
    /// `memory` is one of this device's.
    pub unsafe fn remove(&self, memory: u64) -> io::Result<()> {
        let mut s = self.state();
        let r = s.sync();
        r.and_then(|()| s.link.destroy(object::<Memory>(memory).id))
    }

    /// Runs submissions now, or those that wait for the program once it signals.
    ///
    /// # Safety
    /// The command buffers are this device's, and what they use is still there.
    pub unsafe fn submit(&self, all: Vec<Submission>) -> io::Result<()> {
        // (Held until these have run: the queue is one, and in order)
        let mut waiting = self.waiting.lock().unwrap();
        let mut result = Ok(());
        for s in all {
            if waiting.is_empty() && self.ready(&s) {
                result = result.and(self.run(&s));
                continue;
            }
            let lists = s.lists.into_iter().map(|l| Cow::Owned(l.into_owned()));
            waiting.push_back(Submission {
                lists: lists.collect(),
                ..s
            });
        }
        result
    }

    fn ready(&self, s: &Submission) -> bool {
        let times = self.times.lock().unwrap();
        s.waits
            .iter()
            .all(|(k, v)| times.get(k).is_none_or(|now| now >= v))
    }

    unsafe fn run(&self, submission: &Submission) -> io::Result<()> {
        let mut s = self.state();
        let mut run = || {
            s.upload(submission.lists.iter().flat_map(|l| l.iter()))?;
            s.busy = true;
            for c in submission.lists.iter().flat_map(|l| l.iter()) {
                s.run(c)?;
            }
            s.link.flush()
        };
        let r = run();
        drop(s);
        for (k, v) in &submission.signals {
            self.signal(*k, *v);
        }
        if submission.fence != 0 {
            object::<Fence>(submission.fence)
                .0
                .store(true, Ordering::Release);
        }
        r
    }

    /// Signals a semaphore for the program, and runs what waited for it.
    ///
    /// # Safety
    /// As `submit`, of what was submitted.
    pub unsafe fn signal_and_run(&self, semaphore: u64, value: u64) -> io::Result<()> {
        self.signal(semaphore, value);
        let mut waiting = self.waiting.lock().unwrap();
        while waiting.front().is_some_and(|s| self.ready(s)) {
            if let Some(s) = waiting.pop_front() {
                self.run(&s)?;
            }
        }
        // (With the times held, one about to wait for this is not missed)
        drop(self.times.lock());
        self.changed.notify_all();
        Ok(())
    }

    /// Waits for everything submitted to have run.
    ///
    /// # Safety
    /// As `sync`.
    pub unsafe fn idle(&self) -> io::Result<()> {
        let mut times = self.times.lock().unwrap();
        while self.waiting.try_lock().map_or(true, |w| !w.is_empty()) {
            let soon = Duration::from_millis(1);
            times = self.changed.wait_timeout(times, soon).unwrap().0;
        }
        drop(times);
        self.sync()
    }

    /// # Safety
    /// The device's mapped memory is still there.
    pub unsafe fn sync(&self) -> io::Result<()> {
        self.state().sync()
    }

    /// Sets a timeline semaphore.
    pub fn signal(&self, semaphore: u64, value: u64) {
        self.times.lock().unwrap().insert(semaphore, value);
        self.changed.notify_all();
    }
}
