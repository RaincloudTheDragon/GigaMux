//! GigaMux native desktop shell (egui/eframe — no webview).
// Release builds are a GUI app: no console window next to the egui viewport.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WindowHandle,
};

mod app_icon;
#[cfg(windows)]
mod taskbar_progress;
mod ffmpeg_idle_pause;
#[cfg(any(windows, target_os = "linux"))]
mod tray;

/// Cached eframe window/display handles so rfd can `set_parent` from any UI path.
struct NativeDialogParent {
    window: RawWindowHandle,
    display: RawDisplayHandle,
}

// Safety: handles are only used on the UI thread while the eframe window still exists.
impl HasWindowHandle for NativeDialogParent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        unsafe { Ok(WindowHandle::borrow_raw(self.window)) }
    }
}

impl HasDisplayHandle for NativeDialogParent {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        unsafe { Ok(DisplayHandle::borrow_raw(self.display)) }
    }
}

use gigamux_core::check::{
    check_issue_category, check_issue_severity, delete_issue_outputs, integrity_blocked_outputs,
    is_chunk_filename, issue_has_deletable_output, list_media, permanent_delete_file,
    check_pair_stem, restore_trashed_file, run_check, trash_file, CheckIssue, CheckReport,
    CheckSeverity,
};
use gigamux_core::chunk::{chunk_time_range, farm_auto_chunks, FARM_CHUNK_MAX};
use gigamux_core::encode::{
    build_farm_chunked_job, build_farm_ffmpeg_argv, build_farm_hybrid_job, farm_integrity_for_chunked,
    farm_integrity_for_hybrid, farm_integrity_for_single, farm_vmaf_spec, run_batch,
    write_farm_ffconcat, write_farm_hybrid_ffconcats, EncodeEvent, EncodeOptions, FarmEncodeRequest,
};
use gigamux_core::flamenco::{
    cancel_exec_mode_for_manager_version, delete_worker_tag, deploy_gigamux_manager,
    cleanup_farm_probe_out_dir, discover_manager, export_worker_yamls, farm_probe_out_dir,
    worker_task_types_plaintext, farm_slot_use_hardware, farm_task_type_for_slot, fetch_job_status,
    fetch_job_tasks, fetch_worker_tags,
    fetch_task_log, fetch_workers, flamenco_job_terminal, flamenco_script_hint,
    infer_twoway_local_prefix, local_gigamux_js_present, make_gigamux_chunked_job, FarmChunkPrep,
    make_gigamux_encode_job, make_gigamux_hybrid_job, make_gigamux_probe_job,
    make_gigamux_vmaf_job, manager_web_url, merge_farm_probe_dir, normalize_check_exe_path,
    pick_log_task, pin_worker_for_probe, ping_manager, recommend_task_types_from_reports,
    resolve_flamenco_check_exe, restore_worker_tags_after_probe, submit_job,
    worker_status_probeable, CancelExecMode,
    FarmProbeInventory, FarmProbeTaskTypeReport, FarmVmafMode, FarmVmafSpec, FlamencoTwoway,
    ProbeWorkerPin, WorkerTaskTypeRecommendation, CAPABILITY_TASK_TYPES,
    FARM_JOB_PRIORITY_DEFAULT, FARM_JOB_PRIORITY_MAX, FARM_JOB_PRIORITY_MIN, FARM_VMAF_JOB_PRIORITY,
};
use gigamux_core::wants_qsv_alpha_hybrid;
use gigamux_core::ffmpeg_active::{
    active_ffmpeg_pid, begin_tool_shutdown, install_kill_on_close_job, kill_process_tree,
};
use gigamux_core::vmaf::{
    hide_vmaf_sidecars, libvmaf_available, purge_unused_vmaf_sidecars, read_vmaf_sidecar, run_vmaf,
    vmaf_sidecar_path, VmafEvent, VmafReport,
};
use gigamux_core::gpu::{probe_local_encoders, GpuChoice, HwCatalog, NvencGeneration};
use gigamux_core::job_log;
use gigamux_core::prefs::{self, EncodeSlot, Prefs};
use gigamux_core::preview_cache::{self, PersistedPreviewCache, PersistedPreviewEntry};
use gigamux_core::probe::{
    codec_heat, codec_tag, container_heat, enrich_summary_bitrates, file_info, format_bytes,
    format_length, format_mtime, media_summary_fast, pix_fmt_chip_tag, pix_fmt_heat,
    rate_mode_chip_tag,
    rate_mode_heat, size_delta, thumbnail_rgba, truncate_cli_err, video_has_alpha, FrameTiming,
    MediaSummary, RgbaThumb, SizeDelta, THUMB_FMT, THUMB_H, THUMB_W,
};
use gigamux_core::targets::{
    audio_encode_for, audio_must_recode, cycle_alpha_container, cycle_opaque_container, pair_stem,
    pix_fmt_convert_warning, strip_test_prefix, AlphaVideo, AudioEncode, OpaqueVideo, OutContainer,
    TestBatch,
};

/// Live dual-bar encode progress (current file + whole batch).
struct EncodeProgress {
    total_files: usize,
    total_duration_s: f64,
    file_index: usize,
    file_total: usize,
    file_name: String,
    file_duration_s: f64,
    file_out_time_s: f64,
    /// Sum of durations for files that finished (ok or failed) this batch.
    completed_duration_s: f64,
    batch_started: Instant,
    file_started: Instant,
    /// Live source frame at current out-time (center preview during encode).
    live_texture: Option<egui::TextureHandle>,
}

impl EncodeProgress {
    fn file_frac(&self) -> f32 {
        if self.file_duration_s > 0.05 {
            (self.file_out_time_s / self.file_duration_s).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    fn batch_frac(&self) -> f32 {
        if self.total_duration_s > 0.05 {
            let done = self.completed_duration_s + self.file_out_time_s.min(self.file_duration_s);
            (done / self.total_duration_s).clamp(0.0, 1.0) as f32
        } else if self.total_files > 0 {
            let done = (self.file_index.saturating_sub(1)) as f64 + self.file_frac() as f64;
            (done / self.total_files as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    /// Rufus-style `elapsed / ~remaining` (or `elapsed / —` until enough progress).
    fn time_label(elapsed: f64, frac: f32) -> String {
        let rem = if frac > 0.02 {
            let eta = elapsed * ((1.0 - frac as f64) / frac as f64);
            format!("~{}", format_length(eta))
        } else {
            "—".into()
        };
        format!("{} / {rem}", format_length(elapsed))
    }

    fn file_label(&self) -> String {
        Self::time_label(self.file_started.elapsed().as_secs_f64(), self.file_frac())
    }

    fn batch_label(&self) -> String {
        Self::time_label(self.batch_started.elapsed().as_secs_f64(), self.batch_frac())
    }
}

fn main() -> eframe::Result<()> {
    // Windows: job KILL_ON_JOB_CLOSE so preview ffmpeg/ffprobe die if the process exits without unwinding.
    install_kill_on_close_job();
    // Adobe-style: Alt held while launching → ask to purge prefs (before the window eats focus).
    let ask_purge_prefs = alt_held_at_launch();
    eframe::run_native(
        "GigaMux",
        native_options(),
        Box::new(move |_cc| Ok(Box::new(GigaMuxApp::new(ask_purge_prefs)))),
    )
}

/// Viewport + DnD defaults; Unix may force X11 when `GIGAMUX_X11=1` (Wayland-first otherwise).
fn native_options() -> eframe::NativeOptions {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(MAIN_INNER_SIZE)
            .with_title("GigaMux")
            .with_icon({
                let (rgba, w, h) = app_icon::rgba();
                egui::IconData { rgba, width: w, height: h }
            })
            // Required on Windows — otherwise dropped_files stays empty.
            .with_drag_and_drop(true),
        ..Default::default()
    };
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        options
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Wayland-first. Opt into XWayland (file DnD / smb patch) with GIGAMUX_X11=1 when needed.
        let mut options = options;
        if prefer_x11_backend() {
            use winit::platform::x11::EventLoopBuilderExtX11;
            options.event_loop_builder = Some(Box::new(|b| {
                b.with_x11();
            }));
        }
        options
    }
}

/// Opt-in X11/XWayland (`GIGAMUX_X11=1`) for stock winit file DnD. Default: native Wayland.
#[cfg(all(unix, not(target_os = "macos")))]
fn prefer_x11_backend() -> bool {
    if std::env::var_os("GIGAMUX_X11").is_none() {
        return false;
    }
    if std::env::var_os("DISPLAY").is_none() {
        return false;
    }
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::remove_var("WAYLAND_SOCKET");
    if std::env::var_os("EGL_PLATFORM").as_deref() == Some(std::ffi::OsStr::new("wayland")) {
        std::env::remove_var("EGL_PLATFORM");
    }
    true
}

/// True when Alt/Option is down at process start (prefs-purge offer).
fn alt_held_at_launch() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU};
        // High bit set ⇒ key currently down.
        unsafe { GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000 != 0 }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // XQueryKeymap on DISPLAY (XWayland under Plasma).
        x11_alt_down()
    }
    #[cfg(all(not(windows), not(all(unix, not(target_os = "macos")))))]
    {
        false
    }
}

enum JobKind {
    Encode,
    Check,
    Vmaf,
    /// Background Flamenco batch submit (progress bar; UI stays responsive).
    FarmSubmit,
}

/// Left-rail category in the Settings second window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Encode,
    Files,
}

fn settings_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("gigamux_settings")
}

fn check_results_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("gigamux_check_results")
}

fn farm_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("gigamux_farm_panel")
}

/// Default inner sizes for OS viewports (must match ViewportBuilder).
const MAIN_INNER_SIZE: egui::Vec2 = egui::vec2(1100.0, 700.0);
const SETTINGS_INNER_SIZE: egui::Vec2 = egui::vec2(560.0, 420.0);
const FARM_INNER_SIZE: egui::Vec2 = egui::vec2(760.0, 460.0);
const CHECK_INNER_SIZE: egui::Vec2 = egui::vec2(640.0, 480.0);

/// Outer-position so `child_size` is centered in `area` (global points); clamp to stay inside.
fn center_pos(area: egui::Rect, child_size: egui::Vec2) -> egui::Pos2 {
    let mut pos = area.center() - child_size * 0.5;
    let max_x = area.max.x - child_size.x;
    let max_y = area.max.y - child_size.y;
    if max_x >= area.min.x {
        pos.x = pos.x.clamp(area.min.x, max_x);
    }
    if max_y >= area.min.y {
        pos.y = pos.y.clamp(area.min.y, max_y);
    }
    pos
}

/// Center point for a child OS window over the ROOT outer rect (call from main update).
/// Prefer `ViewportBuilder::with_position` on the raise frame; `OuterPosition` before `show_viewport_immediate` races the OS default and flickers.
fn centered_on_parent(ctx: &egui::Context, child_inner: egui::Vec2) -> Option<egui::Pos2> {
    ctx.input(|i| i.viewport().outer_rect)
        .map(|parent| center_pos(parent, child_inner))
}

/// Bundled Flamenco mark (Manager web `flamenco.png`).
const FLAMENCO_LOGO_PNG: &[u8] = include_bytes!("../assets/flamenco.png");

/// Color for a Check severity row / header.
fn check_severity_color(sev: CheckSeverity) -> egui::Color32 {
    match sev {
        CheckSeverity::High => egui::Color32::from_rgb(220, 90, 90),
        CheckSeverity::Medium => egui::Color32::from_rgb(220, 160, 70),
        CheckSeverity::Low => egui::Color32::from_rgb(200, 180, 70),
    }
}

/// Progress from a background Flamenco submit batch.
enum FarmSubmitEvent {
    Log(String),
    Started { total: usize },
    /// About to build/submit this input (`index` is 1-based).
    Item {
        index: usize,
        total: usize,
        name: String,
    },
    /// One job POSTed — UI must `track_farm_job`.
    Tracked {
        job_id: String,
        name: String,
        out_name: String,
        want_separate_vmaf: bool,
    },
    /// Current item finished (ok / skip / fail) — advances the progress fill.
    ItemDone,
}

/// Progress from background Probe Farm (pin/submit, tag restore, final recommend).
enum ProbeFarmEvent {
    Log(String),
    /// Prefs inventory refreshed from share JSON at probe start.
    PrefsMerge(FarmProbeInventory),
    /// One probe job POSTed; UI must `track_farm_job` with the pin.
    JobSubmitted {
        job_id: String,
        name: String,
        out_name: String,
        pin: ProbeWorkerPin,
    },
    /// Pin/submit wave finished (ok may be 0).
    SubmitDone {
        ok: usize,
        failed: usize,
        total: usize,
        script_hint: Option<String>,
    },
    /// Fatal setup before the pin loop (list workers, probe dir, …).
    Error(String),
    /// One worker's gm-… pin restored/deleted after a terminal probe job.
    RestoreDone {
        host: String,
        tag_name: String,
        result: Result<(), String>,
    },
    /// Merge + recommend + cleanup finished; UI opens the YAML dialog.
    ApplyReady {
        from_disk: Result<FarmProbeInventory, String>,
        report: Result<FarmProbeTaskTypeReport, String>,
        cleanup: Result<(), String>,
    },
}

/// Result of "deliver already on disk" during Flamenco encode submit.
enum ExistingDeliverOutcome {
    /// No encode, no VMAF (Off, or already scored).
    Skipped,
    /// VMAF-only job POSTed (Attached/Separate when output exists).
    VmafSubmitted,
    Failed,
}

/// Session-log suffix when farm VMAF is split into temporal parts.
fn farm_vmaf_parts_suffix(spec: &FarmVmafSpec) -> String {
    if spec.parts.is_empty() {
        String::new()
    } else {
        format!("; VMAF ×{} parts", spec.parts.len())
    }
}

/// Skip encode when the deliver exists; if farm VMAF ≠ Off, submit a VMAF-only job instead.
fn farm_submit_existing_deliver(
    farm_vmaf: FarmVmafMode,
    input: &Path,
    output: &Path,
    out_name: &str,
    item_label: &str,
    url: &str,
    exe: Option<&str>,
    check_exe: &str,
    twoway: Option<FlamencoTwoway<'_>>,
    vmaf_parts: u32,
    submit_paused: bool,
    tx: &mpsc::Sender<AppEvent>,
) -> ExistingDeliverOutcome {
    if farm_vmaf == FarmVmafMode::Off {
        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
            "Flamenco skip (exists): {out_name}"
        ))));
        return ExistingDeliverOutcome::Skipped;
    }
    if read_vmaf_sidecar(&vmaf_sidecar_path(output)).is_some() {
        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
            "Flamenco skip (exists, already scored): {out_name}"
        ))));
        return ExistingDeliverOutcome::Skipped;
    }
    let spec = farm_vmaf_spec(input, output, vmaf_parts);
    let parts_note = farm_vmaf_parts_suffix(&spec);
    let mut job = match make_gigamux_vmaf_job(
        format!("GigaMux VMAF {out_name}"),
        exe,
        &[spec],
        twoway,
        check_exe,
    ) {
        Ok(j) => j,
        Err(e) => {
            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                "Flamenco VMAF-only (exists) job: {e}"
            ))));
            return ExistingDeliverOutcome::Failed;
        }
    };
    job.set_submit_paused(submit_paused);
    job.set_priority(FARM_VMAF_JOB_PRIORITY);
    match submit_job(url, &job) {
        Ok(id) => {
            let paused_note = if submit_paused { " (paused)" } else { "" };
            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                "Flamenco VMAF-only (exists): job {id}{paused_note} prio {FARM_VMAF_JOB_PRIORITY}; {item_label} → {out_name}{parts_note}"
            ))));
            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Tracked {
                job_id: id,
                name: item_label.to_string(),
                out_name: out_name.to_string(),
                want_separate_vmaf: false,
            }));
            ExistingDeliverOutcome::VmafSubmitted
        }
        Err(e) => {
            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                "Flamenco VMAF-only (exists) failed ({item_label}): {e}"
            ))));
            ExistingDeliverOutcome::Failed
        }
    }
}

enum AppEvent {
    Encode(EncodeEvent),
    CheckDone(Result<CheckReport, String>),
    Vmaf(VmafEvent),
    VmafDone(Result<VmafReport, String>),
    FarmSubmit(FarmSubmitEvent),
    FarmSubmitDone {
        ok: usize,
        skipped: usize,
        failed: usize,
        total: usize,
        script_hint: Option<String>,
    },
}

/// Background Input/Output folder scan (never blocks the UI thread on SMB/Ceph).
struct ListsScanResult {
    gen: u64,
    input_ok: bool,
    output_ok: bool,
    input_files: Vec<PathBuf>,
    output_files: Vec<PathBuf>,
    input_bytes: u64,
    output_bytes: u64,
    /// Basename → size from the same metadata pass as bulk totals (footer uses this; no UI-thread share I/O).
    input_sizes: HashMap<String, u64>,
    output_sizes: HashMap<String, u64>,
    /// `(out_name, input_name, score)` from `{deliver}.vmaf.json` beside outputs.
    vmaf_sidecars: Vec<(String, String, f64)>,
    /// Orphan VMAF sidecars removed when purge-on-open / Alt purge ran with this scan.
    vmaf_purged: usize,
    /// Sidecars marked Hidden on this scan (Windows); 0 on Unix / when not requested.
    vmaf_hidden: usize,
    /// Idle cadence scan: chips only (skip bitrate enrich + thumbs).
    idle_chips_only: bool,
}

/// Folder DnD: resolved on a worker so share `is_dir` never blocks the UI.
type DndFolderResult = (bool, Result<PathBuf, String>);

/// Incremental preview worker messages (fast chips first, then peeks + thumb).
enum PreviewMsg {
    Fast {
        gen: u64,
        name: String,
        summary: Result<MediaSummary, String>,
    },
    Bitrates {
        gen: u64,
        name: String,
        peak_video_kbps: u32,
        avg_video_kbps: u32,
        peak_audio_kbps: u32,
    },
    Thumb {
        gen: u64,
        name: String,
        thumb: Result<RgbaThumb, String>,
    },
    /// Manual F5: refresh filesystem mtime/size only (keep chips/thumb).
    Mtime {
        gen: u64,
        name: String,
        file_size: u64,
        mtime_secs: i64,
    },
}

/// Cached thumb + metadata for one file (RAM + optional AppData persistence).
struct PreviewCacheEntry {
    summary: Option<Result<MediaSummary, String>>,
    thumb: Option<Result<RgbaThumb, String>>,
    texture: Option<egui::TextureHandle>,
    /// Still waiting on the fast probe.
    pending: bool,
    /// Peak/avg packet sampling finished (meta table rates are final).
    bitrates_ready: bool,
    /// Matches [`MediaSummary::SCHEMA`] when filled so stale shapes re-fetch.
    schema: u32,
    /// Absolute path + fingerprint for freshness checks across sessions.
    source_path: Option<PathBuf>,
    file_size: u64,
    mtime_secs: i64,
    /// libvmaf vs encode pair; kept across re-probes while the file fingerprint matches.
    vmaf_score: Option<f64>,
}

impl PreviewCacheEntry {
    fn pending() -> Self {
        Self {
            summary: None,
            thumb: None,
            texture: None,
            pending: true,
            bitrates_ready: false,
            schema: 0,
            source_path: None,
            file_size: 0,
            mtime_secs: 0,
            vmaf_score: None,
        }
    }

    /// Chips / basic meta are usable (bitrates + thumb may still be loading).
    /// Probe *errors* are not ready — a mid-encode `ffprobe` miss must not stick forever.
    fn ready(&self) -> bool {
        !self.pending
            && self.schema == MediaSummary::SCHEMA
            && matches!(self.summary.as_ref(), Some(Ok(_)))
    }

    /// Ready and still matches the file on disk at `path`.
    /// UI-thread freshness: path match only, never `metadata`/`canonicalize` on a share here.
    /// Workers re-probe when chips are missing; list scans pick up new/replaced delivers.
    fn fresh_for_ui(&self, path: &Path) -> bool {
        self.ready() && self.source_path.as_ref().is_some_and(|src| src == path)
    }
}

/// Center column: collapsed when nothing selected; expands to thumb width when active.
const CENTER_MIN_W: f32 = 160.0;
const SIDE_MIN_W: f32 = 180.0;

/// Which folder list currently owns the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileSide {
    Input,
    Output,
}

struct GigaMuxApp {
    prefs: Prefs,
    /// Draft maxrate text per slot (index 0..=3 = Test1…Test4).
    maxrate_override_edit: [String; 4],
    /// Draft CQ/CRF text per slot (empty = default 0).
    cq_override_edit: [String; 4],
    /// Pair-jump prefer batch in test mode (cycled by Shift+←/→).
    test_nav_prefer: TestBatch,
    /// After Shift sibling/pair jump: scroll this Output test-slot header into view once.
    focus_out_test_slot: Option<TestBatch>,
    /// Local NVENC/QSV probe (generation, AV1 smoke, QSV name).
    hw: HwCatalog,
    /// This ffmpeg build exposes the `libvmaf` filter (probed once at launch).
    vmaf_available: bool,
    gpu_warn: Option<String>,
    input_files: Vec<PathBuf>,
    output_files: Vec<PathBuf>,
    /// Sum of listed Input file sizes (updated in `refresh_lists`).
    input_listed_bytes: u64,
    /// Sum of listed Output file sizes (updated in `refresh_lists`).
    output_listed_bytes: u64,
    /// Per-basename sizes from last list scan (footer selection totals; no live share metadata).
    input_file_sizes: HashMap<String, u64>,
    output_file_sizes: HashMap<String, u64>,
    /// Primary selection (preview / log focus): side + basename.
    active: Option<(FileSide, String)>,
    /// Multi-select set on the same side as `active` (always includes the primary name).
    selected: HashSet<String>,
    /// Shift-click range anchor (basename on the active side).
    selection_anchor: Option<String>,
    /// Click-drag marquee over Input/Output rows (None when idle).
    box_select: Option<BoxSelect>,
    /// Per-input-file log lines (encode progress keyed by input basename).
    file_logs: HashMap<String, Vec<String>>,
    /// Session / batch log when no file is active.
    session_log: Vec<String>,
    log_open: bool,
    /// When true, log panel shows the session log even if a file is active.
    log_show_session: bool,
    show_settings: bool,
    /// Active left-rail tab inside the Settings viewport.
    settings_tab: SettingsTab,
    /// Raise/focus the Settings viewport once after opening via the cog.
    settings_raise: bool,
    /// One-shot: center main ROOT on its monitor after egui knows outer_rect/monitor_size.
    main_centered: bool,
    /// Raise/center Farm panel once when opened.
    farm_raise: bool,
    /// Raise/center Check results once when a report is shown.
    check_raise: bool,
    busy: bool,
    job: Option<JobKind>,
    cancel: Arc<AtomicBool>,
    /// Second Esc during Flamenco submit: abandon the in-flight item (don't finish current build/POST).
    cancel_force: Arc<AtomicBool>,
    event_rx: Option<Receiver<AppEvent>>,
    /// Check results viewport (severity tree + selective purge).
    pending_check: Option<CheckResultsWindow>,
    /// Pref-armed: when idle and due, silent Check then VMAF unscored intact pairs.
    auto_vmaf_armed: bool,
    /// Earliest Instant to start the next auto VMAF pass (None while disarmed or in-flight).
    auto_vmaf_due_at: Option<Instant>,
    /// True while the in-flight VMAF job is the auto (Check→score) path; drives reschedule on done.
    auto_vmaf_pass: bool,
    /// Shutter-style: ffmpeg process tree is NtSuspended until 1 s system idle.
    ffmpeg_suspended: bool,
    /// Last observed system idle ms (detect fresh input via decrease).
    last_system_idle_ms: u64,
    /// Confirm before Recycle Bin (unless the user opted out).
    pending_recycle_delete: Option<RecycleDeletePrompt>,
    /// Recycle Bin failed — confirm permanent delete (or proceed if warnings disabled).
    pending_permanent_delete: Option<PermanentDeletePrompt>,
    /// Flamenco sender options (Submit posts jobs; Cancel dismisses).
    pending_flamenco: Option<FlamencoSubmitPrompt>,
    /// Session-scoped farm jobs (this GigaMux run only) + optional Farm panel.
    farm_jobs: Vec<FarmSessionJob>,
    farm_panel_open: bool,
    farm_selected_id: Option<String>,
    farm_log_tail: String,
    farm_log_task_label: String,
    farm_poll_rx: Option<Receiver<FarmPollResult>>,
    farm_poll_inflight: bool,
    farm_last_poll_at: Option<Instant>,
    farm_force_poll: bool,
    /// After Probe Farm submits, merge + recommend task types once all gm-… pins are cleared.
    farm_probe_await_apply: bool,
    /// Background pin/submit wave in flight (greys Probe Farm; Encode stays free).
    farm_probe_submit_inflight: bool,
    /// Background merge/recommend/cleanup after the last restore ack.
    farm_probe_apply_inflight: bool,
    /// Async `restore_worker_tags_after_probe` threads still outstanding.
    farm_probe_restores_inflight: usize,
    /// Probe Farm event channel (clone Sender for restore/apply threads).
    probe_tx: mpsc::Sender<ProbeFarmEvent>,
    probe_rx: Receiver<ProbeFarmEvent>,
    /// Post-probe (or Settings) dialog: recommended task_types + YAML export.
    pending_worker_yaml: Option<WorkerYamlPrompt>,
    /// Cached Flamenco logo texture for the Farm toolbar button.
    farm_logo_tex: Option<egui::TextureHandle>,
    /// Important error modal (session log still gets the line; panel stays collapsed).
    pending_alert: Option<AlertPrompt>,
    /// Alt held at launch — choose which prefs / logs to purge.
    pending_purge: Option<PurgePrompt>,
    /// One-by-one delete cascade (list shrinks between each file).
    delete_queue: Option<DeleteQueue>,
    /// Blender-style waypoint history (delete steps + cursor); jump undoes/redoes across Recycle Bin.
    undo_history: UndoHistory,
    /// Active history jump (restore and/or re-trash cascades toward a waypoint).
    history_nav: Option<HistoryNav>,
    /// Last-frame hit rects for folder drag-and-drop targeting.
    input_rect: Option<egui::Rect>,
    output_rect: Option<egui::Rect>,
    /// Pane under the cursor during an OS file drag (Windows often has no reliable pointer on the drop frame).
    dnd_hover_side: Option<FileSide>,
    /// In-flight folder drop resolve (`is_input`, folder path or error).
    dnd_folder_rx: Option<Receiver<DndFolderResult>>,
    /// Visible row count for PgUp/PgDn (updated while painting the active folder list).
    folder_page_rows: usize,
    /// After keyboard nav, scroll the primary row into view once.
    scroll_sel_into_view: bool,
    /// Invalidates in-flight pre-cache workers when the input folder changes.
    cache_gen: Arc<AtomicU64>,
    preview_cache: HashMap<String, PreviewCacheEntry>,
    cache_rx: Option<Receiver<PreviewMsg>>,
    /// Persist preview cache after probe batches (debounced; write runs off UI thread).
    preview_cache_dirty: bool,
    preview_cache_save_at: Option<Instant>,
    preview_cache_save_rx: Option<Receiver<()>>,
    preview_cache_save_inflight: bool,
    /// Dual progress bars while an encode batch is running.
    encode_progress: Option<EncodeProgress>,
    /// Taskbar overlay is currently showing (Windows); used to clear once when the job ends.
    #[cfg(windows)]
    taskbar_showing: bool,
    /// System tray icon while `prefs.minimize_to_tray` is on.
    #[cfg(any(windows, target_os = "linux"))]
    tray: tray::Tray,
    /// Inline F2 rename of the active list row.
    rename_edit: Option<RenameEdit>,
    /// Last Input/Output `list_media` pass (idle auto-refresh cadence).
    lists_refreshed_at: Instant,
    /// Bumps when a new folder scan is spawned (ignore stale results).
    lists_gen: u64,
    lists_rx: Option<Receiver<ListsScanResult>>,
    lists_inflight: bool,
    /// Another refresh was requested while a scan was already running.
    lists_queued: bool,
    /// Next [`Self::start_preview_cache`] should re-read filesystem mtime into cached summaries (manual F5).
    mtime_refresh_on_next_lists: bool,
    /// Next lists scan should purge orphan VMAF sidecars in output (startup pref / Alt purge).
    vmaf_purge_on_next_lists: bool,
    /// Next spawned list scan should ask `start_preview_cache` for chips-only enrich (idle cadence).
    lists_idle_pending: bool,
    /// Esc while idle: chips only until F5 / Ctrl+F5 clears this (peeks/thumbs deferred).
    preview_enrich_deferred: bool,
    /// Reachability from the last completed scan (never call share `is_dir` on the UI thread).
    input_dir_ok: bool,
    output_dir_ok: bool,
    /// Main viewport native parent for rfd (refreshed each frame from `eframe::Frame`).
    dialog_parent: Option<NativeDialogParent>,
}

/// How to commit an inline F2 rename.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenameCommitMode {
    /// Enter / click-away: one file, or multi numbered `stem (n).ext`.
    Default,
    /// Alt+Enter: spread baseline→draft affixes across the selection.
    Pattern,
}

/// Prefix/suffix strip + add inferred from editing one name (Alt+Enter multi).
#[derive(Clone, Debug)]
struct RenameAffixEdit {
    rem_pre: String,
    rem_suf: String,
    add_pre: String,
    add_suf: String,
}

/// In-list rename draft (F2 on the active file).
struct RenameEdit {
    side: FileSide,
    old_name: String,
    draft: String,
    /// Draft when rename opened — Alt+Enter pattern is relative to this.
    baseline: String,
    /// Multi-select F2 edits the stem only; each file keeps its own extension.
    stem_only: bool,
    /// Request TextEdit focus once after opening.
    request_focus: bool,
}

/// Pace between one-by-one delete / restore steps so the list visibly moves.
const DELETE_STEP_MS: u64 = 90;
/// Auto VMAF: retry while unscored outputs remain (other workers / integrity / score fail).
const AUTO_VMAF_RETRY_BUSY: Duration = Duration::from_secs(5 * 60);
/// Auto VMAF: watch interval once every output has a score.
const AUTO_VMAF_RETRY_CAUGHT_UP: Duration = Duration::from_secs(60 * 60);
/// Cap Ctrl+Z undo gestures (not individual files) so the stack cannot grow without bound.
const DELETE_UNDO_CAP: usize = 50;
/// Pointer travel before a press becomes a marquee instead of a click.
const BOX_SELECT_SLOP: f32 = 5.0;

/// In-progress drag rectangle for multi-select in a folder list.
struct BoxSelect {
    side: FileSide,
    /// Which scroll list owns this drag (`id_salt`) — Test1/Test2 both use Output.
    list_id: String,
    origin: egui::Pos2,
    current: egui::Pos2,
    /// Ctrl/Cmd held at press — union with selection at press time.
    additive: bool,
    baseline: HashSet<String>,
    /// True once drag exceeded [`BOX_SELECT_SLOP`].
    active: bool,
    /// Press started on a file row (vs blank padding).
    started_on_row: bool,
}

/// Sequential Recycle Bin job — pops one basename per step so rows vanish one-by-one.
struct DeleteQueue {
    side: FileSide,
    remaining: VecDeque<String>,
    next_name: Option<String>,
    next_at: Instant,
    /// Paths successfully recycled this cascade — committed as one Ctrl+Z batch when done.
    recycled: Vec<PathBuf>,
}

/// One Del / check-delete gesture registered as a history waypoint.
#[derive(Clone)]
struct DeleteUndoBatch {
    side: FileSide,
    /// Absolute paths as they were before trash (Recycle Bin original_path match).
    paths: Vec<PathBuf>,
}

/// One F2 / context-rename gesture — pairs are `(before, after)` basenames on `side`.
#[derive(Clone)]
struct RenameUndoBatch {
    side: FileSide,
    pairs: Vec<(String, String)>,
}

/// History waypoint: delete (Recycle Bin) or rename (in-place basename swap).
#[derive(Clone)]
enum UndoStep {
    Delete(DeleteUndoBatch),
    Rename(RenameUndoBatch),
}

/// Waypoint history: `cursor == 0` is Original; `cursor == steps.len()` is the tip.
struct UndoHistory {
    /// Steps oldest → newest. Truncated when a new action happens while not at the tip.
    steps: Vec<UndoStep>,
    cursor: usize,
}

impl UndoHistory {
    fn new() -> Self {
        Self {
            steps: Vec::new(),
            cursor: 0,
        }
    }

    fn label_at(&self, pos: usize) -> String {
        if pos == 0 {
            "Original".into()
        } else {
            self.steps[pos - 1].action_label()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryDir {
    /// Restore / reverse toward Original (move cursor down).
    Undo,
    /// Re-apply toward the tip (move cursor up / redo).
    Redo,
}

/// One history jump: pending batches, then a per-file cascade for delete batches.
struct HistoryNav {
    target: usize,
    pending: VecDeque<(HistoryDir, UndoStep)>,
    dir: HistoryDir,
    side: FileSide,
    remaining: VecDeque<PathBuf>,
    next_at: Instant,
    touched: Vec<String>,
}

impl DeleteUndoBatch {
    /// Menu / session label for this undo step (e.g. `Delete "a.mp4"`).
    fn action_label(&self) -> String {
        let names: Vec<String> = self
            .paths
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        match names.as_slice() {
            [] => "Delete".into(),
            [one] => format!("Delete \"{one}\""),
            [a, b] => format!("Delete \"{a}\", \"{b}\""),
            _ => format!(
                "Delete \"{}\", \"{}\", … ({} files)",
                names[0],
                names[1],
                names.len()
            ),
        }
    }
}

impl RenameUndoBatch {
    /// Menu / session label (e.g. `Rename "a.mp4" → "b.mp4"`).
    fn action_label(&self) -> String {
        match self.pairs.as_slice() {
            [] => "Rename".into(),
            [(o, n)] => format!("Rename \"{o}\" → \"{n}\""),
            _ => format!("Rename {} files", self.pairs.len()),
        }
    }
}

impl UndoStep {
    fn action_label(&self) -> String {
        match self {
            Self::Delete(b) => b.action_label(),
            Self::Rename(b) => b.action_label(),
        }
    }

    fn side(&self) -> FileSide {
        match self {
            Self::Delete(b) => b.side,
            Self::Rename(b) => b.side,
        }
    }
}

/// Dedicated Check results window: severity-ordered tree + selective purge.
struct CheckResultsWindow {
    issues: Vec<CheckIssue>,
    /// Indices into `issues` checked for Recycle Bin purge (must have on-disk output).
    selected: HashSet<usize>,
}

/// Shared fields for delete confirmation dialogs (one or many basenames).
#[derive(Clone)]
struct DeletePromptBase {
    side: FileSide,
    names: Vec<String>,
    next_name: Option<String>,
    dont_ask_again: bool,
}

/// Confirm moving a file to the Recycle Bin.
#[derive(Clone)]
struct RecycleDeletePrompt {
    base: DeletePromptBase,
}

/// Confirm a permanent delete after Recycle Bin failed.
#[derive(Clone)]
struct PermanentDeletePrompt {
    base: DeletePromptBase,
    trash_error: String,
}

/// One Flamenco job submitted from this GigaMux session (not persisted).
#[derive(Clone)]
struct FarmSessionJob {
    job_id: String,
    /// Input basename used at submit time.
    name: String,
    out_name: String,
    /// Last Manager status (empty until first poll).
    status: String,
    worker: String,
    task_name: String,
    /// Last poll/error string for this row.
    error: Option<String>,
    /// Task order for merged log sections (`task_id`, `task_name`).
    log_task_order: Vec<(String, String)>,
    /// Per-task accumulated stderr (survives task switches / sliding logtail).
    task_logs: HashMap<String, String>,
    /// Per-task last raw Manager logtail (for overlap/delta merge).
    task_last_tail: HashMap<String, String>,
    /// This encode job asked for Separate farm VMAF when submitted.
    want_separate_vmaf: bool,
    /// Separate-mode VMAF follow-up already submitted (or skipped).
    vmaf_followup_done: bool,
    /// Farm-probe pin: restore prior worker tags once this job reaches a terminal status.
    probe_tag_restore: Option<ProbeWorkerPin>,
}

/// One task logtail snapshot from a farm poll (merged on the UI thread).
struct FarmPollLogChunk {
    task_id: String,
    task_name: String,
    tail: String,
}

/// Background farm poll payload (status rows + optional log tails for the selection).
struct FarmPollResult {
    rows: Vec<FarmPollRow>,
    /// All tasks' logtails for the selected job (API order); UI merges/appends.
    log_chunks: Option<Vec<FarmPollLogChunk>>,
    log_task_label: Option<String>,
    selected_id: Option<String>,
}

struct FarmPollRow {
    job_id: String,
    status: String,
    worker: String,
    task_name: String,
    error: Option<String>,
}

/// Flamenco sender dialog (opened by Flamenco button / context menu before POST).
#[derive(Clone)]
struct FlamencoSubmitPrompt {
    /// Input basenames to submit (frozen when the dialog opens).
    names: Vec<String>,
    /// Draft ffmpeg exe on workers (seeded from prefs; written back on Submit).
    ffmpeg_exe: String,
    /// Enable frame chunking (N encode + concat/mux).
    chunking: bool,
    /// Max chunks when `chunking` (2..=128); per-job N is auto from duration.
    chunks: u32,
    /// Only chunk software/alpha paths; HW opaque stays single-task.
    only_chunk_software: bool,
    /// Hybrid: also chunk QSV color when Chunk encode is on (multi-QSV farms).
    chunk_qsv_color: bool,
    /// Farm VMAF for this send only (default Off; not persisted).
    farm_vmaf: FarmVmafMode,
    /// Submit with Manager `initial_status: paused` (Blender “Submit as Paused”).
    submit_paused: bool,
    /// Job priority 0..=100 (Blender / Flamenco; higher runs first). Default 50.
    priority: i32,
    /// Duration (s) of the first selected input for the chunk estimate label.
    estimate_duration_s: f64,
    /// Basename used for the estimate label.
    estimate_name: String,
}

/// What to do after the user confirms an alert with OK (not Esc / Open log).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AlertAfterOk {
    #[default]
    None,
    /// Open Settings → Files (e.g. Flamenco URL / Deploy GigaMux).
    OpenSettingsFiles,
}

/// Modal for important errors (does not expand the log panel).
#[derive(Clone)]
struct AlertPrompt {
    title: String,
    message: String,
    after_ok: AlertAfterOk,
}

/// Post-probe / Settings: recommended worker `task_types` + YAML export.
#[derive(Clone)]
struct WorkerYamlPrompt {
    recommendations: Vec<WorkerTaskTypeRecommendation>,
    unmatched: Vec<String>,
}

/// Alt-at-launch purge chooser (which prefs slices + optional logs).
#[derive(Clone)]
struct PurgePrompt {
    folders: bool,
    targets: bool,
    hardware: bool,
    bitrate: bool,
    /// OBS metadata + delete-confirm toggles.
    misc: bool,
    session_log: bool,
    file_logs: bool,
    job_logs: bool,
    /// One-shot: delete orphan `{deliver}.vmaf.json` / part sidecars in the output folder.
    unused_vmaf: bool,
    /// Blender-style paint-drag: `Some(on)` while LMB is held after toggling a row.
    checkbox_paint: Option<bool>,
}

impl Default for PurgePrompt {
    fn default() -> Self {
        // Prefs on, logs off — matches “reset settings, keep history” default.
        Self {
            folders: true,
            targets: true,
            hardware: true,
            bitrate: true,
            misc: true,
            session_log: false,
            file_logs: false,
            job_logs: false,
            unused_vmaf: true,
            checkbox_paint: None,
        }
    }
}

impl PurgePrompt {
    fn any_selected(&self) -> bool {
        self.folders
            || self.targets
            || self.hardware
            || self.bitrate
            || self.misc
            || self.session_log
            || self.file_logs
            || self.job_logs
            || self.unused_vmaf
    }
}

impl GigaMuxApp {
    fn new(ask_purge_prefs: bool) -> Self {
        let mut prefs = prefs::load();
        let hw = probe_local_encoders();
        // ffmpeg `-filters` probe — avoid spawning every frame for greyed VMAF controls.
        let vmaf_available = libvmaf_available();
        let warn = prefs.sanitize_slot_gpus(&hw.nvenc);
        // Opaque VP8 has no HW path: UI greys the checkbox but keeps the prefs flag.
        let (maxrate_override_edit, cq_override_edit) = Self::draft_edits_from_prefs(&prefs);
        // Capture before move into Self; never sync-probe share paths on the UI thread.
        let input_dir_ok = !prefs.input_dir.as_os_str().is_empty();
        let output_dir_ok = !prefs.output_dir.as_os_str().is_empty();
        // Pref on → first list scan deletes orphan VMAF sidecars in output.
        let vmaf_purge_on_next_lists = prefs.purge_unused_vmaf_on_open;
        let (probe_tx, probe_rx) = mpsc::channel();
        let mut app = Self {
            prefs,
            maxrate_override_edit,
            cq_override_edit,
            test_nav_prefer: TestBatch::One,
            focus_out_test_slot: None,
            hw,
            vmaf_available,
            gpu_warn: warn,
            input_files: Vec::new(),
            output_files: Vec::new(),
            input_listed_bytes: 0,
            output_listed_bytes: 0,
            input_file_sizes: HashMap::new(),
            output_file_sizes: HashMap::new(),
            active: None,
            selected: HashSet::new(),
            selection_anchor: None,
            box_select: None,
            file_logs: HashMap::new(),
            // Restore prior session lines from AppData (same cap as the live buffer).
            session_log: prefs::load_session_log(500),
            log_open: false,
            log_show_session: true,
            show_settings: false,
            settings_tab: SettingsTab::Encode,
            settings_raise: false,
            main_centered: false,
            farm_raise: false,
            check_raise: false,
            busy: false,
            job: None,
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_force: Arc::new(AtomicBool::new(false)),
            event_rx: None,
            pending_check: None,
            auto_vmaf_armed: false,
            auto_vmaf_due_at: None,
            auto_vmaf_pass: false,
            ffmpeg_suspended: false,
            last_system_idle_ms: u64::MAX,
            pending_recycle_delete: None,
            pending_permanent_delete: None,
            pending_flamenco: None,
            farm_jobs: Vec::new(),
            farm_panel_open: false,
            farm_selected_id: None,
            farm_log_tail: String::new(),
            farm_log_task_label: String::new(),
            farm_poll_rx: None,
            farm_poll_inflight: false,
            farm_last_poll_at: None,
            farm_force_poll: false,
            farm_probe_await_apply: false,
            farm_probe_submit_inflight: false,
            farm_probe_apply_inflight: false,
            farm_probe_restores_inflight: 0,
            probe_tx,
            probe_rx,
            pending_worker_yaml: None,
            farm_logo_tex: None,
            pending_alert: None,
            pending_purge: ask_purge_prefs.then(PurgePrompt::default),
            delete_queue: None,
            undo_history: UndoHistory::new(),
            history_nav: None,
            input_rect: None,
            output_rect: None,
            dnd_hover_side: None,
            dnd_folder_rx: None,
            folder_page_rows: 10,
            scroll_sel_into_view: false,
            cache_gen: Arc::new(AtomicU64::new(0)),
            preview_cache: HashMap::new(),
            cache_rx: None,
            preview_cache_dirty: false,
            preview_cache_save_at: None,
            preview_cache_save_rx: None,
            preview_cache_save_inflight: false,
            encode_progress: None,
            #[cfg(windows)]
            taskbar_showing: false,
            #[cfg(any(windows, target_os = "linux"))]
            tray: tray::Tray::default(),
            rename_edit: None,
            lists_refreshed_at: Instant::now(),
            lists_gen: 0,
            lists_rx: None,
            lists_inflight: false,
            lists_queued: false,
            mtime_refresh_on_next_lists: false,
            vmaf_purge_on_next_lists,
            lists_idle_pending: false,
            preview_enrich_deferred: false,
            input_dir_ok,
            output_dir_ok,
            dialog_parent: None,
        };
        app.load_preview_cache_from_disk();
        // Never block startup on share list_media / metadata; scan on a worker.
        app.request_refresh_lists();
        let started = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        app.push_session(format!("—— session start {started} ——"));
        // Probe is RAM-only (no disk cache); log what we saw at launch.
        app.push_session(format!("HW probe (launch): {}", app.hw.summary_line()));
        app.push_staged_helper_status();
        // Pref on at launch: one immediate idle pass, then 5m/1h cadence after each finish.
        if app.prefs.auto_vmaf_when_idle {
            app.schedule_auto_vmaf(Duration::ZERO);
        }
        app
    }

    /// Healthy status for the Flamenco helper staged beside the build (not a warning).
    fn push_staged_helper_status(&mut self) {
        if let Some(path) = option_env!("GIGAMUX_STAGED_HELPER") {
            self.push_session(format!("staged helper {path}"));
        }
    }

    /// Live re-probe NVENC/QSV into RAM + session log. Never trust a prior snapshot.
    fn refresh_hw_probe(&mut self, why: &str) {
        self.hw = probe_local_encoders();
        self.gpu_warn = self.prefs.sanitize_slot_gpus(&self.hw.nvenc);
        self.push_session(format!("HW probe ({why}): {}", self.hw.summary_line()));
    }

    fn clear_active(&mut self) {
        self.rename_edit = None;
        self.active = None;
        self.selected.clear();
        self.selection_anchor = None;
        self.log_show_session = true;
    }

    fn is_selected(&self, side: FileSide, name: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(s, _)| *s == side)
            && self.selected.contains(name)
    }

    /// Ordered selected basenames on the active side (list order).
    fn selected_names_ordered(&self) -> Vec<String> {
        let Some((side, _)) = self.active else {
            return Vec::new();
        };
        self.names_for(side)
            .into_iter()
            .filter(|n| self.selected.contains(n))
            .collect()
    }

    fn preview_key(side: FileSide, name: &str) -> String {
        match side {
            FileSide::Input => format!("i:{name}"),
            FileSide::Output => format!("o:{name}"),
        }
    }

    fn file_stem_of(name: &str) -> &str {
        Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(name)
    }

    /// Basename list for one side.
    fn names_for(&self, side: FileSide) -> Vec<String> {
        let files = match side {
            FileSide::Input => &self.input_files,
            FileSide::Output => &self.output_files,
        };
        files
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(|s| s.to_string()))
            .collect()
    }

    /// ↑/↓ / range nav list: in test mode on Output, stay inside the active test batch.
    fn names_for_nav(&self, side: FileSide) -> Vec<String> {
        let names = self.names_for(side);
        if side != FileSide::Output || !self.prefs.test_mode {
            return names;
        }
        let Some((_, cur)) = self.active.as_ref() else {
            return names;
        };
        let (Some(batch), _) = strip_test_prefix(cur) else {
            return names;
        };
        names
            .into_iter()
            .filter(|n| strip_test_prefix(n).0 == Some(batch))
            .collect()
    }

    /// Draft maxrate/CQ text boxes from persisted slot overrides.
    fn draft_edits_from_prefs(prefs: &Prefs) -> ([String; 4], [String; 4]) {
        let maxrate = TestBatch::ALL.map(|b| {
            prefs
                .slot(b)
                .maxrate_override_k
                .map(|k| k.to_string())
                .unwrap_or_default()
        });
        let cq = TestBatch::ALL.map(|b| {
            prefs
                .slot(b)
                .cq_override
                .map(|q| q.to_string())
                .unwrap_or_default()
        });
        (maxrate, cq)
    }

    /// Commit maxrate + CQ drafts for every slot.
    fn commit_all_slot_edits(&mut self) {
        for &b in &TestBatch::ALL {
            self.commit_maxrate_override_edit(b);
            self.commit_cq_override_edit(b);
        }
    }

    /// Output files belonging to one test batch (`test1_*`…`test4_*`).
    fn output_files_for_batch(files: &[PathBuf], batch: TestBatch) -> Vec<PathBuf> {
        files
            .iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| strip_test_prefix(n).0 == Some(batch))
            })
            .cloned()
            .collect()
    }

    /// Pair stem for input↔output jumps (strips `testN_` on outputs).
    fn pair_stem_of(name: &str) -> String {
        pair_stem(name)
    }

    /// Same-stem counterpart on the other side.
    /// In test mode, `prefer` picks which test batch when jumping toward Output.
    fn counterpart_name(&self, side: FileSide, name: &str) -> Option<String> {
        self.counterpart_name_prefer(side, name, TestBatch::One)
    }

    fn counterpart_name_prefer(
        &self,
        side: FileSide,
        name: &str,
        prefer: TestBatch,
    ) -> Option<String> {
        let stem = Self::pair_stem_of(name);
        let other = Self::other_side(side);
        let names = self.names_for(other);
        match (side, other) {
            // Input → Output: prefer the requested test batch (or plain stem when not in test mode).
            (FileSide::Input, FileSide::Output) => {
                if self.prefs.test_mode {
                    names
                        .iter()
                        .find(|n| {
                            let (batch, rest) = strip_test_prefix(n);
                            batch == Some(prefer) && rest == stem
                        })
                        .cloned()
                        .or_else(|| {
                            // Fallback: any prefixed or plain match for this stem.
                            names.into_iter().find(|n| Self::pair_stem_of(n) == stem)
                        })
                } else {
                    names
                        .into_iter()
                        .find(|n| Self::file_stem_of(n) == stem.as_str())
                }
            }
            // Output → Input: strip test prefix then match input stem.
            (FileSide::Output, FileSide::Input) => names
                .into_iter()
                .find(|n| Self::file_stem_of(n) == stem.as_str()),
            _ => None,
        }
    }

    /// Next/prev test output for the same source stem among active batches.
    fn sibling_test_name(&self, name: &str, forward: bool) -> Option<String> {
        let (batch, stem) = strip_test_prefix(name);
        let batch = batch?;
        let active = self.prefs.active_batches();
        let want = if forward {
            batch.next_among(active)
        } else {
            batch.prev_among(active)
        };
        if want == batch {
            return None;
        }
        self.names_for(FileSide::Output).into_iter().find(|n| {
            let (b, rest) = strip_test_prefix(n);
            b == Some(want) && rest == stem
        })
    }

    /// Cycle `test_nav_prefer` through active batches; returns the new prefer.
    fn cycle_test_nav_prefer(&mut self, forward: bool) -> TestBatch {
        let active = self.prefs.active_batches();
        if active.is_empty() {
            return TestBatch::One;
        }
        let cur = if active.contains(&self.test_nav_prefer) {
            self.test_nav_prefer
        } else {
            active[0]
        };
        let next = if forward {
            cur.next_among(active)
        } else {
            cur.prev_among(active)
        };
        self.test_nav_prefer = next;
        next
    }

    fn other_side(side: FileSide) -> FileSide {
        match side {
            FileSide::Input => FileSide::Output,
            FileSide::Output => FileSide::Input,
        }
    }

    /// Parse `i:name` / `o:name` cache keys.
    fn split_preview_key(key: &str) -> Option<(FileSide, &str)> {
        key.strip_prefix("i:")
            .map(|n| (FileSide::Input, n))
            .or_else(|| key.strip_prefix("o:").map(|n| (FileSide::Output, n)))
    }

    /// VMAF only while the paired file is still listed.
    /// Test-mode outputs keep their own score (input is not overwritten per-pass).
    /// Farm chunk outputs keep an output-side score without mirroring onto the input.
    fn live_vmaf_score(&self, side: FileSide, name: &str) -> Option<f64> {
        let score = self.preview_cache.get(&Self::preview_key(side, name))?.vmaf_score?;
        // Chunk / test-prefixed outputs: score lives on the output key alone.
        if side == FileSide::Output
            && (is_chunk_filename(name) || strip_test_prefix(name).0.is_some())
        {
            return Some(score);
        }
        let other_name = self.counterpart_name(side, name)?;
        let other = self
            .preview_cache
            .get(&Self::preview_key(Self::other_side(side), &other_name))?;
        match other.vmaf_score {
            Some(s) if (s - score).abs() < 1e-6 => Some(score),
            _ => None,
        }
    }

    /// Drop cached VMAF when the pair is gone or only one side still has a score.
    /// Skips undo-parked cache rows that aren't in the live lists.
    fn scrub_stale_vmaf(&mut self) -> bool {
        let live_keys: HashSet<String> = self
            .names_for(FileSide::Input)
            .into_iter()
            .map(|n| Self::preview_key(FileSide::Input, &n))
            .chain(
                self.names_for(FileSide::Output)
                    .into_iter()
                    .map(|n| Self::preview_key(FileSide::Output, &n)),
            )
            .collect();
        let mut clear = Vec::new();
        for key in self.preview_cache.keys() {
            if !live_keys.contains(key) {
                continue;
            }
            let Some((side, name)) = Self::split_preview_key(key) else {
                continue;
            };
            let Some(score) = self.preview_cache.get(key).and_then(|e| e.vmaf_score) else {
                continue;
            };
            let stale = match self.counterpart_name(side, name) {
                None => {
                    // Chunk outputs may not resolve an input counterpart by stem; keep output score.
                    !(side == FileSide::Output && is_chunk_filename(name))
                }
                Some(other_name) => {
                    // Test-prefixed / chunk outputs keep their own score without mirroring onto input.
                    if side == FileSide::Output
                        && (is_chunk_filename(name) || strip_test_prefix(name).0.is_some())
                    {
                        false
                    } else {
                        let other_key = Self::preview_key(Self::other_side(side), &other_name);
                        match self.preview_cache.get(&other_key).and_then(|e| e.vmaf_score) {
                            Some(s) if (s - score).abs() < 1e-6 => false,
                            _ => true,
                        }
                    }
                }
            };
            if stale {
                clear.push(key.clone());
            }
        }
        if clear.is_empty() {
            return false;
        }
        for key in clear {
            if let Some(e) = self.preview_cache.get_mut(&key) {
                e.vmaf_score = None;
            }
        }
        true
    }

    /// Input basename used for per-file encode logs (maps output → paired input).
    fn log_file_name(&self) -> Option<String> {
        let (side, name) = self.active.as_ref()?;
        match side {
            FileSide::Input => Some(name.clone()),
            FileSide::Output => self.counterpart_name(FileSide::Output, name),
        }
    }

    /// Plain click: single-select `name` as primary (clears multi-select).
    fn select_file(&mut self, side: FileSide, name: String) {
        self.selected.clear();
        self.selected.insert(name.clone());
        self.selection_anchor = Some(name.clone());
        self.set_primary(side, name);
    }

    /// Ctrl/Cmd-click: toggle membership; primary follows the clicked row.
    fn select_toggle(&mut self, side: FileSide, name: String) {
        if self.active.as_ref().is_some_and(|(s, _)| *s != side) {
            self.select_file(side, name);
            return;
        }
        if self.selected.contains(&name) {
            self.selected.remove(&name);
            if self.selected.is_empty() {
                self.clear_active();
                return;
            }
            if self.active.as_ref().is_some_and(|(_, n)| n == &name) {
                // Primary was removed — pick another selected name (stable list order).
                if let Some(next) = self.names_for(side).into_iter().find(|n| self.selected.contains(n))
                {
                    self.set_primary(side, next);
                }
            }
        } else {
            self.selected.insert(name.clone());
            self.selection_anchor = Some(name.clone());
            self.set_primary(side, name);
        }
    }

    /// Shift-click: select inclusive range from anchor → `name` on the same side.
    fn select_range(&mut self, side: FileSide, name: String) {
        let names = self.names_for_nav(side);
        let Some(anchor) = self
            .selection_anchor
            .clone()
            .or_else(|| self.active.as_ref().filter(|(s, _)| *s == side).map(|(_, n)| n.clone()))
        else {
            self.select_file(side, name);
            return;
        };
        if self.active.as_ref().is_some_and(|(s, _)| *s != side) {
            self.select_file(side, name);
            return;
        }
        let Some(i0) = names.iter().position(|n| n == &anchor) else {
            self.select_file(side, name);
            return;
        };
        let Some(i1) = names.iter().position(|n| n == &name) else {
            return;
        };
        let (lo, hi) = if i0 <= i1 { (i0, i1) } else { (i1, i0) };
        self.selected = names[lo..=hi].iter().cloned().collect();
        self.set_primary(side, name);
    }

    fn set_primary(&mut self, side: FileSide, name: String) {
        self.active = Some((side, name.clone()));
        self.selected.insert(name.clone());
        self.log_show_session = false;
        let key = Self::preview_key(side, &name);
        self.preview_cache
            .entry(key)
            .or_insert_with(PreviewCacheEntry::pending);
    }

    /// Replace selection with `names` (list order); primary = last selected row.
    fn select_set(&mut self, side: FileSide, names: HashSet<String>, anchor: Option<String>) {
        if names.is_empty() {
            self.clear_active();
            return;
        }
        let ordered: Vec<String> = self
            .names_for(side)
            .into_iter()
            .filter(|n| names.contains(n))
            .collect();
        if ordered.is_empty() {
            self.clear_active();
            return;
        }
        self.selected = ordered.iter().cloned().collect();
        self.selection_anchor = anchor.or_else(|| ordered.first().cloned());
        if let Some(primary) = ordered.last().cloned() {
            self.set_primary(side, primary);
        }
    }

    /// Select every file on `side` (Ctrl+A while hovering over that pane).
    fn select_all_on_side(&mut self, side: FileSide) {
        let names = self.names_for(side);
        let Some(first) = names.first().cloned() else {
            return;
        };
        let set = names.into_iter().collect();
        self.select_set(side, set, Some(first.clone()));
        // Keep primary at the top of the list (not the last row).
        self.set_primary(side, first);
    }

    /// Swap selected and unselected files on `side` (Ctrl+I); clears when every file was selected.
    fn invert_selection_on_side(&mut self, side: FileSide) {
        let inverted: Vec<String> = self
            .names_for(side)
            .into_iter()
            .filter(|n| !self.is_selected(side, n))
            .collect();
        let first = inverted.first().cloned();
        self.select_set(side, inverted.into_iter().collect(), first.clone());
        if let Some(first) = first {
            self.set_primary(side, first);
        }
    }

    /// Basename after a multi-delete (first survivor below the block, else above).
    fn next_name_after_delete(side_names: &[String], deleting: &HashSet<String>) -> Option<String> {
        let indices: Vec<usize> = side_names
            .iter()
            .enumerate()
            .filter(|(_, n)| deleting.contains(*n))
            .map(|(i, _)| i)
            .collect();
        let Some(&last) = indices.last() else {
            return None;
        };
        side_names
            .iter()
            .skip(last + 1)
            .find(|n| !deleting.contains(*n))
            .cloned()
            .or_else(|| {
                indices
                    .first()
                    .and_then(|&first| {
                        (0..first)
                            .rev()
                            .map(|i| &side_names[i])
                            .find(|n| !deleting.contains(*n))
                            .cloned()
                    })
            })
    }

    /// Preview keys for recycled files still on the undo / cascade stacks (keep chips + metadata).
    fn parked_preview_keys(&self) -> HashSet<String> {
        let mut keys = HashSet::new();
        let mut park = |side: FileSide, path: &Path| {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                keys.insert(Self::preview_key(side, name));
            }
        };
        for batch in &self.undo_history.steps {
            if let UndoStep::Delete(d) = batch {
                for path in &d.paths {
                    park(d.side, path);
                }
            }
        }
        if let Some(q) = &self.delete_queue {
            for path in &q.recycled {
                park(q.side, path);
            }
        }
        if let Some(nav) = &self.history_nav {
            for path in &nav.remaining {
                park(nav.side, path);
            }
            for (d, batch) in &nav.pending {
                let _ = d;
                if let UndoStep::Delete(del) = batch {
                    for path in &del.paths {
                        park(del.side, path);
                    }
                }
            }
        }
        keys
    }

    /// Hydrate RAM cache from AppData (textures filled later via [`Self::hydrate_preview_textures`]).
    fn load_preview_cache_from_disk(&mut self) {
        let disk = preview_cache::load(MediaSummary::SCHEMA);
        for (key, pe) in disk.entries {
            let thumb = if pe.thumb_err.is_some() || pe.thumb_file.is_some() {
                Some(preview_cache::load_thumb(&pe))
            } else {
                None
            };
            self.preview_cache.insert(
                key,
                PreviewCacheEntry {
                    summary: Some(pe.summary),
                    thumb,
                    texture: None,
                    pending: false,
                    bitrates_ready: pe.bitrates_ready,
                    schema: MediaSummary::SCHEMA,
                    source_path: Some(pe.path),
                    file_size: pe.size,
                    mtime_secs: pe.mtime_secs,
                    vmaf_score: pe.vmaf_score,
                },
            );
        }
    }

    /// Debounce window so burst probe completions coalesce into one AppData write.
    const PREVIEW_CACHE_SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

    /// Mark preview cache dirty and schedule a background persist (no UI-thread JSON/thumb I/O).
    fn schedule_preview_cache_save(&mut self) {
        self.preview_cache_dirty = true;
        self.preview_cache_save_at =
            Some(Instant::now() + Self::PREVIEW_CACHE_SAVE_DEBOUNCE);
    }

    /// Snapshot ready entries (incl. thumb RGBA) for an off-thread persist.
    fn snapshot_preview_cache_for_save(
        &self,
    ) -> Vec<(
        String,
        PathBuf,
        u64,
        i64,
        Result<MediaSummary, String>,
        Option<Result<RgbaThumb, String>>,
        bool,
        Option<f64>,
    )> {
        let mut out = Vec::new();
        for (key, e) in &self.preview_cache {
            if !e.ready() {
                continue;
            }
            let Some(path) = e.source_path.clone() else {
                continue;
            };
            let Some(summary) = e.summary.clone() else {
                continue;
            };
            out.push((
                key.clone(),
                path,
                e.file_size,
                e.mtime_secs,
                summary,
                e.thumb.clone(),
                e.bitrates_ready,
                e.vmaf_score,
            ));
        }
        out
    }

    /// Write thumbs + JSON (safe on a worker or during `on_exit`).
    fn persist_preview_cache_snapshot(
        snap: Vec<(
            String,
            PathBuf,
            u64,
            i64,
            Result<MediaSummary, String>,
            Option<Result<RgbaThumb, String>>,
            bool,
            Option<f64>,
        )>,
    ) {
        let mut entries = HashMap::new();
        for (key, path, size, mtime_secs, summary, thumb, bitrates_ready, vmaf_score) in snap {
            let (thumb_file, thumb_width, thumb_height, thumb_err, thumb_fmt) = match &thumb {
                Some(Ok(t)) => match preview_cache::write_thumb(&key, t) {
                    Ok(name) => (Some(name), t.width, t.height, None, THUMB_FMT),
                    Err(err) => (None, 0, 0, Some(truncate_cli_err(&err, 800)), 0),
                },
                // Don't persist multi‑k‑line ffmpeg dumps into preview_cache.json.
                Some(Err(err)) => (None, 0, 0, Some(truncate_cli_err(err, 800)), 0),
                None => (None, 0, 0, None, 0),
            };
            entries.insert(
                key,
                PersistedPreviewEntry {
                    path,
                    size,
                    mtime_secs,
                    summary,
                    thumb_file,
                    thumb_width,
                    thumb_height,
                    thumb_err,
                    thumb_fmt,
                    bitrates_ready,
                    vmaf_score,
                },
            );
        }
        let disk = PersistedPreviewCache {
            schema: MediaSummary::SCHEMA,
            entries,
        };
        let _ = preview_cache::save(&disk);
    }

    /// Spawn a background persist of the current RAM cache snapshot.
    fn spawn_preview_cache_save(&mut self) {
        let snap = self.snapshot_preview_cache_for_save();
        self.preview_cache_dirty = false;
        self.preview_cache_save_at = None;
        self.preview_cache_save_inflight = true;
        let (tx, rx) = mpsc::channel();
        self.preview_cache_save_rx = Some(rx);
        thread::spawn(move || {
            Self::persist_preview_cache_snapshot(snap);
            let _ = tx.send(());
        });
    }

    /// Drain save completion; start a debounced write when due (UI thread never blocks on JSON/thumbs).
    fn poll_preview_cache_save(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.preview_cache_save_rx.take() {
            match rx.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.preview_cache_save_inflight = false;
                    // Another dirty while we were writing; short follow-up debounce.
                    if self.preview_cache_dirty && self.preview_cache_save_at.is_none() {
                        self.preview_cache_save_at =
                            Some(Instant::now() + Duration::from_millis(100));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.preview_cache_save_rx = Some(rx);
                }
            }
        }
        if self.preview_cache_save_inflight || !self.preview_cache_dirty {
            return;
        }
        let Some(at) = self.preview_cache_save_at else {
            return;
        };
        let now = Instant::now();
        if now < at {
            ctx.request_repaint_after(at.saturating_duration_since(now));
            return;
        }
        self.spawn_preview_cache_save();
    }

    /// Blocking persist (exit path only; AppData write is fine once the window is closing).
    fn save_preview_cache_to_disk(&self) {
        Self::persist_preview_cache_snapshot(self.snapshot_preview_cache_for_save());
    }

    /// Wipe RAM + AppData preview cache (Ctrl+F5).
    fn clear_preview_cache(&mut self) {
        self.cache_gen.fetch_add(1, Ordering::Relaxed);
        self.cache_rx = None;
        self.preview_cache.clear();
        let _ = preview_cache::clear();
    }

    /// Drop chips/thumb for `names` on `side` and re-probe (keeps VMAF while the file fingerprint matches).
    fn reindex_names(&mut self, side: FileSide, names: &[String]) {
        if names.is_empty() {
            return;
        }
        for name in names {
            let key = Self::preview_key(side, name);
            let entry = self
                .preview_cache
                .entry(key)
                .or_insert_with(PreviewCacheEntry::pending);
            // Keep fingerprint + VMAF so Fast re-apply does not clear the score.
            entry.summary = None;
            entry.thumb = None;
            entry.texture = None;
            entry.pending = true;
            entry.bitrates_ready = false;
        }
        self.start_preview_cache();
        self.push_session(format!(
            "re-indexing {} {} file{}",
            names.len(),
            match side {
                FileSide::Input => "input",
                FileSide::Output => "output",
            },
            if names.len() == 1 { "" } else { "s" }
        ));
    }

    /// Right-click: re-index the clicked row, or the whole multi-select when it is part of it.
    fn reindex_context_selection(&mut self, side: FileSide, clicked: &str) {
        if !self.is_selected(side, clicked) {
            self.select_file(side, clicked.to_string());
            self.reindex_names(side, &[clicked.to_string()]);
            return;
        }
        if self.selected.len() > 1 {
            let names = self.selected_names_ordered();
            self.reindex_names(side, &names);
        } else {
            self.reindex_names(side, &[clicked.to_string()]);
        }
    }

    /// Build egui textures for disk-loaded thumbs that have none yet.
    fn hydrate_preview_textures(&mut self, ctx: &egui::Context) {
        for (key, entry) in self.preview_cache.iter_mut() {
            if entry.texture.is_some() {
                continue;
            }
            let Some(Ok(thumb)) = entry.thumb.as_ref() else {
                continue;
            };
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [thumb.width as usize, thumb.height as usize],
                &thumb.rgba,
            );
            entry.texture = Some(ctx.load_texture(
                format!("thumb-{key}"),
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
    }

    fn preview_path_for_key(&self, key: &str) -> Option<PathBuf> {
        if let Some(name) = key.strip_prefix("i:") {
            Some(self.prefs.input_dir.join(name))
        } else if let Some(name) = key.strip_prefix("o:") {
            Some(self.prefs.output_dir.join(name))
        } else {
            None
        }
    }

    /// True when an encode job is using heavy software libvpx (opaque VP8/9 CPU or non-hybrid α).
    fn cpu_encode_active(&self) -> bool {
        if !(self.busy && matches!(self.job, Some(JobKind::Encode))) {
            return false;
        }
        // Opaque VP9 + hardware uses QSV — don't throttle previews as a CPU encode.
        if self.prefs.slot1.opaque_video.is_libvpx()
            && !(self.prefs.slot1.use_hardware && self.prefs.slot1.opaque_video.is_qsv())
        {
            return true;
        }
        // α VP9/.webm + hardware uses QSV+libvpx hybrid — keep previews responsive.
        let hybrid_alpha = self.prefs.slot1.use_hardware
            && self.prefs.slot1.alpha_video == AlphaVideo::Vp9
            && self.prefs.slot1.alpha_container == OutContainer::Webm;
        if hybrid_alpha {
            return false;
        }
        // Other α delivers use full libvpx — throttle if any known-α input is in the batch.
        self.input_files.iter().any(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            self.preview_cache
                .get(&Self::preview_key(FileSide::Input, name))
                .and_then(|e| e.summary.as_ref())
                .and_then(|r| r.as_ref().ok())
                .is_some_and(|s| s.has_alpha)
        })
    }

    /// True while a local libvmaf job owns ffmpeg (F5 must not compete with peeks/thumbs).
    fn vmaf_job_active(&self) -> bool {
        self.busy && matches!(self.job, Some(JobKind::Vmaf))
    }

    /// All logical CPUs for preview workers; leave most free while CPU encode / VMAF runs.
    fn preview_worker_count(&self) -> usize {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .max(1);
        if self.cpu_encode_active() || self.vmaf_job_active() {
            (cores / 4).max(1)
        } else {
            cores
        }
    }

    /// Farm chunk intermediates: chips only when `skip_chunk_preview_enrich`; peek/thumb over sshfs starves delivers.
    fn preview_key_is_farm_chunk(key: &str) -> bool {
        key.strip_prefix("o:")
            .is_some_and(|name| is_chunk_filename(name))
    }

    /// Esc while idle: stop peek/thumb workers; chips stay; F5 resumes.
    fn defer_preview_enrich(&mut self) {
        self.preview_enrich_deferred = true;
        self.cache_gen.fetch_add(1, Ordering::Relaxed);
        self.push_session("preview enrich deferred (Esc); F5 to resume peeks/thumbs");
    }

    /// Drop stale cache entries; fast-probe chips in parallel, then enrich peeks + thumbs.
    /// During local VMAF, only chip-index new/changed files (defer peeks/thumbs until the job ends).
    fn start_preview_cache(&mut self) {
        let refresh_mtime = std::mem::take(&mut self.mtime_refresh_on_next_lists);
        // Inputs first so list selection / Flamenco targets get peeks before chunk leftovers.
        let mut jobs: Vec<(String, PathBuf)> = Vec::new();
        for (side, files, dir) in [
            (FileSide::Input, &self.input_files, &self.prefs.input_dir),
            (FileSide::Output, &self.output_files, &self.prefs.output_dir),
        ] {
            for path in files {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let key = Self::preview_key(side, name);
                jobs.push((key, dir.join(name)));
            }
        }
        let key_set: HashSet<_> = jobs.iter().map(|(k, _)| k.clone()).collect();
        let parked = self.parked_preview_keys();
        self.preview_cache
            .retain(|k, _| key_set.contains(k) || parked.contains(k));

        // Full probe vs enrich-only (disk hit with chips but missing peeks/thumb).
        // Idle list cadence / Esc / VMAF: chips for new/stale only; skip bitrate enrich + thumbs this pass.
        let defer_enrich = self.vmaf_job_active()
            || std::mem::take(&mut self.lists_idle_pending)
            || self.preview_enrich_deferred;
        let skip_chunk_enrich = self.prefs.skip_chunk_preview_enrich;
        let mut to_fast = VecDeque::new();
        let mut to_enrich_in = VecDeque::new();
        let mut to_enrich_out = VecDeque::new();
        let mut to_mtime = VecDeque::new();
        for (key, path) in jobs {
            let skip_chunk =
                skip_chunk_enrich && Self::preview_key_is_farm_chunk(&key);
            if let Some(e) = self.preview_cache.get(&key) {
                if e.fresh_for_ui(&path) {
                    // Manual F5: cheap fingerprint so center-column mtime isn't sticky after farm preserve.
                    if refresh_mtime {
                        to_mtime.push_back((key.clone(), path.clone()));
                    }
                    // Chunks (pref): clear the rate-chip spinner without share I/O (tagged avg is enough).
                    if skip_chunk {
                        if !e.bitrates_ready {
                            if let Some(e) = self.preview_cache.get_mut(&key) {
                                e.bitrates_ready = true;
                            }
                        }
                        continue;
                    }
                    let need_rates = !e.bitrates_ready;
                    let need_thumb = e.thumb.is_none();
                    if !defer_enrich && (need_rates || need_thumb) {
                        if key.starts_with("i:") {
                            to_enrich_in.push_back((key, path, need_rates, need_thumb));
                        } else {
                            to_enrich_out.push_back((key, path, need_rates, need_thumb));
                        }
                    }
                    continue;
                }
                // Stale / re-index: re-probe without wiping VMAF (Fast keeps score if fingerprint matches).
                if let Some(e) = self.preview_cache.get_mut(&key) {
                    e.pending = true;
                }
            } else {
                self.preview_cache
                    .insert(key.clone(), PreviewCacheEntry::pending());
            }
            to_fast.push_back((key, path));
        }
        let mut to_enrich = to_enrich_in;
        to_enrich.append(&mut to_enrich_out);
        if to_fast.is_empty() && to_enrich.is_empty() && to_mtime.is_empty() {
            return;
        }

        let gen = self.cache_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let gen_flag = Arc::clone(&self.cache_gen);
        let (tx, rx) = mpsc::channel();
        self.cache_rx = Some(rx);

        let fast_q = Arc::new(Mutex::new(to_fast));
        let enrich_q = Arc::new(Mutex::new(to_enrich));
        let mtime_q = Arc::new(Mutex::new(to_mtime));
        let workers = self.preview_worker_count();
        for _ in 0..workers {
            let fast_q = Arc::clone(&fast_q);
            let enrich_q = Arc::clone(&enrich_q);
            let mtime_q = Arc::clone(&mtime_q);
            let gen_flag = Arc::clone(&gen_flag);
            let tx = tx.clone();
            thread::spawn(move || {
                loop {
                    if gen_flag.load(Ordering::Relaxed) != gen {
                        break;
                    }
                    // Prefer fast chip probes so the list lights up before peeks/thumbs.
                    let next_fast = fast_q.lock().ok().and_then(|mut q| q.pop_front());
                    if let Some((name, path)) = next_fast {
                        let summary = media_summary_fast(&path);
                        if tx
                            .send(PreviewMsg::Fast {
                                gen,
                                name: name.clone(),
                                summary: summary.clone(),
                            })
                            .is_err()
                        {
                            break;
                        }
                        let skip_chunk = skip_chunk_enrich
                            && name
                                .strip_prefix("o:")
                                .is_some_and(|n| is_chunk_filename(n));
                        // During VMAF / Esc defer: chips only; peeks/thumbs wait.
                        // Chunks (pref): accept tagged avg as "ready"; no packet walk / thumb on the share.
                        if !defer_enrich {
                            if let Ok(mut s) = summary {
                                if skip_chunk {
                                    let _ = tx.send(PreviewMsg::Bitrates {
                                        gen,
                                        name,
                                        peak_video_kbps: s.peak_video_kbps,
                                        avg_video_kbps: s.avg_video_kbps,
                                        peak_audio_kbps: s.peak_audio_kbps,
                                    });
                                } else {
                                    enrich_summary_bitrates(&path, &mut s);
                                    let _ = tx.send(PreviewMsg::Bitrates {
                                        gen,
                                        name: name.clone(),
                                        peak_video_kbps: s.peak_video_kbps,
                                        avg_video_kbps: s.avg_video_kbps,
                                        peak_audio_kbps: s.peak_audio_kbps,
                                    });
                                    let thumb = thumbnail_rgba(&path, s.duration_s);
                                    let _ = tx.send(PreviewMsg::Thumb { gen, name, thumb });
                                }
                            }
                        }
                        continue;
                    }
                    let next_mtime = mtime_q.lock().ok().and_then(|mut q| q.pop_front());
                    if let Some((name, path)) = next_mtime {
                        if let Some((file_size, mtime_secs)) = preview_cache::file_fingerprint(&path)
                        {
                            if tx
                                .send(PreviewMsg::Mtime {
                                    gen,
                                    name,
                                    file_size,
                                    mtime_secs,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        continue;
                    }
                    let next_enrich = enrich_q.lock().ok().and_then(|mut q| q.pop_front());
                    let Some((name, path, need_rates, need_thumb)) = next_enrich else {
                        break;
                    };
                    // Disk/RAM already has chips — only finish missing peeks / thumb.
                    let Ok(mut s) = media_summary_fast(&path) else {
                        continue;
                    };
                    if need_rates {
                        enrich_summary_bitrates(&path, &mut s);
                        if tx
                            .send(PreviewMsg::Bitrates {
                                gen,
                                name: name.clone(),
                                peak_video_kbps: s.peak_video_kbps,
                                avg_video_kbps: s.avg_video_kbps,
                                peak_audio_kbps: s.peak_audio_kbps,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    if need_thumb {
                        let thumb = thumbnail_rgba(&path, s.duration_s);
                        let _ = tx.send(PreviewMsg::Thumb { gen, name, thumb });
                    }
                }
            });
        }
    }

    fn apply_preview_msg(&mut self, ctx: &egui::Context, msg: PreviewMsg) {
        match msg {
            PreviewMsg::Fast { gen, name, summary } => {
                if gen != self.cache_gen.load(Ordering::Relaxed) {
                    return;
                }
                let (source_path, file_size, mtime_secs) =
                    match self.preview_path_for_key(&name) {
                        Some(p) => {
                            let (sz, mt) = preview_cache::file_fingerprint(&p).unwrap_or((0, 0));
                            (Some(p), sz, mt)
                        }
                        None => (None, 0, 0),
                    };
                let entry = self
                    .preview_cache
                    .entry(name.clone())
                    .or_insert_with(PreviewCacheEntry::pending);
                // Keep VMAF only while the on-disk file is unchanged.
                let same_file = entry.file_size == file_size
                    && entry.mtime_secs == mtime_secs
                    && entry.source_path == source_path;
                let keep_vmaf = if same_file { entry.vmaf_score } else { None };
                let drop_pair = entry.vmaf_score.is_some() && keep_vmaf.is_none();
                entry.pending = false;
                entry.bitrates_ready = false;
                entry.schema = MediaSummary::SCHEMA;
                // Failed probe: drop stale thumb so the UI doesn't show a picture + "ffprobe error".
                if summary.is_err() {
                    entry.thumb = None;
                    entry.texture = None;
                    entry.bitrates_ready = false;
                }
                entry.summary = Some(summary);
                entry.source_path = source_path;
                entry.file_size = file_size;
                entry.mtime_secs = mtime_secs;
                entry.vmaf_score = keep_vmaf;
                // Replaced encode → clear the other side so input meta doesn't keep a dead score.
                if drop_pair {
                    if let Some((side, bare)) = Self::split_preview_key(&name) {
                        if let Some(other_name) = self.counterpart_name(side, bare) {
                            let other_key =
                                Self::preview_key(Self::other_side(side), &other_name);
                            if let Some(e) = self.preview_cache.get_mut(&other_key) {
                                e.vmaf_score = None;
                            }
                        }
                    }
                }
            }
            PreviewMsg::Bitrates {
                gen,
                name,
                peak_video_kbps,
                avg_video_kbps,
                peak_audio_kbps,
            } => {
                if gen != self.cache_gen.load(Ordering::Relaxed) {
                    return;
                }
                let Some(entry) = self.preview_cache.get_mut(&name) else {
                    return;
                };
                if let Some(Ok(s)) = entry.summary.as_mut() {
                    s.peak_video_kbps = peak_video_kbps;
                    s.avg_video_kbps = avg_video_kbps;
                    s.peak_audio_kbps = peak_audio_kbps;
                }
                entry.bitrates_ready = true;
            }
            PreviewMsg::Thumb { gen, name, thumb } => {
                if gen != self.cache_gen.load(Ordering::Relaxed) {
                    return;
                }
                let mut texture = None;
                if let Ok(ref t) = thumb {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [t.width as usize, t.height as usize],
                        &t.rgba,
                    );
                    texture = Some(ctx.load_texture(
                        format!("thumb-{name}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    ));
                }
                let entry = self
                    .preview_cache
                    .entry(name)
                    .or_insert_with(PreviewCacheEntry::pending);
                entry.thumb = Some(thumb);
                entry.texture = texture;
            }
            PreviewMsg::Mtime {
                gen,
                name,
                file_size,
                mtime_secs,
            } => {
                if gen != self.cache_gen.load(Ordering::Relaxed) {
                    return;
                }
                let Some(entry) = self.preview_cache.get_mut(&name) else {
                    return;
                };
                entry.file_size = file_size;
                entry.mtime_secs = mtime_secs;
                if let Some(Ok(s)) = entry.summary.as_mut() {
                    s.mtime_unix = mtime_secs;
                }
            }
        }
    }

    fn poll_preview_cache(&mut self, ctx: &egui::Context) {
        self.hydrate_preview_textures(ctx);
        let Some(rx) = self.cache_rx.take() else {
            return;
        };
        let mut got_any = false;
        let mut keep = true;
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    got_any = true;
                    self.apply_preview_msg(ctx, msg);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    keep = false;
                    break;
                }
            }
        }
        if keep {
            self.cache_rx = Some(rx);
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        } else {
            // All workers done — persist whatever we have (chips + peeks + thumbs).
            self.schedule_preview_cache_save();
        }
        if got_any {
            ctx.request_repaint();
        }
    }

    /// Queue folder-or-parent resolve off the UI thread (share `is_dir` can hitch).
    fn set_folder_from_path(&mut self, is_input: bool, path: PathBuf) {
        let (tx, rx) = mpsc::channel();
        self.dnd_folder_rx = Some(rx);
        thread::spawn(move || {
            let dir = if path.is_dir() {
                Ok(path)
            } else if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
                Ok(parent.to_path_buf())
            } else {
                Err(format!(
                    "drop ignored (not a folder): {}",
                    path.display()
                ))
            };
            let _ = tx.send((is_input, dir));
        });
    }

    /// Apply a completed folder-drop resolve (prefs + list refresh, or error alert).
    fn poll_dnd_folder(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.dnd_folder_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok((is_input, Ok(dir))) => {
                if is_input {
                    self.prefs.input_dir = dir;
                    self.input_dir_ok = true;
                } else {
                    self.prefs.output_dir = dir;
                    self.output_dir_ok = true;
                }
                let _ = prefs::save(&self.prefs);
                self.request_refresh_lists();
                ctx.request_repaint();
            }
            Ok((_, Err(msg))) => {
                self.alert_error("Drop", msg);
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.dnd_folder_rx = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
    }

    /// Pointer for folder DnD: egui often has none (or a stale pos) during an OS file drag.
    fn dnd_pointer(ctx: &egui::Context) -> Option<egui::Pos2> {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        // During an OS file drag, prefer the real cursor; egui's last pos is often stale.
        if hovering {
            os_cursor_egui_pos(ctx)
                .or_else(|| ctx.pointer_interact_pos())
                .or_else(|| ctx.pointer_latest_pos())
        } else {
            ctx.pointer_interact_pos()
                .or_else(|| ctx.pointer_latest_pos())
                .or_else(|| os_cursor_egui_pos(ctx))
        }
    }

    /// Which pane contains `p`, if either.
    fn pane_at(&self, p: egui::Pos2) -> Option<FileSide> {
        if self.input_rect.is_some_and(|r| r.contains(p)) {
            Some(FileSide::Input)
        } else if self.output_rect.is_some_and(|r| r.contains(p)) {
            Some(FileSide::Output)
        } else {
            None
        }
    }

    /// Apply OS file drops using the pane under the cursor (Win32 fallback when egui has no pos).
    fn handle_folder_dnd(&mut self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });

        // Live hit-test every drag frame (OS cursor) so outline works even if egui pointer is dead.
        // Only update when we hit a pane; never clear sticky on a miss (egui often reports a stale pos outside the window during OS file drags).
        if hovering {
            if let Some(p) = Self::dnd_pointer(ctx) {
                if let Some(side) = self.pane_at(p) {
                    self.dnd_hover_side = Some(side);
                }
            }
            let stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(80, 160, 255));
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("dnd_overlay"),
            ));
            match self.dnd_hover_side {
                Some(FileSide::Input) => {
                    if let Some(r) = self.input_rect {
                        painter.rect_stroke(r, 4.0, stroke, egui::StrokeKind::Inside);
                    }
                }
                Some(FileSide::Output) => {
                    if let Some(r) = self.output_rect {
                        painter.rect_stroke(r, 4.0, stroke, egui::StrokeKind::Inside);
                    }
                }
                None => {}
            }
            ctx.request_repaint();
        } else if dropped.is_empty() {
            self.dnd_hover_side = None;
        }

        if dropped.is_empty() {
            return;
        }

        let Some(path) = dropped.into_iter().next() else {
            return;
        };
        // Confirm the patched winit path delivered something (incl. smb:// → kio-fuse).
        self.push_session(format!("drop received: {}", path.display()));
        let pointer = Self::dnd_pointer(ctx);
        let side = self
            .dnd_hover_side
            .or_else(|| pointer.and_then(|p| self.pane_at(p)))
            .or_else(|| {
                // Exactly one pane needs a folder: accept the drop without a reliable pointer.
                let in_pick = !Self::folder_configured(&self.prefs.input_dir)
                    || !self.folder_ok_cached(true);
                let out_pick = !Self::folder_configured(&self.prefs.output_dir)
                    || !self.folder_ok_cached(false);
                match (in_pick, out_pick) {
                    (true, false) => Some(FileSide::Input),
                    (false, true) => Some(FileSide::Output),
                    _ => None,
                }
            });
        self.dnd_hover_side = None;
        match side {
            Some(FileSide::Input) => self.set_folder_from_path(true, path),
            Some(FileSide::Output) => self.set_folder_from_path(false, path),
            None => {
                self.alert_error(
                    "Drop",
                    "drop a folder onto the Input or Output pane to set it",
                );
            }
        }
    }

    /// Idle re-scan interval so farm/external outputs appear without a manual refresh.
    const LISTS_IDLE_REFRESH: Duration = Duration::from_secs(60);

    /// Path configured in prefs (non-empty); does not touch the filesystem.
    fn folder_configured(dir: &Path) -> bool {
        !dir.as_os_str().is_empty()
    }

    /// Last known reachability from a background scan (safe on the UI thread).
    fn folder_ok_cached(&self, is_input: bool) -> bool {
        if is_input {
            Self::folder_configured(&self.prefs.input_dir) && self.input_dir_ok
        } else {
            Self::folder_configured(&self.prefs.output_dir) && self.output_dir_ok
        }
    }

    /// Both folders configured (encode/VMAF gates); no share `is_dir` on the UI thread.
    fn folders_configured(&self) -> bool {
        Self::folder_configured(&self.prefs.input_dir)
            && Self::folder_configured(&self.prefs.output_dir)
    }

    /// Queue a background Input/Output scan; coalesces if one is already running.
    fn request_refresh_lists(&mut self) {
        if self.lists_inflight {
            self.lists_queued = true;
            return;
        }
        self.spawn_lists_scan();
    }

    fn spawn_lists_scan(&mut self) {
        self.lists_inflight = true;
        self.lists_queued = false;
        self.lists_gen = self.lists_gen.wrapping_add(1);
        let gen = self.lists_gen;
        let in_dir = self.prefs.input_dir.clone();
        let out_dir = self.prefs.output_dir.clone();
        let purge_vmaf = std::mem::take(&mut self.vmaf_purge_on_next_lists);
        // Taken here so a coalesced idle+manual request still chips-only only when idle armed this spawn.
        let idle_chips_only = std::mem::take(&mut self.lists_idle_pending);
        let (tx, rx) = mpsc::channel();
        self.lists_rx = Some(rx);
        thread::spawn(move || {
            let mut result = scan_media_lists(gen, &in_dir, &out_dir, purge_vmaf);
            result.idle_chips_only = idle_chips_only;
            let _ = tx.send(result);
        });
    }

    fn poll_lists_refresh(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.lists_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.apply_lists_scan(result);
                if self.lists_queued {
                    self.spawn_lists_scan();
                }
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.lists_rx = Some(rx);
                // Keep the UI alive while a slow share scan runs.
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.lists_inflight = false;
                if self.lists_queued {
                    self.spawn_lists_scan();
                }
            }
        }
    }

    fn apply_lists_scan(&mut self, result: ListsScanResult) {
        if result.gen != self.lists_gen {
            // Stale scan (folder changed mid-flight).
            self.lists_inflight = false;
            return;
        }
        self.lists_inflight = false;
        self.lists_refreshed_at = Instant::now();
        self.input_dir_ok = result.input_ok;
        self.output_dir_ok = result.output_ok;
        self.input_files = result.input_files;
        self.output_files = result.output_files;
        self.input_listed_bytes = result.input_bytes;
        self.output_listed_bytes = result.output_bytes;
        self.input_file_sizes = result.input_sizes;
        self.output_file_sizes = result.output_sizes;
        // Prune multi-select / primary if files vanished from disk.
        if let Some((side, name)) = self.active.clone() {
            let alive: HashSet<String> = self.names_for(side).into_iter().collect();
            self.selected.retain(|n| alive.contains(n));
            if let Some(a) = self.selection_anchor.clone() {
                if !alive.contains(&a) {
                    self.selection_anchor = self.selected.iter().next().cloned();
                }
            }
            if !alive.contains(&name) {
                if let Some(next) = self.selected.iter().next().cloned() {
                    self.set_primary(side, next);
                } else {
                    self.clear_active();
                }
            } else if self.selected.is_empty() {
                self.selected.insert(name);
            }
        }
        if self.input_files.is_empty() && self.output_files.is_empty() {
            self.mtime_refresh_on_next_lists = false;
            self.cache_gen.fetch_add(1, Ordering::Relaxed);
            self.cache_rx = None;
            // Preserve undo-parked thumbs/metadata even when both panes are empty.
            let parked = self.parked_preview_keys();
            self.preview_cache.retain(|k, _| parked.contains(k));
        } else {
            // Idle scan: start_preview_cache takes this for chips-only defer.
            self.lists_idle_pending = result.idle_chips_only;
            self.start_preview_cache();
        }
        // Sidecars gathered off-thread; apply into preview_cache (no share read_dir here).
        let mut imported = 0usize;
        for (out_name, input, score) in result.vmaf_sidecars {
            let already = self
                .preview_cache
                .get(&Self::preview_key(FileSide::Output, &out_name))
                .and_then(|e| e.vmaf_score)
                .is_some();
            if already {
                continue;
            }
            self.persist_vmaf_score(&input, &out_name, score);
            imported += 1;
        }
        if imported > 0 {
            self.push_session(format!("imported {imported} farm VMAF sidecar(s)"));
        }
        if result.vmaf_purged > 0 {
            self.push_session(format!(
                "purged {} unused VMAF sidecar(s)",
                result.vmaf_purged
            ));
        }
        if result.vmaf_hidden > 0 {
            self.push_session(format!(
                "hid {} VMAF sidecar(s)",
                result.vmaf_hidden
            ));
        }
        // Output deleted/renamed → drop orphaned input (and vice versa) VMAF so meta stays live.
        if self.scrub_stale_vmaf() {
            self.schedule_preview_cache_save();
        }
    }

    /// Metadata pass: bulk total + per-basename sizes (one share hit per file).
    fn file_size_map(files: &[PathBuf]) -> (u64, HashMap<String, u64>) {
        let mut map = HashMap::new();
        let mut total = 0u64;
        for p in files {
            let Ok(meta) = std::fs::metadata(p) else {
                continue;
            };
            let len = meta.len();
            total = total.saturating_add(len);
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                map.insert(name.to_string(), len);
            }
        }
        (total, map)
    }

    /// Pane footer: listed count + total size (e.g. `15 items · 129.83 GB`).
    fn folder_size_footer(count: usize, bytes: u64) -> String {
        let noun = if count == 1 { "item" } else { "items" };
        format!("{count} {noun} · {}", format_bytes(bytes))
    }

    /// 1-based index of the primary row in the ↑/↓ nav list (None if inactive on this side).
    fn active_nav_index(&self, side: FileSide) -> Option<usize> {
        let (a_side, name) = self.active.as_ref()?;
        if *a_side != side {
            return None;
        }
        self.names_for_nav(side)
            .iter()
            .position(|n| n == name)
            .map(|i| i + 1)
    }

    /// Size for one basename from the last list scan, else preview_cache fingerprint (no share I/O).
    fn cached_file_bytes(&self, side: FileSide, name: &str) -> u64 {
        let map = match side {
            FileSide::Input => &self.input_file_sizes,
            FileSide::Output => &self.output_file_sizes,
        };
        if let Some(&n) = map.get(name) {
            return n;
        }
        self.preview_cache
            .get(&Self::preview_key(side, name))
            .map(|e| e.file_size)
            .unwrap_or(0)
    }

    /// Sum sizes for basenames on `side` from scan maps / preview_cache (missing → 0).
    fn sum_named_bytes(&self, side: FileSide, names: &[String]) -> u64 {
        names
            .iter()
            .map(|n| self.cached_file_bytes(side, n))
            .sum()
    }

    /// Bytes of each selected name's counterpart on the other side (skips unpaired).
    fn sum_counterpart_bytes(&self, side: FileSide, names: &[String]) -> u64 {
        let other = Self::other_side(side);
        names
            .iter()
            .filter_map(|n| self.counterpart_name(side, n))
            .map(|c| self.cached_file_bytes(other, &c))
            .sum()
    }

    /// Footer: active index + selected total/compare (when this side is active), then bulk folder total.
    fn ui_folder_footer(&self, ui: &mut egui::Ui, side: FileSide) {
        let bulk_count = match side {
            FileSide::Input => self.input_files.len(),
            FileSide::Output => self.output_files.len(),
        };
        let bulk_bytes = match side {
            FileSide::Input => self.input_listed_bytes,
            FileSide::Output => self.output_listed_bytes,
        };
        let active_here = self.active.as_ref().is_some_and(|(s, _)| *s == side);
        let sel = if active_here {
            self.selected_names_ordered()
        } else {
            Vec::new()
        };

        ui.horizontal(|ui| {
            if active_here && !sel.is_empty() {
                let nav_total = self.names_for_nav(side).len().max(1);
                if let Some(idx) = self.active_nav_index(side) {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{idx}/{nav_total}")).small(),
                        )
                        .truncate(),
                    );
                    ui.label(egui::RichText::new("·").small().weak());
                }
                let sel_bytes = self.sum_named_bytes(side, &sel);
                let sel_label = if sel.len() > 1 {
                    format!("{} sel · {}", sel.len(), format_bytes(sel_bytes))
                } else {
                    format_bytes(sel_bytes)
                };
                ui.add(egui::Label::new(egui::RichText::new(sel_label).small()).truncate());
                // Selection Δ only on Output (vs paired inputs); Input footer stays count/size only.
                if side == FileSide::Output {
                    let in_bytes = self.sum_counterpart_bytes(side, &sel);
                    if in_bytes > 0 {
                        if let Some(d) = size_delta(in_bytes, sel_bytes) {
                            Self::ui_size_delta_labels(ui, d, true);
                        }
                    }
                }
                ui.label(egui::RichText::new("·").small().weak());
            }

            ui.add(
                egui::Label::new(
                    egui::RichText::new(Self::folder_size_footer(bulk_count, bulk_bytes)).small(),
                )
                .truncate(),
            );
            // Bulk folder compare only on Output.
            if side == FileSide::Output {
                if let Some(d) = size_delta(self.input_listed_bytes, self.output_listed_bytes) {
                    Self::ui_size_delta_labels(ui, d, true);
                }
            }
        });
    }

    /// ↓/% green or ↑/% red — same markers as center Size row / test compare strip.
    /// `small` matches pane footer text size when true.
    fn ui_size_delta_labels(ui: &mut egui::Ui, delta: SizeDelta, small: bool) {
        let green = egui::Color32::from_rgb(80, 180, 100);
        let red = egui::Color32::from_rgb(220, 90, 80);
        let label = |ui: &mut egui::Ui, color: egui::Color32, text: String| {
            let mut rt = egui::RichText::new(text).color(color);
            if small {
                rt = rt.small();
            }
            ui.label(rt);
        };
        match delta {
            SizeDelta::Smaller { pct, bytes } => {
                label(ui, green, format!("↓{pct}%"));
                ui.add_space(2.0);
                label(ui, green, format!("↓{}", format_bytes(bytes)));
            }
            SizeDelta::Larger { pct, bytes } => {
                label(ui, red, format!("↑{pct}%"));
                ui.add_space(2.0);
                label(ui, red, format!("↑{}", format_bytes(bytes)));
            }
            SizeDelta::Same => {}
        }
    }

    /// Once a minute while idle: re-list folders and top up preview cache (e.g. farm delivers).
    fn tick_idle_list_refresh(&mut self, ctx: &egui::Context) {
        if !(self.history_idle() && self.rename_edit.is_none()) {
            return;
        }
        let due = self.lists_refreshed_at + Self::LISTS_IDLE_REFRESH;
        let now = Instant::now();
        if now >= due {
            // Chips-only enrich on this pass (manual F5 / folder change keep full enrich).
            self.lists_idle_pending = true;
            self.request_refresh_lists();
            // Don't spin until the scan finishes; cadence is from request time.
            self.lists_refreshed_at = Instant::now();
        }
        let next = self.lists_refreshed_at + Self::LISTS_IDLE_REFRESH;
        ctx.request_repaint_after(next.saturating_duration_since(Instant::now()));
    }

    /// UI session pane + durable `session.log` (UI-only actions; not job-mirrored lines).
    fn push_session(&mut self, line: impl Into<String>) {
        let line = line.into();
        let _ = prefs::append_session_log(&line);
        self.session_log.push(line);
        trim_log(&mut self.session_log);
        // Do not rewrite disk from the UI tail — job lines live on disk beyond the pane.
    }

    /// Important error: session log + modal. Never auto-expands the log panel.
    fn alert_error(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.alert_error_with(title, message, AlertAfterOk::None);
    }

    /// Like [`Self::alert_error`], but run `after_ok` only if the user clicks OK (not Esc / Open log).
    fn alert_error_with(
        &mut self,
        title: impl Into<String>,
        message: impl Into<String>,
        after_ok: AlertAfterOk,
    ) {
        let title = title.into();
        let message = message.into();
        self.push_session(message.clone());
        self.pending_alert = Some(AlertPrompt {
            title,
            message,
            after_ok,
        });
    }

    /// Modal only when the session line was already written another way.
    fn show_alert(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.pending_alert = Some(AlertPrompt {
            title: title.into(),
            message: message.into(),
            after_ok: AlertAfterOk::None,
        });
    }

    /// Session pane only — durable line already written by [`job_log::JobLog`].
    fn note_session_ui(&mut self, line: impl Into<String>) {
        self.session_log.push(line.into());
        trim_log(&mut self.session_log);
    }

    fn push_file_log(&mut self, file: &str, line: impl Into<String>) {
        let lines = self.file_logs.entry(file.to_string()).or_default();
        lines.push(line.into());
        trim_log(lines);
    }

    /// Refresh rfd parent handles from the live eframe window (call each frame).
    fn cache_dialog_parent(&mut self, frame: &eframe::Frame) {
        if let (Ok(w), Ok(d)) = (frame.window_handle(), frame.display_handle()) {
            self.dialog_parent = Some(NativeDialogParent {
                window: w.as_raw(),
                display: d.as_raw(),
            });
        }
    }

    /// File/folder picker parented to the main window; shows hidden files (e.g. `.vmaf.json`).
    fn file_dialog(&self) -> rfd::FileDialog {
        let mut d = rfd::FileDialog::new().set_show_hidden_files(true);
        if let Some(parent) = &self.dialog_parent {
            d = d.set_parent(parent);
        }
        d
    }

    fn pick_input_folder(&mut self) {
        if let Some(path) = self.file_dialog().pick_folder() {
            self.prefs.input_dir = path;
            self.input_dir_ok = true;
            let _ = prefs::save(&self.prefs);
            self.request_refresh_lists();
        }
    }

    fn pick_output_folder(&mut self) {
        if let Some(path) = self.file_dialog().pick_folder() {
            self.prefs.output_dir = path;
            self.output_dir_ok = true;
            let _ = prefs::save(&self.prefs);
            self.request_refresh_lists();
        }
    }

    fn export_profile(&mut self) {
        if let Some(path) = self
            .file_dialog()
            .add_filter("GigaMux profile", &["json"])
            .set_file_name("gigamux-profile.json")
            .save_file()
        {
            match prefs::export_profile(&self.prefs, &path) {
                Ok(()) => self.push_session(format!("exported profile → {}", path.display())),
                Err(e) => self.alert_error("Export", format!("export failed: {e}")),
            }
        }
    }

    fn import_profile(&mut self) {
        if let Some(path) = self
            .file_dialog()
            .add_filter("GigaMux profile", &["json"])
            .pick_file()
        {
            match prefs::import_profile(&path) {
                Ok(mut p) => {
                    p.sanitize_targets();
                    self.gpu_warn = p.sanitize_slot_gpus(&self.hw.nvenc);
                    self.prefs = p;
                    let (maxrate, cq) = Self::draft_edits_from_prefs(&self.prefs);
                    self.maxrate_override_edit = maxrate;
                    self.cq_override_edit = cq;
                    self.input_dir_ok = Self::folder_configured(&self.prefs.input_dir);
                    self.output_dir_ok = Self::folder_configured(&self.prefs.output_dir);
                    let _ = prefs::save(&self.prefs);
                    self.request_refresh_lists();
                    self.push_session(format!("imported profile ← {}", path.display()));
                }
                Err(e) => self.alert_error("Import", format!("import failed: {e}")),
            }
        }
    }

    /// Apply selected purge slices from the Alt-at-launch dialog.
    fn apply_purge(&mut self, p: &PurgePrompt) {
        let d = Prefs::default();
        let mut parts: Vec<String> = Vec::new();
        let mut touched_prefs = false;

        if p.folders {
            self.prefs.input_dir = d.input_dir.clone();
            self.prefs.output_dir = d.output_dir.clone();
            touched_prefs = true;
            parts.push("folders".into());
        }
        if p.targets {
            self.prefs.slot1.opaque_video = d.slot1.opaque_video;
            self.prefs.slot1.opaque_container = d.slot1.opaque_container;
            self.prefs.slot1.alpha_video = d.slot1.alpha_video;
            self.prefs.slot1.alpha_container = d.slot1.alpha_container;
            self.prefs.slot2 = EncodeSlot::default_slot2();
            self.prefs.slot3 = EncodeSlot::default();
            self.prefs.slot4 = EncodeSlot::default();
            self.prefs.test_mode = false;
            self.prefs.test_slot_count = 2;
            touched_prefs = true;
            parts.push("targets".into());
        }
        if p.hardware {
            self.prefs.slot1.use_hardware = d.slot1.use_hardware;
            self.prefs.slot2.use_hardware = d.slot2.use_hardware;
            self.prefs.slot3.use_hardware = d.slot3.use_hardware;
            self.prefs.slot4.use_hardware = d.slot4.use_hardware;
            self.prefs.slot1.gpu = d.slot1.gpu;
            self.prefs.slot2.gpu = d.slot2.gpu;
            self.prefs.slot3.gpu = d.slot3.gpu;
            self.prefs.slot4.gpu = d.slot4.gpu;
            touched_prefs = true;
            parts.push("hardware".into());
        }
        if p.bitrate {
            self.prefs.ceiling_mode = d.ceiling_mode;
            for &b in &TestBatch::ALL {
                self.prefs.slot_mut(b).maxrate_override_k = d.slot(b).maxrate_override_k;
                self.prefs.slot_mut(b).cq_override = d.slot(b).cq_override;
            }
            self.maxrate_override_edit = Default::default();
            self.cq_override_edit = Default::default();
            touched_prefs = true;
            parts.push("bitrate".into());
        }
        if p.misc {
            self.prefs.preserve_obs_metadata = d.preserve_obs_metadata;
            self.prefs.preserve_mtime = d.preserve_mtime;
            self.prefs.write_encoder_metadata = d.write_encoder_metadata;
            self.prefs.warn_recycle_delete = d.warn_recycle_delete;
            self.prefs.warn_permanent_delete = d.warn_permanent_delete;
            self.prefs.job_done_chime = d.job_done_chime;
            self.prefs.minimize_to_tray = d.minimize_to_tray;
            self.prefs.check_ignore_orphan_outputs = d.check_ignore_orphan_outputs;
            self.prefs.auto_vmaf_when_idle = d.auto_vmaf_when_idle;
            self.prefs.purge_unused_vmaf_on_open = d.purge_unused_vmaf_on_open;
            self.prefs.work_during_inactivity = d.work_during_inactivity;
            self.prefs.flamenco_manager_url = d.flamenco_manager_url;
            self.prefs.flamenco_scripts_dir = d.flamenco_scripts_dir;
            self.prefs.flamenco_check_exe = d.flamenco_check_exe;
            self.prefs.flamenco_worker_tag = d.flamenco_worker_tag;
            self.prefs.flamenco_ffmpeg_exe = d.flamenco_ffmpeg_exe;
            self.prefs.flamenco_chunking = d.flamenco_chunking;
            self.prefs.flamenco_chunks = d.flamenco_chunks;
            self.prefs.flamenco_only_chunk_software = d.flamenco_only_chunk_software;
            self.prefs.flamenco_chunk_qsv_color = d.flamenco_chunk_qsv_color;
            self.prefs.flamenco_twoway_local = d.flamenco_twoway_local;
            self.prefs.flamenco_twoway_var = d.flamenco_twoway_var;
            self.prefs.flamenco_farm_probe = d.flamenco_farm_probe;
            self.prefs.flamenco_nvenc_gen_isolation = d.flamenco_nvenc_gen_isolation;
            touched_prefs = true;
            parts.push("misc".into());
        }
        if touched_prefs {
            self.prefs.sanitize_targets();
            self.gpu_warn = self.prefs.sanitize_slot_gpus(&self.hw.nvenc);
            let _ = prefs::save(&self.prefs);
            if p.folders {
                self.clear_active();
                self.request_refresh_lists();
            }
        }

        if p.session_log {
            self.session_log.clear();
            let _ = prefs::clear_session_log();
            parts.push("session log".into());
            let started = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            self.push_session(format!("—— session start {started} ——"));
            self.push_staged_helper_status();
        }
        if p.file_logs {
            self.file_logs.clear();
            parts.push("file logs".into());
        }
        if p.job_logs {
            match job_log::clear_encode_logs() {
                Ok(n) => parts.push(format!("job logs ({n})")),
                Err(e) => self.alert_error("Purge", format!("job log purge failed: {e}")),
            }
        }
        if p.unused_vmaf {
            // Run with the next output list scan (same worker path as startup purge).
            self.vmaf_purge_on_next_lists = true;
            parts.push("unused VMAF (queued)".into());
            self.request_refresh_lists();
        }

        if parts.is_empty() {
            self.push_session("purge: nothing selected");
        } else {
            self.push_session(format!("purged: {}", parts.join(", ")));
        }
    }

    /// Open the Flamenco sender dialog for the Input selection, `only_name`, or every input when none selected.
    fn open_flamenco_submit(&mut self, only_name: Option<String>) {
        let url = self.prefs.flamenco_manager_url.trim();
        if url.is_empty() {
            self.alert_error_with(
                "Flamenco",
                "set Flamenco Manager URL in Settings → Files",
                AlertAfterOk::OpenSettingsFiles,
            );
            return;
        }
        if !self.folders_configured() {
            self.alert_error(
                "Flamenco",
                "set both input and output folders before Flamenco submit",
            );
            return;
        }
        let names: Vec<String> = if let Some(n) = only_name {
            vec![n]
        } else if self.active.as_ref().is_some_and(|(s, _)| *s == FileSide::Input)
            && !self.selected.is_empty()
        {
            self.selected_names_ordered()
        } else {
            // No Input selection (or focus on Output) → send the whole Input list.
            self.names_for(FileSide::Input)
        };
        if names.is_empty() {
            self.alert_error("Flamenco", "no input files to send");
            return;
        }
        // Prefer preview_cache duration (no sync ffprobe on dialog open); 0 → “duration unknown”.
        let (estimate_name, estimate_duration_s) = names
            .first()
            .map(|n| {
                let dur = self
                    .preview_cache
                    .get(&Self::preview_key(FileSide::Input, n))
                    .or_else(|| {
                        self.preview_cache
                            .get(&Self::preview_key(FileSide::Output, n))
                    })
                    .and_then(|e| e.summary.as_ref())
                    .and_then(|s| s.as_ref().ok())
                    .map(|s| s.duration_s)
                    .filter(|&d| d > 0.0)
                    .unwrap_or(0.0);
                (n.clone(), dur)
            })
            .unwrap_or_default();
        self.pending_flamenco = Some(FlamencoSubmitPrompt {
            names,
            ffmpeg_exe: self.prefs.flamenco_ffmpeg_exe.clone(),
            chunking: self.prefs.flamenco_chunking,
            chunks: self.prefs.flamenco_chunks.clamp(2, FARM_CHUNK_MAX),
            only_chunk_software: self.prefs.flamenco_only_chunk_software,
            chunk_qsv_color: self.prefs.flamenco_chunk_qsv_color,
            farm_vmaf: FarmVmafMode::Off,
            submit_paused: false,
            priority: FARM_JOB_PRIORITY_DEFAULT,
            estimate_duration_s,
            estimate_name,
        });
    }

    /// Per-slot Flamenco encode task types that Send will use (opaque vs α when they differ).
    fn farm_task_type_summary_lines(&self) -> Vec<String> {
        let isol = self.prefs.flamenco_nvenc_gen_isolation;
        let mut lines = Vec::new();
        for &b in self.prefs.encode_batches() {
            let mut slot = self.prefs.slot(b).clone();
            slot.use_hardware = farm_slot_use_hardware(&slot);
            let ty_opaque = farm_task_type_for_slot(&slot, false, isol);
            let ty_alpha = farm_task_type_for_slot(&slot, true, isol);
            let label = if self.prefs.test_mode {
                format!("test{}", b.index() + 1)
            } else {
                "targets".into()
            };
            let hybrid = wants_qsv_alpha_hybrid(
                slot.use_hardware,
                true,
                slot.alpha_video == AlphaVideo::Vp9,
                slot.alpha_container == OutContainer::Webm,
            );
            if hybrid {
                lines.push(format!("{label} → hybrid qsv color + cpu α (α inputs)"));
            } else if ty_opaque == ty_alpha {
                lines.push(format!("{label} → {ty_opaque}"));
            } else {
                lines.push(format!("{label} → opaque {ty_opaque} / α {ty_alpha}"));
            }
        }
        lines
    }


    /// Submit the given inputs to Flamenco (one job each; stock worker `exec` via `GigaMux.js`).
    /// Validates on the UI thread, then posts jobs from a worker so large batches stay responsive.
    fn submit_flamenco_encode(
        &mut self,
        names: Vec<String>,
        farm_vmaf: FarmVmafMode,
        submit_paused: bool,
        priority: i32,
    ) {
        let priority = priority.clamp(FARM_JOB_PRIORITY_MIN, FARM_JOB_PRIORITY_MAX);
        // busy OR a draining submit thread (double-Esc frees busy but keeps event_rx until Done).
        if self.busy || self.event_rx.is_some() {
            return;
        }
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            self.alert_error_with(
                "Flamenco",
                "set Flamenco Manager URL in Settings → Files",
                AlertAfterOk::OpenSettingsFiles,
            );
            return;
        }
        if !self.folders_configured() {
            self.alert_error(
                "Flamenco",
                "set both input and output folders before Flamenco submit",
            );
            return;
        }
        for &b in self.prefs.encode_batches() {
            self.commit_maxrate_override_edit(b);
            self.commit_cq_override_edit(b);
        }
        if names.is_empty() {
            self.alert_error("Flamenco", "no input files to send");
            return;
        }
        // Local Deploy path remembered: catch missing GigaMux.js before Manager returns "job type unknown".
        let scripts_dir = self.prefs.flamenco_scripts_dir.trim();
        if !scripts_dir.is_empty() && !local_gigamux_js_present(scripts_dir) {
            self.alert_error_with(
                "Flamenco",
                format!(
                    "GigaMux.js is missing from:\n{scripts_dir}\n\nSettings → Files → Deploy GigaMux… then retry."
                ),
                AlertAfterOk::OpenSettingsFiles,
            );
            return;
        }
        // Local HW catalog is only for argv metadata / path checks — still re-probe.
        self.refresh_hw_probe("flamenco");
        // One job per input × encode slot (test mode → testN_ delivers + per-slot tags).
        let test_mode = self.prefs.test_mode;
        let slot_passes: Vec<(Option<TestBatch>, EncodeSlot)> = self
            .prefs
            .encode_batches()
            .iter()
            .map(|&b| {
                let mut slot = self.prefs.slot(b).clone();
                // Gen-aware farm mute (not sender-local effective_use_hardware).
                slot.use_hardware = farm_slot_use_hardware(&slot);
                let tb = if test_mode { Some(b) } else { None };
                (tb, slot)
            })
            .collect();
        let mut work: Vec<(String, Option<TestBatch>, EncodeSlot)> = Vec::new();
        for name in &names {
            for (tb, slot) in &slot_passes {
                work.push((name.clone(), *tb, slot.clone()));
            }
        }
        let exe_owned = {
            let t = self.prefs.flamenco_ffmpeg_exe.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        let want_chunk = self.prefs.flamenco_chunking;
        // Pref is a ceiling; per-input N = ceil(dur/3min) via farm_auto_chunks.
        let chunk_max = self.prefs.flamenco_chunks.clamp(2, FARM_CHUNK_MAX);
        let only_soft = self.prefs.flamenco_only_chunk_software;
        let chunk_qsv_color = self.prefs.flamenco_chunk_qsv_color;
        // Flamenco only HasPrefix-rewrites whole setting strings; brace paths inside argv JSON ourselves.
        let mut twoway_local = self.prefs.flamenco_twoway_local.trim().to_string();
        if twoway_local.is_empty() {
            // Match Manager drive-root two-way (e.g. `Z:\`) without requiring the Settings field every time.
            if let Some(inferred) = infer_twoway_local_prefix(&self.prefs.input_dir) {
                self.push_session(format!(
                    "Flamenco: using inferred shared path prefix {inferred} (set Settings → Files to override)"
                ));
                twoway_local = inferred;
            }
        }
        let twoway_var = {
            let t = self.prefs.flamenco_twoway_var.trim();
            if t.is_empty() {
                "shared_storage_path".to_string()
            } else {
                t.to_string()
            }
        };
        if twoway_local.is_empty() {
            self.push_session(
                "Flamenco: shared path prefix empty — Linux workers will see Windows paths; set Settings → Files → Shared path prefix",
            );
        }

        let input_dir = self.prefs.input_dir.clone();
        let output_dir = self.prefs.output_dir.clone();
        let hw = self.hw.clone();
        let preserve_obs_metadata = self.prefs.preserve_obs_metadata;
        let preserve_mtime = self.prefs.preserve_mtime;
        let write_encoder_metadata = self.prefs.write_encoder_metadata;
        let ceiling_mode = self.prefs.ceiling_mode;
        let check_exe = self.prefs.flamenco_check_exe.clone();
        let scripts_dir_owned = self.prefs.flamenco_scripts_dir.clone();
        let nvenc_gen_isol = self.prefs.flamenco_nvenc_gen_isolation;
        let total = work.len();

        self.cancel.store(false, Ordering::Relaxed);
        self.cancel_force.store(false, Ordering::Relaxed);
        let cancel = Arc::clone(&self.cancel);
        let cancel_force = Arc::clone(&self.cancel_force);
        let (tx, rx) = mpsc::channel();
        self.busy = true;
        self.job = Some(JobKind::FarmSubmit);
        self.encode_progress = None;
        self.event_rx = Some(rx);
        self.push_session(format!(
            "Flamenco submit started ({total} job{})…",
            if total == 1 { "" } else { "s" }
        ));

        thread::spawn(move || {
            // ≤3.9: stub cancel helper (warn). 3.10-beta+: direct ffmpeg exec (Worker kill PR).
            let manager_ver = ping_manager(&url).unwrap_or_else(|_| "unknown".into());
            let cancel_exec = cancel_exec_mode_for_manager_version(&manager_ver);
            if cancel_exec == CancelExecMode::LegacyStub {
                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                    "Flamenco: Manager {manager_ver} ≤3.9 — Windows Cancel may leave ffmpeg running until a cancel helper ships; prefer 3.10-beta Workers with the kill PR"
                ))));
            }

            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Started { total }));
            let mut ok = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            let mut script_hint: Option<String> = None;
            // Double-Esc: stop before the next heavy step / POST (soft Esc still finishes the current item).
            let force_abort = || cancel_force.load(Ordering::Relaxed);

            for (i, (name, test_batch, slot)) in work.into_iter().enumerate() {
                if force_abort() {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                        "Flamenco submit: cancelled immediately — abandoned current and remaining"
                            .into(),
                    )));
                    break;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                        "Flamenco submit: cancelled — remaining jobs skipped".into(),
                    )));
                    break;
                }
                let index = i + 1;
                let item_label = match test_batch {
                    Some(b) => format!("test{}:{name}", b.index() + 1),
                    None => name.clone(),
                };
                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Item {
                    index,
                    total,
                    name: item_label.clone(),
                }));

                let input = input_dir.join(&name);
                if !input.is_file() {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                        "Flamenco: input not found: {name}"
                    ))));
                    failed += 1;
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                    continue;
                }
                let info = file_info(&input).ok();
                let has_alpha = info.as_ref().map(|i| video_has_alpha(i)).unwrap_or(false);
                let duration_s = info
                    .as_ref()
                    .and_then(|i| i.get("format"))
                    .and_then(|f| f.get("duration"))
                    .and_then(|v| {
                        v.as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    })
                    .unwrap_or(0.0);
                // Auto N when chunking; unknown duration → chunk_max (helper fallback).
                let chunk_n = if want_chunk {
                    farm_auto_chunks(duration_s, chunk_max)
                } else {
                    1
                };
                let task_type = farm_task_type_for_slot(&slot, has_alpha, nvenc_gen_isol);
                let job_name = match test_batch {
                    Some(b) => format!("GigaMux test{} {name}", b.index() + 1),
                    None => format!("GigaMux {name}"),
                };
                let hw_opaque = farm_path_is_hw_opaque(&input, &slot);
                // Auto N=1 (short inputs): stay on single-file farm path; do not enter chunked builder.
                let use_chunks = want_chunk && chunk_n > 1 && !(only_soft && hw_opaque);
                let is_hybrid = wants_qsv_alpha_hybrid(
                    slot.use_hardware,
                    has_alpha,
                    slot.alpha_video == AlphaVideo::Vp9,
                    slot.alpha_container == OutContainer::Webm,
                );
                let req = FarmEncodeRequest {
                    input: input.clone(),
                    output_dir: output_dir.clone(),
                    gpu: GpuChoice::Any,
                    hw: hw.clone(),
                    preserve_obs_metadata,
                    preserve_mtime,
                    write_encoder_metadata,
                    ceiling_mode,
                    slot: slot.clone(),
                    test_batch,
                    // Alpha hybrid: chunks apply to libvpx alpha (and optional QSV color).
                    chunks: if is_hybrid {
                        if want_chunk {
                            chunk_n
                        } else {
                            1
                        }
                    } else if use_chunks {
                        chunk_n
                    } else {
                        1
                    },
                    chunk_qsv_color: is_hybrid && want_chunk && chunk_qsv_color,
                };
                let twoway = if twoway_local.is_empty() {
                    None
                } else {
                    Some(FlamencoTwoway {
                        local_prefix: twoway_local.as_str(),
                        var_name: twoway_var.as_str(),
                    })
                };
                let exe = exe_owned.as_deref();

                if force_abort() {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                        "Flamenco submit: cancelled immediately — abandoned current and remaining"
                            .into(),
                    )));
                    break;
                }

                if is_hybrid {
                    let job_built = match build_farm_hybrid_job(&req) {
                        Ok(j) => j,
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco hybrid argv: {e}"
                            ))));
                            failed += 1;
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                            continue;
                        }
                    };
                    let out_name = job_built
                        .final_output
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| job_built.final_output.display().to_string());
                    if job_built.final_output.is_file() {
                        if force_abort() {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                                "Flamenco submit: cancelled immediately — abandoned current and remaining"
                                    .into(),
                            )));
                            break;
                        }
                        let check = resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                        match farm_submit_existing_deliver(
                            farm_vmaf,
                            &req.input,
                            &job_built.final_output,
                            &out_name,
                            &item_label,
                            &url,
                            exe,
                            &check,
                            twoway,
                            farm_vmaf.vmaf_part_ceiling(chunk_max),
                            submit_paused,
                            &tx,
                        ) {
                            ExistingDeliverOutcome::Skipped => skipped += 1,
                            ExistingDeliverOutcome::VmafSubmitted => ok += 1,
                            ExistingDeliverOutcome::Failed => failed += 1,
                        }
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                    if let Err(e) = write_farm_hybrid_ffconcats(&job_built) {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco hybrid ffconcat: {e}"
                        ))));
                        failed += 1;
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                    let mut integrity = farm_integrity_for_hybrid(&req, &job_built);
                    integrity.check_exe =
                        resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                    if farm_vmaf.attaches_to_encode() {
                        if read_vmaf_sidecar(&vmaf_sidecar_path(&job_built.final_output)).is_some()
                        {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco VMAF skip (already scored): {out_name}"
                            ))));
                        } else {
                            let vmaf = farm_vmaf_spec(
                                &req.input,
                                &job_built.final_output,
                                farm_vmaf.vmaf_part_ceiling(chunk_max),
                            );
                            let note = farm_vmaf_parts_suffix(&vmaf);
                            if !note.is_empty() {
                                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                                    format!("Flamenco attached VMAF{note}: {out_name}"),
                                )));
                            }
                            integrity.vmaf = Some(vmaf);
                        }
                    }
                    let mut job = match make_gigamux_hybrid_job(
                        job_name.clone(),
                        exe,
                        &job_built,
                        twoway,
                        cancel_exec,
                        Some(integrity),
                    ) {
                        Ok(j) => j,
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco hybrid job: {e}"
                            ))));
                            failed += 1;
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                            continue;
                        }
                    };
                    job.set_submit_paused(submit_paused);
                    job.set_priority(priority);
                    if force_abort() {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                            "Flamenco submit: cancelled immediately — abandoned current and remaining"
                                .into(),
                        )));
                        break;
                    }
                    match submit_job(&url, &job) {
                        Ok(id) => {
                            let color_n = job_built.color_tasks.len();
                            let alpha_n = job_built.alpha_tasks.len();
                            let paused_note = if submit_paused { " (paused)" } else { "" };
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco submitted: job {id}{paused_note} prio {priority}; {item_label} → {out_name} (hybrid qsv×{color_n} + cpu×{alpha_n}, {}k / {})",
                                job_built.bitrate_k, job_built.bitrate_label
                            ))));
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Tracked {
                                job_id: id,
                                name: item_label.clone(),
                                out_name,
                                want_separate_vmaf: farm_vmaf == FarmVmafMode::Separate,
                            }));
                            ok += 1;
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco submit failed ({item_label}): {e}"
                            ))));
                            failed += 1;
                            if let Some(hint) = flamenco_script_hint(&e) {
                                script_hint = Some(hint.to_string());
                                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                                break;
                            }
                        }
                    }
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                    continue;
                }

                if use_chunks {
                    let job_built = match build_farm_chunked_job(&req) {
                        Ok(j) => j,
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco chunk argv: {e}"
                            ))));
                            failed += 1;
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                            continue;
                        }
                    };
                    let out_name = job_built
                        .final_output
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| job_built.final_output.display().to_string());
                    if job_built.final_output.is_file() {
                        if force_abort() {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                                "Flamenco submit: cancelled immediately — abandoned current and remaining"
                                    .into(),
                            )));
                            break;
                        }
                        let check = resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                        match farm_submit_existing_deliver(
                            farm_vmaf,
                            &req.input,
                            &job_built.final_output,
                            &out_name,
                            &item_label,
                            &url,
                            exe,
                            &check,
                            twoway,
                            farm_vmaf.vmaf_part_ceiling(chunk_max),
                            submit_paused,
                            &tx,
                        ) {
                            ExistingDeliverOutcome::Skipped => skipped += 1,
                            ExistingDeliverOutcome::VmafSubmitted => ok += 1,
                            ExistingDeliverOutcome::Failed => failed += 1,
                        }
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                    if let Err(e) = write_farm_ffconcat(&job_built) {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco ffconcat: {e}"
                        ))));
                        failed += 1;
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                    let mut integrity = farm_integrity_for_chunked(&req, &job_built);
                    integrity.check_exe =
                        resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                    if farm_vmaf.attaches_to_encode() {
                        if read_vmaf_sidecar(&vmaf_sidecar_path(&job_built.final_output)).is_some()
                        {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco VMAF skip (already scored): {out_name}"
                            ))));
                        } else {
                            let vmaf = farm_vmaf_spec(
                                &req.input,
                                &job_built.final_output,
                                farm_vmaf.vmaf_part_ceiling(chunk_max),
                            );
                            let note = farm_vmaf_parts_suffix(&vmaf);
                            if !note.is_empty() {
                                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                                    format!("Flamenco attached VMAF{note}: {out_name}"),
                                )));
                            }
                            integrity.vmaf = Some(vmaf);
                        }
                    }
                    let prep = match (
                        job_built.prep_argv.as_ref(),
                        job_built.prep_path.as_ref(),
                        job_built.prep_expect_dur_s,
                    ) {
                        (Some(argv), Some(path), Some(expect_dur)) => Some(FarmChunkPrep {
                            argv: argv.clone(),
                            path: path.to_string_lossy().into_owned(),
                            expect_dur,
                        }),
                        _ => None,
                    };
                    let mut job = match make_gigamux_chunked_job(
                        job_name.clone(),
                        exe,
                        &job_built.encode_argvs,
                        &job_built.mux_argv,
                        &job_built.mux_remux_argv,
                        job_built.out_expect_dur_s,
                        &task_type,
                        twoway,
                        cancel_exec,
                        Some(integrity),
                        prep,
                    ) {
                        Ok(j) => j,
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco job: {e}"
                            ))));
                            failed += 1;
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                            continue;
                        }
                    };
                    job.set_submit_paused(submit_paused);
                    job.set_priority(priority);
                    if force_abort() {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                            "Flamenco submit: cancelled immediately — abandoned current and remaining"
                                .into(),
                        )));
                        break;
                    }
                    match submit_job(&url, &job) {
                        Ok(id) => {
                            let paused_note = if submit_paused { " (paused)" } else { "" };
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco submitted: job {id}{paused_note} prio {priority}; {item_label} → {out_name} (type {task_type}, {} chunks, {}k / {})",
                                chunk_n, job_built.bitrate_k, job_built.bitrate_label
                            ))));
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Tracked {
                                job_id: id,
                                name: item_label.clone(),
                                out_name,
                                want_separate_vmaf: farm_vmaf == FarmVmafMode::Separate,
                            }));
                            ok += 1;
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco submit failed ({item_label}): {e}"
                            ))));
                            failed += 1;
                            if let Some(hint) = flamenco_script_hint(&e) {
                                script_hint = Some(hint.to_string());
                                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                                break;
                            }
                        }
                    }
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                    continue;
                }

                if want_chunk && only_soft && hw_opaque {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                        "Flamenco: {item_label} HW opaque; single encode (only-chunk-software)"
                    ))));
                }
                let cmd = match build_farm_ffmpeg_argv(&req) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco argv: {e}"
                        ))));
                        failed += 1;
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                };
                let out_name = cmd
                    .output
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| cmd.output.display().to_string());
                // Never replace an existing deliver; VMAF-only when Farm VMAF ≠ Off.
                if cmd.output.is_file() {
                    if force_abort() {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                            "Flamenco submit: cancelled immediately — abandoned current and remaining"
                                .into(),
                        )));
                        break;
                    }
                    let check = resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                    match farm_submit_existing_deliver(
                        farm_vmaf,
                        &req.input,
                        &cmd.output,
                        &out_name,
                        &item_label,
                        &url,
                        exe,
                        &check,
                        twoway,
                        farm_vmaf.vmaf_part_ceiling(chunk_max),
                        submit_paused,
                        &tx,
                    ) {
                        ExistingDeliverOutcome::Skipped => skipped += 1,
                        ExistingDeliverOutcome::VmafSubmitted => ok += 1,
                        ExistingDeliverOutcome::Failed => failed += 1,
                    }
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                    continue;
                }
                let mut integrity = farm_integrity_for_single(&req, &cmd);
                integrity.check_exe = resolve_flamenco_check_exe(&check_exe, &scripts_dir_owned);
                if farm_vmaf.attaches_to_encode() {
                    if read_vmaf_sidecar(&vmaf_sidecar_path(&cmd.output)).is_some() {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco VMAF skip (already scored): {out_name}"
                        ))));
                    } else {
                        let vmaf = farm_vmaf_spec(
                            &req.input,
                            &cmd.output,
                            farm_vmaf.vmaf_part_ceiling(chunk_max),
                        );
                        let note = farm_vmaf_parts_suffix(&vmaf);
                        if !note.is_empty() {
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                                "Flamenco attached VMAF{note}: {out_name}"
                            ))));
                        }
                        integrity.vmaf = Some(vmaf);
                    }
                }
                let mut job = match make_gigamux_encode_job(
                    job_name,
                    exe,
                    &cmd.argv,
                    &task_type,
                    None,
                    twoway,
                    cancel_exec,
                    Some(integrity),
                ) {
                    Ok(j) => j,
                    Err(e) => {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco job: {e}"
                        ))));
                        failed += 1;
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                        continue;
                    }
                };
                job.set_submit_paused(submit_paused);
                job.set_priority(priority);
                if force_abort() {
                    let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(
                        "Flamenco submit: cancelled immediately — abandoned current and remaining"
                            .into(),
                    )));
                    break;
                }
                match submit_job(&url, &job) {
                    Ok(id) => {
                        let paused_note = if submit_paused { " (paused)" } else { "" };
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco submitted: job {id}{paused_note} prio {priority}; {item_label} → {out_name} (type {task_type}, {}k / {})",
                            cmd.bitrate_k, cmd.bitrate_label
                        ))));
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Tracked {
                            job_id: id,
                            name: item_label,
                            out_name,
                            want_separate_vmaf: farm_vmaf == FarmVmafMode::Separate,
                        }));
                        ok += 1;
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::Log(format!(
                            "Flamenco submit failed ({item_label}): {e}"
                        ))));
                        failed += 1;
                        if let Some(hint) = flamenco_script_hint(&e) {
                            script_hint = Some(hint.to_string());
                            let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
                            break;
                        }
                    }
                }
                let _ = tx.send(AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone));
            }

            let _ = tx.send(AppEvent::FarmSubmitDone {
                ok,
                skipped,
                failed,
                total,
                script_hint,
            });
        });
    }

    /// Remember a job id from this session for the Farm panel (not persisted).
    fn track_farm_job(
        &mut self,
        job_id: String,
        name: String,
        out_name: String,
        want_separate_vmaf: bool,
        probe_tag_restore: Option<ProbeWorkerPin>,
    ) {
        self.farm_selected_id = Some(job_id.clone());
        self.farm_jobs.push(FarmSessionJob {
            job_id,
            name,
            out_name,
            status: "submitted".into(),
            worker: String::new(),
            task_name: String::new(),
            error: None,
            log_task_order: Vec::new(),
            task_logs: HashMap::new(),
            task_last_tail: HashMap::new(),
            want_separate_vmaf,
            vmaf_followup_done: false,
            probe_tag_restore,
        });
        self.farm_log_tail.clear();
        self.farm_log_task_label.clear();
        self.farm_force_poll = true;
    }

    /// Merge probe JSON from the output share into prefs.
    fn merge_flamenco_farm_probe(&mut self) {
        if !Self::folder_configured(&self.prefs.output_dir) {
            self.alert_error("Flamenco", "set output folder before merging farm probe");
            return;
        }
        let dir = farm_probe_out_dir(&self.prefs.output_dir);
        match merge_farm_probe_dir(&dir) {
            Ok(from_disk) => {
                self.prefs.flamenco_farm_probe.merge_from(&from_disk);
                let _ = prefs::save(&self.prefs);
                let inv = &self.prefs.flamenco_farm_probe;
                self.push_session(format!(
                    "Flamenco farm probe merge: hosts={} gens=[{}] qsv={} vmaf={} ({})",
                    inv.hosts.len(),
                    inv.nvenc_gens.join(", "),
                    inv.has_qsv,
                    inv.has_vmaf,
                    dir.display()
                ));
            }
            Err(e) => self.alert_error("Flamenco", format!("farm probe merge: {e}")),
        }
    }

    /// Open the worker YAML recommendations dialog from a probe report.
    fn open_worker_yaml_prompt(&mut self, rep: FarmProbeTaskTypeReport) {
        for line in &rep.recommendations {
            self.push_session(format!(
                "Flamenco task_types: {}: {}",
                line.worker_name,
                line.task_types.join(",")
            ));
        }
        for host in &rep.unmatched {
            self.push_session(format!(
                "Flamenco task_types: no worker named {host:?}"
            ));
        }
        if rep.recommendations.is_empty() && rep.unmatched.is_empty() {
            self.push_session("Flamenco task_types: no host JSON yet");
        }
        self.pending_worker_yaml = Some(WorkerYamlPrompt {
            recommendations: rep.recommendations,
            unmatched: rep.unmatched,
        });
    }

    /// True while Probe Farm should stay greyed (submit / restores / apply).
    fn farm_probe_ui_busy(&self) -> bool {
        self.farm_probe_submit_inflight
            || self.farm_probe_apply_inflight
            || self.farm_probe_await_apply
            || self.farm_probe_restores_inflight > 0
    }

    /// When the submit wave is done and every pin restore has acked, spawn merge+recommend off-UI.
    fn try_spawn_farm_probe_apply(&mut self) {
        if !self.farm_probe_await_apply
            || self.farm_probe_submit_inflight
            || self.farm_probe_apply_inflight
            || self.farm_probe_restores_inflight > 0
            || self
                .farm_jobs
                .iter()
                .any(|j| j.probe_tag_restore.is_some())
        {
            return;
        }
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        let out_dir = self.prefs.output_dir.clone();
        if url.is_empty() || !Self::folder_configured(&out_dir) {
            self.farm_probe_await_apply = false;
            self.alert_error("Flamenco", "set Manager URL and output folder before applying farm probe");
            return;
        }
        self.farm_probe_await_apply = false;
        self.farm_probe_apply_inflight = true;
        let tx = self.probe_tx.clone();
        let probe_dir = farm_probe_out_dir(&out_dir);
        // Seed with prefs so a share-merge miss still recommends from prior host reports.
        let mut inventory = self.prefs.flamenco_farm_probe.clone();
        thread::spawn(move || {
            let from_disk = merge_farm_probe_dir(&probe_dir);
            if let Ok(ref inv) = from_disk {
                inventory.merge_from(inv);
            }
            let report = recommend_task_types_from_reports(&url, &inventory.reports);
            let cleanup = cleanup_farm_probe_out_dir(&out_dir);
            let _ = tx.send(ProbeFarmEvent::ApplyReady {
                from_disk,
                report,
                cleanup,
            });
        });
    }

    /// Spawn one restore thread per terminal probe pin (no ureq on the UI thread).
    fn spawn_probe_tag_restores(&mut self, pins: Vec<ProbeWorkerPin>) {
        let mgr = self.prefs.flamenco_manager_url.trim().to_string();
        for pin in pins {
            self.farm_probe_restores_inflight += 1;
            let tx = self.probe_tx.clone();
            let mgr = mgr.clone();
            thread::spawn(move || {
                let host = if pin.worker_name.is_empty() {
                    pin.worker_id.clone()
                } else {
                    pin.worker_name.clone()
                };
                let tag_name = pin.tag_name.clone();
                let result = restore_worker_tags_after_probe(&mgr, &pin);
                let _ = tx.send(ProbeFarmEvent::RestoreDone {
                    host,
                    tag_name,
                    result,
                });
            });
        }
    }

    /// Re-open YAML recommendations from prefs host reports (no new probe jobs).
    fn show_worker_yaml_from_probe(&mut self) {
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            self.alert_error("Flamenco", "set Flamenco Manager URL first");
            return;
        }
        if !Self::folder_configured(&self.prefs.output_dir) {
            self.alert_error("Flamenco", "set output folder first");
            return;
        }
        // Refresh from share JSON when present (mid-probe); else use prefs after cleanup.
        self.merge_flamenco_farm_probe();
        let reports = self.prefs.flamenco_farm_probe.reports.clone();
        if reports.is_empty() {
            self.alert_error(
                "Flamenco",
                "No farm probe host reports yet. Run Probe Farm first",
            );
            return;
        }
        match recommend_task_types_from_reports(&url, &reports) {
            Ok(rep) => self.open_worker_yaml_prompt(rep),
            Err(e) => self.alert_error("Flamenco", format!("worker YAML recommend: {e}")),
        }
    }

    /// Validate prefs on UI, then pin/submit every probeable worker on a background thread.
    fn probe_flamenco_farm(&mut self) {
        if self.farm_probe_ui_busy() {
            return;
        }
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            self.alert_error("Flamenco", "set Flamenco Manager URL first");
            return;
        }
        if !Self::folder_configured(&self.prefs.output_dir) {
            self.alert_error("Flamenco", "set output folder (probe JSON is written there)");
            return;
        }
        let output_dir = self.prefs.output_dir.clone();
        let check_exe = resolve_flamenco_check_exe(
            &self.prefs.flamenco_check_exe,
            &self.prefs.flamenco_scripts_dir,
        );
        let mut twoway_local = self.prefs.flamenco_twoway_local.trim().to_string();
        if twoway_local.is_empty() {
            if let Some(inferred) = infer_twoway_local_prefix(&self.prefs.input_dir) {
                twoway_local = inferred;
            }
        }
        let twoway_var = {
            let t = self.prefs.flamenco_twoway_var.trim();
            if t.is_empty() {
                "shared_storage_path".to_string()
            } else {
                t.to_string()
            }
        };

        self.farm_probe_submit_inflight = true;
        self.open_farm_panel();
        let tx = self.probe_tx.clone();
        thread::spawn(move || {
            let out_dir = farm_probe_out_dir(&output_dir);
            // Share merge must not delay the first pin/submit (SMB can be slow).
            let merge_tx = tx.clone();
            let merge_dir = out_dir.clone();
            let merge_handle = thread::spawn(move || {
                match merge_farm_probe_dir(&merge_dir) {
                    Ok(from_disk) => {
                        let _ = merge_tx.send(ProbeFarmEvent::PrefsMerge(from_disk.clone()));
                        let _ = merge_tx.send(ProbeFarmEvent::Log(format!(
                            "Flamenco farm probe merge: hosts={} gens=[{}] qsv={} vmaf={} ({})",
                            from_disk.hosts.len(),
                            from_disk.nvenc_gens.join(", "),
                            from_disk.has_qsv,
                            from_disk.has_vmaf,
                            merge_dir.display()
                        )));
                    }
                    Err(e) => {
                        let _ = merge_tx.send(ProbeFarmEvent::Log(format!(
                            "Flamenco farm probe merge: {e}"
                        )));
                    }
                }
            });

            if let Err(e) = std::fs::create_dir_all(&out_dir) {
                let _ = tx.send(ProbeFarmEvent::Error(format!("probe dir: {e}")));
                let _ = merge_handle.join();
                return;
            }

            // Drop leftover gm-… pins before new pins (parallel DELETEs after one list).
            match fetch_worker_tags(&url) {
                Ok(tags) => {
                    let leftovers: Vec<(String, String)> = tags
                        .into_iter()
                        .filter(|(_, name)| name.to_ascii_lowercase().starts_with("gm-"))
                        .collect();
                    let mut del_handles = Vec::with_capacity(leftovers.len());
                    for (id, name) in leftovers {
                        let url = url.clone();
                        del_handles.push(thread::spawn(move || match delete_worker_tag(&url, &id)
                        {
                            Ok(()) => Ok(name),
                            Err(e) => Err(format!("{name}: {e}")),
                        }));
                    }
                    let mut gone = 0usize;
                    for h in del_handles {
                        match h.join() {
                            Ok(Ok(_)) => gone += 1,
                            Ok(Err(e)) => {
                                let _ = tx.send(ProbeFarmEvent::Log(format!(
                                    "Flamenco farm-probe: cleanup pin tags: {e}"
                                )));
                            }
                            Err(_) => {
                                let _ = tx.send(ProbeFarmEvent::Log(
                                    "Flamenco farm-probe: cleanup pin tags: delete thread panicked"
                                        .into(),
                                ));
                            }
                        }
                    }
                    if gone > 0 {
                        let _ = tx.send(ProbeFarmEvent::Log(format!(
                            "Flamenco farm-probe: removed {gone} leftover pin tag(s)"
                        )));
                    }
                }
                Err(e) => {
                    let _ = tx.send(ProbeFarmEvent::Log(format!(
                        "Flamenco farm-probe: cleanup pin tags: {e}"
                    )));
                }
            }

            let workers = match fetch_workers(&url) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(ProbeFarmEvent::Error(format!("list workers: {e}")));
                    let _ = merge_handle.join();
                    return;
                }
            };
            let targets: Vec<_> = workers
                .into_iter()
                .filter(|w| worker_status_probeable(&w.status))
                .collect();
            if targets.is_empty() {
                let _ = tx.send(ProbeFarmEvent::Error(
                    "no probeable workers (all offline/error?)".into(),
                ));
                let _ = merge_handle.join();
                return;
            }

            // One pin+submit thread per worker — jobs hit the Manager in parallel.
            let total = targets.len();
            let mut pin_handles = Vec::with_capacity(total);
            for w in targets {
                let url = url.clone();
                let check_exe = check_exe.clone();
                let out_dir = out_dir.clone();
                let tx = tx.clone();
                let twoway_local = twoway_local.clone();
                let twoway_var = twoway_var.clone();
                pin_handles.push(thread::spawn(move || {
                    // (submitted_ok, optional deploy script hint)
                    let pin = match pin_worker_for_probe(&url, &w) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = tx.send(ProbeFarmEvent::Log(format!(
                                "Flamenco farm-probe pin {}: {e}",
                                if w.name.is_empty() {
                                    w.id.as_str()
                                } else {
                                    w.name.as_str()
                                }
                            )));
                            return (false, None);
                        }
                    };
                    let label = if pin.worker_name.is_empty() {
                        pin.tag_name.clone()
                    } else {
                        pin.worker_name.clone()
                    };
                    let twoway = if twoway_local.is_empty() {
                        None
                    } else {
                        Some(FlamencoTwoway {
                            local_prefix: twoway_local.as_str(),
                            var_name: twoway_var.as_str(),
                        })
                    };
                    let job = match make_gigamux_probe_job(
                        format!("GigaMux farm-probe {label}"),
                        &check_exe,
                        &out_dir,
                        Some(pin.tag_name.as_str()),
                        twoway,
                    ) {
                        Ok(j) => j,
                        Err(e) => {
                            let _ = restore_worker_tags_after_probe(&url, &pin);
                            let _ = tx.send(ProbeFarmEvent::Log(format!(
                                "Flamenco probe job build ({label}): {e}"
                            )));
                            return (false, None);
                        }
                    };
                    let pin_tag = pin.tag_name.clone();
                    match submit_job(&url, &job) {
                        Ok(id) => {
                            let _ = tx.send(ProbeFarmEvent::JobSubmitted {
                                job_id: id.clone(),
                                name: format!("farm-probe-{label}"),
                                out_name: format!("probe→{}", out_dir.display()),
                                pin,
                            });
                            let _ = tx.send(ProbeFarmEvent::Log(format!(
                                "Flamenco farm-probe submitted: job {id} → {label} (tag {pin_tag})"
                            )));
                            (true, None)
                        }
                        Err(e) => {
                            let _ = restore_worker_tags_after_probe(&url, &pin);
                            let _ = tx.send(ProbeFarmEvent::Log(format!(
                                "Flamenco farm-probe submit failed ({label}): {e}"
                            )));
                            let hint = flamenco_script_hint(&e).map(|s| s.to_string());
                            (false, hint)
                        }
                    }
                }));
            }

            let mut ok = 0usize;
            let mut failed = 0usize;
            let mut script_hint: Option<String> = None;
            for h in pin_handles {
                match h.join() {
                    Ok((true, hint)) => {
                        ok += 1;
                        if script_hint.is_none() {
                            script_hint = hint;
                        }
                    }
                    Ok((false, hint)) => {
                        failed += 1;
                        if script_hint.is_none() {
                            script_hint = hint;
                        }
                    }
                    Err(_) => {
                        failed += 1;
                        let _ = tx.send(ProbeFarmEvent::Log(
                            "Flamenco farm-probe: pin/submit thread panicked".into(),
                        ));
                    }
                }
            }
            let _ = merge_handle.join();
            let _ = tx.send(ProbeFarmEvent::SubmitDone {
                ok,
                failed,
                total,
                script_hint,
            });
        });
    }

    /// Import `*.vmaf.json` for currently listed outputs only (no share `read_dir` on UI thread).
    fn import_vmaf_sidecars_from_output(&mut self) {
        let out_files = self.output_files.clone();
        let mut imported = 0usize;
        for path in &out_files {
            let Some(out_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let already = self
                .preview_cache
                .get(&Self::preview_key(FileSide::Output, out_name))
                .and_then(|e| e.vmaf_score)
                .is_some();
            if already {
                continue;
            }
            let Some(sc) = read_vmaf_sidecar(&vmaf_sidecar_path(path)) else {
                continue;
            };
            self.persist_vmaf_score(&sc.input, out_name, sc.score);
            imported += 1;
        }
        if imported > 0 {
            self.push_session(format!("imported {imported} farm VMAF sidecar(s)"));
        }
    }

    /// Separate-mode follow-up after an encode job completes.
    fn submit_farm_vmaf_followup(&mut self, in_name: &str, out_name: &str) {
        let in_path = self.prefs.input_dir.join(in_name);
        let out_path = self.prefs.output_dir.join(out_name);
        let sidecar = vmaf_sidecar_path(&out_path);
        if read_vmaf_sidecar(&sidecar).is_some()
            || self
                .live_vmaf_score(FileSide::Output, out_name)
                .is_some()
        {
            self.push_session(format!("Farm VMAF skip (already scored): {out_name}"));
            self.import_vmaf_sidecars_from_output();
            return;
        }
        if !out_path.is_file() {
            self.push_session(format!("Farm VMAF skip (missing output): {out_name}"));
            return;
        }
        let parts = self.prefs.flamenco_chunks.clamp(2, FARM_CHUNK_MAX);
        let spec = farm_vmaf_spec(&in_path, &out_path, parts);
        self.submit_farm_vmaf_job(format!("GigaMux VMAF {out_name}"), &[spec], out_name);
    }

    /// Right-click VMAF: submit VMAF-only farm job(s) for unscored completed finals.
    fn submit_farm_vmaf_batch(&mut self) {
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            self.alert_error("Farm VMAF", "set Flamenco Manager URL first");
            return;
        }
        if self.busy {
            return;
        }
        self.import_vmaf_sidecars_from_output();
        let unscored = self.unscored_output_names();
        let vmaf_parts = self.prefs.flamenco_chunks.clamp(2, FARM_CHUNK_MAX);
        let mut pairs: Vec<FarmVmafSpec> = Vec::new();
        for out_name in &unscored {
            if is_chunk_filename(out_name) {
                continue; // farm VMAF is finals-only
            }
            let out_path = self.prefs.output_dir.join(out_name);
            if !out_path.is_file() {
                continue;
            }
            if read_vmaf_sidecar(&vmaf_sidecar_path(&out_path)).is_some() {
                continue;
            }
            let Some(in_name) = self.counterpart_name(FileSide::Output, out_name) else {
                continue;
            };
            let in_path = self.prefs.input_dir.join(&in_name);
            if !in_path.is_file() {
                continue;
            }
            pairs.push(farm_vmaf_spec(&in_path, &out_path, vmaf_parts));
        }
        if pairs.is_empty() {
            self.push_session("Farm VMAF batch: nothing unscored to submit");
            return;
        }
        let n = pairs.len();
        let label = if n == 1 {
            pairs[0]
                .output
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("out")
                .to_string()
        } else {
            format!("{n} outputs")
        };
        self.submit_farm_vmaf_job(format!("GigaMux VMAF batch ({n})"), &pairs, &label);
    }

    /// Submit a VMAF-only Flamenco job (worker tag `vmaf`).
    fn submit_farm_vmaf_job(&mut self, job_name: String, pairs: &[FarmVmafSpec], track_label: &str) {
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            self.push_session("Farm VMAF: Manager URL empty");
            return;
        }
        let exe = {
            let t = self.prefs.flamenco_ffmpeg_exe.trim();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        };
        let check_exe = resolve_flamenco_check_exe(
            &self.prefs.flamenco_check_exe,
            &self.prefs.flamenco_scripts_dir,
        );
        let twoway = {
            let local = self.prefs.flamenco_twoway_local.trim();
            let var = self.prefs.flamenco_twoway_var.trim();
            if local.is_empty() {
                None
            } else {
                Some(FlamencoTwoway {
                    local_prefix: local,
                    var_name: if var.is_empty() {
                        "shared_storage_path"
                    } else {
                        var
                    },
                })
            }
        };
        let mut job = match make_gigamux_vmaf_job(job_name, exe, pairs, twoway, &check_exe) {
            Ok(j) => j,
            Err(e) => {
                self.push_session(format!("Farm VMAF job: {e}"));
                return;
            }
        };
        // Separate / batch / follow-up VMAF stay below default encode priority (0..=100).
        job.set_priority(FARM_VMAF_JOB_PRIORITY);
        match submit_job(&url, &job) {
            Ok(id) => {
                let parts_note = if pairs.len() == 1 {
                    farm_vmaf_parts_suffix(&pairs[0])
                } else {
                    let sliced = pairs.iter().filter(|p| !p.parts.is_empty()).count();
                    if sliced == 0 {
                        String::new()
                    } else {
                        format!("; {sliced}/{n} with temporal parts", n = pairs.len())
                    }
                };
                self.push_session(format!(
                    "Farm VMAF submitted: job {id} prio {FARM_VMAF_JOB_PRIORITY}; {track_label}{parts_note}"
                ));
                self.track_farm_job(
                    id,
                    track_label.to_string(),
                    track_label.to_string(),
                    false,
                    None,
                );
                self.open_farm_panel();
            }
            Err(e) => {
                self.push_session(format!("Farm VMAF submit failed: {e}"));
                if let Some(hint) = flamenco_script_hint(&e) {
                    self.alert_error_with("Flamenco", hint, AlertAfterOk::OpenSettingsFiles);
                }
            }
        }
    }

    /// Drop completed/canceled/failed rows from the session list.
    fn clear_finished_farm_jobs(&mut self) {
        let sel = self.farm_selected_id.clone();
        self.farm_jobs
            .retain(|j| !flamenco_job_terminal(&j.status));
        if let Some(id) = sel {
            if !self.farm_jobs.iter().any(|j| j.job_id == id) {
                self.farm_selected_id = self.farm_jobs.first().map(|j| j.job_id.clone());
                self.sync_farm_log_from_selection();
            }
        }
        self.farm_force_poll = true;
    }

    /// Show the selected job's merged task logs in the farm pane.
    fn sync_farm_log_from_selection(&mut self) {
        let Some(id) = self.farm_selected_id.clone() else {
            self.farm_log_tail.clear();
            self.farm_log_task_label.clear();
            return;
        };
        if let Some(job) = self.farm_jobs.iter().find(|j| j.job_id == id) {
            self.farm_log_tail = rebuild_farm_merged_log(job);
            let n = job.log_task_order.len();
            self.farm_log_task_label = if n == 0 {
                String::new()
            } else if n == 1 {
                job.log_task_order[0].1.clone()
            } else {
                format!("{n} tasks merged")
            };
        } else {
            self.farm_log_tail.clear();
            self.farm_log_task_label.clear();
        }
    }

    /// Apply a background poll result onto session rows / log pane.
    fn apply_farm_poll(&mut self, result: FarmPollResult) {
        let mut completed_followups: Vec<(String, String)> = Vec::new();
        let mut probe_restores: Vec<ProbeWorkerPin> = Vec::new();
        for row in result.rows {
            if let Some(job) = self.farm_jobs.iter_mut().find(|j| j.job_id == row.job_id) {
                let was_terminal = flamenco_job_terminal(&job.status);
                job.status = row.status.clone();
                job.worker = row.worker;
                job.task_name = row.task_name;
                job.error = row.error;
                // Farm-probe pins: restore prior tags once the job leaves the queue (any terminal).
                if !was_terminal && flamenco_job_terminal(&row.status) {
                    if let Some(pin) = job.probe_tag_restore.take() {
                        probe_restores.push(pin);
                    }
                }
                // Separate farm VMAF: chain a `vmaf`-tagged job when encode completes.
                if !was_terminal
                    && row.status.eq_ignore_ascii_case("completed")
                    && job.want_separate_vmaf
                    && !job.vmaf_followup_done
                {
                    job.vmaf_followup_done = true;
                    completed_followups.push((job.name.clone(), job.out_name.clone()));
                }
            }
        }
        // Tag restore is Manager HTTP: spawn, ApplyReady waits for RestoreDone acks.
        if !probe_restores.is_empty() {
            self.spawn_probe_tag_restores(probe_restores);
        }
        self.try_spawn_farm_probe_apply();
        for (in_name, out_name) in completed_followups {
            self.submit_farm_vmaf_followup(&in_name, &out_name);
        }
        // Import any new sidecars written by attached/separate farm VMAF.
        self.import_vmaf_sidecars_from_output();
        // Merge every task logtail into the selected job (append; never replace earlier tasks).
        if result.selected_id.as_ref() == self.farm_selected_id.as_ref() {
            if let (Some(sel), Some(chunks)) = (result.selected_id.as_ref(), result.log_chunks) {
                if let Some(job) = self.farm_jobs.iter_mut().find(|j| j.job_id == *sel) {
                    for chunk in chunks {
                        merge_farm_task_logtail(job, &chunk.task_id, &chunk.task_name, &chunk.tail);
                    }
                }
            }
            if let Some(label) = result.log_task_label {
                // Prefer merged label when we have multiple sections.
                let multi = self
                    .farm_selected_id
                    .as_ref()
                    .and_then(|id| self.farm_jobs.iter().find(|j| j.job_id == *id))
                    .map(|j| j.log_task_order.len() > 1)
                    .unwrap_or(false);
                if !multi {
                    self.farm_log_task_label = label;
                }
            }
            self.sync_farm_log_from_selection();
        }
    }

    /// Drain farm poll channel; kick a new poll when the panel is open.
    fn poll_farm_panel(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.farm_poll_rx.take() {
            match rx.try_recv() {
                Ok(result) => {
                    self.apply_farm_poll(result);
                    self.farm_poll_inflight = false;
                    self.farm_last_poll_at = Some(Instant::now());
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.farm_poll_rx = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.farm_poll_inflight = false;
                }
            }
        }

        // Keep polling while the panel is open, or while farm-probe pins still need tag restore.
        let need_probe_restore = self
            .farm_jobs
            .iter()
            .any(|j| j.probe_tag_restore.is_some());
        if !self.farm_panel_open && !need_probe_restore {
            return;
        }
        if self.farm_jobs.is_empty() {
            return;
        }
        if self.farm_poll_inflight {
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        let due = self.farm_force_poll
            || self
                .farm_last_poll_at
                .map(|t| t.elapsed() >= Duration::from_secs(4))
                .unwrap_or(true);
        if !due {
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        self.farm_force_poll = false;
        self.spawn_farm_poll();
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    /// HTTP off the UI thread: refresh non-terminal jobs + logtail for the selection.
    fn spawn_farm_poll(&mut self) {
        let url = self.prefs.flamenco_manager_url.trim().to_string();
        if url.is_empty() {
            return;
        }
        let selected = self.farm_selected_id.clone();
        // Snapshot ids that still need status; always include selection for logtail.
        let mut ids: Vec<String> = self
            .farm_jobs
            .iter()
            .filter(|j| j.status.is_empty() || !flamenco_job_terminal(&j.status))
            .map(|j| j.job_id.clone())
            .collect();
        if let Some(sel) = &selected {
            if !ids.iter().any(|id| id == sel) {
                ids.push(sel.clone());
            }
        }
        if ids.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.farm_poll_rx = Some(rx);
        self.farm_poll_inflight = true;
        thread::spawn(move || {
            let mut rows = Vec::new();
            let mut log_chunks: Option<Vec<FarmPollLogChunk>> = None;
            let mut log_task_label = None;
            for job_id in &ids {
                let (status, worker, task_name, err, tasks_opt) =
                    match fetch_job_status(&url, job_id) {
                        Ok(st) => match fetch_job_tasks(&url, job_id) {
                            Ok(tasks) => {
                                let picked = pick_log_task(&tasks);
                                let worker = picked
                                    .map(|t| t.worker.clone())
                                    .unwrap_or_default();
                                let task_name = picked
                                    .map(|t| t.name.clone())
                                    .unwrap_or_default();
                                (st.status, worker, task_name, None, Some(tasks))
                            }
                            Err(e) => (st.status, String::new(), String::new(), Some(e), None),
                        },
                        Err(e) => ("?".into(), String::new(), String::new(), Some(e), None),
                    };
                rows.push(FarmPollRow {
                    job_id: job_id.clone(),
                    status,
                    worker,
                    task_name: task_name.clone(),
                    error: err,
                });
                // Selected job: full task logs (not 2KiB logtail) for every started task.
                if selected.as_ref() == Some(job_id) {
                    if let Some(tasks) = tasks_opt {
                        let mut chunks = Vec::new();
                        for t in &tasks {
                            if t.id.is_empty() || t.status == "queued" {
                                continue;
                            }
                            match fetch_task_log(&url, &t.id) {
                                Ok(body) if !body.is_empty() => {
                                    chunks.push(FarmPollLogChunk {
                                        task_id: t.id.clone(),
                                        task_name: t.name.clone(),
                                        tail: body,
                                    });
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    chunks.push(FarmPollLogChunk {
                                        task_id: t.id.clone(),
                                        task_name: t.name.clone(),
                                        tail: format!("(log fetch error: {e})"),
                                    });
                                }
                            }
                        }
                        log_task_label = pick_log_task(&tasks).map(|t| {
                            format!("{} ({})", t.name, t.id.get(..8).unwrap_or(&t.id))
                        });
                        log_chunks = Some(chunks);
                    } else {
                        log_chunks = Some(Vec::new());
                        log_task_label = Some(String::new());
                    }
                }
            }
            let _ = tx.send(FarmPollResult {
                rows,
                log_chunks,
                log_task_label,
                selected_id: selected,
            });
        });
    }

    /// Encode all inputs, or only `only_names` when set (context-menu selection).
    fn start_encode(&mut self, only_names: Option<Vec<String>>) {
        if self.busy
            || self.event_rx.is_some()
            || self.delete_queue.is_some()
            || self.history_nav.is_some()
        {
            return;
        }
        if !self.folders_configured() {
            self.alert_error(
                "Encode",
                "set both input and output folders before Encode",
            );
            return;
        }
        self.commit_all_slot_edits();
        // Missing AV1 NVENC / QSV: checkbox is greyed; encode falls back to CPU without clearing prefs.
        self.start_encode_now(only_names);
    }

    /// Spawn the encode worker (caller already cleared folder guards).
    fn start_encode_now(&mut self, only_names: Option<Vec<String>>) {
        // Hardware can change mid-session — re-probe; do not reuse a stale catalog.
        self.refresh_hw_probe("encode");
        let _ = prefs::save(&self.prefs);
        self.cancel.store(false, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        // Prefer prefs HW flags, but only when each slot’s opaque target has a HW path here.
        let mut slot1 = self.prefs.slot1.clone();
        slot1.use_hardware = self.effective_use_hardware_for(&slot1);
        let mut slot2 = self.prefs.slot2.clone();
        slot2.use_hardware = self.effective_use_hardware_for(&slot2);
        let mut slot3 = self.prefs.slot3.clone();
        slot3.use_hardware = self.effective_use_hardware_for(&slot3);
        let mut slot4 = self.prefs.slot4.clone();
        slot4.use_hardware = self.effective_use_hardware_for(&slot4);
        let opts = EncodeOptions {
            input_dir: self.prefs.input_dir.clone(),
            output_dir: self.prefs.output_dir.clone(),
            gpu: GpuChoice::Any,
            hw: self.hw.clone(),
            preserve_obs_metadata: self.prefs.preserve_obs_metadata,
            preserve_mtime: self.prefs.preserve_mtime,
            write_encoder_metadata: self.prefs.write_encoder_metadata,
            ceiling_mode: self.prefs.ceiling_mode,
            test_mode: self.prefs.test_mode,
            test_slot_count: self.prefs.test_slot_count,
            slot1,
            slot2,
            slot3,
            slot4,
            only_names: only_names.clone(),
        };
        let cancel = Arc::clone(&self.cancel);
        self.busy = true;
        self.job = Some(JobKind::Encode);
        self.encode_progress = None;
        self.event_rx = Some(rx);
        match only_names.as_deref() {
            Some([n]) => self.push_session(format!("Encode started (selection: {n})…")),
            Some(names) => {
                self.push_session(format!("Encode started (selection: {} files)…", names.len()))
            }
            None => self.push_session("Encode started (all)…"),
        }
        thread::spawn(move || {
            run_batch(opts, cancel, |ev| {
                let _ = tx.send(AppEvent::Encode(ev));
            });
        });
    }

    /// Request cancel of the running encode/VMAF/farm-submit (kills in-flight ffmpeg when applicable).
    fn cancel_encode(&mut self) {
        if !self.busy {
            return;
        }
        match self.job {
            Some(JobKind::Encode | JobKind::Vmaf) => {
                // Resume a Shutter-paused tree first, then tree-kill immediately (don't wait for the worker's 50ms poll — Esc spam was orphaning Chocolatey-shim grandchildren).
                self.resume_ffmpeg_if_suspended();
                if let Some(pid) = active_ffmpeg_pid() {
                    kill_process_tree(pid);
                }
                self.cancel.store(true, Ordering::Relaxed);
                self.push_session("cancel requested…");
            }
            Some(JobKind::FarmSubmit) => {
                if self.cancel.load(Ordering::Relaxed) {
                    // Second Esc: free the UI now; worker abandons the in-flight item (no finish-current).
                    self.cancel_force.store(true, Ordering::Relaxed);
                    self.cancel.store(true, Ordering::Relaxed);
                    self.busy = false;
                    self.job = None;
                    self.encode_progress = None;
                    // Keep event_rx so FarmSubmitDone / late logs still drain.
                    self.push_session("Flamenco submit: cancelled immediately");
                } else {
                    // First Esc: finish the current build/POST, then skip remaining names.
                    self.cancel.store(true, Ordering::Relaxed);
                    self.push_session(
                        "Flamenco submit: cancel requested (finishing current job; Esc again aborts now)…",
                    );
                }
            }
            Some(JobKind::Check) | None => {}
        }
    }

    /// Move selection by `delta` within the active side's list (clamped).
    fn navigate_list(&mut self, delta: isize) {
        let Some((side, cur)) = self.active.clone() else {
            return;
        };
        let names = self.names_for_nav(side);
        if names.is_empty() {
            return;
        }
        let Some(idx) = names.iter().position(|n| n == &cur) else {
            return;
        };
        let next = (idx as isize + delta).clamp(0, names.len() as isize - 1) as usize;
        if next != idx {
            self.select_file(side, names[next].clone());
            self.scroll_sel_into_view = true;
        }
    }

    /// Shift+↑/↓/PgUp/PgDn: inclusive range from selection anchor to the landed row.
    fn navigate_list_extend(&mut self, delta: isize) {
        let Some((side, cur)) = self.active.clone() else {
            return;
        };
        let names = self.names_for_nav(side);
        if names.is_empty() {
            return;
        }
        let Some(idx) = names.iter().position(|n| n == &cur) else {
            return;
        };
        let next = (idx as isize + delta).clamp(0, names.len() as isize - 1) as usize;
        self.select_range(side, names[next].clone());
        self.scroll_sel_into_view = true;
    }

    /// No selection: Home/PgUp/PgDn select the first file and End selects the last, preferring the pane under the pointer.
    fn activate_edge_list_item(&mut self, ctx: &egui::Context, to_end: bool) {
        if self.active.is_some() {
            return;
        }
        let hovered = Self::dnd_pointer(ctx)
            .or_else(|| ctx.pointer_latest_pos())
            .and_then(|p| self.pane_at(p));
        let side = match hovered {
            Some(side) if !self.names_for(side).is_empty() => side,
            Some(FileSide::Input) if !self.names_for(FileSide::Output).is_empty() => FileSide::Output,
            Some(FileSide::Output) if !self.names_for(FileSide::Input).is_empty() => FileSide::Input,
            Some(_) => return,
            None if !self.names_for(FileSide::Input).is_empty() => FileSide::Input,
            None if !self.names_for(FileSide::Output).is_empty() => FileSide::Output,
            None => return,
        };
        let names = self.names_for(side);
        let Some(name) = (if to_end { names.last() } else { names.first() }).cloned() else {
            return;
        };
        self.select_file(side, name);
        self.scroll_sel_into_view = true;
    }

    /// Jump selection to the first (`to_start`) or last file on the active side.
    fn navigate_list_edge(&mut self, to_start: bool) {
        let Some((side, _)) = self.active else {
            return;
        };
        let names = self.names_for_nav(side);
        let Some(name) = (if to_start {
            names.first()
        } else {
            names.last()
        })
        .cloned() else {
            return;
        };
        if self.active.as_ref().is_some_and(|(_, n)| *n == name) {
            self.scroll_sel_into_view = true;
            return;
        }
        self.select_file(side, name);
        self.scroll_sel_into_view = true;
    }

    /// Shift+Home/End: inclusive range from selection anchor to list edge; primary lands on the edge.
    fn navigate_list_edge_extend(&mut self, to_start: bool) {
        let Some((side, _)) = self.active.clone() else {
            return;
        };
        let names = self.names_for_nav(side);
        let Some(name) = (if to_start {
            names.first()
        } else {
            names.last()
        })
        .cloned() else {
            return;
        };
        self.select_range(side, name);
        self.scroll_sel_into_view = true;
    }

    /// Stable id for Output-column test slot collapsing headers (keyboard can force-open).
    fn out_test_slot_id(batch: TestBatch) -> egui::Id {
        egui::Id::unique(("gigamux_out_test_slot", batch.index() as u8))
    }

    fn set_out_test_slot_open(ctx: &egui::Context, batch: TestBatch, open: bool) {
        let mut st = egui::collapsing_header::CollapsingState::load_with_default_open(
            ctx,
            Self::out_test_slot_id(batch),
            open,
        );
        st.set_open(open);
        st.store(ctx);
    }

    /// Expand the Output test-slot panel that owns `name` and request its header into view.
    fn focus_out_test_slot_for(&mut self, ctx: &egui::Context, name: &str) {
        if !self.prefs.test_mode {
            return;
        }
        let (Some(batch), _) = strip_test_prefix(name) else {
            return;
        };
        if self.prefs.active_batches().contains(&batch) {
            Self::set_out_test_slot_open(ctx, batch, true);
            self.focus_out_test_slot = Some(batch);
            ctx.request_repaint();
        }
    }

    /// ← input / → output: jump selection to same-stem twins on that side.
    /// Multi-select maps each name; unpaired twins are dropped silently. `prefer` picks the Output test batch.
    fn jump_to_side_prefer(&mut self, ctx: &egui::Context, target: FileSide, prefer: TestBatch) {
        let Some((side, primary)) = self.active.clone() else {
            return;
        };
        if side == target {
            return;
        }
        let selected = self.selected_names_ordered();
        // Preserve list order; HashSet later collapses Output→Input collisions (same stem).
        let landed: Vec<String> = selected
            .iter()
            .filter_map(|n| self.counterpart_name_prefer(side, n, prefer))
            .collect();
        if landed.is_empty() {
            return;
        }
        let primary_twin = self.counterpart_name_prefer(side, &primary, prefer);
        let focus = primary_twin
            .clone()
            .or_else(|| landed.first().cloned());
        if target == FileSide::Output {
            if let Some(ref name) = focus {
                self.focus_out_test_slot_for(ctx, name);
            }
        }
        let set: HashSet<String> = landed.into_iter().collect();
        let anchor = primary_twin.clone().or(focus);
        self.select_set(target, set, anchor);
        // Keep focus on the twin of the previous primary when it survived.
        if let Some(p) = primary_twin {
            if self.selected.contains(&p) {
                self.set_primary(target, p);
            }
        }
        self.scroll_sel_into_view = true;
    }

    /// Shift+↑/↓ on Output in test mode: cycle among active test encodes for this stem.
    fn jump_sibling_test(&mut self, ctx: &egui::Context, forward: bool) {
        let Some((side, name)) = self.active.clone() else {
            return;
        };
        if side != FileSide::Output || !self.prefs.test_mode {
            return;
        }
        if let Some(sib) = self.sibling_test_name(&name, forward) {
            self.focus_out_test_slot_for(ctx, &sib);
            self.select_file(FileSide::Output, sib);
            self.scroll_sel_into_view = true;
        }
    }

    /// Stem + extension (extension includes the leading `.`, or empty).
    fn split_file_name(name: &str) -> (String, String) {
        let p = Path::new(name);
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(name)
            .to_string();
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        (stem, ext)
    }

    /// True when `name` is illegal as a basename.
    fn rename_name_invalid(name: &str) -> bool {
        name.is_empty()
            || name.contains(['/', '\\', '\0'])
            || name == "."
            || name == ".."
    }

    /// F2: start inline rename on the active row (bulk applies to the whole selection on commit).
    fn begin_rename_active(&mut self) {
        let Some((side, name)) = self.active.clone() else {
            return;
        };
        if self.busy
            || self.delete_queue.is_some()
            || self.history_nav.is_some()
            || self.pending_recycle_delete.is_some()
            || self.pending_permanent_delete.is_some()
        {
            return;
        }
        // Multi-select: draft the stem only (Explorer-style); each file keeps its own extension.
        let stem_only = self.selected.len() > 1;
        let draft = if stem_only {
            Self::split_file_name(&name).0
        } else {
            name.clone()
        };
        self.rename_edit = Some(RenameEdit {
            side,
            old_name: name,
            baseline: draft.clone(),
            draft,
            stem_only,
            request_focus: true,
        });
    }

    /// Longest contiguous shared run of `a`/`b` as byte offsets `(a0, b0, len)`.
    fn longest_common_substring(a: &str, b: &str) -> Option<(usize, usize, usize)> {
        let ac: Vec<char> = a.chars().collect();
        let bc: Vec<char> = b.chars().collect();
        let mut best_i = 0usize;
        let mut best_j = 0usize;
        let mut best_len = 0usize;
        for i in 0..ac.len() {
            for j in 0..bc.len() {
                let mut k = 0;
                while i + k < ac.len() && j + k < bc.len() && ac[i + k] == bc[j + k] {
                    k += 1;
                }
                if k > best_len {
                    best_i = i;
                    best_j = j;
                    best_len = k;
                }
            }
        }
        if best_len == 0 {
            return None;
        }
        let byte_len = |chars: &[char], start: usize, n: usize| -> usize {
            chars[start..start + n].iter().map(|c| c.len_utf8()).sum()
        };
        let a0 = byte_len(&ac, 0, best_i);
        let b0 = byte_len(&bc, 0, best_j);
        let n = byte_len(&ac, best_i, best_len);
        Some((a0, b0, n))
    }

    /// Infer strip/add affixes from editing `baseline` into `draft` (shared core via LCS).
    fn infer_rename_affix_edit(baseline: &str, draft: &str) -> Option<RenameAffixEdit> {
        if baseline.is_empty() {
            return None;
        }
        if baseline == draft {
            return Some(RenameAffixEdit {
                rem_pre: String::new(),
                rem_suf: String::new(),
                add_pre: String::new(),
                add_suf: String::new(),
            });
        }
        let (a0, b0, n) = Self::longest_common_substring(baseline, draft)?;
        Some(RenameAffixEdit {
            rem_pre: baseline[..a0].to_string(),
            rem_suf: baseline[a0 + n..].to_string(),
            add_pre: draft[..b0].to_string(),
            add_suf: draft[b0 + n..].to_string(),
        })
    }

    /// Apply a multi-select affix edit to one stem/basename unit.
    fn apply_rename_affix_edit(unit: &str, edit: &RenameAffixEdit) -> Result<String, String> {
        let mut s = unit;
        if !edit.rem_pre.is_empty() {
            s = s.strip_prefix(&edit.rem_pre).ok_or_else(|| {
                format!("\"{unit}\" is missing prefix \"{}\"", edit.rem_pre)
            })?;
        }
        if !edit.rem_suf.is_empty() {
            s = s.strip_suffix(&edit.rem_suf).ok_or_else(|| {
                format!("\"{unit}\" is missing suffix \"{}\"", edit.rem_suf)
            })?;
        }
        Ok(format!("{}{s}{}", edit.add_pre, edit.add_suf))
    }

    /// Remap caches/selection after one basename changes on `side`.
    fn remap_after_rename(&mut self, side: FileSide, old_name: &str, new_name: &str, new_path: &Path) {
        let old_key = Self::preview_key(side, old_name);
        let new_key = Self::preview_key(side, new_name);
        if let Some(mut entry) = self.preview_cache.remove(&old_key) {
            entry.source_path = Some(new_path.to_path_buf());
            self.preview_cache.insert(new_key, entry);
        }
        if side == FileSide::Input {
            if let Some(lines) = self.file_logs.remove(old_name) {
                self.file_logs.insert(new_name.to_string(), lines);
            }
        }
        if self.selected.remove(old_name) {
            self.selected.insert(new_name.to_string());
        }
        if self.selection_anchor.as_deref() == Some(old_name) {
            self.selection_anchor = Some(new_name.to_string());
        }
    }

    /// Two-phase basename swap on `side`. `pairs` are `(from, to)`; skips identity. Returns applied pairs.
    fn apply_rename_pairs(
        &mut self,
        side: FileSide,
        pairs: &[(String, String)],
    ) -> Result<Vec<(String, String)>, String> {
        let dir = match side {
            FileSide::Input => self.prefs.input_dir.clone(),
            FileSide::Output => self.prefs.output_dir.clone(),
        };
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .filter(|(a, b)| a != b)
            .cloned()
            .collect();
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let from_set: HashSet<String> = pairs.iter().map(|(o, _)| o.clone()).collect();
        for (_, new_name) in &pairs {
            if Self::rename_name_invalid(new_name) {
                return Err(format!("invalid name ({new_name})"));
            }
            let dest = dir.join(new_name);
            if dest.exists() && !from_set.contains(new_name) {
                return Err(format!("{new_name} already exists"));
            }
        }
        {
            let mut seen = HashSet::new();
            for (_, new_name) in &pairs {
                if !seen.insert(new_name.clone()) {
                    return Err(format!("duplicate target {new_name}"));
                }
            }
        }
        // Two-phase so A→B and B→C can't clobber mid-batch.
        // No leading-dot temps: Samba treats `.*` as hidden and often stamps DOS Hidden onto the final name.
        let mut temps: Vec<(String, PathBuf, String)> = Vec::new();
        for (i, (old_name, new_name)) in pairs.iter().enumerate() {
            let from = dir.join(old_name);
            let temp = dir.join(format!("gigamux_renaming_{i}_{}.tmp", std::process::id()));
            std::fs::rename(&from, &temp).map_err(|e| format!("{old_name}: {e}"))?;
            temps.push((old_name.clone(), temp, new_name.clone()));
        }
        let mut done: Vec<(String, String)> = Vec::new();
        for (old_name, temp, new_name) in temps {
            let to = dir.join(&new_name);
            std::fs::rename(&temp, &to).map_err(|e| format!("{old_name} → {new_name}: {e}"))?;
            clear_windows_hidden_attr(&to);
            self.remap_after_rename(side, &old_name, &new_name, &to);
            done.push((old_name, new_name));
        }
        Ok(done)
    }

    /// Apply the inline rename draft (Enter = single / numbered multi; Alt+Enter = affix pattern).
    fn commit_rename(&mut self, mode: RenameCommitMode) {
        let Some(edit) = self.rename_edit.take() else {
            return;
        };
        let mut draft = edit.draft.trim().to_string();
        // Stem-only edit: ignore a typed active extension so numbering/pattern stay on stems.
        if edit.stem_only {
            let (_, ext) = Self::split_file_name(&edit.old_name);
            if !ext.is_empty() && draft.ends_with(&ext) {
                draft.truncate(draft.len() - ext.len());
            }
        }
        if Self::rename_name_invalid(&draft) {
            self.alert_error("Rename", "rename failed: invalid name");
            return;
        }
        // Selection on this side, list order; always includes the edited active when multi.
        let mut names = self.selected_names_ordered();
        if names.is_empty() {
            names.push(edit.old_name.clone());
        }
        if !names.iter().any(|n| n == &edit.old_name) {
            names.push(edit.old_name.clone());
        }

        let bulk = names.len() > 1;
        let pairs: Vec<(String, String)> = match mode {
            RenameCommitMode::Default if !bulk => {
                // Single: draft is the new basename (stem + kept ext when stem_only).
                let new_name = if edit.stem_only {
                    let (_, ext) = Self::split_file_name(&edit.old_name);
                    format!("{draft}{ext}")
                } else {
                    draft.clone()
                };
                if new_name == edit.old_name {
                    return;
                }
                vec![(edit.old_name.clone(), new_name)]
            }
            RenameCommitMode::Default => {
                // Multi Enter: `stem (1).ext` … keeping each file's original extension.
                let (stem, _) = Self::split_file_name(&draft);
                if Self::rename_name_invalid(&stem) {
                    self.alert_error("Rename", "rename failed: invalid name");
                    return;
                }
                names
                    .iter()
                    .enumerate()
                    .map(|(i, old)| {
                        let (_, ext) = Self::split_file_name(old);
                        let new_name = format!("{stem} ({}){ext}", i + 1);
                        (old.clone(), new_name)
                    })
                    .collect()
            }
            RenameCommitMode::Pattern => {
                // Alt+Enter: same strip/add that turned baseline → draft across selection.
                let Some(affix) = Self::infer_rename_affix_edit(&edit.baseline, &draft) else {
                    self.alert_error(
                        "Rename",
                        "rename pattern failed: could not match edit to the original name",
                    );
                    return;
                };
                let mut pairs = Vec::with_capacity(names.len());
                for old in &names {
                    let (unit, ext) = if edit.stem_only {
                        let (stem, ext) = Self::split_file_name(old);
                        (stem, ext)
                    } else {
                        (old.clone(), String::new())
                    };
                    match Self::apply_rename_affix_edit(&unit, &affix) {
                        Ok(new_unit) => {
                            let new_name = format!("{new_unit}{ext}");
                            if Self::rename_name_invalid(&new_name) {
                                self.alert_error(
                                    "Rename",
                                    format!("rename failed: invalid name ({new_name})"),
                                );
                                return;
                            }
                            pairs.push((old.clone(), new_name));
                        }
                        Err(e) => {
                            self.alert_error(
                                "Rename",
                                format!("rename pattern failed: {e}"),
                            );
                            return;
                        }
                    }
                }
                pairs
            }
        };
        // Full target set before identity filter (needed so multi-select survives no-op members).
        let bulk_targets: Vec<String> = pairs.iter().map(|(_, n)| n.clone()).collect();

        let done = match self.apply_rename_pairs(edit.side, &pairs) {
            Ok(d) => d,
            Err(e) => {
                self.alert_error("Rename", format!("rename failed: {e}"));
                return;
            }
        };
        if done.is_empty() {
            return;
        }

        self.push_undo_step(UndoStep::Rename(RenameUndoBatch {
            side: edit.side,
            pairs: done.clone(),
        }));

        self.request_refresh_lists();
        // Keep focus on the renamed active (its new name).
        let focus = done
            .iter()
            .find(|(o, _)| o == &edit.old_name)
            .map(|(_, n)| n.clone())
            .or_else(|| done.last().map(|(_, n)| n.clone()));
        if let Some(n) = focus {
            if bulk {
                // Restore the whole batch so a follow-up F2 still multi-selects.
                let set: HashSet<String> = bulk_targets.iter().cloned().collect();
                self.selection_anchor = self
                    .names_for(edit.side)
                    .into_iter()
                    .find(|x| set.contains(x));
                self.selected = set;
                self.set_primary(edit.side, n);
            } else {
                self.select_file(edit.side, n);
            }
        }
        if done.len() == 1 {
            let (o, n) = &done[0];
            self.push_session(format!("renamed: {o} → {n}"));
        } else {
            self.push_session(format!("renamed {} files", done.len()));
        }
        self.schedule_preview_cache_save();
    }

    /// Delete all selected files (Del). Refuses while a job / delete cascade is running.
    /// Warns before Recycle Bin / permanent delete unless the user opted out.
    fn delete_active(&mut self) {
        let Some((side, _)) = self.active else {
            return;
        };
        if self.busy {
            self.alert_error("Delete", "can't delete while a job is running");
            return;
        }
        if self.pending_recycle_delete.is_some()
            || self.pending_permanent_delete.is_some()
            || self.delete_queue.is_some()
            || self.history_nav.is_some()
        {
            return;
        }
        let names = self.selected_names_ordered();
        if names.is_empty() {
            return;
        }
        let side_names = self.names_for(side);
        let deleting: HashSet<String> = names.iter().cloned().collect();
        let next_name = Self::next_name_after_delete(&side_names, &deleting);
        let base = DeletePromptBase {
            side,
            names,
            next_name,
            dont_ask_again: false,
        };
        if self.prefs.warn_recycle_delete {
            self.pending_recycle_delete = Some(RecycleDeletePrompt { base });
        } else {
            self.start_delete_queue(base);
        }
    }

    /// Begin a paced one-by-one Recycle Bin cascade.
    fn start_delete_queue(&mut self, base: DeletePromptBase) {
        let DeletePromptBase {
            side,
            names,
            next_name,
            ..
        } = base;
        if names.is_empty() {
            return;
        }
        self.delete_queue = Some(DeleteQueue {
            side,
            remaining: names.into(),
            next_name,
            next_at: Instant::now(),
            recycled: Vec::new(),
        });
    }

    /// Commit the cascade's recycled paths as a single Ctrl+Z batch, then clear the queue.
    fn finish_delete_queue(&mut self) {
        let Some(q) = self.delete_queue.take() else {
            return;
        };
        let side = q.side;
        let next_name = q.next_name;
        if !q.recycled.is_empty() {
            self.push_undo_step(UndoStep::Delete(DeleteUndoBatch {
                side,
                paths: q.recycled,
            }));
        }
        self.finish_delete_selection(side, next_name);
    }

    /// Pop one file from the delete queue, refresh the list, then wait briefly before the next.
    fn tick_delete_queue(&mut self, ctx: &egui::Context) {
        if self.pending_permanent_delete.is_some() {
            return;
        }
        let Some(q) = self.delete_queue.as_ref() else {
            return;
        };
        let now = Instant::now();
        if now < q.next_at {
            ctx.request_repaint_after(q.next_at.saturating_duration_since(now));
            return;
        }
        let side = q.side;
        let name = {
            let q = self.delete_queue.as_mut().unwrap();
            q.remaining.pop_front()
        };
        let Some(name) = name else {
            self.finish_delete_queue();
            return;
        };

        let dir = match side {
            FileSide::Input => self.prefs.input_dir.clone(),
            FileSide::Output => self.prefs.output_dir.clone(),
        };
        let path = dir.join(&name);
        // Capture before trash — canonicalize fails once the file is gone.
        let undo_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());

        match trash_file(&path) {
            Ok(()) => {
                if let Some(q) = self.delete_queue.as_mut() {
                    q.recycled.push(undo_path);
                }
                self.push_session(format!("moved to Recycle Bin: {name}"));
                self.after_one_deleted(side, &name);
            }
            Err(e) if e == "not present on disk" => {
                self.alert_error("Delete", format!("delete failed ({name}): {e}"));
                self.after_one_deleted(side, &name);
            }
            Err(e) => {
                // Pause the cascade until permanent delete is confirmed or skipped.
                if self.prefs.warn_permanent_delete {
                    let next_name = self.delete_queue.as_ref().and_then(|q| q.next_name.clone());
                    self.pending_permanent_delete = Some(PermanentDeletePrompt {
                        base: DeletePromptBase {
                            side,
                            names: vec![name],
                            next_name,
                            dont_ask_again: false,
                        },
                        trash_error: e,
                    });
                    return;
                }
                match permanent_delete_file(&path) {
                    Ok(()) => {
                        self.push_session(format!("permanently deleted: {name}"));
                        self.after_one_deleted(side, &name);
                    }
                    Err(e2) => {
                        self.alert_error(
                            "Delete",
                            format!("permanent delete failed ({name}): {e2}"),
                        );
                        self.after_one_deleted(side, &name);
                    }
                }
            }
        }

        if let Some(q) = self.delete_queue.as_mut() {
            q.next_at = Instant::now() + Duration::from_millis(DELETE_STEP_MS);
        }
        ctx.request_repaint();
    }

    /// Remove one basename from the in-memory listing so the virtualized row vanishes this frame; the background scan still reconciles from disk.
    fn drop_listed_file(&mut self, side: FileSide, name: &str) {
        let files = match side {
            FileSide::Input => &mut self.input_files,
            FileSide::Output => &mut self.output_files,
        };
        let before = files.len();
        files.retain(|p| p.file_name().and_then(|n| n.to_str()) != Some(name));
        if files.len() == before {
            return;
        }
        let sizes = match side {
            FileSide::Input => &mut self.input_file_sizes,
            FileSide::Output => &mut self.output_file_sizes,
        };
        let removed = sizes.remove(name).unwrap_or(0);
        let total = match side {
            FileSide::Input => &mut self.input_listed_bytes,
            FileSide::Output => &mut self.output_listed_bytes,
        };
        *total = total.saturating_sub(removed);
    }

    /// Drop one name from selection and re-list so the row vanishes this frame.
    /// Preview cache stays until the undo stack releases it (chips survive Del→restore).
    fn after_one_deleted(&mut self, side: FileSide, name: &str) {
        self.selected.remove(name);
        if self.selection_anchor.as_deref() == Some(name) {
            self.selection_anchor = self.selected.iter().next().cloned();
        }
        // The virtualized list paints `input_files` / `output_files`; waiting for the async scan left deleted rows on screen until F5.
        self.drop_listed_file(side, name);
        self.request_refresh_lists();
        if self.active.as_ref().is_some_and(|(s, n)| *s == side && n == name) {
            if let Some(n) = self
                .names_for(side)
                .into_iter()
                .find(|n| self.selected.contains(n))
            {
                self.set_primary(side, n);
            } else {
                // Keep focus empty while the cascade continues; finish_delete_selection restores.
                self.active = None;
                self.log_show_session = true;
            }
        }
    }

    /// Re-list from disk and restore selection after the cascade finishes.
    fn finish_delete_selection(&mut self, side: FileSide, next_name: Option<String>) {
        self.request_refresh_lists();
        if let Some(n) = next_name.filter(|n| self.names_for(side).iter().any(|x| x == n)) {
            self.select_file(side, n);
        } else {
            self.clear_active();
        }
    }

    /// Register a completed action at the tip (truncates any redo branch first).
    fn push_undo_step(&mut self, step: UndoStep) {
        let empty = match &step {
            UndoStep::Delete(b) => b.paths.is_empty(),
            UndoStep::Rename(b) => b.pairs.is_empty(),
        };
        if empty {
            return;
        }
        let h = &mut self.undo_history;
        h.steps.truncate(h.cursor);
        h.steps.push(step);
        h.cursor = h.steps.len();
        while h.steps.len() > DELETE_UNDO_CAP {
            h.steps.remove(0);
            h.cursor = h.cursor.saturating_sub(1);
        }
    }

    /// Select every touched basename on `side` (primary = last in list order).
    fn select_restored(&mut self, side: FileSide, names: &[String]) {
        let present: Vec<String> = self
            .names_for(side)
            .into_iter()
            .filter(|n| names.iter().any(|x| x == n))
            .collect();
        if present.is_empty() {
            self.clear_active();
            return;
        }
        self.selected = present.iter().cloned().collect();
        self.selection_anchor = present.first().cloned();
        if let Some(primary) = present.last().cloned() {
            self.set_primary(side, primary);
        }
    }

    fn history_idle(&self) -> bool {
        !self.busy && self.delete_queue.is_none() && self.history_nav.is_none()
    }

    fn can_undo_delete(&self) -> bool {
        self.history_idle() && self.undo_history.cursor > 0
    }

    fn can_redo_delete(&self) -> bool {
        self.history_idle() && self.undo_history.cursor < self.undo_history.steps.len()
    }

    /// Ctrl+Z: move one waypoint toward Original.
    fn undo_last_delete(&mut self) {
        if self.undo_history.cursor == 0 {
            self.push_session("nothing to undo");
            return;
        }
        self.history_jump(self.undo_history.cursor - 1);
    }

    /// Shift+Ctrl+Z: move one waypoint toward the tip.
    fn redo_last_delete(&mut self) {
        if self.undo_history.cursor >= self.undo_history.steps.len() {
            self.push_session("nothing to redo");
            return;
        }
        self.history_jump(self.undo_history.cursor + 1);
    }

    /// Jump to a waypoint index (`0` = Original, `steps.len()` = tip). Blender Undo History.
    fn history_jump(&mut self, target: usize) {
        if !self.history_idle() {
            self.alert_error("History", "can't jump history while a job is running");
            return;
        }
        let target = target.min(self.undo_history.steps.len());
        let cursor = self.undo_history.cursor;
        if target == cursor {
            return;
        }
        let mut pending = VecDeque::new();
        if target < cursor {
            // Undo: restore steps[target..cursor] newest-first.
            for i in (target..cursor).rev() {
                pending.push_back((HistoryDir::Undo, self.undo_history.steps[i].clone()));
            }
        } else {
            // Redo: re-trash steps[cursor..target] oldest-first.
            for i in cursor..target {
                pending.push_back((HistoryDir::Redo, self.undo_history.steps[i].clone()));
            }
        }
        self.history_nav = Some(HistoryNav {
            target,
            pending,
            dir: HistoryDir::Undo,
            side: FileSide::Input,
            remaining: VecDeque::new(),
            next_at: Instant::now(),
            touched: Vec::new(),
        });
        self.history_nav_start_next_batch();
    }

    /// Pull the next pending batch into the per-file cascade (or finish the jump).
    fn history_nav_start_next_batch(&mut self) {
        let Some(nav) = self.history_nav.as_mut() else {
            return;
        };
        let Some((dir, batch)) = nav.pending.pop_front() else {
            let target = nav.target;
            let touched = nav.touched.clone();
            let side = nav.side;
            self.history_nav = None;
            self.undo_history.cursor = target;
            self.request_refresh_lists();
            if !touched.is_empty() {
                self.select_restored(side, &touched);
            }
            return;
        };
        // Advance cursor as each batch completes directionally at start of batch.
        match dir {
            HistoryDir::Undo => {
                self.undo_history.cursor = self.undo_history.cursor.saturating_sub(1);
            }
            HistoryDir::Redo => {
                self.undo_history.cursor =
                    (self.undo_history.cursor + 1).min(self.undo_history.steps.len());
            }
        }
        let side = batch.side();
        match batch {
            // Rename is instantaneous (no Recycle Bin pacing).
            UndoStep::Rename(ren) => {
                let pairs: Vec<(String, String)> = match dir {
                    HistoryDir::Undo => ren.pairs.into_iter().map(|(o, n)| (n, o)).collect(),
                    HistoryDir::Redo => ren.pairs,
                };
                match self.apply_rename_pairs(side, &pairs) {
                    Ok(done) => {
                        let names: Vec<String> = done.iter().map(|(_, n)| n.clone()).collect();
                        if let Some(nav) = self.history_nav.as_mut() {
                            nav.side = side;
                            nav.dir = dir;
                            nav.remaining.clear();
                            nav.touched = names.clone();
                        }
                        self.request_refresh_lists();
                        if !names.is_empty() {
                            self.select_restored(side, &names);
                        }
                        self.schedule_preview_cache_save();
                        if done.len() == 1 {
                            let (o, n) = &done[0];
                            self.push_session(format!("renamed: {o} → {n}"));
                        } else if !done.is_empty() {
                            self.push_session(format!("renamed {} files", done.len()));
                        }
                    }
                    Err(e) => {
                        self.alert_error(
                            "History",
                            format!("rename undo/redo failed: {e}"),
                        );
                    }
                }
                self.history_nav_start_next_batch();
            }
            UndoStep::Delete(del) => {
                let remaining: VecDeque<PathBuf> = match dir {
                    // Last-trashed file reappears first.
                    HistoryDir::Undo => del.paths.into_iter().rev().collect(),
                    // Same order as the original delete cascade.
                    HistoryDir::Redo => del.paths.into_iter().collect(),
                };
                if let Some(nav) = self.history_nav.as_mut() {
                    nav.dir = dir;
                    nav.side = side;
                    nav.remaining = remaining;
                    nav.next_at = Instant::now();
                    nav.touched.clear();
                }
                if self
                    .history_nav
                    .as_ref()
                    .is_some_and(|n| n.remaining.is_empty())
                {
                    self.history_nav_start_next_batch();
                }
            }
        }
    }

    /// Esc: abort the jump; cursor already reflects completed batches.
    fn cancel_history_nav(&mut self) {
        let Some(nav) = self.history_nav.take() else {
            return;
        };
        let side = nav.side;
        let touched = nav.touched;
        self.request_refresh_lists();
        if !touched.is_empty() {
            self.select_restored(side, &touched);
        }
        self.push_session("history jump cancelled");
    }

    /// Drive one file step of the active history jump.
    fn tick_history_nav(&mut self, ctx: &egui::Context) {
        let Some(nav) = self.history_nav.as_ref() else {
            return;
        };
        let now = Instant::now();
        if now < nav.next_at {
            ctx.request_repaint_after(nav.next_at.saturating_duration_since(now));
            return;
        }
        if nav.remaining.is_empty() && nav.pending.is_empty() {
            self.history_nav_start_next_batch();
            return;
        }
        if nav.remaining.is_empty() {
            // Batch done — select what this batch touched, then continue.
            let side = nav.side;
            let touched = nav.touched.clone();
            self.request_refresh_lists();
            if !touched.is_empty() {
                self.select_restored(side, &touched);
            }
            self.history_nav_start_next_batch();
            ctx.request_repaint();
            return;
        }

        let dir = nav.dir;
        let side = nav.side;
        let path = {
            let nav = self.history_nav.as_mut().unwrap();
            nav.remaining.pop_front().unwrap()
        };
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        match dir {
            HistoryDir::Undo => match restore_trashed_file(&path) {
                Ok(()) => {
                    self.push_session(format!("restored from Recycle Bin: {name}"));
                    if let Some(nav) = self.history_nav.as_mut() {
                        nav.touched.push(name.clone());
                    }
                    self.request_refresh_lists();
                    if let Some(nav) = self.history_nav.as_ref() {
                        let names = nav.touched.clone();
                        self.select_restored(side, &names);
                    }
                }
                Err(e) => {
                    self.alert_error("History", format!("undo failed ({name}): {e}"));
                }
            },
            HistoryDir::Redo => match trash_file(&path) {
                Ok(()) => {
                    self.push_session(format!("moved to Recycle Bin: {name}"));
                    if let Some(nav) = self.history_nav.as_mut() {
                        nav.touched.push(name.clone());
                    }
                    self.after_one_deleted(side, &name);
                }
                Err(e) => {
                    self.alert_error(
                        "History",
                        format!("redo delete failed ({name}): {e}"),
                    );
                }
            },
        }

        if let Some(nav) = self.history_nav.as_mut() {
            nav.next_at = Instant::now() + Duration::from_millis(DELETE_STEP_MS);
        }
        ctx.request_repaint();
    }

    /// Permanent-delete the prompted name(s), then resume the recycle cascade if any.
    fn execute_permanent_delete(
        &mut self,
        side: FileSide,
        names: Vec<String>,
        next_name: Option<String>,
    ) {
        let dir = match side {
            FileSide::Input => self.prefs.input_dir.clone(),
            FileSide::Output => self.prefs.output_dir.clone(),
        };
        for name in &names {
            let path = dir.join(name);
            match permanent_delete_file(&path) {
                Ok(()) => {
                    self.push_session(format!("permanently deleted: {name}"));
                    self.after_one_deleted(side, name);
                }
                Err(e) => {
                    self.alert_error(
                        "Delete",
                        format!("permanent delete failed ({name}): {e}"),
                    );
                    self.after_one_deleted(side, name);
                }
            }
        }
        if self.delete_queue.is_some() {
            if let Some(q) = self.delete_queue.as_mut() {
                q.next_at = Instant::now() + Duration::from_millis(DELETE_STEP_MS);
            }
        } else {
            self.finish_delete_selection(side, next_name);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (
            ctrl_j,
            ctrl_z,
            ctrl_shift_z,
            f5,
            ctrl_f5,
            f12,
            esc,
            arrow_up,
            arrow_down,
            arrow_left,
            arrow_right,
            home,
            end,
            page_up,
            page_down,
            delete,
            f2,
            ctrl,
            shift,
            ctrl_a,
            ctrl_i,
        ) = ctx.input(|i| {
            let z = i.key_pressed(egui::Key::Z);
            let f5_pressed = i.key_pressed(egui::Key::F5);
            (
                i.modifiers.command && i.key_pressed(egui::Key::J),
                i.modifiers.command && !i.modifiers.shift && z,
                i.modifiers.command && i.modifiers.shift && z,
                f5_pressed && !i.modifiers.command,
                f5_pressed && i.modifiers.command,
                i.key_pressed(egui::Key::F12),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::Home),
                i.key_pressed(egui::Key::End),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::PageDown),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::F2),
                i.modifiers.command,
                i.modifiers.shift,
                i.modifiers.command && i.key_pressed(egui::Key::A),
                i.modifiers.command && i.key_pressed(egui::Key::I),
            )
        });
        // Ctrl+J toggles log even while typing in a field.
        if ctrl_j {
            self.log_open = !self.log_open;
        }
        // Esc cancels an in-list rename even while the TextEdit holds focus.
        if esc && self.rename_edit.is_some() {
            self.rename_edit = None;
            return;
        }
        // Skip remaining keys when a text field has focus.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if f2 {
            self.begin_rename_active();
        }
        // Ctrl+A: select all in the Input/Output pane while hovering over one or the other.
        if ctrl_a {
            if let Some(p) = Self::dnd_pointer(ctx).or_else(|| ctx.pointer_latest_pos()) {
                if let Some(side) = self.pane_at(p) {
                    self.select_all_on_side(side);
                }
            }
        }
        // Ctrl+I: invert the active selection; with nothing selected, use the hovered pane.
        if ctrl_i {
            let side = self.active.as_ref().map(|(s, _)| *s).or_else(|| {
                Self::dnd_pointer(ctx)
                    .or_else(|| ctx.pointer_latest_pos())
                    .and_then(|p| self.pane_at(p))
            });
            if let Some(side) = side {
                self.invert_selection_on_side(side);
            }
        }
        if ctrl_shift_z {
            self.redo_last_delete();
        } else if ctrl_z {
            self.undo_last_delete();
        }
        // F5 = re-index files (keep meta/thumb cache) + refresh filesystem mtimes; Ctrl+F5 = wipe cache then re-index.
        // Safe during local VMAF: lists + chip index only (peeks deferred); don't Shutter-pause ffmpeg.
        if ctrl_f5 {
            self.preview_enrich_deferred = false;
            self.mtime_refresh_on_next_lists = false;
            self.clear_preview_cache();
            self.request_refresh_lists();
            self.last_system_idle_ms = 0;
            self.push_session("cleared preview cache; reloaded file lists");
        } else if f5 {
            self.preview_enrich_deferred = false;
            self.mtime_refresh_on_next_lists = true;
            self.request_refresh_lists();
            self.last_system_idle_ms = 0;
            self.push_session(if self.vmaf_job_active() {
                "reloaded file lists + mtimes (VMAF running; chips only until job ends)"
            } else {
                "reloaded file lists + mtimes"
            });
        }
        if f12 {
            self.start_encode(None);
        }
        if esc {
            if self.pending_alert.is_some() {
                self.pending_alert = None;
            } else if self.pending_purge.is_some() {
                self.pending_purge = None;
            } else if self.pending_permanent_delete.is_some() {
                self.pending_permanent_delete = None;
                if let Some(q) = self.delete_queue.as_mut() {
                    q.next_at = Instant::now() + Duration::from_millis(DELETE_STEP_MS);
                }
            } else if self.pending_recycle_delete.is_some() {
                self.pending_recycle_delete = None;
            } else if self.pending_flamenco.is_some() {
                self.pending_flamenco = None;
            } else if self.pending_worker_yaml.is_some() {
                self.pending_worker_yaml = None;
            } else if self.busy && matches!(self.job, Some(JobKind::FarmSubmit)) {
                // Prefer cancel over closing the Farm panel opened mid-submit.
                self.cancel_encode();
            } else if self.farm_panel_open {
                self.farm_panel_open = false;
            } else if self.delete_queue.is_some() {
                self.finish_delete_queue();
                self.push_session("delete cancelled");
            } else if self.history_nav.is_some() {
                self.cancel_history_nav();
            } else if self.pending_check.is_some() {
                self.pending_check = None;
            } else if self.show_settings {
                self.commit_all_slot_edits();
                let _ = prefs::save(&self.prefs);
                self.show_settings = false;
            } else if !self.busy
                && self.delete_queue.is_none()
                && self.history_nav.is_none()
                && !self.preview_enrich_deferred
                && self.cache_rx.is_some()
            {
                // Idle Esc: stop peek/thumb enrich (chips keep); F5 resumes.
                self.defer_preview_enrich();
            } else {
                self.cancel_encode();
            }
        }
        // List nav: ↑/↓ step; Ctrl+↑/↓ + Home/End jump edges; Shift+Home/End/PgUp/PgDn range-select.
        // With nothing selected, Home/PgUp/PgDn select the first file and End selects the last.
        if home {
            if self.active.is_none() {
                self.activate_edge_list_item(ctx, false);
            } else if shift {
                self.navigate_list_edge_extend(true);
            } else {
                self.navigate_list_edge(true);
            }
        } else if end {
            if self.active.is_none() {
                self.activate_edge_list_item(ctx, true);
            } else if shift {
                self.navigate_list_edge_extend(false);
            } else {
                self.navigate_list_edge(false);
            }
        } else if ctrl && arrow_up {
            self.navigate_list_edge(true);
        } else if ctrl && arrow_down {
            self.navigate_list_edge(false);
        } else if page_up {
            if self.active.is_none() {
                self.activate_edge_list_item(ctx, false);
            } else {
                let page = self.folder_page_rows.max(1) as isize;
                if shift {
                    self.navigate_list_extend(-page);
                } else {
                    self.navigate_list(-page);
                }
            }
        } else if page_down {
            if self.active.is_none() {
                self.activate_edge_list_item(ctx, false);
            } else {
                let page = self.folder_page_rows.max(1) as isize;
                if shift {
                    self.navigate_list_extend(page);
                } else {
                    self.navigate_list(page);
                }
            }
        } else if arrow_up {
            // Test mode + Output: Shift+↑/↓ cycles active test siblings; else normal step.
            if shift
                && self.prefs.test_mode
                && self
                    .active
                    .as_ref()
                    .is_some_and(|(s, _)| *s == FileSide::Output)
            {
                self.jump_sibling_test(ctx, false);
            } else {
                self.navigate_list(-1);
            }
        } else if arrow_down {
            if shift
                && self.prefs.test_mode
                && self
                    .active
                    .as_ref()
                    .is_some_and(|(s, _)| *s == FileSide::Output)
            {
                self.jump_sibling_test(ctx, true);
            } else {
                self.navigate_list(1);
            }
        }
        if arrow_left {
            let prefer = if shift && self.prefs.test_mode {
                self.cycle_test_nav_prefer(false)
            } else {
                TestBatch::One
            };
            self.jump_to_side_prefer(ctx, FileSide::Input, prefer);
        }
        if arrow_right {
            let prefer = if shift && self.prefs.test_mode {
                self.cycle_test_nav_prefer(true)
            } else {
                TestBatch::One
            };
            self.jump_to_side_prefer(ctx, FileSide::Output, prefer);
        }
        if delete {
            self.delete_active();
        }
    }

    /// Pair stems for selection-scoped Check (`None` = whole folders, same as VMAF with no selection).
    fn check_stems_for_selection(&self) -> Option<HashSet<String>> {
        if self.selected.is_empty() {
            return None;
        }
        Some(
            self.selected_names_ordered()
                .into_iter()
                .map(|n| check_pair_stem(&n))
                .collect(),
        )
    }

    fn start_check(&mut self) {
        if self.busy {
            return;
        }
        if !self.folders_configured() {
            self.alert_error(
                "Check",
                "set both input and output folders before Check",
            );
            return;
        }
        let input = self.prefs.input_dir.clone();
        let output = self.prefs.output_dir.clone();
        let slots = self.prefs.check_vmaf_slots();
        let only_stems = self.check_stems_for_selection();
        let (tx, rx) = mpsc::channel();
        self.busy = true;
        self.job = Some(JobKind::Check);
        self.event_rx = Some(rx);
        if let Some(ref stems) = only_stems {
            self.push_session(format!("Check started (selection: {} stem{})…", stems.len(), if stems.len() == 1 { "" } else { "s" }));
        } else {
            self.push_session("Check started…");
        }
        thread::spawn(move || {
            let result = run_check(&input, &output, &slots, only_stems.as_ref());
            let _ = tx.send(AppEvent::CheckDone(result));
        });
    }

    /// Output basenames to score for the current selection (Input → all paired delivers).
    /// No selection → every output; already-scored pairs are dropped later when not forcing.
    fn vmaf_outputs_for_selection(&self) -> HashSet<String> {
        let Some((side, _)) = self.active else {
            return self.names_for(FileSide::Output).into_iter().collect();
        };
        let names = self.selected_names_ordered();
        if names.is_empty() {
            return self.names_for(FileSide::Output).into_iter().collect();
        }
        match side {
            FileSide::Output => names.into_iter().collect(),
            FileSide::Input => {
                let outs = self.names_for(FileSide::Output);
                let mut set = HashSet::new();
                for in_name in &names {
                    let stem = Self::pair_stem_of(in_name);
                    for o in &outs {
                        if Self::pair_stem_of(o) == stem {
                            set.insert(o.clone());
                        }
                    }
                }
                set
            }
        }
    }

    /// Local VMAF for the current selection, or all outputs when none selected (`force` re-scores).
    fn start_vmaf_selection(&mut self, force: bool) {
        let outs = self.vmaf_outputs_for_selection();
        if outs.is_empty() {
            self.alert_error("VMAF", "no output files to score");
            return;
        }
        self.start_vmaf(outs, force);
    }

    /// Local VMAF for one row (and its paired delivers when on Input).
    fn start_vmaf_for_name(&mut self, side: FileSide, name: &str, force: bool) {
        let outs = match side {
            FileSide::Output => HashSet::from([name.to_string()]),
            FileSide::Input => {
                let stem = Self::pair_stem_of(name);
                self.names_for(FileSide::Output)
                    .into_iter()
                    .filter(|o| Self::pair_stem_of(o) == stem)
                    .collect()
            }
        };
        if outs.is_empty() {
            self.push_session(format!("VMAF skip (no paired output): {name}"));
            return;
        }
        self.start_vmaf(outs, force);
    }

    /// Score the given output allowlist. Without `force`, already-scored names are dropped first.
    fn start_vmaf(&mut self, mut only_outputs: HashSet<String>, force: bool) {
        if self.busy || self.delete_queue.is_some() || self.history_nav.is_some() {
            return;
        }
        if !self.vmaf_available {
            self.alert_error(
                "VMAF",
                "VMAF unavailable — ffmpeg has no libvmaf filter (install a full build)",
            );
            return;
        }
        if !self.folders_configured() {
            self.alert_error(
                "VMAF",
                "set both input and output folders before VMAF",
            );
            return;
        }
        self.import_vmaf_sidecars_from_output();
        if force {
            // Drop cached scores + sidecars so UI and run_vmaf both re-score.
            for out_name in &only_outputs {
                let key = Self::preview_key(FileSide::Output, out_name);
                if let Some(e) = self.preview_cache.get_mut(&key) {
                    e.vmaf_score = None;
                }
                if let Some(in_name) = self.counterpart_name(FileSide::Output, out_name) {
                    let in_key = Self::preview_key(FileSide::Input, &in_name);
                    if let Some(e) = self.preview_cache.get_mut(&in_key) {
                        e.vmaf_score = None;
                    }
                }
                let side = vmaf_sidecar_path(&self.prefs.output_dir.join(out_name));
                let _ = std::fs::remove_file(&side);
            }
        } else {
            let candidates = only_outputs.clone();
            only_outputs.retain(|n| {
                self.live_vmaf_score(FileSide::Output, n).is_none()
                    && read_vmaf_sidecar(&vmaf_sidecar_path(&self.prefs.output_dir.join(n)))
                        .is_none()
            });
            if only_outputs.is_empty() {
                let mut names: Vec<_> = candidates.into_iter().collect();
                names.sort();
                self.push_session(format!(
                    "VMAF skip; already scored: {} (right-click → Re-VMAF selection (pair))",
                    names.join(", ")
                ));
                return;
            }
        }
        let n = only_outputs.len();
        let input = self.prefs.input_dir.clone();
        let output = self.prefs.output_dir.clone();
        let slots = self.prefs.check_vmaf_slots();
        self.cancel.store(false, Ordering::Relaxed);
        let cancel = Arc::clone(&self.cancel);
        let (tx, rx) = mpsc::channel();
        self.busy = true;
        self.job = Some(JobKind::Vmaf);
        self.auto_vmaf_pass = false;
        self.event_rx = Some(rx);
        let label = if force {
            format!("VMAF re-score started ({n})")
        } else {
            format!("VMAF started ({n} selected)")
        };
        self.push_session(label);
        self.encode_progress = None;
        thread::spawn(move || {
            let tx_ev = tx.clone();
            let result = run_vmaf(
                &input,
                &output,
                &slots,
                None,
                Some(only_outputs),
                force,
                &cancel,
                |ev| {
                    let _ = tx_ev.send(AppEvent::Vmaf(ev));
                },
            );
            let _ = tx.send(AppEvent::VmafDone(result));
        });
    }

    /// Output basenames that exist on disk but have no cached VMAF score yet.
    /// Farm `*.vmaf.json` sidecars count as scored so idle/local VMAF won't redo them.
    fn unscored_output_names(&self) -> HashSet<String> {
        self.names_for(FileSide::Output)
            .into_iter()
            .filter(|n| {
                if self.live_vmaf_score(FileSide::Output, n).is_some() {
                    return false;
                }
                let side = vmaf_sidecar_path(&self.prefs.output_dir.join(n));
                read_vmaf_sidecar(&side).is_none()
            })
            .collect()
    }

    /// Arm auto VMAF to fire once app-idle after `delay` (ZERO = ASAP).
    fn schedule_auto_vmaf(&mut self, delay: Duration) {
        self.auto_vmaf_armed = true;
        self.auto_vmaf_due_at = Some(Instant::now() + delay);
    }

    /// Drop the pending auto VMAF schedule (pref off or unrecoverable skip).
    fn clear_auto_vmaf_schedule(&mut self) {
        self.auto_vmaf_armed = false;
        self.auto_vmaf_due_at = None;
    }

    /// Resume a suspended ffmpeg tree (toggle off, or job ended while paused).
    fn resume_ffmpeg_if_suspended(&mut self) {
        if !self.ffmpeg_suspended {
            return;
        }
        if let Some(pid) = active_ffmpeg_pid() {
            let _ = ffmpeg_idle_pause::resume_process_tree(pid);
        }
        self.ffmpeg_suspended = false;
        self.last_system_idle_ms = u64::MAX;
    }

    /// Shutter-style: suspend active ffmpeg on fresh input; resume after [`ffmpeg_idle_pause::IDLE_RESUME`].
    fn tick_ffmpeg_idle_pause(&mut self) {
        if !self.prefs.work_during_inactivity {
            self.resume_ffmpeg_if_suspended();
            return;
        }
        let Some(pid) = active_ffmpeg_pid() else {
            self.ffmpeg_suspended = false;
            self.last_system_idle_ms = u64::MAX;
            return;
        };
        let idle = ffmpeg_idle_pause::system_idle();
        let idle_ms = idle.as_millis() as u64;
        // Fresh input while running → pause immediately (do not treat the Start click as a pause).
        if idle_ms < self.last_system_idle_ms && !self.ffmpeg_suspended {
            if ffmpeg_idle_pause::suspend_process_tree(pid) {
                self.ffmpeg_suspended = true;
                self.note_session_ui(
                    "ffmpeg paused (user activity) — resumes after 1 s idle",
                );
            }
        }
        self.last_system_idle_ms = idle_ms;
        if self.ffmpeg_suspended && idle >= ffmpeg_idle_pause::IDLE_RESUME {
            if ffmpeg_idle_pause::resume_process_tree(pid) {
                self.ffmpeg_suspended = false;
                self.note_session_ui("ffmpeg resumed");
            }
        }
    }

    /// When armed, due, and idle: silent integrity Check, then VMAF only unscored intact outputs.
    fn try_start_auto_vmaf(&mut self) {
        if !self.auto_vmaf_armed || !self.prefs.auto_vmaf_when_idle {
            return;
        }
        let Some(due) = self.auto_vmaf_due_at else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        if !self.history_idle() || self.pending_check.is_some() {
            return;
        }
        if !self.folders_configured() {
            self.clear_auto_vmaf_schedule();
            self.push_session("auto VMAF: skipped; set input and output folders");
            return;
        }
        if !self.vmaf_available {
            self.clear_auto_vmaf_schedule();
            self.push_session("auto VMAF: skipped; libvmaf unavailable");
            return;
        }
        let total_out = self.names_for(FileSide::Output).len();
        let unscored = self.unscored_output_names();
        let already = total_out.saturating_sub(unscored.len());
        if unscored.is_empty() {
            // Caught up: keep watching hourly for new / still-writing outputs.
            if total_out == 0 {
                self.push_session("auto VMAF: nothing to score; next check in 1 h");
            } else {
                let mut scored: Vec<_> = self
                    .names_for(FileSide::Output)
                    .into_iter()
                    .filter(|n| !unscored.contains(n))
                    .collect();
                scored.sort();
                self.push_session(format!(
                    "auto VMAF: skipped; {already} already scored ({}); next check in 1 h",
                    scored.join(", ")
                ));
            }
            self.schedule_auto_vmaf(AUTO_VMAF_RETRY_CAUGHT_UP);
            return;
        }
        self.clear_auto_vmaf_schedule();
        self.start_auto_vmaf(unscored, already);
    }

    /// Background: run_check (no purge UI) → filter High/Medium → run_vmaf allowlist.
    fn start_auto_vmaf(&mut self, unscored: HashSet<String>, already_scored: usize) {
        let input = self.prefs.input_dir.clone();
        let output = self.prefs.output_dir.clone();
        let slots = self.prefs.check_vmaf_slots();
        self.cancel.store(false, Ordering::Relaxed);
        let cancel = Arc::clone(&self.cancel);
        let (tx, rx) = mpsc::channel();
        self.busy = true;
        self.job = Some(JobKind::Vmaf);
        self.auto_vmaf_pass = true;
        self.event_rx = Some(rx);
        self.push_session(format!(
            "auto VMAF: Check then score ({} unscored, {already_scored} already scored)…",
            unscored.len()
        ));
        self.encode_progress = None;
        thread::spawn(move || {
            let tx_ev = tx.clone();
            let send_log = |msg: String| {
                let _ = tx_ev.send(AppEvent::Vmaf(VmafEvent::Log(msg)));
            };
            let check = match run_check(&input, &output, &slots, None) {
                Ok(r) => r,
                Err(e) => {
                    send_log(format!("auto VMAF: check failed — {e}"));
                    let _ = tx.send(AppEvent::VmafDone(Err(format!("auto VMAF check: {e}"))));
                    return;
                }
            };
            let blocked = integrity_blocked_outputs(&check.issues);
            let integrity_n = unscored.iter().filter(|n| blocked.contains(*n)).count();
            let allow: HashSet<String> = unscored
                .into_iter()
                .filter(|n| !blocked.contains(n))
                .collect();
            if integrity_n > 0 {
                send_log(format!(
                    "auto VMAF: skipped {integrity_n} — integrity (no auto-delete)"
                ));
            }
            if allow.is_empty() {
                send_log("auto VMAF: nothing left to score after integrity filter".into());
                let _ = tx_ev.send(AppEvent::Vmaf(VmafEvent::Finished { ok: 0, failed: 0 }));
                let _ = tx.send(AppEvent::VmafDone(Ok(VmafReport::default())));
                return;
            }
            send_log(format!(
                "auto VMAF: scoring {} pair(s)…",
                allow.len()
            ));
            let result = run_vmaf(
                &input,
                &output,
                &slots,
                None,
                Some(allow),
                false,
                &cancel,
                |ev| {
                    let _ = tx_ev.send(AppEvent::Vmaf(ev));
                },
            );
            let _ = tx.send(AppEvent::VmafDone(result));
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.event_rx.take() else {
            return;
        };
        let mut finished = false;
        // Capture before the job clears so only auto Check→VMAF passes reschedule.
        let auto_pass = self.auto_vmaf_pass;
        let was_vmaf = matches!(self.job, Some(JobKind::Vmaf));
        let mut auto_vmaf_err = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AppEvent::Encode(EncodeEvent::Log(msg)) => {
                    // Always pin to the in-flight encode file — not UI selection (deselect must not leak into session / other files).
                    // Durable session.log already got this via JobLog; pane/file logs only here.
                    let encode_name = self
                        .encode_progress
                        .as_ref()
                        .map(|p| p.file_name.clone())
                        .filter(|n| !n.is_empty());
                    if let Some(name) = encode_name {
                        self.push_file_log(&name, msg);
                    } else {
                        self.note_session_ui(msg);
                    }
                }
                AppEvent::Encode(EncodeEvent::BatchStarted {
                    total_files,
                    total_duration_s,
                }) => {
                    let now = Instant::now();
                    self.encode_progress = Some(EncodeProgress {
                        total_files,
                        total_duration_s,
                        file_index: 0,
                        file_total: total_files,
                        file_name: String::new(),
                        file_duration_s: 0.0,
                        file_out_time_s: 0.0,
                        completed_duration_s: 0.0,
                        batch_started: now,
                        file_started: now,
                        live_texture: None,
                    });
                }
                AppEvent::Encode(EncodeEvent::FileStarted {
                    name,
                    index,
                    total,
                    duration_s,
                }) => {
                    self.select_file(FileSide::Input, name.clone());
                    self.push_file_log(&name, format!("encoding {name} ({index}/{total})"));
                    if let Some(p) = &mut self.encode_progress {
                        p.file_index = index;
                        p.file_total = total;
                        p.file_name = name;
                        p.file_duration_s = duration_s;
                        p.file_out_time_s = 0.0;
                        p.file_started = Instant::now();
                        p.live_texture = None;
                    }
                }
                AppEvent::Encode(EncodeEvent::FileProgress { out_time_s }) => {
                    if let Some(p) = &mut self.encode_progress {
                        p.file_out_time_s = out_time_s.max(p.file_out_time_s);
                    }
                }
                AppEvent::Encode(EncodeEvent::LiveThumb { name, thumb }) => {
                    // Ignore stale frames from a previous file's side-thread grab.
                    let matches = self
                        .encode_progress
                        .as_ref()
                        .is_some_and(|p| p.file_name == name);
                    if matches {
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [thumb.width as usize, thumb.height as usize],
                            &thumb.rgba,
                        );
                        let tex = ctx.load_texture(
                            format!("live-encode-{name}"),
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        if let Some(p) = &mut self.encode_progress {
                            p.live_texture = Some(tex);
                        }
                    }
                }
                AppEvent::Encode(EncodeEvent::FileSkipped { name }) => {
                    self.push_file_log(&name, format!("skip (exists): {name}"));
                    self.note_session_ui(format!("skip (exists): {name}"));
                }
                AppEvent::Encode(EncodeEvent::FileDone { name }) => {
                    self.push_file_log(&name, format!("done: {name}"));
                    self.note_session_ui(format!("done: {name}"));
                    if let Some(p) = &mut self.encode_progress {
                        p.completed_duration_s += p.file_duration_s;
                        p.file_out_time_s = p.file_duration_s;
                    }
                }
                AppEvent::Encode(EncodeEvent::FileFailed { name, error }) => {
                    self.push_file_log(&name, format!("error: {error}"));
                    self.note_session_ui(format!("error {name}: {error}"));
                    if let Some(p) = &mut self.encode_progress {
                        p.completed_duration_s += p.file_duration_s;
                        p.file_out_time_s = 0.0;
                    }
                }
                AppEvent::Encode(EncodeEvent::Finished {
                    ok,
                    skipped,
                    failed,
                }) => {
                    let summary =
                        format!("finished — ok={ok} skipped={skipped} failed={failed}");
                    self.note_session_ui(summary.clone());
                    if failed > 0 {
                        self.show_alert("Encode", summary);
                    }
                    finished = true;
                    self.request_refresh_lists();
                    // Immediate auto-VMAF once the batch produced at least one ok output.
                    if ok > 0 && self.prefs.auto_vmaf_when_idle {
                        self.schedule_auto_vmaf(Duration::ZERO);
                    }
                }
                AppEvent::CheckDone(result) => {
                    finished = true;
                    match result {
                        Ok(report) => self.apply_check_report(report),
                        Err(e) => self.alert_error("Check", format!("check failed: {e}")),
                    }
                    self.request_refresh_lists();
                }
                AppEvent::Vmaf(ev) => match ev {
                    VmafEvent::Log(msg) => {
                        // JobLog already mirrored to session.log.
                        self.note_session_ui(msg);
                    }
                    VmafEvent::BatchStarted {
                        total_files,
                        total_duration_s,
                    } => {
                        let now = Instant::now();
                        self.encode_progress = Some(EncodeProgress {
                            total_files,
                            total_duration_s,
                            file_index: 0,
                            file_total: total_files,
                            file_name: String::new(),
                            file_duration_s: 0.0,
                            file_out_time_s: 0.0,
                            completed_duration_s: 0.0,
                            batch_started: now,
                            file_started: now,
                            live_texture: None,
                        });
                    }
                    VmafEvent::FileStarted {
                        name,
                        index,
                        total,
                        duration_s,
                    } => {
                        self.select_file(FileSide::Input, name.clone());
                        if let Some(p) = &mut self.encode_progress {
                            p.file_index = index;
                            p.file_total = total;
                            p.file_name = name;
                            p.file_duration_s = duration_s;
                            p.file_out_time_s = 0.0;
                            p.file_started = Instant::now();
                            p.live_texture = None;
                        }
                    }
                    VmafEvent::FileProgress { out_time_s } => {
                        if let Some(p) = &mut self.encode_progress {
                            p.file_out_time_s = out_time_s.max(p.file_out_time_s);
                        }
                    }
                    VmafEvent::FileDone {
                        name,
                        output,
                        score,
                    } => {
                        if let Some(p) = &mut self.encode_progress {
                            p.completed_duration_s += p.file_duration_s;
                            p.file_out_time_s = p.file_duration_s;
                        }
                        // Persist immediately so cancel keeps finished pairs and the UI updates live.
                        self.persist_vmaf_score(&name, &output, score);
                    }
                    VmafEvent::FileFailed { name: _, error: _ } => {
                        if let Some(p) = &mut self.encode_progress {
                            p.completed_duration_s += p.file_duration_s;
                            p.file_out_time_s = 0.0;
                        }
                    }
                    VmafEvent::Finished { ok, failed } => {
                        let summary =
                            format!("VMAF finished — scored={ok} failed={failed}");
                        self.note_session_ui(summary.clone());
                        if failed > 0 && !auto_pass {
                            self.show_alert("VMAF", summary);
                        }
                    }
                },
                AppEvent::VmafDone(result) => {
                    finished = true;
                    match result {
                        // Scores were already stored on each FileDone; this is a safety net + log panel.
                        Ok(report) => self.apply_vmaf_report(report),
                        Err(e) => {
                            let msg = format!("VMAF failed: {e}");
                            if auto_pass {
                                auto_vmaf_err = true;
                                self.push_session(msg);
                            } else {
                                self.alert_error("VMAF", msg);
                            }
                        }
                    }
                }
                AppEvent::FarmSubmit(FarmSubmitEvent::Log(msg)) => {
                    self.push_session(msg);
                }
                AppEvent::FarmSubmit(FarmSubmitEvent::Started { total }) => {
                    // Discrete job count (no media duration) — batch_frac uses file-index path.
                    let now = Instant::now();
                    self.encode_progress = Some(EncodeProgress {
                        total_files: total,
                        total_duration_s: 0.0,
                        file_index: 0,
                        file_total: total,
                        file_name: String::new(),
                        file_duration_s: 1.0,
                        file_out_time_s: 0.0,
                        completed_duration_s: 0.0,
                        batch_started: now,
                        file_started: now,
                        live_texture: None,
                    });
                }
                AppEvent::FarmSubmit(FarmSubmitEvent::Item {
                    index,
                    total,
                    name,
                }) => {
                    if let Some(p) = &mut self.encode_progress {
                        p.file_index = index;
                        p.file_total = total;
                        p.file_name = name;
                        p.file_duration_s = 1.0;
                        p.file_out_time_s = 0.0;
                        p.file_started = Instant::now();
                    }
                }
                AppEvent::FarmSubmit(FarmSubmitEvent::Tracked {
                    job_id,
                    name,
                    out_name,
                    want_separate_vmaf,
                }) => {
                    self.track_farm_job(job_id, name, out_name, want_separate_vmaf, None);
                    // Surface the farm panel on the first tracked job this batch.
                    if !self.farm_panel_open {
                        self.open_farm_panel();
                    }
                    self.farm_force_poll = true;
                }
                AppEvent::FarmSubmit(FarmSubmitEvent::ItemDone) => {
                    if let Some(p) = &mut self.encode_progress {
                        p.file_out_time_s = p.file_duration_s;
                    }
                }
                AppEvent::FarmSubmitDone {
                    ok,
                    skipped,
                    failed,
                    total,
                    script_hint,
                } => {
                    finished = true;
                    if let Some(hint) = script_hint {
                        self.alert_error_with("Flamenco", hint, AlertAfterOk::OpenSettingsFiles);
                    } else if failed > 0 {
                        self.alert_error(
                            "Flamenco",
                            format!(
                                "Flamenco batch: submitted={ok} skipped={skipped} failed={failed} (of {total})"
                            ),
                        );
                    } else if total > 1 || skipped > 0 {
                        self.push_session(format!(
                            "Flamenco batch: submitted={ok} skipped={skipped} failed={failed} (of {total})"
                        ));
                    }
                    if ok > 0 {
                        let _ = prefs::save(&self.prefs);
                        self.open_farm_panel();
                        self.farm_force_poll = true;
                    }
                }
            }
        }
        if finished {
            self.busy = false;
            self.job = None;
            self.encode_progress = None;
            self.event_rx = None;
            if auto_pass {
                self.auto_vmaf_pass = false;
                // 5m while unscored remain (or the pass errored); 1h when caught up.
                if self.prefs.auto_vmaf_when_idle {
                    self.request_refresh_lists();
                    if auto_vmaf_err || !self.unscored_output_names().is_empty() {
                        self.schedule_auto_vmaf(AUTO_VMAF_RETRY_BUSY);
                        self.push_session("auto VMAF: next check in 5 min");
                    } else {
                        self.schedule_auto_vmaf(AUTO_VMAF_RETRY_CAUGHT_UP);
                        self.push_session("auto VMAF: next check in 1 h");
                    }
                }
            } else if was_vmaf {
                // Finish peeks/thumbs deferred while libvmaf held ffmpeg.
                self.start_preview_cache();
            }
            if self.prefs.job_done_chime {
                play_job_done_chime();
            }
        } else {
            self.event_rx = Some(rx);
            // Snappy refresh while ffmpeg progress lines stream in.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    /// Drain Probe Farm background events (pin/submit, restore, apply) without blocking Encode.
    fn poll_probe_events(&mut self, ctx: &egui::Context) {
        let mut any = false;
        while let Ok(ev) = self.probe_rx.try_recv() {
            any = true;
            match ev {
                ProbeFarmEvent::Log(msg) => self.push_session(msg),
                ProbeFarmEvent::PrefsMerge(from_disk) => {
                    self.prefs.flamenco_farm_probe.merge_from(&from_disk);
                    let _ = prefs::save(&self.prefs);
                }
                ProbeFarmEvent::JobSubmitted {
                    job_id,
                    name,
                    out_name,
                    pin,
                } => {
                    self.track_farm_job(job_id, name, out_name, false, Some(pin));
                    self.open_farm_panel();
                    self.farm_force_poll = true;
                }
                ProbeFarmEvent::SubmitDone {
                    ok,
                    failed,
                    total,
                    script_hint,
                } => {
                    self.farm_probe_submit_inflight = false;
                    if let Some(hint) = script_hint {
                        self.alert_error_with("Flamenco", hint, AlertAfterOk::OpenSettingsFiles);
                    }
                    if ok > 0 {
                        self.farm_probe_await_apply = true;
                        self.farm_force_poll = true;
                        self.push_session(format!(
                            "Flamenco farm-probe: {ok}/{total} workers pinned. When all finish, tags restore, gm-… pins delete, then merge + Ensure + assign capabilities."
                        ));
                    } else if failed > 0 {
                        self.push_session(format!(
                            "Flamenco farm-probe: submitted=0 failed={failed} (of {total})"
                        ));
                    }
                    self.try_spawn_farm_probe_apply();
                }
                ProbeFarmEvent::Error(msg) => {
                    self.farm_probe_submit_inflight = false;
                    self.alert_error("Flamenco", msg);
                }
                ProbeFarmEvent::RestoreDone {
                    host,
                    tag_name,
                    result,
                } => {
                    self.farm_probe_restores_inflight =
                        self.farm_probe_restores_inflight.saturating_sub(1);
                    match result {
                        Ok(()) => self.push_session(format!(
                            "Flamenco farm-probe: restored tags on {host}, deleted {tag_name}"
                        )),
                        Err(e) => self.push_session(format!(
                            "Flamenco farm-probe: restore/delete pin on {host} failed: {e}"
                        )),
                    }
                    self.try_spawn_farm_probe_apply();
                }
                ProbeFarmEvent::ApplyReady {
                    from_disk,
                    report,
                    cleanup,
                } => {
                    self.farm_probe_apply_inflight = false;
                    match from_disk {
                        Ok(inv) => {
                            self.prefs.flamenco_farm_probe.merge_from(&inv);
                            let _ = prefs::save(&self.prefs);
                            let p = &self.prefs.flamenco_farm_probe;
                            self.push_session(format!(
                                "Flamenco farm probe merge: hosts={} gens=[{}] qsv={} vmaf={}",
                                p.hosts.len(),
                                p.nvenc_gens.join(", "),
                                p.has_qsv,
                                p.has_vmaf
                            ));
                        }
                        Err(e) => self.alert_error("Flamenco", format!("farm probe merge: {e}")),
                    }
                    match report {
                        Ok(rep) => self.open_worker_yaml_prompt(rep),
                        Err(e) => {
                            self.alert_error("Flamenco", format!("farm probe recommend: {e}"))
                        }
                    }
                    match cleanup {
                        Ok(()) => self.push_session(
                            "Flamenco farm-probe: cleared output/gigamux-farm-probe (kept in prefs)",
                        ),
                        Err(e) => self.push_session(format!(
                            "Flamenco farm-probe: cleanup gigamux-farm-probe: {e}"
                        )),
                    }
                }
            }
        }
        if any || self.farm_probe_ui_busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    /// Write one VMAF score into preview cache (+ disk) as soon as a pair finishes.
    fn persist_vmaf_score(&mut self, input: &str, output: &str, score: f64) {
        let out_key = Self::preview_key(FileSide::Output, output);
        let already = self
            .preview_cache
            .get(&out_key)
            .and_then(|e| e.vmaf_score)
            .is_some();
        {
            let e = self
                .preview_cache
                .entry(out_key)
                .or_insert_with(PreviewCacheEntry::pending);
            e.vmaf_score = Some(score);
            if e.source_path.is_none() {
                e.source_path = Some(self.prefs.output_dir.join(output));
            }
        }
        // Mirror onto input only for non-test, non-chunk pairs so multi scores do not clobber each other.
        if strip_test_prefix(output).0.is_none() && !is_chunk_filename(output) {
            let in_key = Self::preview_key(FileSide::Input, input);
            let e = self
                .preview_cache
                .entry(in_key)
                .or_insert_with(PreviewCacheEntry::pending);
            e.vmaf_score = Some(score);
            if e.source_path.is_none() {
                e.source_path = Some(self.prefs.input_dir.join(input));
            }
        }
        if !already {
            self.push_file_log(input, &format!("VMAF {input} → {output}: {score:.4}"));
        }
        self.schedule_preview_cache_save();
    }

    /// End-of-batch safety net: any scored pairs not yet cached (should be rare after live FileDone).
    fn apply_vmaf_report(&mut self, report: VmafReport) {
        self.log_show_session = true;
        for r in &report.results {
            if let Some(s) = r.score {
                let out_key = Self::preview_key(FileSide::Output, &r.output);
                let missing = self
                    .preview_cache
                    .get(&out_key)
                    .and_then(|e| e.vmaf_score)
                    .is_none();
                if missing {
                    self.persist_vmaf_score(&r.input, &r.output, s);
                }
            }
        }
    }

    fn apply_check_report(&mut self, report: CheckReport) {
        self.log_show_session = true;
        if report.ok() {
            self.push_session(format!(
                "check ok — {} pair(s), no issues",
                report.ok_pairs
            ));
            self.pending_check = None;
            return;
        }
        for issue in &report.issues {
            let label = match (&issue.input, &issue.output) {
                (Some(i), Some(o)) => format!("{i} → {o}"),
                (Some(i), None) => i.clone(),
                (None, Some(o)) => o.clone(),
                (None, None) => "?".into(),
            };
            // Low severity → yellow WARN; High/Medium → red ISSUE.
            let line = if check_issue_severity(issue) == CheckSeverity::Low {
                format!("WARN {label}: {}", issue.message)
            } else {
                format!("ISSUE {label}: {}", issue.message)
            };
            if let Some(inp) = &issue.input {
                self.push_file_log(inp, &line);
            }
            self.push_session(line);
        }
        self.push_session(format!(
            "check done — ok_pairs={} issues={}",
            report.ok_pairs,
            report.issues.len()
        ));
        // Default purge selection: High-severity deletable outputs (Low stays unchecked).
        let out_dir = &self.prefs.output_dir;
        let mut selected = HashSet::new();
        for (idx, issue) in report.issues.iter().enumerate() {
            if !issue_has_deletable_output(out_dir, issue) {
                continue;
            }
            if check_issue_severity(issue) == CheckSeverity::High {
                selected.insert(idx);
            }
        }
        self.pending_check = Some(CheckResultsWindow {
            issues: report.issues,
            selected,
        });
        self.check_raise = true;
    }

    fn ui_menu(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("menu").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Import profile…").clicked() {
                        ui.close();
                        self.import_profile();
                    }
                    if ui.button("Export profile…").clicked() {
                        ui.close();
                        self.export_profile();
                    }
                });
                ui.menu_button("Edit", |ui| {
                    let can_undo = self.can_undo_delete();
                    let can_redo = self.can_redo_delete();
                    let undo_sc = ui.ctx().format_shortcut(&egui::KeyboardShortcut::new(
                        egui::Modifiers::COMMAND,
                        egui::Key::Z,
                    ));
                    let redo_sc = ui.ctx().format_shortcut(&egui::KeyboardShortcut::new(
                        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                        egui::Key::Z,
                    ));
                    // Undo names the current waypoint action; Redo names the next tipward step.
                    let undo_label = if self.undo_history.cursor > 0 {
                        format!(
                            "Undo {}",
                            self.undo_history.label_at(self.undo_history.cursor)
                        )
                    } else {
                        "Undo".into()
                    };
                    let redo_label = if self.undo_history.cursor < self.undo_history.steps.len() {
                        format!(
                            "Redo {}",
                            self.undo_history
                                .label_at(self.undo_history.cursor + 1)
                        )
                    } else {
                        "Redo".into()
                    };
                    if ui
                        .add_enabled(can_undo, egui::Button::new(undo_label).shortcut_text(undo_sc))
                        .clicked()
                    {
                        ui.close();
                        self.undo_last_delete();
                    }
                    if ui
                        .add_enabled(can_redo, egui::Button::new(redo_label).shortcut_text(redo_sc))
                        .clicked()
                    {
                        ui.close();
                        self.redo_last_delete();
                    }
                    // Hover submenu: waypoints newest → Original; ● = current; click jumps.
                    ui.menu_button("Undo History", |ui| {
                        let idle = self.history_idle();
                        let cursor = self.undo_history.cursor;
                        let tip = self.undo_history.steps.len();
                        for pos in (0..=tip).rev() {
                            let label = self.undo_history.label_at(pos);
                            let is_here = pos == cursor;
                            ui.horizontal(|ui| {
                                if is_here {
                                    ui.label("●");
                                } else {
                                    ui.add_space(14.0);
                                }
                                let enabled = idle && !is_here;
                                if ui
                                    .add_enabled(enabled, egui::Button::new(label))
                                    .clicked()
                                {
                                    ui.close();
                                    self.history_jump(pos);
                                }
                            });
                        }
                    });
                });
            });
        });
    }

    /// Persist output-target toggles after a chip click.
    fn save_targets(&mut self) {
        self.prefs.sanitize_targets();
        let _ = prefs::save(&self.prefs);
    }

    /// True when this slot's GPU choice (honoring nvenc_gen) can run `av1_nvenc`.
    fn av1_nvenc_ok_for_slot(&self, slot: &EncodeSlot) -> bool {
        let gpu = self.hw.resolve_gpu_for_slot(slot.nvenc_gen, slot.gpu);
        self.hw.av1_ok_for(gpu)
    }

    fn batch_edit_idx(batch: TestBatch) -> usize {
        batch.index()
    }

    /// Whether opaque Use hardware can apply on this machine for `slot`'s codec.
    fn opaque_hardware_path_available_for(&self, slot: &EncodeSlot) -> bool {
        match slot.opaque_video {
            OpaqueVideo::Vp8 => false,
            OpaqueVideo::Av1 => self.av1_nvenc_ok_for_slot(slot),
            OpaqueVideo::Vp9 => self.hw.qsv.is_some(),
            OpaqueVideo::Hevc | OpaqueVideo::H264 => !self.hw.nvenc.is_empty(),
        }
    }

    /// Prefs HW flag and a usable opaque HW path for this slot.
    fn effective_use_hardware_for(&self, slot: &EncodeSlot) -> bool {
        slot.use_hardware && self.opaque_hardware_path_available_for(slot)
    }

    /// Hover for Use hardware: default help, or why the box is greyed (preference kept).
    fn hardware_checkbox_hover_for(&self, slot: &EncodeSlot) -> String {
        if self.opaque_hardware_path_available_for(slot) {
            return "On: NVENC for HEVC/H.264/AV1; Intel QSV for opaque VP9; QSV+libvpx hybrid for α VP9/.webm (falls back to full libvpx). Off: CPU.".into();
        }
        match slot.opaque_video {
            OpaqueVideo::Av1 if !self.hw.nvenc.iter().any(|d| d.av1) => {
                "AV1 NVENC not available on this machine. Checkbox greyed (preference kept). Encode uses libaom (CPU) for AV1, or pick HEVC/H.264."
                    .into()
            }
            OpaqueVideo::Av1 => {
                "Selected GPU has no AV1 NVENC. Checkbox greyed (preference kept). Pick Any/another GPU or HEVC/H.264; AV1 encode uses libaom while greyed."
                    .into()
            }
            OpaqueVideo::Vp9 => {
                "Intel QSV VP9 not available. Checkbox greyed (preference kept). Encode uses libvpx (CPU) for VP9, or pick HEVC/H.264/AV1."
                    .into()
            }
            OpaqueVideo::Vp8 => {
                "Opaque VP8 has no HW path. Checkbox greyed (preference kept)."
                    .into()
            }
            OpaqueVideo::Hevc | OpaqueVideo::H264 => {
                "No NVENC GPU detected. Checkbox greyed (preference kept). Encode uses CPU."
                    .into()
            }
        }
    }

    /// Use hardware checkbox for one slot; muted when that slot has no HW path here.
    fn ui_use_hardware_checkbox(
        &mut self,
        ui: &mut egui::Ui,
        batch: TestBatch,
        persist: impl FnOnce(&mut Self),
    ) {
        let hw_ok = self.opaque_hardware_path_available_for(self.prefs.slot(batch));
        let hover = self.hardware_checkbox_hover_for(self.prefs.slot(batch));
        let resp = ui
            .scope(|ui| {
                if !hw_ok {
                    ui.multiply_opacity(0.45);
                }
                ui.checkbox(&mut self.prefs.slot_mut(batch).use_hardware, "Use hardware")
            })
            .inner;
        let changed = resp.changed();
        if !hw_ok && (resp.clicked() || resp.secondary_clicked()) {
            resp.show_tooltip_text(&hover);
        }
        resp.on_hover_text(hover);
        if changed {
            persist(self);
        }
    }

    /// Amber line when any input’s chroma/bit-depth can’t be matched for a slot.
    fn chroma_convert_warning_for(&self, batch: TestBatch) -> Option<String> {
        let slot = self.prefs.slot(batch);
        for path in &self.input_files {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = Self::preview_key(FileSide::Input, &name);
            let entry = self.preview_cache.get(&key);
            let Some(summary) = entry.and_then(|e| e.summary.as_ref()).and_then(|r| r.as_ref().ok())
            else {
                continue;
            };
            if let Some(msg) = pix_fmt_convert_warning(
                &summary.pix_fmt,
                summary.has_alpha,
                slot.use_hardware,
                slot.opaque_video,
            ) {
                return Some(msg);
            }
        }
        None
    }

    /// Amber line when any input would need audio re-encode for a slot’s containers.
    fn audio_recode_warning_for(&self, batch: TestBatch) -> Option<String> {
        let slot = self.prefs.slot(batch);
        for path in &self.input_files {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = Self::preview_key(FileSide::Input, &name);
            let entry = self.preview_cache.get(&key);
            let Some(summary) = entry.and_then(|e| e.summary.as_ref()).and_then(|r| r.as_ref().ok())
            else {
                continue;
            };
            let cont = slot.container_for(summary.has_alpha);
            let src_webm = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("webm"))
                || summary.container.eq_ignore_ascii_case("webm");
            let raw = summary.audio_codec.to_ascii_lowercase();
            let raw = if raw == "—" { String::new() } else { raw };

            if !summary.has_alpha && src_webm && matches!(cont, OutContainer::Mp4) {
                return Some(format!("Opus will be recoded to AAC for {}", cont.label()));
            }

            if raw.is_empty() || !audio_must_recode(&raw, cont) {
                continue;
            }
            let src = match raw.as_str() {
                "opus" | "libopus" => "Opus",
                "vorbis" => "Vorbis",
                "aac" => "AAC",
                "mp3" => "MP3",
                "flac" => "FLAC",
                other => other,
            };
            let dest = match audio_encode_for(&raw, cont) {
                AudioEncode::Aac => "AAC",
                AudioEncode::Opus => "Opus",
                AudioEncode::Copy => continue,
            };
            return Some(format!("{src} will be recoded to {dest} for {}", cont.label()));
        }
        None
    }

    /// Apply the maxrate draft for `batch` into prefs (empty → auto; invalid → keep previous).
    fn commit_maxrate_override_edit(&mut self, batch: TestBatch) {
        let idx = Self::batch_edit_idx(batch);
        let trimmed = self.maxrate_override_edit[idx].trim().to_string();
        let next = if trimmed.is_empty() {
            None
        } else {
            trimmed.parse::<u32>().ok().filter(|&k| k > 0)
        };
        if next.is_none() && !trimmed.is_empty() {
            self.maxrate_override_edit[idx] = self
                .prefs
                .slot(batch)
                .maxrate_override_k
                .map(|k| k.to_string())
                .unwrap_or_default();
            return;
        }
        if next != self.prefs.slot(batch).maxrate_override_k {
            self.prefs.slot_mut(batch).maxrate_override_k = next;
            self.maxrate_override_edit[idx] = next.map(|k| k.to_string()).unwrap_or_default();
            self.save_targets();
        }
    }

    /// Optional maxrate kbps next to Use hardware; empty = ceiling from the mode chip.
    fn ui_maxrate_override(&mut self, ui: &mut egui::Ui, batch: TestBatch) {
        let idx = Self::batch_edit_idx(batch);
        ui.label(egui::RichText::new("Maxrate").weak().small());
        let edit = ui
            .add(
                egui::TextEdit::singleline(&mut self.maxrate_override_edit[idx])
                    .desired_width(64.0)
                    .hint_text("auto")
                    .font(egui::TextStyle::Monospace)
                    .id_salt(format!("maxrate_{idx}")),
            )
            .on_hover_text(
                "Override encode maxrate (kbps). Leave empty to use the chip: Peak / Auto peak / Auto avg.",
            );
        if edit.lost_focus() || (edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
        {
            self.commit_maxrate_override_edit(batch);
        }
        ui.label(egui::RichText::new("kbps").weak().small());
        // Same click-to-cycle chip as codec/container. Order: Peak → Auto peak → Auto avg.
        let mode = self.prefs.ceiling_mode;
        if select_codec_chip(ui, mode.label(), true, true) {
            self.prefs.ceiling_mode = mode.next();
            let _ = prefs::save(&self.prefs);
        }
    }

    /// Apply the CQ draft for `batch` into prefs (empty → default 0; invalid → keep previous).
    fn commit_cq_override_edit(&mut self, batch: TestBatch) {
        let idx = Self::batch_edit_idx(batch);
        let trimmed = self.cq_override_edit[idx].trim().to_string();
        let next = if trimmed.is_empty() {
            None
        } else {
            trimmed.parse::<u32>().ok().filter(|&q| q <= 63)
        };
        if next.is_none() && !trimmed.is_empty() {
            self.cq_override_edit[idx] = self
                .prefs
                .slot(batch)
                .cq_override
                .map(|q| q.to_string())
                .unwrap_or_default();
            return;
        }
        // Persist Some(0) as None so the file stays clean for the default.
        let next = next.filter(|&q| q > 0);
        if next != self.prefs.slot(batch).cq_override {
            self.prefs.slot_mut(batch).cq_override = next;
            self.cq_override_edit[idx] = next.map(|q| q.to_string()).unwrap_or_default();
            self.save_targets();
        }
    }

    /// Codec/container chips + HW/maxrate for one encode slot.
    fn ui_slot_targets(&mut self, ui: &mut egui::Ui, batch: TestBatch, heading: &str) {
        ui.label(egui::RichText::new(heading).strong().small());
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Opaque").weak().small());
            let v = self.prefs.slot(batch).opaque_video;
            if select_codec_chip(ui, v.label(), true, true) {
                let next = v.next();
                self.prefs.slot_mut(batch).opaque_video = next;
                let cur = self.prefs.slot(batch).opaque_container;
                self.prefs.slot_mut(batch).opaque_container =
                    gigamux_core::targets::clamp_opaque_container(next, cur);
                self.save_targets();
            }
            let c = self.prefs.slot(batch).opaque_container;
            let ov = self.prefs.slot(batch).opaque_video;
            if select_ext_chip(ui, c.label(), true, true) {
                self.prefs.slot_mut(batch).opaque_container = cycle_opaque_container(ov, c);
                self.save_targets();
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("α").weak().small());
            let v = self.prefs.slot(batch).alpha_video;
            if select_codec_chip(ui, v.label(), true, true) {
                let next = v.next();
                self.prefs.slot_mut(batch).alpha_video = next;
                let cur = self.prefs.slot(batch).alpha_container;
                self.prefs.slot_mut(batch).alpha_container =
                    gigamux_core::targets::clamp_alpha_container(next, cur);
                self.save_targets();
            }
            let c = self.prefs.slot(batch).alpha_container;
            let av = self.prefs.slot(batch).alpha_video;
            if select_ext_chip(ui, c.label(), true, true) {
                self.prefs.slot_mut(batch).alpha_container = cycle_alpha_container(av, c);
                self.save_targets();
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            self.ui_use_hardware_checkbox(ui, batch, |s| s.save_targets());
            self.ui_maxrate_override(ui, batch);
            // CQ stays prefs-only (advanced); not exposed in the shell UI.
        });
        self.ui_slot_gpu_picker(ui, batch);
        if let Some(warn) = self.chroma_convert_warning_for(batch) {
            ui.colored_label(egui::Color32::from_rgb(220, 160, 60), warn);
        }
        if let Some(warn) = self.audio_recode_warning_for(batch) {
            ui.colored_label(egui::Color32::from_rgb(220, 160, 60), warn);
        }
    }

    /// Generations offered in Targets: local probe ∪ farm inventory.
    fn nvenc_gen_choices(&self) -> Vec<NvencGeneration> {
        let mut gens = self.hw.local_nvenc_gens();
        for slug in &self.prefs.flamenco_farm_probe.nvenc_gens {
            if let Some(g) = NvencGeneration::from_farm_tag_slug(slug) {
                if !gens.contains(&g) {
                    gens.push(g);
                }
            }
        }
        gens.sort_by_key(|g| g.farm_tag_slug().unwrap_or(""));
        gens
    }

    /// NVENC generation (farm pin + local device preference) under Use hardware.
    fn ui_slot_gpu_picker(&mut self, ui: &mut egui::Ui, batch: TestBatch) {
        let slot = self.prefs.slot(batch).clone();
        if !slot.use_hardware {
            return;
        }
        match slot.opaque_video {
            OpaqueVideo::Vp9 => {
                if let Some(q) = &self.hw.qsv {
                    ui.label(egui::RichText::new(q.label.clone()).weak().small());
                }
            }
            OpaqueVideo::Hevc | OpaqueVideo::H264 | OpaqueVideo::Av1 => {
                let gens = self.nvenc_gen_choices();
                if gens.is_empty() && self.hw.nvenc.is_empty() {
                    if let Some(q) = &self.hw.qsv {
                        ui.label(
                            egui::RichText::new(format!("{} — Opaque VP9 uses this", q.label))
                                .weak()
                                .small(),
                        );
                    }
                    return;
                }
                let id = format!("slot_nvenc_gen_{}", batch.index());
                // Combo stays generation-only; card name lives in the weak/small line below (QSV-style).
                let preview = match slot.nvenc_gen {
                    None => {
                        if let Some(d) = self.hw.nvenc.first() {
                            format!("Any ({})", d.generation.label())
                        } else {
                            "Any generation".into()
                        }
                    }
                    Some(g) => {
                        if self.hw.first_nvenc_of_gen(g).is_some() {
                            g.label().to_string()
                        } else {
                            format!("{} (farm)", g.label())
                        }
                    }
                };
                let mut selected = slot.nvenc_gen;
                egui::ComboBox::from_id_salt(id)
                    .selected_text(preview)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected, None, "Any generation");
                        for g in &gens {
                            let label = if self.hw.first_nvenc_of_gen(*g).is_some() {
                                g.label().to_string()
                            } else {
                                format!("{} (farm)", g.label())
                            };
                            ui.selectable_value(&mut selected, Some(*g), label);
                        }
                    })
                    .response
                    .on_hover_text(if self.prefs.flamenco_nvenc_gen_isolation {
                        "Isolates Flamenco job types to only one NVENC generation. Local encode ignores this and uses the selected GPU."
                    } else {
                        "Local encode ignores this and uses the selected GPU. Farm uses coarse nvenc (generation isolation off in Settings → Files)."
                    });
                if selected != self.prefs.slot(batch).nvenc_gen {
                    let gpu = match selected {
                        None => GpuChoice::Any,
                        Some(g) => self
                            .hw
                            .first_nvenc_of_gen(g)
                            .map(|d| GpuChoice::Index(d.index))
                            .unwrap_or(GpuChoice::Any),
                    };
                    let slot = self.prefs.slot_mut(batch);
                    slot.nvenc_gen = selected;
                    slot.gpu = gpu;
                    self.save_targets();
                }
                // Same quiet device subtitle as opaque VP9 QSV; always when a local GPU resolves.
                let local = match selected {
                    None => self.hw.nvenc.first(),
                    Some(g) => self.hw.first_nvenc_of_gen(g),
                };
                if let Some(d) = local {
                    ui.label(egui::RichText::new(d.ui_label()).weak().small());
                }
            }
            OpaqueVideo::Vp8 => {}
        }
    }

    fn ui_test_mode_checkbox(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut self.prefs.test_mode, "Test mode")
                .on_hover_text(
                    "Encode each input as test1_*…testN_* with independent targets for size + VMAF comparison. ←/→ jumps selection (drops missing twins); Shift+←/→ cycles prefer; Shift+↑/↓ cycles siblings.",
                )
                .changed()
            {
                self.prefs.test_slot_count = self.prefs.test_slot_count.clamp(2, 4);
                self.save_targets();
            }
            if self.prefs.test_mode {
                ui.add_space(6.0);
                ui.label("Target Slots");
                let mut count = self.prefs.test_slot_count.clamp(2, 4);
                egui::ComboBox::from_id_salt("test_slot_count")
                    .selected_text(count.to_string())
                    .width(40.0)
                    .show_ui(ui, |ui| {
                        for n in 2u8..=4 {
                            ui.selectable_value(&mut count, n, n.to_string());
                        }
                    });
                if count != self.prefs.test_slot_count {
                    self.prefs.test_slot_count = count;
                    self.save_targets();
                }
            }
        });
    }

    fn ui_output_targets(&mut self, ui: &mut egui::Ui) {
        self.ui_slot_targets(ui, TestBatch::One, "Targets");
    }

    /// Mid-strip: size Δ vs input; VMAF score (vs input) with ↑/↓ vs Test1 quality baseline.
    fn ui_test_compare_strip(&mut self, ui: &mut egui::Ui) {
        let stem = self.active.as_ref().map(|(_, n)| Self::pair_stem_of(n));
        let Some(stem) = stem else {
            ui.label(
                egui::RichText::new("Select a file to compare target slots")
                    .weak()
                    .small(),
            );
            return;
        };
        let active = self.prefs.active_batches();
        let out_names = self.names_for(FileSide::Output);
        let present: Vec<(TestBatch, String)> = active
            .iter()
            .filter_map(|&b| {
                out_names
                    .iter()
                    .find(|n| {
                        let (batch, rest) = strip_test_prefix(n);
                        batch == Some(b) && rest == stem
                    })
                    .cloned()
                    .map(|n| (b, n))
            })
            .collect();
        if present.is_empty() {
            let expect = active
                .iter()
                .map(|b| b.prefix().trim_end_matches('_'))
                .collect::<Vec<_>>()
                .join("/");
            ui.label(
                egui::RichText::new(format!("Waiting for {expect}_ outputs for \"{stem}\""))
                    .weak()
                    .small(),
            );
            return;
        }

        let bytes_for = |side: FileSide, name: &str| -> Option<u64> {
            let key = Self::preview_key(side, name);
            let e = self.preview_cache.get(&key)?;
            if e.file_size > 0 {
                return Some(e.file_size);
            }
            e.summary
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .map(|s| s.file_size_bytes)
                .filter(|&b| b > 0)
        };

        // Same greens/reds as the center Size row (VMAF Δ uses these too).
        let green = egui::Color32::from_rgb(80, 180, 100);
        let red = egui::Color32::from_rgb(220, 90, 80);
        let input_name = self
            .names_for(FileSide::Input)
            .into_iter()
            .find(|n| Self::file_stem_of(n) == stem.as_str());
        let in_bytes = input_name
            .as_deref()
            .and_then(|n| bytes_for(FileSide::Input, n));

        // Collect VMAF first so every row can Δ against Test1 (quality A/B heuristic).
        let vmafs: Vec<(TestBatch, Option<f64>)> = present
            .iter()
            .map(|(b, n)| (*b, self.live_vmaf_score(FileSide::Output, n)))
            .collect();
        let vmaf_baseline = vmafs
            .iter()
            .find(|(b, v)| *b == TestBatch::One && v.is_some())
            .and_then(|(_, v)| *v);

        egui::Grid::new("test_compare")
            .num_columns(3)
            .spacing([10.0, 3.0])
            .min_col_width(40.0)
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Compare").strong().small());
                ui.label(
                    egui::RichText::new(format!("{stem}  ·  size vs input"))
                        .weak()
                        .small(),
                );
                ui.label(egui::RichText::new("VMAF vs Test1").weak().small());
                ui.end_row();

                // Input baseline size (VMAF is N/A on the source).
                ui.label(egui::RichText::new("Input").weak().small());
                ui.monospace(match in_bytes {
                    Some(n) => format_bytes(n),
                    None => "-".into(),
                });
                ui.label(egui::RichText::new("-").weak().small());
                ui.end_row();

                for ((batch, name), (_, v)) in present.iter().zip(vmafs.iter()) {
                    let b = bytes_for(FileSide::Output, name);
                    ui.label(egui::RichText::new(batch.label()).weak().small());
                    ui.horizontal(|ui| {
                        ui.monospace(match b {
                            Some(n) => format_bytes(n),
                            None => "-".into(),
                        });
                        if let (Some(a), Some(c)) = (in_bytes, b) {
                            if let Some(d) = size_delta(a, c) {
                                Self::ui_size_delta_labels(ui, d, false);
                            }
                        }
                    });
                    // Absolute VMAF is vs the input; ↑/↓ vs Test1 is the slot A/B heuristic.
                    ui.horizontal(|ui| {
                        ui.monospace(match v {
                            Some(score) => format!("{score:.2}"),
                            None => "-".into(),
                        });
                        if *batch != TestBatch::One {
                            if let (Some(base), Some(score)) = (vmaf_baseline, *v) {
                                let d = score - base;
                                if d.abs() >= 1e-4 {
                                    if d > 0.0 {
                                        ui.colored_label(green, format!("↑{d:.2}"));
                                    } else {
                                        ui.colored_label(red, format!("↓{:.2}", -d));
                                    }
                                }
                            }
                        }
                    });
                    ui.end_row();
                }
            });
    }

    /// Full-pane click/drop target to choose an Input or Output folder.
    fn ui_folder_pick_cta(&mut self, ui: &mut egui::Ui, is_input: bool) {
        let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let label = if hovering {
            if is_input {
                "Drop to set input folder"
            } else {
                "Drop to set output folder"
            }
        } else if is_input {
            "Select input folder\n(or drop a folder here)"
        } else {
            "Select output folder\n(or drop a folder here)"
        };
        // `add_sized` claims the rest of the pane so clicks land on empty space, not just the text.
        let response = ui.add_sized(
            ui.available_size(),
            egui::Button::new(egui::RichText::new(label).heading()),
        );
        // Stick the drop target while the OS drag is over this CTA (pointer may be dead/stale).
        if hovering && (response.hovered() || response.contains_pointer()) {
            self.dnd_hover_side = Some(if is_input {
                FileSide::Input
            } else {
                FileSide::Output
            });
        }
        if response.clicked() {
            if is_input {
                self.pick_input_folder();
            } else {
                self.pick_output_folder();
            }
        }
    }

    fn ui_folder_pane(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        dir: &Path,
        is_input: bool,
        files: &[PathBuf],
    ) {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.strong(title);
                // Use prefs path only; never `is_dir` on a share from the UI thread.
                if Self::folder_configured(dir) {
                    ui.label(egui::RichText::new(short_path(dir)).weak().small());
                    if self.lists_inflight {
                        // Little pending circle while the share scan runs off-thread.
                        ui.add(egui::Spinner::new().size(12.0))
                            .on_hover_text("Scanning folder…");
                    }
                    if ui.small_button("Change…").clicked() {
                        if is_input {
                            self.pick_input_folder();
                        } else {
                            self.pick_output_folder();
                        }
                    }
                }
                // Test mode sits on the output path row, immediately after Change….
                if !is_input {
                    self.ui_test_mode_checkbox(ui);
                }
            });
            if !Self::folder_configured(dir) {
                // Targets above the empty-folder CTA (non-test only; test needs a real dir for lists).
                if !is_input && !self.prefs.test_mode {
                    self.ui_output_targets(ui);
                    ui.separator();
                }
                self.ui_folder_pick_cta(ui, is_input);
                return;
            }
            // Configured but last scan said unreachable; still allow click/drop to pick a new folder.
            if !self.folder_ok_cached(is_input) && !self.lists_inflight {
                if !is_input && !self.prefs.test_mode {
                    self.ui_output_targets(ui);
                    ui.separator();
                }
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Folder unreachable (share offline?).")
                            .weak(),
                    );
                    if ui.small_button("Retry scan").clicked() {
                        self.request_refresh_lists();
                    }
                });
                self.ui_folder_pick_cta(ui, is_input);
                return;
            }

            let side = if is_input {
                FileSide::Input
            } else {
                FileSide::Output
            };

            // Test mode: compare strip + collapsing panels; list height capped so other slot headers stay reachable.
            if !is_input && self.prefs.test_mode {
                let batches: Vec<TestBatch> = self.prefs.active_batches().to_vec();
                let multi = batches.len() > 2;
                self.ui_test_compare_strip(ui);
                ui.separator();
                let n = batches.len().max(1) as f32;
                let header_reserve = 24.0 * n;
                let open_n = batches
                    .iter()
                    .filter(|b| {
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            Self::out_test_slot_id(**b),
                            !multi || b.index() == 0,
                        )
                        .is_open()
                    })
                    .count()
                    .max(1) as f32;
                // Cap each open body so later slot headers are not pushed fully off-screen.
                let list_max =
                    ((ui.available_height() - header_reserve) / open_n - 90.0).clamp(96.0, 280.0);
                egui::ScrollArea::vertical()
                    .id_salt("out_test_slots_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (i, batch) in batches.iter().enumerate() {
                            let files_b = Self::output_files_for_batch(files, *batch);
                            let salt = format!("out_list_t{}", batch.index() + 1);
                            let default_open = !multi || i == 0;
                            let id = Self::out_test_slot_id(*batch);
                            let state = egui::collapsing_header::CollapsingState::load_with_default_open(
                                ui.ctx(),
                                id,
                                default_open,
                            );
                            let (toggle, header_ir, _body) = state
                                .show_header(ui, |ui| {
                                    ui.strong(batch.label())
                                        .on_hover_text("Shift+click caret: expand/collapse all target slots");
                                })
                                .body(|ui| {
                                    self.ui_slot_targets(ui, *batch, batch.label());
                                    ui.separator();
                                    // Constrain the inner file ScrollArea so sibling headers remain visible.
                                    ui.allocate_ui(
                                        egui::vec2(ui.available_width(), list_max),
                                        |ui| {
                                            self.ui_file_scroll_list(
                                                ui, side, false, &files_b, &salt,
                                            );
                                        },
                                    );
                                });
                            // Shift+caret: apply this slot's new open state to every active test slot.
                            if toggle.clicked() && ui.input(|i| i.modifiers.shift) {
                                let open = egui::collapsing_header::CollapsingState::load(
                                    ui.ctx(),
                                    id,
                                )
                                .map(|s| s.is_open())
                                .unwrap_or(true);
                                for b in &batches {
                                    set_collapsing_open(
                                        ui.ctx(),
                                        Self::out_test_slot_id(*b),
                                        open,
                                    );
                                }
                                ui.ctx().request_repaint();
                            }
                            // Keyboard jump opens a collapsed slot: bring its header into the outer scroll.
                            if self.focus_out_test_slot == Some(*batch) {
                                header_ir.response.scroll_to_me(Some(egui::Align::TOP));
                                self.focus_out_test_slot = None;
                            }
                        }
                    });
                return;
            }

            if !is_input {
                self.ui_output_targets(ui);
            }
            ui.separator();
            let salt = if is_input { "in_list" } else { "out_list" };
            self.ui_file_scroll_list(ui, side, is_input, files, salt);
        });
    }

    /// Scrollable file rows for one folder list (or one test-batch half).
    fn ui_file_scroll_list(
        &mut self,
        ui: &mut egui::Ui,
        side: FileSide,
        is_input: bool,
        files: &[PathBuf],
        id_salt: &str,
    ) {
        // Wheel scrolls; primary-drag is marquee (ScrollSource drag defaults to touch-only).
        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut row_rects: Vec<(String, egui::Rect)> = Vec::new();
                // Defer row clicks until after marquee handling (drag wins over click).
                let mut pending_click: Option<(String, bool, bool)> = None;
                let mut pending_dbl: Option<(String, PathBuf)> = None;

                if files.is_empty() {
                    if self.lists_inflight {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.label(egui::RichText::new("Scanning…").weak());
                        });
                    } else {
                        ui.label(egui::RichText::new("(empty)").weak());
                    }
                } else {
                    // Paint only the rows that intersect the viewport. A rename keeps the full list so the inline editor stays mounted if the row scrolls away.
                    let renaming_here = self.rename_edit.as_ref().is_some_and(|e| {
                        e.side == side
                            && files.iter().any(|p| {
                                p.file_name().is_some_and(|n| n.to_string_lossy() == e.old_name)
                            })
                    });
                    let row_h = ui.spacing().interact_size.y;
                    let spacing_y = ui.spacing().item_spacing.y;
                    let stride = (row_h + spacing_y).max(1.0);
                    let content_top = ui.cursor().top();
                    let clip = ui.clip_rect();
                    let n = files.len();
                    let (first, last) = if renaming_here {
                        (0, n)
                    } else {
                        let first = (((clip.top() - content_top) / stride).floor() as isize - 1)
                            .clamp(0, n as isize) as usize;
                        let last = (((clip.bottom() - content_top) / stride).ceil() as isize + 1)
                            .clamp(0, n as isize) as usize;
                        (first, last.max(first))
                    };
                    if first > 0 {
                        let skip_h = first as f32 * row_h + first.saturating_sub(1) as f32 * spacing_y;
                        ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), skip_h),
                            egui::Sense::hover(),
                        );
                    }
                    for path in &files[first..last] {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        let selected = self.is_selected(side, &name);
                        let ext = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        // Test-mode slot lists already name the batch; hide testN_ there only.
                        // Non-test mode always shows the real basename (prefixes included).
                        let row_label = if self.prefs.test_mode {
                            let (batch, stem) = strip_test_prefix(&name);
                            if batch.is_some() {
                                if ext.is_empty() {
                                    stem
                                } else {
                                    format!("{stem}.{ext}")
                                }
                            } else {
                                name.clone()
                            }
                        } else {
                            name.clone()
                        };
                        // Codec (+ α) + chroma + CBR/VBR from preview cache; spinner in the rate slot until peeks finish.
                        let cache_key = Self::preview_key(side, &name);
                        // Pending entry, or not yet inserted while a preview worker is still running.
                        let cache_pending = match self.preview_cache.get(&cache_key) {
                            Some(e) => e.pending,
                            None => self.cache_rx.is_some() || self.lists_inflight,
                        };
                        let tags = self.preview_cache.get(&cache_key).and_then(|e| {
                            if e.pending {
                                return None;
                            }
                            e.summary.as_ref().and_then(|r| r.as_ref().ok()).map(|s| {
                                let rate = if e.bitrates_ready {
                                    rate_mode_chip_tag(
                                        s.avg_video_kbps,
                                        s.peak_video_kbps,
                                        s.duration_s,
                                    )
                                    .map(|t| t.to_string())
                                } else {
                                    None
                                };
                                (
                                    codec_tag(s),
                                    s.has_alpha,
                                    pix_fmt_chip_tag(&s.pix_fmt),
                                    rate,
                                    !e.bitrates_ready, // spinner where VBR/CBR will land
                                )
                            })
                        });
                        let renaming = self.rename_edit.as_ref().is_some_and(|e| {
                            e.side == side && e.old_name == name
                        });
                        let mut commit_rename: Option<RenameCommitMode> = None;
                        let row = ui.horizontal(|ui| {
                            ui.set_min_height(row_h);
                            let resp = if renaming {
                                let edit = self.rename_edit.as_mut().unwrap();
                                let te = egui::TextEdit::singleline(&mut edit.draft)
                                    .desired_width(ui.available_width().min(280.0).max(120.0))
                                    .font(egui::TextStyle::Monospace)
                                    .id_salt(("rename", side as u8, &edit.old_name));
                                let resp = ui
                                    .add(te)
                                    .on_hover_text(
                                        "Enter: rename (multi → stem (n).ext). Alt+Enter: apply prefix/suffix edit to all selected.",
                                    );
                                if edit.request_focus {
                                    resp.request_focus();
                                    edit.request_focus = false;
                                }
                                // Enter = default (single or numbered multi); Alt+Enter = affix pattern. Skip focus-loss commit while Alt is held — Alt alone can blur the TextEdit before Enter arrives.
                                let (enter, alt) = ui.input(|i| {
                                    (i.key_pressed(egui::Key::Enter), i.modifiers.alt)
                                });
                                if enter {
                                    commit_rename = Some(if alt {
                                        RenameCommitMode::Pattern
                                    } else {
                                        RenameCommitMode::Default
                                    });
                                } else if resp.lost_focus() && !alt {
                                    commit_rename = Some(RenameCommitMode::Default);
                                }
                                resp
                            } else {
                                ui.selectable_label(selected, &row_label)
                                    .on_hover_text(&name)
                            };
                            if cache_pending {
                                ui.add(egui::Spinner::new().size(12.0))
                                    .on_hover_text("Indexing…");
                            }
                            match &tags {
                                Some((tag, has_alpha, chroma, rate, rate_pending)) => {
                                    codec_chip(ui, tag);
                                    if *has_alpha {
                                        alpha_chip(ui);
                                    }
                                    if let Some(c) = chroma {
                                        pix_fmt_chip(ui, c);
                                    }
                                    if let Some(r) = rate {
                                        rate_mode_chip(ui, r);
                                    } else if *rate_pending {
                                        ui.add(egui::Spinner::new().size(12.0))
                                            .on_hover_text("Sampling bitrates…");
                                    }
                                }
                                None => {}
                            }
                            if !ext.is_empty() {
                                ext_chip(ui, &format!(".{ext}"), true);
                            }
                            resp
                        });
                        if let Some(mode) = commit_rename {
                            self.commit_rename(mode);
                        }
                        let resp = row.inner;
                        // Full row (name + chips) for marquee hit-testing.
                        row_rects.push((name.clone(), row.response.rect));
                        if resp.clicked() && !renaming {
                            let (shift, ctrl) = ui.ctx().input(|i| {
                                (i.modifiers.shift, i.modifiers.command)
                            });
                            pending_click = Some((name.clone(), shift, ctrl));
                        }
                        if resp.double_clicked() {
                            pending_dbl = Some((name.clone(), path.clone()));
                        }
                        resp.context_menu(|ui| {
                            if is_input {
                                let multi = self.is_selected(FileSide::Input, &name)
                                    && self.selected.len() > 1;
                                let encode_label = if multi {
                                    format!("Encode selection ({})", self.selected.len())
                                } else {
                                    "Encode this file".into()
                                };
                                if ui
                                    .add_enabled(!self.busy, egui::Button::new(encode_label))
                                    .clicked()
                                {
                                    // Keep multi-select: only collapse when the row was not already selected.
                                    if !self.is_selected(FileSide::Input, &name) {
                                        self.select_file(FileSide::Input, name.clone());
                                    }
                                    let names = if multi {
                                        self.selected_names_ordered()
                                    } else {
                                        vec![name.clone()]
                                    };
                                    self.start_encode(Some(names));
                                    ui.close();
                                }
                                let farm_ok = !self.prefs.flamenco_manager_url.trim().is_empty();
                                let farm_sel_n = if self.is_selected(FileSide::Input, &name) {
                                    self.selected.len().max(1)
                                } else {
                                    1
                                };
                                let farm_label = if farm_sel_n > 1 {
                                    format!("Send {farm_sel_n} to Flamenco")
                                } else {
                                    "Send to Flamenco".into()
                                };
                                if ui
                                    .add_enabled(farm_ok, egui::Button::new(farm_label))
                                    .on_hover_text(
                                        "Submit this selection to Flamenco (one job each via GigaMux.js). With nothing selected, Flamenco sends every input.",
                                    )
                                    .on_disabled_hover_text(
                                        "Set Flamenco Manager URL in Settings → Files",
                                    )
                                    .clicked()
                                {
                                    // Keep multi-select: only collapse when the row was not already selected.
                                    if !self.is_selected(FileSide::Input, &name) {
                                        self.select_file(FileSide::Input, name.clone());
                                    }
                                    self.open_flamenco_submit(None);
                                    ui.close();
                                }
                            }
                            {
                                let multi = self.is_selected(side, &name) && self.selected.len() > 1;
                                let reindex_label = if multi {
                                    format!("Re-index selection ({})", self.selected.len())
                                } else {
                                    "Re-index this file".into()
                                };
                                if ui
                                    .button(reindex_label)
                                    .on_hover_text(
                                        "Re-probe chips, rates, and thumbnail for this selection. F5 reloads whole folders; Ctrl+F5 clears the preview cache.",
                                    )
                                    .clicked()
                                {
                                    self.reindex_context_selection(side, &name);
                                    ui.close();
                                }
                            }
                            {
                                let folders_ok = self.folders_configured();
                                let check_disabled = if self.busy {
                                    "Wait for the current job to finish"
                                } else if !folders_ok {
                                    "Set both input and output folders first"
                                } else {
                                    ""
                                };
                                if ui
                                    .add_enabled(
                                        !self.busy && folders_ok,
                                        egui::Button::new("Check selection (pair)"),
                                    )
                                    .on_hover_text(
                                        "Integrity for this selection (paired stems, including chunks)",
                                    )
                                    .on_disabled_hover_text(check_disabled)
                                    .clicked()
                                {
                                    if !self.is_selected(side, &name) {
                                        self.select_file(side, name.clone());
                                    }
                                    self.start_check();
                                    ui.close();
                                }
                            }
                            {
                                let vmaf_ok = self.vmaf_available;
                                let disabled_hint = if !vmaf_ok {
                                    "ffmpeg has no libvmaf filter — install a full build (e.g. gyan.dev full)"
                                } else {
                                    "Wait for the current job to finish"
                                };
                                let multi = self.is_selected(side, &name) && self.selected.len() > 1;
                                let vmaf_label = "VMAF selection (pair)";
                                let revmaf_label = "Re-VMAF selection (pair)";
                                if ui
                                    .add_enabled(
                                        !self.busy && vmaf_ok,
                                        egui::Button::new(vmaf_label),
                                    )
                                    .on_hover_text(
                                        "libvmaf for this selection (skips already-scored pairs)",
                                    )
                                    .on_disabled_hover_text(disabled_hint)
                                    .clicked()
                                {
                                    if !self.is_selected(side, &name) {
                                        self.select_file(side, name.clone());
                                        self.start_vmaf_for_name(side, &name, false);
                                    } else if multi {
                                        self.start_vmaf_selection(false);
                                    } else {
                                        self.start_vmaf_for_name(side, &name, false);
                                    }
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !self.busy && vmaf_ok,
                                        egui::Button::new(revmaf_label),
                                    )
                                    .on_hover_text(
                                        "Force libvmaf again; deletes .vmaf.json and re-scores",
                                    )
                                    .on_disabled_hover_text(disabled_hint)
                                    .clicked()
                                {
                                    if !self.is_selected(side, &name) {
                                        self.select_file(side, name.clone());
                                        self.start_vmaf_for_name(side, &name, true);
                                    } else if multi {
                                        self.start_vmaf_selection(true);
                                    } else {
                                        self.start_vmaf_for_name(side, &name, true);
                                    }
                                    ui.close();
                                }
                            }
                            if ui.button("Open in player").clicked() {
                                self.select_file(side, name.clone());
                                if let Err(e) = open_path_in_os(path) {
                                    self.alert_error("Open", format!("open failed: {e}"));
                                }
                                ui.close();
                            }
                            {
                                let multi_reveal = self.is_selected(side, &name)
                                    && self.selected.len() > 1;
                                let reveal_label = if multi_reveal {
                                    format!("Reveal {} in file browser", self.selected.len())
                                } else {
                                    "Reveal in file browser".into()
                                };
                                if ui
                                    .button(reveal_label)
                                    .on_hover_text(
                                        "Select in Explorer / Finder. Multi-select reveals every selected file in the same folder.",
                                    )
                                    .clicked()
                                {
                                    if let Err(e) =
                                        self.reveal_active_selection(side, &name, path)
                                    {
                                        self.alert_error("Reveal", format!("reveal failed: {e}"));
                                    }
                                    ui.close();
                                }
                            }
                            let rename_label = if self.is_selected(side, &name)
                                && self.selected.len() > 1
                            {
                                format!("Rename {} selected", self.selected.len())
                            } else {
                                "Rename".into()
                            };
                            if ui
                                .add_enabled(!self.busy, egui::Button::new(rename_label))
                                .on_hover_text(
                                    "F2 — Enter renames (multi → stem (n).ext); Alt+Enter applies the edit to all selected",
                                )
                                .clicked()
                            {
                                if !self.is_selected(side, &name) {
                                    self.select_file(side, name.clone());
                                } else {
                                    self.set_primary(side, name.clone());
                                }
                                self.begin_rename_active();
                                ui.close();
                            }
                            let del_label = if self.is_selected(side, &name)
                                && self.selected.len() > 1
                            {
                                format!("Delete {} selected", self.selected.len())
                            } else {
                                "Delete".into()
                            };
                            if ui
                                .add_enabled(!self.busy, egui::Button::new(del_label))
                                .clicked()
                            {
                                if !self.is_selected(side, &name) {
                                    self.select_file(side, name.clone());
                                }
                                self.delete_active();
                                ui.close();
                            }
                        });
                    }
                    let rest = n.saturating_sub(last);
                    if rest > 0 {
                        let rest_h = rest as f32 * row_h + rest.saturating_sub(1) as f32 * spacing_y;
                        ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), rest_h),
                            egui::Sense::hover(),
                        );
                    }
                    // Keyboard nav asks once; snap only if the selected row is off-screen.
                    if self.scroll_sel_into_view
                        && self.active.as_ref().is_some_and(|(s, _)| *s == side)
                    {
                        let active_name = self.active.as_ref().map(|(_, n)| n.clone()).unwrap_or_default();
                        if let Some(idx) = files.iter().position(|p| {
                            p.file_name().is_some_and(|n| n.to_string_lossy() == active_name)
                        }) {
                            let y = content_top + idx as f32 * stride;
                            let row = egui::Rect::from_min_size(
                                egui::pos2(clip.left(), y),
                                egui::vec2(clip.width(), row_h),
                            );
                            let on_screen = clip.y_range().contains(row.top())
                                && clip.y_range().contains(row.bottom());
                            if !on_screen {
                                ui.scroll_to_rect_animation(
                                    row,
                                    Some(egui::Align::Center),
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            self.scroll_sel_into_view = false;
                        }
                    }
                }
                // Trailing blank absorbs presses for marquee / clear.
                let fill = ui.available_size().max(egui::vec2(1.0, 24.0));
                let blank = ui.allocate_response(fill, egui::Sense::click_and_drag());

                // Clip to the visible viewport: scrolled content's min_rect extends over Targets, so a maxrate click would otherwise count as empty-list space and clear the selection.
                let list_rect = ui.min_rect().union(blank.rect).intersect(ui.clip_rect());
                let (pressed, down, released, additive, pointer) = ui.ctx().input(|i| {
                    (
                        i.pointer.primary_pressed(),
                        i.pointer.primary_down(),
                        i.pointer.primary_released(),
                        i.modifiers.command,
                        i.pointer.interact_pos(),
                    )
                });

                // Begin marquee on primary press inside this list only.
                if pressed {
                    if let Some(pos) = pointer.filter(|p| list_rect.contains(*p)) {
                        let on_row = row_rects.iter().any(|(_, r)| r.contains(pos));
                        let baseline = if additive {
                            self.selected.clone()
                        } else {
                            HashSet::new()
                        };
                        self.box_select = Some(BoxSelect {
                            side,
                            list_id: id_salt.to_string(),
                            origin: pos,
                            current: pos,
                            additive,
                            baseline,
                            active: false,
                            started_on_row: on_row,
                        });
                    }
                }

                // Only the list that started the drag may update/finish it (Test1/Test2 share Output).
                let owns_marquee = self
                    .box_select
                    .as_ref()
                    .is_some_and(|b| b.side == side && b.list_id == id_salt);

                let mut marquee_consumed = false;
                if owns_marquee {
                    if down {
                        if let Some(pos) = pointer {
                            if let Some(box_sel) = self.box_select.as_mut() {
                                box_sel.current = pos;
                                if !box_sel.active
                                    && (box_sel.current - box_sel.origin).length()
                                        >= BOX_SELECT_SLOP
                                {
                                    box_sel.active = true;
                                }
                            }
                        }
                    }
                    let active = self.box_select.as_ref().is_some_and(|b| b.active);
                    if active {
                        marquee_consumed = true;
                        let (origin, current, additive, baseline) = {
                            let b = self.box_select.as_ref().unwrap();
                            (b.origin, b.current, b.additive, b.baseline.clone())
                        };
                        let rect =
                            egui::Rect::from_two_pos(origin, current).intersect(list_rect);
                        let fill_c = egui::Color32::from_rgba_unmultiplied(90, 160, 230, 45);
                        let stroke =
                            egui::Stroke::new(1.0, egui::Color32::from_rgb(90, 160, 230));
                        ui.painter().rect_filled(rect, 0.0, fill_c);
                        ui.painter().rect_stroke(
                            rect,
                            0.0,
                            stroke,
                            egui::StrokeKind::Outside,
                        );

                        let mut hits: HashSet<String> = if additive {
                            baseline.clone()
                        } else {
                            HashSet::new()
                        };
                        for (name, row) in &row_rects {
                            if rect.intersects(*row) {
                                hits.insert(name.clone());
                            }
                        }
                        let anchor = baseline.iter().next().cloned().or_else(|| {
                            row_rects
                                .iter()
                                .find(|(_, r)| rect.intersects(*r))
                                .map(|(n, _)| n.clone())
                        });
                        self.select_set(side, hits, anchor);
                    }

                    if released {
                        if let Some(box_sel) = self.box_select.take() {
                            if box_sel.active {
                                marquee_consumed = true;
                            } else if !box_sel.started_on_row {
                                // Click empty space without dragging — clear (unless Ctrl).
                                if !box_sel.additive {
                                    self.clear_active();
                                }
                                marquee_consumed = true;
                            }
                        }
                    }
                }

                if !marquee_consumed {
                    if let Some((name, path)) = pending_dbl {
                        self.select_file(side, name);
                        if let Err(e) = open_path_in_os(&path) {
                            self.alert_error("Open", format!("open failed: {e}"));
                        }
                    } else if let Some((name, shift, ctrl)) = pending_click {
                        if shift {
                            self.select_range(side, name);
                        } else if ctrl {
                            self.select_toggle(side, name);
                        } else {
                            self.select_file(side, name);
                        }
                    }
                }

                // PgUp/PgDn step ≈ one viewport of rows (overlap by one).
                if self.active.as_ref().is_some_and(|(s, _)| *s == side) {
                    let clip_h = ui.clip_rect().height();
                    let row_h = ui.spacing().interact_size.y.max(1.0);
                    let visible = (clip_h / row_h).floor() as usize;
                    self.folder_page_rows = visible.saturating_sub(1).max(1);
                }
            });
    }


    fn ui_center(&mut self, ui: &mut egui::Ui) {
        // Bottom-up: action stack hugs a fixed gap above the log; preview fills whatever remains.
        // (Central panel already ends at the log / progress strip, so this tracks log height for free.)
        const GAP_ABOVE_LOG: f32 = 8.0;
        let full = ui.available_size();
        ui.allocate_ui_with_layout(
            full,
            egui::Layout::bottom_up(egui::Align::Center),
            |ui| {
                ui.add_space(GAP_ABOVE_LOG);
                // Fixed-height status slot so busy/idle doesn't shove the button stack.
                ui.allocate_ui_with_layout(
                    egui::vec2(140.0, 18.0),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.set_min_height(18.0);
                        if self.busy && self.encode_progress.is_none() {
                            let label = match self.job {
                                Some(JobKind::Encode) => "Encoding…",
                                Some(JobKind::Check) => "Checking…",
                                Some(JobKind::Vmaf) => "VMAF…",
                                Some(JobKind::FarmSubmit) => "Submitting…",
                                None => "Busy…",
                            };
                            ui.label(label);
                        }
                    },
                );
                ui.add_space(6.0);
                {
                    let vmaf_ok = self.vmaf_available;
                    let disabled_hint = if !vmaf_ok {
                        "ffmpeg has no libvmaf filter — install a full build (e.g. gyan.dev full)"
                    } else {
                        "Wait for the current job to finish"
                    };
                    let vmaf = ui
                        .add_enabled(
                            !self.busy && vmaf_ok,
                            egui::Button::new("VMAF").min_size(egui::vec2(120.0, 28.0)),
                        )
                        .on_hover_text(
                            "libvmaf for the current selection, or all outputs when none selected (skips already-scored). Right-click a file → VMAF / Re-VMAF selection (pair); right-click this button to farm-VMAF unscored finals. Esc cancels.",
                        )
                        .on_disabled_hover_text(disabled_hint);
                    if vmaf.clicked() {
                        self.start_vmaf_selection(false);
                    }
                    if vmaf.secondary_clicked() {
                        self.submit_farm_vmaf_batch();
                    }
                }
                ui.add_space(6.0);
                let check = ui
                    .add_enabled(
                        !self.busy,
                        egui::Button::new("Check").min_size(egui::vec2(120.0, 28.0)),
                    )
                    .on_hover_text(
                        "Integrity for the current selection (paired stems, including chunks), or all files when none selected. Right-click a file → Check selection (pair).",
                    );
                if check.clicked() {
                    self.start_check();
                }
                ui.add_space(6.0);
                {
                    // Fixed-size row so bottom_up centering doesn't overlap Check / Encode.
                    // Width matches Encode all (140): Flamenco 108 + gap 4 + logo 28.
                    const ROW: egui::Vec2 = egui::vec2(140.0, 28.0);
                    let farm_ok = !self.prefs.flamenco_manager_url.trim().is_empty();
                    let n = self.farm_jobs.len();
                    let tex = self.ensure_farm_logo(ui.ctx());
                    ui.allocate_ui_with_layout(
                        ROW,
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_size(ROW);
                            ui.set_max_size(ROW);
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let farm = ui
                                .add_enabled(
                                    farm_ok,
                                    egui::Button::new("Flamenco")
                                        .min_size(egui::vec2(108.0, 28.0)),
                                )
                                .on_hover_text(
                                    "Open Flamenco sender for the Input selection, or every input when none are selected. Settings → Files: Find Manager, Deploy JS, Probe Farm.",
                                )
                                .on_disabled_hover_text(
                                    "Set Flamenco Manager URL (or Find) in Settings → Files",
                                );
                            if farm.clicked() {
                                self.open_flamenco_submit(None);
                            }
                            let resp = farm_logo_button(ui, farm_ok, tex.as_ref(), n)
                                .on_hover_text(
                                    "Farm panel (this session): status + Manager log tail. Closing it does not cancel jobs.",
                                )
                                .on_disabled_hover_text(
                                    "Set Flamenco Manager URL (or Find) in Settings → Files",
                                );
                            if resp.clicked() {
                                if self.farm_panel_open {
                                    self.farm_panel_open = false;
                                } else {
                                    self.open_farm_panel();
                                    self.farm_force_poll = true;
                                }
                            }
                        },
                    );
                }
                ui.add_space(6.0);
                let encode = ui
                    .add_enabled(
                        !self.busy,
                        egui::Button::new("Encode all").min_size(egui::vec2(140.0, 36.0)),
                    )
                    .on_hover_text(
                        "Encode every file in the input folder (F12). Right-click a file to encode only that one or the current selection.",
                    );
                if encode.clicked() {
                    self.start_encode(None);
                }
                ui.add_space(10.0);
                if ui
                    .add_sized(
                        [40.0, 40.0],
                        egui::Button::new(egui::RichText::new("\u{2699}").size(22.0)),
                    )
                    .on_hover_text("Settings")
                    .clicked()
                {
                    self.show_settings = true;
                    self.settings_raise = true;
                }
                // Above the cog (bottom_up: later = higher): Shutter-style encode/VMAF pause.
                ui.add_space(6.0);
                {
                    let was = self.prefs.work_during_inactivity;
                    let resp = ui
                        .checkbox(
                            &mut self.prefs.work_during_inactivity,
                            "Work during inactivity",
                        )
                        .on_hover_text(
                            "Pause encode/VMAF ffmpeg when you use the mouse or keyboard; resume after 1 s idle.",
                        );
                    if resp.changed() {
                        let _ = prefs::save(&self.prefs);
                        if was && !self.prefs.work_during_inactivity {
                            self.resume_ffmpeg_if_suspended();
                        }
                    }
                }
                ui.add_space(8.0);

                // Remaining height is the preview band (above the action stack).
                let preview_h = ui.available_height().max(48.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), preview_h),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("center_preview")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add_space(8.0);
                                self.ui_preview(ui);
                            });
                    },
                );
            },
        );
    }

    /// Dual encode/VMAF/farm-submit bars sit in their own bottom panel (above the log), so the log strip never clips them.
    fn ui_progress_panel(&mut self, ui: &mut egui::Ui) {
        let Some(prog) = self.encode_progress.as_ref() else {
            return;
        };
        let is_vmaf = matches!(self.job, Some(JobKind::Vmaf));
        let is_farm = matches!(self.job, Some(JobKind::FarmSubmit));
        let file_caption = if prog.file_name.is_empty() {
            if is_vmaf {
                "Current pair".into()
            } else if is_farm {
                "Submitting…".into()
            } else {
                "Current".into()
            }
        } else if is_farm {
            format!(
                "Submitting {} ({}/{})",
                prog.file_name, prog.file_index, prog.file_total
            )
        } else {
            format!(
                "{} ({}/{})",
                prog.file_name, prog.file_index, prog.file_total
            )
        };
        let file_frac = prog.file_frac();
        let file_label = prog.file_label();
        let batch_frac = prog.batch_frac();
        let batch_label = prog.batch_label();
        let batch_caption = if is_vmaf {
            format!(
                "All pairs ({} file{})",
                prog.total_files,
                if prog.total_files == 1 { "" } else { "s" }
            )
        } else if is_farm {
            format!(
                "All jobs ({} file{})",
                prog.total_files,
                if prog.total_files == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "All tasks ({} file{})",
                prog.total_files,
                if prog.total_files == 1 { "" } else { "s" }
            )
        };

        let paused = self.ffmpeg_suspended;
        egui::Panel::bottom("encode_progress")
            .exact_size(if paused { 94.0 } else { 78.0 })
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    if paused {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 160, 60),
                            "Paused — resumes after 1 s idle",
                        );
                    }
                    let bar_w = (ui.available_width() - 24.0).clamp(160.0, 640.0);
                    ui.label(egui::RichText::new(file_caption).small());
                    Self::progress_bar_with_center_label(ui, bar_w, file_frac, &file_label);
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new(batch_caption).small());
                    Self::progress_bar_with_center_label(ui, bar_w, batch_frac, &batch_label);
                });
            });
    }

    /// Progress fill with Rufus-style centered `elapsed / ~remaining` text.
    fn progress_bar_with_center_label(ui: &mut egui::Ui, width: f32, frac: f32, label: &str) {
        let height = 22.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        let visuals = ui.style().visuals.clone();
        let rounding = 3.0;
        ui.painter()
            .rect_filled(rect, rounding, visuals.extreme_bg_color);
        let fill_w = (rect.width() * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { 2.0 } else { 0.0 });
        if fill_w > 0.0 {
            let mut fill = rect;
            fill.set_width(fill_w);
            ui.painter()
                .rect_filled(fill, rounding, visuals.selection.bg_fill);
        }
        ui.painter().rect_stroke(
            rect,
            rounding,
            visuals.widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        // Centered elapsed / ETA — pick contrast against the bar mid-point.
        let mid_x = rect.center().x;
        let filled_to = rect.left() + fill_w;
        let on_fill = mid_x <= filled_to;
        let color = if on_fill {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(13.0),
            color,
        );
    }

    fn ui_preview(&mut self, ui: &mut egui::Ui) {
        let Some((side, name)) = self.active.clone() else {
            ui.label(egui::RichText::new("Select a file").weak());
            return;
        };
        let key = Self::preview_key(side, &name);
        let Some(entry) = self.preview_cache.get(&key) else {
            let max_w = ui.available_width().max(1.0);
            let scale = (max_w / THUMB_W as f32).min(1.0);
            let size = egui::vec2(THUMB_W as f32 * scale, THUMB_H as f32 * scale);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            egui::Spinner::new().size(28.0).paint_at(ui, rect);
            ui.ctx().request_repaint();
            return;
        };
        // During encode, prefer the live out-time frame over the static mid-clip thumb.
        let live_tex = self.encode_progress.as_ref().and_then(|p| {
            if p.file_name == name {
                p.live_texture.as_ref()
            } else {
                None
            }
        });
        let tex = live_tex.or(entry.texture.as_ref());
        // Checker under transparent pixels; panel bg alone reads as solid black.
        let has_alpha = entry
            .summary
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .is_some_and(|s| s.has_alpha);
        // Thumb still in flight (not a failed grab).
        let thumb_pending = tex.is_none()
            && match &entry.thumb {
                Some(Err(_)) => false,
                Some(Ok(_)) => entry.texture.is_none(), // texture hydrate on next poll
                None => entry.pending || self.cache_rx.is_some(),
            };
        if let Some(tex) = tex {
            // Fit inside the center column; never spill into side panes.
            let max_w = ui.available_width().max(1.0);
            let tex_size = tex.size_vec2();
            let scale = (max_w / tex_size.x).min(1.0);
            let size = egui::vec2(tex_size.x * scale, tex_size.y * scale);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            if has_alpha {
                paint_alpha_checkerboard(ui, rect);
            }
            egui::Image::new((tex.id(), size))
                .maintain_aspect_ratio(true)
                .paint_at(ui, rect);
        } else if thumb_pending {
            // Reserve the normal thumb footprint so meta doesn't jump when the frame lands.
            let max_w = ui.available_width().max(1.0);
            let scale = (max_w / THUMB_W as f32).min(1.0);
            let size = egui::vec2(THUMB_W as f32 * scale, THUMB_H as f32 * scale);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            egui::Spinner::new().size(28.0).paint_at(ui, rect);
            ui.ctx().request_repaint();
        }
        if let Some(Err(e)) = &entry.thumb {
            // Never paint raw multi‑k‑line ffmpeg dumps into egui (freezes the window).
            let shown = truncate_cli_err(e, 400);
            let truncated = shown.contains("… (stderr truncated)") || e.len() > 400;
            // Wrap inside the center column, do not grow the layout to the error string.
            ui.set_max_width(ui.available_width());
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("thumb: {shown}"))
                            .color(egui::Color32::from_rgb(200, 100, 80)),
                    )
                    .wrap(),
                );
                if truncated
                    && ui
                        .small_button("Copy")
                        .on_hover_text("Copy full ffmpeg stderr")
                        .clicked()
                {
                    ui.ctx().copy_text(e.clone());
                }
            });
        }
        let bitrates_ready = entry.bitrates_ready;
        // Hide score unless the live pair still exists with a matching score on both sides.
        let vmaf_score = self.live_vmaf_score(side, &name);
        // Output meta: ↓/% green or ↑/% red vs same-stem input when both sizes are known.
        let size_vs_input = if side == FileSide::Output {
            self.counterpart_name(side, &name).and_then(|in_name| {
                let in_key = Self::preview_key(FileSide::Input, &in_name);
                let in_bytes = self.preview_cache.get(&in_key).and_then(|e| {
                    if e.file_size > 0 {
                        Some(e.file_size)
                    } else {
                        e.summary
                            .as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .map(|s| s.file_size_bytes)
                            .filter(|&b| b > 0)
                    }
                })?;
                let out_bytes = entry
                    .summary
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|s| s.file_size_bytes)
                    .filter(|&b| b > 0)
                    .or_else(|| (entry.file_size > 0).then_some(entry.file_size))?;
                size_delta(in_bytes, out_bytes)
            })
        } else {
            None
        };
        match &entry.summary {
            Some(Ok(s)) => {
                ui.add_space(8.0);
                Self::ui_meta_table(ui, s, bitrates_ready, size_vs_input, vmaf_score);
            }
            Some(Err(e)) => {
                // Wrap to the center column width (min/thumb allotment), never widen the column.
                ui.set_max_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(truncate_cli_err(e, 400))
                            .color(egui::Color32::from_rgb(200, 100, 80)),
                    )
                    .wrap(),
                );
            }
            None => {}
        }
    }

    fn ui_meta_table(
        ui: &mut egui::Ui,
        s: &MediaSummary,
        bitrates_ready: bool,
        size_vs_input: Option<SizeDelta>,
        vmaf_score: Option<f64>,
    ) {
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        let timing = match s.timing {
            FrameTiming::Cfr => "CFR",
            FrameTiming::Vfr => "VFR",
            FrameTiming::Unknown => "—",
        };
        let fps = if s.fps > 0.0 {
            if (s.fps - s.fps.round()).abs() < 0.05 {
                format!("{}", s.fps.round() as u32)
            } else {
                format!("{:.2}", s.fps)
            }
        } else {
            "—".into()
        };
        let res = if s.width > 0 && s.height > 0 {
            format!("{}×{} @ {fps} {timing}", s.width, s.height)
        } else {
            "—".into()
        };
        let codec_a = match &s.audio_profile {
            Some(p) => format!("{} ({p})", s.audio_codec),
            None => s.audio_codec.clone(),
        };
        let layout = if s.audio_sample_rate > 0 {
            format!(
                "{} · {} kHz",
                s.audio_layout,
                s.audio_sample_rate as f64 / 1000.0
            )
        } else {
            s.audio_layout.clone()
        };

        let row = |ui: &mut egui::Ui, label: &str, value: &str| {
            ui.label(egui::RichText::new(label).weak().small());
            ui.monospace(value);
            ui.end_row();
        };

        egui::Grid::new("meta_table")
            .num_columns(2)
            .spacing([10.0, 3.0])
            .min_col_width(72.0)
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Video").strong());
                ui.label("");
                ui.end_row();
                ui.label(egui::RichText::new("Codec").weak().small());
                ui.horizontal(|ui| {
                    codec_chip(ui, &codec_tag(s));
                    if s.has_alpha {
                        alpha_chip(ui);
                    }
                    if let Some(c) = pix_fmt_chip_tag(&s.pix_fmt) {
                        pix_fmt_chip(ui, &c);
                    }
                    if bitrates_ready {
                        if let Some(r) = rate_mode_chip_tag(
                            s.avg_video_kbps,
                            s.peak_video_kbps,
                            s.duration_s,
                        ) {
                            rate_mode_chip(ui, r);
                        }
                    }
                    if let Some(p) = &s.video_profile {
                        ui.monospace(format!("({p})"));
                    }
                });
                ui.end_row();
                row(ui, "Container", &s.container.to_ascii_uppercase());
                row(ui, "Res", &res);
                ui.label(egui::RichText::new("Size").weak().small());
                ui.horizontal(|ui| {
                    ui.monospace(format_bytes(s.file_size_bytes));
                    if let Some(d) = size_vs_input {
                        Self::ui_size_delta_labels(ui, d, false);
                    }
                });
                ui.end_row();
                row(
                    ui,
                    "Peakrate",
                    &if bitrates_ready {
                        format!("{} kbps", s.peak_video_kbps)
                    } else {
                        "…".into()
                    },
                );
                row(
                    ui,
                    "Avg rate",
                    &if !bitrates_ready {
                        "…".into()
                    } else if s.avg_video_kbps > 0 {
                        format!("{} kbps", s.avg_video_kbps)
                    } else {
                        "—".into()
                    },
                );
                row(ui, "Length", &format_length(s.duration_s));
                row(ui, "mtime", &format_mtime(s.mtime_unix));
                row(
                    ui,
                    "Encoder",
                    s.encoder.as_deref().unwrap_or("—"),
                );
                // Skip when Encoder already names OBS Studio; tags row would only repeat that.
                let encoder_names_obs = s
                    .encoder
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains("obs studio"));
                if !encoder_names_obs {
                    row(ui, "OBS tags", yes_no(s.from_obs));
                }
                row(
                    ui,
                    "OBS chapt",
                    &if s.has_obs_chapters {
                        format!("yes ({})", s.chapter_count)
                    } else {
                        "no".into()
                    },
                );
                row(
                    ui,
                    "VMAF",
                    &match vmaf_score {
                        Some(v) => format!("{v:.4}"),
                        None => "—".into(),
                    },
                );

                // Blank row between sections (no add_space — illegal inside Grid).
                ui.label("");
                ui.label("");
                ui.end_row();

                ui.label(egui::RichText::new("Audio").strong());
                ui.label("");
                ui.end_row();
                row(ui, "Codec", &codec_a);
                if s.audio_track_count > 0 {
                    row(ui, "Tracks", &s.audio_track_count.to_string());
                }
                row(ui, "Layout", &layout);
                row(
                    ui,
                    "Peakrate",
                    &if bitrates_ready {
                        format!("{} kbps", s.peak_audio_kbps)
                    } else {
                        "…".into()
                    },
                );
            });
    }

    /// Center is thumb-width when a src is active, otherwise minimum; sides split the rest.
    fn column_widths(&self, viewport_w: f32) -> (f32, f32, f32, f32) {
        let sep = 8.0;
        let center = if self.active.is_some() {
            THUMB_W as f32
        } else {
            CENTER_MIN_W
        };
        let rem = (viewport_w - center - sep).max(0.0);
        let side = (rem / 2.0).max(SIDE_MIN_W);
        let content = side * 2.0 + center + sep;
        (side, center, side, content)
    }

    /// Second OS window (Adobe-style left tabs). Immediate viewport so panes can mutate prefs live.
    fn ui_settings(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let vp_id = settings_viewport_id();
        let raise = self.settings_raise;
        if raise {
            self.settings_raise = false;
        }
        let mut builder = egui::ViewportBuilder::default()
            .with_title("GigaMux Settings")
            .with_inner_size(SETTINGS_INNER_SIZE)
            .with_min_inner_size([480.0, 360.0]);
        // Position on the builder for this frame so create/show isn't at OS default first.
        if raise {
            if let Some(pos) = centered_on_parent(ctx, SETTINGS_INNER_SIZE) {
                builder = builder.with_position(pos);
            }
        }
        let mut close = false;
        ctx.show_viewport_immediate(vp_id, builder, |ui, _class| {
                // Esc or title-bar X dismisses and persists.
                if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested())
                {
                    close = true;
                }
                egui::Panel::bottom("settings_bottom")
                    .resizable(false)
                    .show_separator_line(true)
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                close = true;
                            }
                        });
                    });
                egui::Panel::left("settings_tabs")
                    .exact_size(140.0)
                    .resizable(false)
                    .show_separator_line(true)
                    .show(ui, |ui| {
                        ui.add_space(8.0);
                        ui.selectable_value(&mut self.settings_tab, SettingsTab::Encode, "Encode");
                        ui.selectable_value(&mut self.settings_tab, SettingsTab::Files, "Files");
                    });
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.add_space(6.0);
                    match self.settings_tab {
                        SettingsTab::Encode => self.ui_settings_encode(ui),
                        SettingsTab::Files => self.ui_settings_files(ui),
                    }
                });
            },
        );
        if raise {
            ctx.send_viewport_cmd_to(vp_id, egui::ViewportCommand::Focus);
        }
        if close {
            self.commit_all_slot_edits();
            let _ = prefs::save(&self.prefs);
            self.show_settings = false;
        }
    }

    /// Encode tab: hardware, GPU, maxrate (active test slots when test mode).
    /// CQ is prefs-only (advanced); not shown here.
    fn ui_settings_encode(&mut self, ui: &mut egui::Ui) {
        if self.prefs.test_mode {
            let batches: Vec<TestBatch> = self.prefs.active_batches().to_vec();
            let multi = batches.len() > 2;
            egui::ScrollArea::vertical()
                .id_salt("settings_test_slots_scroll")
                .auto_shrink([false, false])
                .max_height(ui.available_height() * 0.55)
                .show(ui, |ui| {
                    for (i, batch) in batches.iter().enumerate() {
                        let default_open = !multi || i == 0;
                        let id = egui::Id::unique(("gigamux_settings_test_slot", batch.index() as u8));
                        let state = egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            id,
                            default_open,
                        );
                        let (toggle, _, _) = state
                            .show_header(ui, |ui| {
                                ui.strong(batch.label()).on_hover_text(
                                    "Shift+click caret: expand/collapse all target slots",
                                );
                            })
                            .body(|ui| {
                                self.ui_slot_targets(ui, *batch, batch.label());
                            });
                        if toggle.clicked() && ui.input(|i| i.modifiers.shift) {
                            let open = egui::collapsing_header::CollapsingState::load(ui.ctx(), id)
                                .map(|s| s.is_open())
                                .unwrap_or(true);
                            for b in &batches {
                                set_collapsing_open(
                                    ui.ctx(),
                                    egui::Id::unique((
                                        "gigamux_settings_test_slot",
                                        b.index() as u8,
                                    )),
                                    open,
                                );
                            }
                            ui.ctx().request_repaint();
                        }
                    }
                });
        } else {
            self.ui_slot_targets(ui, TestBatch::One, "Targets");
        }
        ui.add_space(8.0);
        // Detected encoders summary (GPU pick lives on each Targets row when multi-GPU).
        ui.horizontal(|ui| {
            let detected = {
                let mut parts = Vec::new();
                for d in &self.hw.nvenc {
                    parts.push(d.ui_label());
                }
                if let Some(q) = &self.hw.qsv {
                    parts.push(q.label.clone());
                }
                if parts.is_empty() {
                    "none (CPU only)".into()
                } else {
                    parts.join(" · ")
                }
            };
            ui.label(egui::RichText::new(format!("Detected: {detected}")).weak().small());
            if ui
                .small_button("Refresh")
                .on_hover_text("Re-probe NVENC / QSV (not cached to disk)")
                .clicked()
            {
                self.refresh_hw_probe("manual");
                self.vmaf_available = libvmaf_available();
                let _ = prefs::save(&self.prefs);
            }
        });
        if let Some(w) = &self.gpu_warn {
            ui.colored_label(egui::Color32::from_rgb(200, 140, 40), w.clone());
        }
        if ui
            .checkbox(
                &mut self.prefs.write_encoder_metadata,
                "Write encoder metadata",
            )
            .on_hover_text(
                "Stamp GigaMux (version[+git SHA]), GigaMux_encoder, and GigaMux_hw into output files. Farm adds GigaMux[flam] / GigaMux_farm.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
    }

    /// Files tab: metadata + delete confirms.
    fn ui_settings_files(&mut self, ui: &mut egui::Ui) {
        // Keep content above the Close bar as Flamenco prefs grow.
        egui::ScrollArea::vertical()
            .id_salt("settings_files_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.ui_settings_files_body(ui);
            });
    }

    fn ui_settings_files_body(&mut self, ui: &mut egui::Ui) {
        if ui
            .checkbox(
                &mut self.prefs.preserve_obs_metadata,
                "Preserve OBS metadata",
            )
            .on_hover_text(
                "Keep creation time / chapters / tags from OBS Hybrid MP4 across re-encode",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(
                &mut self.prefs.preserve_mtime,
                "Preserve source mtime on deliver",
            )
            .on_hover_text(
                "Copy the input file’s modification time onto the final deliver after a successful encode (local and farm)",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(
                &mut self.prefs.write_encoder_metadata,
                "Write encoder metadata",
            )
            .on_hover_text(
                "Stamp GigaMux (version[+git SHA]), GigaMux_encoder, and GigaMux_hw into outputs (also on Settings → Encode). Farm adds GigaMux[flam].",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(
                &mut self.prefs.warn_recycle_delete,
                "Warn before Recycle Bin",
            )
            .on_hover_text(
                "Confirm before moving a file to the Recycle Bin. Uncheck via the dialog’s “Don’t ask again.”",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(
                &mut self.prefs.warn_permanent_delete,
                "Warn before permanent delete",
            )
            .on_hover_text(
                "When Recycle Bin fails, confirm before permanently deleting. Uncheck via the dialog’s “Don’t ask again.”",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(&mut self.prefs.job_done_chime, "Chime when jobs finish")
            .on_hover_text(
                "Play a short system sound when an encode, VMAF, or check batch completes.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        #[cfg(any(windows, target_os = "linux"))]
        if ui
            .checkbox(&mut self.prefs.minimize_to_tray, "Minimize to system tray")
            .on_hover_text(
                "Minimizing hides GigaMux to the system tray; jobs keep running. Click the tray icon to restore, right-click to quit.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
            ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        }
        if ui
            .checkbox(
                &mut self.prefs.skip_chunk_preview_enrich,
                "Skip thumb/bitrate enrich for farm chunks",
            )
            .on_hover_text(
                "Default on: chip farm `.cNNNofMMM` leftovers from tags only (no peek/thumb I/O). Off = enrich chunks like delivers - Esc defers peeks while idle; F5 resumes.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
            // Pref flip: re-queue so chunks start/stop enrich without a full F5 wipe.
            self.start_preview_cache();
        }
        {
            let was = self.prefs.auto_vmaf_when_idle;
            let vmaf_ok = self.vmaf_available;
            let resp = ui
                .add_enabled_ui(vmaf_ok, |ui| {
                    ui.checkbox(
                        &mut self.prefs.auto_vmaf_when_idle,
                        "Auto VMAF when idle",
                    )
                })
                .inner
                .on_hover_text(
                    "On startup, after encode, or when enabled while idle: integrity-Check then VMAF unscored intact pairs. Retries every 5 min while work remains, else every 1 h.",
                )
                .on_disabled_hover_text(
                    "ffmpeg has no libvmaf filter — install a full build (e.g. gyan.dev full)",
                );
            if resp.changed() {
                let _ = prefs::save(&self.prefs);
                // Turning on while idle arms an immediate pass over current unscored outputs.
                if self.prefs.auto_vmaf_when_idle && !was && self.history_idle() {
                    self.schedule_auto_vmaf(Duration::ZERO);
                }
                if !self.prefs.auto_vmaf_when_idle {
                    self.clear_auto_vmaf_schedule();
                }
            }
        }
        if ui
            .checkbox(
                &mut self.prefs.purge_unused_vmaf_on_open,
                "Purge unused VMAF sidecars on open",
            )
            .on_hover_text(
                "At launch, delete orphan `{deliver}.vmaf.json` / part sidecars and mark remaining ones Hidden (Windows). Also offered when holding Alt at start.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        if ui
            .checkbox(
                &mut self.prefs.check_ignore_orphan_outputs,
                "Check: ignore outputs without inputs",
            )
            .on_hover_text(
                "Legacy pref — orphans are selected in the Check results window via category checkboxes.",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        ui.add_space(10.0);
        ui.label(egui::RichText::new("Flamenco").strong());
        ui.horizontal(|ui| {
            ui.label("Manager URL");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.prefs.flamenco_manager_url)
                        .desired_width(240.0)
                        .hint_text("http://127.0.0.1:8080"),
                )
                .changed()
            {
                let _ = prefs::save(&self.prefs);
            }
            if ui
                .button("Find")
                .on_hover_text(
                    "UPnP/SSDP discovery (same as Flamenco workers). Manager must have autodiscoverable enabled.",
                )
                .clicked()
            {
                match discover_manager(std::time::Duration::from_secs(4)) {
                    Ok(url) => {
                        self.prefs.flamenco_manager_url = url.trim_end_matches('/').to_string();
                        let _ = prefs::save(&self.prefs);
                        self.push_session(format!(
                            "Flamenco discovered Manager {}",
                            self.prefs.flamenco_manager_url
                        ));
                    }
                    Err(e) => self.alert_error("Flamenco", format!("Flamenco discover: {e}")),
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Manager install");
            ui.label(
                egui::RichText::new(if self.prefs.flamenco_scripts_dir.is_empty() {
                    "(not set)".into()
                } else {
                    // Prefer showing Manager root when scripts/ was stored.
                    let p = std::path::Path::new(&self.prefs.flamenco_scripts_dir);
                    if p.file_name().is_some_and(|n| n == "scripts") {
                        p.parent()
                            .map(|x| x.display().to_string())
                            .unwrap_or_else(|| self.prefs.flamenco_scripts_dir.clone())
                    } else {
                        self.prefs.flamenco_scripts_dir.clone()
                    }
                })
                .weak()
                .small(),
            );
        });
        ui.horizontal(|ui| {
            if ui
                .button("Deploy GigaMux…")
                .on_hover_text(
                    "Pick the Manager install folder (must contain flamenco-manager.yaml). Writes scripts/GigaMux.js plus tools/gigamux-check.exe and tools/gigamux-check (Linux). Jobs point check_exe at that shared tools path.",
                )
                .clicked()
            {
                if let Some(path) = self
                    .file_dialog()
                    .set_title("Flamenco Manager install folder")
                    .pick_folder()
                {
                    match deploy_gigamux_manager(&path) {
                        Ok(rep) => {
                            self.prefs.flamenco_scripts_dir = rep
                                .scripts_js
                                .parent()
                                .unwrap_or(rep.manager_dir.as_path())
                                .to_string_lossy()
                                .into_owned();
                            // Default helper path = Deployed tools/ (assumes Manager install is on shared storage).
                            self.prefs.flamenco_check_exe = normalize_check_exe_path(
                                &rep.manager_dir
                                    .join("tools")
                                    .join("gigamux-check")
                                    .to_string_lossy(),
                            );
                            let _ = prefs::save(&self.prefs);
                            self.push_session(format!(
                                "Flamenco deployed {} ; {} ; {} ; check_exe={}",
                                rep.scripts_js.display(),
                                rep.tools_win.display(),
                                rep.tools_linux.display(),
                                self.prefs.flamenco_check_exe
                            ));
                            self.show_alert(
                                "Flamenco deploy",
                                format!(
                                    "Wrote:\n• {}\n• {}\n• {}\n\nWorker check path set to:\n{}\n\nAssumes the Manager install is on shared storage. If not, set Worker check helper to a path workers can open.",
                                    rep.scripts_js.display(),
                                    rep.tools_win.display(),
                                    rep.tools_linux.display(),
                                    self.prefs.flamenco_check_exe
                                ),
                            );
                        }
                        Err(e) => self.alert_error("Flamenco", format!("Flamenco deploy: {e}")),
                    }
                }
            }
            let can_probe = !self.prefs.flamenco_manager_url.trim().is_empty()
                && !self.farm_probe_ui_busy();
            let probe_btn = ui
                .add_enabled(can_probe, egui::Button::new("Probe Farm"))
                .on_hover_text(
                    "Probe every non-offline worker (gm-… pin tags); when done: merge into prefs, open YAML recommendations, then delete output/gigamux-farm-probe. Right-click clears prefs inventory.",
                )
                .on_disabled_hover_text(if self.farm_probe_ui_busy() {
                    "Probe Farm already running"
                } else {
                    "Set Manager URL (or Find) first"
                });
            if probe_btn.clicked() {
                self.probe_flamenco_farm();
            }
            probe_btn.context_menu(|ui| {
                if ui
                    .button("Clear probe inventory")
                    .on_hover_text("Clear farm probe inventory in prefs (host reports + aggregates).")
                    .clicked()
                {
                    self.prefs.flamenco_farm_probe = FarmProbeInventory::default();
                    let _ = prefs::save(&self.prefs);
                    self.push_session("Flamenco farm probe inventory cleared");
                    ui.close();
                }
            });
            if ui
                .add_enabled(can_probe, egui::Button::new("Worker YAMLs…"))
                .on_hover_text(
                    "Re-open task_types recommendations from prefs host reports (export {worker}_flamenco-worker.yaml).",
                )
                .on_disabled_hover_text("Set Manager URL first")
                .clicked()
            {
                self.show_worker_yaml_from_probe();
            }
        });
        {
            let inv = &self.prefs.flamenco_farm_probe;
            let gens = if inv.nvenc_gens.is_empty() {
                "(none — Probe Farm)".into()
            } else {
                inv.nvenc_gens.join(", ")
            };
            ui.label(
                egui::RichText::new(format!(
                    "Farm probe: hosts={} gens={} qsv={} vmaf={}",
                    inv.hosts.len(),
                    gens,
                    inv.has_qsv,
                    inv.has_vmaf
                ))
                .small()
                .weak(),
            );
        }
        ui.horizontal(|ui| {
            ui.label("Worker check helper");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.prefs.flamenco_check_exe)
                        .desired_width(280.0)
                        .hint_text(r"Z:\Flamenco\tools\gigamux-check"),
                )
                .on_hover_text(
                    "Absolute path to gigamux-check that workers can open (shared storage). No .exe suffix. Deploy fills this from Manager tools/ when the Manager install is on shared storage; override if helpers live elsewhere.",
                )
                .changed()
            {
                self.prefs.flamenco_check_exe =
                    normalize_check_exe_path(&self.prefs.flamenco_check_exe);
                let _ = prefs::save(&self.prefs);
            }
            if ui
                .button("Browse…")
                .on_hover_text("Pick gigamux-check or gigamux-check.exe on shared storage.")
                .clicked()
            {
                if let Some(path) = self
                    .file_dialog()
                    .set_title("gigamux-check (worker-reachable)")
                    .add_filter("gigamux-check", &["exe", ""])
                    .pick_file()
                {
                    self.prefs.flamenco_check_exe =
                        normalize_check_exe_path(&path.to_string_lossy());
                    let _ = prefs::save(&self.prefs);
                }
            }
        });
        if ui
            .checkbox(
                &mut self.prefs.flamenco_nvenc_gen_isolation,
                "NVENC generation isolation (farm)",
            )
            .on_hover_text(
                "On: farm encode task types follow Targets gen pins (nvenc-turing, nvenc-ampere, etc.). Off: all NVENC uses coarse nvenc (useful when gens score alike).",
            )
            .changed()
        {
            let _ = prefs::save(&self.prefs);
        }
        // Wrap to the visible pane edge (clip_rect), not content min-width from wide TextEdits above.
        let wrap_w = ui.clip_rect().width().max(80.0);
        ui.allocate_ui_with_layout(
            egui::vec2(wrap_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(wrap_w);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Encode task types come from Output → Targets. After Probe Farm, export worker YAMLs; workers must not share one cwd/flamenco-worker.yaml.",
                        )
                        .small()
                        .weak(),
                    )
                    .wrap(),
                );
            },
        );
        ui.horizontal(|ui| {
            ui.label("Worker ffmpeg");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.prefs.flamenco_ffmpeg_exe)
                        .desired_width(280.0)
                        .hint_text("ffmpeg"),
                )
                .on_hover_text(
                    "Absolute path on workers, or leave empty for `ffmpeg` (PATH / Manager tools/).",
                )
                .changed()
            {
                let _ = prefs::save(&self.prefs);
            }
        });
        ui.horizontal(|ui| {
            ui.label("Shared path prefix");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.prefs.flamenco_twoway_local)
                        .desired_width(180.0)
                        .hint_text(r"Z:\  or  /mnt/shared"),
                )
                .on_hover_text(
                    "Must match the Manager two-way Windows/Linux value for shared storage (e.g. Z:\\ ↔ /mnt/shared). GigaMux braces argv paths to {var} because Flamenco cannot rewrite inside encode_argvs_json.",
                )
                .changed()
            {
                let _ = prefs::save(&self.prefs);
            }
            ui.label("var");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.prefs.flamenco_twoway_var)
                        .desired_width(160.0)
                        .hint_text("shared_storage_path"),
                )
                .on_hover_text("Flamenco two-way variable name (default shared_storage_path).")
                .changed()
            {
                let _ = prefs::save(&self.prefs);
            }
        });
    }

    /// Post-probe / Settings: recommended task_types + export `{worker}_flamenco-worker.yaml`.
    fn ui_worker_yaml_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.pending_worker_yaml.clone() else {
            return;
        };
        let mut dismiss = false;
        let mut do_export = false;
        let mut do_copy_list = false;
        egui::Window::new("Worker task_types")
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    "Manager cannot push task_types yet. Copy each YAML into that worker's working directory as flamenco-worker.yaml, then restart the Worker. Do not share one cwd/yaml across machines.",
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        CAPABILITY_TASK_TYPES
                            .iter()
                            .map(|(n, d)| format!("{n}: {d}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                    .small()
                    .weak(),
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .max_height(280.0)
                    .show(ui, |ui| {
                        if prompt.recommendations.is_empty() {
                            ui.label(egui::RichText::new("No matched workers yet.").weak());
                        }
                        for rec in &prompt.recommendations {
                            ui.label(egui::RichText::new(&rec.worker_name).strong());
                            ui.label(
                                egui::RichText::new(format!(
                                    "task_types: [{}]",
                                    rec.task_types.join(", ")
                                ))
                                .small(),
                            );
                            ui.add_space(4.0);
                        }
                        for host in &prompt.unmatched {
                            ui.label(
                                egui::RichText::new(format!(
                                    "unmatched host {host:?} (Manager worker name must match hostname)"
                                ))
                                .weak()
                                .small(),
                            );
                        }
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !prompt.recommendations.is_empty(),
                            egui::Button::new("Copy list"),
                        )
                        .on_hover_text(
                            "Clipboard: worker name, then comma-separated task_types (alternating lines).",
                        )
                        .clicked()
                    {
                        do_copy_list = true;
                    }
                    if ui
                        .add_enabled(
                            !prompt.recommendations.is_empty(),
                            egui::Button::new("Export YAMLs…"),
                        )
                        .on_hover_text(
                            "Pick a folder; writes {worker}_flamenco-worker.yaml for each recommendation.",
                        )
                        .clicked()
                    {
                        do_export = true;
                    }
                    if ui.button("Close").clicked() {
                        dismiss = true;
                    }
                });
            });
        if do_copy_list {
            let text = worker_task_types_plaintext(&prompt.recommendations);
            ctx.copy_text(text);
            self.push_session(format!(
                "Copied {} worker task_types list(s) to clipboard",
                prompt.recommendations.len()
            ));
        }
        if do_export {
            if let Some(dir) = self
                .file_dialog()
                .set_title("Export flamenco-worker YAML files")
                .pick_folder()
            {
                let url = self.prefs.flamenco_manager_url.clone();
                match export_worker_yamls(&dir, &url, &prompt.recommendations) {
                    Ok(paths) => {
                        self.push_session(format!(
                            "Exported {} worker YAML(s) to {}",
                            paths.len(),
                            dir.display()
                        ));
                        dismiss = true;
                    }
                    Err(e) => self.alert_error("Flamenco", format!("export worker YAMLs: {e}")),
                }
            }
        }
        if dismiss || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.pending_worker_yaml = None;
        }
    }

    /// Important-error modal (OK / Esc). Does not expand the log panel.
    fn ui_alert_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.pending_alert.clone() else {
            return;
        };
        let mut confirmed_ok = false;
        let mut dismiss = false;
        egui::Window::new(&prompt.title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(&prompt.message);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() {
                        confirmed_ok = true;
                        dismiss = true;
                    }
                    if ui.button("Open log").clicked() {
                        self.log_open = true;
                        self.log_show_session = true;
                        dismiss = true;
                    }
                });
            });
        // Esc (here or global handler): dismiss only — do not run after_ok.
        if dismiss || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            let after_ok = self
                .pending_alert
                .take()
                .map(|a| a.after_ok)
                .unwrap_or(AlertAfterOk::None);
            if confirmed_ok {
                match after_ok {
                    AlertAfterOk::None => {}
                    AlertAfterOk::OpenSettingsFiles => {
                        self.show_settings = true;
                        self.settings_tab = SettingsTab::Files;
                        self.settings_raise = true;
                    }
                }
            }
        }
    }

    /// Alt-at-launch: pick which prefs slices / logs to purge.
    fn ui_purge_prefs_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.pending_purge.clone() else {
            return;
        };
        let mut apply = false;
        let mut cancel = false;
        egui::Window::new("Purge on launch")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("Alt was held at launch. Choose what to reset:");
                ui.label(
                    egui::RichText::new("Click and drag across rows to paint on/off (Blender-style).")
                        .small()
                        .weak(),
                );
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Preferences").strong().small());
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.folders,
                    "Folders (input / output)",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.targets,
                    "Encode targets (codec / container)",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.hardware,
                    "Hardware / GPU",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.bitrate,
                    "Bitrate ceiling options",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.misc,
                    "OBS metadata + delete warnings",
                );
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Logs").strong().small());
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.session_log,
                    "Session log",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.file_logs,
                    "Per-file logs (this session)",
                );
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.job_logs,
                    "Job logs (encode + VMAF .log.gz)",
                );
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Output").strong().small());
                checkbox_paint_drag(
                    ui,
                    &mut prompt.checkbox_paint,
                    &mut prompt.unused_vmaf,
                    "Unused VMAF sidecars (deliver missing)",
                )
                .on_hover_text(
                    "Delete `{deliver}.vmaf.json` / `.vmaf.p*of*.json` in the output folder when the deliver file is gone.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let can = prompt.any_selected();
                    if ui
                        .add_enabled(can, egui::Button::new("Purge selected"))
                        .clicked()
                    {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if apply {
            self.apply_purge(&prompt);
            self.pending_purge = None;
        } else if cancel {
            self.pending_purge = None;
        } else {
            self.pending_purge = Some(prompt);
        }
    }

    /// Lines for the log view currently shown (session vs active file).
    fn visible_log_lines(&self) -> Vec<String> {
        let log_name = self.log_file_name();
        let showing_session = self.log_show_session || log_name.is_none();
        if showing_session {
            self.session_log.clone()
        } else if let Some(name) = log_name {
            self.file_logs.get(&name).cloned().unwrap_or_default()
        } else {
            self.session_log.clone()
        }
    }

    /// Clipboard text for the copy control: file log as-is; session log from latest `—— session start`.
    fn visible_log_text(&self) -> String {
        let log_name = self.log_file_name();
        let showing_session = self.log_show_session || log_name.is_none();
        if showing_session {
            let lines = &self.session_log;
            let start = lines
                .iter()
                .rposition(|l| l.starts_with("—— session start"))
                .unwrap_or(0);
            lines[start..].join("\n")
        } else {
            self.visible_log_lines().join("\n")
        }
    }

    fn ui_log_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("log_bar")
            .exact_size(if self.log_open { 220.0 } else { 28.0 })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let log_name = self.log_file_name();
                    let showing_session = self.log_show_session || log_name.is_none();
                    let title = if showing_session {
                        "Log — session".to_string()
                    } else if let Some(n) = &log_name {
                        format!("Log — {n}")
                    } else {
                        "Log".to_string()
                    };
                    ui.label(title);
                    if log_name.is_some() {
                        // Button names the view you switch *to*.
                        let label = if self.log_show_session {
                            "File log"
                        } else {
                            "Session log"
                        };
                        if ui
                            .small_button(label)
                            .on_hover_text("Toggle session log vs active file log")
                            .clicked()
                        {
                            self.log_show_session = !self.log_show_session;
                            self.log_open = true;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // ASCII caret — emoji triangles often missing from egui's default font.
                        let caret = if self.log_open { "v" } else { "^" };
                        if ui
                            .button(caret)
                            .on_hover_text(if self.log_open {
                                "Hide log (Ctrl+J)"
                            } else {
                                "Show log (Ctrl+J)"
                            })
                            .clicked()
                        {
                            self.log_open = !self.log_open;
                        }
                        // Two-squares copy control (painted — no emoji font required).
                        if copy_icon_button(ui)
                            .on_hover_text("Copy log to clipboard")
                            .clicked()
                        {
                            let text = self.visible_log_text();
                            ui.ctx().copy_text(text);
                        }
                    });
                });
                if !self.log_open {
                    return;
                }
                ui.separator();
                let lines = self.visible_log_lines();
                let showing_session = self.log_show_session || self.log_file_name().is_none();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if lines.is_empty() {
                            ui.label(egui::RichText::new("(no log yet)").weak());
                        } else {
                            // Read-only TextEdit: click-drag select, Ctrl+A, copy; keeps line colors via layouter.
                            let text = lines.join("\n");
                            let mut text_ref: &str = text.as_str();
                            let salt = if showing_session {
                                "session_log_text"
                            } else {
                                "file_log_text"
                            };
                            ui.add(
                                egui::TextEdit::multiline(&mut text_ref)
                                    .id_salt(salt)
                                    .desired_width(ui.available_width())
                                    .frame(egui::Frame::NONE)
                                    .margin(egui::Margin::ZERO)
                                    .layouter(&mut |ui, buf, wrap_width| {
                                        layout_log_text(ui, buf.as_str(), wrap_width)
                                    }),
                            );
                        }
                    });
            });
    }

    /// Load / cache the Flamenco mark texture once.
    fn ensure_farm_logo(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
        if self.farm_logo_tex.is_none() {
            if let Ok(img) = image::load_from_memory(FLAMENCO_LOGO_PNG) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.farm_logo_tex = Some(ctx.load_texture(
                    "flamenco_logo",
                    color,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        self.farm_logo_tex.clone()
    }

    /// Open Farm panel and center it on the main window once.
    fn open_farm_panel(&mut self) {
        self.farm_panel_open = true;
        self.farm_raise = true;
    }

    /// One-shot: center the main window on its current monitor (egui monitor_size).
    fn try_center_main_once(&mut self, ctx: &egui::Context) {
        if self.main_centered {
            return;
        }
        let Some(cmd) = egui::ViewportCommand::center_on_screen(ctx) else {
            return;
        };
        ctx.send_viewport_cmd(cmd);
        self.main_centered = true;
    }

    /// Separate OS window: session farm jobs + colored Manager log tail.
    /// Closing this viewport only hides the panel; it does not cancel farm jobs.
    fn ui_farm_panel(&mut self, ctx: &egui::Context) {
        if !self.farm_panel_open {
            return;
        }
        let vp_id = farm_viewport_id();
        let raise = self.farm_raise;
        if raise {
            self.farm_raise = false;
        }
        let mut builder = egui::ViewportBuilder::default()
            .with_title("GigaMux Farm")
            .with_inner_size(FARM_INNER_SIZE)
            .with_min_inner_size([520.0, 320.0]);
        if raise {
            if let Some(pos) = centered_on_parent(ctx, FARM_INNER_SIZE) {
                builder = builder.with_position(pos);
            }
        }
        let mut close = false;
        let mut do_refresh = false;
        let mut do_clear = false;
        let mut do_open = false;
        let mut select_id: Option<String> = None;

        ctx.show_viewport_immediate(vp_id, builder, |ui, _class| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested())
                {
                    close = true;
                }

                egui::Panel::top("farm_toolbar")
                    .resizable(false)
                    .show_separator_line(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Refresh").on_hover_text("Poll Manager now").clicked()
                            {
                                do_refresh = true;
                            }
                            if ui
                                .button("Open in Manager")
                                .on_hover_text(
                                    "Open Manager web UI (SPA has no per-job deep link)",
                                )
                                .clicked()
                            {
                                do_open = true;
                            }
                            if ui
                                .button("Clear finished")
                                .on_hover_text(
                                    "Drop completed / canceled / failed from this list",
                                )
                                .clicked()
                            {
                                do_clear = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Close").on_hover_text("Hide panel (jobs keep running)").clicked()
                                {
                                    close = true;
                                }
                                if !self.farm_log_task_label.is_empty() {
                                    ui.label(
                                        egui::RichText::new(&self.farm_log_task_label)
                                            .weak()
                                            .small(),
                                    );
                                }
                            });
                        });
                        ui.label(
                            egui::RichText::new(
                                "Log tail follows Manager; worker batching can lag tens of seconds. Closing does not cancel jobs.",
                            )
                            .weak()
                            .small(),
                        );
                    });

                // SidePanel gives the log column a real available_width (horizontal split was wrapping to a tiny width).
                egui::Panel::left("farm_job_list_panel")
                    .exact_size(240.0)
                    .resizable(true)
                    .show_separator_line(true)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("farm_job_list")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.farm_jobs.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            "No jobs this session — submit via Flamenco.",
                                        )
                                        .weak(),
                                    );
                                }
                                for job in &self.farm_jobs {
                                    let selected =
                                        self.farm_selected_id.as_ref() == Some(&job.job_id);
                                    let short = job.job_id.get(..8).unwrap_or(&job.job_id);
                                    let mut line = format!("{short}  {}", job.name);
                                    if !job.worker.is_empty() {
                                        line.push_str(&format!("  [{}]", job.worker));
                                    }
                                    let status = if job.status.is_empty() {
                                        "submitted"
                                    } else {
                                        job.status.as_str()
                                    };
                                    let resp = farm_job_status_button(ui, &line, status, selected);
                                    let mut tip = format!("{status} — {}", job.out_name);
                                    if let Some(err) = &job.error {
                                        tip.push_str("\n");
                                        tip.push_str(err);
                                    }
                                    resp.clone().on_hover_text(tip);
                                    if resp.clicked() {
                                        select_id = Some(job.job_id.clone());
                                    }
                                }
                            });
                    });

                egui::CentralPanel::default().show(ui, |ui| {
                    // Soft-wrap to the pane width (not mid-chaos); long tokens may still break.
                    let wrap_w = ui.available_width().max(80.0);
                    let text = normalize_log_newlines(&self.farm_log_tail);
                    let mut text_ref: &str = text.as_str();
                    egui::ScrollArea::vertical()
                        .id_salt("farm_log_tail")
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if text_ref.is_empty() {
                                ui.label(egui::RichText::new("(no log yet)").weak());
                            } else {
                                ui.add(
                                    egui::TextEdit::multiline(&mut text_ref)
                                        .id_salt("farm_log_text")
                                        .desired_width(wrap_w)
                                        .frame(egui::Frame::NONE)
                                        .margin(egui::Margin::ZERO)
                                        .layouter(&mut |ui, buf, _asked| {
                                            // Ignore TextEdit's asked width — use the pane width we measured.
                                            layout_log_text(ui, buf.as_str(), wrap_w)
                                        }),
                                );
                            }
                        });
                });
            },
        );
        if raise {
            ctx.send_viewport_cmd_to(vp_id, egui::ViewportCommand::Focus);
        }

        if do_refresh {
            self.farm_force_poll = true;
        }
        if do_clear {
            self.clear_finished_farm_jobs();
        }
        if do_open {
            match manager_web_url(self.prefs.flamenco_manager_url.trim()) {
                Ok(u) => {
                    if let Err(e) = open_url_in_os(&u) {
                        self.push_session(format!("Farm: open Manager failed: {e}"));
                    }
                }
                Err(e) => self.push_session(format!("Farm: {e}")),
            }
        }
        if let Some(id) = select_id {
            if self.farm_selected_id.as_ref() != Some(&id) {
                self.farm_selected_id = Some(id);
                self.sync_farm_log_from_selection();
                self.farm_force_poll = true;
            }
        }
        if close {
            self.farm_panel_open = false;
        }
    }

    /// Flamenco sender scaffold: review files + tag/exe, then Submit posts jobs.
    fn ui_flamenco_submit_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.pending_flamenco.clone() else {
            return;
        };
        let n = prompt.names.len();
        let manager = self.prefs.flamenco_manager_url.trim().to_string();
        egui::Window::new("Send to Flamenco")
            .collapsible(false)
            .resizable(true)
            .default_size([420.0, 320.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("Manager").strong());
                ui.label(egui::RichText::new(&manager).weak().small());
                ui.add_space(8.0);

                let slots_n = self.prefs.encode_batches().len().max(1);
                let job_n = n * slots_n;
                ui.label(egui::RichText::new(format!(
                    "Jobs ({job_n} = {n} file{} × {slots_n} slot{})",
                    if n == 1 { "" } else { "s" },
                    if slots_n == 1 { "" } else { "s" }
                )).strong());
                for name in prompt.names.iter().take(8) {
                    ui.label(egui::RichText::new(name).strong());
                }
                if n > 8 {
                    ui.label(egui::RichText::new(format!("…and {} more", n - 8)).weak());
                }
                ui.add_space(8.0);

                ui.label(egui::RichText::new("Encode task types (from Targets)").strong());
                for line in self.farm_task_type_summary_lines() {
                    ui.label(egui::RichText::new(line).small());
                }
                ui.label(
                    egui::RichText::new(
                        "Jobs are tagless. Workers need matching task_types in flamenco-worker.yaml (Probe Farm → Worker YAMLs…).",
                    )
                    .weak()
                    .small(),
                );
                ui.add_space(6.0);
                ui.label("ffmpeg on worker (optional)");
                ui.add(
                    egui::TextEdit::singleline(&mut prompt.ffmpeg_exe)
                        .desired_width(280.0)
                        .hint_text("ffmpeg or absolute path"),
                );
                ui.add_space(8.0);

                ui.checkbox(&mut prompt.chunking, "Chunk encode (N workers → concat → mux)");
                if prompt.chunking {
                    ui.horizontal(|ui| {
                        ui.label("Max chunks");
                        ui.add(egui::Slider::new(&mut prompt.chunks, 2..=FARM_CHUNK_MAX));
                    });
                    if prompt.estimate_duration_s > 0.0 {
                        let auto_n =
                            farm_auto_chunks(prompt.estimate_duration_s, prompt.chunks);
                        // Equal time slices for the label; last chunk absorbs remainder frames.
                        let (_, per) = chunk_time_range(prompt.estimate_duration_s, 0, auto_n)
                            .unwrap_or((
                                0.0,
                                prompt.estimate_duration_s / auto_n.max(1) as f64,
                            ));
                        ui.label(
                            egui::RichText::new(format!(
                                "auto {auto_n} ≈ {} per chunk from {} (ceil(dur/3min), max {})",
                                format_length(per),
                                prompt.estimate_name,
                                prompt.chunks
                            ))
                            .weak()
                            .small(),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "duration unknown: jobs use max chunks until probed",
                            )
                            .weak()
                            .small(),
                        );
                    }
                    ui.checkbox(
                        &mut prompt.only_chunk_software,
                        "Only chunk software (HW opaque stays single)",
                    );
                    ui.checkbox(
                        &mut prompt.chunk_qsv_color,
                        "Chunk QSV color (multi-QSV)",
                    )
                    .on_hover_text(
                        "Hybrid α VP9/.webm only. Off (default): one chunkless QSV color task. On: split color IVF across QSV workers when Chunk encode is on.",
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Farm VMAF");
                    egui::ComboBox::from_id_salt("flamenco_send_farm_vmaf")
                        .selected_text(match prompt.farm_vmaf {
                            FarmVmafMode::Off => "Off",
                            FarmVmafMode::Attached => "Attached",
                            FarmVmafMode::AttachedParts => "Attached (chunks)",
                            FarmVmafMode::Separate => "Separate",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut prompt.farm_vmaf, FarmVmafMode::Off, "Off");
                            ui.selectable_value(
                                &mut prompt.farm_vmaf,
                                FarmVmafMode::Attached,
                                "Attached",
                            )
                            .on_hover_text(
                                "Trailing single ensure-vmaf on this encode job (task_type vmaf; those workers need libvmaf).",
                            );
                            ui.selectable_value(
                                &mut prompt.farm_vmaf,
                                FarmVmafMode::AttachedParts,
                                "Attached (chunks)",
                            )
                            .on_hover_text(
                                "Trailing parallel ensure-vmaf-part + merge-vmaf on this encode job (parts from input duration; max = Max chunks).",
                            );
                            ui.selectable_value(
                                &mut prompt.farm_vmaf,
                                FarmVmafMode::Separate,
                                "Separate",
                            )
                            .on_hover_text(
                                "After encode completes, submit a VMAF-only job (task_type vmaf; parts when long).",
                            );
                        });
                })
                .response
                .on_hover_text(
                    "Per send only (default Off). Attached* trails on the encode job; Separate posts a follow-up. Sidecar skips redo.",
                );
                ui.checkbox(&mut prompt.submit_paused, "Submit as paused")
                    .on_hover_text(
                        "Manager initial_status=paused (same as Blender Flamenco). Resume from the Manager / farm panel when ready.",
                    );
                ui.horizontal(|ui| {
                    ui.label("Priority");
                    ui.add(egui::Slider::new(
                        &mut prompt.priority,
                        FARM_JOB_PRIORITY_MIN..=FARM_JOB_PRIORITY_MAX,
                    ));
                })
                .response
                .on_hover_text(
                    "Flamenco job priority 0–100 (higher first; Blender default 50). Separate VMAF follow-ups always submit at 0.",
                );

                if let Some(p) = self.pending_flamenco.as_mut() {
                    p.ffmpeg_exe = prompt.ffmpeg_exe.clone();
                    p.chunking = prompt.chunking;
                    p.chunks = prompt.chunks.clamp(2, FARM_CHUNK_MAX);
                    p.only_chunk_software = prompt.only_chunk_software;
                    p.chunk_qsv_color = prompt.chunk_qsv_color;
                    p.farm_vmaf = prompt.farm_vmaf;
                    p.submit_paused = prompt.submit_paused;
                    p.priority = prompt.priority.clamp(FARM_JOB_PRIORITY_MIN, FARM_JOB_PRIORITY_MAX);
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.pending_flamenco = None;
                    }
                    let submit_label = if job_n == 1 {
                        "Submit 1 job".into()
                    } else {
                        format!("Submit {job_n} jobs")
                    };
                    if ui
                        .add(egui::Button::new(submit_label).min_size(egui::vec2(120.0, 28.0)))
                        .clicked()
                    {
                        self.prefs.flamenco_ffmpeg_exe = prompt.ffmpeg_exe.trim().to_string();
                        self.prefs.flamenco_chunking = prompt.chunking;
                        self.prefs.flamenco_chunks = prompt.chunks.clamp(2, FARM_CHUNK_MAX);
                        self.prefs.flamenco_only_chunk_software = prompt.only_chunk_software;
                        self.prefs.flamenco_chunk_qsv_color = prompt.chunk_qsv_color;
                        let _ = prefs::save(&self.prefs);
                        let names = prompt.names;
                        let farm_vmaf = prompt.farm_vmaf;
                        let submit_paused = prompt.submit_paused;
                        let priority = prompt.priority;
                        self.pending_flamenco = None;
                        self.submit_flamenco_encode(names, farm_vmaf, submit_paused, priority);
                    }
                });
            });
    }

    fn ui_recycle_delete_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.pending_recycle_delete.clone() else {
            return;
        };
        let n = prompt.base.names.len();
        egui::Window::new("Move to Recycle Bin")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if n == 1 {
                    ui.label("Move this file to the Recycle Bin?");
                    ui.label(egui::RichText::new(&prompt.base.names[0]).strong());
                } else {
                    ui.label(format!("Move {n} files to the Recycle Bin?"));
                    for name in prompt.base.names.iter().take(8) {
                        ui.label(egui::RichText::new(name).strong());
                    }
                    if n > 8 {
                        ui.label(egui::RichText::new(format!("…and {} more", n - 8)).weak());
                    }
                }
                ui.add_space(6.0);
                ui.checkbox(&mut prompt.base.dont_ask_again, "Don't ask again");
                if let Some(p) = self.pending_recycle_delete.as_mut() {
                    p.base.dont_ask_again = prompt.base.dont_ask_again;
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.pending_recycle_delete = None;
                    }
                    if ui.button("Move to Recycle Bin").clicked() {
                        if prompt.base.dont_ask_again {
                            self.prefs.warn_recycle_delete = false;
                            let _ = prefs::save(&self.prefs);
                        }
                        self.pending_recycle_delete = None;
                        self.start_delete_queue(prompt.base);
                    }
                });
            });
    }

    fn ui_permanent_delete_prompt(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.pending_permanent_delete.clone() else {
            return;
        };
        let n = prompt.base.names.len();
        egui::Window::new("Permanent delete")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.colored_label(
                    egui::Color32::from_rgb(220, 140, 60),
                    if n == 1 {
                        "Recycle Bin failed — this will permanently delete the file."
                    } else {
                        "Recycle Bin failed — this will permanently delete these files."
                    },
                );
                for name in prompt.base.names.iter().take(8) {
                    ui.label(egui::RichText::new(name).strong());
                }
                if n > 8 {
                    ui.label(egui::RichText::new(format!("…and {} more", n - 8)).weak());
                }
                ui.label(
                    egui::RichText::new(format!("({})", prompt.trash_error))
                        .weak()
                        .small(),
                );
                ui.add_space(6.0);
                ui.checkbox(&mut prompt.base.dont_ask_again, "Don't ask again");
                if let Some(p) = self.pending_permanent_delete.as_mut() {
                    p.base.dont_ask_again = prompt.base.dont_ask_again;
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.pending_permanent_delete = None;
                        // Skip this file and continue the one-by-one cascade.
                        if let Some(q) = self.delete_queue.as_mut() {
                            q.next_at = Instant::now() + Duration::from_millis(DELETE_STEP_MS);
                        }
                    }
                    let del = ui.add(
                        egui::Button::new("Delete permanently")
                            .fill(egui::Color32::from_rgb(160, 50, 40)),
                    );
                    if del.clicked() {
                        if prompt.base.dont_ask_again {
                            self.prefs.warn_permanent_delete = false;
                            let _ = prefs::save(&self.prefs);
                        }
                        self.pending_permanent_delete = None;
                        self.execute_permanent_delete(
                            prompt.base.side,
                            prompt.base.names,
                            prompt.base.next_name,
                        );
                    }
                });
            });
    }

    /// Dedicated Check results viewport: severity tree, selective purge.
    fn ui_check_prompt(&mut self, ctx: &egui::Context) {
        if self.pending_check.is_none() {
            return;
        }
        let vp_id = check_results_viewport_id();
        let raise = self.check_raise;
        if raise {
            self.check_raise = false;
        }
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Check results")
            .with_inner_size(CHECK_INNER_SIZE)
            .with_min_inner_size([480.0, 320.0]);
        if raise {
            if let Some(pos) = centered_on_parent(ctx, CHECK_INNER_SIZE) {
                builder = builder.with_position(pos);
            }
        }
        let mut close = false;
        let mut purge = false;
        let mut open_log = false;
        let out_dir = self.prefs.output_dir.clone();

        ctx.show_viewport_immediate(vp_id, builder, |ui, _class| {
                if ui.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested()) {
                    close = true;
                }

                let (issue_n, selected_n) = self
                    .pending_check
                    .as_ref()
                    .map(|w| (w.issues.len(), w.selected.len()))
                    .unwrap_or((0, 0));

                egui::Panel::bottom("check_results_bottom")
                    .resizable(false)
                    .show_separator_line(true)
                    .show(ui, |ui| {
                        ui.add_space(4.0);
                        let delete_label = if selected_n > 0 {
                            format!("Delete outputs of all selected ({selected_n})")
                        } else {
                            "Delete outputs of all selected".into()
                        };
                        let delete_btn = egui::Button::new(
                            egui::RichText::new(delete_label).size(16.0).strong(),
                        )
                        .min_size(egui::vec2(ui.available_width(), 36.0));
                        if ui
                            .add_enabled(selected_n > 0, delete_btn)
                            .on_hover_text("Move checked outputs to the Recycle Bin")
                            .clicked()
                        {
                            purge = true;
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button("Close").clicked() {
                                close = true;
                            }
                            if ui.button("Open session log").clicked() {
                                open_log = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(format!("{issue_n} issue(s)"));
                            });
                        });
                        ui.add_space(2.0);
                    });

                egui::CentralPanel::default().show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.label(
                        "Check a severity or category to select its deletable outputs, or toggle rows.",
                    );
                    ui.add_space(6.0);

                    // Build (severity → category → indices) without holding a long borrow.
                    let groups: Vec<(CheckSeverity, Vec<(&'static str, Vec<usize>)>)> = {
                        let Some(w) = self.pending_check.as_ref() else {
                            return;
                        };
                        let sevs = [
                            CheckSeverity::High,
                            CheckSeverity::Medium,
                            CheckSeverity::Low,
                        ];
                        sevs.into_iter()
                            .filter_map(|sev| {
                                let mut by_cat: Vec<(&'static str, Vec<usize>)> = Vec::new();
                                for (idx, issue) in w.issues.iter().enumerate() {
                                    if check_issue_severity(issue) != sev {
                                        continue;
                                    }
                                    let cat = check_issue_category(issue);
                                    if let Some((_, idxs)) =
                                        by_cat.iter_mut().find(|(c, _)| *c == cat)
                                    {
                                        idxs.push(idx);
                                    } else {
                                        by_cat.push((cat, vec![idx]));
                                    }
                                }
                                if by_cat.is_empty() {
                                    None
                                } else {
                                    Some((sev, by_cat))
                                }
                            })
                            .collect()
                    };

                    // Apply a group checkbox: select/clear every deletable index in `idxs`.
                    let apply_group = |app: &mut Self, idxs: &[usize], on: bool| {
                        let Some(w) = app.pending_check.as_mut() else {
                            return;
                        };
                        for &idx in idxs {
                            if issue_has_deletable_output(&out_dir, &w.issues[idx]) {
                                if on {
                                    w.selected.insert(idx);
                                } else {
                                    w.selected.remove(&idx);
                                }
                            }
                        }
                    };

                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for (sev, cats) in &groups {
                                let sev_idxs: Vec<usize> = cats
                                    .iter()
                                    .flat_map(|(_, idxs)| idxs.iter().copied())
                                    .collect();
                                let n = sev_idxs.len();
                                let color = check_severity_color(*sev);
                                let header = format!("{} — {n}", sev.label());

                                // Absolute ids so Shift+caret can sync children without Ui nesting.
                                let mut sev_toggle: Option<bool> = None;
                                let sev_id = egui::Id::unique(("gigamux_check_sev", *sev as u8));
                                let cat_ids: Vec<egui::Id> = cats
                                    .iter()
                                    .map(|(cat, _)| {
                                        egui::Id::unique(("gigamux_check_cat", *sev as u8, *cat))
                                    })
                                    .collect();
                                let (sev_caret, _, _) =
                                    egui::collapsing_header::CollapsingState::load_with_default_open(
                                        ui.ctx(),
                                        sev_id,
                                        *sev != CheckSeverity::Low,
                                    )
                                    .show_header(ui, |ui| {
                                        sev_toggle = check_group_checkbox(
                                            ui,
                                            self.pending_check.as_ref(),
                                            &sev_idxs,
                                            &out_dir,
                                        );
                                        ui.label(
                                            egui::RichText::new(header).color(color).strong(),
                                        );
                                    })
                                    .body(|ui| {
                                        for ((cat, idxs), &cat_id) in cats.iter().zip(cat_ids.iter())
                                        {
                                            let mut cat_toggle: Option<bool> = None;
                                            egui::collapsing_header::CollapsingState::load_with_default_open(
                                                ui.ctx(),
                                                cat_id,
                                                true,
                                            )
                                            .show_header(ui, |ui| {
                                                cat_toggle = check_group_checkbox(
                                                    ui,
                                                    self.pending_check.as_ref(),
                                                    idxs,
                                                    &out_dir,
                                                );
                                                ui.label(format!("{cat} ({})", idxs.len()));
                                            })
                                            .body(|ui| {
                                                for &idx in idxs {
                                                    let (row_label, deletable) = {
                                                        let Some(w) = self.pending_check.as_ref()
                                                        else {
                                                            return;
                                                        };
                                                        let issue = &w.issues[idx];
                                                        let pair = match (
                                                            &issue.input,
                                                            &issue.output,
                                                        ) {
                                                            (Some(i), Some(o)) => {
                                                                format!("{i} → {o}")
                                                            }
                                                            (Some(i), None) => i.clone(),
                                                            (None, Some(o)) => o.clone(),
                                                            (None, None) => "?".into(),
                                                        };
                                                        let label = format!(
                                                            "{pair}: {}",
                                                            issue.message
                                                        );
                                                        let deletable =
                                                            issue_has_deletable_output(
                                                                &out_dir, issue,
                                                            );
                                                        (label, deletable)
                                                    };
                                                    ui.horizontal(|ui| {
                                                        if deletable {
                                                            let mut on = self
                                                                .pending_check
                                                                .as_ref()
                                                                .map(|w| {
                                                                    w.selected.contains(&idx)
                                                                })
                                                                .unwrap_or(false);
                                                            if ui.checkbox(&mut on, "").changed()
                                                            {
                                                                if let Some(w) =
                                                                    self.pending_check.as_mut()
                                                                {
                                                                    if on {
                                                                        w.selected.insert(idx);
                                                                    } else {
                                                                        w.selected.remove(&idx);
                                                                    }
                                                                }
                                                            }
                                                        } else {
                                                            ui.add_space(16.0);
                                                        }
                                                        ui.label(
                                                            egui::RichText::new(row_label)
                                                                .color(color)
                                                                .small(),
                                                        );
                                                    });
                                                }
                                            });
                                            if let Some(on) = cat_toggle {
                                                apply_group(self, idxs, on);
                                            }
                                        }
                                    });
                                // Blender outliner: Shift+caret recursively opens/closes children.
                                if sev_caret.clicked() && ui.input(|i| i.modifiers.shift) {
                                    let open =
                                        egui::collapsing_header::CollapsingState::load(
                                            ui.ctx(),
                                            sev_id,
                                        )
                                        .map(|s| s.is_open())
                                        .unwrap_or(true);
                                    for &cat_id in &cat_ids {
                                        set_collapsing_open(ui.ctx(), cat_id, open);
                                    }
                                    // Children may have drawn with stale open state this frame.
                                    ui.ctx().request_repaint();
                                }
                                if let Some(on) = sev_toggle {
                                    apply_group(self, &sev_idxs, on);
                                }
                            }
                        });
                });
            },
        );
        if raise {
            ctx.send_viewport_cmd_to(vp_id, egui::ViewportCommand::Focus);
        }

        if purge {
            if let Some(w) = self.pending_check.take() {
                let to_delete: Vec<CheckIssue> = w
                    .selected
                    .into_iter()
                    .filter_map(|idx| w.issues.get(idx).cloned())
                    .collect();
                if !to_delete.is_empty() {
                    let (deleted, failed, trashed, errors) =
                        delete_issue_outputs(&self.prefs.output_dir, &to_delete);
                    let names: Vec<String> = trashed
                        .iter()
                        .map(|p| {
                            p.file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("?")
                                .to_string()
                        })
                        .collect();
                    self.push_undo_step(UndoStep::Delete(DeleteUndoBatch {
                        side: FileSide::Output,
                        paths: trashed,
                    }));
                    // Name what left disk; count-only lines made re-queues look like no-ops.
                    if names.is_empty() {
                        self.push_session(format!(
                            "Recycle Bin: {deleted} output(s); failed {failed}"
                        ));
                    } else {
                        self.push_session(format!(
                            "Recycle Bin: {deleted} output(s) [{}]; failed {failed}",
                            names.join(", ")
                        ));
                    }
                    // Same surface as active → delete (locked file / access denied must not be silent).
                    for e in &errors {
                        self.push_session(e.clone());
                    }
                    if let Some(first) = errors.first() {
                        let msg = if errors.len() == 1 {
                            first.clone()
                        } else {
                            format!("{first}\n(+{} more — see session log)", errors.len() - 1)
                        };
                        // Session lines already written — modal only (avoid duplicate via alert_error).
                        self.show_alert("Delete", msg);
                    }
                    self.request_refresh_lists();
                }
            }
        } else if open_log {
            self.log_open = true;
            self.log_show_session = true;
            self.pending_check = None;
        } else if close {
            self.pending_check = None;
        }
    }
}

/// Persist open/closed for a collapsing header (used by Shift+caret recursive expand).
fn set_collapsing_open(ctx: &egui::Context, id: egui::Id, open: bool) {
    let mut st =
        egui::collapsing_header::CollapsingState::load_with_default_open(ctx, id, open);
    st.set_open(open);
    st.store(ctx);
}

/// Group checkbox for a severity/category: toggles all deletable indices; indeterminate when partial.
/// Returns `Some(new_on)` when the user clicked; `None` if no deletable rows or unchanged.
fn check_group_checkbox(
    ui: &mut egui::Ui,
    window: Option<&CheckResultsWindow>,
    idxs: &[usize],
    out_dir: &Path,
) -> Option<bool> {
    let Some(w) = window else {
        return None;
    };
    let deletable: Vec<usize> = idxs
        .iter()
        .copied()
        .filter(|&idx| issue_has_deletable_output(out_dir, &w.issues[idx]))
        .collect();
    // Medium (“Missing from output”) has nothing on disk to purge; still show a disabled checkbox so High/Medium/Low headers stay aligned.
    if deletable.is_empty() {
        let mut on = false;
        ui.add_enabled(false, egui::Checkbox::without_text(&mut on))
            .on_hover_text("Nothing to delete in this group");
        return None;
    }
    let n_on = deletable.iter().filter(|i| w.selected.contains(i)).count();
    let mut on = n_on == deletable.len();
    let indeterminate = n_on > 0 && n_on < deletable.len();
    let resp = ui.add(egui::Checkbox::without_text(&mut on).indeterminate(indeterminate));
    if resp.changed() {
        Some(on)
    } else {
        None
    }
}

/// Classic α mat under a thumb so transparent pixels read as holes, not black.
fn paint_alpha_checkerboard(ui: &egui::Ui, rect: egui::Rect) {
    let cell = 8.0;
    let (c0, c1) = if ui.visuals().dark_mode {
        (
            egui::Color32::from_rgb(42, 44, 48),
            egui::Color32::from_rgb(58, 60, 66),
        )
    } else {
        (
            egui::Color32::from_rgb(200, 200, 204),
            egui::Color32::from_rgb(240, 240, 244),
        )
    };
    let painter = ui.painter();
    let cols = (rect.width() / cell).ceil() as i32;
    let rows = (rect.height() / cell).ceil() as i32;
    for y in 0..rows {
        for x in 0..cols {
            let color = if (x + y) % 2 == 0 { c0 } else { c1 };
            let x0 = rect.min.x + x as f32 * cell;
            let y0 = rect.min.y + y as f32 * cell;
            let tile = egui::Rect::from_min_max(
                egui::pos2(x0, y0),
                egui::pos2((x0 + cell).min(rect.max.x), (y0 + cell).min(rect.max.y)),
            );
            painter.rect_filled(tile, 0.0, color);
        }
    }
}

/// Markdown-backtick-style chip: monospace label on a filled rounded rect.
fn tag_chip(ui: &mut egui::Ui, label: &str, bg: egui::Color32, fg: egui::Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(label)
                    .monospace()
                    .size(12.0)
                    .color(fg),
            );
        });
}

/// Clickable chip; returns true when clicked while enabled.
fn select_tag_chip(
    ui: &mut egui::Ui,
    label: &str,
    bg: egui::Color32,
    fg: egui::Color32,
    enabled: bool,
) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let inner = egui::Frame::new()
        .fill(bg)
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.add_enabled(
                enabled,
                egui::Label::new(
                    egui::RichText::new(label)
                        .monospace()
                        .size(12.0)
                        .color(fg),
                )
                .sense(sense),
            )
        });
    enabled && inner.inner.clicked()
}

/// Flamenco status accent (`base.css` `--color-status-*`).
/// `filled` mirrors the status-filter dots: in-progress statuses are outline-only
/// (`background-color: transparent` for active/queued/under-construction/cancel-requested/archiving).
fn flamenco_status_style(status: &str) -> (egui::Color32, bool) {
    let (accent, filled) = match status {
        "active" => (hsl_rgb(166.0, 1.0, 0.46), false),
        "completed" => (hsl_rgb(166.0, 1.0, 0.46), true),
        "queued" | "requeueing" => (hsl_rgb(194.0, 1.0, 0.46), false),
        "canceled" | "cancelled" => (hsl_rgb(0.0, 0.0, 0.46), true),
        "paused" => (hsl_rgb(0.0, 0.0, 0.66), true),
        "failed" | "construction-failed" => (hsl_rgb(356.0, 1.0, 0.59), true),
        "soft-failed" => (hsl_rgb(356.0, 0.70, 0.40), true),
        "cancel-requested" | "under-construction" => (hsl_rgb(194.0, 0.30, 0.50), false),
        "archived" => (hsl_rgb(0.0, 0.0, 0.25), true),
        "archiving" => (hsl_rgb(0.0, 0.50, 0.50), false),
        // submitted / unknown — treat like queued (in flight).
        _ => (hsl_rgb(194.0, 1.0, 0.46), false),
    };
    (accent, filled)
}

/// HSL (h degrees, s/l 0..=1) → sRGB, same model as Flamenco's CSS `hsl()`.
fn hsl_rgb(h: f32, s: f32, l: f32) -> egui::Color32 {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - ((hp % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    egui::Color32::from_rgb(
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Full-width farm job row: Flamenco status color as fill (done) or outline (in progress).
fn farm_job_status_button(
    ui: &mut egui::Ui,
    label: &str,
    status: &str,
    selected: bool,
) -> egui::Response {
    let (accent, filled) = flamenco_status_style(status);
    let width = ui.available_width().max(40.0);
    let (fill, fg, stroke) = if filled {
        let lum =
            (accent.r() as f32 * 0.299 + accent.g() as f32 * 0.587 + accent.b() as f32 * 0.114)
                / 255.0;
        let fg = if lum > 0.55 {
            egui::Color32::from_rgb(20, 24, 28)
        } else {
            egui::Color32::from_rgb(245, 245, 245)
        };
        let stroke = if selected {
            egui::Stroke::new(2.0, egui::Color32::WHITE)
        } else {
            egui::Stroke::new(1.0, accent.gamma_multiply(0.75))
        };
        (accent, fg, stroke)
    } else {
        // Outline-only: transparent fill, colored ring + text (Flamenco in-progress dots).
        let fill = ui.visuals().widgets.inactive.bg_fill;
        let stroke = if selected {
            egui::Stroke::new(2.5, accent)
        } else {
            egui::Stroke::new(2.0, accent)
        };
        (fill, accent, stroke)
    };
    let text = egui::RichText::new(label).color(fg).strong();
    ui.add(
        egui::Button::new(text)
            .fill(fill)
            .stroke(stroke)
            .min_size(egui::vec2(width, 28.0)),
    )
}

/// Square Flamenco mark button; optional job-count badge clipped inside the rect.
fn farm_logo_button(
    ui: &mut egui::Ui,
    enabled: bool,
    tex: Option<&egui::TextureHandle>,
    job_count: usize,
) -> egui::Response {
    let size = egui::vec2(28.0, 28.0);
    let (rect, response) = ui.allocate_exact_size(
        size,
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let visuals = ui.style().interact(&response);
    let painter = ui.painter();
    let rounding = 4.0;
    painter.rect_filled(rect, rounding, visuals.weak_bg_fill);
    painter.rect_stroke(
        rect,
        rounding,
        egui::Stroke::new(1.0, visuals.bg_stroke.color),
        egui::StrokeKind::Inside,
    );
    let pad = 3.0;
    let img_rect = rect.shrink(pad);
    if let Some(tex) = tex {
        let tint = if enabled {
            egui::Color32::WHITE
        } else {
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 90)
        };
        painter.image(
            tex.id(),
            img_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            tint,
        );
    } else {
        // Fallback glyph if PNG failed to decode.
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "F",
            egui::FontId::proportional(14.0),
            visuals.text_color(),
        );
    }
    // Tiny inset badge — must stay inside `rect` so it never overlaps Check below.
    if job_count > 0 {
        let label = if job_count > 9 {
            "9+".to_string()
        } else {
            job_count.to_string()
        };
        let galley = painter.layout_no_wrap(
            label,
            egui::FontId::proportional(8.0),
            egui::Color32::WHITE,
        );
        let br = egui::Rect::from_min_size(
            rect.right_top() + egui::vec2(-galley.size().x - 5.0, 2.0),
            galley.size() + egui::vec2(4.0, 1.0),
        )
        .intersect(rect.shrink(1.0));
        painter.rect_filled(br, 2.0, egui::Color32::from_rgb(200, 80, 60));
        painter.galley(
            br.left_top() + egui::vec2(2.0, 0.5),
            galley,
            egui::Color32::WHITE,
        );
    }
    response
}

/// Standard “two overlapping squares” copy control (stroke only — no emoji glyph).
fn copy_icon_button(ui: &mut egui::Ui) -> egui::Response {
    let size = egui::vec2(18.0, 18.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let stroke = egui::Stroke::new(1.2, visuals.fg_stroke.color);
    let painter = ui.painter();
    // Back square (offset up-right) then front square (down-left) — classic copy glyph.
    let back = egui::Rect::from_min_size(
        rect.min + egui::vec2(5.0, 2.5),
        egui::vec2(9.0, 9.0),
    );
    let front = egui::Rect::from_min_size(
        rect.min + egui::vec2(2.5, 5.5),
        egui::vec2(9.0, 9.0),
    );
    if response.hovered() || response.highlighted() {
        painter.rect_filled(rect, 3.0, visuals.weak_bg_fill);
    }
    painter.rect_stroke(back, 1.0, stroke, egui::StrokeKind::Outside);
    painter.rect_filled(front, 1.0, visuals.weak_bg_fill);
    painter.rect_stroke(front, 1.0, stroke, egui::StrokeKind::Outside);
    response
}

/// Codec chip: warm→cool spectrum tint from [`codec_heat`].
fn codec_chip(ui: &mut egui::Ui, tag: &str) {
    let pending = tag == "…";
    let (bg, fg) = if pending {
        chip_neutral(ui.visuals().dark_mode)
    } else {
        heat_chip_colors(codec_heat(tag), ui.visuals().dark_mode)
    };
    tag_chip(ui, tag, bg, fg);
}

/// Extension chip (file row or target toggle).
fn ext_chip(ui: &mut egui::Ui, label: &str, selected_or_plain: bool) {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = if selected_or_plain {
        heat_chip_colors(container_heat(label), dark)
    } else {
        chip_neutral(dark)
    };
    tag_chip(ui, label, bg, fg);
}

/// Selectable codec chip for Targets row.
fn select_codec_chip(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> bool {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = if !enabled {
        let (b, f) = chip_neutral(dark);
        (b.gamma_multiply(0.7), f.gamma_multiply(0.55))
    } else if selected {
        heat_chip_colors(codec_heat(label), dark)
    } else {
        chip_neutral(dark)
    };
    select_tag_chip(ui, label, bg, fg, enabled)
}

/// Selectable extension chip for Targets row.
fn select_ext_chip(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> bool {
    let dark = ui.visuals().dark_mode;
    let (bg, fg) = if !enabled {
        let (b, f) = chip_neutral(dark);
        (b.gamma_multiply(0.7), f.gamma_multiply(0.55))
    } else if selected {
        heat_chip_colors(container_heat(label), dark)
    } else {
        chip_neutral(dark)
    };
    select_tag_chip(ui, label, bg, fg, enabled)
}

/// Separate α chip (only drawn when the stream has alpha).
fn alpha_chip(ui: &mut egui::Ui) {
    let (bg, fg) = if ui.visuals().dark_mode {
        (
            egui::Color32::from_rgb(72, 48, 96),
            egui::Color32::from_rgb(220, 190, 255),
        )
    } else {
        (
            egui::Color32::from_rgb(232, 220, 248),
            egui::Color32::from_rgb(88, 48, 140),
        )
    };
    tag_chip(ui, "α", bg, fg);
}

/// Chroma / bit-depth chip from ffprobe `pix_fmt` (e.g. `4:2:2`, `4:2:0 10`).
fn pix_fmt_chip(ui: &mut egui::Ui, tag: &str) {
    let (bg, fg) = heat_chip_colors(pix_fmt_heat(tag), ui.visuals().dark_mode);
    tag_chip(ui, tag, bg, fg);
}

/// Detected source rate mode (CBR / VBR) from peak÷avg once peeks are ready.
fn rate_mode_chip(ui: &mut egui::Ui, tag: &str) {
    let (bg, fg) = heat_chip_colors(rate_mode_heat(tag), ui.visuals().dark_mode);
    tag_chip(ui, tag, bg, fg);
}

fn chip_neutral(dark: bool) -> (egui::Color32, egui::Color32) {
    if dark {
        (
            egui::Color32::from_rgb(48, 50, 56),
            egui::Color32::from_rgb(170, 174, 184),
        )
    } else {
        (
            egui::Color32::from_rgb(228, 230, 236),
            egui::Color32::from_rgb(90, 94, 104),
        )
    }
}

/// HSV → sRGB (`h` in degrees, `s`/`v` in 0..=1).
fn hsv_rgb(h: f32, s: f32, v: f32) -> egui::Color32 {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    egui::Color32::from_rgb(
        ((r + m) * 255.0).round() as u8,
        ((g + m) * 255.0).round() as u8,
        ((b + m) * 255.0).round() as u8,
    )
}

/// Warm→cool spectrum: heat 1 = red/orange … heat 0 = violet (full hue sweep).
fn heat_chip_colors(heat: f32, dark: bool) -> (egui::Color32, egui::Color32) {
    let t = heat.clamp(0.0, 1.0).powf(0.9);
    // Hue sweep: 12° (warm red-orange) → 275° (cool violet).
    let hue = 12.0 + (1.0 - t) * 263.0;
    if dark {
        (hsv_rgb(hue, 0.62, 0.42), hsv_rgb(hue, 0.40, 0.96))
    } else {
        (hsv_rgb(hue, 0.38, 0.93), hsv_rgb(hue, 0.82, 0.42))
    }
}

/// Treat `\r` / `\r\n` as line breaks (ffmpeg progress / mixed Manager chunks).
fn normalize_log_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Cap a single task's stored log (full Manager file can be large on long encodes).
const FARM_LOG_TASK_CAP: usize = 512 * 1024;

/// Store/replace a task's full Manager log (sections concatenate in task order).
fn merge_farm_task_logtail(
    job: &mut FarmSessionJob,
    task_id: &str,
    task_name: &str,
    body: &str,
) {
    if !job.log_task_order.iter().any(|(id, _)| id == task_id) {
        job.log_task_order
            .push((task_id.to_string(), task_name.to_string()));
    }
    let mut text = normalize_log_newlines(body);
    if text.len() > FARM_LOG_TASK_CAP {
        let drain = text.len() - FARM_LOG_TASK_CAP;
        text.drain(..drain);
        if let Some(i) = text.find('\n') {
            text.drain(..=i);
        }
        text.insert_str(0, "…\n");
    }
    // Full file replaces prior snapshot for this task (grows monotonically on Manager).
    // Keep a longer local copy if a fetch was truncated/failed mid-flight.
    let entry = job.task_logs.entry(task_id.to_string()).or_default();
    if text.len() >= entry.len() || entry.is_empty() {
        *entry = text;
    }
    job.task_last_tail
        .insert(task_id.to_string(), String::new());
}

/// Concatenate per-task accumulated logs in task order (section headers between tasks).
fn rebuild_farm_merged_log(job: &FarmSessionJob) -> String {
    let mut out = String::new();
    for (tid, tname) in &job.log_task_order {
        let Some(log) = job.task_logs.get(tid) else {
            continue;
        };
        if log.is_empty() {
            continue;
        }
        if !out.is_empty() {
            let short = tid.get(..8).unwrap_or(tid);
            out.push_str(&format!("\n—— {tname} ({short}) ——\n"));
        }
        out.push_str(log);
    }
    out
}

/// Colored monospace galley for the log TextEdit layouter.
fn layout_log_text(
    ui: &egui::Ui,
    text: &str,
    wrap_width: f32,
) -> std::sync::Arc<egui::Galley> {
    use egui::text::{LayoutJob, TextFormat};
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let mut job = LayoutJob::default();
    // Soft-wrap at pane width; break long unspaced tokens rather than overflowing.
    let width = if wrap_width.is_finite() && wrap_width > 0.0 {
        wrap_width
    } else {
        f32::INFINITY
    };
    job.wrap.max_width = width;
    job.wrap.break_anywhere = width.is_finite();
    let normalized = normalize_log_newlines(text);
    for (i, line) in normalized.split('\n').enumerate() {
        if i > 0 {
            job.append(
                "\n",
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: ui.visuals().text_color(),
                    ..Default::default()
                },
            );
        }
        job.append(
            line,
            0.0,
            TextFormat {
                font_id: font_id.clone(),
                color: log_line_color(line),
                ..Default::default()
            },
        );
    }
    ui.fonts_mut(|f| f.layout_job(job))
}

fn log_line_color(line: &str) -> egui::Color32 {
    // Local encode prefixes `FFmpeg:` / `Progress:`; Flamenco workers use `pid=N > ` + raw stderr.
    let trimmed = line.trim_start();
    let (body, flamenco_worker) = if let Some(rest) = trimmed.strip_prefix("pid=") {
        let body = rest
            .find('>')
            .map(|i| rest[i + 1..].trim_start())
            .unwrap_or(trimmed);
        (body, true)
    } else {
        (trimmed, false)
    };
    let lower = body.to_ascii_lowercase();
    // Progress first (local `Progress:` or raw `frame=` from Flamenco).
    if lower.starts_with("progress:")
        || lower.contains("frame=")
        || lower.contains("fps=")
        || lower.contains("bitrate=")
        || lower.contains("out_time=")
    {
        egui::Color32::from_rgb(180, 120, 220)
    } else if lower.starts_with("staged helper") {
        // Staged Flamenco helper is a healthy build status, not a warning.
        egui::Color32::from_rgb(90, 200, 120)
    } else if lower.starts_with("warn")
        || lower.contains("skip")
        || lower.contains("cancel")
    {
        // WARN (codec mismatch / orphan output) before the generic "missing" → red path.
        egui::Color32::from_rgb(220, 180, 60)
    } else if lower.contains("issue")
        || lower.contains("error")
        || lower.contains("fail")
        || lower.contains("incomplete")
        || lower.contains("missing")
        || lower.contains("moov atom")
    {
        egui::Color32::from_rgb(230, 90, 90)
    } else if lower.starts_with("ffmpeg:")
        || lower.starts_with("going to run:")
        || lower.starts_with("command exited")
        // Same green as local `FFmpeg:` lines (stream dump, GigaMux_* metadata, etc.).
        || flamenco_worker
        || lower.contains("done")
        || lower.contains("check ok")
        || lower.starts_with("finished")
        || lower.contains("deleted")
    {
        egui::Color32::from_rgb(90, 200, 120)
    } else if lower.contains("encoding")
        || lower.contains("encode started")
        || lower.contains("check started")
    {
        egui::Color32::from_rgb(100, 170, 230)
    } else {
        egui::Color32::from_rgb(200, 200, 200)
    }
}

/// True when farm encode for this input would use HW opaque (not alpha / not CPU).
fn farm_path_is_hw_opaque(input: &Path, slot: &EncodeSlot) -> bool {
    let Ok(info) = file_info(input) else {
        return slot.use_hardware
            && (slot.opaque_video.is_nvenc() || slot.opaque_video.is_qsv());
    };
    if video_has_alpha(&info) {
        return false;
    }
    slot.use_hardware && (slot.opaque_video.is_nvenc() || slot.opaque_video.is_qsv())
}

fn trim_log(lines: &mut Vec<String>) {
    if lines.len() > 500 {
        let drain = lines.len() - 500;
        lines.drain(0..drain);
    }
}

/// Clear FILE_ATTRIBUTE_HIDDEN after a rename (SMB/dot temps can leave the DOS Hidden bit set).
#[cfg(windows)]
fn clear_windows_hidden_attr(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_FLAGS_AND_ATTRIBUTES,
        INVALID_FILE_ATTRIBUTES,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let attrs = GetFileAttributesW(PCWSTR(wide.as_ptr()));
        if attrs == INVALID_FILE_ATTRIBUTES {
            return;
        }
        if attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0 {
            let cleared = FILE_FLAGS_AND_ATTRIBUTES(attrs & !FILE_ATTRIBUTE_HIDDEN.0);
            let _ = SetFileAttributesW(PCWSTR(wide.as_ptr()), cleared);
        }
    }
}

#[cfg(not(windows))]
fn clear_windows_hidden_attr(_path: &Path) {}

/// Short system sound when a batch job finishes (encode / VMAF / check).
fn play_job_done_chime() {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
        // SystemAsterisk alias, async so the UI thread is not blocked.
        let _ = unsafe {
            PlaySoundW(
                w!("SystemAsterisk"),
                None,
                SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
            )
        };
    }
    #[cfg(not(windows))]
    {
        // Terminal bell as a light fallback elsewhere.
        eprint!("\x07");
    }
}

/// Blender-style checkbox: click toggles, then drag across neighbors paints that on/off value.
fn checkbox_paint_drag(
    ui: &mut egui::Ui,
    paint: &mut Option<bool>,
    checked: &mut bool,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    let response = ui.checkbox(checked, text);
    let primary_down = ui.input(|i| i.pointer.primary_down());
    let over = response.hovered() || response.contains_pointer();
    // Re-assert paint value before clearing on release (undoes a release-click toggle on the last row).
    if let Some(to) = *paint {
        if over {
            *checked = to;
        }
    }
    if !primary_down {
        *paint = None;
        return response;
    }
    if over && paint.is_none() && (response.clicked() || response.is_pointer_button_down_on()) {
        // Stroke starts here; toggle on press if the checkbox hasn't clicked yet this frame.
        if !response.clicked() {
            *checked = !*checked;
        }
        *paint = Some(*checked);
    }
    response
}

/// Screen cursor → egui viewport coordinates when egui's pointer is dead during OS DnD.
fn os_cursor_egui_pos(ctx: &egui::Context) -> Option<egui::Pos2> {
    let (sx, sy) = os_cursor_screen_px()?;
    let ppp = ctx.pixels_per_point();
    let inner = ctx.input(|i| i.viewport().inner_rect)?;
    let screen = egui::pos2(sx as f32 / ppp, sy as f32 / ppp);
    Some(egui::pos2(screen.x - inner.min.x, screen.y - inner.min.y))
}

#[cfg(windows)]
fn os_cursor_screen_px() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

/// Shared X11 display for launch Alt poll + DnD cursor (XWayland under Plasma).
#[cfg(all(unix, not(target_os = "macos")))]
fn x11_display() -> Option<*mut std::ffi::c_void> {
    use std::os::raw::c_void;
    use std::sync::OnceLock;

    #[link(name = "X11")]
    unsafe extern "C" {
        fn XOpenDisplay(name: *const i8) -> *mut c_void;
    }

    static DPY: OnceLock<usize> = OnceLock::new();
    let p = *DPY.get_or_init(|| unsafe { XOpenDisplay(std::ptr::null()) as usize });
    if p == 0 {
        None
    } else {
        Some(p as *mut c_void)
    }
}

/// Left/right Alt down via XQueryKeymap (Win32 GetAsyncKeyState equivalent at launch).
#[cfg(all(unix, not(target_os = "macos")))]
fn x11_alt_down() -> bool {
    use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_void};

    #[link(name = "X11")]
    unsafe extern "C" {
        fn XKeysymToKeycode(dpy: *mut c_void, keysym: c_ulong) -> c_uint;
        fn XQueryKeymap(dpy: *mut c_void, keys_return: *mut c_char);
    }

    // X11 keysyms: XK_Alt_L / XK_Alt_R.
    const XK_ALT_L: c_ulong = 0xffe9;
    const XK_ALT_R: c_ulong = 0xffea;

    let Some(dpy) = x11_display() else {
        return false;
    };
    unsafe {
        let mut keys = [0i8; 32];
        XQueryKeymap(dpy, keys.as_mut_ptr());
        for ks in [XK_ALT_L, XK_ALT_R] {
            let kc = XKeysymToKeycode(dpy, ks) as c_int;
            if kc == 0 {
                continue;
            }
            let i = (kc / 8) as usize;
            let mask = 1i8 << (kc % 8);
            if i < keys.len() && keys[i] & mask != 0 {
                return true;
            }
        }
    }
    false
}

/// XQueryPointer; same role as Win32 GetCursorPos. Used when DISPLAY is available (optional X11 DnD path).
#[cfg(all(unix, not(target_os = "macos")))]
fn os_cursor_screen_px() -> Option<(i32, i32)> {
    use std::os::raw::{c_int, c_uint, c_ulong, c_void};

    #[link(name = "X11")]
    unsafe extern "C" {
        fn XDefaultRootWindow(dpy: *mut c_void) -> c_ulong;
        fn XQueryPointer(
            dpy: *mut c_void,
            w: c_ulong,
            root_ret: *mut c_ulong,
            child_ret: *mut c_ulong,
            root_x: *mut c_int,
            root_y: *mut c_int,
            win_x: *mut c_int,
            win_y: *mut c_int,
            mask: *mut c_uint,
        ) -> c_int;
    }

    let dpy = x11_display()?;
    unsafe {
        let root = XDefaultRootWindow(dpy);
        let mut root_ret = 0;
        let mut child_ret = 0;
        let mut root_x = 0;
        let mut root_y = 0;
        let mut win_x = 0;
        let mut win_y = 0;
        let mut mask = 0;
        if XQueryPointer(
            dpy,
            root,
            &mut root_ret,
            &mut child_ret,
            &mut root_x,
            &mut root_y,
            &mut win_x,
            &mut win_y,
            &mut mask,
        ) == 0
        {
            return None;
        }
        Some((root_x, root_y))
    }
}

#[cfg(all(not(windows), not(all(unix, not(target_os = "macos")))))]
fn os_cursor_screen_px() -> Option<(i32, i32)> {
    None
}

fn short_path(path: &Path) -> String {
    let s = path.display().to_string();
    if s.len() <= 48 {
        s
    } else {
        format!("…{}", &s[s.len() - 46..])
    }
}

/// Background folder scan: `list_media` + sizes + VMAF sidecars (safe to block here, not on UI).
fn scan_media_lists(
    gen: u64,
    input_dir: &Path,
    output_dir: &Path,
    purge_unused_vmaf: bool,
) -> ListsScanResult {
    let input_ok = prefs::dir_ok(input_dir);
    let output_ok = prefs::dir_ok(output_dir);
    let vmaf_purged = if purge_unused_vmaf && output_ok {
        purge_unused_vmaf_sidecars(output_dir).unwrap_or_else(|e| {
            eprintln!("vmaf purge: {e}");
            0
        })
    } else {
        0
    };
    // Same open/Alt maintain pass: mark remaining sidecars Hidden (Windows DOS attr).
    let vmaf_hidden = if purge_unused_vmaf && output_ok {
        hide_vmaf_sidecars(output_dir).unwrap_or_else(|e| {
            eprintln!("vmaf hide: {e}");
            0
        })
    } else {
        0
    };
    let input_files = if input_ok {
        list_media(input_dir, true)
    } else {
        Vec::new()
    };
    let output_files = if output_ok {
        list_media(output_dir, false)
    } else {
        Vec::new()
    };
    let (input_bytes, input_sizes) = GigaMuxApp::file_size_map(&input_files);
    let (output_bytes, output_sizes) = GigaMuxApp::file_size_map(&output_files);
    let mut vmaf_sidecars = Vec::new();
    if output_ok {
        if let Ok(entries) = std::fs::read_dir(output_dir) {
            for ent in entries.flatten() {
                let path = ent.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                // Final sidecars only (`….mp4.vmaf.json`); skip `….vmaf.p000of004.json`.
                if !name.ends_with(".vmaf.json") || name.contains(".vmaf.p") {
                    continue;
                }
                let Some(sc) = read_vmaf_sidecar(&path) else {
                    continue;
                };
                let out_name = name
                    .strip_suffix(".vmaf.json")
                    .unwrap_or(&sc.output)
                    .to_string();
                vmaf_sidecars.push((out_name, sc.input, sc.score));
            }
        }
    }
    ListsScanResult {
        gen,
        input_ok,
        output_ok,
        input_files,
        output_files,
        input_bytes,
        output_bytes,
        input_sizes,
        output_sizes,
        vmaf_sidecars,
        vmaf_purged,
        vmaf_hidden,
        // Overwritten by spawn_lists_scan when idle cadence requested this pass.
        idle_chips_only: false,
    }
}

/// Open a path with the OS default handler (same as double-click in Explorer).
/// Reveal the current multi-selection when `clicked` is part of it; otherwise reveal `clicked` alone.
impl GigaMuxApp {
    fn reveal_active_selection(
        &mut self,
        side: FileSide,
        clicked: &str,
        clicked_path: &Path,
    ) -> Result<(), String> {
        let paths: Vec<PathBuf> =
            if self.is_selected(side, clicked) && self.selected.len() > 1 {
                let dir = match side {
                    FileSide::Input => self.prefs.input_dir.clone(),
                    FileSide::Output => self.prefs.output_dir.clone(),
                };
                self.selected_names_ordered()
                    .into_iter()
                    .map(|n| dir.join(n))
                    .collect()
            } else {
                if !self.is_selected(side, clicked) {
                    self.select_file(side, clicked.to_string());
                }
                vec![clicked_path.to_path_buf()]
            };
        reveal_paths_in_os(&paths)
    }
}

/// Open a URL with the OS default browser (`start` / `open` / `xdg-open`).
fn open_url_in_os(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .map_err(|e| format!("start: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("open: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("xdg-open: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let _ = url;
        Err("open URL: unsupported platform".into())
    }
}

fn open_path_in_os(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let path = windows_path_for_shell(path);
        // `start` needs an empty title arg when the path may be quoted/spaced.
        Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn()
            .map_err(|e| format!("start: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let path = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf());
        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("open: {e}"))?;
            return Ok(());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            Command::new("xdg-open")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("xdg-open: {e}"))?;
            return Ok(());
        }
        #[cfg(not(any(target_os = "macos", unix)))]
        {
            let _ = path;
            Err("open not supported on this OS".into())
        }
    }
}

/// Reveal one or more paths in the OS file browser (multi-select when same parent folder).
fn reveal_paths_in_os(paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        // Keep mapped letter drives (Z:\…) — canonicalize() would rewrite them to UNC.
        let paths: Vec<PathBuf> = paths.iter().map(|p| windows_path_for_shell(p)).collect();
        if paths.len() == 1 {
            return reveal_one_in_os_windows(&paths[0]);
        }
        let folder = paths[0]
            .parent()
            .ok_or_else(|| "reveal: no parent folder".to_string())?
            .to_path_buf();
        // Drop anything that is not a sibling of the first path (shouldn't happen for one pane).
        let siblings: Vec<PathBuf> = paths
            .iter()
            .filter(|p| p.parent() == Some(folder.as_path()))
            .cloned()
            .collect();
        if siblings.is_empty() {
            return reveal_one_in_os_windows(&paths[0]);
        }
        return reveal_many_in_os_windows(&folder, &siblings);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let path = paths[0]
            .canonicalize()
            .unwrap_or_else(|_| paths[0].clone());
        #[cfg(target_os = "macos")]
        {
            // Finder `open -R` is single-item; reveal the primary and leave multi for Windows Shell.
            Command::new("open")
                .args(["-R", &path.to_string_lossy()])
                .spawn()
                .map_err(|e| format!("open -R: {e}"))?;
            return Ok(());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let dir = if path.is_dir() {
                path.clone()
            } else {
                path.parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| path.clone())
            };
            Command::new("xdg-open")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("xdg-open: {e}"))?;
            return Ok(());
        }
        #[cfg(not(any(target_os = "macos", unix)))]
        {
            let _ = path;
            Err("reveal not supported on this OS".into())
        }
    }
}

/// Absolute path for Shell/Explorer without resolving mapped drives to UNC.
/// Strips `\\?\` / `\\?\UNC\` so ILCreateFromPathW / `start` accept the string.
#[cfg(target_os = "windows")]
fn windows_path_for_shell(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    PathBuf::from(strip_win_extended_prefix(&abs.to_string_lossy()))
}

/// `\\?\C:\…` → `C:\…`, `\\?\UNC\server\share` → `\\server\share`.
#[cfg(any(test, target_os = "windows"))]
fn strip_win_extended_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

#[cfg(target_os = "windows")]
fn path_to_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Windows: single item via absolute PIDL (`cidl == 0`).
#[cfg(target_os = "windows")]
fn reveal_one_in_os_windows(path: &Path) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    let wide = path_to_wide(path);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let item = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        if item.is_null() {
            return Err(format!("reveal: could not resolve {}", path.display()));
        }
        let hr = SHOpenFolderAndSelectItems(item, None, 0);
        ILFree(Some(item));
        hr.map_err(|e| format!("reveal: {e}"))
    }
}

/// Windows: select many siblings in one Explorer window (`SHOpenFolderAndSelectItems` + relative PIDLs).
#[cfg(target_os = "windows")]
fn reveal_many_in_os_windows(folder: &Path, files: &[PathBuf]) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        ILCreateFromPathW, ILFindLastID, ILFree, SHOpenFolderAndSelectItems,
    };

    let folder_wide = path_to_wide(folder);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let folder_pidl = ILCreateFromPathW(PCWSTR(folder_wide.as_ptr()));
        if folder_pidl.is_null() {
            return Err(format!("reveal: could not resolve folder {}", folder.display()));
        }

        // Absolute child PIDLs must stay alive: ILFindLastID returns a pointer into each.
        let mut abs_pidls = Vec::with_capacity(files.len());
        let mut rel_pidls: Vec<*const windows::Win32::UI::Shell::Common::ITEMIDLIST> =
            Vec::with_capacity(files.len());
        for f in files {
            let wide = path_to_wide(f);
            let abs = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
            if abs.is_null() {
                continue;
            }
            let rel = ILFindLastID(abs);
            if rel.is_null() {
                ILFree(Some(abs));
                continue;
            }
            rel_pidls.push(rel);
            abs_pidls.push(abs);
        }

        let result = if rel_pidls.is_empty() {
            Err("reveal: could not resolve any selected files".into())
        } else {
            SHOpenFolderAndSelectItems(folder_pidl, Some(&rel_pidls), 0)
                .map_err(|e| format!("reveal: {e}"))
        };

        for abs in abs_pidls {
            ILFree(Some(abs));
        }
        ILFree(Some(folder_pidl));
        result
    }
}

impl eframe::App for GigaMuxApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Keep rfd parent in sync with the live eframe window before any picker runs this frame.
        self.cache_dialog_parent(frame);
        self.try_center_main_once(ctx);
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(err) = self.tray.tick(ctx, frame, self.prefs.minimize_to_tray) {
            self.prefs.minimize_to_tray = false;
            let _ = prefs::save(&self.prefs);
            self.push_session(err);
        }
        self.poll_events(ctx);
        self.poll_probe_events(ctx);
        // Keep elapsed / ETA labels ticking while encode bars are visible.
        if self.encode_progress.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        #[cfg(windows)]
        {
            // Green Win10 taskbar fill tracks the same overall batch fraction as the UI bar.
            let frac = self.encode_progress.as_ref().map(|p| p.batch_frac());
            if frac.is_some() {
                taskbar_progress::sync(frame, frac);
                self.taskbar_showing = true;
            } else if self.taskbar_showing {
                taskbar_progress::sync(frame, None);
                self.taskbar_showing = false;
            }
        }
        self.tick_delete_queue(ctx);
        self.tick_history_nav(ctx);
        self.poll_dnd_folder(ctx);
        self.poll_lists_refresh(ctx);
        self.poll_preview_cache(ctx);
        self.poll_preview_cache_save(ctx);
        // Pref-armed idle pass: silent Check → filtered VMAF (no purge window).
        // Wake when the next due Instant arrives even if the UI is otherwise idle.
        if self.prefs.auto_vmaf_when_idle && self.auto_vmaf_armed {
            if let Some(due) = self.auto_vmaf_due_at {
                let now = Instant::now();
                if now < due {
                    ctx.request_repaint_after(due.saturating_duration_since(now));
                }
            }
        }
        self.try_start_auto_vmaf();
        self.tick_idle_list_refresh(ctx);
        // Suspend live ffmpeg on user input; resume after 1 s system idle.
        self.tick_ffmpeg_idle_pause();
        // While hidden, egui input still holds the last shown frame's key presses.
        #[cfg(any(windows, target_os = "linux"))]
        if self.tray.hidden() {
            return;
        }
        self.handle_shortcuts(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.ui_menu(ui);
        // Bottom panels stack upward: log first (edge), then progress above it.
        self.ui_log_panel(ui);
        self.ui_progress_panel(ui);

        egui::CentralPanel::default().show(ui, |ui| {
            let total = ui.available_size();
            let (in_w, center_w, out_w, content_w) = self.column_widths(total.x);
            let scroll = content_w > total.x + 0.5;

            let mut show_cols = |ui: &mut egui::Ui| {
                let in_size = egui::vec2(in_w, total.y);
                let in_resp = ui.allocate_ui_with_layout(
                    in_size,
                    egui::Layout::bottom_up(egui::Align::Min),
                    |ui| {
                        // Index / selected total+compare + bulk folder total under the list.
                        self.ui_folder_footer(ui, FileSide::Input);
                        let files = self.input_files.clone();
                        let dir = self.prefs.input_dir.clone();
                        self.ui_folder_pane(ui, "Input", &dir, true, &files);
                        // allocate_ui shrink-wraps; claim the full column so DnD hits empty space too.
                        ui.expand_to_include_rect(ui.max_rect());
                    },
                );
                self.input_rect = Some(in_resp.response.rect);
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(center_w, total.y),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        // Hard-cap so long ffprobe/thumb errors wrap instead of stretching the column.
                        ui.set_width(center_w);
                        ui.set_max_width(center_w);
                        self.ui_center(ui);
                    },
                );
                ui.separator();
                let out_size = egui::vec2(out_w, total.y);
                let out_resp = ui.allocate_ui_with_layout(
                    out_size,
                    egui::Layout::bottom_up(egui::Align::Min),
                    |ui| {
                        // Selected compare (when Output is active) plus bulk folder vs Input.
                        self.ui_folder_footer(ui, FileSide::Output);
                        let files = self.output_files.clone();
                        let dir = self.prefs.output_dir.clone();
                        self.ui_folder_pane(ui, "Output", &dir, false, &files);
                        ui.expand_to_include_rect(ui.max_rect());
                    },
                );
                self.output_rect = Some(out_resp.response.rect);
            };

            if scroll {
                egui::ScrollArea::horizontal()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_width(content_w);
                        ui.horizontal(|ui| show_cols(ui));
                    });
            } else {
                ui.horizontal(|ui| show_cols(ui));
            }
        });

        // After pane rects are set — DnD needs them, and paints a foreground overlay.
        self.handle_folder_dnd(&ctx);

        self.ui_settings(&ctx);
        self.ui_worker_yaml_prompt(&ctx);
        self.ui_alert_prompt(&ctx);
        self.ui_purge_prefs_prompt(&ctx);
        self.ui_check_prompt(&ctx);
        self.ui_flamenco_submit_prompt(&ctx);
        self.ui_farm_panel(&ctx);
        self.poll_farm_panel(&ctx);
        self.ui_recycle_delete_prompt(&ctx);
        self.ui_permanent_delete_prompt(&ctx);
    }

    fn on_exit(&mut self) {
        // Stop preview workers from starting new probes; tree-kill in-flight ffprobe/ffmpeg (and encode root).
        self.cache_gen.fetch_add(1, Ordering::Relaxed);
        self.resume_ffmpeg_if_suspended();
        self.cancel.store(true, Ordering::Relaxed);
        begin_tool_shutdown();
        let _ = prefs::save(&self.prefs);
        self.save_preview_cache_to_disk();
    }
}

#[cfg(test)]
mod path_shell_tests {
    use super::strip_win_extended_prefix;

    #[test]
    fn strip_extended_keeps_drive_and_unc() {
        assert_eq!(
            strip_win_extended_prefix(r"\\?\Z:\Videos\clip.mp4"),
            r"Z:\Videos\clip.mp4"
        );
        assert_eq!(
            strip_win_extended_prefix(r"\\?\UNC\server\share\clip.mp4"),
            r"\\server\share\clip.mp4"
        );
        assert_eq!(
            strip_win_extended_prefix(r"Z:\Videos\clip.mp4"),
            r"Z:\Videos\clip.mp4"
        );
    }
}
