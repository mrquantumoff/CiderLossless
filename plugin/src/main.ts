import { defineCustomElement } from "vue";
import type { App } from "vue";
import { createPinia } from "pinia";
import {
  addMainMenuEntry,
  addMediaItemContextMenuEntry,
  definePluginContext,
} from "@ciderapp/pluginkit";
import { openModal } from "./modal";
import { AudioMenuSection } from "./audioMenu";

import PluginConfig from "./plugin.config";
import DownloadsPanel from "./components/DownloadsPanel.vue";
import QualityPopover from "./components/QualityPopover.vue";
import SettingsPanel from "./components/SettingsPanel.vue";
import { contextMenuOpening, watchContextMenus } from "./contextMenu";
import { downloadContextItem } from "./downloadActions";
import { EngineClient } from "./engineClient";
import { DownloadsDock } from "./downloadsDock";
import { LyricSync } from "./lyricSync";
import { watchLyricsEditor } from "./lyricsEditor";
import { PageDownloads } from "./pageDownloads";
import { PlaybackBridge } from "./playbackBridge";
import { QualityBadge } from "./qualityBadge";
import { setPluginRuntime } from "./runtime";
import { watchSourceGraph } from "./sourceGraph";
import { defaultSettings, losslessState } from "./state";
import { startUpdateChecks } from "./updates";
import { OutputSync } from "./outputSync";

const pinia = createPinia();

function configureApp(app: App) {
  app.use(pinia);
}

const CustomElements = {
  "quality-popover": defineCustomElement(QualityPopover, { shadowRoot: false, configureApp }),
  settings: defineCustomElement(SettingsPanel, { shadowRoot: false, configureApp }),
  downloads: defineCustomElement(DownloadsPanel, { shadowRoot: false, configureApp }),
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

    const openSettings = () => openModal(customElementName("settings"));
    const audioMenu = new AudioMenuSection();
    const openDetails = () => {
      if (!audioMenu.open()) openModal(customElementName("quality-popover"));
    };
    const openDownloads = () => openModal(customElementName("downloads"));

    const badge = new QualityBadge(openDetails);
    const engine = new EngineClient(cfg.value.engineUrl, () => badge.update());
    const bridge = new PlaybackBridge(engine, () => cfg.value, () => badge.update());
    const outputSync = new OutputSync(engine, () => cfg.value);
    setPluginRuntime({ engine, bridge, badge, outputSync, openSettings, openDetails, openDownloads }, () => cfg.value);

    addMainMenuEntry({ label: "Cider Lossless…", onClick: openSettings });
    addMainMenuEntry({ label: "Cider Lossless Downloads…", onClick: openDownloads });
    watchContextMenus();
    addMediaItemContextMenuEntry({
      // Read while Cider builds the menu.
      get label() {
        contextMenuOpening();
        return "Download Lossless";
      },
      onClick: (item) => {
        downloadContextItem(item);
      },
    });
    addMediaItemContextMenuEntry({
      label: "Download Lossless to Folder…",
      onClick: (item) => {
        downloadContextItem(item, { chooseFolder: true });
      },
    });

    // Read-only handle for troubleshooting from Cider's devtools.
    (globalThis as any).__ciderLossless = losslessState;

    watchSourceGraph();
    engine.connectEvents();
    badge.setEnabled(cfg.value.showQualityBadge, cfg.value.showFormatInfo !== false);
    badge.start();
    bridge.start();
    outputSync.start(() => bridge.reevaluate(true));
    audioMenu.start();
    new PageDownloads().start();
    new DownloadsDock().start();
    new LyricSync(engine).start();
    watchLyricsEditor(engine);
    startUpdateChecks(() => cfg.value.checkForUpdates);
  },
});

export const cfg = setupConfig({ ...defaultSettings });

export default plugin;
