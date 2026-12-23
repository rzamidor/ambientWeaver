<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import {
    dragTo,
    fadeGain,
    handleFraction,
    markerMs,
    nearestWithin,
    pickHandle,
    startDrag,
    type DragState,
  } from "$lib/fade-drag";
  import { clipFraction } from "$lib/markers";
  import { formatTime } from "$lib/time";
  import type { TrackView } from "$lib/types";

  type Props = {
    track: TrackView;
    /** Peak per bucket, from the engine; null until it arrives. */
    peaks: number[] | null;
    /** Fade times to draw: the lane's own, or the value being dragged in the controls. */
    fadeInMs: number;
    fadeOutMs: number;
    onFadeChange: (fadeInMs: number, fadeOutMs: number) => void;
    /** Clicking or dragging the waveform asks to move the playhead there. */
    onSeek: (seconds: number) => void;
    /** Dragging one of the marker lines. */
    onMarker: (kind: MarkerKind, ms: number) => void;
    /** Where a marker would land while a chip is being dragged over this lane. */
    previewMs?: number | null;
    /** Drag finished: one refresh so the handles land on the polled values straight away. */
    onCommit: () => void;
  };

  let {
    track,
    peaks,
    fadeInMs,
    fadeOutMs,
    onFadeChange,
    onSeek,
    onMarker,
    onCommit,
    previewMs = null,
  }: Props = $props();

  export type MarkerKind =
  | "handover"
  | "duck-out"
  | "duck-in"
  | "muffle"
  | "thin"
  | "volume"
  | "pause"
  | "start"
  | "switchTo";

  /**
   * Canvas colours, taken from the theme's CSS variables.
   *
   * A `<canvas>` cannot inherit CSS, so the palette is read from the document and re-read whenever
   * the desktop switches between light and dark: `themeVersion` is what the paint keys watch.
   */
  type Palette = {
    background: string;
    fill: string;
    grid: string;
    hover: string;
    bandHandover: string;
    bandDuck: string;
    bandDuckSpan: string;
    bandMuffle: string;
    bandThin: string;
    bandDuckIn: string;
    duckIn: string;
    handle: string;
    handover: string;
    duck: string;
    muffle: string;
    thin: string;
    volume: string;
    pause: string;
    start: string;
    bandVolume: string;
    bandPause: string;
    bandStart: string;
    bandWait: string;
    wait: string;
    switchTo: string;
    ring: string;
    accent: string;
    playhead: string;
  };

  /**
   * The palette the canvas paints with, read from the theme's variables.
   *
   * A `<canvas>` cannot inherit CSS, so the values are read once per theme change rather than per
   * frame; the fallbacks only matter if the stylesheet failed to load.
   */
  function readPalette(): Palette {
    const style = getComputedStyle(document.documentElement);
    const read = (name: string, fallback: string) => style.getPropertyValue(name).trim() || fallback;
    return {
      background: read("--wave-bg", "#0f1115"),
      fill: read("--wave-fill", "#46628f"),
      grid: read("--border", "#262a31"),
      hover: read("--wave-hover", "rgba(110, 168, 254, 0.16)"),
      bandHandover: read("--band-handover", "rgba(244, 211, 94, 0.16)"),
      bandDuck: read("--band-duck", "rgba(248, 113, 113, 0.22)"),
      bandDuckSpan: read("--band-duck-span", "rgba(248, 113, 113, 0.12)"),
      bandMuffle: read("--band-muffle", "rgba(110, 168, 254, 0.22)"),
      bandThin: read("--band-thin", "rgba(34, 211, 238, 0.2)"),
      bandDuckIn: read("--band-duck-in", "rgba(61, 220, 132, 0.22)"),
      duckIn: read("--node-duck", "#ff9e64"),
      handle: read("--border-dashed", "#3c4450"),
      handover: read("--node-handover", "#f4d35e"),
      duck: read("--node-duck", "#ff9e64"),
      muffle: read("--node-muffle", "#6ea8fe"),
      thin: read("--node-thin", "#22d3ee"),
      volume: read("--node-volume", "#b388ff"),
      pause: read("--node-pause", "#f87171"),
      start: read("--node-start", "#3ddc84"),
      bandVolume: read("--band-volume", "rgba(179, 136, 255, 0.2)"),
      bandPause: read("--band-pause", "rgba(248, 113, 113, 0.18)"),
      bandStart: read("--band-start", "rgba(61, 220, 132, 0.16)"),
      bandWait: read("--band-wait", "rgba(154, 160, 166, 0.14)"),
      wait: read("--node-wait", "#9aa0a6"),
      switchTo: read("--node-switch", "#f472b6"),
      ring: read("--text", "#e8eaed"),
      accent: read("--accent", "#6ea8fe"),
      playhead: read("--text", "#e8eaed"),
    };
  }

  /** Bumped when the desktop flips scheme, so every paint key (and the cached layer) refreshes. */
  let themeVersion = $state(0);
  let palette = $state<Palette>(readPalette());

  onMount(() => {
    const query = window.matchMedia("(prefers-color-scheme: light)");
    const flip = () => {
      palette = readPalette();
      themeVersion += 1;
    };
    flip();
    query.addEventListener("change", flip);
    return () => query.removeEventListener("change", flip);
  });

  // Tall enough for ten rows (the last sits at y=78) with room for its grip.
  const HEIGHT = 88;
  const HANDLE_RADIUS = 5;
  /**
   * One drawing row per node kind, so eight lines never overlap a waveform.
   *
   * The painter draws each kind on its row and the hit test reads the same table, because the row
   * is the only thing that tells two nodes at the same instant apart.
   */
  const ROWS: Record<string, number> = {
    muffle: 6,
    thin: 15,
    wait: 24,
    handover: 33,
    volume: 42,
    "duck-out": 51,
    "duck-in": 51,
    pause: 60,
    start: 69,
    switchTo: 78,
  };

  let canvas = $state<HTMLCanvasElement | null>(null);
  let width = $state(0);
  let drag = $state<DragState | null>(null);
  /** True while the pointer is dragging the playhead rather than a fade handle. */
  let seeking = $state(false);
  /** Marker being dragged, if any. */
  let movingMarker = $state<MarkerKind | null>(null);
  /** Time under the pointer, shown once the pointer rests so it does not flicker while scrubbing. */
  let tip = $state<{ left: number; top: number; seconds: number } | null>(null);
  let tipTimer: ReturnType<typeof setTimeout> | undefined;
  const TIP_DELAY_MS = 600;
  let hovered = $state<"in" | "out" | null>(null);
  /** Clip and ramps, redrawn only when they change rather than on every playhead step. */
  let layer = $state<HTMLCanvasElement | null>(null);
  // The view object is replaced on every poll, so an effect that reads it re-runs even when the
  // values are identical. These compare the actual inputs instead of the object identity.
  let layerKey = "";
  let layerPeaks: number[] | null = null;
  let layerVersion = 0;
  let drawnKey = "";

  const durationMs = $derived(Math.max(0, track.duration_s * 1000));
  const shownIn = $derived(drag ? drag.fadeInMs : fadeInMs);
  const shownOut = $derived(drag ? drag.fadeOutMs : fadeOutMs);
  // A preset or an agent can leave fades longer than the clip; draw what the engine will really
  // do, which is cut off where the clip ends.
  const drawnIn = $derived(Math.min(shownIn, durationMs));
  const drawnOut = $derived(Math.min(shownOut, durationMs));
  /**
   * Where the clip fades are *heard*.
   *
   * The engine measures them from where the lane starts playing and towards where it stops, so the
   * picture follows the same two points: a lane whose ladder starts it at 1:00 fades in at 1:00, and
   * one with `pause at 3:00` has finished fading out by 3:00. Without a node they are the clip's own
   * ends, which is every lane that has neither. Transport nodes are drawn on this same "when it
   * happens" axis — that is what their bands already were.
   *
   * The start point comes from the resolved `start_at_ms`, not from the ladder's first row: a start
   * node below a `wait` still starts the lane at its own time, so reading row 0 drew the ramp (and
   * hit-tested its handle) where the sound does not fade in.
   */
  const entryMs = $derived(track.start_at_ms > 0 ? Math.min(track.start_at_ms, durationMs) : 0);
  const stopMs = $derived(
    track.pause_at_ms > 0 ? Math.min(track.pause_at_ms, durationMs) : durationMs,
  );

  // The canvas is as wide as the lane; measure instead of assuming.
  $effect(() => {
    const element = canvas;
    if (!element) return;
    const observer = new ResizeObserver(() => {
      width = element.clientWidth;
    });
    observer.observe(element);
    width = element.clientWidth;
    return () => observer.disconnect();
  });

  // Static layer: the clip and the fade ramps it will follow.
  $effect(() => {
    const envelope = peaks;
    const size = width;
    const total = durationMs;
    const curve = track.curve;
    const amount = track.curve_amount;
    const fadeIn = drawnIn;
    const fadeOut = drawnOut;
    const duckFrom = track.duck_out_ms;
    const duckTo = track.duck_in_ms;
    const duckLen = track.duck_len_ms;
    const scale = window.devicePixelRatio || 1;
    if (!(size > 0)) {
      layer = null;
      return;
    }

    const key = `${themeVersion}|${size}|${scale}|${total}|${curve}|${amount}|${fadeIn}|${fadeOut}|${duckFrom}|${duckTo}|${duckLen}|${track.handover_at_ms}|${track.handover_len_ms}|${track.muffle_at_ms}|${track.muffle_len_ms}|${track.muffle_fade_in_ms}|${track.muffle_fade_out_ms}` +
      `|${track.thin_at_ms}|${track.thin_len_ms}|${track.thin_fade_in_ms}|${track.thin_fade_out_ms}|${track.volume_at_ms}|${track.volume_fade_ms}` +
      `|${track.pause_at_ms}|${track.pause_fade_ms}|${track.start_at_ms}|${track.start_fade_ms}|${entryMs}|${stopMs}` +
      `|${track.wait_spans.map(([from, to]) => `${from}-${to}`).join(",")}`;
    if (layer && key === layerKey && envelope === layerPeaks) return;

    const built = document.createElement("canvas");
    built.width = Math.max(1, Math.round(size * scale));
    built.height = Math.round(HEIGHT * scale);
    const context = built.getContext("2d");
    if (!context) return;
    context.setTransform(scale, 0, 0, scale, 0, 0);

    const middle = HEIGHT / 2;
    context.fillStyle = palette.background;
    context.fillRect(0, 0, size, HEIGHT);

    // Waveform: one bar per pixel column, taking the loudest bucket it covers.
    if (envelope && envelope.length > 0) {
      context.fillStyle = palette.fill;
      for (let x = 0; x < size; x += 1) {
        const from = Math.floor((x / size) * envelope.length);
        const to = Math.max(from + 1, Math.floor(((x + 1) / size) * envelope.length));
        let peak = 0;
        for (let index = from; index < to && index < envelope.length; index += 1) {
          peak = Math.max(peak, envelope[index]);
        }
        const height = Math.max(1, Math.min(1, peak) * (HEIGHT - 6));
        context.fillRect(x, middle - height / 2, 1, height);
      }
    } else {
      context.strokeStyle = palette.grid;
      context.beginPath();
      context.moveTo(0, middle);
      context.lineTo(size, middle);
      context.stroke();
    }

    if (total > 0) {
      // Fade ramps, shaped by the same curve maths the engine mixes with, filled as the region
      // that survives each fade — drawn where they are heard: from the lane's entry point (a
      // `start at` node) and towards where it stops (a `pause at` node).
      const fadeInPx = (fadeIn / total) * size;
      const fadeOutPx = (fadeOut / total) * size;
      const from = (Math.min(entryMs, total) / total) * size;
      const until = (Math.min(stopMs, total) / total) * size;
      context.fillStyle = palette.hover;
      context.beginPath();
      context.moveTo(from, HEIGHT);
      const steps = 48;
      for (let step = 0; step <= steps; step += 1) {
        context.lineTo(
          from + fadeInPx * (step / steps),
          HEIGHT - fadeGain(curve, step / steps, amount) * HEIGHT,
        );
      }
      context.lineTo(until - fadeOutPx, 0);
      for (let step = 0; step <= steps; step += 1) {
        const gain = fadeGain(curve, 1 - step / steps, amount);
        context.lineTo(until - fadeOutPx + fadeOutPx * (step / steps), HEIGHT - gain * HEIGHT);
      }
      context.closePath();
      context.fill();
    }

    // "over N s" lifted onto the track: the crossfade window and the two duck ramps.
    const band = (fromMs: number, toMs: number, fill: string) => {
      if (!(total > 0) || !(fromMs > 0) || toMs <= fromMs) return;
      const from = (Math.min(fromMs, total) / total) * size;
      const to = (Math.min(toMs, total) / total) * size;
      context.fillStyle = fill;
      context.fillRect(from, 0, Math.max(1, to - from), HEIGHT);
    };
    band(
      track.handover_at_ms,
      track.handover_at_ms + track.handover_len_ms,
      palette.bandHandover,
    );
    band(track.duck_out_ms, track.duck_out_ms + track.duck_len_ms, palette.bandDuck);
    band(track.duck_in_ms, track.duck_in_ms + track.duck_len_ms, palette.bandDuckIn);
    /// A section band whose shade follows the section's own edges: transparent at the section's
    /// start, solid once the fade-in is done, solid until the fade-out begins, transparent at its
    /// end. The built-in edge (0 in the node) is drawn as a short ramp so the shape still reads.
    const section = (
      fromMs: number,
      lenMs: number,
      fadeInMs: number,
      fadeOutMs: number,
      fill: string,
    ) => {
      if (!(total > 0) || !(fromMs > 0) || !(lenMs > 0)) return;
      const from = (Math.min(fromMs, total) / total) * size;
      const to = (Math.min(fromMs + lenMs, total) / total) * size;
      if (to - from < 1) return;
      const edge = (ms: number) =>
        ms > 0 ? (Math.min(ms, lenMs) / total) * size : Math.min(12, (to - from) / 3);
      const fadeIn = edge(fadeInMs);
      const fadeOut = edge(fadeOutMs);
      const gradient = context.createLinearGradient(from, 0, to, 0);
      gradient.addColorStop(0, "transparent");
      gradient.addColorStop(Math.min(0.49, fadeIn / (to - from)), fill);
      gradient.addColorStop(Math.max(0.51, 1 - fadeOut / (to - from)), fill);
      gradient.addColorStop(1, "transparent");
      context.fillStyle = gradient;
      context.fillRect(from, 0, Math.max(1, to - from), HEIGHT);

      // …and the shape itself, as a line: up over the fade-in, flat while the section is closed,
      // down over the fade-out. The gradient alone read as "there is a band here"; this says how
      // it arrives and leaves, which is what the two edge fields are for.
      context.strokeStyle = fill.replace(/[\d.]+\)$/, "0.85)");
      context.lineWidth = Math.max(1, scale);
      context.beginPath();
      context.moveTo(from, HEIGHT);
      context.lineTo(from + fadeIn, 0);
      context.lineTo(to - fadeOut, 0);
      context.lineTo(to, HEIGHT);
      context.stroke();
    };

    // The muffle and the thin are sections with their own edges: the band is drawn as a gradient
    // that fades in over the node's fade-in and out over its fade-out, so the shade shows how the
    // effect arrives and leaves rather than only that it is there.
    section(
      track.muffle_at_ms,
      track.muffle_len_ms,
      track.muffle_fade_in_ms,
      track.muffle_fade_out_ms,
      palette.bandMuffle,
    );
    section(
      track.thin_at_ms,
      track.thin_len_ms,
      track.thin_fade_in_ms,
      track.thin_fade_out_ms,
      palette.bandThin,
    );
    // A volume move, and the fades of a pause or a start, are spans rather than instants.
    band(track.volume_at_ms, track.volume_at_ms + track.volume_fade_ms, palette.bandVolume);
    band(track.pause_at_ms, track.pause_at_ms + track.pause_fade_ms, palette.bandPause);
    band(track.start_at_ms, track.start_at_ms + track.start_fade_ms, palette.bandStart);
    // Waits make gaps: draw each span the ladder resolved.
    for (const [from, to] of track.wait_spans) {
      band(from, to, palette.bandWait);
    }

    // Tint the stretch the duck takes away, so the region reads at a glance.
    if (total > 0 && duckFrom > 0 && duckTo > duckFrom) {
      const from = (Math.min(duckFrom, total) / total) * size;
      const to = (Math.min(duckTo, total) / total) * size;
      context.fillStyle = palette.bandDuckSpan;
      context.fillRect(from, 0, to - from, HEIGHT);
    }

    layer = built;
    layerKey = key;
    layerPeaks = envelope;
    // Whatever the layer now holds (clip, ramps, curve, bands) has to reach the screen even when
    // nothing else moved, so the version is part of the paint key.
    layerVersion += 1;
  });

  // Per-poll work: blit the layer, then the two handles and the playhead.
  $effect(() => {
    const element = canvas;
    const built = layer;
    const size = width;
    const total = durationMs;
    const position = track.position_s;
    const active = drag?.side ?? hovered;
    if (!element || !built || !(size > 0)) return;

    // Nothing to do when the layer, the handles and the playhead column are all unchanged.
    const scale = window.devicePixelRatio || 1;
    const pixels = Math.max(1, Math.round(size * scale));
    const column = total > 0 ? Math.round(Math.min(1, (position * 1000) / total) * size) : 0;
    const key = `${layerVersion}|${themeVersion}|${pixels}|${built.width}|${active ?? ""}|${column}|${movingMarker ?? ""}|${markers.handover}|${markers.duckOut}|${markers.duckIn}|${markers.muffle}|${markers.thin}|${markers.volume}|${markers.pause}|${markers.start}|${markers.wait}|${markers.switchTo}|${previewMs ?? ""}`;
    if (key === drawnKey) return;
    drawnKey = key;

    if (element.width !== pixels || element.height !== built.height) {
      element.width = pixels;
      element.height = built.height;
    }
    const context = element.getContext("2d");
    if (!context) return;
    context.setTransform(1, 0, 0, 1, 0, 0);
    context.clearRect(0, 0, element.width, element.height);
    context.drawImage(built, 0, 0);
    if (!(total > 0)) return;

    for (const side of ["in", "out"] as const) {
      const ms = side === "in" ? drawnIn : drawnOut;
      const x = handleFraction(ms, side, total, entryMs, stopMs) * size;
      const lit = active === side;
      context.strokeStyle = lit ? palette.accent : palette.handle;
      context.beginPath();
      context.moveTo(x, 0);
      context.lineTo(x, HEIGHT);
      context.stroke();
      context.fillStyle = lit ? palette.accent : palette.handle;
      context.beginPath();
      context.arc(x, HANDLE_RADIUS + 1, HANDLE_RADIUS, 0, Math.PI * 2);
      context.fill();
    }

    // Marker lines, one row per kind so seven kinds never hide each other: section filters at the
    // top, then the crossfade, the volume move and the duck, with the transport nodes at the
    // bottom. A `wait` has no line of its own — its gap is drawn as a band.
    const COLOURS: Record<string, string> = {
      muffle: palette.muffle,
      thin: palette.thin,
      handover: palette.handover,
      volume: palette.volume,
      "duck-out": palette.duck,
      "duck-in": palette.duckIn,
      pause: palette.pause,
      start: palette.start,
      wait: palette.wait,
      switchTo: palette.switchTo,
    };
    for (const [kind, x] of [
      ["handover", markers.handover],
      ["duck-out", markers.duckOut],
      ["duck-in", markers.duckIn],
      ["muffle", markers.muffle],
      ["thin", markers.thin],
      ["volume", markers.volume],
      ["pause", markers.pause],
      ["start", markers.start],
      ["wait", markers.wait],
      ["switchTo", markers.switchTo],
    ] as const) {
      if (x === null) continue;
      const active = movingMarker === kind;
      const colour = COLOURS[kind] ?? palette.accent;
      context.strokeStyle = colour;
      context.globalAlpha = active ? 1 : 0.7;
      context.setLineDash(kind === "handover" ? [4, 3] : kind === "muffle" ? [2, 2] : []);
      context.beginPath();
      context.moveTo(x, 0);
      context.lineTo(x, HEIGHT);
      context.stroke();
      context.setLineDash([]);
      context.globalAlpha = 1;
      // A grip you can see: a diamond with a contrasting ring, so any of the eight node lines reads
      // as something to grab even over a busy waveform.
      const size = active ? HANDLE_RADIUS + 1 : HANDLE_RADIUS;
      context.save();
      context.translate(x, ROWS[kind] ?? HEIGHT / 2);
      context.rotate(Math.PI / 4);
      context.fillStyle = colour;
      context.fillRect(-size, -size, size * 2, size * 2);
      context.strokeStyle = palette.ring;
      context.lineWidth = 1;
      context.strokeRect(-size, -size, size * 2, size * 2);
      context.restore();
    }

    // Ghost line for a marker being dragged in from the controls.
    if (previewMs !== null && total > 0) {
      const ghost = (Math.min(previewMs, total) / total) * size;
      context.strokeStyle = palette.accent;
      context.setLineDash([2, 4]);
      context.beginPath();
      context.moveTo(ghost, 0);
      context.lineTo(ghost, HEIGHT);
      context.stroke();
      context.setLineDash([]);
    }

    const played = Math.min(1, Math.max(0, (position * 1000) / total));
    context.strokeStyle = palette.playhead;
    context.beginPath();
    context.moveTo(played * size, 0);
    context.lineTo(played * size, HEIGHT);
    context.stroke();
  });

  /** Marker positions in the same units the drawing uses, plus the ducked region between them. */
  const markers = $derived.by(() => {
    const total = durationMs;
    const at = (ms: number) => (ms > 0 && total > 0 ? (Math.min(ms, total) / total) * width : null);
    return {
      handover: at(track.handover_at_ms),
      duckOut: at(track.duck_out_ms),
      duckIn: at(track.duck_in_ms),
      muffle: at(track.muffle_at_ms),
      thin: at(track.thin_at_ms),
      volume: at(track.volume_at_ms),
      pause: at(track.pause_at_ms),
      start: at(track.start_at_ms),
      wait: at(track.wait_spans[0]?.[0] ?? 0),
      switchTo: at(track.switch_at_ms),
    };
  });

  /** Where the pointer is over the clip, in lane pixels and clip seconds. */
  function pointerAt(event: PointerEvent): { left: number; top: number; seconds: number } {
    const element = canvas;
    if (!element) return { left: 0, top: 0, seconds: 0 };
    const bounds = element.getBoundingClientRect();
    const inside = Math.min(bounds.width, Math.max(0, event.clientX - bounds.left));
    return {
      left: inside,
      top: Math.min(HEIGHT, Math.max(0, event.clientY - bounds.top)),
      seconds: (inside / Math.max(1, bounds.width)) * (durationMs / 1000),
    };
  }

  /** Show the readout once the pointer has rested; while it is out, follow the pointer. */
  function offerTip(event: PointerEvent): void {
    if (!(durationMs > 0)) {
      hideTip();
      return;
    }
    const at = pointerAt(event);
    const engaged = drag !== null || seeking || movingMarker !== null;
    if (engaged || tip) {
      // Already reading it, or deliberately placing something: follow the pointer with no delay.
      tip = at;
      return;
    }
    clearTimeout(tipTimer);
    tipTimer = setTimeout(() => {
      tip = at;
    }, TIP_DELAY_MS);
  }

  // A chip being dragged in from the controls shows its landing time too, next to the ghost line.
  $effect(() => {
    if (previewMs === null || !(durationMs > 0)) return;
    tip = {
      left: (Math.min(previewMs, durationMs) / durationMs) * width,
      top: HEIGHT / 2,
      seconds: previewMs / 1000,
    };
  });

  function hideTip(): void {
    clearTimeout(tipTimer);
    tip = null;
  }

  function pointerFraction(event: PointerEvent): number {
    // One implementation of "where across the clip is this pointer", shared with the ladder.
    return clipFraction(canvas, event.clientX) ?? 0;
  }

  /** Where the pointer sits vertically, in the same pixels `ROWS` is written in. */
  function pointerRow(event: PointerEvent): number | undefined {
    const bounds = canvas?.getBoundingClientRect();
    if (!bounds) return undefined;
    return event.clientY - bounds.top;
  }

  function grab(event: PointerEvent): void {
    if (!(durationMs > 0)) return;
    const side = pickHandle(
      pointerFraction(event) * width,
      width,
      fadeInMs,
      fadeOutMs,
      durationMs,
      14,
      entryMs,
      stopMs,
    );
    const x = pointerFraction(event) * width;
    const marker = nearestWithin(
      x,
      ([
        ["handover", markers.handover],
        ["duck-out", markers.duckOut],
        ["duck-in", markers.duckIn],
        ["muffle", markers.muffle],
        ["thin", markers.thin],
        ["volume", markers.volume],
        ["pause", markers.pause],
        ["start", markers.start],
        ["wait", markers.wait],
        ["switchTo", markers.switchTo],
      ] as const)
        .filter(([, at]) => at !== null)
        // The row is what tells two nodes at the same instant apart.
        .map(([id, at]) => ({ id, x: at as number, row: ROWS[id] })),
      undefined,
      pointerRow(event),
    );
    if (!side && marker) {
      movingMarker = marker as MarkerKind;
      onMarker(movingMarker, markerMs(pointerFraction(event), durationMs));
    } else if (!side) {
      // Not near anything: the press is a seek, and dragging keeps moving it.
      seeking = true;
      onSeek(pointerFraction(event) * (durationMs / 1000));
    } else {
      event.preventDefault();
      // Read the lane's fades here, before the drag echo takes over.
      drag = startDrag(side, fadeInMs, fadeOutMs, entryMs, stopMs);
    }
    try {
      canvas?.setPointerCapture(event.pointerId);
    } catch {
      // Synthetic events carry no active pointer; the window listeners below still work.
    }
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", stop);
    window.addEventListener("pointercancel", stop);
  }

  function move(event: PointerEvent): void {
    if (movingMarker || seeking) tip = pointerAt(event);
    if (drag) {
      drag = dragTo(drag, pointerFraction(event), durationMs);
      onFadeChange(Math.round(drag.fadeInMs), Math.round(drag.fadeOutMs));
    } else if (movingMarker) {
      onMarker(movingMarker, markerMs(pointerFraction(event), durationMs));
    } else if (seeking) {
      onSeek(pointerFraction(event) * (durationMs / 1000));
    }
  }

  function stop(): void {
    const finished = drag !== null || seeking || movingMarker !== null;
    hideTip();
    window.removeEventListener("pointermove", move);
    window.removeEventListener("pointerup", stop);
    window.removeEventListener("pointercancel", stop);
    drag = null;
    seeking = false;
    movingMarker = null;
    if (finished) onCommit();
  }

  // A lane can vanish mid-drag (an agent clears it, a preset loads). The window listeners must
  // not outlive the component, or later mouse moves keep writing fade times to this slot.
  onDestroy(stop);

  function trackHover(event: PointerEvent): void {
    if (drag || !(durationMs > 0)) {
      hovered = null;
      return;
    }
    // The same arguments `grab` passes: a lane with a `start at` or `pause at` node draws its
    // handles where it is heard, so the hover must measure there too or the cursor never lands on
    // the handle it is over.
    hovered = pickHandle(
      pointerFraction(event) * width,
      width,
      shownIn,
      shownOut,
      durationMs,
      14,
      entryMs,
      stopMs,
    );
  }

  const summary = $derived(
    `waveform, fade in ${(shownIn / 1000).toFixed(1)}s, fade out ${(shownOut / 1000).toFixed(1)}s`,
  );
</script>

<div class="wave">
  <canvas
    bind:this={canvas}
    class:grabbing={drag !== null || seeking || movingMarker !== null}
    class:grabbable={hovered !== null}
    height={HEIGHT}
    aria-label={summary}
    onpointerdown={(event) => grab(event)}
    onpointermove={(event) => {
      trackHover(event);
      offerTip(event);
    }}
    onpointerleave={() => {
      hovered = null;
      hideTip();
    }}
  ></canvas>

  {#if tip}
    <span
      class="time-tip"
      class:flip={tip.left > width - 70}
      style={`left: ${tip.left}px; top: ${tip.top}px`}>{formatTime(tip.seconds)}</span
    >
  {/if}
</div>

<style>
  .wave {
    position: relative;
  }

  .time-tip {
    position: absolute;
    transform: translate(10px, -50%);
    padding: 0.05rem 0.3rem;
    background: var(--border);
    border: 1px solid var(--border-dashed);
    border-radius: 4px;
    color: var(--text);
    font-size: 0.7rem;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
    pointer-events: none;
    z-index: 2;
  }

  .time-tip.flip {
    transform: translate(-110%, -50%);
  }

  canvas {
    display: block;
    cursor: pointer;
    width: 100%;
    height: 68px;
    margin-top: 0.4rem;
    border: 1px solid var(--border);
    border-radius: 6px;
    touch-action: none;
  }

  canvas.grabbable {
    cursor: ew-resize;
  }

  canvas.grabbing {
    cursor: grabbing;
  }
</style>
