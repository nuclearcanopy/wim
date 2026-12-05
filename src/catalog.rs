//! Fetching navidrome catalogs, and the thread that keeps them fresh.
//!
//! The other half of main.rs's channel plumbing (see ROADMAP), and the
//! same shape as `enrich`: pure network I/O on its own thread, results
//! handed back over a channel, because `App`, mpv and the terminal are
//! none of them `Send` across the borrow they live behind. Nothing in
//! here touches app state directly except `merge_catalog_into_app`,
//! which is the one function the main thread calls *with* its `App`.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::cache;
use crate::core::{client_for, retain_live_clients};
use crate::notify::Severity;
use crate::{app, config, subsonic};

/// How often the background thread (see `spawn_background_sync`)
/// re-fetches every configured server, so navidrome stays "constantly
/// updating" without the user ever pressing a manual refresh key.
pub const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(45);

/// A completed background sync attempt for one server, tagged by url
/// since several servers' results arrive interleaved on the same
/// channel with no other way to tell them apart. Carries the starred
/// song ids too: they used to be fetched synchronously before the
/// first frame, and they ride the connection this thread is already
/// making rather than needing one of their own.
pub struct BackgroundSyncResult {
    pub url: String,
    pub result: NavidromeEverything,
}

/// What a front end remembers about a server's last sync result: ok or
/// not, and the words that came with it. The message is what makes
/// "the same failure twice" silent while a *changed* failure (a
/// password that went wrong mid-outage) is still worth one notice.
#[derive(Clone, PartialEq, Eq)]
pub struct SyncStatus {
    pub ok: bool,
    pub message: String,
}

/// The one place a `BackgroundSyncResult` becomes user-visible state,
/// shared by both front ends (wim's sync drain and shellswim's
/// `pump_replies`) so the wording and the offline set cannot drift
/// between them. `last` is the per-server memory, keyed by the
/// configured url as it is written in the config (raw); `offline` is
/// the set of servers currently not working, keyed by normalized url
/// to match `Client::base_url()` (what `notify_query_changed` gates
/// remote search against).
///
/// At most one note comes out per call, and none at all when the state
/// did not change. Returns true on an offline->online transition: the
/// cue for the caller's recovery hooks (nav cache drop, view refresh).
pub fn apply_sync_result(
    last: &mut HashMap<String, SyncStatus>,
    offline: &mut HashSet<String>,
    url: &str,
    ok: bool,
    message: Option<&str>,
    notes: &mut Vec<(Severity, String)>,
) -> bool {
    let normalized = subsonic::normalize_url(url);
    let said = message.unwrap_or("failed");
    let previous = last.insert(
        url.to_string(),
        SyncStatus {
            ok,
            message: said.to_string(),
        },
    );
    let changed = previous
        .as_ref()
        .is_none_or(|p| p.ok != ok || p.message != said);
    match (previous, ok) {
        // back from being unreachable: the one transition that means
        // the world changed for the better.
        (Some(p), true) if !p.ok => {
            offline.remove(&normalized);
            notes.push((Severity::Info, format!("{url} is back online")));
            return true;
        }
        (_, true) => {
            offline.remove(&normalized);
        }
        // never online to go offline from: failing the first connect
        // is its own (never silent) message, already naming the host.
        (None, false) => {
            offline.insert(normalized);
            notes.push((Severity::Error, said.to_string()));
        }
        // a real transition, or a failure whose words changed
        // mid-outage: once, never per probe.
        (Some(_), false) if changed => {
            offline.insert(normalized);
            notes.push((Severity::Alert, format!("{said}; retrying")));
        }
        // same failure as last time: the state did not change, so
        // neither does the screen.
        (Some(_), false) => {
            offline.insert(normalized);
        }
    }
    false
}

/// Whether the first sync is still incomplete: some configured server
/// has yet to report anything, and nothing has answered ok yet. Keeps
/// "connecting..." honest, and clears it the moment there is nothing
/// left to connect to.
pub fn sync_still_starting(
    reported: &HashMap<String, SyncStatus>,
    configured: &[config::NavidromeConfig],
) -> bool {
    !reported.values().any(|s| s.ok)
        && configured
            .iter()
            .any(|nav| !reported.contains_key(&nav.url))
}

/// How long until an unreachable server is probed again, per failed
/// probe (0 on entering the offline state): 5s, 10s, then
/// `PROBE_CAP` forever. Worst-case recovery detection is
/// `PROBE_CAP`, and a probe is one `ping` against the ~65 requests a
/// full pass costs, so a dead server is *cheaper* to keep around than
/// re-fetching it every `AUTO_SYNC_INTERVAL` used to be.
const PROBE_BASE: Duration = Duration::from_secs(5);
const PROBE_CAP: Duration = Duration::from_secs(15);

/// The recovery-probe schedule. Pure, so the sequence is one unit
/// test and tests can run the whole cadence in milliseconds.
fn probe_delay(fails: u32) -> Duration {
    PROBE_BASE
        .saturating_mul(2u32.saturating_pow(fails.min(2)))
        .min(PROBE_CAP)
}

/// Runs forever on its own thread, re-fetching every server's catalog
/// on a timer and reporting each attempt back over `result_tx`; the
/// main thread owns `App`/mpv/the terminal, none of which are `Send`
/// across this boundary, so this only ever does pure network I/O and
/// hands the result back rather than touching app state directly.
/// `servers_rx` lets the main thread push an updated server list (add/
/// remove a profile) without restarting the thread. This is also the
/// initial connect: it fetches first and waits afterwards, so a
/// configured server is reached as fast as the network allows without
/// anything on the main thread blocking on it.
pub fn spawn_background_sync(
    initial_servers: Vec<config::NavidromeConfig>,
    result_tx: mpsc::Sender<BackgroundSyncResult>,
    servers_rx: mpsc::Receiver<Vec<config::NavidromeConfig>>,
) {
    thread::spawn(move || {
        sync_loop(
            initial_servers,
            &result_tx,
            &servers_rx,
            fetch_navidrome_everything,
            probe_delay,
        )
    });
}

/// The cadence state machine per server. `Online` is "fetch every
/// `AUTO_SYNC_INTERVAL`"; `Offline` is "the server never answered, so
/// probe it cheaply until it does" (see `probe_delay`). A server that
/// answers but errors (5xx, refused credentials, a captive portal)
/// stays `Online`: a congested-but-alive link must not oscillate
/// between full fetches and probes.
#[derive(Clone, Copy)]
enum Health {
    Online,
    /// Never answered. `fails` counts failed probes; the next one is
    /// `probe_schedule(fails)` away.
    Offline {
        fails: u32,
    },
}

/// Per-server state inside the loop.
struct ServerState {
    health: Health,
    /// When this server is looked at next: `AUTO_SYNC_INTERVAL` after
    /// its last fetch, `probe_schedule(fails)` after its last probe.
    next_due: Instant,
    /// The friendly message last delivered for this server, so one
    /// failure is reported once, not per pass and not per probe.
    last_error: Option<String>,
}

/// What one server's slot in a pass produced. `fetch` is the catalog
/// outcome when a full fetch ran; `reach` is a reachability probe:
/// the whole answer for an offline server's recovery check, or a
/// failed fetch's "did the server answer at all" classification.
/// `built` is a client the slot had to build, kept warm for the next
/// pass.
struct Slot {
    url: String,
    fetch: Option<NavidromeEverything>,
    reach: Option<subsonic::Reachability>,
    built: Option<Arc<subsonic::Client>>,
}

/// One server's slot in one pass: the action is decided from its
/// health (full fetch vs recovery probe), and a probe that finds the
/// network back runs the full fetch right away, same thread, warm
/// connection. Runs on a worker inside the pass's `thread::scope`.
fn pass_slot(
    nav: &config::NavidromeConfig,
    down: bool,
    clients: &[Arc<subsonic::Client>],
    fetch: &impl Fn(&config::NavidromeConfig, &[Arc<subsonic::Client>]) -> NavidromeEverything,
) -> Slot {
    let url = nav.url.clone();
    if !down {
        let result = fetch(nav, clients);
        // a failed fetch has to be classified: "the server never
        // answered" alone is what earns the probe cadence.
        let mut slot = Slot {
            url,
            fetch: Some(result),
            reach: None,
            built: None,
        };
        if slot.fetch.as_ref().is_some_and(|r| r.is_err()) {
            let client = client_for(nav, clients).ok();
            slot.reach = client.as_ref().map(|c| c.reachability());
            slot.built = client;
        }
        return slot;
    }
    let Some(client) = client_for(nav, clients).ok() else {
        // not even a client to probe with (a config nothing parses
        // into): as unreachable as it gets.
        return Slot {
            url,
            fetch: None,
            reach: Some(subsonic::Reachability::Unreachable { why: String::new() }),
            built: None,
        };
    };
    let reach = client.reachability();
    if !reach.answered() {
        return Slot {
            url,
            fetch: None,
            reach: Some(reach),
            built: Some(client),
        };
    }
    let mut live = clients.to_vec();
    live.push(client.clone());
    Slot {
        url,
        fetch: Some(fetch(nav, &live)),
        reach: Some(reach),
        built: Some(client),
    }
}

/// Adopts a new configured list. Gone is gone: health, probe cadence
/// and last message all drop with the url, so a re-added profile is a
/// fresh first sync. A kept server keeps its health but is due at
/// once, same as the old "a changed list syncs at once" behavior.
fn adopt_servers(
    servers: &mut Vec<config::NavidromeConfig>,
    state: &mut HashMap<String, ServerState>,
    updated: Vec<config::NavidromeConfig>,
) {
    state.retain(|url, _| updated.iter().any(|nav| &nav.url == url));
    for nav in &updated {
        state
            .entry(nav.url.clone())
            .or_insert_with(|| ServerState {
                health: Health::Online,
                next_due: Instant::now(),
                last_error: None,
            })
            .next_due = Instant::now();
    }
    *servers = updated;
}

/// The loop itself, with the fetch injected: a pass takes as long as
/// the network does, and what happens to its answers when the server
/// list changes underneath it needs no server to test.
/// `probe_schedule` says how long an unreachable server waits before
/// its next recovery probe (see `probe_delay`), injected so tests can
/// run the cadence in milliseconds.
fn sync_loop(
    initial_servers: Vec<config::NavidromeConfig>,
    result_tx: &mpsc::Sender<BackgroundSyncResult>,
    servers_rx: &mpsc::Receiver<Vec<config::NavidromeConfig>>,
    fetch: impl Fn(&config::NavidromeConfig, &[Arc<subsonic::Client>]) -> NavidromeEverything + Sync,
    probe_schedule: impl Fn(u32) -> Duration,
) {
    // seeded through `adopt_servers` like every later list change:
    // the reporting state below is keyed by url and a pass whose slot
    // finds no entry drops its answer on the floor, so servers the
    // loop starts with would sync to nobody until the list changed.
    let mut servers = Vec::new();
    let mut first_pass = true;
    // kept across passes: `Client::new` re-reads `password_file`
    // off disk and starts with a cold connection pool, and this
    // loop runs every 45 seconds for the life of the app, so
    // rebuilding per pass is pure waste. the sync thread cannot see
    // the corpus's clients (different thread), so it keeps its own.
    let mut clients: Vec<Arc<subsonic::Client>> = Vec::new();
    // per-server cadence and reporting state, keyed by the configured
    // url like `BackgroundSyncResult` is.
    let mut state: HashMap<String, ServerState> = HashMap::new();
    adopt_servers(&mut servers, &mut state, initial_servers);
    loop {
        retain_live_clients(&mut clients, &servers);
        let now = Instant::now();
        // a pass covers whichever servers are due: an online one on
        // its interval, an offline one on its probe schedule. all in
        // one scope, so five black-holed servers cost five concurrent
        // connect timeouts, not five in series.
        let slots: Vec<Slot> = thread::scope(|scope| {
            // shared refs, so the per-server closures below capture
            // copies rather than moving anything out of this scope.
            let clients: &[Arc<subsonic::Client>] = &clients;
            let fetch = &fetch;
            let handles: Vec<_> = servers
                .iter()
                .filter(|nav| state.get(&nav.url).is_none_or(|s| s.next_due <= now))
                .map(|nav| {
                    let down = matches!(
                        state.get(&nav.url).map(|s| s.health),
                        Some(Health::Offline { .. })
                    );
                    let url = nav.url.clone();
                    (
                        url.clone(),
                        scope.spawn(move || pass_slot(nav, down, clients, fetch)),
                    )
                })
                .collect();
            handles
                .into_iter()
                .map(|(url, handle)| {
                    handle.join().unwrap_or_else(|_| Slot {
                        url,
                        fetch: Some(Err("panicked while syncing".to_string())),
                        reach: None,
                        built: None,
                    })
                })
                .collect()
        });
        if first_pass && !servers.is_empty() {
            crate::trace_mark!("navidrome: first sync landed");
            first_pass = false;
        }
        // the list is read *before* the answers go out, because a pass
        // lasts as long as the network does and a profile deleted
        // during one must not have its answer merged; see
        // `stale_sync_reply_tests`.
        let mut outran = false;
        while let Ok(updated) = servers_rx.try_recv() {
            adopt_servers(&mut servers, &mut state, updated);
            outran = true;
        }
        let pass_done = Instant::now();
        for slot in slots {
            if let Some(built) = slot.built {
                if !clients.iter().any(|c| Arc::ptr_eq(c, &built)) {
                    clients.push(built);
                }
            }
            // by url, which is what identifies a reply on this channel
            // (main.rs keys its offline/online map off it).
            if !servers.iter().any(|nav| nav.url == slot.url) {
                continue;
            }
            let Some(server) = state.get_mut(&slot.url) else {
                continue;
            };
            match slot.fetch {
                Some(Ok((catalog, starred))) => {
                    // take delivery of any client this pass had to
                    // build, so the next one reuses it.
                    if !clients.iter().any(|c| Arc::ptr_eq(c, &catalog.client)) {
                        clients.push(catalog.client.clone());
                    }
                    server.health = Health::Online;
                    server.next_due = pass_done + AUTO_SYNC_INTERVAL;
                    server.last_error = None;
                    let result = BackgroundSyncResult {
                        url: slot.url,
                        result: Ok((catalog, starred)),
                    };
                    if result_tx.send(result).is_err() {
                        return; // main thread is gone (shutting down)
                    }
                }
                Some(Err(message)) => {
                    // "never answered" is what earns the probe
                    // cadence; an answered-but-broken server keeps the
                    // regular one so a slow link cannot oscillate.
                    let answered = slot.reach.is_some_and(|r| r.answered());
                    server.health = if answered {
                        Health::Online
                    } else {
                        Health::Offline { fails: 0 }
                    };
                    server.next_due = pass_done
                        + if answered {
                            AUTO_SYNC_INTERVAL
                        } else {
                            probe_schedule(0)
                        };
                    // the delivery discipline: one failure is
                    // reported once, and again only when its words
                    // change (a password that went wrong mid-outage),
                    // never per pass or per probe.
                    if server.last_error.as_deref() != Some(message.as_str()) {
                        server.last_error = Some(message.clone());
                        let result = BackgroundSyncResult {
                            url: slot.url,
                            result: Err(message),
                        };
                        if result_tx.send(result).is_err() {
                            return;
                        }
                    }
                }
                None => {
                    // a probe that stayed unanswered: silence (the
                    // entry failure was reported once), just back off
                    // further.
                    let Health::Offline { fails } = &mut server.health else {
                        continue;
                    };
                    *fails += 1;
                    server.next_due = pass_done + probe_schedule(*fails);
                }
            }
        }
        if outran {
            continue; // a changed list syncs at once, not in 45s
        }
        // sleep until whatever is due next: an offline server's 5s
        // probe must not wait out the interval, and a server due every
        // second must not wake this loop per second either.
        let now = Instant::now();
        let wait = servers
            .iter()
            .filter_map(|nav| state.get(&nav.url))
            .map(|s| s.next_due.saturating_duration_since(now))
            .min()
            .unwrap_or(AUTO_SYNC_INTERVAL)
            .clamp(Duration::from_millis(1), AUTO_SYNC_INTERVAL);
        match servers_rx.recv_timeout(wait) {
            Ok(updated) => adopt_servers(&mut servers, &mut state, updated),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Changes the configured server list **and** tells the sync thread,
/// which is the pairing that was got wrong.
///
/// `spawn_background_sync` keeps its own `servers` vec and its own
/// clients, and `servers_rx` is the only thing that can change either;
/// `retain_live_clients` runs off that list every pass. Three sites
/// mutated `cfg.navidrome_servers` and only one of them sent, so
/// deleting a profile left it being polled every 45s, re-merging its
/// catalog, toasting offline/online for a profile that is gone, and
/// holding the last `Arc<Client>` so the superseded password was never
/// zeroized. Adding one indexed it once and then never auto-resynced,
/// so new albums did not appear until a restart.
///
/// Takes the edit as a closure so the two halves cannot be done
/// separately: there is no way to reach the vec through here without
/// the send. Persisting stays the caller's, because the add paths also
/// warn about a plaintext password and the delete path does not.
pub fn edit_servers(
    cfg: &mut config::Config,
    servers_tx: &mpsc::Sender<Vec<config::NavidromeConfig>>,
    edit: impl FnOnce(&mut Vec<config::NavidromeConfig>),
) {
    edit(&mut cfg.navidrome_servers);
    // a dead receiver only means the sync thread is gone (shutting
    // down), the same stance every other channel in here takes.
    let _ = servers_tx.send(cfg.navidrome_servers.clone());
}

/// The catalog shape fetched over the wire, kept separate from `App` so
/// a background thread can fetch it without touching app state (which
/// isn't `Send` across the mpv/terminal borrow it lives behind).
pub struct FetchedCatalog {
    client: Arc<subsonic::Client>,
    artists: Vec<subsonic::Artist>,
    albums: Vec<subsonic::Album>,
    playlists: Vec<subsonic::Playlist>,
    /// What this fetch could not do and did not fail over: a startup
    /// cache that could not be written, a starred list that did not
    /// answer. Carried rather than reported here because this runs on
    /// a thread with no notification area; `merge_catalog_into_app` is
    /// what hands them to the caller.
    warnings: Vec<String>,
}

impl FetchedCatalog {
    fn summary(&self) -> String {
        format!(
            "{} artists, {} albums, {} playlists indexed",
            self.artists.len(),
            self.albums.len(),
            self.playlists.len()
        )
    }
}

/// One catalog fetch's outcome. A panicked thread and a failed request
/// are the same thing to the caller: we do not know what this server
/// has, so nothing may be reconciled against it.
pub fn fetched<T>(
    joined: thread::Result<anyhow::Result<Vec<T>>>,
    what: &str,
) -> Result<Vec<T>, String> {
    match joined {
        Ok(Ok(v)) => Ok(v),
        // a network failure's message is already the whole line
        // ("can't reach {host}: ..."), so it is handed on as-is:
        // prefixing it with "{what} failed: " words the same fact
        // twice, and the event loop names the server above it anyway.
        Ok(Err(e)) if e.downcast_ref::<subsonic::NetError>().is_some() => Err(e.to_string()),
        Ok(Err(e)) => Err(format!("{what} failed: {e}")),
        Err(_) => Err(format!("{what} panicked")),
    }
}

/// The three catalog listings for one server, plus the startup cache
/// write they feed. A typo'd url or password surfaces as an error
/// rather than as an empty catalog, which would be a claim that the
/// server has nothing. Pure network I/O, safe to call from any thread.
pub fn fetch_navidrome_catalog(
    nav: &config::NavidromeConfig,
    live: &[Arc<subsonic::Client>],
) -> Result<FetchedCatalog, String> {
    // no `ping` first: a failing fetch below says everything a ping
    // would have, and the ping was a whole extra serial round trip on
    // every pass (one per server per 45s sync, so ~80 wasted requests
    // an hour). `Client::new` can still fail on a bad config, which is
    // local and free to check.
    let client = client_for(nav, live).map_err(|e| format!("connection failed: {e}"))?;
    // getArtists returns everything in one call, getAlbumList2 is
    // paginated (see subsonic.rs). songs stay fetched on demand (per
    // album/playlist/artist opened) rather than indexed eagerly; a
    // library this size could be enormous and isn't needed up front
    // for search to work on artists/albums. these three are
    // independent requests; fetching them concurrently instead of one
    // after another is most of the difference between this feeling
    // instant and feeling like three round-trips stacked up.
    //
    // every one of these is propagated, never defaulted to empty.
    // `Corpus::reconcile_server` drops what a server no longer lists,
    // so an empty list is a *claim* that the server has nothing; a
    // failed request that defaulted to empty would make a network blip
    // delete that server's whole library from the corpus and then
    // persist the deletion through `save_catalog`.
    let (artists, albums, playlists) = thread::scope(|scope| {
        let artists = scope.spawn(|| client.all_artists());
        let albums = scope.spawn(|| client.all_albums());
        let playlists = scope.spawn(|| client.playlists());
        (
            fetched(artists.join(), "artists"),
            fetched(albums.join(), "albums"),
            fetched(playlists.join(), "playlists"),
        )
    });
    let (artists, albums, playlists) = (artists?, albums?, playlists?);
    // persisted here, not where it gets merged: every caller of this
    // is already off the main thread (or already blocking on the
    // network), and serializing a catalog is not something to spend a
    // frame on. a no-op when nothing changed.
    //
    // not fatal to the fetch: this catalog is good, and refusing it
    // over a cache write would leave the corpus with nothing. but not
    // swallowed either, since the startup cache is the whole reason
    // the next launch paints a library instead of "connecting...",
    // and a read-only or full cache dir used to lose it in silence.
    // same stance as `config::save_or_warn`.
    let warnings = cache::save_catalog(&client, &artists, &albums, &playlists)
        .err()
        .map(|e| cache_warning_for(&nav.url, &e))
        .into_iter()
        .collect();
    // tracklists the ui learned since the last pass, then whatever
    // albums still have none; best effort, the next pass retries.
    let _ = crate::tracklists::global().flush();
    spawn_tracklist_prefill(&client, &albums);
    Ok(FetchedCatalog {
        client,
        artists,
        albums,
        playlists,
        warnings,
    })
}

/// Albums whose tracklist one prefill pass fetches at most, so a huge
/// library fills over several syncs instead of one burst.
const TRACKLIST_PREFILL_PER_PASS: usize = 500;
/// Albums fetched between flushes of one prefill pass.
const TRACKLIST_PREFILL_CHUNK: usize = 50;

/// Fetches, off thread, the tracklist of every album `tracklists` has
/// none for yet, so any album lists its whole tracklist offline. One
/// pass at a time: a sync landing while one runs leaves it alone.
fn spawn_tracklist_prefill(client: &Arc<subsonic::Client>, albums: &[subsonic::Album]) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    let store = crate::tracklists::global();
    let key = crate::tracklists::key(client.base_url(), client.username());
    let all: Vec<&str> = albums.iter().map(|a| a.id.as_str()).collect();
    let ids: Vec<String> = store
        .missing(&key, &all)
        .into_iter()
        .take(TRACKLIST_PREFILL_PER_PASS)
        .map(str::to_string)
        .collect();
    if ids.is_empty() || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let client = client.clone();
    thread::spawn(move || {
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        // flushed per chunk, so quitting mid-pass keeps what landed.
        for chunk in refs.chunks(TRACKLIST_PREFILL_CHUNK) {
            client.prefill_tracklists(chunk);
            let _ = store.flush();
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// One wording for the one failure, so the sync path and the
/// add-a-profile path say the same thing. Names the server but
/// nothing else about it; the error itself carries the path.
fn cache_warning_for(url: &str, error: &impl std::fmt::Display) -> String {
    format!(
        "couldn't cache {url}'s library, so the next start has to wait on \
         the network for it: {error}"
    )
}

/// Merges a fetched catalog into the corpus and immediately resyncs
/// whatever's displayed; the one place this happens, so every caller
/// (startup, manual reconnect, add-profile, background auto-sync) gets
/// it for free instead of having to remember it.
///
/// Returns whatever warning the caller owes the user, same idiom as
/// `graphics::ArtProbe::poll`: this runs where there is an `App` but
/// not always a notification area, and the fetch itself happened on a
/// thread that had neither. One string, since one fetch's warnings are
/// one thing that went wrong with it.
pub fn merge_catalog_into_app(app: &mut app::App, catalog: FetchedCatalog) -> Option<String> {
    let FetchedCatalog {
        client,
        artists,
        albums,
        playlists,
        warnings,
    } = catalog;
    app.corpus.reconcile_server(
        cache::ServerCatalog {
            artists,
            albums,
            playlists,
        },
        &client,
    );
    app.resync_results();
    (!warnings.is_empty()).then(|| warnings.join("; "))
}

type NavidromeEverything = Result<(FetchedCatalog, Vec<String>), String>;

/// Catalog + starred-song-ids for one server, fetched together so
/// the startup multi-server pass (see `main`) only connects once per
/// server rather than once for the catalog and again for starred
/// songs. Pure network I/O, safe to call from any thread.
pub fn fetch_navidrome_everything(
    nav: &config::NavidromeConfig,
    live: &[Arc<subsonic::Client>],
) -> NavidromeEverything {
    let mut catalog = fetch_navidrome_catalog(nav, live)?;
    let (starred, warning) = starred_or_warning(&nav.url, catalog.client.get_starred_songs());
    catalog.warnings.extend(warning);
    Ok((catalog, starred))
}

/// The starred song ids, or the warning that stands in for them.
///
/// Not fatal: the catalog itself is good, and refusing it over the
/// star markers would leave the library empty. Not swallowed either,
/// which it was: an empty list is what "nothing on this server is
/// starred" looks like, and that is exactly what the star marker on
/// every row and the direction `core::toggle_star` flips both read, so
/// a `getStarred2` that failed showed a library with no stars in it
/// and said nothing.
fn starred_or_warning(
    url: &str,
    fetched: anyhow::Result<Vec<subsonic::Song>>,
) -> (Vec<String>, Option<String>) {
    match fetched {
        Ok(songs) => (songs.into_iter().map(|s| s.id).collect(), None),
        Err(e) => (Vec::new(), Some(starred_warning_for(url, &e))),
    }
}

/// One wording, same shape as `cache_warning_for`: names the server
/// and what it costs, and leaves the detail to the error.
fn starred_warning_for(url: &str, error: &impl std::fmt::Display) -> String {
    format!("couldn't read {url}'s starred songs, so none of its tracks shows a star: {error}")
}

/// Shared by onboarding, the profile manager's add flow, and reconnect
/// on an existing profile; so none of them can drift out of sync.
/// Doesn't touch `Config` itself: callers decide whether/how to
/// persist (append a new profile vs. just refreshing an existing one).
pub fn index_navidrome_server(
    app: &mut app::App,
    nav: &config::NavidromeConfig,
) -> Result<String, String> {
    // `&[]` on purpose: this runs when a profile is added or
    // reconnected after an edit, where the whole point is to build a
    // client from the credentials as they are now rather than reuse one
    // carrying the old ones.
    let catalog = fetch_navidrome_catalog(nav, &[])?;
    Ok(finish_navidrome_index(app, catalog))
}

/// The fetch half of `index_navidrome_server` on its own thread, for
/// callers that must not block the ui on a slow or dead server. Hand the
/// received catalog to `finish_navidrome_index` on the ui thread.
pub fn spawn_navidrome_index(
    nav: config::NavidromeConfig,
) -> std::sync::mpsc::Receiver<Result<FetchedCatalog, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(fetch_navidrome_catalog(&nav, &[]));
    });
    rx
}

/// The merge half: folds a fetched catalog into the app and words the
/// outcome the way the blocking path always did.
pub fn finish_navidrome_index(app: &mut app::App, catalog: FetchedCatalog) -> String {
    let summary = catalog.summary();
    // this path's `Ok` is shown to the user verbatim, so a failed
    // cache write is said here rather than needing a channel.
    match merge_catalog_into_app(app, catalog) {
        Some(warning) => format!("{summary}; {warning}"),
        None => summary,
    }
}

/// Plain connectivity check (ping only, no catalog fetch) for every
/// configured server at once, so opening the profile manager shows
/// where each one stands immediately rather than making you select
/// each one individually to find out.
pub fn test_navidrome_connectivity(
    servers: &[config::NavidromeConfig],
    live: &[Arc<subsonic::Client>],
) -> Vec<Option<crate::navmanager::ConnectionStatus>> {
    thread::scope(|scope| {
        servers
            .iter()
            .map(|nav| {
                scope.spawn(|| match client_for(nav, live) {
                    Err(_) => crate::navmanager::ConnectionStatus::ConfigurationIssue,
                    // Ping the client the app actually uses so this tests
                    // the same pool and resolved credentials.
                    Ok(client) => crate::navmanager::ConnectionStatus::from(&client.reachability()),
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| {
                Some(
                    handle
                        .join()
                        .unwrap_or(crate::navmanager::ConnectionStatus::Unreachable),
                )
            })
            .collect()
    })
}

/// What `spawn_connectivity_check` answers: the status of each server,
/// keyed by url and user so the answer still lines up if the profile list changed
/// while the checks ran.
pub type ConnectivityReport = Vec<(String, String, Option<crate::navmanager::ConnectionStatus>)>;

/// `test_navidrome_connectivity` off the caller's thread, for opening the
/// profile manager without waiting out a dead server's connect timeout.
pub fn spawn_connectivity_check(
    servers: Vec<config::NavidromeConfig>,
    live: Vec<Arc<subsonic::Client>>,
) -> std::sync::mpsc::Receiver<ConnectivityReport> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let statuses = test_navidrome_connectivity(&servers, &live);
        let _ = tx.send(
            servers
                .into_iter()
                .zip(statuses)
                .map(|(server, status)| (server.url, server.username, status))
                .collect(),
        );
    });
    rx
}

pub fn is_authentication_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "subsonic error 40:",
        "subsonic error 41:",
        "subsonic error 50:",
        "http 401",
        "http 403",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

#[cfg(test)]
mod connectivity_error_tests {
    use super::is_authentication_message;

    #[test]
    fn auth_and_permission_refusals_are_not_reported_as_network_outages() {
        for message in [
            "subsonic error 40: wrong username or password",
            "subsonic error 50: user is not authorized",
            "ping: http 401",
            "ping: http 403",
        ] {
            assert!(is_authentication_message(message), "{message}");
        }
        assert!(!is_authentication_message("ping: http 502"));
        assert!(!is_authentication_message("ping: timed out"));
    }
}

/// What a fetch's outcome may and may not be read as. Named for what
/// it tests and nothing else: this module used to also hold the
/// `retain_live_clients` tests below, which are about a different
/// function on a different thread.
#[cfg(test)]
mod fetch_outcome_tests {
    use super::*;

    #[test]
    fn a_failed_fetch_is_an_error_not_an_empty_catalog() {
        let failed: thread::Result<anyhow::Result<Vec<u8>>> =
            Ok(Err(anyhow::anyhow!("502 bad gateway")));
        let got = fetched(failed, "artists");
        assert!(got.is_err(), "a failed fetch must not read as empty");
        assert!(got.unwrap_err().contains("502"), "the cause should survive");
    }

    /// A network failure's message is already the whole line, so
    /// prefixing it with "{what} failed: " would word the same fact
    /// twice (and the event loop names the server above it already).
    #[test]
    fn a_network_failure_is_handed_on_as_one_line() {
        let failed: thread::Result<anyhow::Result<Vec<u8>>> =
            Ok(Err(anyhow::Error::new(subsonic::NetError::new(
                "getArtists",
                "navidrome.ankhseraph.com",
                subsonic::NetFailure::HostNotFound,
                "getArtists: Dns Failed: resolve dns name 'navidrome.ankhseraph.com:443'",
            ))));
        let got = fetched(failed, "artists").unwrap_err();
        assert_eq!(
            got,
            "can't reach navidrome.ankhseraph.com: server not found (check your network connection)"
        );
    }

    #[test]
    fn a_panicked_fetch_thread_is_also_an_error() {
        let panicked: thread::Result<anyhow::Result<Vec<u8>>> =
            Err(Box::new("thread died") as Box<dyn std::any::Any + Send>);
        assert!(fetched(panicked, "albums").is_err());
    }

    /// A server that genuinely has nothing is still a legitimate answer
    /// and must stay distinguishable from a failure, since that is the
    /// case reconciliation exists to handle.
    #[test]
    fn a_genuinely_empty_server_still_succeeds() {
        let empty: thread::Result<anyhow::Result<Vec<u8>>> = Ok(Ok(Vec::new()));
        assert_eq!(fetched(empty, "playlists").unwrap(), Vec::<u8>::new());
    }

    /// A catalog can only *fail* to be cached behind a live server, so
    /// what is reachable here is the carry: a fetch that could not be
    /// persisted still reconciles into the corpus (refusing it would
    /// leave the library empty over a cache write), and the warning
    /// comes back out for the caller to push.
    #[test]
    fn a_catalog_that_could_not_be_cached_still_merges_and_hands_the_warning_back() {
        let profile = nav_for_merge();
        let client = Arc::new(subsonic::Client::new(&profile).unwrap());
        let mut app = app::App::new(crate::search::Corpus::new());

        let warning = merge_catalog_into_app(
            &mut app,
            FetchedCatalog {
                client,
                artists: vec![subsonic::Artist {
                    id: "ar-1".into(),
                    name: "Bladee".into(),
                }],
                albums: Vec::new(),
                playlists: Vec::new(),
                warnings: vec!["disk full".to_string(), "no starred songs".to_string()],
            },
        );
        assert_eq!(
            warning.as_deref(),
            Some("disk full; no starred songs"),
            "every warning a fetch carried must reach the caller, not stop at the merge"
        );
        app.query = "bladee".into();
        app.resync_results();
        assert_eq!(
            app.result_count(),
            1,
            "the catalog itself is good; a cache write must not cost the library"
        );
    }

    fn nav_for_merge() -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: "https://example.invalid".into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// And the wording itself, which both call sites share: the sync
    /// path pushes it as a notification and `index_navidrome_server`
    /// appends it to the summary it returns.
    #[test]
    fn a_catalog_that_could_not_be_cached_says_so() {
        let warning = cache_warning_for(
            "https://music.example.invalid",
            &"No space left on device (os error 28)",
        );
        assert!(
            warning.contains("https://music.example.invalid"),
            "which server: {warning}"
        );
        assert!(warning.contains("next start"), "what it costs: {warning}");
        assert!(warning.contains("os error 28"), "and the cause: {warning}");
    }
}

/// What a starred-songs read's outcome may be read as. Its own module
/// rather than joining `fetch_outcome_tests`: that one is about the
/// three catalog listings, whose failure stops the whole fetch, and
/// this one is about the half that deliberately does not.
#[cfg(test)]
mod starred_outcome_tests {
    use super::*;

    fn song(id: &str) -> subsonic::Song {
        subsonic::Song {
            id: id.into(),
            title: "Icedancer".into(),
            artist: "Bladee".into(),
            album: "Icedancer".into(),
            duration: None,
            genres: Vec::new(),
        }
    }

    /// The silent half of a sync: `getStarred2` failing returned an
    /// empty list, which is indistinguishable from "nothing here is
    /// starred" and is read as exactly that by every star marker.
    #[test]
    fn a_failed_starred_read_is_a_warning_not_an_empty_list() {
        let (starred, warning) = starred_or_warning(
            "https://music.example.invalid",
            Err(anyhow::anyhow!("getStarred2: http 500")),
        );
        assert!(starred.is_empty(), "there is nothing to report as starred");
        let warning = warning.expect("a failed starred read said nothing at all");
        assert!(
            warning.contains("https://music.example.invalid"),
            "which server: {warning}"
        );
        assert!(warning.contains("star"), "what it costs: {warning}");
        assert!(warning.contains("http 500"), "and the cause: {warning}");
    }

    /// The positive control the test above needs: a server where
    /// nothing is starred is a legitimate empty answer and must stay
    /// silent, or the warning fires on every sync for everyone.
    #[test]
    fn a_server_with_nothing_starred_warns_about_nothing() {
        let (starred, warning) = starred_or_warning("https://a.invalid", Ok(Vec::new()));
        assert!(starred.is_empty());
        assert_eq!(warning, None);
    }

    #[test]
    fn a_starred_read_that_answered_is_its_song_ids() {
        let (starred, warning) =
            starred_or_warning("https://a.invalid", Ok(vec![song("s1"), song("s2")]));
        assert_eq!(starred, vec!["s1".to_string(), "s2".to_string()]);
        assert_eq!(warning, None);
    }

    /// And the call site, which is what actually bypassed it: the
    /// decision above is only reached if the fetch goes through it and
    /// the warning is carried out on the catalog. Reaching this
    /// behaviourally needs a server that answers the three catalog
    /// endpoints and then fails `getStarred2`.
    #[test]
    fn the_sync_carries_the_starred_warning_rather_than_defaulting() {
        let src = include_str!("catalog.rs");
        let at = src
            .find("pub fn fetch_navidrome_everything(")
            .expect("fetch_navidrome_everything moved or was renamed");
        assert!(
            at < src.find("#[cfg(test)]").expect("no test module"),
            "the anchor has to be the real function, not a test"
        );
        let body = &src[at..];
        let body = &body[..body.find("\n}\n").expect("an unterminated fn")];
        assert!(
            body.contains("starred_or_warning("),
            "the starred read decides its own outcome again:\n{body}"
        );
        assert!(
            body.contains("warnings.extend("),
            "a warning nothing carries out is a silent failure:\n{body}"
        );
    }
}

/// Changing the configured server list, which is one step and not
/// two. Its own module: this is the seam between the main thread and
/// the sync thread, where `kept_client_tests` below is about what the
/// sync thread then does with the list it was handed.
#[cfg(test)]
mod server_list_tests {
    use super::*;

    fn nav(url: &str) -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    fn with(servers: Vec<config::NavidromeConfig>) -> config::Config {
        config::Config {
            navidrome_servers: servers,
            ..Default::default()
        }
    }

    /// Removing a profile has to reach the sync thread, which is the
    /// only way it can stop polling one. Asserted all the way through
    /// to the client being dropped, because that is what the symptoms
    /// are: a profile you deleted still re-merging its catalog and
    /// still toasting, and its password never zeroized.
    #[test]
    fn removing_a_profile_reaches_the_sync_thread_and_drops_its_client() {
        let (tx, rx) = mpsc::channel();
        let mut cfg = with(vec![nav("https://a.invalid"), nav("https://b.invalid")]);
        let mut clients = vec![
            Arc::new(subsonic::Client::new(&nav("https://a.invalid")).unwrap()),
            Arc::new(subsonic::Client::new(&nav("https://b.invalid")).unwrap()),
        ];

        edit_servers(&mut cfg, &tx, |servers| {
            servers.remove(0);
        });

        assert_eq!(cfg.navidrome_servers.len(), 1, "the edit itself happened");
        let pushed = rx
            .try_recv()
            .expect("the sync thread is never told, so it keeps polling a deleted profile");
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].url, "https://b.invalid");

        // what the thread does with it, and the reason the send
        // matters: `retain_live_clients` runs off this list every pass.
        retain_live_clients(&mut clients, &pushed);
        assert_eq!(clients.len(), 1, "the removed profile's client has to go");
        assert!(clients[0].matches(&pushed[0]));
    }

    /// And the other direction, which fails quietly rather than
    /// loudly: a profile added at runtime indexed once and was never
    /// auto-resynced, so new albums did not appear until a restart.
    #[test]
    fn adding_a_profile_reaches_the_sync_thread() {
        let (tx, rx) = mpsc::channel();
        let mut cfg = with(vec![nav("https://a.invalid")]);

        edit_servers(&mut cfg, &tx, |servers| {
            servers.push(nav("https://b.invalid"));
        });

        let pushed = rx.try_recv().expect("a new profile is never synced");
        assert_eq!(pushed.len(), 2);
        assert_eq!(pushed[1].url, "https://b.invalid");
    }

    /// The point of the closure: the list the thread is told about is
    /// the list after the edit, not a copy taken before it.
    #[test]
    fn the_pushed_list_is_the_edited_one() {
        let (tx, rx) = mpsc::channel();
        let mut cfg = with(vec![nav("https://a.invalid")]);
        edit_servers(&mut cfg, &tx, |servers| servers.clear());
        assert!(
            rx.try_recv().expect("something is pushed").is_empty(),
            "the last profile was removed, so the thread has nothing to poll"
        );
    }
}

/// What the sync thread does with an answer the server list outran.
///
/// A pass is in flight for as long as the network takes (a whole
/// catalog fetch, or a connect timeout against a server that is
/// down), so deleting a profile while one is running is ordinary.
/// `BackgroundSyncResult` is tagged with the url precisely so whose
/// answer it is can be told, and the tag went unconsulted: main.rs
/// keys its offline/online map off it but never asks whether that
/// server is still configured. Its own module rather than inside
/// `server_list_tests`, which is about the main thread's half of the
/// same seam (the edit reaching the thread at all).
#[cfg(test)]
mod stale_sync_reply_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    fn nav(url: &str) -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// Deleting a profile mid-pass used to deliver its answer anyway,
    /// which is `merge_catalog_into_app` re-adding its whole library
    /// to the corpus (and holding its client, so the superseded
    /// password is never zeroized), `remote_starred` re-extended from
    /// it, and an offline/online toast for a profile that is gone.
    #[test]
    fn a_profile_deleted_mid_pass_has_its_answer_dropped() {
        let (result_tx, result_rx) = mpsc::channel();
        let (servers_tx, servers_rx) = mpsc::channel();
        let entered = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let (fetch_entered, fetch_released) = (entered.clone(), released.clone());

        thread::spawn(move || {
            sync_loop(
                vec![nav("https://a.invalid"), nav("https://b.invalid")],
                &result_tx,
                &servers_rx,
                // held open so the delete lands while the pass is in
                // flight. an error rather than a catalog because only
                // this half can be built without a server; both halves
                // reach the user, one as a merge and one as a toast.
                move |nav, _live| {
                    fetch_entered.fetch_add(1, Ordering::SeqCst);
                    while !fetch_released.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(format!("{} is unreachable", nav.url))
                },
                // the cadence is not what these tests are about; any
                // probe they trigger runs in milliseconds.
                |_| Duration::from_millis(50),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while entered.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            entered.load(Ordering::SeqCst),
            2,
            "both servers' fetches have to be in flight for this to be the race"
        );
        servers_tx.send(vec![nav("https://a.invalid")]).unwrap();
        released.store(true, Ordering::SeqCst);

        let mut answered = Vec::new();
        while let Ok(result) = result_rx.recv_timeout(Duration::from_millis(500)) {
            answered.push(result.url);
            if answered.len() > 4 {
                break;
            }
        }
        assert!(
            answered.contains(&"https://a.invalid".to_string()),
            "the profile that is still configured is still answered for: {answered:?}"
        );
        assert!(
            !answered.contains(&"https://b.invalid".to_string()),
            "a deleted profile's answer was delivered: {answered:?}"
        );
    }

    /// The other side of reading the list before the answers go out:
    /// an update consumed there is one `recv_timeout` no longer sees,
    /// and a profile added at runtime must not wait out a whole
    /// interval for its first sync.
    #[test]
    fn a_list_that_changed_mid_pass_is_resynced_at_once() {
        let (result_tx, result_rx) = mpsc::channel();
        let (servers_tx, servers_rx) = mpsc::channel();
        let entered = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let (fetch_entered, fetch_released) = (entered.clone(), released.clone());

        thread::spawn(move || {
            sync_loop(
                vec![nav("https://a.invalid")],
                &result_tx,
                &servers_rx,
                move |nav, _live| {
                    fetch_entered.fetch_add(1, Ordering::SeqCst);
                    while !fetch_released.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(format!("{} is unreachable", nav.url))
                },
                // the cadence is not what these tests are about; any
                // probe they trigger runs in milliseconds.
                |_| Duration::from_millis(50),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while entered.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        servers_tx
            .send(vec![nav("https://a.invalid"), nav("https://b.invalid")])
            .unwrap();
        released.store(true, Ordering::SeqCst);

        // the added profile was not part of the pass in flight, so its
        // answer can only come from a new one, which is 45 seconds
        // away if the update is left to the interval to notice.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_b = false;
        while !saw_b && Instant::now() < deadline {
            if let Ok(result) = result_rx.recv_timeout(Duration::from_millis(100)) {
                saw_b = result.url == "https://b.invalid";
            }
        }
        assert!(
            saw_b,
            "an added profile waits out the whole sync interval before its first pass"
        );
        assert!(
            AUTO_SYNC_INTERVAL > Duration::from_secs(2),
            "this only proves anything while the interval is longer than the wait"
        );
    }
}

/// What a sync outcome makes visible: the delivery discipline (one
/// failure reported once, a changed failure worth a second word, one
/// recovery note) and the shared "connecting..." rule. Both front ends
/// run these exact helpers, so the wording and the offline set cannot
/// drift between wim and shellswim.
#[cfg(test)]
mod sync_reporting_tests {
    use super::*;
    use crate::notify::Severity;

    fn nav(url: &str) -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    fn apply(
        last: &mut HashMap<String, SyncStatus>,
        offline: &mut HashSet<String>,
        url: &str,
        ok: bool,
        message: Option<&str>,
    ) -> (Vec<(Severity, String)>, bool) {
        let mut notes = Vec::new();
        let recovered = apply_sync_result(last, offline, url, ok, message, &mut notes);
        (notes, recovered)
    }

    /// The failure half of the truth table: a first failure is one
    /// error, the identical failure again is silence (the state did
    /// not change), and a failure whose words changed mid-outage is
    /// worth one retrying note.
    #[test]
    fn a_failure_is_reported_once_unless_its_words_change() {
        let mut last = HashMap::new();
        let mut offline = HashSet::new();
        let down = "ping: timed out (check the server and your network)";

        let (notes, recovered) = apply(
            &mut last,
            &mut offline,
            "https://a.example",
            false,
            Some(down),
        );
        assert_eq!(notes, vec![(Severity::Error, down.to_string())]);
        assert!(!recovered);

        let (notes, recovered) = apply(
            &mut last,
            &mut offline,
            "https://a.example",
            false,
            Some(down),
        );
        assert!(notes.is_empty(), "the identical failure twice is silence");
        assert!(!recovered);

        let (notes, _) = apply(
            &mut last,
            &mut offline,
            "https://a.example",
            false,
            Some("ping: wrong username or password"),
        );
        assert_eq!(
            notes,
            vec![(
                Severity::Alert,
                "ping: wrong username or password; retrying".to_string()
            )]
        );
    }

    /// A server that was reachable and now is not is a transition too,
    /// reported the same retrying way.
    #[test]
    fn a_server_that_was_ok_and_now_fails_says_retrying() {
        let mut last = HashMap::new();
        let mut offline = HashSet::new();
        apply(&mut last, &mut offline, "https://a.example", true, None);

        let (notes, recovered) = apply(
            &mut last,
            &mut offline,
            "https://a.example",
            false,
            Some("ping: no route"),
        );
        assert_eq!(
            notes,
            vec![(Severity::Alert, "ping: no route; retrying".to_string())]
        );
        assert!(!recovered);
        assert!(offline.contains("https://a.example"));
    }

    /// Recovery is the one transition that means the world changed for
    /// the better: one info note, the offline set cleared, and the
    /// return value is the caller's cue for its refresh hooks. The
    /// first ok of a fresh server is silent (nothing was wrong).
    #[test]
    fn recovery_is_one_note_and_clears_the_offline_set() {
        let mut last = HashMap::new();
        let mut offline = HashSet::new();
        apply(
            &mut last,
            &mut offline,
            "https://a.example",
            false,
            Some("ping: no route"),
        );
        assert!(offline.contains("https://a.example"));

        let (notes, recovered) = apply(&mut last, &mut offline, "https://a.example", true, None);
        assert!(recovered);
        assert_eq!(
            notes,
            vec![(
                Severity::Info,
                "https://a.example is back online".to_string()
            )]
        );
        assert!(offline.is_empty());

        let (notes, recovered) = apply(&mut last, &mut offline, "https://a.example", true, None);
        assert!(notes.is_empty(), "an unchanged ok is silence");
        assert!(!recovered);

        let (notes, recovered) = apply(&mut last, &mut offline, "https://b.example", true, None);
        assert!(notes.is_empty(), "a first ok was never a problem");
        assert!(!recovered);
    }

    /// The report map keys the configured spelling (raw url); the
    /// offline set keys what `Client::base_url` returns, since that is
    /// what `notify_query_changed` gates against.
    #[test]
    fn the_offline_set_is_keyed_by_normalized_url() {
        let mut last = HashMap::new();
        let mut offline = HashSet::new();
        apply(
            &mut last,
            &mut offline,
            "a.example",
            false,
            Some("ping: no route"),
        );
        assert!(last.contains_key("a.example"), "the map keys the raw url");
        assert!(
            offline.contains(&subsonic::normalize_url("a.example")),
            "the set keys the normalized url"
        );
    }

    /// "connecting..." is over when every configured server has
    /// reported or anything answered ok, whichever comes first: only a
    /// server nothing has been heard from at all keeps it up.
    #[test]
    fn connecting_ends_when_a_server_answers_or_all_have_reported() {
        let servers = vec![nav("https://a.example"), nav("https://b.example")];
        let mut reported = HashMap::new();
        assert!(sync_still_starting(&reported, &servers));

        reported.insert(
            "https://a.example".into(),
            SyncStatus {
                ok: false,
                message: "down".into(),
            },
        );
        assert!(
            sync_still_starting(&reported, &servers),
            "one reported (unreachable), one still to connect to"
        );

        reported.insert(
            "https://b.example".into(),
            SyncStatus {
                ok: false,
                message: "down".into(),
            },
        );
        assert!(
            !sync_still_starting(&reported, &servers),
            "every configured server has answered, even if negatively"
        );

        let mut reported = HashMap::new();
        reported.insert(
            "https://a.example".into(),
            SyncStatus {
                ok: true,
                message: String::new(),
            },
        );
        assert!(
            !sync_still_starting(&reported, &servers),
            "one ok ends it even with a server still unreported"
        );
    }
}

/// The cadence the sync loop runs per server: a full pass every
/// `AUTO_SYNC_INTERVAL` while reachable, and once a fetch finds a
/// server *unanswered*, single-ping probes on the `probe_delay` backoff
/// until one answers, at which point the same pass fills in the full
/// fetch. `sync_loop` runs with an injected fetch and probe schedule,
/// so every claim here is about how often the loop does work, not
/// about any real network.
#[cfg(test)]
mod probe_cadence_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn nav(url: &str) -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: url.into(),
            username: "ana".into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// The real schedule: 5s, 10s, then `PROBE_CAP` forever. The cap
    /// is both the worst-case recovery detection and the reason a dead
    /// server is cheaper to keep than refetching it every interval.
    #[test]
    fn probe_delay_backs_off_and_caps() {
        assert_eq!(probe_delay(0), Duration::from_secs(5));
        assert_eq!(probe_delay(1), Duration::from_secs(10));
        assert_eq!(probe_delay(2), PROBE_CAP);
        assert_eq!(probe_delay(3), PROBE_CAP);
        assert_eq!(probe_delay(100), PROBE_CAP, "no arithmetic blowup");
    }

    /// A raw server that hangs up on every request until `open` is
    /// set, then answers `ping` with ok. Returns its url and a counter
    /// of the requests it actually read.
    fn start_server(open: Arc<AtomicBool>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (counted, open) = (counted.clone(), open.clone());
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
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
                        counted.fetch_add(1, Ordering::SeqCst);
                        if !open.load(Ordering::SeqCst) {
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
                });
            }
        });
        (url, requests)
    }

    /// A server that stops answering is reported once and then probed
    /// cheaply: one `ping` per probe, no full fetch in between and no
    /// repeated message. The first probe that answers runs the full
    /// fetch in the same pass and delivers it, and recovery ends the
    /// probing entirely.
    #[test]
    fn a_dead_server_is_probed_cheaply_until_a_probe_answers() {
        let open = Arc::new(AtomicBool::new(false));
        let (url, requests) = start_server(open.clone());
        let fetches = Arc::new(AtomicUsize::new(0));
        let counted = fetches.clone();
        let (result_tx, result_rx) = mpsc::channel();
        let (_servers_tx, servers_rx) = mpsc::channel();
        thread::spawn(move || {
            sync_loop(
                vec![nav(&url)],
                &result_tx,
                &servers_rx,
                move |nav, _live| {
                    if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err("fetch down".to_string());
                    }
                    Ok((
                        FetchedCatalog {
                            client: Arc::new(subsonic::Client::new(nav).unwrap()),
                            artists: Vec::new(),
                            albums: Vec::new(),
                            playlists: Vec::new(),
                            warnings: Vec::new(),
                        },
                        Vec::new(),
                    ))
                },
                // the real cadence is 5s/10s/15s; milliseconds run
                // the same machine here.
                |_| Duration::from_millis(50),
            )
        });

        let first = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the failed fetch is reported");
        assert!(first.result.is_err());
        // the outage phase: attempts keep dying at the server, and the
        // only work the loop does about it is one ping per probe.
        let deadline = Instant::now() + Duration::from_secs(5);
        while requests.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "dead probes must never trigger a full fetch"
        );
        assert!(
            result_rx.try_recv().is_err(),
            "dead probes are silent: the failure was reported once"
        );

        // the network comes back; the next probe answers and its own
        // pass fills in the full fetch.
        open.store(true, Ordering::SeqCst);
        let second = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recovery delivers");
        assert!(second.result.is_ok());
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            2,
            "exactly one fetch per pass the probe answered"
        );
        assert!(result_rx.try_recv().is_err(), "recovery is delivered once");
        // probing stops at recovery: the request counter freezes.
        let frozen = requests.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            frozen,
            "a recovered server waits out the interval, it is not probed"
        );
    }

    /// A changed server list syncs at once, but a kept server keeps
    /// its cadence: one that is offline is probed again, not refetched
    /// (its health and backoff survive the edit), while the new profile
    /// gets its first pass immediately.
    #[test]
    fn a_changed_list_keeps_a_kept_server_on_its_cadence() {
        let fetch_a = Arc::new(AtomicUsize::new(0));
        let fetch_b = Arc::new(AtomicUsize::new(0));
        let (a_counted, b_counted) = (fetch_a.clone(), fetch_b.clone());
        let (result_tx, result_rx) = mpsc::channel();
        let (servers_tx, servers_rx) = mpsc::channel();
        thread::spawn(move || {
            sync_loop(
                vec![nav("https://a.invalid")],
                &result_tx,
                &servers_rx,
                move |nav, _live| {
                    if nav.url.contains("a.invalid") {
                        a_counted.fetch_add(1, Ordering::SeqCst);
                    } else {
                        b_counted.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(format!("{} is unreachable", nav.url))
                },
                |_| Duration::from_millis(50),
            )
        });

        let first = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a reports");
        assert_eq!(first.url, "https://a.invalid");
        servers_tx
            .send(vec![nav("https://a.invalid"), nav("https://b.invalid")])
            .unwrap();
        let second = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the added profile is synced at once");
        assert_eq!(second.url, "https://b.invalid");

        // several of a's probe windows pass: it is probed and stays
        // silent while b follows it into the same quiet.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            fetch_a.load(Ordering::SeqCst),
            1,
            "a kept offline server is probed, not refetched"
        );
        assert_eq!(fetch_b.load(Ordering::SeqCst), 1);
        assert!(result_rx.try_recv().is_err(), "nothing repeats per probe");
    }
}

/// The clients the sync thread keeps across passes, and when it has
/// to let one go. Split out of the fetch tests above: this is
/// `core::retain_live_clients`, which is also what zeroizes a
/// superseded password when it drops the last `Arc` to a client.
///
/// `retain_live_clients`' single production call site is
/// `spawn_background_sync`, which runs it off the `servers` list
/// `servers_rx` hands it, so **a removal is only reachable once every
/// site that mutates `cfg.navidrome_servers` goes through
/// `edit_servers`**; see its doc for what one that does not costs. An
/// *edit* of an existing profile is still unreachable at runtime for a
/// second reason, which is not this one: nothing in the ui edits a
/// profile in place, so a credential change means editing config.toml
/// and restarting.
#[cfg(test)]
mod kept_client_tests {
    use super::*;
    use crate::subsonic;

    fn nav(url: &str, user: &str) -> config::NavidromeConfig {
        config::NavidromeConfig {
            url: url.into(),
            username: user.into(),
            password: Some("pw".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    /// The sync thread reuses clients across passes, so an edited
    /// profile must not keep syncing through the old one. Dropping it
    /// here is also what zeroizes the superseded password.
    #[test]
    fn an_edited_profile_loses_its_kept_client() {
        let profile = nav("https://example.invalid", "ana");
        let mut clients = vec![Arc::new(subsonic::Client::new(&profile).unwrap())];
        let mut servers = vec![profile];

        retain_live_clients(&mut clients, &servers);
        assert_eq!(clients.len(), 1, "an unchanged profile keeps its client");

        servers[0].max_bitrate_kbps = Some(128);
        retain_live_clients(&mut clients, &servers);
        assert!(
            clients.is_empty(),
            "a changed stream option is an edit; the old client must go"
        );
    }

    #[test]
    fn a_removed_profile_loses_its_kept_client() {
        let profile = nav("https://example.invalid", "ana");
        let mut clients = vec![Arc::new(subsonic::Client::new(&profile).unwrap())];
        retain_live_clients(&mut clients, &[]);
        assert!(clients.is_empty());
    }

    /// Several servers configured: each keeps its own, and only the one
    /// that went away is dropped.
    #[test]
    fn retaining_is_per_server_not_all_or_nothing() {
        let a = nav("https://a.invalid", "ana");
        let b = nav("https://b.invalid", "bob");
        let mut clients = vec![
            Arc::new(subsonic::Client::new(&a).unwrap()),
            Arc::new(subsonic::Client::new(&b).unwrap()),
        ];
        retain_live_clients(&mut clients, std::slice::from_ref(&a));
        assert_eq!(clients.len(), 1);
        assert!(clients[0].matches(&a));
    }
}
