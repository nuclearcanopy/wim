//! Remembers where you stopped in a Watch episode or movie, so playing it
//! again picks up there. Keyed by the catalog identity (`media_id` plus
//! `episode_id`), never by source or URL: a different release of the same
//! episode resumes at the same spot, and no signed link reaches the disk.
//! Stored as JSON in the state dir beside `state.toml`. A missing or
//! corrupt file reads as "nothing remembered".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::media::PlaybackIdentity;

/// Positions earlier than this are not worth resuming.
const MIN_RESUME_SECS: f64 = 15.0;
/// Within this many seconds of the end (or past 95%) counts as finished.
const FINISHED_TAIL_SECS: f64 = 60.0;
/// Seconds rewound on resume, so the scene is not entered cold.
const REWIND_SECS: f64 = 5.0;
const FLUSH_EVERY: Duration = Duration::from_secs(10);
/// Oldest entries are dropped beyond this many.
const MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    position_secs: f64,
    duration_secs: f64,
    updated_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    entries: BTreeMap<String, Entry>,
}

pub fn key(identity: &PlaybackIdentity) -> String {
    format!(
        "{}\u{1f}{}",
        identity.media_id,
        identity.episode_id.as_deref().unwrap_or("")
    )
}

fn default_path() -> Option<PathBuf> {
    crate::persistence::state_dir()
        .ok()
        .map(|d| d.join("watch_progress.json"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether `pos` of `duration` is a finished watch.
fn is_finished(pos: f64, duration: f64) -> bool {
    duration > 0.0 && (pos >= duration * 0.95 || duration - pos < FINISHED_TAIL_SECS)
}

pub struct WatchProgress {
    path: Option<PathBuf>,
    store: Store,
    current: Option<String>,
    /// A seek still owed to the episode that just started.
    pending_seek: Option<f64>,
    dirty: bool,
    last_flush: Instant,
}

impl WatchProgress {
    pub fn load() -> Self {
        Self::load_from(default_path())
    }

    fn load_from(path: Option<PathBuf>) -> Self {
        let store = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        WatchProgress {
            path,
            store,
            current: None,
            pending_seek: None,
            dirty: false,
            last_flush: Instant::now(),
        }
    }

    /// Saved position to resume `identity` from, rewound a little.
    pub fn resume_point(&self, identity: &PlaybackIdentity) -> Option<f64> {
        let e = self.store.entries.get(&key(identity))?;
        (e.position_secs >= MIN_RESUME_SECS).then(|| (e.position_secs - REWIND_SECS).max(0.0))
    }

    /// Follows what is playing: starts a new episode when the identity
    /// changes (`None` for anything that is not a Watch item).
    pub fn sync(&mut self, identity: Option<&PlaybackIdentity>) {
        if identity.map(key) != self.current {
            self.begin(identity);
        }
    }

    fn begin(&mut self, identity: Option<&PlaybackIdentity>) {
        self.flush();
        self.current = identity.map(key);
        self.pending_seek = identity.and_then(|i| self.resume_point(i));
    }

    /// Called every tick with the player's position. Returns a position to
    /// seek to, once, when the episode has loaded far enough to take it.
    pub fn tick(&mut self, pos: Option<f64>, duration: Option<f64>) -> Option<f64> {
        self.current.as_ref()?;
        let (Some(pos), Some(duration)) = (pos, duration) else {
            return None;
        };
        if let Some(target) = self.pending_seek.take() {
            if target < duration {
                return Some(target);
            }
        }
        self.record(pos, duration);
        if self.dirty && self.last_flush.elapsed() >= FLUSH_EVERY {
            self.flush();
        }
        None
    }

    fn record(&mut self, pos: f64, duration: f64) {
        let Some(key) = self.current.clone() else {
            return;
        };
        if is_finished(pos, duration) {
            self.dirty |= self.store.entries.remove(&key).is_some();
        } else if pos >= MIN_RESUME_SECS {
            let entry = Entry {
                position_secs: pos,
                duration_secs: duration,
                updated_unix: now_unix(),
            };
            if self.store.entries.get(&key) != Some(&entry) {
                self.store.entries.insert(key, entry);
                self.dirty = true;
            }
        }
    }

    /// Writes pending changes. Best effort: losing a position is not worth
    /// interrupting playback for.
    pub fn flush(&mut self) {
        self.last_flush = Instant::now();
        if !self.dirty {
            return;
        }
        self.dirty = false;
        if let Some(path) = self.path.clone() {
            let _ = self.write(&path);
        }
    }

    fn write(&mut self, path: &Path) -> anyhow::Result<()> {
        while self.store.entries.len() > MAX_ENTRIES {
            let oldest = self
                .store
                .entries
                .iter()
                .min_by_key(|(_, e)| e.updated_unix)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.store.entries.remove(&k),
                None => break,
            };
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::fsutil::atomic_write(path, serde_json::to_string(&self.store)?.as_bytes())
    }
}

impl Drop for WatchProgress {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(media: &str, ep: Option<&str>) -> PlaybackIdentity {
        PlaybackIdentity {
            media_id: media.into(),
            episode_id: ep.map(Into::into),
            source_id: "src-1".into(),
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wim-wp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("watch_progress.json")
    }

    #[test]
    fn position_survives_a_restart_and_rewinds() {
        let path = tmp("roundtrip");
        let ep = id("tt1", Some("tt1:1:2"));
        let mut wp = WatchProgress::load_from(Some(path.clone()));
        wp.sync(Some(&ep));
        assert_eq!(wp.tick(Some(600.0), Some(2400.0)), None);
        wp.flush();

        let mut again = WatchProgress::load_from(Some(path));
        // a different source of the same episode still resumes
        let other_src = PlaybackIdentity {
            source_id: "other".into(),
            ..ep.clone()
        };
        again.sync(Some(&other_src));
        assert_eq!(again.tick(Some(0.0), Some(2400.0)), Some(595.0));
        // the seek is handed out once, and the 0s start is not recorded
        assert_eq!(again.tick(Some(595.0), Some(2400.0)), None);
        // playback then continues from there, so the saved spot moves with it
        assert_eq!(again.resume_point(&ep), Some(590.0));
    }

    #[test]
    fn episodes_are_independent() {
        let mut wp = WatchProgress::load_from(None);
        wp.sync(Some(&id("tt1", Some("a"))));
        wp.tick(Some(100.0), Some(2400.0));
        assert!(wp.resume_point(&id("tt1", Some("b"))).is_none());
        assert!(wp.resume_point(&id("tt1", None)).is_none());
    }

    #[test]
    fn finished_and_barely_started_are_not_kept() {
        let mut wp = WatchProgress::load_from(None);
        let ep = id("m", None);
        wp.sync(Some(&ep));
        wp.tick(Some(5.0), Some(5000.0));
        assert!(wp.resume_point(&ep).is_none());
        wp.tick(Some(1000.0), Some(5000.0));
        assert!(wp.resume_point(&ep).is_some());
        wp.tick(Some(4990.0), Some(5000.0));
        assert!(wp.resume_point(&ep).is_none());
    }

    #[test]
    fn corrupt_or_missing_state_is_nothing_remembered() {
        let path = tmp("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let wp = WatchProgress::load_from(Some(path));
        assert!(wp.resume_point(&id("x", None)).is_none());
        let wp = WatchProgress::load_from(Some(PathBuf::from("/nonexistent/wp.json")));
        assert!(wp.resume_point(&id("x", None)).is_none());
    }

    #[test]
    fn non_watch_items_record_nothing() {
        let mut wp = WatchProgress::load_from(None);
        wp.sync(None);
        assert_eq!(wp.tick(Some(900.0), Some(2400.0)), None);
        assert!(wp.store.entries.is_empty());
    }
}
