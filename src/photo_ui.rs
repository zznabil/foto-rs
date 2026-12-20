// SPDX-License-Identifier: GPL-3.0-or-later
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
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
