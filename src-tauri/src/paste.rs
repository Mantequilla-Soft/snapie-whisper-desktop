//! Puts text into whatever app has focus: put it on the clipboard, press the
//! paste shortcut, then put the old clipboard back.
//!
//! - macOS: CGEvent Cmd+V (needs Accessibility permission)
//! - Windows: SendInput Ctrl+V
//! - Linux X11: XTest Ctrl+V via enigo
//! - Linux Wayland: `wtype` or `ydotool` if installed; otherwise copy only

use anyhow::{anyhow, Result};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The paste shortcut as shown to users.
#[cfg(target_os = "macos")]
pub const PASTE_KEYS: &str = "⌘V";
#[cfg(not(target_os = "macos"))]
pub const PASTE_KEYS: &str = "Ctrl+V";

pub enum Outcome {
    Pasted,
    /// The text is on the clipboard, but we couldn't press paste for the user.
    CopiedOnly(String),
}

/// One clipboard handle for the life of the app. On Linux, the app has to
/// stay the clipboard owner for pasted text to remain available.
fn clipboard() -> Result<&'static Mutex<arboard::Clipboard>> {
    static CB: OnceLock<Mutex<arboard::Clipboard>> = OnceLock::new();
    if let Some(cb) = CB.get() {
        return Ok(cb);
    }
    let cb = arboard::Clipboard::new()?;
    Ok(CB.get_or_init(|| Mutex::new(cb)))
}

pub fn copy_only(text: &str) -> Result<()> {
    clipboard()?.lock().unwrap().set_text(text.to_string())?;
    Ok(())
}

pub fn paste_text(text: &str, restore: bool) -> Result<Outcome> {
    let cb = clipboard()?;
    let previous = if restore { cb.lock().unwrap().get_text().ok() } else { None };
    cb.lock().unwrap().set_text(text.to_string())?;
    // Give the clipboard a moment to settle before the keystroke.
    std::thread::sleep(Duration::from_millis(40));
    wait_for_modifiers_released();
    if let Err(e) = press_paste() {
        // Leave the dictated text on the clipboard so the user can paste it.
        return Ok(Outcome::CopiedOnly(e.to_string()));
    }
    if let Some(prev) = previous {
        // The target app reads the clipboard asynchronously; don't swap it back too early.
        std::thread::sleep(Duration::from_millis(400));
        let _ = cb.lock().unwrap().set_text(prev);
    }
    Ok(Outcome::Pasted)
}

// ---------- macOS ----------

#[cfg(target_os = "macos")]
fn press_paste() -> Result<()> {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    const KEY_V: u16 = 9;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow!("could not create keyboard event source"))?;
    for down in [true, false] {
        let ev = CGEvent::new_keyboard_event(source.clone(), KEY_V, down)
            .map_err(|_| anyhow!("could not create keyboard event"))?;
        // Set the flags explicitly so a still-held hotkey modifier (e.g. Option)
        // doesn't turn this into Cmd+Option+V.
        ev.set_flags(CGEventFlags::CGEventFlagCommand);
        ev.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// On macOS the paste event carries its own modifier flags, so held keys don't matter.
#[cfg(target_os = "macos")]
fn wait_for_modifiers_released() {}

// ---------- Windows ----------

#[cfg(target_os = "windows")]
fn press_paste() -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_CONTROL,
    };
    const VK_V: u16 = 0x56;
    fn key(vk: u16, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }
    let inputs = [key(VK_CONTROL, false), key(VK_V, false), key(VK_V, true), key(VK_CONTROL, true)];
    let sent = unsafe {
        SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32)
    };
    if sent as usize != inputs.len() {
        return Err(anyhow!("Windows blocked the paste keystroke"));
    }
    Ok(())
}

/// Wait (up to 1.5 s) until Alt, Shift and Win are up. Otherwise a hotkey like
/// Ctrl+Alt+Space that's still held would turn Ctrl+V into Ctrl+Alt+V.
#[cfg(target_os = "windows")]
fn wait_for_modifiers_released() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    let held = || unsafe {
        [VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .iter()
            .any(|vk| (GetAsyncKeyState(*vk as i32) as u16 & 0x8000) != 0)
    };
    for _ in 0..75 {
        if !held() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------- Linux ----------

#[cfg(target_os = "linux")]
pub fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").map(|v| v.eq_ignore_ascii_case("wayland")).unwrap_or(false)
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(target_os = "linux")]
fn press_paste() -> Result<()> {
    if is_wayland() {
        return press_paste_wayland();
    }
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    let mut enigo = Enigo::new(&Settings::default()).map_err(|e| anyhow!("{e}"))?;
    enigo.key(Key::Control, Direction::Press).map_err(|e| anyhow!("{e}"))?;
    let r = enigo.key(Key::Unicode('v'), Direction::Click);
    enigo.key(Key::Control, Direction::Release).map_err(|e| anyhow!("{e}"))?;
    r.map_err(|e| anyhow!("{e}"))
}

/// Wayland doesn't let apps type into other apps. `wtype` works on wlroots
/// compositors (Sway, Hyprland) and KDE; `ydotool` works anywhere its daemon runs.
#[cfg(target_os = "linux")]
fn press_paste_wayland() -> Result<()> {
    use std::process::Command;
    let ok = |cmd: &mut Command| cmd.status().map(|s| s.success()).unwrap_or(false);
    if ok(Command::new("wtype").args(["-M", "ctrl", "v", "-m", "ctrl"])) {
        return Ok(());
    }
    // 29 = KEY_LEFTCTRL, 47 = KEY_V (Linux input event codes)
    if ok(Command::new("ydotool").args(["key", "29:1", "47:1", "47:0", "29:0"])) {
        return Ok(());
    }
    Err(anyhow!("install wtype or ydotool for auto-paste on Wayland"))
}

#[cfg(target_os = "linux")]
fn wait_for_modifiers_released() {
    // No portable way to read key state here; transcription takes long enough
    // that the hotkey is almost always released already.
    std::thread::sleep(Duration::from_millis(50));
}

// ---------- permissions ----------

/// Whether macOS lets us send keystrokes (Accessibility permission).
/// With `prompt`, macOS shows its "allow in System Settings" dialog.
#[cfg(target_os = "macos")]
pub fn accessibility_trusted(prompt: bool) -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> bool;
    }
    let key = CFString::new("AXTrustedCheckOptionPrompt");
    let val = if prompt { CFBoolean::true_value() } else { CFBoolean::false_value() };
    let opts = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
    unsafe { AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef()) }
}

#[cfg(not(target_os = "macos"))]
pub fn accessibility_trusted(_prompt: bool) -> bool {
    true
}
