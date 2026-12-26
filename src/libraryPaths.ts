// Clip paths relative to the app's own `Clips/` folder. This is the key the
// sync index stores, and it is also what tells an "imported into Snippit" copy
// apart from a file the user simply opened in place from another folder.

// A clip's rel-name: its path relative to `<root>/Clips/`, `/`-separated —
// the key sync_state stores. null when the clip lives outside the Clips folder.
export function clipRelName(appRoot: string | null | undefined, path: string): string | null {
  if (typeof appRoot !== "string") return null;
  const normalizedRoot = appRoot.replace(/\\/g, "/").replace(/\/+$/, "");
  const prefix = `${normalizedRoot}/Clips/`;
  const normalizedPath = path.replace(/\\/g, "/");
  const windowsRoot = /^[a-z]:\//i.test(prefix) || prefix.startsWith("//");
  const prefixMatches = windowsRoot
    ? normalizedPath.slice(0, prefix.length).toLowerCase() === prefix.toLowerCase()
    : normalizedPath.startsWith(prefix);
  if (!prefixMatches) return null;
  const relative = normalizedPath.slice(prefix.length);
  return relative.split("/").every(part => part && part !== "." && part !== "..") ? relative : null;
}

/** Present managed recordings stay indexed. A confirmed missing recording can be forgotten. */
export function canRemoveIndexOnly(
  appRoot: string | null | undefined,
  path: string,
  confirmedMissing = false,
): boolean {
  return confirmedMissing || clipRelName(appRoot, path) === null;
}

/** Last path segment, for labelling a folder without its full path. */
export function basename(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

/** The app's own clip folder, using the separator the root already uses. */
export function clipsDir(appRoot: string): string {
  const trimmed = appRoot.replace(/[\\/]+$/, "");
  return trimmed.includes("\\") ? `${trimmed}\\Clips` : `${trimmed}/Clips`;
}
