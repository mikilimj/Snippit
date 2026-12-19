import { describe, expect, it } from "vitest";
import { resolveRename } from "./renameDraft";

describe("resolveRename", () => {
  it("returns the new name", () => {
    expect(resolveRename("Clutch ace", "clip.mp4")).toBe("Clutch ace");
  });

  it("trims surrounding whitespace", () => {
    expect(resolveRename("  Clutch ace\n", "clip.mp4")).toBe("Clutch ace");
  });

  it("renames when only the case changed", () => {
    expect(resolveRename("Clip.mp4", "clip.mp4")).toBe("Clip.mp4");
  });

  it("is a no-op for an empty or whitespace-only draft", () => {
    expect(resolveRename("", "clip.mp4")).toBeNull();
    expect(resolveRename("   \t", "clip.mp4")).toBeNull();
  });

  it("is a no-op when the name didn't change", () => {
    expect(resolveRename("clip.mp4", "clip.mp4")).toBeNull();
    expect(resolveRename("  clip.mp4  ", "clip.mp4")).toBeNull();
  });
});
