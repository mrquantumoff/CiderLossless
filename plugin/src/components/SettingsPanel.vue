<script setup lang="ts">
import { ref } from "vue";
import { saveConfig } from "@ciderapp/pluginkit";
import { AtmosRoutingMode, losslessState } from "../state";
import { getPluginRuntime, usePluginConfig } from "../runtime";

const cfg = usePluginConfig();
const state = losslessState;

const username = ref(state.drm.account_hint ?? "");
const password = ref("");
const challengeAnswer = ref("");
const busy = ref(false);
const message = ref("");

async function onSaveSettings() {
  saveConfig();
  const rt = getPluginRuntime();
  if (rt) {
    rt.engine.setBaseUrl(cfg.engineUrl);
    rt.badge.setEnabled(cfg.showPlayerBadge);
    await rt.bridge.reevaluateCurrentTrack();
  }
  message.value = "Settings saved.";
}

async function onSignIn() {
  const rt = getPluginRuntime();
  if (!rt) return;
  busy.value = true;
  message.value = "";
  try {
    await rt.engine.login(username.value, password.value);
    password.value = "";
    message.value = "Sign-in started. Check for a 2FA code prompt if required.";
  } catch (err: any) {
    message.value = `Sign-in error: ${err?.message ?? err}`;
  } finally {
    busy.value = false;
  }
}

async function onSubmitChallenge(val?: string) {
  const rt = getPluginRuntime();
  if (!rt) return;
  const answer = val ?? challengeAnswer.value;
  if (!answer.trim()) return;
  busy.value = true;
  try {
    await rt.engine.submitChallenge(answer.trim());
    challengeAnswer.value = "";
    message.value = "Verification submitted.";
  } catch (err: any) {
    message.value = `Challenge error: ${err?.message ?? err}`;
  } finally {
    busy.value = false;
  }
}

async function onSignOut() {
  const rt = getPluginRuntime();
  if (!rt) return;
  busy.value = true;
  try {
    await rt.engine.logout();
    message.value = "Signed out of FairPlay session.";
  } catch (err: any) {
    message.value = `Sign-out error: ${err?.message ?? err}`;
  } finally {
    busy.value = false;
  }
}

const atmosModes: { value: AtmosRoutingMode; label: string }[] = [
  { value: "auto", label: "Auto (Atmos tracks -> Cider when Atmos enabled, else Lossless)" },
  { value: "always-cider-when-atmos-on", label: "Always play from Cider whenever Cider Atmos is enabled" },
  { value: "force-lossless", label: "Force Lossless Engine (ignore Cider Atmos)" },
  { value: "force-cider", label: "Bypass Lossless Engine (always play from Cider)" },
];
</script>

<template>
  <div class="cl-settings">
    <h3>Cider Lossless Engine</h3>
    <p class="cl-sub">
      Plays Apple Music ALAC Lossless &amp; Hi-Res (up to 24-bit/192 kHz) through the local Rust
      FairPlay engine, while automatically letting Cider play Dolby Atmos when enabled.
    </p>

    <div class="cl-card">
      <h4>Engine &amp; Routing</h4>

      <label class="cl-field">
        <span>Engine URL</span>
        <input v-model="cfg.engineUrl" type="text" placeholder="http://127.0.0.1:10769" />
      </label>

      <label class="cl-field">
        <span>Storefront</span>
        <input v-model="cfg.storefront" type="text" placeholder="us" />
      </label>

      <label class="cl-field">
        <span>Atmos Routing Behavior</span>
        <select v-model="cfg.atmosMode">
          <option v-for="m in atmosModes" :key="m.value" :value="m.value">
            {{ m.label }}
          </option>
        </select>
      </label>

      <label class="cl-check">
        <input v-model="cfg.hiRes" type="checkbox" />
        <span>Enable Hi-Res Lossless (up to 24-bit / 192 kHz)</span>
      </label>

      <label class="cl-check">
        <input v-model="cfg.showPlayerBadge" type="checkbox" />
        <span>Show live codec &amp; bitrate badge in player bar</span>
      </label>

      <button class="cl-btn primary" @click="onSaveSettings">Save &amp; Apply</button>
    </div>

    <div class="cl-card">
      <h4>FairPlay Account ({{ state.connected ? state.drm.state : "engine offline" }})</h4>

      <div v-if="!state.connected" class="cl-warn">
        Cannot reach engine at <code>{{ cfg.engineUrl }}</code>. Start
        <code>cider-lossless-engine</code> locally first.
      </div>

      <div v-else-if="!state.drm.libs_present" class="cl-warn">
        Android FairPlay libraries are missing. Run
        <code>./scripts/fetch-fairplay-libs.sh</code> in <code>~/git/CiderLossless</code> and
        restart the engine.
      </div>

      <div v-else-if="state.drm.pending_challenge" class="cl-challenge">
        <div class="cl-challenge-title">{{ state.drm.pending_challenge.title }}</div>
        <div v-if="state.drm.pending_challenge.buttons.length > 0" class="cl-btn-row">
          <button
            v-for="(btn, idx) in state.drm.pending_challenge.buttons"
            :key="idx"
            class="cl-btn"
            :disabled="busy"
            @click="onSubmitChallenge(String(idx))"
          >
            {{ btn }}
          </button>
        </div>
        <div v-else class="cl-inline">
          <input
            v-model="challengeAnswer"
            type="text"
            maxlength="6"
            placeholder="6-digit code"
          />
          <button class="cl-btn primary" :disabled="busy" @click="onSubmitChallenge()">
            Verify
          </button>
        </div>
      </div>

      <div v-else-if="state.drm.fairplay_ready" class="cl-ready">
        <div>
          Signed in as <strong>{{ state.drm.account_hint || "Apple ID" }}</strong> — FairPlay ALAC
          decryption is active.
        </div>
        <button class="cl-btn danger" :disabled="busy" @click="onSignOut">Sign Out</button>
      </div>

      <div v-else class="cl-login">
        <label class="cl-field">
          <span>Apple ID Email</span>
          <input v-model="username" type="email" placeholder="you@icloud.com" />
        </label>
        <label class="cl-field">
          <span>Password</span>
          <input v-model="password" type="password" placeholder="Apple ID password" />
        </label>
        <button class="cl-btn primary" :disabled="busy" @click="onSignIn">
          {{ state.drm.state === "signing_in" ? "Signing in..." : "Sign In for Lossless" }}
        </button>
      </div>

      <div v-if="state.drm.last_error" class="cl-err">{{ state.drm.last_error }}</div>
      <div v-if="message" class="cl-msg">{{ message }}</div>
    </div>
  </div>
</template>

<style scoped>
.cl-settings {
  padding: 16px;
  color: #f5f5f7;
  max-width: 620px;
  font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif;
}
.cl-sub {
  font-size: 13px;
  color: rgba(255, 255, 255, 0.72);
  margin-bottom: 16px;
}
.cl-card {
  background: rgba(255, 255, 255, 0.05);
  border: 1px solid rgba(255, 255, 255, 0.1);
  border-radius: 10px;
  padding: 14px;
  margin-bottom: 14px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.cl-card h4 {
  margin: 0 0 4px 0;
  font-size: 14px;
}
.cl-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
}
.cl-field input,
.cl-field select {
  background: rgba(0, 0, 0, 0.35);
  border: 1px solid rgba(255, 255, 255, 0.18);
  border-radius: 6px;
  padding: 7px 10px;
  color: #fff;
  font-size: 13px;
}
.cl-check {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
  cursor: pointer;
}
.cl-btn {
  align-self: flex-start;
  padding: 7px 14px;
  border-radius: 7px;
  border: 1px solid rgba(255, 255, 255, 0.2);
  background: rgba(255, 255, 255, 0.1);
  color: #fff;
  font-weight: 600;
  font-size: 12px;
  cursor: pointer;
}
.cl-btn.primary {
  background: #fa2d48;
  border-color: #fa2d48;
}
.cl-btn.danger {
  background: rgba(239, 68, 68, 0.2);
  border-color: rgba(239, 68, 68, 0.5);
  color: #fca5a5;
}
.cl-inline {
  display: flex;
  gap: 8px;
}
.cl-btn-row {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}
.cl-warn {
  font-size: 12px;
  color: #fcd34d;
}
.cl-ready {
  display: flex;
  flex-direction: column;
  gap: 10px;
  font-size: 13px;
}
.cl-err {
  font-size: 12px;
  color: #fca5a5;
}
.cl-msg {
  font-size: 12px;
  color: #6ee7b7;
}
</style>
