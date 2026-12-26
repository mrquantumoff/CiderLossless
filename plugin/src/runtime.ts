import { saveConfig } from "@ciderapp/pluginkit";
import { nextTick } from "vue";
import type { EngineClient } from "./engineClient";
import type { OutputSync } from "./outputSync";
import type { PlaybackBridge } from "./playbackBridge";
import type { QualityBadge } from "./qualityBadge";
import { defaultSettings, PluginSettings } from "./state";

export interface PluginRuntime {
  engine: EngineClient;
  bridge: PlaybackBridge;
  badge: QualityBadge;
  outputSync: OutputSync;
  openSettings: () => void;
  openDetails: () => void;
  openDownloads: () => void;
}

let runtime: PluginRuntime | null = null;
let configGetter: (() => PluginSettings) | null = null;

export function setPluginRuntime(rt: PluginRuntime, getter: () => PluginSettings) {
  runtime = rt;
  configGetter = getter;
}

export function getPluginRuntime(): PluginRuntime | null {
  return runtime;
}

export function usePluginConfig(): PluginSettings {
  return configGetter ? configGetter() : defaultSettings;
}

/** Persists plugin settings and applies them to the running bridge, badge and engine client. */
export function applyPluginSettings() {
  // pluginkit copies the config ref into Cider's config from a watcher; save after it has run.
  nextTick(() => saveConfig());
  const cfg = usePluginConfig();
  if (!runtime) return;
  runtime.engine.setBaseUrl(cfg.engineUrl);
  runtime.badge.setEnabled(cfg.showQualityBadge, cfg.showFormatInfo !== false);
  const rt = runtime;
  rt.outputSync.sync().then((change) => rt.bridge.reevaluate(change === "replay"));
}
