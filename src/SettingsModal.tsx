import { useDialogFocus } from "./useDialogFocus";
import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { confirm as confirmImport, open, save } from "@tauri-apps/plugin-dialog";
import {
  getWatchedFolder,
  listWatchedFolders,
  addWatchedFolder,
  removeWatchedFolder,
  relocateWatchedFolder,
  cancelRelocate,
  exportLibrary,
  importLibrary,
  cancelBundle,
  listExportDevices,
  getExportDevice,
  setExportDevice,
  type ExportDeviceInfo,
  type ExportProgress,
} from "./api";
import { StorageSection } from "./StorageSettings";
import { Icon } from "./Icon";

function ProgressBar({ progress }: { progress: ExportProgress }) {
  return (
    <div className="export-progress">
      <div className="export-progress-track">
        <div
          className="export-progress-fill"
          style={{ transform: `scaleX(${Math.max(0, Math.min(1, progress.fraction))})` }}
        />
      </div>
      <span className="export-progress-label">
        {progress.phase} · {Math.round(progress.fraction * 100)}%
      </span>
    </div>
  );
}

/**
 * Settings surface for folder relocation (spec §4.7). v1 exposes moving the
 * watched source folder to a new path/disk with a cancellable progress bar.
 */
export function SettingsModal({
  onClose,
  onOpenDiff,
  onExportWarning,
}: {
  onClose: () => void;
  onOpenDiff?: () => void;
  onExportWarning: (warning: string) => void;
}) {
  const dialogRef = useDialogFocus();
  const [watched, setWatched] = useState<string | null | undefined>(undefined);
  const [moving, setMoving] = useState(false);
  const [progress, setProgress] = useState<ExportProgress | null>(null);

  // One note line for every watched-folder action (move, add, remove), so the
  // section never stacks two stale messages from different gestures.
  const [note, setNote] = useState<{ text: string; error: boolean } | null>(null);

  // Extra watched folders, on top of Clips/ and the watch-mode source folder.
  // `null` means "still loading" so an empty list is not shown before the query.
  const [extraFolders, setExtraFolders] = useState<string[] | null>(null);
  const [folderError, setFolderError] = useState<string | null>(null);
  const [folderBusy, setFolderBusy] = useState(false);

  // Export encode device (GPU acceleration, 2026-07-05 design)
  const [devices, setDevices] = useState<ExportDeviceInfo[] | null>(null);
  const [device, setDevice] = useState<string>("cpu");
  const [deviceMsg, setDeviceMsg] = useState<string | null>(null);

  // Library bundle (§4.6)
  const [includeFiles, setIncludeFiles] = useState(false);
  const [replace, setReplace] = useState(false);
  const [bundling, setBundling] = useState(false);
  const [bundleProgress, setBundleProgress] = useState<ExportProgress | null>(null);
  const [bundleMsg, setBundleMsg] = useState<string | null>(null);

  useEffect(() => {
    getWatchedFolder()
      .then(setWatched)
      .catch(() => setWatched(null));
    listWatchedFolders()
      .then(setExtraFolders)
      .catch(err => {
        setFolderError(String(err));
      });
    getExportDevice()
      .then(setDevice)
      .catch(() => setDevice("cpu"));
    // Probing runs one tiny ffmpeg encode per candidate on first open; cached after.
    listExportDevices()
      .then(setDevices)
      .catch(err => {
        console.error("Device probe failed:", err);
        setDevices([{ id: "cpu", label: "CPU (software x264)", available: true }]);
      });
  }, []);

  async function chooseDevice(id: string) {
    const previous = device;
    setDevice(id);
    setDeviceMsg(null);
    try {
      await setExportDevice(id);
    } catch (e) {
      setDevice(previous);
      setDeviceMsg(`Couldn't save the device choice: ${e}`);
    }
  }

  useEffect(() => {
    const unRelocate = listen<ExportProgress>("relocate-progress", e => setProgress(e.payload));
    const unBundle = listen<ExportProgress>("bundle-progress", e => setBundleProgress(e.payload));
    return () => {
      unRelocate.then(f => f());
      unBundle.then(f => f());
    };
  }, []);

  async function doExport() {
    const dest = await save({ defaultPath: "snippit-library.zip" });
    if (!dest) return;
    setBundling(true);
    setBundleProgress({ fraction: 0, phase: "Bundling…" });
    setBundleMsg(null);
    try {
      const out = await exportLibrary(dest, includeFiles);
      setBundleMsg(out.warning ?? `Exported bundle to ${out.path}.`);
      if (out.warning) onExportWarning(out.warning);
    } catch (e) {
      const msg = String(e);
      setBundleMsg(/cancel/i.test(msg) ? "Export cancelled." : `Export failed: ${msg}`);
    } finally {
      setBundling(false);
      setBundleProgress(null);
    }
  }

  async function doImport() {
    const bundle = await open({
      multiple: false,
      filters: [{ name: "Bundle", extensions: ["zip"] }],
    });
    if (typeof bundle !== "string") return;
    const newRoot = await open({ directory: true, multiple: false, title: "Where do the clips live?" });
    if (typeof newRoot !== "string") return;
    if (replace && !(await confirmImport(
      "Replace this library’s index with the bundle? Video files already on disk will be kept.",
      { title: "Replace library index", okLabel: "Replace index" },
    ))) return;
    setBundling(true);
    setBundleProgress({ fraction: 0, phase: "Importing…" });
    setBundleMsg(null);
    try {
      const stats = await importLibrary(bundle, newRoot, replace);
      setBundleMsg(
        `Imported ${stats.added} clip${stats.added === 1 ? "" : "s"} and ${stats.folders} folder${
          stats.folders === 1 ? "" : "s"
        }${stats.missing > 0 ? ` · ${stats.missing} not found at that root` : ""}${stats.renamed > 0 ? ` · ${stats.renamed} renamed to keep existing files` : ""}${stats.skipped > 0 ? ` · ${stats.skipped} existing entries kept` : ""}.`
      );
    } catch (e) {
      const msg = String(e);
      setBundleMsg(/cancel/i.test(msg) ? "Import cancelled." : `Import failed: ${msg}`);
    } finally {
      setBundling(false);
      setBundleProgress(null);
    }
  }

  async function addFolder() {
    setFolderBusy(true);
    setNote(null);
    try {
      const updated = await addWatchedFolder();
      if (!updated) return;
      setExtraFolders(updated);
      setNote({
        text: `Indexing clips in ${updated[updated.length - 1]}. Live watching starts next launch.`,
        error: false,
      });
    } catch (e) {
      setNote({ text: `Couldn't add that folder: ${e}`, error: true });
    } finally {
      setFolderBusy(false);
    }
  }

  async function removeFolder(path: string) {
    setFolderBusy(true);
    setNote(null);
    try {
      setExtraFolders(await removeWatchedFolder(path));
      setNote({ text: `Removed ${path} from watched folders. Clips already indexed stay.`, error: false });
    } catch (e) {
      setNote({ text: `Couldn't remove that folder: ${e}`, error: true });
    } finally {
      setFolderBusy(false);
    }
  }

  async function moveTo() {
    const dest = await open({ directory: true, multiple: false });
    if (typeof dest !== "string") return;
    setMoving(true);
    setProgress({ fraction: 0, phase: "Preparing…" });
    setNote(null);
    try {
      const result = await relocateWatchedFolder(dest);
      if (result.completed) setWatched(result.newRoot);
      const summary = result.completed
        ? `Moved to ${result.newRoot}.`
        : result.cancelled ? "Move cancelled." : "Move stopped.";
      setNote({
        text: [summary, result.warning, result.watcherWarning].filter(Boolean).join(" "),
        error: Boolean(result.warning || result.watcherWarning),
      });
    } catch (e) {
      const msg = String(e);
      const cancelled = /cancel/i.test(msg);
      setNote({ text: cancelled ? "Move cancelled." : `Move failed: ${msg}`, error: !cancelled });
    } finally {
      setMoving(false);
      setProgress(null);
    }
  }

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        ref={dialogRef}
        className="modal-card"
        role="dialog"
        aria-modal="true"
        aria-label="Settings"
        onKeyDown={e => { if (e.key === "Escape") onClose(); }}
        onClick={e => e.stopPropagation()}
      >
        <div className="modal-header">
          <span className="modal-title">Settings</span>
          <button className="modal-close" onClick={onClose} aria-label="Close">×</button>
        </div>

        <div className="modal-body">
          <div className="settings-section">
            <span className="settings-label">Watched folders</span>
            <p className="settings-hint">
              Clips/ in the library folder is always watched. Add the folders your recorder
              writes to and their videos get indexed as well.
            </p>
            {folderError !== null ? (
              <p className="msg-error">Couldn't load watched folders. {folderError}</p>
            ) : watched === undefined || extraFolders === null ? (
              <p className="settings-hint">Loading…</p>
            ) : watched === null && extraFolders.length === 0 ? (
              <p className="settings-hint">
                Only Clips/ is watched. Add a folder to index recordings where they already are.
              </p>
            ) : (
              <ul className="settings-folder-list">
                {/* The setup folder is the one that can move to another disk, because
                    moving it also re-homes every indexed clip path. */}
                {watched && (
                  <li className="settings-folder-row">
                    <span className="settings-folder-path" title={watched}>
                      {watched}
                    </span>
                    <button className="btn-sm" onClick={moveTo} disabled={moving}>
                      {moving ? "Moving…" : "Move to…"}
                    </button>
                    {moving && (
                      <button
                        className="btn-cancel"
                        onClick={() => cancelRelocate().catch(() => {})}
                      >
                        Cancel
                      </button>
                    )}
                  </li>
                )}
                {extraFolders.map(folder => (
                  <li className="settings-folder-row" key={folder}>
                    <span className="settings-folder-path" title={folder}>
                      {folder}
                    </span>
                    <button
                      className="settings-folder-remove"
                      onClick={() => removeFolder(folder)}
                      disabled={folderBusy}
                      aria-label={`Stop watching ${folder}`}
                      title="Stop watching this folder"
                    >
                      <Icon name="close" size={14} />
                    </button>
                  </li>
                ))}
              </ul>
            )}
            {moving && progress && <ProgressBar progress={progress} />}
            <div className="settings-actions">
              <button className="btn-sm" onClick={addFolder} disabled={folderBusy || moving || folderError !== null}>
                <Icon name="folder-plus" size={14} />
                Add folder…
              </button>
            </div>
            <p className="settings-hint">
              Added folders are indexed immediately; watching them live starts on the next
              launch. Moving the setup folder copies file-by-file across disks and is safe to
              cancel. Removing a folder never deletes clips or files.
            </p>
            {note && <div className={note.error ? "msg-error" : "msg-ok"}>{note.text}</div>}
          </div>

          <div className="settings-section">
            <span className="settings-label">Export encoding</span>
            <p className="settings-hint">
              Device used to encode exports (Compatible mode, size targets, and sequences).
              Fast lossless copies never re-encode, so they're unaffected. GPU encoding is
              much faster; x264 squeezes slightly better quality into tight size targets.
            </p>
            {devices === null ? (
              <p className="settings-hint">Detecting encoders…</p>
            ) : (
              <select
                className="export-size-select"
                value={device}
                onChange={e => chooseDevice(e.target.value)}
              >
                {devices.map(d => (
                  <option key={d.id} value={d.id} disabled={!d.available}>
                    {d.label}
                    {d.available ? "" : " (not available)"}
                  </option>
                ))}
              </select>
            )}
            {deviceMsg && <div className="msg-error">{deviceMsg}</div>}
          </div>

          <div className="settings-section">
            <span className="settings-label">Library bundle</span>
            <p className="settings-hint">
              Move your library to another device: export a portable bundle, then import it there and
              point it at wherever the clips now live. Folders, favorites, and renames carry over.
            </p>
            <label className="music-loop">
              <input
                type="checkbox"
                checked={includeFiles}
                onChange={e => setIncludeFiles(e.target.checked)}
              />
              Include clip files (larger bundle)
            </label>
            <div className="settings-actions">
              <button className="btn-sm" onClick={doExport} disabled={bundling}>
                {bundling ? "Working…" : "Export bundle…"}
              </button>
              <button className="btn-sm" onClick={doImport} disabled={bundling}>
                Import bundle…
              </button>
              {bundling && (
                <button className="btn-cancel" onClick={() => cancelBundle().catch(() => {})}>
                  Cancel
                </button>
              )}
            </div>
            <label className="music-loop">
              <input type="checkbox" checked={replace} onChange={e => setReplace(e.target.checked)} />
              Replace existing library on import (instead of merging)
            </label>

            {bundling && bundleProgress && <ProgressBar progress={bundleProgress} />}

            {bundleMsg && (
              <div className={/fail/i.test(bundleMsg) ? "msg-error" : "msg-ok"}>{bundleMsg}</div>
            )}
          </div>

          <StorageSection onOpenDiff={onOpenDiff} />
        </div>
      </div>
    </div>
  );
}
