//! The player core: everything a shellsong `Op` can touch that is not
//! a pane. `wim` and `shellswim` both drive this; what they do not
//! share goes through `Surface`, whose default impls decline. Read
//! docs/library-seam.md before moving anything across that line.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::app::{self, Action, LoopMode};
use crate::cache::{self, CacheIndex};
use crate::download::{self, DownloadEvent};
use crate::notify::{Notifications, Severity};
use crate::player::Player;
use crate::playqueue::PlayQueue;
use crate::search::SearchItem;
use crate::shellsong::{self, Console, GoTarget, Op, Program, Target, ViewTarget};
use crate::shellsong_host::{Ramp, SearchSettle};
#[cfg(feature = "dev-telemetry")]
use crate::trace;
use crate::ui::controlsbar::Field;
use crate::ui::results_list::label;
use crate::{
    browse, config, eq, favorites, library, listenbrainz, lyrics, namehint, opensubtitles,
    persistence, queues, search, shellsong_host, subsonic, ui, undo, Focus,
};

/// Local items resolve straight to a file path mpv can load. A remote
/// `Song` resolves straight to a stream url (mpv loads http urls the
/// same as local paths, nothing special needed). Remote `Album`/
/// `Playlist`/`Artist` do NOT resolve here: they represent many
/// tracks, not one, and get expanded into individual `Song` items by
/// `resolve_tracks`/`artist_tracks` before anything ever calls this
/// function on them.
pub fn playable_path(item: &SearchItem) -> Option<String> {
    match item {
        SearchItem::LocalMusic { path, .. } | SearchItem::LocalVideo { path, .. } => {
            Some(path.to_string_lossy().into_owned())
        }
        SearchItem::Song { id, client, .. } => Some(client.stream_url(id)),
        SearchItem::TorBoxFile { resolved_url, .. } => resolved_url.clone(),
        SearchItem::WatchSource { url, .. } => Some(url.expose().to_owned()),
        SearchItem::Silence { secs } => Some(silence_url(*secs)),
        SearchItem::Artist { .. } | SearchItem::Album { .. } | SearchItem::Playlist { .. } => None,
    }
}

/// Play/pause, with the one case where it does not mean that.
///
/// During a between-track gap mpv is paused at the end of a track that
/// has already finished, so unpausing resumes nothing: mpv would sit
/// at the same end and immediately report it again. Pressing play
/// there plainly means "get on with it", so the gap is dropped and the
/// next track starts.
///
/// Shared so the keybind, the bar click and enter on the player cannot
/// disagree. That was a claim rather than a fact for a while: the
/// keybind called `Mpv::toggle_pause` directly and so had none of the
/// gap handling above, while the other two came through
/// `Op::TogglePause`. All three go through here now, which
/// `the_pause_keybind_goes_through_the_shared_toggle` pins.
/// What a skip forward did, so the keybind and the op report the same
/// thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skipped {
    /// Moved the full `n`.
    All,
    /// Hit the end first; `steps` is how far it actually went.
    Short {
        steps: usize,
    },
    /// Nothing upcoming at all.
    AtTheEnd,
    Failed(String),
}

/// Skip forward `n`, asking the queue before mpv.
///
/// Shared for the same reason `toggle_pause` is, and it was the same
/// kind of gap: the keybind did a bare `let _ = player.playlist_next()`
/// and so had **none** of this, while `Op::SkipNext` had all of it.
/// `playlist-next weak` on the last entry replies with an error
/// (measured; see `Mpv::playlist_next`), and the keybind discarded it,
/// so pressing skip on the last track did nothing and said nothing.
///
/// The queue is the right authority: `entries` *is* mpv's playlist by
/// invariant, so if nothing is upcoming here there is nothing for mpv
/// to skip to either. A skip past the end lands on the last track
/// rather than refusing outright, since asking to go forward four with
/// two left plainly means "the end".
pub fn skip_next(player: &dyn Player, queue: &PlayQueue, n: usize) -> Skipped {
    let upcoming = queue.upcoming_len();
    if upcoming == 0 {
        return Skipped::AtTheEnd;
    }
    let steps = n.min(upcoming);
    for _ in 0..steps {
        if let Err(e) = player.playlist_next() {
            return Skipped::Failed(format!("error skipping: {e}"));
        }
    }
    if steps < n {
        Skipped::Short { steps }
    } else {
        Skipped::All
    }
}

pub fn toggle_pause(player: &dyn Player, between: &mut BetweenTracks) -> anyhow::Result<()> {
    if between.holding() {
        between.cancel();
        player.playlist_next()?;
        return player.set_pause(false);
    }
    player.toggle_pause()
}

/// What the host must do about the between-track gap this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapAction {
    /// The gap starts now. mpv has already paused *itself* (that is
    /// what `keep-open` does), so there is nothing to send; this is
    /// only so the host can say so on screen.
    Begin,
    /// The gap is over: advance, and **unpause**, because mpv stays
    /// paused across `playlist-next` once it has held.
    Release,
}

/// The pause between tracks (`gap`), as a state machine over mpv's
/// `eof-reached`.
///
/// Deliberately not "insert a silence entry between every track",
/// which was considered and rejected: it doubles the queue's length,
/// makes every index the user sees wrong, and leaves orphaned gaps
/// behind every removal. This is a property of the session applied at
/// the join instead, so the queue is exactly what the user put in it.
///
/// Pure apart from the `Instant` it is handed, so the whole of it is
/// testable without mpv.
#[derive(Debug, Default)]
pub struct BetweenTracks {
    /// Seconds between tracks, live. `config::gap_seconds` is only
    /// the value this starts at; `gap()` changes it for the session.
    ///
    /// Held here rather than beside it as a loose `f64` because the
    /// gap length, the hold timer and the `keep-open` toggle are one
    /// mechanism: every one of them is meaningless without the other
    /// two, and both front-ends had their own copy of the toggle.
    gap: Duration,
    /// Last `keep-open` written to mpv, so evaluating the toggle every
    /// frame costs no ipc until the answer changes.
    keep_open: Option<bool>,
    until: Option<Instant>,
    /// Whether an `eof` may still start a gap. Cleared when one
    /// starts and set again only once mpv reports it has left the end.
    ///
    /// This is not bookkeeping for its own sake: `Release` sends
    /// `playlist-next`, and `eof-reached` stays true locally until
    /// mpv's own property change arrives a frame or two later. Without
    /// the latch that stale `true` immediately starts a second gap,
    /// and every track gets two.
    rearmed: bool,
}

impl BetweenTracks {
    pub fn new(gap_secs: f64) -> Self {
        BetweenTracks {
            gap: Duration::from_secs_f64(gap_secs.max(0.0)),
            keep_open: None,
            until: None,
            rearmed: true,
        }
    }

    pub fn gap_secs(&self) -> f64 {
        self.gap.as_secs_f64()
    }

    /// `gap(10s)` / `gap(off)`. Turning it off drops a hold being
    /// waited out rather than letting it expire: "off" should mean
    /// off, not "off after this one".
    ///
    /// Reports whether it actually dropped one, which is what earns
    /// the caller's unpause: mpv pauses *itself* at a held end and
    /// stays paused, so a dropped hold is the only pause this owns.
    /// Unpausing whenever the gap came out zero resumed a track the
    /// user had paused by hand.
    pub fn set_gap(&mut self, secs: f64) -> bool {
        self.gap = Duration::from_secs_f64(secs.max(0.0));
        if self.gap.is_zero() && self.holding() {
            self.cancel();
            return true;
        }
        false
    }

    /// The whole per-frame step, which both front-ends had their own
    /// copy of: keep mpv's `keep-open` in step with whether a gap is
    /// wanted, then advance the hold.
    ///
    /// `keep-open` is toggled rather than pinned on because holding
    /// also stops mpv ever going idle, and `idle-active` going quiet
    /// would take the end-of-playlist and loop-all handling with it.
    /// So it is on only while a gap is wanted *and* something is
    /// queued after this track.
    pub fn step(
        &mut self,
        player: &dyn Player,
        eof: bool,
        more_to_play: bool,
        now: Instant,
    ) -> Option<GapAction> {
        let want_hold = !self.gap.is_zero() && more_to_play;
        if self.needs_keep_open(want_hold) {
            let ok = player.set_keep_open(want_hold).is_ok();
            self.keep_open_written(want_hold, ok);
        }
        let action = self.tick(eof, self.gap, more_to_play, now);
        if action == Some(GapAction::Release) {
            let _ = player.playlist_next();
            // measured: mpv stays paused across `playlist-next` once
            // it has held at an end, so this is not redundant. without
            // it the first gap is also the last.
            let _ = player.set_pause(false);
        }
        action
    }

    /// Whether mpv still needs telling, i.e. `want` differs from what
    /// it was last *successfully* told.
    fn needs_keep_open(&self, want: bool) -> bool {
        self.keep_open != Some(want)
    }

    /// Records the outcome of that write.
    ///
    /// Only a successful one updates the memo, and that is the whole
    /// point: the field *is* "what mpv has been told", so recording a
    /// failed write means it is never retried. one dropped ipc message
    /// of `false` then leaves `keep-open` pinned on, mpv never goes
    /// idle, and `idle-active` going quiet takes end-of-playlist and
    /// loop-all with it for the rest of the session.
    fn keep_open_written(&mut self, want: bool, ok: bool) {
        if ok {
            self.keep_open = Some(want);
        }
    }

    /// `eof` is mpv's `eof-reached`, `gap` the configured pause,
    /// `more_to_play` whether anything is queued after this.
    pub fn tick(
        &mut self,
        eof: bool,
        gap: Duration,
        more_to_play: bool,
        now: Instant,
    ) -> Option<GapAction> {
        if !eof {
            self.rearmed = true;
        }
        if let Some(until) = self.until {
            if now < until {
                return None;
            }
            self.until = None;
            return Some(GapAction::Release);
        }
        // `more_to_play` is the guard that keeps the end of the queue
        // the end of the queue: holding there would wait out a gap and
        // then skip into nothing.
        if eof && self.rearmed && more_to_play && !gap.is_zero() {
            self.until = Some(now + gap);
            self.rearmed = false;
            return Some(GapAction::Begin);
        }
        None
    }

    /// How much of the gap is left, for the countdown.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until.map(|until| until.saturating_duration_since(now))
    }

    /// Ends the gap immediately, without advancing. For "the user
    /// asked to get on with it": the caller advances itself, so this
    /// only drops the hold.
    pub fn cancel(&mut self) {
        self.until = None;
        self.rearmed = false;
    }

    pub fn holding(&self) -> bool {
        self.until.is_some()
    }
}

/// Most results `show_results` will print. Past this the list is the
/// flood it was meant to avoid, and a narrower query is the answer.
pub const MAX_ECHOED_RESULTS: usize = 30;

/// Search results as lines to print, for a front-end with no pane to
/// list them in.
///
/// Bare `primary_name`s, not the decorated `results_list::label`:
/// three columns of a 72-cell terminal leave ~22 cells each, which
/// truncates "title · artist (album)" to exactly the useless half, and
/// a bare name is also what you would type back into `play(...)`.
/// Deliberately unnumbered, since no `Target` is addressable by
/// result index from the language and a numbered list would advertise
/// a `play(2)` that does not exist.
///
/// **`shown` is what has already been printed for this query, and it
/// is why this takes a set rather than a slice offset.** A remote
/// server answering after the settle window enriches the corpus and
/// the results are then *re-ranked*, so the late arrivals are not a
/// tail that can be printed by index: a name can move anywhere in the
/// list. Diffing by name is correct whatever the reordering, and it
/// means the second batch prints only what is actually new instead of
/// repeating the first.
pub fn echo_lines(
    results: &[SearchItem],
    shown: &mut HashSet<String>,
    avail: usize,
) -> Vec<String> {
    let room = MAX_ECHOED_RESULTS.saturating_sub(shown.len());
    if room == 0 {
        return Vec::new();
    }
    let mut fresh: Vec<String> = Vec::new();
    let mut held = 0usize;
    for item in results {
        let name = item.primary_name();
        if shown.contains(name) || fresh.iter().any(|f| f == name) {
            continue;
        }
        if fresh.len() == room {
            held += 1;
            continue;
        }
        fresh.push(name.to_string());
    }
    shown.extend(fresh.iter().cloned());
    let mut lines = crate::ui::textfit::columns(&fresh, avail, 3);
    if held > 0 {
        lines.push(format!("+{held} more"));
    }
    lines
}

/// How long what is playing actually is: the entry's own answer where
/// it has one, mpv's reported `duration` otherwise.
///
/// mpv reports ~1s for a generated silence whatever length was asked
/// for (measured, see `silence_url`), so a 15m gap drew as a
/// one-second track with a scrubber that filled and sat full for the
/// rest of it. The entry is authoritative *only* where it genuinely
/// knows better; for a real file mpv is the one that has read the
/// container, so this must not become a general-purpose override.
///
/// Used for everything that means "the length of what is playing":
/// the readouts, the scrubber, a scrub's seek target, and the
/// crossfade ramp. The ramp is not cosmetic either: with a 1s
/// duration, `remaining` stayed negative for the whole silence, so it
/// wrote a volume to mpv on **every frame for fifteen minutes**
/// instead of over the last few seconds.
pub fn playing_duration(item: Option<&SearchItem>, reported: Option<f64>) -> Option<f64> {
    match item {
        Some(SearchItem::Silence { secs }) => Some(*secs as f64),
        _ => reported,
    }
}

/// The ffmpeg source mpv loads for a timed silence.
///
/// **Measured, because the obvious reading of this is wrong.** mpv
/// plays it for exactly `secs` (timed: a `d=3` source and a `d=6` one
/// differ by three seconds of wall clock), but it reports
/// `duration` as `00:00:01` whatever `d` says, at every spelling
/// tried (`d=`, `duration=`, with and without explicit rate and
/// channel layout). So playback and ordering are correct and
/// **anything drawing the length of a silence must take it from the
/// entry, not from mpv's `duration` property**, or a 15m gap draws as
/// a one-second track.
pub fn silence_url(secs: u64) -> String {
    format!("av://lavfi:anullsrc=d={secs}")
}
/// Same as `playable_path`, but checks the local cache (see `cache.rs`)
/// for a remote `Song` first: a valid cached file plays back instantly
/// with no network round-trip at all, which is the entire payoff of
/// caching in the first place. Falls through to `playable_path` (a
/// stream url) whenever nothing's cached, or for anything that was
/// never a candidate for caching to begin with.
pub fn resolve_playable(item: &SearchItem, cache: &Arc<Mutex<CacheIndex>>) -> Option<String> {
    if let SearchItem::Song { id, client, .. } = item {
        if let Some(path) = cache.lock().ok().and_then(|mut idx| {
            let previous = idx.cached_path(id);
            // a whole-index clone for rollback is only worth paying when
            // this call can actually replace the path (a legacy plain
            // file being rewrapped); an already-compressed entry cannot,
            // and that is every ordinary play
            let before = previous
                .as_ref()
                .is_some_and(|p| p.extension().is_none_or(|e| e != "zst"))
                .then(|| idx.clone());
            let path = idx
                .compressed_cached_path(id)
                .unwrap_or_else(|_| previous.clone());
            let path = path?;
            if previous.as_ref().is_some_and(|old| old != &path) {
                if idx.save().is_ok() {
                    if let Some(old) = previous {
                        let _ = std::fs::remove_file(old);
                    }
                } else {
                    if let Some(before) = before {
                        *idx = before;
                    }
                    let _ = std::fs::remove_file(&path);
                    return previous;
                }
            }
            Some(path)
        }) {
            if let Ok(playable) = cache::playback_path(&path) {
                return Some(playable.to_string_lossy().into_owned());
            }
        }
        return Some(client.stream_url(id));
    }
    playable_path(item)
}
/// Expands anything that represents more than one track into its
/// actual tracks, so playing/queuing an album, playlist, or artist
/// means playing/queuing every (actual, see `artist_tracks`) song,
/// not the entity itself. Local items and remote songs are already
/// exactly one track, so they pass through unchanged.
/// Where a resolved batch goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Resolve a provider stream off-thread, then replace the current session.
    Play,
    /// Appended, which is what the queue key does.
    Back,
    /// Inserted directly behind what is playing
    /// (`add_to_queue(front, ...)`).
    Front,
    /// Cached to disk rather than queued (`KeyAction::DownloadSelected`,
    /// `Op::Download`). Not a queue destination, but it expands an
    /// album or artist through the very same `resolve_tracks`, so it
    /// shares the resolver rather than growing a fourth one.
    Download,
    /// Listed for the user to choose from rather than played, queued or
    /// cached. Only shellswim asks for it (it has no browse page); like
    /// a download it is not tied to the queue.
    Browse,
}

impl Intent {
    /// For "nothing to {verb} in {album}", so an empty album says
    /// which thing it failed to be.
    pub fn verb(self) -> &'static str {
        match self {
            Intent::Back | Intent::Front => "queue",
            Intent::Play => "play",
            Intent::Download => "download",
            Intent::Browse => "list",
        }
    }

    /// Whether replacing the queue makes this batch meaningless.
    ///
    /// It does for the queue destinations, which is the whole point of
    /// `invalidate`. It does not for a download: the tracks go to disk,
    /// and clearing the queue says nothing about whether you still
    /// want them cached. Sharing one resolver across both would
    /// otherwise have made `Op::ClearQueue` quietly cancel a download
    /// someone asked for seconds earlier.
    pub fn queue_bound(self) -> bool {
        match self {
            Intent::Back | Intent::Front | Intent::Play => true,
            Intent::Download | Intent::Browse => false,
        }
    }
}

/// What `TrackResolver::request` could answer with.
pub enum Resolution {
    /// No round trip was needed, so the caller acts now. A local file
    /// or a single song is already its own track list, and making the
    /// commonest action wait a frame for a thread would be a
    /// regression dressed as a fix.
    Ready(Vec<SearchItem>),
    /// A fetch is running; the label is what to tell the user it is
    /// waiting on. The batch arrives through `poll`.
    Fetching(String),
}

/// Resolves an album, artist or playlist into tracks off-thread, for
/// queueing.
///
/// `resolve_tracks` is a network call, and queueing used to make it on
/// the input path. For an album that is one `getAlbum`; **for an artist
/// it is a `getArtist` plus a `getAlbum` per album**, so pressing the
/// queue key on a prolific artist froze the whole ui for the length of
/// that fan-out.
///
/// Guarded like `browse::Loader` and `lyrics::Loader`, but **the guard
/// counts queue replacements, not requests**, and that difference is
/// the whole design. Those two loaders fill one pane, so a newer
/// request supersedes an older one and latest-wins is right. Queueing
/// *accumulates*: queueing two albums in a row has to queue both, so a
/// per-request counter dropped the first one silently (shipped that
/// way; see ROADMAP).
///
/// So only `invalidate` bumps. Every worker captures the epoch it was
/// spawned in and checks it before sending, and `poll` checks again, so
/// any number of requests can be in flight at once, and replacing the
/// queue disowns all of them. That last part matters more here than
/// elsewhere: a late arrival does not just draw something stale, it
/// *mutates the queue*.
///
/// **Several in flight at once is what makes the order a guard of its
/// own.** The epoch says a batch still belongs to this queue; it says
/// nothing about where in the queue it goes, and the workers finish in
/// whatever order the network answers. Every queue-bound batch mutates
/// the one queue, so each takes a `ticket` when it is asked for and
/// `poll` hands them on in that order, holding an early arrival back.
/// Without it `add_to_queue(front, a)` then `(front, b)` fight for the
/// same insert slot and the order flips run to run; appending two
/// albums interleaves them the same way.
pub struct TrackResolver {
    epoch: Arc<AtomicU64>,
    /// Handed to the next queue-bound request, and the one `poll` will
    /// hand on next. Only `invalidate` can lose a ticket (its workers
    /// give up without sending), and it resets both, so nothing ever
    /// waits on a reply that is not coming.
    next_ticket: u64,
    next_delivery: u64,
    /// Arrived before the ticket in front of it.
    held: Vec<ResolvedBatch>,
    tx: mpsc::Sender<ResolvedBatch>,
    rx: mpsc::Receiver<ResolvedBatch>,
}

struct ResolvedBatch {
    epoch: u64,
    /// `None` for a download: it writes files rather than the queue, so
    /// nothing else is waiting on its position.
    ticket: Option<u64>,
    into: Intent,
    label: String,
    tracks: Result<Vec<SearchItem>, String>,
}

impl Default for TrackResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackResolver {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        TrackResolver {
            epoch: Arc::new(AtomicU64::new(0)),
            next_ticket: 0,
            next_delivery: 0,
            held: Vec::new(),
            tx,
            rx,
        }
    }

    /// Resolves `item` for `into`, instantly where no request is
    /// needed.
    pub fn request(&mut self, item: &SearchItem, into: Intent) -> Resolution {
        if matches!(
            item,
            SearchItem::LocalMusic { .. }
                | SearchItem::LocalVideo { .. }
                | SearchItem::Song { .. }
                | SearchItem::WatchSource { .. }
                | SearchItem::Silence { .. }
        ) {
            // `resolve_tracks` cannot fail for these, but it owns the
            // rule about what they resolve to, so it stays the one
            // place that says so.
            return Resolution::Ready(resolve_tracks(item).unwrap_or_else(|_| vec![item.clone()]));
        }
        self.request_items(vec![item.clone()], item.primary_name().to_string(), into)
    }

    /// Resolve an already-expanded queue into a replacement session. Used for
    /// saved queues containing TorBox identities: every fresh stream URL is
    /// resolved off-thread before mpv's playlist is changed.
    pub fn request_session(&mut self, items: Vec<SearchItem>, label: String) -> Resolution {
        self.request_items(items, label, Intent::Play)
    }

    fn request_items(&mut self, items: Vec<SearchItem>, label: String, into: Intent) -> Resolution {
        // read, not bumped: a second request does not supersede the
        // first, it joins it.
        let epoch = self.epoch.load(Ordering::SeqCst);
        let ticket = into.queue_bound().then(|| {
            let t = self.next_ticket;
            self.next_ticket += 1;
            t
        });
        let (items, tx, shared) = (items, self.tx.clone(), Arc::clone(&self.epoch));
        let sent = label.clone();
        crate::trace_diag!(
            "resolve",
            "start",
            &[
                (
                    "intent",
                    trace::Value::Label(match into {
                        Intent::Play => "play",
                        Intent::Back => "back",
                        Intent::Front => "front",
                        Intent::Download => "download",
                        Intent::Browse => "browse",
                    }),
                ),
                ("items", trace::Value::Num(items.len() as f64)),
            ],
        );
        #[cfg(feature = "dev-telemetry")]
        let started = Instant::now();
        thread::spawn(move || {
            // a panic here would drop this ticket without sending, and the
            // in-order delivery would then hold every later batch forever
            let tracks = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                items.into_iter().try_fold(Vec::new(), |mut acc, item| {
                let mut resolved = resolve_tracks(&item)?;
                for track in &mut resolved {
                    if let SearchItem::TorBoxFile {
                        service,
                        item_id,
                        file_id,
                        client,
                        resolved_url,
                        ..
                    } = track
                    {
                        #[cfg(feature = "dev-telemetry")]
                        let started_at = Instant::now();
                        let response = client
                            .download_url(*service, *item_id, *file_id)
                            .map_err(|e| format!("couldn't resolve TorBox playback link: {e}"))?;
                        let outcome = response.into_data().map_err(|_| {
                            "TorBox could not resolve this file; check download status or account limits"
                                .to_string()
                        });
                        match outcome {
                            Ok(url) => {
                                *resolved_url = Some(url);
                                crate::trace_diag!(
                                    "resolve",
                                    "link-ok",
                                    &[
                                        ("ms", trace::Value::Num(started_at.elapsed().as_secs_f64() * 1000.0)),
                                        ("service", trace::Value::Label(service.as_str())),
                                    ],
                                );
                            }
                            Err(why) => {
                                // the failure is the event; the reason
                                // text goes to the user's notification,
                                // not the log, where it would be the
                                // one free-form string in the file.
                                crate::trace_diag!(
                                    "resolve",
                                    "item-failed",
                                    &[("service", trace::Value::Label(service.as_str()))],
                                );
                                return Err(why);
                            }
                        }
                    }
                }
                acc.append(&mut resolved);
                Ok::<_, String>(acc)
                })
            }))
            .unwrap_or_else(|_| Err("resolving the queue crashed; try again".to_string()));
            if into.queue_bound() && shared.load(Ordering::SeqCst) != epoch {
                crate::trace_diag!("resolve", "stale-dropped", &[]);
                return;
            }
            crate::trace_diag!(
                "resolve",
                "done",
                &[
                    (
                        "ms",
                        trace::Value::Num(started.elapsed().as_secs_f64() * 1000.0)
                    ),
                    (
                        "outcome",
                        trace::Value::Label(if tracks.is_ok() { "ok" } else { "fail" }),
                    ),
                ],
            );
            let _ = tx.send(ResolvedBatch {
                epoch,
                ticket,
                into,
                label: sent,
                tracks,
            });
        });
        Resolution::Fetching(label)
    }

    /// Disowns everything in flight, because the queue they were
    /// resolved against is gone. Called where the queue is replaced
    /// wholesale (`start_session`) or emptied (`Op::ClearQueue`), not
    /// per request.
    pub fn invalidate(&mut self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        // every outstanding ticket belongs to a worker that will now
        // give up without sending, so the ordering has to forget them
        // or the next batch waits on a reply that never comes.
        self.held.clear();
        self.next_delivery = self.next_ticket;
    }

    /// The next batch still belonging to the current queue, if one
    /// landed; queue-bound ones in the order they were asked for.
    pub fn poll(&mut self) -> Option<(Intent, String, Result<Vec<SearchItem>, String>)> {
        let current = self.epoch.load(Ordering::SeqCst);
        loop {
            // whatever was waiting on the ticket just handed on goes
            // before anything newly off the channel.
            if let Some(i) = self
                .held
                .iter()
                .position(|b| b.ticket == Some(self.next_delivery))
            {
                let batch = self.held.remove(i);
                self.next_delivery += 1;
                return Some((batch.into, batch.label, batch.tracks));
            }
            match self.rx.try_recv() {
                Ok(batch) if batch.into.queue_bound() && batch.epoch != current => continue,
                Ok(batch) => match batch.ticket {
                    None => return Some((batch.into, batch.label, batch.tracks)),
                    Some(t) if t == self.next_delivery => {
                        self.next_delivery += 1;
                        return Some((batch.into, batch.label, batch.tracks));
                    }
                    Some(_) => {
                        self.held.push(batch);
                        continue;
                    }
                },
                Err(_) => return None,
            }
        }
    }

    /// Hands a batch straight to `poll`, as a worker would.
    ///
    /// `pub(crate)` so `undo.rs` can state its rule directly. Its
    /// resolver test used to fire two *real* off-thread requests at a
    /// fixture host and wait up to 20s for a control to land, then 2s
    /// to assert the second did not: slow, and the shape three other
    /// tests in this repo already passed for the wrong reason in
    /// (they raced DNS). An injected batch is the same assertion with
    /// no clock in it.
    #[cfg(test)]
    pub(crate) fn deliver(
        &self,
        epoch: u64,
        ticket: Option<u64>,
        into: Intent,
        tracks: Vec<SearchItem>,
    ) {
        let _ = self.tx.send(ResolvedBatch {
            epoch,
            ticket,
            into,
            label: "test".into(),
            tracks: Ok(tracks),
        });
    }

    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// (the ticket the next request takes, the one `poll` is waiting
    /// for), so a test can state the lost-ticket rule in the
    /// resolver's own terms rather than guessing at numbers.
    #[cfg(test)]
    pub(crate) fn tickets(&self) -> (u64, u64) {
        (self.next_ticket, self.next_delivery)
    }
}

/// Appends a resolved batch and says how many. Shared by the queue
/// key's instant path and the drain that handles a fetched one, so the
/// two cannot report differently.
pub fn append_resolved(tracks: &[SearchItem], core: &mut CoreCtx) {
    // counted, not assumed: the old version reported `tracks.len()`,
    // the *requested* count, while silently dropping anything mpv
    // cannot play directly, so a mixed album said "queued 12 tracks"
    // after queueing nine and never mentioned the three.
    let mut queued = 0usize;
    let mut skipped = 0usize;
    if core.app.shuffle {
        // shuffle places each entry at a random slot, so it stays per-item.
        for t in tracks {
            match enqueue_track(core.player, t, core.cache, core.queue, true) {
                Enqueued::Queued { .. } => queued += 1,
                Enqueued::NotPlayable => skipped += 1,
                Enqueued::Failed(why) => {
                    skipped += 1;
                    core.notifications.push(Severity::Error, why);
                }
            }
        }
    } else {
        // in order, so one batched IPC round trip replaces one per track.
        let mut playable = Vec::with_capacity(tracks.len());
        for t in tracks {
            match resolve_playable(t, core.cache) {
                Some(path) => playable.push((t.clone(), path)),
                None => skipped += 1,
            }
        }
        if !playable.is_empty() {
            let paths: Vec<String> = playable.iter().map(|(_, p)| p.clone()).collect();
            let results = core.player.playlist_append_batch(&paths);
            let (accepted, errors) = record_appended(core.queue, playable, results);
            queued += accepted;
            skipped += errors.len();
            for why in &errors {
                core.notifications
                    .push(Severity::Error, format!("error queuing file: {why}"));
            }
            if let Some(note) = reconcile_if_timed_out(core.player, core.queue, &errors) {
                core.notifications.push(Severity::Alert, note);
            }
        }
    }
    if queued == 0 {
        // nothing went in, so "queued 0 tracks" would be the wrong
        // shape of message entirely.
        if skipped > 0 {
            core.notifications.push(
                Severity::Error,
                format!("queued nothing{}", lost_note(skipped)),
            );
        }
        return;
    }
    let note = if queued == 1 {
        "queued 1 track".to_string()
    } else {
        format!("queued {queued} tracks")
    };
    core.notifications
        .push(Severity::Info, format!("{note}{}", lost_note(skipped)));
}

/// Inserts a resolved batch directly behind what is playing.
///
/// Reversed so the batch keeps its own order: each track goes in right
/// after the current one, so inserting them front-to-back would play
/// them backwards.
pub fn front_resolved(tracks: &[SearchItem], core: &mut CoreCtx) -> Result<usize, String> {
    for track in tracks.iter().rev() {
        enqueue_next(track, core)?;
    }
    Ok(tracks.len())
}

pub fn resolve_tracks(item: &SearchItem) -> Result<Vec<SearchItem>, String> {
    match item {
        SearchItem::LocalMusic { .. }
        | SearchItem::LocalVideo { .. }
        | SearchItem::Song { .. }
        | SearchItem::TorBoxFile { .. }
        | SearchItem::WatchSource { .. }
        | SearchItem::Silence { .. } => Ok(vec![item.clone()]),
        SearchItem::Album { id, client, .. } => client
            .get_album(id)
            .map(|details| browse::songs_to_items(details.songs, client))
            .map_err(|e| format!("couldn't load album tracks: {e}")),
        SearchItem::Playlist { id, client, .. } => client
            .get_playlist_songs(id)
            .map(|songs| browse::songs_to_items(songs, client))
            .map_err(|e| format!("couldn't load playlist tracks: {e}")),
        SearchItem::Artist { id, name, client } => {
            artist_tracks(client, id, name).map(|(tracks, _albums)| tracks)
        }
    }
}
/// Every song actually credited to this artist, across every album
/// including compilations. The Global/Various-Artists fix: `getAlbum`
/// returns each song with its own track-level `artist` field, distinct
/// from the album's credited artist (a compilation like navidrome's
/// "Global"/"Various Artists" convention would otherwise hide every
/// song on it from here); filtering by the song's own field instead of
/// the album's works for any compilation, not a hardcoded special case.
/// Every song actually credited to this artist (see the module doc
/// above for the Global/Various-Artists filtering), plus the
/// album list itself for the artist profile's own ALBUMS column.
pub fn artist_tracks(
    client: &Arc<subsonic::Client>,
    artist_id: &str,
    artist_name: &str,
) -> Result<(Vec<SearchItem>, Vec<SearchItem>), String> {
    let mut artist_albums = client
        .get_artist(artist_id)
        .map_err(|e| format!("couldn't load artist: {e}"))?;
    // chronological, not whatever order getArtist happened to return
    // (alphabetical); unknown-year albums sort last rather than first.
    artist_albums.sort_by_key(|a| a.year.unwrap_or(u32::MAX));

    // one getAlbum round-trip per album, done one at a time, was the
    // whole reason opening a prolific artist's profile felt so slow
    // (dozens of sequential network calls, each paying its own
    // latency); they're independent requests, so they go through
    // `album_details`'s bounded pool instead (a thread per album was
    // a socket per album against a real navidrome instance).
    let ids: Vec<&str> = artist_albums.iter().map(|a| a.id.as_str()).collect();
    let details = client.album_details(&ids);

    let mut tracks = Vec::new();
    let mut albums = Vec::new();
    for (artist_album, details) in artist_albums.into_iter().zip(details) {
        let Some(details) = details else { continue };
        // AlbumDetails itself carries no name (see subsonic.rs); each
        // of its own songs does, and they all share one.
        let album_name = details
            .songs
            .first()
            .map(|s| s.album.clone())
            .unwrap_or_default();
        albums.push(SearchItem::Album {
            id: artist_album.id,
            name: album_name,
            artist: artist_name.to_string(),
            client: client.clone(),
        });
        tracks.extend(
            details
                .songs
                .into_iter()
                .filter(|s| s.artist == artist_name)
                .map(|s| SearchItem::Song {
                    id: s.id,
                    title: s.title,
                    artist: s.artist,
                    album: s.album,
                    client: client.clone(),
                }),
        );
    }
    Ok((tracks, albums))
}

/// One configured followed artist's whole discography on one server,
/// for `config::Config::auto_download_artists`. Network I/O: run it on
/// a worker thread and take the songs back over a channel (the shape
/// `catalog` already uses), never on the input path.
///
/// Matched by exact case-insensitive name ("Bladee" finds "bladee" but
/// not "Bladee & Whitearmor"): `search3(name)` first since that is one
/// request, falling back to the full `all_artists()` list for names
/// search3 ranks out of its small result window. The songs come from
/// `artist_tracks`, the one place that already fetches every album and
/// gets compilations right. `Ok` with an empty list means the server
/// simply has no such artist; what (if anything) to say about that is
/// the caller's toast policy, not this function's.
pub fn resolve_followed_artist(
    client: &Arc<subsonic::Client>,
    name: &str,
) -> Result<Vec<SearchItem>, String> {
    let want = name.to_lowercase();
    let found = client
        .search3(name)
        .map_err(|e| format!("couldn't search for {name}: {e}"))?
        .artists
        .into_iter()
        .find(|artist| artist.name.to_lowercase() == want)
        .or_else(|| {
            client
                .all_artists()
                .ok()?
                .into_iter()
                .find(|artist| artist.name.to_lowercase() == want)
        });
    let Some(artist) = found else {
        return Ok(Vec::new());
    };
    let (tracks, _albums) = artist_tracks(client, &artist.id, &artist.name)
        .map_err(|e| format!("couldn't load {name}'s discography: {e}"))?;
    Ok(tracks)
}
/// Local files flip the persisted favorites set; remote songs call
/// navidrome's own star/unstar so it stays in sync with any other
/// subsonic client hitting the same server. Returns the new state.
///
/// The remote half is **optimistic**: the local set flips and the next
/// frame shows it, while the server hears about it on a thread. A star
/// should feel instant, and this used to be a round trip on the
/// keypress. A refusal arrives on `star_tx` and the caller puts the
/// flip back; see `StarFailed`.
pub fn toggle_star(
    item: &SearchItem,
    favorites: &mut favorites::Favorites,
    remote_starred: &mut HashSet<String>,
    star_tx: &mpsc::Sender<StarFailed>,
    // `persist` is injected rather than reached for: `favorites::save`
    // resolves its own path, so a test starring a *local* item would
    // write the real `~/.local/state/wim/favorites.toml`. the same
    // shape `DownloadCtx::persist` took after that hazard cost a real
    // play index.
    persist: fn(&favorites::Favorites) -> anyhow::Result<()>,
) -> Result<bool, String> {
    match item {
        SearchItem::Silence { .. } => Err("a silence cannot be starred".to_string()),
        SearchItem::TorBoxFile { .. } => Err("TorBox account files cannot be starred".to_string()),
        SearchItem::WatchSource { .. } => Err("online Watch sources cannot be starred".to_string()),
        SearchItem::LocalMusic { path, .. } | SearchItem::LocalVideo { path, .. } => {
            let key = path.to_string_lossy().into_owned();
            let now_starred = favorites.toggle(&key);
            // reverted and reported on a failed write, which is what
            // the remote arm below already does through `StarFailed`.
            // this discarded the result, so the star stayed lit for
            // the whole session and was simply gone next launch: the
            // file is the source of truth here exactly as the server
            // is there.
            if let Err(why) = persist(favorites) {
                favorites.toggle(&key);
                return Err(format!("couldn't save favorites: {why}"));
            }
            Ok(now_starred)
        }
        SearchItem::Song { id, client, .. } => {
            let wanted = !remote_starred.contains(id);
            if wanted {
                remote_starred.insert(id.clone());
            } else {
                remote_starred.remove(id);
            }
            let (client, id, tx) = (client.clone(), id.clone(), star_tx.clone());
            thread::spawn(move || {
                let sent = if wanted {
                    client.star(&id)
                } else {
                    client.unstar(&id)
                };
                if let Err(e) = sent {
                    // a dead receiver only means the app is shutting
                    // down, in which case the flip does not matter.
                    let _ = tx.send(StarFailed {
                        id,
                        wanted,
                        error: e.to_string(),
                    });
                }
            });
            Ok(wanted)
        }
        SearchItem::Artist { .. } | SearchItem::Album { .. } | SearchItem::Playlist { .. } => {
            Err("only tracks can be starred".to_string())
        }
    }
}
/// Starred songs browsed the same way an album is: merges every
/// configured server's own starred list with local favorites into one
/// `BrowseView`. Fetched fresh on open rather than cached, same as
/// opening an album, so it can't go stale.
/// A live client for `nav` if the corpus already holds one, else a
/// fresh one. `Client::new` re-reads `password_file` off disk and
/// starts with a cold connection pool, so building one per call is
/// paid for in both disk io and the first round trip.
///
/// Reuse rather than a cached singleton on purpose: these clients are
/// the corpus's own, so the password lives exactly as long as the
/// corpus does and is still zeroized when it drops. Parking one in a
/// `static` would mean it never drops and never zeroizes.
/// Drops any kept client no current profile still describes.
///
/// The sync thread holds clients across passes, so this is what stops
/// a removed or edited profile from being synced through a client
/// carrying the old credentials; dropping it is also what zeroizes
/// that password. `Client::matches` counts the stream options, so a
/// bitrate change is an edit too.
pub fn retain_live_clients(
    clients: &mut Vec<Arc<subsonic::Client>>,
    servers: &[config::NavidromeConfig],
) {
    clients.retain(|c| servers.iter().any(|nav| c.matches(nav)));
}
/// `Result` rather than `Option` so the reason survives: `Client::new`
/// fails on an unreadable `password_file` or a malformed url, and
/// "connection failed" with no cause is a worse error than the one
/// this replaced.
pub fn client_for(
    nav: &config::NavidromeConfig,
    live: &[Arc<subsonic::Client>],
) -> anyhow::Result<Arc<subsonic::Client>> {
    if let Some(live) = live.iter().find(|c| c.matches(nav)) {
        return Ok(live.clone());
    }
    Ok(Arc::new(subsonic::Client::new(nav)?))
}
/// Opens the starred listing through the browse loader, so the
/// keypress returns at once.
///
/// Local favorites are a file read and go into the view immediately;
/// the per-server fetches run on the loader's thread and fold in when
/// they answer. This used to fan out and join before returning, so
/// pressing the key paid for the slowest configured server.
/// Returns the view plus **whatever the caller owes the user**: a
/// server whose client could not be built is silently missing from a
/// starred list otherwise, and `client_for` returns a `Result`
/// precisely so the cause survives (its own doc says "connection
/// failed with no cause is a worse error than the one this
/// replaced"). `.ok()` threw that away, so an unreadable
/// `password_file` showed a short list and said nothing.
pub fn open_starred(
    loader: &mut browse::Loader,
    servers: &[config::NavidromeConfig],
    favorites: &favorites::Favorites,
    live: &[Arc<subsonic::Client>],
) -> (browse::BrowseView, Vec<String>) {
    let local: Vec<SearchItem> = favorites
        .paths()
        .filter_map(|path| persistence::item_from_path(path))
        .collect();
    // resolved here rather than in the loader: `client_for` lives in
    // this module and reuses a live client instead of re-reading
    // `password_file` and starting with a cold pool.
    let mut clients: Vec<Arc<subsonic::Client>> = Vec::new();
    let mut warnings = Vec::new();
    for nav in servers {
        match client_for(nav, live) {
            Ok(client) => clients.push(client),
            Err(why) => warnings.push(format!("{}: {why}", nav.url)),
        }
    }
    (loader.open_starred(local, clients), warnings)
}
/// A subtitle file the background fetch wrote to disk. `sub_add` isn't
/// called there: the `Mpv` handle isn't `Send`, so the main thread
/// loads it when this lands, same division of labor as every other
/// background worker in this file.
/// A star the server refused, so the optimistic local flip has to go
/// back. Carries what the local set was set *to*, which is what
/// reverting needs; the id alone would not say which way.
#[derive(Debug, Clone)]
pub struct StarFailed {
    pub id: String,
    pub wanted: bool,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct SubtitleReady {
    pub path: String,
    pub release: String,
    pub language: String,
    /// The video this was fetched for, by path. Every other async
    /// reply in the tree is tagged (`browse::Loader`'s generation,
    /// `coverart::Cache`'s `Key`, `DownloadEvent`'s id, mpv's
    /// `request_id`) and this one was not; see
    /// `subtitle_belongs_to_playing`, which is the check that makes it
    /// worth carrying.
    pub for_video: String,
}

impl SubtitleReady {
    /// Where the fetch writes what it downloaded: beside the video, so
    /// mpv would find it again on its own next time.
    fn sidecar(video: &std::path::Path) -> std::path::PathBuf {
        video.with_extension("wim-auto.srt")
    }

    /// One constructor rather than a field-by-field literal at the
    /// send, so the tag and the file it describes can only come from
    /// the same path. `subtitle_belongs_to_playing` compares the tag,
    /// and a reply tagged with anything else (or with nothing) lets
    /// every late answer through again.
    fn written_beside(video: &std::path::Path, release: &str, language: &str) -> SubtitleReady {
        SubtitleReady {
            path: Self::sidecar(video).to_string_lossy().into_owned(),
            release: release.to_string(),
            language: language.to_string(),
            for_video: video.to_string_lossy().into_owned(),
        }
    }
}

/// Whether a finished subtitle fetch still belongs to what is playing.
///
/// A fetch is three round trips, so a reply routinely outlives the
/// video it was for: play A then B (or let a queue advance) and A's
/// answer lands while B plays. `Mpv::sub_add` carries mpv's `select`
/// flag and an external track attaches to whatever file is loaded
/// *now*, so loading it unguarded makes A's subtitle B's active
/// subtitle, with a toast naming A's release; which wins is
/// thread-completion order.
///
/// Identity rather than a counter, the shape `coverart::Cache` uses:
/// the fetch already knows the path it was asked about, and a path is
/// what tells two videos apart. It also answers the case a generation
/// would miss, a video followed by music, since an audio track wants
/// no subtitle at all.
/// What a subtitle fetch came back with.
///
/// A failure rides the same channel as a success on purpose: it
/// carries the same video identity, so the same staleness guard
/// applies. A failure for the video you have already moved on from is
/// no more worth saying than a success for it.
#[derive(Debug, Clone)]
pub enum SubtitleOutcome {
    Ready(SubtitleReady),
    /// Nothing was written, and this says why.
    ///
    /// Four returns in the worker used to be silent, and only *one* of
    /// them means "no subtitles exist": a refused key, a failed
    /// download and an unwritable directory looked exactly like it. so
    /// a typo'd `opensubtitles_api_key` was indistinguishable from a
    /// film nobody has subtitled. the no-results case stays silent,
    /// which is what makes silence mean that again.
    Failed {
        for_video: String,
        why: String,
    },
}

impl SubtitleOutcome {
    pub fn for_video(&self) -> &str {
        match self {
            SubtitleOutcome::Ready(sub) => &sub.for_video,
            SubtitleOutcome::Failed { for_video, .. } => for_video,
        }
    }
}

pub fn subtitle_belongs_to_playing(sub: &SubtitleOutcome, playing: Option<&SearchItem>) -> bool {
    matches!(
        playing,
        Some(SearchItem::LocalVideo { path, .. }) if *path.to_string_lossy() == *sub.for_video()
    )
}
/// Starts an opensubtitles search + download on its own thread, same
/// fire-and-forget contract as `fire_playing_now`: a no-op whenever
/// `item` isn't a local video or no api key is configured (the feature
/// is simply off then). Two network round-trips, so it never runs
/// inline; it used to, which on startup meant holding the first frame
/// behind opensubtitles' response time.
///
/// Everything that goes wrong *after* that is reported, because only
/// one of the four ways it can end means "no subtitles exist"; see
/// `SubtitleOutcome::Failed`.
pub fn fire_subtitle_fetch(
    cfg: &config::Config,
    subtitle_tx: &mpsc::Sender<SubtitleOutcome>,
    item: &SearchItem,
) {
    let SearchItem::LocalVideo { path, title } = item else {
        return;
    };
    let Some(api_key) = cfg.resolve_opensubtitles_api_key() else {
        return;
    };
    let language = cfg.subtitle_language.clone();
    let title = title.clone();
    // carried into the worker whole: the reply is tagged with it, and
    // the file is written beside it, and both come out of
    // `SubtitleReady::written_beside` so they cannot disagree.
    let video = path.clone();
    let subtitle_tx = subtitle_tx.clone();
    thread::spawn(move || {
        let key = video.to_string_lossy().into_owned();
        let failed = |why: String| SubtitleOutcome::Failed {
            for_video: key.clone(),
            why,
        };
        let client = opensubtitles::Client::new(api_key);
        let results = match client.search(&title, &language) {
            Ok(results) => results,
            // where a refused key lands, which is the case this
            // whole enum exists for.
            Err(e) => {
                let _ = subtitle_tx.send(failed(format!("subtitle search failed: {e}")));
                return;
            }
        };
        // the one silent ending, and the only one that means what
        // silence used to mean for all four.
        let Some(best) = results.first() else {
            return;
        };
        let bytes = match client.download(best.file_id) {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = subtitle_tx.send(failed(format!("subtitle download failed: {e}")));
                return;
            }
        };
        let sidecar = SubtitleReady::sidecar(&video);
        if let Err(e) = crate::fsutil::atomic_write_beside(&sidecar, &bytes) {
            let _ = subtitle_tx.send(failed(format!("couldn't write {}: {e}", sidecar.display())));
            return;
        }
        let _ = subtitle_tx.send(SubtitleOutcome::Ready(SubtitleReady::written_beside(
            &video,
            &best.release,
            &best.language,
        )));
    });
}
/// What a reply's text is, by the api's own `instrumental` flag rather
/// than "both fields happened to be empty": a real track with missing
/// lyrics data must not be mislabelled instrumental. Shared so wim's
/// pane and shellswim's console cannot disagree about one reply.
pub fn lyrics_text(l: &lyrics::Lyrics) -> String {
    if l.instrumental {
        return "(instrumental, no lyrics)".to_string();
    }
    l.plain
        .clone()
        .or_else(|| l.synced.clone())
        .unwrap_or_else(|| "(no lyrics text available)".to_string())
}

/// (artist, title, album) for a lyrics lookup. Local duration is not
/// carried in `SearchItem`; remote songs can additionally ask their
/// OpenSubsonic server by stable song id.
pub fn lyrics_query(item: &SearchItem) -> Option<(String, String, String)> {
    match item {
        SearchItem::LocalMusic {
            title,
            artist,
            album,
            ..
        } => Some((
            artist.clone().unwrap_or_default(),
            title.clone(),
            album.clone().unwrap_or_default(),
        )),
        SearchItem::Song {
            title,
            artist,
            album,
            ..
        } => Some((artist.clone(), title.clone(), album.clone())),
        _ => None,
    }
}

pub fn lyrics_remote(item: &SearchItem) -> Option<(Arc<subsonic::Client>, String)> {
    match item {
        SearchItem::Song { id, client, .. } => Some((Arc::clone(client), id.clone())),
        _ => None,
    }
}

pub fn lyrics_path(item: &SearchItem) -> Option<&std::path::Path> {
    match item {
        SearchItem::LocalMusic { path, .. } => Some(path),
        _ => None,
    }
}
/// `None` for anything that isn't a single track with a known artist:
/// local video has no artist field at all, and remote browse entries
/// (artist/album/playlist) never reach `now_playing` directly, they're
/// always expanded into `Song`s first via `resolve_tracks`.
pub fn scrobble_metadata(item: &SearchItem) -> Option<listenbrainz::TrackMetadata> {
    match item {
        SearchItem::LocalMusic {
            title,
            artist,
            album,
            ..
        } => Some(listenbrainz::TrackMetadata {
            artist_name: artist.clone()?,
            track_name: title.clone(),
            release_name: album.clone(),
        }),
        SearchItem::Song {
            title,
            artist,
            album,
            ..
        } => Some(listenbrainz::TrackMetadata {
            artist_name: artist.clone(),
            track_name: title.clone(),
            release_name: if album.is_empty() {
                None
            } else {
                Some(album.clone())
            },
        }),
        // the site that earned `Silence` its own variant rather than a
        // `LocalMusic` with an `av://` path: that spelling costs no
        // match arms and would have scrobbled a silence to
        // listenbrainz as a track called "silence".
        SearchItem::Silence { .. }
        | SearchItem::TorBoxFile { .. }
        | SearchItem::WatchSource { .. }
        | SearchItem::LocalVideo { .. }
        | SearchItem::Artist { .. }
        | SearchItem::Album { .. }
        | SearchItem::Playlist { .. } => None,
    }
}
/// A listen ListenBrainz refused, so the host can say so once.
///
/// Modelled on `StarFailed`: the submit runs on a spawned thread, so
/// reporting needs a channel the caller owns. Both results used to be
/// `let _ =`, which made **a revoked token indistinguishable from
/// working**, forever: nothing scrobbles and nothing is said.
#[derive(Debug, Clone)]
pub struct ScrobbleFailed {
    /// `playing now` or `listen`, so the message says which.
    pub kind: &'static str,
    pub error: String,
}

/// Fires a "playing_now" listen on a background thread; fire-and-
/// forget, a slow/failed ListenBrainz request must never block
/// playback or the ui. A no-op if listenbrainz isn't configured (no
/// token) or `item` has no scrobbleable metadata.
///
/// `failed_tx` is how a refusal gets out; see `ScrobbleFailed`.
pub fn fire_playing_now(
    cfg: &config::Config,
    item: &SearchItem,
    failed_tx: Option<&mpsc::Sender<ScrobbleFailed>>,
) {
    let Some(meta) = scrobble_metadata(item) else {
        return;
    };
    let Some(client) = listenbrainz::Client::from_config(cfg) else {
        return;
    };
    let tx = failed_tx.cloned();
    thread::spawn(move || {
        if let Err(e) = client.submit_playing_now(&meta) {
            // a dead receiver only means the app is shutting down.
            if let Some(tx) = &tx {
                let _ = tx.send(ScrobbleFailed {
                    kind: "playing now",
                    error: e.to_string(),
                });
            }
        }
    });
}
/// Fires a "single" (scrobble) listen on a background thread; same
/// fire-and-forget contract as `fire_playing_now`, including how a
/// refusal gets out.
pub fn fire_scrobble(
    cfg: &config::Config,
    item: &SearchItem,
    listened_at: i64,
    failed_tx: Option<&mpsc::Sender<ScrobbleFailed>>,
) {
    let Some(meta) = scrobble_metadata(item) else {
        return;
    };
    let Some(client) = listenbrainz::Client::from_config(cfg) else {
        return;
    };
    let tx = failed_tx.cloned();
    thread::spawn(move || {
        if let Err(e) = client.submit_single(&meta, listened_at) {
            if let Some(tx) = &tx {
                let _ = tx.send(ScrobbleFailed {
                    kind: "listen",
                    error: e.to_string(),
                });
            }
        }
    });
}
/// Per-track scrobble bookkeeping, bundled into one struct (rather than
/// two loose locals threaded through every playback function) so
/// `go_to_previous` doesn't trip clippy's argument-count limit.
/// `start_tracking_playback` resets this every time `now_playing`
/// changes to a new track.
#[derive(Default)]
pub struct ScrobbleState {
    /// Set once the "single" listen has fired for the current track,
    /// so the per-tick threshold check (main loop) only ever fires it
    /// once, not every tick after the threshold is crossed.
    pub scrobbled: bool,
    /// The current track's own start time, not whenever a scrobble
    /// happens to fire; used as the `single` submission's
    /// `listened_at`.
    pub started_unix: Option<i64>,
    /// Where a refused submission goes, if the host wired one.
    ///
    /// It lives here rather than as a fourth argument because
    /// `ScrobbleState` is already threaded to every site that fires a
    /// listen, so this is one construction point instead of three
    /// signatures and a `CoreCtx` field. `None` means nobody is
    /// listening, which is what the tests want (they assert against a
    /// local collector, not a channel).
    pub failed_tx: Option<mpsc::Sender<ScrobbleFailed>>,
}
/// Called from every site that sets `now_playing` to a new `Some(..)`:
/// resets the per-track scrobble bookkeeping and fires "playing_now".
/// Centralized here so each call site is one line instead of
/// repeating all three steps (easy to silently miss one otherwise).
pub fn start_tracking_playback(
    cfg: &config::Config,
    item: &SearchItem,
    scrobble: &mut ScrobbleState,
) {
    scrobble.scrobbled = false;
    scrobble.started_unix = Some(listenbrainz::now_unix());
    fire_playing_now(cfg, item, scrobble.failed_tx.as_ref());
}
/// Replaces mpv's whole playlist and plays `item` immediately. Returns
/// the status line and whether it actually started playing, so the
/// caller can update `now_playing` only on success. Callers are
/// expected to have already run `item` through `resolve_tracks`, so in
/// practice `playable_path` never actually returns `None` here; that
/// arm only exists because `playable_path` is total over `SearchItem`.
pub fn try_play(
    player: &dyn Player,
    item: &SearchItem,
    cache: &Arc<Mutex<CacheIndex>>,
) -> (String, bool, Option<u64>) {
    match resolve_playable(item, cache) {
        Some(path) => match player.load_file(&path) {
            Ok(entry_id) => {
                set_vid_for_item(player, item);
                (format!("playing: {}", label(item)), true, entry_id)
            }
            Err(e) => (format!("error loading file: {e}"), false, None),
        },
        None => (
            "not directly playable (expand via resolve_tracks first)".to_string(),
            false,
            None,
        ),
    }
}
/// mpv defaults to opening its own native window for any file with a
/// video track, including showing embedded cover art as a static
/// "video" for plain audio files; explicitly disabling it for
/// anything that isn't actually `LocalVideo` stops a window from
/// popping up for ordinary music playback. Properly embedding actual
/// video in the workspace is separate, larger work; this is the
/// narrow fix for audio never deserving a window at all.
pub fn video_track_mode(item: &SearchItem) -> &'static str {
    if matches!(
        item,
        SearchItem::LocalVideo { .. }
            | SearchItem::TorBoxFile { video: true, .. }
            | SearchItem::WatchSource { .. }
    ) {
        "auto"
    } else {
        "no"
    }
}

pub fn set_vid_for_item(player: &dyn Player, item: &SearchItem) {
    let _ = player.set_video_track(video_track_mode(item));
    // Give mpv's native window and window-manager task switcher the same
    // user-facing name Wim shows; never expose a torrent release filename.
    let _ = player.set_media_title(&label(item));
}
/// Whether a playlist rewrite starts a fresh session (so "loop all"
/// restarts from it) or just re-lays-out the session already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStart {
    /// A new listening session: selecting a song to play unpauses,
    /// because that is a request to hear it. `loadfile` leaves mpv's
    /// `pause` property alone, so without this a song picked while
    /// the previous one was paused started paused too.
    New,
    /// The same session re-laid-out (back, undo, loop-all restart);
    /// leave the transport state exactly as the user left it.
    Keep,
}
/// The only way mpv's playlist is ever replaced wholesale: `items[0]`
/// takes over from whatever was loaded, the rest are appended for
/// gapless auto-advance, and `queue` is re-pointed at that exact list
/// so index `i` resolves to `items[i]`. Writing both sides here (and in
/// `enqueue_track`/`resync_upcoming`) is what keeps the index map
/// honest; the caller still fires its own track-change hooks for
/// `items[0]`, since `queue` already knows it is at position 0 and will
/// report mpv's confirming `playlist-pos` as `Unchanged`.
pub fn load_playlist(
    player: &dyn Player,
    cache: &Arc<Mutex<CacheIndex>>,
    queue: &mut PlayQueue,
    items: Vec<SearchItem>,
    session: SessionStart,
) -> (String, bool) {
    let total = items.len();
    let (playable, dropped) = resolve_all(items, cache);
    let Some((first, _)) = playable.first() else {
        return (
            if total == 0 {
                "nothing to play".to_string()
            } else {
                format!("nothing playable here ({total} entries could not be resolved)")
            },
            false,
        );
    };
    let (status, played, first_id) = try_play(player, first, cache);
    if !played {
        return (status, false);
    }
    // mpv keeps `pause` across `loadfile`, so a song picked while the
    // previous one was paused would start silent. Selecting a song is
    // a request to hear it; only a fresh session unpauses, while the
    // `Keep` rewrites (back, undo, loop-all) preserve the transport.
    if session == SessionStart::New {
        let _ = player.set_pause(false);
    }
    // only what mpv actually took is stored, which is the whole point:
    // storing an item mpv refused puts every later index off by one.
    // each kept entry carries the id mpv answered its `loadfile` with.
    let mut playable = playable.into_iter();
    // index 0 is already loaded, by `try_play` above.
    let first_item = playable.next().map(|(item, _)| item);
    let rest: Vec<(SearchItem, String)> = playable.collect();
    let paths: Vec<String> = rest.iter().map(|(_, p)| p.clone()).collect();
    let results = if paths.is_empty() {
        Vec::new()
    } else {
        player.playlist_append_batch(&paths)
    };
    let mut kept: Vec<SearchItem> = first_item.into_iter().collect();
    let mut ids = vec![first_id];
    let (accepted, errors) = split_accepted(rest, results);
    for (item, id) in accepted {
        kept.push(item);
        ids.push(id);
    }
    let refused = errors.len();
    match session {
        SessionStart::New => queue.reset_with_ids(kept, ids),
        SessionStart::Keep => queue.rebuild_with_ids(kept, ids),
    }
    let mut status = format!("{status}{}", lost_note(dropped.len() + refused));
    if let Some(note) = reconcile_if_timed_out(player, queue, &errors) {
        status = format!("{status}; {note}");
    }
    (status, true)
}

/// Pairs each batch result with its item, keeping only what mpv accepted
/// (with its entry id, in order) and the error text of what it refused.
fn split_accepted(
    playable: Vec<(SearchItem, String)>,
    results: Vec<anyhow::Result<Option<u64>>>,
) -> (Vec<(SearchItem, Option<u64>)>, Vec<String>) {
    let mut accepted = Vec::with_capacity(playable.len());
    let mut errors = Vec::new();
    for ((item, _), result) in playable.into_iter().zip(results) {
        match result {
            Ok(id) => accepted.push((item, id)),
            Err(e) => errors.push(e.to_string()),
        }
    }
    (accepted, errors)
}

/// Records a batched append in `queue`: only entries mpv accepted, in
/// order, with their ids. Returns how many were recorded and the error
/// text of the rest. Never shuffles; the batch path is for shuffle off.
pub fn record_appended(
    queue: &mut PlayQueue,
    playable: Vec<(SearchItem, String)>,
    results: Vec<anyhow::Result<Option<u64>>>,
) -> (usize, Vec<String>) {
    let (accepted, errors) = split_accepted(playable, results);
    let count = accepted.len();
    for (item, id) in accepted {
        queue.append_with_id(item, id, false);
    }
    (count, errors)
}

/// A timed-out batch may have been partly applied by mpv; reconcile then.
fn reconcile_if_timed_out(
    player: &dyn Player,
    queue: &mut PlayQueue,
    errors: &[String],
) -> Option<String> {
    reconcile_when_timed_out(errors, || reconcile_queue_after_timeout(player, queue))
}

/// The trigger of `reconcile_if_timed_out`, with the reconcile injected
/// so it can be tested without an mpv.
fn reconcile_when_timed_out(
    errors: &[String],
    reconcile: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if errors.iter().any(|e| e.contains("timed out")) {
        reconcile()
    } else {
        None
    }
}

/// Splits `items` into the ones mpv can be handed a path for, paired
/// with that path, and the ones it cannot.
///
/// **The pairing is the fix.** `load_playlist` and `resync_upcoming`
/// each used to skip an unresolvable item while appending to mpv and
/// then store the *whole* vec in `PlayQueue`, breaking the one
/// invariant the index map has (`entries` is mpv's playlist: same
/// items, same order, same length). Every index after the skipped one
/// is then off by one, so an mpv `playlist-pos` resolves to the wrong
/// track: wrong title on the bar, wrong scrobble, wrong art.
///
/// It was unreachable only by luck, because every caller pre-ran
/// `resolve_tracks`; a queue entry kind that does not resolve reaches
/// it immediately, which the timeline's `silence(15m)` would have
/// been.
fn resolve_all(
    items: Vec<SearchItem>,
    cache: &Arc<Mutex<CacheIndex>>,
) -> (Vec<(SearchItem, String)>, Vec<SearchItem>) {
    let mut playable = Vec::with_capacity(items.len());
    let mut dropped = Vec::new();
    for item in items {
        match resolve_playable(&item, cache) {
            Some(path) => playable.push((item, path)),
            None => dropped.push(item),
        }
    }
    (playable, dropped)
}

/// " (n skipped)", or nothing at all when none were.
///
/// Same reasoning as `queues::summarise`: a silently shortened queue is
/// the bug, so the count is always said, but it is a suffix on a status
/// line rather than its own toast, because in the normal case there is
/// nothing to say and the useful half of the message is what played.
fn lost_note(lost: usize) -> String {
    if lost == 0 {
        String::new()
    } else {
        format!(" ({lost} skipped)")
    }
}
/// Appends `item` to mpv's own playlist and to the index map together
/// (plays immediately if nothing was loaded, otherwise queues
/// gaplessly; mpv auto-advances its own playlist with none of the
/// round-trip gap reloading on our end would introduce). While shuffle
/// is on the new entry is then moved into a random upcoming slot, which
/// `App::enqueue` used to do to its own queue copy alone, desyncing it
/// from mpv's strictly-appended playlist on the spot.
/// What `enqueue_track` did, instead of a sentence its callers parse.
///
/// The prefixes used to be the contract, and the callers **disagreed
/// about which ones mattered**: `append_resolved` tested only
/// `starts_with("error")`, so a track mpv cannot play directly was
/// swallowed *and* counted as queued, which is how "queued 12 tracks"
/// could mean nine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enqueued {
    /// In both mpv's playlist and the index map. `note` is the label,
    /// plus a caveat when the shuffle move was refused: the track is
    /// still queued, just not shuffled in, so that is a warning rather
    /// than a failure.
    Queued { note: String },
    /// Nothing mpv can play directly. `resolve_tracks` expands these,
    /// so arriving here means a caller skipped that step; it is a skip
    /// and not an error, and must not count as queued.
    NotPlayable,
    /// mpv or the index map refused.
    Failed(String),
}

impl Enqueued {
    pub fn is_queued(&self) -> bool {
        matches!(self, Enqueued::Queued { .. })
    }
}

pub fn enqueue_track(
    player: &dyn Player,
    item: &SearchItem,
    cache: &Arc<Mutex<CacheIndex>>,
    queue: &mut PlayQueue,
    shuffle: bool,
) -> Enqueued {
    let Some(path) = resolve_playable(item, cache) else {
        return Enqueued::NotPlayable;
    };
    let id = match player.playlist_append(&path) {
        Ok(id) => id,
        Err(e) => return Enqueued::Failed(format!("error queuing file: {e}")),
    };
    let appended = queue.append_with_id(item.clone(), id, shuffle);
    if let Some(to) = appended.moved_to {
        // the shuffle slot was already taken locally, so a refused
        // move has to be put back: `entries` and mpv's playlist agree
        // by index, and one disagreement makes every later operation
        // address the wrong track. this used to be fire and forget,
        // which broke the invariant permanently and said nothing.
        if let Err(e) = player.playlist_move(appended.appended_at, to) {
            queue.move_entry(to, appended.appended_at);
            return Enqueued::Queued {
                note: format!("queued {}, but could not shuffle it in: {e}", label(item)),
            };
        }
    }
    Enqueued::Queued {
        note: format!("queued: {}", label(item)),
    }
}
/// After an mpv reply timed out, a queue mutation may or may not have
/// run. Compares the queue with mpv's own playlist and makes the two agree
/// again without touching what is playing. Entries are matched by the id
/// mpv gave them, so this says exactly *which* entries disagree: ones mpv
/// holds that were never recorded are removed from mpv, and recorded ones
/// mpv never took are forgotten. Entries without an id fall back to
/// comparing lengths. Returns what it did.
pub fn reconcile_queue_after_timeout(player: &dyn Player, queue: &mut PlayQueue) -> Option<String> {
    let playlist = player.playlist().ok()?;
    let entries = playlist.as_array()?;
    let mpv_ids: Vec<Option<u64>> = entries
        .iter()
        .map(|entry| entry.get("id").and_then(serde_json::Value::as_u64))
        .collect();
    let current = entries
        .iter()
        .find(|entry| entry.get("current").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|entry| entry.get("id").and_then(serde_json::Value::as_u64));
    reconcile_by_ids(queue, &mpv_ids, current, |index| {
        let _ = player.playlist_remove(index);
    })
}

/// The decision behind `reconcile_queue_after_timeout`, with mpv's side
/// handed in and its removal injected so it can be tested without mpv.
fn reconcile_by_ids(
    queue: &mut PlayQueue,
    mpv_ids: &[Option<u64>],
    current: Option<u64>,
    mut remove_from_mpv: impl FnMut(usize),
) -> Option<String> {
    let recorded = queue.entry_ids().to_vec();
    // what mpv is playing is never reconciled away: if it is an entry this
    // queue has not heard of (a load whose reply never came), the queue is
    // the stale side, and deleting the track the user just asked for would
    // be worse than the disagreement
    if current.is_some_and(|id| !recorded.contains(&Some(id))) && !queue.entries().is_empty() {
        return None;
    }
    if recorded.iter().chain(mpv_ids).any(Option::is_none) {
        // some entry has no id: all that can be compared is the length
        return match mpv_ids.len().cmp(&recorded.len()) {
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => {
                for index in (recorded.len()..mpv_ids.len()).rev() {
                    remove_from_mpv(index);
                }
                Some(format!(
                    "mpv answered late; dropped {} entries it queued behind wim's back",
                    mpv_ids.len() - recorded.len()
                ))
            }
            std::cmp::Ordering::Less => {
                queue.truncate(mpv_ids.len());
                Some(format!(
                    "mpv never accepted the last {} queued entries; the queue was shortened to match",
                    recorded.len() - mpv_ids.len()
                ))
            }
        };
    }
    let mine: std::collections::HashSet<u64> = recorded.iter().flatten().copied().collect();
    let theirs: std::collections::HashSet<u64> = mpv_ids.iter().flatten().copied().collect();
    let extras: Vec<usize> = mpv_ids
        .iter()
        .enumerate()
        .filter(|(_, id)| id.is_some_and(|id| !mine.contains(&id) && Some(id) != current))
        .map(|(index, _)| index)
        .collect();
    let missing: Vec<usize> = recorded
        .iter()
        .enumerate()
        .filter(|(_, id)| id.is_some_and(|id| !theirs.contains(&id)))
        .map(|(index, _)| index)
        .collect();
    if extras.is_empty() && missing.is_empty() {
        return None;
    }
    // back to front, so each removal leaves the earlier indices valid
    for &index in extras.iter().rev() {
        remove_from_mpv(index);
    }
    for &index in missing.iter().rev() {
        queue.remove(index);
    }
    Some(format!(
        "mpv and wim disagreed after a late reply: removed {} entries mpv queued on its own, forgot {} it never took",
        extras.len(),
        missing.len()
    ))
}

/// Resyncs mpv's upcoming playlist to `items` (after a shuffle)
/// without disturbing whatever's currently playing; mpv's own
/// `playlist-clear` keeps the current file and drops the rest, so both
/// sides end up as `[current] + items` at position 0.
pub fn resync_upcoming(
    player: &dyn Player,
    cache: &Arc<Mutex<CacheIndex>>,
    queue: &mut PlayQueue,
    items: Vec<SearchItem>,
) -> String {
    if let Err(e) = player.playlist_clear() {
        return format!("error resyncing queue: {e}");
    }
    let (playable, dropped) = resolve_all(items, cache);
    let paths: Vec<String> = playable.iter().map(|(_, p)| p.clone()).collect();
    let results = if paths.is_empty() {
        Vec::new()
    } else {
        player.playlist_append_batch(&paths)
    };
    let (accepted, errors) = split_accepted(playable, results);
    let (kept, ids): (Vec<_>, Vec<_>) = accepted.into_iter().unzip();
    // updated even when part of the batch failed, because mpv has
    // *already been cleared*: returning early and leaving `entries` as
    // it was would be exactly the desync this function exists to
    // prevent, and a worse one than the skip bug (every index wrong,
    // not just the ones after a gap).
    queue.replace_upcoming_with_ids(kept, ids);
    let mut status = if errors.is_empty() {
        format!("shuffled{}", lost_note(dropped.len()))
    } else {
        format!("error resyncing queue: {} entries failed", errors.len())
    };
    if let Some(note) = reconcile_if_timed_out(player, queue, &errors) {
        status = format!("{status}; {note}");
    }
    status
}
/// Snapshots now-playing/queue/position/volume for next launch to
/// resume. Best-effort: a failed save just means nothing to resume
/// next time, not worth surfacing since we're already quitting.
pub fn save_playback_state(player: &dyn Player, queue: &PlayQueue) {
    // Launching to the title screen must not erase the previous session
    // when the user quits without starting playback. Keep the saved state
    // available for an explicit `wim --resume`.
    if queue.current().is_none() && queue.upcoming().is_empty() {
        return;
    }
    let state = persistence::PlaybackState {
        // Online Watch URLs may be signed credentials; never copy them to
        // the plaintext resume state. Stable media progress is tracked
        // separately from this legacy path-based resume file.
        now_playing_path: queue.current().and_then(persistent_playable_path),
        queue_paths: queue
            .upcoming()
            .iter()
            .filter_map(persistent_playable_path)
            .collect(),
        position_secs: player.time_pos(),
        volume: player.volume(),
    };
    let _ = persistence::save(&state);
}

fn persistent_playable_path(item: &SearchItem) -> Option<String> {
    if matches!(item, SearchItem::WatchSource { .. }) {
        None
    } else {
        playable_path(item)
    }
}

/// Bundles everything the auto/manual download paths need to touch:
/// the shared cache index, the channel to report progress back on,
/// and the set of track ids currently mid-transfer. One struct instead
/// of four separate parameters; see `note_playback_started`/
/// `trigger_downloads`, which take the same bundle. `TrackChangeCtx`
/// used to wrap this for `go_to_previous`, which takes a `CoreCtx`
/// now and builds the bundle in `track_started` like every other
/// track-start path.
pub struct DownloadCtx<'a> {
    pub cache: &'a Arc<Mutex<CacheIndex>>,
    pub download_tx: &'a mpsc::Sender<DownloadEvent>,
    pub downloading: &'a mut HashSet<String>,
    /// Distinct play days a track needs before it auto-downloads; see
    /// `config::Config::cache_days_threshold`.
    pub day_threshold: u32,
    /// Whether the day-threshold heuristic may fire at all; see
    /// `config::Config::habit_auto_download`. Off, plays are still
    /// counted but never download on their own.
    pub habit_auto_download: bool,
    pub offline_download_bitrate_kbps: u32,
    pub offline_download_format: &'a str,
    pub offline_cache_max_bytes: u64,
    /// How the play index reaches disk, **injected rather than reached
    /// for**.
    ///
    /// `note_playback_started` used to call `CacheIndex::save`, which
    /// resolves `cache::cache_dir()` itself. So a test harness
    /// starting from `CacheIndex::default()` wrote the *user's real*
    /// index, and did: it was replaced with the fixture's single row,
    /// and the already-downloaded files under `tracks/` stopped being
    /// referenced. `cache_dir` refuses a non-temp path under
    /// `cfg(test)` now, but that is a tripwire; this removes the
    /// reach, so a caller cannot write anywhere it did not name.
    pub persist: fn(&CacheIndex) -> anyhow::Result<()>,
}
/// "Back" re-plays whatever was playing before the current track,
/// putting the interrupted track right behind it so playback picks up
/// where it would have anyway. Deliberately our own bookkeeping rather
/// than mpv's `playlist-prev`: the already-played prefix of mpv's
/// playlist is dropped by every `playlist-clear`, so prev isn't
/// reliably still there to step back onto. Rebuilding the playlist as
/// `[prev, interrupted, ...upcoming]` through `load_playlist` keeps
/// mpv and the index map written together, which inserting into a
/// separate queue copy (while mpv's own playlist got replaced out from
/// under it) did not. Only ever one step back, not a full history.
///
/// **It fired three of the five track-start hooks by hand**, which is
/// the exact parity bug `track_started` was written to close: no bound
/// eq/volume/speed, and with crossfade on the volume stayed wherever
/// the fade-out ramp last wrote it for the whole track. It takes a
/// `CoreCtx` and a `Surface` for that: the two hooks it was missing
/// are precisely the two that need somewhere to put ops, since
/// `identity_settings` mutates `Overridden` as it decides and hands
/// the changes back rather than applying them. Dropping them would be
/// worse than the gap (docs/undo.md), which is why this could not be
/// fixed without changing the signature.
pub fn go_to_previous(core: &mut CoreCtx, surf: &mut dyn Surface) -> String {
    let Some(prev) = core.previous_track.take() else {
        return "no previous track".to_string();
    };
    let mut items = vec![prev.clone()];
    items.extend(core.queue.current().cloned());
    items.extend(core.queue.upcoming().to_vec());
    let (status, played) = load_playlist(
        core.player,
        core.cache,
        core.queue,
        items,
        SessionStart::Keep,
    );
    if !played {
        *core.previous_track = Some(prev);
        return status;
    }
    let started = track_started(&prev, core);
    surf.queue_program(started.ops);
    if let Some(bound) = started.bound {
        core.notifications.push(Severity::Info, bound);
    }
    status
}
/// What the main loop should do once an action has been handled.
/// `Action::Quit` has to break that loop, which a called function
/// can't do for its caller, so it reports back instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    Continue,
    Quit,
}
/// The tracks enter on a browse row plays: the selected one through
/// the end of what the filter actually shows, not of the whole list (a
/// filtered artist page used to play the unfiltered tail). Shared by
/// the browse view's own enter and shellsong's `go()`, so the two
/// cannot pick different tracks.
///
/// Grayed-out rows (`BrowseView::unavailable`) never play: one under
/// the cursor is an empty session, and later ones are skipped.
pub fn browse_session(bv: &browse::BrowseView) -> Vec<SearchItem> {
    let visible = bv.visible_track_indices();
    let from = visible.iter().position(|&i| i == bv.selected).unwrap_or(0);
    if visible
        .get(from)
        .and_then(|&i| bv.tracks.get(i))
        .is_some_and(|t| bv.is_unavailable(t))
    {
        return Vec::new();
    }
    visible[from..]
        .iter()
        .filter_map(|&i| bv.tracks.get(i))
        .filter(|t| !bv.is_unavailable(t))
        .cloned()
        .collect()
}
/// `main::Focus` is the host's, `shellsong::Focus` the language's
/// mirror of it (kept separate so the language depends on nothing in
/// the ui). One to one.
pub fn shellsong_focus(focus: Focus) -> shellsong::Focus {
    match focus {
        Focus::Sidebar => shellsong::Focus::Sidebar,
        Focus::Workspace => shellsong::Focus::Workspace,
        Focus::BottomBar => shellsong::Focus::BottomBar,
    }
}
/// mpv's current volume, which `volume(+10%)` nudges from and a fade
/// ramps away from. `None` only if the ipc read fails.
pub fn current_volume(player: &dyn Player) -> Option<f64> {
    player.volume()
}
/// Whether `item` is starred right now, so `star()`/`unstar()` can set
/// a state rather than flip one (`toggle_star` only flips).
pub fn is_starred(
    item: &SearchItem,
    favorites: &favorites::Favorites,
    remote_starred: &HashSet<String>,
) -> bool {
    match item {
        SearchItem::LocalMusic { path, .. } | SearchItem::LocalVideo { path, .. } => {
            favorites.is_starred(&path.to_string_lossy())
        }
        SearchItem::Song { id, .. } => remote_starred.contains(id),
        SearchItem::Silence { .. }
        | SearchItem::TorBoxFile { .. }
        | SearchItem::WatchSource { .. }
        | SearchItem::Artist { .. }
        | SearchItem::Album { .. }
        | SearchItem::Playlist { .. } => false,
    }
}
/// The album page a song belongs to. A `Song` carries its album's
/// *name*, not its id, so this can only find an album the corpus has
/// already indexed; `view(q, ...)` landing on the album itself is the
/// direct route.
pub fn album_page(
    corpus: &search::Corpus,
    album: &str,
    client: &Arc<subsonic::Client>,
) -> Option<SearchItem> {
    corpus
        .items()
        .find(|item| match item {
            SearchItem::Album {
                name, client: from, ..
            } => name == album && from.base_url() == client.base_url(),
            _ => false,
        })
        .cloned()
}
/// The page a song opens: its album by the server's id when a response
/// has said which album the song is on (exact, and works for an album
/// the corpus never indexed), else the indexed album of that name.
pub fn song_album_page(
    corpus: &search::Corpus,
    known_album_id: Option<String>,
    album: &str,
    artist: &str,
    client: &Arc<subsonic::Client>,
) -> Option<SearchItem> {
    match known_album_id.filter(|id| !id.trim().is_empty()) {
        Some(id) => Some(SearchItem::Album {
            id,
            name: album.to_string(),
            artist: artist.to_string(),
            client: client.clone(),
        }),
        None => album_page(corpus, album, client),
    }
}
/// The local songs the corpus holds for one album, in path order so a
/// track-numbered filename gives album order. Same album name by two
/// artists stay apart; two `None` artists match each other. Lists what
/// has been scanned so far.
pub fn local_album_tracks(
    corpus: &search::Corpus,
    artist: &Option<String>,
    album: &str,
) -> Vec<SearchItem> {
    let mut tracks: Vec<SearchItem> = corpus
        .items()
        .filter(|i| {
            matches!(i, SearchItem::LocalMusic { artist: a, album: Some(b), .. }
                if b == album && a == artist)
        })
        .cloned()
        .collect();
    tracks.sort_by(|a, b| match (a, b) {
        (SearchItem::LocalMusic { path: a, .. }, SearchItem::LocalMusic { path: b, .. }) => {
            a.cmp(b)
        }
        _ => std::cmp::Ordering::Equal,
    });
    tracks
}

/// Why `view()` finds no page for an item that has none.
pub fn no_page_reason(item: &SearchItem) -> String {
    let name = item.primary_name();
    match item {
        SearchItem::LocalMusic { album: None, .. } => {
            format!("no page for '{name}': it has no album tag")
        }
        SearchItem::LocalVideo { .. } | SearchItem::TorBoxFile { .. } => {
            format!("no page for '{name}': a video or file has no page")
        }
        SearchItem::WatchSource { .. } => {
            format!("no page for '{name}': a watch source has no page")
        }
        SearchItem::Silence { .. } => format!("no page for '{name}': a silence has no page"),
        _ => format!(
            "no page for '{name}': its album isn't indexed and the server hasn't said which album it is"
        ),
    }
}

/// What one op reported into the scrollback. `Described` takes
/// `Op::describe()`, which is usually the right line; the host
/// overrides with `Note` when it knows a better one (a track title, a
/// count) and with `Failed` when the op could not be applied. Every op
/// produces exactly one of these: nothing in shellsong is silent
/// (docs/shellsong.md R9).
pub enum Report {
    Described,
    Note(String),
    Failed(String),
}
pub fn op_done() -> (Dispatch, Report) {
    (Dispatch::Continue, Report::Described)
}
pub fn op_note(text: impl Into<String>) -> (Dispatch, Report) {
    (Dispatch::Continue, Report::Note(text.into()))
}
pub fn op_fail(text: impl Into<String>) -> (Dispatch, Report) {
    (Dispatch::Continue, Report::Failed(text.into()))
}
/// One ipc write, reported either way; mpv failing is the one thing
/// most of the transport ops can do wrong.
pub fn op_ipc(result: anyhow::Result<()>) -> (Dispatch, Report) {
    match result {
        Ok(()) => op_done(),
        Err(e) => op_fail(e.to_string()),
    }
}
/// Which way a selection op moves. `up()`/`down()` carry a delta,
/// `top()`/`bottom()` are ends.
pub enum SelectStep {
    By(i32),
    Top,
    Bottom,
}
/// Whether a play that just happened should kick off a background
/// download. Pure, and kept apart from the clock and the cache file so
/// the policy itself is testable: `days_played` is the number of
/// *distinct calendar days* the track has been played on, never the
/// raw play count, which is what made pressing enter twice in one
/// sitting download a track nobody asked to cache. `habit_enabled`
/// (`config::Config::habit_auto_download`) is the master switch: off,
/// no count of days ever downloads anything.
pub fn should_auto_download(
    habit_enabled: bool,
    days_played: u32,
    day_threshold: u32,
    already_cached: bool,
    in_flight: bool,
) -> bool {
    habit_enabled && days_played >= day_threshold.max(1) && !already_cached && !in_flight
}
/// Called every time a remote song actually starts playing (every
/// track-change call site threads this through): records the play
/// against today's date and, once the track has been played on
/// `dctx.day_threshold` distinct days, kicks off a background download
/// so it's cached for next time (see `cache.rs`/`download.rs`). A
/// no-op for local items (never cached at all) and for anything
/// already cached or already mid-download.
///
/// `today` is read off the clock here and nowhere deeper; everything
/// that actually decides anything takes the day as an argument.
///
/// This is also the one call site a future scrobble submission
/// (ListenBrainz, separate work happening elsewhere) would hook into:
/// by the time this runs, the track has definitely started playing.
pub fn note_playback_started(
    item: &SearchItem,
    dctx: &mut DownloadCtx,
    notifications: &mut Notifications,
) {
    let SearchItem::Song {
        id,
        title,
        artist,
        album,
        client,
        ..
    } = item
    else {
        return;
    };
    let today = cache::today();
    let (days, already_cached, saved) = match dctx.cache.lock() {
        Ok(mut idx) => {
            let days = idx.record_play(id, &today);
            let saved = (dctx.persist)(&idx);
            (days, idx.cached_path(id).is_some(), saved)
        }
        Err(_) => return,
    };
    // said rather than discarded: this is the count the auto-download
    // threshold reads, so losing the write silently means the feature
    // quietly stops working. `Notifications::push` coalesces repeats,
    // so a read-only cache dir is one counted box and not one per
    // track.
    if let Err(why) = saved {
        notifications.push(
            Severity::Error,
            format!("couldn't save the play index: {why}"),
        );
    }
    if !should_auto_download(
        dctx.habit_auto_download,
        days,
        dctx.day_threshold,
        already_cached,
        dctx.downloading.contains(id),
    ) {
        return;
    }
    if dctx.offline_download_format != "flac" && dctx.offline_download_bitrate_kbps <= 96 {
        notifications.push(
            Severity::Alert,
            format!(
                "low offline audio quality: downloads will use {} kbps",
                dctx.offline_download_bitrate_kbps
            ),
        );
    }
    dctx.downloading.insert(id.clone());
    let source = cache::DownloadSource {
        server_url: crate::subsonic::safe_server_identity(client.base_url()),
        username: client.username().to_string(),
        title: title.clone(),
        artist: artist.clone(),
        album: album.clone(),
    };
    if let Ok(mut index) = dctx.cache.lock() {
        index.remember_download(id, source);
        if let Err(error) = (dctx.persist)(&index) {
            notifications.push(
                Severity::Error,
                format!("couldn't save the download manifest: {error}"),
            );
        }
    }
    let track_label = format!("{title} · {artist}");
    notifications.push_progress(id.clone(), track_label.clone());
    download::spawn_tracks(
        vec![(
            id.clone(),
            track_label,
            client.stream_url_with_quality(
                id,
                (dctx.offline_download_format != "flac")
                    .then_some(dctx.offline_download_bitrate_kbps),
                Some(dctx.offline_download_format),
            ),
        )],
        dctx.cache.clone(),
        dctx.download_tx.clone(),
        dctx.offline_cache_max_bytes,
    );
}
/// Whether a download batch pins its tracks against cache eviction.
///
/// A followed artist's discography is only worth having whole, so its
/// batches pin (`CacheEntry::pinned`, which both eviction paths obey);
/// manual and listening-habit downloads stay unpinned and are recycled
/// like every other cache entry. Passed as an argument rather than kept
/// on `DownloadCtx` so one bundle serves both policies and a call site
/// cannot inherit the wrong one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    Evictable,
    Pinned,
}

/// Backs the manual download keybind (`KeyAction::DownloadSelected`)
/// once its tracks are in hand: downloads every remote song in
/// `tracks` concurrently (one thread each, see
/// `download::spawn_tracks`), skipping anything already cached,
/// already downloading, or not actually a remote track (local files
/// are already local, nothing to cache). Deliberately ignores
/// `day_threshold`: asking for a download outright is explicit, and
/// has no business waiting on a listening-habit heuristic.
///
/// Expanding an album or artist into those tracks is `resolve_tracks`,
/// which is a network fan-out and so happens in `TrackResolver` rather
/// than here; this used to begin with that call and was the last
/// blocking request left on the input path.
///
/// `pin` decides cache eviction policy (see `Pin`); pinning happens
/// here, before the transfers, so a budget eviction running against
/// the shared index mid-batch cannot sweep away a track this batch is
/// about to place (and a not-yet-downloaded id is a perfectly pinnable
/// entry).
pub fn download_tracks(
    tracks: &[SearchItem],
    dctx: &mut DownloadCtx,
    notifications: &mut Notifications,
    pin: Pin,
) -> Downloaded {
    let mut batch = Vec::new();
    let mut already_cached = 0;
    let mut in_flight = 0;
    let mut manifest_changed = false;
    for t in tracks {
        let SearchItem::Song {
            id,
            title,
            artist,
            album,
            client,
            ..
        } = t
        else {
            continue;
        };
        if let Ok(mut index) = dctx.cache.lock() {
            index.remember_download(
                id,
                cache::DownloadSource {
                    server_url: crate::subsonic::safe_server_identity(client.base_url()),
                    username: client.username().to_string(),
                    title: title.clone(),
                    artist: artist.clone(),
                    album: album.clone(),
                },
            );
            if pin == Pin::Pinned {
                index.set_pinned(id, true);
            }
            manifest_changed = true;
        }
        let cached = dctx
            .cache
            .lock()
            .ok()
            .is_some_and(|idx| idx.cached_path(id).is_some());
        if cached {
            already_cached += 1;
            continue;
        }
        if dctx.downloading.contains(id) {
            in_flight += 1;
            continue;
        }
        dctx.downloading.insert(id.clone());
        let track_label = format!("{title} · {artist}");
        notifications.push_progress(id.clone(), track_label.clone());
        batch.push((
            id.clone(),
            track_label,
            client.stream_url_with_quality(
                id,
                (dctx.offline_download_format != "flac")
                    .then_some(dctx.offline_download_bitrate_kbps),
                Some(dctx.offline_download_format),
            ),
        ));
    }
    if manifest_changed {
        if let Ok(index) = dctx.cache.lock() {
            if let Err(error) = (dctx.persist)(&index) {
                notifications.push(
                    Severity::Error,
                    format!("couldn't save the download manifest: {error}"),
                );
            }
        }
    }
    let started = batch.len();
    if started > 0 {
        download::spawn_tracks(
            batch,
            dctx.cache.clone(),
            dctx.download_tx.clone(),
            dctx.offline_cache_max_bytes,
        );
    }
    let status = if started > 0 {
        format!("downloading {started} track(s)")
    } else if already_cached > 0 {
        "already cached".to_string()
    } else if in_flight > 0 {
        "already downloading".to_string()
    } else {
        "nothing to download (local files are already local)".to_string()
    };
    Downloaded { started, status }
}

/// What a resolved download batch did.
///
/// The count is separate from the message because the two keypress
/// paths want different things from it: every started track already
/// pushes its own progress toast, so repeating "downloading 3
/// track(s)" over the top of three progress bars is noise, while
/// "already cached" has nothing else to show it and used to be
/// dropped on the floor (both key sites did `let _ =`, so asking to
/// download something already on disk looked like the key did
/// nothing). `Op::Download` reports the message either way, since a
/// console line is the whole answer there.
pub struct Downloaded {
    pub started: usize,
    pub status: String,
}

/// `download_tracks` with the bundle built from `core`, so the three
/// call sites that have a `CoreCtx` do not each write the same
/// `DownloadCtx` literal.
pub fn download_resolved(tracks: &[SearchItem], core: &mut CoreCtx) -> Downloaded {
    let mut dctx = DownloadCtx {
        cache: core.cache,
        download_tx: core.download_tx,
        downloading: core.downloading,
        day_threshold: core.cfg.cache_days_threshold,
        habit_auto_download: core.cfg.habit_auto_download,
        offline_download_bitrate_kbps: core.cfg.effective_offline_download_bitrate_kbps(),
        offline_download_format: &core.cfg.offline_download_format,
        offline_cache_max_bytes: core.cfg.offline_cache_max_bytes,
        persist: CacheIndex::save,
    };
    download_tracks(tracks, &mut dctx, core.notifications, Pin::Evictable)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheRebuild {
    pub started: usize,
    pub unavailable_servers: usize,
    pub already_running: usize,
}

/// Re-fetch every manifest entry through the server's *current* configured
/// transcode profile. The low-level downloader keeps the old verified file in
/// place until its replacement has fully arrived and passed validation.
pub fn rebuild_cached_downloads(
    cache: &Arc<Mutex<CacheIndex>>,
    cfg: &config::Config,
    downloading: &mut HashSet<String>,
    download_tx: &mpsc::Sender<DownloadEvent>,
    notifications: &mut Notifications,
) -> Result<CacheRebuild, String> {
    let manifest = cache
        .lock()
        .map_err(|_| "download manifest is unavailable".to_string())?
        .download_manifest()
        .map(|(id, source)| (id.to_string(), source.clone()))
        .collect::<Vec<_>>();
    if manifest.is_empty() {
        return Ok(CacheRebuild {
            started: 0,
            unavailable_servers: 0,
            already_running: 0,
        });
    }
    let clients = cfg
        .navidrome_servers
        .iter()
        .filter_map(|server| crate::subsonic::Client::new(server).ok())
        .collect::<Vec<_>>();
    let mut batch = Vec::new();
    let mut unavailable_servers = 0;
    let mut already_running = 0;
    for (id, source) in manifest {
        if downloading.contains(&id) {
            already_running += 1;
            continue;
        }
        let Some(client) = clients.iter().find(|client| {
            crate::subsonic::safe_server_identity(client.base_url()) == source.server_url
                && client.username() == source.username
        }) else {
            unavailable_servers += 1;
            continue;
        };
        let label = format!("{} · {}", source.title, source.artist);
        downloading.insert(id.clone());
        notifications.push_progress(id.clone(), label.clone());
        batch.push((
            id.clone(),
            label,
            client.stream_url_with_quality(
                &id,
                (cfg.offline_download_format != "flac")
                    .then_some(cfg.effective_offline_download_bitrate_kbps()),
                Some(&cfg.offline_download_format),
            ),
        ));
    }
    let started = batch.len();
    if started > 0 {
        crate::download::spawn_tracks(
            batch,
            cache.clone(),
            download_tx.clone(),
            cfg.offline_cache_max_bytes,
        );
    }
    Ok(CacheRebuild {
        started,
        unavailable_servers,
        already_running,
    })
}

/// Deletes every cached file past `cfg.cache_eviction_days` unplayed;
/// best-effort, same as every other cache operation (a failed save
/// just means the eviction is re-attempted next sweep).
pub fn sweep_cache(cache: &Arc<Mutex<CacheIndex>>, eviction_days: u64) {
    if let Ok(mut idx) = cache.lock() {
        if idx.sweep_stale(eviction_days.saturating_mul(24 * 3600)) > 0 {
            let _ = idx.save();
        }
    }
}
/// The one starred set `suggest::Request` wants: remote song ids and
/// local favorite paths together, matching `suggest::Track::key`.
pub fn suggestion_starred_keys(
    remote_starred: &HashSet<String>,
    favorites: &favorites::Favorites,
) -> HashSet<String> {
    remote_starred
        .iter()
        .cloned()
        .chain(favorites.paths().cloned())
        .collect()
}
/// Enter on a preset row of the eq menu applies it, built-in or
/// saved; a no-op when `row` is a band row instead, since adjusting
/// those is `adjust_eq_band`'s job. Deliberately not wired to j/k:
/// this overwrites all ten gains, which is not something plain
/// navigation should ever do.
/// Saved eq curve names, for shellsong's `eq()` completion. Built
/// fresh per keystroke like the corpus candidates are; the list is a
/// handful of short strings, so cloning beats threading a borrow
/// through `CorpusCandidates`'s lifetime.
pub fn eq_preset_names(saved: &eq::CustomPresets) -> Vec<String> {
    saved.iter().map(|p| p.name.clone()).collect()
}
pub fn apply_eq_row(
    app: &mut app::App,
    player: &dyn Player,
    notifications: &mut Notifications,
    saved: &eq::CustomPresets,
    row: usize,
    enabled: bool,
    bands: usize,
) {
    let (source, gains) = match ui::eq_menu::cursor(row, saved.len()) {
        ui::eq_menu::Cursor::Builtin(i) => {
            // keep the `CycleEq` key's cycle where the menu left it,
            // so 'e' carries on from the preset you just picked.
            app.eq_preset = i;
            (eq::Source::Builtin(i), eq::PRESETS[i].gains)
        }
        ui::eq_menu::Cursor::Saved(i) => match saved.get(i) {
            Some(preset) => (eq::Source::Saved(i), eq::clamp_gains(preset.gains)),
            None => return,
        },
        ui::eq_menu::Cursor::Band(_) => return,
    };
    app.eq_source = Some(source);
    app.eq_custom = false;
    app.eq_gains = gains;
    apply_eq_gains(app, player, notifications, enabled, bands);
}
/// Pushes `app.eq_gains` to mpv, reporting a failure: the menu paths
/// used to discard the error while the global cycle-eq key reported
/// it, so the same failure was visible from one route and silent from
/// the other.
pub fn apply_eq_gains(
    app: &app::App,
    player: &dyn Player,
    notifications: &mut Notifications,
    enabled: bool,
    bands: usize,
) {
    if let Err(e) = player.set_af(&eq::build_player_af_filter(&app.eq_gains, enabled, bands)) {
        notifications.push(Severity::Error, format!("error setting eq: {e}"));
    }
}
/// How long to let rapid keystrokes settle before actually firing a
/// `search3` request, so a burst of typing costs one network round-
/// trip instead of one per character; see `spawn_background_search`.
pub const REMOTE_SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// One query-changed event, carrying the servers to search against at
/// the time it was sent; `Corpus::remote_clients` (already-indexed
/// servers only) is cheap to call per-keystroke on the main thread, so
/// the snapshot travels with the query rather than the background
/// thread needing its own separate copy of the server list to keep in
/// sync.
pub struct RemoteSearchQuery {
    pub query: String,
    pub clients: Vec<Arc<subsonic::Client>>,
}
/// One server's `search3` result for whatever query it was fired for;
/// not tagged with the query itself; see `spawn_background_search`'s
/// doc for why that's fine.
pub struct RemoteSearchOutcome {
    pub client: Arc<subsonic::Client>,
    pub result: subsonic::SearchResult,
    /// Which query this answers.
    ///
    /// `SearchSettle` needs it: without it, an answer for `cre` could
    /// clear the window opened for `crest`, so a shellsong program
    /// gated on `search_settled` ran against the wrong result set.
    pub query: String,
}
/// Runs forever on its own thread, debouncing query-changed events
/// from the main thread and firing Subsonic's `search3` against every
/// already-indexed navidrome server once typing settles. This is the
/// live counterpart to `fetch_navidrome_catalog`'s eager indexing:
/// song titles are deliberately never indexed up front (a library's
/// songs could be enormous; see that function's own comment), so
/// without this, searching a song by title only ever worked by
/// coincidence. Same shape as `spawn_background_sync`: pure network
/// I/O on its own thread, result handed back over a channel, main
/// thread owns all the `!Send` state; just triggered by query changes
/// instead of a fixed timer.
///
/// Results aren't tagged with the query they answer and are merged
/// into the corpus unconditionally rather than discarded if the query
/// has since changed: `Corpus::add_subsonic_search_result` already
/// dedups against what's indexed, so a stale answer is harmless to
/// merge in (it simply enriches the corpus for whatever's searched
/// next) and the subsequent `resync_results()` re-filters against
/// whatever the *current* query actually is, so a stale result can
/// never flash on screen for the wrong query.
pub fn spawn_background_search(
    query_rx: mpsc::Receiver<RemoteSearchQuery>,
    result_tx: mpsc::Sender<RemoteSearchOutcome>,
) {
    thread::spawn(move || loop {
        let mut pending = match query_rx.recv() {
            Ok(q) => q,
            Err(_) => return, // main thread gone (shutting down)
        };
        // debounce: keep absorbing newer queries until typing settles
        // for a full window, so a burst of keystrokes fires exactly
        // one request rather than one per character.
        loop {
            match query_rx.recv_timeout(REMOTE_SEARCH_DEBOUNCE) {
                Ok(newer) => pending = newer,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if pending.query.trim().is_empty() || pending.clients.is_empty() {
            continue;
        }
        // independent per-server requests, same reasoning as every
        // other multi-server fetch in this file: run them
        // concurrently rather than making every server wait its turn.
        let outcomes: Vec<RemoteSearchOutcome> = thread::scope(|scope| {
            pending
                .clients
                .iter()
                .map(|client| {
                    let query = pending.query.clone();
                    let client = client.clone();
                    scope.spawn(move || (client.clone(), client.search3(&query)))
                })
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|handle| {
                    let (client, result) = handle.join().ok()?;
                    Some(RemoteSearchOutcome {
                        client,
                        result: result.ok()?,
                        query: pending.query.clone(),
                    })
                })
                .collect()
        });
        for outcome in outcomes {
            if result_tx.send(outcome).is_err() {
                return; // main thread is gone (shutting down)
            }
        }
    });
}
/// Everything an op can touch that is not a pane: no `Focus`, no
/// browse view, no menu flags, no selection cursors. Both front-ends
/// build one of these per use, the way `DownloadCtx` already is; what
/// wim has beyond it stays on wim's side of `Surface`.
///
/// This field list is the contract, not `app::App`'s; see
/// docs/library-seam.md for what is still joined inside `App` and why
/// that was left alone.
pub struct CoreCtx<'a> {
    pub cfg: &'a config::Config,
    pub player: &'a dyn Player,
    /// The session: corpus, query and result list, plus the playback
    /// modes. The interpreter resolves names against the results in
    /// both binaries, so they are core; `selected` and the key
    /// handling on the same struct belong to wim and are never read
    /// here.
    pub app: &'a mut app::App,
    pub notifications: &'a mut Notifications,
    /// mpv's playlist as an index -> item map; the only queue there
    /// is, and the only thing "what's playing" is read out of.
    pub queue: &'a mut PlayQueue,
    pub previous_track: &'a mut Option<SearchItem>,
    pub cache: &'a Arc<Mutex<CacheIndex>>,
    pub download_tx: &'a mpsc::Sender<DownloadEvent>,
    pub downloading: &'a mut HashSet<String>,
    pub scrobble: &'a mut ScrobbleState,
    pub subtitle_tx: &'a mpsc::Sender<SubtitleOutcome>,
    /// Where every op's one line lands (docs/shellsong.md R9).
    pub console: &'a mut Console,
    /// The same monotonic reading `Env::now` carries this frame, so a
    /// ramp started by an op and ticked next frame share one clock.
    pub now: Duration,
    pub now_playing: &'a Option<SearchItem>,
    pub favorites: &'a mut favorites::Favorites,
    pub remote_starred: &'a mut HashSet<String>,
    pub lyrics_client: &'a lyrics::Client,
    /// Fetches off-thread. `lookup` is a round trip to lrclib, and
    /// calling it from a key handler froze the whole ui until lrclib
    /// answered; "nothing blocks" is the rule in both binaries.
    pub lyrics_loader: &'a mut lyrics::Loader,
    /// Where a refused star reports back, so the optimistic flip can
    /// be undone; drained by each binary's own per-frame drain.
    pub star_tx: &'a mpsc::Sender<StarFailed>,
    /// Resolves an album or artist into tracks off the input path; see
    /// `TrackResolver`.
    pub track_resolver: &'a mut TrackResolver,
    // volume, and everything that ramps it.
    pub base_volume: &'a mut f64,
    /// mpv's mute, from the observed `Playback` rather than asked for.
    ///
    /// `undo::Snapshot::capture` used to make one blocking
    /// `get_property("mute")` per *recorded op*, on the input path,
    /// because mute had no host-side mirror. `PROP_MUTE` is observed
    /// now, so it has one, and `capture` is pure again.
    pub muted: bool,
    pub crossfade_enabled: &'a mut bool,
    /// Which per-identity settings the user has since overridden by
    /// hand, so a binding does not fight them; see
    /// `identity_settings`. Here rather than a host local because
    /// `track_started` is shared.
    pub overridden: &'a mut shellsong_host::Overridden,
    /// The undo tree. Written in `apply_op` and read by `Op::Undo`;
    /// see `src/undo.rs`.
    pub undo: &'a mut undo::Recorder,
    /// The gap currently being waited out, so `gap(off)` can drop a
    /// hold instead of leaving it to expire, and play/pause can skip
    /// one.
    pub between_tracks: &'a mut BetweenTracks,
    pub fade_in_started_at: &'a mut Option<Instant>,
    /// `fade(in|out)`'s ramp; `sleep_due` is its deadline-driven
    /// cousin. Both reuse the crossfade ramp's shape rather than
    /// cutting the audio dead.
    pub fade: &'a mut Option<Ramp>,
    pub sleep_due: &'a mut Option<Duration>,
    /// When a `pause(30s)` should let go again. The mirror of
    /// `sleep_due`: that one stops playback at a time, this one starts
    /// it.
    pub resume_due: &'a mut Option<Duration>,
    /// Replaced wholesale by `rescan()`, which needs a fresh channel:
    /// the scan thread signs off by dropping its sender.
    pub scan_rx: &'a mut mpsc::Receiver<library::ScanBatch>,
    pub remote_search_tx: &'a mpsc::Sender<RemoteSearchQuery>,
    pub settle: &'a mut SearchSettle,
    /// Snapshot behind `load_queue`'s completion; refreshed on open
    /// and after a save rather than read off disk per keystroke.
    pub saved_queues: &'a mut Vec<String>,
    /// The live `let` bindings. Held here rather than re-read per
    /// keystroke, and written back to disk by `define`/`unset`.
    pub vars: &'a mut shellsong::Scope,
    /// The per-identity settings, written back by `remember`/`forget`.
    pub bindings: &'a mut shellsong_host::Bindings,
}

/// The one place an `Action` from `app.handle_key` is acted on. Both
/// key paths route through here (ordinary keys, and a query being
/// typed); the typing path used to discard its action, which is why
/// the first enter after a search only closed the text box.
pub fn dispatch_action(action: Action, core: &mut CoreCtx, surf: &mut dyn Surface) -> Dispatch {
    // the keyboard's half of the undo tree. computed before the match,
    // which moves the action.
    let how = undo::classify_action(&action);
    let kind = undo::coalesce_action(&action);
    let label = action.describe();
    let record = how != undo::Reversibility::Ignored && !core.undo.is_suspended();
    // **no root is planted here, deliberately**, unlike `apply_op`.
    // several actions do not carry their own mutation: `app.handle_key`
    // has already flipped `loop_mode`/`shuffle`/`speed` by the time one
    // arrives, so a "before" captured here is really an "after" and
    // undoing the very first keypress of a session would restore the
    // state it had just left. the host plants the root once, up front,
    // before any key is read; see main.rs.
    let record = record && !core.undo.is_unrooted();
    let dispatch = dispatch_action_inner(action, core, surf);
    if record {
        let after = undo::Snapshot::capture(core);
        core.undo.record(after, label, kind, None, core.now);
    }
    dispatch
}

/// The actions themselves, split out so `dispatch_action` can record
/// around them without threading the hook through every `return` in
/// here.
fn dispatch_action_inner(action: Action, core: &mut CoreCtx, surf: &mut dyn Surface) -> Dispatch {
    match action {
        Action::Quit => {
            save_playback_state(core.player, core.queue);
            return Dispatch::Quit;
        }
        // albums/playlists/artists open a track-listing view instead
        // of playing immediately ("let me scroll through the songs"
        // first); songs/local files still play straight away.
        Action::Play(item @ SearchItem::Album { .. })
        | Action::Play(item @ SearchItem::Playlist { .. })
        | Action::Play(item @ SearchItem::Artist { .. }) => {
            // the view itself (title, and "loading..." until the
            // tracks land) is the confirmation; no status line echo.
            // nothing here waits on the network: the loader answers at
            // once and fills the view in from `Loader::poll`.
            // declined rather than opened by a front-end with no
            // pane to open it in; the report is dropped here because
            // this is the keypress path. `Op::Play` routes a page
            // through `Surface::open_browse` itself so the shell can
            // say why it will not.
            surf.open_browse(&item, core);
        }
        // a song or a local file, always: the arm above takes every
        // page, so nothing here needs resolving and no request is
        // made. this used to call `resolve_tracks` for a track list it
        // already had, which read like a network call on the keypress
        // and was recorded in ROADMAP as one.
        //
        // `minimize: false` because a standalone play (not from an
        // open album or playlist) takes over the full player.
        Action::Play(item @ SearchItem::TorBoxFile { .. }) => {
            core.track_resolver.invalidate();
            match core.track_resolver.request(&item, Intent::Play) {
                Resolution::Ready(items) => {
                    if let Err(why) = start_session(items, false, core, surf) {
                        core.notifications.push(Severity::Error, why);
                    }
                }
                Resolution::Fetching(label) => core
                    .notifications
                    .push(Severity::Info, format!("resolving {label} from TorBox...")),
            }
        }
        Action::Play(item) => {
            if let Err(why) = start_session(vec![item], false, core, surf) {
                core.notifications.push(Severity::Error, why);
            }
        }
        Action::Queued(item) => {
            // queueing has no on-screen consequence of its own (the
            // queue count on the bottom bar moves, but that's easy to
            // miss), so this is one of the few things worth an actual
            // toast.
            // an album is one round trip and an artist is a fan-out
            // over its albums, so this no longer happens on the input
            // path; a single song still queues instantly, since it
            // needs no request at all.
            match core.track_resolver.request(&item, Intent::Back) {
                Resolution::Ready(tracks) => append_resolved(&tracks, core),
                Resolution::Fetching(label) => core
                    .notifications
                    .push(Severity::Info, format!("queueing {label}...")),
            }
        }
        Action::ShuffleToggled(on) => {
            // turning it off leaves the order alone (nothing to put
            // back); turning it on reshuffles what's still upcoming so
            // it takes effect now, not only on later additions.
            if on {
                let shuffled = core.queue.shuffled_upcoming();
                let msg = resync_upcoming(core.player, core.cache, core.queue, shuffled);
                if msg.starts_with("error") {
                    core.notifications.push(Severity::Error, msg);
                    return Dispatch::Continue;
                }
            }
            surf.flash(Field::Shuffle);
        }
        Action::SetLoop(mode) => {
            // "loop all" isn't an mpv concept; it's tracked ourselves
            // (see `PlayQueue::session`) and acted on once mpv's
            // playlist drains, not here. mpv only ever needs to know
            // about single-file loop.
            let mpv_loop = if mode == LoopMode::One { "inf" } else { "no" };
            match core.player.set_loop_file(mpv_loop) {
                Ok(()) => surf.flash(Field::Loop),
                Err(e) => core
                    .notifications
                    .push(Severity::Error, format!("error setting loop: {e}")),
            }
        }
        Action::SetSpeed(speed) => match core.player.set_speed(speed) {
            Ok(()) => surf.flash(Field::Speed),
            Err(e) => core
                .notifications
                .push(Severity::Error, format!("error setting speed: {e}")),
        },
        Action::SetEq(_name, gains) => {
            let filter = eq::build_player_af_filter(
                &gains,
                core.cfg.eq_enabled,
                core.cfg.visualizer_bands as usize,
            );
            match core.player.set_af(&filter) {
                Ok(()) => surf.flash(Field::Eq),
                Err(e) => core
                    .notifications
                    .push(Severity::Error, format!("error setting eq: {e}")),
            }
        }
        Action::None => {}
    }
    Dispatch::Continue
}
/// Everything a running program knows about the world, rebuilt from
/// live state before every `step`. `queue_len` counts the whole
/// playlist, played prefix included, because that is what the queue
/// view numbers and therefore what `goto(n)`/`remove(n)` mean.
/// Takes its pieces rather than a whole `CoreCtx` for one reason: a
/// `CoreCtx` holds a live mpv handle, and the env has nothing to do
/// with mpv. One builder either way, so the two front-ends cannot
/// disagree about what a program can see.
pub fn shellsong_env(
    app: &app::App,
    queue: &PlayQueue,
    surf: &dyn Surface,
    settled: bool,
    now: Duration,
) -> shellsong::Env {
    shellsong::Env {
        now,
        query: app.query.clone(),
        results: app.results().iter().map(shellsong::Kind::of).collect(),
        search_settled: settled,
        queue_len: queue.entries().len(),
        browsing: surf.browsing(),
        focus: surf.focus(),
    }
}
/// What a term-taking op acts on. `Index` is a row of the results
/// list; `Selection` is whatever is highlighted, resolved exactly the
/// way the keyboard's star/download keys resolve it (a focused browse
/// view owns the highlight, otherwise the sidebar does).
fn shellsong_item(target: Target, core: &CoreCtx, surf: &dyn Surface) -> Option<SearchItem> {
    match target {
        Target::Index(i) => core.app.result(i).cloned(),
        Target::Selection => surf.selection(core),
    }
}
/// Applies one op and reports exactly one line into the scrollback.
/// The report is `Op::describe()` unless the host knew something
/// better; `Op::closes_console` is consulted here, in one place,
/// rather than by each view-opener remembering to.
/// Everything `apply_op`'s undo hook decides *before* it touches mpv.
///
/// Split out because the hook's only coverage was six `#[ignore]`d
/// tests needing a live mpv, so a default `cargo test` verified none
/// of it: not whether an op is recordable, not the coalesce kind, not
/// the barrier reason, not the rule that a failed op records nothing.
/// Reading `apply_op` the seam looked covered; in a normal run it was
/// not. None of those four decisions needs a player, so they live
/// here and are tested outright.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoHook {
    /// False for an op the tree ignores outright, which also means no
    /// root gets planted for it.
    pub recordable: bool,
    /// What this op coalesces with, so a burst is one row.
    pub kind: Option<&'static str>,
    /// Why it cannot be undone, when it cannot.
    pub barrier: Option<&'static str>,
}

impl UndoHook {
    pub fn of(op: &Op) -> UndoHook {
        let how = undo::classify(op);
        UndoHook {
            recordable: how != undo::Reversibility::Ignored,
            kind: undo::coalesce_kind(op),
            barrier: match how {
                undo::Reversibility::Barrier(why) => Some(why),
                _ => None,
            },
        }
    }

    /// Whether the op actually gets a row, given how it went.
    ///
    /// A failed op changed nothing, so recording it would put a row in
    /// the tree that undoes to the state it is already in.
    pub fn records(&self, report: &Report) -> bool {
        self.recordable && !matches!(report, Report::Failed(_))
    }
}

pub fn apply_op(op: Op, core: &mut CoreCtx, surf: &mut dyn Surface) -> Dispatch {
    let described = op.describe();
    let closes = op.closes_console();
    // the undo tree's one hook. `apply_op` is the only public way in;
    // `run_op` recurses into itself three times (a bar field, a
    // browse-row `go`, a settings call) and never back through here,
    // so one record per intent needs no re-entrance guard.
    let hook = UndoHook::of(&op);
    if hook.recordable && core.undo.is_unrooted() {
        let before = undo::Snapshot::capture(core);
        core.undo.plant(before, core.now);
    }
    // twelve of `run_op`'s arms call `dispatch_action`, which records
    // on its own for a keypress; suspended here so a delegated op is
    // one row rather than two.
    let was = core.undo.suspend(true);
    let (dispatch, report) = run_op(op, core, surf);
    core.undo.suspend(was);
    if hook.records(&report) {
        let after = undo::Snapshot::capture(core);
        core.undo
            .record(after, described.clone(), hook.kind, hook.barrier, core.now);
    }
    // only on success: closing the console to make room for a screen
    // that then failed to open would take the error message with it.
    if closes && !matches!(report, Report::Failed(_)) {
        surf.close_console();
    }
    match report {
        Report::Described => core.console.note(described),
        Report::Note(text) => core.console.note(text),
        Report::Failed(text) => core.console.fail(text),
    }
    dispatch
}
/// The op a bottom-bar control presses, or `None` for the scrubber and
/// crossfade popover, which are handled by the front-end.
///
/// **One table, two callers**, which is the whole point: `Op::Go(
/// BottomBarField)` reads it for enter-on-the-bar, and main.rs's
/// `activate_transport` reads it for a keypress or a mouse click.
/// This arm's comment already claimed to reuse the commands "rather
/// than keeping a second copy of the bar's own match" -- and
/// `activate_transport` *was* that second copy, reimplementing six of
/// these against mpv directly, with its shuffle arm's own comment
/// admitting it duplicated the `s` key. Routing both through here also
/// means every bar control lands in the undo tree, since `apply_op`
/// is where recording happens.
pub fn op_for_field(field: Field) -> Option<Op> {
    Some(match field {
        Field::Previous => Op::SkipBack,
        Field::Pause => Op::TogglePause,
        Field::Next => Op::SkipNext(1),
        Field::Loop => Op::CycleLoop,
        Field::Shuffle => Op::ToggleShuffle,
        Field::Speed => Op::SpeedUp,
        Field::Eq => Op::View(ViewTarget::Eq),
        Field::Crossfade | Field::Progress => return None,
    })
}

/// The `Op` -> host table. Every arm goes through the call the matching
/// keypress already makes (`dispatch_action` wherever an `Action`
/// exists), so a shellsong command and a keybind can never diverge in
/// behaviour; see docs/shellsong.md.
fn run_op(op: Op, core: &mut CoreCtx, surf: &mut dyn Surface) -> (Dispatch, Report) {
    match op {
        Op::TogglePause => {
            if core.now_playing.is_none() {
                return op_fail("nothing is playing");
            }
            // skips the rest of a gap rather than unpausing into a
            // track that has already ended; see `core::toggle_pause`.
            op_ipc(toggle_pause(core.player, core.between_tracks))
        }
        Op::SkipNext(n) => {
            if core.now_playing.is_none() {
                return op_fail("nothing is playing");
            }
            // every guard lives in `skip_next`, shared with the
            // keybind, which used to have none of them.
            match skip_next(core.player, core.queue, n) {
                Skipped::All => op_done(),
                Skipped::Short { steps } => {
                    op_note(format!("skipped {steps}, which is all there was"))
                }
                Skipped::AtTheEnd => op_fail("nothing to skip to; this is the last track"),
                Skipped::Failed(why) => op_fail(why),
            }
        }
        Op::PauseFor(secs) => {
            if core.now_playing.is_none() {
                return op_fail("nothing is playing");
            }
            // one timer, reused: `sleep_due` already means "do
            // something to playback at this time", and the step loop
            // already polls it. this is the other direction, so it is
            // its own field rather than overloading that one.
            if let Err(e) = core.player.set_pause(true) {
                return op_fail(format!("error pausing: {e}"));
            }
            *core.resume_due = Some(core.now + Duration::from_secs_f64(secs.max(0.0)));
            op_done()
        }
        Op::SkipBack => {
            if core.previous_track.is_none() {
                return op_fail("no previous track");
            }
            op_note(go_to_previous(core, surf))
        }
        Op::SeekAbsolute(pos) => {
            // asked for directly rather than read from the observed
            // cache: this runs once per command, not per frame, and a
            // percent target must resolve against the duration as of
            // now rather than whatever the last pushed change said.
            let reported = core.player.duration();
            // through `playing_duration`, the same reading the
            // scrubber's target comes from: mpv reports ~1s for a
            // generated silence, so asking it directly put
            // `moveto(50%)` in a 15m gap at half a second and refused
            // `moveto(5m)` as past the end.
            let duration = playing_duration(core.now_playing.as_ref(), reported);
            match shellsong_host::seek_target(pos, duration) {
                Ok(secs) => match core.player.seek(secs, false) {
                    Ok(()) => op_note(format!("moved to {secs:.0}s")),
                    Err(e) => op_fail(e.to_string()),
                },
                Err(why) => op_fail(why),
            }
        }
        Op::SeekRelative(delta) => op_ipc(core.player.seek(delta, true)),
        Op::SetVolume(level) => {
            // the chosen level, not mpv's live reading: a relative
            // nudge means "10% louder than the volume i set", and in
            // the last seconds of a track with crossfade on the live
            // value is most of the way through a fade-out, so
            // `volume(+10%)` gave 10 instead of 90.
            let current = *core.base_volume;
            let target = shellsong_host::volume_target(level, current);
            match core.player.set_volume(target) {
                // the new level becomes the ceiling the crossfade and
                // fade ramps scale against, or the next fade-in would
                // snap the volume back to whatever it was at startup.
                Ok(()) => {
                    *core.base_volume = target;
                    op_note(format!("volume: {target:.0}%"))
                }
                Err(e) => op_fail(format!("error setting volume: {e}")),
            }
        }
        // mpv's own `mute`, not volume 0: it is reversible without
        // having to remember the level, and `volume(...)` stays the one
        // thing that moves the level.
        Op::Mute(on) => op_ipc(core.player.set_mute(on)),
        Op::CycleLoop => {
            let mode = core.app.cycle_loop();
            let dispatch = dispatch_action(Action::SetLoop(mode), core, surf);
            (dispatch, Report::Note(format!("loop: {}", mode.label())))
        }
        Op::SetLoop(mode) => {
            core.app.loop_mode = mode;
            let dispatch = dispatch_action(Action::SetLoop(mode), core, surf);
            (dispatch, Report::Described)
        }
        Op::ToggleShuffle => {
            let on = core.app.toggle_shuffle();
            let dispatch = dispatch_action(Action::ShuffleToggled(on), core, surf);
            (
                dispatch,
                Report::Note(format!("shuffle: {}", if on { "on" } else { "off" })),
            )
        }
        Op::SetShuffle(want) => {
            if core.app.shuffle == want {
                return op_note(format!(
                    "shuffle is already {}",
                    if want { "on" } else { "off" }
                ));
            }
            let on = core.app.toggle_shuffle();
            let dispatch = dispatch_action(Action::ShuffleToggled(on), core, surf);
            (dispatch, Report::Described)
        }
        Op::SetSpeed(speed) => {
            core.app.speed = speed;
            let dispatch = dispatch_action(Action::SetSpeed(speed), core, surf);
            (dispatch, Report::Described)
        }
        Op::SpeedUp | Op::SpeedDown => {
            let dir = if matches!(op, Op::SpeedUp) { 1.0 } else { -1.0 };
            let speed = core.app.bump_speed(dir);
            let dispatch = dispatch_action(Action::SetSpeed(speed), core, surf);
            (dispatch, Report::Note(format!("speed: {speed}x")))
        }
        Op::SetEqPreset(name) => {
            // resolved here rather than at lowering time, because the
            // saved curves only exist at runtime; `eq::resolve` reads
            // built-ins first, then the saved list, same precedence the
            // eq menu shows them in.
            let saved = &core.cfg.eq_custom_presets;
            let Some((source, _)) = eq::resolve(&name, saved) else {
                return op_fail(eq::resolve_failure(&name, saved));
            };
            // `apply_eq_row` speaks eq-menu rows, which is exactly
            // built-ins then saved; `eq_menu::cursor` is the inverse of
            // this and a test pins the two agreeing.
            let row = match source {
                eq::Source::Builtin(i) => i,
                eq::Source::Saved(i) => ui::eq_menu::PRESET_COUNT + i,
            };
            apply_eq_row(
                core.app,
                core.player,
                core.notifications,
                saved,
                row,
                core.cfg.eq_enabled,
                core.cfg.visualizer_bands as usize,
            );
            op_done()
        }
        Op::SetGap(secs) => {
            // only a dropped hold is unpaused: that pause is mpv's own
            // at a held end, and sending it for every `gap(off)`
            // resumed whatever the user had paused by hand.
            if core.between_tracks.set_gap(secs.unwrap_or(0.0)) {
                let _ = core.player.set_pause(false);
            }
            match secs {
                Some(s) if core.between_tracks.gap_secs() > 0.0 => {
                    op_note(format!("{s}s between tracks"))
                }
                _ => op_note("no gap between tracks".to_string()),
            }
        }
        Op::OpenVideoPlayer => {
            let is_video = core.now_playing.as_ref().is_some_and(|item| {
                matches!(
                    item,
                    SearchItem::LocalVideo { .. }
                        | SearchItem::TorBoxFile { video: true, .. }
                        | SearchItem::WatchSource { .. }
                )
            });
            if !is_video {
                op_fail("no video is currently playing".to_string())
            } else {
                match core.player.request_video_window() {
                    Ok(()) => op_note(
                        "mpv video window requested; use the window switcher if it is not raised"
                            .to_string(),
                    ),
                    Err(error) => op_fail(format!("could not open mpv window: {error}")),
                }
            }
        }
        Op::ToggleCrossfade => {
            *core.crossfade_enabled = !*core.crossfade_enabled;
            if !*core.crossfade_enabled {
                *core.fade_in_started_at = None;
                let _ = core.player.set_volume(*core.base_volume);
            }
            surf.flash(Field::Crossfade);
            op_note(format!(
                "crossfade: {}",
                if *core.crossfade_enabled { "on" } else { "off" }
            ))
        }
        Op::Search(query) => {
            core.app.set_query(&query);
            let fired = notify_query_changed(core.app, core.remote_search_tx);
            core.settle.notified(&core.app.query, fired, core.now);
            surf.show_results();
            op_note(format!(
                "search: {query} ({} results so far)",
                core.app.result_count()
            ))
        }
        Op::TorBoxSearch(query) => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => client,
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            match client.search_library(&query) {
                Ok(search) => {
                    if search.matches.is_empty() {
                        return op_note(if search.failed_services.is_empty() {
                            "TorBox library search found no matches".to_string()
                        } else {
                            "TorBox library search found no matches; some services could not be listed"
                                .to_string()
                        });
                    }
                    for item in search.matches.iter().take(20) {
                        core.console.note(format!(
                            "{} · {} · {} files",
                            item.name,
                            item.status,
                            item.files.len()
                        ));
                    }
                    op_note(format!("{} TorBox library results", search.matches.len()))
                }
                Err(_) => {
                    op_fail("TorBox library search failed; check token, network, and account")
                }
            }
        }
        Op::TorBoxStatus => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => client,
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            match client.account_items(crate::torbox::Service::Torrent, 0, 1) {
                Ok(_) => op_note("TorBox token file connected successfully".to_string()),
                Err(_) => op_fail(
                    "TorBox connection failed; check token file, network/VPN access, and account",
                ),
            }
        }
        Op::TorBoxList(service) => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => client,
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            match client.all_account_items(service) {
                Ok(items) => {
                    for item in &items {
                        core.console.note(format!(
                            "{} · {} · id={} · {} files",
                            item.name,
                            item.status,
                            item.id,
                            item.files.len()
                        ));
                        for file in item
                            .files
                            .iter()
                            .filter(|file| crate::torbox::is_playable_file_name(&file.name))
                        {
                            core.console.note(format!(
                                "  {} · file_id={} · {} bytes",
                                file.name, file.id, file.size
                            ));
                        }
                    }
                    op_note(format!(
                        "{} {} account items",
                        items.len(),
                        service.as_str()
                    ))
                }
                Err(_) => op_fail("TorBox account list failed; check token, network, and plan"),
            }
        }
        Op::TorBoxAdd { service, link } => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => client,
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            let result = match service {
                crate::torbox::Service::Torrent => client.add_magnet(&link),
                crate::torbox::Service::Usenet => client.add_usenet_link(&link),
                crate::torbox::Service::WebDownload => client.add_web_download(&link),
            };
            match result.and_then(|response| response.ensure_success()) {
                Ok(()) => op_note(format!(
                    "added to TorBox {}; refresh with torbox_list",
                    service.as_str()
                )),
                Err(_) => op_fail(format!(
                    "TorBox could not add this {} link",
                    service.as_str()
                )),
            }
        }
        Op::TorBoxPlay {
            service,
            id,
            file_id,
        } => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => Arc::new(client),
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            let item = match client.find_account_item(service, id) {
                Ok(Some(item)) => item,
                Ok(None) => return op_fail("TorBox item was not found; refresh the account list"),
                Err(_) => return op_fail("TorBox account list failed"),
            };
            let Some(item) = item.playable_items(client).into_iter().find(|file| {
                matches!(file, SearchItem::TorBoxFile { file_id: found, .. } if *found == file_id)
            }) else {
                return op_fail("TorBox file is missing or is not a playable audio/video file");
            };
            let dispatch = dispatch_action(Action::Play(item), core, surf);
            (
                dispatch,
                Report::Note(format!("resolving TorBox item {id}/{file_id}")),
            )
        }
        Op::TorBoxQueue {
            service,
            id,
            file_id,
        } => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => Arc::new(client),
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            let item = match client.find_account_item(service, id) {
                Ok(Some(item)) => item,
                Ok(None) => return op_fail("TorBox item was not found; refresh the account list"),
                Err(_) => return op_fail("TorBox account list failed"),
            };
            let Some(item) = item.playable_items(client).into_iter().find(|file| {
                matches!(file, SearchItem::TorBoxFile { file_id: found, .. } if *found == file_id)
            }) else {
                return op_fail("TorBox file is missing or is not a playable audio/video file");
            };
            let dispatch = dispatch_action(Action::Queued(item), core, surf);
            (
                dispatch,
                Report::Note(format!("queued TorBox item {id}/{file_id}")),
            )
        }
        Op::TorBoxControl {
            service,
            id,
            operation,
        } => {
            let client = match crate::torbox::Client::from_config(core.cfg) {
                Ok(client) => client,
                Err(_) => return op_fail("TorBox is not configured; set torbox_token_file"),
            };
            match client
                .control(service, id, &operation)
                .and_then(|response| response.ensure_success())
            {
                Ok(()) => op_note(format!("TorBox {operation} complete for item {id}")),
                Err(_) => op_fail(format!("TorBox could not {operation} item {id}")),
            }
        }
        Op::MoveSelection(delta) => surf.move_selection(SelectStep::By(delta), core),
        Op::SelectTop => surf.move_selection(SelectStep::Top, core),
        Op::SelectBottom => surf.move_selection(SelectStep::Bottom, core),
        Op::Go(GoTarget::Result) => {
            let Some(item) = surf.selection(core) else {
                return op_fail("nothing is selected");
            };
            let name = label(&item);
            let dispatch = dispatch_action(Action::Play(item), core, surf);
            (dispatch, Report::Note(format!("enter on {name}")))
        }
        Op::Go(GoTarget::BrowseRow) => surf.go_browse_row(core),
        Op::Go(GoTarget::BottomBarField) => {
            // enter on the bottom bar tweaks whichever field is
            // selected, and every one of those fields already has its
            // own command; reuse them rather than keeping a second
            // copy of the bar's own match.
            let Some(field) = surf.bar_field() else {
                return surf.decline("bar control to press");
            };
            if field == Field::Crossfade || field == Field::Progress {
                if field == Field::Progress && core.now_playing.is_none() {
                    return op_fail("nothing is playing");
                }
                // both open something that wants the keys, so the
                // console closes behind them.
                let result = if field == Field::Crossfade {
                    surf.open_crossfade()
                } else {
                    surf.open_scrub(core)
                };
                if !matches!(result.1, Report::Failed(_)) {
                    surf.close_console();
                }
                return result;
            }
            let Some(field_op) = op_for_field(field) else {
                return op_fail("that control has no command to press");
            };
            let closes = field_op.closes_console();
            let result = run_op(field_op, core, surf);
            if closes && !matches!(result.1, Report::Failed(_)) {
                surf.close_console();
            }
            result
        }
        Op::Play(target) => {
            // `go()`'s browse-row reading, for the same reason: with a
            // browse view focused, the selection *is* a row of it, and
            // playing one plays through to the end of the listing.
            if target == Target::Selection
                && surf.focus() == shellsong::Focus::Workspace
                && surf.browsing()
            {
                return run_op(Op::Go(GoTarget::BrowseRow), core, surf);
            }
            let Some(item) = shellsong_item(target, core, surf) else {
                return op_fail("nothing is selected");
            };
            // a page is opened, not played, and opening one needs a
            // pane the core does not have; asked through the surface
            // so a front-end without panes declines by name.
            if matches!(
                item,
                SearchItem::Album { .. } | SearchItem::Playlist { .. } | SearchItem::Artist { .. }
            ) {
                return surf.open_browse(&item, core);
            }
            let name = label(&item);
            let dispatch = dispatch_action(Action::Play(item), core, surf);
            (dispatch, Report::Note(format!("playing: {name}")))
        }
        Op::Enqueue { target, front } => {
            let Some(item) = shellsong_item(target, core, surf) else {
                return op_fail("nothing is selected");
            };
            if !front {
                // `Action::Queued` expands an album/playlist itself and
                // reports its own count; resolving here as well would
                // cost a second fetch of the very same track list.
                let dispatch = dispatch_action(Action::Queued(item), core, surf);
                return (dispatch, Report::Described);
            }
            match core.track_resolver.request(&item, Intent::Front) {
                Resolution::Ready(tracks) if tracks.is_empty() => {
                    op_fail("nothing to queue (empty album or playlist)")
                }
                Resolution::Ready(tracks) => match front_resolved(&tracks, core) {
                    Ok(n) => op_note(format!("queued {n} tracks next")),
                    Err(why) => op_fail(why),
                },
                Resolution::Fetching(label) => op_note(format!("queueing {label} next...")),
            }
        }
        Op::Star { target, on } => {
            let Some(item) = shellsong_item(target, core, surf) else {
                return op_fail("nothing is selected");
            };
            let verb = if on { "starred" } else { "unstarred" };
            if is_starred(&item, core.favorites, core.remote_starred) == on {
                return op_note(format!("'{}' is already {verb}", item.primary_name()));
            }
            match toggle_star(
                &item,
                core.favorites,
                core.remote_starred,
                core.star_tx,
                favorites::save,
            ) {
                Ok(_) => op_note(format!("{verb} '{}'", item.primary_name())),
                Err(why) => op_fail(why),
            }
        }
        Op::Download(target) => {
            let Some(item) = shellsong_item(target, core, surf) else {
                return op_fail("nothing is selected");
            };
            // an album or artist is a fan-out to expand, so it is
            // resolved off-thread like queueing one; a single song
            // needs no request and starts in this op.
            match core.track_resolver.request(&item, Intent::Download) {
                Resolution::Ready(tracks) => op_note(download_resolved(&tracks, core).status),
                Resolution::Fetching(label) => op_note(format!("resolving {label}...")),
            }
        }
        Op::OpenPage(target) => {
            let Some(item) = shellsong_item(target, core, surf) else {
                return op_fail("nothing is selected");
            };
            // an album/artist/playlist *is* a page, and
            // `Action::Play` on one opens it rather than playing it; a
            // song has no page of its own, so the page it belongs to
            // is its album's. A local file has neither.
            let page = match &item {
                SearchItem::Album { .. }
                | SearchItem::Artist { .. }
                | SearchItem::Playlist { .. } => Some(item.clone()),
                SearchItem::Song {
                    id,
                    album,
                    artist,
                    client,
                    ..
                } => song_album_page(
                    &core.app.corpus,
                    client.album_of_song(id),
                    album,
                    artist,
                    client,
                ),
                SearchItem::LocalMusic {
                    artist,
                    album: Some(album),
                    ..
                } => {
                    let tracks = local_album_tracks(&core.app.corpus, artist, album);
                    let (dispatch, report) =
                        surf.open_listing(album, artist.as_deref().unwrap_or(""), tracks, core);
                    return match report {
                        Report::Failed(_) => (dispatch, report),
                        _ => (dispatch, Report::Note(format!("opened {album}"))),
                    };
                }
                SearchItem::LocalMusic { album: None, .. }
                | SearchItem::LocalVideo { .. }
                | SearchItem::TorBoxFile { .. }
                | SearchItem::WatchSource { .. }
                | SearchItem::Silence { .. } => None,
            };
            match page {
                Some(page) => {
                    let name = label(&page);
                    let dispatch = dispatch_action(Action::Play(page), core, surf);
                    (dispatch, Report::Note(format!("opened {name}")))
                }
                None => op_fail(no_page_reason(&item)),
            }
        }
        Op::ClearConsole => {
            // the report line is pushed after this returns, so the
            // console ends up holding exactly one line saying what
            // happened rather than looking like it crashed.
            core.console.lines.clear();
            op_done()
        }
        Op::ClearQueue => {
            // mpv's own `playlist-clear` keeps the file that is
            // playing and drops the rest, which is exactly what
            // clearing the queue means; `entries` only mirrors it.
            match core.player.playlist_clear() {
                Ok(()) => {
                    // or a batch in flight refills the queue the user
                    // just emptied, seconds after they emptied it.
                    core.track_resolver.invalidate();
                    core.queue.clear_upcoming();
                    if let Some(cursor) = surf.queue_cursor() {
                        *cursor = 0;
                    }
                    op_done()
                }
                Err(e) => op_fail(format!("error clearing the queue: {e}")),
            }
        }
        Op::RemoveFromQueue(positions) => {
            // 1-based and descending, so removing one can't reindex
            // the next; the same `remove` + `playlist_remove` pairing
            // the queue view's 'd' uses.
            // mpv first, then the index map, which is the ordering
            // `resync_upcoming` documents: the other way round, a
            // refused `playlist-remove` returns with `entries` already
            // one shorter than mpv's playlist and every later index
            // off by one, and the cursor clamp below never runs.
            let mut removed = 0;
            for position in &positions {
                let index = position.saturating_sub(1);
                if index >= core.queue.entries().len() {
                    continue;
                }
                if let Err(e) = core.player.playlist_remove(index) {
                    return op_fail(format!("error removing: {e}"));
                }
                if core.queue.remove(index) {
                    removed += 1;
                }
            }
            let left = core.queue.entries().len();
            if let Some(cursor) = surf.queue_cursor() {
                *cursor = (*cursor).min(left.saturating_sub(1));
            }
            op_note(format!("removed {removed} from the queue"))
        }
        Op::GotoQueue(position) => {
            // a `playlist-pos` write, not a reload: mpv keeps the same
            // playlist so `entries` stays index-aligned with it (same
            // as enter in the queue view).
            op_ipc(core.player.set_playlist_pos(position.saturating_sub(1)))
        }
        Op::Silence { secs, front } => {
            // no network and no expansion: a silence is already its
            // own one-entry track list, so it goes straight in.
            let item = SearchItem::Silence { secs };
            let span = crate::ui::progress::fmt_span(secs);
            if front {
                match front_resolved(&[item], core) {
                    Ok(_) => op_note(format!("a {span} silence plays next")),
                    Err(why) => op_fail(why),
                }
            } else {
                // appended, never shuffled into a random slot even
                // with shuffle on: a silence is positional by nature,
                // and the one thing worse than a gap in the wrong
                // place is a gap somewhere nobody chose.
                match enqueue_track(core.player, &item, core.cache, core.queue, false) {
                    Enqueued::Queued { .. } => op_note(format!("queued a {span} silence")),
                    // a generated silence always resolves, so this
                    // arm is a bug rather than a user mistake; say so
                    // instead of reporting a queued gap that is not
                    // there.
                    Enqueued::NotPlayable => op_fail("a silence did not resolve to a playable url"),
                    Enqueued::Failed(why) => op_fail(why),
                }
            }
        }
        Op::Undo | Op::Redo => {
            let back = op == Op::Undo;
            let outcome = if back {
                core.undo.undo()
            } else {
                core.undo.redo()
            };
            match outcome {
                undo::Outcome::Restored(snapshot) => match snapshot.restore(core) {
                    Ok(()) => op_done(),
                    Err(why) => op_fail(why),
                },
                // the whole point of barriers: say what cannot be
                // reversed rather than restoring around it and letting
                // the user believe it worked.
                undo::Outcome::Refused(why) => op_fail(format!("can't undo: {why}")),
                undo::Outcome::Nowhere => op_fail(if back {
                    "nothing to undo"
                } else {
                    "nothing to redo"
                }),
            }
        }
        Op::ShuffleQueue => {
            let shuffled = core.queue.shuffled_upcoming();
            let count = shuffled.len();
            let status = resync_upcoming(core.player, core.cache, core.queue, shuffled);
            if status.starts_with("error") {
                return op_fail(status);
            }
            op_note(format!("shuffled {count} upcoming"))
        }
        Op::SaveQueue(name) => match queues::save(&name, core.queue.entries()) {
            Ok(0) => op_fail("nothing in the queue to save"),
            Ok(count) => {
                *core.saved_queues = queues::list();
                op_note(format!("saved {count} tracks as '{}'", queues::slug(&name)))
            }
            Err(e) => op_fail(format!("couldn't save '{name}': {e}")),
        },
        Op::LoadQueue(name) => {
            let clients = shellsong_host::clients_of(&core.app.corpus);
            let torbox = crate::torbox::Client::from_config(core.cfg)
                .ok()
                .map(Arc::new);
            // `load_report` rather than `load`: the plain one discards
            // what it could not rebuild, so a fifty-track queue whose
            // server is gone came back as twelve tracks and said
            // nothing about the other thirty-eight.
            match queues::load_report_with_torbox(&name, &clients, torbox) {
                None => op_fail(namehint::unknown(
                    "saved queue",
                    &name,
                    queues::list().iter().map(String::as_str),
                )),
                Some(loaded) if loaded.items.is_empty() => {
                    let why = queues::summarise(&loaded.dropped);
                    if why.is_empty() {
                        op_fail(format!("'{name}' is empty"))
                    } else {
                        op_fail(format!("nothing in '{name}' loaded: {why}"))
                    }
                }
                Some(loaded) => {
                    let count = loaded.items.len();
                    let lost = loaded.dropped.len();
                    if loaded
                        .items
                        .iter()
                        .any(|item| matches!(item, SearchItem::TorBoxFile { .. }))
                    {
                        match core
                            .track_resolver
                            .request_session(loaded.items, format!("saved queue '{name}'"))
                        {
                            Resolution::Fetching(label) => core
                                .notifications
                                .push(Severity::Info, format!("resolving {label}...")),
                            Resolution::Ready(items) => {
                                if let Err(why) = start_session(items, false, core, surf) {
                                    return op_fail(why);
                                }
                            }
                        }
                        return op_done();
                    }
                    match start_session(loaded.items, false, core, surf) {
                        Ok(_) if lost == 0 => op_note(format!("loaded '{name}': {count} tracks")),
                        Ok(_) => op_note(format!(
                            "loaded '{name}': {count} of {} tracks; {} missing: {}",
                            count + lost,
                            lost,
                            queues::summarise(&loaded.dropped)
                        )),
                        Err(why) => op_fail(why),
                    }
                }
            }
        }
        // the terms arrive already expanded: a variable used inside
        // another is resolved while parsing, so this only ever stores
        // what it was handed.
        Op::Define { name, terms } => {
            let count = terms.len();
            let replaced = core.vars.define(&name, terms);
            shellsong_host::save_vars_or_warn(core.vars, core.notifications);
            let verb = if replaced { "redefined" } else { "defined" };
            op_note(format!("{verb} {name}: {count} terms"))
        }
        Op::Unset(name) => {
            if !core.vars.remove(&name) {
                return op_fail(namehint::unknown("variable", &name, core.vars.names()));
            }
            shellsong_host::save_vars_or_warn(core.vars, core.notifications);
            op_note(format!("unset {name}"))
        }
        Op::Remember { tier, setting } => {
            let Some(item) = core.now_playing.as_ref() else {
                return op_fail("nothing is playing to remember it for");
            };
            let id = shellsong_host::identity_of(item);
            let Some(name) = shellsong_host::name_at(&id, tier) else {
                return op_fail(format!(
                    "this track has no {} to hang a setting off",
                    tier.label()
                ));
            };
            // a binding is only worth keeping if it can be applied: an
            // eq name resolves at apply time, so a typo in one used to
            // be stored, reported as remembered, and then fail on
            // every track start that resolved it.
            if let Some(why) = setting_refusal(&setting, core.cfg) {
                return op_fail(why);
            }
            let report = format!(
                "{} {} remembered for {} '{name}'",
                setting.kind().label(),
                setting.value(),
                tier.label()
            );
            core.bindings.remember(tier, &name, &setting);
            shellsong_host::save_bindings_or_warn(core.bindings, core.notifications);
            // the restore point, taken before the setting below moves
            // the thing it describes. `settle` takes it on a track
            // change and this binds a track that is already playing,
            // so that track change never happens; see
            // `seed_overridden`.
            seed_overridden(
                core.overridden,
                &setting,
                current_eq_name(core.app, core.cfg),
                *core.base_volume,
                core.app.speed,
            );
            // applied now as well as remembered, through the same arm
            // the typed command goes through, so remembering a setting
            // and setting it cannot drift.
            let (dispatch, _) = run_op(setting.op(), core, surf);
            (dispatch, Report::Note(report))
        }
        Op::Forget { tier, setting } => {
            let Some(item) = core.now_playing.as_ref() else {
                return op_fail("nothing is playing to forget anything for");
            };
            let id = shellsong_host::identity_of(item);
            let Some(name) = shellsong_host::name_at(&id, tier) else {
                return op_fail(format!("this track has no {}", tier.label()));
            };
            if !core.bindings.forget(tier, &name, setting) {
                return op_fail(match setting {
                    Some(kind) => format!(
                        "no {} was remembered for {} '{name}'",
                        kind.label(),
                        tier.label()
                    ),
                    None => format!("nothing was remembered for {} '{name}'", tier.label()),
                });
            }
            shellsong_host::save_bindings_or_warn(core.bindings, core.notifications);
            op_note(match setting {
                Some(kind) => format!("forgot {} for {} '{name}'", kind.label(), tier.label()),
                None => format!("forgot everything for {} '{name}'", tier.label()),
            })
        }
        // the partition is the language's own: `is_screen()` targets
        // need a pane, the other five print into the console and so
        // behave identically in both binaries.
        Op::View(target) if target.is_screen() => surf.open_screen(target, core),
        Op::View(target) => print_listing(target, core),
        Op::Rescan => {
            // a fresh channel and thread, same as startup: the scan
            // signs off by dropping its sender, so the old receiver
            // can't be reused. Only the local half of the corpus is
            // dropped, or a rescan would also wipe the navidrome
            // catalog until the next sync landed.
            let (tx, rx) = mpsc::channel::<library::ScanBatch>();
            library::spawn_scan(core.cfg.library_paths.clone(), tx);
            *core.scan_rx = rx;
            core.app.corpus.drop_local();
            core.app.scanning_library = true;
            core.app.resync_results();
            op_done()
        }
        Op::Sleep(Some(secs)) => {
            *core.sleep_due = Some(core.now + Duration::from_secs_f64(secs.max(0.0)));
            op_done()
        }
        Op::Sleep(None) => {
            let was_set = core.sleep_due.take().is_some();
            if !was_set {
                return op_note("no sleep timer was set");
            }
            // the ramp may already have taken the volume down.
            let _ = core.player.set_volume(*core.base_volume);
            op_done()
        }
        Op::Fade { into, secs } => {
            let from = current_volume(core.player).unwrap_or(*core.base_volume);
            let to = if into { *core.base_volume } else { 0.0 };
            *core.fade = Some(Ramp::new(
                from,
                to,
                core.now,
                Duration::from_secs_f64(secs.max(0.0)),
            ));
            op_done()
        }
        Op::Quit => {
            let dispatch = dispatch_action(Action::Quit, core, surf);
            (dispatch, Report::Described)
        }
    }
}
/// The five `view(...)` targets that are not screens: they print into
/// the console and need no pane, so both front-ends get them for free
/// and identically. `ViewTarget::is_screen()` is the partition.
pub fn print_listing(target: ViewTarget, core: &mut CoreCtx) -> (Dispatch, Report) {
    match target {
        ViewTarget::Queue => {
            let pos = core.queue.pos();
            let lines: Vec<String> = core
                .queue
                .entries()
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let here = if Some(i) == pos { '>' } else { ' ' };
                    format!("{here}{:>3}. {}", i + 1, label(item))
                })
                .collect();
            if lines.is_empty() {
                return op_note("the queue is empty");
            }
            let count = lines.len();
            for line in lines {
                core.console.note(line);
            }
            op_note(format!("{count} in the queue"))
        }
        ViewTarget::Index => {
            let rows = core.app.corpus.breakdown();
            for (source, count) in &rows {
                core.console.note(format!("{source}: {count}"));
            }
            op_note(format!("{} sources indexed", rows.len()))
        }
        ViewTarget::History => {
            // cloned first: the scrollback is being pushed into, and
            // the history lives on the same `Console`.
            let lines: Vec<String> = core.console.history().to_vec();
            if lines.is_empty() {
                return op_note("no history yet");
            }
            let count = lines.len();
            for line in lines {
                core.console.note(format!(": {line}"));
            }
            op_note(format!("{count} past commands"))
        }
        ViewTarget::Messages => {
            let lines: Vec<String> = core
                .notifications
                .history()
                .map(|(severity, message)| format!("[{}] {message}", severity.icon()))
                .collect();
            if lines.is_empty() {
                return op_note("no messages yet");
            }
            let count = lines.len();
            for line in lines {
                core.console.note(line);
            }
            op_note(format!("{count} messages"))
        }
        ViewTarget::Playlists => {
            *core.saved_queues = queues::list();
            if core.saved_queues.is_empty() {
                return op_note("no saved queues; save_queue(name) makes one");
            }
            let names = core.saved_queues.clone();
            let count = names.len();
            for name in names {
                core.console.note(name);
            }
            op_note(format!("{count} saved queues"))
        }
        ViewTarget::Bindings => {
            let lines = core.bindings.lines();
            let count = if core.bindings.is_empty() {
                0
            } else {
                lines.len()
            };
            for line in lines {
                core.console.note(line);
            }
            op_note(format!("{count} remembered"))
        }
        // the language generates these lines too, as `let` statements,
        // so the listing is also valid input to paste into a `.shg`.
        ViewTarget::Vars => {
            let lines = core.vars.lines();
            let count = if core.vars.is_empty() { 0 } else { lines.len() };
            for line in lines {
                core.console.note(line);
            }
            op_note(format!("{count} variables"))
        }
        // the one listing whose content the language generates rather
        // than the app, which is what keeps `help()` and `view(help)`
        // from drifting; printing it is still the host's job.
        ViewTarget::Help => {
            let lines = shellsong::help_lines();
            let count = lines.len();
            for line in lines {
                core.console.note(line);
            }
            op_note(format!("{count} commands"))
        }
        // `is_screen()` sends these to the surface; reached only if
        // that partition and this match ever disagree.
        other => (
            Dispatch::Continue,
            Report::Failed(format!("{other:?} is a screen, not a listing")),
        ),
    }
}

/// What one frame of driving a program came to. The loop never
/// blocks: `Await` means the results a `Resolve` wants have not
/// settled, so the caller keeps the program and tries again next
/// frame (see `Program::step`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drive {
    /// The program is finished; drop it.
    Done,
    /// Suspended on a search; keep it and step again next frame.
    Await,
    /// `quit()` ran; the front-end should exit.
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpDrive {
    Continue,
    Await,
    Quit,
}

/// Steps a program as far as it can go this frame, applying each
/// `Emit` before the next `step`. The one driver, so wim and
/// shellswim cannot diverge on await handling, on when a program is
/// dropped, or on where a failure is reported.
pub fn drive(
    program: &mut Program,
    core: &mut CoreCtx,
    surf: &mut dyn Surface,
    settle_now: impl Fn(&CoreCtx) -> bool,
) -> Drive {
    drive_with(
        program,
        core,
        surf,
        settle_now,
        |op, core, surf| match apply_op(op, core, surf) {
            Dispatch::Continue => OpDrive::Continue,
            Dispatch::Quit => OpDrive::Quit,
        },
    )
}

/// Same program driver with a host-owned async-operation seam. Interactive
/// frontends use `Await` when an emitted operation has been dispatched to a
/// worker; the program remains suspended until that host resumes it.
pub fn drive_with(
    program: &mut Program,
    core: &mut CoreCtx,
    surf: &mut dyn Surface,
    settle_now: impl Fn(&CoreCtx) -> bool,
    mut apply: impl FnMut(Op, &mut CoreCtx, &mut dyn Surface) -> OpDrive,
) -> Drive {
    loop {
        // rebuilt every step, not once per frame: `search(...)` makes
        // the query unsettled again, and a `Resolve` reading a stale
        // `true` would act on the previous query's results, which is
        // the exact bug `search_settled` exists to stop.
        let settled = settle_now(core);
        let env = shellsong_env(core.app, core.queue, surf, settled, core.now);
        match program.step(&env) {
            shellsong::Step::Emit(op) => {
                match apply(op, core, surf) {
                    OpDrive::Quit => return Drive::Quit,
                    OpDrive::Await => return Drive::Await,
                    OpDrive::Continue => {}
                }
                if program.is_done() {
                    return Drive::Done;
                }
            }
            shellsong::Step::Note(text) => core.console.note(text),
            // a non-fatal complaint: reported and the program keeps
            // going, where `Failed` stops it.
            shellsong::Step::Warn(text) => core.console.fail(text),
            shellsong::Step::AwaitResults { .. } => return Drive::Await,
            shellsong::Step::Failed(e) => {
                core.console.fail(e.to_string());
                return Drive::Done;
            }
            shellsong::Step::Done => return Drive::Done,
        }
    }
}

/// The per-identity ops a newly started track asked for, for the host
/// to run through its own step loop.
///
/// Returned rather than applied because they are *ops*: pushing them
/// through the same `apply_shellsong_op` path as everything else is
/// what keeps a bound eq indistinguishable from a typed one, and the
/// pending-program slot differs between the two front-ends.
#[derive(Debug, Default)]
pub struct Started {
    pub ops: Vec<Op>,
    /// What to tell the user got applied, if anything did.
    pub bound: Option<String>,
}

/// Everything that happens because a track just started playing.
///
/// **One place, because there were three and they disagreed.** wim's
/// ordinary advance and its loop-all restart both fired the full set;
/// `start_session` -- which is what `play()` and `Action::Play` go
/// through -- fired three of the five and *not* per-identity settings
/// or the volume ramp. so a bound eq applied when a track arrived by
/// advancing and not when you asked for it by name, which is not a
/// difference anyone would guess at. shellswim fired none of them.
///
/// `set_vid_for_item` is deliberately *not* here: it is about what mpv
/// decodes, which the caller decides when it loads the file, not a
/// consequence of playback starting.
pub fn track_started(track: &SearchItem, core: &mut CoreCtx) -> Started {
    fire_subtitle_fetch(core.cfg, core.subtitle_tx, track);
    // a lyrics reply belongs to the track that asked for it, and
    // `LyricsPane::close` drops the lines only. nothing disowned the
    // loader, so a reply landing after the track changed opened the
    // pane unprompted over the new track; this is the hook that says
    // the track changed.
    core.lyrics_loader.invalidate();
    let mut dctx = DownloadCtx {
        cache: core.cache,
        download_tx: core.download_tx,
        downloading: core.downloading,
        day_threshold: core.cfg.cache_days_threshold,
        habit_auto_download: core.cfg.habit_auto_download,
        offline_download_bitrate_kbps: core.cfg.effective_offline_download_bitrate_kbps(),
        offline_download_format: &core.cfg.offline_download_format,
        offline_cache_max_bytes: core.cfg.offline_cache_max_bytes,
        persist: CacheIndex::save,
    };
    note_playback_started(track, &mut dctx, core.notifications);
    start_tracking_playback(core.cfg, track, core.scrobble);

    // `base_volume`, not mpv's live reading, and this one is not a
    // nicety: `identity_settings` stores what it is given as the
    // *restore point* for when a binding stops applying, and this
    // runs at a track boundary, i.e. mid crossfade fade-out. the live
    // value there is near zero, so a bound track captured ~0 and the
    // next unbound track was silently muted. see
    // `a_restore_point_taken_mid_fade_mutes_the_next_track`.
    let volume_setting = *core.base_volume;
    let (ops, bound) = identity_settings(
        track,
        core.bindings,
        core.overridden,
        current_eq_name(core.app, core.cfg),
        volume_setting,
        core.app.speed,
    );

    // either start quiet and ramp up (crossfade on), or make sure it
    // is at full volume regardless of wherever a fade-out left things
    // -- crossfade switched off mid-fade, say.
    if *core.crossfade_enabled {
        let _ = core.player.set_volume(0.0);
        *core.fade_in_started_at = Some(Instant::now());
    } else {
        let _ = core.player.set_volume(*core.base_volume);
    }

    Started { ops, bound }
}

/// What `drained` did about mpv running out of playlist.
#[derive(Debug)]
pub enum Drained {
    /// A stale report: something is still queued, so mpv's idle
    /// predates whatever just loaded. Nothing to do.
    Stale,
    /// The queue ran out and was cleared; the caller drops its
    /// now-playing.
    Cleared,
    /// "loop all" restarted the session from the top. The caller runs
    /// its own track-change hooks for this track, which is the one
    /// part the two front-ends genuinely do differently.
    Restarted(SearchItem),
    /// The restart could not load; the caller reports it.
    Failed(String),
}

/// mpv went back to idling, so its playlist really did run out.
///
/// Shared because it is a *decision* about the queue, not a piece of
/// either front-end: "loop all" replaying from the top is wim's own
/// bookkeeping (`PlayQueue::session`), mpv having no concept of the
/// session that was built. shellswim did not handle mpv going idle at
/// all, so a queue that ran out left the bar showing a track that had
/// finished; it gets the same answer as wim now rather than a second
/// copy of it.
///
/// The upcoming-empty check is here rather than at the call sites: it
/// guards against acting on an idle report from *before* something
/// loaded, and a guard every caller has to remember is a guard one
/// caller will forget.
/// Takes its four pieces rather than a `CoreCtx`, for two reasons:
/// wim's call site sits above where its `core_ctx!` is defined, and
/// the whole decision is testable this way without spawning mpv for
/// the half of it that never touches the socket.
pub fn drained(
    player: &dyn Player,
    cache: &Arc<Mutex<CacheIndex>>,
    queue: &mut PlayQueue,
    loop_mode: LoopMode,
) -> Drained {
    match drain_decision(queue.upcoming_len(), loop_mode, queue.session().is_empty()) {
        Decision::Stale => return Drained::Stale,
        Decision::Clear => {
            queue.clear();
            return Drained::Cleared;
        }
        Decision::Restart => {}
    }
    let session = queue.session().to_vec();
    {
        let first = session[0].clone();
        let (status, played) = load_playlist(
            player,
            cache,
            queue,
            session,
            // `Keep`, not `New`: the restart point is the session
            // itself, and resetting it would make loop-all replay only
            // from wherever it last restarted.
            SessionStart::Keep,
        );
        if !played {
            return Drained::Failed(status);
        }
        Drained::Restarted(first)
    }
}

/// What to do about an idle report, with no mpv in the room.
///
/// Split out so the decision is testable without a socket: the only
/// part of `drained` that needs mpv is reloading the playlist for a
/// restart, and that is one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Stale,
    Clear,
    Restart,
}

fn drain_decision(upcoming: usize, loop_mode: LoopMode, session_empty: bool) -> Decision {
    if upcoming > 0 {
        // an idle report from before whatever just loaded. acting on
        // it would clear a queue that is about to play.
        return Decision::Stale;
    }
    if loop_mode == LoopMode::All && !session_empty {
        Decision::Restart
    } else {
        Decision::Clear
    }
}

/// Starts a freshly built session: mpv's playlist is replaced and
/// every "a track just started" hook fires for the first track. One
/// place, so a shellsong-built session can't quietly skip a hook the
/// keyboard runs.
///
/// This doc used to say "the same set `Action::Play` fires", which was
/// aspirational: `Action::Play` kept its own copy of the body and the
/// two were free to drift. It calls this now.
pub fn start_session(
    items: Vec<SearchItem>,
    minimize: bool,
    core: &mut CoreCtx,
    surf: &mut dyn Surface,
) -> Result<String, String> {
    let Some(first) = items.first().cloned() else {
        return Err("nothing to play".to_string());
    };
    // whatever was being resolved for the old queue has nowhere to go
    // now; without this a slow artist fan-out would land in a session
    // started after it was asked for.
    core.track_resolver.invalidate();
    let interrupted = core.queue.current().cloned();
    let (status, played) = load_playlist(
        core.player,
        core.cache,
        core.queue,
        items,
        SessionStart::New,
    );
    if !played {
        return Err(status);
    }
    // the same hooks an advance fires, which this used to fire only
    // three of: `play(x)` did not apply a bound eq where advancing to
    // the same track would have. `surf.queue_program` carries the ops
    // on, since the pending-program slot is the host's.
    let started = track_started(&first, core);
    surf.queue_program(started.ops);
    if let Some(bound) = started.bound {
        core.notifications.push(Severity::Info, bound);
    }
    *core.previous_track = interrupted;
    surf.minimize_player(minimize);
    Ok(status)
}
/// `add_to_queue(front, ...)`: append, then move the new entry in
/// right behind what is playing. `enqueue_track` still writes both
/// sides (mpv's playlist and the index map); this only reorders, with
/// the same `move_entry` + `playlist_move` pairing the queue view's
/// reorder uses. Appended unshuffled on purpose: `front` means front.
pub fn enqueue_next(item: &SearchItem, core: &mut CoreCtx) -> Result<(), String> {
    match enqueue_track(core.player, item, core.cache, core.queue, false) {
        Enqueued::Queued { .. } => {}
        Enqueued::NotPlayable => {
            return Err("not directly playable (expand via resolve_tracks first)".to_string())
        }
        Enqueued::Failed(why) => return Err(why),
    }
    let from = core.queue.entries().len().saturating_sub(1);
    let to = core.queue.pos().map_or(0, |p| p + 1);
    move_in_step(core.queue, from, to, |f, t| core.player.playlist_move(f, t))
}

/// Moves one entry on both sides, or on neither.
///
/// `entries` *is* mpv's playlist by index, so a local move mpv refused
/// leaves every later operation addressing the wrong track: the kind of
/// drift `enqueue_track` puts back for a refused shuffle slot and this
/// pairing did not.
///
/// Takes the mpv call as a closure because the only path that matters
/// is the one mpv declines, and that is unreachable with a live socket.
fn move_in_step(
    queue: &mut PlayQueue,
    from: usize,
    to: usize,
    ask_mpv: impl FnOnce(usize, usize) -> anyhow::Result<()>,
) -> Result<(), String> {
    // already where it belongs, or nothing moved.
    if to >= from || !queue.move_entry(from, to) {
        return Ok(());
    }
    if let Err(e) = ask_mpv(from, to) {
        queue.move_entry(to, from);
        return Err(format!("error moving: {e}"));
    }
    Ok(())
}
/// Pushes the current query to the background `search3` thread (see
/// `spawn_background_search`) whenever typing/pasting actually changed
/// it; a no-op while the query's empty or no server has been indexed
/// yet, same as the background thread's own guard, just avoiding the
/// channel send entirely in the common "nothing to search remotely"
/// case.
///
/// Reports whether a request actually went out, which is exactly what
/// `SearchSettle` needs: with nothing fired there is nothing to wait
/// for, so the results for the new query are already as complete as
/// they will get.
pub fn notify_query_changed(
    app: &app::App,
    remote_search_tx: &mpsc::Sender<RemoteSearchQuery>,
) -> bool {
    if app.query.trim().is_empty() {
        return false;
    }
    // servers that are not answering are not asked: a query would
    // just cost them a connect timeout per keystroke burst, and the
    // settle window would burn waiting on a dead server. When none
    // are left, the empty list hits the no-fire path below and
    // `SearchSettle` settles at once: honest and quiet.
    let clients = app
        .corpus
        .remote_clients()
        .into_iter()
        .filter(|client| !app.offline_servers.contains(client.base_url()))
        .collect::<Vec<_>>();
    if clients.is_empty() {
        return false;
    }
    remote_search_tx
        .send(RemoteSearchQuery {
            query: app.query.clone(),
            clients,
        })
        .is_ok()
}
/// The `?` list: every command name, packed into rows. Derived from
/// `shellsong::help_lines()` rather than a second table, so a command
/// added to the language appears here without anyone remembering to.
/// `help()` is the full version with signatures; this is the one a new
/// user needs before they know there is a `help()`.
pub fn short_help() -> Vec<String> {
    let mut names: Vec<String> = shellsong::help_lines()
        .iter()
        .filter_map(|line| {
            let sig = line.trim_start();
            let name = sig.split(['(', ' ']).next()?;
            (!name.is_empty()).then(|| name.to_string())
        })
        .collect();
    names.dedup();
    let mut out = vec![format!("{} commands:", names.len())];
    out.extend(pack(&names, HELP_COLUMNS));
    out.push("help() for the arguments, dry(cmd) to see without doing".to_string());
    out
}

/// Rows of at most `budget` cells, words separated by two spaces.
const HELP_COLUMNS: usize = 66;

fn pack(words: &[String], budget: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    let mut row = String::new();
    for w in words {
        let want = if row.is_empty() {
            w.chars().count()
        } else {
            row.chars().count() + 2 + w.chars().count()
        };
        if want > budget && !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        if !row.is_empty() {
            row.push_str("  ");
        }
        row.push_str(w);
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// The name of the live eq curve, which the per-identity settings
/// restore to. A hand-tuned curve has no name, so the configured preset
/// stands in; that is better than leaving one track's curve applied for
/// the rest of the session.
pub fn current_eq_name(app: &app::App, cfg: &config::Config) -> String {
    app.eq_source
        .and_then(|s| eq::source_name(s, &cfg.eq_custom_presets))
        .map(str::to_string)
        .or_else(|| cfg.eq_preset.clone())
        .unwrap_or_else(|| eq::PRESETS[0].name.to_string())
}

/// Why a setting cannot be remembered, when it cannot.
///
/// An eq is the one that can be: a saved curve exists only at runtime,
/// so `eq(...)` resolves at apply time (see `Op::SetEqPreset`) and the
/// parser never sees a typo in one. A volume and a speed are numbers
/// and always apply, so refusing one would refuse a working binding.
///
/// The same message `eq(...)` itself gives, because it is the same
/// resolution failing.
pub fn setting_refusal(setting: &shellsong::Setting, cfg: &config::Config) -> Option<String> {
    match setting {
        shellsong::Setting::Eq(name) => {
            let saved = &cfg.eq_custom_presets;
            eq::resolve(name, saved)
                .is_none()
                .then(|| eq::resolve_failure(name, saved))
        }
        shellsong::Setting::Volume(_) | shellsong::Setting::Speed(_) => None,
    }
}

/// What the per-identity settings want for a track that just started:
/// the ops to apply, and the one line to toast when the sound actually
/// changed because of them.
///
/// The restore is the load-bearing half, and it lives in
/// `shellsong_host::settle`: a setting the new track does not bind goes
/// back to the value the user had chosen before any binding took over,
/// rather than keeping the last bound one (which is what leaves
/// everything quiet after one quiet song).
/// The restore point `Op::Remember` owes `settle`, taken before it
/// applies the setting it has just bound.
///
/// `settle` captures the value to go back to the first time a binding
/// takes over, which happens *on a track change*. `remember(...)`
/// binds and applies in the same breath, to a track that is already
/// playing, so for that track there is no change to capture on: at
/// volume 80, `: remember(album, volume(25%))` then `: skip()` onto
/// another album left `overridden.volume` at `None`, so `settle` saw
/// nothing to put back and the session stayed at 25.
///
/// `get_or_insert` rather than an assignment, for the same reason
/// `settle` guards on `active.is_none()`: remembering twice over must
/// restore to what the user chose, not to the binding in between.
///
/// `volume_now` is `*core.base_volume`, never mpv's live reading, for
/// the reason written up on `track_started`: at a track boundary the
/// live value is mid crossfade fade-out.
pub fn seed_overridden(
    overridden: &mut shellsong_host::Overridden,
    setting: &shellsong::Setting,
    eq_now: String,
    volume_now: f64,
    speed_now: f64,
) {
    match setting {
        shellsong::Setting::Eq(_) => {
            overridden.eq.get_or_insert(eq_now);
        }
        shellsong::Setting::Volume(_) => {
            overridden.volume.get_or_insert(volume_now);
        }
        shellsong::Setting::Speed(_) => {
            overridden.speed.get_or_insert(speed_now);
        }
    }
}

pub fn identity_settings(
    item: &SearchItem,
    bindings: &shellsong_host::Bindings,
    overridden: &mut shellsong_host::Overridden,
    eq_now: String,
    volume_now: f64,
    speed_now: f64,
) -> (Vec<Op>, Option<String>) {
    let wanted = bindings.resolve(&shellsong_host::identity_of(item));
    let mut ops = Vec::new();
    if let Some(name) = shellsong_host::settle(&mut overridden.eq, wanted.eq.clone(), eq_now) {
        ops.push(Op::SetEqPreset(name));
    }
    if let Some(v) = shellsong_host::settle(&mut overridden.volume, wanted.volume, volume_now) {
        ops.push(Op::SetVolume(shellsong::Level::Absolute(v)));
    }
    if let Some(s) = shellsong_host::settle(&mut overridden.speed, wanted.speed, speed_now) {
        ops.push(Op::SetSpeed(s));
    }
    // only when something moved, so a bound album says it once on its
    // first track rather than on all twelve.
    let note = (!ops.is_empty()).then(|| match wanted.summary() {
        summary if summary.is_empty() => "settings restored".to_string(),
        summary => format!("remembered: {summary}"),
    });
    (ops, note)
}

// MOVED_ITEMS_MARKER

#[cfg(test)]
mod identity_settings_tests {
    use super::*;
    use crate::shellsong::Tier;
    use crate::shellsong::{Level, Setting};
    use crate::shellsong_host::{Bindings, Overridden};

    fn song(title: &str, artist: &str) -> SearchItem {
        SearchItem::LocalMusic {
            path: std::path::PathBuf::from(format!("/music/{title}.flac")),
            title: title.to_string(),
            artist: Some(artist.to_string()),
            album: Some("an album".to_string()),
        }
    }

    fn restored_volume(ops: &[Op]) -> Option<f64> {
        ops.iter().find_map(|op| match op {
            Op::SetVolume(Level::Absolute(v)) => Some(*v),
            _ => None,
        })
    }

    /// The restore point must be the level the user *chose*, never
    /// mpv's live reading.
    ///
    /// `settle` captures `volume_now` the first time a binding takes
    /// over and hands it back when the binding stops applying. this
    /// runs at a track boundary, i.e. mid crossfade fade-out, so
    /// reading the live value captured something near zero and the
    /// next unbound track was restored to *that*: silently muted
    /// until you typed `volume(50%)`.
    ///
    /// Written as the two-track sequence because that is the only
    /// shape the bug appears in; a single bound track looks fine.
    #[test]
    fn a_restore_point_taken_mid_fade_mutes_the_next_track() {
        let bound = song("bound", "an artist");
        let plain = song("plain", "another artist");
        let mut bindings = Bindings::default();
        // keyed through the same function the player uses, so a change
        // to how a track identity is spelled cannot quietly unbind
        // this and leave the test passing for the wrong reason.
        let key = shellsong_host::name_at(&shellsong_host::identity_of(&bound), Tier::Track)
            .expect("a titled track has a track identity");
        bindings.remember(Tier::Track, &key, &Setting::Volume(25.0));

        // what the bug did: 0.6 is where a fade-out had the volume
        // when the bound track started.
        let mut overridden = Overridden::default();
        let (_, _) = identity_settings(&bound, &bindings, &mut overridden, "flat".into(), 0.6, 1.0);
        let (ops, _) =
            identity_settings(&plain, &bindings, &mut overridden, "flat".into(), 25.0, 1.0);
        assert_eq!(
            restored_volume(&ops),
            Some(0.6),
            "a transient restore point comes back as the restore"
        );

        // and what the chosen level does instead.
        let mut overridden = Overridden::default();
        let (_, _) =
            identity_settings(&bound, &bindings, &mut overridden, "flat".into(), 80.0, 1.0);
        let (ops, _) =
            identity_settings(&plain, &bindings, &mut overridden, "flat".into(), 25.0, 1.0);
        assert_eq!(restored_volume(&ops), Some(80.0), "back to what was chosen");
    }

    /// `remember` binds a track that is already playing, so `settle`
    /// never gets the track change it would have captured the restore
    /// point on. Seeding is what stands in for it.
    ///
    /// The sequence, which is the only shape it shows up in: at volume
    /// 80, `remember(album, volume(25%))`, then another album. Without
    /// the seed `settle` sees `active == None` for the unbound track
    /// and restores nothing, so 25 is the session's volume from then
    /// on.
    #[test]
    fn remembering_a_volume_leaves_something_to_restore_to() {
        let bound = song("bound", "an artist");
        let mut bindings = Bindings::default();
        let key = shellsong_host::name_at(&shellsong_host::identity_of(&bound), Tier::Album)
            .expect("a track with an album has an album identity");
        bindings.remember(Tier::Album, &key, &Setting::Volume(25.0));

        // what `Op::Remember` does: bind, seed, then apply, which is
        // what makes `base_volume` 25 by the time the next track
        // starts.
        let mut overridden = Overridden::default();
        seed_overridden(
            &mut overridden,
            &Setting::Volume(25.0),
            "flat".into(),
            80.0,
            1.0,
        );

        // `skip()` onto a track of another album.
        let plain = SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/plain.flac"),
            title: "plain".to_string(),
            artist: Some("an artist".to_string()),
            album: Some("another album".to_string()),
        };
        let (ops, _) =
            identity_settings(&plain, &bindings, &mut overridden, "flat".into(), 25.0, 1.0);
        assert_eq!(
            restored_volume(&ops),
            Some(80.0),
            "the unbound track has to go back to the chosen level"
        );
    }

    /// Remembering twice must still restore to what the user chose,
    /// not to the binding in between; the same rule `settle` keeps with
    /// its `active.is_none()` guard.
    #[test]
    fn seeding_twice_keeps_the_first_restore_point() {
        let mut overridden = Overridden::default();
        seed_overridden(
            &mut overridden,
            &Setting::Volume(25.0),
            "flat".into(),
            80.0,
            1.0,
        );
        seed_overridden(
            &mut overridden,
            &Setting::Volume(40.0),
            "flat".into(),
            25.0,
            1.0,
        );
        assert_eq!(overridden.volume, Some(80.0));
    }

    /// And it seeds only the setting that was remembered: an eq
    /// binding must not claim the volume as overridden, or the next
    /// unbound track would be "restored" to a level nothing set.
    #[test]
    fn seeding_touches_only_the_setting_that_was_bound() {
        let mut overridden = Overridden::default();
        seed_overridden(
            &mut overridden,
            &Setting::Eq("night".into()),
            "flat".into(),
            80.0,
            1.25,
        );
        assert_eq!(overridden.eq.as_deref(), Some("flat"));
        assert_eq!(overridden.volume, None);
        assert_eq!(overridden.speed, None);

        seed_overridden(
            &mut overridden,
            &Setting::Speed(1.5),
            "flat".into(),
            80.0,
            1.25,
        );
        assert_eq!(overridden.speed, Some(1.25));
        assert_eq!(overridden.volume, None, "still nobody's business");
    }

    /// `track_started` is the one caller, and it must not read mpv's
    /// live volume at all.
    ///
    /// Pinned by reading the source, because the call needs a live
    /// mpv (`CoreCtx` holds the handle) and the behavioural seam tests
    /// that could reach it are `#[ignore]`d for that reason. the test
    /// above shows what passing a transient costs; this one is the
    /// only available guard that it is not passed.
    ///
    /// Checks the whole function body, not the argument list: the
    /// first draft checked only the call and passed happily when the
    /// transient was moved one line up into the local it reads.
    #[test]
    fn track_started_never_reads_mpvs_live_volume() {
        let src = include_str!("core.rs");
        let at = src
            .find("pub fn track_started(")
            .expect("track_started moved or was renamed");
        let body = &src[at..];
        let end = body.find("\n}\n").expect("an unterminated fn");
        let body = &body[..end];
        assert!(
            !body.contains("current_volume("),
            "track_started reads mpv's live volume, which at a track \
             boundary is mid fade-out and becomes a restore point:\n{body}"
        );
        assert!(
            body.contains("*core.base_volume"),
            "it has to take the chosen level from somewhere:\n{body}"
        );
    }
}

/// Which video a late subtitle may be loaded onto. Its own module
/// rather than joining the seam tests: the fetch itself is three
/// network round trips and none of this needs one, or an mpv.
#[cfg(test)]
mod late_subtitle_tests {
    use super::*;
    use crate::browse::fixtures::test_songs;
    use std::path::PathBuf;

    fn video(path: &str) -> SearchItem {
        SearchItem::LocalVideo {
            path: PathBuf::from(path),
            title: "a film".into(),
        }
    }

    /// Built through the real constructor, not a literal: the tag
    /// being filled in is half of what is under test, so a test that
    /// wrote it by hand would pass with the sender still untagged.
    fn reply_for(path: &str) -> SubtitleOutcome {
        SubtitleOutcome::Ready(SubtitleReady::written_beside(
            std::path::Path::new(path),
            "A.Film.1080p",
            "en",
        ))
    }

    /// A failure rides the same channel, so the same staleness guard
    /// applies to it.
    ///
    /// Reporting a failure for the video you have already moved on
    /// from is no more wanted than loading a subtitle for it, and that
    /// is why `Failed` carries `for_video` at all.
    #[test]
    fn a_failure_for_a_video_you_left_is_dropped_like_a_success_would_be() {
        let failed = SubtitleOutcome::Failed {
            for_video: "/v/a.mkv".to_string(),
            why: "subtitle search failed: 401".to_string(),
        };
        assert_eq!(failed.for_video(), "/v/a.mkv");
        assert!(subtitle_belongs_to_playing(
            &failed,
            Some(&video("/v/a.mkv"))
        ));
        assert!(
            !subtitle_belongs_to_playing(&failed, Some(&video("/v/b.mkv"))),
            "a failure for the previous video must not surface over this one"
        );
        assert!(!subtitle_belongs_to_playing(&failed, None));

        // and the success variant answers the same question the same
        // way, which is the point of one channel.
        assert_eq!(reply_for("/v/a.mkv").for_video(), "/v/a.mkv");
    }

    /// Only one of the four endings is silent, and it is the one that
    /// means what silence used to mean for all of them.
    ///
    /// A refused key, a failed download and an unwritable directory
    /// looked exactly like "nobody has subtitled this film", so a
    /// typo in `opensubtitles_api_key` was indistinguishable from a
    /// film with no subtitles. Reads the source, since the three
    /// failures are inside a spawned worker behind two network round
    /// trips.
    #[test]
    fn every_ending_but_no_results_is_reported() {
        let src = include_str!("core.rs");
        let at = src
            .find("pub fn fire_subtitle_fetch(")
            .expect("fire_subtitle_fetch moved or was renamed");
        let body = &src[at..];
        let body = &body[..body.find("\n}\n").expect("an unterminated fn")];

        for named in ["search failed", "download failed", "couldn't write"] {
            assert!(
                body.contains(named),
                "{named:?} is not reported, so it looks like no subtitles \
                 exist:\n{body}"
            );
        }
        // the no-results arm is the one bare `return`, and it stays
        // that way: saying "no subtitles" on every unsubtitled film is
        // noise, and silence meaning exactly that is the whole fix.
        assert!(
            body.contains("let Some(best) = results.first() else"),
            "the no-results arm moved:\n{body}"
        );
    }

    /// The pairing the guard rests on: one path in, and both the file
    /// the worker wrote and the tag the drain compares come out of it.
    #[test]
    fn a_reply_is_tagged_with_the_video_it_was_written_beside() {
        let SubtitleOutcome::Ready(reply) = reply_for("/v/a.mkv") else {
            panic!("the fixture is a success");
        };
        assert_eq!(reply.for_video, "/v/a.mkv");
        assert_eq!(reply.path, "/v/a.wim-auto.srt");
        assert_eq!(reply.release, "A.Film.1080p");
        assert_eq!(reply.language, "en");
    }

    #[test]
    fn a_reply_for_the_playing_video_is_loaded() {
        let playing = video("/v/a.mkv");
        assert!(subtitle_belongs_to_playing(
            &reply_for("/v/a.mkv"),
            Some(&playing)
        ));
    }

    /// The bug, as the sequence that produces it: start A, start B
    /// before A's three round trips finish, and A's answer arrives
    /// with B loaded. `sub_add` has mpv's `select` flag, so loading it
    /// makes A's subtitle B's active track and toasts A's release.
    #[test]
    fn a_reply_for_the_previous_video_is_not_loaded_onto_this_one() {
        let playing = video("/v/b.mkv");
        assert!(!subtitle_belongs_to_playing(
            &reply_for("/v/a.mkv"),
            Some(&playing)
        ));
    }

    /// The case a plain generation counter would miss: a video
    /// followed by music. Nothing bumps per track, and an audio track
    /// wants no subtitle at all.
    #[test]
    fn a_reply_is_not_loaded_onto_a_track_that_is_not_a_video() {
        let playing = test_songs(1).remove(0);
        assert!(!subtitle_belongs_to_playing(
            &reply_for("/v/a.mkv"),
            Some(&playing)
        ));
    }

    /// The queue ran out while the fetch was in flight; there is no
    /// file loaded to attach anything to.
    #[test]
    fn a_reply_with_nothing_playing_is_not_loaded() {
        assert!(!subtitle_belongs_to_playing(&reply_for("/v/a.mkv"), None));
    }

    /// And that the sender goes through that constructor rather than
    /// a literal of its own, which is the only way a reply can be sent
    /// untagged. Pinned by reading the source because the fetch itself
    /// is three network round trips and needs an api key.
    #[test]
    fn the_sender_builds_its_reply_through_the_constructor() {
        let src = include_str!("core.rs");
        let at = src
            .find("pub fn fire_subtitle_fetch(")
            .expect("fire_subtitle_fetch moved or was renamed");
        let body = &src[at..];
        let body = &body[..body.find("\n}\n").expect("an unterminated fn")];
        assert!(
            body.contains("SubtitleReady::written_beside("),
            "a literal here can be sent with no video tag:\n{body}"
        );
        // narrowed from "`for_video` appears nowhere" when the failure
        // variant arrived, which sets its own tag and must: the
        // invariant was always about the *success* reply, whose tag
        // and written file have to come out of one call so they cannot
        // disagree. a struct literal is what would break that.
        assert!(
            !body.contains("SubtitleReady {"),
            "a hand-built success reply can carry a tag that does not \
             match the file it wrote:\n{body}"
        );
    }
}

/// What the core could not do by itself. Every method has a default
/// that declines with a one-line reason, so a front-end opts in to
/// exactly what it can honour and a new method cannot silently break
/// one. wim honours nearly all of it; shellswim honours what a shell
/// can show and declines the rest by name.
///
/// Passed alongside `CoreCtx` as a second, disjoint borrow: the
/// surface holds the front-end's pane locals, `CoreCtx` holds the
/// core's. See docs/library-seam.md for why this is a trait and not a
/// queue of requests.
pub trait Surface {
    /// Named in every decline, so the message says where the thing it
    /// is refusing does exist.
    fn front_end(&self) -> &'static str;

    /// `Target::Selection`: what is highlighted. wim resolves it the
    /// way its star/download keys do; a front-end with no highlight
    /// should answer with the head of the current result set, which is
    /// where wim's highlight starts.
    fn selection(&self, core: &CoreCtx) -> Option<SearchItem> {
        core.app.result(0).cloned()
    }

    /// `Focus` as the interpreter sees it; `go()` resolves against it.
    fn focus(&self) -> shellsong::Focus {
        shellsong::Focus::Sidebar
    }

    /// Whether a browse view is open, which widens what counts as a
    /// selection and which `go()` target is meant.
    fn browsing(&self) -> bool {
        false
    }

    /// One of the `ViewTarget::is_screen()` targets. The five that are
    /// not screens print into the console and never reach here.
    fn open_screen(&mut self, target: ViewTarget, core: &mut CoreCtx) -> (Dispatch, Report) {
        let _ = core;
        self.decline(&format!("view({})", format!("{target:?}").to_lowercase()))
    }

    fn move_selection(&mut self, step: SelectStep, core: &mut CoreCtx) -> (Dispatch, Report) {
        let _ = (step, core);
        self.decline("selection to move")
    }

    /// `go()` with a browse view open: play from the highlighted row.
    fn go_browse_row(&mut self, core: &mut CoreCtx) -> (Dispatch, Report) {
        let _ = core;
        self.decline("browse row to play from")
    }

    /// An album/playlist/artist opens its track listing rather than
    /// playing; `Action::Play` on one lands here.
    fn open_browse(&mut self, item: &SearchItem, core: &mut CoreCtx) -> (Dispatch, Report) {
        let _ = core;
        self.decline(&format!("page to open {} in", label(item)))
    }

    /// A static track listing as a page: a local album, which has no
    /// server object to fetch.
    fn open_listing(
        &mut self,
        title: &str,
        subtitle: &str,
        tracks: Vec<SearchItem>,
        core: &mut CoreCtx,
    ) -> (Dispatch, Report) {
        let _ = (subtitle, tracks, core);
        self.decline(&format!("page to open {title} in"))
    }

    /// Per-identity ops a newly started track asked for, for the
    /// host to run through its step loop. Dropped by default: a
    /// front-end with no step loop has nothing to do with them.
    fn queue_program(&mut self, ops: Vec<Op>) {
        let _ = ops;
    }

    /// `search()` ran and this front-end has nowhere to draw the
    /// results. wim ignores it: its sidebar *is* the answer. shellswim
    /// prints them once they settle, because a bare count was the
    /// whole answer there and a count tells you nothing.
    ///
    /// Asked for here rather than inferred by the host, which cannot
    /// tell `search(x)` from the query a searching `play(x)` sets on
    /// its way to picking a match, and would echo a list after both.
    fn show_results(&mut self) {}

    /// Which bottom-bar control `go()` would press. `None` means
    /// nothing on the bar is focusable here.
    fn bar_field(&self) -> Option<Field> {
        None
    }

    fn open_crossfade(&mut self) -> (Dispatch, Report) {
        self.decline("crossfade menu")
    }

    /// `go()` on the progress field: open the keyboard scrub drag at
    /// the current position.
    fn open_scrub(&mut self, core: &mut CoreCtx) -> (Dispatch, Report) {
        let _ = core;
        self.decline("scrub drag")
    }

    /// Light a bar control for a moment. Pure feedback; a front-end
    /// with no such affordance ignores it rather than declining,
    /// because the op itself did happen.
    fn flash(&mut self, field: Field) {
        let _ = field;
    }

    /// Whether a standalone play takes over the full player pane.
    fn minimize_player(&mut self, minimize: bool) {
        let _ = minimize;
    }

    /// The queue view's cursor, for the two ops that have to reclamp
    /// it after shortening the queue under it.
    fn queue_cursor(&mut self) -> Option<&mut usize> {
        None
    }

    /// Dropped when an op takes over the screen; see
    /// `Op::closes_console`.
    fn close_console(&mut self) {}

    /// The one-line refusal. Shared so every decline reads the same
    /// and always names where the thing does exist.
    fn decline(&self, what: &str) -> (Dispatch, Report) {
        op_fail(format!("{} has no {what}; wim does", self.front_end()))
    }
}

/// Declines everything, which is what makes it the proof that the op
/// table needs no pane state: `core::tests` applies ops against this.
pub struct Headless;

impl Surface for Headless {
    fn front_end(&self) -> &'static str {
        "this front-end"
    }
}

#[cfg(test)]
mod seam_tests {
    use super::*;
    use crate::mpv;

    /// The refusal a page-less front-end gives for a local album's
    /// listing. `open_listing` itself needs a `CoreCtx` (a live mpv),
    /// so the default body's one line is checked through `decline`; the
    /// full call is `headless_declines_a_local_page_by_name` (ignored).
    #[test]
    fn a_surface_without_pages_declines_a_listing_by_name() {
        let (dispatch, report) = Headless.decline("page to open Record in");
        assert!(matches!(dispatch, Dispatch::Continue));
        match report {
            Report::Failed(text) => assert!(text.contains("page to open Record in"), "{text}"),
            _ => panic!("expected a decline"),
        }
    }
    use crate::browse::fixtures::test_songs;

    /// The whole claim of the library split, as a test: an op applies
    /// with `Headless` in the room, which is a unit struct. There is
    /// no `Focus`, no browse view, no menu flag and no selection
    /// cursor anywhere in these calls, and the ops still work and
    /// still report one line each.
    ///
    /// `#[ignore]` because `CoreCtx` holds a live mpv handle and
    /// spawning one is ~400ms; the repo's convention for a test that
    /// needs mpv (see `mpv::tests`). Run it with
    /// `cargo test --lib seam -- --ignored`.
    #[test]
    #[ignore]
    fn ops_apply_with_no_ui_state_at_all() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        // measured on a desktop that may have a real wim playing:
        // exercise the control path, do not touch the speakers.
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;

        // a transport op: reaches mpv, reports one line, no panes.
        let (dispatch, report) = {
            let mut core = h.ctx(&player);
            (
                apply_op(
                    Op::SetVolume(shellsong::Level::Absolute(55.0)),
                    &mut core,
                    &mut surf,
                ),
                core.console.lines.last().map(|l| l.text.clone()),
            )
        };
        assert_eq!(dispatch, Dispatch::Continue);
        assert_eq!(report.as_deref(), Some("volume: 55%"));

        // a console-only listing: handled entirely in the core, so it
        // is identical in both front-ends.
        {
            let mut core = h.ctx(&player);
            apply_op(Op::View(ViewTarget::Index), &mut core, &mut surf);
        }
        assert!(
            h.console.lines.iter().any(|l| l.text.contains("indexed")),
            "view(index) must print in the core: {:?}",
            h.console.lines
        );

        // a pane op: declined, not crashed and not silently dropped.
        {
            let mut core = h.ctx(&player);
            apply_op(Op::View(ViewTarget::Eq), &mut core, &mut surf);
        }
        let last = h.console.lines.last().expect("a line").clone();
        assert_eq!(
            last.kind,
            crate::shellsong::LineKind::Error,
            "a decline is a failure line: {last:?}"
        );
        assert!(
            last.text.contains("wim"),
            "and it says where the eq is: {}",
            last.text
        );

        // every op reports exactly one line (docs/shellsong.md R9),
        // declines included.
        let before = h.console.lines.len();
        {
            let mut core = h.ctx(&player);
            apply_op(Op::SelectTop, &mut core, &mut surf);
        }
        assert_eq!(
            h.console.lines.len(),
            before + 1,
            "one line per op, no more and no fewer"
        );
    }

    /// A front-end with no pages declines a static listing (a local
    /// album) instead of panicking or silently dropping it.
    #[test]
    #[ignore]
    fn a_surface_with_no_pages_declines_a_static_listing() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        let mut core = h.ctx(&player);
        let (dispatch, report) = surf.open_listing(
            "Record",
            "Band",
            crate::browse::tests::test_songs(3),
            &mut core,
        );
        assert_eq!(dispatch, Dispatch::Continue);
        match report {
            Report::Failed(text) => assert!(text.contains("Record"), "{text}"),
            _ => panic!("a declined listing must report a failure"),
        }
    }

    /// `Env` is built with no pane state either: `Headless` answers
    /// the only two readings it takes from a front-end. Needs no mpv,
    /// so this one is not ignored.
    #[test]
    fn the_env_needs_no_front_end_state() {
        let mut app = app::App::new(crate::search::Corpus::new());
        app.set_query("hex");
        let mut queue = PlayQueue::default();
        queue.reset(test_songs(2));
        let env = shellsong_env(&app, &queue, &Headless, true, Duration::from_secs(3));
        assert_eq!(env.query, "hex");
        assert_eq!(env.queue_len, 2);
        assert_eq!(env.focus, shellsong::Focus::Sidebar);
        assert!(!env.browsing, "a headless front-end is never browsing");
    }

    /// `dry()` describes every op in both binaries, including the ones
    /// a front-end would decline: it lowers to notes and never reaches
    /// the op table at all, so there is nothing to decline.
    #[test]
    fn dry_describes_even_what_a_front_end_would_refuse() {
        let mut program = Program::parse("dry(view(eq))").expect("parses");
        let env = shellsong_env(
            &app::App::new(crate::search::Corpus::new()),
            &PlayQueue::default(),
            &Headless,
            true,
            Duration::ZERO,
        );
        let mut notes = Vec::new();
        loop {
            match program.step(&env) {
                shellsong::Step::Note(t) => notes.push(t),
                shellsong::Step::Done => break,
                other => panic!("dry must only ever emit notes, got {other:?}"),
            }
        }
        let text = notes.join("\n");
        assert!(text.contains("view(eq)"), "{text}");
        assert!(text.contains("viewing eq"), "{text}");
    }

    /// `short_help` is derived from the language's own table, so a
    /// command added to shellsong shows up under `?` with nobody
    /// remembering to add it.
    #[test]
    fn the_short_help_lists_every_command_the_language_has() {
        let lines = short_help();
        let joined = lines.join(" ");
        for expected in ["play", "queue", "volume", "view", "dry", "quit"] {
            assert!(joined.contains(expected), "? must list {expected}");
        }
        let claimed: usize = lines[0]
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .expect("a count on the first line");
        assert_eq!(
            claimed,
            shellsong::help_lines().len(),
            "the count must match the language's own table"
        );
        assert!(
            lines.iter().all(|l| l.chars().count() <= 80),
            "every row has to fit a narrow terminal: {lines:?}"
        );
    }

    /// Everything a `CoreCtx` needs that is not the mpv handle, owned,
    /// so a test can build one without a front-end in sight.
    /// `pub(super)` so sibling test modules can share it rather than
    /// carrying a near-copy; `undo.rs` already has one, which the
    /// audit recorded as wanting exactly this.
    pub(super) struct Harness {
        cfg: config::Config,
        pub(super) app: app::App,
        pub(super) notifications: Notifications,
        pub(super) queue: PlayQueue,
        previous_track: Option<SearchItem>,
        pub(super) cache: Arc<Mutex<CacheIndex>>,
        download_tx: mpsc::Sender<DownloadEvent>,
        _download_rx: mpsc::Receiver<DownloadEvent>,
        downloading: HashSet<String>,
        scrobble: ScrobbleState,
        subtitle_tx: mpsc::Sender<SubtitleOutcome>,
        _subtitle_rx: mpsc::Receiver<SubtitleOutcome>,
        pub(super) console: Console,
        pub(super) now_playing: Option<SearchItem>,
        favorites: favorites::Favorites,
        remote_starred: HashSet<String>,
        lyrics_client: lyrics::Client,
        lyrics_loader: lyrics::Loader,
        track_resolver: TrackResolver,
        star_tx: mpsc::Sender<StarFailed>,
        _star_rx: mpsc::Receiver<StarFailed>,
        base_volume: f64,
        muted: bool,
        crossfade_enabled: bool,
        overridden: shellsong_host::Overridden,
        undo: undo::Recorder,
        between_tracks: BetweenTracks,
        fade_in_started_at: Option<Instant>,
        fade: Option<Ramp>,
        sleep_due: Option<Duration>,
        resume_due: Option<Duration>,
        scan_rx: mpsc::Receiver<library::ScanBatch>,
        _scan_tx: mpsc::Sender<library::ScanBatch>,
        remote_search_tx: mpsc::Sender<RemoteSearchQuery>,
        _remote_search_rx: mpsc::Receiver<RemoteSearchQuery>,
        settle: SearchSettle,
        saved_queues: Vec<String>,
        vars: shellsong::Scope,
        pub(super) bindings: shellsong_host::Bindings,
    }

    impl Harness {
        pub(super) fn new() -> Harness {
            let (download_tx, _download_rx) = mpsc::channel();
            let (subtitle_tx, _subtitle_rx) = mpsc::channel();
            let (_scan_tx, scan_rx) = mpsc::channel();
            let (remote_search_tx, _remote_search_rx) = mpsc::channel();
            let (star_tx, star_rx) = mpsc::channel();
            Harness {
                cfg: config::Config::default(),
                app: app::App::new(crate::search::Corpus::new()),
                notifications: Notifications::default(),
                queue: PlayQueue::default(),
                previous_track: None,
                cache: Arc::new(Mutex::new(CacheIndex::default())),
                download_tx,
                _download_rx,
                downloading: HashSet::new(),
                scrobble: ScrobbleState::default(),
                subtitle_tx,
                _subtitle_rx,
                console: Console::empty(),
                now_playing: Some(test_songs(1).remove(0)),
                favorites: favorites::Favorites::default(),
                remote_starred: HashSet::new(),
                lyrics_client: lyrics::Client::new(),
                lyrics_loader: lyrics::Loader::new(),
                track_resolver: TrackResolver::new(),
                star_tx,
                _star_rx: star_rx,
                base_volume: 100.0,
                muted: false,
                crossfade_enabled: false,
                overridden: shellsong_host::Overridden::default(),
                undo: undo::Recorder::default(),
                between_tracks: BetweenTracks::new(0.0),
                fade_in_started_at: None,
                fade: None,
                sleep_due: None,
                resume_due: None,
                scan_rx,
                _scan_tx,
                remote_search_tx,
                _remote_search_rx,
                settle: SearchSettle::default(),
                saved_queues: Vec::new(),
                vars: shellsong::Scope::default(),
                bindings: shellsong_host::Bindings::default(),
            }
        }

        pub(super) fn ctx<'a>(&'a mut self, player: &'a dyn Player) -> CoreCtx<'a> {
            CoreCtx {
                cfg: &self.cfg,
                player,
                app: &mut self.app,
                notifications: &mut self.notifications,
                queue: &mut self.queue,
                previous_track: &mut self.previous_track,
                cache: &self.cache,
                download_tx: &self.download_tx,
                downloading: &mut self.downloading,
                scrobble: &mut self.scrobble,
                subtitle_tx: &self.subtitle_tx,
                console: &mut self.console,
                now: Duration::from_secs(1),
                now_playing: &self.now_playing,
                favorites: &mut self.favorites,
                remote_starred: &mut self.remote_starred,
                lyrics_client: &self.lyrics_client,
                lyrics_loader: &mut self.lyrics_loader,
                star_tx: &self.star_tx,
                track_resolver: &mut self.track_resolver,
                base_volume: &mut self.base_volume,
                muted: self.muted,
                crossfade_enabled: &mut self.crossfade_enabled,
                overridden: &mut self.overridden,
                undo: &mut self.undo,
                between_tracks: &mut self.between_tracks,
                fade_in_started_at: &mut self.fade_in_started_at,
                fade: &mut self.fade,
                sleep_due: &mut self.sleep_due,
                resume_due: &mut self.resume_due,
                scan_rx: &mut self.scan_rx,
                remote_search_tx: &self.remote_search_tx,
                settle: &mut self.settle,
                saved_queues: &mut self.saved_queues,
                vars: &mut self.vars,
                bindings: &mut self.bindings,
            }
        }
    }

    // ----------------------------------------------- optimistic stars

    /// Writes nowhere, so no test can touch the real favorites file;
    /// starring a local item used to resolve `favorites::save`'s own
    /// path.
    fn star_nowhere(_: &favorites::Favorites) -> anyhow::Result<()> {
        Ok(())
    }

    /// A server that cannot be reached is named, not quietly dropped.
    ///
    /// `open_starred` built its clients with
    /// `filter_map(|nav| client_for(nav, live).ok())`, throwing away
    /// the error `client_for` returns a `Result` specifically to
    /// preserve (its own doc: "connection failed with no cause is a
    /// worse error than the one this replaced"). So an unreadable
    /// `password_file` showed a short starred list and said nothing.
    #[test]
    fn a_starred_server_that_cannot_be_built_is_reported() {
        let mut loader = browse::Loader::default();
        let favorites = favorites::Favorites::default();
        let nav = config::NavidromeConfig {
            url: "https://example.invalid".to_string(),
            username: "u".to_string(),
            password: None,
            // nothing is at this path, so `client_for` fails the way a
            // typo'd or agenix-unmounted secret fails.
            password_file: Some("/nonexistent/wim-test-secret".to_string()),
            max_bitrate_kbps: None,
            transcode_format: None,
        };

        let (_view, warnings) = open_starred(&mut loader, &[nav], &favorites, &[]);
        assert_eq!(warnings.len(), 1, "one server, one reason: {warnings:?}");
        assert!(
            warnings[0].contains("example.invalid"),
            "it has to name which server: {warnings:?}"
        );

        // and a configuration with nothing to reach says nothing.
        let (_view, quiet) = open_starred(&mut loader, &[], &favorites, &[]);
        assert!(quiet.is_empty());
    }

    /// A local star that cannot be written goes back, and says why.
    ///
    /// It used to `let _ =` the save, so the star stayed lit for the
    /// whole session and was simply gone next launch. The remote arm
    /// has always reverted and reported, through `StarFailed`; the
    /// file is the source of truth here exactly as the server is
    /// there, so the two now agree.
    #[test]
    fn a_local_star_that_cannot_be_saved_is_reverted_and_reported() {
        fn refuse(_: &favorites::Favorites) -> anyhow::Result<()> {
            Err(anyhow::anyhow!("read-only file system"))
        }
        let (star_tx, _star_rx) = mpsc::channel();
        let mut favorites = favorites::Favorites::default();
        let mut starred = HashSet::new();
        let item = SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/a.flac"),
            title: "a".into(),
            artist: None,
            album: None,
        };

        let why = toggle_star(&item, &mut favorites, &mut starred, &star_tx, refuse)
            .expect_err("a refused write is a refusal");
        assert!(why.contains("read-only"), "it has to say why: {why}");
        assert_eq!(
            favorites.paths().count(),
            0,
            "the star is still set, so the ui shows one that will not survive"
        );

        // and the same flip succeeds when the write does.
        assert!(
            toggle_star(&item, &mut favorites, &mut starred, &star_tx, star_nowhere)
                .expect("a writable store stars it"),
        );
        assert_eq!(favorites.paths().count(), 1);
    }

    /// The point of the change: the local set flips before any network
    /// call can have answered, so the next frame already shows it.
    /// This used to be a round trip on the keypress.
    #[test]
    fn starring_a_remote_song_flips_the_set_without_waiting() {
        let (star_tx, _star_rx) = mpsc::channel();
        let mut favorites = favorites::Favorites::default();
        let mut starred = HashSet::new();
        let item = test_songs(1).remove(0);
        let crate::search::SearchItem::Song { id, .. } = &item else {
            panic!("expected a song");
        };
        let id = id.clone();

        let now = toggle_star(&item, &mut favorites, &mut starred, &star_tx, star_nowhere)
            .expect("a song can be starred");
        assert!(now, "it reports the new state at once");
        assert!(starred.contains(&id), "and the set already holds it");

        let now = toggle_star(&item, &mut favorites, &mut starred, &star_tx, star_nowhere)
            .expect("and unstarred");
        assert!(!now);
        assert!(!starred.contains(&id));
    }

    /// A refusal has to be reportable: the sender carries which way the
    /// flip went, because the id alone cannot say how to undo it.
    #[test]
    fn a_refusal_carries_enough_to_undo_the_flip() {
        let failed = StarFailed {
            id: "s1".into(),
            wanted: true,
            error: "502".into(),
        };
        let mut starred = HashSet::from(["s1".to_string()]);
        // what both binaries' drains do.
        if failed.wanted {
            starred.remove(&failed.id);
        } else {
            starred.insert(failed.id.clone());
        }
        assert!(!starred.contains("s1"), "a refused star is taken back");

        let failed = StarFailed {
            id: "s2".into(),
            wanted: false,
            error: "502".into(),
        };
        let mut starred: HashSet<String> = HashSet::new();
        if failed.wanted {
            starred.remove(&failed.id);
        } else {
            starred.insert(failed.id.clone());
        }
        assert!(starred.contains("s2"), "a refused unstar is put back");
    }

    /// Local files are a file write, not a round trip, so they stay
    /// synchronous and must keep working unchanged.
    #[test]
    fn a_local_file_still_toggles_synchronously() {
        let (star_tx, _star_rx) = mpsc::channel();
        let mut favorites = favorites::Favorites::default();
        let mut starred = HashSet::new();
        let item = crate::search::SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/a.flac"),
            title: "a".into(),
            artist: None,
            album: None,
        };
        assert!(toggle_star(&item, &mut favorites, &mut starred, &star_tx, star_nowhere).unwrap());
        assert!(starred.is_empty(), "a local star is not a remote one");
    }

    #[test]
    fn only_tracks_can_be_starred() {
        let (star_tx, _star_rx) = mpsc::channel();
        let mut favorites = favorites::Favorites::default();
        let mut starred = HashSet::new();
        let item = crate::search::SearchItem::Playlist {
            id: "p1".into(),
            name: "mix".into(),
            client: crate::browse::tests::test_client(),
        };
        assert!(toggle_star(&item, &mut favorites, &mut starred, &star_tx, star_nowhere).is_err());
    }

    // ------------------------------------------- the enqueue resolver

    /// The commonest action must not pay a frame for a thread: a
    /// single song is already its own track list, so it resolves
    /// instantly and the caller queues it in the same keypress.
    #[test]
    fn a_single_song_resolves_without_a_request() {
        let mut r = TrackResolver::new();
        let song = test_songs(1).remove(0);
        match r.request(&song, Intent::Back) {
            Resolution::Ready(tracks) => assert_eq!(tracks.len(), 1),
            Resolution::Fetching(_) => panic!("a song needs no round trip"),
        }
    }

    #[test]
    fn a_local_file_resolves_without_a_request() {
        let mut r = TrackResolver::new();
        let item = crate::search::SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/a.flac"),
            title: "a".into(),
            artist: None,
            album: None,
        };
        assert!(matches!(
            r.request(&item, Intent::Back),
            Resolution::Ready(_)
        ));
    }

    /// An album needs a round trip, so the keypress returns at once
    /// with something to say rather than blocking on it.
    #[test]
    fn an_album_is_fetched_and_names_what_it_is_waiting_on() {
        let mut r = TrackResolver::new();
        let album = crate::search::SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "bladee".into(),
            client: crate::browse::tests::test_client(),
        };
        match r.request(&album, Intent::Back) {
            Resolution::Fetching(label) => assert_eq!(label, "crest"),
            Resolution::Ready(_) => panic!("an album is a round trip"),
        }
    }

    /// The bug this resolver shipped with, and the reason the guard
    /// counts queue replacements instead of requests.
    ///
    /// Queueing is additive: asking for two albums in a row means
    /// both. A per-request counter made the second request supersede
    /// the first, so the first album's tracks were dropped on arrival
    /// and nothing said so. Queueing an artist then an album is the
    /// realistic way in, since the artist fan-out is slow enough to
    /// still be running.
    /// Half one: asking for a second thing must not disown the
    /// first. Asserted on the epoch rather than by polling, because
    /// `request` spawns a real worker whose reply would race anything
    /// this test staged; the epoch is the whole mechanism, so it is
    /// also the honest thing to assert on.
    #[test]
    fn requesting_does_not_supersede_an_earlier_request() {
        let mut r = TrackResolver::new();
        let album = crate::search::SearchItem::Album {
            id: "al1".into(),
            name: "first".into(),
            artist: "a".into(),
            client: crate::browse::tests::test_client(),
        };
        let before = r.epoch();
        r.request(&album, Intent::Back);
        r.request(&album, Intent::Back);
        assert_eq!(
            r.epoch(),
            before,
            "a request that bumped the epoch would drop every batch \
             still in flight, which for queueing means losing tracks \
             the user asked for"
        );
    }

    /// Half two: and `poll` hands both of them over, in order.
    #[test]
    fn two_batches_at_the_current_epoch_both_arrive() {
        let mut r = TrackResolver::new();
        let at = r.epoch();
        r.deliver(at, Some(0), Intent::Back, test_songs(3));
        r.deliver(at, Some(1), Intent::Back, test_songs(2));
        let landed: Vec<usize> = std::iter::from_fn(|| r.poll())
            .map(|(_, _, tracks)| tracks.unwrap().len())
            .collect();
        assert_eq!(
            landed,
            vec![3, 2],
            "both requests were asked for, so both must land, in order"
        );
    }

    /// And the half the test above could not state, because delivering
    /// in order over a fifo channel proves nothing about it: the
    /// workers finish in whatever order the network answers, and every
    /// queue-bound batch mutates the one queue. So an early arrival
    /// waits for the ticket in front of it, which is what makes
    /// `add_to_queue(front, a)` then `(front, b)` land the same way
    /// round every run instead of by thread-completion order.
    #[test]
    fn a_batch_that_answered_early_waits_for_the_one_asked_for_first() {
        let mut r = TrackResolver::new();
        let at = r.epoch();
        // the second request is the one that answers first.
        r.deliver(at, Some(1), Intent::Front, test_songs(2));
        assert!(
            r.poll().is_none(),
            "applying the second batch first is the nondeterministic order"
        );
        r.deliver(at, Some(0), Intent::Front, test_songs(3));
        let landed: Vec<usize> = std::iter::from_fn(|| r.poll())
            .map(|(_, _, tracks)| tracks.unwrap().len())
            .collect();
        assert_eq!(
            landed,
            vec![3, 2],
            "request order, not arrival order; and the held one is not lost"
        );
    }

    /// The hazard the ordering introduces, since a ticket that never
    /// arrives would stall every batch behind it forever. The only
    /// worker that gives up without sending is one `invalidate`
    /// disowned, so `invalidate` forgets the outstanding tickets too:
    /// queue an artist, clear the queue, queue an album, and the album
    /// must not wait on the fan-out that was cancelled.
    #[test]
    fn invalidate_leaves_nothing_waiting_on_a_ticket_that_is_not_coming() {
        let mut r = TrackResolver::new();
        r.request(&album_item("first"), Intent::Back);
        r.request(&album_item("second"), Intent::Back);
        r.invalidate();
        let (next, waiting_for) = r.tickets();
        assert_eq!(
            next, waiting_for,
            "both outstanding tickets were disowned, so neither is waited on"
        );

        r.deliver(r.epoch(), Some(next), Intent::Back, test_songs(2));
        assert!(
            r.poll().is_some(),
            "a batch asked for after the clear is stuck behind a cancelled one"
        );
    }

    fn album_item(name: &str) -> crate::search::SearchItem {
        crate::search::SearchItem::Album {
            id: "al1".into(),
            name: name.into(),
            artist: "a".into(),
            client: crate::browse::tests::test_client(),
        }
    }

    /// Replacing or emptying the queue has to disown what is in
    /// flight, or a batch resolved against the old queue lands in the
    /// new one. The only thing that bumps the epoch.
    #[test]
    fn invalidate_disowns_a_batch_in_flight() {
        let mut r = TrackResolver::new();
        let before = r.epoch();
        r.invalidate();
        r.deliver(before, Some(0), Intent::Back, test_songs(2));
        assert!(r.poll().is_none());
    }

    /// And it disowns *every* one of them, not just the newest: the
    /// point of dropping the per-request bump is that several can be
    /// outstanding at once, so clearing the queue has to clear them
    /// all.
    #[test]
    fn invalidate_disowns_every_batch_in_flight_not_just_the_last() {
        let mut r = TrackResolver::new();
        let before = r.epoch();
        r.invalidate();
        r.deliver(before, Some(0), Intent::Back, test_songs(2));
        r.deliver(before, Some(1), Intent::Front, test_songs(4));
        assert!(r.poll().is_none());
    }

    /// The two measured facts `silence_url` rests on, against a real
    /// mpv, so an mpv or ffmpeg upgrade cannot quietly change either.
    ///
    /// `#[ignore]` per the repo convention for anything needing mpv
    /// (~400ms to spawn): `cargo test --lib seam -- --ignored`.
    #[test]
    #[ignore]
    fn mpv_loads_a_silence_but_misreports_its_length() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        // never the user's speakers, same as the other mpv test here.
        let _ = player.set_property("ao", serde_json::json!("null"));
        let _ = player.set_property("vo", serde_json::json!("null"));

        player
            .load_file(&silence_url(600))
            .expect("mpv accepts the lavfi source as a file");

        // it has to actually become the playing file, not merely be
        // accepted: a source mpv fails to open would leave the queue
        // holding an entry that never plays.
        let mut loaded = false;
        for _ in 0..50 {
            if player
                .get_property("audio-codec-name")
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .is_some()
            {
                loaded = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(40));
        }
        assert!(loaded, "the silence never became the playing file");

        // the lie, pinned. mpv reports ~1s whatever `d` says, at every
        // spelling tried, which is why anything drawing the length of
        // a silence must read `Silence { secs }` instead.
        //
        // polled, not read once: the codec name arrives before the
        // duration does, and this read came back empty once with a
        // dozen other mpv instances on the machine, which is a flake
        // and not a finding.
        let mut reported = None;
        for _ in 0..50 {
            reported = player
                .get_property("duration")
                .ok()
                .and_then(|v| v.as_f64());
            if reported.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(40));
        }
        let reported = reported.expect("a duration is reported, it is just wrong");
        assert!(
            reported < 600.0 * 0.5,
            "mpv reported {reported}s for a 600s silence; if this now \
             matches, the scrubber may read mpv's duration again"
        );
    }

    /// The undo hook, end to end against the real `apply_op` and a
    /// real mpv: `apply_op` is the only place that records, so this is
    /// the only way to find out whether it does.
    ///
    /// `#[ignore]` for the same reason as the test above (~400ms to
    /// spawn mpv): `cargo test --lib seam -- --ignored`.
    #[test]
    #[ignore]
    fn an_op_is_recorded_once_and_undoing_it_puts_the_state_back() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;

        // nothing recorded yet, so there is nothing to undo and it
        // says so rather than silently doing nothing.
        {
            let mut core = h.ctx(&player);
            apply_op(Op::Undo, &mut core, &mut surf);
        }
        assert!(
            h.console
                .lines
                .last()
                .unwrap()
                .text
                .contains("nothing to undo"),
            "{:?}",
            h.console.lines
        );

        {
            let mut core = h.ctx(&player);
            apply_op(Op::SetGap(Some(10.0)), &mut core, &mut surf);
        }
        assert_eq!(h.between_tracks.gap_secs(), 10.0);
        // root (the state before) plus the one op.
        assert_eq!(h.undo.len(), 2, "one op, one node");

        {
            let mut core = h.ctx(&player);
            apply_op(Op::Undo, &mut core, &mut surf);
        }
        assert_eq!(h.between_tracks.gap_secs(), 0.0, "undo put the gap back");
        assert_eq!(h.undo.len(), 2, "undo walks the tree, it does not grow it");

        {
            let mut core = h.ctx(&player);
            apply_op(Op::Redo, &mut core, &mut surf);
        }
        assert_eq!(
            h.between_tracks.gap_secs(),
            10.0,
            "and redo walks back down"
        );
        assert_eq!(h.undo.len(), 2);
    }

    /// The parity bug `track_started` exists to close: `play(x)`
    /// went through `start_session`, which fired the subtitle,
    /// download and scrobble hooks and **not** per-identity settings,
    /// while advancing to the very same track did fire them. so a
    /// bound eq applied when a track arrived on its own and not when
    /// you asked for it by name.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn starting_a_session_applies_a_bound_eq_like_advancing_does() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let track = test_songs(1).remove(0);
        // bind an eq to this track's identity, the way `remember`
        // does.
        let id = shellsong_host::identity_of(&track);
        let tier = shellsong::Tier::Track;
        let name = shellsong_host::name_at(&id, tier).expect("a song has a track identity");
        h.bindings
            .remember(tier, &name, &shellsong::Setting::Eq("rock".to_string()));

        // through `start_session`, which is the path that had the
        // bug; calling `track_started` directly would pass even with
        // the call site gutted, which is how this test was wrong on
        // its first draft.
        let mut surf = Capturing::default();
        {
            let mut core = h.ctx(&player);
            start_session(vec![track], false, &mut core, &mut surf).expect("session starts");
        }
        assert!(
            surf.queued
                .iter()
                .any(|op| matches!(op, Op::SetEqPreset(n) if n == "rock")),
            "play() has to apply a bound eq, same as advancing does: {:?}",
            surf.queued
        );
    }

    /// The wiring and not just the rule: `Op::Remember` has to take
    /// the restore point itself, because the track change `settle`
    /// would have taken it on never comes for a track already playing.
    ///
    /// Through `apply_op` and then the real track-change hook, because
    /// a test that called `seed_overridden` by hand would pass with
    /// the op arm never calling it, which is this repo's recurring way
    /// of pinning a function and not its wiring.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn remembering_a_volume_restores_it_on_the_next_unbound_album() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        h.base_volume = 80.0;
        let bound = test_songs(1).remove(0);
        h.now_playing = Some(bound);

        let mut surf = Capturing::default();
        {
            let mut core = h.ctx(&player);
            apply_op(
                Op::Remember {
                    tier: shellsong::Tier::Album,
                    setting: shellsong::Setting::Volume(25.0),
                },
                &mut core,
                &mut surf,
            );
        }
        assert_eq!(
            h.base_volume, 25.0,
            "remember applies as well as binds, which is what makes 25 \
             the level the next track measures against"
        );

        // `skip()` onto a track of another album, through the hook the
        // advance itself uses.
        let other = crate::search::SearchItem::Song {
            id: "other-1".into(),
            title: "another song".into(),
            artist: "artist".into(),
            album: "another album".into(),
            client: crate::browse::tests::test_client(),
        };
        let started = {
            let mut core = h.ctx(&player);
            track_started(&other, &mut core)
        };
        assert!(
            started
                .ops
                .iter()
                .any(|op| matches!(op, Op::SetVolume(shellsong::Level::Absolute(v)) if *v == 80.0)),
            "the unbound album has to go back to 80; staying at 25 is the \
             bug, and it lasts the session: {:?}",
            started.ops
        );
    }

    /// `go_to_previous` fired three of the five track-start hooks by
    /// hand, which is the same parity bug as the test above: skip back
    /// onto a bound track and none of its eq, volume or speed applied,
    /// and with crossfade on the volume stayed wherever the fade-out
    /// ramp last wrote it for the whole track.
    ///
    /// Through `Op::SkipBack` rather than `track_started`, because
    /// calling the hook directly would pass with the call site still
    /// firing three by hand; that is how the test above was wrong on
    /// its first draft.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn skipping_back_applies_the_previous_tracks_bound_eq() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();

        let songs = test_songs(2);
        let (prev, current) = (songs[0].clone(), songs[1].clone());
        let tier = shellsong::Tier::Track;
        let name = shellsong_host::name_at(&shellsong_host::identity_of(&prev), tier)
            .expect("a song has a track identity");
        h.bindings
            .remember(tier, &name, &shellsong::Setting::Eq("rock".to_string()));
        h.queue.reset(vec![current]);
        h.previous_track = Some(prev);

        let mut surf = Capturing::default();
        {
            let mut core = h.ctx(&player);
            apply_op(Op::SkipBack, &mut core, &mut surf);
        }
        assert!(
            surf.queued
                .iter()
                .any(|op| matches!(op, Op::SetEqPreset(n) if n == "rock")),
            "skip-back has to apply what the track it goes back to is \
             bound to, same as advancing onto it does: {:?}",
            surf.queued
        );
    }

    /// `lyrics::Loader::invalidate` had no production caller at all,
    /// and the `#[cfg_attr(not(test), allow(dead_code))]` on the impl
    /// is why nothing flagged it. The symptom is the pane opening
    /// unprompted: press the lyrics key three seconds before a track
    /// ends, let it auto-advance, and lrclib's answer opens the pane
    /// over the next track.
    ///
    /// Asserted through the hook rather than on the loader on its own,
    /// which `lyrics::tests` already covers; the missing half was
    /// nobody calling it.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn a_track_change_disowns_an_in_flight_lyrics_fetch() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        // what the lyrics key and `view(lyrics)` both do.
        h.lyrics_loader
            .request(&h.lyrics_client, "crest", "bladee", "crest", "crest", None);
        assert_eq!(
            h.lyrics_loader.pending(),
            Some("crest"),
            "the fetch has to be in flight for this to say anything"
        );

        let next = test_songs(1).remove(0);
        {
            let mut core = h.ctx(&player);
            track_started(&next, &mut core);
        }
        assert_eq!(
            h.lyrics_loader.pending(),
            None,
            "the fetch outlived the track it was asked for, so its \
             answer will open the pane over the next one"
        );
    }

    /// A `Surface` that records the per-identity ops handed to it, so
    /// the hook can be checked where it is actually wired.
    #[derive(Default)]
    struct Capturing {
        queued: Vec<Op>,
    }

    impl Surface for Capturing {
        fn front_end(&self) -> &'static str {
            "a test"
        }
        fn queue_program(&mut self, ops: Vec<Op>) {
            self.queued.extend(ops);
        }
    }

    /// The end-of-playlist decision, which is the part both
    /// front-ends share. shellswim did not make it at all before: mpv
    /// going idle was unobserved, so a finished queue left the bar
    /// showing a track that had stopped.
    #[test]
    fn a_drained_queue_clears_unless_loop_all_has_a_session() {
        assert_eq!(
            drain_decision(0, LoopMode::Off, false),
            Decision::Clear,
            "loop off: the queue is over"
        );
        assert_eq!(
            drain_decision(0, LoopMode::One, false),
            Decision::Clear,
            "loop one is mpv's own loop-file and does not replay a queue"
        );
        assert_eq!(drain_decision(0, LoopMode::All, false), Decision::Restart);
        assert_eq!(
            drain_decision(0, LoopMode::All, true),
            Decision::Clear,
            "loop all with nothing to replay has to clear, not restart from nothing"
        );
    }

    /// The guard that keeps a *stale* idle report from clearing a
    /// queue that just got refilled. It lives inside the shared
    /// function rather than at each call site, because a guard every
    /// caller has to remember is one a caller will forget -- which is
    /// how shellswim came to have no end-of-playlist handling at all.
    #[test]
    fn a_stale_idle_report_leaves_a_live_queue_alone() {
        for mode in [LoopMode::Off, LoopMode::One, LoopMode::All] {
            assert_eq!(
                drain_decision(3, mode, false),
                Decision::Stale,
                "{mode:?} acted on a stale report"
            );
        }
    }

    /// The bar's controls are commands, and this is the one table
    /// that says which. Both enter-on-the-bar (`Op::Go`) and the
    /// click/keypress path (`main::activate_transport`) read it, so
    /// the two cannot drift the way they had: `activate_transport`
    /// used to reimplement six of these against mpv directly.
    #[test]
    fn bar_controls_are_ops_or_frontend_interactions() {
        use crate::ui::controlsbar::FIELDS;
        for field in FIELDS {
            let op = op_for_field(field);
            if matches!(field, Field::Progress | Field::Crossfade) {
                assert!(
                    op.is_none(),
                    "the scrubber and crossfade menu are front-end interactions: {op:?}"
                );
            } else {
                assert!(op.is_some(), "{field:?} has no command behind it");
            }
        }
    }

    #[test]
    fn transport_buttons_and_equalizer_map_to_their_real_actions() {
        assert!(matches!(op_for_field(Field::Previous), Some(Op::SkipBack)));
        assert!(matches!(op_for_field(Field::Next), Some(Op::SkipNext(1))));
        assert!(matches!(
            op_for_field(Field::Eq),
            Some(Op::View(ViewTarget::Eq))
        ));
        assert!(op_for_field(Field::Crossfade).is_none());
    }

    /// Pressing a bar control has to land in the undo tree, which is
    /// the other thing routing it through an op buys. Asserted on the
    /// mapping plus `classify`, since the click itself is main.rs's.
    #[test]
    fn a_bar_control_is_undoable() {
        use crate::ui::controlsbar::FIELDS;
        for field in FIELDS {
            let Some(op) = op_for_field(field) else {
                continue;
            };
            // `View(Eq)` opens a menu and is correctly not an edit;
            // every other bar control changes playback state.
            let expected = if field == Field::Eq {
                undo::Reversibility::Ignored
            } else {
                undo::Reversibility::Restorable
            };
            assert_eq!(undo::classify(&op), expected, "{field:?}");
        }
    }

    /// The claim the suspend flag exists for: twelve of `run_op`'s
    /// arms go through `dispatch_action`, which records on its own for
    /// a keypress, so a delegated op has to come out as one row rather
    /// than two.
    #[test]
    #[ignore]
    fn a_delegated_op_is_one_row_not_two() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        {
            let mut core = h.ctx(&player);
            // `SetLoop` is one of the twelve: the arm calls
            // `dispatch_action(Action::SetLoop(..))`.
            apply_op(Op::SetLoop(LoopMode::All), &mut core, &mut surf);
        }
        assert_eq!(h.app.loop_mode, LoopMode::All);
        assert_eq!(h.undo.len(), 2, "root plus one row, not two rows");
    }

    /// And a keypress that never goes near an op is recorded, which is
    /// the gap this closes.
    ///
    /// `Queued` rather than `SetLoop`, which is how the root-planting
    /// bug above was found: `app.handle_key` flips `loop_mode` *before*
    /// producing that action, so `SetLoop`'s arm only tells mpv about a
    /// change `App` already has. `Queued` carries its own mutation, so
    /// it actually exercises the hook.
    #[test]
    #[ignore]
    fn a_keypress_action_is_recorded_on_its_own() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;

        // the host plants the root before reading any key; without it
        // nothing on this path records at all.
        {
            let core = h.ctx(&player);
            let root = undo::Snapshot::capture(&core);
            let now = core.now;
            core.undo.plant(root, now);
        }
        let before = h.queue.entries().len();

        {
            let mut core = h.ctx(&player);
            dispatch_action(
                Action::Queued(test_songs(1).remove(0)),
                &mut core,
                &mut surf,
            );
        }
        assert_eq!(h.queue.entries().len(), before + 1, "the track queued");
        assert_eq!(h.undo.len(), 2, "the keyboard path records too");

        {
            let mut core = h.ctx(&player);
            apply_op(Op::Undo, &mut core, &mut surf);
        }
        assert_eq!(
            h.queue.entries().len(),
            before,
            "and undo took the track back out"
        );
    }

    /// A failed op changed nothing, so recording it would put a row in
    /// the tree that undoes to the state it is already in.
    #[test]
    #[ignore]
    fn a_failed_op_is_not_recorded() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        {
            let mut core = h.ctx(&player);
            // an eq preset that does not exist: resolved in memory
            // against the config, so this fails without touching a
            // socket or the disk.
            apply_op(Op::SetEqPreset("nope".into()), &mut core, &mut surf);
        }
        assert!(
            h.console
                .lines
                .last()
                .unwrap()
                .text
                .contains("no eq preset"),
            "the op has to actually fail for this to mean anything: {:?}",
            h.console.lines
        );
        // one node is the *root*, the state the session was in; what
        // must not appear is a second node for an op that changed
        // nothing, which would undo to the state it is already in.
        assert_eq!(h.undo.len(), 1, "{:?}", h.console.lines);
        {
            let mut core = h.ctx(&player);
            apply_op(Op::Undo, &mut core, &mut surf);
        }
        assert!(
            h.console
                .lines
                .last()
                .unwrap()
                .text
                .contains("nothing to undo"),
            "at the root, so there is nothing behind it: {:?}",
            h.console.lines
        );
    }

    const GAP: Duration = Duration::from_secs(10);

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn a_gap_begins_at_the_held_end_and_releases_when_it_is_up() {
        let mut g = BetweenTracks::new(0.0);
        let t0 = Instant::now();
        assert_eq!(g.tick(false, GAP, true, t0), None, "mid-track, nothing");
        assert_eq!(g.tick(true, GAP, true, t0), Some(GapAction::Begin));
        assert_eq!(g.tick(true, GAP, true, at(t0, 5)), None, "still holding");
        assert_eq!(
            g.tick(true, GAP, true, at(t0, 10)),
            Some(GapAction::Release)
        );
        assert!(!g.holding());
    }

    /// The latch, and the reason it exists. `Release` sends
    /// `playlist-next`, but `eof-reached` stays true until mpv's own
    /// property change lands a frame or two later. Without the latch
    /// that stale `true` starts a second gap at once and every track
    /// gets two of them.
    #[test]
    fn a_stale_eof_after_release_does_not_start_a_second_gap() {
        let mut g = BetweenTracks::new(0.0);
        let t0 = Instant::now();
        g.tick(true, GAP, true, t0);
        assert_eq!(
            g.tick(true, GAP, true, at(t0, 10)),
            Some(GapAction::Release)
        );
        // mpv has not caught up yet: still reporting the old end.
        assert_eq!(g.tick(true, GAP, true, at(t0, 10)), None);
        assert_eq!(g.tick(true, GAP, true, at(t0, 11)), None);
        // and once it has, the next track's end gaps normally.
        g.tick(false, GAP, true, at(t0, 12));
        assert_eq!(g.tick(true, GAP, true, at(t0, 20)), Some(GapAction::Begin));
    }

    /// The end of the queue stays the end of the queue: holding there
    /// would wait out a gap and then skip into nothing, and mpv under
    /// `keep-open` never goes idle, so the end-of-playlist path would
    /// never run either.
    #[test]
    fn the_last_track_does_not_gap() {
        let mut g = BetweenTracks::new(0.0);
        assert_eq!(g.tick(true, GAP, false, Instant::now()), None);
        assert!(!g.holding());
    }

    /// `gap(off)` drops a hold being waited out rather than letting
    /// it expire: "off" must mean off, not "off after this one".
    #[test]
    fn turning_the_gap_off_drops_a_hold_in_progress() {
        let mut g = BetweenTracks::new(10.0);
        let t0 = Instant::now();
        assert_eq!(g.tick(true, GAP, true, t0), Some(GapAction::Begin));
        assert!(g.holding());
        assert!(g.set_gap(0.0), "it says it dropped one");
        assert!(!g.holding());
        assert_eq!(g.gap_secs(), 0.0);
    }

    /// And it says so only when it did, because that report is what
    /// earns `Op::SetGap`'s unpause.
    #[test]
    fn turning_an_idle_gap_off_drops_nothing() {
        let mut g = BetweenTracks::new(10.0);
        assert!(!g.set_gap(0.0), "nothing was being waited out");
        // and off while already off is not a drop either.
        assert!(!g.set_gap(0.0));

        // a length that is not zero never drops a hold, however long.
        let mut g = BetweenTracks::new(10.0);
        g.tick(true, GAP, true, Instant::now());
        assert!(g.holding());
        assert!(!g.set_gap(90.0), "a longer gap is not off");
        assert!(g.holding());
    }

    /// The wiring: `gap(off)` must not start playback the user paused
    /// by hand.
    ///
    /// The op unpaused whenever the resulting gap was zero, holding or
    /// not, so pausing a track and then typing `gap(off)` (or
    /// `gap(0)`, or `gap(off)` twice) resumed it. The unpause belongs
    /// to the hold alone: mpv pauses itself at a held end and stays
    /// paused, which is the only state that needs letting go of.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn turning_the_gap_off_does_not_unpause_a_paused_track() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;

        let paused = |player: &mpv::Mpv| {
            player
                .get_property(mpv::PROP_PAUSE)
                .expect("mpv reports its own pause flag")
                .as_bool()
                .expect("a boolean")
        };
        player.set_pause(true).expect("mpv pauses while idle");
        assert!(paused(&player), "the fixture has to start paused");

        {
            let mut core = h.ctx(&player);
            apply_op(Op::SetGap(None), &mut core, &mut surf);
        }
        assert!(
            paused(&player),
            "gap(off) with nothing being waited out resumed playback"
        );

        // the positive control, and the case the unpause is for: a
        // hold *is* being waited out, so dropping it has to let mpv go.
        h.between_tracks = BetweenTracks::new(10.0);
        h.between_tracks.tick(true, GAP, true, Instant::now());
        assert!(h.between_tracks.holding(), "staged a gap to drop");
        {
            let mut core = h.ctx(&player);
            apply_op(Op::SetGap(None), &mut core, &mut surf);
        }
        assert!(
            !paused(&player),
            "dropping a hold has to unpause, or the gap is also the end"
        );
    }

    /// The gap length lives with the hold and the keep-open toggle
    /// because they are one mechanism; both front-ends had their own
    /// copy of the toggle before `step` existed.
    #[test]
    fn the_gap_length_round_trips() {
        let mut g = BetweenTracks::new(10.0);
        assert_eq!(g.gap_secs(), 10.0);
        g.set_gap(90.0);
        assert_eq!(g.gap_secs(), 90.0);
        // negative is nonsense, not a reverse gap.
        g.set_gap(-5.0);
        assert_eq!(g.gap_secs(), 0.0);
    }

    /// A dropped `keep-open` write is retried, because `keep_open` is
    /// the memo of what mpv has been *told*, not of what was wanted.
    ///
    /// `step` recorded the write unconditionally, so one failed ipc
    /// message of `false` left `keep-open` pinned on for good: mpv
    /// then never goes idle, and `idle-active` going quiet takes
    /// end-of-playlist and loop-all with it for the rest of the
    /// session. the write itself needs a live mpv, so the memo rule is
    /// split out and tested here; `step` is three lines around it.
    #[test]
    fn a_failed_keep_open_write_is_retried_next_frame() {
        let mut g = BetweenTracks::new(10.0);
        assert!(g.needs_keep_open(true), "mpv has not been told anything");

        g.keep_open_written(true, false);
        assert!(
            g.needs_keep_open(true),
            "a refused write must leave the memo alone, or it never retries"
        );

        g.keep_open_written(true, true);
        assert!(!g.needs_keep_open(true), "told, and it took");

        // and the dangerous direction, which is the one that pins
        // keep-open on: turning it back off must also retry.
        g.keep_open_written(false, false);
        assert!(g.needs_keep_open(false), "still has to be turned off");
        g.keep_open_written(false, true);
        assert!(!g.needs_keep_open(false));
    }

    #[test]
    fn no_gap_configured_means_no_hold() {
        let mut g = BetweenTracks::new(0.0);
        assert_eq!(g.tick(true, Duration::ZERO, true, Instant::now()), None);
    }

    #[test]
    fn the_countdown_counts_down_and_never_goes_negative() {
        let mut g = BetweenTracks::new(0.0);
        let t0 = Instant::now();
        assert_eq!(g.remaining(t0), None, "no gap, nothing to count");
        g.tick(true, GAP, true, t0);
        assert_eq!(g.remaining(t0), Some(GAP));
        assert_eq!(g.remaining(at(t0, 4)), Some(Duration::from_secs(6)));
        assert_eq!(
            g.remaining(at(t0, 99)),
            Some(Duration::ZERO),
            "saturating, not a panic"
        );
    }

    /// "Get on with it" drops the hold without advancing, and must
    /// not let the same still-true `eof` immediately re-gap.
    #[test]
    fn cancelling_a_gap_does_not_immediately_re_gap() {
        let mut g = BetweenTracks::new(0.0);
        let t0 = Instant::now();
        g.tick(true, GAP, true, t0);
        g.cancel();
        assert!(!g.holding());
        assert_eq!(g.tick(true, GAP, true, t0), None);
    }

    fn empty_cache() -> Arc<Mutex<CacheIndex>> {
        Arc::new(Mutex::new(CacheIndex::default()))
    }

    fn an_album() -> SearchItem {
        crate::search::SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "bladee".into(),
            client: crate::browse::tests::test_client(),
        }
    }

    /// The latent desync, at the seam where it lived.
    ///
    /// `load_playlist` and `resync_upcoming` skipped an unresolvable
    /// item when appending to mpv but stored the whole vec in
    /// `PlayQueue`, so every index after it pointed at the wrong
    /// track. Pairing each kept item with the path mpv was actually
    /// given is what makes storing the wrong list impossible.
    #[test]
    fn an_unplayable_entry_is_separated_rather_than_skipped() {
        let cache = empty_cache();
        let mut items = test_songs(2);
        // an album has no path of its own: the exact shape that
        // reached mpv as 2 entries and `PlayQueue` as 3.
        items.insert(1, an_album());

        let (playable, dropped) = resolve_all(items, &cache);
        assert_eq!(playable.len(), 2, "two songs resolve");
        assert_eq!(dropped.len(), 1, "the album does not, and is reported");
        assert!(
            playable.iter().all(|(_, path)| !path.is_empty()),
            "every kept item carries the path mpv will be given"
        );
    }

    /// Order has to survive, or the pairing fixes the length and
    /// breaks the mapping a different way.
    #[test]
    fn resolving_preserves_order() {
        let cache = empty_cache();
        let songs = test_songs(3);
        let titles: Vec<String> = songs.iter().map(|s| s.primary_name().to_string()).collect();
        let mut items = songs;
        items.insert(2, an_album());

        let (playable, _) = resolve_all(items, &cache);
        let kept: Vec<String> = playable
            .iter()
            .map(|(i, _)| i.primary_name().to_string())
            .collect();
        assert_eq!(kept, titles);
    }

    /// The normal case must stay silent: every play would otherwise
    /// end in "(0 skipped)".
    #[test]
    fn nothing_lost_says_nothing() {
        assert_eq!(lost_note(0), "");
        assert_eq!(lost_note(3), " (3 skipped)");
    }

    /// Downloading an album is the same fan-out as queueing one, so it
    /// shares the resolver instead of growing a fourth loader, and so
    /// it must not block either.
    #[test]
    fn downloading_an_album_is_fetched_and_a_song_is_not() {
        let mut r = TrackResolver::new();
        let album = crate::search::SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "a".into(),
            client: crate::browse::tests::test_client(),
        };
        assert!(matches!(
            r.request(&album, Intent::Download),
            Resolution::Fetching(_)
        ));
        let song = test_songs(1).remove(0);
        assert!(matches!(
            r.request(&song, Intent::Download),
            Resolution::Ready(_)
        ));
    }

    /// The cost of sharing one resolver: `invalidate` means "the queue
    /// those tracks were for is gone", which is true of a queue batch
    /// and says nothing about a download. Clearing the queue must not
    /// cancel a download asked for seconds earlier.
    #[test]
    fn invalidate_does_not_cancel_an_in_flight_download() {
        let mut r = TrackResolver::new();
        let before = r.epoch();
        r.invalidate();
        r.deliver(before, Some(0), Intent::Back, test_songs(2));
        r.deliver(before, None, Intent::Download, test_songs(5));
        let landed: Vec<(Intent, usize)> = std::iter::from_fn(|| r.poll())
            .map(|(into, _, tracks)| (into, tracks.unwrap().len()))
            .collect();
        assert_eq!(
            landed,
            vec![(Intent::Download, 5)],
            "the queue batch is disowned, the download is not"
        );
    }

    #[test]
    fn a_current_batch_arrives_with_its_destination() {
        let mut r = TrackResolver::new();
        r.deliver(r.epoch(), Some(0), Intent::Front, test_songs(2));
        let (into, _, tracks) = r.poll().expect("a current batch lands");
        assert_eq!(into, Intent::Front, "it must queue where it was asked to");
        assert_eq!(tracks.unwrap().len(), 2);
    }

    /// A `Headless` that picks its selection and bar field, and
    /// records the listing it was asked to open.
    struct PageSurface {
        selected: Option<SearchItem>,
        bar: Option<Field>,
        listed: Option<(String, String, usize)>,
        scrubbed: bool,
    }

    impl Surface for PageSurface {
        fn front_end(&self) -> &'static str {
            "test"
        }
        fn selection(&self, _core: &CoreCtx) -> Option<SearchItem> {
            self.selected.clone()
        }
        fn bar_field(&self) -> Option<Field> {
            self.bar
        }
        fn open_listing(
            &mut self,
            title: &str,
            subtitle: &str,
            tracks: Vec<SearchItem>,
            _core: &mut CoreCtx,
        ) -> (Dispatch, Report) {
            self.listed = Some((title.into(), subtitle.into(), tracks.len()));
            op_done()
        }
        fn open_scrub(&mut self, _core: &mut CoreCtx) -> (Dispatch, Report) {
            self.scrubbed = true;
            op_done()
        }
    }

    fn page_surface(selected: Option<SearchItem>, bar: Option<Field>) -> PageSurface {
        PageSurface {
            selected,
            bar,
            listed: None,
            scrubbed: false,
        }
    }

    fn local_song(album: Option<&str>) -> SearchItem {
        SearchItem::LocalMusic {
            path: "/m/a/01.flac".into(),
            title: "one".into(),
            artist: Some("Band".into()),
            album: album.map(String::from),
        }
    }

    fn last_line(h: &Harness) -> crate::shellsong::Line {
        h.console.lines.last().expect("a line").clone()
    }

    #[test]
    #[ignore]
    fn view_q_on_a_local_song_opens_its_album_listing() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = page_surface(Some(local_song(Some("Record"))), None);
        {
            let mut core = h.ctx(&player);
            apply_op(
                Op::OpenPage(shellsong::Target::Selection),
                &mut core,
                &mut surf,
            );
        }
        assert_ne!(last_line(&h).kind, crate::shellsong::LineKind::Error);
        assert_eq!(surf.listed, Some(("Record".into(), "Band".into(), 0)));
        assert!(last_line(&h).text.contains("opened Record"));
    }

    #[test]
    #[ignore]
    fn headless_declines_a_local_page_by_name() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        // Headless's selection is the head of an empty result set, so
        // go through a surface that selects but does not list.
        struct NoList(SearchItem);
        impl Surface for NoList {
            fn front_end(&self) -> &'static str {
                "this front-end"
            }
            fn selection(&self, _core: &CoreCtx) -> Option<SearchItem> {
                Some(self.0.clone())
            }
        }
        let mut surf = NoList(local_song(Some("Record")));
        {
            let mut core = h.ctx(&player);
            apply_op(
                Op::OpenPage(shellsong::Target::Selection),
                &mut core,
                &mut surf,
            );
        }
        let line = last_line(&h);
        assert_eq!(line.kind, crate::shellsong::LineKind::Error);
        assert!(line.text.contains("page to open Record"), "{}", line.text);
    }

    #[test]
    #[ignore]
    fn go_on_the_progress_field_declines_by_name_on_a_front_end_without_a_scrubber() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        struct Bar;
        impl Surface for Bar {
            fn front_end(&self) -> &'static str {
                "this front-end"
            }
            fn bar_field(&self) -> Option<Field> {
                Some(Field::Progress)
            }
        }
        {
            let mut core = h.ctx(&player);
            apply_op(Op::Go(GoTarget::BottomBarField), &mut core, &mut Bar);
        }
        let line = last_line(&h);
        assert_eq!(line.kind, crate::shellsong::LineKind::Error);
        assert!(line.text.contains("scrub drag"), "{}", line.text);
    }

    #[test]
    #[ignore]
    fn go_on_the_progress_field_with_nothing_playing_fails() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        h.now_playing = None;
        let mut surf = page_surface(None, Some(Field::Progress));
        {
            let mut core = h.ctx(&player);
            apply_op(Op::Go(GoTarget::BottomBarField), &mut core, &mut surf);
        }
        assert!(!surf.scrubbed, "nothing to scrub, so no drag opens");
        assert!(last_line(&h).text.contains("nothing is playing"));
    }

    #[test]
    #[ignore]
    fn go_on_the_progress_field_opens_the_scrub_when_something_plays() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = page_surface(None, Some(Field::Progress));
        {
            let mut core = h.ctx(&player);
            apply_op(Op::Go(GoTarget::BottomBarField), &mut core, &mut surf);
        }
        assert!(surf.scrubbed);
    }

    #[test]
    fn local_album_tracks_groups_by_album_and_artist_sorted_by_path() {
        use crate::library::{LocalTrack, MediaKind};
        let mut c = search::Corpus::new();
        let track = |path: &str, artist: Option<&str>, album: Option<&str>| LocalTrack {
            path: path.into(),
            title: path.into(),
            artist: artist.map(String::from),
            album: album.map(String::from),
            duration_secs: None,
            kind: MediaKind::Music,
        };
        c.add_local_tracks([
            track("/m/r/02.flac", Some("Band"), Some("Record")),
            track("/m/r/01.flac", Some("Band"), Some("Record")),
            track("/m/o/01.flac", Some("Other"), Some("Record")),
            track("/m/n/01.flac", None, Some("Record")),
            track("/m/n/02.flac", None, Some("Record")),
        ]);
        let paths = |tracks: Vec<SearchItem>| -> Vec<String> {
            tracks
                .iter()
                .map(|t| match t {
                    SearchItem::LocalMusic { path, .. } => path.display().to_string(),
                    other => panic!("not local: {other:?}"),
                })
                .collect()
        };
        assert_eq!(
            paths(local_album_tracks(&c, &Some("Band".into()), "Record")),
            ["/m/r/01.flac", "/m/r/02.flac"]
        );
        assert_eq!(
            paths(local_album_tracks(&c, &None, "Record")),
            ["/m/n/01.flac", "/m/n/02.flac"]
        );
    }

    #[test]
    fn local_album_tracks_ignores_other_albums_and_remote_items() {
        use crate::library::{LocalTrack, MediaKind};
        let mut c = search::Corpus::new();
        c.add_local_tracks([
            LocalTrack {
                path: "/m/x.flac".into(),
                title: "x".into(),
                artist: Some("Band".into()),
                album: Some("Else".into()),
                duration_secs: None,
                kind: MediaKind::Music,
            },
            LocalTrack {
                path: "/m/v.mkv".into(),
                title: "v".into(),
                artist: Some("Band".into()),
                album: Some("Record".into()),
                duration_secs: None,
                kind: MediaKind::Video,
            },
        ]);
        assert!(local_album_tracks(&c, &Some("Band".into()), "Record").is_empty());
    }

    #[test]
    fn a_local_song_without_an_album_tag_has_no_page() {
        assert!(no_page_reason(&local_song(None)).contains("no album tag"));
        let silence = SearchItem::Silence { secs: 5 };
        assert!(no_page_reason(&silence).contains("silence has no page"));
        let video = SearchItem::LocalVideo {
            path: "/v/a.mkv".into(),
            title: "a".into(),
        };
        assert!(no_page_reason(&video).contains("video"));
    }
}

#[cfg(test)]
mod result_echo {
    use super::*;
    use crate::library::{LocalTrack, MediaKind};
    use crate::search::Corpus;
    use std::path::PathBuf;

    fn corpus(titles: &[&str]) -> Corpus {
        let mut c = Corpus::new();
        c.add_local_tracks(titles.iter().map(|t| LocalTrack {
            path: PathBuf::from(format!("/m/{t}.flac")),
            title: (*t).into(),
            artist: Some("Various".into()),
            album: Some("Radio".into()),
            duration_secs: None,
            kind: MediaKind::Music,
        }));
        c
    }

    #[test]
    fn print_the_echo() {
        let c = corpus(&[
            "Rosu si Negru",
            "Sergiu si Andrei",
            "Cine-s Sergiu si Andrei",
            "Si Daca Tara",
            "Noapte Buna",
            "Vara Mea",
            "Doar Pentru Tine",
            "Cand Noaptea Vine",
            "Inima Mea",
            "Fara Tine",
            "Zi de Zi",
        ]);
        let results = c.search("si");
        for w in [72usize, 100, 40] {
            let lines = echo_lines(&results, &mut HashSet::new(), w - 4);
            println!("--- {w} cells, {} results", results.len());
            for line in &lines {
                println!("  [{line}]");
            }
            // a floor, so this is a test and not only a printer: a
            // wide terminal must fold the list into fewer rows than
            // there are results, and no row may overrun the width.
            assert!(!lines.is_empty());
            if w > 60 {
                assert!(lines.len() < results.len(), "{w} did not use columns");
            }
            for line in &lines {
                assert!(crate::ui::textfit::width(line) <= w - 4, "{line:?}");
            }
        }
    }

    #[test]
    fn nothing_found_prints_nothing() {
        assert!(echo_lines(&[], &mut HashSet::new(), 76).is_empty());
    }

    /// The point of diffing by name rather than by index: a server
    /// answering late re-ranks the whole list, so the new matches are
    /// not a tail. Only the genuinely new ones print, and never twice.
    #[test]
    fn a_late_batch_prints_only_what_is_new() {
        let local = corpus(&["Rosu si Negru", "Zi de Zi"]);
        let first = local.search("si");
        let mut shown = HashSet::new();
        let lines = echo_lines(&first, &mut shown, 76);
        assert!(!lines.is_empty());
        let before = shown.len();

        // the same two, re-ranked, plus two that arrived later.
        let later = corpus(&["Zi de Zi", "Alb si Negru", "Rosu si Negru", "Sus si Jos"]);
        let second = later.search("si");
        let fresh = echo_lines(&second, &mut shown, 76);
        let printed = fresh.join(" ");
        assert!(printed.contains("Alb si Negru"), "{printed:?}");
        assert!(printed.contains("Sus si Jos"), "{printed:?}");
        assert!(
            !printed.contains("Rosu si Negru"),
            "already shown, must not repeat: {printed:?}"
        );
        assert_eq!(shown.len(), before + 2);

        // and nothing is left to say the third time.
        assert!(echo_lines(&second, &mut shown, 76).is_empty());
    }

    /// The cap counts what has been printed across both batches, so a
    /// late arrival cannot push the total past it.
    #[test]
    fn the_cap_spans_batches() {
        let titles: Vec<String> = (0..40).map(|i| format!("song {i:02}")).collect();
        let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
        let c = corpus(&refs);
        let results = c.search("song");
        let mut shown = HashSet::new();
        echo_lines(&results, &mut shown, 76);
        assert_eq!(shown.len(), MAX_ECHOED_RESULTS);
        assert!(
            echo_lines(&results, &mut shown, 76).is_empty(),
            "the cap is already spent"
        );
    }

    /// Past the cap the list is the flood it exists to avoid, so it
    /// says how much it is not showing.
    #[test]
    fn a_huge_result_set_is_capped_and_says_so() {
        let titles: Vec<String> = (0..80).map(|i| format!("song {i:02}")).collect();
        let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
        let c = corpus(&refs);
        let results = c.search("song");
        assert!(results.len() > MAX_ECHOED_RESULTS);
        let lines = echo_lines(&results, &mut HashSet::new(), 76);
        assert!(lines.last().unwrap().starts_with('+'), "{:?}", lines.last());
    }
}

/// What is and is not a listen, variant by variant.
///
/// `scrobble_metadata` had no tests at all, and it is the only gate in
/// front of a public ListenBrainz profile: everything downstream of it
/// (`build_submit_body`, `should_scrobble`) was fully covered, which
/// is what made the gap easy to miss. The wiring half of this, that a
/// refused item never reaches a submission, is
/// `listenbrainz::submission_wiring`.
#[cfg(test)]
mod scrobble_metadata_tests {
    use super::*;
    use crate::browse::fixtures::test_client;

    /// Spelled out per arm with no `_`, so adding a variant to
    /// `SearchItem` stops compiling here until somebody decides
    /// whether it is a listen. That is the whole reason `Silence` is a
    /// variant rather than a `LocalMusic` with an `av://` path.
    fn is_a_listen(item: &SearchItem) -> bool {
        match item {
            SearchItem::LocalMusic { .. } | SearchItem::Song { .. } => true,
            SearchItem::Silence { .. }
            | SearchItem::TorBoxFile { .. }
            | SearchItem::WatchSource { .. }
            | SearchItem::LocalVideo { .. }
            | SearchItem::Artist { .. }
            | SearchItem::Album { .. }
            | SearchItem::Playlist { .. } => false,
        }
    }

    fn one_of_every_variant() -> Vec<SearchItem> {
        let client = test_client();
        vec![
            SearchItem::LocalMusic {
                path: std::path::PathBuf::from("/music/hex.flac"),
                title: "hex".into(),
                artist: Some("bladee".into()),
                album: Some("crest".into()),
            },
            SearchItem::LocalVideo {
                path: std::path::PathBuf::from("/videos/clip.mkv"),
                title: "clip".into(),
            },
            SearchItem::Silence { secs: 900 },
            SearchItem::Artist {
                id: "ar1".into(),
                name: "bladee".into(),
                client: client.clone(),
            },
            SearchItem::Album {
                id: "al1".into(),
                name: "crest".into(),
                artist: "bladee".into(),
                client: client.clone(),
            },
            SearchItem::Song {
                id: "s1".into(),
                title: "icedancer".into(),
                artist: "bladee".into(),
                album: "cold visions".into(),
                client: client.clone(),
            },
            SearchItem::Playlist {
                id: "pl1".into(),
                name: "late night".into(),
                client,
            },
        ]
    }

    #[test]
    fn every_variant_either_is_a_listen_or_is_refused() {
        let all = one_of_every_variant();
        assert_eq!(all.len(), 7, "one of every variant, or this proves less");
        for item in &all {
            assert_eq!(
                scrobble_metadata(item).is_some(),
                is_a_listen(item),
                "{item:?}"
            );
        }
    }

    /// The site that earned `Silence` its own variant: a fifteen-minute
    /// gap in the queue is not a track called "silence".
    #[test]
    fn a_fifteen_minute_silence_is_never_a_listen() {
        assert!(scrobble_metadata(&SearchItem::Silence { secs: 900 }).is_none());
        assert!(scrobble_metadata(&SearchItem::Silence { secs: 1 }).is_none());
    }

    /// `artist_name` is required by the api, and a listen with an empty
    /// artist is a row nobody can read on their own profile.
    #[test]
    fn local_music_with_no_artist_tag_is_refused_rather_than_sent_blank() {
        let untagged = SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/untagged.flac"),
            title: "an untagged rip".into(),
            artist: None,
            album: None,
        };
        assert!(scrobble_metadata(&untagged).is_none());
    }

    /// Which field goes where, since nothing pinned it: an artist
    /// submitted as the track name is a listen for a track that does
    /// not exist, and it is not reversible from here.
    #[test]
    fn a_listen_carries_the_artist_title_and_album_in_their_own_fields() {
        let meta = scrobble_metadata(&SearchItem::Song {
            id: "s1".into(),
            title: "icedancer".into(),
            artist: "bladee".into(),
            album: "cold visions".into(),
            client: test_client(),
        })
        .expect("a remote song is a listen");
        assert_eq!(meta.artist_name, "bladee");
        assert_eq!(meta.track_name, "icedancer");
        assert_eq!(meta.release_name.as_deref(), Some("cold visions"));

        let local = scrobble_metadata(&SearchItem::LocalMusic {
            path: std::path::PathBuf::from("/music/hex.flac"),
            title: "hex".into(),
            artist: Some("bladee".into()),
            album: Some("crest".into()),
        })
        .expect("a tagged local track is a listen too");
        assert_eq!(local.artist_name, "bladee");
        assert_eq!(local.track_name, "hex");
        assert_eq!(local.release_name.as_deref(), Some("crest"));
    }

    /// An unknown album is omitted rather than submitted as an empty
    /// release name; `release_name` is `skip_serializing_if` for
    /// exactly this, and a remote `Song` spells "unknown" as `""`.
    #[test]
    fn an_unknown_album_is_no_release_rather_than_an_empty_one() {
        let meta = scrobble_metadata(&SearchItem::Song {
            id: "s1".into(),
            title: "a single".into(),
            artist: "bladee".into(),
            album: String::new(),
            client: test_client(),
        })
        .expect("a remote song is a listen");
        assert_eq!(meta.release_name, None);
    }
}

/// The one invariant the three playlist writers share: `PlayQueue`'s
/// `entries` **is** mpv's playlist, same items, same order, same
/// length, so an mpv `playlist-pos` of `i` resolves to `entries[i]`.
///
/// `load_playlist`, `resync_upcoming` and `enqueue_track` all write
/// both sides together, and all three had zero test call sites: the
/// `resolve_all` tests cover the pairing they were given but not one
/// of the seams that uses it. One index of drift is a wrong title on
/// the bar, a wrong scrobble and wrong art, which is what shipped
/// once.
///
/// `#[ignore]` because these need a live mpv, the repo's convention
/// (see `seam_tests`). Run with
/// `cargo test --lib index_map -- --ignored`.
#[cfg(test)]
mod index_map_tests {
    use super::*;
    use crate::mpv;

    fn headless_mpv() -> mpv::Mpv {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        // measured on a desktop that may have a real wim playing:
        // exercise the control path, do not touch the speakers.
        let _ = player.set_property("ao", serde_json::json!("null"));
        player
    }

    fn empty_cache() -> Arc<Mutex<CacheIndex>> {
        Arc::new(Mutex::new(CacheIndex::default()))
    }

    /// A queue entry that needs no library, no server and no file on
    /// disk, and whose length is its identity: two different silences
    /// have two different paths, so a drifted index map is visible
    /// rather than coincidentally right.
    fn silence(secs: u64) -> SearchItem {
        SearchItem::Silence { secs }
    }

    /// The entry kind that does not resolve to anything playable, and
    /// the reason `resolve_all` exists.
    fn an_album() -> SearchItem {
        SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "bladee".into(),
            client: crate::browse::fixtures::test_client(),
        }
    }

    fn mpv_playlist(player: &mpv::Mpv) -> Vec<String> {
        let v = player
            .get_property("playlist")
            .expect("mpv reports its own playlist");
        v.as_array()
            .expect("the playlist is an array")
            .iter()
            .map(|e| e["filename"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn lengths(queue: &PlayQueue) -> Vec<u64> {
        queue
            .entries()
            .iter()
            .map(|item| match item {
                SearchItem::Silence { secs } => *secs,
                other => panic!("the queue kept something unplayable: {other:?}"),
            })
            .collect()
    }

    /// Both sides, index for index. The assertion the shipped
    /// off-by-one would have failed.
    fn assert_both_sides_agree(
        player: &mpv::Mpv,
        queue: &PlayQueue,
        cache: &Arc<Mutex<CacheIndex>>,
    ) {
        let expected: Vec<String> = queue
            .entries()
            .iter()
            .filter_map(|item| resolve_playable(item, cache))
            .collect();
        assert_eq!(
            expected.len(),
            queue.entries().len(),
            "the index map holds an entry mpv was never given a path for: {:?}",
            queue.entries()
        );
        assert_eq!(
            mpv_playlist(player),
            expected,
            "mpv's playlist and the index map disagree"
        );
    }

    #[test]
    #[ignore]
    fn a_batched_load_playlist_keeps_both_sides_in_step() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        let items = vec![silence(1), silence(2), an_album(), silence(3), silence(4)];
        let (status, played) = load_playlist(&player, &cache, &mut queue, items, SessionStart::New);
        assert!(played, "{status}");
        assert!(status.contains("(1 skipped)"), "{status}");
        assert_both_sides_agree(&player, &queue, &cache);
        assert_eq!(lengths(&queue), vec![1, 2, 3, 4]);
        assert_eq!(queue.pos(), Some(0));
        let ids = queue.entry_ids();
        assert!(ids.iter().all(Option::is_some), "{ids:?}");
    }

    #[test]
    #[ignore]
    fn a_batched_resync_keeps_both_sides_in_step() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1), silence(2), silence(3)],
            SessionStart::New,
        );
        assert!(played, "{status}");
        let status = resync_upcoming(
            &player,
            &cache,
            &mut queue,
            vec![silence(6), silence(5), an_album(), silence(4)],
        );
        assert!(status.starts_with("shuffled"), "{status}");
        assert_both_sides_agree(&player, &queue, &cache);
        assert_eq!(lengths(&queue), vec![1, 6, 5, 4]);
        assert!(queue.entry_ids().iter().all(Option::is_some));
    }

    fn append_resolved_in_step(shuffle: bool) {
        use super::seam_tests::Harness;
        let player = headless_mpv();
        let mut h = Harness::new();
        h.app.shuffle = shuffle;
        let (status, played) = load_playlist(
            &player,
            &h.cache,
            &mut h.queue,
            vec![silence(1)],
            SessionStart::New,
        );
        assert!(played, "{status}");
        let tracks = vec![silence(2), an_album(), silence(3), silence(4), silence(5)];
        {
            let mut core = h.ctx(&player);
            append_resolved(&tracks, &mut core);
        }
        let said = h.notifications.drain_text().join(" | ");
        assert!(said.contains("queued 4 tracks"), "{said}");
        assert!(said.contains("skipped"), "{said}");
        assert_both_sides_agree(&player, &h.queue, &h.cache);
        let mut got = lengths(&h.queue);
        assert_eq!(got[0], 1, "the playing track stays first");
        if !shuffle {
            assert_eq!(got, vec![1, 2, 3, 4, 5]);
        }
        got.sort_unstable();
        assert_eq!(got, vec![1, 2, 3, 4, 5]);
        assert!(h.queue.entry_ids().iter().all(Option::is_some));
    }

    #[test]
    #[ignore]
    fn a_batched_append_resolved_keeps_both_sides_in_step() {
        append_resolved_in_step(false);
    }

    #[test]
    #[ignore]
    fn a_shuffled_append_resolved_keeps_both_sides_in_step() {
        append_resolved_in_step(true);
    }

    /// Prints microseconds to queue N silences one by one versus in one
    /// batch, best of 5, alternating in one process.
    #[test]
    #[ignore]
    fn batch_vs_sequential_queue_cost() {
        let player = headless_mpv();
        for n in [50usize, 200] {
            let paths: Vec<String> = (1..=n as u64)
                .map(|s| resolve_playable(&silence(s), &empty_cache()).expect("silence resolves"))
                .collect();
            let (mut seq_best, mut batch_best) = (u128::MAX, u128::MAX);
            for _ in 0..5 {
                player.playlist_clear().expect("clear");
                let t = Instant::now();
                for p in &paths {
                    player.playlist_append(p).expect("append");
                }
                seq_best = seq_best.min(t.elapsed().as_micros());
                player.playlist_clear().expect("clear");
                let t = Instant::now();
                let results = player.playlist_append_batch(&paths);
                batch_best = batch_best.min(t.elapsed().as_micros());
                assert!(results.iter().all(Result::is_ok));
            }
            println!("N={n}: sequential {seq_best} us, batch {batch_best} us");
        }
    }

    #[test]
    #[ignore]
    fn an_unplayable_entry_never_reaches_the_index_map() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        // the exact shape the bug needed: something unresolvable in
        // the middle, so everything after it is what drifts.
        let items = vec![silence(1), an_album(), silence(2), silence(3)];

        let (status, played) = load_playlist(&player, &cache, &mut queue, items, SessionStart::New);
        assert!(played, "{status}");
        assert!(
            status.contains("(1 skipped)"),
            "a silently shortened queue is the bug: {status}"
        );
        assert_both_sides_agree(&player, &queue, &cache);
        assert_eq!(lengths(&queue), vec![1, 2, 3], "order survives the drop");
        assert_eq!(queue.pos(), Some(0), "the first playable entry is playing");
    }

    #[test]
    #[ignore]
    fn a_resync_keeps_the_playing_track_at_index_zero() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1), silence(2)],
            SessionStart::New,
        );
        assert!(played, "{status}");

        // what `Op::ShuffleQueue` and the shuffle keybind hand it,
        // with one entry that cannot be appended.
        let status = resync_upcoming(
            &player,
            &cache,
            &mut queue,
            vec![silence(3), an_album(), silence(4)],
        );
        assert!(status.starts_with("shuffled"), "{status}");
        assert!(status.contains("(1 skipped)"), "{status}");
        assert_both_sides_agree(&player, &queue, &cache);
        assert_eq!(
            lengths(&queue),
            vec![1, 3, 4],
            "the playing track stays, the upcoming list is replaced"
        );
        assert_eq!(queue.pos(), Some(0));
    }

    #[test]
    #[ignore]
    fn an_enqueued_track_is_appended_to_both_sides() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1)],
            SessionStart::New,
        );
        assert!(played, "{status}");

        let status = enqueue_track(&player, &silence(2), &cache, &mut queue, false);
        assert!(status.is_queued(), "{status:?}");
        assert_both_sides_agree(&player, &queue, &cache);
        assert_eq!(lengths(&queue), vec![1, 2]);
    }

    /// Shuffle is where the two sides are written in *different
    /// orders*: `append` picks the slot locally and mpv is asked to
    /// move afterwards, so this is the case that can drift.
    #[test]
    #[ignore]
    fn a_shuffled_enqueue_keeps_the_two_sides_in_step() {
        let player = headless_mpv();
        let cache = empty_cache();
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1), silence(2), silence(3), silence(4)],
            SessionStart::New,
        );
        assert!(played, "{status}");

        for secs in [10, 20, 30] {
            let status = enqueue_track(&player, &silence(secs), &cache, &mut queue, true);
            assert!(status.is_queued(), "{status:?}");
            assert_both_sides_agree(&player, &queue, &cache);
        }
        assert_eq!(queue.entries().len(), 7);
        assert_eq!(queue.pos(), Some(0), "shuffling in never moves what plays");
    }
}

/// Which length a `moveto(...)` resolves against, which is the one
/// the scrubber already uses.
#[cfg(test)]
mod seek_length_tests {
    use super::seam_tests::Harness;
    use super::*;
    use crate::mpv;
    use crate::shellsong::Pos;

    fn silence() -> SearchItem {
        SearchItem::Silence { secs: 600 }
    }

    /// mpv reports ~1s for a generated silence whatever length was
    /// asked for (measured; see `silence_url`), so resolving a
    /// position against its reading puts the seek in the wrong place
    /// and refuses legal ones outright.
    #[test]
    fn mpvs_reading_of_a_silence_resolves_a_seek_to_the_wrong_place() {
        let entry = silence();
        let lie = Some(1.0);
        let real = playing_duration(Some(&entry), lie);
        assert_eq!(real, Some(600.0), "the entry knows its own length");

        assert_eq!(
            shellsong_host::seek_target(Pos::Percent(50.0), lie),
            Ok(0.5)
        );
        assert_eq!(
            shellsong_host::seek_target(Pos::Percent(50.0), real),
            Ok(300.0),
            "half of ten minutes is five, not half a second"
        );

        assert!(
            shellsong_host::seek_target(Pos::Seconds(300.0), lie).is_err(),
            "five minutes into a ten minute gap was refused as past the end"
        );
        assert_eq!(
            shellsong_host::seek_target(Pos::Seconds(300.0), real),
            Ok(300.0)
        );
    }

    /// And the wiring, which is where the two paths disagreed: the
    /// scrubber hands `activate_transport` a `playing_duration`
    /// (main.rs), while this arm asked mpv. so dragging the bar to the
    /// middle of a `silence(10m)` moved to 5:00 and `moveto(50%)`
    /// moved to half a second.
    ///
    /// mpv honours either seek, which is what makes this a wrong
    /// position rather than a refusal: measured, `--start=300` into a
    /// 600s `anullsrc` plays from 00:05:00.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn a_seek_in_a_silence_resolves_against_the_entrys_own_length() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let _ = player.set_property("vo", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        h.now_playing = Some(silence());
        {
            let core = h.ctx(&player);
            let (status, played) = load_playlist(
                core.player,
                core.cache,
                core.queue,
                vec![silence()],
                SessionStart::New,
            );
            assert!(played, "{status}");
        }
        // the seek needs the file actually open, or it fails for a
        // reason that has nothing to do with the duration.
        let mut loaded = false;
        for _ in 0..50 {
            if player.get_property("audio-codec-name").is_ok() {
                loaded = true;
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        assert!(loaded, "the silence never became the playing file");

        {
            let mut core = h.ctx(&player);
            apply_op(Op::SeekAbsolute(Pos::Percent(50.0)), &mut core, &mut surf);
        }
        assert_eq!(
            h.console.lines.last().expect("one line per op").text,
            "moved to 300s",
            "a percent resolved against mpv's ~1s reading: {:?}",
            h.console.lines
        );

        {
            let mut core = h.ctx(&player);
            apply_op(Op::SeekAbsolute(Pos::Seconds(300.0)), &mut core, &mut surf);
        }
        let last = h.console.lines.last().expect("one line per op").clone();
        assert_eq!(
            last.kind,
            crate::shellsong::LineKind::Note,
            "a position inside the gap was refused as past its end: {last:?}"
        );
    }
}

/// Which settings are fit to be remembered at all.
#[cfg(test)]
mod rememberable_setting_tests {
    use super::seam_tests::Harness;
    use super::*;
    use crate::mpv;
    use crate::shellsong::{Setting, Tier};

    /// A saved curve exists only at runtime, so `eq(...)` resolves at
    /// apply time and the parser never sees a typo in one. That is
    /// what makes an eq the one setting that can be unrememberable.
    #[test]
    fn an_eq_name_that_does_not_resolve_is_refused() {
        let cfg = config::Config::default();
        let why = setting_refusal(&Setting::Eq("nope".into()), &cfg)
            .expect("there is no preset called nope");
        assert!(
            why.contains("eq preset"),
            "it has to say what is wrong: {why}"
        );

        // a built-in resolves, and so does a saved curve, which is the
        // half a parse-time check could not see.
        assert_eq!(setting_refusal(&Setting::Eq("rock".into()), &cfg), None);
        let mut cfg = config::Config::default();
        cfg.eq_custom_presets.insert("my bass curve", [0.0; 10]);
        assert_eq!(
            setting_refusal(&Setting::Eq("my bass curve".into()), &cfg),
            None
        );
    }

    /// A volume and a speed are numbers: they always apply, so
    /// refusing one would refuse a binding that works.
    #[test]
    fn a_volume_or_a_speed_is_always_rememberable() {
        let cfg = config::Config::default();
        assert_eq!(setting_refusal(&Setting::Volume(25.0), &cfg), None);
        assert_eq!(setting_refusal(&Setting::Speed(1.25), &cfg), None);
    }

    /// The wiring, which is the bug: `remember(track, eq(nope))`
    /// stored the name, said "remembered", saved it to disk, and then
    /// `identity_settings` emitted `eq(nope)` on every track start
    /// that resolved the binding, failing each time, until it was
    /// found and `forget`ten.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn remembering_an_eq_that_does_not_exist_is_refused_and_not_stored() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        {
            let mut core = h.ctx(&player);
            apply_op(
                Op::Remember {
                    tier: Tier::Track,
                    setting: Setting::Eq("nope".into()),
                },
                &mut core,
                &mut surf,
            );
        }
        let last = h.console.lines.last().expect("one line per op").clone();
        assert_eq!(
            last.kind,
            crate::shellsong::LineKind::Error,
            "a binding that cannot apply is a refusal: {last:?}"
        );
        assert!(
            last.text.contains("eq preset"),
            "and it says which name: {}",
            last.text
        );
        assert!(
            h.bindings.is_empty(),
            "a binding nothing can ever apply was stored and written to disk"
        );
    }

    /// The positive control: a name that does resolve is remembered,
    /// so the refusal above is not the whole arm being dead.
    ///
    /// `#[ignore]` for the usual reason: `CoreCtx` holds a live mpv.
    #[test]
    #[ignore]
    fn remembering_an_eq_that_exists_still_works() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let mut surf = Headless;
        {
            let mut core = h.ctx(&player);
            apply_op(
                Op::Remember {
                    tier: Tier::Track,
                    setting: Setting::Eq("rock".into()),
                },
                &mut core,
                &mut surf,
            );
        }
        let last = h.console.lines.last().expect("one line per op").clone();
        assert_eq!(last.kind, crate::shellsong::LineKind::Note, "{last:?}");
        assert!(!h.bindings.is_empty(), "it has to actually bind");
    }
}

/// What a move mpv refused leaves behind, which is the half of the
/// index-map invariant `index_map_tests` cannot reach: with a live
/// socket a valid `playlist-move` does not fail.
#[cfg(test)]
mod refused_move_tests {
    use super::*;

    fn silence(secs: u64) -> SearchItem {
        SearchItem::Silence { secs }
    }

    fn lengths(queue: &PlayQueue) -> Vec<u64> {
        queue
            .entries()
            .iter()
            .map(|item| match item {
                SearchItem::Silence { secs } => *secs,
                other => panic!("the fixture is silences only: {other:?}"),
            })
            .collect()
    }

    /// A local move mpv will not follow is not a failed move, it is a
    /// *drifted* one: `entries` is mpv's playlist by index, so every
    /// later remove, reorder or `playlist-pos` addresses the wrong
    /// track from then on, and the only sign is a wrong title on the
    /// bar. `enqueue_track` puts its refused shuffle move back for
    /// exactly this reason; this pairing kept it and reported an
    /// error.
    #[test]
    fn a_move_mpv_refuses_leaves_the_index_map_alone() {
        let mut queue = PlayQueue::default();
        queue.reset(vec![silence(1), silence(2), silence(3)]);
        // what `enqueue_next` has in hand after its append: the new
        // entry is last and wants to sit behind what is playing.
        queue.append(silence(4), false);
        let before = lengths(&queue);

        let why = move_in_step(&mut queue, 3, 1, |_, _| Err(anyhow::anyhow!("mpv said no")))
            .expect_err("a refused move is a refusal");
        assert!(why.contains("mpv said no"), "it has to say why: {why}");
        assert_eq!(
            lengths(&queue),
            before,
            "the index map moved and mpv's playlist did not"
        );
        assert_eq!(queue.pos(), Some(0), "and what is playing is still index 0");

        // the positive control, in the same run: a move mpv takes does
        // move both sides.
        move_in_step(&mut queue, 3, 1, |_, _| Ok(())).expect("mpv took it");
        assert_eq!(lengths(&queue), vec![1, 4, 2, 3]);
    }

    /// Nothing to move must not ask mpv anything: `playlist-move` of
    /// an entry onto its own index is an error reply, which would be
    /// reported as a failed enqueue.
    #[test]
    fn an_entry_already_behind_what_plays_is_not_moved() {
        let mut queue = PlayQueue::default();
        queue.reset(vec![silence(1)]);
        queue.append(silence(2), false);
        let mut asked = false;
        move_in_step(&mut queue, 1, 1, |_, _| {
            asked = true;
            Ok(())
        })
        .expect("nothing to do is not a failure");
        assert!(!asked, "mpv was asked to move an entry onto itself");
        assert_eq!(lengths(&queue), vec![1, 2]);
    }

    /// And the wiring, because a pure helper covers nothing about its
    /// caller: the local move must happen only inside the pairing,
    /// which is where the revert is. Reads the source, since
    /// `enqueue_next` takes a `CoreCtx` and so a live mpv.
    #[test]
    fn the_front_enqueue_goes_through_the_paired_move() {
        let src = include_str!("core.rs");
        let at = src
            .find("pub fn enqueue_next(")
            .expect("enqueue_next moved or was renamed");
        // anchored in real code: ahead of the first test module, not
        // merely somewhere in the file (docs/testing.md).
        assert!(
            at < src.find("#[cfg(test)]\nmod ").unwrap_or(src.len()),
            "the anchor is in test code, so this guards nothing"
        );
        let body = &src[at..];
        let body = &body[..body.find("\n}\n").expect("an unterminated fn")];
        assert!(
            body.contains("move_in_step("),
            "the front enqueue moves the two sides apart again:\n{body}"
        );
        assert!(
            !body.contains("move_entry("),
            "a local move inline here is one with no revert, which is \
             the drift itself:\n{body}"
        );
    }
}

/// `enqueue_track`'s refusals are **its return string**, and its two
/// callers read that string differently: `append_resolved` treats
/// anything not starting with "error" as queued, while `enqueue_next`
/// also checks "not ". Nothing pinned either prefix, so rewording the
/// refusal silently changes which callers notice it.
///
/// `#[ignore]`: the function takes an mpv handle even on the path that
/// refuses before touching it.
/// `skip_next`, and the keybind that used to have none of its guards.
#[cfg(test)]
mod skip_next_tests {
    use super::*;
    use crate::mpv;

    fn silence(secs: u64) -> SearchItem {
        SearchItem::Silence { secs }
    }

    /// The end of the queue is an answer, not an error and not
    /// silence. `playlist-next weak` replies with an error there
    /// (measured), which the keybind discarded, so skip on the last
    /// track did nothing and said nothing.
    #[test]
    #[ignore]
    fn skipping_at_the_end_reports_the_end() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();
        let (_, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1)],
            SessionStart::New,
        );
        assert!(played, "one track loaded");

        assert_eq!(
            skip_next(&player, &queue, 1),
            Skipped::AtTheEnd,
            "nothing is upcoming, so there is nothing for mpv to skip to"
        );
    }

    /// A skip past the end lands on the last track rather than
    /// refusing the whole thing, and says how far it got.
    #[test]
    #[ignore]
    fn skipping_past_the_end_goes_as_far_as_it_can() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();
        let (_, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![silence(1), silence(2), silence(3)],
            SessionStart::New,
        );
        assert!(played);

        assert_eq!(
            skip_next(&player, &queue, 9),
            Skipped::Short { steps: 2 },
            "two upcoming, so two steps and an honest count"
        );
    }

    /// Both callers share the guards, which is the whole point: the
    /// keybind had a bare `playlist_next` and so had none of them.
    /// Reads the source, like the pause pair, because the arm needs a
    /// live mpv and the whole host loop.
    #[test]
    fn both_skip_paths_go_through_the_shared_guard() {
        let host = include_str!("main.rs");
        let at = host
            .find("key.code == keymap.get(KeyAction::SkipNext)")
            .expect("the skip keybind moved or was renamed");
        let arm = &host[at..at + 900];
        let end = arm.find("\n                if ").unwrap_or(arm.len());
        let arm = &arm[..end];
        assert!(
            arm.contains("skip_next(&player, &play_queue"),
            "the keybind skips mpv directly again, so it has no \
             last-track guard and no message:\n{arm}"
        );

        let src = include_str!("core.rs");
        let at = src.find("Op::SkipNext(n) => {").expect("the op moved");
        let op = &src[at..at + 600];
        assert!(
            op.contains("skip_next(core.player, core.queue, n)"),
            "the op stopped sharing it:\n{op}"
        );
    }
}

/// The undo hook's decisions, which a default `cargo test` used to
/// verify none of.
#[cfg(test)]
mod undo_hook_tests {
    use super::*;

    /// Every op classifies, and the hook agrees with `undo::classify`
    /// about which ones the tree ignores. An op added without a
    /// classification would otherwise silently stop being undoable.
    #[test]
    fn an_ignored_op_is_not_recordable_and_nothing_else_is_ignored() {
        // `Op::Undo` is itself ignored: walking the tree is not a move
        // in it.
        let walking = UndoHook::of(&Op::Undo);
        assert!(
            !walking.recordable,
            "undo must not record a row for undoing"
        );
        assert!(!UndoHook::of(&Op::Redo).recordable);

        // a plain transport op is.
        assert!(UndoHook::of(&Op::TogglePause).recordable);
        assert!(UndoHook::of(&Op::SkipNext(1)).recordable);
    }

    /// A failed op changed nothing, so it must not get a row: undoing
    /// to it would restore the state it is already in.
    #[test]
    fn a_failed_op_records_nothing_even_when_recordable() {
        let hook = UndoHook::of(&Op::TogglePause);
        assert!(hook.recordable, "the op itself is recordable");

        assert!(hook.records(&Report::Described));
        assert!(hook.records(&Report::Note("paused".into())));
        assert!(
            !hook.records(&Report::Failed("nothing is playing".into())),
            "a refusal must not land a row"
        );

        // and an ignored op records on no report at all.
        let ignored = UndoHook::of(&Op::Undo);
        assert!(!ignored.records(&Report::Described));
        assert!(!ignored.records(&Report::Failed("x".into())));
    }

    /// The coalesce kind is what makes a burst of one gesture a single
    /// row; it comes off the op, not off the report.
    #[test]
    fn the_coalesce_kind_comes_off_the_op() {
        assert_eq!(
            UndoHook::of(&Op::SetVolume(shellsong::Level::Absolute(50.0))).kind,
            Some("volume")
        );
        assert_eq!(UndoHook::of(&Op::SpeedUp).kind, Some("speed"));
        assert_eq!(
            UndoHook::of(&Op::TogglePause).kind,
            None,
            "pausing twice is two deliberate acts, not one gesture"
        );
    }

    /// A barrier carries the reason undo stops there, which is the
    /// only thing that lets the tree explain itself.
    #[test]
    fn a_barrier_op_carries_why_it_cannot_be_reversed() {
        // every op the tree calls a barrier has to say why, or the
        // refusal reads as a bug.
        let mut barriers = 0;
        for op in [Op::Download(shellsong::Target::Selection), Op::Quit] {
            let hook = UndoHook::of(&op);
            if let undo::Reversibility::Barrier(why) = undo::classify(&op) {
                barriers += 1;
                assert_eq!(hook.barrier, Some(why));
                assert!(!why.is_empty(), "{op:?} is a barrier with no reason");
                assert!(hook.recordable, "a barrier is still a row");
            }
        }
        assert!(barriers > 0, "this test is about nothing if none are");

        assert_eq!(UndoHook::of(&Op::TogglePause).barrier, None);
    }

    /// `apply_op` has to go through the shared decision, or it drifts
    /// back inline and the tests above stop meaning anything. Reads
    /// the source, like the pause and skip pairs, because `apply_op`
    /// needs a live mpv.
    #[test]
    fn apply_op_uses_the_shared_hook() {
        let src = include_str!("core.rs");
        let at = src
            .find("pub fn apply_op(op: Op,")
            .expect("apply_op moved or was renamed");
        let body = &src[at..];
        let body = &body[..body.find("\n}\n").expect("an unterminated fn")];
        assert!(
            body.contains("UndoHook::of(&op)") && body.contains("hook.records(&report)"),
            "the hook is inline again, so none of it is covered without \
             a live mpv:\n{body}"
        );
    }
}

/// The three paths that pause, which `toggle_pause`'s doc says cannot
/// disagree.
#[cfg(test)]
mod shared_toggle_tests {
    /// The keybind has to come through `core::toggle_pause`.
    ///
    /// It called `Mpv::toggle_pause` directly, so it had none of the
    /// gap handling: set `gap(5s)`, let a track end, press play during
    /// the countdown, and mpv unpaused at an eof that immediately
    /// reported itself again, `between.cancel()` never ran so the
    /// countdown kept drawing, and nothing played until the gap
    /// expired. the bar click and enter on the player were always
    /// right, which is what made it look like a gap bug rather than a
    /// keybind one.
    ///
    /// Reads the source, the technique `track_started` and
    /// `Snapshot::capture` use: the arm needs a live mpv and the whole
    /// host loop, and a bypass is exactly the kind of thing a
    /// behavioural test in the wrong place would miss.
    #[test]
    fn the_pause_keybind_goes_through_the_shared_toggle() {
        let host = include_str!("main.rs");
        let at = host
            .find("key.code == keymap.get(KeyAction::TogglePause)")
            .expect("the pause keybind moved or was renamed");
        let arm = &host[at..at + 900];
        let end = arm.find("\n                if ").unwrap_or(arm.len());
        let arm = &arm[..end];
        assert!(
            arm.contains("toggle_pause(&player, &mut between_tracks)"),
            "the keybind pauses mpv directly again, so it has no gap \
             handling:\n{arm}"
        );
    }

    /// And the op the bar click and enter both reach.
    #[test]
    fn the_transport_op_goes_through_it_too() {
        let src = include_str!("core.rs");
        let at = src
            .find("Op::TogglePause =>")
            .expect("Op::TogglePause moved or was renamed");
        let arm = &src[at..at + 400];
        assert!(
            arm.contains("toggle_pause(core.player, core.between_tracks)"),
            "the op stopped sharing the toggle:\n{arm}"
        );
    }
}

#[cfg(test)]
mod enqueue_status_tests {
    use super::seam_tests::Harness;
    use super::*;
    use crate::mpv;

    /// A batch reports what went in, not what was asked for.
    ///
    /// `append_resolved` used to push `tracks.len()` and test only
    /// `starts_with("error")`, so an item mpv cannot play directly was
    /// dropped *and* counted: a mixed album said "queued 12 tracks"
    /// having queued nine, and never mentioned the three. the count is
    /// the whole point of the message, so an inflated one is worse
    /// than no message.
    #[test]
    #[ignore]
    fn a_batch_counts_what_went_in_and_says_what_did_not() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();

        // two playable, one that `resolve_tracks` should have expanded
        // and nobody did, which is exactly the shape that lied.
        let tracks = vec![
            SearchItem::Silence { secs: 1 },
            SearchItem::Album {
                id: "al1".into(),
                name: "crest".into(),
                artist: "bladee".into(),
                client: crate::browse::fixtures::test_client(),
            },
            SearchItem::Silence { secs: 2 },
        ];
        {
            let mut core = h.ctx(&player);
            append_resolved(&tracks, &mut core);
        }

        assert_eq!(h.queue.entries().len(), 2, "only the two that resolved");
        let said = h.notifications.drain_text().join(" | ");
        assert!(
            said.contains("queued 2 tracks"),
            "it must count what went in, not what was handed over: {said}"
        );
        assert!(
            !said.contains("queued 3 tracks"),
            "the requested count is the lie this fixed: {said}"
        );
        assert!(
            said.contains("skipped"),
            "and it must say something was dropped: {said}"
        );
    }

    /// Nothing queued is not "queued 0 tracks".
    #[test]
    #[ignore]
    fn a_batch_that_queued_nothing_does_not_claim_a_count() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let mut h = Harness::new();
        let tracks = vec![SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "bladee".into(),
            client: crate::browse::fixtures::test_client(),
        }];
        {
            let mut core = h.ctx(&player);
            append_resolved(&tracks, &mut core);
        }
        assert!(h.queue.entries().is_empty());
        let said = h.notifications.drain_text().join(" | ");
        assert!(said.contains("queued nothing"), "{said}");
        assert!(!said.contains("queued 0"), "{said}");
    }

    #[test]
    #[ignore]
    fn an_entity_that_is_not_one_track_is_refused_by_prefix() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();
        let album = SearchItem::Album {
            id: "al1".into(),
            name: "crest".into(),
            artist: "bladee".into(),
            client: crate::browse::fixtures::test_client(),
        };

        let status = enqueue_track(&player, &album, &cache, &mut queue, false);
        // this used to be a *prefix* contract, and the two callers
        // disagreed about it: `enqueue_next` read "not " while
        // `append_resolved` read only "error", so it reported this
        // album as queued. a variant cannot be half-read.
        assert_eq!(
            status,
            Enqueued::NotPlayable,
            "a refusal both callers have to see"
        );
        assert!(
            queue.entries().is_empty(),
            "a refused item must not reach the index map"
        );
        assert!(
            player
                .get_property("playlist")
                .expect("mpv reports its playlist")
                .as_array()
                .expect("an array")
                .is_empty(),
            "and nothing must reach mpv either"
        );
    }

    #[test]
    #[ignore]
    fn a_queued_track_is_queued_and_not_a_refusal_or_a_failure() {
        let player = mpv::Mpv::spawn().expect("mpv on PATH");
        let _ = player.set_property("ao", serde_json::json!("null"));
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();

        let status = enqueue_track(
            &player,
            &SearchItem::Silence { secs: 5 },
            &cache,
            &mut queue,
            false,
        );
        assert!(status.is_queued(), "{status:?}");
        assert_ne!(status, Enqueued::NotPlayable);
        assert!(!matches!(status, Enqueued::Failed(_)), "{status:?}");
        assert_eq!(queue.entries().len(), 1);
    }
}

/// The reported "pressing enter twice downloads it" bug, at the call
/// site rather than in the policy function.
///
/// `should_auto_download` has five tests and `note_playback_started`,
/// its only caller, had none, so swapping its first two arguments (the
/// day count and the threshold) left every one of those five green and
/// put the bug straight back.
#[cfg(test)]
mod auto_download_wiring_tests {
    use super::*;

    /// Writes nowhere.
    ///
    /// These tests used to redirect `XDG_CACHE_HOME` process-wide,
    /// because `note_playback_started` reached `cache::cache_dir()`
    /// through `CacheIndex::save` and would otherwise have overwritten
    /// the real `~/.cache/wim/index.ndjson` with a fixture, **which is
    /// exactly what happened**. `DownloadCtx::persist` is injected
    /// now, so a test that names this cannot touch a real path at all
    /// and nothing global is mutated to make that true.
    fn persist_nowhere(_: &CacheIndex) -> anyhow::Result<()> {
        Ok(())
    }

    /// A play index that will not write says so.
    ///
    /// It used to be `let _ = idx.save()`. That discarded result is
    /// why a test overwriting the real index was silent, and in normal
    /// use it means a read-only cache dir quietly stops the
    /// auto-download threshold working forever, since the day count it
    /// reads is exactly what fails to persist.
    #[test]
    fn a_play_index_that_cannot_be_written_is_reported() {
        fn refuse(_: &CacheIndex) -> anyhow::Result<()> {
            Err(anyhow::anyhow!("read-only file system"))
        }

        let mut h = Hooks::new();
        {
            let mut dctx = DownloadCtx {
                cache: &h.cache,
                download_tx: &h.tx,
                downloading: &mut h.downloading,
                day_threshold: 3,
                habit_auto_download: true,
                offline_download_bitrate_kbps: 192,
                offline_download_format: "opus",
                offline_cache_max_bytes: u64::MAX,
                persist: refuse,
            };
            note_playback_started(&song("s1"), &mut dctx, &mut h.notifications);
        }

        let said = h.notifications.drain_text().join(" | ");
        assert!(
            said.contains("couldn't save the play index"),
            "the failure has to reach the user: {said:?}"
        );
        assert!(said.contains("read-only"), "and say why: {said:?}");
    }

    /// The habit switch: off means a play is counted but never
    /// downloads, whatever the day count says. Only followed-artist
    /// batches and explicit downloads land in the cache then.
    #[test]
    fn habit_downloads_off_means_no_play_ever_downloads() {
        let mut h = Hooks::new();
        {
            let mut dctx = DownloadCtx {
                cache: &h.cache,
                download_tx: &h.tx,
                downloading: &mut h.downloading,
                habit_auto_download: false,
                day_threshold: 1,
                offline_download_bitrate_kbps: 192,
                offline_download_format: "opus",
                offline_cache_max_bytes: u64::MAX,
                persist: persist_nowhere,
            };
            note_playback_started(&song("s1"), &mut dctx, &mut h.notifications);
        }
        assert!(
            !h.downloading_now(),
            "a play must not download when habit downloads are off"
        );
    }

    fn song(id: &str) -> SearchItem {
        SearchItem::Song {
            id: id.into(),
            title: "icedancer".into(),
            artist: "bladee".into(),
            album: "cold visions".into(),
            client: crate::browse::fixtures::test_client(),
        }
    }

    struct Hooks {
        cache: Arc<Mutex<CacheIndex>>,
        downloading: HashSet<String>,
        notifications: Notifications,
        tx: mpsc::Sender<DownloadEvent>,
        _rx: mpsc::Receiver<DownloadEvent>,
    }

    impl Hooks {
        fn new() -> Hooks {
            let (tx, _rx) = mpsc::channel();
            Hooks {
                cache: Arc::new(Mutex::new(CacheIndex::default())),
                downloading: HashSet::new(),
                notifications: Notifications::default(),
                tx,
                _rx,
            }
        }

        fn play(&mut self, item: &SearchItem, day_threshold: u32) {
            self.play_with_profile(item, day_threshold, 192, "opus");
        }

        fn play_with_profile(
            &mut self,
            item: &SearchItem,
            day_threshold: u32,
            bitrate_kbps: u32,
            format: &'static str,
        ) {
            let mut dctx = DownloadCtx {
                cache: &self.cache,
                download_tx: &self.tx,
                downloading: &mut self.downloading,
                day_threshold,
                habit_auto_download: true,
                offline_download_bitrate_kbps: bitrate_kbps,
                offline_download_format: format,
                offline_cache_max_bytes: u64::MAX,
                persist: persist_nowhere,
            };
            note_playback_started(item, &mut dctx, &mut self.notifications);
        }

        fn downloading_now(&self) -> bool {
            !self.downloading.is_empty()
        }

        fn said_downloading(&self) -> bool {
            self.notifications
                .visible()
                .iter()
                .any(|n| n.message.contains("downloading"))
        }
    }

    /// The bug itself: four plays in one sitting are one distinct day,
    /// so nothing is cached. Swapping the two arguments makes the
    /// threshold the thing compared against 1, and the first play
    /// downloads.
    #[test]
    fn four_plays_in_one_sitting_are_still_one_day() {
        let mut hooks = Hooks::new();
        let track = song("auto-same-day");
        for _ in 0..4 {
            hooks.play(&track, 3);
        }
        assert!(
            !hooks.downloading_now(),
            "pressing enter again is not another day"
        );
        assert!(!hooks.said_downloading(), "and nothing is announced");
    }

    /// The positive control: the policy does fire, so the test above
    /// cannot be passing because the whole path is dead.
    #[test]
    fn the_third_distinct_day_caches_the_track() {
        let mut hooks = Hooks::new();
        let track = song("auto-third-day");
        {
            let mut idx = hooks.cache.lock().unwrap();
            idx.record_play("auto-third-day", "2026-10-01");
            idx.record_play("auto-third-day", "2026-10-02");
        }

        hooks.play(&track, 3);
        assert!(
            hooks.downloading_now(),
            "the third distinct day is what the threshold means"
        );
        assert!(
            hooks.said_downloading(),
            "and a download in flight is on screen"
        );
    }

    #[test]
    fn an_automatic_low_quality_download_warns_in_both_frontends() {
        let mut hooks = Hooks::new();
        let track = song("auto-low-quality");
        {
            let mut idx = hooks.cache.lock().unwrap();
            idx.record_play("auto-low-quality", "2026-10-01");
            idx.record_play("auto-low-quality", "2026-10-02");
        }

        hooks.play_with_profile(&track, 3, 96, "opus");

        let messages = hooks.notifications.drain_text().join(" | ");
        assert!(
            messages.contains("low offline audio quality"),
            "{messages:?}"
        );
        assert!(messages.contains("downloading"), "{messages:?}");
    }

    /// One in-flight download per track, however many times it is
    /// played: `downloading` is the guard, and it is read here rather
    /// than in the policy.
    #[test]
    fn a_track_already_downloading_is_not_started_twice() {
        let mut hooks = Hooks::new();
        let track = song("auto-in-flight");
        {
            let mut idx = hooks.cache.lock().unwrap();
            idx.record_play("auto-in-flight", "2026-10-01");
            idx.record_play("auto-in-flight", "2026-10-02");
        }
        hooks.play(&track, 3);
        let after_first = hooks.notifications.visible().len();
        hooks.play(&track, 3);
        assert_eq!(
            hooks.notifications.visible().len(),
            after_first,
            "a second play must not start a second transfer"
        );
    }

    /// `Pin::Pinned` is not decoration: the manifest and the pin land
    /// in the cache index before the transfer starts (so a budget
    /// eviction cannot sweep a track this batch is about to place),
    /// while `Pin::Evictable`, every manual and listening-habit
    /// download, records the source but leaves the entry evictable.
    #[test]
    fn the_pin_argument_decides_whether_the_batch_is_pinned() {
        let mut h = Hooks::new();
        for (id, pin) in [("followed", Pin::Pinned), ("manual", Pin::Evictable)] {
            let mut dctx = DownloadCtx {
                cache: &h.cache,
                download_tx: &h.tx,
                downloading: &mut h.downloading,
                day_threshold: 3,
                habit_auto_download: true,
                offline_download_bitrate_kbps: 192,
                offline_download_format: "opus",
                offline_cache_max_bytes: u64::MAX,
                persist: persist_nowhere,
            };
            download_tracks(&[song(id)], &mut dctx, &mut h.notifications, pin);
        }
        let idx = h.cache.lock().unwrap();
        assert!(
            idx.is_pinned("followed"),
            "a followed batch pins its tracks"
        );
        assert!(
            !idx.is_pinned("manual"),
            "a manual download stays evictable"
        );
        let sources: Vec<(&str, &cache::DownloadSource)> = idx.download_manifest().collect();
        let followed = sources
            .iter()
            .find(|(id, _)| *id == "followed")
            .expect("the followed batch records its manifest entry");
        assert_eq!(
            followed.1.album, "cold visions",
            "the manifest keeps the album so offline starts can rebuild the song"
        );
        assert!(
            sources.iter().any(|(id, _)| *id == "manual"),
            "the manual batch records its manifest entry too"
        );
        assert_eq!(idx.pinned_ids().collect::<Vec<_>>(), ["followed"]);
    }

    #[test]
    fn signed_watch_urls_are_never_path_resume_values() {
        let item = SearchItem::WatchSource {
            identity: crate::media::PlaybackIdentity {
                media_id: "film".into(),
                episode_id: None,
                source_id: "stable-hash".into(),
            },
            title: "Film · Source 1".into(),
            url: crate::search::EphemeralUrl::new(
                "https://cdn.invalid/film?signature=do-not-persist".into(),
            ),
        };
        assert_eq!(
            playable_path(&item).as_deref(),
            Some("https://cdn.invalid/film?signature=do-not-persist")
        );
        assert_eq!(persistent_playable_path(&item), None);
    }
}

#[cfg(test)]
mod reconcile_by_id_tests {
    use super::*;

    fn song(title: &str) -> SearchItem {
        SearchItem::LocalMusic {
            path: std::path::PathBuf::from(format!("/music/{title}.flac")),
            title: title.to_string(),
            artist: None,
            album: None,
        }
    }

    fn queue(ids: &[Option<u64>]) -> PlayQueue {
        let mut q = PlayQueue::default();
        let items = (0..ids.len()).map(|i| song(&format!("t{i}"))).collect();
        q.reset_with_ids(items, ids.to_vec());
        q
    }

    #[test]
    fn matching_lists_change_nothing() {
        let mut q = queue(&[Some(1), Some(2)]);
        assert!(
            reconcile_by_ids(&mut q, &[Some(1), Some(2)], Some(1), |_| panic!(
                "no removal"
            ))
            .is_none()
        );
    }

    #[test]
    fn entries_mpv_took_behind_our_back_are_removed_from_mpv_by_index() {
        let mut q = queue(&[Some(1), Some(2)]);
        let mut removed = Vec::new();
        let note = reconcile_by_ids(
            &mut q,
            &[Some(1), Some(7), Some(2), Some(8)],
            Some(1),
            |i| removed.push(i),
        );
        assert!(note.is_some());
        // back to front, and the middle one too: the *position* is where
        // mpv holds it, not where it would have been appended
        assert_eq!(removed, vec![3, 1]);
        assert_eq!(q.entry_ids(), &[Some(1), Some(2)]);
    }

    #[test]
    fn recorded_entries_mpv_never_took_are_forgotten_wherever_they_are() {
        let mut q = queue(&[Some(1), Some(2), Some(3)]);
        let note = reconcile_by_ids(&mut q, &[Some(1), Some(3)], Some(1), |_| {
            panic!("nothing extra")
        });
        assert!(note.is_some());
        assert_eq!(q.entry_ids(), &[Some(1), Some(3)]);
    }

    #[test]
    fn the_entry_mpv_is_playing_is_never_reconciled_away() {
        // a `loadfile replace` whose reply never came: mpv plays id 9, which
        // the queue never recorded, and every recorded entry is gone
        let mut q = queue(&[Some(1), Some(2)]);
        let note = reconcile_by_ids(&mut q, &[Some(9)], Some(9), |_| panic!("must not remove"));
        assert!(note.is_none());
        assert_eq!(q.entry_ids(), &[Some(1), Some(2)]);
    }

    #[test]
    fn without_ids_only_the_length_can_be_compared() {
        let mut q = queue(&[None, None, None]);
        let mut removed = Vec::new();
        reconcile_by_ids(&mut q, &[None, None, None, None, None], None, |i| {
            removed.push(i)
        });
        assert_eq!(removed, vec![4, 3]);
        reconcile_by_ids(&mut q, &[None], None, |_| {});
        assert_eq!(q.entries().len(), 1);
    }
}

#[cfg(test)]
mod reconcile_trigger_tests {
    use super::*;

    /// "timed out waiting for mpv reply" is what `mpv.rs` produces for a
    /// reply deadline; a batch error carrying it must reconcile.
    #[test]
    fn a_timed_out_batch_error_triggers_the_reconcile() {
        let errors = vec![
            "mpv refused: bad path".to_string(),
            "timed out waiting for mpv reply".to_string(),
        ];
        let mut calls = 0;
        let note = reconcile_when_timed_out(&errors, || {
            calls += 1;
            Some("reconciled".to_string())
        });
        assert_eq!(calls, 1);
        assert_eq!(note.as_deref(), Some("reconciled"));
    }

    #[test]
    fn a_batch_without_a_timeout_does_not_reconcile() {
        for errors in [
            vec![],
            vec!["mpv refused: bad path".to_string()],
            vec!["error: no such file".to_string()],
        ] {
            let note = reconcile_when_timed_out(&errors, || panic!("must not reconcile"));
            assert!(note.is_none());
        }
    }
}

#[cfg(test)]
mod record_appended_tests {
    use super::*;

    fn pairs(secs: &[u64]) -> Vec<(SearchItem, String)> {
        secs.iter()
            .map(|&s| (SearchItem::Silence { secs: s }, format!("p{s}")))
            .collect()
    }

    fn secs(q: &PlayQueue) -> Vec<u64> {
        q.entries()
            .iter()
            .map(|i| match i {
                SearchItem::Silence { secs } => *secs,
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn all_ok_keeps_order_and_ids() {
        let mut q = PlayQueue::default();
        let (n, errs) = record_appended(
            &mut q,
            pairs(&[1, 2, 3]),
            vec![Ok(Some(10)), Ok(Some(11)), Ok(Some(12))],
        );
        assert_eq!((n, errs.len()), (3, 0));
        assert_eq!(secs(&q), vec![1, 2, 3]);
        assert_eq!(q.entry_ids(), &[Some(10), Some(11), Some(12)]);
    }

    #[test]
    fn a_failed_middle_entry_is_dropped_and_ids_line_up() {
        let mut q = PlayQueue::default();
        let (n, errs) = record_appended(
            &mut q,
            pairs(&[1, 2, 3]),
            vec![Ok(Some(10)), Err(anyhow::anyhow!("boom")), Ok(Some(12))],
        );
        assert_eq!(n, 2);
        assert_eq!(errs, vec!["boom".to_string()]);
        assert_eq!(secs(&q), vec![1, 3]);
        assert_eq!(q.entry_ids(), &[Some(10), Some(12)]);
    }

    #[test]
    fn all_err_leaves_the_queue_unchanged() {
        let mut q = PlayQueue::default();
        let (n, errs) = record_appended(
            &mut q,
            pairs(&[1, 2]),
            vec![Err(anyhow::anyhow!("a")), Err(anyhow::anyhow!("b"))],
        );
        assert_eq!(n, 0);
        assert_eq!(errs.len(), 2);
        assert!(q.entries().is_empty());
        assert!(q.entry_ids().is_empty());
    }

    #[test]
    fn a_missing_id_is_stored_as_none() {
        let mut q = PlayQueue::default();
        let (n, _) = record_appended(&mut q, pairs(&[7]), vec![Ok(None)]);
        assert_eq!(n, 1);
        assert_eq!(q.entry_ids(), &[None]);
    }
}

/// Core functions driven through the `Player` seam with a `FakePlayer`:
/// no mpv, so these run in the default test set.
#[cfg(test)]
mod fake_player_tests {
    use super::*;
    use crate::player::FakePlayer;

    fn queue_of(n: usize) -> PlayQueue {
        let mut q = PlayQueue::default();
        q.reset(
            (0..n)
                .map(|s| SearchItem::Silence { secs: s as u64 + 1 })
                .collect(),
        );
        q
    }

    #[test]
    fn skip_next_issues_one_playlist_next_per_step() {
        let player = FakePlayer::new();
        let q = queue_of(3);
        assert_eq!(skip_next(&player, &q, 2), Skipped::All);
        assert_eq!(player.calls(), ["playlist_next()", "playlist_next()"]);
    }

    #[test]
    fn skip_next_clamps_and_never_asks_the_player_at_the_end() {
        let player = FakePlayer::new();
        assert_eq!(
            skip_next(&player, &queue_of(2), 5),
            Skipped::Short { steps: 1 }
        );
        assert_eq!(player.calls(), ["playlist_next()"]);
        let idle = FakePlayer::new();
        assert_eq!(skip_next(&idle, &queue_of(1), 1), Skipped::AtTheEnd);
        assert!(idle.calls().is_empty());
    }

    #[test]
    fn skip_next_reports_a_player_failure() {
        let player = FakePlayer::new();
        player.fail("playlist_next");
        assert!(matches!(
            skip_next(&player, &queue_of(3), 1),
            Skipped::Failed(_)
        ));
    }

    #[test]
    fn set_vid_for_item_sets_track_mode_then_title() {
        let player = FakePlayer::new();
        let item = SearchItem::Silence { secs: 5 };
        set_vid_for_item(&player, &item);
        assert_eq!(
            player.calls(),
            [
                format!("set_video_track({})", video_track_mode(&item)),
                format!("set_media_title({})", label(&item)),
            ]
        );
    }

    #[test]
    fn current_volume_reads_the_scripted_value() {
        let player = FakePlayer::new();
        assert_eq!(current_volume(&player), None);
        player.script_read("volume", 42.0);
        assert_eq!(current_volume(&player), Some(42.0));
    }

    /// Selecting a song while the current one is paused has to start
    /// the new one. `loadfile` leaves mpv's `pause` property untouched,
    /// so a fresh session used to inherit the old pause and play
    /// silently until space was pressed.
    #[test]
    fn a_new_session_unpauses_the_player() {
        let player = FakePlayer::new();
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![SearchItem::Silence { secs: 1 }],
            SessionStart::New,
        );
        assert!(played, "{status}");
        assert!(
            player.calls().iter().any(|call| call == "set_pause(false)"),
            "picking a song has to unpause: {:?}",
            player.calls()
        );
    }

    /// The rewrites that are the *same* session (back, undo, loop-all
    /// restart) have to leave a user's pause alone.
    #[test]
    fn keeping_a_session_leaves_the_pause_alone() {
        let player = FakePlayer::new();
        let cache = Arc::new(Mutex::new(CacheIndex::default()));
        let mut queue = PlayQueue::default();
        let (status, played) = load_playlist(
            &player,
            &cache,
            &mut queue,
            vec![SearchItem::Silence { secs: 1 }],
            SessionStart::Keep,
        );
        assert!(played, "{status}");
        assert!(
            !player
                .calls()
                .iter()
                .any(|call| call.starts_with("set_pause")),
            "a kept session must not touch the transport: {:?}",
            player.calls()
        );
    }
}
