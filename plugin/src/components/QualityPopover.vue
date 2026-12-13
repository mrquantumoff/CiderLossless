<script setup lang="ts">
import { computed } from "vue";
import { formatBitrate, formatSampleRate, losslessState } from "../state";

const state = losslessState;

const sourceLabel = computed(() => {
  switch (state.quality.source) {
    case "lossless":
      return "CiderLossless Engine (Rust + libVLC)";
    case "cider-atmos":
      return "Cider Native (Dolby Atmos)";
    case "cider-aac":
      return "Cider Native (AAC)";
    default:
      return "Idle";
  }
});

const badgeClass = computed(() => {
  if (state.quality.source === "lossless") {
    return state.quality.isHiRes ? "pill-hires" : "pill-lossless";
  }
  if (state.quality.source === "cider-atmos") return "pill-atmos";
  return "pill-muted";
});
</script>

<template>
  <div class="cl-popover">
    <div class="cl-header">
      <span class="cl-title">Cider Lossless</span>
      <span class="cl-pill" :class="badgeClass">{{ state.quality.badgeLabel }}</span>
    </div>

    <div class="cl-status-row">
      <span class="cl-indicator" :class="state.connected ? 'ok' : 'off'"></span>
      <span v-if="state.connected">
        Engine v{{ state.engineVersion || "0.1" }} · FairPlay:
        <strong>{{ state.drm.state.replace("_", " ") }}</strong>
      </span>
      <span v-else>Engine offline — start <code>cider-lossless-engine</code></span>
    </div>

    <div class="cl-grid">
      <div class="cl-cell">
        <div class="cl-label">Playback Source</div>
        <div class="cl-val">{{ sourceLabel }}</div>
      </div>
      <div class="cl-cell">
        <div class="cl-label">Codec</div>
        <div class="cl-val">{{ state.quality.codec || "—" }}</div>
      </div>
      <div class="cl-cell">
        <div class="cl-label">Bitrate</div>
        <div class="cl-val">{{ formatBitrate(state.quality.bitrateKbps) || "—" }}</div>
      </div>
      <div class="cl-cell">
        <div class="cl-label">Sample Rate</div>
        <div class="cl-val">{{ formatSampleRate(state.quality.sampleRateHz) || "—" }}</div>
      </div>
      <div class="cl-cell">
        <div class="cl-label">Bit Depth</div>
        <div class="cl-val">{{ state.quality.bitDepth ? `${state.quality.bitDepth}-bit` : "—" }}</div>
      </div>
      <div class="cl-cell">
        <div class="cl-label">Channels</div>
        <div class="cl-val">{{ state.quality.channels ? `${state.quality.channels} ch` : "—" }}</div>
      </div>
    </div>

    <div class="cl-meta">
      <div><strong>Routing:</strong> {{ state.routing.reason }}</div>
      <div v-if="state.quality.cached"><strong>Cache:</strong> Playing from local ALAC cache</div>
      <div v-if="state.quality.isAppleDigitalMaster"><strong>Master:</strong> Apple Digital Master</div>
      <div v-if="state.lastBridgeError" class="cl-err">
        Fallback reason: {{ state.lastBridgeError }}
      </div>
    </div>
  </div>
</template>

<style scoped>
.cl-popover {
  min-width: 300px;
  max-width: 360px;
  padding: 14px;
  color: #f5f5f7;
  font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif;
  font-size: 12px;
}
.cl-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 10px;
}
.cl-title {
  font-size: 14px;
  font-weight: 700;
}
.cl-pill {
  padding: 2px 8px;
  border-radius: 5px;
  font-size: 10px;
  font-weight: 700;
  letter-spacing: 0.04em;
}
.pill-lossless {
  background: rgba(250, 45, 72, 0.2);
  color: #ff6b81;
  border: 1px solid rgba(250, 45, 72, 0.5);
}
.pill-hires {
  background: rgba(255, 196, 0, 0.22);
  color: #ffd166;
  border: 1px solid rgba(255, 196, 0, 0.55);
}
.pill-atmos {
  background: rgba(56, 189, 248, 0.2);
  color: #7dd3fc;
  border: 1px solid rgba(56, 189, 248, 0.5);
}
.pill-muted {
  background: rgba(255, 255, 255, 0.1);
  color: rgba(255, 255, 255, 0.75);
}
.cl-status-row {
  display: flex;
  align-items: center;
  gap: 7px;
  margin-bottom: 12px;
  font-size: 11px;
  color: rgba(255, 255, 255, 0.8);
}
.cl-indicator {
  width: 8px;
  height: 8px;
  border-radius: 50%;
}
.cl-indicator.ok {
  background: #34d399;
}
.cl-indicator.off {
  background: #f87171;
}
.cl-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 8px;
  margin-bottom: 12px;
}
.cl-cell {
  background: rgba(255, 255, 255, 0.06);
  border-radius: 6px;
  padding: 7px 9px;
}
.cl-label {
  font-size: 10px;
  color: rgba(255, 255, 255, 0.55);
  margin-bottom: 2px;
}
.cl-val {
  font-size: 12px;
  font-weight: 600;
}
.cl-meta {
  font-size: 11px;
  color: rgba(255, 255, 255, 0.75);
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.cl-err {
  color: #fca5a5;
}
</style>
