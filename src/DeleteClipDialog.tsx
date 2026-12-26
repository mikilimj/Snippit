import { useDialogFocus } from "./useDialogFocus";
import { useEffect, useState } from "react";
import { clipDeleteOriginal, type ClipDeleteCheck, type ClipRow } from "./api";

/** How a clip leaves the app: index-only, or file-and-index. */
export type DeleteMode = "index" | "file";

interface Props {
  entry: ClipRow;
  /** False for the app's own `Clips/` copies — the watcher would re-index those. */
  canRemoveOnly: boolean;
  onCancel: () => void;
  onConfirm: (mode: DeleteMode, check: ClipDeleteCheck | null) => void;
}

/**
 * Confirmation for deleting a clip. Nothing is removed until this is confirmed,
 * and a clip is never deleted from disk by accident: the safer "just hide it"
 * option is preselected wherever it is actually offered.
 */
export default function DeleteClipDialog({ entry, canRemoveOnly, onCancel, onConfirm }: Props) {
  const dialogRef = useDialogFocus();
  const [mode, setMode] = useState<DeleteMode>(canRemoveOnly ? "index" : "file");

  const [check, setCheck] = useState<ClipDeleteCheck | null>(null);
  const missing = check?.state === "missing";
  const canRemoveIndex = canRemoveOnly || missing;
  const selection = missing ? "index" : mode;
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let active = true;
    setCheck(null);
    setError(null);
    clipDeleteOriginal(entry.path)
      .then(result => { if (active) setCheck(result); })
      .catch(error => { if (active) setError(String(error)); });
    return () => { active = false; };
  }, [entry.path]);

  return (
    <div className="modal-backdrop" onMouseDown={e => { if (e.target === e.currentTarget) onCancel(); }}>
      <div
        ref={dialogRef}
        onKeyDown={e => { if (e.key === "Escape") onCancel(); }}
        className="modal-card delete-card"
        role="dialog"
        aria-modal="true"
        aria-label="Delete clip"
      >
        <div className="modal-header">
          <span className="modal-title">Delete clip</span>
          <button className="modal-close" onClick={onCancel} aria-label="Cancel">
            ×
          </button>
        </div>

        <div className="modal-body delete-body">
          <p className="delete-name" title={entry.path}>{entry.displayName}</p>

          <label className={`delete-option${canRemoveIndex ? "" : " disabled"}`}>
            <input
              type="radio"
              name="delete-mode"
              value="index"
              checked={selection === "index"}
              disabled={!canRemoveIndex}
              onChange={() => setMode("index")}
            />
            <span className="delete-option-text">
              <strong>Remove from Snippit only</strong>
              <span>
                {missing
                  ? "The file is missing. Remove its entry from your library."
                  : canRemoveOnly
                    ? "The file stays where it is on disk."
                    : "Available for files outside Clips or recordings that are missing."}
              </span>
            </span>
          </label>

          <label className={`delete-option${missing ? " disabled" : ""}`}>
            <input
              type="radio"
              name="delete-mode"
              value="file"
              checked={selection === "file"}
              disabled={missing}
              onChange={() => setMode("file")}
            />
            <span className="delete-option-text">
              <strong>Delete the file from disk</strong>
              <span>Permanent: the video is erased and removed from Snippit.</span>
              {check?.state === "present" && check.original && <span>Also deletes the verified original backup at {check.original}.</span>}
              {!check && !error && <span>Checking the recording and its backup…</span>}
              {error && <span className="msg-error">{error}</span>}
            </span>
          </label>
        </div>

        <div className="delete-footer">
          <button className="btn-cancel" onClick={onCancel}>Cancel</button>
          <button className="btn-danger" disabled={selection === "file" && check?.state !== "present"}
            onClick={() => onConfirm(selection, check)}>
            {selection === "file" ? "Delete file" : "Remove from Snippit"}
          </button>
        </div>
      </div>
    </div>
  );
}
