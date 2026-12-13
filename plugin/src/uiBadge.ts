import { losslessState } from "./state";

const BADGE_ID = "cider-lossless-inline-badge";
const STYLE_ID = "cider-lossless-inline-styles";

const BADGE_CSS = `
#${BADGE_ID} {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 2px 9px;
  border-radius: 6px;
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.02em;
  line-height: 1.4;
  cursor: pointer;
  user-select: none;
  transition: background 0.18s ease, border-color 0.18s ease, opacity 0.18s ease;
  backdrop-filter: blur(8px);
  white-space: nowrap;
  z-index: 9999;
}
#${BADGE_ID}.cl-lossless {
  background: rgba(250, 45, 72, 0.16);
  border: 1px solid rgba(250, 45, 72, 0.45);
  color: #ff6b81;
}
#${BADGE_ID}.cl-hires {
  background: linear-gradient(135deg, rgba(255, 196, 0, 0.22), rgba(255, 136, 0, 0.2));
  border: 1px solid rgba(255, 196, 0, 0.55);
  color: #ffd166;
}
#${BADGE_ID}.cl-atmos {
  background: rgba(56, 189, 248, 0.16);
  border: 1px solid rgba(56, 189, 248, 0.45);
  color: #7dd3fc;
}
#${BADGE_ID}.cl-aac, #${BADGE_ID}.cl-idle {
  background: rgba(255, 255, 255, 0.08);
  border: 1px solid rgba(255, 255, 255, 0.16);
  color: rgba(255, 255, 255, 0.72);
}
#${BADGE_ID} .cl-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: currentColor;
  flex-shrink: 0;
}
#${BADGE_ID} .cl-detail {
  opacity: 0.88;
  font-weight: 500;
}
#${BADGE_ID}.cl-floating {
  position: fixed;
  bottom: 14px;
  right: 18px;
  box-shadow: 0 4px 16px rgba(0, 0, 0, 0.35);
}
`;

/**
 * Manages an inline Apple-Music-style quality & bitrate badge in Cider's player UI,
 * dynamically updating whenever codec, bitrate, sample rate, bit depth, or Atmos routing changes.
 */
export class PlayerUiBadge {
  private el: HTMLDivElement | null = null;
  private observer: MutationObserver | null = null;
  private onClick: () => void;
  private enabled = true;

  constructor(onClick: () => void) {
    this.onClick = onClick;
  }

  setEnabled(enabled: boolean) {
    this.enabled = enabled;
    if (!enabled) {
      this.remove();
    } else {
      this.ensureMounted();
      this.update();
    }
  }

  start() {
    this.injectStyles();
    this.ensureMounted();
    this.update();

    this.observer = new MutationObserver(() => {
      if (this.enabled && (!this.el || !document.contains(this.el))) {
        this.ensureMounted();
        this.update();
      }
    });
    this.observer.observe(document.body, { childList: true, subtree: true });
  }

  stop() {
    this.observer?.disconnect();
    this.observer = null;
    this.remove();
  }

  private injectStyles() {
    if (document.getElementById(STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent = BADGE_CSS;
    document.head.appendChild(style);
  }

  private remove() {
    if (this.el) {
      this.el.remove();
      this.el = null;
    }
  }

  private findHostContainer(): { container: Element; floating: boolean } {
    // Try known Cider player bar / LCD / audio metadata containers across Cider 2/3/4
    const selectors = [
      ".lcd-player .track-info",
      ".player-bar .player-info",
      ".cider-player-bar .player-right",
      ".chrome-player .right-controls",
      "[data-testid='player-bar']",
      ".mojave-player-right",
    ];
    for (const sel of selectors) {
      const match = document.querySelector(sel);
      if (match) {
        return { container: match, floating: false };
      }
    }
    return { container: document.body, floating: true };
  }

  private ensureMounted() {
    if (!this.enabled) return;
    if (this.el && document.contains(this.el)) return;

    const existing = document.getElementById(BADGE_ID) as HTMLDivElement | null;
    if (existing) {
      this.el = existing;
      return;
    }

    const { container, floating } = this.findHostContainer();
    const div = document.createElement("div");
    div.id = BADGE_ID;
    div.title = "Cider Lossless — Click for audio quality & engine details";
    div.addEventListener("click", () => this.onClick());
    if (floating) {
      div.classList.add("cl-floating");
    }
    container.appendChild(div);
    this.el = div;
  }

  update() {
    if (!this.enabled) return;
    this.ensureMounted();
    if (!this.el) return;

    const q = losslessState.quality;
    const isFloating = this.el.classList.contains("cl-floating");
    this.el.className = isFloating ? "cl-floating" : "";

    if (q.source === "lossless") {
      this.el.classList.add(q.isHiRes ? "cl-hires" : "cl-lossless");
    } else if (q.source === "cider-atmos") {
      this.el.classList.add("cl-atmos");
    } else if (q.source === "cider-aac") {
      this.el.classList.add("cl-aac");
    } else {
      this.el.classList.add("cl-idle");
    }

    const detail = q.detailLine ? `<span class="cl-detail">${escapeHtml(q.detailLine)}</span>` : "";
    this.el.innerHTML = `<span class="cl-dot"></span><span>${escapeHtml(q.badgeLabel)}</span>${detail}`;
  }
}

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}
