// SPDX-License-Identifier: GPL-3.0-or-later
#![windows_subsystem = "windows"]

mod app;
mod automation;
mod decode;
mod formats;
mod graphics;
mod hdr;
mod loader;
mod photo_ui;
mod player_ui;
mod svg;
mod video;
mod view;
mod webp;

fn main() {
    if let Err(error) = app::run() {
        let text: Vec<u16> = format!("Foto could not start.\n\n{error}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
                None,
                windows::core::PCWSTR(text.as_ptr()),
                windows::core::w!("Foto"),
                windows::Win32::UI::WindowsAndMessaging::MB_OK
                    | windows::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}
