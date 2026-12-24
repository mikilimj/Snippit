import { basename } from "./libraryPaths";

const MAX_LISTED_REJECTIONS = 3;

/** Human notice for dropped picks the Add dialog could not accept. */
export function unsupportedDropNotice(rejected: string[]): string | null {
  if (rejected.length === 0) return null;
  const names = [...new Set(rejected.map(basename))];
  const listed = names.slice(0, MAX_LISTED_REJECTIONS).join(", ");
  const extra = names.length - MAX_LISTED_REJECTIONS;
  const suffix = extra > 0 ? ` and ${extra} more` : "";
  return `Skipped ${names.length} unsupported item${names.length === 1 ? "" : "s"}: ${listed}${suffix}. Only video files and folders can be added.`;
}
