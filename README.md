# Blick

Blick is a fast, 100% native GPU-rendered **Apple Remote Desktop (ARD)** and **macOS Screen Sharing** client for **macOS** and **Windows**, built in Rust with **GPUI** (Metal + CoreText on macOS, Direct3D 11 + DirectWrite on Windows).

[![CI](https://github.com/alexvikman/blick/actions/workflows/ci.yml/badge.svg)](https://github.com/alexvikman/blick/actions/workflows/ci.yml)

## Features

- **Native Apple Remote Desktop & RFB 3.8 / 3.889 (`blick-rfb`)**:
  - **ARD Diffie-Hellman (Security Type 30)** for signing in directly with a regular macOS username and password, plus classic VNC DES (**Type 2**) fallback.
  - Full decoder suite: `Raw`, `CopyRect`, `RRE`, `Hextile`, `Zlib`, `ZRLE`, and `Tight` (including JPEG compression for smooth VPN sessions), plus `RichCursor`, `CursorWithAlpha`, `DesktopSize`, `ExtendedDesktopSize`, `ContinuousUpdates`, and two-way clipboard sync.
  - **Dirty-Tile GPU Rendering**: 256×256 BGRA8888 dirty-tile tracking uploads only changed screen regions to Metal / Direct3D 11 with strict texture cleanup.
  - **Adaptive Quality & Multi-Display**: Automatic LAN (`LAN Crisp`) vs. VPN (`VPN Balanced`) encoding adaptation, `Fit` / `1:1 Native` scaling, multi-monitor display switching, Privacy Curtain overlay, and a one-click macOS **Special Keys** chord bar (`⌘ Space`, `⌘ Tab`, `⌘ ⌥ Esc`, `⌃ ⌘ Q`, Mission Control, Screenshot).
  - **Mac & Windows Ergonomics**: Swedish/Unicode keysym support, **Keyboard Capture** (`Ctrl+Option+G`), and configurable Windows `Ctrl → Command` / `Win → Command` modifier mapping.
- **Encrypted Cross-Device Sync Vault (`blick-vault`)**:
  - File-per-Mac encrypted storage (`Argon2id` + `XChaCha20-Poly1305`, `.blick` files) built for iCloud Drive, Dropbox, OneDrive, Syncthing, or Git, with live directory watching and per-OS plaintext overrides (`os/macos.json`, `os/windows.json`).
  - macOS Keychain & Windows Credential Manager integration for seamless unlock, dual LAN + VPN hostnames per Mac, and memory zeroization on lock/drop.
- **Discovery, Live Observe Grid, SSH Tunnel, Wake-on-LAN & SFTP (`blick-net`)**:
  - Zero-config **mDNS / Bonjour** LAN discovery (`_rfb._tcp.local.`) on both macOS and Windows.
  - **Live Observe Grid** (`Cmd+G` / `Ctrl+Shift+G`): monitor multiple pinned Macs simultaneously in low-bandwidth read-only thumbnails with 1-click **Take Control** or **Pop Out Window**.
  - **Built-in Encrypted SSH Tunnel (`russh`)**: tunnel RFB over SSH with `~/.ssh` keys or password + `known_hosts` TOFU verification.
  - **SFTP File Transfer**: built-in SFTP v3 modal to browse, upload, and download files directly to and from remote Macs.
  - **Wake-on-LAN**: send UDP magic packets directly from the Dashboard, Sidebar, or Observe Grid.
  - **`blick://` URL Scheme**: `blick://connect/<host>[:port]?user=<u>`, `blick://host/<name>?vpn=1`, and `blick://observe`.

## Build & Run

```bash
# Run locally (add `--features blick-app/runtime-shaders` on macOS without Xcode Metal Toolchain)
cargo run -p blick-app --features blick-app/runtime-shaders

# Run full lint, test, and script verification suite
./ci/check.sh

# Build macOS .app bundle / DMG installer
./scripts/bundle-macos.sh --release --dmg dist/Blick-macos-arm64.dmg
```

## Nightly Builds

Every push to `main` automatically builds and publishes signed-provenance Nightly pre-releases for **macOS (Apple Silicon `.dmg` / `.app.zip`)** and **Windows (`x86_64` `.zip`)** under [GitHub Releases](https://github.com/alexvikman/blick/releases).

## License

MIT — see [LICENSE](LICENSE).
