//! The common integer SIMD instructions, 64 bits at a time in general registers.

use super::*;

impl Gen<'_> {
    /// Push half `h` (0 = low 64 bits) of Vr.
    pub(super) fn vld(&mut self, r: u32, h: u32) {
        self.c.i32c(0);
        self.c.i64_load(self.l.vreg + 16 * r as u64 + 8 * h as u64);
    }

    /// Store the value produced by `f` to half `h` of Vr.
    pub(super) fn vst(&mut self, r: u32, h: u32, f: impl FnOnce(&mut Self)) {
        self.c.i32c(0);
        f(self);
        self.c.i64_store(self.l.vreg + 16 * r as u64 + 8 * h as u64);
    }

    /// Lane-wise result per 64-bit half: `f` pushes half `h`'s value. A
    /// 64-bit (Q=0) result clears the top half.
    fn vlanes(&mut self, q: bool, rd: u32, mut f: impl FnMut(&mut Self, u32)) {
        self.vst(rd, 0, |g| f(g, 0));
        if q {
            self.vst(rd, 1, |g| f(g, 1));
        } else {
            self.vst(rd, 1, |g| g.c.i64c(0));
        }
    }

    /// The common integer SIMD&FP instructions, inline. The rest, and any
    /// access CPACR_EL1 traps, go to the interpreter.
    pub(super) fn simd(&mut self, insn: u32) -> bool {
        self.fp_guarded(insn, |g| {
            if g.options.simd {
                let start = g.mark();
                if g.vector(insn) {
                    return true;
                }
                g.rewind(start);
            }
            g.simd_ops(insn)
        })
    }

    /// `f`'s translation of a SIMD&FP instruction, run when CPACR_EL1 lets this EL use SIMD&FP;
    /// otherwise the interpreter takes the instruction (and its trap). False if `f` has none.
    pub(super) fn fp_guarded(&mut self, insn: u32, f: impl FnOnce(&mut Self) -> bool) -> bool {
        let start = self.mark();
        if self.options.simd {
            self.fp_checked(insn);
            if !f(self) {
                self.rewind(start);
                return false;
            }
            if flag_use(insn) == FlagUse::Sets {
                self.flags_in_memory();
            }
            return true;
        }
        // FPEN allows EL0 and EL1 (3), or only EL1 (1)
        let fpen = if self.l.el == 0 { 3 } else { 1 };
        self.c.i32c(0);
        self.c.i64_load(self.l.cpacr);
        self.c.i64c(20);
        self.c.i64_shr_u();
        self.c.i64c(fpen);
        self.c.i64_and();
        self.c.i64c(fpen);
        self.c.i64_eq();
        self.c.if_(EMPTY);
        if !f(self) {
            self.rewind(start);
            return false;
        }
        self.c.else_();
        self.interp(insn);
        self.c.end();
        if flag_use(insn) == FlagUse::Sets {
            self.flags_in_memory(); // FCMP, either way
        }
        true
    }

    fn simd_ops(&mut self, insn: u32) -> bool {
        let q = bit(insn, 30);
        let u = bit(insn, 29);
        let size = field(insn, 22, 2);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if insn & 0x9f20_0400 == 0x0e20_0400 {
            // Three registers of the same type
            let opcode = field(insn, 11, 5);
            return match opcode {
                0b00011 => {
                    // AND / BIC / ORR / ORN / EOR / BSL / BIT / BIF
                    self.vlanes(q, rd, |g, h| {
                        match (u, size) {
                            (false, 0) => {
                                g.vld(rn, h);
                                g.vld(rm, h);
                                g.c.i64_and();
                            },
                            (false, 1) => {
                                g.vld(rn, h);
                                g.vld(rm, h);
                                g.c.i64c(-1);
                                g.c.i64_xor();
                                g.c.i64_and();
                            },
                            (false, 2) => {
                                g.vld(rn, h);
                                if rm != rn {
                                    g.vld(rm, h);
                                    g.c.i64_or();
                                }
                            },
                            (false, _) => {
                                g.vld(rn, h);
                                g.vld(rm, h);
                                g.c.i64c(-1);
                                g.c.i64_xor();
                                g.c.i64_or();
                            },
                            (true, 0) => {
                                g.vld(rn, h);
                                g.vld(rm, h);
                                g.c.i64_xor();
                            },
                            (true, 1) => {
                                // BSL: m ^ ((n ^ m) & d)
                                g.vld(rm, h);
                                g.vld(rn, h);
                                g.vld(rm, h);
                                g.c.i64_xor();
                                g.vld(rd, h);
                                g.c.i64_and();
                                g.c.i64_xor();
                            },
                            (true, s) => {
                                // BIT: d ^ ((d ^ n) & m); BIF: d ^ ((d ^ n) & ~m)
                                g.vld(rd, h);
                                g.vld(rd, h);
                                g.vld(rn, h);
                                g.c.i64_xor();
                                g.vld(rm, h);
                                if s == 3 {
                                    g.c.i64c(-1);
                                    g.c.i64_xor();
                                }
                                g.c.i64_and();
                                g.c.i64_xor();
                            },
                        }
                    });
                    true
                },
                0b10000 => {
                    // ADD / SUB, in SWAR for lanes narrower than 64 bits
                    if size == 3 && !q {
                        return false;
                    }
                    let hi = lane_tops(size);
                    self.vlanes(q, rd, |g, h| {
                        if size == 3 {
                            g.vld(rn, h);
                            g.vld(rm, h);
                            if u {
                                g.c.i64_sub();
                            } else {
                                g.c.i64_add();
                            }
                            return;
                        }
                        g.vld(rn, h);
                        g.c.set(T0);
                        g.vld(rm, h);
                        g.c.set(T1);
                        if u {
                            // ((a | H) - (b & ~H)) ^ ((a ^ ~b) & H)
                            g.c.get(T0);
                            g.c.i64c(hi);
                            g.c.i64_or();
                            g.c.get(T1);
                            g.c.i64c(!hi);
                            g.c.i64_and();
                            g.c.i64_sub();
                            g.c.get(T0);
                            g.c.get(T1);
                            g.c.i64c(-1);
                            g.c.i64_xor();
                            g.c.i64_xor();
                        } else {
                            // ((a & ~H) + (b & ~H)) ^ ((a ^ b) & H)
                            g.c.get(T0);
                            g.c.i64c(!hi);
                            g.c.i64_and();
                            g.c.get(T1);
                            g.c.i64c(!hi);
                            g.c.i64_and();
                            g.c.i64_add();
                            g.c.get(T0);
                            g.c.get(T1);
                            g.c.i64_xor();
                        }
                        g.c.i64c(hi);
                        g.c.i64_and();
                        g.c.i64_xor();
                    });
                    true
                },
                0b00110 | 0b00111 | 0b10001 if size == 3 && q => {
                    // CMGT / CMHI / CMGE / CMHS / CMTST / CMEQ (2D)
                    self.vlanes(true, rd, |g, h| {
                        g.c.i64c(0);
                        g.vld(rn, h);
                        g.vld(rm, h);
                        match (opcode, u) {
                            (0b00110, false) => g.c.i64_gt_s(),
                            (0b00110, true) => g.c.i64_gt_u(),
                            (0b00111, false) => g.c.i64_ge_s(),
                            (0b00111, true) => g.c.i64_ge_u(),
                            (_, false) => {
                                g.c.i64_and();
                                g.c.i64c(0);
                                g.c.i64_ne();
                            },
                            (_, true) => g.c.i64_eq(),
                        }
                        g.c.i64_extend_i32_u();
                        g.c.i64_sub();
                    });
                    true
                },
                0b11000..=0b11111 => {
                    // Floating point (FMLA, FMLS, FADD, FMUL, FDIV, FMAX, ...): lane by lane
                    // through the interpreter's own `fp3`, with its results and FPSR flags in
                    // every FPCR mode, without decoding the instruction again for each one
                    let (a, double) = (size >> 1 == 1, size & 1 == 1);
                    let Some(op) = crate::advsimd::Fp3::of(opcode, u, a) else {
                        return false;
                    };
                    if op.pairwise() || (double && !q) {
                        return false;
                    }
                    let e = if double { 64 } else { 32 };
                    let code = op as i32 | if double { 0x100 } else { 0 };
                    let lanes = |g: &mut Self| {
                        g.vbuild(q, rd, e, |g, k| {
                            g.c.i32c(code);
                            g.lane(rn, e, k, false);
                            g.lane(rm, e, k, false);
                            g.lane(rd, e, k, false);
                            g.c.call(H_FP3);
                        })
                    };
                    if !(double && self.fp_2d(op, rd, rn, rm, lanes)) {
                        lanes(self);
                    }
                    true
                },
                0b01100 | 0b01101 | 0b10100 | 0b10101 if size != 3 => {
                    // SMAX / UMAX / SMIN / UMIN, and their pairwise forms (SMAXP ... UMINP:
                    // adjacent pairs of Vm:Vn)
                    let e = 8 << size;
                    let pairwise = opcode & 0b10000 != 0;
                    let max = opcode & 1 == 0;
                    let per_reg = if q { 128 } else { 64 } / e;
                    let elem = |g: &mut Self, i: u32| {
                        if i < per_reg {
                            g.lane(rn, e, i, !u)
                        } else {
                            g.lane(rm, e, i - per_reg, !u)
                        }
                    };
                    self.vbuild(q, rd, e, |g, k| {
                        if pairwise {
                            elem(g, 2 * k);
                            g.c.set(T0);
                            elem(g, 2 * k + 1);
                            g.c.set(T1);
                        } else {
                            g.lane(rn, e, k, !u);
                            g.c.set(T0);
                            g.lane(rm, e, k, !u);
                            g.c.set(T1);
                        }
                        g.c.get(T0);
                        g.c.get(T1);
                        // max: T0 > T1; min: T1 > T0
                        if max {
                            g.c.get(T0);
                            g.c.get(T1);
                        } else {
                            g.c.get(T1);
                            g.c.get(T0);
                        }
                        if u {
                            g.c.i64_gt_u();
                        } else {
                            g.c.i64_gt_s();
                        }
                        g.c.select();
                    });
                    true
                },
                0b10111 if !u && (size != 3 || q) => {
                    // ADDP (vector): adjacent pairs of Vm:Vn added
                    let e = 8 << size;
                    let per_reg = if q { 128 } else { 64 } / e;
                    let elem = |g: &mut Self, i: u32| {
                        if i < per_reg {
                            g.lane(rn, e, i, false)
                        } else {
                            g.lane(rm, e, i - per_reg, false)
                        }
                    };
                    self.vbuild(q, rd, e, |g, k| {
                        elem(g, 2 * k);
                        elem(g, 2 * k + 1);
                        g.c.i64_add();
                    });
                    true
                },
                0b01000 if size == 3 && q => {
                    // SSHL / USHL (2D): by the signed low byte of each Vm lane
                    self.vlanes(true, rd, |g, h| {
                        g.vld(rn, h);
                        g.c.set(T0);
                        g.vld(rm, h);
                        g.c.i64c(56);
                        g.c.i64_shl();
                        g.c.i64c(56);
                        g.c.i64_shr_s();
                        g.c.set(T1);
                        // left: 0 from 64 up
                        g.c.get(T0);
                        g.c.get(T1);
                        g.c.i64_shl();
                        g.c.i64c(0);
                        g.c.get(T1);
                        g.c.i64c(64);
                        g.c.i64_lt_s();
                        g.c.select();
                        // right: everything shifted out from -64 down
                        g.c.get(T0);
                        g.c.i64c(0);
                        g.c.get(T1);
                        g.c.i64_sub();
                        if u {
                            g.c.i64_shr_u();
                            g.c.i64c(0);
                        } else {
                            g.c.i64_shr_s();
                            g.c.get(T0);
                            g.c.i64c(63);
                            g.c.i64_shr_s();
                        }
                        g.c.get(T1);
                        g.c.i64c(-64);
                        g.c.i64_gt_s();
                        g.c.select();
                        g.c.get(T1);
                        g.c.i64c(0);
                        g.c.i64_ge_s();
                        g.c.select();
                    });
                    true
                },
                _ => false,
            };
        }
        if insn & 0xbfe0_fc00 == 0x0e00_0c00 {
            // DUP (general)
            let imm5 = field(insn, 16, 5);
            let (mask, rep): (u64, u64) = match imm5.trailing_zeros() {
                0 => (0xff, 0x0101_0101_0101_0101),
                1 => (0xffff, 0x0001_0001_0001_0001),
                2 => (0xffff_ffff, 0x0000_0001_0000_0001),
                3 if q => (u64::MAX, 1),
                _ => return false,
            };
            self.xr(rn);
            if rep != 1 {
                self.c.i64c(mask as i64);
                self.c.i64_and();
                self.c.i64c(rep as i64);
                self.c.i64_mul();
            }
            self.c.set(T0);
            self.vlanes(q, rd, |g, _| g.c.get(T0));
            return true;
        }
        if insn & 0xbf3f_fc00 == 0x0e21_2800 && size != 3 {
            // XTN / XTN2: the low half of each lane, packed into 64 bits
            for h in 0..2 {
                self.vld(rn, h);
                self.c.set(T0);
                if size == 0 {
                    self.pack(T0, 8, 0x00ff_00ff_00ff_00ff);
                }
                if size <= 1 {
                    self.pack(T0, 16, 0x0000_ffff_0000_ffff);
                }
                self.pack(T0, 32, 0xffff_ffff);
                self.c.get(T0);
                if h == 0 {
                    self.c.set(T2);
                } else {
                    self.c.i64c(32);
                    self.c.i64_shl();
                    self.c.get(T2);
                    self.c.i64_or();
                    self.c.set(T2);
                }
            }
            if q {
                self.vst(rd, 1, |g| g.c.get(T2));
            } else {
                self.vlanes(false, rd, |g, _| g.c.get(T2));
            }
            return true;
        }
        if insn & 0x9f20_0c00 == 0x0e20_0000 && size != 3 {
            // SMULL / UMULL / SMLAL / UMLAL / SMLSL / UMLSL (and their 2 forms, from the top half)
            let opcode = field(insn, 12, 4);
            let acc = match opcode {
                0b1100 => None,
                0b1000 => Some(false),
                0b1010 => Some(true),
                _ => return false,
            };
            let e = 8 << size;
            let first = if q { 64 / e } else { 0 };
            self.vbuild(true, rd, 2 * e, |g, k| {
                if acc.is_some() {
                    g.lane(rd, 2 * e, k, false);
                }
                g.lane(rn, e, first + k, !u);
                g.lane(rm, e, first + k, !u);
                g.c.i64_mul();
                match acc {
                    Some(false) => g.c.i64_add(),
                    Some(true) => g.c.i64_sub(),
                    None => {},
                }
            });
            return true;
        }
        if insn & 0x9f3f_bc00 == 0x0e20_2800 && size != 3 {
            // SADDLP / UADDLP / SADALP / UADALP: adjacent pairs added into lanes twice as wide
            let acc = bit(insn, 14);
            let e = 8 << size;
            self.vbuild(q, rd, 2 * e, |g, k| {
                if acc {
                    g.lane(rd, 2 * e, k, false);
                }
                g.lane(rn, e, 2 * k, !u);
                g.lane(rn, e, 2 * k + 1, !u);
                g.c.i64_add();
                if acc {
                    g.c.i64_add();
                }
            });
            return true;
        }
        if insn & 0xbfe0_fc00 == 0x0e00_3c00 || insn & 0xbfe0_fc00 == 0x0e00_2c00 {
            // UMOV / SMOV (MOV Rd, Vn.T[i]): a lane, zero- or sign-extended, to a general register
            let signed = !bit(insn, 12);
            let imm5 = field(insn, 16, 5);
            let size = imm5.trailing_zeros();
            let ok = match (signed, size, q) {
                (false, 0..=2, false) | (false, 3, true) => true, // UMOV Wd (B, H, S); Xd (D)
                (true, 0 | 1, _) | (true, 2, true) => true,       // SMOV Wd/Xd (B, H); Xd (S)
                _ => false,
            };
            if !ok {
                return false;
            }
            let e = 8 << size;
            self.lane(rn, e, imm5 >> (size + 1), signed);
            self.c.set(T0);
            self.wr(rd, |g| {
                g.c.get(T0);
                // SMOV to Wd: the sign-extended lane, as 32 bits
                g.trunc32(q || !signed);
            });
            return true;
        }
        if insn & 0x9f80_fc00 == 0x0f00_a400 && field(insn, 19, 4) != 0 && field(insn, 22, 1) == 0 {
            // SSHLL / USHLL (SXTL / UXTL): the lanes of one half, widened and shifted left
            let immh = field(insn, 19, 4);
            let e = 8u32 << (31 - immh.leading_zeros());
            let shift = (field(insn, 16, 7) - e) as i64;
            let first = if q { 64 / e } else { 0 };
            self.vbuild(true, rd, 2 * e, |g, k| {
                g.lane(rn, e, first + k, !u);
                if shift != 0 {
                    g.c.i64c(shift);
                    g.c.i64_shl();
                }
            });
            return true;
        }
        if insn & 0x9ff8_0400 == 0x0f00_0400 {
            // MOVI / MVNI / ORR / BIC / FMOV (vector, immediate): the interpreter's expansion
            use crate::advsimd::{mod_imm_op, ModImm};
            let Some(op) = mod_imm_op(insn) else {
                return false;
            };
            self.vlanes(q, rd, |g, h| match op {
                ModImm::Set(v) => g.c.i64c(v as i64),
                ModImm::Orr(v) => {
                    g.vld(rd, h);
                    g.c.i64c(v as i64);
                    g.c.i64_or();
                },
                ModImm::Bic(v) => {
                    g.vld(rd, h);
                    g.c.i64c(!v as i64);
                    g.c.i64_and();
                },
            });
            return true;
        }
        if insn & 0xbfe0_8400 == 0x2e00_0000 {
            // EXT: the bytes from `imm4` up of Vm:Vn (Vn at the low end)
            let imm = field(insn, 11, 4);
            if !q && imm >= 8 {
                return false; // reserved
            }
            let words: &[(u32, u32)] =
                if q { &[(rn, 0), (rn, 1), (rm, 0), (rm, 1)] } else { &[(rn, 0), (rm, 0)] };
            let (base, shift) = ((imm / 8) as usize, (imm % 8) as i64 * 8);
            self.vbuild(q, rd, 64, |g, k| {
                let (r, h) = words[base + k as usize];
                g.vld(r, h);
                if shift != 0 {
                    g.c.i64c(shift);
                    g.c.i64_shr_u();
                    let (r, h) = words[base + k as usize + 1];
                    g.vld(r, h);
                    g.c.i64c(64 - shift);
                    g.c.i64_shl();
                    g.c.i64_or();
                }
            });
            return true;
        }
        if insn & 0x9f3e_0c00 == 0x0e20_0800
            && matches!(
                (field(insn, 12, 5), u),
                (0b01000, _) | (0b01001, _) | (0b01010, false)
            )
            && (size != 3 || q)
        {
            // CMGT / CMGE / CMEQ / CMLE / CMLT against zero: all ones in each lane that holds
            let opcode = field(insn, 12, 5);
            let e = 8 << size;
            self.vbuild(q, rd, e, |g, k| {
                g.c.i64c(0);
                let lane = |g: &mut Self| g.lane(rn, e, k, true);
                let zero = |g: &mut Self| g.c.i64c(0);
                match (opcode, u) {
                    (0b01000, false) => (lane(g), zero(g), g.c.i64_gt_s()), // x > 0
                    (0b01000, true) => (lane(g), zero(g), g.c.i64_ge_s()),  // x >= 0
                    (0b01001, false) => (lane(g), zero(g), g.c.i64_eq()),   // x == 0
                    (0b01001, true) => (zero(g), lane(g), g.c.i64_ge_s()),  // 0 >= x
                    _ => (zero(g), lane(g), g.c.i64_gt_s()),                // 0 > x
                };
                g.c.i64_extend_i32_u();
                g.c.i64_sub();
            });
            return true;
        }
        if insn & 0xbf20_8c00 == 0x0e00_0800 && field(insn, 12, 2) != 0 && (size != 3 || q) {
            // UZP1 / UZP2 / TRN1 / TRN2 / ZIP1 / ZIP2
            let e = 8 << size;
            let lanes = if q { 128 } else { 64 } / e;
            let second = bit(insn, 14) as u32;
            let op = field(insn, 12, 2);
            self.vbuild(q, rd, e, |g, k| {
                // Which element of Vn:Vm (Vn first) lands in lane k
                let i = match op {
                    0b01 => 2 * k + second,                                                 // UZP
                    0b10 => (k & !1) + second + if k & 1 == 1 { lanes } else { 0 },         // TRN
                    _ => (k / 2) + second * lanes / 2 + if k & 1 == 1 { lanes } else { 0 }, // ZIP
                };
                if i < lanes {
                    g.lane(rn, e, i, false)
                } else {
                    g.lane(rm, e, i - lanes, false)
                }
            });
            return true;
        }
        match insn & 0xffff_fc00 {
            0x1e26_0000 | 0x9e66_0000 | 0x9eae_0000 => {
                // FMOV Wd, Sn / Xd, Dn / Xd, Vn.D[1]
                let sf = bit(insn, 31);
                let h = (insn >> 23) & 1;
                self.wr(rd, |g| {
                    g.vld(rn, h);
                    g.trunc32(sf);
                });
                true
            },
            0x1e27_0000 | 0x9e67_0000 => {
                // FMOV Sd, Wn / Dd, Xn
                let sf = bit(insn, 31);
                self.vlanes(false, rd, |g, _| {
                    g.xr(rn);
                    g.trunc32(sf);
                });
                true
            },
            0x9eaf_0000 => {
                // FMOV Vd.D[1], Xn
                self.vst(rd, 1, |g| g.xr(rn));
                true
            },
            _ => self.simd_scalar(insn) || self.fp_scalar(insn),
        }
    }

    /// Scalar Advanced SIMD: DUP (element) into a scalar, and the integer-float conversions
    /// between 32-bit lanes (SCVTF / UCVTF / FCVTZS / FCVTZU Sd, Sn).
    fn simd_scalar(&mut self, insn: u32) -> bool {
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        if insn & 0xffe0_fc00 == 0x5e00_0400 {
            // DUP (MOV) Vd, Vn.T[i]: the lane, zero-extended, the rest of Vd cleared
            let imm5 = field(insn, 16, 5);
            let size = imm5.trailing_zeros();
            if size > 3 {
                return false;
            }
            let e = 8 << size;
            self.lane(rn, e, imm5 >> (size + 1), false);
            self.c.set(T0);
            self.vst(rd, 0, |g| g.c.get(T0));
            self.vst(rd, 1, |g| g.c.i64c(0));
            return true;
        }
        match insn & 0xffff_fc00 {
            0x5e21_d800 | 0x7e21_d800 => {
                // SCVTF / UCVTF Sd, Sn
                let signed = insn & 0x2000_0000 == 0;
                self.vld(rn, 0);
                if signed {
                    self.c.i64_extend32_s();
                } else {
                    self.c.i64c(0xffff_ffff);
                    self.c.i64_and();
                }
                self.c.set(T0);
                self.int_to_fp(insn, rd, signed, false, false);
                true
            },
            0x5ea1_b800 | 0x7ea1_b800 => {
                // FCVTZS / FCVTZU Sd, Sn
                let signed = insn & 0x2000_0000 == 0;
                self.vld(rn, 0);
                self.c.i64c(0xffff_ffff);
                self.c.i64_and();
                self.c.set(T0);
                self.fp_to_int(insn, signed, false, false, |g| {
                    g.vst(rd, 0, |g| {
                        g.c.get(T2);
                        g.c.i64c(0xffff_ffff);
                        g.c.i64_and();
                    });
                    g.vst(rd, 1, |g| g.c.i64c(0));
                });
                true
            },
            _ => false,
        }
    }

    /// Push lane `i` of Vr, `esize` bits wide, sign- or zero-extended to 64 bits.
    fn lane(&mut self, r: u32, esize: u32, i: u32, signed: bool) {
        let at = i * esize;
        self.vld(r, at / 64);
        if esize == 64 {
            return;
        }
        let off = (at % 64) as i64;
        if signed {
            let top = 64 - off - esize as i64;
            if top != 0 {
                self.c.i64c(top);
                self.c.i64_shl();
            }
            self.c.i64c(64 - esize as i64);
            self.c.i64_shr_s();
        } else {
            if off != 0 {
                self.c.i64c(off);
                self.c.i64_shr_u();
            }
            self.c.i64c(((1u64 << esize) - 1) as i64);
            self.c.i64_and();
        }
    }

    /// Vd from its lanes, `esize` bits wide: `f` pushes lane k's value (bits above `esize` are
    /// dropped). Both halves are worked out before Vd is written, so `f` may read Vd and the
    /// sources may be Vd. A 64-bit (Q=0) result clears the top half. Uses T2 and T3.
    fn vbuild(&mut self, q: bool, rd: u32, esize: u32, mut f: impl FnMut(&mut Self, u32)) {
        let per_half = 64 / esize;
        for h in 0..if q { 2 } else { 1 } {
            self.c.i64c(0);
            for j in 0..per_half {
                f(self, h * per_half + j);
                if esize < 64 {
                    self.c.i64c(((1u64 << esize) - 1) as i64);
                    self.c.i64_and();
                    if j != 0 {
                        self.c.i64c((j * esize) as i64);
                        self.c.i64_shl();
                    }
                }
                self.c.i64_or();
            }
            self.c.set(if h == 0 { T2 } else { T3 });
        }
        self.vst(rd, 0, |g| g.c.get(T2));
        self.vst(rd, 1, |g| if q { g.c.get(T3) } else { g.c.i64c(0) });
    }

    /// local t: each lane of 2n bits keeps its low n bits, packed down
    /// (`mask` selects those low halves).
    fn pack(&mut self, t: u32, n: i64, mask: i64) {
        self.c.get(t);
        self.c.i64c(mask);
        self.c.i64_and();
        self.c.tee(t);
        if n < 32 {
            self.c.get(t);
            self.c.i64c(n);
            self.c.i64_shr_u();
            self.c.i64_or();
        }
        self.c.set(t);
    }

    /// local t = ((t >> n) & mask) | ((t & mask) << n)
    pub(super) fn swap_units(&mut self, t: u32, n: i64, mask: i64) {
        self.c.get(t);
        self.c.i64c(n);
        self.c.i64_shr_u();
        self.c.i64c(mask);
        self.c.i64_and();
        self.c.get(t);
        self.c.i64c(mask);
        self.c.i64_and();
        self.c.i64c(n);
        self.c.i64_shl();
        self.c.i64_or();
        self.c.set(t);
    }
}

/// The top bit of every lane of 8 << size bits in a 64-bit half.
fn lane_tops(size: u32) -> i64 {
    match size {
        0 => 0x8080_8080_8080_8080u64 as i64,
        1 => 0x8000_8000_8000_8000u64 as i64,
        _ => 0x8000_0000_8000_0000u64 as i64,
    }
}
