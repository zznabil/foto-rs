# Media format contract

Foto opens one local photo or video at a time. Video is an explicit expansion from the photo-only release. Foto does not download codecs, start a browser, or change originals or file associations.

- The picker and folder discovery use the same extension catalog. A catalog entry has one route. Explicit open, drop, and command-line paths use that route; unlisted explicit files retain legacy image sniffing. Only the current selection can publish an image or video result.
- SVG renders static paths, shapes, gradients, transparency and bounded, non-nested local `<use>` references. Foto limits input bytes, XML structure, reference expansion and output size. It does not run scripts, load embedded or external raster images, or support text, clip paths, masks, markers, patterns, filters or linked gradients. Export text as paths when needed.
- AVIF and HEIC/HEIF first try the Windows image codec, then the bundled HEIF-family decoder. The bundled route opens primary still images within 8192 pixels per edge, 32 megapixels and a 64 MiB input limit. JPEG XL and camera RAW are not portable support claims.
- Video opens only a validated local byte stream. Windows Media Foundation loads on demand and still handles demuxing, audio and the playback clock. When Windows has no VP9 decoder, Foto registers a process-only software decoder for 8-bit VP9 4:2:0 in WebM and Matroska. This installs nothing and requires no codec-pack changes. Other profiles, chroma layouts, codecs and audio variants still depend on Windows; recognising a container does not guarantee that all of its streams play. Opening another file retires the previous player.

The Lean model in `proof/Formats.lean` covers routing, accepted SVG budgets and generation checks. Native tests separately check decoder output and playback; neither the model nor the extension catalog establishes codec correctness.
