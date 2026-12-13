import { isCiderAtmosEnabled } from "./cider";
import { AtmosRoutingMode, losslessState, RoutingDecision } from "./state";

export function doesTrackHaveAtmos(item: any): boolean {
  const traits: unknown = item?.attributes?.audioTraits;
  return Array.isArray(traits) && traits.some((t) => t === "atmos" || t === "spatial");
}

/**
 * False only when Cider lists the track's audio traits and none is lossless. Traits are often
 * missing while a queue item is still loading (or for some sources); then the engine is asked
 * anyway and falls back to Cider if the catalog has no ALAC stream.
 */
function trackMayHaveLossless(item: any): boolean {
  const traits: unknown = item?.attributes?.audioTraits;
  if (!Array.isArray(traits) || traits.length === 0) return true;
  return traits.some((t) => t === "lossless" || t === "hi-res-lossless");
}

/** Atmos tracks go to Cider when Cider's Atmos is on; everything lossless goes to the engine. */
export function decidePlaybackRoute(item: any, mode: AtmosRoutingMode): RoutingDecision {
  const atmosEnabled = isCiderAtmosEnabled();
  const cider = (reason: string): RoutingDecision => ({ route: "cider", reason });

  if (mode === "force-cider") return cider("Lossless engine is turned off in settings");
  if (mode === "always-cider-when-atmos-on" && atmosEnabled) return cider("Cider's Dolby Atmos is on");
  if (mode === "auto" && atmosEnabled && doesTrackHaveAtmos(item)) return cider("Dolby Atmos track with Atmos on in Cider");
  if (!trackMayHaveLossless(item)) return cider("This track has no lossless version");
  if (!losslessState.connected) return cider("Lossless engine is not running");
  if (!losslessState.drm.fairplay_ready) return cider("Sign in to the lossless engine to play ALAC");
  return { route: "lossless", reason: "Playing ALAC through the lossless engine" };
}
