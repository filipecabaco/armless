---
title: One Vulkan program, natively and in a tab
description: An arm64 Linux program draws a room with Vulkan by following its light. The same file ran on a Mac's Metal, and runs here on your browser's WebGPU.
script: gpu.js
stage: gpu
pane: in this tab
caption: 24 rays a pixel with up to 4 bounces each, 640 by 400. While it keeps running, move the pointer over the picture to move the lamp.
---

## What is running

`shade` is an ordinary Vulkan program. It asks Vulkan for a GPU, has `glslangValidator` compile its
shader, and reads each picture back from a buffer. Nothing in it knows about armless or WebGPU.

Everything else in the machine is Alpine's: the Vulkan loader, the shader compiler and `vulkaninfo`.
Only the driver is armless's.

## Where the work goes

![A Vulkan program, the Vulkan loader and armless's driver run in the guest. The driver's work goes to the page's WebGPU, or to wgpu on a computer](img/gpu.svg)

The driver translates the program's shaders to WGSL, the language WebGPU takes, and sends its
commands out of the machine. In a page, `armless-gpu.js` runs them with WebGPU. On a computer, armless
runs them with wgpu, on Metal, Vulkan, DX12 or GL. The program and the driver are the same files in both.

That is what `vulkaninfo` shows above. The bright lines are the ones that differ: the GPU's name and
what is behind it.

## How far to trust it

The driver runs 117,445 of the Khronos Group's own tests, natively and on Chrome's WebGPU.
[How it is tested](/docs/gpu#how-it-is-tested) has the counts, and what fails.

It covers compute only. There are no images, no graphics pipelines and no windows, so a game needs a
renderer that draws with compute shaders.

## The code

In a page, the machine needs the driver in its filesystem and one more line:

```js
const vm = new Armless({
  wasm: "armless.wasm",
  filesystem: { json: "filesystem.json", baseurl: "blobs/" }, // Alpine, and the driver
  network: { allow: () => false }, // the GPU needs the network card; nothing else gets out
  user: { argv: ["shade", "room.glsl"], cwd: "/root" },
});
ArmlessGPU.attach(vm); // this page's WebGPU, for the driver
```

Natively, the same filesystem and one flag:

```sh
ARMLESS_JIT=native armless-exec --gpu --fs FS /usr/bin/vulkaninfo --summary
```

[GPU](/docs/gpu#programs-that-use-vulkan) shows how to put the driver into a filesystem. The program is
[site/guest/shade](https://github.com/filipecabaco/armless/blob/main/site/guest/shade/src/main.rs), and
its shader [room.glsl](https://github.com/filipecabaco/armless/blob/main/site/guest/shade/shaders/room.glsl).
[Edit it while it draws](/examples/shader).
