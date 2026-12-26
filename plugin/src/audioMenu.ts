import { type App, createApp, watch } from "vue";
import { loadAlsaDevices } from "./alsaDevices";
import AlsaOutputs from "./components/AlsaOutputs.vue";
import LosslessMenuPage from "./components/LosslessMenuPage.vue";
import { AudioPipelineMode, formatSampleRate, losslessState } from "./state";
import { applyPluginSettings, getPluginRuntime, usePluginConfig } from "./runtime";
import { IS_WINDOWS } from "./updates";

// Cider's volume quick menu (Output, Dolby Atmos, Crossfade, ...) is a `.volume-quick-menu`
// teleported to <body> while open. Lossless controls join it right after Output, built from the
// menu's own classes; their `data-v-*` scope is copied from the live DOM because it changes with
// every Cider build. Cider 4.0 lays the menu out in `.vqm-section`s; Cider 4.1 shows a page of
// `.qm-row`s, each opening a sub-page, so there Lossless is a row with a sub-page of its own.

const MENU = ".volume-quick-menu";
const SECTION_CLASS = "clossless-vqm";
const ROW_CLASS = "clossless-qm-row";
const PAGE_CLASS = "clossless-qm-page";
const OUTPUTS_CLASS = "clossless-qm-outputs";
export const MODES: { value: AudioPipelineMode; label: string; title: string }[] = [
  { value: "auto", label: "Auto", title: "Cider Audio when Cider's effects or transitions are on, otherwise direct" },
  { value: "cider-audio", label: "Cider Audio", title: "Always through Cider's audio pipeline" },
  { value: "direct", label: "Direct", title: "Always direct from the engine: native Hi-Res and bit-perfect" },
];

function scopeAttrs(el: Element | null): string[] {
  return el ? [...el.attributes].map((a) => a.name).filter((n) => n.startsWith("data-v-")) : [];
}

function el(tag: string, className: string, scope: string[], text?: string): HTMLElement {
  const node = document.createElement(tag);
  node.className = className;
  for (const attr of scope) node.setAttribute(attr, "");
  if (text !== undefined) node.textContent = text;
  return node;
}

function formatLine(): string {
  const q = losslessState.quality;
  return [q.bitDepth ? `${q.bitDepth}-bit` : "", formatSampleRate(q.sampleRateHz)].filter(Boolean).join(" · ");
}

/** One or two short lines describing where the current track's audio goes. */
function statusLines(withDevice: boolean): string[] {
  const s = losslessState;
  if (!s.connected) return ["Engine not running."];
  if (!s.drm.fairplay_ready) return ["Sign in from Cider Lossless settings to play lossless."];
  if (s.quality.source !== "engine") return [s.routing.reason && s.routing.reason !== "Idle" ? s.routing.reason : "Not playing lossless."];

  const fmt = formatLine();
  const wa = s.webAudio.active ? s.webAudio : null;
  if (wa) {
    const rate = formatSampleRate(wa.contextSampleRateHz);
    const lines = [[fmt, `through Cider Audio${rate ? ` at ${rate}` : ""}`].filter(Boolean).join(" · ")];
    const extra = [...wa.activeFeatures];
    if (wa.transitionMode === "automix") extra.push("Automixing");
    else if (wa.transitionMode === "crossfade") extra.push("Crossfading");
    else if (wa.transitionMode === "gapless") extra.push("Gapless handoff");
    else if (wa.nextReady) extra.push("Next track preloaded");
    if (extra.length) lines.push(extra.join(" · "));
    return lines;
  }

  const out = s.playback?.output;
  if (!out) return [[fmt, "direct"].filter(Boolean).join(" · ")];
  const lines = [
    [fmt, out.bit_perfect ? "Bit-perfect" : "Not bit-perfect", withDevice && out.device].filter(Boolean).join(" · "),
  ];
  if (!out.bit_perfect && out.reasons.length) lines.push(out.reasons.join(", "));
  const n = s.ciderLoudness;
  if (n?.enabled) lines.push(`Sound Check ${n.gainDb > 0 ? "+" : ""}${n.gainDb.toFixed(1)} dB`);
  return lines;
}

/** Cider closes the menu on Escape. */
function closeMenu() {
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
}

function openSettingsFromMenu() {
  closeMenu();
  getPluginRuntime()?.openSettings();
}

export function setPipelineMode(mode: AudioPipelineMode) {
  const cfg = usePluginConfig();
  if (cfg.audioPipeline === mode) return;
  cfg.audioPipeline = mode;
  applyPluginSettings();
}

/** Picks the sound card lossless plays on exclusively, or `null` for the system output. */
export function setAlsaOutput(device: string | null) {
  const cfg = usePluginConfig();
  const mode = device === null ? "system" : "alsa-exclusive";
  if (cfg.outputDevice === (device ?? "") && (cfg.outputMode === "alsa-exclusive") === (device !== null)) return;
  cfg.outputMode = mode;
  cfg.outputDevice = device ?? "";
  applyPluginSettings();
}

/** Turns the menu's page like Cider does: `to` slides in, a copy of `from` slides out, the menu resizes. */
function turnPage(body: HTMLElement, from: HTMLElement, to: HTMLElement, direction: 1 | -1, swap: () => void) {
  const height = body.offsetHeight;
  const ghost = from.cloneNode(true) as HTMLElement;
  ghost.inert = true;
  ghost.classList.remove("clossless-qm-enter");
  ghost.classList.add("clossless-qm-leave");
  swap();
  body.append(ghost);
  body.style.setProperty("--qm-turn", String(direction));
  body.style.setProperty("--qm-resize-from", `${height}px`);
  // Cider restarts its resize animation by alternating between two copies of it.
  body.classList.toggle("is-resizing-flip", !body.classList.contains("is-resizing-flip"));
  body.classList.add("is-resizing");
  to.classList.add("clossless-qm-enter");
  // Animations may be turned off, so don't wait for their events.
  Promise.allSettled([body, ghost, to].flatMap((e) => e.getAnimations().map((a) => a.finished))).then(() => {
    ghost.remove();
    to.classList.remove("clossless-qm-enter");
    if (body.querySelector(":scope > .clossless-qm-leave")) return;
    body.classList.remove("is-resizing", "is-resizing-flip");
    body.style.removeProperty("--qm-resize-from");
  });
}

export class AudioMenuSection {
  private observer: MutationObserver | null = null;
  private scheduled = false;
  private page: { app: App; host: HTMLElement } | null = null;
  private openPageOnAttach = false;
  private outputs: { app: App; host: HTMLElement } | null = null;
  /** What Cider calls its Output page, in the user's language. */
  private outputTitle = "";

  /**
   * Opens Cider's volume menu on the Lossless page. Returns false if there is no volume control
   * to open it from, or the menu has no pages (Cider 4.0).
   */
  open(): boolean {
    const clientVersion = Number(/clientVersion:(\d+)/.exec(navigator.userAgent)?.[1] ?? 0);
    if (clientVersion < 410) return false;
    const menu = document.querySelector<HTMLElement>(MENU);
    if (menu) {
      this.openPage(menu, true);
      return true;
    }
    const icon = [...document.querySelectorAll(".volume-icon-wrapper")].find((e) => e.getClientRects().length);
    if (!icon) return false;
    const { x, y } = icon.getBoundingClientRect();
    this.openPageOnAttach = true;
    icon.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: x, clientY: y }));
    return true;
  }

  start() {
    this.observer = new MutationObserver(() => this.schedule());
    // The menu is teleported straight into <body>, and Vue may re-render its children.
    this.observer.observe(document.body, { childList: true, subtree: true });
    watch(
      () => [
        usePluginConfig().audioPipeline,
        losslessState.connected,
        losslessState.drm.fairplay_ready,
        { ...losslessState.quality },
        { ...losslessState.webAudio },
        losslessState.playback?.output,
        losslessState.ciderLoudness,
        losslessState.routing.reason,
      ],
      () => this.renderAll(),
      { deep: true }
    );
    this.attach();
  }

  private schedule() {
    if (this.scheduled) return;
    this.scheduled = true;
    requestAnimationFrame(() => {
      this.scheduled = false;
      this.attach();
    });
  }

  private attach() {
    if (this.page && !this.page.host.isConnected) this.closePage();
    if (this.outputs && !this.outputs.host.isConnected) this.closeOutputs();
    for (const menu of document.querySelectorAll<HTMLElement>(MENU)) {
      if (menu.querySelector(":scope > .qm-body")) this.attachPaged(menu);
      else this.attachSections(menu);
    }
  }

  /** Cider 4.1: a row after Output on the menu's main page. */
  private attachPaged(menu: HTMLElement) {
    const output = menu.querySelector<HTMLElement>('.qm-page > .qm-row[data-page="output"]');
    const row = menu.querySelector<HTMLElement>(`.${ROW_CLASS}`);
    // Sub-pages reuse the page element, so a row left behind there must go.
    if (row && row.previousElementSibling !== output) row.remove();
    if (!output) {
      this.attachOutputs(menu);
      return;
    }
    this.outputTitle = output.querySelector(".qm-row-text > span")?.textContent ?? "";
    if (!menu.querySelector(`.${ROW_CLASS}`)) {
      const scope = scopeAttrs(output);
      const next = el("button", `qm-row ${ROW_CLASS}`, scope) as HTMLButtonElement;
      next.type = "button";
      next.addEventListener("click", (e) => {
        e.stopPropagation();
        this.openPage(menu, true);
      });
      if (!IS_WINDOWS) loadAlsaDevices();
      output.after(next);
      this.renderRow(next, scope, output);
    }
    if (this.openPageOnAttach) {
      this.openPageOnAttach = false;
      this.openPage(menu, false);
    }
  }

  /** Cider 4.1 on Linux: the sound cards for exclusive output, under Cider's own devices. */
  private attachOutputs(menu: HTMLElement) {
    const title = [...menu.querySelectorAll(".qm-head-title")].find((t) => t.textContent === this.outputTitle);
    const page = title?.closest<HTMLElement>(".qm-page");
    if (this.outputs && this.outputs.host.parentElement !== page) this.closeOutputs();
    const devices = page?.querySelector<HTMLElement>(':scope > [role="radiogroup"]');
    if (IS_WINDOWS || !page || !devices || this.outputs) return;
    // Any of Cider's devices, also the one already picked, means the system output.
    devices.addEventListener("click", (e) => {
      if ((e.target as Element).closest('[role="radio"]')) setAlsaOutput(null);
    });
    const host = el("div", `qm-page ${OUTPUTS_CLASS}`, []);
    host.addEventListener("click", (e) => e.stopPropagation());
    const app = createApp(AlsaOutputs);
    app.mount(host);
    page.append(host);
    this.outputs = { app, host };
  }

  private closeOutputs() {
    this.outputs?.app.unmount();
    this.outputs?.host.remove();
    this.outputs = null;
  }

  private openPage(menu: HTMLElement, animate: boolean) {
    const body = menu.querySelector<HTMLElement>(":scope > .qm-body");
    const row = menu.querySelector<HTMLElement>(`.${ROW_CLASS}`);
    const main = row?.closest<HTMLElement>(".qm-page");
    if (!body || !row || !main || this.page?.host.isConnected) return;
    this.closePage();
    const host = el("div", `qm-page ${PAGE_CLASS}`, scopeAttrs(body));
    // Vue replaces clicked nodes; Cider would then take the click for one outside the menu.
    host.addEventListener("click", (e) => e.stopPropagation());
    const app = createApp(LosslessMenuPage, {
      scope: Object.fromEntries(scopeAttrs(row).map((name) => [name, ""])),
      onBack: () => {
        turnPage(body, host, main, -1, () => this.closePage());
        row.focus({ preventScroll: true });
      },
      onLeave: closeMenu,
    });
    app.mount(host);
    if (animate) turnPage(body, main, host, 1, () => body.append(host));
    else body.append(host);
    body.scrollTop = 0;
    host.querySelector<HTMLElement>(".qm-back")?.focus({ preventScroll: true });
    this.page = { app, host };
  }

  private closePage() {
    this.page?.app.unmount();
    this.page?.host.remove();
    this.page = null;
  }

  /** Cider 4.0: a section of its own between Output and the rest. */
  private attachSections(menu: HTMLElement) {
    if (menu.querySelector(`.${SECTION_CLASS}`)) return;
    const output = menu.querySelector(":scope > .vqm-section");
    if (!output) return;
    const scope = scopeAttrs(output);
    const divider = el("div", `vqm-divider ${SECTION_CLASS}-divider`, scope);
    const section = el("div", `vqm-section ${SECTION_CLASS}`, scope);
    output.after(divider, section);
    this.render(section, scope);

    const more = menu.querySelector(":scope > .vqm-more");
    if (more && !menu.querySelector(`.${SECTION_CLASS}-more`)) {
      const btn = el("button", `vqm-more ${SECTION_CLASS}-more`, scope, "Cider Lossless settings…");
      btn.addEventListener("click", openSettingsFromMenu);
      more.after(btn);
    }
  }

  private renderAll() {
    for (const section of document.querySelectorAll<HTMLElement>(`${MENU} .${SECTION_CLASS}`)) {
      this.render(section, scopeAttrs(section));
    }
    for (const row of document.querySelectorAll<HTMLElement>(`${MENU} .${ROW_CLASS}`)) {
      const output = row.previousElementSibling instanceof HTMLElement ? row.previousElementSibling : null;
      this.renderRow(row, scopeAttrs(row), output);
    }
  }

  /** Fills the 4.1 row: icon, title, status underneath, the mode as its value, and Output's chevron. */
  private renderRow(row: HTMLElement, scope: string[], output: HTMLElement | null) {
    const q = losslessState.quality;
    const mode = MODES.find((m) => m.value === (usePluginConfig().audioPipeline ?? "auto")) ?? MODES[0];
    const title = q.source === "engine" && q.label ? q.label : "Lossless";
    const lines = statusLines(false);
    const key = [mode.value, title, ...lines].join("|");
    if (row.dataset.key === key) return;
    row.dataset.key = key;

    const lead = el("span", "qm-row-lead", scope);
    const icon = output?.querySelector(".qm-row-lead svg")?.cloneNode(true) as SVGElement | undefined;
    if (icon) {
      // Cider's icon sprite; keep Output's own icon if this one isn't loaded.
      if (document.getElementById("ni-sound-waves")) icon.querySelector("use")?.setAttribute("href", "#ni-sound-waves");
      lead.appendChild(icon);
    }
    const text = el("span", "qm-row-text", scope);
    text.append(el("span", "", scope, title));
    for (const line of lines) {
      if (line) text.append(el("span", "qm-row-sub", scope, line));
    }
    const value = el("span", "qm-row-value", scope, mode.label);
    const chevron = output?.querySelector(".qm-row-trail")?.cloneNode(true);
    row.replaceChildren(lead, text, value, ...(chevron ? [chevron] : []));
  }

  private render(section: HTMLElement, scope: string[]) {
    const q = losslessState.quality;
    const mode = usePluginConfig().audioPipeline ?? "auto";
    const title = q.source === "engine" && q.label ? q.label : "Lossless";
    const lines = statusLines(true);
    // Rebuilding on every state tick would swallow clicks and flicker tooltips.
    const key = [mode, title, ...lines].join("|");
    if (section.dataset.key === key) return;
    section.dataset.key = key;

    const head = el("div", "vqm-section-title", scope, title);
    const seg = el("div", "vqm-segmented", scope);
    for (const m of MODES) {
      const b = el("button", `vqm-seg${m.value === mode ? " active" : ""}`, scope, m.label) as HTMLButtonElement;
      b.title = m.title;
      b.addEventListener("click", () => setPipelineMode(m.value));
      seg.appendChild(b);
    }
    const notes = lines.map((line) => el("div", "vqm-passthrough-note", scope, line));
    section.replaceChildren(head, seg, ...notes);
  }
}
