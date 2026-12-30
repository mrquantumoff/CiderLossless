<script setup lang="ts">
import { computed } from "vue";
import { MODES, setPipelineMode } from "../audioMenu";
import { getPluginRuntime, usePluginConfig } from "../runtime";
import { useTrackDetails } from "../trackDetails";

// `scope` is Cider's build-specific `data-v-*` attribute, which its pill and action styles need.
defineProps<{ scope: Record<string, string> }>();
const emit = defineEmits<{ back: []; leave: [] }>();

const {
  state, q, rows, bitPerfect,
  canDownloadSong, downloadSong, dlBusy, dlStatus, dlError,
  canSyncLyrics, syncLyrics, identifyRappers, lyricStatus,
} = useTrackDetails();
const mode = computed(() => usePluginConfig().audioPipeline ?? "auto");

const notice = computed(() => {
  if (!state.connected) return "Engine not running.";
  if (!state.drm.fairplay_ready) return "Sign in from Settings to play lossless.";
  if (q.value.source === "engine") return "";
  return state.routing.reason && state.routing.reason !== "Idle" ? state.routing.reason : "Not playing lossless.";
});

function openDownloads() {
  emit("leave");
  getPluginRuntime()?.openDownloads();
}
function openSettings() {
  emit("leave");
  getPluginRuntime()?.openSettings();
}
</script>

<template>
  <div class="qm-head">
    <button type="button" class="qm-back" aria-label="Back" @click="emit('back')">
      <svg class="_svg-icon" fill="currentColor" aria-hidden="true" style="width: 14px; height: 14px">
        <use href="#ni-chevron-left" />
      </svg>
    </button>
    <span class="qm-head-title">{{ q.source === "engine" && q.label ? q.label : "Lossless" }}</span>
  </div>

  <div v-if="notice" class="qm-note clossless-qm-note">{{ notice }}</div>
  <template v-if="q.source === 'engine'">
    <div v-if="bitPerfect" class="qm-row clossless-qm-info">
      <span class="qm-row-text">Bit-perfect</span>
      <span class="qm-row-value" :class="{ 'clossless-qm-ok': bitPerfect.ok }">{{ bitPerfect.text }}</span>
    </div>
    <div v-if="bitPerfect?.reasons.length" class="qm-note clossless-qm-note">{{ bitPerfect.reasons.join(" · ") }}</div>
    <div v-if="q.isAppleDigitalMaster" class="qm-note clossless-qm-note">Apple Digital Master</div>
    <div v-for="[k, v] in rows" :key="k" class="qm-row clossless-qm-info">
      <span class="qm-row-text">{{ k }}</span>
      <span class="qm-row-value">{{ v }}</span>
    </div>
  </template>

  <div class="qm-sep"></div>
  <div class="qm-caption">Audio pipeline</div>
  <div class="qm-page" role="radiogroup" aria-label="Audio pipeline">
    <button
      v-for="m in MODES"
      :key="m.value"
      type="button"
      class="qm-row"
      role="radio"
      :aria-checked="m.value === mode"
      :title="m.title"
      @click="setPipelineMode(m.value)"
    >
      <span class="qm-row-lead">
        <svg v-if="m.value === mode" class="_svg-icon" fill="currentColor" aria-hidden="true" style="width: 13px; height: 13px">
          <use href="#ni-check" />
        </svg>
      </span>
      <span class="qm-row-text"><span class="qm-row-name">{{ m.label }}</span></span>
    </button>
  </div>

  <div class="qm-sep"></div>
  <div v-if="state.update" class="qm-note clossless-qm-note">Cider Lossless {{ state.update.version }} is available.</div>
  <div v-if="dlError || dlStatus" class="qm-note clossless-qm-note">{{ dlError || dlStatus }}</div>
  <div v-if="lyricStatus" class="qm-note clossless-qm-note">{{ lyricStatus }}</div>
  <div class="vqm-actions" v-bind="scope">
    <button type="button" class="vqm-pill" v-bind="scope" :disabled="!canDownloadSong || dlBusy" @click="downloadSong">
      {{ dlBusy ? "Queueing…" : "Download" }}
    </button>
    <button
      v-if="canSyncLyrics"
      type="button"
      class="vqm-pill"
      v-bind="scope"
      title="Time this song's lyrics to its vocals with Soloveyko"
      @click="syncLyrics()"
    >
      Sync lyrics
    </button>
    <button
      v-if="canSyncLyrics"
      type="button"
      class="vqm-pill"
      v-bind="scope"
      title="Mark which of two rappers or singers performs each line, by the sound of their voices. Only for songs with two"
      @click="identifyRappers"
    >
      Identify rappers
    </button>
    <button type="button" class="vqm-pill" v-bind="scope" @click="openDownloads">Downloads…</button>
    <button type="button" class="vqm-pill" v-bind="scope" @click="openSettings">Settings…</button>
  </div>
</template>
