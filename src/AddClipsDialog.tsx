import { useDialogFocus } from "./useDialogFocus";
import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { importSummary } from "./importSummary";
import { importPaths, pickImportPaths, type ImportProgress, type ImportResult } from "./api";
import { basename } from "./libraryPaths";
import { Icon } from "./Icon";

let nextImportId = 0;

/**
 * One-shot add: pick individual files and/or folders and index them. Picked
 * folders are scanned recursively. Nothing is copied, moved, or added to the
 * watched-folder list — which sources the grid *shows* is a separate filter in
 * the grid header.
 */
export default function AddClipsDialog({
  onClose,
  initialPaths = [],
  initialNotice = null,
}: {
  onClose: () => void;
  /** Native drop picks, already validated and authorized in Rust. */
  initialPaths?: string[];
  /** Notice about dropped items the picker could not accept. */
  initialNotice?: string | null;
}) {
  const dialogRef = useDialogFocus();
  const activeImport = useRef<number | null>(null);
  const [picked, setPicked] = useState<string[]>(() => [...new Set(initialPaths)]);
  const [importing, setImporting] = useState(false);
  const [progress, setProgress] = useState<ImportProgress | null>(null);
  const [result, setResult] = useState<ImportResult | null>(null);
  const [error, setError] = useState<string | null>(null);

  // Bulk import reports progress through events; the command itself only says
  // how many files it will walk through.
  useEffect(() => {
    const progressSub = listen<ImportProgress>("import-progress", e => {
      if (e.payload.importId === activeImport.current) setProgress(e.payload);
    });
    const doneSub = listen<ImportResult>("import-done", e => {
      if (e.payload.importId !== activeImport.current) return;
      activeImport.current = null;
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

  async function pick(folders: boolean) {
    setError(null);
    try {
      const paths = await pickImportPaths(folders);
      setPicked(prev => [...new Set([...prev, ...paths])]);
    } catch (e) {
      setError(String(e));
    }
  }

  async function startImport() {
    setError(null);
    setResult(null);
    const importId = ++nextImportId;
    activeImport.current = importId;
    setProgress({ importId, done: 0, total: 0, added: 0 });
    setImporting(true);
    try {
      const batch = await importPaths(picked, importId);
      // Keep the summary honest even if every pick was already indexed.
      setProgress(prev => (prev ? { ...prev, total: batch.total } : prev));
    } catch (e) {
      activeImport.current = null;
      setError(String(e));
      setImporting(false);
    }
  }

  function summary(): string {
    if (error) return error;
    if (result) return importSummary(result);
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
        ref={dialogRef}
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
            {initialNotice && (
              <div className="msg-warn" role="status">
                {initialNotice}
              </div>
            )}
            <div className="settings-actions">
              <button className="btn-sm" onClick={() => pick(false)} disabled={importing || !!result}>
                <Icon name="plus" size={14} />
                Files…
              </button>
              <button className="btn-sm" onClick={() => pick(true)} disabled={importing || !!result}>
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
            {importing ? "Run in background" : result ? "Done" : "Cancel"}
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
