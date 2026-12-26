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
| 7 | Window-Aware Drag & Drop (`DragEvent` / `DropEvent` / `0x20` `ServerSentDrag`) | **Done** | `blick-rfb`, `blick-app` |
| 8 | RSA-Protected SRP & Ask-for-Permission (Security Type `33` + `DHAskUser` `31`/`32`) | **Done** | `blick-rfb`, `blick-vault`, `blick-app` |
| 9 | Dedicated Pop-Out Window for Virtual Display #2 (`video2_port`) | **Done** | `blick-app` |
| 10 | Observe-Mode Assist Cursor (`0x16` `AssistCursor`) | **Done** | `blick-rfb`, `blick-app` |
| 11 | Windows Optional Hardware HEVC (H.265) Decoder | **Done** | `blick-app`, `blick-vault`, `blick-rfb` |
| 12 | Raw HID Reports (`0x26` `HIDReport`) & Media / Special Keys | **Done** | `blick-rfb`, `blick-app` |
| 13 | Session Control Extensions (`ModifySession` / `SecondaryUpdates`) & EDR Investigation | **Done** | `blick-rfb`, `docs` |
| 14 | RSA Host-Key TOFU Pinning & Key-Change Warning (`Security Type 33`) | **Done** | `blick-rfb`, `blick-vault`, `blick-app` |
| 15 | Native 10-Bit EDR Presentation (`AVSampleBufferDisplayLayer` + `P010`) on macOS | **Done** | `blick-app`, `docs` |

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

## 2. Native RFB File Transfer & Drag-and-Drop over Port 5900 (`0x22`)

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

---

## 7. Window-Aware Drag & Drop (`DragEvent` / `DropEvent` / `0x20` `ServerSentDrag`)

**Goal:** Drag local files directly into a specific open window, app, or Finder folder under the cursor on the remote Mac, and receive dragged items from the remote Mac back to the local machine.

### Scope
- Reverse-engineer Apple's client `DragEvent` / `DropEvent` message framing and server `0x20` (`ServerSentDrag`) payload layout from `screensharingd`.
- Forward live pointer coordinates during local OS file drags so macOS highlights drop targets (Finder folders, Mail attachments, Slack windows) and accepts drops at exact cursor coordinates, backed by native `0x22` File Copy when transferring file bytes.
- Parse inbound `0x20` (`ServerSentDrag`) events so dragging a file to the edge of the remote Mac triggers a native download prompt / automatic transfer into the local Downloads folder.

### Verification
- Wire-format unit tests for client drag/drop and `0x20` `ServerSentDrag` parsing.
- Encrypted loopback integration test covering bidirectional drag/drop negotiation.

---

## 8. RSA-Protected SRP & Ask-for-Permission (Security Type `33` + `DHAskUser` `31`/`32`)

**Goal:** Encrypt the initial SRP identity exchange (username) using the server's RSA public key via Security Type `33` (`0x21`, `RSA1`), and support interactive "Ask for permission" guest access (`31`/`32`) without a password.

### Scope
- Reverse-engineer Security Type `33` (`SendRSAResponse` / `SendRSAResponseSRPAuthentication`) RSA public-key fetch, PKCS#1 v1.5 encryption, and SRP handoff, plus `DHAskUser` (`31`/`32`) status/decision flow.
- Implement pure-Rust ASN.1 DER RSA public-key parsing (PKCS#1 & X.509 SPKI) and RSAES-PKCS1-v1_5 encryption inside `blick-rfb` (`#![forbid(unsafe_code)]`) with SHA-256 host key fingerprinting and seamless fallback to Type `36` -> Type `30` -> Type `2`.
- Surface an "Ask for permission" connect option in Blick's Quick Connect / Host Editor when connecting without a password.

### Verification
- Unit tests + encrypted loopback handshake tests for Type `33` and Ask-for-Permission (`31`/`32`), plus live `--probe` verification against macOS Screen Sharing (verified RSA-2048 + 4096-bit SRP-6a).

---

## 9. Dedicated Pop-Out Window for Virtual Display #2 (`video2_port`)

**Goal:** Let dual-virtual-display sessions open Virtual Display #2 in its own independent GPUI window on a second physical monitor, turning two local monitors into a true dual-display remote Mac workspace.

### Scope
- Add a lightweight secondary display window (`VirtualDisplayWindow`) sharing the active `RfbSession` and `MediaDecodeWorker` (`display_index = 1`) with zero duplicate RFB connections.
- Route mouse pointer, scroll, pinch, and keyboard input from the secondary window using Display #2's exact virtual-display origin offset (`screens[1].x, screens[1].y`).
- Keep window lifecycle cleanly synchronized (closing the primary session closes the secondary window; closing the secondary window keeps the session alive).

### Verification
- Coordinate-mapping unit tests for multi-monitor virtual desktop offsets.
- Manual and headless verification across macOS and Windows builds.

---

## 10. Observe-Mode Assist Cursor (`AssistCursor`)

**Goal:** Allow clicking in Observe-only mode to display a visual pointer/highlight marker on the remote Mac's screen without taking mouse/keyboard control.

### Scope
- Reverse-engineer `HandleAssistCursorMessage` client message opcode, coordinates, and show/hide flags from `screensharingd`.
- Send `AssistCursor` messages on click/drag while `observe_only` is active on `RFB 003.889` sessions, with a clean toggle in the **Controls** drawer.

### Verification
- Wire-encoding unit tests and encrypted loopback test verifying Observe-mode `AssistCursor` delivery.

---

## 11. Windows Optional Hardware HEVC (H.265) Decoder

**Goal:** Use hardware-accelerated HEVC (60 fps, ~40% lower bitrate than H.264) on Windows machines that have a Media Foundation HEVC decoder MFT installed, falling back seamlessly to built-in H.264 MFT otherwise.

### Scope
- Probe Media Foundation via `MFTEnumEx` for `MFVideoFormat_HEVC` hardware/software decoders on Windows startup/connect.
- Support both `MFVideoFormat_H264` and `MFVideoFormat_HEVC` inside `WindowsVideoDecoder` with Annex-B VPS/SPS/PPS framing.
- Expose a clean codec preference (`Auto` / `HEVC` / `H.264`) in Settings or Session display controls.

### Verification
- Unit tests for HEVC Annex-B parameter-set framing and codec fallback logic, plus clean `windows-2025` CI builds.

---

## 12. Raw HID Reports (`HIDReport` — Media & Special Keys)

**Goal:** Forward macOS media keys (Volume Up/Down/Mute, Play/Pause, Next/Previous Track, Brightness) and special HID input events over `RFB 003.889`.

### Scope
- Reverse-engineer `HandleHIDReport` client message framing and Apple HID usage page/code encoding from `screensharingd`.
- Expose media-key actions in the Session special-keys drawer and forward supported media key events directly to the remote Mac.

### Verification
- Wire-encoding unit tests and encrypted loopback test verifying `HIDReport` packet delivery.

---

## 13. Session Control Extensions (`ModifySession` / `SecondaryUpdates`) & EDR Investigation

**Goal:** Audit and integrate remaining useful `RFB 003.889` session controls (`ModifySession`, `SecondaryUpdates`) and document/prototype true 10-bit EDR surface presentation on macOS.

### Scope
- Reverse-engineer `HandleModifySession` and `HandleSecondaryUpdates` in `screensharingd` and implement any beneficial runtime controls (such as dynamic session options or secondary display update routing).
- Evaluate true 10-bit EDR (`P010` / `RGBA16Float`) Metal surface rendering on macOS beyond GPUI `0.3.0`'s current `420f` check, documenting the exact path forward.

### Verification
- Protocol framing unit tests for implemented extensions and updated technical notes in `docs/`.

---

## 14. RSA Host-Key TOFU Pinning & Key-Change Warning (`Security Type 33`)

**Goal:** Protect saved Macs against active man-in-the-middle / host-impersonation attacks by pinning each Mac's `RFB 003.889` Security Type `33` RSA public key SHA-256 fingerprint in the encrypted vault on first connection (TOFU) and aborting before sending credentials if the key ever changes.

### Scope
- Verify `ConnectionConfig::expected_rsa_fingerprint` immediately after receiving the Type `33` Step 0 RSA public key and **before** encrypting or transmitting SRP Step 1 credentials.
- Emit `RfbEvent::HostKeyMismatch { expected, actual }` on mismatch and include `host_rsa_fingerprint` in `RfbEvent::Connected`.
- Persist `rsa_host_fingerprint` inside encrypted `MacHost` records (`blick-vault`), auto-pinning on first RSA-SRP connect for saved hosts.
- Render a clear key-change security warning overlay in `ScreenView` showing pinned vs presented SHA-256 fingerprints with **Cancel & Close** and **Trust New Key & Reconnect**, plus pinned RSA details in the **Diagnostics** drawer and a **Reset Pin** button in `HostEditorModal`.

### Verification
- Unit tests for fingerprint normalization and compact formatting.
- Encrypted loopback test verifying matching pin acceptance (case/delimiter-insensitive) and immediate pre-credential abort on mismatch.
- Live `--probe` verification against macOS Screen Sharing displaying the verified RSA-2048 SHA-256 fingerprint.

---

## 15. Native 10-Bit EDR Presentation (`AVSampleBufferDisplayLayer` + `P010`) on macOS

**Goal:** Present native 10-bit BT.2020 PQ/HLG High Performance HDR video frames directly on Apple XDR / EDR displays without 8-bit SDR tone-mapping loss.

### Scope
- Detect local macOS EDR capability (`NSScreen.maximumPotentialExtendedDynamicRangeColorComponentValue > 1.0`).
- Decode 10-bit HEVC HDR frames into native `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange` (`x420` / `P010`) surfaces with BT.2020 + PQ/HLG CoreVideo color attachments when EDR presentation is active.
- Host an `AVSampleBufferDisplayLayer` sublayer on GPUI's native macOS `NSView` (`HasWindowHandle`) with tear-free `CATransaction` frame tracking, automatically hiding and falling back to 8-bit SDR GPUI rendering whenever any popover, modal, drawer, or curtain overlay is visible.

### Verification
- Unit tests for GPUI -> `CALayer` coordinate conversion (flipped and non-flipped views) and `P010` pixel format guards.
- Live `--probe` and clean cross-platform macOS + Windows CI builds.
