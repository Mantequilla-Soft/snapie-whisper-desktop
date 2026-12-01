mod api;
mod audio;
mod config;
mod paste;
mod pill;

use audio::{Recorder, Recording};
use config::Config;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

/// A press shorter than this locks recording on (tap to start, tap to stop).
const TAP_TO_LOCK: Duration = Duration::from_millis(350);
/// Recordings shorter than this are treated as accidental and dropped.
const MIN_SECONDS: f32 = 0.3;

enum Phase {
    Idle,
    Recording { rec: Recorder, started: Instant, locked: bool, chunks: Option<ChunkJob> },
    Busy,
}

/// Uploads pieces of a dictation one after another while the user talks.
struct ChunkJob {
    tx: tokio::sync::mpsc::UnboundedSender<Recording>,
    worker: tauri::async_runtime::JoinHandle<ChunkResult>,
}

struct ChunkResult {
    text: String,
    /// Set when some audio couldn't be transcribed.
    error: Option<String>,
}

/// Custom words plus the end of what was said so far, so Whisper continues
/// the sentence with matching names, casing and punctuation.
fn chained_prompt(custom: &str, so_far: &str) -> String {
    const TAIL_CHARS: usize = 200;
    let tail: String = {
        let chars: Vec<char> = so_far.chars().collect();
        chars[chars.len().saturating_sub(TAIL_CHARS)..].iter().collect()
    };
    format!("{} {}", custom.trim(), tail.trim()).trim().to_string()
}

fn start_chunk_job(app: &AppHandle, cfg: Config) -> ChunkJob {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Recording>();
    let app = app.clone();
    let worker = tauri::async_runtime::spawn(async move {
        let mut text = String::new();
        // Audio whose upload failed; it's retried together with the next piece.
        let mut pending: Option<Recording> = None;
        let mut error = None;
        while let Some(piece) = rx.recv().await {
            let piece = match pending.take() {
                Some(p) => p.append(piece),
                None => piece,
            };
            if !piece.has_speech() {
                continue;
            }
            let prompt = chained_prompt(&cfg.prompt, &text);
            let result = match piece.to_wav() {
                Ok(wav) => api::transcribe(&cfg, wav, &prompt).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(t) => {
                    let t = t.trim();
                    if !t.is_empty() {
                        if !text.is_empty() {
                            text.push(' ');
                        }
                        text.push_str(t);
                        pill::set_text(&app, &text);
                    }
                    error = None;
                }
                Err(e) => {
                    eprintln!("snapie-whisper: chunk failed, will retry with the next piece: {e}");
                    error = Some(e.to_string());
                    pending = Some(piece);
                }
            }
        }
        ChunkResult { text, error }
    });
    ChunkJob { tx, worker }
}

struct AppState {
    cfg: Mutex<Config>,
    phase: Mutex<Phase>,
    hint_item: Mutex<Option<MenuItem<tauri::Wry>>>,
}

fn state(app: &AppHandle) -> tauri::State<'_, AppState> {
    app.state::<AppState>()
}

// ---------- hotkey state machine ----------

/// Starts recording if idle. `locked` means it keeps going until the next
/// hotkey press or toggle, instead of stopping when the key is released.
fn start_recording(app: &AppHandle, phase: &mut Phase, locked: bool) -> Result<(), String> {
    let handle = app.clone();
    let cfg = state(app).cfg.lock().unwrap().clone();
    let chunks = cfg.chunking.then(|| start_chunk_job(app, cfg));
    let on_chunk: Option<audio::OnChunk> = chunks.as_ref().map(|job| {
        let tx = job.tx.clone();
        Box::new(move |piece: Recording| {
            let _ = tx.send(piece);
        }) as audio::OnChunk
    });
    let rec = Recorder::start(
        move |lvl| {
            let _ = handle.emit_to("pill", "level", lvl);
        },
        on_chunk,
    )
    .map_err(|e| format!("Mic error: {e}"))?;
    *phase = Phase::Recording { rec, started: Instant::now(), locked, chunks };
    if locked {
        pill::set_state(app, "locked", "Listening… toggle again to finish");
    } else {
        pill::set_state(app, "recording", "Listening…");
    }
    pill::show(app);
    Ok(())
}

/// `snapie-whisper --toggle`: start or finish a dictation. For desktops where
/// global hotkeys don't work (Wayland), bind this to a system shortcut.
fn toggle(app: &AppHandle) {
    let st = state(app);
    let mut phase = st.phase.lock().unwrap();
    match &*phase {
        Phase::Idle => {
            if let Err(e) = start_recording(app, &mut phase, true) {
                drop(phase);
                flash_error(app, e);
            }
        }
        Phase::Recording { .. } => {
            drop(phase);
            finish(app);
        }
        Phase::Busy => {}
    }
}

fn on_pressed(app: &AppHandle) {
    let st = state(app);
    let mut phase = st.phase.lock().unwrap();
    match &*phase {
        Phase::Idle => {
            if let Err(e) = start_recording(app, &mut phase, false) {
                drop(phase);
                flash_error(app, e);
            }
        }
        Phase::Recording { locked: true, .. } => {
            drop(phase);
            finish(app);
        }
        // Key repeat while holding, or already transcribing.
        Phase::Recording { locked: false, .. } | Phase::Busy => {}
    }
}

fn on_released(app: &AppHandle) {
    let st = state(app);
    let mut phase = st.phase.lock().unwrap();
    if let Phase::Recording { started, locked, .. } = &mut *phase {
        if *locked {
            return;
        }
        if started.elapsed() < TAP_TO_LOCK {
            *locked = true;
            pill::set_state(app, "locked", "Listening… tap again to finish");
            return;
        }
        drop(phase);
        finish(app);
    }
}

fn finish(app: &AppHandle) {
    let (rec, chunks) = {
        let st = state(app);
        let mut phase = st.phase.lock().unwrap();
        match std::mem::replace(&mut *phase, Phase::Busy) {
            Phase::Recording { rec, chunks, .. } => (rec, chunks),
            other => {
                *phase = other;
                return;
            }
        }
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = transcribe_and_paste(&app, rec, chunks).await;
        if let Err(e) = result {
            flash_error(&app, e.to_string());
        }
        *state(&app).phase.lock().unwrap() = Phase::Idle;
    });
}

async fn transcribe_and_paste(
    app: &AppHandle,
    rec: Recorder,
    chunks: Option<ChunkJob>,
) -> anyhow::Result<()> {
    let recording = tauri::async_runtime::spawn_blocking(move || rec.stop()).await??;
    // With chunking, `recording` is only the last piece; earlier ones went to the worker.
    if let Some(job) = chunks {
        pill::set_state(app, "transcribing", "Finishing…");
        let _ = job.tx.send(recording);
        drop(job.tx);
        let result = job.worker.await?;
        return deliver(app, result.text, result.error).await;
    }

    if recording.seconds() < MIN_SECONDS {
        pill::hide(app);
        return Ok(());
    }
    if !recording.has_speech() {
        pill::set_state(app, "error", "Didn't catch anything");
        tokio_sleep(1200).await;
        pill::hide(app);
        return Ok(());
    }
    let cfg = state(app).cfg.lock().unwrap().clone();
    pill::set_state(app, "transcribing", "Transcribing…");

    // Ask the server how busy it is so the pill can say so instead of just spinning.
    {
        let (app, cfg) = (app.clone(), cfg.clone());
        tauri::async_runtime::spawn(async move {
            if let Ok(s) = api::status(&cfg).await {
                if s.busy {
                    if let Some(sec) = s.estimated_seconds {
                        pill::set_state(&app, "transcribing", format!("Server busy, about {}s", sec.round()));
                    }
                }
            }
        });
    }

    let wav = recording.to_wav()?;
    let text = api::transcribe(&cfg, wav, &cfg.prompt).await?;
    deliver(app, text, None).await
}

/// Pastes the finished text. `warning` is shown afterwards if some audio was lost.
async fn deliver(app: &AppHandle, text: String, warning: Option<String>) -> anyhow::Result<()> {
    let text = text.trim().to_string();
    if text.is_empty() {
        if let Some(w) = warning {
            return Err(anyhow::anyhow!(w));
        }
        pill::set_state(app, "error", "Didn't catch anything");
        tokio_sleep(1200).await;
        pill::hide(app);
        return Ok(());
    }

    let restore = state(app).cfg.lock().unwrap().restore_clipboard;
    let t = text.clone();
    let outcome = if paste::accessibility_trusted(false) {
        pill::hide(app);
        tauri::async_runtime::spawn_blocking(move || paste::paste_text(&t, restore)).await??
    } else {
        // macOS without Accessibility: leave the text on the clipboard instead.
        tauri::async_runtime::spawn_blocking(move || paste::copy_only(&t)).await??;
        paste::Outcome::CopiedOnly("allow Accessibility to auto-paste".into())
    };
    if let paste::Outcome::CopiedOnly(why) = outcome {
        eprintln!("snapie-whisper: auto-paste unavailable: {why}");
        pill::set_state(app, "error", format!("Copied. Press {} ({why})", paste::PASTE_KEYS));
        pill::show(app);
        tokio_sleep(4000).await;
        pill::hide(app);
    }
    if let Some(w) = warning {
        flash_error(app, format!("Part of the dictation was lost: {w}"));
    }
    Ok(())
}

fn flash_error(app: &AppHandle, msg: String) {
    eprintln!("snapie-whisper: {msg}");
    pill::set_state(app, "error", msg);
    pill::show(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio_sleep(3500).await;
        pill::hide(&app);
    });
}

async fn tokio_sleep(ms: u64) {
    let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(Duration::from_millis(ms))).await;
}

// ---------- hotkey registration ----------

fn register_hotkey(app: &AppHandle, hotkey: &str) -> Result<(), String> {
    let shortcut: Shortcut = hotkey
        .parse()
        .map_err(|e| format!("Couldn't read hotkey \"{hotkey}\": {e}"))?;
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    gs.register(shortcut)
        .map_err(|e| format!("Couldn't register \"{hotkey}\" (another app may use it): {e}"))?;
    if let Some(item) = state(app).hint_item.lock().unwrap().as_ref() {
        let _ = item.set_text(format!("Hold {} to dictate", pretty_hotkey(hotkey)));
    }
    Ok(())
}

/// "Alt+Space" → "⌥Space" on macOS, "Alt+Space" elsewhere.
fn pretty_hotkey(h: &str) -> String {
    let mac = cfg!(target_os = "macos");
    let parts: Vec<String> = h
        .split('+')
        .map(|p| {
            let lower = p.trim().to_lowercase();
            let name = match lower.as_str() {
                "alt" | "option" => if mac { "⌥" } else { "Alt" },
                "ctrl" | "control" => if mac { "⌃" } else { "Ctrl" },
                "shift" => if mac { "⇧" } else { "Shift" },
                "cmd" | "command" | "super" | "meta" => if mac { "⌘" } else { "Super" },
                "cmdorctrl" | "commandorcontrol" => if mac { "⌘" } else { "Ctrl" },
                _ => "",
            };
            if !name.is_empty() {
                return name.to_string();
            }
            let mut c = lower.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect();
    parts.join(if mac { "" } else { "+" })
}

#[derive(serde::Serialize)]
struct PlatformInfo {
    os: &'static str,
    wayland: bool,
    default_hotkey: &'static str,
}

#[tauri::command]
fn platform_info() -> PlatformInfo {
    PlatformInfo {
        os: std::env::consts::OS,
        #[cfg(target_os = "linux")]
        wayland: paste::is_wayland(),
        #[cfg(not(target_os = "linux"))]
        wayland: false,
        default_hotkey: config::default_hotkey(),
    }
}

// ---------- commands for the settings window ----------

#[tauri::command]
fn get_config(app: AppHandle) -> Config {
    state(&app).cfg.lock().unwrap().clone()
}

#[tauri::command]
fn save_config(app: AppHandle, cfg: Config) -> Result<(), String> {
    let old = state(&app).cfg.lock().unwrap().clone();
    if cfg.hotkey != old.hotkey {
        if let Err(e) = register_hotkey(&app, &cfg.hotkey) {
            let _ = register_hotkey(&app, &old.hotkey);
            return Err(e);
        }
    }
    config::save(&app, &cfg).map_err(|e| e.to_string())?;
    *state(&app).cfg.lock().unwrap() = cfg;
    Ok(())
}

#[tauri::command]
async fn test_connection(cfg: Config) -> Result<String, String> {
    let status = api::status(&cfg)
        .await
        .map_err(|e| format!("Can't reach server: {e}"))?;
    // Half a second of silence checks that the key is accepted.
    let silence = audio::Recording { samples: vec![0.0; 8000] };
    let wav = silence.to_wav().map_err(|e| e.to_string())?;
    api::transcribe(&cfg, wav, "").await.map_err(|e| e.to_string())?;
    Ok(if status.busy {
        format!(
            "Connected, key works. Server is busy (about {}s per clip).",
            status.estimated_seconds.map(|s| s.round()).unwrap_or(0.0)
        )
    } else {
        "Connected, key works.".to_string()
    })
}

#[tauri::command]
fn accessibility_status(prompt: bool) -> bool {
    paste::accessibility_trusted(prompt)
}

#[tauri::command]
fn open_settings_pane(pane: String) {
    #[cfg(target_os = "macos")]
    {
        let url = match pane.as_str() {
            "microphone" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            _ => "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        };
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = pane;
}

fn show_settings(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

// ---------- app ----------

pub fn run() {
    tauri::Builder::default()
        // Must be first: a second launch hands its arguments to the running app.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if argv.iter().any(|a| a == "--toggle") {
                toggle(app);
            } else {
                show_settings(app);
            }
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| match event.state() {
                    ShortcutState::Pressed => on_pressed(app),
                    ShortcutState::Released => on_released(app),
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            test_connection,
            accessibility_status,
            open_settings_pane,
            platform_info
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            let cfg = config::load(&handle);
            let needs_setup = cfg.api_key.trim().is_empty();
            let hotkey = cfg.hotkey.clone();
            app.manage(AppState {
                cfg: Mutex::new(cfg),
                phase: Mutex::new(Phase::Idle),
                hint_item: Mutex::new(None),
            });

            pill::init(&handle);
            let hint = MenuItem::with_id(app, "hint", "Hold the hotkey to dictate", false, None::<&str>)?;
            let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Snapie Whisper", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&hint, &sep, &settings, &quit])?;
            *state(&handle).hint_item.lock().unwrap() = Some(hint);

            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("icon"))
                .tooltip("Snapie Whisper")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "settings" => show_settings(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;

            if let Err(e) = register_hotkey(&handle, &hotkey) {
                eprintln!("{e}");
                show_settings(&handle);
            }
            // Stock GNOME has no tray, so a Linux launch always opens settings;
            // launching again while running does the same everywhere.
            if needs_setup || cfg!(target_os = "linux") {
                show_settings(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "settings" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Snapie Whisper");
}
