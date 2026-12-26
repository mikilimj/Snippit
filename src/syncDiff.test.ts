import { describe, expect, it } from "vitest";
import { clipsByRelativeName, customSizeCommit, displayNameFor, formatSize, percentIsValid, percentToMode, providerLabel } from "./syncDiff";

describe("clipsByRelativeName", () => {
  it("keeps nested duplicates distinct and excludes recordings outside Clips", () => {
    const root = { path: "C:\\Snippit\\Clips\\a.mp4", displayName: "Root" };
    const nested = { path: "C:\\Snippit\\Clips\\archive\\a.mp4", displayName: "Archive" };
    const outside = { path: "C:\\archive\\a.mp4", displayName: "Outside" };
    const rows = clipsByRelativeName("C:\\Snippit\\", [nested, outside, root]);
    expect(rows.get("a.mp4")).toBe(root);
    expect(rows.get("archive/a.mp4")).toBe(nested);
    expect(rows.size).toBe(2);
    expect(clipsByRelativeName(null, [root]).size).toBe(0);
  });
});

describe("storage settings labels", () => {
  it("maps providers and presets while keeping other percentages editable", () => {
    expect(["sftp", "dropbox", "drive", "fixture"].map(providerLabel)).toEqual([
      "SFTP server", "Dropbox", "Google Drive", "fixture",
    ]);
    expect([null, 75, 50, 25, 42].map(percentToMode)).toEqual([
      "full", "75", "50", "25", "custom",
    ]);
  });
});

describe("formatSize", () => {
  it("formats bytes, MB and GB", () => {
    expect(formatSize(500)).toBe("500 B");
    expect(formatSize(1536 * 1024)).toBe("1.5 MB");
    expect(formatSize(2.25 * 1024 * 1024 * 1024)).toBe("2.25 GB");
  });
});

describe("displayNameFor", () => {
  const index = [{ relPath: "sub/a.mp4", displayName: "Ace round", favorite: true, folders: [] }];
  it("prefers the remote index display name", () => {
    expect(displayNameFor("sub/a.mp4", index)).toBe("Ace round");
  });
  it("falls back to the filename without extension", () => {
    expect(displayNameFor("sub/other.mp4", index)).toBe("other");
    expect(displayNameFor("plain.mp4", null)).toBe("plain");
  });
});

describe("percentIsValid", () => {
  it("accepts integers 1-99 only", () => {
    expect(percentIsValid(50)).toBe(true);
    expect(percentIsValid(1)).toBe(true);
    expect(percentIsValid(99)).toBe(true);
    expect(percentIsValid(0)).toBe(false);
    expect(percentIsValid(100)).toBe(false);
    expect(percentIsValid(49.5)).toBe(false);
  });
});

describe("customSizeCommit", () => {
  it("only commits valid whole percentages on Apply", () => {
    for (const draft of ["1", "10", "100"]) {
      expect(customSizeCommit(draft, "edit")).toBeUndefined();
    }
    for (const draft of ["100", "", "2.5", "1e1", "0", "-1"]) {
      expect(customSizeCommit(draft, "apply")).toBeUndefined();
    }
    expect(customSizeCommit("1", "apply")).toBe(1);
    expect(customSizeCommit("99", "apply")).toBe(99);
  });
});
