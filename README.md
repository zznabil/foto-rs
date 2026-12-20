# Foto

### The founding brief

> Build a minimal, lightweight photo viewer for Windows 10 and 11, inspired by Windows Photos and the classic Windows Photo Viewer. Prioritize **lightning-fast startup, instantaneous image display, snappy navigation, and low CPU and memory usage.** Keep the interface simple and unobtrusive, with essential viewing controls. Focus on **speed, responsiveness, and reliability.**

[![CI](https://github.com/zznabil/foto-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/zznabil/foto-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zznabil/foto-rs)](https://github.com/zznabil/foto-rs/releases/latest)
[![License: GPL v3 or later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](LICENSE)

A minimal native photo viewer and video player for Windows x64, written in Rust. Open a file, browse its folder and go full screen. Originals stay read only.

## Download

Download the **Windows x64 ZIP** from [the latest release](https://github.com/zznabil/foto-rs/releases/latest), extract it, and run `foto.exe`. No installation, account, Rust toolchain or separate Visual C++ runtime is required.

The executable is unsigned by Windows Authenticode. Release checksums and GitHub build provenance identify the published artifacts; provenance does not replace Windows code signing. See [verification instructions](docs/VERIFYING.md).

Defender scans gate the built and independently downloaded executable. See the [1.0.2 detection investigation](docs/DEFENDER.md) for the affected hash and current evidence limits.

Windows 10 and 11 x64 are the intended desktop targets. Windows 11 has local journey coverage; Windows Server runners provide CI coverage. A separate Windows 10 host and real multi-monitor DPI transfers remain unverified.

## Use

Drop a photo or video into the window, press **Ctrl+O**, or drop it onto `foto.exe`. You can also pass its path:

```powershell
.\foto.exe "C:\Pictures\photo.jpg"
```

Foto finds other recognised media in the same folder, in Explorer-style numeric order. Use the arrows at the viewing area's edges to browse. The photo toolbar keeps the image in view; hover over a control to see its name and shortcut. Rotation changes only the view. Full screen hides the toolbar and photo details; press **Escape** to bring them back.

| Control | Action |
| --- | --- |
| Page Up / Page Down | Previous / next file |
| Left / Right; Home / End in photos | Previous / next; first / last file |
| Wheel; + / - | Zoom |
| Drag | Pan |
| 0 / 1 | Fit / actual decoded pixels |
| R / Shift+R | Rotate clockwise / anticlockwise |
| Space / K in video | Play / pause |
| Left / Right or J / L in video | Seek backward / forward |
| Home / End in video | First / last frame |
| Up / Down; M in video | Volume; mute |
| H | HDR enhancement |
| F11; F; double-click | Toggle full screen |
| Escape | Leave full screen, or close |
| Tab / Shift+Tab; Enter / Space | Focus / activate toolbar buttons |
| F1 | Help |

## Formats and limits

JPEG, PNG, BMP, GIF, TIFF and ICO use the standard Windows image codecs. GIF animates; TIFF shows its first frame. SVG and WebP use built-in decoders. AVIF, HEIC and HEIF have a built-in fallback; JPEG XR depends on installed Windows codecs. JPEG EXIF orientation includes mirrored orientations.

Video playback uses optional Windows Media Foundation. Foto adds a bundled 8-bit VP9 decoder for WebM and Matroska (MKV) if Windows has none; other codecs remain system-dependent. No codec download occurs. A Windows N installation without media components can still open photos. See the [format contract and limits](docs/FORMATS.md).

Video provides seek, volume and mute controls. HDR enhancement works with photos and video when Windows HDR is enabled and the display reports the necessary metadata. Foto does not change Windows display settings.

For an external controller, start Foto with inherited pipes and `--control` or `--mcp`. See the [local control contract](docs/CONTROL.md). Image-content and custom status-line screen-reader access remain unverified; native toolbar names, focus and Invoke are tested.

## Performance

Native Win32 controls, DirectWrite text and a Direct2D software DC target keep photo startup independent of video and GPU setup. Two workers handle foreground decoding and lower-priority prefetch. Pending foreground work has one replaceable slot; stale results cannot replace the selected file. Settled photos and paused videos don't continuously render.

The decoded cache is capped at **192 MiB and five entries**. Active images, rendering bitmaps, codec allocations and in-flight decodes are additional memory. Navigation reuses the previous displayed allocation when prefetch has evicted it. An earlier paired synthetic 24 MP browsing test measured about 50% lower CPU time and 12.5% lower peak working set from that change. Steady memory did not improve, and no startup speedup is claimed. See [the experiment record](PERFORMANCE.md); results depend on workload, hardware, codecs and system load.

Oversized EXIF-oriented images materialize bounded scaled WIC rows before rotation or mirroring. This avoids repeated column scaling; the temporary bitmap uses memory outside the LRU budget. See the [recursive experiment record](RECURSIVE.md) for historical measurements, regression guards and limits.

Each release includes fresh test evidence in its portable ZIP. Historical local reports are not CI or release acceptance for a later build.

## Build and contribute

See [CONTRIBUTING.md](CONTRIBUTING.md) for prerequisites, pinned dependencies and the complete Windows verification command. Build with MSVC and the Windows SDK resource and shader compilers (`rc.exe`, `fxc.exe`):

```powershell
cargo build --locked --release
```

The executable is `target\release\foto.exe`. Python and Pillow are test tools only. The verification gate covers eighteen native journey charters, including oversized EXIF pixels, Unicode picker acceptance, keyboard activation, anchored zoom and busy shutdown. Run Python without `-O`, because assertions are acceptance gates.

[Changes](CHANGELOG.md) | [Release process](docs/RELEASING.md) | [Security reports](SECURITY.md) | [Baseline](BASELINE.md)

## License

**GPL-3.0-or-later.** See [LICENSE](LICENSE) and [COPYRIGHT](COPYRIGHT). Contributions use the same license. Third-party licenses and the dependency inventory are described in [THIRD_PARTY.md](THIRD_PARTY.md). Corresponding release source, including vendored Cargo dependencies and build scripts, is distributed alongside the binary ZIP.
