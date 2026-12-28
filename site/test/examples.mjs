#!/usr/bin/env node
// Runs what each example page does, with the page's assets (site/static/demo) and armless.js from
// the release, and checks what a visitor would see:
//
// - native-snapshot: the native snapshot restores and says where it was saved
// - fresh-randomness: two restores of it read different bytes from /dev/urandom
// - no-kernel: sh in user mode, ps and /proc/self/status; and the race, the same python3 with no
//   kernel and under Linux (demo/py), each answering a line with its own release
// - time-asleep: a saved process's pending sleep comes due at once when restored told it slept
//   past it, and keeps its time left when told nothing
// - egress: allow() is asked for each request, and a refused one is a 502 in the guest (a private
//   address, so nothing leaves this machine)
// - convert-video: ffmpeg makes a clip, a file goes in through a job's stdin, and a GIF comes out
//   through another's stdout
// - gpu, shader: with no GPU answering gpu.internal the Vulkan program says there is none; on one
//   it draws frames, the new shader once its file is saved, and vulkaninfo names armless's driver
// - llama: llama.cpp writes the same words on the GPU as natively (site/static/gpu-native.json)
//
//   node site/test/examples.mjs [DEMO_DIR]
//
// WEBGPU_MODULE is where the `webgpu` package (Dawn) is, for the GPU's; without it they are skipped.
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const dir = path.resolve(process.argv[2] || path.join(here, "../static/demo"));
const config = JSON.parse(fs.readFileSync(path.join(dir, "config.json"), "utf8"));
const { Armless } = createRequire(import.meta.url)(path.join(dir, "armless.js"));
const at = (f) => path.join(dir, f);
const plain = (s) => s.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "");
const fsopt = { json: at("fs/filesystem.json"), baseurl: at("fs/blobs") + "/" };
const env = ["PATH=/bin", "HOME=/root", "TERM=xterm", "PS1=~ # "];
const user = { memory_mb: 64, filesystem: fsopt, user: { argv: ["sh"], env, cwd: "/root" } };

const t0 = performance.now();
const secs = () => ((performance.now() - t0) / 1000).toFixed(1) + "s";
let failed = false;

async function machine(options) {
  const vm = new Armless({ wasm: at("armless.wasm"), memory_mb: config.memory_mb, cpus: 1, ...options });
  const decoder = new TextDecoder();
  let out = "";
  vm.on("console", (b) => { out += decoder.decode(b, { stream: true }); });
  await vm.ready;
  return {
    vm,
    type: (text) => vm.console_input(text),
    // Wait for the console to match
    async wait(re, what, timeout = 60_000) {
      const end = performance.now() + timeout;
      while (performance.now() < end) {
        const m = re.exec(plain(out));
        if (m) return m;
        await new Promise((r) => setTimeout(r, 50));
      }
      throw new Error(`no ${what}\n--- console ---\n${plain(out).slice(-800)}`);
    },
    text: () => plain(out),
  };
}

async function example(name, fn) {
  try {
    await fn();
    console.log(`ok ${secs()}: ${name}`);
  } catch (e) {
    failed = true;
    console.error(`FAIL ${secs()}: ${name}: ${e.message}`);
  }
}

if (config.native) {
  await example("native-snapshot: restores and says where it was saved", async () => {
    const m = await machine({ initial_state: at("native.bin.zst") });
    m.type("cat /root/origin\n");
    await m.wait(/^Booted and saved by a native armless-run on \S+/m, "the origin line");
    m.vm.destroy();
  });

  await example("fresh-randomness: two copies read different bytes", async () => {
    const reads = [];
    for (let i = 0; i < 2; i++) {
      const m = await machine({ initial_state: at("native.bin.zst") });
      m.type("head -c 16 /dev/urandom | od -An -tx1\n");
      reads.push((await m.wait(/^((?: [0-9a-f]{2}){16})\s*$/m, "16 random bytes"))[1]);
      m.vm.destroy();
    }
    if (reads[0] === reads[1]) throw new Error(`both copies read ${reads[0]}`);
  });
} else {
  console.log("skip: no native snapshot in this build (native-snapshot, fresh-randomness)");
}

await example("no-kernel: sh in user mode lists its processes and its memory", async () => {
  const m = await machine(user);
  await m.wait(/# $/m, "a prompt");
  m.type("uname -s; ps; grep VmRSS /proc/self/status\n");
  await m.wait(/PID\s+USER[\s\S]*\bsh\b[\s\S]*VmRSS:\s+\d+ kB/, "ps and VmRSS");
  m.vm.destroy();
});

await example("time-asleep: a pending sleep comes due on a restore told it slept, not on one told nothing", async () => {
  const m = await machine(user);
  await m.wait(/# $/m, "a prompt");
  m.type("(sleep 20; echo TIMER-FIRED) & echo STARTED\n");
  await m.wait(/^STARTED/m, "the timer set");
  await m.vm.stop();
  const state = await m.vm.save_state();
  const process = await m.vm.save_process();
  m.vm.destroy();

  const told = await machine({ ...user, user: undefined, initial_state: state, user_state: process, user_asleep_ms: 60_000 });
  await told.wait(/TIMER-FIRED\r?\n/, "the timer, at once", 5_000);
  told.vm.destroy();

  const untold = await machine({ ...user, user: undefined, initial_state: state, user_state: process, user_asleep_ms: 0 });
  await new Promise((r) => setTimeout(r, 4_000));
  if (/TIMER-FIRED\r?\n/.test(untold.text())) throw new Error("the timer fired with time still left");
  untold.vm.destroy();
});

await example("egress: allow() is asked, and a refused request is a 502 in the guest", async () => {
  const asked = [];
  const m = await machine({
    boot: { kernel: at("Image.gz"), initrd: at("initrd.cpio"), cmdline: config.cmdline },
    network: { allow: ({ host }) => { asked.push(host); return !Armless.private_host(host); } },
  });
  await m.wait(/# $/m, "a prompt");
  m.type("wget -qO- http://10.0.0.1/; echo RC=$?\n");
  await m.wait(/502 Bad Gateway[\s\S]*^RC=1/m, "a 502 for the private address");
  if (!asked.includes("10.0.0.1")) throw new Error(`allow() was asked about ${JSON.stringify(asked)}`);
  m.vm.destroy();
});

// The GPU's machines, as their pages make them, on Dawn
const vkenv = ["PATH=/usr/bin:/bin", "HOME=/root", "PS1=~ # "];
const vulkan = (name, memory_mb) => ({
  memory_mb,
  filesystem: { json: at(`${name}/filesystem.json`), baseurl: at(`${name}/blobs`) + "/" },
  network: { allow: () => false },
  user: { argv: ["sh"], env: vkenv, cwd: "/root" },
});
let gpu = null;
if (process.env.WEBGPU_MODULE) {
  const webgpu = await import(pathToFileURL(process.env.WEBGPU_MODULE).href);
  Object.assign(globalThis, webgpu.globals);
  gpu = webgpu.create([]);
  if (!(await gpu.requestAdapter())) throw new Error("WEBGPU_MODULE has no GPU");
}
const attach = (vm) => createRequire(import.meta.url)(at("armless-gpu.js")).attach(vm, { gpu });

if (config.vulkan) {
  await example("gpu: with no GPU answering, the Vulkan program says there is none", async () => {
    const m = await machine(vulkan("vulkan", 768));
    await m.wait(/# $/m, "a prompt");
    m.type("shade room.glsl 64 40 1; echo RC=$?\n");
    await m.wait(/^shade: .+[\s\S]*^RC=1/m, "the program's word that there is no GPU");
    m.vm.destroy();
  });
}
if (config.vulkan && gpu) {
  await example("gpu, shader: vulkaninfo names the driver, frames come, and a saved change is drawn", async () => {
    const m = await machine(vulkan("vulkan", 768));
    attach(m.vm);
    await m.wait(/# $/m, "a prompt");
    m.type("vulkaninfo --summary | grep driver\n");
    await m.wait(/driverName\s+= armless\s+driverInfo\s+= WebGPU/, "armless's driver on WebGPU");
    const job = await m.vm.spawn({ argv: ["shade", "plasma.glsl", "64", "40"], env: vkenv, cwd: "/root" });
    const SIZE = 8 + 64 * 40 * 4;
    let bytes = Buffer.alloc(0), said = "";
    const frame = async (good, what) => {
      const end = performance.now() + 60_000;
      while (performance.now() < end) {
        const { stdout, stderr, exit } = job.poll();
        said += Buffer.from(stderr).toString();
        if (exit !== null) throw new Error(`shade ended with ${exit}: ${said}`);
        bytes = Buffer.concat([bytes, stdout]);
        while (bytes.length >= SIZE) {
          if (bytes.subarray(0, 4).toString() !== "FRM4") throw new Error("not a frame");
          if (good(bytes.subarray(8, SIZE))) return;
          bytes = bytes.subarray(SIZE);
        }
        await new Promise((r) => setTimeout(r, 20));
      }
      throw new Error(`no ${what}: ${said}`);
    };
    await frame((px) => new Set(px).size > 50, "plasma");
    m.type("echo 'void mainImage(out vec4 c, in vec2 p) { c = vec4(1.0, 0.0, 0.0, 1.0); }' > plasma.glsl\n");
    await frame((px) => px[0] === 255 && px[1] === 0 && px[2] === 0, "red once the file was saved");
    job.closeInput();
    m.vm.destroy();
  });
} else {
  console.log("skip: gpu, shader (no Vulkan filesystem in this build, or no WEBGPU_MODULE)");
}

if (config.llama && gpu) {
  await example("llama: llama.cpp writes on the GPU what it wrote natively", async () => {
    const native = JSON.parse(fs.readFileSync(path.join(here, "../static/gpu-native.json"), "utf8")).story;
    const m = await machine(vulkan("llama", 2048));
    attach(m.vm);
    await m.wait(/# $/m, "a prompt");
    m.type("llama-completion -m /models/stories.gguf -ngl 99 -t 1 -n 12 --temp 0 -no-cnv --no-warmup -p 'Once upon a time' 2>log; echo RC=$?; grep -c Vulkan0 log\n");
    const [, story, found] = await m.wait(/2>log[^\n]*\n([\s\S]*)^RC=0\s+(\d+)/m, "a story", 120_000);
    // (A software GPU rounds as it does: the first words are the likeliest by far)
    const first = native.split(" ").slice(0, 6).join(" ");
    if (!story.includes("Once upon a time" + first) || found === "0") throw new Error(`wrote ${story}`);
    m.vm.destroy();
  });
} else {
  console.log("skip: llama (no llama filesystem in this build, or no WEBGPU_MODULE)");
}

if (config.ffmpeg) {
  await example("convert-video: a clip goes in through a job's stdin, and a GIF of it comes out", async () => {
    const cwd = "/root";
    const ffenv = ["PATH=/usr/bin:/bin", "HOME=/root", "PS1=~ # "];
    const m = await machine({
      memory_mb: 512,
      filesystem: { json: at("ffmpeg/filesystem.json"), baseurl: at("ffmpeg/blobs") + "/" },
      user: { argv: ["sh"], env: ffenv, cwd },
    });
    await m.wait(/# $/m, "a prompt");
    const run = async (argv, input) => {
      const job = await m.vm.spawn({ argv, env: ffenv, cwd });
      if (input) job.write(input);
      job.closeInput();
      const out = [];
      for (;;) {
        const { stdout, exit } = job.poll();
        out.push(Buffer.from(stdout));
        if (exit !== null) {
          job.release();
          if (exit !== 0) throw new Error(`${argv.join(" ")} ended with ${exit}`);
          return Buffer.concat(out);
        }
        await new Promise((r) => setTimeout(r, 20));
      }
    };
    m.type("ffmpeg -nostdin -loglevel error -y -f lavfi -i testsrc2=size=160x90:rate=10 -t 1 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -f mp4 clip; echo RC=$?\n");
    await m.wait(/^RC=0/m, "the clip");
    const clip = await run(["cat", "clip"]);
    await run(["sh", "-c", "cat > in"], clip);
    m.type('ffmpeg -nostdin -loglevel error -y -i in -t 5 -vf "fps=10,scale=320:-2" out.gif; echo GIF=$?\n');
    await m.wait(/^GIF=0/m, "the GIF");
    const gif = await run(["cat", "out.gif"]);
    if (gif.subarray(0, 6).toString("latin1") !== "GIF89a") throw new Error(`not a GIF: ${gif.length} bytes`);
    m.vm.destroy();
  });
} else {
  console.log("skip: convert-video (no ffmpeg filesystem in this build)");
}

if (config.python) {
  await example("no-kernel: the same python3 with no kernel and under Linux, os.stat and a child in both", async () => {
    const py = { json: at("py/filesystem.json"), baseurl: at("py/blobs") + "/" };
    const line = 'import os, subprocess; print("RACE", os.uname().release, os.stat("/usr/bin/python3").st_size > 0, subprocess.run(["sh", "-c", "exit 7"]).returncode)\n';
    const sides = [
      [{ user: { argv: ["python3"], env: ["PATH=/usr/bin:/bin", "HOME=/root", "TERM=xterm"], cwd: "/root" } }, "6.6.0-armless-user"],
      [{ boot: { kernel: at("Image.gz"), initrd: at("initrd.cpio"), cmdline: `${config.cmdline} python` } }, config.linux],
    ];
    for (const [options, release] of sides) {
      const m = await machine({ filesystem: py, ...options });
      await m.wait(/>>> $/, "python3's prompt");
      m.type(line);
      const [, got, ok, code] = await m.wait(/^RACE (\S+) (\S+) (\d+)\s*$/m, "python3's answer");
      if (!got.startsWith(release) || ok !== "True" || code !== "7") throw new Error(`said ${got} ${ok} ${code}, wanted ${release} True 7`);
      m.vm.destroy();
    }
  });
} else {
  console.log("skip: no-kernel's race (no python filesystem in this build)");
}

console.log(failed ? `examples.mjs: failed (${secs()})` : `examples.mjs: passed in ${secs()}`);
process.exit(failed ? 1 : 0);
