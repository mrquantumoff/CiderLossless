<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import PluginConfig from "../plugin.config";
import { AtmosRoutingMode, CacheUsage, formatBytes, losslessState } from "../state";
import { applyPluginSettings, getPluginRuntime, usePluginConfig } from "../runtime";
import { ciderNormalization, ciderStorefront } from "../cider";
import { checkForUpdate, INSTALL_COMMAND } from "../updates";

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

const cacheSizes = [512, 1024, 2048, 5120, 10240, 20480, 51200];
const atmosModes: { value: AtmosRoutingMode; label: string }[] = [
  { value: "auto", label: "Atmos tracks play in Cider when Dolby Atmos is on (recommended)" },
  { value: "always-cider-when-atmos-on", label: "Everything plays in Cider while Dolby Atmos is on" },
  { value: "force-lossless", label: "Always use the lossless engine" },
  { value: "force-cider", label: "Never use the lossless engine" },
];

const normalization = computed(() => {
  const n = ciderNormalization();
  return n.enabled ? `On, ${n.targetLufs} LUFS (from Cider)` : "Off (from Cider)";
});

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

function setEngine(patch: Record<string, unknown>) {
  run(async () => {
    await engine()?.updateSettings(patch);
    getPluginRuntime()?.bridge.reevaluate();
    await refreshCache();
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

async function copyInstallCommand() {
  await navigator.clipboard.writeText(INSTALL_COMMAND);
  copied.value = true;
  setTimeout(() => (copied.value = false), 1500);
}

watch(
  () => [cfg.atmosMode, cfg.showQualityBadge, cfg.checkForUpdates, cfg.engineUrl],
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
  engine()?.refreshInfo().catch(() => {});
  refreshCache();
  if (cfg.checkForUpdates) checkForUpdate();
});
</script>

<template>
  <div class="cl">
    <header class="cl-head">
      <div>
        <h3>Cider Lossless</h3>
        <p class="cl-muted">
          Plugin {{ PluginConfig.version }}
          <template v-if="state.engineVersion"> · Engine {{ state.engineVersion }}</template>
        </p>
      </div>
      <span class="cl-status" :class="state.connected && state.drm.fairplay_ready ? 'ok' : 'warn'">
        {{ drmLabel }}
      </span>
    </header>

    <div v-if="state.update" class="cl-card cl-update">
      <strong>Version {{ state.update.version }} is available.</strong>
      <span class="cl-muted">Run the installer again to update the engine and this plugin, then restart Cider.</span>
      <div class="cl-row">
        <code class="cl-code">{{ INSTALL_COMMAND }}</code>
        <button class="cl-btn" @click="copyInstallCommand">{{ copied ? "Copied" : "Copy" }}</button>
      </div>
    </div>

    <section class="cl-card">
      <h4>Apple ID</h4>

      <p v-if="!state.connected" class="cl-warn">
        Can't reach the engine at <code>{{ cfg.engineUrl }}</code>. Start it with
        <code>systemctl --user start cider-lossless-engine</code>, or install it with the installer.
      </p>

      <template v-else-if="!state.drm.libs_present">
        <p class="cl-muted">
          Lossless playback needs Apple's FairPlay libraries (about 68 MB, checksum-verified), downloaded once.
        </p>
        <button class="cl-btn primary" :disabled="busy || state.libsFetch.state === 'running'" @click="downloadLibs">
          {{ state.libsFetch.state === "running" ? "Downloading…" : "Download FairPlay libraries" }}
        </button>
        <p v-if="state.libsFetch.state === 'failed'" class="cl-err">{{ state.libsFetch.message }}</p>
      </template>

      <template v-else-if="state.drm.pending_challenge">
        <p>{{ state.drm.pending_challenge.title }}</p>
        <div v-if="state.drm.pending_challenge.buttons.length" class="cl-row">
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
        <form v-else class="cl-row" @submit.prevent="submitCode()">
          <input v-model="code" inputmode="numeric" autocomplete="one-time-code" maxlength="6" placeholder="6-digit code" />
          <button class="cl-btn primary" :disabled="busy || !code.trim()">Verify</button>
        </form>
      </template>

      <template v-else-if="state.drm.fairplay_ready">
        <p>
          Signed in as <strong>{{ state.drm.account_hint || "your Apple ID" }}</strong>.
        </p>
        <button class="cl-btn danger" :disabled="busy" @click="signOut">Sign out</button>
      </template>

      <form v-else class="cl-form" @submit.prevent="signIn">
        <p class="cl-muted">Sign in once with the Apple ID that has your Apple Music subscription.</p>
        <label class="cl-field">
          <span>Email or phone</span>
          <input v-model="username" type="email" autocomplete="username" />
        </label>
        <label class="cl-field">
          <span>Password</span>
          <input v-model="password" type="password" autocomplete="current-password" />
        </label>
        <button class="cl-btn primary" :disabled="busy || state.drm.state === 'signing_in' || !username.trim() || !password">
          {{ state.drm.state === "signing_in" ? "Signing in…" : "Sign in" }}
        </button>
      </form>

      <p v-if="state.drm.last_error && !state.drm.fairplay_ready" class="cl-err">{{ state.drm.last_error }}</p>
    </section>

    <section class="cl-card">
      <h4>Playback</h4>
      <label class="cl-check" :class="{ disabled: !state.engineSettings }">
        <input
          type="checkbox"
          :checked="state.engineSettings?.hi_res ?? true"
          :disabled="!state.engineSettings || busy"
          @change="setEngine({ hi_res: ($event.target as HTMLInputElement).checked })"
        />
        <span>
          Hi-Res Lossless
          <small class="cl-muted">Up to 24-bit / 192 kHz when a track offers it. Off caps at 48 kHz.</small>
        </span>
      </label>
      <label class="cl-field">
        <span>Dolby Atmos</span>
        <select v-model="cfg.atmosMode">
          <option v-for="m in atmosModes" :key="m.value" :value="m.value">{{ m.label }}</option>
        </select>
      </label>
      <div class="cl-kv">
        <span>Volume and Sound Check</span>
        <span class="cl-muted">Follows Cider · {{ normalization }}</span>
      </div>
      <div class="cl-kv">
        <span>Storefront</span>
        <span class="cl-muted">{{ ciderStorefront()?.toUpperCase() ?? state.engineSettings?.storefront.toUpperCase() }} (from Cider)</span>
      </div>
      <label class="cl-check">
        <input v-model="cfg.showQualityBadge" type="checkbox" />
        <span>Show the audio quality badge next to the song title</span>
      </label>
    </section>

    <section class="cl-card">
      <h4>Cache</h4>
      <p class="cl-muted">
        Decrypted songs are kept so replays start instantly.
        <template v-if="cache">{{ cache.tracks }} songs, {{ formatBytes(cache.bytes) }} used.</template>
      </p>
      <div class="cl-row">
        <select
          :value="state.engineSettings?.max_cache_mb ?? 2048"
          :disabled="!state.engineSettings || busy"
          @change="setEngine({ max_cache_mb: Number(($event.target as HTMLSelectElement).value) })"
        >
          <option v-for="mb in cacheSizes" :key="mb" :value="mb">Up to {{ formatBytes(mb * 1024 * 1024) }}</option>
        </select>
        <button class="cl-btn" :disabled="busy || !cache?.tracks" @click="clearCache">Clear cache</button>
      </div>
    </section>

    <section class="cl-card">
      <h4>Advanced</h4>
      <label class="cl-field">
        <span>Engine address</span>
        <input v-model.lazy="cfg.engineUrl" type="url" spellcheck="false" />
      </label>
      <label class="cl-check">
        <input v-model="cfg.checkForUpdates" type="checkbox" />
        <span>Notify me about new versions</span>
      </label>
    </section>

    <p v-if="error" class="cl-err">{{ error }}</p>
    <p v-else-if="message" class="cl-ok">{{ message }}</p>
  </div>
</template>

<style scoped>
.cl {
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding: 16px;
  max-width: 560px;
  max-height: min(80vh, 760px);
  overflow-y: auto;
  color: var(--textDefault, #f5f5f7);
  font-size: 13px;
}
.cl-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
}
h3 {
  margin: 0;
  font-size: 18px;
}
h4 {
  margin: 0;
  font-size: 13px;
  font-weight: 600;
}
p {
  margin: 0;
}
.cl-muted {
  opacity: 0.65;
}
small.cl-muted {
  display: block;
  font-size: 12px;
}
.cl-status {
  padding: 3px 10px;
  border-radius: 999px;
  font-size: 12px;
  font-weight: 600;
  white-space: nowrap;
}
.cl-status.ok {
  background: rgba(52, 199, 89, 0.18);
  color: #6ee7a0;
}
.cl-status.warn {
  background: rgba(255, 204, 0, 0.16);
  color: #ffd75e;
}
.cl-card {
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 14px;
  border-radius: 12px;
  background: rgba(255, 255, 255, 0.05);
  border: 1px solid rgba(255, 255, 255, 0.08);
}
.cl-update {
  border-color: rgba(250, 45, 72, 0.45);
}
.cl-form {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.cl-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
}
input[type="email"],
input[type="password"],
input[type="url"],
input[inputmode],
select {
  padding: 7px 10px;
  border-radius: 8px;
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: rgba(0, 0, 0, 0.3);
  color: inherit;
  font-size: 13px;
}
.cl-check {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  cursor: pointer;
}
.cl-check input {
  margin-top: 2px;
}
.cl-check.disabled {
  opacity: 0.5;
}
.cl-kv {
  display: flex;
  justify-content: space-between;
  gap: 12px;
}
.cl-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.cl-code {
  flex: 1;
  min-width: 0;
  overflow-x: auto;
  white-space: nowrap;
  padding: 6px 8px;
  border-radius: 6px;
  background: rgba(0, 0, 0, 0.35);
  font-size: 11px;
}
.cl-btn {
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
.cl-btn:disabled {
  opacity: 0.5;
  cursor: default;
}
.cl-btn.primary {
  background: #fa2d48;
  border-color: #fa2d48;
  color: #fff;
}
.cl-btn.danger {
  border-color: rgba(255, 69, 58, 0.5);
  color: #ff8a80;
}
.cl-warn {
  color: #ffd75e;
}
.cl-err {
  color: #ff8a80;
}
.cl-ok {
  color: #6ee7a0;
}
</style>
