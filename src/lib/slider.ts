// The number-and-slider widget's arithmetic, kept out of the component so `node --test` can reach
// it. The widget is a small rectangle that shows a number and behaves like a slider: drag it to
// nudge, double-click it to type, hold shift to move by a tenth as much.

/** How many pixels one step of the coarse value takes. Blender uses about this; it feels tuned. */
export const PIXELS_PER_STEP = 4;

/** Round `value` to a multiple of `step` and keep it inside `min..max`. */
export function snap(value: number, step: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  const snapped = step > 0 ? Math.round(value / step) * step : value;
  // Multiplying back can leave 0.30000000000000004; three decimals is finer than any step we use.
  return Math.min(max, Math.max(min, Math.round(snapped * 1000) / 1000));
}

/**
 * The value after a pointer moved `dx` pixels, in the mode the pointer is in now.
 *
 * `from` is the value at the *last* move, not at the start of the drag, so shift can be pressed or
 * released mid-drag without the number jumping — and dragging back to where the press began lands
 * on the original value again.
 */
export function dragBy(
  from: number,
  dx: number,
  step: number,
  min: number,
  max: number,
  fine: boolean,
  pixelsPerStep = PIXELS_PER_STEP,
): number {
  const perStep = fine ? step / 10 : step;
  const delta = (dx / pixelsPerStep) * perStep;
  // In fine mode, keep the accumulated value rather than snapping to the coarse grid, or the fine
  // movement would be lost the moment it started.
  if (fine) {
    const moved = from + delta;
    return Math.min(max, Math.max(min, Math.round(moved * 1000) / 1000));
  }
  return snap(from + delta, perStep, min, max);
}

/** Decimals a step deserves: a 0.05 step needs two, a 5 dB step needs none. */
export function decimalsFor(step: number): number {
  if (!(step > 0)) return 0;
  let decimals = 0;
  let probe = step;
  while (probe < 1 && decimals < 3) {
    probe *= 10;
    decimals += 1;
  }
  return decimals;
}

/** The number as the widget shows it, with its unit when it has one. */
export function formatValue(value: number, step: number, unit = ""): string {
  const text = value.toFixed(decimalsFor(step));
  return unit ? `${text} ${unit}` : text;
}

/** Where the fill bar ends, 0…1, for a value inside `min..max`. */
export function fillFraction(value: number, min: number, max: number): number {
  if (!(max > min)) return 0;
  return Math.min(1, Math.max(0, (value - min) / (max - min)));
}

/** Text typed into the widget, as a number clamped to the range, or null when it is not a number. */
export function parseTyped(text: string, min: number, max: number, step: number): number | null {
  const cleaned = text.trim().replace(",", ".").replace(/[^0-9eE+\-.]/g, "");
  if (cleaned === "") return null;
  const value = Number(cleaned);
  if (!Number.isFinite(value)) return null;
  return snap(value, step, min, max);
}
