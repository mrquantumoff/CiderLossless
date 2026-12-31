import { watch } from "vue";
import { describeFailures, friendlyDownloadError } from "./downloadErrors";
import { getPluginRuntime } from "./runtime";
import { losslessState, type DownloadSummary } from "./state";

// A small floating card above Cider's player while downloads run: overall progress, what is
// downloading right now, and a click target for the full Downloads list. After the queue
// empties it shows the result for a few seconds, then hides. Dismissing it hides it until the
// next download starts.

const DOCK_ID = "clossless-downloads-dock";
const STYLE_ID = "clossless-downloads-dock-style";
const DONE_LINGER_MS = 6000;

const CSS = `
#${DOCK_ID} {
  position: fixed; right: 24px; bottom: 132px; z-index: 6000;
  display: none; align-items: center; gap: 12px;
  min-width: 240px; max-width: 340px; padding: 10px 12px 10px 10px;
  border-radius: 16px; cursor: pointer; user-select: none;
  color: var(--textColor, #fff); font-family: var(--fontFamily, inherit);
  background: color-mix(in srgb, var(--baseColor, #1c1c1e) 82%, transparent);
  backdrop-filter: blur(24px) saturate(160%); -webkit-backdrop-filter: blur(24px) saturate(160%);
  box-shadow: 0 0 0 1px rgb(255 255 255 / 10%), 0 10px 30px rgb(0 0 0 / 35%);
  transition: transform .18s ease, opacity .18s ease;
}
#${DOCK_ID}.is-visible { display: flex; }
#${DOCK_ID}:hover { transform: translateY(-1px); }
#${DOCK_ID} .cld-ring { position: relative; flex: none; width: 38px; height: 38px; }
#${DOCK_ID} .cld-ring svg { width: 100%; height: 100%; transform: rotate(-90deg); }
#${DOCK_ID} .cld-ring circle { fill: none; stroke-width: 3; }
#${DOCK_ID} .cld-ring .track { stroke: rgb(255 255 255 / 14%); }
#${DOCK_ID} .cld-ring .bar { stroke: var(--keyColor, #fa586a); stroke-linecap: round; transition: stroke-dasharray .35s ease; }
#${DOCK_ID} .cld-pct {
  position: absolute; inset: 0; display: grid; place-items: center;
  font-size: 10.5px; font-weight: 700; font-variant-numeric: tabular-nums;
}
#${DOCK_ID} .cld-text { min-width: 0; flex: 1; display: flex; flex-direction: column; gap: 2px; }
#${DOCK_ID} .cld-title { font-size: 13px; font-weight: 600; }
#${DOCK_ID} .cld-sub {
  font-size: 11.5px; opacity: .7; white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
}
#${DOCK_ID} .cld-close {
  flex: none; width: 22px; height: 22px; border: 0; border-radius: 50%; padding: 0;
  display: grid; place-items: center; cursor: pointer;
  color: inherit; background: transparent; opacity: .55;
}
#${DOCK_ID} .cld-close:hover { opacity: 1; background: rgb(255 255 255 / 12%); }
#${DOCK_ID}.is-done .cld-ring .bar { stroke: #34c759; }
#${DOCK_ID}.has-failures .cld-ring .bar { stroke: #ff9f0a; }
`;

function overallPct(s: DownloadSummary): number {
  if (s.total <= 0) return 0;
  const finished = s.completed + s.skipped + s.failed + s.cancelled;
  const partial = (s.active_items ?? []).reduce((sum, j) => sum + j.progress_pct / 100, 0);
  return Math.min(100, Math.round(((finished + partial) / s.total) * 100));
}

function isBusy(s: DownloadSummary): boolean {
  return s.state === "scanning" || (s.active_items?.length ?? 0) > 0 || s.queued > 0;
}

/** Why the engine holds the queue, if it does. */
function waitingFor(): string | null {
  const drm = losslessState.drm;
  if (!losslessState.connected) return null;
  if (!drm.fairplay_ready) return drm.state === "signing_in" ? "Connecting to Apple…" : "Sign in to continue";
  return drm.last_error ? "Reconnecting to Apple…" : null;
}

export class DownloadsDock {
  private el: HTMLElement | null = null;
  private wasBusy = false;
  private dismissed = false;
  private hideTimer: number | null = null;
  /** A batch finished with failures: stay up (showing why) until dismissed or cleared. */
  private showingFailures = false;

  start() {
    if (!document.getElementById(STYLE_ID)) {
      const style = document.createElement("style");
      style.id = STYLE_ID;
      style.textContent = CSS;
      document.head.appendChild(style);
    }
    watch(() => [losslessState.downloads, losslessState.drm] as const, ([s]) => this.update(s), { immediate: true });
  }

  private ensureEl(): HTMLElement {
    if (this.el?.isConnected) return this.el;
    const el = document.createElement("div");
    el.id = DOCK_ID;
    el.setAttribute("role", "button");
    el.tabIndex = 0;
    el.innerHTML = `
      <div class="cld-ring">
        <svg viewBox="0 0 36 36" aria-hidden="true"><circle class="track" cx="18" cy="18" r="15.5"/><circle class="bar" cx="18" cy="18" r="15.5" pathLength="100" stroke-dasharray="0 100"/></svg>
        <span class="cld-pct"></span>
      </div>
      <div class="cld-text"><span class="cld-title"></span><span class="cld-sub"></span></div>
      <button class="cld-close" type="button" aria-label="Hide" title="Hide">
        <svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>
      </button>`;
    el.addEventListener("click", () => getPluginRuntime()?.openDownloads());
    el.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter" || ev.key === " ") getPluginRuntime()?.openDownloads();
    });
    el.querySelector(".cld-close")!.addEventListener("click", (ev) => {
      ev.stopPropagation();
      this.dismissed = true;
      this.hide();
    });
    document.body.appendChild(el);
    this.el = el;
    return el;
  }

  private update(s: DownloadSummary) {
    const busy = isBusy(s);
    if (busy && !this.wasBusy) this.dismissed = false; // a new batch brings the dock back
    const justFinished = this.wasBusy && !busy;
    this.wasBusy = busy;
    if (busy || s.failed === 0) this.showingFailures = false;
    else if (justFinished) this.showingFailures = true;

    if (this.dismissed || (!busy && !justFinished && !this.hideTimer && !this.showingFailures)) {
      if (!busy && !this.hideTimer) this.hide();
      return;
    }

    const el = this.ensureEl();
    const pct = overallPct(s);
    const finished = s.completed + s.skipped;
    el.querySelector(".cld-ring .bar")!.setAttribute("stroke-dasharray", `${Math.max(busy ? 3 : 0, pct)} 100`);
    el.querySelector(".cld-pct")!.textContent = `${pct}%`;
    el.classList.toggle("is-done", !busy && s.failed === 0);
    el.classList.toggle("has-failures", !busy && s.failed > 0);

    const title = el.querySelector(".cld-title")!;
    const sub = el.querySelector(".cld-sub")!;
    if (s.state === "scanning") {
      title.textContent = "Scanning library…";
      sub.textContent = s.scan_message || `${s.scan_found} songs found`;
    } else if (busy) {
      const active = s.active_items ?? [];
      const waiting = active.length ? null : waitingFor();
      const doing = s.paused ? "Paused ·" : waiting ? "Waiting ·" : "Downloading";
      title.textContent = `${doing} ${finished} of ${s.total}`;
      const first = active[0];
      const name = first ? first.title || first.track_id : "";
      sub.textContent = first
        ? `${name}${active.length > 1 ? ` +${active.length - 1} more` : ""}${s.queued ? ` · ${s.queued} queued` : ""}`
        : `${waiting && !s.paused ? `${waiting} · ` : ""}${s.queued} queued`;
    } else {
      title.textContent = s.failed > 0 ? `Downloads finished · ${s.failed} failed` : "Downloads complete";
      const first = s.failures?.[0];
      sub.textContent = first
        ? `${first.title || "A track"}: ${friendlyDownloadError(first.error)}${s.failed > 1 ? ` (+${s.failed - 1} more)` : ""}`
        : `${finished} of ${s.total} saved — click to view`;
    }
    el.title = !busy && s.failed > 0 ? `${describeFailures(s.failures, s.failed)}\nClick to view downloads` : "";
    el.classList.add("is-visible");

    if (busy) {
      if (this.hideTimer !== null) {
        clearTimeout(this.hideTimer);
        this.hideTimer = null;
      }
    } else if (justFinished && s.failed === 0) {
      this.hideTimer = window.setTimeout(() => {
        this.hideTimer = null;
        this.hide();
      }, DONE_LINGER_MS);
    }
  }

  private hide() {
    this.el?.classList.remove("is-visible");
  }
}
