import { useCider, useCiderAudio } from "@ciderapp/pluginkit";
import { AtmosRoutingMode, RoutingDecision } from "./state";

/**
 * Inspects Cider's config and CiderAudio runtime to determine whether Dolby Atmos /
 * Spatial Audio playback is currently enabled in Cider.
 */
export function isCiderAtmosEnabled(): boolean {
  try {
    const cider = useCider() as any;
    const cfg = cider?.config;

    // Check known Cider 2/3/4 config paths for Atmos / Spatial Audio
    const candidates: unknown[] = [
      cfg?.audio?.dolbyAtmos,
      cfg?.audio?.atmos,
      cfg?.audio?.spatialAudio,
      cfg?.audio?.spatial,
      cfg?.audio?.atmosEnabled,
      cfg?.playback?.dolbyAtmos,
      cfg?.playback?.atmos,
      cfg?.playback?.spatialAudio,
      cfg?.general?.dolbyAtmos,
      cfg?.general?.atmos,
      cfg?.audioLabs?.spatial,
      cfg?.audioLabs?.dolbyAtmos,
      cfg?.audioLabs?.atmos,
    ];

    for (const val of candidates) {
      if (val === true) return true;
      if (typeof val === "string") {
        const lower = val.toLowerCase();
        if (lower === "on" || lower === "always" || lower === "auto" || lower === "atmos" || lower === "enabled") {
          return true;
        }
      }
    }

    // Check Cider's Pinia appleMusicStore / audioStore if exposed
    const store = (globalThis as any)?.__PLUGINSYS__?.Stores?.appleMusicStore;
    if (store?.atmosEnabled === true || store?.dolbyAtmos === true || store?.spatialAudio === true) {
      return true;
    }

    // Check CiderAudio AudioLabs spatializer state
    const audio = useCiderAudio() as any;
    if (audio?.atmosEnabled === true || audio?.spatialEnabled === true) {
      return true;
    }
  } catch {
    // Host not initialized yet
  }

  return false;
}

/**
 * Checks whether the current Apple Music media item advertises Dolby Atmos
 * in its `attributes.audioTraits`.
 */
export function doesTrackHaveAtmos(item: any): boolean {
  const traits: unknown = item?.attributes?.audioTraits ?? item?.audioTraits;
  if (!Array.isArray(traits)) return false;
  return traits.some(
    (t) => typeof t === "string" && (t.toLowerCase() === "atmos" || t.toLowerCase() === "spatial")
  );
}

/**
 * Decides whether to route playback to Cider (for Dolby Atmos) or to the
 * local Rust Lossless engine (for ALAC).
 */
export function decidePlaybackRoute(
  item: any,
  mode: AtmosRoutingMode,
  engineReady: boolean
): RoutingDecision {
  const atmosEnabled = isCiderAtmosEnabled();
  const trackHasAtmos = doesTrackHaveAtmos(item);

  if (mode === "force-cider") {
    return {
      route: "cider",
      reason: "Forced Cider playback in settings",
      atmosEnabled,
      trackHasAtmos,
    };
  }

  if (mode === "always-cider-when-atmos-on" && atmosEnabled) {
    return {
      route: "cider",
      reason: "Cider Atmos is enabled",
      atmosEnabled,
      trackHasAtmos,
    };
  }

  if (mode === "auto" && atmosEnabled && trackHasAtmos) {
    return {
      route: "cider",
      reason: "Cider Atmos is enabled and track supports Dolby Atmos",
      atmosEnabled,
      trackHasAtmos,
    };
  }

  if (!engineReady) {
    return {
      route: "cider",
      reason: "Lossless engine not ready (offline or FairPlay signed out)",
      atmosEnabled,
      trackHasAtmos,
    };
  }

  return {
    route: "lossless",
    reason: atmosEnabled
      ? "Cider Atmos is enabled, but track has no Atmos mix — playing ALAC Lossless"
      : "Playing ALAC Lossless via Rust engine",
    atmosEnabled,
    trackHasAtmos,
  };
}
