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

## 3. macOS 10-Bit EDR (`P010` / `RGBA16Float`) Presentation Path

### Current Pipeline (Hardware Tone-Mapped SDR)
When HDR is enabled (`DISPLAY_MODE_FLAG_HDR` in `0x1d`), macOS encodes High Performance video using 10-bit HEVC Main 10 (`P010` / `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange`). In `crates/blick-app/src/macos_video_decoder.rs`, VideoToolbox decodes the 10-bit HEVC stream and uses hardware pixel transfer (`kVTPixelTransferPropertyKey_Destination*`) to tone-map and convert directly to 8-bit full-range NV12 (`420f`) for zero-copy Metal presentation via GPUI's `window.paint_surface`.

### Why GPUI `0.3.0` Currently Restricts `paint_surface` to 8-Bit SDR
In `gpui_platform_apple 0.3.0` (`src/metal_renderer.rs`):
1. The window `CAMetalLayer` is configured with `MTLPixelFormat::BGRA8Unorm` (line 186) without `wantsExtendedDynamicRangeContent = YES` or an extended-range color space (`kCGColorSpaceExtendedLinearDisplayP3`).
2. `draw_surfaces()` asserts `pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`, line 1216), binds plane 0 as `MTLPixelFormat::R8Unorm` and plane 1 as `MTLPixelFormat::RG8Unorm` (lines 1247–1248), and runs a fixed 8-bit YCbCr-to-RGB shader.

### Recommended Paths for Native 10-Bit EDR Output
1. **Native `AVSampleBufferDisplayLayer` Sublayer (Lowest Latency, Zero Shader Maintenance):**
   - Attach an `AVSampleBufferDisplayLayer` (or Metal EDR sublayer) clipped to the session canvas bounds when an HDR 10-bit stream is active, feeding `CMSampleBuffer` / `CVPixelBuffer` (`x420` / `P010`) directly to macOS WindowServer.
   - macOS automatically activates display EDR headroom on ProMotion/XDR displays and applies system PQ/HLG tone-mapping while GPUI renders titlebar and overlay popovers above or around the canvas.
2. **Extended GPUI Metal Renderer (`RGBA16Float` + `x420`):**
   - Configure the `CAMetalLayer` with `MTLPixelFormat::RGBA16Float`, `wantsExtendedDynamicRangeContent = true`, and `CGColorSpace(kCGColorSpaceExtendedLinearDisplayP3)`.
   - Extend `draw_surfaces()` to accept `kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange` (`R16Unorm` + `RG16Unorm`) with a BT.2020 + PQ (ST 2084) / HLG EOTF Metal fragment shader.
