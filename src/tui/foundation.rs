//! TUI Foundation — naim-style 8-color palette system.
//!
//! Provides the NaimColor enum (8 indexed terminal colors), NaimPalette (color
//! categories matching naim's c## indices), NaimStyle helper for constructing
//! ratatui Styles, plus the Tui terminal wrapper and event polling.

use crossterm::{
    event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event, KeyEvent, KeyEventKind, MouseButton, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::prelude::*;
use std::io;
use tracing::info;

pub type TuiResult<T> = Result<T, io::Error>;

// ─── Terminal wrapper ───────────────────────────────────────────────────────

pub struct Tui {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mouse: bool,
    restored: bool,
}

impl Tui {
    pub fn init() -> TuiResult<Self> {
        // Force UTF-8 encoding for stdout. On some systems the
        // terminal's charset is set to ASCII or a 8-bit codepage by
        // default (e.g. via the `LANG` / `LC_ALL` environment variables, or
        // the terminal emulator's locale detection). That makes ratatui's
        // box-drawing characters (`│`, `├`, `└`) and our Unicode indicators
        // (`●`, `○`, `※`, `✗`, `⇄`, `▶`, `✓`, `⚠`, `↑`, `↓`, `◆`) render
        // as `?` or mojibake. Setting the locale to a UTF-8 variant via the
        // `LANG` environment variable tells the terminal (and any libc
        // routines ratatui/crossterm call) to interpret byte streams as
        // UTF-8. This is a process-local change — it doesn't affect the
        // parent shell.
        //
        // We set it BEFORE entering raw mode / the alternate screen so the
        // terminal picks up the new locale at the same time it switches to
        // the alt screen.
        if std::env::var("LANG").ok().filter(|l| l.contains("UTF-8")).is_none() {
            std::env::set_var("LANG", "C.UTF-8");
        }
        // Also export LC_ALL to the same value — some systems respect
        // LC_ALL more strongly than LANG.
        if std::env::var("LC_ALL").ok().filter(|l| l.contains("UTF-8")).is_none() {
            std::env::set_var("LC_ALL", "C.UTF-8");
        }
        enable_raw_mode()?;
        // A crash must not leave the shell in raw mode on the wrong screen,
        // and one in a background task must not write over the display.
        let ui = std::thread::current().id();
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == ui {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen, crossterm::cursor::Show);
                report(info);
            } else {
                tracing::error!("internal error: {info}");
            }
        }));
        execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
        // Remember the window or pane title; leaving puts it back.
        execute!(io::stdout(), crossterm::style::Print("\x1b[22;0t"))?;
        let backend = CrosstermBackend::new(io::stdout());
        let terminal = Terminal::new(backend)?;
        info!("TUI initialized (UTF-8 locale forced)");
        Ok(Self { terminal, mouse: false, restored: false })
    }

    pub fn restore(&mut self) -> TuiResult<()> {
        if std::mem::replace(&mut self.restored, true) { return Ok(()); }
        disable_raw_mode()?;
        execute!(self.terminal.backend_mut(), DisableMouseCapture, DisableBracketedPaste, LeaveAlternateScreen)?;
        // An empty title first, for terminals that keep no stack of titles.
        execute!(self.terminal.backend_mut(), crossterm::style::Print("\x1b]0;\x07\x1b[23;0t"))?;
        self.terminal.show_cursor()?;
        Ok(())
    }

    /// Take mouse clicks and the wheel, or leave them to the terminal.
    pub fn set_mouse(&mut self, on: bool) -> TuiResult<()> {
        if on == self.mouse { return Ok(()); }
        self.mouse = on;
        if on {
            // Buttons and wheel only. EnableMouseCapture also reports every
            // movement, each of which would redraw the screen.
            execute!(io::stdout(), crossterm::style::Print("\x1b[?1000h\x1b[?1006h"))
        } else {
            execute!(io::stdout(), DisableMouseCapture)
        }
    }

    /// Wipe the terminal so the next draw repaints every cell (Ctrl-L
    /// equivalent, after another program scribbled on the screen).
    pub fn clear(&mut self) -> TuiResult<()> {
        self.terminal.clear()?;
        Ok(())
    }

    pub fn draw<F>(&mut self, f: F) -> TuiResult<()>
    where
        F: FnOnce(&mut Frame),
    {
        self.terminal.draw(f)?;
        Ok(())
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

// ─── Event types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum TuiEvent {
    Key(KeyEvent),
    Resize,
    Paste(String),
    /// Left button pressed at (column, row).
    Click(u16, u16),
    /// Wheel turned at (column, row).
    Wheel { up: bool, at: (u16, u16) },
    Tick,
}

pub fn poll_event(timeout_ms: u64) -> TuiResult<Option<TuiEvent>> {
    if event::poll(std::time::Duration::from_millis(timeout_ms))? {
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Release => Ok(None),
            Event::Key(k) => Ok(Some(TuiEvent::Key(k))),
            Event::Resize(..) => Ok(Some(TuiEvent::Resize)),
            Event::Paste(s) => Ok(Some(TuiEvent::Paste(s))),
            Event::Mouse(m) => Ok(match m.kind {
                MouseEventKind::Down(MouseButton::Left) => Some(TuiEvent::Click(m.column, m.row)),
                MouseEventKind::ScrollUp => Some(TuiEvent::Wheel { up: true, at: (m.column, m.row) }),
                MouseEventKind::ScrollDown => Some(TuiEvent::Wheel { up: false, at: (m.column, m.row) }),
                _ => None,
            }),
            _ => Ok(None),
        }
    } else {
        Ok(Some(TuiEvent::Tick))
    }
}

// ─── Naim 8-Color System ────────────────────────────────────────────────────

/// Naim-style indexed terminal colors.
///
/// Base 8 maps to the standard terminal color palette:
/// 0=Black, 1=Red, 2=Green, 3=Yellow/Brown, 4=Blue, 5=Magenta, 6=Cyan, 7=White
/// Bright variants (index 8-15) provide protocol differentiation when all 8 base
/// colors are assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NaimColor {
    /// Terminal default / Black (color index 0)
    Clear,
    /// Red (color index 1)
    Red,
    /// Green (color index 2)
    Green,
    /// Yellow / Brown (color index 3)
    Yellow,
    /// Blue (color index 4)
    Blue,
    /// Magenta (color index 5)
    Magenta,
    /// Cyan (color index 6)
    Cyan,
    /// White / Light Grey (color index 7)
    White,
    /// Bright Magenta (color index 13) — protocol differentiation extension.
    BrightMagenta,
}

impl NaimColor {
    /// Convert to a ratatui Color.
    pub fn to_ratatui(self) -> Color {
        match self {
            NaimColor::Clear => Color::Reset,
            NaimColor::Red => Color::Red,
            NaimColor::Green => Color::Green,
            NaimColor::Yellow => Color::Yellow,
            NaimColor::Blue => Color::Blue,
            NaimColor::Magenta => Color::Magenta,
            NaimColor::Cyan => Color::Cyan,
            NaimColor::White => Color::White,
            NaimColor::BrightMagenta => Color::LightMagenta,
        }
    }

    /// Parse a color name (case-insensitive) into a NaimColor.
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "clear" | "default" | "black" => Some(NaimColor::Clear),
            "red" => Some(NaimColor::Red),
            "green" => Some(NaimColor::Green),
            "yellow" | "brown" => Some(NaimColor::Yellow),
            "blue" => Some(NaimColor::Blue),
            "magenta" | "purple" => Some(NaimColor::Magenta),
            "cyan" => Some(NaimColor::Cyan),
            "white" | "grey" | "gray" => Some(NaimColor::White),
            "brightmagenta" | "lightmagenta" | "lightpurple" => Some(NaimColor::BrightMagenta),
            _ => None,
        }
    }
}

// ─── Naim Palette ───────────────────────────────────────────────────────────

/// Naim-style color palette with 8-color pair system.
///
/// Each field maps to one of naim's `c##` color configuration indices:
/// - c00–c08: foreground color categories
/// - c09–c14: background color categories
///
/// Every slot is kept so theme files map one to one onto naim's table.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct NaimPalette {
    // Foreground color categories (matching naim's c## indices)
    pub event_fg: NaimColor,         // c00 — system event text
    pub event_alt_fg: NaimColor,     // c01 — alternate event text
    pub text_fg: NaimColor,          // c02 — normal message body
    pub self_fg: NaimColor,          // c03 — own message name
    pub buddy_fg: NaimColor,         // c04 — buddy name
    pub buddy_idle_fg: NaimColor,    // c05 — idle buddy
    pub buddy_away_fg: NaimColor,    // c06 — away buddy
    pub buddy_offline_fg: NaimColor, // c07 — offline buddy
    pub buddy_waiting_fg: NaimColor, // c08 — buddy with unread/waiting

    // Background color categories
    pub input_bg: NaimColor,       // c09
    pub winlist_bg: NaimColor,     // c10
    pub winlist_hl_bg: NaimColor,  // c11
    pub conn_bg: NaimColor,        // c12
    pub imwin_bg: NaimColor,       // c13
    pub statusbar_bg: NaimColor,   // c14
}

impl Default for NaimPalette {
    fn default() -> Self {
        Self {
            event_fg: NaimColor::Yellow,
            event_alt_fg: NaimColor::Green,
            text_fg: NaimColor::White,
            self_fg: NaimColor::Red,
            buddy_fg: NaimColor::Cyan,
            buddy_idle_fg: NaimColor::Blue,
            buddy_away_fg: NaimColor::Green,
            buddy_offline_fg: NaimColor::Red,
            buddy_waiting_fg: NaimColor::Yellow,
            // input_bg must be a visible color (not Clear) so that
            // the reverse-video cursor (fg=bg, bg=fg) is distinguishable from
            // normal text (fg=Clear, bg=input_bg). With Clear, both styles
            // collapse to (Reset, Reset) and the cursor is invisible.
            input_bg: NaimColor::Blue,
            // winlist_bg must contrast with entry foreground colors.
            // Original naim used a dark bg (Blue) with bright text.
            winlist_bg: NaimColor::Blue,
            winlist_hl_bg: NaimColor::Cyan,
            conn_bg: NaimColor::Blue,
            imwin_bg: NaimColor::Clear,
            statusbar_bg: NaimColor::White,
        }
    }
}

impl NaimPalette {
    /// Create a NaimPalette from a Theme struct (approximate mapping).
    pub fn from_theme(theme: &Theme) -> Self {
        fn color_to_naim(c: &Color) -> NaimColor {
            match c {
                Color::Reset | Color::Black => NaimColor::Clear,
                Color::Red | Color::LightRed => NaimColor::Red,
                Color::Green | Color::LightGreen => NaimColor::Green,
                Color::Yellow | Color::LightYellow => NaimColor::Yellow,
                Color::Blue | Color::LightBlue => NaimColor::Blue,
                Color::Magenta | Color::LightMagenta => NaimColor::Magenta,
                Color::Cyan | Color::LightCyan => NaimColor::Cyan,
                Color::White | Color::Gray | Color::DarkGray | Color::Rgb(..) | Color::Indexed(..) => {
                    NaimColor::White
                }
            }
        }
        Self {
            event_fg: color_to_naim(&theme.notice_fg),
            event_alt_fg: color_to_naim(&theme.own_msg_fg),
            text_fg: color_to_naim(&theme.fg),
            self_fg: color_to_naim(&theme.own_msg_fg),
            buddy_fg: color_to_naim(&theme.accent),
            buddy_idle_fg: color_to_naim(&theme.dim_fg),
            buddy_away_fg: NaimColor::Green,
            buddy_offline_fg: color_to_naim(&theme.error_fg),
            buddy_waiting_fg: color_to_naim(&theme.notice_fg),
            input_bg: color_to_naim(&theme.input_bg),
            winlist_bg: NaimColor::Blue,
            winlist_hl_bg: NaimColor::Cyan,
            conn_bg: NaimColor::Blue,
            imwin_bg: color_to_naim(&theme.bg),
            statusbar_bg: color_to_naim(&theme.status_bg),
        }
    }
}

// ─── NaimStyle helper ───────────────────────────────────────────────────────

/// Helper for constructing naim-style ratatui `Style`s from `NaimColor` pairs.
pub struct NaimStyle;

impl NaimStyle {
    /// Foreground only.
    pub fn fg(fg: NaimColor) -> Style {
        Style::default().fg(fg.to_ratatui())
    }

    /// Foreground + background pair.
    pub fn pair(fg: NaimColor, bg: NaimColor) -> Style {
        Style::default().fg(fg.to_ratatui()).bg(bg.to_ratatui())
    }

    /// Bold foreground.
    pub fn bold(fg: NaimColor) -> Style {
        Style::default().fg(fg.to_ratatui()).bold()
    }

    /// Bold foreground + background pair.
    pub fn bold_pair(fg: NaimColor, bg: NaimColor) -> Style {
        Style::default()
            .fg(fg.to_ratatui())
            .bg(bg.to_ratatui())
            .bold()
    }

    /// Reversed foreground/background (swap fg and bg).
    pub fn reverse(fg: NaimColor, bg: NaimColor) -> Style {
        Style::default()
            .fg(bg.to_ratatui())
            .bg(fg.to_ratatui())
    }
}

// ─── Theme (alternate `Theme` API) ─────────────────────────────────────

/// Named theme colours (built-in themes and `[theme]` in the config).
/// A theme sets every slot; the renderer draws from a subset of them.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Theme {
    pub bg: Color,
    pub fg: Color,
    pub accent: Color,
    pub dim_fg: Color,
    pub error_fg: Color,
    pub highlight_bg: Color,
    pub tab_active_fg: Color,
    pub tab_active_bg: Color,
    pub tab_inactive_fg: Color,
    pub input_bg: Color,
    pub input_border: Color,
    pub status_bg: Color,
    pub status_fg: Color,
    pub notice_fg: Color,
    pub own_msg_fg: Color,
    pub action_fg: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            bg: Color::Reset,
            fg: Color::White,
            accent: Color::Cyan,
            dim_fg: Color::DarkGray,
            error_fg: Color::Red,
            highlight_bg: Color::DarkGray,
            tab_active_fg: Color::White,
            tab_active_bg: Color::Blue,
            tab_inactive_fg: Color::DarkGray,
            input_bg: Color::Black,
            input_border: Color::Cyan,
            status_bg: Color::DarkGray,
            status_fg: Color::White,
            notice_fg: Color::Yellow,
            own_msg_fg: Color::Green,
            action_fg: Color::Magenta,
        }
    }
}

impl Theme {
    /// Create a `Theme` from a `NaimPalette` (for code paths still using Theme).
    pub fn from_palette(palette: &NaimPalette) -> Self {
        Self {
            bg: palette.imwin_bg.to_ratatui(),
            fg: palette.text_fg.to_ratatui(),
            accent: palette.buddy_fg.to_ratatui(),
            dim_fg: palette.event_fg.to_ratatui(),
            error_fg: palette.buddy_offline_fg.to_ratatui(),
            highlight_bg: palette.winlist_bg.to_ratatui(),
            tab_active_fg: palette.text_fg.to_ratatui(),
            tab_active_bg: palette.conn_bg.to_ratatui(),
            tab_inactive_fg: palette.buddy_idle_fg.to_ratatui(),
            input_bg: palette.input_bg.to_ratatui(),
            input_border: palette.buddy_fg.to_ratatui(),
            status_bg: palette.statusbar_bg.to_ratatui(),
            status_fg: palette.event_fg.to_ratatui(),
            notice_fg: palette.event_fg.to_ratatui(),
            own_msg_fg: palette.event_alt_fg.to_ratatui(),
            action_fg: palette.buddy_fg.to_ratatui(),
        }
    }
}