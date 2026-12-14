<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { closeModalOf } from "../modal";
import { ciderNormalization, currentTrackInfo } from "../cider";
import { downloadCurrentTrack } from "../downloadActions";
import { formatBitrate, formatSampleRate, losslessState } from "../state";
import { getPluginRuntime } from "../runtime";

const state = losslessState;
const q = computed(() => state.quality);

const webAudio = computed(() => (q.value.source === "engine" && state.webAudio.active ? state.webAudio : null));

const source = computed(() => {
  if (q.value.source !== "engine") return "Cider";
  const base = q.value.localFile
    ? "Downloaded file"
    : q.value.cached
    ? "Lossless engine, from cache"
    : "Lossless engine";
  return webAudio.value ? `${base} (via Cider Audio)` : base;
});

const pipeline = computed(() => {
  if (q.value.source !== "engine") return null;
  if (webAudio.value) {
    const rate = formatSampleRate(webAudio.value.contextSampleRateHz);
    return rate ? `Cider Audio (${rate})` : "Cider Audio";
  }
  return "Direct engine";
});

const ciderEffects = computed(() => {
  const wa = webAudio.value;
  if (!wa || wa.activeFeatures.length === 0) return null;
  return wa.activeFeatures.join(" · ");
});

const transition = computed(() => {
  const wa = webAudio.value;
  if (!wa) return null;
  if (wa.transitionMode === "automix") return "Automix active";
  if (wa.transitionMode === "crossfade") return "Crossfade active";
  if (wa.transitionMode === "gapless") return "Gapless handoff";
  if (wa.nextReady) return "Next track preloaded";
  return null;
});

const loudness = computed(() => {
  if (webAudio.value) {
    const n = ciderNormalization();
    return n.enabled ? `${n.targetLufs} LUFS (Cider)` : "Off";
  }
  const c = state.ciderLoudness;
  if (q.value.source === "engine" && c) {
    if (!c.enabled) return "Off";
    return `${c.targetLufs} LUFS · ${c.gainDb > 0 ? "+" : ""}${c.gainDb.toFixed(1)} dB`;
  }
  const n = state.playback?.normalization;
  if (q.value.source !== "engine" || !n) return null;
  if (!n.enabled) return "Off";
  const gain = n.gain_db === null ? "no Sound Check data" : `${n.gain_db > 0 ? "+" : ""}${n.gain_db.toFixed(1)} dB`;
  return `${n.target_lufs} LUFS · ${gain}`;
});

const outputInfo = computed(() =>
  q.value.source === "engine" && !webAudio.value ? state.playback?.output ?? null : null
);
const output = computed(() => {
  const o = outputInfo.value;
  return o ? `${o.device} · ${formatSampleRate(o.sample_rate)}` : null;
});
const bitPerfect = computed(() => {
  if (webAudio.value) {
    const rate = formatSampleRate(webAudio.value.contextSampleRateHz);
    return rate ? `No: Routed through Cider Audio (${rate})` : "No: Routed through Cider Audio";
  }
  const o = outputInfo.value;
  if (!o) return null;
  return o.bit_perfect ? "Yes" : `No: ${o.reasons.join(", ")}`;
});

const rows = computed(() =>
  [
    ["Codec", q.value.codec],
    ["Bit depth", q.value.bitDepth ? `${q.value.bitDepth}-bit` : null],
    ["Sample rate", formatSampleRate(q.value.sampleRateHz) || null],
    ["Bitrate", formatBitrate(q.value.bitrateKbps) || null],
    ["Channels", q.value.channels ? (q.value.channels === 2 ? "Stereo" : `${q.value.channels} ch`) : null],
    ["Pipeline", pipeline.value],
    ["Cider effects", ciderEffects.value],
    ["Transition", transition.value],
    ["Sound Check", loudness.value],
    ["Output", output.value],
    ["Bit-perfect", bitPerfect.value],
    ["Playing from", source.value],
  ].filter((r): r is [string, string] => Boolean(r[1]))
);

const root = ref<HTMLElement | null>(null);
const inModal = ref(false);
const dlBusy = ref(false);
const dlStatus = ref("");
const dlError = ref("");
onMounted(() => (inModal.value = !!root.value?.closest("dialog")));

const canDownloadSong = computed(() => {
  void state.playback?.track_id;
  void state.quality.label;
  void state.routing.reason;
  return state.connected && state.drm.fairplay_ready && !!currentTrackInfo();
});

function openSettings() {
  getPluginRuntime()?.openSettings();
}

function openDownloads() {
  getPluginRuntime()?.openDownloads();
}

async function downloadSong() {
  dlBusy.value = true;
  dlStatus.value = "";
  dlError.value = "";
  try {
    const queued = await downloadCurrentTrack();
    if (queued) dlStatus.value = "Queued for download.";
  } catch (e: any) {
    dlError.value = e?.message ?? String(e);
  } finally {
    dlBusy.value = false;
  }
}
</script>

<template>
  <div ref="root" class="cl-ui st-scope" :class="{ 'cl-ui--modal': inModal }" style="width: 420px">
    <header class="cl-head">
      <div class="cl-head-text">
        <div class="cl-title" :class="{ 'clq-hires': q.kind === 'hi-res' }">
          {{ q.label || "Not playing" }}
          <span v-if="q.isAppleDigitalMaster" class="st-badge">Apple Digital Master</span>
        </div>
        <div v-if="q.detail" class="cl-sub">{{ q.detail }}</div>
      </div>
      <button v-if="inModal" class="cl-close" aria-label="Close" title="Close" @click="closeModalOf(root)">
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <path d="M5 5l14 14M19 5L5 19" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" />
        </svg>
      </button>
    </header>

    <div class="cl-body">
      <div v-if="rows.length" class="st-group">
        <div v-for="[k, v] in rows" :key="k" class="st-tile clq-row">
          <div class="st-text"><div class="st-title">{{ k }}</div></div>
          <span class="st-value clq-value">{{ v }}</span>
        </div>
      </div>

      <p v-if="state.routing.reason" class="st-foot">{{ state.routing.reason }}</p>
      <p v-if="state.update" class="st-foot clq-update">Cider Lossless {{ state.update.version }} is available.</p>
      <p v-if="dlError" class="st-foot cl-error">{{ dlError }}</p>
      <p v-else-if="dlStatus" class="st-foot">{{ dlStatus }}</p>

      <div class="clq-actions">
        <button class="cl-btn" :disabled="!canDownloadSong || dlBusy" @click="downloadSong">
          {{ dlBusy ? "Queueing…" : "Download Song" }}
        </button>
        <button class="cl-btn" @click="openDownloads">Downloads…</button>
        <button class="cl-btn" @click="openSettings">Settings…</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.clq-hires {
  color: #e8b64c;
}
.clq-row {
  min-height: 40px;
}
.clq-value {
  color: var(--st-text);
  font-variant-numeric: tabular-nums;
}
.clq-update {
  color: var(--st-accent);
}
.clq-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  flex-wrap: wrap;
  padding-top: 6px;
}
</style>
