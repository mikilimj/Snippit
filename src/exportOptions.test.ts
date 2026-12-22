import { describe, expect, it } from "vitest";
import { exportFailureMessage, fastExportLabel, isCustomSelectionValid, resolveTargetMb, TARGET_SIZE_PRESETS } from "./exportOptions";

describe("resolveTargetMb", () => {
  it("returns null for original quality (no size target)", () => {
    expect(resolveTargetMb("original", "")).toBeNull();
  });

  it("maps every preset to its MB value", () => {
    for (const preset of TARGET_SIZE_PRESETS) {
      expect(resolveTargetMb(String(preset), "")).toBe(preset);
    }
  });

  it("uses the custom field when custom is selected", () => {
    expect(resolveTargetMb("custom", "42")).toBe(42);
    expect(resolveTargetMb("custom", "7.5")).toBe(7.5);
  });

  it("returns null for unusable custom values", () => {
    expect(resolveTargetMb("custom", "")).toBeNull();
    expect(resolveTargetMb("custom", "0")).toBeNull();
    expect(resolveTargetMb("custom", "-5")).toBeNull();
    expect(resolveTargetMb("custom", "abc")).toBeNull();
  });
});

describe("isCustomSelectionValid", () => {
  it("is always true for non-custom selections", () => {
    expect(isCustomSelectionValid("original", "")).toBe(true);
    expect(isCustomSelectionValid("10", "abc")).toBe(true);
  });

  it("requires a positive number when custom is selected", () => {
    expect(isCustomSelectionValid("custom", "12")).toBe(true);
    expect(isCustomSelectionValid("custom", "")).toBe(false);
    expect(isCustomSelectionValid("custom", "0")).toBe(false);
  });
});

it("describes the fast export for the enabled mix", () => {
  const track = { streamIndex: 1, enabled: true, volume: 1 };
  expect(fastExportLabel([])).toBe("Fast (lossless copy)");
  expect(fastExportLabel([track])).toBe("Fast (lossless copy)");
  expect(fastExportLabel([{ ...track, enabled: false }])).toBe("Fast (video only)");
  expect(fastExportLabel([{ ...track, volume: 0.5 }])).toContain("mix AAC");
  expect(fastExportLabel([track, { ...track, streamIndex: 2 }])).toContain("mix AAC");
});

describe("exportFailureMessage", () => {
  it("recognizes the backend's cancellation result", () => {
    expect(exportFailureMessage("Export cancelled.")).toBe("Export cancelled.");
  });

  it("preserves errors mentioning paths containing cancellation words", () => {
    expect(exportFailureMessage(new Error("Cannot write /tmp/cancelled-clips/output.mp4")))
      .toBe("Export failed: Cannot write /tmp/cancelled-clips/output.mp4");
  });
});
