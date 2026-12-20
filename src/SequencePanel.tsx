import type { MusicOverlay } from "./api";
import { sequenceDuration, type SequenceSegment } from "./sequence";

interface Props {
  segments: SequenceSegment[];
  music: MusicOverlay | null;
  /** Display name of the chosen music file (the overlay stores a path). */
  musicName: string;
  exporting: boolean;
  editingFile: boolean;
  canAddClip: boolean;
  onAddClip: () => void;
  onPickMusic: () => void;
  onMoveSegment: (index: number, direction: -1 | 1) => void;
  onRemoveSegment: (id: number) => void;
  onMusicVolume: (volume: number) => void;
  onMusicLoop: (loop: boolean) => void;
  onRemoveMusic: () => void;
  onExportSequence: () => void;
}

/**
 * The light timeline (§4.3): append the current In→Out selection, reorder or
 * drop segments, and optionally overlay one music track. Straight cuts played in
 * order — no transitions, no second video track.
 */
export default function SequencePanel({
  segments,
  music,
  musicName,
  exporting,
  editingFile,
  canAddClip,
  onAddClip,
  onPickMusic,
  onMoveSegment,
  onRemoveSegment,
  onMusicVolume,
  onMusicLoop,
  onRemoveMusic,
  onExportSequence,
}: Props) {
  return (
    <div className="sequence-panel">
      <div className="sequence-header">
        <span className="sequence-title">Sequence</span>
        <div className="sequence-actions">
          <button
            className="btn-sm"
            onClick={onAddClip}
            disabled={!canAddClip}
            title="Append the current In→Out selection to the sequence"
          >
            + Add clip
          </button>
          <button className="btn-sm" onClick={onPickMusic} title="Overlay a music track">
            ♪ {music ? "Change music" : "Add music"}
          </button>
        </div>
      </div>

      {segments.length === 0 ? (
        <p className="sequence-empty">
          Trim a clip, then “Add clip” to build a sequence. Straight cuts, played in order.
        </p>
      ) : (
        <>
          <ol className="sequence-list">
            {segments.map((seg, i) => (
              <li key={seg.id} className="sequence-item">
                <span className="sequence-index">{i + 1}</span>
                <span className="sequence-name" title={seg.path}>{seg.displayName}</span>
                <span className="sequence-span">
                  {seg.inSecs.toFixed(1)}–{seg.outSecs.toFixed(1)}s
                </span>
                <div className="sequence-item-actions">
                  <button
                    className="seq-move"
                    disabled={i === 0}
                    onClick={() => onMoveSegment(i, -1)}
                    title="Move up"
                    aria-label="Move up"
                  >
                    ▲
                  </button>
                  <button
                    className="seq-move"
                    disabled={i === segments.length - 1}
                    onClick={() => onMoveSegment(i, 1)}
                    title="Move down"
                    aria-label="Move down"
                  >
                    ▼
                  </button>
                  <button
                    className="library-remove"
                    onClick={() => onRemoveSegment(seg.id)}
                    title="Remove from sequence"
                    aria-label="Remove from sequence"
                  >
                    ×
                  </button>
                </div>
              </li>
            ))}
          </ol>
          <div className="sequence-total">
            Total: {sequenceDuration(segments).toFixed(1)}s
          </div>
        </>
      )}

      {music && (
        <div className="music-row">
          <span className="music-name" title={music.path}>♪ {musicName}</span>
          <div className="audio-track-volume">
            <input
              type="range"
              aria-label="Music volume"
              min={0}
              max={200}
              value={Math.round(music.volume * 100)}
              onChange={e => onMusicVolume(parseInt(e.target.value) / 100)}
              className="audio-volume-slider"
            />
            <span className="audio-volume-pct">{Math.round(music.volume * 100)}%</span>
          </div>
          <label className="music-loop">
            <input
              type="checkbox"
              checked={music.loopToLength}
              onChange={e => onMusicLoop(e.target.checked)}
            />
            Loop
          </label>
          <button
            className="library-remove"
            onClick={onRemoveMusic}
            title="Remove music"
            aria-label="Remove music"
          >
            ×
          </button>
        </div>
      )}

      {segments.length > 0 && (
        <button
          className="btn-export"
          onClick={onExportSequence}
          disabled={exporting || editingFile}
          title="Uses the Size selector above: Original quality, or compress the whole sequence to the chosen size"
        >
          {exporting ? "Exporting…" : `Export sequence (${segments.length})`}
        </button>
      )}
    </div>
  );
}
