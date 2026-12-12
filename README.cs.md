<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/png/tc3-logo-stacked-for-dark-bg.png">
    <img src="assets/brand/png/tc3-logo-stacked-for-light-bg.png" width="420" alt="TomasekConvert 3">
  </picture>
</p>

# TomasekConvert 3

> Beautifully crafted, insanely fast and local conversion. Don't touch the internet when you don't need it.

**[Instalace](INSTALLATION.md)** · [Releases](https://github.com/TomasekValla/TomasekConvert/releases)

```bash
# Linux: Arch, Debian, Ubuntu, Fedora, openSUSE a další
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

Inspirováno projektem [VERT.sh](https://vert.sh) ([GitHub](https://github.com/VERT-sh/VERT)) — přináší myšlenku čistě lokální a soukromé konverze souborů do podoby rychlé a plnohodnotné desktopové aplikace v Rustu.

Rychlý a soukromý konvertor souborů pro desktop napsaný v Rustu. Obrázky, audio, video, dokumenty, PDF, archivy a titulky –
všechno se zpracovává přímo na tvém počítači. Release verze obsahují potřebné nástroje (FFmpeg, Pandoc, Typst, PDFium…)
uvnitř jediného spustitelného souboru.

## Co umí

- **Převod (skoro) čehokoliv** – formáty vycházejí z vložených nástrojů (FFmpeg, ImageMagick, Pandoc, Typst, qpdf, PDFium)
  a z vestavěné podpory ZIP / 7z / TAR / GZ / BZ2 / XZ / ZST / RAR.
- **Hardwarové enkódování**: NVIDIA NVENC, AMD AMF, Intel Quick Sync, VA-API (Linux) a Apple VideoToolbox pro H.264 / HEVC / AV1.
  Co stroj opravdu umí, se ověří zkušebním převodem při startu; co GPU neumí (nebo když převod na GPU selže), jde automaticky na CPU.
- **Pracovní plocha, která ukáže, co se stane** – seznam souborů, vybraný soubor s náhledem a stopami (i s jejich
  velikostí) a panel vpravo. Štítek rozliší kopii beze ztráty od převodu a přesný příkaz FFmpeg je na jedno kliknutí.
- **Kopírovat nebo převést** – kopie streamů, kdykoliv to cíl dovolí (vteřiny, beze ztráty); předvolby *Stejná kvalita*,
  *Menší soubor*, *Vejít se do velikosti* (kodek a co smí ubrat: rozlišení, snímky/s, zvuk, délka) a *Kompatibilní*,
  nebo vlastní nastavení s pokročilou částí.
- **Kroky** – recept pro každý soubor v jednom běhu: střih, vystřižení, rychlost, prolínání, rozdělení (minuty, kapitoly,
  ticho, CUE), otočení, ořez, barvy, HDR → SDR, text, stabilizace, prokládání, šum, hlasitost, vyrovnání, odstranění ticha,
  tabulka stop, přidání / nahrazení zvuku, titulky přidat i vypálit, tagy a obal, smazání polohy, velikost / limit KB
  u obrázků, heslo a svazky archivů… Najdeš je přes **Ctrl+K** nebo **kolečko kroků** (podržené pravé tlačítko nebo Q).
  Recepty jde uložit a použít na všechny soubory.
- **Hromadně**: průběh, souběžné převody, zrušení a „vše na…“ pro různé typy souborů.
- **Nástroje**: PDF (sloučit cokoliv do PDF, rozdělit, stránky, otočit, zmenšit, heslo, čísla stránek / vodoznak /
  zploštění), snímky a přehledy z videa, spojení, test archivu.
- **PDF → Markdown / DOCX / ODT / HTML / EPUB / obrázky / text.**
- **Statistiky**, **čeština i angličtina**, tmavý / světlý vzhled, volitelná barva zvýraznění, průvodce prvním
  spuštěním a krátká prohlídka.
- **Integrace**: spuštění s počítačem (i rovnou do tray), „Otevřít v programu“, kontextové menu, položka v nabídce Start,
  tray ikona (Windows). Druhé spuštění předá soubory už běžící instanci.
- **Soukromí**: žádná telemetrie ani síť – kromě volitelné kontroly aktualizací (a stažení aktualizace).

## Stažení a kompilace

Příkazy nahoře nainstalují nejnovější verzi a předtím ověří její podpis; podrobnosti, přenosné verze a odinstalace jsou
v [INSTALLATION.md](INSTALLATION.md). Všechny soubory na stránce [Releases](../../releases) mají podpis `.minisig` a `.sha256`. Kompilace ze zdrojů: [docs/BUILDING.md](docs/BUILDING.md).
Pro Windows x64 stačí `cargo build --release` – první build stáhne a vloží všechny nástroje (cca 500 MB, uloží se do `vendor-cache/`).
