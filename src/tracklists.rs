//! Every album's track names, persisted per server, so an album page
//! still lists its whole tracklist with the server unreachable and an
//! album can be marked downloaded once every track on it is. See
//! docs/album-tracklists.md.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::subsonic::Song;

/// First line of every file; a different (or missing) version is a
/// cold start for that server, never a parse of the wrong shape.
const FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRow {
    pub id: String,
    pub title: String,
    pub artist: String,
}

/// One album, one file line. The album name sits once per line, not
/// once per track, because every track on it shares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tracklist {
    pub id: String,
    pub album: String,
    pub tracks: Vec<TrackRow>,
}

#[derive(Serialize, Deserialize)]
struct Header {
    wim_tracklists: u32,
}

#[derive(Default)]
struct ServerLists {
    albums: HashMap<String, Tracklist>,
    dirty: bool,
}

/// Every server's tracklists, loaded per server on first touch and
/// written back by `flush`. `dir: None` (no cache dir) still answers
/// from memory, it just never persists.
pub struct Store {
    dir: Option<PathBuf>,
    servers: Mutex<HashMap<String, ServerLists>>,
    revision: AtomicU64,
}

/// The process-wide store under `~/.cache/wim/tracklists`, shared by
/// the sync thread that fills it, the browse loader that reads it and
/// the main loop that marks complete albums.
pub fn global() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE
        .get_or_init(|| Store::in_dir(crate::cache::cache_dir().ok().map(|d| d.join("tracklists"))))
}

/// The store key for a server: the catalog's own `username@base_url`.
pub fn key(base_url: &str, username: &str) -> String {
    crate::cache::catalog_key(base_url, username)
}

/// Off the main thread at startup: reads every configured server's
/// tracklists, so the first complete-album pass does not parse them on
/// a frame, and drops files of servers no longer configured.
pub fn spawn_preload(servers: &[crate::config::NavidromeConfig]) {
    let keys: Vec<String> = servers.iter().map(crate::cache::server_key).collect();
    std::thread::spawn(move || {
        let store = global();
        for key in &keys {
            store.preload(key);
        }
        store.sweep_foreign(&keys);
    });
}

impl Store {
    pub fn in_dir(dir: Option<PathBuf>) -> Self {
        Store {
            dir,
            servers: Mutex::new(HashMap::new()),
            revision: AtomicU64::new(0),
        }
    }

    /// Moves whenever a tracklist is added or changes, so the main loop
    /// can recompute complete albums only when there is something new.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn with<T>(&self, key: &str, f: impl FnOnce(&mut ServerLists) -> T) -> T {
        let mut servers = self
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lists = servers
            .entry(key.to_string())
            .or_insert_with(|| ServerLists {
                albums: self.path(key).map(|p| load(&p)).unwrap_or_default(),
                dirty: false,
            });
        f(lists)
    }

    fn path(&self, key: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(dir.join(format!("{}.ndjson", crate::cache::digest_hex(key))))
    }

    /// Reads `key`'s file now, off whatever thread calls this, so the
    /// first lookup on the main thread is not the one that parses it.
    pub fn preload(&self, key: &str) {
        self.with(key, |_| ());
    }

    /// Records what `getAlbum` answered for `album_id`. An empty answer
    /// is not recorded: it says nothing about the album and would make
    /// it look complete with zero tracks.
    pub fn record(&self, key: &str, album_id: &str, songs: &[Song]) {
        if album_id.is_empty() || songs.is_empty() {
            return;
        }
        let list = Tracklist {
            id: album_id.to_string(),
            album: songs[0].album.clone(),
            tracks: songs
                .iter()
                .map(|s| TrackRow {
                    id: s.id.clone(),
                    title: s.title.clone(),
                    artist: s.artist.clone(),
                })
                .collect(),
        };
        let changed = self.with(key, |lists| {
            if lists.albums.get(album_id) == Some(&list) {
                return false;
            }
            lists.albums.insert(album_id.to_string(), list);
            lists.dirty = true;
            true
        });
        if changed {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn get(&self, key: &str, album_id: &str) -> Option<Tracklist> {
        self.with(key, |lists| lists.albums.get(album_id).cloned())
    }

    /// Which of `album_ids` this server has no tracklist for yet, in
    /// the order given.
    pub fn missing<'a>(&self, key: &str, album_ids: &[&'a str]) -> Vec<&'a str> {
        self.with(key, |lists| {
            album_ids
                .iter()
                .copied()
                .filter(|id| !lists.albums.contains_key(*id))
                .collect()
        })
    }

    /// Albums of servers already touched whose every track
    /// `downloaded` says is on disk.
    pub fn complete_albums(&self, downloaded: impl Fn(&str) -> bool) -> HashSet<String> {
        let servers = self
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        servers
            .values()
            .flat_map(|lists| lists.albums.values())
            .filter(|list| list.tracks.iter().all(|t| downloaded(&t.id)))
            .map(|list| list.id.clone())
            .collect()
    }

    /// Writes every server whose tracklists changed since the last
    /// flush. Atomic per file (temp then rename), 0600 in a 0700 dir,
    /// the catalog's own rules: no credentials in it, but it still maps
    /// out someone's library.
    pub fn flush(&self) -> Result<()> {
        let Some(dir) = self.dir.as_ref() else {
            return Ok(());
        };
        let pending: Vec<(String, String)> = {
            let mut servers = self
                .servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            servers
                .iter_mut()
                .filter(|(_, lists)| lists.dirty)
                .map(|(key, lists)| {
                    lists.dirty = false;
                    (key.clone(), body(&lists.albums))
                })
                .collect()
        };
        for (key, text) in pending {
            let Some(path) = self.path(&key) else {
                continue;
            };
            fs::create_dir_all(dir)?;
            crate::cache::restrict_dir_to_owner(dir)?;
            let tmp = path.with_extension("tmp");
            crate::cache::write_owner_only(&tmp, &text)
                .with_context(|| format!("writing {}", tmp.display()))?;
            fs::rename(&tmp, &path).with_context(|| format!("renaming into {}", path.display()))?;
        }
        Ok(())
    }

    /// Drops every file not belonging to one of `keys`, the same sweep
    /// the catalogs get.
    pub fn sweep_foreign(&self, keys: &[String]) -> usize {
        let Some(dir) = self.dir.as_ref() else {
            return 0;
        };
        let keep: Vec<String> = keys.iter().map(|k| crate::cache::digest_hex(k)).collect();
        crate::cache::sweep_foreign_catalogs_in(dir, &keep)
    }
}

/// Sorted by album id so an unchanged store writes the same bytes.
fn body(albums: &HashMap<String, Tracklist>) -> String {
    let mut lists: Vec<&Tracklist> = albums.values().collect();
    lists.sort_by(|a, b| a.id.cmp(&b.id));
    let mut text = serde_json::to_string(&Header {
        wim_tracklists: FORMAT,
    })
    .unwrap_or_default();
    text.push('\n');
    for list in lists {
        if let Ok(line) = serde_json::to_string(list) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

/// Lenient like the catalog: a missing or outdated file is empty, a
/// corrupt line costs that album and nothing else.
fn load(path: &Path) -> HashMap<String, Tracklist> {
    let Ok(file) = fs::File::open(path) else {
        return HashMap::new();
    };
    let mut lines = BufReader::new(file).lines().map_while(|l| l.ok());
    let current = lines
        .next()
        .and_then(|l| serde_json::from_str::<Header>(&l).ok())
        .is_some_and(|h| h.wim_tracklists == FORMAT);
    if !current {
        return HashMap::new();
    }
    lines
        .filter_map(|l| serde_json::from_str::<Tracklist>(&l).ok())
        .map(|list| (list.id.clone(), list))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("wim-tracklists-{tag}-{nanos}"))
    }

    fn song(id: &str, title: &str, album: &str) -> Song {
        Song {
            id: id.into(),
            title: title.into(),
            artist: "Bladee".into(),
            album: album.into(),
            duration: None,
            genres: Vec::new(),
        }
    }

    #[test]
    fn a_recorded_album_survives_a_restart() {
        let dir = scratch("restart");
        let store = Store::in_dir(Some(dir.clone()));
        store.record(
            "k",
            "al-1",
            &[
                song("s1", "HAHAH", "Spiderr"),
                song("s2", "Decay", "Spiderr"),
            ],
        );
        store.flush().unwrap();

        let reopened = Store::in_dir(Some(dir.clone()));
        let list = reopened.get("k", "al-1").expect("persisted");
        assert_eq!(list.album, "Spiderr");
        assert_eq!(
            list.tracks
                .iter()
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>(),
            ["HAHAH", "Decay"],
            "album order is kept"
        );
        assert!(reopened.get("other", "al-1").is_none(), "keyed per server");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_album_is_complete_only_when_every_track_is_downloaded() {
        let store = Store::in_dir(None);
        store.record(
            "k",
            "full",
            &[song("a", "a", "Full"), song("b", "b", "Full")],
        );
        store.record(
            "k",
            "half",
            &[song("c", "c", "Half"), song("d", "d", "Half")],
        );
        let on_disk = ["a", "b", "c"];
        let complete = store.complete_albums(|id| on_disk.contains(&id));
        assert_eq!(complete, HashSet::from(["full".to_string()]));
    }

    #[test]
    fn only_a_change_moves_the_revision_or_dirties_the_store() {
        let store = Store::in_dir(None);
        store.record("k", "al", &[song("a", "a", "A")]);
        let after_first = store.revision();
        store.record("k", "al", &[song("a", "a", "A")]);
        assert_eq!(store.revision(), after_first, "same answer, nothing new");
        store.record("k", "al", &[]);
        assert_eq!(
            store.revision(),
            after_first,
            "an empty answer is not recorded"
        );
        store.record("k", "al", &[song("a", "a", "A"), song("b", "b", "A")]);
        assert!(store.revision() > after_first);
    }

    #[test]
    fn missing_lists_only_unrecorded_albums() {
        let store = Store::in_dir(None);
        store.record("k", "have", &[song("a", "a", "A")]);
        assert_eq!(store.missing("k", &["have", "want"]), ["want"]);
    }

    #[test]
    fn an_outdated_or_corrupt_file_costs_only_what_is_unreadable() {
        let dir = scratch("corrupt");
        fs::create_dir_all(&dir).unwrap();
        let store = Store::in_dir(Some(dir.clone()));
        let path = store.path("k").unwrap();
        let good = r#"{"id":"al","album":"A","tracks":[{"id":"a","title":"a","artist":"x"}]}"#;
        fs::write(
            &path,
            format!("{{\"wim_tracklists\":1}}\nnot json\n{good}\n"),
        )
        .unwrap();
        assert!(store.get("k", "al").is_some());

        fs::write(&path, format!("{{\"wim_tracklists\":99}}\n{good}\n")).unwrap();
        assert!(Store::in_dir(Some(dir.clone())).get("k", "al").is_none());
        let _ = fs::remove_dir_all(dir);
    }

    /// The user's own budget: every album of a few-hundred-album
    /// library has to fit in about a megabyte.
    #[test]
    fn a_few_hundred_albums_stay_well_under_a_megabyte() {
        let store = Store::in_dir(None);
        for a in 0..400 {
            let songs: Vec<Song> = (0..14)
                .map(|t| {
                    song(
                        &format!("{a:022}{t:02}"),
                        "A Typical Song Title",
                        "Some Album Name",
                    )
                })
                .collect();
            store.record("k", &format!("album-{a:016}"), &songs);
        }
        let size = store.with("k", |lists| body(&lists.albums).len());
        assert!(size < 1 << 20, "{size} bytes");
    }
}
