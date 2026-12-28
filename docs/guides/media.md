# Media

Convert video, sound and pictures with ffmpeg and ImageMagick. [Run any program](programs.md) has the setup: the filesystem, and
the `run()` function the page examples use. You can [try the converter](https://armless.dev/examples/convert-video) in your browser.

```dockerfile
FROM alpine:3.22
RUN apk add --no-cache ffmpeg font-dejavu \
  imagemagick imagemagick-jpeg imagemagick-webp
```

## Convert a video

In a page, with a file the visitor picked:

```js
await run(["sh", "-c", "cat > in"], new Uint8Array(await file.arrayBuffer()));
await run([
  "ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-i", "in",
  "-vf", "scale=426:-2", "-c:v", "libx264", "-preset", "veryfast", "-crf", "28",
  "-movflags", "+faststart", "out.mp4",
]);
video.src = URL.createObjectURL(await run(["cat", "out.mp4"]));
```

ffmpeg finds out what `in` is by itself, so its name doesn't matter.

Natively, with `in.mp4` in the filesystem:

```sh
armless-exec --fs site --cwd /root --plain-std sh -c '
  ffmpeg -nostdin -loglevel error -i in.mp4 -vf scale=426:-2 \
    -c:v libx264 -preset veryfast -crf 28 out.mp4 && cat out.mp4' > out.mp4
```

An MP4 is written to a file first because ffmpeg goes back to its start when it is done. GIF, JPEG and MP3 can go straight
to `pipe:1`.

## More from ffmpeg

Each of these works in `run([...])` and after `armless-exec`:

| to get | arguments after `-i in` |
|---|---|
| a GIF of 5 seconds | `-t 5 -vf fps=10,scale=320:-2 -f gif pipe:1` |
| a picture at 0:01 | `-ss 1 -frames:v 1 -f image2 -c:v mjpeg pipe:1` |
| the sound | `-vn -f mp3 pipe:1` |
| seconds 1 to 3, not encoded again | `-ss 1 -to 3 -c copy cut.mp4` |

To see what is in a file:

```sh
ffprobe -v error -show_entries stream=codec_name,width,height,duration -of json in
```

## How long it takes

A test video of 5 seconds, 640×360, with sound. In Node, with the same `armless.wasm` a page uses, on an Apple M5 Pro:

<!-- chart: ; Less is better. -->

| | time |
|---|---|
| GIF, 320 wide | 1.1 s |
| JPEG of one frame | 0.5 s |
| MP3 | 0.7 s |
| MP4, 426 wide | 11.5 s |

Encoding H.264 is hard work for an emulated CPU. Keep videos short and small, choose a faster `-preset`, or use `-c copy` where you
only cut.

## Pictures with ImageMagick

Resize a picture, put text on it and save it as WebP. In a page:

```js
const webp = await run([
  "magick", "-", "-resize", "800x", "-font", "DejaVu-Sans", "-pointsize", "32",
  "-fill", "white", "-gravity", "south", "-annotate", "+0+20", "hello", "webp:-",
], new Uint8Array(await file.arrayBuffer()));
```

`-` reads the picture from the input, and `webp:-` writes the result to the output, so there are no files to copy. Alpine keeps the
formats in packages of their own: JPEG and WebP are `imagemagick-jpeg` and `imagemagick-webp`.

Natively:

```sh
armless-exec --fs site --cwd /root --plain-std \
  magick photo.jpg -resize 800x webp:- > photo.webp
```
