import { watch } from "vue";
import {
  ciderLyrics,
  currentAudioLocale,
  ciderStorefront,
  currentTrackInfo,
  onCiderLyrics,
  showTimedLyrics,
  type CiderLyricLine,
  type CiderLyricWord,
} from "./cider";
import type { EngineClient } from "./engineClient";
import { getPluginRuntime } from "./runtime";
import { losslessState } from "./state";

// Soloveyko times lyrics word by word that only exist as plain text or line by line; the engine runs
// it and keeps the TTML. Here that TTML replaces such lyrics in Cider. Word-by-word lyrics Cider
// found are left alone, unless only Soloveyko's say which of two singers performs each line.

/** Cider marks instrumental breaks of at least this long with a line of their own. */
const BREAK_SEC = 5;

const STAGES: Record<string, string> = {
  preparing: "getting the audio",
  "loading-model": "loading models",
  decoding: "reading the audio",
  separating: "separating the vocals",
  analyzing: "listening",
  aligning: "timing words",
  identifying: "telling the voices apart",
};

function seconds(el: Element, name: string): number | null {
  const parts = el.getAttribute(name)?.split(":").map(Number);
  if (!parts?.length || parts.some((n) => !Number.isFinite(n))) return null;
  return parts.reduce((total, n) => total * 60 + n, 0);
}

function isBackground(el: Element): boolean {
  return el.getAttribute("ttm:role") === "x-bg";
}

/** The words directly inside `el`. Spans with no space between them are syllables of one word. */
function readWords(el: Element, lineStart: number, lineEnd: number): CiderLyricWord[] {
  const spans: { text: string; start: number | null; end: number | null; joined: boolean }[] = [];
  let joined = false;
  for (const node of el.childNodes) {
    if (node.nodeType === Node.TEXT_NODE) {
      if (node.textContent) joined = false;
    } else if (node.nodeType === Node.ELEMENT_NODE && !isBackground(node as Element)) {
      const span = node as Element;
      spans.push({ text: span.textContent ?? "", start: seconds(span, "begin"), end: seconds(span, "end"), joined });
      joined = true;
    }
  }

  const words: CiderLyricWord[] = [];
  let last = lineStart;
  spans.forEach((s, i) => {
    // Words Soloveyko couldn't place, such as censored ones, fill the gap they are in.
    const next = spans.slice(i + 1).find((n) => n.start !== null)?.start ?? lineEnd;
    const start = s.start ?? last;
    const end = s.end ?? Math.max(start, next);
    last = end;
    const part: CiderLyricWord = { text: s.text, start, end, words: [], empty: false };
    const word = words[words.length - 1];
    if (!s.joined || !word) {
      words.push(part);
      return;
    }
    if (!word.words.length) word.words.push({ ...part, text: word.text, start: word.start, end: word.end });
    word.words.push(part);
    word.text += part.text;
    word.end = part.end;
  });
  return words;
}

/** Turns Soloveyko's TTML into the lyric lines Cider displays. */
export function parseTimedLyrics(ttml: string): { lines: CiderLyricLine[]; language: string | null } | null {
  const doc = new DOMParser().parseFromString(ttml, "text/xml");
  if (doc.getElementsByTagName("parsererror").length) return null;
  const lines: CiderLyricLine[] = [];
  let last = 0;
  for (const p of doc.getElementsByTagName("p")) {
    const start = seconds(p, "begin") ?? last;
    const end = Math.max(start, seconds(p, "end") ?? start);
    if (start - last >= BREAK_SEC) lines.push({ start: last, end: start - 0.01, text: "", words: [], empty: true });
    last = Math.max(last, end);

    const isDuet = p.getAttribute("ttm:agent") === "v2";
    const parts = [
      { el: p as Element, background: false },
      ...[...p.children].filter(isBackground).map((el) => ({ el, background: true })),
    ];
    for (const { el, background } of parts) {
      const words = readWords(el, start, end);
      if (!words.length) continue;
      const text = words.map((w) => w.text).join(" ");
      lines.push({ start, end, text, words, empty: false, isBackground: background, isDuet });
    }
  }
  if (!lines.some((l) => l.words.length)) return null;
  const language = doc.documentElement.getAttribute("xml:lang");
  return { lines, language: language && language !== "und" ? language : null };
}

/** What Soloveyko is doing right now, such as "timing words 40%". */
export function lyricStageText(): string | null {
  const { current } = losslessState.lyricSync;
  if (!current) return null;
  const progress = current.progress ? ` ${Math.round(current.progress * 100)}%` : "";
  return (STAGES[current.stage] ?? current.stage) + progress;
}

/** One line on what Soloveyko is doing, or null when it is idle and has nothing to report. */
export function lyricSyncText(): string | null {
  const { current, remaining, synced, failed, failures } = losslessState.lyricSync;
  if (remaining) {
    const song = current ? `Syncing lyrics of ${current.title || "a song"}: ${lyricStageText()}` : "Syncing lyrics…";
    return remaining > 1 ? `${song} (${remaining} songs left)` : song;
  }
  if (!synced && !failed) return null;
  const done = synced ? `Synced lyrics of ${synced} ${synced === 1 ? "song" : "songs"}.` : "";
  const problem = failed ? `${failed} failed${failures[0] ? `: ${failures[0].error}` : ""}` : "";
  return [done, problem].filter(Boolean).join(" ");
}

/**
 * Has Soloveyko time the lyrics of the song that is playing. With `singers`, it also marks which of two
 * rappers or singers performs each line.
 */
export async function syncCurrentLyrics({ singers = false } = {}): Promise<void> {
  const engine = getPluginRuntime()?.engine;
  const track = currentTrackInfo();
  if (!engine || !track) throw new Error("No Apple Music catalog song is playing");
  const shown = ciderLyrics(track.trackId);
  if (shown?.wordTimed && !singers) throw new Error("Cider already has word-by-word lyrics for this song");
  if (shown?.duet && singers) throw new Error("These lyrics already show who performs each line");
  await engine.syncLyrics({
    track_id: track.trackId,
    title: track.title,
    artist: track.artist,
    album: track.album,
    storefront: ciderStorefront() ?? undefined,
    lyrics: shown?.text || undefined,
    lrc: shown?.lrc || undefined,
    timed_ttml: (shown?.wordTimed && shown.ttml) || undefined,
    singers,
  });
}

export class LyricSync {
  constructor(private readonly engine: EngineClient) {}

  start() {
    onCiderLyrics((songId, preference) => this.show(songId, preference));
    watch(
      () => losslessState.lyricSync.last_synced,
      (songId) => {
        // Lyrics Cider hasn't looked up yet are handled when it does.
        if (songId) this.show(songId, ciderLyrics(songId)?.preference ?? "auto");
      }
    );
  }

  private async show(songId: string, preference: string) {
    const ttml = await this.engine.syncedLyrics(songId).catch(() => null);
    const lyrics = ttml && parseTimedLyrics(ttml);
    if (!lyrics) return;
    const shown = ciderLyrics(songId);
    if (shown?.wordTimed && (shown.duet || !lyrics.lines.some((l) => l.isDuet))) return;
    const language = lyrics.language ?? currentAudioLocale(songId);
    showTimedLyrics(songId, preference, { ttml, lines: lyrics.lines, language, credit: "Soloveyko" });
  }
}
