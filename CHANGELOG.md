## [v0.1.0-alpha.1] - 2026-12-29

### Features

- Initial alpha release: visually lossless bulk re-encode of OBS recordings and Twitch VODs (CQ0 / CRF0, optional Maxrate, GigaMux Target from the source average bitrate)
- Encode, Check, Test mode (2–4 slots), and VMAF; AV1 / HEVC / VP9 / H.264 with optional NVENC / QSV
- Flamenco farm submit, Deploy of `GigaMux.js` and `gigamux-check` helpers, and Probe Farm
- Windows MSI (per-user default, Everyone optional) and unzip zip; Linux tarball, AppImage, and Arch `gigamux-bin` package
- Minimize to tray on Windows and Linux