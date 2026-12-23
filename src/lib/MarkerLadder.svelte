<script lang="ts">
  import { onDestroy } from "svelte";

  import { api } from "$lib/api";
  import NumberSlider from "$lib/NumberSlider.svelte";
  import {
    KIND_HELP,
    MARKER_KINDS,
    addNode,
    clipMsAt,
    kindLabel,
    landingTimes,
    moveNode,
    patchNode,
    removeNode,
  } from "$lib/markers";
  import { formatTime, parseSeek } from "$lib/time";
  import type { MarkerKind, MarkerRelation, MarkerSpec, PlaylistEntry, TrackView } from "$lib/types";

  type Props = {
    track: TrackView;
    /** Lanes the window currently shows, for the handover target picker. */
    slots: number[];
    /** Entries of this lane's playlist, for a `switch to` node. Empty when it has no folder. */
    playlist: PlaylistEntry[];
    onChange: () => void;
    onError: (message: string) => void;
    /** Ghost the drop position on this lane's waveform while a row is being dragged. */
    onPreview: (ms: number | null) => void;
    /** Drop a row on the waveform: the caller re-anchors the top node there. */
    onPlace: (kind: MarkerKind, ms: number) => void;
  };

  let { track, slots, playlist, onChange, onError, onPreview, onPlace }: Props = $props();

  let picking = $state(false);
  /** Row being dragged, and the rung it would drop on. */
  let dragFrom = $state<number | null>(null);
  let dropAt = $state<number | null>(null);

  /** When each row lands; index-aligned, because several waits may share the ladder. */
  const times = $derived(landingTimes(track));

  function write(markers: MarkerSpec[]): void {
    void api
      .setTrackMarkers(track.slot, markers)
      .then(() => onChange())
      .catch((err) => {
        onError(String(err));
        // The engine kept the chain it had; re-read it so the row does not lie about what runs.
        onChange();
      });
  }

  function add(kind: MarkerKind): void {
    picking = false;
    // A node added here belongs where the lane is now: anchored at 0:00 a `handover` fired the
    // moment it appeared, and a `volume` jumped the lane before the user had touched anything.
    const result = addNode(track.markers, kind, {
      atMs: track.position_s * 1000,
      durationMs: track.duration_s * 1000,
      gainDb: track.gain_db,
      playlistIndex: track.playlist_index,
      playlistLen: playlist.length,
    });
    if ("error" in result) {
      onError(result.error);
      return;
    }
    write(result.markers);
  }

  function patch(index: number, change: Partial<MarkerSpec>): void {
    write(patchNode(track.markers, index, change));
  }

  function remove(index: number): void {
    write(removeNode(track.markers, index));
  }

  /** The row under the pointer, or null when the drag is somewhere else entirely. */
  function rowUnder(x: number, y: number): number | null {
    const row = document.elementFromPoint(x, y)?.closest("[data-marker-index]");
    const attribute = row?.getAttribute("data-marker-index");
    if (attribute === undefined || attribute === null || attribute === "") return null;
    const index = Number(attribute);
    return Number.isInteger(index) ? index : null;
  }

  /**
   * Where the pointer sits on this lane's waveform, in clip milliseconds.
   *
   * `clipMsAt` is the one implementation of that mapping: the waveform's own handle drags use the
   * same helper, so a row dropped from here lands exactly where a line dragged there would.
   */
  function trackMs(x: number, y: number): number | null {
    const canvas = document.querySelector(`[data-slot="${track.slot}"] canvas`);
    return clipMsAt(canvas, x, y, track.duration_s * 1000);
  }

  function whileDragging(event: PointerEvent): void {
    if (dragFrom === null) return;
    dropAt = rowUnder(event.clientX, event.clientY);
    onPreview(trackMs(event.clientX, event.clientY));
  }

  function stopDragging(): void {
    window.removeEventListener("pointermove", whileDragging);
    window.removeEventListener("pointerup", finishDrag);
    window.removeEventListener("pointercancel", cancelDrag);
    dragFrom = null;
    dropAt = null;
    onPreview(null);
  }

  function cancelDrag(): void {
    stopDragging();
  }

  function finishDrag(event: PointerEvent): void {
    const from = dragFrom;
    const to = rowUnder(event.clientX, event.clientY);
    const ms = trackMs(event.clientX, event.clientY);
    stopDragging();
    if (from === null) return;
    // Two drop targets, one gesture: another rung re-times the ladder, the waveform places the
    // node, and anywhere else is a cancel.
    if (to !== null && to !== from) {
      write(moveNode(track.markers, from, to));
      return;
    }
    // The chain can shrink under a held drag (a preset recall, an agent): nothing to place then.
    const moved = track.markers[from];
    if (moved && ms !== null) onPlace(moved.kind, ms);
  }

  /** Press a row's grip: drag it onto another rung, or onto the waveform. */
  function startDrag(index: number, event: PointerEvent): void {
    event.preventDefault();
    dragFrom = index;
    dropAt = null;
    window.addEventListener("pointermove", whileDragging);
    window.addEventListener("pointerup", finishDrag);
    window.addEventListener("pointercancel", cancelDrag);
  }

  // A lane can be cleared or swapped out from under a drag (an agent, a preset recall); the
  // listeners live on `window`, so they outlive this component unless they are removed here. Left
  // behind, they would write the old chain to whatever now sits in that slot.
  onDestroy(stopDragging);

  /** Fraction of the clip (0…1) a `min:ss` field holds, or null when it is unreadable. */
  function markerMsFrom(text: string): number | null {
    if (text.trim() === "") return 0;
    const seconds = parseSeek(text, track.duration_s);
    return seconds === null ? null : seconds * 1000;
  }
</script>

{#if track.loaded}
  <div class="marker-bar">
    <button
      class="plus"
      class:on={picking}
      title="add a node to this lane"
      onclick={() => (picking = !picking)}
    >
      +
    </button>
    {#if picking}
      <div class="kinds">
        {#each MARKER_KINDS.filter((kind) => kind !== "SwitchTo" || playlist.length > 0) as kind (kind)}
          <button
            class="kind {kind.toLowerCase()}"
            title={`add a ${kindLabel(kind)} node — ${KIND_HELP[kind]}`}
            onclick={() => add(kind)}
          >
            {kindLabel(kind)}
          </button>
        {/each}
      </div>
    {:else if track.markers.length === 0}
      <span class="hint">no nodes yet — + adds one</span>
    {:else}
      <span class="hint">drag a row's grip to re-time the ladder, or drop it on the track</span>
    {/if}
  </div>
{/if}

{#if track.loaded && track.markers.length > 0}
  <div class="markers">
    <!-- No key: a lane may hold two `wait` nodes, and keying by kind is a duplicate key Svelte
         throws on. Rows are positional — row 0 owns the time, the rest follow the rung above. -->
    {#each track.markers as marker, index}
      {#if index > 0}
        <div class="link">
          <select
            title="how this node follows the one above"
            value={marker.relation === "And" ? "And" : "Then"}
            onchange={(event) => patch(index, { relation: event.currentTarget.value as MarkerRelation })}
          >
            <option value="Then">THEN</option>
            <option value="And">AND</option>
          </select>
          <span class="hint">
            {marker.relation === "And" ? "with the node above" : "when the node above ends"}
          </span>
        </div>
      {/if}

      <div
        class="row"
        class:dragging={dragFrom === index}
        class:dropTarget={dropAt === index && dragFrom !== index}
        data-marker-index={index}
      >
        <button
          class="grip"
          title="drag to move this node (drop it on the track to place it there)"
          aria-label={`move the ${kindLabel(marker.kind)} node`}
          onpointerdown={(event) => startDrag(index, event)}
        >
          ⠿
        </button>
        <span
          class="tag chip {marker.kind.toLowerCase()}"
          title={KIND_HELP[marker.kind]}
        >{kindLabel(marker.kind)}</span>

        {#if index === 0}
          <input
            class="seek"
            aria-label="{kindLabel(marker.kind)} time, min:ss"
            placeholder="–:––"
            value={times[0] > 0 ? formatTime(times[0] / 1000) : "0:00"}
            onchange={(event) => {
              const ms = markerMsFrom(event.currentTarget.value);
              if (ms === null) {
                onError("that is not a time I can read");
                return;
              }
              patch(0, { at_ms: ms });
            }}
          />
        {:else}
          <span class="at" title="where this node lands, once the rung above resolves">
            {times[index] > 0 ? formatTime(times[index] / 1000) : "0:00"}
          </span>
        {/if}

        {#if marker.kind === "SwitchTo"}
          {#if playlist.length > 0}
            <label>
              to
              <select
                title="the entry the lane jumps to, instead of the next one"
                value={String(Math.min(marker.entry ?? 0, playlist.length - 1))}
                onchange={(event) => patch(index, { entry: Number(event.currentTarget.value) })}
              >
                {#each playlist as entry (entry.index)}
                  <option value={entry.index}>{entry.name}</option>
                {/each}
              </select>
            </label>
            <span class="hint">the list carries on from there</span>
          {:else}
            <span class="hint">point this lane at a folder first — a switch needs a playlist</span>
          {/if}
        {:else if marker.kind === "Thin"}
          <div class="number">
            <span>for</span>
            <NumberSlider
              label="length"
              value={marker.len_ms / 1000}
              min={0.1}
              max={3600}
              step={0.5}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
          <div class="number">
            <span>depth</span>
            <NumberSlider
              label="amount"
              hint="how much of the low end goes"
              value={Math.round(marker.amount * 100)}
              min={0}
              max={100}
              step={5}
              unit="%"
              onCommit={(value) => patch(index, { amount: value / 100 })}
            />
          </div>
          <div class="number">
            <span>in</span>
            <NumberSlider
              label="fade in"
              hint="how long the filter takes to arrive; 0 is the built-in edge"
              value={marker.fade_in_ms / 1000}
              min={0}
              max={marker.len_ms / 1000}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { fade_in_ms: value * 1000 })}
            />
          </div>
          <div class="number">
            <span>out</span>
            <NumberSlider
              label="fade out"
              hint="how long the filter takes to leave"
              value={marker.fade_out_ms / 1000}
              min={0}
              max={marker.len_ms / 1000}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { fade_out_ms: value * 1000 })}
            />
          </div>
        {:else if marker.kind === "Volume"}
          <div class="number">
            <span>to</span>
            <NumberSlider
              label="level"
              hint="where this lane's gain lands"
              value={marker.db}
              min={-60}
              max={12}
              step={0.5}
              unit="dB"
              onCommit={(value) => patch(index, { db: value })}
            />
          </div>
          <div class="number">
            <span>over</span>
            <NumberSlider
              label="length"
              hint="how long the move takes"
              value={marker.len_ms / 1000}
              min={0}
              max={60}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
        {:else if marker.kind === "Pause" || marker.kind === "Start"}
          <div class="number">
            <span>over</span>
            <NumberSlider
              label="length"
              hint="how long the fade takes, so the move is not a snap"
              value={marker.len_ms / 1000}
              min={0}
              max={60}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
        {:else if marker.kind === "Wait"}
          <div class="number">
            <span>for</span>
            <NumberSlider
              label="length"
              hint="nothing happens here: it pushes the nodes after it later"
              value={marker.len_ms / 1000}
              min={0.1}
              max={3600}
              step={0.5}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
          {#if index === 0}
            <span
              class="hint"
              title="a wait above the sound is this lane's entry buffer: it stops the track for this long before it starts. It never starts the lane by itself"
            >
              entry buffer — stops this track this long before it starts
            </span>
          {/if}
        {:else if marker.kind === "Duck"}
          <div class="number">
            <span>for</span>
            <NumberSlider
              label="length"
              hint="0 = quiet until the clip runs out"
              value={marker.len_ms / 1000}
              min={0}
              max={60}
              step={0.5}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
          <div class="number">
            <span>ramp</span>
            <NumberSlider
              label="ramp"
              value={marker.ramp_ms / 1000}
              min={0.05}
              max={60}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { ramp_ms: value * 1000 })}
            />
          </div>
        {:else if marker.kind === "Muffle"}
          <div class="number">
            <span>for</span>
            <NumberSlider
              label="length"
              value={marker.len_ms / 1000}
              min={0.1}
              max={3600}
              step={0.5}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
          <div class="number">
            <span>intensity</span>
            <NumberSlider
              label="amount"
              hint="how far behind the wall the lane sits"
              value={Math.round(marker.amount * 100)}
              min={0}
              max={100}
              step={5}
              unit="%"
              onCommit={(value) => patch(index, { amount: value / 100 })}
            />
          </div>
          <div class="number">
            <span>in</span>
            <NumberSlider
              label="fade in"
              hint="how long the wall takes to close; 0 is the built-in edge"
              value={marker.fade_in_ms / 1000}
              min={0}
              max={marker.len_ms / 1000}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { fade_in_ms: value * 1000 })}
            />
          </div>
          <div class="number">
            <span>out</span>
            <NumberSlider
              label="fade out"
              hint="how long the wall takes to open again"
              value={marker.fade_out_ms / 1000}
              min={0}
              max={marker.len_ms / 1000}
              step={0.1}
              unit="s"
              onCommit={(value) => patch(index, { fade_out_ms: value * 1000 })}
            />
          </div>
        {:else if marker.kind === "Handover"}
          <div class="number">
            <span>over</span>
            <NumberSlider
              label="length"
              value={marker.len_ms / 1000}
              min={0.1}
              max={60}
              step={0.5}
              unit="s"
              onCommit={(value) => patch(index, { len_ms: value * 1000 })}
            />
          </div>
          <label>
            to
            <select
              value={marker.target ?? "next"}
              onchange={(event) => {
                const value = event.currentTarget.value;
                patch(index, { target: value === "next" ? null : Number(value) });
              }}
            >
              <option value="next">next loaded lane</option>
              {#each slots as slot (slot)}
                {#if slot !== track.slot}
                  <option value={slot}>track {slot + 1}</option>
                {/if}
              {/each}
            </select>
          </label>
        {/if}

        <button class="remove" title="remove this node" onclick={() => remove(index)}>✕</button>
      </div>
    {/each}
  </div>
{/if}

<style>
  .marker-bar {
    display: flex;
    align-items: center;
    gap: 0.4rem;
    flex-wrap: wrap;
    margin-top: 0.45rem;
    user-select: none;
  }

  .plus {
    width: 1.5rem;
    height: 1.5rem;
    padding: 0;
    color: var(--text-dim);
    background: none;
    border: 1px dashed var(--border-dashed);
    border-radius: 4px;
    font-size: 0.95rem;
    line-height: 1;
    cursor: pointer;
  }

  .plus.on {
    color: var(--text);
    border-style: solid;
    border-color: var(--accent);
  }

  .kinds {
    display: flex;
    gap: 0.3rem;
    flex-wrap: wrap;
  }

  .kinds .kind {
    padding: 0.15rem 0.45rem;
    font-size: 0.7rem;
    letter-spacing: 0.04em;
    text-transform: lowercase;
    border-radius: 4px;
    cursor: pointer;
    background: var(--panel);
  }

  .kinds .kind.duck {
    color: var(--node-duck);
    border: 1px solid var(--node-duck-border);
  }

  .kinds .kind.handover {
    color: var(--node-handover);
    border: 1px solid var(--node-handover-border);
  }

  .kinds .kind.muffle {
    color: var(--node-muffle);
    border: 1px solid var(--node-muffle-border);
  }

  .kinds .kind.thin {
    color: var(--node-thin);
    border: 1px solid var(--node-thin-border);
  }

  .kinds .kind.volume {
    color: var(--node-volume);
    border: 1px solid var(--node-volume-border);
  }

  .kinds .kind.pause {
    color: var(--node-pause);
    border: 1px solid var(--node-pause-border);
  }

  .kinds .kind.start {
    color: var(--node-start);
    border: 1px solid var(--node-start-border);
  }

  .kinds .kind.switchto {
    color: var(--node-switch);
    border: 1px solid var(--node-switch-border);
  }

  .kinds .kind.wait {
    color: var(--node-wait);
    border: 1px solid var(--node-wait-border);
  }

  .markers {
    display: flex;
    flex-direction: column;
    gap: 0.35rem;
    margin-top: 0.4rem;
    padding: 0.45rem 0.5rem;
    background: var(--panel-sunk);
    border: 1px solid var(--border);
    border-radius: 6px;
    font-size: 0.72rem;
    color: var(--text-muted);
    user-select: none;
  }

  .markers .row {
    display: flex;
    align-items: center;
    gap: 0.45rem;
    flex-wrap: wrap;
    border: 1px solid transparent;
    border-radius: 4px;
    padding: 0.05rem 0.15rem;
  }

  .markers .row.dragging {
    border-style: dashed;
    border-color: var(--accent);
    opacity: 0.75;
  }

  .markers .row.dropTarget {
    border-color: var(--accent);
    background: var(--panel-raised);
  }

  .markers .grip {
    padding: 0 0.15rem;
    color: var(--text-dim);
    background: none;
    border: none;
    font-size: 0.85rem;
    line-height: 1;
    cursor: grab;
    touch-action: none;
  }

  .markers .grip:active {
    cursor: grabbing;
  }

  .markers .link {
    display: flex;
    align-items: center;
    gap: 0.4rem;
    padding: 0.1rem 0 0.1rem 0.35rem;
    margin-left: 0.55rem;
    border-left: 1px solid var(--border-strong);
    font-size: 0.66rem;
    letter-spacing: 0.08em;
    color: var(--text-faint);
  }

  .markers .link select {
    padding: 0.05rem 0.25rem;
    font-size: 0.68rem;
    letter-spacing: 0.06em;
  }

  .markers .at {
    color: var(--text-faint);
    font-variant-numeric: tabular-nums;
    font-size: 0.7rem;
    min-width: 3rem;
  }

  .markers .tag.chip {
    padding: 0.05rem 0.35rem;
    border-radius: 4px;
    font-size: 0.66rem;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    background: none;
  }

  .markers .tag.chip.duck {
    color: var(--node-duck);
    border: 1px solid var(--node-duck-border);
  }

  .markers .tag.chip.handover {
    color: var(--node-handover);
    border: 1px solid var(--node-handover-border);
  }

  .markers .tag.chip.muffle {
    color: var(--node-muffle);
    border: 1px solid var(--node-muffle-border);
  }

  .markers .tag.chip.thin {
    color: var(--node-thin);
    border: 1px solid var(--node-thin-border);
  }

  .markers .tag.chip.volume {
    color: var(--node-volume);
    border: 1px solid var(--node-volume-border);
  }

  .markers .tag.chip.pause {
    color: var(--node-pause);
    border: 1px solid var(--node-pause-border);
  }

  .markers .tag.chip.start {
    color: var(--node-start);
    border: 1px solid var(--node-start-border);
  }

  .markers .tag.chip.switchto {
    color: var(--node-switch);
    border: 1px solid var(--node-switch-border);
  }

  .markers .tag.chip.wait {
    color: var(--node-wait);
    border: 1px solid var(--node-wait-border);
  }

  .markers .remove {
    margin-left: auto;
    padding: 0.05rem 0.3rem;
    color: var(--text-faint);
    background: none;
    border: none;
    cursor: pointer;
  }

  .markers .remove:hover {
    color: var(--danger);
  }

  label,
  .number {
    display: flex;
    align-items: center;
    gap: 0.35rem;
  }

  .seek {
    width: 3.6rem;
    padding: 0.05rem 0.25rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 4px;
    font: inherit;
    font-variant-numeric: tabular-nums;
    text-align: right;
  }

  .hint {
    color: var(--text-faint);
    font-size: 0.68rem;
  }
</style>
