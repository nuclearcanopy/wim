//! The player, as a library. `wim` (the full pane ui) and `shellswim`
//! (the shell, nothing else) are both thin front-ends over this; the
//! seam between them is the player core; read docs/library-seam.md
//! before moving anything across it.

pub mod anim;
pub mod app;
pub mod browse;
pub mod cache;
pub mod catalog;
pub mod cli;
pub mod config;
pub mod core;
pub mod coverart;
pub mod download;
pub mod enrich;
pub mod eq;
pub mod eq_menu_keys;
pub mod favorites;
pub mod focus;
pub mod fsutil;
pub mod graphics;
pub mod hit;
pub mod keymap;
pub mod layout;
pub mod library;
pub mod listenbrainz;
pub mod lyrics;
pub mod lyricspane;
pub mod media;
pub mod media_proxy;
pub mod mpv;
pub mod namehint;
pub mod navmanager;
pub mod notify;
pub mod onboarding;
pub mod opensubtitles;
pub mod persistence;
pub mod playback_status;
pub mod player;
pub mod playqueue;
pub mod queues;
pub mod safenet;
pub mod search;
pub mod shellsong;
pub mod shellsong_host;
pub mod statusfeed;
pub mod stremio;
pub mod subsonic;
pub mod subtitle_align;
pub mod suggest;
pub mod swimconsole;
pub mod swimsession;
pub mod swimsurface;
pub mod term;
#[cfg(test)]
mod test_util;
pub mod theme;
pub mod torbox;
pub mod torbox_workspace;
pub mod trace;
pub mod tracklists;
pub mod transport;
pub mod ui;
pub mod undo;
pub mod watch_progress;
pub mod watch_workspace;

/// Which pane plain navigation (j/k/arrows/enter) currently targets.
/// Lives at the crate root rather than in a front-end because
/// `hit`'s mouse routing is written against it; shellswim has no
/// panes and never reads it. `shellsong::Focus` is the interpreter's
/// own copy, bridged by `core::shellsong_focus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sidebar,
    Workspace,
    BottomBar,
}
