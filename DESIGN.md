# Design

Minimalist and dark, after vitro.run: one monospace typeface, a warm near-black ground, thin lines, state by brightness, colour only for failure and, quietly, in code. Source: `site/static/style.css`.

## Color

| Role | Value | Use |
|---|---|---|
| ground | `oklch(0.13 0.008 70)` | page |
| surface | `oklch(0.17 0.009 70)` | code blocks |
| raised | `oklch(0.23 0.009 70)` | inline code, hover |
| line | `oklch(0.28 0.010 70)` | every rule and border |
| edge | `oklch(0.36 0.010 70)` | underlines, selection |
| text | `oklch(0.96 0.012 70)` | text, the live state, the heap-now line |
| muted | `oklch(0.74 0.010 70)` | secondary text |
| faint | `oklch(0.66 0.009 70)` | captions, inactive links, the heap-peak line |
| error | `oklch(0.66 0.17 28)` | failure only |
| code | words `oklch(0.80 0.055 300)`, names `oklch(0.84 0.050 235)`, strings `oklch(0.83 0.055 145)`, values `oklch(0.85 0.060 85)` | highlighted code only. Low chroma, and no hue near error's |
| console | `oklch(0.1 0.008 70)` | the terminal |

## Type

Space Mono 400 and 700 for everything, including the console. Self-hosted subset in `site/static/fonts` (SIL OFL, licence beside the files). Headlines are tight (-0.03em).

## Components

- **Landing:** a short hero (headline, one sentence, two buttons), then the machine: the console and a memory pane in one thin-ruled box, a one-line caption, pictures of the examples, the machine's diagram, a speed chart and the embed snippet. Everything else is in the docs.
- **Machine pane:** from `vm.smp_report()` and `vm.memory_report()` once a second: instructions per second across all CPUs, the number of CPUs, JIT blocks, linear memory, one bar per CPU (its share of the busiest CPU's rate, solid text colour on raised), and a chart of the total over two minutes.
- **Docs:** plain list of pages on the left (current page underlined), the page, "on this page" on the right from 76rem. Tables scroll inside a ruled region.
- **Charts:** a table marked `<!-- chart: unit; caption -->` in `docs/` is drawn as bars by `site/build.exs`, with the table folded under it. Bars are told apart by brightness and by the name and value beside each, never by colour. Each group has its own scale, and says so.
- **Diagrams:** `docs/img/*.svg`, 720 wide, in the colours above on their own dark ground so that they also read on GitHub. The site puts them into the page.
- **Pictures of the examples:** `site/static/shots/<slug>.webp`, 16:9, real captures of the running example. `gpu` is the native frame the page compares with (`site/record-gpu.exs`). Take a new one when an example changes.
- **Native and in this tab:** a stage (`site/templates/stage/`) in place of the console: what a native run made beside what this tab makes, two equal panes, and under both one sentence on how they compare. What the native side shows was recorded, and says so.
- **Buttons:** quiet until pointed at; primary is solid text colour. 44px tall on touch screens.
- **Code blocks:** Space Mono like everything else, highlighted as the site is built (no script), with a quiet copy button (added by `site.js`; without JavaScript the text is still selectable). Short inline code never breaks mid-token.
- **Console:** the guest boots and the page types `trench`, a script in the initramfs: one busybox awk per CPU draws every Nth row of a ray-cast trench run in place, a new run (seeded weave, panels, TIE fighters and bolts, ending in the exhaust port) every 120 frames. The status line says only what the page has seen happen (booting, starting, flying the trench on N CPUs, the shell is yours). Escape, then Tab, leaves the terminal; a polite live region reads the guest's last line to screen readers.
- **Small screens:** the page list and "on this page" fold into two collapsed rows above the content.

## Rules

- Nothing on the page is simulated. The console is the guest's output, the figures are armless's report.
- No cards, no shadows, no gradients, no accent colour. Highlighted code is the one exception.
- Little copy on the landing page. Claims come from `Readme.md` and `docs/`.
