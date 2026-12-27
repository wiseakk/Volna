//! Own the bundled, unmodified slskd process for the lifetime of a Volna login.

use super::{SearchResult, request, search_at};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MARKER: &str = "soulseek-saved-login";
const KEY_ATTRS: [&str; 4] = [
    "application",
    "io.github.wiseakk.Volna",
    "service",
    "soulseek",
];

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
    child: Child,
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    // The bundled companion is a Linux x86_64 build and the launcher below
    // needs setpriv. Other platforms connect to a user-installed slskd
    // through external mode (slskd.key / VOLNA_SLSKD_API_KEY, see README).
    if !cfg!(target_os = "linux") {
        return None;
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    data.map(|p| p.join("volna/slskd/slskd"))
        .filter(|p| p.is_file())
        .or_else(|| {
            let path = std::env::current_exe()
                .ok()?
                .parent()?
                .join("volna-slskd/slskd");
            path.is_file().then_some(path)
        })
}

pub fn has_saved(config: &Path) -> bool {
    config.join(MARKER).is_file()
}

fn keyring(action: &str) -> Command {
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=1s", "4s", "secret-tool", action]);
    cmd
}

fn read_saved() -> Result<Credentials, &'static str> {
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
        None if cfg!(target_os = "linux") => return Err("Bundled Soulseek client not found"),
        None => {
            return Err(
                "Managed Soulseek is Linux-only. Install slskd yourself, then set \
                 VOLNA_SLSKD_API_KEY or save its API key to slskd.key (see README)",
            );
        }
    };
    let from_keyring = credentials.is_none();
    let credentials = match credentials.take() {
        Some(credentials) => credentials,
        None => read_saved()?,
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
    let mut cmd = Command::new("/usr/bin/setpriv");
    cmd.args(["--no-new-privs", "--pdeathsig", "KILL", "--"])
        .arg(exe)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &runtime)
        .env("SLSKD_APP_DIR", &runtime)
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
    let mut session = Session {
        download_dir: download_dir.to_owned(),
        child,
        runtime,
        key,
        port,
        parent_lifetime: None,
    };
    let deadline = Instant::now() + Duration::from_secs(18);
    while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
        if session.child.try_wait().ok().flatten().is_some() {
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
        search_at(query, self.port, &self.key)
    }

    /// Loopback endpoint for the download worker, which shares one code path
    /// with external-mode requests.
    pub fn endpoint(&self) -> (u16, String) {
        (self.port, self.key.clone())
    }
}
