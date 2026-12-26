# RFB 003.889 Session Control Extensions & macOS 10-Bit EDR Technical Notes

This note documents the protocol audit findings for `0x19` (`ModifySession`), server-side `SecondaryUpdates`, and the rendering architecture required for native 10-bit Extended Dynamic Range (EDR) output on macOS.

---

## 1. `0x19` (`ModifySession`) Audit

Inspection of `HandleModifySession` in macOS `screensharingd` (`ViewerMessages.m`) shows two accepted wire versions:

- **Version 1 (10+ bytes):** `[0x19, 0x00, msg_size: u16 BE (>= 6), version=1: u16 BE, flags: u32 BE, ...extra]`
- **Version 2 (18+ bytes):** `[0x19, 0x00, msg_size: u16 BE (>= 14), version=2: u16 BE, flags: u32 BE, property: u32 BE, value: u32 BE, ...extra]`

In current macOS `screensharingd`, both versions validate framing, log the fields (`flags`, `property`, `value`), drain `10 + extra` or `18 + extra` bytes from the viewer stream, and return immediately without mutating session state. `blick-rfb` provides `apple_proto::modify_session_v2` for wire completeness, while active runtime controls use the live opcodes (`0x0a` `SetMode`, `0x0c` `ChangeSessionVisibility`, `0x0d` `SetDisplay`, `0x16` `AssistCursor`, `0x1a` `SetKeyboardInputSource`, `0x1d` `SetDisplayConfiguration`, `0x1c` `ServerMediaStreamConfiguration`).

---

## 2. `SecondaryUpdates` Audit

`HandleSecondaryUpdates` (`SendFrameBuffer.c`) is **not** a client-sent opcode; it is an internal `screensharingd` timer callback that runs automatically for viewers using Apple Adaptive DCT (`0x3f3`). When the framebuffer is idle and available socket headroom allows, `screensharingd` transmits progressive lossy-to-lossless refinement updates over the existing RFB channel. Blick benefits from this automatically whenever `0x3f3` Adaptive DCT is negotiated.

---

## 3. macOS 10-Bit EDR (`P010` / `AVSampleBufferDisplayLayer`) Presentation Pipeline

### Why GPUI `0.3.0` Restricts `paint_surface` to 8-Bit SDR
In `gpui_platform_apple 0.3.0` (`src/metal_renderer.rs`):
1. The window `CAMetalLayer` is configured with `MTLPixelFormat::BGRA8Unorm` (line 186) without `wantsExtendedDynamicRangeContent = YES` or an extended-range color space (`kCGColorSpaceExtendedLinearDisplayP3`).
2. `draw_surfaces()` asserts `pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`, line 1216), binds plane 0 as `MTLPixelFormat::R8Unorm` and plane 1 as `MTLPixelFormat::RG8Unorm` (lines 1247–1248), and runs a fixed 8-bit YCbCr-to-RGB shader.

### Implemented Native 10-Bit EDR Architecture (`macos_edr_layer.rs` + `macos_video_decoder.rs`)
1. **Dynamic EDR Capability Detection:** `macos_edr_layer::window_supports_edr(window)` queries `NSScreen.maximumPotentialExtendedDynamicRangeColorComponentValue > 1.01` on the exact screen hosting the GPUI window (via `raw_window_handle::HasWindowHandle` -> `NSView` -> `NSWindow.screen`), falling back to `NSScreen.mainScreen`.
2. **Dual-Mode VideoToolbox Decode (`MacVideoDecoder`):**
   - Requests hardware acceleration explicitly (`kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder = true`, verified via `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder`), wraps length-prefixed access units zero-copy via `CMBlockBufferCreateWithMemoryBlock(..., kCFAllocatorNull)` during synchronous decode, and automatically rebuilds the decompression session on `kVTInvalidSessionErr` (`-12903`) or `kVTVideoDecoderMalfunctionErr` (`-12911`) after macOS sleep/wake or GPU switches.
   - When an HDR 10-bit HEVC Main 10 stream is active **and** EDR presentation is enabled, VideoToolbox outputs native `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange` (`x420` / `P010`) without SDR pixel-transfer tone-mapping, preserving BT.2020 + PQ (ST 2084) / HLG CoreVideo color attachments (`ensure_hdr_color_attachments`).
   - Whenever the display is SDR-only or any UI overlay covers the canvas, `MediaDecodeWorker::set_prefer_edr(false)` switches VideoToolbox back to hardware tone-mapped 8-bit `420f` so GPUI's `window.paint_surface` continues rendering live frames behind translucent popovers and modals.
3. **CoreAudio AAC-ELD Output Resilience (`MacAudioPlayer`):**
   - Pre-buffers 3 × 10 ms (30 ms) AAC-ELD packets before calling `AudioQueueStart` to prevent initial startup clicks/underruns, and recreates the `AudioQueue` automatically after repeated enqueue/start failures (e.g., Bluetooth/output device switches or wake-from-sleep).
4. **Zero-Copy `AVSampleBufferDisplayLayer` Sublayer (`MacEdrLayer`):**
   - Lazily attaches an `AVSampleBufferDisplayLayer` (`videoGravity = AVLayerVideoGravityResizeAspect`, `zPosition = 1.0`, `wantsExtendedDynamicRangeContent = YES` when supported) to the GPUI `NSView`'s backing `CALayer`.
   - Tracks viewport layout tear-free inside `CATransaction` (`setDisableActions:YES`), respects `root_layer.isGeometryFlipped`, wraps each new `P010` `CVPixelBuffer` in an immediate-display `CMSampleBuffer` (`kCMSampleAttachmentKey_DisplayImmediately = kCFBooleanTrue`), and flushes automatically if `status == AVQueuedSampleBufferRenderingStatusFailed`.
   - Automatically hides on any popover, modal, drawer, curtain, toast, fullscreen HUD, or tab switch, and detaches cleanly on disconnect/drop.
   - `window.paint_surface` is strictly guarded by `is_sdr_nv12_full_range(&buf)` in both `ScreenView` and `VirtualDisplayWindow` so a `P010` buffer can never trigger GPUI's `420f` assertion.

---

## 4. `0x22` File Copy Chunk Sizing & `screensharingd` Decryption Buffer Watermark

Inspection of `TCPServer.m` (`DecryptNextMessage`) and `ViewerMessages.m` (`HandleFileCopyMessage`) in macOS `screensharingd` reveals a hard server-side buffering constraint on encrypted `RFB 003.889` sessions:

- `viewer->ndata` (the decrypted plaintext `NetBuffer`) is allocated with a fixed capacity of **`0x40000` (256 KiB)**, and `viewer->encryptedData` with **`0x20000` (128 KiB)**.
- `DecryptNextMessage` stops decrypting inbound AES-128-CBC records whenever `NetBufferGetDataSize(viewer->ndata) >= NetBufferGetFreeSpace(viewer->ndata)` — i.e., once `viewer->ndata` reaches **50% (128 KiB)**.
- Meanwhile, `HandleFileCopyMessage` requires the **entire** `0x22` message (`6 + messageSize` bytes) to sit in `viewer->ndata` before removing and dispatching it.
- Consequently, any single `FileData` (`0x66`) chunk approaching or exceeding 128 KiB deadlocks `DecryptNextMessage` and causes `screensharingd` to forcibly terminate the TCP connection after creating a 0-byte target file.
- Blick uses **`UPLOAD_CHUNK_SIZE = 32 KiB`** (`crates/blick-rfb/src/file_copy.rs`): each `FileData` message (`32,786` bytes) fits inside a single encrypted RFB record (`<= 65,498` bytes) and occupies only 1/4 of the 128 KiB decrypt watermark, verified live with multi-chunk uploads and byte-for-byte download roundtrips.

---

## 5. High Performance Media, SRTP & Input Pipeline Notes

- **Zero-Reorder Windows H.264 MFT Low-Latency Decoding (`windows_video_decoder.rs`, `media_worker.rs`):**
  - macOS `screensharingd` emits H.264 `pic_order_cnt_type == 0` bitstreams without VUI `bitstream_restriction_flag` / `max_num_reorder_frames`, causing Windows Media Foundation's H.264 MFT to buffer up to 9 frames in its DPB before outputting frames. Blick patches H.264 SPS RBSPs to inject `bitstream_restriction_flag = 1`, `max_num_reorder_frames = 0`, and `max_dec_frame_buffering = max_num_ref_frames`, enables `ICodecAPI` `CODECAPI_AVLowLatencyMode`, and latches initial keyframe startup so decoded frames emerge with zero reorder delay.
  - Media Foundation input/output buffers are reused across frames, `MF_E_TRANSFORM_NEED_MORE_INPUT` during initial DPB warmup is distinguished from decode errors, `MFT_MESSAGE_COMMAND_FLUSH` is issued on resolution changes (cutting MFT renegotiation from ~618 ms to ~172 ms), and `MFShutdown` is guaranteed via an RAII guard on init failures.
  - When multiple video frames for the same display are already queued, `MediaDecodeWorker` coalesces superseded frames by decoding them through the MFT (keeping the H.264/HEVC DPB intact) while skipping NV12 diffing, BGRA conversion, and `Framebuffer` locking on stale frames.
- **Full-Range YUV, 16-Wide AVX2 NV12→BGRA, Adaptive Tile-Diff & Contiguous Pull (`windows_video_decoder.rs`, `media_worker.rs`, `framebuffer.rs`):**
  - macOS `screensharingd` encodes High Performance H.264/HEVC streams in **full-range (`0..255`) BT.709** (`MF_MT_VIDEO_NOMINAL_RANGE = MFNominalRange_0_255`). Decoding as limited-range (`16..235`) clips light grays (`Y = 236..255`, such as Finder's alternating `#F4F5F5` stripes) to pure white and crushes dark tones. Blick queries `MF_MT_VIDEO_NOMINAL_RANGE` and `MF_MT_YUV_MATRIX` from Media Foundation's negotiated NV12 output type (defaulting to full-range BT.709).
  - Coded H.264/HEVC heights are macroblock-aligned (e.g. `1168` for `1156` or `1808` for `1800`). Blick indexes the NV12 UV plane at `stride * coded_height` while cropping output pixels to `MF_MT_MINIMUM_DISPLAY_APERTURE` (or `frame.height`) so bottom padding rows never render as green bars.
  - Rather than converting the entire 20.7 MB BGRA frame and diffing 41.4 MB under the `Framebuffer` mutex, `Nv12TileDiffCache` diffs the compact NV12 planes (`~7.8 MB`) **lock-free** using row-major adaptive band/tile scanning, then converts only changed 256×256 tiles via runtime-detected **16-wide AVX2** `nv12_to_bgra_subrect` directly into `Framebuffer::pixels` (cutting `Framebuffer` mutex hold time by ~25× to ~57 µs).
  - `Framebuffer::pull_delta` allocates with `Vec::with_capacity` + single contiguous row slices for interior tiles (`extend_from_slice`, 100% safe Rust under `#![forbid(unsafe_code)]`), eliminating ~22 MB of redundant zero-`memset` per full-screen update.
- **Accelerated SRTP Crypto, UDP Burst Draining & Reordering (`apple_media.rs`):**
  - `aes_ctr_xor` processes 8 × 16-byte AES-256-CTR blocks in parallel (`encrypt_blocks`) and `SessionKeys` pre-hashes the SHA-1 inner/outer HMAC pad states once at key derivation (saving 2 SHA-1 compressions per SRTP packet).
  - `SrtpReceiver` maintains a 64-packet RFC 3711 sliding replay bitmap so out-of-order UDP datagrams on Wi-Fi/VPN are decrypted cleanly instead of rejected as stale.
  - `VideoDepacketizer` drains UDP socket bursts cleanly, buffers up to 16 out-of-order RTP packets with zero added latency for in-order packets, and issues faster PLI recovery when genuine packet loss occurs.
- **Live Telemetry & Headless Self-Check (`profiler.rs`, `screen_drawer.rs`, `probe.rs`):**
  - `SessionProfiler` records live High Performance SRTP decode, NV12-diff, tile-write, present, dirty-tile, and audio timings (surfaced in the **Diagnostics** drawer and Diagnostic Snapshot as well as `profiles/latest*.{jsonl,txt}`).
  - `--probe --self-check` validates zero-reorder decode invariants and runs an automated `3840×1350` stress check against live macOS Screen Sharing hosts.
- **WASAPI Audio Recovery (`windows_audio.rs`):** Pre-buffers before `Start()`, trims stale overflow latency, and automatically reinitializes the default audio render endpoint on `AUDCLNT_E_DEVICE_INVALIDATED` (headphone / Bluetooth output switches).
- **Fractional DPI, Pointer Coalescing & Input Capture (`apple_proto.rs`, `windows_keyboard_hook.rs`, `screen_view.rs`, `workspace.rs`):**
  - `2×` Retina virtual display density engages at `scale_factor >= 1.5` so `125%` Windows scaling avoids 2.56× pixel oversampling, and `initial_viewport` subtracts the active sidebar rail width so the initial virtual display matches the canvas accurately.
  - `PointerCoalescer` flushes the final resting hover position (so macOS Dock magnification and hover menus settle accurately), cancels pending moves on viewport exit/click, and ignores out-of-canvas cursor motion so moving outside the viewport never clamps into macOS Hot Corners.
  - The low-level Windows keyboard hook tracks `VK_LWIN` and `VK_RWIN` independently, keeps `Win`-key capture active across both primary and Virtual Display #2 windows, and suppresses transient `Ctrl+Alt` re-assertion during Swedish `AltGr` key releases.
