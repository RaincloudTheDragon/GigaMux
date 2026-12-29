<#
.SYNOPSIS
  Build and package GigaMux for Windows x64.

.DESCRIPTION
  Produces, in $env:DIST (default: dist/release):
    gigamux-<version>-windows-x64.msi   dual-scope installer (WiX v5; per-user default, Everyone optional)
    gigamux-<version>-windows-x64.zip   GigaMux.exe + helpers/ + LICENSE (unzip and run)
    SHA256SUMS.txt                      hashes of the MSI and zip

  The binaries link the C runtime statically (+crt-static), so neither the MSI nor the zip needs the Visual C++ redistributable.

  Needs: Rust (MSVC), the Windows SDK (rc.exe), and WiX v5:
    dotnet tool install --global wix --version 5.0.2

  The Linux helper must already exist (CI builds it on ubuntu). Pass -LinuxHelper or set GIGAMUX_LINUX_HELPER; otherwise flamenco/helpers/gigamux-check is used.

.EXAMPLE
  pwsh packaging/windows/package.ps1 -LinuxHelper _helper_linux/gigamux-check
  pwsh packaging/windows/package.ps1 -SkipBuild -LinuxHelper flamenco/helpers/gigamux-check
#>
param(
  [switch] $SkipBuild,
  [string] $LinuxHelper = ""
)
$ErrorActionPreference = 'Stop'
$Root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

function Invoke-Native([string] $What, [scriptblock] $Block) {
  Write-Output "==> $What"
  & $Block
  if ($LASTEXITCODE -ne 0) { throw "$What failed with exit code $LASTEXITCODE" }
}

# The version lives in one place: [workspace.package] version in the root Cargo.toml.
$Version = $env:GIGAMUX_VERSION
if (-not $Version) {
  $inPkg = $false
  foreach ($line in Get-Content (Join-Path $Root 'Cargo.toml')) {
    if ($line -match '^\s*\[') { $inPkg = ($line.Trim() -eq '[workspace.package]'); continue }
    if ($inPkg -and $line -match '^\s*version\s*=\s*"([^"]+)"') { $Version = $Matches[1]; break }
  }
}
if (-not $Version) { throw 'could not read [workspace.package] version from Cargo.toml' }
# MSI ProductVersion is numeric (major.minor.build); pre-release tags are dropped there.
$MsiVersion = ($Version -split '-')[0]

$Dist = if ($env:DIST) { $env:DIST } else { Join-Path $Root 'dist\release' }
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Root 'target' }
New-Item -ItemType Directory -Force -Path $Dist | Out-Null

if (-not $LinuxHelper) { $LinuxHelper = $env:GIGAMUX_LINUX_HELPER }
if (-not $LinuxHelper) { $LinuxHelper = Join-Path $Root 'flamenco\helpers\gigamux-check' }
if (-not [IO.Path]::IsPathRooted($LinuxHelper)) { $LinuxHelper = Join-Path $Root $LinuxHelper }
if (-not (Test-Path -LiteralPath $LinuxHelper)) { throw "Linux helper missing: $LinuxHelper (build gigamux-check on Linux, or set GIGAMUX_LINUX_HELPER)" }

Write-Output "GigaMux $Version for Windows x64"

if (-not $SkipBuild) {
  # Static CRT: no VC++ redistributable needed. Scoped to the target so host build scripts and proc-macros are unaffected.
  $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
  Invoke-Native 'cargo build (GigaMux + gigamux-check)' {
    cargo build --release --locked -p GigaMux -p gigamux-check
  }
}

$Bin = Join-Path $TargetDir 'release'
foreach ($need in @('GigaMux.exe', 'gigamux-check.exe')) {
  $p = Join-Path $Bin $need
  if (-not (Test-Path -LiteralPath $p)) { throw "missing $p" }
}

# PE machine 0x8664 = AMD64. Subsystem 2 = Windows GUI (no console); gigamux-check stays console (3).
function Get-PeHeader([string] $Path) {
  $bytes = [System.IO.File]::ReadAllBytes($Path)
  $pe = [BitConverter]::ToInt32($bytes, 0x3C)
  return @{ Machine = [BitConverter]::ToUInt16($bytes, $pe + 4); Subsystem = [BitConverter]::ToUInt16($bytes, $pe + 0x5C) }
}
$gui = Get-PeHeader (Join-Path $Bin 'GigaMux.exe')
if ($gui.Machine -ne 0x8664) { throw "GigaMux.exe is for machine 0x$('{0:X}' -f $gui.Machine), expected 0x8664 (x64)" }
if ($gui.Subsystem -ne 2) { throw "GigaMux.exe has PE subsystem $($gui.Subsystem), expected 2 (Windows GUI)" }
$cli = Get-PeHeader (Join-Path $Bin 'gigamux-check.exe')
if ($cli.Machine -ne 0x8664) { throw "gigamux-check.exe is for machine 0x$('{0:X}' -f $cli.Machine), expected 0x8664 (x64)" }
if ($cli.Subsystem -ne 3) { throw "gigamux-check.exe has PE subsystem $($cli.Subsystem), expected 3 (console)" }

$Stage = Join-Path $TargetDir 'windows-package\x64'
Remove-Item -Recurse -Force $Stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $Stage 'helpers') | Out-Null
Copy-Item (Join-Path $Bin 'GigaMux.exe') $Stage
Copy-Item (Join-Path $Root 'LICENSE') $Stage
Copy-Item (Join-Path $Bin 'gigamux-check.exe') (Join-Path $Stage 'helpers\gigamux-check.exe')
Copy-Item -LiteralPath $LinuxHelper (Join-Path $Stage 'helpers\gigamux-check')

# ---- zip: contents at the archive root so unzip-and-run finds helpers/ next to GigaMux.exe --------
$Zip = Join-Path $Dist "gigamux-$Version-windows-x64.zip"
Remove-Item -Force $Zip -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $Zip
$Check = Join-Path $TargetDir 'windows-package\zip-check'
Remove-Item -Recurse -Force $Check -ErrorAction SilentlyContinue
Expand-Archive -Path $Zip -DestinationPath $Check -Force
foreach ($f in @('GigaMux.exe', 'LICENSE', 'helpers\gigamux-check.exe', 'helpers\gigamux-check')) {
  if (-not (Test-Path (Join-Path $Check $f))) { throw "the zip has no $f at its root: $Zip" }
}
Remove-Item -Recurse -Force $Check -ErrorAction SilentlyContinue

# ---- MSI ---------------------------------------------------------------------------------------
$dotnetTools = Join-Path $env:USERPROFILE '.dotnet\tools'
if (Test-Path $dotnetTools) { $env:PATH = "$dotnetTools;$env:PATH" }
if (-not (Get-Command wix -ErrorAction SilentlyContinue)) { throw 'wix not found; install with: dotnet tool install --global wix --version 5.0.2' }

$Msi = Join-Path $Dist "gigamux-$Version-windows-x64.msi"
$Icon = Join-Path $PSScriptRoot 'gigamux.ico'
Invoke-Native 'wix build' {
  wix build (Join-Path $PSScriptRoot 'gigamux.wxs') -arch x64 `
    -d "Version=$MsiVersion" -d "StageDir=$Stage" -d "IconPath=$Icon" `
    -o $Msi
}
Invoke-Native 'MSI shortcut icon validation (ICE50)' {
  wix msi validate $Msi -ice ICE50 -intermediateFolder (Join-Path $Stage 'msi-validation')
}
# wix writes its debug symbols (.wixpdb) next to the MSI; keep them out of the release assets.
Remove-Item -Force -ErrorAction SilentlyContinue ([IO.Path]::ChangeExtension($Msi, '.wixpdb'))

# ---- checksums ---------------------------------------------------------------------------------
$Sums = Join-Path $Dist 'SHA256SUMS.txt'
$lines = foreach ($asset in @($Msi, $Zip)) {
  $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $asset).Hash.ToLowerInvariant()
  '{0}  {1}' -f $hash, [IO.Path]::GetFileName($asset)
}
[IO.File]::WriteAllLines($Sums, $lines)

Get-Item $Msi, $Zip, $Sums | Format-Table Name, Length
