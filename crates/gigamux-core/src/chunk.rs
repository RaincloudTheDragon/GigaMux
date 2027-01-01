//! Farm chunk split / naming / ffconcat helpers (based off old vod_chunkutil.py).

use std::path::{Path, PathBuf};

use regex::Regex;

/// Rough input `-ss` pad (seconds) before the exact frame cut — speeds demux; trim still exact.
pub const CHUNK_SEEK_PAD_S: f64 = 1.0;

/// Absolute max farm encode / VMAF part count (`cNNNofMMM` still fits `:03`).
pub const FARM_CHUNK_MAX: u32 = 128;

/// Target seconds per farm encode chunk for [`farm_auto_chunks`] (~3 min).
pub const FARM_CHUNK_TARGET_S: f64 = 180.0;

/// Auto chunk count: `ceil(duration / 180s)`, clamped to `1..=max_chunks` (`max` capped at [`FARM_CHUNK_MAX`]).
/// Bad/unknown duration falls back to `max_chunks` (caller's ceiling).
pub fn farm_auto_chunks(duration_s: f64, max_chunks: u32) -> u32 {
    let max = max_chunks.clamp(1, FARM_CHUNK_MAX);
    if !duration_s.is_finite() || duration_s <= 0.0 {
        return max;
    }
    let n = (duration_s / FARM_CHUNK_TARGET_S).ceil() as u32;
    n.clamp(1, max)
}

/// `{stem}.c000of004.mp4` style name (0-based index).
pub fn chunk_output_name(stem: &str, index: u32, count: u32, ext: &str) -> String {
    let ext = ext.trim_start_matches('.');
    format!("{stem}.c{index:03}of{count:03}.{ext}")
}

/// Map a parsed chunk stem to the deliver stem (`{stem}.color` hybrid QSV plane → `{stem}`).
pub fn chunk_deliver_stem(stem: &str) -> &str {
    stem.strip_suffix(".color").unwrap_or(stem)
}

/// Hybrid alpha plane: `{stem}.alpha.ivf` or deliver-stem `{stem}.cNNNofMMM.ivf` (luma = α).
pub fn is_hybrid_alpha_plane_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".alpha.ivf") {
        return true;
    }
    if let Some((stem, _, _, ext)) = parse_chunk_filename(name) {
        return ext.eq_ignore_ascii_case("ivf") && !stem.to_ascii_lowercase().ends_with(".color");
    }
    false
}

/// Hybrid color plane: `{stem}.color.ivf` or `{stem}.color.cNNNofMMM.ivf`.
pub fn is_hybrid_color_plane_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".color.ivf") {
        return true;
    }
    if let Some((stem, _, _, ext)) = parse_chunk_filename(name) {
        return ext.eq_ignore_ascii_case("ivf") && stem.to_ascii_lowercase().ends_with(".color");
    }
    false
}

fn strip_ascii_suffix<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let n = name.as_bytes();
    let s = suffix.as_bytes();
    if n.len() < s.len() {
        return None;
    }
    let tail = &n[n.len() - s.len()..];
    if tail.eq_ignore_ascii_case(s) {
        Some(&name[..name.len() - s.len()])
    } else {
        None
    }
}

/// Sibling plane for hybrid thumbs (`color.ivf` ↔ `alpha.ivf`, or matching chunk pair), when present.
pub fn hybrid_plane_mate(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let dir = path.parent()?;
    if let Some((stem, idx, count, ext)) = parse_chunk_filename(name) {
        if !ext.eq_ignore_ascii_case("ivf") {
            return None;
        }
        let mate = if stem.to_ascii_lowercase().ends_with(".color") {
            dir.join(chunk_output_name(
                chunk_deliver_stem(&stem),
                idx,
                count,
                "ivf",
            ))
        } else {
            dir.join(chunk_output_name(
                &format!("{stem}.color"),
                idx,
                count,
                "ivf",
            ))
        };
        return mate.is_file().then_some(mate);
    }
    if let Some(stem) = strip_ascii_suffix(name, ".color.ivf") {
        let mate = dir.join(format!("{stem}.alpha.ivf"));
        return mate.is_file().then_some(mate);
    }
    if let Some(stem) = strip_ascii_suffix(name, ".alpha.ivf") {
        let mate = dir.join(format!("{stem}.color.ivf"));
        return mate.is_file().then_some(mate);
    }
    None
}

/// Inverse of [`chunk_output_name`]: `(deliver_stem, index, count, ext)`.
/// Stem is the final deliver basename without `.cNNNofMMM` — not `Path::file_stem()`, which keeps the chunk tag.
pub fn parse_chunk_filename(name: &str) -> Option<(String, u32, u32, String)> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        // IVF = farm hybrid alpha/color plane chunks (same stem.cNNNofMMM layout as opaque).
        Regex::new(r"(?i)^(.+)\.c(\d{3})of(\d{3})\.(mp4|webm|mkv|ivf)$").expect("chunk name regex")
    });
    let caps = re.captures(name)?;
    let stem = caps.get(1)?.as_str().to_string();
    let index: u32 = caps.get(2)?.as_str().parse().ok()?;
    let count: u32 = caps.get(3)?.as_str().parse().ok()?;
    let ext = caps.get(4)?.as_str().to_string();
    if stem.is_empty() || count == 0 || index >= count {
        return None;
    }
    Some((stem, index, count, ext))
}

/// Contiguous frame slices; last chunk absorbs remainder. Returns `(start_frame, frame_count)`.
pub fn chunk_frame_range(total_frames: u64, index: u32, count: u32) -> Result<(u64, u64), String> {
    if count < 1 {
        return Err("chunk count must be >= 1".into());
    }
    if total_frames < 1 {
        return Err("total_frames must be >= 1".into());
    }
    if index >= count {
        return Err(format!(
            "chunk index {index} out of range for count {count}"
        ));
    }
    if count == 1 {
        return Ok((0, total_frames));
    }
    let base = total_frames / u64::from(count);
    let start = u64::from(index) * base;
    if index == count - 1 {
        Ok((start, total_frames - start))
    } else {
        Ok((start, base))
    }
}

/// Equal-duration slices; last chunk absorbs remainder. Returns `(start_s, dur_s)`.
pub fn chunk_time_range(duration: f64, index: u32, count: u32) -> Result<(f64, f64), String> {
    if count < 1 {
        return Err("chunk count must be >= 1".into());
    }
    if index >= count {
        return Err(format!(
            "chunk index {index} out of range for count {count}"
        ));
    }
    if count == 1 {
        return Ok((0.0, duration));
    }
    let base = duration / f64::from(count);
    let start = f64::from(index) * base;
    if index == count - 1 {
        Ok((start, (duration - start).max(0.0)))
    } else {
        Ok((start, base))
    }
}

/// Prefer `nb_frames` when valid; else `round(duration * fps)`.
pub fn estimate_total_frames(duration_s: f64, fps: f64, nb_frames: Option<u64>) -> Option<u64> {
    if let Some(n) = nb_frames {
        if n > 0 {
            return Some(n);
        }
    }
    if fps > 0.0 && duration_s > 0.0 {
        return Some((duration_s * fps).round().max(1.0) as u64);
    }
    None
}

/// Parse ffprobe `r_frame_rate` (`60/1` or `59.94`) to float fps.
pub fn parse_fps(r_frame_rate: &str) -> Option<f64> {
    let s = r_frame_rate.trim();
    if s.is_empty() || s == "0/0" || s.eq_ignore_ascii_case("N/A") {
        return None;
    }
    if let Some((num, den)) = s.split_once('/') {
        let den_f: f64 = den.parse().ok()?;
        if den_f == 0.0 {
            return None;
        }
        let num_f: f64 = num.parse().ok()?;
        return Some(num_f / den_f);
    }
    s.parse().ok()
}

/// Same threshold as UI `frame_timing`: treat r≈avg as CFR.
pub fn fps_rates_agree(r: f64, avg: f64) -> bool {
    (r - avg).abs() <= 0.05_f64.max(r * 0.002)
}

/// Usable ffprobe rate string (`60/1`), or None for empty / `0/0` / unparsable.
fn usable_rate_str(raw: Option<&str>) -> Option<&str> {
    let s = raw?.trim();
    if parse_fps(s).is_some() {
        Some(s)
    } else {
        None
    }
}

/// Pick the rate string for CFR `-r` / timescale: keep `r` when it agrees with `avg`; prefer `avg` when they disagree (phone tags often set `r=120/1` while avg≈30).
pub fn choose_fps_rate_str(r: Option<&str>, avg: Option<&str>) -> Option<String> {
    let r_s = usable_rate_str(r);
    let avg_s = usable_rate_str(avg);
    match (r_s, avg_s) {
        (Some(rr), Some(aa)) => {
            let r_f = parse_fps(rr)?;
            let a_f = parse_fps(aa)?;
            if fps_rates_agree(r_f, a_f) {
                Some(rr.to_string())
            } else {
                Some(aa.to_string())
            }
        }
        (Some(rr), None) => Some(rr.to_string()),
        (None, Some(aa)) => Some(aa.to_string()),
        (None, None) => None,
    }
}

/// Float fps from the same chooser as [`choose_fps_rate_str`].
pub fn choose_fps_f64(r: Option<&str>, avg: Option<&str>) -> Option<f64> {
    choose_fps_rate_str(r, avg).as_deref().and_then(parse_fps)
}

/// Timestamp span of frames `[start_frame, start_frame+frame_count)`. The last slice runs to `duration_s` measured from the first presentation time, so chunk lengths sum to the source timeline.
pub fn vfr_chunk_duration_s(
    pts: &[f64],
    start_frame: u64,
    frame_count: u64,
    duration_s: f64,
) -> Option<f64> {
    let start = usize::try_from(start_frame).ok()?;
    let end = start.checked_add(usize::try_from(frame_count).ok()?)?;
    if frame_count == 0 || start >= pts.len() || end > pts.len() || duration_s <= 0.0 {
        return None;
    }
    let origin = *pts.first()?;
    if end == pts.len() {
        let start_s = (pts[start] - origin).max(0.0);
        return Some(duration_s - start_s).filter(|d| *d > 0.0);
    }
    let dur = pts[end] - pts[start];
    (dur > 0.0).then_some(dur)
}

/// Presentation time of `frame`, or None when the packet list is short.
pub fn vfr_pts_at(pts: &[f64], frame: u64) -> Option<f64> {
    pts.get(usize::try_from(frame).ok()?).copied()
}

/// Ordered chunk paths for a stem.
pub fn list_chunk_paths(output_dir: &Path, stem: &str, count: u32, ext: &str) -> Vec<PathBuf> {
    (0..count)
        .map(|i| output_dir.join(chunk_output_name(stem, i, count, ext)))
        .collect()
}

/// Write an ffconcat list with per-file `duration=` lines (video-led joins).
///
/// Paths in the same directory as `list_path` are written as basenames so mixed-OS Flamenco workers can open the list without Windows/Linux absolute prefixes.
pub fn write_ffconcat(
    chunk_paths: &[PathBuf],
    durations_s: &[f64],
    list_path: &Path,
) -> Result<(), String> {
    if chunk_paths.len() != durations_s.len() {
        return Err("ffconcat paths/durations length mismatch".into());
    }
    let list_parent = list_path.parent();
    let mut lines = vec!["ffconcat version 1.0".to_string()];
    for (p, dur) in chunk_paths.iter().zip(durations_s.iter()) {
        // Prefer basename when the chunk sits next to the list (farm-safe).
        let same_dir = match (list_parent, p.parent()) {
            (Some(lp), Some(pp)) => lp == pp,
            _ => false,
        };
        let ap = if same_dir {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned())
        } else {
            p.canonicalize()
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .replace('\\', "/")
        }
        .replace('\'', r"'\''");
        lines.push(format!("file '{ap}'"));
        if *dur > 0.0 {
            lines.push(format!("duration {dur:.6}"));
        }
    }
    let body = lines.join("\n") + "\n";
    if let Some(parent) = list_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("ffconcat mkdir: {e}"))?;
    }
    std::fs::write(list_path, body).map_err(|e| format!("ffconcat write: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_range_last_absorbs_remainder() {
        assert_eq!(chunk_frame_range(100, 0, 3).unwrap(), (0, 33));
        assert_eq!(chunk_frame_range(100, 1, 3).unwrap(), (33, 33));
        assert_eq!(chunk_frame_range(100, 2, 3).unwrap(), (66, 34));
    }

    #[test]
    fn chunk_name_format() {
        assert_eq!(
            chunk_output_name("sample.ts", 0, 4, "mp4"),
            "sample.ts.c000of004.mp4"
        );
    }

    #[test]
    fn parse_chunk_filename_round_trip() {
        let name = chunk_output_name("sample.ts", 2, 4, "mp4");
        let (stem, index, count, ext) = parse_chunk_filename(&name).expect("parse");
        assert_eq!(stem, "sample.ts");
        assert_eq!(index, 2);
        assert_eq!(count, 4);
        assert_eq!(ext, "mp4");
        assert_eq!(chunk_output_name(&stem, index, count, &ext), name);
        assert!(parse_chunk_filename("sample.ts.mp4").is_none());
        assert!(parse_chunk_filename("sample.ts.c004of004.mp4").is_none());
        let ivf = chunk_output_name("clip", 0, 2, "ivf");
        let (s, i, c, e) = parse_chunk_filename(&ivf).expect("ivf chunk");
        assert_eq!((s.as_str(), i, c, e.as_str()), ("clip", 0, 2, "ivf"));
    }

    #[test]
    fn time_range_estimate() {
        let (s, d) = chunk_time_range(120.0, 0, 4).unwrap();
        assert!((s - 0.0).abs() < 1e-9 && (d - 30.0).abs() < 1e-9);
        let (s, d) = chunk_time_range(120.0, 3, 4).unwrap();
        assert!((s - 90.0).abs() < 1e-9 && (d - 30.0).abs() < 1e-9);
    }

    #[test]
    fn vfr_chunk_span_follows_timestamps_not_average_fps() {
        // Uneven gaps: two fast frames, then a slow one. Average fps would mis-size the first slice.
        let pts = [0.0, 0.02, 0.04, 0.20, 0.22];
        let first = vfr_chunk_duration_s(&pts, 0, 2, 0.24).unwrap();
        let last = vfr_chunk_duration_s(&pts, 2, 3, 0.24).unwrap();
        assert!((first - 0.04).abs() < 1e-9);
        assert!((last - 0.20).abs() < 1e-9);
        assert!((first + last - 0.24).abs() < 1e-9);
    }

    #[test]
    fn farm_auto_chunks_scales_and_caps() {
        assert_eq!(farm_auto_chunks(30.0, 128), 1);
        assert_eq!(farm_auto_chunks(180.0, 128), 1);
        assert_eq!(farm_auto_chunks(181.0, 128), 2);
        // 3.5h → 70 at max 128; still 32 when max is 32.
        assert_eq!(farm_auto_chunks(3.5 * 3600.0, 128), 70);
        assert_eq!(farm_auto_chunks(3.5 * 3600.0, 32), 32);
        assert_eq!(farm_auto_chunks(0.0, 64), 64);
        assert_eq!(farm_auto_chunks(f64::NAN, 8), 8);
        assert_eq!(farm_auto_chunks(100.0, 999), 1); // max clamped to 128, still 1 for 100s
    }

    #[test]
    fn choose_fps_keeps_r_when_cfr() {
        assert_eq!(
            choose_fps_rate_str(Some("60/1"), Some("60/1")).as_deref(),
            Some("60/1")
        );
        assert!((choose_fps_f64(Some("60/1"), Some("60/1")).unwrap() - 60.0).abs() < 1e-9);
        // Tiny NTSC drift still agrees → keep r.
        assert_eq!(
            choose_fps_rate_str(Some("30000/1001"), Some("29.97")).as_deref(),
            Some("30000/1001")
        );
    }

    #[test]
    fn choose_fps_prefers_avg_when_phone_vfr_tag() {
        // Phone: r_frame_rate=120/1 vs avg≈30 → encode must not CFR at 120.
        assert_eq!(
            choose_fps_rate_str(Some("120/1"), Some("30/1")).as_deref(),
            Some("30/1")
        );
        assert_eq!(
            choose_fps_rate_str(Some("120/1"), Some("34740000/1158503")).as_deref(),
            Some("34740000/1158503")
        );
        assert!((choose_fps_f64(Some("120/1"), Some("30/1")).unwrap() - 30.0).abs() < 1e-9);
    }
}
