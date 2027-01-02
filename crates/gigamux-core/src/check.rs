//! Verify input/output encode pairs (port of check_files.py).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::chunk::{
    choose_fps_f64, chunk_deliver_stem, chunk_frame_range, estimate_total_frames, fps_rates_agree,
    parse_chunk_filename, parse_fps, vfr_chunk_duration_s,
};
use crate::probe::{file_info, rate_mode_too_short, video_has_alpha, video_packet_pts_times};
use crate::targets::{pair_stem, OutputTargets, TestBatch};

/// Containers accepted as encode *inputs* (probe + list). Keep broad — disk wins over allowlist nostalgia.
const INPUT_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "m4v", "avi", "mpg", "mpeg", "m2v", "m2ts", "mts", "ts", "mxf",
    "ogv", "ogg", "wmv", "flv", "3gp", "3g2",
];
/// Deliver containers + farm hybrid IVF plane chunks (listed for chunk VMAF / Check).
const OUTPUT_EXTS: &[&str] = &["mp4", "webm", "mkv", "ivf"];
const STREAM_END_SLACK_S: f64 = 1.0;
const STREAM_END_SLACK_FRAC: f64 = 0.002;
/// Soft-WARN threshold for |video start − audio start| (Check Low; farm final does not hard-fail).
const AV_START_SKEW_S: f64 = 0.025;
/// Allowed |input − output| `nb_frames` difference when both sides report counts.
const NB_FRAMES_SLACK: u64 = 2;
/// Soft warn when output implied bitrate is below this fraction of input (often valid for static footage).
const BITRATE_FLOOR_FRAC: f64 = 0.05;

/// One reported mismatch or probe failure.
#[derive(Debug, Clone)]
pub struct CheckIssue {
    pub input: Option<String>,
    pub output: Option<String>,
    pub message: String,
}

/// Full directory check result.
#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub issues: Vec<CheckIssue>,
    pub ok_pairs: usize,
}

impl CheckReport {
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Farm intermediate like `stem.c000of004.webm` — not a final deliver.
pub fn is_chunk_filename(name: &str) -> bool {
    crate::chunk::parse_chunk_filename(name).is_some()
}

/// Flat farm temps next to delivers (`{stem}.color.ivf`, `{stem}.alpha.ivf`, `{stem}.vmux.*`).
/// Not chunk-tagged; excluded from orphan Check / output pairing / list_media.
pub fn is_hybrid_plane_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".color.ivf")
        || lower.ends_with(".alpha.ivf")
        || lower.ends_with(".vmux.webm")
        || lower.ends_with(".vmux.mp4")
        || lower.ends_with(".vmux.mkv")
}

/// Pairing stem for selection-scoped Check (strips `testN_`, chunk tags, `.color`/`.alpha`/`.vmux`).
pub fn check_pair_stem(name: &str) -> String {
    if let Some((stem, _, _, _)) = parse_chunk_filename(name) {
        return chunk_deliver_stem(&stem).to_string();
    }
    let mut s = pair_stem(name);
    for suf in [".vmux", ".color", ".alpha"] {
        if let Some(rest) = s.strip_suffix(suf) {
            s = rest.to_string();
            break;
        }
    }
    s
}

/// Absolute duration slack for farm chunk expects (frame-split rounding).
/// Keep small: a 2% band let stale CFR leftovers pass a VFR timestamp expect and get reused.
const CHUNK_DUR_SLACK_S: f64 = 0.05;
/// Allowed |got − expect| frame count when both sides are known (stale chunk reuse guard).
/// Zero: a single extra frame per chunk survived ±50ms duration slack and broke IVF concat.
const CHUNK_FRAME_SLACK: u64 = 0;
/// Decode window for input bitstream-tail health (OBS Hybrid HEVC can die in the last seconds upon power interruption of the encode).
const INPUT_TAIL_WINDOW_S: f64 = 30.0;

/// Force ffmpeg overwrite (`-y`); replaces a leading `-n` if present.
fn argv_force_overwrite(argv: &[String]) -> Vec<String> {
    let mut out = argv.to_vec();
    // Skip argv[0] program name when swapping flags.
    let start = if out.len() > 1 { 1 } else { 0 };
    for a in out.iter_mut().skip(start) {
        if a == "-n" {
            *a = "-y".into();
            return out;
        }
        if a == "-y" {
            return out;
        }
    }
    if out.len() > start {
        out.insert(start, "-y".into());
    }
    out
}

/// Failed seeks / NVENC open-fail often leave ~257B–few-KB stubs; treat under 4 KiB as poison for `-n`.
const CHUNK_STUB_MAX_BYTES: u64 = 4096;

fn is_chunk_stub(path: &Path) -> bool {
    matches!(file_len(path), Some(n) if n < CHUNK_STUB_MAX_BYTES)
}

/// Drop a tiny/empty leftover so the next encode is not blocked by submitted `-n`.
fn remove_chunk_stub(path: &Path, label: &str) -> Result<(), String> {
    let Some(n) = file_len(path) else {
        return Ok(());
    };
    if n >= CHUNK_STUB_MAX_BYTES {
        return Ok(());
    }
    std::fs::remove_file(path).map_err(|e| {
        format!(
            "{label}: cannot remove stub {} ({n} bytes): {e}",
            path.display()
        )
    })?;
    eprintln!(
        "{label}: removed stub before encode ({n} bytes) ({})",
        path.display()
    );
    Ok(())
}

/// Reuse a good existing chunk, otherwise encode with `-y` then healthcheck.
///
/// `ffmpeg_argv` is a full argv (leading program name ignored); `ffmpeg_exe` is what actually runs.
pub fn ensure_chunk_file(
    path: &Path,
    expect_dur_s: f64,
    ffmpeg_exe: &str,
    ffmpeg_argv: &[String],
) -> Result<(), String> {
    // Tiny stubs (bad input `-ss` on fMP4, NVENC open-fail) must not count as present for `-n`.
    if path.is_file() {
        remove_chunk_stub(path, "ensure-chunk")?;
    }
    let expect_frames = frames_v_from_argv(ffmpeg_argv);
    if path.is_file() {
        match check_chunk_file_frames(path, expect_dur_s, expect_frames) {
            Ok(()) => return Ok(()), // reuse existing good chunk
            Err(e) => {
                // Bad leftover — remove so `-y` encode is unambiguous on odd filesystems.
                std::fs::remove_file(path).map_err(|re| {
                    format!(
                        "ensure-chunk: cannot remove bad {}: {re} (check was: {e})",
                        path.display()
                    )
                })?;
                // Surface why we're re-encoding (worker task log).
                eprintln!("ensure-chunk: re-encode after failed check: {e}");
            }
        }
    }
    let exe = {
        let t = ffmpeg_exe.trim();
        if t.is_empty() {
            "ffmpeg"
        } else {
            t
        }
    };
    let argv = argv_force_overwrite(ffmpeg_argv);
    let args: Vec<&str> = if argv.is_empty() {
        Vec::new()
    } else {
        argv[1..].iter().map(String::as_str).collect()
    };
    // Inherit stdio so Flamenco captures live `-stats` (`.output()` buffers until exit → silent task log).
    let status = crate::ffmpeg_active::tool_command(exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("ffmpeg start ({exe}): {e}"))?;
    if !status.success() {
        return Err(format!(
            "ffmpeg encode failed (status {:?}); see task log for ffmpeg stderr",
            status.code()
        ));
    }
    check_chunk_file_frames(path, expect_dur_s, expect_frames)
}

/// Same-volume promote: healthcheck `src`, rename to `dst` (no bitstream rewrite).
///
/// Idempotent when `dst` already passes the duration check (soft-fail / retry). Removes a healthy leftover `src` after a prior successful promote.
pub fn promote_out_file(src: &Path, dst: &Path, expect_dur_s: f64) -> Result<(), String> {
    if dst.is_file() {
        match check_chunk_file(dst, expect_dur_s) {
            Ok(()) => {
                if src != dst && src.is_file() {
                    let _ = std::fs::remove_file(src);
                }
                return Ok(());
            }
            Err(e) => {
                std::fs::remove_file(dst).map_err(|re| {
                    format!(
                        "promote-out: cannot remove bad {}: {re} (check was: {e})",
                        dst.display()
                    )
                })?;
                eprintln!("promote-out: re-run after failed dst check: {e}");
            }
        }
    }
    check_chunk_file(src, expect_dur_s).map_err(|e| format!("promote-out src: {e}"))?;
    if src == dst {
        return Ok(());
    }
    // Same share volume; rename is metadata-only (no second full write).
    std::fs::rename(src, dst).map_err(|e| {
        format!(
            "promote-out: rename {} → {}: {e}",
            src.display(),
            dst.display()
        )
    })?;
    check_chunk_file(dst, expect_dur_s)
}

/// Reuse a good existing concat/mux output, otherwise run ffmpeg with `-y` then healthcheck.
///
/// Same contract as [`ensure_chunk_file`], but **surfaces** remove failures (locked incomplete leftovers must not block `-y`).
pub fn ensure_out_file(
    path: &Path,
    expect_dur_s: f64,
    ffmpeg_exe: &str,
    ffmpeg_argv: &[String],
) -> Result<(), String> {
    if path.is_file() {
        remove_chunk_stub(path, "ensure-out")?;
    }
    if path.is_file() {
        match check_chunk_file(path, expect_dur_s) {
            Ok(()) => return Ok(()),
            Err(e) => {
                std::fs::remove_file(path).map_err(|re| {
                    format!(
                        "ensure-out: cannot remove bad {}: {re} (check was: {e})",
                        path.display()
                    )
                })?;
                eprintln!("ensure-out: re-run after failed check: {e}");
            }
        }
    }
    let exe = {
        let t = ffmpeg_exe.trim();
        if t.is_empty() {
            "ffmpeg"
        } else {
            t
        }
    };
    let argv = argv_force_overwrite(ffmpeg_argv);
    let args: Vec<&str> = if argv.is_empty() {
        Vec::new()
    } else {
        argv[1..].iter().map(String::as_str).collect()
    };
    // Inherit stdio so Flamenco captures live `-stats`.
    let status = crate::ffmpeg_active::tool_command(exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("ffmpeg start ({exe}): {e}"))?;
    if !status.success() {
        return Err(format!(
            "ffmpeg ensure-out failed (status {:?}); see task log for ffmpeg stderr",
            status.code()
        ));
    }
    check_chunk_file(path, expect_dur_s)
}

/// Healthcheck one farm chunk / ensure-out file against expected **video** duration.
///
/// Uses video-stream duration (not container/format) so A/V delivers with longer audio do not fail.
/// When `nb_frames` is present and `expect_dur * fps` is a whole CFR count, also rejects a stale frame count. Duration-only callers (ensure-out, promote) keep that path; slice checks should pass the source frame count via [`check_chunk_file_frames`].
/// **Shortfall** (`got < expect`) for duration (last chunk) and frames: corrupt OBS HEVC tails (`Invalid NAL unit size` / decode errors) often EOF early, e.g. expect 94s got 90.3s. Surplus still fails. A known slice count allows that frame shortfall only on the last chunk.
pub fn check_chunk_file(path: &Path, expect_dur_s: f64) -> Result<(), String> {
    check_chunk_file_frames(path, expect_dur_s, None)
}

/// Same as [`check_chunk_file`], plus the source slice frame count when the caller knows it.
/// A VFR timestamp expect is not `frames / fps`, so the slice count is the frame authority.
pub fn check_chunk_file_frames(
    path: &Path,
    expect_dur_s: f64,
    expect_frames: Option<u64>,
) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("chunk missing: {}", path.display()));
    }
    if is_chunk_stub(path) {
        let n = file_len(path).unwrap_or(0);
        return Err(format!(
            "chunk stub ({n} bytes, <{CHUNK_STUB_MAX_BYTES}): {}",
            path.display()
        ));
    }
    if expect_dur_s <= 0.0 {
        return Err(format!("invalid expect_dur {expect_dur_s}"));
    }
    let info = file_info(path)?;
    let Some(video) = first_video(&info) else {
        return Err(format!("chunk missing video stream: {}", path.display()));
    };
    // Prefer bitstream length over container duration (audio can pad format tags).
    let measured = video_stream_duration(&info)
        .or_else(|| format_duration(&info))
        .ok_or_else(|| format!("chunk missing duration: {}", path.display()))?;
    let slack = CHUNK_DUR_SLACK_S;
    let last_chunk = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_chunk_filename)
        .is_some_and(|(_, idx, count, _)| count > 0 && idx + 1 == count);
    let got_frames = stream_nb_frames(video);
    let frames_short = match (expect_frames, got_frames) {
        (Some(expect_n), Some(got_n)) => got_n < expect_n,
        _ => true,
    };
    if (measured - expect_dur_s).abs() > slack {
        // Last slice only: NAL/EOF can end seconds early, and only when frames are short too. A full frame count with a short timeline is a stale leftover.
        if last_chunk && frames_short && duration_shortfall_ok(measured, expect_dur_s, slack) {
            eprintln!(
                "check-chunk: last-chunk duration shortfall ok (expect {expect_dur_s:.3}s, got {measured:.3}s; likely NAL/EOF tail) ({})",
                path.display()
            );
        } else {
            return Err(format!(
                "chunk duration mismatch: expect {expect_dur_s:.3}s, got {measured:.3}s ({})",
                path.display()
            ));
        }
    }
    // Prefer the source slice count. `expect_dur * fps` is only valid when that product is a whole CFR frame count.
    if let Some(got_n) = got_frames {
        let expect_n = expect_frames.or_else(|| {
            if video_uses_timestamp_duration(&info) {
                return None;
            }
            let fps = probe_video_fps(&info)?;
            cfr_expect_frames(expect_dur_s, fps)
        });
        if let Some(expect_n) = expect_n {
            let delta = expect_n.abs_diff(got_n);
            if delta > CHUNK_FRAME_SLACK {
                let shortfall_ok =
                    frame_shortfall_ok(got_n, expect_n) && (expect_frames.is_none() || last_chunk);
                if shortfall_ok {
                    eprintln!(
                        "check-chunk: frame shortfall ok (expect ~{expect_n}, got {got_n}; likely NAL/EOF tail) ({})",
                        path.display()
                    );
                } else {
                    return Err(format!(
                        "chunk frame count mismatch: expect ~{expect_n} frames, got {got_n} ({})",
                        path.display()
                    ));
                }
            }
        }
    }
    // Truncated containers: tags can lie while packets stop early — compare against video length / expect.
    let end_ref = measured.min(expect_dur_s);
    if end_ref > 5.0 {
        let codec = video
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (written, premature) = written_media_seconds(path, Some(end_ref), codec);
        let end_slack = STREAM_END_SLACK_S.max(end_ref * STREAM_END_SLACK_FRAC);
        match written {
            None if premature && codec.eq_ignore_ascii_case("av1") => {
                // Same soft AV1 probe caveat as final check — do not fail the chunk.
            }
            None => {
                return Err(format!(
                    "Incomplete chunk: declared {end_ref:.2}s but no video packets readable ({})",
                    path.display()
                ));
            }
            Some(w) if premature || w + end_slack < end_ref => {
                return Err(format!(
                    "Incomplete chunk: declared {end_ref:.2}s but video ends at ~{w:.2}s ({})",
                    path.display()
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Frame shortfall: corrupt HEVC tail EOF, not surplus/wrong slice.
fn frame_shortfall_ok(got_frames: u64, expect_frames: u64) -> bool {
    got_frames < expect_frames
}

/// `-frames:v` from a chunk encode argv. None when the command is not a frame-bounded slice.
fn frames_v_from_argv(argv: &[String]) -> Option<u64> {
    argv.windows(2).find_map(|w| {
        (w[0] == "-frames:v")
            .then(|| w[1].parse().ok())
            .flatten()
            .filter(|&n| n > 0)
    })
}

/// Whole frame count implied by a CFR expect. None when `expect_dur * fps` is not an integer frame count, which is the VFR timestamp-span case.
fn cfr_expect_frames(expect_dur_s: f64, fps: f64) -> Option<u64> {
    if fps <= 0.0 || expect_dur_s <= 0.0 {
        return None;
    }
    let raw = expect_dur_s * fps;
    let rounded = raw.round();
    ((raw - rounded).abs() <= 0.05 && rounded >= 1.0).then_some(rounded as u64)
}

/// Last-chunk duration shortfall within the input-tail window (NAL death), not a truncated mid-encode.
fn duration_shortfall_ok(measured: f64, expect_dur_s: f64, slack: f64) -> bool {
    let short = expect_dur_s - measured;
    if short <= 0.0 {
        return false;
    }
    let max_tail = INPUT_TAIL_WINDOW_S.min(expect_dur_s * 0.25).max(slack);
    short <= max_tail
}

/// One input/output pair integrity check (same rules as directory Check).
/// When `preserve_mtime`, copy input mtime onto the deliver after a successful check (best-effort warn).
pub fn check_output_pair(
    input_path: &Path,
    output_path: &Path,
    targets: OutputTargets,
    preserve_mtime: bool,
) -> Result<(), String> {
    if !input_path.is_file() {
        return Err(format!("input missing: {}", input_path.display()));
    }
    if !output_path.is_file() {
        return Err(format!("output missing: {}", output_path.display()));
    }
    let input_info = file_info(input_path)?;
    let output_info = file_info(output_path)?;
    // One tail decode: warn on the task log and feed effective duration into the pair check.
    let tail = input_tail_shortfall(input_path, &input_info);
    let trusted_short = match &tail {
        Some(InputTailShortfall::Damage {
            short,
            nal,
            window,
            expect,
            got,
        }) => {
            if let Some(w) = format_input_tail_warning(
                input_path,
                &input_info,
                *short,
                *nal,
                *window,
                *expect,
                *got,
            ) {
                eprintln!("{w}");
            }
            Some(*short)
        }
        Some(InputTailShortfall::InconclusiveSeek { got, expect, nal }) => {
            // Farm task log (directory Check also surfaces these as Low CheckIssues).
            eprintln!(
                "{} ({})",
                format_inconclusive_seek_warning(*got, *expect, *nal),
                input_path.display()
            );
            None
        }
        None => None,
    };
    let input_eff = effective_input_video_duration_from_shortfall(&input_info, trusted_short);
    match check_pair_inner(output_path, &input_info, &output_info, targets, input_eff) {
        None => {
            if preserve_mtime {
                match crate::probe::copy_mtime(input_path, output_path) {
                    Ok(()) => eprintln!(
                        "mtime preserved {} → {}",
                        input_path.display(),
                        output_path.display()
                    ),
                    Err(e) => eprintln!("mtime preserve {}: {e}", output_path.display()),
                }
            }
            Ok(())
        }
        Some(msg) => Err(msg),
    }
}

/// Delete farm intermediates for a stem (`*.cNNNofMMM.*`, `.ffconcat`, `.vcat.*`, `.vmux.*`, flat hybrid planes, legacy `{stem}.hybrid/`). Permanent remove (shared storage).
pub fn cleanup_farm_intermediates(
    output_dir: &Path,
    stem: &str,
    ext: &str,
    chunks: u32,
) -> Result<(), String> {
    let ext = ext.trim_start_matches('.');
    let mut errors = Vec::new();
    // Ignore NotFound: already gone, or a parallel final-check/cleanup (Flamenco soft-fail retry) won the race.
    let mut remove = |path: PathBuf| match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{}: {e}", path.display())),
    };
    if chunks > 0 {
        for i in 0..chunks {
            remove(output_dir.join(crate::chunk::chunk_output_name(stem, i, chunks, ext)));
            // Hybrid alpha plane chunks sit next to the deliver (same stem, `.ivf`).
            if !ext.eq_ignore_ascii_case("ivf") {
                remove(output_dir.join(crate::chunk::chunk_output_name(stem, i, chunks, "ivf")));
            }
            // Optional multi-QSV color plane chunks: `{stem}.color.cNNNofMMM.ivf`.
            remove(output_dir.join(crate::chunk::chunk_output_name(
                &format!("{stem}.color"),
                i,
                chunks,
                "ivf",
            )));
        }
    }
    remove(output_dir.join(format!("{stem}.ffconcat")));
    remove(output_dir.join(format!("{stem}.color.ffconcat")));
    remove(output_dir.join(format!("{stem}.vcat.{ext}")));
    // Frag OBS prep: stream-copy seekable remux used by encode-c* input `-ss`.
    remove(output_dir.join(format!("{stem}.seekable.mp4")));
    // Opaque stage (deliver-container or MKV bridge) + hybrid video-only remux before audio mux.
    remove(output_dir.join(format!("{stem}.vmux.mkv")));
    remove(output_dir.join(format!("{stem}.vmux.mp4")));
    remove(output_dir.join(format!("{stem}.vmux.webm")));
    // Flat hybrid color/alpha planes (concat targets or single-encode outputs).
    remove(output_dir.join(format!("{stem}.color.ivf")));
    remove(output_dir.join(format!("{stem}.alpha.ivf")));
    // Legacy nested hybrid temp dir (pre-flat layout).
    let hybrid_dir = output_dir.join(format!("{stem}.hybrid"));
    match std::fs::remove_dir_all(&hybrid_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("{}: {e}", hybrid_dir.display())),
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default()
}

fn list_named(dir: &Path, exts: &[&str]) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("read dir: {e}"))? {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if exts.contains(&ext_of(name).as_str()) {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

fn first_video(info: &Value) -> Option<&Value> {
    info.get("streams")?
        .as_array()?
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"))
}

fn format_duration(info: &Value) -> Option<f64> {
    info.pointer("/format/duration")
        .and_then(parse_ffprobe_duration)
}

/// Bare seconds or Matroska-style `HH:MM:SS.nnn` duration tags.
fn parse_ffprobe_duration(v: &Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        return Some(f).filter(|x| *x > 0.0);
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(f) = s.parse::<f64>() {
        return Some(f).filter(|x| *x > 0.0);
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + sec;
    Some(total).filter(|x| *x > 0.0)
}

/// Pair duration match stays at 0.1s; VFR uses this same band to decide that `nb_frames`/fps is not the timeline.
const DURATION_MATCH_S: f64 = 0.1;

/// Video stream `duration` or Matroska `DURATION` tag; ffprobe's timestamp span, not `nb_frames`/fps.
fn video_timestamp_duration(v: &Value) -> Option<f64> {
    if let Some(d) = v.get("duration").and_then(parse_ffprobe_duration) {
        return Some(d);
    }
    v.pointer("/tags/DURATION")
        .or_else(|| v.pointer("/tags/duration"))
        .and_then(parse_ffprobe_duration)
}

/// True when rate tags disagree, or `nb_frames`/fps misses the stream timestamp duration by more than the pair tolerance.
fn video_uses_timestamp_duration(info: &Value) -> bool {
    let Some(v) = first_video(info) else {
        return false;
    };
    let r = v
        .get("r_frame_rate")
        .and_then(|x| x.as_str())
        .and_then(parse_fps);
    let avg = v
        .get("avg_frame_rate")
        .and_then(|x| x.as_str())
        .and_then(parse_fps);
    if let (Some(rr), Some(aa)) = (r, avg) {
        if !fps_rates_agree(rr, aa) {
            return true;
        }
    }
    // CFR-looking tags can still disagree with the timestamp span after a VFR→CFR encode.
    match (
        probe_video_fps(info),
        stream_nb_frames(v),
        video_timestamp_duration(v),
    ) {
        (Some(fps), Some(n), Some(ts)) if fps > 0.0 => {
            (n as f64 / fps - ts).abs() > DURATION_MATCH_S
        }
        _ => false,
    }
}

/// Video bitstream length for farm chunk expects (ignore longer audio on the container).
/// CFR prefers `nb_frames`/fps; WebM format duration follows the longest stream. VFR uses the stream timestamp duration, because frame count divided by a tagged rate is not the played length.
fn video_stream_duration(info: &Value) -> Option<f64> {
    let v = first_video(info)?;
    if video_uses_timestamp_duration(info) {
        if let Some(d) = video_timestamp_duration(v) {
            return Some(d);
        }
        return format_duration(info);
    }
    if let (Some(fps), Some(n)) = (probe_video_fps(info), stream_nb_frames(v)) {
        if fps > 0.0 {
            return Some(n as f64 / fps);
        }
    }
    if let Some(d) = video_timestamp_duration(v) {
        return Some(d);
    }
    format_duration(info)
}

fn probe_video_fps(info: &Value) -> Option<f64> {
    let v = first_video(info)?;
    if let Some(fps) = choose_fps_f64(
        v.get("r_frame_rate").and_then(|x| x.as_str()),
        v.get("avg_frame_rate").and_then(|x| x.as_str()),
    ) {
        return Some(fps);
    }
    let n = probe_nb_frames(info)? as f64;
    let dur = format_duration(info).filter(|&d| d > 0.0)?;
    Some(n / dur)
}

fn probe_nb_frames(info: &Value) -> Option<u64> {
    let v = first_video(info)?;
    v.get("nb_frames")
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|&n| n > 0)
}

/// Source slice frame count and duration for `{index,count}` (same split as farm encode). VFR duration is the source packet timestamp span.
pub fn chunk_expect(
    path: &Path,
    info: &Value,
    index: u32,
    count: u32,
) -> Result<(f64, u64), String> {
    let fps =
        probe_video_fps(info).ok_or_else(|| "cannot probe fps for chunk check".to_string())?;
    let duration_s = video_stream_duration(info).unwrap_or(0.0);
    let total = estimate_total_frames(duration_s, fps, probe_nb_frames(info))
        .ok_or_else(|| "cannot estimate frames for chunk check".to_string())?;
    let (start_frame, frame_count) = chunk_frame_range(total, index, count)?;
    let dur = if video_uses_timestamp_duration(info) {
        let pts = video_packet_pts_times(path)?;
        if pts.len() as u64 != total {
            return Err(format!(
                "VFR packet count {} != frame count {total} ({})",
                pts.len(),
                path.display()
            ));
        }
        vfr_chunk_duration_s(&pts, start_frame, frame_count, duration_s)
            .ok_or_else(|| format!("VFR chunk span missing for {index}/{count}"))?
    } else {
        frame_count as f64 / fps
    };
    Ok((dur, frame_count))
}

/// Expected chunk duration from source probe + `{index,count}` (same split as farm encode). VFR uses the source packet timestamp span.
pub fn chunk_expect_dur_s(
    path: &Path,
    info: &Value,
    index: u32,
    count: u32,
) -> Result<f64, String> {
    chunk_expect(path, info, index, count).map(|(dur, _)| dur)
}

fn implied_bitrate_bps(info: &Value) -> Option<f64> {
    let size = info.pointer("/format/size").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })?;
    let dur = format_duration(info)?;
    if dur <= 0.0 {
        return None;
    }
    Some((size as f64) * 8.0 / dur)
}

fn stream_nb_frames(stream: &Value) -> Option<u64> {
    stream
        .get("nb_frames")
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|&n| n > 0)
}

fn stream_start_s(stream: &Value) -> Option<f64> {
    stream.get("start_time").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn streams_of_type<'a>(info: &'a Value, codec_type: &str) -> Vec<&'a Value> {
    info.get("streams")
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some(codec_type))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_pts_lines(text: &str) -> Option<f64> {
    let mut last = None;
    for line in text.lines() {
        let token = line.trim().trim_end_matches(',');
        if token.is_empty() {
            continue;
        }
        if let Ok(v) = token.parse::<f64>() {
            last = Some(v);
        }
    }
    last
}

/// Probe last video `pts_time` (and whether ffprobe said the file ended early).
///
/// `decoder` forces an input codec (e.g. `av1`) so NVENC AV1 isn't walked through ancient libaom.
fn probe_last_video_pts(
    path: &Path,
    read_intervals: Option<&str>,
    decoder: Option<&str>,
) -> (Option<f64>, bool) {
    let path_s = path.to_string_lossy();
    let mut args: Vec<&str> = vec!["-v", "error"];
    if let Some(d) = decoder {
        args.extend(["-c:v", d]);
    }
    args.extend(["-i", path_s.as_ref(), "-select_streams", "v:0"]);
    if let Some(iv) = read_intervals {
        args.extend(["-read_intervals", iv]);
    }
    args.extend(["-show_entries", "packet=pts_time", "-of", "csv=p=0"]);
    match crate::ffmpeg_active::command_output(
        crate::ffmpeg_active::tool_command("ffprobe").args(&args),
    ) {
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
            // libaom choking on NVENC level indices floods stderr and stalls — treat as unreadable.
            if err.contains("bitstream not supported")
                || err.contains("seq_level_idx")
                || err.contains("decode error rate")
            {
                return (None, true);
            }
            let premature = err.contains("ended prematurely");
            (
                parse_pts_lines(&String::from_utf8_lossy(&out.stdout)),
                premature,
            )
        }
        Err(_) => (None, false),
    }
}

fn packet_probe_decoder(codec_name: &str) -> Option<&'static str> {
    match codec_name.to_ascii_lowercase().as_str() {
        // Prefer generic `av1` over libaom (handles NVENC seq_level values libaom rejects).
        "av1" => Some("av1"),
        _ => None,
    }
}

/// True end of the video bitstream (last packet pts), not container/tag duration.
///
/// Fast path seeks near the end, but HEVC/NVENC long GOPs make `-read_intervals` land on a prior keyframe — a tiny packet window then looks "truncated". If that sample is short of the declared duration, fall back to a full packet walk.
fn written_media_seconds(
    path: &Path,
    declared_duration: Option<f64>,
    codec_name: &str,
) -> (Option<f64>, bool) {
    let slack = |dur: f64| STREAM_END_SLACK_S.max(dur * STREAM_END_SLACK_FRAC);
    let decoder = packet_probe_decoder(codec_name);

    if let Some(dur) = declared_duration {
        if dur > 1.0 {
            // Seek well before the end so a long GOP still leaves enough packets to walk past the declared duration (60fps × 30s ≈ 1800).
            let seek = (dur - 30.0).max(0.0);
            let (last, premature) =
                probe_last_video_pts(path, Some(&format!("{seek}%+#2400")), decoder);
            match last {
                Some(w) if premature || w + slack(dur) >= dur => return (Some(w), premature),
                // Hard decode rejection — don't grind a full-file libaom walk.
                None if premature => return (None, true),
                Some(_) | None => {
                    // Sample inconclusive (keyframe seek still short) — full scan.
                }
            }
        }
    }

    probe_last_video_pts(path, None, decoder)
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

fn count_nal_lines(stderr: &str) -> u64 {
    stderr
        .lines()
        .filter(|ln| {
            let l = ln.to_ascii_lowercase();
            l.contains("invalid nal") || l.contains("error splitting the input into nal")
        })
        .count() as u64
}

fn parse_ffmpeg_frame_count(stderr: &str) -> Option<u64> {
    for line in stderr.lines().rev() {
        let line = line.trim();
        // `frame=  240 fps=...` or `frame=240`
        let Some(rest) = line.strip_prefix("frame=") else {
            continue;
        };
        if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
            return Some(n);
        }
    }
    None
}

/// Decode the last `window_s` of `path`; return `(decoded_frames, invalid_nal_stderr_lines)`.
fn decode_tail_frames(path: &Path, declared_dur_s: f64, window_s: f64) -> Option<(u64, u64)> {
    if declared_dur_s <= 0.0 || window_s <= 0.0 {
        return None;
    }
    let win = window_s.min(declared_dur_s);
    let ss = (declared_dur_s - win).max(0.0);
    let path_s = path.to_string_lossy();
    let ss_s = format!("{ss:.6}");
    let win_s = format!("{win:.6}");
    let out = crate::ffmpeg_active::command_output(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-stats",
                "-ss",
                &ss_s,
                "-i",
                path_s.as_ref(),
                "-t",
                &win_s,
                "-map",
                "0:v:0",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null()),
    )
    .ok()?;
    let err = String::from_utf8_lossy(&out.stderr);
    let frames = parse_ffmpeg_frame_count(&err)?;
    Some((frames, count_nal_lines(&err)))
}

/// Measured input-tail probe: trusted garbage-in damage, or an inconclusive fast-seek miss (log only).
enum InputTailShortfall {
    /// Trusted shortfall: treat as bitstream death / feed effective duration.
    Damage {
        short: u64,
        nal: u64,
        window: f64,
        expect: u64,
        got: u64,
    },
    /// Fast `-ss` miss; surface in logs, do not treat as garbage in.
    InconclusiveSeek { got: u64, expect: u64, nal: u64 },
}

/// Probe near EOF for garbage-in.
///
/// Fast `-ss` before `-i` on sshfs/SMB often returns a near-empty window with **no** NAL spam; that is a seek miss, not garbage-in. Only trust shortfalls that look like real bitstream death (NAL/decode errors, or a modest EOF shortfall).
fn input_tail_shortfall(path: &Path, info: &Value) -> Option<InputTailShortfall> {
    let declared = video_stream_duration(info).or_else(|| format_duration(info))?;
    if declared <= 1.0 {
        return None;
    }
    let fps = probe_video_fps(info)?;
    if fps <= 0.0 {
        return None;
    }
    let window = INPUT_TAIL_WINDOW_S.min(declared);
    let (got, nal) = decode_tail_frames(path, declared, window)?;
    let expect = (window * fps).round().max(1.0) as u64;
    let short = expect.saturating_sub(got);
    if short == 0 && nal == 0 {
        return None;
    }
    // ±1 frame without NAL spam is seek jitter, not a corrupt tail.
    if short <= 1 && nal == 0 {
        return None;
    }
    // Lost most of the window with no Invalid NAL → flaky network seek, not OBS HEVC death.
    // Real tails we care about are small (seconds) and usually log NAL/decode errors.
    let max_no_nal_short = ((expect as f64) * 0.25).round().max(2.0) as u64;
    if nal == 0 && short > max_no_nal_short {
        return Some(InputTailShortfall::InconclusiveSeek { got, expect, nal });
    }
    // Even with NAL noise, a near-empty window after input `-ss` is usually a bad seek landing.
    if got * 10 < expect && short > max_no_nal_short {
        return Some(InputTailShortfall::InconclusiveSeek { got, expect, nal });
    }
    Some(InputTailShortfall::Damage {
        short,
        nal,
        window,
        expect,
        got,
    })
}

/// Check Low line when a fast input-tail seek looked empty (SMB/sshfs miss), not garbage-in.
fn format_inconclusive_seek_warning(got: u64, expect: u64, nal: u64) -> String {
    if nal == 0 {
        format!(
            "Inconclusive input-tail seek: got {got}/{expect}, no NAL — not treating as garbage in"
        )
    } else {
        format!(
            "Inconclusive input-tail seek: got {got}/{expect}, nal={nal} — not treating as garbage in"
        )
    }
}

/// Low-severity Check line when the input bitstream dies before its declared duration (garbage in).
pub fn input_bitstream_tail_warning(path: &Path, info: &Value) -> Option<String> {
    match input_tail_shortfall(path, info)? {
        InputTailShortfall::Damage {
            short,
            nal,
            window,
            expect,
            got,
        } => format_input_tail_warning(path, info, short, nal, window, expect, got),
        // Callers that only want garbage-in skip seek misses; directory Check logs those separately.
        InputTailShortfall::InconclusiveSeek { .. } => None,
    }
}

fn format_input_tail_warning(
    path: &Path,
    info: &Value,
    short: u64,
    nal: u64,
    window: f64,
    expect: u64,
    got: u64,
) -> Option<String> {
    let declared = video_stream_duration(info)
        .or_else(|| format_duration(info))
        .unwrap_or(0.0);
    let fps = probe_video_fps(info).unwrap_or(0.0);
    let short_s = if fps > 0.0 { short as f64 / fps } else { 0.0 };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("input");
    let nal_note = if nal > 0 {
        format!(", {nal} Invalid NAL/decode lines")
    } else {
        String::new()
    };
    Some(format!(
        "Input bitstream tail: {name} declared {declared:.2}s but last {window:.1}s decoded {got}/{expect} frames (−{short} ≈ {short_s:.2}s{nal_note}) — garbage in; encodes may end early"
    ))
}

/// Declared video duration minus a measured bitstream-tail shortfall (when present).
fn effective_input_video_duration_from_shortfall(
    info: &Value,
    shortfall_frames: Option<u64>,
) -> Option<f64> {
    let declared = video_stream_duration(info).or_else(|| format_duration(info))?;
    let Some(short) = shortfall_frames.filter(|&s| s > 0) else {
        return Some(declared);
    };
    let fps = probe_video_fps(info)?;
    if fps <= 0.0 {
        return Some(declared);
    }
    Some((declared - short as f64 / fps).max(0.0))
}

fn check_pair_inner(
    output_path: &Path,
    input_info: &Value,
    output_info: &Value,
    targets: OutputTargets,
    // Decodable input length when the HEVC tail is truly short; never used alone as the mismatch target (false seeks would High-fail good delivers).
    input_effective_dur_s: Option<f64>,
) -> Option<String> {
    let input_format = format_duration(input_info);
    let output_format = format_duration(output_info);
    let declared_input = match video_stream_duration(input_info).or(input_format) {
        Some(d) => d,
        None => return Some("Input missing duration".into()),
    };
    let effective_input = input_effective_dur_s
        .filter(|e| *e > 0.0 && *e < declared_input - 0.05)
        .unwrap_or(declared_input);
    let output_duration = video_stream_duration(output_info)
        .or(output_format)
        .ok_or_else(|| "Output missing duration".to_string());
    let output_duration = match output_duration {
        Ok(d) => d,
        Err(e) => return Some(e),
    };

    // WebM often copies full source duration into tags while clusters stop early.
    if output_duration > 5.0 {
        let out_codec_early = output_info
            .get("streams")
            .and_then(|s| s.as_array())
            .and_then(|a| {
                a.iter()
                    .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"))
            })
            .and_then(|v| v.get("codec_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (written, premature) =
            written_media_seconds(output_path, Some(output_duration), out_codec_early);
        let slack = STREAM_END_SLACK_S.max(output_duration * STREAM_END_SLACK_FRAC);
        match written {
            None if premature && out_codec_early.eq_ignore_ascii_case("av1") => {
                return Some(format!(
                    "AV1 output unreadable by probe decoder (declared {output_duration:.2}s) — often NVENC seq_level vs libaom; file may still play in NVDEC/dav1d players"
                ));
            }
            None => {
                return Some(format!(
                    "Incomplete output: declared {output_duration:.2}s but no video packets readable"
                ));
            }
            Some(w) if premature || w + slack < output_duration => {
                let bps_note = implied_bitrate_bps(output_info)
                    .map(|b| format!(", size implies {:.1} kbps", b / 1000.0))
                    .unwrap_or_default();
                return Some(format!(
                    "Incomplete output: declared {output_duration:.2}s but video stream ends at ~{w:.2}s{bps_note}"
                ));
            }
            _ => {}
        }
    }

    // Match declared tags (normal encodes), or a shorter deliver that matches a trusted decodable tail. VFR declared duration is the stream timestamp span.
    let match_declared = (declared_input - output_duration).abs() <= DURATION_MATCH_S;
    let match_effective = effective_input < declared_input - 0.05
        && (effective_input - output_duration).abs() <= DURATION_MATCH_S;
    if !match_declared && !match_effective {
        return Some(format!(
            "Duration mismatch: Input={declared_input:.2}s, Output={output_duration:.2}s, Diff={:.2}s",
            (declared_input - output_duration).abs()
        ));
    }

    let (Some(input_video), Some(output_video)) =
        (first_video(input_info), first_video(output_info))
    else {
        return Some("Missing video stream in input or output".into());
    };

    let in_w = input_video
        .get("width")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let in_h = input_video
        .get("height")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_w = output_video
        .get("width")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let out_h = output_video
        .get("height")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if in_w != out_w || in_h != out_h {
        return Some(format!(
            "Resolution mismatch: Input={in_w}x{in_h}, Output={out_w}x{out_h}"
        ));
    }

    let in_alpha = video_has_alpha(input_info);
    let out_alpha = video_has_alpha(output_info);
    let out_codec = output_video
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let out_ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let expect_ext = targets.container_for(in_alpha).ext();
    let expect_names = if in_alpha {
        targets.alpha_video.probe_names()
    } else {
        targets.opaque_video.probe_names()
    };
    let expect_label = if in_alpha {
        targets.alpha_video.label()
    } else {
        targets.opaque_video.label()
    };

    if out_ext != expect_ext {
        return Some(format!(
            "Container mismatch: {} input expects .{expect_ext}, got .{out_ext}",
            if in_alpha { "alpha" } else { "opaque" }
        ));
    }
    if !expect_names.iter().any(|n| *n == out_codec) {
        return Some(format!(
            "Codec mismatch: {} input expects {expect_label}, got {out_codec}",
            if in_alpha { "alpha" } else { "opaque" }
        ));
    }
    if in_alpha && !out_alpha {
        return Some("Alpha mismatch: input has alpha but output does not".into());
    }
    if !in_alpha && out_alpha {
        return Some("Alpha mismatch: opaque input but output has alpha".into());
    }

    let in_audio = streams_of_type(input_info, "audio");
    let out_audio = streams_of_type(output_info, "audio");

    if in_audio.len() != out_audio.len() {
        return Some(format!(
            "Audio stream count mismatch: Input={}, Output={}",
            in_audio.len(),
            out_audio.len()
        ));
    }
    for (i, (ina, outa)) in in_audio.iter().zip(out_audio.iter()).enumerate() {
        if ina.get("channels") != outa.get("channels") {
            return Some(format!(
                "Audio channel mismatch in stream {i}: Input={:?}, Output={:?}",
                ina.get("channels"),
                outa.get("channels")
            ));
        }
    }

    let in_subs = streams_of_type(input_info, "subtitle");
    let out_subs = streams_of_type(output_info, "subtitle");
    if in_subs.len() != out_subs.len() {
        return Some(format!(
            "Subtitle stream count mismatch: Input={}, Output={}",
            in_subs.len(),
            out_subs.len()
        ));
    }

    // CFR keeps the source frame count. VFR→CFR resample changes the count while timestamp duration can still match, so the duration gate above is the VFR authority.
    if !video_uses_timestamp_duration(input_info) && !video_uses_timestamp_duration(output_info) {
        if let (Some(in_n), Some(out_n)) = (
            stream_nb_frames(input_video),
            stream_nb_frames(output_video),
        ) {
            // Pass if output matches tagged input, or a shorter trusted effective frame count.
            let diff_declared = in_n.abs_diff(out_n);
            let eff_n = probe_video_fps(input_info).and_then(|fps| {
                if fps <= 0.0 || effective_input >= declared_input - 0.05 {
                    return None;
                }
                Some((effective_input * fps).round().max(1.0) as u64)
            });
            let match_eff = eff_n.is_some_and(|n| n.abs_diff(out_n) <= NB_FRAMES_SLACK);
            if diff_declared > NB_FRAMES_SLACK && !match_eff {
                return Some(format!(
                "Frame count mismatch: Input={in_n}, Output={out_n}, Diff={diff_declared} (slack {NB_FRAMES_SLACK})"
            ));
            }
        }
    }

    None
}

/// Soft warnings for a structurally OK pair (UI Check Low WARN, not farm `final` hard-fail).
fn check_pair_soft_warnings(input_info: &Value, output_info: &Value) -> Vec<String> {
    let mut out = Vec::new();
    // Same idea as encode_VOD.py: flag huge size cuts, but static desktop can legitimately compress ~95%+.
    if let (Some(in_bps), Some(out_bps)) = (
        implied_bitrate_bps(input_info),
        implied_bitrate_bps(output_info),
    ) {
        if in_bps > 0.0 && out_bps < in_bps * BITRATE_FLOOR_FRAC {
            out.push(format!(
                "Bitrate floor: output {:.1} kbps is below {:.0}% of input {:.1} kbps (may be fine for static footage)",
                out_bps / 1000.0,
                BITRATE_FLOOR_FRAC * 100.0,
                in_bps / 1000.0
            ));
        }
    }
    // Container/format duration can track longer audio while video planes match (hybrid `-shortest`).
    if let (Some(in_fmt), Some(out_fmt)) =
        (format_duration(input_info), format_duration(output_info))
    {
        let fmt_diff = (in_fmt - out_fmt).abs();
        if fmt_diff > 0.1 {
            let in_vid = video_stream_duration(input_info).unwrap_or(in_fmt);
            let out_vid = video_stream_duration(output_info).unwrap_or(out_fmt);
            if (in_vid - out_vid).abs() <= 0.1 {
                out.push(format!(
                    "A/V container skew: format In={in_fmt:.3}s Out={out_fmt:.3}s (video In={in_vid:.3}s Out={out_vid:.3}s)"
                ));
            }
        }
    }
    // A/V start skew (farm mux can leave ~44ms on Linux Matroska); WARN only so cleanup still runs.
    if let (Some(out_v), Some(out_a0)) = (
        streams_of_type(output_info, "video").into_iter().next(),
        streams_of_type(output_info, "audio").into_iter().next(),
    ) {
        if let (Some(vs), Some(aus)) = (stream_start_s(out_v), stream_start_s(out_a0)) {
            let skew = (vs - aus).abs();
            if skew > AV_START_SKEW_S {
                out.push(format!(
                    "A/V start skew: video={vs:.3}s audio={aus:.3}s diff={skew:.3}s (max {AV_START_SKEW_S:.3}s)"
                ));
            }
        }
    }
    out
}

/// Check issue when peak÷avg cannot tell CBR from VBR because the clip is under [`crate::probe::RATE_MODE_MIN_DURATION_S`].
const RATE_MODE_SHORT_MSG: &str = "unable to determine CBR or VBR because the video is too short";

/// Some(message) when this probe's video duration is too short for the CBR/VBR heuristic.
fn rate_mode_short_message(info: &Value) -> Option<&'static str> {
    let dur = video_stream_duration(info).or_else(|| format_duration(info))?;
    rate_mode_too_short(dur).then_some(RATE_MODE_SHORT_MSG)
}

/// Check input/output pairs under the two folders against `slots`.
/// Non-test: one `(None, targets)` entry. Test mode: `(Some(TestN), targets)` per active batch.
/// `only_stems`: when set, only pairs whose [`check_pair_stem`] is in the set (UI selection); `None` = whole folders.
pub fn run_check(
    input_dir: &Path,
    output_dir: &Path,
    slots: &[(Option<TestBatch>, OutputTargets)],
    only_stems: Option<&HashSet<String>>,
) -> Result<CheckReport, String> {
    if !input_dir.is_dir() || !output_dir.is_dir() {
        return Err("input and output folders must both exist".into());
    }
    if slots.is_empty() {
        return Err("check slots must not be empty".into());
    }

    let mut input_files = list_named(input_dir, INPUT_EXTS)?;
    let mut output_files = list_named(output_dir, OUTPUT_EXTS)?;
    if let Some(stems) = only_stems {
        input_files.retain(|f| stems.contains(&check_pair_stem(f)));
        output_files.retain(|f| stems.contains(&check_pair_stem(f)));
    }
    let output_set: HashSet<_> = output_files.iter().cloned().collect();
    let input_stems: HashSet<_> = input_files
        .iter()
        .filter_map(|f| Path::new(f).file_stem()?.to_str().map(|s| s.to_string()))
        .collect();

    let mut report = CheckReport::default();
    let mut input_meta: HashMap<String, Value> = HashMap::new();
    // Outputs already probed in the pair loop, so the leftover pass does not ffprobe them again.
    let mut probed_outputs: HashSet<String> = HashSet::new();
    // Decodable duration when HEVC tags over-claim past a dead tail (one decode per input).
    let mut input_effective_dur: HashMap<String, f64> = HashMap::new();

    for inf in &input_files {
        let in_path = input_dir.join(inf);
        match file_info(&in_path) {
            Ok(info) => {
                match input_tail_shortfall(&in_path, &info) {
                    Some(InputTailShortfall::Damage {
                        short,
                        nal,
                        window,
                        expect,
                        got,
                    }) => {
                        if let Some(msg) = format_input_tail_warning(
                            &in_path, &info, short, nal, window, expect, got,
                        ) {
                            report.issues.push(CheckIssue {
                                input: Some(inf.clone()),
                                output: None,
                                message: msg,
                            });
                        }
                        if let Some(eff) =
                            effective_input_video_duration_from_shortfall(&info, Some(short))
                        {
                            input_effective_dur.insert(inf.clone(), eff);
                        }
                    }
                    Some(InputTailShortfall::InconclusiveSeek { got, expect, nal }) => {
                        // Same Low WARN path as bitrate floor; was console-only via eprintln before.
                        report.issues.push(CheckIssue {
                            input: Some(inf.clone()),
                            output: None,
                            message: format_inconclusive_seek_warning(got, expect, nal),
                        });
                    }
                    None => {}
                }
                // Short clips cannot support the peak÷avg CBR/VBR call; report that instead of a guessed mode.
                if let Some(msg) = rate_mode_short_message(&info) {
                    report.issues.push(CheckIssue {
                        input: Some(inf.clone()),
                        output: None,
                        message: msg.into(),
                    });
                }
                input_meta.insert(inf.clone(), info);
            }
            Err(e) => {
                report.issues.push(CheckIssue {
                    input: Some(inf.clone()),
                    output: None,
                    message: format!("Input probe failed: {e}"),
                });
            }
        }
    }

    // (input, output, input_info, targets for this pair)
    let mut pairs: Vec<(String, String, Value, OutputTargets)> = Vec::new();

    for inf in &input_files {
        let Some(info) = input_meta.get(inf) else {
            continue;
        };
        let has_alpha = video_has_alpha(info);
        for &(batch, slot) in slots {
            let outp = slot.expected_name_for(inf, has_alpha, batch);
            let sibling = slot.expected_name_for(inf, !has_alpha, batch);
            if output_set.contains(&outp) {
                if sibling != outp && output_set.contains(&sibling) {
                    report.issues.push(CheckIssue {
                        input: Some(inf.clone()),
                        output: Some(sibling.clone()),
                        message: format!(
                            "Container mismatch: unexpected leftover {sibling} (expected {outp})"
                        ),
                    });
                }
                pairs.push((inf.clone(), outp, info.clone(), slot));
            } else if sibling != outp && output_set.contains(&sibling) {
                report.issues.push(CheckIssue {
                    input: Some(inf.clone()),
                    output: Some(sibling.clone()),
                    message: format!("Container mismatch: found {sibling}, expected {outp}"),
                });
            } else {
                let kind = slot.kind_label(has_alpha);
                report.issues.push(CheckIssue {
                    input: Some(inf.clone()),
                    output: Some(outp.clone()),
                    message: format!("Missing from output (expected {outp}, {kind})"),
                });
            }
        }
    }

    for outf in &output_files {
        // Strip testN_ so multi-slot outputs still pair to input stems.
        let stem = pair_stem(outf);
        if !input_stems.contains(&stem)
            && !is_chunk_filename(outf)
            && !is_hybrid_plane_filename(outf)
        {
            report.issues.push(CheckIssue {
                input: None,
                output: Some(outf.clone()),
                message: "Missing from input".into(),
            });
        }
    }

    // Farm chunk leftovers: same slice healthcheck as ensure-chunk (High → blocks auto VMAF).
    for outf in &output_files {
        let Some((stem, index, count, _)) = parse_chunk_filename(outf) else {
            continue;
        };
        // Hybrid color plane chunks are `{stem}.color.cNNNofMMM.ivf` — pair to deliver stem.
        let deliver = chunk_deliver_stem(&stem);
        let mut matched: Option<(String, &Value)> = None;
        for (inf, info) in &input_meta {
            let has_alpha = video_has_alpha(info);
            let mut stems = HashSet::new();
            for &(batch, slot) in slots {
                let name = slot.expected_name_for(inf, has_alpha, batch);
                if let Some(s) = Path::new(&name).file_stem().and_then(|s| s.to_str()) {
                    stems.insert(s.to_string());
                }
            }
            if let Some(s) = Path::new(inf).file_stem().and_then(|s| s.to_str()) {
                stems.insert(s.to_string());
            }
            if stems.contains(deliver) {
                matched = Some((inf.clone(), info));
                break;
            }
        }
        let Some((inf, info)) = matched else {
            report.issues.push(CheckIssue {
                input: None,
                output: Some(outf.clone()),
                message: "Missing from input".into(),
            });
            continue;
        };
        let (expect, expect_frames) = match chunk_expect(&input_dir.join(&inf), info, index, count)
        {
            Ok(v) => v,
            Err(e) => {
                report.issues.push(CheckIssue {
                    input: Some(inf),
                    output: Some(outf.clone()),
                    message: e,
                });
                continue;
            }
        };
        if let Err(e) = check_chunk_file_frames(&output_dir.join(outf), expect, Some(expect_frames))
        {
            report.issues.push(CheckIssue {
                input: Some(inf),
                output: Some(outf.clone()),
                message: e,
            });
        }
    }

    for (inf, outp, info, slot) in pairs {
        let out_path = output_dir.join(&outp);
        let input_eff = input_effective_dur.get(&inf).copied();
        match file_info(&out_path) {
            Ok(out_info) => {
                probed_outputs.insert(outp.clone());
                // Same short-clip CBR/VBR limit as the input path; emit once even when several slots share the file.
                if let Some(msg) = rate_mode_short_message(&out_info) {
                    let already = report.issues.iter().any(|issue| {
                        issue.output.as_deref() == Some(outp.as_str()) && issue.message == msg
                    });
                    if !already {
                        report.issues.push(CheckIssue {
                            input: Some(inf.clone()),
                            output: Some(outp.clone()),
                            message: msg.into(),
                        });
                    }
                }
                match check_pair_inner(&out_path, &info, &out_info, slot, input_eff) {
                    None => {
                        report.ok_pairs += 1;
                        // Soft WARN only (Low severity / not default-purge); farm final ignores these.
                        for msg in check_pair_soft_warnings(&info, &out_info) {
                            report.issues.push(CheckIssue {
                                input: Some(inf.clone()),
                                output: Some(outp.clone()),
                                message: msg,
                            });
                        }
                    }
                    Some(msg) => report.issues.push(CheckIssue {
                        input: Some(inf),
                        output: Some(outp),
                        message: msg,
                    }),
                }
            }
            Err(e) => report.issues.push(CheckIssue {
                input: Some(inf),
                output: Some(outp),
                message: format!("Output file error: {e}"),
            }),
        }
    }

    // Outputs with no paired input still get the same short-clip CBR/VBR status.
    for outf in &output_files {
        // Farm chunk/plane leftovers are not delivers; pair Check already healthchecks those slices.
        if probed_outputs.contains(outf)
            || is_chunk_filename(outf)
            || is_hybrid_plane_filename(outf)
        {
            continue;
        }
        let out_path = output_dir.join(outf);
        let Ok(out_info) = file_info(&out_path) else {
            continue;
        };
        if let Some(msg) = rate_mode_short_message(&out_info) {
            report.issues.push(CheckIssue {
                input: None,
                output: Some(outf.clone()),
                message: msg.into(),
            });
        }
    }

    Ok(report)
}

/// Output exists on disk with no matching input stem (`Missing from input`).
pub fn is_orphan_output_issue(issue: &CheckIssue) -> bool {
    issue.input.is_none()
        && issue.output.is_some()
        && issue.message.starts_with("Missing from input")
}

/// Target codec differs from current prefs (file is intact; not a delete candidate).
pub fn is_codec_mismatch_issue(issue: &CheckIssue) -> bool {
    issue.message.starts_with("Codec mismatch:")
}

/// How serious a Check finding is (drives result-window order / color / purge defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckSeverity {
    /// Broken / incomplete encode — purge candidates when an output exists.
    High = 0,
    /// Expected output missing (nothing on disk to purge).
    Medium = 1,
    /// Informational (wrong target codec, orphan output, AV1 probe quirk).
    Low = 2,
}

impl CheckSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
        }
    }
}

/// Classify a Check issue for the results UI.
pub fn check_issue_severity(issue: &CheckIssue) -> CheckSeverity {
    if is_codec_mismatch_issue(issue)
        || is_orphan_output_issue(issue)
        || issue.message.starts_with("AV1 output unreadable")
        || issue.message.starts_with("Bitrate floor:")
        || issue.message.starts_with("A/V start skew:")
        || issue.message.starts_with("A/V container skew:")
        || issue.message.starts_with("Input bitstream tail:")
        || issue.message.starts_with("Inconclusive input-tail seek:")
    {
        CheckSeverity::Low
    } else if issue.message.starts_with("Missing from output")
        || issue.message == RATE_MODE_SHORT_MSG
    {
        CheckSeverity::Medium
    } else {
        CheckSeverity::High
    }
}

/// Short group title for the Check results tree.
pub fn check_issue_category(issue: &CheckIssue) -> &'static str {
    let m = issue.message.as_str();
    if m.starts_with("Codec mismatch") {
        "Codec mismatch"
    } else if m.starts_with("Missing from input") {
        "Outputs without inputs"
    } else if m.starts_with("Missing from output") {
        "Missing from output"
    } else if m.starts_with("Container mismatch") {
        "Container mismatch"
    } else if m.starts_with("Alpha mismatch") {
        "Alpha mismatch"
    } else if m.starts_with("Audio") {
        "Audio mismatch"
    } else if m.starts_with("Subtitle") {
        "Subtitle mismatch"
    } else if m.starts_with("Frame count") {
        "Frame count mismatch"
    } else if m.starts_with("Bitrate floor") {
        "Bitrate floor"
    } else if m.starts_with("A/V start skew") {
        "A/V start skew"
    } else if m.starts_with("A/V container skew") {
        "A/V container skew"
    } else if m.starts_with("Input bitstream tail") {
        "Input bitstream tail"
    } else if m.starts_with("Inconclusive input-tail seek") {
        "Inconclusive input-tail seek"
    } else if m == RATE_MODE_SHORT_MSG {
        "CBR/VBR undetermined"
    } else if m.starts_with("Input probe") {
        "Input probe failed"
    } else if m.starts_with("Output file error") {
        "Output file error"
    } else if m.starts_with("Incomplete") || m.starts_with("AV1 output unreadable") {
        "Incomplete / unreadable"
    } else if m.starts_with("Duration mismatch") {
        "Duration mismatch"
    } else if m.starts_with("Resolution mismatch") {
        "Resolution mismatch"
    } else if m.starts_with("Missing video") {
        "Missing video stream"
    } else if m.contains("duration") || m.contains("Duration") {
        "Duration"
    } else {
        "Other"
    }
}

/// Output basenames that must not be auto-VMAF’d (High/Medium integrity failures).
/// Low severity (codec mismatch, orphans, AV1 quirk) does not block scoring.
pub fn integrity_blocked_outputs(issues: &[CheckIssue]) -> HashSet<String> {
    let mut blocked = HashSet::new();
    for issue in issues {
        if check_issue_severity(issue) == CheckSeverity::Low {
            continue;
        }
        if let Some(name) = &issue.output {
            blocked.insert(name.clone());
        }
    }
    blocked
}

/// True when this issue points at an on-disk output that delete would remove.
/// Skips “Missing from output” and input-only probe failures; codec mismatch / orphans are deletable when selected.
pub fn issue_has_deletable_output(output_dir: &Path, issue: &CheckIssue) -> bool {
    if issue.message.starts_with("Missing from output") {
        return false;
    }
    let Some(name) = &issue.output else {
        return false;
    };
    output_dir.join(name).is_file()
}

/// Issues whose outputs would actually be deleted (for prompting).
/// When `ignore_orphans`, skips outputs that have no matching input stem.
pub fn deletable_issues<'a>(
    output_dir: &Path,
    issues: &'a [CheckIssue],
    ignore_orphans: bool,
) -> Vec<&'a CheckIssue> {
    issues
        .iter()
        .filter(|i| issue_has_deletable_output(output_dir, i))
        .filter(|i| !(ignore_orphans && is_orphan_output_issue(i)))
        .collect()
}

/// When Recycle Bin fails vaguely, probe write-open for the real OS reason (e.g. sharing violation / os error 32).
fn file_delete_block_hint(path: &Path) -> Option<String> {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Err(e) => Some(e.to_string()),
        Ok(_) => None,
    }
}

/// Move a path to the OS Recycle Bin / Trash. Errors if missing or trash fails.
pub fn trash_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("not present on disk".into());
    }
    trash::delete(path).map_err(|e| {
        // Windows IFileOperation often only says "Some operations were aborted" — append the OS lock/share error when present.
        let mut msg = format!("{e}");
        if let Some(hint) = file_delete_block_hint(path) {
            msg = format!("{msg} ({hint})");
        }
        msg
    })
}

/// Permanently remove a file (no Recycle Bin). Errors if missing or remove fails.
pub fn permanent_delete_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("not present on disk".into());
    }
    std::fs::remove_file(path).map_err(|e| format!("{e}"))
}

/// Normalize for Recycle Bin path compares (slash + `\\?\` + case on Windows).
fn norm_trash_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    #[cfg(windows)]
    {
        s.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.replace('\\', "/").to_string()
    }
}

/// Restore a previously recycled file to `original` (Windows / Linux Trash only).
pub fn restore_trashed_file(original: &Path) -> Result<(), String> {
    #[cfg(any(
        windows,
        all(
            unix,
            not(target_os = "macos"),
            not(target_os = "ios"),
            not(target_os = "android")
        )
    ))]
    {
        let want = norm_trash_path(original);
        let items = trash::os_limited::list().map_err(|e| format!("{e}"))?;
        let mut matches: Vec<_> = items
            .into_iter()
            .filter(|i| norm_trash_path(&i.original_path()) == want)
            .collect();
        if matches.is_empty() {
            return Err("not in Recycle Bin".into());
        }
        // Prefer the most recently deleted twin if the same path was trashed more than once.
        matches.sort_by_key(|i| i.time_deleted);
        let item = matches.pop().expect("non-empty matches");
        trash::os_limited::restore_all([item]).map_err(|e| format!("{e}"))
    }
    #[cfg(not(any(
        windows,
        all(
            unix,
            not(target_os = "macos"),
            not(target_os = "ios"),
            not(target_os = "android")
        )
    )))]
    {
        let _ = original;
        Err("Recycle Bin restore is not supported on this OS".into())
    }
}

/// Recycle output files listed on issues (skips “Missing from output”).
/// Returns `(ok_count, fail_count, successfully trashed absolute paths, per-file error lines)` for undo / UI.
pub fn delete_issue_outputs(
    output_dir: &Path,
    issues: &[CheckIssue],
) -> (usize, usize, Vec<PathBuf>, Vec<String>) {
    let mut deleted = 0usize;
    let mut failed = 0usize;
    let mut trashed = Vec::new();
    let mut errors = Vec::new();
    for issue in issues {
        if !issue_has_deletable_output(output_dir, issue) {
            continue;
        }
        let name = issue.output.as_ref().expect("deletable implies output");
        let path = output_dir.join(name);
        let recorded = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        match trash_file(&path) {
            Ok(()) => {
                deleted += 1;
                trashed.push(recorded);
            }
            Err(e) => {
                failed += 1;
                // Keep the OS / trash error text (locked file, access denied, …) for the Check UI.
                errors.push(format!("delete failed ({name}): {e}"));
            }
        }
    }
    (deleted, failed, trashed, errors)
}

/// List video filenames in a folder (non-recursive).
/// Output side skips flat hybrid plane temps (chunks still listed for VMAF).
pub fn list_media(dir: &Path, input_side: bool) -> Vec<PathBuf> {
    let exts = if input_side { INPUT_EXTS } else { OUTPUT_EXTS };
    list_named(dir, exts)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| input_side || !is_hybrid_plane_filename(n))
        .map(|n| dir.join(n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn chunk_check_missing_file() {
        let err = check_chunk_file(Path::new("definitely-missing-chunk.webm"), 1.0).unwrap_err();
        assert!(err.contains("chunk missing"), "{err}");
    }

    #[test]
    fn promote_out_missing_src() {
        let err = promote_out_file(
            Path::new("definitely-missing-vmux.mp4"),
            Path::new("definitely-missing-final.mp4"),
            1.0,
        )
        .unwrap_err();
        assert!(err.contains("promote-out src"), "{err}");
    }

    #[test]
    fn cleanup_removes_known_intermediates() {
        let dir = std::env::temp_dir().join(format!("gigamux_cleanup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stem = "clip";
        let ext = "mp4";
        fs::write(dir.join("clip.c000of002.mp4"), b"x").unwrap();
        fs::write(dir.join("clip.c001of002.mp4"), b"x").unwrap();
        fs::write(dir.join("clip.ffconcat"), b"x").unwrap();
        fs::write(dir.join("clip.vcat.mp4"), b"x").unwrap();
        fs::write(dir.join("clip.seekable.mp4"), b"x").unwrap();
        fs::write(dir.join("clip.vmux.mkv"), b"x").unwrap();
        fs::write(dir.join("clip.vmux.mp4"), b"x").unwrap();
        fs::write(dir.join("clip.mp4"), b"keep").unwrap();
        fs::write(dir.join("clip.c000of002.ivf"), b"x").unwrap();
        fs::write(dir.join("clip.color.c001of002.ivf"), b"x").unwrap();
        fs::write(dir.join("clip.color.ivf"), b"x").unwrap();
        fs::write(dir.join("clip.alpha.ivf"), b"x").unwrap();
        fs::write(dir.join("clip.vmux.webm"), b"x").unwrap();
        fs::write(dir.join("clip.color.ffconcat"), b"x").unwrap();
        let hybrid = dir.join("clip.hybrid");
        fs::create_dir_all(&hybrid).unwrap();
        fs::write(hybrid.join("color.ivf"), b"x").unwrap();
        cleanup_farm_intermediates(&dir, stem, ext, 2).unwrap();
        assert!(!dir.join("clip.c000of002.mp4").exists());
        assert!(!dir.join("clip.c000of002.ivf").exists());
        assert!(!dir.join("clip.color.c001of002.ivf").exists());
        assert!(!dir.join("clip.ffconcat").exists());
        assert!(!dir.join("clip.color.ffconcat").exists());
        assert!(!dir.join("clip.vcat.mp4").exists());
        assert!(!dir.join("clip.seekable.mp4").exists());
        assert!(!dir.join("clip.vmux.mkv").exists());
        assert!(!dir.join("clip.vmux.mp4").exists());
        assert!(!dir.join("clip.vmux.webm").exists());
        assert!(!dir.join("clip.color.ivf").exists());
        assert!(!dir.join("clip.alpha.ivf").exists());
        assert!(!hybrid.exists());
        assert!(dir.join("clip.mp4").exists());
        // Idempotent: second pass (or parallel cleanup) must not fail on already-deleted paths.
        cleanup_farm_intermediates(&dir, stem, ext, 2).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_pair_stem_strips_chunk_and_plane_suffixes() {
        assert_eq!(check_pair_stem("clip.mp4"), "clip");
        assert_eq!(check_pair_stem("test2_clip.webm"), "clip");
        assert_eq!(check_pair_stem("clip.c003of010.mp4"), "clip");
        assert_eq!(check_pair_stem("clip.color.c001of004.ivf"), "clip");
        assert_eq!(check_pair_stem("clip.color.ivf"), "clip");
        assert_eq!(check_pair_stem("clip.alpha.ivf"), "clip");
        assert_eq!(check_pair_stem("clip.vmux.mkv"), "clip");
    }

    #[test]
    fn chunk_filename_accepts_mkv() {
        assert!(is_chunk_filename("a.c000of003.mkv"));
        assert!(is_chunk_filename("a.c000of003.webm"));
        assert!(is_chunk_filename("a.c000of003.ivf"));
        assert!(!is_chunk_filename("a.mp4"));
        assert!(is_hybrid_plane_filename("clip.color.ivf"));
        assert!(is_hybrid_plane_filename("clip.alpha.ivf"));
        assert!(is_hybrid_plane_filename("clip.vmux.webm"));
        assert!(is_hybrid_plane_filename("clip.vmux.mp4"));
        assert!(is_hybrid_plane_filename("clip.vmux.mkv"));
        assert!(!is_hybrid_plane_filename("clip.c000of002.ivf"));
    }

    #[test]
    fn argv_force_overwrite_swaps_n_for_y() {
        let v = argv_force_overwrite(&["ffmpeg".into(), "-n".into(), "-i".into(), "in.mp4".into()]);
        assert_eq!(v[1], "-y");
        let already = argv_force_overwrite(&["ffmpeg".into(), "-y".into(), "out".into()]);
        assert_eq!(already[1], "-y");
    }

    #[test]
    fn input_bitstream_tail_is_low_severity() {
        let issue = CheckIssue {
            input: Some("clip.mp4".into()),
            output: None,
            message: "Input bitstream tail: clip.mp4 declared 10.00s but last 30.0s decoded 100/600 frames (−500 ≈ 8.33s, 12 Invalid NAL/decode lines) — garbage in; encodes may end early".into(),
        };
        assert_eq!(check_issue_severity(&issue), CheckSeverity::Low);
        assert_eq!(check_issue_category(&issue), "Input bitstream tail");
    }

    #[test]
    fn parse_ffmpeg_frame_and_nal() {
        let stderr = "\
[hevc @ 0x1] Invalid NAL unit size (0 > 10).\n\
frame=  10649 fps=145 q=18.0 Lsize=  1KiB\n";
        assert_eq!(parse_ffmpeg_frame_count(stderr), Some(10649));
        assert_eq!(count_nal_lines(stderr), 1);
    }

    #[test]
    fn tail_shortfall_trust_rejects_empty_seek_without_nal() {
        // Mirrors input_tail_shortfall gates: ~28s missing of 30s window, no NAL → seek miss.
        let expect = 1800u64;
        let got = 66u64;
        let short = expect - got;
        let nal = 0u64;
        let max_no_nal_short = ((expect as f64) * 0.25).round().max(2.0) as u64;
        assert!(nal == 0 && short > max_no_nal_short);
        // Real OBS death: small shortfall + NAL.
        let short_real = 60u64;
        let nal_real = 120u64;
        assert!(!(nal_real == 0 && short_real > max_no_nal_short));
        assert!(!(got * 10 < expect && short_real > max_no_nal_short));
    }

    #[test]
    fn inconclusive_seek_issue_is_low_warn() {
        let issue = CheckIssue {
            input: Some("clip.mp4".into()),
            output: None,
            message: format_inconclusive_seek_warning(95, 1800, 0),
        };
        assert_eq!(check_issue_severity(&issue), CheckSeverity::Low);
        assert_eq!(check_issue_category(&issue), "Inconclusive input-tail seek");
        assert!(issue.message.contains("no NAL"));
    }

    #[test]
    fn chunk_empty_rejected() {
        let dir = std::env::temp_dir().join(format!("gigamux_empty_chunk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("clip.c001of002.mp4");
        fs::write(&p, b"").unwrap();
        let err = check_chunk_file(&p, 1.0).unwrap_err();
        assert!(err.contains("chunk stub"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_tiny_fmp4_stub_rejected() {
        // Bad input `-ss` on frag MP4 often leaves ~257B poison files that block `-n`.
        let dir = std::env::temp_dir().join(format!("gigamux_tiny_stub_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("clip.c002of010.mp4");
        fs::write(&p, vec![0u8; 257]).unwrap();
        let err = check_chunk_file(&p, 1.0).unwrap_err();
        assert!(err.contains("chunk stub"), "{err}");
        assert!(err.contains("257"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn frame_shortfall_allows_nal_eof_not_surplus() {
        // Remux/ensure-out: −60 / −1 frames with duration OK (Invalid NAL tail).
        assert!(frame_shortfall_ok(256795, 256855));
        assert!(frame_shortfall_ok(458114, 458115));
        // Surplus still rejected (wrong slice / padded IVF).
        assert!(!frame_shortfall_ok(256856, 256855));
        assert!(!frame_shortfall_ok(458115, 458115));
    }

    fn video_info(r: &str, avg: &str, nb: &str, duration: &str) -> Value {
        serde_json::json!({
            "streams": [{
                "codec_type": "video",
                "r_frame_rate": r,
                "avg_frame_rate": avg,
                "nb_frames": nb,
                "duration": duration
            }],
            "format": { "duration": duration }
        })
    }

    #[test]
    fn vfr_duration_uses_stream_timestamps_not_frame_count() {
        // r=60 and avg=20: nb/r would be 20s, but the timestamp span is 60s.
        let info = video_info("60/1", "20/1", "1200", "60.0");
        assert!(video_uses_timestamp_duration(&info));
        assert!((video_stream_duration(&info).unwrap() - 60.0).abs() < 1e-9);
        // CFR keeps nb_frames/fps even when the container duration is a hair longer.
        let cfr = video_info("60/1", "60/1", "600", "10.02");
        assert!(!video_uses_timestamp_duration(&cfr));
        assert!((video_stream_duration(&cfr).unwrap() - 10.0).abs() < 1e-9);
        // Rate tags can agree while nb_frames/fps still misses the timestamp span.
        let skewed = video_info("20/1", "20/1", "28973", "1436.767");
        assert!(video_uses_timestamp_duration(&skewed));
        assert!((video_stream_duration(&skewed).unwrap() - 1436.767).abs() < 1e-9);
    }

    #[test]
    fn short_clip_reports_cbr_vbr_undetermined() {
        // 1.87s is under the 3s peak÷avg floor, so CBR/VBR cannot be judged.
        let short = video_info("60/1", "60/1", "112", "1.87");
        assert_eq!(rate_mode_short_message(&short), Some(RATE_MODE_SHORT_MSG));
        let long = video_info("60/1", "60/1", "600", "10.0");
        assert_eq!(rate_mode_short_message(&long), None);
        let issue = CheckIssue {
            input: Some("clip.mp4".into()),
            output: None,
            message: RATE_MODE_SHORT_MSG.into(),
        };
        assert_eq!(check_issue_severity(&issue), CheckSeverity::Medium);
        assert_eq!(check_issue_category(&issue), "CBR/VBR undetermined");
    }

    #[test]
    fn last_chunk_duration_shortfall_matches_nal_tail() {
        // Typical NAL/EOF tail: expect 94.017s, got 90.300s (−3.717s within input-tail window).
        let slack = CHUNK_DUR_SLACK_S;
        assert!(duration_shortfall_ok(90.300, 94.017, slack));
        // Surplus / wrong longer slice.
        assert!(!duration_shortfall_ok(98.0, 94.017, slack));
        // Truncated too hard (beyond 25% / 30s window).
        assert!(!duration_shortfall_ok(10.0, 94.017, slack));
    }

    #[test]
    fn frames_v_from_argv_reads_slice_count() {
        let argv = ["ffmpeg", "-i", "in.mp4", "-frames:v", "10907", "out.mp4"]
            .map(str::to_string)
            .to_vec();
        assert_eq!(frames_v_from_argv(&argv), Some(10907));
        assert_eq!(
            frames_v_from_argv(&["ffmpeg".into(), "-i".into(), "in.mp4".into()]),
            None
        );
    }

    #[test]
    fn cfr_expect_frames_skips_vfr_timestamp_span() {
        // Whole CFR count: 10s at 60fps.
        assert_eq!(cfr_expect_frames(10.0, 60.0), Some(600));
        // Timestamp span whose frame product is not an integer is the VFR case.
        assert_eq!(cfr_expect_frames(10.02, 60.0), None);
    }
}
