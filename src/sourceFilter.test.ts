import { describe, expect, it } from "vitest";
import {
  allSelected,
  filterClips,
  librarySources,
  reconcileSelection,
  sourceKeyForPath,
  toggleAll,
  toggleSource,
  type Source,
  type SourceFilter,
} from "./sourceFilter";

const KEYS = ["clips", "recordings", "desktop"];

describe("selection state", () => {
  it("starts with every source picked", () => {
    expect(allSelected(KEYS)).toEqual({ all: true, picked: KEYS, snapshot: KEYS });
  });

  it("toggles one row when All is off", () => {
    const one = toggleSource(allSelected(KEYS), "recordings");
    expect(one).toEqual({ all: false, picked: ["recordings"], snapshot: ["recordings"] });

    const two = toggleSource(one, "desktop");
    expect(two.picked).toEqual(["recordings", "desktop"]);

    const oneAgain = toggleSource(two, "desktop");
    expect(oneAgain.picked).toEqual(["recordings"]);
    expect(oneAgain.all).toBe(false);
  });

  it("with All on, a row click leaves only that row (not everything minus it)", () => {
    const s = toggleSource(allSelected(KEYS), "desktop");
    expect(s.all).toBe(false);
    expect(s.picked).toEqual(["desktop"]);
  });

  it("restores the last individual picks when All is switched off", () => {
    let s: SourceFilter = allSelected(KEYS);
    s = toggleSource(s, "recordings");
    s = toggleSource(s, "desktop");
    s = toggleAll(s, KEYS);
    expect(s.all).toBe(true);
    expect(s.picked).toEqual(KEYS);

    s = toggleAll(s, KEYS);
    expect(s.all).toBe(false);
    expect(s.picked).toEqual(["recordings", "desktop"]);
  });

  it("a row click after All resets what All restores", () => {
    let s = allSelected(KEYS);
    s = toggleAll(s, KEYS); // off, snapshot is everything
    s = toggleSource(s, "clips"); // everything except clips
    s = toggleAll(s, KEYS); // on
    s = toggleAll(s, KEYS); // off
    expect(s.picked).toEqual(["recordings", "desktop"]);
  });

  it("drops keys that vanish when the source list reloads", () => {
    let s = toggleSource(allSelected(KEYS), "clips");
    s = toggleSource(s, "desktop");
    const after = reconcileSelection(s, ["clips", "recordings"]);
    expect(after.picked).toEqual(["clips"]);
    expect(after.snapshot).toEqual(["clips"]);
    expect(after.all).toBe(false);
  });
});

const SOURCES: Source[] = [
  { key: "/lib/Clips", label: "Clips/", path: "/lib/Clips" },
  { key: "/rec", label: "rec", path: "/rec" },
  { key: "/rec/nested", label: "nested", path: "/rec/nested" },
];

it("combines the library, watched and extra sources without duplicate folders", () => {
  expect(librarySources("/lib", "/rec", ["/lib/Clips/", "/rec/nested"])).toEqual(SOURCES);
  expect(librarySources("C:\\home", null, ["C:/home/Clips"])).toHaveLength(1);
});

describe("sourceKeyForPath", () => {
  it("finds the source a clip lives under", () => {
    expect(sourceKeyForPath("/lib/Clips/a.mp4", SOURCES)).toBe("/lib/Clips");
    expect(sourceKeyForPath("/rec/a.mp4", SOURCES)).toBe("/rec");
  });

  it("picks the deepest root when sources nest", () => {
    expect(sourceKeyForPath("/rec/nested/a.mp4", SOURCES)).toBe("/rec/nested");
  });

  it("is null outside every source", () => {
    expect(sourceKeyForPath("/elsewhere/a.mp4", SOURCES)).toBeNull();
    expect(sourceKeyForPath("/lib/Clips2/a.mp4", SOURCES)).toBeNull();
  });

  it("normalises Windows separators and trailing slashes", () => {
    const win: Source[] = [{ key: "c", label: "Clips/", path: "C:\\Snippit\\Clips\\" }];
    expect(sourceKeyForPath("C:\\Snippit\\Clips\\a.mp4", win)).toBe("c");
    expect(sourceKeyForPath("C:\\Snippit\\Clips2\\a.mp4", win)).toBeNull();
  });
});

describe("filterClips", () => {
  const clips = [
    { path: "/lib/Clips/a.mp4" },
    { path: "/rec/b.mp4" },
    { path: "/rec/nested/c.mp4" },
    { path: "/elsewhere/d.mp4" },
  ];

  it("shows every clip while All is on", () => {
    const all = allSelected(SOURCES.map(s => s.key));
    expect(filterClips(clips, SOURCES, all)).toBe(clips);
  });

  it("keeps only the picked sources and hides clips outside them", () => {
    const filter = toggleSource(allSelected(SOURCES.map(s => s.key)), "/rec");
    expect(filterClips(clips, SOURCES, filter).map(c => c.path)).toEqual(["/rec/b.mp4"]);
  });

  it("includes clips under / unless they belong to a deeper source", () => {
    const sources = [{ key: "/", label: "/", path: "/" }, ...SOURCES];
    const filter = toggleSource(allSelected(sources.map(s => s.key)), "/");
    const rootClips = [...clips, { path: "/at-root.mp4" }];
    expect(filterClips(rootClips, sources, filter).map(c => c.path)).toEqual([
      "/elsewhere/d.mp4",
      "/at-root.mp4",
    ]);
  });

  it("composes several picked sources", () => {
    let filter = toggleSource(allSelected(SOURCES.map(s => s.key)), "/rec/nested");
    filter = toggleSource(filter, "/lib/Clips");
    expect(filterClips(clips, SOURCES, filter).map(c => c.path)).toEqual([
      "/lib/Clips/a.mp4",
      "/rec/nested/c.mp4",
    ]);
  });

  it("shows nothing when the individual set is empty", () => {
    const empty: SourceFilter = { all: false, picked: [], snapshot: [] };
    expect(filterClips(clips, SOURCES, empty)).toEqual([]);
  });
});
