// Volna Windows launcher — the double-click entry point of the archive.
//
// It locates the bundled WezTerm, the Volna config and the player binary
// relative to this executable, so the archive keeps working wherever it is
// extracted. GUI subsystem on purpose: no console window ever flashes.
// Only the standard library is used; CI compiles it with plain rustc.
#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn main() {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
    else {
        message_box(
            "Volna cannot locate its own folder.\n\
             Keep all the archive files together and try again.",
        );
        return;
    };
    let terminal = dir.join("wezterm").join("wezterm-gui.exe");
    let config = dir.join("wezterm.toml");
    let app = dir.join("volna.exe");
    let mpv = dir.join("mpv").join("mpv.exe");
    if !terminal.is_file() || !app.is_file() || !mpv.is_file() {
        message_box(
            "The Volna archive is incomplete: wezterm/, mpv/ or volna.exe is \
             missing next to volna-launch.exe.\n\
             Extract the whole archive again and keep its folders together.",
        );
        return;
    }
    // The bundled config forces a fresh WezTerm window (it never attaches to
    // an already running WezTerm) and enables the Kitty graphics protocol
    // Volna needs for real cover art. `start --cwd` runs Volna in the
    // archive folder; the launcher itself exits right away.
    let spawned = Command::new(&terminal)
        .arg("--config-file")
        .arg(&config)
        .arg("start")
        .arg("--cwd")
        .arg(&dir)
        .arg("--")
        .arg(&app)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if spawned.is_err() {
        message_box(
            "Volna could not start its bundled terminal.\n\
             Check that wezterm/wezterm-gui.exe exists and is not blocked.",
        );
    }
}

#[cfg(windows)]
fn message_box(text: &str) {
    // user32::MessageBoxW through raw FFI: keeps the launcher dependency-free.
    // Plain rustc does not pull user32 in by default (only kernel32 and
    // friends), so the library has to be named explicitly or link.exe fails
    // with LNK2019 on MessageBoxW.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            flags: u32,
        ) -> i32;
    }
    let body: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "Volna".encode_utf16().chain(std::iter::once(0)).collect();
    // MB_OK | MB_ICONERROR
    unsafe {
        MessageBoxW(
            core::ptr::null_mut(),
            body.as_ptr(),
            caption.as_ptr(),
            0x0000_0010,
        )
    };
}

#[cfg(not(windows))]
fn message_box(_text: &str) {}
