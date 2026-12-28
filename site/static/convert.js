// The video converter (site/examples/convert-video.md): sh and Alpine's ffmpeg with no kernel. The
// visitor's file goes into the guest through the stdin of a `cat` (vm.spawn), the page types an
// ffmpeg command into the shell, where its progress shows, and the file it made comes back through
// another cat's stdout. Nothing leaves the tab.
(async () => {
  const LIMIT = 100 * 1048576;
  const root = document.querySelector('[data-machine="convert"]');
  if (!root) return;
  const q = (sel) => root.querySelector(sel);
  const file = q("[data-file]"), clip = q("[data-clip]"), go = q("[data-convert]");
  const about = q("[data-input]"), result = q("[data-result]");
  const env = ["PATH=/usr/bin:/bin", "HOME=/root", "TERM=xterm-256color", "PS1=~ # "];

  // What each choice runs, and what it makes
  const TO = {
    gif: { args: '-t 5 -vf "fps=10,scale=320:-2"', type: "image/gif", show: "img" },
    mp4: { args: '-vf "scale=426:-2" -c:v libx264 -preset veryfast -crf 28 -movflags +faststart', type: "video/mp4", show: "video" },
    jpg: { args: "-frames:v 1 -update 1", type: "image/jpeg", show: "img" },
    mp3: { args: "-vn", type: "audio/mpeg", show: "audio" },
  };
  const size = (n) => (n < 1e6 ? `${Math.ceil(n / 1e3)} KB` : `${(n / 1e6).toFixed(1)} MB`);

  const m = await ArmlessMachine.mount(root, {
    needs: "ffmpeg",
    options: (at) => ({
      cpus: 1,
      memory_mb: 512,
      filesystem: { json: at("demo/ffmpeg/filesystem.json"), baseurl: at("demo/ffmpeg/blobs/") },
      user: { argv: ["sh"], env, cwd: "/root" },
    }),
    keys: [["^C", "\x03", "Stop ffmpeg with ctrl+c"]],
  });
  await m.waitFor(/#\s*$/);
  m.set("ready", "sh and ffmpeg, no kernel");

  // Run a program beside the shell: what goes to its stdin, and its stdout as a Blob
  async function run(argv, input) {
    const job = await m.vm.spawn({ argv, env, cwd: "/root" });
    if (input) job.write(input);
    job.closeInput();
    const out = [];
    for (;;) {
      const { stdout, exit } = job.poll();
      out.push(stdout);
      if (exit !== null) {
        job.release();
        if (exit !== 0) throw new Error(`${argv[0]} ended with ${exit}`);
        return new Blob(out);
      }
      await new Promise((r) => setTimeout(r, 20));
    }
  }

  // Type a command into the shell and wait for its status
  async function shell(command) {
    const done = m.waitFor(/^exit (\d+)/m, { fresh: true });
    m.vm.console_input(`${command}; echo "exit $?"\n`);
    const [, status] = await done;
    if (status !== "0") throw new Error("ffmpeg could not do it. The console says why.");
  }

  let ready = false;   // a video is in the guest, at /root/in
  let url = null;      // the last result
  function busy(on) {
    file.disabled = clip.disabled = on;
    go.disabled = on || !ready;
  }
  const say = (text) => result.replaceChildren(Object.assign(document.createElement("p"), { className: "note", textContent: text }));

  // One thing at a time, with the buttons off meanwhile
  async function step(status, fn, where) {
    busy(true);
    m.set("loading", status);
    try {
      await fn();
      m.set("ready", "done. the shell is yours too");
    } catch (e) {
      where(e.message);
      m.set("ready", "that did not work. try another");
    }
    busy(false);
  }
  const tell = (text) => (about.textContent = text);

  file.addEventListener("change", () => {
    const f = file.files[0];
    if (!f) return;
    if (f.size > LIMIT) return tell(`${f.name} is ${size(f.size)}. The limit here is 100 MB.`);
    step("copying it into the guest", async () => {
      await run(["sh", "-c", "cat > in"], new Uint8Array(await f.arrayBuffer()));
      ready = true;
      tell(`${f.name}, ${size(f.size)}, is in the guest as /root/in.`);
    }, tell);
  });

  clip.addEventListener("click", () => step("ffmpeg is making a clip", async () => {
    await shell("ffmpeg -nostdin -hide_banner -loglevel warning -stats -stats_period 1 -y -f lavfi -i testsrc2=size=640x360:rate=24 -f lavfi -i sine=440 -t 5 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -f mp4 in");
    ready = true;
    tell("A 5-second clip ffmpeg made, in the guest as /root/in.");
  }, tell));

  go.addEventListener("click", () => {
    const to = root.querySelector('input[name="to"]:checked').value;
    const { args, type, show } = TO[to];
    step("ffmpeg is converting", async () => {
      say("Working. The console shows how far it is.");
      const t0 = performance.now();
      await shell(`ffmpeg -nostdin -hide_banner -loglevel warning -stats -stats_period 1 -y -i in ${args} out.${to}`);
      const seconds = ((performance.now() - t0) / 1000).toFixed(1);
      const blob = new Blob([await run(["cat", `out.${to}`])], { type });
      if (url) URL.revokeObjectURL(url);
      url = URL.createObjectURL(blob);
      const seen = Object.assign(document.createElement(show), { src: url });
      if (show === "img") seen.alt = "What ffmpeg made";
      else seen.controls = true;
      const link = Object.assign(document.createElement("a"), { href: url, download: `converted.${to}`, className: "btn", textContent: `download, ${size(blob.size)}` });
      const note = Object.assign(document.createElement("p"), { className: "note", textContent: `Made in ${seconds} s.` });
      result.replaceChildren(seen, link, note);
      // The pane scrolls by itself: show what was made, once it has a height
      const pane = q(".side-body");
      const down = () => (pane.scrollTop = pane.scrollHeight);
      down();
      for (const event of ["load", "loadeddata"]) seen.addEventListener(event, down);
    }, say);
  });

  busy(false);
})();
