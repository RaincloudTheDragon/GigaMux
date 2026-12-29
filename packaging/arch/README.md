# Arch packages

Two recipes live here. Neither is published to the AUR yet.

| Directory | Package | What it does |
| --- | --- | --- |
| [`gigamux/`](gigamux/) | `gigamux` | Builds from the GitHub tag (`makedepends`: `cargo`, `git`) |
| [`gigamux-bin/`](gigamux-bin/) | `gigamux-bin` | Installs the official prebuilt tarball (`*-bin` = upstream binaries, no compile) |

Arch `pkgver` cannot contain `-`, so `0.1.0-alpha.1` becomes `0.1.0.alpha.1`. Both packages install `/usr/bin/gigamux` and helpers under `/usr/lib/gigamux/helpers/`. `ffmpeg` is a host dependency; VMAF needs `libvmaf`.

`gigamux-bin` ships both Flamenco helpers from the official tarball (`gigamux-check` and `gigamux-check.exe`). The source `gigamux` package builds the Linux helper only; Flamenco Deploy also needs `gigamux-check.exe` for Windows workers — copy that from a Windows release or from `gigamux-bin` if you build from source.

```sh
cd packaging/arch/gigamux      # or gigamux-bin
makepkg -si
```

GitHub Releases also attach `gigamux-bin-<pkgver>-1-x86_64.pkg.tar.zst` for `sudo pacman -U`.

## Submit to the AUR later

Need an [AUR](https://aur.archlinux.org) account and SSH key. After the GitHub tag and Release assets exist, replace `SKIP` in each PKGBUILD with real `sha256sums`, then:

```sh
git clone ssh://aur@aur.archlinux.org/gigamux.git aur-gigamux
cp packaging/arch/gigamux/PKGBUILD aur-gigamux/
cd aur-gigamux
makepkg --printsrcinfo > .SRCINFO
git add PKGBUILD .SRCINFO
git commit -m 'gigamux 0.1.0.alpha.1'
git push
```

Repeat with `aur.archlinux.org/gigamux-bin.git` for the prebuilt package.
