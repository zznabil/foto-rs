// SPDX-License-Identifier: GPL-3.0-or-later
use crate::decode::{Image, bounded_size};
use image_webp::WebPDecoder;
use std::{fs::File, io::BufReader, path::Path};

const MAX_INPUT: u64 = 32 * 1024 * 1024;
const DECODER_MEMORY: usize = 128 * 1024 * 1024;

pub(crate) fn load(path: &Path) -> Result<Image, String> {
    let decode = || -> Result<Image, Box<dyn std::error::Error>> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_INPUT {
            return Err("expected a regular file no larger than 32 MiB".into());
        }
        let mut decoder = WebPDecoder::new(BufReader::new(file))?;
        decoder.set_memory_limit(DECODER_MEMORY);
        let (width, height) = decoder.dimensions();
        if bounded_size(width, height) != Some((width, height)) {
            return Err("dimensions exceed the portable WebP limit".into());
        }
        let len = decoder.output_buffer_size().ok_or("invalid output size")?;
        let bgra_len = width as usize * height as usize * 4;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(bgra_len)?;
        pixels.resize(bgra_len, 0);
        decoder.read_image(&mut pixels[..len])?;
        if decoder.has_alpha() {
            for p in pixels.as_chunks_mut::<4>().0 {
                let a = u16::from(p[3]);
                for c in &mut p[..3] {
                    *c = ((u16::from(*c) * a + 127) / 255) as u8;
                }
                p.swap(0, 2);
            }
        } else {
            // Widen backwards in the existing output buffer; no second allocation.
            for i in (0..bgra_len / 4).rev() {
                let (r, g, b) = (pixels[i * 3], pixels[i * 3 + 1], pixels[i * 3 + 2]);
                pixels[i * 4..i * 4 + 4].copy_from_slice(&[b, g, r, 255]);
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
    decode().map_err(|error| format!("Cannot decode WebP: {error}."))
}
