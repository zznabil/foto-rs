// SPDX-License-Identifier: GPL-3.0-or-later
//! A process-local synchronous Media Foundation decoder; the system still owns
//! demuxing, audio, the playback clock, and frame transfer to the HDR surface.
use super::{MediaLibrary, c_void};
use sk_vpx_sys::{Decoder, Format};
use std::{
    mem::{ManuallyDrop, transmute},
    ptr::null_mut,
    sync::{Arc, Mutex, MutexGuard},
};
use windows::{
    Win32::{
        Foundation::*,
        Media::MediaFoundation::*,
        System::Com::{CoTaskMemFree, IClassFactory, IClassFactory_Impl},
    },
    core::{
        BOOL, Error, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, Type, implement, s, w,
    },
};

type Register = unsafe extern "system" fn(
    *mut c_void,
    *const GUID,
    PCWSTR,
    u32,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
) -> HRESULT;
type Unregister = unsafe extern "system" fn(*mut c_void) -> HRESULT;
type Enumerate = unsafe extern "system" fn(
    GUID,
    MFT_ENUM_FLAG,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
const MAX_PACKET: u32 = 32 * 1024 * 1024;
type Symbol = unsafe extern "system" fn() -> isize;
type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateSized = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;

struct Api {
    ty: Create,
    sample: Create,
    buffer: CreateSized,
    _library: MediaLibrary,
}

pub(super) struct Registration {
    factory: IClassFactory,
    unregister: Unregister,
}

impl Registration {
    pub(super) fn when_missing() -> std::result::Result<Option<Self>, String> {
        let library = MediaLibrary::load(w!("mfplat.dll"))?;
        unsafe {
            let enumerate: Enumerate = transmute(library.symbol(s!("MFTEnumEx"))?);
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_VP90,
            };
            let mut activations = null_mut();
            let mut count = 0;
            enumerate(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT
                    | MFT_ENUM_FLAG_ASYNCMFT
                    | MFT_ENUM_FLAG_HARDWARE
                    | MFT_ENUM_FLAG_SORTANDFILTER,
                &input,
                std::ptr::null(),
                &mut activations,
                &mut count,
            )
            .ok()
            .map_err(|e| format!("Cannot discover Windows VP9 decoders: {e}"))?;
            if !activations.is_null() {
                for index in 0..count as usize {
                    drop(activations.add(index).read());
                }
                CoTaskMemFree(Some(activations.cast()));
            }
            if count != 0 {
                return Ok(None);
            }
            let register: Register = transmute(library.symbol(s!("MFTRegisterLocal"))?);
            let unregister: Unregister = transmute(library.symbol(s!("MFTUnregisterLocal"))?);
            let api = Arc::new(Api {
                ty: transmute::<Symbol, Create>(library.symbol(s!("MFCreateMediaType"))?),
                sample: transmute::<Symbol, Create>(library.symbol(s!("MFCreateSample"))?),
                buffer: transmute::<Symbol, CreateSized>(
                    library.symbol(s!("MFCreateMemoryBuffer"))?,
                ),
                _library: library,
            });
            let factory: IClassFactory = Factory { api }.into();
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            register(
                factory.as_raw(),
                &MFT_CATEGORY_VIDEO_DECODER,
                w!("Foto VP9 decoder"),
                MFT_ENUM_FLAG_SYNCMFT.0 as u32,
                1,
                &input,
                1,
                &output,
            )
            .ok()
            .map_err(|e| format!("Cannot register the portable VP9 decoder: {e}"))?;
            Ok(Some(Self {
                factory,
                unregister,
            }))
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.unregister)(self.factory.as_raw());
        }
    }
}

#[implement(IClassFactory)]
struct Factory {
    api: Arc<Api>,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        unsafe {
            *object = null_mut();
        }
        if outer.as_ref().is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let transform: IMFTransform = Transform {
            api: self.api.clone(),
            state: Mutex::new(State::default()),
        }
        .into();
        unsafe { transform.query(iid, object).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

const COLOR: [GUID; 6] = [
    MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_YUV_MATRIX,
    MF_MT_VIDEO_PRIMARIES,
    MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_CHROMA_SITING,
    MF_MT_VIDEO_LIGHTING,
];

#[derive(Clone, Copy)]
struct VideoType {
    size: u64,
    rate: Option<u64>,
    aspect: Option<u64>,
    color: [Option<u32>; COLOR.len()],
}

impl VideoType {
    fn width(self) -> u32 {
        (self.size >> 32) as u32
    }
    fn height(self) -> u32 {
        self.size as u32
    }
    fn stride(self) -> u32 {
        self.width().next_multiple_of(2)
    }
    fn bytes(self) -> u32 {
        self.stride() * (self.height() + self.height().div_ceil(2))
    }
}

#[derive(Default)]
struct State {
    input: Option<VideoType>,
    output: Option<VideoType>,
    decoder: Option<Decoder>,
    pending: Option<(Option<i64>, Option<i64>)>,
}

#[implement(IMFTransform)]
struct Transform {
    api: Arc<Api>,
    state: Mutex<State>,
}

fn stream(id: u32) -> Result<()> {
    if id == 0 {
        Ok(())
    } else {
        Err(MF_E_INVALIDSTREAMNUMBER.into())
    }
}

fn decode_error(error: sk_vpx_sys::Error) -> Error {
    Error::new(E_FAIL, format!("VP9 decode failed: {error}"))
}

impl Transform_Impl {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn media_type(&self, subtype: &GUID, video: Option<VideoType>) -> Result<IMFMediaType> {
        unsafe {
            let mut raw = null_mut();
            (self.api.ty)(&mut raw).ok()?;
            let ty: IMFMediaType = Type::from_abi(raw)?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            if let Some(video) = video {
                ty.SetUINT64(&MF_MT_FRAME_SIZE, video.size)?;
                ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                if let Some(rate) = video.rate {
                    ty.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                }
                if let Some(aspect) = video.aspect {
                    ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect)?;
                }
                for (key, value) in COLOR.iter().zip(video.color) {
                    if let Some(value) = value {
                        ty.SetUINT32(key, value)?;
                    }
                }
                if *subtype == MFVideoFormat_NV12 {
                    ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, video.stride())?;
                    ty.SetUINT32(&MF_MT_SAMPLE_SIZE, video.bytes())?;
                    ty.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
                    ty.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
                }
            }
            Ok(ty)
        }
    }
}

impl IMFTransform_Impl for Transform_Impl {
    fn GetStreamLimits(
        &self,
        imin: *mut u32,
        imax: *mut u32,
        omin: *mut u32,
        omax: *mut u32,
    ) -> Result<()> {
        unsafe {
            *imin = 1;
            *imax = 1;
            *omin = 1;
            *omax = 1;
        }
        Ok(())
    }
    fn GetStreamCount(&self, input: *mut u32, output: *mut u32) -> Result<()> {
        unsafe {
            *input = 1;
            *output = 1;
        }
        Ok(())
    }
    fn GetStreamIDs(&self, _: u32, _: *mut u32, _: u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputStreamInfo(&self, id: u32, info: *mut MFT_INPUT_STREAM_INFO) -> Result<()> {
        stream(id)?;
        unsafe {
            *info = MFT_INPUT_STREAM_INFO {
                dwFlags: (MFT_INPUT_STREAM_WHOLE_SAMPLES.0
                    | MFT_INPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0) as u32,
                ..Default::default()
            };
        }
        Ok(())
    }
    fn GetOutputStreamInfo(&self, id: u32) -> Result<MFT_OUTPUT_STREAM_INFO> {
        stream(id)?;
        Ok(MFT_OUTPUT_STREAM_INFO {
            dwFlags: (MFT_OUTPUT_STREAM_WHOLE_SAMPLES.0
                | MFT_OUTPUT_STREAM_SINGLE_SAMPLE_PER_BUFFER.0
                | MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_FIXED_SAMPLE_SIZE.0) as u32,
            cbSize: self.state().output.map_or(0, VideoType::bytes),
            cbAlignment: 0,
        })
    }
    fn GetAttributes(&self) -> Result<IMFAttributes> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        stream(id)?;
        Err(E_NOTIMPL.into())
    }
    fn GetOutputStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        stream(id)?;
        Err(E_NOTIMPL.into())
    }
    fn DeleteInputStream(&self, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn AddInputStreams(&self, _: u32, _: *const u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputAvailableType(&self, id: u32, index: u32) -> Result<IMFMediaType> {
        stream(id)?;
        if index != 0 {
            return Err(MF_E_NO_MORE_TYPES.into());
        }
        self.media_type(&MFVideoFormat_VP90, self.state().input)
    }
    fn GetOutputAvailableType(&self, id: u32, index: u32) -> Result<IMFMediaType> {
        stream(id)?;
        let video = self.state().input.ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?;
        if index != 0 {
            return Err(MF_E_NO_MORE_TYPES.into());
        }
        self.media_type(&MFVideoFormat_NV12, Some(video))
    }
    fn SetInputType(&self, id: u32, ty: Ref<IMFMediaType>, flags: u32) -> Result<()> {
        stream(id)?;
        let mut state = self.state();
        if state.pending.is_some() {
            return Err(MF_E_TRANSFORM_CANNOT_CHANGE_MEDIATYPE_WHILE_PROCESSING.into());
        }
        let video = if let Some(ty) = ty.as_ref() {
            unsafe {
                if ty.GetGUID(&MF_MT_MAJOR_TYPE)? != MFMediaType_Video
                    || ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_VP90
                {
                    return Err(MF_E_INVALIDMEDIATYPE.into());
                }
                let video = VideoType {
                    size: ty.GetUINT64(&MF_MT_FRAME_SIZE)?,
                    rate: ty.GetUINT64(&MF_MT_FRAME_RATE).ok(),
                    aspect: ty.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).ok(),
                    color: COLOR.map(|key| ty.GetUINT32(&key).ok()),
                };
                if !matches!(video.width(), 1..=7680) || !matches!(video.height(), 1..=7680) {
                    return Err(MF_E_INVALIDMEDIATYPE.into());
                }
                Some(video)
            }
        } else {
            None
        };
        if flags == 0 {
            state.input = video;
            state.output = None;
            state.decoder = None;
        }
        Ok(())
    }
    fn SetOutputType(&self, id: u32, ty: Ref<IMFMediaType>, flags: u32) -> Result<()> {
        stream(id)?;
        let mut state = self.state();
        if state.pending.is_some() {
            return Err(MF_E_TRANSFORM_CANNOT_CHANGE_MEDIATYPE_WHILE_PROCESSING.into());
        }
        let video = if let Some(ty) = ty.as_ref() {
            let video = state.input.ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?;
            unsafe {
                if ty.GetGUID(&MF_MT_MAJOR_TYPE)? != MFMediaType_Video
                    || ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12
                    || ty.GetUINT64(&MF_MT_FRAME_SIZE)? != video.size
                {
                    return Err(MF_E_INVALIDMEDIATYPE.into());
                }
            }
            Some(video)
        } else {
            None
        };
        if flags == 0 {
            state.output = video;
        }
        Ok(())
    }
    fn GetInputCurrentType(&self, id: u32) -> Result<IMFMediaType> {
        stream(id)?;
        self.media_type(
            &MFVideoFormat_VP90,
            Some(self.state().input.ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?),
        )
    }
    fn GetOutputCurrentType(&self, id: u32) -> Result<IMFMediaType> {
        stream(id)?;
        self.media_type(
            &MFVideoFormat_NV12,
            Some(self.state().output.ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?),
        )
    }
    fn GetInputStatus(&self, id: u32) -> Result<u32> {
        stream(id)?;
        let state = self.state();
        Ok(if state.output.is_some() && state.pending.is_none() {
            MFT_INPUT_STATUS_ACCEPT_DATA.0 as u32
        } else {
            0
        })
    }
    fn GetOutputStatus(&self) -> Result<u32> {
        Ok(if self.state().pending.is_some() {
            MFT_OUTPUT_STATUS_SAMPLE_READY.0 as u32
        } else {
            0
        })
    }
    fn SetOutputBounds(&self, _: i64, _: i64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn ProcessEvent(&self, id: u32, _: Ref<IMFMediaEvent>) -> Result<()> {
        stream(id)?;
        Err(E_NOTIMPL.into())
    }
    fn ProcessMessage(&self, message: MFT_MESSAGE_TYPE, manager: usize) -> Result<()> {
        if message == MFT_MESSAGE_SET_D3D_MANAGER && manager != 0 {
            return Err(MF_E_UNSUPPORTED_D3D_TYPE.into());
        }
        if message == MFT_MESSAGE_COMMAND_FLUSH || message == MFT_MESSAGE_NOTIFY_END_STREAMING {
            let mut state = self.state();
            state.pending = None;
            state.decoder = None;
        }
        Ok(())
    }
    fn ProcessInput(&self, id: u32, sample: Ref<IMFSample>, flags: u32) -> Result<()> {
        stream(id)?;
        if flags != 0 {
            return Err(E_INVALIDARG.into());
        }
        let sample = sample.ok()?;
        let mut state = self.state();
        if state.output.is_none() {
            return Err(MF_E_TRANSFORM_TYPE_NOT_SET.into());
        }
        if state.pending.is_some() {
            return Err(MF_E_NOTACCEPTING.into());
        }
        let total = unsafe { sample.GetTotalLength()? };
        if total == 0 || total > MAX_PACKET {
            return Err(E_INVALIDARG.into());
        }
        if state.decoder.is_none() {
            let mut decoder = Decoder::new().map_err(decode_error)?;
            decoder.set_memory_limit(384 * 1024 * 1024);
            state.decoder = Some(decoder);
        }
        let decoder = state.decoder.as_mut().unwrap();
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut length) = (null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let result = if data.is_null() || length != total {
                Err(E_INVALIDARG.into())
            } else {
                decoder
                    .decode(std::slice::from_raw_parts(data, length as usize))
                    .map_err(decode_error)
            };
            buffer.Unlock()?;
            if result? {
                state.pending =
                    Some((sample.GetSampleTime().ok(), sample.GetSampleDuration().ok()));
            }
        }
        Ok(())
    }
    fn ProcessOutput(
        &self,
        flags: u32,
        count: u32,
        samples: *mut MFT_OUTPUT_DATA_BUFFER,
        status: *mut u32,
    ) -> Result<()> {
        if flags != 0 || count != 1 || samples.is_null() || status.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let mut state = self.state();
        let output = state.output.ok_or(MF_E_TRANSFORM_TYPE_NOT_SET)?;
        let (time, duration) = state.pending.ok_or(MF_E_TRANSFORM_NEED_MORE_INPUT)?;
        let frame = state
            .decoder
            .as_ref()
            .and_then(Decoder::frame)
            .ok_or(E_UNEXPECTED)?;
        if frame.format != Format::I420
            || frame.width != output.width()
            || frame.height != output.height()
        {
            return Err(MF_E_INVALIDMEDIATYPE.into());
        }
        unsafe {
            let out = &mut *samples;
            stream(out.dwStreamID)?;
            if out.pSample.is_some() {
                return Err(E_INVALIDARG.into());
            }
            let mut raw = null_mut();
            (self.api.sample)(&mut raw).ok()?;
            let sample: IMFSample = Type::from_abi(raw)?;
            raw = null_mut();
            (self.api.buffer)(output.bytes(), &mut raw).ok()?;
            let buffer: IMFMediaBuffer = Type::from_abi(raw)?;
            let mut data = null_mut();
            buffer.Lock(&mut data, None, None)?;
            let data = std::slice::from_raw_parts_mut(data, output.bytes() as usize);
            let stride = output.stride() as usize;
            let [y, u, v] = frame.planes;
            let (y_data, uv_data) = data.split_at_mut(stride * y.height);
            for (row_index, row) in y_data.chunks_exact_mut(stride).enumerate() {
                let source = y.row(row_index);
                row[..y.width].copy_from_slice(source);
                row[y.width..].fill(source[y.width - 1]);
            }
            for (row_index, row) in uv_data.chunks_exact_mut(stride).enumerate() {
                for ((uv, u), v) in row
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(u.row(row_index))
                    .zip(v.row(row_index))
                {
                    uv.copy_from_slice(&[*u, *v]);
                }
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(output.bytes())?;
            sample.AddBuffer(&buffer)?;
            if let Some(time) = time {
                sample.SetSampleTime(time)?;
            }
            if let Some(duration) = duration {
                sample.SetSampleDuration(duration)?;
            }
            out.pSample = ManuallyDrop::new(Some(sample));
            out.dwStatus = 0;
            *status = 0;
        }
        state.pending = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_multi_buffer_packet_is_rejected_before_coalescing() -> Result<()> {
        let _platform =
            super::super::MediaFoundation::start().map_err(|error| Error::new(E_FAIL, error))?;
        let library =
            MediaLibrary::load(w!("mfplat.dll")).map_err(|error| Error::new(E_FAIL, error))?;
        unsafe {
            let transform: IMFTransform = Transform {
                api: Arc::new(Api {
                    ty: transmute::<Symbol, Create>(
                        library.symbol(s!("MFCreateMediaType")).unwrap(),
                    ),
                    sample: transmute::<Symbol, Create>(
                        library.symbol(s!("MFCreateSample")).unwrap(),
                    ),
                    buffer: transmute::<Symbol, CreateSized>(
                        library.symbol(s!("MFCreateMemoryBuffer")).unwrap(),
                    ),
                    _library: library,
                }),
                state: Mutex::new(State::default()),
            }
            .into();
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_VP90)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, (2 << 32) | 2)?;
            transform.SetInputType(0, &input, 0)?;
            transform.SetOutputType(0, &transform.GetOutputAvailableType(0, 0)?, 0)?;

            let sample = MFCreateSample()?;
            for length in [MAX_PACKET, 1] {
                let buffer = MFCreateMemoryBuffer(length)?;
                buffer.SetCurrentLength(length)?;
                sample.AddBuffer(&buffer)?;
            }
            assert_eq!(
                transform.ProcessInput(0, &sample, 0).unwrap_err().code(),
                E_INVALIDARG
            );
            assert_eq!(sample.GetBufferCount()?, 2);
        }
        Ok(())
    }
}
