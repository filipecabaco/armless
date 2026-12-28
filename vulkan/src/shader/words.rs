//! Storage buffers as WebGPU can hold them: arrays of 32-bit words.
//!
//! Vulkan programs keep 8 and 16-bit numbers in buffers, pack structures with no padding, and look
//! at one buffer as several types. WGSL has none of that. Here every storage buffer of a module
//! becomes `array<u32>`, each access works out where its bytes are, and in registers a small number
//! is a 32-bit one: signed ones sign-extended, unsigned ones zero-extended, half floats as f32.
//! A store smaller than a word clears its bits and sets them atomically, so that invocations
//! writing the word's other parts at the same time lose nothing.

use std::collections::{HashMap, HashSet};

const STORAGE: u32 = 12;

#[derive(Clone, Debug)]
enum Ty {
    Bool,
    Int { width: u32, signed: bool },
    Float { width: u32 },
    Vector { of: u32, n: u32 },
    Matrix { column: u32, n: u32 },
    Array { of: u32, n: u32 },
    Runtime { of: u32 },
    Struct { members: Vec<u32> },
    Pointer { to: u32 },
    Other,
}

/// Where in a buffer: `words` * 4 + `bytes` + `at` bytes from its start.
#[derive(Clone, Copy)]
struct Place {
    var: u32,
    words: Option<u32>,
    bytes: Option<u32>,
    at: u32,
    ty: u32,
    /// The matrix stride, in a matrix's column
    stride: u32,
}

struct Pass<'a> {
    types: HashMap<u32, Ty>,
    /// The type of every value (of a pointer: the pointer's type)
    type_of: HashMap<u32, u32>,
    constants: HashMap<u32, u32>,
    array_stride: HashMap<u32, u32>,
    offset: HashMap<(u32, u32), u32>,
    matrix_stride: HashMap<(u32, u32), u32>,
    /// Buffer variables, each as the one kept for its binding
    vars: HashMap<u32, u32>,
    var_type: HashMap<u32, u32>,
    places: HashMap<u32, Place>,
    next: u32,
    globals: Vec<u32>,
    made: HashMap<(u32, u32), u32>,
    uint: u32,
    int: u32,
    float: u32,
    uvec2: u32,
    vec2: u32,
    word_ptr: u32,
    glsl: u32,
    out: Vec<u32>,
    code: &'a [u32],
}

type Res<T> = Result<T, String>;

fn instructions(m: &[u32]) -> Vec<&[u32]> {
    let mut v = vec![];
    let mut i = 5;
    while i < m.len() {
        let n = (m[i] >> 16) as usize;
        if n == 0 || i + n > m.len() {
            break;
        }
        v.push(&m[i..i + n]);
        i += n;
    }
    v
}

fn op(code: u32, args: &[u32]) -> Vec<u32> {
    let mut v = vec![((args.len() as u32 + 1) << 16) | code];
    v.extend_from_slice(args);
    v
}

fn half_to_float(h: u32) -> u32 {
    let (s, e, m) = ((h & 0x8000) << 16, h >> 10 & 31, h & 0x3ff);
    match (e, m) {
        (0, 0) => s,
        (0, _) => s | (m as f32 / 16777216.0).to_bits(),
        (31, _) => s | 0x7f80_0000 | m << 13,
        _ => s | (e + 112) << 23 | m << 13,
    }
}

/// `m` with its storage buffers as words; unchanged when WGSL can hold them as they are.
pub fn lower(m: &[u32]) -> Res<Vec<u32>> {
    let all = instructions(m);
    let mut p = Pass {
        types: HashMap::new(),
        type_of: HashMap::new(),
        constants: HashMap::new(),
        array_stride: HashMap::new(),
        offset: HashMap::new(),
        matrix_stride: HashMap::new(),
        vars: HashMap::new(),
        var_type: HashMap::new(),
        places: HashMap::new(),
        next: m[3],
        globals: vec![],
        made: HashMap::new(),
        uint: 0,
        int: 0,
        float: 0,
        uvec2: 0,
        vec2: 0,
        word_ptr: 0,
        glsl: 0,
        out: m[..5].to_vec(),
        code: m,
    };
    let (mut set, mut binding) = (HashMap::new(), HashMap::new());
    let mut buffers = vec![];
    let mut uniform_roots = vec![];
    for w in &all {
        match w[0] & 0xffff {
            71 => match w[2] {
                6 => {
                    p.array_stride.insert(w[1], w[3]);
                },
                33 => {
                    binding.insert(w[1], w[3]);
                },
                34 => {
                    set.insert(w[1], w[3]);
                },
                _ => {},
            },
            72 => match w[3] {
                35 => {
                    p.offset.insert((w[1], w[2]), w[4]);
                },
                7 => {
                    p.matrix_stride.insert((w[1], w[2]), w[4]);
                },
                _ => {},
            },
            11 if super::spec::name(&w[2..]) == "GLSL.std.450" => p.glsl = w[1],
            20 => {
                p.types.insert(w[1], Ty::Bool);
            },
            21 => {
                p.types.insert(
                    w[1],
                    Ty::Int {
                        width: w[2],
                        signed: w[3] != 0,
                    },
                );
            },
            22 => {
                p.types.insert(w[1], Ty::Float { width: w[2] });
            },
            23 => {
                p.types.insert(w[1], Ty::Vector { of: w[2], n: w[3] });
            },
            24 => {
                p.types.insert(
                    w[1],
                    Ty::Matrix {
                        column: w[2],
                        n: w[3],
                    },
                );
            },
            28 => {
                let n = p.constants.get(&w[3]).copied().unwrap_or(1);
                p.types.insert(w[1], Ty::Array { of: w[2], n });
            },
            29 => {
                p.types.insert(w[1], Ty::Runtime { of: w[2] });
            },
            30 => {
                p.types.insert(
                    w[1],
                    Ty::Struct {
                        members: w[2..].to_vec(),
                    },
                );
            },
            32 => {
                p.types.insert(w[1], Ty::Pointer { to: w[3] });
                if w[2] == 2 {
                    uniform_roots.push(w[3]);
                }
            },
            19 | 25..=27 | 31 | 33 => {
                p.types.insert(w[1], Ty::Other);
            },
            43 => {
                p.constants.insert(w[2], w[3]);
            },
            59 if w[3] == STORAGE => buffers.push((w[2], w[1])),
            _ => {},
        }
    }
    let small = p
        .types
        .values()
        .any(|t| matches!(t, Ty::Int { width: 8 | 16, .. } | Ty::Float { width: 16 }));
    let mut first: HashMap<(u32, u32), u32> = HashMap::new();
    let mut shared = false;
    for (v, ptr) in &buffers {
        let key = (
            set.get(v).copied().unwrap_or(0),
            binding.get(v).copied().unwrap_or(0),
        );
        let keep = *first.entry(key).or_insert(*v);
        shared |= keep != *v;
        p.vars.insert(*v, keep);
        let Some(Ty::Pointer { to }) = p.types.get(ptr) else {
            return Err("words: a buffer's type".into());
        };
        p.var_type.insert(*v, *to);
    }
    // Structures WGSL would lay out otherwise
    let odd = p.array_stride.iter().any(|(t, s)| s % 4 != 0 || matches!(p.types.get(t), Some(Ty::Array { of, .. } | Ty::Runtime { of }) if matches!(p.types.get(of), Some(Ty::Vector { n: 3, .. })) && *s != 16));
    if !small && !shared && !odd && !all.iter().any(|w| matches!(w[0] & 0xffff, 400 | 149..=152)) {
        return Ok(m.to_vec());
    }
    let mut keep_layout = HashSet::new();
    while let Some(t) = uniform_roots.pop() {
        if keep_layout.insert(t) {
            match p.types.get(&t) {
                Some(Ty::Struct { members }) => uniform_roots.extend(members),
                Some(Ty::Array { of, .. } | Ty::Runtime { of }) => uniform_roots.push(*of),
                _ => {},
            }
        }
    }
    p.run(&all, &keep_layout)?;
    p.out[3] = p.next;
    Ok(p.out)
}

impl Pass<'_> {
    fn id(&mut self) -> u32 {
        self.next += 1;
        self.next - 1
    }
    fn emit(&mut self, code: u32, args: &[u32]) {
        self.out.extend(op(code, args));
    }
    /// A new value of type `ty`
    fn val(&mut self, code: u32, ty: u32, args: &[u32]) -> u32 {
        let r = self.id();
        let mut a = vec![ty, r];
        a.extend_from_slice(args);
        self.emit(code, &a);
        self.type_of.insert(r, ty);
        r
    }
    fn constant(&mut self, ty: u32, v: u32) -> u32 {
        if let Some(c) = self.made.get(&(ty, v)) {
            return *c;
        }
        let r = self.id();
        self.globals.extend(op(43, &[ty, r, v]));
        self.made.insert((ty, v), r);
        self.constants.insert(r, v);
        self.type_of.insert(r, ty);
        r
    }
    fn u(&mut self, v: u32) -> u32 {
        self.constant(self.uint, v)
    }
    fn ty(&self, t: u32) -> Ty {
        self.types.get(&t).cloned().unwrap_or(Ty::Other)
    }
    /// A type's element and how many of them (1 of itself for a scalar)
    fn parts(&self, t: u32) -> (u32, u32) {
        match self.ty(t) {
            Ty::Vector { of, n } => (of, n),
            _ => (t, 1),
        }
    }
    fn global_type(&mut self, code: u32, args: &[u32], t: Ty) -> u32 {
        let r = self.id();
        let mut a = vec![r];
        a.extend_from_slice(args);
        self.globals.extend(op(code, &a));
        self.types.insert(r, t);
        r
    }
    /// The vector type of `n` of `of`, made when the module has none
    fn vector(&mut self, of: u32, n: u32) -> u32 {
        if n == 1 {
            return of;
        }
        let have = self
            .types
            .iter()
            .filter(|(_, t)| matches!(t, Ty::Vector { of: o, n: k } if *o == of && *k == n))
            .map(|(i, _)| *i)
            .min();
        have.unwrap_or_else(|| self.global_type(23, &[of, n], Ty::Vector { of, n }))
    }

    fn run(&mut self, all: &[&[u32]], keep_layout: &HashSet<u32>) -> Res<()> {
        self.uint = self.global_type(
            21,
            &[32, 0],
            Ty::Int {
                width: 32,
                signed: false,
            },
        );
        self.int = self.global_type(
            21,
            &[32, 1],
            Ty::Int {
                width: 32,
                signed: true,
            },
        );
        self.float = self.global_type(22, &[32], Ty::Float { width: 32 });
        self.uvec2 = self.vector(self.uint, 2);
        self.vec2 = self.vector(self.float, 2);
        let list = self.global_type(29, &[self.uint], Ty::Runtime { of: self.uint });
        let block = self.global_type(
            30,
            &[list],
            Ty::Struct {
                members: vec![list],
            },
        );
        let block_ptr = self.global_type(32, &[STORAGE, block], Ty::Pointer { to: block });
        self.word_ptr = self.global_type(32, &[STORAGE, self.uint], Ty::Pointer { to: self.uint });
        let mut decorations = vec![];
        for d in [
            op(71, &[list, 6, 4]),
            op(71, &[block, 2]),
            op(72, &[block, 0, 35, 0]),
        ] {
            decorations.extend(d);
        }
        for (v, k) in &self.vars {
            if v == k {
                self.globals.extend(op(59, &[block_ptr, *v, STORAGE]));
            }
        }

        let have_glsl = self.glsl != 0;
        if !have_glsl {
            self.glsl = self.id();
        }
        let (mut decorated, mut imported) = (false, have_glsl);
        // What is before the functions; new types, constants and buffers go last in it
        let start = all
            .iter()
            .position(|w| w[0] & 0xffff == 54)
            .ok_or("words: no function")?;
        for w in &all[..start] {
            let code = w[0] & 0xffff;
            if !imported && code == 14 {
                imported = true;
                self.emit(
                    11,
                    &[
                        self.glsl,
                        u32::from_le_bytes(*b"GLSL"),
                        u32::from_le_bytes(*b".std"),
                        u32::from_le_bytes(*b".450"),
                        0,
                    ],
                );
            }
            if !decorated && (19..=33).contains(&code) {
                decorated = true;
                self.out.extend_from_slice(&decorations);
            }
            match code {
                17 if matches!(w[1], 9 | 22 | 39 | 4433..=4436 | 4448..=4450) => {},
                // An entry point lists its buffers once
                15 => {
                    let name = 3
                        + w[3..]
                            .iter()
                            .position(|x| x.to_le_bytes().contains(&0))
                            .ok_or("words: a name")?
                        + 1;
                    let mut n = w[..name].to_vec();
                    for v in &w[name..] {
                        if self.vars.get(v).is_none_or(|k| k == v) {
                            n.push(*v);
                        }
                    }
                    n[0] = (n.len() as u32) << 16 | 15;
                    self.out.extend(n);
                },
                71 if self.vars.get(&w[1]).is_some_and(|k| *k != w[1]) => {},
                // Layouts were the buffers'; what is left of their types is only ever in registers
                71 if matches!(w[2], 6 | 2 | 3) && !keep_layout.contains(&w[1]) => {},
                72 if matches!(w[3], 35 | 7 | 4 | 5) && !keep_layout.contains(&w[1]) => {},
                71 if matches!(w[2], 19..=23) => {},
                21 if w[2] < 32 => self.emit(21, &[w[1], 32, w[3]]),
                22 if w[2] < 32 => self.emit(22, &[w[1], 32]),
                43 if matches!(self.ty(w[1]), Ty::Float { width: 16 }) => {
                    let v = half_to_float(w[3] & 0xffff);
                    self.emit(43, &[w[1], w[2], v]);
                },
                59 if w[3] == STORAGE => {},
                // Pointers to unsized arrays outside a buffer mean nothing now
                32 if w[2] == STORAGE => {},
                5 | 6 if self.vars.contains_key(&w[1]) => {},
                _ => self.out.extend_from_slice(w),
            }
            if matches!(code, 43 | 44 | 41 | 42 | 46 | 1) && w.len() > 2 {
                self.type_of.insert(w[2], w[1]);
            }
            if code == 59 {
                self.type_of.insert(w[2], w[1]);
            }
        }
        let head = std::mem::take(&mut self.out);
        for w in &all[start..] {
            self.body(w)?;
        }
        let body = std::mem::replace(&mut self.out, head);
        let globals = std::mem::take(&mut self.globals);
        self.out.extend(globals);
        self.out.extend(body);
        let _ = self.code;
        Ok(())
    }

    fn body(&mut self, w: &[u32]) -> Res<()> {
        let code = w[0] & 0xffff;
        match code {
            65 | 66 if self.vars.contains_key(&w[3]) || self.places.contains_key(&w[3]) => {
                let at = self.walk(w[3], &w[4..])?;
                self.places.insert(w[2], at);
                return Ok(());
            },
            61 if self.vars.contains_key(&w[3]) => {
                return Err("words: a whole buffer loaded".into())
            },
            61 if self.places.contains_key(&w[3]) => {
                let at = self.places[&w[3]];
                let v = self.load(at)?;
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            62 if self.places.contains_key(&w[1]) => {
                let at = self.places[&w[1]];
                return self.store(at, w[2]);
            },
            // The length of the array at the end of a buffer
            68 if self.vars.contains_key(&w[3]) => {
                let t = self.var_type[&w[3]];
                let Ty::Struct { members } = self.ty(t) else {
                    return Err("words: a buffer's type".into());
                };
                let stride = self
                    .array_stride
                    .get(&members[w[4] as usize])
                    .copied()
                    .ok_or("words: a stride")?;
                let from = self.offset.get(&(t, w[4])).copied().unwrap_or(0);
                let (v, four, from, stride) =
                    (self.vars[&w[3]], self.u(4), self.u(from), self.u(stride));
                let n = self.val(68, self.uint, &[v, 0]);
                let n = self.val(132, self.uint, &[n, four]);
                let n = self.val(130, self.uint, &[n, from]);
                self.type_of.insert(w[2], w[1]);
                self.emit(134, &[w[1], w[2], n, stride]);
                return Ok(());
            },
            // Atomics, on the word
            227..=242 => {
                let (ptr, first) = if code == 228 { (w[1], 1) } else { (w[3], 3) };
                if let Some(at) = self.places.get(&ptr).copied() {
                    let p = self.word(at)?.0;
                    let mut n = w.to_vec();
                    n[first] = p;
                    if code != 228 {
                        let signed = matches!(self.ty(w[1]), Ty::Int { signed: true, .. });
                        if signed || matches!(self.ty(w[1]), Ty::Float { .. }) {
                            let values = if code == 230 { 7 } else { 6 };
                            for v in &mut n[values..] {
                                *v = self.val(124, self.uint, &[*v]);
                            }
                            let r = self.id();
                            n[1] = self.uint;
                            n[2] = r;
                            self.out.extend(n);
                            self.emit(124, &[w[1], w[2], r]);
                            self.type_of.insert(w[2], w[1]);
                            return Ok(());
                        }
                        self.type_of.insert(w[2], w[1]);
                    }
                    self.out.extend(n);
                    return Ok(());
                }
            },
            57 if w[4..]
                .iter()
                .any(|a| self.vars.contains_key(a) || self.places.contains_key(a)) =>
            {
                return Err("words: a buffer's pointer given to a function".into())
            },
            63 | 64 if w[1..3].iter().any(|a| self.places.contains_key(a)) => {
                return Err("words: a copy between pointers".into())
            },
            // Structures alike but for their layout
            400 => {
                let v = self.relabel(w[1], w[3])?;
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            _ => {},
        }
        if (149..=152).contains(&code) {
            return self.wide(w);
        }
        if has_result(code) {
            self.type_of.insert(w[2], w[1]);
        }
        match code {
            113 | 114 | 115 | 124 => {
                let v = self.convert(code, w[1], w[3])?;
                self.emit(83, &[w[1], w[2], v]);
            },
            // Arithmetic whose result may not fit the small type it has
            126..=139 | 109 | 110 | 194..=200 if self.small_int(w[1]) => {
                let mut n = w.to_vec();
                n[2] = self.id();
                // A right shift takes its bits as the operation has them, not the type
                if code == 194 {
                    n[3] = self.extend(w[3], false);
                }
                if code == 195 {
                    n[3] = self.extend(w[3], true);
                }
                let raw = n[2];
                self.type_of.insert(raw, w[1]);
                self.out.extend(n);
                let v = self.fit(raw, w[1]);
                self.emit(83, &[w[1], w[2], v]);
            },
            _ => self.out.extend_from_slice(w),
        }
        Ok(())
    }

    /// Sums with their carry, differences with their borrow, products with their high half
    fn wide(&mut self, w: &[u32]) -> Res<()> {
        let (code, a, b) = (w[0] & 0xffff, w[3], w[4]);
        let t = self.type_of[&a];
        let (e, n) = self.parts(t);
        let ut = self.vector(self.uint, n);
        let (x, y) = if e == self.uint {
            (a, b)
        } else {
            (self.val(124, ut, &[a]), self.val(124, ut, &[b]))
        };
        let k = |s: &mut Self, v: u32| {
            let c = s.u(v);
            s.splat(c, s.uint, n)
        };
        let (low, high) = match code {
            149 | 150 => {
                let r = self.val(if code == 149 { 128 } else { 130 }, ut, &[x, y]);
                let boolean = self
                    .types
                    .iter()
                    .filter(|(_, t)| matches!(t, Ty::Bool))
                    .map(|(i, _)| *i)
                    .min();
                let boolean = boolean.unwrap_or_else(|| self.global_type(20, &[], Ty::Bool));
                let bt = self.vector(boolean, n);
                // It wrapped round if the sum is below a part of it, or the part below what is taken from it
                let c = if code == 149 {
                    self.val(176, bt, &[r, x])
                } else {
                    self.val(176, bt, &[x, y])
                };
                let (one, zero) = (k(self, 1), k(self, 0));
                (r, self.val(169, ut, &[c, one, zero]))
            },
            _ => {
                let (half, s16) = (k(self, 0xffff), k(self, 16));
                let (x0, x1) = (self.val(199, ut, &[x, half]), self.val(194, ut, &[x, s16]));
                let (y0, y1) = (self.val(199, ut, &[y, half]), self.val(194, ut, &[y, s16]));
                let (p00, p01) = (self.val(132, ut, &[x0, y0]), self.val(132, ut, &[x0, y1]));
                let (p10, p11) = (self.val(132, ut, &[x1, y0]), self.val(132, ut, &[x1, y1]));
                let (m0, m1, m2) = (
                    self.val(194, ut, &[p00, s16]),
                    self.val(199, ut, &[p01, half]),
                    self.val(199, ut, &[p10, half]),
                );
                let m = self.val(128, ut, &[m0, m1]);
                let m = self.val(128, ut, &[m, m2]);
                let mut h = p11;
                for v in [p01, p10, m] {
                    let v = self.val(194, ut, &[v, s16]);
                    h = self.val(128, ut, &[h, v]);
                }
                if code == 152 {
                    // Signed: less each factor for which the other is negative
                    let s31 = k(self, 31);
                    for (p, q) in [(x, y), (y, x)] {
                        let m = self.val(195, ut, &[p, s31]);
                        let m = self.val(199, ut, &[m, q]);
                        h = self.val(130, ut, &[h, m]);
                    }
                }
                (self.val(132, ut, &[x, y]), h)
            },
        };
        let (low, high) = if e == self.uint {
            (low, high)
        } else {
            (self.val(124, t, &[low]), self.val(124, t, &[high]))
        };
        self.type_of.insert(w[2], w[1]);
        self.emit(80, &[w[1], w[2], low, high]);
        Ok(())
    }

    fn small_int(&self, t: u32) -> bool {
        matches!(self.ty(self.parts(t).0), Ty::Int { width: 8 | 16, .. })
    }

    fn splat(&mut self, v: u32, of: u32, n: u32) -> u32 {
        if n == 1 {
            return v;
        }
        let t = self.vector(of, n);
        self.val(80, t, &vec![v; n as usize])
    }

    /// The bits of `v`, a small integer (or several), sign- or zero-extended
    fn extend(&mut self, v: u32, signed: bool) -> u32 {
        let t = self.type_of[&v];
        let (e, _) = self.parts(t);
        let Ty::Int { width, signed: is } = self.ty(e) else {
            return v;
        };
        if width >= 32 || is == signed {
            return v;
        }
        self.cut(v, t, width, signed)
    }
    /// `v` as `t`'s bits allow it
    fn fit(&mut self, v: u32, t: u32) -> u32 {
        let (e, _) = self.parts(t);
        match self.ty(e) {
            Ty::Int { width, signed } if width < 32 => self.cut(v, t, width, signed),
            _ => v,
        }
    }
    fn cut(&mut self, v: u32, t: u32, width: u32, signed: bool) -> u32 {
        let (e, n) = self.parts(t);
        if signed {
            let by = self.u(32 - width);
            let by = self.splat(by, self.uint, n);
            let up = self.val(196, t, &[v, by]);
            self.val(195, t, &[up, by])
        } else {
            let mask = self.constant(e, (1 << width) - 1);
            let mask = self.splat(mask, e, n);
            self.val(199, t, &[v, mask])
        }
    }

    fn convert(&mut self, code: u32, to: u32, v: u32) -> Res<u32> {
        let from = *self.type_of.get(&v).ok_or("words: a value of no type")?;
        let ((fe, fnn), (te, tn)) = (self.parts(from), self.parts(to));
        let (ft, tt) = (self.ty(fe), self.ty(te));
        let width = |t: &Ty| match t {
            Ty::Int { width, .. } | Ty::Float { width } => *width,
            _ => 32,
        };
        let as_type = |s: &mut Self, v: u32| if fe == te { v } else { s.val(124, to, &[v]) };
        match code {
            113 | 114 => {
                let v = self.extend(v, code == 114);
                let v = as_type(self, v);
                Ok(self.fit(v, to))
            },
            // Half floats are f32 here, rounded as they are stored
            115 => Ok(as_type(self, v)),
            _ if width(&ft) == 32 && width(&tt) == 32 => Ok(self.val(124, to, &[v])),
            _ if width(&ft) == width(&tt)
                && matches!((&ft, &tt), (Ty::Int { .. }, Ty::Int { .. })) =>
            {
                let v = as_type(self, v);
                Ok(self.fit(v, to))
            },
            // By way of the bits themselves
            _ => {
                let (fw, tw) = (width(&ft), width(&tt));
                let words = (fnn * fw).div_ceil(32);
                let mut bits = vec![];
                for k in 0..words {
                    let mut all = None;
                    for i in 0..(32 / fw).min(fnn - k * (32 / fw)) {
                        let i_all = k * (32 / fw) + i;
                        let c = if fnn == 1 { v } else { self.val(81, fe, &[v, i_all]) };
                        let b = self.as_word(c, fe);
                        let b = if i == 0 {
                            b
                        } else {
                            let s = self.u(i * fw);
                            self.val(196, self.uint, &[b, s])
                        };
                        all = Some(match all {
                            None => b,
                            Some(a) => self.val(197, self.uint, &[a, b]),
                        });
                    }
                    bits.push(all.ok_or("words: an empty value")?);
                }
                let mut parts = vec![];
                for i in 0..tn {
                    let (word, at) = (
                        bits.get((i * tw / 32) as usize)
                            .copied()
                            .ok_or("words: a cast between sizes")?,
                        i * tw % 32,
                    );
                    let s = self.u(at);
                    let b = if at == 0 { word } else { self.val(194, self.uint, &[word, s]) };
                    parts.push(self.of_word(b, te));
                }
                Ok(if tn == 1 { parts[0] } else { self.val(80, to, &parts) })
            },
        }
    }

    /// A scalar's own bits, in the low end of a uint whose rest is 0
    fn as_word(&mut self, v: u32, t: u32) -> u32 {
        match self.ty(t) {
            Ty::Float { width: 16 } => {
                let v = if t == self.float { v } else { self.val(83, t, &[v]) };
                let zero = self.constant(self.float, 0);
                let two = self.val(80, self.vec2, &[v, zero]);
                self.val(12, self.uint, &[self.glsl, 58, two])
            },
            Ty::Int { width, .. } if width < 32 => {
                let b = self.val(124, self.uint, &[v]);
                let mask = self.u((1 << width) - 1);
                self.val(199, self.uint, &[b, mask])
            },
            _ => {
                if t == self.uint {
                    v
                } else {
                    self.val(124, self.uint, &[v])
                }
            },
        }
    }
    /// A scalar of `t` from the low bits of a uint, whatever its rest
    fn of_word(&mut self, b: u32, t: u32) -> u32 {
        match self.ty(t) {
            Ty::Float { width: 16 } => {
                let two = self.val(12, self.vec2, &[self.glsl, 62, b]);
                self.val(81, t, &[two, 0])
            },
            Ty::Int { width, .. } if width < 32 => {
                let v = self.val(124, t, &[b]);
                self.fit(v, t)
            },
            _ => {
                if t == self.uint {
                    b
                } else {
                    self.val(124, t, &[b])
                }
            },
        }
    }

    fn add(&mut self, a: Option<u32>, b: u32) -> Option<u32> {
        Some(match a {
            None => b,
            Some(a) => self.val(128, self.uint, &[a, b]),
        })
    }

    /// Steps `by` elements of `stride` bytes on
    fn step(&mut self, p: &mut Place, by: u32, stride: u32) {
        if let Some(k) = self.constants.get(&by) {
            p.at = p.at.wrapping_add(k.wrapping_mul(stride));
            return;
        }
        let i = if matches!(
            self.type_of.get(&by).map(|t| self.ty(*t)),
            Some(Ty::Int {
                width: 32,
                signed: false
            })
        ) {
            by
        } else {
            self.val(124, self.uint, &[by])
        };
        let (unit, whole) =
            if stride.is_multiple_of(4) { (stride / 4, true) } else { (stride, false) };
        let i = if unit == 1 {
            i
        } else {
            let u = self.u(unit);
            self.val(132, self.uint, &[i, u])
        };
        if whole {
            p.words = self.add(p.words, i);
        } else {
            p.bytes = self.add(p.bytes, i);
        }
    }

    fn walk(&mut self, base: u32, path: &[u32]) -> Res<Place> {
        let mut p = match self.places.get(&base) {
            Some(p) => *p,
            None => Place {
                var: self.vars[&base],
                words: None,
                bytes: None,
                at: 0,
                ty: self.var_type[&base],
                stride: 0,
            },
        };
        for i in path {
            match self.ty(p.ty) {
                Ty::Struct { members } => {
                    let k = *self
                        .constants
                        .get(i)
                        .ok_or("words: a member chosen at run time")?;
                    p.at =
                        p.at.wrapping_add(self.offset.get(&(p.ty, k)).copied().unwrap_or(0));
                    p.stride = self
                        .matrix_stride
                        .get(&(p.ty, k))
                        .copied()
                        .unwrap_or(p.stride);
                    p.ty = *members.get(k as usize).ok_or("words: no such member")?;
                },
                Ty::Array { of, .. } | Ty::Runtime { of } => {
                    let s = self
                        .array_stride
                        .get(&p.ty)
                        .copied()
                        .ok_or("words: an array of no stride")?;
                    self.step(&mut p, *i, s);
                    p.ty = of;
                },
                Ty::Matrix { column, .. } => {
                    let s = p.stride;
                    self.step(&mut p, *i, s);
                    p.ty = column;
                },
                Ty::Vector { of, .. } => {
                    let s = self.size(of)?;
                    self.step(&mut p, *i, s);
                    p.ty = of;
                },
                t => return Err(format!("words: into {t:?}")),
            }
        }
        Ok(p)
    }

    fn size(&self, t: u32) -> Res<u32> {
        match self.ty(t) {
            Ty::Int { width, .. } | Ty::Float { width } => Ok(width / 8),
            t => Err(format!("words: the size of {t:?}")),
        }
    }

    /// The pointer to the word a place is in, and how many bits into it, known or not
    fn word(&mut self, p: Place) -> Res<(u32, Result<u32, u32>)> {
        let (index, shift) = match p.bytes {
            None => {
                let k = self.u(p.at / 4);
                let i = match p.words {
                    None => k,
                    Some(w) if p.at < 4 => w,
                    Some(w) => self.val(128, self.uint, &[w, k]),
                };
                (i, Ok(p.at % 4 * 8))
            },
            Some(b) => {
                let at = self.u(p.at);
                let b = if p.at == 0 { b } else { self.val(128, self.uint, &[b, at]) };
                let (two, three) = (self.u(2), self.u(3));
                let i = self.val(194, self.uint, &[b, two]);
                let i = match p.words {
                    None => i,
                    Some(w) => self.val(128, self.uint, &[w, i]),
                };
                let s = self.val(199, self.uint, &[b, three]);
                (i, Err(self.val(196, self.uint, &[s, three])))
            },
        };
        let zero = self.u(0);
        let ptr = self.val(65, self.word_ptr, &[p.var, zero, index]);
        Ok((ptr, shift))
    }

    /// The pieces of a compound place, or none for a scalar
    fn pieces(&mut self, p: Place) -> Res<Option<Vec<Place>>> {
        let mut v = vec![];
        match self.ty(p.ty) {
            Ty::Vector { of, n } => {
                let s = self.size(of)?;
                for k in 0..n {
                    v.push(Place {
                        at: p.at.wrapping_add(k * s),
                        ty: of,
                        ..p
                    });
                }
            },
            Ty::Matrix { column, n } => {
                for k in 0..n {
                    v.push(Place {
                        at: p.at.wrapping_add(k * p.stride),
                        ty: column,
                        ..p
                    });
                }
            },
            Ty::Array { of, n } => {
                let s = self
                    .array_stride
                    .get(&p.ty)
                    .copied()
                    .ok_or("words: an array of no stride")?;
                for k in 0..n {
                    v.push(Place {
                        at: p.at.wrapping_add(k * s),
                        ty: of,
                        ..p
                    });
                }
            },
            Ty::Struct { members } => {
                for (k, t) in members.iter().enumerate() {
                    let k = k as u32;
                    v.push(Place {
                        at: p
                            .at
                            .wrapping_add(self.offset.get(&(p.ty, k)).copied().unwrap_or(0)),
                        ty: *t,
                        stride: self.matrix_stride.get(&(p.ty, k)).copied().unwrap_or(0),
                        ..p
                    });
                }
            },
            Ty::Int { .. } | Ty::Float { .. } => return Ok(None),
            t => return Err(format!("words: a load or store of {t:?}")),
        }
        Ok(Some(v))
    }

    fn load(&mut self, p: Place) -> Res<u32> {
        if let Some(pieces) = self.pieces(p)? {
            let mut v = vec![];
            for q in pieces {
                v.push(self.load(q)?);
            }
            return Ok(self.val(80, p.ty, &v));
        }
        let small = self.size(p.ty)? < 4;
        let (ptr, shift) = self.word(p)?;
        let w = self.val(61, self.uint, &[ptr]);
        let b = match shift {
            _ if !small => w,
            Ok(0) => w,
            Ok(k) => {
                let k = self.u(k);
                self.val(194, self.uint, &[w, k])
            },
            Err(s) => self.val(194, self.uint, &[w, s]),
        };
        Ok(self.of_word(b, p.ty))
    }

    fn store(&mut self, p: Place, v: u32) -> Res<()> {
        if let Some(pieces) = self.pieces(p)? {
            for (k, q) in pieces.into_iter().enumerate() {
                let x = self.val(81, q.ty, &[v, k as u32]);
                self.store(q, x)?;
            }
            return Ok(());
        }
        let size = self.size(p.ty)?;
        let b = self.as_word(v, p.ty);
        let (ptr, shift) = self.word(p)?;
        if size == 4 {
            self.emit(62, &[ptr, b]);
            return Ok(());
        }
        let ones = (1u32 << (size * 8)) - 1;
        let (keep, b) = match shift {
            Ok(k) => {
                let s = self.u(k);
                (
                    self.u(!(ones << k)),
                    if k == 0 { b } else { self.val(196, self.uint, &[b, s]) },
                )
            },
            Err(s) => {
                let o = self.u(ones);
                let m = self.val(196, self.uint, &[o, s]);
                (
                    self.val(200, self.uint, &[m]),
                    self.val(196, self.uint, &[b, s]),
                )
            },
        };
        let (device, relaxed) = (self.u(1), self.u(0));
        self.val(240, self.uint, &[ptr, device, relaxed, keep]);
        self.val(241, self.uint, &[ptr, device, relaxed, b]);
        Ok(())
    }

    /// `v` as `to`, a type with the same members
    fn relabel(&mut self, to: u32, v: u32) -> Res<u32> {
        let from = *self.type_of.get(&v).ok_or("words: a value of no type")?;
        if from == to {
            return Ok(v);
        }
        let kinds: Vec<(u32, u32)> = match (self.ty(from), self.ty(to)) {
            (Ty::Struct { members: a }, Ty::Struct { members: b }) => {
                a.into_iter().zip(b).collect()
            },
            (Ty::Array { of: a, n }, Ty::Array { of: b, .. }) => vec![(a, b); n as usize],
            _ => return Ok(v),
        };
        let mut parts = vec![];
        for (k, (a, b)) in kinds.into_iter().enumerate() {
            let x = self.val(81, a, &[v, k as u32]);
            parts.push(self.relabel(b, x)?);
        }
        Ok(self.val(80, to, &parts))
    }
}

/// Whether an instruction has a type and a result, as its first two operands
fn has_result(code: u32) -> bool {
    matches!(code, 1 | 12 | 54 | 55 | 57 | 59..=61 | 65..=68 | 77..=84 | 86..=98 | 100..=107 | 109..=205 | 207..=215 | 227 | 229..=242 | 245 | 333..=366 | 400)
}
