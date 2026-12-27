//! Loads and stores: through the fast TLB inline, else by the helpers, and the instructions made of them.

use super::*;

impl Gen<'_> {
    /// Load `size` bytes at VA into the stack as i64 (zero-extended).
    fn load(&mut self, size: u32) {
        let l = *self.l;
        self.tlb_probe(l.read, size);
        self.c.if_hint(I64, true);
        {
            let mem = self.data_addr(l.read);
            match size {
                1 => self.c.i64_load8_u(mem),
                2 => self.c.i64_load16_u(mem),
                4 => self.c.i64_load32_u(mem),
                _ => self.c.i64_load(mem),
            }
        }
        self.c.else_();
        {
            self.c.get(VA);
            self.c.i32c(size as i32);
            self.c.call(H_READ);
            self.check_pending();
        }
        self.c.end();
    }

    /// Store the i64 in local DATA (low `size` bytes) at VA.
    pub(super) fn store(&mut self, size: u32) {
        let l = *self.l;
        self.tlb_probe_unarmed(l.write, size);
        self.c.if_hint(EMPTY, true);
        {
            let mem = self.data_addr(l.write);
            self.c.get(DATA);
            match size {
                1 => self.c.i64_store8(mem),
                2 => self.c.i64_store16(mem),
                4 => self.c.i64_store32(mem),
                _ => self.c.i64_store(mem),
            }
        }
        self.c.else_();
        {
            self.c.get(VA);
            self.c.i32c(size as i32);
            self.c.get(DATA);
            self.c.call(H_WRITE);
            self.check_pending();
        }
        self.c.end();
    }

    /// Load the two registers of `size` bytes each at VA into locals `a` and `b`: with one look at the
    /// fast table where both are on a page of it, else each on the slow path. May change VA.
    fn load_two(&mut self, size: u32, a: u32, b: u32) {
        let l = *self.l;
        self.tlb_probe(l.read, 2 * size);
        self.c.if_hint(EMPTY, true);
        {
            let mem = self.data_addr(l.read);
            self.c.set(IDX);
            for (i, to) in [a, b].into_iter().enumerate() {
                self.c.get(IDX);
                let at = mem + (i as u32 * size) as u64;
                if size == 4 {
                    self.c.i64_load32_u(at);
                } else {
                    self.c.i64_load(at);
                }
                self.c.set(to);
            }
        }
        self.c.else_();
        for (i, to) in [a, b].into_iter().enumerate() {
            if i != 0 {
                self.va_add(size as i64);
            }
            self.c.get(VA);
            self.c.i32c(size as i32);
            self.c.call(H_READ);
            self.c.set(to);
            self.check_pending();
        }
        self.c.end();
    }

    /// Store the low `size` bytes of locals `a` and `b` at VA, one after the other, as `load_two` loads.
    fn store_two(&mut self, size: u32, a: u32, b: u32) {
        let l = *self.l;
        self.tlb_probe_unarmed(l.write, 2 * size);
        self.c.if_hint(EMPTY, true);
        {
            let mem = self.data_addr(l.write);
            self.c.set(IDX);
            for (i, from) in [a, b].into_iter().enumerate() {
                self.c.get(IDX);
                self.c.get(from);
                let at = mem + (i as u32 * size) as u64;
                if size == 4 {
                    self.c.i64_store32(at);
                } else {
                    self.c.i64_store(at);
                }
            }
        }
        self.c.else_();
        for (i, from) in [a, b].into_iter().enumerate() {
            if i != 0 {
                self.va_add(size as i64);
            }
            self.c.get(VA);
            self.c.i32c(size as i32);
            self.c.get(from);
            self.c.call(H_WRITE);
            self.check_pending();
        }
        self.c.end();
    }

    /// VA += n (the next element or register of a multiple-register access).
    pub(super) fn va_add(&mut self, n: i64) {
        self.c.get(VA);
        self.c.i64c(n);
        self.c.i64_add();
        self.c.set(VA);
    }

    /// Push whether the fast table serves the access: (tag[idx] == VA >> 12) && ((VA & 0xfff) + size <= 0x1000),
    /// as the one comparison tag[idx] == (VA + size - 1) >> 12, which a branch takes at once (two conditions and
    /// their `and` made 0/1 values first). The access's last byte is in VA's page then, and in the next one
    /// (VA >> 12) + 1 when it crosses, which no tag at idx is: a slot holds pages whose low bits are its index,
    /// and those of the next page are the next index. Sets IDX.
    fn tlb_probe(&mut self, table: FastTable, size: u32) {
        self.tlb_compare(table, size);
        self.tlb_hit(size);
        self.below_4g(table);
    }

    /// With RAM above 4 GiB: and the hit pushed with whether the entry at IDX is a page below
    /// 4 GiB, the ones this code addresses itself (the others' entries hold their bank in the low
    /// bits, `ram::fast_base`). Machines without such RAM compile none of this.
    fn below_4g(&mut self, table: FastTable) {
        if self.l.banks == 0 {
            return;
        }
        self.c.get(IDX);
        self.c.i32_load(table.base);
        self.c.i32c(0xfff);
        self.c.i32_and();
        self.c.i32_eqz();
        self.c.i32_and();
    }

    /// `tlb_probe` for a plain store: also false while an exclusive monitor is armed (the store must clear it,
    /// on the slow path), as the flag's byte at bit 56 of the page compared: no tag is that large.
    fn tlb_probe_unarmed(&mut self, table: FastTable, size: u32) {
        let l = *self.l;
        self.tlb_compare(table, size);
        // The monitor may stay armed over the CPU's own plain stores: whatever makes another thread run on it
        // clears it, and a store-exclusive compares what is there with what the load-exclusive saw.
        if !self.compact() || (l.smp != 0 && !self.options.smp_stores) {
            self.c.i32c(0);
            self.c.i32_load8_u(l.excl_armed);
            self.c.i64_extend_i32_u();
            self.c.i64c(56);
            self.c.i64_shl();
            self.c.i64_or();
        }
        self.tlb_hit(size);
        self.below_4g(table);
    }

    /// Push whether what `tlb_compare` pushed is a hit.
    fn tlb_hit(&mut self, size: u32) {
        if self.compact() {
            self.c.i64c(0x1000 - size as i64);
            self.c.i64_le_u();
        } else {
            self.c.i64_eq();
        }
    }

    /// Push tag[idx] (sets IDX, idx = (VA >> 12) & fast_mask) and the page of the access's last byte.
    fn tlb_compare(&mut self, table: FastTable, size: u32) {
        self.c.get(VA);
        self.c.i64c(12);
        self.c.i64_shr_u();
        self.c.i32_wrap_i64();
        self.c.i32c(self.l.fast_mask as i32);
        self.c.i32_and();
        self.c.i32c(std::mem::size_of::<crate::cpu::FastPage>().trailing_zeros() as i32);
        self.c.i32_shl();
        self.c.tee(IDX);
        self.c.i64_load(table.tag);
        self.c.get(VA);
        if self.compact() {
            // The offset in the page, or more than that on another
            self.c.i64_xor();
            return;
        }
        if size > 1 {
            self.c.i64c(size as i64 - 1);
            self.c.i64_add();
        }
        if crate::cpu::page_tag(1) == 1 {
            self.c.i64c(12);
            self.c.i64_shr_u();
        } else {
            self.c.i64c(!0xfff);
            self.c.i64_and();
        }
    }

    /// Whether to emit what V8 makes the fewest machine instructions of. (With RAM above 4 GiB the entries have
    /// to be looked at more closely.) Two thirds of what the processor can do goes into running the code of a
    /// Postgres query, not into waiting, and a guest load or store was 16 instructions of about 15 a guest
    /// instruction; so it is 11.
    fn compact(&self) -> bool {
        self.options.compact && self.l.banks == 0
    }

    /// Push the i32 address of the access at VA, whose entry in `table` is at IDX, for a load or store with the
    /// offset returned.
    fn data_addr(&mut self, table: FastTable) -> u64 {
        if !self.compact() {
            self.host_addr(table);
            return self.l.mem;
        }
        self.c.get(IDX);
        self.c.i32_load(table.add);
        self.c.get(VA);
        self.c.i32_wrap_i64();
        self.c.i32_add();
        0
    }

    /// Push the i32 host offset (page base + VA & 0xfff), relative to `mem`.
    fn host_addr(&mut self, table: FastTable) {
        self.c.get(IDX);
        self.c.i32_load(table.base);
        self.c.get(VA);
        self.c.i32_wrap_i64();
        self.c.i32c(0xfff);
        self.c.i32_and();
        self.c.i32_add();
    }

    // ---------------------------------------------- exclusives and acquire/release

    /// Push the zero-extended `size`-byte value at host offset ST (relative to mem).
    fn load_at_st(&mut self, size: u32) {
        let l = *self.l;
        self.c.get(ST);
        match size {
            1 => self.c.i64_load8_u(l.mem),
            2 => self.c.i64_load16_u(l.mem),
            4 => self.c.i64_load32_u(l.mem),
            _ => self.c.i64_load(l.mem),
        }
    }

    /// Store the value pushed by `f` (low `size` bytes) at host offset ST.
    fn store_at_st(&mut self, size: u32, f: impl FnOnce(&mut Self)) {
        let l = *self.l;
        self.c.get(ST);
        f(self);
        match size {
            1 => self.c.i64_store8(l.mem),
            2 => self.c.i64_store16(l.mem),
            4 => self.c.i64_store32(l.mem),
            _ => self.c.i64_store(l.mem),
        }
    }

    /// LDXR/LDAXR/STXR/STLXR (single register) and LDAR/STLR. The fast TLB
    /// path is inline; anything else (a miss, a page-crossing access) runs the
    /// interpreter for the instruction, so faults and corner cases match it.
    fn ldst_exclusive(&mut self, insn: u32) -> bool {
        let size = 1u32 << field(insn, 30, 2);
        let o2 = bit(insn, 23);
        let load = bit(insn, 22);
        let o1 = bit(insn, 21);
        let rs = field(insn, 16, 5);
        let o0 = bit(insn, 15);
        let rt2 = field(insn, 10, 5);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        if o1 || rt2 != 31 {
            return false; // pairs, CAS, UNDEFINED encodings
        }
        if !o2 && self.l.smp != 0 {
            return false; // several CPUs: compare-and-swap in the interpreter
        }
        if o2 && (rs != 31 || !o0) {
            return false;
        }
        if !o2 && load && rs != 31 {
            return false;
        }
        if !o2 && !load && (rs == rt || (rs == rn && rn != 31)) {
            return false; // CONSTRAINED UNPREDICTABLE: leave to the interpreter
        }
        let l = *self.l;
        self.xs(rn);
        self.c.set(VA);
        // Unaligned to its size: the interpreter, which raises the Alignment fault
        if size > 1 {
            self.c.get(VA);
            self.c.i64c(size as i64 - 1);
            self.c.i64_and();
            self.c.i64_eqz();
            self.c.if_(EMPTY);
        }
        if o2 {
            // LDAR/STLR: ordinary accesses on one core; with several, fenced as the interpreter
            // does (wasm has only the full fence)
            let smp = l.smp != 0;
            if load {
                if smp {
                    self.c.atomic_fence();
                }
                self.load(size);
                self.c.set(T0);
                if smp {
                    self.c.atomic_fence();
                }
                self.wr(rt, |g| g.c.get(T0));
            } else {
                self.xr(rt);
                self.c.set(DATA);
                if smp {
                    self.c.atomic_fence();
                }
                self.store(size);
            }
        } else if load {
            self.tlb_probe(l.read, size);
            self.c.if_(EMPTY);
            self.host_addr(l.read);
            self.c.set(ST);
            self.load_at_st(size);
            self.c.set(T0);
            self.wr(rt, |g| g.c.get(T0));
            self.c.i32c(0);
            self.c.get(ST);
            self.c.i64_extend_i32_u();
            self.c.i64_store(l.excl_addr);
            self.c.i32c(0);
            self.c.get(T0);
            self.c.i64_store(l.excl_value);
            self.c.i32c(0);
            self.c.i32c(1);
            self.c.i32_store8(l.excl_armed);
            self.c.else_();
            self.interp(insn);
            self.c.end();
        } else {
            self.tlb_probe(l.write, size);
            self.c.if_(EMPTY);
            self.host_addr(l.write);
            self.c.set(ST);
            // ok = armed && same 64-byte granule && memory holds what the load-exclusive saw
            self.c.i32c(0);
            self.c.i32_load8_u(l.excl_armed);
            self.c.i32c(0);
            self.c.i64_load(l.excl_addr);
            self.c.get(ST);
            self.c.i64_extend_i32_u();
            self.c.i64_xor();
            self.c.i64c(!0x3f);
            self.c.i64_and();
            self.c.i64_eqz();
            self.c.i32_and();
            self.load_at_st(size);
            self.c.i32c(0);
            self.c.i64_load(l.excl_value);
            self.c.i64_eq();
            self.c.i32_and();
            self.c.if_(EMPTY);
            self.store_at_st(size, |g| g.xr(rt));
            self.wr(rs, |g| g.c.i64c(0));
            self.c.else_();
            self.wr(rs, |g| g.c.i64c(1));
            self.c.end();
            self.c.i32c(0);
            self.c.i32c(0);
            self.c.i32_store8(l.excl_armed);
            self.c.else_();
            self.interp(insn);
            self.c.end();
        }
        if size > 1 {
            self.c.else_();
            self.interp(insn);
            self.c.end();
        }
        true
    }

    // -------------------------------------------------------- instructions

    pub(super) fn ldst(&mut self, insn: u32) -> bool {
        if insn & 0x3b00_0000 == 0x1800_0000 {
            return self.ldr_literal(insn);
        }
        if insn & 0xbe00_0000 == 0x0c00_0000 {
            return self.ld_st_multiple(insn);
        }
        if bit(insn, 26) {
            return self.fp_guarded(insn, |g| {
                if insn & 0x3800_0000 == 0x2800_0000 {
                    g.fp_ldst_pair(insn)
                } else if insn & 0x3800_0000 == 0x3800_0000 {
                    g.fp_ldst_reg(insn)
                } else {
                    false
                }
            });
        }
        if insn & 0x3f00_0000 == 0x0800_0000 {
            return self.ldst_exclusive(insn);
        }
        if insn & 0x3800_0000 == 0x2800_0000 {
            return self.ldst_pair(insn);
        }
        if insn & 0x3800_0000 == 0x3800_0000 {
            return self.ldst_reg(insn);
        }
        false
    }

    /// LDR (literal): a load from this instruction's address plus imm19 * 4: Wt, Xt, LDRSW, and
    /// St, Dt, Qt; PRFM (literal) is a hint.
    fn ldr_literal(&mut self, insn: u32) -> bool {
        let opc = field(insn, 30, 2);
        let simd = bit(insn, 26);
        let rt = insn & 31;
        let at = |g: &mut Self| {
            let off = g.off + crate::bits::sext(field(insn, 5, 19) as u64, 19) * 4;
            g.pc_at(off);
            g.c.set(VA);
        };
        if simd {
            let size = match opc {
                0 => 4,
                1 => 8,
                2 => 16,
                _ => return false,
            };
            return self.fp_guarded(insn, |g| {
                at(g);
                g.fp_load_vt(size, T2, T3);
                g.fp_set_vt(rt, size, T2, T3);
                true
            });
        }
        if opc == 3 {
            return true; // PRFM
        }
        at(self);
        self.load(if opc == 1 { 8 } else { 4 });
        if opc == 2 {
            self.c.i64_extend32_s(); // LDRSW
        }
        self.c.set(T0);
        self.wr(rt, |g| g.c.get(T0));
        true
    }

    fn ldst_pair(&mut self, insn: u32) -> bool {
        let opc = field(insn, 30, 2);
        let mode = field(insn, 23, 2);
        let load = bit(insn, 22);
        let (size, signed) = match (opc, load) {
            (0, _) => (4u32, false),
            (2, _) => (8, false),
            (1, true) if mode != 0 => (4, true),
            _ => return false,
        };
        let rt2 = field(insn, 10, 5);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        let imm = sext(field(insn, 15, 7) as u64, 7) * size as i64;
        // base in T1, address in VA
        self.xs(rn);
        self.c.set(T1);
        self.c.get(T1);
        if mode != 1 {
            self.c.i64c(imm);
            self.c.i64_add();
        }
        self.c.set(VA);
        if load {
            self.load_two(size, T2, T3);
            let ext = |g: &mut Self, l: u32| {
                g.c.get(l);
                if signed {
                    g.c.i64_extend32_s();
                }
            };
            self.wr(rt, |g| ext(g, T2));
            self.wr(rt2, |g| ext(g, T3));
        } else {
            self.xr(rt);
            self.c.set(DATA);
            self.xr(rt2);
            self.c.set(T2);
            self.store_two(size, DATA, T2);
        }
        if mode == 1 || mode == 3 {
            self.ws(rn, |g| {
                g.c.get(T1);
                g.c.i64c(imm);
                g.c.i64_add();
            });
        }
        true
    }

    fn ldst_reg(&mut self, insn: u32) -> bool {
        let size_log = field(insn, 30, 2);
        let opc = field(insn, 22, 2);
        let rt = insn & 31;
        let size = 1u32 << size_log;
        let Some(wb) = self.ldst_reg_addr(insn, size_log) else {
            return false;
        };
        match opc {
            0 => {
                self.xr(rt);
                self.c.set(DATA);
                self.store(size);
            },
            1 => {
                self.load(size);
                self.c.set(T2);
                self.wr(rt, |g| g.c.get(T2));
            },
            2 if size_log == 3 => {
                // PRFM: no writeback forms reach here (interpreted as UNDEFINED)
                if wb.is_some() {
                    return false;
                }
            },
            2 | 3 => {
                if opc == 3 && size_log >= 2 {
                    return false;
                }
                self.load(size);
                match size {
                    1 => self.c.i64_extend8_s(),
                    2 => self.c.i64_extend16_s(),
                    _ => self.c.i64_extend32_s(),
                }
                if opc == 3 {
                    self.trunc32(false);
                }
                self.c.set(T2);
                self.wr(rt, |g| g.c.get(T2));
            },
            _ => return false,
        }
        self.ldst_writeback(insn, wb);
        true
    }

    /// The base register's writeback after a single-register load or store, if any.
    fn ldst_writeback(&mut self, insn: u32, wb: Option<(bool, i64)>) {
        if let Some((post, imm)) = wb {
            self.ws(field(insn, 5, 5), |g| {
                g.c.get(VA);
                if post {
                    g.c.i64c(imm);
                    g.c.i64_add();
                }
            });
        }
    }

    /// The address of a single-register load or store into VA (unsigned offset, unscaled,
    /// pre- and post-index, register offset), with offsets scaled by `size_log`. Returns the
    /// writeback it needs, `Some(None)` for none, or None for a form left to the interpreter.
    fn ldst_reg_addr(&mut self, insn: u32, size_log: u32) -> Option<Option<(bool, i64)>> {
        let rn = field(insn, 5, 5);
        let mut wb: Option<(bool, i64)> = None; // (post-index, imm)
        if bit(insn, 24) {
            let imm = (field(insn, 10, 12) as i64) << size_log;
            self.xs(rn);
            if imm != 0 {
                self.c.i64c(imm);
                self.c.i64_add();
            }
            self.c.set(VA);
        } else if !bit(insn, 21) {
            let imm = sext(field(insn, 12, 9) as u64, 9);
            match field(insn, 10, 2) {
                0 => {
                    self.xs(rn);
                    self.c.i64c(imm);
                    self.c.i64_add();
                    self.c.set(VA);
                },
                1 => {
                    self.xs(rn);
                    self.c.set(VA);
                    wb = Some((true, imm));
                },
                3 => {
                    self.xs(rn);
                    self.c.i64c(imm);
                    self.c.i64_add();
                    self.c.set(VA);
                    wb = Some((false, imm));
                },
                _ => return None, // unprivileged
            }
        } else if field(insn, 10, 2) == 2 {
            let rm = field(insn, 16, 5);
            let option = field(insn, 13, 3);
            if option & 2 == 0 {
                return None;
            }
            let shift = if bit(insn, 12) { size_log } else { 0 };
            self.xs(rn);
            self.xr(rm);
            match option {
                2 => self.trunc32(false),
                6 => self.c.i64_extend32_s(),
                _ => {},
            }
            if shift != 0 {
                self.c.i64c(shift as i64);
                self.c.i64_shl();
            }
            self.c.i64_add();
            self.c.set(VA);
        } else {
            return None;
        }
        Some(wb)
    }

    /// Load `size` bytes (1 to 16) at VA into Vt, zeroing the rest of it. A 16-byte access is two
    /// 8-byte ones; Vt is written only once both have been read.
    fn fp_load_vt(&mut self, size: u32, lo: u32, hi: u32) {
        if size == 16 {
            self.c.get(VA);
            self.c.set(PAGE);
            self.load_two(8, lo, hi);
            self.c.get(PAGE);
            self.c.set(VA);
        } else {
            self.load(size);
            self.c.set(lo);
        }
    }

    /// Write a loaded value (locals lo, hi) into Vt.
    fn fp_set_vt(&mut self, rt: u32, size: u32, lo: u32, hi: u32) {
        self.vst(rt, 0, |g| g.c.get(lo));
        self.vst(rt, 1, |g| {
            if size == 16 {
                g.c.get(hi);
            } else {
                g.c.i64c(0);
            }
        });
    }

    /// Store `size` bytes (1 to 16) of Vt at VA (VA is left as it was).
    fn fp_store_vt(&mut self, rt: u32, size: u32) {
        self.vld(rt, 0);
        self.c.set(DATA);
        if size == 16 {
            self.vld(rt, 1);
            self.c.set(T2);
            self.c.get(VA);
            self.c.set(PAGE);
            self.store_two(8, DATA, T2);
            self.c.get(PAGE);
            self.c.set(VA);
        } else {
            self.store(size);
        }
    }

    /// Load, or store, the 16-byte registers `regs` at VA, one after the other: with one look at the fast table where
    /// they are on a page of it, else in halves on the slow path. VA is left as it was, for the writeback.
    fn q_ldst(&mut self, regs: &[u32], load: bool) {
        let l = *self.l;
        let table = if load { l.read } else { l.write };
        let bytes = 16 * regs.len() as u32;
        if load {
            self.tlb_probe(table, bytes);
        } else {
            self.tlb_probe_unarmed(table, bytes);
        }
        self.c.if_hint(EMPTY, true);
        self.q_moves(table, regs, 16, load);
        self.c.else_();
        for half in 0..2 * regs.len() as u32 {
            let r = regs[half as usize / 2];
            if half != 0 {
                self.va_add(8);
            }
            self.c.get(VA);
            self.c.i32c(8);
            if load {
                self.c.call(H_READ);
                self.c.set(T2);
                self.check_pending();
                self.vst(r, half & 1, |g| g.c.get(T2));
            } else {
                self.vld(r, half & 1);
                self.c.call(H_WRITE);
                self.check_pending();
            }
        }
        self.va_add(8 - bytes as i64);
        self.c.end();
    }

    /// The registers `regs`, `size` bytes of each (16, or 8 and the rest zero), moved between memory at VA, whose
    /// entry in `table` is at IDX, and the CPU.
    fn q_moves(&mut self, table: FastTable, regs: &[u32], size: u32, load: bool) {
        let mem = self.data_addr(table);
        self.c.set(IDX);
        for (i, &r) in regs.iter().enumerate() {
            let at = mem + (i as u32 * size) as u64;
            let reg = self.l.vreg + 16 * r as u64;
            match (load, size) {
                (true, 16) => {
                    self.c.i32c(0);
                    self.c.get(IDX);
                    self.c.v128_load(at);
                    self.c.v128_store(reg);
                },
                (true, _) => {
                    self.c.i32c(0);
                    self.c.get(IDX);
                    self.c.v128_load64_zero(at);
                    self.c.v128_store(reg);
                },
                (false, 16) => {
                    self.c.get(IDX);
                    self.c.i32c(0);
                    self.c.v128_load(reg);
                    self.c.v128_store(at);
                },
                (false, _) => {
                    self.c.get(IDX);
                    self.vld(r, 0);
                    self.c.i64_store(at);
                },
            }
        }
    }

    /// Push the vector whose byte b is byte `from(b).1` of register `regs[from(b).0]`, of up to four.
    fn gather(&mut self, regs: &[u32], from: impl Fn(u8) -> (u8, u8)) {
        let vreg = self.l.vreg;
        let half = |g: &mut Self, first: u8| {
            for r in [first, (first + 1).min(regs.len() as u8 - 1)] {
                g.c.i32c(0);
                g.c.v128_load(vreg + 16 * regs[r as usize] as u64);
            }
            g.c.i8x16_shuffle(std::array::from_fn(|b| match from(b as u8) {
                (r, at) if r / 2 == first / 2 => (r % 2) * 16 + at,
                _ => 0,
            }));
        };
        half(self, 0);
        if regs.len() > 2 {
            half(self, 2);
            self.c.i8x16_shuffle(std::array::from_fn(|b| b as u8 + 16 * (from(b as u8).0 / 2)));
        }
    }

    /// The registers hold what LD2, LD3 or LD4 found in memory, in order: give each its elements.
    fn deinterleave(&mut self, regs: &[u32], size: u32, q: bool) {
        let (n, e, w) = (regs.len() as u8, 1u8 << size, if q { 16u8 } else { 8 });
        let vreg = self.l.vreg;
        // All of them are worked out before the first is written
        for k in 0..n {
            self.c.i32c(0);
            self.gather(regs, |b| {
                let b = b % w;
                let at = (b / e * n + k) * e + b % e;
                (at / w, at % w)
            });
            if !q {
                self.c.v128c(u64::MAX as u128);
                self.c.simd(0x4e); // and
            }
        }
        for &r in regs.iter().rev() {
            self.c.v128_store(vreg + 16 * r as u64);
        }
    }

    /// ST2, ST3, ST4 to memory at VA, whose entry in `table` is at IDX.
    fn st_interleaved(&mut self, table: FastTable, regs: &[u32], size: u32, q: bool) {
        let (n, e, w) = (regs.len() as u8, 1u8 << size, if q { 16u8 } else { 8 });
        let mem = self.data_addr(table);
        self.c.set(IDX);
        for j in 0..n {
            self.c.get(IDX);
            self.gather(regs, |b| {
                let at = j * w + b % w;
                (at / e % n, at / e / n * e + at % e)
            });
            let to = mem + (j * w) as u64;
            if q {
                self.c.v128_store(to);
            } else {
                self.c.v128_store_lane(3, 0, to);
            }
        }
    }

    /// LD1 to LD4 and ST1 to ST4 of whole registers, LD1 and ST1 of one lane, and LD1R; with and without post-index.
    /// Where the fast table doesn't serve them the interpreter does the instruction.
    fn ld_st_multiple(&mut self, insn: u32) -> bool {
        let q = bit(insn, 30);
        let (single, post) = (bit(insn, 24), bit(insn, 23));
        let load = bit(insn, 22);
        let (rm, rn, rt) = (field(insn, 16, 5), field(insn, 5, 5), insn & 31);
        let (opcode, size) = (field(insn, 12, 4), field(insn, 10, 2));
        if !self.options.simd || bit(insn, 31) || bit(insn, 21) || (!post && rm != 0) {
            return false;
        }
        let regs: Vec<u32>;
        // Of a lane: the log2 of its size, and which it is
        let mut lane = None;
        let mut interleaved = false;
        let bytes;
        if single {
            let (scale, s) = (field(insn, 14, 2), bit(insn, 12) as u32);
            if bit(insn, 13) {
                return false; // LD3, and the like
            }
            let index = (q as u32) << 3 | s << 2 | size;
            lane = Some(match scale {
                0 => (0, Some(index)),
                1 if size & 1 == 0 => (1, Some(index >> 1)),
                2 if size == 0 => (2, Some(index >> 2)),
                2 if size == 1 && s == 0 => (3, Some(index >> 3)),
                3 if load && s == 0 => (size, None),
                _ => return false,
            });
            regs = vec![rt];
            bytes = 1 << lane.map_or(0, |(size, _)| size);
        } else {
            let n = match opcode {
                0b0111 => 1,
                0b1010 => 2,
                0b0110 => 3,
                0b0010 => 4,
                0b1000 | 0b0100 | 0b0000 if size != 3 || q => {
                    // LD2, LD3, LD4 and their stores
                    interleaved = true;
                    4 - field(insn, 14, 2)
                },
                _ => return false,
            };
            regs = (0..n).map(|i| (rt + i) & 31).collect();
            bytes = n * if q { 16 } else { 8 };
        }
        self.fp_guarded(insn, |g| {
            let l = *g.l;
            let table = if load { l.read } else { l.write };
            g.xs(rn);
            g.c.set(VA);
            if post && rm != 31 {
                g.xr(rm);
                g.c.set(T1);
            }
            // The interpreter's way changes no register but these
            let (valid, fused) = (g.valid & !(post as u32 * (1 << rn)), g.fused);
            if load {
                g.tlb_probe(table, bytes);
            } else {
                g.tlb_probe_unarmed(table, bytes);
            }
            g.c.if_hint(EMPTY, true);
            match lane {
                None if interleaved && load => {
                    g.q_moves(table, &regs, if q { 16 } else { 8 }, true);
                    g.deinterleave(&regs, size, q);
                },
                None if interleaved => g.st_interleaved(table, &regs, size, q),
                None => g.q_moves(table, &regs, if q { 16 } else { 8 }, load),
                Some((size, index)) => {
                    let mem = g.data_addr(table);
                    g.c.set(IDX);
                    let reg = l.vreg + 16 * rt as u64;
                    if load {
                        g.c.i32c(0);
                    }
                    g.c.get(IDX);
                    match index {
                        None => g.c.v128_load_splat(size, mem),
                        Some(i) => {
                            g.c.i32c(0);
                            g.c.v128_load(reg);
                            if load {
                                g.c.v128_load_lane(size, i as u8, mem);
                            } else {
                                g.c.v128_store_lane(size, i as u8, mem);
                            }
                        },
                    }
                    if load {
                        if index.is_none() && !q {
                            g.c.v128c(u64::MAX as u128);
                            g.c.simd(0x4e); // and
                        }
                        g.c.v128_store(reg);
                    }
                },
            }
            if post {
                g.ws(rn, |g| {
                    g.c.get(VA);
                    if rm == 31 {
                        g.c.i64c(bytes as i64);
                    } else {
                        g.c.get(T1);
                    }
                    g.c.i64_add();
                });
            }
            g.c.else_();
            g.interp(insn);
            g.c.end();
            (g.valid, g.fused) = (valid, fused);
            true
        })
    }

    /// LDR / STR (immediate, unscaled, pre/post-index, register offset) of B, H, S, D and Q
    /// registers: bits moved between memory and a SIMD&FP register.
    fn fp_ldst_reg(&mut self, insn: u32) -> bool {
        let size_bits = field(insn, 30, 2);
        let opc = field(insn, 22, 2);
        let rt = insn & 31;
        // opc bit 1 with size 0 is the 128-bit (Q) form; with any other size, unallocated
        let (size_log, load) = match (size_bits, opc) {
            (s, 0) => (s, false),
            (s, 1) => (s, true),
            (0, 2) => (4, false),
            (0, 3) => (4, true),
            _ => return false,
        };
        let size = 1u32 << size_log;
        let Some(wb) = self.ldst_reg_addr(insn, size_log) else {
            return false;
        };
        if size == 16 && self.options.simd {
            self.q_ldst(&[rt], load);
        } else if load {
            self.fp_load_vt(size, T2, T3);
            self.fp_set_vt(rt, size, T2, T3);
        } else {
            self.fp_store_vt(rt, size);
        }
        self.ldst_writeback(insn, wb);
        true
    }

    /// LDP / STP / LDNP / STNP of S, D and Q registers.
    fn fp_ldst_pair(&mut self, insn: u32) -> bool {
        let size: u32 = match field(insn, 30, 2) {
            0 => 4,
            1 => 8,
            2 => 16,
            _ => return false,
        };
        let mode = field(insn, 23, 2);
        let load = bit(insn, 22);
        let rt2 = field(insn, 10, 5);
        let rn = field(insn, 5, 5);
        let rt = insn & 31;
        if load && rt == rt2 {
            return false; // CONSTRAINED UNPREDICTABLE: as the interpreter does
        }
        let imm = sext(field(insn, 15, 7) as u64, 7) * size as i64;
        // base in T1, address in VA
        self.xs(rn);
        self.c.set(T1);
        self.c.get(T1);
        if mode != 1 {
            self.c.i64c(imm);
            self.c.i64_add();
        }
        self.c.set(VA);
        if size == 16 && self.options.simd {
            self.q_ldst(&[rt, rt2], load);
        } else if load {
            self.fp_load_vt(size, T2, T3);
            self.va_add(size as i64);
            self.fp_load_vt(size, T4, T0);
            self.fp_set_vt(rt, size, T2, T3);
            self.fp_set_vt(rt2, size, T4, T0);
        } else {
            self.fp_store_vt(rt, size);
            self.va_add(size as i64);
            self.fp_store_vt(rt2, size);
        }
        if mode == 1 || mode == 3 {
            self.ws(rn, |g| {
                g.c.get(T1);
                g.c.i64c(imm);
                g.c.i64_add();
            });
        }
        true
    }
}
