import { basename, clipsDir } from "./libraryPaths";

// Which source folders the grid is showing. A source is a filesystem root the
// app indexes from: `Clips/`, the watch-mode folder, or a watched extra.
//
// `All` is a master switch over a snapshot: turning it on keeps the individual
// picks so turning it off can restore them. Clicking a row while All is on
// starts a fresh individual set with just that row — the row the user aimed at,
// not "everything except this one".

export interface Source {
  key: string;
  label: string;
  path: string;
}

/** Preserve the Clips/ label when more than one setting names the same folder. */
export function librarySources(root: string, watched: string | null, extras: string[]): Source[] {
  const sources = new Map<string, Source>();
  for (const path of [clipsDir(root), watched, ...extras]) {
    if (!path) continue;
    const key = normalize(path).replace(/\/+$/, "") || "/";
    if (!sources.has(key)) {
      sources.set(key, { key, path, label: sources.size === 0 ? "Clips/" : basename(path) });
    }
  }
  return [...sources.values()];
}

export interface SourceFilter {
  /** Master switch: every source is visible. */
  all: boolean;
  /** The effective individual picks; when All is on this mirrors the source keys. */
  picked: string[];
  /** The individual picks to restore when All is switched off. */
  snapshot: string[];
}

/** The grid starts showing everything. */
export function allSelected(keys: string[]): SourceFilter {
  return { all: true, picked: [...keys], snapshot: [...keys] };
}

export function toggleAll(s: SourceFilter, keys: string[]): SourceFilter {
  if (s.all) return { all: false, picked: [...s.snapshot], snapshot: [...s.snapshot] };
  return { all: true, picked: [...keys], snapshot: [...s.picked] };
}

export function toggleSource(s: SourceFilter, key: string): SourceFilter {
  // With All on, a row click means "only this one" rather than "turn this off".
  const picked = s.all
    ? [key]
    : s.picked.includes(key)
      ? s.picked.filter(k => k !== key)
      : [...s.picked, key];
  return { all: false, picked, snapshot: [...picked] };
}

/** The source list was reloaded (settings changed): drop keys that vanished. */
export function reconcileSelection(s: SourceFilter, keys: string[]): SourceFilter {
  const known = new Set(keys);
  if (s.all) return { all: true, picked: [...keys], snapshot: s.snapshot.filter(k => known.has(k)) };
  return {
    all: false,
    picked: s.picked.filter(k => known.has(k)),
    snapshot: s.snapshot.filter(k => known.has(k)),
  };
}

function normalize(path: string): string {
  return path.replace(/\\/g, "/");
}

/**
 * The source a clip belongs to, or null when it lives outside every known
 * folder (a file opened in place or picked from elsewhere). The deepest root
 * wins, so one source nested inside another still resolves correctly.
 */
export function sourceKeyForPath(path: string, sources: Source[]): string | null {
  const clip = normalize(path);
  let best: string | null = null;
  let bestLen = 0;
  for (const source of sources) {
    const root = normalize(source.path).replace(/\/+$/, "") || "/";
    const prefix = root === "/" ? root : `${root}/`;
    if (clip === root || clip.startsWith(prefix)) {
      if (root.length > bestLen) {
        best = source.key;
        bestLen = root.length;
      }
    }
  }
  return best;
}

/** Applies the filter to the current view's clips. Clips outside every source are hidden once a filter is active. */
export function filterClips<T extends { path: string }>(
  clips: T[],
  sources: Source[],
  filter: SourceFilter,
): T[] {
  if (filter.all) return clips;
  const picked = new Set(filter.picked);
  return clips.filter(clip => {
    const key = sourceKeyForPath(clip.path, sources);
    return key !== null && picked.has(key);
  });
}
