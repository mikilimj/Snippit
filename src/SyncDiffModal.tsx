import { useDialogFocus } from "./useDialogFocus";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  mediaUrl,
  storageScanDiff,
  storageDeleteRemote,
  storageDownloadThumb,
  type ClipRow,
  type SyncDiffResult,
} from "./api";
import { clipsByRelativeName, formatSize, formatDate, displayNameFor } from "./syncDiff";
import { importRemoteSelection, uploadRemoteSelection } from "./remoteImport";

type LoadState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "ready"; diff: SyncDiffResult };

/**
 * One row's thumbnail. Remote-only rows fetch lazily — only once the
 * placeholder scrolls into view — so a large diff never fires N parallel
 * downloads on mount; local-only rows just reuse whatever thumbnail the
 * library already generated (no extra fetch — the file was never uploaded,
 * so there's nothing to download). A failed remote fetch keeps the gray
 * placeholder for good; it is never retried.
 */
function DiffThumb({
  rel,
  recordingObject,
  localPath,
  mediaEndpoint,
}: {
  rel: string | null; // set => lazily fetch this remote thumb when visible
  recordingObject?: string | null;
  localPath: string | null; // pre-known local thumbnail, if any
  mediaEndpoint: string | null;
}) {
  const [resolved, setResolved] = useState<string | null>(localPath);
  const [failed, setFailed] = useState(false);
  const placeholderRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!rel || resolved || failed) return;
    const el = placeholderRef.current;
    if (!el) return;
    let cancelled = false;
    const io = new IntersectionObserver(
      (entries, obs) => {
        if (!entries.some(e => e.isIntersecting)) return;
        obs.disconnect();
        storageDownloadThumb(rel, recordingObject)
          .then(p => {
            if (!cancelled) setResolved(p);
          })
          .catch(() => {
            if (!cancelled) setFailed(true);
          });
      },
      { rootMargin: "80px" }
    );
    io.observe(el);
    return () => {
      cancelled = true;
      io.disconnect();
    };
  }, [rel, recordingObject, resolved, failed]);

  const url = resolved ? mediaUrl(mediaEndpoint, resolved) : undefined;
  if (url) {
    return <img className="diff-thumb" src={url} alt="" loading="lazy" />;
  }
  return <div className="diff-thumb diff-thumb-empty" ref={placeholderRef} />;
}

function DiffSection({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <div className="diff-section">
      <span className="diff-section-title">{title}</span>
      {children}
    </div>
  );
}

export function SyncDiffModal({
  onClose,
  onImported,
  library,
  appRoot,
  mediaEndpoint,
}: {
  onClose: () => void;
  onImported: () => void;
  library: ClipRow[];
  appRoot: string | null | undefined;
  mediaEndpoint: string | null;
}) {
  const dialogRef = useDialogFocus();
  const [state, setState] = useState<LoadState>({ kind: "loading" });
  const [selectedRemote, setSelectedRemote] = useState<Set<string>>(new Set());
  const [selectedLocal, setSelectedLocal] = useState<Set<string>>(new Set());
  const [deleting, setDeleting] = useState<Set<string>>(new Set());
  const [deleteError, setDeleteError] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  const [importMsg, setImportMsg] = useState<string | null>(null);
  const [uploading, setUploading] = useState(false);
  const jobRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(true);
  const clipsByName = useMemo(() => clipsByRelativeName(appRoot, library), [appRoot, library]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      jobRef.current?.abort();
    };
  }, []);

  function scan(keepRemote = new Set<string>(), keepLocal = new Set<string>()) {
    setState({ kind: "loading" });
    setSelectedRemote(keepRemote);
    setSelectedLocal(new Set());
    storageScanDiff()
      .then(diff => {
        if (!mountedRef.current) return;
        setState({ kind: "ready", diff });
        setSelectedRemote(new Set(diff.remoteOnly
          .filter(file => keepRemote.has(file.path))
          .map(file => file.path)));
        setSelectedLocal(new Set(diff.localOnly.filter(name => keepLocal.has(name))));
      })
      .catch(err => {
        if (!mountedRef.current) return;
        setState({ kind: "error", message: String(err) });
      });
  }

  // Fail fast, no partial diff: either the whole scan resolves or the whole
  // thing shows an error + Retry.
  useEffect(() => {
    scan();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  function toggleRemote(rel: string) {
    setSelectedRemote(prev => {
      const next = new Set(prev);
      if (next.has(rel)) next.delete(rel);
      else next.add(rel);
      return next;
    });
  }

  function toggleLocal(rel: string) {
    setSelectedLocal(prev => {
      const next = new Set(prev);
      if (next.has(rel)) next.delete(rel);
      else next.add(rel);
      return next;
    });
  }

  async function deleteRemote(rel: string) {
    if (!confirm(`Delete "${displayNameFor(rel, null)}" from the server? This cannot be undone.`)) return;
    setDeleteError(null);
    setDeleting(prev => new Set(prev).add(rel));
    try {
      await storageDeleteRemote(rel);
      if (!mountedRef.current) return;
      // Remove the row (and its selection) without a full rescan.
      setState(s =>
        s.kind === "ready"
          ? { kind: "ready", diff: { ...s.diff, remoteOnly: s.diff.remoteOnly.filter(r => r.path !== rel) } }
          : s
      );
      setSelectedRemote(prev => {
        const next = new Set(prev);
        next.delete(rel);
        return next;
      });
    } catch (err) {
      if (mountedRef.current) setDeleteError(`Couldn't delete "${rel}": ${err}`);
    } finally {
      if (mountedRef.current) {
        setDeleting(prev => {
          const next = new Set(prev);
          next.delete(rel);
          return next;
        });
      }
    }
  }

  async function importSelected() {
    const rels = Array.from(selectedRemote);
    if (rels.length === 0 || jobRef.current || state.kind !== "ready") return;
    const job = new AbortController();
    jobRef.current = job;
    setImporting(true);
    setImportMsg(`Importing 0 of ${rels.length}…`);
    const { completedCount, problems, remaining } = await importRemoteSelection(
      rels,
      state.diff.restoreBinding,
      job.signal,
      (checked, count) => {
        if (mountedRef.current) setImportMsg(`Checked ${checked} of ${rels.length} · ${count} imported…`);
      },
    );
    jobRef.current = null;
    if (!mountedRef.current) return;
    setImporting(false);
    setImportMsg([`Imported ${completedCount} of ${rels.length}.`, ...problems].join(" "));
    if (completedCount > 0) onImported();
    scan(remaining, selectedLocal);
  }

  async function uploadSelected() {
    const relNames = Array.from(selectedLocal);
    if (!relNames.length || jobRef.current || state.kind !== "ready") return;
    const job = new AbortController();
    jobRef.current = job;
    setUploading(true);
    setImportMsg(`Uploading 0 of ${relNames.length}…`);
    const { completedCount, problems, remaining } = await uploadRemoteSelection(
      relNames,
      job.signal,
      (checked, count) => {
        if (mountedRef.current) setImportMsg(`Checked ${checked} of ${relNames.length} · ${count} uploaded…`);
      },
    );
    jobRef.current = null;
    if (!mountedRef.current) return;
    setUploading(false);
    setImportMsg([`Uploaded ${completedCount} of ${relNames.length}.`, ...problems].join(" "));
    scan(selectedRemote, remaining);
  }

  function handleBackdropClick() {
    if (!importing && !uploading) onClose();
  }

  return (
    <div className="modal-backdrop" onClick={handleBackdropClick}>
      <div
        ref={dialogRef}
        className="modal-card modal-card-wide"
        role="dialog"
        aria-modal="true"
        aria-label="Sync diff"
        onKeyDown={e => { if (e.key === "Escape") handleBackdropClick(); }}
        onClick={e => e.stopPropagation()}
      >
        <div className="modal-header">
          <span className="modal-title">Sync diff</span>
          <button
            className="modal-close"
            onClick={onClose}
            disabled={importing || uploading}
            title={importing || uploading ? "Finish or cancel the transfer first" : undefined}
            aria-label="Close"
          >
            ×
          </button>
        </div>

        <div className="diff-body">
          {state.kind === "loading" && (
            <div className="diff-loading">
              <span className="diff-spinner" />
              <span className="settings-hint">Scanning for differences…</span>
            </div>
          )}

          {state.kind === "error" && (
            <div className="diff-error">
              <div className="msg-error">{state.message}</div>
              <div className="settings-actions">
                <button className="btn-sm" onClick={() => scan(selectedRemote)}>Retry</button>
              </div>
            </div>
          )}

          {state.kind === "ready" && (
            <>
              <DiffSection title="Available to restore from server">
                {state.diff.remoteOnly.length === 0 ? (
                  <p className="diff-empty">Nothing: the server matches this PC.</p>
                ) : (
                  <ul className="diff-list">
                    {state.diff.remoteOnly.map(f => (
                      <li key={f.path} className="diff-row">
                        <input
                          type="checkbox"
                          checked={selectedRemote.has(f.path)}
                          disabled={importing || uploading}
                          onChange={() => toggleRemote(f.path)}
                        />
                        <DiffThumb key={f.recordingObject ?? f.path} rel={f.path} recordingObject={f.recordingObject} localPath={null} mediaEndpoint={mediaEndpoint} />
                        <div className="diff-row-text">
                          <span className="diff-row-name" title={f.path}>
                            {displayNameFor(f.path, null)}
                          </span>
                          <span className="diff-row-meta">
                            {formatDate(f.modTime)} · {formatSize(f.size)}
                            {state.diff.conflicts.includes(f.path) && " · This recording needs review"}
                          </span>
                        </div>
                        <button
                          className="btn-cancel diff-delete-btn"
                          disabled={importing || uploading || deleting.has(f.path)}
                          onClick={() => deleteRemote(f.path)}
                        >
                          {deleting.has(f.path) ? "Deleting…" : "Delete from server"}
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </DiffSection>

              <DiffSection title="Local recordings available to upload">
                {state.diff.localOnly.length === 0 ? (
                  <p className="diff-empty">Nothing: this PC matches the server.</p>
                ) : (
                  <ul className="diff-list">
                    {state.diff.localOnly.map(rel => {
                      const row = clipsByName.get(rel);
                      return (
                        <li key={rel} className="diff-row">
                          <input
                            type="checkbox"
                            checked={selectedLocal.has(rel)}
                            disabled={importing || uploading}
                            onChange={() => toggleLocal(rel)}
                          />
                          <DiffThumb rel={null} localPath={row?.thumbnailPath ?? null} mediaEndpoint={mediaEndpoint} />
                          <div className="diff-row-text">
                            <span className="diff-row-name" title={rel}>
                              {row?.displayName ?? displayNameFor(rel, null)}
                            </span>
                            <span className="diff-row-meta">
                              {row ? formatDate(row.addedAt) : "n/a"}
                              {state.diff.conflicts.includes(rel) && " · Move the server copy before uploading"}
                            </span>
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                )}
              </DiffSection>

              {deleteError && <div className="msg-error">{deleteError}</div>}
            </>
          )}
        </div>

        {state.kind === "ready" && (
          <div className="diff-footer">
            <span className="diff-import-msg">{importMsg}</span>
            <div className="diff-footer-actions">
              {(importing || uploading) && (
                <button className="btn-cancel" onClick={() => jobRef.current?.abort()}>Cancel</button>
              )}
              <button
                className="btn-sm"
                onClick={uploadSelected}
                disabled={selectedLocal.size === 0 || uploading || importing || deleting.size > 0}
              >
                {uploading ? "Uploading…" : `Upload selected to server (${selectedLocal.size})`}
              </button>
              <button
                className="btn-export"
                onClick={importSelected}
                disabled={selectedRemote.size === 0 || importing || uploading || deleting.size > 0}
              >
                {importing ? "Importing…" : `Import selected to PC (${selectedRemote.size})`}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
