import assert from "node:assert/strict";
import { test } from "node:test";

import {
  SYSTEM_DEFAULT,
  outputOptions,
  outputWarning,
  selectedOutput,
} from "../src/lib/outputs.ts";
import type { OutputStatus } from "../src/lib/types.ts";

const SHARKOON = "pipewire:alsa_output.usb-Sharkoon";

function status(overrides: Partial<OutputStatus> = {}): OutputStatus {
  return {
    devices: [
      { id: "pipewire:easyeffects_sink", name: "Easy Effects Sink", label: "Easy Effects Sink" },
      { id: SHARKOON, name: "Sharkoon Gaming DAC", label: "Sharkoon Gaming DAC" },
    ],
    default_id: "pipewire:easyeffects_sink",
    pinned: null,
    pinned_connected: false,
    active: null,
    streaming: true,
    ...overrides,
  };
}

test("the system default comes first and names where it points", () => {
  const options = outputOptions(status());
  assert.deepEqual(options[0], {
    value: SYSTEM_DEFAULT,
    label: "System default → Easy Effects Sink",
  });
  assert.deepEqual(
    options.slice(1).map((option) => option.value),
    ["pipewire:easyeffects_sink", SHARKOON],
  );
});

test("without a known default it is just the system default", () => {
  assert.equal(outputOptions(status({ default_id: null }))[0].label, "System default");
  assert.deepEqual(outputOptions(null), [{ value: SYSTEM_DEFAULT, label: "System default" }]);
});

test("options are keyed by id, so devices sharing a name both show", () => {
  const options = outputOptions(
    status({
      devices: [
        { id: "pipewire:a", name: "USB DAC", label: "USB DAC" },
        { id: "pipewire:b", name: "USB DAC", label: "USB DAC (2)" },
      ],
    }),
  );
  const values = options.map((option) => option.value);
  assert.equal(new Set(values).size, values.length, "every option value is unique");
  assert.deepEqual(
    options.map((option) => option.label),
    ["System default", "USB DAC", "USB DAC (2)"],
  );
});

test("a chosen device that is unplugged stays selected and is marked", () => {
  const away = status({
    devices: status().devices.filter((device) => device.id !== SHARKOON),
    pinned: { id: SHARKOON, name: "Sharkoon Gaming DAC" },
    pinned_connected: false,
  });
  assert.equal(selectedOutput(away), SHARKOON);
  assert.deepEqual(outputOptions(away).at(-1), {
    value: SHARKOON,
    label: "Sharkoon Gaming DAC (not connected)",
  });
  assert.match(outputWarning(away) ?? "", /Sharkoon Gaming DAC is not connected/);
});

test("a chosen device that is connected but would not open is not claimed", () => {
  // The backend fell back to the default because opening the device failed.
  const fallback = status({
    pinned: { id: SHARKOON, name: "Sharkoon Gaming DAC" },
    pinned_connected: true,
    active: null,
  });
  assert.match(outputWarning(fallback) ?? "", /Sharkoon Gaming DAC would not open/);
});

test("a connected choice, or none, needs no warning", () => {
  assert.equal(outputWarning(status()), null);
  const connected = status({
    pinned: { id: SHARKOON, name: "Sharkoon Gaming DAC" },
    pinned_connected: true,
    active: SHARKOON,
  });
  assert.equal(outputWarning(connected), null);
  assert.equal(selectedOutput(connected), SHARKOON);
  assert.equal(
    outputOptions(connected).filter((option) => option.value === SHARKOON).length,
    1,
    "a connected choice is listed once",
  );
});
