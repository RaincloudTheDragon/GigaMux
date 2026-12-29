# Releasing GigaMux

Windows x64 and Linux x86_64 are the official desktop targets. A GitHub Release ships a Windows MSI and unzip-and-run zip, a Linux tarball and AppImage, and an Arch `gigamux-bin` package. Flamenco helpers sit under `helpers/` next to the portable binaries, or under `/usr/lib/gigamux/helpers/` after `pacman`. Checksums are in `SHA256SUMS.txt`.

The version lives in `[workspace.package] version` in the root [`Cargo.toml`](../Cargo.toml). Tags are `v` plus that version (`v0.1.0-alpha.1`). A suffix such as `-alpha.1` marks the GitHub Release as a prerelease. MSI `ProductVersion` is numeric only, so `0.1.0-alpha.1` installs as `0.1.0`. Arch `pkgver` cannot contain `-`, so the same version becomes `0.1.0.alpha.1` in `gigamux-bin-0.1.0.alpha.1-1-x86_64.pkg.tar.zst`.

Linux GUI builds run on Ubuntu 22.04 (glibc 2.35) so the binary also starts on newer distros. `ffmpeg` stays a host dependency and is not bundled.

## Cutting a release

1. **Bump the version** on `main` (`Cargo.toml` + `Cargo.lock`, `_pkgver` / `pkgver` in [`packaging/arch`](../packaging/arch/), and a new `## [v…]` section at the top of [`CHANGELOG.md`](../CHANGELOG.md)). Push `main`.
2. **Run the Release workflow** from the Actions tab (`workflow_dispatch`). Leave `release_tag` empty to use `v` plus the Cargo version (`v0.1.0-alpha.1`). The workflow builds the Windows helper, packages Linux, packages Windows, builds `gigamux-bin`, writes combined checksums, tags that commit, and opens a **draft** release whose notes are that CHANGELOG section.
3. **Wait for the draft.** Download the assets from the draft release.
4. **Check it.** Windows zip: `GigaMux.exe`, `LICENSE`, `helpers/gigamux-check.exe`, `helpers/gigamux-check` at the zip root. Linux tarball: `gigamux`, `LICENSE`, `helpers/gigamux-check`, `helpers/gigamux-check.exe`. Confirm `SHA256SUMS.txt`. Double-click the MSI: Only for me is the default (`%LOCALAPPDATA%\Programs\GigaMux`); Everyone installs to `Program Files\GigaMux`. AppImage: `chmod +x` and run. Arch: `sudo pacman -U` the `.pkg.tar.zst`. ffmpeg must still be on `PATH`. Silent `msiexec /qn` is per-user unless `ALLUSERS=1`.
5. **Publish** the draft in the GitHub UI.

Pushing a matching `v*` tag still starts the same workflow. The tag must equal `v` plus the Cargo version.

Bump the version for the next build. Re-running the workflow for the same version refreshes the draft.

AUR submit is documented in [`packaging/arch/README.md`](../packaging/arch/README.md). Recipes stay in this repo until they are published.

## Local package (Windows)

Need WiX v5 and a Linux `gigamux-check` binary (CI builds that helper on Ubuntu):

```powershell
dotnet tool install --global wix --version 5.0.2
pwsh packaging/windows/package.ps1 -LinuxHelper path\to\gigamux-check
```

Output lands in `dist/release/`. Alpha builds are unsigned.

## Local package (Linux)

Need a Windows `gigamux-check.exe` (CI builds that helper on Windows) and a Linux host with the GUI libraries:

```sh
GIGAMUX_WINDOWS_HELPER=path/to/gigamux-check.exe ./packaging/linux/package.sh
```

That writes the tarball and AppImage. Build `gigamux-bin` with `makepkg` from [`packaging/arch/gigamux-bin`](../packaging/arch/gigamux-bin/) after the tarball exists (point `source=` at the local file until the GitHub Release is public).
