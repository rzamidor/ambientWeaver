import assert from "node:assert/strict";
import { test } from "node:test";

import {
  CURVE_PRESETS,
  amountFromDot,
  curvePath,
  curvePoints,
  dotOf,
  presetOf,
} from "../src/lib/curve.ts";
import { fadeGain } from "../src/lib/fade-drag.ts";

test("three presets, the ones other audio tools have", () => {
  assert.deepEqual(
    CURVE_PRESETS.map((preset) => preset.curve),
    ["Decibel", "Linear", "EqualPower"],
  );
  for (const preset of CURVE_PRESETS) {
    assert.ok(preset.hint.length > 20, `${preset.label} explains itself`);
  }
});

test("a curve is a preset only when it is exactly one", () => {
  assert.equal(presetOf("Decibel"), "Decibel");
  // A dragged dot is not any of the three, and saying otherwise would be a lie in the UI.
  assert.equal(presetOf("Custom"), null);
  assert.equal(presetOf("Exponential"), null, "a shape with no button matches nothing");
});

test("the dot sits on the curve, wherever along it the user put it", () => {
  for (const preset of CURVE_PRESETS) {
    for (const x of [0.1, 0.3, 0.5, 0.75]) {
      const dot = dotOf(preset.curve, 0.5, x);
      assert.ok(Math.abs(dot.x - Math.max(0.06, Math.min(0.94, x))) < 1e-9);
      assert.ok(
        Math.abs(dot.y - fadeGain(preset.curve, dot.x, 0.5)) < 1e-9,
        `${preset.label} at ${x}`,
      );
    }
  }
});

test("dragging the dot up or down bends the custom curve, and back again", () => {
  // A dot *below* the straight line means the level is still low halfway through the fade — a slow
  // rise, which is the high end of the knob (1 = eases in). Above the line is the fast end.
  const slow = amountFromDot({ x: 0.5, y: 0.3 });
  const linear = amountFromDot({ x: 0.5, y: 0.5 });
  const fast = amountFromDot({ x: 0.5, y: 0.7 });
  assert.ok(fast < linear && linear < slow, "down is slow, up is fast");
  assert.ok(Math.abs(linear - 0.5) < 1e-9, "the middle of the box is a straight line");

  // Round trip: the knob value a dot produces puts the dot back where it was.
  for (const y of [0.3, 0.5, 0.7]) {
    const amount = amountFromDot({ x: 0.5, y });
    const back = dotOf("Custom", amount, 0.5);
    assert.ok(Math.abs(back.y - y) < 1e-9, `y ${y} survives the round trip`);
  }
});

test("almost the whole box is reachable, not one narrow band", () => {
  // The complaint that started this: a dot dragged somewhere sensible must land there. With a power
  // law the exponent is log(y)/log(x), so only the two corners are out of reach (an exponent past
  // 0.25…16); the old parabola could not reach outside a band a quarter of the box wide.
  for (const [x, y] of [
    [0.2, 0.6],
    [0.2, 0.3],
    [0.35, 0.7],
    [0.65, 0.3],
    [0.8, 0.55],
    [0.8, 0.2],
  ]) {
    const amount = amountFromDot({ x, y });
    const back = dotOf("Custom", amount, x);
    assert.ok(
      Math.abs(back.x - x) < 1e-9 && Math.abs(back.y - y) < 0.01,
      `(${x}, ${y}) should be reachable, got (${back.x.toFixed(2)}, ${back.y.toFixed(2)})`,
    );
  }
});

test("a dot dragged off the reachable band lands on the edge of it", () => {
  // Near the left edge of the curve only a narrow level range exists; the answer is clamped, and
  // the dot the caller draws comes back onto the curve rather than floating off it.
  const extreme = amountFromDot({ x: 0.08, y: 1 });
  assert.ok(extreme >= 0 && extreme <= 1);
  const dot = dotOf("Custom", extreme, 0.08);
  assert.ok(Math.abs(dot.y - fadeGain("Custom", dot.x, extreme)) < 1e-9);
});

test("the drawn path is a polyline across the box, top for full level", () => {
  const points = curvePoints("Linear", 0.5, 4);
  assert.equal(points.length, 5);
  assert.equal(points[0].y, 0, "a fade starts silent");
  assert.equal(points[4].y, 1, "and reaches full level");
  const path = curvePath("Linear", 0.5, 4).split(" ");
  assert.equal(path[0], "0.0,100.0", "silence is drawn at the bottom");
  assert.equal(path[4], "100.0,0.0", "unity at the top");
});
