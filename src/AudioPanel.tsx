import type { ClipMeta, TrackConfig } from "./api";

interface Props {
  meta: ClipMeta;
  configs: TrackConfig[];
  /** Extraction progress, shown beside the panel title while it runs. */
  preparingMsg: string | null;
  /** Applies a mute/volume change to the live engine as it is made. */
  onChange: (index: number, patch: Partial<TrackConfig>) => void;
}

/**
 * The audio mixer: one row per stream in the source, each with a mute checkbox
 * and a 0–200% level. This panel is the reason the app exists, so it keeps
 * permanent visibility in the popup rather than being disclosed on demand.
 * Renders nothing for a clip with no audio tracks.
 */
export default function AudioPanel({ meta, configs, preparingMsg, onChange }: Props) {
  if (meta.audioTracks.length === 0) return null;

  return (
    <div className="audio-panel">
      <div className="audio-panel-header">
        <span className="audio-panel-title">Audio Tracks</span>
        {preparingMsg && <span className="audio-preparing">{preparingMsg}</span>}
      </div>
      {configs.map((cfg, i) => {
        const track = meta.audioTracks[i];
        if (!track) return null;
        const label = track.language
          ? `Track ${i + 1} (${track.language})`
          : `Track ${i + 1}`;
        return (
          <div key={cfg.streamIndex} className={`audio-track-row${cfg.enabled ? "" : " muted"}`}>
            <label className="audio-track-label">
              <input
                type="checkbox"
                checked={cfg.enabled}
                onChange={e => onChange(i, { enabled: e.target.checked })}
              />
              <span className="audio-track-name">{label}</span>
              <span className="audio-track-meta">{track.codec} · {track.channels}ch</span>
            </label>
            <div className="audio-track-volume">
              <input
                type="range"
                aria-label={`${label} volume`}
                min={0}
                max={200}
                step={1}
                value={Math.round(cfg.volume * 100)}
                disabled={!cfg.enabled}
                onChange={e => onChange(i, { volume: parseInt(e.target.value) / 100 })}
                className="audio-volume-slider"
              />
              <span className="audio-volume-pct">
                {cfg.enabled ? `${Math.round(cfg.volume * 100)}%` : "n/a"}
              </span>
            </div>
          </div>
        );
      })}
    </div>
  );
}
