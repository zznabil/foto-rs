// SPDX-License-Identifier: GPL-3.0-or-later
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Wic,
    Svg,
    Webp,
    Heif,
    Video(windows::core::PCWSTR),
}

const FORMATS: &[(Route, &[&str])] = &[
    (
        Route::Wic,
        &[
            "jpg", "jpeg", "jfif", "png", "bmp", "gif", "tif", "tiff", "ico", "jxr", "wdp",
        ],
    ),
    (Route::Svg, &["svg"]),
    (Route::Webp, &["webp"]),
    (Route::Heif, &["heic", "heif", "avif"]),
    (
        Route::Video(windows::core::w!("video/mp4")),
        &["mp4", "m4v"],
    ),
    (Route::Video(windows::core::w!("video/quicktime")), &["mov"]),
    (Route::Video(windows::core::w!("video/avi")), &["avi"]),
    (
        Route::Video(windows::core::w!("video/x-ms-wmv")),
        &["wmv", "asf"],
    ),
    (
        Route::Video(windows::core::w!("video/x-matroska")),
        &["mkv"],
    ),
    (Route::Video(windows::core::w!("video/webm")), &["webm"]),
    (
        Route::Video(windows::core::w!("video/mp2t")),
        &["ts", "mts", "m2ts"],
    ),
    (Route::Video(windows::core::w!("video/3gpp")), &["3gp"]),
];

pub(crate) fn route(path: &Path) -> Option<Route> {
    let ext = path.extension()?.to_str()?;
    FORMATS.iter().find_map(|&(route, extensions)| {
        extensions
            .iter()
            .any(|name| ext.eq_ignore_ascii_case(name))
            .then_some(route)
    })
}

pub(crate) fn is_video(path: &Path) -> bool {
    matches!(route(path), Some(Route::Video(_)))
}

pub(crate) fn video_mime(path: &Path) -> Option<windows::core::PCWSTR> {
    match route(path) {
        Some(Route::Video(mime)) => Some(mime),
        _ => None,
    }
}

pub(crate) fn picker_filter() -> Vec<u16> {
    let mut filter: Vec<u16> = "Photos and videos\0".encode_utf16().collect();
    let mut extensions = FORMATS
        .iter()
        .flat_map(|(_, extensions)| *extensions)
        .peekable();
    while let Some(extension) = extensions.next() {
        filter.extend("*.".encode_utf16());
        filter.extend(extension.encode_utf16());
        if extensions.peek().is_some() {
            filter.push(b';'.into());
        }
    }
    filter.extend("\0All files\0*.*\0\0".encode_utf16());
    filter
}
