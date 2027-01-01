//! Input rate throttle and line guard.
//!
//! Prevents the user from accidentally spamming a channel. Two distinct
//! protections:
//!
//! 1. **Line guard** — a single `SendMessage` may contain newlines (e.g. a
//!    paste). We cap the number of lines we'll actually send per submission
//!    to [`MAX_LINES_PER_SEND`]. Anything beyond is dropped with a notice.
//!    This catches the "I pasted a 50-line file" case directly.
//!
//! 2. **Rate throttle** — sliding-window rate limit. We allow up to
//!    [`MAX_LINES_PER_WINDOW`] outgoing lines within any [`WINDOW_SECS`]
//!    window. If the user exceeds that, subsequent sends are rejected with a
//!    notice until the window slides forward again. This catches the
//!    "I held down Enter" or "I have a stuck key" case.
//!
//! Both protections are intentionally conservative — a human typing normally
//! will never hit them. They exist purely as a safety net for accidents
//! (the user mentioned accidentally spamming 20+ lines into a room).
//!
//! The throttle is best-effort and advisory: it does not block the input
//! thread, it just refuses to forward messages to the dispatcher. The user
//! sees a notice in the active tab explaining what happened.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Maximum number of lines we'll send in a single input submission. Anything
/// beyond this is dropped with a notice. Pasting a 200-line file should NOT
/// dump 200 lines into the channel.
pub const MAX_LINES_PER_SEND: usize = 4;

/// Maximum number of outgoing lines allowed within the sliding window. If the
/// user sends more than this many lines in `WINDOW_SECS` seconds, additional
/// sends are rejected until the window slides.
pub const MAX_LINES_PER_WINDOW: usize = 8;

/// Sliding window length for the rate throttle.
pub const WINDOW_SECS: u64 = 3;

/// Result of a throttle check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThrottleDecision {
    /// All requested lines are allowed. The `lines_sent` field is the number
    /// of lines actually recorded against the throttle (equal to the
    /// `requested_lines` argument when fully allowed).
    Allow {
        lines_sent: usize,
    },
    /// Some or all of the lines were rejected. The user should be informed
    /// via a notice in the active tab (unless `reason` is empty, which means
    /// the warning has already been shown for this burst).
    Reject {
        /// How many lines were actually allowed and recorded against the
        /// throttle. The caller should send the first `lines_sent` lines
        /// of the input and drop the rest.
        lines_sent: usize,
        /// How many lines were dropped (not sent).
        dropped: usize,
        /// Human-readable reason suitable for display in the TUI. Empty if
        /// the warning has been suppressed (we only warn once per burst to
        /// avoid flooding the user's tab with throttle notices).
        reason: String,
    },
}

/// Sliding-window line-rate throttle. Tracks the timestamps of recent
/// outgoing lines. Call [`InputThrottle::check`] before forwarding a
/// `SendMessage` to the dispatcher.
#[derive(Debug, Clone)]
pub struct InputThrottle {
    /// Timestamps of recently-sent lines, oldest first. We prune entries
    /// older than `WINDOW_SECS` on every check.
    recent: VecDeque<Instant>,
    /// Configuration: max lines per window. Exposed so config can override.
    max_per_window: usize,
    /// Configuration: window duration.
    window: Duration,
    /// Configuration: max lines per single submission.
    max_per_send: usize,
    /// True once we've ever rejected a send. Used to make the rejection
    /// notice less chatty — we only print "throttled" once per burst rather
    /// than on every rejected line.
    already_warned: bool,
}

impl Default for InputThrottle {
    fn default() -> Self {
        Self::new(MAX_LINES_PER_WINDOW, Duration::from_secs(WINDOW_SECS), MAX_LINES_PER_SEND)
    }
}

impl InputThrottle {
    /// Create a new throttle with explicit config.
    pub fn new(max_per_window: usize, window: Duration, max_per_send: usize) -> Self {
        Self {
            recent: VecDeque::with_capacity(max_per_window.max(1)),
            max_per_window: max_per_window.max(1),
            window,
            max_per_send: max_per_send.max(1),
            already_warned: false,
        }
    }

    /// Check whether `requested_lines` outgoing lines should be allowed.
    /// If allowed, records them against the throttle. If rejected, returns
    /// a `Reject` with the count of dropped lines.
    ///
    /// `requested_lines` is the number of lines the user is trying to send
    /// in this submission (after splitting on `\n`). The throttle first
    /// applies the per-send cap, then the sliding-window cap.
    pub fn check(&mut self, requested_lines: usize, now: Instant) -> ThrottleDecision {
        // Step 1: Per-send line cap. If the user pasted 50 lines, we only
        // send the first `max_per_send`. The rest are dropped with a notice
        // so the user knows their paste was truncated.
        let after_send_cap = requested_lines.min(self.max_per_send);
        let dropped_by_send_cap = requested_lines.saturating_sub(self.max_per_send);

        // Step 2: Prune expired entries from the sliding window.
        let cutoff = now.checked_sub(self.window).unwrap_or(now);
        while let Some(&front) = self.recent.front() {
            if front < cutoff {
                self.recent.pop_front();
            } else {
                break;
            }
        }

        // Step 3: How many of `after_send_cap` fit in the remaining window
        // budget? If the window is already full, all of them are dropped.
        let remaining_budget = self.max_per_window.saturating_sub(self.recent.len());
        let allowed_by_window = after_send_cap.min(remaining_budget);
        let dropped_by_window = after_send_cap.saturating_sub(remaining_budget);

        // Step 4: Record the allowed lines against the throttle.
        for _ in 0..allowed_by_window {
            self.recent.push_back(now);
        }

        let total_dropped = dropped_by_send_cap + dropped_by_window;
        if total_dropped == 0 {
            self.already_warned = false;
            return ThrottleDecision::Allow { lines_sent: allowed_by_window };
        }

        // Build a human-readable reason.
        let reason = if dropped_by_send_cap > 0 && dropped_by_window > 0 {
            format!(
                "input throttle: dropped {} line(s) (per-send cap {}) and {} line(s) (rate window {}) — {} of {} sent",
                dropped_by_send_cap, self.max_per_send,
                dropped_by_window, self.window.as_secs(),
                allowed_by_window, requested_lines,
            )
        } else if dropped_by_send_cap > 0 {
            format!(
                "input throttle: dropped {} of {} line(s) — per-send cap is {} (use a paste service for larger blocks)",
                dropped_by_send_cap, requested_lines, self.max_per_send,
            )
        } else {
            format!(
                "input throttle: dropped {} line(s) — rate limit is {} lines / {}s (slow down)",
                dropped_by_window, self.max_per_window, self.window.as_secs(),
            )
        };

        // Reset the `already_warned` flag once the window is empty, so the
        // next burst gets a fresh warning.
        if self.recent.is_empty() {
            self.already_warned = false;
        }
        let first_warning = !self.already_warned;
        self.already_warned = true;

        // If this is not the first rejection in a burst, suppress the notice
        // to avoid flooding the user's tab with throttle warnings. The lines
        // are still dropped silently. We communicate this by returning a
        // Reject with an empty reason string (caller checks).
        let final_reason = if first_warning {
            reason
        } else {
            String::new()
        };

        ThrottleDecision::Reject {
            lines_sent: allowed_by_window,
            dropped: total_dropped,
            reason: final_reason,
        }
    }

    /// Cut lines longer than `max` bytes, at a space if there is one near.
    /// A protocol with short messages sends a long line as many of them, and
    /// that is what has to be counted.
    pub fn cut_lines(lines: Vec<String>, max: usize) -> Vec<String> {
        let mut out = Vec::with_capacity(lines.len());
        for line in lines {
            let mut rest = line.as_str();
            while rest.len() > max {
                let mut end = max;
                while !rest.is_char_boundary(end) { end -= 1; }
                let cut = rest[..end].rfind(' ').filter(|i| *i > end / 2).map_or(end, |i| i + 1);
                out.push(rest[..cut].to_owned());
                rest = &rest[cut..];
            }
            if !rest.is_empty() { out.push(rest.to_owned()); }
        }
        out
    }

    /// The lines of a drawing: every one of them, with their spaces. An empty
    /// one becomes a space, because an empty message cannot be sent.
    /// ANSI sequences go, other clients would show them as text; the colour
    /// codes of IRC stay.
    pub fn art_lines(body: &str) -> Vec<String> {
        body.lines().map(|l| {
            let mut out = String::with_capacity(l.len());
            let mut c = l.chars().peekable();
            while let Some(ch) = c.next() {
                if ch == '\x1b' {
                    if c.next_if_eq(&'[').is_some() {
                        for p in c.by_ref() { if ('@'..='~').contains(&p) { break; } }
                    }
                } else { out.push(ch); }
            }
            let line = out.trim_end();
            if line.is_empty() { " ".to_owned() } else { line.to_owned() }
        }).collect()
    }

    /// Split a message body into individual lines suitable for separate
    /// sending. Strips trailing whitespace and skips empty lines (so a
    /// trailing newline doesn't count as a "line").
    pub fn split_lines(body: &str) -> Vec<String> {
        body.lines()
            .map(|l| l.trim_end_matches(['\r', '\n']))
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect()
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn one_giant_line_counts_as_many_messages() {
        let cut = InputThrottle::cut_lines(vec!["word ".repeat(200), "short".into()], 400);
        assert_eq!(cut.len(), 4);
        assert!(cut.iter().all(|l| l.len() <= 400));
        assert_eq!(cut.concat(), format!("{}short", "word ".repeat(200)));
        assert_eq!(InputThrottle::cut_lines(vec!["\u{2588}".repeat(300)], 400).concat().chars().count(), 300);
    }

    #[test]
    fn a_drawing_keeps_its_shape_and_colours() {
        assert_eq!(InputThrottle::art_lines("  /\\_/\\\n\n \x034( o.o )  \n\x1b[1;31mred\x1b[0m"),
            ["  /\\_/\\", " ", " \x034( o.o )", "red"]);
    }

    #[test]
    fn single_line_always_allowed() {
        let mut th = InputThrottle::default();
        let now = t0();
        let d = th.check(1, now);
        assert!(matches!(d, ThrottleDecision::Allow { lines_sent: 1 }));
    }

    #[test]
    fn paste_over_send_cap_is_truncated() {
        let mut th = InputThrottle::default();
        // Default cap is 4 lines per send.
        let d = th.check(10, t0());
        match d {
            ThrottleDecision::Reject { dropped, lines_sent, reason } => {
                assert_eq!(dropped, 6, "10 - 4 = 6 dropped");
                assert_eq!(lines_sent, 4, "4 lines still allowed through");
                assert!(reason.contains("per-send cap"));
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn rate_window_rejects_excess() {
        let mut th = InputThrottle::new(3, Duration::from_secs(5), 10);
        let now = t0();
        // Send 3 lines in one burst (under send cap of 10, exactly at window cap of 3).
        assert!(matches!(th.check(3, now), ThrottleDecision::Allow { lines_sent: 3 }));
        // 4th line in the same window — should be rejected entirely.
        match th.check(1, now) {
            ThrottleDecision::Reject { dropped, lines_sent: 0, .. } => assert_eq!(dropped, 1),
            other => panic!("expected Reject with 0 sent, got {other:?}"),
        }
    }

    #[test]
    fn window_slides_after_timeout() {
        let mut th = InputThrottle::new(2, Duration::from_secs(1), 10);
        let t0 = t0();
        // Fill the window.
        assert!(matches!(th.check(2, t0), ThrottleDecision::Allow { lines_sent: 2 }));
        // Rejected immediately.
        assert!(matches!(th.check(1, t0), ThrottleDecision::Reject { .. }));
        // After 1.5s, window has slid — should allow again.
        let t1 = t0 + Duration::from_millis(1500);
        assert!(matches!(th.check(1, t1), ThrottleDecision::Allow { lines_sent: 1 }));
    }

    #[test]
    fn split_lines_strips_trailing_newlines_and_skips_empty() {
        let lines = InputThrottle::split_lines("hello\nworld\n\n\n");
        assert_eq!(lines, vec!["hello", "world"]);
    }

    #[test]
    fn split_lines_handles_crlf() {
        let lines = InputThrottle::split_lines("hello\r\nworld\r\n");
        assert_eq!(lines, vec!["hello", "world"]);
    }

    #[test]
    fn split_lines_empty_input() {
        let lines = InputThrottle::split_lines("");
        assert!(lines.is_empty());
    }

    #[test]
    fn suppresses_repeated_warnings_in_burst() {
        let mut th = InputThrottle::new(1, Duration::from_secs(5), 10);
        let now = t0();
        // First rejection carries a reason.
        match th.check(1, now) {
            ThrottleDecision::Allow { .. } => {}
            other => panic!("expected Allow, got {other:?}"),
        }
        match th.check(1, now) {
            ThrottleDecision::Reject { reason, .. } => {
                assert!(!reason.is_empty(), "first rejection should carry a reason");
            }
            other => panic!("expected Reject, got {other:?}"),
        }
        // Second rejection in the same burst — reason should be suppressed.
        match th.check(1, now) {
            ThrottleDecision::Reject { reason, .. } => {
                assert!(reason.is_empty(), "subsequent rejections suppress the notice");
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }
}
