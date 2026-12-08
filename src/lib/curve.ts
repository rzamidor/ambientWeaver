// The fade-curve picker: three named shapes, plus one point you can drag anywhere the custom
// family reaches. Kept out of the component so `node --test` can cover the mapping between a
// pointer position and the knob the engine stores.

import { fadeGain } from "./fade-drag.ts";
import type { FadeCurve } from "./types.ts";

/** The custom family is a power law; this is the range of exponents the knob spans (8^(2a−1)). */
export const MIN_EXPONENT = 0.125;
export const MAX_EXPONENT = 8;

/**
 * The shapes offered as buttons. Three, because these are the ones every other audio tool has;
 * `Exponential` still deserialises from an older preset but is no longer offered.
 */
export const CURVE_PRESETS: { curve: FadeCurve; label: string; hint: string }[] = [
  {
    curve: "Decibel",
    label: "decibel",
    hint: "−60 dB to unity — the default, because it is what a fade sounds like",
  },
  { curve: "Linear", label: "linear", hint: "a straight line in level — even, and slightly dull" },
  {
    curve: "EqualPower",
    label: "equal-power",
    hint: "a sine quarter — keeps two sounds at the same loudness while they cross",
  },
];

/** A point on the curve, both axes 0…1. */
export type CurvePoint = { x: number; y: number };

/**
 * How far the dot may be dragged from the very edge. Small on purpose: near a corner the exponent
 * runs past what the knob stores, and the dot is clamped onto the curve — a wider margin would make
 * the ends of the box feel dead.
 */
export const DOT_MARGIN = 0.04;

/**
 * Where the draggable dot sits for a curve.
 *
 * `preferredX` is remembered by the caller: a single knob cannot describe where along the curve the
 * user put the point, so the component keeps the x it was given and this function answers with the
 * y the curve actually has there.
 */
export function dotOf(curve: FadeCurve, amount: number, preferredX = 0.5): CurvePoint {
  const x = Math.min(1 - DOT_MARGIN, Math.max(DOT_MARGIN, preferredX));
  return { x, y: fadeGain(curve, x, amount) };
}

/**
 * The knob value for a dot dragged to `point`.
 *
 * The custom family is a power law `t^p`, so a dot at (x, y) asks for `p = log(y) / log(x)` — which
 * means **any** point in the box picks a curve, not only points along one band. Only the corners are
 * out of reach, where `p` would run past what the knob can store; the answer is clamped there and
 * `dotOf` draws the dot back onto the curve, so the handle lands on the nearest curve instead of
 * refusing to move.
 */
export function amountFromDot(point: CurvePoint): number {
  const x = Math.min(1 - DOT_MARGIN, Math.max(DOT_MARGIN, point.x));
  const y = Math.min(1, Math.max(0, point.y));
  // A dot on the axis asks for an exponent of 0 or infinity; treat it as the end of the range.
  if (y <= 0.0005) return 1;
  if (y >= 0.9995) return 0;
  const exponent = Math.log(y) / Math.log(x);
  const clamped = Math.min(MAX_EXPONENT, Math.max(MIN_EXPONENT, exponent));
  return Math.min(1, Math.max(0, (Math.log(clamped) / Math.log(8) + 1) / 2));
}

/** The curve as points across the unit square, for drawing. `y` is gain, so 1 is the top. */
export function curvePoints(curve: FadeCurve, amount: number, steps = 24): CurvePoint[] {
  const points: CurvePoint[] = [];
  for (let index = 0; index <= steps; index += 1) {
    const x = index / steps;
    points.push({ x, y: fadeGain(curve, x, amount) });
  }
  return points;
}

/** An SVG polyline for the curve, in a 0…100 box with y pointing up. */
export function curvePath(curve: FadeCurve, amount: number, steps = 24): string {
  return curvePoints(curve, amount, steps)
    .map((point) => `${(point.x * 100).toFixed(1)},${((1 - point.y) * 100).toFixed(1)}`)
    .join(" ");
}

/**
 * The preset a curve is exactly, or null when it is none of them.
 *
 * Used to highlight a button: a lane whose curve is `Custom` matches nothing, which is the honest
 * picture — what runs is not any of the three.
 */
export function presetOf(curve: FadeCurve): FadeCurve | null {
  return CURVE_PRESETS.some((preset) => preset.curve === curve) ? curve : null;
}
