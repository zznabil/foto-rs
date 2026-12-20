// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

pub(super) fn read_row(
    surface: &Surface,
    texture: &ID3D11Texture2D,
    width: u32,
) -> Result<Vec<[u8; 8]>> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let bpp = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            8
        } else {
            4
        };
        desc.Width = width;
        desc.Height = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        surface
            .device
            .CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = object(staging)?;
        surface.context.CopySubresourceRegion(
            &staging,
            0,
            0,
            0,
            0,
            texture,
            0,
            Some(&D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: width,
                bottom: 1,
                back: 1,
            }),
        );
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        surface
            .context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), width as usize * bpp);
        let result = bytes
            .chunks_exact(bpp)
            .map(|pixel| {
                let mut value = [0; 8];
                value[..bpp].copy_from_slice(pixel);
                value
            })
            .collect();
        surface.context.Unmap(&staging, 0);
        Ok(result)
    }
}

fn half(bytes: &[u8]) -> f64 {
    let bits = u16::from_le_bytes(bytes.try_into().unwrap());
    let exponent = (bits >> 10) & 31;
    let mantissa = f64::from(bits & 1023);
    let magnitude = if exponent == 0 {
        mantissa * 2.0_f64.powi(-24)
    } else if exponent == 31 {
        f64::INFINITY
    } else {
        (1.0 + mantissa / 1024.0) * 2.0_f64.powi(i32::from(exponent) - 15)
    };
    if bits & 0x8000 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

#[test]
fn production_shader_preserves_sdr_and_expands_bounded_linear_hdr() {
    unsafe {
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("Foto HDR test"),
            WS_POPUP,
            0,
            0,
            256,
            1,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let window = Window(hwnd);
        let mut surface = Surface::new(window.0).unwrap();
        eprintln!("HDR_DISPLAY {:?}", surface.output);
        // Offscreen colour oracle: does not enable Windows HDR or claim physical luminance.
        surface.output = Display {
            hdr: true,
            peak: 1000.0,
            sdr_white: 203.0,
        };
        surface.resize(0, 0, 256, 1).unwrap();
        assert_eq!(
            GetWindowLongPtrW(surface.hwnd, GWL_STYLE) as u32 & WS_VISIBLE.0,
            0,
            "A resized media child must not expose an unpresented swap chain"
        );
        let image = Arc::new(Image {
            pixels: (0..=255)
                .flat_map(|value| [value, value, value, 255])
                .collect(),
            width: 256,
            height: 1,
            original: (256, 1),
            animation: None,
        });
        let view = View::default();
        surface.photo(&image, &view).unwrap();
        assert_ne!(
            GetWindowLongPtrW(surface.hwnd, GWL_STYLE) as u32 & WS_VISIBLE.0,
            0,
            "Reveal the media child only after its first rendered photo"
        );
        let read = |surface: &Surface| {
            let texture: ID3D11Texture2D = surface.swapchain.GetBuffer(0).unwrap();
            read_row(surface, &texture, 256)
                .unwrap()
                .into_iter()
                .map(|pixel| half(&pixel[..2]))
                .collect::<Vec<_>>()
        };
        surface.draw(&view).unwrap();
        let off = read(&surface);
        assert_eq!(off[0], 0.0);
        assert!((off[255] - 203.0 / 80.0).abs() < 0.003);
        surface.hdr = true;
        surface.draw(&view).unwrap();
        let on = read(&surface);
        let decode = |value: f64| {
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        for (index, (&actual, &sdr)) in on.iter().zip(&off).enumerate() {
            let linear = decode(index as f64 / 255.0);
            let h = 1000.0 / 203.0;
            let expected = h * 0.99 * linear / (h - 0.01 - (h - 1.0) * linear) * 203.0 / 80.0;
            assert!(actual.is_finite() && (0.0..=12.51).contains(&actual));
            assert!(
                (actual - expected).abs() < 0.012,
                "HDR pixel {index}: {actual} vs {expected}"
            );
            assert!(
                (sdr - linear * 203.0 / 80.0).abs() < 0.003,
                "SDR bypass pixel {index}"
            );
        }
        assert!(
            on.windows(2).all(|pair| pair[0] < pair[1]),
            "Every adjacent 8-bit shadow and highlight step must remain distinct"
        );
        assert_eq!(on[0], 0.0);
        assert!((on[255] - 12.5).abs() < 0.01);
        assert!(
            on[255] > off[255] * 4.0,
            "The shader must emit real super-white scRGB, not clipped SDR"
        );
        surface.hdr = false;
        surface.draw(&view).unwrap();
        assert_eq!(
            read(&surface),
            off,
            "Disabling HDR restores the original SDR mapping"
        );

        // Exercise colour volume independently of the grey ramp. No channel may
        // acquire an offset, change chromaticity, or exceed the display ceiling.
        let levels = [0u8, 1, 2, 8, 16, 32, 64, 128, 192, 254, 255];
        let mut patches = Vec::new();
        for r in levels {
            for g in levels {
                for b in levels {
                    patches.push([b, g, r, 255]);
                }
            }
        }
        let width = patches.len() as u32;
        let colours = Arc::new(Image {
            pixels: patches.iter().flatten().copied().collect(),
            width,
            height: 1,
            original: (width, 1),
            animation: None,
        });
        surface.resize(0, 0, width as i32, 1).unwrap();
        surface.photo(&colours, &view).unwrap();
        for white in [80.0f32, 203.0, 300.0] {
            surface.output.sdr_white = white;
            for peak in [300.0f32, 600.0, 1000.0] {
                surface.output.peak = peak;
                surface.hdr = true;
                surface.draw(&view).unwrap();
                let texture: ID3D11Texture2D = surface.swapchain.GetBuffer(0).unwrap();
                let pixels = read_row(&surface, &texture, width).unwrap();
                for (index, (patch, pixel)) in patches.iter().zip(pixels).enumerate() {
                    let rgb = [patch[2], patch[1], patch[0]].map(|v| decode(f64::from(v) / 255.0));
                    let actual = [half(&pixel[..2]), half(&pixel[2..4]), half(&pixel[4..6])];
                    let luma = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
                    let headroom = f64::from(peak / white);
                    let gain = headroom * 0.99 / (headroom - 0.01 - (headroom - 1.0) * luma);
                    for channel in 0..3 {
                        let expected = rgb[channel] * gain * f64::from(white) / 80.0;
                        assert!(actual[channel].is_finite() && actual[channel] >= 0.0);
                        assert!(actual[channel] <= f64::from(peak) / 80.0 + 0.01);
                        assert!(
                            (actual[channel] - expected).abs() <= (expected * 0.002).max(0.0000002),
                            "{peak}-nit patch {index}, channel {channel}: {} vs {expected}",
                            actual[channel]
                        );
                        if rgb[channel] == 0.0 {
                            assert_eq!(actual[channel], 0.0, "No lifted black or colour leakage");
                        }
                    }
                    let sum: f64 = actual.iter().sum();
                    let original_sum: f64 = rgb.iter().sum();
                    if original_sum > 0.0 {
                        for channel in 0..3 {
                            assert!(
                                (actual[channel] / sum - rgb[channel] / original_sum).abs() < 0.001,
                                "Hue/saturation drift at {peak}-nit patch {index}"
                            );
                        }
                    }
                    assert_eq!(half(&pixel[6..8]), 1.0);
                }
            }
        }

        surface.resize(0, 0, 256, 1).unwrap();
        for white in [80.0f32, 203.0, 300.0] {
            surface.output.sdr_white = white;
            surface.output.peak = 1000.0;
            surface.hdr = false;
            surface.photo(&image, &view).unwrap();
            surface.draw(&view).unwrap();
            let off = read(&surface);
            assert!((off[255] - f64::from(white) / 80.0).abs() < 0.004);
            surface.hdr = true;
            surface.draw(&view).unwrap();
            let on = read(&surface);
            assert_eq!(on[0], 0.0);
            assert!(on.windows(2).all(|pair| pair[0] < pair[1]));
            assert!((on[255] - 12.5).abs() < 0.01);
            for index in 1..=10 {
                assert!(
                    (0.98..=1.01).contains(&(on[index] / off[index])),
                    "SDR white {white}: lifted or crushed near-black step {index}"
                );
            }
            surface.hdr = false;
            surface.draw(&view).unwrap();
            assert_eq!(read(&surface), off);
        }

        // Transparent edges must composite in linear light, never add a halo
        // or brighten the viewing canvas when enhancement is enabled.
        let alpha = Arc::new(Image {
            pixels: (0..=255).flat_map(|a| [a, a, a, a]).collect(),
            width: 256,
            height: 1,
            original: (256, 1),
            animation: None,
        });
        for white in [80.0f32, 203.0, 300.0] {
            surface.output.sdr_white = white;
            surface.hdr = true;
            surface.photo(&alpha, &view).unwrap();
            surface.draw(&view).unwrap();
            let texture: ID3D11Texture2D = surface.swapchain.GetBuffer(0).unwrap();
            let pixels = read_row(&surface, &texture, 256).unwrap();
            for (index, pixel) in pixels.iter().enumerate() {
                let opacity = index as f64 / 255.0;
                for (channel, canvas) in [17.0, 18.0, 20.0].into_iter().enumerate() {
                    let expected = decode(canvas / 255.0) * f64::from(white) / 80.0
                        * (1.0 - opacity)
                        + 12.5 * opacity;
                    let actual = half(&pixel[channel * 2..channel * 2 + 2]);
                    assert!(
                        (actual - expected).abs() <= (expected * 0.002).max(0.000002),
                        "Alpha {index}, SDR white {white}, channel {channel}: {actual} vs {expected}"
                    );
                }
            }
            let canvas_on = pixels[0];
            surface.hdr = false;
            surface.draw(&view).unwrap();
            let canvas_off = read_row(&surface, &texture, 1).unwrap()[0];
            assert_eq!(canvas_on, canvas_off, "HDR must not brighten the canvas");
        }
    }
}
