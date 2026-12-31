import { nextTick } from "vue";
import { expect, it, vi } from "vitest";
import { losslessState } from "../src/state";

vi.mock("../src/runtime", () => ({ getPluginRuntime: () => null }));
vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn(), saveConfig: () => {} }));
const { DownloadsDock } = await import("../src/downloadsDock");

it("says why queued songs aren't downloading", async () => {
  losslessState.connected = true;
  losslessState.downloads = { ...losslessState.downloads, state: "idle", total: 3, completed: 1, queued: 2 };
  losslessState.drm = { ...losslessState.drm, state: "signed_out", fairplay_ready: false };
  new DownloadsDock().start();
  const text = async () => {
    await nextTick();
    return [".cld-title", ".cld-sub"].map((c) => document.querySelector(c)?.textContent);
  };
  expect(await text()).toEqual(["Waiting · 1 of 3", "Sign in to continue · 2 queued"]);

  losslessState.drm = { ...losslessState.drm, state: "ready", fairplay_ready: true, last_error: "broken" };
  expect(await text()).toEqual(["Waiting · 1 of 3", "Reconnecting to Apple… · 2 queued"]);

  losslessState.drm = { ...losslessState.drm, last_error: null };
  expect(await text()).toEqual(["Downloading 1 of 3", "2 queued"]);
});
