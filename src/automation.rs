// SPDX-License-Identifier: GPL-3.0-or-later
//! An opt-in child-process transport. Only inherited pipe handles carry requests.
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    sync::mpsc::{self, Receiver, SyncSender},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP, WM_CLOSE},
};

pub(crate) const READY: u32 = WM_APP + 10;
const MAX_LINE: u64 = 64 * 1024;
const PROTOCOL: &str = "2025-06-18";

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Control,
    Mcp,
}

#[derive(Deserialize)]
pub(crate) struct Request {
    pub(crate) expected_generation: Option<u64>,
    #[serde(flatten)]
    pub(crate) action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub(crate) enum Action {
    Capabilities,
    State,
    Open { path: String },
    Navigate { target: Target },
    Zoom { scale: f32 },
    Pan { x: f32, y: f32 },
    Fit,
    Actual,
    Rotate { quarter_turns: i32 },
    Fullscreen { enabled: bool },
    Playback { paused: bool },
    Seek { seconds: f64 },
    Volume { level: f64 },
    Mute { enabled: bool },
    Hdr { enabled: bool },
    Exit,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    Previous,
    Next,
    First,
    Last,
    Index(usize),
}

pub(crate) const METHODS: &[&str] = &[
    "capabilities",
    "state",
    "open",
    "navigate",
    "zoom",
    "pan",
    "fit",
    "actual",
    "rotate",
    "fullscreen",
    "playback",
    "seek",
    "volume",
    "mute",
    "hdr",
    "exit",
];

pub(crate) type Reply = Result<Value, String>;
pub(crate) struct Command {
    pub(crate) request: Request,
    pub(crate) reply: SyncSender<Reply>,
}

pub(crate) fn start(hwnd: HWND, mode: Mode) -> Result<Receiver<Command>, String> {
    for standard in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE] {
        let handle = unsafe { GetStdHandle(standard) }.map_err(|e| e.to_string())?;
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Err("Foto automation requires inherited stdin and stdout pipes.".into());
        }
    }
    let window = hwnd.0 as usize;
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("foto-control".into())
        .spawn(move || {
            let hwnd = HWND(window as *mut _);
            let mut input = io::stdin().lock();
            let mut output = io::stdout().lock();
            let mut line = Vec::new();
            let response = |request: Request| -> (Reply, bool) {
                let exit = matches!(request.action, Action::Exit);
                let (reply, pending) = mpsc::sync_channel(1);
                let posted = send.send(Command { request, reply }).is_ok()
                    && unsafe { PostMessageW(Some(hwnd), READY, WPARAM(0), LPARAM(0)) }.is_ok();
                let reply = if posted {
                    pending
                        .recv()
                        .unwrap_or_else(|_| Err("Viewer closed.".into()))
                } else {
                    Err("Viewer closed.".into())
                };
                let exit = exit && reply.is_ok();
                (reply, exit)
            };
            loop {
                line.clear();
                let count = match (&mut input).take(MAX_LINE + 1).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                if count as u64 > MAX_LINE {
                    let _ = write_response(
                        &mut output,
                        match mode {
                            Mode::Control => {
                                json!({"ok": false, "error": "Request exceeds 64 KiB."})
                            }
                            Mode::Mcp => rpc_error(Value::Null, -32700, "Request exceeds 64 KiB."),
                        },
                    );
                    break;
                }
                let (result, exit) = match mode {
                    Mode::Control => {
                        let (result, exit) = match serde_json::from_slice::<Request>(&line) {
                            Ok(request) => response(request),
                            Err(e) => (Err(format!("Invalid request: {e}")), false),
                        };
                        (
                            Some(match result {
                                Ok(state) => json!({"ok": true, "result": state}),
                                Err(e) => json!({"ok": false, "error": e}),
                            }),
                            exit,
                        )
                    }
                    Mode::Mcp => mcp(&line, &response),
                };
                if let Some(result) = result
                    && write_response(&mut output, result).is_err()
                {
                    break;
                }
                if exit {
                    break;
                }
            }
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        })
        .map_err(|e| format!("Cannot start Foto controller: {e}"))?;
    Ok(receive)
}

fn write_response(output: &mut impl Write, response: Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, &response)?;
    output.write_all(b"\n")?;
    output.flush()
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn mcp(line: &[u8], response: &impl Fn(Request) -> (Reply, bool)) -> (Option<Value>, bool) {
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return (Some(rpc_error(Value::Null, -32700, "Invalid JSON.")), false);
    };
    let method = message["method"].as_str();
    let id = message.get("id");
    if message["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !id.is_number() && !id.is_string())
    {
        return (
            Some(rpc_error(Value::Null, -32600, "Invalid request.")),
            false,
        );
    }
    let Some(id) = id.cloned() else {
        return (None, false);
    };
    let params = &message["params"];
    let (result, exit) = match method.unwrap() {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, PROTOCOL | "2024-11-05" | "2025-03-26" | "2025-11-25"))
                .unwrap_or(PROTOCOL);
            (
                json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "foto", "version": env!("CARGO_PKG_VERSION")}}),
                false,
            )
        }
        "ping" => (json!({}), false),
        "tools/list" => (
            json!({"tools": [{"name": "foto", "description": "Control this local Foto window. Call capabilities for actions and state for an observable snapshot.", "inputSchema": {"type": "object", "properties": {"method": {"type": "string", "enum": METHODS}, "params": {"type": "object"}, "expected_generation": {"type": "integer", "minimum": 0}}, "required": ["method"], "additionalProperties": false}}]}),
            false,
        ),
        "tools/call" if params["name"] == "foto" => {
            let request = match serde_json::from_value(params["arguments"].clone()) {
                Ok(request) => request,
                Err(e) => {
                    return (
                        Some(rpc_error(
                            id,
                            -32602,
                            &format!("Invalid Foto arguments: {e}"),
                        )),
                        false,
                    );
                }
            };
            let (reply, exit) = response(request);
            let result = match reply {
                Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}]}),
                Err(error) => {
                    json!({"isError": true, "content": [{"type": "text", "text": error}]})
                }
            };
            (result, exit)
        }
        "tools/call" => return (Some(rpc_error(id, -32602, "Unknown Foto tool.")), false),
        _ => return (Some(rpc_error(id, -32601, "Method not found.")), false),
    };
    (
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
        exit,
    )
}
