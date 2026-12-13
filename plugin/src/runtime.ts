import { EngineClient } from "./engineClient";
import { PlaybackBridge } from "./playbackBridge";
import { defaultSettings, PluginSettings } from "./state";
import { PlayerUiBadge } from "./uiBadge";

export interface PluginRuntime {
  engine: EngineClient;
  bridge: PlaybackBridge;
  badge: PlayerUiBadge;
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
