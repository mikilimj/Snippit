// Pointer/keyboard → clip-time maths for the timeline. Kept out of the component
// so the clamping rules can be unit-tested without a DOM.

/** Horizontal extent of the scrub target, in client pixels. */
export interface ScrubRect {
  left: number;
  width: number;
}

/** Seconds an arrow key moves the playhead, and the widened step with Shift. */
export const SEEK_STEP_SECS = 1;
export const SEEK_STEP_SECS_COARSE = 10;

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

/**
 * Where a pointer at `clientX` points on the clip.
 *
 * Pointer capture keeps the gesture alive after the pointer leaves the bar, so
 * an out-of-range x is clamped to the clip's ends instead of being discarded —
 * dragging past the right edge trims to the end, not to wherever the pointer
 * last happened to be over the bar.
 */
export function timeAtClientX(clientX: number, rect: ScrubRect, duration: number): number {
  if (duration <= 0 || rect.width <= 0) return 0;
  return clamp((clientX - rect.left) / rect.width, 0, 1) * duration;
}

/**
 * The time a timeline keypress should jump to, or null when the key is not the
 * timeline's to handle.
 *
 * Arrow keys move by a second, ten with `coarse` (Shift); Home/End jump to the
 * clip's ends. The result is always clamped into `0..duration`, so the same map
 * serves the playhead and both trim handles.
 */
export function timeForKey(
  key: string,
  from: number,
  duration: number,
  coarse = false,
): number | null {
  if (duration <= 0) return null;
  const step = coarse ? SEEK_STEP_SECS_COARSE : SEEK_STEP_SECS;
  switch (key) {
    case "ArrowRight":
      return clamp(from + step, 0, duration);
    case "ArrowLeft":
      return clamp(from - step, 0, duration);
    case "Home":
      return 0;
    case "End":
      return duration;
    default:
      return null;
  }
}

export interface TrimHandleGrab {
  pointerId: number;
  clientX: number;
  time: number;
  width: number;
}

export function timeForHandleDrag(grab: TrimHandleGrab, pointerId: number, x: number, duration: number): number | null {
  if (grab.pointerId !== pointerId || grab.width <= 0 || duration <= 0) return null;
  return clamp(grab.time + (x - grab.clientX) * duration / grab.width, 0, duration);
}
