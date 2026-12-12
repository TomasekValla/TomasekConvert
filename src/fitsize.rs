//! Fit-to-size: the best-looking video that fits into N MB (e.g. 10 MB for Discord).
//!
//! 1. Budget: N MB minus a safety margin, split between audio and video for the clip's length.
//! 2. Candidates: resolutions around what the bitrate can carry (a sharp 720p beats a blocky 1080p).
//! 3. Test: a few short samples of each candidate are encoded on the GPU and their quality is measured against the
//!    source (VMAF, or SSIM when this FFmpeg has no libvmaf). The best candidate wins.
//! 4. Final encode, then the real size is checked: too big -> lower the bitrate and encode again; much smaller than
//!    the budget -> raise it once (best quality is the goal). A file over the limit is never handed over.
//!
//! GPU encoders (AMF, NVENC, QSV, VideoToolbox, VA-API) are used where they work; otherwise, or when the GPU cannot
//! hit the size, the CPU does an exact two-pass encode (x265 / x264).
use crate::{
    ffmpeg,
    formats::Class,
    gpu::{self, Backend},
    job::*,
    opts::*,
    probe,
    stats::Engine,
    util::*,
};
use std::path::{Path, PathBuf};

/// Megabytes as people and upload limits use them: 1 MB = 1 000 000 bytes (smaller than MiB, so it fits both).
const MB: f64 = 1_000_000.0;
/// Share of the budget the encode aims for: container overhead and rate-control wobble live in the rest.
const AIM: f64 = 0.95;

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    pub total_kbps: u32,
    pub audio_kbps: u32,
    pub video_kbps: u32,
}

/// Lowest video bitrate the encoder is asked for. A clip too long for the size gets this and comes out as small as
/// it can (the owner's decision: no refusal, the smallest size possible).
const MIN_VIDEO_KBPS: u32 = 80;

/// Splits the size budget into audio and video bitrates. A budget too small for the clip is clamped to the minimum;
/// the result is then over the limit and reported as the smallest possible.
pub fn budget(target_mb: f64, secs: f64, has_audio: bool) -> Budget {
    let secs = secs.max(0.1);
    let total_kbps = (target_mb * MB * 8.0 * AIM / secs / 1000.0) as u32;
    let audio_kbps = if !has_audio {
        0
    } else if total_kbps >= 2000 {
        128
    } else if total_kbps >= 800 {
        96
    } else if total_kbps >= 300 {
        64
    } else {
        40
    };
    let video_kbps = total_kbps.saturating_sub(audio_kbps).max(MIN_VIDEO_KBPS);
    Budget { total_kbps, audio_kbps, video_kbps }
}

/// (kbps, bytes) of two over-limit encodes: the bitrate went down by a quarter or more but the file barely shrank.
pub fn at_encoder_floor(before: (u32, u64), now: (u32, u64)) -> bool {
    now.0 as f64 <= before.0 as f64 * 0.75 && now.1 as f64 >= before.1 as f64 * 0.95
}

/// Bits per pixel per frame below which a codec starts to look blocky (rough, from experience; the sample test
/// decides between the neighbours anyway).
fn min_bpp(codec: &str) -> f64 {
    match codec {
        "h264" => 0.055,
        "av1" => 0.028,
        _ => 0.035, // hevc
    }
}

fn even(x: f64) -> u32 {
    ((x / 2.0).round() as u32 * 2).max(2)
}

/// Resolutions worth testing for this bitrate: the one the bitrate can carry plus its neighbours.
pub fn candidates(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    video_kbps: u32,
    codec: &str,
    lower_fps: bool,
) -> Vec<Candidate> {
    let (all, pick) = ladder(src_w, src_h, src_fps, video_kbps, codec, lower_fps);
    let lo = pick.saturating_sub(1);
    let hi = (pick + 1).min(all.len() - 1);
    all[lo..=hi].to_vec()
}

/// Every resolution step from the source down (largest first), and the index of the step the bitrate can carry.
pub fn ladder(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    video_kbps: u32,
    codec: &str,
    lower_fps: bool,
) -> (Vec<Candidate>, usize) {
    let src_fps = if src_fps > 0.0 { src_fps } else { 30.0 };
    // High frame rates halve the bits per frame; at small budgets 30 fps looks better than a blocky 60 (when allowed).
    let fps =
        if lower_fps && src_fps > 31.0 && video_kbps < 4000 { (src_fps / 2.0).clamp(24.0, 30.0) } else { src_fps };
    // Sizes go by the short side, so portrait phone videos are handled like landscape ones.
    let short_src = src_w.min(src_h);
    let mut sides: Vec<u32> =
        [2160, 1440, 1080, 900, 720, 540, 480, 360, 240].into_iter().filter(|s| *s < short_src).collect();
    sides.insert(0, short_src);
    let make = |short: u32| {
        let scale = short as f64 / short_src as f64;
        let (w, h) = (even(src_w as f64 * scale), even(src_h as f64 * scale));
        Candidate { width: w, height: h, fps }
    };
    let bpp = |c: &Candidate| video_kbps as f64 * 1000.0 / (c.width as f64 * c.height as f64 * c.fps);
    let all: Vec<Candidate> = sides.iter().map(|s| make(*s)).collect();
    let pick = all.iter().position(|c| bpp(c) >= min_bpp(codec)).unwrap_or(all.len() - 1);
    (all, pick)
}

fn s(v: &str) -> String {
    v.to_string()
}

/// Rate-control arguments for a target bitrate. VBR with a peak cap: better quality than CBR, and the size loop
/// corrects the rest.
fn gpu_args(b: Backend, enc: &str, kbps: u32) -> Vec<String> {
    let (br, mx, bs) = (format!("{kbps}k"), format!("{}k", kbps * 3 / 2), format!("{}k", kbps * 2));
    let mut a = vec![s("-c:v"), s(enc)];
    match b {
        Backend::Amf => a.extend([
            s("-usage"),
            s("transcoding"),
            s("-quality"),
            s("quality"),
            s("-rc"),
            s("vbr_peak"),
            s("-b:v"),
            br,
            s("-maxrate"),
            mx,
            s("-bufsize"),
            bs,
        ]),
        Backend::Nvenc => a.extend([
            s("-preset"),
            s("p7"),
            s("-tune"),
            s("hq"),
            s("-multipass"),
            s("fullres"),
            s("-rc"),
            s("vbr"),
            s("-b:v"),
            br,
            s("-maxrate"),
            mx,
            s("-bufsize"),
            bs,
        ]),
        Backend::Qsv => a.extend([s("-preset"), s("veryslow"), s("-b:v"), br, s("-maxrate"), mx, s("-bufsize"), bs]),
        Backend::Vaapi => a.extend([s("-rc_mode"), s("VBR"), s("-b:v"), br, s("-maxrate"), mx]),
        Backend::VideoToolbox => a.extend([s("-b:v"), br]),
    }
    a
}

fn cpu_encoder(codec: &str) -> &'static str {
    match codec {
        "h264" => "libx264",
        "av1" => "libsvtav1",
        _ => "libx265",
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Enc {
    Gpu(Backend, &'static str),
    Cpu,
}

fn vf(c: &Candidate, src_w: u32, src_h: u32, src_fps: f64, enc: Enc) -> String {
    let mut f = Vec::new();
    if c.width != src_w || c.height != src_h {
        f.push(format!("scale={}:{}:flags=lanczos", c.width, c.height));
    }
    if src_fps > 0.0 && (c.fps - src_fps).abs() > 0.01 {
        f.push(format!("fps={}", ffmpeg::fps_arg(c.fps as f32)));
    }
    f.push(s("format=yuv420p"));
    if let Enc::Gpu(Backend::Vaapi, _) = enc {
        f.push(s("format=nv12,hwupload"));
    }
    f.join(",")
}

/// Input options: VA-API device, and hardware decoding of the source while the GPU encodes (a 1440p120 AV1 source
/// decoded on the CPU took most of the time).
fn pre_args(enc: Enc, src: &Src) -> Vec<String> {
    let mut a = Vec::new();
    if let (Enc::Gpu(..), Some(d)) = (enc, src.hwdec.borrow().as_ref()) {
        a.extend(d.iter().cloned());
    }
    if let Enc::Gpu(Backend::Vaapi, _) = enc {
        if let Some(dev) = gpu::vaapi_device() {
            a.extend([s("-vaapi_device"), dev]);
        }
    }
    a
}

fn video_args(enc: Enc, codec: &str, kbps: u32) -> Vec<String> {
    match enc {
        Enc::Gpu(b, e) => gpu_args(b, e, kbps),
        Enc::Cpu => {
            let mut a = vec![s("-c:v"), s(cpu_encoder(codec)), s("-b:v"), format!("{kbps}k")];
            match codec {
                "av1" => a.extend([s("-preset"), s("6")]),
                // "medium": the CPU is the fallback, two passes at "slow" on 1440p took over 10 minutes.
                _ => a.extend([s("-preset"), s("medium")]),
            }
            a
        }
    }
}

/// Is libvmaf in this FFmpeg? (cached)
fn has_vmaf(ctx: &JobCtx) -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        ctx.tools
            .ffmpeg
            .as_ref()
            .and_then(|f| command(f).args(["-hide_banner", "-filters"]).output().ok())
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("libvmaf"))
            .unwrap_or(false)
    })
}

/// Size the quality is judged at: the source, but at most 1080p (VMAF models a 1080p screen, and a 540p encode
/// compared with a 1440p source scores like garbage although it looks fine on any phone or Discord embed).
pub fn judge_size(w: u32, h: u32) -> (u32, u32) {
    let short = w.min(h);
    if short <= 1080 {
        return (w, h);
    }
    let k = 1080.0 / short as f64;
    (even(w as f64 * k), even(h as f64 * k))
}

/// Quality of `sample` against the same stretch of the source (0..100: VMAF, or SSIM x 100), judged at `judge`.
fn measure(ctx: &JobCtx, sample: &Path, src: &Path, start: f64, len: f64, fps: f64, judge: (u32, u32)) -> Res<f64> {
    let ff = ctx.tools.ffmpeg.as_ref().ok_or("ffmpeg")?;
    let vmaf = has_vmaf(ctx);
    let metric = if vmaf {
        format!("libvmaf=n_threads={}", std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16))
    } else {
        s("ssim")
    };
    // Paired by frame index (MKV/MP4 timestamp rounding would pair neighbours); both scaled to the judging size.
    let (jw, jh) = judge;
    let graph = format!(
        "[1:v]fps={fps},scale={jw}:{jh}:flags=bicubic,settb=1,setpts=N[r];[0:v]scale={jw}:{jh}:flags=bicubic,settb=1,setpts=N[d];[d][r]{metric}"
    );
    let mut cmd = command(ff);
    cmd.args(["-hide_banner", "-nostats", "-loglevel", "info", "-i"]).arg(sample);
    cmd.args(["-ss", &format!("{start}"), "-t", &format!("{len}"), "-i"]).arg(src);
    cmd.args(["-lavfi", &graph, "-an", "-f", "null", "-"]);
    let mut score: Option<f64> = None;
    run_cmd(ctx, cmd, |is_err, line| {
        if !is_err {
            return;
        }
        if let Some(v) = line.split("VMAF score:").nth(1) {
            score = v.split_whitespace().next().and_then(|x| x.parse().ok());
        } else if let Some(v) = line.split(" All:").nth(1) {
            score = v.split_whitespace().next().and_then(|x| x.parse::<f64>().ok()).map(|x| x * 100.0);
        }
    })?;
    score.ok_or_else(|| s("no quality score"))
}

/// Where the test samples come from: one stretch for short clips, three for long ones.
fn sample_points(start: f64, secs: f64) -> Vec<(f64, f64)> {
    if secs <= 12.0 {
        return vec![(start, secs.min(8.0))];
    }
    [0.15, 0.5, 0.85].iter().map(|f| (start + secs * f - 1.0, 2.0)).collect()
}

struct Src {
    path: PathBuf,
    /// Hardware decoding arguments; dropped for good if an encode fails with them.
    hwdec: std::cell::RefCell<Option<Vec<String>>>,
    w: u32,
    h: u32,
    fps: f64,
    start: f64,
    secs: f64,
    /// Video bitrate (kb/s) the test samples really came out at, per candidate.
    rates: std::cell::RefCell<Vec<(Candidate, f64)>>,
    /// The original sound is copied (Fit: "Original").
    copy_audio: bool,
}

/// Sound codecs a container takes as they are.
fn audio_copy_ok(codec: &str, ext: &str) -> bool {
    match ext {
        "mp4" | "mov" | "m4v" => matches!(codec, "aac" | "mp3" | "ac3" | "eac3" | "opus" | "alac"),
        "webm" => matches!(codec, "opus" | "vorbis"),
        "mkv" => true,
        _ => codec == "aac",
    }
}

fn encode_sample(
    ctx: &JobCtx,
    src: &Src,
    c: &Candidate,
    enc: Enc,
    codec: &str,
    kbps: u32,
    at: (f64, f64),
    out: &Path,
) -> Res<()> {
    let mut a = pre_args(enc, src);
    a.extend([
        s("-ss"),
        format!("{}", at.0),
        s("-t"),
        format!("{}", at.1),
        s("-i"),
        src.path.to_string_lossy().to_string(),
    ]);
    a.extend([s("-map"), s("0:v:0"), s("-an"), s("-sn"), s("-vf"), vf(c, src.w, src.h, src.fps, enc)]);
    a.extend(video_args(enc, codec, kbps));
    a.push(out.to_string_lossy().to_string());
    ffmpeg::run_plain(ctx, a, None)
}

/// Total bytes and count of the video packets after the first one (the opening key frame).
fn packets_without_first(ctx: &JobCtx, f: &Path) -> (u64, u64) {
    let Some(probe) = ctx.tools.ffprobe.as_ref() else { return (path_size(f), 1) };
    let out = command(probe)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=size", "-of", "csv=p=0"])
        .arg(f)
        .output();
    let Ok(out) = out else { return (path_size(f), 1) };
    let sizes: Vec<u64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    if sizes.len() < 2 {
        return (path_size(f), 1);
    }
    (sizes[1..].iter().sum(), sizes.len() as u64 - 1)
}

/// Encodes the samples of each candidate and returns (candidate, mean score).
fn test_candidates(
    ctx: &JobCtx,
    src: &Src,
    cands: &[Candidate],
    enc: Enc,
    codec: &str,
    kbps: u32,
    work: &Path,
) -> Res<Vec<(Candidate, f64)>> {
    let points = sample_points(src.start, src.secs);
    let mut out = Vec::new();
    for (i, c) in cands.iter().enumerate() {
        ctx.shared.set_note(trf!(
            "Zkouším {}×{} ({} z {})…",
            "Testing {}×{} ({} of {})…",
            c.width,
            c.height,
            i + 1,
            cands.len()
        ));
        let (mut sum, mut bytes, mut secs) = (0.0, 0u64, 0.0);
        for (j, at) in points.iter().enumerate() {
            let sample = work.join(format!("s{i}-{j}.mkv"));
            encode_sample(ctx, src, c, enc, codec, kbps, *at, &sample)?;
            sum += measure(ctx, &sample, &src.path, at.0, at.1, c.fps, judge_size(src.w, src.h))?;
            // Steady-state rate: without the opening key frame, which dominates a 2 s sample but not a whole video.
            let (b, n) = packets_without_first(ctx, &sample);
            bytes += b;
            secs += n as f64 / c.fps.max(1.0);
            let _ = std::fs::remove_file(&sample);
        }
        out.push((c.clone(), sum / points.len() as f64));
        src.rates.borrow_mut().push((c.clone(), bytes as f64 * 8.0 / 1000.0 / secs.max(0.1)));
    }
    Ok(out)
}

fn final_args(
    src: &Src,
    o: &Opts,
    c: &Candidate,
    enc: Enc,
    codec: &str,
    b: &Budget,
    ext: &str,
) -> (Vec<String>, Vec<String>) {
    let mut pre = pre_args(enc, src);
    pre.extend(ffmpeg::trim_args(o));
    let mut post = vec![s("-map"), s("0:v:0"), s("-sn"), s("-dn"), s("-map_chapters"), s("-1")];
    if b.audio_kbps > 0 {
        let track = if o.audio_track >= 0 { o.audio_track } else { 0 };
        let acodec = video_container_default_audio(ext);
        let enc_a = acodec_enc(acodec);
        let ch = if o.fit_audio == 1 { "1" } else { "2" };
        if src.copy_audio {
            post.extend([s("-map"), format!("0:a:{track}?"), s("-c:a"), s("copy")]);
        } else {
            post.extend([
                s("-map"),
                format!("0:a:{track}?"),
                s("-c:a"),
                s(enc_a),
                s("-b:a"),
                format!("{}k", b.audio_kbps),
                s("-ac"),
                s(ch),
            ]);
        }
        // Volume and loudness steps (they do not change the length, so the budget still holds).
        let mut af = Vec::new();
        if o.volume_db.abs() > 0.01 {
            af.push(format!("volume={}dB", o.volume_db));
        }
        if o.normalize {
            af.push(s("loudnorm=I=-16:TP=-1.5:LRA=11"));
        }
        if !af.is_empty() && !src.copy_audio {
            post.extend([s("-af"), af.join(",")]);
        }
    } else {
        post.push(s("-an"));
    }
    post.extend([s("-vf"), vf(c, src.w, src.h, src.fps, enc)]);
    post.extend(video_args(enc, codec, b.video_kbps));
    if codec == "hevc" && matches!(ext, "mp4" | "mov" | "m4v") {
        post.extend([s("-tag:v"), s("hvc1")]);
    }
    if matches!(ext, "mp4" | "mov" | "m4v") {
        post.extend([s("-movflags"), s("+faststart")]);
    }
    (pre, post)
}

fn acodec_enc(id: &str) -> &'static str {
    match id {
        "opus" => "libopus",
        "mp3" => "libmp3lame",
        "wma" => "wmav2",
        "ac3" => "ac3",
        _ => "aac",
    }
}

/// Codec for the container: H.265 does not go into WebM, so WebM gets AV1.
fn codec_for(o: &Opts, ext: &str) -> &'static str {
    let want = match o.fit_codec.as_str() {
        "h264" => "h264",
        "av1" => "av1",
        _ => "hevc",
    };
    if ext == "webm" && want != "av1" {
        return "av1";
    }
    want
}

fn pick_enc(ctx: &JobCtx, o: &Opts, codec: &str, ext: &str) -> Enc {
    let mut g = o.clone();
    g.vcodec = codec.to_string();
    g.pix_fmt.clear();
    match ffmpeg::pick_gpu(&ctx.si, &g, ext) {
        Some((b, e)) => Enc::Gpu(b, e),
        None => Enc::Cpu,
    }
}

/// CPU two-pass encode: hits the bitrate (and so the size) precisely.
fn cpu_two_pass(
    ctx: &JobCtx,
    src: &Src,
    pre: &[String],
    post: &[String],
    codec: &str,
    part: &Path,
    work: &Path,
) -> Res<()> {
    let stats = work.join("pass");
    let stats_s = stats.to_string_lossy().replace('\\', "/");
    let input = [s("-i"), src.path.to_string_lossy().to_string()];
    let (p1, p2): (Vec<String>, Vec<String>) = match codec {
        "hevc" => (
            vec![s("-x265-params"), format!("pass=1:stats='{stats_s}':log-level=error")],
            vec![s("-x265-params"), format!("pass=2:stats='{stats_s}':log-level=error")],
        ),
        "h264" => (
            // Video only: newer FFmpeg applies a bare -pass to the audio encoder too, which then
            // looks for a log file pass 1 never wrote.
            vec![s("-pass:v"), s("1"), s("-passlogfile:v"), stats_s.clone()],
            vec![s("-pass:v"), s("2"), s("-passlogfile:v"), stats_s.clone()],
        ),
        _ => (vec![], vec![]), // AV1 (SVT): one pass, the size loop corrects
    };
    if !p1.is_empty() {
        ctx.shared.set_note(tr!("Přesné kódování na CPU, 1. průchod…", "Exact CPU encode, pass 1 of 2…"));
        let mut a: Vec<String> = pre.to_vec();
        a.extend(input.clone());
        // Pass 1 only needs the video analysis.
        let mut v_only: Vec<String> = Vec::new();
        let mut skip = 0;
        for (i, x) in post.iter().enumerate() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if x == "-c:a" || x == "-b:a" || x == "-ac" || x == "-movflags" || x == "-tag:v" {
                skip = 1;
                continue;
            }
            if x == "-map" && post.get(i + 1).is_some_and(|m| m.contains(":a")) {
                skip = 1;
                continue;
            }
            v_only.push(x.clone());
        }
        a.extend(v_only);
        a.extend(p1);
        a.extend([s("-an"), s("-f"), s("null"), s("-")]);
        ffmpeg::run_plain(ctx, a, Some(src.secs))?;
        ctx.shared.set_note(tr!("Přesné kódování na CPU, 2. průchod…", "Exact CPU encode, pass 2 of 2…"));
    }
    let mut a: Vec<String> = pre.to_vec();
    a.extend(input);
    a.extend(post.iter().cloned());
    a.extend(p2);
    a.push(part.to_string_lossy().to_string());
    ffmpeg::run_plain(ctx, a, Some(src.secs))
}

pub fn fit(ctx: &JobCtx, job: &ConvertJob) -> Res<Outcome> {
    let o = &job.opts;
    let ext = job.fmt.ext.as_str();
    if job.fmt.class != Class::Video {
        return Err(tr!("Zmenšení na velikost umí jen video", "Fit-to-size works for video only").into());
    }
    let probe = probe::run(&ctx.tools, &job.input)
        .map_err(|e| trf!("Video nejde přečíst: {e}", "Cannot read the video: {e}"))?;
    let v = probe.video().ok_or(tr!("Soubor nemá obraz", "The file has no video"))?.clone();
    let secs = ffmpeg::total_secs(o, &Some(probe.clone())).ok_or(tr!("Neznámá délka videa", "Unknown video length"))?;
    let start = ffmpeg::parse_time(&o.trim_start).unwrap_or(0.0);
    let has_audio = probe.audio_streams().next().is_some();
    let target = o.target_mb as f64;
    let limit = (target * MB) as u64;
    let tgt = if target < 1.0 { format!("{target:.2}") } else { format!("{target:.1}") };
    // Sound: as the budget gives, mono (half the bitrate) or none - more room for the picture.
    let audio_mode = if has_audio { o.fit_audio.min(4) } else { 2 };
    let mut b = budget(target, secs, audio_mode != 2);
    let set_audio = |b: &mut Budget, a: u32| {
        b.audio_kbps = a;
        b.video_kbps = b.total_kbps.saturating_sub(a).max(MIN_VIDEO_KBPS);
    };
    let track = if o.audio_track >= 0 { o.audio_track as usize } else { 0 };
    let src_a = probe.audio_streams().nth(track).or_else(|| probe.audio_streams().next()).cloned();
    let mut copy_audio = false;
    match audio_mode {
        1 => {
            let a = (b.audio_kbps / 2).max(32).min(b.audio_kbps);
            set_audio(&mut b, a);
        }
        3 => {
            // The original sound: its real bitrate comes off the budget; copied when the container takes the codec.
            let sizes = probe.stream_sizes();
            let a = src_a.as_ref().map(|s| {
                let from_size = probe
                    .streams
                    .iter()
                    .position(|x| x.index == s.index)
                    .and_then(|i| sizes[i])
                    .map(|(bytes, _)| (bytes as f64 * 8.0 / probe.duration.max(0.1) / 1000.0) as u32);
                if s.bit_rate > 0 {
                    (s.bit_rate / 1000) as u32
                } else {
                    from_size.unwrap_or(192)
                }
            });
            set_audio(&mut b, a.unwrap_or(192).clamp(16, 1536));
            copy_audio = src_a.as_ref().is_some_and(|s| audio_copy_ok(&s.codec, ext));
            if !copy_audio {
                let a = b.audio_kbps.min(320);
                set_audio(&mut b, a);
            }
        }
        4 => {
            let a = if o.fit_akbps > 0 { o.fit_akbps.clamp(16, 512) } else { 64 };
            set_audio(&mut b, a);
        }
        _ => {}
    }
    let codec = codec_for(o, ext);
    let dec_ok = matches!(v.codec.as_str(), "h264" | "hevc" | "vp9" | "av1")
        && matches!(v.pix_fmt.as_str(), "yuv420p" | "yuvj420p" | "yuv420p10le" | "nv12" | "p010le");
    let hwdec = if o.hw == HwMode::Auto && o.hw_decode && dec_ok { ctx.si.hw_decode_args() } else { None };
    let src = Src {
        path: job.input.clone(),
        hwdec: std::cell::RefCell::new(hwdec),
        w: v.width,
        h: v.height,
        fps: v.fps,
        start,
        secs,
        rates: std::cell::RefCell::new(Vec::new()),
        copy_audio,
    };

    let work = app_dir().join("tmp").join(format!("fit-{}-{}", std::process::id(), unix_now()));
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let result = (|| -> Res<Outcome> {
        let mut enc = pick_enc(ctx, o, codec, ext);
        // Default: the source resolution and frame rate stay, only the bitrate goes down (owner's decision). The one
        // candidate is still test-encoded: that checks the encoder works and gives the quality estimate.
        // A resolution / frame rate chosen in the custom settings is a fixed limit; "lower frame rate" allows 30 at most.
        let mut fps = if src.fps > 0.0 { src.fps } else { 30.0 };
        if o.fps > 0.0 {
            fps = fps.min(o.fps as f64);
        }
        let ladder_fps = fps;
        if o.fit_fps && fps > 31.0 {
            fps = (fps / 2.0).clamp(24.0, 30.0);
        }
        let keep = if o.height > 0 && o.height < src.h {
            Candidate { width: even(src.w as f64 * o.height as f64 / src.h as f64), height: even(o.height as f64), fps }
        } else {
            Candidate { width: src.w, height: src.h, fps }
        };
        let downscale = o.fit_downscale && o.height == 0;
        let cands =
            if downscale { candidates(src.w, src.h, ladder_fps, b.video_kbps, codec, o.fit_fps) } else { vec![keep] };
        ctx.shared.set_indeterminate();
        // Test on the encoder that will do the final encode; a GPU that fails here falls back to the CPU.
        let scored = match test_candidates(ctx, &src, &cands, enc, codec, b.video_kbps, &work) {
            Ok(s) => s,
            Err(e) if e == CANCELLED => return Err(e),
            Err(_) if enc != Enc::Cpu => {
                // First without hardware decoding, then on the CPU.
                let retry = if src.hwdec.borrow_mut().take().is_some() {
                    test_candidates(ctx, &src, &cands, enc, codec, b.video_kbps, &work)
                } else {
                    Err(String::new())
                };
                match retry {
                    Ok(s) => s,
                    Err(e) if e == CANCELLED => return Err(e),
                    Err(_) => {
                        enc = Enc::Cpu;
                        test_candidates(ctx, &src, &cands, enc, codec, b.video_kbps, &work)?
                    }
                }
            }
            Err(e) => return Err(e),
        };
        // Keep going in the direction that wins: when the largest tested size scored best, a larger one may be better
        // still (and the same at the small end). At most four extra steps. Real case: a 1440p game recording into
        // 10 MB - the bits-per-pixel guess said 480p, the test found 900p clearly better.
        let mut scored = scored;
        // A candidate whose samples came out well above the bitrate asked for cannot hit the size, and its quality
        // score was bought with bits it will not get: it may not win (1440p samples at 882 instead of 501 kb/s
        // "won" on a real recording). Short samples carry a key frame each, hence the 1.4 allowance.
        let kbps = b.video_kbps as f64;
        let fits = |c: &Candidate| src.rates.borrow().iter().find(|(x, _)| x == c).is_none_or(|r| r.1 <= kbps * 1.4);
        let eff = |c: &Candidate, q: f64| if fits(c) { q } else { q - 1000.0 };
        let (all, _) = ladder(src.w, src.h, ladder_fps, b.video_kbps, codec, o.fit_fps);
        for _ in 0..if downscale { 4 } else { 0 } {
            let idx = |c: &Candidate| all.iter().position(|a| a == c).unwrap_or(0);
            let tested: Vec<usize> = scored.iter().map(|(c, _)| idx(c)).collect();
            let best_i = scored
                .iter()
                .max_by(|a, b| eff(&a.0, a.1).total_cmp(&eff(&b.0, b.1)))
                .map(|(c, _)| idx(c))
                .unwrap_or(0);
            let (top, bottom) = (*tested.iter().min().unwrap_or(&0), *tested.iter().max().unwrap_or(&0));
            let next = if best_i == top && top > 0 {
                top - 1
            } else if best_i == bottom && bottom + 1 < all.len() {
                bottom + 1
            } else {
                break;
            };
            scored.extend(test_candidates(ctx, &src, &all[next..=next], enc, codec, b.video_kbps, &work)?);
        }
        let (best, score) = scored
            .iter()
            .cloned()
            .fold(None::<(Candidate, f64)>, |acc, x| match acc {
                Some(a) if eff(&a.0, a.1) >= eff(&x.0, x.1) => Some(a),
                _ => Some(x),
            })
            .ok_or("no candidate")?;
        let tested: Vec<String> = scored.iter().map(|(c, q)| format!("{}p {q:.0}", c.height.min(c.width))).collect();
        // What each encode gave (and why), kept for the result line.
        let mut history: Vec<String> = Vec::new();
        // The test samples already show what the encoder really needs: far above the bitrate asked for means the codec
        // is at its strongest compression and cannot fit - then one encode at the lowest bitrate gives the smallest
        // file possible, instead of minutes of attempts (a 1440p120 recording into 10 MB once tried for 32 minutes).
        let real = src.rates.borrow().iter().find(|(c, _)| *c == best).map(|r| r.1).unwrap_or(0.0);
        let mut smallest_only = false;
        if real > b.video_kbps as f64 * 1.6 && (real + b.audio_kbps as f64) * 1000.0 / 8.0 * secs > limit as f64 * 1.25
        {
            history.push(trf!("vzorky {:.0} kb/s místo {}", "samples {:.0} kb/s instead of {}", real, b.video_kbps));
            smallest_only = true;
            b.video_kbps = MIN_VIDEO_KBPS / 2;
        }

        let out = unique_path(job.out_dir.join(format!("{}.{ext}", stem_of(&job.input))));
        let part = part_path(&out);
        let smallest = work.join(format!("smallest.{ext}"));
        let mut smallest_size = u64::MAX;
        let mut used_enc = enc;
        let encode = |enc: Enc, b: &Budget, dst: &Path| -> Res<()> {
            let (pre, post) = final_args(&src, o, &best, enc, codec, b, ext);
            match enc {
                Enc::Cpu => cpu_two_pass(ctx, &src, &pre, &post, codec, dst, &work),
                Enc::Gpu(..) => {
                    let mut a = pre;
                    a.extend([s("-i"), src.path.to_string_lossy().to_string()]);
                    a.extend(post);
                    a.push(dst.to_string_lossy().to_string());
                    ffmpeg::run_plain(ctx, a, Some(src.secs))
                }
            }
        };
        let label = |enc: Enc| match enc {
            Enc::Gpu(b, _) => b.short().to_string(),
            Enc::Cpu => s("CPU"),
        };
        let aim = limit as f64 * AIM;
        let (mut gpu_tries, mut cpu_tries) = (0, 0);
        let mut size: u64;
        let mut prev: Option<(u32, u64)> = None;
        loop {
            let _ = std::fs::remove_file(&part);
            match used_enc {
                Enc::Gpu(..) => gpu_tries += 1,
                Enc::Cpu => cpu_tries += 1,
            }
            ctx.shared.set_note(trf!(
                "Kóduji {}×{} na {} kb/s ({})…",
                "Encoding {}×{} at {} kb/s ({})…",
                best.width,
                best.height,
                b.video_kbps,
                label(used_enc)
            ));
            match encode(used_enc, &b, &part) {
                Err(e) if e == CANCELLED => {
                    let _ = std::fs::remove_file(&part);
                    return Err(e);
                }
                Err(e) => {
                    history.push(format!("{} {} kb/s: {e}", label(used_enc), b.video_kbps));
                    match used_enc {
                        // First without hardware decoding, then on the CPU.
                        Enc::Gpu(..) if src.hwdec.borrow_mut().take().is_some() => continue,
                        Enc::Gpu(..) => {
                            used_enc = Enc::Cpu;
                            continue;
                        }
                        Enc::Cpu => return Err(e),
                    }
                }
                Ok(()) => {}
            }
            size = path_size(&part);
            history.push(format!("{} {} kb/s -> {:.2} MB", label(used_enc), b.video_kbps, size as f64 / MB));
            if size <= limit {
                break;
            }
            // Over the limit: keep the smallest result so far, it is the answer if the size cannot be reached.
            if size < smallest_size {
                smallest_size = size;
                let _ = std::fs::rename(&part, &smallest);
            }
            // The encoder is at its strongest compression: less bitrate no longer means a smaller file (a 1440p120,
            // 134 s recording does not go under ~15 MB at full resolution and frame rate, whatever the bitrate).
            let floor = prev.is_some_and(|p| at_encoder_floor(p, (b.video_kbps, size)));
            if smallest_only || floor || b.video_kbps <= MIN_VIDEO_KBPS / 2 {
                break;
            }
            prev = Some((b.video_kbps, size));
            // Too big: scale the video bitrate by the overshoot (with a little extra margin) and encode again.
            // The GPU gets four tries; then the CPU's two-pass, which hits the bitrate precisely, gets two.
            // GPU rate control overshoots more the lower the bitrate, so the correction is a bit stronger than linear.
            let factor = (aim / size as f64).powf(1.3).min(0.97);
            b.video_kbps = ((b.video_kbps as f64 * factor) as u32).max(MIN_VIDEO_KBPS / 2);
            if matches!(used_enc, Enc::Gpu(..)) && gpu_tries >= 4 {
                used_enc = Enc::Cpu;
            }
            if cpu_tries >= 2 {
                break;
            }
        }
        if size > 0 && size <= limit && (size as f64) < limit as f64 * 0.85 {
            // Well under the budget: spend it on quality with one more encode; keep whichever fits.
            let keep = work.join(format!("ok.{ext}"));
            let _ = std::fs::rename(&part, &keep);
            let before = b.video_kbps;
            b.video_kbps = (b.video_kbps as f64 * (aim / size as f64).min(1.25)) as u32;
            let r = encode(used_enc, &b, &part);
            if r.as_ref().err().is_some_and(|e| e == CANCELLED) {
                let _ = std::fs::remove_file(&part);
                return Err(CANCELLED.into());
            }
            let bigger = path_size(&part);
            history.push(format!("{} {} kb/s -> {:.2} MB", label(used_enc), b.video_kbps, bigger as f64 / MB));
            if r.is_err() || bigger > limit || bigger == 0 {
                let _ = std::fs::remove_file(&part);
                let _ = std::fs::rename(&keep, &part);
                b.video_kbps = before;
            } else {
                let _ = std::fs::remove_file(&keep);
            }
            size = path_size(&part);
        }
        // Did not fit: hand over the smallest file that was made, clearly marked.
        let over = size > limit || !part.exists();
        if over && smallest.exists() {
            let _ = std::fs::remove_file(&part);
            std::fs::rename(&smallest, &part).map_err(|e| e.to_string())?;
            size = path_size(&part);
        }
        if size == 0 {
            let _ = std::fs::remove_file(&part);
            return Err(trf!(
                "Převod se nepovedl. Pokusy: {}",
                "The conversion failed. Attempts: {}",
                history.join("; ")
            ));
        }
        finish_part(&part, &out)?;
        let engine = if matches!(used_enc, Enc::Cpu) { Engine::Cpu } else { Engine::Gpu };
        let enc_label = match used_enc {
            Enc::Gpu(b, _) => b.short().to_string(),
            Enc::Cpu => tr!("CPU 2 průchody", "CPU 2-pass").to_string(),
        };
        let metric = if has_vmaf(ctx) { "VMAF" } else { "SSIM" };
        let codec_label = vcodec(codec).map(|c| c.label).unwrap_or(codec);
        Ok(Outcome {
            outputs: vec![out],
            bytes_in: path_size(&job.input),
            bytes_out: size,
            engine,
            detail: format!(
                "{}{codec_label} · {enc_label} · {}×{} · {} kb/s · {metric} {score:.0} ({}) · {:.2} / {tgt} MB",
                if over {
                    trf!(
                        "Nevešlo se do {tgt} MB – tohle je nejmenší možná velikost při {}×{} a {:.0} fps{} · ",
                        "Did not fit into {tgt} MB - this is the smallest possible size at {}×{} and {:.0} fps{} · ",
                        best.width,
                        best.height,
                        best.fps,
                        {
                            // Name what was not allowed yet: that is what would make it fit.
                            let mut may = Vec::new();
                            if !o.fit_downscale {
                                may.push(tr!("nižší rozlišení", "lower resolution"));
                            }
                            if !o.fit_fps && best.fps > 31.0 {
                                may.push(tr!("méně snímků/s", "lower frame rate"));
                            }
                            if matches!(o.fit_audio, 0 | 3 | 4) && has_audio {
                                may.push(tr!("mono nebo bez zvuku", "mono or no sound"));
                            }
                            if may.is_empty() {
                                String::new()
                            } else {
                                trf!(" – pomůže povolit: {}", " - allowing this helps: {}", may.join(", "))
                            }
                        }
                    )
                } else {
                    String::new()
                },
                best.width,
                best.height,
                b.video_kbps,
                tested.join(", "),
                size as f64 / MB
            ),
            media_secs: secs,
        })
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_splits_and_clamps_impossible_sizes() {
        // 60 s into 10 MB: about 1267 kb/s in total, 96 for audio.
        let b = budget(10.0, 60.0, true);
        assert_eq!(b.audio_kbps, 96);
        assert_eq!(b.video_kbps + b.audio_kbps, b.total_kbps);
        assert!((1200..1300).contains(&b.total_kbps), "{b:?}");
        // No audio track: everything goes to the picture.
        assert_eq!(budget(10.0, 60.0, false).audio_kbps, 0);
        // A 2-hour film does not fit into 10 MB: the bitrate is clamped to the minimum (smallest possible result).
        assert_eq!(budget(10.0, 7200.0, true).video_kbps, MIN_VIDEO_KBPS);
    }

    #[test]
    fn candidates_follow_the_bitrate() {
        // Plenty of bitrate: the source resolution is in, nothing above it.
        let c = candidates(1920, 1080, 30.0, 8000, "hevc", true);
        assert_eq!(c[0], Candidate { width: 1920, height: 1080, fps: 30.0 });
        assert!(c.iter().all(|x| x.height <= 1080));
        // A 10 MB / 60 s budget on 1080p60: lower resolution and 30 fps get tested.
        let c = candidates(1920, 1080, 60.0, 1170, "hevc", true);
        assert!(c.iter().all(|x| x.fps == 30.0), "{c:?}");
        // ... unless a lower frame rate is not allowed.
        assert!(candidates(1920, 1080, 60.0, 1170, "hevc", false).iter().all(|x| x.fps == 60.0));
        assert!(c.iter().any(|x| x.height == 720), "{c:?}");
        // Portrait phone video keeps its orientation and even sizes.
        let c = candidates(1080, 1920, 30.0, 1000, "hevc", true);
        assert!(c.iter().all(|x| x.height > x.width && x.width % 2 == 0 && x.height % 2 == 0), "{c:?}");
    }

    #[test]
    fn encoder_floor_is_detected() {
        // Real numbers from a 1440p120 recording: 501 -> 312 kb/s, 15.25 -> 15.20 MB.
        assert!(at_encoder_floor((501, 15_250_000), (312, 15_200_000)));
        // Normal case: the size follows the bitrate.
        assert!(!at_encoder_floor((501, 12_000_000), (380, 9_400_000)));
        // A small correction step is not judged at all.
        assert!(!at_encoder_floor((501, 10_300_000), (480, 10_250_000)));
    }

    #[test]
    fn webm_gets_av1() {
        let o = Opts::default();
        assert_eq!(codec_for(&o, "webm"), "av1");
        assert_eq!(codec_for(&o, "mp4"), "hevc");
    }
}

/// The fit engine end to end on a tiny clip (CPU): no sound, 30 fps from 60, the size respected.
#[cfg(test)]
mod real {
    use super::*;
    use crate::formats::{targets_for, Kind};

    #[test]
    fn fit_gives_up_what_it_may() {
        let ctx = crate::fidelity::ctx();
        let d = std::env::temp_dir().join("tc-fit-allow");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("clip.mp4");
        let ok = std::process::Command::new(crate::tools::test_bin("ffmpeg"))
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=60:d=4",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let fmt = targets_for(Kind::Video, "mp4", &ctx.si).into_iter().find(|f| f.ext == "mp4").unwrap();
        let opts = Opts {
            hw: HwMode::Cpu,
            target_mb: 0.3,
            fit_codec: "h264".into(),
            fit_fps: true,
            fit_audio: 2,
            ..Opts::default()
        };
        let out_dir = d.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let job = ConvertJob {
            input: src.clone(),
            in_ext: "mp4".into(),
            kind: Kind::Video,
            fmt: fmt.clone(),
            opts,
            out_dir: out_dir.clone(),
        };
        let o = fit(&ctx, &job).unwrap_or_else(|e| panic!("fit: {e}"));
        let p = probe::run(&ctx.tools, &o.outputs[0]).unwrap();
        assert!(p.audio_streams().next().is_none(), "no sound");
        assert!((p.video().unwrap().fps - 30.0).abs() < 0.5, "fps {}", p.video().unwrap().fps);
        assert!(path_size(&o.outputs[0]) <= 300_000, "{} bytes", path_size(&o.outputs[0]));
        // The original sound is copied; a fixed stereo bitrate is kept.
        let src_rate = probe::run(&ctx.tools, &src).unwrap().audio_streams().next().unwrap().bit_rate;
        let job = ConvertJob {
            input: src.clone(),
            in_ext: "mp4".into(),
            kind: Kind::Video,
            fmt: fmt.clone(),
            opts: Opts { hw: HwMode::Cpu, target_mb: 0.6, fit_codec: "h264".into(), fit_audio: 3, ..Opts::default() },
            out_dir: out_dir.clone(),
        };
        let p = probe::run(&ctx.tools, &fit(&ctx, &job).unwrap().outputs[0]).unwrap();
        let a = p.audio_streams().next().unwrap();
        assert!(
            a.codec == "aac" && (a.bit_rate as f64 - src_rate as f64).abs() < src_rate as f64 * 0.15,
            "{} vs {src_rate}",
            a.bit_rate
        );
        let job = ConvertJob {
            input: src,
            in_ext: "mp4".into(),
            kind: Kind::Video,
            fmt,
            opts: Opts {
                hw: HwMode::Cpu,
                target_mb: 0.6,
                fit_codec: "h264".into(),
                fit_audio: 4,
                fit_akbps: 48,
                ..Opts::default()
            },
            out_dir,
        };
        let p = probe::run(&ctx.tools, &fit(&ctx, &job).unwrap().outputs[0]).unwrap();
        let a = p.audio_streams().next().unwrap();
        assert!(a.channels == 2 && a.bit_rate < 60_000, "{} ch, {} b/s", a.channels, a.bit_rate);
        let _ = std::fs::remove_dir_all(&d);
    }
}
