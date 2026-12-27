//! A minimal WebAssembly binary emitter for JIT-compiled blocks.
//!
//! Each block becomes a module importing the main module's memory and a few
//! helper functions, exporting one function `f: (pc: i64) -> i32`.

/// Value types.
pub const I32: u8 = 0x7f;
pub const I64: u8 = 0x7e;

/// Block types.
pub const EMPTY: u8 = 0x40;

/// 0xfc-prefixed opcode of `Code::f64_fma`: past every one WebAssembly defines.
pub const FMA_F64: u64 = 0x7f;

pub fn leb_u(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn leb_s(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
        if done {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub(crate) fn name(out: &mut Vec<u8>, s: &str) {
    leb_u(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

pub(crate) fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    leb_u(out, body.len() as u64);
    out.extend_from_slice(body);
}

/// A function signature.
#[derive(Clone, PartialEq, Eq)]
pub struct FuncType {
    pub params: Vec<u8>,
    pub results: Vec<u8>,
}

/// An imported helper function.
pub struct Import {
    pub name: &'static str,
    pub ty: FuncType,
}

/// Function body builder.
#[derive(Default)]
pub struct Code {
    pub b: Vec<u8>,
    /// Branches that nearly always go one way: where in `b`, and whether the `if` is taken.
    pub hints: Vec<(usize, bool)>,
    /// The blocks, loops and ifs open here.
    pub depth: u32,
}

impl Code {
    pub fn new() -> Code {
        Code::default()
    }

    // control
    pub fn block(&mut self, ty: u8) {
        self.depth += 1;
        self.b.push(0x02);
        self.b.push(ty);
    }
    pub fn loop_(&mut self, ty: u8) {
        self.depth += 1;
        self.b.push(0x03);
        self.b.push(ty);
    }
    pub fn if_(&mut self, ty: u8) {
        self.depth += 1;
        self.b.push(0x04);
        self.b.push(ty);
    }
    /// An `if` that is nearly always (`likely`) or hardly ever taken.
    pub fn if_hint(&mut self, ty: u8, likely: bool) {
        self.hints.push((self.b.len(), likely));
        self.if_(ty);
    }
    pub fn else_(&mut self) {
        self.b.push(0x05);
    }
    pub fn br(&mut self, depth: u32) {
        self.b.push(0x0c);
        leb_u(&mut self.b, depth as u64);
    }
    /// Leave this function for the one in the table at the i32 on the stack, of type `ty`, with the
    /// arguments under it. The native JIT takes a function's address (i64) there.
    pub fn return_call_indirect(&mut self, ty: u32) {
        self.b.push(0x13);
        leb_u(&mut self.b, ty as u64);
        self.b.push(0);
    }
    pub fn end(&mut self) {
        self.depth -= 1;
        self.b.push(0x0b);
    }
    pub fn br_if(&mut self, depth: u32) {
        self.b.push(0x0d);
        leb_u(&mut self.b, depth as u64);
    }
    pub fn br_table(&mut self, targets: &[u32], default: u32) {
        self.b.push(0x0e);
        leb_u(&mut self.b, targets.len() as u64);
        for &t in targets {
            leb_u(&mut self.b, t as u64);
        }
        leb_u(&mut self.b, default as u64);
    }
    pub fn ret(&mut self) {
        self.b.push(0x0f);
    }
    pub fn call(&mut self, func: u32) {
        self.b.push(0x10);
        leb_u(&mut self.b, func as u64);
    }
    pub fn drop_(&mut self) {
        self.b.push(0x1a);
    }
    /// atomic.fence (threads proposal)
    pub fn atomic_fence(&mut self) {
        self.b.extend_from_slice(&[0xfe, 0x03, 0x00]);
    }
    /// A vector instruction (0xfd prefix) without immediates.
    pub fn simd(&mut self, op: u32) {
        self.b.push(0xfd);
        leb_u(&mut self.b, op as u64);
    }
    pub fn simd_lane(&mut self, op: u32, lane: u8) {
        self.simd(op);
        self.b.push(lane);
    }
    pub fn v128c(&mut self, v: u128) {
        self.simd(0x0c);
        self.b.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i8x16_shuffle(&mut self, lanes: [u8; 16]) {
        self.simd(0x0d);
        self.b.extend_from_slice(&lanes);
    }
    fn simd_mem(&mut self, op: u32, align: u32, off: u64) {
        self.simd(op);
        leb_u(&mut self.b, align as u64);
        leb_u(&mut self.b, off);
    }
    pub fn v128_load(&mut self, off: u64) {
        self.simd_mem(0x00, 3, off)
    }
    pub fn v128_load64_zero(&mut self, off: u64) {
        self.simd_mem(0x5d, 0, off)
    }
    pub fn v128_store(&mut self, off: u64) {
        self.simd_mem(0x0b, 3, off)
    }
    /// 1 << `size` bytes, in every lane of that size
    pub fn v128_load_splat(&mut self, size: u32, off: u64) {
        self.simd_mem(0x07 + size, 0, off)
    }
    /// 1 << `size` bytes into, or out of, a lane of the vector on the stack
    pub fn v128_load_lane(&mut self, size: u32, lane: u8, off: u64) {
        self.simd_mem(0x54 + size, 0, off);
        self.b.push(lane);
    }
    pub fn v128_store_lane(&mut self, size: u32, lane: u8, off: u64) {
        self.simd_mem(0x58 + size, 0, off);
        self.b.push(lane);
    }
    pub fn select(&mut self) {
        self.b.push(0x1b);
    }

    // locals
    pub fn get(&mut self, l: u32) {
        self.b.push(0x20);
        leb_u(&mut self.b, l as u64);
    }
    pub fn set(&mut self, l: u32) {
        self.b.push(0x21);
        leb_u(&mut self.b, l as u64);
    }
    pub fn tee(&mut self, l: u32) {
        self.b.push(0x22);
        leb_u(&mut self.b, l as u64);
    }

    // memory: `addr` is the static offset; the dynamic address is on the stack. Offsets are
    // linear-memory addresses in the browser and host addresses natively (see `native`).
    fn mem(&mut self, op: u8, align: u32, offset: u64) {
        self.b.push(op);
        leb_u(&mut self.b, align as u64);
        leb_u(&mut self.b, offset);
    }
    pub fn i32_load(&mut self, off: u64) {
        self.mem(0x28, 2, off)
    }
    pub fn i64_load(&mut self, off: u64) {
        self.mem(0x29, 3, off)
    }
    pub fn i32_load8_u(&mut self, off: u64) {
        self.mem(0x2d, 0, off)
    }
    pub fn i64_load8_u(&mut self, off: u64) {
        self.mem(0x31, 0, off)
    }
    pub fn i64_load16_u(&mut self, off: u64) {
        self.mem(0x33, 1, off)
    }
    pub fn i64_load32_u(&mut self, off: u64) {
        self.mem(0x35, 2, off)
    }
    pub fn i64_store(&mut self, off: u64) {
        self.mem(0x37, 3, off)
    }
    pub fn i32_clz(&mut self) {
        self.op(0x67)
    }
    pub fn i32_store8(&mut self, off: u64) {
        self.mem(0x3a, 0, off)
    }
    pub fn i64_store8(&mut self, off: u64) {
        self.mem(0x3c, 0, off)
    }
    pub fn i64_store16(&mut self, off: u64) {
        self.mem(0x3d, 1, off)
    }
    pub fn i64_store32(&mut self, off: u64) {
        self.mem(0x3e, 2, off)
    }

    // constants
    pub fn i32c(&mut self, v: i32) {
        self.b.push(0x41);
        leb_s(&mut self.b, v as i64);
    }
    pub fn i64c(&mut self, v: i64) {
        self.b.push(0x42);
        leb_s(&mut self.b, v);
    }

    fn op(&mut self, o: u8) {
        self.b.push(o);
    }

    // i32 ops
    pub fn i32_eqz(&mut self) {
        self.op(0x45)
    }
    pub fn i32_eq(&mut self) {
        self.op(0x46)
    }
    pub fn i32_add(&mut self) {
        self.op(0x6a)
    }
    pub fn i32_sub(&mut self) {
        self.op(0x6b)
    }
    pub fn i32_and(&mut self) {
        self.op(0x71)
    }
    pub fn i32_or(&mut self) {
        self.op(0x72)
    }
    pub fn i32_shl(&mut self) {
        self.op(0x74)
    }
    pub fn i32_shr_u(&mut self) {
        self.op(0x76)
    }

    // i64 ops
    pub fn i64_eqz(&mut self) {
        self.op(0x50)
    }
    pub fn i64_eq(&mut self) {
        self.op(0x51)
    }
    pub fn i64_ne(&mut self) {
        self.op(0x52)
    }
    pub fn i64_lt_s(&mut self) {
        self.op(0x53)
    }
    pub fn i64_lt_u(&mut self) {
        self.op(0x54)
    }
    pub fn i64_gt_s(&mut self) {
        self.op(0x55)
    }
    pub fn i64_gt_u(&mut self) {
        self.op(0x56)
    }
    pub fn i64_le_u(&mut self) {
        self.op(0x58)
    }
    pub fn i64_ge_s(&mut self) {
        self.op(0x59)
    }
    pub fn i64_ge_u(&mut self) {
        self.op(0x5a)
    }
    pub fn i64_clz(&mut self) {
        self.op(0x79)
    }
    pub fn i64_add(&mut self) {
        self.op(0x7c)
    }
    pub fn i64_sub(&mut self) {
        self.op(0x7d)
    }
    pub fn i64_mul(&mut self) {
        self.op(0x7e)
    }
    pub fn i64_div_s(&mut self) {
        self.op(0x7f)
    }
    pub fn i64_div_u(&mut self) {
        self.op(0x80)
    }
    pub fn i64_and(&mut self) {
        self.op(0x83)
    }
    pub fn i64_or(&mut self) {
        self.op(0x84)
    }
    pub fn i64_xor(&mut self) {
        self.op(0x85)
    }
    pub fn i64_shl(&mut self) {
        self.op(0x86)
    }
    pub fn i64_shr_s(&mut self) {
        self.op(0x87)
    }
    pub fn i64_shr_u(&mut self) {
        self.op(0x88)
    }
    pub fn i64_rotr(&mut self) {
        self.op(0x8a)
    }

    // conversions
    pub fn i32_wrap_i64(&mut self) {
        self.op(0xa7)
    }
    pub fn i64_extend_i32_u(&mut self) {
        self.op(0xad)
    }
    pub fn i64_extend8_s(&mut self) {
        self.op(0xc2)
    }
    pub fn i64_extend16_s(&mut self) {
        self.op(0xc3)
    }
    pub fn i64_extend32_s(&mut self) {
        self.op(0xc4)
    }
}

/// The index of a compiled function's own type in its module.
pub const BLOCK_TYPE: u32 = 0;

/// Assemble a module: `imports` are functions 0..n, the body is function n,
/// exported as "f" with signature (i64) -> i32. Locals beyond the parameter
/// are given as (count, type) runs. `shared`: the imported memory is the
/// threaded build's shared memory (max 4 GiB). `link`: it imports the function table too, for
/// `Code::return_call_indirect`.
pub fn module(
    imports: &[Import],
    locals: &[(u32, u8)],
    code: &Code,
    shared: bool,
    link: bool,
    hints: bool,
) -> Vec<u8> {
    let mut types: Vec<FuncType> = Vec::new();
    let mut type_of = |t: &FuncType| -> u32 {
        if let Some(i) = types.iter().position(|x| x == t) {
            i as u32
        } else {
            types.push(t.clone());
            (types.len() - 1) as u32
        }
    };
    let main_type = type_of(&FuncType {
        params: vec![I64],
        results: vec![I32],
    });
    debug_assert_eq!(main_type, BLOCK_TYPE);
    let import_types: Vec<u32> = imports.iter().map(|i| type_of(&i.ty)).collect();

    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    let mut s = Vec::new();
    leb_u(&mut s, types.len() as u64);
    for t in &types {
        s.push(0x60);
        leb_u(&mut s, t.params.len() as u64);
        s.extend_from_slice(&t.params);
        leb_u(&mut s, t.results.len() as u64);
        s.extend_from_slice(&t.results);
    }
    section(&mut out, 1, &s);

    let mut s = Vec::new();
    leb_u(&mut s, imports.len() as u64 + 1 + link as u64);
    name(&mut s, "e");
    name(&mut s, "m");
    s.push(0x02); // memory
    if shared {
        s.push(0x03); // limits: min and max, shared
        leb_u(&mut s, 1);
        leb_u(&mut s, 65536);
    } else {
        s.push(0x00); // limits: min only
        leb_u(&mut s, 1);
    }
    if link {
        name(&mut s, "e");
        name(&mut s, "t");
        s.extend_from_slice(&[0x01, 0x70, 0x00, 0x00]); // funcref table, min 0
    }
    for (imp, &t) in imports.iter().zip(&import_types) {
        name(&mut s, "e");
        name(&mut s, imp.name);
        s.push(0x00); // function
        leb_u(&mut s, t as u64);
    }
    section(&mut out, 2, &s);

    let mut s = Vec::new();
    leb_u(&mut s, 1);
    leb_u(&mut s, main_type as u64);
    section(&mut out, 3, &s);

    let mut s = Vec::new();
    leb_u(&mut s, 1);
    name(&mut s, "f");
    s.push(0x00);
    leb_u(&mut s, imports.len() as u64);
    section(&mut out, 7, &s);

    let mut body = Vec::new();
    leb_u(&mut body, locals.len() as u64);
    for &(n, t) in locals {
        leb_u(&mut body, n as u64);
        body.push(t);
    }
    if hints && !code.hints.is_empty() {
        let mut s = Vec::new();
        name(&mut s, "metadata.code.branch_hint");
        leb_u(&mut s, 1);
        leb_u(&mut s, imports.len() as u64);
        leb_u(&mut s, code.hints.len() as u64);
        for &(at, likely) in &code.hints {
            leb_u(&mut s, (body.len() + at) as u64);
            leb_u(&mut s, 1);
            s.push(likely as u8);
        }
        section(&mut out, 0, &s);
    }
    body.extend_from_slice(&code.b);
    body.push(0x0b);
    let mut s = Vec::new();
    leb_u(&mut s, 1);
    leb_u(&mut s, body.len() as u64);
    s.extend_from_slice(&body);
    section(&mut out, 10, &s);
    out
}

/// Floating-point operations (scalar f32/f64 on the stack; values in locals stay i64 bits).
impl Code {
    // Float to integer, saturating (0xfc prefix): never traps, as the trapping forms would
    // natively (a trap in compiled code ends the process)
    pub fn i64_trunc_sat_f32_s(&mut self) {
        self.op(0xfc);
        leb_u(&mut self.b, 4);
    }
    pub fn i64_trunc_sat_f32_u(&mut self) {
        self.op(0xfc);
        leb_u(&mut self.b, 5);
    }
    pub fn i64_trunc_sat_f64_s(&mut self) {
        self.op(0xfc);
        leb_u(&mut self.b, 6);
    }
    pub fn i64_trunc_sat_f64_u(&mut self) {
        self.op(0xfc);
        leb_u(&mut self.b, 7);
    }
    pub fn f32_eq(&mut self) {
        self.op(0x5b)
    }
    pub fn f32_ne(&mut self) {
        self.op(0x5c)
    }
    pub fn f32_lt(&mut self) {
        self.op(0x5d)
    }
    pub fn f32_ge(&mut self) {
        self.op(0x60)
    }
    pub fn f64_eq(&mut self) {
        self.op(0x61)
    }
    pub fn f64_ne(&mut self) {
        self.op(0x62)
    }
    pub fn f64_lt(&mut self) {
        self.op(0x63)
    }
    pub fn f64_ge(&mut self) {
        self.op(0x66)
    }
    pub fn f32_neg(&mut self) {
        self.op(0x8c)
    }
    pub fn f32_trunc(&mut self) {
        self.op(0x8f)
    }
    pub fn f64_sqrt(&mut self) {
        self.b.push(0x9f);
    }
    pub fn f32_sqrt(&mut self) {
        self.op(0x91)
    }
    pub fn f32_add(&mut self) {
        self.op(0x92)
    }
    pub fn f32_sub(&mut self) {
        self.op(0x93)
    }
    pub fn f32_div(&mut self) {
        self.op(0x95)
    }
    pub fn f64_neg(&mut self) {
        self.op(0x9a)
    }
    pub fn f64_trunc(&mut self) {
        self.op(0x9d)
    }
    pub fn f64_add(&mut self) {
        self.op(0xa0)
    }
    pub fn f64_sub(&mut self) {
        self.op(0xa1)
    }
    pub fn f64_mul(&mut self) {
        self.op(0xa2)
    }
    pub fn f64_div(&mut self) {
        self.op(0xa3)
    }
    /// x * y + z rounded once (x, y, z pushed in that order). Not WebAssembly: an extension only
    /// the native JIT reads, so `gen` emits it only for code compiled there (`Gen::fma`).
    pub fn f64_fma(&mut self) {
        self.op(0xfc);
        leb_u(&mut self.b, FMA_F64);
    }
    pub fn f32_convert_i64_s(&mut self) {
        self.op(0xb4)
    }
    pub fn f32_convert_i64_u(&mut self) {
        self.op(0xb5)
    }
    pub fn f32_demote_f64(&mut self) {
        self.op(0xb6)
    }
    pub fn f64_convert_i64_s(&mut self) {
        self.op(0xb9)
    }
    pub fn f64_convert_i64_u(&mut self) {
        self.op(0xba)
    }
    pub fn f64_promote_f32(&mut self) {
        self.op(0xbb)
    }
    pub fn i32_reinterpret_f32(&mut self) {
        self.op(0xbc)
    }
    pub fn i64_reinterpret_f64(&mut self) {
        self.op(0xbd)
    }
    pub fn f32_reinterpret_i32(&mut self) {
        self.op(0xbe)
    }
    pub fn f64_reinterpret_i64(&mut self) {
        self.op(0xbf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb() {
        let mut v = Vec::new();
        leb_s(&mut v, -1);
        assert_eq!(v, [0x7f]);
        v.clear();
        leb_s(&mut v, 64);
        assert_eq!(v, [0xc0, 0x00]);
        v.clear();
        leb_u(&mut v, 624485);
        assert_eq!(v, [0xe5, 0x8e, 0x26]);
    }

    #[test]
    fn minimal_module_is_well_formed() {
        let mut c = Code::new();
        c.i32c(7);
        let m = module(&[], &[], &c, false, false, true);
        assert_eq!(&m[0..4], b"\0asm");
    }

    /// The hint names the `if` by its offset in the function's body, its locals included.
    #[test]
    fn a_branch_hint_is_at_the_offset_of_its_if() {
        let mut c = Code::new();
        c.i32c(1);
        c.if_hint(EMPTY, false);
        c.end();
        c.i32c(7);
        let locals = [(8, I64), (5, I32)];
        // one function, number 0, one hint: at 5 (the locals) + 2 (i32.const 1), of one byte, 0: unlikely
        let mut section = b"metadata.code.branch_hint".to_vec();
        section.extend_from_slice(&[1, 0, 1, 7, 1, 0]);
        let find = |m: &[u8]| m.windows(section.len()).position(|w| w == section);
        let m = module(&[], &locals, &c, false, false, true);
        let at = find(&m).expect("no hints");
        // The body: its size, then what the offset counts from
        let body = m.windows(5).position(|w| w == [2, 8, I64, 5, I32]).unwrap();
        assert_eq!(m[body + 7], 0x04);
        assert!(at < body, "the hints go before the code");
        assert!(find(&module(&[], &locals, &c, false, false, false)).is_none());
    }
}
