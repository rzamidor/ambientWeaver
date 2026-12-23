<script lang="ts">
  import { onDestroy } from "svelte";
  import Waveform from "$lib/Waveform.svelte";
  import { api } from "$lib/api";
  import { clampFadePair, maxFadeMs, type FadeSide } from "$lib/fade-drag";
  import MarkerLadder from "$lib/MarkerLadder.svelte";
  import CurvePicker from "$lib/CurvePicker.svelte";
  import NumberSlider from "$lib/NumberSlider.svelte";
  import { anchorOnTop, ownsTime } from "$lib/markers";
  import { atEnd, headerLabel } from "$lib/playlist";
  import { meterWidth } from "$lib/meters";
  import { formatTime, parseSeek } from "$lib/time";
  import {
    type FadeCurve,
    type MarkerKind,
    type MarkerRelation,
    type MarkerSpec,
    type PlaylistEntry,
    type TrackView,
  } from "$lib/types";

  type Props = {
    track: TrackView;
    /** True while a native file drag hovers this lane. */
    isDropTarget?: boolean;
    isDragging?: boolean;
    /** True while a lane drag hovers this lane: releasing here swaps the two. */
    isMoveTarget?: boolean;
    /** True while this lane is the one being dragged. */
    isMoveSource?: boolean;
    onChange: () => void;
    onError: (message: string) => void;
    onPickFile: (slot: number) => void;
    /** Ask for a folder, to play this lane through it. */
    onPickFolder: (slot: number) => void;
    /** Begin dragging this lane by its grip. */
    onStartMove: (slot: number) => void;
    /** Lanes the window currently shows, for the handover target picker. */
    slots: number[];
  };

  let {
    track,
    isDropTarget = false,
    isDragging = false,
    isMoveTarget = false,
    isMoveSource = false,
    onChange,
    onError,
    onPickFile,
    onPickFolder,
    onStartMove,
    slots,
  }: Props = $props();

  /**
   * Double-click on an empty lane opens the same picker the `📂 Load` menu does.
   *
   * The hint has promised this for a while; anyone who tried it found nothing. Deliberately narrow:
   * only while the lane is empty, and never when the click landed on a control, so a double-click on
   * a button in the header can never open two dialogs.
   */
  function onEmptyDoubleClick(event: MouseEvent): void {
    if (track.loaded) return;
    const target = event.target instanceof Element ? event.target : null;
    if (target?.closest("button, input, select, a, summary, label")) return;
    onPickFile(track.slot);
  }

  async function run(action: () => Promise<unknown>) {
    try {
      await action();
      onChange();
    } catch (err) {
      onError(String(err));
    }
  }

  /**
   * The folder's entries. Fetched when the folder changes, not on the poll: a folder can hold
   * hundreds of names, and the poll runs ten times a second.
   */
  let playlist = $state<PlaylistEntry[]>([]);
  /** The one loader menu on this lane: open shows "file or folder", a pick closes it. */
  let loaderOpen = $state(false);

  // The menu floats over the lane below, so it must not stay open once the pointer goes elsewhere:
  // a `<details>` only closes when its own summary is clicked.
  $effect(() => {
    if (!loaderOpen) return;
    const close = (event: PointerEvent) => {
      const menu = (event.target as Element | null)?.closest?.(".loader");
      if (!menu) loaderOpen = false;
    };
    window.addEventListener("pointerdown", close);
    return () => window.removeEventListener("pointerdown", close);
  });

  $effect(() => {
    // The size is part of the key: a preset can point the lane at the same folder with different
    // contents, and a folder path on its own would leave the old list on screen.
    const folder = `${track.playlist_folder ?? ""}#${track.playlist_len}`;
    if (!track.playlist_folder) {
      playlist = [];
      return;
    }
    let stale = false;
    void api
      .trackPlaylist(track.slot)
      .then((view) => {
        if (!stale) playlist = view.entries;
      })
      .catch(() => {
        if (!stale) playlist = [];
      });
    return () => {
      stale = true;
    };
  });

  /** Waveform envelope, fetched once per file: the 100 ms view poll stays small. */
  let peaks = $state<number[] | null>(null);
  const durationMs = $derived(Math.max(0, track.duration_s * 1000));

  $effect(() => {
    // `load_id` changes even when the same path is dropped on its own lane again, which `file`
    // alone cannot tell apart.
    const file = `${track.file ?? ""}#${track.load_id}`;
    if (!track.loaded || !track.file) {
      peaks = null;
      return;
    }
    let stale = false;
    void api
      .trackPeaks(track.slot)
      .then((data) => {
        if (!stale) peaks = data ?? null;
      })
      .catch(() => {
        if (!stale) peaks = null;
      });
    return () => {
      stale = true;
    };
  });

  /**
   * Fade values being edited. Both the sliders and the waveform write here, so the two controls and
   * the drawn dots move together instead of waiting up to 100 ms for the poll.
   */
  let fadeEcho = $state<{ fadeIn: number; fadeOut: number } | null>(null);
  const shownFadeIn = $derived(fadeEcho?.fadeIn ?? track.fade_in_ms);
  const shownFadeOut = $derived(fadeEcho?.fadeOut ?? track.fade_out_ms);

  // Drop the echo once the engine reports the same numbers.
  $effect(() => {
    const echo = fadeEcho;
    if (echo && track.fade_in_ms === echo.fadeIn && track.fade_out_ms === echo.fadeOut) {
      fadeEcho = null;
    }
  });

  /**
   * Live values while a slider is being dragged.
   *
   * A drag fires `input` at display rate; following each one with a `mixer_view` would do sixty
   * polls a second instead of ten, for values the poll brings back anyway (this is what the fade
   * sliders have always done). The echo keeps the thumb under the pointer, and `change` — the
   * pointer being released — hands the slider back to the poll.
   */
  let gainEcho = $state<number | null>(null);
  const shownGain = $derived(gainEcho ?? track.gain_db);

  /** Typed playhead field: mirrors the poll unless the user is editing it. */
  let seekText = $state("0:00");
  let editingSeek = $state(false);

  $effect(() => {
    const position = track.position_s;
    if (!editingSeek) seekText = formatTime(position);
  });

  function commitSeek(): void {
    const seconds = parseSeek(seekText, track.duration_s);
    if (seconds === null) {
      seekText = formatTime(track.position_s); // unreadable: leave the playhead alone
      return;
    }
    void api
      .setTrackPosition(track.slot, seconds)
      .then(() => onChange())
      .catch((err) => onError(String(err)));
  }

  /** Waveform click or drag: move the playhead without waiting for a round trip to redraw. */
  function seekTo(seconds: number): void {
    seekText = formatTime(seconds);
    void api
      .setTrackPosition(track.slot, seconds)
      .catch((err) => onError(String(err)));
  }

  /** Ghost of a node being dragged in from the ladder, and where it would land. */
  let previewMs = $state<number | null>(null);
  let laneEl = $state<HTMLElement | null>(null);

  /** The ladder dropped a row on the waveform: re-anchor that node there. */
  function placeOnTrack(kind: MarkerKind, ms: number): void {
    const markers = anchorOnTop(track.markers, kind, ms);
    if (markers === track.markers) {
      onError(ownsTime(track.markers, kind)
        ? "that time cannot be read"
        : "only the top node has a time; drag it to the top or set it with THEN/AND");
      return;
    }
    void api
      .setTrackMarkers(track.slot, markers)
      .then(() => onChange())
      .catch((err) => onError(String(err)));
  }

  /**
   * Dragging a marker line on the lane's own graph re-anchors its node.
   *
   * The duck has two lines and the second one is its length, not a position of its own.
   */
  function moveMarker(kind: string, ms: number): void {
    if (kind === "duck-in") {
      const index = track.markers.findIndex((marker) => marker.kind === "Duck");
      if (index < 0) return;
      const markers = track.markers.map((marker, at) =>
        at === index ? { ...marker, len_ms: Math.max(0, ms - track.duck_out_ms) } : marker,
      );
      void api
        .setTrackMarkers(track.slot, markers)
        .then(() => onChange())
        .catch((err) => onError(String(err)));
      return;
    }
    const map: Record<string, MarkerKind> = {
      handover: "Handover",
      muffle: "Muffle",
      thin: "Thin",
      "duck-out": "Duck",
      volume: "Volume",
      pause: "Pause",
      start: "Start",
      wait: "Wait",
      switchTo: "SwitchTo",
    };
    const target = map[kind];
    if (target) placeOnTrack(target, ms);
  }

  /**
   * Fade times from the waveform handles.
   *
   * They are not followed by a refresh: a drag produces a value per pointer move and the poll
   * already brings the settled ones back.
   */
  function setFades(faded: FadeSide, fadeInMs: number, fadeOutMs: number): void {
    // One rule for the pair: the side just moved keeps its room, the other gives way. Nothing can
    // make the fade-in end after the fade-out starts.
    const pair = clampFadePair(faded, fadeInMs, fadeOutMs, durationMs);
    fadeEcho = { fadeIn: pair.fadeInMs, fadeOut: pair.fadeOutMs };
    void api
      .setTrackFadeTimes(track.slot, pair.fadeInMs, pair.fadeOutMs)
      .catch((err) => onError(String(err)));
  }

  /** The shape already asked for, so a drag sends one command per move instead of two. */
  let sentCurve: FadeCurve | null = null;

  /**
   * Set the curve, and its shape when there is one.
   *
   * A preset keeps whatever knob the lane already had, so switching away and back does not lose a
   * hand-drawn shape. Dragging the dot re-sends only the amount: two chained commands per pointer
   * move could land out of order and make the curve twitch back and forth under the finger.
   */
  function setCurve(curve: FadeCurve, amount: number): void {
    if (sentCurve === curve || track.curve === curve) {
      sentCurve = curve;
      void api.setTrackCurveAmount(track.slot, amount).catch((err) => onError(String(err)));
      return;
    }
    sentCurve = curve;
    void api
      .setTrackCurve(track.slot, curve)
      .then(() => api.setTrackCurveAmount(track.slot, amount))
      .catch((err) => onError(String(err)));
  }
</script>

<section
  bind:this={laneEl}
  aria-label={`lane ${track.slot + 1}`}
  ondblclick={onEmptyDoubleClick}
  class="lane"
  class:empty={!track.loaded}
  class:silenced={track.silenced}
  class:drop={isDropTarget}
  class:dragging={isDragging}
  class:moveTarget={isMoveTarget}
  class:moveSource={isMoveSource}
  data-slot={track.slot}
>
  <header>
    <button
      class="grip"
      title="drag to swap this lane with another"
      aria-label={`swap lane ${track.slot + 1} with another lane`}
      onpointerdown={(event) => {
        // Keep the press from selecting text; the window takes over the drag from here.
        event.preventDefault();
        onStartMove(track.slot);
      }}>⠿</button
    >
    <strong>TRACK {track.slot + 1}</strong>
    {#if track.loaded}
      <span class="name" title={track.file ?? ""}>
        {track.label ?? "untitled"}
      </span>
      <span class="position">
        <input
          class="seek"
          aria-label="playhead position, min:ss"
          value={seekText}
          onfocus={() => (editingSeek = true)}
          oninput={(event) => (seekText = event.currentTarget.value)}
          onblur={() => {
            editingSeek = false;
            commitSeek();
          }}
          onkeydown={(event) => {
            if (event.key === "Enter") {
              event.currentTarget.blur();
            } else if (event.key === "Escape") {
              editingSeek = false;
              seekText = formatTime(track.position_s);
              event.currentTarget.blur();
            }
          }}
        />
        / {formatTime(track.duration_s)}
      </span>
    {:else}
      <span class="hint">empty — drop an audio file here or double-click</span>
    {/if}
  </header>

  {#if track.loaded}
    <Waveform
      {track}
      {peaks}
      fadeInMs={shownFadeIn}
      fadeOutMs={shownFadeOut}
      onFadeChange={(fadeInMs, fadeOutMs) => setFades("in", fadeInMs, fadeOutMs)}
      onSeek={seekTo}
      onMarker={moveMarker}
      onCommit={onChange}
      {previewMs}
    />
  {/if}


  <MarkerLadder
    {track}
    {slots}
    {playlist}
    onChange={onChange}
    onError={onError}
    onPreview={(ms) => (previewMs = ms)}
    onPlace={placeOnTrack}
  />

  <div class="controls">
    <button
      class:on={track.playing}
      aria-label={track.playing ? "pause this track" : "play this track"}
      title={track.playing ? "pause this track" : "play this track"}
      disabled={!track.loaded}
      onclick={() => run(() => api.setTrackPlaying(track.slot, !track.playing))}
    >
      {track.playing ? "⏸" : "▶"}
    </button>

    <div class="number">
      <span>Gain</span>
      <NumberSlider
        label="Gain"
        hint="this lane's level"
        value={shownGain}
        min={-60}
        max={12}
        step={0.5}
        unit="dB"
        disabled={!track.loaded}
        onInput={(value) => {
          gainEcho = value;
          void api.setTrackGain(track.slot, value).catch((err) => onError(String(err)));
        }}
        onCommit={() => (gainEcho = null)}
      />
    </div>

    <div class="number">
      <span>Fade in</span>
      <NumberSlider
        label="Fade in"
        hint="how long the clip takes to come up; it can never reach the fade-out"
        value={shownFadeIn / 1000}
        min={0}
        max={maxFadeMs(durationMs, shownFadeOut) / 1000}
        step={0.1}
        unit="s"
        disabled={!track.loaded}
        onInput={(value) => setFades("in", value * 1000, shownFadeOut)}
      />
    </div>

    <div class="number">
      <span>Fade out</span>
      <NumberSlider
        label="Fade out"
        hint="how long the clip takes to go; it gives way to the fade-in"
        value={shownFadeOut / 1000}
        min={0}
        max={maxFadeMs(durationMs, shownFadeIn) / 1000}
        step={0.1}
        unit="s"
        disabled={!track.loaded}
        onInput={(value) => setFades("out", shownFadeIn, value * 1000)}
      />
    </div>

    <!-- Deliberately not a `<label>`: a label forwards a click on its non-interactive children to
         its first labelable control, and inside the picker that is the decibel button. -->
    <div class="curve">
      <span>Curve</span>
      <CurvePicker
        curve={track.curve}
        amount={track.curve_amount}
        disabled={!track.loaded}
        onChange={setCurve}
      />
    </div>

    <button
      class:on={track.loop_enabled}
      disabled={!track.loaded}
      onclick={() => run(() => api.setTrackLoop(track.slot, !track.loop_enabled))}
    >
      🔁 Loop
    </button>
    <button
      class:on={track.silenced}
      disabled={!track.loaded}
      onclick={() => run(() => api.setTrackSilenced(track.slot, !track.silenced))}
    >
      🔇 Silence
    </button>
    <button disabled={!track.loaded} onclick={() => run(() => api.restart(track.slot))}>
      ⏮ Restart
    </button>
    <details class="loader" bind:open={loaderOpen}>
      <summary title="load a clip, or play this lane through a folder">📂 Load ▾</summary>
      <div class="choices">
        <button
          onclick={() => {
            loaderOpen = false;
            onPickFile(track.slot);
          }}
        >
          📄 Choose file…
        </button>
        <button
          title="play this lane through every audio file in a folder"
          onclick={() => {
            loaderOpen = false;
            onPickFolder(track.slot);
          }}
        >
          📁 Play a folder…
        </button>
      </div>
    </details>
    {#if track.loaded}
      <button onclick={() => run(() => api.clearTrack(track.slot))}>✕ Clear</button>
    {/if}

    <div class="meter" title="track level">
      <span style={`width: ${meterWidth(track.meter)}`}></span>
    </div>
  </div>

  {#if track.playlist_len > 0}
    <details class="playlist">
      <summary>
        <span class="folder" title={track.playlist_folder ?? ""}>
          🎵 {headerLabel({ folder: track.playlist_folder, entries: playlist, index: track.playlist_index, autoplay: track.autoplay })}
        </span>
        <label class="autoplay" title="start each clip as the playlist moves to it">
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <span onclick={(event) => event.stopPropagation()}>
            <input
              type="checkbox"
              checked={track.autoplay}
              onchange={(event) =>
                run(() => api.setTrackAutoplay(track.slot, event.currentTarget.checked))}
            />
            autoplay
          </span>
        </label>
      </summary>
      <ol class="entries">
        {#each playlist as entry (entry.index)}
          <li class:current={entry.index === track.playlist_index}>
            <button
              title={`play ${entry.name} now`}
              onclick={() => run(() => api.playPlaylistEntry(track.slot, entry.index))}
            >
              {entry.index + 1}. {entry.name}
            </button>
          </li>
        {/each}
      </ol>
      {#if atEnd({ index: track.playlist_index, entries: playlist })}
        <p class="hint">last entry — the playlist stops here. Point the lane at another folder to go on.</p>
      {/if}
    </details>
  {:else if !track.loaded}
    <p class="hint load-hint">nothing loaded — drop an audio file here, double-click, or use 📂 Load</p>
  {/if}
</section>

<style>
  .loader {
    position: relative;
  }

  .loader summary {
    list-style: none;
    cursor: pointer;
    padding: 0.28rem 0.6rem;
    font-size: 0.78rem;
    color: var(--text-muted);
    background: var(--panel-sunk);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    user-select: none;
  }

  .loader summary::-webkit-details-marker {
    display: none;
  }

  .loader summary:hover,
  .loader[open] summary {
    color: var(--text);
    border-color: var(--accent);
  }

  .loader .choices {
    position: absolute;
    z-index: 5;
    margin-top: 0.25rem;
    display: flex;
    flex-direction: column;
    min-width: 10rem;
    padding: 0.25rem;
    background: var(--panel-raised);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 6px 18px rgba(0, 0, 0, 0.35);
  }

  .loader .choices button {
    text-align: left;
    padding: 0.3rem 0.45rem;
    font-size: 0.76rem;
    color: var(--text-muted);
    background: none;
    border: none;
    border-radius: 4px;
    cursor: pointer;
  }

  .loader .choices button:hover {
    background: var(--panel-sunk);
    color: var(--text);
  }

  .load-hint {
    margin: 0.4rem 0 0;
  }

  .playlist {
    margin-top: 0.45rem;
    font-size: 0.72rem;
    color: var(--text-muted);
  }

  .playlist summary {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    cursor: pointer;
    padding: 0.15rem 0;
    user-select: none;
  }

  .playlist .folder {
    color: var(--text-dim);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .playlist .autoplay {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 0.3rem;
    font-size: 0.68rem;
    color: var(--text-faint);
    white-space: nowrap;
  }

  .playlist .autoplay input {
    accent-color: var(--accent);
  }

  .playlist .entries {
    list-style: none;
    margin: 0.3rem 0 0;
    padding: 0.3rem;
    max-height: 9.5rem;
    overflow-y: auto;
    background: var(--panel-sunk);
    border: 1px solid var(--border);
    border-radius: 6px;
  }

  .playlist .entries li button {
    width: 100%;
    text-align: left;
    padding: 0.1rem 0.3rem;
    font-size: 0.72rem;
    color: var(--text-dim);
    background: none;
    border: none;
    border-radius: 4px;
    cursor: pointer;
  }

  .playlist .entries li button:hover {
    background: var(--panel-raised);
    color: var(--text);
  }

  .playlist .entries li.current button {
    color: var(--accent);
    font-weight: 600;
  }

  .lane {
    padding: 0.6rem 0.75rem;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 8px;
    transition: border-color 120ms ease, background 120ms ease;
  }

  .lane.empty {
    opacity: 0.6;
  }

  /* The lane being dragged and the lane that would trade places with it: an outline for the source,
     a filled accent for the target, so it is obvious what will happen on release. */
  .lane.moveSource {
    border-style: dashed;
    border-color: var(--accent);
    opacity: 0.75;
  }

  .lane.moveTarget {
    border-color: var(--accent);
    background: var(--panel-raised);
  }

  /* Silence has to be visible at a glance, so the clip, its name and its level drain of colour.
     The controls keep their contrast: they are where the way back is. */
  .lane.silenced {
    border-color: var(--border-dim);
  }

  .lane.silenced .name,
  .lane.silenced .meter span,
  .lane.silenced :global(canvas) {
    filter: grayscale(1);
    opacity: 0.45;
  }

  .lane.dragging {
    border-style: dashed;
    border-color: var(--border-dashed);
    opacity: 1;
  }

  .lane.drop {
    border-color: var(--accent);
    background: var(--panel-raised);
    opacity: 1;
  }

  header {
    display: flex;
    align-items: baseline;
    gap: 0.75rem;
    font-size: 0.78rem;
    letter-spacing: 0.06em;
  }

  /* The lane grip: a quiet handle that only shows on hover, so the header stays a header. */
  .grip {
    margin: -0.2rem 0 0 -0.35rem;
    padding: 0.1rem 0.3rem;
    color: var(--text-faint);
    background: none;
    border: 1px solid transparent;
    border-radius: 4px;
    font-size: 0.95rem;
    line-height: 1;
    cursor: grab;
    touch-action: none;
  }

  .lane:hover .grip {
    color: var(--text-dim);
  }

  .grip:active {
    cursor: grabbing;
  }

  .name {
    color: var(--text);
    letter-spacing: 0;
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

  .seek:focus {
    border-color: var(--accent);
    outline: none;
  }

  /* The time field stays out of the way until the lane is under the pointer or has focus, so the
     header reads as one line. It keeps its space, so nothing shifts when it appears. */
  .position {
    opacity: 0;
    transition: opacity 120ms ease;
  }

  .lane:hover .position,
  .lane:focus-within .position {
    opacity: 1;
  }

  .position,
  .hint {
    margin-left: auto;
    color: var(--text-dim);
    font-variant-numeric: tabular-nums;
  }


  .controls {
    display: flex;
    align-items: center;
    gap: 0.6rem;
    flex-wrap: wrap;
    margin-top: 0.5rem;
    font-size: 0.75rem;
  }

  label,
  .number,
  .curve {
    display: flex;
    align-items: center;
    gap: 0.35rem;
    color: var(--text-muted);
  }

  button {
    cursor: pointer;
    padding: 0.25rem 0.5rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    font-size: 0.75rem;
  }

  button:hover:not(:disabled) {
    border-color: var(--accent);
  }

  button:disabled {
    opacity: 0.4;
    cursor: default;
  }

  button.on {
    border-color: var(--accent);
    background: var(--accent-bg);
  }

  .meter {
    flex: 1 1 80px;
    height: 6px;
    min-width: 60px;
    background: var(--border);
    border-radius: 3px;
    overflow: hidden;
  }

  .meter span {
    display: block;
    height: 100%;
    background: linear-gradient(90deg, var(--meter-low), var(--meter-mid) 80%, var(--meter-high));
    transition: width 80ms linear;
  }
</style>
