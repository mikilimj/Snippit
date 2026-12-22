import { expect, it } from "vitest";
import { reconcileMix } from "./mixer";

it("keeps gains and mutes on matching streams and disables unfamiliar ones", () => {
  const mic = { index: 1, codec: "aac", channels: 1, language: "eng" };
  const game = { index: 2, codec: "aac", channels: 2, language: null };
  const tracks = [mic, game];
  const configs = [{ streamIndex: 1, enabled: false, volume: 0.75 }, { streamIndex: 2, enabled: true, volume: 1.3 }];
  expect(reconcileMix([game, mic], { tracks, configs })).toEqual({
    configs: [configs[1], configs[0]], changed: [],
  });
  const result = reconcileMix([game, { ...mic, channels: 2 }, { ...mic, index: 4 }], { tracks, configs });
  expect(result.configs.map(c => c.enabled)).toEqual([true, false, false]);
  expect(result.changed).toEqual([1, 4]);
  expect(reconcileMix([], { tracks, configs }).changed).toEqual([1, 2]);
  expect(reconcileMix(tracks).configs.every(c => c.enabled)).toBe(true);
});
