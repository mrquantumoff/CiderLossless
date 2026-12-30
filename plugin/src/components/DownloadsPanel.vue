<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { closeModalOf } from "../modal";
import { currentTrackInfo, fetchLibraryPlaylistsViaCider } from "../cider";
import {
  downloadCurrentAlbum,
  downloadCurrentTrack,
  downloadEntireLibrary,
  toggleSyncedPlaylist,
} from "../downloadActions";
import { getPluginRuntime } from "../runtime";
import { friendlyDownloadError } from "../downloadErrors";
import {
  DownloadItemStatus,
  DownloadJobSnapshot,
  formatBytes,
  LibraryPlaylistInfo,
  losslessState,
} from "../state";
import StSwitch from "./StSwitch.vue";

const state = losslessState;
const rt = () => getPluginRuntime();
const engine = () => rt()?.engine;

const root = ref<HTMLElement | null>(null);
const inModal = ref(false);
const busy = ref(false);
const scanStatus = ref("");
const error = ref("");
const items = ref<DownloadJobSnapshot[]>([]);
const totalItems = ref(0);
const filter = ref<"all" | DownloadItemStatus>("all");
const limit = ref(100);
const nowTick = ref(0);
const showPlaylistPicker = ref(false);
const loadingPlaylists = ref(false);
const libraryPlaylists = ref<LibraryPlaylistInfo[]>([]);
let nowTimer: number | null = null;
let listSeq = 0;

const trackNow = computed(() => {
  void state.playback?.track_id;
  void state.quality.label;
  void state.routing.reason;
  void nowTick.value;
  return currentTrackInfo();
});
const canUseEngine = computed(() => state.connected && state.drm.fairplay_ready);
const dl = computed(() => state.downloads);
const sync = computed(() => state.playlistSync);
const syncedIdSet = computed(() => new Set(sync.value.playlists.map((p) => p.id)));

const syncSummaryText = computed(() => {
  if (sync.value.syncing) return sync.value.message || "Syncing playlists…";
  if (!sync.value.playlists.length) {
    return "Automatically downloads new songs in opted-in playlists and deletes removed songs not in any other playlist or your library.";
  }
  const parts: string[] = [];
  if (sync.value.last_synced_at_ms) {
    parts.push(`Last synced ${new Date(sync.value.last_synced_at_ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`);
  }
  if (sync.value.last_added > 0) parts.push(`${sync.value.last_added} queued`);
  if (sync.value.last_removed > 0) parts.push(`${sync.value.last_removed} removed`);
  return parts.length
    ? parts.join(" · ")
    : "Automatically downloads added songs and deletes removed ones not in your library.";
});

const cleanUp = computed(() => state.cleanUp);
const unused = computed(() => cleanUp.value.unused);
const songs = (n: number) => `${n} ${n === 1 ? "song" : "songs"}`;
const unusedSize = computed(() => formatBytes((unused.value?.songs ?? []).reduce((sum, s) => sum + s.bytes, 0)));
const cleanText = computed(() => {
  if (cleanUp.value.running || (sync.value.cleaning && !unused.value)) return "Checking your playlists and library…";
  const found = unused.value;
  if (found) {
    const kept = found.foreign ? ` ${songs(found.foreign)} may be your own, so nothing happens to ${found.foreign === 1 ? "it" : "them"}.` : "";
    return found.songs.length
      ? `${songs(found.songs.length)} (${unusedSize.value}) can be deleted.${kept}`
      : `Every download is in a playlist or your library.${kept}`;
  }
  const at = sync.value.last_cleaned_at_ms;
  const last = at ? ` Last cleaned ${new Date(at).toLocaleDateString()}, ${songs(sync.value.last_cleaned ?? 0)} deleted.` : "";
  return `Finds downloads that are in none of your playlists and not in your library, and lists them before deleting anything.${last}`;
});

const statusBadge = computed(() => {
  if (!state.connected) return "Engine offline";
  if (dl.value.state === "scanning") return "Scanning library…";
  if (dl.value.state === "downloading") {
    const done = dl.value.completed + dl.value.skipped;
    const running = dl.value.active_items?.length ?? 0;
    return `Downloading ${done}/${dl.value.total}${running > 1 ? ` · ${running} at once` : ""}`;
  }
  if (dl.value.state === "paused") return "Paused";
  if (dl.value.total > 0) return `${dl.value.completed}/${dl.value.total} done`;
  return "Idle";
});

const badgeClass = computed(() => {
  if (!state.connected || dl.value.state === "paused") return "cl-badge--warn";
  if (dl.value.state === "downloading" || dl.value.state === "scanning") return "st-badge--accent";
  return "";
});

const overallPct = computed(() => {
  if (dl.value.total <= 0) return 0;
  const done = dl.value.completed + dl.value.skipped + dl.value.failed + dl.value.cancelled;
  const activeFrac = (dl.value.active_items ?? []).reduce((sum, j) => sum + j.progress_pct / 100, 0);
  return Math.min(100, Math.round(((done + activeFrac) / dl.value.total) * 100));
});

const filterTabs = computed(() => {
  const tabs: Array<["all" | DownloadItemStatus, string]> = [
    ["all", `All (${dl.value.total})`],
    ["queued", `Queued (${dl.value.queued})`],
    ["completed", `Done (${dl.value.completed})`],
    ["skipped", `Skipped (${dl.value.skipped})`],
    ["failed", `Failed (${dl.value.failed})`],
  ];
  if (dl.value.cancelled > 0) {
    tabs.push(["cancelled", `Cancelled (${dl.value.cancelled})`]);
  }
  return tabs;
});

const formatSummary = computed(() => {
  const s = state.engineSettings;
  if (!s) return "FLAC";
  const audio =
    s.download_format === "wav" ? "WAV (Uncompressed)" : `FLAC (Level ${s.flac_compression_level})`;
  return s.download_lyrics ? `${audio} · Lyrics (.lrc + tags)` : `${audio} · No lyrics`;
});

async function refreshList() {
  if (!state.connected) return;
  const seq = ++listSeq;
  try {
    const page = await engine()?.listDownloads({
      status: filter.value === "all" ? undefined : filter.value,
      offset: 0,
      limit: limit.value,
    });
    if (page && seq === listSeq) {
      items.value = page.items;
      totalItems.value = page.total_items;
    }
  } catch {
    // ignore transient poll errors
  }
}

async function runAction(fn: () => Promise<unknown>) {
  busy.value = true;
  error.value = "";
  try {
    await fn();
    await refreshList();
  } catch (e: any) {
    error.value = e?.message ?? String(e);
  } finally {
    busy.value = false;
    scanStatus.value = "";
  }
}

const onDownloadSong = () => runAction(() => downloadCurrentTrack());
const onDownloadAlbum = () => runAction(() => downloadCurrentAlbum());
const onDownloadLibrary = () =>
  runAction(() =>
    downloadEntireLibrary((msg) => {
      scanStatus.value = msg;
    })
  );

const onPauseResume = () =>
  runAction(() => (dl.value.paused ? engine()!.resumeDownloads() : engine()!.pauseDownloads()));
const onRetryFailed = () => runAction(() => engine()!.retryFailedDownloads());
const onCancelAll = () => runAction(() => engine()!.cancelAllDownloads());
const onClearFinished = () => runAction(() => engine()!.clearFinishedDownloads());
const onOpenFolder = () => runAction(() => engine()!.openDownloadFolder());
const onCancelItem = (id: string) => runAction(() => engine()!.cancelDownloadItem(id));
const onRetryItem = (id: string) => runAction(() => engine()!.retryFailedDownloads(id));
const onSyncNow = () => runAction(() => engine()!.syncPlaylistsNow());
const onRemoveSyncedPlaylist = (id: string) => runAction(() => engine()!.removeSyncedPlaylist(id));
const onToggleLibraryPlaylist = (pl: LibraryPlaylistInfo) =>
  runAction(() => toggleSyncedPlaylist(pl.id, true, pl.name));

// Not through `runAction`, because these take several seconds and must not block pausing or cancelling downloads.
async function runCleanUp(running: "check" | "delete", fn: () => Promise<void>) {
  Object.assign(state.cleanUp, { running, error: "" });
  try {
    await fn();
  } catch (e: any) {
    state.cleanUp.error = e?.message ?? String(e);
  } finally {
    state.cleanUp.running = null;
  }
}
const onFindUnused = () =>
  runCleanUp("check", async () => {
    state.cleanUp.unused = await engine()!.listUnusedDownloads();
  });
const onDeleteUnused = () =>
  runCleanUp("delete", async () => {
    await engine()!.deleteUnusedDownloads(unused.value!.songs.map((s) => s.id));
    state.cleanUp.unused = null;
  });
const setCleanAutomatically = (clean_downloads: boolean) => runAction(() => engine()!.updateSettings({ clean_downloads }));

async function onTogglePlaylistPicker() {
  showPlaylistPicker.value = !showPlaylistPicker.value;
  if (!showPlaylistPicker.value) return;
  loadingPlaylists.value = true;
  error.value = "";
  try {
    try {
      libraryPlaylists.value = (await engine()?.listLibraryPlaylists()) ?? [];
    } catch {
      libraryPlaylists.value = await fetchLibraryPlaylistsViaCider();
    }
  } catch (e: any) {
    error.value = e?.message ?? String(e);
  } finally {
    loadingPlaylists.value = false;
  }
}

function loadMore() {
  limit.value += 100;
  refreshList();
}

function formatSpec(job: DownloadJobSnapshot): string {
  const parts: string[] = [];
  if (job.format) parts.push(job.format);
  if (job.bit_depth && job.sample_rate) {
    const khz = job.sample_rate / 1000;
    parts.push(`${job.bit_depth}/${Number.isInteger(khz) ? khz : khz.toFixed(1)}`);
  }
  return parts.join(" · ");
}

function statusText(s: DownloadItemStatus): string {
  switch (s) {
    case "queued":
      return "Queued";
    case "downloading":
      return "Downloading";
    case "encoding":
      return "Encoding";
    case "tagging":
      return "Tagging";
    case "completed":
      return "Completed";
    case "skipped":
      return "Skipped";
    case "failed":
      return "Failed";
    case "cancelled":
      return "Cancelled";
  }
}

watch(filter, () => {
  limit.value = 100;
  refreshList();
});

// A string, so the watch fires only when a value changes. An array would be a new object on
// every run, and refreshList() replaces the summary this reads: each response would trigger
// another request, which in turn made refreshList discard every response as stale.
watch(
  () =>
    [
      state.connected,
      dl.value.total,
      dl.value.completed,
      dl.value.skipped,
      dl.value.failed,
      dl.value.cancelled,
      dl.value.queued,
      (dl.value.active_items ?? []).map((j) => `${j.id}:${j.status}`).join(","),
    ].join("|"),
  () => {
    if (filter.value === "cancelled" && dl.value.cancelled === 0) {
      filter.value = "all";
      return;
    }
    refreshList();
  }
);

onMounted(() => {
  inModal.value = !!root.value?.closest("dialog");
  engine()?.refreshInfo().catch(() => {});
  refreshList();
  nowTimer = window.setInterval(() => {
    nowTick.value++;
  }, 1000);
});

onUnmounted(() => {
  if (nowTimer !== null) {
    clearInterval(nowTimer);
    nowTimer = null;
  }
});
</script>

<template>
  <div ref="root" class="cl-ui st-scope" :class="{ 'cl-ui--modal': inModal }" :style="inModal ? 'width: 640px' : ''">
    <header class="cl-head">
      <div class="cl-head-text">
        <div class="cl-title">
          Downloads
          <span class="st-badge" :class="badgeClass">{{ statusBadge }}</span>
        </div>
        <div class="cl-sub">{{ formatSummary }}</div>
      </div>
      <button v-if="inModal" class="cl-close" aria-label="Close" title="Close" @click="closeModalOf(root)">
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <path d="M5 5l14 14M19 5L5 19" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" />
        </svg>
      </button>
    </header>

    <div class="cl-body">
      <div v-if="!canUseEngine" class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">{{ state.connected ? "Sign in required" : "Engine is offline" }}</div>
            <div class="st-desc">
              {{
                state.connected
                  ? "Sign in with your Apple ID in Cider Lossless settings to download lossless tracks."
                  : "Start the Cider Lossless engine before starting downloads."
              }}
            </div>
          </div>
          <button class="cl-btn cl-btn--primary" @click="rt()?.openSettings()">Settings…</button>
        </div>
      </div>

      <template v-else>
        <div class="st-head">Quick Actions</div>
        <div class="st-group">
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Download Current Song</div>
              <div class="st-desc">
                {{ trackNow ? `${trackNow.title}${trackNow.artist ? ` — ${trackNow.artist}` : ""}` : "Play an Apple Music catalog track in Cider first." }}
              </div>
            </div>
            <button class="cl-btn" :disabled="busy || !trackNow" @click="onDownloadSong">Download</button>
          </div>
          <div v-if="trackNow?.albumId" class="st-tile">
            <div class="st-text">
              <div class="st-title">Download Current Album</div>
              <div class="st-desc">{{ trackNow.album || "Current album" }}</div>
            </div>
            <button class="cl-btn" :disabled="busy" @click="onDownloadAlbum">Download Album</button>
          </div>
          <div class="st-tile cl-tile--accent">
            <div class="st-text">
              <div class="st-title">Download Entire Library</div>
              <div class="st-desc">
                {{
                  scanStatus ||
                  dl.scan_message ||
                  "Fetches all Apple Music songs in your library and downloads them with synced lyrics."
                }}
              </div>
            </div>
            <button
              class="cl-btn cl-btn--primary"
              :disabled="busy || dl.state === 'scanning'"
              @click="onDownloadLibrary"
            >
              {{ dl.state === "scanning" || scanStatus ? "Scanning…" : "Download Library" }}
            </button>
          </div>
        </div>

        <div class="st-head">Synced Playlists</div>
        <div class="st-group">
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">
                Auto-Sync Playlists
                <span
                  class="st-badge"
                  :class="sync.syncing ? 'st-badge--accent' : ''"
                >
                  {{ sync.syncing ? "Syncing…" : `${sync.playlists.length} synced` }}
                </span>
              </div>
              <div class="st-desc">{{ syncSummaryText }}</div>
              <div v-if="sync.last_error" class="st-desc cl-error">{{ sync.last_error }}</div>
            </div>
            <div class="cl-inline">
              <button
                v-if="sync.playlists.length > 0"
                class="cl-btn"
                :disabled="busy || sync.syncing"
                @click="onSyncNow"
              >
                {{ sync.syncing ? "Syncing…" : "Sync Now" }}
              </button>
              <button class="cl-btn" :disabled="busy" @click="onTogglePlaylistPicker">
                {{ showPlaylistPicker ? "Done" : "Manage…" }}
              </button>
            </div>
          </div>

          <div v-for="pl in sync.playlists" :key="pl.id" class="st-tile">
            <div class="st-text">
              <div class="st-title">
                {{ pl.name }}
                <span class="st-badge">{{ pl.initialized ? `${pl.track_count} songs` : "Pending" }}</span>
              </div>
              <div v-if="pl.last_error" class="st-desc cl-error">{{ pl.last_error }}</div>
              <div v-else class="st-desc">
                {{ pl.is_library ? "Library playlist" : "Apple Music playlist" }}
              </div>
            </div>
            <button class="cl-btn" :disabled="busy" @click="onRemoveSyncedPlaylist(pl.id)">Stop</button>
          </div>

          <template v-if="showPlaylistPicker">
            <div v-if="loadingPlaylists" class="st-tile">
              <div class="st-text"><div class="st-desc">Loading library playlists…</div></div>
            </div>
            <div v-else-if="!libraryPlaylists.length" class="st-tile">
              <div class="st-text">
                <div class="st-desc">No library playlists found. You can also toggle Sync directly on any playlist page.</div>
              </div>
            </div>
            <div v-for="pl in libraryPlaylists" :key="`pick-${pl.id}`" class="st-tile">
              <div class="st-text">
                <div class="st-title">{{ pl.name }}</div>
              </div>
              <button
                class="cl-btn"
                :class="syncedIdSet.has(pl.id) ? '' : 'cl-btn--primary'"
                :disabled="busy"
                @click="onToggleLibraryPlaylist(pl)"
              >
                {{ syncedIdSet.has(pl.id) ? "Synced ✓" : "Sync" }}
              </button>
            </div>
          </template>
        </div>

        <div class="st-head">Clean Up</div>
        <div class="st-group">
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Songs Not in a Playlist or Your Library</div>
              <div class="st-desc">{{ cleanText }}</div>
              <div v-if="cleanUp.error || sync.clean_error" class="st-desc cl-error">
                {{ cleanUp.error || sync.clean_error }}
              </div>
            </div>
            <div class="cl-inline">
              <button v-if="unused" class="cl-btn" :disabled="!!cleanUp.running" @click="cleanUp.unused = null">
                {{ unused.songs.length ? "Keep Them" : "Done" }}
              </button>
              <button
                v-if="unused?.songs.length"
                class="cl-btn cl-btn--danger"
                :disabled="!!cleanUp.running"
                @click="onDeleteUnused"
              >
                {{ cleanUp.running ? "Deleting…" : `Delete ${songs(unused.songs.length)}` }}
              </button>
              <button v-if="!unused" class="cl-btn" :disabled="!!cleanUp.running || sync.cleaning" @click="onFindUnused">
                {{ cleanUp.running || sync.cleaning ? "Checking…" : "Check…" }}
              </button>
            </div>
          </div>
          <div v-if="unused?.songs.length" class="cl-unused">
            <div v-for="s in unused.songs" :key="s.id" class="st-tile">
              <div class="st-text">
                <div class="st-title">{{ s.title }}</div>
                <div class="st-desc">{{ [s.artist, s.album].filter(Boolean).join(" · ") }}</div>
              </div>
              <span class="st-desc">{{ formatBytes(s.bytes) }}</span>
            </div>
          </div>
          <div class="st-tile">
            <div class="st-text">
              <div class="st-title">Clean Automatically</div>
              <div class="st-desc">
                Deletes these songs once a day, but not ones downloaded in the last day. This includes songs you downloaded
                without adding them to your library, unless you chose a folder for them. If it would delete a large share of
                your downloads, it asks you to check first.
              </div>
            </div>
            <StSwitch
              label="Clean automatically"
              :model-value="state.engineSettings?.clean_downloads ?? false"
              :disabled="busy || !state.engineSettings"
              @update:model-value="setCleanAutomatically"
            />
          </div>
        </div>
      </template>

      <div class="st-head">Destination</div>
      <div class="st-group">
        <div class="st-tile">
          <div class="st-text">
            <div class="st-title">Download Folder</div>
            <div class="st-desc">
              <code>{{ state.engineSettings?.download_dir ?? "Loading…" }}</code>
            </div>
          </div>
          <div class="cl-inline">
            <button class="cl-btn" :disabled="!state.connected || busy" @click="onOpenFolder">Open</button>
            <button class="cl-btn" @click="rt()?.openSettings()">Format &amp; Folder…</button>
          </div>
        </div>
      </div>

      <template v-if="dl.total > 0 || dl.state === 'scanning'">
        <div class="st-head">Progress &amp; Queue</div>
        <div class="st-group">
          <div class="st-tile cl-tile--stack">
            <div class="cl-dl-summary-row">
              <span class="st-title">
                {{ dl.completed }} completed · {{ dl.queued }} queued
                <template v-if="dl.skipped"> · {{ dl.skipped }} skipped</template>
                <template v-if="dl.failed"> · {{ dl.failed }} failed</template>
                <template v-if="dl.cancelled"> · {{ dl.cancelled }} cancelled</template>
              </span>
              <span class="st-value">{{ overallPct }}%</span>
            </div>
            <div class="cl-progress"><div class="cl-progress__bar" :style="{ width: `${overallPct}%` }" /></div>

            <div v-for="job in dl.active_items ?? []" :key="job.id" class="cl-dl-active">
              <div class="cl-dl-summary-row">
                <span class="st-desc">
                  <strong>{{ job.title || job.track_id }}</strong>
                  <template v-if="job.artist"> — {{ job.artist }}</template>
                </span>
                <span class="st-desc">{{ job.stage }} ({{ job.progress_pct }}%)</span>
              </div>
              <div class="cl-progress cl-progress--sub">
                <div class="cl-progress__bar" :style="{ width: `${job.progress_pct}%` }" />
              </div>
              <div v-if="job.total_bytes" class="st-desc">
                {{ formatBytes(job.bytes_downloaded) }} / {{ formatBytes(job.total_bytes) }}
              </div>
            </div>

            <div class="cl-inline">
              <button
                v-if="dl.queued > 0 || dl.active"
                class="cl-btn"
                :disabled="busy"
                @click="onPauseResume"
              >
                {{ dl.paused ? "Resume" : "Pause" }}
              </button>
              <button v-if="dl.failed > 0" class="cl-btn" :disabled="busy" @click="onRetryFailed">
                Retry Failed
              </button>
              <button
                v-if="dl.queued > 0 || dl.active || dl.state === 'scanning'"
                class="cl-btn cl-btn--danger"
                :disabled="busy"
                @click="onCancelAll"
              >
                Cancel All
              </button>
              <button
                v-if="dl.completed + dl.skipped + dl.failed + dl.cancelled > 0"
                class="cl-btn"
                :disabled="busy"
                @click="onClearFinished"
              >
                Clear Finished
              </button>
            </div>
          </div>
        </div>

        <div class="cl-filter-row">
          <button
            v-for="tab in filterTabs"
            :key="tab[0]"
            class="cl-pill"
            :class="{ 'is-active': filter === tab[0] }"
            @click="filter = tab[0]"
          >
            {{ tab[1] }}
          </button>
        </div>

        <div v-if="items.length" class="st-group cl-dl-list">
          <div v-for="item in items" :key="item.id" class="st-tile cl-dl-item">
            <div class="st-text">
              <div class="st-title cl-dl-item-title">
                <span>{{ item.title || `Track ${item.track_id}` }}</span>
                <span
                  class="st-badge"
                  :class="{
                    'st-badge--accent': item.status === 'completed' || item.status === 'downloading' || item.status === 'encoding' || item.status === 'tagging',
                    'cl-badge--warn': item.status === 'failed' || item.status === 'skipped',
                  }"
                >
                  {{ statusText(item.status) }}
                </span>
                <span v-if="formatSpec(item)" class="st-badge">{{ formatSpec(item) }}</span>
                <span v-if="item.lyrics_status === 'downloaded'" class="st-badge">Lyrics</span>
              </div>
              <div class="st-desc">
                {{ [item.artist, item.album].filter(Boolean).join(" · ") || item.stage }}
              </div>
              <div v-if="item.error" class="st-desc cl-error" :title="item.error">
                {{ friendlyDownloadError(item.error) }}
                <span v-if="friendlyDownloadError(item.error) !== item.error" class="cl-error-raw">{{ item.error }}</span>
              </div>
              <div v-else-if="item.status === 'skipped' && item.stage" class="st-desc">{{ item.stage }}</div>
            </div>
            <div class="cl-inline">
              <button
                v-if="item.status === 'queued' || item.status === 'downloading' || item.status === 'encoding' || item.status === 'tagging'"
                class="cl-btn"
                :disabled="busy"
                @click="onCancelItem(item.id)"
              >
                Cancel
              </button>
              <button
                v-else-if="item.status === 'failed' || item.status === 'cancelled'"
                class="cl-btn"
                :disabled="busy"
                @click="onRetryItem(item.id)"
              >
                Retry
              </button>
            </div>
          </div>
          <div v-if="items.length < totalItems" class="st-tile cl-dl-more">
            <button class="cl-btn" @click="loadMore">Load more ({{ items.length }} / {{ totalItems }})</button>
          </div>
        </div>
      </template>

      <p v-if="dl.scan_error" class="st-foot cl-error">{{ dl.scan_error }}</p>
      <p v-if="error" class="st-foot cl-error">{{ error }}</p>
    </div>
  </div>
</template>
