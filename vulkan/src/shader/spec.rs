//! What a driver does to a module as a pipeline is made: its specialization constants become plain
//! ones (computed ones folded), and hints WebGPU has no word for are dropped.

use std::collections::HashMap;

use super::tidy::instructions;

pub fn specialize(m: &[u32], given: &HashMap<u32, u32>) -> Result<Vec<u32>, String> {
    let ins = |m: &[u32]| {
        let mut v = vec![];
        let mut i = 5;
        while i < m.len() {
            let l = (m[i] >> 16) as usize;
            if l == 0 {
                break;
            }
            v.push(i..i + l);
            i += l;
        }
        v
    };
    let all = ins(m);
    let (mut spec, mut wg, mut val, mut comp, mut boolt) = (
        HashMap::new(),
        None,
        HashMap::<u32, u32>::new(),
        HashMap::<u32, Vec<u32>>::new(),
        None,
    );
    // Integer types: width, signed
    let mut int = HashMap::new();
    // Vectors: of what, and how many
    let mut vectors = HashMap::new();
    let mut bound = m[3];
    for r in &all {
        let w = &m[r.clone()];
        match w[0] & 0xffff {
            71 if w[2] == 1 => {
                spec.insert(w[1], w[3]);
            },
            71 if w[2] == 11 && w[3] == 25 => wg = Some(w[1]),
            20 => boolt = Some(w[1]),
            21 => {
                int.insert(w[1], (w[2], w[3]));
            },
            23 => {
                vectors.insert(w[1], (w[2], w[3]));
            },
            _ => {},
        }
    }
    // A narrow number is held with its sign or zeros in the rest of the word
    let narrow = |ty: u32, v: u32| match int.get(&ty) {
        Some((width, 0)) if *width < 32 => v & ((1 << width) - 1),
        Some((width, _)) if *width < 32 => ((v << (32 - width)) as i32 >> (32 - width)) as u32,
        _ => v,
    };
    let mut out = m[..5].to_vec();
    let mut size = None;
    let mut body = vec![];
    // The entry points, and where their list ends
    let (mut entries, mut listed) = (vec![], 0);
    let push = all
        .iter()
        .map(|r| &m[r.clone()])
        .find(|w| w[0] & 0xffff == 59 && w[3] == 9)
        .map(|w| w[2]);
    let mut decorated = push.is_none();
    for r in &all {
        let w = &m[r.clone()];
        let op = w[0] & 0xffff;
        if !decorated && (19..=39).contains(&op) {
            decorated = true;
            body.extend([
                (4 << 16) | 71,
                push.unwrap(),
                34,
                super::PUSH,
                (4 << 16) | 71,
                push.unwrap(),
                33,
                0,
            ]);
        }
        match op {
            // decorations: SpecId, WorkgroupSize, NonReadable, NonWritable
            71 if w[2] == 1 || w[2] == 25 || w[2] == 24 || (w[2] == 11 && w[3] == 25) => {},
            72 if w[3] == 25 || w[3] == 24 => {},
            // float controls: execution modes and what declares them
            16 if (4459..=4463).contains(&w[2]) => {},
            17 if (4464..=4468).contains(&w[1]) => {},
            15 => {
                body.extend_from_slice(w);
                entries.push(w[2]);
                listed = body.len();
            },
            // The workgroup's size, as constants
            331 if w[2] == 38 => size = Some(w[3..6].to_vec()),
            // Push constants become a buffer of their own, in PUSH's group
            32 if w[2] == 9 => body.extend([w[0], w[1], 12, w[3]]),
            59 if w[3] == 9 => {
                let mut n = w.to_vec();
                n[3] = 12;
                body.extend(n);
            },
            46 => {
                val.insert(w[2], 0);
                body.extend_from_slice(w);
                // A vector of nothing has parts too
                if let Some((of, n)) = vectors.get(&w[1]) {
                    val.insert(bound, 0);
                    body.extend([3 << 16 | 46, *of, bound]);
                    comp.insert(w[2], vec![bound; *n as usize]);
                    bound += 1;
                }
            },
            43 => {
                val.insert(w[2], w[3]);
                body.extend_from_slice(w);
            },
            50 => {
                let v = spec
                    .get(&w[2])
                    .and_then(|s| given.get(s))
                    .copied()
                    .unwrap_or(w[3]);
                let v = narrow(w[1], v);
                val.insert(w[2], v);
                let mut n = w.to_vec();
                n[0] = (w[0] & !0xffff) | 43;
                n[3] = v;
                body.extend(n);
            },
            41 | 42 => {
                val.insert(w[2], (op == 41) as u32);
                body.extend_from_slice(w);
            },
            48 | 49 => {
                let v = spec
                    .get(&w[2])
                    .and_then(|s| given.get(s))
                    .copied()
                    .unwrap_or((op == 48) as u32);
                val.insert(w[2], v);
                body.extend([(3 << 16) | if v != 0 { 41 } else { 42 }, w[1], w[2]]);
            },
            44 | 51 => {
                comp.insert(w[2], w[3..].to_vec());
                if Some(w[2]) == wg {
                    size = Some(w[3..].to_vec());
                }
                let mut n = w.to_vec();
                n[0] = (w[0] & !0xffff) | 44;
                body.extend(n);
            },
            52 => {
                let a = |k: usize| {
                    val.get(&w[4 + k])
                        .copied()
                        .ok_or_else(|| format!("fold: operand of {}", w[3]))
                };
                // Vectors made of others' parts: shuffled, or with one replaced
                let parts = |id: &u32| comp.get(id).cloned().ok_or("fold: a vector");
                let made = match w[3] {
                    79 => {
                        let from = [parts(&w[4])?, parts(&w[5])?].concat();
                        let part = |k: &u32| from.get(*k as usize).or(from.first()).copied();
                        Some(w[6..].iter().filter_map(part).collect::<Vec<_>>())
                    },
                    82 if w.len() == 7 => {
                        let mut to = parts(&w[5])?;
                        *to.get_mut(w[6] as usize).ok_or("fold: insert")? = w[4];
                        Some(to)
                    },
                    _ => None,
                };
                if let Some(parts) = made {
                    body.extend([(parts.len() as u32 + 3) << 16 | 44, w[1], w[2]]);
                    body.extend(&parts);
                    comp.insert(w[2], parts);
                    continue;
                }
                if w[3] == 81 {
                    let mut at = w[4];
                    for k in &w[5..] {
                        at = *parts(&at)?.get(*k as usize).ok_or("fold: extract")?;
                    }
                    let v = *val.get(&at).ok_or("fold: extract")?;
                    val.insert(w[2], v);
                    body.extend([(4 << 16) | 43, w[1], w[2], v]);
                    continue;
                }
                let (x, y) = (a(0)?, if w.len() > 5 { a(1)? } else { 0 });
                let (sx, sy) = (x as i32, y as i32);
                let b = |c: bool| c as u32;
                let v = match w[3] {
                    128 => x.wrapping_add(y),
                    130 => x.wrapping_sub(y),
                    132 => x.wrapping_mul(y),
                    134 => x.checked_div(y).unwrap_or(0),
                    135 => sx.checked_div(sy).unwrap_or(0) as u32,
                    137 => x.checked_rem(y).unwrap_or(0),
                    138 | 139 => sx.checked_rem(sy).unwrap_or(0) as u32,
                    126 => x.wrapping_neg(),
                    124 | 113 | 114 => x,
                    164 | 170 => b(x == y),
                    165 | 171 => b(x != y),
                    166 => b(x != 0 || y != 0),
                    167 => b(x != 0 && y != 0),
                    168 => b(x == 0),
                    172 => b(x > y),
                    173 => b(sx > sy),
                    174 => b(x >= y),
                    175 => b(sx >= sy),
                    176 => b(x < y),
                    177 => b(sx < sy),
                    178 => b(x <= y),
                    179 => b(sx <= sy),
                    169 => {
                        if x != 0 {
                            y
                        } else {
                            a(2)?
                        }
                    },
                    194 => x >> (y & 31),
                    195 => (sx >> (y & 31)) as u32,
                    196 => x << (y & 31),
                    197 => x | y,
                    198 => x ^ y,
                    199 => x & y,
                    200 => !x,
                    o => return Err(format!("fold: op {o}")),
                };
                let v = narrow(w[1], v);
                val.insert(w[2], v);
                if Some(w[1]) == boolt {
                    body.extend([(3 << 16) | if v != 0 { 41 } else { 42 }, w[1], w[2]])
                } else {
                    body.extend([(4 << 16) | 43, w[1], w[2], v])
                }
            },
            _ => body.extend_from_slice(w),
        }
    }
    if let Some(s) = size {
        let mut n = [0; 3];
        for (n, id) in n.iter_mut().zip(&s) {
            *n = *val
                .get(id)
                .ok_or("a workgroup's size that is not a constant")?;
        }
        // Said for each entry point in place of what was
        let whole = [&out[..], &body].concat();
        let mut kept = vec![];
        for w in instructions(&whole) {
            if w[0] & 0xffff != 16 || w[2] != 17 {
                kept.extend_from_slice(w);
            }
            if w[0] & 0xffff == 15 {
                listed = kept.len();
            }
        }
        let modes = entries
            .iter()
            .flat_map(|e| [6 << 16 | 16, *e, 17, n[0], n[1], n[2]]);
        kept.splice(listed..listed, modes.collect::<Vec<_>>());
        body = kept;
    }
    out[3] = bound;
    out.extend(body);
    Ok(out)
}
pub fn name(w: &[u32]) -> String {
    w.iter()
        .flat_map(|x| x.to_le_bytes())
        .take_while(|c| *c != 0)
        .map(|c| c as char)
        .collect()
}
