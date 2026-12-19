import { describe, expect, it } from "vitest";
import { mediaUrl } from "./api";

describe("mediaUrl", () => {
  it("waits for the session endpoint before loading media", () => {
    expect(mediaUrl(null, "/a.mp4")).toBeUndefined();
  });

  it("keeps the session token separate from the complete path", () => {
    const path = "/clips/Łódź & friends #1?token=other.mp4";
    const url = new URL(mediaUrl("http://127.0.0.1:1234/file?token=session", path)!);
    expect(url.searchParams.getAll("token")).toEqual(["session"]);
    expect(url.searchParams.get("path")).toBe(path);
  });
});
