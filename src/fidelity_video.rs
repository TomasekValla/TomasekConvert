//! Video fidelity tests: is the converted video still the same video, at the quality and size the user expects?
//!
//! Checks: container changes are lossless copies (B6), re-encodes keep the picture (SSIM, VMAF when FFmpeg has
//! libvmaf), duration, frame count and audio survive, and fit-to-size outputs really fit.
//! Run: `cargo test --no-default-features fidelity_video -- --test-threads=1 --nocapture` (ffmpeg/ffprobe in PATH).
use crate::{convert::run_convert, formats::*, hw, job::*, opts::*, probe, tools::Tools, util::full_ext};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

pub(crate) fn ctx() -> JobCtx {
    let tools = Tools::prepare(|_| {});
    let si = Arc::new(hw::detect(&tools));
    JobCtx { shared: Shared::new(), si, tools: Arc::new(tools) }
}

pub(crate) fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join("tc-fidelity-video").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub(crate) fn convert(ctx: &JobCtx, input: &Path, to: &str, out_dir: &Path, opts: Opts) -> Res<(PathBuf, Outcome)> {
    let ext = full_ext(input);
    let kind = detect_kind(&ext, &ctx.si);
    let fmt = targets_for(kind, &ext, &ctx.si)
        .into_iter()
        .find(|f| f.ext == to)
        .ok_or_else(|| format!("{ext} -> {to} is not offered"))?;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let job = ConvertJob { input: input.to_path_buf(), in_ext: ext, kind, fmt, opts, out_dir: out_dir.to_path_buf() };
    let r = run_convert(ctx, &job)?;
    Ok((r.outputs[0].clone(), r))
}

fn ffmpeg(ctx: &JobCtx) -> &Path {
    ctx.tools.ffmpeg.as_deref().expect("ffmpeg")
}

/// A clip that behaves like real footage: moving test pattern with temporal grain, stereo audio.
pub(crate) fn make_clip(ctx: &JobCtx, d: &Path, secs: u32, ext: &str) -> PathBuf {
    let out = d.join(format!("clip.{ext}"));
    let o = Command::new(ffmpeg(ctx))
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=s=1280x720:r=30:d={secs},noise=alls=6:allf=t"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=f=440:d={secs}"))
        .args([
            "-ac",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "fast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-shortest",
        ])
        .arg(&out)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    out
}

fn compare_filter(ctx: &JobCtx, dist: &Path, reference: &Path, filter: &str) -> String {
    // Frames are paired by their index, not by timestamp: MKV stores milliseconds (0.067 instead of 0.0667), and
    // timestamp pairing then matches neighbouring frames now and then - a lossless copy scored VMAF 76.
    // The reference is first brought to the encode's frame rate (fit-to-size may lower it), the encode is scaled
    // back to the reference size (fit-to-size may downscale).
    // Judged like fit-to-size judges: at the source size, but at most 1080p.
    let fps =
        probe::run(&ctx.tools, dist).ok().and_then(|p| p.video().map(|v| v.fps)).filter(|f| *f > 0.0).unwrap_or(30.0);
    let rv = probe::run(&ctx.tools, reference)
        .ok()
        .and_then(|p| p.video().map(|v| (v.width, v.height)))
        .unwrap_or((1280, 720));
    let (jw, jh) = crate::fitsize::judge_size(rv.0, rv.1);
    let graph = format!("[1:v]fps={fps},scale={jw}:{jh}:flags=bicubic,settb=1,setpts=N[r];[0:v]scale={jw}:{jh}:flags=bicubic,settb=1,setpts=N[d];[d][r]{filter}");
    let o = Command::new(ffmpeg(ctx))
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(dist)
        .arg("-i")
        .arg(reference)
        .args(["-lavfi", &graph, "-f", "null", "-"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// Mean SSIM (0..1) of `dist` against `reference`.
pub(crate) fn ssim(ctx: &JobCtx, dist: &Path, reference: &Path) -> f64 {
    let log = compare_filter(ctx, dist, reference, "ssim");
    let v = log.rsplit("All:").next().and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse::<f64>().ok());
    v.unwrap_or_else(|| panic!("no SSIM in ffmpeg output: {log}"))
}

/// VMAF (0..100) when this FFmpeg has libvmaf.
pub(crate) fn vmaf(ctx: &JobCtx, dist: &Path, reference: &Path) -> Option<f64> {
    let log = compare_filter(ctx, dist, reference, "libvmaf=n_threads=8");
    log.rsplit("VMAF score:")
        .next()
        .filter(|_| log.contains("VMAF score:"))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
}

fn frames(ctx: &JobCtx, f: &Path) -> u64 {
    let probe = ctx.tools.ffprobe.as_deref().expect("ffprobe");
    let o = Command::new(probe)
        .args([
            "-v",
            "error",
            "-count_packets",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_packets",
            "-of",
            "csv=p=0",
        ])
        .arg(f)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0)
}

pub(crate) fn size(f: &Path) -> u64 {
    std::fs::metadata(f).map(|m| m.len()).unwrap_or(0)
}

/// Shared checks: same length, same number of frames (unless the frame rate was changed), audio still there.
pub(crate) fn assert_same_timeline(ctx: &JobCtx, out: &Path, src: &Path, label: &str) {
    let po = probe::run(&ctx.tools, out).unwrap();
    let ps = probe::run(&ctx.tools, src).unwrap();
    assert!((po.duration - ps.duration).abs() < 0.15, "{label}: duration {} vs {}", po.duration, ps.duration);
    assert_eq!(po.audio_streams().count(), ps.audio_streams().count(), "{label}: audio tracks");
    let (fo, fs) = (frames(ctx, out), frames(ctx, src));
    assert!(fo.abs_diff(fs) <= 1, "{label}: {fo} frames instead of {fs}");
}

#[test]
fn fidelity_video_container_change_is_lossless() {
    let ctx = ctx();
    let d = dir("remux");
    let src = make_clip(&ctx, &d, 6, "mp4");
    for to in ["mkv", "mov", "ts"] {
        let (out, r) =
            convert(&ctx, &src, to, &d.join(to), Opts::default()).unwrap_or_else(|e| panic!("mp4 -> {to}: {e}"));
        let v = probe::run(&ctx.tools, &out).unwrap();
        assert_eq!(v.video().unwrap().codec, "h264", "mp4 -> {to}: re-encoded ({})", r.detail);
        let ratio = size(&out) as f64 / size(&src) as f64;
        assert!((0.9..1.1).contains(&ratio), "mp4 -> {to}: size ratio {ratio:.2} ({})", r.detail);
        assert_same_timeline(&ctx, &out, &src, &format!("mp4 -> {to}"));
        // Also guards the quality measurement itself: an identical picture must score ~100.
        if let Some(v) = vmaf(&ctx, &out, &src) {
            assert!(v > 99.0, "mp4 -> {to}: lossless copy scored VMAF {v} - measurement is broken");
        }
        println!("mp4 -> {to}: {} · {:.2}x size", r.detail, ratio);
    }
    // And back: an MKV with H.264 goes into MP4 without re-encoding too.
    let (mkv, _) = convert(&ctx, &src, "mkv", &d.join("mkv2"), Opts::default()).unwrap();
    let (mp4, r) = convert(&ctx, &mkv, "mp4", &d.join("back"), Opts::default()).unwrap();
    assert_eq!(probe::run(&ctx.tools, &mp4).unwrap().video().unwrap().codec, "h264", "mkv -> mp4: {}", r.detail);
}

#[test]
fn fidelity_video_fit_to_size() {
    let ctx = ctx();
    let d = dir("fit");
    let src = make_clip(&ctx, &d, 20, "mp4");
    let target = 2.0_f32; // 20 s of noisy 720p into 2 MB: a real squeeze
    let limit = (target as f64 * 1_000_000.0) as u64;
    let mut gpu = Opts::default();
    gpu.target_mb = target;
    let mut cpu = gpu.clone();
    cpu.hw = HwMode::Cpu;
    let mut h264 = gpu.clone();
    h264.fit_codec = "h264".into();
    let mut down = gpu.clone();
    down.fit_downscale = true;
    let mut problems = Vec::new();
    let sp = probe::run(&ctx.tools, &src).unwrap();
    let sv = sp.video().unwrap();
    for (label, to, o) in [
        ("hevc gpu/auto", "mp4", gpu),
        ("hevc cpu 2-pass", "mp4", cpu),
        ("h264 gpu/auto", "mp4", h264),
        ("hevc may downscale", "mp4", down),
    ] {
        let may_downscale = o.fit_downscale;
        let (out, r) = convert(&ctx, &src, to, &d.join(label.replace([' ', '/'], "-")), o)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        // By default only the bitrate goes down: resolution and frame rate stay as in the source.
        if !may_downscale {
            let ov = probe::run(&ctx.tools, &out).unwrap();
            let ov = ov.video().unwrap();
            assert_eq!((ov.width, ov.height), (sv.width, sv.height), "{label}: resolution changed");
            assert!((ov.fps - sv.fps).abs() < 0.01, "{label}: frame rate {} instead of {}", ov.fps, sv.fps);
        }
        let sz = size(&out);
        let q = vmaf(&ctx, &out, &src);
        println!("{label}: {} · real {:.3} MB · VMAF vs source {q:?}", r.detail, sz as f64 / 1e6);
        assert_same_timeline(&ctx, &out, &src, label);
        if sz > limit {
            problems.push(format!("{label}: {sz} bytes is over the {limit} limit"));
        }
        // "Best quality that fits" means the budget is used, not left half empty.
        if (sz as f64) < limit as f64 * 0.8 {
            problems.push(format!("{label}: only {:.0} % of the budget used", sz as f64 * 100.0 / limit as f64));
        }
    }
    // An impossible size still gives a file - the smallest possible - clearly marked as over the limit, quickly.
    let mut tiny = Opts::default();
    tiny.target_mb = 0.05;
    let t = std::time::Instant::now();
    let (out, r) = convert(&ctx, &src, "mp4", &d.join("tiny"), tiny).unwrap_or_else(|e| panic!("0.05 MB: {e}"));
    println!("0.05 MB: {} · {:.1} s", r.detail, t.elapsed().as_secs_f64());
    assert!(size(&out) > 50_000, "0.05 MB cannot be reached, so the result must be marked, not faked");
    assert!(size(&out) < size(&src), "the smallest result must still be smaller than the source");
    assert!(r.detail.contains("smallest possible"), "{}", r.detail);
    assert_same_timeline(&ctx, &out, &src, "0.05 MB");
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Manual check on a real file (not run by default):
/// `TC_FIT_FILE=video.mp4 TC_FIT_MB=10 cargo test --no-default-features fit_real_file -- --ignored --nocapture`
#[test]
#[ignore]
fn fit_real_file() {
    let Ok(file) = std::env::var("TC_FIT_FILE") else { return };
    let mb: f32 = std::env::var("TC_FIT_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(10.0);
    let ctx = ctx();
    let d = dir("real");
    let src = PathBuf::from(file);
    let mut o = Opts::default();
    o.target_mb = mb;
    if let Ok(c) = std::env::var("TC_FIT_CODEC") {
        o.fit_codec = c;
    }
    o.fit_downscale = std::env::var("TC_FIT_DOWNSCALE").is_ok();
    let d = d.join(if o.fit_downscale { "downscale" } else { "keep" });
    let t = std::time::Instant::now();
    let (out, r) = convert(&ctx, &src, "mp4", &d, o).unwrap();
    let secs = t.elapsed().as_secs_f64();
    // A full-length VMAF of a long high-fps video takes many minutes: only on request (TC_FIT_VMAF=1).
    let q = if std::env::var("TC_FIT_VMAF").is_ok() { vmaf(&ctx, &out, &src) } else { None };
    println!(
        "{} · real {:.3} MB · {secs:.1} s · VMAF vs source {q:?} · {}",
        r.detail,
        size(&out) as f64 / 1e6,
        out.display()
    );
}

#[test]
fn fidelity_video_reencode_keeps_quality() {
    let ctx = ctx();
    let d = dir("reencode");
    let src = make_clip(&ctx, &d, 5, "mp4");
    // H.264 -> WebM needs a new codec (VP9); explicit H.265 goes to the GPU where one is available.
    let mut hevc = Opts::default();
    hevc.vcodec = "hevc".into();
    let mut hevc_cpu = hevc.clone();
    hevc_cpu.hw = HwMode::Cpu;
    let mut h264 = Opts::default();
    h264.vcodec = "h264".into();
    let mut av1 = Opts::default();
    av1.vcodec = "av1".into();
    let mut problems = Vec::new();
    for (label, to, o) in [
        ("webm (vp9)", "webm", Opts::default()),
        ("h264 auto", "mkv", h264),
        ("hevc auto", "mp4", hevc),
        ("hevc cpu", "mkv", hevc_cpu),
        ("av1 auto", "mkv", av1),
    ] {
        let (out, r) = convert(&ctx, &src, to, &d.join(label.replace([' ', '(', ')'], "-")), o)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let q = ssim(&ctx, &out, &src);
        let vm = vmaf(&ctx, &out, &src);
        let ratio = size(&out) as f64 / size(&src) as f64;
        println!("{label}: {} · SSIM {q:.4} · VMAF {vm:?} · {ratio:.2}x size", r.detail);
        assert_same_timeline(&ctx, &out, &src, label);
        // Default quality must look like the source (VMAF 90+ is "hard to tell apart"; SSIM where VMAF is missing).
        let good = match vm {
            Some(v) => v >= 90.0,
            None => q >= 0.95,
        };
        if !good {
            problems.push(format!("{label}: visibly worse - SSIM {q:.4}, VMAF {vm:?} ({})", r.detail));
        }
        // B6: an encode that is both clearly bigger and clearly worse than the source helps nobody.
        if ratio > 1.3 && !good {
            problems.push(format!("{label}: {ratio:.2}x bigger and still worse ({})", r.detail));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
