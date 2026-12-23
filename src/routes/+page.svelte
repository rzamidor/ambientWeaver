<script lang="ts">
  import { listen } from "@tauri-apps/api/event";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { open, save } from "@tauri-apps/plugin-dialog";
  import { onMount } from "svelte";
  import NumberSlider from "$lib/NumberSlider.svelte";
  import TrackLane from "$lib/TrackLane.svelte";
  import { crossfadeMs } from "$lib/crossfade";
  import { firstFreeLane, laneAt, nextFreeLane, serialQueue } from "$lib/drop";
  import {
    DEFAULT_LANES,
    MIN_LANES,
    clampLaneCount,
    highestLoadedSlot,
  } from "$lib/lanes";
  import { meterWidth } from "$lib/meters";
  import { fileName } from "$lib/playlist";
  import {
    OUTPUT_EVENT,
    UPDATE_EVENT,
    SYSTEM_DEFAULT,
    outputOptions,
    outputWarning,
    selectedOutput,
  } from "$lib/outputs";
  import { api } from "$lib/api";
  import {
    AUDIO_EXTENSIONS,
    MAX_TRANSITION_SECONDS,
    type AudioStatus,
    type Diagnostics,
    type UpdateInfo,
    type MixerView,
    type OutputStatus,
  } from "$lib/types";

  /** Lanes shown in the UI; the engine always has `maxLanes` slots behind them. */
  let laneCount = $state(DEFAULT_LANES);

  let status = $state<AudioStatus | null>(null);
  let view = $state<MixerView | null>(null);
  let error = $state("");
  let notice = $state("");

  let dragging = $state(false);
  let dropSlot = $state<number | null>(null);

  /** Lane being dragged by its grip, and the lane it would trade places with. */
  let moveFrom = $state<number | null>(null);
  let moveTo = $state<number | null>(null);

  /** Devices on offer, the saved choice and where the mix plays; the backend pushes changes. */
  let outputs = $state<OutputStatus | null>(null);

  let crossfadeFrom = $state(0);
  let crossfadeTo = $state(1);
  let crossfadeSeconds = $state(5);

  const lanes = $derived(Array.from({ length: laneCount }, (_, slot) => slot));
  const loadedSlots = $derived(view?.tracks.filter((track) => track.loaded).map((t) => t.slot) ?? []);
  /** The engine owns the lane limit; the constant only covers the first poll. */
  /** The engine's own lane count; 0 until the first poll, and nothing is offered until then. */
  const maxLanes = $derived(view?.max_tracks ?? 0);
  /** Smallest count that still shows every lane holding audio. */
  const laneFloor = $derived(
    Math.max(MIN_LANES, (highestLoadedSlot(view?.tracks) ?? -1) + 1),
  );

  // A preset or an agent can fill a lane above the visible count; show it instead of mixing
  // audio that has no row.
  $effect(() => {
    const needed = laneFloor;
    if (needed > laneCount) laneCount = needed;
  });

  // Keep the crossfade pair on lanes that exist: clearing lane 1 used to leave the selects
  // pointing at an empty lane, so "Weave it in" failed with a "no audio loaded" error.
  $effect(() => {
    const slots = loadedSlots;
    if (!slots.includes(crossfadeFrom)) crossfadeFrom = slots[0] ?? crossfadeFrom;
    if (!slots.includes(crossfadeTo) || crossfadeTo === crossfadeFrom) {
      crossfadeTo = slots.find((slot) => slot !== crossfadeFrom) ?? crossfadeTo;
    }
  });

  onMount(() => {
    void refreshStatus();
    void refresh();
    // The device list changes with the sound server, not with the mix: read it once, then let the
    // backend push every change (a device plugged in, the default moved, the chosen one unplugged).
    // Listen first, then read, so a change landing in between is not lost; and if the window goes
    // away before the listener is registered, drop it instead of leaking it.
    let disposed = false;
    let stopOutputs: (() => void) | undefined;
    let stopUpdates: (() => void) | undefined;
    void (async () => {
      const unlisten = await listen<OutputStatus>(OUTPUT_EVENT, (event) => {
        outputs = event.payload;
        // The header names the device the stream is open on.
        void refreshStatus();
      });
      if (disposed) {
        unlisten();
        return;
      }
      stopOutputs = unlisten;
      // The update check finishes after the window is up, so the badge arrives by event. A failure
      // is silence: there is nothing to tell anyone when the answer is "no news".
      const stopUpdate = await listen<UpdateInfo>(UPDATE_EVENT, (event) => {
        if (status) status = { ...status, update: event.payload };
      });
      if (disposed) {
        stopUpdate();
        return;
      }
      stopUpdates = stopUpdate;
      await loadOutputs();
    })();

    // Low-rate polling for meters and playheads: the plan asks for ~10 fps of visual feedback.
    const timer = window.setInterval(() => {
      // A hidden window has nothing to repaint; waking it 10 times a second is pure waste.
      if (document.visibilityState === "visible") void refresh();
    }, 100);
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);

    let stopDrag: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "enter" || payload.type === "over") {
          dragging = true;
          dropSlot = slotAt(payload.position);
        } else if (payload.type === "drop") {
          dragging = false;
          const slot = slotAt(payload.position) ?? firstEmptySlot();
          dropSlot = null;
          void queueDrop(slot, payload.paths);
        } else {
          dragging = false;
          dropSlot = null;
        }
      })
      .then((unlisten) => {
        stopDrag = unlisten;
      });

    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
      disposed = true;
      stopDrag?.();
      stopOutputs?.();
      stopUpdates?.();
      // A lane can be cleared from under a drag; leftover listeners would keep writing to it.
      stopLaneMove();
    };
  });

  /** Map a native drop position (physical pixels) to the lane under the cursor. */
  function slotAt(position: { x: number; y: number } | undefined): number | null {
    return laneAt(position, window.devicePixelRatio, (x, y) => document.elementFromPoint(x, y));
  }

  /** Lane under a webview pointer, which is already measured in CSS pixels. */
  function slotUnderPointer(x: number, y: number): number | null {
    return laneAt({ x, y }, 1, (px, py) => document.elementFromPoint(px, py));
  }

  /**
   * Press a lane's grip, release it over another lane, and the two trade places.
   *
   * The swap is one engine command and the audio thread applies it between two blocks, so the clip
   * that was playing carries on from the same sample in its new lane: reordering lanes never
   * pauses, restarts or re-fades the music.
   */
  function startLaneMove(slot: number): void {
    moveFrom = slot;
    moveTo = null;
    window.addEventListener("pointermove", movePointer);
    window.addEventListener("pointerup", endLaneMove);
    window.addEventListener("pointercancel", stopLaneMove);
    window.addEventListener("keydown", stopLaneMoveOnEscape);
  }

  function movePointer(event: PointerEvent): void {
    const slot = slotUnderPointer(event.clientX, event.clientY);
    moveTo = slot !== null && slot !== moveFrom ? slot : null;
  }

  function endLaneMove(): void {
    const from = moveFrom;
    const to = moveTo;
    stopLaneMove();
    if (from === null || to === null || from === to) return;
    void api
      .swapTracks(from, to)
      .then(() => {
        notice = `swapped lane ${from + 1} ↔ lane ${to + 1}`;
        return refresh();
      })
      .catch((err) => (error = String(err)));
  }

  function stopLaneMoveOnEscape(event: KeyboardEvent): void {
    if (event.key === "Escape") stopLaneMove();
  }

  function stopLaneMove(): void {
    moveFrom = null;
    moveTo = null;
    window.removeEventListener("pointermove", movePointer);
    window.removeEventListener("pointerup", endLaneMove);
    window.removeEventListener("pointercancel", stopLaneMove);
    window.removeEventListener("keydown", stopLaneMoveOnEscape);
  }

  function firstEmptySlot(): number | null {
    return reveal(firstFreeLane(maxLanes, isLaneLoaded));
  }

  /** Widen the visible lane list when a drop fills a lane beyond it. */
  function reveal(slot: number | null): number | null {
    if (slot !== null && slot >= laneCount) laneCount = slot + 1;
    return slot;
  }

  function isLaneLoaded(slot: number): boolean {
    return view?.tracks[slot]?.loaded ?? false;
  }

  // Drops are serialized: two at once would both pick the same "next free" lane from a stale
  // snapshot and the second would replace a file the first just loaded. A failed drop is
  // reported instead of leaving the queue stuck on a rejected promise.
  const enqueueDrop = serialQueue((message) => {
    error = message;
  });

  function queueDrop(slot: number | null, paths: string[]): void {
    enqueueDrop(() => dropFiles(slot, paths));
  }

  async function dropFiles(slot: number | null, paths: string[]) {
    if (slot === null) {
      error = "no lane available for the dropped file";
      return;
    }
    // The decoder decides what is audio: it identifies formats from content, so a file without a
    // suffix still loads, and a genuinely unsupported one is reported by the engine.
    // First file lands in the hovered lane, the rest fill the following empty lanes.
    let target: number | null = slot;
    for (const path of paths) {
      if (target === null) break;
      notice = `loading ${fileName(path)}…`;
      try {
        await api.loadTrack(target, path);
        notice = `loaded ${fileName(path)} into track ${target + 1}`;
        error = "";
      } catch (err) {
        error = String(err);
      }
      target = nextEmptySlot(target);
    }
    await refresh();
  }

  function nextEmptySlot(after: number): number | null {
    return reveal(nextFreeLane(after, maxLanes, isLaneLoaded));
  }

  function setLaneCount(next: number): void {
    laneCount = clampLaneCount(next, highestLoadedSlot(view?.tracks), maxLanes);
  }

  async function refreshStatus() {
    try {
      status = await api.audioStatus();
    } catch (err) {
      error = String(err);
    }
  }

  /** Set while a poll is in flight, so a slow engine lock cannot make them pile up. */
  let polling = false;

  /**
   * The master fader's live value during a drag: sixty polls a second would be six times the work
   * of the 10 Hz timer, for a number that timer brings back anyway.
   */
  let masterEcho = $state<number | null>(null);

  async function refresh() {
    // Opening a device or recalling a preset holds the engine lock for seconds. Without this
    // guard every 100 ms tick would queue another `mixer_view` and they would all land at once
    // when the lock frees, painting a burst of stale snapshots.
    if (polling) return;
    polling = true;
    try {
      view = await api.mixerView();
    } catch (err) {
      error = String(err);
    } finally {
      polling = false;
    }
  }

  async function send(action: () => Promise<unknown>) {
    try {
      await action();
      error = "";
      await refresh();
    } catch (err) {
      error = String(err);
      // The notice says what is happening right now. The action did not happen, so the line must
      // not go on claiming "loading X…" beside the error that explains it.
      notice = "";
    }
  }

  /** Set while a switch is being flipped: `pactl` plus a device open is not instant. */
  let togglingExpose = $state(false);

  /** The tooltip for a switch: what it does, or why it cannot be used here. */
  function exposeHint(kind: "output" | "microphone", what: string): string {
    const expose = status?.expose;
    if (!expose?.available) {
      return expose?.reason ?? "publishing audio devices is not available on this system";
    }
    return `Expose as ${kind}: ${what}`;
  }

  async function toggleExposed(kind: "output" | "microphone", on: boolean): Promise<void> {
    togglingExpose = true;
    try {
      const next = await api.setExposed(kind, on);
      if (status) status = { ...status, expose: next };
      error = "";
      // The device list and where the mix plays both moved.
      await loadOutputs();
      notice = next.microphone
        ? `exposed as “${next.source}” — pick it in the other program`
        : on
          ? "mix is playing into the virtual device"
          : "virtual device removed";
    } catch (err) {
      error = String(err);
      notice = "";
    } finally {
      togglingExpose = false;
    }
  }

  /** The diagnostics snapshot, read the first time the panel is opened. */
  let diagnostics = $state<Diagnostics | null>(null);
  let copied = $state(false);

  async function onDiagnostics(open: boolean): Promise<void> {
    if (!open) return;
    try {
      // No `error = ""` here: the error line is the only report of a failed device open or a
      // rejected command, and opening diagnostics to report one must not wipe it.
      diagnostics = await api.diagnostics();
    } catch (err) {
      error = String(err);
    }
  }

  /**
   * Put the report on the clipboard, with a fallback for a webview that refuses the async API.
   *
   * The panel also shows the text as selectable `<pre>`, so a refused clipboard still leaves a way
   * out — which is why a failure here says so instead of silently doing nothing.
   */
  async function copyDiagnostics(): Promise<void> {
    const text = diagnostics?.text ?? "";
    if (text === "") return;
    try {
      await navigator.clipboard.writeText(text);
      copied = true;
      window.setTimeout(() => (copied = false), 1500);
    } catch {
      notice = "the clipboard is not available here — select the text and copy it by hand";
    }
  }

  /** Pick which microphone is played into the virtual device ("" = the mix alone). */
  async function chooseVoice(name: string): Promise<void> {
    try {
      const next = await api.setVoice(name === "" ? null : name);
      if (status) status = { ...status, expose: next };
      error = "";
      notice =
        next.mixed === null
          ? "the virtual microphone carries the mix alone"
          : `mixing in ${next.microphones.find((mic) => mic.name === next.mixed)?.label ?? next.mixed}`;
    } catch (err) {
      error = String(err);
      notice = "";
    }
  }

  async function retryAudio() {
    await send(() => api.reopenAudio());
    await refreshStatus();
  }

  async function loadOutputs(): Promise<void> {
    try {
      outputs = await api.outputStatus();
    } catch (err) {
      error = String(err);
    }
  }

  /**
   * Send the mix to another output, or back to the system default (which also forgets the saved
   * choice). The engine hands the running mix to the new stream: nothing is reloaded, nothing
   * restarts.
   */
  async function chooseOutput(value: string, picker?: HTMLSelectElement): Promise<void> {
    // Re-picking a chosen device that is unplugged changes nothing; it is already waited for.
    if (value !== SYSTEM_DEFAULT && value === outputs?.pinned?.id && !outputs.pinned_connected) {
      return;
    }
    const device = value === SYSTEM_DEFAULT ? null : value;
    const label = outputOptions(outputs).find((option) => option.value === value)?.label ?? value;
    notice = device ? `switching output to ${label}…` : "switching to the system default…";
    try {
      const change = await api.selectOutputDevice(device);
      outputs = change.status;
      error = "";
      // Chosen and saved, but if the device would not open the mix is on the default; the warning
      // line says so, and the notice must not claim otherwise.
      const landed = device === null || change.status.active === device;
      const done = device
        ? landed
          ? `output: ${label} (remembered)`
          : `${label} remembered, but it would not open`
        : "following the system default (saved choice cleared)";
      notice = [done, ...change.warnings].join("; ");
    } catch (err) {
      // The stream did not move; re-read so the picker shows where the mix really is.
      error = String(err);
      notice = "";
      await loadOutputs();
    }
    // The picker's value is one-way: if the state came back unchanged, Svelte has nothing to write
    // and the element would keep showing the rejected pick. Put it back explicitly.
    if (picker) picker.value = selectedOutput(outputs);
    await refreshStatus();
  }

  /** Point a lane at a folder: it plays through it, first entry loaded and paused. */
  async function pickFolder(slot: number) {
    const folder = await open({ directory: true, multiple: false, title: "Play this lane through a folder" });
    if (typeof folder !== "string") return;
    try {
      await api.setTrackPlaylist(slot, folder);
      error = "";
      await refresh();
    } catch (err) {
      error = String(err);
    }
  }

  async function pickFile(slot: number) {
    const picked = await open({
      multiple: false,
      directory: false,
      filters: [{ name: "Audio", extensions: AUDIO_EXTENSIONS }],
    });
    if (typeof picked === "string") {
      // Decoding a long clip takes a while; say so instead of looking stuck.
      notice = `loading ${fileName(picked)}…`;
      await send(async () => {
        await api.loadTrack(slot, picked);
        notice = `loaded ${fileName(picked)} into track ${slot + 1} — press ▶ to hear it`;
      });
    }
  }

  async function savePreset() {
    const path = await save({
      defaultPath: "ambientweaver-preset.json",
      filters: [{ name: "ambientWeaver preset", extensions: ["json"] }],
    });
    if (!path) return;
    await send(async () => {
      await api.savePreset(path);
      notice = `preset saved to ${path}`;
    });
  }

  async function loadPreset() {
    const picked = await open({
      multiple: false,
      directory: false,
      filters: [{ name: "ambientWeaver preset", extensions: ["json"] }],
    });
    if (typeof picked !== "string") return;
    try {
      const warnings = await api.loadPreset(picked);
      notice = warnings.length > 0 ? warnings.join("; ") : `preset loaded from ${picked}`;
      error = "";
    } catch (err) {
      error = String(err);
    }
    await refresh();
  }

  async function crossfade() {
    const durationMs = crossfadeMs(crossfadeSeconds, MAX_TRANSITION_SECONDS * 1000);
    // The notice goes inside the action, so a refused crossfade cannot leave "crossfading…" on the
    // bar beside the error that explains why it did not happen.
    await send(async () => {
      await api.crossfade(crossfadeFrom, crossfadeTo, durationMs);
      notice = `crossfading track ${crossfadeFrom + 1} → ${crossfadeTo + 1} over ${(
        durationMs / 1000
      ).toFixed(1)}s`;
    });
  }

</script>

<main>
  <header>
    <div>
      <h1>
        ambientWeaver{#if status}<span class="version">v{status.version}</span>{/if}
        {#if status?.update}
          <button
            class="stale"
            title="ambientWeaver {status.update.version} is out — click to open its release page"
            onclick={() => void api.openRelease(status!.update!.url).catch((err) => (error = String(err)))}
          >
            update available!
          </button>
        {/if}
        <details class="diagnostics" ontoggle={(event) => void onDiagnostics(event.currentTarget.open)}>
          <summary title="what a bug report needs: build, device, settings, paths">diagnostics</summary>
          {#if diagnostics}
            <pre>{diagnostics.text}</pre>
            <div class="diagnostics-actions">
              <button onclick={copyDiagnostics} title="copy all of it for a bug report">
                {copied ? "copied" : "copy"}
              </button>
              <span class="hint">
                paste this into a bug report — it names the build, the device and the settings
              </span>
            </div>
          {:else}
            <p class="hint">reading…</p>
          {/if}
        </details>
      </h1>
      <p class="device">
        {#if status?.running && status.device}
          {status.device.name} · {status.device.sample_rate} Hz ·
          {status.device.channels} ch · {status.device.sample_format}
          {#if status.device.buffer_frames}({status.device.buffer_frames} frames){/if}
        {:else if status}
          <span class="bad">audio unavailable: {status.error}</span>
        {:else}
          connecting…
        {/if}
        {#if status?.mcp}
          <span class="mcp">· MCP {status.mcp}</span>
        {/if}
      </p>
    </div>
    <div class="presets">
      <label class="output">
        <span>out</span>
        <select
          value={selectedOutput(outputs)}
          title="output device — remembered across restarts; System default forgets it"
          onchange={(event) => void chooseOutput(event.currentTarget.value, event.currentTarget)}
        >
          {#each outputOptions(outputs) as option (option.value)}
            <option value={option.value}>{option.label}</option>
          {/each}
        </select>
      </label>
      {#if outputs?.pinned}
        <button
          class="reset"
          title="forget this device and follow the system default"
          onclick={() => void chooseOutput(SYSTEM_DEFAULT)}>↺</button
        >
      {/if}
      <button onclick={savePreset}>💾 Save preset</button>
      <button onclick={loadPreset}>📥 Load preset</button>
    </div>
  </header>

  {#if outputWarning(outputs)}
    <p class="notice output-warning">{outputWarning(outputs)}</p>
  {/if}

  {#if !(status?.running ?? true) || (view?.stream_errors ?? 0) > 0}
    <p class="bad">
      audio device problem{#if view?.stream_errors}({view.stream_errors} stream errors){/if} —
      <button onclick={retryAudio}>Retry audio</button>
    </p>
  {/if}

  <section class="transport">
    <button onclick={() => send(() => api.setPlaying(true))}>▶ Start all</button>
    <button onclick={() => send(() => api.setPlaying(false))}>⏸ Pause all</button>

    <label
      class="expose"
      title={exposeHint(
        "output",
        "publish the mix as a playback device called “ambientWeaver-mix”, and play into it instead of your speakers — so OBS, a DAW or another program can record it. Your speakers go quiet while this is on",
      )}
    >
      <input
        type="checkbox"
        checked={status?.expose.output ?? false}
        disabled={!status?.expose.available || togglingExpose}
        onchange={(event) => void toggleExposed("output", event.currentTarget.checked)}
      />
      Expose as output
    </label>

    <label
      class="expose"
      title={exposeHint(
        "microphone",
        "publish the mix as a microphone called “ambientWeaver-microphone”, so Discord, Kenku FM or OBS can pick it as an input. It carries whatever plays in the virtual device, so “Expose as output” is what puts the mix there",
      )}
    >
      <input
        type="checkbox"
        checked={status?.expose.microphone ?? false}
        disabled={!status?.expose.available || togglingExpose}
        onchange={(event) => void toggleExposed("microphone", event.currentTarget.checked)}
      />
      Expose as microphone
    </label>

    {#if status?.expose.microphone}
      <label
        class="expose"
        title="which microphone is played into “ambientWeaver-microphone” along with the mix, so whoever listens hears you and the ambience together. Pick none to send the ambience alone"
      >
        mic
        <select
          value={status.expose.mixed ?? ""}
          onchange={(event) => void chooseVoice(event.currentTarget.value)}
        >
          <option value="">— none, mix only —</option>
          {#each status.expose.microphones as microphone (microphone.name)}
            <option value={microphone.name}>
              {microphone.label}{microphone.default ? " (default)" : ""}
            </option>
          {/each}
        </select>
      </label>
    {/if}

    {#if status?.expose.source}
      <span class="expose-source" title="pick this device in the other program">
        → {status.expose.source}
      </span>
    {/if}

    <label class="master">
      Master
      <NumberSlider
        label="Master gain"
        hint="the level everything is mixed to"
        value={masterEcho ?? view?.master_gain_db ?? 0}
        min={-60}
        max={12}
        step={0.5}
        unit="dB"
        onInput={(value) => {
          masterEcho = value;
          void api.setMasterGain(value).catch((err) => (error = String(err)));
        }}
        onCommit={() => (masterEcho = null)}
      />
    </label>
    <div class="meter master-meter" title="master level">
      <span style={`width: ${meterWidth(view?.master_meter ?? 0)}`}></span>
    </div>
  </section>

  <section class="lane-count">
    <strong>TRACKS</strong>
    <button
      aria-label="fewer tracks"
      disabled={laneCount <= laneFloor}
      onclick={() => setLaneCount(laneCount - 1)}>−</button
    >
    <span class="count-label">{laneCount} / {maxLanes || "?"}</span>
    <button
      aria-label="more tracks"
      disabled={laneCount >= maxLanes}
      onclick={() => setLaneCount(laneCount + 1)}>+</button
    >
    {#if laneCount <= laneFloor && laneFloor > MIN_LANES}
      <span class="hint">clear track {laneFloor} to hide it</span>
    {:else}
      <span class="hint">hide the empty lanes to cut clutter</span>
    {/if}
  </section>

  {#each lanes as slot (slot)}
    {#if view?.tracks[slot]}
      <TrackLane
        track={view.tracks[slot]}
        isDropTarget={dropSlot === slot}
        isDragging={dragging}
        isMoveTarget={moveTo === slot && moveFrom !== slot}
        isMoveSource={moveFrom === slot}
        onChange={refresh}
        onError={(message) => (error = message)}
        onPickFile={pickFile}
        onPickFolder={pickFolder}
        onStartMove={startLaneMove}
        slots={lanes}
      />
    {/if}
  {/each}

  <section class="crossfade">
    <strong>CROSSFADE</strong>
    <label>
      from
      <select bind:value={crossfadeFrom} disabled={loadedSlots.length < 2}>
        {#each loadedSlots as slot (slot)}
          <option value={slot}>Track {slot + 1}</option>
        {/each}
      </select>
    </label>
    <label>
      to
      <select bind:value={crossfadeTo} disabled={loadedSlots.length < 2}>
        {#each loadedSlots as slot (slot)}
          <option value={slot}>Track {slot + 1}</option>
        {/each}
      </select>
    </label>
    <label>
      over
      <input
        type="number"
        min="0.1"
        max={MAX_TRANSITION_SECONDS}
        step="0.5"
        bind:value={crossfadeSeconds}
      /> s
    </label>
    <button disabled={loadedSlots.length < 2 || crossfadeFrom === crossfadeTo} onclick={crossfade}>
      Weave it in
    </button>
    <span class="hint">equal-power fades, incoming track restarts from the top</span>
  </section>

  {#if notice && !error}
    <p class="notice">{notice}</p>
  {/if}
  {#if error}
    <p class="bad">{error}</p>
  {/if}
</main>

<style>
  main {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    padding: 1rem 1.25rem 2rem;
  }

  header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 1rem;
  }

  h1 {
    /* The diagnostics panel hangs off this box; with no positioned ancestor it landed a screen
       down, so the header had no way to open it. */
    position: relative;
    margin: 0;
    font-size: 1.15rem;
    letter-spacing: 0.08em;
    text-transform: uppercase;
  }

  .device {
    margin: 0.2rem 0 0;
    color: var(--text-dim);
    font-size: 0.8rem;
  }

  /* Quiet enough to ignore, present enough that a beta report can name the build. */
  .diagnostics > summary {
    margin-left: 0.6rem;
    color: var(--text-faint);
    font-size: 0.7rem;
    font-variant: normal;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    list-style: none;
    cursor: pointer;
  }

  .diagnostics {
    position: absolute;
    top: 100%;
    left: 0;
    z-index: 20;
    margin-top: 0.25rem;
    /* The heading is uppercased and spaced; the report under it is a list of paths, which is not. */
    text-transform: none;
    letter-spacing: normal;
  }

  .diagnostics[open] > summary {
    color: var(--accent);
  }

  .diagnostics pre {
    max-width: min(90vw, 60rem);
    margin: 0.4rem 0 0;
    padding: 0.6rem 0.75rem;
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    background: var(--panel-sunk);
    color: var(--text);
    font-size: 0.72rem;
    line-height: 1.5;
    overflow-x: auto;
    user-select: text;
  }

  .diagnostics-actions {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    margin-top: 0.35rem;
  }

  .stale {
    margin-left: 0.5rem;
    padding: 0;
    border: none;
    background: none;
    color: var(--danger);
    font: inherit;
    font-size: 0.72rem;
    font-weight: 600;
    letter-spacing: 0.02em;
    text-transform: uppercase;
    cursor: pointer;
  }

  .stale:hover {
    text-decoration: underline;
  }

  .version {
    margin-left: 0.5rem;
    color: var(--text-faint);
    font-size: 0.75rem;
    letter-spacing: 0.04em;
    text-transform: none;
  }

  .mcp {
    color: var(--text-faint);
  }

  .presets {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }

  .output {
    display: flex;
    align-items: center;
    gap: 0.35rem;
    font-size: 0.75rem;
    color: var(--text-dim);
  }

  .presets .reset {
    padding: 0.1rem 0.4rem;
  }

  .output select {
    max-width: 15rem;
    padding: 0.2rem 0.3rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    font: inherit;
  }

  .transport,
  .lane-count,
  .crossfade {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    flex-wrap: wrap;
    padding: 0.6rem 0.75rem;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 8px;
    font-size: 0.78rem;
  }

  .lane-count {
    gap: 0.4rem;
  }

  .lane-count .count-label {
    min-width: 3.2rem;
    text-align: center;
    color: var(--text-muted);
    font-variant-numeric: tabular-nums;
  }

  .lane-count strong {
    letter-spacing: 0.08em;
    font-size: 0.72rem;
    color: var(--text-dim);
    margin-right: 0.35rem;
  }

  .crossfade strong {
    letter-spacing: 0.08em;
    font-size: 0.72rem;
    color: var(--text-dim);
  }

  label {
    display: flex;
    align-items: center;
    gap: 0.35rem;
    color: var(--text-muted);
  }

  .expose {
    display: inline-flex;
    align-items: center;
    gap: 0.3rem;
    font-size: 0.8rem;
    color: var(--text-muted);
  }
  .expose-source {
    font-size: 0.72rem;
    color: var(--text-faint);
    white-space: nowrap;
  }

  .master {
    margin-left: auto;
  }

  input[type="number"] {
    width: 64px;
    padding: 0.15rem 0.3rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
  }

  select {
    padding: 0.15rem 0.3rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    font-size: 0.78rem;
  }

  button {
    cursor: pointer;
    padding: 0.3rem 0.6rem;
    color: var(--text);
    background: var(--border);
    border: 1px solid var(--border-strong);
    border-radius: 6px;
    font-size: 0.78rem;
  }

  button:hover:not(:disabled) {
    border-color: var(--accent);
  }

  button:disabled {
    opacity: 0.4;
    cursor: default;
  }

  .meter {
    height: 6px;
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

  .master-meter {
    flex: 0 0 140px;
  }

  .hint {
    color: var(--text-faint);
    font-size: 0.72rem;
  }

  .notice {
    color: var(--text-dim);
    font-size: 0.8rem;
    margin: 0;
  }

  .bad {
    color: var(--danger);
    font-size: 0.8rem;
  }
</style>
