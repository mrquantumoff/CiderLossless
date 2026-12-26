import { ref } from "vue";
import { getPluginRuntime } from "./runtime";
import type { OutputDevice } from "./state";

/** Sound cards the engine can open exclusively, as last seen. */
export const alsaDevices = ref<OutputDevice[]>([]);

export async function loadAlsaDevices() {
  try {
    alsaDevices.value = (await getPluginRuntime()?.engine.outputDevices())?.alsa ?? [];
  } catch {
    // Engine offline: keep the last list.
  }
}
