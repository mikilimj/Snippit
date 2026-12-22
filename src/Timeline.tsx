import { useRef, type KeyboardEvent as ReactKeyboardEvent, type PointerEvent as ReactPointerEvent, type RefObject } from "react";
import { formatTimecode } from "./timecode";
import { timeAtClientX, timeForHandleDrag, timeForKey, type TrimHandleGrab } from "./timelineGeometry";
import { useVideoClock } from "./useVideoClock";

/** What a timeline drag writes: the playhead, or one of the two trim points. */
type DragTarget = "seek" | "in" | "out";

interface Props {
  duration: number;
  videoRef: RefObject<HTMLVideoElement | null>;
  inPoint: number | null;
  outPoint: number | null;
  /** Raw pointer position as a time; the caller clamps it against the other handle. */
  onChangeIn: (time: number) => void;
  onChangeOut: (time: number) => void;
  onSeek: (time: number) => void;
}

/**
 * The clip's timetable, sitting directly under the player: the bar itself is
 * the scrub area for the playhead, and the two handles on it are the trim
 * points. Dragging a handle moves the playhead to that exact time as you go, so
 * the picture follows the cut in real time. There are no separate in/out
 * buttons, and no second scrub bar anywhere else.
 */
export function Timeline({
  duration,
  videoRef,
  inPoint,
  outPoint,
  onChangeIn,
  onChangeOut,
  onSeek,
}: Props) {
  const barRef = useRef<HTMLDivElement>(null);
  // Which gesture is in flight: scrubbing the playhead, or dragging a handle.
  const dragRef = useRef<({ target: DragTarget } & TrimHandleGrab) | null>(null);
  const currentTime = useVideoClock(videoRef);

  const inSecs = inPoint ?? 0;
  const outSecs = outPoint ?? duration;
  const toPct = (t: number) => (duration > 0 ? (t / duration) * 100 : 0);

  // Pointer x → time on the clip. Pointer capture keeps the events coming from
  // the grabbed element even when the pointer runs off the bar mid-drag.
  function timeAt(clientX: number): number {
    const bar = barRef.current;
    if (!bar) return 0;
    return timeAtClientX(clientX, bar.getBoundingClientRect(), duration);
  }

  function beginDrag(target: DragTarget, e: ReactPointerEvent<HTMLDivElement>) {
    if (duration <= 0 || !e.isPrimary || e.button !== 0 || dragRef.current) return;
    dragRef.current = {
      target,
      pointerId: e.pointerId,
      clientX: e.clientX,
      time: target === "in" ? inSecs : outSecs,
      width: barRef.current?.getBoundingClientRect().width ?? 0,
    };
    e.currentTarget.setPointerCapture(e.pointerId);
    if (target === "seek") onSeek(timeAt(e.clientX));
    else videoRef.current?.pause();
  }

  function moveDrag(e: ReactPointerEvent<HTMLDivElement>) {
    const drag = dragRef.current;
    if (!drag || drag.pointerId !== e.pointerId) return;
    if (drag.target === "seek") {
      onSeek(timeAt(e.clientX));
      return;
    }
    const next = timeForHandleDrag(drag, e.pointerId, e.clientX, duration);
    if (next === null) return;
    if (drag.target === "in") onChangeIn(next);
    else onChangeOut(next);
  }

  function endDrag(e: ReactPointerEvent<HTMLDivElement>) {
    if (dragRef.current?.pointerId !== e.pointerId) return;
    dragRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
  }

  // Arrow keys nudge by a second (ten with Shift), Home/End jump to the ends.
  // Returns null for keys the timeline doesn't own.
  function keyStep(from: number, e: ReactKeyboardEvent<HTMLDivElement>): number | null {
    const next = timeForKey(e.key, from, duration, e.shiftKey);
    if (next !== null) e.preventDefault();
    return next;
  }

  const handleProps = (which: "in" | "out", t: number) => ({
    className: `tl-handle tl-${which}`,
    style: { left: `${toPct(t)}%` },
    role: "slider",
    tabIndex: 0,
    "aria-label": which === "in" ? "Trim start" : "Trim end",
    "aria-keyshortcuts": which === "in" ? "I" : "O",
    "aria-valuemin": which === "in" ? 0 : inSecs,
    "aria-valuemax": which === "in" ? outSecs : duration,
    "aria-valuenow": t,
    "aria-valuetext": formatTimecode(t),
    onPointerDown: (e: ReactPointerEvent<HTMLDivElement>) => beginDrag(which, e),
    onPointerMove: moveDrag,
    onPointerUp: endDrag,
    onPointerCancel: endDrag,
    onLostPointerCapture: endDrag,
    onKeyDown: (e: ReactKeyboardEvent<HTMLDivElement>) => {
      const next = keyStep(t, e);
      if (next === null) return;
      if (which === "in") onChangeIn(next);
      else onChangeOut(next);
    },
  });

  return (
    <div ref={barRef} className="tl-bar">
      <div className="tl-track" />
      <div
        className="tl-scrub"
        role="slider"
        tabIndex={0}
        aria-label="Playback position"
        aria-valuemin={0}
        aria-valuemax={duration}
        aria-valuenow={Math.min(duration, currentTime)}
        aria-valuetext={formatTimecode(currentTime)}
        onPointerDown={e => beginDrag("seek", e)}
        onPointerMove={moveDrag}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onLostPointerCapture={endDrag}
        onKeyDown={e => {
          const next = keyStep(currentTime, e);
          if (next !== null) onSeek(next);
        }}
      />

      {/* How much of the clip has been played, then the kept in→out range. */}
      <div className="tl-played" style={{ width: `${toPct(currentTime)}%` }} />
      <div
        className="tl-range"
        style={{ left: `${toPct(inSecs)}%`, width: `${toPct(outSecs) - toPct(inSecs)}%` }}
      />

      <div {...handleProps("in", inSecs)}>
        <div className="tl-handle-line" />
        <span>I</span>
      </div>

      <div {...handleProps("out", outSecs)}>
        <div className="tl-handle-line" />
        <span>O</span>
      </div>

      <div className="tl-cursor" style={{ left: `${toPct(currentTime)}%` }} />
      <div className="tl-thumb" style={{ left: `${toPct(currentTime)}%` }} />

      <span className="tl-time tl-time-left">{formatTimecode(inSecs)}</span>
      <span className="tl-time tl-time-right">{formatTimecode(outSecs)}</span>
    </div>
  );
}
