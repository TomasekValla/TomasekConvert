//! Office fidelity tests (LibreOffice): presentations, spreadsheets and old Word files keep their content.
//! Skipped (with a note) when no LibreOffice is available.
//! Run: `cargo test --no-default-features fidelity_office -- --test-threads=1 --nocapture`
use crate::fidelity::{compare, convert, ctx, pandoc, profile, profile_pandoc, run, words, Level, MASTER_MD};
use crate::{job::JobCtx, office};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join("tc-fidelity-office").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn lo_available() -> bool {
    if office::available() {
        return true;
    }
    println!("LibreOffice not available - office fidelity tests skipped");
    false
}

/// LibreOffice itself, for making corpus files in formats nothing else writes (PPSX, PPT, XLS, DOC ...).
fn lo_make(input: &Path, to: &str, out: &Path, infilter: Option<&str>) -> PathBuf {
    let so = office::find_soffice().unwrap();
    let profile = std::env::temp_dir().join("tc-fidelity-office").join("lo-profile");
    let mut c = Command::new(so);
    c.args(["--headless", "--norestore", "--nolockcheck", "--nodefault"])
        .arg(format!("-env:UserInstallation={}", office::file_url(&profile)));
    if let Some(f) = infilter {
        c.arg(format!("--infilter={f}"));
    }
    c.arg("--convert-to").arg(to).arg("--outdir").arg(out).arg(input);
    run(&mut c);
    let stem = input.file_stem().unwrap().to_string_lossy().to_string();
    let ext = to.split(':').next().unwrap();
    let p = out.join(format!("{stem}.{ext}"));
    assert!(p.exists(), "LibreOffice did not make {}", p.display());
    p
}

fn pic(ctx: &JobCtx, d: &Path) {
    let ff = ctx.tools.ffmpeg.as_deref().unwrap();
    run(Command::new(ff)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=640x400", "-frames:v", "1"])
        .arg(d.join("pic.png")));
}

fn pdf_pages(ctx: &JobCtx, pdf: &Path) -> usize {
    profile(ctx, pdf).pages
}

const SLIDES_MD: &str = r#"---
title: Prezentace – Příliš žluťoučký kůň
---

# Úvod

Ďábelské ódy úpěl kůň. Speciální znaky: € „uvozovky“ – pomlčka.

# Tabulka

| Jméno | Město |
|-------|-------|
| Řehoř Ďurďa | Ústí nad Labem |

# Obrázek

![Testovací obrázek](pic.png)
"#;

#[test]
fn fidelity_office_slides() {
    if !lo_available() {
        return;
    }
    let ctx = ctx();
    let d = dir("slides");
    pic(&ctx, &d);
    std::fs::write(d.join("deck.md"), SLIDES_MD).unwrap();
    run(Command::new(pandoc(&ctx.tools)).current_dir(&d).args(["deck.md", "-o", "deck.pptx"]));
    let pptx = d.join("deck.pptx");
    let mut inputs = vec![pptx.clone()];
    for to in ["ppsx", "ppt", "odp"] {
        inputs.push(lo_make(&pptx, to, &d.join("corpus"), None));
    }
    let slides = 4; // title + 3
    let want = words("Prezentace Příliš žluťoučký kůň Ďábelské ódy úpěl Řehoř Ďurďa Ústí nad Labem");
    let mut problems = Vec::new();
    for input in &inputs {
        let ext = input.extension().unwrap().to_string_lossy().to_string();
        let out = d.join(format!("out-{ext}"));
        // PDF: every slide is a page, the text is there.
        match convert(&ctx, input, "pdf", &out.join("pdf")) {
            Ok(pdf) => {
                let p = profile(&ctx, &pdf);
                if p.pages != slides {
                    problems.push(format!("{ext} -> pdf: {} pages instead of {slides}", p.pages));
                }
                let have = words(&p.text);
                let missing: Vec<&String> = want.iter().filter(|w| !have.contains(w)).collect();
                if !missing.is_empty() {
                    problems.push(format!("{ext} -> pdf: missing words {missing:?}"));
                }
                if p.images < 1 {
                    problems.push(format!("{ext} -> pdf: the picture is gone"));
                }
            }
            Err(e) => problems.push(format!("{ext} -> pdf failed: {e}")),
        }
        // Pictures: one per slide.
        match convert(&ctx, input, "png", &out.join("png")) {
            Ok(folder) => {
                let n = std::fs::read_dir(&folder).map(|r| r.count()).unwrap_or(0);
                if n != slides {
                    problems.push(format!("{ext} -> png: {n} pictures instead of {slides}"));
                }
            }
            Err(e) => problems.push(format!("{ext} -> png failed: {e}")),
        }
        println!("{ext}: checked");
    }
    // Slide-show video from the PPSX: slides x 5 s.
    let ppsx = inputs.iter().find(|p| p.extension().is_some_and(|e| e == "ppsx")).unwrap();
    match convert(&ctx, ppsx, "mp4", &d.join("video")) {
        Ok(v) => {
            let p = crate::probe::run(&ctx.tools, &v).unwrap();
            let want_secs = (slides * 5) as f64;
            if (p.duration - want_secs).abs() > 0.5 {
                problems.push(format!("ppsx -> mp4: {:.1} s instead of {want_secs}", p.duration));
            }
            let vs = p.video().unwrap();
            if (vs.width, vs.height) != (1920, 1080) {
                problems.push(format!("ppsx -> mp4: {}x{}", vs.width, vs.height));
            }
        }
        Err(e) => problems.push(format!("ppsx -> mp4 failed: {e}")),
    }
    // Between presentation formats: the slides survive.
    match convert(&ctx, ppsx, "pptx", &d.join("ppsx-pptx")) {
        Ok(p) => {
            let pdf = convert(&ctx, &p, "pdf", &d.join("ppsx-pptx-pdf")).unwrap();
            let n = pdf_pages(&ctx, &pdf);
            if n != slides {
                problems.push(format!("ppsx -> pptx: {n} slides instead of {slides}"));
            }
        }
        Err(e) => problems.push(format!("ppsx -> pptx failed: {e}")),
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn fidelity_office_sheets() {
    if !lo_available() {
        return;
    }
    let ctx = ctx();
    let d = dir("sheets");
    let csv = "Jméno;Město;Částka\nOndřej Šťastný;Plzeň;1234,5\nŽofie Čermáková;České Budějovice;98765\nŘehoř Ďurďa;Ústí nad Labem;0,99\nCelkem;;=SUM(C2:C4)\n";
    std::fs::write(d.join("tabulka.csv"), csv).unwrap();
    let xlsx = lo_make(&d.join("tabulka.csv"), "xlsx", &d.join("corpus"), Some("CSV:59,34,76,1,,1029"));
    let inputs = vec![
        xlsx.clone(),
        lo_make(&xlsx, "xls", &d.join("corpus"), None),
        lo_make(&xlsx, "ods", &d.join("corpus"), None),
    ];
    let want = words("Ondřej Šťastný Plzeň Žofie Čermáková České Budějovice Řehoř Ďurďa Ústí nad Labem Celkem");
    let mut problems = Vec::new();
    for input in &inputs {
        let ext = input.extension().unwrap().to_string_lossy().to_string();
        match convert(&ctx, input, "pdf", &d.join(format!("{ext}-pdf"))) {
            Ok(pdf) => {
                let p = profile(&ctx, &pdf);
                let have = words(&p.text);
                let missing: Vec<&String> = want.iter().filter(|w| !have.contains(w)).collect();
                if !missing.is_empty() {
                    problems.push(format!("{ext} -> pdf: missing {missing:?}"));
                }
                // The formula is calculated, not printed as "=SUM(...)".
                if !p.text.contains("100000") || p.text.contains("SUM") {
                    problems
                        .push(format!("{ext} -> pdf: formula not calculated: {}", p.text.lines().last().unwrap_or("")));
                }
            }
            Err(e) => problems.push(format!("{ext} -> pdf failed: {e}")),
        }
        let to_csv = if ext == "csv" { None } else { Some(convert(&ctx, input, "csv", &d.join(format!("{ext}-csv")))) };
        if let Some(r) = to_csv {
            match r {
                Ok(c) => {
                    let text = std::fs::read_to_string(&c).unwrap_or_default();
                    for w in ["Ondřej Šťastný", "Ústí nad Labem", "1234.5", "0.99", "100000.49"] {
                        if !text.contains(w) {
                            problems.push(format!("{ext} -> csv: \"{w}\" missing in {text:?}"));
                        }
                    }
                }
                Err(e) => problems.push(format!("{ext} -> csv failed: {e}")),
            }
        }
        println!("{ext}: checked");
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn fidelity_office_old_word() {
    if !lo_available() {
        return;
    }
    let ctx = ctx();
    let d = dir("doc");
    pic(&ctx, &d);
    std::fs::write(d.join("master.md"), MASTER_MD.replace("{width=50%}", "")).unwrap();
    run(Command::new(pandoc(&ctx.tools)).current_dir(&d).args(["master.md", "-o", "master.docx"]));
    let master = profile_pandoc(&ctx.tools, &d.join("master.md"));
    let doc = lo_make(&d.join("master.docx"), "doc", &d.join("corpus"), None);
    let mut problems = Vec::new();
    for to in ["pdf", "docx", "odt"] {
        match convert(&ctx, &doc, to, &d.join(format!("doc-{to}"))) {
            Ok(out) => {
                // Judged as the reader sees it: LibreOffice keeps captioned pictures in frames, which Pandoc (the
                // usual checker) does not read - so DOCX / ODT results are rendered to PDF and compared like a PDF.
                let judged = if to == "pdf" {
                    out.clone()
                } else {
                    lo_make(&out, "pdf", &d.join(format!("doc-{to}-render")), None)
                };
                let v = compare(&master, &profile(&ctx, &judged), "pdf");
                println!("doc -> {to}: {:?} {:?}", v.level(), v.issues);
                if v.level() == Level::Fail {
                    problems.push(format!("doc -> {to}: {:?}", v.issues));
                }
            }
            Err(e) => problems.push(format!("doc -> {to} failed: {e}")),
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
