import { currentContainer } from "./cider";

// Which song, album or playlist a menu of Cider belongs to. Cider 4.1 hands a plugin's menu entry the
// entry itself instead of the item, and album cards carry no ID in the page. But whenever Cider opens
// a menu, and already when the right button goes down, it asks Apple whether that item is a favorite
// and in the library. So the item is the one Cider last asked about before the menu opened. A song's
// row has its ID in the page, but the album and artist names in it open menus of their own.

export interface MediaRef {
  type: string;
  id: string;
}

interface Gesture {
  time: number;
  button: number;
  target: Element;
}

interface Asked extends MediaRef {
  time: number;
}

/** Cider asks right away; anything it asks for later is about something else. */
const ASKS_WITHIN_MS = 1500;
/** Cider keeps an answer this long, and doesn't ask again when the same menu is reopened. */
const REMEMBERED_MS = 5500;
/** How long to wait for a new question before trusting what is known already. */
const SETTLE_MS = 700;
const GIVE_UP_MS = 2500;
const POLL_MS = 50;

const CARD = ".mediaitem-card, .ri-shelf-item, .hero-card, .powerswoosh, [data-item-id]";
/** Names in a song's row that open the menu of the album or artist instead. */
const LINK =
  ".albumLink, .artist-text, .title-album, .album-section > .title-with-badges, .artist-section > .title-with-badges";
const HEADER = ".album-playback-actions";

const gestures: Gesture[] = [];
const askedAbout = new WeakMap<Element, Asked>();
let menuGesture: Gesture | null = null;

/** Reads the item from Cider's question about it, such as `/v1/catalog/us/albums/1?fields=…inFavorites…`. */
export function askedItem(href: string): MediaRef | null {
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return null;
  }
  const fields = url.searchParams.get("fields")?.split(",") ?? [];
  if (!fields.includes("inFavorites") || !fields.includes("canEdit")) return null;
  const m = /^\/v1\/(?:catalog\/[a-z]{2}|me\/(library))\/([a-z-]+)\/([^/]+)$/.exec(url.pathname);
  return m && { type: (m[1] ? "library-" : "") + m[2], id: decodeURIComponent(m[3]) };
}

function anchor(target: Element): Element {
  return target.closest(`${LINK}, ${CARD}`) ?? target;
}

function remember(gesture: Gesture) {
  gestures.push(gesture);
  if (gestures.length > 20) gestures.shift();
}

function noteRequest(href: string, time: number) {
  const item = askedItem(href);
  const gesture = item && [...gestures].reverse().find((g) => g.time <= time);
  if (!item || !gesture || time - gesture.time > ASKS_WITHIN_MS) return;
  const el = anchor(gesture.target);
  // The press also makes the row around an album's name ask about its song.
  if (el.matches(LINK) && /songs|music-videos/.test(item.type)) return;
  // Requests are reported when they finish. The one that started last is the menu's own.
  if ((askedAbout.get(el)?.time ?? -1) <= time) askedAbout.set(el, { ...item, time });
}

/** Starts watching what menus are opened on. */
export function watchContextMenus() {
  const listen = (type: string, handler: (ev: MouseEvent, target: Element) => void) =>
    document.addEventListener(
      type,
      (ev) => {
        if (ev.target instanceof Element) handler(ev as MouseEvent, ev.target);
      },
      { capture: true, passive: true }
    );
  listen("pointerdown", (ev, target) => remember({ time: ev.timeStamp, button: ev.button, target }));
  // The menu key opens menus without a pointer.
  listen("contextmenu", (ev, target) => {
    const last = gestures.at(-1);
    if (last?.button !== 2 || ev.timeStamp - last.time > ASKS_WITHIN_MS) {
      remember({ time: ev.timeStamp, button: 2, target });
    }
  });
  new PerformanceObserver((list) => {
    for (const entry of list.getEntries()) noteRequest(entry.name, entry.startTime);
  }).observe({ type: "resource" });
}

/** To be called while Cider builds a menu. The click on the menu's entry is a gesture of its own. */
export function contextMenuOpening() {
  menuGesture = gestures.at(-1) ?? null;
}

/** The item the menu was opened on, or null if Cider gave no sign of it. */
export async function contextMenuItem(): Promise<MediaRef | null> {
  const gesture = menuGesture;
  if (!gesture) return null;
  const el = anchor(gesture.target);
  const { itemId, itemType } = (el as HTMLElement).dataset;
  if (itemId && itemType) return { type: itemType, id: itemId };
  for (let waited = 0; waited < GIVE_UP_MS; waited += POLL_MS) {
    const asked = askedAbout.get(el);
    const fresh = asked && asked.time >= gesture.time;
    if (fresh || (asked && waited >= SETTLE_MS && gesture.time - asked.time < REMEMBERED_MS)) {
      return { type: asked.type, id: asked.id };
    }
    if (waited >= SETTLE_MS && gesture.target.closest(HEADER)) return currentContainer();
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
  return null;
}
