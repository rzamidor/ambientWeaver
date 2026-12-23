// The output picker, as data: which options it shows, which one is selected, and what to say about
// it. Kept out of the component so it can be tested without a window.

import type { OutputStatus } from "./types";

/** The picker value that means "follow the system default". */
export const SYSTEM_DEFAULT = "";

/** Event the backend sends whenever devices or the choice change. */
export const OUTPUT_EVENT = "output-changed";

/**
 * Event the backend sends when the startup update check finds a newer release.
 *
 * It arrives by event rather than by poll because the check is a network round trip: it usually
 * finishes a moment after the window has drawn, and failing it says nothing at all.
 */
export const UPDATE_EVENT = "update-available";

export type OutputOption = {
  value: string;
  label: string;
};

/**
 * Picker entries: the system default first (naming the device it points to, when known), then
 * every connected device by its label. A chosen device that is unplugged stays in the list, marked,
 * so the picker never claims the mix is somewhere it is not.
 */
export function outputOptions(status: OutputStatus | null): OutputOption[] {
  const devices = status?.devices ?? [];
  const target = devices.find((device) => device.id === status?.default_id);
  const options: OutputOption[] = [
    {
      value: SYSTEM_DEFAULT,
      label: target ? `System default → ${target.label}` : "System default",
    },
    ...devices.map((device) => ({ value: device.id, label: device.label })),
  ];
  const pinned = status?.pinned;
  if (pinned && !devices.some((device) => device.id === pinned.id)) {
    options.push({ value: pinned.id, label: `${pinned.name} (not connected)` });
  }
  return options;
}

/** The picker's value: the chosen device, or the system default. */
export function selectedOutput(status: OutputStatus | null): string {
  return status?.pinned?.id ?? SYSTEM_DEFAULT;
}

/**
 * A line for the notice bar whenever the mix is not on the chosen device, or null when it is (or
 * nothing is chosen). Two ways that happens: the device is unplugged, or it is there but would not
 * open (busy, half-initialised) and the default stood in.
 */
export function outputWarning(status: OutputStatus | null): string | null {
  const pinned = status?.pinned;
  if (!status || !pinned) return null;
  if (!status.pinned_connected) {
    return `${pinned.name} is not connected — playing on the system default until it is back`;
  }
  if (status.streaming && status.active !== pinned.id) {
    return `${pinned.name} would not open — playing on the system default for now`;
  }
  return null;
}
