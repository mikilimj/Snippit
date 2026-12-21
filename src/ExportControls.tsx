import type { ExportMode, TrackConfig } from "./api";
import { fastExportLabel, TARGET_SIZE_PRESETS } from "./exportOptions";

interface Props {
  tracks: TrackConfig[];
  inPoint: number | null;
  outPoint: number | null;
  /** Size selection: "original", a preset in MB, or "custom". */
  size: string;
  onSizeChange: (size: string) => void;
  customMb: string;
  onCustomMbChange: (mb: string) => void;
  mode: ExportMode;
  onModeChange: (mode: ExportMode) => void;
  exporting: boolean;
  editingFile: boolean;
  mixNeedsReview?: boolean;
  onExport: () => void;
  onCancel: () => void;
}

/**
 * The trim readout plus the exit-shape controls: size target, format for the
 * lossless path, and the export/cancel pair. The same Size selector drives the
 * sequence export, which is why it is stated once here rather than repeated per
 * destination.
 */
export default function ExportControls({
  tracks,
  inPoint,
  outPoint,
  size,
  onSizeChange,
  customMb,
  onCustomMbChange,
  mode,
  onModeChange,
  exporting,
  editingFile,
  mixNeedsReview,
  onExport,
  onCancel,
}: Props) {
  return (
    <div className="trim-controls" data-testid="trim-controls">
      <span className="trim-readout">
        {inPoint !== null ? inPoint.toFixed(2) + "s" : "n/a"} → {outPoint !== null ? outPoint.toFixed(2) + "s" : "n/a"}
        {inPoint !== null && outPoint !== null
          ? ` · ${(outPoint - inPoint).toFixed(2)}s`
          : ""}
      </span>
      <label className="export-size">
        <span className="export-size-label">Size</span>
        <select
          value={size}
          onChange={e => onSizeChange(e.target.value)}
          className="export-size-select"
        >
          <option value="original">Original quality</option>
          {TARGET_SIZE_PRESETS.map(mb => (
            <option key={mb} value={String(mb)}>{mb} MB{mb === 8 ? " (Discord)" : ""}</option>
          ))}
          <option value="custom">Custom…</option>
        </select>
      </label>
      {size === "custom" && (
        <input
          type="number"
          min={1}
          step={1}
          placeholder="MB"
          aria-label="Custom size in MB"
          value={customMb}
          onChange={e => onCustomMbChange(e.target.value)}
          className="export-size-custom"
        />
      )}
      {size === "original" && (
        <label className="export-size export-format">
          <span className="export-size-label">Format</span>
          <select
            value={mode}
            onChange={e => onModeChange(e.target.value as ExportMode)}
            className="export-size-select"
            title="Fast = instant stream copy at keyframes; Compatible = H.264 re-encode for universal playback"
          >
            <option value="fast">{fastExportLabel(tracks)}</option>
            <option value="compatible">Compatible (H.264)</option>
          </select>
        </label>
      )}
      <button className="btn-export" onClick={onExport} disabled={exporting || editingFile || mixNeedsReview || inPoint === null || outPoint === null}>
        {exporting ? "Exporting…" : "Export trim"}
      </button>
      {exporting && (
        <button className="btn-cancel" onClick={onCancel}>Cancel</button>
      )}
    </div>
  );
}
