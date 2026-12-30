<script setup lang="ts">
import { onMounted, ref } from "vue";
import { closeModalOf } from "../modal";
import { getPluginRuntime } from "../runtime";
import { useTrackDetails } from "../trackDetails";

const {
  state, q, rows, bitPerfect,
  canDownloadSong, downloadSong, dlBusy, dlStatus, dlError,
  canSyncLyrics, syncLyrics, identifyRappers, lyricStatus,
} = useTrackDetails();

const root = ref<HTMLElement | null>(null);
const inModal = ref(false);
onMounted(() => (inModal.value = !!root.value?.closest("dialog")));

function openSettings() {
  getPluginRuntime()?.openSettings();
}

function openDownloads() {
  getPluginRuntime()?.openDownloads();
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
      <p v-if="lyricStatus" class="st-foot">{{ lyricStatus }}</p>

      <div class="clq-actions">
        <button class="cl-btn" :disabled="!canDownloadSong || dlBusy" @click="downloadSong">
          {{ dlBusy ? "Queueing…" : "Download Song" }}
        </button>
        <button
          v-if="canSyncLyrics"
          class="cl-btn"
          title="Time this song's lyrics to its vocals with Soloveyko"
          @click="syncLyrics()"
        >
          Sync Lyrics
        </button>
        <button v-if="canSyncLyrics" class="cl-btn" title="Mark which of two rappers or singers performs each line, by the sound of their voices. Only for songs with two" @click="identifyRappers">
          Identify Rappers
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
