import type { EngineClient } from "./engineClient";
import PluginConfig from "./plugin.config";
import { losslessState, PluginSettings } from "./state";

/** What to paste into a bug report: the plugin's view, then the engine's if it answers. */
export async function diagnosticsReport(engine: EngineClient | undefined, settings: PluginSettings): Promise<string> {
  const s = losslessState;
  const plugin = [
    `Plugin: ${PluginConfig.version}`,
    `Cider: ${navigator.userAgent}`,
    `Plugin settings: ${JSON.stringify(settings)}`,
    `Routing: ${s.routing.route} (${s.routing.reason})`,
    `Cider Audio: ${s.webAudio.active ? [`${s.webAudio.contextSampleRateHz} Hz`, ...s.webAudio.activeFeatures].join(", ") : "off"}`,
    `Quality: ${s.quality.label || "none"} ${s.quality.detail}`.trim(),
    `Last playback error: ${s.lastBridgeError ?? "none"}`,
  ].join("\n");
  let report: string;
  try {
    report = engine ? await engine.diagnostics() : "Engine: the plugin has not started";
  } catch (e) {
    report = `Engine: no report (${e instanceof Error ? e.message : String(e)})`;
  }
  return `${plugin}\n\n${report.trimEnd()}\n`;
}
