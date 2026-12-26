import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeCider, FakeEngine, settings, song } from "./fakeCider";
import { PlaybackBridge } from "../src/playbackBridge";
import { losslessState } from "../src/state";

vi.mock("@ciderapp/pluginkit", () => ({ useCiderAudio: () => null, v3: vi.fn() }));

let bridge: PlaybackBridge;
/** Each test starts later, because `cider.ts` remembers the last user seek. */
let clock = 0;

/** Lets `ms` pass while Cider's clock (at its real rate) and the engine's run. */
async function pass(cider: FakeCider, ms: number) {
  for (let t = 0; t < ms; t += 50) {
    if (!cider.audio.paused) cider.audio.currentTime += 0.05 * cider.audio.realRate;
    await vi.advanceTimersByTimeAsync(50);
  }
}

describe.each(["4.0", "4.1"] as const)("direct playback on Cider %s", (version) => {
  let cider: FakeCider;
  let engine: FakeEngine;

  beforeEach(() => {
    clock += 1_000_000;
    vi.useFakeTimers({ now: clock });
    cider = new FakeCider(version);
    engine = new FakeEngine();
    bridge = new PlaybackBridge(engine.client, () => settings(), () => {});
  });

  afterEach(() => {
    bridge.stop();
    vi.useRealTimers();
  });

  async function start(...ids: string[]) {
    cider.playQueue(ids.map((id) => song(id)));
    bridge.start();
    await pass(cider, 500);
  }

  it("plays the song in the engine and silences Cider", async () => {
    await start("1");
    expect(engine.last("play")).toEqual(["1", 0]);
    expect(cider.audio.muted).toBe(true);
    cider.audio.muted = false; // Cider's own fade-in does this
    expect(cider.audio.muted).toBe(true);
  });

  it("resumes mid-song where Cider is", async () => {
    cider.audio.currentTime = 90;
    await start("1");
    expect(engine.last("play")).toEqual(["1", 90_000]);
  });

  it("starts a new song at 0 while Cider still shows the old position", async () => {
    await start("1", "2");
    cider.audio.currentTime = 190;
    cider.playQueue([song("1"), song("2")], 1);
    await pass(cider, 500);
    expect(engine.last("play")).toEqual(["2", 0]);
    expect(cider.audio.currentTime).toBeGreaterThan(189); // and isn't dragged by the stale clock
  });

  it("gives the song back to Cider when the engine fails", async () => {
    vi.spyOn(console, "warn").mockImplementationOnce(() => {});
    engine.playError = new Error("no key");
    await start("1");
    expect(cider.audio.muted).toBe(false);
    expect(losslessState.routing.route).toBe("cider");
    expect(losslessState.lastBridgeError).toBe("no key");
  });

  it("restarts an ended engine when Cider plays the song again", async () => {
    await start("1");
    cider.audio.currentTime = 199;
    engine.report("1", "ended", 200_000);
    await pass(cider, 500);
    expect(engine.count("play")).toBe(1); // still finishing the song
    cider.audio.currentTime = 0;
    await pass(cider, 500);
    expect(engine.count("play")).toBe(2);
    expect(engine.last("play")).toEqual(["1", 0]);
  });

  it("queues the next song once, after the current one has settled", async () => {
    await start("1", "2");
    expect(engine.count("next")).toBe(0);
    await pass(cider, 4000);
    expect(engine.calls.filter(([n]) => n === "next")).toEqual([["next", "2"]]);
  });

  it("doesn't queue a song that would leave the engine", async () => {
    cider.config["audio.atmos.enabled"] = true;
    cider.playQueue([song("1"), song("2", ["lossless", "atmos"])]);
    bridge.start();
    await pass(cider, 4000);
    expect(engine.last("next")).toBeUndefined();
  });

  it("leaves Repeat One to Cider", async () => {
    cider.store.repeatMode = "one";
    await start("1", "2");
    await pass(cider, 4000);
    expect(engine.last("next")).toBeUndefined();
  });

  it("plays through a song change the engine already made", async () => {
    await start("1", "2");
    engine.continued = true;
    cider.playQueue([song("1"), song("2")], 1);
    cider.store.isPlaying = false; // Cider is still loading the song
    await pass(cider, 500);
    expect(engine.last("play")).toEqual(["2", 0]);
    expect(engine.count("pause")).toBe(0);
  });

  it("follows the user's pause but not the pause at the end of a song", async () => {
    await start("1");
    cider.audio.pause();
    expect(engine.count("pause")).toBe(1);
    await cider.audio.play();
    expect(engine.count("resume")).toBe(1);
    cider.audio.ended = true;
    cider.audio.pause();
    expect(engine.count("pause")).toBe(1);
  });

  it("follows the user's seeks but not Cider's own clock jumps", async () => {
    await start("1");
    cider.audio.dispatchEvent(new Event("seeked"));
    expect(engine.count("seek")).toBe(0);
    cider.store.seekTo(60);
    expect(engine.last("seek")).toEqual([60_000]);
  });

  it("nudges Cider onto the engine's clock without showing a speed change", async () => {
    await start("1");
    cider.audio.currentTime = 10.1;
    engine.report("1", "playing", 10_000);
    await pass(cider, 300);
    expect(cider.audio.realRate).toBeLessThan(1);
    expect(cider.audio.playbackRate).toBe(1);
    await pass(cider, 5000);
    const engineMs = losslessState.playback!.position_ms + Date.now() - losslessState.playback!.sampled_at_ms;
    expect(Math.abs(cider.audio.currentTime * 1000 - engineMs)).toBeLessThan(60);
  });

  it("sends exactly full volume when Sound Check is off", async () => {
    cider.player.primaryGainNode.gain.value = 0.99995;
    await start("1");
    expect(engine.last("volume")).toEqual([1]);
    cider.store.volume = 0.5;
    await pass(cider, 300);
    expect(engine.last("volume")).toEqual([0.5]);
  });

  it("leaves Atmos songs to Cider when its Atmos is on", async () => {
    cider.config["audio.atmos.enabled"] = true;
    cider.playQueue([song("1", ["lossless", "atmos"])]);
    bridge.start();
    await pass(cider, 500);
    expect(engine.count("play")).toBe(0);
    expect(cider.audio.muted).toBe(false);
  });
});
