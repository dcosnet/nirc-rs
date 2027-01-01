//! Chat view rendering — naim-style message formatting.
//!
//! Timestamps use `[HH:MM:SS] ` (24-hour, trailing space), colored bold yellow.
//! Message prefixes follow naim conventions, modernized to Unicode where the
//! classic ASCII markers were purely decorative (system/error stars, file
//! transfer tag). IRC-protocol prefixes (`<nick>`, `nick:`, `* nick`, `-nick-`)
//! are preserved verbatim because they are conventions other IRC clients and
//! log parsers expect to recognize.
//!
//! Unicode modernization:
//! - System/notice prefix: `***` → `※ ` (U+203B REFERENCE MARK, used as a
//!   footnote / annotation marker in CJK typography — same semantic role as
//!   naim's `***`, without looking like a C comment delimiter or a shell
//!   glob).
//! - Error prefix: `*** Error: ` → `✗ Error: ` (U+2717 BALLOT X) — keeps the
//!   visual weight of three stars but uses a single Unicode glyph that reads
//!   unambiguously as "error / rejected".
//! - File transfer prefix: `[FILE]` → `⇄ ` (U+21C4 RIGHTWARDS ARROW OVER
//!   LEFTWARDS ARROW) — evokes bidirectional transfer more directly than the
//!   bracketed tag, and stays a single cell wide.
//! - IRC-protocol prefixes preserved: `<Nick>` (channel), `Nick:` (query/own),
//!   `* Nick` (action), `-Nick-` (notice) — these are RFC 1459 / ircII
//!   conventions and changing them would break copy-paste of logs into other
//!   tools.
//!
//! All rendering uses `buf.set_string()` with explicit coordinates for
//! character-level control.
//!
//! ## Formatting
//!
//! IRC formatting codes and ANSI colours (see `core::format`) work on every
//! protocol. On protocols other than IRC, bodies may also carry markup:
//! `<B>`, `<I>`, `<U>`, `<R>` (reverse) and `<FONT COLOR="red">` or
//! `COLOR="#RRGGBB"` (nearest of 8 colours). Tags nest; anything else in
//! angle brackets is shown as typed.

use crate::core::format::{Color as AnsiColor, ColorMode};
use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use crate::tui::foundation::{NaimColor, NaimPalette, NaimStyle, Theme};
use chrono::Timelike;
use ratatui::prelude::*;
use ratatui::style::Modifier;
use ratatui::widgets::Widget;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use std::collections::HashSet;

// ─── ChatView widget ────────────────────────────────────────────────────────

/// Chat area renderer.
///
/// Borrows the message slice for the lifetime of the widget and never
/// clones it: it is drawn about 12 times a second and only read.
pub struct ChatView<'a> {
    messages: &'a [ChatMessage],
    palette: NaimPalette,
    highlight_nicks: HashSet<String>,
    scroll_offset: usize,
    /// Rows of the lowest message that are below the window.
    rows_below: usize,
    /// Draw the `[HH:MM:SS]` column (`appearance.show_timestamps`).
    timestamps: bool,
    colors: ColorMode,
    /// The message `/search` found; its time is shown inverted.
    found: Option<&'a str>,
}

impl<'a> ChatView<'a> {
    /// Create from a `Theme` (alternate `Theme` API).
    pub fn new(
        messages: &'a [ChatMessage],
        theme: &Theme,
        highlight_nicks: &HashSet<String>,
        scroll_offset: usize,
    ) -> Self {
        let palette = NaimPalette::from_theme(theme);
        Self::with_palette(messages, &palette, highlight_nicks, scroll_offset)
    }

    /// Create with the naim `NaimPalette`.
    pub fn with_palette(
        messages: &'a [ChatMessage],
        palette: &NaimPalette,
        highlight_nicks: &HashSet<String>,
        scroll_offset: usize,
    ) -> Self {
        Self {
            messages,
            found: None,
            palette: palette.clone(),
            highlight_nicks: highlight_nicks.clone(),
            scroll_offset,
            rows_below: 0,
            timestamps: true,
            colors: ColorMode::default(),
        }
    }

    /// Leave out this many rows of the lowest message.
    pub fn rows_below(mut self, rows: usize) -> Self {
        self.rows_below = rows;
        self
    }

    /// Show or hide the timestamp column.
    pub fn timestamps(mut self, on: bool) -> Self {
        self.timestamps = on;
        self
    }

    /// What the terminal can show.
    pub fn colors(mut self, mode: ColorMode) -> Self {
        self.colors = mode;
        self
    }

    /// Mark the message with this id.
    pub fn found(mut self, id: Option<&'a str>) -> Self {
        self.found = id;
        self
    }

    /// Width of the timestamp column (0 when hidden).
    fn ts_width(&self) -> u16 {
        if self.timestamps { Self::format_timestamp(&chrono::Utc::now()).len() as u16 } else { 0 }
    }

    /// Format timestamp as `[HH:MM:SS] ` (naim default).
    fn format_timestamp(t: &chrono::DateTime<chrono::Utc>) -> String {
        let t = t.with_timezone(&chrono::Local);
        format!(
            "[{:02}:{:02}:{:02}] ",
            t.hour(),
            t.minute(),
            t.second()
        )
    }

    /// Format a remote (server-provided) timestamp distinctively using
    /// parentheses: `(HH:MM:SS) `. This gives an immediate visual cue that the
    /// time was confirmed by the server, not the local clock.
    fn format_remote_timestamp(t: &chrono::DateTime<chrono::Utc>) -> String {
        let t = t.with_timezone(&chrono::Local);
        format!(
            "({:02}:{:02}:{:02}) ",
            t.hour(),
            t.minute(),
            t.second()
        )
    }

    /// Check if a message contains a highlighted nick.
    fn is_highlighted(&self, msg: &ChatMessage) -> bool {
        if msg.is_own {
            return false;
        }
        self.highlight_nicks.iter().any(|n| crate::core::format::mentions(&msg.body, n))
    }

    /// Check if the message source looks like a channel (starts with # or !).
    fn is_channel(msg: &ChatMessage) -> bool {
        msg.source.starts_with('#') || msg.source.starts_with('!')
    }

    /// Timestamp column of a message.
    fn stamp(&self, msg: &ChatMessage) -> (String, Style) {
        // ── Timestamp ───────────────────────────────────────────────
        // D2: timestamp color shifts by protocol — subtle per-protocol visual
        // identity so switching tabs gives a color-shift cue. IRC keeps the
        // `event_fg` (yellow) default.
        //
        // C-3.3: Server-provided timestamps (IRCv3 server-time, Matrix
        // origin_server_ts) are rendered with parentheses instead of brackets
        // and a dimmer style to visually distinguish them from local-clock
        // timestamps.
        if !self.timestamps {
            (String::new(), NaimStyle::fg(self.palette.text_fg))
        } else if msg.remote_ts {
            let ts_str = Self::format_remote_timestamp(&msg.timestamp);
            // Use dimmed ratatui Color values for remote timestamps — these
            // use the terminal's "bright" counterpart (indices 8–15) to
            // provide a subtle but distinct appearance.
            use ratatui::style::Color;
            // Protocol-to-dim-color lookup. Explicit match — no discriminant coupling.
            let dim_color = match msg.protocol {
                ProtocolType::Irc => Color::DarkGray,
                #[cfg(feature = "matrix")]
                ProtocolType::Matrix => Color::Magenta,
                #[cfg(feature = "adc")]
                ProtocolType::Adc => Color::Blue,
                #[cfg(feature = "discord")]
                ProtocolType::Discord => Color::Gray,
                #[cfg(feature = "stoat")]
                ProtocolType::Stoat => Color::Yellow,
                #[cfg(feature = "dcts")]
                ProtocolType::Dcts => Color::Green,
            };
            (ts_str, ratatui::style::Style::default().fg(dim_color))
        } else {
            let ts_str = Self::format_timestamp(&msg.timestamp);
            // IRC timestamps use the theme's event colour; other protocols
            // use their protocol colour.
            let ts_color = if msg.protocol == ProtocolType::Irc { self.palette.event_fg } else { msg.protocol.naim_color() };
            (ts_str, NaimStyle::bold(ts_color))
        }
    }

    /// What stands before the body (sender, markers) and the body's style.
    fn head(&self, msg: &ChatMessage) -> (Vec<(String, Style)>, Style) {
        let p = &self.palette;
        let text = NaimStyle::fg(p.text_fg);
        let sender = |s: String, c| (s, NaimStyle::bold(c));
        match &msg.kind {
            MessageKind::Text => {
                let highlighted = self.is_highlighted(msg);
                let head = if msg.is_own {
                    vec![sender(format!("{}: ", msg.sender), p.self_fg)]
                } else if Self::is_channel(msg) && highlighted {
                    // The marker and bold yellow make a line that mentions
                    // you stand out when scanning the buffer.
                    vec![
                        ("\u{25ba}".to_owned(), NaimStyle::bold(NaimColor::Red)),
                        sender(format!("<{}> ", msg.sender), p.buddy_waiting_fg),
                    ]
                } else if Self::is_channel(msg) {
                    vec![sender(format!("<{}> ", msg.sender), p.buddy_fg)]
                } else {
                    vec![sender(format!("{}: ", msg.sender), p.buddy_fg)]
                };
                (head, if highlighted { NaimStyle::bold(p.buddy_waiting_fg) } else { text })
            }
            MessageKind::Action => (
                vec![("* ".to_owned(), NaimStyle::fg(p.buddy_fg)), sender(format!("{} ", msg.sender), p.buddy_fg)],
                text,
            ),
            // Connection notice: ※ body
            MessageKind::Notice if msg.sender.is_empty() => (
                vec![("\u{203B} ".to_owned(), NaimStyle::bold(p.event_alt_fg))],
                NaimStyle::bold(p.event_fg),
            ),
            // User notice: -Name- body
            MessageKind::Notice => {
                let style = NaimStyle::fg(p.event_fg);
                (vec![(format!("-{}- ", msg.sender), style)], style)
            }
            MessageKind::Private => {
                let color = if msg.is_own { p.self_fg } else { p.buddy_fg };
                (vec![sender(format!("{}: ", msg.sender), color)], text)
            }
            MessageKind::Error => (
                vec![
                    ("\u{2717} ".to_owned(), NaimStyle::bold(p.event_alt_fg)),
                    ("Error: ".to_owned(), NaimStyle::bold(p.event_fg)),
                ],
                NaimStyle::bold(p.event_fg),
            ),
            // White on red over the whole line: readable as "stop and look"
            // at a glance. The warning sign is already in the body.
            MessageKind::Alert => {
                let style = NaimStyle::bold_pair(NaimColor::White, NaimColor::Red);
                (vec![(" ".to_owned(), style)], style)
            }
            MessageKind::FileTransfer { filename, size_bytes, .. } => {
                let sz = if *size_bytes > 1_048_576 {
                    format!("{:.1} MB", *size_bytes as f64 / 1_048_576.0)
                } else if *size_bytes > 1024 {
                    format!("{:.1} KB", *size_bytes as f64 / 1024.0)
                } else {
                    format!("{size_bytes} B")
                };
                let style = NaimStyle::fg(p.buddy_fg);
                (vec![(format!("\u{21C4} {filename} ({sz}): "), style)], style)
            }
        }
    }
}

impl ChatView<'_> {
    /// Rows message `i` takes up.
    fn rows_of(&self, i: usize, width: usize) -> usize {
        let (head, style) = self.head(&self.messages[i]);
        let head_width: usize = head.iter().map(|(t, _)| t.width()).sum();
        wrap_text(&Body::new(&self.messages[i], style, self.colors).text, width.saturating_sub(head_width), width).len().max(1)
    }

    /// The position `by` rows further up (down when negative), as messages
    /// below the window and rows of the lowest message below it. Stops at the
    /// end, and where the first row of the oldest message is at the top.
    pub fn scrolled(&self, area: Rect, by: isize) -> (usize, usize) {
        if self.messages.is_empty() || area.width == 0 || area.height == 0 { return (0, 0); }
        let width = (area.width - self.ts_width().min(area.width - 1)) as usize;
        let last = self.messages.len() - 1;
        let mut i = last - self.scroll_offset.min(last);
        // The window may have become wider since.
        let mut below = self.rows_below.min(self.rows_of(i, width) - 1);
        if by >= 0 {
            below += by as usize;
            loop {
                let rows = self.rows_of(i, width);
                if below < rows { break; }
                if i == 0 { below = rows - 1; break; }
                below -= rows;
                i -= 1;
            }
            // Rows from the oldest message on that fill the window.
            let (mut rows, mut top) = (0, None);
            for k in 0..=last {
                rows += self.rows_of(k, width);
                if rows >= area.height as usize { top = Some((k, rows - area.height as usize)); break; }
            }
            let Some((k, rest)) = top else { return (0, 0) };
            if i < k || (i == k && below > rest) { (i, below) = (k, rest); }
        } else {
            let mut left = by.unsigned_abs();
            while left > below {
                if i == last { return (0, 0); }
                left -= below;
                i += 1;
                below = self.rows_of(i, width);
            }
            below -= left;
        }
        (last - i, below)
    }
}

impl Widget for ChatView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width == 0 || self.messages.is_empty() {
            return;
        }
        let indent = self.ts_width().min(area.width - 1);
        let width = (area.width - indent) as usize;
        let last = self.messages.len() - 1;
        let newest = last - self.scroll_offset.min(last);
        // Newest message at the bottom, going up until the area is full.
        let mut bottom = area.y + area.height;
        let mut skip = self.rows_below;
        for msg in self.messages[..=newest].iter().rev() {
            if bottom == area.y {
                break;
            }
            let (head, style) = self.head(msg);
            let head_width: usize = head.iter().map(|(t, _)| t.width()).sum();
            let body = Body::new(msg, style, self.colors);
            let rows = wrap_text(&body.text, width.saturating_sub(head_width), width);
            for (k, row) in rows.iter().enumerate().rev().skip(std::mem::take(&mut skip)) {
                if bottom == area.y {
                    break;
                }
                bottom -= 1;
                let mut x = area.x + indent;
                let max_x = area.x + area.width;
                if msg.kind == MessageKind::Alert {
                    buf.set_style(Rect::new(x, bottom, max_x - x, 1), style);
                }
                if k == 0 {
                    let (ts, mut ts_style) = self.stamp(msg);
                    if self.found == Some(msg.id.as_str()) { ts_style = ts_style.add_modifier(ratatui::style::Modifier::REVERSED); }
                    buf.set_stringn(area.x, bottom, &ts, indent as usize, ts_style);
                    for (text, st) in &head {
                        x = buf.set_stringn(x, bottom, text, (max_x - x) as usize, *st).0;
                    }
                }
                body.draw(row.clone(), buf, x, bottom, max_x);
            }
        }
    }
}

/// A message body as plain text plus the style of each stretch of it.
struct Body {
    text: String,
    /// (end byte, style), in order.
    runs: Vec<(usize, Style)>,
}

impl Body {
    /// Formatting codes become styles; markup tags too, except on IRC, where
    /// `<b>` or `<stdio.h>` is something a person typed. URLs are underlined.
    fn new(msg: &ChatMessage, base: Style, colors: ColorMode) -> Self {
        let mut text = String::new();
        let mut runs: Vec<(usize, Style)> = Vec::new();
        let pieces = crate::core::format::parse(&msg.body);
        let colors = colors.for_message(&pieces);
        for (piece, attrs) in pieces {
            let style = attrs_style(attrs, base, colors);
            let parts = if msg.protocol == ProtocolType::Irc { vec![(piece, style)] } else { parse_markup(&piece, style) };
            for (t, st) in parts {
                text.push_str(&t);
                runs.push((text.len(), st));
            }
        }
        for url in crate::tui::media::detect_urls(&text) {
            runs = underline(runs, url.byte_start, url.byte_end);
        }
        Self { text, runs }
    }

    /// Draw the bytes of `row` starting at `x`.
    fn draw(&self, row: std::ops::Range<usize>, buf: &mut Buffer, mut x: u16, y: u16, max_x: u16) {
        let mut start = 0;
        for &(end, style) in &self.runs {
            let (a, b) = (start.max(row.start), end.min(row.end));
            if a < b && x < max_x {
                let from = x;
                x = buf.set_stringn(x, y, &self.text[a..b], (max_x - x) as usize, style).0;
                // Bold makes many terminals brighten the text colour but not
                // the background, which would show between two blocks.
                for cx in from..x {
                    let cell = &mut buf[(cx, y)];
                    if cell.symbol().chars().next().is_some_and(crate::core::format::is_block) {
                        cell.modifier.remove(Modifier::BOLD);
                    }
                }
            }
            start = end;
        }
    }
}

/// Mark the bytes `from..to` as a link.
fn underline(runs: Vec<(usize, Style)>, from: usize, to: usize) -> Vec<(usize, Style)> {
    let mut out = Vec::with_capacity(runs.len() + 2);
    let mut start = 0;
    for (end, style) in runs {
        let link = style.add_modifier(Modifier::UNDERLINED).fg(Color::Cyan);
        for (stop, st) in [(from.clamp(start, end), style), (to.clamp(start, end), link), (end, style)] {
            if stop > start {
                out.push((stop, st));
                start = stop;
            }
        }
    }
    out
}

/// Formatting on top of the style a message line has.
fn attrs_style(a: crate::core::format::Attrs, base: Style, colors: ColorMode) -> Style {
    let mut s = base;
    // In ANSI art bold is how the bright colours 8-15 are written.
    let fg = match a.fg {
        Some(AnsiColor::Index(n)) if n < 8 && a.bold => Some(AnsiColor::Index(n + 8)),
        c => c,
    };
    if let Some(c) = fg { s = s.fg(c.to_terminal(colors)); }
    if let Some(c) = a.bg { s = s.bg(c.to_terminal(colors)); }
    for (on, m) in [
        (a.bold, Modifier::BOLD),
        (a.italic, Modifier::ITALIC),
        (a.underline, Modifier::UNDERLINED),
        (a.strike, Modifier::CROSSED_OUT),
        (a.reverse, Modifier::REVERSED),
    ] {
        if on { s = s.add_modifier(m); }
    }
    s
}

/// Break `text` into rows and return their byte ranges.
///
/// The first row has `first` columns (the sender takes the rest), the others
/// have `rest`. Rows break at a space where there is one, inside a word
/// otherwise, and always at a newline. Only the space a row breaks at is left
/// out: leading and repeated spaces stay, because drawings are made of them.
fn wrap_text(text: &str, first: usize, rest: usize) -> Vec<std::ops::Range<usize>> {
    let rest = rest.max(1);
    let mut rows = Vec::new();
    let mut avail = first;
    // Next to nothing left beside a long name: start below it.
    if first < rest.min(8) && !text.is_empty() {
        rows.push(0..0);
        avail = rest;
    }
    let mut line_start = 0;
    for line in text.split('\n') {
        let line_end = line_start + line.len();
        let (mut start, mut used) = (line_start, 0);
        let mut space: Option<usize> = None;
        let mut word_seen = false;
        for (off, ch) in line.char_indices() {
            let i = line_start + off;
            let w = ch.width().unwrap_or(0);
            if used + w > avail && used > 0 {
                let next = match (ch, space) {
                    (' ', _) => { rows.push(start..i); i + 1 }
                    (_, Some(sp)) => { rows.push(start..sp); sp + 1 }
                    _ => { rows.push(start..i); i }
                };
                start = next;
                used = text.get(start..i).map_or(0, |t| t.width());
                avail = rest;
                space = None;
                if ch == ' ' {
                    word_seen = false;
                    continue;
                }
            }
            used += w;
            if ch != ' ' {
                word_seen = true;
            } else if word_seen {
                space = Some(i);
            }
        }
        rows.push(start.min(line_end)..line_end);
        avail = rest;
        line_start = line_end + 1;
    }
    rows
}

#[cfg(test)]
mod view_tests {
    use super::*;

    fn wrapped(text: &str, first: usize, rest: usize) -> Vec<&str> {
        wrap_text(text, first, rest).into_iter().map(|r| &text[r]).collect()
    }

    fn msg(body: &str) -> ChatMessage {
        ChatMessage::text(ProtocolType::Irc, "#art", "al", body, false)
    }

    /// Draw without timestamps and return the rows as text and the buffer.
    fn draw(m: &[ChatMessage], w: u16, h: u16) -> (Vec<String>, Buffer) {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        ChatView::with_palette(m, &NaimPalette::default(), &HashSet::new(), 0).timestamps(false).render(area, &mut buf);
        let rows = (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_owned()).collect();
        (rows, buf)
    }

    #[test]
    fn wraps_at_words_and_inside_long_ones() {
        assert_eq!(wrapped("hello world foo bar", 11, 11), ["hello world", "foo bar"]);
        assert_eq!(wrapped("abcdefghijklmnopqrstuvwxyz", 10, 10), ["abcdefghij", "klmnopqrst", "uvwxyz"]);
        assert_eq!(wrapped("", 10, 10), [""]);
        assert_eq!(wrapped("a\n\nb", 10, 10), ["a", "", "b"]);
    }

    #[test]
    fn keeps_the_spaces_of_drawings() {
        assert_eq!(wrapped("   /\\   /\\", 20, 20), ["   /\\   /\\"]);
        assert_eq!(wrapped("     ", 10, 10), ["     "]);
    }

    #[test]
    fn wrapping_loses_nothing() {
        let text = "one  two three \u{4f60}\u{597d} https://example.org/a/very/long/path x   y end";
        for first in 0..30 {
            for rest in 1..30 {
                let got: String = wrapped(text, first.min(rest), rest).concat();
                assert_eq!(got.replace(' ', ""), text.replace(' ', ""), "{first} {rest}");
            }
        }
    }

    #[test]
    fn text_beside_the_sender_is_complete() {
        let words: Vec<String> = (0..30).map(|n| format!("word{n}")).collect();
        let (rows, _) = draw(&[msg(&words.join(" "))], 40, 10);
        let shown = rows.join(" ");
        for w in &words {
            assert!(shown.split_whitespace().any(|s| s == w), "{w} is missing: {rows:?}");
        }
    }

    #[test]
    fn colors_reach_the_screen() {
        let (rows, buf) = draw(&[msg("\x030,4 \u{2588}\x0f ok")], 20, 1);
        assert_eq!(rows[0], "<al>  \u{2588} ok");
        assert_eq!((buf[(5, 0)].fg, buf[(5, 0)].bg), (Color::Indexed(231), Color::Indexed(196)));
        assert_eq!(buf[(6, 0)].bg, Color::Indexed(196));
        assert_eq!(buf[(8, 0)].bg, Color::Reset);
    }

    #[test]
    fn blocks_are_never_bold() {
        let (_, buf) = draw(&[msg("\x02\x035,5\u{2588}a\x03 \x1b[31mb")], 20, 1);
        assert!(!buf[(5, 0)].modifier.contains(Modifier::BOLD) && buf[(6, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(5, 0)].fg, buf[(5, 0)].bg);
        assert_eq!(buf[(8, 0)].fg, Color::Indexed(9), "bold red is bright red");
    }

    #[test]
    fn color_continues_on_the_next_row() {
        let (_, buf) = draw(&[msg("\x0312aaaa bbbb cccc dddd eeee")], 16, 4);
        assert_eq!(buf[(0, 3)].fg, Color::Indexed(12));
    }

    #[test]
    fn irc_text_in_angle_brackets_is_text() {
        let (rows, _) = draw(&[msg("#include <stdio.h> a<b>c")], 60, 1);
        assert_eq!(rows[0], "<al> #include <stdio.h> a<b>c");
    }

    #[test]
    fn links_are_underlined_inside_colors() {
        let (_, buf) = draw(&[msg("\x034see http://a.example/\x03x now")], 60, 1);
        assert_eq!(buf[(5, 0)].fg, Color::Indexed(9));
        assert!(buf[(9, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(!buf[(6, 0)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn tiny_windows_do_not_panic() {
        let m = [msg("\x034,1\u{4f60}\u{597d} hello"), ChatMessage::alert(ProtocolType::Irc, "#a", "x", "probe")];
        for w in 0..14 { for h in 0..4 { draw(&m, w, h); } }
    }
}

/// A parsed segment of markup: a piece of text plus the style to render it with.
type MarkupSegment = (String, Style);

/// Parse a string containing HTML-like markup tags into a list of (text, style)
/// segments. The `base_style` is the style applied to text outside any tag.
///
/// Supported tags (case-insensitive):
/// - `<B>`, `</B>`     — bold
/// - `<I>`, `</I>`     — italic (rendered with `add_modifier(Modifier::ITALIC)`)
/// - `<U>`, `</U>`     — underline
/// - `<R>`, `</R>`     — reverse video
/// - `<FONT COLOR="X">`, `</FONT>` — set foreground color
///
/// Nesting is supported (e.g. `<B>bold <I>both</I></B>`). Closing tags pop the
/// most recent matching open tag. Mismatched closes (e.g. `</I>` when no `<I>`
/// is open) are ignored. Anything else in angle brackets is text.
pub fn parse_markup(input: &str, base_style: Style) -> Vec<MarkupSegment> {
    let mut segments: Vec<MarkupSegment> = Vec::new();
    let mut stack: Vec<Style> = vec![base_style];
    let mut current_text = String::new();

    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Find the matching '>'
            if let Some(end) = find_tag_end(input, i) {
                if !is_markup(&input[i + 1..end]) {
                    current_text.push('<');
                    i += 1;
                    continue;
                }
                // Flush any pending text with the current style
                if !current_text.is_empty() {
                    let style = *stack.last().unwrap();
                    segments.push((std::mem::take(&mut current_text), style));
                }
                let tag = &input[i + 1..end];
                apply_tag(tag, &mut stack);
                i = end + 1;
                continue;
            }
            // No closing '>' — treat '<' as literal text
            current_text.push('<');
            i += 1;
        } else {
            // Push the UTF-8 char starting at i
            let ch = input[i..].chars().next().unwrap();
            current_text.push(ch);
            i += ch.len_utf8();
        }
    }
    if !current_text.is_empty() {
        let style = *stack.last().unwrap();
        segments.push((current_text, style));
    }
    segments
}

/// Whether the text between `<` and `>` is one of the supported tags.
fn is_markup(tag: &str) -> bool {
    let name = tag.strip_prefix('/').unwrap_or(tag).split(char::is_whitespace).next().unwrap_or("");
    ["B", "I", "U", "R", "FONT"].iter().any(|t| name.eq_ignore_ascii_case(t))
}

/// Find the index of the `>` that closes a tag starting at `start` (which must
/// be `<`). Returns None if no closing `>` is found on the same line.
fn find_tag_end(input: &str, start: usize) -> Option<usize> {
    input[start + 1..].find('>').map(|offset| start + 1 + offset)
}

/// Apply a markup tag to the style stack. `tag` is the text between `<` and `>`,
/// e.g. `B`, `/B`, `FONT COLOR="red"`.
fn apply_tag(tag: &str, stack: &mut Vec<Style>) {
    let tag = tag.trim();
    let (is_close, body) = if let Some(rest) = tag.strip_prefix('/') {
        (true, rest.trim())
    } else {
        (false, tag)
    };

    // Extract just the tag name (first word, before any space or attribute).
    // For `<FONT COLOR="red">`, body is `FONT COLOR="red"` and tag_name is `FONT`.
    let tag_name: String = body.split_whitespace().next().unwrap_or("").to_uppercase();

    if is_close {
        // Pop the most recent matching open tag. We track open tags via their
        // name suffix on the stack — but since we only have Styles on the stack,
        // we just pop the topmost entry (matching naim's lenient behavior).
        // Only pop if there's more than the base style on the stack.
        match tag_name.as_str() {
            "B" | "I" | "U" | "R" | "FONT"
                if stack.len() > 1 => {
                    stack.pop();
                }
            _ => {}  // unknown close tag — ignore
        }
        return;
    }

    let current = *stack.last().unwrap();
    let new_style = match tag_name.as_str() {
        "B" => current.add_modifier(Modifier::BOLD),
        "I" => current.add_modifier(Modifier::ITALIC),
        "U" => current.add_modifier(Modifier::UNDERLINED),
        "R" => current.add_modifier(Modifier::REVERSED),
        "FONT" => {
            // Parse COLOR="..." attribute (case-insensitive) from the full body.
            if let Some(color) = parse_font_color(body) {
                if let Some(naim_color) = NaimColor::from_name(&color) {
                    current.fg(naim_color.to_ratatui())
                } else if let Some(naim_color) = parse_hex_color(&color) {
                    current.fg(naim_color.to_ratatui())
                } else {
                    current  // unknown color name — leave unchanged
                }
            } else {
                current  // no COLOR attribute — no-op
            }
        }
        _ => current,  // unknown open tag — no-op
    };
    stack.push(new_style);
}

/// Extract the `COLOR="..."` value from a FONT tag's content.
/// `name` is the part after `<` and before `>`, e.g. `FONT COLOR="red"`.
/// Returns the color string (e.g. `red`), or None if no COLOR attribute.
fn parse_font_color(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let key = "color=";
    let idx = lower.find(key)?;
    let after = &name[idx + key.len()..];
    let after = after.trim_start();
    if let Some(quoted) = after.strip_prefix('"').or_else(|| after.strip_prefix('\'')) {
        let quote = after.as_bytes()[0] as char;
        let end = quoted.find(quote)?;
        Some(quoted[..end].to_owned())
    } else {
        // Unquoted value — take up to next whitespace
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        if end == 0 { None } else { Some(after[..end].to_owned()) }
    }
}

/// Parse a `#RRGGBB` hex color into the nearest `NaimColor` (8-color approximation).
/// Returns None if the string isn't a valid `#RRGGBB`.
///
/// Parses bytes, not `&s[0..2]`-style string slices: a slice that cuts a
/// multi-byte character (`<FONT COLOR="#aébcd">`) would panic, and this runs
/// inside the draw closure, so it must never panic on user text.
fn parse_hex_color(s: &str) -> Option<NaimColor> {
    let s = s.strip_prefix('#')?;
    let bytes = s.as_bytes();
    if bytes.len() != 6 { return None; }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let r = (hex_val(bytes[0])? << 4) | hex_val(bytes[1])?;
    let g = (hex_val(bytes[2])? << 4) | hex_val(bytes[3])?;
    let b = (hex_val(bytes[4])? << 4) | hex_val(bytes[5])?;
    Some(nearest_8_color(r, g, b))
}

/// Map an RGB triple to the nearest of the 8 terminal colors.
/// Uses simple Euclidean distance in RGB space, with a threshold for "dark =
/// black" and "bright = white" heuristics. Bright variants (R+G+B > 480) map
/// to White; dark variants (R+G+B < 192) map to Clear (Black).
fn nearest_8_color(r: u8, g: u8, b: u8) -> NaimColor {
    let sum = r as u32 + g as u32 + b as u32;
    if sum < 192 { return NaimColor::Clear; }
    if sum > 600 { return NaimColor::White; }

    // Standard ANSI 8-color palette (R, G, B)
    let palette: [(NaimColor, u8, u8, u8); 8] = [
        (NaimColor::Clear,   0,   0,   0),
        (NaimColor::Red,   205,   0,   0),
        (NaimColor::Green,   0, 205,   0),
        (NaimColor::Yellow, 205, 205,   0),
        (NaimColor::Blue,    0,   0, 238),
        (NaimColor::Magenta, 205, 0, 205),
        (NaimColor::Cyan,    0, 205, 205),
        (NaimColor::White, 229, 229, 229),
    ];
    let mut best = NaimColor::White;
    let mut best_dist = u32::MAX;
    for (color, pr, pg, pb) in palette.iter() {
        let dr = r as i32 - *pr as i32;
        let dg = g as i32 - *pg as i32;
        let db = b as i32 - *pb as i32;
        let dist = (dr * dr + dg * dg + db * db) as u32;
        if dist < best_dist {
            best_dist = dist;
            best = *color;
        }
    }
    best
}

#[cfg(test)]
mod markup_tests {
    use super::*;

    fn base() -> Style { Style::default().fg(ratatui::style::Color::White) }

    fn has_mod(s: Style, m: Modifier) -> bool { s.add_modifier.contains(m) }

    #[test]
    fn plain_text_no_tags() {
        let segs = parse_markup("hello world", base());
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0, "hello world");
        assert_eq!(segs[0].1, base());
    }

    #[test]
    fn bold_tag() {
        let segs = parse_markup("<B>bold</B>", base());
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0, "bold");
        assert!(has_mod(segs[0].1, Modifier::BOLD));
    }

    #[test]
    fn mixed_bold_plain() {
        let segs = parse_markup("plain <B>bold</B> plain", base());
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].0, "plain ");
        assert!(!has_mod(segs[0].1, Modifier::BOLD));
        assert_eq!(segs[1].0, "bold");
        assert!(has_mod(segs[1].1, Modifier::BOLD));
        assert_eq!(segs[2].0, " plain");
        assert!(!has_mod(segs[2].1, Modifier::BOLD));
    }

    #[test]
    fn nested_tags() {
        let segs = parse_markup("<B>bold <I>both</I></B>", base());
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].0, "bold ");
        assert!(has_mod(segs[0].1, Modifier::BOLD));
        assert!(!has_mod(segs[0].1, Modifier::ITALIC));
        assert_eq!(segs[1].0, "both");
        assert!(has_mod(segs[1].1, Modifier::BOLD));
        assert!(has_mod(segs[1].1, Modifier::ITALIC));
    }

    #[test]
    fn underline_tag() {
        let segs = parse_markup("<U>under</U>", base());
        assert!(has_mod(segs[0].1, Modifier::UNDERLINED));
    }

    #[test]
    fn reverse_tag() {
        let segs = parse_markup("<R>rev</R>", base());
        assert!(has_mod(segs[0].1, Modifier::REVERSED));
    }

    #[test]
    fn font_color_named() {
        let segs = parse_markup(r##"<FONT COLOR="red">red text</FONT>"##, base());
        assert_eq!(segs[0].0, "red text");
        assert_eq!(segs[0].1.fg, Some(ratatui::style::Color::Red));
    }

    #[test]
    fn font_color_case_insensitive() {
        let segs = parse_markup(r##"<font color="CYAN">x</font>"##, base());
        assert_eq!(segs[0].1.fg, Some(ratatui::style::Color::Cyan));
    }

    #[test]
    fn font_color_hex_red() {
        let segs = parse_markup(r##"<FONT COLOR="#FF0000">x</FONT>"##, base());
        assert_eq!(segs[0].1.fg, Some(ratatui::style::Color::Red));
    }

    #[test]
    fn font_color_hex_blue() {
        let segs = parse_markup(r##"<FONT COLOR="#0000FF">x</FONT>"##, base());
        assert_eq!(segs[0].1.fg, Some(ratatui::style::Color::Blue));
    }

    #[test]
    fn other_angle_brackets_are_text() {
        let segs = parse_markup("<FOO>kept</FOO> a < b > c", base());
        assert_eq!(segs[0].0, "<FOO>kept</FOO> a < b > c");
        assert_eq!(segs[0].1, base());  // no modifier change
    }

    #[test]
    fn unclosed_tag_literal() {
        // No closing '>' on the open tag — render literally
        let segs = parse_markup("<B no close", base());
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0, "<B no close");
    }

    #[test]
    fn close_without_open_is_noop() {
        let segs = parse_markup("plain </B> text", base());
        // 3 segments: "plain ", "" (empty, no modifier), " text"
        assert!(segs.len() >= 2);
        assert_eq!(segs[0].0, "plain ");
    }

    #[test]
    fn nearest_8_color_thresholds() {
        assert_eq!(nearest_8_color(0, 0, 0), NaimColor::Clear);       // black
        assert_eq!(nearest_8_color(255, 255, 255), NaimColor::White);  // white
        assert_eq!(nearest_8_color(255, 0, 0), NaimColor::Red);
        assert_eq!(nearest_8_color(0, 255, 0), NaimColor::Green);
        assert_eq!(nearest_8_color(0, 0, 255), NaimColor::Blue);
        assert_eq!(nearest_8_color(255, 255, 0), NaimColor::Yellow);
        assert_eq!(nearest_8_color(255, 0, 255), NaimColor::Magenta);
        assert_eq!(nearest_8_color(0, 255, 255), NaimColor::Cyan);
    }

    #[test]
    fn parse_hex_color_valid() {
        assert_eq!(parse_hex_color("#FF0000"), Some(NaimColor::Red));
        assert_eq!(parse_hex_color("#00FF00"), Some(NaimColor::Green));
        assert_eq!(parse_hex_color("#0000FF"), Some(NaimColor::Blue));
    }

    #[test]
    fn parse_hex_color_invalid() {
        assert_eq!(parse_hex_color("FF0000"), None);  // missing #
        assert_eq!(parse_hex_color("#FF"), None);      // too short
        assert_eq!(parse_hex_color("#GGGGGG"), None);  // non-hex
    }

    #[test]
    fn every_row_can_be_scrolled_to() {
        // The middle message is taller than the window.
        let tall = (0..40).map(|i| format!("tall {i}")).collect::<Vec<_>>().join("\n");
        let m: Vec<ChatMessage> = ["first", &tall, "last"].iter().map(|b| ChatMessage::notice(ProtocolType::Irc, "x", b)).collect();
        let area = Rect::new(0, 0, 60, 10);
        let (palette, nicks) = (NaimPalette::default(), HashSet::new());
        let view = |at: (usize, usize)| ChatView::with_palette(&m, &palette, &nicks, at.0).rows_below(at.1).timestamps(false);
        let rows = |at| {
            let mut buf = Buffer::empty(area);
            view(at).render(area, &mut buf);
            (0..area.height).map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_owned()).collect::<String>().trim().to_owned()).collect::<Vec<_>>()
        };
        let mut at = (0, 0);
        assert!(rows(at)[9].ends_with("last"));
        // 42 rows, 10 of them shown.
        let mut way = vec![at];
        for _ in 0..32 {
            let before = rows(at);
            at = view(at).scrolled(area, 1);
            assert_eq!(rows(at)[1..], before[..9]);
            way.push(at);
        }
        assert!(rows(at)[0].ends_with("first"));
        assert_eq!(view(at).scrolled(area, 1), at);
        assert_eq!(view((0, 0)).scrolled(area, 1000), at);
        for back in way.iter().rev().skip(1) {
            at = view(at).scrolled(area, -1);
            assert_eq!(at, *back);
        }
        assert_eq!(view(at).scrolled(area, -5), (0, 0));
        let top = view((0, 0)).scrolled(area, 32);
        assert_eq!(view(view(top).scrolled(area, -8)).scrolled(area, 8), top);
        // Everything fits: nothing to scroll.
        assert_eq!(view((0, 0)).scrolled(Rect::new(0, 0, 60, 50), 8), (0, 0));
    }
}
