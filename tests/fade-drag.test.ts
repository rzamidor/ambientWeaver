import assert from "node:assert/strict";
import { test } from "node:test";

import {
  dragTo,
  markerMs,
  nearestWithin,
  clampFadePair,
  fadeFromPointer,
  fadeGain,
  handleFraction,
  maxFadeMs,
  msToFraction,
  pickHandle,
  startDrag,
} from "../src/lib/fade-drag.ts";

test("the decibel curve is what a long fade should sound like", () => {
  // −60 dB at the start, −30 dB halfway, unity at the end: a one-minute fade really is quiet early.
  assert.equal(fadeGain("Decibel", 0), 0);
  assert.ok(Math.abs(fadeGain("Decibel", 0.25) - 10 ** -2.25) < 1e-9);
  assert.ok(Math.abs(fadeGain("Decibel", 0.5) - 10 ** -1.5) < 1e-9);
  assert.ok(Math.abs(fadeGain("Decibel", 1) - 1) < 1e-6);
  // At the halfway point of a 60 s fade the other curves are still near full volume.
  assert.ok(20 * Math.log10(fadeGain("Linear", 0.5)) > -6.1);
  assert.ok(20 * Math.log10(fadeGain("Decibel", 0.5)) < -29);
});

test("curve gains match the shapes the engine mixes with", () => {
  // Linear is a straight line, exponential is t², equal-power is sin(t·π/2).
  assert.equal(fadeGain("Linear", 0.5), 0.5);
  assert.equal(fadeGain("Exponential", 0.5), 0.25);
  assert.ok(Math.abs(fadeGain("EqualPower", 0.5) - Math.SQRT1_2) < 1e-12);
  // All curves start silent and end at unity, and are clamped outside 0…1.
  for (const curve of ["Linear", "Exponential", "EqualPower", "Decibel", "Custom"] as const) {
    assert.equal(fadeGain(curve, 0), 0);
    assert.equal(fadeGain(curve, 1), 1);
    assert.equal(fadeGain(curve, -1), 0);
    assert.equal(fadeGain(curve, 2), 1);
  }
});

test("dragging the fade-in handle sets how long the ramp lasts", () => {
  const duration = 20_000;
  assert.equal(fadeFromPointer(0, "in", duration, 0), 0);
  assert.equal(fadeFromPointer(0.25, "in", duration, 0), 5_000);
  assert.equal(fadeFromPointer(0.5, "in", duration, 0), 10_000);
  // Past the right edge it stops at what the opposite fade leaves.
  assert.equal(fadeFromPointer(1, "in", duration, 0), duration);
  assert.equal(fadeFromPointer(1, "in", duration, 3_000), 17_000);
});

test("the fade-out handle counts backwards from the end of the clip", () => {
  const duration = 20_000;
  assert.equal(fadeFromPointer(1, "out", duration, 0), 0);
  assert.equal(fadeFromPointer(0.75, "out", duration, 0), 5_000);
  assert.equal(fadeFromPointer(0, "out", duration, 0), duration);
  assert.equal(fadeFromPointer(0, "out", duration, 8_000), 12_000);
});

test("the two fades can never overlap, so the audible region stays positive", () => {
  const duration = 10_000;
  assert.equal(maxFadeMs(duration, 4_000), 6_000);
  assert.equal(maxFadeMs(duration, 10_000), 0);
  assert.equal(maxFadeMs(duration, 15_000), 0, "an already-too-long fade floors at zero");
  assert.equal(maxFadeMs(0, 0), 0, "an empty lane has no room for a fade");

  const fadeIn = fadeFromPointer(0.9, "in", duration, 9_000);
  assert.equal(fadeIn, 1_000);
  assert.ok(fadeIn + 9_000 <= duration);
});

test("nonsense pointer input is ignored instead of producing a broken fade", () => {
  assert.equal(fadeFromPointer(Number.NaN, "in", 10_000, 0), 0);
  assert.equal(fadeFromPointer(0.5, "in", 0, 0), 0);
  assert.equal(fadeFromPointer(-3, "in", 10_000, 0), 0);
});

test("handle positions mirror each other across the clip", () => {
  assert.equal(handleFraction(0, "in", 10_000), 0);
  assert.equal(handleFraction(2_500, "in", 10_000), 0.25);
  assert.equal(handleFraction(0, "out", 10_000), 1);
  assert.equal(handleFraction(2_500, "out", 10_000), 0.75);
  assert.equal(msToFraction(1, 0), 0, "a lane with no duration must not divide by zero");
});

test("the fades are drawn where they are heard: at the start point and the pause", () => {
  // A lane of 60 s whose ladder opens with `start at 10 s` and has `pause at 50 s`: the fade-in
  // handle sits at 10 s + its length, the fade-out handle at 50 s - its length.
  assert.equal(handleFraction(2_000, "in", 60_000, 10_000, 50_000), 12_000 / 60_000);
  assert.equal(handleFraction(2_000, "out", 60_000, 10_000, 50_000), 48_000 / 60_000);
  // Dragging that handle to 20 s asks for 10 s of fade-in, measured from the start point.
  assert.equal(fadeFromPointer(20_000 / 60_000, "in", 60_000, 0, 10_000, 50_000), 10_000);
  assert.equal(fadeFromPointer(40_000 / 60_000, "out", 60_000, 0, 10_000, 50_000), 10_000);
  // Without a node both anchors are the clip's own ends, which is every other lane.
  assert.equal(handleFraction(2_000, "in", 60_000), 2_000 / 60_000);
  assert.equal(handleFraction(2_000, "out", 60_000), 58_000 / 60_000);
});

test("a pointer grabs the handle it is close to, and nothing when it is far", () => {
  // 200 px wide, 10 s clip, fade in 1 s (x=20), fade out 2 s (x=160)
  assert.equal(pickHandle(22, 200, 1_000, 2_000, 10_000), "in");
  assert.equal(pickHandle(158, 200, 1_000, 2_000, 10_000), "out");
  assert.equal(pickHandle(100, 200, 1_000, 2_000, 10_000), null);
  assert.equal(pickHandle(21, 200, 1_000, 2_000, 10_000, 4), "in", "a tighter slack rejects it");
  assert.equal(pickHandle(10, 200, 1_000, 2_000, 10_000, 4), null);
  assert.equal(pickHandle(50, 0, 1_000, 2_000, 10_000), null, "unmeasured canvas");
});

test("a fade pair can never be swapped, whichever side is moved", () => {
  // The fade-in has to end before the fade-out starts. Asking for more room than the clip has
  // shortens the *other* side instead of letting the two ramps change places.
  assert.deepEqual(clampFadePair("in", 8_000, 6_000, 10_000), {
    fadeInMs: 8_000,
    fadeOutMs: 2_000,
  });
  assert.deepEqual(clampFadePair("out", 8_000, 6_000, 10_000), {
    fadeInMs: 4_000,
    fadeOutMs: 6_000,
  });
  // Either side alone may take the whole clip; that is a crossfade, not a swap.
  assert.deepEqual(clampFadePair("in", 10_000, 0, 10_000), { fadeInMs: 10_000, fadeOutMs: 0 });
  assert.deepEqual(clampFadePair("out", 0, 10_000, 10_000), { fadeInMs: 0, fadeOutMs: 10_000 });
  // Nonsense in, zeros out — never negative and never past the clip.
  assert.deepEqual(clampFadePair("in", -5_000, 99_000, 10_000), { fadeInMs: 0, fadeOutMs: 10_000 });
  assert.deepEqual(clampFadePair("out", -5_000, 99_000, 10_000), { fadeInMs: 0, fadeOutMs: 10_000 });
  assert.deepEqual(clampFadePair("in", 1_000, 1_000, 0), { fadeInMs: 0, fadeOutMs: 0 });
});

test("dragging one handle never changes the other fade", () => {
  // This is the bug that shipped: seeding a drag from the drag echo zeroed the other fade.
  const started = startDrag("in", 2_000, 3_000);
  const moved = dragTo(started, 0.45, 8_000);
  assert.equal(moved.fadeInMs, 3_600);
  assert.equal(moved.fadeOutMs, 3_000, "fade out untouched");

  const other = dragTo(startDrag("out", 2_000, 3_000), 0.75, 8_000);
  assert.equal(other.fadeInMs, 2_000, "fade in untouched");
  assert.equal(other.fadeOutMs, 2_000);
});

test("a drag still respects the no-overlap rule", () => {
  const dragged = dragTo(startDrag("in", 0, 6_000), 1, 8_000);
  assert.equal(dragged.fadeInMs, 2_000, "fade in stops where the fade out begins");
  const backwards = dragTo(startDrag("out", 500, 7_500), 0, 8_000);
  assert.equal(backwards.fadeOutMs, 7_500);
});

test("when both handles meet, either side of the middle grabs its own", () => {
  // 8 s clip, 4 s in and 4 s out: one pixel position for both handles.
  assert.equal(pickHandle(99, 200, 4_000, 4_000, 8_000), "in");
  assert.equal(pickHandle(101, 200, 4_000, 4_000, 8_000), "out");
});

test("a pointer picks the marker it is closest to, and nothing when it is far", () => {
  const markers = [
    { id: "duck-out", x: 40 },
    { id: "handover", x: 100 },
    { id: "duck-in", x: 160 },
  ];
  assert.equal(nearestWithin(44, markers), "duck-out");
  assert.equal(nearestWithin(100, markers), "handover");
  assert.equal(nearestWithin(150, markers), "duck-in");
  assert.equal(nearestWithin(70, markers), null);
  assert.equal(nearestWithin(70, markers, 40), "duck-out");
  assert.equal(nearestWithin(0, []), null);
});

test("two nodes at the same instant are told apart by their row", () => {
  // A muffle AND a handover both fire at 10 s: identical x, different rows. Picking by distance
  // alone always gave the first one, so the other node could never be dragged.
  const markers = [
    { id: "muffle", x: 100, row: 6 },
    { id: "handover", x: 100, row: 33 },
  ];
  assert.equal(nearestWithin(100, markers, 14, 6), "muffle");
  assert.equal(nearestWithin(100, markers, 14, 33), "handover");
  assert.equal(nearestWithin(102, markers, 14, 36), "handover", "a sloppy aim still works");
  // Far from every row: the press is a seek, not a drag of something the user did not point at.
  assert.equal(nearestWithin(100, markers, 14, 70), null);
});

test("without rows the pick stays purely horizontal", () => {
  const markers = [
    { id: "duck-out", x: 40 },
    { id: "handover", x: 100 },
  ];
  assert.equal(nearestWithin(96, markers), "handover");
  assert.equal(nearestWithin(96, markers, 14, 999), "handover", "a row needs both sides to count");
});

test("a dragged marker lands where the pointer is, inside the clip", () => {
  assert.equal(markerMs(0, 60_000), 0);
  assert.equal(markerMs(0.25, 60_000), 15_000);
  assert.equal(markerMs(1, 60_000), 60_000);
  assert.equal(markerMs(2, 60_000), 60_000, "clamped past the end");
  assert.equal(markerMs(-1, 60_000), 0);
  assert.equal(markerMs(0.5, 0), 0, "an empty lane has nowhere to put it");
});

test("the custom curve knob bends between quick, linear and slow", () => {
  const at = (amount: number) => fadeGain("Custom", 0.25, amount);
  assert.ok(at(0) > at(0.5), "a low knob rises faster than a straight line");
  assert.ok(Math.abs(at(0.5) - 0.25) < 1e-6, "the middle of the knob is linear");
  assert.ok(at(1) < at(0.5), "a high knob rises slower");
  for (const amount of [0, 0.25, 0.5, 0.75, 1]) {
    assert.equal(fadeGain("Custom", 0, amount), 0);
    assert.ok(Math.abs(fadeGain("Custom", 1, amount) - 1) < 1e-6);
  }
});
