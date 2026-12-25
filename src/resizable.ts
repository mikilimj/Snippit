export function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

// Parses a raw localStorage value into a clamped size. Falls back to a
// (clamped) default when the value is missing, non-numeric, or NaN.
export function parseStoredSize(
  raw: string | null,
  fallback: number,
  min: number,
  max: number
): number {
  const parsed = raw === null ? NaN : Number(raw);
  if (Number.isNaN(parsed)) return clamp(fallback, min, max);
  return clamp(parsed, min, max);
}

// Largest preview height (in the persisted vh unit) that fits `availablePx`
// inside the inline editor. Falls back to the current ceiling before layout
// has a measurable viewport.
export function fitPreviewHeightVh(
  availablePx: number,
  viewportPx: number,
  min: number,
  max: number,
): number {
  if (!Number.isFinite(availablePx) || !Number.isFinite(viewportPx) || viewportPx <= 0) {
    return max;
  }
  return clamp((availablePx / viewportPx) * 100, min, max);
}

// Pixel budget left for the inline preview after the modal chrome — including
// an export footer nested inside a side-by-side pane — takes its share.
export function previewHeightBudgetPx(
  viewportHeight: number,
  backdropPadding: number,
  modalBorder: number,
  headerHeight: number,
  footerHeight: number,
  bodyPadding: number,
): number {
  return viewportHeight - backdropPadding - modalBorder
    - headerHeight - footerHeight - bodyPadding;
}

const PREVIEW_SNAP_DISTANCE_PX = 12;

export function snapPreviewHeightVh(
  size: number,
  fullWidthHeightPx: number,
  viewportPx: number,
  min: number,
  max: number
): number {
  if (viewportPx <= 0 || !Number.isFinite(fullWidthHeightPx)) return size;
  const target = Math.min(max, (fullWidthHeightPx / viewportPx) * 100);
  const distancePx = (Math.abs(size - target) * viewportPx) / 100;
  return target >= min && distancePx <= PREVIEW_SNAP_DISTANCE_PX ? target : size;
}

export function resizeFromKey(
  key: string,
  axis: "x" | "y",
  size: number,
  min: number,
  max: number,
): number | undefined {
  if (key === "Home") return min;
  if (key === "End") return max;
  const smaller = axis === "y" ? "ArrowDown" : "ArrowLeft";
  const larger = axis === "y" ? "ArrowUp" : "ArrowRight";
  const step = axis === "y" ? 5 : 20;
  if (key === smaller) return clamp(size - step, min, max);
  if (key === larger) return clamp(size + step, min, max);
  return undefined;
}
