import PluginConfig from "./plugin.config";
import { notify } from "./cider";
import { losslessState } from "./state";

const RELEASES_API = "https://api.github.com/repos/mrquantumoff/CiderLossless/releases/latest";
const CHECK_EVERY_MS = 6 * 60 * 60 * 1000;
const NOTIFIED_KEY = "clossless.notifiedUpdate";

// Cider replaces the user agent with its own ("Cider (WebView; …; platform:win32; …)"), which never says "Windows".
export const IS_WINDOWS =
  /platform:win32|Windows/.test(navigator.userAgent) || /^Win/.test(navigator.platform ?? "");

export const INSTALL_COMMAND =
  "curl -fsSL https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh | bash";

function parse(v: string): number[] {
  return v.replace(/^v/, "").split(/[.-]/).slice(0, 3).map((n) => Number.parseInt(n, 10) || 0);
}

export function isNewer(candidate: string, current: string): boolean {
  const a = parse(candidate);
  const b = parse(current);
  for (let i = 0; i < 3; i++) {
    if (a[i] !== b[i]) return a[i] > b[i];
  }
  return false;
}

export async function checkForUpdate(): Promise<void> {
  try {
    const resp = await fetch(RELEASES_API, { headers: { Accept: "application/vnd.github+json" } });
    if (!resp.ok) return;
    const release = (await resp.json()) as {
      tag_name?: string;
      html_url?: string;
      assets?: { name?: string; browser_download_url?: string }[];
    };
    const tag = release.tag_name;
    if (!tag || !isNewer(tag, PluginConfig.version)) {
      losslessState.update = null;
      return;
    }
    const installer = release.assets?.find((a) => a.name?.endsWith("-windows-x64-setup.exe"));
    losslessState.update = {
      version: tag.replace(/^v/, ""),
      url: release.html_url ?? "",
      installerUrl: installer?.browser_download_url ?? null,
    };
    let notified: string | null = null;
    try {
      notified = localStorage.getItem(NOTIFIED_KEY);
    } catch {
      // storage unavailable
    }
    if (notified !== tag) {
      notify(
        `Cider Lossless ${tag} is available`,
        IS_WINDOWS
          ? "Download the new installer from the plugin's settings."
          : "Re-run the installer to update. Details in the plugin's settings.",
      );
      try {
        localStorage.setItem(NOTIFIED_KEY, tag);
      } catch {
        // storage unavailable
      }
    }
  } catch {
    // Offline or rate-limited; try again next interval.
  }
}

export function startUpdateChecks(enabled: () => boolean): void {
  const run = () => {
    if (enabled()) checkForUpdate();
  };
  window.setTimeout(run, 15_000);
  window.setInterval(run, CHECK_EVERY_MS);
}
