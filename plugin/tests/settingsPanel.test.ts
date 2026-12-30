import { createApp, nextTick } from "vue";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { losslessState, type EngineSettings } from "../src/state";

const engine = {
  refreshInfo: async () => {},
  cacheUsage: async () => null,
  unsyncedDownloads: async () => 0,
  outputDevices: async () => ({ wasapi: [], asio: [], alsa: [] }),
  lyricModels: async () => ({
    aligners: ["a", "b", "c"].map((id) => ({ id, name: `Model ${id}` })),
    separators: [{ id: "s", name: "Separator s" }],
    singers: "ready",
  }),
  updateSettings: vi.fn(async (patch: Partial<EngineSettings>) => {
    losslessState.engineSettings = { ...losslessState.engineSettings!, ...patch };
    return losslessState.engineSettings;
  }),
};
vi.mock("@ciderapp/pluginkit", () => ({ definePluginContext: () => ({ plugin: {} }), saveConfig: () => {} }));
vi.mock("../src/runtime", async () => ({
  getPluginRuntime: () => ({ engine }),
  usePluginConfig: await import("../src/state").then((s) => () => ({ ...s.defaultSettings, checkForUpdates: false })),
  applyPluginSettings: () => {},
}));

let app: ReturnType<typeof createApp>;
let root: HTMLElement;
const settle = async () => {
  await new Promise((r) => setTimeout(r));
  await nextTick();
};

beforeEach(async () => {
  losslessState.connected = true;
  losslessState.engineSettings = { storefront: "us", soloveyko_available: true } as EngineSettings;
  root = document.body.appendChild(document.createElement("div"));
  app = createApp((await import("../src/components/SettingsPanel.vue")).default);
  app.mount(root);
  await settle();
});
afterEach(() => {
  app.unmount();
  root.remove();
});

const select = (label: string) => root.querySelector<HTMLSelectElement>(`select[aria-label="${label}"]`)!;
async function choose(label: string, value: string) {
  select(label).value = value;
  select(label).dispatchEvent(new Event("change"));
  await settle();
}
const opinions = () => [...root.querySelectorAll<HTMLButtonElement>("button[aria-pressed]")];
const pressed = () => opinions().map((b) => [b.textContent!.trim(), b.getAttribute("aria-pressed")]);

it("chooses the models that time lyrics", async () => {
  expect(select("Timing model").options[0].textContent).toBe("Automatic (Model a)");
  expect(pressed()).toEqual([["Model b", "false"], ["Model c", "false"]]);

  // A second opinion on the automatic model names that one too.
  opinions()[1].click();
  await settle();
  expect(losslessState.engineSettings!.lyrics_aligners).toEqual(["a", "c"]);
  expect(select("Timing model").value).toBe("a");

  await choose("Timing model", "c");
  expect(losslessState.engineSettings!.lyrics_aligners).toEqual(["c"]);
  expect(pressed()).toEqual([["Model a", "false"], ["Model b", "false"]]);

  await choose("Timing model", "");
  expect(losslessState.engineSettings!.lyrics_aligners).toEqual([]);

  await choose("Vocal separation", "none");
  expect(losslessState.engineSettings!.lyrics_separator).toBe("none");
  expect(select("Vocal separation").value).toBe("none");

  const identify = root.querySelector<HTMLElement>('[aria-label="Identify rappers automatically"]')!;
  identify.click();
  await settle();
  expect(losslessState.engineSettings!.lyrics_singers).toBe(true);
});
