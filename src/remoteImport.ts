import { storageCancelSelection, storageImportClips, storageUploadSelected, type StorageSelectionProgress, type StorageSelectionReport } from "./api";

export function importRemoteSelection(
  paths: string[],
  restoreBinding: string,
  signal: AbortSignal,
  onProgress: (checked: number, completed: number) => void,
) {
  return runSelection(
    (names, id, progress) => storageImportClips(names, id, progress, restoreBinding),
    paths,
    signal,
    onProgress,
  );
}

export function uploadRemoteSelection(
  paths: string[],
  signal: AbortSignal,
  onProgress: (checked: number, completed: number) => void,
) {
  return runSelection(
    (names, id, progress) => storageUploadSelected(names, id, progress, []),
    paths,
    signal,
    onProgress,
  );
}

async function runSelection(
  run: (names: string[], id: string, progress: (value: StorageSelectionProgress) => void) => Promise<StorageSelectionReport>,
  paths: string[],
  signal: AbortSignal,
  onProgress: (checked: number, completed: number) => void,
) {
  const remaining = new Set(paths);
  const problems: string[] = [];
  let completedCount = 0;
  if (signal.aborted || remaining.size === 0) return { completedCount, problems, remaining };

  const jobId = crypto.randomUUID();
  let started = false;
  let requested = false;
  const cancel = () => {
    // The first progress event confirms the Rust job is registered. An abort
    // before that event stays pending until there is a job to cancel.
    if (!started || requested) return;
    requested = true;
    void storageCancelSelection(jobId).catch(error => problems.push(String(error)));
  };
  signal.addEventListener("abort", cancel, { once: true });
  try {
    const result = await run([...remaining], jobId, ({ checked, completed }) => {
      started = true;
      if (signal.aborted) cancel();
      onProgress(checked, completed);
    });
    for (const path of result.completed) remaining.delete(path);
    completedCount = result.completed.length;
    for (const [name, error] of result.failed) problems.push(`${name}: ${error}`);
    for (const warning of result.warnings) problems.push(warning);
    if (result.stopped) problems.push(result.stopped);
    if (signal.aborted && remaining.size > 0) problems.push("Stopped after the current recording.");
  } catch (error) {
    problems.push(String(error));
  } finally {
    signal.removeEventListener("abort", cancel);
  }
  return { completedCount, problems, remaining };
}
