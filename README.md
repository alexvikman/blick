<p align="center">
  <img src="assets/icon.png" alt="Blick" width="128" height="128" />
</p>

<h1 align="center">Blick</h1>

<p align="center">
  A fast, 100% native GPU-rendered <strong>Apple Remote Desktop (ARD)</strong> and <strong>macOS Screen Sharing (<code>RFB 003.889</code>)</strong> client for <strong>macOS</strong> and <strong>Windows</strong>, built in Rust with <strong>GPUI</strong> (Metal + CoreText on macOS, Direct3D 11 + DirectWrite on Windows).
</p>

<p align="center">
  <a href="https://github.com/alexvikman/blick/actions/workflows/ci.yml"><img src="https://github.com/alexvikman/blick/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
</p>

## Features

- **Full Native `RFB 003.889` & ARD Engine (`blick-rfb`, `#![forbid(unsafe_code)]`)**:
  - **Modern Authentication & Record Encryption**: Pure-Rust **RSA-Protected SRP (`Type 33`)** with **TOFU SHA-256 host-key pinning** and pre-credential key-change warnings, **SRP-6a (`Type 36`)**, **ARD Diffie-Hellman (`Type 30`)**, interactive **Ask-for-Permission (`Type 31`/`32`)**, classic VNC DES (`Type 2`) fallback, and **AES-128-CBC + SHA-1** record-layer encryption (`0x44f`).
  - **High Performance 60 fps Video + Audio (`1010` / `0x1c` UDP SRTP)**:
    - **macOS**: Hardware VideoToolbox HEVC & H.264 decoding with zero-copy `IOSurface` Metal surfaces (`420f`), native **10-bit EDR (`P010` / `x420` via `AVSampleBufferDisplayLayer`)** on Apple XDR/EDR displays, and CoreAudio AAC-ELD stereo audio playback.
    - **Windows**: Zero-reorder low-latency Media Foundation H.264 (SPS VUI patching + `ICodecAPI` low-latency mode) and optional hardware HEVC decoding with **16-wide AVX2** full-range BT.709/BT.601 NV12→BGRA conversion, lock-free adaptive tile diffing, queue coalescing, SPS display-aperture cropping, 256×256 dirty-tile Direct3D 11 uploads, and WASAPI AAC-ELD audio with automatic device-change recovery.
    - **SRTP Transport**: 8-block batched AES-256-CTR + pre-hashed HMAC-SHA1-80, 64-packet RFC 3711 sliding replay window, UDP burst draining, out-of-order RTP reassembly, and fast PLI recovery.
  - **Standard RFB Fast Path**: Apple **`0x3f3` Adaptive DCT** + rolling tile cache, `0x3ea` RGB555 zlib, `Raw`, `CopyRect`, `RRE`, `Hextile`, `Zlib`, `ZRLE`, and `Tight` (with JPEG), presented via **ARM64 NEON zero-copy Metal NV12** on macOS and dirty-tile D3D11 quads on Windows.
  - **Window-Matched Retina Virtual Displays (`0x1d`)**: Share the Mac's physical screen or spin up **1 or 2 virtual Retina displays** matched to your window size, including a **dedicated pop-out window** for Virtual Display #2 (`video2_port`).
  - **Native Port-5900 File Transfer & Window-Aware Drag-and-Drop (`0x22`, `0x20`, `0x1e`)**: Drag files directly from macOS Finder or Windows Explorer into remote Mac windows/folders (and back) over port `5900` without SSH enabled, with 32 KiB encrypted chunking.
  - **Rich Two-Way Clipboard (`0x1f`)**: Seamless bidirectional sync of text and PNG/TIFF/JPEG/BMP images on focus, window activation, and paste chords.
  - **Native Mac Input, Gestures & Session Controls**: `0x17` hardware `CGKeyCode` keystrokes, `0x455`/`0x1a` keyboard layout sync, trackpad scroll/momentum phases and pinch-to-zoom, `0x26` raw HID media keys (volume, playback, brightness), true server-side **Curtain Mode (`0x0c`)**, Observe-mode **Assist Cursor (`0x16`)**, low-level Windows `Win`→`Cmd` & Swedish `AltGr` capture, and one-click Mac shortcut chords.
- **Encrypted Cross-Device Sync Vault (`blick-vault`)**:
  - File-per-Mac encrypted storage (`Argon2id` + `XChaCha20-Poly1305`, `.blick` files) built for iCloud Drive, Dropbox, OneDrive, Syncthing, or Git, storing credentials and pinned RSA host-key fingerprints with live directory watching and per-OS plaintext overrides (`os/macos.json`, `os/windows.json`).
  - macOS Keychain & Windows Credential Manager integration for seamless unlock, dual LAN + VPN hostnames per Mac, and memory zeroization on lock/drop.
- **Discovery, Live Observe Grid, SSH Tunnel, Wake-on-LAN & SFTP (`blick-net`)**:
  - Zero-config **mDNS / Bonjour** LAN discovery (`_rfb._tcp.local.`) on both macOS and Windows.
  - **Live Observe Grid** (`Cmd+G` / `Ctrl+Shift+G`): monitor multiple pinned Macs simultaneously in low-bandwidth read-only thumbnails with 1-click **Take Control** or **Pop Out Window**.
  - **Built-in Encrypted SSH Tunnel (`russh`) & SFTP Browser**: optional RFB-over-SSH tunneling (`known_hosts` TOFU) and SFTP v3 directory browsing alongside native port-5900 RFB File Copy.
  - **Wake-on-LAN & `blick://` URLs**: UDP magic packets plus `blick://connect/<host>[:port]?user=<u>`, `blick://host/<name>?vpn=1`, and `blick://observe`.
- **Clean Native Workspace, Overlay Controls & Diagnostics**:
  - Seamless titlebar + collapsible hardware-icon sidebar rail with **System Default / Light / Dark** appearance tracking, persistent scaling preferences, and pixel-exact mouse drag text selection.
  - Non-resizing **Controls & Diagnostics** overlay drawer with live SRTP/RFB pipeline telemetry, one-click profiler recording (`latest.jsonl` / `latest-summary.txt`), and Diagnostic Snapshot copy.
- **In-App Self-Updater**:
  - Built-in **Stable** and **Nightly** update channels with SHA-256 checksum & Ed25519 signature verification for macOS `.app` bundles and Windows `.msi` / portable installs.

## Build, Run & Diagnostics

```bash
# Run locally (add `--features blick-app/runtime-shaders` on macOS without Xcode Metal Toolchain)
cargo run -p blick-app --features blick-app/runtime-shaders

# Run with built-in debug logging (`debug.log`) and flight-recorder profiler (`profiles/latest*.{jsonl,txt}`)
cargo run --release -p blick-app -- --debug --profile

# Run headless live benchmark / protocol probe or self-check invariants against a Mac configured in `.env`
cargo run --release -p blick-app -- --probe --mode=both --duration=8
cargo run --release -p blick-app -- --probe --self-check

# Run Docker interop & network-chaos probe (TigerVNC, OpenSSH/SFTP, isolated SSH tunnel, MITM refusal, tc netem, WoL)
./ci/docker-probe/run.sh

# Run full lint, test, and script verification suite
./ci/check.sh

# Build macOS .app bundle / DMG installer
./scripts/bundle-macos.sh --release --dmg dist/Blick-macos-arm64.dmg
```

## Protocol & Architecture Docs

- [RFB 003.889 Protocol Roadmap](docs/rfb-003889-roadmap.md)
- [RFB 003.889 Extensions, FileCopy Limits, Windows Media Pipeline & macOS 10-Bit EDR](docs/rfb-003889-extensions-and-edr.md)

## Nightly Builds

Every push to `main` automatically builds and publishes Nightly pre-releases for **macOS (Apple Silicon `.dmg` / `.app.zip`)** and **Windows (`x86_64` `.msi` installer / portable `.zip`)** under [GitHub Releases](https://github.com/alexvikman/blick/releases).

## License

MIT — see [LICENSE](LICENSE).
