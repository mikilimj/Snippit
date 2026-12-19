import { describe, expect, it } from "vitest";
import { SEEK_STEP_SECS_COARSE, timeAtClientX, timeForKey } from "./timelineGeometry";

const BAR = { left: 100, width: 400 };
const DURATION = 20;

describe("timeAtClientX", () => {
  it("maps the bar's ends to the clip's ends", () => {
    expect(timeAtClientX(100, BAR, DURATION)).toBe(0);
    expect(timeAtClientX(500, BAR, DURATION)).toBe(20);
  });

  it("maps the middle of the bar to the middle of the clip", () => {
    expect(timeAtClientX(300, BAR, DURATION)).toBe(10);
  });

  it("clamps a pointer that runs off either end (pointer capture keeps the drag)", () => {
    expect(timeAtClientX(-500, BAR, DURATION)).toBe(0);
    expect(timeAtClientX(9999, BAR, DURATION)).toBe(20);
  });

  it("collapses to zero without a measurable bar or clip", () => {
    expect(timeAtClientX(300, { left: 100, width: 0 }, DURATION)).toBe(0);
    expect(timeAtClientX(300, BAR, 0)).toBe(0);
  });
});

describe("timeForKey", () => {
  it("moves the playhead a second per arrow press", () => {
    expect(timeForKey("ArrowRight", 10, DURATION)).toBe(11);
    expect(timeForKey("ArrowLeft", 10, DURATION)).toBe(9);
  });

  it("moves ten seconds when coarse (Shift)", () => {
    expect(timeForKey("ArrowRight", 2, DURATION, true)).toBe(2 + SEEK_STEP_SECS_COARSE);
    expect(timeForKey("ArrowLeft", 15, DURATION, true)).toBe(5);
  });

  it("clamps at both ends of the clip", () => {
    expect(timeForKey("ArrowRight", 19.5, DURATION)).toBe(20);
    expect(timeForKey("ArrowLeft", 0.5, DURATION, true)).toBe(0);
  });

  it("jumps to the ends on Home/End", () => {
    expect(timeForKey("Home", 12, DURATION)).toBe(0);
    expect(timeForKey("End", 12, DURATION)).toBe(20);
  });

  it("ignores keys it doesn't own, and every key without a clip", () => {
    expect(timeForKey("ArrowUp", 10, DURATION)).toBeNull();
    expect(timeForKey("i", 10, DURATION)).toBeNull();
    expect(timeForKey("ArrowRight", 10, 0)).toBeNull();
  });
});
