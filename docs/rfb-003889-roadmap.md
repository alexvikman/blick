# RFB 003.889 Protocol Roadmap

This document tracks the planned `RFB 003.889` (macOS Screen Sharing / Apple Remote Desktop) protocol upgrades for Blick. Each item is designed to run natively over the encrypted `RFB 003.889` connection with cross-platform support on macOS and Windows, verified with loopback tests and live `--probe` runs.

---

## Status Overview

| # | Milestone | Status | Primary Crates |
|---|-----------|--------|----------------|
| 1 | Rich Two-Way Clipboard (`0x1f` images + text + focus sync) | **Done** | `blick-rfb`, `blick-app` |
| 2 | Native RFB File Transfer & Drag-and-Drop over Port 5900 (`0x22`) | **Done** | `blick-rfb`, `blick-app` |
| 3 | Hardware Keycodes (`0x17` `CGKeyCode`), Keyboard Source Sync (`0x455`/`0x1a`), & Trackpad Gestures | **Done** | `blick-rfb`, `blick-app` |
| 4 | True Server-Side Curtain Mode (`0x0c`) | **Done** | `blick-rfb`, `blick-app` |
| 5 | High Performance Media Parity (Windows AAC-ELD Audio, Multi-Virtual-Display `video2_port`, HDR 10-bit HEVC, Multi-Tile Decode) | **Done** | `blick-rfb`, `blick-app` |
| 6 | Modern SRP Authentication (Security Type `36`) | **Done** | `blick-rfb` |

---

## 1. Rich Two-Way Clipboard (`0x1f` `PasteboardData`)

**Goal:** Seamless two-way copy/paste of both text and images between macOS and Windows hosts over the encrypted `0x1f` pasteboard channel.

### Scope
- **Inbound (`Mac -> Blick`):**
  - Parse all pasteboard flavors in incoming zlib-compressed `0x1f` archives (`public.png`, `public.tiff`, `public.jpeg`, `public.utf8-plain-text`, `public.file-url`).
  - Prefer `public.png` directly with zero re-encoding; transcode `public.tiff` and `public.jpeg` to PNG for universal macOS and Windows clipboard support.
  - Detect Finder file-copy payloads (`public.file-url`) so file icons are not mistaken for copied images.
  - Emit `RfbEvent::ClipboardImagePng(Vec<u8>)` alongside `RfbEvent::ClipboardText(String)`.
- **Outbound (`Blick -> Mac`):**
  - Read image entries from the OS clipboard (`PNG`, `JPEG`, `TIFF`, `BMP`/`CF_DIB`, `GIF`, `WebP`), transcode non-PNG raster formats (including Windows Snipping Tool `CF_DIB`) to PNG, and pack `public.png` into `0x1f` with fast zlib framing.
  - Enforce a 20 MiB image payload limit inside the 32 MiB pasteboard archive cap.
- **Sync & Echo Prevention:**
  - Automatically sync local clipboard changes to the remote Mac on window activation, canvas focus, and before Paste chords (`Cmd+V` / `Win+V`), so right-click -> Paste also receives the latest clipboard content.
  - Track both local and remote content fingerprints to avoid echo loops and redundant image transcoding.

### Verification
- Unit tests in `blick-rfb` for PNG roundtrip, TIFF/JPEG/BMP -> PNG transcoding, Finder `public.file-url` icon filtering, and oversized payload rejection.
- Encrypted loopback integration test verifying bidirectional `0x1f` PNG transfer.
- Live headless `--probe --clipboard-test` verifying `0x1f` PNG delivery against a real macOS host with zero protocol errors.

---

## 2. Native RFB File Transfer & Drag-and-Drop over Port 5900 (`0x20`)

**Goal:** Copy files to and from the remote Mac directly over port `5900` without requiring SSH / Remote Login (port `22`) to be enabled.

### Scope
- Reverse-engineer the `0x20` (`ServerSentDrag`) and client drag / RFB file-transfer subprotocol framing from macOS Screen Sharing.
- Support dragging local files from macOS Finder or Windows Explorer directly onto the Blick session canvas to drop them into the active remote Mac window/Desktop.
- Support dragging/copying files back from the remote Mac to the local machine.
- Integrate native RFB file transfer into the `Files` drawer so it works automatically even when SSH is disabled, keeping SFTP as an optional directory browser when SSH is available.

### Verification
- Protocol framing unit tests and encrypted loopback transfer tests.
- Live upload/download verification against a real macOS host with Remote Login disabled.

---

## 3. Hardware Keycodes (`0x17` `InputEvent2`), Keyboard Source Sync (`0x455`), & Full Trackpad Gestures

**Goal:** Native-feeling international typing, modifier handling, and trackpad physics on macOS regardless of client OS or keyboard layout.

### Scope
- **Hardware Keycodes (`0x17`):** Send macOS `CGKeyCode` + modifier flags via `InputEvent2` (`0x17`) so dead keys, international layouts (e.g. Swedish `å/ä/ö`, `AltGr` symbols), Option-key combinations, and `Cmd`/`Ctrl` chords behave identically to a local Mac keyboard.
- **Keyboard Source & Lock Sync (`0x455`):** Parse and synchronize keyboard layout / Caps Lock state updates from the server.
- **Trackpad Gestures & Momentum:** Populate `scroll phase` (`Began`, `Changed`, `Ended`), `momentum phase`, and `scroll count` in `0x17` scroll events, plus forward pinch-to-zoom / magnify gestures so macOS elastic scrolling, rubber-banding, and Preview/Safari zoom feel native.

### Verification
- Keycode mapping unit tests for US + Swedish/ISO layouts on macOS and Windows.
- Loopback wire-format tests for `0x17` key, scroll-phase, and gesture packets.

---

## 4. True Server-Side Curtain Mode

**Goal:** Blank the remote Mac's physical display(s) during sensitive sessions with an optional custom lock message, instead of only hiding local pixels.

### Scope
- Reverse-engineer the `RFB 003.889` Curtain Mode enable/disable client message, server status feedback (`MiscStatus`), and custom lock-screen text encoding.
- Wire the `Session -> Curtain` control to engage/disengage real server-side Curtain Mode when supported by the remote host, with clear status indication in the session chrome.
- Ensure Curtain Mode is cleanly released on disconnect or explicit toggle.

### Verification
- Wire-encoding unit tests and live verification against a physical macOS host.

---

## 5. High Performance Media Parity (Windows Audio, Multi-Virtual-Display, HDR, & Multi-Tile)

**Goal:** Bring full High Performance (`1010` / `0x1c` SRTP) parity to Windows and unlock multi-monitor & high-DPI macOS workloads.

### Scope
- **Windows AAC-ELD Audio Playback:** Decode inbound 48 kHz stereo AAC-ELD packets on Windows (Media Foundation / WASAPI) with mute toggle support matching macOS.
- **Multi-Virtual-Display (`video2_port`):** Support requesting two virtual displays in `SetDisplayConfiguration` (`0x1d`) and receiving/decoding the secondary SRTP video stream on `video2_port`.
- **HDR 10-bit HEVC:** Support 10-bit (`P010` / `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange`) VideoToolbox surfaces and HDR color metadata when negotiated.
- **Multi-Tile Decode (`tilesPerFrame > 1`):** Reassemble and decode multi-tile HEVC/H.264 frames for ultra-high-resolution virtual displays.

### Verification
- SRTP loopback tests covering multi-stream and multi-tile reassembly.
- Live `--probe` benchmarks on both macOS and Windows verifying audio packet decode and frame latency.

---

## 6. Modern SRP Authentication (Security Type `36`)

**Goal:** Support modern macOS Screen Sharing SRP authentication (Security Type `36`) alongside Security Type `30` (ARD DH + AES-128-ECB) and Security Type `2` (VNC).

### Scope
- Reverse-engineer and implement the Security Type `36` handshake framing, SRP group parameters, session key derivation, and record-layer key binding.
- Prefer Security Type `36` when advertised by the server, falling back cleanly to Type `30` (ARD) and Type `2` (VNC).
- Keep the implementation 100% pure Rust inside `blick-rfb` (`#![forbid(unsafe_code)]`) with zeroized secrets.

### Verification
- Cryptographic vector unit tests and loopback handshake integration tests.
- Live authentication verification via `--probe` against macOS Screen Sharing.
