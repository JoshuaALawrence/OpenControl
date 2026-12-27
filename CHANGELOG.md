# Changelog

All notable changes to OpenControl will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-27

### Added

- `act`: several steps in one call, then only what changed once the window settles
- `wait_for`: wait for a control, text or window to appear or go, or for a window to settle
- `changes_only`, `include_offscreen` and `max_elements` on `get_ui_tree` and `observe`; `activate`,
  `image` and `max_dimension` on `observe`; `include_offscreen` on `find_elements`
- `OPENCONTROL_TOOLS` to offer a shorter tool list
- MCP revision 2026-07-28 next to all earlier ones
- `find_text` finds phrases, not only single words
- Behaviour tests and a benchmark on a hidden desktop, and `docs/RESEARCH.md`

### Changed

- Trees and element searches list visible controls and skip silent containers; `include_offscreen`
  brings the rest back
- An `[index]` stays with its control between calls. An index whose control is gone is refused
- Default screenshots also respect the 1568-token limit, so a 16:9 screen becomes about 1456 x 819
- Clicks and typing aimed at a blocked window are refused, and `get_pixel_color` respects redaction
- Rust edition 2024, Rust 1.95 or newer; MCP library 3.17 and `windows` 0.101
- The binary grew from 2.8 MB to 4.9 MB
- Faster image search, scaling, JPEG encoding and OCR of large captures
- Repeated trees, searches and pictures of an unchanged window answer in 0.5 to 9 ms. Windows in use are
  watched in the background for up to a minute
- Image search takes 1 to 7 ms for most pictures, and text already read is reused while its pixels stay the same
- Commands share the server's hidden console, which nearly halves the time of short ones

### Fixed

- `scroll` now follows its description: positive goes down
- Positions in trees, OCR and searches use the same image coordinates as `click`
- Blocked tool windows and untitled popups are hidden in captures
- `run_command` respects its timeout and stops the child processes
- A hung application no longer blocks the server, and a crash in one call no longer ends it
- The Escape stop also works during a long call and right after the server's own input
- Open menus and dropdowns appear in window captures
- Links to this repository in the guides, including the installer download command
- `focus_window`, `observe` and `act` reach a window while another app, such as Firefox, holds the
  foreground. Windows refused the switch before
- Closing a window right after it was watched no longer blocks the next look until its time limit

## [0.1.0] - 2026-06-10

### Added

- Initial release
- All-Rust MCP server (opencontrol)
- 54 desktop automation tools
- UI Automation support with semantic element access
- Screenshot capture (Windows.Graphics.Capture) with Set-of-Marks overlay
- Built-in OCR (Windows.Media.Ocr)
- Mouse and keyboard control with precise coordinates
- Window and process management
- Clipboard operations
- File system operations
- System information reporting
- PowerShell command execution
- 2 MB self-contained executable
- Multi-monitor DPI-aware support
- Comprehensive test suite
- CI/CD pipeline with GitHub Actions
- Automated release workflow
- Application blocklist with screenshot redaction, a user-owned privacy
  control (the agent cannot modify it) that blocks chosen apps by exe name,
  exe path, window title (substring or `*` glob), or window class. Matching
  windows are redacted (solid fill or Gaussian blur) from every capture
  (`take_screenshot`, `zoom`, `save_screenshot`, `ocr`, `find_text`,
  `find_image_on_screen`) before encoding/OCR/disk, filtered from
  `list_windows`/`list_apps`/`get_active_window`, and refused by all
  window/element/tree tools and `launch_app`. Z-order-aware occluder
  subtraction, full-frame guard, and fail-closed behavior on enumeration
  failure. Configured via `%APPDATA%\OpenControl\blocklist.json`
  (or `OPENCONTROL_BLOCKLIST`) and the `OPENCONTROL_BLOCK_EXE` /
  `OPENCONTROL_BLOCK_TITLE` environment variables. New read-only
  `get_blocklist` tool surfaces the active rules.

### Security

- Added security audit workflow
- Application blocklist redacts blocked windows from captures and OCR and
  refuses control of them, independent of model cooperation; fail-closed by
  default if window enumeration is unavailable

### Features

- **Screen Capture**: Direct3D 11 GDI capture with proper DPI handling
- **UI Automation**: Real accessibility tree with stable element indices
- **Input**: Unicode-aware keyboard input with X11 keysym names
- **OCR**: Windows Media OCR for on-screen text recognition
- **Reliability**: 4-layer fallback system (UI, visual, OCR, raw input)
- **Privacy**: User-defined application blocklist with screenshot redaction

### Notes

- Single binary (~2 MB)
- No external dependencies
- MCP protocol 2024-11-05

[Unreleased]: https://github.com/joshuaalawrence/opencontrol/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/joshuaalawrence/opencontrol/releases/tag/v0.2.0
[0.1.0]: https://github.com/joshuaalawrence/opencontrol/releases/tag/v0.1.0
