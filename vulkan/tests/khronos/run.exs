#!/usr/bin/env elixir
# The Khronos group's own Vulkan tests (VK-GL-CTS), as far as they are about what the driver has:
# compute, buffers and memory. The driver runs on this computer, outside a guest, against each host
# named: its answers have to be right on wgpu and on WebGPU alike.
#
#   elixir vulkan/tests/khronos/run.exs --cts VK-GL-CTS --build BUILD \
#     --host wgpu=127.0.0.1:7170 --host dawn=127.0.0.1:7171 [--fraction N] [--jobs 4] [--runner PATH]
#
# It ends with an error if a test fails that known.txt does not list. --fraction 10 runs one test in
# ten. All of them take a few minutes. A run says nothing of Khronos conformance, which is a process
# of its own.
#
# Once:
#   git clone https://github.com/KhronosGroup/VK-GL-CTS && cd VK-GL-CTS
#   git checkout 6343a79c01cdd888ac292a9288dc8daaa1dac210
#   python3 external/fetch_sources.py
#   git -C external/amber/src apply ARMLESS/vulkan/tests/khronos/amber.patch
#   cmake -S . -B BUILD -G Ninja -DCMAKE_BUILD_TYPE=Release && ninja -C BUILD deqp-vk
#   cargo install deqp-runner
# (The patch: a compute test in Amber's language is asked for no picture's format.)
#
# Each time, the hosts, with room for the many connections of tests run side by side:
#   build/release/armless-gpu-server 127.0.0.1:7170 64 &
#   WEBGPU_MODULE=... node tests/js/gpu-server.mjs 7171 &

defmodule Khronos do
  @here __DIR__
  @root Path.expand("../../..", __DIR__)
  @out Path.join(@root, "build/khronos")

  # The test lists that are about compute, buffers and memory
  @lists ~w(api binding-model compute device-group glsl info memory memory-model spirv-assembly
            ssbo synchronization)
  # What in them is by name about pictures, drawing, or shader objects, which the driver has not
  @without ~r/image|texel|sampler|texture|graphics|vert|frag|tess|geom|_attachment|format_prop|\.info\.format|buffer_view|shadow|render|no_access|invariance|shader_object/

  def run(argv) do
    {opts, []} =
      OptionParser.parse!(argv,
        strict: [
          cts: :string,
          build: :string,
          host: :keep,
          fraction: :integer,
          jobs: :integer,
          runner: :string
        ]
      )

    cts = Path.expand(Keyword.fetch!(opts, :cts))

    deqp =
      Path.join(
        Path.expand(Keyword.fetch!(opts, :build)),
        "external/vulkancts/modules/vulkan/deqp-vk"
      )

    File.mkdir_p!(@out)
    driver = driver()
    list = Path.join(@out, "tests.txt")
    tests = tests(cts)
    File.write!(list, Enum.join(tests, "\n"))
    IO.puts("#{length(tests)} tests")

    results =
      opts
      |> Keyword.get_values(:host)
      |> Enum.map(fn host ->
        [name, address] = String.split(host, "=", parts: 2)
        {name, Task.async(fn -> on(name, address, deqp, driver, list, opts) end)}
      end)
      |> Enum.map(fn {name, task} -> {name, Task.await(task, :infinity)} end)

    known = known()
    good = Enum.map(results, fn {name, r} -> report(name, r, known) end)
    if results == [] or not Enum.all?(good), do: System.halt(1)
  end

  # The driver, whose translator may unwind, and a library deqp-vk takes for a loader
  defp driver do
    env = [{"CARGO_PROFILE_RELEASE_PANIC", "unwind"}, {"CARGO_TARGET_DIR", @out}]
    sh!("cargo", ["build", "--release", "-q", "-p", "armless-vulkan"], cd: @root, env: env)

    {built, flag} =
      if match?({_, :darwin}, :os.type()), do: {"dylib", "-dynamiclib"}, else: {"so", "-shared"}

    lib = Path.join(@out, "release/libvulkan_armless.#{built}")
    loader = Path.join(@out, "loader.#{built}")

    sh!(
      "cc",
      [
        flag,
        "-fPIC",
        "-o",
        loader,
        Path.join(@here, "shim.c"),
        lib,
        "-Wl,-rpath,#{Path.dirname(lib)}"
      ],
      []
    )

    loader
  end

  defp tests(cts) do
    for name <- @lists,
        test <-
          File.stream!(Path.join(cts, "external/vulkancts/mustpass/main/vk-default/#{name}.txt")),
        test = String.trim(test),
        test != "" and not (test =~ @without),
        do: test
  end

  defp on(name, address, deqp, driver, list, opts) do
    out = Path.join(@out, name)
    File.rm_rf!(out)

    args =
      ["run", "--deqp", deqp, "--caselist", list, "--output", out, "--timeout", "30"] ++
        ["--fraction", "#{opts[:fraction] || 1}", "-j", "#{opts[:jobs] || 4}", "--"] ++
        ["--deqp-vk-library-path=#{driver}", "--deqp-log-images=disable"] ++
        ["--deqp-log-shader-sources=disable"]

    # Its exit code is about failures, known ones too
    {log, _} =
      System.cmd(runner(opts[:runner]), args,
        env: [{"ARMLESS_GPU", address}],
        stderr_to_stdout: true
      )

    File.write!(Path.join(@out, "#{name}.log"), log)

    for line <- File.stream!(Path.join(out, "results.csv")), into: %{} do
      [test, result | _] = String.split(String.trim(line), ",")
      {test, result}
    end
  end

  defp runner(nil), do: "deqp-runner"
  defp runner(path), do: Path.expand(path)

  # Tests by the hosts they are known to fail on; :all for every one
  defp known do
    for line <- File.stream!(Path.join(@here, "known.txt")),
        line = line |> String.split("#") |> hd() |> String.split(),
        line != [],
        into: %{} do
      case line do
        [test] -> {"dEQP-VK." <> test, :all}
        [test, host] -> {"dEQP-VK." <> test, host}
      end
    end
  end

  defp report(name, results, known) do
    counts = results |> Map.values() |> Enum.frequencies()
    listed? = fn test -> known[test] in [:all, name] end
    failed = for {t, r} <- results, r not in ~w(Pass Skip Warn Flake), do: t
    new = Enum.reject(failed, listed?)
    fixed = for {t, r} <- results, r in ~w(Pass Warn), listed?.(t), do: t
    pass = Map.get(counts, "Pass", 0) + Map.get(counts, "Warn", 0)

    IO.puts("""

    #{name}: #{pass} pass, #{length(failed)} fail, #{Map.get(counts, "Skip", 0)} need what the driver says it has not, \
    #{Map.get(counts, "Flake", 0)} passed at a second try\
    """)

    for t <- Enum.sort(new), do: IO.puts("  fails, not in known.txt: #{t} (#{results[t]})")
    for t <- Enum.sort(fixed), do: IO.puts("  passes, but is in known.txt: #{t}")
    new == []
  end

  defp sh!(command, args, opts) do
    {_, 0} = System.cmd(command, args, [into: IO.stream()] ++ opts)
  end
end

Khronos.run(System.argv())
