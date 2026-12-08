<script lang="ts">
  // The fade curve picker: three named shapes as small symbols, and one point you drag in the box
  // to bend the curve yourself. Dragging the dot makes the curve `Custom`, so no preset stays lit
  // — what runs is not any of the three, and the buttons should not pretend otherwise.
  import {
    CURVE_PRESETS,
    DOT_MARGIN,
    amountFromDot,
    curvePath,
    dotOf,
    presetOf,
  } from "$lib/curve";
  import type { FadeCurve } from "$lib/types";

  type Props = {
    curve: FadeCurve;
    amount: number;
    disabled?: boolean;
    /** The whole curve changed: a different shape, or the same one with a new amount. */
    onChange: (curve: FadeCurve, amount: number) => void;
  };

  let { curve, amount, disabled = false, onChange }: Props = $props();

  /** Where the dot was put along the box; the knob alone cannot remember it. */
  let dotX = $state<number | null>(null);
  /** The knob while the dot is being dragged, so the dot does not wait 100 ms for the poll. */
  let liveAmount = $state<number | null>(null);
  let dragging = $state(false);
  /**
   * Set once the user has drawn a curve here.
   *
   * While it is set, the shape on screen is `Custom` no matter what the poll still says: the engine
   * is a round trip behind a drag, and reading the prop mid-gesture is what made the dot jump back
   * to a preset the moment it moved. A preset arriving from outside (a recall, an agent) clears it
   * by changing `curve` to something other than what we drew.
   */
  let drew = $state(false);

  const shape = $derived(drew || dragging ? "Custom" : curve);
  const shownAmount = $derived(liveAmount ?? amount);
  const dot = $derived(dotOf(shape, shownAmount, dotX ?? 0.5));
  const path = $derived(curvePath(shape, shownAmount));
  // A button is lit only while it is the curve that runs: a hand-drawn curve lights none of them.
  const active = $derived(presetOf(shape));
  const amountNow = $derived(Math.round(shownAmount * 100));

  // A curve handed to us from elsewhere is the one to show; our own drawing is not.
  $effect(() => {
    const outside = curve;
    if (outside !== "Custom") drew = false;
  });

  function pick(preset: FadeCurve): void {
    if (disabled) return;
    drew = false;
    dotX = null;
    onChange(preset, amount);
  }

  /** Pointer position inside the box as a fraction, y pointing up. */
  function fraction(x: number, y: number, box: DOMRect): { x: number; y: number } {
    return {
      x: box.width > 0 ? (x - box.left) / box.width : 0.5,
      y: box.height > 0 ? 1 - (y - box.top) / box.height : 0.5,
    };
  }

  function bend(event: PointerEvent): void {
    if (disabled || !dragging) return;
    const box = event.currentTarget instanceof Element ? event.currentTarget.getBoundingClientRect() : null;
    if (!box) return;
    const at = fraction(event.clientX, event.clientY, box);
    dotX = Math.min(1 - DOT_MARGIN, Math.max(DOT_MARGIN, at.x));
    drew = true;
    liveAmount = amountFromDot({ x: dotX, y: at.y });
    onChange("Custom", liveAmount);
  }

  function grab(event: PointerEvent): void {
    if (disabled) return;
    event.preventDefault();
    if (event.currentTarget instanceof Element) {
      event.currentTarget.setPointerCapture(event.pointerId);
    }
    dragging = true;
    bend(event);
  }
</script>

<div class="curve-picker" class:disabled>
  <div class="shapes" role="group" aria-label="fade curve">
    {#each CURVE_PRESETS as preset (preset.curve)}
      <button
        class="shape"
        class:on={active === preset.curve}
        {disabled}
        aria-pressed={active === preset.curve}
        title={`${preset.label} — ${preset.hint}`}
        onclick={() => pick(preset.curve)}
      >
        <!-- The symbol is the curve itself, drawn with the same maths the engine mixes with. -->
        <svg viewBox="0 0 100 100" aria-hidden="true">
          <polyline points={curvePath(preset.curve, 0.5, 16)} />
        </svg>
      </button>
    {/each}
  </div>

  <div
    class="box"
    class:dragging
    role="group"
    aria-label="curve shape — drag the dot to bend it"
    title="drag the dot to bend the curve; it takes both axes, so a point low and late makes a slow rise"
  >
    <svg viewBox="0 0 100 100" aria-hidden="true">
      <line class="guide" x1="0" y1="100" x2="100" y2="0" />
      <polyline class="curve" points={path} />
    </svg>
    <!-- The handle is an overlay so it can carry pointer events without moving the curve. -->
    <div
      class="hit"
      role="application"
      tabindex="-1"
      aria-label="curve shape — drag the dot to bend the curve"
      onpointerdown={grab}
      onpointermove={bend}
      onpointerup={() => {
        dragging = false;
        liveAmount = null;
      }}
      onpointercancel={() => {
        dragging = false;
        liveAmount = null;
      }}
    >
      <span
        class="dot"
        class:custom={presetOf(curve) === null}
        style:left="{dot.x * 100}%"
        style:bottom="{dot.y * 100}%"
      ></span>
    </div>
  </div>

  <span class="hint" title="the knob the engine stores for a hand-drawn curve">
    {#if active === null}
      custom {amountNow}
    {:else}
      curve {active.toLowerCase()}
    {/if}
  </span>
</div>

<style>
  .curve-picker {
    display: inline-flex;
    align-items: center;
    gap: 0.35rem;
  }
  .curve-picker.disabled {
    opacity: 0.5;
  }
  .shapes {
    display: inline-flex;
    gap: 0.15rem;
  }
  .shape {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 1.6rem;
    height: 1.6rem;
    padding: 0.1rem;
    border: 1px solid var(--border-strong);
    border-radius: 3px;
    background: var(--panel-sunk);
    cursor: pointer;
  }
  .shape:hover:not(:disabled) {
    border-color: var(--accent);
  }
  .shape.on {
    border-color: var(--accent);
    background: var(--band-muffle);
  }
  .shape svg {
    width: 100%;
    height: 100%;
    overflow: visible;
  }
  .shape polyline {
    fill: none;
    stroke: var(--text-dim);
    stroke-width: 12;
    stroke-linecap: round;
  }
  .shape.on polyline {
    stroke: var(--text);
  }
  .box {
    position: relative;
    width: 3.4rem;
    height: 3.4rem;
    border: 1px solid var(--border-strong);
    border-radius: 3px;
    background: var(--panel-sunk);
  }
  .box svg {
    width: 100%;
    height: 100%;
    display: block;
  }
  .guide {
    stroke: var(--border-strong);
    stroke-width: 2;
    stroke-dasharray: 8 8;
  }
  .curve {
    fill: none;
    stroke: var(--accent);
    stroke-width: 5;
    stroke-linejoin: round;
  }
  .hit {
    position: absolute;
    inset: 0;
    cursor: crosshair;
    touch-action: none;
  }
  .dot {
    position: absolute;
    width: 0.55rem;
    height: 0.55rem;
    margin: 0 0 -0.275rem -0.275rem;
    border-radius: 50%;
    background: var(--text);
    box-shadow: 0 0 0 1px var(--bg);
    pointer-events: none;
  }
  .dot.custom {
    background: var(--accent);
  }
  .box.dragging {
    border-color: var(--accent);
  }
  .hint {
    font-size: 0.7rem;
    color: var(--text-faint);
    white-space: nowrap;
  }
</style>
