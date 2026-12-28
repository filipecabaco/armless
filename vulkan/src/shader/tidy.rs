//! What a module may say in ways naga does not read, or that say nothing of what it does.

use std::collections::{HashMap, HashSet};

use super::spec::name;

/// SPIR-V's number for compute shaders.
const COMPUTE: u32 = 5;

/// The instructions of a module, whole ones only.
pub fn instructions(m: &[u32]) -> Vec<&[u32]> {
    let mut all = vec![];
    let mut rest = m.get(5..).unwrap_or_default();
    while let Some(first) = rest.first() {
        let n = (first >> 16) as usize;
        if n == 0 || n > rest.len() {
            break;
        }
        all.push(&rest[..n]);
        rest = &rest[n..];
    }
    all
}

pub fn tidy(m: &[u32]) -> Vec<u32> {
    let all = instructions(m);
    // Sets of instructions that are only for tools to read
    let notes: HashSet<u32> = all
        .iter()
        .filter(|w| w[0] & 0xffff == 11 && name(&w[2..]).starts_with("NonSemantic."))
        .map(|w| w[1])
        .collect();
    let grouped = |group: u32| {
        let of = all
            .iter()
            .filter(move |w| w[0] & 0xffff == 71 && w[1] == group);
        of.map(|w| &w[2..])
    };
    let groups: HashSet<u32> = all
        .iter()
        .filter(|w| w[0] & 0xffff == 73)
        .map(|w| w[1])
        .collect();
    let mut out = m[..5].to_vec();
    // Where values that may be anything go, once in a function: before the first one
    let mut functions = None;
    // What the function here gives, and the type that is nothing
    let mut gives = 0;
    let nothing: HashSet<u32> = all
        .iter()
        .filter(|w| w[0] & 0xffff == 19)
        .map(|w| w[1])
        .collect();
    // Entry points of other kinds than compute may even have the name of one
    let others: HashSet<u32> = all
        .iter()
        .filter(|w| w[0] & 0xffff == 15 && w[1] != COMPUTE)
        .map(|w| w[2])
        .collect();
    let same = |w: &&[u32]| w[0] & 0xffff == 250 && w[2] == w[3];
    for (k, w) in all.iter().enumerate() {
        let code = w[0] & 0xffff;
        if code == 54 {
            gives = w[1];
            functions.get_or_insert(out.len());
        }
        match code {
            // Nothing, names (which may not even be text), sources and lines. naga refuses
            // extensions by name; what of them it cannot read it says all the same
            0 | 2..=8 | 10 | 317 | 330 | 332 | 5632 | 5633 => {},
            15 if w[1] != COMPUTE => {},
            16 | 331 if others.contains(&w[1]) => {},
            11 if notes.contains(&w[1]) => {},
            12 if notes.contains(&w[3]) => {},
            // Decorations given to many at once
            71 if groups.contains(&w[1]) => {},
            73 => {},
            74 => {
                for to in &w[2..] {
                    for d in grouped(w[1]) {
                        out.extend([(d.len() as u32 + 2) << 16 | 71, *to]);
                        out.extend(d);
                    }
                }
            },
            75 => {
                for to in w[2..].as_chunks::<2>().0 {
                    for d in grouped(w[1]) {
                        out.extend([(d.len() as u32 + 3) << 16 | 72, to[0], to[1]]);
                        out.extend(d);
                    }
                }
            },
            // A value that may be anything is 0: naga loses count of those made inside a function
            1 => {
                let null = [3 << 16 | 46, w[1], w[2]];
                match &mut functions {
                    Some(at) => {
                        out.splice(*at..*at, null);
                        *at += 3;
                    },
                    None => out.extend(null),
                }
            },
            // Loads, stores and copies may say how aligned they are
            61 => out.extend([4 << 16 | 61, w[1], w[2], w[3]]),
            62 | 63 => out.extend([3 << 16 | code, w[1], w[2]]),
            // A choice between a block and itself
            247 if all.get(k + 1).is_some_and(same) => {},
            250 if w[2] == w[3] => out.extend([2 << 16 | 249, w[2]]),
            // An end no invocation gets to: WGSL has a function that gives something say what, even so
            255 if gives != 0 && !nothing.contains(&gives) => {
                let null = [3 << 16 | 46, gives, out[3]];
                out.extend([2 << 16 | 254, out[3]]);
                out[3] += 1;
                if let Some(at) = &mut functions {
                    out.splice(*at..*at, null);
                    *at += 3;
                }
            },
            _ => out.extend_from_slice(w),
        }
    }
    reached(&out)
}

/// A module without the blocks no invocation gets to, which naga may run after the one before.
fn reached(m: &[u32]) -> Vec<u32> {
    let all = instructions(m);
    // Where each block may go on, with what its merge instruction names
    let mut next: HashMap<u32, Vec<u32>> = HashMap::new();
    let (mut block, mut first, mut to_see) = (0, false, vec![]);
    for w in &all {
        match w[0] & 0xffff {
            54 => first = true,
            248 => {
                block = w[1];
                if std::mem::take(&mut first) {
                    to_see.push(block);
                }
            },
            246 => next.entry(block).or_default().extend(&w[1..3]),
            247 | 249 => next.entry(block).or_default().push(w[1]),
            250 => next.entry(block).or_default().extend(&w[2..4]),
            // Its numbers may be taken for blocks too, which then only stay
            251 => next.entry(block).or_default().extend(&w[2..]),
            _ => {},
        }
    }
    let mut seen = HashSet::new();
    while let Some(b) = to_see.pop() {
        if seen.insert(b) {
            to_see.extend(next.get(&b).into_iter().flatten());
        }
    }
    let mut out = m[..5].to_vec();
    let mut kept = true;
    for w in all {
        match w[0] & 0xffff {
            248 => kept = seen.contains(&w[1]),
            56 => kept = true,
            _ => {},
        }
        if !kept {
            continue;
        }
        if w[0] & 0xffff == 245 {
            let from = w[3..].as_chunks::<2>().0.iter();
            let from: Vec<u32> = from
                .filter(|p| seen.contains(&p[1]))
                .flatten()
                .copied()
                .collect();
            out.extend([(from.len() as u32 + 3) << 16 | 245, w[1], w[2]]);
            out.extend(from);
        } else {
            out.extend_from_slice(w);
        }
    }
    out
}
