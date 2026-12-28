// The live shader (site/examples/shader.md): sh in user mode, and beside its console what
// site/guest/shade draws of a shader in the guest's files, again each time the visitor saves it.
(async () => {
  const root = document.querySelector('[data-machine="shader"]');
  if (!root) return;
  const q = (sel) => root.querySelector(sel);
  const canvas = q("canvas"), says = q("[data-says]"), log = q("[data-log]"), live = q("[data-live]");
  const picks = [...root.querySelectorAll('input[name="file"]')], tries = [...root.querySelectorAll("[data-try]")];
  const env = ["PATH=/usr/bin:/bin", "HOME=/root", "TERM=xterm-256color", "PS1=~ # "];

  const m = await ArmlessMachine.mount(root, {
    needs: "vulkan",
    scripts: ["vulkan.js", "demo/armless-gpu.js"],
    options: (at) => ({
      cpus: 1,
      memory_mb: 768,
      filesystem: { json: at("demo/vulkan/filesystem.json"), baseurl: at("demo/vulkan/blobs/") },
      gpu: true,
      user: { argv: ["sh"], env, cwd: "/root" },
    }),
    keys: [["vi", "vi room.glsl\n", "Edit the room's shader in vi"], [":w", "\x1b:w\n", "Save in vi"], [":q!", "\x1b:q!\n", "Leave vi"]],
  });
  await m.waitFor(/#\s*$/);
  m.set("ready", "sh, no kernel. the shell is yours");
  const { W, H, NO_GPU, gpu, start, frames, rate, pointer, meters } = ArmlessVulkan;
  if (!(await gpu())) { says.textContent = NO_GPU + "."; return; }
  meters(q("[data-meters]"), m.vm);

  let job = null;
  async function end() {
    if (job) { const before = job; job = null; before.closeInput(); await before.done; }
    live.textContent = "keep it running";
  }
  async function draw(file) {
    await end();
    says.textContent = `compiling ${file}`;
    const mine = await start(m.vm, { argv: ["shade", file, String(W), String(H)], env, cwd: "/root" }, {
      out: frames(canvas, rate((fps) => { says.textContent = `${file}: ${fps} frames a second`; })),
      shown: true,
      err: (t) => { log.textContent = (log.textContent + t).slice(-3000); log.scrollTop = log.scrollHeight; },
    });
    job = mine;
    live.textContent = "stop";
    mine.done.then((code) => { if (job === mine) { job = null; live.textContent = "keep it running"; says.textContent = `the drawing program ended with ${code}`; } });
  }
  pointer(canvas, () => job);

  // One at a time: the file picked last is the one drawn
  let turn = Promise.resolve();
  const pick = (file) => {
    for (const p of picks) p.checked = p.value === file;
    return (turn = turn.then(() => draw(file)));
  };
  const picked = () => picks.find((p) => p.checked).value;
  live.disabled = false;
  live.addEventListener("click", () => {
    if (job) turn = turn.then(end).then(() => { says.textContent = "stopped"; });
    else pick(picked());
  });
  for (const p of picks) { p.disabled = false; p.addEventListener("change", () => pick(p.value)); }
  // Each try is a command, typed into the visitor's shell, and drawn even after a stop
  for (const b of tries) {
    b.disabled = false;
    b.addEventListener("click", () => { if (!job || picked() !== "room.glsl") pick("room.glsl"); m.type(b.dataset.try + "\n"); });
  }
  await pick("room.glsl");
})();
