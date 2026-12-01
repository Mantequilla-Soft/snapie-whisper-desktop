# Snapie Whisper

Push-to-talk dictation into any app on macOS, Windows and Linux, using the snapie-whisper API.

- Hold the hotkey (default ⌥Space on macOS, Ctrl+Shift+Space on Windows and Linux), talk, release: the text is pasted where your cursor is.
- Tap the hotkey quickly instead: it keeps listening until you tap again.
- Lives in the menu bar / system tray. Settings… is in the tray icon's menu; launching the app again also opens Settings.
- Optional **Start transcribing while I talk** (Settings): the recording is cut at natural pauses (at least 4 s per piece, at most 15 s) and each piece is uploaded while you keep talking, with the previous text passed as Whisper's `prompt`. Only the last piece is left when you stop. Accuracy can be slightly lower where pieces join.
- `snapie-whisper --toggle` starts or finishes a dictation in the running app. Bind it to a system shortcut where global hotkeys don't work (Wayland).

## How it works

1. A global hotkey (`tauri-plugin-global-shortcut`) reports press and release.
2. `cpal` records the default mic; audio is downmixed and resampled to 16 kHz mono WAV.
3. The pill window is shown with `orderFrontRegardless`, so the app you're typing in keeps focus.
4. The WAV goes to `POST {server}/audio/transcriptions` with the API key.
5. The text is put on the clipboard, the paste shortcut is pressed, and the old clipboard text is put back.

| | Paste | Pill without focus |
|---|---|---|
| macOS | CGEvent ⌘V (Accessibility permission) | `orderFrontRegardless` |
| Windows | `SendInput` Ctrl+V, after Alt/Shift/Win are released | `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` |
| Linux X11 | XTest Ctrl+V (`enigo`) | `focusable: false` |
| Linux Wayland | `wtype` or `ydotool` if installed, else copy only | best effort; compositors may ignore position |

Code: `src-tauri/src/` (`lib.rs` state machine and tray, `audio.rs`, `api.rs`, `paste.rs`, `pill.rs`), UI in `ui/`.

## Run

```bash
npm install
npm run dev        # development
npm run build         # macOS: Snapie Whisper.app signed with your local dev certificate
npm run install-app   # macOS: copies it to /Applications and opens it
npm run build:release # this platform's installers, signed ad-hoc on macOS
```

Grant Microphone and Accessibility to **/Applications/Snapie Whisper.app** (not to your terminal). The build is signed with a self-signed certificate, **Snapie Whisper Dev**, which lives in your login keychain (`src-tauri/tauri.macos-dev.conf.json`, used by `npm run build`). macOS recognizes the app by its bundle ID plus that certificate, so Accessibility and Microphone permissions survive rebuilds. On another Mac, create a code-signing certificate with that name first, or use `npm run build:release` for ad-hoc signing. Ad-hoc signatures change on every build, so permissions would need re-granting each time.

Linux build dependencies (Debian/Ubuntu): `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libasound2-dev libxdo-dev libssl-dev patchelf`.

## Releases

- `.github/workflows/ci.yml` runs clippy on macOS, Windows and Linux for every push to `main` and every pull request.
- `.github/workflows/release.yml` runs when you push a `v*` tag. It builds a universal macOS `.dmg`, Windows `.exe` (NSIS) and `.msi`, and Linux AppImage, `.deb` and `.rpm`, then attaches them to a **draft** GitHub Release.

To release: bump `version` in `src-tauri/tauri.conf.json`, commit, then `git tag v0.2.0 && git push --tags`.

macOS signing in CI: add the secrets `APPLE_CERTIFICATE` (base64 .p12 of a Developer ID Application certificate), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, and for notarization `APPLE_ID`, `APPLE_PASSWORD` (app-specific password) and `APPLE_TEAM_ID`. Without them the macOS build is signed ad-hoc.

## Not done yet

- Hive login and a token broker (the API key is stored in a local config file for now)
- LLM cleanup of the transcript (filler words, formatting)
- Fn as a hotkey, Escape to cancel, history of recent dictations
- Apple Developer ID and Windows code signing (Azure Trusted Signing)
- Wayland: XDG GlobalShortcuts portal for a real hold-to-talk hotkey
- Auto-update (`tauri-plugin-updater`)
- Testing on real Windows and Linux machines
