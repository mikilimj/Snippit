<p align="center">
  <img src="logo.png" alt="Snippit logo" width="96" height="96">
</p>

<h1 align="center">Snippit</h1>

<p align="center">
  A fast desktop clip-trimming tool with live multi-track audio mixing,<br>
  a clip library, and lossless export — built with Tauri (Rust) + React/TypeScript.
</p>

<p align="center">
  <a href="https://github.com/mikilimj/Snippit/actions/workflows/build.yml"><img src="https://img.shields.io/github/actions/workflow/status/mikilimj/Snippit/build.yml" alt="Build status"></a>
  <img src="https://img.shields.io/badge/version-1.5.0-blue" alt="Version">
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20Windows-lightgrey" alt="Platforms">
</p>

Open a video, mark an in/out point, control each audio track's volume live, and
export a trimmed clip — losslessly when possible, no re-encode required for the
common case. `ffmpeg`, `ffprobe`, and `rclone` ship as sidecar binaries, so there's
nothing to install separately.

> [!IMPORTANT]
> **Snippit does not record anything.** It's an editor for clips you already
> have on disk — trim, mix, and export. To capture gameplay or your screen in
> the first place, pair it with a dedicated recorder, for example:
>
> - **[GPU Screen Recorder](https://git.dec05eba.com/gpu-screen-recorder/about/)** (Linux) — recommended, low-overhead GPU-accelerated capture, easy setup, multi audio channel recording
> - **[OBS Studio](https://obsproject.com/)** (Linux/Windows/macOS) — full-featured, widely used
> - **Steam** built-in game recording (Linux/Windows/macOS, via the Steam client)

## Features

- **Trim with instant preview** — pick a clip in the grid and it opens in a
  floating player: the timetable under the picture both scrubs the playhead and
  holds the in/out handles, so dragging a cut point moves the video with it
  (`I` / `O` keys still mark the playhead). Click the picture to play/pause, and
  the transport has fullscreen, mute and master volume. Exports use a fast
  lossless (`-c copy`) path whenever no re-encoding is needed.
- **Live multi-track audio mixing** — mute or adjust the volume (0–200%) of each
  audio track independently while previewing, all routed through a single shared
  `AudioContext` so the OS only ever sees one audio stream. Export mixes exactly
  what you heard in preview.
- **Clip library** — a persistent, searchable library with favorites and folders,
  backed by SQLite, plus watch-mode folders that auto-index new recordings as they
  land on disk. Click a clip's name to rename it, right-click a card to file it
  into a folder, favourite it, or delete it. You can remove missing entries and
  files kept outside the app's `Clips/` folder from the library alone.
- **Portable library bundles** — export the index and settings as a ZIP with
  optional recordings. To resume an interrupted media export, choose the same
  destination again. The destination needs room for verified working copies
  and the final ZIP until the export completes.
- **Sequence export & compression** — stitch multiple trimmed clips into one
  export, or re-encode down to a target file size.
- **Remote storage sync** — mirror your `Clips/` folder to SFTP, Dropbox, or
  Google Drive via a bundled `rclone` sidecar: automatic background uploads, a
  diff view for pulling remote-only clips back down, and a full restore path for
  fresh installs.
- **Cross-platform, no dependencies to install** — `ffmpeg`/`ffprobe`/`rclone`
  ship with the app; playback goes through a local HTTP server instead of a
  custom URI scheme, so media works reliably on Linux, Windows, and macOS.

### Storage backup compatibility

Update every Snippit installation that uses the same backup before uploading
with this version. Snippit can restore existing recordings from the server’s
`Snippit/Clips/` folder. New uploads use individually addressed recordings
under `Snippit/RecordingObjects/v1/`, which older builds cannot discover.
Interrupted uploads stay hidden until a verified upload completes. Retrying
starts a fresh upload.

If two devices upload different recordings with the same relative name, both
server files are retained and Snippit holds that name for review. Rename one
recording on the server to restore it under a distinct name.

## Getting started

### Prebuilt packages (recommended for most users)

Every [GitHub release](https://github.com/mikilimj/Snippit/releases) ships
ready-to-run installers built by CI — no Node.js or Rust toolchain required:

- **Linux:** `.AppImage`, `.deb`, or `.rpm`
- **Windows:** `.msi` or `.exe` (NSIS installer)

Arch Linux users can install from the **AUR** instead — see
[Arch Linux / AUR](#arch-linux--aur) below.

### Building from source

Install [Node.js](https://nodejs.org/), the [Rust toolchain](https://rustup.rs/),
[Go](https://go.dev/dl/) and the native dependencies for your platform.
[Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)

The release targets are Linux x86-64 (`x86_64-unknown-linux-gnu`) and Windows
x86-64 (`x86_64-pc-windows-msvc`). Run the scripts from Git Bash on Windows.
For local development on macOS, install FFmpeg and FFprobe (`brew install ffmpeg`)
and use your native Rust target (`aarch64-apple-darwin` on Apple silicon or
`x86_64-apple-darwin` on Intel).

```bash
git clone https://github.com/mikilimj/Snippit.git
cd Snippit
npm ci
bash scripts/ffmpeg/stage.sh
bash scripts/rclone/build.sh
```

The scripts accept an explicit target as their first argument, defaulting to
the native Rust or Go host. They stage `ffmpeg-<target>`, `ffprobe-<target>`,
and `snippit-rclone-<target>` under `src-tauri/binaries/` with an `.exe` suffix
on Windows. The media script verifies the pinned Linux and Windows archives
before extracting them. The rclone script verifies its pinned source and
runs both account API fixture tests before building.

Run `cargo test --locked --manifest-path src-tauri/Cargo.toml` after staging.
Cargo places the sidecars beside the built app, and media integration tests use
those copies directly. For manual media commands, use the executables in
`src-tauri/target/debug/` or add that directory to your PATH.

Run in development mode (hot reload for both the React frontend and Rust backend):

```bash
npm run tauri dev
```

Build a production binary + platform installer (`.AppImage`/`.deb`/`.rpm` on Linux,
`.MSI`/`.exe` on Windows) under `src-tauri/target/release/bundle/`:

```bash
npm run tauri build
```

Once built, launch the binary directly without going through npm, e.g. on Linux:

```bash
./src-tauri/target/release/snippit
```

### Arch Linux / AUR

Snippit is available on the AUR:

- [`snippit-bin`](https://aur.archlinux.org/packages/snippit-bin) — installs the prebuilt release.
- [`snippit`](https://aur.archlinux.org/packages/snippit) — builds the release from source.

Install the prebuilt package with an AUR helper such as `paru`:

```bash
paru -S snippit-bin
```

Both packages use Arch's system `ffmpeg` and `ffprobe` and ship Snippit's private
`snippit-rclone` sidecar. Package definitions are maintained under
[`packaging/aur/`](packaging/aur/).

### Running the tests

```bash
npx vitest run              # TypeScript unit tests (pure logic, no UI)
cd src-tauri && cargo test   # Rust unit + integration tests (real ffmpeg invocations)
```

`npm run build` (`tsc` + `vite build`) is the type-check gate for the frontend; no
separate lint script is configured.

## Architecture

For a deeper look at how playback, audio mixing, export, and storage sync are
wired together, see [`AGENTS.md`](AGENTS.md) — it documents the Rust module
layout (`src-tauri/src/`), the frontend structure (`src/`), and the reasoning
behind some of the less obvious design decisions (e.g. why playback goes through
an HTTP server, why audio never uses `<audio>`/`<video>` elements directly).

## Getting help

- **Bugs and feature requests:** open a [GitHub issue](https://github.com/mikilimj/Snippit/issues).
- **Design background:** the `docs/superpowers/` folder holds the specs and
  plans written while building major features (first-run setup, resizable
  panels, GPU export, storage sync), useful context if you're digging into why
  something works the way it does.

## Maintainers & contributing

Snippit is maintained by [@mikilimj](https://github.com/mikilimj) and Chatgpt, Claude, Deepseek etc.. Issues and
pull requests are welcome.
