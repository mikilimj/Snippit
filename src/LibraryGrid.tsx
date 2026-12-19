import { useEffect, useRef, useState } from "react";
import {
  mediaUrl,
  getAppRoot,
  getWatchedFolder,
  listWatchedFolders,
  type ClipRow,
  type Folder,
} from "./api";
import { captureLabel, type LibraryView } from "./libraryView";
import { basename, clipRelName, clipsDir } from "./libraryPaths";
import {
  allSelected,
  filterClips,
  reconcileSelection,
  toggleAll,
  toggleSource,
  type Source,
  type SourceFilter,
} from "./sourceFilter";
import { useRenameDraft } from "./useRenameDraft";
import FolderRail from "./FolderRail";
import ClipContextMenu from "./ClipContextMenu";
import { Icon } from "./Icon";

interface LibraryGridProps {
  library: ClipRow[];
  /** True while the view's query is in flight, so the grid can hold its shape. */
  loading: boolean;
  /** Real error text from the failed query, or null. */
  error: string | null;
  onRetry: () => void;
  // Folder rail
  folders: Folder[];
  activeView: LibraryView;
  onSelectView: (view: LibraryView) => void;
  onDeleteFolder: (e: React.MouseEvent, folder: Folder) => void;
  creatingFolder: boolean;
  newFolderName: string;
  onNewFolderNameChange: (name: string) => void;
  onCreateFolder: () => void;
  onCancelCreateFolder: () => void;
  onStartCreateFolder: () => void;
  // Clip actions
  onOpenClip: (path: string) => void;
  onToggleFavorite: (entry: ClipRow) => void;
  onAddToFolder: (clipId: number, folderId: number) => void;
  onRemoveFromCurrentFolder: (clipId: number) => void;
  onRenameClip: (id: number, name: string) => void;
  onDeleteFromServer: (entry: ClipRow) => void;
  /** Opens the delete confirmation (index-only vs. erase the file). */
  onRequestDelete: (entry: ClipRow) => void;
  // Infra
  mediaEndpoint: string | null;
  storageProvider: string | null;
  syncedRels: Set<string>;
  appRoot: string | null | undefined;
  // Toolbar
  onRescan: () => void;
  onSettings: () => void;
  onPickClip: () => void;
  onAddClips: () => void;
}

export default function LibraryGrid({
  library,
  loading,
  error,
  onRetry,
  folders,
  activeView,
  onSelectView,
  onDeleteFolder,
  creatingFolder,
  newFolderName,
  onNewFolderNameChange,
  onCreateFolder,
  onCancelCreateFolder,
  onStartCreateFolder,
  onOpenClip,
  onToggleFavorite,
  onAddToFolder,
  onRemoveFromCurrentFolder,
  onRenameClip,
  onDeleteFromServer,
  onRequestDelete,
  mediaEndpoint,
  storageProvider,
  syncedRels,
  appRoot,
  onRescan,
  onSettings,
  onPickClip,
  onAddClips,
}: LibraryGridProps) {
  const rename = useRenameDraft<number>();
  // Card the right-click menu is open for, plus where it was opened.
  const [menu, setMenu] = useState<{ entry: ClipRow; x: number; y: number } | null>(null);
  // The card that opened the menu, so closing it can hand focus back.
  const menuTriggerRef = useRef<HTMLElement | null>(null);

  // Source-folder visibility filter (Clips/, the watch folder, watched extras).
  // The list is reloaded whenever the popover opens, so a folder added in
  // Settings shows up without restarting.
  const [sources, setSources] = useState<Source[]>([]);
  const [sourceFilter, setSourceFilter] = useState<SourceFilter>(allSelected([]));
  const [filterOpen, setFilterOpen] = useState(false);
  const filterRef = useRef<HTMLDivElement | null>(null);
  const visible = filterClips(library, sources, sourceFilter);

  function refreshSources() {
    Promise.all([getAppRoot(), getWatchedFolder(), listWatchedFolders()])
      .then(([root, watched, extras]) => {
        const seen = new Set<string>();
        const list: Source[] = [];
        const push = (path: string, label: string) => {
          if (seen.has(path)) return;
          seen.add(path);
          list.push({ key: path, label, path });
        };
        if (root) push(clipsDir(root), "Clips/");
        if (watched) push(watched, basename(watched));
        for (const extra of extras) push(extra, basename(extra));
        setSources(list);
        setSourceFilter(f => reconcileSelection(f, list.map(s => s.key)));
      })
      .catch(err => console.error("Failed to load source folders:", err));
  }

  useEffect(() => {
    refreshSources();
  }, []);

  // The popover closes on Escape or a click anywhere outside it.
  useEffect(() => {
    if (!filterOpen) return;
    function onDown(e: MouseEvent) {
      if (!filterRef.current?.contains(e.target as Node)) setFilterOpen(false);
    }
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") setFilterOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [filterOpen]);

  // Clicking the name turns it into an input (single click: no double-click to
  // discover). The click must not reach the card, which would open the clip.
  function startRename(e: React.MouseEvent, entry: ClipRow) {
    e.stopPropagation();
    rename.begin(entry.id, entry.displayName);
  }

  function commitRename() {
    const id = rename.key;
    const name = rename.finish();
    if (id === null || name === null) return;
    onRenameClip(id, name);
  }

  function openMenu(entry: ClipRow, x: number, y: number, trigger: HTMLElement) {
    menuTriggerRef.current = trigger;
    setMenu({ entry, x, y });
  }

  // Closing returns focus to the card that opened the menu, so a keyboard user
  // lands where they were instead of at the top of the document.
  function closeMenu() {
    setMenu(null);
    menuTriggerRef.current?.focus();
    menuTriggerRef.current = null;
  }

  // The card is a keyboard target in its own right: every per-clip action is
  // reachable without a pointer (the menu alone covers favourites, folders,
  // server delete and delete).
  function onCardKeyDown(e: React.KeyboardEvent<HTMLDivElement>, entry: ClipRow) {
    // The rename input lives inside the card — its keys are its own.
    if (e.target !== e.currentTarget) return;
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      onOpenClip(entry.path);
    } else if (e.key === "ContextMenu" || (e.shiftKey && e.key === "F10")) {
      e.preventDefault();
      const box = e.currentTarget.getBoundingClientRect();
      openMenu(entry, box.left + box.width / 2, box.top + box.height / 2, e.currentTarget);
    } else if (e.key === "F2") {
      e.preventDefault();
      rename.begin(entry.id, entry.displayName);
    } else if (e.key === "f" || e.key === "F") {
      e.preventDefault();
      onToggleFavorite(entry);
    }
  }

  return (
    <div className="grid-view">
      <div className="grid-header">
        {/* Folder filters share the header row: chips on the left, actions on
            the right, so the grid gets one strip of chrome instead of two. */}
        <FolderRail
          folders={folders}
          activeView={activeView}
          onSelectView={onSelectView}
          onDeleteFolder={onDeleteFolder}
          creatingFolder={creatingFolder}
          newFolderName={newFolderName}
          onNewFolderNameChange={onNewFolderNameChange}
          onCreateFolder={onCreateFolder}
          onCancelCreateFolder={onCancelCreateFolder}
          onStartCreateFolder={onStartCreateFolder}
        />

        <div className="grid-toolbar">
          {sources.length > 0 && (
            <div className="source-filter" ref={filterRef}>
              <button
                className={`btn-sm source-filter-btn${sourceFilter.all ? "" : " on"}`}
                aria-expanded={filterOpen}
                title="Sort the grid by source folder"
                onClick={() => {
                  setFilterOpen(open => !open);
                  if (!filterOpen) refreshSources();
                }}
              >
                <Icon name="sort" size={14} />
                {sourceFilter.all
                  ? "Sort"
                  : `Sort (${sourceFilter.picked.length}/${sources.length})`}
                <Icon name="chevron" size={12} />
              </button>
              {filterOpen && (
                <div
                  className="source-filter-panel"
                  role="group"
                  aria-label="Sort the grid by source folder"
                >
                  <p className="source-filter-title">Show clips from</p>
                  <ul className="source-list">
                    <li className="source-row">
                      <label className="source-check">
                        <input
                          type="checkbox"
                          checked={sourceFilter.all}
                          ref={el => {
                            if (el)
                              el.indeterminate =
                                !sourceFilter.all &&
                                sourceFilter.picked.length > 0 &&
                                sourceFilter.picked.length < sources.length;
                          }}
                          onChange={() =>
                            setSourceFilter(f => toggleAll(f, sources.map(s => s.key)))
                          }
                        />
                        <span className="source-name">All</span>
                        <span className="source-path">
                          {sources.length} folder{sources.length === 1 ? "" : "s"}
                        </span>
                      </label>
                    </li>
                    {sources.map(src => (
                      <li className="source-row" key={src.key}>
                        <label className="source-check" title={src.path}>
                          <input
                            type="checkbox"
                            checked={sourceFilter.all || sourceFilter.picked.includes(src.key)}
                            onChange={() => setSourceFilter(f => toggleSource(f, src.key))}
                          />
                          <span className="source-name">{src.label}</span>
                          <span className="source-path">{src.path}</span>
                        </label>
                      </li>
                    ))}
                  </ul>
                </div>
              )}
            </div>
          )}
          <button
            className="btn-sm"
            title="Re-scan watched folders"
            aria-label="Re-scan watched folders"
            onClick={onRescan}
          >
            <Icon name="refresh" />
          </button>
          <button
            className="btn-sm"
            title="Settings"
            aria-label="Settings"
            onClick={onSettings}
          >
            <Icon name="settings" />
          </button>
          <button className="btn-sm" onClick={onAddClips}>+ Add</button>
          <button className="btn-sm" onClick={onPickClip}>+ Open</button>
        </div>
      </div>
      {error ? (
        <div className="grid-state">
          <p className="grid-empty">Couldn't load the library.</p>
          <pre className="grid-state-detail">{error}</pre>
          <button onClick={onRetry}>Try again</button>
        </div>
      ) : loading ? (
        <div className="grid-cards" aria-busy="true" aria-label="Loading clips">
          {[0, 1, 2, 3, 4, 5].map(i => (
            <div className="grid-card grid-card-skeleton" key={i}>
              <div className="grid-thumb-wrap" />
              <div className="grid-card-body">
                <div className="skeleton-line" />
                <div className="skeleton-line skeleton-line-short" />
              </div>
            </div>
          ))}
        </div>
      ) : library.length === 0 ? (
        <p className="grid-empty">
          {activeView.kind === "all"
            ? "Open a clip to add it here."
            : activeView.kind === "favorites"
              ? "No favorites yet. Right-click a clip to add one."
              : activeView.kind === "unsorted"
                ? "Nothing unsorted: every clip is filed away."
                : "No clips in this folder yet."}
        </p>
      ) : visible.length === 0 ? (
        <p className="grid-empty">No clips in the selected sources.</p>
      ) : (
        <div className="grid-cards">
          {visible.map(entry => {
            const captured = captureLabel(entry);
            const editing = rename.editing && rename.key === entry.id;
            return (
              <div
                key={entry.id}
                className="grid-card"
                /* While renaming, the card drops its button role: the input
                   inside must not sit inside a button. Focus stays in the input. */
                role={editing ? undefined : "button"}
                tabIndex={editing ? -1 : 0}
                aria-label={`Open ${entry.displayName}`}
                onClick={() => onOpenClip(entry.path)}
                onContextMenu={e => {
                  e.preventDefault();
                  openMenu(entry, e.clientX, e.clientY, e.currentTarget);
                }}
                onKeyDown={e => onCardKeyDown(e, entry)}
                aria-keyshortcuts="Enter Space Shift+F10 F2 F"
                title={`${entry.path}\nEnter opens · F2 renames · F toggles favorite · Shift+F10 opens actions`}
              >
              <div className="grid-thumb-wrap">
                {entry.thumbnailPath && mediaEndpoint ? (
                  <img
                    className="grid-thumb"
                    src={mediaUrl(mediaEndpoint, entry.thumbnailPath)}
                    alt=""
                    loading="lazy"
                  />
                ) : (
                  <div className="grid-thumb grid-thumb-empty" />
                )}
                <span className="grid-duration">
                  {entry.durationSecs.toFixed(1)}s
                </span>
                {entry.favorite && <span className="grid-fav-badge">★</span>}
              </div>
              <div className="grid-card-body">
                {editing ? (
                  <input
                    className="grid-card-rename-input"
                    autoFocus
                    value={rename.draft}
                    onClick={e => e.stopPropagation()}
                    onContextMenu={e => e.stopPropagation()}
                    onChange={e => rename.setDraft(e.target.value)}
                    onKeyDown={e => {
                      if (e.key === "Enter") commitRename();
                      if (e.key === "Escape") rename.cancel();
                    }}
                    onBlur={commitRename}
                  />
                ) : (
                  <div
                    className="grid-card-name"
                    title="Click to rename"
                    onClick={e => startRename(e, entry)}
                  >
                    {entry.favorite && <span className="fav-inline">★ </span>}
                    {entry.displayName}
                  </div>
                )}
                <div className="grid-card-meta">
                  {entry.missing ? "Missing file" : `${entry.width}×${entry.height}`}{captured && ` · ${captured}`}
                </div>
              </div>
              </div>
            );
          })}
        </div>
      )}

      {menu && (
        <ClipContextMenu
          entry={menu.entry}
          x={menu.x}
          y={menu.y}
          folders={folders}
          activeView={activeView}
          storageProvider={storageProvider}
          syncedToServer={syncedRels.has(clipRelName(appRoot, menu.entry.path) ?? "")}
          onClose={closeMenu}
          onToggleFavorite={() => onToggleFavorite(menu.entry)}
          onAddToFolder={folderId => onAddToFolder(menu.entry.id, folderId)}
          onRemoveFromCurrentFolder={() => onRemoveFromCurrentFolder(menu.entry.id)}
          onDelete={() => onRequestDelete(menu.entry)}
          onDeleteFromServer={() => onDeleteFromServer(menu.entry)}
        />
      )}
    </div>
  );
}
