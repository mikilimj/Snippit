import type { ReactNode } from "react";

/**
 * The app's icon set: inline SVG on a 16px grid, 1.5px stroke, currentColor.
 *
 * Why hand-drawn paths and not an icon package: eighteen paths do not justify a
 * dependency in a Tauri bundle, and the Unicode glyphs these replace (star, gear,
 * refresh) render differently on every platform and carry no accessible name. The
 * control owns the label (`aria-label`); the icon is always `aria-hidden`.
 *
 * Transport symbols (play/pause) are deliberately absent: PlayerControls already
 * draws them at 14px and there must be one source of truth per symbol. Icons are
 * added here when their consumer migrates, so nothing sits unused for long.
 */
export type IconName =
  | "search"
  | "sort"
  | "refresh"
  | "settings"
  | "star"
  | "folder"
  | "folder-plus"
  | "trash"
  | "cloud"
  | "cloud-off"
  | "scissors"
  | "music"
  | "plus"
  | "close"
  | "chevron"
  | "grid";

const PATHS: Record<IconName, ReactNode> = {
  search: (
    <>
      <circle cx="7" cy="7" r="4.3" />
      <path d="M10.2 10.2 14 14" />
    </>
  ),
  sort: <path d="M3 5h10M3 8h7M3 11h4" />,
  refresh: (
    <>
      <path d="M13 8a5 5 0 1 1-1.5-3.6" />
      <path d="M13 2.6v3h-3" />
    </>
  ),
  settings: (
    <>
      <path d="M3 5h3M9 5h4M3 11h4M10 11h3" />
      <circle cx="7.5" cy="5" r="1.5" />
      <circle cx="8.5" cy="11" r="1.5" />
    </>
  ),
  star: (
    <path d="M8 2.4l1.7 3.5 3.8.6-2.8 2.7.7 3.8L8 11.2l-3.4 1.8.7-3.8L2.5 6.5l3.8-.6z" />
  ),
  folder: (
    <path d="M2.5 5.2a1 1 0 0 1 1-1h2.6l1.4 1.5h5a1 1 0 0 1 1 1v5.1a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1z" />
  ),
  "folder-plus": (
    <>
      <path d="M2.5 5.2a1 1 0 0 1 1-1h2.6l1.4 1.5h5a1 1 0 0 1 1 1v5.1a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1z" />
      <path d="M8 7.4v3.4M6.3 9.1h3.4" />
    </>
  ),
  trash: (
    <>
      <path d="M3.2 4.8h9.6M6.2 4.8V3.2h3.6v1.6" />
      <path d="M4.6 4.8l.5 7.8a1 1 0 0 0 1 1h3.8a1 1 0 0 0 1-1l.5-7.8" />
    </>
  ),
  cloud: (
    <path d="M5.6 12.4h5.6a2.8 2.8 0 0 0 .3-5.6 3.9 3.9 0 0 0-7.4 1.1 2.4 2.4 0 0 0 1.5 4.5z" />
  ),
  "cloud-off": (
    <>
      <path d="M5.6 12.4h5.6a2.8 2.8 0 0 0 .3-5.6 3.9 3.9 0 0 0-7.4 1.1 2.4 2.4 0 0 0 1.5 4.5z" />
      <path d="M2.6 2.6l10.8 10.8" />
    </>
  ),
  scissors: (
    <>
      <circle cx="4.4" cy="11.4" r="1.9" />
      <circle cx="11.6" cy="11.4" r="1.9" />
      <path d="M5.8 10.1 12 2.8M10.2 10.1 4 2.8" />
    </>
  ),
  music: (
    <>
      <path d="M6.4 12V4.2l5.8-1.2v7.6" />
      <circle cx="4.9" cy="12.1" r="1.5" />
      <circle cx="10.7" cy="10.8" r="1.5" />
    </>
  ),
  plus: <path d="M8 3.4v9.2M3.4 8h9.2" />,
  close: <path d="M4 4l8 8M12 4l-8 8" />,
  chevron: <path d="M5.5 6.5 8 9l2.5-2.5" />,
  grid: (
    <>
      <rect x="2.8" y="2.8" width="4.4" height="4.4" rx="1" />
      <rect x="8.8" y="2.8" width="4.4" height="4.4" rx="1" />
      <rect x="2.8" y="8.8" width="4.4" height="4.4" rx="1" />
      <rect x="8.8" y="8.8" width="4.4" height="4.4" rx="1" />
    </>
  ),
};

interface Props {
  name: IconName;
  /** Pixels. 16 is the grid the paths are drawn on; 14/20 are the sanctioned steps. */
  size?: number;
}

export function Icon({ name, size = 16 }: Props) {
  return (
    <svg
      viewBox="0 0 16 16"
      width={size}
      height={size}
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      {PATHS[name]}
    </svg>
  );
}
