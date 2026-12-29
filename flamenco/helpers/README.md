# Flamenco worker helpers

**Deploy GigaMux…** copies these into the Manager install `tools/` folder (alongside `scripts/GigaMux.js`).

| File | Platform |
| --- | --- |
| `gigamux-check.exe` | Windows workers (`ensure-chunk` / `ensure-out` / `promote-out` / `ensure-vmaf` / `ensure-vmaf-part` / `merge-vmaf` / `final` / `cleanup` / `mux-alpha-webm` / `farm-probe`) |
| `gigamux-check` | Linux workers (ELF, no extension) |

## End users (release)

App releases ship both binaries next to the GUI:

```
GigaMux.exe          # Windows zip / MSI
gigamux              # Linux tarball / AppImage
helpers/
  gigamux-check.exe
  gigamux-check
```

Linux packages keep `helpers/` next to the real binary (tarball, AppImage) or under `/usr/lib/gigamux/helpers/` (pacman / `gigamux-bin`).

Use **Settings → Files → Deploy GigaMux…** and pick the Manager install folder (`flamenco-manager.yaml`). No `cargo build` required.

Deploy defaults **Worker check helper** to `{ManagerInstall}/tools/gigamux-check` (two-way rewritten). That assumes the Manager install is on shared storage. Override in Settings → Files if helpers live on another shared path. Windows uses `gigamux-check.exe`; Linux uses the extensionless ELF — both are written; the job path has no `.exe`.

## Maintainers / from-source

`cargo run` / `cargo build -p GigaMux` rebuilds the **host** helper into this folder (gitignored) via `apps/GigaMux/build.rs` (nested cargo uses `target/helpers/` so it does not deadlock with the parent build). Matching profile (`debug` vs `--release`).

Linux ELF from Windows (no WSL): set **`GIGAMUX_BUILD_LINUX_HELPER=1`**, then build/run as usual. Needs `cargo install cargo-zigbuild` and zig on `PATH` or `%USERPROFILE%\.local\zig`. Skip all helper builds with `GIGAMUX_SKIP_HELPERS=1`.

**Deploy picks the newest mtime** among search hits; a fresh stage here or `target/…` build beats a stale copy.

Manual (outside `build.rs`; same tools):

```bat
cargo build -p gigamux-check --release
cargo zigbuild -p gigamux-check --release --target x86_64-unknown-linux-gnu
copy target\release\gigamux-check.exe flamenco\helpers\gigamux-check.exe
copy target\x86_64-unknown-linux-gnu\release\gigamux-check flamenco\helpers\gigamux-check
```

CI (`.github/workflows/release.yml`) builds Win + Linux helpers into the Windows zip and MSI (`helpers/` next to `GigaMux.exe`) and the Linux tarball, AppImage, and `gigamux-bin` package.

### Linux `+x` on SMB

Samba `create mask` / `force create mode` of `06xx` strips execute on create (AND-masks away the DOS Archive→owner `+x` mapping). `acl allow execute always = yes` only helps Windows clients run over SMB; it does not set the POSIX bit Linux `execve` needs on the share filesystem. Prefer something like `create mask = 0775` so Windows deploys keep owner `+x`. If a share still uses a `06xx` create mask, fix that or:

```sh
chmod a+x /path/to/Manager/tools/gigamux-check
```
