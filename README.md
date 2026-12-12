<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/png/tc3-logo-stacked-for-dark-bg.png">
    <img src="assets/brand/png/tc3-logo-stacked-for-light-bg.png" width="420" alt="TomasekConvert 3">
  </picture>
</p>

# TomasekConvert 3

> Beautifully crafted, insanely fast and local conversion. Don't touch the internet when you don't need it.

**[Install it](INSTALLATION.md)** · [Releases](https://github.com/TomasekValla/TomasekConvert/releases)

```bash
# Linux: Arch, Debian, Ubuntu, Fedora, openSUSE and friends
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/linux.sh | sh
```

```powershell
# Windows
irm https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/windows.ps1 | iex
```

```bash
# macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/macos.sh | sh
```

Inspired by [VERT.sh](https://vert.sh) ([GitHub](https://github.com/VERT-sh/VERT)) — bringing the concept of local, private file conversion into a fast and powerful native desktop application.

A fast, private desktop file converter written in Rust. Images, audio, video, documents, PDF, archives and subtitles –
everything is processed on your computer. The release builds ship with the tools they need (FFmpeg, Pandoc, Typst,
PDFium, …) inside a single executable.

*Česká verze: [README.cs.md](README.cs.md)*

## Features

- **Convert (almost) anything** – formats come from the bundled tools: FFmpeg, ImageMagick, Pandoc, Typst, qpdf, PDFium
  plus built-in ZIP / 7z / TAR / GZ / BZ2 / XZ / ZST / RAR support.
- **Hardware encoding** where your machine has it: NVIDIA NVENC, AMD AMF, Intel Quick Sync, VA-API (Linux) and Apple
  VideoToolbox for H.264 / HEVC / AV1. What the machine really supports is verified with a test encode at startup;
  everything else automatically falls back to the CPU – also if a GPU encode fails midway.
- **AVX-512** is detected and used for CPU encoding of HEVC (x265) and AV1 (SVT-AV1), which leave it off by default (can be turned off in Settings).
- **A workspace that shows what will happen** – file list, the selected file with a preview and its tracks (with their
  sizes), and an inspector. A badge tells lossless copy from re-encode, and the exact FFmpeg command is one click away.
- **Copy or Convert** – stream copy whenever the target allows it (seconds, lossless); presets *Same quality*,
  *Smaller file*, *Fit into a size* (choose the codec and what may be given up: resolution, frame rate, sound, length)
  and *Compatible*, or custom settings with an Advanced part (rate control, exact quality, GOP, B-frames, profile …).
- **Steps** – a recipe per file, done in one run: trim, cut out, speed, fades, split (minutes, chapters, silence, CUE),
  rotate, crop, colour, HDR → SDR, text, stabilise, deinterlace, denoise, volume, normalise, remove silence, track
  table, add / replace sound, add or burn subtitles, tags and cover, remove location, picture size / KB limit, archive
  password and volumes … Find them with **Ctrl+K** or the **step wheel** (hold the right mouse button or Q). Recipes can
  be saved and applied to all files.
- **Batch** with progress, parallel jobs, cancel, and “convert all to …” for mixed files.
- **Tools**: PDF (merge anything into a PDF, split, pages, rotate, shrink, password, page numbers / watermark /
  flatten), stills and overview sheets, join, archive test.
- **PDF → Markdown / DOCX / ODT / HTML / EPUB / images / text.**
- **Statistics**: lifetime counters, CPU vs GPU, favourite formats, history.
- **English and Czech** UI, dark / light theme, a configurable accent colour, a first-run wizard and a short tour.
- **Windows / Linux integration**: autostart (optionally straight to the tray), “Open with”, right-click menu, Start menu
  entry, tray icon (Windows). A second launch hands its files over to the running instance.
- **Private by design**: no telemetry, no network access – except the optional update check (and the update download you confirm).

## Download

The commands above install the newest release and check its signature first; [INSTALLATION.md](INSTALLATION.md) has
the details, the portable builds and how to uninstall. Every file on the [Releases](../../releases) page is signed
(`.minisig`) and has a `.sha256`:

| Platform | Files |
|---|---|
| Windows x64 / ARM64 | `TomasekConvert-setup-windows-<arch>.exe` (installer) or `TomasekConvert-portable-windows-<arch>.exe` |
| Linux x64 / ARM64 | `TomasekConvert-linux-<arch>-debian-ubuntu.deb`, `-fedora-opensuse.rpm`, `-arch.pkg.tar.zst`, or `TomasekConvert-portable-linux-<arch>.tar.gz` |
| macOS (Apple Silicon) | `TomasekConvert-macos-arm64.dmg` |

> Release binaries are not code-signed by Microsoft or Apple yet. Windows SmartScreen may warn on first launch (“More
> info → Run anyway”); the macOS script lifts the quarantine after its own signature check.

Linux needs a working OpenGL driver. FFmpeg, Pandoc, Typst, qpdf and PDFium are bundled on every platform; ImageMagick
(optional, for rare image formats) comes from your package manager. Windows builds bundle everything.

## Build from source

See [docs/BUILDING.md](docs/BUILDING.md). Short version:

```bash
cargo build --release          # downloads and embeds the tools on first build (~500 MB, cached in vendor-cache/)
cargo build --release --no-default-features   # no bundled tools: uses ffmpeg, pandoc, … from PATH
cargo test --no-default-features              # integration tests (needs ffmpeg, pandoc, qpdf, imagemagick in PATH)
```

## Project documents

- [INSTALLATION.md](INSTALLATION.md) – install commands, packages, updates, uninstalling, checking signatures
- [docs/BUILDING.md](docs/BUILDING.md) – compiling, features, offline builds
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) – how the code is organised
- [docs/RELEASING.md](docs/RELEASING.md) – releases, installers, updating
- [docs/LICENSE_AND_DISTRIBUTION.md](docs/LICENSE_AND_DISTRIBUTION.md) – licence recommendation and legal notes
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) – bundled components and their licences
- [AGENTS.md](AGENTS.md) – brief for AI coding agents (Antigravity, Claude Code, …)
