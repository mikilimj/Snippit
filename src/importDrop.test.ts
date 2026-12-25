import { expect, it } from "vitest";
import { unsupportedDropNotice } from "./importDrop";

it("returns null when every dropped pick was accepted", () => {
  expect(unsupportedDropNotice([])).toBeNull();
});

it("counts distinct paths, dedupes repeated paths/names and caps long lists", () => {
  expect(unsupportedDropNotice(["/tmp/notes.txt"])).toBe(
    "Skipped 1 unsupported item: notes.txt. Only video files and folders can be added.",
  );
  expect(
    unsupportedDropNotice([
      "/tmp/a.png",
      "C:\\clips\\b.pdf",
      "/other/a.png",
      "C:\\clips\\b.pdf",
      "/tmp/a.png",
    ]),
  ).toBe(
    "Skipped 3 unsupported items: a.png, b.pdf and 1 more. Only video files and folders can be added.",
  );
  expect(
    unsupportedDropNotice(["/tmp/a.png", "/tmp/b.pdf", "/tmp/c.zip", "/tmp/d.doc"]),
  ).toBe(
    "Skipped 4 unsupported items: a.png, b.pdf, c.zip and 1 more. Only video files and folders can be added.",
  );
});
