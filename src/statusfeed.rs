//! A read-only status feed on a unix socket: one JSON line per update with
//! what is playing and the frequency bands the maximized player's visualizer
//! already draws from (`Playback::spectrum`). Nothing is analysed twice.
//!
//! It exists so a desktop shell can react to *this* player rather than to
//! whatever happens to hold an MPRIS name (a browser tab, usually). wim
//! publishes no MPRIS, so this socket is the only interface it offers.
//!
//! The feed is lossy on purpose. It is a realtime signal: a reader that stops
//! draining is dropped rather than buffered for, and updates are rate limited
//! to `MIN_GAP` except when what is playing changes, which goes out at once so
//! a title on a bar is never a frame behind.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Overrides the socket path. Without it the socket is
/// `$XDG_RUNTIME_DIR/wim/status.sock`, and with neither set the feed is off.
pub const SOCKET_ENV: &str = "WIM_STATUS_SOCKET";

/// Readers past this are refused: this is a desktop shell's feed, not a bus.
const MAX_READERS: usize = 4;
/// ~30 updates a second while the bands are moving.
const MIN_GAP: Duration = Duration::from_millis(33);
/// Idle (nothing playing) still ticks, slowly, so a reader that attaches
/// mid-silence learns the state instead of waiting for the next track.
const IDLE_GAP: Duration = Duration::from_millis(500);

/// What the feed publishes. Borrowed, so building one costs nothing when
/// there are no readers.
#[derive(Debug, Default, Clone, Copy)]
pub struct Frame<'a> {
    pub playing: bool,
    pub paused: bool,
    pub title: Option<&'a str>,
    pub artist: Option<&'a str>,
    pub album: Option<&'a str>,
    pub position_secs: Option<f64>,
    pub duration_secs: Option<f64>,
    /// 0.0 to 1.0 per band, low frequencies first. Empty when the spectrum is
    /// stale or playback is paused.
    pub bands: &'a [f32],
}

impl Frame<'_> {
    /// The part a reader should redraw text for. Bands and position change
    /// every frame and must not count as a change, or the rate limit never
    /// applies.
    fn identity(&self) -> (bool, bool, &str, &str) {
        (
            self.playing,
            self.paused,
            self.title.unwrap_or_default(),
            self.artist.unwrap_or_default(),
        )
    }

    /// One JSON object, no newline. Hand-written rather than derived: the
    /// bands are the bulk of it and they are written at two decimals, which
    /// serde would not do, and this runs 30 times a second.
    fn encode(&self) -> String {
        let mut out = String::with_capacity(96 + 6 * self.bands.len());
        out.push_str("{\"v\":1,\"playing\":");
        out.push_str(if self.playing { "true" } else { "false" });
        out.push_str(",\"paused\":");
        out.push_str(if self.paused { "true" } else { "false" });
        push_text(&mut out, "title", self.title);
        push_text(&mut out, "artist", self.artist);
        push_text(&mut out, "album", self.album);
        push_number(&mut out, "position", self.position_secs);
        push_number(&mut out, "duration", self.duration_secs);
        out.push_str(",\"bands\":[");
        for (i, band) in self.bands.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let level = if band.is_finite() {
                band.clamp(0.0, 1.0)
            } else {
                0.0
            };
            out.push_str(&format!("{level:.2}"));
        }
        out.push_str("]}");
        out
    }
}

fn push_text(out: &mut String, key: &str, value: Option<&str>) {
    out.push_str(",\"");
    out.push_str(key);
    out.push_str("\":");
    match value {
        Some(text) => {
            out.push('"');
            for ch in text.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    // Control characters would end the line the reader splits
                    // on, or produce invalid JSON.
                    c if (c as u32) < 0x20 => out.push(' '),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        None => out.push_str("null"),
    }
}

fn push_number(out: &mut String, key: &str, value: Option<f64>) {
    out.push_str(",\"");
    out.push_str(key);
    out.push_str("\":");
    match value.filter(|v| v.is_finite()) {
        Some(v) => out.push_str(&format!("{v:.3}")),
        None => out.push_str("null"),
    }
}

/// The listener plus whoever is attached. Dropping it removes the socket.
pub struct StatusFeed {
    listener: Option<UnixListener>,
    path: Option<PathBuf>,
    readers: Vec<UnixStream>,
    sent_at: Option<Instant>,
    sent: Option<(bool, bool, String, String)>,
}

impl StatusFeed {
    /// Never fails the caller: a feed that could not bind is a feed with no
    /// readers, and wim plays music either way. The reason is returned so the
    /// caller can log it once.
    pub fn open() -> (Self, Option<String>) {
        let Some(path) = socket_path() else {
            return (Self::idle(), None);
        };
        match bind(&path) {
            Ok(listener) => (
                Self {
                    listener: Some(listener),
                    path: Some(path),
                    readers: Vec::new(),
                    sent_at: None,
                    sent: None,
                },
                None,
            ),
            Err(err) => (
                Self::idle(),
                Some(format!("status socket {}: {err}", path.display())),
            ),
        }
    }

    fn idle() -> Self {
        Self {
            listener: None,
            path: None,
            readers: Vec::new(),
            sent_at: None,
            sent: None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Take on whoever connected since the last call, then write `frame` to
    /// every reader unless it is both unchanged and too soon.
    pub fn publish(&mut self, frame: Frame<'_>) {
        self.accept();
        if self.readers.is_empty() {
            // Nothing is listening: keep no history, so the first frame after
            // someone attaches is always sent.
            self.sent_at = None;
            self.sent = None;
            return;
        }
        let (playing, paused, title, artist) = frame.identity();
        let same = self
            .sent
            .as_ref()
            .is_some_and(|(p, q, t, a)| *p == playing && *q == paused && t == title && a == artist);
        let gap = if frame.playing { MIN_GAP } else { IDLE_GAP };
        if same && self.sent_at.is_some_and(|at| at.elapsed() < gap) {
            return;
        }
        let mut line = frame.encode();
        line.push('\n');
        self.readers.retain_mut(|reader| {
            // A reader that is not draining is dropped rather than queued
            // for: a half-written line would desync the stream anyway.
            reader.write_all(line.as_bytes()).is_ok() && reader.flush().is_ok()
        });
        self.sent_at = Some(Instant::now());
        self.sent = Some((playing, paused, title.to_string(), artist.to_string()));
    }

    fn accept(&mut self) {
        let Some(listener) = self.listener.as_ref() else {
            return;
        };
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if self.readers.len() >= MAX_READERS {
                        continue;
                    }
                    if stream.set_nonblocking(true).is_ok() {
                        self.readers.push(stream);
                        // A new reader has no history to compare against.
                        self.sent = None;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

impl Drop for StatusFeed {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(SOCKET_ENV) {
        return Some(PathBuf::from(path));
    }
    let run = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(run).join("wim").join("status.sock"))
}

fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        // The runtime dir is already private; the subdirectory says so too.
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    // A socket left by a killed wim refuses to bind. Removing it is safe
    // because a live wim holds the path and a second one is a new session.
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn frame<'a>(title: &'a str, bands: &'a [f32]) -> Frame<'a> {
        Frame {
            playing: true,
            paused: false,
            title: Some(title),
            artist: Some("Bladee"),
            album: None,
            position_secs: Some(12.5),
            duration_secs: Some(200.0),
            bands,
        }
    }

    #[test]
    fn encodes_one_json_line_with_clamped_bands() {
        let line = frame("Icedancer", &[0.0, 0.5, 2.0, f32::NAN]).encode();
        assert_eq!(
            line,
            "{\"v\":1,\"playing\":true,\"paused\":false,\"title\":\"Icedancer\",\
             \"artist\":\"Bladee\",\"album\":null,\"position\":12.500,\
             \"duration\":200.000,\"bands\":[0.00,0.50,1.00,0.00]}"
        );
        assert!(!line.contains('\n'), "the newline is the record separator");
    }

    #[test]
    fn escapes_quotes_and_newlines_in_metadata() {
        let line = Frame {
            title: Some("a \"quoted\"\nname\twith\u{1}control"),
            ..Frame::default()
        }
        .encode();
        assert!(
            line.contains("a \\\"quoted\\\"\\nname\\twith control"),
            "{line}"
        );
        assert!(!line.contains('\n'));
    }

    #[test]
    fn missing_metadata_is_null_not_empty_string() {
        let line = Frame::default().encode();
        assert!(line.contains("\"title\":null"), "{line}");
        assert!(line.contains("\"position\":null"), "{line}");
        assert!(line.contains("\"bands\":[]"), "{line}");
    }

    #[test]
    fn a_reader_gets_a_line_per_published_frame() {
        let dir = std::env::temp_dir().join(format!("wim-feed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("status.sock");
        let listener = bind(&path).expect("bind");
        let mut feed = StatusFeed {
            listener: Some(listener),
            path: Some(path.clone()),
            readers: Vec::new(),
            sent_at: None,
            sent: None,
        };

        let client = UnixStream::connect(&path).expect("connect");
        let mut lines = BufReader::new(client).lines();

        feed.publish(frame("one", &[0.25]));
        let first = lines.next().expect("a line").expect("read");
        assert!(first.contains("\"title\":\"one\""), "{first}");

        // Same identity, immediately after: held back by the rate limit.
        feed.publish(frame("one", &[0.80]));
        // A different track goes out at once, rate limit or not.
        feed.publish(frame("two", &[0.80]));
        let second = lines.next().expect("a line").expect("read");
        assert!(second.contains("\"title\":\"two\""), "{second}");

        drop(feed);
        assert!(!path.exists(), "the socket is removed with the feed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publishing_with_no_readers_keeps_no_history() {
        let mut feed = StatusFeed::idle();
        feed.publish(frame("one", &[0.5]));
        assert!(feed.sent.is_none() && feed.sent_at.is_none());
    }
}
