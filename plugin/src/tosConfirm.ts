import type { EngineClient } from "./engineClient";
import { losslessState } from "./state";

let pendingPrompt: Promise<boolean> | null = null;

/**
 * Prompts the user once before their very first download to warn that saving
 * decrypted Apple Music streams locally breaks Apple's Terms of Service.
 * Opens an independent top-layer `<dialog>` without closing any underlying modal.
 */
export function ensureDownloadTosAccepted(engine: EngineClient): Promise<boolean> {
  if (pendingPrompt) return pendingPrompt;
  const promise = runEnsureDownloadTosAccepted(engine).finally(() => {
    if (pendingPrompt === promise) pendingPrompt = null;
  });
  pendingPrompt = promise;
  return promise;
}

async function runEnsureDownloadTosAccepted(engine: EngineClient): Promise<boolean> {
  if (!losslessState.engineSettings) {
    await engine.refreshInfo().catch(() => {});
  }
  if (losslessState.engineSettings?.download_tos_acknowledged) {
    return true;
  }

  return new Promise<boolean>((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "clossless-modal st-scope cl-tos-dialog";

    const wrap = document.createElement("div");
    wrap.className = "cl-ui st-scope";
    wrap.style.width = "460px";

    const head = document.createElement("header");
    head.className = "cl-head";

    const headText = document.createElement("div");
    headText.className = "cl-head-text";

    const title = document.createElement("div");
    title.className = "cl-title";
    title.textContent = "Before You Download ";
    const warnBadge = document.createElement("span");
    warnBadge.className = "st-badge cl-badge--warn";
    warnBadge.textContent = "Terms Notice";
    title.appendChild(warnBadge);

    const sub = document.createElement("div");
    sub.className = "cl-sub";
    sub.textContent = "Shown once before your first download";

    headText.append(title, sub);

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "cl-close";
    closeBtn.setAttribute("aria-label", "Close");
    closeBtn.innerHTML =
      '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 5l14 14M19 5L5 19" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round"/></svg>';

    head.append(headText, closeBtn);

    const body = document.createElement("div");
    body.className = "cl-body";

    const group = document.createElement("div");
    group.className = "st-group";

    const tile = document.createElement("div");
    tile.className = "st-tile cl-tile--warn cl-tile--stack";

    const text = document.createElement("div");
    text.className = "st-text";

    const warnTitle = document.createElement("div");
    warnTitle.className = "st-title";
    warnTitle.textContent = "Downloading breaks Apple Music Terms of Service";

    const warnDesc = document.createElement("div");
    warnDesc.className = "st-desc";
    warnDesc.textContent =
      "Saving decrypted Apple Music streams as local FLAC or WAV files violates the Apple Media Services Terms and Conditions. Using this feature may put your Apple Account or Apple Music subscription at risk of restriction or termination. Proceed only at your own responsibility.";

    text.append(warnTitle, warnDesc);
    tile.appendChild(text);
    group.appendChild(tile);

    const errLine = document.createElement("p");
    errLine.className = "st-foot cl-error";
    errLine.style.display = "none";

    const actions = document.createElement("div");
    actions.className = "cl-tos-actions";

    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.className = "cl-btn";
    cancelBtn.textContent = "Cancel";

    const confirmBtn = document.createElement("button");
    confirmBtn.type = "button";
    confirmBtn.className = "cl-btn cl-btn--primary";
    confirmBtn.textContent = "I Understand, Continue";

    actions.append(cancelBtn, confirmBtn);
    body.append(group, errLine, actions);
    wrap.append(head, body);
    dialog.appendChild(wrap);

    let settled = false;
    const finish = (accepted: boolean) => {
      if (settled) return;
      settled = true;
      if (dialog.open) dialog.close();
      dialog.remove();
      resolve(accepted);
    };

    cancelBtn.addEventListener("click", () => finish(false));
    closeBtn.addEventListener("click", () => finish(false));
    dialog.addEventListener("cancel", (e) => {
      e.preventDefault();
      finish(false);
    });
    dialog.addEventListener("keydown", (e) => {
      if (e.key === "Escape") finish(false);
    });

    confirmBtn.addEventListener("click", async () => {
      confirmBtn.disabled = true;
      cancelBtn.disabled = true;
      errLine.style.display = "none";
      try {
        await engine.acknowledgeDownloadTos();
        finish(true);
      } catch (err: any) {
        confirmBtn.disabled = false;
        cancelBtn.disabled = false;
        errLine.textContent = err?.message ?? String(err);
        errLine.style.display = "block";
      }
    });

    document.body.appendChild(dialog);
    dialog.showModal();
  });
}
