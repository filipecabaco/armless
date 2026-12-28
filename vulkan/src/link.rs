//! The connection to the host's GPU.

use std::collections::HashMap;
use std::io::{self, BufWriter, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use armless_gpu::wire::{read_frame, usage, write_frame, Enc, Op, MAX_FRAME, VERSION};

/// The most bytes in one write or read; larger ones go in pieces.
const PIECE: usize = MAX_FRAME / 4;
/// The buffer push constants are passed in, a block for each dispatch, round and round.
pub const PUSH_BYTES: u64 = 1 << 20;

pub fn bad(why: &str) -> io::Error {
    io::Error::other(why.to_string())
}

/// The GPU as the host describes it.
#[derive(Clone)]
pub struct Info {
    pub name: String,
    pub backend: String,
    pub limits: HashMap<String, u64>,
}

pub struct Link {
    r: TcpStream,
    w: BufWriter<TcpStream>,
    next: u32,
    /// The push constants' buffer, and where the next block goes in it
    pub push: u32,
    pub push_at: u64,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> &[u8] {
        let (a, b) = self.0.split_at(n.min(self.0.len()));
        self.0 = b;
        a
    }
    fn u32(&mut self) -> u32 {
        self.take(4).try_into().map(u32::from_le_bytes).unwrap_or(0)
    }
    fn u64(&mut self) -> u64 {
        self.take(8).try_into().map(u64::from_le_bytes).unwrap_or(0)
    }
    fn str(&mut self) -> String {
        let n = self.u32() as usize;
        String::from_utf8_lossy(self.take(n)).into_owned()
    }
}

impl Link {
    /// Connects to `ARMLESS_GPU`, or gpu.internal:7070. A host lets a guest have only so many
    /// connections, and lets go of a closed one a little later, so one it turns away is tried
    /// again for a second or so. `known` is whether there is a host for sure: with none, a
    /// connection is refused too.
    pub fn open(known: bool) -> io::Result<(Link, Info)> {
        let mut wait = Duration::from_millis(10);
        loop {
            use io::ErrorKind as K;
            match Self::open_once() {
                Err(e)
                    if wait < Duration::from_secs(1)
                        && (matches!(
                            e.kind(),
                            K::ConnectionReset | K::BrokenPipe | K::UnexpectedEof
                        ) || (known && e.kind() == K::ConnectionRefused)) => {},
                done => return done,
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
    }

    fn open_once() -> io::Result<(Link, Info)> {
        let to = std::env::var("ARMLESS_GPU").unwrap_or_else(|_| "gpu.internal:7070".into());
        let s = TcpStream::connect(to)?;
        s.set_nodelay(true)?;
        let mut l = Link {
            r: s.try_clone()?,
            w: BufWriter::with_capacity(1 << 16, s),
            next: 1,
            push: 0,
            push_at: 0,
        };
        l.send(Enc::op(Op::Hello).u32(VERSION))?;
        let hello = l.reply()?;
        let mut d = Reader(&hello);
        d.u32();
        let (name, backend) = (d.str(), d.str());
        let mut limits = HashMap::from([
            ("maxBufferSize".to_string(), d.u64()),
            ("maxStorageBufferBindingSize".to_string(), d.u64()),
        ]);
        // Workgroups a dimension, features, subgroup sizes; vendor, architecture, device, description
        for _ in 0..4 {
            d.u32();
        }
        for _ in 0..4 {
            d.str();
        }
        for _ in 0..d.u32() {
            let k = d.str();
            limits.insert(k, d.u64());
        }
        l.push = l.create(PUSH_BYTES, usage::STORAGE | usage::COPY_DST)?;
        Ok((
            l,
            Info {
                name,
                backend,
                limits,
            },
        ))
    }

    pub fn id(&mut self) -> u32 {
        self.next += 1;
        self.next - 1
    }

    pub fn send(&mut self, e: Enc) -> io::Result<()> {
        write_frame(&mut self.w, &e.0)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }

    fn reply(&mut self) -> io::Result<Vec<u8>> {
        self.w.flush()?;
        let mut b = read_frame(&mut self.r)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "the GPU's host went away")
        })?;
        match b.first() {
            Some(0) => {
                b.remove(0);
                Ok(b)
            },
            _ => Err(bad(&String::from_utf8_lossy(&b[1.min(b.len())..]))),
        }
    }

    /// Waits until everything sent has run.
    pub fn finish(&mut self) -> io::Result<()> {
        self.send(Enc::op(Op::Finish))?;
        self.reply().map(|_| ())
    }

    pub fn create(&mut self, size: u64, usage: u32) -> io::Result<u32> {
        let id = self.id();
        self.send(
            Enc::op(Op::CreateBuffer)
                .u32(id)
                .u64(size.next_multiple_of(4))
                .u32(usage),
        )?;
        Ok(id)
    }

    pub fn destroy(&mut self, id: u32) -> io::Result<()> {
        self.send(Enc::op(Op::Destroy).u32(id))
    }

    pub fn copy(&mut self, from: (u32, u64), to: (u32, u64), n: u64) -> io::Result<()> {
        self.send(
            Enc::op(Op::CopyBuffer)
                .u32(from.0)
                .u64(from.1)
                .u32(to.0)
                .u64(to.1)
                .u64(n),
        )
    }

    pub fn write(&mut self, id: u32, at: u64, data: &[u8]) -> io::Result<()> {
        for (i, piece) in data.chunks(PIECE).enumerate() {
            let mut e = Enc::op(Op::WriteBuffer)
                .u32(id)
                .u64(at + (i * PIECE) as u64);
            e.0.extend_from_slice(piece);
            self.send(e)?;
        }
        Ok(())
    }

    /// Reads straight into `out`: what comes back can be large, and each copy of it costs.
    pub fn read(&mut self, id: u32, at: u64, out: &mut [u8]) -> io::Result<()> {
        for (i, piece) in out.chunks_mut(PIECE).enumerate() {
            let from = at + (i * PIECE) as u64;
            self.send(
                Enc::op(Op::ReadBuffer)
                    .u32(id)
                    .u64(from)
                    .u64(piece.len() as u64),
            )?;
            self.w.flush()?;
            // The frame's length, then a status byte
            let mut head = [0; 5];
            self.r.read_exact(&mut head)?;
            let n = (u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize)
                .saturating_sub(1);
            if head[4] != 0 || n != piece.len() {
                let mut why = vec![0; n.min(MAX_FRAME)];
                self.r.read_exact(&mut why)?;
                return Err(bad(&if head[4] != 0 {
                    String::from_utf8_lossy(&why).into_owned()
                } else {
                    "a short read".into()
                }));
            }
            self.r.read_exact(piece)?;
        }
        Ok(())
    }
}
