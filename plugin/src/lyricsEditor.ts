import { watch } from "vue";
import { ciderStorefront, currentTrackInfo, findCatalogSong, notify } from "./cider";
import type { EngineClient } from "./engineClient";
import { lyricStageText } from "./lyricSync";
import { losslessState } from "./state";

// A "Sync with Soloveyko" button in the toolbar of Cider's lyrics editor. The editor is a window of
// its own that runs in Cider's page and keeps its state to itself, so the button works like a user:
// it reads the song from the header and the draft from the TTML tab, and drops the result on the
// window as a file. Cider then checks it and asks before it replaces unsaved changes.

const BTN = "clossless-sync-draft";
const LABEL = "Sync with Soloveyko";
const ICON =
  '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true"><path d="M4 10v4M8 6v12M12 3v18M16 7v10M20 10v4"/></svg>';

interface EditorSong {
  title: string;
  artist: string;
  album: string;
}

/** The song in the editor's header, or null while none is picked. */
function editorSong(doc: Document): EditorSong | null {
  const name = doc.querySelector(".upl__track-name");
  const artist = name?.querySelector(".upl__track-artist");
  const title = name?.firstChild?.textContent?.trim();
  if (!title || !artist) return null;
  return {
    title,
    artist: (artist.textContent ?? "").replace(/^\s*·\s*/, "").trim(),
    album: doc.querySelector(".upl__track-sub")?.textContent?.trim() ?? "",
  };
}

const sameSong = (a: EditorSong | null, b: EditorSong | null) => a?.title === b?.title && a?.artist === b?.artist;

/** The header has no song ID, so it comes from the playing song, a saved draft or a search. */
async function songId(song: EditorSong): Promise<string | null> {
  const playing = currentTrackInfo();
  if (playing && playing.title === song.title && playing.artist === song.artist) return playing.trackId;
  try {
    const drafts = Object.values<any>(JSON.parse(localStorage.getItem("cider.lyrics.drafts") ?? "{}"));
    const draft = drafts.find((d) => d?.track?.name === song.title && d.track.artistName === song.artist);
    if (/^\d+$/.test(draft?.track.id)) return draft.track.id;
  } catch {
    // Search instead.
  }
  return (await findCatalogSong(song.title, song.artist, song.album))?.track_id ?? null;
}

/** The draft's TTML, from the code editor in the TTML tab. */
async function readDraft(doc: Document): Promise<string> {
  const tabs = [...doc.querySelectorAll<HTMLElement>(".lae__tab")];
  const active = tabs.find((t) => t.classList.contains("active"));
  const code = tabs[tabs.length - 1];
  if (code !== active) code?.click();
  try {
    for (let i = 0; i < 100; i++) {
      const content: any = doc.querySelector(".lae__view .cm-content");
      const view = content?.cmTile?.view ?? content?.cmView?.view;
      if (view) return view.state.doc.toString();
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    throw new Error("Could not read the lyrics in the editor");
  } finally {
    if (code !== active) active?.click();
  }
}

function openInEditor(win: Window, ttml: string) {
  const files = new DataTransfer();
  files.items.add(new File([ttml], "soloveyko.ttml", { type: "application/ttml+xml" }));
  win.dispatchEvent(new DragEvent("drop", { dataTransfer: files, cancelable: true }));
}

async function syncDraft(win: Window, engine: EngineClient) {
  const song = editorSong(win.document);
  if (!song) throw new Error("Pick a song first");
  const ttml = await readDraft(win.document);
  const track_id = await songId(song);
  if (!track_id) throw new Error("Could not find this song on Apple Music");
  const timed = await engine.syncDraftLyrics({ ...song, track_id, storefront: ciderStorefront() ?? undefined, ttml });
  if (win.closed) return;
  if (!sameSong(song, editorSong(win.document))) throw new Error(`The editor no longer shows ${song.title}`);
  openInEditor(win, timed);
}

function addButton(win: Window, engine: EngineClient) {
  const doc = win.document;
  let busy = false;

  const render = () => {
    const button = doc.querySelector<HTMLButtonElement>(`.${BTN}`);
    const label = button?.querySelector(".lae-action__label");
    if (!button || !label) return;
    const stage = busy ? lyricStageText() : null;
    const text = busy ? `Syncing${stage ? `: ${stage}` : "…"}` : LABEL;
    if (label.textContent !== text) label.textContent = text;
    button.disabled = busy || !editorSong(doc);
  };

  const run = async () => {
    if (busy) return;
    busy = true;
    render();
    try {
      await syncDraft(win, engine);
    } catch (e: any) {
      notify("Could not sync lyrics", e?.message ?? String(e));
    } finally {
      busy = false;
      if (!win.closed) render();
    }
  };

  const update = () => {
    const existing = doc.querySelector(`.${BTN}`);
    if (losslessState.engineSettings?.soloveyko_available !== true) return existing?.remove();
    const open = doc.querySelector('.lae-action [data-icon-name="folder-opened"]')?.closest<HTMLElement>(".lae-action");
    if (open && !existing) {
      // A copy carries the attributes Cider's scoped styles need.
      const button = open.cloneNode(true) as HTMLButtonElement;
      button.classList.add(BTN);
      button.title = "Time these lyrics word by word with Soloveyko";
      button.querySelector("svg")!.outerHTML = ICON;
      button.addEventListener("click", run);
      open.after(button);
    }
    render();
  };

  const observer = new MutationObserver(update);
  observer.observe(doc.body, { childList: true, subtree: true, characterData: true });
  const stop = watch(() => [losslessState.lyricSync, losslessState.engineSettings], update);
  win.addEventListener("pagehide", () => {
    observer.disconnect();
    stop();
  });
  update();
}

/** Adds the button to every lyrics editor Cider opens from now on. */
export function watchLyricsEditor(engine: EngineClient) {
  const open = window.open;
  window.open = function (...args: Parameters<typeof window.open>) {
    const win = open.apply(window, args);
    // Cider's own windows are blank pages with their options after the "#".
    if (win && /^about:blank#.*[?&]title=Lyrics(\+|%20)Editor(&|$)/.test(String(args[0]))) {
      // Cider writes the page right after this returns.
      setTimeout(() => !win.closed && addButton(win, engine));
    }
    return win;
  };
}
