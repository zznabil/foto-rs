// SPDX-License-Identifier: GPL-3.0-or-later
//! Native UI Automation oracle; avoids the host's failing managed proxy registration.
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::*,
    },
    core::{Error, Result},
};

fn inspect(hwnd: HWND, invoke_fit: bool) -> Result<()> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let root = automation.ElementFromHandle(hwnd)?;
        let walker = automation.ControlViewWalker()?;
        let mut element = walker.GetFirstChildElement(&root).ok();
        let expected = [
            (100, "Open"),
            (101, "Previous"),
            (102, "Next"),
            (103, "Fit"),
            (104, "100%"),
            (105, "Rotate right"),
            (106, "Full screen"),
            (107, "Help"),
            (132, "Rotate left"),
            (146, "HDR"),
        ];
        let mut found = 0usize;
        while let Some(current) = element {
            let id = current
                .CurrentAutomationId()?
                .to_string()
                .parse::<usize>()
                .unwrap_or(0);
            if let Some(index) = expected.iter().position(|(expected, _)| *expected == id) {
                let name = current.CurrentName()?.to_string();
                let kind = current.CurrentControlType()?;
                println!("CONTROL {id} {name} type={}", kind.0);
                let expected_kind = if id == 146 {
                    UIA_CheckBoxControlTypeId
                } else {
                    UIA_ButtonControlTypeId
                };
                if name != expected[index].1 || kind != expected_kind {
                    return Err(Error::new(
                        E_FAIL,
                        format!("Unexpected UIA name or role for control {id}: {name}"),
                    ));
                }
                if id == 146 {
                    let toggle: IUIAutomationTogglePattern =
                        current.GetCurrentPatternAs(UIA_TogglePatternId)?;
                    toggle.CurrentToggleState()?;
                } else {
                    let invoke: IUIAutomationInvokePattern =
                        current.GetCurrentPatternAs(UIA_InvokePatternId)?;
                    if id == 103 && invoke_fit {
                        invoke.Invoke()?;
                    }
                }
                if current.CurrentIsEnabled()?.as_bool()
                    && !current.CurrentIsKeyboardFocusable()?.as_bool()
                {
                    return Err(Error::new(
                        E_FAIL,
                        "Enabled button cannot receive keyboard focus",
                    ));
                }
                found |= 1 << index;
            }
            element = walker.GetNextSiblingElement(&current).ok();
        }
        if found != (1 << expected.len()) - 1 {
            return Err(Error::new(
                E_FAIL,
                "Not all named photo controls were exposed",
            ));
        }
        println!("FOTO_UIA_PASS");
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let handle = arguments
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| Error::new(E_FAIL, "Use: uia_probe WINDOW_HANDLE [--invoke-fit]"))?;
    let invoke_fit = arguments.next().as_deref() == Some("--invoke-fit");
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = inspect(HWND(handle as *mut _), invoke_fit);
        CoUninitialize();
        result
    }
}
