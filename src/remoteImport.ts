import { storageImportClips } from "./api";

export async function importRemoteSelection(
  paths: string[],
  shouldStop: () => boolean,
  onProgress: (checked: number, imported: number) => void,
) {
  const remaining = new Set(paths);
  const problems = new Set<string>();
  let imported = 0;
  let checked = 0;
  for (const path of paths) {
    if (shouldStop()) break;
    try {
      const result = await storageImportClips([path]);
      imported += result.imported;
      if (result.failed.length === 0) remaining.delete(path);
      for (const [name, reason] of result.failed) problems.add(`${name}: ${reason}`);
      if (result.metadataWarning) problems.add(result.metadataWarning);
    } catch (error) {
      problems.add(`${path}: ${error}`);
    }
    onProgress(++checked, imported);
  }
  return { imported, problems: [...problems], remaining };
}
