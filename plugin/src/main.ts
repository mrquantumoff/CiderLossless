import { defineCustomElement } from "vue";
import type { App } from "vue";
import { createPinia } from "pinia";
import {
  addCustomButton,
  addMainMenuEntry,
  createModal,
  definePluginContext,
} from "@ciderapp/pluginkit";

import PluginConfig from "./plugin.config";
import QualityPopover from "./components/QualityPopover.vue";
import SettingsPanel from "./components/SettingsPanel.vue";
import { EngineClient } from "./engineClient";
import { PlaybackBridge } from "./playbackBridge";
import { setPluginRuntime } from "./runtime";
import { defaultSettings } from "./state";
import { PlayerUiBadge } from "./uiBadge";

const pinia = createPinia();

function configureApp(app: App) {
  app.use(pinia);
}

const CustomElements = {
  "quality-popover": defineCustomElement(QualityPopover, {
    shadowRoot: false,
    configureApp,
  }),
};

const { plugin, setupConfig, customElementName } = definePluginContext({
  ...PluginConfig,
  CustomElements,
  setup() {
    for (const [key, ctor] of Object.entries(CustomElements)) {
      const tag = customElementName(key);
      if (!customElements.get(tag)) {
        customElements.define(tag, ctor);
      }
    }

    const settingsTag = customElementName("settings");
    if (!customElements.get(settingsTag)) {
      customElements.define(
        settingsTag,
        defineCustomElement(SettingsPanel, {
          shadowRoot: false,
          configureApp,
        })
      );
    }
    this.SettingsElement = settingsTag;

    const openQualityModal = () => {
      const { openDialog, dialogElement } = createModal({ escClose: true });
      const content = document.createElement(customElementName("quality-popover"));
      dialogElement.appendChild(content);
      openDialog();
    };

    const badge = new PlayerUiBadge(openQualityModal);
    const engine = new EngineClient(cfg.value.engineUrl, () => {
      bridge.refreshQualityDisplay();
    });
    const bridge = new PlaybackBridge(
      engine,
      () => cfg.value,
      () => badge.update()
    );

    setPluginRuntime({ engine, bridge, badge }, () => cfg.value);

    // Register player bar & chrome quality popover buttons
    addCustomButton({
      element: "ALAC",
      location: "mojave/player/right",
      title: "Cider Lossless — Audio Quality",
      menuElement: customElementName("quality-popover"),
    });

    addCustomButton({
      element: "♫",
      location: "chrome-top/right",
      title: "Cider Lossless Status",
      menuElement: customElementName("quality-popover"),
    });

    addMainMenuEntry({
      label: "Cider Lossless Status",
      onClick: openQualityModal,
    });

    // Connect to local Rust engine SSE & start playback bridge
    engine.health().catch(() => {});
    engine.connectEvents();
    badge.setEnabled(cfg.value.showPlayerBadge);
    badge.start();
    bridge.start();
  },
});

export const cfg = setupConfig({ ...defaultSettings });

export default plugin;
