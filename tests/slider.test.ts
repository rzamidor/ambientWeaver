import assert from "node:assert/strict";
import { test } from "node:test";

import {
  decimalsFor,
  dragBy,
  fillFraction,
  formatValue,
  parseTyped,
  snap,
} from "../src/lib/slider.ts";

test("a value snaps to its step and stays inside the range", () => {
  assert.equal(snap(3.14, 0.5, -60, 12), 3);
  assert.equal(snap(3.26, 0.5, -60, 12), 3.5);
  assert.equal(snap(999, 0.5, -60, 12), 12);
  assert.equal(snap(-999, 0.5, -60, 12), -60);
  assert.equal(snap(Number.NaN, 0.5, -60, 12), -60);
  // 0.1 steps must not leak float noise into the number the user sees.
  assert.equal(snap(0.3, 0.1, 0, 1), 0.3);
});

test("dragging moves by whole steps, and shift moves by a tenth as much", () => {
  // Four pixels is one step, so a 40-pixel drag is ten steps.
  assert.equal(dragBy(0, 40, 1, -60, 12, false), 10);
  assert.equal(dragBy(0, -40, 1, -60, 12, false), -10);
  // Fine mode: the same drag is a tenth of that.
  assert.equal(dragBy(0, 40, 1, -60, 12, true), 1);
  // Fine movement must not be rounded back onto the coarse grid.
  assert.equal(dragBy(0.5, 4, 1, -60, 12, true), 0.6);
});

test("dragging back to where the press began returns the original value", () => {
  let value = snap(4.4, 0.5, -60, 12);
  const start = value;
  value = dragBy(value, 12, 0.5, -60, 12, false);
  assert.notEqual(value, start, "the drag moved it");
  // …and the same distance back lands on the value it started from, not one step off.
  value = dragBy(value, -12, 0.5, -60, 12, false);
  assert.equal(value, start);
});

test("a drag stops at the ends instead of running past them", () => {
  assert.equal(dragBy(11, 400, 0.5, -60, 12, false), 12);
  assert.equal(dragBy(-59, -400, 0.5, -60, 12, false), -60);
});

test("the number shows as many decimals as the step deserves", () => {
  assert.equal(decimalsFor(1), 0);
  assert.equal(decimalsFor(0.5), 1);
  assert.equal(decimalsFor(0.05), 2);
  assert.equal(decimalsFor(100), 0);
  assert.equal(formatValue(-6, 0.5, "dB"), "-6.0 dB");
  assert.equal(formatValue(1.5, 0.1, "s"), "1.5 s");
  assert.equal(formatValue(40, 5), "40");
});

test("the fill bar spans the range", () => {
  assert.equal(fillFraction(-60, -60, 12), 0);
  assert.equal(fillFraction(12, -60, 12), 1);
  assert.equal(fillFraction(-24, -60, 12), 0.5);
  // A degenerate range must not divide by zero.
  assert.equal(fillFraction(5, 5, 5), 0);
});

test("a typed number is read, clamped and snapped", () => {
  assert.equal(parseTyped("3.5", -60, 12, 0.5), 3.5);
  assert.equal(parseTyped(" -6 dB ", -60, 12, 0.5), -6);
  assert.equal(parseTyped("3,5", -60, 12, 0.5), 3.5);
  assert.equal(parseTyped("99", -60, 12, 0.5), 12);
  assert.equal(parseTyped("", -60, 12, 0.5), null);
  assert.equal(parseTyped("loud", -60, 12, 0.5), null);
});
