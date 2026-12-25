import { describe, expect, it } from "vitest";
import { clamp, fitPreviewHeightVh, parseStoredSize, previewHeightBudgetPx, resizeFromKey, snapPreviewHeightVh } from "./resizable";

describe("clamp", () => {
  it("passes through a value within range", () => {
    expect(clamp(50, 10, 100)).toBe(50);
  });
  it("clamps a value below min", () => {
    expect(clamp(5, 10, 100)).toBe(10);
  });
  it("clamps a value above max", () => {
    expect(clamp(500, 10, 100)).toBe(100);
  });
});

describe("parseStoredSize", () => {
  it("uses the parsed value when it's a valid in-range number", () => {
    expect(parseStoredSize("300", 224, 184, 480)).toBe(300);
  });
  it("clamps a parsed value below min", () => {
    expect(parseStoredSize("50", 224, 184, 480)).toBe(184);
  });
  it("clamps a parsed value above max", () => {
    expect(parseStoredSize("9999", 224, 184, 480)).toBe(480);
  });
  it("falls back to a clamped default when raw is null", () => {
    expect(parseStoredSize(null, 224, 184, 480)).toBe(224);
  });
  it("falls back to a clamped default when raw is non-numeric", () => {
    expect(parseStoredSize("not-a-number", 224, 184, 480)).toBe(224);
  });
  it("clamps the fallback itself when the fallback is out of range", () => {
    expect(parseStoredSize(null, 999, 184, 480)).toBe(480);
  });
});

describe("fitPreviewHeightVh", () => {
  it("converts the editor's pixel budget to vh", () => {
    expect(fitPreviewHeightVh(420, 600, 16, 100)).toBe(70);
  });
  it("clamps to the configured range when the editor is tiny or huge", () => {
    expect(fitPreviewHeightVh(40, 600, 16, 100)).toBe(16);
    expect(fitPreviewHeightVh(2000, 600, 16, 100)).toBe(100);
  });
  it("falls back to the ceiling before layout can be measured", () => {
    expect(fitPreviewHeightVh(0, 600, 16, 100)).toBe(16);
    expect(fitPreviewHeightVh(300, 0, 16, 100)).toBe(100);
    expect(fitPreviewHeightVh(Number.NaN, 600, 16, 100)).toBe(100);
  });
});

describe("previewHeightBudgetPx", () => {
  it("reserves the nested side-by-side export footer in the preview budget", () => {
    expect(previewHeightBudgetPx(800, 32, 2, 56, 72, 24)).toBe(614);
    expect(previewHeightBudgetPx(800, 32, 2, 56, 72, 24)).toBeLessThan(
      previewHeightBudgetPx(800, 32, 2, 56, 0, 24),
    );
  });
});

describe("snapPreviewHeightVh", () => {
  it("snaps near the aspect-ratio height from either direction", () => {
    expect(snapPreviewHeightVh(48, 300, 600, 16, 80)).toBe(50);
    expect(snapPreviewHeightVh(51, 300, 600, 16, 80)).toBe(50);
  });

  it("leaves heights outside the magnetic range alone", () => {
    expect(snapPreviewHeightVh(47, 300, 600, 16, 80)).toBe(47);
    expect(snapPreviewHeightVh(53, 300, 600, 16, 80)).toBe(53);
  });

  it("snaps tall videos at the largest height the editor can show", () => {
    expect(snapPreviewHeightVh(79, 720, 600, 16, 80)).toBe(80);
  });

  it("leaves the height alone if the target is too small or the viewport is unmeasured", () => {
    expect(snapPreviewHeightVh(16, 90, 600, 16, 80)).toBe(16);
    expect(snapPreviewHeightVh(34, 300, 0, 16, 80)).toBe(34);
  });
});

describe("resizeFromKey", () => {
  it("uses the axis and its step size", () => {
    expect(resizeFromKey("ArrowUp", "y", 30, 16, 42)).toBe(35);
    expect(resizeFromKey("ArrowLeft", "x", 260, 100, 400)).toBe(240);
    expect(resizeFromKey("ArrowRight", "y", 30, 16, 42)).toBeUndefined();
  });

  it("supports Home and End and clamps arrow movements", () => {
    expect(resizeFromKey("Home", "y", 30, 16, 42)).toBe(16);
    expect(resizeFromKey("End", "x", 260, 100, 400)).toBe(400);
    expect(resizeFromKey("ArrowDown", "y", 18, 16, 42)).toBe(16);
    expect(resizeFromKey("ArrowRight", "x", 395, 100, 400)).toBe(400);
  });
});
