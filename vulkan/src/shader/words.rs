//! Buffers as WebGPU can hold them: arrays of 32-bit words.
//!
//! Vulkan programs keep 8 and 16-bit numbers in buffers, pack structures with no padding, lay
//! matrices out by rows, and look at one buffer as several types. WGSL has none of that. Here every
//! storage buffer of a module becomes `array<u32>` and every uniform buffer an array of
//! `vec4<u32>`, each access works out where its bytes are, and in registers a small number is a
//! 32-bit one: signed ones sign-extended, unsigned ones zero-extended, half floats as f32.
//! A store smaller than a word clears its bits and sets them atomically, so that invocations
//! writing the word's other parts at the same time lose nothing.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::tidy::instructions;

/// SPIR-V's storage classes for buffers. Older modules have storage buffers in UNIFORM too, with
/// their structures decorated BufferBlock.
const UNIFORM: u32 = 2;
const STORAGE: u32 = 12;
/// A workgroup's shared memory.
const SHARED: u32 = 4;
/// An element of an array of buffers has its binding, and its index from this bit on.
pub const ELEMENT_SHIFT: u32 = 16;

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
    Pointer { to: u32, class: u32 },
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
    /// Of the matrix it is in: the stride, and whether it is laid out by rows
    stride: u32,
    by_rows: bool,
    /// Bytes from one component of a vector to the next, where they are not side by side
    gap: u32,
}

/// A buffer the module declares.
#[derive(Clone)]
struct Buffer {
    /// The variable it is now: one for each element of an array of them
    vars: Vec<u32>,
    /// The type of one, and whether the variable was an array
    ty: u32,
    array: bool,
}

struct Pass {
    types: HashMap<u32, Ty>,
    /// The type of every value (of a pointer: the pointer's type)
    type_of: HashMap<u32, u32>,
    constants: HashMap<u32, u32>,
    array_stride: HashMap<u32, u32>,
    offset: HashMap<(u32, u32), u32>,
    matrix_stride: HashMap<(u32, u32), u32>,
    by_rows: HashSet<(u32, u32)>,
    buffers: HashMap<u32, Buffer>,
    /// Functions for the smaller or the larger of two signed numbers, kept atomically: by the
    /// buffer and the operation
    signed_atomics: BTreeMap<(u32, u32), u32>,
    /// Values rounded towards zero as they become half floats
    towards_zero: HashSet<u32>,
    /// Whether the module has atomics
    atomics: bool,
    /// Whether buffers become words; if not, only what naga cannot read is said otherwise
    lower: bool,
    /// Those of the new variables that are uniform buffers
    uniform: HashSet<u32>,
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
    uniform_ptr: u32,
    glsl: u32,
    out: Vec<u32>,
}

type Res<T> = Result<T, String>;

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

/// `m` with its buffers as words, where WGSL cannot hold them as they are or `always`, and what naga
/// reads wrongly or not at all said otherwise.
pub fn lower(m: &[u32], always: bool) -> Res<Vec<u32>> {
    let all = instructions(m);
    let mut p = Pass {
        types: HashMap::new(),
        type_of: HashMap::new(),
        constants: HashMap::new(),
        array_stride: HashMap::new(),
        offset: HashMap::new(),
        matrix_stride: HashMap::new(),
        by_rows: HashSet::new(),
        buffers: HashMap::new(),
        uniform: HashSet::new(),
        lower: true,
        signed_atomics: BTreeMap::new(),
        towards_zero: HashSet::new(),
        atomics: all.iter().any(|w| (227..=242).contains(&(w[0] & 0xffff))),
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
        uniform_ptr: 0,
        glsl: 0,
        out: m[..5].to_vec(),
    };
    let (mut set, mut binding) = (HashMap::new(), HashMap::new());
    let mut buffers = vec![];
    let mut buffer_blocks = HashSet::new();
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
                3 => {
                    buffer_blocks.insert(w[1]);
                },
                39 if w[3] == 1 => {
                    p.towards_zero.insert(w[1]);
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
                4 => {
                    p.by_rows.insert((w[1], w[2]));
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
                p.types.insert(
                    w[1],
                    Ty::Pointer {
                        to: w[3],
                        class: w[2],
                    },
                );
            },
            19 | 25..=27 | 31 | 33 => {
                p.types.insert(w[1], Ty::Other);
            },
            43 => {
                p.constants.insert(w[2], w[3]);
            },
            59 if w[3] == STORAGE || w[3] == UNIFORM => buffers.push((w[2], w[1], w[3])),
            _ => {},
        }
    }
    let small = p
        .types
        .values()
        .any(|t| matches!(t, Ty::Int { width: 8 | 16, .. } | Ty::Float { width: 16 }));
    // The variables there will be: a binding's first, for all that share it
    let mut first: HashMap<(u32, u32), Vec<u32>> = HashMap::new();
    let mut new = vec![];
    let (mut shared, mut arrays) = (false, false);
    for (v, ptr, class) in &buffers {
        let Some(Ty::Pointer { to, .. }) = p.types.get(ptr) else {
            return Err("words: a buffer's type".into());
        };
        let (ty, n) = match p.types.get(to) {
            Some(Ty::Array { of, n }) => (*of, Some(*n)),
            Some(Ty::Runtime { .. }) => {
                return Err("words: an array of buffers with no size".into())
            },
            _ => (*to, None),
        };
        let at = |of: &HashMap<u32, u32>| of.get(v).copied().unwrap_or(0);
        let (group, binding) = (at(&set), at(&binding));
        let uniform = *class == UNIFORM && !buffer_blocks.contains(&ty);
        let have = first.entry((group, binding)).or_default();
        shared |= !have.is_empty();
        arrays |= n.is_some();
        for k in have.len() as u32..n.unwrap_or(1) {
            let id = p.next;
            p.next += 1;
            have.push(id);
            new.push((
                id,
                group,
                binding | k << ELEMENT_SHIFT,
                uniform.then_some(ty),
            ));
            if uniform {
                p.uniform.insert(id);
            }
        }
        let vars = have.clone();
        p.buffers.insert(
            *v,
            Buffer {
                vars,
                ty,
                array: n.is_some(),
            },
        );
    }
    // An atomic of another sign than its buffer's numbers
    let other = |w: &&[u32]| {
        let signed = matches!(
            w.get(1).and_then(|t| p.types.get(t)),
            Some(Ty::Int { signed: true, .. })
        );
        matches!(
            (w[0] & 0xffff, signed),
            (236 | 238, false) | (237 | 239, true)
        )
    };
    let other = all.iter().any(other);
    p.lower = always || other || shared || arrays || small || {
        let mut blocks = p.buffers.values().map(|b| b.ty);
        !blocks.all(|t| p.natural(t).is_some())
    };
    if !p.lower {
        p.buffers.clear();
        p.uniform.clear();
        new.clear();
    }
    p.run(&all, &new)?;
    p.out[3] = p.next;
    Ok(p.out)
}

impl Pass {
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
    /// The type of pointers to `to` in a storage class, made when the module has none.
    fn pointer(&mut self, class: u32, to: u32) -> u32 {
        let have = |t: &Ty| matches!(t, Ty::Pointer { to: a, class: b } if (*a, *b) == (to, class));
        // (Those to buffers are dropped from the module, so another's is never one to use)
        if !matches!(class, STORAGE | UNIFORM) {
            let of = self.types.iter().filter(|(_, t)| have(t));
            if let Some(t) = of.map(|(i, _)| *i).min() {
                return t;
            }
        }
        self.global_type(32, &[class, to], Ty::Pointer { to, class })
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

    /// A type's size and alignment in WGSL, if the module lays it out in just that way: naga does
    /// not say so where it doesn't.
    fn natural(&self, t: u32) -> Option<(u32, u32)> {
        let up = |n: u32, to: u32| n.next_multiple_of(to);
        match self.ty(t) {
            Ty::Int { width: 32, .. } | Ty::Float { width: 32 } => Some((4, 4)),
            Ty::Vector { of, n } => {
                self.natural(of)?;
                Some((n * 4, if n == 2 { 8 } else { 16 }))
            },
            Ty::Matrix { column, n } => {
                let (size, align) = self.natural(column)?;
                Some((up(size, align) * n, align))
            },
            Ty::Array { of, .. } | Ty::Runtime { of } => {
                let (size, align) = self.natural(of)?;
                let stride = up(size, align);
                let n = if let Ty::Array { n, .. } = self.ty(t) { n } else { 1 };
                (self.array_stride.get(&t) == Some(&stride)).then_some((stride * n, align))
            },
            Ty::Struct { members } => {
                let (mut end, mut most) = (0, 1);
                for (k, m) in members.iter().enumerate() {
                    let k = (t, k as u32);
                    let (size, align) = self.natural(*m)?;
                    let at = up(end, align);
                    if self.by_rows.contains(&k) || *self.offset.get(&k)? != at {
                        return None;
                    }
                    if let Some(stride) = self.matrix_stride.get(&k) {
                        if self.column_stride(*m) != Some(*stride) {
                            return None;
                        }
                    }
                    (end, most) = (at + size, most.max(align));
                }
                Some((up(end, most), most))
            },
            _ => None,
        }
    }
    /// The matrix stride WGSL has for the matrices in a type.
    fn column_stride(&self, t: u32) -> Option<u32> {
        match self.ty(t) {
            Ty::Array { of, .. } | Ty::Runtime { of } => self.column_stride(of),
            Ty::Matrix { column, .. } => {
                let (size, align) = self.natural(column)?;
                Some(size.next_multiple_of(align))
            },
            _ => None,
        }
    }

    /// Bytes from a type's start to its end, in a buffer.
    fn extent(&self, t: u32, stride: u32, by_rows: bool) -> Res<u32> {
        Ok(match self.ty(t) {
            Ty::Vector { of, n } => self.size(of)? * n,
            Ty::Matrix { column, n } => {
                let (of, rows) = self.parts(column);
                let size = self.size(of)?;
                if by_rows {
                    (rows - 1) * stride + n * size
                } else {
                    (n - 1) * stride + rows * size
                }
            },
            Ty::Array { of, n } => {
                let s = *self
                    .array_stride
                    .get(&t)
                    .ok_or("words: an array of no stride")?;
                (n - 1) * s + self.extent(of, stride, by_rows)?
            },
            Ty::Struct { members } => {
                let mut end = 0;
                for (k, m) in members.iter().enumerate() {
                    let k = (t, k as u32);
                    let at = self.offset.get(&k).copied().unwrap_or(0);
                    let stride = self.matrix_stride.get(&k).copied().unwrap_or(0);
                    end = end.max(at + self.extent(*m, stride, self.by_rows.contains(&k))?);
                }
                end
            },
            _ => self.size(t)?,
        })
    }

    /// `new`: the variables to declare, each its id, group and binding, and a uniform one's type.
    fn run(&mut self, all: &[&[u32]], new: &[(u32, u32, u32, Option<u32>)]) -> Res<()> {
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
        let block_ptr = self.pointer(STORAGE, block);
        self.word_ptr = self.pointer(STORAGE, self.uint);
        let mut decorations = vec![];
        if self.lower {
            decorations = vec![
                op(71, &[list, 6, 4]),
                op(71, &[block, 2]),
                op(72, &[block, 0, 35, 0]),
            ];
        }
        let four = self.vector(self.uint, 4);
        if !self.uniform.is_empty() {
            self.uniform_ptr = self.pointer(UNIFORM, self.uint);
        }
        for (v, group, binding, uniform) in new {
            decorations.push(op(71, &[*v, 34, *group]));
            decorations.push(op(71, &[*v, 33, *binding]));
            let Some(ty) = uniform else {
                self.globals.extend(op(59, &[block_ptr, *v, STORAGE]));
                continue;
            };
            let n = self.extent(*ty, 0, false)?.div_ceil(16).max(1);
            let length = self.u(n);
            let list = self.global_type(28, &[four, length], Ty::Array { of: four, n });
            let members = vec![list];
            let block = self.global_type(30, &[list], Ty::Struct { members });
            let ptr = self.pointer(UNIFORM, block);
            decorations.push(op(71, &[list, 6, 16]));
            decorations.push(op(71, &[block, 2]));
            decorations.push(op(72, &[block, 0, 35, 0]));
            self.globals.extend(op(59, &[ptr, *v, UNIFORM]));
        }
        let decorations = decorations.concat();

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
                // An entry point may list its buffers, which are others now
                15 => {
                    let name = 3
                        + w[3..]
                            .iter()
                            .position(|x| x.to_le_bytes().contains(&0))
                            .ok_or("words: a name")?
                        + 1;
                    let mut n = w[..name].to_vec();
                    n.extend(w[name..].iter().filter(|v| !self.buffers.contains_key(v)));
                    n[0] = (n.len() as u32) << 16 | 15;
                    self.out.extend(n);
                },
                71 if self.buffers.contains_key(&w[1]) => {},
                // Layouts were the buffers'; what is left of their types is only ever in registers
                71 if matches!(w[2], 2 | 3 | 6 | 19..=23) && self.lower => {},
                72 if matches!(w[3], 4 | 5 | 7 | 19..=23 | 35) && self.lower => {},
                21 if w[2] < 32 => self.emit(21, &[w[1], 32, w[3]]),
                22 if w[2] < 32 => self.emit(22, &[w[1], 32]),
                43 if matches!(self.ty(w[1]), Ty::Float { width: 16 }) => {
                    let v = half_to_float(w[3] & 0xffff);
                    self.emit(43, &[w[1], w[2], v]);
                },
                59 if self.buffers.contains_key(&w[2]) => {},
                // Pointers to unsized arrays outside a buffer mean nothing now
                32 if matches!(w[2], STORAGE | UNIFORM) && self.lower => {},
                5 | 6 if self.buffers.contains_key(&w[1]) => {},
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
        self.write_signed_atomics();
        let body = std::mem::replace(&mut self.out, head);
        let globals = std::mem::take(&mut self.globals);
        self.out.extend(globals);
        self.out.extend(body);
        Ok(())
    }

    fn body(&mut self, w: &[u32]) -> Res<()> {
        let code = w[0] & 0xffff;
        match code {
            65 | 66 if self.is_place(w[3]) => {
                let at = self.walk(w[3], &w[4..])?;
                self.places.insert(w[2], at);
                return Ok(());
            },
            83 if self.buffers.contains_key(&w[3]) => {
                let same = self.buffers[&w[3]].clone();
                self.buffers.insert(w[2], same);
                return Ok(());
            },
            83 if self.is_place(w[3]) => {
                let at = self.walk(w[3], &[])?;
                self.places.insert(w[2], at);
                return Ok(());
            },
            61 if self.is_place(w[3]) => {
                let at = self.walk(w[3], &[])?;
                let v = self.load(at)?;
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            62 if self.is_place(w[1]) => {
                let at = self.walk(w[1], &[])?;
                return self.store(at, w[2]);
            },
            // A copy from one pointer to another
            63 if self.is_place(w[1]) || self.is_place(w[2]) => {
                let v = if self.is_place(w[2]) {
                    let at = self.walk(w[2], &[])?;
                    self.load(at)?
                } else {
                    let Ty::Pointer { to, .. } = self.ty(self.type_of[&w[2]]) else {
                        return Err("words: a copy from no pointer".into());
                    };
                    self.val(61, to, &[w[2]])
                };
                if self.is_place(w[1]) {
                    let at = self.walk(w[1], &[])?;
                    return self.store(at, v);
                }
                self.emit(62, &[w[1], v]);
                return Ok(());
            },
            // The length of the array at the end of a buffer
            68 if self.is_place(w[3]) => {
                let p = self.walk(w[3], &[])?;
                let Ty::Struct { members } = self.ty(p.ty) else {
                    return Err("words: a buffer's type".into());
                };
                let last = members[w[4] as usize];
                let stride = *self.array_stride.get(&last).ok_or("words: a stride")?;
                let from = self.offset.get(&(p.ty, w[4])).copied().unwrap_or(0);
                let (four, from, stride) = (self.u(4), self.u(from), self.u(stride));
                let n = self.val(68, self.uint, &[p.var, 0]);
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
                    if matches!(code, 236 | 238) {
                        let index = self.index(at).0;
                        let f = self.signed_atomic(at.var, code);
                        let v = if self.type_of[&w[6]] == self.uint {
                            w[6]
                        } else {
                            self.val(124, self.uint, &[w[6]])
                        };
                        let r = self.val(57, self.uint, &[f, index, v]);
                        self.type_of.insert(w[2], w[1]);
                        self.emit(124, &[w[1], w[2], r]);
                        return Ok(());
                    }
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
            57 if w[4..].iter().any(|a| self.is_place(*a)) => {
                return Err("words: a buffer's pointer given to a function".into())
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
        match code {
            149..=152 => return self.wide(w),
            116 | 139 | 156 | 157 => return self.exact(w),
            12 if w[3] == self.glsl && matches!(w[4], 51 | 52) => return self.frexp(w),
            // Of several truths: naga has it for one
            166 | 167 if self.parts(w[1]).1 > 1 => {
                let (a, b) = if code == 167 { (w[4], w[3]) } else { (w[3], w[4]) };
                self.type_of.insert(w[2], w[1]);
                self.emit(169, &[w[1], w[2], w[3], a, b]);
                return Ok(());
            },
            // One truth for more than one number
            169 if self.members(w[1]).is_some()
                || matches!(self.ty(w[1]), Ty::Matrix { .. })
                || self.parts(self.type_of[&w[3]]).1 != self.parts(w[1]).1 =>
            {
                let v = self.choose(w[3], w[4], w[5], w[1]);
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            // Normalizing one number
            12 if w[3] == self.glsl && w[4] == 69 && self.parts(w[1]).1 == 1 => {
                self.type_of.insert(w[2], w[1]);
                self.emit(12, &[w[1], w[2], self.glsl, 6, w[5]]);
                return Ok(());
            },
            12 if w[3] == self.glsl && matches!(w[4], 35 | 36) => return self.modf(w),
            // Some GPUs have it as no number for a large one, whose hyperbolic tangent is 1
            12 if w[3] == self.glsl && w[4] == 21 => {
                let n = self.parts(w[1]).1;
                let mut end = |v: f32| {
                    let c = self.constant(self.float, v.to_bits());
                    self.splat(c, self.float, n)
                };
                let (low, high) = (end(-20.0), end(20.0));
                let x = self.val(12, w[1], &[self.glsl, 43, w[5], low, high]);
                self.type_of.insert(w[2], w[1]);
                self.emit(12, &[w[1], w[2], self.glsl, 21, x]);
                return Ok(());
            },
            // Of vectors of one, which WGSL has not
            12 if w[3] == self.glsl && matches!(w[4], 70..=72) && self.parts(w[1]).1 == 1 => {
                let v = self.of_one(w);
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            // The outer product: a column for each number of the second vector
            147 => {
                let Ty::Matrix { column, n } = self.ty(w[1]) else {
                    return Err("words: an outer product's type".into());
                };
                let e = self.parts(column).0;
                let mut columns = vec![w[1], w[2]];
                for k in 0..n {
                    let b = self.val(81, e, &[w[4], k]);
                    columns.push(self.val(142, column, &[w[3], b]));
                }
                self.type_of.insert(w[2], w[1]);
                self.emit(80, &columns);
                return Ok(());
            },
            // Shared memory some of which is atomic is not read or written as a whole
            61 if self.shared_whole(w[3]).is_some() => {
                let v = self.gather(w[3], w[1]);
                self.type_of.insert(w[2], w[1]);
                self.emit(83, &[w[1], w[2], v]);
                return Ok(());
            },
            62 => {
                if let Some(t) = self.shared_whole(w[1]) {
                    self.scatter(w[1], t, w[2]);
                    return Ok(());
                }
            },
            _ => {},
        }
        if let Some((n, as_signed)) = self.signs(w)? {
            // The operation is of numbers of one kind; what the module has them as is another matter
            self.type_of.insert(w[2], w[1]);
            let (e, count) = self.parts(w[1]);
            let of = match (self.ty(e), as_signed) {
                (Ty::Int { .. }, Some(true)) => self.vector(self.int, count),
                (Ty::Int { .. }, Some(false)) => self.vector(self.uint, count),
                _ => w[1],
            };
            let raw = self.id();
            self.out.extend([w[0], of, raw]);
            self.out.extend(&n[3..]);
            let v = if of == w[1] { raw } else { self.val(124, w[1], &[raw]) };
            self.type_of.insert(v, w[1]);
            let v = self.fit(v, w[1]);
            self.emit(83, &[w[1], w[2], v]);
            return Ok(());
        }
        if has_result(code) {
            self.type_of.insert(w[2], w[1]);
        }
        match code {
            113 | 114 | 115 | 124 => {
                let mut v = self.convert(code, w[1], w[3])?;
                if code == 115 && self.towards_zero.contains(&w[2]) {
                    v = self.nearer_zero(v, w[1]);
                }
                self.emit(83, &[w[1], w[2], v]);
            },
            // Arithmetic whose result may not fit the small type it has
            126..=139 | 109 | 110 | 194..=200 if self.small_int(w[1]) => {
                let mut n = w.to_vec();
                n[2] = self.id();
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

    /// An operation on signed numbers, or on unsigned ones, with its operands as such; and which
    /// its result is.
    fn signs(&mut self, w: &[u32]) -> Res<Option<(Vec<u32>, Option<bool>)>> {
        const S: Option<bool> = Some(true);
        const U: Option<bool> = Some(false);
        // The operands to see to, from the first on, and the result
        let (first, operands, result): (usize, &[Option<bool>], Option<bool>) = match w[0] & 0xffff
        {
            126 => (3, &[S], S),
            134 | 137 => (3, &[U, U], U),
            135 | 138 => (3, &[S, S], S),
            194 => (3, &[U, U], U),
            195 => (3, &[S, U], S),
            202 => (3, &[S, U, U], S),
            203 => (3, &[U, U, U], U),
            205 => (3, &[U], U),
            172 | 174 | 176 | 178 => (3, &[U, U], None),
            173 | 175 | 177 | 179 => (3, &[S, S], None),
            12 if w[3] == self.glsl && self.glsl != 0 => match w[4] {
                5 | 7 => (5, &[S], S),
                38 | 41 => (5, &[U, U], U),
                39 | 42 => (5, &[S, S], S),
                44 => (5, &[U, U, U], U),
                45 => (5, &[S, S, S], S),
                // The lowest one bit: -1 for none
                73 => (5, &[S], S),
                74 => (5, &[S], S),
                75 => (5, &[U], U),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let mut n = w.to_vec();
        for (k, signed) in operands.iter().enumerate() {
            let (v, signed) = (w[first + k], *signed == S);
            let t = *self.type_of.get(&v).ok_or("words: a value of no type")?;
            let (e, count) = self.parts(t);
            let Ty::Int { signed: is, .. } = self.ty(e) else {
                continue;
            };
            let v = self.extend(v, signed);
            let to = self.vector(if signed { self.int } else { self.uint }, count);
            n[first + k] = if is == signed { v } else { self.val(124, to, &[v]) };
        }
        Ok(Some((n, result)))
    }

    /// The function for a signed atomic on a buffer, which is of unsigned words: WGSL has one only
    /// for signed words, so it is tried until no other invocation wrote meanwhile.
    fn signed_atomic(&mut self, var: u32, code: u32) -> u32 {
        if let Some(f) = self.signed_atomics.get(&(var, code)) {
            return *f;
        }
        let f = self.id();
        self.signed_atomics.insert((var, code), f);
        f
    }

    fn write_signed_atomics(&mut self) {
        if self.signed_atomics.is_empty() {
            return;
        }
        let (uint, int, truth) = (self.uint, self.int, self.booleans(1));
        let kind = self.global_type(33, &[uint, uint, uint], Ty::Other);
        let (device, zero) = (self.u(1), self.u(0));
        for ((var, code), f) in std::mem::take(&mut self.signed_atomics) {
            let (index, value) = (self.id(), self.id());
            let [start, head, body, next, end] = [(); 5].map(|()| self.id());
            self.emit(54, &[uint, f, 0, kind]);
            self.emit(55, &[uint, index]);
            self.emit(55, &[uint, value]);
            self.emit(248, &[start]);
            let ptr = self.val(65, self.word_ptr, &[var, zero, index]);
            let b = self.val(124, int, &[value]);
            self.emit(249, &[head]);
            self.emit(248, &[head]);
            let old = self.val(227, uint, &[ptr, device, zero]);
            let a = self.val(124, int, &[old]);
            let least = self.val(if code == 236 { 177 } else { 173 }, truth, &[a, b]);
            let new = self.val(169, uint, &[least, old, value]);
            let was = self.val(230, uint, &[ptr, device, zero, zero, new, old]);
            let done = self.val(170, truth, &[was, old]);
            self.emit(246, &[end, next, 0]);
            self.emit(250, &[done, end, body]);
            self.emit(248, &[body]);
            self.emit(249, &[next]);
            self.emit(248, &[next]);
            self.emit(249, &[head]);
            self.emit(248, &[end]);
            self.emit(254, &[old]);
            self.emit(56, &[]);
        }
    }

    /// `a` where `truth` holds and `b` elsewhere, of any type.
    fn choose(&mut self, truth: u32, a: u32, b: u32, t: u32) -> u32 {
        let members = match self.ty(t) {
            Ty::Matrix { column, n } => Some(vec![column; n as usize]),
            _ => self.members(t),
        };
        let Some(members) = members else {
            let (of, n) = (self.type_of[&truth], self.parts(t).1);
            let truth = if self.parts(of).1 == n { truth } else { self.splat(truth, of, n) };
            return self.val(169, t, &[truth, a, b]);
        };
        let mut parts = vec![];
        for (k, m) in members.into_iter().enumerate() {
            let (a, b) = (
                self.val(81, m, &[a, k as u32]),
                self.val(81, m, &[b, k as u32]),
            );
            parts.push(self.choose(truth, a, b, m));
        }
        self.val(80, t, &parts)
    }

    /// Facing forward, reflected or refracted, along a line.
    fn of_one(&mut self, w: &[u32]) -> u32 {
        let (t, truth) = (w[1], self.booleans(1));
        let (zero, one) = (self.constant(t, 0), self.constant(t, 1f32.to_bits()));
        match w[4] {
            70 => {
                let dot = self.val(133, t, &[w[7], w[6]]);
                let away = self.val(184, truth, &[dot, zero]);
                let other = self.val(127, t, &[w[5]]);
                self.val(169, t, &[away, w[5], other])
            },
            71 => {
                let dot = self.val(133, t, &[w[6], w[5]]);
                let twice = self.val(129, t, &[dot, dot]);
                let by = self.val(133, t, &[twice, w[6]]);
                self.val(131, t, &[w[5], by])
            },
            _ => {
                let (i, n, eta) = (w[5], w[6], w[7]);
                let dot = self.val(133, t, &[n, i]);
                let square = self.val(133, t, &[dot, dot]);
                let rest = self.val(131, t, &[one, square]);
                let etas = self.val(133, t, &[eta, eta]);
                let rest = self.val(133, t, &[etas, rest]);
                let k = self.val(131, t, &[one, rest]);
                let none = self.val(184, truth, &[k, zero]);
                let root = self.val(12, t, &[self.glsl, 31, k]);
                let by = self.val(133, t, &[eta, dot]);
                let by = self.val(129, t, &[by, root]);
                let by = self.val(133, t, &[by, n]);
                let v = self.val(133, t, &[eta, i]);
                let v = self.val(131, t, &[v, by]);
                self.val(169, t, &[none, zero, v])
            },
        }
    }

    /// The type of `n` truths.
    fn booleans(&mut self, n: u32) -> u32 {
        let bools = self.types.iter().filter(|(_, t)| matches!(t, Ty::Bool));
        let boolean = bools.map(|(i, _)| *i).min();
        let boolean = boolean.unwrap_or_else(|| self.global_type(20, &[], Ty::Bool));
        self.vector(boolean, n)
    }

    /// Operations that naga reads as others, or not at all, by way of the numbers' bits.
    fn exact(&mut self, w: &[u32]) -> Res<()> {
        let (code, x) = (w[0] & 0xffff, w[3]);
        let t = self.type_of[&x];
        let (e, n) = self.parts(t);
        let k = |s: &mut Self, ty: u32, v: u32| {
            let c = s.constant(ty, v);
            s.splat(c, ty, n)
        };
        let v = match code {
            // Whether it is no number, or an infinite one
            156 | 157 => {
                let ut = self.vector(self.uint, n);
                let bits = self.val(124, ut, &[x]);
                let (mask, infinity) = (
                    k(self, self.uint, 0x7fff_ffff),
                    k(self, self.uint, 0x7f80_0000),
                );
                let bits = self.val(199, ut, &[bits, mask]);
                self.val(if code == 156 { 172 } else { 170 }, w[1], &[bits, infinity])
            },
            // As a half float has it: too small a number is 0
            116 => {
                let mut all = vec![];
                for i in 0..n {
                    let c = if n == 1 { x } else { self.val(81, e, &[x, i]) };
                    let bits = self.val(124, self.uint, &[c]);
                    let (mask, sign) = (self.u(0x7fff_ffff), self.u(0x8000_0000));
                    let size = self.val(199, self.uint, &[bits, mask]);
                    let sign = self.val(199, self.uint, &[bits, sign]);
                    let zero = self.val(124, self.float, &[sign]);
                    let two = self.val(80, self.vec2, &[c, zero]);
                    let half = self.val(12, self.uint, &[self.glsl, 58, two]);
                    let two = self.val(12, self.vec2, &[self.glsl, 62, half]);
                    let v = self.val(81, self.float, &[two, 0]);
                    let (truth, least) = (self.booleans(1), self.u(0x3880_0000));
                    let small = self.val(176, truth, &[size, least]);
                    all.push(self.val(169, self.float, &[small, zero, v]));
                }
                if n == 1 {
                    all[0]
                } else {
                    self.val(80, t, &all)
                }
            },
            // The remainder with the divisor's sign, where naga goes by way of floats
            _ => {
                let it = self.vector(self.int, n);
                let signed =
                    |s: &mut Self, v: u32| if e == s.int { v } else { s.val(124, it, &[v]) };
                let (a, b) = (signed(self, x), signed(self, w[4]));
                let bt = self.booleans(n);
                let zero = k(self, self.int, 0);
                let rest = self.val(138, it, &[a, b]);
                let some = self.val(171, bt, &[rest, zero]);
                let signs = self.val(198, it, &[rest, b]);
                let differ = self.val(177, bt, &[signs, zero]);
                let both = self.val(169, bt, &[some, differ, some]);
                let more = self.val(128, it, &[rest, b]);
                let v = self.val(169, it, &[both, more, rest]);
                if self.type_of[&v] == w[1] {
                    v
                } else {
                    self.val(124, w[1], &[v])
                }
            },
        };
        self.type_of.insert(w[2], w[1]);
        self.emit(83, &[w[1], w[2], v]);
        Ok(())
    }

    /// The structure or array a pointer into shared memory is to, where there are atomics.
    fn shared_whole(&self, pointer: u32) -> Option<u32> {
        let t = self.type_of.get(&pointer).filter(|_| self.atomics)?;
        match self.ty(*t) {
            Ty::Pointer { to, class: SHARED } => self.members(to).map(|_| to),
            _ => None,
        }
    }
    fn members(&self, t: u32) -> Option<Vec<u32>> {
        match self.ty(t) {
            Ty::Struct { members } => Some(members),
            Ty::Array { of, n } => Some(vec![of; n as usize]),
            _ => None,
        }
    }
    fn part_of(&mut self, pointer: u32, k: usize, t: u32) -> u32 {
        let (to, k) = (self.pointer(SHARED, t), self.u(k as u32));
        self.val(65, to, &[pointer, k])
    }
    fn gather(&mut self, pointer: u32, t: u32) -> u32 {
        let Some(members) = self.members(t) else {
            return self.val(61, t, &[pointer]);
        };
        let mut parts = vec![];
        for (k, m) in members.into_iter().enumerate() {
            let p = self.part_of(pointer, k, m);
            parts.push(self.gather(p, m));
        }
        self.val(80, t, &parts)
    }
    fn scatter(&mut self, pointer: u32, t: u32, v: u32) {
        let Some(members) = self.members(t) else {
            return self.emit(62, &[pointer, v]);
        };
        for (k, m) in members.into_iter().enumerate() {
            let p = self.part_of(pointer, k, m);
            let v = self.val(81, m, &[v, k as u32]);
            self.scatter(p, m, v);
        }
    }

    /// A float as a fraction, from a half up to 1, and a power of 2: as a structure, or the power
    /// through a pointer.
    fn frexp(&mut self, w: &[u32]) -> Res<()> {
        let x = w[5];
        let t = self.type_of[&x];
        let (_, n) = self.parts(t);
        let (ut, bt) = (self.vector(self.uint, n), self.booleans(n));
        let k = |s: &mut Self, v: u32| {
            let c = s.u(v);
            s.splat(c, s.uint, n)
        };
        let bits = self.val(124, ut, &[x]);
        let (s23, ones) = (k(self, 23), k(self, 255));
        let e = self.val(194, ut, &[bits, s23]);
        let e = self.val(199, ut, &[e, ones]);
        // 0, and what is not finite, are their own fraction
        let (keep, half) = (k(self, 0x807f_ffff), k(self, 0x3f00_0000));
        let f = self.val(199, ut, &[bits, keep]);
        let f = self.val(197, ut, &[f, half]);
        let f = self.val(124, t, &[f]);
        let (one, last, bias, zero) = (k(self, 1), k(self, 253), k(self, 126), k(self, 0));
        let from_one = self.val(130, ut, &[e, one]);
        let normal = self.val(178, bt, &[from_one, last]);
        let f = self.val(169, t, &[normal, f, x]);
        let e = self.val(130, ut, &[e, bias]);
        let e = self.val(169, ut, &[normal, e, zero]);
        self.type_of.insert(w[2], w[1]);
        let to = match self.ty(w[1]) {
            Ty::Struct { members } => members[1],
            _ => match self.ty(self.type_of[&w[6]]) {
                Ty::Pointer { to, .. } => to,
                _ => return Err("words: frexp's pointer".into()),
            },
        };
        let e = if to == ut { e } else { self.val(124, to, &[e]) };
        if w[4] == 52 {
            self.emit(80, &[w[1], w[2], f, e]);
            return Ok(());
        }
        self.emit(83, &[w[1], w[2], f]);
        if self.is_place(w[6]) {
            let at = self.walk(w[6], &[])?;
            return self.store(at, e);
        }
        self.emit(62, &[w[6], e]);
        Ok(())
    }

    /// A float's fraction and its whole part: as a structure, or the whole through a pointer.
    fn modf(&mut self, w: &[u32]) -> Res<()> {
        let x = w[5];
        let t = self.type_of[&x];
        let n = self.parts(t).1;
        let whole = self.val(12, t, &[self.glsl, 3, x]);
        let rest = self.val(131, t, &[x, whole]);
        // (Nothing is left of an infinite one)
        let (bt, zero) = (self.booleans(n), self.constant(self.float, 0));
        let zero = self.splat(zero, self.float, n);
        let same = self.val(180, bt, &[x, whole]);
        let rest = self.val(169, t, &[same, zero, rest]);
        self.type_of.insert(w[2], w[1]);
        if w[4] == 36 {
            self.emit(80, &[w[1], w[2], rest, whole]);
            return Ok(());
        }
        self.emit(83, &[w[1], w[2], rest]);
        if self.is_place(w[6]) {
            let at = self.walk(w[6], &[])?;
            return self.store(at, whole);
        }
        self.emit(62, &[w[6], whole]);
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
        let width = self.size(e)? * 8;
        if width < 32 {
            // The whole of it fits a word
            let (x, y) = (self.extend(a, code == 152), self.extend(b, code == 152));
            let mut bits = |v: u32| if e == self.uint { v } else { self.val(124, ut, &[v]) };
            let (x, y) = (bits(x), bits(y));
            let does = match code {
                149 => 128,
                150 => 130,
                _ => 132,
            };
            let all = self.val(does, ut, &[x, y]);
            let by = k(self, width);
            let mut high = self.val(194, ut, &[all, by]);
            if code == 150 {
                let one = k(self, 1);
                high = self.val(199, ut, &[high, one]);
            }
            let (low, high) = (self.val(124, t, &[all]), self.val(124, t, &[high]));
            let (low, high) = (self.fit(low, t), self.fit(high, t));
            self.type_of.insert(w[2], w[1]);
            self.emit(80, &[w[1], w[2], low, high]);
            return Ok(());
        }
        let (low, high) = match code {
            149 | 150 => {
                let r = self.val(if code == 149 { 128 } else { 130 }, ut, &[x, y]);
                let bt = self.booleans(n);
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
                        let it = self.vector(self.int, n);
                        let m = self.val(124, it, &[p]);
                        let m = self.val(195, it, &[m, s31]);
                        let m = self.val(124, ut, &[m]);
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
            let of = self.vector(self.int, n);
            let up = self.val(196, t, &[v, by]);
            let up = if e == self.int { up } else { self.val(124, of, &[up]) };
            let down = self.val(195, of, &[up, by]);
            self.val(124, t, &[down])
        } else {
            let mask = self.constant(e, (1 << width) - 1);
            let mask = self.splat(mask, e, n);
            self.val(199, t, &[v, mask])
        }
    }

    /// Floats as half floats have them, rounded towards zero: packing rounds to the nearest.
    fn nearer_zero(&mut self, v: u32, t: u32) -> u32 {
        let (e, n) = self.parts(t);
        if !matches!(self.ty(e), Ty::Float { width: 16 }) {
            return v;
        }
        let (mask, one, truth) = (self.u(0x7fff_ffff), self.u(1), self.booleans(1));
        let mut parts = vec![];
        for k in 0..n {
            let x = if n == 1 { v } else { self.val(81, e, &[v, k]) };
            let half = self.as_word(x, e);
            let near = self.of_word(half, e);
            let size = [near, x].map(|v| {
                let bits = self.val(124, self.uint, &[v]);
                self.val(199, self.uint, &[bits, mask])
            });
            let past = self.val(172, truth, &size);
            let less = self.val(130, self.uint, &[half, one]);
            let half = self.val(169, self.uint, &[past, less, half]);
            parts.push(self.of_word(half, e));
        }
        if n == 1 {
            parts[0]
        } else {
            self.val(80, t, &parts)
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

    /// Whether a pointer is into a buffer.
    fn is_place(&self, v: u32) -> bool {
        self.places.contains_key(&v) || self.buffers.contains_key(&v)
    }

    /// The place `path` leads to from a pointer into a buffer.
    fn walk(&mut self, base: u32, path: &[u32]) -> Res<Place> {
        let mut path = path;
        let mut p = match self.places.get(&base) {
            Some(p) => *p,
            None => {
                let b = &self.buffers[&base];
                let mut k = 0;
                if b.array {
                    let (i, rest) = path.split_first().ok_or("words: an array of buffers")?;
                    k = *self
                        .constants
                        .get(i)
                        .ok_or("words: a buffer chosen at run time")?;
                    path = rest;
                }
                let var = *b.vars.get(k as usize).ok_or("words: no such buffer")?;
                Place {
                    var,
                    words: None,
                    bytes: None,
                    at: 0,
                    ty: b.ty,
                    stride: 0,
                    by_rows: false,
                    gap: 0,
                }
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
                    p.stride = self.matrix_stride.get(&(p.ty, k)).copied().unwrap_or(0);
                    p.by_rows = self.by_rows.contains(&(p.ty, k));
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
                    let (by, gap) = self.columns(&p, column)?;
                    self.step(&mut p, *i, by);
                    p.gap = gap;
                    p.ty = column;
                },
                Ty::Vector { of, .. } => {
                    let s = if p.gap > 0 { p.gap } else { self.size(of)? };
                    self.step(&mut p, *i, s);
                    p.ty = of;
                },
                t => return Err(format!("words: into {t:?}")),
            }
        }
        Ok(p)
    }

    /// Bytes from one column of a matrix to the next, and between a column's components if they are
    /// not side by side.
    fn columns(&self, p: &Place, column: u32) -> Res<(u32, u32)> {
        Ok(if p.by_rows { (self.size(self.parts(column).0)?, p.stride) } else { (p.stride, 0) })
    }

    fn size(&self, t: u32) -> Res<u32> {
        match self.ty(t) {
            Ty::Int { width, .. } | Ty::Float { width } => Ok(width / 8),
            t => Err(format!("words: the size of {t:?}")),
        }
    }

    /// Which word of its buffer a place is in, and how many bits into it, known or not
    fn index(&mut self, p: Place) -> (u32, Result<u32, u32>) {
        match p.bytes {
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
        }
    }

    /// The pointer to the word a place is in, and how many bits into it
    fn word(&mut self, p: Place) -> Res<(u32, Result<u32, u32>)> {
        let (index, shift) = self.index(p);
        let zero = self.u(0);
        let ptr = if self.uniform.contains(&p.var) {
            let (two, three) = (self.u(2), self.u(3));
            let row = self.val(194, self.uint, &[index, two]);
            let column = self.val(199, self.uint, &[index, three]);
            self.val(65, self.uniform_ptr, &[p.var, zero, row, column])
        } else {
            self.val(65, self.word_ptr, &[p.var, zero, index])
        };
        Ok((ptr, shift))
    }

    /// The pieces of a compound place, or none for a scalar
    fn pieces(&mut self, p: Place) -> Res<Option<Vec<Place>>> {
        let mut v = vec![];
        match self.ty(p.ty) {
            Ty::Vector { of, n } => {
                let s = if p.gap > 0 { p.gap } else { self.size(of)? };
                for k in 0..n {
                    v.push(Place {
                        at: p.at.wrapping_add(k * s),
                        ty: of,
                        ..p
                    });
                }
            },
            Ty::Matrix { column, n } => {
                let (by, gap) = self.columns(&p, column)?;
                for k in 0..n {
                    v.push(Place {
                        at: p.at.wrapping_add(k * by),
                        ty: column,
                        gap,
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
                        by_rows: self.by_rows.contains(&(p.ty, k)),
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
