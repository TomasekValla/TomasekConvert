# Installing TomasekConvert

One command per system. All of them install the newest release, and every download is signed with
[minisign](https://jedisct1.github.io/minisign/) (public key below): a file that does not match is never installed.

## Windows

In PowerShell:

```powershell
irm https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/windows.ps1 | iex
```

Installs for your user, no administrator rights, with the default choices ("Open with" on) and starts the app. Prefer a
window with choices (desktop icon, start with Windows, right-click menu, all users)? Download
`TomasekConvert-setup-windows-x64.exe` (or `-arm64`) from [Releases](https://github.com/TomasekValla/TomasekConvert/releases).
A portable `TomasekConvert-portable-windows-x64.exe` is there too.

Windows SmartScreen may warn the first time, because the app has no paid certificate: **More info > Run anyway**.

## Linux

One command for Arch and CachyOS, Debian, Ubuntu and Mint, Fedora and RHEL, and openSUSE. It finds your distribution
and installs the right package:

```bash
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/linux.sh | sh
```

Other distributions, or no root rights: a copy in `~/.local/bin` (with a menu entry) that updates itself.

```bash
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/linux.sh | sh -s -- --portable
```

Notes:
- FFmpeg, Pandoc, Typst, qpdf and PDFium are inside the app. ImageMagick comes from your distribution: the Debian / Ubuntu
  package recommends it; elsewhere install it yourself for rare image formats (HEIC, AVIF, PSD) - common formats work
  without it.
- openSUSE: the script installs with `--allow-unsigned-rpm`, because the packages are signed with minisign, not with an
  RPM key.
- The app needs a working OpenGL driver.

## macOS (Apple Silicon)

```bash
curl -fsSL https://raw.githubusercontent.com/TomasekValla/TomasekConvert/main/install/macos.sh | sh
```

Best effort: the macOS build is made and checked by CI, but not yet tried on a real Mac. The app is not notarised by
Apple; the script removes the download quarantine after the signature check, so it opens without a warning.

## Updates

Installed copies update themselves: the app checks at startup and every 6 hours, downloads in the background (checked
against its SHA-256) and offers a restart; it installs by itself only while it sits in the tray with nothing running.
Linux packages and macOS show a note instead: run the install command again.

## Uninstalling

- **Windows:** Settings > Apps > TomasekConvert.
- **Linux package:** remove `tomasekconvert` with your package manager.
- **Linux copy in `~/.local/bin`:** `sh install.sh --uninstall` from the unpacked portable folder, or delete
  `~/.local/bin/TomasekConvert` and `~/.local/share/applications/TomasekConvert.desktop`.
- **macOS:** delete TomasekConvert from Applications.

Settings and the unpacked tools stay in `%LOCALAPPDATA%\TomasekConvert\` (Windows) or `~/.local/share/TomasekConvert/`
(Linux) until you delete the folder.

## Checking a download yourself

Every file on the release page has a `.minisig` signature and a `.sha256` checksum. With
[minisign](https://jedisct1.github.io/minisign/):

```bash
minisign -Vm TomasekConvert-setup-windows-x64.exe -P RWSQa45JZ1TSMKJ+gVjv+fsOf40z6FcRFMCMz2CplMxl40yszLg0URRu
```

The same key signs all releases of TomasekValla's apps.
