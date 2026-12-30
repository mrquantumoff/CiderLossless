import { computed, ref } from "vue";
import { currentTrackInfo } from "./cider";
import { downloadCurrentTrack } from "./downloadActions";
import { lyricSyncText, syncCurrentLyrics } from "./lyricSync";
import { formatBitrate, formatSampleRate, losslessState } from "./state";

/** What the volume menu's Lossless page and the details dialog show about the current track. */
export function useTrackDetails() {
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

  const dlBusy = ref(false);
  const dlStatus = ref("");
  const dlError = ref("");

  const canDownloadSong = computed(() => {
    void state.playback?.track_id;
    void state.quality.label;
    void state.routing.reason;
    return state.connected && state.drm.fairplay_ready && !!currentTrackInfo();
  });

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

  const lyricError = ref("");
  const canSyncLyrics = computed(() => canDownloadSong.value && state.engineSettings?.soloveyko_available === true);
  const lyricStatus = computed(() => lyricError.value || lyricSyncText());

  async function syncLyrics(opts?: { singers?: boolean }) {
    lyricError.value = "";
    try {
      await syncCurrentLyrics(opts);
    } catch (e: any) {
      lyricError.value = e?.message ?? String(e);
    }
  }

  const identifyRappers = () => syncLyrics({ singers: true });

  return { state, q, rows, bitPerfect, canDownloadSong, downloadSong, dlBusy, dlStatus, dlError, canSyncLyrics, syncLyrics, identifyRappers, lyricStatus };
}
