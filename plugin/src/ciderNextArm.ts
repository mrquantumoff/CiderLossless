import {
  ciderAudioFeatures,
  ciderHasNextElement,
  ciderNextTrackCandidate,
  ciderRemainingSec,
  isCiderPlaying,
  preloadCiderNext,
} from "./cider";

// Cider prepares the next track's handoff when the queue moves: a seamless append when
// Crossfade and Automix are off, a second audio element when either is on. Turning Crossfade
// or Automix on mid-song keeps the seamless handoff, so that song can't crossfade. Asking for
// the next track again makes Cider build the element.

const MISSING_ELEMENT_GRACE_MS = 3000;
/** Too close to the end to rebuild the handoff without disturbing it. */
const MIN_REMAINING_SEC = 4;

export class CiderNextArmer {
  private missingSince = 0;
  private armedKey: string | null = null;

  /** Call on every bridge tick while lossless plays through Cider's pipeline. */
  tick(currentTrackId: string | null, transitionActive: boolean): void {
    if (!currentTrackId || transitionActive || !isCiderPlaying()) {
      this.missingSince = 0;
      return;
    }
    const next = ciderNextTrackCandidate();
    if (!next || next.catalogId === currentTrackId) return;
    const key = `${currentTrackId}>${next.catalogId}`;
    const now = Date.now();
    const features = ciderAudioFeatures();
    const remaining = ciderRemainingSec();
    const crossfadeLead = features.crossfade ? features.crossfadeDurationSec : 0;
    if (remaining !== null && remaining < MIN_REMAINING_SEC + crossfadeLead) return;

    if (!(features.crossfade || features.automix) || ciderHasNextElement()) {
      this.missingSince = 0;
      return;
    }
    if (!this.missingSince) this.missingSince = now;
    if (now - this.missingSince < MISSING_ELEMENT_GRACE_MS || this.armedKey === key) return;

    this.armedKey = key;
    this.missingSince = 0;
    console.debug("[CiderLossless] Asking Cider to load the next track for a crossfade", next.catalogId);
    preloadCiderNext(next.catalogId, next.item).catch((e) =>
      console.warn("[CiderLossless] Cider next-track preload failed:", e)
    );
  }
}
