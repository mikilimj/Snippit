import { useRef, useState, type KeyboardEvent, type PointerEvent as ReactPointerEvent } from "react";
import { clamp, parseStoredSize, resizeFromKey } from "./resizable";

export interface UseResizableOptions {
  axis: "x" | "y";
  defaultSize: number;
  min: number;
  max: number;
  storageKey: string;
  snapSize?: (size: number) => number;
}

export interface UseResizableResult {
  size: number;
  onPointerDown: (e: ReactPointerEvent<HTMLElement>) => void;
  onPointerMove: (e: ReactPointerEvent<HTMLElement>) => void;
  onPointerUp: (e: ReactPointerEvent<HTMLElement>) => void;
  onKeyDown: (e: KeyboardEvent<HTMLElement>) => void;
}

interface DragState {
  startPos: number;
  startSize: number;
}

// Drives a single-axis drag handle: "x" resizes by horizontal pixel delta,
// "y" resizes by vertical delta converted to vh (relative to window height).
// Reads the initial size from localStorage; persists the final size on
// pointer-up. Uses Pointer Capture so the drag tracks correctly even when
// the pointer moves off the handle element mid-gesture.
export function useResizable({
  axis,
  defaultSize,
  min,
  max,
  storageKey,
  snapSize,
}: UseResizableOptions): UseResizableResult {
  const [size, setSize] = useState(() =>
    parseStoredSize(localStorage.getItem(storageKey), defaultSize, min, max)
  );
  // `max` can shrink with the editor viewport while the stored preference stays
  // intact, so render and gestures track the currently visible clamped size.
  const visibleSize = clamp(size, min, max);
  const dragState = useRef<DragState | null>(null);

  function sizeFromEvent(e: ReactPointerEvent<HTMLElement>): number {
    const drag = dragState.current;
    if (!drag) return visibleSize;
    const pos = axis === "x" ? e.clientX : e.clientY;
    const deltaPx = pos - drag.startPos;
    const delta = axis === "x" ? deltaPx : (deltaPx / window.innerHeight) * 100;
    const next = clamp(drag.startSize + delta, min, max);
    return deltaPx === 0 ? next : (snapSize?.(next) ?? next);
  }

  function onPointerDown(e: ReactPointerEvent<HTMLElement>) {
    e.currentTarget.setPointerCapture(e.pointerId);
    dragState.current = {
      startPos: axis === "x" ? e.clientX : e.clientY,
      startSize: visibleSize,
    };
    document.body.style.cursor = axis === "x" ? "col-resize" : "row-resize";
    document.body.style.userSelect = "none";
  }

  function onPointerMove(e: ReactPointerEvent<HTMLElement>) {
    if (!dragState.current) return;
    setSize(sizeFromEvent(e));
  }

  function onPointerUp(e: ReactPointerEvent<HTMLElement>) {
    if (!dragState.current) return;
    commitSize(sizeFromEvent(e));
    dragState.current = null;
    document.body.style.cursor = "";
    document.body.style.userSelect = "";
  }

  function commitSize(next: number) {
    const clamped = clamp(next, min, max);
    setSize(clamped);
    localStorage.setItem(storageKey, String(clamped));
  }

  function onKeyDown(e: KeyboardEvent<HTMLElement>) {
    const next = resizeFromKey(e.key, axis, visibleSize, min, max);
    if (next === undefined) return;
    commitSize(e.key === "Home" || e.key === "End" ? next : (snapSize?.(next) ?? next));
    e.preventDefault();
  }

  return { size: visibleSize, onPointerDown, onPointerMove, onPointerUp, onKeyDown };
}
