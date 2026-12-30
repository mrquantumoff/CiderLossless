import { createApp, nextTick } from "vue";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { emptyPlaylistSyncStatus, losslessState, type EngineSettings, type UnusedSongs } from "../src/state";

const song = (id: string, bytes: number) => ({ id, title: `Song ${id}`, artist: "Artist", album: "Album", bytes });
const engine = {
  refreshInfo: async () => {},
  listDownloads: async () => ({ summary: losslessState.downloads, items: [], total_items: 0 }),
  listUnusedDownloads: vi.fn(async (): Promise<UnusedSongs> => ({ songs: [song("1", 3e8), song("2", 5e8)], foreign: 1 })),
  deleteUnusedDownloads: vi.fn(async (_ids: string[]) => {}),
  updateSettings: vi.fn(async (_patch: Partial<EngineSettings>) => {}),
};
vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn(), definePluginContext: () => ({ plugin: {} }), saveConfig: () => {} }));
vi.mock("../src/runtime", () => ({ getPluginRuntime: () => ({ engine }) }));

let app: ReturnType<typeof createApp>;
let root: HTMLElement;
const settle = async () => {
  await new Promise((r) => setTimeout(r));
  await nextTick();
};
const button = (text: string) => [...root.querySelectorAll("button")].find((b) => b.textContent!.trim() === text);

const mount = async () => {
  root = document.body.appendChild(document.createElement("div"));
  app = createApp((await import("../src/components/DownloadsPanel.vue")).default);
  app.mount(root);
  await settle();
};
const unmount = () => {
  app.unmount();
  root.remove();
};

beforeEach(async () => {
  vi.clearAllMocks();
  losslessState.connected = true;
  losslessState.drm.fairplay_ready = true;
  losslessState.engineSettings = { clean_downloads: false } as EngineSettings;
  losslessState.playlistSync = { ...emptyPlaylistSyncStatus };
  losslessState.cleanUp = { running: null, unused: null, error: "" };
  await mount();
});
afterEach(unmount);

it("lists unused downloads and deletes exactly those once the user agrees", async () => {
  button("Check…")!.click();
  await settle();
  expect(root.textContent).toContain("2 songs (763 MB) can be deleted. 1 song may be your own, so nothing happens to it.");
  expect(root.textContent).toContain("Song 2");
  expect(engine.deleteUnusedDownloads).not.toHaveBeenCalled();

  button("Keep Them")!.click();
  await settle();
  expect(button("Delete 2 songs")).toBeUndefined();

  button("Check…")!.click();
  await settle();
  button("Delete 2 songs")!.click();
  await settle();
  expect(engine.deleteUnusedDownloads).toHaveBeenCalledWith(["1", "2"]);
  expect(button("Check…")).toBeDefined();
});

it("offers nothing to delete when the check fails", async () => {
  engine.listUnusedDownloads.mockRejectedValueOnce(new Error("Apple Music only listed part of the library"));
  button("Check…")!.click();
  await settle();
  expect(root.textContent).toContain("only listed part of the library");
  expect(button("Check…")).toBeDefined();
});

it("shows the result of a check that ends after the panel was closed", async () => {
  let finish!: (found: UnusedSongs) => void;
  engine.listUnusedDownloads.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
  button("Check…")!.click();
  await settle();
  expect(button("Checking…")!.disabled).toBe(true);
  // Everything else still works in the meantime.
  expect(root.querySelector<HTMLButtonElement>('[aria-label="Clean automatically"]')!.disabled).toBe(false);

  unmount();
  finish({ songs: [song("1", 3e8)], foreign: 0 });
  await mount();
  expect(button("Delete 1 song")!.disabled).toBe(false);
});

it("turns automatic cleaning on and says why it deleted nothing", async () => {
  root.querySelector<HTMLButtonElement>('[aria-label="Clean automatically"]')!.click();
  await settle();
  expect(engine.updateSettings).toHaveBeenCalledWith({ clean_downloads: true });
  losslessState.playlistSync.clean_error = "Automatic cleaning found 40 songs to delete, which is a lot. Check them first.";
  await settle();
  expect(root.textContent).toContain("found 40 songs");
});
