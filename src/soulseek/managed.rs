//! Own the bundled, unmodified slskd process for the lifetime of a Volna login.

use super::{SearchResult, request, search_at};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, File};
#[cfg(unix)]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::io::Write;
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MARKER: &str = "soulseek-saved-login";
#[cfg(target_os = "linux")]
const KEY_ATTRS: [&str; 4] = [
    "application",
    "io.github.wiseakk.Volna",
    "service",
    "soulseek",
];
#[cfg(windows)]
const SAVED_FILE: &str = "soulseek-credentials";

#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}

pub struct Session {
    pub download_dir: PathBuf,
    /// Behind a mutex so `alive` can reap the exit status through a shared
    /// reference; the UI polls it while search workers hold the session.
    child: std::sync::Mutex<Child>,
    runtime: PathBuf,
    key: String,
    port: u16,
    pub parent_lifetime: Option<std::sync::mpsc::Sender<()>>,
}
impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Soulseek session")
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.runtime);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerState {
    is_logged_in: bool,
}

fn random_hex() -> std::io::Result<String> {
    let mut entropy = [0u8; 32];
    #[cfg(windows)]
    {
        // RtlGenRandom (SystemFunction036) is the documented CSPRNG entry
        // point on Windows and ships with kernel32, so no extra dependency
        // is needed.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SystemFunction036(pb_entropy: *mut u8, cb_entropy: u32) -> i32;
        }
        let ok = unsafe { SystemFunction036(entropy.as_mut_ptr(), entropy.len() as u32) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(not(windows))]
    File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    use fmt::Write;
    Ok(entropy
        .iter()
        .fold(String::with_capacity(64), |mut out, n| {
            let _ = write!(out, "{n:02x}");
            out
        }))
}

pub fn backend() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        // On Linux prefer the companion installed under the XDG data
        // directory; the setpriv launcher below is Linux-only.
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            });
        if let Some(path) = data
            .map(|p| p.join("volna/slskd/slskd"))
            .filter(|p| p.is_file())
        {
            return Some(path);
        }
    }
    // Fall back to (and on Windows/macOS use) the official slskd build
    // shipped next to the Volna executable.
    let mut path = std::env::current_exe().ok()?.parent()?.to_path_buf();
    path.push("volna-slskd");
    #[cfg(windows)]
    path.push("slskd.exe");
    #[cfg(not(windows))]
    path.push("slskd");
    path.is_file().then_some(path)
}

pub fn has_saved(config: &Path) -> bool {
    config.join(MARKER).is_file()
}

#[cfg(target_os = "linux")]
fn keyring(action: &str) -> Command {
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=1s", "4s", "secret-tool", action]);
    cmd
}

#[cfg(target_os = "linux")]
fn read_saved(_config: &Path) -> Result<Credentials, &'static str> {
    let out = keyring("lookup")
        .args(KEY_ATTRS)
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "Could not open the system keyring; sign in again")?;
    if !out.status.success() || out.stdout.len() > 4096 {
        return Err("Saved login unavailable; sign in again");
    }
    serde_json::from_slice(&out.stdout).map_err(|_| "Saved login unavailable; sign in again")
}

#[cfg(target_os = "linux")]
fn save(credentials: &Credentials, config: &Path) -> bool {
    let Ok(data) = serde_json::to_vec(credentials) else {
        return false;
    };
    let Ok(mut child) = keyring("store")
        .arg("--label=Volna Soulseek")
        .args(KEY_ATTRS)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child.stdin.take().is_some_and(|mut stdin| {
        stdin
            .write_all(&data)
            .and_then(|_| stdin.write_all(b"\n"))
            .is_ok()
    });
    let success = child.wait().is_ok_and(|status| status.success());
    wrote && success && File::create(config.join(MARKER)).is_ok()
}

#[cfg(target_os = "macos")]
fn read_saved(_config: &Path) -> Result<Credentials, &'static str> {
    // The login keychain stores the JSON under service "Volna Soulseek"
    // and account "volna"; `-w` prints only the secret value.
    let out = Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            "Volna Soulseek",
            "-a",
            "volna",
            "-w",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "Could not open the system keychain; sign in again")?;
    if !out.status.success() || out.stdout.len() > 4096 {
        return Err("Saved login unavailable; sign in again");
    }
    serde_json::from_slice(&out.stdout).map_err(|_| "Saved login unavailable; sign in again")
}

#[cfg(target_os = "macos")]
fn save(credentials: &Credentials, config: &Path) -> bool {
    let Ok(secret) = serde_json::to_string(credentials) else {
        return false;
    };
    // Note: `security add-generic-password` takes the secret via argv, so a
    // local observer with `ps` access could glimpse it for a moment; the
    // keychain itself stores it encrypted for the current user.
    let Ok(mut child) = Command::new("security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            "Volna Soulseek",
            "-a",
            "volna",
            "-w",
        ])
        .arg(secret)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let success = child.wait().is_ok_and(|status| status.success());
    success && File::create(config.join(MARKER)).is_ok()
}

#[cfg(windows)]
mod dpapi {
    // DPAPI (CryptProtectData/CryptUnprotectData) binds the saved secret to
    // the current Windows user account. UI_FORBIDDEN keeps a locked session
    // from popping a credential prompt. The API allocates the output with
    // LocalAlloc, so it must be released with LocalFree.
    use std::ptr;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    #[derive(Default)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *mut DataBlob,
            descr: *const u16,
            entropy: *mut DataBlob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *mut DataBlob,
            descr_out: *mut *mut u16,
            entropy: *mut DataBlob,
            reserved: *mut std::ffi::c_void,
            prompt: *mut std::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        let mut input = DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_ptr() as *mut u8,
        };
        let mut output = DataBlob::default();
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return None;
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) }.to_vec();
        unsafe { LocalFree(output.pb_data as *mut std::ffi::c_void) };
        Some(bytes)
    }

    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        let mut input = DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_ptr() as *mut u8,
        };
        let mut output = DataBlob::default();
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return None;
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) }.to_vec();
        unsafe { LocalFree(output.pb_data as *mut std::ffi::c_void) };
        Some(bytes)
    }
}

#[cfg(windows)]
fn read_saved(config: &Path) -> Result<Credentials, &'static str> {
    let encrypted =
        fs::read(config.join(SAVED_FILE)).map_err(|_| "Saved login unavailable; sign in again")?;
    if encrypted.len() > 64 * 1024 {
        return Err("Saved login unavailable; sign in again");
    }
    let data = dpapi::unprotect(&encrypted).ok_or("Saved login unavailable; sign in again")?;
    serde_json::from_slice(&data).map_err(|_| "Saved login unavailable; sign in again")
}

#[cfg(windows)]
fn save(credentials: &Credentials, config: &Path) -> bool {
    let Ok(data) = serde_json::to_vec(credentials) else {
        return false;
    };
    let Some(encrypted) = dpapi::protect(&data) else {
        return false;
    };
    fs::write(config.join(SAVED_FILE), encrypted).is_ok()
        && File::create(config.join(MARKER)).is_ok()
}

pub type LoginResult = Result<(Session, bool), &'static str>;

pub fn connect(
    mut credentials: Option<Credentials>,
    remember: bool,
    config: &Path,
    cache: &Path,
    download_dir: &Path,
    cancelled: &AtomicBool,
) -> LoginResult {
    let exe = match backend() {
        Some(exe) => exe,
        None => return Err("Bundled Soulseek client not found"),
    };
    let from_keyring = credentials.is_none();
    let credentials = match credentials.take() {
        Some(credentials) => credentials,
        None => read_saved(config)?,
    };
    if cancelled.load(Ordering::Acquire) {
        return Err("Sign-in cancelled");
    }
    if credentials.username.trim().is_empty() || credentials.password.is_empty() {
        return Err("Enter your Soulseek login and password");
    }
    let key = random_hex().map_err(|_| "Could not initialize the local client")?;
    let web_password = random_hex().map_err(|_| "Could not initialize the local client")?;
    let runtime = std::env::temp_dir().join(format!("volna-slskd-{}", &key[..24]));
    let http = TcpListener::bind("127.0.0.1:0").map_err(|_| "Could not open a local port")?;
    let peer = TcpListener::bind("127.0.0.1:0").map_err(|_| "Could not open a local port")?;
    let port = http
        .local_addr()
        .map_err(|_| "Could not open a local port")?
        .port();
    let peer_port = peer
        .local_addr()
        .map_err(|_| "Could not open a local port")?
        .port();
    let extract = cache.join("slskd-runtime");
    fs::create_dir_all(&extract).map_err(|_| "Could not prepare the companion runtime")?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut runtime_dir = DirBuilder::new();
    #[cfg(unix)]
    runtime_dir.mode(0o700);
    runtime_dir
        .create(&runtime)
        .map_err(|_| "Could not prepare the companion runtime")?;
    // slskd refuses to start when a download directory is missing, and its
    // defaults live inside the ephemeral runtime folder that Drop removes.
    let incomplete = download_dir.join("incomplete");
    fs::create_dir_all(download_dir).map_err(|_| "Could not prepare the download folder")?;
    fs::create_dir_all(&incomplete).map_err(|_| "Could not prepare the download folder")?;
    // The full client runs unchanged, but never sees the user's other slskd
    // config or music paths. Only synthetic startup keys are used for HTTP.
    // Linux runs the child under setpriv with a cleared environment; macOS
    // and Windows inherit the user's environment (Windows .NET needs
    // SystemRoot) and hide the console window.
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut cmd = Command::new("/usr/bin/setpriv");
        cmd.args(["--no-new-privs", "--pdeathsig", "KILL", "--"])
            .arg(exe)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &runtime);
        cmd
    };
    #[cfg(not(target_os = "linux"))]
    let mut cmd = Command::new(&exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: slskd must not pop a console next to Volna.
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(windows)]
    cmd.env(
        "SystemRoot",
        std::env::var_os("SystemRoot").unwrap_or_else(|| std::ffi::OsString::from("C:\\Windows")),
    );
    cmd.env("SLSKD_APP_DIR", &runtime)
        .env("DOTNET_BUNDLE_EXTRACT_BASE_DIR", extract)
        .env("SLSKD_HTTP_IP_ADDRESS", "127.0.0.1")
        .env("SLSKD_HTTP_PORT", port.to_string())
        .env("SLSKD_SLSK_LISTEN_IP_ADDRESS", "127.0.0.1")
        .env("SLSKD_SLSK_LISTEN_PORT", peer_port.to_string())
        .env("SLSKD_SLSK_DNET_NO_CHILDREN", "true")
        .env("SLSKD_NO_HTTPS", "true")
        .env("SLSKD_NO_CONFIG_WATCH", "true")
        .env("SLSKD_NO_VERSION_CHECK", "true")
        // The share scan stays on with no paths configured: it only creates
        // the empty in-memory index, which keeps slskd from failing a query
        // per incoming search. Volatility stays off as well; 0.26.2 hands
        // every pooled connection a private in-memory database and drops
        // tables under concurrent load (slskd#1554). The file-backed
        // databases live in the runtime folder and vanish with it on Drop.
        .env("SLSKD_DOWNLOADS_DIR", download_dir)
        .env("SLSKD_INCOMPLETE_DIR", &incomplete)
        .env("SLSKD_USERNAME", "volna-local")
        .env("SLSKD_PASSWORD", web_password)
        .env(
            "SLSKD_API_KEY",
            format!("role=Administrator;cidr=127.0.0.1/32;{key}"),
        )
        .env("SLSKD_SLSK_USERNAME", &credentials.username)
        .env("SLSKD_SLSK_PASSWORD", &credentials.password)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    drop(http);
    drop(peer);
    let child = cmd.spawn().map_err(|_| {
        let _ = fs::remove_dir_all(&runtime);
        "Could not start the local Soulseek client"
    })?;
    let session = Session {
        download_dir: download_dir.to_owned(),
        child: std::sync::Mutex::new(child),
        runtime,
        key,
        port,
        parent_lifetime: None,
    };
    let deadline = Instant::now() + Duration::from_secs(18);
    while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
        if !session.alive() {
            return Err("Soulseek client exited; check if slskd is already running");
        }
        if request::<ServerState>(port, &session.key, "/api/v0/server", None)
            .is_ok_and(|state| state.is_logged_in)
        {
            if cancelled.load(Ordering::Acquire) {
                return Err("Sign-in cancelled");
            }
            let saved = from_keyring || (remember && save(&credentials, config));
            return Ok((session, saved));
        }
        std::thread::sleep(Duration::from_millis(330));
    }
    Err("Could not sign in; check the login, password and connection")
}

impl Session {
    pub fn search(&self, query: &str) -> SearchResult {
        if !self.alive() {
            // The companion exited (crash, kill, or port conflict), so no
            // request can ever succeed. Say so directly instead of letting
            // the search blame the query or the network; Ctrl+L signs a
            // fresh session in without restarting Volna.
            return Err("Soulseek client stopped; sign in again with Ctrl+L");
        }
        search_at(query, self.port, &self.key)
    }

    /// True while the bundled slskd process is still running. A child that
    /// already exited can never serve a search, which lets Volna offer the
    /// login flow (a reconnect) instead of a dead-end search modal. A locked
    /// mutex (another poll in flight) counts as alive so a race never
    /// reports a healthy session as dead.
    pub fn alive(&self) -> bool {
        self.child
            .lock()
            .map(|mut child| child.try_wait().ok().flatten().is_none())
            .unwrap_or(true)
    }

    /// Loopback endpoint for the download worker, which shares one code path
    /// with external-mode requests.
    pub fn endpoint(&self) -> (u16, String) {
        (self.port, self.key.clone())
    }
}

/// Test-only session over an arbitrary child process. The runtime folder is
/// owned by the caller; `Session::drop` removes it. Port 1 keeps any stray
/// request off real services.
#[cfg(test)]
pub(crate) fn test_session(child: Child, runtime: &Path, download_dir: PathBuf) -> Session {
    Session {
        download_dir,
        child: std::sync::Mutex::new(child),
        runtime: runtime.to_path_buf(),
        key: "test-key-0123456789abcdef".into(),
        port: 1,
        parent_lifetime: None,
    }
}

/// Spawns a one-line shell command; the liveness tests run on every platform
/// CI uses.
#[cfg(test)]
pub(crate) fn spawn_shell(script: &str) -> Child {
    if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", script])
            .spawn()
            .expect("cmd")
    } else {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .spawn()
            .expect("sh")
    }
}

/// A companion that stays alive long enough for the assertions around it.
#[cfg(test)]
pub(crate) fn live_script() -> &'static str {
    if cfg!(windows) {
        "ping -n 31 127.0.0.1 >nul"
    } else {
        "sleep 30"
    }
}

/// Blocks until the child exits so liveness assertions are deterministic.
#[cfg(test)]
pub(crate) fn wait_until_exited(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("child did not exit in time");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_is_64_lowercase_hex_chars() {
        let value = random_hex().expect("entropy source");
        assert_eq!(value.len(), 64);
        assert!(
            value
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        // Two draws must not collide.
        assert_ne!(value, random_hex().expect("entropy source"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn saved_login_marker_lives_in_the_config_dir() {
        let dir =
            std::env::temp_dir().join(format!("volna-managed-test-{}", random_hex().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        assert!(!has_saved(&dir));
        File::create(dir.join(MARKER)).unwrap();
        assert!(has_saved(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exited_companion_is_dead_and_search_refuses_before_the_network() {
        let base =
            std::env::temp_dir().join(format!("volna-managed-dead-{}", random_hex().unwrap()));
        fs::create_dir_all(&base).unwrap();
        let mut child = spawn_shell("exit 0");
        wait_until_exited(&mut child);
        let session = test_session(child, &base, base.join("downloads"));
        // std guarantees the exit status repeats, so every poll agrees.
        assert!(!session.alive());
        assert!(!session.alive());
        let err = session.search("must not reach the network").unwrap_err();
        assert!(err.contains("stopped"), "unexpected error: {err}");
        drop(session);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn running_companion_stays_alive_and_search_reaches_the_request_layer() {
        let base =
            std::env::temp_dir().join(format!("volna-managed-live-{}", random_hex().unwrap()));
        fs::create_dir_all(&base).unwrap();
        let child = spawn_shell(live_script());
        let session = test_session(child, &base, base.join("downloads"));
        assert!(session.alive());
        assert!(session.alive());
        // Nothing listens on port 1, so the request layer — not the
        // liveness gate — reports the failure.
        let err = session.search("probe").unwrap_err();
        assert!(
            err.contains("Cannot reach") || err.contains("curl"),
            "unexpected error: {err}"
        );
        drop(session); // kills the child
        let _ = fs::remove_dir_all(&base);
    }
}
