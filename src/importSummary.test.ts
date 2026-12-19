import { expect, it } from "vitest";
import { importSummary } from "./importSummary";

it("distinguishes empty picks, existing clips and incomplete imports", () => {
  const empty = { importId: 1, total: 0, added: 0, skipped: 0 };
  expect(importSummary(empty)).toBe("No videos found.");
  expect(importSummary({ ...empty, skipped: 2 })).toBe("Added 0 clips. 2 already in the library.");
  expect(importSummary({ ...empty, total: 2, added: 1 })).toBe("Added 1 clip. 1 couldn't be added.");
});
