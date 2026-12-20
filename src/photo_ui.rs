// SPDX-License-Identifier: GPL-3.0-or-later
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{
                DRAWITEMSTRUCT, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
                ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, TOOLTIPS_CLASSW, TTF_IDISHWND, TTF_SUBCLASS,
                TTM_ACTIVATE, TTM_ADDTOOLW, TTS_ALWAYSTIP, TTTOOLINFOW, WM_MOUSELEAVE,
            },
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, PWSTR, Result, w},
};

pub(crate) const PREVIOUS: u16 = 101;
pub(crate) const NEXT: u16 = 102;

pub(crate) fn create(parent: HWND) -> Result<[(u16, HWND); 2]> {
    let create = |id, label| unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("BUTTON"),
            label,
            WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
            0,
            0,
            0,
            0,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
        .map(|window| (id, window))
    };
    Ok([create(PREVIOUS, w!("Previous"))?, create(NEXT, w!("Next"))?])
}

pub(crate) fn tooltips(
    owner: HWND,
    tools: impl IntoIterator<Item = (HWND, PCWSTR)>,
) -> Result<HWND> {
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_WIN95_CLASSES,
        })
        .ok()?;
        let window = CreateWindowExW(
            WS_EX_NOACTIVATE,
            TOOLTIPS_CLASSW,
            PCWSTR::null(),
            WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            Some(owner),
            None,
            None,
            None,
        )?;
        for (button, text) in tools {
            let info = TTTOOLINFOW {
                // Version 5 common controls expect the v2 TOOLINFO ABI, without lpReserved.
                cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
                uFlags: TTF_IDISHWND | TTF_SUBCLASS,
                hwnd: owner,
                uId: button.0 as usize,
                // The control keeps this pointer. Every tool supplies a static wide literal.
                lpszText: PWSTR(text.0.cast_mut()),
                ..Default::default()
            };
            let added = SendMessageW(
                window,
                TTM_ADDTOOLW,
                None,
                Some(LPARAM((&raw const info) as isize)),
            );
            let error = if added.0 == 0 {
                "Cannot register the photo tooltip"
            } else if !SetWindowSubclass(button, Some(hover_proc), 1, 0).as_bool() {
                "Cannot track photo button hover"
            } else {
                continue;
            };
            let _ = DestroyWindow(window);
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                error,
            ));
        }
        Ok(window)
    }
}

pub(crate) unsafe fn activate_tooltips(window: HWND, enabled: bool) {
    unsafe {
        SendMessageW(
            window,
            TTM_ACTIVATE,
            Some(WPARAM(usize::from(enabled))),
            None,
        );
    }
}

unsafe extern "system" fn hover_proc(
    window: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    tracked: usize,
) -> LRESULT {
    unsafe {
        if message == WM_MOUSEMOVE && tracked == 0 {
            let mut event = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: window,
                ..Default::default()
            };
            if TrackMouseEvent(&mut event).is_ok() {
                let _ = SetWindowSubclass(window, Some(hover_proc), id, 1);
                let _ = InvalidateRect(Some(window), None, false);
            }
        } else if message == WM_MOUSELEAVE {
            let _ = SetWindowSubclass(window, Some(hover_proc), id, 0);
            let _ = InvalidateRect(Some(window), None, false);
        }
        DefSubclassProc(window, message, w, l)
    }
}

pub(crate) fn hovered(window: HWND) -> bool {
    unsafe {
        let mut cursor = POINT::default();
        let mut rect = RECT::default();
        GetCursorPos(&mut cursor).is_ok()
            && GetWindowRect(window, &mut rect).is_ok()
            && PtInRect(&rect, cursor).as_bool()
            && WindowFromPoint(cursor) == window
    }
}

pub(crate) fn geometry(view: RECT, dpi: f32) -> [RECT; 2] {
    let desired = (44.0 * dpi).round() as i32;
    let w = (view.right - view.left).max(0);
    let h = (view.bottom - view.top).max(0);
    let button = desired.min(w / 2).min(h);
    let top = view.top + (h - button) / 2;
    [
        RECT {
            left: view.left,
            top,
            right: view.left + button,
            bottom: top + button,
        },
        RECT {
            left: view.right - button,
            top,
            right: view.right,
            bottom: top + button,
        },
    ]
}

pub(crate) fn layout(buttons: &[(u16, HWND)], view: RECT, dpi: f32, show: bool) {
    unsafe {
        for (&(_, window), rect) in buttons.iter().zip(geometry(view, dpi)) {
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if !show || width == 0 || height == 0 {
                let _ = ShowWindow(window, SW_HIDE);
                continue;
            }
            let mut old = RECT::default();
            let _ = GetClientRect(window, &mut old);
            let _ = SetWindowPos(
                window,
                Some(HWND_TOP),
                rect.left,
                rect.top,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            if old.right != width || old.bottom != height {
                let region = CreateEllipticRgn(0, 0, width, height);
                if !region.is_invalid() && SetWindowRgn(window, Some(region), true) == 0 {
                    let _ = DeleteObject(region.into());
                }
            }
        }
    }
}

pub(crate) fn draw(item: &DRAWITEMSTRUCT, photo: bool) {
    let rect = item.rcItem;
    let width = rect.right - rect.left;
    let x = rect.left + width / 2;
    let y = (rect.top + rect.bottom) / 2;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let background = if selected {
        0x68605c
    } else if photo && !disabled && hovered(item.hwndItem) {
        0x514a45
    } else {
        0x34302e
    };
    let foreground = if disabled { 0x818181 } else { 0xf9f9f9 };
    let direction = if item.CtlID == u32::from(PREVIOUS) {
        -1
    } else {
        1
    };
    let tip = width / 8;
    let points = [
        POINT {
            x: x - direction * tip,
            y: y - width / 6,
        },
        POINT {
            x: x + direction * tip,
            y,
        },
        POINT {
            x: x - direction * tip,
            y: y + width / 6,
        },
    ];
    unsafe {
        SetDCBrushColor(item.hDC, COLORREF(background));
        FillRect(item.hDC, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
        let pen = CreatePen(PS_SOLID, (width / 15).max(1), COLORREF(foreground));
        let previous = SelectObject(item.hDC, pen.into());
        let _ = Polyline(item.hDC, &points);
        SelectObject(item.hDC, previous);
        let _ = DeleteObject(pen.into());
        if focused && !disabled {
            let edge = (width / 5).max(1);
            let _ = DrawFocusRect(
                item.hDC,
                &RECT {
                    left: rect.left + edge,
                    top: rect.top + edge,
                    right: rect.right - edge,
                    bottom: rect.bottom - edge,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_wide_small_and_high_dpi_viewports() {
        for (width, height, dpi) in [
            (1100, 600, 1.0),
            (380, 500, 1.5),
            (90, 44, 2.0),
            (11, 30, 2.0),
            (0, 0, 1.0),
        ] {
            let view = RECT {
                left: 7,
                top: 116,
                right: 7 + width,
                bottom: 116 + height,
            };
            let [left, right] = geometry(view, dpi);
            assert_eq!((left.left, right.right), (view.left, view.right));
            assert!(left.right <= right.left && left.top >= view.top && left.bottom <= view.bottom);
            assert!(i32::abs(left.top + left.bottom - view.top - view.bottom) <= 1);
        }
    }
}
