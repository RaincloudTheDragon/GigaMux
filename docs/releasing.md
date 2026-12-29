# Releasing GigaMux

Windows x64 is the official desktop target. A GitHub Release ships an MSI installer and an unzip-and-run zip, both with Flamenco helpers under `helpers/`. Checksums are in `SHA256SUMS.txt`.

The version lives in `[workspace.package] version` in the root [`Cargo.toml`](../Cargo.toml). Tags are `v` plus that version (`v0.1.0-alpha.1`). A suffix such as `-alpha.1` marks the GitHub Release as a prerelease. MSI `ProductVersion` is numeric only, so `0.1.0-alpha.1` installs as `0.1.0`.

## Cutting a release

1. **Bump the version** on `main` (`Cargo.toml` + `Cargo.lock`).
2. **Tag and push** `v<version>` (for the first alpha: `v0.1.0-alpha.1`). `.github/workflows/release.yml` builds the Linux helper, packages Windows, and opens a **draft** release.
3. **Wait for the draft.** Download the MSI and zip from the draft (or from the Actions artifacts if you ran the workflow by hand).
4. **Check it.** Unzip: `GigaMux.exe`, `LICENSE`, `helpers/gigamux-check.exe`, `helpers/gigamux-check` at the zip root. Confirm `SHA256SUMS.txt`. Double-click the MSI: Only for me is the default (`%LOCALAPPDATA%\Programs\GigaMux`); Everyone installs to `Program Files\GigaMux`. ffmpeg must still be on `PATH`. Silent `msiexec /qn` is per-user unless `ALLUSERS=1`.
5. **Publish** the draft in the GitHub UI.

`workflow_dispatch` builds the same packages and uploads Actions artifacts only; it does not create a release.

Pushing another commit to the same tag is not supported. Bump the version for the next build.

## Local package (Windows)

Need WiX v5 and a Linux `gigamux-check` binary (CI builds that helper on Ubuntu):

```powershell
dotnet tool install --global wix --version 5.0.2
pwsh packaging/windows/package.ps1 -LinuxHelper path\to\gigamux-check
```

Output lands in `dist/release/`. Alpha builds are unsigned.
