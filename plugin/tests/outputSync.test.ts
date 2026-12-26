import { beforeEach, describe, expect, it, vi } from "vitest";
import { FakeCider, FakeEngine, settings } from "./fakeCider";
import type { EngineSettings, OutputDevice, PluginSettings } from "../src/state";

vi.mock("@ciderapp/pluginkit", () => ({ v3: vi.fn() }));

/** `outputSync` as loaded on a platform, which is read once from the user agent. */
async function load(platform: "win32" | "linux") {
  vi.resetModules();
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(`Cider (WebView; platform:${platform})`);
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform === "win32" ? "Win32" : "Linux x86_64");
  return { ...(await import("../src/outputSync")), ...(await import("../src/state")) };
}

let cider: FakeCider;
beforeEach(() => {
  cider = new FakeCider();
});

describe("on Linux", () => {
  it("uses the system output unless ALSA exclusive is chosen", async () => {
    const { effectiveOutput } = await load("linux");
    expect(await effectiveOutput(settings(), [])).toEqual({ mode: "system", device: "" });
    expect(await effectiveOutput(settings({ outputMode: "alsa-exclusive", outputDevice: "hw:CARD=DAC,DEV=0" }), [])).toEqual({
      mode: "alsa_exclusive",
      device: "hw:CARD=DAC,DEV=0",
    });
  });

  it("replays the song when the choice changes, and only then", async () => {
    const { OutputSync, losslessState } = await load("linux");
    let chosen: PluginSettings = settings();
    const updateSettings = vi.fn(async (patch: Partial<EngineSettings>) => {
      losslessState.engineSettings = { ...losslessState.engineSettings!, ...patch };
    });
    losslessState.connected = true;
    losslessState.engineSettings = { output_mode: "system", output_device: "" } as EngineSettings;
    const sync = new OutputSync(Object.assign(new FakeEngine().client, { updateSettings }), () => chosen);
    expect(await sync.sync()).toBe("none");
    chosen = settings({ outputMode: "alsa-exclusive" });
    expect(await sync.sync()).toBe("replay");
    expect(updateSettings).toHaveBeenCalledWith({ output_mode: "alsa_exclusive", output_device: "" });
    expect(await sync.sync()).toBe("none");
  });
});

describe("on Windows", () => {
  const endpoints: OutputDevice[] = [{ id: "{dac}", name: "USB DAC", is_default: false }];

  it("follows Cider's exclusive output", async () => {
    const { effectiveOutput } = await load("win32");
    cider.config["audio.hostAudioCapture.mode"] = "exclusive";
    cider.config["audio.hostAudioCapture.deviceId"] = "{dac}";
    expect(await effectiveOutput(settings(), endpoints)).toEqual({ mode: "wasapi_exclusive", device: "{dac}" });
  });

  it("finds the device picked in Cider's browser output by name", async () => {
    const { effectiveOutput } = await load("win32");
    cider.config["audio.deviceOutput"] = "hash";
    vi.stubGlobal("navigator", {
      mediaDevices: { enumerateDevices: async () => [{ kind: "audiooutput", deviceId: "hash", label: "USB DAC" }] },
    });
    expect(await effectiveOutput(settings(), endpoints)).toEqual({ mode: "system", device: "{dac}" });
    vi.unstubAllGlobals();
  });
});
