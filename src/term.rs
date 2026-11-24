use std::io::{self, Stdout, Write};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_terminate(_: libc::c_int) {
    TERMINATE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// SIGTERM/SIGHUP (a `kill`, a service stop, the terminal closing) only
/// set a flag the main loop polls, so quitting runs the normal path: the
/// terminal is restored, resume state saved and mpv reaped, none of which
/// a default-disposition signal death does.
pub fn install_terminate_handlers() {
    #[cfg(unix)]
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic, which is
        // async-signal-safe; `signal` is called with valid arguments.
        unsafe {
            libc::signal(signal, on_terminate as extern "C" fn(libc::c_int) as usize);
        }
    }
}

/// Whether a terminate signal arrived since startup.
pub fn termination_requested() -> bool {
    TERMINATE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Result of [`wait_for_input`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputWait {
    Readable,
    Timeout,
    /// The terminal is gone (POLLHUP/POLLERR/POLLNVAL).
    HungUp,
}

/// The fd crossterm reads events from: stdin when it is a tty, else
/// /dev/tty (kept open for the process lifetime).
#[cfg(unix)]
fn input_fd() -> libc::c_int {
    use std::os::fd::AsRawFd;
    static TTY: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    // SAFETY: isatty on fd 0 has no preconditions.
    if unsafe { libc::isatty(0) } == 1 {
        return 0;
    }
    TTY.get_or_init(|| std::fs::File::open("/dev/tty").ok())
        .as_ref()
        .map_or(-1, |f| f.as_raw_fd())
}

/// Waits up to `timeout` for the terminal to become readable, and says
/// so when it has hung up. crossterm 0.29 spins forever at 100% CPU
/// inside `event::poll`/`read` once the terminal is gone (crossterm
/// #793), so callers must only enter crossterm after `Readable`.
#[cfg(unix)]
pub fn wait_for_input(timeout: std::time::Duration) -> InputWait {
    wait_on_fd(input_fd(), timeout)
}

#[cfg(unix)]
fn wait_on_fd(fd: libc::c_int, timeout: std::time::Duration) -> InputWait {
    if fd < 0 {
        return InputWait::HungUp;
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        // round up so a sub-millisecond wait does not busy-loop
        let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, count 1.
        let n = unsafe { libc::poll(&mut pfd, 1, ms) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                if termination_requested() {
                    return InputWait::Timeout;
                }
                continue;
            }
            return InputWait::HungUp;
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return InputWait::HungUp;
        }
        if pfd.revents & libc::POLLIN != 0 {
            return InputWait::Readable;
        }
        return InputWait::Timeout;
    }
}

#[cfg(not(unix))]
pub fn wait_for_input(_: std::time::Duration) -> InputWait {
    InputWait::Readable
}

/// Enables raw mode + alternate screen + bracketed paste (+ mouse
/// capture, when asked for) on construction and restores all of them on
/// drop, including on panic via a hook installed here, so a crash never
/// leaves the user's shell in a broken state. Bracketed paste matters
/// specifically for the navidrome password field; without it, a
/// terminal's native paste (e.g. from a password manager) isn't
/// reliably delivered as a single `Event::Paste`, and raw keystroke
/// synthesis isn't guaranteed either. Mouse capture is the one whose
/// restore matters most: left on after a crash, the shell prints escape
/// gibberish on every pointer move until it is reset by hand.
pub struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse: bool,
}

impl TerminalGuard {
    pub fn new(mouse: bool) -> io::Result<Self> {
        install_terminate_handlers();
        crossterm::terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        // Failing after raw mode is on must not leave the terminal raw.
        if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
            restore(mouse);
            return Err(e);
        }
        if mouse {
            execute!(stdout, EnableMouseCapture)?;
            // crossterm's EnableMouseCapture also turns on any-event
            // tracking (?1003), which reports every pointer motion
            // across the terminal and would cost a full redraw per
            // event, idle or not. ?1002 stays on, which is the motion
            // actually wanted: motion while a button is held, i.e. a
            // drag on the scrubber.
            write!(stdout, "\x1b[?1003l")?;
            // the terminal defaults the pointer to an i-beam, because
            // it assumes the screen is selectable text. with capture
            // on it is not: a click is a button press, so ask for the
            // ordinary arrow. OSC 22 is the pointer-shape sequence
            // kitty defined; kitty, ghostty, wezterm and foot honour
            // it, and a terminal that does not know it ignores the
            // whole sequence, so sending it unconditionally is safe.
            // alacritty is one of the ones that ignores it, so the
            // i-beam stays there until the maintainer moves terminal.
            write!(stdout, "\x1b]22;default\x07")?;
            stdout.flush()?;
        }

        let default_hook = std::panic::take_hook();
        let main_thread = std::thread::current().id();
        std::panic::set_hook(Box::new(move |info| {
            // A worker panic must not tear the screen down under a UI
            // that is still running.
            if std::thread::current().id() == main_thread {
                restore(mouse);
            }
            default_hook(info);
        }));

        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self { terminal, mouse })
    }

    /// Invalidates ratatui's previous frame and clears the screen.
    /// Needed when an inline graphics protocol changes without changing
    /// the underlying cell buffer: otherwise its image escape may not be
    /// emitted until a resize forces a full redraw.
    pub fn clear(&mut self) -> io::Result<()> {
        self.terminal.clear()
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore(self.mouse);
    }
}

/// The one teardown sequence both exit paths run; two copies is how the
/// panic path ends up restoring less than `Drop` does.
fn restore(mouse: bool) {
    let _ = crossterm::terminal::disable_raw_mode();
    if mouse {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        // empty payload resets the pointer to whatever the terminal
        // would have chosen, so wim does not leave a shape behind on
        // the shell it hands the screen back to.
        let mut out = io::stdout();
        let _ = write!(out, "\x1b]22;\x07");
        let _ = out.flush();
    }
    let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
}

#[cfg(all(test, unix))]
mod terminate_signal_tests {
    use super::*;

    #[test]
    fn sigterm_sets_the_flag_instead_of_killing_the_process() {
        install_terminate_handlers();
        // SAFETY: raising a signal whose handler we just installed.
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(termination_requested());
    }
}

#[cfg(all(test, unix))]
mod hangup_tests {
    use super::*;
    use std::time::Duration;

    fn pty() -> (libc::c_int, libc::c_int) {
        // SAFETY: standard pty setup; every fd is checked.
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0);
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let mut buf = [0 as libc::c_char; 128];
            assert_eq!(libc::ptsname_r(master, buf.as_mut_ptr(), buf.len()), 0);
            let slave = libc::open(buf.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            assert!(slave >= 0);
            (master, slave)
        }
    }

    #[test]
    fn pty_reports_timeout_readable_then_hangup() {
        let (master, slave) = pty();
        let t = Duration::from_millis(50);
        assert_eq!(wait_on_fd(slave, t), InputWait::Timeout);
        // SAFETY: writing one byte from a valid buffer to the master.
        // Canonical mode needs a newline before the slave sees a line.
        assert_eq!(unsafe { libc::write(master, b"x\n".as_ptr().cast(), 2) }, 2);
        assert_eq!(wait_on_fd(slave, t), InputWait::Readable);
        // SAFETY: closing fds this test owns.
        unsafe { libc::close(master) };
        assert_eq!(wait_on_fd(slave, t), InputWait::HungUp);
        unsafe { libc::close(slave) };
    }

    #[test]
    fn a_closed_fd_is_a_hangup() {
        let (master, slave) = pty();
        // SAFETY: closing fds this test owns.
        unsafe {
            libc::close(slave);
            libc::close(master);
        }
        assert_eq!(
            wait_on_fd(slave, Duration::from_millis(10)),
            InputWait::HungUp
        );
        assert_eq!(wait_on_fd(-1, Duration::from_millis(10)), InputWait::HungUp);
    }
}
