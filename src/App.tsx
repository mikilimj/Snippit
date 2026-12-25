import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { confirm as confirmFileEdit, open, save } from "@tauri-apps/plugin-dialog";
import { probeClip, exportTrim, exportCompressed, cancelExport, prepareAudioTracks, prepareVideoOnly, evictPreview, type PreviewAudioTrack, getAppRoot, libraryRecoveryWarnings, addToLibrary, listLibrary, removeFromLibrary, deleteClipFile, rescanLibrary, setClipFavorite, renameLibraryClip, createFolder, listFolders, deleteFolder, addClipToFolder, removeClipFromFolder, listClipsInFolder, listUnsortedLibrary, ensureProxy, storageStatus, storageSyncedRelNames, storageDeleteRemote, type ClipMeta, type ClipRow, type ExportMode, type ExportProgress, type StorageStatus, type Folder, type TrackConfig, type SetupResult } from "./api";
import { claimImportDrop, editClipFile, clipOriginalStatus, recoverClipOriginal, exportSequence, getMediaEndpoint, mediaUrl, pickVideoFile, type MusicOverlay, type FolderMove, type ImportDrop } from "./api";
import { createLibraryRequestGate, newClipBelongsInView, applyFavorite, applyRename, upsertByCapture, type LibraryView } from "./libraryView";
import { canRemoveIndexOnly, clipRelName } from "./libraryPaths";
import { claimPreviewRetry, previewPath, shouldTryProxy } from "./preview";
import { ChunkedAudioEngine } from "./audioEngine";
import { moveSegment, remapSegments, removeSegment, toBackendSegments, type SequenceSegment } from "./sequence";
import { exportFailureMessage, isCustomSelectionValid, resolveTargetMb } from "./exportOptions";
import { setIn, setOut } from "./trim";
import { Timeline } from "./Timeline";
import { PlayerControls } from "./PlayerControls";
import { useResizable } from "./useResizable";
import { fitPreviewHeightVh, previewHeightBudgetPx, snapPreviewHeightVh } from "./resizable";
import { canAcceptImportDrop, unsupportedDropNotice } from "./importDrop";
import { FirstRunWizard } from "./FirstRunWizard";
import { SettingsModal } from "./SettingsModal";
import { SyncDiffModal } from "./SyncDiffModal";
import AddClipsDialog from "./AddClipsDialog";
import LibraryGrid from "./LibraryGrid";
import AudioPanel from "./AudioPanel";
import { reconcileMix, type MixSnapshot } from "./mixer";
import ExportControls from "./ExportControls";
import SequencePanel from "./SequencePanel";
import { useDialogFocus } from "./useDialogFocus";
import { useRenameDraft } from "./useRenameDraft";
import DeleteClipDialog, { type DeleteMode } from "./DeleteClipDialog";
import "./App.css";

function basename(p: string) {
  return p.split(/[\\/]/).pop() ?? p;
}

const isMacOS = /Macintosh|Mac OS X/i.test(navigator.userAgent);

function setWindowFullscreen(fullscreen: boolean): Promise<void> {
  return invoke<void>("set_window_fullscreen", { fullscreen });
}

function isWindowFullscreen(): Promise<boolean> {
  return invoke<boolean>("is_window_fullscreen");
}

function audioPreviewRetryKey(streamIndex: number) {
  return `audio-stream:${streamIndex}`;
}

const MIN_PREVIEW_HEIGHT = 16;
const DEFAULT_PREVIEW_HEIGHT = 34;
// Storage ceiling only; the inline editor viewport caps the visible height.
const MAX_PREVIEW_HEIGHT = 100;
const wideEditor = window.matchMedia("(min-width: 760px)");

function subscribeWideEditor(onChange: () => void) {
  wideEditor.addEventListener("change", onChange);
  return () => wideEditor.removeEventListener("change", onChange);
}

function App() {
  const [path, setPath] = useState<string | null>(null);
  const sideBySide = useSyncExternalStore(subscribeWideEditor, () => wideEditor.matches);
  const editorRef = useDialogFocus(path !== null);
  const [gridNotice, setGridNotice] = useState<string | null>(null);
  const [meta, setMeta] = useState<ClipMeta | null>(null);
  // The library row for the open clip (null until the probe/upsert finishes).
  // The popup header shows and edits its display name.
  const [openRow, setOpenRow] = useState<ClipRow | null>(null);
  // Clip awaiting delete confirmation, and the popup header's rename draft.
  const [deleteTarget, setDeleteTarget] = useState<ClipRow | null>(null);
  const headerRename = useRenameDraft<number>();
  const [error, setError] = useState<string | null>(null);
  const [videoError, setVideoError] = useState<string | null>(null);
  // Preview proxy (spec §4.4): set when the WebView can't decode the original.
  const [proxyPath, setProxyPath] = useState<string | null>(null);
  const [proxyStatus, setProxyStatus] = useState<string | null>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  // A path alone cannot distinguish closing and reopening the same clip.
  const previewGeneration = useRef(0);
  // The player block (picture + timetable + transport) — the fullscreen target.
  const playerShellRef = useRef<HTMLDivElement>(null);
  // True while the macOS window fullscreen request is active, so a resize event
  // can tell a native fullscreen exit from ordinary window resizing.
  const macWindowFullscreenRef = useRef(false);
  // Guards the keydown that may arrive just after macOS already exited fullscreen.
  const lastFullscreenExitRef = useRef(0);
  const modalBodyRef = useRef<HTMLDivElement>(null);
  const [inPoint, setInPoint] = useState<number | null>(null);
  const [outPoint, setOutPoint] = useState<number | null>(null);
  const [status, setStatus] = useState<string | null>(null);
  const [library, setLibrary] = useState<ClipRow[]>([]);
  // `library` starts empty, so an empty result and a failed query must be told
  // apart explicitly: without these two the grid shows "no clips" while loading
  // and after an error, which is a lie in two different directions.
  const [libraryState, setLibraryState] = useState<"loading" | "ready" | "error">("loading");
  const [libraryError, setLibraryError] = useState<string | null>(null);
  const [folders, setFolders] = useState<Folder[]>([]);
  const [activeView, setActiveView] = useState<LibraryView>({ kind: "all" });
  const [creatingFolder, setCreatingFolder] = useState(false);
  const [newFolderName, setNewFolderName] = useState("");
  const [mediaEndpoint, setMediaEndpoint] = useState<string | null>(null);
  const [sizeSelection, setSizeSelection] = useState("original");
  const [customMb, setCustomMb] = useState("");
  const customSizeRef = useRef<HTMLInputElement>(null);
  const [showCustomSizeError, setShowCustomSizeError] = useState(false);
  const [exportMode, setExportMode] = useState<ExportMode>("fast");
  const [exportJob, setExportJob] = useState<"trim" | "sequence" | null>(null);
  const exportActionRef = useRef<HTMLButtonElement>(null);
  const exporting = exportJob !== null;
  const [exportStatus, setExportStatus] = useState<string | null>(null);
  const [cancellingExport, setCancellingExport] = useState(false);
  const [fileEdit, setFileEdit] = useState<"trim" | "restore" | null>(null);
  const [originalStatus, setOriginalStatus] = useState<"restore" | "recover" | null>(null);
  const [progress, setProgress] = useState<ExportProgress | null>(null);
  // Light timeline (spec §4.3): an ordered list of trimmed segments + optional music.
  const [segments, setSegments] = useState<SequenceSegment[]>([]);
  const [music, setMusic] = useState<MusicOverlay | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [diffOpen, setDiffOpen] = useState(false);
  const [addDialog, setAddDialog] = useState<{ paths: string[]; notice: string | null } | null>(null);
  const [storageProvider, setStorageProvider] = useState<string | null>(null);
  const [syncedRels, setSyncedRels] = useState<Set<string>>(new Set());
  // Playback state for the transport bar. Toggled on play/pause only, so
  // playback never re-renders the app.
  const [playing, setPlaying] = useState(false);
  // Master preview volume/mute: one multiply on top of the per-track mix.
  const [masterVolume, setMasterVolume] = useState(1);
  const [masterMuted, setMasterMuted] = useState(false);
  // Fullscreen: the DOM Fullscreen API on the player block. `playerExpanded` is
  // the in-window fallback for WebViews that refuse the request.
  const [isFullscreen, setIsFullscreen] = useState(false);
  const [playerExpanded, setPlayerExpanded] = useState(false);
  // Initialized to the storage ceiling so the persisted vh preference survives
  // until the inline editor viewport is measured.
  const [previewMaxVh, setPreviewMaxVh] = useState(MAX_PREVIEW_HEIGHT);
  const videoHeight = useResizable({
    axis: "y",
    defaultSize: DEFAULT_PREVIEW_HEIGHT,
    min: MIN_PREVIEW_HEIGHT,
    max: previewMaxVh,
    storageKey: "snippit:videoMaxHeightVh",
    snapSize: size => {
      const video = videoRef.current;
      const shell = playerShellRef.current;
      if (!video?.videoWidth || !shell) return size;
      const contentWidth = shell.getBoundingClientRect().width - 2 * video.clientLeft;
      const fullWidthHeight = contentWidth * (video.videoHeight / video.videoWidth) + 2 * video.clientTop;
      return snapPreviewHeightVh(size, fullWidthHeight, window.innerHeight, MIN_PREVIEW_HEIGHT, previewMaxVh);
    },
  });
  // `undefined` = still checking, `null` = needs first-run setup, string = configured root
  const [appRoot, setAppRoot] = useState<string | null | undefined>(undefined);

  // ── Multi-track audio state ──────────────────────────────────────────────────
  const [strictPreviewMix, setStrictPreviewMix] = useState(false);
  const [changedStreams, setChangedStreams] = useState<number[]>([]);
  const [trackConfigs, setTrackConfigs] = useState<TrackConfig[]>([]);
  const [audioTrackPaths, setAudioTrackPaths] = useState<(PreviewAudioTrack | null)[]>([]);
  const [audioFailures, setAudioFailures] = useState<Record<number, string>>({});
  const [rebuildingAudio, setRebuildingAudio] = useState<number[]>([]);
  const previewRetries = useRef(new Set<string>());
  const [videoRebuild, setVideoRebuild] = useState(0);
  const [audioReady, setAudioReady] = useState(false);
  const [audioPreparingMsg, setAudioPreparingMsg] = useState<string | null>(null);
  // Video-only remux of the active preview source; loaded once the audio engine
  // owns playback so the <video> stops registering an OS audio stream.
  const [videoOnlyPath, setVideoOnlyPath] = useState<string | null>(null);
  // Remux result waiting for the engine to take over — built eagerly at probe
  // time so the swap can happen the instant audio is ready.
  const [preparedVideoOnly, setPreparedVideoOnly] = useState<string | null>(null);

  // Refs that live outside React's render cycle
  const trackConfigsRef = useRef<TrackConfig[]>([]);
  const audioCtxRef = useRef<AudioContext | null>(null);
  const engineRef = useRef<ChunkedAudioEngine | null>(null);
  // Master preview gain, mirrored in a ref so a freshly built engine picks up
  // the current bar setting without rebuilding on every volume change.
  const masterGainRef = useRef(1);
  // Playback position/state to restore after the video-only source swap remounts
  // the <video> element.
  const restoreAfterSwapRef = useRef<{ time: number; paused: boolean } | null>(null);
  // A video-only remux that failed to play is never retried for this clip.
  const videoOnlyFailedRef = useRef(false);
  // Set while the video-only swap pauses the outgoing <video> on purpose, so the
  // ordinary pause handler doesn't also park the audio engine.
  const swappingRef = useRef(false);

  // Keep the ref in sync so Web Audio effects can read current config
  useEffect(() => {
    trackConfigsRef.current = trackConfigs;
  }, [trackConfigs]);

  useEffect(() => {
    getMediaEndpoint().then(setMediaEndpoint).catch(err => setGridNotice(String(err)));
  }, []);

  const indexedPath = openRow && openRow.id > 0 ? openRow.path : null;
  useEffect(() => {
    let active = true;
    setOriginalStatus(null);
    if (indexedPath && !fileEdit) {
      clipOriginalStatus(indexedPath).then(available => {
        if (active) setOriginalStatus(available);
      }).catch(err => {
        if (active) setError(String(err));
      });
    }
    return () => { active = false; };
  }, [indexedPath, fileEdit]);

  useLayoutEffect(() => {
    if (exportJob) exportActionRef.current?.focus({ preventScroll: true });
  }, [exportJob]);

  // Live export progress streamed from the Rust engine (spec §4.5).
  useEffect(() => {
    const unlisten = listen<ExportProgress>("export-progress", e => setProgress(e.payload));
    return () => {
      unlisten.then(f => f());
    };
  }, []);

  useEffect(() => {
    getAppRoot()
      .then(setAppRoot)
      .catch(() => setAppRoot(null));
    void libraryRecoveryWarnings().then(warnings => {
      if (warnings.length) setGridNotice(warnings.join(" "));
    }).catch(err => setGridNotice(String(err)));
  }, []);

  const [viewRequests] = useState(createLibraryRequestGate);
  const [folderRequests] = useState(createLibraryRequestGate);
  const currentLibrary = useRef({ root: appRoot, view: activeView });

  useLayoutEffect(() => {
    currentLibrary.current = { root: appRoot, view: activeView };
    return () => viewRequests.invalidate();
  }, [appRoot, activeView, viewRequests]);

  useLayoutEffect(() => () => folderRequests.invalidate(), [appRoot, folderRequests]);

  // Fetch the clips for the given filter view from the backend. Each view maps
  // to a dedicated query so folder/unsorted membership stays server-authoritative.
  async function loadView(showLoading = true) {
    const { root, view } = currentLibrary.current;
    if (typeof root !== "string") return;
    const isCurrent = viewRequests.begin();
    if (showLoading) {
      setLibraryState("loading");
      setLibraryError(null);
    }
    try {
      let rows: ClipRow[];
      switch (view.kind) {
        case "all":
          rows = await listLibrary();
          break;
        case "favorites":
          rows = (await listLibrary()).filter(c => c.favorite);
          break;
        case "unsorted":
          rows = await listUnsortedLibrary();
          break;
        case "folder":
          rows = await listClipsInFolder(view.id);
          break;
      }
      if (!isCurrent()) return;
      setLibrary(rows);
      setLibraryError(null);
      setLibraryState("ready");
    } catch (err) {
      if (!isCurrent()) return;
      console.error("Failed to load library view:", err);
      setLibraryError(String(err));
      setLibraryState("error");
    }
  }

  // Load the clips for the active view once setup is configured, and whenever
  // the user switches views.
  useEffect(() => {
    if (typeof appRoot !== "string") return;
    loadView();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [appRoot, activeView]);

  function refreshFolders() {
    if (typeof currentLibrary.current.root !== "string") return;
    const isCurrent = folderRequests.begin();
    listFolders()
      .then(rows => { if (isCurrent()) setFolders(rows); })
      .catch(err => { if (isCurrent()) console.error("Failed to load folders:", err); });
  }

  // Load the virtual folders once setup is configured.
  useEffect(() => {
    if (typeof appRoot !== "string") return;
    refreshFolders();
  }, [appRoot]);

  // Treat watcher events as invalidations. Only the current backend query can
  // tell whether the changed row belongs in this view.
  useEffect(() => {
    if (typeof appRoot !== "string") return;
    let active = true;
    const unlisten = listen("clip-added", () => { if (active) void loadView(false); });
    return () => {
      active = false;
      unlisten.then(f => f());
    };
  }, [appRoot]);

  // "Delete from server" enablement: which provider is connected, and which
  // clips sync_state records as uploaded. Refreshed on every sync-status
  // transition, since finished uploads grow the synced set.
  useEffect(() => {
    if (typeof appRoot !== "string") return;
    let request = 0;
    async function refresh() {
      const current = ++request;
      try {
        const status = await storageStatus();
        if (current !== request) return;
        setStorageProvider(status.ready ? status.provider : null);
        if (!status.ready) setDiffOpen(false);
        const rels = status.ready ? await storageSyncedRelNames() : [];
        if (current === request) setSyncedRels(new Set(rels));
      } catch {
        if (current !== request) return;
        setStorageProvider(null);
        setDiffOpen(false);
        setSyncedRels(new Set());
      }
    }
    void refresh();
    const unlisten = listen<StorageStatus>("sync-status", ({ payload }) => {
      if (!payload.ready) {
        request++;
        setStorageProvider(null);
        setSyncedRels(new Set());
        setDiffOpen(false);
        return;
      }
      void refresh();
    });
    return () => {
      request++;
      unlisten.then(f => f());
    };
  }, [appRoot]);

  // A library import (spec §4.6) rewrites the index wholesale — reload the current
  // view and the folder list when the backend signals it changed.
  useEffect(() => {
    if (typeof appRoot !== "string") return;
    let active = true;
    const unlisten = listen("library-changed", () => {
      if (!active) return;
      void loadView(false);
      refreshFolders();
    });
    return () => {
      active = false;
      unlisten.then(f => f());
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [appRoot]);

  // Native window drops open the Add dialog with Rust-authorized picks, but only
  // on the plain library view — never over onboarding, the clip editor or another
  // modal. Rust stages the drop without authorizing it; only an accepted drop is
  // claimed here (by opaque id), so ignored drops never enter ImportPicks. The
  // ref lets the listener stay mounted while reading current UI state.
  const dropScope = useRef({ appRoot, path, settingsOpen, diffOpen, deleteTarget, addDialog });
  useLayoutEffect(() => {
    dropScope.current = { appRoot, path, settingsOpen, diffOpen, deleteTarget, addDialog };
  });
  useEffect(() => {
    let active = true;
    const unlisten = listen<ImportDrop>("import-drop", event => {
      if (!active) return;
      const scope = dropScope.current;
      if (!canAcceptImportDrop(scope)) return;
      const notice = unsupportedDropNotice(event.payload.rejected);
      if (event.payload.paths.length === 0) {
        if (notice) setGridNotice(notice);
        return;
      }
      void claimImportDrop(event.payload.id)
        .then(() => {
          if (!active || !canAcceptImportDrop(dropScope.current)) return;
          setGridNotice(null);
          setAddDialog({ paths: event.payload.paths, notice });
        })
        .catch(() => {});
    });
    return () => {
      active = false;
      unlisten.then(f => f());
    };
  }, []);

  // Keep the preview's maximum height inside the inline editor viewport; the
  // existing pane/body overflow scrolling then keeps the timeline and controls
  // reachable at the maximum size.
  useLayoutEffect(() => {
    if (!path || isFullscreen || playerExpanded) return;
    const body = modalBodyRef.current;
    const modal = body?.closest<HTMLElement>(".clip-modal");
    const backdrop = modal?.parentElement;
    if (!body || !modal || !backdrop) return;
    const bodyEl = body;
    const modalEl = modal;
    const backdropEl = backdrop;
    const header = Array.from(modalEl.children).find(
      (el): el is HTMLElement => el instanceof HTMLElement && el.classList.contains("clip-modal-header"),
    );
    function footer() {
      // In side-by-side layout the footer lives inside the settings pane, so
      // look through the whole modal tree rather than only its direct children.
      return modalEl.querySelector<HTMLElement>(".clip-export-footer");
    }
    function updateMax() {
      const backdropStyle = getComputedStyle(backdropEl);
      const modalStyle = getComputedStyle(modalEl);
      const bodyStyle = getComputedStyle(bodyEl);
      const px = (value: string) => parseFloat(value) || 0;
      const backdropPadding = px(backdropStyle.paddingTop) + px(backdropStyle.paddingBottom);
      const modalBorder = px(modalStyle.borderTopWidth) + px(modalStyle.borderBottomWidth);
      const bodyPadding = px(bodyStyle.paddingTop) + px(bodyStyle.paddingBottom);
      const available = previewHeightBudgetPx(
        window.innerHeight,
        backdropPadding,
        modalBorder,
        header?.offsetHeight ?? 0,
        footer()?.offsetHeight ?? 0,
        bodyPadding,
      );
      setPreviewMaxVh(fitPreviewHeightVh(available, window.innerHeight, MIN_PREVIEW_HEIGHT, MAX_PREVIEW_HEIGHT));
    }
    updateMax();
    const observer = new ResizeObserver(updateMax);
    observer.observe(backdropEl);
    if (header) observer.observe(header);
    const currentFooter = footer();
    if (currentFooter) observer.observe(currentFooter);
    window.addEventListener("resize", updateMax);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", updateMax);
    };
  }, [path, sideBySide, isFullscreen, playerExpanded]);

  // Until Web Audio takes over, apply the transport to the element itself.
  // Source swaps remount it even if neither volume nor mute changed.
  useLayoutEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    video.volume = masterVolume;
    video.muted = strictPreviewMix || audioReady || masterMuted || masterVolume === 0;
  }, [strictPreviewMix, audioReady, masterMuted, masterVolume, path, proxyPath, videoOnlyPath]);

  // Apply the transport bar's master volume to the live engine (and remember it
  // for engines built later, i.e. the next clip).
  useEffect(() => {
    const gain = masterMuted ? 0 : masterVolume;
    masterGainRef.current = gain;
    engineRef.current?.setMasterGain(gain);
  }, [masterVolume, masterMuted]);

  // ── Tear down the chunked audio engine ────────────────────────────────────────
  // Deterministic, not GC-driven: the engine holds decoded PCM buffers and live
  // AudioBufferSourceNodes; dispose stops and disconnects everything at once.
  // The AudioContext itself is kept for the app's lifetime — it is the ONE audio
  // stream the app registers with the OS mixer, and recreating it would make the
  // app flicker in and out of the system volume panel.
  function teardownAudio() {
    engineRef.current?.dispose();
    engineRef.current = null;
  }

  // ── (Re-)build the audio engine whenever extracted track paths arrive ─────────
  // Track audio never touches an <audio> element: on WebKitGTK every media
  // element registers its own (muted) system audio sink even when captured into
  // Web Audio, which made each track show up as a separate stream in the OS
  // mixer. The engine schedules ffmpeg-decoded PCM chunks on the shared
  // AudioContext instead.
  useEffect(() => {
    if (audioTrackPaths.length === 0) return;

    teardownAudio();

    if (!audioCtxRef.current || audioCtxRef.current.state === "closed") {
      audioCtxRef.current = new AudioContext();
    }
    const ctx = audioCtxRef.current;

    const initialGains = audioTrackPaths.map((_, i) => {
      const cfg = trackConfigsRef.current[i];
      return (cfg?.enabled ?? true) ? (cfg?.volume ?? 1) : 0;
    });
    const generation = previewGeneration.current;
    const engine = new ChunkedAudioEngine(
      ctx,
      audioTrackPaths,
      meta?.durationSecs ?? 0,
      initialGains,
      (track, chunk, error) => {
        if (generation !== previewGeneration.current) return;
        const stream = meta?.audioTracks[track]?.index;
        setAudioFailures(prev => ({ ...prev, [track]: `Stream ${stream ?? track + 1}, audio chunk ${chunk + 1}: ${error}` }));
      },
      track => {
        if (generation !== previewGeneration.current) return;
        setAudioFailures(prev => Object.fromEntries(Object.entries(prev).filter(([index]) => Number(index) !== track)));
      },
    );
    engineRef.current = engine;
    engine.setMasterGain(masterGainRef.current);

    // If video is already playing when tracks become ready, start in sync
    const v = videoRef.current;
    if (v && !v.paused) {
      engine.play(v.currentTime);
    }

    setAudioReady(true);

    return teardownAudio;
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [audioTrackPaths]);

  // ── Sync the engine when video plays / pauses / seeks ─────────────────────────
  function onVideoPlay() {
    setPlaying(true);
    const v = videoRef.current;
    if (v) engineRef.current?.play(v.currentTime);
  }

  // pause() stops the scheduled sources; the AudioContext keeps running so the
  // app's one OS audio stream survives pause/play cycles (suspending it makes
  // WebKitGTK register a fresh sink-input on every resume).
  function onVideoPause() {
    // The video-only swap pauses the outgoing element deliberately (see the swap
    // effect) and the fresh element resumes where playback left off. Neither the
    // transport state nor the engine should react to that — reacting to it would
    // punch an audible hole in a transition that is supposed to be seamless.
    if (swappingRef.current) return;
    setPlaying(false);
    engineRef.current?.pause();
  }

  // Periodic drift/stall correction, driven by the video's timeupdate (a few
  // times a second): re-anchors the engine if it drifts off the video clock and
  // tops up the chunk schedule. Deliberately no setState — playback must not
  // re-render the app.
  function onVideoTimeUpdate() {
    const v = videoRef.current;
    if (v) engineRef.current?.tick(v.currentTime, v.paused);
  }

  // While the video rebuffers, park the audio so it doesn't run ahead;
  // onPlaying (→ onVideoPlay) resyncs and resumes it.
  function onVideoWaiting() {
    engineRef.current?.pause();
  }

  // The element has no native controls any more, but a volume-change can still
  // come from elsewhere (OS media keys, a stale attribute on a swapped source).
  // Unmuting it would play its own decoded audio alongside the Web Audio mix,
  // where no slider can reach it — so once Web Audio owns playback, force it back.
  function onVideoVolumeChange() {
    const v = videoRef.current;
    if (v && (audioReady || strictPreviewMix) && !v.muted) {
      v.muted = true;
    }
  }

  function onVideoSeeked() {
    const v = videoRef.current;
    if (v) engineRef.current?.seek(v.currentTime);
  }

  // The video-only swap remounts the <video> (its key is the source path);
  // land the fresh element where playback left off. When the engine kept
  // playing through the swap, its clock — not the pre-swap snapshot — is where
  // the audio is now, so resuming there keeps the transition seamless.
  function onVideoLoadedMetadata() {
    swappingRef.current = false;
    const r = restoreAfterSwapRef.current;
    const v = videoRef.current;
    if (!r || !v) return;
    restoreAfterSwapRef.current = null;
    v.currentTime = r.paused ? r.time : engineRef.current?.currentMediaTime() ?? r.time;
    // If resuming is refused, park the engine too — otherwise audio would keep
    // running against a frozen video with no timeupdate ticks to correct it.
    if (!r.paused) v.play().catch(() => {
      if (videoRef.current !== v) return;
      engineRef.current?.pause();
      setPlaying(false);
    });
  }

  // Native-first, proxy-fallback (spec §4.4): if the WebView can't decode the
  // original, transcode a 720p H.264 proxy in the background and switch to it.
  // If the proxy itself fails, surface the error instead of looping.
  function handleVideoError(e: React.SyntheticEvent<HTMLVideoElement>) {
    if (e.currentTarget !== videoRef.current) return;
    const err = e.currentTarget.error;
    if (videoOnlyPath) {
      swappingRef.current = false;
      if (!restoreAfterSwapRef.current) {
        const v = videoRef.current;
        restoreAfterSwapRef.current = v ? { time: v.currentTime, paused: v.paused } : null;
      }
      setPreparedVideoOnly(null);
      setVideoOnlyPath(null);
      videoOnlyFailedRef.current = true;
      if (claimPreviewRetry(previewRetries.current, videoOnlyPath)) {
        const generation = previewGeneration.current;
        void evictPreview(videoOnlyPath).then(() => {
          if (generation !== previewGeneration.current) return;
          videoOnlyFailedRef.current = false;
          setVideoRebuild(value => value + 1);
        }).catch(() => { /* Keep playing the previous source. */ });
      }
      return;
    }
    if (path && proxyPath && claimPreviewRetry(previewRetries.current, proxyPath)) {
      const generation = previewGeneration.current;
      setProxyStatus("Rebuilding the compatible preview…");
      void evictPreview(proxyPath).then(() => ensureProxy(path)).then(rebuilt => {
        if (generation !== previewGeneration.current) return;
        setProxyPath(rebuilt);
        setProxyStatus(null);
        videoRef.current?.load();
      }).catch(error => {
        if (generation !== previewGeneration.current) return;
        setProxyStatus(null);
        setVideoError(`Couldn't rebuild the preview: ${error}`);
      });
      return;
    }
    if (path && shouldTryProxy(proxyPath)) {
      setVideoError(null);
      setProxyStatus("This format won't play natively. Building a compatible preview…");
      const generation = previewGeneration.current;
      ensureProxy(path)
        .then(pp => {
          if (generation !== previewGeneration.current) return;
          setPreparedVideoOnly(null);
          setProxyPath(pp);
          setProxyStatus(null);
        })
        .catch(genErr => {
          if (generation !== previewGeneration.current) return;
          setProxyStatus(null);
          setVideoError(`Couldn't build a preview: ${genErr}`);
        });
      return;
    }
    setVideoError(
      `Playback error (code ${err?.code ?? "?"}): ${err?.message || "unsupported or inaccessible file"}`
    );
  }

  async function retryPreviewTrack(track: number) {
    if (!path || !meta) return;
    const engine = engineRef.current;
    const source = engine?.trackSource(track);
    const stream = meta.audioTracks[track];
    if (!stream || !claimPreviewRetry(previewRetries.current, audioPreviewRetryKey(stream.index))) return;
    const generation = previewGeneration.current;
    setRebuildingAudio(prev => [...prev, track]);
    try {
      if (source) await evictPreview(source.path);
      const [replacement] = await prepareAudioTracks(path, [stream.index]);
      if (!replacement) throw new Error("Audio preview was not generated.");
      if (generation === previewGeneration.current && engine === engineRef.current) {
        engine?.retryTrack(track, replacement);
      }
    } catch (error) {
      if (generation === previewGeneration.current) {
        setAudioFailures(prev => ({ ...prev, [track]: `Stream ${stream.index} could not be rebuilt: ${error}` }));
      }
    } finally {
      if (generation === previewGeneration.current) setRebuildingAudio(prev => prev.filter(index => index !== track));
    }
  }

  // ── Per-track config update: applies immediately to the engine's gain node ────
  function updateTrackConfig(i: number, patch: Partial<TrackConfig>) {
    setTrackConfigs(prev => {
      const next = prev.map((c, idx) => idx === i ? { ...c, ...patch } : c);
      const cfg = next[i];
      trackConfigsRef.current = next;
      engineRef.current?.setTrackGain(i, cfg.enabled ? cfg.volume : 0);
      return next;
    });
  }

  // ── Video-only source swap ─────────────────────────────────────────────────────
  // A file with no audio track never gets an audio pipeline in the WebView, so
  // a remuxed <video> source stops registering its own (muted) stream with the
  // OS mixer — leaving the shared AudioContext as the app's single stream on
  // Linux and Windows alike. The remux starts as soon as the clip is probed
  // (it's a stream copy, usually near-instant) so the window where the original
  // — with its audio pipeline — is on screen stays as short as possible.
  useEffect(() => {
    if (!path || !meta || meta.audioTracks.length === 0 || videoOnlyFailedRef.current) return;
    const source = proxyPath ?? path;
    let cancelled = false;
    prepareVideoOnly(source)
      .then(vo => {
        if (cancelled || videoOnlyFailedRef.current) return;
        setPreparedVideoOnly(vo);
      })
      .catch(err => {
        // Not fatal: playback continues from the muted original.
        console.error("Video-only remux failed:", err);
      });
    return () => {
      cancelled = true;
    };
  }, [meta, path, proxyPath, videoRebuild]);

  // Apply the prepared remux only once the engine owns audio — swapping earlier
  // would silence the clip (the remux has no audio to fall back on).
  useEffect(() => {
    if (!preparedVideoOnly || !audioReady || videoOnlyFailedRef.current) return;
    const v = videoRef.current;
    restoreAfterSwapRef.current = v ? { time: v.currentTime, paused: v.paused } : null;
    // Park the outgoing element before the remount: a paused media element stops
    // decoding and buffering but keeps its last frame on screen, so the swap never
    // has two decode pipelines (and two sets of decoded frames) alive at once.
    if (v && !v.paused) {
      swappingRef.current = true;
      v.pause();
    }
    setVideoOnlyPath(preparedVideoOnly);
  }, [preparedVideoOnly, audioReady]);

  // ── Keyboard shortcuts ────────────────────────────────────────────────────────
  function markIn() {
    const t = videoRef.current?.currentTime ?? 0;
    setInPoint(setIn(t, outPoint));
  }
  function markOut() {
    const t = videoRef.current?.currentTime ?? 0;
    setOutPoint(setOut(t, inPoint, meta?.durationSecs ?? t));
  }

  function seekTo(time: number) {
    if (videoRef.current) videoRef.current.currentTime = time;
  }

  // Trim slider handles: clamp against the opposite point, then jump the
  // playhead there so the picture follows the cut in real time while dragging.
  function changeIn(time: number) {
    const next = setIn(time, outPoint);
    setInPoint(next);
    seekTo(next);
  }

  function changeOut(time: number) {
    if (meta === null) return;
    const next = setOut(time, inPoint, meta.durationSecs);
    setOutPoint(next);
    seekTo(next);
  }

  // ── Transport bar ─────────────────────────────────────────────────────────────
  function togglePlay() {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) {
      v.play().catch(err => console.error("Playback failed:", err));
    } else {
      v.pause();
    }
  }

  // Dragging the volume slider up is also how you get out of mute.
  function setPreviewVolume(volume: number) {
    setMasterVolume(volume);
    if (volume > 0 && masterMuted) setMasterMuted(false);
  }

  // ── Fullscreen ────────────────────────────────────────────────────────────────
  // Non-macOS uses DOM fullscreen on the player block. macOS uses the native
  // window fullscreen Space with the existing expanded-player CSS so the video,
  // timeline and transport stay inside Snippit, like Linux.
  useEffect(() => {
    const onChange = () => setIsFullscreen(document.fullscreenElement === playerShellRef.current);
    document.addEventListener("fullscreenchange", onChange);
    return () => document.removeEventListener("fullscreenchange", onChange);
  }, []);

  // Leaving the macOS fullscreen Space via the window controls or system
  // shortcut must collapse the expanded player so inline layout returns.
  useEffect(() => {
    if (!isMacOS) return;
    const unlisten = listen("tauri://resize", () => {
      if (!macWindowFullscreenRef.current) return;
      void isWindowFullscreen()
        .then(full => {
          if (full || !macWindowFullscreenRef.current) return;
          macWindowFullscreenRef.current = false;
          lastFullscreenExitRef.current = performance.now();
          setPlayerExpanded(false);
        })
        .catch(err => console.error("Failed to read window fullscreen state:", err));
    });
    return () => {
      unlisten.then(f => f());
    };
  }, []);

  function collapseExpandedPlayer() {
    setPlayerExpanded(false);
    if (isMacOS) {
      macWindowFullscreenRef.current = false;
      void setWindowFullscreen(false).catch(err =>
        console.error("Could not leave window fullscreen:", err)
      );
    }
  }

  async function toggleFullscreen() {
    const shell = playerShellRef.current;
    if (!shell) return;
    if (playerExpanded) {
      collapseExpandedPlayer();
      return;
    }
    if (isMacOS) {
      // Expand immediately so the player fills the window while macOS switches
      // Spaces; if window fullscreen fails, the expanded player remains as the
      // in-window fallback.
      setPlayerExpanded(true);
      macWindowFullscreenRef.current = true;
      try {
        await setWindowFullscreen(true);
      } catch (err) {
        macWindowFullscreenRef.current = false;
        console.error("Window fullscreen unavailable, expanding in-window instead:", err);
      }
      return;
    }
    try {
      if (document.fullscreenElement) {
        await document.exitFullscreen();
      } else {
        await shell.requestFullscreen();
      }
    } catch (err) {
      // Some WebKitGTK builds refuse DOM fullscreen from the app window. Fall
      // back to expanding the player over the whole window instead of failing.
      console.error("Fullscreen unavailable, expanding in-window instead:", err);
      setPlayerExpanded(true);
    }
  }

  function leaveFullscreen() {
    setPlayerExpanded(false);
    if (isMacOS) {
      macWindowFullscreenRef.current = false;
      void setWindowFullscreen(false).catch(err =>
        console.error("Could not leave window fullscreen:", err)
      );
    }
    if (document.fullscreenElement) {
      document.exitFullscreen().catch(() => {});
    }
  }

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (!path || fileEdit || e.defaultPrevented) return;
      if (e.target instanceof HTMLInputElement && e.target.type === "text") return;
      if (e.key === "Escape") {
        // The WebView consumes Escape to leave fullscreen — don't close the
        // popup on that same keypress.
        if (document.fullscreenElement) return;
        if (playerExpanded) {
          if (isMacOS) lastFullscreenExitRef.current = performance.now();
          collapseExpandedPlayer();
          return;
        }
        if (isMacOS && performance.now() - lastFullscreenExitRef.current < 500) return;
        if (path) closeEditor();
        return;
      }
      if (!meta || e.ctrlKey || e.altKey || e.metaKey || e.target instanceof HTMLSelectElement) return;
      if (e.key === "i" || e.key === "I") markIn();
      if (e.key === "o" || e.key === "O") markOut();
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [inPoint, outPoint, meta, path, playerExpanded, fileEdit]);

  function handleSetupComplete(result: SetupResult) {
    setAppRoot(result.rootPath);
    if (result.warnings.length > 0) {
      setGridNotice(`Setup finished with warnings: ${result.warnings.join("; ")}`);
    }
  }

  // ── Export ────────────────────────────────────────────────────────────────────
  function validateExportSize() {
    if (isCustomSelectionValid(sizeSelection, customMb)) return true;
    setShowCustomSizeError(true);
    customSizeRef.current?.focus();
    return false;
  }

  async function doExport() {
    if (exporting || fileEdit || changedStreams.length) return;
    if (!path || inPoint === null || outPoint === null) {
      setStatus("Set In and Out first.");
      return;
    }
    if (!validateExportSize()) return;
    const targetMb = resolveTargetMb(sizeSelection, customMb);
    const dest = await save({ defaultPath: "clip-trimmed.mp4" });
    if (!dest) return;
    setExportJob("trim");
    setExportStatus(null);
    setProgress({ fraction: 0, phase: targetMb === null ? "Exporting" : "Analyzing" });
    try {
      const out =
        targetMb === null
          ? await exportTrim(path, inPoint, outPoint, dest, trackConfigs, exportMode)
          : await exportCompressed(path, inPoint, outPoint, dest, trackConfigs, targetMb);
      setExportStatus(out.warning ?? `Exported: ${out.path}`);
      if (out.warning) setGridNotice(out.warning);
    } catch (e) {
      setExportStatus(exportFailureMessage(e));
    } finally {
      setExportJob(null);
      setCancellingExport(false);
      setProgress(null);
    }
  }

  async function cancelExportClick() {
    setExportStatus(null);
    setCancellingExport(true);
    try {
      await cancelExport();
    } catch (e) {
      setCancellingExport(false);
      setExportStatus(`Cancel failed: ${String(e)}`);
    }
  }

  // ── Sequence (light timeline) + music ─────────────────────────────────────────
  function addToSequence() {
    if (changedStreams.length) return;
    if (!path || inPoint === null || outPoint === null) {
      setStatus("Set In and Out before adding to the sequence.");
      return;
    }
    setSegments(prev => [
      ...prev,
      {
        id: Date.now(),
        path,
        displayName: basename(path),
        inSecs: inPoint,
        outSecs: outPoint,
        // Snapshot the audio mix as previewed right now — the export must include
        // every enabled track, not just the file's first one.
        tracks: trackConfigs.map(c => ({ ...c })),
      },
    ]);
  }

  async function pickMusic() {
    const selected = await open({
      multiple: false,
      filters: [{ name: "Audio", extensions: ["mp3", "aac", "m4a", "wav", "flac", "ogg", "opus"] }],
    });
    if (typeof selected !== "string") return;
    setMusic({ path: selected, volume: 1.0, loopToLength: true });
  }

  function updateMusic(patch: Partial<MusicOverlay>) {
    setMusic(prev => (prev ? { ...prev, ...patch } : prev));
  }

  async function exportSequenceClick() {
    if (exporting || fileEdit || segments.length === 0) return;
    // The same Size dropdown drives sequences: "Original quality" = CRF encode,
    // a size target = bitrate encode of the whole stitched sequence.
    if (!validateExportSize()) return;
    const targetMb = resolveTargetMb(sizeSelection, customMb);
    const dest = await save({ defaultPath: "sequence.mp4" });
    if (!dest) return;
    setExportJob("sequence");
    setExportStatus(null);
    setProgress({ fraction: 0, phase: targetMb === null ? "Stitching" : "Analyzing" });
    try {
      const out = await exportSequence(toBackendSegments(segments), music, dest, targetMb);
      setExportStatus(out.warning ?? `Exported: ${out.path}`);
      if (out.warning) setGridNotice(out.warning);
    } catch (e) {
      setExportStatus(exportFailureMessage(e));
    } finally {
      setExportJob(null);
      setCancellingExport(false);
      setProgress(null);
    }
  }

  // ── Open clip ─────────────────────────────────────────────────────────────────
  // Everything transient about the open clip lives here so the popup can be
  // opened and closed without leaking preview/audio state into the next clip.
  function resetPreview() {
    previewGeneration.current++;
    setError(null);
    setVideoError(null);
    setProxyPath(null);
    setProxyStatus(null);
    setInPoint(null);
    setOutPoint(null);
    setStatus(null);
    setExportStatus(null);
    setShowCustomSizeError(false);
    setPlaying(false);
    setOpenRow(null);
    headerRename.cancel();

    // Reset audio state for the new clip
    setAudioReady(false);
    setAudioTrackPaths([]);
    setAudioFailures({});
    setRebuildingAudio([]);
    previewRetries.current.clear();
    setVideoRebuild(0);
    setTrackConfigs([]);
    trackConfigsRef.current = [];
    setChangedStreams([]);
    setStrictPreviewMix(false);
    setAudioPreparingMsg(null);
    setVideoOnlyPath(null);
    setPreparedVideoOnly(null);
    videoOnlyFailedRef.current = false;
    swappingRef.current = false;
    restoreAfterSwapRef.current = null;
    teardownAudio();
  }

  // Close the player popup: kill the media pipeline first (the <video> is keyed
  // by path, and React would otherwise let its GStreamer pipeline linger), then
  // drop the clip so the popup unmounts and the grid is all that's left.
  function closeEditor() {
    if (fileEdit) return;
    leaveFullscreen();
    const v = videoRef.current;
    if (v) {
      v.pause();
      v.removeAttribute("src");
      v.load();
    }
    resetPreview();
    setPath(null);
    setMeta(null);
  }

  async function openClip(p: string, indexed?: ClipRow, mix?: MixSnapshot) {
    // The <video> is keyed by path, so React replaces the element — but the old
    // element's GStreamer pipeline (and its HTTP connection) would linger until
    // GC. Kill it now, same reasoning as teardownAudio. Skipped when re-opening
    // the active clip: the key doesn't change, so the element lives on.
    const v = videoRef.current;
    if (v && p !== path) {
      v.pause();
      v.removeAttribute("src");
      v.load();
    }

    resetPreview();
    if (mix) {
      if (v) v.muted = true;
      setStrictPreviewMix(true);
    }
    const generation = previewGeneration.current;
    setPath(p);
    setOpenRow(indexed ?? null);
    setMeta(null);

    try {
      const m = await probeClip(p);
      if (generation !== previewGeneration.current) return;
      setMeta(m);
      // The trim slider starts out covering the whole clip: from the very first
      // frame to the very last one.
      setInPoint(0);
      setOutPoint(m.durationSecs);
      // Persist to the library index; fall back to an in-session row if the
      // write fails so the clip still shows in the sidebar. A just-opened clip
      // is unsorted, so it only appears in views that show new clips.
      addToLibrary(p, m)
        .then(row => {
          if (generation !== previewGeneration.current) return;
          // The popup header reads (and renames) this row's display name.
          setOpenRow(row);
          void loadView(false);
        })
        .catch(err => {
          if (generation !== previewGeneration.current) return;
          console.error("Failed to add clip to library:", err);
          if (indexed) return;
          // In-session stand-in for the row the backend would have returned. Its
          // sort key must match the backend's `COALESCE(captured_at, file_mtime)`
          // so the clip lands where a reload would put it.
          const now = Math.floor(Date.now() / 1000);
          const fallback: ClipRow = {
            id: -Date.now(),
            path: p,
            displayName: basename(p),
            durationSecs: m.durationSecs,
            width: m.width,
            height: m.height,
            container: m.container,
            videoCodec: m.videoCodec,
            audioTrackCount: m.audioTracks.length,
            thumbnailPath: null,
            favorite: false,
            missing: false,
            addedAt: now,
            capturedAt: m.capturedAt,
            effectiveCapturedAt: m.capturedAt ?? m.fileMtime ?? now,
          };
          // Still nameable in the popup, it just won't survive a restart.
          setOpenRow(fallback);
          if (!newClipBelongsInView(currentLibrary.current.view)) return;
          setLibrary(prev =>
            prev.some(e => e.path === p) ? prev : upsertByCapture(prev, fallback),
          );
        });

      const { configs, changed } = reconcileMix(m.audioTracks, mix);
      trackConfigsRef.current = configs;
      setTrackConfigs(configs);
      setChangedStreams(changed);
      if (m.audioTracks.length > 0) {
        setAudioPreparingMsg("Extracting audio tracks…");
        const indices = m.audioTracks.map(t => t.index);
        prepareAudioTracks(p, indices)
          .then(paths => {
            if (generation !== previewGeneration.current) return;
            setAudioTrackPaths(paths);
            setAudioPreparingMsg(null);
          })
          .catch(async () => {
            if (generation !== previewGeneration.current) return;
            // Keep stream positions stable so a failed extraction cannot
            // shift the gain controls onto the neighboring tracks.
            const paths: (PreviewAudioTrack | null)[] = [];
            const failures: Record<number, string> = {};
            for (const [i, index] of indices.entries()) {
              try {
                const [preview] = await prepareAudioTracks(p, [index]);
                if (!preview) throw new Error("Audio preview was not generated.");
                paths.push(preview);
              } catch (error) {
                failures[i] = `Stream ${index}: ${error}`;
                paths.push(null);
              }
              if (generation !== previewGeneration.current) return;
            }
            setAudioFailures(failures);
            setAudioTrackPaths(paths);
            setAudioPreparingMsg(null);
          });
      }
    } catch (e) {
      if (generation !== previewGeneration.current) return;
      setError(String(e));
      setMeta(null);
    }
  }

  async function changeClipFile(range: [number, number] | null) {
    if (!path || !indexedPath || fileEdit || exporting) return;
    const queued = segments.some(segment => segment.path === path);
    const generation = previewGeneration.current;
    const mix = meta ? { tracks: meta.audioTracks, configs: trackConfigsRef.current.map(config => ({ ...config })) } : undefined;
    const prompt = range
      ? "Save this trim to the existing file? Snippit keeps the original beside the clip. All tracks are copied as-is, so the cut can land on nearby keyframes."
      : "Restore the original file and discard the saved trim?";
    try {
      const message = queued ? `${prompt}\n\nThis will remove the clip’s saved selections from the current sequence.` : prompt;
      const confirmed = await confirmFileEdit(message, {
        title: range ? "Save trim to file" : "Restore original",
        okLabel: range ? "Save trim" : "Restore",
      });
      if (!confirmed || generation !== previewGeneration.current) return;

      setFileEdit(range ? "trim" : "restore");
      setError(null);
      setStatus(null);
      const video = videoRef.current;
      if (video) {
        video.pause();
        video.removeAttribute("src");
        video.load();
      }
      const warning = await editClipFile(path, range);
      if (queued) setSegments(prev => prev.filter(segment => segment.path !== path));
      if (generation !== previewGeneration.current) return;
      await openClip(path, openRow ?? undefined, mix);
      if (warning) setError(warning);
      else setStatus(range ? "Trim saved to file." : "Original restored.");
    } catch (e) {
      setError(String(e));
    } finally {
      setFileEdit(null);
    }
  }

  async function recoverOriginalCopy() {
    if (!indexedPath || fileEdit || exporting) return;
    const generation = previewGeneration.current;
    const defaultPath = indexedPath.replace(/(\.[^.\\/]+)$/, " (recovered)$1");
    const destination = await save({ defaultPath });
    if (!destination || generation !== previewGeneration.current) return;
    setFileEdit("restore");
    setError(null);
    try {
      const row = await recoverClipOriginal(indexedPath, destination);
      if (generation === previewGeneration.current) {
        await openClip(row.path, row);
        setStatus(`Recovered a copy at ${row.path}.`);
      }
    } catch (error) {
      if (generation === previewGeneration.current) setError(String(error));
    } finally {
      setFileEdit(null);
    }
  }

  async function pickClip() {
    try {
      const selected = await pickVideoFile();
      if (selected) await openClip(selected);
    } catch (e) {
      setGridNotice(String(e));
    }
  }

  async function confirmDeleteClip(mode: DeleteMode, original: string | null) {
    const entry = deleteTarget;
    if (!entry) return;
    setDeleteTarget(null);
    try {
      if (mode === "file") await deleteClipFile(entry.id, entry.path, original);
      else if (entry.id >= 0) await removeFromLibrary(entry.id);
      setLibrary(prev => prev.filter(x => x.id !== entry.id));
      void loadView(false);
    } catch (err) {
      setGridNotice(String(err));
      loadView();
    }
  }

  // ── Favorites, rename, folders ────────────────────────────────────────────────
  async function toggleFavorite(entry: ClipRow) {
    const favorite = !entry.favorite;
    setLibrary(prev => applyFavorite(prev, entry.id, favorite, activeView));
    setOpenRow(prev => (prev && prev.id === entry.id ? { ...prev, favorite } : prev));
    if (entry.id < 0) return; // in-session-only fallback row, nothing to persist
    try {
      await setClipFavorite(entry.id, favorite);
      void loadView(false);
    } catch (err) {
      console.error("Failed to set favorite:", err);
      loadView(); // reconcile with the source of truth
    }
  }

  // One of only two remote-delete paths (the other is the diff window); the
  // local file is never touched.
  async function deleteFromServer(entry: ClipRow) {
    const rel = clipRelName(appRoot, entry.path);
    if (!rel) return;
    if (!confirm(`Delete "${entry.displayName}" from the server? The local file is untouched.`)) return;
    try {
      await storageDeleteRemote(rel);
      setSyncedRels(prev => {
        const next = new Set(prev);
        next.delete(rel);
        return next;
      });
    } catch (err) {
      setGridNotice(`Couldn't delete from server. ${err}`);
    }
  }

  async function doRename(id: number, name: string) {
    setLibrary(prev => applyRename(prev, id, name));
    setOpenRow(prev => (prev && prev.id === id ? { ...prev, displayName: name } : prev));
    if (id < 0) return;
    try {
      await renameLibraryClip(id, name);
      void loadView(false);
    } catch (err) {
      if (openRow?.id === id) {
        setOpenRow(current => current?.id === id ? { ...current, displayName: openRow.displayName } : current);
        setError(String(err));
      } else {
        setGridNotice(String(err));
      }
      loadView();
    }
  }

  // ── Popup header rename: click the name, edit in place ────────────────────────
  const openName = openRow?.displayName ?? (path ? basename(path) : "");

  function startHeaderRename() {
    headerRename.begin(openRow?.id ?? null, openName);
  }

  function commitHeaderRename() {
    const id = headerRename.key;
    const name = headerRename.finish();
    if (id === null || name === null) return;
    doRename(id, name);
  }

  async function addToFolder(clipId: number, folderId: number) {
    try {
      await addClipToFolder(clipId, folderId);
      void loadView(false);
    } catch (err) {
      console.error("Failed to add clip to folder:", err);
    }
  }

  async function removeFromCurrentFolder(clipId: number) {
    if (activeView.kind !== "folder") return;
    const folderId = activeView.id;
    setLibrary(prev => prev.filter(c => c.id !== clipId));
    try {
      await removeClipFromFolder(clipId, folderId);
      void loadView(false);
    } catch (err) {
      console.error("Failed to remove clip from folder:", err);
      loadView();
    }
  }

  function cancelFolderCreation() {
    setCreatingFolder(false);
    setNewFolderName("");
  }

  // Only ever invoked from the Enter key, so there is no blur/Enter double-fire
  // (a second create attempt would trip the unique-name constraint).
  async function createFolderClick() {
    const name = newFolderName.trim();
    if (!name) {
      cancelFolderCreation();
      return;
    }
    try {
      const folder = await createFolder(name);
      setFolders(prev => [...prev, folder].sort((a, b) => a.name.localeCompare(b.name)));
      setNewFolderName("");
      setCreatingFolder(false);
      setActiveView({ kind: "folder", id: folder.id });
    } catch (err) {
      console.error("Failed to create folder:", err);
      setGridNotice(`Couldn't create folder: ${err}`);
    }
  }

  async function deleteFolderClick(e: React.MouseEvent, folder: Folder) {
    e.stopPropagation();
    try {
      await deleteFolder(folder.id);
      refreshFolders();
      void loadView(false);
      setActiveView(prev =>
        prev.kind === "folder" && prev.id === folder.id ? { kind: "all" } : prev
      );
    } catch (err) {
      console.error("Failed to delete folder:", err);
    }
  }

  const handleFolderMove = useRef<(result: FolderMove) => void>(() => {});
  useLayoutEffect(() => {
    handleFolderMove.current = result => {
      const moved = new Map(result.movedPaths);
      setSegments(prev => remapSegments(prev, moved));
      setMusic(prev => {
        if (!prev) return prev;
        const path = moved.get(prev.path);
        return path === undefined ? prev : { ...prev, path };
      });
      setDeleteTarget(prev => {
        if (!prev) return prev;
        const path = moved.get(prev.path);
        return path === undefined ? prev : { ...prev, path };
      });
      const next = path === null ? undefined : moved.get(path);
      if (next !== undefined) {
        const mix = meta ? { tracks: meta.audioTracks, configs: trackConfigsRef.current } : undefined;
        void openClip(next, openRow ? { ...openRow, path: next } : undefined, mix);
      }
      void loadView(false);
      refreshFolders();
      const summary = result.completed
        ? `Moved the watched folder to ${result.newRoot}.`
        : `${result.cancelled ? "Move cancelled." : "Move stopped."} ${moved.size} files moved.`;
      setGridNotice([summary, result.warning, result.watcherWarning].filter(Boolean).join(" "));
    };
  });

  useEffect(() => {
    let active = true;
    const unlisten = listen<FolderMove>("folder-moved", event => {
      if (active) handleFolderMove.current(event.payload);
    });
    return () => {
      active = false;
      unlisten.then(f => f());
    };
  }, []);

  // ── Render ──────────────────────────────────────────────────────────────────
  if (appRoot === undefined) {
    return null;
  }

  if (appRoot === null) {
    return <FirstRunWizard onComplete={handleSetupComplete} />;
  }

  const exportLabel = exportJob === "sequence" ? "Sequence export" : "Trim export";
  const progressFraction = Math.max(0, Math.min(1, progress?.fraction ?? 0));
  const progressPercent = Math.round(progressFraction * 100);
  const exportStatusClass = exportStatus === "Export cancelled." ? "msg-warn"
    : exportStatus?.startsWith("Exported:") ? "msg-ok" : "msg-error";
  const exportFooter = (
    <footer className="clip-export-footer" aria-label="Export">
      {exportStatus && (
        <div
          className={`clip-export-status ${exportStatusClass}`}
          tabIndex={exportStatusClass === "msg-error" ? 0 : undefined}
          role="status"
          data-testid="export-status"
        >
          {exportStatus}
        </div>
      )}
      <div className="trim-controls" data-testid="trim-controls">
        {exporting ? (
          <div className="clip-export-job">
            <span className="clip-export-job-name">{exportLabel}</span>
            {progress && (
              <div className="export-progress" data-testid="export-progress">
                <div
                  className="export-progress-track"
                  role="progressbar"
                  aria-label={exportLabel}
                  aria-valuenow={progressPercent}
                  aria-valuetext={`${progress.phase}, ${progressPercent}%`}
                >
                  <div
                    className="export-progress-fill"
                    style={{ transform: `scaleX(${progressFraction})` }}
                  />
                </div>
                <span className="export-progress-label">{progress.phase} · {progressPercent}%</span>
              </div>
            )}
          </div>
        ) : (
          <span className="trim-readout">
            {inPoint !== null ? inPoint.toFixed(2) + "s" : "n/a"} → {outPoint !== null ? outPoint.toFixed(2) + "s" : "n/a"}
            {inPoint !== null && outPoint !== null ? ` · ${(outPoint - inPoint).toFixed(2)}s` : ""}
          </span>
        )}
        <button
          ref={exportActionRef}
          className={exporting ? "btn-cancel" : "btn-export"}
          disabled={exporting
            ? cancellingExport
            : fileEdit !== null || changedStreams.length > 0 || inPoint === null || outPoint === null}
          onClick={exporting ? cancelExportClick : doExport}
        >
          {exporting ? (cancellingExport ? "Cancelling…" : "Cancel") : "Export trim"}
        </button>
      </div>
    </footer>
  );

  // The grid is the whole app; a clip opens in a floating editor popup on top of
  // it. Both the "x" in the popup header and a click on the backdrop (the empty
  // space around the card) close it — the header's mousedown is stopped so a
  // drag that starts inside never registers as an outside click.
  return (
    <>
      {settingsOpen && (
        <SettingsModal
          onExportWarning={setGridNotice}
          onClose={() => setSettingsOpen(false)}
          onOpenDiff={() => {
            setSettingsOpen(false);
            setDiffOpen(true);
          }}
        />
      )}
      {diffOpen && (
        <SyncDiffModal
          onClose={() => setDiffOpen(false)}
          onImported={() => loadView()}
          library={library}
          mediaEndpoint={mediaEndpoint}
        />
      )}
      {addDialog && (
        <AddClipsDialog
          initialPaths={addDialog.paths}
          initialNotice={addDialog.notice}
          onClose={() => setAddDialog(null)}
        />
      )}
      <LibraryGrid
        library={library}
        loading={libraryState === "loading"}
        error={libraryError}
        onRetry={() => loadView()}
        folders={folders}
        activeView={activeView}
        onSelectView={setActiveView}
        onDeleteFolder={deleteFolderClick}
        creatingFolder={creatingFolder}
        newFolderName={newFolderName}
        onNewFolderNameChange={setNewFolderName}
        onCreateFolder={createFolderClick}
        onCancelCreateFolder={cancelFolderCreation}
        onStartCreateFolder={() => setCreatingFolder(true)}
        onOpenClip={row => void openClip(row.path, row)}
        onToggleFavorite={toggleFavorite}
        onAddToFolder={addToFolder}
        onRemoveFromCurrentFolder={removeFromCurrentFolder}
        onRenameClip={doRename}
        onDeleteFromServer={deleteFromServer}
        onRequestDelete={setDeleteTarget}
        mediaEndpoint={mediaEndpoint}
        storageProvider={storageProvider}
        syncedRels={syncedRels}
        appRoot={appRoot}
        settingsOpen={settingsOpen}
        onRescan={() => rescanLibrary().catch(err => console.error("Rescan failed:", err))}
        onSettings={() => setSettingsOpen(true)}
        onPickClip={pickClip}
        onAddClips={() => setAddDialog({ paths: [], notice: null })}
      />

      {!path && gridNotice && (
        <div className="grid-notice" role="alert">
          <span>{gridNotice}</span>
          <button className="modal-close" aria-label="Dismiss" onClick={() => setGridNotice(null)}>×</button>
        </div>
      )}
      {path && (
        <div
          className="clip-modal-backdrop"
          onMouseDown={e => {
            if (e.target === e.currentTarget) closeEditor();
          }}
        >
          <div
            ref={editorRef}
            className="clip-modal"
            role="dialog"
            aria-modal="true"
            aria-label={`Editing ${openName}`}
            onMouseDown={e => e.stopPropagation()}
          >
            <div className="clip-modal-header">
              <div className="clip-info">
                {headerRename.editing ? (
                  <span className="clip-name-field" data-draft={headerRename.draft}>
                    <input
                      className="clip-name-input"
                      autoFocus
                      value={headerRename.draft}
                      onChange={e => headerRename.setDraft(e.target.value)}
                      onKeyDown={e => {
                        if (e.key === "Enter") commitHeaderRename();
                        if (e.key === "Escape") headerRename.cancel();
                      }}
                      onBlur={commitHeaderRename}
                    />
                  </span>
                ) : (
                  <button
                    className="clip-name"
                    disabled={!openRow}
                    title="Rename clip"
                    onClick={startHeaderRename}
                  >
                    {openName}
                  </button>
                )}
                {meta && (
                  <span className="clip-details">
                    {meta.durationSecs.toFixed(2)}s · {meta.width}×{meta.height} · {meta.videoCodec} · {meta.audioTracks.length}ch
                  </span>
                )}
              </div>
              <button
                className="modal-close clip-modal-close"
                onClick={closeEditor}
                disabled={fileEdit !== null}
                aria-label="Close player"
              >
                ×
              </button>
            </div>

            <div ref={modalBodyRef} className="clip-modal-body" data-side-by-side={sideBySide}>
              <div className="clip-preview-pane">
                {/* The player block: picture, then the timetable (scrub + trim
                    handles) directly under it, then the transport buttons. This
                    whole block is what the fullscreen button expands. */}
                <div
                  ref={playerShellRef}
                  className={`player-shell${playerExpanded ? " player-shell-expanded" : ""}`}
                >
                  {/* Video: original first, proxy fallback (§4.4), then the video-only
                      remux once the audio engine has taken over; muted in the interim.
                      `preload="metadata"` keeps a parked clip from buffering (and
                      decoding) ahead of the playhead. */}
                  <video
                    ref={videoRef}
                    key={`${previewGeneration.current}:${previewPath(path, proxyPath, videoOnlyPath)}`}
                    src={fileEdit ? undefined : mediaUrl(mediaEndpoint, previewPath(path, proxyPath, videoOnlyPath))}
                    muted={strictPreviewMix || audioReady || masterMuted || masterVolume === 0}
                    preload="metadata"
                    className="video-player"
                    draggable={false}
                    style={
                      {
                        "--video-height": `${videoHeight.size}vh`,
                      } as React.CSSProperties
                    }
                    onClick={togglePlay}
                    onLoadedMetadata={onVideoLoadedMetadata}
                    onTimeUpdate={onVideoTimeUpdate}
                    onPlay={onVideoPlay}
                    onPlaying={onVideoPlay}
                    onWaiting={onVideoWaiting}
                    onPause={onVideoPause}
                    onEnded={onVideoPause}
                    onSeeked={onVideoSeeked}
                    onVolumeChange={onVideoVolumeChange}
                    onError={fileEdit ? undefined : handleVideoError}
                  />

                  <div
                    className="resize-handle-y"
                    role="slider"
                    tabIndex={0}
                    aria-label="Preview height"
                    aria-orientation="vertical"
                    aria-valuemin={MIN_PREVIEW_HEIGHT}
                    aria-valuemax={Math.round(previewMaxVh)}
                    aria-valuenow={videoHeight.size}
                    aria-valuetext={`${Math.round(videoHeight.size)}% of window height`}
                    title="Drag to resize the preview"
                    onKeyDown={videoHeight.onKeyDown}
                    onPointerDown={videoHeight.onPointerDown}
                    onPointerMove={videoHeight.onPointerMove}
                    onPointerUp={videoHeight.onPointerUp}
                    onPointerCancel={videoHeight.onPointerUp}
                  />

                  {meta && (
                    <Timeline
                      duration={meta.durationSecs}
                      videoRef={videoRef}
                      inPoint={inPoint}
                      outPoint={outPoint}
                      onChangeIn={changeIn}
                      onChangeOut={changeOut}
                      onSeek={seekTo}
                    />
                  )}

                  {/* No native controls on the <video>: this bar is the only
                      transport, so nothing overlays the picture on hover. */}
                  <PlayerControls
                    videoRef={videoRef}
                    duration={meta?.durationSecs ?? 0}
                    playing={playing}
                    onTogglePlay={togglePlay}
                    volume={masterVolume}
                    muted={masterMuted}
                    onVolume={setPreviewVolume}
                    onToggleMute={() => setMasterMuted(m => !m)}
                    fullscreen={isFullscreen || playerExpanded}
                    onToggleFullscreen={toggleFullscreen}
                  />
                </div>

                {proxyStatus && (
                  <div className="msg-warn" data-testid="proxy-status">
                    {proxyStatus}
                  </div>
                )}

                {proxyPath && !proxyStatus && (
                  <div className="msg-ok">
                    Playing a 720p preview proxy. Export still uses the full-quality original.
                  </div>
                )}

                {videoError && (
                  <div className="msg-warn">
                    <strong>Video won't play:</strong> {videoError}
                  </div>
                )}
              </div>

              <div className="clip-settings-pane">
                <div className="clip-edit-pane">
                  {error && <div className="msg-error">{error}</div>}

                  {indexedPath && (
                    <div className="trim-controls">
                      {meta && <button
                        className="btn-cancel"
                        disabled={exporting || fileEdit !== null || inPoint === null || outPoint === null
                          || (inPoint === 0 && outPoint === meta.durationSecs)}
                        onClick={() => {
                          if (inPoint !== null && outPoint !== null) void changeClipFile([inPoint, outPoint]);
                        }}
                      >
                        Save trim to file
                      </button>}
                      {originalStatus && (
                        <button className="btn-cancel" disabled={exporting || fileEdit !== null}
                          onClick={() => originalStatus === "restore" && meta ? void changeClipFile(null) : void recoverOriginalCopy()}>
                          {originalStatus === "restore" && meta ? "Restore original" : "Recover original to a new file"}
                        </button>
                      )}
                      {fileEdit && <span role="status">{fileEdit === "trim" ? "Saving trim…" : "Restoring original…"}</span>}
                    </div>
                  )}

                  {changedStreams.length > 0 && (
                    <div className="msg-warn" role="status">
                      Review the mix for changed streams {changedStreams.join(", ")}. Unmatched tracks start muted.
                      <button className="btn-sm" onClick={() => setChangedStreams([])}>Use this mix</button>
                    </div>
                  )}
                  <ExportControls
                    tracks={trackConfigs}
                    size={sizeSelection}
                    onSizeChange={size => {
                      setSizeSelection(size);
                      setShowCustomSizeError(false);
                    }}
                    customMb={customMb}
                    onCustomMbChange={setCustomMb}
                    mode={exportMode}
                    onModeChange={setExportMode}
                    customSizeRef={customSizeRef}
                    invalidCustomSize={showCustomSizeError && !isCustomSelectionValid(sizeSelection, customMb)}
                  />

                  {status && <div className="msg-ok" role="status">{status}</div>}

                  {Object.entries(audioFailures).filter(([i]) => {
                    const config = trackConfigs[Number(i)];
                    return config?.enabled && config.volume > 0;
                  }).map(([i, warning]) => (
                    <div key={i} className="msg-warn" role="status">
                      {warning}. This track is missing from preview and will still be included in export.
                      <button className="btn-sm" onClick={() => updateTrackConfig(Number(i), { enabled: false })}>
                        Mute track
                      </button>
                      <button className="btn-sm"
                        disabled={rebuildingAudio.includes(Number(i)) || previewRetries.current.has(audioPreviewRetryKey(trackConfigs[Number(i)].streamIndex))}
                        onClick={() => void retryPreviewTrack(Number(i))}>Retry preview</button>
                    </div>
                  ))}
                  {meta && (
                    <AudioPanel
                      meta={meta}
                      configs={trackConfigs}
                      preparingMsg={audioPreparingMsg}
                      onChange={updateTrackConfig}
                    />
                  )}

                  <SequencePanel
                    segments={segments}
                    music={music}
                    musicName={music ? basename(music.path) : ""}
                    exporting={exporting}
                    editingFile={fileEdit !== null}
                    canAddClip={!fileEdit && changedStreams.length === 0 && inPoint !== null && outPoint !== null}
                    onAddClip={addToSequence}
                    onPickMusic={pickMusic}
                    onMoveSegment={(index, direction) =>
                      setSegments(prev => moveSegment(prev, index, direction))}
                    onRemoveSegment={id => setSegments(prev => removeSegment(prev, id))}
                    onMusicVolume={volume => updateMusic({ volume })}
                    onMusicLoop={loopToLength => updateMusic({ loopToLength })}
                    onRemoveMusic={() => setMusic(null)}
                    onExportSequence={exportSequenceClick}
                  />
                </div>
                {sideBySide && exportFooter}
              </div>
            </div>
            {!sideBySide && exportFooter}
          </div>
        </div>
      )}

      {deleteTarget && (
        <DeleteClipDialog
          entry={deleteTarget}
          canRemoveOnly={canRemoveIndexOnly(appRoot, deleteTarget.path)}
          onCancel={() => setDeleteTarget(null)}
          onConfirm={confirmDeleteClip}
        />
      )}
    </>
  );
}

export default App;
