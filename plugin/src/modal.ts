import "./ui.css";

let current: HTMLDialogElement | null = null;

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
  current?.close();
  const dialog = document.createElement("dialog");
  dialog.className = "clossless-modal st-scope";
  dialog.appendChild(document.createElement(tag));

  // A press that starts inside (e.g. selecting text) and ends outside must not close it.
  let pressedOutside = false;
  dialog.addEventListener("pointerdown", (e) => (pressedOutside = isOutside(dialog, e)));
  dialog.addEventListener("click", (e) => {
    if (pressedOutside && isOutside(dialog, e)) dialog.close();
    pressedOutside = false;
  });
  dialog.addEventListener("close", () => {
    dialog.remove();
    if (current === dialog) current = null;
  });

  document.body.appendChild(dialog);
  dialog.showModal();
  current = dialog;
}

/** Closes the plugin modal that contains `el`, if any. */
export function closeModalOf(el: Element | null | undefined) {
  el?.closest("dialog")?.close();
}
