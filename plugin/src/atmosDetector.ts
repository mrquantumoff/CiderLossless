import { isCiderAtmosEnabled } from "./cider";
import { AtmosRoutingMode, losslessState, RoutingDecision } from "./state";

export function doesTrackHaveAtmos(item: any): boolean {
  const traits: unknown = item?.attributes?.audioTraits;
  return Array.isArray(traits) && traits.some((t) => t === "atmos" || t === "spatial");
}

function trackHasLossless(item: any): boolean {
  const traits: unknown = item?.attributes?.audioTraits;
  return Array.isArray(traits) && traits.some((t) => t === "lossless" || t === "hi-res-lossless");
}

/** Atmos tracks go to Cider when Cider's Atmos is on; everything lossless goes to the engine. */
export function decidePlaybackRoute(item: any, mode: AtmosRoutingMode): RoutingDecision {
  const atmosEnabled = isCiderAtmosEnabled();
  const cider = (reason: string): RoutingDecision => ({ route: "cider", reason });

  if (mode === "force-cider") return cider("Lossless engine is turned off in settings");
  if (mode === "always-cider-when-atmos-on" && atmosEnabled) return cider("Cider's Dolby Atmos is on");
  if (mode === "auto" && atmosEnabled && doesTrackHaveAtmos(item)) return cider("Dolby Atmos track with Atmos on in Cider");
  if (!trackHasLossless(item)) return cider("This track has no lossless version");
  if (!losslessState.connected) return cider("Lossless engine is not running");
  if (!losslessState.drm.fairplay_ready) return cider("Sign in to the lossless engine to play ALAC");
  return { route: "lossless", reason: "Playing ALAC through the lossless engine" };
}
