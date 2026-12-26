// The site's race (site/static/race.js) on a page that is a stand-in.
//
//   node --test 'tests/js/*.test.mjs'
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const source = fs.readFileSync(new URL("../../site/static/race.js", import.meta.url), "utf8");

test("a file that can't be downloaded is said on both machines", async () => {
  const element = (name) => ({ name, dataset: {}, querySelector: () => element(name), querySelectorAll: () => [] });
  const failed = [];
  vm.runInNewContext(source, {
    document: { querySelector: (sel) => element(sel) },
    ArmlessMachine: {
      at: (file) => file,
      mount: () => assert.fail("a machine started without its files"),
      fail: (root, text) => failed.push([root.name, text]),
    },
    fetch: async (url) => (url.endsWith(".json")
      ? Response.json({ user: ["a.bin"], kernel: [] })
      : new Response(new Uint8Array(1), { status: url.endsWith("a.bin") ? 503 : 200 })),
  });
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(failed.map(([name]) => name), ['[data-machine="race"]', '[data-machine="race-b"]']);
  for (const [, text] of failed) assert.match(text, /a\.bin: 503/);
});
