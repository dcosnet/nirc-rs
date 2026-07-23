//! Transfer progress widget — Phase 20 (TUI component).
//! Renders active file transfers as a compact overlay or status bar section.
//! Updated to use NaimPalette colors while retaining backward-compatible Theme API.

use crate::tui::foundation::{NaimPalette, NaimStyle, Theme};
use crate::transfer::{FileTransfer, TransferDirection, TransferState};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph, Widget};

/// Widget that renders a list of active/pending file transfers.
pub struct TransferListWidget<'a> {
    transfers: &'a [FileTransfer],
    palette: NaimPalette,
}

impl<'a> TransferListWidget<'a> {
    /// Create with a `Theme` (alternate `Theme` API).
    pub fn new(transfers: &'a [FileTransfer], theme: &Theme) -> Self {
        Self {
            transfers,
            palette: NaimPalette::from_theme(theme),
        }
    }

    /// Create with a naim `NaimPalette`.
    pub fn with_palette(transfers: &'a [FileTransfer], palette: &NaimPalette) -> Self {
        Self {
            transfers,
            palette: palette.clone(),
        }
    }
}

impl Widget for TransferListWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if self.transfers.is_empty() {
            let msg = Paragraph::new("No active transfers")
                .style(NaimStyle::fg(self.palette.event_fg));
            msg.render(area, buf);
            return;
        }

        let block = Block::default()
            .title(" File Transfers ")
            .title_style(NaimStyle::bold(self.palette.buddy_fg))
            .borders(Borders::ALL)
            .border_style(NaimStyle::fg(self.palette.event_fg));
        let inner = block.inner(area);
        block.render(area, buf);

        for (i, t) in self.transfers.iter().take(inner.height as usize).enumerate() {
            let y = inner.y + i as u16;
            let progress = t.progress_str();
            // Modernized Unicode state icons (replacing ASCII >, +, !, x, space):
            //   ▶  U+25B6 BLACK RIGHT-POINTING TRIANGLE  — Active transfer
            //   ✓  U+2713 CHECK MARK                      — Complete
            //   ⚠  U+26A0 WARNING SIGN                    — Failed
            //   ✗  U+2717 BALLOT X                        — Cancelled
            //   …  U+2026 HORIZONTAL ELLIPSIS             — Pending (not yet started)
            let icon = match t.state {
                TransferState::Pending => "\u{2026}",
                TransferState::Active => "\u{25B6}",
                TransferState::Complete => "\u{2713}",
                TransferState::Failed => "\u{26A0}",
                TransferState::Cancelled => "\u{2717}",
            };
            // Modernized direction tags (replacing ASCII UP/DN):
            //   ↑  U+2191 UPWARDS ARROW   — Send (upload)
            //   ↓  U+2193 DOWNARDS ARROW  — Receive (download)
            let direction = match t.direction {
                TransferDirection::Send => "\u{2191}",
                TransferDirection::Receive => "\u{2193}",
            };
            let eta = t.eta_secs().map_or("--:--".into(), |s| {
                let m = (s as u64) / 60;
                let sec = (s as u64) % 60;
                format!("{m}:{sec:02}")
            });

            let line = format!(
                "[{icon}] {direction} {filename} {progress} eta {eta}",
                icon = icon,
                direction = direction,
                filename = t.filename
            );

            let style = match t.state {
                TransferState::Active => NaimStyle::fg(self.palette.buddy_fg),
                TransferState::Complete => NaimStyle::fg(self.palette.event_alt_fg),
                TransferState::Failed => NaimStyle::fg(self.palette.buddy_offline_fg),
                TransferState::Cancelled => NaimStyle::fg(self.palette.event_fg),
                TransferState::Pending => NaimStyle::fg(self.palette.text_fg),
            };

            let truncated: String = line.chars().take(inner.width as usize).collect();
            buf.set_string(inner.x, y, &truncated, style);
        }
    }
}

/// Render a compact single-line transfer status for the status bar.
/// Alternate version accepting `&Theme`.
pub fn render_transfer_status(area: Rect, buf: &mut Buffer, active_count: usize, theme: &Theme) {
    let palette = NaimPalette::from_theme(theme);
    render_transfer_status_naim(area, buf, active_count, &palette);
}

/// Render a compact single-line transfer status for the status bar.
/// Naim palette version.
pub fn render_transfer_status_naim(
    area: Rect,
    buf: &mut Buffer,
    active_count: usize,
    palette: &NaimPalette,
) {
    if active_count == 0 {
        // Clear area.
        for x in 0..area.width {
            buf.set_string(area.x + x, area.y, " ", Style::default());
        }
        return;
    }
    let msg = format!(" {active_count} transfer(s) active");
    let style = NaimStyle::pair(palette.buddy_fg, palette.statusbar_bg);
    let truncated: String = msg.chars().take(area.width as usize).collect();
    buf.set_string(area.x, area.y, &truncated, style);
    // Clear rest of line.
    for x in (truncated.len() as u16)..area.width {
        buf.set_string(area.x + x, area.y, " ", style);
    }
}