//! virtio-9p: a 9P2000.L server over [`Fs`], for Linux's `trans=virtio`.
//!
//! A request that needs a file's contents the host has not delivered yet is
//! parked (its descriptor chain held) and the blobs requested; it is answered
//! once they have all arrived.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::fs::{self, Fail, Fs, Ino, Res};
use super::virtio::{Chain, Transport};
use super::{Event, Io};
use crate::ser::{R, W};

const F_MOUNT_TAG: u64 = 1 << 0;
const MAX_MSIZE: u32 = 512 * 1024;

// Message types (T = request, R = T + 1)
const TLERROR: u8 = 6;
const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TSYMLINK: u8 = 16;
const TMKNOD: u8 = 18;
const TRENAME: u8 = 20;
const TREADLINK: u8 = 22;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TXATTRWALK: u8 = 30;
const TXATTRCREATE: u8 = 32;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TLOCK: u8 = 52;
const TGETLOCK: u8 = 54;
const TLINK: u8 = 70;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TVERSION: u8 = 100;
const TATTACH: u8 = 104;
const TFLUSH: u8 = 108;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;
const TREMOVE: u8 = 122;

const O_TRUNC: u32 = 0o1000;
const AT_REMOVEDIR: u32 = 0x200;

#[derive(Clone, Debug)]
struct Fid {
    ino: Ino,
    open: bool,
    /// Who the client attached as (Tattach's n_uname), inherited by walks: the owner of what
    /// this fid creates
    uid: u32,
}

/// n_uname when the client gives none
const NONUNAME: u32 = !0;

struct Parked {
    chain: Chain,
    request: Vec<u8>,
    /// What it waits for (served again as each arrives, until none is missing).
    blobs: Vec<String>,
}

/// A write that failed: with what, where in the file, and what the budget had used then
struct Refused {
    errno: u32,
    at: u64,
    used: i64,
}

/// A write that may have more to come: where in the file it started and from where in the
/// guest's memory, and where in the file its last piece ended
struct Unfinished {
    start: u64,
    at: u64,
    end: u64,
}

/// The files `P9::unfinished` keeps at most
const UNFINISHED_MAX: usize = 64;
const PAGE: u64 = 4096;
/// What precedes a Twrite's data: size, type, tag, fid, offset, count
const WRITE_HEADER: u32 = 4 + 1 + 2 + 4 + 8 + 4;

pub struct P9 {
    tag: Vec<u8>,
    pub fs: Fs,
    fids: BTreeMap<u32, Fid>,
    msize: u32,
    parked: Vec<Parked>,
    /// Blobs requested from the host and not yet answered.
    requested: HashSet<String>,
    /// A restored tree may hold files that nothing here names or has open (`load`): they are
    /// freed at the guest's first request.
    collect: bool,
    /// Files with a write that failed: one from the start of it again is refused too, unless it
    /// was for want of room and some was made meanwhile (`write`).
    full: HashMap<Ino, Refused>,
    /// Where the data of the request being answered is in the guest's memory, if that is in a
    /// buffer of its own (Linux's zero-copy requests: the user's pages)
    data_at: Option<u64>,
    /// Files whose last write was of data up to the end of a page: the client may send the rest
    /// of the same write next (`goes_on`). Kept while there is a budget.
    unfinished: HashMap<Ino, Unfinished>,
}

/// Request reader.
struct Req<'a>(R<'a>);

impl<'a> Req<'a> {
    fn u8(&mut self) -> Res<u8> {
        self.0.u8().ok_or(Fail::Errno(fs::EINVAL))
    }
    fn u16(&mut self) -> Res<u16> {
        self.0.u16().ok_or(Fail::Errno(fs::EINVAL))
    }
    fn u32(&mut self) -> Res<u32> {
        self.0.u32().ok_or(Fail::Errno(fs::EINVAL))
    }
    fn u64(&mut self) -> Res<u64> {
        self.0.u64().ok_or(Fail::Errno(fs::EINVAL))
    }
    fn str(&mut self) -> Res<&'a [u8]> {
        let n = self.u16()? as usize;
        self.0.take(n).ok_or(Fail::Errno(fs::EINVAL))
    }
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        self.0.take(n).ok_or(Fail::Errno(fs::EINVAL))
    }
}

fn put_str(w: &mut W, s: &[u8]) {
    let s = &s[..s.len().min(u16::MAX as usize)];
    w.u16(s.len() as u16);
    w.0.extend_from_slice(s);
}

impl P9 {
    pub const FEATURES: u64 = F_MOUNT_TAG;

    pub fn new(tag: &str, fs: Fs) -> P9 {
        P9 {
            tag: tag.as_bytes().to_vec(),
            fs,
            fids: BTreeMap::new(),
            msize: 8192,
            parked: Vec::new(),
            requested: HashSet::new(),
            collect: false,
            full: HashMap::new(),
            data_at: None,
            unfinished: HashMap::new(),
        }
    }

    pub fn config_read(&self, off: u64) -> u8 {
        let off = off as usize;
        match off {
            0 => self.tag.len() as u8,
            1 => (self.tag.len() >> 8) as u8,
            _ => self.tag.get(off - 2).copied().unwrap_or(0),
        }
    }

    pub fn reset(&mut self) {
        for (_, f) in std::mem::take(&mut self.fids) {
            self.fs.drop_ref(f.ino);
        }
        self.parked.clear();
        self.full.clear();
        self.unfinished.clear();
    }

    /// A Twrite's data into the file. One refused takes the file's next write with it, if that
    /// is from before the place and no farther than one large write (`msize`) starts: Linux sends
    /// that as several Twrites, and when a later one of them fails it counts the earlier ones as
    /// progress and sends the whole again. Those rewrite what is there, so it would fail at the
    /// same place and be retried for ever (6.18's netfs, under cache=loose and cache=none alike).
    /// An error on the first Twrite of the retry is what ends it.
    ///
    /// And one that finds no room in the middle of a large write (`goes_on`) is taken all the
    /// same, a little past the budget, to refuse the next that begins one: 6.18's retry of an
    /// unbuffered write (`netfs_unbuffered_write`) drops the request once too often, and the
    /// guest's kernel oopses, whatever the retry is answered.
    fn write(&mut self, ino: Ino, offset: u64, data: &[u8], now: u64) -> Res<usize> {
        let budget = self.fs.write_budget().map(|b| b.used());
        let used = budget.unwrap_or(0);
        let retried = self.full.get(&ino).is_some_and(|r| {
            offset < r.at && r.at - offset <= self.msize as u64
        });
        if retried {
            let r = self.full.remove(&ino).unwrap();
            if r.errno != fs::ENOSPC || used >= r.used {
                return Err(r.errno.into());
            }
        }
        let goes_on = budget.is_some() && self.goes_on(ino, offset, data.len());
        let mut written = self.fs.write(ino, offset, data, now);
        if goes_on && written == Err(Fail::Errno(fs::ENOSPC)) {
            let more = 2 * self.msize as u64;
            written = self.fs.write_past_budget(more, |fs| fs.write(ino, offset, data, now));
        }
        if let Err(Fail::Errno(errno)) = written {
            self.full.insert(ino, Refused { errno, at: offset, used });
        }
        written
    }

    /// Whether a Twrite (of data at `data_at`) may be one more piece of the write the file's last
    /// one was part of; and notes this one, for the next. Linux sends an unbuffered write in
    /// pieces of the user's pages: each but the last ends at the end of a page, and each but the
    /// first starts at the start of one. Where all are whole pages, a new write is one from the
    /// same buffer again, and `msize - 24` bytes after the start of a write begins another
    /// request, whose failure alone is not retried.
    fn goes_on(&mut self, ino: Ino, offset: u64, len: usize) -> bool {
        let last = self.unfinished.remove(&ino).filter(|l| l.end == offset);
        let page = |at: u64| at.is_multiple_of(PAGE);
        let last = last.filter(|l| self.data_at.is_none_or(|at| page(at) && at != l.at));
        if let Some(at) = self.data_at.filter(|at| page(at + len as u64)) {
            if self.unfinished.len() >= UNFINISHED_MAX {
                self.unfinished.clear();
            }
            let (start, at) = last.as_ref().map_or((offset, at), |l| (l.start, l.at));
            let end = offset.saturating_add(len as u64);
            self.unfinished.insert(ino, Unfinished { start, at, end });
        }
        last.is_some_and(|l| !(offset - l.start).is_multiple_of(self.msize as u64 - 24))
    }

    pub fn notify(&mut self, io: &Io, t: &mut Transport, q: usize) {
        if q != 0 {
            return;
        }
        if std::mem::take(&mut self.collect) {
            self.fs.collect();
        }
        while let Some(chain) = t.queues[0].pop(io) {
            // As long as its size field says, and no request is longer than the largest msize: a
            // parked one keeps no more than that of what the descriptors claim (one cut short is
            // answered with an error)
            let size = chain.read_up_to(io, 4);
            let size = <[u8; 4]>::try_from(size).map_or(0, u32::from_le_bytes);
            let request = chain.read_up_to(io, size.clamp(7, MAX_MSIZE) as usize);
            self.serve(io, t, chain, request);
        }
    }

    fn serve(&mut self, io: &Io, t: &mut Transport, chain: Chain, request: Vec<u8>) {
        if request.len() >= 9 && request[4] == TFLUSH {
            // Requests are answered in order, except parked ones: answer the
            // flushed one (interrupted) so its buffers go back to the driver.
            let old = u16::from_le_bytes([request[7], request[8]]);
            if let Some(pos) = self.parked.iter().position(|p| {
                p.request.len() >= 7 && u16::from_le_bytes([p.request[5], p.request[6]]) == old
            }) {
                let p = self.parked.remove(pos);
                let mut w = W::new();
                w.u32(11);
                w.u8(TLERROR + 1);
                w.u16(old);
                w.u32(4); // EINTR
                let n = p.chain.write_all(io, &w.0);
                t.complete(io, 0, p.chain.head, n as u32);
            }
        }
        self.data_at = chain.data_after(WRITE_HEADER);
        match self.handle(io, &request) {
            Ok(response) => {
                let n = chain.write_all(io, &response);
                t.complete(io, 0, chain.head, n as u32);
            },
            // A driver has at most a queue's worth of requests in flight: one that offers the
            // same buffers again without waiting for them can't pile up more here
            Err(_) if self.parked.len() >= t.queues[0].max as usize => {
                let mut w = W::new();
                w.u32(11);
                w.u8(TLERROR + 1);
                w.0.extend_from_slice(request.get(5..7).unwrap_or(&[0, 0]));
                w.u32(fs::EAGAIN);
                let n = chain.write_all(io, &w.0);
                t.complete(io, 0, chain.head, n as u32);
            },
            Err(blobs) => {
                for blob in &blobs {
                    if self.requested.insert(blob.clone()) {
                        io.out.push(Event::Blob(blob.clone()));
                    }
                }
                self.parked.push(Parked {
                    chain,
                    request,
                    blobs,
                });
            },
        }
    }

    /// The host delivered (or failed to deliver) a blob: answer what waited.
    pub fn blob_arrived(&mut self, io: &Io, t: &mut Transport, name: &str) {
        self.requested.remove(name);
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.parked)
            .into_iter()
            .partition(|p| p.blobs.iter().any(|b| b == name));
        self.parked = waiting;
        for p in ready {
            self.serve(io, t, p.chain, p.request);
        }
    }

    /// Ask the host for blobs that something other than a 9p request waits on (a host serving the
    /// filesystem itself, `Board::want_blobs`): each once until it arrives, as for a request.
    pub fn request(&mut self, io: &Io, names: &[String]) {
        for name in names {
            if self.requested.insert(name.clone()) {
                io.out.push(Event::Blob(name.clone()));
            }
        }
    }

    /// Blobs that parked requests wait for (to ask again after a restore).
    pub fn wanted_blobs(&mut self) -> Vec<String> {
        let mut v: Vec<String> = self.parked.iter().flat_map(|p| p.blobs.clone()).collect();
        v.sort();
        v.dedup();
        self.requested = v.iter().cloned().collect();
        v
    }

    /// A full response message, or the blobs the request waits on.
    fn handle(&mut self, io: &Io, msg: &[u8]) -> Result<Vec<u8>, Vec<String>> {
        if msg.len() < 7 {
            return Ok(Vec::new());
        }
        let ty = msg[4];
        let tag = u16::from_le_bytes([msg[5], msg[6]]);
        let mut body = W::new();
        let result = self.dispatch(io, ty, tag, Req(R(&msg[7..])), &mut body);
        let (rty, body) = match result {
            Ok(()) => (ty + 1, body.0),
            Err(Fail::Need(blobs)) => return Err(blobs),
            Err(Fail::Errno(e)) => {
                let mut w = W::new();
                w.u32(e);
                (TLERROR + 1, w.0)
            },
        };
        let mut out = W::new();
        out.u32(7 + body.len() as u32);
        out.u8(rty);
        out.u16(tag);
        out.0.extend_from_slice(&body);
        Ok(out.0)
    }

    fn fid(&self, fid: u32) -> Res<&Fid> {
        self.fids.get(&fid).ok_or(Fail::Errno(fs::EBADF))
    }

    fn set_fid(&mut self, fid: u32, ino: Ino, uid: u32) {
        self.fs.add_ref(ino);
        if let Some(old) = self.fids.insert(
            fid,
            Fid {
                ino,
                open: false,
                uid,
            },
        ) {
            self.fs.drop_ref(old.ino);
        }
    }

    fn clunk(&mut self, fid: u32) {
        if let Some(f) = self.fids.remove(&fid) {
            self.fs.drop_ref(f.ino);
        }
    }

    fn qid(&self, w: &mut W, ino: Ino) -> Res<()> {
        let i = self.fs.inode(ino)?;
        w.u8(i.qid_type());
        w.u32(0);
        w.u64(ino);
        Ok(())
    }

    fn dispatch(&mut self, io: &Io, ty: u8, _tag: u16, mut r: Req, w: &mut W) -> Res<()> {
        let now = io.now();
        match ty {
            TVERSION => {
                let msize = r.u32()?;
                let version = r.str()?;
                self.msize = msize.clamp(4096, MAX_MSIZE);
                for (_, f) in std::mem::take(&mut self.fids) {
                    self.fs.drop_ref(f.ino);
                }
                w.u32(self.msize);
                put_str(
                    w,
                    if version == b"9P2000.L" { b"9P2000.L" } else { b"unknown" },
                );
            },
            TATTACH => {
                let fid = r.u32()?;
                let _afid = r.u32()?;
                let _uname = r.str()?;
                let _aname = r.str()?;
                // Linux attaches once per user (access=client) and says who in n_uname
                let uid = r.u32().ok().filter(|&u| u != NONUNAME).unwrap_or(0);
                self.set_fid(fid, fs::ROOT, uid);
                self.qid(w, fs::ROOT)?;
            },
            TFLUSH => {}, // see serve()
            TWALK => {
                let fid = r.u32()?;
                let newfid = r.u32()?;
                let n = r.u16()?;
                let Fid { mut ino, uid, .. } = *self.fid(fid)?;
                let mut qids = W::new();
                let mut count = 0u16;
                for i in 0..n {
                    let name = r.str()?;
                    match self.fs.lookup(ino, name) {
                        Ok(next) => {
                            ino = next;
                            self.qid(&mut qids, ino)?;
                            count += 1;
                        },
                        Err(e) if i == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
                if count == n {
                    self.set_fid(newfid, ino, uid);
                }
                w.u16(count);
                w.0.extend_from_slice(&qids.0);
            },
            TLOPEN => {
                let fid = r.u32()?;
                let flags = r.u32()?;
                let ino = self.fid(fid)?.ino;
                if flags & O_TRUNC != 0 && !self.fs.inode(ino)?.is_dir() {
                    self.fs.truncate(ino, 0)?;
                    self.full.remove(&ino);
                }
                self.fids.get_mut(&fid).unwrap().open = true;
                self.qid(w, ino)?;
                w.u32(self.msize - 24);
            },
            TLCREATE => {
                let fid = r.u32()?;
                let name = r.str()?;
                let flags = r.u32()?;
                let mode = r.u32()?;
                let gid = r.u32()?;
                let _ = flags;
                let Fid { ino: dir, uid, .. } = *self.fid(fid)?;
                let ino =
                    self.fs
                        .create(dir, name, fs::S_IFREG | (mode & 0o7777), uid, gid, now)?;
                self.full.remove(&ino);
                self.set_fid(fid, ino, uid);
                self.fids.get_mut(&fid).unwrap().open = true;
                self.qid(w, ino)?;
                w.u32(self.msize - 24);
            },
            TSYMLINK => {
                let fid = r.u32()?;
                let name = r.str()?;
                let target = r.str()?;
                let gid = r.u32()?;
                let Fid { ino: dir, uid, .. } = *self.fid(fid)?;
                let ino = self.fs.symlink(dir, name, target, uid, gid, now)?;
                self.qid(w, ino)?;
            },
            TMKNOD => {
                let fid = r.u32()?;
                let name = r.str()?;
                let mode = r.u32()?;
                let major = r.u32()?;
                let minor = r.u32()?;
                let gid = r.u32()?;
                let Fid { ino: dir, uid, .. } = *self.fid(fid)?;
                let ino = self.fs.create(dir, name, mode, uid, gid, now)?;
                self.fs.get_mut(ino).unwrap().rdev = (major as u64) << 8 | minor as u64;
                self.qid(w, ino)?;
            },
            TMKDIR => {
                let fid = r.u32()?;
                let name = r.str()?;
                let mode = r.u32()?;
                let gid = r.u32()?;
                let Fid { ino: dir, uid, .. } = *self.fid(fid)?;
                let ino =
                    self.fs
                        .create(dir, name, fs::S_IFDIR | (mode & 0o7777), uid, gid, now)?;
                self.qid(w, ino)?;
            },
            TREADLINK => {
                let ino = self.fid(r.u32()?)?.ino;
                put_str(w, &self.fs.readlink(ino)?);
            },
            TGETATTR => {
                let ino = self.fid(r.u32()?)?.ino;
                let i = self.fs.inode(ino)?.clone();
                w.u64(0x7ff); // P9_GETATTR_BASIC
                self.qid(w, ino)?;
                w.u32(i.mode);
                w.u32(i.uid);
                w.u32(i.gid);
                w.u64(i.nlink as u64);
                w.u64(i.rdev);
                w.u64(i.size);
                w.u64(4096);
                w.u64(i.size.div_ceil(512));
                for t in [i.atime, i.mtime, i.ctime, (0, 0)] {
                    w.u64(t.0);
                    w.u64(t.1 as u64);
                }
                w.u64(0); // gen
                w.u64(0); // data_version
            },
            TSETATTR => {
                let ino = self.fid(r.u32()?)?.ino;
                let valid = r.u32()?;
                let mode = r.u32()?;
                let uid = r.u32()?;
                let gid = r.u32()?;
                let size = r.u64()?;
                let atime = (r.u64()?, r.u64()? as u32);
                let mtime = (r.u64()?, r.u64()? as u32);
                if valid & 8 != 0 {
                    if self.fs.inode(ino)?.is_dir() {
                        return Err(fs::EISDIR.into());
                    }
                    self.fs.truncate(ino, size)?;
                    self.full.remove(&ino);
                }
                let i = self.fs.get_mut(ino).ok_or(Fail::Errno(fs::ENOENT))?;
                if valid & 1 != 0 {
                    i.mode = (i.mode & fs::S_IFMT) | (mode & 0o7777);
                }
                if valid & 2 != 0 {
                    i.uid = uid;
                }
                if valid & 4 != 0 {
                    i.gid = gid;
                }
                if valid & 16 != 0 {
                    i.atime = if valid & 128 != 0 { atime } else { (now, 0) };
                }
                if valid & 32 != 0 {
                    i.mtime = if valid & 256 != 0 { mtime } else { (now, 0) };
                }
                i.ctime = (now, 0);
            },
            TXATTRWALK => {
                let fid = r.u32()?;
                self.fid(fid)?;
                return Err(fs::ENODATA.into());
            },
            TXATTRCREATE => return Err(fs::EOPNOTSUPP.into()),
            TREADDIR => {
                let ino = self.fid(r.u32()?)?.ino;
                let offset = r.u64()?;
                let count = (r.u32()? as usize).min(self.msize as usize - 11);
                let mut data = W::new();
                for (k, (name, child)) in self
                    .fs
                    .list(ino)?
                    .into_iter()
                    .enumerate()
                    .skip(offset as usize)
                {
                    let Some(ci) = self.fs.get(child) else {
                        continue;
                    };
                    let entry_len = 13 + 8 + 1 + 2 + name.len();
                    if data.0.len() + entry_len > count {
                        break;
                    }
                    data.u8(ci.qid_type());
                    data.u32(0);
                    data.u64(child);
                    data.u64(k as u64 + 1);
                    data.u8(((ci.mode >> 12) & 15) as u8);
                    put_str(&mut data, &name);
                }
                w.u32(data.0.len() as u32);
                w.0.extend_from_slice(&data.0);
            },
            TFSYNC => {
                self.fid(r.u32()?)?;
            },
            TLOCK => {
                self.fid(r.u32()?)?;
                w.u8(0); // P9_LOCK_SUCCESS
            },
            TGETLOCK => {
                self.fid(r.u32()?)?;
                let _type = r.u8()?;
                let start = r.u64()?;
                let length = r.u64()?;
                let proc_id = r.u32()?;
                let client = r.str()?.to_vec();
                w.u8(2); // F_UNLCK: no conflicting lock
                w.u64(start);
                w.u64(length);
                w.u32(proc_id);
                put_str(w, &client);
            },
            TLINK => {
                let dir = self.fid(r.u32()?)?.ino;
                let target = self.fid(r.u32()?)?.ino;
                let name = r.str()?;
                self.fs.link(dir, name, target, now)?;
            },
            TRENAME => return Err(fs::EOPNOTSUPP.into()),
            TRENAMEAT => {
                let odir = self.fid(r.u32()?)?.ino;
                let oname = r.str()?;
                let ndir = self.fid(r.u32()?)?.ino;
                let nname = r.str()?;
                self.fs.rename(odir, oname, ndir, nname, now)?;
            },
            TUNLINKAT => {
                let dir = self.fid(r.u32()?)?.ino;
                let name = r.str()?;
                let flags = r.u32()?;
                self.fs.unlink(dir, name, flags & AT_REMOVEDIR != 0, now)?;
            },
            TSTATFS => {
                self.fid(r.u32()?)?;
                // What is left of a write budget, if the host set one (`Fs::space`)
                let (blocks, free, files, ffree) = self.fs.space();
                w.u32(0x0102_1997); // V9FS_MAGIC
                w.u32(4096);
                w.u64(blocks);
                w.u64(free);
                w.u64(free);
                w.u64(files);
                w.u64(ffree);
                w.u64(0);
                w.u32(255);
            },
            TREAD => {
                let ino = self.fid(r.u32()?)?.ino;
                let offset = r.u64()?;
                let count = (r.u32()? as usize).min(self.msize as usize - 11);
                if self.fs.inode(ino)?.is_dir() {
                    return Err(fs::EISDIR.into());
                }
                let data = self.fs.read(ino, offset, count)?;
                w.u32(data.len() as u32);
                w.0.extend_from_slice(&data);
            },
            TWRITE => {
                let ino = self.fid(r.u32()?)?.ino;
                let offset = r.u64()?;
                let count = r.u32()? as usize;
                let data = r.take(count)?;
                let n = self.write(ino, offset, data, now)?;
                w.u32(n as u32);
            },
            TCLUNK => {
                let fid = r.u32()?;
                self.fid(fid)?;
                self.clunk(fid);
            },
            TREMOVE => {
                let fid = r.u32()?;
                self.fid(fid)?;
                self.clunk(fid);
                return Err(fs::EOPNOTSUPP.into());
            },
            _ => return Err(fs::EOPNOTSUPP.into()),
        }
        Ok(())
    }

    pub fn save(&self, w: &mut W) {
        self.fs.save(w);
        w.u32(self.msize);
        w.u32(self.fids.len() as u32);
        for (&id, f) in &self.fids {
            w.u32(id);
            w.u64(f.ino);
            w.bool(f.open);
        }
        w.u32(self.parked.len() as u32);
        for p in &self.parked {
            w.u16(p.chain.head);
            for list in [&p.chain.readable, &p.chain.writable] {
                w.u32(list.len() as u32);
                for &(a, l) in list.iter() {
                    w.u64(a);
                    w.u32(l);
                }
            }
            w.bytes(&p.request);
            // One is enough: served again when it arrives, the request asks for the rest.
            w.str(p.blobs.first().map_or("", String::as_str));
        }
    }

    /// Each fid's owner: saved after all the devices, so snapshots from before it still load.
    pub fn save_owners(&self, w: &mut W) {
        w.u32(self.fids.len() as u32);
        for (&id, f) in &self.fids {
            w.u32(id);
            w.u32(f.uid);
        }
    }

    pub fn load_owners(&mut self, r: &mut R) -> Option<()> {
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let uid = r.u32()?;
            if let Some(f) = self.fids.get_mut(&id) {
                f.uid = uid;
            }
        }
        Some(())
    }

    pub fn load(&mut self, r: &mut R) -> Option<()> {
        // The host's limits (the cache's budget, the write budget, files' allowances) are this
        // machine's, not the snapshot's. The files go before the snapshot's are made, so the two
        // are never held at once: the RAM is the snapshot's already, and a load that fails leaves a
        // machine to restore again, not this one.
        let limits = self.fs.host_limits();
        self.fs = Fs::empty();
        let loaded = Fs::load(r);
        let ok = loaded.is_some();
        if let Some(fs) = loaded {
            self.fs = fs;
        }
        self.fs.set_host_limits(limits);
        if !ok {
            return None;
        }
        // As a Tversion would: the replies size their payloads from it
        self.msize = r.u32()?.clamp(4096, MAX_MSIZE);
        self.fids.clear();
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let ino = r.u64()?;
            let open = r.bool()?;
            self.fs.add_ref(ino);
            // Who each fid belongs to comes after the devices (load_owners); older snapshots
            // don't say, and then everything is root's, as it used to be
            self.fids.insert(id, Fid { ino, open, uid: 0 });
        }
        // Not collected here: a user-mode process (armless-user) holds files that were removed
        // while open, and takes its references only after the machine's state is loaded. A kernel
        // guest's are all in the fids above, and what nothing holds goes at its first request.
        self.collect = true;
        self.parked.clear();
        for _ in 0..r.u32()? {
            let mut chain = Chain {
                head: r.u16()?,
                ..Default::default()
            };
            for k in 0..2 {
                for _ in 0..r.u32()? {
                    let e = (r.u64()?, r.u32()?);
                    if k == 0 {
                        chain.readable.push(e);
                    } else {
                        chain.writable.push(e);
                    }
                }
            }
            let request = r.bytes()?.to_vec();
            let blob = r.str()?;
            self.parked.push(Parked {
                chain,
                request,
                blobs: vec![blob],
            });
        }
        self.requested.clear();
        Some(())
    }
}

#[cfg(test)]
mod client_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn tread(fid: u32, offset: u64, count: u32) -> Vec<u8> {
        let mut w = W::new();
        w.u32(4 + 1 + 2 + 4 + 8 + 4);
        w.u8(TREAD);
        w.u16(1);
        w.u32(fid);
        w.u64(offset);
        w.u32(count);
        w.0
    }

    #[test]
    fn a_read_across_chunks_waits_for_all_of_them() {
        let json = br#"{"version":3,"fsroot":[["f",6,0,33188,0,0,[["a",3],["b",3]]]]}"#;
        let mut p = P9::new("t", Fs::from_json(json).unwrap());
        let io = Io::new(Arc::new(crate::smp::Machine::new(1 << 20, 1)), || 0);
        let f = p.fs.lookup_path("/f").unwrap();
        p.set_fid(7, f, 0);
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(p.handle(&io, &tread(7, 1, 4)), Err(names(&["a", "b"])));
        p.fs.provide_blob("b", b"def".to_vec()).unwrap();
        assert_eq!(p.handle(&io, &tread(7, 1, 4)), Err(names(&["a"])));
        p.fs.provide_blob("a", b"abc".to_vec()).unwrap();
        let r = p.handle(&io, &tread(7, 1, 4)).unwrap();
        assert_eq!(r[4], TREAD + 1);
        assert_eq!(&r[7..11], &4u32.to_le_bytes());
        assert_eq!(&r[11..], b"bcde");
    }

    #[test]
    fn a_restore_keeps_a_removed_file_until_the_guest_uses_the_filesystem() {
        let mut p = P9::new("t", Fs::from_json(br#"{"version":3,"fsroot":[]}"#).unwrap());
        let f = p.fs.create(fs::ROOT, b"f", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
        p.fs.write(f, 0, b"abc", 0).unwrap();
        // Held by something that is not a fid, as a user-mode process holds it
        p.fs.add_ref(f);
        p.fs.unlink(fs::ROOT, b"f", false, 0).unwrap();
        let mut w = W::new();
        p.save(&mut w);
        p.load(&mut R(&w.0)).unwrap();
        assert!(p.fs.get(f).is_some(), "there for its holder to take again");
        let io = Io::new(Arc::new(crate::smp::Machine::new(1 << 20, 1)), || 0);
        p.notify(&io, &mut Transport::new(40, 0, &[128]), 0);
        assert!(p.fs.get(f).is_none(), "nothing took it: a kernel guest's use frees it");
    }

    #[test]
    fn a_write_retried_after_no_room_is_refused_from_its_start() {
        let mut p = P9::new("t", Fs::from_json(br#"{"version":3,"fsroot":[]}"#).unwrap());
        p.msize = 128 * 1024 + 24;
        p.fs.set_write_limit(Some(3 * 4096 + 1000));
        let f = p.fs.create(fs::ROOT, b"f", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
        let page = [7u8; 4096];
        let put = |p: &mut P9, k: u64| p.write(f, k * 4096, &page, 0);
        let full = Err(Fail::Errno(fs::ENOSPC));
        for k in 0..3 {
            assert_eq!(put(&mut p, k), Ok(4096));
        }
        assert_eq!(put(&mut p, 3), full);
        // The same again, as Linux retries it: the first page takes no room, and is refused
        assert_eq!(put(&mut p, 0), full);
        // Once: the file can still be written in place
        assert_eq!(put(&mut p, 0), Ok(4096));
        // Room made in between, and nothing is refused
        assert_eq!(put(&mut p, 3), full);
        p.fs.truncate(f, 4096).unwrap();
        assert_eq!(put(&mut p, 0), Ok(4096));
    }

    #[test]
    fn any_failed_write_is_refused_from_its_start_and_no_other_is() {
        let mut p = P9::new("t", Fs::from_json(br#"{"version":3,"fsroot":[]}"#).unwrap());
        p.msize = 128 * 1024 + 24;
        p.fs.set_write_limit(Some(3 * 4096 + 1000));
        let f = p.fs.create(fs::ROOT, b"f", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
        let page = [7u8; 4096];
        let full = Err(Fail::Errno(fs::ENOSPC));
        for k in 0..3 {
            assert_eq!(p.write(f, k * 4096, &page, 0), Ok(4096));
        }
        assert_eq!(p.write(f, 3 * 4096, &page, 0), full);
        // Another request of the same write, sent before the failure was answered
        assert_eq!(p.write(f, 4 * 4096, &page, 0), full);
        assert_eq!(p.write(f, 0, &page, 0), full);
        assert_eq!(p.write(f, 0, &page, 0), Ok(4096));

        // At the largest size of a file
        let mut p = P9::new("t", Fs::from_json(br#"{"version":3,"fsroot":[]}"#).unwrap());
        let g = p.fs.create(fs::ROOT, b"g", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
        let max = 1u64 << 31;
        assert_eq!(p.write(g, max - 8, &[1; 8], 0), Ok(8));
        assert_eq!(p.write(g, max - 4, &[1; 8], 0), Err(Fail::Errno(fs::EFBIG)));
        assert_eq!(p.write(g, 0, &[1; 8], 0), Ok(8), "nowhere near what failed");
        assert_eq!(p.write(g, max - 8, &[1; 4], 0), Err(Fail::Errno(fs::EFBIG)));
        assert_eq!(p.write(g, max - 8, &[1; 4], 0), Ok(4));
    }

    #[test]
    fn no_room_is_said_at_the_start_of_a_write_and_not_in_the_middle() {
        let new = || {
            let mut p = P9::new("t", Fs::from_json(br#"{"version":3,"fsroot":[]}"#).unwrap());
            p.msize = 128 * 1024 + 24;
            p.fs.set_write_limit(Some(10 * 4096 + 1000));
            let f = p.fs.create(fs::ROOT, b"f", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
            (p, f)
        };
        let put = |p: &mut P9, f: Ino, offset: u64, at: Option<u64>, len: usize| {
            p.data_at = at;
            p.write(f, offset, &vec![7; len], 0)
        };
        let full = || Err(Fail::Errno(fs::ENOSPC));
        // Three pages at a time, from the same three: refused at the start of the fifth write
        let (mut p, f) = new();
        for k in 0..12 {
            assert_eq!(put(&mut p, f, k * 4096, Some((k % 3) << 12), 4096), Ok(4096), "{k}");
        }
        assert_eq!(put(&mut p, f, 12 * 4096, Some(0), 4096), full());
        // One write of more than a request holds: at the start of the second request
        let (mut p, f) = new();
        for k in 0..32 {
            assert_eq!(put(&mut p, f, k << 12, Some(k << 12), 4096), Ok(4096), "{k}");
        }
        assert_eq!(put(&mut p, f, 32 << 12, Some(32 << 12), 4096), full());
        // 5000 bytes from the middle of a page: two pieces
        let (mut p, f) = new();
        for k in 0..9 {
            assert_eq!(put(&mut p, f, k * 5000, Some(0x100), 3840), if k < 8 { Ok(3840) } else { full() });
            if k < 8 {
                assert_eq!(put(&mut p, f, k * 5000 + 3840, None, 1160), Ok(1160), "{k}");
            }
        }
        // And no farther past the limit than that, however it is asked
        let (mut p, f) = new();
        let mut held = 0;
        for k in 0..400 {
            let g = p.fs.create(fs::ROOT, format!("{k}").as_bytes(), fs::S_IFREG, 0, 0, 0);
            for i in 0..31 {
                let Ok(g) = g else { break };
                let _ = put(&mut p, g, i << 12, Some(i << 12), 4096);
            }
            p.fs.truncate(f, 0).unwrap();
            held = held.max(p.fs.write_budget().unwrap().used());
        }
        assert!(held <= 10 * 4096 + 1000 + 2 * p.msize as i64, "{held}");
    }

    #[test]
    fn requests_waiting_for_a_blob_are_bounded() {
        let json = br#"{"version":3,"fsroot":[["f",3,0,33188,0,0,"a"]]}"#;
        let mut p = P9::new("t", Fs::from_json(json).unwrap());
        let io = Io::new(Arc::new(crate::smp::Machine::new(4 << 20, 1)), || 0);
        let f = p.fs.lookup_path("/f").unwrap();
        p.set_fid(7, f, 0);
        let mut t = Transport::new(40, 0, &[128]);
        t.status = 4;
        let q = &mut t.queues[0];
        (q.desc, q.avail, q.used, q.ready) = (0x1000, 0x2000, 0x3000, true);
        // One chain, its readable part claiming far more than the request's size field
        io.write(0x1_0000, &tread(7, 0, 3));
        for (i, (addr, len, flags)) in
            [(0x1_0000u64, 512u32 << 10, 1u16), (0x10_0000, 4096, 2)].into_iter().enumerate()
        {
            let mut d = [0u8; 16];
            d[..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..].copy_from_slice(&1u16.to_le_bytes());
            io.write(0x1000 + 16 * i as u64, &d);
        }
        // Offered again and again, never waiting for an answer
        for round in 1..=3 {
            io.write_u16(0x2002, 128 * round);
            p.notify(&io, &mut t, 0);
        }
        assert_eq!(p.parked.len(), 128);
        assert!(p.parked.iter().all(|p| p.request.len() == 23));
        assert_eq!(t.queues[0].used_idx, 256, "the rest were answered at once");
        let mut reply = [0u8; 11];
        io.read(0x10_0000, &mut reply);
        assert_eq!((reply[4], &reply[7..]), (TLERROR + 1, &fs::EAGAIN.to_le_bytes()[..]));
    }

    #[test]
    fn a_restore_keeps_the_hosts_write_budget_and_allowances() {
        let json = br#"{"version":3,"fsroot":[["log",0,0,33188,0,0]]}"#;
        let mut p = P9::new("t", Fs::from_json(json).unwrap());
        p.fs.set_write_limit(Some(1 << 20));
        let log = p.fs.lookup_path("/log").unwrap();
        p.fs.set_allowance(log, Some(100));
        let mut w = W::new();
        p.save(&mut w);
        // Written after the snapshot: not part of what the restored tree holds
        let f = p.fs.create(fs::ROOT, b"x", fs::S_IFREG | 0o644, 0, 0, 0).unwrap();
        p.fs.write(f, 0, &[1; 1000], 0).unwrap();
        let before = p.fs.write_budget().unwrap();
        p.load(&mut R(&w.0)).unwrap();
        let after = p.fs.write_budget().expect("still set");
        assert_eq!((after.limit, after.used()), (1 << 20, 0));
        assert!(before.used() > 1000);
        let log = p.fs.lookup_path("/log").unwrap();
        p.fs.write(log, 0, &[1; 50], 0).unwrap();
        assert_eq!(p.fs.write_budget().unwrap().used(), 0, "the log is still outside it");
        // A load that fails leaves them too
        assert!(p.load(&mut R(&w.0[..4])).is_none());
        assert_eq!(p.fs.write_budget().map(|b| b.limit), Some(1 << 20));
    }

    #[test]
    fn a_snapshot_cannot_set_a_message_size_replies_do_not_fit() {
        let json = br#"{"version":3,"fsroot":[["f",3,0,33188,0,0,"a"]]}"#;
        for (saved, loaded) in [(0, 4096), (11, 4096), (1 << 30, MAX_MSIZE), (8192, 8192)] {
            let mut p = P9::new("t", Fs::from_json(json).unwrap());
            p.msize = saved;
            let mut w = W::new();
            p.save(&mut w);
            let mut back = P9::new("t", Fs::from_json(json).unwrap());
            back.load(&mut R(&w.0)).unwrap();
            assert_eq!(back.msize, loaded, "saved {saved}");
            // A read sizes its reply from msize: no underflow
            back.fs.provide_blob("a", b"abc".to_vec()).unwrap();
            let io = Io::new(Arc::new(crate::smp::Machine::new(1 << 20, 1)), || 0);
            let f = back.fs.lookup_path("/f").unwrap();
            back.set_fid(7, f, 0);
            back.handle(&io, &tread(7, 0, 64)).unwrap();
        }
    }
}
