import { defineCustomElement } from "vue";
import type { App } from "vue";
import { createPinia } from "pinia";
import { addMainMenuEntry, createModal, definePluginContext } from "@ciderapp/pluginkit";

import PluginConfig from "./plugin.config";
import QualityPopover from "./components/QualityPopover.vue";
import SettingsPanel from "./components/SettingsPanel.vue";
import { EngineClient } from "./engineClient";
import { PlaybackBridge } from "./playbackBridge";
import { QualityBadge } from "./qualityBadge";
import { setPluginRuntime } from "./runtime";
import { defaultSettings, losslessState } from "./state";
import { startUpdateChecks } from "./updates";

const pinia = createPinia();

function configureApp(app: App) {
  app.use(pinia);
}

const CustomElements = {
  "quality-popover": defineCustomElement(QualityPopover, { shadowRoot: false, configureApp }),
  settings: defineCustomElement(SettingsPanel, { shadowRoot: false, configureApp }),
};

const { plugin, setupConfig, customElementName } = definePluginContext({
  ...PluginConfig,
  CustomElements,
  setup() {
    for (const [key, ctor] of Object.entries(CustomElements)) {
      const tag = customElementName(key);
      if (!customElements.get(tag)) customElements.define(tag, ctor);
    }
    // Also reachable from Settings → Plugins → Cider Lossless.
    this.SettingsElement = customElementName("settings");

    let closeOpenModal: (() => void) | null = null;
    const openModal = (key: keyof typeof CustomElements) => {
      closeOpenModal?.();
      const { openDialog, closeDialog, dialogElement } = createModal({ escClose: true });
      dialogElement.appendChild(document.createElement(customElementName(key)));
      openDialog();
      closeOpenModal = closeDialog;
    };
    const openSettings = () => openModal("settings");
    const openDetails = () => openModal("quality-popover");

    const badge = new QualityBadge(openDetails);
    const engine = new EngineClient(cfg.value.engineUrl, () => badge.update());
    const bridge = new PlaybackBridge(engine, () => cfg.value, () => badge.update());
    setPluginRuntime({ engine, bridge, badge, openSettings, openDetails }, () => cfg.value);

    addMainMenuEntry({ label: "Cider Lossless…", onClick: openSettings });

    // Read-only handle for troubleshooting from Cider's devtools.
    (globalThis as any).__ciderLossless = losslessState;

    engine.connectEvents();
    badge.setEnabled(cfg.value.showQualityBadge);
    badge.start();
    bridge.start();
    startUpdateChecks(() => cfg.value.checkForUpdates);
  },
});

export const cfg = setupConfig({ ...defaultSettings });

export default plugin;
