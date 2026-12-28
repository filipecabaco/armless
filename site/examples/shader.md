---
title: Edit a Vulkan shader while it draws
description: Change a shader in vi and save it. A real compiler builds it inside the machine, and a Vulkan program draws it on your GPU.
script: shader.js
side: shader
pane: sh and vi, no kernel
caption: Type vi room.glsl, change a number and save with :w. Move the pointer over the picture to move the lamp. Escape, then Tab, leaves the console.
---

## What is running

Two programs share the machine. One is the shell in the console. The other, `shade`, draws
`room.glsl` with Vulkan and watches the file. When you save, it

1. runs Alpine's `glslangValidator`, which compiles the GLSL to SPIR-V, as Vulkan takes it
2. hands that to Vulkan as a new pipeline, where [armless's driver](/docs/gpu#programs-that-use-vulkan) translates it to WGSL
3. draws the next frame with it.

If your shader has a mistake, the compiler's message appears under the picture and the last good one keeps
drawing.

## Things to change

Each of these is a line near the top of `room.glsl`, or in `lamp()`:

- `RAYS`: how many paths of light each pixel follows. More is smoother and slower.
- `BOUNCES`: how far each one goes. With 1, nothing is lit by a wall.
- the lamp's path, `vec3(1.1 * sin(iTime), 1.3, 0.6 * cos(iTime))`.

`plasma.glsl` is a few lines long, and a better start for a shader of your own. The file needs one function,
`void mainImage(out vec4 color, in vec2 pixel)`, and has `iTime`, `iResolution` and `iMouse`.

## The code

The page runs the drawing program beside the shell and puts what it writes on a canvas:

```js
// vm was made with gpu: true
const job = await vm.spawn({
  argv: ["shade", "room.glsl", "640", "400"],
  env: ["PATH=/usr/bin:/bin"],
  cwd: "/root",
});
vm.on("spawn-output", ({ pid }) => {
  if (pid !== job.pid) return;
  const { stdout } = job.poll(); // frames: a header, then RGBA
  draw(stdout);
});
canvas.addEventListener("pointermove", (e) => job.write(pointer(e))); // its stdin
```

The page's source is
[site/static/shader.js](https://github.com/filipecabaco/armless/blob/main/site/static/shader.js), and the
program's [site/guest/shade](https://github.com/filipecabaco/armless/blob/main/site/guest/shade/src/main.rs).
