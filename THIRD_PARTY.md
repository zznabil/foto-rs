# Third-party notices

Foto is GPL-3.0-or-later. Its Windows API bindings use their upstream MIT licenses. The Rust standard library and its bundled components retain their upstream licenses.

Foto uses resvg and tiny-skia for local SVG rasterisation, image-webp for local WebP decoding, and heifer for AVIF and HEIC/HEIF still images. Releases include their notices. The VP9 fallback uses libvpx through sk-vpx-sys. Releases include libvpx's BSD licence and patent notice, and the wrapper's [Apache-2.0](assets/licenses/sk-vpx-sys-0.14.0/LICENSE-APACHE) and [MIT](assets/licenses/sk-vpx-sys-0.14.0/LICENSE-MIT) texts from its [published source revision](https://github.com/argon-chat/skathi/tree/7beca60cc2a28f1eb684fa9248bcaf02e9e35275). The HDR shader adapts RenoDX's inverse Reinhard operator under the [MIT licence](assets/licenses/renodx.txt); the portable ZIP includes this notice.

Release packages include the resolved Cargo dependency inventory, package license texts, and the Rust toolchain's complete library copyright notices. Build-time proc-macro packages are identified as dependencies rather than claimed to be runtime DLLs. Windows system DLLs are supplied by Windows and are not redistributed in the package.

Pillow generates synthetic test inputs only. jsonschema validates release inventories against a hash-pinned official SPDX schema. Python, Pillow, jsonschema and its dependencies, CI tools and the Rust compiler are development tools and are not shipped in foto.exe. Their installation terms remain with their upstream projects.

The SPDX 2.3 SBOM inventories the Cargo dependency closure, with the Rust toolchain identified as a build tool. It does not inventory Windows system DLL internals or every Rust standard-library subcomponent; the separate Rust copyright file supplies those notices. An inventory is not a vulnerability assessment or certification.
