//! Persistent, library-independent starred track IDs. Loading never writes to disk.
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Upper bound for riding out a transient lock clash; see [`Favorites::toggle`].
const LOCK_RETRY_BUDGET: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub struct Favorites {
    ids: BTreeSet<String>,
}

impl Favorites {
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "favorites path is not a regular file",
                ));
            }
            Ok(_) => {}
        }
        let bytes = fs::read(path)?;
        let ids = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self { ids })
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
    pub fn len(&self) -> usize {
        self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Toggle against the latest committed file, not a possibly stale UI snapshot.
    /// No scan of the current library: favorites on removable media must survive.
    pub fn toggle(&mut self, path: &Path, id: &str) -> io::Result<bool> {
        self.update(path, |ids| {
            if ids.remove(id) {
                false
            } else {
                ids.insert(id.to_owned());
                true
            }
        })
    }

    pub fn follow_renames(&mut self, path: &Path, renamed: &[(String, String)]) -> io::Result<()> {
        if !renamed.iter().any(|(old, _)| self.contains(old)) {
            return Ok(());
        }
        self.update(path, |ids| {
            for (old, new) in renamed {
                if ids.remove(old) {
                    ids.insert(new.clone());
                }
            }
        })
    }

    fn update<T>(
        &mut self,
        path: &Path,
        apply: impl FnOnce(&mut BTreeSet<String>) -> T,
    ) -> io::Result<T> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Keep this separate lock file: renaming the data file replaces its inode.
        let lock = private_file()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(sibling(path, ".lock"))?;
        // Never block the interactive UI behind a slow writer, but ride out the
        // brief clashes: a child forked while this descriptor is open inherits
        // it until it execs (close-on-exec fires at exec, not at fork), holding
        // the flock past our own drop, and a second instance's write takes
        // milliseconds. The budget is bounded so a stuck holder still errors.
        let mut waited = Duration::ZERO;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if waited < LOCK_RETRY_BUDGET => {
                    std::thread::sleep(Duration::from_millis(1));
                    waited += Duration::from_millis(1);
                }
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        let mut latest = Self::load(path)?;
        let active = apply(&mut latest.ids);
        let mut bytes = serde_json::to_vec_pretty(&latest.ids).map_err(io::Error::other)?;
        bytes.push(b'\n');
        replace(path, &bytes)?;
        *self = latest;
        Ok(active)
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn private_file() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut opts = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Stage in a new file beside the destination, never truncating an existing file.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let (tmp, mut file) = loop {
        let n = SERIAL.fetch_add(1, Ordering::Relaxed);
        let tmp = sibling(path, &format!(".tmp.{}.{n}", std::process::id()));
        match private_file().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = written.and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let name = format!(
                    "volna-favorites-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                );
                let dir = std::env::temp_dir().join(name);
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("test directory: {e}"),
                }
            }
        }
        fn path(&self) -> PathBuf {
            self.0.join("data").join("favorites.json")
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn restart_and_unstar_without_reading_or_creating_a_music_file() {
        let sandbox = Sandbox::new();
        let path = sandbox.path();
        let track = "local:/not-mounted/Исполнитель/тре\"к.flac";
        let mut favorites = Favorites::load(&path).unwrap();
        assert!(favorites.is_empty());
        assert!(!path.parent().unwrap().exists());
        assert!(favorites.toggle(&path, track).unwrap());
        let mut fresh = Favorites::load(&path).unwrap();
        assert_eq!(fresh.len(), 1);
        assert!(fresh.contains(track));
        assert!(!fresh.toggle(&path, track).unwrap());
        assert!(Favorites::load(&path).unwrap().is_empty());
    }

    #[test]
    fn retains_disconnected_ids_and_updates_from_other_running_instances() {
        let sandbox = Sandbox::new();
        let path = sandbox.path();
        let mut a = Favorites::default();
        let mut b = Favorites::default();
        a.toggle(&path, "local:/offline/track").unwrap();
        b.toggle(&path, "local:/online/track").unwrap();
        let both = Favorites::load(&path).unwrap();
        assert_eq!(both.len(), 2);
        assert!(both.contains("local:/offline/track"));
        assert!(!a.toggle(&path, "local:/offline/track").unwrap());
        assert!(
            Favorites::load(&path)
                .unwrap()
                .contains("local:/online/track")
        );
    }

    #[test]
    fn damaged_file_remains_byte_for_byte_and_memory_is_not_committed() {
        let sandbox = Sandbox::new();
        let path = sandbox.path();
        let mut favorites = Favorites::default();
        favorites.toggle(&path, "existing").unwrap();
        for bad in [b"not json".as_slice(), b"{}", b"[true]"] {
            fs::write(&path, bad).unwrap();
            assert_eq!(
                Favorites::load(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(favorites.toggle(&path, "new").is_err());
            assert_eq!(fs::read(&path).unwrap(), bad);
            assert!(favorites.contains("existing"));
            assert!(!favorites.contains("new"));
        }
    }

    #[test]
    fn cannot_save_does_not_change_live_favorites() {
        let sandbox = Sandbox::new();
        let mut favorites = Favorites::default();
        let path = sandbox.path();
        favorites.toggle(&path, "known").unwrap();
        let invalid = path.join("not-a-directory");
        assert!(favorites.toggle(&invalid, "new").is_err());
        assert!(favorites.contains("known"));
        assert!(!favorites.contains("new"));
        assert_eq!(Favorites::load(&path).unwrap().len(), 1);
    }

    #[test]
    fn on_disk_ids_are_deduplicated_and_written_in_stable_order() {
        let sandbox = Sandbox::new();
        let path = sandbox.path();
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, br#"["z","b","z"]"#).unwrap();
        let mut favorites = Favorites::load(&path).unwrap();
        assert_eq!(favorites.len(), 2);
        favorites.toggle(&path, "a").unwrap();
        let ids: Vec<String> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(ids, ["a", "b", "z"]);
    }
}
