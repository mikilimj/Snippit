import { beforeEach, describe, expect, it, vi } from "vitest";
import { storageCancelSelection, storageImportClips, storageUploadSelected } from "./api";
import { importRemoteSelection, uploadRemoteSelection } from "./remoteImport";

vi.mock("./api", () => ({
  storageImportClips: vi.fn(),
  storageUploadSelected: vi.fn(),
  storageCancelSelection: vi.fn(),
}));

describe("storage selections", () => {
  beforeEach(() => vi.resetAllMocks());

  it("restores a batch in one call and leaves failed and cancelled recordings selected", async () => {
    const progress = vi.fn();
    vi.mocked(storageImportClips).mockImplementation(async (_names, _id, onProgress) => {
      onProgress({ checked: 1, completed: 1 });
      return {
        completed: ["a.mp4"],
        failed: [["b.mp4", "changed"]],
        warnings: ["metadata unavailable"],
        stopped: null,
      };
    });
    const result = await importRemoteSelection(["a.mp4", "b.mp4", "c.mp4"], "scan-binding", new AbortController().signal, progress);
    expect(storageImportClips).toHaveBeenCalledOnce();
    expect(storageImportClips).toHaveBeenCalledWith(["a.mp4", "b.mp4", "c.mp4"], expect.any(String), expect.any(Function), "scan-binding");
    expect(progress).toHaveBeenCalledWith(1, 1);
    expect(result.completedCount).toBe(1);
    expect(result.remaining).toEqual(new Set(["b.mp4", "c.mp4"]));
    expect(result.problems).toEqual(["b.mp4: changed", "metadata unavailable"]);
  });

  it("waits for registration before forwarding cancellation to the upload job", async () => {
    const job = new AbortController();
    vi.mocked(storageCancelSelection).mockResolvedValue();
    vi.mocked(storageUploadSelected).mockImplementation(async (_names, id, onProgress) => {
      job.abort();
      expect(storageCancelSelection).not.toHaveBeenCalled();
      onProgress({ checked: 0, completed: 0 });
      onProgress({ checked: 1, completed: 1 });
      expect(storageCancelSelection).toHaveBeenCalledExactlyOnceWith(id);
      return { completed: ["a.mp4"], failed: [], warnings: [], stopped: null };
    });
    const result = await uploadRemoteSelection(["a.mp4", "b.mp4"], job.signal, vi.fn());
    expect(result.remaining).toEqual(new Set(["b.mp4"]));
  });
});
