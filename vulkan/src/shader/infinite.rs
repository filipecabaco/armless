//! Infinities and NaNs written as constants, which WGSL refuses: each becomes its bits in a private
//! variable, read and cast where a function begins.

use std::collections::HashMap;

/// Which operands of an instruction are numbers and not ids, from the first on
fn literals(code: u32) -> usize {
    match code {
        12 => 4,
        61 | 81 | 247 => 4,
        62 | 246 => 3,
        79 | 82 => 5,
        250 => 4,
        _ => usize::MAX,
    }
}

pub fn lower(m: &[u32]) -> Vec<u32> {
    let mut all = vec![];
    let mut i = 5;
    while i < m.len() && m[i] >> 16 != 0 {
        let n = (m[i] >> 16) as usize;
        all.push(&m[i..i + n]);
        i += n;
    }
    let floats: Vec<u32> = all
        .iter()
        .filter(|w| w[0] & 0xffff == 22 && w[2] == 32)
        .map(|w| w[1])
        .collect();
    // Constants that are not finite, and those made of them, in order
    let mut odd: Vec<&[u32]> = vec![];
    for w in &all {
        match w[0] & 0xffff {
            43 if floats.contains(&w[1]) && w[3] & 0x7f80_0000 == 0x7f80_0000 => odd.push(w),
            44 if w[3..].iter().any(|x| odd.iter().any(|o| o[2] == *x)) => odd.push(w),
            _ => {},
        }
    }
    if odd.is_empty() {
        return m.to_vec();
    }
    let mut next = m[3];
    let mut id = || {
        next += 1;
        next - 1
    };
    let (uint, ptr) = (id(), id());
    let mut globals = vec![4 << 16 | 21, uint, 32, 0, 4 << 16 | 32, ptr, 6, uint];
    let mut var = HashMap::new();
    for w in &odd {
        if w[0] & 0xffff == 43 {
            let (c, v) = (id(), id());
            globals.extend([4 << 16 | 43, uint, c, w[3], 5 << 16 | 59, ptr, v, 6, c]);
            var.insert(w[2], v);
        }
    }
    let mut out = m[..5].to_vec();
    let (mut inside, mut begun) = (false, false);
    let mut now: HashMap<u32, u32> = HashMap::new();
    for w in &all {
        let code = w[0] & 0xffff;
        if code == 54 {
            if !inside {
                inside = true;
                out.extend_from_slice(&globals);
            }
            begun = false;
            now = odd.iter().map(|w| (w[2], id())).collect();
        }
        if odd.iter().any(|o| o == w) {
            continue;
        }
        if !inside {
            out.extend_from_slice(w);
            continue;
        }
        if !begun && !matches!(code, 54 | 55 | 248 | 59 | 8 | 317) {
            begun = true;
            for o in &odd {
                if o[0] & 0xffff == 43 {
                    let b = id();
                    out.extend([
                        4 << 16 | 61,
                        uint,
                        b,
                        var[&o[2]],
                        4 << 16 | 124,
                        o[1],
                        now[&o[2]],
                        b,
                    ]);
                } else {
                    out.extend([(o.len() as u32) << 16 | 80, o[1], now[&o[2]]]);
                    out.extend(o[3..].iter().map(|x| now.get(x).unwrap_or(x)));
                }
            }
        }
        let numbers = literals(code);
        out.push(w[0]);
        out.extend(w[1..].iter().enumerate().map(|(k, x)| {
            if k + 1 >= numbers && !(code == 12 && k + 1 > 4) {
                x
            } else {
                now.get(x).unwrap_or(x)
            }
        }));
    }
    out[3] = next;
    out
}
