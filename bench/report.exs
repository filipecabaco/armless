# What bench/run.exs and bench/sites.exs both print with: tables, changes against a baseline, and
# the names of instructions.
defmodule Report do
  def table(header, rows) do
    widths =
      Enum.reduce([header | rows], List.duplicate(0, length(header)), fn row, w ->
        Enum.zip_with(row, w, &max(String.length(&1), &2))
      end)

    line = fn row ->
      row
      |> Enum.zip(widths)
      |> Enum.with_index()
      |> Enum.map_join("  ", fn {{cell, w}, i} ->
        if i == 0 or i == length(row) - 1, do: String.pad_trailing(cell, w), else: String.pad_leading(cell, w)
      end)
      |> String.trim_trailing()
    end

    IO.puts(line.(header))
    IO.puts(Enum.map_join(widths, "  ", &String.duplicate("-", &1)))
    Enum.each(rows, &IO.puts(line.(&1)))
  end

  # A change smaller than the spread of the runs (or than `least` percent) is noise, and marked as such
  def delta(now, base, spread, least) do
    pct = 100 * (now - base) / max(base, 1)
    mark = if abs(pct) <= max(spread, least), do: " ~", else: if(pct < 0, do: " faster", else: " slower")
    "#{if pct >= 0, do: "+", else: ""}#{Float.round(pct, 1)}%#{mark}"
  end

  # Names for encodings: assembled as .inst by clang and disassembled by the first of `objdumps`
  # that runs; nil if the tools are missing
  def disassemble(insns, objdumps) do
    dir = Path.join(System.tmp_dir!(), "armless-bench-#{System.unique_integer([:positive])}")
    File.mkdir_p!(dir)
    src = Path.join(dir, "i.S")
    obj = Path.join(dir, "i.o")

    try do
      File.write!(src, Enum.map_join(insns, "", &"  .inst #{&1}\n"))

      with {_, 0} <- System.cmd("clang", ["--target=aarch64-none-elf", "-c", src, "-o", obj], stderr_to_stdout: true),
           objdump when objdump != nil <- Enum.find(objdumps, &runs?/1),
           {text, 0} <- System.cmd(objdump, ["-d", "--no-show-raw-insn", obj], stderr_to_stdout: true) do
        lines =
          Regex.scan(~r/^\s+[0-9a-f]+:\s+(.+)$/m, text, capture: :all_but_first)
          |> Enum.map(&(&1 |> hd() |> String.trim()))

        if length(lines) == length(insns), do: lines
      else
        _ -> nil
      end
    after
      File.rm_rf(dir)
    end
  end

  def runs?(cmd) do
    match?({_, 0}, System.cmd(cmd, ["--version"], stderr_to_stdout: true))
  rescue
    _ -> false
  end
end
