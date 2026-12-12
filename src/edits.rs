//! Edit steps of the 3.0 UI (the "recipe" on a file card): volume, tracks, trim helpers, rotate, crop, speed, fades,
//! colour, HDR -> SDR, text, extra inputs, metadata, repair - plus the multi-file operations split and join.
//!
//! Steps are plain values in `Opts::edit`; the ffmpeg command builder asks this module for filters and arguments and
//! applies them in one fixed order (deinterlace -> crop -> rotate -> [scale, fps] -> colour -> tone map -> denoise ->
//! speed -> fades -> text), so every recipe runs in a single ffmpeg pass. Steps that only touch the sound, the tracks
//! or the metadata keep the picture as a stream copy (seconds instead of minutes).
use crate::{ffmpeg, job::*, probe, probe::*, stats::Engine, util::*};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One input stream: keep it, make it the default of its kind, set its language and title.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(default)]
pub struct TrackEdit {
    /// ffprobe stream index in the source.
    pub index: usize,
    pub keep: bool,
    pub default: bool,
    pub lang: String,
    pub title: String,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct Edits {
    // ── sound ──
    /// Drop every audio track.
    pub mute: bool,
    /// Audio later (+) or earlier (-) than the picture, in milliseconds.
    pub delay_ms: i32,
    // ── time ──
    /// Playback speed (1 = normal); the pitch of the sound is kept.
    pub speed: f32,
    /// Fade in from black / silence and fade out at the end, in seconds.
    pub fade_in: f32,
    pub fade_out: f32,
    // ── picture ──
    /// Clockwise rotation: 0, 90, 180 or 270.
    pub rotate: u32,
    pub hflip: bool,
    pub vflip: bool,
    /// Rotate by changing the rotation flag only (no re-encode; players turn the picture).
    pub rotate_tag: bool,
    /// "" = none, "auto" = detect black bars, or "w:h:x:y".
    pub crop: String,
    pub deinterlace: bool,
    /// 0 off, 1 light, 2 strong.
    pub denoise: u32,
    /// Constant frame rate (phone and screen recordings that break in editors).
    pub cfr: bool,
    /// HDR (PQ / HLG) to SDR BT.709 so it looks right on normal screens.
    pub tonemap: bool,
    /// -1..1 (0 = unchanged).
    pub brightness: f32,
    /// 0..3 (1 = unchanged).
    pub contrast: f32,
    /// 0..3 (1 = unchanged).
    pub saturation: f32,
    /// Text burned into the picture (title, date, watermark).
    pub text: String,
    /// 0 bottom right, 1 bottom left, 2 top right, 3 top left, 4 centre.
    pub text_pos: u32,
    // ── tracks ──
    /// Empty = automatic (first video, all audio, subtitles where the container allows).
    pub tracks: Vec<TrackEdit>,
    /// Extra audio file: added as another track, or replacing the original sound.
    pub add_audio: String,
    pub replace_audio: bool,
    /// Extra subtitle file (SRT / ASS / VTT) added as a soft track.
    pub add_subs: String,
    // ── files ──
    /// Rebuild timestamps and skip broken packets (files that do not play or show no duration).
    pub repair: bool,
    // ── metadata ──
    pub title: String,
    pub comment: String,
    pub date: String,
    pub drop_chapters: bool,
    // ── music tags and cover ──
    pub artist: String,
    pub album: String,
    pub track_no: String,
    /// Cover picture for MP3 / M4A / FLAC.
    pub cover: String,
    // ── wave 2 ──
    /// Subtitle track (0-based among subtitle tracks) burned into the picture; -1 = none.
    pub burn_si: i32,
    /// The file the subtitle track comes from (filled in by the converter: the source itself).
    pub burn_src: String,
    /// Cut out the part between these times ("" = no cut).
    pub cut_from: String,
    pub cut_to: String,
    /// Drop quiet parts (talks, voice memos).
    pub remove_silence: bool,
    /// Steady shaky footage (two passes; `stab_trf` is filled in by the converter after the first one).
    pub stabilize: bool,
    pub stab_trf: String,
    // ── images ──
    /// Exact size: 0 = off; fit inside, fill (crop) or pad to WxH.
    pub img_w: u32,
    pub img_h: u32,
    pub img_fit: u32,
    /// Target size in KB for JPEG / WebP (0 = off).
    pub target_kb: u32,
    /// Archives: cut the result into volumes of this many MB (0 = one file).
    pub volumes_mb: u32,
    /// Remove only the location (photo EXIF GPS, video location tags); the rest of the metadata stays.
    pub no_gps: bool,
}

impl Default for Edits {
    fn default() -> Self {
        Edits {
            mute: false,
            delay_ms: 0,
            speed: 1.0,
            fade_in: 0.0,
            fade_out: 0.0,
            rotate: 0,
            hflip: false,
            vflip: false,
            rotate_tag: false,
            crop: String::new(),
            deinterlace: false,
            denoise: 0,
            cfr: false,
            tonemap: false,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            text: String::new(),
            text_pos: 0,
            tracks: Vec::new(),
            add_audio: String::new(),
            replace_audio: false,
            add_subs: String::new(),
            repair: false,
            title: String::new(),
            comment: String::new(),
            date: String::new(),
            drop_chapters: false,
            artist: String::new(),
            album: String::new(),
            track_no: String::new(),
            cover: String::new(),
            burn_si: -1,
            burn_src: String::new(),
            cut_from: String::new(),
            cut_to: String::new(),
            remove_silence: false,
            stabilize: false,
            stab_trf: String::new(),
            img_w: 0,
            img_h: 0,
            img_fit: 0,
            target_kb: 0,
            volumes_mb: 0,
            no_gps: false,
        }
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

fn changed_speed(x: f32) -> bool {
    (x - 1.0).abs() > 0.001 && x > 0.0
}

impl Edits {
    /// Rotation done by the rotation flag alone (a plain turn, no flips).
    pub fn rotate_by_tag(&self) -> bool {
        self.rotate_tag && !self.rotate.is_multiple_of(360) && !self.hflip && !self.vflip
    }

    /// Something here changes the picture itself: the video has to be re-encoded.
    pub fn touches_picture(&self) -> bool {
        self.burn_si >= 0
            || self.has_cut()
            || self.stabilize
            || changed_speed(self.speed)
            || self.fade_in > 0.0
            || self.fade_out > 0.0
            || (!self.rotate.is_multiple_of(360) && !self.rotate_by_tag())
            || self.hflip
            || self.vflip
            || !self.crop.trim().is_empty()
            || self.deinterlace
            || self.denoise > 0
            || self.cfr
            || self.tonemap
            || self.brightness.abs() > 0.001
            || (self.contrast - 1.0).abs() > 0.001
            || (self.saturation - 1.0).abs() > 0.001
            || !self.text.trim().is_empty()
    }

    /// Something here changes the sound itself: the audio has to be re-encoded (the picture may still be copied).
    pub fn touches_sound(&self) -> bool {
        !self.mute
            && (self.delay_ms != 0
                || changed_speed(self.speed)
                || self.fade_in > 0.0
                || self.fade_out > 0.0
                || self.has_cut()
                || self.remove_silence)
    }

    /// The cut-out range in seconds, when both ends are set and in order.
    pub fn cut_range(&self) -> Option<(f64, f64)> {
        let a = ffmpeg::parse_time(&self.cut_from)?;
        let b = ffmpeg::parse_time(&self.cut_to)?;
        (b > a).then_some((a, b))
    }

    fn has_cut(&self) -> bool {
        self.cut_range().is_some()
    }

    /// Input options (before `-i`): repair flags, rotation flag.
    pub fn input_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if self.repair {
            a.extend([s("-fflags"), s("+genpts+discardcorrupt+igndts"), s("-err_detect"), s("ignore_err")]);
        }
        if self.rotate_by_tag() {
            // ffmpeg counts the flag counter-clockwise; ours is clockwise.
            a.extend([s("-display_rotation:v:0"), format!("{}", (360 - self.rotate % 360) % 360)]);
        }
        a
    }

    /// Picture filters before scaling: deinterlace, crop, rotate / flip.
    pub fn video_pre(&self) -> Vec<String> {
        let mut f = Vec::new();
        if let Some((a, b)) = self.cut_range() {
            f.push(format!("select='not(between(t,{a:.3},{b:.3}))',setpts=N/FRAME_RATE/TB"));
        }
        if self.deinterlace {
            f.push(s("bwdif=mode=send_field:deint=interlaced"));
        }
        if self.stabilize && !self.stab_trf.is_empty() {
            f.push(format!(
                "vidstabtransform=input='{}':smoothing=12:zoom=0:optzoom=1,unsharp=5:5:0.6:3:3:0.3",
                esc_path(&self.stab_trf)
            ));
        }
        let c = self.crop.trim();
        if !c.is_empty() && c != "auto" {
            f.push(format!("crop={c}"));
        }
        if !self.rotate_by_tag() {
            match self.rotate % 360 {
                90 => f.push(s("transpose=clock")),
                180 => f.push(s("hflip,vflip")),
                270 => f.push(s("transpose=cclock")),
                _ => {}
            }
        }
        if self.hflip {
            f.push(s("hflip"));
        }
        if self.vflip {
            f.push(s("vflip"));
        }
        f
    }

    /// Picture filters after scaling: colour, tone mapping, denoise, speed, fades, text. `out_secs` is the length of
    /// the result (after trim and speed) for the fade-out start.
    pub fn video_post(&self, out_secs: Option<f64>, src: Option<&Stream>) -> Vec<String> {
        let mut f = Vec::new();
        if self.tonemap {
            // zscale needs to be told where it starts (the tags are often only on the container, not the frames).
            let pick =
                |v: Option<&str>, ok: &[&str], def: &str| v.filter(|x| ok.contains(x)).unwrap_or(def).to_string();
            let tin = pick(src.map(|v| v.color_transfer.as_str()), &["smpte2084", "arib-std-b67"], "smpte2084");
            let min = pick(src.map(|v| v.color_space.as_str()), &["bt2020nc", "bt2020c", "bt709"], "bt2020nc");
            let pin = pick(src.map(|v| v.color_primaries.as_str()), &["bt2020", "bt709"], "bt2020");
            f.push(format!(
                "zscale=tin={tin}:min={min}:pin={pin}:rin=tv:t=linear:npl=100:p={pin},format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
            ));
        }
        if self.brightness.abs() > 0.001 || (self.contrast - 1.0).abs() > 0.001 || (self.saturation - 1.0).abs() > 0.001
        {
            f.push(format!(
                "eq=brightness={:.3}:contrast={:.3}:saturation={:.3}",
                self.brightness.clamp(-1.0, 1.0),
                self.contrast.clamp(0.0, 3.0),
                self.saturation.clamp(0.0, 3.0)
            ));
        }
        match self.denoise {
            0 => {}
            1 => f.push(s("hqdn3d=2:1.5:3:3")),
            _ => f.push(s("hqdn3d=5:4:7:7")),
        }
        if self.burn_si >= 0 && !self.burn_src.is_empty() {
            f.push(format!("subtitles=filename='{}':si={}", esc_path(&self.burn_src), self.burn_si));
        }
        if changed_speed(self.speed) {
            f.push(format!("setpts=PTS/{:.4}", self.speed));
        }
        if self.fade_in > 0.0 {
            f.push(format!("fade=t=in:st=0:d={:.3}", self.fade_in));
        }
        if let (true, Some(len)) = (self.fade_out > 0.0, out_secs) {
            f.push(format!("fade=t=out:st={:.3}:d={:.3}", (len - self.fade_out as f64).max(0.0), self.fade_out));
        }
        let t = self.text.trim();
        if !t.is_empty() {
            let (x, y) = match self.text_pos {
                1 => ("w*0.03", "h-th-h*0.04"),
                2 => ("w-tw-w*0.03", "h*0.04"),
                3 => ("w*0.03", "h*0.04"),
                4 => ("(w-tw)/2", "(h-th)/2"),
                _ => ("w-tw-w*0.03", "h-th-h*0.04"),
            };
            let font = font_arg();
            f.push(format!(
                "drawtext={font}expansion=none:text='{}':fontsize=h/18:fontcolor=white:borderw=2:bordercolor=black@0.6:x={x}:y={y}",
                esc_text(t)
            ));
        }
        f
    }

    /// Sound filters: sync, speed (pitch kept), fades. Volume and loudness stay in the audio options.
    pub fn audio_filters(&self, out_secs: Option<f64>) -> Vec<String> {
        let mut f = Vec::new();
        if let Some((a, b)) = self.cut_range() {
            f.push(format!("aselect='not(between(t,{a:.3},{b:.3}))',asetpts=N/SR/TB"));
        }
        if self.remove_silence {
            f.push(s("silenceremove=start_periods=1:start_threshold=-50dB:stop_periods=-1:stop_duration=0.8:stop_threshold=-50dB"));
        }
        if self.delay_ms > 0 {
            f.push(format!("adelay={}:all=1", self.delay_ms));
        } else if self.delay_ms < 0 {
            f.push(format!("atrim=start={:.3},asetpts=PTS-STARTPTS", -self.delay_ms as f64 / 1000.0));
        }
        if changed_speed(self.speed) {
            f.extend(atempo_chain(self.speed as f64));
        }
        if self.fade_in > 0.0 {
            f.push(format!("afade=t=in:st=0:d={:.3}", self.fade_in));
        }
        if let (true, Some(len)) = (self.fade_out > 0.0, out_secs) {
            f.push(format!("afade=t=out:st={:.3}:d={:.3}", (len - self.fade_out as f64).max(0.0), self.fade_out));
        }
        f
    }

    /// Output options: constant frame rate, metadata, chapters.
    pub fn output_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if self.cfr {
            a.extend([s("-fps_mode:v:0"), s("cfr")]);
        }
        for (k, v) in [
            ("title", &self.title),
            ("comment", &self.comment),
            ("date", &self.date),
            ("artist", &self.artist),
            ("album", &self.album),
            ("track", &self.track_no),
        ] {
            if !v.trim().is_empty() {
                a.extend([s("-metadata"), format!("{k}={}", v.trim())]);
            }
        }
        if self.drop_chapters {
            a.extend([s("-map_chapters"), s("-1")]);
        }
        if self.no_gps {
            // An empty value removes the tag (phones write "location" / ISO 6709 into MP4 / MOV).
            for k in ["location", "location-eng", "com.apple.quicktime.location.ISO6709"] {
                a.extend([s("-metadata"), format!("{k}=")]);
            }
        }
        a
    }

    /// Plain-language summary of the steps for the card ("Volume +4 dB · Rotate 90° · Trim …" is built by the UI;
    /// this one lists only what this module owns).
    pub fn summary(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.mute {
            v.push(tr!("Bez zvuku", "Muted").to_string());
        }
        if self.delay_ms != 0 {
            v.push(trf!("Zvuk {:+} ms", "Audio {:+} ms", self.delay_ms));
        }
        if changed_speed(self.speed) {
            v.push(format!("{}×", self.speed));
        }
        if !self.rotate.is_multiple_of(360) {
            v.push(format!("↻ {}°", self.rotate % 360));
        }
        if self.hflip || self.vflip {
            v.push(tr!("Zrcadlení", "Mirror").to_string());
        }
        if !self.crop.trim().is_empty() {
            v.push(tr!("Ořez", "Crop").to_string());
        }
        if self.tonemap {
            v.push(s("HDR → SDR"));
        }
        if self.fade_in > 0.0 || self.fade_out > 0.0 {
            v.push(tr!("Prolínání", "Fades").to_string());
        }
        if !self.text.trim().is_empty() {
            v.push(tr!("Text", "Text").to_string());
        }
        if self.repair {
            v.push(tr!("Oprava", "Repair").to_string());
        }
        if self.burn_si >= 0 {
            v.push(tr!("Vypálené titulky", "Burned subtitles").to_string());
        }
        if self.has_cut() {
            v.push(tr!("Vystřiženo", "Cut").to_string());
        }
        if self.stabilize {
            v.push(tr!("Stabilizace", "Stabilised").to_string());
        }
        v
    }
}

/// A path inside a filter argument ('...' quoted): forward slashes, the drive colon and quotes escaped.
fn esc_path(p: &str) -> String {
    p.replace('\\', "/").replace(':', "\\:").replace('\'', "\\'")
}

/// ImageMagick arguments for the image steps (after -auto-orient): rotate / mirror, crop, exact size, colour, text,
/// target size. `dims` is the picture size when known (for the text size).
pub fn image_args(e: &Edits, coder: &str, dims: Option<(u32, u32)>) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    match e.rotate % 360 {
        90 | 180 | 270 => a.extend([s("-rotate"), format!("{}", e.rotate % 360)]),
        _ => {}
    }
    if e.hflip {
        a.push(s("-flop"));
    }
    if e.vflip {
        a.push(s("-flip"));
    }
    let c = e.crop.trim();
    if c == "auto" {
        // Uniform borders (scans, screenshots with margins) are cut away.
        a.extend([s("-fuzz"), s("8%"), s("-trim"), s("+repage")]);
    } else if c.contains(':') && c.split(':').count() == 2 {
        a.extend([s("-gravity"), s("center"), s("-crop"), c.to_string(), s("+repage")]);
    } else if let [w, h, x, y] = c.split(':').collect::<Vec<_>>()[..] {
        a.extend([s("-crop"), format!("{w}x{h}+{x}+{y}"), s("+repage")]);
    }
    if e.img_w > 0 || e.img_h > 0 {
        let (w, h) = (e.img_w, e.img_h);
        let size = format!(
            "{}x{}",
            if w > 0 { w.to_string() } else { String::new() },
            if h > 0 { h.to_string() } else { String::new() }
        );
        match e.img_fit {
            1 if w > 0 && h > 0 => {
                a.extend([s("-resize"), format!("{size}^"), s("-gravity"), s("center"), s("-extent"), size])
            }
            2 if w > 0 && h > 0 => a.extend([
                s("-resize"),
                size.clone(),
                s("-gravity"),
                s("center"),
                s("-background"),
                s("white"),
                s("-extent"),
                size,
            ]),
            _ => a.extend([s("-resize"), size]),
        }
    }
    if e.brightness.abs() > 0.001 || (e.contrast - 1.0).abs() > 0.001 {
        a.extend([s("-brightness-contrast"), format!("{:.0}x{:.0}", e.brightness * 100.0, (e.contrast - 1.0) * 100.0)]);
    }
    if (e.saturation - 1.0).abs() > 0.001 {
        a.extend([s("-modulate"), format!("100,{:.0},100", e.saturation * 100.0)]);
    }
    let txt = e.text.trim();
    if !txt.is_empty() {
        let short = dims.map(|(w, h)| w.min(h)).unwrap_or(1000);
        let pt = (short as f32 / 18.0).max(12.0) as u32;
        let gravity = ["SouthEast", "SouthWest", "NorthEast", "NorthWest", "Center"][e.text_pos.min(4) as usize];
        let off = (short / 40).max(6);
        a.extend([
            s("-gravity"),
            s(gravity),
            s("-pointsize"),
            pt.to_string(),
            s("-fill"),
            s("white"),
            s("-stroke"),
            s("#00000099"),
            s("-strokewidth"),
            format!("{}", (pt / 16).max(1)),
            s("-annotate"),
            format!("+{off}+{off}"),
            txt.to_string(),
        ]);
    }
    if e.target_kb > 0 {
        match coder {
            "jpeg" | "jpg" => a.extend([s("-define"), format!("jpeg:extent={}kb", e.target_kb)]),
            "webp" => a.extend([s("-define"), format!("webp:target-size={}", e.target_kb as u64 * 1000)]),
            _ => {}
        }
    }
    a
}

/// Stills every `every_s` seconds into a new folder ("<name> (frames)/<name> 0001.jpg").
pub fn frames(ctx: &JobCtx, input: &Path, every_s: f64, out_dir: &Path) -> Res<Outcome> {
    let p = probe::run(&ctx.tools, input).map_err(|e| e.to_string())?;
    let dir = unique_path(out_dir.join(trf!("{} (snímky)", "{} (frames)", stem_of(input))));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // 0 = about 30 pictures over the whole video (the probe here knows the length even when the UI did not yet).
    let every = if every_s > 0.0 {
        every_s.max(0.1)
    } else if p.duration > 0.0 {
        (p.duration / 30.0).max(0.5)
    } else {
        return Err(tr!("Neznámá délka videa", "Unknown video length").into());
    };
    let args = vec![
        s("-i"),
        input.to_string_lossy().to_string(),
        s("-vf"),
        format!("fps=1/{every:.3}"),
        s("-q:v"),
        s("3"),
        dir.join(format!("{} %04d.jpg", stem_of(input))).to_string_lossy().to_string(),
    ];
    if let Err(e) = ffmpeg::run_plain(ctx, args, Some(p.duration).filter(|d| *d > 0.0)) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    let n = std::fs::read_dir(&dir).map(|r| r.count()).unwrap_or(0);
    Ok(Outcome {
        outputs: vec![dir.clone()],
        bytes_in: path_size(input),
        bytes_out: path_size(&dir),
        engine: Engine::Cpu,
        detail: trf!("{} snímků", "{} frames", n),
        media_secs: p.duration,
    })
}

/// One picture with a 4x4 grid of frames spread over the whole video (what is inside, at a glance).
pub fn contact_sheet(ctx: &JobCtx, input: &Path, out_dir: &Path) -> Res<Outcome> {
    let p = probe::run(&ctx.tools, input).map_err(|e| e.to_string())?;
    if p.duration <= 0.0 {
        return Err(tr!("Neznámá délka videa", "Unknown video length").into());
    }
    let out = unique_path(out_dir.join(trf!("{} (náhledy).jpg", "{} (overview).jpg", stem_of(input))));
    let args = vec![
        s("-i"),
        input.to_string_lossy().to_string(),
        s("-vf"),
        format!("fps=16/{:.3},scale=480:-2,tile=4x4:padding=6:margin=6:color=0x202024", p.duration.max(1.0)),
        s("-frames:v"),
        s("1"),
        s("-q:v"),
        s("3"),
        out.to_string_lossy().to_string(),
    ];
    ffmpeg::run_plain(ctx, args, Some(p.duration))?;
    Ok(Outcome {
        outputs: vec![out.clone()],
        bytes_in: path_size(input),
        bytes_out: path_size(&out),
        engine: Engine::Cpu,
        detail: tr!("16 náhledů", "16 previews").into(),
        media_secs: p.duration,
    })
}

/// One part of a split: start, end (None = to the end), title and artist (from a CUE sheet).
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub start: f64,
    pub end: Option<f64>,
    pub title: String,
    pub artist: String,
}

fn parts_from_cuts(cuts: &[f64]) -> Vec<Part> {
    let mut v = Vec::new();
    let mut a = 0.0;
    for &c in cuts {
        v.push(Part { start: a, end: Some(c), title: String::new(), artist: String::new() });
        a = c;
    }
    v.push(Part { start: a, end: None, title: String::new(), artist: String::new() });
    v
}

/// Cuts in the middle of every pause of at least `min_s` seconds (between songs of a recorded tape, talks…).
pub fn silence_parts(ctx: &JobCtx, input: &Path, min_s: f64) -> Res<Vec<Part>> {
    let ff = ctx.tools.ffmpeg.as_ref().ok_or(tr!("FFmpeg není k dispozici", "FFmpeg is not available"))?;
    ctx.shared.set_note(tr!("Hledám ticho…", "Looking for silence…"));
    let out = command(ff)
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(input)
        .args(["-vn", "-af", &format!("silencedetect=noise=-35dB:d={min_s:.2}"), "-f", "null", "-"])
        .output()
        .map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&out.stderr);
    let mut start = None;
    let mut cuts = Vec::new();
    for l in err.lines() {
        if let Some(v) = l.split("silence_start:").nth(1) {
            start = v.split_whitespace().next().and_then(|x| x.parse::<f64>().ok());
        } else if let Some(v) = l.split("silence_end:").nth(1) {
            let end = v.split_whitespace().next().and_then(|x| x.parse::<f64>().ok());
            if let (Some(a), Some(b)) = (start.take(), end) {
                // Silence at the very start is not a cut.
                if a > 0.5 {
                    cuts.push((a + b) / 2.0);
                }
            }
        }
    }
    if cuts.is_empty() {
        return Err(tr!(
            "Nenašel jsem žádnou delší pauzu – soubor nechávám celý.",
            "No longer pause found - the file stays whole."
        )
        .into());
    }
    Ok(parts_from_cuts(&cuts))
}

/// Tracks of a CUE sheet ("INDEX 01 mm:ss:ff", 75 frames a second; album PERFORMER for tracks without one).
pub fn cue_parts(cue: &Path) -> Res<Vec<Part>> {
    let raw = std::fs::read(cue).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw)).to_string();
    let unq = |s: &str| s.trim().trim_matches('"').to_string();
    let mut album_artist = String::new();
    let mut tracks: Vec<Part> = Vec::new();
    let mut in_track = false;
    for l in text.lines() {
        let l = l.trim();
        let (cmd, rest) = l.split_once(' ').unwrap_or((l, ""));
        match cmd.to_ascii_uppercase().as_str() {
            "TRACK" => {
                in_track = true;
                tracks.push(Part { start: -1.0, end: None, title: String::new(), artist: album_artist.clone() });
            }
            "TITLE" if in_track => tracks.last_mut().unwrap().title = unq(rest),
            "PERFORMER" if in_track => tracks.last_mut().unwrap().artist = unq(rest),
            "PERFORMER" => album_artist = unq(rest),
            "INDEX" if in_track => {
                let mut it = rest.split_whitespace();
                if it.next() == Some("01") {
                    let n: Vec<f64> = it.next().unwrap_or("").split(':').filter_map(|x| x.parse().ok()).collect();
                    if n.len() == 3 {
                        tracks.last_mut().unwrap().start = n[0] * 60.0 + n[1] + n[2] / 75.0;
                    }
                }
            }
            _ => {}
        }
    }
    tracks.retain(|t| t.start >= 0.0);
    if tracks.is_empty() {
        return Err(tr!("V CUE souboru nejsou žádné stopy", "The CUE file has no tracks").into());
    }
    for i in 0..tracks.len() - 1 {
        tracks[i].end = Some(tracks[i + 1].start);
    }
    Ok(tracks)
}

/// Writes the parts without re-encoding into "<name> (parts)/", named "01 - Title.ext" when they have titles.
pub fn split_parts(ctx: &JobCtx, input: &Path, parts: &[Part], out_dir: &Path) -> Res<Outcome> {
    let ext = full_ext(input);
    let dir = unique_path(out_dir.join(trf!("{} (části)", "{} (parts)", stem_of(input))));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let n = parts.len();
    let safe = |s: &str| {
        s.chars()
            .map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
            .collect::<String>()
            .trim()
            .trim_end_matches('.')
            .to_string()
    };
    for (i, pt) in parts.iter().enumerate() {
        if ctx.shared.cancelled() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(CANCELLED.into());
        }
        ctx.shared.set_note(trf!("Část {} z {}", "Part {} of {}", i + 1, n));
        let name = if pt.title.trim().is_empty() {
            format!("{} {:03}.{ext}", stem_of(input), i + 1)
        } else {
            format!("{:02} - {}.{ext}", i + 1, safe(&pt.title))
        };
        let mut args = vec![s("-ss"), format!("{:.3}", pt.start), s("-i"), input.to_string_lossy().to_string()];
        if let Some(e) = pt.end {
            args.extend([s("-t"), format!("{:.3}", (e - pt.start).max(0.01))]);
        }
        args.extend([
            s("-map"),
            s("0"),
            s("-c"),
            s("copy"),
            s("-map_metadata"),
            s("0"),
            s("-metadata"),
            format!("track={}/{n}", i + 1),
        ]);
        if ext == "flac" {
            // A copied FLAC keeps the whole file's length in its header; FLAC to FLAC is lossless and fast anyway.
            args.extend([s("-c:a"), s("flac")]);
        }
        if !pt.title.trim().is_empty() {
            args.extend([s("-metadata"), format!("title={}", pt.title.trim())]);
        }
        if !pt.artist.trim().is_empty() {
            args.extend([s("-metadata"), format!("artist={}", pt.artist.trim())]);
        }
        args.push(dir.join(name).to_string_lossy().to_string());
        if let Err(e) = ffmpeg::run_plain(ctx, args, None) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        ctx.shared.set_frac((i + 1) as f32 / n as f32);
    }
    ctx.shared.set_note(String::new());
    Ok(Outcome {
        outputs: vec![dir.clone()],
        bytes_in: path_size(input),
        bytes_out: path_size(&dir),
        engine: Engine::Cpu,
        detail: trf!("{} částí bez překódování", "{} parts, no re-encoding", n),
        media_secs: 0.0,
    })
}

/// Removes the GPS part of every EXIF block in a picture file, in place (same length, so nothing else moves); the
/// rest of the EXIF (camera, date, orientation) stays. Returns whether a location was found.
pub fn scrub_gps(b: &mut [u8]) -> bool {
    let mut found = false;
    // JPEG APP1, HEIC / AVIF items, some WebP: "Exif\0\0" right before the TIFF header.
    let mut i = 0;
    while let Some(pos) = b[i..].windows(6).position(|w| w == b"Exif\0\0") {
        let at = i + pos + 6;
        found |= scrub_tiff(&mut b[at..]).unwrap_or(false);
        i = at;
    }
    // PNG eXIf (raw TIFF, CRC fixed afterwards).
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut o = 8;
        while o + 12 <= b.len() {
            let len = u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize;
            if o + 12 + len > b.len() {
                break;
            }
            if &b[o + 4..o + 8] == b"eXIf" && scrub_tiff(&mut b[o + 8..o + 8 + len]).unwrap_or(false) {
                found = true;
                let crc = crc32(&b[o + 4..o + 8 + len]);
                b[o + 8 + len..o + 12 + len].copy_from_slice(&crc.to_be_bytes());
            }
            o += 12 + len;
        }
    }
    // WebP EXIF chunk with a raw TIFF header.
    if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        let mut o = 12;
        while o + 8 <= b.len() {
            let len = u32::from_le_bytes([b[o + 4], b[o + 5], b[o + 6], b[o + 7]]) as usize;
            if o + 8 + len > b.len() {
                break;
            }
            if &b[o..o + 4] == b"EXIF" {
                found |= scrub_tiff(&mut b[o + 8..o + 8 + len]).unwrap_or(false);
            }
            o += 8 + len + (len & 1);
        }
    }
    found
}

/// Empties the GPS directory of a TIFF / EXIF block: its entries and the values they point to are zeroed.
fn scrub_tiff(t: &mut [u8]) -> Option<bool> {
    let le = match t.get(0..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return Some(false),
    };
    let u16_at = |t: &[u8], o: usize| {
        t.get(o..o + 2).map(|b| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |t: &[u8], o: usize| {
        t.get(o..o + 4).map(|b| {
            if le {
                u32::from_le_bytes([b[0], b[1], b[2], b[3]])
            } else {
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            }
        })
    };
    let ifd0 = u32_at(t, 4)? as usize;
    let n = u16_at(t, ifd0)? as usize;
    for i in 0..n {
        let e = ifd0 + 2 + i * 12;
        if u16_at(t, e)? != 0x8825 {
            continue;
        }
        let gps = u32_at(t, e + 8)? as usize;
        let m = u16_at(t, gps)? as usize;
        const SIZE: [usize; 13] = [0, 1, 1, 2, 4, 8, 1, 1, 2, 4, 8, 4, 8];
        for j in 0..m {
            let g = gps + 2 + j * 12;
            let typ = u16_at(t, g + 2)? as usize;
            let len = SIZE[typ.min(12)] * u32_at(t, g + 4)? as usize;
            if len > 4 {
                let off = u32_at(t, g + 8)? as usize;
                if let Some(d) = t.get_mut(off..off + len) {
                    d.fill(0);
                }
            }
            t.get_mut(g..g + 12)?.fill(0);
        }
        t.get_mut(gps..gps + 2)?.fill(0);
        return Some(m > 0);
    }
    Some(false)
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &x in data {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// `scrub_gps` on a file.
pub fn scrub_gps_file(p: &Path) -> Res<bool> {
    let mut b = std::fs::read(p).map_err(|e| e.to_string())?;
    if scrub_gps(&mut b) {
        std::fs::write(p, &b).map_err(|e| e.to_string())?;
        return Ok(true);
    }
    Ok(false)
}

/// First pass of the stabiliser: writes the motion file and returns its path.
pub fn stab_detect(ctx: &JobCtx, input: &Path) -> Res<String> {
    let trf = app_dir().join("tmp").join(format!("stab-{}.trf", unix_now()));
    let _ = std::fs::create_dir_all(trf.parent().unwrap());
    ctx.shared.set_note(tr!("Stabilizace: měřím pohyb kamery…", "Stabilising: measuring the camera motion…"));
    let args = vec![
        s("-i"),
        input.to_string_lossy().to_string(),
        s("-vf"),
        format!("vidstabdetect=shakiness=6:accuracy=12:result='{}'", esc_path(&trf.to_string_lossy())),
        s("-f"),
        s("null"),
        s("-"),
    ];
    ffmpeg::run_plain(ctx, args, None)?;
    ctx.shared.set_note(String::new());
    Ok(trf.to_string_lossy().to_string())
}

/// atempo handles 0.5..100 per instance; slower speeds are chained.
fn atempo_chain(mut x: f64) -> Vec<String> {
    let mut v = Vec::new();
    while x < 0.5 {
        v.push(s("atempo=0.5"));
        x /= 0.5;
    }
    v.push(format!("atempo={x:.4}"));
    v
}

/// Text for drawtext (expansion off, so % is literal): quotes, colons and backslashes escaped.
fn esc_text(t: &str) -> String {
    t.replace('\\', "\\\\\\\\").replace('\'', "\u{2019}").replace(':', "\\:")
}

/// A font file for drawtext (Windows has no fontconfig in the bundled ffmpeg).
fn font_arg() -> String {
    #[cfg(windows)]
    {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        for f in ["segoeuib.ttf", "segoeui.ttf", "arialbd.ttf", "arial.ttf"] {
            let p = Path::new(&windir).join("Fonts").join(f);
            if p.exists() {
                return format!("fontfile='{}':", p.to_string_lossy().replace('\\', "/").replace(':', "\\:"));
            }
        }
    }
    String::new()
}

/// Black-bar detection: looks at a few seconds from the middle and returns "w:h:x:y" (None = nothing to crop).
pub fn detect_crop(ctx: &JobCtx, input: &Path, duration: f64) -> Option<String> {
    let ff = ctx.tools.ffmpeg.as_ref()?;
    let start = if duration > 30.0 { duration * 0.4 } else { 0.0 };
    let out = command(ff)
        .args(["-hide_banner", "-nostats", "-ss", &format!("{start:.2}"), "-i"])
        .arg(input)
        .args(["-t", "8", "-vf", "cropdetect=limit=24:round=2:reset=0", "-an", "-f", "null", "-"])
        .output()
        .ok()?;
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err
        .lines()
        .rev()
        .find_map(|l| l.split("crop=").nth(1).map(|c| c.split_whitespace().next().unwrap_or("").to_string()))?;
    let n: Vec<u32> = last.split(':').filter_map(|x| x.parse().ok()).collect();
    if n.len() != 4 || n[0] < 16 || n[1] < 16 {
        return None;
    }
    Some(last)
}

/// Track mapping for an explicit track list: `-map` per kept stream (video first, then audio, then subtitles, in the
/// source order), plus per-output-stream language / title / default flags. `sub_ok` says whether subtitles of this
/// kind can go into the target container.
pub fn track_maps(edits: &Edits, p: &Probe, ext: &str) -> Vec<String> {
    let mut a = Vec::new();
    let keep = |st: &Stream| {
        edits.tracks.iter().find(|t| t.index == st.index).map(|t| t.keep).unwrap_or(st.kind != StreamKind::Data)
    };
    let mut counters = [0usize; 3];
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        if kind == StreamKind::Audio && edits.mute {
            continue;
        }
        let kinds: Vec<&Stream> =
            p.streams.iter().filter(|st| st.kind == kind && !st.attached_pic && keep(st)).collect();
        let kinds: Vec<&Stream> = match kind {
            // Most containers take one picture track; MKV takes them all.
            StreamKind::Video if !matches!(ext, "mkv") => kinds.into_iter().take(1).collect(),
            StreamKind::Subtitle => kinds
                .into_iter()
                .filter(|st| ext == "mkv" || (matches!(ext, "mp4" | "m4v" | "mov") && st.is_text_sub()))
                .collect(),
            _ => kinds,
        };
        let any_default = kinds.iter().any(|st| edits.tracks.iter().any(|t| t.index == st.index && t.default));
        let (letter, ci) = match kind {
            StreamKind::Video => ("v", 0),
            StreamKind::Audio => ("a", 1),
            _ => ("s", 2),
        };
        for st in kinds {
            let n = counters[ci];
            counters[ci] += 1;
            a.extend([s("-map"), format!("0:{}", st.index)]);
            if let Some(t) = edits.tracks.iter().find(|t| t.index == st.index) {
                if !t.lang.trim().is_empty() {
                    a.extend([format!("-metadata:s:{letter}:{n}"), format!("language={}", t.lang.trim())]);
                }
                if !t.title.trim().is_empty() {
                    a.extend([format!("-metadata:s:{letter}:{n}"), format!("title={}", t.title.trim())]);
                }
                if any_default {
                    a.extend([format!("-disposition:{letter}:{n}"), s(if t.default { "default" } else { "0" })]);
                }
            }
        }
    }
    a
}

/// Splits a file into parts without re-encoding: every `every_s` seconds, or at the chapter marks. The parts go to a
/// new folder next to the output ("<name> (parts)/<name> 001.ext").
pub fn split(ctx: &JobCtx, input: &Path, every_s: f64, by_chapters: bool, out_dir: &Path) -> Res<Outcome> {
    let p = probe::run(&ctx.tools, input).map_err(|e| e.to_string())?;
    let ext = full_ext(input);
    if ext == "flac" {
        // The segment muxer leaves every FLAC part with a broken length: cut part by part instead.
        let cuts: Vec<f64> = if by_chapters {
            p.chapters.iter().skip(1).map(|c| c.start).collect()
        } else if every_s >= 1.0 {
            (1..).map(|k| k as f64 * every_s).take_while(|c| *c < p.duration - 0.05).collect()
        } else {
            Vec::new()
        };
        if cuts.is_empty() {
            return Err(if by_chapters {
                tr!("Soubor nemá kapitoly", "The file has no chapters")
            } else {
                tr!("Zadej délku části (aspoň 1 s)", "Enter the part length (at least 1 s)")
            }
            .into());
        }
        return split_parts(ctx, input, &parts_from_cuts(&cuts), out_dir);
    }
    let dir = unique_path(out_dir.join(trf!("{} (části)", "{} (parts)", stem_of(input))));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut args = vec![
        s("-i"),
        input.to_string_lossy().to_string(),
        s("-map"),
        s("0"),
        s("-c"),
        s("copy"),
        s("-f"),
        s("segment"),
        s("-reset_timestamps"),
        s("1"),
    ];
    if by_chapters {
        let marks: Vec<String> = p.chapters.iter().skip(1).map(|c| format!("{:.3}", c.start)).collect();
        if marks.is_empty() {
            return Err(tr!("Soubor nemá kapitoly", "The file has no chapters").into());
        }
        args.extend([s("-segment_times"), marks.join(",")]);
    } else {
        if every_s < 1.0 {
            return Err(tr!("Zadej délku části (aspoň 1 s)", "Enter the part length (at least 1 s)").into());
        }
        args.extend([s("-segment_time"), format!("{every_s:.3}")]);
    }
    args.push(dir.join(format!("{} %03d.{ext}", stem_of(input))).to_string_lossy().to_string());
    if let Err(e) = ffmpeg::run_plain(ctx, args, Some(p.duration).filter(|d| *d > 0.0)) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    let n = std::fs::read_dir(&dir).map(|r| r.count()).unwrap_or(0);
    Ok(Outcome {
        outputs: vec![dir.clone()],
        bytes_in: path_size(input),
        bytes_out: path_size(&dir),
        engine: Engine::Cpu,
        detail: trf!("{} částí bez překódování", "{} parts, no re-encoding", n),
        media_secs: p.duration,
    })
}

/// Joins files with the same codecs into one, without re-encoding (concat demuxer). Different codecs or sizes are
/// refused with a clear message instead of a broken file.
pub fn join(ctx: &JobCtx, inputs: &[PathBuf], out_dir: &Path) -> Res<Outcome> {
    if inputs.len() < 2 {
        return Err(tr!("Na spojení potřebuju aspoň 2 soubory", "Joining needs at least 2 files").into());
    }
    let probes: Vec<Probe> =
        inputs.iter().map(|i| probe::run(&ctx.tools, i)).collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    let sig = |p: &Probe| {
        let v = p.video().map(|v| format!("{}:{}x{}", v.codec, v.width, v.height)).unwrap_or_default();
        let a = p.audio_streams().next().map(|a| format!("{}:{}", a.codec, a.sample_rate)).unwrap_or_default();
        format!("{v}|{a}")
    };
    let first = sig(&probes[0]);
    if let Some((i, _)) = probes.iter().enumerate().find(|(_, p)| sig(p) != first) {
        return Err(trf!(
            "{} má jiný kodek nebo rozlišení než první soubor – bez překódování je spojit nejde. Převeď je nejdřív na stejný formát.",
            "{} has a different codec or size than the first file - they cannot be joined without re-encoding. Convert them to the same format first.",
            inputs[i].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
        ));
    }
    let ext = full_ext(&inputs[0]);
    let list = app_dir().join("tmp").join(format!("join-{}.txt", unix_now()));
    let _ = std::fs::create_dir_all(list.parent().unwrap());
    let body: String =
        inputs.iter().map(|i| format!("file '{}'\n", i.to_string_lossy().replace('\'', "'\\''"))).collect();
    std::fs::write(&list, body).map_err(|e| e.to_string())?;
    let out = unique_path(out_dir.join(trf!("{} (spojeno).{}", "{} (joined).{}", stem_of(&inputs[0]), ext)));
    let part = part_path(&out);
    let total: f64 = probes.iter().map(|p| p.duration).sum();
    let args = vec![
        s("-f"),
        s("concat"),
        s("-safe"),
        s("0"),
        s("-i"),
        list.to_string_lossy().to_string(),
        s("-map"),
        s("0"),
        s("-c"),
        s("copy"),
        part.to_string_lossy().to_string(),
    ];
    let r = ffmpeg::run_plain(ctx, args, Some(total).filter(|t| *t > 0.0));
    let _ = std::fs::remove_file(&list);
    if let Err(e) = r {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    finish_part(&part, &out)?;
    let bytes_in = inputs.iter().map(|i| path_size(i)).sum();
    Ok(Outcome {
        outputs: vec![out.clone()],
        bytes_in,
        bytes_out: path_size(&out),
        engine: Engine::Cpu,
        detail: trf!("{} souborů bez překódování", "{} files, no re-encoding", inputs.len()),
        media_secs: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_picture_steps_force_a_video_re_encode() {
        let e =
            Edits { mute: true, delay_ms: 200, title: "x".into(), rotate: 90, rotate_tag: true, ..Edits::default() };
        assert!(!e.touches_picture(), "sound, metadata and a rotation flag keep the picture as a copy");
        assert!(!e.touches_sound(), "muted: nothing left to re-encode");
        assert!(Edits { rotate: 90, ..Edits::default() }.touches_picture());
        assert!(
            Edits { rotate: 90, rotate_tag: true, hflip: true, ..Edits::default() }.touches_picture(),
            "flips need pixels"
        );
        assert!(Edits { delay_ms: -300, ..Edits::default() }.touches_sound());
        assert!(!Edits::default().touches_picture() && !Edits::default().touches_sound());
    }

    #[test]
    fn filters_come_out_in_a_safe_order() {
        let e = Edits {
            deinterlace: true,
            crop: "1920:800:0:140".into(),
            rotate: 270,
            speed: 2.0,
            fade_in: 1.0,
            fade_out: 2.0,
            saturation: 1.2,
            ..Edits::default()
        };
        assert_eq!(
            e.video_pre(),
            vec!["bwdif=mode=send_field:deint=interlaced", "crop=1920:800:0:140", "transpose=cclock"]
        );
        let post = e.video_post(Some(10.0), None);
        assert!(post[0].starts_with("eq="), "{post:?}");
        assert_eq!(post[1], "setpts=PTS/2.0000");
        assert_eq!(post[2], "fade=t=in:st=0:d=1.000");
        assert_eq!(post[3], "fade=t=out:st=8.000:d=2.000");
        assert_eq!(Edits { speed: 0.25, ..Edits::default() }.audio_filters(None), vec!["atempo=0.5", "atempo=0.5000"]);
        assert_eq!(
            Edits { delay_ms: -250, ..Edits::default() }.audio_filters(None),
            vec!["atrim=start=0.250,asetpts=PTS-STARTPTS"]
        );
        assert_eq!(
            Edits { rotate: 90, rotate_tag: true, ..Edits::default() }.input_args(),
            vec!["-display_rotation:v:0", "270"]
        );
    }
}

/// Edit steps end to end with the real ffmpeg (tools from PATH via the test environment): every result is probed.
#[cfg(test)]
mod real {
    use super::*;
    use crate::formats::targets_for;
    use crate::opts::{HwMode, Opts};

    fn ff(args: &[&str]) {
        let ok = std::process::Command::new(crate::tools::test_bin("ffmpeg"))
            .args(["-v", "error", "-y"])
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg {args:?}");
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tc-edits-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 6 s, 320x240 at 30 fps, two audio tracks (440 Hz quiet, 880 Hz), H.264 + AAC in MKV.
    fn clip(d: &Path) -> PathBuf {
        let p = d.join("src.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x240:r=30:d=6",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=6",
            "-f",
            "lavfi",
            "-i",
            "sine=f=880:d=6",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-af",
            "volume=-12dB",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=cze",
            p.to_str().unwrap(),
        ]);
        p
    }

    fn run(ctx: &JobCtx, src: &Path, ext: &str, edit: Edits, d: &Path) -> (PathBuf, Probe, Outcome) {
        run_o(ctx, src, ext, Opts { hw: HwMode::Cpu, edit, ..Opts::default() }, d)
    }

    fn run_o(ctx: &JobCtx, src: &Path, ext: &str, opts: Opts, d: &Path) -> (PathBuf, Probe, Outcome) {
        let in_ext = full_ext(src);
        let kind = crate::formats::detect_kind(&in_ext, &ctx.si);
        let fmt = targets_for(kind, &in_ext, &ctx.si)
            .into_iter()
            .find(|f| f.ext == ext)
            .unwrap_or_else(|| panic!("{in_ext} -> {ext}"));
        let out_dir = d.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let job = ConvertJob { input: src.to_path_buf(), in_ext, kind, fmt, opts, out_dir };
        let o = crate::convert::run_convert(ctx, &job).unwrap_or_else(|e| panic!("convert: {e}"));
        let out = o.outputs[0].clone();
        let p = probe::run(&ctx.tools, &out).unwrap();
        (out, p, o)
    }

    /// Mean loudness of the first audio track in dB (volumedetect).
    fn mean_db(path: &Path) -> f64 {
        let out = std::process::Command::new(crate::tools::test_bin("ffmpeg"))
            .args(["-hide_banner", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-af", "volumedetect", "-f", "null", "-"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        err.lines()
            .find_map(|l| l.split("mean_volume:").nth(1))
            .and_then(|v| v.trim().trim_end_matches("dB").trim().parse().ok())
            .expect("volumedetect")
    }

    #[test]
    fn sound_steps_keep_the_picture_and_change_the_sound() {
        let ctx = crate::fidelity::ctx();
        let d = dir("sound");
        let src = clip(&d);
        let before = mean_db(&src);
        // Volume +6 dB: the picture is a stream copy, the sound is louder.
        let (out, p, o) = run_o(&ctx, &src, "mkv", Opts { hw: HwMode::Cpu, volume_db: 6.0, ..Opts::default() }, &d);
        assert!(o.detail.contains("beze ztráty") || o.detail.contains("losslessly"), "picture copied: {}", o.detail);
        let after = mean_db(&out);
        assert!((after - before - 6.0).abs() < 1.0, "loudness {before} -> {after}");
        assert_eq!(p.video().unwrap().codec, "h264");
        // Mute: no audio left, picture copied.
        let (_, p, _) = run(&ctx, &src, "mkv", Edits { mute: true, ..Edits::default() }, &d);
        assert_eq!(p.audio_streams().count(), 0);
        // Audio 500 ms later: still two tracks? (default mapping keeps all audio) and the length grows a little.
        let (_, p, _) = run(&ctx, &src, "mkv", Edits { delay_ms: 500, ..Edits::default() }, &d);
        assert!(p.audio_streams().count() >= 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn picture_and_time_steps_do_what_they_say() {
        let ctx = crate::fidelity::ctx();
        let d = dir("picture");
        let src = clip(&d);
        // Turn 90° (pixels): width and height swap.
        let (_, p, _) = run(&ctx, &src, "mp4", Edits { rotate: 90, ..Edits::default() }, &d);
        let v = p.video().unwrap();
        assert_eq!((v.width, v.height), (240, 320));
        // Turn by the flag only: picture copied, rotation recorded.
        let (_, p, o) = run(&ctx, &src, "mp4", Edits { rotate: 90, rotate_tag: true, ..Edits::default() }, &d);
        assert!(o.detail.contains("beze ztráty") || o.detail.contains("losslessly"), "{}", o.detail);
        assert!(p.raw.contains("rotation"), "rotation flag in the output");
        // Twice as fast: half the length, sound kept.
        let (_, p, _) = run(&ctx, &src, "mp4", Edits { speed: 2.0, ..Edits::default() }, &d);
        assert!((p.duration - 3.0).abs() < 0.3, "duration {}", p.duration);
        assert!(p.audio_streams().count() >= 1);
        // Everything picture-side at once: fades, colour, denoise, deinterlace, text, constant frame rate.
        let e = Edits {
            fade_in: 1.0,
            fade_out: 1.0,
            saturation: 1.3,
            contrast: 1.1,
            denoise: 1,
            deinterlace: true,
            cfr: true,
            text: "Dovolená 2026: 100%".into(),
            ..Edits::default()
        };
        let (_, p, _) = run(&ctx, &src, "mp4", e, &d);
        assert!((p.duration - 6.0).abs() < 0.3, "duration {}", p.duration);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn black_bars_are_found_and_cut() {
        let ctx = crate::fidelity::ctx();
        let d = dir("crop");
        let src = d.join("bars.mp4");
        // 320x180 picture letterboxed into 320x240.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=4",
            "-vf",
            "pad=320:240:0:30:black",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            src.to_str().unwrap(),
        ]);
        let (_, p, _) = run(&ctx, &src, "mp4", Edits { crop: "auto".into(), ..Edits::default() }, &d);
        let v = p.video().unwrap();
        assert_eq!(v.width, 320);
        assert!((176..=184).contains(&v.height), "height {}", v.height);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tracks_subtitles_and_extra_audio() {
        let ctx = crate::fidelity::ctx();
        let d = dir("tracks");
        let src = clip(&d);
        let p0 = probe::run(&ctx.tools, &src).unwrap();
        let a: Vec<usize> = p0.audio_streams().map(|s| s.index).collect();
        // Keep only the Czech track, make it the default, rename it.
        let tracks = vec![
            TrackEdit { index: a[0], keep: false, ..TrackEdit::default() },
            TrackEdit { index: a[1], keep: true, default: true, lang: "ces".into(), title: "Čeština".into() },
        ];
        let (_, p, _) = run(&ctx, &src, "mkv", Edits { tracks, ..Edits::default() }, &d);
        let au: Vec<&Stream> = p.audio_streams().collect();
        assert_eq!(au.len(), 1);
        // Matroska stores the bibliographic code; newer FFmpeg writes "cze" for "ces".
        assert!(matches!(au[0].lang.as_str(), "ces" | "cze"), "{}", au[0].lang);
        assert_eq!((au[0].title.as_str(), au[0].default), ("Čeština", true));
        // Soft subtitles from an SRT file into MP4, and a new soundtrack replacing the original.
        let srt = d.join("subs.srt");
        std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:02,000\nAhoj světe\n").unwrap();
        let music = d.join("music.m4a");
        ff(&["-f", "lavfi", "-i", "sine=f=220:d=6", "-c:a", "aac", music.to_str().unwrap()]);
        let e = Edits {
            add_subs: srt.to_string_lossy().to_string(),
            add_audio: music.to_string_lossy().to_string(),
            replace_audio: true,
            ..Edits::default()
        };
        let (_, p, _) = run(&ctx, &src, "mp4", e, &d);
        assert_eq!(p.streams.iter().filter(|s| s.kind == StreamKind::Subtitle).count(), 1);
        assert_eq!(p.audio_streams().count(), 1);
        // Title and repair flags go through.
        let (_, p, _) =
            run(&ctx, &src, "mkv", Edits { title: "Dovolená".into(), repair: true, ..Edits::default() }, &d);
        assert!(p.raw.contains("Dovolená"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn split_and_join_without_re_encoding() {
        let ctx = crate::fidelity::ctx();
        let d = dir("split");
        let src = clip(&d);
        let o = split(&ctx, &src, 2.0, false, &d).unwrap();
        let mut parts: Vec<PathBuf> = std::fs::read_dir(&o.outputs[0]).unwrap().flatten().map(|e| e.path()).collect();
        parts.sort();
        assert!((3..=4).contains(&parts.len()), "{} parts", parts.len());
        let j = join(&ctx, &parts, &d).unwrap();
        let p = probe::run(&ctx.tools, &j.outputs[0]).unwrap();
        assert!((p.duration - 6.0).abs() < 0.5, "joined duration {}", p.duration);
        // Different picture sizes are refused with a message, not a broken file.
        let other = d.join("other.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=30:d=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            other.to_str().unwrap(),
        ]);
        assert!(join(&ctx, &[parts[0].clone(), other], &d).is_err());
        assert!(split(&ctx, &src, 0.0, true, &d).is_err(), "no chapters");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn wave_two_steps_and_extras() {
        let ctx = crate::fidelity::ctx();
        let d = dir("wave2");
        let src = clip(&d);
        // Cut 2-4 s out of 6 s: about 4 s left, sound too.
        let (_, p, _) =
            run(&ctx, &src, "mp4", Edits { cut_from: "2".into(), cut_to: "4".into(), ..Edits::default() }, &d);
        assert!((p.duration - 4.0).abs() < 0.4, "duration {}", p.duration);
        // Stabilised (two passes) still gives the whole clip.
        let (_, p, o) = run(&ctx, &src, "mp4", Edits { stabilize: true, ..Edits::default() }, &d);
        assert!((p.duration - 6.0).abs() < 0.4, "duration {} ({})", p.duration, o.detail);
        // Burned subtitles from the file's own subtitle track.
        let srt = d.join("s.srt");
        std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:05,000\nAhoj\n").unwrap();
        let with_subs = d.join("subs.mkv");
        ff(&[
            "-i",
            src.to_str().unwrap(),
            "-i",
            srt.to_str().unwrap(),
            "-map",
            "0",
            "-map",
            "1",
            "-c",
            "copy",
            with_subs.to_str().unwrap(),
        ]);
        let (_, p, _) = run(&ctx, &with_subs, "mp4", Edits { burn_si: 0, ..Edits::default() }, &d);
        assert!(p.video().is_some());
        // Frames every 2 s and a contact sheet.
        let o = frames(&ctx, &src, 2.0, &d).unwrap();
        assert!((3..=4).contains(&std::fs::read_dir(&o.outputs[0]).unwrap().count()));
        let o = contact_sheet(&ctx, &src, &d).unwrap();
        assert!(path_size(&o.outputs[0]) > 1000);
        // Quiet parts of a voice memo go away.
        let memo = d.join("memo.wav");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "sine=f=300:d=2",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=mono:d=3",
            "-f",
            "lavfi",
            "-i",
            "sine=f=300:d=2",
            "-filter_complex",
            "[0][1][2]concat=n=3:v=0:a=1",
            memo.to_str().unwrap(),
        ]);
        let (_, p, _) = run(&ctx, &memo, "mp3", Edits { remove_silence: true, ..Edits::default() }, &d);
        assert!(p.duration < 5.5, "silence left in: {}", p.duration);
        // Music tags and a cover picture.
        let cover = d.join("cover.jpg");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=300x300", "-frames:v", "1", cover.to_str().unwrap()]);
        let e = Edits {
            artist: "Tomasek".into(),
            album: "Test".into(),
            track_no: "3".into(),
            cover: cover.to_string_lossy().to_string(),
            ..Edits::default()
        };
        let (_, p, _) = run(&ctx, &memo, "mp3", e, &d);
        assert!(p.raw.contains("Tomasek") && p.raw.contains("\"Test\""));
        assert!(p.streams.iter().any(|s| s.attached_pic), "cover attached");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn image_steps() {
        let ctx = crate::fidelity::ctx();
        let d = dir("images");
        let src = d.join("photo.png");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=1600x1200", "-frames:v", "1", src.to_str().unwrap()]);
        let size = |p: &Path| ::image::image_dimensions(p).unwrap();
        // Square crop around the centre, turned, then filled to exactly 400x300.
        let (out, _, _) = run(&ctx, &src, "png", Edits { crop: "1:1".into(), ..Edits::default() }, &d);
        assert_eq!(size(&out), (1200, 1200));
        let (out, _, _) = run(&ctx, &src, "png", Edits { rotate: 90, ..Edits::default() }, &d);
        assert_eq!(size(&out), (1200, 1600));
        let (out, _, _) = run(
            &ctx,
            &src,
            "png",
            Edits { img_w: 400, img_h: 300, img_fit: 1, text: "Dovolená 2026".into(), ..Edits::default() },
            &d,
        );
        assert_eq!(size(&out), (400, 300));
        let (out, _, _) = run(&ctx, &src, "png", Edits { img_w: 500, img_h: 500, img_fit: 2, ..Edits::default() }, &d);
        assert_eq!(size(&out), (500, 500));
        // JPEG under a size.
        let (out, _, _) = run(&ctx, &src, "jpg", Edits { target_kb: 60, ..Edits::default() }, &d);
        assert!(path_size(&out) <= 62_000, "{} bytes", path_size(&out));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn audio_splits_by_silence_and_cue() {
        let ctx = crate::fidelity::ctx();
        let d = dir("asplit");
        // Song, 2 s pause, song, 2 s pause, song.
        let tape = d.join("tape.flac");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "sine=f=300:d=3",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=mono:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=500:d=3",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=mono:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=700:d=3",
            "-filter_complex",
            "[0][1][2][3][4]concat=n=5:v=0:a=1",
            tape.to_str().unwrap(),
        ]);
        let parts = silence_parts(&ctx, &tape, 1.0).unwrap();
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!((parts[0].end.unwrap() - 4.0).abs() < 0.3 && (parts[1].end.unwrap() - 9.0).abs() < 0.3, "{parts:?}");
        let o = split_parts(&ctx, &tape, &parts, &d).unwrap();
        assert_eq!(std::fs::read_dir(&o.outputs[0]).unwrap().count(), 3);
        // A CUE sheet with an album performer and named tracks.
        let cue = d.join("tape.cue");
        std::fs::write(&cue, "\u{feff}PERFORMER \"Kapela\"\nTITLE \"Album\"\nFILE \"tape.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"Prvn\u{ed}: (intro)\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Druh\u{e1}\"\n    PERFORMER \"Host\"\n    INDEX 00 00:04:00\n    INDEX 01 00:05:00\n  TRACK 03 AUDIO\n    TITLE \"T\u{159}et\u{ed}\"\n    INDEX 01 00:10:37\n").unwrap();
        let parts = cue_parts(&cue).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            (parts[1].start, parts[1].end, parts[1].artist.as_str(), parts[2].artist.as_str()),
            (5.0, Some(10.0 + 37.0 / 75.0), "Host", "Kapela")
        );
        let o = split_parts(&ctx, &tape, &parts, &d).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&o.outputs[0])
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["01 - Prvn\u{ed}_ (intro).flac", "02 - Druh\u{e1}.flac", "03 - T\u{159}et\u{ed}.flac"]);
        let p = probe::run(&ctx.tools, &o.outputs[0].join(&names[1])).unwrap();
        assert!((p.duration - 5.5).abs() < 0.2 && p.raw.contains("Host"), "{}", p.duration);
        // Every 5 s: each FLAC part knows its own length.
        let o = split(&ctx, &tape, 5.0, false, &d).unwrap();
        let mut lens: Vec<f64> = std::fs::read_dir(&o.outputs[0])
            .unwrap()
            .map(|e| probe::run(&ctx.tools, &e.unwrap().path()).unwrap().duration)
            .collect();
        lens.sort_by(f64::total_cmp);
        assert!(lens.len() == 3 && lens[2] < 5.3 && (lens.iter().sum::<f64>() - 13.0).abs() < 0.3, "{lens:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn location_goes_and_the_rest_stays() {
        let ctx = crate::fidelity::ctx();
        let d = dir("gps");
        // A JPEG with EXIF: IFD0 = Make + GPS pointer; GPS = LatitudeRef "N" + Latitude (3 rationals, a marker value).
        let mut tiff: Vec<u8> = b"II*\0\x08\0\0\0".to_vec();
        let entry = |tag: u16, typ: u16, cnt: u32, val: u32| {
            [
                tag.to_le_bytes().to_vec(),
                typ.to_le_bytes().to_vec(),
                cnt.to_le_bytes().to_vec(),
                val.to_le_bytes().to_vec(),
            ]
            .concat()
        };
        tiff.extend(2u16.to_le_bytes());
        tiff.extend(entry(0x010f, 2, 4, u32::from_le_bytes(*b"Abc\0")));
        tiff.extend(entry(0x8825, 4, 1, 38));
        tiff.extend(0u32.to_le_bytes());
        tiff.extend(2u16.to_le_bytes()); // GPS IFD at 38
        tiff.extend(entry(1, 2, 2, u32::from_le_bytes(*b"N\0\0\0")));
        tiff.extend(entry(2, 5, 3, 68));
        tiff.extend(0u32.to_le_bytes());
        for v in [0x0013_3700u32, 1, 0x0013_3701, 1, 0x0013_3702, 1] {
            tiff.extend(v.to_le_bytes());
        }
        let mut jpg = Vec::new();
        ::image::RgbImage::from_pixel(64, 48, ::image::Rgb([200, 120, 40]))
            .write_to(&mut std::io::Cursor::new(&mut jpg), ::image::ImageFormat::Jpeg)
            .unwrap();
        let mut app1 = b"\xff\xe1".to_vec();
        app1.extend(((tiff.len() + 8) as u16).to_be_bytes());
        app1.extend(b"Exif\0\0");
        app1.extend(&tiff);
        let src = d.join("photo.jpg");
        std::fs::write(&src, [&jpg[..2], &app1[..], &jpg[2..]].concat()).unwrap();
        let marker = 0x0013_3700u32.to_le_bytes();
        let has = |p: &Path, m: &[u8]| std::fs::read(p).unwrap().windows(m.len()).any(|w| w == m);
        // ImageMagick keeps EXIF (so the test means something), the step removes only the location.
        let (out, _, _) = run(&ctx, &src, "jpg", Edits::default(), &d);
        assert!(has(&out, &marker), "EXIF kept by default");
        let (out, _, _) = run(&ctx, &src, "jpg", Edits { no_gps: true, ..Edits::default() }, &d);
        assert!(!has(&out, &marker), "latitude gone");
        assert!(has(&out, b"Abc\0"), "camera make stays");
        // PNG eXIf: the chunk CRC stays valid after the change.
        let mut png = Vec::new();
        ::image::RgbImage::from_pixel(8, 8, ::image::Rgb([1, 2, 3]))
            .write_to(&mut std::io::Cursor::new(&mut png), ::image::ImageFormat::Png)
            .unwrap();
        let mut chunk = (tiff.len() as u32).to_be_bytes().to_vec();
        chunk.extend(b"eXIf");
        chunk.extend(&tiff);
        chunk.extend(crc32(&chunk[4..]).to_be_bytes());
        let mut png2 = [&png[..33], &chunk[..], &png[33..]].concat();
        assert!(scrub_gps(&mut png2));
        assert!(::image::load_from_memory(&png2).is_ok());
        let at = 33 + 8 + tiff.len();
        assert_eq!(png2[at..at + 4], crc32(&png2[37..at]).to_be_bytes());
        // Video: the phone's location tag goes, the title stays.
        let v = d.join("phone.mp4");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:d=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-metadata",
            "location=+50.0755+014.4378/",
            "-metadata",
            "title=Výlet",
            v.to_str().unwrap(),
        ]);
        assert!(probe::run(&ctx.tools, &v).unwrap().raw.contains("+50.0755"));
        let (_, p, _) = run(&ctx, &v, "mp4", Edits { no_gps: true, ..Edits::default() }, &d);
        assert!(!p.raw.contains("+50.0755") && p.raw.contains("Výlet"), "{}", p.raw);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hdr_is_tone_mapped_to_sdr() {
        let ctx = crate::fidelity::ctx();
        let d = dir("hdr");
        let src = d.join("hdr.mkv");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=24:d=2",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "log-level=error",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            src.to_str().unwrap(),
        ]);
        let (_, p, _) = run(&ctx, &src, "mp4", Edits { tonemap: true, ..Edits::default() }, &d);
        let v = p.video().unwrap();
        assert!(v.hdr.is_empty(), "still HDR: {}", v.hdr);
        assert!(v.bit_depth <= 8, "bit depth {}", v.bit_depth);
        let _ = std::fs::remove_dir_all(&d);
    }
}
