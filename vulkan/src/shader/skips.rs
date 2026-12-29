//! A loop with a barrier, in which some invocations skip the rest of a round (`if (x) continue;`).
//! They all meet again at the next round's barrier, but WGSL takes what follows a `continue` that
//! only some get to, the next rounds with it, to be run by some only, and refuses the barrier. So the
//! rest of the round goes into the other branch: `if (x) {} else { rest }`, which does the same.

use naga::{Block, Module, Span, Statement as S};

pub fn into_branches(m: &mut Module) {
    for (_, f) in m.functions.iter_mut() {
        f.body = block(std::mem::take(&mut f.body));
    }
    for e in &mut m.entry_points {
        e.function.body = block(std::mem::take(&mut e.function.body));
    }
}

fn block(b: Block) -> Block {
    let mut out = Block::with_capacity(b.len());
    for (s, at) in b.span_into_iter() {
        let s = match s {
            S::Block(b) => S::Block(block(b)),
            S::If {
                condition,
                accept,
                reject,
            } => S::If {
                condition,
                accept: block(accept),
                reject: block(reject),
            },
            S::Switch {
                selector,
                mut cases,
            } => {
                for c in &mut cases {
                    c.body = block(std::mem::take(&mut c.body));
                }
                S::Switch { selector, cases }
            },
            S::Loop {
                body,
                continuing,
                break_if,
            } => {
                let body = block(body);
                S::Loop {
                    body: if waits(&body) { round(flat(body)) } else { body },
                    continuing,
                    break_if,
                }
            },
            s => s,
        };
        out.push(s, at);
    }
    out
}

/// Whether there is a barrier in it.
fn waits(b: &Block) -> bool {
    b.iter().any(|s| match s {
        S::ControlBarrier(_) | S::WorkGroupUniformLoad { .. } => true,
        S::Block(b) => waits(b),
        S::If { accept, reject, .. } => waits(accept) || waits(reject),
        S::Switch { cases, .. } => cases.iter().any(|c| waits(&c.body)),
        S::Loop {
            body, continuing, ..
        } => waits(body) || waits(continuing),
        _ => false,
    })
}

/// Whether it ends with the round's end.
fn ends(b: &Block) -> bool {
    match b.last() {
        Some(S::Continue) => true,
        Some(S::Block(b)) => ends(b),
        _ => false,
    }
}

type Statements = Vec<(S, Span)>;

/// A block's statements, with those of the blocks in it in their place.
fn flat(b: Block) -> Statements {
    let mut out = vec![];
    for (s, at) in b.span_into_iter() {
        match s {
            S::Block(b) => out.extend(flat(b)),
            s => out.push((s, at)),
        }
    }
    out
}

/// The statements up to a round's end, where a `continue` that comes last says nothing.
fn round(mut all: Statements) -> Block {
    if let Some(end) = all.iter().position(|(s, _)| matches!(s, S::Continue)) {
        all.truncate(end);
    }
    let skip = |(s, _): &(S, Span)| matches!(s, S::If { accept, reject, .. } if ends(accept) || ends(reject));
    let at = all.iter().position(skip);
    let rest = at.map(|at| all.split_off(at + 1)).unwrap_or_default();
    let mut out = Block::with_capacity(all.len());
    let last = all.len().wrapping_sub(1);
    for (k, (s, span)) in all.into_iter().enumerate() {
        let s = match s {
            // What follows the skip is for the branch that doesn't skip (for neither, if both do)
            S::If {
                condition,
                accept,
                reject,
            } if k == last => {
                let (mut accept, mut reject) = (flat(accept), flat(reject));
                let skips = |b: &Statements| matches!(b.last(), Some((S::Continue, _)));
                if !rest.is_empty() {
                    if !skips(&accept) {
                        accept.extend(rest.iter().cloned());
                    } else if !skips(&reject) {
                        reject.extend(rest.iter().cloned());
                    }
                }
                S::If {
                    condition,
                    accept: round(accept),
                    reject: round(reject),
                }
            },
            s => s,
        };
        out.push(s, span);
    }
    out
}
