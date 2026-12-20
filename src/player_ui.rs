// SPDX-License-Identifier: GPL-3.0-or-later
//! Native, accessible transport controls. No browser, retained UI framework or idle timer.
use std::{
    cell::Cell,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::GetModuleHandleW,
            SystemServices::{SS_CENTERIMAGE, SS_LEFT},
        },
        UI::{
            Accessibility::{CAccPropServices, IAccPropServices, PROPID_ACC_NAME},
            Controls::*,
            Input::KeyboardAndMouse::*,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, Result, w},
};

pub(crate) const FULLSCREEN: u16 = 106;
pub(crate) const PLAY_PAUSE: u16 = 115;
pub(crate) const SEEK_BACK: u16 = 141;
pub(crate) const SEEK_FORWARD: u16 = 142;
pub(crate) const MUTE: u16 = 143;
pub(crate) const HDR: u16 = 146;
const SEEK: u16 = 147;
const VOLUME: u16 = 148;
const TIME: u16 = 149;
const NOTICE: u16 = 150;
pub(crate) const SEEK_TO: u32 = WM_APP + 6;
pub(crate) const SET_VOLUME: u32 = WM_APP + 7;
pub(crate) const ACTIVITY: u32 = WM_APP + 8;
pub(crate) const SEEK_MAX: i32 = 1_000_000;
// CommCtrl.h defines TBM_GETPOS as WM_USER; windows-rs omits this macro alias.
const TBM_GETPOS: u32 = WM_USER;
const BACKGROUND: u32 = 0x101010;
const FOREGROUND: u32 = 0xf1f1f1;
const ACCENT: u32 = 0xf03e3e;

fn colour(rgb: u32) -> COLORREF {
    COLORREF(((rgb >> 16) & 255) | (rgb & 0xff00) | ((rgb & 255) << 16))
}
unsafe fn fill(dc: HDC, rect: &RECT, rgb: u32) {
    unsafe {
        SetDCBrushColor(dc, colour(rgb));
        FillRect(dc, rect, HBRUSH(GetStockObject(DC_BRUSH).0));
    }
}

struct State {
    parent: HWND,
    panel: Cell<HWND>,
    seek: Cell<HWND>,
    volume: Cell<HWND>,
    time: Cell<HWND>,
    notice: Cell<HWND>,
    epoch: Cell<u64>,
    active: Cell<bool>,
    visible: Cell<bool>,
    keyboard: Cell<bool>,
    paused: Cell<bool>,
    muted: Cell<bool>,
    level: Cell<f64>,
    duration: Cell<f64>,
    fullscreen: Cell<bool>,
    dpi: Cell<f32>,
    dragging: Cell<bool>,
    scrubbing: Cell<bool>,
    awaiting_seek: Cell<bool>,
    updating: Cell<bool>,
    notice_visible: Cell<bool>,
    last_activity: Cell<Instant>,
    clock: Cell<(u64, u64)>,
}
impl State {
    fn show(&self) -> bool {
        if !self.active.get() || self.visible.replace(true) {
            return false;
        }
        unsafe {
            let _ = ShowWindow(self.panel.get(), SW_SHOWNOACTIVATE);
        }
        true
    }
    fn activity(&self, keyboard: bool) -> bool {
        if !self.active.get() {
            return false;
        }
        self.keyboard.set(keyboard);
        self.last_activity.set(Instant::now());
        let changed = self.show();
        if changed {
            self.post(ACTIVITY, 0);
        }
        changed
    }
    fn post(&self, message: u32, value: usize) {
        if self.active.get() {
            unsafe {
                let _ = PostMessageW(
                    Some(self.parent),
                    message,
                    WPARAM(value),
                    LPARAM(self.epoch.get() as isize),
                );
            }
        }
    }
    fn clock(&self, position: f64) {
        let times = (
            position.max(0.0) as u64,
            self.duration.get().max(0.0) as u64,
        );
        if self.clock.replace(times) == times {
            return;
        }
        let text = time_readout(times.0, times.1);
        unsafe {
            let _ = SetWindowTextW(self.time.get(), PCWSTR(text.as_ptr()));
        }
    }
    fn scroll(&self, source: HWND, code: u32) {
        if !self.active.get() {
            return;
        }
        self.activity(self.keyboard.get());
        let position = unsafe { SendMessageW(source, TBM_GETPOS, None, None).0 as i32 };
        if source == self.seek.get() {
            if code == TB_THUMBTRACK {
                self.scrubbing.set(true);
                self.clock(f64::from(position) / f64::from(SEEK_MAX) * self.duration.get());
            } else if code != TB_ENDTRACK || self.scrubbing.replace(false) {
                self.scrubbing.set(false);
                self.awaiting_seek.set(true);
                self.post(SEEK_TO, position.clamp(0, SEEK_MAX) as usize);
            }
        } else if source == self.volume.get() {
            self.post(SET_VOLUME, position.clamp(0, 100) as usize);
        }
    }
    fn set_position(&self, control: HWND, value: i32) {
        self.updating.set(true);
        unsafe {
            SendMessageW(
                control,
                TBM_SETPOS,
                Some(WPARAM(1)),
                Some(LPARAM(value as isize)),
            );
        }
        self.updating.set(false);
    }
}

pub(crate) struct PlayerUi {
    hwnd: HWND,
    state: Box<State>,
    accessibility: IAccPropServices,
    buttons: [HWND; 4],
    hdr: HWND,
    fullscreen: HWND,
    return_after: [HWND; 2],
    viewport: RECT,
    last_update: Option<Instant>,
    notice_text: Vec<u16>,
}
impl PlayerUi {
    pub(crate) fn new(parent: HWND, hdr: HWND, fullscreen: HWND, font: HFONT) -> Result<Self> {
        static REGISTERED: OnceLock<Result<()>> = OnceLock::new();
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_BAR_CLASSES,
            })
            .ok()?;
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            REGISTERED
                .get_or_init(|| {
                    if RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(panel_proc),
                        hInstance: instance,
                        lpszClassName: w!("Foto.Player.Controls"),
                        ..Default::default()
                    }) == 0
                    {
                        Err(windows::core::Error::from_thread())
                    } else {
                        Ok(())
                    }
                })
                .clone()?;
            let accessibility: IAccPropServices =
                CoCreateInstance(&CAccPropServices, None, CLSCTX_INPROC_SERVER)?;
            let return_after = [
                GetWindow(hdr, GW_HWNDPREV)?,
                GetWindow(fullscreen, GW_HWNDPREV)?,
            ];
            let state = Box::new(State {
                parent,
                panel: Cell::new(HWND::default()),
                seek: Cell::new(HWND::default()),
                volume: Cell::new(HWND::default()),
                time: Cell::new(HWND::default()),
                notice: Cell::new(HWND::default()),
                epoch: Cell::new(0),
                active: Cell::new(false),
                visible: Cell::new(false),
                keyboard: Cell::new(false),
                paused: Cell::new(false),
                muted: Cell::new(false),
                level: Cell::new(1.0),
                duration: Cell::new(0.0),
                fullscreen: Cell::new(false),
                dpi: Cell::new(1.0),
                dragging: Cell::new(false),
                scrubbing: Cell::new(false),
                awaiting_seek: Cell::new(false),
                updating: Cell::new(false),
                notice_visible: Cell::new(false),
                last_activity: Cell::new(Instant::now()),
                clock: Cell::new((u64::MAX, u64::MAX)),
            });
            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                w!("Foto.Player.Controls"),
                w!("Video controls"),
                WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(instance),
                Some((&*state as *const State).cast()),
            )?;
            state.panel.set(hwnd);
            let mut ui = Self {
                hwnd,
                state,
                accessibility,
                buttons: [HWND::default(); 4],
                hdr,
                fullscreen,
                return_after,
                viewport: RECT::default(),
                last_update: None,
                notice_text: Vec::new(),
            };
            ui.state.seek.set(ui.control(
                w!("msctls_trackbar32"),
                w!("Seek"),
                SEEK,
                WS_TABSTOP | WINDOW_STYLE(TBS_NOTICKS),
                0,
            )?);
            for (index, (id, label)) in [
                (PLAY_PAUSE, w!("Pause")),
                (SEEK_BACK, w!("Back 10 seconds")),
                (SEEK_FORWARD, w!("Ahead 10 seconds")),
                (MUTE, w!("Mute")),
            ]
            .into_iter()
            .enumerate()
            {
                ui.buttons[index] = ui.control(
                    w!("BUTTON"),
                    label,
                    id,
                    WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                )?;
            }
            ui.state.volume.set(ui.control(
                w!("msctls_trackbar32"),
                w!("Volume"),
                VOLUME,
                WS_TABSTOP | WINDOW_STYLE(TBS_NOTICKS),
                0,
            )?);
            ui.state.time.set(ui.control(
                w!("STATIC"),
                w!("0:00 / 0:00"),
                TIME,
                WINDOW_STYLE(SS_LEFT.0 | SS_CENTERIMAGE.0),
                0,
            )?);
            ui.state.notice.set(ui.control(
                w!("STATIC"),
                w!(""),
                NOTICE,
                WINDOW_STYLE(SS_LEFT.0 | SS_CENTERIMAGE.0),
                0,
            )?);
            for (slider, maximum, step) in [
                (ui.state.seek.get(), SEEK_MAX, 1),
                (ui.state.volume.get(), 100, 5),
            ] {
                SendMessageW(
                    slider,
                    TBM_SETRANGEMAX,
                    Some(WPARAM(1)),
                    Some(LPARAM(maximum as isize)),
                );
                SendMessageW(slider, TBM_SETLINESIZE, None, Some(LPARAM(step)));
                SendMessageW(slider, TBM_SETPAGESIZE, None, Some(LPARAM(10)));
                SetWindowSubclass(
                    slider,
                    Some(slider_proc),
                    1,
                    &*ui.state as *const State as usize,
                )
                .ok()?;
            }
            for (slider, name) in [
                (ui.state.seek.get(), w!("Seek")),
                (ui.state.volume.get(), w!("Volume")),
            ] {
                ui.accessibility.SetHwndPropStr(
                    slider,
                    OBJID_CLIENT.0 as u32,
                    0,
                    PROPID_ACC_NAME,
                    name,
                )?;
            }
            for button in ui.buttons.into_iter().chain([hdr, fullscreen]) {
                SetWindowSubclass(
                    button,
                    Some(button_proc),
                    1,
                    &*ui.state as *const State as usize,
                )
                .ok()?;
            }
            ui.set_font(font);
            Ok(ui)
        }
    }
    unsafe fn control(
        &self,
        class: PCWSTR,
        label: PCWSTR,
        id: u16,
        style: WINDOW_STYLE,
        ex: u32,
    ) -> Result<HWND> {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(ex),
                class,
                label,
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                1,
                1,
                Some(self.hwnd),
                Some(HMENU(id as usize as *mut _)),
                None,
                None,
            )
        }
    }
    pub(crate) fn set_font(&self, font: HFONT) {
        unsafe {
            for child in self
                .buttons
                .into_iter()
                .chain([self.state.time.get(), self.state.notice.get()])
            {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
    }
    pub(crate) fn reset(&mut self, epoch: u64) {
        self.state.dragging.set(false);
        self.state.scrubbing.set(false);
        self.state.awaiting_seek.set(false);
        unsafe {
            let capture = GetCapture();
            if capture == self.state.seek.get() || capture == self.state.volume.get() {
                let _ = ReleaseCapture();
            }
        }
        self.state.epoch.set(epoch);
        self.state.duration.set(0.0);
        self.state.clock.set((u64::MAX, u64::MAX));
        self.last_update = None;
        self.state.last_activity.set(Instant::now());
    }
    pub(crate) fn deactivate(&self) {
        if !self.state.active.replace(false) {
            return;
        }
        self.state.dragging.set(false);
        self.state.scrubbing.set(false);
        self.state.awaiting_seek.set(false);
        self.state.visible.set(false);
        unsafe {
            let capture = GetCapture();
            if capture == self.state.seek.get() || capture == self.state.volume.get() {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            for (button, after) in [
                (self.hdr, self.return_after[0]),
                (self.fullscreen, self.return_after[1]),
            ] {
                if GetParent(button).ok() == Some(self.hwnd) {
                    let _ = SetParent(button, Some(self.state.parent));
                    let _ = SetWindowPos(
                        button,
                        Some(after),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            let _ = SetWindowTextW(self.fullscreen, w!("Full screen"));
            let _ = InvalidateRect(Some(self.hdr), None, false);
        }
    }
    pub(crate) fn layout(&mut self, viewport: RECT, dpi: f32, fullscreen: bool) -> Result<()> {
        self.viewport = viewport;
        self.state.dpi.set(dpi);
        self.state.fullscreen.set(fullscreen);
        self.state.active.set(true);
        unsafe {
            for (button, after) in [
                (self.hdr, self.state.volume.get()),
                (self.fullscreen, self.hdr),
            ] {
                if GetParent(button)? != self.hwnd {
                    SetParent(button, Some(self.hwnd))?;
                    SetWindowPos(
                        button,
                        Some(after),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )?;
                }
                let _ = ShowWindow(button, SW_SHOWNOACTIVATE);
            }
            let _ = SetWindowTextW(
                self.fullscreen,
                if fullscreen {
                    w!("Exit full screen")
                } else {
                    w!("Full screen")
                },
            );
            let px = |value: f32| (value * dpi).round() as i32;
            let width = (viewport.right - viewport.left).max(1);
            let notice = if self.state.notice_visible.get() {
                px(26.0)
            } else {
                0
            };
            let height = px(76.0) + notice;
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOP),
                viewport.left,
                (viewport.bottom - height).max(viewport.top),
                width,
                height,
                SWP_NOACTIVATE,
            )?;
            let place = |child, x, y, w, h| {
                SetWindowPos(child, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)
            };
            place(
                self.state.notice.get(),
                px(16.0),
                0,
                (width - px(32.0)).max(1),
                notice.max(1),
            )?;
            let _ = ShowWindow(
                self.state.notice.get(),
                if notice > 0 {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_HIDE
                },
            );
            place(
                self.state.seek.get(),
                px(8.0),
                notice,
                (width - px(16.0)).max(1),
                px(28.0),
            )?;
            let y = notice + px(30.0);
            let mut x = px(10.0);
            for button in self.buttons {
                place(button, x, y, px(42.0), px(36.0))?;
                x += px(44.0);
            }
            place(self.state.volume.get(), x, y + px(3.0), px(76.0), px(30.0))?;
            x += px(90.0);
            let right = width - px(124.0);
            place(
                self.state.time.get(),
                x,
                y,
                (right - x - px(12.0)).max(1),
                px(36.0),
            )?;
            place(self.hdr, right, y + px(3.0), px(64.0), px(30.0))?;
            place(self.fullscreen, width - px(52.0), y, px(42.0), px(36.0))?;
            self.state.show();
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        Ok(())
    }
    pub(crate) fn set_notice(&mut self, notice: Option<&str>) {
        let enabled = notice.is_some_and(|text| !text.is_empty());
        if let Some(text) = notice
            && !text
                .encode_utf16()
                .chain(Some(0))
                .eq(self.notice_text.iter().copied())
        {
            self.notice_text.clear();
            self.notice_text.extend(text.encode_utf16().chain(Some(0)));
            unsafe {
                let _ = SetWindowTextW(self.state.notice.get(), PCWSTR(self.notice_text.as_ptr()));
            }
        }
        if self.state.notice_visible.replace(enabled) != enabled {
            let _ = self.layout(
                self.viewport,
                self.state.dpi.get(),
                self.state.fullscreen.get(),
            );
        }
        if enabled {
            self.state.show();
        }
    }
    pub(crate) fn activity(&self, keyboard: bool) -> bool {
        if !keyboard && !self.state.dragging.get() {
            unsafe {
                if IsChild(self.hwnd, GetFocus()).as_bool() {
                    let _ = SetFocus(Some(self.state.parent));
                }
            }
        }
        self.state.activity(keyboard)
    }
    pub(crate) fn wake(&self) {
        self.state.activity(self.state.keyboard.get());
    }
    pub(crate) fn visible(&self) -> bool {
        self.state.visible.get()
    }
    pub(crate) fn is_button(&self, hwnd: HWND) -> bool {
        self.buttons.contains(&hwnd)
    }
    pub(crate) fn handles_key(&self, hwnd: HWND, key: u32) -> bool {
        let horizontal = matches!(key, 0x25 | 0x27 | 0x24 | 0x23 | 0x21 | 0x22);
        (hwnd == self.state.seek.get() && horizontal)
            || (hwnd == self.state.volume.get() && (horizontal || matches!(key, 0x26 | 0x28)))
    }
    pub(crate) fn acknowledge_seek(&self) {
        self.state.awaiting_seek.set(false);
    }
    pub(crate) fn due(&self, force: bool) -> bool {
        force
            || (self.visible()
                && self
                    .last_update
                    .is_none_or(|time| time.elapsed() >= Duration::from_millis(250)))
    }
    pub(crate) fn update(
        &mut self,
        timeline: Option<(f64, f64)>,
        paused: bool,
        muted: bool,
        volume: f64,
        seeking: bool,
    ) {
        self.last_update = Some(Instant::now());
        unsafe {
            if self.state.paused.replace(paused) != paused {
                let _ = SetWindowTextW(
                    self.buttons[0],
                    if paused { w!("Play") } else { w!("Pause") },
                );
                let _ = InvalidateRect(Some(self.buttons[0]), None, false);
            }
            let sound_changed =
                self.state.muted.replace(muted) != muted || self.state.level.get() != volume;
            self.state.level.set(volume);
            if sound_changed {
                let _ = SetWindowTextW(
                    self.buttons[3],
                    if muted { w!("Unmute") } else { w!("Mute") },
                );
                let _ = InvalidateRect(Some(self.buttons[3]), None, false);
            }
            let ready = timeline.is_some();
            for control in [
                self.state.seek.get(),
                self.buttons[0],
                self.buttons[1],
                self.buttons[2],
            ] {
                if IsWindowEnabled(control).as_bool() != ready {
                    let _ = EnableWindow(control, ready);
                }
            }
            if !self.state.dragging.get() {
                let level = (volume * 100.0).round() as i32;
                if SendMessageW(self.state.volume.get(), TBM_GETPOS, None, None).0 as i32 != level {
                    self.state.set_position(self.state.volume.get(), level);
                }
            }
            if let Some((position, duration)) = timeline {
                if self.state.duration.replace(duration) != duration {
                    let step = (5.0 / duration * f64::from(SEEK_MAX))
                        .round()
                        .clamp(1.0, f64::from(SEEK_MAX)) as isize;
                    SendMessageW(
                        self.state.seek.get(),
                        TBM_SETLINESIZE,
                        None,
                        Some(LPARAM(step)),
                    );
                    SendMessageW(
                        self.state.seek.get(),
                        TBM_SETPAGESIZE,
                        None,
                        Some(LPARAM((step * 2).min(SEEK_MAX as isize))),
                    );
                }
                if !self.state.scrubbing.get() && !self.state.awaiting_seek.get() && !seeking {
                    let value = (position / duration * f64::from(SEEK_MAX)).round() as i32;
                    if SendMessageW(self.state.seek.get(), TBM_GETPOS, None, None).0 as i32 != value
                    {
                        self.state.set_position(self.state.seek.get(), value);
                    }
                    self.state.clock(position);
                }
            } else {
                self.state.duration.set(0.0);
                self.state.clock(0.0);
            }
            if paused || !ready {
                self.state.show();
            }
            if !paused
                && ready
                && !self.state.notice_visible.get()
                && !self.state.dragging.get()
                && self.state.last_activity.get().elapsed() >= Duration::from_secs(3)
            {
                let focus = GetFocus();
                let keyboard_focus =
                    self.state.keyboard.get() && IsChild(self.hwnd, focus).as_bool();
                let mut cursor = POINT::default();
                let mut rect = RECT::default();
                let hovered = GetCursorPos(&mut cursor).is_ok()
                    && GetWindowRect(self.hwnd, &mut rect).is_ok()
                    && cursor.x >= rect.left
                    && cursor.x < rect.right
                    && cursor.y >= rect.top
                    && cursor.y < rect.bottom;
                if !keyboard_focus && !hovered {
                    if IsChild(self.hwnd, focus).as_bool() {
                        let _ = SetFocus(Some(self.state.parent));
                    }
                    self.state.visible.set(false);
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    if self.state.fullscreen.get() && GetForegroundWindow() == self.state.parent {
                        SetCursor(None);
                    }
                }
            }
        }
    }
}
impl Drop for PlayerUi {
    fn drop(&mut self) {
        self.deactivate();
        unsafe {
            for slider in [self.state.seek.get(), self.state.volume.get()] {
                let _ = self.accessibility.ClearHwndProps(
                    slider,
                    OBJID_CLIENT.0 as u32,
                    0,
                    &[PROPID_ACC_NAME],
                );
            }
            for button in [self.hdr, self.fullscreen] {
                let _ = RemoveWindowSubclass(button, Some(button_proc), 1);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn panel_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            return LRESULT(1);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wp, lp);
        }
        let state = &*pointer;
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                fill(dc, &rect, BACKGROUND);
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            }
            WM_CTLCOLORBTN | WM_CTLCOLORSTATIC => {
                let dc = HDC(wp.0 as *mut _);
                let rgb = if GetDlgCtrlID(HWND(lp.0 as *mut _)) == NOTICE as i32 {
                    0xffd166
                } else {
                    FOREGROUND
                };
                SetTextColor(dc, colour(rgb));
                SetBkColor(dc, colour(BACKGROUND));
                SetDCBrushColor(dc, colour(BACKGROUND));
                return LRESULT(GetStockObject(DC_BRUSH).0 as isize);
            }
            WM_DRAWITEM if lp.0 != 0 => {
                draw_button(&*(lp.0 as *const DRAWITEMSTRUCT), state);
                return LRESULT(1);
            }
            WM_NOTIFY if lp.0 != 0 => {
                let header = &*(lp.0 as *const NMHDR);
                if header.code == NM_CUSTOMDRAW {
                    return draw_slider(&*(lp.0 as *const NMCUSTOMDRAW));
                }
            }
            WM_HSCROLL => {
                state.scroll(HWND(lp.0 as *mut _), (wp.0 & 0xffff) as u32);
                return LRESULT(0);
            }
            WM_COMMAND => {
                state.activity(state.keyboard.get());
                let _ = PostMessageW(Some(state.parent), WM_COMMAND, wp, lp);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                state.activity(false);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wp, lp)
    }
}

unsafe fn slider_position(hwnd: HWND, x: i32, state: &State) {
    unsafe {
        let mut rect = RECT::default();
        SendMessageW(
            hwnd,
            TBM_GETCHANNELRECT,
            None,
            Some(LPARAM((&mut rect as *mut RECT) as isize)),
        );
        let maximum = if hwnd == state.seek.get() {
            SEEK_MAX
        } else {
            100
        };
        let width = (rect.right - rect.left).max(1);
        let value =
            i64::from((x - rect.left).clamp(0, width)) * i64::from(maximum) / i64::from(width);
        state.set_position(hwnd, value as i32);
    }
}
unsafe extern "system" fn slider_proc(
    hwnd: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        let state = &*(data as *const State);
        match message {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                state.activity(false);
                let _ = SetFocus(Some(hwnd));
                SetCapture(hwnd);
                state.dragging.set(true);
                slider_position(hwnd, lp.0 as i16 as i32, state);
                state.scroll(hwnd, TB_THUMBTRACK);
                return LRESULT(0);
            }
            WM_MOUSEMOVE if GetCapture() == hwnd => {
                slider_position(hwnd, lp.0 as i16 as i32, state);
                state.scroll(hwnd, TB_THUMBTRACK);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                state.activity(false);
            }
            WM_LBUTTONUP if state.dragging.replace(false) => {
                slider_position(hwnd, lp.0 as i16 as i32, state);
                let _ = ReleaseCapture();
                state.scroll(hwnd, TB_ENDTRACK);
                return LRESULT(0);
            }
            WM_CAPTURECHANGED if state.dragging.replace(false) => {
                state.scroll(hwnd, TB_ENDTRACK);
            }
            TBM_SETPOS if !state.updating.get() => {
                let result = DefSubclassProc(hwnd, message, wp, lp);
                state.scroll(hwnd, TB_THUMBPOSITION);
                return result;
            }
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(hwnd, Some(slider_proc), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wp, lp)
    }
}
unsafe extern "system" fn button_proc(
    hwnd: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        let state = &*(data as *const State);
        if state.active.get() && GetDlgCtrlID(hwnd) == HDR as i32 {
            if message == WM_PAINT {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                draw_hdr(hwnd, dc);
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            }
            if message == WM_PRINTCLIENT {
                draw_hdr(hwnd, HDC(wp.0 as *mut _));
                return LRESULT(0);
            }
        }
        if matches!(message, WM_MOUSEMOVE | WM_LBUTTONDOWN) {
            state.activity(false);
        }
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(button_proc), id);
        }
        DefSubclassProc(hwnd, message, wp, lp)
    }
}

unsafe fn draw_slider(draw: &NMCUSTOMDRAW) -> LRESULT {
    if draw.dwDrawStage != CDDS_PREPAINT {
        return LRESULT(CDRF_DODEFAULT as isize);
    }
    unsafe {
        let hwnd = draw.hdr.hwndFrom;
        let dc = draw.hdc;
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        fill(dc, &client, BACKGROUND);
        // Own the paint pass, not the native input or accessibility behaviour.
        let mut channel = RECT::default();
        SendMessageW(
            hwnd,
            TBM_GETCHANNELRECT,
            None,
            Some(LPARAM((&mut channel as *mut RECT) as isize)),
        );
        let middle = (channel.top + channel.bottom) / 2;
        channel.top = middle - 2;
        channel.bottom = middle + 2;
        fill(dc, &channel, 0x555555);
        let position = SendMessageW(hwnd, TBM_GETPOS, None, None).0 as i64;
        let maximum = SendMessageW(hwnd, TBM_GETRANGEMAX, None, None).0.max(1) as i64;
        let accent = if !IsWindowEnabled(hwnd).as_bool() {
            0x555555
        } else if draw.hdr.idFrom == SEEK as usize {
            ACCENT
        } else {
            FOREGROUND
        };
        channel.right =
            channel.left + ((i64::from(channel.right - channel.left) * position) / maximum) as i32;
        fill(dc, &channel, accent);
        let mut thumb = RECT::default();
        SendMessageW(
            hwnd,
            TBM_GETTHUMBRECT,
            None,
            Some(LPARAM((&mut thumb as *mut RECT) as isize)),
        );
        let radius = ((thumb.bottom - thumb.top) / 4).max(4);
        let (x, y) = (
            (thumb.left + thumb.right) / 2,
            (thumb.top + thumb.bottom) / 2,
        );
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let old_brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        SetDCBrushColor(dc, colour(accent));
        let _ = Ellipse(dc, x - radius, y - radius, x + radius, y + radius);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        if GetFocus() == hwnd {
            let _ = DrawFocusRect(dc, &client);
        }
        LRESULT(CDRF_SKIPDEFAULT as isize)
    }
}
unsafe fn draw_button(draw: &DRAWITEMSTRUCT, state: &State) {
    unsafe {
        let dc = draw.hDC;
        let rect = draw.rcItem;
        fill(
            dc,
            &rect,
            if draw.itemState.0 & ODS_SELECTED.0 != 0 {
                0x303030
            } else {
                BACKGROUND
            },
        );
        let rgb = if draw.itemState.0 & ODS_DISABLED.0 != 0 {
            0x666666
        } else {
            FOREGROUND
        };
        let scale = state.dpi.get();
        let left = (rect.left + rect.right) / 2 - (12.0 * scale).round() as i32;
        let top = (rect.top + rect.bottom) / 2 - (12.0 * scale).round() as i32;
        let point = |x: f32, y: f32| POINT {
            x: left + (x * scale).round() as i32,
            y: top + (y * scale).round() as i32,
        };
        let box_rect = |x: f32, y: f32, w: f32, h: f32| {
            let a = point(x, y);
            let b = point(x + w, y + h);
            RECT {
                left: a.x,
                top: a.y,
                right: b.x,
                bottom: b.y,
            }
        };
        let old_brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let old_pen = SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, colour(rgb));
        SetDCPenColor(dc, colour(rgb));
        match draw.CtlID as u16 {
            PLAY_PAUSE if state.paused.get() => {
                let _ = Polygon(dc, &[point(8.0, 4.0), point(8.0, 20.0), point(21.0, 12.0)]);
            }
            PLAY_PAUSE => {
                fill(dc, &box_rect(6.0, 5.0, 4.0, 14.0), rgb);
                fill(dc, &box_rect(14.0, 5.0, 4.0, 14.0), rgb);
            }
            SEEK_BACK | SEEK_FORWARD => {
                SetTextColor(dc, colour(rgb));
                SetBkMode(dc, TRANSPARENT);
                let mut label = if draw.CtlID as u16 == SEEK_BACK {
                    [45u16, 49, 48]
                } else {
                    [43u16, 49, 48]
                };
                let mut text_rect = rect;
                let _ = DrawTextW(
                    dc,
                    &mut label,
                    &mut text_rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            MUTE => {
                let _ = Polygon(
                    dc,
                    &[
                        point(3.0, 9.0),
                        point(7.0, 9.0),
                        point(12.0, 4.0),
                        point(12.0, 20.0),
                        point(7.0, 15.0),
                        point(3.0, 15.0),
                    ],
                );
                if state.muted.get() || state.level.get() == 0.0 {
                    let a = point(16.0, 8.0);
                    let b = point(23.0, 16.0);
                    let _ = MoveToEx(dc, a.x, a.y, None);
                    let _ = LineTo(dc, b.x, b.y);
                    let _ = MoveToEx(dc, a.x, b.y, None);
                    let _ = LineTo(dc, b.x, a.y);
                } else {
                    let _ = Polyline(
                        dc,
                        &[point(16.0, 8.0), point(19.0, 12.0), point(16.0, 16.0)],
                    );
                    if state.level.get() > 0.5 {
                        let _ = Polyline(
                            dc,
                            &[point(19.0, 5.0), point(23.0, 12.0), point(19.0, 19.0)],
                        );
                    }
                }
            }
            FULLSCREEN => {
                for (x, y, sx, sy) in [
                    (3.0, 3.0, 1.0, 1.0),
                    (21.0, 3.0, -1.0, 1.0),
                    (3.0, 21.0, 1.0, -1.0),
                    (21.0, 21.0, -1.0, -1.0),
                ] {
                    let (x, y) = if state.fullscreen.get() {
                        (x + sx * 5.0, y + sy * 5.0)
                    } else {
                        (x, y)
                    };
                    let direction = if state.fullscreen.get() { -1.0 } else { 1.0 };
                    let _ = Polyline(
                        dc,
                        &[
                            point(x + sx * direction * 6.0, y),
                            point(x, y),
                            point(x, y + sy * direction * 6.0),
                        ],
                    );
                }
            }
            _ => {}
        }
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        if draw.itemState.0 & ODS_FOCUS.0 != 0 && draw.itemState.0 & ODS_NOFOCUSRECT.0 == 0 {
            let _ = DrawFocusRect(dc, &rect);
        }
    }
}
unsafe fn draw_hdr(hwnd: HWND, dc: HDC) {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        fill(dc, &rect, BACKGROUND);
        let on = SendMessageW(hwnd, BM_GETCHECK, None, None).0 == 1;
        let old_brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let old_pen = SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, colour(if on { ACCENT } else { 0x252525 }));
        SetDCPenColor(dc, colour(if on { ACCENT } else { 0x555555 }));
        let inset = ((rect.bottom - rect.top) / 10).max(2);
        let _ = RoundRect(
            dc,
            rect.left + inset,
            rect.top + inset,
            rect.right - inset,
            rect.bottom - inset,
            inset * 3,
            inset * 3,
        );
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
        let old_font = SelectObject(dc, HGDIOBJ(font.0 as *mut _));
        SetTextColor(
            dc,
            colour(if IsWindowEnabled(hwnd).as_bool() {
                FOREGROUND
            } else {
                0x666666
            }),
        );
        SetBkMode(dc, TRANSPARENT);
        let mut text = [72u16, 68, 82];
        let _ = DrawTextW(
            dc,
            &mut text,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(dc, old_font);
        if GetFocus() == hwnd {
            let _ = DrawFocusRect(dc, &rect);
        }
    }
}

fn time_readout(position: u64, duration: u64) -> [u16; 48] {
    fn number(mut value: u64, minimum: usize, output: &mut [u16], used: &mut usize) {
        let mut digits = [0u16; 20];
        let mut length = 0;
        loop {
            digits[length] = 48 + (value % 10) as u16;
            length += 1;
            value /= 10;
            if value == 0 && length >= minimum {
                break;
            }
        }
        for digit in digits[..length].iter().rev() {
            output[*used] = *digit;
            *used += 1;
        }
    }
    fn clock(seconds: u64, output: &mut [u16], used: &mut usize) {
        let hours = seconds / 3600;
        if hours > 0 {
            number(hours, 1, output, used);
            output[*used] = 58;
            *used += 1;
        }
        number(
            seconds / 60 % 60,
            if hours > 0 { 2 } else { 1 },
            output,
            used,
        );
        output[*used] = 58;
        *used += 1;
        number(seconds % 60, 2, output, used);
    }
    let mut text = [0; 48];
    let mut used = 0;
    clock(position, &mut text, &mut used);
    text[used..used + 3].copy_from_slice(&[32, 47, 32]);
    used += 3;
    clock(duration, &mut text, &mut used);
    text
}

#[cfg(test)]
mod tests {
    #[test]
    fn readout_preserves_minute_boundaries_and_long_video_hours() {
        for (position, duration, expected) in [
            (59, 60, "0:59 / 1:00"),
            (3599, 3600, "59:59 / 1:00:00"),
            (3601, 360000, "1:00:01 / 100:00:00"),
        ] {
            let text = super::time_readout(position, duration);
            let end = text.iter().position(|&c| c == 0).unwrap();
            assert_eq!(String::from_utf16(&text[..end]).unwrap(), expected);
        }
        let text = super::time_readout(u64::MAX, u64::MAX);
        assert_eq!(
            text[47], 0,
            "The largest finite clock still fits the native label buffer"
        );
    }
}
