//! Extenders: files that tell a machine about a program it may run (a kernel, a libc, a language's
//! runtime), learned from earlier runs of it. So far that is the code worth
//! compiling together.
//!
//! An extender knows code by what a page holds, never by where it is, unlike a JIT profile
//! (`jit::profile`), which is of one snapshot. So it serves every machine that runs the same
//! build of the program, any number of them go together, and one of another build does nothing.
//! It is data and only a hint: what is compiled is translated from the guest's memory as ever, so
//! a wrong extender costs time and never changes what the guest computes.
//!
//! The file is `MAGIC`, then sections: a kind and a length (u32 each, little-endian) and that many
//! bytes. A reader skips the kinds it doesn't know.

use crate::jit::profile;
use std::collections::BTreeMap;

const MAGIC: &[u8; 8] = b"ARMEXT01";
/// The extender's name, UTF-8.
const NAME: u32 = 1;
/// Code pages: `jit::profile::hash` of the page (u64), how many entry points (u16), and each one's
/// offset in the page (u16).
const CODE: u32 = 2;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extender {
    pub name: String,
    /// The entry points worth compiling (offsets, in order) of each page, by the hash of what it holds.
    pub code: BTreeMap<u64, Vec<u16>>,
}

impl Extender {
    /// What a run compiled (`Runner::jit_profile`, `Cpu::jit_profile`), wherever it was.
    pub fn from_profile(name: &str, pages: &[profile::Page]) -> Extender {
        let mut e = Extender {
            name: name.to_string(),
            ..Extender::default()
        };
        for p in pages {
            e.add(p.hash, &p.entries);
        }
        e
    }

    /// Learn what `other` knows too.
    pub fn merge(&mut self, other: &Extender) {
        for (&hash, entries) in &other.code {
            self.add(hash, entries);
        }
    }

    fn add(&mut self, hash: u64, entries: &[u16]) {
        let e = self.code.entry(hash).or_default();
        e.extend_from_slice(entries);
        e.sort_unstable();
        e.dedup();
    }

    pub fn write(&self) -> Vec<u8> {
        let mut code = Vec::new();
        for (hash, entries) in &self.code {
            code.extend_from_slice(&hash.to_le_bytes());
            code.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            for e in entries {
                code.extend_from_slice(&e.to_le_bytes());
            }
        }
        let mut out = Vec::from(MAGIC.as_slice());
        for (kind, bytes) in [(NAME, self.name.as_bytes()), (CODE, &code)] {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        out
    }

    pub fn read(data: &[u8]) -> Result<Extender, String> {
        let mut r = Reader(
            data.strip_prefix(MAGIC.as_slice())
                .ok_or("not an extender")?,
        );
        let mut e = Extender::default();
        while !r.0.is_empty() {
            let kind = u32::from_le_bytes(r.array()?);
            let len = u32::from_le_bytes(r.array()?) as usize;
            let mut section = Reader(r.take(len)?);
            match kind {
                NAME => {
                    e.name = String::from_utf8(section.0.to_vec())
                        .map_err(|_| "extender: its name is not UTF-8")?
                },
                CODE => {
                    while !section.0.is_empty() {
                        let hash = u64::from_le_bytes(section.array()?);
                        let n = u16::from_le_bytes(section.array()?) as usize;
                        let mut entries = Vec::new();
                        for _ in 0..n {
                            let off = u16::from_le_bytes(section.array()?);
                            if off >= 0x1000 || off % 4 != 0 {
                                return Err(format!(
                                    "extender: {off:#x} is not an instruction's offset in a page"
                                ));
                            }
                            entries.push(off);
                        }
                        e.add(hash, &entries);
                    }
                },
                _ => {},
            }
        }
        Ok(e)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let (a, b) = self.0.split_at_checked(n).ok_or("extender: truncated")?;
        self.0 = b;
        Ok(a)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("N bytes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn python() -> Extender {
        let page = |key, hash, entries: &[u16]| profile::Page {
            key,
            hash,
            runs: 1,
            entries: entries.to_vec(),
        };
        // The same code at two addresses is one page
        Extender::from_profile(
            "python",
            &[page(0x4000, 7, &[8, 0]), page(0x8000, 9, &[4]), page(0xc000, 7, &[8, 12])],
        )
    }

    #[test]
    fn it_reads_back_what_it_wrote_and_merges_by_content() {
        let mut e = python();
        assert_eq!(e.code, BTreeMap::from([(7, vec![0, 8, 12]), (9, vec![4])]));
        assert_eq!(Extender::read(&e.write()).unwrap(), e);
        e.merge(&Extender {
            name: "musl".into(),
            code: BTreeMap::from([(9, vec![0, 4]), (11, vec![16])]),
        });
        assert_eq!(e.name, "python");
        assert_eq!(
            e.code,
            BTreeMap::from([(7, vec![0, 8, 12]), (9, vec![0, 4]), (11, vec![16])])
        );
    }

    #[test]
    fn a_section_of_a_later_version_is_skipped() {
        let mut data = python().write();
        data.extend_from_slice(&99u32.to_le_bytes());
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(b"new");
        assert_eq!(Extender::read(&data).unwrap(), python());
    }

    #[test]
    fn a_damaged_one_is_an_error() {
        let whole = python().write();
        assert!(Extender::read(b"ARMJITP2").is_err());
        // Cut anywhere but between two sections
        let between = [MAGIC.len(), MAGIC.len() + 8 + "python".len()];
        for n in (0..whole.len()).filter(|n| !between.contains(n)) {
            assert!(Extender::read(&whole[..n]).is_err(), "cut at {n}");
        }
        // Offsets no instruction is at
        for off in [2u16, 0x1000, 0xfffc] {
            let mut bad = Extender::default();
            bad.code.insert(1, vec![off]);
            assert!(Extender::read(&bad.write()).is_err(), "{off:#x}");
        }
    }
}
