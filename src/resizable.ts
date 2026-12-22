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
