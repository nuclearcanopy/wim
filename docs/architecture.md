# architecture

technical design decisions and why they were made. read this before
touching the areas it covers; the one-line comments in code point back
here rather than repeating the reasoning inline.

## mpv via json ipc, not libmpv

`src/mpv.rs` spawns `mpv --idle --input-ipc-server=<socket>` and talks
newline-delimited json over a unix socket, instead of linking libmpv via
FFI (the `libmpv`/`libmpv2` crates).

why: no pkg-config/C headers needed at build time, which keeps the nix
packaging story simple (just `mpv` as a runtime dep, nothing to find at
build time). it's also exactly how most external mpv controllers
(mpv-mpris, various mpv remotes) are built; a well-trodden path, not a
workaround.

the reader thread demuxes two kinds of messages on the same socket:
request replies (matched by `request_id`) and async events
(`property-change`, `end-file`, ...), dispatched to different channels so
callers awaiting a specific command's reply never see event noise.

one detail worth stating, because getting it wrong looks exactly like a
stale cache: a `property-change` for a property that has *become
unavailable* (af cleared, playback stopped) carries no `data` key at
all, not a `data: null`. requiring the key dropped precisely the event
that says "this reading is gone", so the last one stood forever. the
reader coerces a missing `data` to `Value::Null`, which every folder
already reads as "no value".

## nothing on the render path waits for mpv

`get_property` is a blocking request/reply round trip; measured at
~1.5ms on a warm local socket. at display refresh rate that is the
frame budget, so the rule is: the render path reads state, it never
asks for it.

- everything the render path reads is `observe_property`'d and folded
  into `mpv::Playback` by `apply`: position, duration, pause, and the
  level meter's `astats` RMS tap. one pipelined round trip at startup,
  none per frame.
- the level tap's property path is `af-metadata/<label>/...` where
  `<label>` must be **mpv's own filter label**
  (`af=@wimlevel:lavfi=[...]`), not a label written inside the lavfi
  graph (`lavfi=[astats@wimlevel=...]`). the second spelling resolves
  nothing at all, which is how the meter spent a release dead while
  still paying a round trip per frame to learn nothing.
- mpv pushes that tap ~20/s while audio flows and simply stops pushing
  when it doesn't (pause), so a reading is only believed for
  `LEVEL_FRESH_FOR` (300ms) past when it landed; past that the meter
  falls back to its idle breathe. that horizon is the whole staleness
  story, since stop and af-clear both push an explicit "no value".
- per-frame *writes* (the crossfade and shellsong volume ramps) use
  `command_nowait`: the reply is the only cost, the next frame's value
  supersedes this one, and mpv applies one connection's commands in
  order so the ramp's last write still wins.
- several properties that have to be set together (`observe_playback`,
  `set_subtitle_style`) go through `command_batch`, which writes them
  all and then collects every reply: one round trip's latency for the
  batch instead of one each. the subtitle menu fires its seven on every
  keypress.

## video playback

Wim's mpv process owns native video playback and opens a normal GPU-backed
window for video items; music items disable the video track. Wim does not
decode or render video frames. Both apps use mpv's playlist and IPC state,
so queue/transport status remains coherent while mpv owns the picture.
Fullscreen is controlled through mpv's `fullscreen` property, and the
remappable `open_video_player` action asks mpv to show its native window.
See `docs/video.md` for the user-facing behavior.
## strictly monochrome ui

every color anywhere in the ui is `Color::Rgb(v, v, v)` via
`src/theme.rs`'s `shade()`/`lerp_shade()` helpers. no hues, ever. this is
an explicit, non-negotiable aesthetic choice, not a limitation of the
tooling; state (errors, selection, emphasis) is conveyed via brightness,
weight, and modifiers instead of color.

album art is the one sanctioned exception, authorised by the maintainer
directly: the `ascii-color` and `full-color` modes show the cover in its
own color (see below). it is image data, not ui chrome. nothing else on
screen may carry a hue, and `ascii-bw`/`full-bw` stay grey.

## no stock ratatui widgets

`Block`/`Paragraph`/`List` with default borders produce the generic
"boxes everywhere" tui look. ratatui itself doesn't force that; it's
just a cell buffer (`Buffer`) you can paint however you want, with full
rgb/truecolor per cell and no forced borders. every widget in `src/ui/`
implements `Widget::render` by writing cells directly
(`buf.cell_mut((x, y))`), never composing the stock widgets. see
`src/ui/banner.rs` for the reference pattern: a custom glyph grid with an
animated brightness sweep, built on ratatui's buffer/terminal/input
plumbing (resize handling, double-buffering/diffing, crossterm input)
without touching its widget library.

## album art: four modes

two independent choices: who draws the picture, and whether it has color.
`config.album_art` (and `i`, which cycles) names the result rather than
the protocol:

- `ascii-bw`, `ascii-color`: wim's own rasterizer, `src/ui/raster.rs`.
  the sixteen 2x2 block glyphs, two samples per cell on each axis, so it
  carries twice the horizontal detail a half-block renderer does. needs
  nothing from the terminal. `ascii-bw` goes through `theme::shade`;
  `ascii-color` emits each cell's two groups as the cover's own rgb
  (`raster::Tone`), grouped by the same glyph mask so the colors and the
  glyph describe one split.
- `full-bw`, `full-color`: a real inline graphics protocol
  (sixel/kitty/iterm2) through `ratatui-image`, overlaid by main.rs on
  the rect the widget left empty. `full-bw` greyscales the image before
  the protocol encodes it, so the protocol's resize/encode cache holds
  the already-greyscaled picture; the mode is therefore part of the
  protocol cache key alongside the cover.
- `auto`: the best available, i.e. `full-color` where a real protocol
  exists and `ascii-color` where none does.
- `off`: no panel at all, the track list gets the full width.

the capability test is the *protocol*, never whether a `Picker` exists.
`Picker::from_query_stdio` falls back to `ProtocolType::Halfblocks` when
the terminal answers nothing at all, so `picker.is_some()` is true
everywhere; believing it meant alacritty rendered ratatui-image's
coloured half-blocks and called it real art, at half the rasterizer's
horizontal resolution. `main::has_real_protocol` accepts only
sixel/kitty/iterm2, a `full-*` mode on a terminal without one falls back
to the matching ascii mode and says so once, and `i` steps straight past
the full modes there rather than cycling into a blank pane.

pre-rename config values still parse as aliases: `blocks` is `ascii-bw`,
and `sixel`/`kitty`/`iterm2` are `full-color`.

## startup: render while the backend starts

The first screen does not wait for mpv's socket, play-history parsing,
cache accounting, or the persisted server catalog. Those tasks overlap
the UI; cached rows and scan results are merged in bounded batches. Search
editing remains responsive, while playback commands are retained until the
player and the data they require are ready. The cache budget is initialized
before playback or downloads can use it.

- **local library scan** (`library::spawn_scan`): a tag read
  (`Probe::read`) per music file, the biggest cost of all; runs on its
  own thread, reads tags across a pool sized to the machine, and sends
  batches of tracks over a channel the main loop drains next to
  `sync_rx`. the channel disconnecting is how "scan finished" is
  reported. `library::TagIndex` caches `path -> (mtime, tags)` under the
  cache dir, so a warm start is a `stat` pass with no tag parsing at
  all.
- **navidrome** (`spawn_background_sync`): every configured server is
  connected by the sync thread, which now fetches first and waits
  `AUTO_SYNC_INTERVAL` afterwards. this used to be a synchronous
  ping + catalog + starred-songs fetch per server before the first
  frame, so a stalled server held the ui at a black screen for as long
  as it stalled.
- **restored queue**: path resolution, ordered mpv appends, and observer
  registration run on a worker. The UI installs the mirrored queue only
  after individual replies arrive, retaining only successful appends.
- **subtitle auto-fetch** (`fire_subtitle_fetch`): two network
  round-trips, on a thread that reports the written file back over a
  channel; the main thread calls `sub_add`, since the `Mpv` handle
  isn't `Send`.

an empty corpus therefore means "still loading" for the first moment of
a session, which the results pane says outright
(`main::loading_message`) instead of claiming an empty library.
Startup and runtime diagnostics are compiled out unless the explicit
`dev-telemetry` Cargo feature is enabled. During development,
`cargo run --features dev-telemetry --bin wim` enables the trace module;
`WIM_STARTUP_TRACE=1` prints startup marks and `WIM_DIAGNOSTICS_FILE`
enables redacted runtime events. Default builds do not inspect either
environment variable, write a diagnostics file, or construct event fields.

## search: two signals, not one

`src/search.rs` merges two independent matching passes into one ranked
list, because they catch different failure modes:

1. **nucleo-matcher subsequence fuzzy score**; fast, handles
   substrings/skips/case well. catches typos where the letters are still
   in the right relative order (e.g. a dropped letter).
2. **damerau-levenshtein edit-distance fallback** (`strsim` crate),
   computed per word in the haystack; catches genuine transposition
   typos where the letters are *not* in subsequence order (e.g. two
   adjacent letters swapped), which a pure subsequence matcher cannot
   match at all no matter how fuzzy its scoring is.

an item matches if *either* signal fires. the budget for the
edit-distance fallback (`edit_distance_budget()`) scales with query
length; deliberately generous, because a missed result is worse than
an occasional over-eager match. see `docs/features.md` for the product
reasoning (why typo tolerance isn't optional here).

the corpus is a flat `Vec<SearchItem>` spanning local music, local
video, and every navidrome entity type (artist/album/song/playlist):
one index, one ranked list, not per-source silos rendered next to each
other.

## subsonic: hand-rolled client

`src/subsonic.rs` talks to navidrome's subsonic-compatible api directly
over `ureq`, rather than using an existing subsonic crate; the
available ones are unmaintained or incomplete, and the actual surface
needed (ping, search3, playlists, stream urls) is small. token auth
follows the spec exactly: `t = md5(password + salt)` with a fresh random
`s` per request, so the plaintext password itself never goes out on the
wire (independent of tls).

## config: file-first, nix-declarative on top

`src/config.rs` always reads a single toml file
(`$XDG_CONFIG_HOME/wim/config.toml`). the home-manager module
(`nix/home-manager.nix`, flake `homeManagerModules.default`) doesn't
introduce a second config path; it just *writes that same file*
declaratively from nix options (`mutableConfig = true` leaves it
user-writable, seeded once and then owned by the app), so hand-edited
and nix-managed config are indistinguishable to the app. credentials use a
`password_file` option (a path, compatible with agenix) rather than an
inline nix option value, since nix store paths are world-readable and a
plaintext password embedded in a derivation would leak to every local
user.

## the queue is mpv's playlist

there is one queue and mpv owns it. `src/playqueue.rs`'s `PlayQueue` is
not a second copy of it; it's a map from an mpv playlist index to the
`SearchItem` that index was built from, which mpv can't hold itself
(it has no title/artist/album art for a remote stream url). the
invariant is written at the top of that module: `entries` is mpv's
playlist, same items in the same order, and `pos` is the index mpv
reports it is playing.

so "what's playing" is *resolved*, never guessed: `playlist-pos` and
`idle-active` are `observe_property`'d (`Mpv::observe_playback`) and
every display, the scrobbler and the download trigger read whatever
the last reported index resolves to. the previous design inferred the
position by counting `end-file` events, which is what showed the wrong
track: `loadfile replace` emits an end-file for the track it *evicts*,
so starting anything new mid-playback counted a phantom advance and
left the whole app one track ahead of mpv for the rest of the session.
an absolute index can't drift that way; a notification that never
arrives only delays the next correction.

mpv's playlist and the index map are only ever written together, by
`main::load_playlist`, `main::enqueue_track` and
`main::resync_upcoming`. every play, queue, shuffle, back and loop-all
restart goes through one of those three. `loop all` is the one thing
mpv has no concept of, so `PlayQueue::session` keeps the list to
restart from; it is deliberately not index-mapped, since
`playlist-clear` drops the already-played prefix from mpv.

## app state is decoupled from rendering

`src/app.rs`'s `App` struct and its `handle_key()` state machine have no
dependency on an actual terminal; `crossterm::event::KeyCode` is just a
plain enum, constructible in tests without a tty. this matters
practically: raw-mode rendering can't be exercised headlessly (no real
tty in this build/test/loop context), but all the *logic*; selection
movement and clamping, the `gg`/`G` vim-style pending-key handling,
query editing, what "enter" does; is fully unit-tested without one.

## the mouse resolves against the frame it was aimed at

every rect is computed inside the draw closure, so the input handler
cannot locate anything. the draw pass records a `hit::HitMap` as it
goes and the next mouse event resolves against that one, which makes
resolution a pure function of a recorded map and therefore testable
without a terminal, same reason `App::handle_key` is. the mouse's
precedence is the keyboard's own tier order read from one list rather
than a second cascade. see `docs/input-precedence.md`.

## terminal hangup: poll before read

crossterm 0.29's unix event source re-reads 0-byte results forever once
the tty is gone, inside `event::poll`/`event::read`, so the main thread
spins at 100% CPU and never returns to look at the SIGTERM/SIGHUP flag
(crossterm issue #793; the fix, PR #1067, is unmerged). wim therefore
never enters crossterm blind: both main loops call
`term::wait_for_input(timeout)`, a `poll(2)` on the same fd crossterm
reads (stdin if a tty, else `/dev/tty`). `Readable` goes on to
`event::poll(0)`/`event::read`; `Timeout` is an ordinary idle pass;
`HungUp` (POLLHUP/POLLERR/POLLNVAL) breaks the loop so the normal quit
path runs (state save, mpv reap, terminal restore). EINTR is retried.
There is no watchdog thread and no `process::exit`. Residual window: a
hang-up landing between `Readable` and crossterm's read can still spin.
Regression test: `benchmarks/test_hangup.py`.
