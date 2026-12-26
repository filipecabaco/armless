//! A64 integer instruction set: decoding and execution.
//!
//! Decoding follows the top-level encoding table of the Arm ARM (op0 = bits
//! 28..25). Anything not implemented raises an Undefined Instruction exception,
//! which is also what real hardware does for unallocated encodings.

use crate::bits::{bit, decode_bit_masks, field, ones, sext, trunc};
use std::sync::atomic::{
    fence,
    Ordering::{Acquire, Release, SeqCst},
};

use crate::board::Host;

use crate::cpu::{ec, Cpu, Event, Res, StopReason};
use crate::sysreg::{self as sr, id};

/// AddWithCarry: returns (result, N, Z, C, V).
#[inline(always)]
pub(crate) fn add_with_carry(
    x: u64,
    y: u64,
    carry: bool,
    sf: bool,
) -> (u64, bool, bool, bool, bool) {
    if sf {
        let (r1, c1) = x.overflowing_add(y);
        let (r, c2) = r1.overflowing_add(carry as u64);
        let v = ((x ^ r) & (y ^ r)) >> 63 != 0;
        (r, r >> 63 != 0, r == 0, c1 || c2, v)
    } else {
        let (x, y) = (x as u32, y as u32);
        let (r1, c1) = x.overflowing_add(y);
        let (r, c2) = r1.overflowing_add(carry as u32);
        let v = ((x ^ r) & (y ^ r)) >> 31 != 0;
        (r as u64, r >> 31 != 0, r == 0, c1 || c2, v)
    }
}

/// Shift a register operand (LSL/LSR/ASR/ROR) at the operand size.
#[inline(always)]
pub(crate) fn shift_reg(v: u64, kind: u32, amount: u32, sf: bool) -> u64 {
    if sf {
        let a = amount & 63;
        match kind {
            0 => v.wrapping_shl(a),
            1 => v.wrapping_shr(a),
            2 => ((v as i64).wrapping_shr(a)) as u64,
            _ => v.rotate_right(a),
        }
    } else {
        let v = v as u32;
        let a = amount & 31;
        (match kind {
            0 => v.wrapping_shl(a),
            1 => v.wrapping_shr(a),
            2 => ((v as i32).wrapping_shr(a)) as u32,
            _ => v.rotate_right(a),
        }) as u64
    }
}

/// ExtendReg: UXTB..SXTX followed by a left shift of 0..4.
#[inline(always)]
pub(crate) fn extend_reg(v: u64, option: u32, shift: u32) -> u64 {
    let e = match option {
        0 => v & 0xff,
        1 => v & 0xffff,
        2 => v & 0xffff_ffff,
        3 => v,
        4 => v as u8 as i8 as i64 as u64,
        5 => v as u16 as i16 as i64 as u64,
        6 => v as u32 as i32 as i64 as u64,
        _ => v,
    };
    e.wrapping_shl(shift)
}

impl<H: Host> Cpu<H> {
    pub(crate) fn execute(&mut self, insn: u32) -> Res<()> {
        match (insn >> 25) & 0xf {
            0b1000 | 0b1001 => self.dp_imm(insn),
            0b1010 | 0b1011 => self.branch_sys(insn),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.ldst(insn),
            0b0101 | 0b1101 => self.dp_reg(insn),
            0b0111 | 0b1111 => self.simd_fp(insn),
            _ => Err(Event::undefined()),
        }
    }

    #[inline(always)]
    pub(crate) fn cond_holds(&self, cond: u32) -> bool {
        let r = match cond >> 1 {
            0 => self.z,
            1 => self.c,
            2 => self.n,
            3 => self.v,
            4 => self.c && !self.z,
            5 => self.n == self.v,
            6 => self.n == self.v && !self.z,
            _ => true,
        };
        if cond & 1 != 0 && cond != 0xf {
            !r
        } else {
            r
        }
    }

    #[inline(always)]
    fn set_flags(&mut self, n: bool, z: bool, c: bool, v: bool) {
        self.n = n;
        self.z = z;
        self.c = c;
        self.v = v;
    }

    #[inline(always)]
    fn set_nz_logical(&mut self, r: u64, sf: bool) {
        let n = if sf { r >> 63 != 0 } else { (r >> 31) & 1 != 0 };
        self.set_flags(n, r == 0, false, false);
    }

    // ===================================================== data processing (imm)

    fn dp_imm(&mut self, insn: u32) -> Res<()> {
        match field(insn, 23, 3) {
            0b000 | 0b001 => self.adr(insn),
            0b010 => self.add_sub_imm(insn),
            0b100 => self.logical_imm(insn),
            0b101 => self.move_wide(insn),
            0b110 => self.bitfield_imm(insn),
            0b111 => self.extr(insn),
            _ => Err(Event::undefined()), // FEAT_MTE's ADDG and SUBG, FEAT_CSSC's SMAX and others
        }
    }

    /// ADR / ADRP
    #[inline(always)]
    pub(crate) fn adr(&mut self, insn: u32) -> Res<()> {
        self.adr_at(insn, self.pc);
        Ok(())
    }

    /// ADR / ADRP of the instruction at `pc`.
    #[inline(always)]
    pub(crate) fn adr_at(&mut self, insn: u32, pc: u64) {
        let rd = insn & 31;
        let immlo = field(insn, 29, 2) as u64;
        let immhi = field(insn, 5, 19) as u64;
        let imm = sext((immhi << 2) | immlo, 21);
        let v = if bit(insn, 31) {
            (pc & !0xfff).wrapping_add((imm << 12) as u64)
        } else {
            pc.wrapping_add(imm as u64)
        };
        self.wr(rd, v);
    }

    /// ADD/ADDS/SUB/SUBS (immediate)
    #[inline(always)]
    pub(crate) fn add_sub_imm(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let sub = bit(insn, 30);
        let set = bit(insn, 29);
        let mut imm = field(insn, 10, 12) as u64;
        if bit(insn, 22) {
            imm <<= 12;
        }
        let x = self.xs(rn);
        let (r, n, z, c, v) =
            if sub { add_with_carry(x, !imm, true, sf) } else { add_with_carry(x, imm, false, sf) };
        let r = trunc(r, sf);
        if set {
            self.set_flags(n, z, c, v);
            self.wr(rd, r);
        } else {
            self.ws(rd, r);
        }
        Ok(())
    }

    /// Logical (immediate)
    #[inline(always)]
    pub(crate) fn logical_imm(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let opc = field(insn, 29, 2);
        let nbit = field(insn, 22, 1);
        if !sf && nbit == 1 {
            return Err(Event::undefined());
        }
        let imm = decode_bit_masks(nbit, field(insn, 10, 6), field(insn, 16, 6), sf)
            .ok_or_else(Event::undefined)?;
        let x = self.xr(rn);
        let r = trunc(
            match opc {
                0 | 3 => x & imm,
                1 => x | imm,
                _ => x ^ imm,
            },
            sf,
        );
        if opc == 3 {
            self.set_nz_logical(r, sf);
            self.wr(rd, r);
        } else {
            self.ws(rd, r);
        }
        Ok(())
    }

    /// MOVN / MOVZ / MOVK
    #[inline(always)]
    pub(crate) fn move_wide(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let opc = field(insn, 29, 2);
        let hw = field(insn, 21, 2);
        if !sf && hw > 1 {
            return Err(Event::undefined());
        }
        let shift = hw * 16;
        let imm = (field(insn, 5, 16) as u64) << shift;
        let r = match opc {
            0 => !imm,
            2 => imm,
            3 => (self.xr(rd) & !(0xffffu64 << shift)) | imm,
            _ => return Err(Event::undefined()),
        };
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    /// SBFM / BFM / UBFM
    #[inline(always)]
    pub(crate) fn bitfield_imm(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let opc = field(insn, 29, 2);
        let nbit = bit(insn, 22);
        if nbit != sf || opc == 3 {
            return Err(Event::undefined());
        }
        let immr = field(insn, 16, 6);
        let imms = field(insn, 10, 6);
        let size = if sf { 64 } else { 32 };
        if !sf && (immr >= 32 || imms >= 32) {
            return Err(Event::undefined());
        }
        let src = trunc(self.xr(rn), sf);
        let r = self.bitfield(opc, src, self.xr(rd), immr, imms, size);
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    /// EXTR
    #[inline(always)]
    pub(crate) fn extr(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        if field(insn, 29, 2) != 0 || bit(insn, 22) != sf || bit(insn, 21) {
            return Err(Event::undefined());
        }
        let rm = field(insn, 16, 5);
        let lsb = field(insn, 10, 6);
        let (hi, lo) = (self.xr(rn), self.xr(rm));
        let r = if sf {
            if lsb == 0 {
                lo
            } else {
                (lo >> lsb) | (hi << (64 - lsb))
            }
        } else {
            if lsb >= 32 {
                return Err(Event::undefined());
            }
            let (hi, lo) = (hi as u32, lo as u32);
            (if lsb == 0 { lo } else { (lo >> lsb) | (hi << (32 - lsb)) }) as u64
        };
        self.wr(rd, r);
        Ok(())
    }

    pub(crate) fn bitfield(
        &self,
        opc: u32,
        src: u64,
        dst: u64,
        immr: u32,
        imms: u32,
        size: u32,
    ) -> u64 {
        if imms >= immr {
            // Extract bits [imms:immr] to the bottom.
            let width = imms - immr + 1;
            let f = (src >> immr) & ones(width);
            match opc {
                0 => (sext(f, width) as u64) & ones(size),
                1 => (dst & !ones(width)) | f,
                _ => f,
            }
        } else {
            // Insert the low imms+1 bits at position size-immr.
            let width = imms + 1;
            let pos = size - immr;
            let f = (src & ones(width)) << pos;
            match opc {
                0 => (sext(f, pos + width) as u64) & ones(size),
                1 => {
                    let mask = ones(width) << pos;
                    (dst & !mask) | f
                },
                _ => f,
            }
        }
    }

    // ================================================ branches, exceptions, system

    fn branch_sys(&mut self, insn: u32) -> Res<()> {
        if insn & 0x7c00_0000 == 0x1400_0000 {
            self.b_bl(insn)
        } else if insn & 0x7e00_0000 == 0x3400_0000 {
            self.cbz_cbnz(insn)
        } else if insn & 0x7e00_0000 == 0x3600_0000 {
            self.tbz_tbnz(insn)
        } else if insn & 0xff00_0010 == 0x5400_0000 {
            self.b_cond(insn)
        } else if insn & 0xff00_0000 == 0xd400_0000 {
            self.exception_gen(insn)
        } else if insn & 0xffc0_0000 == 0xd500_0000 {
            self.system(insn)
        } else if insn & 0xfe00_0000 == 0xd600_0000 {
            self.branch_reg(insn)
        } else {
            Err(Event::undefined())
        }
    }

    /// B / BL
    #[inline(always)]
    pub(crate) fn b_bl(&mut self, insn: u32) -> Res<()> {
        self.next_pc = self.b_bl_at(insn, self.pc);
        Ok(())
    }

    /// B / BL of the instruction at `pc`: where it goes.
    #[inline(always)]
    pub(crate) fn b_bl_at(&mut self, insn: u32, pc: u64) -> u64 {
        let off = sext((insn & 0x3ff_ffff) as u64, 26) << 2;
        if bit(insn, 31) {
            self.x[30] = pc.wrapping_add(4);
        }
        pc.wrapping_add(off as u64)
    }

    /// CBZ / CBNZ
    #[inline(always)]
    pub(crate) fn cbz_cbnz(&mut self, insn: u32) -> Res<()> {
        if let Some(target) = self.cbz_cbnz_at(insn, self.pc) {
            self.next_pc = target;
        }
        Ok(())
    }

    /// CBZ / CBNZ of the instruction at `pc`: where it goes if it is taken.
    #[inline(always)]
    pub(crate) fn cbz_cbnz_at(&self, insn: u32, pc: u64) -> Option<u64> {
        let sf = bit(insn, 31);
        let t = trunc(self.xr(insn & 31), sf);
        if (t == 0) != bit(insn, 24) {
            let off = sext(field(insn, 5, 19) as u64, 19) << 2;
            Some(pc.wrapping_add(off as u64))
        } else {
            None
        }
    }

    /// TBZ / TBNZ
    #[inline(always)]
    pub(crate) fn tbz_tbnz(&mut self, insn: u32) -> Res<()> {
        if let Some(target) = self.tbz_tbnz_at(insn, self.pc) {
            self.next_pc = target;
        }
        Ok(())
    }

    /// TBZ / TBNZ of the instruction at `pc`: where it goes if it is taken.
    #[inline(always)]
    pub(crate) fn tbz_tbnz_at(&self, insn: u32, pc: u64) -> Option<u64> {
        let b = (field(insn, 31, 1) << 5) | field(insn, 19, 5);
        let set = (self.xr(insn & 31) >> b) & 1 != 0;
        if set == bit(insn, 24) {
            let off = sext(field(insn, 5, 14) as u64, 14) << 2;
            Some(pc.wrapping_add(off as u64))
        } else {
            None
        }
    }

    /// B.cond
    #[inline(always)]
    pub(crate) fn b_cond(&mut self, insn: u32) -> Res<()> {
        if let Some(target) = self.b_cond_at(insn, self.pc) {
            self.next_pc = target;
        }
        Ok(())
    }

    /// B.cond of the instruction at `pc`: where it goes if it is taken.
    #[inline(always)]
    pub(crate) fn b_cond_at(&self, insn: u32, pc: u64) -> Option<u64> {
        if self.cond_holds(insn & 0xf) {
            let off = sext(field(insn, 5, 19) as u64, 19) << 2;
            Some(pc.wrapping_add(off as u64))
        } else {
            None
        }
    }

    fn exception_gen(&mut self, insn: u32) -> Res<()> {
        let opc = field(insn, 21, 3);
        let ll = insn & 3;
        let imm16 = field(insn, 5, 16);
        match (opc, ll) {
            (0, 1) => Err(Event::Sync {
                ec: ec::SVC64,
                iss: imm16,
                far: None,
                ret_next: true,
            }),
            // There is no EL2/EL3: HVC and SMC go to the emulated PSCI firmware.
            (0, 2) | (0, 3) => {
                if self.el == 0 {
                    return Err(Event::undefined());
                }
                self.psci_call()
            },
            (1, 0) => Err(Event::Sync {
                ec: ec::BRK64,
                iss: imm16,
                far: None,
                ret_next: false,
            }),
            (2, 0) => Err(Event::Stop(StopReason::Halt(imm16 as u16))),
            _ => Err(Event::undefined()),
        }
    }

    #[inline(always)]
    pub(crate) fn branch_reg(&mut self, insn: u32) -> Res<()> {
        let opc = field(insn, 21, 4);
        let op2 = field(insn, 16, 5);
        let op3 = field(insn, 10, 6);
        let rn = field(insn, 5, 5);
        let op4 = insn & 31;
        if op2 != 31 {
            return Err(Event::undefined());
        }
        match opc {
            0..=2 if op3 == 0 && op4 == 0 => {
                let target = self.xr(rn);
                if opc == 1 {
                    self.x[30] = self.pc.wrapping_add(4);
                }
                self.next_pc = target;
            },
            4 if op3 == 0 && rn == 31 && op4 == 0 => {
                // ERET
                if self.el == 0 {
                    return Err(Event::undefined());
                }
                self.eret();
            },
            _ => return Err(Event::undefined()),
        }
        Ok(())
    }

    fn system(&mut self, insn: u32) -> Res<()> {
        let l = bit(insn, 21);
        let op0 = field(insn, 19, 2);
        let op1 = field(insn, 16, 3);
        let crn = field(insn, 12, 4);
        let crm = field(insn, 8, 4);
        let op2 = field(insn, 5, 3);
        let rt = insn & 31;
        match op0 {
            0 => {
                if l {
                    return Err(Event::undefined());
                }
                match crn {
                    2 => {
                        // Hints: NOP, YIELD, WFE, WFI, SEV(L), BTI, PAC*, ...
                        if crm == 0 && self.machine.ncpus > 1 {
                            match op2 {
                                1 | 2 => {
                                    // WFE: waiting for another CPU (a lock, a
                                    // flag). YIELD (cpu_relax in spin loops)
                                    // too: let the CPU we wait for run.
                                    self.wfe();
                                    return Ok(());
                                },
                                4 => {
                                    self.sev();
                                    return Ok(());
                                },
                                5 => {
                                    self.event_register = true; // SEVL
                                    return Ok(());
                                },
                                _ => {},
                            }
                        }
                        if crm == 0 && op2 == 3 {
                            if self.el == 0 && self.sys.sctlr & (1 << 16) == 0 {
                                return Err(Event::Sync {
                                    ec: ec::WFX,
                                    iss: 0,
                                    far: None,
                                    ret_next: false,
                                });
                            }
                            return Err(Event::Wfi);
                        }
                        Ok(())
                    },
                    3 => {
                        // Barriers and CLREX
                        match op2 {
                            2 => self.set_excl(None),
                            4 => self.tlb_sync(), // DSB completes broadcast TLBIs
                            _ => {},
                        }
                        if self.machine.ncpus > 1 && matches!(op2, 4 | 5) {
                            // Order this CPU's memory accesses for the other threads.
                            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                        }
                        Ok(())
                    },
                    4 => {
                        // MSR (immediate) to PSTATE fields
                        if self.el == 0
                            && !(op1 == 3
                                && (op2 == 6 || op2 == 7)
                                && self.sys.sctlr & (1 << 9) != 0)
                        {
                            return Err(Event::undefined());
                        }
                        match (op1, op2) {
                            (0, 5) => {
                                self.spsel = crm & 1 != 0;
                            },
                            (3, 6) => {
                                // Masking never makes an interrupt takeable.
                                self.daif |= (crm << 6) & (0xf << 6);
                            },
                            (3, 7) => {
                                self.daif &= !((crm << 6) & (0xf << 6));
                                self.set_irq_dirty();
                            },
                            _ => {}, // PAN/UAO/DIT/SSBS... not implemented: ignore
                        }
                        Ok(())
                    },
                    _ => Ok(()),
                }
            },
            1 => {
                if l {
                    // SYSL: nothing implemented
                    return Err(Event::undefined());
                }
                self.sys_insn(insn, sr::key_of(insn), rt, crn)
            },
            _ => {
                let key = sr::key_of(insn);
                if self.el == 0 {
                    self.el0_sysreg(insn, key, l)?;
                }
                if l {
                    let v = self.read_sysreg(key)?;
                    self.wr(rt, v);
                } else {
                    let v = self.xr(rt);
                    self.write_sysreg(key, v)?;
                }
                Ok(())
            },
        }
    }

    /// Whether EL0 may make the MRS (`read`) or MSR of system register `key` (by `insn`), as the
    /// architecture says: the registers EL0 has always (NZCV, FPCR, FPSR, TPIDR_EL0, and reads of
    /// TPIDRRO_EL0 and DCZID_EL0), the ones SCTLR_EL1 and CNTKCTL_EL1 let it have (a trap to EL1
    /// when they don't), and UNDEFINED for every other.
    fn el0_sysreg(&self, insn: u32, key: u32, read: bool) -> Res<()> {
        const UMA: u64 = 1 << 9; // SCTLR_EL1: DAIF
        const UCT: u64 = 1 << 15; // SCTLR_EL1: CTR_EL0
        const EL0PCTEN: u64 = 1 << 0; // CNTKCTL_EL1: the physical counter (and CNTFRQ)
        const EL0VCTEN: u64 = 1 << 1; // the virtual counter (and CNTFRQ)
        const EL0VTEN: u64 = 1 << 8; // the virtual timer
        const EL0PTEN: u64 = 1 << 9; // the physical timer
        let (sctlr, cntkctl) = (self.sys.sctlr, self.sys.cntkctl);
        let allowed = match key {
            sr::NZCV | sr::FPCR | sr::FPSR | sr::TPIDR_EL0 => true,
            sr::TPIDRRO_EL0 | sr::DCZID_EL0 if read => true,
            sr::DAIF => sctlr & UMA != 0,
            sr::CTR_EL0 if read => sctlr & UCT != 0,
            sr::CNTFRQ_EL0 if read => cntkctl & (EL0PCTEN | EL0VCTEN) != 0,
            sr::CNTPCT_EL0 | sr::CNTPCTSS_EL0 if read => cntkctl & EL0PCTEN != 0,
            sr::CNTVCT_EL0 | sr::CNTVCTSS_EL0 if read => cntkctl & EL0VCTEN != 0,
            sr::CNTP_TVAL_EL0 | sr::CNTP_CTL_EL0 | sr::CNTP_CVAL_EL0 => cntkctl & EL0PTEN != 0,
            sr::CNTV_TVAL_EL0 | sr::CNTV_CTL_EL0 | sr::CNTV_CVAL_EL0 => cntkctl & EL0VTEN != 0,
            _ => return Err(Event::undefined()),
        };
        if allowed {
            Ok(())
        } else {
            Err(Self::sys_trap(insn))
        }
    }

    /// The exception of an MRS, MSR or SYS that EL1 keeps from EL0: EC 0x18, with the
    /// instruction's fields in the ISS (Op0, Op2, Op1, CRn, Rt, CRm, and 1 for a read), which is
    /// what a kernel decodes to emulate it (Linux does CTR_EL0 and the counters so).
    fn sys_trap(insn: u32) -> Event {
        let iss = field(insn, 19, 2) << 20
            | field(insn, 5, 3) << 17
            | field(insn, 16, 3) << 14
            | field(insn, 12, 4) << 10
            | (insn & 31) << 5
            | field(insn, 8, 4) << 1
            | bit(insn, 21) as u32;
        Event::Sync {
            ec: ec::SYS64,
            iss,
            far: None,
            ret_next: false,
        }
    }

    /// SYS instructions: cache maintenance, TLB invalidation, address translation.
    fn sys_insn(&mut self, insn: u32, key: u32, rt: u32, crn: u32) -> Res<()> {
        // (DC ZVA is EL0's whatever SCTLR_EL1.DZE says: the JIT zeroes the block inline, and
        // Linux and user mode both set DZE)
        if key == sr::DC_ZVA {
            let va = self.xr(rt) & !63;
            for i in 0..8 {
                self.write(va + i * 8, 8, 0, false)?;
            }
            return Ok(());
        }
        if self.el == 0 {
            // Cache maintenance to the point of coherency or unification, by address, as
            // SCTLR_EL1.UCI lets EL0 make it; nothing else
            const UCI: u64 = 1 << 26;
            match key {
                sr::IC_IVAU
                | sr::DC_CVAC
                | sr::DC_CVAU
                | sr::DC_CVAP
                | sr::DC_CVADP
                | sr::DC_CIVAC => {
                    if self.sys.sctlr & UCI == 0 {
                        return Err(Self::sys_trap(insn));
                    }
                },
                _ => return Err(Event::undefined()),
            }
        }
        match crn {
            8 => {
                // TLBI: by VA (VAE1, VAAE1, VALE1, VAALE1) drops one page; the
                // inner-shareable forms (CRm = 3) reach every CPU.
                let page = match key & 7 {
                    1 | 3 | 5 | 7 => Self::tlbi_operand_page(self.xr(rt)),
                    _ => crate::smp::TLB_ALL,
                };
                if (key >> 3) & 0xf == 3 {
                    self.tlbi_broadcast(page);
                } else if page == crate::smp::TLB_ALL {
                    self.tlb_flush();
                } else {
                    self.tlb_flush_page(page);
                }
            },
            7 => match key {
                sr::AT_S1E1R => self.address_translate(self.xr(rt), false, false),
                sr::AT_S1E1W => self.address_translate(self.xr(rt), true, false),
                sr::AT_S1E0R => self.address_translate(self.xr(rt), false, true),
                sr::AT_S1E0W => self.address_translate(self.xr(rt), true, true),
                // With several CPUs, other CPUs' JIT code must follow
                // instruction-cache invalidations (CTR_EL0.DIC is 0 then).
                sr::IC_IVAU if self.machine.ncpus > 1 => {
                    // A VA that doesn't translate faults, for the guest to map the page (or its
                    // access flag) and make the invalidation again. As any cache maintenance by
                    // VA, the abort says CM and WnR.
                    // One that does but isn't EL0's to read (code may be execute-only) doesn't.
                    let (va, acc) = (self.xr(rt), crate::mmu::Access::Read);
                    let pa = match self.translate(va, acc, false) {
                        Err(Event::Sync { ec, iss, far, ret_next }) => match self.walk(va, acc) {
                            Ok(w) => w.pa,
                            Err(_) => {
                                return Err(Event::Sync {
                                    ec,
                                    iss: iss | 1 << 8 | 1 << 6,
                                    far,
                                    ret_next,
                                })
                            },
                        },
                        pa => pa?,
                    };
                    let page = (pa >> 12) as u32;
                    self.jit
                        .invalidate_page_by(page as usize, crate::jit::Inval::IcLocal);
                    // The other CPUs are told only of a page one of them holds code from
                    // (`code_pages`, as a device's DMA is): a guest's own JIT invalidates far
                    // more pages than armless ever ran (Bun's JavaScriptCore: two million in
                    // one command), and each entry costs every CPU, past CODE_RING all its code.
                    // The flag is cleared as every CPU drops the page; decoding it again sets it.
                    let held = self
                        .machine
                        .code_pages
                        .get(page as usize)
                        .is_none_or(|f| f.swap(0, std::sync::atomic::Ordering::Relaxed) != 0);
                    if held {
                        self.machine.invalidate_code(page, self.index);
                    }
                    // The block running may be this page's: an ISB after must leave it
                    self.set_irq_dirty();
                },
                sr::IC_IALLU | sr::IC_IALLUIS if self.machine.ncpus > 1 => {
                    self.jit.flush_all();
                    self.machine.invalidate_code(smp_code_all(), self.index);
                    self.set_irq_dirty();
                },
                _ => {}, // other IC/DC maintenance: caches are coherent
            },
            _ => {},
        }
        Ok(())
    }

    pub fn read_sysreg(&mut self, key: u32) -> Res<u64> {
        let s = &self.sys;
        Ok(match key {
            sr::MIDR_EL1 => id::MIDR,
            sr::MPIDR_EL1 => {
                if self.machine.ncpus == 1 {
                    id::MPIDR
                } else {
                    // Multiprocessor: U = 0, Aff0 = CPU number
                    0x8000_0000 | self.index as u64
                }
            },
            sr::REVIDR_EL1 => 0,
            sr::ID_AA64PFR0_EL1 => id::AA64PFR0,
            // Physical addresses past 32 bits only for a machine with RAM up there
            sr::ID_AA64MMFR0_EL1 => {
                id::AA64MMFR0
                    | if self.mem.end() > crate::board::HIGH_RAM_BASE {
                        crate::board::PA_RANGE_36
                    } else {
                        0
                    }
            },
            sr::ID_AA64DFR0_EL1 => id::AA64DFR0,
            sr::ID_AA64ISAR0_EL1 => id::AA64ISAR0,
            sr::ID_AA64MMFR1_EL1 | sr::ID_AA64MMFR2_EL1 => 0,
            // With several CPUs DIC is 0: software must invalidate the
            // instruction cache after writing code, which tells other CPUs' JIT.
            sr::CTR_EL0 => {
                if self.machine.ncpus > 1 {
                    // DIC = 0, and 4 KiB instruction-cache "lines" (IminLine
                    // = log2(1024 words)): software then issues one IC IVAU
                    // per page, the granule other CPUs' JIT code is dropped at.
                    (id::CTR & !(1 << 29) & !0xf) | 10
                } else {
                    id::CTR
                }
            },
            sr::DCZID_EL0 => id::DCZID,
            sr::CLIDR_EL1 => id::CLIDR,
            sr::CCSIDR_EL1 => 0,
            sr::CSSELR_EL1 => s.csselr,
            sr::SCTLR_EL1 => s.sctlr,
            sr::CPACR_EL1 => s.cpacr,
            sr::TTBR0_EL1 => s.ttbr0,
            sr::TTBR1_EL1 => s.ttbr1,
            sr::TCR_EL1 => s.tcr,
            sr::SPSR_EL1 => s.spsr,
            sr::ELR_EL1 => s.elr,
            sr::SP_EL0 => {
                if self.el == 1 && !self.spsel {
                    return Err(Event::undefined());
                }
                self.sp_el0
            },
            sr::SPSEL => self.spsel as u64,
            sr::CURRENT_EL => (self.el as u64) << 2,
            sr::NZCV => self.nzcv(),
            sr::DAIF => self.daif as u64,
            sr::PAN | sr::UAO => 0,
            sr::FPCR => s.fpcr,
            sr::FPSR => s.fpsr,
            sr::ESR_EL1 => s.esr,
            sr::FAR_EL1 => s.far,
            sr::PAR_EL1 => s.par,
            sr::MAIR_EL1 => s.mair,
            sr::VBAR_EL1 => s.vbar,
            sr::ISR_EL1 => (self.irq_asserted() as u64) << 7,
            sr::CONTEXTIDR_EL1 => s.contextidr,
            sr::TPIDR_EL1 => s.tpidr_el1,
            sr::TPIDR_EL0 => s.tpidr_el0,
            sr::TPIDRRO_EL0 => s.tpidrro_el0,
            sr::CNTKCTL_EL1 => s.cntkctl,
            sr::CNTFRQ_EL0 => self.machine.timer_freq.load(std::sync::atomic::Ordering::Relaxed),
            sr::CNTPCT_EL0 | sr::CNTVCT_EL0 | sr::CNTPCTSS_EL0 | sr::CNTVCTSS_EL0 => self.counter(),
            sr::CNTV_CTL_EL0 | sr::CNTP_CTL_EL0 => {
                self.update_timers();
                if key == sr::CNTV_CTL_EL0 {
                    self.sys.cntv_ctl
                } else {
                    self.sys.cntp_ctl
                }
            },
            sr::CNTV_CVAL_EL0 => s.cntv_cval,
            sr::CNTP_CVAL_EL0 => s.cntp_cval,
            sr::CNTV_TVAL_EL0 | sr::CNTP_TVAL_EL0 => {
                let cval = if key == sr::CNTV_TVAL_EL0 { s.cntv_cval } else { s.cntp_cval };
                cval.wrapping_sub(self.counter()) & 0xffff_ffff
            },
            sr::OSLSR_EL1 => 0x8, // OS lock implemented, unlocked
            _ => *s.other.get(&key).unwrap_or(&0),
        })
    }

    pub fn write_sysreg(&mut self, key: u32, v: u64) -> Res<()> {
        match key {
            sr::SCTLR_EL1 => {
                self.sys.sctlr = v;
                self.tlb_flush();
            },
            sr::CPACR_EL1 => self.sys.cpacr = v,
            sr::TTBR0_EL1 => {
                self.sys.ttbr0 = v;
                self.ttbr_changed();
            },
            sr::TTBR1_EL1 => {
                self.sys.ttbr1 = v;
                self.ttbr_changed();
            },
            sr::TCR_EL1 => {
                self.sys.tcr = v;
                self.tlb_flush();
            },
            sr::SPSR_EL1 => self.sys.spsr = v,
            sr::ELR_EL1 => self.sys.elr = v,
            sr::SP_EL0 => {
                if self.el == 1 && !self.spsel {
                    return Err(Event::undefined());
                }
                self.sp_el0 = v;
            },
            sr::SP_EL1 => return Err(Event::undefined()),
            sr::SPSEL => self.spsel = v & 1 != 0,
            sr::NZCV => self.set_nzcv(v),
            sr::DAIF => {
                self.daif = (v as u32) & (0xf << 6);
                if self.daif & (1 << 7) == 0 {
                    self.set_irq_dirty();
                }
            },
            sr::FPCR => self.sys.fpcr = v,
            sr::FPSR => self.sys.fpsr = v,
            sr::ESR_EL1 => self.sys.esr = v,
            sr::FAR_EL1 => self.sys.far = v,
            sr::PAR_EL1 => self.sys.par = v,
            sr::MAIR_EL1 => self.sys.mair = v,
            sr::VBAR_EL1 => self.sys.vbar = v & !0x7ff,
            sr::CONTEXTIDR_EL1 => self.sys.contextidr = v,
            sr::TPIDR_EL1 => self.sys.tpidr_el1 = v,
            sr::TPIDR_EL0 => self.sys.tpidr_el0 = v,
            sr::TPIDRRO_EL0 => {
                if self.el == 0 {
                    return Err(Event::undefined());
                }
                self.sys.tpidrro_el0 = v
            },
            sr::CNTKCTL_EL1 => self.sys.cntkctl = v,
            sr::CSSELR_EL1 => self.sys.csselr = v,
            sr::CNTV_CTL_EL0 => {
                self.sys.cntv_ctl = (self.sys.cntv_ctl & 4) | (v & 3);
                self.update_timers();
            },
            sr::CNTP_CTL_EL0 => {
                self.sys.cntp_ctl = (self.sys.cntp_ctl & 4) | (v & 3);
                self.update_timers();
            },
            sr::CNTV_CVAL_EL0 => {
                self.sys.cntv_cval = v;
                self.update_timers();
            },
            sr::CNTP_CVAL_EL0 => {
                self.sys.cntp_cval = v;
                self.update_timers();
            },
            sr::CNTV_TVAL_EL0 | sr::CNTP_TVAL_EL0 => {
                let cval = self.counter().wrapping_add(v as u32 as i32 as i64 as u64);
                if key == sr::CNTV_TVAL_EL0 {
                    self.sys.cntv_cval = cval;
                } else {
                    self.sys.cntp_cval = cval;
                }
                self.update_timers();
            },
            // Read-only identification and status registers ignore writes.
            sr::MIDR_EL1
            | sr::MPIDR_EL1
            | sr::CTR_EL0
            | sr::DCZID_EL0
            | sr::CURRENT_EL
            | sr::ISR_EL1
            | sr::CNTFRQ_EL0
            | sr::CNTPCT_EL0
            | sr::CNTVCT_EL0 => {},
            _ => {
                self.sys.other.insert(key, v);
            },
        }
        Ok(())
    }

    // ===================================================== loads and stores

    fn ldst(&mut self, insn: u32) -> Res<()> {
        if bit(insn, 26) {
            return self.simd_ldst(insn);
        }
        if insn & 0x3f00_0000 == 0x0800_0000 {
            self.ldst_exclusive(insn)
        } else if insn & 0x3b00_0000 == 0x1800_0000 {
            self.ldr_literal(insn)
        } else if insn & 0x3800_0000 == 0x2800_0000 {
            self.ldst_pair(insn)
        } else if insn & 0x3800_0000 == 0x3800_0000 {
            self.ldst_reg(insn)
        } else {
            Err(Event::undefined())
        }
    }

    /// LDR (literal)
    #[inline(always)]
    pub(crate) fn ldr_literal(&mut self, insn: u32) -> Res<()> {
        let off = sext(field(insn, 5, 19) as u64, 19) << 2;
        let addr = self.pc.wrapping_add(off as u64);
        let rt = insn & 31;
        match field(insn, 30, 2) {
            0 => {
                let v = self.read(addr, 4, false)?;
                self.wr(rt, v);
            },
            1 => {
                let v = self.read(addr, 8, false)?;
                self.wr(rt, v);
            },
            2 => {
                let v = self.read(addr, 4, false)?;
                self.wr(rt, v as u32 as i32 as i64 as u64);
            },
            _ => {}, // PRFM
        }
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn ldst_pair(&mut self, insn: u32) -> Res<()> {
        let opc = field(insn, 30, 2);
        let mode = field(insn, 23, 2);
        let load = bit(insn, 22);
        let rt2 = field(insn, 10, 5);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        let (size, signed) = match (opc, load) {
            (0, _) => (4u32, false),
            (2, _) => (8, false),
            (1, true) if mode != 0 => (4, true), // LDPSW (there is no LDNPSW)
            _ => return Err(Event::undefined()),
        };
        let imm = sext(field(insn, 15, 7) as u64, 7) * size as i64;
        let base = self.xs(rn);
        let addr = if mode == 1 { base } else { base.wrapping_add(imm as u64) };
        if load {
            let a = self.read(addr, size, false)?;
            let b = self.read(addr.wrapping_add(size as u64), size, false)?;
            let fix = |v: u64| if signed { v as u32 as i32 as i64 as u64 } else { v };
            self.wr(rt, fix(a));
            self.wr(rt2, fix(b));
        } else {
            let (a, b) = (self.xr(rt), self.xr(rt2));
            self.write(addr, size, a, false)?;
            self.write(addr.wrapping_add(size as u64), size, b, false)?;
        }
        if mode == 1 || mode == 3 {
            self.ws(rn, base.wrapping_add(imm as u64));
        }
        Ok(())
    }

    fn ldst_reg(&mut self, insn: u32) -> Res<()> {
        if bit(insn, 24) {
            self.ldst_uimm(insn)
        } else if !bit(insn, 21) {
            self.ldst_imm9(insn)
        } else if field(insn, 10, 2) == 2 {
            self.ldst_regoff(insn)
        } else if field(insn, 10, 2) == 0 {
            self.atomic_memop(insn)
        } else {
            Err(Event::undefined()) // LDRAA/LDRAB (pointer authentication)
        }
    }

    /// Before an LSE atomic that is a load-acquire (`acquire`), with several CPUs: a full fence, as
    /// before LDAR, for what it reads not to be from before an earlier store-release. The host's
    /// own atomics order it only with stores that are atomic there, which a guest's STLR is not.
    fn fence_acquiring_atomic(&self, acquire: bool) {
        if acquire && self.machine.ncpus > 1 {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// LDADD, LDCLR, LDEOR, LDSET, LD{S,U}{MAX,MIN} and SWP (LSE), with their acquire and
    /// release forms; ST<op> is LD<op> with XZR as the destination.
    fn atomic_memop(&mut self, insn: u32) -> Res<()> {
        let bytes = 1u32 << field(insn, 30, 2);
        let o3 = bit(insn, 15);
        let opc = field(insn, 12, 3);
        let rs = field(insn, 16, 5);
        let rt = insn & 31;
        if o3 && opc != 0 {
            return Err(Event::undefined()); // LDAPR (RCpc) and unallocated
        }
        let bits = bytes * 8;
        let mask = crate::bits::ones(bits);
        let v = self.xr(rs) & mask;
        let addr = self.xs(field(insn, 5, 5));
        let s = |x: u64| sext(x, bits);
        self.fence_acquiring_atomic(bit(insn, 23));
        let old = self.atomic_rmw(addr, bytes, |old| {
            Some(match (o3, opc) {
                (true, _) => v,
                (_, 0) => old.wrapping_add(v) & mask,
                (_, 1) => old & !v,
                (_, 2) => old ^ v,
                (_, 3) => old | v,
                (_, 4) => s(old).max(s(v)) as u64 & mask,
                (_, 5) => s(old).min(s(v)) as u64 & mask,
                (_, 6) => old.max(v),
                _ => old.min(v),
            })
        })?;
        self.wr(rt, old);
        Ok(())
    }

    /// CAS, CASA, CASL, CASAL (and the B and H forms).
    fn cas(&mut self, insn: u32) -> Res<()> {
        let bytes = 1u32 << field(insn, 30, 2);
        let rs = field(insn, 16, 5);
        let rt = insn & 31;
        let mask = crate::bits::ones(bytes * 8);
        let (cmp, new) = (self.xr(rs) & mask, self.xr(rt) & mask);
        let addr = self.xs(field(insn, 5, 5));
        self.fence_acquiring_atomic(bit(insn, 22));
        let old = self.atomic_rmw(addr, bytes, |old| (old == cmp).then_some(new))?;
        self.wr(rs, old);
        Ok(())
    }

    /// CASP, CASPA, CASPL, CASPAL: a pair of even/odd registers.
    fn casp(&mut self, insn: u32) -> Res<()> {
        let wide = bit(insn, 30);
        let rs = field(insn, 16, 5);
        let rt = insn & 31;
        if rs & 1 != 0 || rt & 1 != 0 {
            return Err(Event::undefined());
        }
        let addr = self.xs(field(insn, 5, 5));
        self.fence_acquiring_atomic(bit(insn, 22));
        if !wide {
            // Two words: one 64-bit compare-and-swap, the first register at the lower address.
            let pair = |r: u32, cpu: &Self| (cpu.xr(r) as u32 as u64) | (cpu.xr(r + 1) << 32);
            let (cmp, new) = (pair(rs, self), pair(rt, self));
            let old = self.atomic_rmw(addr, 8, |old| (old == cmp).then_some(new))?;
            self.wr(rs, old as u32 as u64);
            self.wr(rs + 1, old >> 32);
            return Ok(());
        }
        if !addr.is_multiple_of(16) {
            return Err(self.alignment_fault(addr));
        }
        let pa = self.translate(addr, crate::mmu::Access::Write, false)?;
        let (c1, c2) = (self.xr(rs), self.xr(rs + 1));
        let (n1, n2) = (self.xr(rt), self.xr(rt + 1));
        let (a, b) = if self.machine.ncpus > 1 && self.mem.holds(pa, 16) {
            let wide = |lo: u64, hi: u64| lo as u128 | (hi as u128) << 64;
            let old = self.ram_cmpxchg_pair(pa, wide(c1, c2), wide(n1, n2));
            (old as u64, (old >> 64) as u64)
        } else {
            // One CPU, or not RAM: ordinary reads and writes
            let second = addr.wrapping_add(8);
            let (a, b) = (self.read(addr, 8, false)?, self.read(second, 8, false)?);
            if a == c1 && b == c2 {
                self.write(addr, 8, n1, false)?;
                self.write(second, 8, n2, false)?;
            }
            (a, b)
        };
        self.wr(rs, a);
        self.wr(rs + 1, b);
        Ok(())
    }

    /// LDR/STR (unsigned scaled 12-bit offset)
    #[inline(always)]
    pub(crate) fn ldst_uimm(&mut self, insn: u32) -> Res<()> {
        let size_log = field(insn, 30, 2);
        let base = self.xs(field(insn, 5, 5));
        let addr = base.wrapping_add((field(insn, 10, 12) as u64) << size_log);
        self.ldst_access(insn, addr, None, false)
    }

    /// LDUR/STUR, post- and pre-indexed, LDTR/STTR (signed 9-bit offset)
    #[inline(always)]
    pub(crate) fn ldst_imm9(&mut self, insn: u32) -> Res<()> {
        let base = self.xs(field(insn, 5, 5));
        let imm = sext(field(insn, 12, 9) as u64, 9) as u64;
        let (addr, writeback, unpriv) = match field(insn, 10, 2) {
            0 => (base.wrapping_add(imm), None, false), // LDUR/STUR
            1 => (base, Some(base.wrapping_add(imm)), false),
            2 => (base.wrapping_add(imm), None, true), // LDTR/STTR
            _ => {
                let a = base.wrapping_add(imm);
                (a, Some(a), false)
            },
        };
        self.ldst_access(insn, addr, writeback, unpriv)
    }

    /// LDR/STR (register offset)
    #[inline(always)]
    pub(crate) fn ldst_regoff(&mut self, insn: u32) -> Res<()> {
        let size_log = field(insn, 30, 2);
        let base = self.xs(field(insn, 5, 5));
        let rm = field(insn, 16, 5);
        let option = field(insn, 13, 3);
        if option & 2 == 0 {
            return Err(Event::undefined());
        }
        let shift = if bit(insn, 12) { size_log } else { 0 };
        let addr = base.wrapping_add(extend_reg(self.xr(rm), option, shift));
        self.ldst_access(insn, addr, None, false)
    }

    /// The access of a load or store of a general register at `addr`, then the writeback.
    #[inline(always)]
    fn ldst_access(
        &mut self,
        insn: u32,
        addr: u64,
        writeback: Option<u64>,
        unpriv: bool,
    ) -> Res<()> {
        let size_log = field(insn, 30, 2);
        let opc = field(insn, 22, 2);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        let bytes = 1u32 << size_log;
        match opc {
            0 => {
                let v = self.xr(rt);
                self.write(addr, bytes, v, unpriv)?;
            },
            1 => {
                let v = self.read(addr, bytes, unpriv)?;
                self.wr(rt, v);
            },
            2 => {
                if size_log == 3 {
                    // PRFM/PRFUM: only without writeback or unprivileged access
                    if writeback.is_some() || unpriv {
                        return Err(Event::undefined());
                    }
                    return Ok(());
                } else {
                    let v = self.read(addr, bytes, unpriv)?;
                    self.wr(rt, sext(v, bytes * 8) as u64);
                }
            },
            _ => {
                if size_log >= 2 {
                    return Err(Event::undefined());
                }
                let v = self.read(addr, bytes, unpriv)?;
                self.wr(rt, sext(v, bytes * 8) as u64 & 0xffff_ffff);
            },
        }
        if let Some(wb) = writeback {
            self.ws(rn, wb);
        }
        Ok(())
    }

    /// LDXR/STXR/LDAXR/STLXR (+pair forms), LDAR/STLR.
    fn ldst_exclusive(&mut self, insn: u32) -> Res<()> {
        let size_log = field(insn, 30, 2);
        let o2 = bit(insn, 23);
        let load = bit(insn, 22);
        let o1 = bit(insn, 21);
        let rs = field(insn, 16, 5);
        let rt2 = field(insn, 10, 5);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        let bytes = 1u32 << size_log;
        if o1 && rt2 == 31 && (o2 || size_log < 2) {
            // LSE compare-and-swap: CAS (o2), CASP (sizes 0 and 1, which LDXP/STXP don't use)
            return if o2 { self.cas(insn) } else { self.casp(insn) };
        }
        let addr = self.xs(rn);
        // LDAR/STLR: Rs and Rt2 must be all ones (UNDEFINED otherwise, as in QEMU).
        if o2 && (rs != 31 || rt2 != 31) {
            return Err(Event::undefined());
        }
        if o2 {
            if o1 || !bit(insn, 15) {
                // LDLAR/STLLR (LORegions): not implemented.
                return Err(Event::undefined());
            }
            // Unaligned to its size: an Alignment fault, whatever SCTLR_EL1.A says (without
            // FEAT_LSE2, which ID_AA64MMFR2_EL1 doesn't claim)
            if !addr.is_multiple_of(bytes as u64) {
                return Err(self.alignment_fault_as(addr, !load));
            }
            // LDAR/STLR: ordinary accesses on a single core. With several: a release fence
            // before the store-release; around the load-acquire, a full fence before it (so that
            // it isn't reordered with an earlier store-release, which Arm forbids: RCsc) and
            // an acquire fence after it.
            let smp = self.machine.ncpus > 1;
            if load {
                if smp {
                    fence(SeqCst);
                }
                let v = self.read(addr, bytes, false)?;
                if smp {
                    fence(Acquire);
                }
                self.wr(rt, v);
            } else {
                let v = self.xr(rt);
                if smp {
                    fence(Release);
                }
                self.write(addr, bytes, v, false)?;
            }
            return Ok(());
        }
        if o1 && size_log < 2 {
            return Err(Event::undefined());
        }
        // An exclusive unaligned to all it accesses (a pair: both registers) is an Alignment
        // fault, before the monitor is looked at: a store-exclusive raises it too
        let span = if o1 { 2 * bytes } else { bytes } as u64;
        if !addr.is_multiple_of(span) {
            return Err(self.alignment_fault_as(addr, !load));
        }
        let smp = self.machine.ncpus > 1;
        if load {
            let pa = self.translate(addr, crate::mmu::Access::Read, false)?;
            // LDAXR and LDAXP (o0) are load-acquires: fenced as LDAR is
            let acquire = smp && bit(insn, 15);
            if acquire {
                fence(SeqCst);
            }
            if o1 {
                let a = self.read(addr, bytes, false)?;
                let b = self.read(addr.wrapping_add(bytes as u64), bytes, false)?;
                self.wr(rt, a);
                self.wr(rt2, b);
                self.excl_value = a;
                self.excl_value2 = b;
            } else {
                let v = self.read(addr, bytes, false)?;
                self.wr(rt, v);
                self.excl_value = v;
            }
            if acquire {
                fence(Acquire);
            }
            self.excl_size = bytes;
            self.set_excl(Some(pa));
        } else {
            let pa = self.translate(addr, crate::mmu::Access::Write, false)?;
            let ok = if smp {
                // Several CPUs: the store succeeds if memory still holds what
                // the load-exclusive saw (compare-and-swap, as QEMU does).
                self.excl().is_some_and(|e| e == pa)
                    && self.store_exclusive_smp(addr, pa, bytes, o1, rt, rt2)?
            } else {
                // (The value too: compiled code may have left the monitor armed over a plain store)
                let ok = self.excl().is_some_and(|e| e & !0x3f == pa & !0x3f)
                    && self.read(addr, bytes, false)? == self.excl_value
                    && (!o1 || self.read(addr.wrapping_add(bytes as u64), bytes, false)? == self.excl_value2);
                if ok {
                    if o1 {
                        let (a, b) = (self.xr(rt), self.xr(rt2));
                        self.write(addr, bytes, a, false)?;
                        self.write(addr.wrapping_add(bytes as u64), bytes, b, false)?;
                    } else {
                        let v = self.xr(rt);
                        self.write(addr, bytes, v, false)?;
                    }
                }
                ok
            };
            self.set_excl(None);
            self.wr(rs, (!ok) as u64);
        }
        Ok(())
    }

    /// STXR/STXP with several CPUs; returns whether the store happened.
    fn store_exclusive_smp(
        &mut self,
        addr: u64,
        pa: u64,
        bytes: u32,
        pair: bool,
        rt: u32,
        rt2: u32,
    ) -> Res<bool> {
        if !pair {
            let new = self.xr(rt);
            let locked = self.pair_locked();
            let _guard = locked.as_ref().map(|m| m.pair_lock(pa).lock());
            return match self.ram_cmpxchg(pa, bytes, self.excl_value, new) {
                Some(ok) => {
                    if ok {
                        // Only the words written: code next to the lock word stays compiled
                        self.code_written(pa, bytes);
                    }
                    Ok(ok)
                },
                None => {
                    // Not RAM: no atomicity to offer, just store (unaligned faulted already)
                    self.write(addr, bytes, new, false)?;
                    Ok(true)
                },
            };
        }
        let (a, b) = (self.xr(rt), self.xr(rt2));
        if !self.mem.holds(pa, 2 * bytes as u64) {
            // Not RAM, as above
            self.write(addr, bytes, a, false)?;
            self.write(addr.wrapping_add(bytes as u64), bytes, b, false)?;
            return Ok(true);
        }
        if bytes == 4 {
            // Two words: one 64-bit compare-and-swap, the first register at the lower address
            let join = |lo: u64, hi: u64| (lo as u32 as u64) | hi << 32;
            let locked = self.pair_locked();
            let _guard = locked.as_ref().map(|m| m.pair_lock(pa).lock());
            let expected = join(self.excl_value, self.excl_value2);
            let ok = self.ram_cmpxchg(pa, 8, expected, join(a, b)) == Some(true);
            if ok {
                self.code_written(pa, 8);
            }
            return Ok(ok);
        }
        let join = |lo: u64, hi: u64| lo as u128 | (hi as u128) << 64;
        let expected = join(self.excl_value, self.excl_value2);
        Ok(self.ram_cmpxchg_pair(pa, expected, join(a, b)) == expected)
    }

    // ===================================================== data processing (reg)


    fn dp_reg(&mut self, insn: u32) -> Res<()> {
        if insn & 0x1f00_0000 == 0x0a00_0000 {
            self.logical_shifted(insn)
        } else if insn & 0x1f20_0000 == 0x0b00_0000 {
            self.add_sub_shifted(insn)
        } else if insn & 0x1f20_0000 == 0x0b20_0000 {
            self.add_sub_extended(insn)
        } else if insn & 0x1fe0_0000 == 0x1a00_0000 {
            self.adc_sbc(insn)
        } else if insn & 0x1fe0_0000 == 0x1a40_0000 {
            self.cond_compare(insn)
        } else if insn & 0x1fe0_0000 == 0x1a80_0000 {
            self.cond_select(insn)
        } else if insn & 0x5fe0_0000 == 0x1ac0_0000 {
            self.dp_2src_leaf(insn)
        } else if insn & 0x5fe0_0000 == 0x5ac0_0000 {
            self.dp_1src_leaf(insn)
        } else if insn & 0x1f00_0000 == 0x1b00_0000 {
            self.dp_3src_leaf(insn)
        } else {
            Err(Event::undefined())
        }
    }

    /// Logical (shifted register)
    #[inline(always)]
    pub(crate) fn logical_shifted(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        let opc = field(insn, 29, 2);
        let imm6 = field(insn, 10, 6);
        if !sf && imm6 >= 32 {
            return Err(Event::undefined());
        }
        let mut op2 = shift_reg(self.xr(rm), field(insn, 22, 2), imm6, sf);
        if bit(insn, 21) {
            op2 = !op2;
        }
        let x = self.xr(rn);
        let r = trunc(
            match opc {
                0 | 3 => x & op2,
                1 => x | op2,
                _ => x ^ op2,
            },
            sf,
        );
        if opc == 3 {
            self.set_nz_logical(r, sf);
        }
        self.wr(rd, r);
        Ok(())
    }

    /// ADD/SUB (shifted register)
    #[inline(always)]
    pub(crate) fn add_sub_shifted(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        let kind = field(insn, 22, 2);
        let imm6 = field(insn, 10, 6);
        if kind == 3 || (!sf && imm6 >= 32) {
            return Err(Event::undefined());
        }
        let op2 = shift_reg(self.xr(rm), kind, imm6, sf);
        let r = self.addsub(insn, self.xr(rn), op2, sf);
        self.wr(rd, r);
        Ok(())
    }

    /// ADD/SUB (extended register)
    #[inline(always)]
    pub(crate) fn add_sub_extended(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        let imm3 = field(insn, 10, 3);
        if imm3 > 4 || field(insn, 22, 2) != 0 {
            return Err(Event::undefined());
        }
        let op2 = trunc(extend_reg(self.xr(rm), field(insn, 13, 3), imm3), sf);
        let r = self.addsub(insn, self.xs(rn), op2, sf);
        if bit(insn, 29) {
            self.wr(rd, r);
        } else {
            self.ws(rd, r);
        }
        Ok(())
    }

    /// ADC/SBC
    #[inline(always)]
    pub(crate) fn adc_sbc(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if field(insn, 10, 6) != 0 {
            return Err(Event::undefined());
        }
        let mut y = self.xr(rm);
        if bit(insn, 30) {
            y = !y;
        }
        let (r, n, z, c, v) = add_with_carry(self.xr(rn), y, self.c, sf);
        if bit(insn, 29) {
            self.set_flags(n, z, c, v);
        }
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    /// CCMN/CCMP (register or immediate)
    #[inline(always)]
    pub(crate) fn cond_compare(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if !bit(insn, 29) || bit(insn, 10) || bit(insn, 4) {
            return Err(Event::undefined());
        }
        let cond = field(insn, 12, 4);
        if self.cond_holds(cond) {
            let y = if bit(insn, 11) { rm as u64 } else { self.xr(rm) };
            // CMP (bit 30) or CMN, setting the flags (bit 29 is set)
            self.addsub(insn, self.xr(rn), y, sf);
        } else {
            self.set_nzcv(((insn & 0xf) as u64) << 28);
        }
        Ok(())
    }

    /// CSEL/CSINC/CSINV/CSNEG
    #[inline(always)]
    pub(crate) fn cond_select(&mut self, insn: u32) -> Res<()> {
        let sf = bit(insn, 31);
        let rd = insn & 31;
        let rn = field(insn, 5, 5);
        let rm = field(insn, 16, 5);
        if bit(insn, 29) || bit(insn, 11) {
            return Err(Event::undefined());
        }
        let op = bit(insn, 30);
        let o2 = bit(insn, 10);
        let r = if self.cond_holds(field(insn, 12, 4)) {
            self.xr(rn)
        } else {
            let m = self.xr(rm);
            match (op, o2) {
                (false, false) => m,
                (false, true) => m.wrapping_add(1),
                (true, false) => !m,
                (true, true) => m.wrapping_neg(),
            }
        };
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    #[inline(always)]
    fn addsub(&mut self, insn: u32, x: u64, y: u64, sf: bool) -> u64 {
        let (r, n, z, c, v) = if bit(insn, 30) {
            add_with_carry(x, !y, true, sf)
        } else {
            add_with_carry(x, y, false, sf)
        };
        if bit(insn, 29) {
            self.set_flags(n, z, c, v);
        }
        trunc(r, sf)
    }

    pub(crate) fn dp_2src_leaf(&mut self, insn: u32) -> Res<()> {
        let (sf, rd, rn, rm) = (
            bit(insn, 31),
            insn & 31,
            field(insn, 5, 5),
            field(insn, 16, 5),
        );
        if bit(insn, 29) {
            return Err(Event::undefined());
        }
        let opcode = field(insn, 10, 6);
        if opcode & 0b111000 == 0b010000 {
            // CRC32{B,H,W,X}, CRC32C{B,H,W,X}: only the X forms are 64-bit
            let sz = opcode & 3;
            if sf != (sz == 3) {
                return Err(Event::undefined());
            }
            let acc = self.xr(rn) as u32;
            let r = crate::crypto::crc32(acc, self.xr(rm), 1 << sz, opcode & 4 != 0);
            self.wr(rd, r as u64);
            return Ok(());
        }
        let (a, b) = (self.xr(rn), self.xr(rm));
        let r = match opcode {
            0b000010 => {
                if sf {
                    a.checked_div(b).unwrap_or(0)
                } else {
                    (a as u32).checked_div(b as u32).unwrap_or(0) as u64
                }
            },
            0b000011 => {
                if sf {
                    if b == 0 {
                        0
                    } else {
                        (a as i64).wrapping_div(b as i64) as u64
                    }
                } else if b as u32 == 0 {
                    0
                } else {
                    (a as i32).wrapping_div(b as i32) as u32 as u64
                }
            },
            0b001000 => shift_reg(a, 0, b as u32, sf),
            0b001001 => shift_reg(a, 1, b as u32, sf),
            0b001010 => shift_reg(a, 2, b as u32, sf),
            0b001011 => shift_reg(a, 3, b as u32, sf),
            _ => return Err(Event::undefined()),
        };
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    pub(crate) fn dp_1src_leaf(&mut self, insn: u32) -> Res<()> {
        let (sf, rd, rn) = (bit(insn, 31), insn & 31, field(insn, 5, 5));
        if bit(insn, 29) || field(insn, 16, 5) != 0 {
            return Err(Event::undefined());
        }
        let a = self.xr(rn);
        let r = match (field(insn, 10, 6), sf) {
            (0, true) => a.reverse_bits(),
            (0, false) => (a as u32).reverse_bits() as u64,
            (1, _) => {
                // REV16: swap bytes in each halfword
                let m = 0x00ff_00ff_00ff_00ffu64;
                ((a >> 8) & m) | ((a & m) << 8)
            },
            (2, false) => (a as u32).swap_bytes() as u64,
            (2, true) => {
                // REV32: swap bytes in each word
                let lo = (a as u32).swap_bytes() as u64;
                let hi = ((a >> 32) as u32).swap_bytes() as u64;
                (hi << 32) | lo
            },
            (3, true) => a.swap_bytes(),
            (4, true) => a.leading_zeros() as u64,
            (4, false) => (a as u32).leading_zeros() as u64,
            (5, true) => {
                let s = a ^ ((a as i64 >> 1) as u64);
                (s.leading_zeros() as u64).saturating_sub(1)
            },
            (5, false) => {
                let w = a as u32;
                let s = w ^ ((w as i32 >> 1) as u32);
                (s.leading_zeros() as u64).saturating_sub(1)
            },
            _ => return Err(Event::undefined()),
        };
        self.wr(rd, trunc(r, sf));
        Ok(())
    }

    pub(crate) fn dp_3src_leaf(&mut self, insn: u32) -> Res<()> {
        let (sf, rd, rn, rm) = (
            bit(insn, 31),
            insn & 31,
            field(insn, 5, 5),
            field(insn, 16, 5),
        );
        if field(insn, 29, 2) != 0 {
            return Err(Event::undefined());
        }
        let op31 = field(insn, 21, 3);
        let o0 = bit(insn, 15);
        let ra = field(insn, 10, 5);
        let (n, m, acc) = (self.xr(rn), self.xr(rm), self.xr(ra));
        let r = match (op31, sf) {
            (0, _) => {
                let p = n.wrapping_mul(m);
                if o0 {
                    acc.wrapping_sub(p)
                } else {
                    acc.wrapping_add(p)
                }
            },
            (1, true) => {
                let p = (n as i32 as i64).wrapping_mul(m as i32 as i64) as u64;
                if o0 {
                    acc.wrapping_sub(p)
                } else {
                    acc.wrapping_add(p)
                }
            },
            (5, true) => {
                let p = (n as u32 as u64).wrapping_mul(m as u32 as u64);
                if o0 {
                    acc.wrapping_sub(p)
                } else {
                    acc.wrapping_add(p)
                }
            },
            (2, true) if !o0 => ((n as i64 as i128 * m as i64 as i128) >> 64) as u64,
            (6, true) if !o0 => ((n as u128 * m as u128) >> 64) as u64,
            _ => return Err(Event::undefined()),
        };
        self.wr(rd, trunc(r, sf));
        Ok(())
    }
}

fn smp_code_all() -> u32 {
    crate::smp::CODE_ALL
}

#[cfg(test)]
mod tests;
