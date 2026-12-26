import { browserOutputLabel, ciderOutput } from "./cider";
import type { EngineClient } from "./engineClient";
import { EngineOutputMode, losslessState, OutputDevice, PluginSettings } from "./state";
import { IS_WINDOWS } from "./updates";

export interface EffectiveOutput {
  mode: EngineOutputMode;
  /** WASAPI endpoint ID, ASIO driver name or ALSA device; "" for the default. */
  device: string;
}

/** What the engine should do after an output change. */
export type OutputChange = "none" | "live" | "replay";

/**
 * Chromium IDs its devices with a per-site hash, so Cider's browser-side choice is matched to a
 * WASAPI endpoint by name. Unknown names fall back to the default device.
 */
async function endpointForBrowserDevice(deviceId: string, endpoints: OutputDevice[]): Promise<string> {
  if (deviceId === "default") return "";
  const label = await browserOutputLabel(deviceId);
  if (!label) return "";
  const match = endpoints.find((e) => e.name === label) ?? endpoints.find((e) => label.includes(e.name));
  return match?.id ?? "";
}

/** The engine output that `settings` asks for, with `cider` resolved against Cider's own output. */
export async function effectiveOutput(settings: PluginSettings, endpoints: OutputDevice[]): Promise<EffectiveOutput> {
  const device = settings.outputDevice ?? "";
  if (!IS_WINDOWS) {
    return settings.outputMode === "alsa-exclusive" ? { mode: "alsa_exclusive", device } : { mode: "system", device: "" };
  }
  switch (settings.outputMode ?? "cider") {
    case "system":
      return { mode: "system", device };
    case "wasapi-exclusive":
      return { mode: "wasapi_exclusive", device };
    case "asio":
      return { mode: "asio", device };
    default: {
      const out = ciderOutput();
      if (out.kind === "host") return { mode: out.exclusive ? "wasapi_exclusive" : "system", device: out.endpointId };
      return { mode: "system", device: await endpointForBrowserDevice(out.deviceId, endpoints) };
    }
  }
}

/** Keeps the engine's output in step with the plugin setting and, in `cider` mode, with Cider. */
export class OutputSync {
  private pushing = false;
  private endpoints: OutputDevice[] = [];
  private endpointsAt = 0;

  constructor(
    private engine: EngineClient,
    private getSettings: () => PluginSettings,
  ) {}

  /** Polls for changes to Cider's own output; `onReplay` restarts the current track on the new output. */
  start(onReplay: () => void) {
    window.setInterval(async () => {
      if ((await this.sync()) === "replay") onReplay();
    }, 2000);
  }

  private async wasapiEndpoints(): Promise<OutputDevice[]> {
    if (!IS_WINDOWS) return [];
    // Devices come and go (USB DACs, Bluetooth); a minute-old list is fresh enough.
    if (Date.now() - this.endpointsAt > 60_000) {
      try {
        this.endpoints = (await this.engine.outputDevices()).wasapi;
        this.endpointsAt = Date.now();
      } catch {
        // keep the last list
      }
    }
    return this.endpoints;
  }

  /**
   * Pushes the wanted output to the engine. A new shared-mode device applies live; a change of
   * mode or of exclusive device needs the track replayed to reopen the output.
   */
  async sync(): Promise<OutputChange> {
    const current = losslessState.engineSettings;
    // An engine without `output_mode` predates output selection.
    if (!losslessState.connected || !current?.output_mode || this.pushing) return "none";
    this.pushing = true;
    try {
      const want = await effectiveOutput(this.getSettings(), await this.wasapiEndpoints());
      if (current.output_mode === want.mode && current.output_device === want.device) return "none";
      await this.engine.updateSettings({ output_mode: want.mode, output_device: want.device });
      losslessState.outputBusy = false;
      return current.output_mode === "system" && want.mode === "system" ? "live" : "replay";
    } catch (e) {
      console.warn("[CiderLossless] could not change the output", e);
      return "none";
    } finally {
      this.pushing = false;
    }
  }
}
