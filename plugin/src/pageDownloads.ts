import { watch } from "vue";
import {
  containerCatalogTrackIds,
  currentContainer,
  fetchContainerAudioTraits,
  resolveLibraryCatalogIds,
  type ContainerRef,
} from "./cider";
import { downloadContextItem, toggleSyncedPlaylist } from "./downloadActions";
import { describeFailures, friendlyDownloadError } from "./downloadErrors";
import { getPluginRuntime } from "./runtime";
import { losslessState, type DownloadGroupProgress, type DownloadLookupItem, type DownloadSummary } from "./state";

// Download buttons on album/playlist pages and song rows, plus a Lossless / Hi-Res chip in an
// album's metadata row. Markup and scoped `data-v-*` attributes come from the live DOM of
// Cider 4 (checked on album, playlist and library Songs pages):
//   album/playlist header: .album-playback-actions > button.chrome-btn (album) | button.chrome-button (playlist)
//   album metadata:        .album-details > .meta-chips > .meta-chip
//   song rows:             .ri-list-item[data-item-type] (> .time | .time-section)
//                          .library-song-item[data-item-type] (> .fcol[fcol-type=time])
//
// Buttons show their download's progress: a ring while queued or downloading, a check when
// done and a warning when it failed. Headers read the engine's per-album/playlist groups from
// the live summary while a download runs, and otherwise ask the engine which of the album's
// songs are already on disk. Rows ask the engine about the songs currently on screen; library
// rows (`i.…` IDs) are matched through their catalog IDs.

const STYLE_ID = "clossless-page-downloads-style";
const HEADER_BTN = "clossless-dl-header";
const SYNC_HEADER_BTN = "clossless-sync-header";
const ROW_BTN = "clossless-dl-row";
const CHIP = "clossless-quality-chip";
const LOSSLESS_ICON = "/cider-assets/lossless.svg";
const SONG_TYPES = new Set(["songs", "library-songs"]);
const LOOKUP_INTERVAL_MS = 700;
const MAX_LOOKUP_IDS = 400;

type DlState = "idle" | "queued" | "active" | "done" | "failed";

const CSS = `
.${ROW_BTN} {
  position: relative; display: inline-grid; place-items: center; flex: none;
  width: 28px; height: 28px; padding: 0; margin: 0 4px 0 0;
  border: 0; border-radius: 50%; background: transparent; color: inherit;
  cursor: pointer; opacity: 0; transition: opacity .12s ease, background .12s ease;
}
.${ROW_BTN} .clossless-dl-glyph svg { width: 16px; height: 16px; }
.${ROW_BTN}:hover { background: color-mix(in srgb, currentColor 14%, transparent); }
:is(.ri-list-item, .library-song-item):is(:hover, :focus-within, .selected) .${ROW_BTN},
.${ROW_BTN}:focus-visible, .${ROW_BTN}:not([data-dl-state="idle"]) { opacity: .9; }
.library-song-item .fcol[fcol-type="time"] .fcol-text { display: flex; align-items: center; justify-content: flex-end; }

.${HEADER_BTN} { position: relative; }
.${SYNC_HEADER_BTN} { position: relative; }
.${SYNC_HEADER_BTN}[data-sync-state="on"] .clossless-dl-glyph { color: var(--keyColor, #fa586a); }
.${SYNC_HEADER_BTN}[data-sync-state="syncing"] .clossless-dl-glyph { color: var(--keyColor, #fa586a); }
.${SYNC_HEADER_BTN}[data-sync-state="syncing"] .clossless-dl-glyph svg { animation: clossless-sync-spin 1.1s linear infinite; }
@keyframes clossless-sync-spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } }
.clossless-dl-glyph { display: grid; place-items: center; }
.clossless-ring {
  position: absolute; inset: 1px; width: calc(100% - 2px); height: calc(100% - 2px);
  pointer-events: none; transform: rotate(-90deg); display: none;
}
.${HEADER_BTN} .clossless-ring { inset: 3px; width: calc(100% - 6px); height: calc(100% - 6px); }
[data-dl-state="queued"] > .clossless-ring, [data-dl-state="active"] > .clossless-ring { display: block; }
.clossless-ring circle { fill: none; stroke-width: 2.6; }
.clossless-ring .track { stroke: color-mix(in srgb, currentColor 22%, transparent); }
.clossless-ring .bar {
  stroke: var(--keyColor, #fa586a); stroke-linecap: round;
  transition: stroke-dasharray .35s ease;
}
[data-dl-state="queued"] > .clossless-ring { animation: clossless-spin 1.1s linear infinite; }
[data-dl-state="queued"] > .clossless-ring .bar { stroke-dasharray: 22 100; }
[data-dl-state="queued"] .clossless-dl-glyph, [data-dl-state="active"] .clossless-dl-glyph { transform: scale(.72); }
[data-dl-state="done"] .clossless-dl-glyph { color: var(--keyColor, #fa586a); }
[data-dl-state="failed"] .clossless-dl-glyph { color: #ff6b5f; }
@keyframes clossless-spin { from { transform: rotate(-90deg); } to { transform: rotate(270deg); } }

.${CHIP} .clossless-chip-icon {
  width: 13px; height: 13px; flex: none; background-color: currentColor;
  -webkit-mask: url("${LOSSLESS_ICON}") center / contain no-repeat;
  mask: url("${LOSSLESS_ICON}") center / contain no-repeat;
}
.meta-chip.${CHIP}.is-hires, .meta-chip.${CHIP}.is-hires > span { color: #ffcf4d !important; }
`;

const SYNC_GLYPH = `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M20 12a8 8 0 0 1-13.66 5.66M4 12A8 8 0 0 1 17.66 6.34" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round"/><path d="M20 6v5h-5M4 18v-5h5" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"/></svg>`;

const GLYPHS: Record<DlState, string> = {
  idle: `<svg class="_svg-icon" fill="currentColor" aria-hidden="true"><use href="#ni-download"></use></svg>`,
  queued: `<svg class="_svg-icon" fill="currentColor" aria-hidden="true"><use href="#ni-download"></use></svg>`,
  active: `<svg class="_svg-icon" fill="currentColor" aria-hidden="true"><use href="#ni-download"></use></svg>`,
  done: `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></svg>`,
  failed: `<svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="9" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 7.5v5.5M12 16.2v.3" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>`,
};

function scopeAttrs(el: Element | null): string[] {
  return el ? [...el.attributes].map((a) => a.name).filter((n) => n.startsWith("data-v-")) : [];
}

function copyScope(from: Element | null, to: Element) {
  for (const attr of scopeAttrs(from)) to.setAttribute(attr, "");
}

/** The glyph slot plus the progress ring every download button carries. */
function buildGlyph(size: string, scopeFrom: Element | null): { glyph: HTMLElement; ring: SVGSVGElement } {
  const glyph = document.createElement("div");
  glyph.className = "nucleo-icon clossless-dl-glyph";
  glyph.style.setProperty("--clossless-glyph-size", size);
  copyScope(scopeFrom, glyph);
  const ring = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  ring.setAttribute("class", "clossless-ring");
  ring.setAttribute("viewBox", "0 0 36 36");
  ring.setAttribute("aria-hidden", "true");
  ring.innerHTML = `<circle class="track" cx="18" cy="18" r="16"/><circle class="bar" cx="18" cy="18" r="16" pathLength="100" stroke-dasharray="0 100"/>`;
  return { glyph, ring };
}

function renderState(btn: HTMLElement, state: DlState, pct: number, title: string) {
  const glyph = btn.querySelector<HTMLElement>(".clossless-dl-glyph");
  if (glyph && btn.dataset.dlState !== state) {
    const size = glyph.style.getPropertyValue("--clossless-glyph-size") || "16px";
    glyph.innerHTML = GLYPHS[state];
    const svg = glyph.querySelector("svg");
    if (svg) svg.setAttribute("style", `width:${size};height:${size}`);
  }
  btn.dataset.dlState = state;
  const bar = btn.querySelector(".clossless-ring .bar");
  if (bar && state === "active") bar.setAttribute("stroke-dasharray", `${Math.max(3, Math.min(100, pct))} 100`);
  btn.title = title;
  btn.setAttribute("aria-label", title);
}

function swallow(ev: Event) {
  ev.stopPropagation();
  ev.preventDefault();
}

type Quality = "hi-res" | "lossless" | null;

function qualityFromTraits(traits: string[]): Quality {
  if (traits.includes("hi-res-lossless")) return "hi-res";
  if (traits.includes("lossless")) return "lossless";
  return null;
}

interface SavedCount {
  saved: number;
  total: number;
}

/** What the header shows without a running group: how much of the album is on disk. */
function savedState(c: SavedCount | undefined): { state: DlState; title: string } {
  if (!c || c.total === 0 || c.saved === 0) return { state: "idle", title: "Download Lossless" };
  if (c.saved >= c.total) return { state: "done", title: `Downloaded (${c.total} tracks) — click to view downloads` };
  return { state: "idle", title: `${c.saved} of ${c.total} downloaded — click to download the rest` };
}

/** Changes whenever a job starts, finishes or fails; progress ticks leave it alone. */
function summarySignature(s: DownloadSummary): string {
  const active = (s.active_items ?? []).map((j) => j.id).join(",");
  return [s.total, s.completed, s.skipped, s.failed, s.cancelled, s.queued, active].join("|");
}

function groupState(g: DownloadGroupProgress | undefined): { state: DlState; title: string } {
  if (!g || g.total === 0) return { state: "idle", title: "Download Lossless" };
  const finished = g.done + g.failed + g.cancelled;
  if (g.active > 0 || g.queued > 0) {
    const label = g.active > 0 ? "Downloading" : "Queued";
    return { state: g.active > 0 ? "active" : "queued", title: `${label} ${finished} of ${g.total} (${g.progress_pct}%) — click to view downloads` };
  }
  if (g.failed > 0) {
    return { state: "failed", title: `${g.failed} of ${g.total} failed — click to view downloads\n${describeFailures(g.failures, g.failed)}` };
  }
  if (g.done === g.total) return { state: "done", title: `Downloaded (${g.total} tracks) — click to view downloads` };
  return { state: "idle", title: "Download Lossless" };
}

function rowState(item: DownloadLookupItem | undefined): { state: DlState; title: string; pct: number } {
  switch (item?.status) {
    case "queued":
      return { state: "queued", title: "Queued — click to view downloads", pct: 0 };
    case "downloading":
    case "encoding":
    case "tagging":
      return { state: "active", title: `Downloading (${item.progress_pct}%) — click to view downloads`, pct: item.progress_pct };
    case "completed":
    case "skipped":
      return { state: "done", title: "Downloaded — click to view downloads", pct: 100 };
    case "failed":
      return { state: "failed", title: `Download failed: ${friendlyDownloadError(item.error)}\nClick to retry`, pct: 0 };
    default:
      return { state: "idle", title: "Download Lossless", pct: 0 };
  }
}

export class PageDownloads {
  private observer: MutationObserver | null = null;
  private frame = 0;
  private traits = new Map<string, Promise<Quality>>();
  /** Download status of songs on screen, by the row's item ID. */
  private rowStatus = new Map<string, DownloadLookupItem>();
  /** Header keys clicked moments ago, shown as queued until the engine reports the group. */
  private pendingGroups = new Map<string, number>();
  private lookupInFlight = false;
  private lookupQueued = false;
  private lastLookup = 0;
  private lookupTimer: number | null = null;
  private lastSignature = "";
  /** Library song ID -> catalog ID ("" when the song has none). */
  private libraryToCatalog = new Map<string, string>();
  /** Catalog track IDs per album/playlist key, fetched once. */
  private containerIds = new Map<string, Promise<string[]>>();
  /** How much of each album/playlist is on disk, refreshed when downloads change. */
  private savedCounts = new Map<string, SavedCount>();
  private savedCountSignature = new Map<string, string>();

  start() {
    if (!document.getElementById(STYLE_ID)) {
      const style = document.createElement("style");
      style.id = STYLE_ID;
      style.textContent = CSS;
      document.head.appendChild(style);
    }
    this.observer = new MutationObserver(() => this.schedule());
    this.observer.observe(document.body, { childList: true, subtree: true });
    // The engine pushes a fresh summary on every change and twice a second.
    watch(
      () => losslessState.downloads,
      (s) => {
        this.refreshHeaders();
        // Re-check rows when a job changes state, and keep rings moving while jobs run.
        const sig = summarySignature(s);
        if (sig !== this.lastSignature || (s.active_items?.length ?? 0) > 0) {
          this.lastSignature = sig;
          this.requestLookup();
        }
      }
    );
    watch(
      () => [
        losslessState.playlistSync.syncing,
        losslessState.playlistSync.last_synced_at_ms,
        losslessState.playlistSync.last_cleaned_at_ms,
        losslessState.playlistSync.playlists.map((p) => `${p.id}:${p.last_error ?? ""}`).join(","),
      ].join("|"),
      () => {
        this.refreshHeaders();
        this.savedCountSignature.clear();
        this.requestLookup(true);
      }
    );
    this.schedule();
  }

  private schedule() {
    if (this.frame) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = 0;
      this.injectHeaders();
      this.injectRows();
    });
  }

  // ---- album / playlist header ----

  private injectHeaders() {
    const ref = currentContainer();
    const isPlaylist = ref?.type === "playlists" || ref?.type === "library-playlists";
    for (const actions of document.querySelectorAll(".album-playback-actions")) {
      const template = actions.querySelector(":scope > button.chrome-btn, :scope > button.chrome-button");
      if (!template) continue;
      if (!actions.querySelector(`:scope > .${HEADER_BTN}`)) {
        actions.appendChild(this.headerButton(template));
      }
      if ((actions as HTMLElement).offsetParent) {
        const existingSync = actions.querySelector(`:scope > .${SYNC_HEADER_BTN}`);
        if (isPlaylist && !existingSync) {
          actions.appendChild(this.syncHeaderButton(template));
        } else if (!isPlaylist && existingSync) {
          existingSync.remove();
        }
      }
    }
    this.refreshHeaders();
    // The chip only belongs to the active tab's album; other tabs keep theirs.
    if (!ref || (ref.type !== "albums" && ref.type !== "library-albums")) return;
    for (const chips of document.querySelectorAll(".album-details > .meta-chips")) {
      if (!(chips as HTMLElement).offsetParent) continue;
      const existing = chips.querySelector<HTMLElement>(`:scope > .${CHIP}`);
      const key = `${ref.type}:${ref.id}`;
      if (existing?.dataset.key === key) continue;
      existing?.remove();
      this.addQualityChip(chips as HTMLElement, ref, key);
    }
  }

  private findGroup(ref: ContainerRef): DownloadGroupProgress | undefined {
    const groups = losslessState.downloads.groups ?? [];
    const exact = `${ref.type}:${ref.id}`;
    return groups.find((g) => g.id === exact) ?? groups.find((g) => g.id.endsWith(`:${ref.id}`));
  }

  /** Headers in background tabs are refreshed once their tab is shown again. */
  private refreshHeaders() {
    const ref = currentContainer();
    if (!ref) return;
    const key = `${ref.type}:${ref.id}`;
    for (const btn of document.querySelectorAll<HTMLElement>(`.${HEADER_BTN}`)) {
      if (!btn.offsetParent) continue;
      const group = this.findGroup(ref);
      if (group) this.pendingGroups.delete(key);
      const running = group && (group.active > 0 || group.queued > 0);
      let { state, title } = running ? groupState(group) : savedState(this.savedCounts.get(key));
      if (!running && group && state === "idle") ({ state, title } = groupState(group));
      if (!running) this.refreshSavedCount(ref, key);
      const pendingSince = this.pendingGroups.get(key);
      if (!group && pendingSince && Date.now() - pendingSince < 15_000) {
        state = "queued";
        title = "Queued — click to view downloads";
      }
      btn.dataset.groupKey = key;
      renderState(btn, state, group?.progress_pct ?? 0, title);
    }
    const isPlaylist = ref.type === "playlists" || ref.type === "library-playlists";
    for (const btn of document.querySelectorAll<HTMLElement>(`.${SYNC_HEADER_BTN}`)) {
      if (!btn.offsetParent) continue;
      if (!isPlaylist) {
        btn.style.display = "none";
        continue;
      }
      btn.style.removeProperty("display");
      const entry = losslessState.playlistSync.playlists.find((p) => p.id === ref.id);
      const syncState = entry ? (losslessState.playlistSync.syncing ? "syncing" : "on") : "off";
      btn.dataset.syncState = syncState;
      const tip = entry
        ? entry.last_error
          ? `Auto-sync enabled (last error: ${entry.last_error}) — click to stop syncing`
          : losslessState.playlistSync.syncing
          ? "Auto-syncing playlist… — click to stop syncing"
          : `Auto-syncing playlist (${entry.track_count} tracks) — downloads added songs and deletes removed ones not in your library. Click to stop syncing.`
        : "Auto-sync playlist — automatically download added songs and remove deleted ones not in your library";
      btn.title = tip;
      btn.setAttribute("aria-label", tip);
      btn.setAttribute("aria-pressed", entry ? "true" : "false");
    }
  }

  /** Counts the album's songs already on disk, once per container and download change. */
  private refreshSavedCount(ref: ContainerRef, key: string) {
    const sig = this.lastSignature;
    if (this.savedCountSignature.get(key) === sig) return;
    this.savedCountSignature.set(key, sig);
    const engine = getPluginRuntime()?.engine;
    if (!engine || !losslessState.connected) return;
    let ids = this.containerIds.get(key);
    if (!ids) {
      ids = containerCatalogTrackIds(ref).catch(() => [] as string[]);
      this.containerIds.set(key, ids);
    }
    void ids.then(async (trackIds) => {
      if (!trackIds.length) return;
      try {
        const found = await engine.lookupDownloads(trackIds);
        const saved = found.filter((f) => f.status === "completed" || f.status === "skipped").length;
        this.savedCounts.set(key, { saved, total: trackIds.length });
        this.refreshHeaders();
      } catch {
        this.savedCountSignature.delete(key); // retry on the next refresh
      }
    });
  }

  private headerButton(template: Element): HTMLButtonElement {
    // A copy of the shuffle button keeps Cider's look (album pages use `c-btn chrome-btn`,
    // playlist pages `chrome-button`) without its Vue listeners; only the glyph is swapped.
    const btn = template.cloneNode(true) as HTMLButtonElement;
    btn.classList.add(HEADER_BTN);
    btn.removeAttribute("sfc-name");
    btn.removeAttribute("aria-busy");
    btn.type = "button";
    const oldGlyph = btn.querySelector(".busy-glyph, .nucleo-icon, i.q-icon, svg");
    const scope = template.querySelector(".nucleo-icon") ?? template.querySelector("svg");
    const { glyph, ring } = buildGlyph(btn.classList.contains("chrome-btn") ? "1.4em" : "24px", scope);
    if (oldGlyph) oldGlyph.replaceWith(glyph);
    else (btn.querySelector(".c-btn--slot, .chrome-button-accent") ?? btn).appendChild(glyph);
    btn.appendChild(ring);
    renderState(btn, "idle", 0, "Download Lossless");

    btn.addEventListener("click", async (ev) => {
      swallow(ev);
      const state = btn.dataset.dlState as DlState;
      if (state !== "idle") {
        getPluginRuntime()?.openDownloads();
        return;
      }
      const ref = currentContainer();
      if (!ref) return;
      let header: Element | null = btn.parentElement;
      while (header && !header.querySelector(".title-text")) header = header.parentElement;
      const name = header?.querySelector(".title-text")?.textContent?.trim() || undefined;
      const key = `${ref.type}:${ref.id}`;
      this.pendingGroups.set(key, Date.now());
      this.refreshHeaders();
      const queued = await downloadContextItem({ id: ref.id, type: ref.type, attributes: { name } });
      if (!queued) this.pendingGroups.delete(key);
      this.refreshHeaders();
    });
    return btn;
  }

  private syncHeaderButton(template: Element): HTMLButtonElement {
    const btn = template.cloneNode(true) as HTMLButtonElement;
    btn.classList.add(SYNC_HEADER_BTN);
    btn.removeAttribute("sfc-name");
    btn.removeAttribute("aria-busy");
    btn.type = "button";
    const oldGlyph = btn.querySelector(".busy-glyph, .nucleo-icon, i.q-icon, svg");
    const scope = template.querySelector(".nucleo-icon") ?? template.querySelector("svg");
    const size = btn.classList.contains("chrome-btn") ? "1.35em" : "22px";
    const glyph = document.createElement("div");
    glyph.className = "nucleo-icon clossless-dl-glyph";
    copyScope(scope, glyph);
    glyph.innerHTML = SYNC_GLYPH;
    const svg = glyph.querySelector("svg");
    if (svg) svg.setAttribute("style", `width:${size};height:${size}`);
    if (oldGlyph) oldGlyph.replaceWith(glyph);
    else (btn.querySelector(".c-btn--slot, .chrome-button-accent") ?? btn).appendChild(glyph);
    btn.dataset.syncState = "off";

    btn.addEventListener("click", async (ev) => {
      swallow(ev);
      const ref = currentContainer();
      if (!ref || (ref.type !== "playlists" && ref.type !== "library-playlists")) return;
      let header: Element | null = btn.parentElement;
      while (header && !header.querySelector(".title-text")) header = header.parentElement;
      const name = header?.querySelector(".title-text")?.textContent?.trim() || undefined;
      try {
        await toggleSyncedPlaylist(ref.id, ref.type === "library-playlists", name);
      } catch (err: any) {
        console.warn("[CiderLossless] playlist sync toggle failed", err);
      }
      this.refreshHeaders();
    });
    return btn;
  }

  private addQualityChip(chips: HTMLElement, ref: ContainerRef, key: string) {
    const template = chips.querySelector(":scope > .meta-chip:not(." + CHIP + ")");
    if (!template) return;
    const chip = document.createElement("div");
    copyScope(template, chip);
    chip.className = `meta-chip ${CHIP}`;
    chip.dataset.key = key;
    chip.style.display = "none";
    const icon = document.createElement("span");
    icon.className = "clossless-chip-icon";
    const label = document.createElement("span");
    copyScope(template.querySelector("span"), label);
    chip.append(icon, label);
    chips.appendChild(chip);

    let pending = this.traits.get(key);
    if (!pending) {
      pending = fetchContainerAudioTraits(ref).then(qualityFromTraits, () => null);
      this.traits.set(key, pending);
    }
    void pending.then((quality) => {
      if (!quality || !chip.isConnected) return;
      label.textContent = quality === "hi-res" ? "Hi-Res Lossless" : "Lossless";
      chip.classList.toggle("is-hires", quality === "hi-res");
      chip.title = quality === "hi-res" ? "Available in Hi-Res Lossless (up to 24-bit/192 kHz)" : "Available in Lossless";
      chip.style.removeProperty("display");
    });
  }

  // ---- song rows ----

  private injectRows() {
    let added = false;
    for (const row of document.querySelectorAll<HTMLElement>(".ri-list-item[data-item-id], .library-song-item[data-item-id]")) {
      const type = row.dataset.itemType ?? "";
      if (!SONG_TYPES.has(type)) continue;
      const existing = row.querySelector<HTMLElement>(`.${ROW_BTN}`);
      // Virtualized lists recycle row elements for other songs.
      if (existing) {
        if (existing.dataset.itemId === row.dataset.itemId) continue;
        existing.remove();
      }
      const anchor =
        row.querySelector(":scope > .time, :scope > .time-section") ??
        row.querySelector(':scope > .fcol[fcol-type="time"] .fcol-text');
      if (!anchor) continue;
      const btn = this.rowButton(row);
      if (anchor.classList.contains("fcol-text")) anchor.prepend(btn);
      else anchor.before(btn);
      this.renderRow(btn);
      added = true;
    }
    if (added) this.requestLookup();
  }

  private renderRow(btn: HTMLElement) {
    const { state, title, pct } = rowState(this.rowStatus.get(btn.dataset.itemId ?? ""));
    renderState(btn, state, pct, title);
  }

  private rowButton(row: HTMLElement): HTMLButtonElement {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = ROW_BTN;
    btn.dataset.itemId = row.dataset.itemId ?? "";
    const { glyph, ring } = buildGlyph("16px", row.querySelector(".nucleo-icon"));
    btn.append(glyph, ring);
    for (const evName of ["mousedown", "dblclick", "pointerdown"]) btn.addEventListener(evName, (ev) => ev.stopPropagation());
    btn.addEventListener("click", async (ev) => {
      swallow(ev);
      const id = row.dataset.itemId ?? "";
      const status = this.rowStatus.get(id);
      const state = btn.dataset.dlState as DlState;
      if (state === "failed" && status) {
        await getPluginRuntime()?.engine.retryFailedDownloads(status.job_id).catch(() => undefined);
        this.requestLookup(true);
        return;
      }
      if (state !== "idle") {
        getPluginRuntime()?.openDownloads();
        return;
      }
      const name = row.querySelector(".title-text")?.textContent?.trim() || undefined;
      const queued = await downloadContextItem({ id, type: row.dataset.itemType, attributes: { name } });
      if (queued) {
        this.rowStatus.set(id, { id, job_id: "", status: "queued", progress_pct: 0 });
        this.renderRow(btn);
        this.requestLookup(true);
      }
    });
    return btn;
  }

  /** Asks the engine about the songs on screen, at most every LOOKUP_INTERVAL_MS. */
  private requestLookup(now = false) {
    if (this.lookupInFlight) {
      this.lookupQueued = true;
      return;
    }
    const wait = now ? 0 : Math.max(0, this.lastLookup + LOOKUP_INTERVAL_MS - Date.now());
    if (this.lookupTimer !== null) {
      if (!now) return;
      clearTimeout(this.lookupTimer);
    }
    this.lookupTimer = window.setTimeout(() => {
      this.lookupTimer = null;
      void this.runLookup();
    }, wait);
  }

  private async runLookup() {
    const buttons = [...document.querySelectorAll<HTMLElement>(`.${ROW_BTN}`)];
    const engine = getPluginRuntime()?.engine;
    this.lastLookup = Date.now();
    if (!buttons.length || !engine || !losslessState.connected) return;

    const rowIds = [...new Set(buttons.map((b) => b.dataset.itemId ?? "").filter(Boolean))].slice(0, MAX_LOOKUP_IDS);
    this.lookupInFlight = true;
    try {
      const unresolved = rowIds.filter((id) => id.startsWith("i.") && !this.libraryToCatalog.has(id));
      if (unresolved.length) {
        const resolved = await resolveLibraryCatalogIds(unresolved).catch(() => new Map<string, string>());
        for (const id of unresolved) this.libraryToCatalog.set(id, resolved.get(id) ?? "");
      }
      const catalogOf = (id: string) => (id.startsWith("i.") ? this.libraryToCatalog.get(id) || "" : id);
      const query = [...new Set([...rowIds, ...rowIds.map(catalogOf).filter(Boolean)])];
      const items = await engine.lookupDownloads(query);
      const byId = new Map(items.map((i) => [i.id, i]));
      const next = new Map<string, DownloadLookupItem>();
      for (const id of rowIds) {
        const hit = byId.get(id) ?? byId.get(catalogOf(id));
        if (hit) next.set(id, { ...hit, id });
      }
      this.rowStatus = next;
      for (const btn of document.querySelectorAll<HTMLElement>(`.${ROW_BTN}`)) this.renderRow(btn);
    } catch {
      // Keep the last known states; the next summary retries.
    } finally {
      this.lookupInFlight = false;
      if (this.lookupQueued) {
        this.lookupQueued = false;
        this.requestLookup();
      }
    }
  }
}
