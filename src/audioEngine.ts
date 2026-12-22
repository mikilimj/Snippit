//! Chunked preview-audio engine. Plays every audio track of the current clip
//! through ONE shared AudioContext by fetching ffmpeg-decoded PCM chunks from
//! the Rust side and scheduling them as AudioBufferSourceNodes. No <audio>
//! elements are involved: on WebKitGTK each media element keeps its own (muted)
//! system audio sink alive even when captured into Web Audio, so element-based
//! playback made every track show up as a separate stream in the OS mixer.
//! With this engine the app registers exactly one output stream — the context's.

import { audioChunk, type PreviewAudioTrack } from "./api";
import {
  CACHED_CHUNKS_PER_TRACK,
  CHUNK_SECONDS,
  chunkIndexAt,
  canFetchAudioChunk,
  chunkSchedule,
  chunkWindow,
  engineMediaTime,
  needsResync,
} from "./audioChunks";

export class ChunkedAudioEngine {
  private readonly ctx: AudioContext;
  private readonly tracks: (PreviewAudioTrack | null)[];
  private blocked = new Set<number>();
  private retrying = new Set<number>();
  private readonly totalDur: number;
  private readonly gains: GainNode[];
  /** Master gain the transport bar's volume/mute acts on — preview only. */
  private readonly master: GainNode;

  private buffers = new Map<string, AudioBuffer>();
  private inflight = new Map<string, Promise<AudioBuffer | null>>();
  private scheduled = new Map<string, AudioBufferSourceNode>();
  /**
   * Tracks with a non-zero gain. A muted (or disabled) track is never fetched,
   * decoded or cached — on a multi-track recording only the audible ones cost
   * RAM — and its sources are stopped the moment it goes quiet.
   */
  private active: boolean[];

  private anchorMedia = 0;
  private anchorCtx = 0;
  private playing = false;
  private disposed = false;
  /** Bumped whenever scheduled sources are torn down; stale async schedules bail. */
  private epoch = 0;

  constructor(
    ctx: AudioContext,
    tracks: (PreviewAudioTrack | null)[],
    totalDur: number,
    initialGains: number[],
    private readonly onFailure: (track: number, chunk: number, error: unknown) => void,
    private readonly onRecovery: (track: number) => void,
  ) {
    this.ctx = ctx;
    this.tracks = [...tracks];
    tracks.forEach((track, i) => { if (!track) this.blocked.add(i); });
    this.totalDur = totalDur;
    // Every track gain feeds this one node, which feeds the destination: the
    // transport's volume/mute is a single multiply on top of the per-track mix,
    // and the app still registers exactly one output stream with the OS.
    this.master = ctx.createGain();
    this.master.connect(ctx.destination);
    this.gains = tracks.map((_, i) => {
      const g = ctx.createGain();
      g.gain.value = initialGains[i] ?? 1;
      g.connect(this.master);
      return g;
    });
    this.active = initialGains.map(g => g > 0);
  }

  /**
   * Live per-track volume (0 when the track is muted), same as the old sliders.
   * Crossing zero also gates the fetching: a track that comes back gets its
   * current chunk scheduled at the right offset, a track that goes quiet drops
   * its buffers and sources immediately instead of at the next eviction.
   */
  setTrackGain(i: number, value: number) {
    const g = this.gains[i];
    if (g) g.gain.value = value;
    if (i >= this.active.length) return;
    const on = value > 0;
    if (on === this.active[i]) return;
    this.active[i] = on;
    if (on) {
      // Start this track where the playhead is. ensureWindow is idempotent, so
      // the tracks that were already playing are left alone.
      const at = this.currentMediaTime();
      if (this.playing && at !== null) this.ensureWindow(at);
    } else {
      this.releaseTrack(i);
    }
  }

  trackSource(index: number) {
    return this.tracks[index] ?? null;
  }

  retryTrack(index: number, track: PreviewAudioTrack) {
    if (this.disposed || !this.blocked.has(index)) return;
    this.tracks[index] = track;
    this.blocked.delete(index);
    this.retrying.add(index);
    const at = this.currentMediaTime();
    if (at !== null) this.ensureWindow(at);
  }

  /** Master preview volume (0..1). Export ignores it — it mixes the track configs. */
  setMasterGain(value: number) {
    this.master.gain.value = Math.max(0, value);
  }

  /**
   * The media-clock position the engine is currently rendering, or null when
   * not playing. Used to land a <video> source swap exactly where the (still
   * uninterrupted) audio is.
   */
  currentMediaTime(): number | null {
    if (!this.playing || this.disposed) return null;
    return engineMediaTime(this.ctx.currentTime, this.anchorMedia, this.anchorCtx);
  }

  /** (Re)start playback anchored at media time `at`. Also serves as resync. */
  play(at: number) {
    if (this.disposed) return;
    this.stopSources();
    this.playing = true;
    this.anchorMedia = at;
    this.anchorCtx = this.ctx.currentTime;
    void this.ctx.resume().catch(() => {});
    this.ensureWindow(at);
  }

  /**
   * Halt output instantly by stopping every scheduled source. The context is
   * deliberately left running: on WebKitGTK suspend()/resume() tears down and
   * recreates the system sink, so each pause/play cycle would register a brand
   * new OS audio stream. Stopped sources are sample-accurate silence anyway.
   */
  pause() {
    if (this.disposed || !this.playing) return;
    // Read the position off the anchor pair before the engine clock stops being
    // meaningful: it decides which single chunk survives the prune below.
    const at = engineMediaTime(this.ctx.currentTime, this.anchorMedia, this.anchorCtx);
    this.playing = false;
    this.stopSources();
    // A paused clip holds one chunk per audible track (~3.7MB) instead of the
    // lookahead window, so an editor left open on a parked clip doesn't sit on
    // decoded PCM. That one chunk is what makes resuming instant.
    const cur = chunkIndexAt(at);
    for (let track = 0; track < this.tracks.length; track++) {
      if (this.active[track]) this.pruneTrack(track, cur, 1);
    }
  }

  seek(at: number) {
    if (this.playing) this.play(at);
  }

  /**
   * Periodic keep-in-sync check driven by the video's timeupdate. Re-anchors on
   * drift or stall, and tops up the schedule as the playhead approaches a chunk
   * boundary. Deliberately cheap: no allocation-heavy work in the common case.
   */
  tick(videoTime: number, videoPaused: boolean) {
    if (this.disposed) return;
    if (videoPaused) {
      if (this.playing) this.pause();
      return;
    }
    if (!this.playing) {
      this.play(videoTime);
      return;
    }
    const engineTime = engineMediaTime(this.ctx.currentTime, this.anchorMedia, this.anchorCtx);
    if (needsResync(videoTime, engineTime)) {
      this.play(videoTime);
      return;
    }
    this.ensureWindow(videoTime);
  }

  dispose() {
    this.disposed = true;
    this.stopSources();
    this.gains.forEach(g => g.disconnect());
    this.master.disconnect();
    this.buffers.clear();
    this.inflight.clear();
  }

  private stopSources() {
    this.epoch++;
    this.scheduled.forEach(src => {
      src.onended = null;
      try {
        src.stop();
      } catch {
        // never started or already stopped — nothing to do
      }
      src.disconnect();
    });
    this.scheduled.clear();
  }

  private ensureWindow(t: number) {
    for (const idx of chunkWindow(t, this.totalDur)) {
      for (let track = 0; track < this.tracks.length; track++) {
        const source = this.tracks[track];
        if (!source || !canFetchAudioChunk(idx, source.durationSecs, this.blocked.has(track), this.active[track])) continue;
        void this.scheduleChunk(track, idx);
      }
    }
  }

  private async scheduleChunk(track: number, idx: number) {
    const key = `${track}:${idx}`;
    if (!this.active[track]) return;
    if (this.scheduled.has(key)) {
      this.confirmTrackRecovery(track, idx);
      return;
    }
    const epoch = this.epoch;
    const item = this.tracks[track];
    const buf = await this.getBuffer(track, idx);
    // The world may have moved on while the chunk was fetched/decoded — and the
    // track may have been muted meanwhile, which voids the whole fetch.
    if (
      !buf ||
      this.disposed ||
      !this.playing ||
      !this.active[track] ||
      this.blocked.has(track) ||
      this.tracks[track] !== item ||
      epoch !== this.epoch ||
      this.scheduled.has(key)
    ) {
      return;
    }
    const total = Math.min(this.totalDur, idx * CHUNK_SECONDS + buf.duration);
    const spec = chunkSchedule(
      idx,
      this.anchorMedia,
      this.anchorCtx,
      this.ctx.currentTime,
      total
    );
    if (!spec) return;
    const src = this.ctx.createBufferSource();
    src.buffer = buf;
    src.connect(this.gains[track]);
    src.onended = () => {
      if (this.scheduled.get(key) === src) this.scheduled.delete(key);
      src.disconnect();
    };
    src.start(spec.when, spec.offset, spec.duration);
    this.scheduled.set(key, src);
    this.confirmTrackRecovery(track, idx);
  }

  private confirmTrackRecovery(track: number, idx: number) {
    const currentTime = this.currentMediaTime();
    if (currentTime !== null && idx === chunkIndexAt(currentTime) && this.retrying.delete(track)) {
      this.onRecovery(track);
    }
  }

  private getBuffer(track: number, idx: number): Promise<AudioBuffer | null> {
    const key = `${track}:${idx}`;
    const cached = this.buffers.get(key);
    if (cached) return Promise.resolve(cached);
    const pending = this.inflight.get(key);
    if (pending) return pending;
    // Silent track: don't spawn ffmpeg for audio nobody can hear.
    const item = this.tracks[track];
    if (!item || !this.active[track]) return Promise.resolve(null);
    const epoch = this.epoch;
    const canKeepChunk = () =>
      !this.disposed && this.playing && this.active[track] && !this.blocked.has(track)
      && this.tracks[track] === item && this.inflight.get(key) === request;
    const start = idx * CHUNK_SECONDS;
    const request: Promise<AudioBuffer | null> = audioChunk(item.path, start, Math.min(CHUNK_SECONDS, item.durationSecs - start))
      .then(bytes => {
        if (!canKeepChunk()) return null;
        return this.ctx.decodeAudioData(bytes);
      })
      .then(buf => {
        // pause() already pruned the cache. Late decodes from a seek must not
        // repopulate it while the video is parked.
        if (!buf || !canKeepChunk()) return null;
        this.buffers.set(key, buf);
        this.evictFarChunks(track);
        return buf;
      })
      .catch(err => {
        if (canKeepChunk() && this.epoch === epoch) {
          this.blocked.add(track);
          this.retrying.delete(track);
          this.releaseTrack(track);
          this.onFailure(track, idx, err);
        }
        return null;
      })
      .finally(() => {
        if (this.inflight.get(key) === request) this.inflight.delete(key);
      });
    this.inflight.set(key, request);
    return request;
  }

  /** Drop cached chunks far from the playhead so memory stays bounded. */
  private evictFarChunks(track: number) {
    const cur = chunkIndexAt(
      engineMediaTime(this.ctx.currentTime, this.anchorMedia, this.anchorCtx)
    );
    this.pruneTrack(track, cur, CACHED_CHUNKS_PER_TRACK);
  }

  /** Keep the `keep` cached chunks closest to `center` for one track. */
  private pruneTrack(track: number, center: number, keep: number) {
    const prefix = `${track}:`;
    const owned = [...this.buffers.keys()].filter(k => k.startsWith(prefix));
    if (owned.length <= keep) return;
    owned
      .sort(
        (a, b) =>
          Math.abs(Number(b.slice(prefix.length)) - center) -
          Math.abs(Number(a.slice(prefix.length)) - center)
      )
      .slice(0, owned.length - keep)
      .forEach(k => this.buffers.delete(k));
  }

  /** Stop a track's sources and forget its PCM (muted or disabled mid-playback). */
  private releaseTrack(track: number) {
    const prefix = `${track}:`;
    this.scheduled.forEach((src, key) => {
      if (!key.startsWith(prefix)) return;
      src.onended = null;
      try {
        src.stop();
      } catch {
        // never started or already stopped — nothing to do
      }
      src.disconnect();
      this.scheduled.delete(key);
    });
    for (const key of this.buffers.keys()) {
      if (key.startsWith(prefix)) this.buffers.delete(key);
    }
    for (const key of this.inflight.keys()) {
      if (key.startsWith(prefix)) this.inflight.delete(key);
    }
  }
}
