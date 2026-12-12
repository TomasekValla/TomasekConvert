// V release buildu na Windows nechceme okno konzole.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Style lints this code base accepts on purpose: converter entry points take many plain arguments, task enums carry
// whole results, the GPU fallback ladder is a small tuple list, and the egui queue indexes two lists in step.
#![allow(clippy::too_many_arguments, clippy::large_enum_variant, clippy::type_complexity, clippy::needless_range_loop)]
// Tests build their options step by step from `Default::default()` on purpose (one changed value per line).
#![cfg_attr(test, allow(clippy::field_reassign_with_default, clippy::ptr_arg))]

#[macro_use]
mod i18n;
mod app;
mod appicon;
mod archive;
mod convert;
mod doc;
mod edits;
mod ffmpeg;
#[cfg(test)]
mod fidelity;
#[cfg(test)]
mod fidelity_office;
#[cfg(test)]
mod fidelity_video;
mod fitsize;
mod formats;
mod gpu;
mod hw;
mod image;
mod imgnative;
mod instance;
mod job;
mod office;
mod opts;
mod pdfops;
mod probe;
#[cfg(test)]
mod selftest;
mod shell;
mod stats;
mod theme;
mod tools;
mod trackops;
mod tray;
mod ui3;
mod ui_common;
mod ui_home;
mod ui_info;
mod ui_opts;
mod ui_pdf;
mod ui_queue;
mod ui_settings;
mod ui_setup;
mod ui_stats;
mod ui_tools;
mod update;
mod util;

/// Co přišlo z příkazové řádky.
pub struct Startup {
    pub files: Vec<std::path::PathBuf>,
    pub hidden: bool,
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Headless picture of the new UI (no window, no focus change): --ui3-snapshot out.png [list|options|picker]
    if let Some(i) = args.iter().position(|a| a == "--ui3-snapshot") {
        let out = std::path::PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "ui3.png".into()));
        let what = args.get(i + 2).cloned().unwrap_or_default();
        if let Err(e) = ui3::snapshot(&out, &what) {
            eprintln!("ui3 snapshot: {e}");
        }
        return Ok(());
    }
    let hidden = args.iter().any(|a| a == "--tray" || a == "--hidden");
    let files: Vec<std::path::PathBuf> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(std::path::PathBuf::from)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .filter(|p| p.exists())
        .collect();

    // 3.0: the new UI is the app. The 2.x interface stays one release longer behind --classic (same settings and
    // single-instance channel, so only one of them runs at a time).
    if !args.iter().any(|a| a == "--classic") {
        if instance::acquire() == instance::Role::Secondary {
            let msg = instance::hand_over(&files);
            let _ = instance::wait_consumed(&msg, std::time::Duration::from_secs(3));
            return Ok(());
        }
        update::cleanup(); // leftovers of a previous update (old exe, downloaded files)
        if let Err(e) = ui3::run(files, hidden) {
            eprintln!("ui3: {e}");
        }
        instance::release();
        return Ok(());
    }

    // už běží jiná instance? předej jí soubory a skonči
    if instance::acquire() == instance::Role::Secondary {
        let msg = instance::hand_over(&files);
        if instance::wait_consumed(&msg, std::time::Duration::from_secs(3)) {
            return Ok(());
        }
        // první instance neodpovídá (visí) -> nevnucujeme se, jen skončíme
        return Ok(());
    }

    update::cleanup(); // zbytky předchozí aktualizace (stará exe, stažené soubory)
    let settings = app::Settings::load();
    i18n::set_english(settings.lang != "cs");
    let (rgba, width, height) = appicon::rgba();
    let start_hidden = hidden && tray::supported() && settings.tray;
    let mut vp = egui::ViewportBuilder::default()
        .with_title("TomasekConvert")
        .with_app_id("TomasekConvert")
        .with_icon(egui::IconData { rgba, width, height })
        .with_inner_size([1280.0, 860.0])
        .with_min_inner_size([760.0, 560.0])
        .with_drag_and_drop(true);
    if start_hidden {
        vp = vp.with_visible(false);
    }
    let opts = eframe::NativeOptions { viewport: vp, ..Default::default() };
    let startup = Startup { files, hidden };
    let r = eframe::run_native("TomasekConvert", opts, Box::new(move |cc| Ok(Box::new(app::App::new(cc, startup)))));
    instance::release();
    r
}
