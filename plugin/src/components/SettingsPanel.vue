<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import StSwitch from "./StSwitch.vue";
import { closeModalOf } from "../modal";
import PluginConfig from "../plugin.config";
import {
  AtmosRoutingMode,
  AudioPipelineMode,
  CacheUsage,
  formatBytes,
  losslessState,
  LyricModels,
  MAX_PARALLEL_DOWNLOADS,
  OutputChoice,
  OutputDevices,
} from "../state";
import { applyPluginSettings, getPluginRuntime, usePluginConfig } from "../runtime";
import { ciderAudioFeatures, ciderOutput, ciderNormalization, ciderStorefront, openExternal } from "../cider";
import { downloadEntireLibrary } from "../downloadActions";
import { lyricSyncText } from "../lyricSync";
import { EngineError } from "../engineClient";
import { diagnosticsReport } from "../diagnostics";
import { checkForUpdate, INSTALL_COMMAND, IS_WINDOWS } from "../updates";

const cfg = usePluginConfig();
const state = losslessState;
const engine = () => getPluginRuntime()?.engine;

const username = ref(state.drm.account_hint ?? "");
const password = ref("");
const code = ref("");
const busy = ref(false);
const message = ref("");
const error = ref("");
const cache = ref<CacheUsage | null>(null);
const copied = ref(false);
const downloadDirInput = ref(state.engineSettings?.download_dir ?? "");
const downloadDirRef = ref<HTMLInputElement | null>(null);
const libraryScanMsg = ref("");

const flacLevels = [
  { value: 0, label: "0 — Fastest" },
  { value: 1, label: "1" },
  { value: 2, label: "2" },
  { value: 3, label: "3" },
  { value: 4, label: "4" },
  { value: 5, label: "5 — Balanced" },
  { value: 6, label: "6" },
  { value: 7, label: "7" },
  { value: 8, label: "8 — Smallest" },
];

const cacheSizes = [512, 1024, 2048, 5120, 10240, 20480, 51200];
const syncIntervals = [
  { value: 5, label: "Every 5 minutes" },
  { value: 15, label: "Every 15 minutes" },
  { value: 30, label: "Every 30 minutes" },
  { value: 60, label: "Every hour" },
  { value: 0, label: "Manual only" },
];
const atmosModes: { value: AtmosRoutingMode; label: string; desc: string }[] = [
  { value: "auto", label: "Auto", desc: "Atmos tracks play in Cider while its Dolby Atmos is on; everything else is lossless." },
  { value: "always-cider-when-atmos-on", label: "Cider while Atmos is on", desc: "Everything plays in Cider while its Dolby Atmos is on." },
  { value: "force-lossless", label: "Always lossless", desc: "Always use the lossless engine, even for Atmos tracks." },
  { value: "force-cider", label: "Off", desc: "Never use the lossless engine." },
];
const atmosDesc = computed(() => atmosModes.find((m) => m.value === cfg.atmosMode)?.desc ?? "");

const pipelineModes: { value: AudioPipelineMode; label: string; desc: string }[] = [
  {
    value: "auto",
    label: "Auto",
    desc: "Routes lossless through Cider's audio pipeline when Listening Mode, Sing, Automix, Crossfade or Equalizer are on; otherwise plays directly for native Hi-Res and bit-perfect output.",
  },
  {
    value: "cider-audio",
    label: "Cider Audio",
    desc: "Always route lossless through Cider's audio pipeline (44.1 kHz) so Listening Mode, Sing, Automix, Crossfade, Equalizer, Audio Lab and the visualizer stay active.",
  },
  {
    value: "direct",
    label: "Direct engine",
    desc: "Always play directly through the engine for native Hi-Res (up to 24-bit/192 kHz) and bit-perfect output. Bypasses Listening Mode, Sing, Audio Lab, Automix and Crossfade.",
  },
];
const currentPipelineMode = computed<AudioPipelineMode>({
  get: () => cfg.audioPipeline ?? "auto",
  set: (v) => {
    cfg.audioPipeline = v;
  },
});
const pipelineDesc = computed(() => pipelineModes.find((m) => m.value === currentPipelineMode.value)?.desc ?? "");
const outputModes: { value: OutputChoice; label: string }[] = IS_WINDOWS
  ? [
      { value: "cider", label: "Follow Cider" },
      { value: "system", label: "Shared (Windows mixer)" },
      { value: "wasapi-exclusive", label: "WASAPI exclusive" },
      { value: "asio", label: "ASIO" },
    ]
  : [
      { value: "system", label: "System" },
      { value: "alsa-exclusive", label: "ALSA exclusive" },
    ];
const outputMode = computed<OutputChoice>(() => {
  const mode = cfg.outputMode ?? "cider";
  return outputModes.some((m) => m.value === mode) ? mode : outputModes[0].value;
});
const picksDevice = computed(() => (IS_WINDOWS ? outputMode.value !== "cider" : outputMode.value === "alsa-exclusive"));
const outputDevices = ref<OutputDevices | null>(null);
const ciderOutputTick = ref(0);
const outputDesc = computed(() => {
  void ciderOutputTick.value;
  switch (outputMode.value) {
    case "alsa-exclusive":
      return "Takes the sound card for itself and plays each track bit-perfect at its own sample rate. Other apps are silent on it meanwhile, and the system volume may not apply, so set the level in Cider first.";
    case "system":
      if (!IS_WINDOWS) return "Plays through PipeWire or PulseAudio on the system's default output, which may resample.";
      return "Plays through the Windows mixer on the chosen device. The mixer resamples to the rate set for the device.";
    case "wasapi-exclusive":
      return "Takes the device for itself and plays each track bit-perfect at its own sample rate and bit depth. Other apps are silent meanwhile.";
    case "asio":
      return "Plays bit-perfect through the ASIO driver at each track's own sample rate. Other apps can't use the driver meanwhile.";
    default: {
      const out = ciderOutput();
      return out.kind === "host" && out.exclusive
        ? "Uses the device and mode picked in Cider's volume menu, currently WASAPI exclusive: tracks play bit-perfect at their own sample rate. If Cider is holding the device itself, lossless plays through Cider's audio pipeline."
        : "Uses the device picked in Cider's volume menu, in shared mode. Choose WASAPI exclusive in Cider's audio settings, or here, for bit-perfect output.";
    }
  }
});
const deviceChoices = computed(() => {
  const devices = outputDevices.value;
  if (!IS_WINDOWS) return devices?.alsa ?? [];
  return (outputMode.value === "asio" ? devices?.asio : devices?.wasapi) ?? [];
});

async function loadOutputDevices() {
  try {
    outputDevices.value = (await engine()?.outputDevices()) ?? null;
  } catch {
    outputDevices.value = null;
  }
}

function setOutputMode(mode: OutputChoice) {
  if (mode !== cfg.outputMode) cfg.outputDevice = "";
  cfg.outputMode = mode;
  if (mode !== "cider") loadOutputDevices();
}

const ciderFeaturesSummary = computed(() => {
  void state.webAudio.activeFeatures;
  void state.webAudio.active;
  const f = ciderAudioFeatures();
  return f.activeLabels.length ? f.activeLabels.join(" · ") : "None active";
});

const normalization = computed(() => {
  const n = ciderNormalization();
  return n.enabled ? `${n.targetLufs} LUFS` : "Off";
});

const root = ref<HTMLElement | null>(null);
const inModal = ref(false);
const close = () => closeModalOf(root.value);
const statusClass = computed(() => (state.connected && state.drm.fairplay_ready ? "st-badge--accent" : "cl-badge--warn"));

const drmLabel = computed(() => {
  if (!state.connected) return "Engine not running";
  switch (state.drm.state) {
    case "ready":
      return "Signed in";
    case "signing_in":
      return "Signing in…";
    case "waiting_challenge":
      return "Verification needed";
    case "missing_libs":
      return "FairPlay libraries missing";
    case "error":
      return "Sign-in failed";
    default:
      return "Signed out";
  }
});

async function run(action: () => Promise<unknown>, done?: string) {
  busy.value = true;
  error.value = "";
  message.value = "";
  try {
    await action();
    if (done) message.value = done;
  } catch (e: any) {
    error.value = e?.message ?? String(e);
  } finally {
    busy.value = false;
  }
}

const signIn = () =>
  run(async () => {
    await engine()?.login(username.value.trim(), password.value);
    password.value = "";
  });

const submitCode = (answer?: string) =>
  run(async () => {
    const value = (answer ?? code.value).trim();
    if (!value) return;
    await engine()?.submitChallenge(value);
    code.value = "";
  });

const signOut = () => run(() => engine()!.logout(), "Signed out. Playback falls back to Cider.");
const downloadLibs = () => run(() => engine()!.fetchLibs());
const downloadFfmpeg = () => run(() => engine()!.fetchFfmpeg(), "FFmpeg is installed.");

function setEngine(patch: Record<string, unknown>) {
  run(async () => {
    await engine()?.updateSettings(patch);
    getPluginRuntime()?.bridge.reevaluate();
    await refreshCache();
  });
}

function setDownloadSetting(patch: Record<string, unknown>) {
  run(async () => {
    await engine()?.updateSettings(patch);
  });
}

async function refreshCache() {
  try {
    cache.value = (await engine()?.cacheUsage()) ?? null;
  } catch {
    cache.value = null;
  }
}

const clearCache = () =>
  run(async () => {
    cache.value = (await engine()?.clearCache()) ?? null;
  }, "Cache cleared.");

const unsyncedDownloads = ref(0);
async function refreshUnsynced() {
  unsyncedDownloads.value = (await engine()?.unsyncedDownloads().catch(() => 0)) ?? 0;
}
watch(() => [state.connected, state.lyricSync.remaining], refreshUnsynced);
const lyricModels = ref<LyricModels | null>(null);
async function refreshLyricModels() {
  lyricModels.value = (await engine()?.lyricModels().catch(() => null)) ?? null;
}
watch(() => state.connected, refreshLyricModels);
/** The chosen timing models that are still installed, the main one first. Empty when Automatic. */
const chosenAligners = computed(() => {
  const installed = lyricModels.value?.aligners ?? [];
  return (state.engineSettings?.lyrics_aligners ?? []).flatMap((id) => installed.find((m) => m.id === id) ?? []);
});
/** Automatic uses the first installed model. */
const usedAligners = computed(() =>
  chosenAligners.value.length ? chosenAligners.value : (lyricModels.value?.aligners.slice(0, 1) ?? [])
);
const secondOpinions = computed(() =>
  (lyricModels.value?.aligners ?? [])
    .filter((m) => m.id !== usedAligners.value[0]?.id)
    .map((m) => ({ ...m, asked: usedAligners.value.some((u) => u.id === m.id) }))
);
const chosenSeparator = computed(() => {
  const id = state.engineSettings?.lyrics_separator ?? "";
  return id === "none" || lyricModels.value?.separators.some((m) => m.id === id) ? id : "";
});

function setMainAligner(id: string) {
  const others = usedAligners.value.slice(1).filter((m) => m.id !== id);
  setDownloadSetting({ lyrics_aligners: id ? [id, ...others.map((m) => m.id)] : [] });
}

function toggleSecondOpinion(id: string) {
  const used = usedAligners.value.map((m) => m.id);
  setDownloadSetting({ lyrics_aligners: used.includes(id) ? used.filter((u) => u !== id) : [...used, id] });
}

const identifyDesc = computed(() => {
  switch (lyricModels.value?.singers) {
    case "ready":
      return "After timing a song by two artists, mark who performs each line. It splits the lines even if only one of them raps, so it suits songs both are heard on. For a single song, use Identify rappers in the volume menu's Lossless page.";
    case "needs-model":
      return "Soloveyko can tell two voices apart. Download ReDimNet-M (20 MB) in its Models panel first.";
    default:
      return "Needs a version of Soloveyko newer than 0.10.";
  }
});

const syncingLyrics = computed(() => state.lyricSync.remaining > 0);
const lyricSyncDesc = computed(() => {
  if (!state.engineSettings?.soloveyko_available) {
    return "Install Soloveyko to time lyrics that Apple Music only has as plain text. It listens to the song on this computer.";
  }
  const n = unsyncedDownloads.value;
  return [
    lyricSyncText(),
    syncingLyrics.value
      ? null
      : n
        ? `${n} downloaded ${n === 1 ? "song has" : "songs have"} only plain-text lyrics. Soloveyko can time them to the vocals and save .lrc files.`
        : "Every downloaded song that has lyrics has synced ones. For other songs, play one and choose Sync lyrics in the volume menu's Lossless page.",
  ]
    .filter(Boolean)
    .join(" ");
});
const syncDownloadedLyrics = () => run(async () => engine()?.syncDownloadedLyrics());
const cancelLyricSync = () => run(async () => engine()?.cancelLyricSync());

const downloadDirDirty = computed(
  () =>
    !!state.engineSettings &&
    downloadDirInput.value.trim() !== "" &&
    downloadDirInput.value.trim() !== state.engineSettings.download_dir
);

const saveDownloadDir = () =>
  run(async () => {
    const val = downloadDirInput.value.trim();
    if (!val) return;
    const s = await engine()?.updateSettings({ download_dir: val });
    if (s) downloadDirInput.value = s.download_dir;
  }, "Download folder saved.");

const browseDownloadDir = () =>
  run(async () => {
    try {
      const res = await engine()?.pickDownloadFolder();
      if (res && !res.cancelled && res.path) {
        downloadDirInput.value = res.path;
        message.value = "Download folder updated.";
      }
    } catch (e) {
      if (e instanceof EngineError && e.code === "picker_unavailable") {
        downloadDirRef.value?.focus();
      }
      throw e;
    }
  });

const openDownloadDir = () => run(() => engine()!.openDownloadFolder());

const startLibraryDownload = () =>
  run(async () => {
    libraryScanMsg.value = "";
    try {
      const started = await downloadEntireLibrary((msg) => {
        libraryScanMsg.value = msg;
      });
      if (started) {
        message.value = "Library download started. Open Downloads to track progress.";
      }
    } finally {
      libraryScanMsg.value = "";
    }
  });

const openDownloads = () => getPluginRuntime()?.openDownloads();

watch(
  () => state.engineSettings?.download_dir,
  (dir) => {
    if (typeof dir === "string") downloadDirInput.value = dir;
  },
  { immediate: true }
);

const copiedReport = ref(false);
const copyReport = () =>
  run(async () => {
    await navigator.clipboard.writeText(await diagnosticsReport(engine(), cfg));
    copiedReport.value = true;
    setTimeout(() => (copiedReport.value = false), 1500);
  });

async function copyInstallCommand() {
  await navigator.clipboard.writeText(INSTALL_COMMAND);
  copied.value = true;
  setTimeout(() => (copied.value = false), 1500);
}

watch(
  () => [
    cfg.atmosMode,
    cfg.audioPipeline,
    cfg.showQualityBadge,
    cfg.showFormatInfo,
    cfg.checkForUpdates,
    cfg.engineUrl,
    cfg.outputMode,
    cfg.outputDevice,
  ],
  () => applyPluginSettings()
);

watch(
  () => state.connected,
  (up) => {
    if (up) {
      engine()?.refreshInfo().catch(() => {});
      refreshCache();
    }
  }
);

onMounted(() => {
  inModal.value = !!root.value?.closest("dialog");
  engine()?.refreshInfo().catch(() => {});
  refreshCache();
  refreshUnsynced();
  refreshLyricModels();
  if (cfg.checkForUpdates) checkForUpdate();
  loadOutputDevices();
  // Cider's own output setting can change while this panel is open.
  const timer = window.setInterval(() => ciderOutputTick.value++, 2000);
  onUnmounted(() => window.clearInterval(timer));
});
</script>

<template>
  <div ref="root" class="cl-ui st-scope" :class="{ 'cl-ui--modal': inModal }" :style="inModal ? 'width: 600px' : ''">
    <header class="cl-head">
      <div class="cl-head-text">
        <div class="cl-title">
          Cider Lossless
          <span class="st-badge" :class="statusClass">{{ drmLabel }}</span>
        </div>
        <div class="cl-sub">
          Plugin {{ PluginConfig.version }}<template v-if="state.engineVersion"> · Engine {{ state.engineVersion }}</template>
        </div>
      </div>
      <button v-if="inModal" class="cl-close" aria-label="Close" title="Close" @click="close">
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <path d="M5 5l14 14M19 5L5 19" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" />
        </svg>
      </button>
    </header>

    <div class="cl-body">
      <div v-if="state.update" class="st-group">
        <div class="st-tile cl-tile--accent cl-tile--stack">
          <div class="st-text">
            <div class="st-title">Cider Lossless {{ state.update.version }} is available</div>
            <div v-if="IS_WINDOWS" class="st-desc">
              Download the new installer and run it, then restart Cider.
              <a :href="state.update.url" @click.prevent="openExternal(state.update.url)">Release notes</a>
            </div>
            <div v-else class="st-desc">Run the installer again to update the engine and this plugin, then restart Cider.</div>
          </div>
          <div v-if="IS_WINDOWS" class="cl-inline">
            <button class="cl-btn" @click="openExternal(state.update.installerUrl ?? state.update.url)">
              {{ state.update.installerUrl ? "Download installer" : "Open release page" }}
            </button>
          </div>
          <div v-else class="cl-inline">
            <code class="cl-code">{{ INSTALL_COMMAND }}</code>
            <button class="cl-btn" @click="copyInstallCommand">{{ copied ? "Copied" : "Copy" }}</button>
          </div>
        </div>
      </div>

      <div class="st-head">Apple ID</div>

      <div v-if="!state.connected" class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Can't reach the engine</div>
            <div class="st-desc">
              Nothing is answering at <code>{{ cfg.engineUrl }}</code>.
              <template v-if="IS_WINDOWS">
                Start it from the Start menu (<b>Start Cider Lossless engine</b>), or run the installer again.
              </template>
              <template v-else>
                Start it with <code>systemctl --user start cider-lossless-engine</code>, or run the installer.
              </template>
            </div>
          </div>
        </div>
      </div>

      <div v-else-if="!state.drm.libs_present" class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">FairPlay libraries</div>
            <div class="st-desc" :class="{ 'cl-error': state.libsFetch.state === 'failed' }">
              {{
                state.libsFetch.state === "failed"
                  ? state.libsFetch.message
                  : "Lossless playback needs Apple's FairPlay libraries (about 68 MB, checksum-verified), downloaded once."
              }}
            </div>
          </div>
          <button class="cl-btn cl-btn--primary" :disabled="busy || state.libsFetch.state === 'running'" @click="downloadLibs">
            {{ state.libsFetch.state === "running" ? "Downloading…" : "Download" }}
          </button>
        </div>
      </div>

      <div v-else-if="state.drm.pending_challenge" class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">{{ state.drm.pending_challenge.title }}</div>
            <div v-if="!state.drm.pending_challenge.buttons.length" class="st-desc">
              Enter the code shown on your trusted device.
            </div>
          </div>
        </div>
        <div v-if="state.drm.pending_challenge.buttons.length" class="st-tile cl-inline">
          <button
            v-for="(label, idx) in state.drm.pending_challenge.buttons"
            :key="idx"
            class="cl-btn"
            :disabled="busy"
            @click="submitCode(String(idx))"
          >
            {{ label }}
          </button>
        </div>
        <form v-else class="st-tile" @submit.prevent="submitCode()">
          <input
            v-model="code"
            class="cl-input"
            style="flex: 1 1 auto; max-width: none"
            inputmode="numeric"
            autocomplete="one-time-code"
            maxlength="6"
            placeholder="6-digit code"
          />
          <button class="cl-btn cl-btn--primary" :disabled="busy || !code.trim()">Verify</button>
        </form>
      </div>

      <div v-else-if="state.drm.fairplay_ready" class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">{{ state.drm.account_hint || "Your Apple ID" }}</div>
            <div class="st-desc">Signed in. Lossless tracks play through the engine.</div>
          </div>
          <button class="cl-btn cl-btn--danger" :disabled="busy" @click="signOut">Sign out</button>
        </div>
      </div>

      <form v-else class="st-group" @submit.prevent="signIn">
        <label class="st-tile">
          <div class="st-text"><div class="st-title">Email or phone</div></div>
          <input v-model="username" class="cl-input" type="email" autocomplete="username" />
        </label>
        <label class="st-tile">
          <div class="st-text"><div class="st-title">Password</div></div>
          <input v-model="password" class="cl-input" type="password" autocomplete="current-password" />
        </label>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-desc">Sign in once with the Apple ID that has your Apple Music subscription.</div>
          </div>
          <button
            class="cl-btn cl-btn--primary"
            :disabled="busy || state.drm.state === 'signing_in' || !username.trim() || !password"
          >
            {{ state.drm.state === "signing_in" ? "Signing in…" : "Sign in" }}
          </button>
        </div>
      </form>

      <p v-if="state.drm.last_error && !state.drm.fairplay_ready" class="st-foot cl-error">{{ state.drm.last_error }}</p>

      <div class="st-head">Playback</div>
      <div class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Hi-Res Lossless</div>
            <div class="st-desc">Up to 24-bit / 192 kHz when a track offers it. Off caps at 48 kHz.</div>
          </div>
          <StSwitch
            label="Hi-Res Lossless"
            :model-value="state.engineSettings?.hi_res ?? true"
            :disabled="!state.engineSettings || busy"
            @update:model-value="setEngine({ hi_res: $event })"
          />
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Dolby Atmos</div>
            <div class="st-desc">{{ atmosDesc }}</div>
          </div>
          <select v-model="cfg.atmosMode" class="cl-select" aria-label="Dolby Atmos routing">
            <option v-for="m in atmosModes" :key="m.value" :value="m.value">{{ m.label }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Audio pipeline</div>
            <div class="st-desc">{{ pipelineDesc }}</div>
          </div>
          <select v-model="currentPipelineMode" class="cl-select" aria-label="Audio pipeline mode">
            <option v-for="m in pipelineModes" :key="m.value" :value="m.value">{{ m.label }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Output</div>
            <div class="st-desc">{{ outputDesc }}</div>
            <div v-if="state.outputBusy" class="st-desc cl-error">
              The device is held by another app in exclusive mode, so lossless plays through Cider's audio pipeline.
            </div>
          </div>
          <select
            :value="outputMode"
            class="cl-select"
            aria-label="Output"
            @change="setOutputMode(($event.target as HTMLSelectElement).value as OutputChoice)"
          >
            <option v-for="m in outputModes" :key="m.value" :value="m.value">{{ m.label }}</option>
          </select>
        </div>
        <div v-if="picksDevice" class="st-tile">
          <div class="st-text">
            <div class="st-title">{{ outputMode === "asio" ? "ASIO driver" : "Output device" }}</div>
            <div class="st-desc">Applies to direct playback. Cider's audio pipeline uses Cider's own output.</div>
          </div>
          <select v-model="cfg.outputDevice" class="cl-select" aria-label="Output device">
            <option value="">{{ outputMode === "asio" ? "First installed driver" : "Default device" }}</option>
            <option v-for="d in deviceChoices" :key="d.id" :value="d.id">{{ d.name || d.id }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Cider audio features</div>
            <div class="st-desc">Listening Mode, Sing, Automix, Crossfade and Equalizer. Audio Lab alone doesn't leave direct output.</div>
          </div>
          <span class="st-value">{{ ciderFeaturesSummary }}</span>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Volume and Sound Check</div>
            <div class="st-desc">Follows Cider's volume and Sound Check settings.</div>
          </div>
          <span class="st-value">{{ normalization }}</span>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Storefront</div>
            <div class="st-desc">Taken from your Cider account.</div>
          </div>
          <span class="st-value">{{ ciderStorefront()?.toUpperCase() ?? state.engineSettings?.storefront.toUpperCase() }}</span>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Quality badge</div>
            <div class="st-desc">Show Lossless, Hi-Res or AAC next to Cider's other badges.</div>
          </div>
          <StSwitch v-model="cfg.showQualityBadge" label="Quality badge" />
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Show bit depth and sample rate</div>
            <div class="st-desc">Adds e.g. 24/44.1 to the badge for lossless tracks.</div>
          </div>
          <StSwitch
            label="Show bit depth and sample rate"
            :model-value="cfg.showFormatInfo !== false"
            :disabled="!cfg.showQualityBadge"
            @update:model-value="cfg.showFormatInfo = $event"
          />
        </div>
      </div>

      <div class="st-head">Downloads</div>
      <div class="st-group">
        <div class="st-tile cl-tile--stack">
          <div class="st-text">
            <div class="st-title">Download folder</div>
            <div class="st-desc">Organized as Artist / Album / Track, with .lrc lyrics beside each file.</div>
          </div>
          <div class="cl-inline">
            <input
              ref="downloadDirRef"
              v-model="downloadDirInput"
              class="cl-input cl-input--grow"
              type="text"
              spellcheck="false"
              placeholder="~/Music/CiderLossless"
              :disabled="!state.engineSettings || busy"
              @keydown.enter.prevent="saveDownloadDir"
            />
            <button v-if="downloadDirDirty" class="cl-btn cl-btn--primary" :disabled="busy" @click="saveDownloadDir">
              Save
            </button>
            <button class="cl-btn" :disabled="!state.engineSettings || busy" @click="browseDownloadDir">Browse…</button>
            <button class="cl-btn" :disabled="!state.engineSettings || busy" @click="openDownloadDir">Open</button>
          </div>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Audio format</div>
            <div class="st-desc">Store downloaded lossless tracks as compressed FLAC or uncompressed WAV.</div>
          </div>
          <select
            class="cl-select"
            aria-label="Download audio format"
            :value="state.engineSettings?.download_format ?? 'flac'"
            :disabled="!state.engineSettings || busy"
            @change="setDownloadSetting({ download_format: ($event.target as HTMLSelectElement).value })"
          >
            <option value="flac">FLAC (Lossless compressed)</option>
            <option value="wav">WAV (Uncompressed PCM)</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">FLAC compression level</div>
            <div class="st-desc">0 is fastest; 8 gives the smallest files (same lossless audio).</div>
          </div>
          <select
            class="cl-select"
            aria-label="FLAC compression level"
            :value="state.engineSettings?.flac_compression_level ?? 5"
            :disabled="!state.engineSettings || busy || state.engineSettings.download_format === 'wav'"
            @change="setDownloadSetting({ flac_compression_level: Number(($event.target as HTMLSelectElement).value) })"
          >
            <option v-for="lvl in flacLevels" :key="lvl.value" :value="lvl.value">{{ lvl.label }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Encode FLAC with FFmpeg</div>
            <div class="st-desc">
              {{
                state.engineSettings?.ffmpeg_available === false
                  ? state.engineSettings?.ffmpeg_downloadable
                    ? "FFmpeg is not installed, so the built-in encoder is used. Download FFmpeg (about 120 MB) for smaller files and to download Hi-Res tracks above 96 kHz as FLAC."
                    : "FFmpeg was not found, so the built-in encoder is used. Install ffmpeg for smaller files and to download Hi-Res tracks above 96 kHz as FLAC."
                  : "On by default: fixes oversized FLAC files from the built-in encoder and compresses better. Hi-Res tracks above 96 kHz always use FFmpeg."
              }}
            </div>
          </div>
          <button
            v-if="state.engineSettings?.ffmpeg_available === false && state.engineSettings?.ffmpeg_downloadable"
            class="cl-btn cl-btn--primary"
            :disabled="busy || state.engineSettings.ffmpeg_fetch?.state === 'running'"
            @click="downloadFfmpeg"
          >
            {{ state.engineSettings.ffmpeg_fetch?.state === "running" ? "Downloading…" : "Download FFmpeg" }}
          </button>
          <StSwitch
            v-else
            label="Encode FLAC with FFmpeg"
            :model-value="(state.engineSettings?.use_ffmpeg_for_flac ?? true) && state.engineSettings?.ffmpeg_available !== false"
            :disabled="!state.engineSettings || busy || state.engineSettings.download_format === 'wav' || state.engineSettings.ffmpeg_available === false"
            @update:model-value="setDownloadSetting({ use_ffmpeg_for_flac: $event })"
          />
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Parallel downloads</div>
            <div class="st-desc">How many tracks download at the same time.</div>
          </div>
          <select
            class="cl-select"
            aria-label="Parallel downloads"
            :value="state.engineSettings?.max_parallel_downloads ?? 3"
            :disabled="!state.engineSettings || busy"
            @change="setDownloadSetting({ max_parallel_downloads: Number(($event.target as HTMLSelectElement).value) })"
          >
            <option v-for="n in MAX_PARALLEL_DOWNLOADS" :key="n" :value="n">{{ n === 1 ? "1 (one at a time)" : n }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Download lyrics</div>
            <div class="st-desc">Save synced .lrc lyrics beside each track and embed them in audio tags.</div>
          </div>
          <StSwitch
            label="Download lyrics"
            :model-value="state.engineSettings?.download_lyrics ?? true"
            :disabled="!state.engineSettings || busy"
            @update:model-value="setDownloadSetting({ download_lyrics: $event })"
          />
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Playlist auto-sync</div>
            <div class="st-desc">How often synced playlists check for added or removed songs.</div>
          </div>
          <select
            class="cl-select"
            aria-label="Playlist auto-sync interval"
            :value="state.engineSettings?.playlist_sync_interval_mins ?? 15"
            :disabled="!state.engineSettings || busy"
            @change="setDownloadSetting({ playlist_sync_interval_mins: Number(($event.target as HTMLSelectElement).value) })"
          >
            <option v-for="opt in syncIntervals" :key="opt.value" :value="opt.value">{{ opt.label }}</option>
          </select>
        </div>
        <div class="st-tile cl-tile--accent">
          <div class="st-text">
            <div class="st-title">Download entire library</div>
            <div class="st-desc">
              {{
                libraryScanMsg ||
                state.downloads.scan_message ||
                (state.downloads.total
                  ? `${state.downloads.completed}/${state.downloads.total} completed (${state.downloads.queued} queued)`
                  : "Queue every Apple Music song in your library for offline FLAC/WAV download.")
              }}
            </div>
          </div>
          <div class="cl-inline">
            <button class="cl-btn" :disabled="!state.connected" @click="openDownloads">
              {{ state.downloads.queued || state.downloads.active ? `Downloads (${state.downloads.queued + (state.downloads.active ? 1 : 0)})` : "Downloads…" }}
            </button>
            <button
              class="cl-btn cl-btn--primary"
              :disabled="!state.connected || !state.drm.fairplay_ready || busy || state.downloads.state === 'scanning'"
              @click="startLibraryDownload"
            >
              {{ state.downloads.state === "scanning" || libraryScanMsg ? "Scanning…" : "Download Entire Library" }}
            </button>
          </div>
        </div>
      </div>

      <div class="st-head">Word-by-word lyrics</div>
      <div class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Sync downloads</div>
            <div class="st-desc">{{ lyricSyncDesc }}</div>
          </div>
          <button
            v-if="!state.engineSettings?.soloveyko_available"
            class="cl-btn"
            :disabled="!state.engineSettings"
            @click="openExternal('https://github.com/mrquantumoff/soloveyko')"
          >
            Get Soloveyko
          </button>
          <button v-else-if="syncingLyrics" class="cl-btn" :disabled="busy" @click="cancelLyricSync">Stop</button>
          <button v-else class="cl-btn" :disabled="busy || !unsyncedDownloads" @click="syncDownloadedLyrics">
            Sync
          </button>
        </div>
        <template v-if="lyricModels?.aligners.length">
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Timing model</div>
              <div class="st-desc">Listens to the song and times each word. Download other models in Soloveyko.</div>
            </div>
            <select
              class="cl-select"
              aria-label="Timing model"
              :value="chosenAligners[0]?.id ?? ''"
              :disabled="busy"
              @change="setMainAligner(($event.target as HTMLSelectElement).value)"
            >
              <option value="">Automatic ({{ lyricModels.aligners[0].name }})</option>
              <option v-for="m in lyricModels.aligners" :key="m.id" :value="m.id">{{ m.name }}</option>
            </select>
          </div>
          <div v-if="lyricModels.aligners.length > 1" class="st-tile cl-tile--stack">
            <div class="st-text">
              <div class="st-title">Second opinions</div>
              <div class="st-desc">
                Also ask these models and settle on the middle time. Two of them give the best timing, and each one makes a song
                take longer. Needs Soloveyko 0.9 or newer.
              </div>
            </div>
            <div class="cl-inline">
              <button
                v-for="m in secondOpinions"
                :key="m.id"
                class="cl-btn"
                :class="{ 'cl-btn--primary': m.asked }"
                :aria-pressed="m.asked"
                :disabled="busy"
                @click="toggleSecondOpinion(m.id)"
              >
                {{ m.name }}
              </button>
            </div>
          </div>
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Vocal separation</div>
              <div class="st-desc">Takes the music away before the words are timed. Without it, the timing model hears the full song.</div>
            </div>
            <select
              class="cl-select"
              aria-label="Vocal separation"
              :value="chosenSeparator"
              :disabled="busy"
              @change="setDownloadSetting({ lyrics_separator: ($event.target as HTMLSelectElement).value })"
            >
              <option value="">Automatic ({{ lyricModels.separators[0]?.name ?? "none downloaded" }})</option>
              <option value="none">Off</option>
              <option v-for="m in lyricModels.separators" :key="m.id" :value="m.id">{{ m.name }}</option>
            </select>
          </div>
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Identify rappers automatically</div>
              <div class="st-desc">{{ identifyDesc }}</div>
            </div>
            <StSwitch
              label="Identify rappers automatically"
              :model-value="state.engineSettings?.lyrics_singers ?? false"
              :disabled="busy || lyricModels.singers !== 'ready'"
              @update:model-value="setDownloadSetting({ lyrics_singers: $event })"
            />
          </div>
        </template>
      </div>

      <div class="st-head">Cache</div>
      <div class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Maximum size</div>
            <div class="st-desc">Decrypted songs are kept so replays start instantly.</div>
          </div>
          <select
            class="cl-select"
            aria-label="Maximum cache size"
            :value="state.engineSettings?.max_cache_mb ?? 2048"
            :disabled="!state.engineSettings || busy"
            @change="setEngine({ max_cache_mb: Number(($event.target as HTMLSelectElement).value) })"
          >
            <option v-for="mb in cacheSizes" :key="mb" :value="mb">{{ formatBytes(mb * 1024 * 1024) }}</option>
          </select>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">{{ cache ? `${cache.tracks} songs` : "Cached songs" }}</div>
            <div class="st-desc">{{ cache ? `${formatBytes(cache.bytes)} used` : "Unavailable while the engine is offline" }}</div>
          </div>
          <button class="cl-btn" :disabled="busy || !cache?.tracks" @click="clearCache">Clear</button>
        </div>
      </div>

      <div class="st-head">Advanced</div>
      <div class="st-group">
        <label class="st-tile">
          <div class="st-text"><div class="st-title">Engine address</div></div>
          <input v-model.lazy="cfg.engineUrl" class="cl-input" type="url" spellcheck="false" />
        </label>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Diagnostics</div>
            <div class="st-desc">
              Copies versions, settings, audio devices and recent log lines to paste into a bug report. Your Apple ID and sign-in
              tokens are left out; the IDs of recently played songs are included.
            </div>
          </div>
          <button class="cl-btn" :disabled="busy" @click="copyReport">{{ copiedReport ? "Copied" : "Copy" }}</button>
        </div>
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Update notifications</div>
            <div class="st-desc">Tell me when a new version of Cider Lossless is out.</div>
          </div>
          <StSwitch v-model="cfg.checkForUpdates" label="Update notifications" />
        </div>
      </div>

      <p v-if="error" class="st-foot cl-error">{{ error }}</p>
      <p v-else-if="message" class="st-foot">{{ message }}</p>
    </div>
  </div>
</template>
