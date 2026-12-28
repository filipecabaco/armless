# Data

Query files and run databases with SQLite, pandas and Postgres. [Run any program](programs.md) has the setup: the filesystem, and the
`run()` function the page examples use.

```dockerfile
FROM alpine:3.22
RUN apk add --no-cache sqlite py3-pandas py3-pandas-pyc py3-numpy-pyc python3-pyc postgresql17
COPY sales.csv /root/
```

The examples use this `sales.csv`:

```text
date,city,sales
2026-01-01,Porto,120
2026-01-02,Porto,90
2026-01-01,Lisbon,200
2026-01-02,Lisbon,240
```

## SQL over a CSV file

SQLite reads a CSV into a table, and answers in a fifth of a second natively:

```sh
armless-exec --fs site --cwd /root --plain-std sqlite3 :memory: \
  '.import --csv sales.csv sales' '.mode box' \
  'select city, sum(sales) as total from sales group by city'
```

```text
┌────────┬───────┐
│  city  │ total │
├────────┼───────┤
│ Lisbon │ 440   │
│ Porto  │ 210   │
└────────┴───────┘
```

In a page, with a file the visitor picked and the answer as JSON:

```js
await run(["sh", "-c", "cat > data.csv"], new Uint8Array(await file.arrayBuffer()));
const answer = await run([
  "sqlite3", ":memory:", ".import --csv data.csv sales", ".mode json",
  "select city, sum(sales) as total from sales group by city",
]);
const rows = JSON.parse(await answer.text());
```

## pandas

```sh
armless-exec --fs site --cwd /root --plain-std python3 -c '
import pandas as pd
print(pd.read_csv("sales.csv").groupby("city").sales.sum())'
```

That takes 5.5 seconds, nearly all of it to import pandas. The `-pyc` packages matter: without them Python compiles every
module first, and it takes 20.

### Import once, start from there

Save Python after the import:

```sh
armless-exec --fs site --cwd /root -m 512 \
  --keys 'import pandas as pd\nprint("rea" + "dy")\n' \
  --stop-after ready --save warm python3
```

`--stop-after` waits for the text `ready`. It is split in two in the command so that the typed line itself doesn't match.

Every start after that takes up where it stopped, with pandas loaded:

```sh
armless-exec --fs site -m 512 --restore warm
```

In a page, the same two files:

```js
const vm = new Armless({
  wasm: "armless.wasm",
  memory_mb: 512, // as it was saved
  console: false, // armless-exec has no console device
  filesystem: { json: "filesystem.json", baseurl: "filesystem/" },
  initial_state: "warm/machine.bin",
  user_state: await (await fetch("warm/process.bin")).arrayBuffer(),
});
vm.on("console", (bytes) => term.write(bytes));
await vm.ready;
vm.console_input('pd.read_csv("sales.csv").describe()\n');
```

In Node that is ready in 0.04 seconds, and the answer takes 0.2 more.

`machine.bin` is 59 MB. Compress it with `zstd` before you put it on a server: armless reads it either way.

## Postgres

A real Postgres server, with its processes and shared memory. It won't run as root, so it runs as `postgres`:

```sh
armless-exec --fs site --plain-std sh -c '
  mkdir -p /tmp/pg /run/postgresql
  chown postgres /tmp/pg /run/postgresql
  su postgres -c "
    export PATH=/usr/libexec/postgresql17:\$PATH
    initdb -D /tmp/pg -E UTF8 --locale=C > /dev/null
    pg_ctl -D /tmp/pg -l /tmp/log -w start > /dev/null
    psql -c \"select 6 * 7 as answer\"
    pg_ctl -D /tmp/pg -m fast stop"'
```

Making the database, starting, answering and stopping takes 5.6 seconds. Save it running, as with pandas, and only the answer is left.
To reach it from your computer, publish its port: [Talk to a server in the guest](../usage.md#talk-to-a-server-in-the-guest).
