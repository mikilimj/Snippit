// The playhead is read from the <video> once per animation frame. Publishing
// every read would re-render the transport and the timetable 60 times a second
// for changes too small to see, so the clock only reports a new position once it
// has moved by a visible amount.

/**
 * Half a frame at 30fps (~33ms): the smallest movement that is indistinguishable
 * from standing still on screen. Below it the clock keeps the previous value.
 */
export const PLAYHEAD_EPSILON_SECS = 0.03;

/**
 * True when `next` is far enough from `prev` to be worth publishing.
 *
 * Direction-agnostic, so seeking backwards reports immediately; a non-finite
 * read (an element mid-teardown) never displaces a good position.
 */
export function hasPlayheadMoved(prev: number, next: number): boolean {
  if (!Number.isFinite(next)) return false;
  return Math.abs(next - prev) >= PLAYHEAD_EPSILON_SECS;
}
