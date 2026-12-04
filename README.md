# HomeLook

All-in-one open-source remote desktop carrier built on **EasyTier** (LGPL-3.0) + **MoonlightWeb** (GPL-3.0), packaged into a single Tauri v2 desktop client for **Windows** and **macOS**.

## Features

- **Single Installer, Single Tray**: Installs and orchestrates `easytier-core` + `MoonlightWeb` behind one unified system tray icon.
- **Zero-Account P2P Mesh**: Deterministic `/24` isolated subnets derived from a 9-digit Device Code + 6-char Passcode, supporting IPv6 P2P hole-punching with automatic `--no-tun` fallback.
- **Dual-Role Carrier**:
  - **Host Mode**: Exposes a conflict-free `10.{64..123}.{1..253}.1` mesh endpoint, automatically pairs/bridges MoonlightWeb on port `48443`, and serves an HMAC-authenticated handshake endpoint on `48444`.
  - **Controller Mode**: Joins the remote Host's isolated subnet, performs HMAC handshake + SHA-256 TLS certificate pinning, bridges WebSocket/HTTP over localhost for secure-context WebCodecs/PointerLock without browser certificate warnings, and opens a dedicated streaming window.
- **Mobile Ready**: Displays a QR code and connection credentials (`network_name`, `network_secret`, URL, PIN) for iOS/Android EasyTier + Safari/Chrome fullscreen PWA access.

## Repository Layout

- `src/` — **React 19 + TypeScript + Vite + Tailwind CSS v4 + Konsta UI v5** adaptive UI (Apple Liquid Glass, Google Material Design 3, Windows 11 Fluent Mica).
- `src-tauri/` — Tauri v2 Rust backend (`protocol.rs`, `host.rs`, `proxy.rs`, `tray.rs`, `lib.rs`).
- `scripts/gen_icons.py` — Pure stdlib icon generator (`ico`, `icns`, `png`).
- `.github/workflows/` — Cloud-first CI (`check.yml` on Ubuntu 1x; `package.yml` on Windows & macOS).

## License

GNU General Public License v3.0 (`LICENSE`). See `COPYRIGHT.md` for upstream attributions.
