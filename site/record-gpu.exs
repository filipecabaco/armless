#!/usr/bin/env elixir

# Runs what the GPU examples run, natively, and keeps what came out for their pages to show beside
# this tab's:
#
#   gpu-native.png    the 60th frame of the room (site/guest/shade), every pixel as it was
#   gpu-native.json   the computer, what vulkaninfo said, and llama.cpp's story with its speed
#
#   elixir site/record-gpu.exs ARMLESS_EXEC "Apple M5 Pro"
#
# ARMLESS_EXEC is built with `--features gpu` and has the driver (docs/gpu.md, Natively), and site/static/demo holds vulkan/ and llama/
# (site/demo.exs). Record again when the program, a shader, the model or Alpine's packages change.

defmodule RecordGpu do
  @width 640
  @height 400
  @frames 60
  @frame_bytes 8 + @width * @height * 4
  @static Path.join(__DIR__, "static")
  @story ~w(llama-completion -m /models/stories.gguf -ngl 99 -t 1 -n 48 -no-cnv --no-warmup --temp 0 --no-display-prompt -p)

  def run([armless, computer]) do
    armless = Path.expand(armless)
    {frames, said} = exec(armless, "vulkan", ["shade", "room.glsl" | Enum.map([@width, @height, @frames], &to_string/1)])
    if byte_size(frames) != @frames * @frame_bytes, do: raise("not #{@frames} frames: #{said}")
    <<"FRM4", @width::little-16, @height::little-16, last::binary>> = binary_part(frames, (@frames - 1) * @frame_bytes, @frame_bytes)
    File.write!(Path.join(@static, "gpu-native.png"), png(last))

    {info, _} = exec(armless, "vulkan", ~w(vulkaninfo --summary))
    [_, info] = String.split(info, "GPU0:\n", parts: 2)
    {story, said} = exec(armless, "llama", @story ++ ["Once upon a time"])
    [_, speed] = Regex.run(~r/(?<!prompt )eval time =.*?([\d.]+) tokens per second/, said)

    json = %{
      computer: computer,
      vulkaninfo: info |> String.split("\n", trim: true) |> Enum.map(&String.trim/1),
      story: String.trim_trailing(story),
      tokens_per_second: String.to_float(speed)
    }

    File.write!(Path.join(@static, "gpu-native.json"), JSON.encode!(json) <> "\n")
    IO.puts("#{story}\n#{speed} tokens a second. #{said |> String.split("\n") |> Enum.find(&(&1 =~ "a second"))}")
  end

  def run(_), do: raise("usage: elixir site/record-gpu.exs ARMLESS_EXEC COMPUTER")

  # stdout and stderr of a program in one of the demo's filesystems. (armless-exec prints both to
  # its stdout, so the guest's shell keeps them apart)
  @mark "\n-- stderr --\n"
  defp exec(armless, fs, argv) do
    options = ["--gpu", "--plain-std", "--timeout", "60", "--cwd", "/root", "--env", "HOME=/root", "--env", "PATH=/usr/bin:/bin"]
    script = ~s("$@" 2>/tmp/said; e=$?; echo; echo "-- stderr --"; cat /tmp/said; exit $e)

    {out, status} =
      System.cmd(armless, options ++ ["--fs", Path.join([@static, "demo", fs]), "sh", "-c", script, "sh"] ++ argv, env: [{"ARMLESS_JIT", "native"}])

    {at, size} = :binary.matches(out, @mark) |> List.last()
    said = binary_part(out, at + size, byte_size(out) - at - size)
    if status != 0, do: raise("#{hd(argv)} ended with #{status}: #{said}")
    {binary_part(out, 0, at), said}
  end

  defp png(rgba) do
    rows = for y <- 0..(@height - 1), into: <<>>, do: <<0, binary_part(rgba, y * @width * 4, @width * 4)::binary>>
    chunk = fn type, data -> <<byte_size(data)::32, type::binary, data::binary, :erlang.crc32(type <> data)::32>> end

    <<137, "PNG\r\n", 26, "\n">> <>
      chunk.("IHDR", <<@width::32, @height::32, 8, 6, 0, 0, 0>>) <> chunk.("IDAT", :zlib.compress(rows)) <> chunk.("IEND", "")
  end
end

RecordGpu.run(System.argv())
