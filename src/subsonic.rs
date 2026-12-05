//! Hand-rolled Subsonic API client (targets Navidrome). The handful of
//! existing subsonic crates are unmaintained/incomplete, and the surface
//! we need (ping, catalog browsing, playlists, stream urls) is small enough that
//! owning it directly is simpler than fighting someone else's types.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use md5::{Digest, Md5};
use rand::Rng;
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::config::NavidromeConfig;

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "wim";

/// ureq's own default is 1 idle connection per host, so a fan-out of
/// concurrent requests pools exactly one of them and every later call
/// pays a fresh tcp+tls handshake; this keeps the whole artist-page
/// fan-out (plus cover art and search) on warm, reused connections.
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 16;

/// Stall bounds for every API client. `timeout_read` is per read, so a
/// slow-but-moving transfer is fine; a black-holing server is not
/// allowed to pin a worker thread (and the search worker that joins
/// them) forever.
pub(crate) const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Request-layer retry for transient transport failures: the classic
/// stale keep-alive (Navidrome drops idle pooled sockets and the next
/// request on one dies instantly), a dns blip, a refused connect.
/// Only *fast* failures retry: one that already cost `RETRY_FAST_FAIL`
/// is a slow link or a black hole where another attempt stacks latency
/// instead of helping, and timeouts never retry at all (a connect
/// timeout is 10s, a read timeout 30s; the sync layer's probe cadence
/// owns recovering from those). Worst case added latency is under
/// ~1.75s and only for fast-failing transport errors.
const RETRY_MAX_ATTEMPTS: u32 = 3;

const RETRY_FAST_FAIL: Duration = Duration::from_secs(1);

/// Base of the gap before the *second* retry (the first is immediate:
/// a stale socket fails instantly and a fresh connection is already
/// the fix). Jittered 1x..2x by `retry_gap` so the 8-way album
/// fan-out does not synchronize its retries against a recovering
/// server.
const RETRY_GAP: Duration = Duration::from_millis(250);

/// A real cover is well under this; a hostile server must not be able to
/// make decode allocate without bound.
const MAX_COVER_BYTES: u64 = 32 << 20;

/// How many `getAlbum` requests an artist fetch runs at once. Subsonic
/// has no single call for every song by an artist (see
/// `stream_artist_tracks`), so it is one request per album; 8 hides
/// nearly all the latency without opening a socket per album.
const ALBUM_FETCH_CONCURRENCY: usize = 8;

/// `getAlbumList2`'s per-page cap per the subsonic spec.
const ALBUM_PAGE_SIZE: usize = 500;

/// How many catalog pages `all_albums` has in flight at once. Lower
/// than `ALBUM_FETCH_CONCURRENCY` because each page is 500 albums of
/// json, and because every launch pays this against every configured
/// server at the same time.
const ALBUM_PAGE_CONCURRENCY: usize = 4;

/// How long a cached navigation answer (a tracklist, an album's year,
/// an artist's album list, a bio) may be served from memory. The sync
/// interval itself rather than a literal equal to it: this is the
/// backstop for what a catalog listing cannot see (a track added to an
/// album that already existed), so docs/startup-cache.md's "worst
/// case: 45 seconds" holds only while the two are one number.
const NAV_CACHE_TTL: Duration = crate::catalog::AUTO_SYNC_INTERVAL;

/// Cached navigation answers per server. 256 covers any plausible
/// browsing session (an album tracklist each) and bounds what a day-
/// long session can hold.
const NAV_CACHE_CAPACITY: usize = 256;

/// One cached response, with when it was fetched.
struct CachedResponse {
    at: Instant,
    value: serde_json::Value,
}

/// Request-keyed navigation responses plus the catalog fingerprints
/// that invalidate them. Insertion-ordered keys so the cap evicts the
/// oldest entry rather than an arbitrary one.
#[derive(Default)]
struct NavCache {
    entries: HashMap<String, CachedResponse>,
    order: Vec<String>,
    /// Per catalog endpoint, a digest of the ids it last answered with
    /// (see `catalog_fingerprint`). A change means the server's
    /// catalog moved under us, so every cached tracklist for it is
    /// suspect and goes immediately rather than waiting out its ttl.
    fingerprints: HashMap<&'static str, String>,
}

impl NavCache {
    fn get(&self, key: &str) -> Option<serde_json::Value> {
        let hit = self.entries.get(key)?;
        (hit.at.elapsed() < NAV_CACHE_TTL).then(|| hit.value.clone())
    }

    fn put(&mut self, key: String, value: serde_json::Value) {
        self.order.retain(|k| k != &key);
        self.order.push(key.clone());
        self.entries.insert(
            key,
            CachedResponse {
                at: Instant::now(),
                value,
            },
        );
        while self.order.len() > NAV_CACHE_CAPACITY {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

/// Navigation caches keyed by `username@base_url`, so every `Client`
/// built for one server shares one: the catalog sync builds a fresh
/// client per pass, and it is the thing that knows the catalog
/// changed, while the clients the corpus hands to the ui live for the
/// whole session. Holds parsed responses and id digests only, never a
/// credential (see docs/security.md).
static NAV_CACHES: OnceLock<Mutex<HashMap<String, Arc<Mutex<NavCache>>>>> = OnceLock::new();

fn nav_cache_for(username: &str, base_url: &str) -> Arc<Mutex<NavCache>> {
    let registry = NAV_CACHES.get_or_init(|| Mutex::new(HashMap::new()));
    let key = format!("{username}@{base_url}");
    let Ok(mut registry) = registry.lock() else {
        // a poisoned registry means some thread panicked holding it;
        // an unshared cache is still correct, just not shared.
        return Arc::new(Mutex::new(NavCache::default()));
    };
    registry.entry(key).or_default().clone()
}

/// Order-independent digest of whatever ids a catalog endpoint
/// answered with: the cheapest "did this server's catalog change"
/// signal available without the server telling us.
fn catalog_fingerprint(ids: impl Iterator<Item = impl AsRef<str>>) -> String {
    let mut sorted: Vec<String> = ids.map(|id| id.as_ref().to_string()).collect();
    sorted.sort_unstable();
    let mut hasher = Md5::new();
    for id in sorted {
        hasher.update(id.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

/// Album and artist ids for the rows a response mentioned, per server.
///
/// Album and artist identity in this app is otherwise name-based:
/// `SearchItem` carries them as display strings, so two same-titled
/// albums by one artist collapse and a split credit ("Bladee & Ecco2k")
/// rolls up under neither. The ids that fix that cannot live on
/// `SearchItem` yet, because every variant literal would have to be
/// widened and several are in main.rs; see docs/identity.md. They live
/// here instead and are reached through the `Arc<Client>` every remote
/// item already carries.
///
/// Only ever learns. A song's album is an immutable server fact, so a
/// later response restates it rather than contradicting it, and a
/// re-tag on the server overwrites the one entry it moved. Unbounded
/// on purpose: three ids per song is ~200 bytes, so even a session
/// that browsed all 40k songs of a library costs single-digit MB,
/// against a corpus of the same rows that costs far more; and evicting
/// an entry would quietly move a cover's key (see `coverart::Key`).
#[derive(Default)]
struct IdIndex {
    song_album: HashMap<String, String>,
    song_artist: HashMap<String, String>,
    album_artist: HashMap<String, String>,
}

/// A usable id from a response object: absent, empty, and subsonic's
/// `"-1"` ("no such id", see `parse_artist_info`) all read as unknown
/// rather than as an id that will never match anything.
fn id_field<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty() && *id != "-1")
}

impl IdIndex {
    /// Learns from a song array: `search3`, `getAlbum`, `getPlaylist`,
    /// `getStarred2` and `getTopSongs` all carry `albumId`/`artistId`
    /// per entry alongside the display names.
    fn learn_songs(&mut self, arr: Option<&serde_json::Value>) {
        for song in arr.and_then(|a| a.as_array()).into_iter().flatten() {
            let Some(id) = id_field(song, "id") else {
                continue;
            };
            if let Some(album) = id_field(song, "albumId") {
                self.song_album.insert(id.to_string(), album.to_string());
            }
            if let Some(artist) = id_field(song, "artistId") {
                self.song_artist.insert(id.to_string(), artist.to_string());
            }
        }
    }

    /// Learns from an ID3 album array (`getAlbumList2`, `search3`),
    /// whose entries carry the credited artist's id.
    fn learn_albums(&mut self, arr: Option<&serde_json::Value>) {
        for album in arr.and_then(|a| a.as_array()).into_iter().flatten() {
            let (Some(id), Some(artist)) = (id_field(album, "id"), id_field(album, "artistId"))
            else {
                continue;
            };
            self.album_artist.insert(id.to_string(), artist.to_string());
        }
    }

    /// Both halves of a `search3` envelope. Kept here rather than
    /// folded into `Client::song_rows`/`album_rows` so the pure
    /// `parse_search3_response` stays the one thing that builds the
    /// rows.
    fn learn_search3(&mut self, v: &serde_json::Value) {
        let r = v.get("searchResult3");
        self.learn_songs(r.and_then(|r| r.get("song")));
        self.learn_albums(r.and_then(|r| r.get("album")));
    }
}

/// Id indexes keyed by base url, shared by every `Client` for that
/// server for the same reason `NAV_CACHES` is: the background catalog
/// sync builds a fresh client per pass and is what learns most of
/// these, while the clients the corpus hands the ui live for the whole
/// session. Keyed by url alone, not `username@url`: two accounts on
/// one server see different playlists but the same album ids.
static ID_INDEXES: OnceLock<Mutex<HashMap<String, Arc<RwLock<IdIndex>>>>> = OnceLock::new();

fn id_index_for(base_url: &str) -> Arc<RwLock<IdIndex>> {
    let registry = ID_INDEXES.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut registry) = registry.lock() else {
        // same stance as `nav_cache_for`: an unshared index is still
        // correct, it just learns less.
        return Arc::new(RwLock::new(IdIndex::default()));
    };
    registry.entry(base_url.to_string()).or_default().clone()
}

/// Cheap to clone (ureq's `Agent` is `Arc`-backed internally); every
/// remote `SearchItem` carries an `Arc<Client>` so playback can later
/// resolve to the right server's stream url without the app needing a
/// separate "active server" concept to track.
#[derive(Clone)]
pub struct Client {
    base_url: String,
    username: String,
    /// Wiped on drop. Subsonic auth is `md5(password + salt)` with a
    /// fresh salt per request, so the cleartext has to stay resident
    /// for the whole session; zeroizing at least keeps it out of
    /// freed heap pages, core dumps, and swap afterwards. It is still
    /// cleartext in config.toml (0600) and passes through the raw
    /// TOML string on load, so this narrows the window, not the
    /// storage; see docs/security.md.
    password: Zeroizing<String>,
    agent: ureq::Agent,
    /// Client-side `stream` overrides; `None` means "let the server's
    /// own configured transcoding profile decide," the default.
    max_bitrate_kbps: Option<u32>,
    transcode_format: Option<String>,
    /// Shared with every other `Client` for the same server; see
    /// `NAV_CACHES`.
    nav_cache: Arc<Mutex<NavCache>>,
    /// Shared the same way; see `ID_INDEXES`.
    ids: Arc<RwLock<IdIndex>>,
}

impl std::fmt::Debug for Client {
    /// Hand-written so the password never ends up in a `{:?}` log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &safe_server_identity(&self.base_url))
            .field("username", &self.username)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Artist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artist: String,
}

#[derive(Debug, Clone)]
pub struct Song {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    // parsed for fidelity to the api response but not read anywhere
    // yet; same documented gap as LocalTrack::duration_secs (see
    // library.rs): SearchItem::Song doesn't carry duration either.
    pub duration: Option<u32>,
    /// Every genre tag the server has for this track, in server order
    /// (empty when untagged). Navidrome reports both a legacy single
    /// `genre` string and a multi-valued `genres` array; see
    /// `parse_genres`. The only genre source the suggestion engine
    /// has, so it is as good as the server's tags and no better.
    pub genres: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Playlist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct AlbumDetails {
    pub year: Option<u32>,
    pub songs: Vec<Song>,
}

#[derive(Debug, Clone)]
pub struct ArtistAlbum {
    pub id: String,
    /// `getArtist` already carries every album name, so the artist
    /// view's ALBUMS column renders off one round trip instead of
    /// waiting on a `getAlbum` per album to learn the names.
    pub name: String,
    /// `None` sorts last rather than first; an unknown release date
    /// shouldn't jump to the front of a chronological listing.
    pub year: Option<u32>,
}

/// One album's tracks from an artist fetch. `index` is the album's
/// slot in the chronological album list it came from, because parallel
/// fetches complete out of order.
#[derive(Debug, Clone)]
pub struct ArtistAlbumTracks {
    pub index: usize,
    /// Which album these songs are from. `browse::Loader` keys off
    /// `index` into the album list it already has, so nothing reads
    /// this yet; it stays because an event that says only "some
    /// album's songs" is a worse thing to hand a consumer.
    pub album: ArtistAlbum,
    pub songs: Vec<Song>,
}

/// Progress events from `stream_artist_tracks`, in arrival order.
#[derive(Debug, Clone)]
pub enum ArtistLoad {
    /// Best-effort, `None` when the server has no biography.
    Bio(Option<String>),
    Album(ArtistAlbumTracks),
    /// Every album fetch is done. `failed` counts the albums whose
    /// tracks could not be fetched (one unreadable album is not worth
    /// a toast, but a page where *every* album failed is not an empty
    /// artist either). Sent once, by the last worker to finish (or
    /// immediately for an artist with no albums).
    Finished {
        failed: usize,
    },
}

/// `getArtistInfo2`, both halves. The `similarArtist` list is
/// last.fm's own similarity graph proxied by the server, which is the
/// only cross-artist signal available without any collaborative data
/// of our own; see docs/suggestions.md.
#[derive(Debug, Default, Clone)]
pub struct ArtistInfo {
    pub biography: Option<String>,
    /// Ranked most-similar-first by last.fm. Entries the server
    /// doesn't have in the library come back with no usable id (or
    /// `"-1"`), so consumers match on `name` and intersect against
    /// what is actually indexed rather than trusting the id.
    pub similar_artists: Vec<Artist>,
}

#[derive(Debug, Default, Clone)]
pub struct SearchResult {
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub songs: Vec<Song>,
}

impl Client {
    /// For grouping corpus items by which server they came from (the
    /// on-demand index breakdown); not used for any request itself.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Half of the identity of a persisted catalog (`cache.rs`): two
    /// accounts on one server don't see the same playlists, so the
    /// username is part of which catalog is whose.
    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn new(cfg: &NavidromeConfig) -> anyhow::Result<Self> {
        let base_url = normalize_url(&cfg.url);
        Ok(Client {
            nav_cache: nav_cache_for(&cfg.username, &base_url),
            ids: id_index_for(&base_url),
            base_url,
            username: cfg.username.clone(),
            password: Zeroizing::new(cfg.resolve_password()?),
            agent: ureq::AgentBuilder::new()
                .max_idle_connections_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
                .timeout_connect(HTTP_CONNECT_TIMEOUT)
                .timeout_read(HTTP_IO_TIMEOUT)
                .timeout_write(HTTP_IO_TIMEOUT)
                .build(),
            max_bitrate_kbps: cfg.max_bitrate_kbps,
            transcode_format: cfg.transcode_format.clone(),
        })
    }

    /// Whether this client is already the one `cfg` describes, so a
    /// caller holding live clients can reuse one instead of building
    /// another. `Client::new` re-reads `password_file` off disk and
    /// starts with a cold connection pool, which is the whole 1.94s to
    /// 375ms difference this codebase already paid for once.
    ///
    /// Stream options are part of identity, not just username and url:
    /// a client carries `max_bitrate_kbps` and `transcode_format` into
    /// every stream url it builds, and `open_starred_view`'s items get
    /// played. Matching on identity alone would let a client built
    /// before a bitrate change go on streaming at the old setting.
    pub fn matches(&self, cfg: &NavidromeConfig) -> bool {
        self.base_url == normalize_url(&cfg.url)
            && self.username == cfg.username
            && self.max_bitrate_kbps == cfg.max_bitrate_kbps
            && self.transcode_format == cfg.transcode_format
    }

    /// Subsonic token auth: `t = md5(password + salt)`, random `s` per
    /// request, so the plaintext password never goes over the wire (only
    /// matters if the server isn't behind TLS; harmless either way).
    fn auth_params(&self) -> Vec<(String, String)> {
        let salt: String = {
            let mut rng = rand::thread_rng();
            (0..12)
                .map(|_| rng.sample(rand::distributions::Alphanumeric) as char)
                .collect()
        };
        let mut hasher = Md5::new();
        hasher.update(self.password.as_bytes());
        hasher.update(salt.as_bytes());
        let token = format!("{:x}", hasher.finalize());

        vec![
            ("u".into(), self.username.clone()),
            ("t".into(), token),
            ("s".into(), salt),
            ("v".into(), API_VERSION.into()),
            ("c".into(), CLIENT_NAME.into()),
            ("f".into(), "json".into()),
        ]
    }

    /// The authenticated request itself, unsent. Shared so nothing can
    /// reach an endpoint with different auth than `get` does; its url
    /// carries `u=`, the token and the salt, so it must not be
    /// formatted into anything (see `request_failed`).
    fn request(&self, endpoint: &str, extra: &[(&str, &str)]) -> ureq::Request {
        let url = format!("{}/rest/{endpoint}", self.base_url);
        let mut req = self.agent.get(&url);
        for (k, v) in self.auth_params() {
            req = req.query(&k, &v);
        }
        for (k, v) in extra {
            req = req.query(k, v);
        }
        req
    }

    /// Every read funnels through here, so the retry in
    /// `get_with_retries` covers catalog sync, browse opens, search3,
    /// enrichment and cover art at once without any higher layer
    /// stacking retries on top (a 60-request sync pass must not become
    /// up to 180 per interval while a server is down).
    fn get(&self, endpoint: &str, extra: &[(&str, &str)]) -> anyhow::Result<serde_json::Value> {
        self.get_with_retries(endpoint, extra)
    }

    /// The attempt loop of `get`. Retries only what `should_retry`
    /// blesses (fast transport failures, never `star`/`unstar`);
    /// everything else fails exactly as `get_once` reports it.
    fn get_with_retries(
        &self,
        endpoint: &str,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<serde_json::Value> {
        let mut attempt = 1u32;
        loop {
            let started = Instant::now();
            match self.get_once(endpoint, extra) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let failure = e.downcast_ref::<NetError>().map(NetError::failure);
                    if attempt >= RETRY_MAX_ATTEMPTS
                        || !should_retry(failure, endpoint, started.elapsed())
                    {
                        return Err(e);
                    }
                    if attempt > 1 {
                        thread::sleep(retry_gap(attempt, rand::thread_rng().gen()));
                    }
                    attempt += 1;
                }
            }
        }
    }

    /// One attempt at `get`: the request, the transport-error mapping
    /// and the envelope check. Split out from `get_with_retries` so
    /// the retry policy reads as its own small loop.
    fn get_once(
        &self,
        endpoint: &str,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<serde_json::Value> {
        let response = self
            .request(endpoint, extra)
            .call()
            .map_err(|e| request_failed(endpoint, e))?;
        let body: SubsonicEnvelope = crate::safenet::json_capped(response, 256 << 20)?;
        if body.subsonic_response.status != "ok" {
            let msg = body
                .subsonic_response
                .error
                .map(|e| match e.code {
                    Some(code) => format!("subsonic error {code}: {}", e.message),
                    None => format!("subsonic error: {}", e.message),
                })
                .unwrap_or_else(|| "unknown subsonic error".into());
            anyhow::bail!("{msg}");
        }
        Ok(serde_json::to_value(body.subsonic_response)?)
    }

    /// `get` for the listings a navigation hit is made of, served from
    /// memory while an answer younger than `NAV_CACHE_TTL` is around.
    /// Only ever used for idempotent reads whose answer is the same
    /// for every caller; the catalog endpoints deliberately stay
    /// uncached, since they are the invalidation signal and the thing
    /// asking for them is the sync that wants fresh data.
    fn get_cached(
        &self,
        endpoint: &str,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<serde_json::Value> {
        let key = extra.iter().fold(endpoint.to_string(), |mut key, (k, v)| {
            key.push('\u{1f}');
            key.push_str(k);
            key.push('=');
            key.push_str(v);
            key
        });
        if let Some(hit) = self.nav_cache.lock().ok().and_then(|c| c.get(&key)) {
            return Ok(hit);
        }
        let value = self.get(endpoint, extra)?;
        if let Ok(mut cache) = self.nav_cache.lock() {
            cache.put(key, value.clone());
        }
        Ok(value)
    }

    /// Drops every cached navigation answer for this server. The
    /// recovery hook when a server comes back from being unreachable:
    /// an outage can outlive `NAV_CACHE_TTL`, and
    /// `invalidate_on_catalog_change` only fires on catalog-visible
    /// changes, so otherwise views could keep serving answers from
    /// before the outage until the ttl caught up.
    pub fn drop_nav_cache(&self) {
        if let Ok(mut cache) = self.nav_cache.lock() {
            cache.clear();
        }
    }

    /// Drops every cached navigation answer for this server when
    /// `ids` differ from what the same endpoint answered last time.
    /// Called from the catalog endpoints, which is what makes the
    /// background sync the invalidation path rather than the ttl
    /// alone.
    fn invalidate_on_catalog_change(
        &self,
        endpoint: &'static str,
        ids: impl Iterator<Item = impl AsRef<str>>,
    ) {
        let fingerprint = catalog_fingerprint(ids);
        let Ok(mut cache) = self.nav_cache.lock() else {
            return;
        };
        match cache.fingerprints.insert(endpoint, fingerprint.clone()) {
            // first catalog fetch of the process: nothing cached yet
            // from before it, so there is nothing to drop.
            None => {}
            Some(previous) if previous == fingerprint => {}
            Some(_) => cache.clear(),
        }
    }

    /// Updates this server's id index. A poisoned lock is ignored: a
    /// learned id only ever sharpens a join that still has a name
    /// fallback, so it is never a correctness requirement.
    fn learn(&self, f: impl FnOnce(&mut IdIndex)) {
        if let Ok(mut ids) = self.ids.write() {
            f(&mut ids);
        }
    }

    /// `parse_song_array` plus the id bookkeeping, so no endpoint can
    /// parse a song array and silently drop what its ids said. Every
    /// song array in this file goes through here or `learn_search3`.
    fn song_rows(&self, arr: Option<&serde_json::Value>) -> Vec<Song> {
        self.learn(|ids| ids.learn_songs(arr));
        parse_song_array(arr)
    }

    /// `parse_album_array` plus the id bookkeeping; see `song_rows`.
    fn album_rows(&self, arr: Option<&serde_json::Value>) -> Vec<Album> {
        self.learn(|ids| ids.learn_albums(arr));
        parse_album_array(arr)
    }

    /// The album a song belongs to, by the server's own id, when some
    /// response has said so. `None` means nothing has told us yet,
    /// which is every caller's cue to fall back to names rather than
    /// to treat the track as album-less; see `IdIndex`.
    pub fn album_of_song(&self, song_id: &str) -> Option<String> {
        self.ids.read().ok()?.song_album.get(song_id).cloned()
    }

    /// The artist a song is credited to, by id. Navidrome reports the
    /// primary credited artist here, which is what makes a split
    /// credit ("Bladee & Ecco2k") roll up under a real artist instead
    /// of under a name no artist row has.
    pub fn artist_of_song(&self, song_id: &str) -> Option<String> {
        self.ids.read().ok()?.song_artist.get(song_id).cloned()
    }

    /// The artist an album is credited to, by id.
    pub fn artist_of_album(&self, album_id: &str) -> Option<String> {
        self.ids.read().ok()?.album_artist.get(album_id).cloned()
    }

    /// Records an album's artist learned somewhere other than a live
    /// response: the persisted catalog replays its rows through here
    /// so a cold start has the ids before the first sync lands (see
    /// `cache::load_catalog`).
    pub fn remember_album_artist(&self, album_id: &str, artist_id: &str) {
        if album_id.is_empty() || artist_id.is_empty() {
            return;
        }
        if let Ok(mut ids) = self.ids.write() {
            ids.album_artist
                .insert(album_id.to_string(), artist_id.to_string());
        }
    }

    /// Seeds what a response would have taught about one song, for
    /// tests with no server to answer. `remember_album_artist` has a
    /// live caller (the persisted catalog); this half never does,
    /// because song links only ever arrive from a response.
    #[cfg(test)]
    pub fn remember_song(&self, song_id: &str, album_id: &str, artist_id: &str) {
        self.learn(|ids| {
            if !album_id.is_empty() {
                ids.song_album
                    .insert(song_id.to_string(), album_id.to_string());
            }
            if !artist_id.is_empty() {
                ids.song_artist
                    .insert(song_id.to_string(), artist_id.to_string());
            }
        });
    }

    pub fn ping(&self) -> anyhow::Result<()> {
        self.get("ping", &[])?;
        Ok(())
    }

    /// `ping`, classified instead of flattened. `ping` stays for the
    /// callers that only need pass/fail; the profile manager needs the
    /// difference, because "fix your password" and "your server is
    /// down" are different things to go do.
    pub fn reachability(&self) -> Reachability {
        let response = match self.request("ping", &[]).call() {
            Ok(response) => response,
            Err(ureq::Error::Status(status, _)) => return Reachability::HttpError { status },
            Err(ureq::Error::Transport(t)) => {
                return Reachability::Unreachable {
                    // the classifier's own words where there are any,
                    // so this status line and the toasts cannot word
                    // one outage two ways
                    why: NetFailure::classify(&t)
                        .map(|failure| failure.summary().to_string())
                        .unwrap_or_else(|| transport_why(&t)),
                };
            }
        };
        match crate::safenet::json_capped::<SubsonicEnvelope>(response, 256 << 20) {
            Ok(env) if env.subsonic_response.status == "ok" => Reachability::Online,
            Ok(env) => Reachability::refused(env.subsonic_response.error.and_then(|e| e.code)),
            // 200 and not a subsonic envelope at all: a captive portal
            // or something else answering on that port.
            Err(_) => Reachability::NotSubsonic,
        }
    }

    /// Every track on an album, in album order, plus the album's own
    /// release year (shown in the album view; `getAlbumList2` doesn't
    /// carry it, only `getAlbum` does); used both to expand a playable
    /// album into its actual tracks and to populate the track-listing
    /// view when you open one.
    pub fn get_album(&self, album_id: &str) -> anyhow::Result<AlbumDetails> {
        let v = self.get_cached("getAlbum", &[("id", album_id)])?;
        Ok(self.album_answer(album_id, &v))
    }

    /// `getAlbum` bypassing the navigation cache, for the background
    /// tracklist prefill: hundreds of albums nobody opened must not
    /// evict the answers the ui is reading.
    fn get_album_uncached(&self, album_id: &str) -> anyhow::Result<AlbumDetails> {
        let v = self.get("getAlbum", &[("id", album_id)])?;
        Ok(self.album_answer(album_id, &v))
    }

    /// One `getAlbum` answer parsed, with its tracklist persisted so
    /// the album still lists offline (see `tracklists`).
    fn album_answer(&self, album_id: &str, v: &serde_json::Value) -> AlbumDetails {
        let album = v.get("album");
        // the album object itself carries `artistId`, and this is the
        // one endpoint that reports it for an album opened by id.
        if let Some(artist_id) = album.and_then(|a| id_field(a, "artistId")) {
            self.remember_album_artist(album_id, artist_id);
        }
        let songs = self.song_rows(album.and_then(|a| a.get("song")));
        crate::tracklists::global().record(
            &crate::tracklists::key(self.base_url(), self.username()),
            album_id,
            &songs,
        );
        AlbumDetails {
            year: album
                .and_then(|a| a.get("year"))
                .and_then(|y| y.as_u64())
                .map(|y| y as u32),
            songs,
        }
    }

    /// Every album credited to this artist (ID3 browsing), for the
    /// artist profile view's chronological album list. Doesn't include
    /// songs; see `get_album` per-album for those (and the Global/
    /// Various-Artists filtering that requires).
    pub fn get_artist(&self, artist_id: &str) -> anyhow::Result<Vec<ArtistAlbum>> {
        let v = self.get_cached("getArtist", &[("id", artist_id)])?;
        let albums = parse_artist_albums(&v);
        // every album under `getArtist` is by definition credited to
        // the artist asked for, which `getArtist` does not repeat per
        // album the way `getAlbumList2` does.
        for album in &albums {
            self.remember_album_artist(&album.id, artist_id);
        }
        Ok(albums)
    }

    /// Navidrome's own `getArtistInfo2` already proxies last.fm, no
    /// separate api key needed: one call carries both the biography and
    /// a ranked `similarArtist` list. Empty fields rather than an error
    /// when the server has nothing (unknown artist, no internet
    /// metadata lookup configured, etc.).
    pub fn get_artist_info(&self, artist_id: &str) -> anyhow::Result<ArtistInfo> {
        let v = self.get_cached("getArtistInfo2", &[("id", artist_id)])?;
        Ok(parse_artist_info(&v))
    }

    /// Just the biography half of `get_artist_info`, for the artist
    /// page's bio pane.
    pub fn get_artist_bio(&self, artist_id: &str) -> anyhow::Result<Option<String>> {
        Ok(self.get_artist_info(artist_id)?.biography)
    }

    /// Same idea for playlists: `getPlaylist`'s tracks live under
    /// `entry`, not `song`, but the per-track shape is identical.
    /// Playlists have no release year, so no metadata wrapper needed.
    pub fn get_playlist_songs(&self, playlist_id: &str) -> anyhow::Result<Vec<Song>> {
        let v = self.get_cached("getPlaylist", &[("id", playlist_id)])?;
        Ok(self.song_rows(v.get("playlist").and_then(|p| p.get("entry"))))
    }

    pub fn star(&self, id: &str) -> anyhow::Result<()> {
        self.get("star", &[("id", id)])?;
        Ok(())
    }

    pub fn unstar(&self, id: &str) -> anyhow::Result<()> {
        self.get("unstar", &[("id", id)])?;
        Ok(())
    }

    /// Every song this server has starred; used both to know which
    /// rows should show the star marker and to populate the "starred
    /// songs" browse view (which behaves like any other track
    /// listing, just sourced from here instead of one album).
    pub fn get_starred_songs(&self) -> anyhow::Result<Vec<Song>> {
        let v = self.get("getStarred2", &[])?;
        Ok(self.song_rows(v.get("starred2").and_then(|s| s.get("song"))))
    }

    pub fn playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        let v = self.get("getPlaylists", &[])?;
        let list: Vec<Playlist> = v
            .get("playlists")
            .and_then(|p| p.get("playlist"))
            .and_then(|p| p.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        Some(Playlist {
                            id: p.get("id")?.as_str()?.to_string(),
                            name: p.get("name")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.invalidate_on_catalog_change("getPlaylists", list.iter().map(|p| &p.id));
        Ok(list)
    }

    /// The entire artist catalog in one call; `getArtists` (ID3
    /// browsing) returns everything grouped alphabetically by index
    /// letter, unlike album/song listing which is paginated. Matches
    /// how real clients (e.g. Feishin) index artists: flatten every
    /// index's `artist` array into one flat list.
    pub fn all_artists(&self) -> anyhow::Result<Vec<Artist>> {
        let v = self.get("getArtists", &[])?;
        let artists = parse_artists_index(&v);
        self.invalidate_on_catalog_change("getArtists", artists.iter().map(|a| &a.id));
        Ok(artists)
    }

    /// The entire album catalog, paginated via `getAlbumList2`
    /// (`offset`/`size`); unlike artists, album listing has no
    /// single-call "everything" mode, so this runs until a page
    /// returns fewer than requested (the standard termination
    /// condition; Navidrome also reports `x-total-count` but that
    /// requires reading response headers, which ureq's `into_json()`
    /// convenience here doesn't expose; the fewer-than-requested check
    /// is sufficient and matches what the spec guarantees).
    ///
    /// Pages after the first are independent requests at known
    /// offsets, so they go out `ALBUM_PAGE_CONCURRENCY` at a time
    /// instead of one round trip per page: a 5k-album library was 11
    /// stacked round trips. The cost is a handful of requests past the
    /// end of the catalog (one short of a full wave, worst case),
    /// which answer empty; only libraries over one page pay it at all.
    pub fn all_albums(&self) -> anyhow::Result<Vec<Album>> {
        let albums = self.all_album_pages()?;
        self.invalidate_on_catalog_change("getAlbumList2", albums.iter().map(|a| &a.id));
        Ok(albums)
    }

    fn all_album_pages(&self) -> anyhow::Result<Vec<Album>> {
        let mut albums = self.album_page(0)?;
        if albums.len() < ALBUM_PAGE_SIZE {
            return Ok(albums);
        }
        let mut offset = ALBUM_PAGE_SIZE;
        loop {
            let wave: Vec<anyhow::Result<Vec<Album>>> = thread::scope(|scope| {
                (0..ALBUM_PAGE_CONCURRENCY)
                    .map(|i| scope.spawn(move || self.album_page(offset + i * ALBUM_PAGE_SIZE)))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .unwrap_or_else(|_| anyhow::bail!("panicked fetching an album page"))
                    })
                    .collect()
            });
            for page in wave {
                let page = page?;
                let got = page.len();
                albums.extend(page);
                // a short page is the end of the catalog, so every
                // later offset in this wave is past it; whatever they
                // answered is dropped rather than appended out of
                // order (the next sync picks up anything added since).
                if got < ALBUM_PAGE_SIZE {
                    return Ok(albums);
                }
            }
            offset += ALBUM_PAGE_SIZE * ALBUM_PAGE_CONCURRENCY;
        }
    }

    fn album_page(&self, offset: usize) -> anyhow::Result<Vec<Album>> {
        let v = self.get(
            "getAlbumList2",
            &[
                ("type", "alphabeticalByName"),
                ("size", &ALBUM_PAGE_SIZE.to_string()),
                ("offset", &offset.to_string()),
            ],
        )?;
        Ok(self.album_rows(album_list2_albums(&v)))
    }

    /// Stream url for a song id. Asks for `format=raw` (the subsonic
    /// idiom for "don't transcode") unless the config overrides format
    /// or bitrate, so playback is the original file rather than
    /// whatever profile the server happens to have on this player; see
    /// docs/audio-quality.md.
    pub fn stream_url(&self, song_id: &str) -> String {
        self.stream_url_with_quality(
            song_id,
            self.max_bitrate_kbps,
            self.transcode_format.as_deref(),
        )
    }

    /// Per-request override for offline downloads; ordinary playback keeps
    /// using the profile configured on this client.
    pub fn stream_url_with_quality(
        &self,
        song_id: &str,
        bitrate_kbps: Option<u32>,
        format: Option<&str>,
    ) -> String {
        let salt: String = {
            let mut rng = rand::thread_rng();
            (0..12)
                .map(|_| rng.sample(rand::distributions::Alphanumeric) as char)
                .collect()
        };
        let mut hasher = Md5::new();
        hasher.update(self.password.as_bytes());
        hasher.update(salt.as_bytes());
        let token = format!("{:x}", hasher.finalize());

        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("id", song_id)
            .append_pair("u", &self.username)
            .append_pair("t", &token)
            .append_pair("s", &salt)
            .append_pair("v", API_VERSION)
            .append_pair("c", CLIENT_NAME);
        if let Some(kbps) = bitrate_kbps {
            query.append_pair("maxBitRate", &kbps.to_string());
        }
        match format {
            Some(format) => {
                query.append_pair("format", format);
            }
            // a bitrate cap only means anything if the server may
            // re-encode, so raw is only safe to force without one.
            None if bitrate_kbps.is_none() => {
                query.append_pair("format", "raw");
            }
            None => {}
        }
        format!("{}/rest/stream?{}", self.base_url, query.finish())
    }

    /// Live, on-demand search via Subsonic's `search3` (ID3-based):
    /// the counterpart to `getArtists`/`getAlbumList2`'s eager, up-
    /// front indexing (see `fetch_navidrome_catalog`'s own comment in
    /// main.rs for why songs specifically are *not* indexed that way).
    /// Covers whatever an eager index misses, most importantly
    /// individual song titles, without ever pulling the whole catalog
    /// of songs up front. Same per-entity shapes as `getArtist`/
    /// `getAlbum`/`getPlaylist`'s track lists, just all three under one
    /// `searchResult3` envelope instead of one call per entity type.
    pub fn search3(&self, query: &str) -> anyhow::Result<SearchResult> {
        let v = self.get(
            "search3",
            &[
                ("query", query),
                ("artistCount", "20"),
                ("albumCount", "20"),
                ("songCount", "40"),
            ],
        )?;
        self.learn(|ids| ids.learn_search3(&v));
        Ok(parse_search3_response(&v))
    }

    /// Raw image bytes for an album's (or song's) cover art; navidrome
    /// accepts the album id directly as the `getCoverArt` id in the
    /// common case. Not JSON, so this bypasses `get()` and reads the
    /// response body straight off the connection.
    pub fn get_cover_art_bytes(&self, cover_art_id: &str) -> anyhow::Result<Vec<u8>> {
        let url = format!("{}/rest/getCoverArt", self.base_url);
        let mut req = self.agent.get(&url);
        for (k, v) in self.auth_params() {
            req = req.query(&k, &v);
        }
        req = req.query("id", cover_art_id);
        let mut bytes = Vec::new();
        req.call()
            .map_err(|e| request_failed("getCoverArt", e))?
            .into_reader()
            .take(MAX_COVER_BYTES + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_COVER_BYTES,
            "getCoverArt: cover larger than {} MiB",
            MAX_COVER_BYTES >> 20
        );
        Ok(bytes)
    }

    /// OpenSubsonic's Song Lyrics extension can return timestamped and
    /// word-synchronized lyrics stored by the server.
    pub fn get_song_lyrics(&self, song_id: &str) -> anyhow::Result<serde_json::Value> {
        self.get(
            "getLyricsBySongId",
            &[("id", song_id), ("enhanced", "true")],
        )
    }
}

/// The artist-page data path: `stream_artist_tracks` is what the
/// artist view opens on (see `browse::Loader`), the rest is what it
/// is built out of.
impl Client {
    /// `getAlbum` for many album ids at once, answers in the same
    /// order as `album_ids` (`None` where that album's fetch failed;
    /// one unreadable album shouldn't take down a whole artist page).
    ///
    /// The one bounded fan-out for album fetches: a worker per slot
    /// would be a socket per album, which against a real Navidrome
    /// instance means an artist with 60 releases opening 60
    /// connections. Workers pull from a shared counter rather than
    /// striping a fixed slice each, since album sizes vary a lot.
    pub fn album_details(&self, album_ids: &[&str]) -> Vec<Option<AlbumDetails>> {
        self.fan_out_albums(album_ids, &|id| self.get_album(id).ok())
    }

    /// Fetches the tracklist of every album in `album_ids` through the
    /// same bounded pool, uncached, recording each into `tracklists`.
    /// Returns how many answered.
    pub fn prefill_tracklists(&self, album_ids: &[&str]) -> usize {
        self.fan_out_albums(album_ids, &|id| self.get_album_uncached(id).ok())
            .iter()
            .flatten()
            .count()
    }

    fn fan_out_albums(
        &self,
        album_ids: &[&str],
        fetch: &(dyn Fn(&str) -> Option<AlbumDetails> + Sync),
    ) -> Vec<Option<AlbumDetails>> {
        let workers = ALBUM_FETCH_CONCURRENCY.min(album_ids.len());
        if workers == 0 {
            return Vec::new();
        }
        let next = AtomicUsize::new(0);
        let done: Vec<Vec<(usize, AlbumDetails)>> = thread::scope(|scope| {
            (0..workers)
                .map(|_| {
                    let next = &next;
                    scope.spawn(move || {
                        let mut mine = Vec::new();
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(id) = album_ids.get(index) else {
                                return mine;
                            };
                            if let Some(details) = fetch(id) {
                                mine.push((index, details));
                            }
                        }
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().unwrap_or_default())
                .collect()
        });
        let mut slots: Vec<Option<AlbumDetails>> = (0..album_ids.len()).map(|_| None).collect();
        for (index, details) in done.into_iter().flatten() {
            if let Some(slot) = slots.get_mut(index) {
                *slot = Some(details);
            }
        }
        slots
    }

    /// What the artist view actually opens on (see `browse::Loader`):
    /// one `getArtist` round trip, then the album list comes straight
    /// back so the page can render immediately while everything else
    /// streams over `tx`. Subsonic has no single call for every song by
    /// an artist (`getArtist` returns albums without songs,
    /// `getAlbumList2` can't filter by artist, `getTopSongs` is a
    /// last.fm-ranked subset), so it is one `getAlbum` per album, run
    /// `ALBUM_FETCH_CONCURRENCY` at a time over this client's pooled
    /// agent. Callers wanting only the artist's own tracks filter on
    /// each `Song::artist`; a compilation's other credits land here too.
    ///
    /// Drive it with `try_recv` from the event loop. Each
    /// `ArtistLoad::Album` carries one album's tracks and its `index`
    /// into the returned list (completions arrive out of order);
    /// `ArtistLoad::Bio` arrives at most once. `ArtistLoad::Finished`
    /// arrives exactly once, after every album fetch, and carries how
    /// many of them failed; the channel closing (every sender gone)
    /// additionally means the bio is done too. Dropping the receiver
    /// (closing the view) stops the workers at their next send, so a
    /// navigate-away costs at most one more in-flight request per
    /// worker.
    pub fn stream_artist_tracks(
        &self,
        artist_id: &str,
        tx: std::sync::mpsc::Sender<ArtistLoad>,
    ) -> anyhow::Result<Vec<ArtistAlbum>> {
        let albums = self.artist_albums_chronological(artist_id)?;
        let workers = ALBUM_FETCH_CONCURRENCY.min(albums.len());
        // workers pull from one shared counter rather than each
        // striping `skip(worker).step_by(workers)`, the same reason
        // `album_details` does it that way: album sizes vary a lot, so
        // a fixed stripe leaves whoever drew the short albums idle
        // while one worker finishes the rest of the page alone.
        let queue = Arc::new(albums.clone());
        let next = Arc::new(AtomicUsize::new(0));
        // the completion signal: whoever finishes last reports, so
        // `Finished` needs no extra thread or join handle.
        let unfinished = Arc::new(AtomicUsize::new(workers));
        let failed_total = Arc::new(AtomicUsize::new(0));
        for _ in 0..workers {
            let client = self.clone();
            let tx = tx.clone();
            let (queue, next) = (queue.clone(), next.clone());
            let (unfinished, failed_total) = (unfinished.clone(), failed_total.clone());
            thread::spawn(move || {
                let mut failed = 0usize;
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(album) = queue.get(index) else {
                        break;
                    };
                    let Some(tracks) = client.album_tracks(index, album) else {
                        failed += 1;
                        continue;
                    };
                    if tx.send(ArtistLoad::Album(tracks)).is_err() {
                        // the receiver is gone (view closed): there is
                        // nobody to tell about completion either.
                        return;
                    }
                }
                failed_total.fetch_add(failed, Ordering::Relaxed);
                if unfinished.fetch_sub(1, Ordering::Relaxed) == 1 {
                    let _ = tx.send(ArtistLoad::Finished {
                        failed: failed_total.load(Ordering::Relaxed),
                    });
                }
            });
        }
        if workers == 0 {
            // no albums, so no worker will ever report; the protocol
            // still owes one `Finished`.
            let _ = tx.send(ArtistLoad::Finished { failed: 0 });
        }
        // navidrome proxies the bio from last.fm, which is slow enough
        // on its own to be worth taking off the open path; it rides the
        // same channel so the caller has one thing to poll.
        let client = self.clone();
        let bio_artist = artist_id.to_string();
        thread::spawn(move || {
            let bio = client.get_artist_bio(&bio_artist).ok().flatten();
            let _ = tx.send(ArtistLoad::Bio(bio));
        });
        Ok(albums)
    }

    /// `getTopSongs`: the artist's most-played tracks per last.fm,
    /// resolved by the server to tracks it actually has, ranked
    /// most-popular-first. Keyed by artist *name*, not id, because
    /// that is what the endpoint takes. Powers the "famous track by an
    /// artist you love that you have never played" suggestion, which
    /// plain play-coverage can't rank on its own.
    pub fn get_top_songs(&self, artist_name: &str, count: usize) -> anyhow::Result<Vec<Song>> {
        let v = self.get_cached(
            "getTopSongs",
            &[("artist", artist_name), ("count", &count.to_string())],
        )?;
        Ok(self.song_rows(v.get("topSongs").and_then(|t| t.get("song"))))
    }

    /// Chronological, not whatever order `getArtist` returned
    /// (alphabetical); unknown-year albums sort last rather than first.
    fn artist_albums_chronological(&self, artist_id: &str) -> anyhow::Result<Vec<ArtistAlbum>> {
        let mut albums = self.get_artist(artist_id)?;
        albums.sort_by_key(|a| a.year.unwrap_or(u32::MAX));
        Ok(albums)
    }

    /// `None` on any per-album failure: one unreadable album shouldn't
    /// take down a whole artist page.
    fn album_tracks(&self, index: usize, album: &ArtistAlbum) -> Option<ArtistAlbumTracks> {
        let details = self.get_album(&album.id).ok()?;
        Some(ArtistAlbumTracks {
            index,
            album: album.clone(),
            songs: details.songs,
        })
    }
}

#[derive(Debug, Deserialize)]
struct SubsonicEnvelope {
    #[serde(rename = "subsonic-response")]
    subsonic_response: SubsonicResponse,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct SubsonicResponse {
    status: String,
    #[serde(flatten)]
    rest: serde_json::Value,
    #[serde(skip_serializing)]
    error: Option<SubsonicError>,
}

#[derive(Debug, Deserialize)]
struct SubsonicError {
    /// The subsonic error code, which is the only thing that separates
    /// a refused password (40, 41, 50) from any other failure: all of
    /// them arrive as `status: "failed"` inside an http 200. Optional
    /// because a server is free to send the envelope without one.
    #[serde(default)]
    code: Option<u32>,
    message: String,
}

/// What a connectivity check found. Three failures a `bool` had one
/// slot for: a server that refused the credentials, a server that
/// answered and is broken, and a host that is not there. The first
/// read as the third, so a typo'd password sent you to check your
/// network.
///
/// No variant carries a url, a token, a salt, or any text the *server*
/// chose. `why` is `NetFailure`'s own summary where the failure
/// classifies and the redacted `transport_why` otherwise; the
/// summaries below are our own words, and the codes are numbers; see
/// `request_failed` for why that matters here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reachability {
    /// Answered `ping` with `status: "ok"`: reachable, and these
    /// credentials work.
    Online,
    /// Answered, and refused the credentials. Subsonic reports this
    /// inside an http 200 as an error envelope, never as a status.
    CredentialsRefused { code: u32 },
    /// Answered `failed` for some other reason: api version, trial
    /// over, a server fault. `None` when it sent no code.
    ApiRefused { code: Option<u32> },
    /// Answered with an http error status: it is there and broken, or
    /// something in front of it is.
    HttpError { status: u16 },
    /// Answered 200 with something that is not a subsonic envelope.
    /// Carries nothing on purpose: the body is the server's own text,
    /// and a proxy's error page quotes the url it was asked for.
    NotSubsonic,
    /// Never answered: dns, connect, tls, timeout.
    Unreachable { why: String },
    /// Never asked, because no client could be built for the profile
    /// (an unreadable `password_file`, no password at all). Not the
    /// network's fault and must not read as the network's fault; see
    /// `core::client_for`.
    Unusable { why: String },
}

impl Reachability {
    /// Which refusal a `failed` envelope is. 40 wrong username or
    /// password, 41 token auth refused for an ldap user, 50 user not
    /// authorized: all three mean "fix the account", which is what
    /// separates them from the rest.
    fn refused(code: Option<u32>) -> Reachability {
        match code {
            Some(code @ (40 | 41 | 50)) => Reachability::CredentialsRefused { code },
            other => Reachability::ApiRefused { code: other },
        }
    }

    /// Whether the server answered at all. The distinction the bool
    /// lost: a refused password is not an offline server.
    pub fn answered(&self) -> bool {
        !matches!(
            self,
            Reachability::Unreachable { .. } | Reachability::Unusable { .. }
        )
    }

    pub fn is_online(&self) -> bool {
        matches!(self, Reachability::Online)
    }

    /// One lowercase line, meaning first so it survives truncation at
    /// a narrow width. Lives here rather than in the ui so the profile
    /// manager's status line and the toast cannot word one outcome two
    /// ways.
    pub fn summary(&self) -> String {
        match self {
            Reachability::Online => "connected".into(),
            Reachability::CredentialsRefused { code } => match code {
                40 => "wrong username or password".into(),
                41 => "password auth refused for this user (ldap)".into(),
                50 => "this user is not authorized".into(),
                code => format!("credentials refused (code {code})"),
            },
            Reachability::ApiRefused { code: Some(code) } => {
                format!("server refused the request (code {code})")
            }
            Reachability::ApiRefused { code: None } => "server refused the request".into(),
            Reachability::HttpError { status } => format!("server error (http {status})"),
            Reachability::NotSubsonic => "answered, but not as a subsonic server".into(),
            Reachability::Unreachable { why } if why.is_empty() => "unreachable".into(),
            Reachability::Unreachable { why } => format!("unreachable: {why}"),
            Reachability::Unusable { why } => format!("unusable profile: {why}"),
        }
    }
}

/// What a transport failure says about the network, classified where
/// the error is created so every caller can say the same short thing.
/// A name that does not resolve and "the networking is down" present
/// identically (a dead network fails its resolver first), so
/// `HostNotFound` covers both and its wording says so. Failures that
/// are not about reaching the server at all (http statuses, bad
/// headers, a bad url) classify as nothing and keep their existing
/// text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetFailure {
    /// The host name did not resolve: a typo'd name, or the network is
    /// down and its resolver with it.
    HostNotFound,
    /// The name resolved but nothing accepted the connection: refused,
    /// unreachable, or the interface is gone.
    NoConnection,
    /// A connect or read deadline passed: there may be a route, but
    /// nothing answered in time.
    Timeout,
}

impl NetFailure {
    /// From ureq's structured kind and source, never string matching:
    /// ureq maps resolution failures to `ErrorKind::Dns` and connect
    /// failures to `ErrorKind::ConnectionFailed`, and a timeout is a
    /// timeout whichever of the two wrapped it (ureq wraps a connect
    /// timeout as `ConnectionFailed` and a read timeout as `Io`, both
    /// carrying an `io::Error` of kind `TimedOut`; `WouldBlock` is
    /// what a socket deadline is on some platforms).
    fn from_parts(
        kind: ureq::ErrorKind,
        source: Option<&(dyn std::error::Error + 'static)>,
    ) -> Option<NetFailure> {
        let io = source.and_then(|s| s.downcast_ref::<std::io::Error>());
        if matches!(
            io.map(|e| e.kind()),
            Some(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
        ) {
            return Some(NetFailure::Timeout);
        }
        // a connection that died under us mid-request (a stale pooled
        // keep-alive is the common case) is the connection gone: get
        // a new one. a refused *connect* is deliberately not in this
        // list: it arrives as `ConnectionFailed` and classifies
        // below, while one surfacing under `Io` is a mid-phase
        // artifact rather than a reachability verdict.
        if matches!(
            io.map(|e| e.kind()),
            Some(
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
            )
        ) {
            return Some(NetFailure::NoConnection);
        }
        match kind {
            ureq::ErrorKind::Dns => Some(NetFailure::HostNotFound),
            ureq::ErrorKind::ConnectionFailed => Some(NetFailure::NoConnection),
            _ => None,
        }
    }

    pub(crate) fn classify(t: &ureq::Transport) -> Option<NetFailure> {
        Self::from_parts(t.kind(), std::error::Error::source(t))
    }

    /// The short human cause, the part after "can't reach {host}: ".
    /// Wording lives here rather than at the call sites so the toast,
    /// the artist page and the profile manager cannot word one
    /// outcome three ways.
    pub fn summary(self) -> &'static str {
        match self {
            // wrong name and "networking is down" cannot be told
            // apart from here, so the wording covers both
            NetFailure::HostNotFound => "server not found (check your network connection)",
            NetFailure::NoConnection => {
                "connection refused or unreachable (check the server and your network)"
            }
            NetFailure::Timeout => "timed out (check the server and your network)",
        }
    }

    /// Whether `get_with_retries` may try this again on a fresh
    /// connection. Only fast-failing "could not reach it at all"
    /// kinds: a stale socket or a dns blip fixes itself, while
    /// `Timeout` already cost a connect (10s) or read (30s) deadline
    /// and is the sync layer's to recover from.
    pub fn retryable(self) -> bool {
        matches!(self, NetFailure::HostNotFound | NetFailure::NoConnection)
    }
}

/// The one line a network failure shows the user: which host, and what
/// the network did. The request name is deliberately not in it (the
/// caller's own context words that better); see `NetError`.
fn net_line(host: &str, failure: NetFailure) -> String {
    format!("can't reach {host}: {}", failure.summary())
}

/// A request that failed because the network could not carry it.
/// `Display` is the whole user-facing line and nothing else: the raw
/// ureq text ("Dns Failed: resolve dns name 'host:443': failed to
/// look up ...") reads as an internal error to anyone but us. The
/// request name and the redacted technical cause ride along as the
/// error's `source`, so `format!("{e:#}")` and `{:?}` debugging still
/// say which request failed and what ureq actually saw. Callers must
/// not prefix this again (see `catalog::fetched`).
#[derive(Debug)]
pub struct NetError {
    endpoint: String,
    host: String,
    failure: NetFailure,
    detail: NetErrorDetail,
}

/// The redacted technical half of a `NetError`: the endpoint plus
/// `transport_why`'s kind/message/source. Never part of `Display`,
/// only reachable through the error chain.
#[derive(Debug)]
struct NetErrorDetail(String);

impl std::fmt::Display for NetErrorDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NetErrorDetail {}

impl NetError {
    pub(crate) fn new(endpoint: &str, host: &str, failure: NetFailure, detail: &str) -> Self {
        NetError {
            endpoint: endpoint.to_string(),
            host: host.to_string(),
            failure,
            detail: NetErrorDetail(detail.to_string()),
        }
    }

    /// Which api call failed ("getArtists"). Kept out of `Display`
    /// (it is jargon and the caller names the action), but assertions
    /// and debugging still get it.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn failure(&self) -> NetFailure {
        self.failure
    }
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&net_line(&self.host, self.failure))
    }
}

impl std::error::Error for NetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.detail)
    }
}

/// Why a request failed. A transport failure that is about reaching
/// the server at all becomes a `NetError` (one short human line; the
/// technical cause demoted to its source chain); everything else keeps
/// the wording it always had, which for ureq errors is the kind/
/// message/source without the url. The url can never be formatted
/// into anything: every url here carries `u=`, the per-request auth
/// token and its salt, which is `md5(password + salt)` next to the
/// salt that made it; these errors are user-visible (`catalog::fetched`
/// hands them to the event loop, which toasts them).
pub(crate) fn request_failed(endpoint: &str, e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::Status(code, _) => anyhow::anyhow!("{endpoint}: http {code}"),
        ureq::Error::Transport(t) => match NetFailure::classify(&t) {
            Some(failure) => anyhow::Error::new(NetError::new(
                endpoint,
                &transport_host(&t),
                failure,
                &format!("{endpoint}: {}", transport_why(&t)),
            )),
            None => anyhow::anyhow!("{endpoint}: {}", transport_why(&t)),
        },
    }
}

/// Whether a failed attempt deserves another one. Pure, so the whole
/// policy is one truth table: only classified transport failures that
/// `NetFailure::retryable` blesses, only when the attempt failed fast
/// (a slow failure is a slow link or a black hole, where stacking more
/// attempts stacks latency), and never the two write endpoints
/// (`star`/`unstar` drive an optimistic ui whose failure revert must
/// surface at once, not after a silent retry).
fn should_retry(failure: Option<NetFailure>, endpoint: &str, attempt_elapsed: Duration) -> bool {
    if matches!(endpoint, "star" | "unstar") {
        return false;
    }
    // `None` means not a transport failure at all (http status, bad
    // json, a subsonic error envelope): the server answered, so
    // asking again would not change the answer.
    failure.is_some_and(NetFailure::retryable) && attempt_elapsed < RETRY_FAST_FAIL
}

/// How long to wait before retrying after `failed_attempts` failures
/// (so before the second attempt overall): immediately, since a stale
/// socket fails instantly and a fresh connection is already the fix.
/// Before any later attempt, `RETRY_GAP` plus 0..`RETRY_GAP` of
/// jitter, so concurrent fan-out workers do not synchronize their
/// retries against a recovering server. `jitter` is clamped to 0..1.
fn retry_gap(failed_attempts: u32, jitter: f64) -> Duration {
    if failed_attempts <= 1 {
        return Duration::ZERO;
    }
    RETRY_GAP + Duration::from_secs_f64(RETRY_GAP.as_secs_f64() * jitter.clamp(0.0, 1.0))
}

#[cfg(test)]
mod retry_policy_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn cfg(url: &str) -> NavidromeConfig {
        NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// The policy in one table: only classified connectivity failures
    /// that failed fast retry. A timeout already cost its deadline,
    /// a slow failure is a slow link where stacking attempts stacks
    /// latency, an answered request is not a transport failure at all,
    /// and the two optimistic-ui writes surface their revert at once.
    #[test]
    fn only_fast_connectivity_failures_are_retried() {
        let fast = Duration::from_millis(200);
        for endpoint in ["ping", "getAlbum", "getAlbumList2", "search3", "getArtist"] {
            assert!(
                should_retry(Some(NetFailure::HostNotFound), endpoint, fast),
                "{endpoint}"
            );
            assert!(
                should_retry(Some(NetFailure::NoConnection), endpoint, fast),
                "{endpoint}"
            );
            assert!(
                !should_retry(Some(NetFailure::Timeout), endpoint, fast),
                "{endpoint}"
            );
            assert!(
                !should_retry(Some(NetFailure::NoConnection), endpoint, RETRY_FAST_FAIL),
                "{endpoint}"
            );
        }
        assert!(!should_retry(None, "ping", fast));
        for endpoint in ["star", "unstar"] {
            assert!(
                !should_retry(Some(NetFailure::NoConnection), endpoint, fast),
                "{endpoint}"
            );
        }
    }

    /// The gap before the second attempt is immediate (a stale socket
    /// fails instantly and a fresh connection is already the fix);
    /// later ones are `RETRY_GAP` jittered 1x..2x, with the jitter
    /// clamped rather than stretching the gap.
    #[test]
    fn the_first_retry_is_immediate_and_later_ones_jitter() {
        for jitter in [0.0, 0.5, 1.0] {
            assert_eq!(retry_gap(1, jitter), Duration::ZERO);
        }
        assert_eq!(retry_gap(2, 0.0), RETRY_GAP);
        assert_eq!(retry_gap(2, 0.5), RETRY_GAP + RETRY_GAP / 2);
        assert_eq!(retry_gap(2, 1.0), RETRY_GAP * 2);
        assert_eq!(retry_gap(3, 0.0), RETRY_GAP);
        assert_eq!(retry_gap(2, -1.0), RETRY_GAP);
        assert_eq!(retry_gap(2, 3.0), RETRY_GAP * 2);
    }

    /// Reads one request off the connection (through its blank line).
    fn read_request(reader: &mut BufReader<TcpStream>) -> bool {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return false;
        }
        loop {
            let mut header = String::new();
            match reader.read_line(&mut header) {
                Ok(0) => return false,
                Ok(_) if header.trim().is_empty() => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    /// One connection's worth of requests: the first request overall
    /// is answered by hanging up mid-request (the stale socket), every
    /// later one with an ok envelope. `requests` counts what the
    /// server actually read.
    fn serve(stream: TcpStream, requests: &AtomicUsize) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        loop {
            if !read_request(&mut reader) {
                return;
            }
            if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                return;
            }
            let body = r#"{"subsonic-response":{"status":"ok"}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if writer.write_all(response.as_bytes()).is_err() {
                return;
            }
            let _ = writer.flush();
        }
    }

    /// The stale keep-alive case end to end: one call, one dead
    /// socket, one retry on a fresh connection, and the call still
    /// succeeds at the cost of exactly one more request. ureq itself
    /// only retransmits on *recycled* connections, so a first request
    /// dying like this is all ours to retry.
    #[test]
    fn a_stale_socket_is_retried_on_a_fresh_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let connections = Arc::new(AtomicUsize::new(0));
        let (counted, accepted) = (requests.clone(), connections.clone());
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                accepted.fetch_add(1, Ordering::SeqCst);
                let counted = counted.clone();
                thread::spawn(move || serve(stream, &counted));
            }
        });

        let client = Client::new(&cfg(&url)).unwrap();
        client.ping().expect("the retry must still answer the call");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "one attempt died mid-request, one answered"
        );
        assert_eq!(
            connections.load(Ordering::SeqCst),
            2,
            "the retry must not reuse the dead socket"
        );
    }
}

/// The one short line for a transport failure, or `None` when it is
/// not about reaching the server at all (then the caller keeps the
/// technical text). Shared with `download::transfer_failed`, so the
/// json and streaming paths cannot word one outage two ways.
pub(crate) fn transport_friendly(t: &ureq::Transport) -> Option<String> {
    let failure = NetFailure::classify(t)?;
    Some(net_line(&transport_host(t), failure))
}

/// The host (plus a non-default port) a transport error happened on,
/// taken from the failing url. Only the host: the url's query carries
/// `u=`, `t=` and `s=` and may never be formatted whole. Transport
/// errors that carry no url at all fall back to the generic wording.
fn transport_host(t: &ureq::Transport) -> String {
    let Some(url) = t.url() else {
        return "the server".to_string();
    };
    let Some(host) = url.host_str() else {
        return "the server".to_string();
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// A server reached over plain http outside the local network sends its
/// salted login token (and the stream urls carrying it) in the clear.
/// `None` for https, loopback, private/LAN addresses and `.local`-style
/// names, where that is the user's own network.
pub fn insecure_transport_warning(url: &str) -> Option<String> {
    let parsed = url::Url::parse(&normalize_url(url)).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let local = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => !crate::stremio::is_public_address(ip),
        Err(_) => {
            !host.contains('.')
                || ["local", "lan", "home", "internal", "localdomain"]
                    .iter()
                    .any(|tld| host.ends_with(&format!(".{tld}")))
        }
    };
    (!local).then(|| {
        format!(
            "{} is plain http outside your network; use https so the login token is not sent in the clear",
            safe_server_identity(url)
        )
    })
}

/// A transport failure's kind, message and source, which is everything
/// ureq's own `Display` says *except* the url it leads with. The
/// technical detail behind `NetError` (and the fallback for transport
/// failures `NetFailure` does not classify); shared with
/// `download::transfer_failed`, so every path is redacted by the same
/// code rather than by copies that have to agree.
pub(crate) fn transport_why(t: &ureq::Transport) -> String {
    let mut why = t.kind().to_string();
    if let Some(message) = t.message() {
        why.push_str(": ");
        why.push_str(message);
    }
    if let Some(source) = std::error::Error::source(t) {
        why.push_str(": ");
        why.push_str(&source.to_string());
    }
    why
}

/// So typing a bare `myserver.com` (no scheme) in the login prompt
/// actually works instead of silently failing to connect; defaults to
/// https, since that's the sane assumption for anything reachable from
/// outside localhost. Trailing slashes are trimmed either way.
/// The configured url normalized to `https://` with no trailing
/// slash, so equality means "the same server" and comparing two
/// configs is a one-liner. This is also the form `Client::base_url`
/// and every offline-server set use, since the raw config spelling
/// and the client's url differ.
pub fn normalize_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

/// The host of a configured server url ("navidrome.example.com"), for
/// messages that name the server without its scheme, path or port.
/// Config text, so a parse failure falls back to the raw string
/// rather than saying nothing at all.
pub fn url_host(url: &str) -> String {
    url::Url::parse(&normalize_url(url))
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| url.trim().to_string())
}

/// Stable, credential-free server identity suitable for plaintext cache
/// metadata. Keep the configured base path, but never persist URL credentials,
/// query parameters, or fragments (which commonly contain access tokens).
pub(crate) fn safe_server_identity(url: &str) -> String {
    let normalized = normalize_url(url);
    let Ok(mut parsed) = url::Url::parse(&normalized) else {
        return String::new();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.as_str().trim_end_matches('/').to_string()
}

/// Pure parsing, pulled out of `all_artists()` so it's testable against
/// a realistic fixture without a live server. `getArtists` groups
/// results by alphabetical index letter; flatten every index's
/// `artist` array into one flat list, same as Feishin's own subsonic
/// controller does.
fn parse_artists_index(v: &serde_json::Value) -> Vec<Artist> {
    v.get("artists")
        .and_then(|a| a.get("index"))
        .and_then(|i| i.as_array())
        .map(|indices| {
            indices
                .iter()
                .filter_map(|idx| idx.get("artist").and_then(|a| a.as_array()))
                .flatten()
                .filter_map(|a| {
                    Some(Artist {
                        id: a.get("id")?.as_str()?.to_string(),
                        name: a.get("name")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pure parsing shared by `search3`, `getAlbum`'s track list, and
/// `getPlaylist`'s track list; all three return the same per-track
/// shape, just nested under a different parent key.
fn parse_song_array(arr: Option<&serde_json::Value>) -> Vec<Song> {
    arr.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(Song {
                        id: s.get("id")?.as_str()?.to_string(),
                        title: s.get("title")?.as_str()?.to_string(),
                        artist: s
                            .get("artist")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        album: s
                            .get("album")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        duration: s.get("duration").and_then(|v| v.as_u64()).map(|d| d as u32),
                        genres: parse_genres(s),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pure parsing for `getArtistInfo2`. `similarArtist` entries that
/// aren't in the library carry `"-1"` (the subsonic "no such id"
/// convention) or no id at all; those are kept with an empty id since
/// the name alone is still enough to intersect against the corpus.
fn parse_artist_info(v: &serde_json::Value) -> ArtistInfo {
    let info = v.get("artistInfo2");
    ArtistInfo {
        biography: info
            .and_then(|a| a.get("biography"))
            .and_then(|b| b.as_str())
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        similar_artists: info
            .and_then(|a| a.get("similarArtist"))
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        let name = a.get("name")?.as_str()?.to_string();
                        let id = a
                            .get("id")
                            .and_then(|i| i.as_str())
                            .filter(|i| *i != "-1")
                            .unwrap_or_default()
                            .to_string();
                        (!name.is_empty()).then_some(Artist { id, name })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Genre tags off one song object. Navidrome serves both shapes: the
/// legacy single `genre` string every subsonic client reads, and a
/// multi-valued `genres: [{name}]` array. Prefer the array (a track
/// tagged "Hip-Hop; Cloud Rap" is two signals, not one) and fall back
/// to the string, so a server that only sends one still works.
fn parse_genres(song: &serde_json::Value) -> Vec<String> {
    let multi: Vec<String> = song
        .get("genres")
        .and_then(|g| g.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g.get("name").and_then(|n| n.as_str()))
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !multi.is_empty() {
        return multi;
    }
    song.get("genre")
        .and_then(|g| g.as_str())
        .filter(|g| !g.is_empty())
        .map(|g| vec![g.to_string()])
        .unwrap_or_default()
}

/// Pure parsing for `getArtist`'s nested album list, pulled out of
/// `get_artist()` so it's testable in isolation.
fn parse_artist_albums(v: &serde_json::Value) -> Vec<ArtistAlbum> {
    v.get("artist")
        .and_then(|a| a.get("album"))
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(ArtistAlbum {
                        id: a.get("id")?.as_str()?.to_string(),
                        name: a
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        year: a.get("year").and_then(|y| y.as_u64()).map(|y| y as u32),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pure parsing for a flat array of ID3 album objects (`id`/`name`/
/// `artist`), shared by `getAlbumList2`'s page parsing and `search3`'s
/// `album` array, which use the identical per-album shape.
fn parse_album_array(arr: Option<&serde_json::Value>) -> Vec<Album> {
    arr.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(Album {
                        id: a.get("id")?.as_str()?.to_string(),
                        name: a.get("name")?.as_str()?.to_string(),
                        artist: a
                            .get("artist")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Where a `getAlbumList2` page keeps its album array, pulled out of
/// `album_page` so a test can feed the same path a page fixture. The
/// parse itself is `Client::album_rows`, which also records the ids.
fn album_list2_albums(v: &serde_json::Value) -> Option<&serde_json::Value> {
    v.get("albumList2").and_then(|a| a.get("album"))
}

/// Pure parsing for a flat array of ID3 artist objects (`id`/`name`),
/// as returned directly (not grouped by index letter, unlike
/// `getArtists`) by `search3`'s `artist` array.
fn parse_artist_array(arr: Option<&serde_json::Value>) -> Vec<Artist> {
    arr.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    Some(Artist {
                        id: a.get("id")?.as_str()?.to_string(),
                        name: a.get("name")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pure parsing for `search3`'s `searchResult3` envelope, pulled out
/// of `search3()` so it's testable against a fixture without a live
/// server, same as every other parse helper in this file.
fn parse_search3_response(v: &serde_json::Value) -> SearchResult {
    let r = v.get("searchResult3");
    SearchResult {
        artists: parse_artist_array(r.and_then(|r| r.get("artist"))),
        albums: parse_album_array(r.and_then(|r| r.get("album"))),
        songs: parse_song_array(r.and_then(|r| r.get("song"))),
    }
}

/// Telling a server that refused the credentials from one that never
/// answered. Both used to be `Some(false)`, i.e. "offline", which
/// sends you to check the network over a typo'd password.
#[cfg(test)]
mod reachability_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn cfg(url: &str) -> NavidromeConfig {
        NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// Subsonic reports a bad password *inside* a 200 as an error
    /// envelope with a code; there is no http status to read it off.
    const AUTH_FAILED: &str = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":40,"message":"Wrong username or password"}}}"#;

    /// Answers one canned status line and body to every request.
    /// `MockServer` in `tests` below is always a 200 with a real
    /// catalog behind it, so neither failure shape is reachable there.
    pub(super) fn start_canned_server(status_line: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // detached: the test binary exits without waiting on it
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if !line.trim().is_empty() {
                            continue;
                        }
                        let response = format!(
                            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if writer.write_all(response.as_bytes()).is_err() {
                            return;
                        }
                        let _ = writer.flush();
                    }
                });
            }
        });
        url
    }

    /// A port nothing is listening on, so connecting is refused
    /// without needing a network.
    fn dead_url() -> String {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        url
    }

    fn reachability_of(url: &str) -> Reachability {
        Client::new(&cfg(url)).unwrap().reachability()
    }

    /// The bug itself: with a bool these were both `Some(false)`.
    #[test]
    fn a_refused_password_is_not_an_unreachable_server() {
        let refused = reachability_of(&start_canned_server("HTTP/1.1 200 OK", AUTH_FAILED));
        let absent = reachability_of(&dead_url());
        assert_eq!(refused, Reachability::CredentialsRefused { code: 40 });
        assert!(
            refused.answered(),
            "the server answered; only the credentials were refused"
        );
        assert!(!absent.answered(), "nothing answered on a dead port");
        assert_ne!(
            refused, absent,
            "a wrong password and a host that is not there read the same"
        );
    }

    /// The positive control: the same code path has to be able to say
    /// yes, or "not online" cannot be told from "never asked".
    #[test]
    fn a_server_that_answers_ok_is_online() {
        const OK: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#;
        let online = reachability_of(&start_canned_server("HTTP/1.1 200 OK", OK));
        assert_eq!(online, Reachability::Online);
        assert!(online.is_online() && online.answered());
    }

    /// A broken server is a third thing again: it answered, and not
    /// with an envelope to read a code off.
    #[test]
    fn an_http_error_is_the_server_failing_not_the_credentials() {
        let broken = reachability_of(&start_canned_server(
            "HTTP/1.1 500 Internal Server Error",
            "",
        ));
        assert_eq!(broken, Reachability::HttpError { status: 500 });
        assert!(broken.answered());
    }

    #[test]
    fn a_dead_port_keeps_the_transport_cause() {
        let absent = reachability_of(&dead_url());
        let Reachability::Unreachable { why } = &absent else {
            panic!("expected a transport failure, got {absent:?}");
        };
        assert!(
            why.to_lowercase().contains("connection"),
            "the cause has to survive: {why}"
        );
    }

    /// A `failed` envelope that is not about auth: the user has
    /// nothing to fix about their password, so it must not say they do.
    #[test]
    fn a_non_auth_envelope_error_is_not_a_credentials_problem() {
        const INCOMPATIBLE: &str = r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":30,"message":"Incompatible version"}}}"#;
        let refused = reachability_of(&start_canned_server("HTTP/1.1 200 OK", INCOMPATIBLE));
        assert_eq!(refused, Reachability::ApiRefused { code: Some(30) });
        assert!(!refused.summary().contains("password"), "{refused:?}");
    }

    /// Hitting the wrong port: a 200 that is not subsonic json at all.
    #[test]
    fn a_200_that_is_not_a_subsonic_envelope_is_its_own_answer() {
        let portal = reachability_of(&start_canned_server(
            "HTTP/1.1 200 OK",
            "<html>sign in to the wifi</html>",
        ));
        assert_eq!(portal, Reachability::NotSubsonic);
    }

    /// Every outcome's `summary` reaches the profile manager's status
    /// line, so none of them may carry the query string: it is `u=`,
    /// `md5(password + salt)` and that salt.
    #[test]
    fn no_outcome_puts_the_credentials_on_screen() {
        let auth = start_canned_server("HTTP/1.1 200 OK", AUTH_FAILED);
        let dead = dead_url();
        let broken = start_canned_server("HTTP/1.1 503 Service Unavailable", "");
        for url in [&auth, &dead, &broken] {
            let outcome = reachability_of(url);
            let shown = format!("{} {:?}", outcome.summary(), outcome);
            assert!(!shown.contains('?'), "a query string got through: {shown}");
            assert!(!shown.contains("ana"), "the username got through: {shown}");
            assert!(!shown.contains("pw"), "the password got through: {shown}");
            assert!(
                !shown.contains(url.trim_start_matches("http://")),
                "the host got through: {shown}"
            );
        }
    }

    /// The whole point of the type is that the summary differs; one
    /// wording for two causes is the bug in a different coat.
    #[test]
    fn each_outcome_words_itself_differently() {
        let summaries = [
            Reachability::Online,
            Reachability::CredentialsRefused { code: 40 },
            Reachability::CredentialsRefused { code: 41 },
            Reachability::CredentialsRefused { code: 50 },
            Reachability::CredentialsRefused { code: 44 },
            Reachability::ApiRefused { code: Some(30) },
            Reachability::ApiRefused { code: None },
            Reachability::HttpError { status: 500 },
            Reachability::NotSubsonic,
            Reachability::Unreachable {
                why: "io: connection refused".into(),
            },
            Reachability::Unusable {
                why: "reading password_file at /nope".into(),
            },
        ]
        .map(|r| r.summary());
        let mut seen = summaries.to_vec();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen.len(),
            summaries.len(),
            "two outcomes read alike: {summaries:?}"
        );
        assert!(summaries.iter().all(|s| !s.is_empty()));
    }
}

/// What a failed request is allowed to say. ureq's own error text
/// begins with the whole request url, and a subsonic request url
/// carries `u=`, the per-request auth token and its salt; these errors
/// are shown (`catalog::fetched` wraps them and the event loop pushes
/// them as notifications), so the url cannot be in them. The status
/// code or a short human network summary is the part worth keeping;
/// the raw transport cause is demoted to the error chain.
#[cfg(test)]
mod request_error_tests {
    use super::*;
    use std::net::TcpListener;

    fn cfg(url: &str) -> NavidromeConfig {
        NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// Answers one canned status line to every request, which
    /// `MockServer` cannot: that one is always 200.
    fn start_failing_server(status_line: &'static str) -> String {
        super::reachability_tests::start_canned_server(status_line, "")
    }

    /// A 500 from the server used to put `md5(password + salt)` and
    /// that salt on screen, which is an offline crack of the password
    /// from a toast.
    #[test]
    fn a_server_error_names_the_request_without_its_url() {
        let url = start_failing_server("HTTP/1.1 500 Internal Server Error");
        let client = Client::new(&cfg(&url)).unwrap();
        let err = client.ping().unwrap_err().to_string();
        assert!(
            !err.contains('?'),
            "the request url is in the error, and it carries u=, t= and s="
        );
        assert!(!err.contains("ana"), "nor may the username be");
        assert!(err.contains("500"), "the status still has to survive");
        assert!(err.contains("ping"), "and which request it was");
    }

    /// The other variant: a server that is not there fails in
    /// transport, which puts the url in its text the same way. The
    /// message is now the classifier's short line, so which request
    /// failed is asserted on the error itself rather than in the text.
    #[test]
    fn an_unreachable_server_names_the_request_without_its_url() {
        // bound to claim a port, then dropped, so nothing answers on it
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        let client = Client::new(&cfg(&url)).unwrap();
        let err = client.all_artists().unwrap_err();
        let shown = err.to_string();
        assert!(
            !shown.contains('?'),
            "the request url is in the error, and it carries u=, t= and s="
        );
        assert!(!shown.contains("ana"), "nor may the username be");
        assert!(
            shown.to_lowercase().contains("connection"),
            "the cause still has to survive: {shown}"
        );
        assert!(
            shown.starts_with("can't reach 127.0.0.1:"),
            "the host has to be named: {shown}"
        );
        let net = err
            .downcast_ref::<NetError>()
            .expect("a refused connection classifies as a network failure");
        assert_eq!(net.endpoint(), "getArtists", "and which request it was");
        assert_eq!(net.failure(), NetFailure::NoConnection);
    }

    /// The complaint this fixes: a name that does not resolve must not
    /// reach the user as "Dns Failed: resolve dns name 'host:443':
    /// failed to look up ...".
    #[test]
    fn a_dns_failure_reads_as_server_not_found() {
        // .invalid never resolves (rfc 2606), whatever the network does
        let client = Client::new(&cfg("https://wim-nonexistent.invalid")).unwrap();
        let err = client.all_artists().unwrap_err();
        assert_eq!(
            err.to_string(),
            "can't reach wim-nonexistent.invalid: server not found (check your network connection)"
        );
        let net = err
            .downcast_ref::<NetError>()
            .expect("a resolution failure classifies as a network failure");
        assert_eq!(net.failure(), NetFailure::HostNotFound);
        assert_eq!(
            net.endpoint(),
            "getArtists",
            "still says which request it was"
        );
    }

    /// The classifier reads ureq's structured kind and source, not its
    /// text. These are the shapes ureq 2 actually produces: a connect
    /// timeout is wrapped as `ConnectionFailed` and a read timeout as
    /// `Io`, both carrying an `io::Error` of kind `TimedOut`.
    #[test]
    fn transport_failures_classify_without_string_matching() {
        let timed = std::io::Error::new(std::io::ErrorKind::TimedOut, "stalled");
        let eagain = std::io::Error::new(std::io::ErrorKind::WouldBlock, "eagain");
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let timed: &(dyn std::error::Error + 'static) = &timed;
        let eagain: &(dyn std::error::Error + 'static) = &eagain;
        let refused: &(dyn std::error::Error + 'static) = &refused;
        for (kind, source, want) in [
            (ureq::ErrorKind::Dns, None, Some(NetFailure::HostNotFound)),
            (
                ureq::ErrorKind::ConnectionFailed,
                None,
                Some(NetFailure::NoConnection),
            ),
            (
                ureq::ErrorKind::ConnectionFailed,
                Some(timed),
                Some(NetFailure::Timeout),
            ),
            (ureq::ErrorKind::Io, Some(timed), Some(NetFailure::Timeout)),
            (ureq::ErrorKind::Io, Some(eagain), Some(NetFailure::Timeout)),
            // not about reaching the server: those keep the text they
            // always had rather than reading as a network problem
            (ureq::ErrorKind::Io, Some(refused), None),
            (ureq::ErrorKind::BadStatus, None, None),
            (ureq::ErrorKind::BadHeader, None, None),
            (ureq::ErrorKind::HTTP, None, None),
            (ureq::ErrorKind::InvalidUrl, None, None),
        ] {
            assert_eq!(NetFailure::from_parts(kind, source), want, "{kind:?}");
        }
    }

    /// Each cause words itself, since one wording for three causes is
    /// the bug this type exists to prevent.
    #[test]
    fn each_network_cause_words_itself() {
        assert_eq!(
            NetFailure::HostNotFound.summary(),
            "server not found (check your network connection)"
        );
        assert_eq!(
            NetFailure::NoConnection.summary(),
            "connection refused or unreachable (check the server and your network)"
        );
        assert_eq!(
            NetFailure::Timeout.summary(),
            "timed out (check the server and your network)"
        );
    }

    /// The whole point: one short human line for the user, with the
    /// technical cause demoted to the error chain where debugging can
    /// still reach it.
    #[test]
    fn a_network_failure_is_short_for_the_user_and_keeps_the_detail_for_debugging() {
        let err = anyhow::Error::new(NetError::new(
            "getArtists",
            "navidrome.ankhseraph.com",
            NetFailure::HostNotFound,
            "getArtists: Dns Failed: resolve dns name 'navidrome.ankhseraph.com:443': failed to look up address information",
        ));
        assert_eq!(
            err.to_string(),
            "can't reach navidrome.ankhseraph.com: server not found (check your network connection)"
        );
        let chain = format!("{err:#}");
        assert!(
            chain.contains("getArtists: Dns Failed"),
            "the technical cause stays reachable through the chain: {chain}"
        );
    }

    /// Cover art bypasses `get` (it is not json) and so needs the
    /// same redaction of its own.
    #[test]
    fn a_failed_cover_art_fetch_names_the_request_without_its_url() {
        let url = start_failing_server("HTTP/1.1 404 Not Found");
        let client = Client::new(&cfg(&url)).unwrap();
        let err = client.get_cover_art_bytes("al-1").unwrap_err().to_string();
        assert!(
            !err.contains('?'),
            "the request url is in the error, and it carries u=, t= and s="
        );
        assert!(err.contains("404"), "the status still has to survive");
        assert!(err.contains("getCoverArt"), "and which request it was");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// What the mock's catalog endpoints answer, mutable so a test can
    /// change a server's catalog under a client that's already running
    /// (which is what the background sync sees on a real server).
    struct MockCatalog {
        albums: AtomicUsize,
        rev: AtomicUsize,
    }

    /// Everything one mock server answers from, shared with each
    /// connection handler.
    struct MockFixture {
        albums: usize,
        songs_per_album: usize,
        latency: Duration,
        /// How much longer a box-set album takes than a single; see
        /// `request_latency`. 0 or 1 means every album costs the same.
        slow_albums: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        catalog: Arc<MockCatalog>,
    }

    /// Minimal http/1.1 server for the fetch-path tests: canned
    /// subsonic json, an optional per-request delay standing in for
    /// network latency, and counters for requests and accepted
    /// connections (the latter is how keep-alive reuse is asserted).
    struct MockServer {
        url: String,
        requests: Arc<AtomicUsize>,
        connections: Arc<AtomicUsize>,
        slow_albums: Arc<AtomicUsize>,
        catalog: Arc<MockCatalog>,
    }

    impl MockServer {
        fn start(albums: usize, songs_per_album: usize, latency: Duration) -> MockServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(AtomicUsize::new(0));
            let connections = Arc::new(AtomicUsize::new(0));
            let slow_albums = Arc::new(AtomicUsize::new(0));
            let catalog = Arc::new(MockCatalog {
                albums: AtomicUsize::new(0),
                rev: AtomicUsize::new(0),
            });
            let fixture = Arc::new(MockFixture {
                albums,
                songs_per_album,
                latency,
                slow_albums: slow_albums.clone(),
                requests: requests.clone(),
                catalog: catalog.clone(),
            });
            let conn = connections.clone();
            // detached: the test binary exits without waiting on it
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    conn.fetch_add(1, Ordering::Relaxed);
                    let fixture = fixture.clone();
                    thread::spawn(move || {
                        serve(stream, &fixture);
                    });
                }
            });
            MockServer {
                url,
                requests,
                connections,
                slow_albums,
                catalog,
            }
        }

        fn client(&self) -> Client {
            Client::new(&NavidromeConfig {
                url: self.url.clone(),
                username: "test".into(),
                password: Some("pw".into()),
                password_file: None,
                max_bitrate_kbps: None,
                transcode_format: None,
            })
            .unwrap()
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::Relaxed)
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::Relaxed)
        }

        /// How many albums `getAlbumList2` has to page through.
        fn with_catalog_albums(self, total: usize) -> MockServer {
            self.catalog.albums.store(total, Ordering::Relaxed);
            self
        }

        /// Makes every tenth album cost `factor` times the base
        /// latency; see `request_latency`.
        fn with_slow_albums(self, factor: usize) -> MockServer {
            self.slow_albums.store(factor, Ordering::Relaxed);
            self
        }

        /// Same album count, different ids: a catalog that changed
        /// under the client, which is what has to drop cached
        /// tracklists.
        fn replace_catalog(&self) {
            self.catalog.rev.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// One keep-alive connection: requests until the client hangs up.
    fn serve(stream: TcpStream, fixture: &MockFixture) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        loop {
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                return;
            }
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) => return,
                    Ok(_) if header.trim().is_empty() => break,
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
            fixture.requests.fetch_add(1, Ordering::Relaxed);
            thread::sleep(request_latency(&request_line, fixture));
            let body = mock_body(&request_line, fixture);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if writer.write_all(response.as_bytes()).is_err() {
                return;
            }
            let _ = writer.flush();
        }
    }

    /// One query parameter off a request line, or `None`.
    fn query_param(request_line: &str, key: &str) -> Option<usize> {
        request_line
            .split(&format!("{key}="))
            .nth(1)?
            .split(['&', ' '])
            .next()?
            .parse()
            .ok()
    }

    /// Album index out of a `getAlbum?id=al-N` request line.
    fn requested_album(request_line: &str) -> Option<usize> {
        request_line
            .split("id=al-")
            .nth(1)?
            .split(['&', ' '])
            .next()?
            .parse()
            .ok()
    }

    /// How long this one request takes. Uniform unless
    /// `with_slow_albums` asked for a long tail, where every tenth
    /// album is a box set and costs an order more server time; that
    /// skew is the only thing that distinguishes a work-stealing
    /// fan-out from a striped one, and a uniform mock cannot show it.
    fn request_latency(request_line: &str, fixture: &MockFixture) -> Duration {
        let factor = fixture.slow_albums.load(Ordering::Relaxed);
        match requested_album(request_line) {
            Some(index) if factor > 1 && index % 10 == 0 => fixture.latency * factor as u32,
            _ => fixture.latency,
        }
    }

    /// Years descend with album position, so the returned order is the
    /// reverse of the chronological one every caller sorts into.
    fn mock_body(request_line: &str, fixture: &MockFixture) -> String {
        let (albums, songs_per_album) = (fixture.albums, fixture.songs_per_album);
        if request_line.contains("/rest/getAlbumList2") {
            let total = fixture.catalog.albums.load(Ordering::Relaxed);
            let rev = fixture.catalog.rev.load(Ordering::Relaxed);
            let offset = query_param(request_line, "offset").unwrap_or(0);
            let size = query_param(request_line, "size").unwrap_or(ALBUM_PAGE_SIZE);
            let page: Vec<String> = (offset..total.min(offset + size))
                .map(|i| {
                    format!(
                        r#"{{"id":"cat{rev}-{i}","name":"catalog {i}","artist":"artist","artistId":"cat-ar"}}"#
                    )
                })
                .collect();
            return format!(
                r#"{{"subsonic-response":{{"status":"ok","albumList2":{{"album":[{}]}}}}}}"#,
                page.join(",")
            );
        }
        if request_line.contains("/rest/getArtistInfo2") {
            return r#"{"subsonic-response":{"status":"ok","artistInfo2":{"biography":"mock bio"}}}"#
                .to_string();
        }
        if request_line.contains("/rest/getArtist?") {
            let album_json: Vec<String> = (0..albums)
                .map(|i| {
                    format!(
                        r#"{{"id":"al-{i}","name":"album {i}","year":{}}}"#,
                        2030 - i
                    )
                })
                .collect();
            return format!(
                r#"{{"subsonic-response":{{"status":"ok","artist":{{"id":"ar-1","name":"Bladee","album":[{}]}}}}}}"#,
                album_json.join(",")
            );
        }
        if request_line.contains("/rest/getAlbum?") {
            let album = request_line
                .split("id=")
                .nth(1)
                .and_then(|rest| rest.split(['&', ' ']).next())
                .unwrap_or("al-0")
                .to_string();
            let song_json: Vec<String> = (0..songs_per_album)
                .map(|i| {
                    format!(
                        r#"{{"id":"{album}-s{i}","title":"track {i}","artist":"Bladee","artistId":"ar-1","album":"{album}","albumId":"{album}","duration":100}}"#
                    )
                })
                .collect();
            return format!(
                r#"{{"subsonic-response":{{"status":"ok","album":{{"id":"{album}","name":"{album}","artistId":"ar-1","year":2024,"song":[{}]}}}}}}"#,
                song_json.join(",")
            );
        }
        r#"{"subsonic-response":{"status":"ok"}}"#.to_string()
    }

    /// The id index exists so album identity stops being a name join;
    /// opening an album is the main thing that fills it, and it has to
    /// learn all three links from the one response.
    #[test]
    fn opening_an_album_learns_its_songs_album_and_artist_ids() {
        let server = MockServer::start(2, 3, Duration::ZERO);
        let client = server.client();
        assert_eq!(client.album_of_song("al-1-s0"), None, "nothing known yet");

        client.get_album("al-1").unwrap();
        assert_eq!(client.album_of_song("al-1-s0"), Some("al-1".to_string()));
        assert_eq!(client.album_of_song("al-1-s2"), Some("al-1".to_string()));
        assert_eq!(client.artist_of_song("al-1-s0"), Some("ar-1".to_string()));
        assert_eq!(client.artist_of_album("al-1"), Some("ar-1".to_string()));
    }

    /// `getArtist` does not repeat the artist id per album the way
    /// `getAlbumList2` does; every album it returns is credited to the
    /// artist that was asked for, which is the same fact.
    #[test]
    fn an_artist_fetch_credits_every_album_it_returns() {
        let server = MockServer::start(3, 1, Duration::ZERO);
        let client = server.client();
        client.get_artist("ar-7").unwrap();
        assert_eq!(client.artist_of_album("al-0"), Some("ar-7".to_string()));
        assert_eq!(client.artist_of_album("al-2"), Some("ar-7".to_string()));
    }

    /// The eager catalog fetch is the one pass over every album, so it
    /// is where most album-to-artist links come from.
    #[test]
    fn the_catalog_fetch_learns_each_albums_artist_id() {
        let server = MockServer::start(0, 0, Duration::ZERO).with_catalog_albums(2);
        let client = server.client();
        client.all_albums().unwrap();
        assert_eq!(client.artist_of_album("cat0-0"), Some("cat-ar".to_string()));
        assert_eq!(client.artist_of_album("cat0-1"), Some("cat-ar".to_string()));
    }

    /// A server that reports no ids must leave the index empty rather
    /// than recording blanks, because `None` is what every caller
    /// reads as "fall back to names".
    #[test]
    fn a_response_with_no_ids_teaches_nothing() {
        let mut index = IdIndex::default();
        let v: serde_json::Value = serde_json::from_str(
            r#"[{"id":"s1","title":"t","artist":"a","album":"b"},
                {"id":"s2","albumId":"","artistId":"-1"}]"#,
        )
        .unwrap();
        index.learn_songs(Some(&v));
        assert!(index.song_album.is_empty(), "{:?}", index.song_album);
        assert!(index.song_artist.is_empty(), "{:?}", index.song_artist);
    }

    /// `"-1"` is subsonic's "no such id" (see `parse_artist_info`), so
    /// it must not be stored as an id that will never match anything.
    #[test]
    fn id_field_rejects_the_absent_empty_and_minus_one_cases() {
        let v: serde_json::Value =
            serde_json::from_str(r#"{"a":"ok","b":"","c":"-1","d":7}"#).unwrap();
        assert_eq!(id_field(&v, "a"), Some("ok"));
        assert_eq!(id_field(&v, "b"), None);
        assert_eq!(id_field(&v, "c"), None);
        assert_eq!(id_field(&v, "d"), None);
        assert_eq!(id_field(&v, "missing"), None);
    }

    /// Two `Client`s for one server share an index, the same way they
    /// share a nav cache: the background sync builds a fresh client
    /// per pass and is what learns most of these, while the clients
    /// the corpus hands the ui live for the whole session.
    #[test]
    fn clients_for_one_server_share_what_either_learned() {
        let server = MockServer::start(1, 2, Duration::ZERO);
        let syncer = server.client();
        let long_lived = server.client();
        syncer.get_album("al-9").unwrap();
        assert_eq!(
            long_lived.album_of_song("al-9-s1"),
            Some("al-9".to_string()),
            "a client built later must see what an earlier one learned"
        );
    }

    /// Without an explicit format a server-side player profile decides
    /// what wim gets, which is how the same track can arrive as a lossy
    /// re-encode here and as the original in a browser; raw pins it.
    #[test]
    fn stream_url_asks_for_raw_when_nothing_is_overridden() {
        let plain = Client::new(&NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "test".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        })
        .unwrap();
        let url = plain.stream_url("song-1");
        assert!(!url.contains("maxBitRate"));
        assert!(url.contains("format=raw"));
    }

    /// A bitrate cap is a request to re-encode, so raw must not be
    /// forced alongside it (the server would have to ignore one).
    #[test]
    fn stream_url_drops_raw_when_a_bitrate_cap_is_set() {
        let capped = Client::new(&NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "test".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: Some(192),
            transcode_format: None,
        })
        .unwrap();
        let url = capped.stream_url("song-1");
        assert!(url.contains("maxBitRate=192"));
        assert!(!url.contains("format="));
    }

    #[test]
    fn stream_url_includes_overrides_when_set() {
        let overridden = Client::new(&NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "test".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: Some(128),
            transcode_format: Some("opus".into()),
        })
        .unwrap();
        let url = overridden.stream_url("song-1");
        assert!(url.contains("maxBitRate=128"));
        assert!(url.contains("format=opus"));
    }

    #[test]
    fn offline_quality_override_does_not_change_playback_profile() {
        let client = Client::new(&NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "u".into(),
            password: Some("p".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        })
        .unwrap();
        let playback = url::Url::parse(&client.stream_url("song")).unwrap();
        let offline =
            url::Url::parse(&client.stream_url_with_quality("song", Some(192), Some("opus")))
                .unwrap();
        let pairs = |url: &url::Url| {
            url.query_pairs()
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>()
        };
        assert_eq!(
            pairs(&playback).get("format").map(String::as_str),
            Some("raw")
        );
        assert!(!pairs(&playback).contains_key("maxBitRate"));
        assert_eq!(
            pairs(&offline).get("format").map(String::as_str),
            Some("opus")
        );
        assert_eq!(
            pairs(&offline).get("maxBitRate").map(String::as_str),
            Some("192")
        );
    }

    #[test]
    fn stream_url_percent_encodes_user_controlled_query_values() {
        let client = Client::new(&NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "user name&x".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        })
        .unwrap();
        let url = url::Url::parse(&client.stream_url("song & id")).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("id").map(String::as_str), Some("song & id"));
        assert_eq!(query.get("u").map(String::as_str), Some("user name&x"));
        assert_eq!(query.get("format").map(String::as_str), Some("raw"));
    }

    #[test]
    fn token_is_deterministic_md5_of_password_and_salt() {
        let mut hasher = Md5::new();
        hasher.update(b"sesame");
        hasher.update(b"c19b2d");
        let token = format!("{:x}", hasher.finalize());
        // known-answer check against the Subsonic API docs example
        assert_eq!(token, "26719a1196d2a940705a59634eb18eab");
    }

    #[test]
    fn normalize_url_defaults_to_https_when_scheme_omitted() {
        assert_eq!(
            normalize_url("navidrome.example.com"),
            "https://navidrome.example.com"
        );
    }

    #[test]
    fn normalize_url_leaves_an_explicit_scheme_alone() {
        assert_eq!(
            normalize_url("http://192.168.1.5:4533"),
            "http://192.168.1.5:4533"
        );
        assert_eq!(
            normalize_url("https://navidrome.example.com/"),
            "https://navidrome.example.com"
        );
    }

    #[test]
    fn parses_artists_index_flattening_every_letter_group() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "artists": {
                    "ignoredArticles": "The El La",
                    "index": [
                        {"name": "A", "artist": [{"id": "ar-1", "name": "Artist Alpha", "albumCount": 3}]},
                        {"name": "B", "artist": [
                            {"id": "ar-2", "name": "Bladee", "albumCount": 12},
                            {"id": "ar-3", "name": "Burial", "albumCount": 2}
                        ]}
                    ]
                }
            }"#,
        )
        .unwrap();
        let artists = parse_artists_index(&v);
        let names: Vec<&str> = artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Artist Alpha", "Bladee", "Burial"]);
    }

    #[test]
    fn parses_album_list2_page_including_various_artists_compilations() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "albumList2": {
                    "album": [
                        {"id": "al-1", "name": "Cold Visions", "artist": "Bladee", "artistId": "ar-2"},
                        {"id": "al-2", "name": "Global", "artist": "Various Artists"}
                    ]
                }
            }"#,
        )
        .unwrap();
        let albums = parse_album_array(album_list2_albums(&v));
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].name, "Cold Visions");
        assert_eq!(albums[0].artist, "Bladee");
        assert_eq!(albums[1].artist, "Various Artists");
    }

    #[test]
    fn parses_artist_albums_including_a_missing_year() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"artist": {"id": "ar-2", "name": "Bladee", "album": [
                {"id": "al-1", "name": "Cold Visions", "year": 2024},
                {"id": "al-2", "name": "Global"}
            ]}}"#,
        )
        .unwrap();
        let albums = parse_artist_albums(&v);
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].name, "Cold Visions");
        assert_eq!(albums[0].year, Some(2024));
        assert_eq!(albums[1].name, "Global");
        assert_eq!(albums[1].year, None);
    }

    #[test]
    fn parses_album_songs_regardless_of_parent_key() {
        // getAlbum nests tracks under "song"...
        let album: serde_json::Value = serde_json::from_str(
            r#"{"album": {"id": "al-1", "song": [
                {"id": "s1", "title": "Icedancer", "artist": "Bladee", "album": "Cold Visions", "duration": 180}
            ]}}"#,
        )
        .unwrap();
        let songs = parse_song_array(album.get("album").and_then(|a| a.get("song")));
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].title, "Icedancer");

        // ...getPlaylist nests them under "entry"; same per-track shape.
        let playlist: serde_json::Value = serde_json::from_str(
            r#"{"playlist": {"id": "p1", "entry": [
                {"id": "s2", "title": "Drain Gang", "artist": "Bladee", "album": "Global", "duration": 120}
            ]}}"#,
        )
        .unwrap();
        let entries = parse_song_array(playlist.get("playlist").and_then(|p| p.get("entry")));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Drain Gang");
    }

    #[test]
    fn missing_fields_parse_to_empty_not_a_panic() {
        let v: serde_json::Value = serde_json::from_str(r#"{"status":"ok"}"#).unwrap();
        assert!(parse_artists_index(&v).is_empty());
        assert!(parse_album_array(album_list2_albums(&v)).is_empty());
        assert!(parse_song_array(None).is_empty());
        let info = parse_artist_info(&v);
        assert!(info.biography.is_none());
        assert!(info.similar_artists.is_empty());
    }

    /// The whole point of re-parsing `getArtistInfo2`: this list was
    /// being thrown away, and it is the only cross-artist similarity
    /// signal available without collaborative data.
    #[test]
    fn parses_similar_artists_alongside_the_biography() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"artistInfo2": {
                "biography": "swedish artist",
                "similarArtist": [
                    {"id": "ar-7", "name": "Ecco2k", "albumCount": 2},
                    {"id": "-1", "name": "Thaiboy Digital", "albumCount": 0},
                    {"name": "Yung Lean"},
                    {"id": "ar-9", "name": ""}
                ]
            }}"#,
        )
        .unwrap();
        let info = parse_artist_info(&v);
        assert_eq!(info.biography.as_deref(), Some("swedish artist"));
        let names: Vec<&str> = info
            .similar_artists
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Ecco2k", "Thaiboy Digital", "Yung Lean"],
            "nameless entries drop, id-less ones stay: the name is what gets intersected"
        );
        assert_eq!(info.similar_artists[0].id, "ar-7");
        assert_eq!(
            info.similar_artists[1].id, "",
            "\"-1\" means not in this library, so it is not a usable id"
        );
        assert_eq!(info.similar_artists[2].id, "");
    }

    /// Navidrome serves the multi-valued `genres` array alongside the
    /// legacy single `genre` string; the array wins when both are
    /// there, since a two-genre track is two signals.
    #[test]
    fn parses_the_multi_valued_genres_array_in_preference_to_the_legacy_string() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"song": [
                {"id": "s1", "title": "Be Nice 2 Me", "artist": "Bladee", "album": "Eversince",
                 "genre": "Hip-Hop", "genres": [{"name": "Hip-Hop"}, {"name": "Cloud Rap"}]}
            ]}"#,
        )
        .unwrap();
        let songs = parse_song_array(v.get("song"));
        assert_eq!(songs[0].genres, vec!["Hip-Hop", "Cloud Rap"]);
    }

    #[test]
    fn falls_back_to_the_legacy_genre_string_and_tolerates_no_genre_at_all() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"song": [
                {"id": "s1", "title": "One", "artist": "Metallica", "album": "Black", "genre": "Metal"},
                {"id": "s2", "title": "Two", "artist": "Metallica", "album": "Black"},
                {"id": "s3", "title": "Three", "artist": "Metallica", "album": "Black", "genre": "", "genres": []}
            ]}"#,
        )
        .unwrap();
        let songs = parse_song_array(v.get("song"));
        assert_eq!(songs[0].genres, vec!["Metal"]);
        assert!(songs[1].genres.is_empty());
        assert!(songs[2].genres.is_empty(), "empty tags are not a genre");
    }

    #[test]
    fn parses_top_songs_in_the_servers_popularity_order() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"topSongs": {"song": [
                {"id": "s1", "title": "Be Nice 2 Me", "artist": "Bladee", "album": "Eversince", "genre": "Cloud Rap"},
                {"id": "s2", "title": "Obedient", "artist": "Bladee", "album": "Eversince"}
            ]}}"#,
        )
        .unwrap();
        let songs = parse_song_array(v.get("topSongs").and_then(|t| t.get("song")));
        let titles: Vec<&str> = songs.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["Be Nice 2 Me", "Obedient"]);
        assert_eq!(songs[0].genres, vec!["Cloud Rap"]);
    }

    #[test]
    fn parses_search3_response_including_a_song_title_match() {
        // shape per the Subsonic API docs for search3 (ID3-based):
        // artist/album/song all flat arrays directly under
        // searchResult3, same per-entity fields as getArtist/
        // getAlbum/getPlaylist elsewhere in this file.
        let v: serde_json::Value = serde_json::from_str(
            r#"{
                "searchResult3": {
                    "artist": [{"id": "ar-2", "name": "Bladee"}],
                    "album": [{"id": "al-1", "name": "Icedancer", "artist": "Bladee"}],
                    "song": [
                        {"id": "s1", "title": "Flatline", "artist": "Bladee", "album": "Icedancer", "duration": 142}
                    ]
                }
            }"#,
        )
        .unwrap();
        let result = parse_search3_response(&v);
        assert_eq!(result.artists.len(), 1);
        assert_eq!(result.artists[0].name, "Bladee");
        assert_eq!(result.albums.len(), 1);
        assert_eq!(result.albums[0].name, "Icedancer");
        assert_eq!(result.songs.len(), 1);
        assert_eq!(result.songs[0].title, "Flatline");
    }

    #[test]
    fn parses_search3_response_with_no_matches_as_empty_not_a_panic() {
        let v: serde_json::Value = serde_json::from_str(r#"{"searchResult3": {}}"#).unwrap();
        let result = parse_search3_response(&v);
        assert!(result.artists.is_empty());
        assert!(result.albums.is_empty());
        assert!(result.songs.is_empty());
    }

    /// Drives the live artist path to completion and returns what it
    /// streamed, in album order. The artist page is a stream, so the
    /// assertions about what one fetch costs need somewhere to wait
    /// for it; this is the only reason the file still has a "collect
    /// the whole artist" shape at all, and it lives in the tests
    /// rather than in the client the way the old serial
    /// `artist_albums_with_tracks` did.
    fn collect_artist_tracks(
        client: &Client,
        artist_id: &str,
    ) -> (Vec<ArtistAlbumTracks>, Option<String>) {
        let (tx, rx) = mpsc::channel();
        let albums = client.stream_artist_tracks(artist_id, tx).unwrap();
        let mut slots: Vec<Option<ArtistAlbumTracks>> = (0..albums.len()).map(|_| None).collect();
        let mut bio = None;
        for event in rx {
            match event {
                ArtistLoad::Album(tracks) => {
                    if let Some(slot) = slots.get_mut(tracks.index) {
                        *slot = Some(tracks);
                    }
                }
                ArtistLoad::Bio(b) => bio = b,
                ArtistLoad::Finished { .. } => {}
            }
        }
        (slots.into_iter().flatten().collect(), bio)
    }

    #[test]
    fn artist_fetch_returns_every_album_chronologically_with_its_tracks() {
        let server = MockServer::start(5, 4, Duration::ZERO);
        let (tracks, bio) = collect_artist_tracks(&server.client(), "ar-1");
        assert_eq!(tracks.len(), 5);
        // mock years descend with album position, so chronological
        // order is the reverse of what getArtist returned
        let names: Vec<&str> = tracks.iter().map(|t| t.album.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["album 4", "album 3", "album 2", "album 1", "album 0"]
        );
        let indexes: Vec<usize> = tracks.iter().map(|t| t.index).collect();
        assert_eq!(indexes, vec![0, 1, 2, 3, 4]);
        assert_eq!(tracks.iter().map(|t| t.songs.len()).sum::<usize>(), 20);
        assert_eq!(tracks[0].songs[0].album, "al-4");
        assert_eq!(bio.as_deref(), Some("mock bio"));
        // one getArtist + one getAlbum per album + getArtistInfo2
        assert_eq!(server.requests(), 7);
    }

    /// The metric this area regressed on once: handshakes per artist
    /// fetch. ureq pools one idle connection per host by default, so a
    /// fan-out of concurrent `getAlbum`s pays a fresh tcp+tls handshake
    /// whenever more than one of them goes idle at the same moment;
    /// `MAX_IDLE_CONNECTIONS_PER_HOST` is what keeps them warm. On the
    /// live path, not on a reference implementation beside it.
    ///
    /// Sized deliberately: the fan-out has to actually overlap. At the
    /// 15 albums and zero latency this used to run, the workers
    /// stagger themselves, pooled and unpooled both answer in ~9
    /// connections and the assertion holds either way. At 120 albums
    /// and 10ms, pooled is a flat 9 however long the discography is
    /// and unpooled measured 26-31.
    #[test]
    fn artist_fetch_reuses_connections_instead_of_one_per_album() {
        let server = MockServer::start(120, 1, Duration::from_millis(10));
        let (tracks, _) = collect_artist_tracks(&server.client(), "ar-1");
        assert_eq!(tracks.len(), 120);
        assert_eq!(server.requests(), 122);
        // one connection per worker, plus the opening getArtist on the
        // calling thread and the bio on its own; flat in the number of
        // albums, which is the whole point.
        assert!(
            server.connections() <= ALBUM_FETCH_CONCURRENCY + 2,
            "opened {} connections for 122 requests",
            server.connections()
        );
    }

    #[test]
    fn artist_fetch_with_no_albums_is_empty_not_an_error() {
        let server = MockServer::start(0, 0, Duration::ZERO);
        let (tracks, bio) = collect_artist_tracks(&server.client(), "ar-1");
        assert!(tracks.is_empty());
        assert_eq!(bio.as_deref(), Some("mock bio"));
        // getArtist and the bio; no album worker is spawned at all
        assert_eq!(server.requests(), 2);
    }

    #[test]
    fn streaming_artist_fetch_returns_the_album_list_then_streams_tracks_and_bio() {
        let server = MockServer::start(6, 3, Duration::from_millis(20));
        let client = server.client();
        let (tx, rx) = mpsc::channel();
        let albums = client.stream_artist_tracks("ar-1", tx).unwrap();
        // the album list (names included) is back after one round
        // trip, before any getAlbum has been issued
        assert_eq!(albums.len(), 6);
        assert_eq!(albums[0].name, "album 5");
        assert_eq!(albums[0].year, Some(2025));

        let mut streamed = vec![None; albums.len()];
        let mut bio = None;
        for event in rx {
            match event {
                ArtistLoad::Album(tracks) => {
                    let index = tracks.index;
                    streamed[index] = Some(tracks);
                }
                ArtistLoad::Bio(b) => bio = b,
                ArtistLoad::Finished { .. } => {}
            }
        }
        assert!(streamed.iter().all(|slot| slot.is_some()));
        let songs: usize = streamed
            .iter()
            .map(|slot| slot.as_ref().unwrap().songs.len())
            .sum();
        assert_eq!(songs, 18);
        assert_eq!(bio.as_deref(), Some("mock bio"));
        // getArtist + 6 getAlbum + getArtistInfo2, nothing refetched
        assert_eq!(server.requests(), 8);
    }

    #[test]
    fn streaming_artist_fetch_stops_when_the_receiver_is_dropped() {
        let server = MockServer::start(60, 1, Duration::from_millis(20));
        let client = server.client();
        let (tx, rx) = mpsc::channel();
        client.stream_artist_tracks("ar-1", tx).unwrap();
        drop(rx);
        thread::sleep(Duration::from_millis(600));
        // each worker notices on its first failed send, so a closed
        // view costs at most one in-flight request per worker out of
        // the 60 albums queued. The floor matters as much as the cap:
        // a worker cannot discover the channel is closed until it has
        // finished one `getAlbum`, so anything under getArtist plus
        // one per worker means the fan-out never happened and the
        // ceiling was passing on a function that does nothing.
        let requests = server.requests();
        assert!(
            (1 + ALBUM_FETCH_CONCURRENCY..=2 + ALBUM_FETCH_CONCURRENCY * 2).contains(&requests),
            "expected getArtist plus one in-flight getAlbum per worker, got {requests} of 61"
        );
    }

    #[test]
    fn the_whole_album_catalog_comes_back_across_pages() {
        let server = MockServer::start(0, 0, Duration::ZERO).with_catalog_albums(1_200);
        let albums = server.client().all_albums().unwrap();
        assert_eq!(albums.len(), 1_200);
        assert_eq!(albums[0].id, "cat0-0");
        assert_eq!(albums[1_199].id, "cat0-1199");
        let distinct: std::collections::HashSet<&str> =
            albums.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(distinct.len(), 1_200, "no page was fetched twice");
        // page 0, then one wave of four: 500 + 500 + 200 is the whole
        // catalog, and the two offsets past the end answer empty.
        assert_eq!(server.requests(), 5);
    }

    #[test]
    fn a_catalog_inside_one_page_is_a_single_request() {
        let server = MockServer::start(0, 0, Duration::ZERO).with_catalog_albums(120);
        assert_eq!(server.client().all_albums().unwrap().len(), 120);
        assert_eq!(
            server.requests(),
            1,
            "a library under one page must not pay for a wave"
        );
    }

    /// Catalog pages are independent round trips at known offsets, so
    /// they overlap; serial pagination cost one latency per page.
    #[test]
    #[ignore = "timing, run explicitly"]
    fn album_pagination_timing_serial_vs_waved() {
        const LATENCY: Duration = Duration::from_millis(120);
        let server = MockServer::start(0, 0, LATENCY).with_catalog_albums(5_000);
        let client = server.client();

        let started = Instant::now();
        let mut serial = 0usize;
        let mut offset = 0usize;
        loop {
            let page = client.album_page(offset).unwrap();
            let got = page.len();
            serial += got;
            if got < ALBUM_PAGE_SIZE {
                break;
            }
            offset += ALBUM_PAGE_SIZE;
        }
        let serial_elapsed = started.elapsed();
        let serial_requests = server.requests();

        let server = MockServer::start(0, 0, LATENCY).with_catalog_albums(5_000);
        let client = server.client();
        let started = Instant::now();
        let waved = client.all_albums().unwrap().len();
        let waved_elapsed = started.elapsed();

        eprintln!(
            "5000 albums @ {LATENCY:?} latency:\n  \
             serial: {serial} albums, {serial_requests} requests, {serial_elapsed:?}\n  \
             waved:  {waved} albums, {} requests, {waved_elapsed:?}",
            server.requests(),
        );
        assert_eq!(serial, waved);
        assert!(waved_elapsed * 2 < serial_elapsed);
    }

    #[test]
    fn opening_the_same_album_twice_costs_one_request() {
        let server = MockServer::start(2, 3, Duration::ZERO);
        let client = server.client();
        let first = client.get_album("al-0").unwrap();
        let second = client.get_album("al-0").unwrap();
        assert_eq!(first.songs.len(), second.songs.len());
        assert_eq!(first.year, second.year);
        assert_eq!(server.requests(), 1, "the second open must be served warm");

        client.get_album("al-1").unwrap();
        assert_eq!(server.requests(), 2, "a different album is its own key");
    }

    /// Opening an artist, then one of their albums, used to re-ask for
    /// a tracklist the artist fetch had already read.
    #[test]
    fn an_artist_page_reopened_costs_nothing() {
        let server = MockServer::start(6, 4, Duration::ZERO);
        let client = server.client();
        assert_eq!(collect_artist_tracks(&client, "ar-1").0.len(), 6);
        // getArtist + one per album + getArtistInfo2
        assert_eq!(server.requests(), 8);
        assert_eq!(collect_artist_tracks(&client, "ar-1").0.len(), 6);
        client.get_album("al-3").unwrap();
        assert_eq!(
            server.requests(),
            8,
            "reopening an artist within the ttl must not re-ask for anything"
        );
    }

    /// The invalidation path: the background catalog sync is what
    /// notices a server's catalog moved, and every cached tracklist
    /// for it has to go at that point rather than waiting out its ttl.
    #[test]
    fn a_changed_catalog_drops_cached_tracklists() {
        let server = MockServer::start(2, 3, Duration::ZERO).with_catalog_albums(10);
        // the sync client and the client the corpus hands the ui are
        // different instances for the same server, exactly as in the
        // app; they share one cache.
        let syncing = server.client();
        let browsing = server.client();

        syncing.all_albums().unwrap(); // first fingerprint
        browsing.get_album("al-0").unwrap();
        browsing.get_album("al-0").unwrap();
        let before = server.requests();

        syncing.all_albums().unwrap(); // unchanged: nothing dropped
        browsing.get_album("al-0").unwrap();
        assert_eq!(
            server.requests(),
            before + 1,
            "an unchanged catalog must not throw the cache away"
        );

        server.replace_catalog();
        syncing.all_albums().unwrap();
        let after_sync = server.requests();
        browsing.get_album("al-0").unwrap();
        assert_eq!(
            server.requests(),
            after_sync + 1,
            "a changed catalog must force the next open to refetch"
        );
    }

    #[test]
    fn a_cached_answer_past_its_ttl_is_not_served() {
        let mut cache = NavCache::default();
        let key = "getAlbum\u{1f}id=al-1".to_string();
        cache.put(key.clone(), serde_json::json!({"album": {}}));
        assert!(cache.get(&key).is_some());
        // backdate past the ttl rather than sleeping through it
        if let Some(entry) = cache.entries.get_mut(&key) {
            entry.at = Instant::now() - NAV_CACHE_TTL - Duration::from_secs(1);
        }
        assert!(
            cache.get(&key).is_none(),
            "nothing may be served for longer than one sync interval"
        );
    }

    /// And what that ttl has to be. The sync is the real invalidation
    /// path; the ttl covers only what a catalog listing cannot see, so
    /// a ttl longer than one sync cycle would serve a tracklist no
    /// pass is going to drop.
    #[test]
    fn the_response_ttl_is_the_sync_interval_itself() {
        assert_eq!(NAV_CACHE_TTL, crate::catalog::AUTO_SYNC_INTERVAL);
    }

    #[test]
    fn the_response_cache_stays_bounded() {
        let mut cache = NavCache::default();
        for i in 0..NAV_CACHE_CAPACITY + 50 {
            cache.put(format!("getAlbum\u{1f}id=al-{i}"), serde_json::json!(i));
        }
        assert_eq!(cache.entries.len(), NAV_CACHE_CAPACITY);
        assert_eq!(cache.order.len(), NAV_CACHE_CAPACITY);
        assert!(
            cache.get("getAlbum\u{1f}id=al-0").is_none(),
            "the oldest entry is the one that goes"
        );
        let newest = format!("getAlbum\u{1f}id=al-{}", NAV_CACHE_CAPACITY + 49);
        assert!(cache.get(&newest).is_some());
    }

    /// Serial-vs-parallel numbers for the artist page against the mock
    /// server's simulated latency; a timing assertion, so it's opt-in
    /// (`cargo test -- --ignored --nocapture`).
    #[test]
    #[ignore = "timing, run explicitly"]
    fn artist_fetch_timing_serial_vs_parallel() {
        const LATENCY: Duration = Duration::from_millis(120);
        let server = MockServer::start(15, 10, LATENCY);
        let client = server.client();

        let started = Instant::now();
        let albums = client.get_artist("ar-1").unwrap();
        let serial: usize = albums
            .iter()
            .map(|a| client.get_album(&a.id).unwrap().songs.len())
            .sum();
        let serial_elapsed = started.elapsed();
        let serial_requests = server.requests();
        let serial_connections = server.connections();

        let server = MockServer::start(15, 10, LATENCY);
        let client = server.client();
        let started = Instant::now();
        let parallel: usize = collect_artist_tracks(&client, "ar-1")
            .0
            .iter()
            .map(|t| t.songs.len())
            .sum();
        let parallel_elapsed = started.elapsed();

        eprintln!(
            "serial:   {serial} songs, {serial_requests} requests, {serial_connections} connections, {serial_elapsed:?}"
        );
        // a second open of the same artist, which is what going back
        // to the sidebar and in again costs.
        let started = Instant::now();
        let reopened: usize = collect_artist_tracks(&client, "ar-1")
            .0
            .iter()
            .map(|t| t.songs.len())
            .sum();
        let reopened_elapsed = started.elapsed();

        eprintln!(
            "parallel: {parallel} songs, {} requests, {} connections, {parallel_elapsed:?}",
            server.requests(),
            server.connections()
        );
        eprintln!(
            "reopened: {reopened} songs, {} requests total, {reopened_elapsed:?}",
            server.requests()
        );
        assert_eq!(serial, parallel);
        assert_eq!(serial, reopened);
        assert!(parallel_elapsed * 2 < serial_elapsed);
        assert!(reopened_elapsed * 10 < parallel_elapsed);
    }

    /// What the artist page actually costs, on the path the app runs:
    /// handshakes per fetch (the metric this area regressed on, see
    /// `artist_fetch_reuses_connections_instead_of_one_per_album`),
    /// time to the album list, time to the first album of tracks on
    /// screen, and time to the whole page. Prints rather than asserts,
    /// same convention as `search::bench_cpu_search`.
    ///
    /// The `slow 8x` rows are the same artist with a long tail of box
    /// sets, which is what tells a work-stealing fan-out apart from a
    /// striped one; everything else is uniform latency, where the two
    /// are the same thing.
    #[test]
    #[ignore = "timing, run explicitly"]
    fn bench_artist_page_fetch() {
        const LATENCY: Duration = Duration::from_millis(20);
        for (label, skew) in [("uniform", 0usize), ("slow 8x", 8)] {
            for albums in [6usize, 15, 60] {
                let server = MockServer::start(albums, 10, LATENCY).with_slow_albums(skew);
                let client = server.client();
                let started = Instant::now();
                let (tx, rx) = mpsc::channel();
                let listed = client.stream_artist_tracks("ar-1", tx).unwrap();
                let list_elapsed = started.elapsed();
                let mut first = None;
                let mut songs = 0usize;
                for event in rx {
                    if let ArtistLoad::Album(tracks) = event {
                        first.get_or_insert_with(|| started.elapsed());
                        songs += tracks.songs.len();
                    }
                }
                let all_elapsed = started.elapsed();
                println!(
                    "{label:<8} {albums:>3} albums @ {LATENCY:?}: {} listed, {songs:>4} songs, \
                     {:>3} requests, {:>2} connections, list {list_elapsed:?}, \
                     first album {:?}, whole page {all_elapsed:?}",
                    listed.len(),
                    server.requests(),
                    server.connections(),
                    first.unwrap_or_default(),
                );
            }
        }
    }

    fn cfg(url: &str, user: &str) -> NavidromeConfig {
        NavidromeConfig {
            url: url.into(),
            username: user.into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    #[test]
    fn a_client_matches_the_config_it_was_built_from() {
        let c = cfg("https://example.invalid", "ana");
        assert!(Client::new(&c).unwrap().matches(&c));
    }

    /// Normalization is why this lives on `Client`: a trailing slash
    /// must not look like a different server.
    #[test]
    fn a_trailing_slash_is_still_the_same_server() {
        let built = Client::new(&cfg("https://example.invalid", "ana")).unwrap();
        assert!(built.matches(&cfg("https://example.invalid/", "ana")));
    }

    #[test]
    fn a_different_user_or_host_does_not_match() {
        let built = Client::new(&cfg("https://example.invalid", "ana")).unwrap();
        assert!(!built.matches(&cfg("https://example.invalid", "bob")));
        assert!(!built.matches(&cfg("https://other.invalid", "ana")));
    }

    /// The reason stream options are in the match: reusing a client
    /// built before a bitrate change would stream at the old setting.
    #[test]
    fn changed_stream_options_make_it_a_different_client() {
        let base = cfg("https://example.invalid", "ana");
        let built = Client::new(&base).unwrap();
        let mut rebitrated = base.clone();
        rebitrated.max_bitrate_kbps = Some(128);
        assert!(!built.matches(&rebitrated));
        let mut retranscoded = base.clone();
        retranscoded.transcode_format = Some("opus".into());
        assert!(!built.matches(&retranscoded));
    }
}

#[cfg(test)]
mod insecure_transport_tests {
    use super::*;

    #[test]
    fn only_remote_plain_http_is_flagged() {
        for fine in [
            "https://music.example.com",
            "http://localhost:4533",
            "http://127.0.0.1:4533",
            "http://192.168.1.20:4533",
            "http://nas:4533",
            "http://nas.local:4533",
            "http://[::1]:4533",
        ] {
            assert!(insecure_transport_warning(fine).is_none(), "{fine}");
        }
        let warning = insecure_transport_warning("http://user:pw@music.example.com:4533").unwrap();
        assert!(warning.contains("plain http"));
        assert!(!warning.contains("pw"), "{warning}");
        assert!(insecure_transport_warning("http://8.8.8.8").is_some());
    }
}
