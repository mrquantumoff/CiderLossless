<script setup lang="ts">
import { alsaDevices, loadAlsaDevices } from "../alsaDevices";
import { setAlsaOutput } from "../audioMenu";
import { usePluginConfig } from "../runtime";
import type { OutputDevice } from "../state";

loadAlsaDevices();

function isChosen(d: OutputDevice): boolean {
  const cfg = usePluginConfig();
  return cfg.outputMode === "alsa-exclusive" && (cfg.outputDevice ? cfg.outputDevice === d.id : d.is_default);
}
</script>

<template>
  <template v-if="alsaDevices.length">
    <div class="qm-sep"></div>
    <div class="qm-caption">ALSA exclusive, for lossless songs</div>
    <div class="qm-page" role="radiogroup" aria-label="ALSA exclusive">
      <button
        v-for="d in alsaDevices"
        :key="d.id"
        type="button"
        class="qm-row"
        role="radio"
        :aria-checked="isChosen(d)"
        :title="d.name"
        @click="setAlsaOutput(d.id)"
      >
        <span class="qm-row-lead">
          <svg v-if="isChosen(d)" class="_svg-icon" fill="currentColor" aria-hidden="true" style="width: 13px; height: 13px">
            <use href="#ni-check" />
          </svg>
        </span>
        <span class="qm-row-text"><span class="qm-row-name">{{ d.name }}</span></span>
      </button>
    </div>
    <div class="qm-note clossless-qm-note">
      Bit-perfect at each song's own sample rate. Other apps are silent on the card meanwhile.
    </div>
  </template>
</template>
