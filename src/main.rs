//! `wim`: the full pane ui. One of two front-ends over the `wim`
//! library; `shellswim` is the other. Everything not about panes,
//! focus and menus lives in the library, not here.

use wim::cli;
use wim::playback_status;
#[cfg(feature = "dev-telemetry")]
use wim::trace;
use wim::ui::settings_menu::Field as SettingsField;
use wim::{
    anim, app, browse, cache, config, coverart, eq, favorites, hit, keymap, library, listenbrainz,
    lyrics, mpv, persistence, queues, search, shellsong, shellsong_host, statusfeed, suggest, term,
    ui,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui_image::StatefulImage;

use wim::catalog::{
    apply_sync_result, edit_servers, merge_catalog_into_app, spawn_background_sync,
    sync_still_starting, BackgroundSyncResult, SyncStatus,
};
use wim::core::{
    append_resolved, apply_eq_row, apply_op, browse_session, client_for, dispatch_action,
    download_resolved, download_tracks, drained, drive, eq_preset_names, fire_scrobble,
    fire_subtitle_fetch, front_resolved, go_to_previous, load_playlist, lyrics_path, lyrics_query,
    lyrics_remote, note_playback_started, notify_query_changed, op_done, op_fail, op_note,
    open_starred, playing_duration, print_listing, resolve_followed_artist, save_playback_state,
    scrobble_metadata, set_vid_for_item, shellsong_focus, spawn_background_search, start_session,
    start_tracking_playback, suggestion_starred_keys, sweep_cache, toggle_star, track_started,
    BetweenTracks, CoreCtx, Dispatch, DownloadCtx, Drained, Drive, Intent, Pin,
    RemoteSearchOutcome, RemoteSearchQuery, Report, Resolution, ScrobbleState, SelectStep,
    SessionStart, StarFailed, Surface, TrackResolver,
};
use wim::download::DownloadEvent;
use wim::enrich::{
    next_enrichment_job, recompute_suggestions, spawn_background_enrichment, EnrichmentEvent,
    EnrichmentJob, Warmup,
};
use wim::eq_menu_keys::{
    adjust_eq_band, eq_label, eq_menu_editor_key, eq_saved_row_hint, persist_eq,
};
use wim::focus::{focus_direction_key, focus_in_direction, InputMode};
use wim::graphics::{cell_aspect, probe_start_allowed, protocol_image, ArtProbe, ProtocolCache};
use wim::keymap::{key_label, KeyAction, Keymap};
use wim::layout::{PanelLayout, ResizePanel};
use wim::lyricspane::LyricsPane;
use wim::navmanager::{NavManager, NavManagerStep};
use wim::notify::{Notifications, Severity};
use wim::onboarding::{Onboarding, Step};
use wim::playqueue::{PlayQueue, PosChange};
use wim::search::SearchItem;
use wim::shellsong::{Console, ConsoleAction, ViewTarget};
use wim::shellsong_host::{CorpusCandidates, Ramp, SearchSettle, SleepStep};
use wim::subtitle_align::{
    self, Event as AlignmentEvent, Request as AlignmentRequest, SubtitleInput,
};
use wim::theme::{shade, NEAR_BLACK, NEAR_WHITE};
use wim::transport::{
    activate_transport, commit_scrub, now_playing_is_video, ScrubAt, TransportCtx,
};
use wim::ui::banner::Banner;
use wim::ui::browse::BrowseListView;
use wim::ui::controlsbar::{
    self, ControlsBar, Field, Nav, NavKeys, Scrub, SCRUB_STEP, SCRUB_STEP_COARSE,
};
use wim::ui::divider::{HorizontalRule, VerticalRule};
use wim::ui::gap::Gap;
use wim::ui::login::{LoginForm, LoginView};
use wim::ui::lyrics_view::LyricsView;
use wim::ui::miniplayer::MiniPlayerBar;
use wim::ui::nav_manager::NavManagerListView;
use wim::ui::notify::NotificationOverlay;
use wim::ui::onboarding::{
    ControlsView, DoneView, LibraryPathsView, ListenBrainzView, LyricsSetupView, WelcomeView,
};
use wim::ui::player::PlayerView;
use wim::ui::results_list::{label, ResultsList};
use wim::ui::searchbox::SearchBox;
use wim::ui::shellsong::ShellsongConsole;
use wim::ui::visualizer::{SpectrumMeter, SpectrumSmoother};
use wim::Focus;

/// The one way a browse view is opened, so the keyboard's two enter
/// paths (a search result, and an album picked out of the artist
/// profile's ALBUMS column) and any pointer activation of the same
/// rows cannot drift apart; nothing here touches the network, the
/// loader's workers do. A kind with nothing to browse is a no-op.
///
/// `last` remembers the item the open view was built from, which is
/// what the recovery path needs to refresh the view after a server
/// comes back (see the sync drain); cleared wherever the view is
/// closed or replaced by one the loader did not open.
#[allow(clippy::too_many_arguments)]
fn open_browse(
    item: &SearchItem,
    loader: &mut browse::Loader,
    view: &mut Option<browse::BrowseView>,
    last: &mut Option<SearchItem>,
    browse_art: &mut ProtocolCache,
    focus: &mut Focus,
    player_minimized: &mut bool,
    fallback: browse::Fallback,
) {
    let Some(opened) = loader.open(item, fallback) else {
        return;
    };
    *last = Some(item.clone());
    show_listing(opened, view, browse_art, focus, player_minimized);
}

/// The tail of `open_browse`, also used directly for a page that is
/// already built.
fn show_listing(
    opened: browse::BrowseView,
    view: &mut Option<browse::BrowseView>,
    browse_art: &mut ProtocolCache,
    focus: &mut Focus,
    player_minimized: &mut bool,
) {
    // the previous view's cover must not sit under the new title; the
    // new one is built when `Loader::poll` hands the image over.
    browse_art.clear();
    *view = Some(opened);
    // The player renderer has priority over the browse view while it is
    // maximized. Without minimizing here, a running video keeps covering
    // the very browse view we just focused, so Enter appears to do
    // nothing and its inline frames stay stuck over the workspace.
    focus_open_browse(focus, player_minimized);
}

fn focus_open_browse(focus: &mut Focus, player_minimized: &mut bool) {
    *player_minimized = true;
    // opening something to browse and then still needing a separate
    // keypress just to be able to scroll it read as "enter doesn't do
    // anything"; land with it already focused instead.
    *focus = Focus::Workspace;
}

/// The downloaded stand-ins an opened page falls back to when its
/// server fetch fails (see `browse::Fallback`); split out so the
/// several places that open a page cannot disagree on how they are
/// built. The lock is taken for the build only.
fn browse_fallback(
    item: &SearchItem,
    corpus: &search::Corpus,
    cache: &Arc<Mutex<cache::CacheIndex>>,
) -> browse::Fallback {
    browse::Fallback::for_item(
        item,
        corpus,
        &cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Bookkeeping for `config::Config::auto_download_artists`, one entry
/// per (artist, server): each pair is resolved exactly once per
/// online period (a server seen failing forgets it, so coming back
/// runs the whole list again), and an artist no configured server has
/// is warned about exactly once. Pure state with no I/O so the rules
/// below are testable; the main loop owns one and threads report in
/// over `followed_rx`.
#[derive(Default)]
struct FollowedArtists {
    /// (lowercased artist, server url) resolved since that server was
    /// last seen failing.
    resolved: HashSet<(String, String)>,
    /// (lowercased artist, server url) pairs that came back with an
    /// answer, whatever it contained.
    answered: HashSet<(String, String)>,
    /// lowercased artist names at least one server has.
    found: HashSet<String>,
    /// lowercased artist names the user has already been told about.
    warned: HashSet<String>,
}

impl FollowedArtists {
    /// Whether this (artist, server) pair still owes a resolution this
    /// online period; claims it when so.
    fn claim(&mut self, artist: &str, server: &str) -> bool {
        self.resolved
            .insert((artist.to_lowercase(), server.to_string()))
    }

    /// A server failed to answer: what it had is no longer known, and
    /// the next period that reaches it must resolve its artists again.
    /// Its answers are forgotten too, so the warn-once below only ever
    /// counts servers of the period that is running now.
    fn forget_server(&mut self, server: &str) {
        self.resolved.retain(|(_, s)| s != server);
        self.answered.retain(|(_, s)| s != server);
    }

    /// A resolution came back. Returns whether the user should be
    /// told this artist is on no configured server: every server has
    /// answered for it this period, none had it, and it has not been
    /// said before.
    fn note_answer(&mut self, artist: &str, server: &str, found: bool, servers: usize) -> bool {
        let name = artist.to_lowercase();
        self.answered.insert((name.clone(), server.to_string()));
        if found {
            self.found.insert(name.clone());
        }
        if self.found.contains(&name) || self.warned.contains(&name) {
            return false;
        }
        let answered = self.answered.iter().filter(|(a, _)| *a == name).count();
        if answered < servers {
            return false;
        }
        self.warned.insert(name)
    }
}

/// What a followed-artist worker reports back: the artist's name, the
/// server url it asked, and its songs (or why it could not get them).
type FollowedBatch = (String, String, Result<Vec<SearchItem>, String>);

/// One background resolution per configured followed artist on the
/// server that just answered (see `FollowedArtists` for the dedupe
/// rules). The client is one already carrying that server's rows where
/// there is one (`client_for`), so resolved songs join the same
/// `Arc<Client>` their catalog rows hold; a client that cannot be
/// built at all is owed to the user, one artist toast, not silently
/// skipped.
fn spawn_followed_resolutions(
    url: &str,
    cfg: &config::Config,
    corpus: &search::Corpus,
    followed: &mut FollowedArtists,
    tx: &mpsc::Sender<FollowedBatch>,
    notifications: &mut Notifications,
) {
    if cfg.auto_download_artists.is_empty() {
        return;
    }
    let live = corpus.remote_clients();
    for artist in &cfg.auto_download_artists {
        if !followed.claim(artist, url) {
            continue;
        }
        let Some(nav) = cfg.navidrome_servers.iter().find(|nav| nav.url == url) else {
            continue;
        };
        match client_for(nav, &live) {
            Ok(client) => {
                let (name, url, tx) = (artist.clone(), url.to_string(), tx.clone());
                // one thread per artist and server: a discography is
                // dozens of round trips and none of them belong on the
                // input path (or serialized behind another artist's).
                std::thread::spawn(move || {
                    let songs = resolve_followed_artist(&client, &name);
                    let _ = tx.send((name, url, songs));
                });
            }
            Err(why) => {
                notifications.push(Severity::Alert, format!("{artist}: {why}"));
            }
        }
    }
}

fn update_playlist_position(
    queue: &mut PlayQueue,
    view: Option<&mut browse::BrowseView>,
    shuffle: bool,
    position: i64,
) -> Option<SearchItem> {
    advance_queue(queue, view, shuffle, |queue| queue.set_pos(position))
}

/// mpv started the entry with this id (its `start-file` event). Resolved by
/// id, so an event that was in flight when the playlist was rewritten
/// resolves to nothing instead of to whatever now sits at its position.
fn update_playing_entry(
    queue: &mut PlayQueue,
    view: Option<&mut browse::BrowseView>,
    shuffle: bool,
    entry_id: u64,
) -> Option<SearchItem> {
    advance_queue(queue, view, shuffle, |queue| {
        queue.set_playing_entry(entry_id)
    })
}

fn advance_queue(
    queue: &mut PlayQueue,
    view: Option<&mut browse::BrowseView>,
    shuffle: bool,
    resolve: impl FnOnce(&mut PlayQueue) -> PosChange,
) -> Option<SearchItem> {
    let previous = queue.current().cloned();
    if !matches!(resolve(queue), PosChange::Advanced(_)) {
        return None;
    }
    let next = queue.current().cloned();
    if !shuffle {
        if let (Some(view), Some(previous), Some(next)) = (view, previous.as_ref(), next.as_ref()) {
            view.follow_next(previous, next);
        }
    }
    next
}

/// Crossterm's mouse event, reduced to what `hit::act` decides from.
/// Only the left button is wired up: no other button means anything
/// anywhere in this app, and a terminal reporting one should not be
/// able to press a control by accident.
fn mouse_kind(kind: MouseEventKind) -> hit::Kind {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => hit::Kind::Down,
        MouseEventKind::Drag(MouseButton::Left) => hit::Kind::Drag,
        MouseEventKind::Up(MouseButton::Left) => hit::Kind::Up,
        MouseEventKind::ScrollUp => hit::Kind::WheelUp,
        MouseEventKind::ScrollDown => hit::Kind::WheelDown,
        _ => hit::Kind::Other,
    }
}

// ------------------------------------------------------ shellsong

/// wim's half of the seam: the pane state the core deliberately does
/// not hold, bundled per use the way `CoreCtx` is. Every method here
/// is the same write the matching keybind makes, so a shellsong
/// command and a keypress cannot drift; see docs/library-seam.md.
struct WimSurface<'a> {
    focus: &'a mut Focus,
    browse_view: &'a mut Option<browse::BrowseView>,
    /// The item the open browse view was built from (see
    /// `open_browse`); the recovery refresh needs it to reopen.
    last_browse: &'a mut Option<SearchItem>,
    browse_loader: &'a mut browse::Loader,
    browse_art: &'a mut ProtocolCache,
    player_minimized: &'a mut bool,
    flash: &'a mut Option<(Field, Instant)>,
    console_open: &'a mut bool,
    queue_selected: &'a mut usize,
    queue_view_open: &'a mut bool,
    suggestions: &'a mut Option<suggest::Suggestions>,
    suggestions_selected: &'a mut usize,
    settings_menu_open: &'a mut bool,
    keybinds_menu_open: &'a mut bool,
    keybinds_menu_selected: &'a mut usize,
    eq_menu: &'a mut ui::eq_menu::EqMenuPane,
    crossfade_open: &'a mut bool,
    /// Reset when the menu opens, so a half-typed name editor or an
    /// armed delete cannot survive a close and reopen. The click path
    /// always did this; `view(eq)` did not, and routing the click
    /// through the op made that difference visible. Fixed here rather
    /// than preserved, since opening fresh is right either way.
    undo_menu_open: &'a mut bool,
    /// Where `Surface::queue_program` puts the per-identity ops a
    /// newly started track asked for. The trait's default *drops*
    /// them, and `identity_settings` has already recorded them in
    /// `Overridden` as applied by then, so a default here would
    /// restore the next unbound track to a value nothing ever set
    /// (docs/undo.md).
    shellsong_queued: &'a mut Option<Box<shellsong::Program>>,
    bottombar_selected: Field,
    scrub: &'a mut Option<Scrub>,
    scrub_pending: &'a mut bool,
    scrub_sent_at: &'a mut Option<Instant>,
    elapsed_secs: Option<f64>,
    duration_secs: Option<f64>,
}

impl Surface for WimSurface<'_> {
    fn front_end(&self) -> &'static str {
        "wim"
    }

    /// The same slot the advance hook writes directly; the step loop
    /// picks it up next frame.
    fn queue_program(&mut self, ops: Vec<shellsong::Op>) {
        if !ops.is_empty() {
            *self.shellsong_queued = Some(Box::new(shellsong::Program::of(ops)));
        }
    }

    /// A focused browse view owns the highlight, otherwise the
    /// sidebar does; exactly how the star and download keys resolve
    /// it.
    fn selection(&self, core: &CoreCtx) -> Option<SearchItem> {
        if let (Some(bv), Focus::Workspace) = (self.browse_view.as_ref(), *self.focus) {
            return if bv.albums_focused {
                bv.albums.get(bv.albums_selected).cloned()
            } else {
                bv.tracks.get(bv.selected).cloned()
            };
        }
        core.app.selected_result().cloned()
    }

    fn focus(&self) -> shellsong::Focus {
        shellsong_focus(*self.focus)
    }

    fn browsing(&self) -> bool {
        self.browse_view.is_some()
    }

    fn open_screen(&mut self, target: ViewTarget, core: &mut CoreCtx) -> (Dispatch, Report) {
        open_wim_screen(target, core, self)
    }

    fn move_selection(&mut self, step: SelectStep, core: &mut CoreCtx) -> (Dispatch, Report) {
        move_wim_selection(step, core, self)
    }

    fn go_browse_row(&mut self, core: &mut CoreCtx) -> (Dispatch, Report) {
        let session = self
            .browse_view
            .as_ref()
            .map(browse_session)
            .unwrap_or_default();
        match start_session(session, true, core, self) {
            Ok(status) => op_note(status),
            Err(why) => op_fail(why),
        }
    }

    fn open_browse(&mut self, item: &SearchItem, core: &mut CoreCtx) -> (Dispatch, Report) {
        // the view itself (title, and "loading..." until the tracks
        // land) is the confirmation; no status line echo. nothing
        // here waits on the network: the loader answers at once and
        // fills the view in from `Loader::poll`.
        let fallback = browse_fallback(item, &core.app.corpus, core.cache);
        open_browse(
            item,
            self.browse_loader,
            self.browse_view,
            self.last_browse,
            self.browse_art,
            self.focus,
            self.player_minimized,
            fallback,
        );
        op_done()
    }

    fn open_listing(
        &mut self,
        title: &str,
        subtitle: &str,
        tracks: Vec<SearchItem>,
        _core: &mut CoreCtx,
    ) -> (Dispatch, Report) {
        // a prebuilt listing (the starred view) replaces whatever the
        // loader opened, so the recovery refresh must not try to
        // reopen the old item over it.
        *self.last_browse = None;
        let opened = self.browse_loader.open_listing(title, subtitle, tracks);
        show_listing(
            opened,
            self.browse_view,
            self.browse_art,
            self.focus,
            self.player_minimized,
        );
        op_done()
    }

    fn bar_field(&self) -> Option<Field> {
        Some(self.bottombar_selected)
    }

    fn open_scrub(&mut self, _core: &mut CoreCtx) -> (Dispatch, Report) {
        if wim::transport::open_scrub(
            wim::transport::ScrubAt::Position,
            self.elapsed_secs,
            self.duration_secs,
            self.scrub,
            self.scrub_pending,
            self.scrub_sent_at,
        ) {
            op_done()
        } else {
            op_fail("nothing to scrub")
        }
    }

    fn open_crossfade(&mut self) -> (Dispatch, Report) {
        *self.crossfade_open = true;
        *self.focus = Focus::BottomBar;
        op_done()
    }

    fn flash(&mut self, field: Field) {
        *self.flash = Some((field, Instant::now()));
    }

    fn minimize_player(&mut self, minimize: bool) {
        *self.player_minimized = minimize;
    }

    fn queue_cursor(&mut self) -> Option<&mut usize> {
        Some(self.queue_selected)
    }

    fn close_console(&mut self) {
        *self.console_open = false;
    }
}

/// How long the sleep timer's fade-out runs for, which is the
/// crossfade length. Clamped on the way in because this value comes
/// from the config file: `Duration::from_secs_f64` aborts the process
/// on a negative, nan or infinite one, and the settings menu only ever
/// bounded its own steps.
fn fade_span(secs: f64) -> Duration {
    Duration::from_secs_f64(config::crossfade_seconds(secs))
}

/// Where a cursor over `count` rows lands after `step`. The one rule
/// for it: every list pane and every j/k copy goes through here, so
/// there is no second version to get the empty case wrong. Stays in
/// usize and saturates, so an empty list has no negative last row and
/// a cursor left past the end comes back to it.
fn step_in_list(at: usize, count: usize, step: SelectStep) -> usize {
    let last = count.saturating_sub(1);
    match step {
        SelectStep::By(d) if d < 0 => at.saturating_sub(d.unsigned_abs() as usize).min(last),
        SelectStep::By(d) => at.saturating_add(d as usize).min(last),
        SelectStep::Top => 0,
        SelectStep::Bottom => last,
    }
}

/// The selection `up()`/`down()`/`top()`/`bottom()` move is whichever
/// pane owns the keyboard, exactly as j/k and gg/G do: a focused
/// browse view, suggestions menu or queue view owns its own cursor,
/// otherwise it is the sidebar's results list.
fn move_wim_selection(
    step: SelectStep,
    core: &mut CoreCtx,
    surf: &mut WimSurface,
) -> (Dispatch, Report) {
    if *surf.focus == Focus::Workspace {
        if let Some(bv) = surf.browse_view.as_mut() {
            match step {
                SelectStep::By(d) => {
                    for _ in 0..d.unsigned_abs() {
                        if d < 0 {
                            bv.prev();
                        } else {
                            bv.next();
                        }
                    }
                }
                SelectStep::Top if bv.albums_focused => bv.albums_selected = 0,
                SelectStep::Bottom if bv.albums_focused => {
                    bv.albums_selected = bv.albums.len().saturating_sub(1);
                }
                SelectStep::Top => {
                    bv.selected = bv.visible_track_indices().first().copied().unwrap_or(0);
                }
                SelectStep::Bottom => {
                    bv.selected = bv.visible_track_indices().last().copied().unwrap_or(0);
                }
            }
            return op_done();
        }
        if let Some(sug) = surf.suggestions.as_ref() {
            let count = ui::suggestions::count(sug);
            *surf.suggestions_selected = step_in_list(*surf.suggestions_selected, count, step);
            return op_done();
        }
        if *surf.queue_view_open {
            let order = ui::queue::selectable(core.queue.entries(), core.queue.pos());
            if order.is_empty() {
                return op_fail("the queue is empty");
            }
            let at = order
                .iter()
                .position(|i| *i == *surf.queue_selected)
                .unwrap_or(0);
            *surf.queue_selected = order[step_in_list(at, order.len(), step)];
            return op_done();
        }
    }
    match step {
        SelectStep::By(d) => core.app.move_selection(d as isize),
        SelectStep::Top => core.app.select_top(),
        SelectStep::Bottom => core.app.select_bottom(),
    }
    op_done()
}

/// `view(target)`: the one screen-opening op. Every target writes the
/// same state its own keybind writes; the four listings and `help`
/// print into the scrollback instead and leave the console up (see
/// `ViewTarget::is_screen`).
fn open_wim_screen(
    target: ViewTarget,
    core: &mut CoreCtx,
    surf: &mut WimSurface,
) -> (Dispatch, Report) {
    match target {
        ViewTarget::Now => {
            if core.now_playing.is_none() {
                return op_fail("nothing is playing");
            }
            *surf.player_minimized = false;
            op_done()
        }
        ViewTarget::Suggestions => {
            let starred = suggestion_starred_keys(core.remote_starred, core.favorites);
            let catalog = suggest::Catalog::from_corpus(&core.app.corpus);
            let guard = core
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let suggestions = suggest::suggest(&suggest::Request::new(
                &catalog,
                &guard,
                &starred,
                cache::now_secs(),
            ));
            drop(guard);
            // refused rather than installed, by the one rule both
            // entry points share; see `suggestions_or_reason`.
            let suggestions = match suggestions_or_reason(suggestions, core.app) {
                Ok(built) => built,
                Err(why) => return op_fail(why),
            };
            let total = ui::suggestions::count(&suggestions);
            *surf.suggestions = Some(suggestions);
            *surf.suggestions_selected = 0;
            *surf.focus = Focus::Workspace;
            op_note(format!("{total} suggestions"))
        }
        ViewTarget::Settings => {
            *surf.settings_menu_open = true;
            op_done()
        }
        ViewTarget::Keybinds => {
            *surf.keybinds_menu_open = true;
            *surf.keybinds_menu_selected = 0;
            op_done()
        }
        ViewTarget::Eq => {
            // one call: open, reset, and place the cursor on the
            // curve in use. those were three statements and the other
            // opener forgot the middle one.
            surf.eq_menu
                .open(core.app.eq_source, core.cfg.eq_custom_presets.len());
            op_done()
        }
        ViewTarget::Undo => {
            if core.undo.is_empty() {
                // an empty tree is a blank screen that reads as
                // broken; saying so outright is the whole answer.
                return op_fail("nothing has been done yet");
            }
            *surf.undo_menu_open = true;
            op_done()
        }
        ViewTarget::Lyrics => open_wim_lyrics(core),
        // `is_screen()` routes the five listings to
        // `core::print_listing` before this is called; honoured here
        // too rather than unreachable, so the two cannot drift.
        ViewTarget::Queue
        | ViewTarget::Index
        | ViewTarget::History
        | ViewTarget::Messages
        | ViewTarget::Playlists
        | ViewTarget::Vars
        | ViewTarget::Bindings
        | ViewTarget::Help => print_listing(target, core),
        ViewTarget::Starred => {
            let live = core.app.corpus.remote_clients();
            // the loader owns this view now, so its own generation bump
            // disowns anything still in flight; no separate invalidate.
            let (bv, unreachable) = open_starred(
                surf.browse_loader,
                &core.cfg.navidrome_servers,
                core.favorites,
                &live,
            );
            // a server missing from a starred list with no reason
            // given is the whole point of carrying these up.
            for why in unreachable {
                core.notifications
                    .push(Severity::Alert, format!("starred: {why}"));
            }
            let count = bv.tracks.len();
            *surf.browse_view = Some(bv);
            // same as opening an album: the listing draws its own
            // cursor, so j/k have to move it rather than the hidden
            // sidebar behind it.
            *surf.focus = Focus::Workspace;
            op_note(format!("{count} starred"))
        }
    }
}

/// `view(lyrics)`: asks for the same fetch the lyrics keybind does and
/// returns at once; the reply opens the pane from the main loop's
/// drain, so the console gets "fetching" rather than a frozen ui.
fn open_wim_lyrics(core: &mut CoreCtx) -> (Dispatch, Report) {
    let Some(item) = core.now_playing.clone() else {
        return op_fail("nothing is playing");
    };
    let Some((artist, title, album)) = lyrics_query(&item) else {
        return op_fail("no lyrics for this item");
    };
    let name = label(&item);
    if let Some((server, id)) = lyrics_remote(&item) {
        core.lyrics_loader.request_subsonic(
            core.lyrics_client,
            server,
            id,
            name.clone(),
            &artist,
            &title,
            &album,
            None,
        );
    } else if let Some(path) = lyrics_path(&item) {
        core.lyrics_loader.request_local(
            core.lyrics_client,
            name.clone(),
            &artist,
            &title,
            &album,
            None,
            path,
        );
    } else {
        core.lyrics_loader.request(
            core.lyrics_client,
            name.clone(),
            &artist,
            &title,
            &album,
            None,
        );
    }
    op_note(format!("fetching lyrics for {name}"))
}

/// How often the main loop re-sweeps the download cache for stale
/// (unplayed past `cfg.cache_eviction_days`) files, on top of the
/// sweep that always runs once at startup; cheap local filesystem
/// work, not worth its own background thread the way network sync is.
const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// `dir`: -1.0 or 1.0. One step per field, matching `ui::subtitle_menu`'s
/// field order; kept as a plain index match rather than a generic
/// field-descriptor table since there are only seven of these and
/// their underlying types (f64/u32/f32) don't share one anyway.
fn adjust_subtitle_field(sub: &mut config::SubtitleConfig, field: usize, dir: f64) {
    match field {
        0 => sub.delay_secs = (sub.delay_secs + dir * 0.5).clamp(-30.0, 30.0),
        1 => {
            sub.font_size = (sub.font_size as i64 + (dir * 2.0) as i64).clamp(10, 100) as u32;
        }
        2 => {
            sub.position = (sub.position as i64 + (dir * 5.0) as i64).clamp(0, 150) as u32;
        }
        3 => sub.outline_size = (sub.outline_size + dir * 0.5).clamp(0.0, 5.0),
        4 => sub.background_opacity = (sub.background_opacity + dir * 0.1).clamp(0.0, 1.0),
        5 => sub.blur = (sub.blur + dir * 0.5).clamp(0.0, 10.0),
        6 => sub.color_level = (sub.color_level + dir as f32 * 0.05).clamp(0.0, 1.0),
        _ => {}
    }
}

fn alignment_item_key(item: Option<&SearchItem>) -> Option<String> {
    match item {
        Some(SearchItem::LocalVideo { path, .. }) => Some(path.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// Warns once, right after a profile is saved, that the password it
/// just persisted is cleartext. Typing credentials into the app is the
/// only way it can store them (subsonic auth needs the cleartext for
/// every request), so this isn't a thing to fix silently; it's a thing
/// the user has to know in order to choose `password_file` instead.
fn warn_plaintext_password(cfg: &config::Config, notifications: &mut Notifications) {
    let path = config::config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "config.toml".to_string());
    let _ = cfg;
    notifications.push(
        Severity::Alert,
        format!(
            "password saved in cleartext (0600) at {path}; use password_file for a secret manager"
        ),
    );
}

fn navidrome_config_from_form(form: &LoginForm) -> config::NavidromeConfig {
    config::NavidromeConfig {
        url: form.url.clone(),
        username: form.username.clone(),
        password: Some(form.password.clone()),
        password_file: None,
        max_bitrate_kbps: None,
        transcode_format: None,
    }
}

/// What an empty corpus is still waiting on, or `None` once both the
/// local scan and the first server sync have reported in. Startup fills
/// the corpus from two background threads, so "nothing found" is only
/// honest after both have answered; until then this says which. Kept
/// short enough to fit the sidebar's width without being truncated
/// (see `ui::results_list`).
fn loading_message(scanning_library: bool, syncing_servers: bool) -> Option<&'static str> {
    match (scanning_library, syncing_servers) {
        (true, true) => Some("loading library..."),
        (true, false) => Some("scanning local library..."),
        (false, true) => Some("connecting to navidrome..."),
        (false, false) => None,
    }
}

/// Why there is nothing to suggest, in the voice
/// `empty_results_message` sets: a refusal that does not say what to do
/// instead is barely better than the dead-end pane it replaced.
///
/// The three cases are genuinely different. An empty corpus mid-scan
/// is "wait"; an empty corpus with nothing in flight is "your library
/// is not set up"; and a full corpus with no suggestions is the only
/// one that is actually about suggestions, since they are built from
/// what has been played.
/// Rebuilds saved queue paths into items, counting the ones that no
/// longer resolve.
///
/// `resolve` is a parameter because the real one stats the filesystem
/// (`is_file`), which is both the reason this is deferred past the
/// first frame and the reason a test cannot use it. Same shape as
/// `DownloadCtx::persist`.
///
/// A path that has gone since the session was saved is counted, not
/// dropped: a queue that comes back short with no word is the bug
/// `append_resolved` already had once.
fn resolve_saved_paths(
    paths: impl Iterator<Item = String>,
    resolve: fn(&str) -> Option<SearchItem>,
) -> (Vec<SearchItem>, usize) {
    let mut items = Vec::new();
    let mut lost = 0usize;
    for path in paths {
        match resolve(&path) {
            Some(item) => items.push(item),
            None => lost += 1,
        }
    }
    (items, lost)
}

struct StartupPlayback {
    first: Option<SearchItem>,
    first_path: Option<String>,
    position: Option<f64>,
    items: Vec<SearchItem>,
    paths: Vec<String>,
    cache: Arc<Mutex<cache::CacheIndex>>,
    shuffle: bool,
}

struct StartupPlaybackResult {
    queue: PlayQueue,
    first: Option<SearchItem>,
    lost: usize,
    load_error: Option<String>,
    observe_error: Option<String>,
}

trait StartupPlayer {
    fn command(&self, args: &[serde_json::Value]) -> anyhow::Result<serde_json::Value>;
    fn command_batch(
        &self,
        cmds: &[Vec<serde_json::Value>],
    ) -> Vec<anyhow::Result<serde_json::Value>>;
    fn observe_playback(&self) -> anyhow::Result<()>;
}

impl StartupPlayer for mpv::CommandClient {
    fn command(&self, args: &[serde_json::Value]) -> anyhow::Result<serde_json::Value> {
        mpv::CommandClient::command(self, args)
    }

    fn command_batch(
        &self,
        cmds: &[Vec<serde_json::Value>],
    ) -> Vec<anyhow::Result<serde_json::Value>> {
        mpv::CommandClient::command_batch(self, cmds)
    }

    fn observe_playback(&self) -> anyhow::Result<()> {
        mpv::CommandClient::observe_playback(self)
    }
}

/// Restore on a worker and publish the queue only after mpv has answered.
fn restore_startup(
    player: &impl StartupPlayer,
    mut startup: StartupPlayback,
) -> StartupPlaybackResult {
    use serde_json::json;

    let mut queue = PlayQueue::default();
    let mut first = None;
    let mut load_error = None;
    let item = startup.first.take().or_else(|| {
        startup
            .first_path
            .as_deref()
            .and_then(persistence::item_from_path)
    });
    if let Some(item) = item {
        if let Some(path) = wim::core::resolve_playable(&item, &startup.cache) {
            match player.command(&[json!("loadfile"), json!(path), json!("replace")]) {
                Ok(reply) => {
                    let _ = player.command_batch(&[
                        vec![
                            json!("set_property"),
                            json!("vid"),
                            json!(wim::core::video_track_mode(&item)),
                        ],
                        vec![
                            json!("set_property"),
                            json!("force-media-title"),
                            json!(label(&item)),
                        ],
                    ]);
                    if let Some(position) = startup.position {
                        let _ =
                            player.command(&[json!("seek"), json!(position), json!("absolute")]);
                    }
                    queue.reset_with_ids(vec![item.clone()], vec![mpv::entry_id(&reply)]);
                    first = Some(item);
                }
                Err(error) => load_error = Some(format!("error loading startup file: {error}")),
            }
        }
    }

    let (restored, mut lost) =
        resolve_saved_paths(startup.paths.into_iter(), persistence::item_from_path);
    startup.items.extend(restored);
    let mut playable = Vec::with_capacity(startup.items.len());
    for item in startup.items {
        match wim::core::resolve_playable(&item, &startup.cache) {
            Some(path) => playable.push((item, path)),
            None => lost += 1,
        }
    }
    if startup.shuffle {
        for (item, path) in playable {
            let id = match player.command(&[json!("loadfile"), json!(path), json!("append-play")]) {
                Ok(reply) => mpv::entry_id(&reply),
                Err(_) => {
                    lost += 1;
                    continue;
                }
            };
            let appended = queue.append_with_id(item, id, true);
            if let Some(to) = appended.moved_to {
                if player
                    .command(&[
                        json!("playlist-move"),
                        json!(appended.appended_at),
                        json!(to),
                    ])
                    .is_err()
                {
                    queue.move_entry(to, appended.appended_at);
                }
            }
        }
    } else if !playable.is_empty() {
        let commands: Vec<_> = playable
            .iter()
            .map(|(_, path)| vec![json!("loadfile"), json!(path), json!("append-play")])
            .collect();
        for ((item, _), result) in playable.into_iter().zip(player.command_batch(&commands)) {
            match result {
                Ok(reply) => {
                    queue.append_with_id(item, mpv::entry_id(&reply), false);
                }
                Err(_) => lost += 1,
            }
        }
    }
    let observe_error = player
        .observe_playback()
        .err()
        .map(|error| error.to_string());
    StartupPlaybackResult {
        queue,
        first,
        lost,
        load_error,
        observe_error,
    }
}

/// A built suggestion set, or why it is not worth opening.
///
/// The rule is one function because the two entry points disagreed: the
/// `view(suggestions)` path refused at zero rows (the pane took focus
/// with nothing in it, so j/k and enter all did nothing and esc was the
/// only key that worked) and the `R` key installed it anyway. A third
/// entry point cannot get it wrong now.
fn suggestions_or_reason(
    built: suggest::Suggestions,
    app: &app::App,
) -> Result<suggest::Suggestions, String> {
    if ui::suggestions::count(&built) == 0 {
        return Err(empty_suggestions_reason(app));
    }
    Ok(built)
}

fn empty_suggestions_reason(app: &app::App) -> String {
    if app.corpus.is_empty() {
        return loading_message(
            app.scanning_library,
            app.syncing_servers || app.loading_cached_catalog,
        )
        .unwrap_or("no library yet: check library_paths in config, or set up navidrome (n)")
        .to_string();
    }
    // kept short on purpose: `ui::notify` sizes a box to its text and
    // caps it at the pane width, so a 92-cell sentence is simply cut
    // on an 80-column terminal.
    "nothing to suggest yet: these build from what you play".to_string()
}

/// What the results list should say instead of rendering nothing when
/// there's nothing to show; a blank screen with no explanation is a
/// dead end, never the right default.
const AUTOSAVE_EVERY: Duration = Duration::from_secs(60);
/// Redraws that continue after a pause so the level meter can fall to rest.
const PAUSE_SETTLE: Duration = Duration::from_millis(800);
const CHECKING_SERVERS: &str = "checking servers…";

/// Folds a finished connectivity check into the open manager (matched by
/// url, so a profile added or removed meanwhile cannot shift the rows) and
/// says which servers are unhealthy.
fn apply_connectivity(
    report: wim::catalog::ConnectivityReport,
    servers: &[wim::config::NavidromeConfig],
    manager: Option<&mut NavManager>,
    notifications: &mut Notifications,
) {
    use wim::navmanager::ConnectionStatus;
    for (url, _, status) in &report {
        match status {
            Some(ConnectionStatus::Unreachable) => {
                notifications.push(Severity::Alert, format!("{url} is unreachable"))
            }
            Some(ConnectionStatus::ConfigurationIssue) => notifications.push(
                Severity::Alert,
                format!("{url} has a configuration/credential problem"),
            ),
            Some(ConnectionStatus::Online) | None => {}
        }
    }
    let Some(nm) = manager else { return };
    nm.connection_status.resize(servers.len(), None);
    for (url, user, status) in report {
        if let Some(index) = servers
            .iter()
            .position(|server| server.url == url && server.username == user)
        {
            nm.connection_status[index] = status;
        }
    }
    if nm.message == CHECKING_SERVERS {
        nm.message.clear();
    }
}

/// An add/reconnect of a Navidrome server running off the ui thread.
struct PendingConnect {
    rx: mpsc::Receiver<Result<wim::catalog::FetchedCatalog, String>>,
    nav: wim::config::NavidromeConfig,
    kind: ConnectKind,
}

enum ConnectKind {
    Onboarding,
    NavAdd,
    NavReconnect,
}

/// Pasted text goes into single-line fields (passwords, paths, urls): a
/// trailing newline or stray control byte there turns into an
/// unexplained auth or path failure.
fn clean_paste(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// The one line an empty results list shows instead of nothing. With
/// servers configured and every one of them unreachable it names the
/// failure and that wim keeps trying, rather than implying the user
/// never configured anything (see `App::offline_servers`).
fn empty_results_message(app: &app::App, servers: &[config::NavidromeConfig]) -> String {
    if app.corpus.is_empty() {
        if let Some(loading) = loading_message(
            app.scanning_library,
            app.syncing_servers || app.loading_cached_catalog,
        ) {
            return loading.to_string();
        }
        let all_out = !servers.is_empty()
            && servers.iter().all(|nav| {
                app.offline_servers
                    .contains(&wim::subsonic::normalize_url(&nav.url))
            });
        if all_out {
            return if servers.len() == 1 {
                format!(
                    "can't reach {}: retrying",
                    wim::subsonic::url_host(&servers[0].url)
                )
            } else {
                "can't reach any configured server: retrying".to_string()
            };
        }
        "no library · n: add a server".to_string()
    } else if app.loading_cached_catalog {
        "loading cached library...".to_string()
    } else if !app.query.is_empty() {
        format!("no matches for \"{}\"", app.query)
    } else {
        "press / to search".to_string()
    }
}

/// The results list as the ranked order it is, for the three draw-path
/// readers that need its geometry or the rows on screen. None of them
/// ever gets the whole list: `App` holds corpus indices, and this
/// resolves a screenful of them (see `App::ranking`).
fn result_rows(app: &app::App) -> ui::results_list::Ranked<'_> {
    ui::results_list::Ranked {
        ranking: app.ranking(),
        corpus: &app.corpus,
    }
}

/// `KeyAction::DownloadSelected`, for both the browse view and the
/// sidebar, so the two cannot drift.
///
/// An album or artist expands through a network fan-out, so it goes to
/// the resolver and the batch arrives in the drain; a single song
/// starts downloading in this keypress.
///
/// Only speaks up when nothing started. Each started track pushes its
/// own progress toast, so saying "downloading 3 track(s)" on top of
/// three progress bars is noise, but "already cached" has nothing else
/// to show it. Both of these sites used to discard the message, so
/// asking to download something already on disk looked like a dead
/// key.
fn download_selected(
    item: &SearchItem,
    resolver: &mut TrackResolver,
    dctx: &mut DownloadCtx,
    notifications: &mut Notifications,
) {
    warn_low_quality_download(
        dctx.offline_download_format,
        dctx.offline_download_bitrate_kbps,
        notifications,
    );
    match resolver.request(item, Intent::Download) {
        Resolution::Ready(tracks) => {
            let done = download_tracks(&tracks, dctx, notifications, Pin::Evictable);
            if done.started == 0 {
                notifications.push(Severity::Info, done.status);
            }
        }
        Resolution::Fetching(label) => {
            notifications.push(Severity::Info, format!("resolving {label}..."));
        }
    }
}

fn low_quality_download_warning(format: &str, bitrate_kbps: u32) -> Option<String> {
    (format != "flac" && bitrate_kbps <= 96)
        .then(|| format!("low offline audio quality: downloads will use {bitrate_kbps} kbps"))
}

fn warn_low_quality_download(format: &str, bitrate_kbps: u32, notifications: &mut Notifications) {
    if let Some(warning) = low_quality_download_warning(format, bitrate_kbps) {
        notifications.push(Severity::Alert, warning);
    }
}

fn rebuild_status(started: usize, unavailable: usize, already_running: usize) -> String {
    format!("rebuild: {started} started, {unavailable} unavailable profile(s), {already_running} already running")
}

/// The commit this binary was built from, stamped by build.rs.
const BUILD: &str = env!("WIM_BUILD");

fn main() -> anyhow::Result<()> {
    // answered before anything else, so these work with no terminal,
    // no config and no server: `--version` exists specifically to
    // settle "am I running the build I think I am", which has cost
    // more time than any bug it was mistaken for. every *other*
    // argument used to be ignored in silence, `--help` included, and
    // a path was ignored too, so an "open with wim" association did
    // nothing at all.
    let run = match cli::parse_wim(cli::argv()) {
        Ok(run) => run,
        Err(why) => {
            eprintln!("wim: {why}\n{}", cli::WIM_USAGE);
            std::process::exit(2);
        }
    };
    let (from_cli, resume_requested) = match run {
        cli::WimRun::Version => {
            println!("wim {} ({BUILD})", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        cli::WimRun::Help => {
            // not println!: `wim --help | head` closes the pipe early
            let _ = writeln!(std::io::stdout(), "{}", cli::wim_help());
            return Ok(());
        }
        cli::WimRun::Panes => (Vec::new(), false),
        cli::WimRun::Resume => (Vec::new(), true),
        // refused by name rather than started empty, for the same
        // reason an unknown option above is: being handed a path and
        // then showing an empty library is the same silence.
        cli::WimRun::Play(files) => match cli::resolve_files(&files) {
            Ok(items) => (items, false),
            Err(why) => {
                eprintln!("wim: {why}");
                std::process::exit(2);
            }
        },
    };
    let _playback_files = wim::cache::PlaybackFiles::new();
    #[cfg(feature = "dev-telemetry")]
    trace::init();
    #[cfg(feature = "dev-telemetry")]
    {
        // File diagnostics are available only in explicitly opted-in
        // development builds. Normal builds contain no diagnostic calls.
        if std::env::var_os("WIM_DIAGNOSTICS_FILE").is_some_and(|p| !p.is_empty())
            && !trace::init_diagnostics()
        {
            eprintln!(
                "[wim] WIM_DIAGNOSTICS_FILE could not be opened; running without diagnostics"
            );
        }
    }
    let is_first_run = !config::config_path()?.exists();
    // held until the notification area exists (the terminal is not up
    // yet), then said once: a key nothing reads, a number that had to
    // be corrected, a credential file that would not open.
    let config::Loaded {
        mut cfg,
        warnings: config_warnings,
    } = config::load_reporting()?;
    wim::trace_mark!("config loaded");
    let cache_index = Arc::new(Mutex::new(cache::CacheIndex::default()));
    let mut startup_cache = Some(cache::spawn_startup(
        cfg.offline_cache_max_bytes,
        Some(cfg.cache_eviction_days),
    ));
    let mut cache_ready = false;
    wim::tracklists::spawn_preload(&cfg.navidrome_servers);
    // the local scan is the biggest single startup cost (a blocking tag
    // read per music file); it streams into the corpus from its own
    // thread while the ui is already up, drained next to `sync_rx` in
    // the main loop. nothing between here and the first frame waits on
    // it. see docs/architecture.md.
    // `mut` because `rescan()` replaces it with a fresh channel: the
    // scan thread signs off by dropping its sender, so a finished
    // channel can never be reused.
    let (scan_tx, mut scan_rx) = mpsc::channel::<library::ScanBatch>();
    let mut scan_report = library::spawn_scan(cfg.library_paths.clone(), scan_tx);
    // every configured server's catalog as of its last session, read
    // straight off the disk so the first frame has a full library
    // rather than "connecting to navidrome..."; started here so the
    // read overlaps mpv's spawn below, taken where `app` is built.
    // the background sync reconciles it against what each server
    // really has. see `search::spawn_warm_from_cache`.
    let mut warming_corpus = Some(search::spawn_warm_from_cache(&cfg.navidrome_servers));
    let mut cached_entries = None;
    let mut last_cached_resync = Instant::now();

    let player = mpv::Mpv::spawn()?;
    wim::trace_mark!("mpv spawned");
    // All mpv HTTP(S) streams use the local address-pinning relay. Only
    // explicitly configured Navidrome origins may resolve to private LAN
    // addresses; every other destination must resolve wholly public.
    let trusted_stream_origins = cfg
        .navidrome_servers
        .iter()
        .map(|server| server.url.clone())
        .collect::<Vec<_>>();
    let (media_proxy, media_proxy_error) =
        match wim::media_proxy::MediaProxy::start(&trusted_stream_origins) {
            Ok(proxy) => (Some(proxy), None),
            Err(error) => (None, Some(error.kind())),
        };
    let mut watch_proxy_ready = false;
    let mut subtitle_delay = cfg.subtitles.delay_secs;
    // every global, single-purpose command key, remappable via 'K';
    // see keymap.rs for which keys deliberately aren't covered
    // (universal navigation primitives, applied the same way
    // everywhere rather than individually named commands).
    let (mut keymap, keybind_warnings) = Keymap::from_overrides_reporting(&cfg.keybinds);
    let mut app = app::App::new(search::Corpus::new());
    app.loading_cached_catalog = !cfg.navidrome_servers.is_empty();
    let mut torbox_workspace = wim::torbox_workspace::Workspace::new(
        wim::torbox::Client::from_config(&cfg).map_err(|_| "TorBox is not configured".to_string()),
    );
    torbox_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
    let mut torbox_open = false;
    let mut watch_workspace = wim::watch_workspace::Workspace::new();
    watch_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
    let mut watch_open = false;
    // so the first frame says "scanning" rather than "no local music
    // found"; cleared when the scan thread drops its sender. the
    // server equivalent is set below.
    app.scanning_library = true;
    // restores whichever eq curve was last selected (a built-in, one of
    // the user's saved curves, either of those nudged since, or a
    // nameless hand-tuned set) by name rather than a raw index, same
    // reasoning as `logo_style`; applied to mpv immediately so a
    // persisted eq and the spectrum analysis taps (see
    // `build_player_af_filter`) is live from the first frame, not only after the
    // first manual 'e' press. the three-state resolution itself is
    // `eq::restore`, which is pure and unit-tested.
    let restored = eq::restore(
        cfg.eq_preset.as_deref(),
        cfg.eq_gains,
        &cfg.eq_custom_presets,
    );
    app.eq_source = restored.source;
    app.eq_custom = restored.modified;
    app.eq_gains = restored.gains;
    if let Some(eq::Source::Builtin(i)) = restored.source {
        app.eq_preset = i;
    }
    let player_filter =
        eq::build_player_af_filter(&app.eq_gains, cfg.eq_enabled, cfg.visualizer_bands as usize);
    // which pane j/k/arrows/enter navigate: the sidebar's own results
    // list, the workspace (whatever's actually open there), or the
    // bottom bar's own controls. only ever changed from
    // `InputMode::Move` (see the input-handling loop below), never as
    // a side effect of some other key.
    let mut focus = Focus::Sidebar;
    let mut input_mode = InputMode::Interact;
    let mut favorites = favorites::load();
    // song ids this session knows are starred, across every configured
    // server; arrives with each background sync result and is kept
    // current on every manual toggle. unioned rather than replaced, so
    // a toggle can't be clobbered by a fetch that was already in
    // flight when it happened.
    let mut remote_starred: HashSet<String> = HashSet::new();

    // ids of downloads pinned against cache eviction (the followed
    // artists' discographies, see `config::Config::auto_download_artists`
    // and `CacheIndex::set_pinned`). The row painters show `↓` for
    // these; a display mirror of the cache flag maintained where the
    // pins are made (startup cache merge, followed batches), since the
    // widgets hold no cache.
    let mut pinned_ids: HashSet<String> = HashSet::new();
    // albums whose every track is on disk, marked `↓` like a pinned
    // song (album and song ids never collide, so they share
    // `pinned_ids`). Recomputed when a tracklist or a download lands,
    // at most once a second: the tracklist prefill moves the revision
    // once per album.
    let mut complete_albums: HashSet<String> = HashSet::new();
    let mut complete_albums_seen: Option<u64> = None;
    let mut complete_albums_at: Option<Instant> = None;

    // which (artist, server) pairs the followed-artist downloads have
    // already been resolved for this online period; see
    // `FollowedArtists`.
    let mut followed = FollowedArtists::default();

    // mpv's playlist as an index -> `SearchItem` map; the one queue
    // there is, and what every "what's playing" read resolves through.
    let mut play_queue = PlayQueue::default();
    // folded from mpv's own observed property changes; see
    // `Mpv::observe_playback`. Never polled.
    let mut playback = mpv::Playback::default();
    // covers for tracks the open browse view does not have art for;
    // fetched on its own thread, see `coverart`.
    let mut cover_art = coverart::Cache::new(cfg.cache_eviction_days);
    // the player's own image protocol, separate from the browse
    // view's: they can be showing different albums at once, and
    // sharing one protocol made the player draw whatever album a view
    // had last opened. keyed so it rebuilds only when the cover
    // actually changes, since a protocol holds resize state.
    let mut player_art = ProtocolCache::default();
    // whatever was playing right before `now_playing` last changed;
    // purely for the player view's "previous: ..." line.
    let mut previous_track: Option<SearchItem> = None;
    // a refused submission has nowhere to go otherwise, which made a
    // revoked token indistinguishable from working: nothing scrobbles
    // and nothing is said. `notify::push` coalesces repeats, so a dead
    // token is one counted box rather than one per track.
    let (scrobble_failed_tx, scrobble_failed_rx) = mpsc::channel::<wim::core::ScrobbleFailed>();
    let mut scrobble = ScrobbleState {
        failed_tx: Some(scrobble_failed_tx),
        ..ScrobbleState::default()
    };
    // false (full player) by default for a standalone play; starting
    // playback from an open album/playlist sets this true instead, so
    // the track listing stays visible rather than getting replaced.
    // 'm' toggles it by hand either way.
    let mut player_minimized = false;
    // the last playback status the diagnostics file has seen, so a
    // transition is one line rather than one per frame.
    let mut prev_status: Option<&'static str> = None;
    // full keybind reference, opened with '?'; takes over the whole
    // screen the same way onboarding/the nav manager do.
    let mut help_open = false;
    // the table is taller than a 24-row terminal, so it scrolls rather
    // than letting its last column overflow and be clipped (which ate
    // the section holding how to quit). Reset on open; clamped against
    // `help_scroll_max`, which only the draw knows.
    let mut help_scroll: usize = 0;
    let mut help_scroll_max: usize = 0;
    // 't': a small centered box over whatever's already on screen
    // (not a full takeover like help_open), for live subtitle style
    // tweaks instead of only the ,/. delay-only adjustment.
    let mut subtitle_menu_open = false;
    let mut subtitle_menu_selected: usize = 0;
    let mut alignment_worker: Option<subtitle_align::Worker> = None;
    let mut alignment_for: Option<String> = None;
    let mut alignment_restore_sid: Option<u64> = None;
    let mut alignment_audio_stream: Option<u64> = None;
    let mut alignment_preview: Option<(subtitle_align::Preview, u64)> = None;
    let mut alignment_preview_loaded = false;
    let mut alignment_status = String::new();
    // 'u': the discoverable "where are the app's own settings" home,
    // covering the whole workspace like the video pane's fullscreen
    // mode does, never the bottom bar.
    let mut settings_menu_open = false;
    let mut settings_menu_selected: usize = 0;
    let mut settings_rebuild_pending = false;
    // text-entry sub-mode for the settings menu's "listenbrainz
    // token" row (the one field there that isn't h/l-adjustable
    // numeric); enter on that row starts it, enter commits, esc
    // cancels without changing anything.
    let mut settings_token_editing = false;
    let mut settings_token_input = String::new();
    // 'K': not itself remappable, deliberately (remapping the key
    // that opens the remap menu away and forgetting the new one
    // would be a real way to lock yourself out of it; '?' help
    // always shows it regardless). `capturing_key` is Some while
    // waiting for the next keypress to bind to the selected action.
    let mut keybinds_menu_open = false;
    let mut keybinds_menu_selected: usize = 0;
    let mut capturing_key = false;
    let mut keybind_refusal: Option<String> = None;
    let mut keybind_reset_armed = false;
    // left/right cycles through ui::banner::LOGOS while the workspace
    // has focus and the banner is what's showing; '0' resets to the
    // default (index 0, ANSI Shadow). Restored from config by name,
    // not a raw index (see `Config::logo_style`'s own reasoning).
    let mut logo_index = ui::banner::logo_index_for_name(cfg.logo_style.as_deref());
    // Per-band attack/release state for the maximized-player spectrum.
    let mut spectrum_smoother = SpectrumSmoother::default();
    let mut notifications = Notifications::default();
    // held for the whole run; dropping it releases the lock
    let (_instance_lock, second_instance) =
        match wim::persistence::state_dir().map(|dir| wim::fsutil::claim_instance_lock(&dir)) {
            Ok(wim::fsutil::InstanceLock::Held(file)) => (Some(file), false),
            Ok(wim::fsutil::InstanceLock::Contended) => (None, true),
            _ => (None, false),
        };
    for server in &cfg.navidrome_servers {
        if let Some(warning) = wim::subsonic::insecure_transport_warning(&server.url) {
            notifications.push(Severity::Alert, warning);
        }
    }
    if second_instance {
        config::set_read_only(true);
        notifications.push(
            Severity::Alert,
            "another wim is running; play history, favorites and command history are merged, but settings changes here are not saved and the saved queue and resume position are whichever wim saves last",
        );
    }
    if let Some(kind) = media_proxy_error {
        notifications.push(
            Severity::Alert,
            format!(
                "media relay failed to start ({kind}); streams are not address-checked and Watch playback is off"
            ),
        );
    }
    for warning in config_warnings.into_iter().chain(keybind_warnings) {
        notifications.push(Severity::Alert, warning);
    }
    // What is playing and the spectrum, on a unix socket, for a desktop shell
    // to read; see `statusfeed`. Costs nothing until something connects.
    let (mut status_feed, status_feed_warning) = statusfeed::StatusFeed::open();
    if let Some(warning) = status_feed_warning {
        notifications.push(Severity::Alert, warning);
    }
    warn_low_quality_download(
        &cfg.offline_download_format,
        cfg.effective_offline_download_bitrate_kbps(),
        &mut notifications,
    );
    let mut last_cache_sweep = Instant::now();
    // per-track download progress, reported back from whichever
    // thread `download::spawn_tracks` spawned (see
    // `spawn_background_sync` for the same pattern applied to
    // navidrome sync instead); polled every frame, same as `sync_rx`.
    let (download_tx, download_rx) = mpsc::channel::<DownloadEvent>();
    // track ids with a download already in flight, so a second play
    // crossing the threshold (or a second manual download press)
    // doesn't kick off a duplicate transfer of the same file.
    let mut downloading: HashSet<String> = HashSet::new();
    let mut lyrics_client =
        lyrics::Client::with_providers(cfg.lyrics.providers.clone(), cfg.resolve_lyrics_api_keys());
    // the fetch runs off-thread; the key handler only asks.
    let mut lyrics_loader = lyrics::Loader::new();
    // a refused star comes back here so the optimistic flip can be put
    // back; see `toggle_star`.
    let (star_tx, star_rx) = mpsc::channel::<StarFailed>();
    let mut track_resolver = TrackResolver::new();
    // the shellsong console: ':' opens it, and while it is open it
    // claims every key and every paste (see its input tier, which sits
    // at the same tier `editing_query` does and for the same reason).
    // Built once rather than per open, so the scrollback, the history
    // and the completion ranking all survive closing it; `Console::new`
    // is also the only thing here that touches the disk.
    let mut console = Console::new();
    let mut console_open = false;
    // the program a submitted line parsed into, held across frames:
    // a command that searches blocks on `AwaitResults` until the host
    // says the results settled, so it cannot run in one pass.
    let mut shellsong_program: Option<Box<shellsong::Program>> = None;
    // `load_queue`'s completion candidates, snapshotted rather than
    // read off the disk on every keystroke.
    let mut saved_queues: Vec<String> = Vec::new();
    // the `let name = [...]` bindings, loaded once: a submitted line is
    // parsed against them, so they are read per line rather than per
    // keystroke, and `define`/`unset` write the file back.
    let mut shellsong_vars = shellsong_host::load_vars();
    // `run(...)`'s completion candidates, snapshotted on console open
    // for the same reason the saved queues are.
    let mut shellsong_scripts: Vec<String> = Vec::new();
    // the per-identity settings, and what they are currently
    // overriding so it can be put back when an unbound track starts.
    let mut shellsong_bindings = shellsong_host::load_bindings();
    let mut shellsong_overridden = shellsong_host::Overridden::default();
    // ops the host itself asked for, waiting for the step loop so they
    // go through `apply_shellsong_op` like everything else. One slot:
    // a newer track change supersedes an older pending settle.
    let mut shellsong_queued: Option<Box<shellsong::Program>> = None;
    let mut typed_programs: VecDeque<Box<shellsong::Program>> = VecDeque::new();
    // `~/.config/wim/init.shg`, if there is one, as the first program
    // the step loop drives. Spelled as the language rather than wired
    // specially: it is one `run(init)` line through the same parse and
    // the same stepper, so a startup script and a typed one cannot
    // behave differently.
    if shellsong_host::has_init_script() {
        let read = |name: &str| shellsong_host::read_script(name);
        let world = shellsong::World {
            scope: &shellsong_vars,
            read: Some(&read),
        };
        let line = format!("run({})", shellsong_host::INIT_SCRIPT);
        match shellsong::Program::parse_in(&line, &world) {
            Ok(program) => shellsong_program = Some(Box::new(program)),
            // into the scrollback rather than a toast: it is a
            // shellsong error and `:` is where you go to read them.
            Err(e) => console.fail(format!("{}.shg: {e}", shellsong_host::INIT_SCRIPT)),
        }
    }
    // backs `Env::search_settled`; see `shellsong_host::SearchSettle`.
    let mut settle = SearchSettle::default();
    // the queue view owns main_content like the browse/lyrics views do;
    // its cursor is separate from playback, so scrolling it never moves
    // what mpv is playing.
    let mut queue_view_open = false;
    let mut queue_selected: usize = 0;
    // computed when the menu opens and again when a background
    // enrichment answer lands, never per frame: the engine walks the
    // whole corpus and the play history, which is not something to
    // redo sixty times a second for a list that only changes when its
    // inputs do.
    let mut suggestions: Option<suggest::Suggestions> = None;
    let mut suggestions_selected: usize = 0;
    // the engine's view of the library, kept across menu opens because
    // the background fetches land in here; rebuilding it from the
    // corpus per open would throw every fetched tracklist away.
    let mut suggest_catalog = suggest::Catalog::new();
    // getArtistInfo2/getTopSongs answers from previous sessions as
    // well as this one, negative answers included.
    let mut enrichment = suggest::EnrichmentCache::new();
    let mut warming_enrichment = Some(std::thread::spawn(suggest::EnrichmentCache::load));
    // album ids already asked about this session; see
    // `next_enrichment_job` for why this is not persisted.
    let mut warmup = Warmup::default();
    let mut lyrics = LyricsPane::default();
    // where the last frame put everything, filled in by the draw pass
    // below and read by the next mouse event; same reason
    // `LyricsPane::saw_size` is written from in there, taken all the way.
    // Declared without a value because every iteration replaces it
    // before anything reads it. See `hit` and
    // docs/input-precedence.md.
    let mut hits: hit::HitMap;
    // opened via enter on an album/playlist; takes over main_content
    // until esc, same modal-ish precedence as lyrics but independent
    // of it (browsing doesn't require anything to already be playing).
    let mut browse_view: Option<browse::BrowseView> = None;
    // fills `browse_view` in from its worker threads, so opening one
    // costs no frames; drained once a pass below.
    let mut browse_loader = browse::Loader::default();
    // the item the open browse view was built from, stashed by
    // `open_browse` and cleared wherever the view is closed or
    // replaced by one the loader did not open; the recovery refresh
    // (offline -> online in the sync drain) reopens it.
    let mut last_browse: Option<SearchItem> = None;

    // tracks the last known sync outcome per server url, so the
    // background sync below only notifies on an actual transition
    // (going offline, coming back) and never repeats identical
    // failure text; see `catalog::apply_sync_result`.
    let mut server_reachable: HashMap<String, SyncStatus> = HashMap::new();
    // every configured server is connected by the background sync
    // thread, never here: a round-trip per server before the first
    // frame meant a stalled server could hold the whole ui at a black
    // screen indefinitely. all of them feed the same unified corpus,
    // there's no "active server" concept to pick between (consistent
    // with search spanning everything), and each one's reachability is
    // reported as it lands (see the `sync_rx` drain). 'I' shows a full
    // local/per-server breakdown on demand instead of announcing a
    // count unprompted on every startup.
    app.syncing_servers = !cfg.navidrome_servers.is_empty();

    // background re-sync, which also does the initial connect; keeps
    // navidrome live without a manual refresh key ("constantly
    // updating" per the spec).
    let (sync_tx, sync_rx) = mpsc::channel::<BackgroundSyncResult>();
    let (servers_tx, servers_rx) = mpsc::channel::<Vec<config::NavidromeConfig>>();
    spawn_background_sync(cfg.navidrome_servers.clone(), sync_tx, servers_rx);

    // followed artists' discographies resolved off-thread (one worker
    // per artist and server, see `resolve_followed_artist`), reported
    // back here to be indexed and downloaded; polled every frame same
    // as `sync_rx`.
    let (followed_tx, followed_rx) = mpsc::channel::<FollowedBatch>();

    // subtitles found by `fire_subtitle_fetch`'s thread, loaded into
    // mpv here (it owns the handle); polled every frame same as
    // `sync_rx`.
    let (subtitle_tx, subtitle_rx) = mpsc::channel::<wim::core::SubtitleOutcome>();

    // live remote search (song titles especially; see
    // `spawn_background_search`'s own doc) debounced off query
    // changes rather than a timer, polled every frame same as `sync_rx`.
    let (remote_search_tx, remote_search_rx) = mpsc::channel::<RemoteSearchQuery>();
    let (remote_search_result_tx, remote_search_result_rx) = mpsc::channel::<RemoteSearchOutcome>();
    spawn_background_search(remote_search_rx, remote_search_result_tx);

    // the suggestions menu's getAlbum/getArtistInfo2/getTopSongs
    // fetches, which are what let four of the nine generators fire at
    // all; jobs out, answers back, polled every frame same as
    // `sync_rx`. See `spawn_background_enrichment`.
    let (enrich_job_tx, enrich_job_rx) = mpsc::channel::<EnrichmentJob>();
    let (enrich_tx, enrich_rx) = mpsc::channel::<EnrichmentEvent>();
    spawn_background_enrichment(enrich_job_rx, enrich_tx);

    // 'n' opens the profile manager standalone, later.
    let mut nav_manager: Option<NavManager> = None;

    // first run gets the full guided sequence (welcome, controls,
    // navidrome, library paths) instead of a disconnected popup with
    // no context; a hand-edited config.toml before the app is even
    // usable once was a bad first impression.
    let mut onboarding: Option<Onboarding> = if is_first_run {
        let defaults = if cfg.library_paths.is_empty() {
            library::default_library_paths()
        } else {
            cfg.library_paths.clone()
        };
        let mut onboarding = Onboarding::new(defaults);
        onboarding.torbox_token_file_input = std::env::var("WIM_TORBOX_TOKEN_FILE")
            .ok()
            .or_else(|| cfg.torbox_token_file.clone())
            .unwrap_or_default();
        Some(onboarding)
    } else {
        None
    };

    // Paths and mpv appends are restored on a worker after the first frame.
    let mut pending_enqueue: Vec<SearchItem> = Vec::new();
    // saved queue paths, still unresolved: `item_from_path` stats each
    // one, and that belongs after the first frame with the appends it
    // feeds, not ahead of it. 3us a path, so a 200-entry queue was
    // 0.6ms of time-to-first-frame for work nothing on screen needed.
    let mut pending_paths: Vec<String> = Vec::new();

    // Saved playback is opt-in at launch so the home/title screen is
    // always the default; a missing/corrupt state file is still harmless
    // when `--resume` was requested. See persistence.rs.
    let (saved, resume_warning) = persistence::load_reporting();
    if let Some(why) = resume_warning {
        notifications.push(Severity::Alert, why);
    }
    // playback state is opened only when the user asked `--resume`; the
    // title screen is the default even when a session was saved. the
    // volume is a setting rather than a session, so it restores either way.
    let saved_volume = saved.as_ref().and_then(|s| s.volume);
    let resume = saved.filter(|_| resume_requested && from_cli.is_empty());
    let mut pending_first = from_cli.first().cloned();
    let mut pending_first_path = resume.as_ref().and_then(|s| s.now_playing_path.clone());
    pending_enqueue.extend(from_cli.iter().skip(1).cloned());
    if let Some(saved) = &resume {
        pending_paths.extend(saved.queue_paths.iter().cloned());
    }

    // Configuration must precede playback, but neither the socket nor its
    // replies belong on the terminal thread. Preserve the individual results
    // for the settings whose failure changes user-visible behavior.
    let mut startup_commands = vec![vec![
        serde_json::json!("set_property"),
        serde_json::json!("demuxer-readahead-secs"),
        serde_json::json!(cfg.buffer_ahead_secs.max(1.0)),
    ]];
    let proxy_index = media_proxy.as_ref().map(|proxy| {
        let index = startup_commands.len();
        startup_commands.push(vec![
            serde_json::json!("set_property"),
            serde_json::json!("http-proxy"),
            serde_json::json!(proxy.proxy_url()),
        ]);
        index
    });
    let replaygain_index = startup_commands.len();
    startup_commands.push(vec![
        serde_json::json!("set_property"),
        serde_json::json!("replaygain"),
        serde_json::json!("track"),
    ]);
    startup_commands.extend(mpv::Mpv::subtitle_style_commands(&cfg.subtitles));
    startup_commands.push(vec![
        serde_json::json!("set_property"),
        serde_json::json!("af"),
        serde_json::json!(player_filter),
    ]);
    if let Some(volume) = saved_volume {
        startup_commands.push(vec![
            serde_json::json!("set_property"),
            serde_json::json!("volume"),
            serde_json::json!(volume),
        ]);
    }
    let volume_index = startup_commands.len();
    startup_commands.push(vec![
        serde_json::json!("get_property"),
        serde_json::json!("volume"),
    ]);
    let mut preparing = Some(player.command_batch_background(startup_commands));
    let mut restoring = None;
    let mut player_initialized = false;
    let mut queued_input = VecDeque::new();
    let mut base_volume = saved_volume.unwrap_or(100.0);
    let mut crossfade_enabled = cfg.crossfade_enabled;
    // Some(when the current track started) while fading in; mpv has
    // no notion of this, so it's tracked entirely on our side and
    // cleared once the fade finishes.
    let mut fade_in_started_at: Option<Instant> = None;
    // the between-track gap, and the last `keep-open` wim wrote. the
    // cache is what makes evaluating it every frame free: mpv only
    // hears about it when the answer actually changes.
    let mut between_tracks = BetweenTracks::new(cfg.gap_seconds);
    let mut resume_due: Option<Duration> = None;
    let mut undo_tree = wim::undo::Recorder::default();
    // shellsong's `fade(in|out)` ramp and `sleep(...)` deadline, both
    // off the same `start.elapsed()` clock `Env::now` carries so an op
    // and the tick that finishes it agree about the time. They reuse
    // the crossfade ramp's shape rather than cutting the audio dead.
    let mut shellsong_fade: Option<Ramp> = None;
    let mut sleep_due: Option<Duration> = None;
    // Which ControlsBar control most recently changed, and when;
    // render computes a decaying brightness from the elapsed time
    // rather than a one-off status sentence, so a toggle just lights
    // up the glyph it already shows permanently.
    let mut flash: Option<(Field, Instant)> = None;
    const FLASH_DURATION: Duration = Duration::from_millis(700);
    // `Focus::BottomBar`'s own selection cursor; independent of
    // `flash`, a steady cursor position rather than a transient
    // acknowledgment, but both feed `ControlsBar`'s rendering.
    let mut bottombar_selected = Field::Pause;
    // `Some` while enter-on-the-scrubber holds a drag open: arrows
    // move `Scrub::target_secs` locally and the absolute seek is
    // coalesced behind it, so holding one down can't spend an ipc
    // round-trip per keypress. `scrub_pending` is a target the throttle
    // hasn't sent yet; the loop flushes it before the next poll.
    let mut scrub: Option<Scrub> = None;
    let mut scrub_pending = false;
    let mut scrub_sent_at: Option<Instant> = None;
    const SCRUB_SEEK_INTERVAL: Duration = Duration::from_millis(80);
    // enter on the bottom bar's Eq field opens this instead of just
    // cycling presets like the bare 'e' key does; full-workspace, same
    // treatment as the settings/keybinds menus.
    // open/selected/editor-state used to be three loose locals, and
    // two openers had to remember to reset all three; `EqMenuPane`
    // makes that one call.
    let mut eq_menu = ui::eq_menu::EqMenuPane::default();
    let mut crossfade_open = false;
    let mut crossfade_dragging = false;
    let mut crossfade_layout = None;
    let mut undo_menu_open = false;

    let mut panels = PanelLayout::from_sizes(cfg.sidebar_width, cfg.bottom_bar_height);
    let start = Instant::now();
    let mut guard = term::TerminalGuard::new(cfg.mouse)?;
    // the terminal's font-cell size and graphics-protocol support,
    // asked over stdio on its own thread, plus the album-art mode that
    // follows from the answer ('i' cycles it from the config's
    // starting point). best-effort: a terminal that answers nothing
    // just leaves the full-* modes unavailable rather than erroring.
    // Do not query stdin until the user has been idle for a moment
    // after startup (`probe_start_allowed`): a non-answering terminal
    // otherwise races the event loop for the first keystrokes.
    let mut art = ArtProbe::deferred(cfg.album_art);
    let mut last_drawn_art_mode = art.mode();
    // whether the frame last drawn painted the ascii cover, so the
    // mode-change clear below knows whether glyphs are on screen to erase.
    let mut ascii_cover_painted = false;
    let mut last_drawn_art: (Option<String>, Option<String>) = (None, None);
    wim::trace_mark!("terminal ready");
    // rebuilt (not re-encoded every frame) whenever the open view's
    // art or the art mode changes; `ratatui-image` owns the actual
    // resize/encode caching per protocol instance. the key inside it
    // names what the protocol holds, cover and tone both.
    let mut browse_art = ProtocolCache::default();
    // the display's refresh rate decides how often an animation is
    // sampled (never how fast it runs, see `anim`); one subprocess on
    // a thread, applied whenever it answers, so the first frame never
    // waits on a compositor. 60hz until then.
    let frame_rx = anim::spawn_probe();
    anim::init_reduced_motion(cfg.reduced_motion);
    let mut frame = anim::FrameBudget::default();
    // Startup playback and queue restoration complete asynchronously.
    let mut first_frame_drawn = false;
    let mut queue_restored = false;
    let mut pending_connect: Option<PendingConnect> = None;
    let mut connectivity_rx: Option<mpsc::Receiver<wim::catalog::ConnectivityReport>> = None;
    let mut mpv_exit_reported = false;
    let mut last_autosave = Instant::now();
    let mut watch_progress = wim::watch_progress::WatchProgress::load();
    let mut last_reconcile = Instant::now();
    let mut paused_since: Option<Instant> = None;
    let mut seen_reply_timeouts = mpv::reply_timeouts();
    let mut last_input = Instant::now();
    let mut last_loop_top = Instant::now();
    loop {
        if wim::term::termination_requested() {
            if player_initialized {
                save_playback_state(&player, &play_queue);
            }
            break;
        }
        // only once the startup restore and every background batch are done:
        // until then the queue mirror legitimately trails mpv's playlist.
        // `seen` is re-read after the call so its own timeouts cannot re-arm it.
        if mpv::reply_timeouts() != seen_reply_timeouts
            && !mpv_exit_reported
            && player_initialized
            && restoring.is_none()
            && !player.background_active()
            && last_reconcile.elapsed() >= Duration::from_secs(5)
        {
            last_reconcile = Instant::now();
            if let Some(note) = wim::core::reconcile_queue_after_timeout(&player, &mut play_queue) {
                notifications.push(Severity::Alert, note);
            }
            seen_reply_timeouts = mpv::reply_timeouts();
        }
        // a crash or SIGKILL must not lose the queue and position
        if player_initialized
            && !mpv_exit_reported
            && play_queue.current().is_some()
            && last_autosave.elapsed() >= AUTOSAVE_EVERY
        {
            last_autosave = Instant::now();
            save_playback_state(&player, &play_queue);
        }
        if !mpv_exit_reported {
            if let Some(status) = player.exited() {
                mpv_exit_reported = true;
                notifications.push(
                    Severity::Error,
                    format!("mpv exited ({status}); playback is unavailable until wim restarts"),
                );
            }
        }
        // iteration gap: the event poll at the bottom of the body waits
        // at most one frame interval (or IDLE_POLL when idle), so a gap
        // far past that means the body itself blocked — slow ipc, a slow
        // draw, or a stuck call — and every keypress waited with it.
        let loop_top = Instant::now();
        let gap_ms = loop_top.duration_since(last_loop_top).as_secs_f64() * 1000.0;
        last_loop_top = loop_top;
        if gap_ms > 250.0 {
            wim::trace_diag!(
                "loop",
                "slow-iteration",
                &[
                    ("gap-ms", trace::Value::Num(gap_ms)),
                    ("torbox", trace::Value::Flag(torbox_open)),
                    ("watch", trace::Value::Flag(watch_open)),
                    ("console", trace::Value::Flag(console_open)),
                ],
            );
        }
        notifications.expire();
        torbox_workspace.poll();
        watch_workspace.poll();
        if let Some(path) = torbox_workspace.take_configured_path() {
            cfg.torbox_token_file = Some(path);
            config::save_or_warn(&cfg, &mut notifications);
            if onboarding
                .as_ref()
                .is_some_and(|ob| ob.step == Step::TorBox)
            {
                if let Some(ob) = &mut onboarding {
                    ob.advance();
                }
            }
        }
        if let (Some(ob), Some(error)) = (&mut onboarding, torbox_workspace.take_setup_error()) {
            if ob.step == Step::TorBox {
                ob.torbox_message = error;
            }
        }
        // once per frame, not once per widget that wants it: the
        // scrubber in the bottom bar, the mini bar and the full player
        // all read the same position, and each call is three ipc
        // round-trips.
        // one ioctl per frame instead of one per widget that wants it:
        // five render sites asked independently, and the answer cannot
        // change inside a single frame.
        let aspect = cell_aspect();
        // no ipc here any more: these arrive as observed property
        // changes on the event channel drained just below.
        let (elapsed_secs, paused, muted) =
            (playback.elapsed_secs, playback.paused, playback.muted);
        // re-derived every frame and never kept across one: whatever
        // mpv's last reported `playlist-pos` resolves to. Everything
        // downstream (title, mini bar, lyrics header, scrobbling)
        // reads this, so none of them can show a track mpv isn't
        // actually playing.
        let mut now_playing = play_queue.current().cloned();
        // If the user leaves lyrics open across an automatic queue
        // advance, fetch for the new song instead of showing the prior
        // track's timestamps against the new playback clock.
        if lyrics.is_open() && now_playing.as_ref().map(label).as_deref() != Some(lyrics.track()) {
            lyrics.close();
            if let Some(item) = now_playing.as_ref() {
                if let Some((artist, title, album)) = lyrics_query(item) {
                    if let Some((server, id)) = lyrics_remote(item) {
                        lyrics_loader.request_subsonic(
                            &lyrics_client,
                            server,
                            id,
                            label(item),
                            &artist,
                            &title,
                            &album,
                            None,
                        );
                    } else if let Some(path) = lyrics_path(item) {
                        lyrics_loader.request_local(
                            &lyrics_client,
                            label(item),
                            &artist,
                            &title,
                            &album,
                            None,
                            path,
                        );
                    } else {
                        lyrics_loader.request(
                            &lyrics_client,
                            label(item),
                            &artist,
                            &title,
                            &album,
                            None,
                        );
                    }
                }
            }
        }
        // hoisted from further down with the macros below, which
        // borrow it: `start.elapsed()` is free to read early.
        let shellsong_now = start.elapsed();
        // defined at the top of the loop body rather than beside
        // their first use: a `macro_rules!` is only in scope after
        // its definition, and the event drain above wants them too.
        // every local they borrow is declared before the loop.
        macro_rules! core_ctx {
            () => {
                CoreCtx {
                    cfg: &cfg,
                    player: &player,
                    app: &mut app,
                    notifications: &mut notifications,
                    queue: &mut play_queue,
                    previous_track: &mut previous_track,
                    cache: &cache_index,
                    download_tx: &download_tx,
                    downloading: &mut downloading,
                    scrobble: &mut scrobble,
                    subtitle_tx: &subtitle_tx,
                    console: &mut console,
                    now: shellsong_now,
                    now_playing: &now_playing,
                    favorites: &mut favorites,
                    remote_starred: &mut remote_starred,
                    lyrics_client: &lyrics_client,
                    lyrics_loader: &mut lyrics_loader,
                    star_tx: &star_tx,
                    track_resolver: &mut track_resolver,
                    base_volume: &mut base_volume,
                    muted: playback.muted,
                    crossfade_enabled: &mut crossfade_enabled,
                    overridden: &mut shellsong_overridden,
                    undo: &mut undo_tree,
                    between_tracks: &mut between_tracks,
                    fade_in_started_at: &mut fade_in_started_at,
                    fade: &mut shellsong_fade,
                    sleep_due: &mut sleep_due,
                    resume_due: &mut resume_due,
                    scan_rx: &mut scan_rx,
                    remote_search_tx: &remote_search_tx,
                    settle: &mut settle,
                    saved_queues: &mut saved_queues,
                    vars: &mut shellsong_vars,
                    bindings: &mut shellsong_bindings,
                }
            };
        }
        macro_rules! wim_surface {
            () => {
                wim_surface!(@build (&mut scrub) (&mut scrub_pending) (&mut scrub_sent_at))
            };
            // for the two sites that hand `activate_transport` a
            // `TransportCtx` already holding the scrub borrows. That
            // path only presses ops, never `go()`, so the surface's own
            // scrub slots are throwaways there.
            (detached) => {
                wim_surface!(@build (&mut None) (&mut false) (&mut None))
            };
            (@build $scrub:tt $pend:tt $sent:tt) => {
                WimSurface {
                    focus: &mut focus,
                    browse_view: &mut browse_view,
                    last_browse: &mut last_browse,
                    browse_loader: &mut browse_loader,
                    browse_art: &mut browse_art,
                    player_minimized: &mut player_minimized,
                    flash: &mut flash,
                    console_open: &mut console_open,
                    queue_selected: &mut queue_selected,
                    queue_view_open: &mut queue_view_open,
                    suggestions: &mut suggestions,
                    suggestions_selected: &mut suggestions_selected,
                    settings_menu_open: &mut settings_menu_open,
                    keybinds_menu_open: &mut keybinds_menu_open,
                    keybinds_menu_selected: &mut keybinds_menu_selected,
                    eq_menu: &mut eq_menu,
                    crossfade_open: &mut crossfade_open,
                    undo_menu_open: &mut undo_menu_open,
                    shellsong_queued: &mut shellsong_queued,
                    bottombar_selected,
                    scrub: $scrub,
                    scrub_pending: $pend,
                    scrub_sent_at: $sent,
                    elapsed_secs: playback.elapsed_secs,
                    duration_secs: playing_duration(now_playing.as_ref(), playback.duration_secs),
                }
            };
        }
        // the one bottom-bar activation, shared by a click and by enter
        // (`activate_transport`); it builds the transport context and a
        // detached surface, so the caller only supplies field and target.
        macro_rules! activate_bar {
            ($field:expr, $at:expr) => {{
                let mut tctx = TransportCtx {
                    scrub: &mut scrub,
                    scrub_pending: &mut scrub_pending,
                    scrub_sent_at: &mut scrub_sent_at,
                    elapsed_secs: playback.elapsed_secs,
                    duration_secs: playing_duration(now_playing.as_ref(), playback.duration_secs),
                };
                let mut surf = wim_surface!(detached);
                let mut core = core_ctx!();
                activate_transport($field, $at, &mut core, &mut surf, &mut tctx);
            }};
        }

        // read before this frame's `tick` (which runs after the draw),
        // so the countdown is at most one frame behind. it is a
        // seconds-resolution readout, so that is invisible.
        let gap_left = between_tracks
            .remaining(Instant::now())
            .map(|d| d.as_secs_f64());
        // mpv misreports a generated silence's length, so the entry is
        // asked first; see `core::playing_duration`.
        let sleep_left = sleep_due.map(|d| d.saturating_sub(shellsong_now).as_secs_f64());
        let duration_secs = playing_duration(now_playing.as_ref(), playback.duration_secs);
        // the one answer to "what is playback doing right now", so
        // the bar can say why it isn't moving instead of leaving that
        // to be guessed off a frozen track. pure mpv facts plus the
        // configured preload target; see `playback_status`.
        let playback_status = playback_status::status(&playback_status::Facts {
            loaded: now_playing.is_some(),
            opening: playback.elapsed_secs.is_none(),
            paused: playback.paused,
            paused_for_cache: playback.paused_for_cache,
            buffering_pct: playback.buffering_pct,
            seeking: playback.seeking,
            eof_reached: playback.eof_reached,
            cache_ahead_secs: playback.cache_ahead_secs,
            buffer_target_secs: cfg.buffer_ahead_secs,
        });
        // state-change only, and on the *word* rather than the whole
        // status: `Paused{ahead}` would log on every cache tick, which
        // is a buffering progress bar in the diagnostics file rather
        // than a trace of transitions.
        if prev_status != Some(playback_status.diag_label()) {
            prev_status = Some(playback_status.diag_label());
            wim::trace_diag!(
                "playback",
                "status",
                &[
                    ("status", trace::Value::Label(playback_status.diag_label())),
                    (
                        "pct",
                        match playback_status {
                            playback_status::Status::Buffering { pct } => {
                                trace::Value::Num(pct)
                            }
                            _ => trace::Value::Flag(false),
                        },
                    ),
                    (
                        "ahead",
                        playback
                            .cache_ahead_secs
                            .map_or(trace::Value::Flag(false), |a| { trace::Value::Num(a) }),
                    ),
                ],
            );
        }
        // take delivery of any cover that finished, ask for the
        // playing track's if it is not already in hand, and warm the
        // next queued track's. all no-ops once an album's cover has
        // arrived, so this is cheap to run every frame.
        cover_art.tick(now_playing.as_ref(), play_queue.peek_next());
        // which cover the player would draw: the open view's when the
        // playing track is one of its own (already decoded at the
        // right size), else whatever the background fetch has.
        let playing_art: Option<&image::DynamicImage> = now_playing.as_ref().and_then(|item| {
            browse_view
                .as_ref()
                .filter(|bv| {
                    let id = item.identity();
                    bv.tracks.iter().any(|t| t.identity() == id)
                })
                .and_then(|bv| bv.art.as_ref())
                .or_else(|| cover_art.get(item))
        });
        // the terminal query reads stdin, so it starts on the first quiet
        // moment after startup, whatever is on screen: by the time an
        // album is opened the art mode is settled and a cover cannot
        // flash ascii and then switch to the real image. the event loop
        // stands aside while the query runs (below).
        if probe_start_allowed(last_input.elapsed()) {
            art.start();
        }
        // read once for the whole frame: every write to it (the probe
        // landing, 'i', the settings menu's art row) happens after the
        // draw, so one snapshot is what this frame renders with.
        let art_mode = art.mode();
        // same snapshot of the ascii preview's withholding (the probe is
        // still out and the config prefers real art).
        let withhold_ascii = art.withhold_ascii_preview();
        // A protocol image can change while ratatui's cell buffer stays
        // identical (the art rectangle is blank in full-art mode), so
        // its diff state is cleared for the new inline image. The clear
        // is only owed for art that was actually on screen: a stale
        // terminal-side image when the previous mode was a full one, or
        // stale ascii glyphs when the previous frame painted them. A
        // mode change with no art on screen (the probe answering over
        // the empty home screen) must not repaint everything.
        if art_mode != last_drawn_art_mode {
            if last_drawn_art_mode.is_full()
                || (last_drawn_art_mode.is_ascii() && ascii_cover_painted)
            {
                guard.clear()?;
            }
            last_drawn_art_mode = art_mode;
        }
        // rebuild either image protocol only when its cover or the art
        // mode changes; every frame would throw away the resize state a
        // protocol exists to hold. the mode is in the key because
        // `full-bw` encodes a greyscaled copy of the picture, so
        // switching tone is as much a new image as a new album is.
        let protocol_key = |key: &str| format!("{key}\u{1}{}", art_mode.label());
        match (&now_playing, playing_art) {
            (Some(item), Some(img)) if art_mode.is_full() => {
                player_art.ensure(
                    art.picker_mut(),
                    protocol_key(&coverart::art_key(item)),
                    || protocol_image(img, art_mode),
                );
            }
            _ => player_art.clear(),
        }
        // the browse view's own protocol, same rule. keyed here rather
        // than rebuilt wherever a view opens: the mode can change with
        // no view change at all ('i'), and four open sites could not
        // agree on that on their own.
        match &browse_view {
            Some(bv) if art_mode.is_full() => {
                // `None` while the view has no art, so a cover that
                // only arrives later is still picked up rather than
                // latched behind a key that never changed.
                match bv.art.as_ref() {
                    Some(img) => {
                        browse_art.ensure(art.picker_mut(), protocol_key(&bv.art_key()), || {
                            protocol_image(img, art_mode)
                        })
                    }
                    // cleared rather than left holding, so a cover
                    // that only arrives later is still picked up.
                    None => browse_art.clear(),
                }
            }
            _ => browse_art.clear(),
        }
        // a protocol image lives on the terminal, not in ratatui's cell
        // buffer, so swapping the cover (or dropping it for a track with
        // no art) can leave every cell identical and nothing gets sent:
        // the previous track's picture would stay on screen. Whenever
        // the held images change, wipe the screen so the diff repaints.
        let drawn_art = wim::graphics::drawn_art_state(player_art.key(), browse_art.key());
        if drawn_art != last_drawn_art {
            guard.clear()?;
            last_drawn_art = drawn_art;
        }
        if let Ok(detected) = frame_rx.try_recv() {
            frame = detected;
        }
        // sampled once per frame rather than per widget, so everything
        // on screen animates off the same instant.
        let frame_elapsed = start.elapsed();
        // read here rather than next to the poll timeout that also uses
        // it, because the fullscreen-video decision below needs it and
        // nothing between the two touches any of these flags.
        // one literal for every question about which tiers are up.
        // this was a second hand-maintained copy of the modal list and
        // it disagreed with `hit::Tiers` in both directions: the
        // console and the subtitle menu cover the screen and were
        // missing, so mpv kept drawing a video over the one menu that
        // exists for video; and the undo tree was here with no `Tiers`
        // entry, so a click or a wheel notch over it resolved against
        // the pane behind.
        let tiers = hit::Tiers {
            onboarding: onboarding.is_some(),
            nav_manager: nav_manager.is_some(),
            help: help_open,
            console: console_open,
            editing_query: app.editing_query,
            browse_filter: browse_view.as_ref().is_some_and(|bv| bv.filtering),
            subtitle_menu: subtitle_menu_open,
            settings_menu: settings_menu_open,
            undo_menu: undo_menu_open,
            eq_menu: eq_menu.is_open(),
            keybinds_menu: keybinds_menu_open,
        };
        // the torbox and watch menus are screen-covering overlays the
        // same as every tier in `Tiers`; leaving them out here let mpv
        // draw a fullscreen video straight over the open menu — keys
        // kept going to the invisible menu while the screen showed only
        // the video, which is exactly "couldn't move around the menus,
        // then it was just a video".
        #[cfg(feature = "dev-telemetry")]
        if trace::diag_enabled() {
            let overlay = tiers.covers_screen() || torbox_open || watch_open;
            // state-change only: these are per-frame locals.
            thread_local! {
                static PREV_OVERLAY: std::cell::Cell<Option<(bool, bool, bool)>> =
                    const { std::cell::Cell::new(None) };
            }
            let state = (torbox_open, watch_open, overlay);
            if PREV_OVERLAY.get() != Some(state) {
                PREV_OVERLAY.set(Some(state));
                wim::trace_diag!(
                    "overlay",
                    "change",
                    &[
                        ("torbox", trace::Value::Flag(torbox_open)),
                        ("watch", trace::Value::Flag(watch_open)),
                        ("covers", trace::Value::Flag(overlay)),
                    ],
                );
            }
        }
        // Native mpv owns all video rendering; Wim renders only its
        // workspace status and transport controls.
        // cleared here and refilled by the draw below, so a mouse
        // event is always answered by the frame the user clicked on.
        // `hit::front` resolves the tier from the key cascade's own
        // order; these are the flags that cascade tests, read in one
        // place rather than re-tested per hit.
        hits = hit::HitMap {
            modal: hit::front(tiers),
            ..Default::default()
        };
        // Published from the loop rather than from the draw, so a reader gets
        // the bands whichever view is on screen, and from the same
        // `Playback::spectrum` the visualizer paints: one analysis, two
        // consumers. `publish` rate limits itself and returns at once when
        // nothing is connected.
        {
            let meta = now_playing.as_ref().and_then(scrobble_metadata);
            status_feed.publish(statusfeed::Frame {
                playing: now_playing.is_some() && !playback.paused,
                paused: playback.paused,
                title: meta
                    .as_ref()
                    .map(|m| m.track_name.as_str())
                    .or_else(|| now_playing.as_ref().map(|item| item.primary_name())),
                artist: meta.as_ref().map(|m| m.artist_name.as_str()),
                album: meta.as_ref().and_then(|m| m.release_name.as_deref()),
                position_secs: playback.elapsed_secs,
                duration_secs,
                bands: playback
                    .spectrum(cfg.visualizer_bands as usize)
                    .unwrap_or(&[]),
            });
        }
        guard.terminal.draw(|f| {
            // reaped below from the frame's own cover sites, so the
            // mode-change clear only wipes art that was really painted.
            ascii_cover_painted = false;
            let area = f.area();
            if ui::draw::too_small(f.buffer_mut(), area) {
                return;
            }

            // onboarding takes the whole screen; no divider/status bar
            // competing with a guided first-run sequence.
            if let Some(ob) = &onboarding {
                match ob.step {
                    Step::Welcome => f.render_widget(WelcomeView, area),
                    Step::Controls => f.render_widget(ControlsView { keymap: &keymap }, area),
                    Step::Navidrome => {
                        f.render_widget(
                            LoginView {
                                form: &ob.login,
                                message: &ob.login_message,
                                step: Some(ui::onboarding::NAVIDROME_STEP),
                            },
                            area,
                        );
                    }
                    Step::TorBox => f.render_widget(
                        ui::torbox::SetupView {
                            path: &ob.torbox_token_file_input,
                            message: &ob.torbox_message,
                            busy: torbox_workspace.setup_busy,
                        },
                        area,
                    ),
                    Step::ListenBrainz => {
                        f.render_widget(
                            ListenBrainzView {
                                input: &ob.listenbrainz_token_input,
                            },
                            area,
                        );
                    }
                    Step::Lyrics => f.render_widget(
                        LyricsSetupView {
                            providers: &ob.lyrics_providers,
                            key_file: &ob.musixmatch_key_file_input,
                        },
                        area,
                    ),
                    Step::LibraryPaths => {
                        f.render_widget(
                            LibraryPathsView {
                                paths: &ob.library_paths,
                                input: &ob.path_input,
                            },
                            area,
                        );
                    }
                    Step::Done => f.render_widget(DoneView, area),
                }
                f.render_widget(
                    NotificationOverlay {
                        items: notifications.visible(),
                    },
                    area,
                );
                return;
            }

            // nav manager and login are brief setup flows, same
            // full-screen-modal treatment as onboarding; they don't
            // need the sidebar visible while active.
            if let Some(nm) = &nav_manager {
                match &nm.step {
                    NavManagerStep::List => {
                        f.render_widget(
                            NavManagerListView {
                                servers: &cfg.navidrome_servers,
                                selected: nm.selected,
                                message: &nm.message,
                                connection_status: &nm.connection_status,
                            },
                            area,
                        );
                    }
                    NavManagerStep::Add(form) => {
                        f.render_widget(
                            LoginView {
                                form,
                                message: &nm.message,
                                step: None,
                            },
                            area,
                        );
                    }
                }
                f.render_widget(
                    NotificationOverlay {
                        items: notifications.visible(),
                    },
                    area,
                );
                return;
            }

            if help_open {
                let overlay = ui::help::HelpOverlay {
                    keymap: &keymap,
                    mouse: cfg.mouse,
                    scroll: help_scroll,
                };
                // recorded off the frame being drawn, same contract as
                // the hit map: the next key or notch is clamped against
                // the layout the user was actually looking at.
                help_scroll_max = overlay.max_scroll(area);
                help_scroll = help_scroll.min(help_scroll_max);
                f.render_widget(overlay, area);
                return;
            }

            // the full player replaces whatever else main_content was
            // showing; minimized just means "let the album view (if
            // any) or the banner show instead", with a thin ipod-style
            // strip taking its place right above the main bottom bar.
            let show_full_player = now_playing.is_some() && !player_minimized;
            let show_mini_bar = now_playing.is_some() && player_minimized;

            // sidebar (search + results, only horizontally resizable)
            // | main content (player / now playing / lyrics) over an
            // optional mini player strip, over a bottom playback bar
            // (only vertically resizable). resize mode highlights
            // whichever divider borders the selected panel.
            let mini_bar_height: u16 = if show_mini_bar {
                ui::miniplayer::HEIGHT
            } else {
                0
            };
            let rows = Layout::vertical([
                Constraint::Min(0),
                Constraint::Length(mini_bar_height),
                Constraint::Length(panels.bottom_bar_for(area.height)),
            ])
            .split(area);
            let top = rows[0];
            let mini_bar_row = rows[1];
            let bottom = rows[2];

            let cols = Layout::horizontal([
                Constraint::Length(panels.sidebar_for(area.width)),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(top);
            let sidebar = cols[0];
            let vdivider = cols[1];
            let main_content = cols[2];
            // the divider column belongs to neither pane, so a click
            // on it resolves to nothing rather than to whichever side
            // a guess would round it to.
            hits.sidebar = Some(sidebar);
            // the mini player strip is drawn in this column, directly
            // under it, so it is part of the pane a click there means;
            // without it those rows belong to nothing at all.
            hits.workspace = Some(Rect {
                height: main_content.height + mini_bar_row.height,
                ..main_content
            });
            hits.bottom = Some(bottom);

            // only resize mode highlights a divider, and only the one
            // it has selected. highlighting on navigation focus was
            // tried twice and is gone for good: these rules are made
            // of plain '│' segments sitting right next to junction
            // glyphs that stay NEAR_BLACK, so lifting the segments to
            // DIM made one half of a continuous line a different
            // shade from the other and read as damage rather than as
            // emphasis. resize mode gets away with it because there
            // you are acting on the divider itself. focus is answered
            // instead by the bottom bar naming the pane outright and
            // by the focused pane's own row pulsing.
            let sidebar_selected =
                panels.resize_mode && panels.resize_selected == ResizePanel::Sidebar;
            let bottom_selected =
                panels.resize_mode && panels.resize_selected == ResizePanel::BottomBar;

            // search box, one blank gap row, then the results list.
            // that gap row used to be a horizontal rule, which stacked
            // a third parallel line between the search box's own
            // bottom border and the list's first section-header rule.
            let sidebar_rows = Layout::vertical([
                Constraint::Length(3),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(sidebar);
            let search_rect = sidebar_rows[0];
            let results_rect = sidebar_rows[2];
            hits.boxes.push((hit::TextBox::Query, search_rect));
            // which rules reach this divider from the right depends on
            // what main content shows: the browse view's header rules,
            // the mini player's strip, nothing at all from the player,
            // lyrics or banner. the glyph per row is derived from that
            // (see `ui::junctions`): ┬/┼ where a rule continues right,
            // ┐/┤ where it doesn't.
            let mut main_content_rules = match &browse_view {
                Some(bv) if !show_full_player => {
                    ui::browse::rule_rows(main_content, bv, art_mode, aspect)
                }
                _ => Vec::new(),
            };
            // the divider used to stop at the bottom of `top`, one row
            // short of the mini player strip below it (a separate row
            // in the outer vertical split, sidebar-width columns
            // included); the real bottom bar's rule still drew a ┴
            // junction expecting a line to feed into it from above,
            // so with the mini bar showing, that line had already
            // stopped 3 rows earlier. Stretch the divider down through
            // the mini bar's own height too in that case.
            let vdivider_rect = if show_mini_bar {
                main_content_rules.push(mini_bar_row.y);
                Rect {
                    height: vdivider.height + mini_bar_row.height,
                    ..vdivider
                }
            } else {
                vdivider
            };
            let mut junction_rows = ui::junctions::SidebarDivider {
                search: search_rect,
                results_header_rows: &ui::results_list::header_rows(
                    &result_rows(&app),
                    app.selected(),
                    results_rect,
                ),
                main_content_rule_rows: &main_content_rules,
                bottom_rule_row: bottom.y,
            }
            .junctions(shade(NEAR_BLACK));
            // The search box's right edge is physically drawn by this
            // divider. Keep its complete three-cell wall in lockstep
            // with the box border while editing; otherwise the corners
            // and middle stroke disappear into the idle divider.
            if app.editing_query {
                ui::junctions::highlight_vertical_rows(
                    &mut junction_rows,
                    &[
                        (search_rect.y, '┐'),
                        (search_rect.y + 1, '│'),
                        (search_rect.y + search_rect.height.saturating_sub(1), '┘'),
                    ],
                    shade(NEAR_WHITE),
                );
            }
            f.render_widget(
                VerticalRule {
                    highlighted: sidebar_selected,
                    junction_rows,
                },
                vdivider_rect,
            );
            // a small bordered hint carved out of the bottom-right
            // corner, pointing at '?' for the full keybind reference,
            // instead of permanently cramming every keybind into the
            // bottom bar's own text. its left edge needs a ┬ in the
            // rule above it, same reasoning as every other junction
            // this session: two lines meant to meet don't, unless
            // something tells them to.
            // sized from the resolved label, since a rebound help key
            // can be wider than any constant guessed here.
            let help_label = format!(
                "{} help",
                keymap::key_label(keymap.get(KeyAction::OpenHelp))
            );
            let help_box_width = ui::helpbox::width_for(&help_label).min(bottom.width);
            let help_box_x = bottom.x + bottom.width.saturating_sub(help_box_width);
            f.render_widget(
                HorizontalRule {
                    highlighted: bottom_selected,
                    junctions: vec![(vdivider.x, '┴'), (help_box_x, '┬')],
                },
                Rect {
                    height: 1,
                    ..bottom
                },
            );

            // classic terminal cursor blink, off the same wall clock
            // as every other animation (see `anim::CURSOR_BLINK`).
            let cursor_visible = anim::blink(frame_elapsed, anim::CURSOR_BLINK);
            f.render_widget(
                SearchBox {
                    query: &app.query,
                    editing: app.editing_query,
                    label: "search",
                    cursor_visible,
                    // closed by the vertical divider instead, which
                    // sits one column past this rect.
                    right_border: false,
                },
                search_rect,
            );
            hits.lists.push(hit::List {
                which: hit::Scrollable::SidebarResults,
                rect: results_rect,
                rows: ui::results_list::row_items(&result_rows(&app), app.selected(), results_rect),
                len: app.result_count(),
            });
            f.render_widget(
                ResultsList {
                    items: &result_rows(&app),
                    selected: app.selected(),
                    empty_message: &empty_results_message(&app, &cfg.navidrome_servers),
                    favorites: &favorites,
                    remote_starred: &remote_starred,
                    pinned: &pinned_ids,
                    focused: focus == Focus::Sidebar,
                    elapsed: frame_elapsed,
                },
                results_rect,
            );

            // a video file gets the ordinary player (title, scrubber,
            // controls) when ratatui is drawing at all. it used to get
            // its own branch rasterizing a frame pulled off mpv, which
            // **could never produce one**: `screenshot-raw` does not
            // work over json ipc, and mpv draws video with its own
            // mpv owns the native video window; this remains Wim's
            // status and transport panel for every media type.
            if show_full_player {
                let item = now_playing.as_ref().expect("show_full_player implies Some");
                // video gets the whole pane: the spectrum is music's
                // visualizer, and its rail would cut the picture down
                // for a wall of silence. the meter's own rows stay
                // reserved by the player layout either way.
                let (player_content, spectrum_area) = if now_playing_is_video(&now_playing) {
                    (
                        main_content,
                        Rect {
                            width: 0,
                            height: 0,
                            ..main_content
                        },
                    )
                } else {
                    ui::visualizer::player_spectrum_layout(
                        main_content,
                        cfg.visualizer_bands as usize,
                    )
                };
                let previous_label = previous_track.as_ref().map(label);
                let next_label = play_queue.peek_next().map(label);
                // the cover for what is *playing*: an open browse view's
                // art is only that when the queue is playing out of that
                // same view (the view outlives maximizing the player, so
                // that is the common case). a track from search, or from
                // a view since closed, needs its own getCoverArt fetch
                // keyed on the song's own id; until that lands those
                // tracks show no art rather than the wrong one.
                let has_context = previous_label.is_some() || next_label.is_some();
                let video_status = format!(
                    "VIDEO PLAYING IN SEPARATE MPV WINDOW · {} OPEN · {} FULLSCREEN",
                    key_label(keymap.get(KeyAction::OpenVideoPlayer)),
                    key_label(keymap.get(KeyAction::ToggleFullscreenVideo)),
                );
                let player_view = PlayerView {
                    title: &label(item),
                    // the cover rect becomes a countdown for a gap,
                    // which is the only thing anyone wants from the
                    // screen while one plays. elapsed is the scrub
                    // target mid-drag, so the countdown follows a drag
                    // too rather than fighting it.
                    gap_remaining: gap_left,
                    sleep_remaining: sleep_left,
                    gap: match item {
                        SearchItem::Silence { secs } => Some(Gap {
                            remaining_secs: *secs as f64
                                - scrub.map(|s| s.target_secs).or(elapsed_secs).unwrap_or(0.0),
                        }),
                        _ => None,
                    },
                    art: playing_art,
                    art_key: &coverart::art_key(item),
                    art_mode,
                    withhold_ascii,
                    // mpv owns frames; Wim reserves this area for an
                    // actionable status card instead of release art.
                    video: now_playing_is_video(&now_playing),
                    video_note: if now_playing_is_video(&now_playing) {
                        Some(&video_status)
                    } else {
                        None
                    },
                    cell_aspect: aspect,
                    // mid-drag the screen draws the pending target,
                    // not mpv's position, same as the bottom bar.
                    elapsed_secs: scrub.map(|s| s.target_secs).or(elapsed_secs),
                    duration_secs,
                    paused,
                    loop_mode: app.loop_mode,
                    shuffle_on: app.shuffle,
                    speed: app.speed,
                    eq_preset: &eq_label(&app, &cfg),
                    crossfade_on: crossfade_enabled,
                    previous: previous_label.as_deref(),
                    next: next_label.as_deref(),
                    keymap: &keymap,
                };
                f.render_widget(player_view, player_content);
                // `has_art` is the one place the rule lives, so this is
                // the same rect the view reserved for cover art or the
                // native-mpv status card.
                let player_layout = ui::player::layout(
                    player_content,
                    ui::player::has_art(
                        now_playing_is_video(&now_playing),
                        playing_art.is_some(),
                        matches!(item, SearchItem::Silence { .. }),
                        art_mode,
                    ),
                    has_context,
                    aspect,
                );
                let player_art_rect = player_layout.and_then(|l| l.art);
                // whether the frame painted the ascii cover here, the
                // same conditions `PlayerView` renders it under.
                if art_mode.is_ascii()
                    && !withhold_ascii
                    && player_art_rect.is_some()
                    && playing_art.is_some()
                    && !matches!(item, SearchItem::Silence { .. })
                    && !now_playing_is_video(&now_playing)
                {
                    ascii_cover_painted = true;
                }
                if now_playing_is_video(&now_playing) {
                    hits.video_sync = player_layout
                        .and_then(|l| ui::player::video_sync_target(l, player_content, true));
                }
                if art_mode.is_full() {
                    // same contract as the browse view: the widget
                    // drew no ascii art, the real image goes on the
                    // exact rect its own layout picked.
                    if let (Some(protocol), Some(art_rect)) =
                        (player_art.protocol(), player_art_rect)
                    {
                        f.render_stateful_widget(StatefulImage::default(), art_rect, protocol);
                    }
                }

                let spectrum = playback.spectrum(cfg.visualizer_bands as usize);
                let levels = spectrum_smoother.update(
                    spectrum,
                    cfg.visualizer_bands as usize,
                    frame_elapsed,
                );
                if spectrum_area.width > 0 {
                    f.render_widget(SpectrumMeter { levels }, spectrum_area);
                }
            } else if let Some(bv) = &browse_view {
                let rows = ui::browse::rows(main_content, bv, art_mode, aspect);
                if rows.albums.is_some() {
                    // only the artist profile draws a filter box, and
                    // only it has an albums column; one condition.
                    let (_, list_area) = browse::layout(
                        main_content,
                        bv.art.is_some() && art_mode != browse::ArtMode::Off,
                        bv.bio.is_some(),
                        bv.is_artist,
                        aspect,
                    );
                    hits.boxes.push((
                        hit::TextBox::BrowseFilter,
                        ui::browse::artist_columns(list_area).filter,
                    ));
                }
                if let Some((rect, rows)) = rows.albums {
                    hits.lists.push(hit::List {
                        which: hit::Scrollable::BrowseAlbums,
                        rect,
                        rows,
                        len: bv.albums.len(),
                    });
                }
                let (rect, rows) = rows.tracks;
                hits.lists.push(hit::List {
                    which: hit::Scrollable::BrowseTracks,
                    rect,
                    rows,
                    // what the filter shows, not every track: `len` is
                    // the space a wheel notch is clamped against, and
                    // under a filter those are not the same number.
                    len: bv.visible_track_indices().len(),
                });
                f.render_widget(
                    BrowseListView {
                        view: bv,
                        favorites: &favorites,
                        remote_starred: &remote_starred,
                        pinned: &pinned_ids,
                        art_mode,
                        withhold_ascii,
                        cell_aspect: aspect,
                        cursor_visible,
                        focused: focus == Focus::Workspace,
                        elapsed: frame_elapsed,
                    },
                    main_content,
                );
                if art_mode.is_full() {
                    if let Some(protocol) = browse_art.protocol() {
                        let (art_rect, _) = browse::layout(
                            main_content,
                            bv.art.is_some(),
                            bv.bio.is_some(),
                            bv.is_artist,
                            aspect,
                        );
                        if let Some(rect) = art_rect {
                            f.render_stateful_widget(StatefulImage::default(), rect, protocol);
                        }
                    }
                }
                // whether the frame painted the ascii cover here, the
                // same conditions `BrowseListView` renders it under.
                if art_mode.is_ascii() && !withhold_ascii && bv.art.is_some() {
                    let (art_rect, _) = browse::layout(
                        main_content,
                        bv.art.is_some(),
                        bv.bio.is_some(),
                        bv.is_artist,
                        aspect,
                    );
                    if art_rect.is_some() {
                        ascii_cover_painted = true;
                    }
                }
            } else if let Some(sug) = &suggestions {
                hits.lists.push(hit::List {
                    which: hit::Scrollable::Suggestions,
                    rect: ui::suggestions::body_rect(main_content),
                    rows: ui::suggestions::row_items(sug, suggestions_selected, main_content),
                    len: ui::suggestions::count(sug),
                });
                f.render_widget(
                    ui::suggestions::SuggestionsView {
                        suggestions: sug,
                        selected: suggestions_selected,
                        focused: focus == Focus::Workspace,
                        elapsed: frame_elapsed,
                        // a thin list must not read as the whole
                        // answer while fetches are still landing.
                        enriching: warmup.is_enriching(),
                    },
                    main_content,
                );
            } else if queue_view_open {
                hits.lists.push(hit::List {
                    which: hit::Scrollable::Queue,
                    rect: ui::queue::body_rect(main_content),
                    rows: ui::queue::row_items(
                        play_queue.entries(),
                        play_queue.pos(),
                        queue_selected,
                        main_content,
                    ),
                    len: play_queue.entries().len(),
                });
                f.render_widget(
                    ui::queue::QueueView {
                        entries: play_queue.entries(),
                        pos: play_queue.pos(),
                        selected: queue_selected,
                        focused: focus == Focus::Workspace,
                        elapsed: frame_elapsed,
                        keymap: &keymap,
                    },
                    main_content,
                );
            } else if lyrics.is_open() {
                // report dimensions before taking a line borrow; the
                // following cursor and wrapping both depend on them.
                lyrics.saw_size(main_content.width, main_content.height);
                let active_line = lyrics.follow_playback(elapsed_secs, Instant::now());
                let borrowed: Vec<&str> = lyrics
                    .lines()
                    .unwrap_or_default()
                    .iter()
                    .map(String::as_str)
                    .collect();
                // no rows: nothing here is selectable, so the wheel
                // moves the content offset `j`/`k` already move.
                hits.lists.push(hit::List {
                    which: hit::Scrollable::Lyrics,
                    rect: ui::header::body(main_content),
                    rows: Vec::new(),
                    len: ui::lyrics_view::wrapped_len(
                        &borrowed,
                        main_content.width.max(1) as usize,
                    ),
                });
                f.render_widget(
                    LyricsView {
                        lines: &borrowed,
                        scroll: lyrics.scroll(),
                        active_line,
                        track: lyrics.track(),
                        source: lyrics.source(),
                        synced: lyrics.is_synced(),
                        following: lyrics.following(),
                        attribution: lyrics.attribution(),
                    },
                    main_content,
                );
            } else {
                f.render_widget(
                    Banner {
                        elapsed: frame_elapsed,
                        logo_index,
                        keymap: &keymap,
                    },
                    main_content,
                );
            }

            // 'u': settings, over the whole workspace (sidebar
            // included) same as the video pane's fullscreen mode,
            // never the bottom bar; painted last for the same reason.
            if settings_menu_open {
                let art_mode_label = art_mode.label();
                let token_value = if settings_token_editing {
                    format!(
                        "{} (enter to save, esc to cancel)",
                        "*".repeat(settings_token_input.chars().count())
                    )
                } else if cfg.listenbrainz_user_token.is_some()
                    || cfg.listenbrainz_user_token_file.is_some()
                {
                    "set (enter to change)".to_string()
                } else {
                    "not set (enter to add)".to_string()
                };
                // in `FIELDS` order, and the compiler holds them to
                // it: `values` is indexed by the same enum the rows
                // are drawn from.
                let values = ui::settings_menu::FIELDS.map(|field| match field {
                    SettingsField::AlbumArt => format!("{art_mode_label} ('i' also cycles this)"),
                    SettingsField::EqEnabled => {
                        if cfg.eq_enabled { "on" } else { "off" }.to_string()
                    }
                    SettingsField::VisualizerBands => format!("{} bands", cfg.visualizer_bands),
                    SettingsField::Crossfade => {
                        if crossfade_enabled { "on" } else { "off" }.to_string()
                    }
                    SettingsField::CrossfadeSeconds => format!("{:.1}s", cfg.crossfade_seconds),
                    SettingsField::CacheDaysThreshold => {
                        if cfg.habit_auto_download {
                            format!("{} days played", cfg.cache_days_threshold)
                        } else {
                            format!(
                                "{} days played (auto-download off)",
                                cfg.cache_days_threshold
                            )
                        }
                    }
                    SettingsField::CacheEvictionDays => format!("{} days", cfg.cache_eviction_days),
                    SettingsField::OfflineCacheBudget => {
                        format!("{} GB", cfg.offline_cache_max_bytes / 1_000_000_000)
                    }
                    SettingsField::OfflineDownloadBitrate => {
                        let effective = cfg.effective_offline_download_bitrate_kbps();
                        if effective == cfg.offline_download_bitrate_kbps {
                            format!("{effective} kbps")
                        } else {
                            format!("{effective} kbps (budget cap)")
                        }
                    }
                    SettingsField::OfflineDownloadFormat => format!(
                        "{} ({})",
                        cfg.offline_download_format,
                        if cfg.offline_download_format == "flac" {
                            "lossless"
                        } else {
                            "lossy"
                        }
                    ),
                    SettingsField::RebuildDownloads => {
                        let count = cache_index
                            .lock()
                            .ok()
                            .map(|index| index.download_manifest().count())
                            .unwrap_or(0);
                        if settings_rebuild_pending {
                            format!("confirm · {count} songs · enter again")
                        } else {
                            format!("{count} songs · enter to rebuild")
                        }
                    }
                    SettingsField::ScrobblePercent => {
                        format!("{:.0}%", cfg.scrobble.threshold_percent)
                    }
                    SettingsField::ScrobbleSeconds => {
                        format!("{:.0}s", cfg.scrobble.threshold_seconds)
                    }
                    SettingsField::ListenbrainzToken => token_value.clone(),
                    SettingsField::TorboxTokenFile => {
                        if std::env::var_os("WIM_TORBOX_TOKEN_FILE").is_some() {
                            "environment override (press enter to review)".to_string()
                        } else if cfg.torbox_token_file.is_some() {
                            "token file configured (enter to test/change)".to_string()
                        } else {
                            "not connected (enter to set up)".to_string()
                        }
                    }
                });
                let shown: Vec<&str> = values.iter().map(String::as_str).collect();
                f.render_widget(
                    ui::settings_menu::SettingsMenu {
                        values: &shown,
                        selected: settings_menu_selected,
                        keymap: &keymap,
                    },
                    top,
                );
            }

            // 'K': same full-workspace treatment.
            if keybinds_menu_open {
                let keys: Vec<String> = keymap::ALL_ACTIONS
                    .iter()
                    .map(|a| keymap::key_label(keymap.get(*a)))
                    .collect();
                f.render_widget(
                    ui::keybinds_menu::KeybindsMenu {
                        keys: &keys,
                        selected: keybinds_menu_selected,
                        capturing: capturing_key,
                        refused: keybind_refusal.as_deref(),
                    },
                    top,
                );
            }

            // enter on the bottom bar's Eq field, same full-workspace
            // treatment.
            if eq_menu.is_open() {
                f.render_widget(
                    ui::eq_menu::EqMenu {
                        gains: &app.eq_gains,
                        saved: &cfg.eq_custom_presets,
                        source: app.eq_source,
                        modified: app.eq_custom,
                        selected: eq_menu.selected(),
                        state: eq_menu.state(),
                        elapsed: frame_elapsed,
                    },
                    top,
                );
            }

            // the undo tree. drawn over the workspace like the eq
            // menu, because the structure needs the width: a fork is
            // unreadable in a sidebar-sized column.
            if undo_menu_open {
                let rows = undo_tree.rows(start.elapsed());
                f.render_widget(
                    ui::undo_tree::UndoTreeView {
                        rows: &rows,
                        elapsed: frame_elapsed,
                        focused: true,
                    },
                    top,
                );
            }

            if show_mini_bar {
                let item = now_playing.as_ref().expect("show_mini_bar implies Some");
                f.render_widget(
                    MiniPlayerBar {
                        title: &label(item),
                        paused,
                        keymap: &keymap,
                    },
                    // same y/height as the row carved out above, but
                    // main_content's x/width: the strip must not slide
                    // under the sidebar.
                    Rect {
                        x: main_content.x,
                        width: main_content.width,
                        ..mini_bar_row
                    },
                );
            }

            let resize_hint_text = panels.resize_mode.then(|| {
                format!(
                    "resize mode: a/w=sidebar s/d=bottom bar, arrows stretch, {}/esc exit",
                    keymap::key_label(keymap.get(KeyAction::ToggleResizeMode))
                )
            });
            let resize_hint = resize_hint_text.as_deref();
            let flash_level =
                flash.map(|(field, at)| (field, anim::decay(at.elapsed(), FLASH_DURATION)));
            let controls_rect = Rect {
                y: bottom.y + 1,
                width: bottom.width.saturating_sub(help_box_width),
                height: bottom.height.saturating_sub(1),
                ..bottom
            };
            let controls_bar = ControlsBar {
                move_mode: input_mode == InputMode::Move,
                focus_label: match focus {
                    Focus::Sidebar => "sidebar",
                    Focus::Workspace => "workspace",
                    Focus::BottomBar => "bottom bar",
                },
                focused: focus == Focus::BottomBar,
                queue_len: play_queue.upcoming_len(),
                loop_mode: app.loop_mode,
                shuffle_on: app.shuffle,
                speed: app.speed,
                // the curve's name lives in the eq menu now; the
                // bar only answers "is the eq doing anything",
                // which is a question about the gains rather than
                // about what the curve is called.
                eq_active: !eq::is_flat(&app.eq_gains),
                crossfade_on: crossfade_enabled,
                paused,
                muted,
                gap_remaining: gap_left,
                status: playback_status,
                cache_ahead_secs: playback.cache_ahead_secs,
                // mid-drag the bar draws the pending target, not
                // mpv's position: the seek is throttled, the
                // keypress shouldn't look like it was.
                elapsed_secs: scrub.map(|s| s.target_secs).or(elapsed_secs),
                duration_secs,
                flash: flash_level,
                selected: (focus == Focus::BottomBar).then_some(bottombar_selected),
                scrubbing: scrub.is_some(),
                resize_hint,
            };
            let bar = controls_bar.layout(controls_rect);
            for (field, rect) in bar.controls {
                hits.controls.push(hit::Control { field, rect });
            }
            hits.tracks = bar.track;
            f.render_widget(controls_bar, controls_rect);
            f.render_widget(
                ui::helpbox::HelpBox { label: &help_label },
                Rect {
                    x: help_box_x,
                    y: bottom.y + 1,
                    width: help_box_width,
                    height: bottom.height.saturating_sub(1),
                },
            );
            // recorded, not just painted: these boxes own every cell
            // they cover, so a click on one must stop there instead of
            // reaching the row underneath.
            let toasts = notifications.visible();
            hits.toasts = ui::notify::boxes(toasts, area);
            f.render_widget(NotificationOverlay { items: toasts }, area);

            crossfade_layout = None;
            if crossfade_open {
                let layout = ui::crossfade::layout(area, bottom);
                crossfade_layout = Some(layout);
                f.render_widget(
                    ui::crossfade::CrossfadePopup {
                        layout,
                        enabled: crossfade_enabled,
                        seconds: cfg.crossfade_seconds,
                    },
                    area,
                );
            }

            if subtitle_menu_open {
                let values = [
                    format!("{:+.1}s", cfg.subtitles.delay_secs),
                    format!("{}", cfg.subtitles.font_size),
                    format!("{}", cfg.subtitles.position),
                    format!("{:.1}", cfg.subtitles.outline_size),
                    format!("{:.1}", cfg.subtitles.background_opacity),
                    format!("{:.1}", cfg.subtitles.blur),
                    format!("{:.2}", cfg.subtitles.color_level),
                ];
                f.render_widget(
                    ui::subtitle_menu::SubtitleMenu {
                        values: [
                            values[0].as_str(),
                            values[1].as_str(),
                            values[2].as_str(),
                            values[3].as_str(),
                            values[4].as_str(),
                            values[5].as_str(),
                            values[6].as_str(),
                        ],
                        selected: subtitle_menu_selected,
                        keymap: &keymap,
                        alignment_status: &alignment_status,
                        alignment_controls: true,
                    },
                    area,
                );
            }

            // the console goes on absolutely last: it is a centred box
            // over everything else (same class as the subtitle menu),
            // and it claims every key while it is up, so nothing may
            // ever be drawn on top of it. It centres itself in `area`.
            if console_open {
                f.render_widget(
                    ShellsongConsole {
                        console: &console,
                        cursor_visible,
                    },
                    area,
                );
            }
            if torbox_open {
                ui::torbox::render(f, area, &torbox_workspace);
            }
            if watch_open {
                ui::watch::render(f, area, &watch_workspace);
            }
        })?;

        if !first_frame_drawn {
            first_frame_drawn = true;
            wim::trace_mark!("first frame drawn");
        }

        match startup_cache.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(index)) => {
                startup_cache = None;
                // every downloaded track is an ordinary corpus song
                // from here on: searchable, listed on its artist's and
                // album's pages, and playable from disk with the
                // server unreachable (there is no separate downloads
                // view). See `search::merge_downloaded_songs`.
                let merged =
                    search::merge_downloaded_songs(&mut app.corpus, &index, &cfg.navidrome_servers);
                // and the pins those tracks carry are what the row
                // painters mark.
                pinned_ids.extend(index.pinned_ids().map(str::to_string));
                if merged > 0 {
                    app.resync_results();
                }
                *cache_index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = index;
                cache_ready = true;
                wim::trace_mark!("playback cache ready");
            }
            Some(Err(TryRecvError::Disconnected)) => {
                startup_cache = None;
                // degrade rather than leave input blocked forever
                cache_ready = true;
                notifications.push(Severity::Error, "playback cache startup failed");
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        // A socket that has not appeared yet must not hold the first frame
        // or input. Startup items are local files, so neither mpv setup nor
        // restoration needs the play-history scan; only publishing the
        // restored state waits for it (below).
        {
            match preparing.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(results)) => {
                    preparing = None;
                    if let Some(Err(error)) = results.first() {
                        notifications.push(
                            Severity::Alert,
                            format!("buffer_ahead_secs could not be applied: {error}"),
                        );
                    }
                    watch_proxy_ready = proxy_index
                        .and_then(|index| results.get(index))
                        .is_some_and(Result::is_ok);
                    if let Some(Err(error)) = results.get(replaygain_index) {
                        notifications.push(Severity::Error, format!("mpv setup failed: {error}"));
                    }
                    base_volume = results
                        .get(volume_index)
                        .and_then(|result| result.as_ref().ok())
                        .and_then(|value| value.as_f64())
                        .unwrap_or(base_volume);

                    let startup = StartupPlayback {
                        first: pending_first.take(),
                        first_path: pending_first_path.take(),
                        position: resume.as_ref().and_then(|s| s.position_secs),
                        items: std::mem::take(&mut pending_enqueue),
                        paths: std::mem::take(&mut pending_paths),
                        cache: Arc::clone(&cache_index),
                        shuffle: app.shuffle,
                    };
                    restoring = Some(
                        player.run_background(move |client| restore_startup(&client, startup)),
                    );
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    preparing = None;
                    notifications.push(Severity::Error, "mpv startup worker stopped");
                    player_initialized = true;
                    queue_restored = true;
                }
                Some(Err(TryRecvError::Empty)) | None => {}
            }
        }
        match restoring
            .as_ref()
            .filter(|_| cache_ready)
            .map(|rx| rx.try_recv())
        {
            Some(Ok(result)) => {
                restoring = None;
                play_queue = result.queue;
                if let Some(item) = result.first {
                    fire_subtitle_fetch(&cfg, &subtitle_tx, &item);
                    let mut dctx = DownloadCtx {
                        cache: &cache_index,
                        download_tx: &download_tx,
                        downloading: &mut downloading,
                        day_threshold: cfg.cache_days_threshold,
                        habit_auto_download: cfg.habit_auto_download,
                        offline_download_bitrate_kbps: cfg
                            .effective_offline_download_bitrate_kbps(),
                        offline_download_format: &cfg.offline_download_format,
                        offline_cache_max_bytes: cfg.offline_cache_max_bytes,
                        persist: cache::CacheIndex::save,
                    };
                    note_playback_started(&item, &mut dctx, &mut notifications);
                    start_tracking_playback(&cfg, &item, &mut scrobble);
                }
                if let Some(error) = result.load_error {
                    notifications.push(Severity::Error, error);
                }
                if let Some(error) = result.observe_error {
                    notifications.push(
                        Severity::Error,
                        format!("mpv won't report playback position: {error}"),
                    );
                }
                if result.lost > 0 {
                    notifications.push(
                        Severity::Alert,
                        format!("{} of the saved queue could not be restored", result.lost),
                    );
                }
                player_initialized = true;
                queue_restored = true;
                wim::trace_mark!("player observed");
                wim::trace_mark!("mpv playlist refilled");
            }
            Some(Err(TryRecvError::Disconnected)) => {
                restoring = None;
                notifications.push(Severity::Error, "playback restoration stopped; restart wim");
                player_initialized = true;
                queue_restored = true;
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        // mpv is the source of truth for which track is playing, and
        // these are its push notifications about that (see
        // `Mpv::observe_playback`). The whole channel is drained, not
        // one event per frame: mpv emits plenty of events we ignore,
        // and taking one at a time let them delay the ones we don't.
        //
        // the old design counted `end-file` events to guess the
        // position instead, which is what showed the wrong track: a
        // `loadfile replace` (any fresh play, or back) emits an
        // end-file for the track it *evicts*, so starting something new
        // mid-playback counted a phantom advance and left the display a
        // track ahead of mpv for the rest of the session.
        let mut advanced_to: Option<SearchItem> = None;
        let mut playlist_drained = false;
        while let Some(ev) = player_initialized
            .then(|| player.events().try_recv().ok())
            .flatten()
        {
            let (name, value) = match ev {
                mpv::Event::PropertyChange { name, value } => (name, value),
                mpv::Event::StartFile {
                    entry_id: Some(entry_id),
                } => {
                    if let Some(next) = update_playing_entry(
                        &mut play_queue,
                        browse_view.as_mut(),
                        app.shuffle,
                        entry_id,
                    ) {
                        advanced_to = Some(next);
                    }
                    continue;
                }
                mpv::Event::StartFile { entry_id: None } => continue,
            };
            if playback.apply(&name, &value) {
                continue;
            }
            if name == mpv::PROP_PLAYLIST_POS {
                if let Some(next) = update_playlist_position(
                    &mut play_queue,
                    browse_view.as_mut(),
                    app.shuffle,
                    value.as_i64().unwrap_or(-1),
                ) {
                    advanced_to = Some(next);
                }
            } else if name == mpv::PROP_IDLE_ACTIVE {
                playlist_drained = value.as_bool().unwrap_or(false);
            }
        }

        if let Some(next) = advanced_to {
            // `vid` is about what mpv decodes and belongs with the
            // load, not with playback starting, so it stays here.
            set_vid_for_item(&player, &next);
            let started = {
                let mut surf = wim_surface!();
                let mut core = core_ctx!();
                let s = track_started(&next, &mut core);
                let _ = &mut surf;
                s
            };
            if !started.ops.is_empty() {
                shellsong_queued = Some(Box::new(shellsong::Program::of(started.ops)));
            }
            if let Some(bound) = started.bound {
                notifications.push(Severity::Info, bound);
            }
            previous_track = now_playing.replace(next);
        }

        // mpv went back to idling, so its playlist really did run out
        // (unlike end-of-file, which also fires for a track that just
        // got replaced). The upcoming-empty check guards against
        // acting on a stale idle report from before something loaded.
        if playlist_drained {
            // the decision is `core::drained`, shared with shellswim;
            // what stays here are wim's own track-change hooks for a
            // loop-all restart.
            match drained(&player, &cache_index, &mut play_queue, app.loop_mode) {
                Drained::Stale => {}
                Drained::Cleared => now_playing = None,
                Drained::Failed(why) => notifications.push(Severity::Error, why),
                Drained::Restarted(first) => {
                    if !app.shuffle {
                        if let (Some(view), Some(previous)) =
                            (&mut browse_view, now_playing.as_ref())
                        {
                            view.follow_restart(previous, &first);
                        }
                    }
                    // a loop-all restart is a track change, so it is
                    // the same hook the advance above uses.
                    let started = {
                        let mut surf = wim_surface!();
                        let mut core = core_ctx!();
                        let s = track_started(&first, &mut core);
                        let _ = &mut surf;
                        s
                    };
                    if !started.ops.is_empty() {
                        shellsong_queued = Some(Box::new(shellsong::Program::of(started.ops)));
                    }
                    if let Some(bound) = started.bound {
                        notifications.push(Severity::Info, bound);
                    }
                    previous_track = now_playing.replace(first);
                }
            }
        }

        // the fade-out approaching a track's end and the fade-in right
        // after a new one starts are mutually exclusive in time (one
        // happens near end-of-file, the other right after), so this
        // is safe to check unconditionally every frame rather than
        // only while a particular view is showing; volume should fade
        // whether or not the player view is on screen.
        // the between-track gap. mpv holds at the end of each file
        // under `keep-open` and pauses itself; this waits the gap out
        // and then advances.
        //
        // `keep-open` is toggled rather than pinned on because holding
        // also stops mpv ever going idle, and `idle-active` going
        // quiet would take the end-of-playlist and loop-all handling
        // above with it. so it is only on while a gap is wanted *and*
        // something is queued after this track.
        if player_initialized {
            between_tracks.step(
                &player,
                playback.eof_reached,
                play_queue.upcoming_len() > 0,
                Instant::now(),
            );
        }

        if player_initialized && crossfade_enabled && now_playing.is_some() {
            if let Some(started) = fade_in_started_at {
                let t = (started.elapsed().as_secs_f64() / cfg.crossfade_seconds).clamp(0.0, 1.0);
                // a ramp step per frame, so it is sent without waiting
                // for mpv's reply; see `mpv::set_volume_nowait`.
                let _ = player.set_volume_nowait(base_volume * t);
                if t >= 1.0 {
                    fade_in_started_at = None;
                }
            } else {
                if let (Some(elapsed), Some(duration)) = (
                    playback.elapsed_secs,
                    playing_duration(now_playing.as_ref(), playback.duration_secs),
                ) {
                    let remaining = duration - elapsed;
                    if remaining <= cfg.crossfade_seconds {
                        let t = (remaining / cfg.crossfade_seconds).clamp(0.0, 1.0);
                        let _ = player.set_volume_nowait(base_volume * t);
                    }
                }
            }
        }

        // scrobbling: fires the "single" listen exactly once per
        // track, the moment the configured threshold is crossed;
        // checked every tick regardless of which view is on screen,
        // same unconditional treatment as the crossfade ramp above.
        // a no-op (see `fire_scrobble`) if listenbrainz isn't
        // configured at all.
        if !scrobble.scrobbled {
            if let Some(item) = &now_playing {
                if let (Some(elapsed), Some(duration)) =
                    (playback.elapsed_secs, playback.duration_secs)
                {
                    if listenbrainz::should_scrobble(&cfg.scrobble, elapsed, duration) {
                        let listened_at =
                            scrobble.started_unix.unwrap_or_else(listenbrainz::now_unix);
                        fire_scrobble(&cfg, item, listened_at, scrobble.failed_tx.as_ref());
                        scrobble.scrobbled = true;
                    }
                }
            }
        }

        // Watch episodes resume where they were left: follow what is
        // playing, seek once the episode has loaded, record as it plays.
        watch_progress.sync(match &now_playing {
            Some(SearchItem::WatchSource { identity, .. }) => Some(identity),
            _ => None,
        });
        if let Some(target) = watch_progress.tick(playback.elapsed_secs, playback.duration_secs) {
            let _ = player.seek(target, false);
        }

        // the terminal's answer to the graphics probe, taken once. a
        // `full-*` mode only starts drawing from here on, and the whole
        // decision (upgrade only a mode nobody cycled, say so when a
        // full-* config has nothing to draw with) is `ArtProbe::poll`.
        if let Some(alert) = art.poll() {
            notifications.push(Severity::Alert, alert);
        }

        if warming_corpus
            .as_ref()
            .is_some_and(|warm| warm.is_finished())
        {
            cached_entries = warming_corpus
                .take()
                .map(|warm| warm.take().into_cached_entries());
        }
        let mut corpus_changed = false;
        if let Some(cached) = &mut cached_entries {
            let added =
                app.corpus
                    .merge_cached_batch(cached, search::CACHED_ROWS_PER_FRAME, |client| {
                        cfg.navidrome_servers.iter().any(|nav| {
                            client.matches(nav)
                                && !server_reachable
                                    .get(&nav.url)
                                    .is_some_and(|status| status.ok)
                        })
                    });
            if added > 0 {
                // a full re-rank per batch is costly with a query typed, so
                // it is paced, and always done when the last batch lands
                if cached.is_empty() || last_cached_resync.elapsed() >= Duration::from_millis(50) {
                    corpus_changed = true;
                    last_cached_resync = Instant::now();
                }
                warmup.poke();
            }
            if cached.is_empty() {
                cached_entries = None;
                app.loading_cached_catalog = false;
            }
        }

        // drain whatever the library scan thread read since the last
        // frame, in batches rather than per file; the channel
        // disconnecting is the scan thread signing off (it drops its
        // sender), which is what clears the "scanning" message.
        let mut scanned_batches = 0;
        for _ in 0..8 {
            match scan_rx.try_recv() {
                Ok(batch) => {
                    app.corpus.add_local_tracks(batch);
                    scanned_batches += 1;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    app.scanning_library = false;
                    break;
                }
            }
        }
        if scanned_batches > 0 || corpus_changed {
            app.resync_results();
        }
        // the tag index the scan writes is what makes the *next* launch
        // warm, so a failed write is worth one line rather than a
        // silently cold start forever. `poll` takes it, so it says this
        // once.
        if let Some(why) = scan_report.poll() {
            notifications.push(Severity::Alert, why);
        }

        // drain whatever the background sync thread finished since the
        // last frame; `apply_sync_result` decides what is worth saying
        // (one note per transition, never a repeat of the same
        // failure), and an offline -> online transition runs the
        // recovery hooks below.
        while let Ok(sr) = sync_rx.try_recv() {
            let mut notes = Vec::new();
            let ok = sr.result.is_ok();
            let recovered = apply_sync_result(
                &mut server_reachable,
                &mut app.offline_servers,
                &sr.url,
                ok,
                match &sr.result {
                    Ok(_) => None,
                    Err(message) => Some(message.as_str()),
                },
                &mut notes,
            );
            // reported either way: a server that answered with an
            // error has still answered, so nothing is left "connecting"
            // forever; only a server nothing has been heard from at all
            // keeps the message up.
            if ok || !sync_still_starting(&server_reachable, &cfg.navidrome_servers) {
                app.syncing_servers = false;
            }
            if let Ok((catalog, starred)) = sr.result {
                if let Some(why) = merge_catalog_into_app(&mut app, catalog) {
                    notifications.push(Severity::Alert, why);
                }
                remote_starred.extend(starred);
                // a freshly indexed server brings artists and
                // albums the last enrichment probe never saw.
                warmup.poke();
                // and it is up: whatever configured artists it lists,
                // fetch their songs. After a failure this re-resolves
                // every one of them for this server (the failure forgot
                // them below).
                spawn_followed_resolutions(
                    &sr.url,
                    &cfg,
                    &app.corpus,
                    &mut followed,
                    &followed_tx,
                    &mut notifications,
                );
            } else {
                // a server that failed is unknown again: what it lists
                // is not settled, so its followed artists must be
                // resolved afresh whenever it comes back.
                followed.forget_server(&sr.url);
            }
            for (severity, text) in notes {
                notifications.push(severity, text);
            }
            if recovered {
                // the outage may have outlived the nav cache ttl (and
                // the sync's fingerprint invalidation only fires on
                // catalog-visible changes), so what this server's
                // caches hold may predate the outage.
                let back = wim::subsonic::normalize_url(&sr.url);
                for client in app.corpus.remote_clients() {
                    if client.base_url() == back {
                        client.drop_nav_cache();
                    }
                }
                // an open browse view is showing pre-outage answers:
                // reopen it once, through the loader (whose generation
                // bump drops whatever the stale open still had in
                // flight). Never while the user is filtering it (do
                // not yank a typing user), and never focus it:
                // recovery must not steal what the user is doing.
                let refresh = last_browse
                    .as_ref()
                    .filter(|item| {
                        browse_view.as_ref().is_some_and(|bv| !bv.filtering)
                            && item.client().is_some_and(|c| c.base_url() == back.as_str())
                    })
                    .cloned();
                if let Some(item) = refresh {
                    let fallback = browse_fallback(&item, &app.corpus, &cache_index);
                    if let Some(opened) = browse_loader.open(&item, fallback) {
                        browse_art.clear();
                        browse_view = Some(opened);
                    }
                }
                // a query typed while the server was out never reached
                // it; send it again now that the offline gate in
                // `notify_query_changed` has just lifted.
                if !app.query.trim().is_empty() {
                    notify_query_changed(&app, &remote_search_tx);
                }
            }
        }

        // a followed artist's discography resolved off thread (one
        // worker per artist and server): index the songs, so search
        // and the artist/album pages list them like any others, then
        // download them pinned against cache eviction. No separate
        // downloads view; they are just songs that happen to be on
        // disk. One info toast per batch with something to fetch.
        while let Ok((artist, url, result)) = followed_rx.try_recv() {
            match result {
                Ok(songs) => {
                    let found = !songs.is_empty();
                    if followed.note_answer(&artist, &url, found, cfg.navidrome_servers.len()) {
                        notifications.push(
                            Severity::Info,
                            format!("no configured server lists an artist named {artist}"),
                        );
                    }
                    // the pins those songs will carry; the rows are
                    // marked from here on (the cache holds the durable
                    // flag, see `CacheIndex::set_pinned`).
                    pinned_ids.extend(songs.iter().filter_map(|song| match song {
                        SearchItem::Song { id, .. } => Some(id.clone()),
                        _ => None,
                    }));
                    let added = songs
                        .iter()
                        .filter(|song| app.corpus.add_song((*song).clone()))
                        .count();
                    if added > 0 {
                        app.resync_results();
                    }
                    let mut dctx = DownloadCtx {
                        cache: &cache_index,
                        download_tx: &download_tx,
                        downloading: &mut downloading,
                        day_threshold: cfg.cache_days_threshold,
                        habit_auto_download: cfg.habit_auto_download,
                        offline_download_bitrate_kbps: cfg
                            .effective_offline_download_bitrate_kbps(),
                        offline_download_format: &cfg.offline_download_format,
                        offline_cache_max_bytes: cfg.offline_cache_max_bytes,
                        persist: cache::CacheIndex::save,
                    };
                    let done = download_tracks(&songs, &mut dctx, &mut notifications, Pin::Pinned);
                    if done.started > 0 {
                        notifications.push(
                            Severity::Info,
                            format!("following {artist}: downloading {} track(s)", done.started),
                        );
                    }
                }
                Err(why) => {
                    notifications.push(Severity::Error, format!("{artist} on {url}: {why}"));
                }
            }
        }

        // whatever an open album/artist fetched since the last frame.
        // replies for a view that's since been closed or replaced are
        // dropped inside `poll` (see docs/async-open.md); the art
        // protocol is built here because the `Picker` lives here.
        let browse_loaded = browse_loader.poll(&mut browse_view);
        if browse_loaded.art.is_some() {
            // cleared rather than built here: the per-frame block
            // above builds it *with its key*, and this site had no key
            // to give it. that mismatch is exactly the desync
            // `ProtocolCache` exists to make unrepresentable -- the
            // protocol was set here while `browse_art_key` was set
            // somewhere else.
            browse_art.clear();
        }
        for msg in browse_loaded.errors {
            notifications.push(Severity::Error, msg);
        }

        let current_alignment_key = alignment_item_key(now_playing.as_ref());
        if alignment_for != current_alignment_key {
            if let Some(worker) = alignment_worker.take() {
                worker.cancel();
                alignment_status = "cancelled: playback changed".into();
            }
            if let Some((preview, _)) = alignment_preview.take() {
                subtitle_align::discard_preview(&preview);
                alignment_status = "preview discarded: playback changed".into();
            }
            alignment_preview_loaded = false;
            alignment_restore_sid = None;
            alignment_audio_stream = None;
            alignment_for = None;
        }
        loop {
            let event = alignment_worker
                .as_ref()
                .and_then(|worker| worker.events.try_recv().ok());
            let Some(event) = event else { break };
            match event {
                AlignmentEvent::Progress { stage, done, total } => {
                    alignment_status = format!("{stage} · {done}/{total}");
                }
                AlignmentEvent::Ready(preview) => {
                    let subtitle_still_selected = player
                        .selected_subtitle_track()
                        .ok()
                        .flatten()
                        .is_some_and(|track| Some(track.id) == alignment_restore_sid);
                    let audio_still_selected =
                        player.selected_audio_ff_index().ok().flatten() == alignment_audio_stream;
                    if alignment_for == current_alignment_key
                        && subtitle_still_selected
                        && audio_still_selected
                    {
                        alignment_status = format!(
                            "ready {:+.1}s {:.3}x · {} matches · {:.0}% · p preview",
                            preview.offset_secs,
                            preview.scale,
                            preview.matches,
                            preview.confidence * 100.0
                        );
                        notifications.push(
                            Severity::Info,
                            format!(
                                "alignment suggestion ready: {:+.1}s, {:.0}% confidence; open subtitles to preview",
                                preview.offset_secs,
                                preview.confidence * 100.0
                            ),
                        );
                        alignment_preview =
                            Some((preview, alignment_restore_sid.unwrap_or_default()));
                        alignment_preview_loaded = false;
                    } else {
                        subtitle_align::discard_preview(&preview);
                        alignment_status =
                            "subtitle/audio selection changed; result discarded".into();
                    }
                    alignment_worker = None;
                }
                AlignmentEvent::Failed(message) => {
                    notifications.push(Severity::Alert, message.clone());
                    alignment_status = format!("alignment failed: {message}");
                    alignment_worker = None;
                    alignment_for = None;
                }
                AlignmentEvent::Cancelled => {
                    alignment_status = "alignment cancelled".into();
                    alignment_worker = None;
                    alignment_for = None;
                }
            }
        }

        // a subtitle `fire_subtitle_fetch` landed; loading it is this
        // thread's job, it owns the mpv handle.
        while let Ok(sub) = subtitle_rx.try_recv() {
            // three round trips, so a reply routinely outlives the
            // video it was for; `sub_add` carries mpv's `select` flag,
            // so loading it unguarded makes A's subtitle B's own.
            if !wim::core::subtitle_belongs_to_playing(&sub, now_playing.as_ref()) {
                continue;
            }
            match sub {
                wim::core::SubtitleOutcome::Ready(ready) => {
                    if player.sub_add(&ready.path).is_ok() {
                        notifications.push(
                            Severity::Info,
                            format!("subtitle: {} ({})", ready.release, ready.language),
                        );
                    }
                }
                // said rather than swallowed: only "no subtitles for
                // this film" is silent now, so a refused key does not
                // look like one.
                wim::core::SubtitleOutcome::Failed { why, .. } => {
                    notifications.push(Severity::Alert, why);
                }
            }
        }

        // the server refused a star, so the optimistic flip goes back.
        // reverting rather than re-asking: the user saw it take, and a
        // retry loop against a server saying no is worse than one
        // honest line.
        // the live curve is what gets saved, wherever it changed.
        //
        // `persist_eq` was reachable only from the eq menu's own key
        // block, so `e` to cycle the eq and `: eq(rock)` were audible
        // now and gone next launch, while the identical change made
        // in the menu persisted. the three menu sites stay: they
        // change the saved-preset *list*, which this cannot see.
        //
        // comparing rather than remembering covers a path nobody has
        // written yet, and `persist_eq` writes `cfg` before saving, so
        // a refused write leaves the two equal and does not retry
        // every frame. skipped on a non-finite gain, which would never
        // compare equal and so would retry forever.
        let live = eq::persisted(app.eq_source, app.eq_gains, &cfg.eq_custom_presets);
        let finite = live
            .1
            .is_none_or(|gains| gains.iter().all(|g| g.is_finite()));
        if finite && (cfg.eq_preset.clone(), cfg.eq_gains) != live {
            persist_eq(&mut cfg, &app, &mut notifications);
        }

        while let Ok(failed) = scrobble_failed_rx.try_recv() {
            notifications.push(
                Severity::Error,
                format!("listenbrainz refused the {}: {}", failed.kind, failed.error),
            );
        }

        while let Ok(failed) = star_rx.try_recv() {
            if failed.wanted {
                remote_starred.remove(&failed.id);
            } else {
                remote_starred.insert(failed.id.clone());
            }
            let verb = if failed.wanted { "star" } else { "unstar" };
            notifications.push(
                Severity::Error,
                format!("couldn't {verb}: {}", failed.error),
            );
        }

        // a lyrics fetch landed. whatever arrives here belongs to the
        // request still standing: the loader drops a reply for a
        // superseded request, `track_started` disowns one the track
        // changed under, and closing the pane disowns one too. this
        // comment claimed all that while only the first was true.
        if let Some((track, result)) = lyrics_loader.poll() {
            match result {
                Ok(Some(l)) => {
                    lyrics_client.track_display(&l);
                    lyrics.open_lyrics(&l, track);
                }
                Ok(None) => notifications.push(Severity::Info, format!("no lyrics for {track}")),
                Err(e) => notifications.push(Severity::Error, format!("lyrics lookup failed: {e}")),
            }
        }

        // drain whatever the live remote-search thread answered since
        // the last frame; merged unconditionally and re-filtered
        // against whatever's actually typed right now (see
        // `spawn_background_search`'s doc for why that's safe even if
        // the query's since moved on).
        while let Ok(outcome) = remote_search_result_rx.try_recv() {
            app.corpus
                .add_subsonic_search_result(outcome.result, &outcome.client);
            app.resync_results();
            // a wider corpus can mean more artists and albums worth
            // enriching than the last probe found.
            warmup.poke();
            // an answer is in, so the results for whatever is typed are
            // as complete as a shellsong program should wait for.
            settle.answered(&outcome.query);
        }

        if warming_enrichment
            .as_ref()
            .is_some_and(|warm| warm.is_finished())
        {
            enrichment = warming_enrichment
                .take()
                .and_then(|warm| warm.join().ok())
                .unwrap_or_default();
            warmup.answered();
            warmup.poke();
        }

        // drain whatever the background enrichment fetcher answered
        // since the last frame. nothing here touches the network: it
        // folds the answers into the engine's inputs and marks the
        // menu for one re-run, however many answers arrived.
        let mut enrichment_grew = false;
        while let Ok(event) = enrich_rx.try_recv() {
            match event {
                EnrichmentEvent::ArtistInfo { id, info } => {
                    enrichment.add_artist_info(&id, &info);
                    enrichment_grew = true;
                    warmup.answered();
                }
                EnrichmentEvent::TopSongs {
                    artist,
                    songs,
                    client,
                } => {
                    suggest_catalog.ingest_songs(&songs, &client);
                    enrichment.add_top_songs(&artist, &songs);
                    enrichment_grew = true;
                    warmup.answered();
                }
                EnrichmentEvent::Album {
                    artist,
                    name,
                    songs,
                    client,
                } => {
                    // an empty tracklist means the fetch failed or the
                    // album really has no songs; recording a total of
                    // zero would blind both coverage generators to it,
                    // so mark it asked and leave the total unknown.
                    if songs.is_empty() {
                        suggest_catalog.mark_album_asked(&artist, &name);
                    } else {
                        suggest_catalog.ingest_album(&artist, &name, &songs, &client);
                        warmup.answered();
                    }
                }
                EnrichmentEvent::JobDone => {
                    warmup.job_done();
                }
            }
        }
        if enrichment_grew {
            // a small file written at most once per frame that saw an
            // answer; a failed write only ever costs a re-fetch.
            let _ = enrichment.save();
        }
        if warmup.take_stale() && suggestions.is_some() {
            {
                let starred = suggestion_starred_keys(&remote_starred, &favorites);
                let refreshed = recompute_suggestions(
                    &mut suggest_catalog,
                    &app.corpus,
                    &cache_index,
                    &starred,
                    &enrichment,
                );
                // the list can shrink as well as grow (a row dedups
                // into a stronger reason), so the cursor is clamped
                // rather than assumed still valid.
                suggestions_selected =
                    suggestions_selected.min(ui::suggestions::count(&refreshed).saturating_sub(1));
                suggestions = Some(refreshed);
            }
        }
        // warm up only while the menu is open: these are network calls
        // for one feature, nobody should pay for them unprompted, and
        // the next batch is only picked once the last one finished.
        // all of that rule lives in `Warmup::should_fetch`.
        if warming_enrichment.is_none() && warmup.should_fetch(suggestions.is_some()) {
            let starred = suggestion_starred_keys(&remote_starred, &favorites);
            let guard = cache_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let job = next_enrichment_job(&suggest_catalog, &guard, &starred, &enrichment);
            drop(guard);
            if !job.is_empty() {
                warmup.sent(enrich_job_tx.send(job).is_ok());
            }
        }

        if last_cache_sweep.elapsed() >= CACHE_SWEEP_INTERVAL {
            sweep_cache(&cache_index, cfg.cache_eviction_days);
            last_cache_sweep = Instant::now();
        }

        // drain whatever any in-flight download (auto or manual) has
        // reported since the last frame; `downloading` only ever
        // tracks ids currently mid-transfer, so both terminal variants
        // remove the id regardless of success/failure.
        while let Ok(event) = download_rx.try_recv() {
            match event {
                DownloadEvent::Progress {
                    id,
                    downloaded,
                    total,
                } => notifications.update_progress(&id, downloaded, total),
                DownloadEvent::Done { id, label } => {
                    downloading.remove(&id);
                    complete_albums_seen = None;
                    notifications.finish_progress(
                        &id,
                        Severity::Info,
                        format!("downloaded: {label}"),
                    );
                }
                DownloadEvent::Failed { id, label, error } => {
                    downloading.remove(&id);
                    notifications.finish_progress(
                        &id,
                        Severity::Error,
                        format!("download failed: {label}: {error}"),
                    );
                }
            }
        }

        let tracklists_rev = wim::tracklists::global().revision();
        if cache_ready
            && complete_albums_seen != Some(tracklists_rev)
            && complete_albums_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
        {
            complete_albums_seen = Some(tracklists_rev);
            complete_albums_at = Some(Instant::now());
            let fresh = {
                let index = cache_index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                wim::tracklists::global().complete_albums(|id| index.cached_path(id).is_some())
            };
            for gone in complete_albums.difference(&fresh) {
                pinned_ids.remove(gone);
            }
            pinned_ids.extend(fresh.iter().cloned());
            complete_albums = fresh;
        }

        // the throttled half of scrub mode: arrows only moved the
        // target, this sends at most one absolute seek per interval, so
        // a held arrow key costs one ipc round-trip per 80ms instead of
        // one per keypress. the poll below bounds the lag at a frame.
        if scrub_pending {
            match scrub {
                Some(s) if scrub_sent_at.is_none_or(|at| at.elapsed() >= SCRUB_SEEK_INTERVAL) => {
                    if let Err(e) = player.seek(s.target_secs, false) {
                        notifications.push(Severity::Error, format!("error seeking: {e}"));
                    }
                    scrub_sent_at = Some(Instant::now());
                    scrub_pending = false;
                }
                None => scrub_pending = false,
                _ => {}
            }
        }

        // shellsong's own volume ramps, ticked unconditionally like the
        // crossfade ramp above and for the same reason: volume should
        // fade whether or not the console is still on screen.
        // both halves of the seam, built from this frame's locals at
        // every use the way `DownloadCtx` already is. Macros rather
        // than functions because they are struct literals over
        // `main`'s own locals; two disjoint borrow sets, which is why
        // they can be held at once. See docs/library-seam.md.
        if let Some(ramp) = shellsong_fade {
            let _ = player.set_volume_nowait(ramp.level_at(shellsong_now));
            if ramp.finished(shellsong_now) {
                shellsong_fade = None;
            }
        }
        // `pause(30s)` letting go. the mirror of `sleep_due` below,
        // and checked first for no reason other than reading order.
        if resume_due.is_some_and(|due| shellsong_now >= due) {
            resume_due = None;
            let _ = player.set_pause(false);
        }
        if let Some(due) = sleep_due {
            let fade_over = fade_span(cfg.crossfade_seconds);
            match shellsong_host::sleep_step(due, fade_over, base_volume, shellsong_now) {
                SleepStep::Waiting => {}
                SleepStep::Fading(level) => {
                    let _ = player.set_volume(level);
                }
                SleepStep::Expired => {
                    sleep_due = None;
                    if !paused {
                        let _ = player.toggle_pause();
                    }
                    // back up to the ceiling, or unpausing later would
                    // start silent.
                    let _ = player.set_volume(base_volume);
                    notifications.push(Severity::Info, "sleep timer: paused");
                    console.note("slept");
                }
            }
        }

        // drive whatever shellsong program is running: step in a loop,
        // applying each `Emit` before the next `step`, and stop for
        // this frame on `AwaitResults` or `Done`. Never blocks; a
        // command that searches resumes on a later frame, once the
        // results for its query have settled.
        // one call: `core::drive` owns the step loop, so wim and
        // shellswim cannot diverge on await handling, on when a
        // finished program is dropped, or on where a failure lands.
        let mut shellsong_quit = false;
        if player_initialized && !app.loading_cached_catalog {
            if shellsong_program.is_none() {
                shellsong_program = typed_programs
                    .pop_front()
                    .or_else(|| shellsong_queued.take());
            }
            if let Some(program) = shellsong_program.as_mut() {
                let mut surf = wim_surface!();
                let mut core = core_ctx!();
                match drive(program, &mut core, &mut surf, |c| c.settle.settled(c.now)) {
                    Drive::Quit => {
                        shellsong_quit = true;
                        shellsong_program = None;
                    }
                    Drive::Done => shellsong_program = None,
                    // the results a `Resolve` wants are not in yet; resume
                    // next frame rather than spinning or blocking.
                    Drive::Await => {}
                }
            }
        }
        if shellsong_quit {
            break;
        }

        // whichever animations are actually live this frame set the
        // poll timeout: the display's frame budget while something is
        // moving, a long idle sleep otherwise. a static screen (no
        // selection pulse, no blinking cursor, nothing playing) must
        // not redraw at 60fps just because the display could.
        let selection_pulsing = !wim::anim::reduced_motion()
            && match focus {
                Focus::Sidebar => app.has_results(),
                // every list the workspace can hold, not just the browse
                // view: the suggestions menu and the queue view both plate
                // a selected row, and leaving them out dropped their pulse
                // to the 100ms idle poll, a tenth of the display rate.
                Focus::Workspace => {
                    browse_view.is_some() || suggestions.is_some() || queue_view_open
                }
                Focus::BottomBar => false,
            };
        let banner_showing = now_playing.is_none()
            && browse_view.is_none()
            && !lyrics.is_open()
            && !wim::anim::reduced_motion();
        // how long ago playback paused; `None` while it is not paused
        match (paused, paused_since) {
            (true, None) => paused_since = Some(Instant::now()),
            (false, Some(_)) => paused_since = None,
            _ => {}
        }
        let pause_settling = paused_since.is_some_and(|at| at.elapsed() < PAUSE_SETTLE);
        let animating_beyond_banner = !tiers.static_modal()
            && (selection_pulsing
                || console_open
                // a program resumes a frame at a time, so dropping to
                // the idle poll would make an awaited search crawl.
                || shellsong_program.is_some()
                || browse_view.as_ref().is_some_and(|bv| bv.filtering)
                // an open still filling in has to redraw as its rows
                // land, whichever pane holds focus.
                || browse_view.as_ref().is_some_and(|bv| bv.loading)
                // moving things (the level meter, the clock) only while audio
                // is, plus a moment for the bars to fall after a pause: a
                // paused player was redrawing at the display rate for nothing
                || (now_playing.is_some() && !player_minimized && (!paused || pause_settling))
                || scrub.is_some()
                // a pending sleep timer's countdown ticks while paused
                || (sleep_due.is_some() && now_playing.is_some() && !player_minimized)
                // a gap counts down on screen, and mpv is paused
                // through it, so none of the playback-driven
                // conditions above would keep the frame rate up.
                || between_tracks.holding()
                || input_mode == InputMode::Move
                || flash.is_some_and(|(_, at)| at.elapsed() < FLASH_DURATION));
        // the caret is the only motion left: sleep to its next flip
        // rather than redrawing at the animation rate for identical frames.
        let caret_only = app.editing_query && !tiers.static_modal();
        let animating = animating_beyond_banner || (!tiers.static_modal() && banner_showing);
        let input_ready = player_initialized && !app.loading_cached_catalog;
        let timeout = if cached_entries.is_some() {
            // More cached rows are already in memory. Poll for input without
            // sleeping before consuming the next bounded batch.
            Duration::from_micros(1)
        } else if !input_ready {
            Duration::from_millis(5)
        } else if animating_beyond_banner {
            // direct manipulation gets the display's rate; everything else
            // that moves (meters, pulses) is smooth at 30 and a diff of the
            // whole screen per frame is the single biggest cost there is
            if scrub.is_some() || input_mode == InputMode::Move {
                frame.interval()
            } else {
                frame.interval().max(anim::ANIMATION_FRAME_INTERVAL)
            }
        } else if animating {
            // the banner's motions have 4s+ periods; presenting them at
            // the display rate only burns cpu and terminal bytes
            frame.interval().max(anim::BANNER_FRAME_INTERVAL)
        } else if caret_only {
            anim::until_next_blink(start.elapsed(), anim::CURSOR_BLINK).min(anim::IDLE_POLL)
        } else {
            anim::IDLE_POLL
        };

        // a queue batch resolved. the resolver has already dropped any
        // belonging to a superseded request, which matters more here
        // than elsewhere: a late arrival would not just draw something
        // stale, it would append to the queue behind the user's back.
        // the undo tree's root, planted once before any key is read.
        // it cannot be planted lazily from `dispatch_action` the way
        // `apply_op` does it: `app.handle_key` has already applied
        // loop/shuffle/speed by the time an action arrives, so a
        // "before" captured there is really an "after", and undoing
        // the first keypress of a session would restore what it had
        // just left.
        if player_initialized && queue_restored && undo_tree.is_unrooted() {
            let core = core_ctx!();
            let root = wim::undo::Snapshot::capture(&core);
            let now = core.now;
            core.undo.plant(root, now);
        }

        if let Some(rx) = &connectivity_rx {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                outcome => {
                    connectivity_rx = None;
                    if let Ok(report) = outcome {
                        apply_connectivity(
                            report,
                            &cfg.navidrome_servers,
                            nav_manager.as_mut(),
                            &mut notifications,
                        );
                    }
                }
            }
        }
        // a server being added/reconnected answers off the ui thread
        if let Some(pending) = &pending_connect {
            match pending.rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                outcome => {
                    let PendingConnect { nav, kind, .. } = pending_connect.take().expect("set");
                    let result = outcome
                        .unwrap_or_else(|_| Err("connection attempt stopped unexpectedly".into()))
                        .map(|catalog| wim::catalog::finish_navidrome_index(&mut app, catalog));
                    match kind {
                        ConnectKind::Onboarding => match result {
                            Ok(msg) => {
                                edit_servers(&mut cfg, &servers_tx, |s| s.push(nav));
                                config::save_or_warn(&cfg, &mut notifications);
                                notifications
                                    .push(Severity::Info, format!("navidrome connected: {msg}"));
                                // skipped while it connected: the server is
                                // still added, but the step is not ours to move
                                if let Some(ob) = onboarding
                                    .as_mut()
                                    .filter(|ob| matches!(ob.step, Step::Navidrome))
                                {
                                    ob.advance();
                                }
                            }
                            Err(msg) => {
                                if let Some(ob) = onboarding
                                    .as_mut()
                                    .filter(|ob| matches!(ob.step, Step::Navidrome))
                                {
                                    ob.login_message = format!("{msg} (esc to skip)");
                                }
                            }
                        },
                        ConnectKind::NavAdd => match result {
                            Ok(msg) => {
                                notifications
                                    .push(Severity::Info, format!("connected: {}", nav.url));
                                edit_servers(&mut cfg, &servers_tx, |s| s.push(nav));
                                config::save_or_warn(&cfg, &mut notifications);
                                warn_plaintext_password(&cfg, &mut notifications);
                                if let Some(nm) = &mut nav_manager {
                                    nm.connection_status
                                        .push(Some(wim::navmanager::ConnectionStatus::Online));
                                    nm.selected = cfg.navidrome_servers.len() - 1;
                                    nm.step = NavManagerStep::List;
                                    nm.message = format!("connected: {msg}");
                                }
                            }
                            Err(msg) => {
                                notifications.push(Severity::Error, format!("{}: {msg}", nav.url));
                                if let Some(nm) = &mut nav_manager {
                                    nm.message = format!("{msg} (esc to go back)");
                                }
                            }
                        },
                        ConnectKind::NavReconnect => {
                            // the profile may have been removed or moved
                            // while it connected, so find it by url now
                            let index = cfg
                                .navidrome_servers
                                .iter()
                                .position(|server| server.url == nav.url);
                            if let (Some(nm), Some(index)) = (&mut nav_manager, index) {
                                if index >= nm.connection_status.len() {
                                    nm.connection_status.resize(index + 1, None);
                                }
                                nm.connection_status[index] = Some(match &result {
                                    Ok(_) => wim::navmanager::ConnectionStatus::Online,
                                    Err(message)
                                        if wim::catalog::is_authentication_message(message) =>
                                    {
                                        wim::navmanager::ConnectionStatus::ConfigurationIssue
                                    }
                                    Err(_) => wim::navmanager::ConnectionStatus::Unreachable,
                                });
                                nm.message = match result {
                                    Ok(msg) => format!("reconnected: {msg}"),
                                    Err(msg) => {
                                        notifications
                                            .push(Severity::Error, format!("{}: {msg}", nav.url));
                                        msg
                                    }
                                };
                            }
                        }
                    }
                }
            }
        }

        while let Some((into, label, tracks)) = track_resolver.poll() {
            let mut surf = wim_surface!();
            let mut core = core_ctx!();
            match tracks {
                Ok(tracks) if tracks.is_empty() => core.notifications.push(
                    Severity::Info,
                    format!("nothing to {} in {label}", into.verb()),
                ),
                Ok(tracks) => match into {
                    Intent::Play => {
                        match wim::core::start_session(tracks, false, &mut core, &mut surf) {
                            Ok(status) => core.notifications.push(Severity::Info, status),
                            Err(why) => core.notifications.push(Severity::Error, why),
                        }
                    }
                    Intent::Back => {
                        append_resolved(&tracks, &mut core);
                        // the row for this queue op was written before the
                        // fan-out landed, so it holds a state with none of
                        // these tracks in it and redo would lose them.
                        let after = wim::undo::Snapshot::capture(&core);
                        core.undo.amend_row(&format!("queued {label}"), after);
                    }
                    Intent::Front => match front_resolved(&tracks, &mut core) {
                        Ok(n) => core
                            .notifications
                            .push(Severity::Info, format!("queued {n} tracks next")),
                        Err(why) => core.notifications.push(Severity::Error, why),
                    },
                    // unlike the queue arms, this one always reports:
                    // the fetch already said "resolving ...", so going
                    // quiet on "already cached" would leave that as the
                    // last word.
                    Intent::Download => {
                        let done = download_resolved(&tracks, &mut core);
                        core.notifications.push(Severity::Info, done.status);
                    }
                    // wim opens a page instead; nothing requests this here.
                    Intent::Browse => {}
                },
                Err(why) => core.notifications.push(Severity::Error, why),
            }
            let _ = &mut surf;
        }

        let ev = if input_ready && !queued_input.is_empty() {
            queued_input.pop_front()
        } else if art.in_flight() {
            // not reading events while the graphics query owns stdin: two
            // readers would split the terminal's reply between them
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            None
        } else {
            // never enter crossterm without data: once the terminal is
            // gone it spins forever instead of returning (crossterm #793)
            match wim::term::wait_for_input(timeout) {
                wim::term::InputWait::Timeout => None,
                wim::term::InputWait::HungUp => {
                    if player_initialized {
                        save_playback_state(&player, &play_queue);
                    }
                    break;
                }
                wim::term::InputWait::Readable => match event::poll(Duration::ZERO) {
                    Ok(true) => match event::read() {
                        Ok(ev) => Some(ev),
                        Err(_) => {
                            if player_initialized {
                                save_playback_state(&player, &play_queue);
                            }
                            break;
                        }
                    },
                    Ok(false) => None,
                    Err(_) => {
                        if player_initialized {
                            save_playback_state(&player, &play_queue);
                        }
                        break;
                    }
                },
            }
        };
        if let Some(ev) = ev {
            // a terminal that reports key releases must not double-fire
            if matches!(&ev, Event::Key(k) if k.kind == crossterm::event::KeyEventKind::Release) {
                continue;
            }
            last_input = Instant::now();
            // only the resize notice is on screen below the minimum size,
            // so input must not act on an interface nobody can see
            if matches!(ev, Event::Key(_) | Event::Mouse(_) | Event::Paste(_))
                && !matches!(&ev, Event::Key(key) if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL))
                && crossterm::terminal::size().is_ok_and(|(cols, rows)| {
                    cols < ui::draw::MIN_COLS || rows < ui::draw::MIN_ROWS
                })
            {
                continue;
            }
            if !input_ready {
                if matches!(&ev, Event::Key(key) if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL))
                {
                    // Do not overwrite saved playback with an empty queue.
                    if player_initialized {
                        save_playback_state(&player, &play_queue);
                    }
                    break;
                }
                // Search editing is entirely local. Other events keep their
                // original order until startup playback and observers are ready.
                let plain_screen = onboarding.is_none()
                    && nav_manager.is_none()
                    && !help_open
                    && !console_open
                    && !torbox_open
                    && !watch_open
                    && !settings_menu_open
                    && !subtitle_menu_open
                    && !keybinds_menu_open
                    && !undo_menu_open
                    && !eq_menu.is_open()
                    && !crossfade_open
                    && browse_view.is_none();
                // Help and the console only edit local UI state: a submitted
                // console line is held in `shellsong_program`, which is not
                // driven until the player is ready. They stay in order
                // behind anything already queued.
                let local_overlay = (help_open || console_open)
                    && onboarding.is_none()
                    && nav_manager.is_none()
                    && !torbox_open
                    && !watch_open
                    && matches!(&ev, Event::Key(_) | Event::Paste(_) | Event::Resize(..));
                let safe = queued_input.is_empty()
                    && (local_overlay
                        || (plain_screen
                            && match &ev {
                                Event::Key(key) if app.editing_query => key.code != KeyCode::Enter,
                                Event::Key(key) => {
                                    key.code == keymap.get(KeyAction::StartSearch)
                                        || key.code == keymap.get(KeyAction::OpenHelp)
                                        || key.code == shellsong::OPEN_KEY
                                }
                                Event::Paste(_) => app.editing_query,
                                Event::Resize(..) => true,
                                _ => false,
                            }));
                // a click replayed after the layout shifted would hit a
                // different row, so pointer events before ready are dropped
                if matches!(ev, Event::Mouse(_)) {
                    continue;
                }
                if !safe {
                    queued_input.push_back(ev);
                    continue;
                }
            }

            // bracketed paste delivers the whole pasted string as one
            // event, not synthesized keystrokes; enabling bracketed
            // paste mode (term.rs) without handling this event meant
            // paste did literally nothing. route it to whichever text
            // input is actually active, same priority order as key
            // handling below.
            if let Event::Paste(text) = &ev {
                if crossfade_open {
                    continue;
                }
                // single-line credential/path fields only; the search box
                // and console keep what was pasted
                let field = clean_paste(text);
                let field = field.as_str();
                if let Some(ob) = &mut onboarding {
                    match ob.step {
                        Step::Navidrome => ob.login.current_mut().push_str(field),
                        Step::TorBox => ob.torbox_token_file_input.push_str(field),
                        Step::ListenBrainz => ob.listenbrainz_token_input.push_str(field),
                        Step::Lyrics => ob.musixmatch_key_file_input.push_str(field),
                        Step::LibraryPaths => ob.path_input.push_str(field),
                        _ => {}
                    }
                } else if let Some(nm) = &mut nav_manager {
                    if let NavManagerStep::Add(form) = &mut nm.step {
                        form.current_mut().push_str(field);
                    }
                } else if torbox_open && torbox_workspace.link_input.is_some() {
                    if let Some(input) = &mut torbox_workspace.link_input {
                        input.push_str(field);
                    }
                } else if torbox_open && torbox_workspace.page == wim::torbox_workspace::Page::Setup
                {
                    torbox_workspace.token_path_input.push_str(field);
                } else if torbox_open
                    && torbox_workspace.page == wim::torbox_workspace::Page::Search
                    && torbox_workspace.search_editing
                {
                    torbox_workspace.query.push_str(text);
                } else if settings_menu_open && settings_token_editing {
                    // long random tokens are exactly the kind of thing
                    // worth pasting rather than typing by hand.
                    settings_token_input.push_str(field);
                } else if console_open {
                    // a bracketed paste goes into the console line
                    // literally, with no auto-pairing; same claim over
                    // paste the console has over keys.
                    console.paste(
                        text,
                        &CorpusCandidates {
                            corpus: &app.corpus,
                            saved: &saved_queues,
                            eq_presets: eq_preset_names(&cfg.eq_custom_presets),
                            vars: &shellsong_vars,
                            scripts: &shellsong_scripts,
                        },
                    );
                } else if !help_open {
                    let before = app.query.clone();
                    app.paste_into_query(text);
                    if app.query != before {
                        let fired = notify_query_changed(&app, &remote_search_tx);
                        settle.notified(&app.query, fired, start.elapsed());
                    }
                }
            }

            // the mouse, answered against the map the draw above
            // recorded: `hit::act` is given the frame the user was
            // actually looking at and decides everything, and this
            // only applies the answer. a drag belongs to the bar's
            // scrubber, which is the only one there is: the keyboard
            // opens a scrub from the bar's own cursor, and a click
            // on a control moves the cursor there first.
            if let Event::Mouse(m) = &ev {
                if crossfade_open {
                    if let Some(layout) = crossfade_layout {
                        let kind = mouse_kind(m.kind);
                        if kind == hit::Kind::Down
                            && !crossfade_dragging
                            && !ui::crossfade::contains(layout.popup, m.column, m.row)
                        {
                            crossfade_open = false;
                            cfg.crossfade_enabled = crossfade_enabled;
                            config::save_or_warn(&cfg, &mut notifications);
                            continue;
                        }
                        if kind == hit::Kind::Down
                            && layout
                                .toggle
                                .is_some_and(|r| ui::crossfade::contains(r, m.column, m.row))
                        {
                            crossfade_enabled = !crossfade_enabled;
                            if !crossfade_enabled {
                                fade_in_started_at = None;
                                let _ = player.set_volume(base_volume);
                            }
                            cfg.crossfade_enabled = crossfade_enabled;
                            config::save_or_warn(&cfg, &mut notifications);
                        } else if let Some(slider) = layout.slider {
                            if let Some(seconds) = ui::crossfade::drag_seconds(
                                slider,
                                &mut crossfade_dragging,
                                kind,
                                m.column,
                                m.row,
                            ) {
                                cfg.crossfade_seconds = seconds;
                                crossfade_enabled = true;
                                cfg.crossfade_enabled = true;
                                if kind == hit::Kind::Up {
                                    crossfade_dragging = false;
                                    config::save_or_warn(&cfg, &mut notifications);
                                }
                            }
                        }
                    }
                    continue;
                }
                let dragging = scrub.is_some();
                let click = hit::Click {
                    kind: mouse_kind(m.kind),
                    col: m.column,
                    row: m.row,
                };
                // The help overlay is the one screen-covering tier with
                // more content than screen, so a notch over it scrolls
                // instead of being swallowed: "the wheel does what j/k
                // do on this surface" (docs/input-precedence.md).
                // Handled before `hit::act` so `Modal::covers_screen`
                // stays a plain swallow with no wheel exception in it.
                if help_open {
                    match click.kind {
                        hit::Kind::WheelDown => {
                            help_scroll = (help_scroll + hit::WHEEL_ROWS).min(help_scroll_max);
                        }
                        hit::Kind::WheelUp => {
                            help_scroll = help_scroll.saturating_sub(hit::WHEEL_ROWS);
                        }
                        _ => {}
                    }
                    continue;
                }
                // Toast rectangles are recorded from the exact frame
                // painted, newest first. Clicking one dismisses that
                // toast instead of forwarding the click to hidden UI.
                if click.kind == hit::Kind::Down {
                    if let Some(index) = hits.toasts.iter().position(|rect| {
                        click.col >= rect.x
                            && click.col < rect.x + rect.width
                            && click.row >= rect.y
                            && click.row < rect.y + rect.height
                    }) {
                        notifications.dismiss_visible(index);
                        continue;
                    }
                }
                let act = hit::act(&hits, click, dragging);
                // a click lands somewhere specific, so unlike a key it
                // cannot leak into a text box; what it does instead is
                // take the keyboard out of one, the way clicking away
                // from a field does anywhere else. The screen-covering
                // tiers never get here at all (`Act::Swallowed`).
                if matches!(
                    act,
                    hit::Act::Focus(_) | hit::Act::Select(..) | hit::Act::Press(..)
                ) {
                    app.editing_query = false;
                    if let Some(bv) = &mut browse_view {
                        bv.filtering = false;
                    }
                }
                match act {
                    // the help reference is read-only, so a click is as good
                    // a way out as esc; the menus that hold a selection
                    // keep swallowing it
                    hit::Act::Swallowed(hit::Modal::Help) if click.kind == hit::Kind::Down => {
                        help_open = false;
                    }
                    hit::Act::Nothing | hit::Act::Swallowed(_) => {}
                    hit::Act::OpenSubtitleMenu => {
                        subtitle_menu_open = true;
                        focus = Focus::Workspace;
                        if now_playing_is_video(&now_playing) {
                            let model_ready = cfg
                                .whisper_model_file
                                .as_deref()
                                .is_some_and(|path| std::path::Path::new(path).is_file());
                            let track = player
                                .selected_subtitle_track()
                                .ok()
                                .flatten()
                                .map(|track| track.label)
                                .unwrap_or_else(|| "no subtitle selected".into());
                            alignment_status = format!(
                                "{track} · local model {}",
                                if model_ready { "ready" } else { "missing" }
                            );
                        }
                    }
                    hit::Act::Focus(pane) => focus = pane,
                    hit::Act::Edit(which) => match which {
                        hit::TextBox::Query => {
                            focus = Focus::Sidebar;
                            app.editing_query = true;
                        }
                        hit::TextBox::BrowseFilter => {
                            focus = Focus::Workspace;
                            if let Some(bv) = &mut browse_view {
                                bv.filtering = true;
                            }
                        }
                    },
                    hit::Act::Select(which, item) => {
                        focus = which.pane();
                        match which {
                            hit::Scrollable::SidebarResults => {
                                // through the one selection primitive
                                // j/k and shellsong's up()/down() use,
                                // rather than a second clamp here.
                                app.move_selection(item as isize - app.selected() as isize);
                            }
                            hit::Scrollable::BrowseAlbums => {
                                if let Some(bv) = &mut browse_view {
                                    bv.albums_selected = item;
                                    bv.albums_focused = true;
                                }
                            }
                            hit::Scrollable::BrowseTracks => {
                                if let Some(bv) = &mut browse_view {
                                    bv.selected = item;
                                    bv.albums_focused = false;
                                    bv.clamp_selection();
                                }
                            }
                            hit::Scrollable::Queue => queue_selected = item,
                            hit::Scrollable::Suggestions => suggestions_selected = item,
                            // nothing in there to select; see the
                            // wheel arm below.
                            hit::Scrollable::Lyrics => {}
                        }
                    }
                    hit::Act::Press(field, frac) => {
                        // the cursor moves onto what was clicked and
                        // then the one activation path runs, so a
                        // click and enter on the same glyph are the
                        // same operation (`activate_transport`).
                        let at = match frac {
                            Some(frac) => ScrubAt::Fraction(frac),
                            None => ScrubAt::Position,
                        };
                        focus = Focus::BottomBar;
                        bottombar_selected = field;
                        activate_bar!(field, at);
                    }
                    // the drag redraws from the pending target and the
                    // seek stays coalesced behind it, exactly as a
                    // held arrow key does.
                    hit::Act::ScrubTo(frac) => {
                        if let Some(s) = scrub {
                            scrub = Some(s.at_fraction(frac));
                            scrub_pending = true;
                        }
                    }
                    hit::Act::ScrubCommit(frac) => {
                        if let Some(s) = scrub {
                            commit_scrub(
                                s.at_fraction(frac),
                                &player,
                                &mut notifications,
                                &mut scrub,
                                &mut scrub_pending,
                                &mut scrub_sent_at,
                            );
                        }
                    }
                    // the wheel moves the selection, not a viewport of
                    // its own: one notch is then the same operation as
                    // one `j`, `ui::scroll`'s clamp-to-selection rule
                    // keeps the selection on screen for free, and
                    // there is no second scroll offset for the
                    // keyboard to disagree with. It does not take
                    // focus; scrolling a list is not a commitment to
                    // acting on it. See docs/input-precedence.md.
                    hit::Act::Wheel(which, down) => {
                        let len = hits
                            .lists
                            .iter()
                            .find(|l| l.which == which)
                            .map_or(0, |l| l.len);
                        match which {
                            hit::Scrollable::SidebarResults => {
                                let to = hit::wheel_select(app.selected(), len, down);
                                app.move_selection(to as isize - app.selected() as isize);
                            }
                            hit::Scrollable::BrowseAlbums => {
                                if let Some(bv) = &mut browse_view {
                                    bv.albums_selected =
                                        hit::wheel_select(bv.albums_selected, len, down);
                                }
                            }
                            hit::Scrollable::BrowseTracks => {
                                // the filter sits between a row and a
                                // track index, so the notch steps
                                // through the visible rows and reads
                                // the track back off them.
                                if let Some(bv) = &mut browse_view {
                                    let visible = bv.visible_track_indices();
                                    let at =
                                        visible.iter().position(|i| *i == bv.selected).unwrap_or(0);
                                    let to = hit::wheel_select(at, visible.len(), down);
                                    if let Some(idx) = visible.get(to) {
                                        bv.selected = *idx;
                                    }
                                }
                            }
                            // same display order the queue view's own
                            // j/k walks, history reversed and all.
                            hit::Scrollable::Queue => {
                                let order =
                                    ui::queue::selectable(play_queue.entries(), play_queue.pos());
                                let at =
                                    order.iter().position(|i| *i == queue_selected).unwrap_or(0);
                                let to = hit::wheel_select(at, order.len(), down);
                                if let Some(idx) = order.get(to) {
                                    queue_selected = *idx;
                                }
                            }
                            hit::Scrollable::Suggestions => {
                                suggestions_selected =
                                    hit::wheel_select(suggestions_selected, len, down);
                            }
                            hit::Scrollable::Lyrics => {
                                lyrics.set_scroll(hit::wheel_scroll(lyrics.scroll(), len, down));
                            }
                        }
                    }
                }
                continue;
            }

            if let Event::Key(key) = ev {
                // the one unconditional quit, regardless of what
                // modal/menu is open; 'q' still works too but only
                // where nothing else claims it first (see app.rs),
                // same as every other single-letter shortcut.
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    if crossfade_open {
                        cfg.crossfade_enabled = crossfade_enabled;
                        config::save_or_warn(&cfg, &mut notifications);
                    }
                    save_playback_state(&player, &play_queue);
                    break;
                }

                if crossfade_open {
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                            crossfade_open = false;
                            crossfade_dragging = false;
                        }
                        KeyCode::Left | KeyCode::Char('h') => {
                            cfg.crossfade_seconds =
                                config::crossfade_seconds(cfg.crossfade_seconds - 0.5);
                            crossfade_enabled = true;
                        }
                        KeyCode::Right | KeyCode::Char('l') => {
                            cfg.crossfade_seconds =
                                config::crossfade_seconds(cfg.crossfade_seconds + 0.5);
                            crossfade_enabled = true;
                        }
                        KeyCode::Char(' ') => {
                            crossfade_enabled = !crossfade_enabled;
                            if !crossfade_enabled {
                                fade_in_started_at = None;
                                let _ = player.set_volume(base_volume);
                            }
                        }
                        _ => continue,
                    }
                    cfg.crossfade_enabled = crossfade_enabled;
                    config::save_or_warn(&cfg, &mut notifications);
                    continue;
                }

                if torbox_open {
                    use wim::torbox_workspace::Page;
                    // Key *category* only, everywhere and unconditionally:
                    // the character itself is typed user text (the
                    // add-link input, the search box), so it is never
                    // logged — the routing bug this trace exists for
                    // ("keys went to the invisible menu") is answered by
                    // the category, page and cursor, not the glyph.
                    #[cfg(feature = "dev-telemetry")]
                    let diag_key = match key.code {
                        KeyCode::Enter => "enter",
                        KeyCode::Esc => "esc",
                        KeyCode::Backspace => "backspace",
                        KeyCode::Up => "up",
                        KeyCode::Down => "down",
                        KeyCode::Char(_) => "char",
                        _ => "other",
                    };
                    #[cfg(feature = "dev-telemetry")]
                    wim::trace_diag!(
                        "input",
                        "key",
                        &[
                            ("key", trace::Value::Label(diag_key)),
                            ("page", trace::Value::Label(torbox_workspace.page.label())),
                            (
                                "editing",
                                trace::Value::Flag(torbox_workspace.search_editing)
                            ),
                            (
                                "selected",
                                trace::Value::Num(torbox_workspace.selected as f64)
                            ),
                            (
                                "items",
                                trace::Value::Num(torbox_workspace.item_count() as f64)
                            ),
                        ],
                    );
                    if torbox_workspace.link_input.is_some() {
                        match key.code {
                            KeyCode::Esc => torbox_workspace.link_input = None,
                            KeyCode::Backspace => {
                                if let Some(input) = &mut torbox_workspace.link_input {
                                    input.pop();
                                }
                            }
                            KeyCode::Enter => torbox_workspace.commit_add(),
                            KeyCode::Char(c) => {
                                if let Some(input) = &mut torbox_workspace.link_input {
                                    input.push(c);
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match key.code {
                        KeyCode::Char('v') if torbox_workspace.page != Page::Setup => {
                            torbox_workspace.spoilers_revealed =
                                !torbox_workspace.spoilers_revealed;
                        }
                        KeyCode::Char('V') if torbox_workspace.page != Page::Setup => {
                            cfg.watch_reveal_spoilers = !cfg.watch_reveal_spoilers;
                            torbox_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
                            config::save_or_warn(&cfg, &mut notifications);
                        }
                        KeyCode::Esc if torbox_workspace.page == Page::Setup => {
                            torbox_workspace.page = Page::Search;
                        }
                        KeyCode::Esc
                            if torbox_workspace.page == Page::Search
                                && torbox_workspace.search_editing =>
                        {
                            torbox_workspace.search_editing = false;
                        }
                        KeyCode::Esc => torbox_open = false,
                        KeyCode::Backspace if torbox_workspace.page == Page::Setup => {
                            torbox_workspace.token_path_input.pop();
                        }
                        KeyCode::Char(c) if torbox_workspace.page == Page::Setup => {
                            torbox_workspace.token_path_input.push(c);
                        }
                        KeyCode::Enter
                            if torbox_workspace.page == Page::Setup
                                && !torbox_workspace.setup_busy =>
                        {
                            torbox_workspace.commit_setup();
                        }
                        KeyCode::Char(c)
                            if torbox_workspace.page == Page::Search
                                && torbox_workspace.search_editing =>
                        {
                            torbox_workspace.query.push(c);
                        }
                        KeyCode::Backspace
                            if torbox_workspace.page == Page::Search
                                && torbox_workspace.search_editing =>
                        {
                            torbox_workspace.query.pop();
                        }
                        KeyCode::Enter
                            if torbox_workspace.page == Page::Search
                                && torbox_workspace.search_editing =>
                        {
                            torbox_workspace.search();
                        }
                        KeyCode::Char('/') if torbox_workspace.page == Page::Search => {
                            torbox_workspace.begin_search_edit();
                        }
                        KeyCode::Char('c') => {
                            torbox_workspace.begin_setup(cfg.torbox_token_file.as_deref());
                        }
                        KeyCode::Char('s') if torbox_workspace.page != Page::Search => {
                            torbox_workspace.begin_search_edit();
                        }
                        KeyCode::Up | KeyCode::Char('k') => torbox_workspace.move_selection(-1),
                        KeyCode::Down | KeyCode::Char('j') => torbox_workspace.move_selection(1),
                        KeyCode::Char('b') if torbox_workspace.page == Page::Search => {
                            torbox_workspace.load_account(torbox_workspace.service)
                        }
                        KeyCode::Char('1') => {
                            torbox_workspace.load_account(wim::torbox::Service::Torrent)
                        }
                        KeyCode::Char('2') => {
                            torbox_workspace.load_account(wim::torbox::Service::Usenet)
                        }
                        KeyCode::Char('3') => {
                            torbox_workspace.load_account(wim::torbox::Service::WebDownload)
                        }
                        KeyCode::Char('r') if torbox_workspace.page == Page::Account => {
                            torbox_workspace.load_account(torbox_workspace.service);
                        }
                        KeyCode::Char('n') if torbox_workspace.page == Page::Account => {
                            torbox_workspace.load_more_account();
                        }
                        KeyCode::Char('+') if torbox_workspace.page == Page::Account => {
                            torbox_workspace.begin_add();
                        }
                        KeyCode::Char('d') if torbox_workspace.page == Page::Account => {
                            torbox_workspace.control_selected("delete");
                        }
                        KeyCode::Char('p') if torbox_workspace.page == Page::Account => {
                            let op = torbox_workspace
                                .account
                                .get(torbox_workspace.selected)
                                .and_then(|item| match item.service {
                                    wim::torbox::Service::Torrent => {
                                        if item.status.to_ascii_lowercase().contains("paused") {
                                            Some("resume")
                                        } else {
                                            None
                                        }
                                    }
                                    wim::torbox::Service::Usenet => Some(
                                        if item.status.to_ascii_lowercase().contains("paused") {
                                            "resume"
                                        } else {
                                            "pause"
                                        },
                                    ),
                                    wim::torbox::Service::WebDownload => None,
                                });
                            if let Some(op) = op {
                                torbox_workspace.control_selected(op);
                            } else {
                                torbox_workspace.message =
                                    Some("this service only supports resume or delete here".into());
                            }
                        }
                        KeyCode::Char('R')
                            if torbox_workspace.page == Page::Account
                                && torbox_workspace.service == wim::torbox::Service::Torrent =>
                        {
                            torbox_workspace.control_selected("reannounce");
                        }
                        KeyCode::Backspace if torbox_workspace.page == Page::Files => {
                            if torbox_workspace.episode_show.is_some() {
                                torbox_workspace.page = Page::Sources;
                                torbox_workspace.selected = 0;
                            } else {
                                torbox_workspace.page = Page::Account;
                                torbox_workspace.selected = 0;
                            }
                        }
                        KeyCode::Backspace if torbox_workspace.page == Page::Sources => {
                            torbox_workspace.page = Page::Episodes;
                            torbox_workspace.selected = 0;
                        }
                        KeyCode::Backspace if torbox_workspace.page == Page::Episodes => {
                            torbox_workspace.page = Page::Search;
                            torbox_workspace.selected = 0;
                        }
                        KeyCode::Enter if torbox_workspace.page == Page::Files => {
                            if let Some(item) = torbox_workspace.selected_playable() {
                                #[cfg(feature = "dev-telemetry")]
                                if let crate::search::SearchItem::TorBoxFile {
                                    service,
                                    video,
                                    ..
                                } = &item
                                {
                                    // service and whether it is a video,
                                    // never the account's item/file ids:
                                    // those name the user's library.
                                    wim::trace_diag!(
                                        "torbox",
                                        "play-dispatch",
                                        &[
                                            ("service", trace::Value::Label(service.as_str())),
                                            ("video", trace::Value::Flag(*video)),
                                        ],
                                    );
                                }
                                let mut surf = wim_surface!();
                                let mut core = core_ctx!();
                                dispatch_action(app::Action::Play(item), &mut core, &mut surf);
                                torbox_open = false;
                            }
                        }
                        KeyCode::Char('q') if torbox_workspace.page == Page::Files => {
                            if let Some(item) = torbox_workspace.selected_playable() {
                                #[cfg(feature = "dev-telemetry")]
                                if let crate::search::SearchItem::TorBoxFile {
                                    service,
                                    video,
                                    ..
                                } = &item
                                {
                                    wim::trace_diag!(
                                        "torbox",
                                        "queue-dispatch",
                                        &[
                                            ("service", trace::Value::Label(service.as_str())),
                                            ("video", trace::Value::Flag(*video)),
                                        ],
                                    );
                                }
                                let mut surf = wim_surface!();
                                let mut core = core_ctx!();
                                dispatch_action(app::Action::Queued(item), &mut core, &mut surf);
                            }
                        }
                        KeyCode::Enter if torbox_workspace.page == Page::Account => {
                            torbox_workspace.open_account_item();
                        }
                        KeyCode::Enter if torbox_workspace.page == Page::Search => {
                            torbox_workspace.open_hit();
                        }
                        KeyCode::Enter if torbox_workspace.page == Page::Episodes => {
                            torbox_workspace.open_episode();
                        }
                        KeyCode::Enter if torbox_workspace.page == Page::Sources => {
                            torbox_workspace.open_source();
                        }
                        _ => {}
                    }
                    continue;
                }

                if watch_open {
                    use wim::watch_workspace::Page;
                    if watch_workspace.confirm_torrent_add {
                        match key.code {
                            KeyCode::Char('y') | KeyCode::Char('Y') => {
                                let client = wim::torbox::Client::from_config(&cfg).map_err(|_| {
                                    "configure torbox_token_file before adding a torrent".to_owned()
                                });
                                watch_workspace.confirm_torrent_add(client);
                            }
                            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                watch_workspace.cancel_torrent_add();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match key.code {
                        KeyCode::Esc
                            if watch_workspace.page == Page::Search
                                && watch_workspace.search_editing =>
                        {
                            watch_workspace.search_editing = false;
                        }
                        KeyCode::Esc => watch_open = false,
                        KeyCode::Char(c)
                            if watch_workspace.page == Page::Search
                                && watch_workspace.search_editing =>
                        {
                            watch_workspace.query.push(c);
                        }
                        KeyCode::Backspace
                            if watch_workspace.page == Page::Search
                                && watch_workspace.search_editing =>
                        {
                            watch_workspace.query.pop();
                        }
                        KeyCode::Char('/') if watch_workspace.page == Page::Search => {
                            watch_workspace.search_editing = true;
                        }
                        KeyCode::Char('r') if watch_workspace.page != Page::Search => {
                            watch_workspace.spoilers_revealed = !watch_workspace.spoilers_revealed;
                        }
                        KeyCode::Char('R') if watch_workspace.page != Page::Search => {
                            cfg.watch_reveal_spoilers = !cfg.watch_reveal_spoilers;
                            watch_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
                            config::save_or_warn(&cfg, &mut notifications);
                            watch_workspace.message = Some(if cfg.watch_reveal_spoilers {
                                "episode spoilers will be shown by default".into()
                            } else {
                                "episode spoilers are hidden by default".into()
                            });
                        }
                        KeyCode::Char('[') if watch_workspace.page == Page::Episodes => {
                            watch_workspace.move_season(-1)
                        }
                        KeyCode::Char(']') if watch_workspace.page == Page::Episodes => {
                            watch_workspace.move_season(1)
                        }
                        KeyCode::Up | KeyCode::Char('k') if !watch_workspace.search_editing => {
                            watch_workspace.move_selection(-1)
                        }
                        KeyCode::Down | KeyCode::Char('j') if !watch_workspace.search_editing => {
                            watch_workspace.move_selection(1)
                        }
                        KeyCode::Enter
                            if watch_workspace.page == Page::Search
                                && watch_workspace.search_editing =>
                        {
                            watch_workspace.search()
                        }
                        KeyCode::Enter if watch_workspace.page == Page::Search => {
                            watch_workspace.open_selected()
                        }
                        KeyCode::Enter
                            if watch_workspace.page == Page::Detail
                                && watch_workspace.detail.as_ref().is_some_and(|item| {
                                    item.kind == wim::media::MediaKind::Series
                                }) =>
                        {
                            watch_workspace.enter_episodes()
                        }
                        KeyCode::Enter
                            if matches!(watch_workspace.page, Page::Detail | Page::Episodes) =>
                        {
                            watch_workspace.load_selected_sources()
                        }
                        KeyCode::Enter if watch_workspace.page == Page::Sources => {
                            if !watch_proxy_ready {
                                watch_workspace.message = Some(
                                    "secure media relay is unavailable; source playback is disabled".into(),
                                );
                            } else if let Some(prepared) = watch_workspace.prepared_source.take() {
                                let item = prepared.into_search_item();
                                let mut surf = wim_surface!();
                                let mut core = core_ctx!();
                                dispatch_action(app::Action::Play(item), &mut core, &mut surf);
                                watch_open = false;
                            } else {
                                watch_workspace.prepare_selected_source();
                            }
                        }
                        KeyCode::Char('a') if watch_workspace.page == Page::Sources => {
                            watch_workspace.arm_torrent_add();
                        }
                        KeyCode::Backspace if watch_workspace.page == Page::Detail => {
                            watch_workspace.enter_search()
                        }
                        KeyCode::Backspace if watch_workspace.page == Page::Episodes => {
                            watch_workspace.page = Page::Detail;
                            watch_workspace.selected = 0;
                        }
                        KeyCode::Backspace if watch_workspace.page == Page::Sources => {
                            watch_workspace.page = if watch_workspace
                                .detail
                                .as_ref()
                                .is_some_and(|item| item.kind == wim::media::MediaKind::Series)
                            {
                                Page::Episodes
                            } else {
                                Page::Detail
                            };
                            watch_workspace.selected = 0;
                        }
                        KeyCode::Char('s') if watch_workspace.page != Page::Search => {
                            watch_workspace.enter_search()
                        }
                        _ => {}
                    }
                    continue;
                }

                if onboarding.is_none() && key.code == KeyCode::Char('W') {
                    watch_open = true;
                    watch_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
                    torbox_workspace.spoilers_revealed = cfg.watch_reveal_spoilers;
                    if !watch_workspace.is_configured() && !watch_workspace.loading {
                        match std::env::var("WIM_STREMIO_ADDON_URL") {
                            Ok(url) if !url.trim().is_empty() => watch_workspace.configure(url),
                            _ => watch_workspace.message = Some("set WIM_STREMIO_ADDON_URL to an add-on HTTPS URL; no provider is enabled by default".into()),
                        }
                    } else if watch_workspace.page == wim::watch_workspace::Page::Search {
                        watch_workspace.search_editing = true;
                    }
                    continue;
                }

                if onboarding.is_none() && key.code == KeyCode::Char('T') {
                    torbox_open = true;
                    if !torbox_workspace.is_configured() {
                        torbox_workspace.begin_setup(cfg.torbox_token_file.as_deref());
                    } else if torbox_workspace.page == wim::torbox_workspace::Page::Search {
                        torbox_workspace.begin_search_edit();
                    }
                    continue;
                }

                if let Some(ob) = &mut onboarding {
                    match ob.step {
                        Step::Welcome | Step::Controls => ob.advance(),
                        Step::Navidrome => match key.code {
                            KeyCode::Esc => ob.advance(),
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                ob.login.current_mut().push(c)
                            }
                            KeyCode::Backspace => {
                                if ob.login.current_mut().is_empty() {
                                    ob.login.prev_field();
                                } else {
                                    ob.login.current_mut().pop();
                                }
                            }
                            KeyCode::Up => ob.login.prev_field(),
                            KeyCode::Down => ob.login.next_field_clamped(),
                            KeyCode::Tab => ob.login.next_field(),
                            KeyCode::Enter if !ob.login.is_last_field() => ob.login.next_field(),
                            KeyCode::Enter if pending_connect.is_none() => {
                                let nav = navidrome_config_from_form(&ob.login);
                                ob.login_message = "connecting… (esc to skip)".into();
                                pending_connect = Some(PendingConnect {
                                    rx: wim::catalog::spawn_navidrome_index(nav.clone()),
                                    nav,
                                    kind: ConnectKind::Onboarding,
                                });
                            }
                            KeyCode::Enter => {
                                ob.login_message = "still connecting…".into();
                            }
                            _ => {}
                        },
                        Step::TorBox => match key.code {
                            KeyCode::Esc => {
                                torbox_workspace.cancel_setup();
                                ob.advance();
                            }
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                ob.torbox_token_file_input.push(c)
                            }
                            KeyCode::Backspace => {
                                ob.torbox_token_file_input.pop();
                            }
                            KeyCode::Enter if !torbox_workspace.setup_busy => {
                                let path = ob.torbox_token_file_input.trim().to_owned();
                                if path.is_empty() {
                                    ob.advance();
                                } else {
                                    ob.torbox_message =
                                        "checking the token file and connection…".into();
                                    torbox_workspace.token_path_input = path;
                                    torbox_workspace.commit_setup();
                                }
                            }
                            _ => {}
                        },
                        Step::ListenBrainz => match key.code {
                            KeyCode::Esc => ob.advance(),
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                ob.listenbrainz_token_input.push(c)
                            }
                            KeyCode::Backspace => {
                                ob.listenbrainz_token_input.pop();
                            }
                            KeyCode::Enter => {
                                let token = ob.listenbrainz_token_input.trim().to_string();
                                if !token.is_empty() {
                                    cfg.listenbrainz_user_token = Some(token);
                                    config::save_or_warn(&cfg, &mut notifications);
                                    notifications
                                        .push(Severity::Info, "listenbrainz scrobbling enabled");
                                }
                                ob.advance();
                            }
                            _ => {}
                        },
                        Step::Lyrics => match key.code {
                            KeyCode::Esc => ob.advance(),
                            KeyCode::F(1..=6) => {
                                let provider = match key.code {
                                    KeyCode::F(1) => "local",
                                    KeyCode::F(2) => "opensubsonic",
                                    KeyCode::F(3) => "lrclib",
                                    KeyCode::F(4) => "karalyr",
                                    KeyCode::F(5) => "musixmatch",
                                    _ => "lyrics-ovh",
                                };
                                if let Some(index) = ob
                                    .lyrics_providers
                                    .iter()
                                    .position(|selected| selected == provider)
                                {
                                    ob.lyrics_providers.remove(index);
                                } else {
                                    ob.lyrics_providers.push(provider.to_owned());
                                }
                            }
                            KeyCode::Backspace => {
                                ob.musixmatch_key_file_input.pop();
                            }
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                ob.musixmatch_key_file_input.push(c)
                            }
                            KeyCode::Enter => {
                                cfg.lyrics.providers = ob.lyrics_providers.clone();
                                let key_file = ob.musixmatch_key_file_input.trim();
                                if !key_file.is_empty() {
                                    cfg.lyrics
                                        .api_key_files
                                        .insert("musixmatch".into(), key_file.to_owned());
                                }
                                config::save_or_warn(&cfg, &mut notifications);
                                lyrics_client = lyrics::Client::with_providers(
                                    cfg.lyrics.providers.clone(),
                                    cfg.resolve_lyrics_api_keys(),
                                );
                                ob.advance();
                            }
                            _ => {}
                        },
                        Step::LibraryPaths => match key.code {
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                ob.path_input.push(c)
                            }
                            KeyCode::Backspace => {
                                ob.path_input.pop();
                            }
                            KeyCode::Enter if !ob.path_input.trim().is_empty() => {
                                ob.library_paths.push(ob.path_input.trim().to_string());
                                ob.path_input.clear();
                            }
                            KeyCode::Enter | KeyCode::Esc => {
                                cfg.library_paths = ob.library_paths.clone();
                                config::save_or_warn(&cfg, &mut notifications);
                                // the same three steps `Op::Rescan`
                                // takes, and for the same reasons: the
                                // scan runs on a thread (this used to
                                // scan inline and freeze the first-run
                                // ui with no feedback), the receiver is
                                // replaced so the startup scan's
                                // in-flight batches cannot land in the
                                // new corpus and list every track
                                // twice, and only the *local* half is
                                // dropped, or the navidrome catalog the
                                // previous step just indexed goes with
                                // it until the next 45s sync.
                                scan_report =
                                    library::restart_scan(cfg.library_paths.clone(), &mut scan_rx);
                                app.corpus.drop_local();
                                app.scanning_library = true;
                                app.resync_results();
                                ob.advance();
                            }
                            _ => {}
                        },
                        Step::Done => onboarding = None,
                    }
                    continue;
                }

                if let Some(nm) = &mut nav_manager {
                    match &mut nm.step {
                        NavManagerStep::List => {
                            let entry_count = cfg.navidrome_servers.len() + 1; // +1 for "add new"
                                                                               // any key other than a second 'd' cancels
                                                                               // a pending removal, including moving off
                                                                               // the row it was armed on.
                            if key.code != KeyCode::Char('d') {
                                nm.pending_delete = None;
                            }
                            match key.code {
                                KeyCode::Esc => nav_manager = None,
                                KeyCode::Char('j') | KeyCode::Down => {
                                    nm.selected = (nm.selected + 1).min(entry_count - 1);
                                }
                                KeyCode::Char('k') | KeyCode::Up => {
                                    nm.selected = nm.selected.saturating_sub(1);
                                }
                                KeyCode::Char('d') if nm.selected < cfg.navidrome_servers.len() => {
                                    // first press arms, second on the
                                    // same row commits; this rewrites
                                    // config.toml and can't be undone.
                                    if nm.pending_delete == Some(nm.selected) {
                                        edit_servers(&mut cfg, &servers_tx, |s| {
                                            s.remove(nm.selected);
                                        });
                                        nm.forget_status_at(nm.selected);
                                        // a sync pass in flight for the
                                        // deleted profile is now
                                        // discarded rather than
                                        // delivered, so it no longer
                                        // clears this flag on the way
                                        // past; without this, deleting
                                        // the only profile mid-pass
                                        // leaves the sidebar on
                                        // "connecting to navidrome..."
                                        // forever.
                                        app.syncing_servers = !cfg.navidrome_servers.is_empty();
                                        config::save_or_warn(&cfg, &mut notifications);
                                        nm.selected = nm.selected.min(cfg.navidrome_servers.len());
                                        nm.pending_delete = None;
                                        nm.message = "profile removed (already-indexed items stay until restart)".to_string();
                                    } else {
                                        nm.pending_delete = Some(nm.selected);
                                        nm.message = format!(
                                            "press d again to remove {}",
                                            cfg.navidrome_servers[nm.selected].url
                                        );
                                    }
                                }
                                KeyCode::Enter if nm.selected == cfg.navidrome_servers.len() => {
                                    nm.step = NavManagerStep::Add(LoginForm::new());
                                }
                                KeyCode::Enter if pending_connect.is_none() => {
                                    let nav = cfg.navidrome_servers[nm.selected].clone();
                                    nm.message = "connecting…".into();
                                    pending_connect = Some(PendingConnect {
                                        rx: wim::catalog::spawn_navidrome_index(nav.clone()),
                                        nav,
                                        kind: ConnectKind::NavReconnect,
                                    });
                                }
                                KeyCode::Enter => {
                                    nm.message = "still connecting…".into();
                                }
                                _ => {}
                            }
                        }
                        NavManagerStep::Add(form) => match key.code {
                            KeyCode::Esc => {
                                nm.step = NavManagerStep::List;
                                nm.message.clear();
                            }
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                form.current_mut().push(c)
                            }
                            KeyCode::Backspace => {
                                if form.current_mut().is_empty() {
                                    form.prev_field();
                                } else {
                                    form.current_mut().pop();
                                }
                            }
                            KeyCode::Up => form.prev_field(),
                            KeyCode::Down => form.next_field_clamped(),
                            KeyCode::Tab => form.next_field(),
                            KeyCode::Enter if !form.is_last_field() => form.next_field(),
                            KeyCode::Enter if pending_connect.is_none() => {
                                let nav = navidrome_config_from_form(form);
                                nm.message = "connecting… (esc to go back)".into();
                                pending_connect = Some(PendingConnect {
                                    rx: wim::catalog::spawn_navidrome_index(nav.clone()),
                                    nav,
                                    kind: ConnectKind::NavAdd,
                                });
                            }
                            KeyCode::Enter => {
                                nm.message = "still connecting…".into();
                            }
                            _ => {}
                        },
                    }
                    continue;
                }

                if help_open {
                    if key.code == KeyCode::Esc || key.code == keymap.get(KeyAction::OpenHelp) {
                        help_open = false;
                    } else {
                        // j/k here for the same reason they scroll the
                        // lyrics pane: the surface has a content offset
                        // rather than a selection. Clamped to the
                        // layout the last frame actually produced.
                        match key.code {
                            KeyCode::Char('j') | KeyCode::Down => {
                                help_scroll = (help_scroll + 1).min(help_scroll_max);
                            }
                            KeyCode::Char('k') | KeyCode::Up => {
                                help_scroll = help_scroll.saturating_sub(1);
                            }
                            KeyCode::Char('G') | KeyCode::End => help_scroll = help_scroll_max,
                            KeyCode::Char('g') | KeyCode::Home => help_scroll = 0,
                            _ => {}
                        }
                    }
                    continue;
                }

                // the console claims every key while it is open, at
                // the same tier the query box below does and for
                // exactly the same reason: a text input that lets keys
                // past it is how '?'/'t'/'u' ended up firing commands
                // instead of landing in the box, twice. Above
                // `editing_query` rather than below it only because
                // the two can never both be open (':' can't be pressed
                // while the query box has the keyboard).
                if console_open {
                    let cand = CorpusCandidates {
                        corpus: &app.corpus,
                        saved: &saved_queues,
                        eq_presets: eq_preset_names(&cfg.eq_custom_presets),
                        vars: &shellsong_vars,
                        scripts: &shellsong_scripts,
                    };
                    // the whole `KeyEvent`, not just `key.code`: the
                    // console reads ctrl for its accept key, which no
                    // other tier in this file needs.
                    match console.handle_key(key, &cand) {
                        ConsoleAction::None => {}
                        ConsoleAction::Close => console_open = false,
                        // a submitted line is held and stepped from the
                        // loop body, not run here: a command that
                        // searches cannot finish in one pass.
                        ConsoleAction::Run(program) => {
                            // Lines submitted before the player is ready (or
                            // while another is running) wait their turn
                            // rather than replacing it.
                            if shellsong_program.is_some()
                                || !player_initialized
                                || !typed_programs.is_empty()
                            {
                                typed_programs.push_back(program);
                            } else {
                                shellsong_program = Some(program);
                            }
                        }
                    }
                    continue;
                }

                // the tier order below is also `hit::TIERS`, which
                // is how a mouse click decides which surface owns a
                // cell; adding a tier here means adding it there too
                // (see docs/input-precedence.md).
                // every block below intercepts specific keys and
                // unconditionally `continue`s even on a non-match
                // (browse_view/lyrics/the subtitle+settings menus
                // especially), so this has to be the very next check
                // after the modal-overlay ones above, not somewhere
                // later where new handlers keep getting inserted
                // ahead of it (which is exactly how 't'/'u' ended up
                // leaking into a query being typed instead of landing
                // in the text box): editing a query claims every key,
                // full stop, before anything else gets a chance at it.
                if app.editing_query {
                    let before = app.query.clone();
                    let action = app.handle_key(key.code, &keymap);
                    if app.query != before {
                        let fired = notify_query_changed(&app, &remote_search_tx);
                        settle.notified(&app.query, fired, start.elapsed());
                    }
                    // enter while typing commits the selection, so the
                    // action has to run through the same dispatch the
                    // normal path uses; throwing it away here is what
                    // made the first enter after a search do nothing
                    // but close the text box.
                    let mut surf = wim_surface!();
                    let mut core = core_ctx!();
                    let dispatch = dispatch_action(action, &mut core, &mut surf);

                    if dispatch == Dispatch::Quit {
                        break;
                    }
                    continue;
                }

                // after the query box, never before: `?` is an
                // ordinary character to type into a search, and
                // claiming it up here meant it could never reach the
                // text box at all.
                if key.code == keymap.get(KeyAction::OpenHelp) {
                    help_open = true;
                    // always opens at the top, so '?' twice is the same
                    // screen both times.
                    help_scroll = 0;
                    continue;
                }

                // same reasoning, same tier: ':' is an ordinary
                // character to type into a search. Hardcoded rather
                // than remappable, and listed in
                // `keymap::reserved_key_purpose` so no action can be
                // bound onto it and then silently shadowed by this.
                if key.code == shellsong::OPEN_KEY {
                    console_open = true;
                    // one disk read per open, so completion itself
                    // never touches it.
                    saved_queues = queues::list();
                    shellsong_scripts = shellsong_host::script_names();
                    continue;
                }

                // same reasoning, same tier: typing into the artist
                // profile's own song filter has to claim every key
                // too, or it's the exact same leak all over again for
                // a second text box.
                if let Some(bv) = &mut browse_view {
                    if bv.filtering {
                        match key.code {
                            KeyCode::Char(c) => {
                                bv.filter_query.push(c);
                                bv.clamp_selection();
                            }
                            KeyCode::Backspace => {
                                bv.filter_query.pop();
                                bv.clamp_selection();
                            }
                            KeyCode::Esc | KeyCode::Enter => bv.filtering = false,
                            _ => {}
                        }
                        continue;
                    }
                }

                if subtitle_menu_open {
                    if key.code == KeyCode::Esc
                        || key.code == keymap.get(KeyAction::OpenSubtitleMenu)
                    {
                        subtitle_menu_open = false;
                        config::save_or_warn(&cfg, &mut notifications);
                        continue;
                    }
                    if key.code == KeyCode::Char('n') {
                        match player.cycle_subtitle_track() {
                            Ok(Some(note)) => notifications.push(Severity::Info, note),
                            Ok(None) => notifications
                                .push(Severity::Alert, "no subtitle tracks in this video"),
                            Err(error) => notifications
                                .push(Severity::Error, format!("subtitle track: {error}")),
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('d') {
                        if let Some((preview, restore_sid)) = alignment_preview.take() {
                            if alignment_preview_loaded {
                                let _ = player.select_subtitle_id(restore_sid);
                            }
                            subtitle_align::discard_preview(&preview);
                            alignment_preview_loaded = false;
                            alignment_status = "alignment suggestion rejected".into();
                            alignment_restore_sid = None;
                        } else {
                            alignment_status = "no alignment suggestion to reject".into();
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('x') {
                        match player.toggle_subtitle_visibility() {
                            Ok(true) => notifications.push(Severity::Info, "subtitles visible"),
                            Ok(false) => notifications.push(Severity::Info, "subtitles hidden"),
                            Err(error) => notifications
                                .push(Severity::Error, format!("subtitle visibility: {error}")),
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('a') {
                        if alignment_worker.is_some() || alignment_preview.is_some() {
                            alignment_status =
                                "finish or cancel the current alignment first".into();
                            continue;
                        }
                        let Some(model) = cfg.whisper_model_file.as_deref() else {
                            alignment_status = "set whisper_model_file to enable local ASR".into();
                            continue;
                        };
                        let Some(SearchItem::LocalVideo { path, .. }) = now_playing.as_ref() else {
                            alignment_status = "alignment currently requires a local video".into();
                            continue;
                        };
                        let track = match player.selected_subtitle_track() {
                            Ok(Some(track)) => track,
                            Ok(None) => {
                                alignment_status = "select a text subtitle track first".into();
                                continue;
                            }
                            Err(_) => {
                                alignment_status = "could not inspect mpv subtitle tracks".into();
                                continue;
                            }
                        };
                        let subtitle = if let Some(external) = track.external_path {
                            match external.canonicalize() {
                                Ok(path) if path.is_file() => SubtitleInput::External(path),
                                _ => {
                                    alignment_status =
                                        "selected external subtitle file is unavailable".into();
                                    continue;
                                }
                            }
                        } else if let Some(stream) = track.ff_index {
                            SubtitleInput::Embedded { stream }
                        } else {
                            alignment_status = "selected subtitle track cannot be extracted".into();
                            continue;
                        };
                        let audio_stream = match player.selected_audio_ff_index() {
                            Ok(Some(stream)) => stream,
                            _ => {
                                alignment_status =
                                    "could not identify the selected audio track".into();
                                continue;
                            }
                        };
                        let Some(duration_secs) = playback.duration_secs else {
                            alignment_status = "video duration is not available yet".into();
                            continue;
                        };
                        let Some(cache_dir) = dirs::cache_dir() else {
                            alignment_status = "could not find a cache directory".into();
                            continue;
                        };
                        let video = match path.canonicalize() {
                            Ok(path) => path,
                            Err(_) => {
                                alignment_status = "could not resolve local video path".into();
                                continue;
                            }
                        };
                        alignment_for = alignment_item_key(now_playing.as_ref());
                        alignment_restore_sid = Some(track.id);
                        alignment_audio_stream = Some(audio_stream);
                        alignment_status = "starting local Whisper alignment…".into();
                        let request = AlignmentRequest {
                            video,
                            audio_stream,
                            subtitle,
                            model: std::path::PathBuf::from(model),
                            duration_secs,
                            cache_dir,
                            language: cfg.subtitle_language.clone(),
                        };
                        match subtitle_align::Worker::start(request) {
                            Ok(worker) => alignment_worker = Some(worker),
                            Err(error) => {
                                alignment_for = None;
                                alignment_restore_sid = None;
                                alignment_audio_stream = None;
                                alignment_status = error;
                            }
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('c') {
                        if let Some(worker) = &alignment_worker {
                            worker.cancel();
                            alignment_status = "cancelling alignment…".into();
                        } else if let Some((preview, restore_sid)) = alignment_preview.take() {
                            if alignment_preview_loaded {
                                let _ = player.select_subtitle_id(restore_sid);
                            }
                            subtitle_align::discard_preview(&preview);
                            alignment_preview_loaded = false;
                            alignment_status = "alignment preview cancelled".into();
                            alignment_restore_sid = None;
                        } else {
                            alignment_status = "no active alignment to cancel".into();
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('p') {
                        if alignment_for != alignment_item_key(now_playing.as_ref()) {
                            if let Some((preview, restore_sid)) = alignment_preview.take() {
                                if alignment_preview_loaded {
                                    let _ = player.select_subtitle_id(restore_sid);
                                }
                                subtitle_align::discard_preview(&preview);
                            }
                            alignment_preview_loaded = false;
                            alignment_status = "video changed; run alignment again".into();
                            continue;
                        }
                        if let Some((preview, _)) = alignment_preview.as_ref() {
                            let still_matches =
                                player.selected_audio_ff_index().ok().flatten()
                                    == alignment_audio_stream
                                    && player.selected_subtitle_track().ok().flatten().is_some_and(
                                        |track| Some(track.id) == alignment_restore_sid,
                                    );
                            if !still_matches {
                                alignment_status =
                                    "selected track changed; run alignment again".into();
                                continue;
                            }
                            match player.sub_add(&preview.path.to_string_lossy()) {
                                Ok(()) => {
                                    alignment_preview_loaded = true;
                                    alignment_status =
                                        "preview loaded · y accept · d reject".into();
                                }
                                Err(_) => {
                                    alignment_status = "mpv could not load alignment preview".into()
                                }
                            }
                        } else {
                            alignment_status = "no alignment preview is ready".into();
                        }
                        continue;
                    }
                    if key.code == KeyCode::Char('y') {
                        if !alignment_preview_loaded {
                            alignment_status = "load the preview with p before accepting it".into();
                            continue;
                        }
                        if alignment_for != alignment_item_key(now_playing.as_ref()) {
                            if let Some((preview, restore_sid)) = alignment_preview.take() {
                                let _ = player.select_subtitle_id(restore_sid);
                                subtitle_align::discard_preview(&preview);
                            }
                            alignment_preview_loaded = false;
                            alignment_restore_sid = None;
                            alignment_audio_stream = None;
                            alignment_for = None;
                            alignment_status = "video changed; run alignment again".into();
                            continue;
                        }
                        if let Some((preview, _)) = alignment_preview.take() {
                            let selected_is_source_or_preview =
                                player.selected_subtitle_track().ok().flatten().is_some_and(
                                    |track| {
                                        Some(track.id) == alignment_restore_sid
                                            || track.external_path.as_deref()
                                                == Some(preview.path.as_path())
                                    },
                                );
                            if player.selected_audio_ff_index().ok().flatten()
                                != alignment_audio_stream
                                || !selected_is_source_or_preview
                            {
                                if alignment_preview_loaded {
                                    if let Some(sid) = alignment_restore_sid {
                                        let _ = player.select_subtitle_id(sid);
                                    }
                                }
                                subtitle_align::discard_preview(&preview);
                                alignment_preview_loaded = false;
                                alignment_restore_sid = None;
                                alignment_audio_stream = None;
                                alignment_status =
                                    "selected track changed; run alignment again".into();
                                continue;
                            }
                            match subtitle_align::accept_preview(&preview) {
                                Ok(path) => match player.sub_add(&path.to_string_lossy()) {
                                    Ok(()) => {
                                        alignment_status = "aligned subtitle accepted".into();
                                        subtitle_align::discard_preview(&preview);
                                        alignment_preview_loaded = false;
                                        alignment_restore_sid = None;
                                        alignment_audio_stream = None;
                                    }
                                    Err(_) => {
                                        alignment_status =
                                            "saved aligned subtitle, but mpv could not load it"
                                                .into();
                                        subtitle_align::discard_preview(&preview);
                                        alignment_preview_loaded = false;
                                        alignment_restore_sid = None;
                                        alignment_audio_stream = None;
                                    }
                                },
                                Err(error) => {
                                    alignment_status = error;
                                    subtitle_align::discard_preview(&preview);
                                    alignment_preview_loaded = false;
                                    alignment_restore_sid = None;
                                    alignment_audio_stream = None;
                                }
                            }
                        } else {
                            alignment_status =
                                "run alignment and preview it before accepting".into();
                        }
                        continue;
                    }
                    match key.code {
                        KeyCode::Char('j') | KeyCode::Down => {
                            subtitle_menu_selected =
                                (subtitle_menu_selected + 1) % ui::subtitle_menu::FIELD_COUNT;
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            subtitle_menu_selected =
                                (subtitle_menu_selected + ui::subtitle_menu::FIELD_COUNT - 1)
                                    % ui::subtitle_menu::FIELD_COUNT;
                        }
                        KeyCode::Char('h') | KeyCode::Left => {
                            adjust_subtitle_field(&mut cfg.subtitles, subtitle_menu_selected, -1.0);
                            player.set_subtitle_style(&cfg.subtitles);
                            subtitle_delay = cfg.subtitles.delay_secs;
                        }
                        KeyCode::Char('l') | KeyCode::Right => {
                            adjust_subtitle_field(&mut cfg.subtitles, subtitle_menu_selected, 1.0);
                            player.set_subtitle_style(&cfg.subtitles);
                            subtitle_delay = cfg.subtitles.delay_secs;
                        }
                        _ => {}
                    }
                    continue;
                }
                if key.code == keymap.get(KeyAction::OpenSubtitleMenu) {
                    subtitle_menu_open = true;
                    if now_playing_is_video(&now_playing) {
                        let model_ready = cfg
                            .whisper_model_file
                            .as_deref()
                            .is_some_and(|path| std::path::Path::new(path).is_file());
                        let track = player
                            .selected_subtitle_track()
                            .ok()
                            .flatten()
                            .map(|track| track.label)
                            .unwrap_or_else(|| "no subtitle selected".into());
                        alignment_status = format!(
                            "{track} · local model {}",
                            if model_ready { "ready" } else { "missing" }
                        );
                    }
                    continue;
                }

                if settings_menu_open {
                    // the token field's own text-entry sub-mode takes
                    // every key while active, same "claim everything"
                    // priority as editing_query/the filter box above;
                    // esc here only cancels the edit, not the whole menu.
                    if settings_token_editing {
                        match key.code {
                            KeyCode::Char(c)
                                if !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                            {
                                settings_token_input.push(c)
                            }
                            KeyCode::Backspace => {
                                settings_token_input.pop();
                            }
                            KeyCode::Esc => {
                                settings_token_editing = false;
                                settings_token_input.clear();
                            }
                            KeyCode::Enter => {
                                let token = settings_token_input.trim().to_string();
                                cfg.listenbrainz_user_token =
                                    if token.is_empty() { None } else { Some(token) };
                                config::save_or_warn(&cfg, &mut notifications);
                                settings_token_editing = false;
                                settings_token_input.clear();
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // named, not numbered: the arms below used to
                    // match on the index, so inserting a row moved
                    // every adjuster under it onto the wrong setting.
                    let settings_field = || ui::settings_menu::field_at(settings_menu_selected);
                    if settings_rebuild_pending
                        && !(key.code == KeyCode::Enter
                            && settings_field() == SettingsField::RebuildDownloads)
                    {
                        settings_rebuild_pending = false;
                    }
                    if key.code == KeyCode::Esc
                        || key.code == keymap.get(KeyAction::OpenSettingsMenu)
                    {
                        settings_rebuild_pending = false;
                        settings_menu_open = false;
                        cfg.crossfade_enabled = crossfade_enabled;
                        config::save_or_warn(&cfg, &mut notifications);
                        continue;
                    }
                    match key.code {
                        KeyCode::Enter if settings_field() == SettingsField::RebuildDownloads => {
                            if settings_rebuild_pending {
                                settings_rebuild_pending = false;
                                match wim::core::rebuild_cached_downloads(
                                    &cache_index,
                                    &cfg,
                                    &mut downloading,
                                    &download_tx,
                                    &mut notifications,
                                ) {
                                    Ok(result) => {
                                        warn_low_quality_download(
                                            &cfg.offline_download_format,
                                            cfg.effective_offline_download_bitrate_kbps(),
                                            &mut notifications,
                                        );
                                        notifications.push(
                                            if result.unavailable_servers > 0 {
                                                Severity::Error
                                            } else {
                                                Severity::Alert
                                            },
                                            rebuild_status(
                                                result.started,
                                                result.unavailable_servers,
                                                result.already_running,
                                            ),
                                        );
                                    }
                                    Err(error) => notifications.push(Severity::Error, error),
                                }
                            } else {
                                settings_rebuild_pending = true;
                                let count = cache_index
                                    .lock()
                                    .ok()
                                    .map(|index| index.download_manifest().count())
                                    .unwrap_or(0);
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "this will re-download up to {count} saved song(s) with current server quality; existing copies remain until replacements succeed. enter again to confirm"
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('j') | KeyCode::Down => {
                            settings_menu_selected =
                                (settings_menu_selected + 1) % ui::settings_menu::FIELD_COUNT;
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            settings_menu_selected =
                                (settings_menu_selected + ui::settings_menu::FIELD_COUNT - 1)
                                    % ui::settings_menu::FIELD_COUNT;
                        }
                        // art mode is a cycle (ascii-bw -> ascii-color
                        // -> full-bw -> full-color -> off); both
                        // directions step the same way 'i' already
                        // does, rather than adding a second
                        // reverse-cycle method just for this.
                        KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right
                            if settings_field() == SettingsField::AlbumArt =>
                        {
                            if let Some(alert) = art.cycle() {
                                notifications.push(Severity::Alert, alert);
                            }
                        }
                        KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right
                            if settings_field() == SettingsField::EqEnabled =>
                        {
                            let enabled = matches!(key.code, KeyCode::Char('l') | KeyCode::Right);
                            if enabled == cfg.eq_enabled {
                                continue;
                            }
                            if let Err(e) = player.set_af(&eq::build_player_af_filter(
                                &app.eq_gains,
                                enabled,
                                cfg.visualizer_bands as usize,
                            )) {
                                notifications
                                    .push(Severity::Error, format!("error setting eq: {e}"));
                            } else {
                                cfg.eq_enabled = enabled;
                                config::save_or_warn(&cfg, &mut notifications);
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::VisualizerBands =>
                        {
                            let bands = cfg.visualizer_bands.saturating_sub(1).max(4);
                            if let Err(e) = player.set_af(&eq::build_player_af_filter(
                                &app.eq_gains,
                                cfg.eq_enabled,
                                bands as usize,
                            )) {
                                notifications.push(
                                    Severity::Error,
                                    format!("error setting visualizer: {e}"),
                                );
                            } else {
                                cfg.visualizer_bands = bands;
                                config::save_or_warn(&cfg, &mut notifications);
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::VisualizerBands =>
                        {
                            let bands = (cfg.visualizer_bands + 1).min(32);
                            if let Err(e) = player.set_af(&eq::build_player_af_filter(
                                &app.eq_gains,
                                cfg.eq_enabled,
                                bands as usize,
                            )) {
                                notifications.push(
                                    Severity::Error,
                                    format!("error setting visualizer: {e}"),
                                );
                            } else {
                                cfg.visualizer_bands = bands;
                                config::save_or_warn(&cfg, &mut notifications);
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::Crossfade =>
                        {
                            crossfade_enabled = false;
                            fade_in_started_at = None;
                            let _ = player.set_volume(base_volume);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::Crossfade =>
                        {
                            crossfade_enabled = true;
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::CrossfadeSeconds =>
                        {
                            cfg.crossfade_seconds =
                                config::crossfade_seconds(cfg.crossfade_seconds - 0.5);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::CrossfadeSeconds =>
                        {
                            cfg.crossfade_seconds =
                                config::crossfade_seconds(cfg.crossfade_seconds + 0.5);
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::CacheDaysThreshold =>
                        {
                            cfg.cache_days_threshold =
                                cfg.cache_days_threshold.saturating_sub(1).max(1);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::CacheDaysThreshold =>
                        {
                            cfg.cache_days_threshold = (cfg.cache_days_threshold + 1).min(20);
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::CacheEvictionDays =>
                        {
                            cfg.cache_eviction_days =
                                cfg.cache_eviction_days.saturating_sub(1).max(1);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::CacheEvictionDays =>
                        {
                            cfg.cache_eviction_days = (cfg.cache_eviction_days + 1).min(90);
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::OfflineCacheBudget =>
                        {
                            cfg.offline_cache_max_bytes = cfg
                                .offline_cache_max_bytes
                                .saturating_sub(1_000_000_000)
                                .max(1_000_000_000);
                            cache::initialize_budget(cfg.offline_cache_max_bytes);
                            if cfg.offline_download_format != "flac"
                                && cfg.effective_offline_download_bitrate_kbps() <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low-storage quality warning: this cache budget caps lossy offline downloads at {} kbps; dismiss this alert or raise the budget",
                                        cfg.effective_offline_download_bitrate_kbps()
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::OfflineCacheBudget =>
                        {
                            cfg.offline_cache_max_bytes =
                                (cfg.offline_cache_max_bytes + 1_000_000_000).min(100_000_000_000);
                            cache::initialize_budget(cfg.offline_cache_max_bytes);
                            if cfg.offline_download_format != "flac"
                                && cfg.effective_offline_download_bitrate_kbps() <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low-storage quality warning: this cache budget caps lossy offline downloads at {} kbps; dismiss this alert or raise the budget",
                                        cfg.effective_offline_download_bitrate_kbps()
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::OfflineDownloadBitrate =>
                        {
                            cfg.offline_download_bitrate_kbps =
                                match cfg.offline_download_bitrate_kbps {
                                    320 => 256,
                                    256 => 192,
                                    192 => 128,
                                    128 => 96,
                                    96 => 64,
                                    _ => 64,
                                };
                            if cfg.offline_download_format != "flac"
                                && cfg.offline_download_bitrate_kbps <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low audio quality: offline downloads at {} kbps",
                                        cfg.offline_download_bitrate_kbps
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::OfflineDownloadBitrate =>
                        {
                            cfg.offline_download_bitrate_kbps =
                                match cfg.offline_download_bitrate_kbps {
                                    64 => 96,
                                    96 => 128,
                                    128 => 192,
                                    192 => 256,
                                    _ => 320,
                                };
                            if cfg.offline_download_format != "flac"
                                && cfg.offline_download_bitrate_kbps <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low audio quality: offline downloads at {} kbps",
                                        cfg.offline_download_bitrate_kbps
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::OfflineDownloadFormat =>
                        {
                            cfg.offline_download_format =
                                match cfg.offline_download_format.as_str() {
                                    "opus" => "flac",
                                    "aac" => "opus",
                                    "mp3" => "aac",
                                    _ => "mp3",
                                }
                                .into();
                            if cfg.offline_download_format != "flac"
                                && cfg.offline_download_bitrate_kbps <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low audio quality: {} offline downloads at {} kbps",
                                        cfg.offline_download_format,
                                        cfg.offline_download_bitrate_kbps
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::OfflineDownloadFormat =>
                        {
                            cfg.offline_download_format =
                                match cfg.offline_download_format.as_str() {
                                    "opus" => "aac",
                                    "aac" => "mp3",
                                    "mp3" => "flac",
                                    _ => "opus",
                                }
                                .into();
                            if cfg.offline_download_format != "flac"
                                && cfg.offline_download_bitrate_kbps <= 96
                            {
                                notifications.push(
                                    Severity::Alert,
                                    format!(
                                        "low audio quality: {} offline downloads at {} kbps",
                                        cfg.offline_download_format,
                                        cfg.offline_download_bitrate_kbps
                                    ),
                                );
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::ScrobblePercent =>
                        {
                            cfg.scrobble.threshold_percent =
                                (cfg.scrobble.threshold_percent - 5.0).clamp(5.0, 100.0);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::ScrobblePercent =>
                        {
                            cfg.scrobble.threshold_percent =
                                (cfg.scrobble.threshold_percent + 5.0).clamp(5.0, 100.0);
                        }
                        KeyCode::Char('h') | KeyCode::Left
                            if settings_field() == SettingsField::ScrobbleSeconds =>
                        {
                            cfg.scrobble.threshold_seconds =
                                (cfg.scrobble.threshold_seconds - 15.0).clamp(15.0, 600.0);
                        }
                        KeyCode::Char('l') | KeyCode::Right
                            if settings_field() == SettingsField::ScrobbleSeconds =>
                        {
                            cfg.scrobble.threshold_seconds =
                                (cfg.scrobble.threshold_seconds + 15.0).clamp(15.0, 600.0);
                        }
                        KeyCode::Enter if settings_field() == SettingsField::ListenbrainzToken => {
                            settings_token_editing = true;
                            settings_token_input.clear();
                        }
                        KeyCode::Enter if settings_field() == SettingsField::TorboxTokenFile => {
                            settings_menu_open = false;
                            torbox_workspace.begin_setup(cfg.torbox_token_file.as_deref());
                            torbox_open = true;
                        }
                        _ => {}
                    }
                    continue;
                }
                if key.code == keymap.get(KeyAction::OpenSettingsMenu) {
                    settings_menu_open = true;
                    continue;
                }

                // opened via enter on the bottom bar's Eq field (see
                // the `Focus::BottomBar` block further down), not a
                // dedicated keymap action of its own; esc is the only
                // way to close it.
                // the undo tree owns the keyboard while it is up, the
                // same way the eq menu does. undo and redo go through
                // `apply_op` rather than the recorder directly, so
                // there stays exactly one path that records, refuses
                // at a barrier and reports.
                if undo_menu_open {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                        undo_menu_open = false;
                        continue;
                    }
                    // the hint line reads these same constants, so it
                    // cannot advertise a key this match does not act
                    // on; k/j and the arrows are undocumented
                    // synonyms, which is fine for a direction nobody
                    // has to be told.
                    let op = match key.code {
                        KeyCode::Char(ui::undo_tree::UNDO_KEY)
                        | KeyCode::Char('k')
                        | KeyCode::Up => Some(shellsong::Op::Undo),
                        KeyCode::Char(ui::undo_tree::REDO_KEY)
                        | KeyCode::Char('j')
                        | KeyCode::Down => Some(shellsong::Op::Redo),
                        _ => None,
                    };
                    if let Some(op) = op {
                        let mut surf = wim_surface!();
                        let mut core = core_ctx!();
                        apply_op(op, &mut core, &mut surf);
                        continue;
                    }
                    // h/l walk across a fork, which is the one thing
                    // that needs this view open to be usable at all.
                    let across = match key.code {
                        KeyCode::Char(ui::undo_tree::LEFT_KEY) | KeyCode::Left => Some(-1),
                        KeyCode::Char(ui::undo_tree::RIGHT_KEY) | KeyCode::Right => Some(1),
                        _ => None,
                    };
                    if let Some(delta) = across {
                        let mut surf = wim_surface!();
                        let mut core = core_ctx!();
                        match core.undo.switch_branch(delta) {
                            Some(snapshot) => {
                                if let Err(why) = snapshot.restore(&mut core) {
                                    core.notifications.push(Severity::Error, why);
                                }
                            }
                            None => core
                                .notifications
                                .push(Severity::Info, "no other branch here"),
                        }
                        let _ = &mut surf;
                        continue;
                    }
                    continue;
                }

                if eq_menu.is_open() {
                    // the name editor owns every key while it's up, so
                    // a letter types instead of firing a menu action.
                    if eq_menu.state().editor.is_some() {
                        if let Some(mode) = eq_menu_editor_key(
                            key.code,
                            eq_menu.state_mut(),
                            &mut cfg.eq_custom_presets,
                            &mut app,
                        ) {
                            persist_eq(&mut cfg, &app, &mut notifications);
                            eq_menu.set_selected(match mode {
                                // a save lands the cursor on the row
                                // the curve now lives on; a rename
                                // leaves it on the row it renamed.
                                ui::eq_menu::EditorMode::Save => ui::eq_menu::opening_selection(
                                    app.eq_source,
                                    cfg.eq_custom_presets.len(),
                                ),
                                ui::eq_menu::EditorMode::Rename(i) => ui::eq_menu::PRESET_COUNT + i,
                            });
                        }
                        continue;
                    }
                    let saved_len = cfg.eq_custom_presets.len();
                    let at = eq_menu.cursor(saved_len);
                    // any key other than a second delete cancels a
                    // pending one, including moving off its row; same
                    // rule the navidrome profile manager follows.
                    if key.code != ui::eq_menu::DELETE_KEY {
                        eq_menu.state_mut().disarm_delete();
                    }
                    if key.code == KeyCode::Esc {
                        eq_menu.close();
                        persist_eq(&mut cfg, &app, &mut notifications);
                        continue;
                    }
                    if key.code == ui::eq_menu::SAVE_KEY {
                        eq_menu.state_mut().editor = Some(ui::eq_menu::NameEditor::save());
                        eq_menu.state_mut().message.clear();
                        continue;
                    }
                    if key.code == ui::eq_menu::RENAME_KEY {
                        if let ui::eq_menu::Cursor::Saved(i) = at {
                            let current = cfg.eq_custom_presets.name_at(i).unwrap_or("");
                            eq_menu.state_mut().editor =
                                Some(ui::eq_menu::NameEditor::rename(i, current));
                            eq_menu.state_mut().message.clear();
                        } else {
                            eq_menu.state_mut().message = eq_saved_row_hint(&cfg, "rename");
                        }
                        continue;
                    }
                    if key.code == ui::eq_menu::DELETE_KEY {
                        let ui::eq_menu::Cursor::Saved(i) = at else {
                            eq_menu.state_mut().message = eq_saved_row_hint(&cfg, "delete");
                            continue;
                        };
                        let name = cfg
                            .eq_custom_presets
                            .name_at(i)
                            .unwrap_or_default()
                            .to_string();
                        // first press arms, a second on the same row
                        // commits; this rewrites config.toml and the
                        // curve is gone.
                        if eq_menu.state_mut().delete.press(i) {
                            cfg.eq_custom_presets.remove(i);
                            // the applied curve stays audible either
                            // way, it just loses its name when the
                            // preset behind it is the one deleted.
                            app.eq_source = eq::source_after_removal(app.eq_source, i);
                            app.eq_custom = app.eq_source.is_some() && app.eq_custom;
                            persist_eq(&mut cfg, &app, &mut notifications);
                            eq_menu.set_selected(eq_menu.selected().min(
                                ui::eq_menu::selectable_count(cfg.eq_custom_presets.len()) - 1,
                            ));
                            eq_menu.state_mut().message = format!("deleted '{name}'");
                        } else {
                            eq_menu.state_mut().message = format!(
                                "press {} again to delete '{name}'",
                                keymap::key_label(ui::eq_menu::DELETE_KEY)
                            );
                        }
                        continue;
                    }
                    match key.code {
                        // clamped, not wrapped, and a preset is only
                        // applied on enter: landing on one with j/k
                        // used to apply it instantly, so scrolling off
                        // the last band wrapped around to "flat" and
                        // silently overwrote all ten hand-tuned gains,
                        // which esc then saved.
                        KeyCode::Char('j') | KeyCode::Down => {
                            eq_menu.set_selected(
                                (eq_menu.selected() + 1)
                                    .min(ui::eq_menu::selectable_count(saved_len) - 1),
                            );
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            eq_menu.set_selected(eq_menu.selected().saturating_sub(1));
                        }
                        KeyCode::Enter => {
                            apply_eq_row(
                                &mut app,
                                &player,
                                &mut notifications,
                                &cfg.eq_custom_presets,
                                eq_menu.selected(),
                                cfg.eq_enabled,
                                cfg.visualizer_bands as usize,
                            );
                        }
                        KeyCode::Char('h') | KeyCode::Left => {
                            if let ui::eq_menu::Cursor::Band(band) = at {
                                adjust_eq_band(
                                    &mut app,
                                    &player,
                                    &mut notifications,
                                    band,
                                    -1.0,
                                    cfg.eq_enabled,
                                    cfg.visualizer_bands as usize,
                                );
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right => {
                            if let ui::eq_menu::Cursor::Band(band) = at {
                                adjust_eq_band(
                                    &mut app,
                                    &player,
                                    &mut notifications,
                                    band,
                                    1.0,
                                    cfg.eq_enabled,
                                    cfg.visualizer_bands as usize,
                                );
                            }
                        }
                        _ => {}
                    }
                    continue;
                }

                if keybinds_menu_open {
                    if capturing_key {
                        // esc cancels the capture without changing
                        // anything, same "back out" meaning it has
                        // everywhere else; it's also the one key that
                        // can never itself be captured, since it's
                        // the only way out of a capture gone wrong.
                        if key.code != KeyCode::Esc {
                            let action = keymap::ALL_ACTIONS[keybinds_menu_selected];
                            // refused rather than accepted and then
                            // silently dropped at the next launch,
                            // which is what reserved and unstorable
                            // keys used to do.
                            keybind_refusal = keymap.refusal(action, key.code);
                            if keybind_refusal.is_none() {
                                keymap.set(action, key.code);
                                cfg.keybinds = keymap.overrides();
                                config::save_or_warn(&cfg, &mut notifications);
                            }
                        }
                        capturing_key = false;
                        continue;
                    }
                    // resetting everything is one slip away from `r` and `0`,
                    // so it takes the same second press the profile delete does
                    let reset_armed = std::mem::take(&mut keybind_reset_armed);
                    if reset_armed && key.code != KeyCode::Char('R') {
                        keybind_refusal = None;
                    }
                    match key.code {
                        KeyCode::Char('K') | KeyCode::Esc => keybinds_menu_open = false,
                        KeyCode::Char('j') | KeyCode::Down => {
                            keybinds_menu_selected =
                                (keybinds_menu_selected + 1) % keymap::ALL_ACTIONS.len();
                            keybind_refusal = None;
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            keybinds_menu_selected =
                                (keybinds_menu_selected + keymap::ALL_ACTIONS.len() - 1)
                                    % keymap::ALL_ACTIONS.len();
                            keybind_refusal = None;
                        }
                        KeyCode::Char('r') => {
                            capturing_key = true;
                            keybind_refusal = None;
                        }
                        KeyCode::Char('0') => {
                            keymap.reset(keymap::ALL_ACTIONS[keybinds_menu_selected]);
                            cfg.keybinds = keymap.overrides();
                            config::save_or_warn(&cfg, &mut notifications);
                        }
                        KeyCode::Char('R') if reset_armed => {
                            keymap.reset_all();
                            cfg.keybinds = keymap.overrides();
                            config::save_or_warn(&cfg, &mut notifications);
                            keybind_refusal = None;
                        }
                        KeyCode::Char('R') => {
                            keybind_reset_armed = true;
                            keybind_refusal =
                                Some("press R again to reset every binding to its default".into());
                        }
                        _ => {}
                    }
                    continue;
                }
                // not while the queue view owns the keyboard: `K`
                // moves a track up there, and this unconditional check
                // ran first, so the queue's own `Char('J') | Char('K')`
                // arm was dead for `K` and only `J` ever worked.
                if key.code == KeyCode::Char('K') && !(queue_view_open && focus == Focus::Workspace)
                {
                    keybinds_menu_open = true;
                    keybinds_menu_selected = 0;
                    continue;
                }

                // `/` is the universal escape hatch to search. Do this
                // before Move mode and pane-specific navigation consume
                // ordinary keys, so it works regardless of current pane.
                if key.code == KeyCode::Char('/') {
                    input_mode = InputMode::Interact;
                    focus = Focus::Sidebar;
                    app.editing_query = true;
                    if let Some(bv) = &mut browse_view {
                        bv.filtering = false;
                    }
                    continue;
                }

                // Ctrl-X dismisses all current notifications without
                // stealing an unmodified movement or text-entry key.
                if key.code == KeyCode::Char('x')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && !notifications.visible().is_empty()
                {
                    notifications.dismiss_all();
                    continue;
                }

                if now_playing_is_video(&now_playing)
                    && keymap::is_fullscreen_video_key(
                        key.code,
                        keymap.get(KeyAction::ToggleFullscreenVideo),
                        &keymap,
                    )
                {
                    let fullscreen = player
                        .get_property("fullscreen")
                        .ok()
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    if let Err(error) =
                        player.set_property("fullscreen", serde_json::json!(!fullscreen))
                    {
                        notifications.push(Severity::Alert, format!("mpv fullscreen: {error}"));
                    }
                    continue;
                }

                if now_playing_is_video(&now_playing)
                    && key.code == keymap.get(KeyAction::OpenVideoPlayer)
                {
                    match player.set_property("force-window", serde_json::json!(true)) {
                        Ok(()) => notifications.push(
                            Severity::Info,
                            "mpv video window requested; use your window switcher if it is not raised",
                        ),
                        Err(error) => notifications.push(
                            Severity::Alert,
                            format!("could not focus mpv window: {error}; select the mpv window from your task switcher"),
                        ),
                    }
                    continue;
                }

                // move mode owns the keyboard outright while it's
                // active: the whole point is that wasd/arrows move
                // focus and *nothing else happens*, so nothing below
                // this ever sees these keys. directional and
                // sway/i3-style, not three absolute "go to pane X"
                // bindings: d/right from the sidebar reaches the
                // workspace, a/left back, s/down from either reaches
                // the bottom bar, w/up from there always back to the
                // sidebar; anything with nowhere further to go that
                // way is a no-op rather than an arbitrary fallback.
                // placed after the modal menus (which own tab/enter
                // themselves while open) but ahead of the
                // browse/lyrics blocks, so an open album can never
                // swallow a focus move.
                if input_mode == InputMode::Move {
                    match key.code {
                        KeyCode::Tab | KeyCode::Enter | KeyCode::Esc => {
                            input_mode = InputMode::Interact;
                        }
                        code => {
                            if let Some(dir) = focus_direction_key(code) {
                                focus = focus_in_direction(focus, dir);
                            }
                        }
                    }
                    continue;
                }
                if key.code == KeyCode::Tab {
                    input_mode = InputMode::Move;
                    continue;
                }

                if panels.resize_mode {
                    if key.code == KeyCode::Esc
                        || key.code == keymap.get(KeyAction::ToggleResizeMode)
                    {
                        panels.toggle_resize_mode();
                        // persist on leaving the mode rather than on
                        // every arrow press: a resize is a handful of
                        // keystrokes, and the sizes used to reset to
                        // the defaults on every restart.
                        if cfg.sidebar_width != panels.sidebar_width
                            || cfg.bottom_bar_height != panels.bottom_bar_height
                        {
                            cfg.sidebar_width = panels.sidebar_width;
                            cfg.bottom_bar_height = panels.bottom_bar_height;
                            config::save_or_warn(&cfg, &mut notifications);
                        }
                        continue;
                    }
                    // each panel only answers to its one valid resize
                    // axis: sidebar is a vertical strip (left/right
                    // only), bottom bar is a horizontal strip (up/down
                    // only); the other axis is a no-op, not a no-op
                    // that happens to also work the "wrong" way. wasd
                    // here is fixed, not remapped: a transient mode's
                    // own panel-pick, not a named command.
                    match (panels.resize_selected, key.code) {
                        (_, KeyCode::Char('a' | 'w')) => panels.select(ResizePanel::Sidebar),
                        (_, KeyCode::Char('s' | 'd')) => panels.select(ResizePanel::BottomBar),
                        (ResizePanel::Sidebar, KeyCode::Left) => panels.shrink(),
                        (ResizePanel::Sidebar, KeyCode::Right) => panels.grow(),
                        (ResizePanel::BottomBar, KeyCode::Up) => panels.grow(),
                        (ResizePanel::BottomBar, KeyCode::Down) => panels.shrink(),
                        _ => {}
                    }
                    continue;
                }
                if key.code == keymap.get(KeyAction::ToggleResizeMode) {
                    panels.toggle_resize_mode();
                    continue;
                }

                // scrub/drag mode, entered with enter on the bottom
                // bar's scrubber. ahead of everything else below
                // (including the bottom bar's own selection keys): a
                // drag owns left/right and enter outright until it's
                // committed, so nothing can move the cursor out from
                // under an open seek.
                if let Some(s) = scrub {
                    let coarse = key.modifiers.contains(KeyModifiers::SHIFT);
                    let step = if coarse {
                        SCRUB_STEP_COARSE
                    } else {
                        SCRUB_STEP
                    };
                    match key.code {
                        KeyCode::Left | KeyCode::Char('h' | 'H') => {
                            scrub = Some(s.step(-step));
                            scrub_pending = true;
                        }
                        KeyCode::Right | KeyCode::Char('l' | 'L') => {
                            scrub = Some(s.step(step));
                            scrub_pending = true;
                        }
                        // both commit: the target was already applied
                        // on the way there, so there's nothing esc
                        // could roll back to that wouldn't itself be
                        // another seek the user didn't ask for.
                        KeyCode::Enter | KeyCode::Esc => commit_scrub(
                            s,
                            &player,
                            &mut notifications,
                            &mut scrub,
                            &mut scrub_pending,
                            &mut scrub_sent_at,
                        ),
                        _ => {}
                    }
                    continue;
                }

                // pane-local navigation for the one surface showing
                // the transport: the bottom bar. Same "only the arrows
                // and enter care which pane has focus" rule as the
                // browse view further down: global playback controls
                // (space/f/b/c/etc.) fall through untouched below
                // regardless of focus, only these keys are intercepted
                // here. The maximized player draws no controls of its
                // own — one transport, one cursor — so a workspace
                // arrow has nothing to move and falls through to the
                // view that owns it.
                if focus == Focus::BottomBar {
                    match controlsbar::nav(key.code, NavKeys::BarStrip) {
                        Some(Nav::Next) => {
                            bottombar_selected = bottombar_selected.next();
                            continue;
                        }
                        Some(Nav::Prev) => {
                            bottombar_selected = bottombar_selected.prev();
                            continue;
                        }
                        Some(Nav::Inert) => continue,
                        Some(Nav::Activate) => {
                            let field = bottombar_selected;
                            activate_bar!(field, ScrubAt::Position);
                            continue;
                        }
                        None => {}
                    }
                }

                // same condition the render side uses to decide the
                // banner is what's actually on screen (not the full
                // player, a browse view, or lyrics). Not gated on
                // workspace focus: left/right have no other binding
                // while the banner's showing regardless of which pane
                // has focus (sidebar navigation uses j/k/up/down, not
                // left/right), and gating it on a focus state that
                // defaults to Sidebar meant the feature did nothing
                // and showed no `<`/`>` hint at all out of the box.
                let banner_showing = (now_playing.is_none() || player_minimized)
                    && browse_view.is_none()
                    && !lyrics.is_open();
                if banner_showing {
                    match key.code {
                        KeyCode::Left => {
                            logo_index = (logo_index + ui::banner::logo_count() - 1)
                                % ui::banner::logo_count();
                            cfg.logo_style = ui::banner::logo_name(logo_index).map(String::from);
                            config::save_or_warn(&cfg, &mut notifications);
                            continue;
                        }
                        KeyCode::Right => {
                            logo_index = (logo_index + 1) % ui::banner::logo_count();
                            cfg.logo_style = ui::banner::logo_name(logo_index).map(String::from);
                            config::save_or_warn(&cfg, &mut notifications);
                            continue;
                        }
                        KeyCode::Char('0') => {
                            logo_index = 0;
                            cfg.logo_style = None;
                            config::save_or_warn(&cfg, &mut notifications);
                            continue;
                        }
                        _ => {}
                    }
                }

                // closing what's open doesn't depend on which pane has
                // focus; the global playback controls below (space/f/
                // b/m/i) don't either, only pane-local navigation
                // does (see the Focus match further down).
                if browse_view.is_some() && matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                    browse_view = None;
                    // whatever was still fetching for it must not
                    // reopen it when it answers.
                    browse_loader.invalidate();
                    last_browse = None;
                    continue;
                }

                if key.code == keymap.get(KeyAction::CycleArtMode) {
                    // a full mode is drawn by overlaying an image on
                    // the rect the widget left empty, so with no
                    // graphics protocol it is not "ascii anyway", it is
                    // a blank pane; `cycle` steps past those and says
                    // so once rather than letting `i` look broken.
                    if let Some(alert) = art.cycle() {
                        notifications.push(Severity::Alert, alert);
                    }
                    continue;
                }

                // browse view intercepts navigation the same way
                // lyrics does (below): scrolling/picking a track
                // shouldn't move the underlying sidebar selection,
                // but only while the workspace actually has focus;
                // with focus on the sidebar, j/k/enter fall through
                // to `app.handle_key` instead, moving/acting on the
                // search results behind this view. enter plays from
                // the selected track to the end of the album/playlist
                // (or, with the artist profile's ALBUMS column
                // focused, opens that album instead; see `open_album`
                // below, computed here but applied after this borrow
                // of `browse_view` ends).
                let mut open_album: Option<SearchItem> = None;
                let mut open_suggestion: Option<SearchItem> = None;
                if let (Some(bv), Focus::Workspace) = (&mut browse_view, focus) {
                    if bv.is_artist && key.code == keymap.get(KeyAction::StartSearch) {
                        bv.filtering = true;
                        continue;
                    }
                    if bv.is_artist && matches!(key.code, KeyCode::Left | KeyCode::Right) {
                        bv.albums_focused = !bv.albums_focused;
                        continue;
                    }
                    // only `continue` for keys this block actually
                    // does something with; everything else has to
                    // fall through to the global handlers further
                    // down, or a focused browse view silently ate
                    // every other keybind in the app (navidrome
                    // profiles, starred songs, crossfade, skip/back,
                    // all of it) the moment an album was open, which
                    // is exactly the "pressing shift+s and nothing
                    // happens" bug this fixes.
                    let mut handled = true;
                    match key.code {
                        KeyCode::Char('j') | KeyCode::Down => bv.next(),
                        KeyCode::Char('k') | KeyCode::Up => bv.prev(),
                        KeyCode::Enter if bv.albums_focused => {
                            open_album = bv.albums.get(bv.albums_selected).cloned();
                        }
                        KeyCode::Enter => {
                            // the selected row through the end of
                            // what's actually visible, not of the
                            // whole list: a filtered artist page used
                            // to play the unfiltered tail instead.
                            let session = browse_session(bv);
                            if session.is_empty()
                                && bv
                                    .tracks
                                    .get(bv.selected)
                                    .is_some_and(|t| bv.is_unavailable(t))
                            {
                                notifications.push(
                                    Severity::Info,
                                    "not downloaded, and the server is unreachable",
                                );
                            }
                            if let Some(first) = session.first().cloned() {
                                let interrupted = play_queue.current().cloned();
                                let (s, played) = load_playlist(
                                    &player,
                                    &cache_index,
                                    &mut play_queue,
                                    session,
                                    SessionStart::New,
                                );
                                if played {
                                    fire_subtitle_fetch(&cfg, &subtitle_tx, &first);
                                    let mut dctx = DownloadCtx {
                                        cache: &cache_index,
                                        download_tx: &download_tx,
                                        downloading: &mut downloading,
                                        day_threshold: cfg.cache_days_threshold,
                                        habit_auto_download: cfg.habit_auto_download,
                                        offline_download_bitrate_kbps: cfg
                                            .effective_offline_download_bitrate_kbps(),
                                        offline_download_format: &cfg.offline_download_format,
                                        offline_cache_max_bytes: cfg.offline_cache_max_bytes,
                                        persist: cache::CacheIndex::save,
                                    };
                                    note_playback_started(&first, &mut dctx, &mut notifications);
                                    start_tracking_playback(&cfg, &first, &mut scrobble);
                                    previous_track = interrupted;
                                    // keep the album/playlist listing
                                    // visible rather than replacing it
                                    // with the full player.
                                    player_minimized = true;
                                } else {
                                    notifications.push(Severity::Error, s);
                                }
                            }
                        }
                        _ if key.code == keymap.get(KeyAction::ToggleStar)
                            && !bv.albums_focused =>
                        {
                            if let Some(item) = bv.tracks.get(bv.selected).cloned() {
                                // the row's own "*" marker is the
                                // feedback; only a failure needs words.
                                if let Err(msg) = toggle_star(
                                    &item,
                                    &mut favorites,
                                    &mut remote_starred,
                                    &star_tx,
                                    wim::favorites::save,
                                ) {
                                    notifications.push(Severity::Error, msg);
                                }
                            }
                        }
                        // whole-album download when the artist view's
                        // ALBUMS column has focus (every song on that
                        // album), the single selected track otherwise;
                        // same albums_focused/song-list split `enter`
                        // already uses just above.
                        _ if key.code == keymap.get(KeyAction::DownloadSelected) => {
                            let target = if bv.albums_focused {
                                bv.albums.get(bv.albums_selected).cloned()
                            } else {
                                bv.tracks.get(bv.selected).cloned()
                            };
                            if let Some(item) = target {
                                let mut dctx = DownloadCtx {
                                    cache: &cache_index,
                                    download_tx: &download_tx,
                                    downloading: &mut downloading,
                                    day_threshold: cfg.cache_days_threshold,
                                    habit_auto_download: cfg.habit_auto_download,
                                    offline_download_bitrate_kbps: cfg
                                        .effective_offline_download_bitrate_kbps(),
                                    offline_download_format: &cfg.offline_download_format,
                                    offline_cache_max_bytes: cfg.offline_cache_max_bytes,
                                    persist: cache::CacheIndex::save,
                                };
                                download_selected(
                                    &item,
                                    &mut track_resolver,
                                    &mut dctx,
                                    &mut notifications,
                                );
                            }
                        }
                        _ => handled = false,
                    }
                    // `open_album` deliberately falls *through* to the
                    // block right below, which is what actually opens
                    // it; swallowing the key here just because it was
                    // handled meant enter on an album in the artist
                    // profile set `open_album` and then immediately
                    // skipped past the only code that reads it, so
                    // enter looked completely dead.
                    if handled && open_album.is_none() {
                        continue;
                    }
                }
                if let Some(album) = open_album {
                    let fallback = browse_fallback(&album, &app.corpus, &cache_index);
                    open_browse(
                        &album,
                        &mut browse_loader,
                        &mut browse_view,
                        &mut last_browse,
                        &mut browse_art,
                        &mut focus,
                        &mut player_minimized,
                        fallback,
                    );
                    continue;
                }

                // lyrics view intercepts input directly rather than going
                // through App, since scrolling it shouldn't move the
                // underlying results selection.
                if lyrics.is_open() {
                    // same fix as the browse-view block above: only
                    // swallow keys actually handled here, or lyrics
                    // being open silently ate every other keybind.
                    let mut handled = true;
                    match key.code {
                        // clamped to the content: scrolling past the
                        // last line just parks the view on blank space.
                        KeyCode::Char('j') | KeyCode::Down => {
                            {
                                // against the *wrapped* length, which
                                // is what's actually on screen; the
                                // raw line count under-counts once
                                // long lines wrap.
                                let rows = lyrics
                                    .lines()
                                    .map(|l| {
                                        let borrowed: Vec<&str> =
                                            l.iter().map(String::as_str).collect();
                                        ui::lyrics_view::wrapped_len(&borrowed, lyrics.width())
                                    })
                                    .unwrap_or(0);
                                lyrics.set_scroll(ui::scroll::clamp_to_content(
                                    lyrics.scroll() + 1,
                                    rows,
                                ));
                            }
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            lyrics.set_scroll(lyrics.scroll().saturating_sub(1))
                        }
                        KeyCode::Esc | KeyCode::Char('q') => {
                            // `close` drops the lines only; without
                            // this the in-flight reply reopens the
                            // pane and swallows j/k/esc again.
                            lyrics.close();
                            lyrics_loader.invalidate();
                        }
                        _ if key.code == keymap.get(KeyAction::OpenLyrics) => {
                            lyrics.close();
                            lyrics_loader.invalidate();
                        }
                        _ => handled = false,
                    }
                    if handled {
                        continue;
                    }
                }

                if key.code == keymap.get(KeyAction::IndexBreakdown) {
                    let text = app
                        .corpus
                        .breakdown()
                        .iter()
                        .map(|(src, n)| format!("{src}: {n}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    notifications.push(Severity::Info, text);
                    continue;
                }

                if key.code == keymap.get(KeyAction::OpenNavManager) {
                    // opens at once; each server's status fills in when its
                    // check answers, so a dead server cannot hold the ui
                    let mut nm = NavManager::new();
                    nm.connection_status = vec![None; cfg.navidrome_servers.len()];
                    if !cfg.navidrome_servers.is_empty() {
                        nm.message = CHECKING_SERVERS.into();
                        connectivity_rx = Some(wim::catalog::spawn_connectivity_check(
                            cfg.navidrome_servers.clone(),
                            app.corpus.remote_clients(),
                        ));
                    }
                    nav_manager = Some(nm);
                    continue;
                }

                if let (Some(sug), Focus::Workspace) = (&suggestions, focus) {
                    let total = ui::suggestions::count(sug);
                    let mut handled = true;
                    match key.code {
                        KeyCode::Char('j') | KeyCode::Down => {
                            suggestions_selected =
                                step_in_list(suggestions_selected, total, SelectStep::By(1));
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            suggestions_selected =
                                step_in_list(suggestions_selected, total, SelectStep::By(-1));
                        }
                        KeyCode::Enter => {
                            // a suggestion is a plain SearchItem, so
                            // enter goes through the same dispatch a
                            // search result does; no second code path.
                            open_suggestion = sug
                                .flat()
                                .nth(suggestions_selected)
                                .map(|(_, s)| s.item.clone());
                        }
                        KeyCode::Esc => {
                            suggestions = None;
                            focus = Focus::Sidebar;
                        }
                        _ => handled = false,
                    }
                    if handled && open_suggestion.is_none() {
                        continue;
                    }
                }
                if let Some(item) = open_suggestion {
                    suggestions = None;
                    // a suggestion row is a plain SearchItem, so this is
                    // the same Action a search result's enter produces:
                    // songs play, albums and artists open their page.
                    let mut surf = wim_surface!();
                    let mut core = core_ctx!();
                    let dispatch = dispatch_action(app::Action::Play(item), &mut core, &mut surf);
                    if dispatch == Dispatch::Quit {
                        break;
                    }
                    continue;
                }

                if key.code == keymap.get(KeyAction::OpenSuggestions) {
                    if suggestions.is_some() {
                        suggestions = None;
                        focus = Focus::Sidebar;
                    } else {
                        // opens instantly off what is already known;
                        // the background fetches that make the
                        // network-fed generators fire are kicked off
                        // by the main loop's enrichment probe, and the
                        // menu refills itself as they land.
                        let starred = suggestion_starred_keys(&remote_starred, &favorites);
                        let built = recompute_suggestions(
                            &mut suggest_catalog,
                            &app.corpus,
                            &cache_index,
                            &starred,
                            &enrichment,
                        );
                        // the same refusal `view(suggestions)` makes:
                        // this key used to open the pane at zero rows
                        // and take focus, which is the dead end the
                        // other path already refused.
                        match suggestions_or_reason(built, &app) {
                            Ok(built) => {
                                suggestions = Some(built);
                                suggestions_selected = 0;
                                focus = Focus::Workspace;
                            }
                            Err(why) => notifications.push(Severity::Alert, why),
                        }
                    }
                    continue;
                }

                // the queue view's own navigation, same shape as the
                // browse/lyrics tiers: only swallow keys it actually
                // handles, or an open view eats every other keybind.
                if queue_view_open && focus == Focus::Workspace {
                    let order = ui::queue::selectable(play_queue.entries(), play_queue.pos());
                    let at = order.iter().position(|i| *i == queue_selected).unwrap_or(0);
                    let mut handled = true;
                    match key.code {
                        KeyCode::Char('j') | KeyCode::Down => {
                            if let Some(next) = order.get(at + 1) {
                                queue_selected = *next;
                            }
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            if at > 0 {
                                if let Some(prev) = order.get(at - 1) {
                                    queue_selected = *prev;
                                }
                            }
                        }
                        KeyCode::Enter => {
                            // jumping is a playlist-pos write, not a
                            // reload: mpv keeps the same playlist so
                            // `entries` stays index-aligned with it.
                            if order.contains(&queue_selected) {
                                if let Err(e) = player
                                    .set_property("playlist-pos", serde_json::json!(queue_selected))
                                {
                                    notifications
                                        .push(Severity::Error, format!("error jumping: {e}"));
                                }
                            }
                        }
                        KeyCode::Char('d') => {
                            if play_queue.remove(queue_selected) {
                                if let Err(e) = player.playlist_remove(queue_selected) {
                                    notifications
                                        .push(Severity::Error, format!("error removing: {e}"));
                                }
                                // the cursor keeps its position in the
                                // list rather than its index, so
                                // holding 'd' walks down the queue.
                                let left = play_queue.entries().len();
                                queue_selected = queue_selected.min(left.saturating_sub(1));
                            }
                        }
                        // reorder is upcoming-only: moving a played
                        // entry does nothing anyone wants, and in the
                        // played run the display is reversed, so J
                        // would visibly move a row the wrong way.
                        KeyCode::Char('J') | KeyCode::Char('K') => {
                            let down = key.code == KeyCode::Char('J');
                            let first_upcoming = play_queue.pos().map_or(0, |p| p + 1);
                            let last = play_queue.entries().len().saturating_sub(1);
                            let target = if down {
                                queue_selected + 1
                            } else {
                                queue_selected.saturating_sub(1)
                            };
                            if queue_selected < first_upcoming {
                                notifications
                                    .push(Severity::Info, "only upcoming tracks can be reordered");
                            } else if target >= first_upcoming
                                && target <= last
                                && target != queue_selected
                                && play_queue.move_entry(queue_selected, target)
                            {
                                if let Err(e) = player.playlist_move(queue_selected, target) {
                                    notifications
                                        .push(Severity::Error, format!("error moving: {e}"));
                                }
                                // follow the row that moved, not the
                                // slot it left.
                                queue_selected = target;
                            }
                        }
                        KeyCode::Esc => {
                            queue_view_open = false;
                            focus = Focus::Sidebar;
                        }
                        _ => handled = false,
                    }
                    if handled {
                        continue;
                    }
                }

                if key.code == keymap.get(KeyAction::OpenQueueView) {
                    queue_view_open = !queue_view_open;
                    if queue_view_open {
                        // land on what's playing, which is what you
                        // opened it to see, falling back to the top.
                        queue_selected = play_queue.pos().unwrap_or(0);
                        focus = Focus::Workspace;
                    } else {
                        focus = Focus::Sidebar;
                    }
                    continue;
                }

                if key.code == keymap.get(KeyAction::OpenStarredView) {
                    // the loader owns this view, so opening it bumps
                    // the generation and disowns anything in flight.
                    let (bv, unreachable) = open_starred(
                        &mut browse_loader,
                        &cfg.navidrome_servers,
                        &favorites,
                        &app.corpus.remote_clients(),
                    );
                    for why in unreachable {
                        notifications.push(Severity::Alert, format!("starred: {why}"));
                    }
                    browse_view = Some(bv);
                    // same as opening an album: the starred list draws
                    // a selection cursor, so j/k have to move *it*
                    // rather than the hidden sidebar behind it.
                    focus = Focus::Workspace;
                    continue;
                }

                if key.code == keymap.get(KeyAction::ToggleMinimize) && now_playing.is_some() {
                    player_minimized = !player_minimized;
                    continue;
                }

                if key.code == keymap.get(KeyAction::ToggleCrossfade) {
                    crossfade_enabled = !crossfade_enabled;
                    if !crossfade_enabled {
                        fade_in_started_at = None;
                        let _ = player.set_volume(base_volume);
                    }
                    flash = Some((Field::Crossfade, Instant::now()));
                    continue;
                }

                // quick delay-only nudge, kept alongside the full 't'
                // menu since this is the one knob worth a dedicated
                // half-second-step shortcut while actually watching
                // something out of sync. editing_query is already
                // ruled out above.
                if key.code == keymap.get(KeyAction::SubtitleDelayDown)
                    || key.code == keymap.get(KeyAction::SubtitleDelayUp)
                {
                    subtitle_delay += if key.code == keymap.get(KeyAction::SubtitleDelayDown) {
                        -0.5
                    } else {
                        0.5
                    };
                    if let Err(e) =
                        player.set_property("sub-delay", serde_json::json!(subtitle_delay))
                    {
                        notifications.push(Severity::Error, format!("subtitle delay: {e}"));
                    }
                    notifications.push(
                        Severity::Info,
                        format!("subtitle delay: {subtitle_delay:+.1}s"),
                    );
                    continue;
                }

                // not while typing a query; editing_query is already
                // ruled out above, so this only ever sees it as a
                // transport command.
                if key.code == keymap.get(KeyAction::TogglePause) && now_playing.is_some() {
                    // through `core::toggle_pause`, not mpv directly:
                    // during a between-track gap, play means "get on
                    // with it", and mpv is already paused at a
                    // finished eof. toggling it there unpaused at an
                    // end that immediately reports itself again, left
                    // `holding()` true so the countdown kept drawing,
                    // and played nothing until the gap expired. the
                    // bar click and enter on the player always did the
                    // right thing, which is what made it confusing.
                    let _ = wim::core::toggle_pause(&player, &mut between_tracks);
                    continue;
                }

                if key.code == keymap.get(KeyAction::SkipNext) && now_playing.is_some() {
                    // through the shared guard, not a bare
                    // `playlist_next`: `playlist-next weak` errors on
                    // the last entry, and discarding that made the key
                    // do nothing and say nothing, where `skip()` in
                    // the console has always explained itself.
                    match wim::core::skip_next(&player, &play_queue, 1) {
                        wim::core::Skipped::All | wim::core::Skipped::Short { .. } => {}
                        wim::core::Skipped::AtTheEnd => notifications
                            .push(Severity::Info, "nothing to skip to; this is the last track"),
                        wim::core::Skipped::Failed(why) => notifications.push(Severity::Error, why),
                    }
                    continue;
                }

                if key.code == keymap.get(KeyAction::SkipBack) && previous_track.is_some() {
                    // every track-start hook, not three of five: it
                    // takes a surface because the two it used to miss
                    // are the two that hand ops back.
                    let mut surf = wim_surface!();
                    let mut core = core_ctx!();
                    let _ = go_to_previous(&mut core, &mut surf);
                    continue;
                }

                if key.code == keymap.get(KeyAction::ToggleStar) {
                    // the browse-view-focused case is handled inside
                    // its own intercept above; this runs whenever
                    // nothing's being browsed, or something is but the
                    // sidebar has focus, so it's always the sidebar's
                    // own selected search result here.
                    if let Some(item) = app.selected_result().cloned() {
                        if let Err(msg) = toggle_star(
                            &item,
                            &mut favorites,
                            &mut remote_starred,
                            &star_tx,
                            wim::favorites::save,
                        ) {
                            notifications.push(Severity::Error, msg);
                        }
                    }
                    continue;
                }

                if key.code == keymap.get(KeyAction::DownloadSelected) {
                    // the browse-view-and-focused case is handled
                    // inside its own intercept above; this runs
                    // whenever nothing's being browsed, or something
                    // is but the sidebar has focus, so it's always
                    // the sidebar's own selected search result here
                    // (same split `ToggleStar` already uses).
                    if let Some(item) = app.selected_result().cloned() {
                        let mut dctx = DownloadCtx {
                            cache: &cache_index,
                            download_tx: &download_tx,
                            downloading: &mut downloading,
                            day_threshold: cfg.cache_days_threshold,
                            habit_auto_download: cfg.habit_auto_download,
                            offline_download_bitrate_kbps: cfg
                                .effective_offline_download_bitrate_kbps(),
                            offline_download_format: &cfg.offline_download_format,
                            offline_cache_max_bytes: cfg.offline_cache_max_bytes,
                            persist: cache::CacheIndex::save,
                        };
                        download_selected(
                            &item,
                            &mut track_resolver,
                            &mut dctx,
                            &mut notifications,
                        );
                    }
                    continue;
                }

                if key.code == keymap.get(KeyAction::OpenLyrics) {
                    // only the paths that *don't* put something on
                    // screen say anything; a successful lookup opens
                    // the lyrics view, which is its own answer.
                    match &now_playing {
                        Some(item) => match lyrics_query(item) {
                            Some((artist, title, album)) => {
                                // asks and returns; the reply lands in
                                // the main loop's drain. pressing this
                                // used to block the whole ui on lrclib.
                                if let Some((server, id)) = lyrics_remote(item) {
                                    lyrics_loader.request_subsonic(
                                        &lyrics_client,
                                        server,
                                        id,
                                        label(item),
                                        &artist,
                                        &title,
                                        &album,
                                        None,
                                    );
                                } else if let Some(path) = lyrics_path(item) {
                                    lyrics_loader.request_local(
                                        &lyrics_client,
                                        label(item),
                                        &artist,
                                        &title,
                                        &album,
                                        None,
                                        path,
                                    );
                                } else {
                                    lyrics_loader.request(
                                        &lyrics_client,
                                        label(item),
                                        &artist,
                                        &title,
                                        &album,
                                        None,
                                    );
                                }
                            }
                            None => notifications.push(Severity::Info, "no lyrics for this item"),
                        },
                        None => notifications.push(Severity::Info, "nothing playing"),
                    }
                    continue;
                }

                let action = app.handle_key(key.code, &keymap);
                let mut surf = wim_surface!();
                let mut core = core_ctx!();
                let dispatch = dispatch_action(action, &mut core, &mut surf);

                if dispatch == Dispatch::Quit {
                    break;
                }
            }
        }
    }
    drop(guard);

    Ok(())
}

#[cfg(test)]
mod download_policy_tests {
    use super::*;
    use wim::core::should_auto_download;

    #[test]
    fn two_plays_on_one_day_never_trigger_a_download() {
        // "if i press enter on a song twice it downloads it, thats not
        // what i want": the play count used to be what crossed the
        // threshold, so it did.
        let mut idx = cache::CacheIndex::default();
        let days = idx.record_play("t1", "2026-03-01");
        assert!(!should_auto_download(true, days, 2, false, false));
        let days = idx.record_play("t1", "2026-03-01");
        assert!(!should_auto_download(true, days, 2, false, false));
    }

    #[test]
    fn two_distinct_days_do_trigger_a_download() {
        let mut idx = cache::CacheIndex::default();
        idx.record_play("t1", "2026-03-01");
        let days = idx.record_play("t1", "2026-03-02");
        assert!(should_auto_download(true, days, 2, false, false));
    }

    #[test]
    fn the_day_threshold_is_configurable() {
        let mut idx = cache::CacheIndex::default();
        idx.record_play("t1", "2026-03-01");
        let days = idx.record_play("t1", "2026-03-02");
        assert!(!should_auto_download(true, days, 3, false, false));
        let days = idx.record_play("t1", "2026-03-03");
        assert!(should_auto_download(true, days, 3, false, false));
        // a threshold of 1 (or a nonsense 0) downloads on first play.
        let mut idx = cache::CacheIndex::default();
        let days = idx.record_play("t2", "2026-03-01");
        assert!(should_auto_download(true, days, 1, false, false));
        assert!(should_auto_download(true, days, 0, false, false));
    }

    /// The master switch: off means no day count, however high, ever
    /// downloads anything on its own.
    #[test]
    fn with_habit_downloads_off_no_day_count_ever_downloads() {
        assert!(!should_auto_download(false, 5, 1, false, false));
    }

    #[test]
    fn an_already_cached_or_in_flight_track_is_left_alone() {
        assert!(!should_auto_download(true, 5, 2, true, false));
        assert!(!should_auto_download(true, 5, 2, false, true));
    }

    #[test]
    fn low_quality_warning_only_applies_to_lossy_profiles_at_or_below_96_kbps() {
        assert!(low_quality_download_warning("opus", 64).is_some());
        assert!(low_quality_download_warning("mp3", 96).is_some());
        assert!(low_quality_download_warning("opus", 128).is_none());
        assert!(low_quality_download_warning("flac", 64).is_none());
    }

    #[test]
    fn rebuild_status_keeps_all_partial_outcome_counts() {
        assert_eq!(
            rebuild_status(2, 1, 3),
            "rebuild: 2 started, 1 unavailable profile(s), 3 already running"
        );
    }
}

#[cfg(test)]
mod shellsong_wiring_tests {
    use super::*;
    use wim::core::shellsong_env;

    /// Only the two readings `Env` takes from a front-end, so these
    /// tests do not need a `CoreCtx` (and so not a live mpv) to
    /// assert what a running program can see.
    struct EnvSurface {
        focus: shellsong::Focus,
        browsing: bool,
    }

    impl Surface for EnvSurface {
        fn front_end(&self) -> &'static str {
            "a test"
        }
        fn focus(&self) -> shellsong::Focus {
            self.focus
        }
        fn browsing(&self) -> bool {
            self.browsing
        }
    }
    use std::path::PathBuf;
    use wim::browse::fixtures::{test_songs, test_view};
    use wim::library::{LocalTrack, MediaKind};

    #[test]
    fn sequential_positions_follow_and_scroll_but_shuffle_does_not() {
        let tracks = test_songs(50);
        let mut view = test_view(tracks.clone());
        let mut queue = PlayQueue::default();
        queue.reset(tracks);
        assert!(update_playlist_position(&mut queue, Some(&mut view), false, 0).is_none());
        for pos in 1..25 {
            assert!(update_playlist_position(&mut queue, Some(&mut view), false, pos).is_some());
            assert_eq!(view.selected, pos as usize);
        }
        let rows = ui::browse::rows(Rect::new(0, 0, 60, 12), &view, browse::ArtMode::Off, 2.0);
        assert!(rows.tracks.1.contains(&Some(24)));
        assert!(update_playlist_position(&mut queue, Some(&mut view), true, 25).is_some());
        assert_eq!(view.selected, 24);
        assert!(update_playlist_position(&mut queue, Some(&mut view), false, -1).is_none());
        assert_eq!(view.selected, 24);
    }

    #[test]
    fn a_browse_session_runs_from_the_selected_row_to_the_end() {
        let mut bv = test_view(test_songs(5));
        bv.selected = 2;
        let session = browse_session(&bv);
        assert_eq!(session.len(), 3);
        assert_eq!(session[0].primary_name(), "song 2");
        assert_eq!(session[2].primary_name(), "song 4");
    }

    #[test]
    fn a_browse_session_only_takes_the_rows_the_filter_shows() {
        // a filtered artist page used to play the *unfiltered* tail;
        // the keyboard and `go()` share this function so neither can
        // regress to that on its own.
        let mut bv = test_view(test_songs(5));
        bv.filter_query = "song 3".to_string();
        bv.clamp_selection();
        let session = browse_session(&bv);
        assert_eq!(session.len(), 1);
        assert_eq!(session[0].primary_name(), "song 3");
    }

    #[test]
    fn a_browse_session_never_plays_a_grayed_out_row() {
        let mut bv = test_view(test_songs(4));
        let id = |n: usize| match &bv.tracks[n] {
            SearchItem::Song { id, .. } => id.clone(),
            _ => unreachable!(),
        };
        bv.unavailable = [id(0), id(2)].into_iter().collect();
        assert!(browse_session(&bv).is_empty(), "the row under the cursor");
        bv.selected = 1;
        let session = browse_session(&bv);
        assert_eq!(
            session.iter().map(|t| t.primary_name()).collect::<Vec<_>>(),
            ["song 1", "song 3"],
        );
    }

    #[test]
    fn an_empty_browse_view_yields_no_session() {
        assert!(browse_session(&test_view(Vec::new())).is_empty());
    }

    fn app_with(titles: &[&str]) -> app::App {
        let mut corpus = search::Corpus::new();
        corpus.add_local_tracks(titles.iter().map(|t| LocalTrack {
            path: PathBuf::from(format!("/music/{t}.flac")),
            title: (*t).to_string(),
            artist: None,
            album: None,
            duration_secs: None,
            kind: MediaKind::Music,
        }));
        app::App::new(corpus)
    }

    #[test]
    fn the_env_mirrors_the_results_the_queue_and_the_focus() {
        let mut app = app_with(&["flatline", "hex"]);
        app.set_query("flatline");
        let mut queue = PlayQueue::default();
        queue.reset(test_songs(3));
        let env = shellsong_env(
            &app,
            &queue,
            &EnvSurface {
                focus: shellsong::Focus::BottomBar,
                browsing: false,
            },
            true,
            Duration::from_secs(7),
        );
        assert_eq!(env.query, "flatline");
        assert_eq!(env.results, vec![shellsong::Kind::Song]);
        // the whole playlist, played prefix included: that is what the
        // queue view numbers, so it is what `goto(n)` means.
        assert_eq!(env.queue_len, 3);
        assert!(!env.browsing);
        assert_eq!(env.focus, shellsong::Focus::BottomBar);
        assert_eq!(env.now, Duration::from_secs(7));
        assert!(env.search_settled);
    }

    #[test]
    fn the_env_reports_an_open_browse_view_as_browsing() {
        let app = app_with(&["flatline"]);
        let env = shellsong_env(
            &app,
            &PlayQueue::default(),
            &EnvSurface {
                focus: shellsong::Focus::Workspace,
                browsing: true,
            },
            false,
            Duration::ZERO,
        );
        assert!(env.browsing);
        assert!(!env.search_settled);
    }

    #[test]
    fn every_focus_maps_one_to_one() {
        assert_eq!(shellsong_focus(Focus::Sidebar), shellsong::Focus::Sidebar);
        assert_eq!(
            shellsong_focus(Focus::Workspace),
            shellsong::Focus::Workspace
        );
        assert_eq!(
            shellsong_focus(Focus::BottomBar),
            shellsong::Focus::BottomBar
        );
    }
}

/// `is_starred` and `album_page`, which are not shellsong wiring.
///
/// These three lived in `shellsong_wiring_tests` because that is the
/// module someone had open at the time. That is the accretion pattern
/// this repo has now recorded three times: **a module named for the
/// first thing tested in it collects whatever came next**, and the
/// name then lies about what losing the module would stop covering.
/// See docs/testing.md.
#[cfg(test)]
mod item_state_tests {
    use super::*;
    use std::path::PathBuf;
    use wim::browse::fixtures::{test_client, test_songs};
    use wim::core::{album_page, is_starred};

    #[test]
    fn starred_state_is_read_from_whichever_store_owns_the_item() {
        // `star()`/`unstar()` set a state, but `toggle_star` only
        // flips one, so the current state has to be readable first or
        // `unstar(x)` on something unstarred would star it.
        let mut favorites = favorites::Favorites::default();
        favorites.toggle("/music/hex.flac");
        let local = SearchItem::LocalMusic {
            path: PathBuf::from("/music/hex.flac"),
            title: "hex".into(),
            artist: None,
            album: None,
        };
        let other = SearchItem::LocalMusic {
            path: PathBuf::from("/music/crest.flac"),
            title: "crest".into(),
            artist: None,
            album: None,
        };
        let remote_starred: HashSet<String> = ["song-1".to_string()].into_iter().collect();
        assert!(is_starred(&local, &favorites, &remote_starred));
        assert!(!is_starred(&other, &favorites, &remote_starred));

        let songs = test_songs(3);
        assert!(is_starred(&songs[1], &favorites, &remote_starred));
        assert!(!is_starred(&songs[0], &favorites, &remote_starred));
    }

    #[test]
    fn an_album_is_never_starrable_so_it_never_reads_as_starred() {
        let album = SearchItem::Album {
            id: "a1".into(),
            name: "album".into(),
            artist: "artist".into(),
            client: test_client(),
        };
        assert!(!is_starred(
            &album,
            &favorites::Favorites::default(),
            &HashSet::new()
        ));
    }

    #[test]
    fn a_songs_page_is_its_album_when_the_corpus_knows_that_album() {
        let client = test_client();
        let mut corpus = search::Corpus::new();
        corpus.add_subsonic_search_result(
            wim::subsonic::SearchResult {
                artists: Vec::new(),
                albums: vec![wim::subsonic::Album {
                    id: "al-1".into(),
                    name: "album".into(),
                    artist: "artist".into(),
                }],
                songs: Vec::new(),
            },
            &client,
        );
        let page = album_page(&corpus, "album", &client);
        assert!(matches!(page, Some(SearchItem::Album { .. })));
        // a song whose album was never indexed has no page to open,
        // which is reported rather than faked: a `Song` carries its
        // album's name, not its id.
        assert!(album_page(&corpus, "some other album", &client).is_none());
    }

    #[test]
    fn a_song_with_a_known_album_id_opens_an_unindexed_album() {
        let client = test_client();
        let corpus = search::Corpus::new();
        let page =
            wim::core::song_album_page(&corpus, Some("al-9".into()), "album", "artist", &client);
        match page {
            Some(SearchItem::Album {
                id, name, artist, ..
            }) => {
                assert_eq!(
                    (id.as_str(), name.as_str(), artist.as_str()),
                    ("al-9", "album", "artist")
                );
            }
            other => panic!("expected an album page, got {other:?}"),
        }
    }

    #[test]
    fn a_song_with_no_known_id_falls_back_to_the_indexed_album_by_name() {
        let client = test_client();
        let mut corpus = search::Corpus::new();
        corpus.add_subsonic_search_result(
            wim::subsonic::SearchResult {
                artists: Vec::new(),
                albums: vec![wim::subsonic::Album {
                    id: "al-1".into(),
                    name: "album".into(),
                    artist: "artist".into(),
                }],
                songs: Vec::new(),
            },
            &client,
        );
        for known in [None, Some("  ".to_string())] {
            let page = wim::core::song_album_page(&corpus, known, "album", "artist", &client);
            assert!(matches!(page, Some(SearchItem::Album { ref id, .. }) if id == "al-1"));
        }
    }

    #[test]
    fn a_song_with_neither_has_no_page() {
        let client = test_client();
        let corpus = search::Corpus::new();
        assert!(wim::core::song_album_page(&corpus, None, "album", "artist", &client).is_none());
    }
}

#[cfg(test)]
mod video_wiring_tests {
    use super::*;

    /// Mapped from the file extension at scan time, never from mpv, so
    /// the extension list is the real definition of "video" here.
    #[test]
    fn the_video_extensions_classify_as_video() {
        for ext in ["mp4", "mkv", "webm", "MKV"] {
            assert_eq!(
                library::classify(ext),
                Some(library::MediaKind::Video),
                "{ext}"
            );
        }
        assert_eq!(
            library::classify("flac"),
            Some(library::MediaKind::Music),
            "music must not classify as video"
        );
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    /// `: view(suggestions)` installs the pane and takes focus even
    /// with nothing to suggest (a cold or empty corpus), so every move
    /// below is one keypress away from that. The clamp this rule
    /// replaced took `0..=-1` and aborted the process on `: down()`,
    /// and `: bottom()` wrote usize::MAX into the cursor.
    #[test]
    fn an_empty_list_has_nowhere_to_move_to() {
        assert_eq!(step_in_list(0, 0, SelectStep::By(1)), 0);
        assert_eq!(step_in_list(0, 0, SelectStep::By(-1)), 0);
        assert_eq!(step_in_list(0, 0, SelectStep::Top), 0);
        assert_eq!(step_in_list(0, 0, SelectStep::Bottom), 0);
    }

    #[test]
    fn a_step_stops_at_each_end_rather_than_wrapping() {
        assert_eq!(step_in_list(1, 3, SelectStep::By(1)), 2);
        assert_eq!(step_in_list(2, 3, SelectStep::By(1)), 2);
        assert_eq!(step_in_list(1, 3, SelectStep::By(-1)), 0);
        assert_eq!(step_in_list(0, 3, SelectStep::By(-1)), 0);
        assert_eq!(step_in_list(0, 3, SelectStep::Bottom), 2);
        assert_eq!(step_in_list(2, 3, SelectStep::Top), 0);
        // a page jump lands on the end it ran into, not past it.
        assert_eq!(step_in_list(0, 3, SelectStep::By(10)), 2);
        assert_eq!(step_in_list(2, 3, SelectStep::By(-10)), 0);
    }

    /// A cursor can outlive the list it pointed into (a suggestion
    /// pane reopened over a smaller corpus, a queue that shrank), so
    /// the arithmetic has to hold at the extremes rather than wrap
    /// through an `as i64` cast.
    #[test]
    fn a_cursor_past_the_end_comes_back_to_the_last_row() {
        assert_eq!(step_in_list(9, 3, SelectStep::By(1)), 2);
        assert_eq!(step_in_list(usize::MAX, 4, SelectStep::By(1)), 3);
        assert_eq!(step_in_list(usize::MAX, 4, SelectStep::By(-1)), 3);
        assert_eq!(step_in_list(0, 4, SelectStep::By(i32::MIN)), 0);
        assert_eq!(step_in_list(0, 4, SelectStep::By(i32::MAX)), 3);
    }

    /// Both the sleep timer's fade and the settings menu read this,
    /// and a hand-written `crossfade_seconds` reaches it unfiltered:
    /// `Duration::from_secs_f64` aborts the process on a negative,
    /// `nan` or `inf` value, all three of which toml parses happily.
    #[test]
    fn a_fade_span_holds_for_any_value_a_config_can_carry() {
        assert_eq!(fade_span(3.0), Duration::from_secs_f64(3.0));
        let lo = Duration::from_secs_f64(config::CROSSFADE_MIN);
        let hi = Duration::from_secs_f64(config::CROSSFADE_MAX);
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            let got = fade_span(bad);
            assert!(got >= lo && got <= hi, "crossfade_seconds = {bad}");
        }
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    /// The live curve is saved wherever it changed, not only from the
    /// eq menu.
    ///
    /// `persist_eq` was reachable from three sites, all inside the eq
    /// menu's own key block, so `e` to cycle the eq and `: eq(rock)`
    /// were audible now and gone next launch while the identical
    /// change made in the menu persisted. the detector is a
    /// comparison rather than a flag each path sets, which is what
    /// covers a route nobody has written yet.
    #[test]
    fn a_changed_live_curve_differs_from_what_config_holds() {
        let mut cfg = config::Config::default();
        let mut app = app::App::new(search::Corpus::new());
        let saved = eq::CustomPresets::default();

        // in step to begin with, so nothing is written on an idle
        // frame; that is what keeps this off the per-frame budget.
        persist_eq(&mut cfg, &app, &mut Notifications::default());
        assert_eq!(
            (cfg.eq_preset.clone(), cfg.eq_gains),
            eq::persisted(app.eq_source, app.eq_gains, &saved),
            "a frame that changed nothing must not look like a change"
        );

        // what `e` does: a different built-in curve.
        app.eq_source = Some(eq::Source::Builtin(2));
        app.eq_gains = eq::PRESETS[2].gains;
        assert_ne!(
            (cfg.eq_preset.clone(), cfg.eq_gains),
            eq::persisted(app.eq_source, app.eq_gains, &saved),
            "cycling the eq has to read as a change, or it is lost on restart"
        );

        // and once saved they agree again, so one write settles it
        // rather than retrying every frame.
        persist_eq(&mut cfg, &app, &mut Notifications::default());
        assert_eq!(
            (cfg.eq_preset.clone(), cfg.eq_gains),
            eq::persisted(app.eq_source, app.eq_gains, &saved)
        );
    }

    /// The loop has to actually compare *and* save, or the test above
    /// pins a rule nothing applies. Reads the source: the frame needs
    /// a terminal and a player.
    ///
    /// Searches only the code **above the test modules**. The first
    /// version scanned the whole file for a literal that this test
    /// also contains, so it could never fail: deleting the loop's
    /// comparison outright left it green. That is the
    /// assertion-that-cannot-fail shape recorded elsewhere in this
    /// repo, and I wrote one.
    #[test]
    fn the_loop_persists_a_curve_that_drifted_from_config() {
        let src = include_str!("main.rs");
        let code = &src[..src.find("\n#[cfg(test)]").expect("a test module")];

        let at = code
            .find("eq::persisted(app.eq_source, app.eq_gains")
            .expect("the per-frame comparison is gone, so only the eq menu saves");
        let region = &code[at..(at + 500).min(code.len())];
        assert!(
            region.contains("!= live"),
            "it computes the live curve and never compares it:\n{region}"
        );
        assert!(
            region.contains("persist_eq(&mut cfg, &app, &mut notifications)"),
            "it compares and never saves:\n{region}"
        );
    }

    /// Prints the three refusals as the notification area shows them,
    /// because the wording *is* the feature here. Run with
    /// `cargo test --bin wim eyeball_suggestions -- --nocapture`.
    #[test]
    fn eyeball_suggestions_refusals() {
        let mut app = app::App::new(search::Corpus::new());
        let mut rows = Vec::new();

        app.scanning_library = true;
        rows.push(("cold, scanning", empty_suggestions_reason(&app)));
        app.scanning_library = false;
        app.syncing_servers = true;
        rows.push(("cold, connecting", empty_suggestions_reason(&app)));
        app.syncing_servers = false;
        rows.push(("cold, idle", empty_suggestions_reason(&app)));
        app.corpus.add_local_tracks([library::LocalTrack {
            path: std::path::PathBuf::from("/music/a.flac"),
            title: "a".into(),
            artist: None,
            album: None,
            duration_secs: None,
            kind: library::MediaKind::Music,
        }]);
        rows.push(("library, no history", empty_suggestions_reason(&app)));

        println!("--- view(suggestions) when there is nothing to show");
        for (case, said) in &rows {
            println!("  {case:<20} [x] {said}");
        }
        // the floor: each case says something different, or one of
        // them is the wrong message.
        let texts: Vec<&String> = rows.iter().map(|(_, t)| t).collect();
        for (i, a) in texts.iter().enumerate() {
            for b in texts.iter().skip(i + 1) {
                assert_ne!(a, b, "two cases give the same answer");
            }
        }
        // and none may be so long the notification box has to cut it.
        for (case, said) in &rows {
            assert!(
                wim::ui::textfit::width(said) <= 72,
                "{case}: {} cells, too long for a box: {said}",
                wim::ui::textfit::width(said)
            );
        }
    }

    /// The refusal is wired at **every** entry point, not just
    /// written.
    ///
    /// Removing the `total == 0` check left every message test above
    /// green, which is the pattern this repo keeps hitting: the
    /// function is pinned and the call site that matters is not. These
    /// need a live mpv and the whole host state, so this reads the
    /// source, the same technique `track_started` and
    /// `Snapshot::capture` use for the same reason.
    ///
    /// Two entry points, which is how the bug got in: `view
    /// (suggestions)` refused and the `R` key installed the pane
    /// anyway, so the dead end one path had fixed was still reachable
    /// from the other. The rule is `suggestions_or_reason` now and
    /// both have to go through it.
    #[test]
    fn every_entry_point_refuses_before_it_installs_the_pane() {
        let src = include_str!("main.rs");
        let code = &src[..src.find("\n#[cfg(test)]").expect("a test module")];

        // the rule itself has to be the empty case.
        let at = code
            .find("fn suggestions_or_reason(")
            .expect("the shared rule is gone, so the two paths can disagree again");
        let rule = &code[at..(at + 400).min(code.len())];
        assert!(
            rule.contains("count(&built) == 0") && rule.contains("empty_suggestions_reason"),
            "the rule no longer refuses the empty case with a reason:\n{rule}"
        );

        // the shellsong path.
        let at = code
            .find("ViewTarget::Suggestions => {")
            .expect("the arm moved or was renamed");
        let arm = &code[at..];
        let end = arm
            .find("\n        ViewTarget::")
            .expect("an unterminated arm");
        let arm = &arm[..end];
        let refusal = arm
            .find("suggestions_or_reason(")
            .expect("the arm installs the pane without the shared rule");
        let install = arm
            .find("*surf.suggestions = Some(")
            .expect("the arm no longer installs the pane");
        assert!(
            refusal < install,
            "the refusal has to come first, or the pane is already up:\n{arm}"
        );

        // and the key path, which is the one that used to skip it.
        let at = code
            .find("keymap.get(KeyAction::OpenSuggestions)")
            .expect("the suggestions key is unbound");
        let press = &code[at..(at + 1400).min(code.len())];
        assert!(
            press.contains("suggestions_or_reason("),
            "the key installs the pane at zero rows again:\n{press}"
        );
    }

    /// Three different situations, three different answers.
    ///
    /// `view(suggestions)` used to install the pane and take focus at
    /// zero rows, so j/k and enter did nothing and esc was the only
    /// key that worked. It refuses now, and a refusal that does not
    /// say what to do instead is barely better than the dead end.
    #[test]
    fn an_empty_suggestions_pane_says_which_of_the_three_reasons_it_is() {
        let mut app = app::App::new(search::Corpus::new());

        app.scanning_library = true;
        assert_eq!(
            empty_suggestions_reason(&app),
            "scanning local library...",
            "mid-scan the answer is wait, not a complaint about the library"
        );

        app.scanning_library = false;
        let said = empty_suggestions_reason(&app);
        assert!(said.contains("library_paths"), "{said}");
        assert!(said.contains("navidrome"), "and the other way in: {said}");

        // a corpus with something in it is the only case that is
        // actually about suggestions.
        app.corpus.add_local_tracks([library::LocalTrack {
            path: std::path::PathBuf::from("/music/a.flac"),
            title: "a".into(),
            artist: None,
            album: None,
            duration_secs: None,
            kind: library::MediaKind::Music,
        }]);
        let said = empty_suggestions_reason(&app);
        assert!(
            said.contains("what you play"),
            "it has to name what suggestions are built from: {said}"
        );
        assert!(
            !said.contains("library_paths"),
            "the library is fine; do not blame it: {said}"
        );
    }

    #[test]
    fn loading_message_names_whatever_is_still_in_flight() {
        assert_eq!(loading_message(true, true), Some("loading library..."));
        assert_eq!(
            loading_message(true, false),
            Some("scanning local library...")
        );
        assert_eq!(
            loading_message(false, true),
            Some("connecting to navidrome...")
        );
    }

    #[test]
    fn loading_message_is_none_once_both_sources_have_reported() {
        assert_eq!(
            loading_message(false, false),
            None,
            "with nothing pending, an empty corpus really is empty"
        );
    }

    #[test]
    fn loading_messages_fit_a_narrow_sidebar() {
        for (scanning, syncing) in [(true, true), (true, false), (false, true)] {
            let msg = loading_message(scanning, syncing).unwrap();
            assert!(msg.len() <= 30, "{msg:?} would be truncated in the sidebar");
        }
    }
}

/// The profile manager's delete, whose one flag needs a terminal and a
/// key press to reach any other way.
#[cfg(test)]
mod profile_delete_tests {
    /// Deleting a profile has to settle `syncing_servers` itself.
    ///
    /// It used to be cleared as a side effect of the in-flight sync
    /// answer arriving; `catalog::sync_loop` now discards an answer for
    /// a profile that was deleted mid-pass, which is the right fix and
    /// takes that side effect with it. Deleting the only profile while
    /// its first pass is in flight, with an empty local corpus, then
    /// left the sidebar on "connecting to navidrome..." with nothing
    /// ever coming.
    #[test]
    fn deleting_a_profile_settles_the_syncing_flag() {
        let src = include_str!("main.rs");
        let code = &src[..src.find("\n#[cfg(test)]").expect("a test module")];
        // bounded by two unique markers rather than a character
        // count: a fixed window large enough to clear the eleven-line
        // comment also reached the arm below, which has its own
        // `is_empty()`, so removing the assignment left the guard
        // green. this span holds the assignment and nothing else.
        let start = code
            .find("nm.forget_status_at(nm.selected);")
            .expect("the profile delete moved or was renamed");
        let rest = &code[start..];
        let end = rest
            .find("config::save_or_warn")
            .expect("the delete no longer saves the config");
        let between = &rest[..end];
        assert!(
            between.contains("app.syncing_servers"),
            "the delete leaves the sidebar waiting on a sync that was discarded:\n{between}"
        );
    }
}

#[cfg(test)]
mod native_video_tests {
    #[test]
    fn mpv_owns_video_output_and_wim_advertises_the_controls() {
        let src = include_str!("main.rs");
        assert!(src.contains("VIDEO PLAYING IN SEPARATE MPV WINDOW · {} OPEN · {} FULLSCREEN"));
        assert!(src.contains("open / focus mpv video window"));
        assert!(src.contains("fullscreen\", serde_json::json!(!fullscreen)"));
    }
}

/// The settings menu's video rows, whose wiring needs a terminal and a
/// key press to reach any other way.
#[cfg(test)]
mod settings_field_tests {
    /// The adjust keys match on the named field. They matched on the
    /// selected index before, so inserting a row (which this slice
    /// did, twice) moved every adjuster below it onto the wrong
    /// setting with nothing to catch it.
    #[test]
    fn the_adjust_keys_are_keyed_on_the_field_not_the_index() {
        let src = include_str!("main.rs");
        let code = &src[..src.find("\n#[cfg(test)]").expect("a test module")];
        assert!(
            !code.contains("settings_menu_selected =="),
            "an adjuster is still keyed on a row number"
        );
        assert!(code.contains("settings_field() == SettingsField::"));
    }
}

#[cfg(test)]
mod video_ui_tests {
    #[test]
    fn video_status_card_reserves_a_picture_area_without_rendering_frames() {
        let src = include_str!("main.rs");
        let code = &src[..src.find("\n#[cfg(test)]").expect("a test module")];
        assert!(code.contains("video: now_playing_is_video(&now_playing)"));
        assert!(!code.contains("framesource"));
        assert!(!code.contains("ascii.paint"));
    }
}

/// Rebuilding a saved queue, which is deferred past the first frame
/// because every path in it costs a stat.
#[cfg(test)]
mod saved_queue_tests {
    use super::*;

    fn music(path: &str) -> SearchItem {
        SearchItem::LocalMusic {
            path: std::path::PathBuf::from(path),
            title: "t".into(),
            artist: None,
            album: None,
        }
    }

    /// A file that has gone since the session was saved is counted,
    /// not dropped: a queue that silently comes back short is the bug
    /// `append_resolved` already had once, and the count is what the
    /// user is told.
    #[test]
    fn a_path_that_no_longer_resolves_is_counted_not_dropped() {
        let paths = ["/a.flac", "/gone.flac", "/b.flac"].map(String::from);
        let (items, lost) =
            resolve_saved_paths(paths.into_iter(), |p| (p != "/gone.flac").then(|| music(p)));
        assert_eq!(lost, 1);
        assert_eq!(items.len(), 2, "the survivors still queue");
    }

    /// Order is the queue: a saved queue that comes back reordered is
    /// not the queue that was saved.
    ///
    /// The saved order here is deliberately **not** sorted. The first
    /// version of this test used `1, x, 2, 3`, whose survivors are the
    /// same either way, so sorting the paths passed it; the mutation
    /// caught the test, not the code.
    #[test]
    fn the_survivors_keep_the_saved_order() {
        let paths = ["/3.flac", "/x.flac", "/1.flac", "/2.flac"].map(String::from);
        let (items, lost) =
            resolve_saved_paths(paths.into_iter(), |p| (!p.contains('x')).then(|| music(p)));
        assert_eq!(lost, 1);
        let got: Vec<String> = items
            .iter()
            .map(|i| match i {
                SearchItem::LocalMusic { path, .. } => path.to_string_lossy().into_owned(),
                _ => unreachable!("the resolver only makes music here"),
            })
            .collect();
        assert_eq!(got, vec!["/3.flac", "/1.flac", "/2.flac"]);
    }

    /// Nothing saved is no work and nothing reported.
    #[test]
    fn an_empty_saved_queue_loses_nothing() {
        let (items, lost) = resolve_saved_paths(std::iter::empty(), |p| Some(music(p)));
        assert!(items.is_empty());
        assert_eq!(lost, 0);
    }

    #[derive(Default)]
    struct FakePlayer {
        playlist: std::cell::RefCell<Vec<String>>,
        calls: std::cell::RefCell<Vec<String>>,
        batches: std::cell::RefCell<Vec<usize>>,
        fail_move: bool,
    }

    impl StartupPlayer for FakePlayer {
        fn command(&self, args: &[serde_json::Value]) -> anyhow::Result<serde_json::Value> {
            let name = args[0].as_str().unwrap();
            self.calls.borrow_mut().push(name.to_string());
            if name == "loadfile" {
                let path = args[1].as_str().unwrap();
                if path.contains("rejected") {
                    anyhow::bail!("rejected fixture");
                }
                if args[2] == "replace" {
                    self.playlist.borrow_mut().clear();
                }
                self.playlist.borrow_mut().push(path.to_string());
            } else if name == "playlist-move" {
                if self.fail_move {
                    anyhow::bail!("move refused");
                }
                let from = args[1].as_u64().unwrap() as usize;
                let to = args[2].as_u64().unwrap() as usize;
                let mut playlist = self.playlist.borrow_mut();
                let item = playlist.remove(from);
                playlist.insert(to, item);
            }
            Ok(serde_json::Value::Null)
        }

        fn command_batch(
            &self,
            cmds: &[Vec<serde_json::Value>],
        ) -> Vec<anyhow::Result<serde_json::Value>> {
            self.batches.borrow_mut().push(cmds.len());
            cmds.iter().map(|cmd| self.command(cmd)).collect()
        }

        fn observe_playback(&self) -> anyhow::Result<()> {
            self.calls.borrow_mut().push("observe".into());
            Ok(())
        }
    }

    fn restore_request(shuffle: bool, items: &[&str]) -> StartupPlayback {
        StartupPlayback {
            first: Some(music("/first.flac")),
            first_path: None,
            position: Some(12.0),
            items: items.iter().map(|path| music(path)).collect(),
            paths: Vec::new(),
            cache: Arc::new(Mutex::new(cache::CacheIndex::default())),
            shuffle,
        }
    }

    fn queue_paths(queue: &PlayQueue) -> Vec<String> {
        queue
            .entries()
            .iter()
            .map(|item| match item {
                SearchItem::LocalMusic { path, .. } => path.to_string_lossy().into_owned(),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn restoration_batches_appends_and_keeps_only_successful_replies() {
        let player = FakePlayer::default();
        let result = restore_startup(
            &player,
            restore_request(false, &["/three.flac", "/rejected.flac", "/one.flac"]),
        );
        assert_eq!(result.lost, 1);
        assert!(result.first.is_some());
        assert_eq!(
            queue_paths(&result.queue),
            vec!["/first.flac", "/three.flac", "/one.flac"]
        );
        assert_eq!(queue_paths(&result.queue), *player.playlist.borrow());
        assert_eq!(*player.batches.borrow(), vec![2, 3]);
        let calls = player.calls.borrow();
        assert_eq!(calls.last().unwrap(), "observe");
        assert!(
            calls.iter().position(|call| call == "seek").unwrap()
                < calls.iter().rposition(|call| call == "loadfile").unwrap()
        );
    }

    #[test]
    fn refused_shuffle_move_restores_the_mirrored_order() {
        let player = FakePlayer {
            fail_move: true,
            ..FakePlayer::default()
        };
        let result = restore_startup(&player, restore_request(true, &["/a.flac", "/b.flac"]));
        assert_eq!(result.lost, 0);
        assert_eq!(
            queue_paths(&result.queue),
            vec!["/first.flac", "/a.flac", "/b.flac"]
        );
        assert_eq!(queue_paths(&result.queue), *player.playlist.borrow());
        assert!(player
            .calls
            .borrow()
            .iter()
            .any(|call| call == "playlist-move"));
    }
}

#[cfg(test)]
mod browse_visibility_tests {
    use super::*;

    #[test]
    fn opening_a_browse_result_reveals_and_focuses_it_over_active_playback() {
        let mut focus = Focus::Sidebar;
        let mut player_minimized = false;
        focus_open_browse(&mut focus, &mut player_minimized);
        assert_eq!(focus, Focus::Workspace);
        assert!(player_minimized);
    }
}

#[cfg(test)]
mod clean_paste_tests {
    use super::clean_paste;

    #[test]
    fn field_paste_loses_newlines_controls_and_edge_space() {
        assert_eq!(clean_paste("  hunter2\r\n"), "hunter2");
        assert_eq!(clean_paste("a\x1bb"), "ab");
        assert_eq!(clean_paste("my pass word"), "my pass word");
    }
}

#[cfg(test)]
mod connectivity_report_tests {
    use super::*;
    use wim::config::NavidromeConfig;
    use wim::navmanager::ConnectionStatus;

    fn server(url: &str) -> NavidromeConfig {
        NavidromeConfig {
            url: url.into(),
            username: "u".into(),
            password: Some("p".into()),
            password_file: None,
            max_bitrate_kbps: None,
            transcode_format: None,
        }
    }

    #[test]
    fn two_profiles_on_one_url_each_get_their_own_status() {
        let mut other = server("http://same");
        other.username = "second".into();
        let servers = [server("http://same"), other];
        let report = vec![
            (
                "http://same".to_string(),
                "u".to_string(),
                Some(ConnectionStatus::Online),
            ),
            (
                "http://same".to_string(),
                "second".to_string(),
                Some(ConnectionStatus::ConfigurationIssue),
            ),
        ];
        let mut nm = NavManager::new();
        let mut notifications = Notifications::default();
        apply_connectivity(report, &servers, Some(&mut nm), &mut notifications);
        assert_eq!(
            nm.connection_status,
            vec![
                Some(ConnectionStatus::Online),
                Some(ConnectionStatus::ConfigurationIssue)
            ]
        );
    }

    #[test]
    fn statuses_follow_the_url_not_the_position_when_the_list_changed() {
        // checked as [a, b], but a was removed while the checks ran
        let report = vec![
            (
                "http://a".to_string(),
                "u".to_string(),
                Some(ConnectionStatus::Online),
            ),
            (
                "http://b".to_string(),
                "u".to_string(),
                Some(ConnectionStatus::Unreachable),
            ),
        ];
        let servers = [server("http://b")];
        let mut nm = NavManager::new();
        nm.message = CHECKING_SERVERS.into();
        let mut notifications = Notifications::default();
        apply_connectivity(report, &servers, Some(&mut nm), &mut notifications);
        assert_eq!(
            nm.connection_status,
            vec![Some(ConnectionStatus::Unreachable)]
        );
        assert!(nm.message.is_empty());
        assert_eq!(notifications.history().count(), 1);
    }
}

#[cfg(test)]
mod followed_artists_tests {
    use super::*;

    /// The same artist is resolved once per server per online period,
    /// and matching is case-insensitive so `Bladee` and `bladee` in the
    /// config (or in the drain) do not double up.
    #[test]
    fn a_pair_resolves_once_whatever_the_case() {
        let mut f = FollowedArtists::default();
        assert!(f.claim("Bladee", "https://a"));
        assert!(!f.claim("bladee", "https://a"));
        assert!(!f.claim("BLADEE", "https://a"));
        // but the same artist on another server is its own resolution
        assert!(f.claim("Bladee", "https://b"));
    }

    /// A server that failed is unknown again: its pairs must resolve
    /// afresh whenever it comes back, and its answers no longer count
    /// towards the warn-once below.
    #[test]
    fn a_failed_server_resolves_again_when_it_returns() {
        let mut f = FollowedArtists::default();
        assert!(f.claim("Bladee", "https://a"));
        assert!(f.claim("Ecco2k", "https://b"));
        f.forget_server("https://a");
        assert!(f.claim("Bladee", "https://a"), "not claimable again");
        assert!(
            !f.claim("Ecco2k", "https://b"),
            "the other server forgot too"
        );
    }

    /// The "no configured server lists this artist" warning waits until
    /// every configured server has answered and none had the artist,
    /// and is said exactly once.
    #[test]
    fn the_missing_artist_warning_waits_for_every_server_and_says_it_once() {
        let mut f = FollowedArtists::default();
        assert!(
            !f.note_answer("Bladee", "https://a", false, 2),
            "one server left"
        );
        assert!(
            f.note_answer("Bladee", "https://b", false, 2),
            "all answered, none had it"
        );
        assert!(
            !f.note_answer("Bladee", "https://b", false, 2),
            "said twice"
        );
    }

    /// A server that has the artist silences the warning however many
    /// others missed it.
    #[test]
    fn one_server_listing_the_artist_silences_the_warning() {
        let mut f = FollowedArtists::default();
        assert!(!f.note_answer("Bladee", "https://a", true, 2));
        assert!(!f.note_answer("Bladee", "https://b", false, 2));
    }

    /// And a retry after a failure gets a fresh warning decision, but
    /// never a second warning for the same artist.
    #[test]
    fn a_retry_after_a_failure_never_warns_twice() {
        let mut f = FollowedArtists::default();
        assert!(
            f.note_answer("Bladee", "https://a", false, 1),
            "the first round warns"
        );
        f.forget_server("https://a");
        assert!(
            !f.note_answer("Bladee", "https://a", false, 1),
            "warned again"
        );
        assert!(
            f.note_answer("Ecco2k", "https://a", false, 1),
            "the retry still makes fresh decisions"
        );
    }
}
