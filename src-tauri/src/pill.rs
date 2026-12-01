//! The floating pill. It must never take focus, or the paste would land in
//! the pill instead of the app the user is typing in.
//! - macOS: `orderFrontRegardless`, so the app never activates
//! - Windows: `SW_SHOWNOACTIVATE` on a `focusable: false` (WS_EX_NOACTIVATE) window
//! - Linux: a `focusable: false` window (GTK accept-focus off). Wayland
//!   compositors may ignore its position and always-on-top.

use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalPosition, Manager};

const W: f64 = 340.0;
const H: f64 = 56.0;
const BOTTOM_MARGIN: f64 = 90.0;

#[derive(Clone, Serialize)]
pub struct PillState {
    pub state: &'static str,
    pub message: String,
}

pub fn set_state(app: &AppHandle, state: &'static str, message: impl Into<String>) {
    let _ = app.emit_to(
        "pill",
        "pill-state",
        PillState { state, message: message.into() },
    );
}

/// Live preview of the text transcribed so far (chunking mode).
pub fn set_text(app: &AppHandle, text: &str) {
    let _ = app.emit_to("pill", "pill-text", text);
}

pub fn show(app: &AppHandle) {
    let Some(win) = app.get_webview_window("pill") else { return };
    place(app, &win);
    let w = win.clone();
    let _ = app.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2::msg_send;
            use objc2::runtime::{AnyObject, Bool};
            if let Ok(ptr) = w.ns_window() {
                let ns = ptr as *mut AnyObject;
                // NSStatusWindowLevel, so it sits above normal and floating windows.
                let _: () = msg_send![ns, setLevel: 25isize];
                // canJoinAllSpaces | stationary | fullScreenAuxiliary
                let _: () = msg_send![ns, setCollectionBehavior: (1usize << 0) | (1usize << 4) | (1usize << 8)];
                let _: () = msg_send![ns, setIgnoresMouseEvents: Bool::YES];
                let _: () = msg_send![ns, orderFrontRegardless];
            }
        }
        #[cfg(target_os = "windows")]
        if let Ok(hwnd) = w.hwnd() {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                SW_SHOWNOACTIVATE,
            };
            let h = hwnd.0 as windows_sys::Win32::Foundation::HWND;
            unsafe {
                ShowWindow(h, SW_SHOWNOACTIVATE);
                SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = w.show();
            let _ = w.set_always_on_top(true);
        }
    });
}

pub fn hide(app: &AppHandle) {
    let Some(win) = app.get_webview_window("pill") else { return };
    let _ = app.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2::msg_send;
            use objc2::runtime::AnyObject;
            if let Ok(ptr) = win.ns_window() {
                let ns = ptr as *mut AnyObject;
                let _: () = msg_send![ns, orderOut: std::ptr::null_mut::<AnyObject>()];
            }
        }
        // Windows: hidden the same low-level way it was shown, so tao's own
        // visibility bookkeeping can't skip it.
        #[cfg(target_os = "windows")]
        if let Ok(hwnd) = win.hwnd() {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
            unsafe {
                ShowWindow(hwnd.0 as windows_sys::Win32::Foundation::HWND, SW_HIDE);
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = win.hide();
        }
    });
}

/// Clicks go through the pill to whatever is underneath.
pub fn init(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("pill") {
        let _ = win.set_ignore_cursor_events(true);
    }
}

/// Bottom centre of the screen the mouse is on.
fn place(app: &AppHandle, win: &tauri::WebviewWindow) {
    let monitor = app
        .cursor_position()
        .ok()
        .and_then(|p| app.monitor_from_point(p.x, p.y).ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    if let Some(m) = monitor {
        let scale = m.scale_factor();
        let pos = m.position().to_logical::<f64>(scale);
        let size = m.size().to_logical::<f64>(scale);
        let x = pos.x + (size.width - W) / 2.0;
        let y = pos.y + size.height - H - BOTTOM_MARGIN;
        let _ = win.set_position(LogicalPosition::new(x, y));
    }
}
