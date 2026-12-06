// The playlist panel's rules, kept out of the component so `node --test` can reach them.

import type { PlaylistView, TrackView } from "./types";

/**
 * The last segment of a path — the file or folder name.
 *
 * Splits on both separators: a Windows dialog hands back `C:\Music\rain.mp3`, and code that only
 * knows `/` shows the whole path where a name belongs.
 */
export function fileName(path: string | null | undefined): string | null {
  if (!path) return null;
  const parts = path.split(/[\\/]+/).filter((part) => part.length > 0);
  return parts[parts.length - 1] ?? path;
}

/** The folder's last path segment, for the panel header. */
export function folderName(folder: string | null | undefined): string {
  return fileName(folder) ?? "folder";
}

/** "3 / 12", the position of the loaded entry in the folder. */
export function position(view: Pick<PlaylistView, "index" | "entries">): string {
  const total = view.entries.length;
  if (total === 0) return "0 / 0";
  const current = Math.min(Math.max(view.index, 0), total - 1) + 1;
  return `${current} / ${total}`;
}

/**
 * What the lane's last entry means: the end of the playlist, not a loop.
 *
 * The engine stops at the end of the list (a folder is a sequence, and its end is the end), so the
 * panel says so instead of leaving the user waiting for a track that will not come.
 */
export function atEnd(view: Pick<PlaylistView, "index" | "entries">): boolean {
  return view.entries.length > 0 && view.index >= view.entries.length - 1;
}

/** Header line for the panel: the folder, and where in it the lane is. */
export function headerLabel(view: PlaylistView): string {
  const name = folderName(view.folder);
  return `${name} · ${position(view)}`;
}
