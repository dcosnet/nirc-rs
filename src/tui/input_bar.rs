//! Input bar — naim-style.
//!
//! Bare input line with no prompt, no border, no title. Background colored via
//! `NaimPalette.input_bg`. The cursor is rendered as a reverse-video character
//! (inverted fg/bg) at the cursor position.
//!
//! Key bindings follow naim conventions: End/Home switch windows, Delete/Insert
//! switch connections, Ctrl-* for editing shortcuts, F-keys for toggles.

use crate::core::app::App;
use crate::core::command::Command;
use crate::tui::foundation::{NaimColor, NaimPalette, NaimStyle, Theme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use std::collections::HashMap;

// ─── Input action results ───────────────────────────────────────────────────

/// Actions that can result from handling an input keypress.
#[derive(Debug, Clone)]
pub enum InputAction {
    /// No action (key was consumed for editing, or unrecognized).
    None,
    /// Parsed slash-command.
    Command(Command),
    /// Outgoing chat message.
    SendMessage(String),
    /// Quit the application.
    Quit,

    // ── Window / connection navigation ──
    /// Switch to the next window/tab (naim: End key).
    NextWindow,
    /// Switch to the previous window/tab (naim: Home key).
    PrevWindow,
    /// Jump to the next active window, or the next in order (Ctrl-N).
    JumpUnread,
    /// Jump back to the previously active window (Ctrl-B).
    JumpBack,
    /// Toggle the dropdown menu bar (F1).
    ToggleMenu,
    /// Cycle winlist visibility on/off (F4).
    CycleWinlist,
    /// Jump to the previous buffer (Ctrl-P).
    PrevBuffer,
    /// Same as `JumpUnread` (Ctrl-A).
    NextActiveBuffer,
    /// Cycle through highlight nicks in chat history (Ctrl-Z).
    HighlightCycle,
    /// Toggle join/quit/part/kick notifications (Ctrl-V).
    ToggleJoinQuit,
    /// Delete the character at the cursor (Del key).
    DeleteChar,
    /// Scroll chat view to bottom / release scroll lock (Ins key).
    ScrollToBottom,

    // ── Editing / scrolling ──
    /// Tab-complete the current word, or context-sensitive next window.
    TabComplete,
    /// Shift-Tab: previous window.
    PrevWindowTab,
    /// Scroll chat view up (PageUp).
    ScrollUp,
    /// Scroll chat view down (PageDown).
    ScrollDown,
}

// ─── Key handling ───────────────────────────────────────────────────────────

/// Parse a key name string (e.g. "ctrl-p", "f2", "alt-1") into a crossterm `KeyEvent`.
///
/// Supported formats:
/// - `"ctrl-<c>"` — Control + character (e.g. "ctrl-c", "ctrl-p", "ctrl-`")
/// - `"alt-<c>"`  — Alt + character (e.g. "alt-1", "alt-tab")
/// - `"shift-<c>"` — Shift + character (e.g. "shift-tab")
/// - `"f<N>"`     — Function key (e.g. "f1", "f12")
/// - `"enter"`, `"escape"`, `"tab"`, `"backspace"`, `"delete"`, `"insert"`,
///   `"home"`, `"end"`, `"pageup"`, `"pagedown"`, `"left"`, `"right"`,
///   `"up"`, `"down"` — Special keys
/// - `"ctrl-<special>"` — e.g. "ctrl-enter", "ctrl-tab"
/// - A single character by itself (e.g. "a") — plain keypress
pub fn parse_key_binding(name: &str) -> Option<KeyEvent> {
    let name = name.trim().to_lowercase();
    // Modifiers are everything before the last '-', e.g. "ctrl-alt-x".
    let (modifiers_str, key_name) = match name.rsplit_once('-') {
        Some((mods, key)) if !mods.is_empty() && !key.is_empty() => (Some(mods), key),
        _ => (None, name.as_str()),
    };

    let mut modifiers = KeyModifiers::NONE;
    if let Some(mod_str) = modifiers_str {
        // Support compound modifiers like "ctrl-alt-x"
        for m in mod_str.split('-') {
            match m {
                "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
                "alt" | "meta" => modifiers |= KeyModifiers::ALT,
                "shift" => modifiers |= KeyModifiers::SHIFT,
                _ => return None,
            }
        }
    }

    let code = match key_name {
        "enter" => KeyCode::Enter,
        "escape" | "esc" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "null" => KeyCode::Null,
        "capslock" => KeyCode::CapsLock,
        "scrolllock" => KeyCode::ScrollLock,
        "numlock" => KeyCode::NumLock,
        "printscreen" => KeyCode::PrintScreen,
        "pause" => KeyCode::Pause,
        _ => {
            // Check for function keys: f1..f20
            if let Some(num_str) = key_name.strip_prefix('f') {
                if let Ok(num) = num_str.parse::<u8>() {
                    if (1..=20).contains(&num) {
                        KeyCode::F(num)
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            } else if key_name.chars().count() == 1 {
                // Single character
                KeyCode::Char(key_name.chars().next().unwrap())
            } else {
                return None;
            }
        }
    };

    Some(KeyEvent::new(code, modifiers))
}

/// Map a command name string to an `InputAction`.
///
/// This is used by the custom keybinding system: when a user presses a key
/// that is bound to a command name (e.g. "toggle_console"), this function
/// converts that name into the corresponding `InputAction`.
fn command_name_to_action(name: &str) -> Option<InputAction> {
    match name.to_lowercase().as_str() {
        "toggle_console" | "toggle_menu" => Some(InputAction::ToggleMenu),
        "cycle_winlist" | "toggle_winlist" => Some(InputAction::CycleWinlist),
        "next_window" | "nextwin" => Some(InputAction::NextWindow),
        "prev_window" | "prevwin" => Some(InputAction::PrevWindow),
        "jump_unread" | "jumpunread" => Some(InputAction::JumpUnread),
        "jump_back" | "jumpback" => Some(InputAction::JumpBack),
        "prev_buffer" | "prevbuffer" => Some(InputAction::PrevBuffer),
        "next_active_buffer" | "nextactive" => Some(InputAction::NextActiveBuffer),
        "highlight_cycle" | "highlightcycle" => Some(InputAction::HighlightCycle),
        "toggle_join_quit" | "togglejoinquit" => Some(InputAction::ToggleJoinQuit),
        "delete_char" | "deletechar" => Some(InputAction::DeleteChar),
        "scroll_to_bottom" | "scrolltobottom" | "scrollbottom" => Some(InputAction::ScrollToBottom),
        "tab_complete" | "tabcomplete" | "tab" => Some(InputAction::TabComplete),
        "prev_window_tab" | "prevwindowtab" => Some(InputAction::PrevWindowTab),
        "scroll_up" | "scrollup" => Some(InputAction::ScrollUp),
        "scroll_down" | "scrolldown" => Some(InputAction::ScrollDown),
        "quit" => Some(InputAction::Quit),
        "clear" => Some(InputAction::Command(Command::Clear)),
        _ => None,
    }
}

/// Pre-compile a keybindings map from config strings into `KeyEvent` → `InputAction`
/// pairs. This avoids re-parsing on every keypress.
pub fn compile_keybindings(bindings: &HashMap<String, String>) -> HashMap<KeyEvent, InputAction> {
    let mut map = HashMap::new();
    for (key_name, cmd_name) in bindings {
        if let Some(key_event) = parse_key_binding(key_name) {
            if let Some(action) = command_name_to_action(cmd_name) {
                map.insert(key_event, action);
            } else {
                tracing::debug!(key = %key_name, cmd = %cmd_name, "Unknown keybinding command");
            }
        } else {
            tracing::debug!(key = %key_name, "Failed to parse keybinding key");
        }
    }
    map
}

/// Handle a key event in the input bar. Returns an `InputAction` describing
/// what the main loop should do.
///
/// If `custom_bindings` is provided, custom keybindings from the config are
/// checked first. If a match is found, the corresponding `InputAction` is
/// returned immediately, bypassing the hardcoded defaults.
pub fn handle_input_key(key: KeyEvent, app: &mut App, custom_bindings: Option<&HashMap<KeyEvent, InputAction>>) -> InputAction {
    // Check custom bindings first
    if let Some(bindings) = custom_bindings {
        if let Some(action) = bindings.get(&key) {
            return action.clone();
        }
    }

    match key.code {
        // ── Submit ────────────────────────────────────────────────────
        KeyCode::Enter => {
            let input = app.take_input();
            if input.is_empty() {
                return InputAction::None;
            }
            // Every line goes through the caller's alias and `$var`
            // expansion before it is parsed as a command or sent.
            InputAction::SendMessage(input)
        }

        // ── Window / connection navigation (naim bindings) ────────────
        KeyCode::End => InputAction::NextWindow,
        KeyCode::Home => InputAction::PrevWindow,
        KeyCode::Delete => InputAction::DeleteChar,
        KeyCode::Insert => InputAction::ScrollToBottom,

        // ── F-keys ────────────────────────────────────────────────────
        KeyCode::F(1) => InputAction::ToggleMenu,
        KeyCode::F(4) => InputAction::CycleWinlist,

        // ── Scrolling ─────────────────────────────────────────────────
        KeyCode::PageUp => InputAction::ScrollUp,
        KeyCode::PageDown => InputAction::ScrollDown,

        // ── Tab / Shift-Tab ───────────────────────────────────────────
        KeyCode::BackTab => InputAction::PrevWindowTab,
        KeyCode::Tab => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                InputAction::PrevWindowTab
            } else {
                InputAction::TabComplete
            }
        }

        // ── Control key combinations ──────────────────────────────────
        // Ctrl+Alt is how terminals report AltGr; those keys type their
        // character and fall through to plain input below.
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT) => {
            match c {
                'c' => InputAction::Quit,
                'l' => InputAction::Command(Command::Clear),
                'n' => InputAction::JumpUnread,
                'b' => InputAction::JumpBack,
                'p' => InputAction::PrevBuffer,
                'a' => InputAction::NextActiveBuffer,
                'z' => InputAction::HighlightCycle,
                'v' => InputAction::ToggleJoinQuit,
                'w' => { delete_word_before_cursor(app); InputAction::None }
                'k' => { kill_to_eol(app); InputAction::None }
                'u' => { kill_line(app); InputAction::None }
                // Unbound Ctrl keys do nothing (never type the bare letter).
                _ => InputAction::None,
            }
        }

        // ── Regular character input ───────────────────────────────────
        KeyCode::Char(c) => {
            app.insert_char(c);
            InputAction::None
        }

        // ── Editing keys ──────────────────────────────────────────────
        KeyCode::Backspace => {
            app.backspace();
            InputAction::None
        }

        KeyCode::Left => {
            app.move_cursor_left();
            InputAction::None
        }

        KeyCode::Right => {
            app.move_cursor_right();
            InputAction::None
        }

        // ── Command history navigation ───────────────────────────────
        KeyCode::Up => {
            app.history_up();
            InputAction::None
        }
        KeyCode::Down => {
            app.history_down();
            InputAction::None
        }

        _ => InputAction::None,
    }
}

/// Delete the word before the cursor (Ctrl-W): any spaces just before the
/// cursor, then the word before them.
fn delete_word_before_cursor(app: &mut App) {
    let tab = app.active_tab_mut();
    let before = &tab.input[..tab.input_cursor];
    let trimmed = before.trim_end();
    let start = trimmed.rfind(char::is_whitespace).map(|i| i + trimmed[i..].chars().next().map_or(1, char::len_utf8)).unwrap_or(0);
    tab.input.replace_range(start..tab.input_cursor, "");
    tab.input_cursor = start;
}

/// Delete from cursor to end of line (Ctrl-K).
fn kill_to_eol(app: &mut App) {
    let tab = app.active_tab_mut();
    tab.input.truncate(tab.input_cursor);
}

/// Clear the whole input line (Ctrl-U).
fn kill_line(app: &mut App) {
    let tab = app.active_tab_mut();
    tab.input.clear();
    tab.input_cursor = 0;
}

// ─── Naim-style input bar rendering ─────────────────────────────────────────

/// Render the input bar using the naim `NaimPalette`.
///
/// - No prompt character, no border, no title.
/// - Background: `palette.input_bg`.
/// - Cursor: reverse-video character at cursor position.
/// - Horizontal scrolling with 10-char overlap when input exceeds width.
///
/// All offsets are in **characters** (not bytes) to correctly handle UTF-8
/// multi-byte input.  The cursor field on `Tab` is a byte offset into
/// `input: String`; we convert to a char index here before rendering.
pub fn render_input_bar_naim(area: Rect, buf: &mut Buffer, app: &App, palette: &NaimPalette) {
    let tab = app.active_tab();
    let input = &tab.input;
    // Convert byte cursor to char index for rendering.
    let cursor_char_idx = input[..tab.input_cursor.min(input.len())]
        .chars()
        .count();
    let w = area.width as usize;

    if w == 0 {
        return;
    }

    // Background fill.
    let bg_style = NaimStyle::pair(NaimColor::Clear, palette.input_bg);
    for x in 0..area.width {
        buf.set_string(area.x + x, area.y, " ", bg_style);
    }

    let input_char_count = input.chars().count();

    // Calculate scroll offset (in char units) using naim's formula.
    let off = compute_scroll_offset(input_char_count, cursor_char_idx, w);

    // Extract the visible portion of input (in char units).
    let chars: Vec<char> = input.chars().collect();
    let visible_chars: String = chars
        .iter()
        .skip(off)
        .take(w)
        .map(|c| if *c == '\n' { '\u{21b5}' } else { *c })
        .collect();
    let visible_len = visible_chars.chars().count();

    // Render all visible text in normal style.
    let text_style = NaimStyle::pair(NaimColor::Clear, palette.input_bg);
    if !visible_chars.is_empty() {
        buf.set_string(area.x, area.y, &visible_chars, text_style);
    }

    // Render the cursor as a reverse-video character.
    let display_cursor = cursor_char_idx.saturating_sub(off);
    let cursor_style = NaimStyle::reverse(NaimColor::Clear, palette.input_bg);

    if display_cursor < visible_len {
        // There is a character at the cursor position: render it reversed.
        if let Some(ch) = visible_chars.chars().nth(display_cursor) {
            buf.set_string(area.x + display_cursor as u16, area.y, ch.to_string(), cursor_style);
        }
    } else if display_cursor < w {
        // At end of line: render one inverted space as cursor indicator.
        buf.set_string(area.x + display_cursor as u16, area.y, " ", cursor_style);
    }
}

/// Compute the horizontal scroll offset for the input bar, using naim's formula:
///
/// ```text
/// off = width + (width - 10) * ((cursor - width) / (width - 10)) - 10
/// ```
///
/// When cursor fits within the visible width, offset is 0.
///
/// All parameters and the return value are in **character units**, not bytes.
fn compute_scroll_offset(input_char_count: usize, cursor_char_idx: usize, width: usize) -> usize {
    if width < 2 {
        return 0;
    }
    if cursor_char_idx <= width {
        return 0;
    }
    let w = width;
    let w10 = w.saturating_sub(10);
    if w10 == 0 {
        return cursor_char_idx.saturating_sub(w);
    }
    let off = w + w10 * ((cursor_char_idx - w) / w10) - 10;
    // Clamp so we never scroll past the end of input.
    off.min(input_char_count.saturating_sub(1))
}

/// Unicode separator used between status bar fields (light vertical bar).
///
/// Chosen over ASCII `|` to match the modernized Unicode aesthetic and to
/// visually echo the box-drawing characters already used by the window list.
/// Padded with spaces on both sides for breathing room.
const STATUS_SEP: &str = " \u{2502} ";

/// Filled circle — used to indicate an active/connected protocol.
const DOT_ONLINE: &str = "\u{25CF}";
/// Hollow circle — used to indicate offline / disconnected.
const DOT_OFFLINE: &str = "\u{25CB}";

/// Format a duration as a compact naim-style uptime string.
///
/// Produces strings like `0m`, `15m`, `1h23m`, `2d4h` — matching the brevity
/// of naim's `[Lag 0.37s] [Idle 15m]` style. Returns `--` for `None` (no
/// active connection).
fn fmt_uptime(since: Option<std::time::Instant>) -> String {
    let Some(t) = since else { return "--".to_owned(); };
    let secs = t.elapsed().as_secs();
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    if d > 0 { format!("{d}d{h}h") }
    else if h > 0 { format!("{h}h{m}m") }
    else { format!("{m}m") }
}

/// Render the TOP status bar in naim style, modernized with Unicode separators
/// and indicators.
///
/// Format (fields are joined with ` \u{2502} ` — light vertical bar):
///
/// ```text
/// HH:MM:SS │ nick │ [Window: title] │ ● Proto1, Proto2 [Up 1h23m] │ nirc
/// ```
///
/// When disconnected, the connection field becomes `\u{25CB} Offline`.
///
/// **Top-right corner:** when transfers are active, the static
/// `nirc` label in the top-right is replaced with a live bandwidth monitor
/// showing aggregate download/upload rates and the most-active file's
/// progress. When no transfers are active, the `nirc` label is shown as
/// before. This is wired from `TransferManager::summary()` in main.rs.
///
/// This mirrors the classic naim top status line:
/// `11:59AM LtKassah (away) [Query: RPI Dan] * (AIM 13m) [Lag 0.37s] [Idle 15m] naim`
/// — but drops the lag/idle brackets (we don't track them yet) and uses
/// Unicode `\u{2502}` separators in place of naim's bare spaces, plus a
/// `\u{25CF}`/`\u{25CB}` connection dot for at-a-glance online/offline state.
/// Session facts shown on the top status bar besides the tab itself.
pub struct TopBarInfo<'a> {
    pub connected: &'a [crate::core::protocol::ProtocolType],
    pub online_since: Option<std::time::Instant>,
    pub active_transfer_count: usize,
    pub xfer_summary: Option<&'a crate::transfer::TransferSummary>,
}

#[allow(unused_assignments)]
pub fn render_top_status_bar_naim(area: Rect, buf: &mut Buffer, app: &App, palette: &NaimPalette, info: &TopBarInfo<'_>) {
    let TopBarInfo { connected, online_since, active_transfer_count, xfer_summary } = *info;
    if area.width == 0 || area.height == 0 {
        return;
    }

    // ── Background fill ─────────────────────────────────────────────
    let bg_style = NaimStyle::pair(palette.event_fg, palette.statusbar_bg);
    for x in 0..area.width {
        buf.set_string(area.x + x, area.y, " ", bg_style);
    }

    let sep_style = NaimStyle::pair(palette.event_fg, palette.statusbar_bg);
    let max_x = area.x + area.width;
    let sep_w = STATUS_SEP.chars().count() as u16;

    // Helper macro to render a separator at column `x`. Avoids the borrow-
    // checker problem of using a closure that captures `buf` mutably while
    // also borrowing `buf` directly in the surrounding scope.
    macro_rules! put_sep {
        ($x:expr) => {{
            if $x + sep_w > max_x {
                return;
            }
            buf.set_string($x, area.y, STATUS_SEP, sep_style);
            $x += sep_w;
        }};
    }

    // ── Time field (HH:MM:SS, 24-hour) ──────────────────────────────
    let now = chrono::Local::now();
    let time_str = now.format("%H:%M:%S").to_string();
    let time_style = NaimStyle::bold_pair(palette.event_alt_fg, palette.statusbar_bg);
    let mut x = area.x;
    buf.set_string(x, area.y, &time_str, time_style);
    x += time_str.chars().count() as u16;

    // ── Nickname ────────────────────────────────────────────────────
    put_sep!(x);
    let nick_style = NaimStyle::bold_pair(palette.self_fg, palette.statusbar_bg);
    let nick = truncate_to_width(app.nick(), 16);
    if x + nick.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &nick, nick_style);
        x += nick.chars().count() as u16;
    }

    // ── Current window context: [◆ title] ───────────────────────────
    put_sep!(x);
    let title = app.active_tab().title.clone();
    let window_label = format!("[\u{25C6} {}]", truncate_to_width(&title, 24));
    let win_style = NaimStyle::pair(palette.buddy_fg, palette.statusbar_bg);
    if x + window_label.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &window_label, win_style);
        x += window_label.chars().count() as u16;
    }

    // ── Connection status: ● Proto1, Proto2 [Up duration] ───────────
    put_sep!(x);
    let (dot, conn_text, conn_color) = if connected.is_empty() {
        (DOT_OFFLINE, "Offline".to_owned(), palette.buddy_offline_fg)
    } else {
        let names: String = connected
            .iter()
            .map(|p| p.label().to_owned())
            .collect::<Vec<_>>()
            .join(", ");
        let up = fmt_uptime(online_since);
        (DOT_ONLINE, format!("{names} [Up {up}]"), palette.buddy_fg)
    };
    let dot_style = NaimStyle::pair(conn_color, palette.statusbar_bg);
    if x < max_x {
        buf.set_string(x, area.y, dot, dot_style);
        x += 1;
    }
    // small gap between dot and label
    if x < max_x {
        buf.set_string(x, area.y, " ", bg_style);
        x += 1;
    }
    let conn_style = NaimStyle::pair(conn_color, palette.statusbar_bg);
    if x + conn_text.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &conn_text, conn_style);
        x += conn_text.chars().count() as u16;
    }

    // ── Active transfer indicator: ⇄ N xfer ────────────────────────
    if active_transfer_count > 0 {
        put_sep!(x);
        let xfer_label = format!("\u{21C4} {active_transfer_count} xfer");
        let xfer_style = NaimStyle::bold_pair(palette.buddy_waiting_fg, palette.statusbar_bg);
        if x + xfer_label.chars().count() as u16 <= max_x {
            buf.set_string(x, area.y, &xfer_label, xfer_style);
            x += xfer_label.chars().count() as u16;
        }
    }

    // ── Right-aligned bandwidth monitor / client name ─────────────
    //
    // When transfers are active, replace the static "nirc" label with a
    // live bandwidth + most-active-file display. The format is:
    //   ↓1.2MiB/s ↑0.5MiB/s file.zip 45%
    // Truncated to fit the available right-edge space. When no transfers
    // are active, fall back to "nirc" (the original behaviour).
    let client_fallback = "nirc";
    let client_w = client_fallback.chars().count() as u16;

    if let Some(summary) = xfer_summary {
        if !summary.is_empty() {
            // Build the bandwidth line. Truncate the filename to keep total
            // width under ~40 chars so it fits even on narrower terminals.
            let fname_max = 14;
            let fname_display = if summary.top_filename.chars().count() > fname_max {
                let mut s: String = summary.top_filename.chars().take(fname_max - 1).collect();
                s.push('\u{2026}');
                s
            } else if summary.top_filename.is_empty() {
                "(no file)".to_string()
            } else {
                summary.top_filename.clone()
            };
            let dl_rate = summary.fmt_dl_rate();
            let ul_rate = summary.fmt_ul_rate();
            let bw_label = if summary.top_filename.is_empty()
                || (summary.total_dl_bps == 0.0 && summary.total_ul_bps == 0.0)
            {
                // First render after a transfer starts but before any bytes
                // flow — show just the counts + rates without the file line.
                format!("\u{2193}{} \u{2191}{}", dl_rate, ul_rate)
            } else {
                format!(
                    "\u{2193}{} \u{2191}{} {} {:.0}%",
                    dl_rate, ul_rate, fname_display, summary.top_pct,
                )
            };
            let bw_w = bw_label.chars().count() as u16;
            // Use a distinct color for the bandwidth line so it stands out
            // from the regular status text. buddy_waiting_fg is the
            // "highlighted/active" color in the naim palette.
            let bw_style = NaimStyle::bold_pair(palette.buddy_waiting_fg, palette.statusbar_bg);
            if area.width >= bw_w {
                let bx = area.x + area.width - bw_w;
                buf.set_string(bx, area.y, &bw_label, bw_style);
            } else {
                // Not enough room for the full line — truncate to fit.
                let take = (area.width as usize).min(bw_label.chars().count());
                let truncated: String = bw_label.chars().take(take).collect();
                let bx = area.x + area.width - take as u16;
                buf.set_string(bx, area.y, &truncated, bw_style);
            }
            return;
        }
    }

    // Fallback: no transfers active, show the static "nirc" label.
    let client_style = NaimStyle::pair(palette.buddy_idle_fg, palette.statusbar_bg);
    if area.width >= client_w {
        let cx = area.x + area.width - client_w;
        buf.set_string(cx, area.y, client_fallback, client_style);
    }
}

/// Truncate a string to fit within `max_chars` display columns (character
/// count, not byte count). Appends a Unicode ellipsis `\u{2026}` if truncated.
pub fn truncate_to_width(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 1 {
        return "\u{2026}".to_owned();
    }
    let mut t: String = chars.iter().take(max_chars - 1).collect();
    t.push('\u{2026}');
    t
}

/// Render the BOTTOM status bar — a slim one-line summary that sits just above
/// the input bar. Refactored from the "Connected: IRC | Nick: tester"
/// format to use Unicode separators and the same connection dot as the top
/// status bar. Kept compact so the top bar carries the full context and this
/// bar acts as a quick at-a-glance secondary indicator.
///
/// Format: `\u{25CF}/\u{25CB} Proto │ Nick: name │ Tab: title (N active)`
#[allow(unused_assignments)]
pub fn render_status_bar_naim(
    area: Rect,
    buf: &mut Buffer,
    app: &App,
    palette: &NaimPalette,
    connected: &[crate::core::protocol::ProtocolType],
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    // Background fill.
    let bg_style = NaimStyle::pair(palette.event_fg, palette.statusbar_bg);
    for x in 0..area.width {
        buf.set_string(area.x + x, area.y, " ", bg_style);
    }

    let mut x = area.x;
    let max_x = area.x + area.width;

    // ── Connection dot + protocol list ──────────────────────────────
    let (dot, conn_label, conn_color) = if connected.is_empty() {
        (DOT_OFFLINE, "Offline".to_owned(), palette.buddy_offline_fg)
    } else {
        let names: String = connected
            .iter()
            .map(|p| p.label().to_owned())
            .collect::<Vec<_>>()
            .join(", ");
        (DOT_ONLINE, names, palette.buddy_fg)
    };
    let dot_style = NaimStyle::pair(conn_color, palette.statusbar_bg);
    if x < max_x {
        buf.set_string(x, area.y, dot, dot_style);
        x += 1;
    }
    if x + 1 < max_x {
        buf.set_string(x, area.y, " ", bg_style);
        x += 1;
    }
    let conn_text = truncate_to_width(&conn_label, 24);
    if x + conn_text.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &conn_text, NaimStyle::pair(conn_color, palette.statusbar_bg));
        x += conn_text.chars().count() as u16;
    }

    // ── Separator + Nick: name ──────────────────────────────────────
    let sep_style = NaimStyle::pair(palette.event_fg, palette.statusbar_bg);
    if x + STATUS_SEP.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, STATUS_SEP, sep_style);
        x += STATUS_SEP.chars().count() as u16;
    }
    let nick_label = format!("Nick: {}", truncate_to_width(app.nick(), 16));
    if x + nick_label.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &nick_label, NaimStyle::pair(palette.self_fg, palette.statusbar_bg));
        x += nick_label.chars().count() as u16;
    }

    // ── Separator + Tab: title (N active) ───────────────────────────
    if x + STATUS_SEP.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, STATUS_SEP, sep_style);
        x += STATUS_SEP.chars().count() as u16;
    }
    let waiting = app.waiting_windows();
    let title_str = truncate_to_width(&app.active_tab().title, 32);
    let tab_label = if waiting > 0 {
        format!("Tab: {title_str} ({waiting} active)")
    } else {
        format!("Tab: {title_str}")
    };
    let tab_style = NaimStyle::pair(
        if waiting > 0 { palette.buddy_waiting_fg } else { palette.buddy_fg },
        palette.statusbar_bg,
    );
    if x + tab_label.chars().count() as u16 <= max_x {
        buf.set_string(x, area.y, &tab_label, tab_style);
        x += tab_label.chars().count() as u16;
    }
}

// ─── backward-compatible rendering (accepts &Theme) ──────────────────

/// Render the input bar using the `Theme` struct.
/// Delegates to the naim palette rendering after converting.
pub fn render_input_bar(area: Rect, buf: &mut Buffer, app: &App, theme: &Theme) {
    let palette = NaimPalette::from_theme(theme);
    render_input_bar_naim(area, buf, app, &palette);
}

/// Render the status bar using the `Theme` struct.
/// Delegates to the naim palette rendering after converting.
pub fn render_status_bar(
    area: Rect,
    buf: &mut Buffer,
    app: &App,
    theme: &Theme,
    connected: &[crate::core::protocol::ProtocolType],
) {
    let palette = NaimPalette::from_theme(theme);
    render_status_bar_naim(area, buf, app, &palette, connected);
}

/// Render the TOP status bar using the `Theme` struct.
/// Delegates to the naim palette rendering after converting.
pub fn render_top_status_bar(area: Rect, buf: &mut Buffer, app: &App, theme: &Theme, info: &TopBarInfo<'_>) {
    let palette = NaimPalette::from_theme(theme);
    render_top_status_bar_naim(area, buf, app, &palette, info);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn typed(text: &str) -> App {
        let mut app = App::new("me".into());
        app.ensure_tab(crate::core::protocol::ProtocolType::Irc, "Status", "Status", true);
        text.chars().for_each(|c| app.insert_char(c));
        app
    }

    #[test]
    fn ctrl_w_deletes_previous_word() {
        let mut app = typed("hello big  world  ");
        handle_input_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL), &mut app, None);
        assert_eq!(app.active_tab().input, "hello big  ");
        handle_input_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL), &mut app, None);
        assert_eq!(app.active_tab().input, "hello ");
        let mut one = typed("héllo");
        delete_word_before_cursor(&mut one);
        assert_eq!((one.active_tab().input.as_str(), one.active_tab().input_cursor), ("", 0));
    }

    #[test]
    fn ctrl_k_kills_to_end() {
        let mut app = typed("abcdef");
        app.move_cursor_left();
        app.move_cursor_left();
        handle_input_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL), &mut app, None);
        assert_eq!(app.active_tab().input, "abcd");
    }

    #[test]
    fn ctrl_u_clears_and_unbound_ctrl_types_nothing() {
        let mut app = typed("abc");
        handle_input_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL), &mut app, None);
        assert_eq!(app.active_tab().input, "abc");
        handle_input_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut app, None);
        assert_eq!((app.active_tab().input.as_str(), app.active_tab().input_cursor), ("", 0));
        // AltGr arrives as Ctrl+Alt with the composed character.
        handle_input_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT), &mut app, None);
        assert_eq!(app.active_tab().input, "@");
    }
}
