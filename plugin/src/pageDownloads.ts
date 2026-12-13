import { currentContainer, fetchContainerAudioTraits, type ContainerRef } from "./cider";
import { downloadContextItem } from "./downloadActions";

// Download buttons on album/playlist pages and song rows, plus a Lossless / Hi-Res chip in an
// album's metadata row. Markup and scoped `data-v-*` attributes come from the live DOM of
// Cider 4 (checked on album, playlist and library Songs pages):
//   album/playlist header: .album-playback-actions > button.chrome-btn (album) | button.chrome-button (playlist)
//   album metadata:        .album-details > .meta-chips > .meta-chip
//   song rows:             .ri-list-item[data-item-type] (> .time | .time-section)
//                          .library-song-item[data-item-type] (> .fcol[fcol-type=time])

const STYLE_ID = "clossless-page-downloads-style";
const HEADER_BTN = "clossless-dl-header";
const ROW_BTN = "clossless-dl-row";
const CHIP = "clossless-quality-chip";
const LOSSLESS_ICON = "/cider-assets/lossless.svg";
const SONG_TYPES = new Set(["songs", "library-songs"]);

const CSS = `
.${ROW_BTN} {
  display: inline-grid; place-items: center; flex: none;
  width: 28px; height: 28px; padding: 0; margin: 0 4px 0 0;
  border: 0; border-radius: 50%; background: transparent; color: inherit;
  cursor: pointer; opacity: 0; transition: opacity .12s ease, background .12s ease;
}
.${ROW_BTN} svg { width: 16px; height: 16px; }
.${ROW_BTN}:hover { background: color-mix(in srgb, currentColor 14%, transparent); }
:is(.ri-list-item, .library-song-item):is(:hover, :focus-within, .selected) .${ROW_BTN},
.${ROW_BTN}:focus-visible { opacity: .85; }
.library-song-item .fcol[fcol-type="time"] .fcol-text { display: flex; align-items: center; justify-content: flex-end; }
.${CHIP} .clossless-chip-icon {
  width: 13px; height: 13px; flex: none; background-color: currentColor;
  -webkit-mask: url("${LOSSLESS_ICON}") center / contain no-repeat;
  mask: url("${LOSSLESS_ICON}") center / contain no-repeat;
}
.meta-chip.${CHIP}.is-hires, .meta-chip.${CHIP}.is-hires > span { color: #ffcf4d !important; }
`;

function scopeAttrs(el: Element | null): string[] {
  return el ? [...el.attributes].map((a) => a.name).filter((n) => n.startsWith("data-v-")) : [];
}

function copyScope(from: Element | null, to: Element) {
  for (const attr of scopeAttrs(from)) to.setAttribute(attr, "");
}

function downloadIcon(size: string, scopeFrom?: Element | null): HTMLElement {
  const wrap = document.createElement("div");
  wrap.className = "nucleo-icon";
  wrap.dataset.iconName = "download";
  copyScope(scopeFrom ?? null, wrap);
  wrap.innerHTML = `<svg class="_svg-icon" fill="currentColor" aria-hidden="true" style="width:${size};height:${size}"><use href="#ni-download"></use></svg>`;
  return wrap;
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

export class PageDownloads {
  private observer: MutationObserver | null = null;
  private frame = 0;
  private traits = new Map<string, Promise<Quality>>();

  start() {
    if (!document.getElementById(STYLE_ID)) {
      const style = document.createElement("style");
      style.id = STYLE_ID;
      style.textContent = CSS;
      document.head.appendChild(style);
    }
    this.observer = new MutationObserver(() => this.schedule());
    this.observer.observe(document.body, { childList: true, subtree: true });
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

  private injectHeaders() {
    for (const actions of document.querySelectorAll(".album-playback-actions")) {
      if (actions.querySelector(`:scope > .${HEADER_BTN}`)) continue;
      const template = actions.querySelector(":scope > button.chrome-btn, :scope > button.chrome-button");
      if (!template) continue;
      actions.appendChild(this.headerButton(template));
    }
    // The chip only belongs to the active tab's album; other tabs keep theirs.
    const ref = currentContainer();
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

  private headerButton(template: Element): HTMLButtonElement {
    // A copy of the shuffle button keeps Cider's look (album pages use `c-btn chrome-btn`,
    // playlist pages `chrome-button`) without its Vue listeners; only the glyph is swapped.
    const btn = template.cloneNode(true) as HTMLButtonElement;
    btn.classList.add(HEADER_BTN);
    btn.removeAttribute("sfc-name");
    btn.removeAttribute("aria-busy");
    btn.type = "button";
    btn.title = "Download Lossless";
    btn.setAttribute("aria-label", "Download Lossless");
    const glyph = btn.querySelector(".busy-glyph, .nucleo-icon, i.q-icon, svg");
    const scope = template.querySelector(".nucleo-icon") ?? template.querySelector("svg");
    const icon = downloadIcon(btn.classList.contains("chrome-btn") ? "1.4em" : "24px", scope);
    if (glyph) glyph.replaceWith(icon);
    else (btn.querySelector(".c-btn--slot, .chrome-button-accent") ?? btn).appendChild(icon);
    btn.addEventListener("click", (ev) => {
      swallow(ev);
      const ref = currentContainer();
      if (!ref) return;
      let header: Element | null = btn.parentElement;
      while (header && !header.querySelector(".title-text")) header = header.parentElement;
      const name = header?.querySelector(".title-text")?.textContent?.trim() || undefined;
      void downloadContextItem({ id: ref.id, type: ref.type, attributes: { name } });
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

  private injectRows() {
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
    }
  }

  private rowButton(row: HTMLElement): HTMLButtonElement {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = ROW_BTN;
    btn.dataset.itemId = row.dataset.itemId ?? "";
    btn.title = "Download Lossless";
    btn.setAttribute("aria-label", "Download Lossless");
    btn.appendChild(downloadIcon("16px", row.querySelector(".nucleo-icon")));
    for (const evName of ["mousedown", "dblclick", "pointerdown"]) btn.addEventListener(evName, (ev) => ev.stopPropagation());
    btn.addEventListener("click", (ev) => {
      swallow(ev);
      const name = row.querySelector(".title-text")?.textContent?.trim() || undefined;
      void downloadContextItem({ id: row.dataset.itemId, type: row.dataset.itemType, attributes: { name } });
    });
    return btn;
  }
}
