//! SIMD instructions as WebAssembly's own (`Options::simd`), for the browser: a whole register at a time where
//! `simd.rs` has two halves in general registers. What WebAssembly has no instruction for, and is common, is a
//! function of armless's (`H_CRYPTO`); the rest is `simd.rs`'s or the interpreter's.

use super::*;

/// WebAssembly's vector instructions (after the 0xfd prefix), those of lanes of 8, 16, 32 and 64 bits.
/// 0: there is none.
type ByLane = [u32; 4];
const EQ: ByLane = [0x23, 0x2d, 0x37, 0xd6];
const GT_S: ByLane = [0x27, 0x31, 0x3b, 0xd9];
const GT_U: ByLane = [0x28, 0x32, 0x3c, 0];
const LE_S: ByLane = [0x29, 0x33, 0x3d, 0xda];
const LT_S: ByLane = [0x25, 0x2f, 0x39, 0xd8];
const GE_S: ByLane = [0x2b, 0x35, 0x3f, 0xdb];
const GE_U: ByLane = [0x2c, 0x36, 0x40, 0];
const ABS: ByLane = [0x60, 0x80, 0xa0, 0xc0];
const NEG: ByLane = [0x61, 0x81, 0xa1, 0xc1];
const SHL: ByLane = [0x6b, 0x8b, 0xab, 0xcb];
const SHR_S: ByLane = [0x6c, 0x8c, 0xac, 0xcc];
const SHR_U: ByLane = [0x6d, 0x8d, 0xad, 0xcd];
const ADD: ByLane = [0x6e, 0x8e, 0xae, 0xce];
const SUB: ByLane = [0x71, 0x91, 0xb1, 0xd1];
const MUL: ByLane = [0, 0x95, 0xb5, 0xd5];
const MIN_S: ByLane = [0x76, 0x96, 0xb6, 0];
const MIN_U: ByLane = [0x77, 0x97, 0xb7, 0];
const MAX_S: ByLane = [0x78, 0x98, 0xb8, 0];
const MAX_U: ByLane = [0x79, 0x99, 0xb9, 0];
const SPLAT: ByLane = [0x0f, 0x10, 0x11, 0x12];
const REPLACE: ByLane = [0x17, 0x1a, 0x1c, 0x1e];
/// The low half's lanes widened, signed; then the high half's, and both unsigned.
const EXTEND: ByLane = [0x87, 0xa7, 0xc7, 0];
/// Widened and multiplied, in the same order.
const EXTMUL: ByLane = [0x9c, 0xbc, 0xdc, 0];
const NOT: u32 = 0x4d;
const AND: u32 = 0x4e;
/// a & !b
const ANDNOT: u32 = 0x4f;
const OR: u32 = 0x50;
const XOR: u32 = 0x51;
/// (a & c) | (b & !c)
const BITSELECT: u32 = 0x52;
const SWIZZLE: u32 = 0x0e;
const POPCNT: u32 = 0x62;
/// Adjacent bytes added as 16 bits, and those as 32; unsigned (signed: one less).
const PAIRS_8: u32 = 0x7d;
const PAIRS_16: u32 = 0x7f;

/// What the helper does (`Cpu::jit_helper_crypto`), above the numbers of Vd, Vn, Vm and one more register.
const CRYPTO_OP: u32 = 20;

impl Gen<'_> {
    fn vaddr(&self, r: u32) -> u64 {
        self.l.vreg + 16 * r as u64
    }

    /// Push Vr.
    fn v(&mut self, r: u32) {
        self.c.i32c(0);
        self.c.v128_load(self.vaddr(r));
    }

    /// Vr = what `f` pushes, of which a 64-bit (Q=0) result is the low half, over zeros.
    fn vset(&mut self, q: bool, r: u32, f: impl FnOnce(&mut Self)) {
        self.c.i32c(0);
        f(self);
        if !q {
            self.c.v128c(u64::MAX as u128);
            self.c.simd(AND);
        }
        self.c.v128_store(self.vaddr(r));
    }

    /// Check once a block that CPACR_EL1 lets this EL use SIMD&FP. If it doesn't, the interpreter takes the
    /// instruction and its trap, which leaves the block: so what the locals held they hold after it.
    pub(super) fn fp_checked(&mut self, insn: u32) {
        if self.fp_ok {
            return;
        }
        let (valid, fused) = (self.valid, self.fused);
        let fpen = if self.l.el == 0 { 3 } else { 1 };
        self.c.i32c(0);
        self.c.i64_load(self.l.cpacr);
        self.c.i64c(20);
        self.c.i64_shr_u();
        self.c.i64c(fpen);
        self.c.i64_and();
        self.c.i64c(fpen);
        self.c.i64_ne();
        self.c.if_hint(EMPTY, false);
        self.interp(insn);
        // (not reached)
        let off = self.off + 4;
        self.store_pc(|g| g.pc_at(off));
        self.c.i32c(STATUS_DONE);
        self.c.ret();
        self.c.end();
        (self.valid, self.fused) = (valid, fused);
        self.fp_ok = true;
    }

    /// AESE and the AESMC of its result that follows, as they always come, are one call.
    fn aes_pair(first: u32, second: u32) -> bool {
        let rd = first & 31;
        first & 0xffff_ec00 == 0x4e28_4800 && second == ((first & 0xffff_fc00) + 0x2000) | rd << 5 | rd
    }

    fn aes(&mut self, insn: u32) -> bool {
        let k = self.k as usize;
        if k > 0 && Self::aes_pair(self.insns[k - 1], insn) {
            return true; // done with the one before
        }
        let pair = self.insns.get(k + 1).is_some_and(|&next| Self::aes_pair(insn, next));
        // AESE, AESD, AESMC, AESIMC; AESE and AESMC, AESD and AESIMC
        let op = if pair { 4 + field(insn, 12, 1) } else { field(insn, 12, 2) };
        self.c.i32c((op << CRYPTO_OP | insn & 0x3ff) as i32);
        self.c.call(H_CRYPTO);
        true
    }

    /// SHA256H and the SHA256H2 that follows, as they always come: of the same rounds, so one call too.
    fn sha256_pair(first: u32, second: u32) -> bool {
        let (rd, rn, rm) = (first & 31, field(first, 5, 5), field(first, 16, 5));
        first & 0xffe0_fc00 == 0x5e00_4000
            && second & 0xffff_fc1f == 0x5e00_5000 | rm << 16 | rn
            && ![rd, rn, rm].contains(&field(second, 5, 5))
            && rd != rn
            && rm != rd
            && rm != rn
    }

    /// The SHA instructions and PMULL of 64 bits: the helper's number for them.
    fn crypto(&mut self, insn: u32) -> bool {
        let regs = insn & 0x3ff | field(insn, 16, 5) << 10;
        let mut tmp = 0;
        let op = if insn & 0xffe0_8c00 == 0x5e00_0000 && field(insn, 12, 3) != 7 {
            let k = self.k as usize;
            if k > 0 && Self::sha256_pair(self.insns[k - 1], insn) {
                return true;
            }
            match self.insns.get(k + 1) {
                Some(&next) if Self::sha256_pair(insn, next) => {
                    tmp = field(next, 5, 5);
                    22
                },
                _ => 6 + field(insn, 12, 3),
            }
        } else if insn & 0xffff_cc00 == 0x5e28_0800 && field(insn, 12, 2) != 3 {
            13 + field(insn, 12, 2)
        } else if insn & 0xffe0_f000 == 0xce60_8000 && field(insn, 10, 2) != 3 {
            16 + field(insn, 10, 2)
        } else if insn & 0xffff_fc00 == 0xcec0_8000 {
            19
        } else if insn & 0xbfe0_fc00 == 0x0ee0_e000 {
            20 + bit(insn, 30) as u32
        } else {
            return false;
        };
        self.c.i32c((op << CRYPTO_OP | tmp << 15 | regs) as i32);
        self.c.call(H_CRYPTO);
        true
    }

    /// The translation of a SIMD instruction to WebAssembly's, if it has one.
    pub(super) fn vector(&mut self, insn: u32) -> bool {
        let q = bit(insn, 30);
        let u = bit(insn, 29);
        let size = field(insn, 22, 2);
        let s = size as usize;
        let (rd, rn, rm) = (insn & 31, field(insn, 5, 5), field(insn, 16, 5));
        if insn & 0xffff_cc00 == 0x4e28_4800 {
            return self.aes(insn);
        }
        if self.crypto(insn) {
            return true;
        }
        if insn & 0x9f00_0400 == 0x0f00_0000 && (size == 1 || size == 2) {
            return self.vector_element(insn);
        }
        if insn & 0xbfe0_dc00 == 0x0e00_4000 {
            // TBL of three or four
            let n = 3 + field(insn, 13, 1);
            self.vset(q, rd, |g| {
                for j in 0..n {
                    g.v((rn + j) & 31);
                    g.v(rm);
                    if j > 0 {
                        g.c.v128c(u128::from_le_bytes([16 * j as u8; 16]));
                        g.c.simd(SUB[0]);
                    }
                    g.c.simd(SWIZZLE);
                    if j > 0 {
                        g.c.simd(OR);
                    }
                }
            });
            return true;
        }
        if insn & 0x9f3e_fc00 == 0x0e30_a800 && (size < 2 || size == 2 && q) {
            // SMAXV, SMINV, UMAXV, UMINV: the halves, then the halves of what that gives
            let op = match (bit(insn, 16), u) {
                (false, false) => MAX_S,
                (false, true) => MAX_U,
                (true, false) => MIN_S,
                (true, true) => MIN_U,
            }[s];
            let (e, mut w, mut from) = (1u8 << size, if q { 8u8 } else { 4 }, rn);
            while w >= e {
                self.vset(true, rd, |g| {
                    g.v(from);
                    g.v(from);
                    g.v(from);
                    g.c.i8x16_shuffle(std::array::from_fn(|k| (k as u8 + w) & 15));
                    g.c.simd(op);
                });
                (from, w) = (rd, w / 2);
            }
            self.vset(true, rd, |g| {
                g.v(rd);
                g.c.v128c((1u128 << (8 * e)) - 1);
                g.c.simd(AND);
            });
            return true;
        }
        if insn & 0x9f20_0400 == 0x0e20_0400 {
            return self.vector_same(insn);
        }
        if insn & 0x9fe0_8400 == 0x0e00_0400 {
            return self.vector_copy(insn);
        }
        if insn & 0xbfe0_fc00 == 0x0e00_0000 {
            // TBL of one register (which gives 0 for an index past it, as swizzle does)
            self.vset(q, rd, |g| {
                g.v(rn);
                g.v(rm);
                g.c.simd(SWIZZLE);
            });
            return true;
        }
        if insn & 0xbfe0_fc00 == 0x0e00_2000 {
            // TBL of two: the second's indexes, less 16, are past the first's end, and the other way round
            self.vset(q, rd, |g| {
                g.v(rn);
                g.v(rm);
                g.c.simd(SWIZZLE);
                g.v((rn + 1) & 31);
                g.v(rm);
                g.c.v128c(u128::from_le_bytes([16; 16]));
                g.c.simd(SUB[0]);
                g.c.simd(SWIZZLE);
                g.c.simd(OR);
            });
            return true;
        }
        if insn & 0xbf20_8400 == 0x2e00_0000 && size == 0 {
            // EXT
            let imm = field(insn, 11, 4) as u8;
            if !q && imm >= 8 {
                return false;
            }
            let half = if q { 16 } else { 8 };
            return self.shuffle(q, rd, rn, rm, |k| if k + imm < half { k + imm } else { k + imm + 16 - half });
        }
        if insn & 0xbf20_8c00 == 0x0e00_0800 && field(insn, 12, 2) != 0 && (size != 3 || q) {
            // UZP1 / UZP2 / TRN1 / TRN2 / ZIP1 / ZIP2, as `simd_ops` numbers their elements
            let e = 1u8 << size;
            let lanes = (if q { 16 } else { 8 }) / e;
            let (second, op) = (bit(insn, 14) as u8, field(insn, 12, 2));
            return self.shuffle(q, rd, rn, rm, |b| {
                let k = b / e;
                let i = match op {
                    0b01 => 2 * k + second,
                    0b10 => (k & !1) + second + if k & 1 == 1 { lanes } else { 0 },
                    _ => (k / 2) + second * lanes / 2 + if k & 1 == 1 { lanes } else { 0 },
                };
                (if i < lanes { i * e } else { 16 + (i - lanes) * e }) + b % e
            });
        }
        if insn & 0xbf3f_fc00 == 0x0e21_2800 && size != 3 {
            // XTN / XTN2: every other lane; XTN2 keeps Vd's low half
            let e = 1u8 << size;
            let narrow = move |b: u8| b / e * 2 * e + b % e;
            return if q {
                self.shuffle(true, rd, rn, rd, |b| if b < 8 { 16 + b } else { narrow(b - 8) })
            } else {
                self.shuffle(false, rd, rn, rn, |b| narrow(b & 7))
            };
        }
        if insn & 0x9f3e_0c00 == 0x0e20_0800 {
            return self.vector_misc(insn);
        }
        if insn & 0x9f20_0c00 == 0x0e20_0000 && size != 3 {
            // SMULL / UMULL / SMLAL / UMLAL / SMLSL / UMLSL (and the 2 forms)
            let acc = match field(insn, 12, 4) {
                0b1100 => None,
                0b1000 => Some(ADD),
                0b1010 => Some(SUB),
                _ => return false,
            };
            self.vset(true, rd, |g| {
                if acc.is_some() {
                    g.v(rd);
                }
                g.v(rn);
                g.v(rm);
                g.c.simd(EXTMUL[s] + 2 * u as u32 + q as u32);
                if let Some(op) = acc {
                    g.c.simd(op[s + 1]);
                }
            });
            return true;
        }
        if insn & 0x9f80_0400 == 0x0f00_0400 && field(insn, 19, 4) != 0 {
            return self.vector_shift(insn);
        }
        if insn & 0x9ff8_0400 == 0x0f00_0400 {
            use crate::advsimd::{mod_imm_op, ModImm};
            let Some(op) = mod_imm_op(insn) else {
                return false;
            };
            let both = |v: u64| v as u128 | (v as u128) << 64;
            self.vset(true, rd, |g| {
                let v = match op {
                    ModImm::Set(v) => v,
                    ModImm::Orr(v) => v,
                    ModImm::Bic(v) => v,
                };
                match op {
                    ModImm::Set(_) => g.c.v128c(if q { both(v) } else { v as u128 }),
                    _ => {
                        g.v(rd);
                        g.c.v128c(both(v));
                        g.c.simd(if matches!(op, ModImm::Orr(_)) { OR } else { ANDNOT });
                        if !q {
                            g.c.v128c(u64::MAX as u128);
                            g.c.simd(AND);
                        }
                    },
                }
            });
            return true;
        }
        if insn & 0xbf3f_fc00 == 0x2e30_3800 && size == 0 || insn & 0xbf3f_fc00 == 0x0e31_b800 && size < 2 {
            // UADDLV (bytes), ADDV (bytes, 16 bits): pairs of pairs added, then those four; Vd is where they wait
            let long = u;
            self.vset(true, rd, |g| {
                g.v(rn);
                if !q {
                    g.c.v128c(u64::MAX as u128);
                    g.c.simd(AND);
                }
                if size == 0 {
                    g.c.simd(PAIRS_8);
                }
                g.c.simd(PAIRS_16);
            });
            self.vld(rd, 0);
            self.vld(rd, 1);
            self.c.i64_add();
            self.c.set(T0);
            // (no carry from the low sum into the high one: they are far smaller)
            self.vst(rd, 0, |g| {
                g.c.get(T0);
                g.c.get(T0);
                g.c.i64c(32);
                g.c.i64_shr_u();
                g.c.i64_add();
                g.c.i64c(if long || size == 1 { 0xffff } else { 0xff });
                g.c.i64_and();
            });
            self.vst(rd, 1, |g| g.c.i64c(0));
            return true;
        }
        false
    }

    /// Vd's byte k = byte `from(k)` of Vb:Va (Va first); `from` is asked for 0 to 15, or 0 to 7 without Q.
    fn shuffle(&mut self, q: bool, rd: u32, a: u32, b: u32, from: impl Fn(u8) -> u8) -> bool {
        let lanes = std::array::from_fn(|k| from(if q { k as u8 } else { k as u8 & 7 }));
        self.vset(q, rd, |g| {
            g.v(a);
            g.v(b);
            g.c.i8x16_shuffle(lanes);
        });
        true
    }

    /// Two registers of the same type into a third.
    fn vector_same(&mut self, insn: u32) -> bool {
        let (q, u, size) = (bit(insn, 30), bit(insn, 29), field(insn, 22, 2));
        let s = size as usize;
        let (rd, rn, rm) = (insn & 31, field(insn, 5, 5), field(insn, 16, 5));
        let opcode = field(insn, 11, 5);
        if opcode == 0b00011 {
            self.vset(q, rd, |g| match (u, size) {
                (false, 2) if rn == rm => g.v(rn),
                (true, 1..) => {
                    // BSL: bits of Vn where Vd has ones, else Vm's. BIT, BIF: Vn's where Vm has ones (zeros), else Vd's
                    let (a, b, c) = match size {
                        1 => (rn, rm, rd),
                        2 => (rn, rd, rm),
                        _ => (rd, rn, rm),
                    };
                    g.v(a);
                    g.v(b);
                    g.v(c);
                    g.c.simd(BITSELECT);
                },
                _ => {
                    g.v(rn);
                    g.v(rm);
                    if !u && size == 3 {
                        g.c.simd(NOT);
                    }
                    g.c.simd(match (u, size) {
                        (true, _) => XOR,
                        (_, 0) => AND,
                        (_, 1) => ANDNOT,
                        _ => OR,
                    });
                },
            });
            return true;
        }
        if size == 3 && !q {
            return false;
        }
        let op = match (opcode, u) {
            (0b00110, false) => GT_S,
            (0b00110, true) => GT_U,
            (0b00111, false) => GE_S,
            (0b00111, true) => GE_U,
            (0b01100, false) => MAX_S,
            (0b01100, true) => MAX_U,
            (0b01101, false) => MIN_S,
            (0b01101, true) => MIN_U,
            (0b10000, false) => ADD,
            (0b10000, true) => SUB,
            (0b10001, true) => EQ,
            (0b10011, false) if size != 3 => MUL,
            (0b10001, false) => {
                // CMTST: not equal to zero
                self.vset(q, rd, |g| {
                    g.v(rn);
                    g.v(rm);
                    g.c.simd(AND);
                    g.c.v128c(0);
                    g.c.simd(EQ[s]);
                    g.c.simd(NOT);
                });
                return true;
            },
            (0b10010, _) if size == 1 || size == 2 => {
                // MLA / MLS
                self.vset(q, rd, |g| {
                    g.v(rd);
                    g.v(rn);
                    g.v(rm);
                    g.c.simd(MUL[s]);
                    g.c.simd(if u { SUB[s] } else { ADD[s] });
                });
                return true;
            },
            _ => return false,
        }[s];
        if op == 0 {
            return false;
        }
        self.vset(q, rd, |g| {
            g.v(rn);
            g.v(rm);
            g.c.simd(op);
        });
        true
    }

    /// DUP and INS, of a general register or a lane.
    fn vector_copy(&mut self, insn: u32) -> bool {
        let (q, u) = (bit(insn, 30), bit(insn, 29));
        let (rd, rn) = (insn & 31, field(insn, 5, 5));
        let (imm5, imm4) = (field(insn, 16, 5), field(insn, 11, 4));
        let size = imm5.trailing_zeros();
        if size > 3 {
            return false;
        }
        let s = size as usize;
        let lane = imm5 >> (size + 1);
        // The lanes of WebAssembly's narrower than 64 bits are i32s
        let general = |g: &mut Self| {
            g.xr(rn);
            if size < 3 {
                g.c.i32_wrap_i64();
            }
        };
        match (u, imm4) {
            (false, 0b0001) if size < 3 || q => self.vset(q, rd, |g| {
                general(g);
                g.c.simd(SPLAT[s]);
            }),
            (false, 0b0000) if size < 3 || q => {
                // DUP (element): the lane's own bytes, over and over
                let e = 1u8 << size;
                self.shuffle(q, rd, rn, rn, |k| lane as u8 * e + k % e);
            },
            (false, 0b0011) if q => self.vset(true, rd, |g| {
                g.v(rd);
                general(g);
                g.c.simd_lane(REPLACE[s], lane as u8);
            }),
            (true, _) if q => {
                // INS (element)
                let e = 1u8 << size;
                let (to, from) = (lane as u8, (imm4 >> size) as u8);
                self.shuffle(true, rd, rd, rn, |k| if k / e == to { 16 + from * e + k % e } else { k });
            },
            _ => return false,
        }
        true
    }

    /// Compares with zero, NOT, CNT, ABS and NEG.
    fn vector_misc(&mut self, insn: u32) -> bool {
        let (q, u, size) = (bit(insn, 30), bit(insn, 29), field(insn, 22, 2));
        let (rd, rn, s) = (insn & 31, field(insn, 5, 5), size as usize);
        if size == 3 && !q {
            return false;
        }
        let (op, zero) = match (field(insn, 12, 5), u) {
            (0b01000, false) => (GT_S[s], true),
            (0b01000, true) => (GE_S[s], true),
            (0b01001, false) => (EQ[s], true),
            (0b01001, true) => (LE_S[s], true),
            (0b01010, false) => (LT_S[s], true),
            (0b01011, false) => (ABS[s], false),
            (0b01011, true) => (NEG[s], false),
            (0b00000, false) if size != 3 => {
                let e = 8 / (1u8 << size);
                return self.shuffle(q, rd, rn, rn, |b| ((b >> size) ^ (e - 1)) << size | b & ((1 << size) - 1));
            },
            (0b00000, true) if size < 2 => {
                let e = 4 / (1u8 << size);
                return self.shuffle(q, rd, rn, rn, |b| ((b >> size) ^ (e - 1)) << size | b & ((1 << size) - 1));
            },
            (0b00001, false) if size == 0 => return self.shuffle(q, rd, rn, rn, |b| b ^ 1),
            (0b00100, true) if size == 0 => {
                // CLZ (bytes): that of the high half, and of the low one where the high is 0 (past the table: 0)
                const T: u128 = u128::from_le_bytes([4, 3, 2, 2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
                self.vset(q, rd, |g| {
                    g.c.v128c(T);
                    g.v(rn);
                    g.c.i32c(4);
                    g.c.simd(SHR_U[0]);
                    g.c.simd(SWIZZLE);
                    g.c.v128c(T);
                    g.v(rn);
                    g.c.simd(SWIZZLE);
                    g.c.simd(ADD[0]);
                });
                return true;
            },
            (0b00101, false) if size == 0 => (POPCNT, false),
            (0b00101, true) if size == 0 => (NOT, false),
            _ => return false,
        };
        self.vset(q, rd, |g| {
            g.v(rn);
            if zero {
                g.c.v128c(0);
            }
            g.c.simd(op);
        });
        true
    }

    /// By a lane of Vm: SMLAL, UMLAL, SMLSL, UMLSL, SMULL, UMULL (and the 2 forms), MUL, MLA, MLS.
    fn vector_element(&mut self, insn: u32) -> bool {
        let (q, u, size) = (bit(insn, 30), bit(insn, 29), field(insn, 22, 2));
        let (rd, rn, s) = (insn & 31, field(insn, 5, 5), size as usize);
        let (hl, m) = (field(insn, 11, 1) << 1 | field(insn, 21, 1), field(insn, 20, 1));
        let (rm, lane) = if size == 1 { (field(insn, 16, 4), hl << 1 | m) } else { (field(insn, 16, 5), hl) };
        let (long, acc) = match (field(insn, 12, 4), u) {
            (0b1010, _) => (true, None),
            (0b0010, _) => (true, Some(ADD)),
            (0b0110, _) => (true, Some(SUB)),
            (0b1000, false) => (false, None),
            (0b0000, true) => (false, Some(ADD)),
            (0b0100, true) => (false, Some(SUB)),
            _ => return false,
        };
        let e = 1u8 << size;
        self.vset(q || long, rd, |g| {
            if acc.is_some() {
                g.v(rd);
            }
            g.v(rn);
            g.v(rm);
            g.v(rm);
            g.c.i8x16_shuffle(std::array::from_fn(|k| lane as u8 * e + k as u8 % e));
            g.c.simd(if long { EXTMUL[s] + 2 * u as u32 + q as u32 } else { MUL[s] });
            if let Some(op) = acc {
                g.c.simd(op[s + long as usize]);
            }
        });
        true
    }

    /// Shifts by an immediate: SHL, SSHR, USHR, SSRA, USRA, SSHLL, USHLL, SLI, SRI, SHRN.
    fn vector_shift(&mut self, insn: u32) -> bool {
        let (q, u) = (bit(insn, 30), bit(insn, 29));
        let (rd, rn) = (insn & 31, field(insn, 5, 5));
        let size = 31 - field(insn, 19, 4).leading_zeros();
        let (s, e) = (size as usize, 8 << size);
        let (left, right) = (field(insn, 16, 7) - e, 2 * e - field(insn, 16, 7));
        let opcode = field(insn, 11, 5);
        if opcode == 0b10100 && size != 3 {
            self.vset(true, rd, |g| {
                g.v(rn);
                g.c.simd(EXTEND[s] + 2 * u as u32 + q as u32);
                if left != 0 {
                    g.c.i32c(left as i32);
                    g.c.simd(SHL[s + 1]);
                }
            });
            return true;
        }
        if opcode == 0b10000 && !u && size != 3 {
            // SHRN, SHRN2
            let e = 1u8 << size;
            self.vset(true, rd, |g| {
                g.v(rn);
                g.c.i32c(right as i32);
                g.c.simd(SHR_U[s + 1]);
                if q {
                    g.v(rd);
                } else {
                    g.c.v128c(0);
                }
                g.c.i8x16_shuffle(std::array::from_fn(|b| {
                    let (b, high) = (b as u8 & 7, b >= 8);
                    let narrow = b / e * 2 * e + b % e;
                    match (q, high) {
                        (false, false) | (true, true) => narrow,
                        _ => 16 + b,
                    }
                }));
            });
            return true;
        }
        if size == 3 && !q {
            return false;
        }
        if u && matches!(opcode, 0b01000 | 0b01010) {
            // SRI, SLI: the shifted lanes over what of Vd's they leave
            let ones = u64::MAX >> (64 - e);
            let kept = if opcode == 0b01010 { (1u64 << left) - 1 } else { ones & !(ones.checked_shr(right).unwrap_or(0)) };
            let kept = (0..128 / e).fold(0u128, |all, i| all | (kept as u128) << (i * e));
            self.vset(q, rd, |g| {
                g.v(rd);
                g.c.v128c(kept);
                g.c.simd(AND);
                if opcode == 0b01010 {
                    g.v(rn);
                    g.c.i32c(left as i32);
                    g.c.simd(SHL[s]);
                    g.c.simd(OR);
                } else if right < e {
                    g.v(rn);
                    g.c.i32c(right as i32);
                    g.c.simd(SHR_U[s]);
                    g.c.simd(OR);
                }
            });
            return true;
        }
        match (opcode, u) {
            (0b01010, false) => self.vset(q, rd, |g| {
                g.v(rn);
                g.c.i32c(left as i32);
                g.c.simd(SHL[s]);
            }),
            (0b00000 | 0b00010, _) => {
                let add = opcode != 0;
                self.vset(q, rd, |g| {
                    if add {
                        g.v(rd);
                    }
                    // (WebAssembly's shifts are modulo the lane: all of it is 0, or its sign)
                    if u && right == e {
                        g.c.v128c(0);
                    } else {
                        g.v(rn);
                        g.c.i32c(right.min(e - 1) as i32);
                        g.c.simd(if u { SHR_U[s] } else { SHR_S[s] });
                    }
                    if add {
                        g.c.simd(ADD[s]);
                    }
                });
            },
            _ => return false,
        }
        true
    }
}
