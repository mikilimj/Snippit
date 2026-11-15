import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { importPaths, type ImportProgress, type ImportResult } from "./api";
import { basename } from "./libraryPaths";
import { Icon } from "./Icon";

const VIDEO_FILTER = [{ name: "Video", extensions: ["mp4", "mkv", "mov", "avi", "webm", "flv"] }];

/**
 * One-shot add: pick individual files and/or folders and index them. Picked
 * folders are scanned recursively. Nothing is copied, moved, or added to the
 * watched-folder list — which sources the grid *shows* is a separate filter in
 * the grid header.
 */
export default function AddClipsDialog({ onClose }: { onClose: () => void }) {
  const [picked, setPicked] = useState<string[]>([]);
  const [importing, setImporting] = useState(false);
  const [progress, setProgress] = useState<ImportProgress | null>(null);
  const [result, setResult] = useState<ImportResult | null>(null);
  const [error, setError] = useState<string | null>(null);

  // Bulk import reports progress through events; the command itself only says
  // how many files it will walk through.
  useEffect(() => {
    const progressSub = listen<ImportProgress>("import-progress", e => setProgress(e.payload));
    const doneSub = listen<ImportResult>("import-done", e => {
      setResult(e.payload);
      setImporting(false);
    });
    return () => {
      progressSub.then(f => f());
      doneSub.then(f => f());
    };
  }, []);

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") onClose();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  function addPicks(paths: string[]) {
    if (paths.length === 0) return;
    setPicked(prev => [...new Set([...prev, ...paths])]);
  }

  async function pickFiles() {
    const picked = await open({ multiple: true, title: "Add video files", filters: VIDEO_FILTER });
    addPicks(Array.isArray(picked) ? picked : picked ? [picked] : []);
  }

  async function pickFolders() {
    const picked = await open({ directory: true, multiple: true, title: "Add folders of clips" });
    addPicks(Array.isArray(picked) ? picked : picked ? [picked] : []);
  }

  async function startImport() {
    setError(null);
    setResult(null);
    setProgress({ done: 0, total: 0, added: 0 });
    setImporting(true);
    try {
      const batch = await importPaths(picked);
      // Keep the summary honest even if every pick was already indexed.
      setProgress(prev => (prev ? { ...prev, total: batch.total } : prev));
    } catch (e) {
      setError(String(e));
      setImporting(false);
    }
  }

  function summary(): string {
    if (error) return error;
    if (result) {
      if (result.total === 0 && result.skipped === 0) return "No videos found.";
      const failed = result.total - result.added;
      const parts = [`Added ${result.added} clip${result.added === 1 ? "" : "s"}.`];
      if (result.skipped > 0) parts.push(`${result.skipped} already in the library.`);
      if (failed > 0) parts.push(`${failed} couldn't be read.`);
      return parts.join(" ");
    }
    if (importing) {
      return progress && progress.total > 0
        ? `Adding ${progress.done}/${progress.total}…`
        : "Scanning folders…";
    }
    if (picked.length === 0) return "Pick files or a folder to add.";
    return `${picked.length} item${picked.length === 1 ? "" : "s"} selected`;
  }

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="modal-card add-dialog"
        role="dialog"
        aria-modal="true"
        aria-label="Add clips"
        onClick={e => e.stopPropagation()}
      >
        <div className="modal-header">
          <span className="modal-title">Add clips</span>
          <button className="modal-close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </div>

        <div className="modal-body">
          <div className="settings-section">
            <span className="settings-label">Files and folders</span>
            <p className="settings-hint">
              Folders are scanned for videos. Nothing is copied or moved.
            </p>
            <div className="settings-actions">
              <button className="btn-sm" onClick={pickFiles} disabled={importing || !!result}>
                <Icon name="plus" size={14} />
                Files…
              </button>
              <button className="btn-sm" onClick={pickFolders} disabled={importing || !!result}>
                <Icon name="folder-plus" size={14} />
                Folder…
              </button>
            </div>
            {picked.length > 0 && (
              <ul className="source-list">
                {picked.map(path => (
                  <li className="source-row" key={path}>
                    <span className="source-name source-name-fill" title={path}>
                      {basename(path)}
                    </span>
                    <button
                      className="settings-folder-remove"
                      onClick={() => setPicked(prev => prev.filter(p => p !== path))}
                      disabled={importing || !!result}
                      aria-label={`Remove ${basename(path)}`}
                      title="Remove from this add"
                    >
                      <Icon name="close" size={14} />
                    </button>
                  </li>
                ))}
              </ul>
            )}
            {importing && progress && (
              <div className="export-progress">
                <div className="export-progress-track">
                  <div
                    className="export-progress-fill"
                    style={{
                      transform: `scaleX(${progress.total > 0 ? progress.done / progress.total : 0})`,
                    }}
                  />
                </div>
                <span className="export-progress-label">
                  {progress.total > 0 ? `${progress.done}/${progress.total}` : "…"}
                </span>
              </div>
            )}
          </div>
        </div>

        <div className="add-footer">
          <span className={error ? "add-summary msg-error" : "add-summary"} aria-live="polite">
            {summary()}
          </span>
          <button className="btn-cancel" onClick={onClose}>
            {result ? "Done" : "Cancel"}
          </button>
          {!result && (
            <button
              className="btn-export"
              onClick={startImport}
              disabled={importing || picked.length === 0}
            >
              Add
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

