// The `gpu` option of armless.js: the machine is given the GPU's network card and, before its
// program starts, the Vulkan driver for the C library its filesystem has. The program is machine
// code (prog.mjs) that prints the start of the driver it finds. Needs build/armless.wasm.
import { test } from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import fs from "node:fs";
import os from "node:os";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Prog, I, D, X, filesystem } from "./prog.mjs";

const require = createRequire(import.meta.url);
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const { Armless } = require(path.join(root, "js/armless.js"));
const wasm = path.join(root, "build/armless.wasm");

const AT_FDCWD = 0xffff_ff9c;
const driver = (name) => new TextEncoder().encode(`\x7fELF ${name}`);

/** cat /usr/lib/libvulkan_armless.so: nothing if it isn't there */
const cat = new Prog().put(0x200, "/usr/lib/libvulkan_armless.so\0")
  .sys(56, [I(AT_FDCWD), D(0x200), I(0), I(0)]).save(0x280)
  .sys(63, [X(0x280), D(0x300), I(64)]).save(0x288)
  .sys(64, [I(1), D(0x300), X(0x288)]).elf();

const file = (name) => [name, 0, 0, 0o100755, 0, 0, "empty"];
const dir = (name, entries) => [name, 0, 0, 0o40755, 0, 0, entries];
const LIBC = {
  musl: dir("lib", [file("ld-musl-aarch64.so.1")]),
  gnu: dir("usr", [dir("lib", [dir("aarch64-linux-gnu", [file("libc.so.6")])])]),
};

/** What the program prints on a machine with this libc and these options */
async function found(libc, options) {
  const files = filesystem({ cat });
  if (libc) files.json.fsroot.push(LIBC[libc]);
  const vm = new Armless({ wasm, memory_mb: 64, autostart: false, filesystem: files, user: { argv: ["/bin/cat"] }, ...options });
  try {
    await vm.ready;
    let out = "";
    vm.on("console", (b) => { out += new TextDecoder().decode(b); });
    await new Promise((stopped) => { vm.on("stop", stopped); vm.run(); });
    return { out, network: vm.options.network };
  } finally {
    vm.destroy();
  }
}

/** `fn` with console.warn kept: what it said */
async function warnings(fn) {
  const warn = console.warn, said = [];
  console.warn = (m) => said.push(m);
  try { await fn(); } finally { console.warn = warn; }
  return said;
}

test("the gpu option needs armless-gpu.js", async () => {
  delete globalThis.ArmlessGPU;
  await assert.rejects(found("musl", { gpu: true }), /armless-gpu\.js/);
});

test("the guest gets the driver for its C library", async () => {
  globalThis.ArmlessGPU = require(path.join(root, "js/armless-gpu.js"));
  const gpu = { driver: { musl: driver("musl"), gnu: driver("gnu") } };
  const musl = await found("musl", { gpu });
  assert.equal(musl.out, "\x7fELF musl");
  assert.equal(musl.network.allow(), false, "a network for the GPU alone");
  assert.equal((await found("gnu", { gpu })).out, "\x7fELF gnu");
  assert.equal((await found(null, { gpu })).out, "", "a guest of static programs");
  assert.equal((await found("musl", { gpu: { driver: false } })).out, "", "its own driver");
  assert.equal((await found("musl", {})).out, "", "no GPU");
});

test("the driver is looked for beside the wasm, and the guest runs without one", async () => {
  const at = fs.mkdtempSync(path.join(os.tmpdir(), "armless-driver-"));
  try {
    const copy = path.join(at, "armless.wasm");
    fs.copyFileSync(wasm, copy);
    const said = await warnings(async () => assert.equal((await found("musl", { wasm: copy, gpu: true })).out, ""));
    assert.match(said.join(), /no Vulkan driver for the guest \(armless-vulkan-musl\.so\.zst\)/);
    fs.writeFileSync(path.join(at, "armless-vulkan-musl.so.zst"), driver("beside"));
    assert.equal((await found("musl", { wasm: copy, gpu: true })).out, "\x7fELF beside");
  } finally {
    fs.rmSync(at, { recursive: true });
  }
});
