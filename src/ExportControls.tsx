import type { Ref } from "react";
import type { ExportMode, TrackConfig } from "./api";
import { fastExportLabel, TARGET_SIZE_PRESETS, type ExportResolution } from "./exportOptions";

interface Props {
  tracks: TrackConfig[];
  /** Size selection: "original", a preset in MB, or "custom". */
  size: string;
  onSizeChange: (size: string) => void;
  customMb: string;
  onCustomMbChange: (mb: string) => void;
  mode: ExportMode;
  onModeChange: (mode: ExportMode) => void;
  resolution: ExportResolution;
  onResolutionChange: (resolution: ExportResolution) => void;
  invalidCustomSize: boolean;
  customSizeRef: Ref<HTMLInputElement>;
}

// The same size selection applies to trim and sequence exports.
export default function ExportControls({
  tracks,
  size,
  onSizeChange,
  customMb,
  onCustomMbChange,
  mode,
  onModeChange,
  resolution,
  onResolutionChange,
  invalidCustomSize,
  customSizeRef,
}: Props) {
  return (
    <div className="export-options">
      <div className="export-size-row">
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
            ref={customSizeRef}
            type="number"
            min={1}
            step={1}
            placeholder="MB"
            aria-label="Custom size in MB"
            aria-invalid={invalidCustomSize}
            aria-describedby={invalidCustomSize ? "export-size-error" : undefined}
            value={customMb}
            onChange={e => onCustomMbChange(e.target.value)}
            className="export-size-custom"
          />
        )}
      </div>
      {size === "original" && (
        <label className="export-size">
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
      {size !== "original" && (
        <label className="export-size">
          <span className="export-size-label">Resolution</span>
          <select
            value={resolution}
            onChange={e => onResolutionChange(e.target.value as ExportResolution)}
            className="export-size-select"
          >
            <option value="original">Original dimensions</option>
            <option value="half">Half width and height</option>
          </select>
        </label>
      )}
      {invalidCustomSize && (
        <div id="export-size-error" className="msg-warn" role="status">
          Enter a valid custom size in MB first.
        </div>
      )}
    </div>
  );
}
