import { watch } from "vue";
import { losslessState } from "./state";

// Cider renders its now-playing badges (Cider Audio, music video, ...) as `.al-badge`
// children of `.c-metadata .badge-container`, in both the player LCD and the now-playing
// view. The quality badge joins that row using Cider's own classes and icons. Cider's
// styles are scoped with build-specific `data-v-*` attributes, so they are copied from
// the live DOM rather than hard-coded.

const CONTAINER = ".c-metadata .badge-container";
const BADGE_CLASS = "clossless-quality";
const STYLE_ID = "clossless-quality-style";
const LOSSLESS_ICON = "/cider-assets/lossless.svg";
const ATMOS_ICON = "/cider-assets/cider-audio/spatialization.svg";

const CSS = `
.${BADGE_CLASS} { cursor: pointer; }
.${BADGE_CLASS}.is-hires { box-shadow: inset 0 0 0 1px rgba(255, 196, 0, 0.75) !important; }
.${BADGE_CLASS}.is-hires ._svg-icon { background-color: #ffcf4d !important; opacity: 1 !important; }
.${BADGE_CLASS}.is-text {
  width: auto !important; min-width: 16px; padding: 0 5px; border-radius: 8px !important;
  font-size: 9.5px; font-weight: 700; line-height: 16px; letter-spacing: 0.02em;
  color: var(--nowPlaying-textColor1, #fff); opacity: 0.9;
}
/* Lossless icon plus "24/44.1". */
.${BADGE_CLASS}.has-format {
  display: inline-flex !important; align-items: center; gap: 5px;
  width: auto !important; padding: 0 7px 0 6px; border-radius: 999px !important;
}
.${BADGE_CLASS} .clossless-format {
  font-size: 9.5px; font-weight: 700; line-height: 1; letter-spacing: 0.01em;
  font-variant-numeric: tabular-nums; white-space: nowrap;
  color: currentColor; opacity: 0.85;
}
.${BADGE_CLASS}.is-hires .clossless-format { color: #ffcf4d; opacity: 1; }
.${BADGE_CLASS} .clossless-bitperfect {
  display: inline-block; flex: none;
  width: 9px; height: 9px; margin-left: -1px; background-color: currentColor; opacity: 0.85;
  -webkit-mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'%3E%3Cpath d='M4 12.5l5 5L20 6.5' fill='none' stroke='%23000' stroke-width='3.4' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") center / contain no-repeat;
  mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'%3E%3Cpath d='M4 12.5l5 5L20 6.5' fill='none' stroke='%23000' stroke-width='3.4' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") center / contain no-repeat;
}
.${BADGE_CLASS}.is-hires .clossless-bitperfect { background-color: #ffcf4d; opacity: 1; }
/* Cider's own quality badge would describe its muted stream; ours replaces it. */
.badge-container.clossless-owns-quality > .quality-badge,
.badge-container.clossless-owns-quality > .al-badge.clossless-native-quality { display: none !important; }
`;

/** "24/44.1" for lossless streams with known bit depth and sample rate, else null. */
export function formatShort(bitDepth: number | null, sampleRateHz: number | null): string | null {
  if (!bitDepth || !sampleRateHz) return null;
  const khz = sampleRateHz / 1000;
  return `${bitDepth}/${Number.isInteger(khz) ? khz : khz.toFixed(1)}`;
}

function scopeAttrs(el: Element | null): string[] {
  return el ? [...el.attributes].map((a) => a.name).filter((n) => n.startsWith("data-v-")) : [];
}

export class QualityBadge {
  private observer: MutationObserver | null = null;
  private tooltip: HTMLElement | null = null;
  private enabled = true;
  private showFormat = true;
  private scheduled = false;

  constructor(private readonly onClick: () => void) {}

  start() {
    if (!document.getElementById(STYLE_ID)) {
      const style = document.createElement("style");
      style.id = STYLE_ID;
      style.textContent = CSS;
      document.head.appendChild(style);
    }
    // Vue drops foreign nodes when it re-renders the row, so re-attach on DOM changes.
    this.observer = new MutationObserver(() => this.schedule());
    this.observer.observe(document.body, { childList: true, subtree: true });
    watch(
      () => [
        losslessState.webAudio.active,
        losslessState.playback?.output?.bit_perfect,
        losslessState.playback?.output?.reasons?.join("|"),
      ],
      () => this.render()
    );
    this.render();
  }

  setEnabled(enabled: boolean, showFormat = this.showFormat) {
    this.enabled = enabled;
    this.showFormat = showFormat;
    this.render();
  }

  private isBitPerfect(): boolean {
    return (
      losslessState.quality.source === "engine" &&
      !losslessState.webAudio.active &&
      losslessState.playback?.output?.bit_perfect === true
    );
  }

  private tooltipSuffix(): string {
    if (losslessState.quality.source !== "engine") return "";
    if (losslessState.webAudio.active) return " · Cider Audio";
    const out = losslessState.playback?.output;
    if (!out) return "";
    if (out.bit_perfect) return " · Bit-perfect";
    return out.reasons.length ? ` · Not bit-perfect (${out.reasons.join(", ")})` : " · Not bit-perfect";
  }

  private formatText(): string | null {
    const q = losslessState.quality;
    if (!this.showFormat || (q.kind !== "lossless" && q.kind !== "hi-res")) return null;
    return formatShort(q.bitDepth, q.sampleRateHz);
  }

  update() {
    this.render();
  }

  private schedule() {
    if (this.scheduled) return;
    this.scheduled = true;
    requestAnimationFrame(() => {
      this.scheduled = false;
      this.render();
    });
  }

  private render() {
    const q = losslessState.quality;
    const show = this.enabled && q.kind !== "none";
    for (const container of document.querySelectorAll(CONTAINER)) {
      let badge = container.querySelector<HTMLElement>(`:scope > .${BADGE_CLASS}`);
      container.classList.toggle("clossless-owns-quality", show);
      this.markNativeQuality(container);
      if (!show) {
        badge?.remove();
        continue;
      }
      const key = `${q.kind}|${q.label}|${this.formatText() ?? ""}|${this.isBitPerfect()}`;
      if (!badge || badge.dataset.key !== key) {
        badge?.remove();
        badge = this.createBadge(container);
        badge.dataset.key = key;
        container.prepend(badge);
      } else if (container.firstElementChild !== badge) {
        container.prepend(badge);
      }
      badge.setAttribute("aria-label", `${q.label}${q.detail ? `: ${q.detail}` : ""}`);
    }
    if (!show) this.hideTooltip();
  }

  /** Tags Cider's own lossless/Atmos `.al-badge` so CSS can hide it while ours is shown. */
  private markNativeQuality(container: Element) {
    for (const el of container.querySelectorAll(":scope > .al-badge:not(.clossless-quality)")) {
      const icon = el.querySelector<HTMLElement>("._svg-icon");
      const url = icon?.style.getPropertyValue("--svgUrl") ?? "";
      const isQuality = url.includes("lossless.svg") || /spatial/i.test(icon?.getAttribute("name") ?? "");
      el.classList.toggle("clossless-native-quality", isQuality);
    }
  }

  private createBadge(container: Element): HTMLElement {
    const q = losslessState.quality;
    const sibling = container.querySelector(":scope > .al-badge:not(.clossless-quality)");
    const siblingIcon = sibling?.querySelector("._svg-icon") ?? null;

    const badge = document.createElement("div");
    for (const attr of scopeAttrs(container)) badge.setAttribute(attr, "");
    badge.className = `al-badge ${BADGE_CLASS}`;
    badge.setAttribute("role", "button");
    badge.tabIndex = 0;

    if (q.kind === "aac") {
      badge.classList.add("is-text");
      badge.textContent = q.bitrateKbps ? String(q.bitrateKbps) : "AAC";
    } else {
      const icon = document.createElement("div");
      // The icon keeps its own component scope (the mask-image rule) plus the row's.
      for (const attr of new Set([...scopeAttrs(siblingIcon), ...scopeAttrs(container)])) icon.setAttribute(attr, "");
      icon.className = "_svg-icon";
      icon.setAttribute("sfc-name", "SVGIcon");
      icon.style.setProperty("--svgUrl", `url("${q.kind === "atmos" ? ATMOS_ICON : LOSSLESS_ICON}")`);
      if (!siblingIcon) this.applyFallbackIconStyle(icon);
      badge.appendChild(icon);
      if (q.kind === "hi-res") badge.classList.add("is-hires");
      const format = this.formatText();
      if (format) {
        const text = document.createElement("span");
        text.className = "clossless-format";
        text.textContent = format;
        badge.classList.add("has-format");
        badge.appendChild(text);
      }
      if (this.isBitPerfect()) {
        const check = document.createElement("span");
        check.className = "clossless-bitperfect";
        badge.classList.add("has-format");
        badge.appendChild(check);
      }
    }

    badge.addEventListener("click", (e) => {
      e.stopPropagation();
      this.hideTooltip();
      this.onClick();
    });
    badge.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        this.onClick();
      }
    });
    badge.addEventListener("mouseenter", () => this.showTooltip(badge));
    badge.addEventListener("mouseleave", () => this.hideTooltip());
    return badge;
  }

  /** Used only when no Cider badge is present to borrow the icon component's scoped style from. */
  private applyFallbackIconStyle(icon: HTMLElement) {
    Object.assign(icon.style, {
      width: "12px",
      height: "12px",
      backgroundColor: "currentColor",
      maskImage: "var(--svgUrl)",
      webkitMaskImage: "var(--svgUrl)",
      maskSize: "contain",
      maskRepeat: "no-repeat",
      maskPosition: "center",
    } as Partial<CSSStyleDeclaration>);
  }

  /** Cider's own tooltip look, borrowed via its `.c-tooltip` scope attribute. */
  private showTooltip(anchor: HTMLElement) {
    this.hideTooltip();
    const q = losslessState.quality;
    const scope = scopeAttrs(document.querySelector(".c-tooltip-anchor"));
    const tip = document.createElement("div");
    tip.className = "c-tooltip";
    for (const attr of scope) tip.setAttribute(attr, "");
    Object.assign(tip.style, { position: "fixed", zIndex: "10000", visibility: "hidden" });
    const content = document.createElement("span");
    content.className = "c-tooltip__content";
    for (const attr of scope) content.setAttribute(attr, "");
    content.textContent = (q.detail ? `${q.label} (${q.detail})` : q.label) + this.tooltipSuffix();
    tip.appendChild(content);
    document.body.appendChild(tip);

    const a = anchor.getBoundingClientRect();
    const t = tip.getBoundingClientRect();
    const left = Math.min(Math.max(8, a.left + a.width / 2 - t.width / 2), window.innerWidth - t.width - 8);
    const top = a.top - t.height - 8 >= 8 ? a.top - t.height - 8 : a.bottom + 8;
    Object.assign(tip.style, { left: `${left}px`, top: `${top}px`, visibility: "visible" });
    this.tooltip = tip;
  }

  private hideTooltip() {
    this.tooltip?.remove();
    this.tooltip = null;
  }
}
