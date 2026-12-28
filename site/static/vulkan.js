// What the pages of the Vulkan examples share (examples/gpu, shader and llama): whether there is a
// GPU to give, a program run beside the machine's own with its output as it comes, the frames
// site/guest/shade writes drawn on a canvas, the pointer sent to it, and how busy the emulated CPU
// and the GPU are. Loaded by their scripts, before or with the machine's (machine.js).
window.ArmlessVulkan = (() => {
  const W = 640, H = 400;
  const SIZE = 8 + W * H * 4;   // "FRM4", u16 width, u16 height, RGBA
  const NO_GPU = "This browser gives pages no GPU (WebGPU), so the program finds none";
  const text = (bytes) => new TextDecoder().decode(bytes);

  // A browser can have navigator.gpu and still no adapter to give
  const gpu = async () => !!(await navigator.gpu?.requestAdapter().catch(() => null));

  // vm.spawn, its output handed over as it comes: a pipe holds 64 KB, and the program waits while
  // it is full. The job has `done`, a promise of its exit status. With `shown`, output is left in the
  // pipe while the tab is hidden, so a program that draws without end waits and leaves the GPU alone.
  const waiting = new WeakMap();
  async function start(vm, spec, { out = () => {}, err = () => {}, shown = false } = {}) {
    if (!waiting.has(vm)) {
      const jobs = new Map();
      waiting.set(vm, jobs);
      vm.on("spawn-output", ({ pid }) => {
        const more = jobs.get(pid);
        if (more) { jobs.delete(pid); queueMicrotask(more); }
      });
    }
    const jobs = waiting.get(vm);
    const job = await vm.spawn(spec);
    job.done = new Promise((resolve) => {
      (function more() {
        if (shown && document.hidden) return document.addEventListener("visibilitychange", more, { once: true });
        const { stdout, stderr, exit } = job.poll();
        if (stdout.length) out(stdout);
        if (stderr.length) err(text(stderr));
        if (exit === null) return jobs.set(job.pid, more);
        job.release();
        resolve(exit);
      })();
    });
    return job;
  }

  // shade's stdout onto a canvas; `seen` has each frame's pixels
  function frames(canvas, seen) {
    const ctx = canvas.getContext("2d");
    const buf = new Uint8Array(SIZE);
    let have = 0;
    return (bytes) => {
      for (let at = 0; at < bytes.length;) {
        const n = Math.min(SIZE - have, bytes.length - at);
        buf.set(bytes.subarray(at, at + n), have);
        have += n;
        at += n;
        if (have < SIZE) continue;
        have = 0;
        const pixels = new Uint8ClampedArray(buf.buffer.slice(8));
        ctx.putImageData(new ImageData(pixels, W, H), 0, 0);
        seen(pixels);
      }
    };
  }

  // Frames a second, said about once a second, from the first frame on (before it the shader compiles)
  function rate(say) {
    let n = 0, since = 0;
    return () => {
      const now = performance.now();
      if (!since) return void (since = now);
      n++;
      if (now - since < 1000) return;
      say(Math.round((n * 1000) / (now - since)));
      n = 0;
      since = now;
    };
  }

  // The pointer over the canvas, as shade reads it from stdin: 'm' and two i16, 0 and 0 once it left
  function pointer(canvas, job) {
    const tell = (x, y) => {
      const m = new DataView(new ArrayBuffer(5));
      m.setUint8(0, 109);
      m.setInt16(1, x, true);
      m.setInt16(3, y, true);
      try { job()?.write(new Uint8Array(m.buffer)); } catch { /* it has just ended */ }
    };
    canvas.addEventListener("pointermove", (e) => {
      const r = canvas.getBoundingClientRect();
      tell(Math.max(1, ((e.clientX - r.left) / r.width) * W), ((e.clientY - r.top) / r.height) * H);
    });
    canvas.addEventListener("pointerleave", () => tell(0, 0));
  }

  // Once a second, in `el`: the share of the time spent inside the machine's run loop, and the
  // share in which work this page submitted was not finished (a browser does not tell how loaded
  // the GPU itself is)
  function meters(el, vm) {
    const names = { cpu: "emulated CPU", gpu: "GPU, our work" };
    el.innerHTML = Object.entries(names).map(([n, name]) =>
      `<li><span class="cpu-name">${name}</span><span class="cpu-bar"><span data-bar="${n}"></span></span><span class="cpu-rate" data-rate="${n}">-</span></li>`).join("");
    let ran = 0, busy = 0, open = 0, since = 0, at = performance.now();
    const slice = vm._slice;
    vm._slice = function () {
      const t = performance.now();
      try { return slice.call(this); } finally { ran += performance.now() - t; }
    };
    if (globalThis.GPUQueue) {
      const submit = GPUQueue.prototype.submit;
      GPUQueue.prototype.submit = function (list) {
        submit.call(this, list);
        if (!list.length) return;   // (armless-gpu.js's, to make Firefox look for finished work)
        if (open++ === 0) since = performance.now();
        const done = () => { if (--open === 0) busy += performance.now() - since; };
        this.onSubmittedWorkDone().then(done, done);
      };
    }
    const set = (n, share) => {
      const percent = Math.min(100, Math.round(share * 100)) + "%";
      el.querySelector(`[data-bar="${n}"]`).style.width = percent;
      el.querySelector(`[data-rate="${n}"]`).textContent = percent;
    };
    setInterval(() => {
      const now = performance.now();
      if (open) { busy += now - since; since = now; }
      set("cpu", ran / (now - at));
      set("gpu", busy / (now - at));
      ran = busy = 0;
      at = now;
    }, 1000);
  }

  return { W, H, NO_GPU, gpu, start, frames, rate, pointer, meters, text };
})();
