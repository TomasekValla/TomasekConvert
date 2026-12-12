//! Office documents through LibreOffice (headless): Word, PowerPoint, Excel, OpenDocument, Visio, Publisher, Apple
//! iWork. LibreOffice keeps the real layout (fonts, page setup, slides, sheets), which Pandoc cannot (B3), and reads
//! the binary formats (DOC, PPT, XLS, PPS/PPSX) Pandoc does not read at all (B5).
//!
//! Where LibreOffice comes from, in this order: `TC_SOFFICE` (tests), the add-on the app downloads on request into
//! `%LOCALAPPDATA%\TomasekConvert\addons`, an installed LibreOffice. The add-on is only downloaded after the user
//! agrees: it is the official MSI from The Document Foundation, pinned to a version and SHA-256, unpacked with an
//! administrative install (no installation, nothing registered in Windows).
use crate::{formats::*, job::*, opts::Opts, stats::Engine, util::*};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const LO_VERSION: &str = "26.8.3";
// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
const LO_MSI_URL: &str =
    "https://download.documentfoundation.org/libreoffice/stable/26.8.3/win/x86_64/LibreOffice_26.8.3_Win_x86-64.msi";
// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
const LO_MSI_SHA256: &str = "0e6918c273eabbdbbd800ee0dacbbf130a14c13c2e4cec861b06dd59e015bf94";
/// Download size, shown before the user agrees.
// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
pub const LO_DOWNLOAD_MB: u32 = 376;

/// Presentations (Impress).
pub const SLIDES_IN: &[&str] =
    &["ppt", "pptx", "pptm", "pps", "ppsx", "ppsm", "pot", "potx", "potm", "odp", "otp", "fodp", "key"];
/// Spreadsheets (Calc).
pub const SHEETS_IN: &[&str] = &["xls", "xlsx", "xlsm", "xlsb", "xlt", "xltx", "xltm", "ods", "ots", "fods", "numbers"];
/// Drawings (Draw): Visio, Publisher, CorelDraw, OpenDocument drawings.
pub const DRAW_IN: &[&str] = &["vsd", "vsdx", "vsdm", "vdx", "pub", "cdr", "odg", "otg", "fodg"];
/// Text documents only LibreOffice reads (Pandoc reads docx / odt / rtf itself).
pub const TEXT_LO_ONLY: &[&str] =
    &["doc", "dot", "docm", "dotx", "dotm", "wpd", "wps", "pages", "ott", "fodt", "hwp", "lwp", "abw", "sxw"];
/// Text documents LibreOffice lays out better than Pandoc + Typst when going to PDF.
pub const TEXT_LO_BETTER: &[&str] = &["docx", "odt", "rtf"];

/// The LibreOffice program to run, if one is available.
pub fn find_soffice() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TC_SOFFICE").map(PathBuf::from).filter(|p| p.exists()) {
        return Some(p);
    }
    let exe = if cfg!(windows) { "soffice.com" } else { "soffice" };
    let addon = addon_dir();
    if addon.join(".ok").exists() && addon.join("program").join(exe).exists() {
        return Some(addon.join("program").join(exe));
    }
    #[cfg(windows)]
    {
        for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(var) {
                let p = PathBuf::from(base).join("LibreOffice").join("program").join("soffice.com");
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let p = PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice");
        if p.exists() {
            return Some(p);
        }
    }
    find_in_path("soffice").or_else(|| find_in_path("libreoffice"))
}

pub fn available() -> bool {
    find_soffice().is_some()
}

pub fn addon_dir() -> PathBuf {
    app_dir().join("addons").join(format!("libreoffice-{LO_VERSION}"))
}

/// Can the add-on be installed on this system automatically? (Windows x64; elsewhere the user installs LibreOffice.)
// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
pub fn can_install() -> bool {
    cfg!(all(windows, target_arch = "x86_64"))
}

/// Downloads and unpacks the LibreOffice add-on. Only call after the user agreed (network, ~376 MB).
/// `progress(fraction, note)`; returns the soffice path.
// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
pub fn install(progress: &dyn Fn(f32, &str), cancelled: &dyn Fn() -> bool) -> Res<PathBuf> {
    if !can_install() {
        return Err(tr!(
            "Na tomhle systému LibreOffice nainstaluj ze svého správce balíčků nebo z libreoffice.org.",
            "On this system, install LibreOffice from your package manager or libreoffice.org."
        )
        .into());
    }
    let tmp = app_dir().join("tmp").join(format!("lo-download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let msi = tmp.join("libreoffice.msi");
    let r = download_verified(LO_MSI_URL, LO_MSI_SHA256, &msi, progress, cancelled).and_then(|_| {
        progress(1.0, tr!("Rozbaluji LibreOffice…", "Unpacking LibreOffice…"));
        install_from_msi(&msi)
    });
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// Removes what a headless converter never uses (1.5 GB -> about 0.8 GB). Never touches what shapes the layout:
/// fonts the documents use come from the system, and hyphenation patterns stay (they move line breaks in justified
/// text, e.g. Czech documents).
fn prune(root: &Path) {
    // Help, font copies meant for a system-wide install, readmes, UI translations into 120+ languages.
    for d in ["help", "Fonts", "readmes", "program/resource"] {
        let _ = std::fs::remove_dir_all(root.join(d));
    }
    // Dictionaries: spelling and thesaurus files go, hyphenation ("hyph_*") stays.
    if let Ok(rd) = std::fs::read_dir(root.join("share").join("extensions")) {
        for ext in rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("dict-")) {
            for f in walkdir::WalkDir::new(ext.path()).into_iter().flatten().filter(|e| e.file_type().is_file()) {
                let n = f.file_name().to_string_lossy().to_lowercase();
                let spelling = (n.ends_with(".dic") || n.ends_with(".aff")) && !n.starts_with("hyph");
                let thesaurus = n.starts_with("th_") || n.ends_with(".idx");
                if spelling || thesaurus {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
    }
    // UI icon themes: only the default one stays.
    if let Ok(rd) = std::fs::read_dir(root.join("share").join("config")) {
        for f in rd.flatten() {
            let n = f.file_name().to_string_lossy().to_string();
            if n.starts_with("images_") && n.ends_with(".zip") && !n.starts_with("images_colibre") {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

/// Unpacks a verified LibreOffice MSI into the add-on folder (separate from the download so it can be tested offline).
pub fn install_from_msi(msi: &Path) -> Res<PathBuf> {
    let dest = addon_dir();
    let tmp = app_dir().join("tmp").join(format!("lo-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let result = (|| -> Res<PathBuf> {
        // Unpacked right next to the final folder, with a short name: LibreOffice has files nested ~100 characters
        // deep, and Windows' 260-character path limit failed the unpack in a longer temp path (MSI error 1304).
        let unpack = dest.parent().unwrap_or(&dest).join(".unpack");
        let _ = std::fs::remove_dir_all(&unpack);
        std::fs::create_dir_all(&unpack).map_err(|e| e.to_string())?;
        // Administrative install = unpack the files only: no installation, nothing registered in Windows.
        let mut target = std::ffi::OsString::from("TARGETDIR=");
        target.push(&unpack);
        let log = tmp.join("msiexec.log");
        let st = std::process::Command::new("msiexec")
            .arg("/a")
            .arg(msi)
            .arg("/qn")
            .arg(target)
            .arg("/L*v")
            .arg(&log)
            .status()
            .map_err(|e| e.to_string())?;
        if !st.success() {
            // Keep the MSI log for diagnosis; the error names it.
            let kept = app_dir().join("libreoffice-install.log");
            let _ = std::fs::copy(&log, &kept);
            return Err(trf!(
                "Rozbalení LibreOffice selhalo (msiexec {}). Podrobnosti: {}",
                "Unpacking LibreOffice failed (msiexec {}). Details: {}",
                st.code().unwrap_or(-1),
                kept.display()
            ));
        }
        prune(&unpack);
        if let Ok(rd) = std::fs::read_dir(&unpack) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "msi") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(dest.parent().unwrap_or(&dest)).map_err(|e| e.to_string())?;
        std::fs::rename(&unpack, &dest).map_err(|e| e.to_string())?;
        std::fs::write(dest.join(".ok"), LO_VERSION).map_err(|e| e.to_string())?;
        Ok(dest.join("program").join("soffice.com"))
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dest.parent().unwrap_or(&dest).join(".unpack"));
    }
    result
}

// Called by the add-on dialog of the new UI; until then only by tests.
#[cfg_attr(not(test), allow(dead_code))]
fn download_verified(
    url: &str,
    sha: &str,
    dest: &Path,
    progress: &dyn Fn(f32, &str),
    cancelled: &dyn Fn() -> bool,
) -> Res<()> {
    use sha2::{Digest, Sha256};
    let note = trf!(
        "Stahuji LibreOffice {LO_VERSION} ({LO_DOWNLOAD_MB} MB)…",
        "Downloading LibreOffice {LO_VERSION} ({LO_DOWNLOAD_MB} MB)…"
    );
    let mut resp = crate::update::agent(1800)
        .get(url)
        .header("User-Agent", "TomasekConvert-addon")
        .call()
        .map_err(|e| e.to_string())?;
    let total = resp.body().content_length();
    let mut reader = resp.body_mut().as_reader();
    let mut out = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        got += n as u64;
        if let Some(t) = total {
            progress((got as f32 / t as f32).clamp(0.0, 1.0), &note);
        }
    }
    out.flush().map_err(|e| e.to_string())?;
    let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != sha {
        let _ = std::fs::remove_file(dest);
        return Err(tr!(
            "Kontrolní součet LibreOffice nesedí – stažený soubor je poškozený, nepoužívám ho.",
            "LibreOffice checksum mismatch – the download is corrupt, not using it."
        )
        .into());
    }
    Ok(())
}

/// `file:///` URL for LibreOffice's -env:UserInstallation (spaces and non-ASCII percent-encoded).
pub fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let mut out = String::from(if s.starts_with('/') { "file://" } else { "file:///" });
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b':' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One LibreOffice at a time: they would fight over the shared profile.
static LO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static WORK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// LibreOffice's export name for a target (`--convert-to` value).
fn export_arg(kind_of: &str, ext: &str) -> String {
    match (kind_of, ext) {
        ("text", "txt") => "txt:Text (encoded):UTF8".into(),
        ("sheet", "csv") => "csv:Text - txt - csv (StarCalc):44,34,76,1".into(),
        ("sheet", "html") => "html:HTML (StarCalc)".into(),
        ("slides", "html") => "html:impress_html_Export".into(),
        _ => ext.into(),
    }
}

fn kind_of(in_ext: &str) -> &'static str {
    if SLIDES_IN.contains(&in_ext) {
        "slides"
    } else if SHEETS_IN.contains(&in_ext) {
        "sheet"
    } else if DRAW_IN.contains(&in_ext) {
        "draw"
    } else {
        "text"
    }
}

/// Runs LibreOffice on `input` and returns the produced file (inside `work`).
pub(crate) fn run_lo(ctx: &JobCtx, input: &Path, in_ext: &str, to: &str, work: &Path) -> Res<PathBuf> {
    let so = find_soffice().ok_or(tr!(
        "Na tenhle formát je potřeba LibreOffice (doplněk ke stažení v Nastavení).",
        "This format needs LibreOffice (an add-on you can download in Settings)."
    ))?;
    let _guard = LO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let profile = app_dir().join("lo-profile");
    let mut cmd = command(&so);
    cmd.args(["--headless", "--norestore", "--nolockcheck", "--nodefault", "--nologo"]);
    cmd.arg(format!("-env:UserInstallation={}", file_url(&profile)));
    cmd.arg("--convert-to").arg(export_arg(kind_of(in_ext), to)).arg("--outdir").arg(work).arg(input);
    ctx.shared.set_note(tr!("LibreOffice převádí…", "LibreOffice is converting…"));
    ctx.shared.set_indeterminate();
    run_cmd(ctx, cmd, |_, _| {})?;
    let produced = work.join(format!("{}.{to}", stem_of(input)));
    if produced.exists() {
        return Ok(produced);
    }
    // LibreOffice prints "Error: source file could not be loaded" and still exits 0.
    Err(trf!(
        "LibreOffice soubor .{in_ext} nepřevedl na .{to} (poškozený nebo chráněný soubor?).",
        "LibreOffice did not convert the .{in_ext} file to .{to} (damaged or protected file?)."
    ))
}

/// Moves a finished file next to the user's output, never overwriting anything.
fn deliver(file: &Path, out_dir: &Path, name: &str) -> Res<PathBuf> {
    let out = unique_path(out_dir.join(name));
    if std::fs::rename(file, &out).is_err() {
        std::fs::copy(file, &out).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(file);
    }
    Ok(out)
}

/// Seconds each slide stays on screen in a slide-show video.
const SLIDE_SECS: u32 = 5;

pub fn convert(ctx: &JobCtx, job: &ConvertJob) -> Res<Outcome> {
    let work = app_dir().join("tmp").join(format!(
        "lo-{}-{}",
        std::process::id(),
        WORK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let result = (|| -> Res<Outcome> {
        let to = job.fmt.ext.as_str();
        let stem = stem_of(&job.input);
        let bytes_in = path_size(&job.input);
        let detail = format!(
            "LibreOffice {}",
            if find_soffice().is_some_and(|p| p.starts_with(addon_dir())) { LO_VERSION } else { "" }
        )
        .trim()
        .to_string();
        match job.fmt.extra.as_str() {
            // Slides / pages as pictures: LibreOffice makes a PDF, PDFium renders every page.
            "pages" => {
                let pdf = run_lo(ctx, &job.input, &job.in_ext, "pdf", &work)?;
                let mut j = job.clone();
                j.input = pdf;
                j.in_ext = "pdf".into();
                j.kind = Kind::Pdf;
                j.fmt = Fmt::new(to, &to.to_uppercase(), Class::Image, if to == "jpg" { "jpeg" } else { to });
                let mut r = crate::pdfops::pdf_to_images(ctx, &j)?;
                // pdf_to_images names the folder after the PDF in `work`'s parent; it is already the job's out_dir.
                r.bytes_in = bytes_in;
                r.detail = format!("{detail} · {}", r.detail);
                Ok(r)
            }
            // Slide show video: every slide for a few seconds, 1080p.
            "video" => {
                let pdf = run_lo(ctx, &job.input, &job.in_ext, "pdf", &work)?;
                let frames = work.join("frames");
                std::fs::create_dir_all(&frames).map_err(|e| e.to_string())?;
                let mut j = job.clone();
                j.input = pdf;
                j.in_ext = "pdf".into();
                j.kind = Kind::Pdf;
                j.out_dir = frames.clone();
                j.fmt = Fmt::new("png", "PNG", Class::Image, "png");
                j.opts = Opts { dpi: 220, ..job.opts.clone() };
                let r = crate::pdfops::pdf_to_images(ctx, &j)?;
                let dir = r.outputs.first().cloned().ok_or("no pages")?;
                let mut pages: Vec<PathBuf> =
                    std::fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten().map(|e| e.path()).collect();
                pages.sort();
                if pages.is_empty() {
                    return Err(tr!("Prezentace nemá žádné snímky.", "The presentation has no slides.").into());
                }
                // ffmpeg concat list: each slide SLIDE_SECS seconds. The last entry is repeated (the concat demuxer
                // ignores the last duration otherwise) and the output is cut to the exact length with -t.
                let total = (pages.len() as u32 * SLIDE_SECS) as f64;
                let mut list = String::new();
                for p in &pages {
                    list.push_str(&format!(
                        "file '{}'\nduration {SLIDE_SECS}\n",
                        p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''")
                    ));
                }
                list.push_str(&format!(
                    "file '{}'\n",
                    pages.last().unwrap().to_string_lossy().replace('\\', "/").replace('\'', "'\\''")
                ));
                let list_path = work.join("slides.txt");
                std::fs::write(&list_path, list).map_err(|e| e.to_string())?;
                let video = work.join(format!("{stem}.{to}"));
                let codec: &[&str] = if to == "webm" {
                    &["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "32"]
                } else {
                    &["-c:v", "libx264", "-crf", "20", "-tune", "stillimage"]
                };
                let mut a: Vec<String> = ["-f", "concat", "-safe", "0", "-i"].iter().map(|s| s.to_string()).collect();
                a.push(list_path.to_string_lossy().to_string());
                a.extend(
                    ["-vf", "scale=1920:1080:force_original_aspect_ratio=decrease:flags=lanczos,pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black,format=yuv420p", "-r", "30"]
                        .iter()
                        .map(|s| s.to_string()),
                );
                a.extend(codec.iter().map(|s| s.to_string()));
                if to == "mp4" {
                    a.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
                }
                a.extend(["-t".to_string(), format!("{total}")]);
                a.push(video.to_string_lossy().to_string());
                crate::ffmpeg::run_plain(ctx, a, Some(total))?;
                let out = deliver(&video, &job.out_dir, &format!("{stem}.{to}"))?;
                let bytes_out = path_size(&out);
                Ok(Outcome {
                    outputs: vec![out],
                    bytes_in,
                    bytes_out,
                    engine: Engine::Cpu,
                    detail: trf!(
                        "{detail} · {} snímků × {SLIDE_SECS} s · 1080p",
                        "{detail} · {} slides × {SLIDE_SECS} s · 1080p",
                        pages.len()
                    ),
                    media_secs: total,
                })
            }
            _ => {
                let produced = run_lo(ctx, &job.input, &job.in_ext, to, &work)?;
                let out = deliver(&produced, &job.out_dir, &format!("{stem}.{to}"))?;
                ctx.shared.set_frac(1.0);
                Ok(Outcome {
                    outputs: vec![out.clone()],
                    bytes_in,
                    bytes_out: path_size(&out),
                    engine: Engine::Cpu,
                    detail,
                    media_secs: 0.0,
                })
            }
        }
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Targets for files LibreOffice opens. `pandoc_too` = the input is also readable by Pandoc (docx / odt / rtf), so
/// the text-document list only adds what Pandoc cannot write.
pub fn targets(in_ext: &str) -> Vec<Fmt> {
    let o = |e: &str, n: &str| Fmt::new(e, n, Class::Office, "");
    let mut v = Vec::new();
    match kind_of(in_ext) {
        "slides" => {
            v.push(o("pdf", "PDF"));
            v.push(o("pptx", "PowerPoint"));
            v.push(o("ppsx", tr!("PowerPoint prezentace (PPSX)", "PowerPoint show (PPSX)")));
            v.push(o("odp", "OpenDocument"));
            v.push(o("ppt", "PowerPoint 97"));
            v.push(Fmt::new("png", tr!("Snímky jako PNG", "Slides as PNG"), Class::Office, "pages"));
            v.push(Fmt::new("jpg", tr!("Snímky jako JPG", "Slides as JPG"), Class::Office, "pages"));
            v.push(Fmt::new("mp4", tr!("Video ze snímků (MP4)", "Slide-show video (MP4)"), Class::Office, "video"));
            v.push(Fmt::new("webm", tr!("Video ze snímků (WebM)", "Slide-show video (WebM)"), Class::Office, "video"));
        }
        "sheet" => {
            v.push(o("pdf", "PDF"));
            v.push(o("xlsx", "Excel"));
            v.push(o("ods", "OpenDocument"));
            v.push(o("csv", "CSV"));
            v.push(o("xls", "Excel 97"));
            v.push(o("html", "HTML"));
        }
        "draw" => {
            v.push(o("pdf", "PDF"));
            v.push(o("svg", "SVG"));
            v.push(o("png", "PNG"));
            v.push(o("odg", "OpenDocument"));
        }
        _ => {
            v.push(o("pdf", "PDF"));
            v.push(o("docx", "Word"));
            v.push(o("odt", "OpenDocument"));
            v.push(o("doc", "Word 97"));
            v.push(o("rtf", "RTF"));
            v.push(o("txt", tr!("Prostý text", "Plain text")));
            v.push(o("html", "HTML"));
            v.push(o("epub", "EPUB"));
        }
    }
    v.retain(|f| f.ext != in_ext);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_encodes_spaces_and_accents() {
        assert_eq!(file_url(Path::new(r"C:\Users\Jan Novák\lo")), "file:///C:/Users/Jan%20Nov%C3%A1k/lo");
        assert_eq!(file_url(Path::new("/home/a b/lo")), "file:///home/a%20b/lo");
    }

    /// The whole add-on install as the user gets it: download (376 MB, network!), SHA-256, unpack, prune.
    /// Not run by default. `TC_LO_ONLINE=1 cargo test --no-default-features install_online -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn install_online() {
        if std::env::var_os("TC_LO_ONLINE").is_none() {
            return;
        }
        let t = std::time::Instant::now();
        let so = install(&|_, _| {}, &|| false).unwrap();
        let size: u64 = walkdir::WalkDir::new(addon_dir())
            .into_iter()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum();
        println!("installed {} in {:.0} s · {} MB on disk", so.display(), t.elapsed().as_secs_f64(), size / 1_000_000);
        assert!(so.exists());
        // The download leftovers are gone.
        assert!(!app_dir().join("tmp").join(format!("lo-download-{}", std::process::id())).exists());
    }

    /// Unpacks an already downloaded MSI the way the app does (not run by default: needs the 376 MB MSI).
    /// `TC_LO_MSI=path\to\LibreOffice.msi cargo test --no-default-features install_from_downloaded_msi -- --ignored`
    #[test]
    #[ignore]
    fn install_from_downloaded_msi() {
        let Some(msi) = std::env::var_os("TC_LO_MSI").map(PathBuf::from) else { return };
        let so = install_from_msi(&msi).unwrap();
        assert!(so.exists(), "{}", so.display());
        assert!(addon_dir().join(".ok").exists());
        assert!(!addon_dir().join("help").exists() && !addon_dir().join("Fonts").exists());
        let size: u64 = walkdir::WalkDir::new(addon_dir())
            .into_iter()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum();
        println!("add-on: {} · {} MB", so.display(), size / 1_000_000);
        // With TC_SOFFICE unset, the add-on is found.
        if std::env::var_os("TC_SOFFICE").is_none() {
            assert_eq!(find_soffice().as_deref(), Some(so.as_path()));
        }
    }

    #[test]
    fn office_inputs_get_office_targets() {
        assert!(targets("ppsx").iter().any(|f| f.ext == "pdf"));
        assert!(targets("ppsx").iter().any(|f| f.ext == "mp4" && f.extra == "video"));
        assert!(!targets("pptx").iter().any(|f| f.ext == "pptx"));
        assert!(targets("xlsx").iter().any(|f| f.ext == "csv"));
        assert!(targets("doc").iter().any(|f| f.ext == "docx"));
    }
}
