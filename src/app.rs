// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    automation::{self, Action, Target},
    decode::Image,
    formats,
    graphics::{PHOTO_CHROME, Renderer, STATUS, TOOLBAR},
    hdr,
    loader::{self, Event, Loader},
    photo_ui::{self, NEXT, PREVIOUS},
    player_ui::{self, HDR, MUTE, PLAY_PAUSE, PlayerUi, SEEK_BACK, SEEK_FORWARD},
    video::{self, Video},
    view::View,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    fs::File,
    io::Write,
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::*,
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Controls::{DRAWITEMSTRUCT, Dialogs::*, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, w},
};

const OPEN: u16 = 100;
const FIT: u16 = 103;
const ACTUAL: u16 = 104;
const ROTATE: u16 = 105;
const FULLSCREEN: u16 = 106;
const HELP: u16 = 107;
const ZOOM_IN: u16 = 108;
const ZOOM_OUT: u16 = 109;
const FIRST: u16 = 110;
const LAST: u16 = 111;
const ESCAPE: u16 = 112;
const ROTATE_LEFT: u16 = 132;
const VIDEO_VOLUME_UP: u16 = 134;
const VIDEO_VOLUME_DOWN: u16 = 135;

const BUTTONS: &[(u16, &str, i32, PCWSTR, u16)] = &[
    (OPEN, "Open", 72, w!("Open (Ctrl+O)"), 0),
    (FIT, "Fit", 52, w!("Fit to window (0)"), 0xe9a6),
    (ACTUAL, "100%", 64, w!("Actual size (1)"), 0),
    (
        ROTATE_LEFT,
        "Rotate left",
        86,
        w!("Rotate left (Shift+R)"),
        0xe7a7,
    ),
    (ROTATE, "Rotate right", 94, w!("Rotate right (R)"), 0xe7ad),
    (HDR, "HDR", 62, w!("HDR enhancement (H)"), 0),
    (
        FULLSCREEN,
        "Full screen",
        100,
        w!("Full screen (F11)"),
        0xe740,
    ),
    (HELP, "Help", 60, w!("Help and keyboard shortcuts"), 0xe897),
];

fn toolbar_geometry(width: f32, dpi: f32, photo: bool) -> (f32, [RECT; 8]) {
    let (margin, padding, step) = if photo {
        (8.0, 4.0, 36.0)
    } else {
        (14.0, 10.0, 40.0)
    };
    let left = margin * dpi;
    let mut x = left;
    let mut y = padding * dpi;
    let mut positions = [RECT::default(); 8];
    for (index, &(id, _, width_dip, _, _)) in BUTTONS.iter().enumerate() {
        let button_width = if photo {
            match id {
                HDR => 48.0,
                OPEN => 44.0,
                ACTUAL => 40.0,
                _ => 32.0,
            }
        } else {
            width_dip as f32
        } * dpi;
        if x > left && x + button_width > width - left {
            x = left;
            y += step * dpi;
        }
        positions[index] = RECT {
            left: x.round() as i32,
            top: y.round() as i32,
            right: (x + button_width).round() as i32,
            bottom: (y + 32.0 * dpi).round() as i32,
        };
        x += button_width
            + match (photo, id) {
                (true, OPEN | ROTATE | HDR) => 6.0,
                (true, _) => 2.0,
                (false, OPEN) => 16.0,
                (false, _) => 4.0,
            } * dpi;
    }
    (
        (y + (32.0 + padding) * dpi).max(if photo { 40.0 } else { TOOLBAR } * dpi),
        positions,
    )
}

const HELP_TEXT: PCWSTR = w!(
    "Drop a file into Foto or press Ctrl+O.\n\nPage Up / Page Down: previous / next file\nPhoto: Left / Right browse, Home / End jump, wheel or + / - zoom, drag to pan, 0 fit, 1 actual pixels, R / Shift+R rotate\nVideo: Space or K play/pause, Left / Right or J / L seek, Home / End first/last frame, Up / Down volume, M mute\nH: HDR enhancement\nF11 or F / double-click: full screen\nEscape: leave full screen, or close\nTab / Shift+Tab: focus controls\n\nFoto never edits your files. GIF plays automatically; TIFF and WebP show their first frame.\n\nOptional performance log:\nfoto.exe [file] --timings path.csv"
);

struct Options {
    photo: Option<PathBuf>,
    timings: Option<PathBuf>,
    help: bool,
    control: Option<automation::Mode>,
}

fn options() -> Result<Options, String> {
    let mut result = Options {
        photo: None,
        timings: None,
        help: false,
        control: None,
    };
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--timings" {
            result.timings = Some(
                args.next()
                    .ok_or("--timings requires an output file")?
                    .into(),
            );
        } else if arg == "--control" || arg == "--mcp" {
            if result.control.is_some() {
                return Err("Choose exactly one automation protocol.".into());
            }
            result.control = Some(if arg == "--mcp" {
                automation::Mode::Mcp
            } else {
                automation::Mode::Control
            });
        } else if arg == "--help" || arg == "-h" {
            result.help = true;
        } else if result.photo.is_none() {
            result.photo = Some(arg.into());
        } else {
            return Err("Use: foto.exe [file] [--timings path.csv] [--control | --mcp]".into());
        }
    }
    Ok(result)
}

struct Timings {
    file: File,
    start: Instant,
    window_recorded: bool,
}

impl Timings {
    fn record(&mut self, event: &str, request: Instant, cached: bool, image: Option<&Image>) {
        let (w, h) = image.map_or((0, 0), Image::size);
        let _ = writeln!(
            self.file,
            "{event},{:.3},{:.3},{cached},{w},{h}",
            self.start.elapsed().as_secs_f64() * 1000.0,
            request.elapsed().as_secs_f64() * 1000.0
        );
        let _ = self.file.flush();
    }
}

struct Font(HFONT);
impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.0)).as_bool() {
                // The state owner outlives this guard, including initialisation failures.
                SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

struct App {
    hwnd: HWND,
    loader: Option<Loader>,
    control: Option<std::sync::mpsc::Receiver<automation::Command>>,
    renderer: Option<Renderer>,
    image: Option<Arc<Image>>,
    video: Option<Video>,
    hdr: Option<hdr::Surface>,
    hdr_enabled: bool,
    hdr_notice: Option<String>,
    player_ui: Option<PlayerUi>,
    video_timer: Option<usize>,
    animation_timer: Option<usize>,
    animation_frame: usize,
    animation_plays: u32,
    animation_finished: bool,
    next_timer: usize,
    video_volume: f64,
    video_muted: bool,
    files: Vec<PathBuf>,
    index: usize,
    generation: u64,
    view: View,
    error: Option<String>,
    loading: bool,
    browsing: bool,
    folder_error: Option<String>,
    fullscreen: Option<RECT>,
    previous_style: isize,
    was_maximized: bool,
    dragging: Option<((i32, i32), (f32, f32))>,
    dpi: f32,
    buttons: Vec<(u16, HWND)>,
    font: Option<Font>,
    photo_icons: Option<Font>,
    photo_tooltips: Option<HWND>,
    timings: Option<Timings>,
    requested_at: Instant,
    pending_present: Option<bool>,
    render_revision: Cell<u64>,
    presented_revision: Option<u64>,
    render_error: Option<String>,
    window_title: String,
}

impl App {
    fn new(timings: Option<Timings>) -> Self {
        Self {
            hwnd: HWND::default(),
            loader: None,
            control: None,
            renderer: None,
            image: None,
            video: None,
            hdr: None,
            hdr_enabled: false,
            hdr_notice: None,
            player_ui: None,
            video_timer: None,
            animation_timer: None,
            animation_frame: 0,
            animation_plays: 0,
            animation_finished: false,
            next_timer: 0,
            video_volume: 1.0,
            video_muted: false,
            files: Vec::new(),
            index: 0,
            generation: 0,
            view: View::default(),
            error: None,
            loading: false,
            browsing: false,
            folder_error: None,
            fullscreen: None,
            previous_style: 0,
            was_maximized: false,
            dragging: None,
            dpi: 1.0,
            buttons: Vec::new(),
            font: None,
            photo_icons: None,
            photo_tooltips: None,
            timings,
            requested_at: Instant::now(),
            pending_present: None,
            render_revision: Cell::new(0),
            presented_revision: None,
            render_error: None,
            window_title: String::new(),
        }
    }

    fn bounds(&self) -> RECT {
        let mut bounds = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut bounds);
        }
        bounds
    }

    fn area(&self) -> (f32, f32, f32) {
        let b = self.bounds();
        let top = if self.fullscreen.is_some() {
            0.0
        } else {
            toolbar_geometry(b.right as f32, self.dpi, self.video.is_none()).0
        };
        let bottom = if self.fullscreen.is_some() {
            b.bottom as f32
        } else {
            b.bottom as f32 - self.status_height() * self.dpi
        };
        (b.right as f32, (bottom - top).max(1.0), top)
    }

    fn status_height(&self) -> f32 {
        if self.video.is_none() {
            PHOTO_CHROME
        } else {
            STATUS
        }
    }

    fn invalidate(&self) {
        self.render_revision
            .set(self.render_revision.get().wrapping_add(1));
        self.invalidate_window();
    }

    fn invalidate_window(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn status(&self) -> String {
        if let Some(error) = self.hdr_notice.as_ref().or(self.folder_error.as_ref()) {
            return error.clone();
        }
        if self.files.is_empty() {
            return "Ready".into();
        }
        let count = if self.browsing {
            "Browsing folder…".into()
        } else {
            format!("{} / {}", self.index + 1, self.files.len())
        };
        if self.loading {
            return format!("{count}     Opening file…");
        }
        if self.error.is_some() {
            return format!("{count}     Cannot open this file · Try the next file or Ctrl+O");
        }
        if let Some(video) = &self.video {
            let state = if video.paused() { "Paused" } else { "Playing" };
            return format!("{count}     {state} · Space/K: play/pause · J/L: seek · M: mute");
        }
        if let Some(image) = &self.image {
            let area = self.area();
            let scale = self.view.scale(image.size(), (area.0, area.1));
            let dimensions = if image.original == image.size() {
                format!("{} × {}", image.width, image.height)
            } else {
                format!(
                    "{} × {} · reduced preview {} × {}",
                    image.original.0, image.original.1, image.width, image.height
                )
            };
            format!("{count}     {dimensions}     {:.0}%", scale * 100.0)
        } else {
            count
        }
    }

    fn update_title(&mut self) {
        let title = self
            .files
            .get(self.index)
            .and_then(|p| p.file_name())
            .map(|name| {
                format!(
                    "{}{} — Foto",
                    name.to_string_lossy(),
                    if self.loading { " (opening)" } else { "" }
                )
            })
            .unwrap_or_else(|| "Foto".into());
        if title != self.window_title {
            let wide: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
            }
            self.window_title = title;
        }
    }

    fn update_buttons(&self) {
        unsafe {
            for &(id, button) in &self.buttons {
                let enabled = match id {
                    PREVIOUS => self.index > 0 && !self.browsing,
                    NEXT => self.index + 1 < self.files.len() && !self.browsing,
                    FIT | ACTUAL | ROTATE | ROTATE_LEFT => {
                        self.image.is_some() && !self.loading && self.error.is_none()
                    }
                    HDR => {
                        self.video.is_some()
                            || (self.image.is_some() && !self.loading && self.error.is_none())
                    }
                    _ => true,
                };
                if id == HDR {
                    SendMessageW(
                        button,
                        BM_SETCHECK,
                        Some(WPARAM(usize::from(self.hdr_enabled))),
                        None,
                    );
                }
                let _ = EnableWindow(button, enabled);
                let _ = InvalidateRect(Some(button), None, false);
            }
        }
    }

    fn create_buttons(&mut self) -> windows::core::Result<()> {
        unsafe {
            for &(id, label, _, _, _) in BUTTONS {
                let wide: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                let button = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    PCWSTR(wide.as_ptr()),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WINDOW_STYLE(if id == HDR {
                            BS_AUTOCHECKBOX
                        } else {
                            BS_OWNERDRAW
                        } as u32),
                    0,
                    0,
                    0,
                    0,
                    Some(self.hwnd),
                    Some(HMENU(id as usize as *mut _)),
                    None,
                    None,
                )?;
                self.buttons.push((id, button));
            }
            self.buttons.extend(photo_ui::create(self.hwnd)?);
            let tips = photo_ui::tooltips(
                self.hwnd,
                self.buttons.iter().filter_map(|&(id, button)| {
                    let label = match id {
                        PREVIOUS => w!("Previous photo (Left arrow)"),
                        NEXT => w!("Next photo (Right arrow)"),
                        _ => BUTTONS.iter().find(|entry| entry.0 == id)?.3,
                    };
                    Some((button, label))
                }),
            )?;
            self.photo_tooltips = Some(tips);
            self.set_font();
            self.layout();
            self.update_buttons();
            Ok(())
        }
    }

    fn set_font(&mut self) {
        unsafe {
            let font = CreateFontW(
                -(13.0 * self.dpi).round() as i32,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe UI"),
            );
            let icons = CreateFontW(
                -(17.0 * self.dpi).round() as i32,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe MDL2 Assets"),
            );
            if !icons.is_invalid() {
                self.photo_icons = Some(Font(icons));
            }
            if !font.is_invalid() {
                for &(_, button) in &self.buttons {
                    SendMessageW(
                        button,
                        WM_SETFONT,
                        Some(WPARAM(font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
                if let Some(ui) = &self.player_ui {
                    ui.set_font(font);
                }
                self.font = Some(Font(font));
            }
        }
    }

    fn layout(&mut self) {
        let photo = self.video.is_none();
        let (_, positions) = toolbar_geometry(self.bounds().right as f32, self.dpi, photo);
        unsafe {
            if let Some(tips) = self.photo_tooltips {
                photo_ui::activate_tooltips(tips, photo);
            }
            for (&(id, button), r) in self.buttons.iter().zip(positions) {
                if matches!(id, HDR | FULLSCREEN) && GetParent(button).ok() != Some(self.hwnd) {
                    continue;
                }
                let _ = ShowWindow(
                    button,
                    if self.fullscreen.is_some()
                        || (self.video.is_some()
                            && matches!(id, FIT | ACTUAL | ROTATE | ROTATE_LEFT))
                    {
                        SW_HIDE
                    } else {
                        SW_SHOWNA
                    },
                );
                let _ = SetWindowPos(
                    button,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        self.clamp_pan();
        self.layout_media();
        self.layout_edges();
        self.invalidate();
    }

    fn viewport_rect(&self) -> RECT {
        let (width, height, top) = self.area();
        RECT {
            left: 0,
            top: top.round() as i32,
            right: width.round() as i32,
            bottom: (top + height).round() as i32,
        }
    }

    fn layout_edges(&self) {
        if self.buttons.len() > BUTTONS.len() {
            photo_ui::layout(
                &self.buttons[BUTTONS.len()..],
                self.viewport_rect(),
                self.dpi,
                self.files.len() > 1,
            );
        }
    }

    fn layout_media(&mut self) {
        let viewport = self.viewport_rect();
        let (w, h) = (viewport.right, viewport.bottom - viewport.top);
        let resized = if let Some(video) = &mut self.video {
            video.resize(0, viewport.top, w, h)
        } else if let Some(surface) = &mut self.hdr {
            surface
                .resize(0, viewport.top, w, h)
                .map_err(|e| format!("Cannot size photo output: {e}"))
        } else {
            Ok(())
        };
        if let Err(error) = resized {
            self.media_error(error);
        }
        if let Some(ui) = &mut self.player_ui {
            if self.video.is_some() {
                if let Err(error) = ui.layout(viewport, self.dpi, self.fullscreen.is_some()) {
                    self.media_error(format!("Cannot layout playback controls: {error}"));
                }
            } else {
                ui.deactivate();
            }
        }
        self.sync_video_timer();
    }

    fn media_error(&mut self, error: String) {
        self.video = None;
        self.stop_animation_timer();
        self.hdr = None;
        self.hdr_enabled = false;
        self.image = None;
        self.loading = false;
        self.pending_present = None;
        self.error = Some(error);
        if let Some(ui) = &self.player_ui {
            ui.deactivate();
        }
        self.layout();
        if let Some(timings) = &mut self.timings {
            timings.record("error", self.requested_at, false, None);
        }
        self.sync_video_timer();
    }

    fn set_hdr(&mut self, enabled: bool) -> Result<(), String> {
        if let Some(video) = &mut self.video {
            video.set_hdr(enabled)?;
        } else if let Some(surface) = &mut self.hdr {
            surface.set_hdr(enabled, self.hwnd)?;
        } else if enabled && self.image.is_some() && !self.loading {
            let mut surface = hdr::Surface::new(self.hwnd)
                .map_err(|e| format!("Cannot create HDR output: {e}"))?;
            surface.set_hdr(true, self.hwnd)?;
            self.hdr = Some(surface);
            self.layout_media();
        } else if enabled {
            return Err("Open a photo or video first.".into());
        }
        self.hdr_enabled = enabled;
        self.hdr_notice = None;
        Ok(())
    }

    fn ensure_player(&mut self) -> windows::core::Result<()> {
        if self.player_ui.is_none() {
            let button = |command| {
                self.buttons
                    .iter()
                    .find_map(|&(id, button)| (id == command).then_some(button))
                    .expect("native toolbar")
            };
            self.player_ui = Some(PlayerUi::new(
                self.hwnd,
                button(HDR),
                button(FULLSCREEN),
                self.font.as_ref().map_or(HFONT::default(), |font| font.0),
            )?);
        }
        self.player_ui.as_mut().unwrap().reset(self.generation);
        Ok(())
    }

    fn start_timer(&mut self, delay: u32) -> Option<usize> {
        self.next_timer = self.next_timer.checked_add(1)?;
        let timer = unsafe { SetTimer(Some(self.hwnd), self.next_timer, delay, None) };
        (timer != 0).then_some(timer)
    }

    fn stop_animation_timer(&mut self) {
        if let Some(id) = self.animation_timer.take() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), id);
            }
        }
    }

    fn set_image(&mut self, image: Arc<Image>) {
        self.image = Some(image);
        self.view.reset();
        self.animation_frame = 0;
        self.animation_plays = 0;
        self.animation_finished = false;
        if (self.hdr_enabled || self.hdr.is_some())
            && let Err(error) = self.set_hdr(self.hdr_enabled)
        {
            let _ = self.set_hdr(false);
            self.hdr_notice = Some(error);
        }
        self.sync_animation_timer();
    }

    fn animation_image(&self) -> Option<&Arc<Image>> {
        self.image.as_ref().map(|image| {
            if self.animation_frame == 0 {
                image
            } else {
                &image
                    .animation
                    .as_ref()
                    .expect("non-first animation frame")
                    .frames[self.animation_frame - 1]
            }
        })
    }

    fn sync_animation_timer(&mut self) {
        if unsafe { IsIconic(self.hwnd) }.as_bool() {
            self.stop_animation_timer();
        } else if self.animation_timer.is_none()
            && !self.animation_finished
            && !self.loading
            && let Some(animation) = self
                .image
                .as_ref()
                .and_then(|image| image.animation.as_deref())
        {
            self.animation_timer = self.start_timer(animation.delays_ms[self.animation_frame]);
            if self.animation_timer.is_none() {
                self.media_error("Windows could not schedule GIF playback.".into());
            }
        }
    }

    fn advance_animation(&mut self) {
        self.stop_animation_timer();
        let Some(animation) = self
            .image
            .as_ref()
            .and_then(|image| image.animation.as_deref())
        else {
            return;
        };
        if self.animation_frame < animation.frames.len() {
            self.animation_frame += 1;
        } else {
            self.animation_plays = self.animation_plays.saturating_add(1);
            if animation
                .plays
                .is_some_and(|plays| self.animation_plays >= plays)
            {
                self.animation_finished = true;
                return;
            }
            self.animation_frame = 0;
        }
        self.sync_animation_timer();
        self.invalidate();
    }

    fn sync_video_timer(&mut self) {
        let needed = self.video.as_ref().is_some_and(Video::needs_tick)
            && !unsafe { IsIconic(self.hwnd) }.as_bool();
        if !needed {
            if let Some(id) = self.video_timer.take() {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), id);
                }
            }
        } else if self.video_timer.is_none() {
            self.video_timer = self.start_timer(15);
            if self.video_timer.is_none() {
                self.media_error("Windows could not schedule video playback.".into());
            }
        }
    }

    fn video_changed(&mut self, force: bool) {
        let Some(video) = &mut self.video else { return };
        let result = match video.error() {
            Some(error) => Err(error),
            None => video.tick(force),
        };
        match result {
            Ok(true) => {
                self.hdr = None;
                if self.presented_revision != Some(self.render_revision.get()) {
                    self.invalidate_window();
                }
                if self.loading {
                    self.loading = false;
                    self.update_title();
                    self.update_buttons();
                    if let Some(timings) = &mut self.timings {
                        timings.record("video_ready", self.requested_at, false, None);
                    }
                }
            }
            Ok(false) => {}
            Err(error) => {
                self.media_error(error);
                self.update_title();
                self.update_buttons();
            }
        }
        if let (Some(video), Some(ui)) = (&self.video, &mut self.player_ui) {
            if ui.due(force) {
                ui.update(
                    video.timeline(),
                    video.paused(),
                    video.muted(),
                    video.volume(),
                    video.seeking(),
                );
            }
            if force {
                ui.set_notice(self.hdr_notice.as_deref().or(self.folder_error.as_deref()));
            }
        }
        self.sync_video_timer();
        if force {
            self.invalidate();
        }
    }

    fn open(&mut self, path: PathBuf) {
        self.files = vec![std::path::absolute(&path).unwrap_or(path)];
        self.index = 0;
        self.browsing = true;
        self.folder_error = None;
        self.select(true, None);
    }

    fn select(&mut self, scan: bool, previous: Option<PathBuf>) {
        let Some(path) = self.files.get(self.index).cloned() else {
            return;
        };
        self.stop_animation_timer();
        let Some(loader) = &self.loader else { return };
        self.requested_at = Instant::now();
        let previous = previous.and_then(|path| {
            if !self.loading && self.error.is_none() {
                self.image.as_ref().map(|image| (path, image.clone()))
            } else {
                None
            }
        });
        let video_path = formats::is_video(&path).then(|| path.clone());
        let (generation, cached) = loader.request(path, scan, previous);
        self.generation = generation;
        if let Some(video) = self.video.take() {
            self.hdr = video.into_surface().or(self.hdr.take());
        }
        self.error = None;
        self.hdr_notice = None;
        self.loading = cached.is_none();
        self.pending_present = video_path.is_none().then_some(cached.is_some());
        if let Some(path) = video_path {
            self.image = None;
            match Video::open(self.hwnd, &path, generation as usize) {
                Ok(mut video) => {
                    let sound = video.set_volume(self.video_volume).and_then(|_| {
                        if self.video_muted {
                            video.toggle_mute()
                        } else {
                            Ok(())
                        }
                    });
                    if let Err(error) = sound {
                        self.media_error(error);
                    } else {
                        if self.hdr_enabled
                            && let Err(error) = video.set_hdr(true)
                        {
                            self.hdr_enabled = false;
                            self.hdr_notice = Some(error);
                        }
                        self.video = Some(video);
                        if let Err(error) = self.ensure_player() {
                            self.media_error(format!("Cannot create playback controls: {error}"));
                        }
                    }
                }
                Err(error) => self.media_error(error),
            }
        } else if let Some(image) = cached {
            self.set_image(image);
            self.prefetch();
        }
        self.update_title();
        self.update_buttons();
        self.layout();
    }

    fn prefetch(&self) {
        if self.loading || self.browsing {
            return;
        }
        let mut neighbors = Vec::new();
        if self.index + 1 < self.files.len() {
            neighbors.push(self.files[self.index + 1].clone());
        }
        if self.index > 0 {
            neighbors.push(self.files[self.index - 1].clone());
        }
        if let Some(loader) = &self.loader {
            loader.prefetch(self.generation, neighbors);
        }
    }

    fn drain(&mut self) {
        while let Some(event) = self
            .loader
            .as_ref()
            .and_then(|loader| loader.events.try_recv().ok())
        {
            match event {
                Event::Image { generation, result } if generation == self.generation => {
                    self.loading = false;
                    match result {
                        Ok(image) => {
                            self.set_image(image);
                            self.prefetch();
                        }
                        Err(error) => self.media_error(error),
                    }
                }
                Event::Directory { generation, files } if generation == self.generation => {
                    self.browsing = false;
                    match files {
                        Ok(files) => {
                            let selected = self.files.get(self.index).cloned();
                            self.index = selected
                                .and_then(|path| files.iter().position(|p| *p == path))
                                .unwrap_or(0);
                            self.files = files;
                            self.prefetch();
                        }
                        Err(error) => self.folder_error = Some(error),
                    }
                }
                _ => {}
            }
        }
        self.update_title();
        self.update_buttons();
        self.layout_edges();
        self.invalidate();
    }

    fn clamp_pan(&mut self) {
        if let Some(image) = &self.image {
            let area = self.area();
            self.view.clamp_pan(image.size(), (area.0, area.1));
        }
    }

    fn zoom(&mut self, factor: f32, anchor: Option<(f32, f32)>) {
        if self.loading || self.error.is_some() {
            return;
        }
        if let Some(image) = &self.image {
            let area = self.area();
            let scale = self.view.scale(image.size(), (area.0, area.1));
            self.view
                .zoom_at(scale, factor, anchor.unwrap_or((0.0, 0.0)));
            self.clamp_pan();
            self.invalidate();
        }
    }

    fn navigate_to(&mut self, index: usize) {
        if index != self.index {
            let previous = self.files.get(self.index).cloned();
            self.index = index;
            self.select(false, previous);
        }
    }

    fn control_message(&mut self) {
        let Some(command) = self.control.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        let result = self.control_action(command.request);
        let _ = command.reply.send(result);
    }

    fn control_action(&mut self, request: automation::Request) -> automation::Reply {
        use serde_json::json;
        if request
            .expected_generation
            .is_some_and(|generation| generation != self.generation)
        {
            return Err(format!(
                "The selection changed; current generation is {}.",
                self.generation
            ));
        }
        let needs_photo = |app: &Self| app.image.is_some() && !app.loading && app.error.is_none();
        match request.action {
            Action::Capabilities => {
                return Ok(json!({
                    "methods": automation::METHODS,
                    "params": {
                        "open": {"path": "local file path"},
                        "navigate": {"target": ["previous", "next", "first", "last", {"index": "zero-based index"}]},
                        "zoom": {"scale": "0.01 to 64 times decoded pixels"},
                        "pan": {"x": "horizontal physical pixels from centre", "y": "vertical physical pixels from centre"},
                        "rotate": {"quarter_turns": "signed, clockwise"},
                        "fullscreen": {"enabled": "boolean"},
                        "playback": {"paused": "boolean"},
                        "seek": {"seconds": "absolute, clamped to the video duration"},
                        "volume": {"level": "0 to 1"},
                        "mute": {"enabled": "boolean"},
                        "hdr": {"enabled": "boolean"}
                    },
                    "transport": "inherited-stdio",
                    "maximum_request_bytes": 65536
                }));
            }
            Action::State | Action::Exit => {}
            Action::Open { path } => {
                if path.is_empty() || path.contains('\0') {
                    return Err("Open requires a valid file path.".into());
                }
                self.open(PathBuf::from(path));
            }
            Action::Navigate { target } => {
                if self.browsing || self.files.is_empty() {
                    return Err("The folder is not ready.".into());
                }
                let last = self.files.len() - 1;
                let index = match target {
                    Target::Previous => self.index.saturating_sub(1),
                    Target::Next => (self.index + 1).min(last),
                    Target::First => 0,
                    Target::Last => last,
                    Target::Index(index) if index <= last => index,
                    Target::Index(_) => return Err("The folder index is out of bounds.".into()),
                };
                self.navigate_to(index);
            }
            Action::Zoom { scale }
                if needs_photo(self) && scale.is_finite() && (0.01..=64.0).contains(&scale) =>
            {
                self.view.zoom = Some(scale);
                self.clamp_pan();
                self.invalidate();
            }
            Action::Pan { x, y } if needs_photo(self) && x.is_finite() && y.is_finite() => {
                self.view.pan = (x, y);
                self.clamp_pan();
                self.invalidate();
            }
            Action::Fit if needs_photo(self) => self.command(FIT),
            Action::Actual if needs_photo(self) => self.command(ACTUAL),
            Action::Rotate { quarter_turns } if needs_photo(self) => {
                self.view.turns =
                    (i32::from(self.view.turns) + quarter_turns.rem_euclid(4)).rem_euclid(4) as u8;
                self.view.pan = (0.0, 0.0);
                self.invalidate();
            }
            Action::Zoom { .. }
            | Action::Pan { .. }
            | Action::Fit
            | Action::Actual
            | Action::Rotate { .. } => {
                return Err("Viewport commands need a ready photo and valid coordinates.".into());
            }
            Action::Fullscreen { enabled } => {
                if enabled != self.fullscreen.is_some() {
                    self.command(FULLSCREEN);
                }
            }
            Action::Playback { paused } => {
                let video = self
                    .video
                    .as_mut()
                    .filter(|_| !self.loading)
                    .ok_or("No ready video.")?;
                if video.paused() != paused {
                    video.toggle_pause()?;
                }
                self.video_changed(true);
            }
            Action::Seek { seconds } => {
                if !seconds.is_finite() {
                    return Err("Seek position must be finite.".into());
                }
                let video = self
                    .video
                    .as_ref()
                    .filter(|_| !self.loading)
                    .ok_or("No ready video.")?;
                video.seek_to(seconds)?;
                self.video_changed(true);
            }
            Action::Volume { level } => {
                if !(0.0..=1.0).contains(&level) {
                    return Err("Volume must be between zero and one.".into());
                }
                let video = self
                    .video
                    .as_ref()
                    .filter(|_| !self.loading)
                    .ok_or("No ready video.")?;
                video.set_volume(level)?;
                (self.video_volume, self.video_muted) = (video.volume(), video.muted());
                self.video_changed(true);
            }
            Action::Mute { enabled } => {
                let video = self
                    .video
                    .as_ref()
                    .filter(|_| !self.loading)
                    .ok_or("No ready video.")?;
                if video.muted() != enabled {
                    video.toggle_mute()?;
                }
                self.video_muted = video.muted();
                self.video_changed(true);
            }
            Action::Hdr { enabled } => {
                if enabled != self.hdr_enabled {
                    if let Err(error) = self.set_hdr(enabled) {
                        let _ = self.set_hdr(false);
                        self.hdr_notice = Some(error.clone());
                        self.update_buttons();
                        self.invalidate();
                        return Err(error);
                    }
                    self.update_buttons();
                    self.video_changed(true);
                    self.invalidate();
                }
            }
        }
        Ok(self.control_state())
    }

    fn control_state(&self) -> serde_json::Value {
        use serde_json::json;
        let area = self.area();
        let scale = self
            .image
            .as_ref()
            .filter(|_| !self.loading)
            .map(|image| self.view.scale(image.size(), (area.0, area.1)));
        let path = self
            .files
            .get(self.index)
            .map(|path| path.to_string_lossy());
        let truncated = path
            .as_ref()
            .is_some_and(|path| path.chars().nth(8192).is_some());
        let path = path.map(|path| path.chars().take(8192).collect::<String>());
        let detail = |message: Option<&str>| {
            message.map(|message| message.chars().take(1024).collect::<String>())
        };
        json!({
            "generation": self.generation,
            "render_revision": self.render_revision.get(),
            "presented_revision": self.presented_revision,
            "render_error": detail(self.render_error.as_deref()),
            "path": path,
            "path_truncated": truncated,
            "loading": self.loading,
            "browsing": self.browsing,
            "error": detail(self.error.as_deref()),
            "folder_error": detail(self.folder_error.as_deref()),
            "selection": {"index": (!self.files.is_empty()).then_some(self.index), "count": self.files.len()},
            "fullscreen": self.fullscreen.is_some(),
            "viewport": {"width": area.0, "height": area.1, "top": area.2, "dpi_scale": self.dpi},
            "hdr": {"enabled": self.hdr_enabled, "notice": detail(self.hdr_notice.as_deref())},
            "photo": self.image.as_ref().filter(|_| !self.loading).map(|image| json!({
                "dimensions": image.size(), "original_dimensions": image.original, "scale": scale,
                "pan": self.view.pan, "quarter_turns": self.view.turns, "animated": image.animation.is_some(),
                "frame": self.animation_frame
            })),
            "video": self.video.as_ref().map(|video| {
                let timeline = video.timeline();
                json!({"paused": video.paused(), "seeking": video.seeking(), "volume": video.volume(), "muted": video.muted(),
                    "has_audio": video.has_audio(), "aspect_ratio": video.aspect_ratio(),
                    "position_seconds": timeline.map(|(position, _)| position), "duration_seconds": timeline.map(|(_, duration)| duration)})
            })
        })
    }

    fn command(&mut self, command: u16) {
        if command == HDR {
            if let Err(error) = self.set_hdr(!self.hdr_enabled) {
                let _ = self.set_hdr(false);
                self.hdr_notice = Some(error);
            }
            self.update_buttons();
            self.video_changed(true);
            self.invalidate();
            return;
        }
        if let Some(video) = &mut self.video {
            let result = match command {
                PLAY_PAUSE => Some(video.toggle_pause()),
                SEEK_BACK => Some(video.seek(-5)),
                SEEK_FORWARD => Some(video.seek(5)),
                MUTE => Some(video.toggle_mute()),
                VIDEO_VOLUME_UP => Some(video.change_volume(0.05)),
                VIDEO_VOLUME_DOWN => Some(video.change_volume(-0.05)),
                FIRST => Some(video.seek_to(0.0)),
                LAST => Some(video.seek(i64::MAX)),
                _ => None,
            };
            if let Some(result) = result {
                self.video_volume = video.volume();
                self.video_muted = video.muted();
                if let Err(error) = result {
                    self.hdr_notice = Some(error);
                }
                self.video_changed(true);
                return;
            }
        }
        match command {
            PREVIOUS | NEXT | FIRST | LAST if !self.files.is_empty() && !self.browsing => {
                let next = match command {
                    PREVIOUS => self.index.saturating_sub(1),
                    NEXT => (self.index + 1).min(self.files.len() - 1),
                    FIRST => 0,
                    _ => self.files.len() - 1,
                };
                self.navigate_to(next);
            }
            FIT => {
                self.view.zoom = None;
                self.view.pan = (0.0, 0.0);
            }
            ACTUAL => {
                self.view.zoom = Some(1.0);
                self.view.pan = (0.0, 0.0);
            }
            ROTATE | ROTATE_LEFT => {
                self.view.turns = (self.view.turns + if command == ROTATE { 1 } else { 3 }) % 4;
                self.view.pan = (0.0, 0.0);
                self.clamp_pan();
            }
            ZOOM_IN => self.zoom(1.25, None),
            ZOOM_OUT => self.zoom(0.8, None),
            FULLSCREEN => self.toggle_fullscreen(),
            ESCAPE if self.fullscreen.is_some() => self.toggle_fullscreen(),
            _ => {}
        }
        self.invalidate();
    }

    fn toggle_fullscreen(&mut self) {
        unsafe {
            if let Some(rect) = self.fullscreen.take() {
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, self.previous_style);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                if self.was_maximized {
                    let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                }
            } else {
                let mut rect = RECT::default();
                let _ = GetWindowRect(self.hwnd, &mut rect);
                self.was_maximized = IsZoomed(self.hwnd).as_bool();
                self.previous_style = GetWindowLongPtrW(self.hwnd, GWL_STYLE);
                let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                    return;
                }
                self.fullscreen = Some(rect);
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    self.previous_style & !(WS_OVERLAPPEDWINDOW.0 as isize),
                );
                let r = info.rcMonitor;
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = SetFocus(Some(self.hwnd));
            }
        }
        self.layout();
    }

    fn paint(&mut self) {
        let revision = self.render_revision.get();
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(self.hwnd, &mut paint);
            let b = self.bounds();
            let status = self.status();
            let photo = self.video.is_none();
            let chrome = self.fullscreen.is_none().then(|| {
                (
                    toolbar_geometry(b.right as f32, self.dpi, photo).0,
                    self.status_height() * self.dpi,
                )
            });
            if b.right <= 0 || b.bottom <= 0 {
                let _ = EndPaint(self.hwnd, &paint);
                return;
            }
            let result = (|| {
                if self.video.is_none()
                    && !self.loading
                    && let Some(image) = self.animation_image().cloned()
                    && let Some(surface) = &mut self.hdr
                    && let Err(error) = surface.photo(&image, &self.view)
                {
                    self.hdr = None;
                    self.hdr_enabled = false;
                    self.hdr_notice = Some(format!("Cannot present HDR; showing SDR: {error}"));
                    self.update_buttons();
                    self.invalidate();
                }
                let image = if self.hdr.is_some() {
                    None
                } else {
                    self.animation_image().cloned()
                };
                if self.renderer.is_none() {
                    self.renderer = Some(Renderer::new(self.dpi)?);
                }
                self.renderer.as_ref().unwrap().bind(dc, &b)?;
                self.renderer.as_mut().unwrap().draw(
                    image.as_ref(),
                    &self.view,
                    &status,
                    self.error.as_deref(),
                    chrome,
                    self.dpi,
                )
            })();
            match result {
                Ok(()) => {
                    self.render_error = None;
                    if let Some(timings) = &mut self.timings {
                        if !timings.window_recorded {
                            timings.record("window", timings.start, false, None);
                            timings.window_recorded = true;
                        }
                        if !self.loading
                            && self.error.is_none()
                            && self.image.is_some()
                            && let Some(cached) = self.pending_present.take()
                        {
                            timings.record(
                                "image",
                                self.requested_at,
                                cached,
                                self.image.as_deref(),
                            );
                        }
                    }
                }
                Err(error) => {
                    self.render_error = Some(error.to_string());
                    self.renderer = None;
                    let brush = CreateSolidBrush(rgb(0x111214));
                    FillRect(dc, &b, brush);
                    let _ = DeleteObject(brush.into());
                    SetTextColor(dc, rgb(0xe8e9ed));
                    SetBkMode(dc, TRANSPARENT);
                    let mut text: Vec<u16> =
                        format!("Cannot draw the photo. Resize the window to retry.\n{error}")
                            .encode_utf16()
                            .collect();
                    let mut r = b;
                    DrawTextW(dc, &mut text, &mut r, DT_CENTER | DT_VCENTER | DT_WORDBREAK);
                    if let Some(timings) = &mut self.timings {
                        timings.record("graphics_error", self.requested_at, false, None);
                    }
                }
            }
            let ended = EndPaint(self.hwnd, &paint).as_bool();
            if ended
                && self.render_error.is_none()
                && self.error.is_none()
                && !self.loading
                && self.render_revision.get() == revision
                && self.video.as_ref().is_none_or(Video::frame_presented)
                && self.hdr.as_ref().is_none_or(hdr::Surface::has_presented)
            {
                self.presented_revision = Some(revision);
            }
        }
    }
}

fn rgb(value: u32) -> COLORREF {
    COLORREF(((value & 255) << 16) | (value & 0xff00) | ((value >> 16) & 255))
}

unsafe fn draw_button(
    item: &DRAWITEMSTRUCT,
    font: Option<HFONT>,
    photo: bool,
    icon: Option<(u16, HFONT)>,
) {
    unsafe {
        let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
        let tint = if photo {
            if pressed {
                0x3b3e45
            } else if (!disabled && photo_ui::hovered(item.hwndItem)) || focused {
                0x30343b
            } else {
                0x191a1d
            }
        } else if pressed {
            0x3b3e45
        } else if focused {
            0x303239
        } else {
            0x24262b
        };
        let brush = CreateSolidBrush(rgb(tint));
        FillRect(item.hDC, &item.rcItem, brush);
        let _ = DeleteObject(brush.into());
        let previous = icon
            .map(|(_, font)| font)
            .or(font)
            .map(|font| SelectObject(item.hDC, font.into()));
        SetBkMode(item.hDC, TRANSPARENT);
        SetTextColor(item.hDC, rgb(if disabled { 0x626670 } else { 0xe2e4e9 }));
        let mut text = [0u16; 64];
        let length = if let Some((glyph, _)) = icon {
            text[0] = glyph;
            1
        } else {
            GetWindowTextW(item.hwndItem, &mut text)
        };
        let mut r = item.rcItem;
        DrawTextW(
            item.hDC,
            &mut text[..length as usize],
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        if focused {
            let _ = DrawFocusRect(item.hDC, &item.rcItem);
        }
        if let Some(previous) = previous {
            SelectObject(item.hDC, previous);
        }
    }
}

fn open_dialog(hwnd: HWND) -> Option<PathBuf> {
    let mut path = vec![0u16; 32768];
    let filter = crate::formats::picker_filter();
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: windows::core::PWSTR(path.as_mut_ptr()),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("Open a photo or video"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() {
        let end = path.iter().position(|c| *c == 0).unwrap_or(path.len());
        Some(PathBuf::from(OsString::from_wide(&path[..end])))
    } else {
        None
    }
}

fn keyboard(key: u32) -> Option<u16> {
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    if ctrl {
        return if key == b'O' as u32 { Some(OPEN) } else { None };
    }
    Some(match key {
        0x25 | 0x21 => PREVIOUS,
        0x27 | 0x22 | 0x20 => NEXT,
        0x24 => FIRST,
        0x23 => LAST,
        0x6b | 0xbb => ZOOM_IN,
        0x6d | 0xbd => ZOOM_OUT,
        0x30 | 0x60 => FIT,
        0x31 | 0x61 => ACTUAL,
        0x52 if unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 => ROTATE_LEFT,
        0x52 => ROTATE,
        0x48 => HDR,
        0x7a | 0x46 => FULLSCREEN,
        0x1b => ESCAPE,
        0x70 => HELP,
        _ => return None,
    })
}

fn point(value: LPARAM) -> (i32, i32) {
    (
        value.0 as u16 as i16 as i32,
        (value.0 >> 16) as u16 as i16 as i32,
    )
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            let state = &*(create.lpCreateParams as *const RefCell<App>);
            let mut app = state.borrow_mut();
            app.hwnd = hwnd;
            app.dpi = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            drop(app);
            return DefWindowProcW(hwnd, message, wp, lp);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, message, wp, lp);
        }
        if message == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wp, lp);
        }
        let state = &*pointer;
        // Native modal dialogs run their own message loop. Hold no App borrow here.
        if message == WM_COMMAND && wp.0 as u16 == OPEN {
            if let Some(path) = open_dialog(hwnd)
                && let Ok(mut app) = state.try_borrow_mut()
            {
                app.open(path);
            }
            return LRESULT(0);
        }
        if message == WM_COMMAND && wp.0 as u16 == HELP {
            MessageBoxW(Some(hwnd), HELP_TEXT, w!("Foto · controls"), MB_OK);
            return LRESULT(0);
        }
        if message == WM_COMMAND && wp.0 as u16 == ESCAPE {
            let close = state.try_borrow().is_ok_and(|app| app.fullscreen.is_none());
            if close {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
        }
        if message == WM_CLOSE {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        // Synchronous Win32 callbacks may re-enter. Never create aliased Rust references.
        let Ok(mut app) = state.try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wp, lp);
        };
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                app.paint();
                return LRESULT(0);
            }
            WM_SIZE => {
                if wp.0 != SIZE_MINIMIZED as usize {
                    app.layout();
                } else {
                    app.sync_video_timer();
                }
                app.sync_animation_timer();
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                app.dpi = (wp.0 & 0xffff) as f32 / 96.0;
                app.renderer = None;
                app.set_font();
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                app.layout();
                return LRESULT(0);
            }
            WM_GETMINMAXINFO if app.fullscreen.is_none() => {
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT {
                    x: (360.0 * app.dpi) as i32,
                    y: (320.0 * app.dpi) as i32,
                };
                return LRESULT(0);
            }
            WM_CTLCOLORBTN | WM_CTLCOLORSTATIC
                if app.video.is_none() && GetDlgCtrlID(HWND(lp.0 as _)) == i32::from(HDR) =>
            {
                let dc = HDC(wp.0 as _);
                let background = rgb(0x191a1d);
                SetBkColor(dc, background);
                SetTextColor(dc, rgb(if app.hdr_enabled { 0xa1dcfb } else { 0xe2e4e9 }));
                SetDCBrushColor(dc, background);
                return LRESULT(GetStockObject(DC_BRUSH).0 as isize);
            }
            WM_DRAWITEM if lp.0 != 0 => {
                let item = &*(lp.0 as *const DRAWITEMSTRUCT);
                let photo = app.video.is_none();
                if matches!(item.CtlID as u16, PREVIOUS | NEXT) {
                    photo_ui::draw(item, photo);
                } else {
                    let text = app.font.as_ref().map(|font| font.0);
                    let icon = if photo {
                        BUTTONS
                            .iter()
                            .find(|entry| u32::from(entry.0) == item.CtlID)
                            .and_then(|entry| {
                                app.photo_icons.as_ref().map(|font| (entry.4, font.0))
                            })
                            .filter(|(glyph, _)| *glyph != 0)
                    } else {
                        None
                    };
                    draw_button(item, text, photo, icon);
                }
                return LRESULT(1);
            }
            WM_COMMAND => {
                app.command(wp.0 as u16);
                return LRESULT(0);
            }
            video::CHANGED if wp.0 == app.generation as usize => {
                app.video_changed(true);
                return LRESULT(0);
            }
            WM_TIMER if app.animation_timer == Some(wp.0) => {
                app.advance_animation();
                return LRESULT(0);
            }
            WM_TIMER if app.video_timer == Some(wp.0) => {
                app.video_changed(false);
                return LRESULT(0);
            }
            hdr::REPAINT => {
                app.video_changed(true);
                app.layout_edges();
                app.invalidate();
                return LRESULT(0);
            }
            WM_MOVE | WM_DISPLAYCHANGE | WM_ACTIVATEAPP
                if (app.hdr.is_some() || app.video.is_some())
                    && (message != WM_ACTIVATEAPP || wp.0 != 0) =>
            {
                let enabled = app.hdr_enabled;
                if let Err(error) = app.set_hdr(enabled) {
                    let _ = app.set_hdr(false);
                    app.hdr_notice = Some(error);
                }
                app.update_buttons();
                app.invalidate();
            }
            player_ui::SEEK_TO | player_ui::SET_VOLUME if lp.0 as u64 == app.generation => {
                if message == player_ui::SEEK_TO
                    && let Some(ui) = &app.player_ui
                {
                    ui.acknowledge_seek();
                }
                if let Some(video) = &app.video {
                    let outcome = if message == player_ui::SEEK_TO {
                        video
                            .timeline()
                            .ok_or_else(|| "Video is not seekable yet.".to_owned())
                            .and_then(|(_, duration)| {
                                video.seek_to(
                                    duration * wp.0.min(player_ui::SEEK_MAX as usize) as f64
                                        / f64::from(player_ui::SEEK_MAX),
                                )
                            })
                    } else {
                        video.set_volume(wp.0.min(100) as f64 / 100.0)
                    };
                    let sound = (video.volume(), video.muted());
                    (app.video_volume, app.video_muted) = sound;
                    if let Err(error) = outcome {
                        app.hdr_notice = Some(error);
                    }
                    app.video_changed(true);
                }
                return LRESULT(0);
            }
            player_ui::ACTIVITY if lp.0 as u64 == app.generation => {
                app.video_changed(true);
                return LRESULT(0);
            }
            automation::READY => {
                app.control_message();
                return LRESULT(0);
            }
            loader::READY => {
                app.drain();
                return LRESULT(0);
            }
            WM_DROPFILES => {
                let drop = HDROP(wp.0 as *mut _);
                let count = DragQueryFileW(drop, 0, None);
                let mut path = vec![0u16; count as usize + 1];
                DragQueryFileW(drop, 0, Some(&mut path));
                DragFinish(drop);
                if count > 0 {
                    app.open(PathBuf::from(OsString::from_wide(&path[..count as usize])));
                }
                return LRESULT(0);
            }
            WM_LBUTTONDBLCLK => {
                let (_, y) = point(lp);
                let area = app.area();
                if y as f32 >= area.2 && (y as f32) < area.2 + area.1 {
                    app.toggle_fullscreen();
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN if app.video.is_some() && !app.loading => {
                let (_, y) = point(lp);
                let area = app.area();
                if y as f32 >= area.2 && (y as f32) < area.2 + area.1 {
                    let _ = SetFocus(Some(hwnd));
                    app.command(PLAY_PAUSE);
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN if app.image.is_some() && !app.loading => {
                let p = point(lp);
                let area = app.area();
                if p.1 as f32 >= area.2 && (p.1 as f32) < area.2 + area.1 {
                    app.dragging = Some((p, app.view.pan));
                    SetCapture(hwnd);
                    let _ = SetFocus(Some(hwnd));
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE if app.video.is_some() => {
                if let Some(ui) = &app.player_ui
                    && ui.activity(false)
                {
                    app.video_changed(true);
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE if app.dragging.is_some() => {
                let p = point(lp);
                let (origin, pan) = app.dragging.unwrap();
                app.view.pan = (
                    pan.0 + (p.0 - origin.0) as f32,
                    pan.1 + (p.1 - origin.1) as f32,
                );
                app.clamp_pan();
                app.invalidate();
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                app.dragging = None;
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                app.dragging = None;
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                let delta = (wp.0 >> 16) as u16 as i16 as f32 / 120.0;
                let (x, y) = point(lp);
                let mut p = POINT { x, y };
                let _ = ScreenToClient(hwnd, &mut p);
                let area = app.area();
                if p.y as f32 >= area.2 && (p.y as f32) < area.2 + area.1 {
                    app.zoom(
                        1.2_f32.powf(delta),
                        Some((
                            p.x as f32 - area.0 / 2.0,
                            p.y as f32 - area.2 - area.1 / 2.0,
                        )),
                    );
                }
                return LRESULT(0);
            }
            WM_SETCURSOR if lp.0 as u16 == HTCLIENT as u16 && app.image.is_some() => {
                let cursor = LoadCursorW(
                    None,
                    if app.dragging.is_some() {
                        IDC_SIZEALL
                    } else {
                        IDC_ARROW
                    },
                );
                if let Ok(cursor) = cursor {
                    SetCursor(Some(cursor));
                }
                return LRESULT(1);
            }
            _ => {}
        }
        drop(app);
        DefWindowProcW(hwnd, message, wp, lp)
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let options = options()?;
    if options.help {
        unsafe {
            MessageBoxW(None, HELP_TEXT, w!("Foto · controls"), MB_OK);
        }
        return Ok(());
    }
    let timings = options
        .timings
        .map(|path| -> std::io::Result<_> {
            let mut file = File::options().write(true).create_new(true).open(path)?;
            writeln!(file, "event,elapsed_ms,request_ms,cached,width,height")?;
            Ok(Timings {
                file,
                start: started,
                window_recorded: false,
            })
        })
        .transpose()?;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = run_window(options.photo, timings, options.control);
        CoUninitialize();
        result
    }
}

unsafe fn run_window(
    photo: Option<PathBuf>,
    timings: Option<Timings>,
    control: Option<automation::Mode>,
) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("Foto.Native.Viewer");
        let wc = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(window_proc),
            style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(windows::core::Error::from_thread().into());
        }
        let state = Box::new(RefCell::new(App::new(timings)));
        let hwnd = CreateWindowExW(
            WS_EX_ACCEPTFILES,
            class,
            w!("Foto"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1100,
            780,
            None,
            None,
            Some(instance),
            Some((&*state as *const RefCell<App>).cast()),
        )?;
        let _window = WindowGuard(hwnd);
        {
            let mut app = state.borrow_mut();
            app.hwnd = hwnd;
            app.dpi = GetDpiForWindow(hwnd) as f32 / 96.0;
            app.loader = Some(Loader::new(hwnd)?);
            if let Some(mode) = control {
                app.control = Some(automation::start(hwnd, mode)?);
            }
            app.create_buttons()?;
            if let Some(photo) = photo {
                app.open(photo);
            }
        }
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const BOOL).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let mut message = MSG::default();
        loop {
            let result = GetMessageW(&mut message, None, 0, 0);
            if result.0 == -1 {
                return Err(windows::core::Error::from_thread().into());
            }
            if result.0 == 0 {
                break;
            }
            if message.message == WM_KEYDOWN {
                // Owner-drawn buttons do not acquire the dialog manager's default
                // pushbutton behaviour. Enter still activates the focused control.
                let key = message.wParam.0 as u32;
                let (controls_key, player_button) = if let Ok(app) = state.try_borrow() {
                    app.player_ui
                        .as_ref()
                        .filter(|_| app.video.is_some())
                        .map_or((false, false), |ui| {
                            ui.wake();
                            (
                                ui.handles_key(message.hwnd, key),
                                ui.is_button(message.hwnd),
                            )
                        })
                } else {
                    (false, false)
                };
                if controls_key {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                    continue;
                }
                if message.wParam.0 == VK_RETURN.0 as usize
                    && (GetParent(message.hwnd).ok() == Some(hwnd) || player_button)
                    && IsWindowEnabled(message.hwnd).as_bool()
                {
                    SendMessageW(message.hwnd, BM_CLICK, None, None);
                    continue;
                }
                let playback = state.try_borrow().is_ok_and(|app| app.video.is_some());
                let command = if playback && GetKeyState(VK_CONTROL.0 as i32) >= 0 {
                    match key {
                        0x20 | 0x4b => Some(PLAY_PAUSE),
                        0x25 | 0x4a => Some(SEEK_BACK),
                        0x27 | 0x4c => Some(SEEK_FORWARD),
                        0x4d => Some(MUTE),
                        0x26 => Some(VIDEO_VOLUME_UP),
                        0x28 => Some(VIDEO_VOLUME_DOWN),
                        _ => keyboard(key),
                    }
                } else {
                    keyboard(key)
                };
                if let Some(command) = command {
                    // A held toggle key changes state once, not on every repeat.
                    if matches!(command, FULLSCREEN | PLAY_PAUSE | MUTE | HDR)
                        && message.lParam.0 & (1 << 30) != 0
                    {
                        continue;
                    }
                    // Space activates a focused native button. Other shortcuts stay global.
                    if message.wParam.0 != VK_SPACE.0 as usize || message.hwnd == hwnd {
                        SendMessageW(
                            hwnd,
                            WM_COMMAND,
                            Some(WPARAM(command as usize)),
                            Some(LPARAM(0)),
                        );
                        continue;
                    }
                }
            }
            if !IsDialogMessageW(hwnd, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_wraps_without_overlap_or_clipping_on_narrow_high_dpi_windows() {
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            for width_dip in [340.0, 360.0, 512.0, 760.0, 1100.0] {
                let width = width_dip * dpi;
                for photo in [false, true] {
                    let (height, buttons) = toolbar_geometry(width, dpi, photo);
                    for (index, button) in buttons.iter().enumerate() {
                        assert!(button.left >= 0 && button.right <= width.round() as i32);
                        assert!(button.top >= 0 && button.bottom <= height.round() as i32);
                        for other in &buttons[index + 1..] {
                            assert!(
                                button.right <= other.left
                                    || other.right <= button.left
                                    || button.bottom <= other.top
                                    || other.bottom <= button.top
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(toolbar_geometry(1100.0, 1.0, false).0, TOOLBAR);
        assert!(toolbar_geometry(1024.0, 2.0, false).0 > TOOLBAR * 2.0);
        assert!(toolbar_geometry(340.0, 1.0, true).0 < TOOLBAR);
    }
}
