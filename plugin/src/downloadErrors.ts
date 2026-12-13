import type { FailureNote } from "./state";

// Engine errors are written for logs ("Catalog lookup failed: Apple Music catalog API returned
// status 404"). These rules turn the ones users actually hit into a reason and what to do next.
const RULES: ReadonlyArray<readonly [RegExp, string]> = [
  [/needs FFmpeg/i, "Hi-Res above 96 kHz needs FFmpeg. Install ffmpeg or download as WAV."],
  [/FFmpeg FLAC encoding is enabled but/i, "FFmpeg is enabled but not installed. Install ffmpeg or turn it off in Settings."],
  [/Catalog lookup failed:.*status 404/i, "Apple Music no longer has this song, or it is not available in your region."],
  [/Library track lookup failed:.*status 404/i, "This library song isn't in the Apple Music catalog (uploaded or removed)."],
  [/status 40[13]|user token/i, "Apple Music sign-in expired. Sign in again and retry."],
  [/FairPlay key context/i, "Apple rejected the decryption key. Retry it."],
  [/FairPlay DRM is not ready/i, "Playback engine isn't signed in yet. Sign in, then retry."],
  [/HLS master playlist|Variant selection/i, "Apple Music has no lossless stream for this song."],
  [/error sending request|timed out|connection (reset|refused|closed)|dns error|network/i, "Network error. Check your connection and retry."],
  [/No space left|os error 28/i, "The download drive is full."],
  [/Permission denied|os error 13|Read-only file system/i, "Can't write to the download folder (permission denied)."],
  [/Encoding failed/i, "Couldn't encode the audio file."],
  [/^cancelled$|download cancelled/i, "Cancelled."],
  [/worker stopped unexpectedly/i, "The download stopped unexpectedly. Retry it."],
];

/** A short, user-facing reason for an engine download error. Falls back to the raw text. */
export function friendlyDownloadError(raw: string | null | undefined): string {
  const text = raw?.trim();
  if (!text) return "Unknown error.";
  for (const [pattern, reason] of RULES) if (pattern.test(text)) return reason;
  return text;
}

/** "Title: reason" lines for tooltips and the downloads card. */
export function describeFailures(notes: FailureNote[] | undefined, failed: number): string {
  const list = notes ?? [];
  const lines = list.map((n) => `${n.title || "A track"}: ${friendlyDownloadError(n.error)}`);
  const more = failed - list.length;
  if (more > 0) lines.push(`…and ${more} more`);
  return lines.join("\n");
}
