// Resolving an in-place rename: what a committed draft should become. Both the
// grid card and the popup header rename on the spot, so the trim / empty / no-op
// rules live here once instead of twice.

/**
 * The name to persist when a rename is committed, or null when there is nothing
 * to do — an empty draft, or one that would rewrite the clip with the name it
 * already carries. Surrounding whitespace never reaches the library.
 */
export function resolveRename(draft: string, current: string): string | null {
  const name = draft.trim();
  if (name === "" || name === current) return null;
  return name;
}
