//! Native Yandex token extraction. Scans the LevelDB local storage of Luna
//! Mod and Chromium-family browsers for the signed-in account's OAuth token
//! and stores it where Volna reads it (config dir, file `yandex_token`).
//! Mirrors packaging/extract-yandex-token.sh so Windows needs no shell tooling.
//!
//! Yandex Music keeps the signed-in account's token in localStorage under
//! the "oauth" key. Luna Mod and Chromium-family browsers persist localStorage
//! in LevelDB; high-entropy values such as this token sit uncompressed inside
//! snappy blocks, so a plain byte scan finds them. Nothing here writes to the
//! source folders, and the browser may stay open.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Minimum token body length after the `y0` prefix; the script's regex is
/// `y0[A-Za-z0-9_-]{30,}`.
const TOKEN_MIN_BODY: usize = 30;
/// `yandex::load_token` rejects anything longer, so longer runs are garbage.
const TOKEN_MAX_LEN: usize = 256;

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Every `y0...` candidate in a byte blob. Non-overlapping and greedy, like
/// the script's regex: a run of token bytes extends the current match and
/// scanning resumes after it.
fn find_tokens(data: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut found = Vec::new();
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] == b'y' && data[i + 1] == b'0' {
            let mut end = i + 2;
            while end < data.len() && is_token_byte(data[end]) {
                end += 1;
            }
            if end - i - 2 >= TOKEN_MIN_BODY {
                found.push((i, data[i..end].to_vec()));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    found
}

#[cfg(unix)]
fn home_or_empty() -> PathBuf {
    crate::util::home_dir().unwrap_or_default()
}

/// One profile folder's leveldb dir per profile subfolder of a browser root.
fn profile_dirs(browser_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(browser_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| path.join("Local Storage").join("leveldb"))
        .collect()
}

/// Storage folders to scan. Luna Mod comes first (its token is the one the
/// docs promise), then Chromium-family browsers. An explicit argument scans
/// only that folder.
fn storage_sources(explicit: Option<&Path>) -> Vec<PathBuf> {
    if let Some(dir) = explicit {
        if dir.is_dir() {
            return vec![dir.to_path_buf()];
        }
        return Vec::new();
    }
    let mut sources = Vec::new();
    #[cfg(unix)]
    {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_or_empty().join(".local/share"));
        sources.push(data.join("luna-mod").join("Local Storage").join("leveldb"));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_or_empty().join(".config"));
        for browser in [
            "google-chrome",
            "chromium",
            "BraveSoftware/Brave-Browser",
            "microsoft-edge",
            "vivaldi",
        ] {
            sources.extend(profile_dirs(&config.join(browser)));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let support = home_or_empty().join("Library/Application Support");
        sources.push(
            support
                .join("luna-mod")
                .join("Local Storage")
                .join("leveldb"),
        );
        for browser in [
            "Google/Chrome",
            "Chromium",
            "BraveSoftware/Brave-Browser",
            "Microsoft Edge",
            "Vivaldi",
        ] {
            sources.extend(profile_dirs(&support.join(browser)));
        }
    }
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let roaming = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        if let Some(local) = &local {
            // Luna Mod is Electron: its userData lives in roaming AppData.
            sources.extend(
                roaming
                    .as_ref()
                    .map(|roaming| profile_dirs(&roaming.join("luna-mod")))
                    .unwrap_or_default(),
            );
            for browser in [
                "Google\\Chrome\\User Data",
                "Chromium\\User Data",
                "BraveSoftware\\Brave-Browser\\User Data",
                "Microsoft\\Edge\\User Data",
            ] {
                sources.extend(profile_dirs(&local.join(browser)));
            }
        }
        if let Some(roaming) = roaming {
            sources.extend(profile_dirs(&roaming.join("Vivaldi\\User Data")));
        }
    }
    sources.retain(|path| path.is_dir());
    sources.sort();
    sources
}

struct Candidate {
    token: Vec<u8>,
    /// True when the bytes before the token mention "oauth": the leveldb
    /// layout keeps the key material adjacent to the value.
    oauth: bool,
    origin: PathBuf,
}

fn collect_candidates(sources: &[PathBuf]) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
    for source in sources {
        let mut files = Vec::new();
        for extension in ["ldb", "log"] {
            if let Ok(entries) = fs::read_dir(source) {
                files.extend(entries.flatten().map(|entry| entry.path()).filter(|path| {
                    path.extension()
                        .is_some_and(|ext| ext == extension && path.is_file())
                }));
            }
        }
        files.sort();
        for path in files {
            // A running browser may hold a file exclusively; skip it.
            let Ok(data) = fs::read(&path) else {
                continue;
            };
            for (start, token) in find_tokens(&data) {
                if token.len() > TOKEN_MAX_LEN {
                    continue;
                }
                let context = &data[start.saturating_sub(256)..start];
                let oauth = context
                    .windows(5)
                    .any(|window| window == b"oauth".as_slice());
                match index.get(&token).copied() {
                    Some(position) => {
                        if oauth && !candidates[position].oauth {
                            candidates[position].oauth = true;
                            candidates[position].origin = source.clone();
                        }
                    }
                    None => {
                        index.insert(token.clone(), candidates.len());
                        candidates.push(Candidate {
                            token,
                            oauth,
                            origin: source.clone(),
                        });
                    }
                }
            }
        }
    }
    candidates
}

/// The script's choice: the first oauth-adjacent token, else the first match.
fn pick(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates
        .iter()
        .find(|candidate| candidate.oauth)
        .or_else(|| candidates.first())
}

fn store(target: &Path, token: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let scratch = target.with_file_name(format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("yandex_token"),
        std::process::id()
    ));
    {
        let mut file = fs::File::create(&scratch)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(token)?;
        file.write_all(b"\n")?;
    }
    fs::rename(&scratch, target)
}

/// Runs one extraction. Prints the outcome like the script does; errors are
/// returned for the caller to display.
pub fn extract(force: bool, explicit: Option<&Path>, config_dir: &Path) -> Result<(), String> {
    let sources = storage_sources(explicit);
    if sources.is_empty() {
        return Err(
            "No Luna Mod or Chromium-browser storage found. Pass the leveldb folder as an argument."
                .to_string(),
        );
    }
    let target = config_dir.join("yandex_token");
    if target.is_file() && !force {
        return Err(format!(
            "{} already exists. Re-run with --force to replace it.",
            target.display()
        ));
    }
    let candidates = collect_candidates(&sources);
    let Some(best) = pick(&candidates) else {
        return Err(
            "No Yandex token found. Log in to Yandex Music in Luna Mod or in a \
             Chromium-based browser first, then re-run this command."
                .to_string(),
        );
    };
    if candidates
        .iter()
        .filter(|candidate| candidate.oauth)
        .count()
        > 1
    {
        eprintln!("Warning: several oauth tokens found; storing the first match.");
    }
    store(&target, &best.token).map_err(|err| format!("Could not store the token: {err}"))?;
    let mode_note: &str = if cfg!(unix) { " (mode 0600)" } else { "" };
    let summary = format!(
        "Stored a {}-character token from {} in {}.{}",
        best.token.len(),
        best.origin.display(),
        target.display(),
        mode_note
    );
    println!("{summary}");
    println!("Volna reads it on the next Ctrl+W download, or export VOLNA_YANDEX_TOKEN.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn token(body: usize) -> Vec<u8> {
        let mut token = b"y0".to_vec();
        token.extend(std::iter::repeat_n(b'a', body));
        token
    }

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "volna-token-{name}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_y0_tokens_with_a_greedy_run() {
        let long = token(53);
        let mut data = b"prefix".to_vec();
        data.extend_from_slice(&long);
        // '!' is outside the token alphabet, so the greedy run stops here.
        data.extend_from_slice(b"!!");
        let found = find_tokens(&data);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, long);
        // A body shorter than the regex minimum is not a token.
        assert!(find_tokens(b"y0short").is_empty());
        // Exactly 30 body bytes qualifies.
        assert_eq!(find_tokens(&token(30)).len(), 1);
    }

    #[test]
    fn matches_do_not_overlap() {
        // "y0" inside a run does not start a second match.
        let mut data = b"y0".to_vec();
        data.extend_from_slice(b"y0");
        data.extend(std::iter::repeat_n(b'z', 40));
        assert_eq!(find_tokens(&data).len(), 1);
    }

    #[test]
    fn oauth_adjacent_token_wins_over_an_earlier_plain_one() {
        let dir = temp_dir("pick");
        let source = dir.join("leveldb");
        fs::create_dir_all(&source).unwrap();
        let plain = token(40);
        let oauth = token(40);
        let mut plain_file = b"noise".to_vec();
        plain_file.extend_from_slice(&plain);
        fs::write(source.join("a.ldb"), &plain_file).unwrap();
        let mut oauth_file = b"oauth".to_vec();
        oauth_file.extend_from_slice(&oauth);
        fs::write(source.join("b.ldb"), &oauth_file).unwrap();

        let candidates = collect_candidates(&[source]);
        assert_eq!(pick(&candidates).map(|c| &c.token), Some(&oauth));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn runs_over_the_accepted_length_are_skipped() {
        let dir = temp_dir("cap");
        let source = dir.join("leveldb");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.ldb"), token(300)).unwrap();
        assert!(collect_candidates(&[source]).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn store_writes_the_token_atomically() {
        let dir = temp_dir("store");
        let target = dir.join("nested").join("yandex_token");
        store(&target, b"y0abc").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"y0abc\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
