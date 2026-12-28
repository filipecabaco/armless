#!/usr/bin/env elixir

# Gathers the armless site into site/_out, for site/server.exs to serve.
#
#   elixir site/build.exs
#
# No HTML is written here: site/server.exs renders each route from a template under
# site/templates. What this makes is what those routes need and the server shouldn't redo on
# each request:
#
#   _out/site.etf   the content: the docs pages, each a file under docs/ (the overview is the top
#                   of Readme.md; see @pages), rendered from markdown, their code highlighted and
#                   their links made site paths; the examples, from site/examples/<slug>.md (see
#                   @examples); the landing page's snippet; the version; whether the machines are
#                   in the build
#   _out/static/    site/static as it is (scripts, styles, fonts, and demo/: the machines)

# lumis highlights the code, with a parser for each language the docs use. A block in another
# language is plain text.
Mix.install(
  # (mdex_core 0.3.0 does not compile with mdex_native 0.5.0, which allows it)
  [{:mdex, "~> 0.16.0"}, {:mdex_core, "~> 0.2.2"}, {:mdex_native, "~> 0.5.0"}] ++
    for(lang <- ~w(bash cpp html javascript json rust toml wgsl)a, do: {:"lumis_wasm_#{lang}", "~> 0.26"}),
  config: [mdex_native: [syntax_highlighter: :lumis]]
)

defmodule Site.Build do
  @repo "https://github.com/filipecabaco/armless"

  # {slug, nav title, group, source, description}
  # A source is a file under docs/, or for the overview [:intro | "Heading"]: what Readme.md
  # says before its first `##`, and its sections.
  @pages [
    {"index", "Overview", "Start", [:intro, "What it has"],
     "What armless is, and what the machine has: CPU, devices, filesystem, network, snapshots."},
    {"getting-started", "Getting started", "Start", "docs/getting-started.md",
     "Get armless into a page or a native program, make a filesystem for it, and build it."},
    {"usage", "Using armless", "Start", "docs/usage.md",
     "Examples of armless in a page, on the command line and from Rust: boot Linux, run a program, save and resume, network, GPU."},
    {"programs", "Run any program", "Guides", "docs/guides/programs.md",
     "From a package to a web page and your terminal: make the filesystem, run the program, pass files in and out."},
    {"media", "Media", "Guides", "docs/guides/media.md",
     "Convert video, sound and pictures in a page or natively, with ffmpeg and ImageMagick."},
    {"data", "Data", "Guides", "docs/guides/data.md",
     "Query CSV files with SQLite and pandas, start pandas from a snapshot, and run Postgres."},
    {"documents", "Documents", "Guides", "docs/guides/documents.md",
     "Convert documents with pandoc, read text from pictures with Tesseract, and work with PDFs in Ghostscript."},
    {"browser-api", "Browser API", "Use", "docs/browser-api.md",
     "Options, events and calls of the armless.js Armless class."},
    {"native-api", "Native API", "Use", "docs/native-api.md",
     "The armless-run and armless-exec commands, and the armless crates from Rust."},
    {"speed", "Speed", "Use", "docs/speed.md",
     "How fast armless is natively and in a browser, and what makes a machine faster."},
    {"gpu", "GPU", "Use", "docs/gpu.md",
     "Vulkan programs on the real GPU: the visitor's in a page, the computer's natively. The driver, how it is tested, and llama.cpp on it."},
    {"how-it-works", "How it works", "Internals", "docs/how-it-works.md",
     "How armless runs arm64 programs: the interpreter, the JIT, memory, devices and snapshots."},
    {"user-mode", "User mode", "Internals", "docs/user-mode.md",
     "Running a Linux program with no kernel: what it gets, how it works and what is missing."},
    {"design", "Design notes", "Internals", "docs/armless.md",
     "The address map, the host interface, the 9p filesystem, the web relay, threads and the snapshot format."},
    {"map", "Where things are", "Internals", "docs/map.md",
     "Which file to open to change something, and which tests cover it."},
    {"hypervisor", "Hardware virtualization", "Internals", "docs/hypervisor.md",
     "Running guests on the computer's own CPU with Hypervisor.framework or KVM."},
    {"profiling", "Measuring", "Internals", "docs/profiling.md",
     "Where the time goes: armless-run --stats, the benchmark guest, real programs, and what did not pay."},
    {"testing", "Testing and releases", "Project", "docs/testing.md",
     "The test suites, test filesystems, and how a release is published."}
  ]

  # The examples, in the order they are listed: site/examples/<slug>.md, each a page with a
  # machine on it. Its front matter has the title, the description (the page's claim, and its
  # share card's text), the script under site/static that drives the machine, the console pane's
  # name and the caption under the machine, and optionally `side`, the pane beside the console
  # (site/templates/side/<side>.html.eex, metrics by default), or `stage`, a machine drawn some
  # other way (site/templates/stage/<stage>.html.eex); its body is what the page says below the
  # machine.
  @examples ~w(trench-run gpu shader llama convert-video native-snapshot fresh-randomness time-asleep no-kernel egress)

  def run do
    out = Path.join(__DIR__, "_out")
    File.rm_rf!(out)
    File.mkdir_p!(out)
    File.cp_r!(Path.join(__DIR__, "static"), Path.join(out, "static"))

    content = content()
    File.write!(Path.join(out, "site.etf"), :erlang.term_to_binary(content, compressed: 6))

    IO.puts("site: #{length(content.pages)} doc pages, #{length(content.examples)} examples into #{Path.relative_to_cwd(out)}")
  end

  # Everything the server's routes render, as one term (site/server.exs reads it as it starts)
  @doc false
  def content do
    # ARMLESS_SRC points at another checkout of the repository to take the docs from
    root = System.get_env("ARMLESS_SRC") || Path.expand("..", __DIR__)
    readme = parse_readme(File.read!(Path.join(root, "Readme.md")))

    pages =
      for {slug, title, group, source, desc} <- @pages do
        {md, file} = source(root, readme, source)
        {html, toc} = md |> render() |> diagrams(Path.join(root, Path.dirname(file))) |> add_ids()
        %{slug: slug, title: title, group: group, desc: desc, html: html, toc: toc, dir: dot(Path.dirname(file)), edit: file}
      end

    files = Map.new(pages, &{&1.edit, &1.slug})
    pages = Enum.map(pages, &%{&1 | html: rewrite_links(&1, files, root)})

    %{
      version: version(Path.join(root, "Cargo.toml")),
      build: build_id(Path.join(__DIR__, "static")),
      demo?: File.exists?(Path.join([__DIR__, "static", "demo", "config.json"])),
      embed: embed(readme),
      landing: landing(pages, root),
      pages: pages,
      examples: Enum.map(@examples, &example(Path.join([__DIR__, "examples", &1 <> ".md"])))
    }
  end

  # What this build serves, as a short hash of every file under static/ (demo/ included): the
  # pages ask for their scripts with ?v= it, and machine.js for its files, so a deploy changes
  # each URL and no cache (Cloudflare keeps scripts hours) serves the one before
  defp build_id(dir) do
    Path.wildcard(Path.join(dir, "**/*"), match_dot: false)
    |> Enum.filter(&File.regular?/1)
    |> Enum.sort()
    |> Enum.reduce(:crypto.hash_init(:sha256), fn f, h ->
      h |> :crypto.hash_update(Path.relative_to(f, dir)) |> :crypto.hash_update(File.read!(f))
    end)
    |> :crypto.hash_final()
    |> Base.encode16(case: :lower)
    |> binary_part(0, 12)
  end

  # ---- examples ------------------------------------------------------------


  @example_keys ~w(title description script pane caption)

  @doc false
  def example(path) do
    {meta, body} = front_matter(File.read!(path))
    slug = Path.basename(path, ".md")

    for key <- @example_keys, not Map.has_key?(meta, key) do
      raise "#{Path.relative_to_cwd(path)}: no #{key} in its front matter"
    end

    {html, _toc} = body |> render() |> diagrams(Path.expand("../docs", __DIR__)) |> add_ids()

    %{
      slug: slug,
      title: meta["title"],
      description: meta["description"],
      script: meta["script"],
      # trench.js drives the machine marked data-machine="trench"
      machine: Path.basename(meta["script"], ".js"),
      pane: meta["pane"],
      caption: meta["caption"],
      side: Map.get(meta, "side", "metrics"),
      stage: meta["stage"],
      html: html
    }
  end

  # `key: value` lines between two `---` lines, then the page's markdown
  @doc false
  def front_matter(text) do
    case Regex.run(~r/\A---\n(.*?)\n---\n(.*)\z/s, text) do
      [_, head, body] ->
        meta =
          for line <- String.split(head, "\n"), String.trim(line) != "", into: %{} do
            case String.split(line, ":", parts: 2) do
              [k, v] -> {String.trim(k), String.trim(v)}
              _ -> raise "front matter line without a key: #{inspect(line)}"
            end
          end

        {meta, String.trim(body)}

      nil ->
        raise "no front matter (--- lines) at the top"
    end
  end

  # The browser snippet of the Quick start, as the README has it
  @doc false
  def embed(readme) do
    [_, code] = Regex.run(~r/```html\n(.*?)```/s, Map.fetch!(readme, "Quick start"))
    # the code alone: the page puts it in a <pre> of its own
    [_, inner] = Regex.run(~r/<code[^>]*>(.*)<\/code>/s, render("```html\n" <> code <> "```"))
    String.trim_trailing(inner)
  end

  # The landing page's pictures: the chart docs/speed.md marks `chart landing`, and the machine
  defp landing(pages, root) do
    speed = Enum.find(pages, &(&1.slug == "speed")).html
    [chart] = Regex.run(~r/<figure class="bars" id="chart-landing">.*?<\/figure>/s, speed)
    %{chart: chart, diagram: diagram(Path.join(root, "docs/img/machine.svg"), "The guest runs on armless, and armless sends events to the host, a web page or a native program, which answers them.")}
  end

  defp version(cargo) do
    case Regex.run(~r/^version\s*=\s*"([^"]+)"/m, File.read!(cargo)) do
      [_, v] -> v
      _ -> raise "no version in Cargo.toml"
    end
  end

  # ---- sources -------------------------------------------------------------

  @doc false
  def parse_readme(text) do
    {done, {name, buf}, _} =
      text
      |> String.split("\n")
      |> Enum.reduce({[], {:intro, []}, false}, fn line, {acc, {name, buf}, fence} ->
        toggled = if String.starts_with?(line, "```"), do: not fence, else: fence

        if not fence and String.starts_with?(line, "## ") do
          heading = line |> String.trim_leading("## ") |> String.trim()
          {[{name, buf} | acc], {heading, []}, toggled}
        else
          {acc, {name, [line | buf]}, toggled}
        end
      end)

    [{name, buf} | done]
    |> Map.new(fn {n, b} -> {n, b |> Enum.reverse() |> Enum.join("\n") |> String.trim()} end)
    |> Map.update!(:intro, fn intro -> intro |> String.replace(~r/\A# armless\s*/, "") end)
  end

  defp source(root, _readme, path) when is_binary(path) do
    {File.read!(Path.join(root, path)) |> String.replace(~r/\A# .*\n/, "") |> String.trim(), path}
  end

  defp source(_root, readme, parts) do
    md =
      Enum.map_join(parts, "\n\n", fn
        :intro -> Map.fetch!(readme, :intro)
        name -> "## #{name}\n\n" <> Map.fetch!(readme, name)
      end)

    {md, "Readme.md"}
  end

  defp dot("."), do: ""
  defp dot(d), do: d

  # ---- markdown ------------------------------------------------------------

  @doc false
  def render(md) do
    md
    # ```rust,no_run and rust,ignore are for the doc tests (user/src/lib.rs)
    |> String.replace(~r/^```rust,\S+$/m, "```rust")
    # markdown drops comments, so a chart's becomes a paragraph until the table after it is drawn
    |> String.replace(~r/^<!-- chart(.*?) -->$/m, "CHART\\1")
    |> MDEx.to_html!(
      extension: [table: true, strikethrough: true],
      syntax_highlight: [formatter: {:html_linked, []}]
    )
    # the <pre> is what scrolls, so it is what takes the focus
    |> String.replace(~s( translate="no" tabindex="0"), "")
    |> String.replace("<table>", ~s(<div class="table-wrap" tabindex="0" role="region" aria-label="Table, scrolls sideways"><table>))
    |> String.replace("</table>", "</table></div>")
    |> String.replace("<pre", ~s(<pre tabindex="0"))
    # Short inline code (a flag, an option) never breaks in the middle
    |> then(&Regex.replace(~r/<code>([^<]{1,32})<\/code>/, &1, "<code class=\"nw\">\\1</code>"))
    # Each option row of an API table can be linked to: #predecode_mb
    |> then(&Regex.replace(~r/<tr>\s*<td><code(?: class="nw")?>([a-z][a-z0-9_]*)<\/code>/, &1, fn whole, name ->
      String.replace(whole, "<tr>", ~s(<tr id="#{name}">), global: false)
    end))
    |> charts()
  end

  # ---- charts and diagrams -------------------------------------------------

  # `<!-- chart: unit; caption -->` before a table draws it as bars, with the table folded under
  # them (GitHub shows the table alone). Each row is a group with a scale of its own, one bar for
  # each column of numbers; a table with one such column is one group, a bar for each row. The
  # unit is for cells that have none. `chart landing:` names the one the landing page shows.
  @doc false
  def charts(html) do
    Regex.replace(~r/<p>CHART ?(\w*): ?([^;<]*); ([^<]*)<\/p>\s*(<div class="table-wrap".*?<\/table><\/div>)/s, html, fn _, name, unit, caption, table ->
      id = if name == "", do: "", else: ~s( id="chart-#{name}")

      """
      <figure class="bars"#{id}>
      #{Enum.map_join(groups(table), "\n", &group(&1, unit))}
      <figcaption>#{caption}#{if length(groups(table)) > 1, do: " Each group has its own scale."}</figcaption>
      <details><summary>As a table</summary>#{table}</details>
      </figure>\
      """
    end)
  end

  defp groups(table) do
    [[_ | heads] = head | rows] =
      for [_, row] <- Regex.scan(~r/<tr[^>]*>(.*?)<\/tr>/s, table) do
        for [_, cell] <- Regex.scan(~r/<t[hd][^>]*>(.*?)<\/t[hd]>/s, row), do: cell |> String.replace(~r/<[^>]+>/, "") |> String.trim()
      end

    columns = for {h, i} <- Enum.with_index(heads, 1), h != "", Enum.all?(rows, &number(Enum.at(&1, i))), do: {h, i}

    case columns do
      [{h, i}] -> [{Enum.join(Enum.reject([hd(head), h], &(&1 == "")), ", "), for(r <- rows, do: {hd(r), Enum.at(r, i)})}]
      [_ | _] -> for r <- rows, do: {hd(r), for({h, i} <- columns, do: {h, Enum.at(r, i)})}
      [] -> raise "a chart of a table with no numbers: #{Enum.join(head, " | ")}"
    end
  end

  # The brightest bar is the first
  defp group({title, bars}, unit) do
    most = bars |> Enum.map(fn {_, v} -> number(v) end) |> Enum.max()

    items =
      for {{name, value}, i} <- Enum.with_index(bars) do
        label = if unit != "" and value =~ ~r/^[\d.,]+$/, do: "#{value} #{unit}", else: value
        width = Float.round(100 * number(value) / most, 2)
        ~s(<li><span class="bar-name">#{name}</span><span class="bar-track"><span class="bars-fill tone-#{rem(i, 3)}" style="width:#{width}%"></span></span><span class="bar-value">#{label}</span></li>)
      end

    ~s(<div class="bars-group"><p>#{title}</p><ul>#{items}</ul></div>)
  end

  # The number a cell starts with, if a unit at most follows it: "1,480 ms", not "20% less"
  defp number(cell) do
    case Regex.run(~r/\A([\d,]+(?:\.\d+)?)(?: ?[a-zA-Zµ\/]+)?\z/u, cell || "") do
      [_, n] -> n |> String.replace(",", "") |> Float.parse() |> elem(0)
      nil -> nil
    end
  end

  # A picture that is an SVG file goes into the page itself, so it has the page's typeface
  @doc false
  def diagrams(html, dir) do
    Regex.replace(~r/<p><img src="([^"]+\.svg)" alt="([^"]*)" ?\/?><\/p>/, html, fn _, src, alt -> diagram(Path.join(dir, src), unescape(alt)) end)
  end

  defp diagram(path, alt) do
    svg = path |> File.read!() |> String.replace(~r/\s*<title>.*?<\/title>/, "") |> String.replace("<svg ", ~s(<svg role="img" aria-label="#{h(alt)}" ), global: false)
    ~s(<figure class="diagram" tabindex="0" role="group" aria-label="Diagram, scrolls sideways">#{svg}</figure>)
  end

  @doc false
  def add_ids(html) do
    # Walk the headings in order so repeated titles get distinct ids.
    {out, {toc, _}} =
      Regex.split(~r/(<h[23]>.*?<\/h[23]>)/s, html, include_captures: true)
      |> Enum.map_reduce({[], %{}}, fn chunk, {toc, seen} ->
        case Regex.run(~r/\A<h([23])>(.*?)<\/h\1>\z/s, chunk) do
          [_, level, inner] ->
            text = inner |> String.replace(~r/<[^>]+>/, "") |> unescape()
            base = slug(text)
            n = Map.get(seen, base, 0)
            id = if n == 0, do: base, else: "#{base}-#{n}"

            chunk =
              ~s(<h#{level} id="#{id}">#{inner}<a class="anchor" href="##{id}" aria-label="Link to #{h(text)}">#</a></h#{level}>)

            {chunk, {[{String.to_integer(level), id, text} | toc], Map.put(seen, base, n + 1)}}

          nil ->
            {chunk, {toc, seen}}
        end
      end)

    {Enum.join(out), Enum.reverse(toc)}
  end

  defp unescape(s) do
    s
    |> String.replace("&amp;", "&")
    |> String.replace("&lt;", "<")
    |> String.replace("&gt;", ">")
    |> String.replace("&quot;", "\"")
    |> String.replace("&#39;", "'")
  end

  @doc false
  def slug(text) do
    text
    |> String.downcase()
    |> String.replace(~r/[^a-z0-9 \-]/, "")
    |> String.replace(" ", "-")
  end

  # ---- links ---------------------------------------------------------------

  @doc false
  def rewrite_links(page, files, root) do
    Regex.replace(~r/href="([^"]*)"/, page.html, fn whole, href ->
      cond do
        String.starts_with?(href, ["#", "http://", "https://", "mailto:"]) -> whole
        true -> ~s(href="#{file_link(page, files, root, href)}")
      end
    end)
  end

  defp file_link(page, files, root, href) do
    [path, frag] =
      case String.split(href, "#", parts: 2) do
        [p] -> [p, nil]
        [p, f] -> [p, f]
      end

    full = Path.join(page.dir, path) |> Path.expand("/") |> String.trim_leading("/")
    suffix = if frag, do: "#" <> frag, else: ""

    case Map.get(files, full) do
      nil ->
        abs = Path.join(root, full)
        kind = if File.dir?(abs), do: "tree", else: "blob"
        unless File.exists?(abs), do: IO.warn("#{page.slug}: #{full} does not exist")
        "#{@repo}/#{kind}/main/#{full}#{suffix}"

      slug ->
        doc_path(slug) <> suffix
    end
  end

  # A doc page's path on the site: the overview is /docs itself
  @doc false
  def doc_path("index"), do: "/docs"
  def doc_path(slug), do: "/docs/" <> slug

  def h(text) do
    text
    |> to_string()
    |> String.replace("&", "&amp;")
    |> String.replace("<", "&lt;")
    |> String.replace(">", "&gt;")
    |> String.replace("\"", "&quot;")
  end
end

# site/test/site_test.exs loads this file for its functions, without building
unless System.get_env("SITE_BUILD") == "test", do: Site.Build.run()
