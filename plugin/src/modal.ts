import "./ui.css";

let current: HTMLDialogElement | null = null;
const dismissers = new WeakMap<HTMLDialogElement, () => void>();

function isOutside(dialog: HTMLDialogElement, e: MouseEvent): boolean {
  const r = dialog.getBoundingClientRect();
  return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
}

/**
 * Opens a plugin custom element in a modal styled like Cider's own settings dialogs
 * (`st-scope` design tokens). Closes on Esc, on the element's close button, or on a click
 * outside the dialog. Only one plugin modal is open at a time.
 */
export function openModal(tag: string) {
  if (current) dismissers.get(current)?.();
  const dialog = document.createElement("dialog");
  dialog.className = "clossless-modal st-scope";
  dialog.appendChild(document.createElement(tag));

  // Cider's Electron doesn't fire the dialog "close" event, so tear down explicitly.
  const dismiss = () => {
    if (dialog.open) dialog.close();
    dialog.remove();
    if (current === dialog) current = null;
  };
  dismissers.set(dialog, dismiss);

  // A press that starts inside (e.g. selecting text) and ends outside must not close it.
  let pressedOutside = false;
  dialog.addEventListener("pointerdown", (e) => (pressedOutside = isOutside(dialog, e)));
  dialog.addEventListener("click", (e) => {
    if (pressedOutside && isOutside(dialog, e)) dismiss();
    pressedOutside = false;
  });
  dialog.addEventListener("cancel", (e) => {
    e.preventDefault();
    dismiss();
  });
  dialog.addEventListener("keydown", (e) => {
    if (e.key === "Escape") dismiss();
  });

  document.body.appendChild(dialog);
  dialog.showModal();
  current = dialog;
}

/** Closes the plugin modal that contains `el`, if any. */
export function closeModalOf(el: Element | null | undefined) {
  const dialog = el?.closest("dialog");
  if (dialog) (dismissers.get(dialog) ?? (() => dialog.remove()))();
}
