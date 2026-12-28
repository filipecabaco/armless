#!/usr/bin/env elixir

# Puts what the site's machines need into site/static/demo (git-ignored):
#
# - armless.js, armless.wasm and armless-smp.wasm from armless's latest release
# - xterm.js, for the console
# - the guest: a Linux kernel and an initramfs with a static busybox and site/guest/*, from a
#   directory where tests/linux/build.sh and build-rootfs.sh put Image and busybox
# - fs/: a filesystem with that busybox, for the user-mode examples (tests/fs's tools)
# - py/ and ffmpeg/: Alpine's python3 and ffmpeg, with what they need, for theirs
# - vulkan/ and llama/: Alpine's Vulkan loader with a drawing program (site/guest/shade), given
#   SHADE, and with llama.cpp and a small model, for the GPU's. armless puts its Vulkan driver in as
#   it starts. SHADE is site/guest/shade built for musl: `sh vulkan/guest/build.sh DIR musl shade`
#   puts it into DIR/usr/bin
# - native.bin.zst, given ARMLESS_RUN: the guest booted and saved by a native armless-run at its
#   shell prompt, for the examples that restore it. Build armless-run from the release's tag, so
#   the snapshot is the format the release's wasm reads.
#
#   elixir site/demo.exs KERNEL_DIR [ARMLESS_RUN]
#
# Without the release files or the kernel the build goes on: the pages say the machine is not
# part of it. Without ARMLESS_RUN the examples that restore the native snapshot say so.

Mix.install([{:req, "~> 0.5"}])
Logger.configure(level: :info)

defmodule Demo do
  @release "https://api.github.com/repos/filipecabaco/armless/releases/latest"
  @armless ~w(armless.js armless.wasm armless-smp.wasm armless-gpu.js armless-vulkan-musl.so.zst)
  @xterm "https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0"
  @fit "https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0"
  # armless's limit; the page gives the machine as many of these as the device can spare (cpus.js)
  @max_cpus 8
  @memory_mb 256
  @cmdline "console=hvc0 quiet rdinit=/init"
  @alpine "https://dl-cdn.alpinelinux.org/alpine"
  @python ~w(python3 python3-pycache-pyc0)
  @ffmpeg ~w(ffmpeg)
  # (Alpine 3.25: the first with llama.cpp's programs built for its Vulkan backend)
  @vulkan ~w(vulkan-loader vulkan-tools glslang)
  @llama ~w(vulkan-loader llama-completion libggml-vulkan libggml-cpu)
  # Andrej Karpathy's stories15M (MIT, huggingface.co/karpathy/tinyllamas), as llama.cpp's own
  # tests have it: 4 bits a weight
  @model "https://huggingface.co/ggml-org/models-moved/resolve/499bc8821c6b12b4e53c5bffcb21ec206f212d81/tinyllamas/stories15M-q4_0.gguf"
  @model_sha256 "66967fbece6dbe97886593fdbb73589584927e29119ec31f08090732d1861739"
  # Applets the user-mode examples call by name: each a link to busybox, as `busybox --install`
  # would make (the build can't run an arm64 busybox to ask it for its list)
  @applets ~w(sh ash cat date echo env free grep head hostname id kill ls mkdir od ps rm
              sleep tail top touch uname uptime wc wget)

  def run([kernel_dir | rest]) when length(rest) <= 1 do
    root = Path.expand("..", __DIR__)
    out = Path.join([__DIR__, "static", "demo"])
    File.rm_rf!(out)
    File.mkdir_p!(out)

    # armless itself: as built from this checkout (ARMLESS_BUILD: a directory with armless.js,
    # armless.wasm and armless-smp.wasm, as build-wasm.sh makes them, armless-gpu.js, and the
    # Vulkan driver for Alpine that vulkan/guest/package.sh makes), or as released
    version =
      case System.get_env("ARMLESS_BUILD") do
        dir when is_binary(dir) and dir != "" ->
          for name <- @armless do
            save(out, name, File.read!(Path.join(dir, name)))
          end

          System.get_env("ARMLESS_VERSION", "this checkout")

        _ ->
          release = get!(@release).body
          assets = Map.new(release["assets"], &{&1["name"], &1["browser_download_url"]})

          for name <- @armless do
            url = Map.get(assets, name) || raise "#{release["tag_name"]} has no #{name}"
            save(out, name, get!(url, decode_body: false).body)
          end

          release["tag_name"]
      end

    for {url, name} <- [
          {@xterm <> "/lib/xterm.js", "xterm.js"},
          {@xterm <> "/css/xterm.css", "xterm.css"},
          {@fit <> "/lib/addon-fit.js", "addon-fit.js"}
        ] do
      save(out, name, get!(url, decode_body: false).body)
    end

    # The guest: the kernel, gzipped (armless boots Image, gzip, zstd or EFI zboot) ...
    image = File.read!(Path.join(kernel_dir, "Image"))
    save(out, "Image.gz", :zlib.gzip(image))

    # ... and an initramfs: busybox, the init script and the trench run
    guest = Path.join(__DIR__, "guest")

    {_, 0} =
      System.cmd(
        "python3",
        [
          Path.join([root, "tests", "linux", "mkcpio.py"]),
          Path.join(out, "initrd.cpio"),
          "init=" <> Path.join(guest, "init"),
          "bin/busybox=" <> Path.join(kernel_dir, "busybox"),
          "bin/trench=" <> Path.join(guest, "trench"),
          "usr/share/trench.awk=" <> Path.join(guest, "trench.awk"),
          "proc/", "mnt/", "sys/", "tmp/", "root/"
        ]
      )

    IO.puts("demo: initrd.cpio #{File.stat!(Path.join(out, "initrd.cpio")).size} bytes")

    filesystem(root, out, Path.join(kernel_dir, "busybox"))
    busybox = Path.join(kernel_dir, "busybox")
    python? = alpine_filesystem(root, out, busybox, "py", "v3.22", @python, ~w(sh cat echo ls))
    ffmpeg? = alpine_filesystem(root, out, busybox, "ffmpeg", "v3.22", @ffmpeg, @applets)

    vulkan? =
      case System.get_env("SHADE") do
        shade when is_binary(shade) and shade != "" ->
          alpine_filesystem(root, out, busybox, "vulkan", "v3.25", @vulkan, @applets ++ ~w(vi sed), fn tree ->
            File.cp!(shade, Path.join([tree, "usr", "bin", "shade"]))
            File.chmod!(Path.join([tree, "usr", "bin", "shade"]), 0o755)
            File.cp_r!(Path.join([guest, "shade", "shaders"]), Path.join(tree, "root"))
          end)

        _ ->
          false
      end

    llama? =
      alpine_filesystem(root, out, busybox, "llama", "v3.25", @llama, @applets, fn tree ->
        File.mkdir_p!(Path.join(tree, "models"))
        File.write!(Path.join([tree, "models", "stories.gguf"]), model())
      end)

    native? =
      case rest do
        [armless_run] -> native_snapshot(out, Path.expand(armless_run), image)
        [] -> false
      end

    File.write!(
      Path.join(out, "config.json"),
      JSON.encode!(%{
        armless: version,
        linux: linux_version(image),
        max_cpus: @max_cpus,
        memory_mb: @memory_mb,
        cmdline: @cmdline,
        native: native?,
        python: python?,
        ffmpeg: ffmpeg?,
        vulkan: vulkan?,
        llama: llama?
      })
    )

    IO.puts("demo: ready, #{version}, up to #{@max_cpus} CPUs#{if native?, do: ", a native snapshot", else: ""}")
  end

  def run(_), do: raise("usage: elixir site/demo.exs KERNEL_DIR [ARMLESS_RUN]")

  # The user-mode examples' filesystem: busybox and the few files a shell and wget look for, as
  # fs/filesystem.json and its blobs in fs/blobs (tests/fs's fs2json.py and copy-to-sha256.py)
  defp filesystem(root, out, busybox) do
    tree = Path.join(System.tmp_dir!(), "armless-site-fs-#{System.unique_integer([:positive])}")
    File.rm_rf!(tree)

    try do
      busybox_tree(tree, busybox, ~w(bin etc root tmp), @applets)
      File.write!(Path.join([tree, "etc", "hosts"]), "127.0.0.1 localhost\n")
      # Any address: armless answers the program's DNS queries itself
      File.write!(Path.join([tree, "etc", "resolv.conf"]), "nameserver 10.0.2.3\n")
      IO.puts("demo: fs/ #{pack(root, tree, Path.join(out, "fs"))} blobs")
    after
      File.rm_rf!(tree)
    end
  end

  # `dirs` in `tree`, busybox with a link to it for each applet, and root's account
  defp busybox_tree(tree, busybox, dirs, applets) do
    for dir <- dirs, do: File.mkdir_p!(Path.join(tree, dir))
    File.cp!(busybox, Path.join([tree, "bin", "busybox"]))
    File.chmod!(Path.join([tree, "bin", "busybox"]), 0o755)
    for applet <- applets do
      link = Path.join([tree, "bin", applet])
      # Alpine's busybox package, which ffmpeg's needs bring, has a /bin/sh of its own
      File.rm(link)
      File.ln_s!("busybox", link)
    end
    File.write!(Path.join([tree, "etc", "passwd"]), "root:x:0:0:root:/root:/bin/sh\n")
    File.write!(Path.join([tree, "etc", "group"]), "root:x:0:\n")
  end

  # `tree` as fs/filesystem.json and its blobs in fs/blobs; how many those are
  defp pack(root, tree, fs) do
    blobs = Path.join(fs, "blobs")
    File.mkdir_p!(blobs)
    tools = Path.join([root, "tests", "fs"])
    {_, 0} = System.cmd("python3", [Path.join(tools, "fs2json.py"), "--zstd", "--out", Path.join(fs, "filesystem.json"), tree], stderr_to_stdout: true)
    {_, 0} = System.cmd("python3", [Path.join(tools, "copy-to-sha256.py"), "--zstd", tree, blobs], stderr_to_stdout: true)
    length(File.ls!(blobs))
  end

  # The guest booted natively, on one CPU, and saved at its shell prompt once it has written
  # where and when that happened to /root/origin. The pages restore it as it was saved: one CPU,
  # the same memory, a console and no network.
  defp native_snapshot(out, armless_run, image) do
    dir = Path.join(System.tmp_dir!(), "armless-site-native-#{System.unique_integer([:positive])}")
    File.mkdir_p!(dir)

    try do
      kernel = Path.join(dir, "Image")
      File.write!(kernel, image)
      raw = Path.join(dir, "native.bin")
      host = :erlang.system_info(:system_architecture) |> to_string()
      at = DateTime.utc_now() |> Calendar.strftime("%Y-%m-%d %H:%M UTC")
      # SA''VED: the shell echoes the line as typed, so only the command's output says SAVED
      input = "echo 'Booted and saved by a native armless-run on #{host}, #{at}.' > /root/origin; echo SA''VED\n"

      {log, status} =
        System.cmd(
          armless_run,
          ["--kernel", kernel, "--initrd", Path.join(out, "initrd.cpio"), "--append", @cmdline,
           "-m", "#{@memory_mb}", "--smp", "1", "--console-after", "# ", "--console-input", input,
           "--save", raw, "--save-after", "SAVED", "--timeout", "300"],
          stderr_to_stdout: true
        )

      if status != 0, do: raise("armless-run exited #{status}: #{String.slice(log, -800, 800)}")
      {_, 0} = System.cmd("zstd", ["-q", "-19", "-o", Path.join(out, "native.bin.zst"), raw])
      IO.puts("demo: native.bin.zst #{File.stat!(Path.join(out, "native.bin.zst")).size} bytes (#{host})")
      true
    rescue
      e ->
        IO.warn("demo: no native snapshot (#{Exception.message(e)}); its examples will say so")
        false
    after
      File.rm_rf!(dir)
    end
  end

  defp linux_version(image) do
    case Regex.run(~r/Linux version (\d+\.\d+(?:\.\d+)?)/, image) do
      [_, v] -> v
      nil -> nil
    end
  end

  # The race's filesystem (examples/no-kernel): Alpine's python3 with what it needs, as its
  # packages have them, and busybox's sh for a subprocess, as py/filesystem.json and its blobs.
  # The same files for both machines: the one with no kernel runs /usr/bin/python3 from it, and
  # the one that boots Linux mounts it over 9p and runs the same file (site/guest/init).
  # The video converter's (examples/convert-video) is Alpine's ffmpeg the same way.
  # `release` is Alpine's, and `more` adds to the tree what is not a package's.
  defp alpine_filesystem(root, out, busybox, name, release, wanted, applets, more \\ fn _ -> :ok end) do
    tree = Path.join(System.tmp_dir!(), "armless-site-#{name}-#{System.unique_integer([:positive])}")
    File.rm_rf!(tree)

    try do
      # Both repositories' indexes, main's first: what both provide comes from there
      index =
        for repo <- ~w(main community),
            package <- Alpine.index(get!("#{@alpine}/#{release}/#{repo}/aarch64/APKINDEX.tar.gz", decode_body: false).body),
            do: Map.put(package, :repo, repo)

      repos = Map.new(index, &{&1["P"], &1.repo})
      packages = Alpine.resolve(index, wanted)

      for {package, version} <- packages do
        Alpine.extract(get!("#{@alpine}/#{release}/#{repos[package]}/aarch64/#{package}-#{version}.apk", decode_body: false).body, tree)
      end

      busybox_tree(tree, busybox, ~w(bin etc root tmp proc dev sys), applets)
      more.(tree)
      blobs = pack(root, tree, Path.join(out, name))
      names = Enum.map_join(packages, " ", fn {n, v} -> "#{n}-#{v}" end)
      IO.puts("demo: #{name}/ #{blobs} blobs (#{names})")
      true
    rescue
      e ->
        IO.warn("demo: no #{name} filesystem (#{Exception.message(e)}); its example says so")
        File.rm_rf!(Path.join(out, name))
        false
    after
      File.rm_rf!(tree)
    end
  end

  defp model do
    body = get!(@model, decode_body: false).body
    sum = Base.encode16(:crypto.hash(:sha256, body), case: :lower)
    if sum != @model_sha256, do: raise("the model's checksum is #{sum}")
    body
  end

  defp save(out, name, body) do
    File.write!(Path.join(out, name), body)
    IO.puts("demo: #{name} #{byte_size(body)} bytes")
  end

  defp get!(url, opts \\ []) do
    # api.github.com refuses a runner's anonymous requests once its address has used its quota
    auth =
      case {URI.parse(url).host, System.get_env("GITHUB_TOKEN")} do
        {"api.github.com", token} when is_binary(token) and token != "" ->
          [auth: {:bearer, token}]

        _ ->
          []
      end

    resp = Req.get!(url, [retry: :transient, max_retries: 2] ++ auth ++ opts)
    if resp.status != 200, do: raise("#{url}: HTTP #{resp.status}")
    resp
  end
end

defmodule Alpine do
  @moduledoc false
  # Alpine's packages, as apk installs them, without apk: the index's records, the packages a
  # set needs (what each depends on, by name or by what another provides), and a package's files.

  # APKINDEX.tar.gz's APKINDEX: one record a package, a blank line between, `K:value` lines
  # (Like an .apk, two gzip streams: its signature, then the index)
  def index(tar_gz) do
    file = Path.join(System.tmp_dir!(), "armless-#{System.unique_integer([:positive])}.tar.gz")
    File.write!(file, tar_gz)

    {text, 0} =
      try do
        System.cmd("tar", ["-xzOf", file, "APKINDEX"])
      after
        File.rm!(file)
      end

    text
    |> String.split("\n\n", trim: true)
    |> Enum.map(fn record ->
      record
      |> String.split("\n", trim: true)
      |> Enum.reduce(%{}, fn line, acc ->
        case String.split(line, ":", parts: 2) do
          [k, v] -> Map.put(acc, k, v)
          _ -> acc
        end
      end)
    end)
  end

  # The packages `wanted` needs, theirs included: [{name, version}], each once
  def resolve(index, wanted) do
    by_name = Map.new(index, &{&1["P"], &1})

    provides =
      for pkg <- index, token <- String.split(pkg["p"] || ""), reduce: %{} do
        acc -> Map.put_new(acc, bare(token), pkg["P"])
      end

    walk(wanted, MapSet.new(), [], by_name, provides)
    |> Enum.reverse()
    |> Enum.map(&{&1, by_name[&1]["V"]})
  end

  defp walk([], _seen, acc, _by_name, _provides), do: acc

  defp walk([want | rest], seen, acc, by_name, provides) do
    name = if Map.has_key?(by_name, want), do: want, else: provides[want]

    cond do
      String.starts_with?(want, "!") -> walk(rest, seen, acc, by_name, provides)
      name == nil -> raise "no Alpine package is or provides #{want}"
      MapSet.member?(seen, name) -> walk(rest, seen, acc, by_name, provides)
      true ->
        deps = (by_name[name]["D"] || "") |> String.split() |> Enum.map(&bare/1)
        walk(deps ++ rest, MapSet.put(seen, name), [name | acc], by_name, provides)
    end
  end

  # A dependency's name, without its version constraint: so:libz.so.1=1.3.1-r0 -> so:libz.so.1
  defp bare(token), do: token |> String.split(~r/[<>=~]/, parts: 2) |> hd()

  # An .apk: gzip streams one after another (signature, control, data), each a piece of one tar
  # with no end in between, which tar reads as one. Its files under `dir`, but apk's own
  # (.PKGINFO, .SIGN.*, ...)
  def extract(apk, dir) do
    File.mkdir_p!(dir)
    file = Path.join(System.tmp_dir!(), "armless-#{System.unique_integer([:positive])}.apk")
    File.write!(file, apk)

    try do
      {_, 0} = System.cmd("tar", ["-xzf", file, "-C", dir], stderr_to_stdout: true)
    after
      File.rm!(file)
    end

    for dot <- File.ls!(dir), String.starts_with?(dot, "."), do: File.rm_rf!(Path.join(dir, dot))
    :ok
  end
end

try do
  Demo.run(System.argv())
rescue
  e ->
    IO.warn("demo: not built (#{Exception.message(e)}); the landing page will say the machine is unavailable")
    File.rm_rf!(Path.join([__DIR__, "static", "demo"]))
    System.halt(0)
end
