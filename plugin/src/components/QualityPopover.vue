<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { closeModalOf } from "../modal";
import { currentTrackInfo } from "../cider";
import { downloadCurrentTrack } from "../downloadActions";
import { formatBitrate, formatSampleRate, losslessState } from "../state";
import { getPluginRuntime } from "../runtime";

const state = losslessState;
const q = computed(() => state.quality);

const source = computed(() => {
  if (q.value.source !== "engine") return "Cider";
  if (q.value.localFile) return "Downloaded file";
  return q.value.cached ? "Lossless engine, from cache" : "Lossless engine";
});

const outputText = computed(() => {
  if (q.value.source !== "engine") return null;
  if (state.webAudio.active) {
    const rate = formatSampleRate(state.webAudio.contextSampleRateHz);
    const base = `Cider Audio${rate ? ` · ${rate}` : ""}`;
    return state.webAudio.activeFeatures.length
      ? `${base} (${state.webAudio.activeFeatures.join(", ")})`
      : base;
  }
  const out = state.playback?.output;
  if (!out) return "Direct engine";
  return [out.device, formatSampleRate(out.sample_rate), out.format].filter(Boolean).join(" · ");
});

const bitPerfect = computed<{ ok: boolean; text: string; reasons: string[] } | null>(() => {
  if (q.value.source !== "engine") return null;
  if (state.webAudio.active) {
    const feat = state.webAudio.activeFeatures;
    return {
      ok: false,
      text: "No",
      reasons: [
        feat.length
          ? `Playing through Cider Audio (${feat.join(", ")})`
          : "Playing through Cider Audio",
      ],
    };
  }
  const out = state.playback?.output;
  if (!out) return null;
  if (out.bit_perfect) return { ok: true, text: "Yes", reasons: [] };
  return {
    ok: false,
    text: "No",
    reasons: out.reasons.length ? out.reasons : ["Output is not bit-perfect"],
  };
});

const soundCheck = computed(() => {
  if (q.value.source !== "engine" || state.webAudio.active) return null;
  const cider = state.ciderLoudness;
  if (cider?.enabled) {
    const sign = cider.gainDb > 0 ? "+" : "";
    return `${cider.targetLufs} LUFS · ${sign}${cider.gainDb.toFixed(1)} dB`;
  }
  const norm = state.playback?.normalization;
  if (norm?.enabled) {
    const gain =
      norm.gain_db !== null && norm.gain_db !== undefined
        ? `${norm.gain_db > 0 ? "+" : ""}${norm.gain_db.toFixed(1)} dB`
        : "On";
    return `${norm.target_lufs} LUFS · ${gain}`;
  }
  return null;
});

const rows = computed(() =>
  [
    ["Codec", q.value.codec],
    ["Bit depth", q.value.bitDepth ? `${q.value.bitDepth}-bit` : null],
    ["Sample rate", formatSampleRate(q.value.sampleRateHz) || null],
    ["Bitrate", formatBitrate(q.value.bitrateKbps) || null],
    ["Channels", q.value.channels ? (q.value.channels === 2 ? "Stereo" : `${q.value.channels} ch`) : null],
    ["Sound Check", soundCheck.value],
    ["Output", outputText.value],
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
      <div v-if="rows.length || bitPerfect" class="st-group">
        <div v-if="bitPerfect" class="st-tile clq-row">
          <div class="st-text">
            <div class="st-title">Bit-perfect</div>
            <div v-if="!bitPerfect.ok && bitPerfect.reasons.length" class="st-desc">
              {{ bitPerfect.reasons.join(" · ") }}
            </div>
          </div>
          <span class="st-badge" :class="bitPerfect.ok ? 'clq-bp-ok' : 'cl-badge--warn'">
            {{ bitPerfect.ok ? "Bit-perfect" : "Not bit-perfect" }}
          </span>
        </div>
        <div v-for="[k, v] in rows" :key="k" class="st-tile clq-row">
          <div class="st-text"><div class="st-title">{{ k }}</div></div>
          <span class="st-value clq-value">{{ v }}</span>
        </div>
      </div>

      <p class="st-foot">Audio pipeline, output and effects are in Cider’s volume menu.</p>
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
  text-align: right;
}
.clq-bp-ok {
  background: rgba(52, 199, 89, 0.18);
  color: #34c759;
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
