import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { EngineClient } from "../src/engineClient";
import { EngineError } from "../src/engineClient";
import { losslessState, type EngineSettings } from "../src/state";

vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn(), saveConfig: vi.fn() }));
const engine = {
  chooseFolder: vi.fn(async () => ({ cancelled: false, path: "/music/car" as string | null, settings: null })),
  downloadAlbum: vi.fn(async () => {}),
  enqueueDownloads: vi.fn(async () => {}),
};
vi.mock("../src/runtime", () => ({ getPluginRuntime: () => ({ engine: engine as unknown as EngineClient }) }));

let report: (url: string, startTime: number) => void;
vi.stubGlobal(
  "PerformanceObserver",
  class {
    constructor(callback: (list: { getEntries(): { name: string; startTime: number }[] }) => void) {
      report = (name, startTime) => callback({ getEntries: () => [{ name, startTime }] });
    }
    observe() {}
  }
);
const storage = new Map<string, string>();
vi.stubGlobal("localStorage", {
  getItem: (key: string) => storage.get(key) ?? null,
  setItem: (key: string, value: string) => storage.set(key, value),
});
const { watchContextMenus, contextMenuOpening, contextMenuItem, askedItem } = await import("../src/contextMenu");
const { downloadContextItem } = await import("../src/downloadActions");
const { v3 } = await import("@ciderapp/pluginkit");
watchContextMenus();

const notify = vi.fn();
let now = 0;
/** What Cider asks Apple when a menu opens on an item. */
const asks = (path: string, start = now) =>
  report(`https://amp-api.music.apple.com/v1/${path}?l=en-US&platform=web&fields=personalRating%2CinFavorites%2CinLibrary%2CcanEdit&relate=library`, start);

function press(el: Element, button = 2) {
  const ev = new MouseEvent("pointerdown", { bubbles: true, button });
  Object.defineProperty(ev, "timeStamp", { value: now });
  el.dispatchEvent(ev);
}
function openMenu(el: Element, button = 2) {
  now += 10_000;
  press(el, button);
  contextMenuOpening();
}

beforeEach(() => {
  vi.useFakeTimers();
  storage.clear();
  vi.clearAllMocks();
  vi.stubGlobal("__PLUGINSYS__", { Notifications: { notify } });
  losslessState.connected = true;
  losslessState.drm.fairplay_ready = true;
  losslessState.engineSettings = { download_tos_acknowledged: true } as EngineSettings;
  document.body.innerHTML = `
    <div class="mediaitem-card" id="card" item-type="albums"><img></div>
    <div class="mediaitem-card" id="other" item-type="albums"><img></div>
    <div class="ri-list-item" id="row" data-item-id="i.abc" data-item-type="library-songs"><span></span><a class="albumLink"></a></div>
    <button id="entry"></button>`;
});
afterEach(() => vi.useRealTimers());
const $ = (selector: string) => document.querySelector(selector)!;
async function settled<T>(promise: Promise<T>): Promise<T> {
  await vi.advanceTimersByTimeAsync(5000);
  return promise;
}

it("reads catalog and library items from Cider's question, and nothing else", () => {
  const q = "?fields=personalRating,inFavorites,inLibrary,canEdit";
  const base = "https://amp-api.music.apple.com/v1";
  expect(askedItem(`${base}/catalog/tr/albums/1652998965${q}`)).toEqual({ type: "albums", id: "1652998965" });
  expect(askedItem(`${base}/me/library/playlists/p.Xy1${q}`)).toEqual({ type: "library-playlists", id: "p.Xy1" });
  for (const url of [`${base}/catalog/tr/albums/1?fields=name`, `${base}/catalog/tr/albums/1/tracks${q}`, "blob:x", "nope"]) {
    expect(askedItem(url)).toBeNull();
  }
});

it("knows the album behind a card, also while its menu entry is being clicked", async () => {
  openMenu($("#card img"));
  asks("catalog/tr/albums/1");
  now += 900;
  press($("#entry"), 0);
  expect(await settled(contextMenuItem())).toEqual({ type: "albums", id: "1" });
});

it("waits for an answer that is still on its way", async () => {
  openMenu($("#card img"));
  const item = contextMenuItem();
  await vi.advanceTimersByTimeAsync(1200);
  asks("catalog/tr/albums/2");
  expect(await settled(item)).toEqual({ type: "albums", id: "2" });
});

it("takes the menu's own item when the row around it was asked about too", async () => {
  openMenu($("#row .albumLink"));
  asks("catalog/tr/albums/9", now + 40);
  asks("me/library/songs/i.abc", now + 2);
  expect(await settled(contextMenuItem())).toEqual({ type: "albums", id: "9" });
});

it("tells a song from the album named in its row, also when Cider still knows one of them", async () => {
  openMenu($("#row .albumLink"));
  asks("me/library/songs/i.abc", now + 2);
  asks("catalog/tr/albums/9", now + 40);
  now += 2000;
  press($("#row span"));
  contextMenuOpening();
  expect(await settled(contextMenuItem())).toEqual({ type: "library-songs", id: "i.abc" });

  openMenu($("#row .albumLink"));
  asks("me/library/songs/i.abc", now + 2);
  expect(await settled(contextMenuItem())).toBeNull();
});

it("remembers a card whose menu is reopened, but not for another card or for long", async () => {
  openMenu($("#card"));
  asks("catalog/tr/albums/3");
  now += 2000;
  press($("#card"));
  contextMenuOpening();
  expect(await settled(contextMenuItem())).toEqual({ type: "albums", id: "3" });

  openMenu($("#card"));
  expect(await settled(contextMenuItem())).toBeNull();
  openMenu($("#other"));
  expect(await settled(contextMenuItem())).toBeNull();
});

it("falls back to the ID of a row", async () => {
  openMenu($("#row span"));
  expect(await settled(contextMenuItem())).toEqual({ type: "library-songs", id: "i.abc" });
});

it("downloads an album that isn't in the library into the chosen folder", async () => {
  openMenu($("#card"));
  asks("catalog/tr/albums/4");
  const entry = { label: "Download Lossless to Folder…", onClick() {} };
  expect(await settled(downloadContextItem(entry, { chooseFolder: true }))).toBe(true);
  expect(engine.downloadAlbum).toHaveBeenCalledWith("4", { isLibrary: false, storefront: undefined, folder: "/music/car" });
  expect(notify).toHaveBeenCalledWith({ title: "Album download queued", subtitle: "Saving to /music/car" });

  // The picker opens there next time. Closing it downloads nothing.
  engine.chooseFolder.mockResolvedValueOnce({ cancelled: true, path: null, settings: null });
  const album = { id: "5", type: "albums" };
  expect(await settled(downloadContextItem(album, { chooseFolder: true }))).toBe(false);
  expect(engine.chooseFolder).toHaveBeenLastCalledWith("/music/car");
  expect(engine.downloadAlbum).toHaveBeenCalledTimes(1);
});

it("keeps the folder when Cider has to look up the album's songs", async () => {
  engine.downloadAlbum.mockRejectedValueOnce(new EngineError("expired", 401, "auth_failed"));
  vi.mocked(v3).mockResolvedValueOnce({ data: { data: [{ id: "77", type: "songs", attributes: { name: "One" } }] } } as any);
  await settled(downloadContextItem({ id: "6", type: "albums" }, { chooseFolder: true }));
  expect(engine.enqueueDownloads).toHaveBeenCalledWith([expect.objectContaining({ track_id: "77" })], {
    storefront: undefined,
    folder: "/music/car",
    group: "albums:6",
  });
});

it("says so when it can't tell the item or can't download it", async () => {
  openMenu($("#other"));
  expect(await settled(downloadContextItem({ label: "Download Lossless" }))).toBe(false);
  expect(await settled(downloadContextItem({ id: "1", type: "artists" }))).toBe(false);
  expect(notify.mock.calls.map(([n]) => n.subtitle)).toEqual([
    expect.stringContaining("Right-click it again"),
    "Only songs, albums and playlists can be downloaded",
  ]);
  expect(engine.chooseFolder).not.toHaveBeenCalled();
});
