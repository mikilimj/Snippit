// Timecode formatting shared by the transport bar and the trim slider. Tenths of
// a second are enough to line a playhead up with a cut, and the short form keeps
// the readouts stable in width (tabular numerals).
export function formatTimecode(secs: number): string {
  const total = Number.isFinite(secs) && secs > 0 ? secs : 0;
  // Scale before splitting off the fraction so 1.2 doesn't become 1.1.
  const tenths = Math.floor(total * 10);
  const m = Math.floor(tenths / 600);
  const s = Math.floor(tenths / 10) % 60;
  const d = tenths % 10;
  return `${m}:${s.toString().padStart(2, "0")}.${d}`;
}
