---
title: ffmpeg converts your video in the tab
description: Pick a video and Alpine's own ffmpeg, running in this page with no kernel, turns it into a GIF, a smaller MP4, a picture or an MP3. The file is not uploaded.
script: convert.js
side: convert
pane: sh and ffmpeg, no kernel
caption: ffmpeg is the arm64 program from Alpine's package, unchanged. Its files are fetched as it reads them, so the first conversion takes longer.
---

## What is running

`ffmpeg` here is Alpine's build for arm64 Linux, with the libraries it needs: x264, x265, AAC, MP3
and the rest. Nothing was compiled to WebAssembly for this page. armless runs it in
[user mode](/docs/user-mode), where armless answers the program's system calls and there is no Linux
to boot.

When you convert something, the page

1. copies your file into the guest, through the input of a small `cat` program
2. types the `ffmpeg` command into the shell, so you see its progress
3. reads the new file back, through the output of another `cat`, and shows it.

The shell is yours too. Try `ffmpeg -i in` to see what is in your video, or a command of your own.

## How fast it is

It is a real encoder on an emulated CPU, so it is much slower than ffmpeg on your computer. A GIF, a
picture or the sound of a short clip takes a second or two. Encoding MP4 is the slow one: expect it to take longer than
the video itself.

## Do it in your page

[Media](/docs/media) has the code: the filesystem, the few lines that pass files in and out, and more
commands to use.
