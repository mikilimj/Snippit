import type { PreviewAudioTrack, TrackConfig } from "./api";

interface Playback {
  time: number;
  paused: boolean;
}

type CapturePlayback = () => Playback | null;

interface PreviewSnapshot {
  generation: number;
  revision: number;
  original: string | null;
  proxy: string | null;
  remux: string | null;
  audioReady: boolean;
}

export interface PreviewRequest {
  kind: "proxy" | "remux";
  path: string;
  generation: number;
  rebuild: boolean;
}

type PreviewError = { kind: "build"; request: PreviewRequest } | { kind: "ignore" | "report" };

export class PreviewSession {
  private snapshot: PreviewSnapshot = {
    generation: 0, revision: 0, original: null, proxy: null, remux: null, audioReady: false,
  };
  private listeners = new Set<() => void>();
  private retries = new Set<string>();
  private proxyRequest: PreviewRequest | null = null;
  private remuxRequest: PreviewRequest | null = null;
  private remuxStarted = false;
  private preparedRemux: string | null = null;
  private restore: Playback | null = null;

  constructor(initialGeneration = 0) {
    this.snapshot.generation = initialGeneration;
  }

  getSnapshot = () => this.snapshot;

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };

  private update(patch: Partial<PreviewSnapshot>) {
    this.snapshot = { ...this.snapshot, ...patch };
    for (const listener of this.listeners) listener();
  }

  reset(original: string | null) {
    this.retries.clear();
    this.proxyRequest = null;
    this.remuxRequest = null;
    this.remuxStarted = false;
    this.preparedRemux = null;
    this.restore = null;
    this.update({
      generation: this.snapshot.generation + 1,
      revision: this.snapshot.revision + 1,
      original, proxy: null, remux: null, audioReady: false,
    });
    return this.snapshot.generation;
  }

  isCurrent(generation: number) {
    return this.snapshot.generation === generation;
  }

  isCurrentSource(revision: number) {
    return this.snapshot.revision === revision;
  }

  tried(key: string) {
    return this.retries.has(key);
  }

  claimRetry(key: string) {
    if (this.tried(key)) return false;
    this.retries.add(key);
    return true;
  }

  startRemux(): PreviewRequest | null {
    const path = this.snapshot.proxy ?? this.snapshot.original;
    if (!path || this.proxyRequest || this.remuxStarted) return null;
    this.remuxStarted = true;
    return this.remuxRequest = { kind: "remux", path, generation: this.snapshot.generation, rebuild: false };
  }

  playbackError(revision: number, capture: CapturePlayback): PreviewError {
    if (!this.isCurrentSource(revision) || this.proxyRequest) return { kind: "ignore" };
    const { original, proxy, remux, generation } = this.snapshot;
    if (!original) return { kind: "ignore" };

    if (remux) {
      this.preparedRemux = null;
      this.swap({ remux: null }, capture);
      if (!this.claimRetry(`remux:${proxy ?? original}`)) return { kind: "ignore" };
      const request: PreviewRequest = { kind: "remux", path: proxy ?? original, generation, rebuild: true };
      this.remuxRequest = request;
      return { kind: "build", request };
    }

    if (!this.claimRetry(proxy ? "proxy:rebuild" : "proxy:original")) return { kind: "report" };
    this.remuxRequest = null;
    this.preparedRemux = null;
    const request: PreviewRequest = { kind: "proxy", path: original, generation, rebuild: proxy !== null };
    this.proxyRequest = request;
    return { kind: "build", request };
  }

  isPending(request: PreviewRequest) {
    return request === this.proxyRequest || request === this.remuxRequest;
  }

  complete(request: PreviewRequest, path: string, capture: CapturePlayback) {
    if (request === this.proxyRequest) {
      this.proxyRequest = null;
      this.remuxStarted = false;
      this.swap({ proxy: path, remux: null }, capture);
      return true;
    }
    if (request !== this.remuxRequest) return false;
    this.remuxRequest = null;
    this.preparedRemux = path;
    if (this.snapshot.audioReady) this.swap({ remux: path }, capture);
    return true;
  }

  buildFailed(request: PreviewRequest) {
    if (request === this.proxyRequest) {
      this.proxyRequest = null;
    } else if (request === this.remuxRequest) {
      this.remuxRequest = null;
    } else {
      return false;
    }
    return true;
  }

  audioStarted(
    generation: number,
    capture: CapturePlayback,
    sources: readonly (PreviewAudioTrack | null)[],
  ) {
    if (!this.isCurrent(generation) || this.snapshot.audioReady || !hasPreviewAudio(sources)) return;
    if (this.preparedRemux) {
      this.swap({ audioReady: true, remux: this.preparedRemux }, capture);
    } else {
      this.update({ audioReady: true });
    }
  }

  private swap(patch: Partial<PreviewSnapshot>, capture: CapturePlayback) {
    const position = capture();
    this.restore ??= position;
    this.update({ ...patch, revision: this.snapshot.revision + 1 });
  }

  restorePlayback(revision: number, engineTime?: number | null): Playback | null {
    if (!this.isCurrentSource(revision)) return null;
    const position = this.restore;
    this.restore = null;
    if (!position || position.paused) return position;
    return { ...position, time: engineTime ?? position.time };
  }
}

export function hasPreviewAudio(sources: readonly (PreviewAudioTrack | null)[]) {
  return sources.some(source => source !== null);
}

export function nativePreviewAudio(
  tracks: readonly TrackConfig[], masterVolume: number, masterMuted: boolean,
  strictMix: boolean, audioReady: boolean,
) {
  const gain = tracks.length === 1
    ? (tracks[0].enabled ? tracks[0].volume : 0)
    : Number(tracks.every(track => track.enabled && track.volume === 1));
  const volume = masterVolume * gain;
  return {
    volume: Math.min(1, volume),
    muted: masterMuted || strictMix || audioReady || volume === 0 || volume > 1,
  };
}
