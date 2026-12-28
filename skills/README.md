# armless skills

Agent skills in the SKILL.md format: a directory each, YAML `name` and `description`, a markdown body.

| Skill | Concern |
|---|---|
| `armless` | What it is, running a machine in a page, in Node and natively, where things are written down |
| `armless-performance` | Speed: the options that trade it, JIT profiles and extenders, measuring fairly, changing the code for speed |

Turning a Docker image into a page is [snowglobe](https://github.com/filipecabaco/snowglobe)'s, with skills of its own.

Rules for editing:

- Every option, flag and script must exist: check it against [`docs/browser-api.md`](../docs/browser-api.md), `armless-run --help` or the code.
- What an option does and what it gained is in `docs/browser-api.md`, [`docs/speed.md`](../docs/speed.md) and [`docs/profiling.md`](../docs/profiling.md): point there, don't repeat it.
- The header is YAML: quote a `description` that has a colon and a space in it.
