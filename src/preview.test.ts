import { expect, it } from "vitest";
import { nativePreviewAudio, PreviewSession } from "./preview";

const parked = () => ({ time: 4, paused: true });
const playing = () => ({ time: 6, paused: false });
const extracted = [{ path: "audio.m4a", durationSecs: 2 }];

it("discards a proxy completion after a different clip opens", () => {
  const preview = new PreviewSession();
  preview.reset("A");
  const failure = preview.playbackError(preview.getSnapshot().revision, parked);
  expect(failure.kind).toBe("build");
  if (failure.kind !== "build") throw new Error("Expected a proxy request");
  preview.reset("B");
  expect(preview.complete(failure.request, "proxy-A", parked)).toBe(false);
  expect(preview.getSnapshot()).toMatchObject({ original: "B", proxy: null });
});

it("waits for Web Audio ownership and restores a paused playhead", () => {
  const preview = new PreviewSession();
  const generation = preview.reset("A");
  const remux = preview.startRemux()!;
  preview.complete(remux, "A-video", parked);
  expect(preview.getSnapshot()).toMatchObject({ remux: null, audioReady: false });
  preview.audioStarted(generation, parked, extracted);
  const { revision, remux: source } = preview.getSnapshot();
  expect(source).toBe("A-video");
  expect(preview.restorePlayback(revision, 9)).toEqual({ time: 4, paused: true });
  expect(preview.restorePlayback(revision)).toBeNull();
});

it("preserves a playing position across remux fallback and fences late resume errors", () => {
  const preview = new PreviewSession();
  const generation = preview.reset("A");
  preview.audioStarted(generation, playing, extracted);
  preview.complete(preview.startRemux()!, "A-video", playing);
  const oldRevision = preview.getSnapshot().revision;
  const failure = preview.playbackError(oldRevision, () => ({ time: 0, paused: true }));
  expect(failure).toMatchObject({ kind: "build", request: { kind: "remux", rebuild: true } });
  const restored = preview.getSnapshot();
  expect(restored.remux).toBeNull();
  expect(preview.isCurrentSource(oldRevision)).toBe(false);
  expect(preview.restorePlayback(oldRevision, 8)).toBeNull();
  expect(preview.restorePlayback(restored.revision, 8)).toEqual({ time: 8, paused: false });
});

it("supersedes a prepared native remux when a proxy is necessary", () => {
  const preview = new PreviewSession();
  preview.reset("A");
  const staleRemux = preview.startRemux()!;
  const failure = preview.playbackError(preview.getSnapshot().revision, parked);
  if (failure.kind !== "build") throw new Error("Expected a proxy request");
  expect(preview.complete(staleRemux, "native-remux", parked)).toBe(false);
  preview.complete(failure.request, "proxy-A", parked);
  expect(preview.startRemux()).toMatchObject({ path: "proxy-A" });
});

it("deduplicates proxy work and limits rebuilding a generated preview", () => {
  const preview = new PreviewSession();
  preview.reset("A");
  const revision = () => preview.getSnapshot().revision;
  const failure = preview.playbackError(revision(), parked);
  if (failure.kind !== "build") throw new Error("Expected a proxy request");
  expect(preview.playbackError(revision(), parked)).toEqual({ kind: "ignore" });
  preview.complete(failure.request, "proxy-A", parked);
  const rebuild = preview.playbackError(revision(), parked);
  if (rebuild.kind !== "build") throw new Error("Expected a rebuild request");
  expect(rebuild.request.rebuild).toBe(true);
  preview.complete(rebuild.request, "proxy-A-replacement", parked);
  expect(preview.playbackError(revision(), parked)).toEqual({ kind: "report" });
  expect(preview.claimRetry("audio-1")).toBe(true);
  expect(preview.claimRetry("audio-1")).toBe(false);
  preview.reset("B");
  expect(preview.claimRetry("audio-1")).toBe(true);
});

it("applies mute and attenuation immediately during native audio fallback", () => {
  const track = { streamIndex: 1, enabled: true, volume: 0.5 };
  expect(nativePreviewAudio([track], 0.8, false, false, false)).toEqual({ volume: 0.4, muted: false });
  expect(nativePreviewAudio([{ ...track, enabled: false }], 1, false, false, false).muted).toBe(true);
  expect(nativePreviewAudio([track], 1, false, false, true).muted).toBe(true);
  expect(nativePreviewAudio([track], 1, false, true, false).muted).toBe(true);
  expect(nativePreviewAudio([{ ...track, volume: 1.5 }], 1, false, false, false).muted).toBe(true);
  expect(nativePreviewAudio([{ ...track, enabled: true }], 0.8, false, false, false).muted).toBe(false);
  expect(nativePreviewAudio([track, { ...track, streamIndex: 2, volume: 1 }], 1, false, false, false).muted).toBe(true);
});

it("keeps the original source and native audio when every extraction fails", () => {
  const preview = new PreviewSession();
  const generation = preview.reset("A");
  preview.complete(preview.startRemux()!, "video-only", parked);
  preview.audioStarted(generation, parked, [null]);
  expect(preview.getSnapshot()).toMatchObject({ remux: null, audioReady: false });
  preview.audioStarted(generation, parked, extracted);
  expect(preview.getSnapshot()).toMatchObject({ remux: "video-only", audioReady: true });
});
