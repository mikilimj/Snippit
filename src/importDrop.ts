import { basename } from "./libraryPaths";

const MAX_LISTED_REJECTIONS = 3;

/** Human notice for dropped picks the Add dialog could not accept. */
export function unsupportedDropNotice(rejected: string[]): string | null {
  if (rejected.length === 0) return null;
  const paths = [...new Set(rejected)];
  const names = [...new Set(paths.map(basename))];
  const listedNames = names.slice(0, MAX_LISTED_REJECTIONS);
  const listed = listedNames.join(", ");
  const extra = paths.length - listedNames.length;
  const suffix = extra > 0 ? ` and ${extra} more` : "";
  return `Skipped ${paths.length} unsupported item${paths.length === 1 ? "" : "s"}: ${listed}${suffix}. Only video files and folders can be added.`;
}
