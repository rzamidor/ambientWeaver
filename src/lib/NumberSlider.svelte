<script lang="ts">
  // A number in a box that also slides: drag it to nudge, double-click to type, hold shift for a
  // tenth of the movement. Blender's number fields work this way and they are the reason a fader
  // here does not need a second, separate "type the value" box.
  import {
    decimalsFor,
    dragBy,
    fillFraction,
    formatValue,
    parseTyped,
    snap,
  } from "$lib/slider";

  type Props = {
    value: number;
    min: number;
    max: number;
    /** One step per four pixels, and the smallest value the arrows can reach. */
    step: number;
    unit?: string;
    /** Read aloud and shown in the tooltip: what this number is. */
    label: string;
    /** Extra hint under the tooltip, e.g. what the value does. */
    hint?: string;
    disabled?: boolean;
    /** Called on every change, including each pixel of a drag. Omit to act only on `onCommit`. */
    onInput?: (value: number) => void;
    /** Called when the gesture ends (pointer up, typed value accepted). */
    onCommit?: (value: number) => void;
  };

  let {
    value,
    min,
    max,
    step,
    unit = "",
    label,
    hint,
    disabled = false,
    onInput,
    onCommit,
  }: Props = $props();

  /** The value while a drag or an edit is in flight; the caller's value wins once it is not. */
  let live = $state<number | null>(null);
  let dragging = $state(false);
  let typing = $state(false);
  let text = $state("");

  const shown = $derived(live ?? snap(value, step, min, max));
  const filling = $derived(fillFraction(shown, min, max));
  const display = $derived(formatValue(shown, step, unit));

  let lastX = 0;

  function emit(next: number): void {
    live = next;
    onInput?.(next);
  }

  function onPointerDown(event: PointerEvent): void {
    if (disabled || typing || event.button !== 0) return;
    event.preventDefault();
    event.currentTarget instanceof HTMLElement && event.currentTarget.setPointerCapture(event.pointerId);
    lastX = event.clientX;
    dragging = true;
  }

  function onPointerMove(event: PointerEvent): void {
    if (!dragging) return;
    const dx = event.clientX - lastX;
    if (dx === 0) return;
    lastX = event.clientX;
    // Shift is read on every move, so fine movement can be switched on and off mid-drag without
    // the number jumping: each move is applied to the value the last move produced.
    emit(dragBy(shown, dx, step, min, max, event.shiftKey));
  }

  function endDrag(): void {
    if (!dragging) return;
    dragging = false;
    const settled = live;
    live = null;
    onCommit?.(settled ?? snap(value, step, min, max));
  }

  function beginTyping(): void {
    if (disabled) return;
    typing = true;
    text = shown.toFixed(decimalsFor(step));
  }

  function acceptTyped(): void {
    if (!typing) return;
    const parsed = parseTyped(text, min, max, step);
    typing = false;
    if (parsed === null) return; // unreadable text leaves the value alone
    emit(parsed);
    live = null;
    onCommit?.(parsed);
  }

  function onKeydown(event: KeyboardEvent): void {
    if (disabled) return;
    const by = event.shiftKey ? step / 10 : step;
    let next: number | null = null;
    if (event.key === "ArrowRight" || event.key === "ArrowUp") next = shown + by;
    else if (event.key === "ArrowLeft" || event.key === "ArrowDown") next = shown - by;
    else if (event.key === "Home") next = min;
    else if (event.key === "End") next = max;
    if (next === null) return;
    event.preventDefault();
    const snapped = snap(next, by, min, max);
    emit(snapped);
    onCommit?.(snapped);
  }
</script>

<div
  class="number-slider"
  class:dragging
  class:disabled
  role="slider"
  tabindex={disabled ? -1 : 0}
  aria-label={label}
  aria-valuemin={min}
  aria-valuemax={max}
  aria-valuenow={shown}
  aria-valuetext={display}
  title={hint ? `${label} — ${hint}` : `${label} — drag, double-click to type, shift for fine`}
  onpointerdown={onPointerDown}
  onpointermove={onPointerMove}
  onpointerup={endDrag}
  onpointercancel={endDrag}
  ondblclick={beginTyping}
  onkeydown={onKeydown}
>
  <span class="fill" style:width="{filling * 100}%"></span>
  {#if typing}
    <!-- svelte-ignore a11y_autofocus -->
    <input
      class="typed"
      autofocus
      aria-label={label}
      value={text}
      oninput={(event) => (text = event.currentTarget.value)}
      onblur={acceptTyped}
      onkeydown={(event) => {
        if (event.key === "Enter") acceptTyped();
        if (event.key === "Escape") typing = false;
      }}
    />
  {:else}
    <span class="value">{display}</span>
  {/if}
</div>

<style>
  .number-slider {
    position: relative;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 4.6rem;
    height: 1.5rem;
    padding: 0 0.4rem;
    border: 1px solid var(--border-strong);
    border-radius: 4px;
    background: var(--panel-sunk);
    font-variant-numeric: tabular-nums;
    font-size: 0.8rem;
    cursor: ew-resize;
    overflow: hidden;
    user-select: none;
    touch-action: none;
  }
  .number-slider:hover {
    border-color: var(--accent);
  }
  .number-slider:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .number-slider.dragging {
    border-color: var(--accent);
  }
  .number-slider.disabled {
    cursor: default;
    opacity: 0.5;
  }
  .fill {
    position: absolute;
    inset: 0 auto 0 0;
    background: var(--band-muffle);
    pointer-events: none;
  }
  .value,
  .typed {
    position: relative;
    z-index: 1;
  }
  .number-slider.dragging .value {
    color: var(--accent);
  }
  .typed {
    width: 100%;
    border: none;
    background: transparent;
    color: inherit;
    font: inherit;
    font-variant-numeric: tabular-nums;
    text-align: center;
    outline: none;
  }
</style>
