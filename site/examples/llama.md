---
title: llama.cpp writes a story on your GPU
description: Alpine's own llama.cpp, built for Vulkan, runs a small language model in this tab. It finds a GPU as it would on any computer.
script: llama.js
side: llama
pane: sh and llama.cpp, no kernel
caption: The command is typed into the shell, and is yours to change. Nothing you write leaves this tab.
---

## What is running

`llama-completion` and its Vulkan backend are Alpine's packages, unchanged. `-ngl 99` puts all of the
model's layers on the GPU, which llama.cpp reaches through Vulkan and
[armless's driver](/docs/gpu#programs-that-use-vulkan).

With `--temp 0` it always takes the likeliest next word, so the same opening gives the same story, and
the page can compare yours with the one written natively. Tick "a new story each time" to let it choose
at random.

## The GPU and the emulated CPU

The program still runs on the emulated CPU, which records the commands for every word. Only the arithmetic
moves to the GPU. Tick the last box to have the CPU do both, and compare.

stories15M has 15 million weights, so that it downloads quickly, and is too small to keep a GPU busy. A larger
model gains more: [GPU](/docs/gpu#how-fast-it-is) has the numbers.

The model is Andrej Karpathy's [tinyllamas](https://huggingface.co/karpathy/tinyllamas) (MIT), trained on
TinyStories, in the 4-bit form llama.cpp's own tests use. It writes short stories for children, and
knows nothing else.

## The code

```js
const vm = new Armless({
  wasm: "armless.wasm",
  memory_mb: 2048,
  filesystem: { json: "filesystem.json", baseurl: "blobs/" }, // Alpine, the driver and the model
  network: { allow: () => false }, // the GPU needs the network card; nothing else gets out
  user: { argv: ["sh"], cwd: "/root" },
});
ArmlessGPU.attach(vm);
```

The command, in the guest:

```sh
llama-completion -m /models/stories.gguf -ngl 99 -t 1 -n 48 --temp 0 \
  -no-cnv --no-warmup -p "Once upon a time"
```

`-t 1` matters: llama.cpp's other CPU threads would only wait, and take time from everything else. The page's source is
[site/static/llama.js](https://github.com/filipecabaco/armless/blob/main/site/static/llama.js).
