// llama.cpp on the visitor's GPU (site/examples/llama.md): Alpine's llama-completion in user mode,
// typed into the shell, so its command is there to read and change. Beside it, the story it wrote
// natively (site/record-gpu.exs) with the same opening, and whether this one is the same. It writes
// one story, or one after another until the visitor stops it.
(async () => {
  const root = document.querySelector('[data-machine="llama"]');
  if (!root) return;
  const q = (sel) => root.querySelector(sel);
  const opening = q("[data-opening]"), vary = q("[data-vary]"), cpu = q("[data-cpu]"), go = q("[data-go]"), verdict = q("[data-verdict]");
  const env = ["PATH=/usr/bin:/bin", "HOME=/root", "TERM=xterm-256color", "PS1=~ # "];
  const FIRST = "Once upon a time";
  const native = await (await fetch(ArmlessMachine.at("gpu-native.json"))).json();
  q("[data-native]").textContent = native.story;

  const m = await ArmlessMachine.mount(root, {
    needs: "llama",
    scripts: ["vulkan.js", "demo/armless-gpu.js"],
    options: (at) => ({
      cpus: 1,
      memory_mb: 2048,
      filesystem: { json: at("demo/llama/filesystem.json"), baseurl: at("demo/llama/blobs/") },
      gpu: true,
      user: { argv: ["sh"], env, cwd: "/root" },
    }),
    keys: [["^C", "\x03", "Stop llama.cpp with ctrl+c"]],
  });
  await m.waitFor(/#\s*$/);
  const gpu = await ArmlessVulkan.gpu();
  if (!gpu) { cpu.checked = cpu.disabled = true; verdict.textContent = ArmlessVulkan.NO_GPU + ". llama.cpp can still write on the emulated CPU."; }
  m.set("ready", "sh, no kernel");
  ArmlessVulkan.meters(q("[data-meters]"), m.vm);
  opening.disabled = vary.disabled = go.disabled = false;
  cpu.disabled = !gpu;

  // One story. Whether it was written to its end
  let stopped = null;
  async function write() {
    const start = opening.value.trim() || FIRST;
    const chosen = vary.checked ? `--temp 0.8 --seed ${Math.floor(Math.random() * 2 ** 31)}` : "--temp 0";
    const where = cpu.checked ? "-dev none -ngl 0" : "-ngl 99";
    // (Quoted for the shell: whatever the visitor wrote is one argument)
    const command = `llama-completion -m /models/stories.gguf ${where} -t 1 -n 48 ${chosen} -no-cnv --no-warmup --no-display-prompt -p '${start.replaceAll("'", `'\\''`)}' 2>log; echo "exit $?"; grep 'eval time' log`;
    go.disabled = true;
    m.set("loading", cpu.checked ? "loading the model" : "loading the model and compiling shaders");
    verdict.textContent = "";
    const t0 = performance.now();
    let first = 0;
    // The shell shows the command as it is typed, on as many lines as it takes. What comes after
    // the Enter is llama.cpp's
    const typed = m.waitFor(/l\s*o\s*g$/, { fresh: true });
    m.vm.console_input(command);
    await typed;
    const over = m.waitFor(/^\s*\n([\s\S]*?)\r?\n?exit (\d+)\r?\n([\s\S]*?)~ # $/, { fresh: true });
    m.waitFor(/\S/, { fresh: true }).then(() => { first = performance.now(); m.set("ready", "writing"); });
    m.vm.console_input("\n");
    // Stopping is ctrl+c, which the shell answers with its prompt
    const cut = new Promise((resolve) => {
      stopped = () => { go.disabled = true; m.waitFor(/~ # $/, { fresh: true }).then(() => resolve(null)); m.vm.console_input("\x03"); };
    });
    go.textContent = "stop";
    go.disabled = false;
    const wrote = await Promise.race([cut, over]);
    const asked = go.disabled;
    stopped = null;
    go.disabled = false;
    if (!wrote || asked) { m.set("ready", "stopped"); return false; }
    const [, story, status, times] = wrote;
    if (status !== "0") {
      m.set("ready", "llama.cpp ended early");
      verdict.textContent = "It did not finish. Its messages are in the file log: type `tail log`.";
      return false;
    }
    const speed = Number(times.match(/(?<!prompt )eval time =[\s\S]*?([\d.]+) tokens per second/)?.[1]);
    m.set("ready", speed ? `${speed.toFixed(1)} tokens a second` : "done");
    const same = story.replace(/\s+/g, " ").trim() === native.story.replace(/\s+/g, " ").trim();
    verdict.textContent = (vary.checked ? "Chosen at random, so it is new each time."
      : start !== FIRST ? "Another opening, so there is no native text to compare it with."
      : same ? "Word for word the native text."
      : "Not the native text: this GPU rounds the model's numbers differently, and it took another word.") +
      ` The first word came after ${((first - t0) / 1000).toFixed(1)} s.`;
    return true;
  }
  go.addEventListener("click", async () => {
    if (stopped) return stopped();
    while (await write() && vary.checked);
    go.textContent = "write it again";
  });
})();
