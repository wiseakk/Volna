// Volna Windows launcher — the double-click entry point of the archive.
//
// It locates the bundled WezTerm, the Volna config and the player binary
// relative to this executable, so the archive keeps working wherever it is
// extracted. GUI subsystem on purpose: no console window ever flashes.
// Only the standard library is used; CI compiles it with plain rustc.
//
// Failures are never silent: WezTerm's stderr is captured, the outcome is
// appended to a log file in the temp directory, and a non-zero exit raises
// a message box. (A Windows 10 VM without a modern GPU driver hit exactly
// that: the glium renderer rejected the stale OpenGL implementation, and
// the old fire-and-forget launcher let the error vanish.)
#![windows_subsystem = "windows"]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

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
    let config = dir.join("wezterm.lua");
    let app = dir.join("volna.exe");
    let mpv = dir.join("mpv").join("mpv.exe");

    // Name every missing piece instead of one generic complaint.
    let required: [(&Path, &str); 4] = [
        (&terminal, "wezterm/wezterm-gui.exe"),
        (&config, "wezterm.lua"),
        (&app, "volna.exe"),
        (&mpv, "mpv/mpv.exe"),
    ];
    let missing: Vec<&str> = required
        .iter()
        .filter(|(path, _)| !path.is_file())
        .map(|(_, label)| *label)
        .collect();
    if !missing.is_empty() {
        message_box(&format!(
            "The Volna archive is incomplete; missing next to volna-launch.exe:\n\
             {}\n\
             Extract the whole archive again and keep its folders together.",
            missing.join("\n")
        ));
        return;
    }

    log_line(&format!(
        "launching {} with config {}",
        terminal.display(),
        config.display()
    ));
    // The bundled config forces a fresh WezTerm window (specifying any
    // config file makes its publish/resolve step report NoConnectNoPublish,
    // so the launcher never attaches to an already running WezTerm) and
    // enables the Kitty graphics protocol Volna needs for real cover art.
    // `start --cwd` runs Volna in the archive folder.
    let mut child = match Command::new(&terminal)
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
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            log_line(&format!("spawn failed for {}: {err}", terminal.display()));
            message_box(&format!(
                "Volna could not start its bundled terminal:\n\
                 {}\n\
                 {}\n\
                 Details were written to {}.",
                terminal.display(),
                err,
                launch_log().display()
            ));
            return;
        }
    };
    // Drain stderr on a helper thread while the terminal runs, so a chatty
    // failure cannot fill the pipe buffer and wedge the child.
    let stderr = child.stderr.take();
    let collector = thread::spawn(move || {
        let mut output = String::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_string(&mut output);
        }
        output
    });
    let waited = child.wait();
    let output = collector.join().unwrap_or_default();

    match waited {
        Ok(status) if status.success() => {
            log_line("terminal exited cleanly after running Volna");
        }
        Ok(status) => {
            let tail = tail_lines(&output, 12);
            log_line(&format!("terminal exited with {status}; output:\n{tail}"));
            message_box(&format!(
                "Volna's bundled terminal exited with an error.\n\
                 {}\n\
                 Last output:\n{}\n\
                 Full details: {}",
                status,
                tail,
                launch_log().display()
            ));
        }
        Err(err) => {
            log_line(&format!("could not wait for the terminal: {err}"));
            message_box(&format!(
                "Volna could not wait for its bundled terminal to finish:\n\
                 {}\n\
                 Details were written to {}.",
                err,
                launch_log().display()
            ));
        }
    }
}

/// Path of the launcher's diagnostics log. The archive folder may be
/// read-only, so the log lives in the system temp directory instead.
fn launch_log() -> PathBuf {
    std::env::temp_dir().join("volna-launch.log")
}

fn log_line(text: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(launch_log())
    {
        use std::io::Write;
        let _ = writeln!(file, "{secs} {text}");
    }
}

/// The last `limit` non-empty lines, joined; enough context for a message
/// box without dumping an entire log.
fn tail_lines(text: &str, limit: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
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
