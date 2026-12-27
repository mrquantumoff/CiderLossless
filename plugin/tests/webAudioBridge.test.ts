import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeAudio, FakeAudioNode, FakeCider, FakeElementSource, FakeEngine, song } from "./fakeCider";
import { doesTrackHaveAtmos } from "../src/atmosDetector";
import { watchSourceGraph } from "../src/sourceGraph";
import { losslessState } from "../src/state";
import { WebAudioBridge } from "../src/webAudioBridge";

vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn() }));

let bridge: WebAudioBridge;
let cider: FakeCider;
let engine: FakeEngine;

/** The lossless deck loaded with song `id`: its element and graph source. */
function deck(id: string): FakeElementSource {
  const found = cider.context.sources.find((s) => s.mediaElement.src.endsWith(`/stream/${id}`));
  if (!found) throw new Error(`no deck has song ${id}`);
  return found;
}

function setUp(version: "4.0" | "4.1") {
  vi.useFakeTimers({ now: 1_000_000 });
  vi.stubGlobal("Audio", function () {
    return fakeAudio();
  });
  cider = new FakeCider(version);
  engine = new FakeEngine();
  bridge = new WebAudioBridge(engine.client, (item) => !doesTrackHaveAtmos(item), () => {});
}

async function play(...queue: ReturnType<typeof song>[]) {
  cider.playQueue(queue);
  await bridge.activateTrack(queue[0].id, 0);
  await vi.advanceTimersByTimeAsync(100);
}

/** Loads the next song into the second deck, as the bridge's tick does during playback. */
async function preload(id: string) {
  const el = cider.armNext(id);
  bridge.tick();
  await vi.advanceTimersByTimeAsync(100);
  return el;
}

/**
 * Plays both elements for `seconds`. Their clocks jump in coarse steps, out of step with each
 * other, as Chromium's do. Returns how often `el` changed rate.
 */
async function runClocks(ciderEl: HTMLAudioElement, el: HTMLAudioElement, seconds: number, startLag: number): Promise<number> {
  let ciderTime = 10;
  let time = 10 - startLag;
  let changes = 0;
  let rate = el.playbackRate;
  for (let i = 0; i < seconds * 100; i++) {
    ciderTime += 0.01;
    time += 0.01 * el.playbackRate;
    ciderEl.currentTime = Math.floor(ciderTime / 0.02) * 0.02;
    el.currentTime = Math.floor(time / 0.03) * 0.03;
    await vi.advanceTimersByTimeAsync(10);
    if (el.playbackRate !== rate) changes++;
    rate = el.playbackRate;
  }
  expect(Math.abs(ciderTime - time)).toBeLessThan(0.045);
  return changes;
}

afterEach(() => {
  bridge.dispose();
  vi.useRealTimers();
});

describe.each(["4.0", "4.1"] as const)("Cider Audio on Cider %s", (version) => {
  beforeEach(() => setUp(version));

  it("plays the lossless deck through Cider's volume and silences Cider's own source", async () => {
    await play(song("1"));
    expect(deck("1").reaches(cider.player.primaryGainNode)).toBe(true);
    expect(deck("1").mediaElement.paused).toBe(false);
    expect(cider.audio.muted).toBe(true);
    expect(cider.player.primaryMediaElementSource?.reaches(cider.bus) ?? false).toBe(false);
  });

  it("pauses and resumes with Cider", async () => {
    await play(song("1"));
    cider.audio.pause();
    await vi.advanceTimersByTimeAsync(100);
    expect(deck("1").mediaElement.paused).toBe(true);
    await cider.audio.play();
    await vi.advanceTimersByTimeAsync(100);
    expect(deck("1").mediaElement.paused).toBe(false);
  });

  // Chromium drops audio at every rate change while it preserves pitch.
  it("keeps a steady rate while in step with Cider", async () => {
    await play(song("1"));
    expect(await runClocks(cider.audio, deck("1").mediaElement, 10, 0.02)).toBe(0);
  });

  it("catches up with Cider in one correction", async () => {
    await play(song("1"));
    const el = deck("1").mediaElement;
    expect(await runClocks(cider.audio, el, 10, 0.12)).toBe(2);
    expect(el.playbackRate).toBe(1);
  });

  it("catches up in one correction during a crossfade", async () => {
    await play(song("1"), song("2"));
    const nextEl = await preload("2");
    cider.startCrossfade("2");
    await vi.advanceTimersByTimeAsync(100);
    expect(await runClocks(nextEl, deck("2").mediaElement, 8, 0.12)).toBe(2);
  });

  it("crossfades into the next deck and keeps it playing after the promotion", async () => {
    await play(song("1"), song("2"));
    await preload("2");
    expect(deck("2").mediaElement.paused).toBe(true);

    cider.startCrossfade("2");
    await vi.advanceTimersByTimeAsync(100);
    expect(deck("1").mediaElement.paused).toBe(false);
    expect(deck("2").mediaElement.paused).toBe(false);
    expect(deck("2").reaches(cider.player.nextGainNode)).toBe(true);
    expect(cider.player.nextAudio.muted).toBe(true);

    const incoming = deck("2");
    cider.promoteNext();
    expect(bridge.currentTrackId()).toBe("2");
    expect(incoming.mediaElement.paused).toBe(false);
    await bridge.activateTrack("2", 0);
    await vi.advanceTimersByTimeAsync(100);
    expect(bridge.currentTrackId()).toBe("2");
    expect(incoming.mediaElement.paused).toBe(false);
    expect(incoming.reaches(cider.player.primaryGainNode)).toBe(true);
    expect(engine.calls.filter(([n]) => n === "prepare")).toEqual([["prepare", "1"], ["prepare", "2"]]);
  });

  it("stops the next deck when a crossfade is cancelled", async () => {
    await play(song("1"), song("2"));
    await preload("2");
    cider.startCrossfade("2");
    await vi.advanceTimersByTimeAsync(100);
    cider.player.nextAudio.paused = true;
    cider.emit("crossfadeCancelled", {});
    expect(deck("2").mediaElement.paused).toBe(true);
    expect(deck("1").mediaElement.paused).toBe(false);
    expect(losslessState.webAudio.transitionMode).toBeNull();
  });

  it("lets Cider play an Atmos song it crossfades into", async () => {
    await play(song("1"), song("2", ["atmos"]));
    const el = await preload("2");
    cider.startCrossfade("2");
    await vi.advanceTimersByTimeAsync(100);
    expect(el.muted).toBe(false);
    expect(cider.player.nextMediaElementSource?.reaches(cider.bus) ?? true).toBe(true);
    expect(engine.calls.filter(([n]) => n === "prepare")).toEqual([["prepare", "1"]]);
  });

  it("hands the graph back to Cider when it is turned off", async () => {
    await play(song("1"));
    const lossless = deck("1");
    bridge.deactivate();
    expect(lossless.reaches(cider.bus)).toBe(false);
    expect(lossless.mediaElement.paused).toBe(true);
    expect(cider.audio.muted).toBe(false);
    expect(cider.player.primaryMediaElementSource?.reaches(cider.bus) ?? true).toBe(true);
  });
});

it("follows Cider 4.1 when it splices Sing in behind its source", async () => {
  watchSourceGraph();
  setUp("4.1");
  const source = new FakeElementSource(cider.audio);
  source.connect(cider.player.primaryGainNode);
  await play(song("1"));

  const sing = new FakeAudioNode("sing");
  sing.connect(cider.player.primaryGainNode);
  source.disconnect(cider.player.primaryGainNode);
  source.connect(sing);
  const lossless = deck("1");
  expect(lossless.reaches(sing)).toBe(true);
  expect([...lossless.outputs][0].outputs).toEqual(new Set([sing]));
});
