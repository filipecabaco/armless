// The GPU example (site/examples/gpu.md): site/guest/shade, a Vulkan program, draws the same 60
// frames here as it did natively (site/record-gpu.exs), and the page compares the last one, pixel
// by pixel. Then vulkaninfo, Alpine's own, says what a program finds. The machine is in user mode,
// with a network for the GPU's connection alone (allow() lets nothing out).
(async () => {
  const root = document.querySelector('[data-machine="gpu"]');
  if (!root) return;
  const q = (sel) => root.querySelector(sel);
  const { at, load, config } = ArmlessMachine;
  const status = q('[data-part="status"]'), verdict = q("[data-verdict]"), canvas = q("canvas");
  const again = q("[data-again]"), live = q("[data-live]");
  const set = (state, text) => { status.dataset.state = state; status.textContent = text; };
  const stop = (short, long) => { set("error", short); verdict.textContent = long; };
  const FRAMES = 60;
  const env = ["PATH=/usr/bin:/bin", "HOME=/root"];

  const native = await (await fetch(at("gpu-native.json"))).json();
  q("[data-info-native]").textContent = native.vulkaninfo.join("\n");

  set("loading", "loading");
  const built = await config().catch(() => null);
  if (!built?.vulkan) return stop("not in this build", "This example's files are not part of this build.");
  await Promise.all(["vulkan.js", "demo/armless.js", "demo/armless-gpu.js"].map((path) => load(at(path))));
  const { W, H, NO_GPU, gpu, start, frames, rate, pointer, meters, text } = ArmlessVulkan;
  if (!(await gpu())) {
    q("[data-info]").textContent = "no GPU";
    return stop("no WebGPU", NO_GPU + ". The recorded picture is what it draws where there is one.");
  }

  const vm = new Armless({
    wasm: at("demo/armless.wasm"),
    memory_mb: 768,
    filesystem: { json: at("demo/vulkan/filesystem.json"), baseurl: at("demo/vulkan/blobs/") },
    network: { allow: () => false },
    user: { argv: ["sh"], env, cwd: "/root" },
  });
  window.armless ??= vm;
  vm.on("error", (e) => stop("the machine stopped", e.message || String(e)));
  ArmlessGPU.attach(vm);
  await vm.ready;
  vm.run();
  meters(q("[data-meters]"), vm);

  // The native picture's pixels, to compare with
  const picture = q("[data-native]");
  await picture.decode();
  const flat = Object.assign(document.createElement("canvas"), { width: W, height: H }).getContext("2d");
  flat.drawImage(picture, 0, 0);
  const wanted = flat.getImageData(0, 0, W, H).data;

  let job = null, said = "";
  const shade = (args, seen) => {
    said = "";
    set("loading", "compiling the shader");
    return start(vm, { argv: ["shade", "room.glsl", W, H, ...args].map(String), env, cwd: "/root" },
      { out: frames(canvas, seen), err: (t) => { said += t; } });
  };
  const buttons = (on) => { again.disabled = live.disabled = !on; };

  function compare(pixels) {
    let same = 0, most = 0;
    for (let i = 0; i < pixels.length; i += 4) {
      const d = Math.max(Math.abs(pixels[i] - wanted[i]), Math.abs(pixels[i + 1] - wanted[i + 1]), Math.abs(pixels[i + 2] - wanted[i + 2]));
      if (!d) same++;
      if (d > most) most = d;
    }
    if (same === W * H) return "The last frame is the native one, in every pixel.";
    const share = Math.floor((same / (W * H)) * 1000) / 10;
    return `Of the last frame's 256,000 pixels, ${share}% are exactly the native ones. The largest difference is ${most} of 255 steps: ` +
      "each shader compiler rounds in its own way, and light that bounces makes that bigger.";
  }

  async function sixty() {
    buttons(false);
    let n = 0, first = 0, last = null;
    job = await shade([FRAMES], (pixels) => {
      if (!n++) first = performance.now();
      last = pixels;
      set("ready", `frame ${n} of ${FRAMES}`);
    });
    job.closeInput();
    const code = await job.done;
    job = null;
    buttons(true);
    if (n !== FRAMES) return stop("it stopped", `The program ended early, with ${code}. It said: ${said.slice(-600)}`);
    // (From the first frame on: before it the shader is compiled)
    set("ready", `${FRAMES} frames, ${Math.round(((FRAMES - 1) * 1000) / (performance.now() - first))} a second`);
    verdict.textContent = compare(last);
  }

  async function keep() {
    if (job) return job.closeInput();
    again.disabled = true;
    live.textContent = "stop";
    verdict.textContent = "Running until you stop it. The pointer over the picture holds the lamp.";
    job = await shade([], rate((fps) => set("ready", `${fps} frames a second`)));
    const code = await job.done;
    job = null;
    live.textContent = "keep it running";
    buttons(true);
    if (code) stop("it stopped", `The program ended with ${code}. It said: ${said.slice(-600)}`);
    else set("ready", "stopped");
  }
  pointer(canvas, () => job);
  again.addEventListener("click", sixty);
  live.addEventListener("click", keep);
  await sixty();

  // What vulkaninfo says here and said natively, the lines that differ bright
  let out = "";
  const asked = await start(vm, { argv: ["vulkaninfo", "--summary"], env, cwd: "/root" }, { out: (b) => { out += text(b); } });
  asked.closeInput();
  await asked.done;
  const mine = (out.split("GPU0:\n")[1] ?? out).split("\n").map((l) => l.trim()).filter(Boolean);
  const fill = (el, lines, others) => el.replaceChildren(...lines.map((line, i) =>
    Object.assign(document.createElement("span"), { className: line === others[i] ? "same" : "differs", textContent: line + "\n" })));
  fill(q("[data-info]"), mine, native.vulkaninfo);
  fill(q("[data-info-native]"), native.vulkaninfo, mine);
})();
