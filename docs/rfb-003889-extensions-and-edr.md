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
   - When an HDR 10-bit HEVC Main 10 stream is active **and** EDR presentation is enabled, VideoToolbox outputs native `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange` (`x420` / `P010`) without SDR pixel-transfer tone-mapping, preserving BT.2020 + PQ (ST 2084) / HLG CoreVideo color attachments (`ensure_hdr_color_attachments`).
   - Whenever the display is SDR-only or any UI overlay covers the canvas, `MediaDecodeWorker::set_prefer_edr(false)` switches VideoToolbox back to hardware tone-mapped 8-bit `420f` so GPUI's `window.paint_surface` continues rendering live frames behind translucent popovers and modals.
3. **Zero-Copy `AVSampleBufferDisplayLayer` Sublayer (`MacEdrLayer`):**
   - Lazily attaches an `AVSampleBufferDisplayLayer` (`videoGravity = AVLayerVideoGravityResizeAspect`, `zPosition = 1.0`, `wantsExtendedDynamicRangeContent = YES` when supported) to the GPUI `NSView`'s backing `CALayer`.
   - Tracks viewport layout tear-free inside `CATransaction` (`setDisableActions:YES`), respects `root_layer.isGeometryFlipped`, wraps each new `P010` `CVPixelBuffer` in an immediate-display `CMSampleBuffer` (`kCMSampleAttachmentKey_DisplayImmediately = kCFBooleanTrue`), and flushes automatically if `status == AVQueuedSampleBufferRenderingStatusFailed`.
   - Automatically hides on any popover, modal, drawer, curtain, toast, fullscreen HUD, or tab switch, and detaches cleanly on disconnect/drop.
   - `window.paint_surface` is strictly guarded by `is_sdr_nv12_full_range(&buf)` in both `ScreenView` and `VirtualDisplayWindow` so a `P010` buffer can never trigger GPUI's `420f` assertion.
