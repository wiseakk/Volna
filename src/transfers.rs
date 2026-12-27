//! Serial jobs across providers. Only pending work can be removed locally.
use crate::catalog::Row;
use std::collections::VecDeque;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum Job {
    Soulseek {
        peer: String,
        files: Vec<(String, u64)>,
    },
    Import {
        row: Row,
        source: PathBuf,
        destination: PathBuf,
    },
    #[cfg(not(feature = "soulseek-edition"))]
    Yandex { row: Row, destination: PathBuf },
}

impl Job {
    pub fn label(&self) -> String {
        match self {
            Self::Soulseek { peer, files } => {
                format!("Soulseek · {peer} · {} · {}", files.len(), files[0].0)
            }
            Self::Import { row, .. } => format!("Luna · {} — {}", row.artist, row.title),
            #[cfg(not(feature = "soulseek-edition"))]
            Self::Yandex { row, .. } => format!("Yandex · {} — {}", row.artist, row.title),
        }
    }
}

#[derive(Default, Debug)]
pub struct Transfers {
    pub active: Option<Job>,
    pub pending: VecDeque<Job>,
    pub history: VecDeque<String>,
    /// Track label and bytes received for the running Yandex download.
    #[cfg(not(feature = "soulseek-edition"))]
    pub yandex_progress: Option<(String, u64)>,
}

impl Transfers {
    pub fn add(&mut self, mut job: Job) -> bool {
        let mut queued = self.active.iter().chain(&self.pending);
        match &mut job {
            #[cfg(not(feature = "soulseek-edition"))]
            Job::Import { row, .. } | Job::Yandex { row, .. } => {
                if queued.any(|j| {
                    matches!(
                        j,
                        Job::Import { row: other, .. } | Job::Yandex { row: other, .. }
                        if row.id == other.id
                    )
                }) {
                    return false;
                }
            }
            #[cfg(feature = "soulseek-edition")]
            Job::Import { row, .. } => {
                if queued.any(|j| matches!(j, Job::Import { row: other, .. } if row.id == other.id))
                {
                    return false;
                }
            }
            Job::Soulseek { peer, files } => {
                for item in queued {
                    if let Job::Soulseek {
                        peer: other,
                        files: existing,
                    } = item
                        && other == peer
                    {
                        files.retain(|(path, _)| !existing.iter().any(|(name, _)| name == path));
                    }
                }
                if files.is_empty() {
                    return false;
                }
            }
        }
        self.pending.push_back(job);
        true
    }

    pub fn finish(&mut self, status: &str) {
        if let Some(job) = self.active.take() {
            self.history
                .push_front(format!("{status} · {}", job.label()));
            self.history.truncate(100);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn album_skips_inflight_and_pending_files() {
        let mut queue = Transfers::default();
        let job = |paths: Vec<&str>| Job::Soulseek {
            peer: "peer".into(),
            files: paths.into_iter().map(|p| (p.into(), 1)).collect(),
        };
        queue.active = Some(job(vec!["first"]));
        assert!(queue.add(job(vec!["first", "second"])));
        assert!(!queue.add(job(vec!["second"])));
        queue.finish("done");
        assert_eq!(queue.history.len(), 1);
        assert!(
            matches!(queue.pending.front(),Some(Job::Soulseek{files,..}) if files==&[("second".into(),1)])
        );
    }
}
