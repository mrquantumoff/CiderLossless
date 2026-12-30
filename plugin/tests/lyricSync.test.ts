import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { nextTick } from "vue";
import { ciderLyrics } from "../src/cider";
import type { EngineClient } from "../src/engineClient";
import { LyricSync, parseTimedLyrics } from "../src/lyricSync";
import { emptyLyricSyncStatus, losslessState } from "../src/state";

vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn(), saveConfig: vi.fn() }));

const TTML = `<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" xml:lang="und"><body><div>
<p begin="7.000" end="10.000" ttm:agent="v1"><span begin="7.000" end="7.500">Hel</span><span begin="7.500" end="8.000">lo</span> <span>****</span> <span begin="9.000" end="10.000">you</span><span ttm:role="x-bg"><span begin="9.500" end="9.900">(hey)</span></span></p>
<p begin="1:05.250" end="1:07.000" ttm:agent="v2"><span begin="1:05.250" end="1:07.000">Bye</span></p>
</div></body></tt>`;

/** Cider's lyrics cache, as far as the plugin relies on it. Like Cider's, it keeps timed lyrics it has settled on. */
function fakeLyricStore() {
  const listeners: ((action: { name: string; args: any[] }) => void)[] = [];
  const entries: Record<string, any> = {};
  const store: any = {
    $id: "lyric-store",
    decisions: {} as Record<string, any>,
    refreshNonce: 0,
    refreshTrackId: null,
    $onAction: (fn: any) => listeners.push(fn),
    getLyrics: (id: string) => entries[id],
    addLyrics(entry: any, how: any) {
      const settled = store.decisions[entry.songId];
      const sameSearch = settled && (how.pick ? settled.provider === how.pref : settled.pref === how.pref);
      if (!sameSearch || (entry.info.timingType !== "None" && settled.timingType === "None")) {
        entries[entry.songId] = entry;
        store.decisions[entry.songId] = { ...entry.info, pref: how.pref };
      }
      listeners.forEach((fn) => fn({ name: "addLyrics", args: [entry, how] }));
    },
    recordMiss: (...args: any[]) => listeners.forEach((fn) => fn({ name: "recordMiss", args })),
  };
  return store;
}

const lyrics = (songId: string, timingType: string) => ({ songId, lyrics: [], info: { provider: "Apple Music", timingType } });
const engine = { syncedLyrics: vi.fn(async (id: string): Promise<string | null> => (id === "1" ? TTML : null)) };
let createStore: (store: any) => void;
let store: any;

beforeEach(() => {
  const stores = new Map<string, any>();
  const plugins: ((ctx: { store: any }) => void)[] = [];
  (globalThis as any).CiderApp = { store: { _s: stores, use: (p: any) => plugins.push(p) } };
  createStore = (s) => {
    stores.set(s.$id, s);
    plugins.forEach((p) => p({ store: s }));
  };
  losslessState.lyricSync = { ...emptyLyricSyncStatus };
  engine.syncedLyrics.mockClear();
  new LyricSync(engine as unknown as EngineClient).start();
  store = fakeLyricStore();
  createStore(store);
});
afterEach(() => delete (globalThis as any).CiderApp);

const settle = () => new Promise((r) => setTimeout(r));

it("reads words, syllables, untimed words, backing vocals and breaks", () => {
  const { lines, language } = parseTimedLyrics(TTML)!;
  expect(language).toBeNull();
  expect(lines.map((l) => [l.text, l.start, l.end])).toEqual([
    ["", 0, 6.99],
    ["Hello **** you", 7, 10],
    ["(hey)", 7, 10],
    ["", 10, 65.24],
    ["Bye", 65.25, 67],
  ]);
  const [hello, censored] = lines[1].words;
  expect(hello.words.map((w) => w.text)).toEqual(["Hel", "lo"]);
  expect([hello.start, hello.end]).toEqual([7, 8]);
  expect([censored.start, censored.end]).toEqual([8, 9]);
  expect(lines[2].isBackground).toBe(true);
  expect(lines[4].isDuet).toBe(true);
  expect(parseTimedLyrics("<tt><p>")).toBeNull();
});

it.each(["None", "Line"])("replaces lyrics with %s timing once Cider settles on them", async (timing) => {
  store.addLyrics(lyrics("1", timing), { pref: "Apple Music", retryable: [] });
  await settle();
  expect(store.decisions["1"]).toMatchObject({ timingType: "Word", contributorName: "Soloveyko", pref: "Apple Music" });
  expect(store.refreshTrackId).toBe("1");
  expect(store.refreshNonce).toBe(1);
  expect(engine.syncedLyrics).toHaveBeenCalledTimes(1);
});

it("fills in lyrics Cider could not find", async () => {
  store.recordMiss("1", "Line", { pref: "auto", retryable: [] });
  await settle();
  expect(store.decisions["1"].timingType).toBe("Word");
});

it("leaves word-by-word lyrics, hand-picked sources and songs it has nothing for alone", async () => {
  engine.syncedLyrics.mockResolvedValueOnce(TTML.replace('"v2"', '"v1"'));
  store.addLyrics(lyrics("1", "Word"), { pref: "auto", retryable: [] });
  await settle();
  store.addLyrics(lyrics("1", "None"), { pref: "auto", pick: true, retryable: [] });
  store.addLyrics(lyrics("2", "None"), { pref: "auto", retryable: [] });
  await settle();
  expect(store.refreshNonce).toBe(0);
  expect(store.decisions["2"].provider).toBe("Apple Music");
});

it("replaces word-by-word lyrics only when its own add who performs each line", async () => {
  store.addLyrics(lyrics("1", "Word"), { pref: "auto", retryable: [] });
  await settle();
  expect(store.decisions["1"].contributorName).toBe("Soloveyko");
  expect(store.refreshNonce).toBe(1);

  delete store.decisions["1"];
  const duet = { ...lyrics("1", "Word"), lyrics: [{ text: "Hey", start: 1, isDuet: true }] };
  store.addLyrics(duet, { pref: "auto", retryable: [] });
  await settle();
  expect(store.decisions["1"].provider).toBe("Apple Music");
});

it("shows a song's lyrics when Soloveyko finishes it", async () => {
  engine.syncedLyrics.mockResolvedValueOnce(null);
  store.addLyrics(lyrics("1", "None"), { pref: "auto", retryable: [] });
  await settle();
  expect(store.refreshNonce).toBe(0);
  losslessState.lyricSync = { ...emptyLyricSyncStatus, synced: 1, last_synced: "1" };
  await nextTick();
  await settle();
  expect(store.decisions["1"].timingType).toBe("Word");
});

it("reads line times from Cider as LRC, unless that would jumble the lines", () => {
  const read = (timingType: string, starts: (number | undefined)[]) => {
    const lines = starts.map((start, i) => ({ text: `line ${i + 1}`, start }));
    store.addLyrics({ ...lyrics("2", timingType), lyrics: lines }, { pref: "auto", pick: true });
    return ciderLyrics("2")!;
  };
  expect(read("Line", [1.5, 65.999])).toMatchObject({ text: "line 1\nline 2", lrc: "[00:01.50]line 1\n[01:06.00]line 2" });
  expect(read("Line", [9, 3]).lrc).toBeNull();
  expect(read("Line", [1, undefined]).lrc).toBeNull();
  expect(read("None", [0, 0]).lrc).toBeNull();
});
