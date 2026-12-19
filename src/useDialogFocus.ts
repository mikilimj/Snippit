import { useLayoutEffect, useRef } from "react";

/** Move focus into the dialog, cycle Tab within it, and restore the opener on close. */
export function useDialogFocus(open = true) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const dialog = ref.current;
    if (!open || !dialog) return;
    const opener = document.activeElement;
    dialog.querySelector<HTMLElement>(".modal-close")?.focus();
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Tab" || !dialog) return;
      const scope = dialog.querySelector(".player-shell-expanded, :fullscreen") ?? dialog;
      const controls = Array.from(scope.querySelectorAll<HTMLElement>(
        "button:enabled, input:enabled, select:enabled, textarea:enabled, a[href], [tabindex='0']"
      )).filter(el => el.tabIndex >= 0 && el.getClientRects().length);
      const first = controls[0];
      const last = controls[controls.length - 1];
      const active = document.activeElement;
      if (!scope.contains(active) || active === (e.shiftKey ? first : last)) {
        e.preventDefault();
        (e.shiftKey ? last : first)?.focus();
      }
    }
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("keydown", onKey);
      if (opener instanceof HTMLElement) opener.focus({ preventScroll: true });
    };
  }, [open]);
  return ref;
}
