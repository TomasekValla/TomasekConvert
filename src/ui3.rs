//! The new Slint UI (3.0), wired to the real conversion engine. Start: `TomasekConvert --ui3`.
//!
//! The window is a thin view: all state lives in `State` (UI thread only, in a thread-local), background work
//! (tool preparation, probing, conversions, the LibreOffice add-on) runs on threads and comes back with
//! `slint::invoke_from_event_loop`. Progress is polled by a timer that only runs while something converts, so the
//! idle app uses no CPU.
//!
//! Test helpers: TC_UI3_FILES="a;b" adds files at start, TC_UI3_AUTOCONVERT=1 converts them, TC_UI3_LIGHT=1,
//! TC_UI3_POS=x,y.
slint::include_modules!();

use crate::{
    app::{pick_default, Settings},
    convert,
    formats::*,
    hw::{self, SysInfo},
    job::*,
    office,
    opts::*,
    probe::{self, Probe},
    stats::{HistoryEntry, Stats},
    tools::Tools,
    util::*,
};
use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
use slint::{Color, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize},
        Arc,
    },
    time::Duration,
};

// ---------------------------------------------------------------- state

enum St {
    Ready,
    Running(Arc<Shared>),
    Done(Outcome, f64),
    Failed(String),
    Cancelled,
}

struct Item {
    path: PathBuf,
    name: String,
    size: u64,
    kind: Kind,
    in_ext: String,
    targets: Vec<Fmt>,
    sel: usize,
    choice: Choice,
    probe: Option<Probe>,
    state: St,
    /// 0 convert (presets / custom), 1 copy (streams as they are).
    mode: i32,
    /// Edit steps (the recipe line of the file).
    recipe: Recipe,
}

struct State {
    ui: slint::Weak<MainWindow>,
    model: Rc<VecModel<FileRow>>,
    /// The left list of the workspace (same order as `items`).
    list: Rc<VecModel<ListItem>>,
    /// The file shown in the middle column.
    selected: usize,
    /// The last step added (Enter in the wheel adds it again, e.g. to the next file).
    last_step: Option<String>,
    /// Preview frames by file (None while being made or when there is none).
    previews: std::collections::HashMap<PathBuf, Option<slint::Image>>,
    items: Vec<Item>,
    tools: Option<Arc<Tools>>,
    si: Option<Arc<SysInfo>>,
    settings: Settings,
    /// None = next to the source file.
    out_dir: Option<PathBuf>,
    slots: Arc<Slots>,
    stats: Stats,
    pending: Vec<PathBuf>,
    timer: slint::Timer,
    /// The (unfiltered) list shown in the format picker.
    picker: Vec<FmtItem>,
    /// LibreOffice add-on install note while it runs.
    addon: Option<String>,
    /// Parallel-jobs capacity and Auto flag shared with the scheduler (Settings changes them live).
    cap: Arc<AtomicUsize>,
    auto_par: Arc<AtomicBool>,
    update_status: String,
    /// Update: checked at start and every 6 hours, downloaded in the background, installed on a click or by itself
    /// while the window is hidden in the tray and nothing runs.
    update: crate::update::UpdateState,
    /// The window is on screen (false while hidden in the tray).
    shown: bool,
    auto_apply: bool,
    /// Result of the last Settings action that can fail (registry, shortcut ...).
    note: String,
    /// Tools page (PDF tools) and its own progress timer.
    tool: ToolRun,
    tool_timer: slint::Timer,
    /// What the new UI remembers on its own (last target per input type, privacy switch).
    prefs: Prefs,
    /// A conversion finished since the last batch started (for the taskbar attention request).
    batch_done: bool,
    /// The last action's message (join, stills, archive test…) and its result; shown before the batch summary for a
    /// while, so the 250 ms batch ticks do not wipe it.
    action_note: Option<(String, Option<PathBuf>, std::time::Instant)>,
    /// Background actions (stills, sheet, join, archive test): Stop cancels them, quitting too.
    bg: Vec<Arc<Shared>>,
    /// Videos and sounds waiting for their probe, and how many probes run (at most 4 at once).
    probe_queue: std::collections::VecDeque<PathBuf>,
    probing: usize,
    /// Icon in the notification area (Windows); the close button hides the window there when it exists.
    tray: Option<crate::tray::Tray>,
}

thread_local! {
    static ST: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    ST.with(|s| s.borrow_mut().as_mut().map(f))
}

/// Runs `f` on the UI thread with the state (from any thread).
fn later(f: impl FnOnce(&mut State) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with(f);
    });
}

// ---------------------------------------------------------------- rows

fn kind_style(k: Kind, ext: &str) -> (&'static str, Color) {
    let c = |r, g, b| Color::from_rgb_u8(r, g, b);
    match k {
        Kind::Video => ("\u{E792}", c(255, 140, 160)),
        Kind::Audio => ("\u{E802}", c(190, 150, 255)),
        Kind::Image => ("\u{E2CA}", c(130, 160, 255)),
        Kind::Pdf => ("\u{E702}", c(255, 170, 110)),
        Kind::Archive | Kind::Folder => ("\u{E958}", c(255, 215, 120)),
        Kind::Subtitle => ("\u{E1A8}", c(120, 220, 230)),
        Kind::Office if office::SHEETS_IN.contains(&ext) => ("\u{E476}", c(120, 220, 150)),
        Kind::Office if office::SLIDES_IN.contains(&ext) => ("\u{E656}", c(240, 150, 90)),
        Kind::Document | Kind::Office => ("\u{E23A}", c(130, 230, 170)),
        Kind::Other => ("\u{E230}", c(160, 160, 170)),
    }
}

fn preset_name(p: i32, fit: &str) -> String {
    match p {
        1 => tr!("Menší soubor", "Smaller file").into(),
        2 => trf!("do {fit} MB", "fit {fit} MB"),
        3 => tr!("Kompatibilní", "Compatible").into(),
        4 => tr!("Vlastní", "Custom").into(),
        _ => String::new(),
    }
}

fn needs_addon(it: &Item) -> bool {
    let fmt_office = it.targets.get(it.sel).is_some_and(|f| f.class == Class::Office);
    (it.kind == Kind::Office || fmt_office) && !office::available()
}

fn row_of(it: &Item, addon: &Option<String>) -> FileRow {
    let (icon, tint) = kind_style(it.kind, &it.in_ext);
    let fmt = it.targets.get(it.sel);
    let label = match it.kind {
        Kind::Office if office::SLIDES_IN.contains(&it.in_ext.as_str()) => tr!("Prezentace", "Presentation"),
        Kind::Office if office::SHEETS_IN.contains(&it.in_ext.as_str()) => tr!("Tabulka", "Spreadsheet"),
        Kind::Office if office::DRAW_IN.contains(&it.in_ext.as_str()) => tr!("Výkres", "Drawing"),
        Kind::Office => tr!("Dokument", "Document"),
        k => k.label(),
    };
    let mut meta = format!("{label} · {}", fmt_bytes(it.size));
    if let Some(p) = &it.probe {
        if p.duration > 0.0 {
            meta = format!("{meta} · {}", fmt_dur(p.duration));
        }
        if let Some(st) = p.video().or_else(|| p.audio_streams().next()) {
            meta = format!("{meta} · {}", st.headline());
        }
    }
    let av = matches!(it.kind, Kind::Video | Kind::Audio)
        && fmt.is_some_and(|f| matches!(f.class, Class::Video | Class::Audio));
    let mut target_name = fmt.map(|f| f.name.clone()).unwrap_or_default();
    let pn = preset_name(it.choice.preset, &it.choice.fit_mb);
    if av && !pn.is_empty() {
        target_name = format!("{target_name} · {pn}");
    }
    let (state, progress, status) = match &it.state {
        St::Ready if needs_addon(it) => (4, 0.0, String::new()),
        St::Ready => (0, 0.0, String::new()),
        St::Running(sh) => {
            let f = sh.frac().unwrap_or(0.0);
            let note = sh.note();
            let mut s = if sh.started().is_none() {
                tr!("Čeká ve frontě…", "Waiting in the queue…").to_string()
            } else if note.is_empty() {
                tr!("Převádím…", "Converting…").to_string()
            } else {
                note
            };
            // Time left: only once there is enough of the job behind us to guess honestly.
            if let Some(t0) = sh.started() {
                let el = t0.elapsed().as_secs_f64();
                if f > 0.03 && f < 0.995 && el > 4.0 {
                    let left = el * (1.0 - f as f64) / f as f64;
                    s = trf!(
                        "{s} · zbývá asi {}",
                        "{s} · about {} left",
                        if left < 60.0 { format!("{:.0} s", left.max(1.0)) } else { fmt_dur(left) }
                    );
                }
            }
            (1, f, s)
        }
        St::Done(o, secs) => {
            let change = if o.bytes_in > 0 && o.bytes_out > 0 {
                let pct = (o.bytes_out as f64 / o.bytes_in as f64 - 1.0) * 100.0;
                format!(" ({}{:.0} %)", if pct > 0.0 { "+" } else { "" }, pct)
            } else {
                String::new()
            };
            // Short jobs in seconds with a decimal ("0,4 s"), long ones as minutes:seconds.
            let took = if *secs < 60.0 { format!("{:.1} s", secs).replace('.', tr!(",", ".")) } else { fmt_dur(*secs) };
            (
                2,
                1.0,
                trf!(
                    "Hotovo za {} · {} → {}{change} · {}",
                    "Done in {} · {} → {}{change} · {}",
                    took,
                    fmt_bytes(o.bytes_in),
                    fmt_bytes(o.bytes_out),
                    o.detail
                ),
            )
        }
        St::Failed(e) => (3, 0.0, e.clone()),
        St::Cancelled => (3, 0.0, tr!("Zrušeno", "Cancelled").to_string()),
    };
    FileRow {
        name: it.name.clone().into(),
        meta: meta.into(),
        icon: icon.into(),
        tint,
        target: fmt.map(|f| format!(".{}", f.ext)).unwrap_or_default().into(),
        target_name: target_name.into(),
        state,
        progress,
        status: status.into(),
        has_options: av,
        addon_note: addon.clone().unwrap_or_default().into(),
    }
}

impl State {
    fn ui(&self) -> Option<MainWindow> {
        self.ui.upgrade()
    }

    fn refresh(&self, i: usize) {
        if let Some(it) = self.items.get(i) {
            let row = row_of(it, &self.addon);
            self.list.set_row_data(i, list_item(&row));
            self.model.set_row_data(i, row);
            if i == self.selected {
                self.refresh_detail();
            }
        }
    }

    fn refresh_all(&self) {
        for i in 0..self.items.len() {
            self.refresh(i);
        }
        let running = self.items.iter().any(|i| matches!(i.state, St::Running(_)));
        if let Some(ui) = self.ui() {
            ui.set_running(running);
        }
        self.update_summary();
    }

    /// "3 hotovo · 1 běží · ušetřeno 412 MB" under the toolbar, and the window title with the batch progress.
    fn update_summary(&self) {
        let Some(ui) = self.ui() else { return };
        let (mut done, mut run, mut failed, mut waiting) = (0, 0, 0, 0);
        let (mut b_in, mut b_out) = (0u64, 0u64);
        let (mut frac_sum, mut frac_n) = (0.0f32, 0usize);
        for it in &self.items {
            match &it.state {
                St::Done(o, _) => {
                    done += 1;
                    b_in += o.bytes_in;
                    b_out += o.bytes_out;
                }
                St::Running(sh) => {
                    run += 1;
                    frac_sum += sh.frac().unwrap_or(0.0);
                    frac_n += 1;
                }
                St::Failed(_) => failed += 1,
                St::Cancelled | St::Ready => waiting += 1,
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if run > 0 {
            parts.push(trf!("{} běží", "{} running", run));
        }
        if done > 0 {
            parts.push(trf!("{} hotovo", "{} done", done));
        }
        if failed > 0 {
            parts.push(trf!("{} s chybou", "{} failed", failed));
        }
        if waiting > 0 && (run > 0 || done > 0 || failed > 0) {
            parts.push(trf!("{} čeká", "{} waiting", waiting));
        }
        if done > 0 && b_in > b_out {
            parts.push(trf!("ušetřeno {}", "saved {}", fmt_bytes(b_in - b_out)));
        }
        let note = self.action_note.as_ref().filter(|n| n.2.elapsed() < Duration::from_secs(30));
        if let Some((text, _, _)) = note {
            parts.insert(0, text.clone());
        }
        ui.set_summary(parts.join(" · ").into());
        ui.set_summary_path(
            note.and_then(|n| n.1.as_ref()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default().into(),
        );
        ui.set_has_done(done > 0);
        // Batch progress in the title: visible on the taskbar button while the window is in the background.
        let title = if frac_n > 0 {
            let total = run + done + failed;
            let finished = (done + failed) as f32 + frac_sum;
            format!("{:.0} % · TomasekConvert 3", finished / total.max(1) as f32 * 100.0)
        } else {
            "TomasekConvert 3".to_string()
        };
        ui.set_window_title(title.into());
    }

    fn out_label(&self) -> String {
        match &self.out_dir {
            None => tr!("Vedle originálu", "Next to the original").into(),
            Some(d) => {
                d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| d.display().to_string())
            }
        }
    }

    // ------------------------------------------------------------ files

    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let Some(si) = self.si.clone() else {
            self.pending.extend(paths);
            return;
        };
        let was_empty = self.items.is_empty();
        self.add_paths_inner(paths, si);
        if was_empty && !self.items.is_empty() {
            self.select(0);
            // The tour starts with the first files, once (not over the first-run wizard).
            if let Some(ui) = self.ui() {
                if !self.prefs.tour_done
                    && ui.get_wizard_step() < 0
                    && ui.get_tour_step() < 0
                    && std::env::var("TC_UI3_NOTOUR").is_err()
                {
                    ui.set_tour_step(0);
                }
            }
        }
    }

    fn add_paths_inner(&mut self, paths: Vec<PathBuf>, si: Arc<SysInfo>) {
        // Folders are walked in the background (a big one froze the window) and come back as files.
        let (dirs, files): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| p.is_dir());
        if !dirs.is_empty() {
            self.set_note(tr!("Procházím složku…", "Reading the folder…").into(), None);
            std::thread::spawn(move || {
                let junk = |n: &str| {
                    n.starts_with('.')
                        || n.starts_with("~$")
                        || matches!(n.to_ascii_lowercase().as_str(), "thumbs.db" | "desktop.ini" | "ehthumbs.db")
                };
                let mut found = Vec::new();
                for d in dirs {
                    let mut inside: Vec<PathBuf> = walkdir::WalkDir::new(&d)
                        .into_iter()
                        .flatten()
                        .filter(|e| e.file_type().is_file() && !junk(&e.file_name().to_string_lossy()))
                        .map(|e| e.into_path())
                        .collect();
                    inside.sort();
                    found.extend(inside);
                }
                later(move |s| {
                    let n = found.len();
                    s.add_paths(found);
                    s.set_note(trf!("Ze složky přidáno {} souborů", "Added {} files from the folder", n), None);
                });
            });
        }
        for p in files {
            if self.items.iter().any(|i| i.path == p && matches!(i.state, St::Ready)) {
                continue;
            }
            let ext = full_ext(&p);
            let kind = detect_kind(&ext, &si);
            let targets = targets_for(kind, &ext, &si);
            let sel = self.prefs.learned(&ext, &targets).unwrap_or_else(|| pick_default(kind, &ext, &targets));
            let it = Item {
                name: p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                size: path_size(&p),
                path: p.clone(),
                kind,
                in_ext: ext,
                targets,
                sel,
                choice: Choice::default(),
                probe: None,
                state: St::Ready,
                mode: 0,
                recipe: Recipe::default(),
            };
            let row = row_of(&it, &self.addon);
            self.list.push(list_item(&row));
            self.model.push(row);
            self.items.push(it);
            if matches!(kind, Kind::Video | Kind::Audio) {
                self.probe_queue.push_back(p);
            }
        }
        self.pump_probes();
    }

    // ------------------------------------------------------------ options

    fn base_opts(&self) -> Opts {
        Opts {
            hw: self.settings.hw,
            hw_decode: self.settings.hw_decode,
            avx512: self.settings.avx512,
            strip_meta: self.prefs.strip_meta,
            ..Opts::default()
        }
    }
}

/// What the user picked in the options dialog for one file.
#[derive(Clone)]
struct Choice {
    preset: i32,
    fit_mb: String,
    /// 0 GPU, 1 CPU
    device: i32,
    /// 0 H.265, 1 H.264, 2 AV1
    codec: i32,
    /// Preset 4: the custom panel's values.
    custom: CustomOpts,
}

impl Default for Choice {
    fn default() -> Self {
        Choice { preset: 0, fit_mb: "10".into(), device: 0, codec: 0, custom: CustomOpts::default() }
    }
}

fn codec_id(c: i32) -> &'static str {
    match c {
        1 => "h264",
        2 => "av1",
        _ => "hevc",
    }
}

/// Shareable bitrate (kb/s): 0.048 bits per pixel and frame for H.265, i.e. 1080p30 = 3 Mb/s, 1440p60 ≈ 10.5,
/// 2160p120 ≈ 48 (the owner's reference points: 3 / 9 / 50). H.264 needs about 1.5x, AV1 about 0.8x.
pub fn share_kbps(w: u32, h: u32, fps: f64, codec: &str) -> u32 {
    let fps = if fps > 0.0 { fps } else { 30.0 };
    let base = 0.048 * w as f64 * h as f64 * fps / 1000.0;
    let k = match codec {
        "h264" => 1.5,
        "av1" => 0.8,
        _ => 1.0,
    };
    // Round to 0.5 Mb/s steps (nicer to read), at least 0.5 Mb/s.
    (((base * k) / 500.0).round() * 500.0).max(500.0) as u32
}

/// The options a preset means for this file. Runs in the worker after the probe (resolution and fps set the bitrate).
fn preset_opts(mut o: Opts, c: &Choice, probe: &Option<Probe>) -> Opts {
    let v = probe.as_ref().and_then(|p| p.video());
    if c.preset == 1 || c.preset == 2 || c.preset == 4 {
        // Quick toggles: GPU (with the encoder's quality preset) or CPU, and the codec.
        o.hw = if c.device == 1 { HwMode::Cpu } else { HwMode::Auto };
        o.preset = crate::opts::Preset::Quality;
    }
    match c.preset {
        // Smaller file for sharing: resolution and fps stay, the bitrate follows the formula above.
        1 => {
            o.vcodec = codec_id(c.codec).into();
            o.rc = crate::opts::Rc::Vbr;
            let (w, h, fps) = v.map(|v| (v.width, v.height, v.fps)).unwrap_or((1920, 1080, 30.0));
            o.vkbps = share_kbps(w, h, fps, codec_id(c.codec));
        }
        2 => {
            o.target_mb = fit_mb(&c.fit_mb);
            o.fit_codec = codec_id(c.codec).into();
            let k = &c.custom;
            o.fit_downscale = k.fit_down;
            o.fit_fps = k.fit_fps;
            o.fit_audio = k.fit_audio.clamp(0, 4) as u32;
            o.fit_akbps = k.fit_akbps.max(0) as u32;
            o.trim_start = k.trim_from.trim().to_string();
            o.trim_end = k.trim_to.trim().to_string();
        }
        // Plays everywhere: H.264 + AAC, 8-bit 4:2:0.
        3 => {
            o.vcodec = "h264".into();
            o.acodec = "aac".into();
            o.pix_fmt = "yuv420p".into();
        }
        // Custom: the panel's choices become encoder values. Quality steps move the codec's default CRF (CPU) and
        // the GPU QP by 3 per step (lower = better).
        4 => {
            let k = &c.custom;
            o.trim_start = k.trim_from.trim().to_string();
            o.trim_end = k.trim_to.trim().to_string();
            o.acodec = match k.acodec {
                1 => "aac",
                2 => "opus",
                3 => "mp3",
                4 => "flac",
                _ => "auto",
            }
            .into();
            o.akbps = if k.acodec == 4 { 0 } else { k.akbps.max(0) as u32 };
            // Advanced audio and the rest.
            o.sample_rate = k.sample_rate.max(0) as u32;
            o.channels = k.channels.max(0) as u32;
            o.normalize = k.normalize;
            if let Some(db) = num_f(&k.volume) {
                o.volume_db = db as f32;
            }
            if let Some(n) = num_u(&k.track).filter(|n| *n > 0) {
                o.audio_track = n as i32 - 1;
            }
            o.strip_meta |= k.strip_meta;
            o.keep_subs = !k.drop_subs;
            if k.no_hw_decode {
                o.hw_decode = false;
            }
            o.extra_args = k.extra.trim().to_string();
            if k.vcodec == 4 {
                o.copy_video = true;
            } else {
                let id = match k.vcodec {
                    1 => "h264",
                    2 => "av1",
                    3 => "vp9",
                    _ => "hevc",
                };
                o.vcodec = id.into();
                if k.quality_mode == 1 || k.quality_mode == 2 {
                    o.rc = if k.quality_mode == 2 { crate::opts::Rc::Cbr } else { crate::opts::Rc::Vbr };
                    let (w, h, fps) = v.map(|v| (v.width, v.height, v.fps)).unwrap_or((1920, 1080, 30.0));
                    o.vkbps = custom_mbps(k)
                        .map(|m| (m * 1000.0).round() as u32)
                        .unwrap_or_else(|| share_kbps(w, h, fps, id));
                    o.maxrate = num_u(&k.maxrate).unwrap_or(0);
                    o.bufsize = num_u(&k.bufsize).unwrap_or(0);
                } else if let Some(q) = num_u(&k.exact_q).filter(|q| *q > 0) {
                    // An exact value wins over the steps (the encoder clamps it to its range).
                    o.qp = q;
                    o.crf = q;
                } else {
                    // Steps are resolved by the encoder against its own range and default.
                    o.q_step = k.quality;
                }
                o.width = 0;
                o.height = k.height.max(0) as u32;
                if num_u(&k.width_px).is_some() || num_u(&k.height_px).is_some() {
                    o.width = num_u(&k.width_px).unwrap_or(0);
                    o.height = num_u(&k.height_px).unwrap_or(0);
                }
                o.fps = num_f(&k.fps_exact).map(|f| f as f32).unwrap_or(k.fps.max(0) as f32);
                if k.speed > 0 {
                    let i = (k.speed.clamp(1, 5) - 1) as usize;
                    use crate::opts::Preset as P;
                    o.preset = [P::Quality, P::Quality, P::Balanced, P::Speed, P::Speed][i];
                    o.x_preset = ["veryslow", "slow", "medium", "fast", "veryfast"][i].into();
                    o.svt_preset = [2, 4, 6, 8, 10][i];
                    o.vp9_speed = [0, 1, 2, 4, 5][i];
                }
                o.pix_fmt = ["", "yuv420p", "yuv420p10le", "yuv444p"][k.pix.clamp(0, 3) as usize].into();
                if let Some(g) = num_u(&k.gop) {
                    o.gop = g;
                }
                if let Some(b) = num_u(&k.bframes) {
                    o.bframes = b as i32;
                }
                o.vprofile = k.profile.trim().to_string();
                o.vlevel = k.level.trim().to_string();
                // "To a size": the fit engine with this codec; the resolution / fps chosen above are kept as limits.
                if k.quality_mode == 3 {
                    o.target_mb = fit_mb(&c.fit_mb);
                    o.fit_codec = match k.vcodec {
                        1 => "h264",
                        2 | 3 => "av1",
                        _ => "hevc",
                    }
                    .into();
                    o.fit_downscale = k.fit_down;
                    o.fit_fps = k.fit_fps;
                    o.fit_audio = k.fit_audio.clamp(0, 4) as u32;
                    o.fit_akbps = k.fit_akbps.max(0) as u32;
                }
            }
        }
        _ => {}
    }
    o
}

/// The size field of "Fit into a size": the leading number of "25", "25 MB", "1,5mb"; nothing usable = 10.
fn fit_mb(s: &str) -> f32 {
    let num: String = s.trim().replace(',', ".").chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    num.parse::<f32>().ok().filter(|v| *v >= 0.05).unwrap_or(10.0)
}

/// A whole number from a text field ("" or garbage = None).
fn num_u(s: &str) -> Option<u32> {
    s.trim().parse().ok()
}

/// A decimal number from a text field, with a comma or a dot ("-3", "29,97").
fn num_f(s: &str) -> Option<f64> {
    s.replace(',', ".").trim().parse().ok()
}

/// The custom bitrate in Mb/s, when one is filled in ("2,5" works too).
fn custom_mbps(k: &CustomOpts) -> Option<f64> {
    k.mbps.replace(',', ".").trim().parse::<f64>().ok().filter(|m| *m > 0.0)
}

/// Size estimates shown on the preset tiles for this file.
fn estimates(it: &Item, c: &Choice) -> Vec<String> {
    let Some(p) = it.probe.as_ref().filter(|p| p.duration > 0.0) else { return vec![String::new(); 5] };
    let size = it.size as f64;
    let pct = |bytes: f64| {
        if size > 0.0 {
            format!(" ({:+.0} %)", (bytes / size - 1.0) * 100.0).replace('-', "−")
        } else {
            String::new()
        }
    };
    let mb = |bytes: f64| {
        if bytes >= 1e9 {
            format!("{:.1} GB", bytes / 1e9)
        } else {
            format!("{:.0} MB", (bytes / 1e6).max(1.0))
        }
    };
    let with_steps = compose_opts(Opts::default(), 0, Class::Video, &Choice::default(), &it.recipe, &it.probe);
    let copy = it.targets.get(it.sel).is_some_and(|f| crate::ffmpeg::smart_copy(&with_steps, &it.probe, &f.ext));
    // The length the result will have: trim step, cut out, speed.
    let secs = crate::ffmpeg::total_secs(&with_steps, &it.probe).unwrap_or(p.duration).max(0.1)
        - with_steps.edit.cut_range().map(|(a, b)| b - a).unwrap_or(0.0)
            / (if with_steps.edit.speed > 0.0 { with_steps.edit.speed as f64 } else { 1.0 });
    let same = if copy {
        tr!("≈ stejná velikost, beze ztráty", "≈ same size, lossless").to_string()
    } else {
        tr!("≈ podobná velikost jako originál", "≈ similar size to the original").to_string()
    };
    let (w, h, fps) = p.video().map(|v| (v.width, v.height, v.fps)).unwrap_or((1920, 1080, 30.0));
    let kbps = share_kbps(w, h, fps, codec_id(c.codec));
    let small_bytes = (kbps as f64 + 128.0) * 1000.0 / 8.0 * secs.max(0.1);
    let smaller = format!(
        "≈ {} Mb/s · {}{}",
        (kbps as f64 / 1000.0).to_string().replace('.', tr!(",", ".")),
        mb(small_bytes),
        pct(small_bytes)
    );
    let fit_mb = fit_mb(&c.fit_mb) as f64;
    let fit = format!("≤ {}{}", mb(fit_mb * 1e6), pct(fit_mb * 1e6));
    // Custom: the trimmed length counts; a bitrate gives a size, constant quality depends on the picture.
    let k = &c.custom;
    let from = crate::ffmpeg::parse_time(&k.trim_from).unwrap_or(0.0).clamp(0.0, p.duration);
    let to = crate::ffmpeg::parse_time(&k.trim_to).unwrap_or(p.duration).clamp(from, p.duration);
    let part = (to - from) / p.duration;
    let akbps = if k.akbps > 0 { k.akbps as f64 } else { 128.0 };
    let custom = if k.vcodec == 4 {
        let b = size * part;
        trf!("≈ {}{} · video beze změny", "≈ {}{} · video unchanged", mb(b), pct(b))
    } else if k.quality_mode == 3 {
        fit.clone()
    } else if k.quality_mode != 0 {
        let vk = custom_mbps(k).map(|m| m * 1000.0).unwrap_or(kbps as f64);
        let b = (vk + akbps) * 1000.0 / 8.0 * (to - from);
        trf!(
            "≈ {}{} při {} Mb/s",
            "≈ {}{} at {} Mb/s",
            mb(b),
            pct(b),
            (vk / 1000.0).to_string().replace('.', tr!(",", "."))
        )
    } else if part < 0.999 {
        trf!(
            "velikost podle obsahu · střih {} z {}",
            "size follows the content · {} of {} kept",
            fmt_dur(to - from),
            fmt_dur(p.duration)
        )
    } else {
        tr!("velikost podle obsahu obrazu", "size follows the picture content").to_string()
    };
    vec![same, smaller, fit, tr!("velikost podobná originálu", "size similar to the original").to_string(), custom]
}

impl State {
    // ------------------------------------------------------------ conversion

    fn convert(&mut self, i: usize) {
        let (Some(tools), Some(si)) = (self.tools.clone(), self.si.clone()) else { return };
        let Some(it) = self.items.get(i) else { return };
        if matches!(it.state, St::Running(_)) || needs_addon(it) {
            return;
        }
        let Some(fmt) = it.targets.get(it.sel).cloned() else { return };
        let out_dir =
            self.out_dir.clone().unwrap_or_else(|| it.path.parent().map(Path::to_path_buf).unwrap_or_default());
        let _ = std::fs::create_dir_all(&out_dir);
        let job = ConvertJob {
            input: it.path.clone(),
            in_ext: it.in_ext.clone(),
            kind: it.kind,
            fmt: fmt.clone(),
            opts: self.base_opts(),
            out_dir,
        };
        let mode = if can_copy(it).0 && !it.recipe.touches_picture() { it.mode } else { 0 };
        let (choice, probe, class, recipe) = (it.choice.clone(), it.probe.clone(), fmt.class, it.recipe.clone());
        let weight = match fmt.class {
            Class::Video
                if crate::ffmpeg::pick_gpu(&si, &preset_opts(job.opts.clone(), &choice, &probe), &fmt.ext)
                    .is_some() =>
            {
                3
            }
            Class::Video => (si.threads / 2).max(2),
            Class::AnimImage | Class::Office => 2,
            _ => 1,
        };
        let meta = (it.name.clone(), it.in_ext.clone(), fmt.ext.clone(), it.kind.label().to_string());
        let shared = Shared::new();
        let ctx = JobCtx { shared: shared.clone(), si, tools };
        let slots = self.slots.clone();
        let path = it.path.clone();
        self.items[i].state = St::Running(shared.clone());
        let mut job = job;
        std::thread::spawn(move || {
            // The probe may still be running in the background when Convert is pressed: then probe here.
            let probe = probe.or_else(|| {
                if matches!(job.kind, Kind::Video | Kind::Audio) {
                    probe::run(&ctx.tools, &job.input).ok()
                } else {
                    None
                }
            });
            job.opts = compose_opts(job.opts.clone(), mode, class, &choice, &recipe, &probe);
            let (res, secs) = match slots.acquire(&shared, weight) {
                Some(w) => {
                    shared.mark_started();
                    let t0 = std::time::Instant::now();
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        convert::run_convert(&ctx, &job).and_then(|o| recipe.split_after(&ctx, o, &job.out_dir))
                    }))
                    .unwrap_or_else(|_| Err(tr!("Interní chyba (panic)", "Internal error (panic)").into()));
                    slots.release(w);
                    (r, t0.elapsed().as_secs_f64())
                }
                None => (Err(CANCELLED.into()), 0.0),
            };
            later(move |s| s.finished(&path, res, secs, meta));
        });
        self.refresh(i);
        self.ensure_timer();
    }

    fn finished(&mut self, path: &Path, res: Res<Outcome>, secs: f64, meta: (String, String, String, String)) {
        let Some(i) = self.items.iter().position(|it| it.path == path && matches!(it.state, St::Running(_))) else {
            return;
        };
        self.items[i].state = match res {
            Ok(o) => {
                self.stats.record(HistoryEntry {
                    when: unix_now(),
                    name: meta.0,
                    from: meta.1,
                    to: meta.2,
                    kind: meta.3,
                    engine: o.engine,
                    secs,
                    bytes_in: o.bytes_in,
                    bytes_out: o.bytes_out,
                    output: o.outputs.first().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
                });
                self.batch_done = true;
                St::Done(o, secs)
            }
            Err(e) if e == CANCELLED => St::Cancelled,
            Err(e) => {
                self.stats.record_failure();
                St::Failed(e)
            }
        };
        self.refresh_all();
    }

    /// Progress polling only while something runs (idle stays at ~0 % CPU).
    /// A message from an action (and the file or folder it made) in the summary line.
    fn set_note(&mut self, text: String, path: Option<PathBuf>) {
        self.action_note = Some((text, path, std::time::Instant::now()));
        self.update_summary();
    }

    /// A background action starts: its cancel handle is kept for Stop and quit.
    fn bg_start(&mut self) -> Arc<Shared> {
        let sh = Shared::new();
        self.bg.push(sh.clone());
        if let Some(ui) = self.ui() {
            ui.set_bg_running(true);
        }
        sh
    }

    fn bg_end(&mut self, sh: &Arc<Shared>) {
        self.bg.retain(|x| !Arc::ptr_eq(x, sh));
        if let Some(ui) = self.ui() {
            ui.set_bg_running(!self.bg.is_empty());
        }
    }

    /// Probes at most 4 files at once (a dropped camera folder started hundreds of ffprobes before).
    fn pump_probes(&mut self) {
        while self.probing < 4 {
            let Some(p) = self.probe_queue.pop_front() else { break };
            let Some(tools) = self.tools.clone() else { break };
            self.probing += 1;
            std::thread::spawn(move || {
                let r = probe::run(&tools, &p);
                let first = r.clone();
                later({
                    let p = p.clone();
                    move |s| {
                        // The picture and tracks show at once; exact track sizes follow (below).
                        if let Some(i) = s.items.iter().position(|i| i.path == p) {
                            s.items[i].probe = first.ok();
                            s.refresh(i);
                            if i == s.selected {
                                s.load_tracks();
                                s.load_quality();
                            }
                        }
                    }
                });
                let r = r.map(|mut pr| {
                    probe::measure_streams(&tools, &p, &mut pr);
                    pr
                });
                later(move |s| {
                    s.probing -= 1;
                    if let Some(i) = s.items.iter().position(|i| i.path == p) {
                        s.items[i].probe = r.ok();
                        s.refresh(i);
                        if i == s.selected {
                            s.load_tracks();
                            s.load_quality();
                        }
                    }
                    s.pump_probes();
                });
            });
        }
    }

    fn ensure_timer(&self) {
        if self.timer.running() {
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_running(true);
        }
        self.timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), || {
            with(|s| {
                let running: Vec<usize> = s
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| matches!(i.state, St::Running(_)))
                    .map(|(n, _)| n)
                    .collect();
                for i in &running {
                    s.refresh(*i);
                }
                s.update_summary();
                if running.is_empty() {
                    s.timer.stop();
                    if let Some(ui) = s.ui() {
                        ui.set_running(false);
                        if std::mem::take(&mut s.batch_done) {
                            ask_attention(&ui);
                        }
                    }
                }
            });
        });
    }

    // ------------------------------------------------------------ format picker

    fn picker_for(&self, row: i32) -> (String, Vec<FmtItem>, String) {
        let item = |key: usize, f: &Fmt, group: &str| FmtItem {
            key: key as i32,
            ext: format!(".{}", f.ext).into(),
            name: f.name.clone().into(),
            group: group.into(),
        };
        let group_of = |c: Class| -> &'static str {
            match c {
                Class::Video => "Video",
                Class::Audio => tr!("Zvuk", "Audio"),
                Class::AnimImage => tr!("Animace", "Animation"),
                Class::FrameImage => tr!("Snímek z videa", "Video frame"),
                Class::Image => tr!("Obrázky", "Images"),
                Class::Doc | Class::Text => tr!("Dokumenty", "Documents"),
                Class::Pdf => "PDF",
                Class::Archive => tr!("Archivy", "Archives"),
                Class::Subtitle => tr!("Titulky", "Subtitles"),
                Class::Office => "Office",
            }
        };
        if row >= 0 {
            let it = &self.items[row as usize];
            // Recommended: the default target and the two next preferred ones, then the rest by kind.
            let rec_exts: Vec<String> = {
                let mut v = Vec::new();
                let mut t = it.targets.clone();
                // The target last picked for this input type comes first.
                if let Some(k) = self.prefs.learned(&it.in_ext, &t) {
                    v.push(t[k].ext.clone());
                    t.remove(k);
                }
                for _ in 0..3 {
                    if t.is_empty() {
                        break;
                    }
                    let k = pick_default(it.kind, &it.in_ext, &t);
                    v.push(t[k].ext.clone());
                    t.remove(k);
                }
                v
            };
            let rec = tr!("Doporučené", "Recommended");
            let mut list: Vec<FmtItem> = it
                .targets
                .iter()
                .enumerate()
                .filter(|(_, f)| rec_exts.contains(&f.ext))
                .map(|(k, f)| item(k, f, rec))
                .collect();
            list.extend(
                it.targets
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| !rec_exts.contains(&f.ext))
                    .map(|(k, f)| item(k, f, group_of(f.class))),
            );
            // Keep groups together (stable sort by first appearance of the group).
            let mut order: Vec<String> = Vec::new();
            for x in &list {
                if !order.contains(&x.group.to_string()) {
                    order.push(x.group.to_string());
                }
            }
            list.sort_by_key(|x| order.iter().position(|g| g.as_str() == x.group.as_str()).unwrap_or(0));
            let cur = it.targets.get(it.sel).map(|f| format!(".{}", f.ext)).unwrap_or_default();
            (trf!("Převést {} na…", "Convert {} to…", it.name), list, cur)
        } else {
            // All files: only targets every waiting file can make.
            let waiting: Vec<&Item> =
                self.items.iter().filter(|i| matches!(i.state, St::Ready | St::Failed(_) | St::Cancelled)).collect();
            let mut common: Vec<Fmt> = waiting.first().map(|i| i.targets.clone()).unwrap_or_default();
            common.retain(|f| waiting.iter().all(|i| i.targets.iter().any(|t| t.ext == f.ext)));
            common.dedup_by(|a, b| a.ext == b.ext);
            let list = common.iter().enumerate().map(|(k, f)| item(k, f, group_of(f.class))).collect();
            (trf!("Převést všech {} souborů na…", "Convert all {} files to…", waiting.len()), list, String::new())
        }
    }
}

// ---------------------------------------------------------------- startup

/// The preset tiles; est are the size estimates for the file the dialog is for (empty = none).
fn presets(est: &[String]) -> Vec<Preset> {
    let e = |i: usize| est.get(i).cloned().unwrap_or_default();
    let p = |i: &str, t: &str, h: &str, n: usize| Preset {
        icon: i.into(),
        title: t.into(),
        hint: h.into(),
        estimate: e(n).into(),
    };
    vec![
        p(
            "\u{E6A2}",
            tr!("Stejná kvalita", "Same quality"),
            tr!("Jako originál, beze ztráty kde to jde", "Like the original, lossless where possible"),
            0,
        ),
        p(
            "\u{E09A}",
            tr!("Menší soubor", "Smaller file"),
            tr!("Bitrate podle rozlišení a fps, na sdílení", "Bitrate from resolution and fps, for sharing"),
            1,
        ),
        p(
            "\u{E47C}",
            tr!("Vejít se do velikosti", "Fit into a size"),
            tr!("Nejlepší kvalita do N MB", "Best quality within N MB"),
            2,
        ),
        p(
            "\u{EBA4}",
            tr!("Kompatibilní", "Compatible"),
            tr!("H.264 + AAC, přehraje vše", "H.264 + AAC, plays everywhere"),
            3,
        ),
        p(
            "\u{E434}",
            tr!("Vlastní", "Custom"),
            tr!("Kodek, kvalita, rozlišení, zvuk, střih", "Codec, quality, resolution, audio, trim"),
            4,
        ),
    ]
}

fn footer(si: &SysInfo) -> String {
    let bs: Vec<&str> = si.backends().iter().map(|b| b.short()).collect();
    format!(
        "TomasekConvert {} · {} · GPU: {} · {}: {} · LibreOffice: {}",
        env!("CARGO_PKG_VERSION"),
        si.cpu,
        si.gpu_label(),
        tr!("HW enkodéry", "HW encoders"),
        if bs.is_empty() { "–".to_string() } else { bs.join(", ") },
        if office::available() {
            tr!("připraven", "ready")
        } else {
            tr!("není (stáhne se při prvním Office souboru)", "not installed (offered for the first Office file)")
        }
    )
}

/// Theme, model and state for a window (shared by the real window and headless snapshots).
fn setup(ui: &MainWindow) -> Arc<AtomicUsize> {
    let settings = Settings::load();
    // One language for the Slint texts (L.t) and the engine's messages (tr!). TC_UI3_LANG overrides it for snapshots.
    let en = std::env::var("TC_UI3_LANG").map(|l| l == "en").unwrap_or(settings.lang == "en");
    crate::i18n::set_english(en);
    ui.global::<L>().set_en(en);
    let theme = ui.global::<Theme>();
    theme.set_dark(if std::env::var("TC_UI3_LIGHT").is_ok() { false } else { settings.dark });
    theme.set_accent(Color::from_rgb_u8(settings.accent[0], settings.accent[1], settings.accent[2]));
    ui.set_presets(ModelRc::from(Rc::new(VecModel::from(presets(&[])))));
    ui.set_ready(false);
    ui.set_boot_note(
        tr!("Připravuji nástroje a zjišťuji grafickou kartu…", "Preparing tools and detecting the graphics card…")
            .into(),
    );

    let model = Rc::new(VecModel::<FileRow>::default());
    ui.set_files(ModelRc::from(model.clone()));
    let list = Rc::new(VecModel::<ListItem>::default());
    ui.set_list(ModelRc::from(list.clone()));
    let auto = settings.parallel == 0;
    let cap = Arc::new(AtomicUsize::new(if auto { 4 } else { settings.parallel }));
    let auto_par = Arc::new(AtomicBool::new(auto));
    let out_dir =
        if settings.same_dir || settings.out_dir.is_empty() { None } else { Some(PathBuf::from(&settings.out_dir)) };
    let state = State {
        ui: ui.as_weak(),
        model,
        list,
        selected: 0,
        last_step: None,
        previews: Default::default(),
        items: Vec::new(),
        tools: None,
        si: None,
        out_dir,
        slots: Arc::new(Slots::new(cap.clone(), auto_par.clone())),
        stats: Stats::load(),
        pending: std::env::var("TC_UI3_FILES")
            .map(|s| s.split(';').filter(|x| !x.is_empty()).map(PathBuf::from).collect())
            .unwrap_or_default(),
        timer: slint::Timer::default(),
        picker: Vec::new(),
        addon: None,
        cap: cap.clone(),
        auto_par,
        update_status: String::new(),
        update: Default::default(),
        shown: true,
        auto_apply: false,
        note: String::new(),
        tool: ToolRun::default(),
        tool_timer: slint::Timer::default(),
        prefs: Prefs::load(),
        batch_done: false,
        action_note: None,
        bg: Vec::new(),
        probe_queue: std::collections::VecDeque::new(),
        probing: 0,
        tray: None,
        settings,
    };
    ui.set_out_folder(state.out_label().into());
    ui.set_all_target(SharedString::new());
    // First run (or TC_UI3_WIZARD=1): the wizard opens over the main window.
    if !state.settings.setup_done || std::env::var("TC_UI3_WIZARD").is_ok() {
        ui.set_wizard_step(0);
    }
    ST.with(|s| *s.borrow_mut() = Some(state));
    let palette: Vec<Color> =
        crate::ui_settings::PALETTE.iter().map(|p| Color::from_rgb_u8(p.2[0], p.2[1], p.2[2])).collect();
    ui.set_palette(ModelRc::from(Rc::new(VecModel::from(palette))));
    with(|s| {
        s.refresh_settings();
        s.refresh_tools();
    });
    cap
}

/// Every callback of the window.
fn wire(ui: &MainWindow) {
    ui.on_browse(|| {
        if let Some(paths) =
            rfd::FileDialog::new().set_title(tr!("Vyber soubory k převodu", "Select files to convert")).pick_files()
        {
            with(|s| s.add_paths(paths));
        }
    });
    ui.on_browse_folder(|| {
        if let Some(d) = rfd::FileDialog::new().set_title(tr!("Vyber složku", "Choose a folder")).pick_folder() {
            with(|s| s.add_paths(vec![d]));
        }
    });
    ui.on_choose_folder(|| {
        if let Some(d) =
            rfd::FileDialog::new().set_title(tr!("Kam ukládat výsledky", "Where to save the results")).pick_folder()
        {
            with(|s| {
                s.out_dir = Some(d);
                if let Some(ui) = s.ui() {
                    ui.set_out_folder(s.out_label().into());
                }
            });
        }
    });
    ui.on_toggle_theme(|| {
        with(|s| {
            if let Some(ui) = s.ui() {
                let dark = !ui.global::<Theme>().get_dark();
                s.apply_setting("dark", if dark { "1" } else { "0" });
            }
        });
    });
    ui.on_remove(|i| {
        with(|s| {
            let i = i as usize;
            if i < s.items.len() {
                if let St::Running(sh) = &s.items[i].state {
                    sh.cancel();
                }
                s.items.remove(i);
                s.model.remove(i);
                s.list.remove(i);
                s.fix_selection();
                s.refresh_all();
            }
        });
    });
    ui.on_convert_all(|| {
        with(|s| {
            for i in 0..s.items.len() {
                if matches!(s.items[i].state, St::Ready | St::Failed(_) | St::Cancelled) {
                    s.convert(i);
                }
            }
        });
    });
    ui.on_retry(|i| {
        with(|s| s.convert(i as usize));
    });
    ui.on_convert_one(|i| {
        with(|s| s.convert(i as usize));
    });
    ui.on_cancel(|i| {
        with(|s| {
            if let Some(St::Running(sh)) = s.items.get(i as usize).map(|x| &x.state) {
                sh.cancel();
            }
        });
    });
    ui.on_stop_all(|| {
        with(|s| {
            for it in &s.items {
                if let St::Running(sh) = &it.state {
                    sh.cancel();
                }
            }
            for sh in &s.bg {
                sh.cancel();
            }
        });
    });
    ui.on_stop_bg(|| {
        with(|s| {
            for sh in &s.bg {
                sh.cancel();
            }
        });
    });
    ui.on_tool_cancel(|| {
        with(|s| {
            if let Some(sh) = &s.tool.running {
                sh.cancel();
            }
        });
    });
    ui.on_apply_update(|| {
        with(|s| s.apply_update(false));
    });
    ui.on_tour_later(|| {
        with(|s| {
            s.prefs.tour_done = false;
            s.prefs.save();
            s.set_note(
                tr!("Prohlídka začne, až přidáš první soubor.", "The tour starts when you add the first file.").into(),
                None,
            );
        });
    });
    ui.on_open(|i| {
        with(|s| {
            if let Some(St::Done(o, _)) = s.items.get(i as usize).map(|x| &x.state) {
                if let Some(p) = o.outputs.first() {
                    open_path(p);
                }
            }
        });
    });
    ui.on_reveal_summary(|| {
        with(|s| {
            if let Some(ui) = s.ui() {
                let p = ui.get_summary_path().to_string();
                if !p.is_empty() {
                    reveal(Path::new(&p));
                }
            }
        });
    });
    ui.on_reveal(|i| {
        with(|s| {
            if let Some(St::Done(o, _)) = s.items.get(i as usize).map(|x| &x.state) {
                if let Some(p) = o.outputs.first() {
                    reveal(p);
                }
            }
        });
    });
    ui.on_open_picker(|row| {
        with(|s| {
            if row >= 0
                && !matches!(
                    s.items.get(row as usize).map(|i| &i.state),
                    Some(St::Ready | St::Failed(_) | St::Cancelled)
                )
            {
                return;
            }
            let (title, list, cur) = s.picker_for(row);
            s.picker = list.clone();
            if let Some(ui) = s.ui() {
                ui.set_picker_title(title.into());
                ui.set_picker_items(ModelRc::from(Rc::new(VecModel::from(list))));
                ui.set_picker_current(cur.into());
                ui.set_picker_query(SharedString::new());
                ui.set_picker_row(row);
            }
        });
    });
    ui.on_filter_picker(|q| {
        with(|s| {
            let q = q.to_lowercase();
            let q = q.trim().trim_start_matches('.');
            let list: Vec<FmtItem> = s
                .picker
                .iter()
                .filter(|f| q.is_empty() || f.ext.to_lowercase().contains(q) || f.name.to_lowercase().contains(q))
                .cloned()
                .collect();
            if let Some(ui) = s.ui() {
                ui.set_picker_items(ModelRc::from(Rc::new(VecModel::from(list))));
            }
        });
    });
    ui.on_pick_format(|row, key| {
        with(|s| {
            if row >= 0 {
                if let Some(it) = s.items.get_mut(row as usize) {
                    it.sel = key as usize;
                    it.state = St::Ready;
                    if !can_copy(it).0 {
                        it.mode = 0;
                    }
                    if let Some(f) = it.targets.get(it.sel) {
                        s.prefs.learn(&it.in_ext, &f.ext);
                    }
                }
                s.refresh(row as usize);
                if row as usize == s.selected {
                    s.load_quality();
                }
            } else if let Some(ext) =
                s.picker.iter().find(|f| f.key == key).map(|f| f.ext.trim_start_matches('.').to_string())
            {
                for i in 0..s.items.len() {
                    let it = &mut s.items[i];
                    if matches!(it.state, St::Ready | St::Failed(_) | St::Cancelled) {
                        if let Some(k) = it.targets.iter().position(|t| t.ext == ext) {
                            it.sel = k;
                            it.state = St::Ready;
                            s.prefs.learn(&it.in_ext, &ext);
                        }
                    }
                }
                if let Some(ui) = s.ui() {
                    ui.set_all_target(format!(".{ext}").into());
                }
                s.refresh_all();
            }
            if let Some(ui) = s.ui() {
                ui.set_picker_row(-1);
            }
        });
    });
    ui.on_open_options(|i| {
        with(|s| {
            let Some(it) = s.items.get(i as usize) else { return };
            if let Some(ui) = s.ui() {
                let to = it.targets.get(it.sel).map(|f| f.ext.clone()).unwrap_or_default();
                ui.set_drawer_title(format!("{} → .{to}", it.name).into());
                let c = &it.choice;
                ui.set_preset(c.preset);
                ui.set_fit_mb(c.fit_mb.clone().into());
                ui.set_opt_device(c.device);
                ui.set_opt_codec(c.codec);
                ui.set_opt_custom(c.custom.clone());
                ui.set_opt_video(it.targets.get(it.sel).is_some_and(|f| f.class == Class::Video));
                ui.set_presets(ModelRc::from(Rc::new(VecModel::from(presets(&estimates(it, c))))));
                ui.set_drawer_row(i);
            }
        });
    });
    // Estimates follow every change in the dialog (preset, size, device, codec).
    ui.on_options_changed(|row, preset, fit, device, codec| {
        with(|s| {
            let Some(it) = s.items.get(row as usize) else { return };
            let c = Choice {
                preset,
                fit_mb: fit.to_string(),
                device,
                codec,
                custom: s.ui().map(|u| u.get_opt_custom()).unwrap_or_default(),
            };
            if let Some(ui) = s.ui() {
                ui.set_presets(ModelRc::from(Rc::new(VecModel::from(presets(&estimates(it, &c))))));
            }
        });
    });
    ui.on_apply_options(|row, preset, fit, device, codec, all| {
        with(|s| {
            let c = Choice {
                preset,
                fit_mb: fit.to_string(),
                device,
                codec,
                custom: s.ui().map(|u| u.get_opt_custom()).unwrap_or_default(),
            };
            for i in 0..s.items.len() {
                let hit = if all { s.items[i].kind == Kind::Video } else { i == row as usize };
                if hit && !matches!(s.items[i].state, St::Running(_)) {
                    s.items[i].choice = c.clone();
                    s.items[i].mode = 0;
                    s.items[i].state = St::Ready;
                }
            }
            s.refresh_all();
        });
    });
    ui.on_install_addon(|_| start_addon_install());
    ui.on_setting(|key, value| {
        with(|s| s.apply_setting(key.as_str(), value.as_str()));
    });
    wire_tools(ui);
    wire_workspace(ui);
    wire_steps(ui);
    ui.on_wizard_done(|| {
        with(|s| {
            s.settings.setup_done = true;
            s.settings.save();
        });
    });
    ui.on_clear_done(|| {
        with(|s| {
            let mut i = 0;
            while i < s.items.len() {
                if matches!(s.items[i].state, St::Done(..)) {
                    s.items.remove(i);
                    s.model.remove(i);
                    s.list.remove(i);
                } else {
                    i += 1;
                }
            }
            s.fix_selection();
            s.refresh_all();
        });
    });
}

/// `files` from the command line (Open with, context menu), `hidden` = start in the notification area (autostart).
pub fn run(files: Vec<PathBuf>, hidden: bool) -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new().backend_name("winit".into()).select()?;
    let ui = MainWindow::new()?;
    let cap = setup(&ui);
    wire(&ui);
    with(|s| {
        s.pending.extend(files);
        if s.settings.tray {
            s.tray = make_tray();
        }
    });
    // Files from a second start ("Convert in TomasekConvert" while the window is open or in the tray).
    crate::instance::spawn_inbox_watcher(|files, show| {
        later(move |s| {
            if show {
                s.show_window();
            }
            if !files.is_empty() {
                if let Some(ui) = s.ui() {
                    ui.set_page(0);
                }
                s.add_paths(files);
            }
        });
    });
    // The close button hides the window into the tray (conversions go on); without a tray it quits.
    ui.window().on_close_requested(|| {
        let to_tray = with(|s| {
            s.shown = false;
            s.tray.is_some()
        })
        .unwrap_or(false);
        if !to_tray {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });

    // Tools and hardware detection in the background (the window is usable at once).
    std::thread::spawn(move || {
        let tools = Tools::prepare(|m| {
            let m = m.to_string();
            later(move |s| {
                if let Some(ui) = s.ui() {
                    ui.set_boot_note(m.into());
                }
            });
        });
        let si = hw::detect(&tools);
        later(move |s| {
            if s.settings.parallel == 0 {
                cap.store(si.threads.clamp(2, 12), std::sync::atomic::Ordering::Relaxed);
            }
            let f = footer(&si);
            s.tools = Some(Arc::new(tools));
            s.si = Some(Arc::new(si));
            if let Some(ui) = s.ui() {
                ui.set_footer(f.into());
                ui.set_ready(true);
            }
            s.refresh_settings();
            if s.settings.check_updates && std::env::var("TC_UI3_NOUPDATE").is_err() {
                s.check_update(false);
            }
            let pending = std::mem::take(&mut s.pending);
            s.add_paths(pending);
            // Test hooks (no mouse needed for automated checks): a preset for all videos, convert everything.
            if let Some(p) = std::env::var("TC_UI3_PRESET").ok().and_then(|v| v.parse::<i32>().ok()) {
                for it in s.items.iter_mut().filter(|i| i.kind == Kind::Video) {
                    it.choice.preset = p;
                }
                s.refresh_all();
            }
            if std::env::var("TC_UI3_AUTOCONVERT").is_ok() {
                for i in 0..s.items.len() {
                    s.convert(i);
                }
            }
        });
    });

    // Files dropped from Explorer: raw winit events (Slint has no API for that yet; verified in the spike).
    {
        let ui_w = ui.as_weak();
        ui.window().on_winit_window_event(move |_w, ev| {
            let Some(ui) = ui_w.upgrade() else { return EventResult::Propagate };
            match ev {
                WindowEvent::HoveredFile(_) => ui.set_drag_hover(true),
                WindowEvent::HoveredFileCancelled => ui.set_drag_hover(false),
                WindowEvent::DroppedFile(p) => {
                    ui.set_drag_hover(false);
                    let p = p.clone();
                    // On the Tools page a drop feeds the tool, everywhere else the conversion list.
                    if ui.get_page() == 1 {
                        with(|s| s.tool_add(vec![p]));
                    } else {
                        with(|s| s.add_paths(vec![p]));
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }
    if let Ok(pos) = std::env::var("TC_UI3_POS") {
        let v: Vec<i32> = pos.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        if v.len() == 2 {
            ui.window().set_position(slint::PhysicalPosition::new(v[0], v[1]));
        }
    }
    // The event loop keeps running while the window is hidden in the tray; Quit (tray) or close without a tray ends it.
    let start_hidden = hidden && with(|s| s.tray.is_some()).unwrap_or(false);
    with(|s| s.shown = !start_hidden);
    if !start_hidden {
        ui.show()?;
    }
    // Updates: at start (once the tools are ready, below) and every 6 hours - the app can sit in the tray for weeks.
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs(6 * 3600));
        later(|s| {
            if s.settings.check_updates {
                s.check_update(false);
            }
        });
    });
    let r = slint::run_event_loop_until_quit();
    let _ = ui.hide();
    // Stop running conversions, background actions and the Tools page job when the app quits.
    with(|s| {
        for it in &s.items {
            if let St::Running(sh) = &it.state {
                sh.cancel();
            }
        }
        for sh in &s.bg {
            sh.cancel();
        }
        if let Some(sh) = &s.tool.running {
            sh.cancel();
        }
    });
    r
}

/// Renders the window into a PNG without opening any window (software renderer, no console, no focus change):
/// `TomasekConvert --ui3-snapshot out.png [list|options|picker|empty]` with TC_UI3_FILES / TC_UI3_LIGHT.
pub fn snapshot(out: &Path, what: &str) -> Result<(), String> {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    // Time is mocked: pictures are taken after every animation has settled, and "anim-*" renders a strip of
    // frames at chosen moments, so motion can be checked without a window.
    static NOW_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    struct Headless(Rc<MinimalSoftwareWindow>);
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
        fn duration_since_start(&self) -> Duration {
            Duration::from_millis(NOW_MS.load(std::sync::atomic::Ordering::Relaxed))
        }
    }
    // TC_UI3_SIZE=1920x1080 renders a bigger window (default 1280x820).
    let (w, h) = std::env::var("TC_UI3_SIZE")
        .ok()
        .and_then(|v| v.split_once('x').and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?))))
        .unwrap_or((1280u32, 820u32));
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(slint::PhysicalSize::new(w, h));
    slint::platform::set_platform(Box::new(Headless(window.clone()))).map_err(|e| e.to_string())?;
    let ui = MainWindow::new().map_err(|e| e.to_string())?;
    let _ = setup(&ui);
    wire(&ui);
    // Synchronous boot and probing: there is no event loop to send background results to.
    let tools = Tools::prepare(|_| {});
    let si = hw::detect(&tools);
    with(|s| {
        if let Some(ui) = s.ui() {
            ui.set_footer(footer(&si).into());
            ui.set_ready(true);
        }
        s.tools = Some(Arc::new(tools));
        s.si = Some(Arc::new(si));
        let pending = std::mem::take(&mut s.pending);
        s.add_paths(pending);
        let tools = s.tools.clone().unwrap();
        for it in s.items.iter_mut().filter(|i| matches!(i.kind, Kind::Video | Kind::Audio)) {
            it.probe = probe::run(&tools, &it.path).ok().map(|mut p| {
                probe::measure_streams(&tools, &it.path, &mut p);
                p
            });
        }
        s.refresh_all();
        s.refresh_settings();
        if !s.items.is_empty() {
            let it = &s.items[s.selected];
            if let Some(png) =
                make_preview(&tools, &it.path, it.kind, it.probe.as_ref().map(|p| p.duration).unwrap_or(0.0))
            {
                let img = slint::Image::load_from_path(&png).ok();
                s.previews.insert(it.path.clone(), img);
            }
            s.load_quality();
            s.refresh_detail();
        }
    });
    let first_video = with(|s| s.items.iter().position(|i| i.kind == Kind::Video)).flatten().unwrap_or(0) as i32;
    ui.set_wizard_step(-1); // only the "wizardN" pictures show it
    ui.set_tour_step(-1); // only the "tourN" pictures show it
    match what {
        "options" => ui.invoke_open_options(first_video),
        "options1" => {
            ui.invoke_open_options(first_video);
            ui.set_preset(1);
        }
        "picker" => ui.invoke_open_picker(first_video),
        "options-custom" => {
            ui.invoke_open_options(first_video);
            ui.set_preset(4);
            ui.set_opt_custom(CustomOpts {
                vcodec: 0,
                quality: 1,
                height: 1080,
                fps: 60,
                trim_from: "0:02".into(),
                ..Default::default()
            });
        }
        "drop" => ui.set_drag_hover(true),
        // Fit into a size in the inspector: the tile's own choices, and the custom "To a size" mode.
        "fit" => ui.set_preset(2),
        "fit-palette" => {
            ui.set_preset(2);
            with(|s| s.quality_changed());
            ui.invoke_add_step();
        }
        "fit-custom" => {
            ui.set_preset(4);
            ui.set_opt_custom(CustomOpts { quality_mode: 3, fit_down: true, ..Default::default() });
        }
        // The recipe line with a few steps and the volume editor open; the step palette.
        "steps" => {
            with(|s| {
                s.add_step("volume");
                s.add_step("trim");
                if let Some(it) = s.items.get_mut(s.selected) {
                    it.recipe.view.trim_from = "0:02".into();
                    it.recipe.view.trim_to = "0:10".into();
                }
                s.add_step("rotate");
                s.add_step("volume");
                s.load_steps();
                s.refresh_detail();
            });
        }
        "palette" => ui.invoke_add_step(),
        w if w.starts_with("tour") => ui.set_tour_step(w[4..].parse().unwrap_or(0)),
        "command" => {
            with(|s| {
                s.add_step("volume");
                s.add_step("rotate");
            });
            ui.set_show_command(true);
        }
        "tracks" => {
            with(|s| s.add_step("tracks"));
        }
        // "step-<key>": that step on the selected file with its editor open; "wheel-<n>": family n of the wheel.
        m if m.starts_with("step-") => {
            for k in m[5..].split('+') {
                with(|s| s.add_step(k));
            }
        }
        m if m.starts_with("wheel-") => {
            ui.set_wheel_x(w as f32 / 2.0);
            ui.set_wheel_y(h as f32 / 2.0 + 40.0);
            ui.set_wheel_open(true);
            ui.invoke_wheel_family(what[6..].parse().unwrap_or(0));
            ui.set_wheel_level(1);
        }
        "wheel" | "wheel2" => {
            ui.set_wheel_x(w as f32 / 2.0);
            ui.set_wheel_y(h as f32 / 2.0 + 40.0);
            ui.set_wheel_level(0);
            ui.set_wheel_open(true);
            if what == "wheel2" {
                ui.invoke_wheel_family(3);
                ui.set_wheel_level(1);
            }
        }
        w if w.starts_with("wizard") => ui.set_wizard_step(w[6..].parse().unwrap_or(0)),
        // Converts every file for real (synchronously, into a temp folder) to show finished cards and the summary.
        "done" => {
            with(|s| {
                let (Some(tools), Some(si)) = (s.tools.clone(), s.si.clone()) else { return };
                let out = std::env::temp_dir().join("tc-ui3-snapshot");
                let _ = std::fs::create_dir_all(&out);
                for i in 0..s.items.len() {
                    let it = &s.items[i];
                    let Some(fmt) = it.targets.get(it.sel).cloned() else { continue };
                    let job = ConvertJob {
                        input: it.path.clone(),
                        in_ext: it.in_ext.clone(),
                        kind: it.kind,
                        fmt,
                        opts: s.base_opts(),
                        out_dir: out.clone(),
                    };
                    let ctx = JobCtx { shared: Shared::new(), si: si.clone(), tools: tools.clone() };
                    let t0 = std::time::Instant::now();
                    s.items[i].state = match convert::run_convert(&ctx, &job) {
                        Ok(o) => St::Done(o, t0.elapsed().as_secs_f64()),
                        Err(e) => St::Failed(e),
                    };
                }
                s.refresh_all();
            });
        }
        "settings" => ui.set_page(2),
        m if m.starts_with("tools") => {
            if let Ok(n) = m[5..].parse::<i32>() {
                ui.invoke_tool_pick(n);
            }
            with(|s| {
                let files: Vec<PathBuf> = s.items.iter().map(|i| i.path.clone()).collect();
                s.tool_add(files);
            });
            ui.set_page(1);
        }
        _ => {}
    }
    ui.show().map_err(|e| e.to_string())?;
    // TC_UI3_POINTER=x,y puts the pointer there (hover states in pictures).
    if let Some((x, y)) = std::env::var("TC_UI3_POINTER").ok().and_then(|v| {
        v.split_once(',').and_then(|(a, b)| Some((a.trim().parse::<f32>().ok()?, b.trim().parse::<f32>().ok()?)))
    }) {
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, y) });
    }
    // One frame at the mocked time `ms`.
    let frame = |ms: u64| -> ::image::RgbImage {
        NOW_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        let mut buf = vec![slint::Rgb8Pixel::default(); (w * h) as usize];
        window.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });
        ::image::RgbImage::from_raw(w, h, buf.iter().flat_map(|p| [p.r, p.g, p.b]).collect()).unwrap()
    };
    let _ = frame(0);
    if let Some(kind) = what.strip_prefix("anim-") {
        // A contact sheet: the first frames after something starts moving, every 50 ms, a third of the size.
        let mut shots = Vec::new();
        let mut t = 0;
        let take = |shots: &mut Vec<::image::RgbImage>, from: u64| {
            for k in 0..12u64 {
                shots.push(frame(from + k * 50));
            }
        };
        match kind {
            "wizard" => {
                ui.set_wizard_step(0); // entrance
                take(&mut shots, t);
                t += 1500;
                let _ = frame(t);
                ui.set_wizard_step(1); // next step
                take(&mut shots, t);
            }
            "options" => {
                ui.invoke_open_options(first_video);
                take(&mut shots, t);
                t += 1500;
                let _ = frame(t);
                ui.set_preset(2);
                take(&mut shots, t);
            }
            "hover" => {
                // The pointer moves onto "Convert all", presses it, lets go: the button at full size, cropped.
                use slint::platform::{PointerEventButton, WindowEvent};
                let at = slint::LogicalPosition::new(107.0, 134.0);
                let win = ui.window();
                win.dispatch_event(WindowEvent::PointerMoved { position: at });
                take(&mut shots, t);
                t += 1500;
                let _ = frame(t);
                win.dispatch_event(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
                take(&mut shots, t);
                t += 1500;
                let _ = frame(t);
                win.dispatch_event(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
                win.dispatch_event(WindowEvent::PointerExited);
                take(&mut shots, t);
                let cols = 6u32;
                let (cw, ch) = (260u32, 90u32);
                let rows = (shots.len() as u32).div_ceil(cols);
                let mut sheet = ::image::RgbImage::new(cols * cw, rows * ch);
                for (i, s) in shots.iter().enumerate() {
                    let c = ::image::imageops::crop_imm(s, 0, 90, cw, ch).to_image();
                    ::image::imageops::replace(
                        &mut sheet,
                        &c,
                        ((i as u32 % cols) * cw) as i64,
                        ((i as u32 / cols) * ch) as i64,
                    );
                }
                return sheet.save(out).map_err(|e| e.to_string());
            }
            _ => take(&mut shots, t),
        }
        let (sw, sh) = (w / 3, h / 3);
        let cols = 6u32;
        let rows = (shots.len() as u32).div_ceil(cols);
        let mut sheet = ::image::RgbImage::new(cols * sw, rows * sh);
        for (i, s) in shots.iter().enumerate() {
            let small = ::image::imageops::resize(s, sw, sh, ::image::imageops::FilterType::Triangle);
            ::image::imageops::replace(
                &mut sheet,
                &small,
                ((i as u32 % cols) * sw) as i64,
                ((i as u32 / cols) * sh) as i64,
            );
        }
        return sheet.save(out).map_err(|e| e.to_string());
    }
    // Still pictures: after every entrance animation has finished (the first step fires the entrance timers,
    // the second lets their animations end).
    let _ = frame(2500);
    frame(5000).save(out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shareable_bitrate_follows_pixels_and_fps() {
        // The owner's reference points (H.265): 1080p30 = 3, 1440p60 ~ 9, 2160p120 ~ 50 Mb/s.
        assert_eq!(share_kbps(1920, 1080, 30.0, "hevc"), 3000);
        assert_eq!(share_kbps(2560, 1440, 60.0, "hevc"), 10500);
        assert_eq!(share_kbps(3840, 2160, 120.0, "hevc"), 48000);
        // H.264 needs more, AV1 less; never below 0.5 Mb/s.
        assert_eq!(share_kbps(1920, 1080, 30.0, "h264"), 4500);
        assert_eq!(share_kbps(1920, 1080, 30.0, "av1"), 2500);
        assert_eq!(share_kbps(320, 240, 15.0, "hevc"), 500);
    }

    #[test]
    fn quick_toggles_reach_the_encoder_options() {
        let base = Opts::default();
        // Default: GPU with the encoder's quality preset, H.265.
        let o = preset_opts(base.clone(), &Choice { preset: 1, ..Choice::default() }, &None);
        assert_eq!(
            (o.hw, o.vcodec.as_str(), o.preset, o.vkbps),
            (HwMode::Auto, "hevc", crate::opts::Preset::Quality, 3000)
        );
        // CPU + H.264.
        let o = preset_opts(base.clone(), &Choice { preset: 1, device: 1, codec: 1, ..Choice::default() }, &None);
        assert_eq!((o.hw, o.vcodec.as_str(), o.vkbps), (HwMode::Cpu, "h264", 4500));
        // Fit into a size takes the codec and the size.
        let o =
            preset_opts(base.clone(), &Choice { preset: 2, fit_mb: "25".into(), codec: 2, ..Choice::default() }, &None);
        assert_eq!((o.target_mb, o.fit_codec.as_str(), o.fit_downscale, o.fit_audio), (25.0, "av1", false, 0));
        // ... with what it may give up, and only a part.
        let k =
            CustomOpts { fit_down: true, fit_fps: true, fit_audio: 1, trim_from: "0:10".into(), ..Default::default() };
        let o = preset_opts(
            base.clone(),
            &Choice { preset: 2, fit_mb: "8".into(), custom: k.clone(), ..Choice::default() },
            &None,
        );
        assert_eq!(
            (o.target_mb, o.fit_downscale, o.fit_fps, o.fit_audio, o.trim_start.as_str()),
            (8.0, true, true, 1, "0:10")
        );
        // Custom settings "To a size": the custom codec and limits, the fit size.
        let k = CustomOpts { quality_mode: 3, vcodec: 1, height: 720, fit_audio: 2, ..Default::default() };
        let o = preset_opts(
            base.clone(),
            &Choice { preset: 4, fit_mb: "50".into(), custom: k, ..Choice::default() },
            &None,
        );
        assert_eq!((o.target_mb, o.fit_codec.as_str(), o.height, o.fit_audio), (50.0, "h264", 720, 2));
        // Same quality leaves everything automatic (lossless container change where possible).
        let o = preset_opts(base, &Choice::default(), &None);
        assert_eq!(o.vcodec, "auto");
    }

    #[test]
    fn custom_settings_reach_the_encoder_options() {
        let base = Opts::default();
        let c = |k: CustomOpts| Choice { preset: 4, device: 1, custom: k, ..Choice::default() };
        // Codec, quality step (H.264 default CRF 20, two steps better = 14), size, rate, audio, trim.
        let k = CustomOpts {
            vcodec: 1,
            quality: 2,
            height: 720,
            fps: 30,
            acodec: 2,
            akbps: 128,
            trim_from: " 0:05".into(),
            trim_to: "1:00".into(),
            ..Default::default()
        };
        let o = preset_opts(base.clone(), &c(k), &None);
        assert_eq!(
            (
                o.hw,
                o.vcodec.as_str(),
                o.q_step,
                o.crf,
                o.qp,
                o.height,
                o.fps,
                o.acodec.as_str(),
                o.akbps,
                o.trim_start.as_str(),
                o.trim_end.as_str()
            ),
            (HwMode::Cpu, "h264", 2, 0, 0, 720, 30.0, "opus", 128, "0:05", "1:00")
        );
        // Advanced: exact QP wins, CBR with max/buffer, speed, colours, exact size and fps, GOP, profile, audio extras.
        let k = CustomOpts {
            vcodec: 0,
            exact_q: "18".into(),
            speed: 1,
            pix: 2,
            width_px: "1000".into(),
            fps_exact: "29,97".into(),
            gop: "120".into(),
            bframes: "0".into(),
            profile: "main10".into(),
            level: "5.1".into(),
            drop_subs: true,
            no_hw_decode: true,
            extra: " -tune film ".into(),
            sample_rate: 48000,
            channels: 2,
            normalize: true,
            volume: "-3,5".into(),
            track: "2".into(),
            strip_meta: true,
            ..Default::default()
        };
        let o = preset_opts(base.clone(), &c(k), &None);
        assert_eq!(
            (o.qp, o.crf, o.q_step, o.x_preset.as_str(), o.svt_preset, o.pix_fmt.as_str(), o.width, o.height),
            (18, 18, 0, "veryslow", 2, "yuv420p10le", 1000, 0)
        );
        assert_eq!(
            (
                o.fps,
                o.gop,
                o.bframes,
                o.vprofile.as_str(),
                o.vlevel.as_str(),
                o.keep_subs,
                o.hw_decode,
                o.extra_args.as_str()
            ),
            (29.97, 120, 0, "main10", "5.1", false, false, "-tune film")
        );
        assert_eq!(
            (o.sample_rate, o.channels, o.normalize, o.volume_db, o.audio_track, o.strip_meta),
            (48000, 2, true, -3.5, 1, true)
        );
        let o = preset_opts(
            base.clone(),
            &c(CustomOpts {
                quality_mode: 2,
                mbps: "6".into(),
                maxrate: "6000".into(),
                bufsize: "12000".into(),
                ..Default::default()
            }),
            &None,
        );
        assert_eq!((o.rc, o.vkbps, o.maxrate, o.bufsize), (crate::opts::Rc::Cbr, 6000, 6000, 12000));
        // Bitrate mode with a decimal comma.
        let o = preset_opts(
            base.clone(),
            &c(CustomOpts { vcodec: 2, quality_mode: 1, mbps: "2,5".into(), ..Default::default() }),
            &None,
        );
        assert_eq!((o.vcodec.as_str(), o.rc, o.vkbps), ("av1", crate::opts::Rc::Vbr, 2500));
        // Empty bitrate falls back to the shareable formula; "copy" keeps the video stream.
        let o = preset_opts(base.clone(), &c(CustomOpts { quality_mode: 1, ..Default::default() }), &None);
        assert_eq!(o.vkbps, 3000);
        let o = preset_opts(base, &c(CustomOpts { vcodec: 4, ..Default::default() }), &None);
        assert!(o.copy_video);
    }

    #[test]
    fn track_sizes_from_tags_bitrate_or_the_rest() {
        // MKV statistics are exact; a bitrate times the length is an estimate; the one unknown track gets the rest.
        let p = crate::probe::parse(
            r#"{"streams":[
            {"index":0,"codec_type":"video","codec_name":"hevc","width":2560,"height":1440},
            {"index":1,"codec_type":"audio","codec_name":"aac","bit_rate":"128000"},
            {"index":2,"codec_type":"audio","codec_name":"opus","tags":{"NUMBER_OF_BYTES-eng":"500000"}}],
            "format":{"duration":"10","size":"5000000"}}"#,
        )
        .unwrap();
        let s = p.stream_sizes();
        assert_eq!((s[1], s[2]), (Some((160_000, true)), Some((500_000, false))));
        assert_eq!(s[0], Some((((5_000_000 - 660_000) as f64 * 0.99) as u64, true)));
        assert!(crate::probe::size_label(s[2]).ends_with("KB") && crate::probe::size_label(s[0]).starts_with("≈ "));
    }

    #[test]
    fn fit_size_field_reads_what_people_type() {
        assert_eq!(
            (fit_mb("25"), fit_mb(" 25 MB"), fit_mb("1,5mb"), fit_mb("0"), fit_mb("abc"), fit_mb("")),
            (25.0, 25.0, 1.5, 10.0, 10.0, 10.0)
        );
    }

    #[test]
    fn recipe_steps_reach_the_encoder_options() {
        let mut r = Recipe::default();
        r.steps = vec!["volume".into(), "trim".into(), "rotate".into(), "mute".into(), "meta".into()];
        r.view.volume_db = 4.5;
        r.view.trim_from = "0:05".into();
        r.view.rotate = 270;
        r.view.rotate_tag = true;
        r.view.title = "Dovolená".into();
        let o = compose_opts(Opts::default(), 1, Class::Video, &Choice::default(), &r, &None);
        assert!(o.copy_video, "copy stays: rotation by flag, sound and metadata only");
        assert_eq!(
            (o.volume_db, o.trim_start.as_str(), o.edit.rotate, o.edit.rotate_tag, o.edit.mute, o.edit.title.as_str()),
            (4.5, "0:05", 270, true, true, "Dovolená")
        );
        // A picture step turns copy into a conversion; values of steps that are off do not leak in.
        r.steps = vec!["speed".into()];
        r.view.speed = 2.0;
        let o = compose_opts(Opts::default(), 1, Class::Video, &Choice::default(), &r, &None);
        assert!(!o.copy_video);
        assert_eq!((o.edit.speed, o.volume_db, o.edit.rotate), (2.0, 0.0, 0));
        // Copied audio with a sound step is encoded instead.
        r.steps = vec!["volume".into()];
        let o = compose_opts(Opts::default(), 1, Class::Audio, &Choice::default(), &r, &None);
        assert_eq!(o.acodec, "auto");
        // The newer steps: cut, burn, stabilise force a conversion; tags stay lossless.
        r.steps = vec!["cut".into(), "burn".into(), "stabilize".into(), "silence".into(), "tags".into()];
        r.view.cut_from = "0:10".into();
        r.view.cut_to = "0:20".into();
        r.view.burn_si = 1;
        r.view.artist = " Tomasek ".into();
        let o = compose_opts(Opts::default(), 1, Class::Video, &Choice::default(), &r, &None);
        assert!(!o.copy_video);
        assert_eq!(
            (o.edit.cut_range(), o.edit.burn_si, o.edit.stabilize, o.edit.remove_silence, o.edit.artist.as_str()),
            (Some((10.0, 20.0)), 1, true, true, "Tomasek")
        );
        // Picture steps reach ImageMagick; a ratio without a probe is cut around the centre there.
        let mut r = Recipe::default();
        r.steps = vec!["crop".into(), "size".into(), "kb".into(), "rotate".into()];
        r.view.crop_mode = 3;
        r.view.img_w = "800".into();
        r.view.img_h = "600".into();
        r.view.img_fit = 1;
        r.view.target_kb = "200".into();
        let o = compose_opts(Opts::default(), 0, Class::Image, &Choice::default(), &r, &None);
        let (_, post) = crate::image::magick_args(&o, "png", "jpeg", "jpg");
        let line = post.join(" ");
        assert!(
            line.contains("-rotate 90")
                && line.contains("-crop 1:1")
                && line.contains("-resize 800x600^")
                && line.contains("jpeg:extent=200kb"),
            "{line}"
        );
    }

    #[test]
    fn saved_recipes_come_back_the_same() {
        let mut v = Recipe::default().view;
        v.volume_db = -4.5;
        v.text = "Ahoj „světe“".into();
        v.rotate = 270;
        v.split_mode = 1;
        let back = view_from_json(&view_to_json(&v));
        assert!(back == v, "round trip");
        // Unknown or missing fields keep the defaults (recipes saved by an older version).
        let partial = view_from_json(&serde_json::json!({ "speed": 2.0, "unknown": 1 }));
        assert_eq!((partial.speed, partial.contrast, partial.rotate), (2.0, 100, 90));
    }

    #[test]
    fn crop_ratios_cut_around_the_centre() {
        let p = crate::probe::parse(r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}],"format":{"duration":"10"}}"#).ok();
        let v = |m: i32| EditView { crop_mode: m, ..Default::default() };
        assert_eq!(crop_value(&v(0), &p), "auto");
        assert_eq!(crop_value(&v(3), &p), "1080:1080:420:0");
        assert_eq!(crop_value(&v(4), &p), "606:1080:656:0");
        assert_eq!(crop_value(&v(2), &p), "1440:1080:240:0");
        assert_eq!(crop_value(&v(1), &p), "1920:1080:0:0");
    }

    #[test]
    fn quality_steps_mean_the_same_on_every_encoder() {
        use crate::ffmpeg::q_shift;
        // x264 (CRF 0-51, default 20): two steps better = 12; AMF AV1 (QP 40-255, default 120): 90 - not 40.
        assert_eq!(q_shift(20, 0, 51, 2, false), 12);
        assert_eq!(q_shift(120, 40, 255, 2, false), 90);
        assert_eq!(q_shift(120, 40, 255, -2, false), 150);
        // VideoToolbox: a larger q:v is better; clamped to the range; step 0 = the default.
        assert_eq!(q_shift(65, 1, 100, 1, true), 72);
        assert_eq!(q_shift(21, 10, 51, 9, false), 10);
        assert_eq!(q_shift(23, 10, 51, 0, false), 23);
    }

    /// The custom panel end to end: a real file comes out trimmed, scaled, at the frame rate and with the audio asked for.
    #[test]
    fn custom_settings_make_the_promised_video() {
        let ctx = crate::fidelity::ctx();
        let d = std::env::temp_dir().join("tc-ui3-custom");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("out")).unwrap();
        let src = d.join("src.mp4");
        let ok = std::process::Command::new(crate::tools::test_bin("ffmpeg"))
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1280x720:r=60:d=5",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=5",
            ])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg could not make the test clip");
        let k = CustomOpts {
            vcodec: 1,
            height: 480,
            fps: 24,
            acodec: 2,
            akbps: 96,
            trim_from: "1".into(),
            trim_to: "3".into(),
            ..Default::default()
        };
        let opts = preset_opts(
            Opts { hw: HwMode::Cpu, ..Opts::default() },
            &Choice { preset: 4, device: 1, custom: k, ..Choice::default() },
            &None,
        );
        let fmt = targets_for(Kind::Video, "mp4", &ctx.si).into_iter().find(|f| f.ext == "mp4").unwrap();
        let job = ConvertJob { input: src, in_ext: "mp4".into(), kind: Kind::Video, fmt, opts, out_dir: d.join("out") };
        let out = convert::run_convert(&ctx, &job).unwrap().outputs[0].clone();
        let p = probe::run(&ctx.tools, &out).unwrap();
        let v = p.video().unwrap();
        assert_eq!(v.height, 480);
        assert!((v.fps - 24.0).abs() < 0.1, "fps {}", v.fps);
        assert!((p.duration - 2.0).abs() < 0.25, "duration {}", p.duration);
        assert_eq!(p.audio_streams().next().map(|a| a.codec.as_str()), Some("opus"));
        let _ = std::fs::remove_dir_all(&d);
    }
}

// ---------------------------------------------------------------- settings page

/// Downloads and unpacks the LibreOffice add-on in the background; progress shows on Office cards and in Settings.
fn start_addon_install() {
    let started = with(|s| {
        if s.addon.is_some() {
            return false;
        }
        s.addon = Some(tr!("Připravuji stažení…", "Preparing the download…").into());
        s.refresh_all();
        s.refresh_settings();
        true
    });
    if started != Some(true) {
        return;
    }
    std::thread::spawn(|| {
        let last = std::sync::Mutex::new(std::time::Instant::now() - Duration::from_secs(1));
        let r = office::install(
            &|f, note| {
                // At most a few updates a second.
                let mut l = last.lock().unwrap();
                if l.elapsed() >= Duration::from_millis(300) || f >= 1.0 {
                    *l = std::time::Instant::now();
                    let text = if f < 1.0 { format!("{note} {:.0} %", f * 100.0) } else { note.to_string() };
                    later(move |s| {
                        s.addon = Some(text);
                        s.refresh_all();
                        s.refresh_settings();
                    });
                }
            },
            &|| false,
        );
        later(move |s| {
            s.addon = None;
            s.note = match r {
                Ok(_) => String::new(),
                Err(e) => trf!("LibreOffice se nepodařilo nainstalovat: {e}", "Could not install LibreOffice: {e}"),
            };
            if let (Some(ui), Some(si)) = (s.ui(), s.si.clone()) {
                ui.set_footer(footer(&si).into());
            }
            s.refresh_all();
            s.refresh_settings();
        });
    });
}

fn palette_index(rgb: [u8; 3]) -> i32 {
    crate::ui_settings::PALETTE.iter().position(|p| p.2 == rgb).map(|i| i as i32).unwrap_or(-1)
}

fn stats_text(st: &Stats) -> String {
    let saved = st.bytes_in as i64 - st.bytes_out as i64;
    trf!(
        "Převedeno {} souborů ({} se nepovedlo) · na GPU {}, na CPU {} · celkem {} → {}{} · čistý čas {}",
        "Converted {} files ({} failed) · {} on the GPU, {} on the CPU · {} → {}{} in total · busy {}",
        st.total_jobs,
        st.failed_jobs,
        st.gpu_jobs,
        st.cpu_jobs,
        fmt_bytes(st.bytes_in),
        fmt_bytes(st.bytes_out),
        if saved > 0 { trf!(" (ušetřeno {})", " ({} saved)", fmt_bytes(saved as u64)) } else { String::new() },
        fmt_dur(st.secs_total)
    )
}

impl State {
    fn settings_view(&self) -> SettingsView {
        let st = &self.settings;
        let si = self.si.as_deref();
        let addon_installed = office::addon_dir().join(".ok").exists();
        let addon_status = match (&self.addon, office::find_soffice()) {
            (Some(note), _) => note.clone(),
            (None, Some(p)) if addon_installed => trf!(
                "Verze {} · {} · Office soubory se převádí offline.",
                "Version {} · {} · Office files convert offline.",
                office::LO_VERSION,
                p.parent().and_then(|x| x.parent()).map(|x| x.display().to_string()).unwrap_or_default()
            ),
            (None, Some(p)) => trf!("Používá se LibreOffice nainstalovaný v počítači ({}).", "Using the LibreOffice installed on this computer ({}).", p.display()),
            (None, None) => trf!(
                "Pro PowerPoint, Excel, starý Word a další. Stáhne se jednou ({} MB, na disku asi 725 MB), pak funguje offline.",
                "For PowerPoint, Excel, old Word and more. Downloaded once ({} MB, about 725 MB on disk), then works offline.",
                office::LO_DOWNLOAD_MB
            ),
        };
        SettingsView {
            lang: st.lang.clone().into(),
            // The theme actually shown (the nav button and TC_UI3_LIGHT change it too).
            dark: self.ui().map(|u| u.global::<Theme>().get_dark()).unwrap_or(st.dark),
            accent_index: palette_index(st.accent),
            gpu: st.hw == HwMode::Auto,
            hw_decode: st.hw_decode,
            hw_decoder: si.and_then(|s| s.hw_decoder()).unwrap_or("").into(),
            avx512: st.avx512,
            avx512_supported: si.is_some_and(|s| s.avx512),
            parallel: st.parallel as i32,
            same_dir: st.same_dir || st.out_dir.is_empty(),
            out_dir: st.out_dir.clone().into(),
            autostart: st.autostart,
            start_hidden: st.start_hidden,
            tray: st.tray,
            shortcut: crate::shell::shortcut_exists(),
            open_with: st.open_with,
            context_menu: st.context_menu,
            integration: cfg!(any(windows, target_os = "linux")),
            check_updates: st.check_updates,
            auto_update: st.auto_update,
            update_status: self.update_status.clone().into(),
            update_ready: matches!(self.update, crate::update::UpdateState::Ready(..)),
            addon_installed,
            addon_status: addon_status.into(),
            addon_busy: self.addon.is_some(),
            stats: stats_text(&self.stats).into(),
            version: format!("TomasekConvert {}", env!("CARGO_PKG_VERSION")).into(),
            system: si.map(footer).unwrap_or_default().into(),
            note: self.note.clone().into(),
            strip_meta: self.prefs.strip_meta,
            gpu_name: si
                .filter(|s| !s.backends().is_empty())
                .map(|s| {
                    format!(
                        "{} ({})",
                        s.gpu_label(),
                        s.backends().iter().map(|b| b.short()).collect::<Vec<_>>().join(", ")
                    )
                })
                .unwrap_or_default()
                .into(),
        }
    }

    fn refresh_settings(&self) {
        if let Some(ui) = self.ui() {
            ui.set_settings_view(self.settings_view());
        }
    }

    /// One change from the Settings page: apply it, save, show the result.
    fn apply_setting(&mut self, key: &str, value: &str) {
        let on = value == "1";
        self.note.clear();
        let mut res: Result<(), String> = Ok(());
        match key {
            "lang" => {
                self.settings.lang = value.into();
                let en = value == "en";
                crate::i18n::set_english(en);
                if let Some(ui) = self.ui() {
                    ui.global::<L>().set_en(en);
                    // Texts made in Rust: rebuild them in the new language; open dialogs close (their lists are built).
                    ui.set_picker_row(-1);
                    ui.set_drawer_row(-1);
                    ui.set_presets(ModelRc::from(Rc::new(VecModel::from(presets(&[])))));
                    if let Some(si) = &self.si {
                        ui.set_footer(footer(si).into());
                    }
                }
                self.refresh_all();
                self.refresh_tools();
            }
            "dark" => {
                self.settings.dark = on;
                if let Some(ui) = self.ui() {
                    ui.global::<Theme>().set_dark(on);
                }
            }
            "accent" => {
                if let Some(p) = value.parse::<usize>().ok().and_then(|i| crate::ui_settings::PALETTE.get(i)) {
                    self.settings.accent = p.2;
                    if let Some(ui) = self.ui() {
                        ui.global::<Theme>().set_accent(Color::from_rgb_u8(p.2[0], p.2[1], p.2[2]));
                    }
                }
            }
            "gpu" => self.settings.hw = if on { HwMode::Auto } else { HwMode::Cpu },
            "hw_decode" => self.settings.hw_decode = on,
            "strip_meta" => {
                self.prefs.strip_meta = on;
                self.prefs.save();
            }
            "avx512" => self.settings.avx512 = on,
            "parallel" => {
                let n = value.parse::<usize>().unwrap_or(0);
                self.settings.parallel = n;
                let auto = n == 0;
                self.auto_par.store(auto, std::sync::atomic::Ordering::Relaxed);
                let cap = if auto { self.si.as_ref().map(|s| s.threads.clamp(2, 12)).unwrap_or(4) } else { n };
                self.cap.store(cap, std::sync::atomic::Ordering::Relaxed);
            }
            "same_dir" => {
                self.settings.same_dir = true;
                self.out_dir = None;
            }
            "out_dir" => {
                if let Some(d) = rfd::FileDialog::new()
                    .set_title(tr!("Kam ukládat výsledky", "Where to save the results"))
                    .pick_folder()
                {
                    self.settings.out_dir = d.to_string_lossy().to_string();
                    self.settings.same_dir = false;
                    self.out_dir = Some(d);
                }
            }
            "autostart" => {
                self.settings.autostart = on;
                res = crate::shell::set_autostart(on, self.settings.start_hidden);
            }
            "start_hidden" => {
                self.settings.start_hidden = on;
                if self.settings.autostart {
                    res = crate::shell::set_autostart(true, on);
                }
            }
            "tray" => {
                self.settings.tray = on;
                // Live: the icon appears / disappears at once.
                if on && self.tray.is_none() {
                    self.tray = make_tray();
                } else if !on {
                    self.tray = None;
                }
            }
            "shortcut" => {
                res = if on {
                    crate::shell::create_start_shortcut().map(|_| ())
                } else {
                    crate::shell::remove_start_shortcut()
                }
            }
            "open_with" => {
                self.settings.open_with = on;
                res = crate::shell::set_open_with(on);
            }
            "context_menu" => {
                self.settings.context_menu = on;
                res = crate::shell::set_context_menu(on);
            }
            "check_updates" => self.settings.check_updates = on,
            "auto_update" => self.settings.auto_update = on,
            "update" if value == "apply" => {
                self.apply_update(false);
                return;
            }
            "update" => {
                self.check_update(true);
                return;
            }
            "addon" if value == "install" => {
                // The state is borrowed here (settings callback) and start_addon_install borrows it again:
                // run it right after this callback instead of panicking on the double borrow.
                let _ = slint::invoke_from_event_loop(start_addon_install);
                return;
            }
            "addon" if value == "remove" => {
                res = std::fs::remove_dir_all(office::addon_dir()).map_err(|e| e.to_string());
                if let (Some(ui), Some(si)) = (self.ui(), self.si.clone()) {
                    ui.set_footer(footer(&si).into());
                }
                self.refresh_all();
            }
            "open" if value == "appdir" => open_path(&app_dir()),
            "open" if value == "github" => open_url(&format!("https://github.com/{}", crate::update::REPO)),
            _ => {}
        }
        if let Err(e) = res {
            self.note = e;
        }
        self.settings.save();
        if let Some(ui) = self.ui() {
            ui.set_out_folder(self.out_label().into());
        }
        self.refresh_settings();
    }
}
// ---------------------------------------------------------------- Tools page (PDF tools)

/// The Tools page: one tool at a time, its input files and the last result.
#[derive(Default)]
struct ToolRun {
    /// 0 merge / to PDF, 1 split, 2 pages, 3 rotate, 4 optimise, 5 password, 6 stamp (same order as the tiles).
    tool: i32,
    files: Vec<PathBuf>,
    running: Option<Arc<Shared>>,
    outputs: Vec<PathBuf>,
    status: String,
    failed: bool,
}

/// A file name usable on every OS (the merged PDF's name comes from a text field).
fn safe_name(s: &str) -> String {
    s.chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
        .collect::<String>()
        .trim()
        .trim_end_matches('.')
        .to_string()
}

impl State {
    fn tools_view(&self) -> ToolsView {
        let t = &self.tool;
        let names: Vec<SharedString> = t
            .files
            .iter()
            .map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default().into())
            .collect();
        let (progress, status) = match &t.running {
            Some(sh) => {
                let note = sh.note();
                (sh.frac().unwrap_or(0.0), if note.is_empty() { tr!("Pracuji…", "Working…").to_string() } else { note })
            }
            None => (0.0, t.status.clone()),
        };
        ToolsView {
            tool: t.tool,
            files: ModelRc::from(Rc::new(VecModel::from(names))),
            running: t.running.is_some(),
            progress,
            status: status.into(),
            failed: t.failed && t.running.is_none(),
            has_result: t.running.is_none() && !t.outputs.is_empty(),
        }
    }

    fn refresh_tools(&self) {
        if let Some(ui) = self.ui() {
            ui.set_tools_view(self.tools_view());
        }
    }

    fn tool_clear_result(&mut self) {
        self.tool.outputs.clear();
        self.tool.status.clear();
        self.tool.failed = false;
    }

    /// Adds files to the current tool. Merging takes PDFs, images and documents in order; the other tools work
    /// on one PDF, so the last PDF added replaces the previous one.
    fn tool_add(&mut self, paths: Vec<PathBuf>) {
        if self.tool.running.is_some() {
            return;
        }
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                let mut inside: Vec<PathBuf> = walkdir::WalkDir::new(&p)
                    .into_iter()
                    .flatten()
                    .filter(|e| e.file_type().is_file())
                    .map(|e| e.into_path())
                    .collect();
                inside.sort();
                files.extend(inside);
            } else {
                files.push(p);
            }
        }
        let pdf_only = self.tool.tool != 0;
        let si = self.si.clone();
        let (ok, skipped): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|p| {
            let ext = full_ext(p);
            if pdf_only {
                ext == "pdf"
            } else {
                match &si {
                    Some(si) => {
                        matches!(detect_kind(&ext, si), Kind::Pdf | Kind::Image | Kind::Document | Kind::Office)
                    }
                    None => true,
                }
            }
        });
        self.tool_clear_result();
        if pdf_only {
            if let Some(last) = ok.into_iter().last() {
                self.tool.files = vec![last];
            }
        } else {
            for p in ok {
                if !self.tool.files.contains(&p) {
                    self.tool.files.push(p);
                }
            }
        }
        if !skipped.is_empty() {
            self.tool.failed = true;
            self.tool.status = if pdf_only {
                trf!(
                    "Přeskočeno {} souborů – tenhle nástroj pracuje jen s PDF.",
                    "Skipped {} files - this tool only works with PDFs.",
                    skipped.len()
                )
            } else {
                trf!(
                    "Přeskočeno {} souborů – video, zvuk a archivy do PDF nejdou.",
                    "Skipped {} files - videos, sounds and archives cannot become a PDF.",
                    skipped.len()
                )
            };
        }
        self.refresh_tools();
    }

    fn tool_error(&mut self, msg: &str) {
        self.tool.outputs.clear();
        self.tool.failed = true;
        self.tool.status = msg.to_string();
        self.refresh_tools();
    }

    fn tool_run(&mut self, f: ToolForm) {
        if self.tool.running.is_some() || self.tool.files.is_empty() {
            return;
        }
        let (Some(tools), Some(si)) = (self.tools.clone(), self.si.clone()) else {
            return self.tool_error(tr!(
                "Nástroje se ještě připravují, zkus to za chvíli.",
                "The tools are still being prepared, try again in a moment."
            ));
        };
        let files = self.tool.files.clone();
        let first = files[0].clone();
        let out_dir = self.out_dir.clone().unwrap_or_else(|| first.parent().map(Path::to_path_buf).unwrap_or_default());
        let _ = std::fs::create_dir_all(&out_dir);
        let task = match tool_task(self.tool.tool, &f, files, out_dir, self.base_opts(), si.clone()) {
            Ok(task) => task,
            Err(msg) => return self.tool_error(msg),
        };
        let shared = Shared::new();
        let ctx = JobCtx { shared: shared.clone(), si, tools };
        self.tool_clear_result();
        self.tool.running = Some(shared.clone());
        std::thread::spawn(move || {
            shared.mark_started();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::pdfops::run(&ctx, task)))
                .unwrap_or_else(|_| Err(tr!("Interní chyba (panic)", "Internal error (panic)").into()));
            later(move |s| s.tool_finished(r));
        });
        self.refresh_tools();
        self.ensure_tool_timer();
    }

    fn tool_finished(&mut self, r: Res<Outcome>) {
        self.tool.running = None;
        match r {
            Ok(o) => {
                let what = match o.outputs.as_slice() {
                    [one] => one.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    many => trf!("{} souborů", "{} files", many.len()),
                };
                self.tool.status =
                    trf!("Hotovo: {} · {} · {}", "Done: {} · {} · {}", what, o.detail, fmt_bytes(o.bytes_out));
                self.tool.failed = false;
                self.tool.outputs = o.outputs;
            }
            Err(e) => {
                self.tool.status = e;
                self.tool.failed = true;
            }
        }
        self.refresh_tools();
    }

    /// Progress polling only while a tool runs (idle stays at ~0 % CPU).
    fn ensure_tool_timer(&self) {
        if self.tool_timer.running() {
            return;
        }
        self.tool_timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), || {
            with(|s| {
                s.refresh_tools();
                if s.tool.running.is_none() {
                    s.tool_timer.stop();
                }
            });
        });
    }
}

/// The PDF task for the Tools page form (pure, so a test can run every tool without a window).
fn tool_task(
    tool: i32,
    f: &ToolForm,
    files: Vec<PathBuf>,
    out_dir: PathBuf,
    opts: Opts,
    si: Arc<SysInfo>,
) -> Result<crate::pdfops::PdfTask, &'static str> {
    use crate::pdfops::{PageMode, PdfTask};
    let first = files[0].clone();
    let pw = f.open_pw.to_string();
    let spec = f.spec.trim().to_string();
    Ok(match tool {
        0 => {
            let name = match safe_name(&f.name) {
                n if n.is_empty() => tr!("Spojeno", "Merged").to_string(),
                n => n,
            };
            // Only PDFs: qpdf joins them directly; anything else goes through the to-PDF step first.
            if f.merge && files.len() > 1 && files.iter().all(|p| full_ext(p) == "pdf") {
                PdfTask::Merge { inputs: files, out_dir, name, pw }
            } else {
                PdfTask::ToPdf { inputs: files, merge: f.merge, out_dir, name, opts, si }
            }
        }
        1 if f.split_mode == 0 => match f.every.trim().parse::<u32>() {
            Ok(n) if n > 0 => PdfTask::SplitEvery { input: first, n, out_dir, pw },
            _ => {
                return Err(tr!(
                    "Zadej, po kolika stránkách dělit (1 a víc).",
                    "Enter how many pages each part gets (1 or more)."
                ))
            }
        },
        1 => {
            let ranges = f.ranges.trim().to_string();
            if ranges.is_empty() {
                return Err(tr!(
                    "Zadej rozsahy oddělené středníkem, např. 1-3; 4-z.",
                    "Enter ranges separated by semicolons, e.g. 1-3; 4-z."
                ));
            }
            PdfTask::SplitRanges { input: first, ranges, out_dir, pw }
        }
        2 => {
            let mode = match f.page_mode {
                0 => PageMode::Extract,
                1 => PageMode::Delete,
                2 => PageMode::Odd,
                3 => PageMode::Even,
                _ => PageMode::Reverse,
            };
            if matches!(mode, PageMode::Extract | PageMode::Delete) && spec.is_empty() {
                return Err(tr!(
                    "Napiš, které stránky, např. 1-3, 5, 8-z (z = poslední).",
                    "Enter which pages, e.g. 1-3, 5, 8-z (z = the last one)."
                ));
            }
            PdfTask::Pages { input: first, spec, mode, out_dir, pw }
        }
        3 => PdfTask::Rotate { input: first, angle: f.angle, spec, out_dir, pw },
        4 => PdfTask::Optimize { input: first, linearize: f.linearize, out_dir, pw },
        6 => PdfTask::Stamp {
            input: first,
            numbers: f.numbers,
            num_pos: f.num_pos,
            text: f.wm_text.to_string(),
            flatten: f.flatten,
            out_dir,
            pw,
        },
        _ if f.pw_mode == 0 => {
            if f.pw.is_empty() {
                return Err(tr!("Zadej heslo.", "Enter a password."));
            }
            PdfTask::Encrypt { input: first, user: f.pw.to_string(), owner: f.pw2.to_string(), out_dir }
        }
        _ => PdfTask::Decrypt { input: first, out_dir, pw: f.pw.to_string() },
    })
}

fn wire_tools(ui: &MainWindow) {
    ui.on_tool_pick(|t| {
        with(|s| {
            if s.tool.running.is_some() || s.tool.tool == t {
                return;
            }
            // Leaving merge for a one-PDF tool keeps the first PDF of the list.
            if t != 0 {
                let first_pdf = s.tool.files.iter().find(|p| full_ext(p) == "pdf").cloned();
                s.tool.files = first_pdf.into_iter().collect();
            }
            s.tool.tool = t;
            s.tool_clear_result();
            s.refresh_tools();
        });
    });
    ui.on_tool_add(|| {
        // The dialog blocks: take what is needed from the state first, never hold it across the dialog.
        let Some(pdf_only) = with(|s| (s.tool.running.is_none()).then_some(s.tool.tool != 0)).flatten() else { return };
        let d = rfd::FileDialog::new().set_title(tr!("Vyber soubory", "Select files"));
        let picked = if pdf_only { d.add_filter("PDF", &["pdf"]).pick_file().map(|p| vec![p]) } else { d.pick_files() };
        if let Some(paths) = picked {
            with(|s| s.tool_add(paths));
        }
    });
    ui.on_tool_remove(|i| {
        with(|s| {
            if s.tool.running.is_none() && (i as usize) < s.tool.files.len() {
                s.tool.files.remove(i as usize);
                s.tool_clear_result();
                s.refresh_tools();
            }
        });
    });
    ui.on_tool_move(|i, d| {
        with(|s| {
            let (i, n) = (i as i64, s.tool.files.len() as i64);
            let j = i + d as i64;
            if s.tool.running.is_none() && i >= 0 && i < n && j >= 0 && j < n {
                s.tool.files.swap(i as usize, j as usize);
                s.refresh_tools();
            }
        });
    });
    ui.on_tool_clear(|| {
        with(|s| {
            if s.tool.running.is_none() {
                s.tool.files.clear();
                s.tool_clear_result();
                s.refresh_tools();
            }
        });
    });
    ui.on_tool_run(|f| {
        with(|s| s.tool_run(f));
    });
    ui.on_tool_open(|| {
        with(|s| {
            if let Some(p) = s.tool.outputs.first() {
                open_path(p);
            }
        });
    });
    ui.on_tool_reveal(|| {
        with(|s| {
            if let Some(p) = s.tool.outputs.first() {
                reveal(p);
            }
        });
    });
}

// ---------------------------------------------------------------- small comforts

/// Remembered by the new UI itself (kept apart from the 2.x settings file): the last target per input type
/// and the metadata switch.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Prefs {
    /// input extension -> target extension, e.g. "heic" -> "jpg".
    last_target: std::collections::HashMap<String, String>,
    strip_meta: bool,
    /// Saved recipes (palette family "My recipes").
    recipes: Vec<SavedRecipe>,
    /// The first-run tour was seen (or skipped).
    tour_done: bool,
}

/// A recipe saved for later: its name, the steps that are on and every editor value (as JSON, so new fields of
/// later versions keep their defaults).
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SavedRecipe {
    name: String,
    steps: Vec<String>,
    view: serde_json::Value,
}

impl Prefs {
    fn path() -> PathBuf {
        app_dir().join("ui3-prefs.json")
    }

    fn load() -> Prefs {
        std::fs::read_to_string(Self::path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(), s);
        }
    }

    /// Index of the remembered target for this input type, when the file can still make it.
    fn learned(&self, in_ext: &str, targets: &[Fmt]) -> Option<usize> {
        let ext = self.last_target.get(in_ext)?;
        targets.iter().position(|t| &t.ext == ext)
    }

    fn learn(&mut self, in_ext: &str, ext: &str) {
        if self.last_target.get(in_ext).map(String::as_str) != Some(ext) {
            self.last_target.insert(in_ext.to_string(), ext.to_string());
            self.save();
        }
    }
}

/// Flashes the taskbar button when a batch ends while the window is in the background (no focus is taken).
fn ask_attention(ui: &MainWindow) {
    use slint::winit_030::winit::window::UserAttentionType;
    let _ = ui.window().with_winit_window(|w| {
        if !w.has_focus() {
            w.request_user_attention(Some(UserAttentionType::Informational));
        }
    });
}

#[cfg(test)]
mod prefs_tests {
    use super::*;

    #[test]
    fn learned_target_only_when_the_file_can_make_it() {
        let mut p = Prefs::default();
        p.last_target.insert("heic".into(), "jpg".into());
        let jpg = Fmt::new("jpg", "JPEG", Class::Image, "");
        let png = Fmt::new("png", "PNG", Class::Image, "");
        assert_eq!(p.learned("heic", &[png.clone(), jpg.clone()]), Some(1));
        assert_eq!(p.learned("heic", std::slice::from_ref(&png)), None);
        assert_eq!(p.learned("mov", &[png, jpg]), None);
    }

    /// Every tile of the Tools page, from the form values to a real result (qpdf / ImageMagick from PATH).
    #[test]
    fn tools_page_forms_run_the_pdf_tools() {
        use crate::pdfops::{page_count, run};
        let ctx = crate::fidelity::ctx();
        let d = std::env::temp_dir().join("tc-ui3-tools");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut pngs = Vec::new();
        for i in 0..3u8 {
            let p = d.join(format!("page{i}.png"));
            ::image::RgbImage::from_pixel(300, 400, ::image::Rgb([40 + i * 60, 90, 160])).save(&p).unwrap();
            pngs.push(p);
        }
        let task = |tool: i32, f: &ToolForm, files: Vec<PathBuf>| {
            tool_task(tool, f, files, d.clone(), Opts::default(), ctx.si.clone())
        };
        let go = |tool: i32, f: ToolForm, files: Vec<PathBuf>| -> Outcome {
            let t = task(tool, &f, files).unwrap_or_else(|e| panic!("tool {tool}: {e}"));
            run(&ctx, t).unwrap_or_else(|e| panic!("tool {tool}: {e}"))
        };
        let pages = |p: &PathBuf, pw: &str| page_count(&ctx.tools, p, pw);
        let files_in = |dir: &PathBuf| std::fs::read_dir(dir).unwrap().count();

        // Merge: images -> one PDF (name from the field, made safe), then PDFs joined by qpdf.
        let r = go(0, ToolForm { name: "Spojeno: test/1".into(), merge: true, ..Default::default() }, pngs.clone());
        let pdf = r.outputs[0].clone();
        assert_eq!(pdf.file_name().unwrap().to_string_lossy(), "Spojeno_ test_1.pdf");
        assert_eq!(pages(&pdf, ""), Some(3));
        let r = go(0, ToolForm { merge: true, ..Default::default() }, vec![pdf.clone(), pdf.clone()]);
        assert_eq!(pages(&r.outputs[0], ""), Some(6));
        let r = go(0, ToolForm { merge: false, ..Default::default() }, pngs[..2].to_vec());
        assert_eq!(r.outputs.len(), 2);

        // Split.
        assert!(
            task(1, &ToolForm { split_mode: 0, every: "0".into(), ..Default::default() }, vec![pdf.clone()]).is_err()
        );
        let r = go(1, ToolForm { split_mode: 0, every: " 1 ".into(), ..Default::default() }, vec![pdf.clone()]);
        assert_eq!(files_in(&r.outputs[0]), 3);
        let r = go(1, ToolForm { split_mode: 1, ranges: "1; 2-z".into(), ..Default::default() }, vec![pdf.clone()]);
        assert_eq!(files_in(&r.outputs[0]), 2);

        // Pages.
        assert!(
            task(2, &ToolForm { page_mode: 0, spec: "  ".into(), ..Default::default() }, vec![pdf.clone()]).is_err()
        );
        for (mode, spec, expect) in [(0, "1, 3", 2), (1, "2", 2), (2, "", 2), (3, "", 1), (4, "", 3)] {
            let r = go(2, ToolForm { page_mode: mode, spec: spec.into(), ..Default::default() }, vec![pdf.clone()]);
            assert_eq!(pages(&r.outputs[0], ""), Some(expect), "page mode {mode}");
        }

        // Rotate, optimise.
        let r = go(3, ToolForm { angle: 90, spec: "1-2".into(), ..Default::default() }, vec![pdf.clone()]);
        assert_eq!(pages(&r.outputs[0], ""), Some(3));
        let r = go(4, ToolForm { linearize: true, ..Default::default() }, vec![pdf.clone()]);
        assert_eq!(pages(&r.outputs[0], ""), Some(3));

        // Password: add (needs one), then remove with it.
        assert!(task(5, &ToolForm { pw_mode: 0, ..Default::default() }, vec![pdf.clone()]).is_err());
        let r = go(5, ToolForm { pw_mode: 0, pw: "tajne".into(), ..Default::default() }, vec![pdf.clone()]);
        let locked = r.outputs[0].clone();
        assert_eq!(pages(&locked, ""), None);
        assert_eq!(pages(&locked, "tajne"), Some(3));
        let r = go(5, ToolForm { pw_mode: 1, pw: "tajne".into(), ..Default::default() }, vec![locked]);
        assert_eq!(pages(&r.outputs[0], ""), Some(3));

        // Numbers and watermark: laid over every page (the uncompressed copy shows the text), pages unchanged.
        assert!(task(6, &ToolForm::default(), vec![pdf.clone()]).is_ok_and(|t| run(&ctx, t).is_err()), "nothing to do");
        let r = go(
            6,
            ToolForm {
                numbers: true,
                num_pos: 1,
                wm_text: "Důvěrné (kopie)".into(),
                flatten: true,
                ..Default::default()
            },
            vec![pdf.clone()],
        );
        assert_eq!(pages(&r.outputs[0], ""), Some(3));
        let qdf = d.join("qdf.pdf");
        let q = ctx.tools.qpdf.clone().unwrap();
        crate::util::command(&q)
            .args(["--qdf", "--object-streams=disable"])
            .arg(&r.outputs[0])
            .arg(&qdf)
            .status()
            .unwrap();
        let body = std::fs::read(&qdf).unwrap();
        let has = |m: &[u8]| body.windows(m.len()).any(|w| w == m);
        assert!(has(b"(2 / 3) Tj"), "page numbers in the content");
        assert!(has(br"\(kopie\)"), "watermark text escaped");
        let sizes = crate::pdfops::page_sizes(&ctx, &pdf, "").unwrap();
        assert_eq!(sizes.len(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }
}

// ---------------------------------------------------------------- updates

impl State {
    /// Something runs (conversions, background actions, the Tools page): no restart now.
    fn busy(&self) -> bool {
        self.items.iter().any(|i| matches!(i.state, St::Running(_)))
            || !self.bg.is_empty()
            || self.tool.running.is_some()
    }

    fn update_shown(&self) {
        use crate::update::UpdateState as U;
        if let Some(ui) = self.ui() {
            ui.set_update_ready(match &self.update {
                U::Ready(u, _) => u.version.clone().into(),
                _ => SharedString::new(),
            });
        }
        self.refresh_settings();
    }

    fn check_update(&mut self, by_hand: bool) {
        use crate::update::UpdateState as U;
        if matches!(self.update, U::Checking | U::Downloading(..) | U::Installing)
            || (!by_hand && matches!(self.update, U::Ready(..)))
        {
            return;
        }
        self.update = U::Checking;
        self.update_status = tr!("Zjišťuji…", "Checking…").into();
        self.update_shown();
        std::thread::spawn(|| {
            let r = crate::update::check(env!("CARGO_PKG_VERSION"));
            later(move |s| s.update_checked(r));
        });
    }

    fn update_checked(&mut self, r: Result<Option<crate::update::UpdateInfo>, String>) {
        use crate::update::{InstallMode, UpdateState as U};
        match r {
            Ok(Some(u)) => {
                let installable = u.mode != InstallMode::Manual && u.asset.is_some();
                self.update_status = if installable {
                    trf!("Je k dispozici verze {}.", "Version {} is available.", u.version)
                } else {
                    trf!(
                        "Je k dispozici verze {} – stáhni ji ze stránky vydání.",
                        "Version {} is available - get it from the release page.",
                        u.version
                    )
                };
                self.update = U::Available(u);
                if installable && self.settings.auto_update {
                    self.start_update_download();
                }
            }
            Ok(None) => {
                self.update = U::UpToDate;
                self.update_status = tr!("Máš nejnovější verzi.", "You have the latest version.").into();
            }
            Err(e) => {
                self.update_status = trf!("Nepodařilo se zjistit: {e}", "Could not check: {e}");
                self.update = U::Error(e);
            }
        }
        self.update_shown();
    }

    fn start_update_download(&mut self) {
        use crate::update::{InstallMode, UpdateState as U};
        let U::Available(info) = self.update.clone() else { return };
        if info.mode == InstallMode::Manual || info.asset.is_none() {
            open_url(&info.url);
            return;
        }
        self.update = U::Downloading(info.clone(), 0.0);
        self.update_status = trf!("Stahuji verzi {}…", "Downloading version {}…", info.version);
        self.update_shown();
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(-1.0f32);
            let r = crate::update::download(&info, &|f| {
                if f - last.get() >= 0.05 {
                    last.set(f);
                    later(move |s| {
                        if let crate::update::UpdateState::Downloading(u, _) = &s.update {
                            s.update_status = trf!(
                                "Stahuji verzi {}… {:.0} %",
                                "Downloading version {}… {:.0} %",
                                u.version,
                                f * 100.0
                            );
                            s.refresh_settings();
                        }
                    });
                }
            });
            later(move |s| s.update_downloaded(r));
        });
    }

    fn update_downloaded(&mut self, r: Result<PathBuf, String>) {
        use crate::update::UpdateState as U;
        let U::Downloading(info, _) = self.update.clone() else { return };
        match r {
            Ok(p) => {
                self.update_status =
                    trf!("Verze {} je stažená a ověřená.", "Version {} is downloaded and verified.", info.version);
                self.update = U::Ready(info, p);
                if self.settings.auto_update && !self.auto_apply {
                    // Installs by itself once the window is hidden in the tray and nothing runs (checked every 5 s
                    // only while an update waits).
                    self.auto_apply = true;
                    std::thread::spawn(|| loop {
                        std::thread::sleep(Duration::from_secs(5));
                        let (tx, rx) = std::sync::mpsc::channel();
                        later(move |s| {
                            let waiting = matches!(s.update, crate::update::UpdateState::Ready(..));
                            if waiting && !s.shown && !s.busy() && s.settings.auto_update {
                                s.apply_update(true);
                            }
                            let _ = tx.send(waiting);
                        });
                        if !rx.recv().unwrap_or(false) {
                            break;
                        }
                    });
                }
            }
            Err(e) => {
                self.update_status = trf!("Aktualizace se nestáhla: {e}", "The update did not download: {e}");
                self.update = U::Error(e);
            }
        }
        self.update_shown();
    }

    /// Installs the downloaded update: the app ends and the new one starts (in the tray when `hidden`).
    fn apply_update(&mut self, hidden: bool) {
        use crate::update::UpdateState as U;
        let U::Ready(info, path) = self.update.clone() else { return };
        if self.busy() {
            self.set_note(
                tr!(
                    "Nejdřív nech doběhnout převody, pak se appka aktualizuje.",
                    "Let the conversions finish first, then the app updates."
                )
                .into(),
                None,
            );
            return;
        }
        self.settings.save();
        self.prefs.save();
        self.update = U::Installing;
        if let Err(e) = crate::update::apply(&info, &path, hidden) {
            self.update_status = trf!("Aktualizace selhala: {e}", "The update failed: {e}");
            self.update = U::Error(e);
            self.update_shown();
        }
    }
}

// ---------------------------------------------------------------- tray and window

/// `show_window` runs inside `with` already; this marks the window as on screen without borrowing again.
fn with_shown(v: bool) {
    later(move |s| s.shown = v);
}

fn make_tray() -> Option<crate::tray::Tray> {
    crate::tray::create_with(|| later(|s| s.show_window()), || later(|s| s.quit()))
}

impl State {
    /// Brings the window back from the tray / minimised state and gives it the focus (the user asked for it:
    /// tray click or a second start). TC_UI3_NOFOCUS=1 keeps the focus where it is (automated checks).
    fn show_window(&self) {
        let Some(ui) = self.ui() else { return };
        let _ = ui.show();
        ui.window().set_minimized(false);
        with_shown(true);
        if std::env::var("TC_UI3_NOFOCUS").is_err() {
            let _ = ui.window().with_winit_window(|w| w.focus_window());
        }
    }

    /// Quit from the tray menu: stop everything and end the event loop.
    fn quit(&mut self) {
        for it in &self.items {
            if let St::Running(sh) = &it.state {
                sh.cancel();
            }
        }
        if let Some(sh) = &self.tool.running {
            sh.cancel();
        }
        self.tray = None;
        let _ = slint::quit_event_loop();
    }
}

// ---------------------------------------------------------------- workspace (list, detail, inspector)

/// The left list's row for a file.
fn list_item(r: &FileRow) -> ListItem {
    let sub = match r.state {
        1 => format!("{:.0} % · {}", r.progress * 100.0, r.status),
        2 => r.status.split(" · ").take(2).collect::<Vec<_>>().join(" · "),
        3 => r.status.to_string(),
        _ => format!("→ {} {}", r.target, r.target_name),
    };
    ListItem {
        name: r.name.clone(),
        sub: sub.into(),
        icon: r.icon.clone(),
        tint: r.tint,
        state: r.state,
        progress: r.progress,
    }
}

/// Options for "Copy": streams as they are (the picture always; the sound when the target takes it).
fn copy_opts(mut o: Opts, class: Class) -> Opts {
    o.copy_video = true;
    o.vcodec = "auto".into();
    if class == Class::Audio {
        o.acodec = "copy".into();
    }
    o
}

/// Can this file go to its target without re-encoding, and what to tell the user about it.
fn can_copy(it: &Item) -> (bool, String) {
    let Some(f) = it.targets.get(it.sel) else { return (false, String::new()) };
    let Some(p) = it.probe.as_ref() else {
        return (
            false,
            if matches!(it.kind, Kind::Video | Kind::Audio) {
                tr!("Čtu soubor…", "Reading the file…").into()
            } else {
                String::new()
            },
        );
    };
    match f.class {
        Class::Video => match p.video() {
            Some(v) if crate::trackops::codec_ok(v, &f.ext) => (
                true,
                trf!(
                    "Kopírovat: obraz ({}) se jen přebalí do .{} – bez ztráty, za pár vteřin.",
                    "Copy: the picture ({}) is repacked into .{} - lossless, in seconds.",
                    v.codec.to_uppercase(),
                    f.ext
                ),
            ),
            Some(v) => (
                false,
                trf!(
                    "Kodek {} do .{} bez převodu nejde – použij MKV, nebo převeď.",
                    "Codec {} cannot go into .{} as it is - use MKV, or convert.",
                    v.codec.to_uppercase(),
                    f.ext
                ),
            ),
            None => (false, String::new()),
        },
        Class::Audio => match p.audio_streams().next() {
            Some(a) => {
                let native = crate::trackops::track_ext(a, false);
                if native == f.ext || f.ext == "mka" {
                    (
                        true,
                        trf!(
                            "Kopírovat: zvuk ({}) se jen vytáhne – bez ztráty.",
                            "Copy: the sound ({}) is taken out as it is - lossless.",
                            a.codec.to_uppercase()
                        ),
                    )
                } else {
                    (
                        false,
                        trf!(
                            "Zvuk je {} – bez převodu jde do .{}.",
                            "The sound is {} - without converting it goes into .{}.",
                            a.codec.to_uppercase(),
                            native
                        ),
                    )
                }
            }
            None => (false, String::new()),
        },
        _ => (false, String::new()),
    }
}

/// A still frame for the middle column: the image itself, or a frame from a quarter into a video (PNG in tmp).
fn make_preview(tools: &Tools, path: &Path, kind: Kind, duration: f64) -> Option<PathBuf> {
    match kind {
        Kind::Image => {
            let ext = full_ext(path);
            if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp") {
                return Some(path.to_path_buf());
            }
            None
        }
        Kind::Video => {
            let ff = tools.ffmpeg.as_ref()?;
            let dir = app_dir().join("tmp").join("previews");
            std::fs::create_dir_all(&dir).ok()?;
            let key = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                path.hash(&mut h);
                path_size(path).hash(&mut h);
                h.finish()
            };
            let out = dir.join(format!("{key:016x}.png"));
            if !out.exists() {
                let at = if duration > 4.0 { duration * 0.25 } else { 0.0 };
                let ok = command(ff)
                    .args(["-v", "error", "-y", "-ss", &format!("{at:.2}"), "-i"])
                    .arg(path)
                    .args(["-frames:v", "1", "-vf", "scale=720:-2", "-update", "1"])
                    .arg(&out)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !ok {
                    return None;
                }
            }
            Some(out)
        }
        _ => None,
    }
}

impl State {
    fn select(&mut self, i: usize) {
        if i >= self.items.len() {
            return;
        }
        self.selected = i;
        if let Some(ui) = self.ui() {
            ui.set_selected(i as i32);
        }
        self.load_quality();
        self.load_steps();
        self.load_tracks();
        self.refresh_detail();
        self.request_preview(i);
    }

    fn fix_selection(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        let i = self.selected.min(self.items.len() - 1);
        self.select(i);
    }

    /// The inspector's quality values for the selected file.
    fn load_quality(&self) {
        let (Some(ui), Some(it)) = (self.ui(), self.items.get(self.selected)) else { return };
        let c = &it.choice;
        ui.set_preset(c.preset);
        ui.set_fit_mb(c.fit_mb.clone().into());
        ui.set_opt_device(c.device);
        ui.set_opt_codec(c.codec);
        ui.set_opt_custom(c.custom.clone());
        ui.set_opt_video(it.targets.get(it.sel).is_some_and(|f| f.class == Class::Video));
        ui.set_presets(ModelRc::from(Rc::new(VecModel::from(presets(&estimates(it, c))))));
        // WebM takes AV1 only (H.265 / H.264 do not go in): the chip shows what really happens.
        if it.targets.get(it.sel).is_some_and(|f| f.ext == "webm") && c.codec != 2 && matches!(c.preset, 1 | 2) {
            ui.set_opt_codec(2);
        }
        let over: Vec<&str> = [
            ("trim", tr!("Střih", "Trim")),
            ("volume", tr!("Hlasitost", "Volume")),
            ("channels", tr!("Mono / stereo", "Mono / stereo")),
        ]
        .into_iter()
        .filter(|(k, _)| it.recipe.has(k))
        .map(|(_, l)| l)
        .collect();
        ui.set_step_note(over.join(", ").into());
    }

    /// A value in the inspector changed: it belongs to the selected file at once (no Apply button).
    fn quality_changed(&mut self) {
        let Some(ui) = self.ui() else { return };
        let i = self.selected;
        let Some(it) = self.items.get_mut(i) else { return };
        let c = Choice {
            preset: ui.get_preset(),
            fit_mb: ui.get_fit_mb().to_string(),
            device: ui.get_opt_device(),
            codec: ui.get_opt_codec(),
            custom: ui.get_opt_custom(),
        };
        let same = c.preset == it.choice.preset
            && c.fit_mb == it.choice.fit_mb
            && c.device == it.choice.device
            && c.codec == it.choice.codec
            && c.custom == it.choice.custom;
        if same || matches!(it.state, St::Running(_)) {
            return;
        }
        it.choice = c;
        it.mode = 0;
        if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
            it.state = St::Ready;
        }
        let est = presets(&estimates(it, &it.choice));
        ui.set_presets(ModelRc::from(Rc::new(VecModel::from(est))));
        self.refresh(i);
    }

    fn request_preview(&mut self, i: usize) {
        let Some(it) = self.items.get(i) else { return };
        if self.previews.contains_key(&it.path) {
            return;
        }
        let Some(tools) = self.tools.clone() else { return };
        self.previews.insert(it.path.clone(), None);
        let (path, kind, dur) = (it.path.clone(), it.kind, it.probe.as_ref().map(|p| p.duration).unwrap_or(0.0));
        std::thread::spawn(move || {
            // Videos are probed in the background too: wait a moment for the length, then take the frame.
            let dur = if dur > 0.0 { dur } else { probe::run(&tools, &path).map(|p| p.duration).unwrap_or(0.0) };
            let png = make_preview(&tools, &path, kind, dur);
            later(move |s| {
                let img = png.and_then(|p| slint::Image::load_from_path(&p).ok());
                s.previews.insert(path.clone(), img);
                if s.items.get(s.selected).is_some_and(|it| it.path == path) {
                    s.refresh_detail();
                }
            });
        });
    }

    /// The middle column for the selected file.
    fn refresh_detail(&self) {
        let (Some(ui), Some(it)) = (self.ui(), self.items.get(self.selected)) else { return };
        let row = row_of(it, &self.addon);
        let (copy_ok, copy_note) = can_copy(it);
        let fmt = it.targets.get(it.sel);
        let ext = fmt.map(|f| f.ext.clone()).unwrap_or_default();
        let class = fmt.map(|f| f.class).unwrap_or(Class::Doc);
        let mode = if copy_ok && !it.recipe.touches_picture() { it.mode } else { 0 };
        // Probe lines: picture, each sound track, subtitles, chapters.
        let mut lines: Vec<SharedString> = Vec::new();
        if let Some(p) = &it.probe {
            // Each track with its size ("≈" when worked out from the bitrate or the rest of the file).
            let sizes = p.stream_sizes();
            let size_of = |idx: usize| {
                let l = crate::probe::size_label(p.streams.iter().position(|s| s.index == idx).and_then(|i| sizes[i]));
                if l.is_empty() {
                    l
                } else {
                    format!(" · {l}")
                }
            };
            if let Some(v) = p.video() {
                lines.push(trf!("Obraz: {}{}", "Picture: {}{}", v.headline(), size_of(v.index)).into());
            }
            for (n, a) in p.audio_streams().enumerate() {
                let lang = if a.lang.is_empty() { String::new() } else { format!(" · {}", a.lang) };
                lines.push(
                    trf!("Zvuk {}: {}{}{}", "Audio {}: {}{}{}", n + 1, a.headline(), lang, size_of(a.index)).into(),
                );
            }
            let subs: Vec<&str> = p
                .streams
                .iter()
                .filter(|x| x.kind == crate::probe::StreamKind::Subtitle)
                .map(|x| if x.lang.is_empty() { "?" } else { x.lang.as_str() })
                .collect();
            if !subs.is_empty() {
                lines.push(trf!("Titulky: {} ({})", "Subtitles: {} ({})", subs.len(), subs.join(", ")).into());
            }
            if !p.chapters.is_empty() {
                lines.push(trf!("Kapitoly: {}", "Chapters: {}", p.chapters.len()).into());
            }
        }
        // Badge and summary: copy / repack only / re-encode.
        let what = |c: Class| match c {
            Class::Video => tr!("video", "video"),
            Class::Audio => tr!("zvuk", "audio"),
            _ => tr!("soubor", "file"),
        };
        let (badge, kind, summary) = if mode == 1 {
            (
                tr!("Bez ztráty · vteřiny", "Lossless · seconds").to_string(),
                0,
                trf!("Kopírovat {} beze změny → .{}", "Copy the {} as it is → .{}", what(class), ext),
            )
        } else {
            let o = compose_opts(Opts::default(), 0, class, &it.choice, &it.recipe, &it.probe);
            let pn = match preset_name(it.choice.preset, &it.choice.fit_mb) {
                n if n.is_empty() => tr!("Stejná kvalita", "Same quality").to_string(),
                n => n,
            };
            match class {
                Class::Video if crate::ffmpeg::smart_copy(&o, &it.probe, &ext) => (
                    tr!("Bez ztráty · jen přebalení", "Lossless · repack only").to_string(),
                    0,
                    trf!("{} · obraz se jen přebalí → .{}", "{} · the picture is only repacked → .{}", pn, ext),
                ),
                Class::Video => (
                    tr!("Překóduje obraz", "Re-encodes the picture").to_string(),
                    1,
                    format!("{pn} · {} → .{ext}", fmt.map(|f| f.name.clone()).unwrap_or_default()),
                ),
                Class::Audio => (
                    tr!("Překóduje zvuk", "Re-encodes the sound").to_string(),
                    1,
                    format!("{} → .{ext}", fmt.map(|f| f.name.clone()).unwrap_or_default()),
                ),
                _ => (
                    tr!("Převod", "Conversion").to_string(),
                    1,
                    format!("→ .{ext} · {}", fmt.map(|f| f.name.clone()).unwrap_or_default()),
                ),
            }
        };
        let preview = self.previews.get(&it.path).cloned().flatten();
        let sug = suggestion(it);
        let (badge, kind, summary) = if it.recipe.steps.is_empty() {
            (badge, kind, summary)
        } else {
            let steps: Vec<String> = it.recipe.chips().iter().map(|c| c.label.to_string()).collect();
            let slow = it.recipe.steps.iter().any(|k| matches!(k.as_str(), "hdr" | "denoise"));
            let (b, k) = if it.recipe.touches_picture() {
                (
                    if slow {
                        tr!("Překóduje · pomalejší krok", "Re-encodes · a slower step")
                    } else {
                        tr!("Překóduje obraz", "Re-encodes the picture")
                    }
                    .to_string(),
                    if slow { 2 } else { 1 },
                )
            } else if kind == 0 || mode == 1 {
                (tr!("Obraz beze ztráty", "Picture lossless").to_string(), 0)
            } else {
                (badge, kind)
            };
            // Steps this file / target / mode does not use (e.g. picture steps with Fit into a size) are named, not dropped
            // silently.
            let ok: Vec<String> =
                step_defs(Some(it)).into_iter().filter(|d| d.available).map(|d| d.key.to_string()).collect();
            let skipped: Vec<String> = it
                .recipe
                .chips()
                .iter()
                .filter(|c| !ok.contains(&c.key.to_string()))
                .map(|c| c.label.to_string())
                .collect();
            let skip = if skipped.is_empty() {
                String::new()
            } else {
                trf!(" · teď se nepoužije: {}", " · not used now: {}", skipped.join(", "))
            };
            (b, k, format!("{summary} · {}{skip}", steps.join(" · ")))
        };
        ui.set_detail(Detail {
            name: row.name.clone(),
            meta: row.meta.clone(),
            lines: ModelRc::from(Rc::new(VecModel::from(lines))),
            icon: row.icon.clone(),
            tint: row.tint,
            has_preview: preview.is_some(),
            preview: preview.unwrap_or_default(),
            target: row.target.clone(),
            target_name: row.target_name.clone(),
            mode,
            can_copy: copy_ok,
            copy_note: copy_note.into(),
            badge: badge.into(),
            badge_kind: kind,
            summary: summary.into(),
            steps: ModelRc::from(Rc::new(VecModel::from(it.recipe.chips()))),
            suggestion: sug.as_ref().map(|x| x.1.clone()).unwrap_or_default().into(),
            suggestion_key: sug.map(|x| x.0).unwrap_or_default().into(),
            state: row.state,
            progress: row.progress,
            status: row.status.clone(),
            has_options: row.has_options,
            command: self.command_for(it).into(),
            same_kind: self.items.iter().filter(|x| x.kind == it.kind).count().saturating_sub(1) as i32,
        });
    }
}

fn wire_workspace(ui: &MainWindow) {
    ui.on_select(|i| {
        with(|s| s.select(i.max(0) as usize));
    });
    ui.on_set_mode(|m| {
        with(|s| {
            let i = s.selected;
            if let Some(it) = s.items.get_mut(i) {
                if matches!(it.state, St::Running(_)) {
                    return;
                }
                it.mode = m;
                if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
                    it.state = St::Ready;
                }
            }
            s.refresh(i);
        });
    });
    ui.on_quality_changed(|| {
        with(|s| s.quality_changed());
    });
}

// ---------------------------------------------------------------- steps (recipe, editors, palette)

/// The steps of one file: the editor values plus the list of steps that are on (in the order they were added).
#[derive(Clone)]
struct Recipe {
    view: EditView,
    steps: Vec<String>,
    /// The track table (filled from the probe the first time it is touched).
    tracks: Vec<crate::edits::TrackEdit>,
}

impl Default for Recipe {
    fn default() -> Self {
        Recipe {
            view: EditView {
                speed: 1.0,
                contrast: 100,
                saturation: 100,
                denoise: 1,
                rotate: 90,
                channels: 2,
                split_min: "10".into(),
                ..Default::default()
            },
            steps: Vec::new(),
            tracks: Vec::new(),
        }
    }
}

/// Keys that change the picture itself (need a video re-encode).
const PICTURE_KEYS: &[&str] = &[
    "speed",
    "fades",
    "crop",
    "colour",
    "hdr",
    "deinterlace",
    "denoise",
    "cfr",
    "text",
    "cut",
    "stabilize",
    "burn",
    "size",
    "kb",
];

impl Recipe {
    fn has(&self, k: &str) -> bool {
        self.steps.iter().any(|s| s == k)
    }

    fn touches_picture(&self) -> bool {
        self.steps.iter().any(|k| PICTURE_KEYS.contains(&k.as_str()))
            || (self.has("rotate") && !(self.view.rotate_tag && !self.view.hflip && !self.view.vflip))
    }

    /// The recipe line on the card: one chip per step with its value.
    fn chips(&self) -> Vec<StepChip> {
        let v = &self.view;
        self.steps
            .iter()
            .map(|k| {
                let label = match k.as_str() {
                    "volume" => format!(
                        "{} {}{:.1} dB{}",
                        tr!("Hlasitost", "Volume"),
                        if v.volume_db > 0.0 { "+" } else { "" },
                        v.volume_db,
                        if v.normalize { tr!(" · vyrovnat", " · normalise") } else { "" }
                    ),
                    "mute" => tr!("Bez zvuku", "Mute").into(),
                    "delay" => trf!("Posun zvuku {:+} ms", "Audio offset {:+} ms", v.delay_ms),
                    "channels" => {
                        if v.channels == 1 {
                            tr!("Mono", "Mono").into()
                        } else {
                            tr!("Stereo", "Stereo").into()
                        }
                    }
                    "trim" => format!(
                        "{} {}–{}",
                        tr!("Střih", "Trim"),
                        if v.trim_from.is_empty() { "0:00" } else { v.trim_from.as_str() },
                        if v.trim_to.is_empty() { tr!("konec", "end") } else { v.trim_to.as_str() }
                    ),
                    "speed" => format!("{} {}×", tr!("Rychlost", "Speed"), (v.speed * 100.0).round() / 100.0),
                    "fades" => trf!("Prolínání {}/{} s", "Fades {}/{} s", v.fade_in, v.fade_out),
                    "rotate" => format!(
                        "{} {}{}",
                        tr!("Otočit", "Rotate"),
                        match v.rotate {
                            90 => tr!("90° doprava", "90° right"),
                            270 => tr!("90° doleva", "90° left"),
                            _ => "180°",
                        },
                        if v.hflip || v.vflip { tr!(" · zrcadlit", " · mirror") } else { "" }
                    ),
                    "crop" => format!(
                        "{} {}",
                        tr!("Ořez", "Crop"),
                        ["auto", "16:9", "4:3", "1:1", "9:16", v.crop_custom.as_str()]
                            [v.crop_mode.clamp(0, 5) as usize]
                    ),
                    "colour" => trf!("Barvy {}/{}/{}", "Colour {}/{}/{}", v.brightness, v.contrast, v.saturation),
                    "hdr" => "HDR → SDR".into(),
                    "deinterlace" => tr!("Bez prokládání", "Deinterlace").into(),
                    "denoise" => {
                        if v.denoise >= 2 {
                            tr!("Odšumit silně", "Denoise strong").into()
                        } else {
                            tr!("Odšumit", "Denoise").into()
                        }
                    }
                    "cfr" => tr!("Stálá snímkovka", "Constant frame rate").into(),
                    "text" => format!("{} „{}“", tr!("Text", "Text"), v.text),
                    "audio" => {
                        if v.replace_audio {
                            tr!("Nový zvuk", "New sound").into()
                        } else {
                            tr!("Další zvuk", "Extra sound").into()
                        }
                    }
                    "subs" => tr!("Titulky ze souboru", "Subtitles from file").into(),
                    "repair" => tr!("Opravit", "Repair").into(),
                    "tracks" => trf!(
                        "Stopy {}/{}",
                        "Tracks {}/{}",
                        self.tracks.iter().filter(|t| t.keep).count(),
                        self.tracks.len()
                    ),
                    "split" => match v.split_mode {
                        1 => tr!("Rozdělit po kapitolách", "Split by chapters").into(),
                        2 => tr!("Rozdělit v tichu", "Split at silence").into(),
                        3 => tr!("Rozdělit podle CUE", "Split by CUE").into(),
                        _ => trf!("Rozdělit po {} min", "Split every {} min", v.split_min),
                    },
                    "password" => tr!("Heslo ••••", "Password ••••").into(),
                    "volumes" => trf!("Svazky po {} MB", "Volumes of {} MB", v.volumes_mb),
                    "nogps" => tr!("Bez polohy", "No location").into(),
                    "meta" => tr!("Název a popis", "Title and comment").into(),
                    "chapters" => tr!("Bez kapitol", "No chapters").into(),
                    "burn" => trf!("Vypálit titulky {}", "Burn subtitles {}", v.burn_si + 1),
                    "cut" if v.cut_from.trim().is_empty() || v.cut_to.trim().is_empty() => {
                        tr!("Vystřihnout (nastav čas)", "Cut out (set the time)").into()
                    }
                    "cut" => format!("{} {}–{}", tr!("Vystřihnout", "Cut out"), v.cut_from, v.cut_to),
                    "stabilize" => tr!("Stabilizace", "Stabilise").into(),
                    "silence" => tr!("Bez ticha", "No silence").into(),
                    "tags" => {
                        if v.artist.is_empty() {
                            tr!("Tagy", "Tags").into()
                        } else {
                            format!("{} – {}", v.artist, v.album)
                        }
                    }
                    "size" => format!(
                        "{}×{}",
                        if v.img_w.is_empty() { "?" } else { v.img_w.as_str() },
                        if v.img_h.is_empty() { "?" } else { v.img_h.as_str() }
                    ),
                    "kb" => format!("≤ {} KB", v.target_kb),
                    other => other.to_string(),
                };
                StepChip {
                    key: k.into(),
                    label: label.into(),
                    lossless: !PICTURE_KEYS.contains(&k.as_str()) && k != "rotate" || (k == "rotate" && v.rotate_tag),
                }
            })
            .collect()
    }

    /// The steps that are on, written into the conversion options.
    fn apply(&self, o: &mut Opts, probe: &Option<Probe>) {
        let v = &self.view;
        let e = &mut o.edit;
        for k in &self.steps {
            match k.as_str() {
                "volume" => {
                    o.volume_db = v.volume_db;
                    o.normalize = v.normalize;
                }
                "mute" => e.mute = true,
                "delay" => e.delay_ms = v.delay_ms,
                "channels" => o.channels = v.channels.max(0) as u32,
                "trim" => {
                    o.trim_start = v.trim_from.trim().to_string();
                    o.trim_end = v.trim_to.trim().to_string();
                }
                "speed" => e.speed = v.speed.clamp(0.25, 4.0),
                "fades" => {
                    e.fade_in = v.fade_in;
                    e.fade_out = v.fade_out;
                }
                "rotate" => {
                    e.rotate = v.rotate.max(0) as u32;
                    e.hflip = v.hflip;
                    e.vflip = v.vflip;
                    e.rotate_tag = v.rotate_tag;
                }
                "crop" => e.crop = crop_value(v, probe),
                "colour" => {
                    e.brightness = v.brightness as f32 / 100.0;
                    e.contrast = v.contrast as f32 / 100.0;
                    e.saturation = v.saturation as f32 / 100.0;
                }
                "hdr" => e.tonemap = true,
                "deinterlace" => e.deinterlace = true,
                "denoise" => e.denoise = v.denoise.clamp(1, 2) as u32,
                "cfr" => e.cfr = true,
                "text" => {
                    e.text = v.text.to_string();
                    e.text_pos = v.text_pos.max(0) as u32;
                }
                "audio" => {
                    e.add_audio = v.add_audio.to_string();
                    e.replace_audio = v.replace_audio;
                }
                "subs" => e.add_subs = v.add_subs.to_string(),
                "repair" => e.repair = true,
                "meta" => {
                    e.title = v.title.to_string();
                    e.comment = v.comment.to_string();
                    e.date = v.date.to_string();
                }
                "chapters" => e.drop_chapters = true,
                "tracks" => e.tracks = self.tracks.clone(),
                "burn" => e.burn_si = v.burn_si.max(0),
                "cut" => {
                    e.cut_from = v.cut_from.trim().to_string();
                    e.cut_to = v.cut_to.trim().to_string();
                }
                "stabilize" => e.stabilize = true,
                "silence" => e.remove_silence = true,
                "tags" => {
                    e.artist = v.artist.trim().to_string();
                    e.album = v.album.trim().to_string();
                    e.track_no = v.track_no.trim().to_string();
                    e.cover = v.cover.to_string();
                }
                "size" => {
                    e.img_w = v.img_w.trim().parse().unwrap_or(0);
                    e.img_h = v.img_h.trim().parse().unwrap_or(0);
                    e.img_fit = v.img_fit.clamp(0, 2) as u32;
                }
                "kb" => e.target_kb = v.target_kb.trim().parse().unwrap_or(0),
                "password" => o.password = v.arc_pw.to_string(),
                "volumes" => e.volumes_mb = v.volumes_mb.trim().parse().unwrap_or(0),
                "nogps" => e.no_gps = true,
                _ => {}
            }
        }
    }

    /// "Split" runs after the conversion: the result is cut into parts (stream copy) and the single file removed.
    fn split_after(&self, ctx: &JobCtx, o: Outcome, out_dir: &Path) -> Res<Outcome> {
        if !self.has("split") {
            return Ok(o);
        }
        let Some(file) = o.outputs.first().cloned() else { return Ok(o) };
        let mins: f64 = self.view.split_min.replace(',', ".").trim().parse().unwrap_or(0.0);
        let parts = match self.view.split_mode {
            2 => crate::edits::silence_parts(ctx, &file, 1.5)
                .and_then(|p| crate::edits::split_parts(ctx, &file, &p, out_dir)),
            3 if !self.view.split_cue.is_empty() => crate::edits::cue_parts(Path::new(self.view.split_cue.as_str()))
                .and_then(|p| crate::edits::split_parts(ctx, &file, &p, out_dir)),
            3 => Err(tr!("Vyber CUE soubor", "Choose a CUE sheet").into()),
            m => crate::edits::split(ctx, &file, mins * 60.0, m == 1, out_dir),
        }?;
        let _ = std::fs::remove_file(&file);
        Ok(Outcome { bytes_in: o.bytes_in, engine: o.engine, ..parts })
    }
}

/// The crop rectangle: black bars ("auto"), a ratio cut around the centre, or the custom "w:h:x:y".
fn crop_value(v: &EditView, probe: &Option<Probe>) -> String {
    let ratio = match v.crop_mode {
        0 => return "auto".into(),
        1 => 16.0 / 9.0,
        2 => 4.0 / 3.0,
        3 => 1.0,
        4 => 9.0 / 16.0,
        _ => return v.crop_custom.trim().to_string(),
    };
    let Some((w, h)) = probe
        .as_ref()
        .and_then(|p| p.video())
        .map(|s| (s.width as f64, s.height as f64))
        .filter(|(w, h)| *w > 0.0 && *h > 0.0)
    else {
        return ["16:9", "4:3", "1:1", "9:16"][(v.crop_mode - 1).clamp(0, 3) as usize].into();
    };
    let even = |x: f64| ((x / 2.0).floor() * 2.0) as u32;
    if w / h > ratio {
        let nw = even(h * ratio);
        format!("{nw}:{}:{}:0", even(h), even((w - nw as f64) / 2.0))
    } else {
        let nh = even(w / ratio);
        format!("{}:{nh}:0:{}", even(w), even((h - nh as f64) / 2.0))
    }
}

/// Everything that decides a file's options: copy or the chosen preset, then the steps on top.
fn compose_opts(base: Opts, mode: i32, class: Class, choice: &Choice, recipe: &Recipe, probe: &Option<Probe>) -> Opts {
    let mut o =
        if mode == 1 && !recipe.touches_picture() { copy_opts(base, class) } else { preset_opts(base, choice, probe) };
    recipe.apply(&mut o, probe);
    // "Copy" in the custom settings cannot crop, rotate or write text: picture steps turn it into a conversion.
    if o.copy_video && recipe.touches_picture() {
        o.copy_video = false;
    }
    // Copied audio cannot take sound steps: encode it then (the picture stays a copy).
    if o.acodec == "copy" && (o.volume_db.abs() > 0.01 || o.normalize || o.channels > 0 || o.edit.touches_sound()) {
        o.acodec = "auto".into();
    }
    o
}

/// Every step and action the palette and the wheel offer, with what this file can take.
fn step_defs(it: Option<&Item>) -> Vec<StepDef> {
    step_defs_in(it, 0)
}

/// `same` = how many files of this file's kind the list holds (Join needs 2).
fn step_defs_in(it: Option<&Item>, same: usize) -> Vec<StepDef> {
    let kind = it.map(|i| i.kind);
    let video = kind == Some(Kind::Video);
    let av = matches!(kind, Some(Kind::Video | Kind::Audio));
    let has_subs = it
        .and_then(|i| i.probe.as_ref())
        .is_some_and(|p| p.streams.iter().any(|s| s.kind == crate::probe::StreamKind::Subtitle));
    let has_audio = it.and_then(|i| i.probe.as_ref()).is_some_and(|p| p.audio_streams().next().is_some());
    let has_text_subs = it
        .and_then(|i| i.probe.as_ref())
        .is_some_and(|p| p.streams.iter().any(|s| s.kind == crate::probe::StreamKind::Subtitle && s.is_text_sub()));

    let d = |key: &str,
             family: i32,
             cs: &str,
             en: &str,
             hcs: &str,
             hen: &str,
             icon: &str,
             lossless: bool,
             ok: bool,
             why: &str| StepDef {
        key: key.into(),
        family,
        label: if crate::i18n::is_en() { en } else { cs }.into(),
        hint: if crate::i18n::is_en() { hen } else { hcs }.into(),
        icon: icon.into(),
        lossless,
        available: ok,
        reason: why.into(),
    };
    let need_video = tr!("Jen pro videa", "Videos only");
    let need_av = tr!("Jen pro video a zvuk", "Video and audio only");
    let image = kind == Some(Kind::Image);
    let vi = video || image;
    let need_vi = tr!("Jen pro videa a obrázky", "Videos and pictures only");
    let need_img = tr!("Jen pro obrázky", "Pictures only");
    let arch = matches!(kind, Some(Kind::Archive | Kind::Folder));
    let need_arch = tr!("Jen pro archivy a složky", "Archives and folders only");
    vec![
        d(
            "tracks",
            0,
            "Stopy",
            "Tracks",
            "Ponechat, zahodit, výchozí, jazyk",
            "Keep, drop, default, language",
            "\u{E1A8}",
            true,
            av,
            need_av,
        ),
        d(
            "audio",
            0,
            "Přidat nebo nahradit zvuk",
            "Add or replace sound",
            "Hudba, dabing, komentář ze souboru",
            "Music, dub, commentary from a file",
            "\u{E802}",
            true,
            video,
            need_video,
        ),
        d(
            "subs",
            0,
            "Přidat titulky",
            "Add subtitles",
            "SRT / ASS / VTT jako vypínatelné titulky",
            "SRT / ASS / VTT as switchable subtitles",
            "\u{E1A8}",
            true,
            video,
            need_video,
        ),
        d(
            "burn",
            0,
            "Vypálit titulky",
            "Burn in subtitles",
            "Natrvalo do obrazu, pro každý přehrávač",
            "Into the picture, for every player",
            "\u{E1A8}",
            false,
            video && has_subs,
            tr!("Soubor nemá titulky", "The file has no subtitles"),
        ),
        d(
            "trim",
            1,
            "Střih od–do",
            "Trim from-to",
            "Jen část souboru",
            "Only a part of the file",
            "\u{E6A2}",
            true,
            av,
            need_av,
        ),
        d(
            "cut",
            1,
            "Vystřihnout část",
            "Cut out a part",
            "Reklama, přeřeknutí, nuda uprostřed",
            "An ad, a slip, a dull bit in the middle",
            "\u{E6A2}",
            false,
            av,
            need_av,
        ),
        d(
            "speed",
            1,
            "Rychlost",
            "Speed",
            "Zrychlit / zpomalit, hlas zůstane",
            "Faster / slower, the voice stays",
            "\u{E2DE}",
            false,
            av,
            need_av,
        ),
        d(
            "fades",
            1,
            "Roztmívání a zatmívání",
            "Fade in and out",
            "Plynulý začátek a konec",
            "Smooth start and end",
            "\u{E472}",
            false,
            av,
            need_av,
        ),
        d(
            "delay",
            1,
            "Posun zvuku",
            "Audio offset",
            "Srovná zvuk s obrazem",
            "Lines the sound up with the picture",
            "\u{E802}",
            true,
            video,
            need_video,
        ),
        d(
            "split",
            1,
            "Rozdělit na části",
            "Split into parts",
            "Po minutách nebo kapitolách",
            "Every N minutes or by chapters",
            "\u{E24A}",
            true,
            av,
            need_av,
        ),
        d(
            "cfr",
            1,
            "Stálý počet snímků",
            "Steady frame rate",
            "Záznamy z mobilu do střihových programů",
            "Phone recordings for video editors",
            "\u{E792}",
            false,
            video,
            need_video,
        ),
        d(
            "rotate",
            2,
            "Otočit a zrcadlit",
            "Rotate and mirror",
            if image { "Fotka na výšku, zrcadlová selfie" } else { "I jen značkou, bez převodu" },
            if image { "Portrait photos, mirrored selfies" } else { "Also by the flag only, no re-encode" },
            "\u{EB44}",
            !image,
            vi,
            need_vi,
        ),
        d(
            "crop",
            2,
            "Ořez",
            "Crop",
            if image { "Okraje nebo poměr stran" } else { "Černé pruhy nebo poměr stran" },
            if image { "Borders or an aspect ratio" } else { "Black bars or an aspect ratio" },
            "\u{E09A}",
            false,
            vi,
            need_vi,
        ),
        d(
            "size",
            2,
            "Přesná velikost",
            "Exact size",
            "Na pixel: vejít se, vyplnit, doplnit",
            "To the pixel: fit, fill, pad",
            "\u{E09A}",
            false,
            image,
            need_img,
        ),
        d(
            "kb",
            2,
            "Zmenšit na KB",
            "Shrink to KB",
            "Pod limit formuláře nebo e-mailu",
            "Under an upload or e-mail limit",
            "\u{E2CA}",
            false,
            image,
            need_img,
        ),
        d(
            "colour",
            2,
            "Jas, kontrast, sytost",
            "Brightness, contrast, saturation",
            "Rychlá úprava barev",
            "A quick colour fix",
            "\u{E472}",
            false,
            vi,
            need_vi,
        ),
        d(
            "text",
            2,
            "Text v obraze",
            "Text on the picture",
            "Název, datum, vodoznak",
            "Title, date, watermark",
            "\u{E23A}",
            false,
            vi,
            need_vi,
        ),
        d(
            "hdr",
            2,
            "HDR → SDR",
            "HDR → SDR",
            "Aby HDR nebylo vybledlé",
            "So HDR does not look washed out",
            "\u{E6A2}",
            false,
            video,
            need_video,
        ),
        d(
            "stabilize",
            2,
            "Stabilizovat",
            "Stabilise",
            "Roztřesený záznam z ruky",
            "Shaky hand-held footage",
            "\u{E792}",
            false,
            video,
            need_video,
        ),
        d(
            "deinterlace",
            2,
            "Odstranit prokládání (hřebínky)",
            "Deinterlace (comb lines)",
            "Staré záznamy z TV a kamer",
            "Old TV and camcorder recordings",
            "\u{E792}",
            false,
            video,
            need_video,
        ),
        d(
            "denoise",
            2,
            "Odšumit",
            "Denoise",
            "Šum ze slabého světla",
            "Low-light noise",
            "\u{E2CA}",
            false,
            video,
            need_video,
        ),
        d(
            "volume",
            3,
            "Hlasitost",
            "Volume",
            "Zesílit, zeslabit, vyrovnat",
            "Louder, quieter, normalise",
            "\u{E802}",
            true,
            av,
            need_av,
        ),
        d(
            "mute",
            3,
            "Ztlumit (bez zvuku)",
            "Mute (no sound)",
            "Video bez zvukové stopy",
            "The video without sound",
            "\u{E802}",
            true,
            video && has_audio,
            need_video,
        ),
        d(
            "channels",
            3,
            "Mono / stereo",
            "Mono / stereo",
            "Z 5.1 stereo, z mono stereo",
            "5.1 to stereo, mono to stereo",
            "\u{E802}",
            true,
            av,
            need_av,
        ),
        d(
            "silence",
            3,
            "Vyhodit ticho",
            "Remove silence",
            "Pauzy z přednášek a poznámek",
            "Pauses in talks and voice memos",
            "\u{E802}",
            true,
            av,
            need_av,
        ),
        d(
            "x-audio",
            4,
            "Vytáhnout zvuk",
            "Extract the sound",
            "Zvuková stopa beze ztráty do souboru",
            "The sound track losslessly to a file",
            "\u{E20C}",
            true,
            video && has_audio,
            need_video,
        ),
        d(
            "x-subs",
            4,
            "Vytáhnout titulky",
            "Extract subtitles",
            "Titulky do SRT",
            "Subtitles to SRT",
            "\u{E20C}",
            true,
            video && has_text_subs,
            if has_subs {
                tr!(
                    "Titulky jsou obrázkové (Blu-ray / DVD) – do SRT nejdou",
                    "The subtitles are pictures (Blu-ray / DVD) - they cannot become SRT"
                )
            } else {
                tr!("Soubor nemá titulky", "The file has no subtitles")
            },
        ),
        d(
            "x-frames",
            4,
            "Snímky z videa",
            "Stills from the video",
            "Asi 30 obrázků rovnoměrně z celého videa",
            "About 30 pictures spread over the whole video",
            "\u{E20C}",
            true,
            video,
            need_video,
        ),
        d(
            "x-sheet",
            4,
            "Přehled náhledů",
            "Overview sheet",
            "16 náhledů v jednom obrázku",
            "16 previews in one picture",
            "\u{E20C}",
            true,
            video,
            need_video,
        ),
        d(
            "x-join",
            4,
            "Spojit soubory v seznamu",
            "Join the files in the list",
            "Všechny stejného druhu, v pořadí seznamu; stejný kodek, bez převodu",
            "All of this kind, in list order; same codec, no re-encode",
            "\u{E24A}",
            true,
            av && (same == 0 || same >= 2),
            if av {
                tr!(
                    "Na spojení musí být v seznamu aspoň 2 takové soubory",
                    "Joining needs at least 2 such files in the list"
                )
            } else {
                need_av
            },
        ),
        d(
            "password",
            4,
            "Heslo archivu",
            "Archive password",
            "ZIP a 7z s AES; otevře i zamčený",
            "ZIP and 7z with AES; opens locked ones too",
            "\u{E5D4}",
            true,
            arch,
            need_arch,
        ),
        d(
            "volumes",
            4,
            "Rozdělit na svazky",
            "Split into volumes",
            "Díly po N MB (.001, .002…)",
            "Parts of N MB (.001, .002…)",
            "\u{E24A}",
            true,
            arch,
            need_arch,
        ),
        d(
            "x-test",
            4,
            "Otestovat archiv",
            "Test the archive",
            "Zkontroluje, že nic není poškozené",
            "Checks that nothing is damaged",
            "\u{E5D4}",
            true,
            kind == Some(Kind::Archive),
            tr!("Jen pro archivy", "Archives only"),
        ),
        d(
            "repair",
            4,
            "Opravit soubor",
            "Repair the file",
            "Nejde přehrát, nemá délku, nejde posouvat",
            "Does not play, no length, cannot seek",
            "\u{E5D4}",
            true,
            av,
            need_av,
        ),
        d(
            "meta",
            5,
            "Název a popis",
            "Title and comment",
            "Metadata souboru",
            "File metadata",
            "\u{E2CE}",
            true,
            av,
            need_av,
        ),
        d(
            "chapters",
            5,
            "Odebrat kapitoly",
            "Remove chapters",
            "Bez kapitolových značek",
            "Without chapter marks",
            "\u{E2CE}",
            true,
            av,
            need_av,
        ),
        d(
            "tags",
            5,
            "Interpret, album, obal",
            "Artist, album, cover",
            "Hudební tagy a obrázek alba",
            "Music tags and the album picture",
            "\u{E2CE}",
            true,
            av,
            need_av,
        ),
        d(
            "nogps",
            5,
            "Bez polohy",
            "Remove location",
            "GPS z fotek a videí, zbytek zůstane",
            "GPS from photos and videos, the rest stays",
            "\u{E2CE}",
            true,
            vi,
            need_vi,
        ),
    ]
    .into_iter()
    .map(|mut d| {
        // The target decides too: sound targets drop the picture, GIFs and stills take only a time cut, and
        // fit-to-size runs its own encode (trim, volume and its own choices only).
        if let (Some(it), true) = (it, d.available && !d.key.starts_with("x-")) {
            let class = it.targets.get(it.sel).map(|f| f.class);
            let k = d.key.as_str();
            let picture =
                PICTURE_KEYS.contains(&k) || matches!(k, "rotate" | "subs" | "tracks" | "audio" | "mute" | "nogps");
            let (ok, why) = match class {
                Some(Class::Audio) if picture => {
                    (false, tr!("Cíl je jen zvuk – obraz se neuloží", "The target is sound only - there is no picture"))
                }
                Some(Class::AnimImage | Class::FrameImage) if k != "trim" => {
                    (false, tr!("U GIFu a snímků jde jen střih", "GIFs and stills take only a trim"))
                }
                Some(Class::Video)
                    if is_fit(&it.choice)
                        && !matches!(k, "trim" | "volume" | "meta" | "chapters" | "nogps" | "tags" | "split") =>
                {
                    (
                        false,
                        tr!(
                            "Nejde s „Vejít se do velikosti“ – to kóduje po svém",
                            "Not with Fit into a size - it runs its own encode"
                        ),
                    )
                }
                _ => (true, ""),
            };
            if !ok {
                d.available = false;
                d.reason = why.into();
            }
        }
        d
    })
    .collect()
}

impl State {
    /// The steps for the selected file, knowing the rest of the list (Join needs a second file of its kind).
    fn step_list(&self) -> Vec<StepDef> {
        let it = self.items.get(self.selected);
        let same = it.map(|i| self.items.iter().filter(|x| x.kind == i.kind).count()).unwrap_or(0);
        step_defs_in(it, same)
    }
}

/// Fit into a size is on for this file (the tile, or the custom "To a size" mode).
fn is_fit(c: &Choice) -> bool {
    c.preset == 2 || (c.preset == 4 && c.custom.quality_mode == 3 && c.custom.vcodec != 4)
}

/// One hint from the file itself (key, text), unless that step is already on.
fn suggestion(it: &Item) -> Option<(String, String)> {
    let p = it.probe.as_ref()?;
    let v = p.video();
    let s = |k: &str, cs: &str, en: &str| {
        (!it.recipe.has(k)).then(|| (k.to_string(), if crate::i18n::is_en() { en } else { cs }.to_string()))
    };
    if v.is_some_and(|v| !v.hdr.is_empty()) && it.targets.get(it.sel).is_some_and(|f| f.class == Class::Video) {
        return s(
            "hdr",
            "Video je v HDR – převést na SDR, aby nebylo vybledlé?",
            "The video is HDR - convert to SDR so it does not look washed out?",
        );
    }
    if p.audio_streams().count() > 1 {
        return s(
            "tracks",
            "Má víc zvukových stop – vybrat, které nechat?",
            "It has several audio tracks - choose which to keep?",
        );
    }
    None
}

impl State {
    /// The selected file's steps into the editor.
    fn load_steps(&self) {
        let (Some(ui), Some(it)) = (self.ui(), self.items.get(self.selected)) else { return };
        let mut v = it.recipe.view.clone();
        v.sub_count = it
            .probe
            .as_ref()
            .map(|p| p.streams.iter().filter(|s| s.kind == crate::probe::StreamKind::Subtitle).count() as i32)
            .unwrap_or(0);
        v.image = it.kind == Kind::Image;
        ui.set_edit_view(v);
        let key = ui.get_step_key().to_string();
        if !it.recipe.has(&key) {
            ui.set_step_key(SharedString::new());
            ui.set_step_title(SharedString::new());
            if ui.get_insp_tab() == 2 {
                ui.set_insp_tab(0);
            }
        }
    }

    fn open_step(&self, key: &str) {
        let Some(ui) = self.ui() else { return };
        let title = step_defs(None).into_iter().find(|d| d.key == key).map(|d| d.label).unwrap_or_default();
        ui.set_step_key(key.into());
        ui.set_step_title(title);
        ui.set_insp_tab(2);
        ui.set_insp_open(true);
    }

    fn add_step(&mut self, key: &str) {
        // A saved recipe: its steps and values replace the file's recipe.
        if let Some(n) = key.strip_prefix("r:").and_then(|n| n.parse::<usize>().ok()) {
            let Some(r) = self.prefs.recipes.get(n).cloned() else { return };
            let i = self.selected;
            if let Some(it) = self.items.get_mut(i) {
                if matches!(it.state, St::Running(_)) {
                    return;
                }
                // Only the steps this file can take (a video recipe on a photo keeps the picture steps).
                let ok: Vec<String> =
                    step_defs(Some(it)).into_iter().filter(|d| d.available).map(|d| d.key.to_string()).collect();
                let steps = r.steps.iter().filter(|k| ok.contains(k)).cloned().collect();
                it.recipe = Recipe { view: view_from_json(&r.view), steps, tracks: Vec::new() };
                if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
                    it.state = St::Ready;
                }
            }
            self.load_steps();
            self.load_tracks();
            self.refresh(i);
            return;
        }
        // Steps this file cannot take are refused (the palette and the wheel grey them out already).
        if !self.step_list().iter().any(|d| d.key == key && d.available) {
            return;
        }
        if !key.starts_with("x-") {
            self.last_step = Some(key.to_string());
        }
        if let Some(ui) = self.ui() {
            let label =
                step_defs(None).into_iter().find(|d| d.key == key).map(|d| d.label.to_string()).unwrap_or_default();
            ui.set_wheel_last(trf!("Naposledy: {} (Enter)", "Last: {} (Enter)", label).into());
        }
        let i = self.selected;
        let ui = self.ui();
        let Some(it) = self.items.get_mut(i) else { return };
        if matches!(it.state, St::Running(_)) {
            return;
        }
        match key {
            // Actions, not steps: switch the target and copy.
            "x-audio" => {
                if let Some(a) = it.probe.as_ref().and_then(|p| p.audio_streams().next()) {
                    let ext = crate::trackops::track_ext(a, false);
                    if let Some(k) = it
                        .targets
                        .iter()
                        .position(|t| t.ext == ext)
                        .or_else(|| it.targets.iter().position(|t| t.ext == "mka"))
                    {
                        it.sel = k;
                        it.mode = 1;
                    }
                }
            }
            "x-join" => {
                // The files of the list that can be joined with this one (same codec and size), in list order; the result
                // joins the list.
                let sig = |p: &Option<Probe>| {
                    p.as_ref().map(|p| {
                        let v = p.video().map(|v| format!("{}:{}x{}", v.codec, v.width, v.height)).unwrap_or_default();
                        let a = p
                            .audio_streams()
                            .next()
                            .map(|a| format!("{}:{}", a.codec, a.sample_rate))
                            .unwrap_or_default();
                        format!("{v}|{a}")
                    })
                };
                let (kind, mine) = (it.kind, sig(&it.probe));
                let files: Vec<PathBuf> = self
                    .items
                    .iter()
                    .filter(|x| x.kind == kind && mine.is_some() && sig(&x.probe) == mine)
                    .map(|x| x.path.clone())
                    .collect();
                if files.len() < 2 {
                    self.set_note(
                        tr!(
                            "V seznamu není další soubor se stejným kodekem a rozlišením – není co spojit.",
                            "No other file in the list has the same codec and size - nothing to join."
                        )
                        .into(),
                        None,
                    );
                    return;
                }
                let out_dir = self
                    .out_dir
                    .clone()
                    .unwrap_or_else(|| files[0].parent().map(Path::to_path_buf).unwrap_or_default());
                if let (Some(tools), Some(si)) = (self.tools.clone(), self.si.clone()) {
                    let msg = trf!("Spojuji {} souborů…", "Joining {} files…", files.len());
                    later(move |s| s.set_note(msg, None));
                    let sh = self.bg_start();
                    std::thread::spawn(move || {
                        let ctx = JobCtx { shared: sh.clone(), si, tools };
                        let r = crate::edits::join(&ctx, &files, &out_dir);
                        later(move |s| {
                            s.bg_end(&sh);
                            match r {
                                Ok(o) => {
                                    let n = s.items.len();
                                    s.add_paths(o.outputs.clone());
                                    s.select(n.min(s.items.len().saturating_sub(1)));
                                    s.set_note(
                                        trf!("Spojeno: {}", "Joined: {}", o.outputs[0].display()),
                                        Some(o.outputs[0].clone()),
                                    );
                                }
                                Err(e) => s.set_note(e, None),
                            }
                        });
                    });
                }
                return;
            }
            "x-test" => {
                let (file, ext) = (it.path.clone(), it.in_ext.clone());
                let pw = if it.recipe.has("password") { it.recipe.view.arc_pw.to_string() } else { String::new() };
                let had_pw = !pw.is_empty();
                if let (Some(tools), Some(si)) = (self.tools.clone(), self.si.clone()) {
                    later(|s| s.set_note(tr!("Testuji archiv…", "Testing the archive…").into(), None));
                    let sh = self.bg_start();
                    std::thread::spawn(move || {
                        let ctx = JobCtx { shared: sh.clone(), si, tools };
                        let r = crate::archive::test(&ctx, &file, &ext, &pw);
                        later(move |s| {
                            s.bg_end(&sh);
                            let text = match r {
                                Ok((n, b)) => trf!(
                                    "Archiv je v pořádku: {} souborů, {} rozbaleno.",
                                    "The archive is fine: {} files, {} unpacked.",
                                    n,
                                    fmt_bytes(b)
                                ),
                                Err(e) if had_pw => trf!(
                                    "Archiv je poškozený nebo heslo nesedí: {}",
                                    "The archive is damaged or the password is wrong: {}",
                                    e
                                ),
                                Err(e) => trf!(
                                    "Archiv je poškozený, nebo je zamčený (přidej krok Heslo archivu): {}",
                                    "The archive is damaged, or locked (add the Archive password step): {}",
                                    e
                                ),
                            };
                            s.set_note(text, None);
                        });
                    });
                }
                return;
            }
            "x-frames" | "x-sheet" => {
                let file = it.path.clone();
                let out_dir =
                    self.out_dir.clone().unwrap_or_else(|| file.parent().map(Path::to_path_buf).unwrap_or_default());
                let sheet = key == "x-sheet";
                if let (Some(tools), Some(si)) = (self.tools.clone(), self.si.clone()) {
                    let msg = if sheet {
                        tr!("Skládám přehled náhledů…", "Making the overview sheet…")
                    } else {
                        tr!("Ukládám snímky…", "Saving the stills…")
                    }
                    .to_string();
                    later(move |s| s.set_note(msg, None));
                    let sh = self.bg_start();
                    std::thread::spawn(move || {
                        let ctx = JobCtx { shared: sh.clone(), si, tools };
                        let r = if sheet {
                            crate::edits::contact_sheet(&ctx, &file, &out_dir)
                        } else {
                            crate::edits::frames(&ctx, &file, 0.0, &out_dir)
                        };
                        later(move |s| {
                            s.bg_end(&sh);
                            match r {
                                Ok(o) => s.set_note(
                                    trf!("Hotovo: {} ({})", "Done: {} ({})", o.outputs[0].display(), o.detail),
                                    Some(o.outputs[0].clone()),
                                ),
                                Err(e) if e == CANCELLED => s.set_note(tr!("Zastaveno", "Stopped").into(), None),
                                Err(e) => s.set_note(e, None),
                            }
                        });
                    });
                }
                return;
            }
            "x-subs" => {
                if let Some(k) = it.targets.iter().position(|t| t.ext == "srt") {
                    it.sel = k;
                }
            }
            "tracks" => {
                init_tracks(it);
                if !it.recipe.has("tracks") {
                    it.recipe.steps.push("tracks".into());
                }
                if let Some(ui) = &ui {
                    ui.set_insp_tab(1);
                    ui.set_insp_open(true);
                }
            }
            k => {
                if !it.recipe.has(k) {
                    it.recipe.steps.push(k.to_string());
                }
                let v = &mut it.recipe.view;
                // A useful starting value, so the step does something right away.
                match k {
                    "volume" if v.volume_db == 0.0 && !v.normalize => v.volume_db = 3.0,
                    "speed" if (v.speed - 1.0).abs() < 0.001 => v.speed = 1.5,
                    "fades" if v.fade_in == 0.0 && v.fade_out == 0.0 => {
                        v.fade_in = 1.0;
                        v.fade_out = 1.0;
                    }
                    "delay" if v.delay_ms == 0 => v.delay_ms = 200,
                    "size" if v.img_w.is_empty() && v.img_h.is_empty() => {
                        v.img_w = "1920".into();
                        v.img_h = "1080".into();
                    }
                    "volumes" => {
                        if v.volumes_mb.is_empty() {
                            v.volumes_mb = "100".into();
                        }
                        // Volumes need an archive as the result, not a folder.
                        if it.targets.get(it.sel).is_some_and(|f| f.extra == "extract") {
                            if let Some(k) = it
                                .targets
                                .iter()
                                .position(|f| f.ext == "7z")
                                .or_else(|| it.targets.iter().position(|f| f.ext == "zip"))
                            {
                                it.sel = k;
                            }
                        }
                    }
                    "split" => {
                        // A CUE sheet next to the file (same name) is used right away.
                        let cue = it.path.with_extension("cue");
                        if v.split_cue.is_empty() && cue.is_file() {
                            v.split_cue = cue.to_string_lossy().to_string().into();
                            v.split_mode = 3;
                        }
                    }
                    "kb" => {
                        if v.target_kb.is_empty() {
                            v.target_kb = "500".into();
                        }
                        // Only JPEG and WebP can aim at a size: switch to JPG when the target is something else.
                        if !it.targets.get(it.sel).is_some_and(|f| matches!(f.ext.as_str(), "jpg" | "jpeg" | "webp")) {
                            if let Some(k) = it.targets.iter().position(|f| f.ext == "jpg") {
                                it.sel = k;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
            it.state = St::Ready;
        }
        self.load_steps();
        self.load_quality();
        self.load_tracks();
        self.refresh(i);
        if !key.starts_with("x-") && key != "tracks" {
            self.open_step(key);
        }
    }

    fn remove_step(&mut self, key: &str) {
        let i = self.selected;
        if let Some(it) = self.items.get_mut(i) {
            if matches!(it.state, St::Running(_)) {
                return;
            }
            it.recipe.steps.retain(|k| k != key);
            if key == "tracks" {
                it.recipe.tracks.clear();
            }
            if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
                it.state = St::Ready;
            }
        }
        self.load_steps();
        self.load_tracks();
        self.load_quality();
        self.refresh(i);
    }

    /// An editor value changed: it belongs to the selected file (the editor is not reloaded, so typing stays smooth).
    fn edit_changed(&mut self) {
        let Some(ui) = self.ui() else { return };
        let i = self.selected;
        let Some(it) = self.items.get_mut(i) else { return };
        let mut v = ui.get_edit_view();
        v.sub_count = 0;
        v.image = false;
        if v == it.recipe.view || matches!(it.state, St::Running(_)) {
            return;
        }
        it.recipe.view = v;
        if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
            it.state = St::Ready;
        }
        self.refresh(i);
    }

    fn filter_steps(&self, q: &str) {
        let Some(ui) = self.ui() else { return };
        let q = q.trim().to_lowercase();
        let mut list: Vec<StepDef> = self
            .step_list()
            .into_iter()
            .filter(|d| {
                q.is_empty()
                    || d.label.to_lowercase().contains(&q)
                    || d.hint.to_lowercase().contains(&q)
                    || d.key.contains(&q)
            })
            .collect();
        for (n, r) in self.prefs.recipes.iter().enumerate() {
            if q.is_empty() || r.name.to_lowercase().contains(&q) {
                list.push(StepDef {
                    key: format!("r:{n}").into(),
                    family: 6,
                    label: r.name.clone().into(),
                    hint: tr!(
                        "Uložený recept – použije se na vybraný soubor",
                        "Saved recipe - applied to the selected file"
                    )
                    .into(),
                    icon: "\u{E5D4}".into(),
                    lossless: !r.steps.iter().any(|k| PICTURE_KEYS.contains(&k.as_str())),
                    available: true,
                    reason: SharedString::new(),
                });
            }
        }
        // What this file can take first, by family; the rest in one group at the end ("for other files").
        for d in list.iter_mut().filter(|d| !d.available) {
            d.family = 7;
        }
        list.sort_by_key(|d| d.family);
        ui.set_palette_steps(ModelRc::from(Rc::new(VecModel::from(list))));
    }
}

fn wire_steps(ui: &MainWindow) {
    ui.on_add_step(|| {
        with(|s| {
            if let Some(ui) = s.ui() {
                ui.set_palette_query(SharedString::new());
                s.filter_steps("");
                ui.set_palette_open(true);
            }
        });
    });
    ui.on_filter_steps(|q| {
        with(|s| s.filter_steps(&q));
    });
    ui.on_palette_pick(|k| {
        with(|s| {
            if let Some(ui) = s.ui() {
                ui.set_palette_open(false);
            }
            s.add_step(&k);
        });
    });
    ui.on_edit_step(|k| {
        with(|s| s.open_step(&k));
    });
    ui.on_remove_step(|k| {
        with(|s| s.remove_step(&k));
    });
    ui.on_edit_changed(|| {
        with(|s| s.edit_changed());
    });
    ui.on_accept_suggestion(|k| {
        with(|s| s.add_step(&k));
    });
    ui.on_dismiss_suggestion(|| {});
    ui.on_track_keep(|row, v| {
        with(|s| s.edit_track(row as usize, true, |t| t.keep = v));
    });
    ui.on_track_default(|row| {
        with(|s| {
            let i = s.selected;
            let Some(it) = s.items.get_mut(i) else { return };
            init_tracks(it);
            let kind_of = |idx: usize, it: &Item| {
                it.probe.as_ref().and_then(|p| p.streams.iter().find(|x| x.index == idx)).map(|x| x.kind)
            };
            let Some(target) = it.recipe.tracks.get(row as usize).map(|t| t.index) else { return };
            let k = kind_of(target, it);
            let others: Vec<usize> =
                it.recipe.tracks.iter().map(|t| t.index).filter(|ix| kind_of(*ix, it) == k).collect();
            for t in it.recipe.tracks.iter_mut() {
                if others.contains(&t.index) {
                    t.default = t.index == target;
                }
            }
            s.edit_track(row as usize, true, |_| {});
        });
    });
    ui.on_track_lang(|row, v| {
        with(|s| s.edit_track(row as usize, false, |t| t.lang = v.to_string()));
    });
    ui.on_track_title(|row, v| {
        with(|s| s.edit_track(row as usize, false, |t| t.title = v.to_string()));
    });
    ui.on_tracks_quick(|m| {
        with(|s| {
            let i = s.selected;
            let Some(it) = s.items.get_mut(i) else { return };
            init_tracks(it);
            let Some(p) = it.probe.clone() else { return };
            let kind = |ix: usize| p.streams.iter().find(|x| x.index == ix).map(|x| x.kind);
            let first_audio = p.audio_streams().next().map(|a| a.index);
            for t in it.recipe.tracks.iter_mut() {
                match m.as_str() {
                    "all" => t.keep = true,
                    "first-audio" if kind(t.index) == Some(crate::probe::StreamKind::Audio) => {
                        t.keep = Some(t.index) == first_audio
                    }
                    "no-subs" if kind(t.index) == Some(crate::probe::StreamKind::Subtitle) => t.keep = false,
                    _ => {}
                }
            }
            s.edit_track(0, true, |_| {});
        });
    });
    ui.on_tour_done(|| {
        with(|s| {
            s.prefs.tour_done = true;
            s.prefs.save();
        });
    });
    ui.on_apply_to_all(|| {
        with(|s| {
            let Some(src) = s.items.get(s.selected) else { return };
            let (kind, recipe, mode) = (src.kind, src.recipe.clone(), src.mode);
            for i in 0..s.items.len() {
                let it = &mut s.items[i];
                if it.kind == kind && !matches!(it.state, St::Running(_)) {
                    it.recipe = Recipe { tracks: Vec::new(), ..recipe.clone() };
                    it.recipe.steps.retain(|k| k != "tracks"); // track indexes belong to one file
                                                               // Only what this file can take; a CUE sheet belongs to its own album (the file's own one, if any).
                    let ok: Vec<String> =
                        step_defs(Some(it)).into_iter().filter(|d| d.available).map(|d| d.key.to_string()).collect();
                    it.recipe.steps.retain(|k| ok.contains(k));
                    let cue = it.path.with_extension("cue");
                    it.recipe.view.split_cue =
                        if cue.is_file() { cue.to_string_lossy().to_string().into() } else { SharedString::new() };
                    it.mode = if can_copy(it).0 { mode } else { 0 };
                    if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
                        it.state = St::Ready;
                    }
                }
            }
            s.refresh_all();
        });
    });
    ui.on_save_recipe(|| {
        with(|s| {
            let Some(it) = s.items.get(s.selected) else { return };
            let base = it.recipe.chips().iter().map(|c| c.label.to_string()).collect::<Vec<_>>().join(" · ");
            let steps: Vec<String> = it.recipe.steps.iter().filter(|k| *k != "tracks").cloned().collect();
            let view = view_to_json(&it.recipe.view);
            // The same recipe again replaces itself; a different one with the same label ("Title and comment") gets
            // a number instead of overwriting the first.
            s.prefs.recipes.retain(|r| !(r.steps == steps && r.view == view));
            let mut name = base.clone();
            let mut n = 2;
            while s.prefs.recipes.iter().any(|r| r.name == name) {
                name = format!("{base} ({n})");
                n += 1;
            }
            let saved = SavedRecipe { name: name.clone(), steps, view };
            s.prefs.recipes.push(saved);
            s.prefs.save();
            if let Some(ui) = s.ui() {
                let _ = ui;
                s.set_note(
                    trf!(
                        "Recept uložen – najdeš ho v paletě (Ctrl+K): {}",
                        "Recipe saved - find it in the palette (Ctrl+K): {}",
                        name
                    ),
                    None,
                );
            }
        });
    });
    ui.on_remove_recipe(|k| {
        with(|s| {
            if let Some(n) = k.strip_prefix("r:").and_then(|n| n.parse::<usize>().ok()) {
                if n < s.prefs.recipes.len() {
                    s.prefs.recipes.remove(n);
                    s.prefs.save();
                }
            }
            let q = s.ui().map(|u| u.get_palette_query().to_string()).unwrap_or_default();
            s.filter_steps(&q);
        });
    });
    ui.on_wheel_family(|f| {
        with(|s| {
            let Some(ui) = s.ui() else { return };
            let mut items: Vec<StepDef> = s.step_list().into_iter().filter(|d| d.family == f).collect();
            items.sort_by_key(|d| !d.available);
            items.truncate(8);
            ui.set_wheel_items(ModelRc::from(Rc::new(VecModel::from(items))));
        });
    });
    ui.on_wheel_repeat(|| {
        with(|s| {
            if let Some(k) = s.last_step.clone() {
                s.add_step(&k);
            }
        });
    });
    ui.on_pick_step_file(|kind| {
        let (title, exts): (&str, &[&str]) = if kind == "subs" {
            (tr!("Vyber titulky", "Choose subtitles"), &["srt", "ass", "ssa", "vtt"])
        } else if kind == "cover" {
            (tr!("Vyber obal", "Choose a cover"), &["jpg", "jpeg", "png", "webp", "bmp"])
        } else if kind == "cue" {
            (tr!("Vyber CUE soubor", "Choose a CUE sheet"), &["cue"])
        } else {
            (
                tr!("Vyber zvukový soubor", "Choose an audio file"),
                &["mp3", "m4a", "aac", "wav", "flac", "opus", "ogg", "wma", "ac3"],
            )
        };
        if let Some(path) = rfd::FileDialog::new().set_title(title).add_filter(title, exts).pick_file() {
            with(|s| {
                let Some(ui) = s.ui() else { return };
                let mut v = ui.get_edit_view();
                if kind == "subs" {
                    v.add_subs = path.to_string_lossy().to_string().into();
                } else if kind == "cover" {
                    v.cover = path.to_string_lossy().to_string().into();
                } else if kind == "cue" {
                    v.split_cue = path.to_string_lossy().to_string().into();
                } else {
                    v.add_audio = path.to_string_lossy().to_string().into();
                }
                ui.set_edit_view(v);
            });
        }
    });
}

// ---------------------------------------------------------------- track table

/// The track list of a file from its probe (keep everything, defaults and labels as they are).
fn init_tracks(it: &mut Item) {
    if it.recipe.tracks.is_empty() {
        if let Some(p) = &it.probe {
            it.recipe.tracks = probe_tracks(p);
        }
    }
}

fn probe_tracks(p: &Probe) -> Vec<crate::edits::TrackEdit> {
    use crate::probe::StreamKind as K;
    p.streams
        .iter()
        .filter(|s| matches!(s.kind, K::Video | K::Audio | K::Subtitle) && !s.attached_pic)
        .map(|s| crate::edits::TrackEdit {
            index: s.index,
            keep: true,
            default: s.default,
            lang: s.lang.clone(),
            title: s.title.clone(),
        })
        .collect()
}

/// The rows of the track table, with a note where a track cannot go into the chosen container.
fn track_rows(it: &Item) -> Vec<TrackRow> {
    use crate::probe::StreamKind as K;
    let Some(p) = &it.probe else { return Vec::new() };
    let ext = it.targets.get(it.sel).map(|f| f.ext.clone()).unwrap_or_default();
    let list = if it.recipe.tracks.is_empty() { probe_tracks(p) } else { it.recipe.tracks.clone() };
    let keep = |ix: usize| list.iter().find(|t| t.index == ix).map(|t| t.keep).unwrap_or(true);
    let skips = crate::trackops::plan(&p.streams, &|ix| keep(ix), &ext);
    let sizes = p.stream_sizes();
    list.iter()
        .filter_map(|t| {
            let pos = p.streams.iter().position(|s| s.index == t.index)?;
            let st = &p.streams[pos];
            let kind = match st.kind {
                K::Video => 0,
                K::Audio => 1,
                _ => 2,
            };
            let note = skips.get(pos).cloned().flatten().map(|sk| sk.label(st, &ext)).unwrap_or_default();
            let size = crate::probe::size_label(sizes.get(pos).copied().flatten());
            let headline = if size.is_empty() { st.headline() } else { format!("{} · {size}", st.headline()) };
            Some(TrackRow {
                index: t.index as i32,
                kind,
                headline: headline.into(),
                lang: t.lang.clone().into(),
                title: t.title.clone().into(),
                keep: t.keep,
                default: t.default,
                note: note.into(),
            })
        })
        .collect()
}

impl State {
    fn load_tracks(&self) {
        let (Some(ui), Some(it)) = (self.ui(), self.items.get(self.selected)) else { return };
        let rows = track_rows(it);
        ui.set_has_tracks(rows.len() > 1 || rows.iter().any(|r| r.kind == 2));
        ui.set_track_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
    }

    /// One change in the track table: turns the "Tracks" step on. `reload` redraws the table (not while typing).
    fn edit_track(&mut self, row: usize, reload: bool, f: impl FnOnce(&mut crate::edits::TrackEdit)) {
        let i = self.selected;
        let Some(it) = self.items.get_mut(i) else { return };
        if matches!(it.state, St::Running(_)) {
            return;
        }
        init_tracks(it);
        if let Some(t) = it.recipe.tracks.get_mut(row) {
            f(t);
        }
        if !it.recipe.has("tracks") {
            it.recipe.steps.push("tracks".into());
        }
        if matches!(it.state, St::Done(..) | St::Failed(_) | St::Cancelled) {
            it.state = St::Ready;
        }
        if reload {
            self.load_tracks();
        }
        self.refresh(i);
    }
}

// ---------------------------------------------------------------- saved recipes, command view

macro_rules! view_fields {
    ($m:ident) => {
        $m!(volume_db: f32, normalize: bool, delay_ms: i32, channels: i32, trim_from: s, trim_to: s, speed: f32, fade_in: f32, fade_out: f32,
            rotate: i32, hflip: bool, vflip: bool, rotate_tag: bool, crop_mode: i32, crop_custom: s, brightness: i32, contrast: i32,
            saturation: i32, denoise: i32, text: s, text_pos: i32, add_audio: s, replace_audio: bool, add_subs: s, title: s, comment: s,
            date: s, split_min: s, split_mode: i32, split_cue: s, volumes_mb: s, burn_si: i32, cut_from: s, cut_to: s, artist: s, album: s, track_no: s,
            cover: s, img_w: s, img_h: s, img_fit: i32, target_kb: s)
    };
}

/// Editor values as JSON (saved recipes).
fn view_to_json(v: &EditView) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    macro_rules! put {
        ($($f:ident: $t:tt),*) => { $( m.insert(stringify!($f).into(), put!(@v v.$f, $t)); )* };
        (@v $e:expr, s) => { serde_json::Value::from($e.to_string()) };
        (@v $e:expr, $t:tt) => { serde_json::Value::from($e) };
    }
    view_fields!(put);
    serde_json::Value::Object(m)
}

/// Editor values from JSON; missing fields keep the defaults of a new recipe.
fn view_from_json(j: &serde_json::Value) -> EditView {
    let mut v = Recipe::default().view;
    macro_rules! get {
        ($($f:ident: $t:tt),*) => { $( if let Some(x) = j.get(stringify!($f)) { get!(@set v.$f, x, $t); } )* };
        (@set $dst:expr, $x:ident, s) => { if let Some(y) = $x.as_str() { $dst = y.into(); } };
        (@set $dst:expr, $x:ident, bool) => { if let Some(y) = $x.as_bool() { $dst = y; } };
        (@set $dst:expr, $x:ident, i32) => { if let Some(y) = $x.as_i64() { $dst = y as i32; } };
        (@set $dst:expr, $x:ident, f32) => { if let Some(y) = $x.as_f64() { $dst = y as f32; } };
    }
    view_fields!(get);
    v
}

impl State {
    /// The ffmpeg command line for a file as it is set up now.
    fn command_for(&self, it: &Item) -> String {
        let (Some(si), Some(fmt)) = (self.si.as_ref(), it.targets.get(it.sel)) else { return String::new() };
        if !matches!(fmt.class, Class::Video | Class::Audio | Class::AnimImage | Class::FrameImage | Class::Subtitle) {
            return String::new();
        }
        let out_dir =
            self.out_dir.clone().unwrap_or_else(|| it.path.parent().map(Path::to_path_buf).unwrap_or_default());
        let mode = if can_copy(it).0 && !it.recipe.touches_picture() { it.mode } else { 0 };
        let opts = compose_opts(self.base_opts(), mode, fmt.class, &it.choice, &it.recipe, &it.probe);
        let job = ConvertJob {
            input: it.path.clone(),
            in_ext: it.in_ext.clone(),
            kind: it.kind,
            fmt: fmt.clone(),
            opts,
            out_dir,
        };
        crate::ffmpeg::command_line(si, &job, &it.probe)
    }
}
