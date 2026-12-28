//! What a program makes on the device, and how its command buffers run.

use std::alloc::Layout;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, MutexGuard};

use armless_gpu::wire::{usage, Enc, Op};
use ash::vk;

use crate::link::{bad, Info, Link, PUSH_BYTES};
use crate::shader::PUSH;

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
    /// Timeline semaphores' values, and a call when one changes
    pub times: Mutex<HashMap<u64, u64>>,
    pub changed: Condvar,
}

struct State {
    link: Link,
    /// Every buffer there is, for what the program writes into mapped ones
    buffers: Vec<u64>,
    /// Mapped buffers the GPU may have written since the program last waited: from, bytes
    written: Vec<(u64, u64, u64)>,
    /// Whether anything was submitted since then
    busy: bool,
    /// Buffers for copies of what one dispatch both reads and writes, with their sizes
    spare: Vec<(u32, u64)>,
}

pub struct Memory {
    /// The guest's own memory for the host-visible type; none for the GPU's
    pub host: Option<(*mut u8, Layout)>,
}

pub struct Buffer {
    pub id: u32,
    pub size: u64,
    mapped: Mutex<Option<Mapped>>,
}

/// A buffer's place in mapped memory, and what of it the GPU has.
struct Mapped {
    host: *mut u8,
    seen: Vec<u8>,
}

pub struct SetLayout {
    /// The bindings whose offsets come with vkCmdBindDescriptorSets, in order
    pub dynamic: Vec<u32>,
}

pub struct Set {
    /// By binding: the buffer, from, bytes
    pub bound: Mutex<BTreeMap<u32, (u64, u64, u64)>>,
    pub dynamic: Vec<u32>,
}

pub struct Pipeline {
    pub id: u32,
    /// The bindings of each group its shader uses
    pub groups: Vec<Vec<u32>>,
    pub writes: Vec<(u32, u32)>,
    pub push: bool,
}

#[repr(C)]
pub struct CommandBuffer {
    pub d: Dispatchable,
    pub commands: Vec<Command>,
    pub pipeline: u64,
    /// By set number: the set and its dynamic offsets
    pub sets: BTreeMap<u32, (u64, Vec<u32>)>,
    pub push: Vec<u8>,
}

#[derive(Clone)]
pub enum Command {
    Dispatch {
        pipeline: u64,
        sets: BTreeMap<u32, (u64, Vec<u32>)>,
        push: Vec<u8>,
        groups: [u32; 3],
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

impl Buffer {
    pub fn new(id: u32, size: u64) -> Buffer {
        Buffer {
            id,
            size,
            mapped: Mutex::new(None),
        }
    }

    /// Places it in mapped memory.
    pub fn map(&self, host: *mut u8) {
        *self.mapped.lock().unwrap() = Some(Mapped {
            host,
            seen: vec![0; self.size as usize],
        });
    }
}

impl State {
    /// Sends what the program wrote into mapped memory since the GPU last had it.
    unsafe fn upload(&mut self) -> io::Result<()> {
        for b in &self.buffers {
            let b: &Buffer = object(*b);
            let mut m = b.mapped.lock().unwrap();
            let Some(Mapped { host, seen }) = m.as_mut() else {
                continue;
            };
            let now = std::slice::from_raw_parts(*host, seen.len());
            let mut at = 0;
            while at < now.len() {
                let mut end = at;
                while end < now.len() {
                    let next = (end + PAGE).min(now.len());
                    if same(&now[end..next], &seen[end..next]) {
                        break;
                    }
                    end = next;
                }
                if end > at {
                    seen[at..end].copy_from_slice(&now[at..end]);
                    if (end - at) % 4 == 0 {
                        self.link.write(b.id, at as u64, &seen[at..end])?;
                    } else {
                        let mut last = seen[at..end].to_vec();
                        last.resize(last.len().next_multiple_of(4), 0);
                        self.link.write(b.id, at as u64, &last)?;
                    }
                }
                at = end + PAGE;
            }
        }
        Ok(())
    }

    /// Notes that the GPU writes `bytes` of a buffer.
    unsafe fn wrote(&mut self, buffer: u64, at: u64, bytes: u64) {
        if object::<Buffer>(buffer).mapped.lock().unwrap().is_some() {
            self.written.push((buffer, at, bytes));
        }
    }

    /// Waits for everything submitted, and brings what the GPU wrote back into mapped memory.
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
        for (b, at, bytes) in written {
            let b: &Buffer = object(b);
            let mut m = b.mapped.lock().unwrap();
            let Some(Mapped { host, seen }) = m.as_mut() else {
                continue;
            };
            let from = (at & !3) as usize;
            let to = ((at + bytes) as usize).next_multiple_of(4);
            if to <= seen.len() {
                self.link.read(b.id, from as u64, &mut seen[from..to])?;
            } else {
                // The buffer's end is not a word's
                let mut v = vec![0; to - from];
                self.link.read(b.id, from as u64, &mut v)?;
                let n = seen.len() - from;
                seen[from..].copy_from_slice(&v[..n]);
            }
            let to = to.min(seen.len());
            std::ptr::copy_nonoverlapping(seen[from..to].as_ptr(), host.add(from), to - from);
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
            } => self.dispatch(object(*pipeline), sets, push, *groups),
            Command::Copy { from, to, region } => {
                let (a, b): (&Buffer, &Buffer) = (object(*from), object(*to));
                let n = region.size.next_multiple_of(4);
                if a.id == b.id {
                    // WebGPU copies between two buffers only
                    let t = self.link.create(n, usage::COPY_SRC | usage::COPY_DST)?;
                    self.link.copy((a.id, region.src_offset), (t, 0), n)?;
                    self.link.copy((t, 0), (b.id, region.dst_offset), n)?;
                    self.link.destroy(t)?;
                } else {
                    self.link
                        .copy((a.id, region.src_offset), (b.id, region.dst_offset), n)?;
                }
                self.wrote(*to, region.dst_offset, region.size);
                Ok(())
            },
            Command::Fill {
                buffer,
                at,
                bytes,
                word,
            } => {
                let b: &Buffer = object(*buffer);
                let bytes = if *bytes == vk::WHOLE_SIZE { b.size - at } else { *bytes } & !3;
                let piece = word.to_le_bytes().repeat(bytes.min(1 << 20) as usize / 4);
                let mut done = 0;
                while done < bytes {
                    let n = (bytes - done).min(piece.len() as u64);
                    self.link.write(b.id, at + done, &piece[..n as usize])?;
                    done += n;
                }
                self.wrote(*buffer, *at, bytes);
                Ok(())
            },
            Command::Update { buffer, at, data } => {
                self.link.write(object::<Buffer>(*buffer).id, *at, data)?;
                self.wrote(*buffer, *at, data.len() as u64);
                Ok(())
            },
        }
    }

    unsafe fn dispatch(
        &mut self,
        p: &Pipeline,
        sets: &BTreeMap<u32, (u64, Vec<u32>)>,
        push: &[u8],
        groups: [u32; 3],
    ) -> io::Result<()> {
        // Every buffer it binds, by (group, binding): its id, from, bytes
        let mut bound = BTreeMap::new();
        for (g, bindings) in p.groups.iter().enumerate() {
            let g = g as u32;
            if bindings.is_empty() || (g == PUSH && p.push) {
                continue;
            }
            let (set, offsets) = sets
                .get(&g)
                .ok_or_else(|| bad("a descriptor set is not bound"))?;
            let set: &Set = object(*set);
            let written = set.bound.lock().unwrap();
            for b in bindings {
                let (buffer, mut at, bytes) = *written
                    .get(b)
                    .ok_or_else(|| bad("a descriptor was not written"))?;
                if let Some(i) = set.dynamic.iter().position(|x| x == b) {
                    at += offsets.get(i).copied().unwrap_or(0) as u64;
                }
                let f: &Buffer = object(buffer);
                let bytes = if bytes == vk::WHOLE_SIZE { f.size - at } else { bytes };
                if p.writes.contains(&(g, *b)) {
                    self.wrote(buffer, at, bytes);
                }
                bound.insert((g, *b), (f.id, at, bytes.next_multiple_of(4)));
            }
        }
        self.part(p, &mut bound)?;

        let mut made = vec![];
        for (g, bindings) in p.groups.iter().enumerate() {
            if bindings.is_empty() {
                continue;
            }
            let g = g as u32;
            let id = self.link.id();
            let mut e = Enc::op(Op::CreateBindGroup)
                .u32(id)
                .u32(p.id)
                .u32(g)
                .u32(bindings.len() as u32);
            if g == PUSH && p.push {
                if self.link.push_at + ALIGN > PUSH_BYTES {
                    self.link.push_at = 0;
                }
                let (at, buffer) = (self.link.push_at, self.link.push);
                self.link.push_at += ALIGN;
                let mut block = push.to_vec();
                block.resize(ALIGN as usize, 0);
                self.link.write(buffer, at, &block)?;
                e = e.u32(0).u32(buffer).u64(at).u64(ALIGN);
            } else {
                for b in bindings {
                    let (buffer, at, bytes) = bound[&(g, *b)];
                    e = e.u32(*b).u32(buffer).u64(at).u64(bytes);
                }
            }
            self.link.send(e)?;
            made.push((g, id));
        }
        let mut e = Enc::op(Op::Dispatch).u32(p.id).u32(made.len() as u32);
        for (g, id) in &made {
            e = e.u32(*g).u32(*id);
        }
        self.link
            .send(e.u32(groups[0]).u32(groups[1]).u32(groups[2]))?;
        for (_, id) in made {
            self.link.destroy(id)?;
        }
        Ok(())
    }

    /// WebGPU binds no memory twice in a dispatch where one side may write. What the shader only
    /// reads of such memory it is given a copy of.
    fn part(
        &mut self,
        p: &Pipeline,
        bound: &mut BTreeMap<(u32, u32), (u32, u64, u64)>,
    ) -> io::Result<()> {
        let mut keys: Vec<_> = bound.keys().copied().collect();
        keys.sort_by_key(|k| !p.writes.contains(k));
        let mut kept: Vec<(u32, u64, u64)> = vec![];
        let mut copies = 0;
        for k in keys {
            let (id, at, bytes) = bound[&k];
            if !kept
                .iter()
                .any(|x| x.0 == id && x.1 < at + bytes && at < x.1 + x.2)
            {
                kept.push((id, at, bytes));
                continue;
            }
            if p.writes.contains(&k) {
                return Err(bad(
                    "a shader that writes the same memory through two bindings is not supported",
                ));
            }
            if self.spare.get(copies).is_none_or(|s| s.1 < bytes) {
                let made = (
                    self.link.create(bytes, usage::STORAGE | usage::COPY_DST)?,
                    bytes,
                );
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
            bound.insert(k, (copy, 0, bytes));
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
                buffers: vec![],
                written: vec![],
                busy: false,
                spare: vec![],
            }),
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

    pub fn add(&self, buffer: u64) {
        self.state().buffers.push(buffer);
    }

    /// Forgets a buffer, once what uses it has run and been read back.
    ///
    /// # Safety
    /// `buffer` is one of this device's.
    pub unsafe fn remove(&self, buffer: u64) -> io::Result<()> {
        let mut s = self.state();
        let r = s.sync();
        s.buffers.retain(|b| *b != buffer);
        r.and_then(|()| s.link.destroy(object::<Buffer>(buffer).id))
    }

    /// # Safety
    /// The command buffers are this device's, and what they use is still there.
    pub unsafe fn submit(&self, lists: &[&[Command]]) -> io::Result<()> {
        let mut s = self.state();
        s.upload()?;
        s.busy = true;
        for c in lists.iter().flat_map(|l| l.iter()) {
            s.run(c)?;
        }
        s.link.flush()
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
