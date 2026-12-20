// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Animation, Image, bounded_size};
use std::{
    fs::{File, OpenOptions},
    io::{BufReader, Read, Seek},
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::null,
    sync::Arc,
};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, E_OUTOFMEMORY},
        Graphics::Imaging::*,
    },
    core::Interface,
};

// Includes retained frames, the working canvas, a restore snapshot, a decoded
// frame, and per-frame bookkeeping. WIC owns its codec-internal allocations.
const MAX_GIF_BYTES: u64 = 512 * 1024 * 1024;
const GIF_BOOKKEEPING_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Default)]
struct Control {
    disposal: u8,
    delay: u16,
    transparent: Option<u8>,
}

struct Frame {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    control: Control,
}

struct Gif {
    original: (u32, u32),
    size: (u32, u32),
    background: [u8; 4],
    background_index: Option<u8>,
    frames: Vec<Frame>,
    plays: Option<u32>,
}

fn invalid(message: impl Into<String>) -> windows::core::Error {
    windows::core::Error::new(E_INVALIDARG, message.into())
}

fn out_of_memory() -> windows::core::Error {
    windows::core::Error::new(E_OUTOFMEMORY, "Not enough memory for this GIF")
}

fn read_exact(reader: &mut impl Read, bytes: &mut [u8]) -> windows::core::Result<()> {
    reader
        .read_exact(bytes)
        .map_err(|error| invalid(format!("Invalid or truncated GIF: {error}")))
}

fn byte(reader: &mut impl Read) -> windows::core::Result<u8> {
    let mut value = [0];
    read_exact(reader, &mut value)?;
    Ok(value[0])
}

fn skip_sub_blocks(reader: &mut impl Read) -> windows::core::Result<()> {
    let mut block = [0; 255];
    loop {
        let length = byte(reader)? as usize;
        if length == 0 {
            return Ok(());
        }
        read_exact(reader, &mut block[..length])?;
    }
}

fn word(bytes: &[u8]) -> u32 {
    u16::from_le_bytes([bytes[0], bytes[1]]) as u32
}

fn check_budget(size: (u32, u32), count: u32) -> windows::core::Result<()> {
    if count == 0 {
        return Err(invalid("GIF has no image frames"));
    }
    let canvas = u64::from(size.0) * u64::from(size.1) * 4;
    let per_frame = (size_of::<Frame>()
        + size_of::<Image>()
        + size_of::<Arc<Image>>()
        + size_of::<u32>()
        + 2 * size_of::<usize>()) as u64;
    let total = canvas
        .checked_mul(u64::from(count) + 3)
        .and_then(|n| n.checked_add(per_frame * u64::from(count)))
        .and_then(|n| n.checked_add(GIF_BOOKKEEPING_BYTES));
    if total.is_none_or(|n| n > MAX_GIF_BYTES) {
        return Err(invalid(
            "GIF animation exceeds the 512 MiB decoded-memory limit",
        ));
    }
    Ok(())
}

// Read the GIF block stream before giving the same file handle to WIC. This
// finds loop extensions anywhere without retaining compressed image data.
fn metadata(file: &mut File, count: u32) -> windows::core::Result<Gif> {
    let mut reader = BufReader::new(file);
    let mut header = [0; 13];
    read_exact(&mut reader, &mut header)?;
    if &header[..6] != b"GIF87a" && &header[..6] != b"GIF89a" {
        return Err(invalid("Invalid GIF signature"));
    }
    let original = (word(&header[6..8]), word(&header[8..10]));
    let size = bounded_size(original.0, original.1)
        .ok_or_else(|| invalid("Invalid GIF logical canvas dimensions"))?;
    check_budget(size, count)?;

    let mut background = [0; 4];
    let mut background_index = None;
    if header[10] & 0x80 != 0 {
        let colors = 1usize << (usize::from(header[10] & 7) + 1);
        let mut palette = [0; 768];
        read_exact(&mut reader, &mut palette[..colors * 3])?;
        let index = header[11] as usize;
        if index >= colors {
            return Err(invalid("Invalid GIF background color index"));
        }
        let color = &palette[index * 3..index * 3 + 3];
        background = [color[2], color[1], color[0], 255];
        background_index = Some(header[11]);
    }

    let mut frames = Vec::new();
    frames
        .try_reserve_exact(count as usize)
        .map_err(|_| out_of_memory())?;
    let mut control = Control::default();
    let mut plays = Some(1);
    loop {
        match byte(&mut reader)? {
            0x3b => break,
            0x21 => match byte(&mut reader)? {
                0xf9 => {
                    if byte(&mut reader)? != 4 {
                        return Err(invalid("Invalid GIF graphic control extension"));
                    }
                    let mut data = [0; 4];
                    read_exact(&mut reader, &mut data)?;
                    if byte(&mut reader)? != 0 {
                        return Err(invalid("Invalid GIF graphic control terminator"));
                    }
                    control = Control {
                        disposal: (data[0] >> 2) & 7,
                        delay: u16::from_le_bytes([data[1], data[2]]),
                        transparent: (data[0] & 1 != 0).then_some(data[3]),
                    };
                }
                0xff => {
                    let length = byte(&mut reader)? as usize;
                    let mut block = [0; 255];
                    read_exact(&mut reader, &mut block[..length])?;
                    let looping = length == 11
                        && (&block[..11] == b"NETSCAPE2.0" || &block[..11] == b"ANIMEXTS1.0");
                    let mut found_loop = false;
                    loop {
                        let length = byte(&mut reader)? as usize;
                        if length == 0 {
                            break;
                        }
                        read_exact(&mut reader, &mut block[..length])?;
                        if looping && !found_loop && length >= 3 && block[0] == 1 {
                            let repeats = u16::from_le_bytes([block[1], block[2]]);
                            plays = if repeats == 0 {
                                None
                            } else {
                                Some(u32::from(repeats) + 1)
                            };
                            found_loop = true;
                        }
                    }
                    if looping && !found_loop {
                        return Err(invalid("Invalid GIF loop extension"));
                    }
                }
                label => {
                    skip_sub_blocks(&mut reader)?;
                    // Plain text is a graphic rendering block and consumes a GCE.
                    if label == 0x01 {
                        control = Control::default();
                    }
                }
            },
            0x2c => {
                let mut descriptor = [0; 9];
                read_exact(&mut reader, &mut descriptor)?;
                let frame = Frame {
                    left: word(&descriptor[0..2]),
                    top: word(&descriptor[2..4]),
                    width: word(&descriptor[4..6]),
                    height: word(&descriptor[6..8]),
                    control,
                };
                if frame.width == 0
                    || frame.height == 0
                    || frame.left + frame.width > original.0
                    || frame.top + frame.height > original.1
                {
                    return Err(invalid("Invalid GIF frame dimensions or offset"));
                }
                if frames.len() >= count as usize {
                    return Err(invalid("GIF frame count does not match its decoder"));
                }
                frames.push(frame);
                control = Control::default();
                if descriptor[8] & 0x80 != 0 {
                    let colors = 1usize << (usize::from(descriptor[8] & 7) + 1);
                    let mut palette = [0; 768];
                    read_exact(&mut reader, &mut palette[..colors * 3])?;
                }
                let _minimum_code_size = byte(&mut reader)?;
                skip_sub_blocks(&mut reader)?;
            }
            _ => return Err(invalid("Invalid GIF block")),
        }
    }
    if frames.len() != count as usize {
        return Err(invalid("GIF frame count does not match its decoder"));
    }
    Ok(Gif {
        original,
        size,
        background,
        background_index,
        frames,
        plays,
    })
}

fn buffer(mut pixels: Vec<u8>, length: usize) -> windows::core::Result<Vec<u8>> {
    if pixels.capacity() != length {
        pixels = Vec::new();
    }
    pixels
        .try_reserve_exact(length - pixels.len())
        .map_err(|_| out_of_memory())?;
    pixels.resize(length, 0);
    Ok(pixels)
}

fn copy_buffer(bytes: &[u8]) -> windows::core::Result<Vec<u8>> {
    let mut copy = buffer(Vec::new(), bytes.len())?;
    copy.copy_from_slice(bytes);
    Ok(copy)
}

fn background(gif: &Gif, control: Control) -> [u8; 4] {
    if gif.background_index.is_none() || control.transparent.is_some() {
        [0; 4]
    } else {
        gif.background
    }
}

fn fill(canvas: &mut [u8], color: [u8; 4]) {
    for pixel in canvas.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&color);
    }
}

#[derive(Clone, Copy)]
struct Rect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

// Sample the same logical-canvas pixels for every frame. This makes
// composition and disposal equivalent to sampling a fully composed canvas.
fn sample(position: u32, source: u32, target: u32) -> u32 {
    ((u64::from(position) * 2 + 1) * u64::from(source) / (u64::from(target) * 2)) as u32
}

fn sampled_edge(edge: u32, source: u32, target: u32) -> u32 {
    let (mut low, mut high) = (0, target);
    while low < high {
        let middle = low + (high - low) / 2;
        if sample(middle, source, target) < edge {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

fn scaled_rect(gif: &Gif, frame: &Frame) -> Rect {
    Rect {
        left: sampled_edge(frame.left, gif.original.0, gif.size.0),
        top: sampled_edge(frame.top, gif.original.1, gif.size.1),
        right: sampled_edge(frame.left + frame.width, gif.original.0, gif.size.0),
        bottom: sampled_edge(frame.top + frame.height, gif.original.1, gif.size.1),
    }
}

fn blend(dst: &mut [u8], src: &[u8]) {
    let alpha = u32::from(src[3]);
    if alpha == 255 {
        dst.copy_from_slice(src);
    } else if alpha != 0 {
        for channel in 0..4 {
            dst[channel] = (u32::from(src[channel])
                + (u32::from(dst[channel]) * (255 - alpha) + 127) / 255)
                .min(255) as u8;
        }
    }
}

fn composite(canvas: &mut [u8], canvas_width: u32, rect: Rect, source: &[u8]) {
    let row_bytes = (rect.right - rect.left) as usize * 4;
    for (row, source_row) in source.chunks_exact(row_bytes).enumerate() {
        let offset = ((rect.top as usize + row) * canvas_width as usize + rect.left as usize) * 4;
        let target = &mut canvas[offset..offset + row_bytes];
        for (dst, src) in target
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(source_row.as_chunks::<4>().0)
        {
            blend(dst, src);
        }
    }
}

fn composite_sampled_row(
    canvas: &mut [u8],
    canvas_width: u32,
    rect: Rect,
    y: u32,
    source: &[u8],
    source_x: &[usize],
) {
    let offset = (y as usize * canvas_width as usize + rect.left as usize) * 4;
    for (dst, x) in canvas[offset..offset + source_x.len() * 4]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(source_x)
    {
        blend(dst, &source[*x..*x + 4]);
    }
}

fn clear_rect(canvas: &mut [u8], canvas_width: u32, rect: Rect, color: [u8; 4]) {
    let row_bytes = (rect.right - rect.left) as usize * 4;
    for y in rect.top..rect.bottom {
        let offset = (y as usize * canvas_width as usize + rect.left as usize) * 4;
        fill(&mut canvas[offset..offset + row_bytes], color);
    }
}

pub(super) struct Media {
    frames: Vec<Arc<Image>>,
    delays_ms: Vec<u32>,
    plays: Option<u32>,
}

impl Media {
    pub(super) fn into_image(self) -> Image {
        let Self {
            mut frames,
            delays_ms,
            plays,
        } = self;
        let mut image = Arc::into_inner(frames.remove(0)).expect("new decoded frame has one owner");
        if !frames.is_empty() {
            image.animation = Some(Box::new(Animation {
                frames,
                delays_ms,
                plays,
            }));
        }
        image
    }
}

pub(super) unsafe fn load(
    factory: &IWICImagingFactory,
    path: &Path,
    pixels: Vec<u8>,
    count: u32,
) -> windows::core::Result<Media> {
    unsafe {
        // FILE_SHARE_READ prevents changes between metadata parsing and pixel
        // decoding. The handle remains alive until after the decoder is dropped.
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(path)
            .map_err(|error| invalid(format!("Cannot read GIF: {error}")))?;
        let gif = metadata(&mut file, count)?;
        file.rewind()
            .map_err(|error| invalid(format!("Cannot seek GIF: {error}")))?;
        let decoder = factory.CreateDecoderFromFileHandle(
            file.as_raw_handle() as usize,
            null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        if decoder.GetContainerFormat()? != GUID_ContainerFormatGif
            || decoder.GetFrameCount()? != count
        {
            return Err(invalid("GIF changed while it was being opened"));
        }
        let canvas_len = gif.size.0 as usize * gif.size.1 as usize * 4;
        let mut canvas = buffer(pixels, canvas_len)?;
        fill(
            &mut canvas,
            if gif.frames[0].control.transparent.is_some() {
                [0; 4]
            } else {
                background(&gif, gif.frames[0].control)
            },
        );
        let mut frames = Vec::new();
        let mut delays_ms = Vec::new();
        frames
            .try_reserve_exact(count as usize)
            .map_err(|_| out_of_memory())?;
        delays_ms
            .try_reserve_exact(count as usize)
            .map_err(|_| out_of_memory())?;

        for (index, frame) in gif.frames.iter().enumerate() {
            let last = index + 1 == gif.frames.len();
            let saved = if !last && frame.control.disposal == 3 {
                Some(copy_buffer(&canvas)?)
            } else {
                None
            };
            let rect = scaled_rect(&gif, frame);
            let decoded = decoder.GetFrame(index as u32)?;
            let (mut source_width, mut source_height) = (0, 0);
            decoded.GetSize(&mut source_width, &mut source_height)?;
            if (source_width, source_height) != (frame.width, frame.height) {
                return Err(invalid("GIF frame size does not match its decoder"));
            }
            let source: IWICBitmapSource = decoded.cast()?;
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let source: IWICBitmapSource = converter.cast()?;
            if rect.left == rect.right || rect.top == rect.bottom {
                // Even an unsampled frame must be decoded rather than silently
                // accepting a corrupt image block.
                let clip = WICRect {
                    X: 0,
                    Y: 0,
                    Width: 1,
                    Height: 1,
                };
                source.CopyPixels(&clip, 4, &mut [0; 4])?;
            } else if gif.size == gif.original
                && frame.left == 0
                && frame.top == 0
                && (frame.width, frame.height) == gif.size
                && frame.control.transparent.is_none()
            {
                // Opaque full-canvas frames can overwrite the working buffer.
                source.CopyPixels(null(), frame.width * 4, &mut canvas)?;
            } else if gif.size == gif.original {
                let mut raw = buffer(Vec::new(), frame.width as usize * frame.height as usize * 4)?;
                source.CopyPixels(null(), frame.width * 4, &mut raw)?;
                composite(&mut canvas, gif.size.0, rect, &raw);
            } else {
                let mut source_x = Vec::new();
                source_x
                    .try_reserve_exact((rect.right - rect.left) as usize)
                    .map_err(|_| out_of_memory())?;
                source_x
                    .extend((rect.left..rect.right).map(|x| {
                        (sample(x, gif.original.0, gif.size.0) - frame.left) as usize * 4
                    }));
                let source_len = u64::from(frame.width) * u64::from(frame.height) * 4;
                if source_len <= canvas_len as u64 {
                    // Small source rectangles can be decoded once, then sampled.
                    let mut raw = buffer(Vec::new(), source_len as usize)?;
                    source.CopyPixels(null(), frame.width * 4, &mut raw)?;
                    let row_bytes = frame.width as usize * 4;
                    for y in rect.top..rect.bottom {
                        let row = (sample(y, gif.original.1, gif.size.1) - frame.top) as usize;
                        composite_sampled_row(
                            &mut canvas,
                            gif.size.0,
                            rect,
                            y,
                            &raw[row * row_bytes..(row + 1) * row_bytes],
                            &source_x,
                        );
                    }
                } else {
                    // A source frame may be much larger than the bounded canvas.
                    // Decode only one source row at a time in that case.
                    let row_bytes = frame.width as usize * 4;
                    let mut row = buffer(Vec::new(), row_bytes)?;
                    for y in rect.top..rect.bottom {
                        let source_y = sample(y, gif.original.1, gif.size.1) - frame.top;
                        let clip = WICRect {
                            X: 0,
                            Y: source_y as i32,
                            Width: frame.width as i32,
                            Height: 1,
                        };
                        source.CopyPixels(&clip, frame.width * 4, &mut row)?;
                        composite_sampled_row(&mut canvas, gif.size.0, rect, y, &row, &source_x);
                    }
                }
            }
            let pixels = if last {
                std::mem::take(&mut canvas)
            } else {
                copy_buffer(&canvas)?
            };
            frames.push(Arc::new(Image {
                pixels,
                width: gif.size.0,
                height: gif.size.1,
                original: gif.original,
                animation: None,
            }));
            delays_ms.push(u32::from(frame.control.delay).max(1) * 10);
            if !last {
                match frame.control.disposal {
                    2 => clear_rect(
                        &mut canvas,
                        gif.size.0,
                        rect,
                        background(&gif, frame.control),
                    ),
                    3 => canvas = saved.expect("restore-previous snapshot"),
                    _ => {}
                }
            }
        }
        // A one-frame GIF is a still, even if it contains a loop extension.
        let plays = if count == 1 { Some(1) } else { gif.plays };
        Ok(Media {
            frames,
            delays_ms,
            plays,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decoder;
    use std::{
        os::windows::ffi::OsStrExt,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[derive(Clone, Copy)]
    struct TestFrame<'a> {
        rect: (u16, u16, u16, u16),
        pixels: &'a [u8],
        disposal: u8,
        delay: Option<u16>,
        transparent: Option<u8>,
        local_palette: bool,
    }

    fn loop_extension(bytes: &mut Vec<u8>, repeats: u16) {
        bytes.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01");
        bytes.extend_from_slice(&repeats.to_le_bytes());
        bytes.push(0);
    }

    fn encoded_gif(
        size: (u16, u16),
        background_index: u8,
        repeats: Option<u16>,
        loop_after_first_frame: bool,
        frames: &[TestFrame<'_>],
    ) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&size.0.to_le_bytes());
        bytes.extend_from_slice(&size.1.to_le_bytes());
        bytes.extend_from_slice(&[0x81, background_index, 0]);
        // Global palette: black, red, green, blue.
        bytes.extend_from_slice(&[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]);
        // An unrelated application extension must not hide a later loop block.
        bytes.extend_from_slice(b"\x21\xff\x0bOTHERAPP1.0\x01\x42\x00");
        if !loop_after_first_frame && let Some(repeats) = repeats {
            loop_extension(&mut bytes, repeats);
        }
        for (index, frame) in frames.iter().enumerate() {
            if frame.delay.is_some() || frame.disposal != 0 || frame.transparent.is_some() {
                bytes.extend_from_slice(&[
                    0x21,
                    0xf9,
                    4,
                    (frame.disposal << 2) | u8::from(frame.transparent.is_some()),
                ]);
                bytes.extend_from_slice(&frame.delay.unwrap_or(0).to_le_bytes());
                bytes.extend_from_slice(&[frame.transparent.unwrap_or(0), 0]);
            }
            bytes.push(0x2c);
            for coordinate in [frame.rect.0, frame.rect.1, frame.rect.2, frame.rect.3] {
                bytes.extend_from_slice(&coordinate.to_le_bytes());
            }
            bytes.push(if frame.local_palette { 0x81 } else { 0 });
            if frame.local_palette {
                // Local palette: black, yellow, magenta, cyan.
                bytes.extend_from_slice(&[0, 0, 0, 255, 255, 0, 255, 0, 255, 0, 255, 255]);
            }
            assert_eq!(
                frame.pixels.len(),
                usize::from(frame.rect.2) * usize::from(frame.rect.3)
            );
            // Clearing the LZW dictionary before every literal keeps all codes
            // three bits wide and makes these small test images deterministic.
            let mut encoded = Vec::new();
            let (mut bits, mut used) = (0u32, 0u32);
            for code in frame.pixels.iter().flat_map(|pixel| [4, *pixel]).chain([5]) {
                bits |= u32::from(code) << used;
                used += 3;
                while used >= 8 {
                    encoded.push(bits as u8);
                    bits >>= 8;
                    used -= 8;
                }
            }
            if used > 0 {
                encoded.push(bits as u8);
            }
            assert!(encoded.len() < 256);
            bytes.extend_from_slice(&[2, encoded.len() as u8]);
            bytes.extend_from_slice(&encoded);
            bytes.push(0);
            if index == 0
                && loop_after_first_frame
                && let Some(repeats) = repeats
            {
                loop_extension(&mut bytes, repeats);
            }
        }
        bytes.push(0x3b);
        bytes
    }

    fn decode_bytes(bytes: &[u8], pixels: Vec<u8>) -> Result<Media, String> {
        static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "foto-gif-test-{}-{}.gif",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            std::io::Write::write_all(&mut file, bytes).unwrap();
        }
        let codec = Decoder::new().unwrap();
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let result = unsafe {
            use windows::{Win32::Foundation::GENERIC_READ, core::PCWSTR};
            codec
                .factory
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .and_then(|decoder| decoder.GetFrameCount())
                .and_then(|count| load(&codec.factory, &path, pixels, count))
        }
        .map_err(|error| error.to_string());
        std::fs::remove_file(path).unwrap();
        result
    }

    fn pixel(image: &Image, x: u32, y: u32) -> &[u8] {
        let offset = ((y * image.width + x) * 4) as usize;
        &image.pixels[offset..offset + 4]
    }

    #[test]
    fn partial_frames_use_local_palette_transparency_delays_and_finite_repeats() {
        let frames = [
            TestFrame {
                rect: (0, 0, 3, 2),
                pixels: &[1, 1, 1, 1, 1, 1],
                disposal: 1,
                delay: Some(2),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (1, 0, 2, 2),
                pixels: &[1, 0, 0, 1],
                disposal: 1,
                delay: Some(7),
                transparent: Some(0),
                local_palette: true,
            },
        ];
        let media =
            decode_bytes(&encoded_gif((3, 2), 0, Some(2), true, &frames), Vec::new()).unwrap();
        assert_eq!(media.frames.len(), 2);
        assert_eq!(media.delays_ms, [20, 70]);
        assert_eq!(media.plays, Some(3));
        for image in &media.frames {
            assert_eq!(image.size(), (3, 2));
            assert_eq!(image.original, (3, 2));
        }
        let red = &[0, 0, 255, 255];
        let yellow = &[0, 255, 255, 255];
        assert_eq!(pixel(&media.frames[0], 1, 0), red);
        assert_eq!(pixel(&media.frames[1], 0, 0), red);
        assert_eq!(pixel(&media.frames[1], 1, 0), yellow);
        assert_eq!(pixel(&media.frames[1], 2, 0), red);
        assert_eq!(pixel(&media.frames[1], 1, 1), red);
        assert_eq!(pixel(&media.frames[1], 2, 1), yellow);

        let mut alternate = encoded_gif((3, 2), 0, Some(1), false, &frames);
        let identifier = alternate
            .windows(11)
            .position(|part| part == b"NETSCAPE2.0")
            .unwrap();
        alternate[identifier..identifier + 11].copy_from_slice(b"ANIMEXTS1.0");
        assert_eq!(decode_bytes(&alternate, Vec::new()).unwrap().plays, Some(2));
    }

    #[test]
    fn background_disposal_restores_logical_background_and_transparency() {
        let frames = [
            TestFrame {
                rect: (0, 0, 1, 1),
                pixels: &[1],
                disposal: 2,
                delay: Some(3),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (1, 0, 1, 1),
                pixels: &[3],
                disposal: 1,
                delay: Some(4),
                transparent: None,
                local_palette: false,
            },
        ];
        let media =
            decode_bytes(&encoded_gif((3, 1), 2, None, false, &frames), Vec::new()).unwrap();
        assert_eq!(media.plays, Some(1));
        assert_eq!(pixel(&media.frames[0], 0, 0), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[0], 1, 0), &[0, 255, 0, 255]);
        assert_eq!(pixel(&media.frames[1], 0, 0), &[0, 255, 0, 255]);
        assert_eq!(pixel(&media.frames[1], 1, 0), &[255, 0, 0, 255]);
        assert_eq!(pixel(&media.frames[1], 2, 0), &[0, 255, 0, 255]);

        let transparent_frames = [
            TestFrame {
                transparent: Some(0),
                ..frames[0]
            },
            TestFrame {
                transparent: Some(0),
                ..frames[1]
            },
        ];
        let media = decode_bytes(
            &encoded_gif((3, 1), 0, None, false, &transparent_frames),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(pixel(&media.frames[0], 0, 0), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[0], 1, 0), &[0, 0, 0, 0]);
        assert_eq!(pixel(&media.frames[1], 0, 0), &[0, 0, 0, 0]);
        assert_eq!(pixel(&media.frames[1], 1, 0), &[255, 0, 0, 255]);
        let mismatched = [
            TestFrame {
                rect: (1, 1, 2, 1),
                pixels: &[1, 2],
                disposal: 2,
                delay: Some(1),
                transparent: Some(2),
                local_palette: false,
            },
            TestFrame {
                rect: (0, 0, 1, 1),
                pixels: &[2],
                disposal: 1,
                delay: Some(1),
                transparent: Some(2),
                local_palette: false,
            },
        ];
        let media = decode_bytes(
            &encoded_gif((3, 2), 0, None, false, &mismatched),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(pixel(&media.frames[0], 1, 1), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[1], 1, 1), &[0, 0, 0, 0]);
        assert_eq!(pixel(&media.frames[1], 2, 1), &[0, 0, 0, 0]);
    }

    #[test]
    fn restore_previous_reinstates_the_canvas_before_that_frame() {
        let frames = [
            TestFrame {
                rect: (0, 0, 1, 1),
                pixels: &[1],
                disposal: 0,
                delay: None,
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (1, 0, 1, 1),
                pixels: &[3],
                disposal: 3,
                delay: Some(5),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (2, 0, 1, 1),
                pixels: &[2],
                disposal: 1,
                delay: Some(6),
                transparent: None,
                local_palette: false,
            },
        ];
        let media =
            decode_bytes(&encoded_gif((3, 1), 0, None, false, &frames), Vec::new()).unwrap();
        assert_eq!(media.delays_ms, [10, 50, 60]);
        assert_eq!(pixel(&media.frames[1], 0, 0), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[1], 1, 0), &[255, 0, 0, 255]);
        assert_eq!(pixel(&media.frames[2], 0, 0), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[2], 1, 0), &[0, 0, 0, 255]);
        assert_eq!(pixel(&media.frames[2], 2, 0), &[0, 255, 0, 255]);
    }

    #[test]
    fn still_gif_uses_logical_canvas_transparency_and_recycled_pixels() {
        let frames = [TestFrame {
            rect: (1, 1, 2, 1),
            pixels: &[1, 2],
            disposal: 1,
            delay: Some(0),
            transparent: Some(2),
            local_palette: false,
        }];
        let bytes = encoded_gif((3, 2), 0, Some(0), false, &frames);
        let pixels = vec![0x5a; 3 * 2 * 4];
        let pointer = pixels.as_ptr();
        let media = decode_bytes(&bytes, pixels).unwrap();
        assert_eq!(media.frames.len(), 1);
        assert_eq!(media.delays_ms, [10]);
        assert_eq!(media.plays, Some(1));
        let image = &media.frames[0];
        assert_eq!(image.pixels.as_ptr(), pointer);
        assert_eq!(image.size(), (3, 2));
        assert_eq!(image.original, (3, 2));
        assert_eq!(pixel(image, 0, 0), &[0, 0, 0, 0]);
        assert_eq!(pixel(image, 1, 1), &[0, 0, 255, 255]);
        assert_eq!(pixel(image, 2, 1), &[0, 0, 0, 0]);
    }

    #[test]
    fn oversized_canvas_is_bounded_and_animation_budget_is_explicit() {
        let tiny = [TestFrame {
            rect: (8999, 0, 1, 1),
            pixels: &[1],
            disposal: 1,
            delay: Some(1),
            transparent: None,
            local_palette: false,
        }];
        let media =
            decode_bytes(&encoded_gif((9000, 1), 0, None, false, &tiny), Vec::new()).unwrap();
        let image = &media.frames[0];
        assert_eq!(image.original, (9000, 1));
        assert_eq!(image.size(), (8192, 1));
        assert_eq!(pixel(image, 8191, 0), &[0, 0, 255, 255]);

        // Downscaling samples the logical canvas consistently across frames:
        // source x=1 maps to output x=0, while source x=0 is not sampled.
        let sampled = [
            TestFrame {
                rect: (1, 0, 1, 1),
                pixels: &[1],
                disposal: 2,
                delay: Some(1),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (0, 0, 1, 1),
                pixels: &[3],
                disposal: 1,
                delay: Some(1),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (1, 0, 1, 1),
                pixels: &[2],
                disposal: 1,
                delay: Some(1),
                transparent: None,
                local_palette: false,
            },
        ];
        let media = decode_bytes(
            &encoded_gif((16384, 1), 0, None, false, &sampled),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(media.frames[0].size(), (8192, 1));
        assert_eq!(pixel(&media.frames[0], 0, 0), &[0, 0, 255, 255]);
        assert_eq!(pixel(&media.frames[1], 0, 0), &[0, 0, 0, 255]);
        assert_eq!(pixel(&media.frames[2], 0, 0), &[0, 255, 0, 255]);

        let frames = [
            TestFrame {
                rect: (0, 0, 1, 1),
                pixels: &[1],
                disposal: 1,
                delay: Some(1),
                transparent: None,
                local_palette: false,
            },
            TestFrame {
                rect: (1, 0, 1, 1),
                pixels: &[3],
                disposal: 1,
                delay: Some(1),
                transparent: None,
                local_palette: false,
            },
        ];
        let result = decode_bytes(
            &encoded_gif((8192, 8192), 0, None, false, &frames),
            Vec::new(),
        );
        assert!(
            result
                .err()
                .unwrap()
                .contains("512 MiB decoded-memory limit")
        );
    }
}
