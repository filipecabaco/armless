#!/usr/bin/env node
// Random SIMD programs, compiled with WebAssembly's vector instructions (`jit_simd`) and without, and interpreted:
// each must leave the same registers and memory. Every instruction here has a translation, so with it none may reach
// the interpreter once the loop is compiled.
//
//   node tests/js/simd-fuzz.mjs [PROGRAMS [SEED [FAMILY,...]]]
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Prog, I, D, DATA, filesystem } from "./prog.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = createRequire(import.meta.url)(path.join(root, "js/armless.js"));
const wasm = new WebAssembly.Module(fs.readFileSync(path.join(root, "build/armless.wasm")));
const programs = Number(process.argv[2] ?? 60);
let seed = Number(process.argv[3] ?? 1);
const rnd = (n) => { seed = (Math.imul(seed ^ (seed >>> 15), 0x2c1b3c6d) + 0x9e3779b9) | 0; let x = seed; x = Math.imul(x ^ (x >>> 16), 0x45d9f3b); x ^= x >>> 15; return (x >>> 0) % n; };
const pick = (a) => a[rnd(a.length)];

const v = () => rnd(32), q = () => rnd(2) << 30, u = () => rnd(2) << 29;
/** Vd, Vn and Vm: often the same */
const regs = () => { const d = v(); return (d | (rnd(4) ? v() : d) << 5 | (rnd(4) ? v() : d) << 16) >>> 0; };
const two = () => regs() & 0x3ff;
/** Lanes of `max` bytes' log2 or less; 64-bit ones only with Q */
const qsize = (max = 3) => { const s = rnd(max + 1); return (s === 3 ? 1 << 30 : q()) | s << 22; };
const imm5 = () => { const s = rnd(4); return { s, f: ((rnd(16 >> s) << (s + 1)) | 1 << s) << 16 }; };
// Memory: x16 to x19 are in the data, some near the end of a page; x20 is a small step
const base = () => (16 + rnd(4)) << 5;
const FAMILIES = {
  logic: () => 0x0e201c00 | q() | u() | rnd(4) << 22 | regs(),
  add_sub: () => 0x0e208400 | u() | qsize() | regs(),
  compare: () => pick([0x0e203400, 0x0e203c00]) | u() | qsize() | regs(),
  equal_test: () => 0x0e208c00 | u() | qsize() | regs(),
  min_max: () => pick([0x0e206400, 0x0e206c00]) | u() | qsize(2) | regs(),
  mul: () => 0x0e209c00 | q() | (1 + rnd(2)) << 22 | regs(),
  mla: () => 0x0e209400 | u() | q() | (1 + rnd(2)) << 22 | regs(),
  zero: () => pick([0x0e208800, 0x2e208800, 0x0e209800, 0x2e209800, 0x0e20a800]) | qsize() | two(),
  abs_neg: () => 0x0e20b800 | u() | qsize() | two(),
  not_cnt: () => 0x0e205800 | q() | u() | two(),
  tbl: () => 0x0e000000 | q() | rnd(2) << 13 | regs(),
  ext: () => { const b = q(); return 0x2e000000 | b | rnd(b ? 16 : 8) << 11 | regs(); },
  permute: () => 0x0e000800 | (1 + rnd(3)) << 12 | rnd(2) << 14 | qsize() | regs(),
  xtn: () => 0x0e212800 | q() | rnd(3) << 22 | two(),
  long_mul: () => pick([0x0e20c000, 0x0e208000, 0x0e20a000]) | q() | u() | rnd(3) << 22 | regs(),
  shift: () => { const s = qsize(), e = 8 << (s >>> 22 & 3); return pick([0x0f000400, 0x2f000400, 0x0f001400, 0x2f001400, 0x0f005400]) | s & 0x40000000 | (e + rnd(e)) << 16 | two(); },
  shift_long: () => { const e = 8 << rnd(3); return 0x0f00a400 | q() | u() | (e + rnd(e)) << 16 | two(); },
  immediate: () => { const c = rnd(15); return 0x0f000400 | q() | u() | rnd(8) << 16 | c << 12 | rnd(32) << 5 | v(); },
  across: () => pick([0x2e303800, 0x0e31b800, 0x0e71b800]) | q() | two(),
  dup_x: () => { const { s, f } = imm5(); return 0x0e000c00 | (s === 3 ? 1 << 30 : q()) | f | rnd(8) << 5 | v(); },
  dup: () => { const { s, f } = imm5(); return 0x0e000400 | (s === 3 ? 1 << 30 : q()) | f | two(); },
  ins_x: () => 0x4e001c00 | imm5().f | rnd(8) << 5 | v(),
  ins: () => { const { s, f } = imm5(); return 0x6e000400 | f | (rnd(16 >> s) << s) << 11 | two(); },
  umov: () => { const { s, f } = imm5(); return 0x0e003c00 | (s === 3 ? 1 << 30 : 0) | f | v() << 5 | rnd(8); },
  sli_sri: () => { const s = qsize(), e = 8 << (s >>> 22 & 3); return pick([0x2f004400, 0x2f005400]) | s & 0x40000000 | (e + rnd(e)) << 16 | two(); },
  shrn: () => { const e = 8 << rnd(3); return 0x0f008400 | q() | (e + rnd(e)) << 16 | two(); },
  rev: () => { const [o, m] = pick([[0x0e200800, 3], [0x2e200800, 2], [0x0e201800, 1]]); return o | q() | rnd(m) << 22 | two(); },
  clz8: () => 0x2e204800 | q() | two(),
  tbl34: () => 0x0e004000 | q() | rnd(2) << 13 | regs(),
  max_across: () => { const s = rnd(3); return 0x0e30a800 | (s === 2 ? 1 << 30 : q()) | u() | s << 22 | rnd(2) << 16 | two(); },
  element: () => pick([0x0f002000, 0x2f002000, 0x0f006000, 0x2f006000, 0x0f00a000, 0x2f00a000, 0x0f008000, 0x2f000000, 0x2f004000]) | q() | (1 + rnd(2)) << 22 | rnd(2) << 21 | rnd(2) << 11 | regs(),
  sha: () => pick([() => 0x5e000000 | rnd(7) << 12 | regs(), () => 0x5e280800 | rnd(3) << 12 | two(), () => 0xce608000 | rnd(3) << 10 | regs(), () => 0xcec08000 | two()])(),
  pmull: () => 0x0ee0e000 | q() | regs(),
  aes: () => 0x4e284800 | rnd(4) << 12 | two(),
  ldst_n: () => { const s = rnd(4); return 0x0c000000 | (s === 3 ? 1 << 30 : q()) | rnd(2) << 22 | pick([8, 4, 0]) << 12 | s << 10 | pick([0, 0x9f0000, 0x940000]) | base() | v(); },
  ldst1: () => 0x0c000000 | q() | rnd(2) << 22 | pick([7, 10, 6, 2]) << 12 | rnd(4) << 10 | pick([0, 0x9f0000, 0x940000]) | base() | v(),
  lane: () => { const s = rnd(4), post = pick([0, 0x9f0000, 0x940000]), i = rnd(16 >> s) << s; return 0x0d000000 | (i >> 3) << 30 | rnd(2) << 22 | post | Math.min(s, 2) << 14 | (s === 3 ? 1 << 10 : (i >> 2 & 1) << 12 | (i & 3) << 10) | base() | v(); },
  replicate: () => 0x0d40c000 | q() | rnd(4) << 10 | pick([0, 0x9f0000, 0x940000]) | base() | v(),
  ldst_q: () => pick([0x3d800000 | rnd(4) << 10, 0x3c800400 | 16 << 12, 0x3c800c00 | 0x1f0 << 12]) | rnd(2) << 22 | base() | v(),
  ldst_qq: () => { const t = v(); return pick([0xad000000, 0xac800000, 0xad800000]) | rnd(2) << 22 | rnd(3) << 15 | ((t + 1 + rnd(31)) & 31) << 10 | base() | t; },
  add_x: () => 0x8b000000 | rnd(8) << 16 | rnd(8) << 5 | rnd(8),
};
/** AESE Vd, Vn; AESMC Vd, Vd, and AESD with AESIMC; sometimes only nearly */
const aes_pair = () => { const inv = rnd(2) << 12, [d, n] = [v(), v()]; return [0x4e284800 | inv | n << 5 | d, 0x4e286800 | (rnd(5) ? inv : rnd(2) << 12) | (rnd(5) ? d : v()) << 5 | (rnd(5) ? d : v())]; };

/** As OpenSSL has them: MOV Vt, Vd; SHA256H Qd, Qn, Vm; SHA256H2 Qn, Qt, Vm; sometimes only nearly */
const sha_pair = () => { const [d, n, m, t] = [v(), v(), v(), v()]; return [...(rnd(4) ? [0x4ea01c00 | d << 16 | d << 5 | t] : []), 0x5e004000 | m << 16 | n << 5 | d, 0x5e005000 | (rnd(5) ? m : v()) << 16 | t << 5 | (rnd(5) ? n : v())]; };
const LOOPS = 20000, INSNS = LOOPS * 300, START = [0x100, 0xff4, 0x1fe3, 0x2ff8];
const data = new Uint8Array(0x4000);
for (let i = 0; i < data.length; i++) data[i] = rnd(8) ? rnd(256) : pick([0, 0xff, 0x80, 0x7f]);

function program(body) {
  const p = new Prog().put(0, data);
  p.li(21, DATA);
  for (let i = 0; i < 32; i += 2) p.code.push((0xad400000 | (i / 2) << 15 | (i + 1) << 10 | 21 << 5 | i) >>> 0); // ldp q, q
  for (let i = 0; i < 8; i++) p.li(i, BigInt(rnd(2 ** 31)) << BigInt(rnd(33)));
  p.li(20, 5); p.li(22, Math.floor(INSNS / body.length));
  const top = p.code.length;
  START.forEach((at, i) => p.li(16 + i, DATA + BigInt(at)));
  p.code.push(...body.map((x) => x >>> 0));
  p.code.push(0xf10006d6); // subs x22, x22, #1
  p.code.push((0x54000001 | ((top - p.code.length) & 0x7ffff) << 5) >>> 0); // b.ne top
  p.li(21, DATA);
  for (let i = 0; i < 32; i += 2) p.code.push((0xad000000 | (i / 2) << 15 | (i + 1) << 10 | 21 << 5 | i) >>> 0); // stp q, q
  p.code.push(0x910802b5); // add x21, x21, #0x200
  for (let i = 0; i < 20; i += 2) p.code.push((0xa9000000 | i << 15 | (i + 1) << 10 | 21 << 5 | i) >>> 0); // stp x, x
  return p.sys(64, [I(1), D(0), I(data.length)]).elf();
}
let handed = 0, ran = 0;
async function run(elf, options) {
  const vm = new Armless({ wasm, memory_mb: 32, autostart: false, jit_threshold: 1, jit_sync: true, filesystem: filesystem({ f: elf }), user: { argv: ["/bin/f"] }, ...options });
  const out = []; vm.on("console", (b) => out.push(Buffer.from(b)));
  await vm.ready;
  const stopped = new Promise((r) => vm.on("stop", r)); vm.run();
  const { code } = await stopped;
  handed = vm.exports.armless_jit_stat(6);
  ran = vm.exports.armless_jit_stat(5);
  vm.destroy();
  return code + " " + Buffer.concat(out).toString("latin1");
}
const names = process.argv[4]?.split(",") ?? Object.keys(FAMILIES);
let wrong = 0;
async function differs(body) {
  const elf = program_of(body);
  const want = await run(elf, { jit: false });
  for (const o of [{}, { jit_simd: false }]) if (await run(elf, o) !== want) return JSON.stringify(o);
  return "";
}
let program_of;
for (let n = 0; n < programs; n++) {
  let body = [];
  while (body.length < 300) {
    // Registers from the data, and what comes out into it, for no value to settle at 0 or all ones and hide the rest
    const d = v();
    const x = rnd(12) || process.argv[4] ? [FAMILIES[pick(names)]()] : pick([aes_pair, sha_pair])();
    body.push((0x3dc00000 | rnd(0x200) << 10 | 21 << 5 | rnd(32)) >>> 0, ...x, (0x3d800000 | (0x200 + rnd(0x200)) << 10 | 21 << 5 | (rnd(4) ? x.at(-1) & 31 : d)) >>> 0);
  }
  const keep = seed; program_of = (b) => { seed = keep; return program(b); };
  const elf = program_of(body), want = await run(elf, { jit: false });
  const got = await run(elf, {}), left = handed, compiled = ran;
  if (!want.startsWith("0 ") || want.length < data.length) { console.log(`program ${n}: ended with ${want.slice(0, 12)}`); wrong++; }
  if (compiled < 100_000) { console.log(`program ${n}: only ${compiled} instructions ran compiled`); wrong++; }
  if (got === want && await run(elf, { jit_simd: false }) === want) {
    // (Those that cross into another page do)
    if (left > LOOPS * body.filter((x) => (x >>> 25 & 0x5f) === 6).length) { console.log(`program ${n}: ${left} instructions left to the interpreter`); wrong++; }
    continue;
  }
  wrong++;
  // Without what it doesn't need
  for (let size = 128; size >= 1; size >>= 1) for (let i = 0; i < body.length;) {
    const less = body.toSpliced(i, size);
    if (less.length && less.length < body.length && await differs(less)) body = less; else i += size;
  }
  console.log(`program ${n} differs (${await differs(body)}): ${body.map((x) => (x >>> 0).toString(16).padStart(8, "0")).join(" ")}`);
  if (wrong > 4) break;
}
console.log(`${programs} programs, ${wrong} wrong`);
process.exitCode = wrong ? 1 : 0;
