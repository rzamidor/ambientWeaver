import assert from "node:assert/strict";
import { test } from "node:test";

import { atEnd, fileName, folderName, headerLabel, position } from "../src/lib/playlist.ts";
import type { PlaylistView } from "../src/lib/types.ts";

function view(index: number, names: string[]): PlaylistView {
  return {
    folder: "/home/you/audio/rain",
    entries: names.map((name, at) => ({ index: at, name, path: `/home/you/audio/rain/${name}` })),
    index,
    autoplay: true,
  };
}

test("the folder's name is its last segment, whatever the separator", () => {
  assert.equal(folderName("/home/you/audio/rain"), "rain");
  assert.equal(folderName("C:\\Users\\you\\Music\\rain\\"), "rain");
  assert.equal(folderName("/home/you/audio/rain/"), "rain");
  assert.equal(folderName(null), "folder");
});

test("a file name survives either separator", () => {
  // The notices shorten a path to a name; a Windows path must not come out whole.
  assert.equal(fileName("C:\\Users\\you\\Music\\rain.mp3"), "rain.mp3");
  assert.equal(fileName("/home/you/music/rain.mp3"), "rain.mp3");
  assert.equal(fileName("rain.mp3"), "rain.mp3");
  assert.equal(fileName(""), null);
  assert.equal(fileName(null), null);
});

test("the position counts from one and survives a stale index", () => {
  assert.equal(position(view(0, ["a", "b", "c"])), "1 / 3");
  assert.equal(position(view(2, ["a", "b", "c"])), "3 / 3");
  assert.equal(position(view(99, ["a", "b", "c"])), "3 / 3", "the panel never says 100 / 3");
  assert.equal(position(view(0, [])), "0 / 0");
});

test("the last entry is the end, not a loop", () => {
  assert.equal(atEnd(view(1, ["a", "b", "c"])), false);
  assert.equal(atEnd(view(2, ["a", "b", "c"])), true, "the playlist stops, it does not wrap");
  assert.equal(atEnd(view(0, [])), false);
});

test("the header names the folder and the position", () => {
  assert.equal(headerLabel(view(0, ["a", "b"])), "rain · 1 / 2");
});
