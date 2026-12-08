// A `<label>` runs the activation behaviour of its *first labelable* descendant whenever a click
// lands on a part of it that is not itself interactive. Wrap a `<button>` in one — or a widget whose
// first control is a button — and every click or drag inside the label quietly becomes a click on
// that button. That is how dragging the curve dot kept selecting the first preset.
//
// This test reads the components and refuses the shape, so the trap cannot come back. It is the
// same kind of source scan as `tests/commands.test.ts`, and for the same reason: the failure only
// shows up when a person clicks.

import assert from "node:assert/strict";
import { globSync, readFileSync } from "node:fs";
import { test } from "node:test";

const COMPONENTS = globSync("src/**/*.svelte");

/** Every `<label …>…</label>` body in a file, with the line it starts on. */
function labels(source: string): { body: string; line: number }[] {
  const found: { body: string; line: number }[] = [];
  const open = /<label\b[^>]*>/g;
  let match: RegExpExecArray | null;
  while ((match = open.exec(source)) !== null) {
    const close = source.indexOf("</label>", match.index);
    if (close < 0) continue;
    found.push({
      body: source.slice(match.index + match[0].length, close),
      line: source.slice(0, match.index).split("\n").length,
    });
  }
  return found;
}

test("no label wraps a button or a widget that starts with one", () => {
  assert.ok(COMPONENTS.length > 5, "the components were found");
  const offenders: string[] = [];
  for (const path of COMPONENTS) {
    // Comments mention the pattern on purpose; only real markup counts.
    const source = readFileSync(path, "utf8").replace(/<!--[\s\S]*?-->/g, "");
    for (const { body, line } of labels(source)) {
      // A widget can hold the labelable control (NumberSlider renders an input while typing);
      // buttons inside a label are what steal the click.
      if (/<button\b/.test(body) || /<CurvePicker\b/.test(body)) {
        offenders.push(`${path}:${line}`);
      }
    }
  }
  assert.deepEqual(offenders, [], `a label wraps a button: ${offenders.join(", ")}`);
});

test("the scan can see the trap when it is there", () => {
  // Guard the guard: if this pattern stopped matching, the test above would pass on anything.
  const sample = `<label class="x">\n  Curve\n  <button>decibel</button>\n</label>`;
  const bodies = labels(sample);
  assert.equal(bodies.length, 1);
  assert.match(bodies[0].body, /<button\b/);
});
