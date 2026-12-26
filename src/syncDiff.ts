// Pure helpers for the storage diff window and size settings (no Tauri imports).
import { clipRelName } from "./libraryPaths";

export interface RemoteIndexEntry {
  relPath: string;
  displayName: string;
  favorite: boolean;
  folders: string[];
}

export function clipsByRelativeName<T extends { path: string }>(
  appRoot: string | null | undefined,
  library: readonly T[],
): Map<string, T> {
  const rows = new Map<string, T>();
  for (const clip of library) {
    const name = clipRelName(appRoot, clip.path);
    if (name !== null) rows.set(name, clip);
  }
  return rows;
}

export function providerLabel(provider: string): string {
  switch (provider) {
    case "sftp": return "SFTP server";
    case "dropbox": return "Dropbox";
    case "drive": return "Google Drive";
    default: return provider;
  }
}

export type SizeMode = "full" | "75" | "50" | "25" | "custom";

export function percentToMode(percent: number | null): SizeMode {
  switch (percent) {
    case null: return "full";
    case 75: return "75";
    case 50: return "50";
    case 25: return "25";
    default: return "custom";
  }
}

export function formatSize(bytes: number): string {
  const gb = 1024 * 1024 * 1024;
  const mb = 1024 * 1024;
  if (bytes >= gb) return `${parseFloat((bytes / gb).toFixed(2))} GB`;
  if (bytes >= mb) return `${parseFloat((bytes / mb).toFixed(2))} MB`;
  if (bytes >= 1024) return `${parseFloat((bytes / 1024).toFixed(1))} KB`;
  return `${bytes} B`;
}

export function formatDate(unixSecs: number): string {
  if (unixSecs <= 0) return "n/a";
  return new Date(unixSecs * 1000).toLocaleDateString();
}

export function displayNameFor(relPath: string, index: RemoteIndexEntry[] | null): string {
  const hit = index?.find(e => e.relPath === relPath);
  if (hit) return hit.displayName;
  const file = relPath.split("/").pop() ?? relPath;
  const dot = file.lastIndexOf(".");
  return dot > 0 ? file.slice(0, dot) : file;
}

export function percentIsValid(p: number): boolean {
  return Number.isInteger(p) && p >= 1 && p <= 99;
}

export function customSizeCommit(draft: string, action: "edit" | "apply"): number | undefined {
  if (action !== "apply" || !/^\d+$/.test(draft)) return undefined;
  const value = Number(draft);
  return percentIsValid(value) ? value : undefined;
}
