// SPDX-License-Identifier: GPL-3.0-or-later
//! Lazy media-only FP16/scRGB output. Never captures the desktop or changes display settings.
use crate::{decode::Image, view::View};
use std::{
    cell::Cell,
    sync::{Arc, OnceLock, Weak},
};
use windows::{
    Win32::{
        Devices::Display::*,
        Foundation::*,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            },
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::{BeginPaint, EndPaint, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, PAINTSTRUCT},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{Interface, Result, w},
};

pub(crate) const REPAINT: u32 = WM_APP + 5;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Display {
    pub hdr: bool,
    pub peak: f32,
    pub sdr_white: f32,
}

pub(crate) fn display(hwnd: HWND) -> Result<Display> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut adapter_index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            adapter_index += 1;
            let mut output_index = 0;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                output_index += 1;
                if output.GetDesc()?.Monitor == monitor {
                    let output: IDXGIOutput6 = output.cast()?;
                    let desc = output.GetDesc1()?;
                    return Ok(Display {
                        hdr: desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                        peak: desc.MaxLuminance,
                        sdr_white: if desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                        {
                            sdr_white(&desc.DeviceName)?
                        } else {
                            80.0
                        },
                    });
                }
            }
        }
        Err(windows::core::Error::new(
            E_FAIL,
            "Cannot identify this window's display",
        ))
    }
}

fn sdr_white(device_name: &[u16; 32]) -> Result<f32> {
    unsafe {
        let (mut path_count, mut mode_count) = (0, 0);
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            .ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .ok()?;
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            WIN32_ERROR(DisplayConfigGetDeviceInfo(&mut source.header) as u32).ok()?;
            if &source.viewGdiDeviceName != device_name {
                continue;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            WIN32_ERROR(DisplayConfigGetDeviceInfo(&mut white.header) as u32).ok()?;
            // Windows specifies SDRWhiteLevel in thousandths of 80 nits.
            let nits = white.SDRWhiteLevel as f32 * 0.08;
            if nits >= 80.0 && nits.is_finite() {
                return Ok(nits);
            }
            return Err(windows::core::Error::new(
                E_FAIL,
                "Invalid Windows SDR white level",
            ));
        }
        Err(windows::core::Error::new(
            E_FAIL,
            "Cannot identify this display's SDR white level",
        ))
    }
}

fn object<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| windows::core::Error::new(E_FAIL, "Windows returned no graphics object"))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Parameters {
    output: [f32; 2],
    image: [f32; 2],
    pan: [f32; 2],
    scale: f32,
    angle: f32,
    white: f32,
    peak: f32,
    expansion: f32,
    padding: f32,
}

unsafe extern "system" fn surface_proc(
    hwnd: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    unsafe {
        match message {
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                if let Ok(parent) = GetParent(hwnd) {
                    let _ = PostMessageW(Some(parent), REPAINT, WPARAM(0), LPARAM(0));
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wp, lp)
    }
}

/// Owns one clipped child and one retained source texture; no photo render timer.
pub(crate) struct Surface {
    hwnd: HWND,
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain3,
    target: Option<ID3D11RenderTargetView>,
    _vertex: ID3D11VertexShader,
    _pixel: ID3D11PixelShader,
    _sampler: ID3D11SamplerState,
    _rasterizer: ID3D11RasterizerState,
    constants: ID3D11Buffer,
    texture: Option<ID3D11Texture2D>,
    source: Option<ID3D11ShaderResourceView>,
    uploaded: Option<Weak<Image>>,
    source_size: (u32, u32),
    size: (u32, u32),
    position: (i32, i32),
    hdr: bool,
    output: Display,
    shown: Cell<bool>,
}

impl Surface {
    pub(crate) fn size(&self) -> (u32, u32) {
        self.size
    }
    pub(crate) fn source_size(&self) -> (u32, u32) {
        self.source_size
    }

    pub(crate) fn has_presented(&self) -> bool {
        self.shown.get()
    }

    pub(crate) fn new(parent: HWND) -> Result<Self> {
        static REGISTERED: OnceLock<Result<()>> = OnceLock::new();
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            REGISTERED
                .get_or_init(|| {
                    let wc = WNDCLASSW {
                        hInstance: instance,
                        lpszClassName: w!("Foto.Native.MediaSurface"),
                        lpfnWndProc: Some(surface_proc),
                        ..Default::default()
                    };
                    if RegisterClassW(&wc) == 0 {
                        Err(windows::core::Error::from_thread())
                    } else {
                        Ok(())
                    }
                })
                .clone()?;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("Foto.Native.MediaSurface"),
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(instance),
                None,
            )?;
            match Self::create(hwnd, parent) {
                Ok(surface) => Ok(surface),
                Err(error) => {
                    let _ = DestroyWindow(hwnd);
                    Err(error)
                }
            }
        }
    }

    unsafe fn create(hwnd: HWND, parent: HWND) -> Result<Self> {
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = object(device)?;
            let context = object(context)?;
            let multithread: ID3D10Multithread = device.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            let mut vertex = None;
            let mut pixel = None;
            device.CreateVertexShader(
                include_bytes!(concat!(env!("OUT_DIR"), "/media_vs.cso")),
                None,
                Some(&mut vertex),
            )?;
            device.CreatePixelShader(
                include_bytes!(concat!(env!("OUT_DIR"), "/media_ps.cso")),
                None,
                Some(&mut pixel),
            )?;
            let vertex = object(vertex)?;
            let pixel = object(pixel)?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let sampler = object(sampler)?;
            let mut rasterizer = None;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut rasterizer),
            )?;
            let rasterizer = object(rasterizer)?;
            let mut constants = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<Parameters>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut constants),
            )?;
            let constants = object(constants)?;
            let dxgi: IDXGIDevice1 = device.cast()?;
            dxgi.SetMaximumFrameLatency(1)?;
            let adapter = dxgi.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let swapchain: IDXGISwapChain3 = factory
                .CreateSwapChainForHwnd(
                    &device,
                    hwnd,
                    &DXGI_SWAP_CHAIN_DESC1 {
                        Width: 1,
                        Height: 1,
                        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                        BufferCount: 2,
                        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                        Scaling: DXGI_SCALING_STRETCH,
                        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                        ..Default::default()
                    },
                    None,
                    None,
                )?
                .cast()?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            swapchain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)?;
            let backbuffer: ID3D11Texture2D = swapchain.GetBuffer(0)?;
            let mut target = None;
            device.CreateRenderTargetView(&backbuffer, None, Some(&mut target))?;
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&vertex, None);
            context.PSSetShader(&pixel, None);
            context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(constants.clone())]));
            context.RSSetState(&rasterizer);
            Ok(Self {
                hwnd,
                device,
                context,
                swapchain,
                target,
                _vertex: vertex,
                _pixel: pixel,
                _sampler: sampler,
                _rasterizer: rasterizer,
                constants,
                texture: None,
                source: None,
                uploaded: None,
                source_size: (0, 0),
                size: (1, 1),
                position: (0, 0),
                hdr: false,
                output: display(parent)?,
                shown: Cell::new(false),
            })
        }
    }

    pub(crate) fn set_hdr(
        &mut self,
        enabled: bool,
        parent: HWND,
    ) -> std::result::Result<(), String> {
        self.hdr = false;
        let output = display(parent).map_err(|e| format!("Cannot inspect HDR display: {e}"))?;
        if enabled && (!output.hdr || !output.peak.is_finite() || output.peak < 80.0) {
            return Err("HDR enhancement needs Windows HDR enabled on this display. Windows display settings were not changed.".into());
        }
        self.output = output;
        self.hdr = enabled;
        Ok(())
    }

    pub(crate) fn resize(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        unsafe {
            let size = (width as u32, height as u32);
            if self.position != (x, y) || size != self.size {
                SetWindowPos(
                    self.hwnd,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
                self.position = (x, y);
            }
            if size != self.size {
                self.context.OMSetRenderTargets(None, None);
                self.target = None;
                self.swapchain.ResizeBuffers(
                    2,
                    size.0,
                    size.1,
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                let backbuffer: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
                self.device
                    .CreateRenderTargetView(&backbuffer, None, Some(&mut self.target))?;
                self.size = size;
            }
        }
        Ok(())
    }

    pub(crate) fn texture(&mut self, width: u32, height: u32) -> Result<&ID3D11Texture2D> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(windows::core::Error::new(
                E_INVALIDARG,
                "Media dimensions exceed the GPU limit",
            ));
        }
        if self.source_size != (width, height) {
            self.source = None;
            self.texture = None;
            self.uploaded = None;
            unsafe {
                self.device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut self.texture),
                )?;
                self.device.CreateShaderResourceView(
                    self.texture.as_ref().unwrap(),
                    None,
                    Some(&mut self.source),
                )?;
            }
            self.source_size = (width, height);
        }
        Ok(self.texture.as_ref().unwrap())
    }

    pub(crate) fn photo(&mut self, image: &Arc<Image>, view: &View) -> Result<()> {
        self.texture(image.width, image.height)?;
        if self
            .uploaded
            .as_ref()
            .is_none_or(|old| old.as_ptr() != Arc::as_ptr(image))
        {
            unsafe {
                self.context.UpdateSubresource(
                    self.texture.as_ref().unwrap(),
                    0,
                    None,
                    image.pixels.as_ptr().cast(),
                    image.width * 4,
                    0,
                );
            }
            self.uploaded = Some(Arc::downgrade(image));
        }
        self.draw(view)?;
        self.present()
    }

    pub(crate) fn draw(&self, view: &View) -> Result<()> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| windows::core::Error::new(E_FAIL, "No media render target"))?;
        let peak = self.output.peak.clamp(80.0, 1000.0);
        let white = self.output.sdr_white.min(peak);
        let parameters = Parameters {
            output: [self.size.0 as f32, self.size.1 as f32],
            image: [self.source_size.0 as f32, self.source_size.1 as f32],
            pan: [view.pan.0, view.pan.1],
            scale: view.scale(self.source_size, (self.size.0 as f32, self.size.1 as f32)),
            angle: view.turns as f32 * std::f32::consts::FRAC_PI_2,
            white,
            peak,
            expansion: if self.hdr { 1.0 } else { 0.0 },
            padding: 0.0,
        };
        unsafe {
            self.context.UpdateSubresource(
                &self.constants,
                0,
                None,
                (&parameters as *const Parameters).cast(),
                0,
                0,
            );
            self.context
                .OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            self.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(source.clone())]));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }

    pub(crate) fn present(&self) -> Result<()> {
        unsafe {
            self.swapchain.Present(1, DXGI_PRESENT(0)).ok()?;
            if !self.shown.replace(true) {
                let _ = ShowWindow(self.hwnd, SW_SHOWNA);
            }
        }
        Ok(())
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            self.context.ClearState();
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
impl Surface {
    pub(crate) fn source_pixel(&self, column: u32) -> Result<[u8; 4]> {
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| windows::core::Error::new(E_FAIL, "No transferred video frame"))?;
        let row = tests::read_row(self, texture, column + 1)?;
        Ok(row[column as usize][..4].try_into().unwrap())
    }
}

#[cfg(test)]
#[path = "hdr_tests.rs"]
mod tests;
