import { describe, expect, it } from "vitest";
import { hasPlayheadMoved, PLAYHEAD_EPSILON_SECS } from "./playhead";

describe("hasPlayheadMoved", () => {
  it("ignores sub-frame jitter", () => {
    expect(hasPlayheadMoved(10, 10)).toBe(false);
    expect(hasPlayheadMoved(10, 10 + PLAYHEAD_EPSILON_SECS / 2)).toBe(false);
  });

  it("reports movement beyond the threshold", () => {
    expect(hasPlayheadMoved(10, 10 + PLAYHEAD_EPSILON_SECS * 2)).toBe(true);
    expect(hasPlayheadMoved(10, 11)).toBe(true);
  });

  it("reports a seek backwards immediately", () => {
    expect(hasPlayheadMoved(10, 3)).toBe(true);
  });

  it("keeps the last good position when the read is not a number", () => {
    expect(hasPlayheadMoved(10, NaN)).toBe(false);
    expect(hasPlayheadMoved(10, Infinity)).toBe(false);
  });
});
