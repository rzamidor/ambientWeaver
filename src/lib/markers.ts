// The marker ladder's rules, kept out of the component so `node --test` can reach them.
//
// A lane's ladder is a list of nodes; the top one owns a time and every node below it follows the
// rung above (THEN = when that one ends, AND = together with it). Nothing here talks to the engine:
// the callers pass a chain in and get the next chain out.

import type { MarkerKind, MarkerRelation, MarkerSpec, TrackView } from "./types";

/** Every node the `+` menu offers, in the order it offers them. */
export const MARKER_KINDS: MarkerKind[] = [
  "Duck",
  "Muffle",
  "Thin",
  "Volume",
  "Handover",
  "Wait",
  "Pause",
  "Start",
  "SwitchTo",
];

/** Kinds a lane may hold only one of. Waits are spacing, so they may repeat. */
export const UNIQUE_KINDS: MarkerKind[] = [
  "Duck",
  "Muffle",
  "Thin",
  "Volume",
  "Handover",
  "Pause",
  "Start",
  "SwitchTo",
];

/** Node kinds that move the transport rather than shape the sound. */
export const TRANSPORT_KINDS: MarkerKind[] = ["Pause", "Start"];

/**
 * One line about what a node does, shown on hover.
 *
 * A tooltip is the only place a new user can learn the difference between `thin` and `muffle`
 * without reading the manual, so each line says what happens to the sound, not what the node is
 * called.
 */
export const KIND_HELP: Record<MarkerKind, string> = {
  Duck:
    "quiets this lane for a while, then brings it back — a swell of rain under a conversation",
  Muffle:
    "drops the top end so the lane sounds like it is behind a wall, then opens up again",
  Thin: "removes the low end — a bass bed turned into a thin hiss",
  Volume: "moves this lane's fader to another level over a set time, and leaves it there",
  Handover:
    "hands the mix over to another lane and fades this one out — a crossfade between two lanes",
  Wait: "a buffer: it stops this track for that long — at the top of the ladder it delays the whole track, lower down it only spaces out the nodes under it",
  Pause: "stops this lane at a point and fades it out on the way",
  Start: "starts this lane at a point, ramping up so it does not click",
  SwitchTo: "jumps this lane's playlist to another entry, which then keeps playing in order",
};

export function kindLabel(kind: MarkerKind): string {
  switch (kind) {
    case "Pause":
      return "pause at";
    case "Start":
      return "start at";
    case "SwitchTo":
      return "switch to";
    default:
      return kind.toLowerCase();
  }
}

/** A fresh node of `kind`, with durations that do something audible straight away. */
export function newMarker(kind: MarkerKind, relation: MarkerRelation, atMs = 0): MarkerSpec {
  const lenMs =
    kind === "Duck"
      ? 5_000
      : kind === "Muffle"
        ? 10_000
        : kind === "Wait"
          ? 5_000
          : kind === "Thin"
            ? 6_000
            : kind === "Volume"
              ? 1_000
              : kind === "Pause"
                ? 1_500
                : kind === "Start"
                  ? 1_000
                  : 3_000;
  return {
    kind,
    relation,
    at_ms: atMs,
    // A section arrives and leaves over a curve edge; these are the node's own, and 0 means "use
    // the built-in one", which is what a preset written before they existed carries.
    fade_in_ms: kind === "Muffle" || kind === "Thin" ? 500 : 0,
    fade_out_ms: kind === "Muffle" || kind === "Thin" ? 500 : 0,
    wait_ms: 2_000,
    len_ms: lenMs,
    ramp_ms: kind === "Duck" ? 1_000 : 0,
    amount: kind === "Muffle" || kind === "Thin" ? 0.6 : 0,
    target: null,
    entry: kind === "SwitchTo" ? 0 : null,
    db: kind === "Volume" ? -6 : 0,
  };
}

/**
 * The invariant every write has to satisfy: the top node anchors a time, everything below it
 * follows its rung. A preset written before this rule may carry an absolute node lower down; it
 * becomes THEN the first time the ladder is edited.
 */
export function normalizeChain(markers: MarkerSpec[]): MarkerSpec[] {
  return markers.map((marker, index) => {
    if (index === 0) return { ...marker, relation: "At" as MarkerRelation };
    if (marker.relation === "At") return { ...marker, relation: "Then" as MarkerRelation };
    return marker;
  });
}

/**
 * What the lane already is, so a new node starts from here rather than from zero.
 *
 * Every field is a way a fresh node used to be wrong: a `handover` anchored at 0:00 handed the mix
 * over the instant it was added, a `switch to` reset the playlist to its first track, and a
 * `volume` jumped the lane to −6 dB whatever it was doing.
 */
export type LadderContext = {
  /** The lane's playhead, in clip milliseconds. */
  atMs: number;
  /** The clip's length, to keep the new node inside it. */
  durationMs: number;
  /** The lane's gain now, in dB. */
  gainDb: number;
  /** The playlist entry playing now, or 0 when none is. */
  playlistIndex: number;
  /** How many entries the lane's playlist has (0 when it has no folder). */
  playlistLen: number;
};

/** Add a node, or explain why it cannot be added (one per kind, except waits). */
export function addNode(
  markers: MarkerSpec[],
  kind: MarkerKind,
  context: LadderContext,
): { markers: MarkerSpec[] } | { error: string } {
  if (UNIQUE_KINDS.includes(kind) && markers.some((marker) => marker.kind === kind)) {
    return { error: `this lane already has a ${kindLabel(kind)}; remove it first` };
  }
  const relation: MarkerRelation = markers.length > 0 ? "Then" : "At";
  const atMs = Math.min(Math.max(0, context.atMs), Math.max(0, context.durationMs));
  const fresh = newMarker(kind, relation, Math.round(atMs));
  return {
    markers: normalizeChain([
      ...markers,
      {
        ...fresh,
        // A `switch to` means "skip ahead"; landing back on the current entry would re-start it.
        entry:
          kind === "SwitchTo" && context.playlistLen > 1
            ? (context.playlistIndex + 1) % context.playlistLen
            : fresh.entry,
        // A `volume` node moves from where the lane is, not from an arbitrary −6 dB.
        db: kind === "Volume" ? Math.round(context.gainDb * 10) / 10 : fresh.db,
      },
    ]),
  };
}

/** Remove the node at `index`. */
export function removeNode(markers: MarkerSpec[], index: number): MarkerSpec[] {
  return normalizeChain(markers.filter((_, at) => at !== index));
}

/** Change one node's fields. */
export function patchNode(
  markers: MarkerSpec[],
  index: number,
  patch: Partial<MarkerSpec>,
): MarkerSpec[] {
  return normalizeChain(
    markers.map((marker, at) => (at === index ? { ...marker, ...patch } : marker)),
  );
}

/**
 * Move a node to another rung of the ladder.
 *
 * The order is the schedule, so dragging a row is how you re-time it. Relations travel with their
 * node and `normalizeChain` repairs the top.
 */
export function moveNode(markers: MarkerSpec[], from: number, to: number): MarkerSpec[] {
  if (from === to || from < 0 || from >= markers.length || to < 0 || to >= markers.length) {
    return markers;
  }
  const moved = [...markers];
  const [node] = moved.splice(from, 1);
  moved.splice(to, 0, node);
  return normalizeChain(moved);
}

/** Put a node on top, anchoring it at `atMs` — what dropping a chip on the waveform means. */
export function anchorOnTop(markers: MarkerSpec[], kind: MarkerKind, atMs: number): MarkerSpec[] {
  const index = markers.findIndex((marker) => marker.kind === kind);
  if (index < 0) return normalizeChain([newMarker(kind, "At", atMs), ...markers]);
  if (index > 0) return markers; // only the top node owns a time; callers report this
  return patchNode(markers, 0, { at_ms: atMs });
}

/** The node that owns the time, i.e. the one a drag can re-time. */
export function ownsTime(markers: MarkerSpec[], kind: MarkerKind): boolean {
  return markers.findIndex((marker) => marker.kind === kind) === 0;
}

/**
 * When each node lands, in milliseconds, one entry per row of the ladder.
 *
 * Index-aligned rather than keyed by kind, because a lane may hold several waits. The top node uses
 * its own time; a wait uses the span the engine resolved for it (waits have no atomics of their
 * own, so `TrackView.wait_spans` is the only place their time exists); everything else uses the
 * resolved field of its kind.
 */
export function landingTimes(track: TrackView): number[] {
  let waitIndex = 0;
  return track.markers.map((marker, index) => {
    // The counter advances for every wait, including a top one, or the rows would read each
    // other's spans.
    const span = marker.kind === "Wait" ? (track.wait_spans[waitIndex++] ?? null) : null;
    if (index === 0) return marker.at_ms;
    if (span) return span[0];
    return resolvedField(track, marker.kind);
  });
}

/** Where a kind's node landed, as the engine reports it. */
function resolvedField(track: TrackView, kind: MarkerKind): number {
  switch (kind) {
    case "Duck":
      return track.duck_out_ms;
    case "Handover":
      return track.handover_at_ms;
    case "Muffle":
      return track.muffle_at_ms;
    case "Thin":
      return track.thin_at_ms;
    case "Volume":
      return track.volume_at_ms;
    case "Pause":
      return track.pause_at_ms;
    case "Start":
      return track.start_at_ms;
    case "SwitchTo":
      return track.switch_at_ms;
    default:
      return 0;
  }
}

/**
 * The part of a canvas the timeline maths needs.
 *
 * Typed this way so a test can pass a plain object: `node --test` has no DOM, and the arithmetic is
 * the part worth testing, not the browser.
 */
export type Timeline = {
  getBoundingClientRect(): {
    left: number;
    top: number;
    right: number;
    bottom: number;
    width: number;
    height: number;
  };
};

/** Where a pointer at `x` sits across the clip, 0…1, or null when nothing is measured. */
export function clipFraction(timeline: Timeline | null | undefined, x: number): number | null {
  if (!timeline) return null;
  const bounds = timeline.getBoundingClientRect();
  if (!(bounds.width > 0)) return null;
  return Math.min(1, Math.max(0, (x - bounds.left) / bounds.width));
}

/**
 * Where a pointer lands in the clip, in milliseconds, or null when it is not on the timeline.
 *
 * The vertical `slack` lets a drop start just above or below the waveform — a node being dragged in
 * from the ladder should not fall on the floor because the pointer is a few pixels off.
 */
export function clipMsAt(
  timeline: Timeline | null | undefined,
  x: number,
  y: number,
  durationMs: number,
  slack = 18,
): number | null {
  if (!timeline || !(durationMs > 0)) return null;
  const bounds = timeline.getBoundingClientRect();
  const inside =
    x >= bounds.left &&
    x <= bounds.right &&
    y >= bounds.top - slack &&
    y <= bounds.bottom + slack;
  if (!inside) return null;
  const fraction = clipFraction(timeline, x);
  return fraction === null ? null : fraction * durationMs;
}
