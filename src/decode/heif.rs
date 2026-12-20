// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Image, MAX_PIXELS, bounded_size};
use std::{
    fs::File,
    io::{BufReader, Seek},
    path::Path,
};

const MAX_INPUT: u64 = 64 * 1024 * 1024;
const MAX_DECODER_MEMORY: u64 = 384 * 1024 * 1024;

pub(super) fn load(path: &Path) -> Result<Image, String> {
    let decode = || -> Result<Image, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_INPUT {
            return Err("expected a regular file no larger than 64 MiB".into());
        }
        let mut reader = BufReader::new(file);
        let info = heifer::read_info_reader(&mut reader)?;
        if bounded_size(info.width, info.height) != Some((info.width, info.height)) {
            return Err("dimensions exceed the portable HEIF limit".into());
        }
        reader.rewind()?;
        let options = heifer::Options::new()
            .with_max_threads(2)
            .with_max_pixels(MAX_PIXELS)
            .with_max_memory_bytes(MAX_DECODER_MEMORY);
        let image = heifer::decode_reader_srgb_rgba8(reader, &options)?;
        let (width, height) = (image.width, image.height);
        if bounded_size(width, height) != Some((width, height)) {
            return Err("dimensions exceed the portable HEIF limit".into());
        }
        let mut pixels = image.into_bgra8();
        for p in pixels.as_chunks_mut::<4>().0 {
            let alpha = u16::from(p[3]);
            if alpha != 255 {
                for c in &mut p[..3] {
                    *c = ((u16::from(*c) * alpha + 127) / 255) as u8;
                }
            }
        }
        Ok(Image {
            pixels,
            width,
            height,
            original: (width, height),
            animation: None,
        })
    };
    decode().map_err(|error| format!("Cannot decode HEIF-family image: {error}."))
}
