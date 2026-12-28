//! The 9p server's filesystem: an inode tree in memory, built from v86's
//! `filesystem.json` (format 3). File contents are content-addressed blobs
//! the host fetches on first use (`Event::Blob`); files the guest writes keep
//! their contents here, and are part of snapshots.
//!
//! A large file can be a list of chunks instead of one blob: reads fetch only
//! the chunks they cover, and writes copy only the chunks they touch.
//!
//! A native host keeps the decompressed blobs in an unlinked temporary file (`crate::spill`) and
//! reads them with pread; elsewhere they are in the heap, up to the cache budget.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use super::json::{self, Json};
use crate::ser::{R, W};
use crate::spill::{Extent, Spill, Spilled};

pub type Ino = u64;
pub const ROOT: Ino = 1;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

pub const ENOENT: u32 = 2;
pub const EIO: u32 = 5;
pub const EBADF: u32 = 9;
pub const EAGAIN: u32 = 11;
pub const EEXIST: u32 = 17;
pub const EXDEV: u32 = 18;
pub const ENOTDIR: u32 = 20;
pub const EISDIR: u32 = 21;
pub const EINVAL: u32 = 22;
pub const EFBIG: u32 = 27;
pub const ENOSPC: u32 = 28;
pub const ENOTEMPTY: u32 = 39;
pub const ENODATA: u32 = 61;
pub const EOPNOTSUPP: u32 = 95;
pub const EPERM: u32 = 1;

/// Largest file the guest may grow (they live in host memory).
const MAX_FILE: u64 = 1 << 31;
/// A file the guest writes past this size is kept in chunks of it (Content::Chunks): it grows a
/// chunk at a time, each made once at its size, instead of in one buffer that doubles (and moves,
/// leaving the old one in a wasm heap, which never shrinks) as the file grows.
const WRITE_CHUNK: usize = 1 << 20;
/// Fetched file contents kept at most by default; older ones are fetched again
/// when needed (the guest's page cache keeps what it uses often anyway). Hosts
/// set their own budget (`DeviceConfig::fs_cache`, `Board::set_fs_cache`).
pub const DEFAULT_CACHE: usize = 256 << 20;
/// What an inode costs the write budget besides its contents (`set_write_limit`): its record here
const INODE_COST: u64 = 256;
/// What a name in a directory costs it besides the name's bytes
const ENTRY_COST: u64 = 64;

/// A budget on the host memory the guest's writes hold (`Fs::set_write_limit`). `held` is what
/// every inode's own bytes (written contents, symlink targets, directory entries, the inodes
/// themselves) add up to now; `base` what they added up to when the budget was set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WriteBudget {
    pub limit: u64,
    base: u64,
    held: u64,
    /// A write was refused with ENOSPC
    pub hit: bool,
}

impl WriteBudget {
    /// Bytes the guest's writes hold beyond what they held when the budget was set (negative
    /// when it has removed more than it wrote).
    pub fn used(&self) -> i64 {
        self.held as i64 - self.base as i64
    }

    /// Bytes still to be written before ENOSPC.
    pub fn left(&self) -> u64 {
        (self.limit as i64 - self.used()).max(0) as u64
    }
}

#[derive(Clone, Debug)]
pub enum Content {
    Dir {
        entries: BTreeMap<Vec<u8>, Ino>,
        parent: Ino,
    },
    Symlink(Vec<u8>),
    /// Contents in blob `name` (fetched lazily), `size` bytes.
    Blob(String),
    Mem(Vec<u8>),
    /// Contents in pieces, back to back; their lengths add up to `size`.
    Chunks(Vec<Chunk>),
    /// Devices, FIFOs, sockets.
    Special,
}

/// `len` bytes of a chunked file.
#[derive(Clone, Debug)]
pub struct Chunk {
    pub len: u64,
    pub data: Piece,
}

#[derive(Clone, Debug)]
pub enum Piece {
    /// The first `len` bytes of a blob (fetched lazily).
    Blob(String),
    /// Written by the guest: exactly `len` bytes.
    Mem(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Inode {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub rdev: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
    pub content: Content,
    /// References from 9p fids (not saved; recomputed from the fid table).
    pub refs: u32,
    /// Which version of its bytes and size it holds: a stamp from the file system's clock, new
    /// at creation and at every write or truncate (not saved: a restore stamps afresh)
    pub data_gen: u64,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
    pub fn qid_type(&self) -> u8 {
        match self.mode & S_IFMT {
            S_IFDIR => 0x80,
            S_IFLNK => 0x02,
            _ => 0,
        }
    }
}

/// Why an operation could not complete.
#[derive(Debug, PartialEq)]
pub enum Fail {
    /// errno for the guest
    Errno(u32),
    /// Waits for these blobs from the host.
    Need(Vec<String>),
}

impl From<u32> for Fail {
    fn from(e: u32) -> Fail {
        Fail::Errno(e)
    }
}

pub type Res<T> = Result<T, Fail>;

/// The most bytes read from the spill file at once for a sink that wants slices.
const EACH: u64 = 64 << 10;

/// The bytes of a blob or of a file: in memory, or in the spill file. A read of the spill file that fails is EIO.
enum Bytes<'a> {
    Mem(&'a [u8]),
    Spilled(&'a Spill, Extent),
}

impl Bytes<'_> {
    fn len(&self) -> u64 {
        match self {
            Bytes::Mem(d) => d.len() as u64,
            Bytes::Spilled(_, e) => e.len,
        }
    }

    /// The first `n` bytes of it (`n` is at most its length).
    fn prefix(self, n: u64) -> Self {
        match self {
            Bytes::Mem(d) => Bytes::Mem(&d[..n as usize]),
            Bytes::Spilled(s, e) => Bytes::Spilled(s, Extent { len: n, ..e }),
        }
    }

    /// Bytes `a..b` of it, appended to `out`.
    fn append_to(&self, a: u64, b: u64, out: &mut Vec<u8>) -> Res<()> {
        match self {
            Bytes::Mem(d) => out.extend_from_slice(d.get(a as usize..b as usize).ok_or(EIO)?),
            Bytes::Spilled(s, e) => {
                let at = out.len();
                out.resize(at + (b - a) as usize, 0);
                if s.read_at(*e, a, &mut out[at..]).is_err() {
                    out.truncate(at);
                    return Err(EIO.into());
                }
            },
        }
        Ok(())
    }

    /// All of it.
    fn to_vec(&self) -> Res<Vec<u8>> {
        let mut out = Vec::with_capacity(self.len() as usize);
        self.append_to(0, self.len(), &mut out)?;
        Ok(out)
    }

    /// Bytes `a..b` of it given to `f` as they lie (the position of each piece from `a`, and the piece): at
    /// once if in memory, in pieces of at most `EACH` bytes from the file.
    fn each(&self, a: u64, b: u64, mut f: impl FnMut(usize, &[u8])) -> Res<()> {
        match self {
            Bytes::Mem(d) => f(0, d.get(a as usize..b as usize).ok_or(EIO)?),
            Bytes::Spilled(s, e) => {
                let mut buf = vec![0u8; (b - a).min(EACH) as usize];
                let mut at = a;
                while at < b {
                    let n = (b - at).min(EACH) as usize;
                    s.read_at(*e, at, &mut buf[..n]).map_err(|_| EIO)?;
                    f((at - a) as usize, &buf[..n]);
                    at += n as u64;
                }
            },
        }
        Ok(())
    }
}

/// What a file system holds in host memory: the decompressed blobs it fetched and did not spill (at most `cache_limit`
/// bytes), and the contents of the files the guest wrote, which stay until the file is removed (`written_capacity` is
/// what the buffers were made at, `written_bytes` what is in them). The blobs in the spill file are not in memory:
/// `spilled_blobs` and `spilled_bytes` count them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub inodes: usize,
    pub cached_blobs: usize,
    pub cached_bytes: usize,
    pub cache_limit: usize,
    pub spilled_blobs: usize,
    pub spilled_bytes: u64,
    pub written_buffers: usize,
    pub written_bytes: usize,
    pub written_capacity: usize,
}

/// What the host set on a file system, which a new tree for the same machine keeps: see
/// `Fs::host_limits`.
pub(crate) struct HostLimits {
    cache: usize,
    budget: Option<WriteBudget>,
    /// Allowances by the file's path (inode numbers are the tree's own)
    allowances: Vec<(Vec<Vec<u8>>, u64)>,
}

pub struct Fs {
    inodes: Vec<Option<Inode>>,
    free: Vec<Ino>,
    /// Decompressed blobs fetched so far and kept in memory (not saved: fetched again), oldest
    /// first in `order`, at most `max_cached` bytes.
    blobs: HashMap<String, Arc<Vec<u8>>>,
    /// Decompressed blobs fetched so far and written to `spill`: never evicted, and not in the heap.
    spilled: HashMap<String, Extent>,
    spill: Spill,
    order: VecDeque<String>,
    cached: usize,
    max_cached: usize,
    /// Blobs the host could not provide: reads fail with EIO.
    failed: HashSet<String>,
    /// Chunks a waiting read covers: kept until it completes, so a read over
    /// several chunks doesn't lose the first while it waits for the next.
    pinned: HashSet<String>,
    /// The last `Inode::data_gen` handed out
    clock: u64,
    /// The guest's write budget, if one is set (host-side: not saved)
    budget: Option<WriteBudget>,
    /// Files with a size limit of their own, outside the write budget (`set_allowance`)
    allowances: HashMap<Ino, u64>,
}

impl Fs {
    /// Just an empty root directory.
    pub fn empty() -> Fs {
        let mut fs = Fs {
            inodes: vec![None],
            free: Vec::new(),
            blobs: HashMap::new(),
            spilled: HashMap::new(),
            spill: Spill::new(),
            order: VecDeque::new(),
            cached: 0,
            max_cached: DEFAULT_CACHE,
            failed: HashSet::new(),
            pinned: HashSet::new(),
            clock: 0,
            budget: None,
            allowances: HashMap::new(),
        };
        let root = fs.alloc(Inode {
            mode: S_IFDIR | 0o755,
            uid: 0,
            gid: 0,
            nlink: 2,
            size: 4096,
            rdev: 0,
            atime: (0, 0),
            mtime: (0, 0),
            ctime: (0, 0),
            content: Content::Dir {
                entries: BTreeMap::new(),
                parent: ROOT,
            },
            refs: 0,
            data_gen: 0,
        });
        debug_assert_eq!(root, ROOT);
        fs
    }

    /// Build the tree described by v86's `filesystem.json`.
    pub fn from_json(text: &[u8]) -> Result<Fs, String> {
        let doc = json::parse(text)?;
        let version = doc.get("version").and_then(Json::as_f64).unwrap_or(0.0);
        if version != 3.0 {
            return Err(format!(
                "filesystem.json version {version}: only version 3 is supported"
            ));
        }
        let root = doc
            .get("fsroot")
            .and_then(Json::as_arr)
            .ok_or("filesystem.json has no fsroot")?;
        let mut fs = Fs::empty();
        fs.add_children(ROOT, root)?;
        Ok(fs)
    }

    fn add_children(&mut self, dir: Ino, list: &[Json]) -> Result<(), String> {
        for e in list {
            let a = e.as_arr().ok_or("filesystem.json: entry is not an array")?;
            let field = |i: usize| a.get(i).and_then(Json::as_f64).unwrap_or(0.0) as u64;
            let name = a
                .first()
                .and_then(Json::as_str)
                .ok_or("filesystem.json: entry without a name")?;
            let mode = field(3) as u32;
            let mtime = (field(2), 0);
            let target = a.get(6);
            let mut inode = Inode {
                mode,
                uid: field(4) as u32,
                gid: field(5) as u32,
                nlink: 1,
                size: field(1),
                rdev: 0,
                atime: mtime,
                mtime,
                ctime: mtime,
                content: Content::Special,
                refs: 0,
                data_gen: 0,
            };
            match mode & S_IFMT {
                S_IFDIR => {
                    inode.nlink = 2;
                    inode.size = 4096;
                    inode.content = Content::Dir {
                        entries: BTreeMap::new(),
                        parent: dir,
                    };
                },
                S_IFLNK => {
                    let t = target.and_then(Json::as_str).unwrap_or("");
                    inode.size = t.len() as u64;
                    inode.content = Content::Symlink(t.as_bytes().to_vec());
                },
                S_IFREG => {
                    inode.content = match target {
                        Some(Json::Str(blob)) if inode.size > 0 && !blob.is_empty() => {
                            Content::Blob(blob.to_string())
                        },
                        Some(Json::Arr(list)) if inode.size > 0 => {
                            Content::Chunks(Self::chunks_from_json(name, inode.size, list)?)
                        },
                        _ => {
                            inode.size = 0;
                            Content::Mem(Vec::new())
                        },
                    };
                },
                _ => {},
            }
            let is_dir = inode.is_dir();
            let ino = self.alloc(inode);
            self.link_into(dir, name.as_bytes(), ino);
            if is_dir {
                let d = self.get_mut(dir).unwrap();
                d.nlink = d.nlink.saturating_add(1);
                if let Some(children) = target.and_then(Json::as_arr) {
                    self.add_children(ino, children)?;
                }
            }
        }
        Ok(())
    }

    /// A chunked file's `[[blob, length], ...]`.
    fn chunks_from_json(name: &str, size: u64, list: &[Json]) -> Result<Vec<Chunk>, String> {
        let mut chunks = Vec::with_capacity(list.len());
        let mut total = 0u64;
        for c in list {
            let pair = c.as_arr().unwrap_or(&[]);
            let (Some(blob), Some(len)) = (
                pair.first().and_then(Json::as_str),
                pair.get(1).and_then(Json::as_f64),
            ) else {
                return Err(format!(
                    "filesystem.json: {name}: a chunk is not [blob, length]"
                ));
            };
            let len = len as u64;
            if len == 0 {
                continue;
            }
            total += len;
            chunks.push(Chunk {
                len,
                data: Piece::Blob(blob.to_string()),
            });
        }
        if total != size {
            return Err(format!(
                "filesystem.json: {name}: chunks hold {total} bytes, the file {size}"
            ));
        }
        Ok(chunks)
    }

    /// A stamp no inode has had before.
    fn next_gen(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// The version of the file's bytes and size (`Inode::data_gen`): what is cached from them
    /// is good while it is the same.
    pub fn data_gen(&self, ino: Ino) -> Option<u64> {
        Some(self.get(ino)?.data_gen)
    }

    fn alloc(&mut self, mut inode: Inode) -> Ino {
        inode.data_gen = self.next_gen();
        if let Some(i) = self.free.pop() {
            self.inodes[i as usize] = Some(inode);
            i
        } else {
            self.inodes.push(Some(inode));
            (self.inodes.len() - 1) as Ino
        }
    }

    // ------------------------------------------------------------ write budget

    /// Hold the guest's writes to `limit` bytes of host memory beyond what they hold now (None:
    /// no limit, as by default). Past it, what would hold more fails with ENOSPC, and `statfs`
    /// says what is left. What counts: the bytes of files written (a file the guest changes is
    /// copied into memory, the chunks it touches of a large one), symlink targets, directory
    /// entries and the inodes themselves; not the cache of fetched contents, which has its own
    /// budget (`set_cache_limit`). Setting it again starts the count again from here.
    pub fn set_write_limit(&mut self, limit: Option<u64>) {
        self.budget = limit.map(|limit| {
            let held = self.held();
            WriteBudget { limit, base: held, held, hit: false }
        });
    }

    /// Take the write budget off for what the host puts in, until `resume_budget` has it back.
    pub(crate) fn pause_budget(&mut self) -> Option<WriteBudget> {
        self.budget.take()
    }

    /// The write budget again, with as much of it used as when it was paused.
    pub(crate) fn resume_budget(&mut self, paused: Option<WriteBudget>) {
        self.budget = paused.map(|b| {
            let held = self.held();
            WriteBudget { base: (b.base + held).saturating_sub(b.held), held, ..b }
        });
    }

    /// Give file `ino` a size limit of its own (`max` bytes: a write that starts within it is
    /// taken whole, one that starts past it dropped, answered as written), outside the write budget: what it holds is neither counted in the
    /// budget nor refused by it. How a host lets a guest's output (a log it reads back) go on
    /// while the guest's other writes are at their limit, and still bounds it. None takes it
    /// back into the budget. Forgotten when the file is.
    pub fn set_allowance(&mut self, ino: Ino, max: Option<u64>) {
        let was = self.held_by_ino(ino);
        match max {
            Some(m) => {
                self.allowances.insert(ino, m);
            },
            None => {
                self.allowances.remove(&ino);
            },
        }
        // In or out of the budget without changing what is used of it
        let now = self.held_by_ino(ino);
        if let Some(b) = &mut self.budget {
            b.held = (b.held + now).saturating_sub(was);
            b.base = (b.base + now).saturating_sub(was);
        }
    }

    /// The write budget and what is used of it, if one is set.
    pub fn write_budget(&self) -> Option<WriteBudget> {
        self.budget
    }

    /// The names that lead from the root to `ino` (None if no directory names it).
    fn names_of(&self, mut ino: Ino) -> Option<Vec<Vec<u8>>> {
        let mut names = Vec::new();
        while ino != ROOT {
            if names.len() > self.inodes.len() {
                return None;
            }
            let (dir, name) = self.inodes.iter().enumerate().find_map(|(dir, i)| {
                let Content::Dir { entries, .. } = &i.as_ref()?.content else {
                    return None;
                };
                let (name, _) = entries.iter().find(|&(_, &child)| child == ino)?;
                Some((dir as Ino, name.clone()))
            })?;
            names.push(name);
            ino = dir;
        }
        names.reverse();
        Some(names)
    }

    /// What the host set, to put on the tree that replaces this one (`set_host_limits`).
    pub(crate) fn host_limits(&self) -> HostLimits {
        HostLimits {
            cache: self.max_cached,
            budget: self.budget,
            allowances: self
                .allowances
                .iter()
                .filter_map(|(&ino, &max)| Some((self.names_of(ino)?, max)))
                .collect(),
        }
    }

    /// Another tree's limits on this one, a restored snapshot's: the write budget keeps what it
    /// was measured from, so what this tree holds beyond that counts as written. Allowances go to
    /// the files at the same paths.
    pub(crate) fn set_host_limits(&mut self, limits: HostLimits) {
        self.set_cache_limit(limits.cache);
        self.allowances.clear();
        for (names, max) in limits.allowances {
            let ino = names.iter().try_fold(ROOT, |dir, name| self.lookup(dir, name).ok());
            if let Some(ino) = ino {
                self.allowances.insert(ino, max);
            }
        }
        self.budget = limits.budget.map(|b| WriteBudget { held: self.held(), ..b });
    }

    /// What every inode holds in memory for the budget.
    fn held(&self) -> u64 {
        (0..self.inodes.len() as Ino).map(|i| self.held_by_ino(i)).sum()
    }

    /// What an inode holds in memory for the budget.
    fn held_by(i: &Inode) -> u64 {
        INODE_COST
            + match &i.content {
                Content::Mem(d) => d.len() as u64,
                Content::Chunks(chunks) => chunks
                    .iter()
                    .filter(|c| matches!(c.data, Piece::Mem(_)))
                    .map(|c| c.len)
                    .sum(),
                Content::Symlink(t) => t.len() as u64,
                Content::Dir { entries, .. } => {
                    entries.keys().map(|k| ENTRY_COST + k.len() as u64).sum()
                },
                _ => 0,
            }
    }

    /// What an inode holds for the budget: nothing for a file with an allowance of its own
    fn held_by_ino(&self, ino: Ino) -> u64 {
        if self.allowances.contains_key(&ino) {
            return 0;
        }
        self.get(ino).map_or(0, Self::held_by)
    }

    /// Room for `more` bytes, or ENOSPC (and the budget remembers it was hit).
    fn reserve(&mut self, more: u64) -> Res<()> {
        if let Some(b) = &mut self.budget {
            if more > 0 && b.used().saturating_add(more as i64) > b.limit as i64 {
                b.hit = true;
                return Err(ENOSPC.into());
            }
        }
        Ok(())
    }

    /// The budget's count moves by what an inode's holding went from `before` to `after`.
    fn held_changed(&mut self, before: u64, after: u64) {
        if let Some(b) = &mut self.budget {
            b.held = (b.held + after).saturating_sub(before);
        }
    }

    pub fn get(&self, ino: Ino) -> Option<&Inode> {
        self.inodes.get(ino as usize)?.as_ref()
    }

    pub fn get_mut(&mut self, ino: Ino) -> Option<&mut Inode> {
        self.inodes.get_mut(ino as usize)?.as_mut()
    }

    pub fn inode(&self, ino: Ino) -> Res<&Inode> {
        self.get(ino).ok_or(Fail::Errno(ENOENT))
    }

    fn inode_mut(&mut self, ino: Ino) -> Res<&mut Inode> {
        self.get_mut(ino).ok_or(Fail::Errno(ENOENT))
    }

    fn entries(&self, dir: Ino) -> Res<&BTreeMap<Vec<u8>, Ino>> {
        match &self.inode(dir)?.content {
            Content::Dir { entries, .. } => Ok(entries),
            _ => Err(ENOTDIR.into()),
        }
    }

    fn entries_mut(&mut self, dir: Ino) -> Res<&mut BTreeMap<Vec<u8>, Ino>> {
        match &mut self.inode_mut(dir)?.content {
            Content::Dir { entries, .. } => Ok(entries),
            _ => Err(ENOTDIR.into()),
        }
    }

    fn link_into(&mut self, dir: Ino, name: &[u8], ino: Ino) {
        if let Ok(e) = self.entries_mut(dir) {
            if e.insert(name.to_vec(), ino).is_none() {
                self.held_changed(0, ENTRY_COST + name.len() as u64);
            }
        }
    }

    /// Take `name` out of `dir` (the inode it named is left as it is).
    fn unlink_from(&mut self, dir: Ino, name: &[u8]) -> Res<()> {
        if self.entries_mut(dir)?.remove(name).is_some() {
            self.held_changed(ENTRY_COST + name.len() as u64, 0);
        }
        Ok(())
    }

    pub fn parent(&self, dir: Ino) -> Ino {
        match self.get(dir).map(|i| &i.content) {
            Some(Content::Dir { parent, .. }) => *parent,
            _ => ROOT,
        }
    }

    pub fn lookup(&self, dir: Ino, name: &[u8]) -> Res<Ino> {
        match name {
            b"." | b"" => {
                self.entries(dir)?;
                Ok(dir)
            },
            b".." => {
                self.entries(dir)?;
                Ok(self.parent(dir))
            },
            _ => self
                .entries(dir)?
                .get(name)
                .copied()
                .ok_or(Fail::Errno(ENOENT)),
        }
    }

    /// Resolve an absolute path (following no symlinks but the last).
    pub fn lookup_path(&self, path: &str) -> Option<Ino> {
        let mut ino = ROOT;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            ino = self.lookup(ino, part.as_bytes()).ok()?;
        }
        Some(ino)
    }

    /// Directory listing including "." and "..".
    pub fn list(&self, dir: Ino) -> Res<Vec<(Vec<u8>, Ino)>> {
        let mut out = vec![(b".".to_vec(), dir), (b"..".to_vec(), self.parent(dir))];
        out.extend(self.entries(dir)?.iter().map(|(k, &v)| (k.clone(), v)));
        Ok(out)
    }

    fn check_name(name: &[u8]) -> Res<()> {
        if name.is_empty()
            || name == b"."
            || name == b".."
            || name.contains(&b'/')
            || name.len() > 255
        {
            return Err(EINVAL.into());
        }
        Ok(())
    }

    /// Create a new inode named `name` in `dir`.
    pub fn create(
        &mut self,
        dir: Ino,
        name: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
        now: u64,
    ) -> Res<Ino> {
        Self::check_name(name)?;
        if self.entries(dir)?.contains_key(name) {
            return Err(EEXIST.into());
        }
        self.reserve(INODE_COST + ENTRY_COST + name.len() as u64)?;
        let t = (now, 0);
        let content = match mode & S_IFMT {
            S_IFDIR => Content::Dir {
                entries: BTreeMap::new(),
                parent: dir,
            },
            S_IFREG => Content::Mem(Vec::new()),
            S_IFLNK => Content::Symlink(Vec::new()),
            _ => Content::Special,
        };
        let is_dir = mode & S_IFMT == S_IFDIR;
        let ino = self.alloc(Inode {
            mode,
            uid,
            gid,
            nlink: if is_dir { 2 } else { 1 },
            size: if is_dir { 4096 } else { 0 },
            rdev: 0,
            atime: t,
            mtime: t,
            ctime: t,
            content,
            refs: 0,
            data_gen: 0,
        });
        self.held_changed(0, INODE_COST);
        self.link_into(dir, name, ino);
        let d = self.inode_mut(dir)?;
        if is_dir {
            d.nlink = d.nlink.saturating_add(1);
        }
        d.mtime = t;
        d.ctime = t;
        Ok(ino)
    }

    pub fn symlink(
        &mut self,
        dir: Ino,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
        now: u64,
    ) -> Res<Ino> {
        self.reserve(INODE_COST + ENTRY_COST + name.len() as u64 + target.len() as u64)?;
        let ino = self.create(dir, name, S_IFLNK | 0o777, uid, gid, now)?;
        let i = self.inode_mut(ino)?;
        i.size = target.len() as u64;
        i.content = Content::Symlink(target.to_vec());
        self.held_changed(0, target.len() as u64);
        Ok(ino)
    }

    pub fn link(&mut self, dir: Ino, name: &[u8], target: Ino, now: u64) -> Res<()> {
        Self::check_name(name)?;
        if self.inode(target)?.is_dir() {
            return Err(EPERM.into());
        }
        if self.entries(dir)?.contains_key(name) {
            return Err(EEXIST.into());
        }
        self.reserve(ENTRY_COST + name.len() as u64)?;
        self.link_into(dir, name, target);
        let i = self.inode_mut(target)?;
        i.nlink = i.nlink.saturating_add(1);
        i.ctime = (now, 0);
        Ok(())
    }

    /// Drop an inode once nothing names or references it.
    fn maybe_free(&mut self, ino: Ino) {
        if ino == ROOT {
            return;
        }
        if let Some(i) = self.get(ino) {
            if i.nlink == 0 && i.refs == 0 {
                let held = if self.budget.is_some() && !self.allowances.contains_key(&ino) { Self::held_by(i) } else { 0 };
                self.inodes[ino as usize] = None;
                self.free.push(ino);
                self.allowances.remove(&ino);
                self.held_changed(held, 0);
            }
        }
    }

    pub fn add_ref(&mut self, ino: Ino) {
        if let Some(i) = self.get_mut(ino) {
            i.refs += 1;
        }
    }

    pub fn drop_ref(&mut self, ino: Ino) {
        if let Some(i) = self.get_mut(ino) {
            i.refs = i.refs.saturating_sub(1);
        }
        self.maybe_free(ino);
    }

    /// unlinkat: `rmdir` says whether the guest expects a directory.
    pub fn unlink(&mut self, dir: Ino, name: &[u8], rmdir: bool, now: u64) -> Res<()> {
        let ino = self.lookup(dir, name)?;
        if name == b"." || name == b".." {
            return Err(EINVAL.into());
        }
        let is_dir = self.inode(ino)?.is_dir();
        if rmdir && !is_dir {
            return Err(ENOTDIR.into());
        }
        if !rmdir && is_dir {
            return Err(EISDIR.into());
        }
        if is_dir && !self.entries(ino)?.is_empty() {
            return Err(ENOTEMPTY.into());
        }
        self.unlink_from(dir, name)?;
        let d = self.inode_mut(dir)?;
        if is_dir {
            d.nlink = d.nlink.saturating_sub(1);
        }
        d.mtime = (now, 0);
        d.ctime = (now, 0);
        let i = self.inode_mut(ino)?;
        i.nlink = if is_dir { 0 } else { i.nlink.saturating_sub(1) };
        i.ctime = (now, 0);
        self.maybe_free(ino);
        Ok(())
    }

    /// Whether directory `a` is `b` or above it. A chain of parents that never reaches the root (a
    /// snapshot's, or a removed directory's) counts as yes: the caller then refuses.
    fn is_ancestor(&self, a: Ino, mut b: Ino) -> bool {
        // No chain without a cycle is longer than there are inodes
        for _ in 0..=self.inodes.len() {
            if a == b {
                return true;
            }
            if b == ROOT {
                return false;
            }
            b = self.parent(b);
        }
        true
    }

    pub fn rename(
        &mut self,
        odir: Ino,
        oname: &[u8],
        ndir: Ino,
        nname: &[u8],
        now: u64,
    ) -> Res<()> {
        // "." and ".." name a directory that stays where it is: moved, it would have two names
        Self::check_name(oname)?;
        Self::check_name(nname)?;
        let ino = self.lookup(odir, oname)?;
        if odir == ndir && oname == nname {
            return Ok(());
        }
        let is_dir = self.inode(ino)?.is_dir();
        self.entries(ndir)?;
        if is_dir && self.is_ancestor(ino, ndir) {
            return Err(EINVAL.into());
        }
        if let Ok(existing) = self.lookup(ndir, nname) {
            if existing == ino {
                // Another name of the same file: rename(2) does nothing.
                return Ok(());
            }
            let e_dir = self.inode(existing)?.is_dir();
            if e_dir != is_dir {
                return Err(if e_dir { EISDIR } else { ENOTDIR }.into());
            }
            self.unlink(ndir, nname, e_dir, now)?;
        }
        self.unlink_from(odir, oname)?;
        self.link_into(ndir, nname, ino);
        if is_dir {
            if let Content::Dir { parent, .. } = &mut self.inode_mut(ino)?.content {
                *parent = ndir;
            }
            let from = self.inode_mut(odir)?;
            from.nlink = from.nlink.saturating_sub(1);
            let to = self.inode_mut(ndir)?;
            to.nlink = to.nlink.saturating_add(1);
        }
        for d in [odir, ndir] {
            let d = self.inode_mut(d)?;
            d.mtime = (now, 0);
            d.ctime = (now, 0);
        }
        self.inode_mut(ino)?.ctime = (now, 0);
        Ok(())
    }

    /// A blob's bytes, if it is here.
    fn blob_bytes(&self, name: &str) -> Option<Bytes<'_>> {
        if let Some(b) = self.blobs.get(name) {
            return Some(Bytes::Mem(b));
        }
        let e = *self.spilled.get(name)?;
        Some(Bytes::Spilled(&self.spill, e))
    }

    /// The contents of a regular file, fetching its blob first if needed.
    fn data(&mut self, ino: Ino) -> Res<Bytes<'_>> {
        let name = match &self.inode(ino)?.content {
            Content::Blob(name) => name.clone(),
            Content::Mem(_) => {
                let Content::Mem(d) = &self.inode(ino)?.content else {
                    unreachable!()
                };
                return Ok(Bytes::Mem(d));
            },
            Content::Dir { .. } => return Err(EISDIR.into()),
            _ => return Err(EINVAL.into()),
        };
        if self.failed.contains(&name) {
            return Err(EIO.into());
        }
        match self.blob_bytes(&name) {
            Some(b) => Ok(b),
            None => Err(Fail::Need(vec![name])),
        }
    }

    /// A chunk's contents, if fetched (EIO if the host failed it, or it is short).
    fn piece<'a>(&'a self, c: &'a Chunk) -> Res<Option<Bytes<'a>>> {
        match &c.data {
            Piece::Mem(d) => Ok(Some(Bytes::Mem(d))),
            Piece::Blob(n) if self.failed.contains(n) => Err(EIO.into()),
            Piece::Blob(n) => match self.blob_bytes(n) {
                Some(b) if b.len() >= c.len => Ok(Some(b.prefix(c.len))),
                Some(_) => Err(EIO.into()),
                None => Ok(None),
            },
        }
    }

    /// The chunks overlapping `start..end`, as (index, offset of the chunk).
    fn chunks_in(chunks: &[Chunk], start: u64, end: u64) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        if start >= end {
            return out;
        }
        let mut pos = 0u64;
        for (k, c) in chunks.iter().enumerate() {
            if pos >= end {
                break;
            }
            if pos + c.len > start {
                out.push((k, pos));
            }
            pos += c.len;
        }
        out
    }

    /// Every chunk of `start..end` is fetched, or the ones still missing are asked
    /// for (and those already here pinned until then).
    fn need_chunks(&mut self, ino: Ino, start: u64, end: u64) -> Res<()> {
        let Content::Chunks(chunks) = &self.inode(ino)?.content else {
            return Ok(());
        };
        let mut missing = Vec::new();
        let mut covered = Vec::new();
        for (k, _) in Self::chunks_in(chunks, start, end) {
            let c = &chunks[k];
            if let Piece::Blob(n) = &c.data {
                if self.piece(c)?.is_none() && !missing.contains(n) {
                    missing.push(n.clone());
                }
                covered.push(n.clone());
            }
        }
        if missing.is_empty() {
            for n in &covered {
                self.pinned.remove(n);
            }
            Ok(())
        } else {
            self.pinned.extend(covered);
            Err(Fail::Need(missing))
        }
    }

    fn read_chunks(&mut self, ino: Ino, offset: u64, end: u64) -> Res<Vec<u8>> {
        self.need_chunks(ino, offset, end)?;
        let Content::Chunks(chunks) = &self.inode(ino)?.content else {
            unreachable!()
        };
        let mut out = Vec::with_capacity((end - offset) as usize);
        for (k, pos) in Self::chunks_in(chunks, offset, end) {
            let c = &chunks[k];
            let d = self.piece(c)?.ok_or(Fail::Errno(EIO))?;
            let a = offset.max(pos) - pos;
            let b = end.min(pos + c.len) - pos;
            d.append_to(a, b, &mut out)?;
        }
        Ok(out)
    }

    /// Make the chunks of `start..end` writable (private copies of those only).
    fn materialize_chunks(&mut self, ino: Ino, start: u64, end: u64) -> Res<()> {
        self.need_chunks(ino, start, end)?;
        let Content::Chunks(chunks) = &self.inode(ino)?.content else {
            unreachable!()
        };
        let mut copies = Vec::new();
        for (k, _) in Self::chunks_in(chunks, start, end) {
            if let Piece::Blob(_) = chunks[k].data {
                let d = self.piece(&chunks[k])?.ok_or(Fail::Errno(EIO))?;
                copies.push((k, d.to_vec()?));
            }
        }
        let Content::Chunks(chunks) = &mut self.inode_mut(ino)?.content else {
            unreachable!()
        };
        for (k, d) in copies {
            chunks[k].data = Piece::Mem(d);
        }
        Ok(())
    }

    /// `data` in chunks of `WRITE_CHUNK`, the last with room to grow to that size.
    fn into_chunks(data: &[u8]) -> Vec<Chunk> {
        data.chunks(WRITE_CHUNK)
            .map(|c| {
                let mut d = Vec::with_capacity(WRITE_CHUNK);
                d.extend_from_slice(c);
                Chunk {
                    len: c.len() as u64,
                    data: Piece::Mem(d),
                }
            })
            .collect()
    }

    /// A whole file (in memory, or in one blob) about to be `size` bytes: past `WRITE_CHUNK`, kept
    /// in chunks from now on.
    fn chunk_if_large(&mut self, ino: Ino, size: u64) -> Res<()> {
        if size <= WRITE_CHUNK as u64 {
            return Ok(());
        }
        let chunks = match &self.inode(ino)?.content {
            Content::Blob(_) => Self::into_chunks(&self.data(ino)?.to_vec()?),
            Content::Mem(d) => Self::into_chunks(d),
            _ => return Ok(()),
        };
        self.inode_mut(ino)?.content = Content::Chunks(chunks);
        Ok(())
    }

    /// Grow or shrink a chunked file to `size` bytes (zeros when growing): grown a `WRITE_CHUNK` at
    /// a time, the last in-memory chunk first up to that size.
    fn resize_chunks(chunks: &mut Vec<Chunk>, size: u64) {
        let mut pos = 0u64;
        let mut keep = 0;
        for c in chunks.iter_mut() {
            if pos >= size {
                break;
            }
            if pos + c.len > size {
                // The new end is inside this chunk: a blob keeps a prefix.
                c.len = size - pos;
                if let Piece::Mem(d) = &mut c.data {
                    d.truncate(c.len as usize);
                }
            }
            pos += c.len;
            keep += 1;
        }
        chunks.truncate(keep);
        let mut grow = size.saturating_sub(pos);
        if let Some(Chunk {
            len,
            data: Piece::Mem(d),
        }) = chunks.last_mut()
        {
            let n = (WRITE_CHUNK as u64).saturating_sub(*len).min(grow);
            if n > 0 {
                // Room for the whole chunk at once: appends then never move it
                d.reserve_exact(WRITE_CHUNK.saturating_sub(d.len()));
                *len += n;
                d.resize(*len as usize, 0);
                grow -= n;
            }
        }
        while grow > 0 {
            let n = grow.min(WRITE_CHUNK as u64);
            let mut d = Vec::with_capacity(WRITE_CHUNK);
            d.resize(n as usize, 0);
            chunks.push(Chunk {
                len: n,
                data: Piece::Mem(d),
            });
            grow -= n;
        }
    }

    fn write_chunks(&mut self, ino: Ino, offset: u64, bytes: &[u8]) -> Res<()> {
        let end = offset + bytes.len() as u64;
        let size = self.inode(ino)?.size;
        // Fetch what is overwritten before changing anything (the write is tried again).
        self.materialize_chunks(ino, offset, end.min(size))?;
        let i = self.inode_mut(ino)?;
        let Content::Chunks(chunks) = &mut i.content else {
            unreachable!()
        };
        if end > size {
            Self::resize_chunks(chunks, end);
            i.size = end;
        }
        for (k, pos) in Self::chunks_in(chunks, offset, end) {
            let c = &mut chunks[k];
            let Piece::Mem(d) = &mut c.data else {
                unreachable!("written chunks are in memory")
            };
            let a = offset.max(pos);
            let b = end.min(pos + c.len);
            d[(a - pos) as usize..(b - pos) as usize]
                .copy_from_slice(&bytes[(a - offset) as usize..(b - offset) as usize]);
        }
        Ok(())
    }

    pub fn read(&mut self, ino: Ino, offset: u64, count: usize) -> Res<Vec<u8>> {
        let size = self.inode(ino)?.size;
        if offset >= size {
            // Reading at or past the end needs no contents.
            self.inode(ino)?;
            return Ok(Vec::new());
        }
        if let Content::Chunks(_) = self.inode(ino)?.content {
            let end = offset.saturating_add(count as u64).min(size);
            return self.read_chunks(ino, offset, end);
        }
        let data = self.data(ino)?;
        let end = offset.saturating_add(count as u64).min(data.len());
        let start = offset.min(end);
        let mut out = Vec::with_capacity((end - start) as usize);
        data.append_to(start, end, &mut out)?;
        Ok(out)
    }

    /// A new version of the file's bytes, before a change of them (a write that waits for a blob
    /// and runs again changes nothing, and costs a version).
    fn bump(&mut self, ino: Ino) -> Res<()> {
        let g = self.next_gen();
        self.inode_mut(ino)?.data_gen = g;
        Ok(())
    }

    /// Make a file's contents writable (a private copy).
    fn materialize(&mut self, ino: Ino) -> Res<&mut Vec<u8>> {
        if let Content::Blob(_) = self.inode(ino)?.content {
            let data = self.data(ino)?.to_vec()?;
            self.inode_mut(ino)?.content = Content::Mem(data);
        }
        match &mut self.inode_mut(ino)?.content {
            Content::Mem(d) => Ok(d),
            Content::Dir { .. } => Err(EISDIR.into()),
            _ => Err(EINVAL.into()),
        }
    }

    /// What a file would hold in memory more than now (for the write budget) once `start..end` of
    /// it is made writable and it is `new_size` bytes long: what it grows by, and the fetched
    /// contents a write copies (the whole file, or the chunks it touches of a chunked one).
    fn costs(&self, ino: Ino, start: u64, end: u64, new_size: u64) -> Res<u64> {
        let i = self.inode(ino)?;
        Ok(match &i.content {
            Content::Blob(_) => new_size,
            Content::Chunks(chunks) => {
                let copied: u64 = Self::chunks_in(chunks, start, end.min(i.size))
                    .into_iter()
                    .filter(|&(k, _)| matches!(chunks[k].data, Piece::Blob(_)))
                    .map(|(k, _)| chunks[k].len)
                    .sum();
                new_size.saturating_sub(i.size) + copied
            },
            _ => new_size.saturating_sub(i.size),
        })
    }

    /// `f`, a change of `ino`'s contents, within the write budget: refused (ENOSPC) before it
    /// starts if it would go over, and what it changed counted once it is done.
    fn budgeted<T>(
        &mut self,
        ino: Ino,
        cost: impl FnOnce(&Self) -> Res<u64>,
        f: impl FnOnce(&mut Self) -> Res<T>,
    ) -> Res<T> {
        if self.budget.is_none() {
            return f(self);
        }
        let more = cost(self)?;
        self.reserve(more)?;
        let before = self.held_by_ino(ino);
        let r = f(self);
        let after = self.held_by_ino(ino);
        self.held_changed(before, after);
        r
    }

    /// `f`, with the write budget larger by `more` bytes meanwhile.
    pub(crate) fn write_past_budget<T>(&mut self, more: u64, f: impl FnOnce(&mut Self) -> T) -> T {
        let limit = self.budget.map(|b| b.limit);
        if let Some(b) = &mut self.budget {
            b.limit = b.limit.saturating_add(more);
        }
        let r = f(self);
        if let (Some(b), Some(limit)) = (&mut self.budget, limit) {
            b.limit = limit;
        }
        r
    }

    pub fn write(&mut self, ino: Ino, offset: u64, bytes: &[u8], now: u64) -> Res<usize> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(Fail::Errno(EFBIG))?;
        if end > MAX_FILE {
            return Err(EFBIG.into());
        }
        let size = self.inode(ino)?.size;
        // A file with an allowance of its own: a write that starts within it is taken whole (it
        // may go past by that one write, which 9p's message size bounds), one that starts at or
        // past it is dropped, answered as written. Never a short count nor an error: Linux's 9p
        // client (cache=loose) oopses on a write to such a file that fails, and a log past its
        // limit is one whose writer the host is about to stop anyway
        if let Some(&max) = self.allowances.get(&ino) {
            if offset >= max {
                return Ok(bytes.len());
            }
            return self.write_within(ino, offset, end, bytes, now);
        }
        let end = offset + bytes.len() as u64;
        self.budgeted(
            ino,
            |fs| fs.costs(ino, offset, end, size.max(end)),
            |fs| fs.write_within(ino, offset, end, bytes, now),
        )
    }

    fn write_within(&mut self, ino: Ino, offset: u64, end: u64, bytes: &[u8], now: u64) -> Res<usize> {
        let size = self.inode(ino)?.size;
        self.bump(ino)?;
        self.chunk_if_large(ino, size.max(end))?;
        if let Content::Chunks(_) = self.inode(ino)?.content {
            self.write_chunks(ino, offset, bytes)?;
            let i = self.inode_mut(ino)?;
            i.mtime = (now, 0);
            i.ctime = (now, 0);
            return Ok(bytes.len());
        }
        let d = self.materialize(ino)?;
        if d.len() < end as usize {
            d.resize(end as usize, 0);
        }
        d[offset as usize..end as usize].copy_from_slice(bytes);
        let len = d.len() as u64;
        let i = self.inode_mut(ino)?;
        i.size = len;
        i.mtime = (now, 0);
        i.ctime = (now, 0);
        Ok(bytes.len())
    }

    pub fn truncate(&mut self, ino: Ino, size: u64) -> Res<()> {
        if size > MAX_FILE {
            return Err(EFBIG.into());
        }
        if let Some(&max) = self.allowances.get(&ino) {
            if size > max {
                return Err(ENOSPC.into());
            }
            return self.truncate_within(ino, size);
        }
        self.budgeted(
            ino,
            // Nothing of a file's old contents is copied to make it shorter, but for a whole file
            // not yet written (copied, then cut)
            |fs| if size == 0 { Ok(0) } else { fs.costs(ino, 0, 0, size) },
            |fs| fs.truncate_within(ino, size),
        )
    }

    fn truncate_within(&mut self, ino: Ino, size: u64) -> Res<()> {
        self.bump(ino)?;
        if size == 0 {
            if let Content::Blob(_) | Content::Chunks(_) = self.inode(ino)?.content {
                self.inode_mut(ino)?.content = Content::Mem(Vec::new());
            }
        }
        if size > self.inode(ino)?.size {
            self.chunk_if_large(ino, size)?;
        }
        if let Content::Chunks(chunks) = &mut self.inode_mut(ino)?.content {
            Self::resize_chunks(chunks, size);
            self.inode_mut(ino)?.size = size;
            return Ok(());
        }
        let d = self.materialize(ino)?;
        d.resize(size as usize, 0);
        self.inode_mut(ino)?.size = size;
        Ok(())
    }

    pub fn readlink(&self, ino: Ino) -> Res<Vec<u8>> {
        match &self.inode(ino)?.content {
            Content::Symlink(t) => Ok(t.clone()),
            _ => Err(EINVAL.into()),
        }
    }

    // ------------------------------------------------------------ blobs

    pub fn has_blob(&self, name: &str) -> bool {
        self.blobs.contains_key(name) || self.spilled.contains_key(name)
    }

    /// The host delivered a blob (zstd-compressed, or raw). A zstd blob is decompressed once, into the spill
    /// file if the host has one, a piece at a time.
    pub fn provide_blob(&mut self, name: &str, data: Vec<u8>) -> Result<(), String> {
        let raw = if crate::zstd::is_zstd(&data) {
            if self.has_blob(name) {
                self.failed.remove(name);
                return Ok(());
            }
            match self.spill.keep_zstd(&data) {
                Spilled::Held(e) => {
                    self.failed.remove(name);
                    self.spilled.insert(name.to_string(), e);
                    return Ok(());
                },
                Spilled::Corrupt => return Err(format!("{name}: corrupt zstd data")),
                Spilled::Memory => {},
            }
            crate::zstd::decompress(&data).ok_or_else(|| format!("{name}: corrupt zstd data"))?
        } else {
            data
        };
        self.provide_raw(name, raw)
    }

    /// The host delivered a blob that is already decompressed: kept as it is, whatever its first bytes are.
    pub fn provide_raw(&mut self, name: &str, raw: Vec<u8>) -> Result<(), String> {
        self.failed.remove(name);
        if self.has_blob(name) {
            return Ok(());
        }
        if let Some(e) = self.spill.keep(&raw) {
            self.spilled.insert(name.to_string(), e);
            return Ok(());
        }
        self.cached += raw.len();
        self.blobs.insert(name.to_string(), Arc::new(raw));
        self.order.push_back(name.to_string());
        self.evict();
        Ok(())
    }

    /// The most decompressed file content to keep; older content goes first, and the newest
    /// always stays (a read is waiting for it).
    pub fn set_cache_limit(&mut self, bytes: usize) {
        self.max_cached = bytes;
        self.evict();
    }

    /// See `set_cache_limit`.
    pub fn cache_limit(&self) -> usize {
        self.max_cached
    }

    /// What the file system holds in host memory (see `Stats`).
    pub fn stats(&self) -> Stats {
        let mut s = Stats {
            cache_limit: self.max_cached,
            cached_bytes: self.cached,
            cached_blobs: self.blobs.len(),
            spilled_blobs: self.spilled.len(),
            spilled_bytes: self.spilled.values().map(|e| e.len).sum(),
            ..Stats::default()
        };
        let mut mem = |d: &Vec<u8>| {
            s.written_buffers += 1;
            s.written_bytes += d.len();
            s.written_capacity += d.capacity();
        };
        for i in self.inodes.iter().flatten() {
            match &i.content {
                Content::Mem(d) => mem(d),
                Content::Chunks(chunks) => {
                    for c in chunks {
                        if let Piece::Mem(d) = &c.data {
                            mem(d);
                        }
                    }
                },
                _ => {},
            }
            s.inodes += 1;
        }
        s
    }

    fn evict(&mut self) {
        // Pinned chunks stay, at the front, until the read waiting on them completes.
        let mut kept = Vec::new();
        while self.cached > self.max_cached && self.order.len() > 1 {
            let old = self.order.pop_front().unwrap();
            if self.pinned.contains(&old) {
                kept.push(old);
            } else if let Some(b) = self.blobs.remove(&old) {
                self.cached -= b.len();
            }
        }
        while let Some(n) = kept.pop() {
            self.order.push_front(n);
        }
    }

    pub fn blob_failed(&mut self, name: &str) {
        self.failed.insert(name.to_string());
    }

    /// Ask for a failed blob again on the next read, instead of failing every read from now on: a fetch
    /// that failed once (a dropped connection, a throttled request) can work the next time.
    pub fn forget_failure(&mut self, name: &str) {
        self.failed.remove(name);
    }

    /// Drop every fetched blob (they are fetched again when needed).
    pub fn forget_blobs(&mut self) {
        self.spilled.clear();
        self.spill.clear();
        self.blobs.clear();
        self.order.clear();
        self.cached = 0;
        self.pinned.clear();
    }

    /// The blob a file's contents are in, if they are still unmodified.
    pub fn blob_of(&self, ino: Ino) -> Option<&str> {
        match &self.get(ino)?.content {
            Content::Blob(n) => Some(n),
            _ => None,
        }
    }

    /// Whole contents of a file, or the blobs it waits on.
    pub fn read_all(&mut self, ino: Ino) -> Res<Vec<u8>> {
        if let Content::Chunks(_) = self.inode(ino)?.content {
            let size = self.inode(ino)?.size;
            return self.read_chunks(ino, 0, size);
        }
        self.data(ino)?.to_vec()
    }

    /// `dst.len()` bytes of a file from `offset`, copied straight into `dst` (as `read`, without a buffer of
    /// their own), or the blobs they wait on. The file must have that many bytes.
    pub fn read_into(&mut self, ino: Ino, offset: u64, dst: &mut [u8]) -> Res<()> {
        let len = dst.len() as u64;
        self.read_with(ino, offset, len, |at, d| {
            dst[at..at + d.len()].copy_from_slice(d)
        })
    }

    /// `len` bytes of a file from `offset`, given to `sink` as they lie (the position of each piece in the range,
    /// and the piece), or the blobs they wait on: as `read_into`, for a destination that is not a slice (RAM).
    /// The file must have that many bytes.
    pub fn read_with(
        &mut self,
        ino: Ino,
        offset: u64,
        len: u64,
        mut sink: impl FnMut(usize, &[u8]),
    ) -> Res<()> {
        let end = offset.saturating_add(len);
        if end > self.inode(ino)?.size {
            return Err(EINVAL.into());
        }
        if let Content::Chunks(_) = self.inode(ino)?.content {
            self.need_chunks(ino, offset, end)?;
            let Content::Chunks(chunks) = &self.inode(ino)?.content else {
                unreachable!()
            };
            for (k, pos) in Self::chunks_in(chunks, offset, end) {
                let c = &chunks[k];
                let d = self.piece(c)?.ok_or(Fail::Errno(EIO))?;
                let a = offset.max(pos) - pos;
                let b = end.min(pos + c.len) - pos;
                let at = (pos + a - offset) as usize;
                d.each(a, b, |i, s| sink(at + i, s))?;
            }
            return Ok(());
        }
        let data = self.data(ino)?;
        if end > data.len() {
            return Err(EIO.into());
        }
        data.each(offset, end, |i, s| sink(i, s))
    }

    /// Forget the blobs in memory of the part of a file that ends at or before `end` (they are fetched again if
    /// it is read again). A host that has copied that part elsewhere does not keep it in the heap, which a wasm
    /// module never gives back. A blob in the spill file is not in the heap, and forgetting it would only write
    /// it to the file again.
    pub fn forget_file_before(&mut self, ino: Ino, end: u64) {
        let mut names = Vec::new();
        if let Some(i) = self.get(ino) {
            match &i.content {
                Content::Blob(n) if i.size <= end => names.push(n.clone()),
                Content::Chunks(chunks) => {
                    let mut pos = 0;
                    for c in chunks {
                        pos += c.len;
                        if pos > end {
                            break;
                        }
                        if let Piece::Blob(n) = &c.data {
                            names.push(n.clone());
                        }
                    }
                },
                _ => {},
            }
        }
        for n in names {
            if let Some(b) = self.blobs.remove(&n) {
                self.cached -= b.len();
                self.order.retain(|o| *o != n);
            }
            self.pinned.remove(&n);
        }
    }

    pub fn statfs(&self) -> (u64, u64) {
        let used: u64 = self.inodes.iter().flatten().map(|i| i.size).sum();
        let files = self.inodes.iter().flatten().count() as u64;
        (used, files)
    }

    /// What statfs answers, in 4 KiB blocks and inodes: (blocks, free blocks, inodes, free
    /// inodes). Without a write budget, room to spare (at least 8 GiB, twice what is used); with
    /// one, what is left of it.
    pub fn space(&self) -> (u64, u64, u64, u64) {
        let (used, files) = self.statfs();
        match self.budget {
            Some(b) => {
                let free = b.left() / 4096;
                let ffree = b.left() / (INODE_COST + ENTRY_COST);
                (used / 4096 + free, free, files + ffree, ffree)
            },
            None => {
                let blocks: u64 = (used / 4096).max(1 << 20) * 2;
                (blocks, blocks - used / 4096, files + (1 << 20), 1 << 20)
            },
        }
    }

    /// Free inodes that are neither named nor referenced (after a restore).
    pub fn collect(&mut self) {
        let ids: Vec<Ino> = (0..self.inodes.len() as Ino).collect();
        for ino in ids {
            self.maybe_free(ino);
        }
    }

    // ------------------------------------------------------------ snapshot

    /// An upper bound of the bytes `save` writes to `w`, to size its buffer once: a buffer that grows
    /// by doubling leaves the smaller ones behind in the heap. The contents `w` leaves out (W::contents)
    /// don't count.
    pub fn save_size_hint(&self, w: &W) -> usize {
        let held = |d: &Vec<u8>| if w.leaves(d.len()) { 0 } else { d.len() };
        let mut n = 8 + self.inodes.len();
        for i in self.inodes.iter().flatten() {
            n += 96 + match &i.content {
                Content::Dir { entries, .. } => {
                    entries.keys().map(|k| k.len() + 16).sum::<usize>()
                },
                Content::Symlink(t) => t.len(),
                Content::Blob(name) => name.len(),
                Content::Mem(d) => held(d),
                Content::Special => 0,
                Content::Chunks(chunks) => chunks
                    .iter()
                    .map(|c| {
                        17 + match &c.data {
                            Piece::Blob(name) => name.len(),
                            Piece::Mem(d) => held(d),
                        }
                    })
                    .sum::<usize>(),
            };
        }
        n
    }

    /// The contents of a file the guest wrote, or of chunk `chunk` of it, as `save` writes them
    /// (W::contents): what a snapshot's writer left out, given out from here.
    pub fn saved_contents(&self, ino: Ino, chunk: Option<usize>) -> Option<&[u8]> {
        match (&self.get(ino)?.content, chunk) {
            (Content::Mem(d), None) => Some(d),
            (Content::Chunks(chunks), Some(k)) => match &chunks.get(k)?.data {
                Piece::Mem(d) => Some(d),
                Piece::Blob(_) => None,
            },
            _ => None,
        }
    }

    pub fn save(&self, w: &mut W) {
        w.u64(self.inodes.len() as u64);
        for (ino, slot) in self.inodes.iter().enumerate() {
            let ino = ino as Ino;
            let Some(i) = slot else {
                w.u8(0);
                continue;
            };
            w.u8(1);
            w.u32(i.mode);
            w.u32(i.uid);
            w.u32(i.gid);
            w.u32(i.nlink);
            w.u64(i.size);
            w.u64(i.rdev);
            for t in [i.atime, i.mtime, i.ctime] {
                w.u64(t.0);
                w.u32(t.1);
            }
            match &i.content {
                Content::Dir { entries, parent } => {
                    w.u8(0);
                    w.u64(*parent);
                    w.u64(entries.len() as u64);
                    for (k, v) in entries {
                        w.bytes(k);
                        w.u64(*v);
                    }
                },
                Content::Symlink(t) => {
                    w.u8(1);
                    w.bytes(t);
                },
                Content::Blob(n) => {
                    w.u8(2);
                    w.str(n);
                },
                Content::Mem(d) => {
                    w.u8(3);
                    w.contents(ino, None, d);
                },
                Content::Special => w.u8(4),
                Content::Chunks(chunks) => {
                    // Only written chunks carry their bytes.
                    w.u8(5);
                    w.u64(chunks.len() as u64);
                    for (k, c) in chunks.iter().enumerate() {
                        w.u64(c.len);
                        match &c.data {
                            Piece::Blob(n) => {
                                w.u8(0);
                                w.str(n);
                            },
                            Piece::Mem(d) => {
                                w.u8(1);
                                w.contents(ino, Some(k), d);
                            },
                        }
                    }
                },
            }
        }
    }

    pub fn load(r: &mut R) -> Option<Fs> {
        let n = r.u64()? as usize;
        let mut fs = Fs::empty();
        fs.inodes.clear();
        for ino in 0..n {
            if r.u8()? == 0 {
                fs.inodes.push(None);
                if ino > 0 {
                    fs.free.push(ino as Ino);
                }
                continue;
            }
            let mode = r.u32()?;
            let uid = r.u32()?;
            let gid = r.u32()?;
            let nlink = r.u32()?;
            let size = r.u64()?;
            let rdev = r.u64()?;
            let mut times = [(0u64, 0u32); 3];
            for t in &mut times {
                *t = (r.u64()?, r.u32()?);
            }
            let content = match r.u8()? {
                0 => {
                    let parent = r.u64()?;
                    let count = r.u64()?;
                    let mut entries = BTreeMap::new();
                    for _ in 0..count {
                        let k = r.bytes()?.to_vec();
                        entries.insert(k, r.u64()?);
                    }
                    Content::Dir { entries, parent }
                },
                1 => Content::Symlink(r.bytes()?.to_vec()),
                2 => Content::Blob(blob_name(r.str()?)?),
                3 => Content::Mem(r.bytes()?.to_vec()),
                5 => {
                    let mut chunks = Vec::new();
                    for _ in 0..r.u64()? {
                        let len = r.u64()?;
                        let data = match r.u8()? {
                            0 => Piece::Blob(blob_name(r.str()?)?),
                            1 => Piece::Mem(r.bytes()?.to_vec()),
                            _ => return None,
                        };
                        if matches!(&data, Piece::Mem(d) if d.len() as u64 != len) {
                            return None;
                        }
                        chunks.push(Chunk { len, data });
                    }
                    Content::Chunks(chunks)
                },
                _ => Content::Special,
            };
            let data_gen = fs.next_gen();
            fs.inodes.push(Some(Inode {
                mode,
                uid,
                gid,
                nlink,
                size,
                rdev,
                atime: times[0],
                mtime: times[1],
                ctime: times[2],
                content,
                refs: 0,
                data_gen,
            }));
        }
        fs.get(ROOT)?;
        Some(fs)
    }
}

#[cfg(all(test, unix))]
mod spill_tests;

/// A blob name from a saved state, if it is one: a file name (a hash and an extension), as the
/// filesystem's tree makes them. Hosts fetch blobs by name, from a directory or relative to a
/// URL, so a saved state from elsewhere naming `../x` or `https:host` is refused.
fn blob_name(name: String) -> Option<String> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b));
    ok.then_some(name)
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    fn dir(fs: &mut Fs, at: Ino, name: &str) -> Ino {
        fs.create(at, name.as_bytes(), S_IFDIR | 0o755, 0, 0, 0).unwrap()
    }

    #[test]
    fn dot_and_dot_dot_cannot_be_renamed() {
        let mut fs = Fs::empty();
        let a = dir(&mut fs, ROOT, "a");
        let b = dir(&mut fs, a, "b");
        let c = dir(&mut fs, ROOT, "c");
        for old in [b"..".as_slice(), b".", b""] {
            assert_eq!(fs.rename(b, old, c, b"x", 0), Err(Fail::Errno(EINVAL)), "{old:?}");
        }
        assert!(fs.lookup(c, b"x").is_err());
        assert_eq!((fs.get(a).unwrap().nlink, fs.get(b).unwrap().nlink), (3, 2));
    }

    #[test]
    fn a_deep_directory_cannot_be_moved_under_itself() {
        let mut fs = Fs::empty();
        let top = dir(&mut fs, ROOT, "top");
        let mut at = top;
        for _ in 0..5000 {
            at = dir(&mut fs, at, "d");
        }
        assert_eq!(fs.rename(ROOT, b"top", at, b"loop", 0), Err(Fail::Errno(EINVAL)));
        assert_eq!(fs.lookup(ROOT, b"top"), Ok(top));
        // An unrelated directory still moves down there
        dir(&mut fs, ROOT, "other");
        fs.rename(ROOT, b"other", at, b"other", 0).unwrap();
    }
}

#[cfg(test)]
mod cache_tests;

#[cfg(test)]
mod chunk_tests;

#[cfg(test)]
mod budget_tests;
