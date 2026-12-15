import { ciderExclusiveOutputDevice } from "./cider";
import type { EngineClient } from "./engineClient";
import { EngineOutputMode, losslessState, PluginSettings } from "./state";
import { IS_WINDOWS } from "./updates";

export interface EffectiveOutput {
  mode: EngineOutputMode;
  device: string;
}

/** The engine output that `settings` asks for, with `cider` resolved against Cider's own setting. */
export function effectiveOutput(settings: PluginSettings): EffectiveOutput {
  if (!IS_WINDOWS) return { mode: "system", device: "" };
  switch (settings.outputMode ?? "cider") {
    case "system":
      return { mode: "system", device: "" };
    case "wasapi-exclusive":
      return { mode: "wasapi_exclusive", device: settings.outputDevice ?? "" };
    case "asio":
      return { mode: "asio", device: settings.outputDevice ?? "" };
    default: {
      const device = ciderExclusiveOutputDevice();
      return device === null ? { mode: "system", device: "" } : { mode: "wasapi_exclusive", device };
    }
  }
}

/** Keeps the engine's output in step with the plugin setting and, in `cider` mode, with Cider. */
export class OutputSync {
  private pushing = false;

  constructor(
    private engine: EngineClient,
    private getSettings: () => PluginSettings,
  ) {}

  /** Polls for changes to Cider's own output setting; `onChange` replays the current track. */
  start(onChange: () => void) {
    window.setInterval(async () => {
      if (await this.sync()) onChange();
    }, 2000);
  }

  /** Pushes the wanted output to the engine. True when it changed. */
  async sync(): Promise<boolean> {
    const current = losslessState.engineSettings;
    // An engine without `output_mode` predates exclusive output.
    if (!IS_WINDOWS || !losslessState.connected || !current?.output_mode || this.pushing) return false;
    const want = effectiveOutput(this.getSettings());
    if (current.output_mode === want.mode && current.output_device === want.device) return false;
    this.pushing = true;
    try {
      await this.engine.updateSettings({ output_mode: want.mode, output_device: want.device });
      losslessState.outputBusy = false;
      return true;
    } catch (e) {
      console.warn("[CiderLossless] could not change the output", e);
      return false;
    } finally {
      this.pushing = false;
    }
  }
}
