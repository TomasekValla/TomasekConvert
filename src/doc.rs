//! Dokumenty přes pandoc (+ typst pro PDF).
use crate::{formats::*, job::*, opts::Opts, stats::Engine, util::*};
use std::path::Path;

const EXTRACT_MEDIA_WRITERS: &[&str] = &[
    "markdown",
    "gfm",
    "rst",
    "org",
    "asciidoc",
    "textile",
    "mediawiki",
    "typst",
    "latex",
    "dokuwiki",
    "muse",
    "html5",
    "revealjs",
    "beamer",
];

/// Lua filtr pro pandoc: odstraní identifikátory a vnitřní odkazy, které typst nezná
/// (EPUB generuje id jako "ch001.xhtml#kapitola", což není platný label v Typstu).
const TYPST_FILTER: &str = r##"
local function noid(e) e.identifier = ""; return e end
return {
  { Header = noid, Div = noid, Span = noid, CodeBlock = noid, Image = noid, Figure = noid,
    Table = function(t) t.attr = pandoc.Attr(); return t end,
    Link = function(l)
      local tg = l.target
      if tg:match("^#") or (not tg:match("^[%a][%w+.-]*:") and tg:match("#")) or tg:match("%.x?html$") then
        return l.content
      end
      l.identifier = ""
      return l
    end },
}
"##;

/// Lua filter for every Pandoc run: pictures on the internet become links, so Pandoc never downloads anything
/// (it would fetch them to embed or extract them). The app stays offline.
const OFFLINE_FILTER: &str = r##"
function Image(img)
  if img.src:match("^%a[%w+.-]*://") then
    local text = #img.caption > 0 and img.caption or { pandoc.Str(img.src) }
    return pandoc.Link(text, img.src)
  end
end
"##;

/// Path of the offline filter, written once per process into the app's temp folder.
fn offline_filter() -> Res<std::path::PathBuf> {
    static PATH: std::sync::OnceLock<Result<std::path::PathBuf, String>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let dir = app_dir().join("tmp");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // One shared file (same content for every run), so nothing piles up in the temp folder.
        let p = dir.join("pandoc-offline.lua");
        std::fs::write(&p, OFFLINE_FILTER).map_err(|e| e.to_string())?;
        Ok(p)
    })
    .clone()
}

/// Options every Pandoc run gets: pictures linked by a relative path are looked up next to the *source* file (Pandoc
/// runs in the output or a temp folder), and nothing is downloaded.
fn common_args(cmd: &mut std::process::Command, input: &Path) -> Res<()> {
    let src_dir = input.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let search = std::env::join_paths([src_dir, Path::new(".")]).map_err(|e| e.to_string())?;
    let mut rp = std::ffi::OsString::from("--resource-path=");
    rp.push(search);
    cmd.arg(rp);
    let mut lf = std::ffi::OsString::from("--lua-filter=");
    lf.push(offline_filter()?);
    cmd.arg(lf);
    Ok(())
}

static WORK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Dokument -> PDF ve dvou krocích: pandoc -> .typ (obrázky jako relativní cesty), potom typst compile.
/// (Pandocí vestavěné volání typstu selhávalo na absolutních cestách typu C:/... u obrázků z EPUB/DOCX.)
fn run_pandoc_pdf(ctx: &JobCtx, input: &Path, reader: &str, out: &Path, o: &Opts) -> Res<()> {
    let pandoc = ctx.tools.pandoc.as_ref().ok_or(tr!("Pandoc není k dispozici", "Pandoc is not available"))?;
    let typst = ctx
        .tools
        .typst
        .as_ref()
        .ok_or(tr!("Typst (pro výstup PDF) není k dispozici", "Typst (needed for PDF output) is not available"))?;
    let work = app_dir().join("tmp").join(format!(
        "typ-{}-{}",
        std::process::id(),
        WORK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let typ = work.join("doc.typ");
    let result = (|| -> Res<()> {
        ctx.shared.set_note(tr!("Pandoc připravuje dokument…", "Pandoc is preparing the document…"));
        ctx.shared.set_indeterminate();
        std::fs::write(work.join("filter.lua"), TYPST_FILTER).map_err(|e| e.to_string())?;
        let mut cmd = command(pandoc);
        cmd.current_dir(&work);
        common_args(&mut cmd, input)?;
        cmd.arg("--lua-filter=filter.lua")
            .args(["-f", reader, "-t", "typst", "-s"])
            .arg(input)
            .arg("-o")
            .arg(&typ)
            .arg("--extract-media=media");
        cmd.args(["-V", &format!("papersize={}", o.paper), "-V", &format!("fontsize={}pt", o.font_pt.clamp(6, 24))]);
        // pevně daný font vložený v Typstu (bez něj starší šablony hlásí "font fallback list must not be empty")
        cmd.args(["-V", "mainfont=Libertinus Serif"]);
        // The document's own title is kept (B1: it used to be replaced by the file name).
        if o.toc {
            cmd.arg("--toc");
        }
        run_cmd(ctx, cmd, |_, _| {})?;
        ctx.shared.set_note(tr!("Typst sází PDF…", "Typst is typesetting the PDF…"));
        let mut t = command(typst);
        t.current_dir(&work).arg("compile").arg("--root").arg(&work).arg(&typ).arg(out);
        run_cmd(ctx, t, |_, _| {}).map(|_| ())
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

pub fn run_pandoc(
    ctx: &JobCtx,
    input: &Path,
    in_ext: &str,
    writer: &str,
    out: &Path,
    o: &Opts,
    to_pdf: bool,
    cwd: Option<&Path>,
) -> Res<()> {
    let reader = if matches!(in_ext, "txt" | "text") {
        "markdown+hard_line_breaks".to_string()
    } else {
        pandoc_reader(in_ext).to_string()
    };
    if to_pdf {
        return run_pandoc_pdf(ctx, input, &reader, out, o);
    }
    let pandoc = ctx.tools.pandoc.as_ref().ok_or(tr!("Pandoc není k dispozici", "Pandoc is not available"))?;
    let mut cmd = command(pandoc);
    common_args(&mut cmd, input)?;
    cmd.arg("-f").arg(reader).arg("-t").arg(writer);
    cmd.arg(input).arg("-o").arg(out);
    let stem = stem_of(input);
    // Always a complete document: without -s, Markdown/TXT/RTF lose the title and author and RTF is only a fragment.
    // The document's own title is kept; Pandoc falls back to the file name for an HTML <title> by itself (B1).
    cmd.arg("-s");
    if o.toc {
        cmd.arg("--toc");
    }
    // Writers that keep pictures as separate files: write them next to the output, also pictures that a Markdown
    // or HTML source links by a relative path (B11, B13).
    if EXTRACT_MEDIA_WRITERS.contains(&writer) {
        cmd.arg(format!("--extract-media={stem}_media"));
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    ctx.shared.set_note(tr!("Pandoc převádí…", "Pandoc is converting…"));
    ctx.shared.set_indeterminate();
    run_cmd(ctx, cmd, |_, _| {}).map(|_| ())
}

pub fn convert(ctx: &JobCtx, job: &ConvertJob) -> Res<Outcome> {
    let ext = job.fmt.ext.as_str();
    let to_pdf = job.fmt.class == Class::Pdf;
    let out = unique_path(job.out_dir.join(format!("{}.{}", stem_of(&job.input), ext)));
    let part = part_path(&out);
    run_pandoc(ctx, &job.input, &job.in_ext, &job.fmt.extra, &part, &job.opts, to_pdf, Some(&job.out_dir))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })?;
    finish_part(&part, &out)?;
    ctx.shared.set_frac(1.0);
    Ok(Outcome {
        outputs: vec![out.clone()],
        bytes_in: path_size(&job.input),
        bytes_out: path_size(&out),
        engine: Engine::Cpu,
        detail: if to_pdf { "Pandoc → Typst → PDF".to_string() } else { format!("Pandoc ({})", job.fmt.extra) },
        media_secs: 0.0,
    })
}
