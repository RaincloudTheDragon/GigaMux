//! Stage Flamenco `gigamux-check` helpers into `flamenco/helpers/` when GigaMux builds.
//!
//! Nested `cargo` must use a **separate** `CARGO_TARGET_DIR`; sharing `target/` with the parent `cargo build -p GigaMux` deadlocks on the workspace lock (looks hung forever).
//!
//! Default: host helper only. Linux ELF (Windows → `cargo zigbuild`) is opt-in via `GIGAMUX_BUILD_LINUX_HELPER=1` (needs `cargo-zigbuild` + zig on PATH or `%USERPROFILE%\.local\zig`).
//! Skip everything with `GIGAMUX_SKIP_HELPERS=1`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    embed_windows_icon();
    // Rebuild when helper or shared core sources change (or skip-env flips).
    println!("cargo:rerun-if-changed=../gigamux-check/src");
    println!("cargo:rerun-if-changed=../gigamux-check/Cargo.toml");
    println!("cargo:rerun-if-changed=../../crates/gigamux-core/src");
    println!("cargo:rerun-if-changed=../../crates/gigamux-core/Cargo.toml");
    println!("cargo:rerun-if-env-changed=GIGAMUX_SKIP_HELPERS");
    println!("cargo:rerun-if-env-changed=GIGAMUX_BUILD_LINUX_HELPER");

    if env::var_os("GIGAMUX_SKIP_HELPERS").is_some() {
        return;
    }
    // Nested cargo invokes must not re-enter this script via a weird dependency edge.
    if env::var_os("GIGAMUX_BUILDING_HELPERS").is_some() {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| manifest_dir.join("../.."));
    let helpers_dir = workspace.join("flamenco/helpers");
    // Isolated from the parent cargo's `target/` so we do not deadlock on the build lock.
    let helper_target = workspace.join("target/helpers");
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".into());
    let release = profile == "release";

    fs::create_dir_all(&helpers_dir).expect("create flamenco/helpers");

    // Host helper (Windows PE or native Linux ELF).
    run_cargo_build(&workspace, &helper_target, None, release);
    let host_name = if cfg!(windows) {
        "gigamux-check.exe"
    } else {
        "gigamux-check"
    };
    copy_helper(
        &helper_target.join(&profile).join(host_name),
        &helpers_dir.join(host_name),
    );

    // Opt-in: Windows → Linux ELF for Deploy to Linux workers.
    if cfg!(windows) && env::var_os("GIGAMUX_BUILD_LINUX_HELPER").is_some() {
        ensure_zig_on_path();
        run_cargo_zigbuild(&workspace, &helper_target, release);
        copy_helper(
            &helper_target
                .join("x86_64-unknown-linux-gnu")
                .join(&profile)
                .join("gigamux-check"),
            &helpers_dir.join("gigamux-check"),
        );
    }
    note_staged_helpers(&helpers_dir);
}

/// `cargo build -p gigamux-check` (optional `--target`) matching the current profile.
fn run_cargo_build(workspace: &Path, target_dir: &Path, target: Option<&str>, release: bool) {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(&cargo);
    cmd.arg("build")
        .arg("-p")
        .arg("gigamux-check")
        .current_dir(workspace)
        .env("GIGAMUX_BUILDING_HELPERS", "1")
        .env("CARGO_TARGET_DIR", target_dir)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if release {
        cmd.arg("--release");
    }
    if let Some(t) = target {
        cmd.arg("--target").arg(t);
    }
    // Drop host cfg bleed that confuses nested builds / zig linker selection.
    scrub_nested_cargo_env(&mut cmd);
    eprintln!(
        "gigamux build.rs: {cargo} build -p gigamux-check (target-dir {})",
        target_dir.display()
    );
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("spawn `{cargo} build -p gigamux-check`: {e}"));
    if !status.success() {
        panic!("`{cargo} build -p gigamux-check` failed ({status}); set GIGAMUX_SKIP_HELPERS=1 to bypass");
    }
}

fn run_cargo_zigbuild(workspace: &Path, target_dir: &Path, release: bool) {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(&cargo);
    cmd.arg("zigbuild")
        .arg("-p")
        .arg("gigamux-check")
        .arg("--target")
        .arg("x86_64-unknown-linux-gnu")
        .current_dir(workspace)
        .env("GIGAMUX_BUILDING_HELPERS", "1")
        .env("CARGO_TARGET_DIR", target_dir)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if release {
        cmd.arg("--release");
    }
    scrub_nested_cargo_env(&mut cmd);
    eprintln!(
        "gigamux build.rs: cargo zigbuild -p gigamux-check --target x86_64-unknown-linux-gnu"
    );
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("spawn `cargo zigbuild` (is cargo-zigbuild installed?): {e}"));
    if !status.success() {
        panic!(
            "`cargo zigbuild -p gigamux-check --target x86_64-unknown-linux-gnu` failed ({status}). \
             Need cargo-zigbuild + zig. Unset GIGAMUX_BUILD_LINUX_HELPER or set GIGAMUX_SKIP_HELPERS=1."
        );
    }
}

fn copy_helper(src: &Path, dest: &Path) {
    fs::copy(src, dest)
        .unwrap_or_else(|e| panic!("copy {} → {}: {e}", src.display(), dest.display()));
}

/// Publish staged helper paths to the app as a normal status, not a cargo warning.
fn note_staged_helpers(dir: &Path) {
    let mut parts = Vec::new();
    for name in ["gigamux-check.exe", "gigamux-check"] {
        let path = dir.join(name);
        if path.is_file() {
            parts.push(path.display().to_string());
        }
    }
    if !parts.is_empty() {
        println!(
            "cargo:rustc-env=GIGAMUX_STAGED_HELPER={}",
            parts.join(" · ")
        );
    }
}

/// Prefer the portable zig used by the prior Windows→Linux helper workflow.
fn ensure_zig_on_path() {
    if which("zig") {
        return;
    }
    let mut candidates = Vec::new();
    if let Ok(home) = env::var("USERPROFILE") {
        candidates.push(PathBuf::from(home).join(r".local\zig"));
    }
    if let Ok(home) = env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".local/zig"));
    }
    for dir in candidates {
        let exe = dir.join(if cfg!(windows) { "zig.exe" } else { "zig" });
        if exe.is_file() {
            let path = env::var_os("PATH").unwrap_or_default();
            let mut new_path = env::split_paths(&path).collect::<Vec<_>>();
            new_path.insert(0, dir);
            // SAFETY: single-threaded build script; PATH only affects child cargo/zig.
            env::set_var("PATH", env::join_paths(new_path).expect("PATH join"));
            return;
        }
    }
    panic!(
        "zig not found (needed for GIGAMUX_BUILD_LINUX_HELPER). \
         Unpack to %USERPROFILE%\\.local\\zig, or unset that env / set GIGAMUX_SKIP_HELPERS=1."
    );
}

fn which(name: &str) -> bool {
    let path = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path) {
        if dir.join(name).is_file() {
            return true;
        }
        if cfg!(windows) && dir.join(format!("{name}.exe")).is_file() {
            return true;
        }
    }
    false
}

/// Stamp the Windows exe with packaging/windows/gigamux.ico. No-op on other hosts.
fn embed_windows_icon() {
    println!("cargo:rerun-if-changed=../../packaging/windows/gigamux.ico");
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../packaging/windows/gigamux.ico");
        res.set("ProductName", "GigaMux");
        res.set(
            "FileDescription",
            "GigaMux visually lossless bulk re-encoder",
        );
        res.compile()
            .unwrap_or_else(|e| panic!("embed gigamux.ico: {e}"));
    }
}

fn scrub_nested_cargo_env(cmd: &mut Command) {
    for key in [
        "CARGO_CFG_TARGET_ARCH",
        "CARGO_CFG_TARGET_ENDIAN",
        "CARGO_CFG_TARGET_ENV",
        "CARGO_CFG_TARGET_FAMILY",
        "CARGO_CFG_TARGET_FEATURE",
        "CARGO_CFG_TARGET_HAS_ATOMIC",
        "CARGO_CFG_TARGET_OS",
        "CARGO_CFG_TARGET_POINTER_WIDTH",
        "CARGO_CFG_TARGET_VENDOR",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "RUSTC",
        "RUSTDOC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
    ] {
        cmd.env_remove(key);
    }
}
