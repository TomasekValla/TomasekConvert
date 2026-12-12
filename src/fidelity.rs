//! Fidelity tests: is a converted file still intact?
//!
//! A test that only checks "an output file exists" lets broken conversions through. These tests convert a rich master
//! document into every input format, convert each of those into every output format with the real converter
//! (`run_convert`), and compare what the output still contains with what the master had: text and diacritics, word
//! order, title, headings, tables, images, list items, footnotes, code, math, and (for PDF) nearly empty pages.
//!
//! Every route gets a verdict (pass / warn / fail) and the whole matrix is written to `target/fidelity-report.md`.
//! Routes that are known to be broken are listed in `KNOWN_BROKEN` with the bug they belong to; the test fails when a
//! route breaks that is not on the list (regression) and when a listed route starts passing (update the list).
//!
//! Run: `cargo test --no-default-features fidelity -- --test-threads=1 --nocapture`
//! Needs ffmpeg, pandoc, typst in PATH and `TC_PDFIUM` pointing to the pdfium library.
use crate::{convert::run_convert, formats::*, hw, job::*, opts::Opts, tools::Tools, util::full_ext};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

// ---------------------------------------------------------------------------------------------------------------
// Master document
// ---------------------------------------------------------------------------------------------------------------

/// Title that has to survive every conversion (B1: it used to be replaced by the file name).
pub(crate) const TITLE: &str = "Testovací dokument – Příliš žluťoučký kůň";

pub(crate) const MASTER_MD: &str = r#"---
title: Testovací dokument – Příliš žluťoučký kůň
author: Fidelity Test
---

# Kapitola první: Úvod

Příliš žluťoučký kůň úpěl ďábelské ódy. **Tučně**, *kurzíva*, `kód` a [odkaz](https://example.com).
Poznámka pod čarou[^1]. Speciální znaky: € © ® „uvozovky“ ‚jednoduché‘ – pomlčka … ½ ≤ ≥.

[^1]: Text poznámky pod čarou s diakritikou ěščřžýáíé.

## Seznamy

1. První položka
2. Druhá položka
   - vnořená Alfa
   - vnořená Beta
3. Třetí položka

## Tabulka

| Jméno | Město | Částka |
|:------|:-----:|-------:|
| Ondřej Šťastný | Plzeň | 1234,50 |
| Žofie Čermáková | České Budějovice | 98765,00 |
| Řehoř Ďurďa | Ústí nad Labem | 0,99 |

## Obrázek

![Testovací obrázek s popiskem](pic.png){width=50%}

## Kód a citace

```python
def ahoj(jmeno):
    return "Ahoj, " + jmeno
```

> Citace: Kdo jinému jámu kopá, sám do ní padá.

Vzorec: $E = mc^2$.

# Kapitola druhá: Dlouhý odstavec

Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna
aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.
Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat nulla pariatur.
"#;

/// Input formats the master is turned into (by Pandoc, except PDF which goes through our own converter).
/// RTF is not an input yet: Pandoc's RTF writer already drops the footnote, so it cannot make a clean corpus file
/// (an office engine will).
const INPUTS: &[&str] = &["md", "docx", "odt", "html", "epub", "pdf"];
/// Output formats every input is converted to.
const OUTPUTS: &[&str] = &["pdf", "docx", "odt", "html", "md", "epub", "rtf", "txt"];

/// Second master: the document from the first bug report, which triggered a page-layout bug (B2).
const LAYOUT_MD: &str = r#"---
title: Testovací dokument – Příliš žluťoučký kůň
author: Test
---

# Kapitola 1: Úvod

Příliš žluťoučký kůň úpěl ďábelské ódy. **Tučně**, *kurzíva*, ~~přeškrtnuté~~, `kód` a [odkaz](https://example.com).
Poznámka pod čarou[^1]. Speciální znaky: € © ® ™ „uvozovky“ ‚jednoduché‘ – pomlčka — dlouhá … 你好 😀 ½ ≤ ≥ ∑ √.

[^1]: Text poznámky pod čarou s diakritikou ěščřžýáíé.

## 1.1 Seznamy

1. První položka
2. Druhá položka
   - vnořená A
   - vnořená B
3. Třetí položka

- [ ] úkol nehotový
- [x] úkol hotový

## 1.2 Tabulka

| Jméno | Město | Částka (Kč) |
|:------|:-----:|------------:|
| Ondřej Šťastný | Plzeň | 1 234,50 |
| Žofie Čermáková | České Budějovice | 98 765,00 |
| Řehoř Ďurďa | Ústí nad Labem | 0,99 |

## 1.3 Obrázek

![Testovací obrázek s popiskem](pic.png){width=50%}

## 1.4 Kód a citace

```python
def ahoj(jmeno: str) -> str:
    return f"Ahoj, {jmeno}!"  # komentář
```

> Citace: „Kdo jinému jámu kopá, sám do ní padá.“

Vzorec: $E = mc^2$ a $\sum_{i=1}^{n} i = \frac{n(n+1)}{2}$.

---

# Kapitola 2: Dlouhý odstavec

Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna
aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.
Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat nulla pariatur. Excepteur sint
occaecat cupidatat non proident, sunt in culpa qui officia deserunt mollit anim id est laborum.
"#;

/// Routes that are broken today, with the bug id from the project's bug list.
/// Keep this list honest: it is a ratchet, the test fails both on new damage and on a listed route that got fixed.
/// Format: (master, input, output, bug).
const KNOWN_BROKEN: &[(&str, &str, &str, &str)] = &[
    // B12: RTF output drops footnotes, list numbers, code and math
    ("rich", "md", "rtf", "B12"),
    ("rich", "docx", "rtf", "B12"),
    ("rich", "odt", "rtf", "B12"),
    ("rich", "html", "rtf", "B12"),
    ("rich", "epub", "rtf", "B12"),
    // B2: ODT -> PDF leaves a heading alone on a nearly empty page - only on the Pandoc + Typst path; with
    // LibreOffice (which takes ODT -> PDF when available) the route passes.
    ("rich", "odt", "pdf", "B2 without LibreOffice"),
    ("layout", "odt", "pdf", "B2 without LibreOffice"),
    // B14: ODT -> EPUB adds an empty chapter (empty heading)
    ("rich", "odt", "epub", "B14"),
    // B4: PDF -> document loses tables, images, lists, footnotes, title, formulas
    ("rich", "pdf", "docx", "B4"),
    ("rich", "pdf", "odt", "B4"),
    ("rich", "pdf", "html", "B4"),
    ("rich", "pdf", "md", "B4"),
    ("rich", "pdf", "epub", "B4"),
    ("rich", "pdf", "rtf", "B4"),
];

// ---------------------------------------------------------------------------------------------------------------
// Profile: what a document contains
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Profile {
    pub text: String,
    pub title: Option<String>,
    pub headings: usize,
    pub tables: usize,
    pub images: usize,
    pub list_items: usize,
    pub notes: usize,
    pub code_blocks: usize,
    pub math: usize,
    /// PDF only: number of pages and the 1-based numbers of nearly empty pages (not counting the last one).
    pub pages: usize,
    pub near_empty_pages: Vec<usize>,
    /// True when the structure counts above are meaningful (structured formats).
    pub structured: bool,
    /// Image targets as written in the document, and the ones that point to a file that does not exist
    /// (an HTML or Markdown output referring to a picture that was never written next to it).
    pub image_refs: Vec<String>,
    pub broken_images: Vec<String>,
}

fn walk(v: &Value, p: &mut Profile, heads: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            if let Some(Value::String(t)) = o.get("t") {
                match t.as_str() {
                    "Header" => {
                        let mut s = String::new();
                        if let Some(c) = o.get("c").and_then(|c| c.get(2)) {
                            inline_text(c, &mut s);
                        }
                        heads.push(s);
                    }
                    "Table" => p.tables += 1,
                    "Image" => {
                        p.images += 1;
                        if let Some(url) =
                            o.get("c").and_then(|c| c.get(2)).and_then(|t| t.get(0)).and_then(|u| u.as_str())
                        {
                            p.image_refs.push(url.to_string());
                        }
                    }
                    "Note" => p.notes += 1,
                    "CodeBlock" => p.code_blocks += 1,
                    "Math" => p.math += 1,
                    "BulletList" => p.list_items += o.get("c").and_then(|c| c.as_array()).map_or(0, |a| a.len()),
                    "OrderedList" => {
                        p.list_items +=
                            o.get("c").and_then(|c| c.get(1)).and_then(|c| c.as_array()).map_or(0, |a| a.len())
                    }
                    _ => {}
                }
            }
            for (_, c) in o {
                walk(c, p, heads);
            }
        }
        Value::Array(a) => a.iter().for_each(|c| walk(c, p, heads)),
        _ => {}
    }
}

/// Pandoc metadata value (MetaInlines / MetaString / MetaList ...) as plain text.
fn meta_text(v: &Value) -> String {
    let mut s = String::new();
    match v.get("t").and_then(|t| t.as_str()) {
        Some("MetaString") => s.push_str(v.get("c").and_then(|c| c.as_str()).unwrap_or("")),
        Some("MetaList") => {
            for i in v.get("c").and_then(|c| c.as_array()).into_iter().flatten() {
                s.push_str(&meta_text(i));
                s.push(' ');
            }
        }
        _ => {
            if let Some(c) = v.get("c") {
                inline_text(c, &mut s);
            }
        }
    }
    s.trim().to_string()
}

/// Plain text of pandoc inlines (for the title).
fn inline_text(v: &Value, out: &mut String) {
    match v {
        Value::Object(o) => match o.get("t").and_then(|t| t.as_str()) {
            Some("Str") => out.push_str(o.get("c").and_then(|c| c.as_str()).unwrap_or("")),
            Some("Space" | "SoftBreak" | "LineBreak") => out.push(' '),
            _ => {
                if let Some(c) = o.get("c") {
                    inline_text(c, out);
                }
            }
        },
        Value::Array(a) => a.iter().for_each(|c| inline_text(c, out)),
        _ => {}
    }
}

pub(crate) fn pandoc(tools: &Tools) -> &Path {
    tools.pandoc.as_deref().expect("pandoc is needed for the fidelity tests")
}

pub(crate) fn run(cmd: &mut Command) -> Vec<u8> {
    let o = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(o.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&o.stderr));
    o.stdout
}

fn strip_tex_commands(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && it.peek().is_some_and(|n| n.is_ascii_alphabetic()) {
            while it.peek().is_some_and(|n| n.is_ascii_alphabetic()) {
                it.next();
            }
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

/// Profile of a structured document, read through Pandoc.
pub(crate) fn profile_pandoc(tools: &Tools, file: &Path) -> Profile {
    let ext = full_ext(file);
    let reader = pandoc_reader(&ext);
    let json = run(Command::new(pandoc(tools)).arg("-f").arg(reader).arg("-t").arg("json").arg(file));
    let v: Value = serde_json::from_slice(&json).expect("pandoc json");
    let mut p = Profile { structured: true, ..Default::default() };
    let mut heads = Vec::new();
    walk(&v["blocks"], &mut p, &mut heads);
    if let Some(t) = v["meta"].get("title") {
        let s = meta_text(t);
        if !s.is_empty() {
            p.title = Some(s);
        }
    }
    // Formats that keep pictures as separate files (HTML, Markdown, ...) must have written them next to the output.
    // Containers (DOCX, ODT, EPUB, RTF) embed their own media, so their internal paths are not checked here.
    if !matches!(ext.as_str(), "docx" | "odt" | "epub" | "rtf") {
        let base = file.parent().unwrap_or(Path::new("."));
        p.broken_images = p
            .image_refs
            .iter()
            .filter(|u| !u.starts_with("data:") && !u.contains("://"))
            .filter(|u| !base.join(u.replace("%20", " ")).exists())
            .cloned()
            .collect();
    }
    // HTML/ODT show the title as a title-styled heading, which Pandoc reads back as a heading: not a body heading.
    p.headings = heads.iter().filter(|h| words(h) != words(TITLE)).count();
    let plain =
        run(Command::new(pandoc(tools)).arg("-f").arg(reader).arg("-t").arg("plain").arg("--wrap=none").arg(file));
    // Formulas Pandoc cannot show as plain text stay as TeX (\sum, \frac): drop the command names, they are markup.
    p.text = strip_tex_commands(&String::from_utf8_lossy(&plain));
    // Title and author stored as metadata count as text too (a PDF prints them on the page).
    let author = v["meta"].get("author").map(meta_text).unwrap_or_default();
    if let Some(t) = &p.title {
        p.text = format!("{t}\n{author}\n{}", p.text);
    }
    p
}

/// Profile of a PDF: text, images, pages, nearly empty pages (PDFium).
fn profile_pdf(ctx: &JobCtx, file: &Path) -> Profile {
    use pdfium_render::prelude::*;
    let pdfium = crate::pdfops::pdfium(ctx).expect("pdfium");
    let doc = pdfium.load_pdf_from_file(file, None).expect("open pdf");
    let mut p = Profile::default();
    let n = doc.pages().len() as usize;
    p.pages = n;
    if let Some(t) = doc.metadata().get(PdfDocumentMetadataTagType::Title) {
        if !t.value().trim().is_empty() {
            p.title = Some(t.value().trim().to_string());
        }
    }
    for (i, page) in doc.pages().iter().enumerate() {
        let text = page.text().map(|t| t.all()).unwrap_or_default();
        p.text.push_str(&text);
        p.text.push('\n');
        p.images += page.objects().iter().filter(|o| o.object_type() == PdfPageObjectType::Image).count();
        // Ink: share of non-white pixels at low resolution. A page that is not the last one and carries almost
        // nothing is what B2 looked like (a lone heading, the image pushed to the next page).
        if i + 1 < n {
            let bmp = page.render_with_config(&PdfRenderConfig::new().scale_page_by_factor(0.3)).expect("render");
            let img = bmp.as_image().expect("image").to_luma8();
            let dark = img.pixels().filter(|px| px.0[0] < 200).count();
            let ink = dark as f64 / (img.width() as f64 * img.height() as f64);
            if ink < 0.01 {
                p.near_empty_pages.push(i + 1);
            }
        }
    }
    p
}

pub(crate) fn profile(ctx: &JobCtx, file: &Path) -> Profile {
    match full_ext(file).as_str() {
        "pdf" => profile_pdf(ctx, file),
        "txt" => Profile { text: std::fs::read_to_string(file).unwrap_or_default(), ..Default::default() },
        _ => profile_pandoc(&ctx.tools, file),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------------------------------------------

/// Maps presentation variants to plain characters: math italic/bold letters (Typst writes 𝐸 for E in formulas)
/// and superscript digits (² and footnote marks).
fn fold(c: char) -> char {
    let u = c as u32;
    match u {
        // Mathematical Alphanumeric Symbols: 13 alphabets of 52 letters (A-Z, a-z)
        0x1D400..=0x1D6A3 => {
            let i = (u - 0x1D400) % 52;
            char::from_u32(if i < 26 { 'A' as u32 + i } else { 'a' as u32 + i - 26 }).unwrap_or(c)
        }
        0x1D7CE..=0x1D7FF => char::from_u32('0' as u32 + (u - 0x1D7CE) % 10).unwrap_or(c),
        0x210E => 'h',
        _ => match c {
            '⁰' => '0',
            '¹' => '1',
            '²' => '2',
            '³' => '3',
            '⁴' => '4',
            '⁵' => '5',
            '⁶' => '6',
            '⁷' => '7',
            '⁸' => '8',
            '⁹' => '9',
            _ => c,
        },
    }
}

/// Words: lower-case runs of letters, and separately runs of digits (so "čarou1" from a footnote mark that PDF text
/// extraction glues to the word becomes "čarou" + "1"). Diacritics and other scripts are kept.
pub fn words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_digit = false;
    for c in s.chars().map(fold) {
        if c.is_alphanumeric() {
            let d = c.is_numeric();
            if !cur.is_empty() && d != cur_digit {
                out.push(std::mem::take(&mut cur));
            }
            cur_digit = d;
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Share of `want` items found in `have` (multiset).
fn recall<T: std::hash::Hash + Eq + Clone>(want: &[T], have: &[T]) -> f64 {
    if want.is_empty() {
        return 1.0;
    }
    let mut pool: HashMap<T, usize> = HashMap::new();
    for h in have {
        *pool.entry(h.clone()).or_default() += 1;
    }
    let mut hit = 0;
    for w in want {
        if let Some(n) = pool.get_mut(w) {
            if *n > 0 {
                *n -= 1;
                hit += 1;
            }
        }
    }
    hit as f64 / want.len() as f64
}

fn bigrams(w: &[String]) -> Vec<(String, String)> {
    w.windows(2).map(|p| (p[0].clone(), p[1].clone())).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Default, Clone)]
pub struct Verdict {
    pub issues: Vec<(Level, String)>,
}

impl Verdict {
    pub fn level(&self) -> Level {
        self.issues.iter().map(|i| i.0).max().unwrap_or(Level::Pass)
    }
    fn add(&mut self, l: Level, m: impl Into<String>) {
        self.issues.push((l, m.into()));
    }
}

/// Compares an output with the master. `structured` outputs must also keep the document structure.
pub fn compare(master: &Profile, out: &Profile, out_ext: &str) -> Verdict {
    let mut v = Verdict::default();
    let mw = words(&master.text);
    let ow = words(&out.text);
    // Digits-only tokens are ignored in the "extra text" check: page numbers and footnote marks are fine.
    let extra: Vec<String> = ow.iter().filter(|w| !w.chars().all(|c| c.is_ascii_digit())).cloned().collect();

    let r = recall(&mw, &ow);
    if r < 0.97 {
        let have: HashSet<&String> = ow.iter().collect();
        let missing: Vec<&String> = mw.iter().filter(|w| !have.contains(w)).take(8).collect();
        v.add(Level::Fail, format!("text lost: {:.0} % of words kept, missing e.g. {missing:?}", r * 100.0));
    }
    let br = recall(&bigrams(&mw), &bigrams(&ow));
    if br < 0.85 {
        v.add(Level::Fail, format!("text broken up or reordered: {:.0} % of word pairs kept", br * 100.0));
    }
    let p = recall(&extra, &mw);
    if p < 0.95 {
        let have: HashSet<&String> = mw.iter().collect();
        let junk: Vec<&String> = extra.iter().filter(|w| !have.contains(w)).take(8).collect();
        v.add(
            Level::Warn,
            format!("extra or garbled text: {:.0} % of output words are from the source, e.g. {junk:?}", p * 100.0),
        );
    }
    let accents: HashSet<char> = master.text.chars().filter(|c| c.is_alphabetic() && !c.is_ascii()).collect();
    let got: HashSet<char> = out.text.chars().collect();
    let mut lost: Vec<char> = accents.difference(&got).copied().collect();
    lost.sort_unstable();
    if !lost.is_empty() {
        v.add(Level::Fail, format!("letters lost: {}", lost.iter().collect::<String>()));
    }
    if let Some(t) = &master.title {
        let tw = words(t);
        let in_text = ow.windows(tw.len()).any(|w| w == tw.as_slice());
        let in_meta = out.title.as_ref().is_some_and(|ot| words(ot) == tw);
        if !in_text && !in_meta {
            v.add(Level::Fail, format!("title \"{t}\" lost (output title: {:?})", out.title));
        }
    }
    if out.structured {
        let mut need = |name: &str, want: usize, got: usize, lvl: Level| {
            if got != want {
                v.add(lvl, format!("{name}: {got} instead of {want}"));
            }
        };
        need("headings", master.headings, out.headings, Level::Fail);
        need("tables", master.tables, out.tables, Level::Fail);
        need("images", master.images, out.images, if out_ext == "rtf" { Level::Warn } else { Level::Fail });
        need("list items", master.list_items, out.list_items, Level::Fail);
        need("footnotes", master.notes, out.notes, Level::Fail);
        need("code blocks", master.code_blocks, out.code_blocks, Level::Warn);
        need("math", master.math, out.math, Level::Warn);
        if !out.broken_images.is_empty() {
            v.add(Level::Fail, format!("image file(s) missing next to the output: {:?}", out.broken_images));
        }
    }
    if out_ext == "pdf" {
        if out.images < master.images {
            v.add(Level::Fail, format!("images: {} instead of {}", out.images, master.images));
        }
        if !out.near_empty_pages.is_empty() {
            v.add(Level::Fail, format!("nearly empty page(s) {:?} of {}", out.near_empty_pages, out.pages));
        }
    }
    v
}

// ---------------------------------------------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------------------------------------------

pub(crate) fn ctx() -> JobCtx {
    let tools = Tools::prepare(|_| {});
    let si = Arc::new(hw::detect(&tools));
    JobCtx { shared: Shared::new(), si, tools: Arc::new(tools) }
}

pub(crate) fn convert(ctx: &JobCtx, input: &Path, to: &str, out_dir: &Path) -> Res<PathBuf> {
    let ext = full_ext(input);
    let kind = detect_kind(&ext, &ctx.si);
    let fmt = targets_for(kind, &ext, &ctx.si)
        .into_iter()
        .find(|f| f.ext == to)
        .ok_or_else(|| format!("{ext} -> {to} is not offered"))?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let job = ConvertJob {
        input: input.to_path_buf(),
        in_ext: ext,
        kind,
        fmt,
        opts: Opts::default(),
        out_dir: out_dir.to_path_buf(),
    };
    let r = run_convert(ctx, &job)?;
    r.outputs.into_iter().next().ok_or_else(|| "no output".to_string())
}

/// Builds the corpus: the master in each of `inputs`. Returns (format, path).
fn build_corpus(ctx: &JobCtx, dir: &Path, master_md: &str, inputs: &[&str]) -> Vec<(String, PathBuf)> {
    let ffmpeg = ctx.tools.ffmpeg.as_deref().expect("ffmpeg");
    run(Command::new(ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1200x800", "-frames:v", "1"])
        .arg(dir.join("pic.png")));
    let md = dir.join("master.md");
    std::fs::write(&md, master_md).unwrap();
    let mut out = vec![("md".to_string(), md.clone())];
    for f in inputs.iter().filter(|f| !matches!(**f, "md" | "pdf")) {
        let p = dir.join(format!("master.{f}"));
        let mut c = Command::new(pandoc(&ctx.tools));
        c.current_dir(dir).arg("master.md").arg("-o").arg(&p);
        if matches!(*f, "html" | "rtf") {
            c.arg("--standalone").arg("--embed-resources");
        }
        run(&mut c);
        out.push((f.to_string(), p));
    }
    // PDF input: made by our own md -> pdf route (no other PDF writer is bundled yet).
    if inputs.contains(&"pdf") {
        let p = convert(ctx, &md, "pdf", &dir.join("pdf-src")).expect("master pdf");
        out.push(("pdf".to_string(), p));
    }
    out
}

pub struct RouteResult {
    pub from: String,
    pub to: String,
    pub verdict: Verdict,
}

fn report(name: &str, about: &str, inputs: &[&str], outputs: &[&str], results: &[RouteResult]) -> String {
    let mut s = format!("# Fidelity report: {name}\n\nGenerated by `cargo test fidelity`. {about}\n\n");
    let _ = writeln!(s, "| from \\ to | {} |", outputs.join(" | "));
    let _ = writeln!(s, "|---|{}", "---|".repeat(outputs.len()));
    let mut by: BTreeMap<(&str, &str), &RouteResult> = BTreeMap::new();
    for r in results {
        by.insert((r.from.as_str(), r.to.as_str()), r);
    }
    for f in inputs {
        let cells: Vec<&str> = outputs
            .iter()
            .map(|t| match by.get(&(*f, *t)).map(|r| r.verdict.level()) {
                Some(Level::Pass) => "pass",
                Some(Level::Warn) => "warn",
                Some(Level::Fail) => "**FAIL**",
                None => "-",
            })
            .collect();
        let _ = writeln!(s, "| **{f}** | {} |", cells.join(" | "));
    }
    s.push_str("\n## Details\n\n");
    for r in results.iter().filter(|r| !r.verdict.issues.is_empty()) {
        let _ = writeln!(s, "### {} -> {}\n", r.from, r.to);
        for (l, m) in &r.verdict.issues {
            let _ = writeln!(
                s,
                "- {}: {m}",
                match l {
                    Level::Fail => "FAIL",
                    Level::Warn => "warn",
                    Level::Pass => "ok",
                }
            );
        }
        s.push('\n');
    }
    s
}

/// Converts the master from every input to every output, writes `target/fidelity-<name>.md` and enforces
/// `KNOWN_BROKEN` as a ratchet.
fn run_matrix(name: &str, about: &str, master_md: &str, inputs: &[&str], outputs: &[&str]) {
    let ctx = ctx();
    let dir = std::env::temp_dir().join("tc-fidelity").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let corpus = build_corpus(&ctx, &dir, master_md, inputs);
    let master = profile_pandoc(&ctx.tools, &dir.join("master.md"));
    // Sanity: the master itself has what we test for, otherwise every check below is meaningless.
    assert_eq!(master.title.as_deref(), Some(TITLE));
    assert!(
        master.headings >= 4 && master.tables == 1 && master.images == 1 && master.notes == 1 && master.list_items >= 5,
        "{master:?}"
    );

    let mut results = Vec::new();
    for (from, input) in &corpus {
        // The corpus file itself must be intact, or the route results would blame the wrong step.
        if from != "pdf" {
            let v = compare(&master, &profile(&ctx, input), from);
            assert!(v.level() != Level::Fail, "corpus file {from} is already damaged: {:?}", v.issues);
        }
        for to in outputs {
            if from == to {
                continue;
            }
            let out_dir = dir.join(format!("{from}-to-{to}"));
            let verdict = match convert(&ctx, input, to, &out_dir) {
                Ok(out) => compare(&master, &profile(&ctx, &out), to),
                Err(e) => {
                    let mut v = Verdict::default();
                    v.add(Level::Fail, format!("conversion failed: {e}"));
                    v
                }
            };
            println!("[{name}] {from:>5} -> {to:<5} {:?} {:?}", verdict.level(), verdict.issues);
            results.push(RouteResult { from: from.clone(), to: to.to_string(), verdict });
        }
    }

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("fidelity-{name}.md"));
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    std::fs::write(&path, report(name, about, inputs, outputs, &results)).unwrap();
    println!("report: {}", path.display());

    // Entries marked "without LibreOffice" only apply when LibreOffice is missing (it takes those routes otherwise).
    let lo = crate::office::available();
    let known: HashSet<(&str, &str)> = KNOWN_BROKEN
        .iter()
        .filter(|k| k.0 == name && !(lo && k.3.contains("without LibreOffice")))
        .map(|k| (k.1, k.2))
        .collect();
    let regressions: Vec<String> = results
        .iter()
        .filter(|r| r.verdict.level() == Level::Fail && !known.contains(&(r.from.as_str(), r.to.as_str())))
        .map(|r| format!("{} -> {}", r.from, r.to))
        .collect();
    let fixed: Vec<String> = results
        .iter()
        .filter(|r| r.verdict.level() != Level::Fail && known.contains(&(r.from.as_str(), r.to.as_str())))
        .map(|r| format!("{} -> {}", r.from, r.to))
        .collect();
    assert!(
        regressions.is_empty(),
        "[{name}] damaged output on routes not listed in KNOWN_BROKEN: {regressions:?} (see {})",
        path.display()
    );
    assert!(fixed.is_empty(), "[{name}] routes in KNOWN_BROKEN now pass, remove them from the list: {fixed:?}");
}

#[test]
fn fidelity_documents() {
    run_matrix(
        "rich",
        "Master: Czech text, title, headings, nested lists, table, image, footnote, code, quote, math.",
        MASTER_MD,
        INPUTS,
        OUTPUTS,
    );
}

#[test]
fn remote_pictures_are_not_downloaded() {
    // The app must not touch the internet: a picture on the web becomes a link instead of being fetched.
    let ctx = ctx();
    let dir = std::env::temp_dir().join("tc-fidelity").join("offline");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let md = dir.join("remote.md");
    std::fs::write(&md, "# Vzdálený obrázek\n\n![Logo z webu](https://example.invalid/logo.png)\n").unwrap();
    for to in ["docx", "html", "pdf"] {
        let out = convert(&ctx, &md, to, &dir.join(to)).unwrap_or_else(|e| panic!("md -> {to}: {e}"));
        let p = profile(&ctx, &out);
        assert_eq!(p.images, 0, "md -> {to}: remote picture was embedded");
        assert!(words(&p.text).contains(&"logo".to_string()), "md -> {to}: link text missing: {}", p.text);
    }
}

#[test]
fn fidelity_layout() {
    // The document from the owner's report (2026-11-19) where ODT -> PDF left a heading alone on an empty page.
    run_matrix(
        "layout",
        "Master: the document from the first bug report (emoji, CJK, task list, image at 50 % width).",
        LAYOUT_MD,
        &["md", "docx", "odt"],
        &["pdf"],
    );
}

// Unit tests of the checkers themselves: they must flag the damage seen in the owner's report.
#[cfg(test)]
mod checker_tests {
    use super::*;

    fn master() -> Profile {
        Profile {
            text: "Testovací dokument – Příliš žluťoučký kůň\nKapitola první\nŘehoř Ďurďa | Ústí nad Labem\nVzorec E = mc2 konec textu".into(),
            title: Some(TITLE.into()),
            headings: 2,
            tables: 1,
            images: 1,
            list_items: 3,
            structured: true,
            ..Default::default()
        }
    }

    #[test]
    fn words_ignore_presentation_differences() {
        assert_eq!(words("pod čarou1. Text"), ["pod", "čarou", "1", "text"]);
        assert_eq!(words("𝐸 = 𝑚𝑐2"), words("E = mc²"));
        assert_eq!(words("Ďábelské ÓDY"), ["ďábelské", "ódy"]);
    }

    #[test]
    fn intact_copy_passes() {
        let m = master();
        assert_eq!(compare(&m, &m, "docx").level(), Level::Pass);
    }

    #[test]
    fn lost_title_fails() {
        let m = master();
        let mut o = m.clone();
        o.title = Some("sample".into());
        o.text = o.text.replace("Testovací dokument – Příliš žluťoučký kůň\n", "sample\n");
        let v = compare(&m, &o, "pdf");
        assert_eq!(v.level(), Level::Fail);
        assert!(v.issues.iter().any(|i| i.1.contains("title")), "{v:?}");
    }

    #[test]
    fn lost_diacritics_fail() {
        let m = master();
        let mut o = m.clone();
        o.text = o.text.replace('ř', "r").replace('Ř', "R");
        let v = compare(&m, &o, "txt");
        assert!(v.issues.iter().any(|i| i.0 == Level::Fail && i.1.contains("letters lost")), "{v:?}");
    }

    #[test]
    fn flattened_table_and_dropped_image_fail() {
        let m = master();
        let mut o = m.clone();
        o.tables = 0;
        o.images = 0;
        let v = compare(&m, &o, "docx");
        assert!(v.issues.iter().any(|i| i.1.starts_with("tables")), "{v:?}");
        assert!(v.issues.iter().any(|i| i.1.starts_with("images")), "{v:?}");
    }

    #[test]
    fn garbled_math_is_reported() {
        // B4: "Vzorec: = 2 a ∑ =1" - the formula's letters vanish and the order breaks.
        let m = master();
        let mut o = m.clone();
        o.text = o.text.replace("Vzorec E = mc2 konec textu", "Vzorec = 2 a ∑ =1 konec textu");
        let v = compare(&m, &o, "docx");
        assert_ne!(v.level(), Level::Pass, "{v:?}");
    }

    #[test]
    fn near_empty_pdf_page_fails() {
        let m = master();
        let mut o = m.clone();
        o.structured = false;
        o.pages = 4;
        o.near_empty_pages = vec![2];
        let v = compare(&m, &o, "pdf");
        assert!(v.issues.iter().any(|i| i.1.contains("nearly empty")), "{v:?}");
    }
}
