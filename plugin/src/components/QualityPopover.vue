<script setup lang="ts">
import { computed } from "vue";
import { formatBitrate, formatSampleRate, losslessState } from "../state";
import { getPluginRuntime } from "../runtime";

const state = losslessState;
const q = computed(() => state.quality);

const source = computed(() =>
  q.value.source === "engine"
    ? q.value.cached
      ? "Lossless engine, from cache"
      : "Lossless engine"
    : "Cider"
);

const loudness = computed(() => {
  const n = state.playback?.normalization;
  if (q.value.source !== "engine" || !n) return null;
  if (!n.enabled) return "Off";
  const gain = n.gain_db === null ? "no Sound Check data" : `${n.gain_db > 0 ? "+" : ""}${n.gain_db.toFixed(1)} dB`;
  return `${n.target_lufs} LUFS · ${gain}`;
});

const rows = computed(() =>
  [
    ["Codec", q.value.codec],
    ["Bit depth", q.value.bitDepth ? `${q.value.bitDepth}-bit` : null],
    ["Sample rate", formatSampleRate(q.value.sampleRateHz) || null],
    ["Bitrate", formatBitrate(q.value.bitrateKbps) || null],
    ["Channels", q.value.channels ? (q.value.channels === 2 ? "Stereo" : `${q.value.channels} ch`) : null],
    ["Sound Check", loudness.value],
    ["Playing from", source.value],
  ].filter((r): r is [string, string] => Boolean(r[1]))
);

function openSettings() {
  getPluginRuntime()?.openSettings();
}
</script>

<template>
  <div class="clq">
    <div class="clq-head">
      <span class="clq-label" :class="q.kind">{{ q.label || "Not playing" }}</span>
      <span v-if="q.isAppleDigitalMaster" class="clq-tag">Apple Digital Master</span>
    </div>
    <p v-if="q.detail" class="clq-detail">{{ q.detail }}</p>

    <dl class="clq-grid">
      <template v-for="[k, v] in rows" :key="k">
        <dt>{{ k }}</dt>
        <dd>{{ v }}</dd>
      </template>
    </dl>

    <p class="clq-note">{{ state.routing.reason }}</p>
    <p v-if="state.update" class="clq-note clq-update">Cider Lossless {{ state.update.version }} is available.</p>

    <button class="clq-btn" @click="openSettings">Cider Lossless settings…</button>
  </div>
</template>

<style scoped>
.clq {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 300px;
  padding: 16px;
  color: var(--textDefault, #f5f5f7);
  font-size: 13px;
}
.clq-head {
  display: flex;
  align-items: center;
  gap: 8px;
}
.clq-label {
  font-size: 17px;
  font-weight: 700;
}
.clq-label.hi-res {
  color: #ffcf4d;
}
.clq-tag {
  padding: 2px 8px;
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.1);
  font-size: 11px;
  font-weight: 600;
}
.clq-detail,
.clq-note {
  margin: 0;
  opacity: 0.7;
}
.clq-update {
  color: #ff8a9b;
  opacity: 1;
}
.clq-grid {
  display: grid;
  grid-template-columns: auto 1fr;
  gap: 6px 16px;
  margin: 0;
}
dt {
  opacity: 0.6;
}
dd {
  margin: 0;
  text-align: right;
  font-variant-numeric: tabular-nums;
}
.clq-btn {
  align-self: flex-start;
  padding: 7px 14px;
  border-radius: 8px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: rgba(255, 255, 255, 0.08);
  color: inherit;
  font-weight: 600;
  font-size: 12px;
  cursor: pointer;
}
</style>
