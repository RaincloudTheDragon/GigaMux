//! Publish the live ffmpeg root PID so the UI can Shutter-style suspend/resume/kill it.
//!
//! Chocolatey ShimGen `ffmpeg.exe` spawns a real encoder as a child. `Child::kill` alone often terminates only the shim and orphans the worker — always prefer [`kill_process_tree`].
//!
//! Preview-cache / probe paths use [`command_output`] so short-lived ffprobe/ffmpeg PIDs are registered and [`begin_tool_shutdown`] can tree-kill them on window close (ExitProcess does not unwind worker threads, so untracked `.output()` children otherwise hold files open).

use std::collections::HashSet;
use std::io;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

/// Root PID of the ffmpeg currently owned by encode/VMAF (`0` = none).
static ACTIVE_ROOT_PID: AtomicU32 = AtomicU32::new(0);

/// Set once during app teardown; [`command_output`] refuses new spawns.
static TOOLS_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// In-flight ffprobe/ffmpeg PIDs from [`command_output`] (preview enrich, thumbs, peeks).
static TOOL_PIDS: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Register `pid` as the active ffmpeg until [`ActiveFfmpegGuard`] drops.
pub fn set_active_ffmpeg_pid(pid: u32) {
    ACTIVE_ROOT_PID.store(pid, Ordering::SeqCst);
}

/// Clear only if `pid` is still the registered root (ignore stale clears).
pub fn clear_active_ffmpeg_pid(pid: u32) {
    let _ = ACTIVE_ROOT_PID.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
}

/// Current encode/VMAF ffmpeg root PID, if any.
pub fn active_ffmpeg_pid() -> Option<u32> {
    match ACTIVE_ROOT_PID.load(Ordering::SeqCst) {
        0 => None,
        p => Some(p),
    }
}

/// Force-kill `pid` and its descendants (Windows: `taskkill /T /F`).
pub fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // Best-effort process-group kill when we spawned with a new session (encode/VMAF do not today).
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Tree-kill then `Child::kill`/`wait` (cancel paths).
pub fn force_kill_child(child: &mut Child) {
    let pid = child.id();
    kill_process_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
}

/// Like [`Command::output`], but registers the child so [`begin_tool_shutdown`] can kill it.
pub fn command_output(cmd: &mut Command) -> io::Result<Output> {
    if TOOLS_SHUTDOWN.load(Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "gigamux shutting down",
        ));
    }
    // Match `Command::output()`: capture stdout/stderr; leave stdin as the caller configured.
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let pid = child.id();
    // Race: shutdown began between the check and spawn; kill immediately.
    if TOOLS_SHUTDOWN.load(Ordering::SeqCst) {
        force_kill_child(&mut child);
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "gigamux shutting down",
        ));
    }
    if let Ok(mut set) = TOOL_PIDS.lock() {
        set.insert(pid);
    }
    let out = child.wait_with_output();
    if let Ok(mut set) = TOOL_PIDS.lock() {
        set.remove(&pid);
    }
    out
}

/// Stop accepting new tool spawns; tree-kill in-flight preview tools and the encode/VMAF root.
///
/// Call from UI `on_exit` (and bump preview `cache_gen` first so workers stop queueing).
pub fn begin_tool_shutdown() {
    TOOLS_SHUTDOWN.store(true, Ordering::SeqCst);
    let pids: Vec<u32> = TOOL_PIDS
        .lock()
        .map(|set| set.iter().copied().collect())
        .unwrap_or_default();
    for pid in pids {
        kill_process_tree(pid);
    }
    if let Some(pid) = active_ffmpeg_pid() {
        kill_process_tree(pid);
    }
}

/// Windows: put this process in a job with `KILL_ON_JOB_CLOSE` so ffmpeg/ffprobe die if the process exits without unwinding (Task Manager, crash).
///
/// Handle is intentionally leaked until process teardown; that close is what triggers the kill.
pub fn install_kill_on_close_job() {
    #[cfg(windows)]
    windows_kill_on_close_job();
}

#[cfg(windows)]
fn windows_kill_on_close_job() {
    // Minimal kernel32 FFI; avoid a windows-sys dep for one startup call.
    #[repr(C)]
    struct IoCounters {
        read_op: u64,
        write_op: u64,
        other_op: u64,
        read_x: u64,
        write_x: u64,
        other_x: u64,
    }
    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    type Handle = *mut core::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut core::ffi::c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: i32,
            info: *mut core::ffi::c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
    }

    unsafe {
        let job = CreateJobObjectW(core::ptr::null_mut(), core::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: ExtendedLimitInformation = core::mem::zeroed();
        info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&mut info as *mut ExtendedLimitInformation).cast(),
            core::mem::size_of::<ExtendedLimitInformation>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return;
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            // Already in a non-nested job (some IDEs/launchers); PID tracking + on_exit still apply.
            CloseHandle(job);
            return;
        }
        // Leak `job` until process exit so KILL_ON_JOB_CLOSE fires when the handle is closed by the kernel.
        let _ = job;
    }
}

/// RAII: publish PID while the Child lives; clear on drop (cancel, exit, or panic).
pub struct ActiveFfmpegGuard {
    pid: u32,
}

impl ActiveFfmpegGuard {
    pub fn new(pid: u32) -> Self {
        set_active_ffmpeg_pid(pid);
        Self { pid }
    }
}

impl Drop for ActiveFfmpegGuard {
    fn drop(&mut self) {
        clear_active_ffmpeg_pid(self.pid);
    }
}

/// `Child` that tree-kills on drop if still running (shim orphans / panic / forgotten cancel).
pub struct TrackedFfmpegChild {
    child: Child,
}

impl TrackedFfmpegChild {
    pub fn new(child: Child) -> Self {
        Self { child }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn stderr(&mut self) -> &mut Option<std::process::ChildStderr> {
        &mut self.child.stderr
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub fn force_kill(&mut self) {
        force_kill_child(&mut self.child);
    }
}

impl Drop for TrackedFfmpegChild {
    fn drop(&mut self) {
        // If we already waited, try_wait returns Some and we leave the corpse alone.
        match self.child.try_wait() {
            Ok(None) => force_kill_child(&mut self.child),
            _ => {}
        }
    }
}
