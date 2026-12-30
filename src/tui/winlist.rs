//! Naim-style window list (right-side buddy/chat list panel).
//!
//! Renders a vertical list of open windows on the right edge of the chat area,
//! overlaid (not a separate layout block). Uses box-drawing characters and
//! right-justified entry names, matching the original naim C client.
//!
//! ## Protocol badges
//!
//! Each entry is prefixed with a 1-character protocol badge followed by a
//! space, colored by protocol (IRC=Cyan I, Matrix=Magenta M, ADC=Blue A,
//! Discord=White D, Stoat=Yellow S, DCTS=Green C).
//! This makes it visually obvious which protocol a tab belongs to when
//! multiple protocols are connected simultaneously.
//!
//! ```
//! ┌ IRC
//! ├> I #rust      ← IRC channel, waiting/unread (cyan badge)
//! │  M matrix-room← Matrix room, current (magenta badge)
//! └  D discord    ← Discord channel, last entry (white badge)
//! ```
//!
//! Badges are left out when the content area is narrower than 8 columns.
//!
//! ## Performance
//!
//! `WinlistWidget` takes `&[WinlistEntry]`, not `&[Tab]`. Callers
//! build the slice by *borrowing* tabs from `App` and projecting only the
//! fields the widget needs (`id`, `title`, `protocol`, `unread`,
//! `highlights`). This avoids deep-cloning every `Tab` (which contains
//! the entire `Vec<ChatMessage>` history — easily thousands of `String`s per
//! tab) on every frame. On a 10-day session with 7 channels this drops the
//! per-frame allocation cost of the winlist from "megabytes of String clones
//! 12.5×/sec" to zero.

use crate::core::app::Tab;
use crate::core::protocol::ProtocolType;
use crate::tui::foundation::{NaimColor, NaimPalette, NaimStyle};
use ratatui::prelude::*;
use ratatui::widgets::Widget;

/// Lightweight, `Copy` projection of the `Tab` fields the winlist actually
/// renders. Built by the caller (typically `main.rs`'s draw closure) by
/// borrowing each `Tab` and copying only these fields out — no `String`
/// clones from the message history.
///
/// `Copy` makes it trivial to collect into a `Vec` and pass by slice without
/// lifetime gymnastics. The `id` is included so the caller can find the
/// active entry in the filtered list (which may differ from the unfiltered
/// `App::active_tab_index()`).
#[derive(Debug, Clone, Copy)]
pub struct WinlistEntry<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub protocol: ProtocolType,
    pub unread: usize,
    /// Number of unseen highlight messages (our nick was mentioned).
    /// Tabs with highlights > 0 render with Red bg in the winlist (vs
    /// Yellow bg for regular unread), so the user can see at a glance
    /// which channels mentioned them.
    pub highlights: usize,
}

impl<'a> WinlistEntry<'a> {
    /// Project a borrowed `Tab` into a `WinlistEntry` without cloning any
    /// of the tab's message history. The returned entry borrows the tab's
    /// `id` and `title` strings for the lifetime of the borrow.
    pub fn from_tab(tab: &'a Tab) -> Self {
        Self {
            id: &tab.id,
            title: &tab.title,
            protocol: tab.protocol,
            unread: tab.waiting_count(),
            highlights: tab.highlight_count(),
        }
    }
}

/// Widget that renders the naim-style right-side window list.
pub struct WinlistWidget<'a> {
    /// All open tabs/windows (as borrowed projections).
    tabs: &'a [WinlistEntry<'a>],
    /// Index of the currently active tab.
    active_idx: usize,
    /// Color palette.
    palette: &'a NaimPalette,
    /// Total width of the winlist (including border column). From `winlistchars` config.
    winlistchars: u16,
    /// Height as a percentage of the chat area height. From `winlistheight%` config.
    winlistheight: u8,
    /// Connection name shown in the header (e.g. "IRC").
    connection_name: &'a str,
}

impl<'a> WinlistWidget<'a> {
    pub fn new(
        tabs: &'a [WinlistEntry<'a>],
        active_idx: usize,
        palette: &'a NaimPalette,
        winlistchars: u16,
        winlistheight: u8,
        connection_name: &'a str,
    ) -> Self {
        Self {
            tabs,
            active_idx,
            palette,
            // Minimum 6 columns: 1 border + 1 box-char + 1 space + 2 char name + 1 padding
            winlistchars: winlistchars.max(6),
            winlistheight: winlistheight.clamp(10, 100),
            connection_name,
        }
    }

}

impl Widget for WinlistWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if self.tabs.is_empty() || area.width < 8 || area.height < 3 {
            return;
        }

        let total_width = self.winlistchars.min(area.width);
        // Rightmost column is the vertical border; rest is content.
        let content_width = total_width.saturating_sub(1);

        // Header (1 line) + entries. Max entries = content capacity.
        let max_entry_lines = self.tabs.len() as u16 + 1;
        // Height = winlistheight% of chat area, but at least 2 (header + 1 entry).
        let available_height = ((area.height as u32 * self.winlistheight as u32) / 100) as u16;
        let widget_height = max_entry_lines.min(available_height.max(2)).min(area.height);

        // Position on the RIGHT edge of the area, bottom-aligned.
        let x = area.x + area.width - total_width;
        let y = area.y + area.height.saturating_sub(widget_height);

        // ── Background fill ─────────────────────────────────────────────
        let bg_style = NaimStyle::pair(NaimColor::White, self.palette.winlist_bg);
        for dy in 0..widget_height {
            for dx in 0..content_width {
                buf.set_string(x + dx, y + dy, " ", bg_style);
            }
        }

        // ── Right border column (│) ─────────────────────────────────────
        let border_style = NaimStyle::pair(self.palette.winlist_bg, NaimColor::Clear);
        for dy in 0..widget_height {
            buf.set_string(x + content_width, y + dy, "│", border_style);
        }

        // ── Connection name header ──────────────────────────────────────
        // Format: "┌ ConnectionName" right-justified in content_width.
        let header_name: String = self.connection_name.chars().take((content_width as usize).saturating_sub(2)).collect();
        let header_display = format!("┌ {}", header_name);
        // Right-justify: pad with spaces on the left.
        let header_padded = if header_display.chars().count() >= content_width as usize {
            header_display.chars().take(content_width as usize).collect::<String>()
        } else {
            let w = content_width as usize;
            format!("{:>width$}", header_display, width = w)
        };
        let header_style = NaimStyle::bold_pair(NaimColor::White, self.palette.winlist_bg);
        buf.set_string(x, y, &header_padded, header_style);

        // ── Determine visible entries ───────────────────────────────────
        let avail_lines = widget_height.saturating_sub(1) as usize; // -1 for header
        if avail_lines == 0 {
            return;
        }

        let total_entries = self.tabs.len();
        let (start, end) = if total_entries <= avail_lines {
            (0, total_entries)
        } else {
            // Scroll to keep the active tab visible.
            let mut s = self.active_idx.saturating_sub(avail_lines / 2);
            if s + avail_lines > total_entries {
                s = total_entries.saturating_sub(avail_lines);
            }
            (s, s + avail_lines)
        };

        let visible: Vec<&WinlistEntry<'_>> = self.tabs[start..end].iter().collect();

        for (i, tab) in visible.iter().enumerate() {
            let global_idx = start + i;
            let cy = y + 1 + i as u16;
            if cy >= y + widget_height {
                break;
            }

            let is_active = global_idx == self.active_idx;
            let has_unread = tab.unread > 0;
            let has_highlights = tab.highlights > 0;
            let is_last = (start + i + 1) >= total_entries;

            // ── Box-drawing prefix ──────────────────────────────────
            // Active (current) window: │
            // Waiting/unread:          ├>
            // Highlight (nick said):   ├!  (distinct marker)
            // Last entry:              └  (or └> if waiting, └! if highlighted)
            // Middle entry:            ├
            // Server (is_server):      ├  (no special char in naim)
            let prefix = if is_active {
                "│".to_owned()
            } else if has_highlights && is_last {
                "└!".to_owned()
            } else if has_highlights {
                "├!".to_owned()
            } else if has_unread && is_last {
                "└>".to_owned()
            } else if has_unread {
                "├>".to_owned()
            } else if is_last {
                "└".to_owned()
            } else {
                "├".to_owned()
            };

            // ── Style ──────────────────────────────────────────────
            // Always use explicit fg (not Clear/Reset) so text is
            // visible against the colored winlist backgrounds.
            //
            // Highlight (nick mentioned) tabs get Red fg + the winlist bg —
            // the highest-contrast color available, so they jump out vs the
            // Yellow (buddy_waiting_fg) used for regular unread tabs. Active
            // tab keeps its Cyan bg. This three-tier color system
            // (Red=highlight, Yellow=unread, White=normal) matches what most
            // IRC clients (weechat, irssi) use for buffer activity.
            let (fg, bg) = if is_active {
                (NaimColor::White, self.palette.winlist_hl_bg)
            } else if has_highlights {
                (NaimColor::Red, self.palette.winlist_bg)
            } else if has_unread {
                (self.palette.buddy_waiting_fg, self.palette.winlist_bg)
            } else {
                (self.palette.text_fg, self.palette.winlist_bg)
            };
            let entry_style = NaimStyle::pair(fg, bg);

            // ── Right-justify the tab title ─────────────────────────
            let prefix_char_count = prefix.chars().count();
            // D2: protocol badge — 1 char + 1 space = 2 cols. Only when enabled
            // AND there's room (content_width >= 8, matching the early-return
            // threshold so we never render a badge into a <8-col winlist).
            // A 1-letter protocol badge plus a space, when there is room.
            let show_badge = content_width >= 8;
            let badge_width = if show_badge { 2usize } else { 0usize };
            let title_avail = (content_width as usize)
                .saturating_sub(prefix_char_count)
                .saturating_sub(badge_width);
            let display_title: String = tab.title.chars().take(title_avail).collect();

            // Right-justify the title within the available space.
            let padded_title = if display_title.len() >= title_avail {
                display_title
            } else {
                format!("{:>width$}", display_title, width = title_avail)
            };

            // Render the box-drawing prefix (always, in entry_style).
            buf.set_string(x, cy, &prefix, entry_style);

            // Render the protocol badge between prefix and title.
            if show_badge {
                let (badge_char, badge_color) = (tab.protocol.badge(), tab.protocol.naim_color());
                let badge_style = NaimStyle::pair(badge_color, bg);
                let badge_x = x + prefix_char_count as u16;
                buf.set_string(badge_x, cy, badge_char, badge_style);
                // Spacer column keeps the badge visually distinct from the title
                // and inherits the entry style so its bg matches the row.
                buf.set_string(badge_x + 1, cy, " ", entry_style);
            }

            // Render the right-justified title after prefix (+ badge if shown).
            let title_x = x + (prefix_char_count + badge_width) as u16;
            buf.set_string(title_x, cy, &padded_title, entry_style);
        }
    }
}