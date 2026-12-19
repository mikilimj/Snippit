import type { ImportResult } from "./api";

export function importSummary({ total, added, skipped }: ImportResult): string {
  if (total === 0 && skipped === 0) return "No videos found.";
  const parts = [`Added ${added} clip${added === 1 ? "" : "s"}.`];
  if (skipped > 0) parts.push(`${skipped} already in the library.`);
  if (total > added) parts.push(`${total - added} couldn't be added.`);
  return parts.join(" ");
}
