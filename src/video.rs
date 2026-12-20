// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{hdr::Surface, view::View};

mod vp9;
use std::{
    cell::Cell,
    ffi::c_void,
    fs,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        Media::MediaFoundation::*,
        Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN, GetDriveTypeW,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Threading::SetEvent,
        },
        UI::WindowsAndMessaging::{PostMessageW, WM_APP},
    },
    core::{BSTR, HRESULT, Interface, PCSTR, PCWSTR, implement, s, w},
};

fn local_file(path: &Path) -> Result<PathBuf, String> {
    fn check_drive(path: &Path) -> Result<(), String> {
        let drive = match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                _ => {
                    return Err(
                        "Video must be on a local drive, not a network or device path.".into(),
                    );
                }
            },
            _ => return Err("Video must be on a local drive.".into()),
        };
        let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
        if !matches!(
            unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) },
            2 | 3 | 5 | 6
        ) {
            return Err("Video must be on an available local drive.".into());
        }
        Ok(())
    }
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    if raw.contains(&0)
        || raw
            .windows(3)
            .any(|part| part == [b':' as u16, b'/' as u16, b'/' as u16])
    {
        return Err("Video must be a local file, not a URL.".into());
    }
    let absolute = std::path::absolute(path)
        .map_err(|error| format!("Cannot resolve video file path: {error}"))?;
    check_drive(&absolute)?;
    let metadata =
        fs::metadata(&absolute).map_err(|error| format!("Cannot access video file: {error}"))?;
    if !metadata.is_file() {
        return Err("Video path is not a regular file.".into());
    }
    let offline = FILE_ATTRIBUTE_OFFLINE.0
        | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;
    if metadata.file_attributes() & offline != 0 {
        return Err("This video is not available offline. Make it available locally first.".into());
    }
    let resolved = fs::canonicalize(&absolute)
        .map_err(|error| format!("Cannot resolve video file path: {error}"))?;
    check_drive(&resolved)?;
    Ok(resolved)
}

fn wide_path(path: &Path) -> Vec<u16> {
    let mut wide = Vec::new();
    // The extended DOS spelling permits long local paths even without a
    // long-path-aware application manifest. Preserve an existing extended path.
    if matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
    {
        wide.extend("\\\\?\\".encode_utf16());
    }
    wide.extend(path.as_os_str().encode_wide());
    wide.push(0);
    wide
}

// Resolve optional Windows media DLLs only when opening a video. Otherwise
// Windows editions without the Media Feature Pack could not even open images.
struct MediaLibrary(HMODULE);
// SAFETY: Windows loader handles and symbol lookup are process-wide. The
// owning handle keeps the library mapped until its final owner drops it.
unsafe impl Send for MediaLibrary {}
unsafe impl Sync for MediaLibrary {}

impl MediaLibrary {
    fn load(name: PCWSTR) -> Result<Self, String> {
        unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map(Self)
            .map_err(|error| format!("Windows media components are unavailable: {error}"))
    }

    unsafe fn symbol(&self, name: PCSTR) -> Result<unsafe extern "system" fn() -> isize, String> {
        unsafe { GetProcAddress(self.0, name) }
            .ok_or_else(|| "A required Windows media function is unavailable.".to_string())
    }
}
impl Drop for MediaLibrary {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

type StartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type ShutdownFn = unsafe extern "system" fn() -> HRESULT;
type CreateFileFn = unsafe extern "system" fn(
    MF_FILE_ACCESSMODE,
    MF_FILE_OPENMODE,
    MF_FILE_FLAGS,
    PCWSTR,
    *mut *mut c_void,
) -> HRESULT;
type CreateAttributesFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type CreateManagerFn = unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT;

struct MediaFoundation {
    create_file: CreateFileFn,
    create_attributes: CreateAttributesFn,
    create_manager: CreateManagerFn,
    shutdown: ShutdownFn,
    vp9: Option<vp9::Registration>,
    _platform: MediaLibrary,
}

impl MediaFoundation {
    fn start() -> Result<Self, String> {
        let platform = MediaLibrary::load(w!("mfplat.dll"))?;
        unsafe {
            let startup: StartupFn = std::mem::transmute(platform.symbol(s!("MFStartup"))?);
            let shutdown = std::mem::transmute::<unsafe extern "system" fn() -> isize, ShutdownFn>(
                platform.symbol(s!("MFShutdown"))?,
            );
            let create_file = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreateFileFn,
            >(platform.symbol(s!("MFCreateFile"))?);
            let create_attributes = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreateAttributesFn,
            >(platform.symbol(s!("MFCreateAttributes"))?);
            let create_manager = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreateManagerFn,
            >(platform.symbol(s!("MFCreateDXGIDeviceManager"))?);
            startup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .ok()
                .map_err(|e| format!("Cannot initialise Windows media: {e}"))?;
            Ok(Self {
                create_file,
                create_attributes,
                create_manager,
                shutdown,
                vp9: None,
                _platform: platform,
            })
        }
    }

    unsafe fn open_file(&self, path: PCWSTR) -> windows::core::Result<IMFByteStream> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            (self.create_file)(
                MF_ACCESSMODE_READ,
                MF_OPENMODE_FAIL_IF_NOT_EXIST,
                MF_FILEFLAGS_NONE,
                path,
                &mut raw,
            )
            .ok()?;
            windows::core::Type::from_abi(raw)
        }
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            drop(self.vp9.take());
            let _ = (self.shutdown)();
        }
    }
}

pub(crate) const CHANGED: u32 = WM_APP + 2;

struct PlaybackState {
    parent: usize,
    generation: usize,
    active: AtomicBool,
    ready: AtomicBool,
    metadata: AtomicBool,
    paused: AtomicBool,
    seeking: AtomicBool,
    redraw: AtomicBool,
    error: Mutex<Option<String>>,
}

#[implement(IMFMediaEngineNotify)]
struct PlaybackCallback {
    state: Arc<PlaybackState>,
}

impl IMFMediaEngineNotify_Impl for PlaybackCallback_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_NOTIFYSTABLESTATE.0 as u32 {
            unsafe {
                SetEvent(HANDLE(param1 as *mut _))?;
            }
            return Ok(());
        }
        if !self.state.active.load(Ordering::Acquire) {
            return Ok(());
        }
        let event = MF_MEDIA_ENGINE_EVENT(event as i32);
        match event {
            MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY => {
                self.state.ready.store(true, Ordering::Release);
            }
            MF_MEDIA_ENGINE_EVENT_CANPLAY => {}
            MF_MEDIA_ENGINE_EVENT_PLAY => {
                self.state.paused.store(false, Ordering::Release);
            }
            MF_MEDIA_ENGINE_EVENT_PAUSE | MF_MEDIA_ENGINE_EVENT_ENDED => {
                self.state.paused.store(true, Ordering::Release);
            }
            MF_MEDIA_ENGINE_EVENT_ERROR => {
                *self.state.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                    "Windows cannot play this video (media error {param1}, {param2:#x}). Check its codec or try another file."
                ));
            }
            MF_MEDIA_ENGINE_EVENT_SEEKING => {
                self.state.seeking.store(true, Ordering::Release);
            }
            MF_MEDIA_ENGINE_EVENT_SEEKED => {
                self.state.seeking.store(false, Ordering::Release);
            }
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => {
                self.state.metadata.store(true, Ordering::Release);
            }
            _ => return Ok(()),
        }
        self.state.redraw.store(true, Ordering::Release);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.state.parent as *mut _)),
                CHANGED,
                WPARAM(self.state.generation),
                LPARAM(0),
            );
        }
        Ok(())
    }
}

/// One frame-server decoder, one reusable GPU texture, one media-local presenter.
/// Optional Windows media DLLs remain lazy, so photos work on Windows N.
pub(crate) struct Video {
    parent: HWND,
    player: IMFMediaEngine,
    surface: Option<Surface>,
    _manager: IMFDXGIDeviceManager,
    stream: IMFByteStream,
    state: Arc<PlaybackState>,
    // Native SEEKED can precede the decoder's new frame.
    pending_frame: Cell<bool>,
    #[cfg(test)]
    last_frame: Option<i64>,
    _platform: MediaFoundation,
}

impl Video {
    pub(crate) fn open(parent: HWND, path: &Path, generation: usize) -> Result<Self, String> {
        let path = local_file(path)?;
        let mut platform = MediaFoundation::start()?;
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("webm") || ext.eq_ignore_ascii_case("mkv"))
        {
            platform.vp9 = vp9::Registration::when_missing()?;
        }
        let surface =
            Surface::new(parent).map_err(|e| format!("Cannot create video output: {e}"))?;
        let state = Arc::new(PlaybackState {
            parent: parent.0 as usize,
            generation,
            active: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            metadata: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            error: Mutex::new(None),
            seeking: AtomicBool::new(false),
            redraw: AtomicBool::new(false),
        });
        let make = || -> windows::core::Result<_> {
            unsafe {
                let mut raw = std::ptr::null_mut();
                (platform.create_attributes)(&mut raw, 3).ok()?;
                let attributes: IMFAttributes = windows::core::Type::from_abi(raw)?;
                let mut raw = std::ptr::null_mut();
                let mut token = 0;
                (platform.create_manager)(&mut token, &mut raw).ok()?;
                let manager: IMFDXGIDeviceManager = windows::core::Type::from_abi(raw)?;
                manager.ResetDevice(&surface.device, token)?;
                let callback: IMFMediaEngineNotify = PlaybackCallback {
                    state: state.clone(),
                }
                .into();
                attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &callback)?;
                attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
                attributes.SetUINT32(
                    &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
                )?;
                let factory: IMFMediaEngineClassFactory =
                    CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
                let player = factory.CreateInstance(0, &attributes)?;
                let stream = platform.open_file(PCWSTR(wide_path(&path).as_ptr()))?;
                let mime = crate::formats::video_mime(&path).expect("video route");
                stream
                    .cast::<IMFAttributes>()?
                    .SetString(&MF_BYTESTREAM_CONTENT_TYPE, mime)?;
                Ok((manager, player, stream))
            }
        };
        let (manager, player, stream) =
            make().map_err(|e| format!("Cannot initialise video decoder: {e}"))?;
        let video = Self {
            parent,
            player,
            surface: Some(surface),
            _manager: manager,
            stream,
            state,
            pending_frame: Cell::new(false),
            #[cfg(test)]
            last_frame: None,
            _platform: platform,
        };
        unsafe {
            video
                .player
                .SetAutoPlay(true)
                .map_err(|e| format!("Cannot configure playback: {e}"))?;
            let extended: IMFMediaEngineEx = video
                .player
                .cast()
                .map_err(|e| format!("Cannot open local video stream: {e}"))?;
            // File-name hint only; the engine reads the validated local byte stream, not a URL.
            let hint = BSTR::from(
                path.file_name()
                    .ok_or("Video has no file name")?
                    .to_string_lossy()
                    .as_ref(),
            );
            extended
                .SetSourceFromByteStream(&video.stream, &hint)
                .map_err(|e| format!("Cannot open video: {e}"))?;
        }
        Ok(video)
    }

    /// Stop decoding while retaining only the last presented frame for hand-off.
    pub(crate) fn into_surface(mut self) -> Option<Surface> {
        self.surface.take().filter(Surface::has_presented)
    }

    fn surface(&self) -> &Surface {
        self.surface
            .as_ref()
            .expect("A live player owns its surface")
    }

    pub(crate) fn resize(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<(), String> {
        self.surface
            .as_mut()
            .unwrap()
            .resize(x, y, width, height)
            .map_err(|e| format!("Cannot resize video: {e}"))?;
        self.tick(true).map(|_| ())
    }

    pub(crate) fn set_hdr(&mut self, enabled: bool) -> Result<(), String> {
        self.surface
            .as_mut()
            .unwrap()
            .set_hdr(enabled, self.parent)?;
        self.tick(true).map(|_| ())
    }

    pub(crate) fn tick(&mut self, force: bool) -> Result<bool, String> {
        if !self.state.ready.load(Ordering::Acquire) {
            if self.state.metadata.load(Ordering::Acquire)
                && !unsafe { self.player.HasVideo() }.as_bool()
            {
                return Err("The file has no playable video stream.".into());
            }
            return Ok(false);
        }
        let redraw = self.state.redraw.swap(false, Ordering::AcqRel);
        let force = force || redraw;
        let mut render = || -> windows::core::Result<_> {
            unsafe {
                if !self.player.HasVideo().as_bool() {
                    return Err(windows::core::Error::new(
                        E_FAIL,
                        "The file has no playable video stream",
                    ));
                }
                let mut timestamp = 0;
                // The generated wrapper treats S_FALSE as success. It means no new
                // frame: transferring then can tag an old frame with a new seek time.
                let status = (Interface::vtable(&self.player).OnVideoStreamTick)(
                    self.player.as_raw(),
                    &mut timestamp,
                );
                status.ok()?;
                let fresh = status == S_OK;
                if !fresh && !force {
                    return Ok(false);
                }
                let (mut width, mut height) = self.surface().source_size();
                if fresh || force {
                    self.player
                        .GetNativeVideoSize(Some(&mut width), Some(&mut height))?;
                    let (mut ar_width, mut ar_height) = (0, 0);
                    self.player
                        .GetVideoAspectRatio(Some(&mut ar_width), Some(&mut ar_height))?;
                    if ar_height > 0 {
                        width = ((u64::from(height) * u64::from(ar_width)
                            + u64::from(ar_height) / 2)
                            / u64::from(ar_height))
                        .min(u64::from(u32::MAX)) as u32;
                    }
                    let texture = self.surface.as_mut().unwrap().texture(width, height)?;
                    self.player.TransferVideoFrame(
                        texture,
                        None,
                        &RECT {
                            left: 0,
                            top: 0,
                            right: width as i32,
                            bottom: height as i32,
                        },
                        None,
                    )?;
                    #[cfg(test)]
                    {
                        self.last_frame = Some(timestamp);
                    }
                }
                if width == 0 || height == 0 {
                    return Ok(false);
                }
                let area = self.surface().size();
                let view = View {
                    zoom: Some((area.0 as f32 / width as f32).min(area.1 as f32 / height as f32)),
                    ..View::default()
                };
                self.surface().draw(&view)?;
                self.surface().present()?;
                if fresh {
                    self.pending_frame.set(false);
                }
                Ok(true)
            }
        };
        render().map_err(|e| format!("Cannot display video: {e}"))
    }

    pub(crate) fn toggle_pause(&mut self) -> Result<(), String> {
        let paused = !self.paused();
        unsafe {
            self.player
                .SetAutoPlay(!paused)
                .map_err(|e| format!("Cannot change playback: {e}"))?;
            if paused {
                self.player.Pause()
            } else {
                self.player.Play()
            }
            .map_err(|e| format!("Cannot change playback: {e}"))?;
        }
        self.state.paused.store(paused, Ordering::Release);
        Ok(())
    }

    pub(crate) fn timeline(&self) -> Option<(f64, f64)> {
        if !self.state.ready.load(Ordering::Acquire) {
            return None;
        }
        unsafe {
            let duration = self.player.GetDuration();
            let position = self.player.GetCurrentTime();
            (duration.is_finite() && duration > 0.0 && position.is_finite())
                .then(|| (position.clamp(0.0, duration), duration))
        }
    }

    pub(crate) fn aspect_ratio(&self) -> Option<(u32, u32)> {
        let (mut width, mut height) = (0, 0);
        unsafe {
            self.player
                .GetVideoAspectRatio(Some(&mut width), Some(&mut height))
        }
        .ok()?;
        (width != 0 && height != 0).then_some((width, height))
    }

    pub(crate) fn has_audio(&self) -> bool {
        unsafe { self.player.HasAudio().as_bool() }
    }

    pub(crate) fn seeking(&self) -> bool {
        self.state.seeking.load(Ordering::Acquire) || unsafe { self.player.IsSeeking().as_bool() }
    }

    pub(crate) fn seek(&self, seconds: i64) -> Result<(), String> {
        let (current, duration) = self.timeline().ok_or("This video is not seekable yet.")?;
        self.seek_position(current + seconds as f64, current, duration)
    }

    pub(crate) fn seek_to(&self, seconds: f64) -> Result<(), String> {
        let (current, duration) = self.timeline().ok_or("This video is not seekable yet.")?;
        self.seek_position(seconds, current, duration)
    }

    fn seek_position(&self, requested: f64, current: f64, duration: f64) -> Result<(), String> {
        if !requested.is_finite() {
            return Err("Seek position must be finite.".into());
        }
        let target = requested.clamp(0.0, (duration - 0.001).max(0.0));
        if (target - current).abs() < 0.001 {
            return Ok(());
        }
        unsafe {
            // Ended looks paused, but Media Engine retains autoplay. Stop its
            // clock before a seek can implicitly resume playback.
            if self.paused() && self.player.IsEnded().as_bool() {
                self.player
                    .SetAutoPlay(false)
                    .and_then(|_| self.player.Pause())
                    .map_err(|e| format!("Cannot pause ended video before seeking: {e}"))?;
            }
            self.state.seeking.store(true, Ordering::Release);
            self.pending_frame.set(true);
            let result = self.player.cast::<IMFMediaEngineEx>().and_then(|engine| {
                engine.SetCurrentTimeEx(target, MF_MEDIA_ENGINE_SEEK_MODE_NORMAL)
            });
            if result.is_err() {
                self.state.seeking.store(false, Ordering::Release);
                self.pending_frame.set(false);
            }
            result.map_err(|e| format!("Cannot seek video: {e}"))
        }
    }

    pub(crate) fn paused(&self) -> bool {
        self.state.paused.load(Ordering::Acquire)
    }
    pub(crate) fn frame_presented(&self) -> bool {
        self.surface().has_presented() && !self.pending_frame.get() && !self.seeking()
    }

    pub(crate) fn needs_tick(&self) -> bool {
        self.pending_frame.get()
            || !self.paused()
            || self.state.seeking.load(Ordering::Acquire)
            || unsafe { self.player.IsSeeking().as_bool() }
    }
    pub(crate) fn muted(&self) -> bool {
        unsafe { self.player.GetMuted().as_bool() }
    }
    pub(crate) fn error(&self) -> Option<String> {
        self.state
            .error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub(crate) fn toggle_mute(&self) -> Result<(), String> {
        unsafe {
            self.player
                .SetMuted(!self.muted())
                .map_err(|e| format!("Cannot change video sound: {e}"))
        }
    }
    pub(crate) fn volume(&self) -> f64 {
        unsafe { self.player.GetVolume() }
    }
    pub(crate) fn set_volume(&self, volume: f64) -> Result<(), String> {
        if !volume.is_finite() {
            return Err("Volume must be finite.".into());
        }
        unsafe {
            self.player
                .SetVolume(volume.clamp(0.0, 1.0))
                .map_err(|e| format!("Cannot change video volume: {e}"))?;
            if volume > 0.0 && self.muted() {
                self.player
                    .SetMuted(false)
                    .map_err(|e| format!("Cannot unmute video: {e}"))?;
            }
        }
        Ok(())
    }
    pub(crate) fn change_volume(&self, delta: f32) -> Result<(), String> {
        self.set_volume(self.volume() + f64::from(delta))
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.state.active.store(false, Ordering::Release);
        unsafe {
            let _ = self.player.Shutdown();
            let _ = self.stream.Close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::WindowsAndMessaging::*,
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn local(name: &str, bytes: &[u8]) -> Self {
            let fixture =
                Self(std::env::temp_dir().join(format!("foto-{}-{name}", std::process::id())));
            fs::write(&fixture.0, bytes).unwrap();
            fixture
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn accepts_local_files_and_rejects_nonlocal_or_missing_paths() {
        let fixture = Fixture::local("colors.png", include_bytes!("../tests/fixtures/colors.png"));
        assert!(local_file(&fixture.0).is_ok());
        assert!(local_file(fixture.0.parent().unwrap()).is_err());
        assert!(local_file(&fixture.0.with_extension("missing")).is_err());
        assert!(local_file(Path::new(r"\\server\share\clip.mp4")).is_err());
        assert!(local_file(Path::new("https://example.invalid/clip.mp4")).is_err());
    }

    #[test]
    fn native_player_pauses_seeks_clamps_and_controls_sound() {
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                    CoUninitialize();
                }
            }
        }
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let window = Window(
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("Foto video test"),
                    WS_POPUP,
                    0,
                    0,
                    320,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap(),
            );
            let playback = Fixture::local(
                "playback.mkv",
                include_bytes!("../tests/fixtures/playback.mkv"),
            );
            let mut video = Video::open(window.0, &playback.0, 0).unwrap();
            let wait_for = |video: &mut Video, check: &dyn Fn(&Video) -> bool, label: &str| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !check(video) {
                    assert!(video.error().is_none(), "{:?}", video.error());
                    assert!(
                        Instant::now() < deadline,
                        "Native playback did not reach {label}: time={}, seeking={}, paused={}, last_frame={:?}, pixel={:?}",
                        video.player.GetCurrentTime(),
                        video.player.IsSeeking().as_bool(),
                        video.player.IsPaused().as_bool(),
                        video.last_frame,
                        video.surface().source_pixel(0)
                    );
                    if video.needs_tick() {
                        video.tick(false).unwrap();
                    }
                    let mut message = MSG::default();
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                        if message.hwnd == window.0
                            && matches!(message.message, CHANGED | crate::hdr::REPAINT)
                        {
                            video.tick(true).unwrap();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            wait_for(
                &mut video,
                &|video| video.state.ready.load(Ordering::Acquire),
                "CANPLAY",
            );
            video.toggle_pause().unwrap();
            wait_for(
                &mut video,
                &|video| video.player.IsPaused().as_bool(),
                "paused",
            );
            video.seek(i64::MIN).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.state.seeking.load(Ordering::Acquire)
                        && !video.player.IsSeeking().as_bool()
                        && video.player.GetCurrentTime() < 0.1
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[2] > 240 && p[0] < 10 && p[1] < 10)
                },
                "red first frame",
            );
            video.seek(10).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.state.seeking.load(Ordering::Acquire)
                        && !video.player.IsSeeking().as_bool()
                        && (video.player.GetCurrentTime() - 10.0).abs() < 0.5
                },
                "10-second seek",
            );
            // Sample inside the green segment, not exactly on an encoded cut:
            // Windows can show the preceding frame while paused at that cut.
            video.seek(2).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.state.seeking.load(Ordering::Acquire)
                        && !video.player.IsSeeking().as_bool()
                        && (video.player.GetCurrentTime() - 12.0).abs() < 0.5
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[1].abs_diff(128) < 10 && p[0] < 10 && p[2] < 10)
                },
                "green interior frame",
            );
            video.seek_to(25.0).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.seeking()
                        && video.timeline().is_some_and(|(time, duration)| {
                            (time - 25.0).abs() < 0.5 && (duration - 30.0).abs() < 0.01
                        })
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[0] > 240 && p[1] < 10 && p[2] < 10)
                },
                "absolute seek to blue while paused",
            );
            video.seek_to(12.0).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.seeking()
                        && video
                            .timeline()
                            .is_some_and(|(time, _)| (time - 12.0).abs() < 0.5)
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[1].abs_diff(128) < 10 && p[0] < 10 && p[2] < 10)
                },
                "absolute seek back to green while paused",
            );
            // Decode a limited-range BT.709 file through the actual Media Engine.
            // Wrong full/limited-range handling lifts black or crushes these bars.
            let black = video.surface().source_pixel(40).unwrap();
            let near_black = video.surface().source_pixel(56).unwrap();
            let near_white = video.surface().source_pixel(280).unwrap();
            let white = video.surface().source_pixel(312).unwrap();
            for channel in 0..3 {
                assert!(black[channel] <= 1, "Raised decoded video black: {black:?}");
                assert!(
                    (6..=10).contains(&near_black[channel]),
                    "Crushed decoded shadow: {near_black:?}"
                );
                assert!(
                    (238..=242).contains(&near_white[channel]),
                    "Crushed decoded highlight: {near_white:?}"
                );
                assert!(
                    white[channel] >= 253,
                    "Incorrect decoded video white: {white:?}"
                );
            }
            assert_eq!([black[3], near_black[3], near_white[3], white[3]], [255; 4]);
            let position = video.player.GetCurrentTime();
            let source = video.surface().source_pixel(0).unwrap();
            let hdr_available = crate::hdr::display(HWND(video.state.parent as *mut _))
                .unwrap()
                .hdr;
            let enabled = video.set_hdr(true);
            if hdr_available {
                enabled.unwrap();
            } else {
                assert!(enabled.is_err());
            }
            assert!(video.player.IsPaused().as_bool());
            assert!((video.player.GetCurrentTime() - position).abs() < 0.01);
            assert_eq!(video.surface().source_pixel(0).unwrap(), source);
            video.set_hdr(false).unwrap();
            assert!(video.player.IsPaused().as_bool());
            assert!((video.player.GetCurrentTime() - position).abs() < 0.01);
            assert_eq!(video.surface().source_pixel(0).unwrap(), source);
            video.seek(i64::MAX).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.state.seeking.load(Ordering::Acquire)
                        && !video.player.IsSeeking().as_bool()
                        && video.player.GetCurrentTime() > 29.0
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[0] > 240 && p[1] < 10 && p[2] < 10)
                },
                "blue last frame",
            );
            video.seek(i64::MIN).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.state.seeking.load(Ordering::Acquire)
                        && !video.player.IsSeeking().as_bool()
                        && video.player.GetCurrentTime() < 0.2
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[2] > 240 && p[0] < 10 && p[1] < 10)
                },
                "red frame after end-to-start seek",
            );
            video.change_volume(-2.0).unwrap();
            assert_eq!(video.player.GetVolume(), 0.0);
            video.change_volume(2.0).unwrap();
            assert_eq!(video.player.GetVolume(), 1.0);
            video.toggle_mute().unwrap();
            assert!(video.muted());
            video.set_volume(0.35).unwrap();
            assert!((video.player.GetVolume() - 0.35).abs() < 0.0001);
            assert!(!video.muted(), "Dragging volume above zero must unmute");
            video.toggle_mute().unwrap();
            assert!(video.muted());
            video.toggle_mute().unwrap();
            assert!(!video.muted());
            assert!(video.paused());
            assert!(video.error().is_none());
            assert!(
                video.tick(true).unwrap(),
                "Paused seek must transfer a real video frame"
            );
            video.seek_to(29.5).unwrap();
            wait_for(
                &mut video,
                &|video| !video.seeking() && video.player.GetCurrentTime() >= 29.4,
                "near end while paused",
            );
            video.toggle_pause().unwrap();
            wait_for(
                &mut video,
                &|video| video.player.IsEnded().as_bool() && video.paused(),
                "actual playback end",
            );
            video.seek_to(12.0).unwrap();
            wait_for(
                &mut video,
                &|video| {
                    !video.seeking()
                        && video.paused()
                        && (video.player.GetCurrentTime() - 12.0).abs() < 0.5
                        && video
                            .surface()
                            .source_pixel(0)
                            .is_ok_and(|p| p[1].abs_diff(128) < 10 && p[0] < 10 && p[2] < 10)
                },
                "paused green frame after seeking away from playback end",
            );
            wait_for(
                &mut video,
                &|video| !video.needs_tick(),
                "quiescent paused seek without an idle render timer",
            );
            let stopped_at = video.player.GetCurrentTime();
            std::thread::sleep(Duration::from_millis(150));
            assert!(
                (video.player.GetCurrentTime() - stopped_at).abs() < 0.03,
                "Seeking away from playback end must not silently resume playback"
            );
            let last = video.surface().source_pixel(0).unwrap();
            let mut surface = video
                .into_surface()
                .expect("A presented frame must survive decoder retirement");
            assert_eq!(
                surface.source_pixel(0).unwrap(),
                last,
                "Stopping the decoder must retain the last displayed frame"
            );
            let photo = Arc::new(crate::decode::Image {
                pixels: vec![0, 255, 0, 255],
                width: 1,
                height: 1,
                original: (1, 1),
                animation: None,
            });
            surface.photo(&photo, &View::default()).unwrap();
            assert_eq!(
                surface.source_pixel(0).unwrap(),
                [0, 255, 0, 255],
                "The retired video presenter must accept the replacement photo"
            );
        }
    }
}
