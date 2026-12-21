import type { AudioTrack, TrackConfig } from "./api";

export interface MixSnapshot {
  tracks: AudioTrack[];
  configs: TrackConfig[];
}

export function reconcileMix(tracks: AudioTrack[], previous?: MixSnapshot) {
  const matched = new Set<number>();
  const changed: number[] = [];
  const configs = tracks.map(track => {
    const defaults = { streamIndex: track.index, enabled: !previous, volume: 1 };
    if (!previous) return defaults;
    const matches = previous.tracks.filter(old => old.index === track.index
      && old.codec === track.codec && old.channels === track.channels && old.language === track.language);
    const saved = previous.configs.filter(config => config.streamIndex === track.index);
    if (matches.length === 1 && saved.length === 1 && tracks.filter(t => t.index === track.index).length === 1) {
      matched.add(track.index);
      return { ...saved[0] };
    }
    changed.push(track.index);
    return defaults;
  });
  for (const old of previous?.tracks ?? []) {
    if (!matched.has(old.index)) changed.push(old.index);
  }
  return { configs, changed: [...new Set(changed)].sort((a, b) => a - b) };
}
