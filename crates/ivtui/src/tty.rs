//! Taking over and handing back the terminal: at startup and exit, around a
//! suspend, and when panicking.

use std::io::{self, stdout};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};
use ratatui::DefaultTerminal;
use ratatui::backend::CrosstermBackend;

/// Whether the terminal speaks the kitty keyboard protocol, which tells
/// modified keys apart (e.g. Shift+Enter from Enter). Set once, at startup.
static ENHANCED: AtomicBool = AtomicBool::new(false);

/// Takes over the terminal, and installs a panic hook that hands it back.
pub(crate) fn init(mouse: bool) -> io::Result<DefaultTerminal> {
    // Asked before input is read: the reply arrives as input.
    let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
    ENHANCED.store(enhanced, Ordering::Relaxed);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
    }));
    let terminal =
        enter(mouse).and_then(|()| ratatui::Terminal::new(CrosstermBackend::new(stdout())));
    if terminal.is_err() {
        restore();
    }
    terminal
}

/// Puts the terminal in the state the TUI needs.
fn enter(mouse: bool) -> io::Result<()> {
    terminal::enable_raw_mode()?;
    // Focus reports let the TUI hide its cursor while another window, e.g.
    // a Neovim split beside its `:terminal`, has focus.
    execute!(
        stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    set_mouse(mouse)?;
    if ENHANCED.load(Ordering::Relaxed) {
        execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

/// Hands the terminal back. Best-effort: each step runs even if one fails,
/// since the terminal is going away (or the process is stopping) either way.
pub(crate) fn restore() {
    let mut out = stdout();
    if ENHANCED.load(Ordering::Relaxed) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    );
    let _ = terminal::disable_raw_mode();
}

/// Turns mouse reporting on or off. Off, the terminal selects text itself.
pub(crate) fn set_mouse(on: bool) -> io::Result<()> {
    if on {
        execute!(stdout(), EnableMouseCapture)
    } else {
        execute!(stdout(), DisableMouseCapture)
    }
}

/// Stops the process the way Ctrl+Z does in a shell, handing the terminal
/// back while stopped. Returns after `fg`, with the screen redrawn.
#[cfg(unix)]
pub(crate) fn suspend(terminal: &mut DefaultTerminal, mouse: bool) -> io::Result<()> {
    restore();
    let stopped = signal_hook::low_level::raise(signal_hook::consts::SIGTSTP);
    enter(mouse)?;
    terminal.clear()?;
    stopped
}

#[cfg(not(unix))]
pub(crate) fn suspend(_: &mut DefaultTerminal, _: bool) -> io::Result<()> {
    Ok(())
}
