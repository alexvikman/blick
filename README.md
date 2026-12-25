# Blick

Blick is a native, GPU-rendered **Apple Remote Desktop (ARD)** and **macOS Screen Sharing** client for **macOS** and **Windows**, built in Rust with **GPUI** (Metal + CoreText on macOS, Direct3D 11 + DirectWrite on Windows).

## Current Status (Phase 1 MVP)

- **RFB 3.8 / 3.889 & ARD Authentication (`blick-rfb`)**:
  - Apple Diffie-Hellman (**Security Type 30**) for signing in with a regular macOS username + password, plus classic VNC DES (**Security Type 2**) fallback.
  - Decoders for `Raw`, `CopyRect`, `RRE`, `Hextile`, `Zlib`, `ZRLE`, and `Tight` (including JPEG for VPN / low-bandwidth links).
  - Pseudo-encodings: `RichCursor`, `CursorWithAlpha`, `DesktopSize`, `ExtendedDesktopSize`, `ContinuousUpdates`, and two-way clipboard sync (`ServerCutText` / `ClientCutText` / `ExtendedClipboard`).
  - BGRA8888 framebuffer with 256×256 dirty-tile tracking for incremental GPU uploads.
  - Full macOS & Windows keyboard translation (Swedish/Unicode keysyms, Keyboard Capture toggle via `Ctrl+Option+G`, and configurable Windows `Ctrl → Cmd` mapping).
- **Native GPUI App (`blick-app`)**:
  - Slate dark and Daylight light themes, transparent macOS titlebar, multi-tab sessions, and **Pop Out to Separate Window**.
  - Interactive `ScreenView` with `Fit` / `1:1 Native` scaling, live FPS/RTT stats, Control vs. Observe-only toggle, quality preset switcher, Paste Clipboard, Lock Mac (`Ctrl+Cmd+Q`), and Quick Connect (`Cmd+K` / `Ctrl+K`).
- **Networking & Storage Foundations (`blick-net`, `blick-vault`)**:
  - Wake-on-LAN magic packet builder/sender and local settings/recent-hosts persistence.

## Build & Run

```bash
# Run locally (add `--features blick-app/runtime-shaders` on macOS if Xcode Metal Toolchain is not installed)
cargo run -p blick-app --features blick-app/runtime-shaders

# Run tests and lints
cargo clippy --workspace --all-targets --features blick-app/runtime-shaders -- -D warnings
cargo test --workspace --features blick-app/runtime-shaders
```

## License

MIT — see [LICENSE](LICENSE).
