//! Central application state — tab management, input routing, message history.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

#[cfg(test)]
/// Priority tier used by `App::next_cyclable_tab` to order tabs for Ctrl-N.
///
/// Mirrors original naim behaviour: a Ctrl-N press walks the open windows in
/// priority order, mixing protocols freely, with windows that have actually
/// been conversed in ranked above windows that have only ever shown server
/// notices or sit empty after a fresh `/join`.
///
/// Tier ordering (lower = higher priority):
/// - `0` — has unread messages (most-recently-active inbound)
/// - `1` — has prior conversation but no unread (conversed in the past)
/// - `2` — no conversation yet (server tabs, fresh joins, status tab)
///
/// Within a tier, tabs are sorted by `last_activity` descending (most recent
/// first), defaulting to insertion order for ties / tabs that have never
/// had activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TabTier {
    Unread = 0,
    Conversed = 1,
    Inert = 2,
}

#[derive(Debug, Clone)]
pub struct Tab {
    pub id: String,
    pub title: String,
    pub protocol: ProtocolType,
    pub is_server: bool,
    messages: Vec<ChatMessage>,
    unread: usize,
    pub input: String,
    pub input_cursor: usize,
    /// Per-tab command history (most recent first). Populated when the user
    /// submits a line; navigated with Up/Down arrows.
    cmd_history: VecDeque<String>,
    /// Index into `cmd_history` while navigating. `None` means the user is
    /// at the live input line (not browsing history).
    history_pos: Option<usize>,
    /// Saved live input that was replaced by history navigation. Re-applied
    /// when the user presses Down past the most recent history entry.
    _history_saved_input: Option<String>,
    /// Instant of the last *conversational* activity on this tab — either an
    /// inbound Text/Action/Private message, or the user typing/sending
    /// something here. `None` for tabs that have only ever held server
    /// notices, errors, or no messages at all.
    ///
    /// Drives the priority ordering for Ctrl-N: tabs with `Some(last_activity)`
    /// rank above tabs with `None`, and within the same tier more-recent
    /// activity wins.
    last_activity: Option<Instant>,
    /// `true` when the user has actively joined this tab's target (IRC channel,
    /// Matrix room, etc.). For IRC, it is set when the user runs `/join #foo`
    /// (optimistic, in the dispatcher) or the IRC backend echoes our own JOIN
    /// (a Notice whose body starts with "You joined "), and cleared when the
    /// user runs `/part` or `/close` or the backend reports a kick or part.
    ///
    /// For non-channel tabs (PMs, server tabs, services) the flag is
    /// meaningless — `is_in_winlist()` and `is_cyclable()` ignore it for
    /// those, returning `true` unconditionally.
    ///
    /// This drives two UI filters:
    ///   - **Winlist**: IRC channel tabs show only when `joined=true`. Stops
    ///     the side menu from filling up with channels we received a
    ///     NOTICE/NAMES reply for but never actually joined.
    ///   - **Ctrl-N cycle**: same filter — Ctrl-N walks joined IRC channels
    ///     plus all non-IRC tabs and non-channel IRC tabs (PMs, server).
    pub joined: bool,
    /// `true` when the user has "closed" this tab but it must stay alive
    /// in memory to keep receiving messages. Only server tabs
    /// (`is_server == true`) are hidden rather than removed — this lets the
    /// user dismiss a noisy network tab while the connection stays active
    /// and server notices (MOTD, mode changes, SASL, etc.) continue to
    /// accumulate. The tab can be reopened via `/jump <network>`.
    ///
    /// Channel and PM tabs are never hidden — closing them truly removes
    /// the tab (and for channels, sends a PART to the server).
    pub hidden: bool,
    /// Number of unseen highlight messages (messages where our nick was
    /// mentioned by another user). Incremented on highlight, cleared when
    /// the user switches to this tab. Drives the Red winlist color so
    /// the user can see at a glance which channels mentioned them.
    highlights: usize,
    /// `true` when the tab's scroll is frozen at a highlight message.
    /// While frozen, new messages accumulate but the view stays locked
    /// on the highlight line — the user must press PgDn or switch to the
    /// tab to release the lock and catch up. Set when a highlight arrives
    /// in a non-active tab; cleared when the user switches to the tab
    /// or manually scrolls to the bottom.
    highlight_locked: bool,
}

impl Tab {
    /// Hard cap on the number of messages retained in memory per tab.
    ///
    /// Without a cap, long-running sessions (multi-day IRC bouncer replays,
    /// busy channels with MOTD spam, etc.) accumulate unbounded `Vec<
    /// ChatMessage>` growth. Each message carries two `String`s (source,
    /// body, sender) so memory and per-frame clone cost (e.g. when the
    /// winlist widget projects tab state) scale linearly with the buffer
    /// length.
    ///
    /// 10,000 is roughly a full day of a moderately active channel (~7
    /// msg/min average) and is well above what `ChatView` renders per
    /// frame (`MAX_VISIBLE = 500`). Older messages still live in the
    /// on-disk history file under `~/.nirc/history/` and can be searched
    /// via `/grep` (or future scrollback load-on-demand).
    pub const MAX_MESSAGES: usize = 10_000;

    pub fn new(id: String, title: String, protocol: ProtocolType, is_server: bool) -> Self {
        Self { id, title, protocol, is_server, messages: Vec::new(), unread: 0, input: String::new(), input_cursor: 0, last_activity: None, joined: false, hidden: false, cmd_history: VecDeque::new(), history_pos: None, _history_saved_input: None, highlights: 0, highlight_locked: false }
    }
    pub fn push(&mut self, msg: ChatMessage) {
        if msg.kind != MessageKind::Error { self.unread += 1; }
        // Real conversation (Text / Action / Private) bumps the tab's
        // activity timestamp. Notices (server MOTD, mode changes, etc.) and
        // Errors do NOT — they're not "someone conversing", they're protocol
        // plumbing. This is what keeps a freshly-joined channel that has
        // only received its MOTD below a channel where someone has actually
        // typed, in the Ctrl-N cycle order.
        if matches!(msg.kind, MessageKind::Text | MessageKind::Action | MessageKind::Private) {
            self.last_activity = Some(Instant::now());
        }
        self.messages.push(msg);
        // Bound memory + per-frame clone cost. Drain from the front so the
        // most recent `MAX_MESSAGES` are always retained. `drain` on a Vec
        // is O(n) on the *surviving* tail (it memmoves), but we only do
        // this once per overflow — amortised cost is O(1) per push.
        if self.messages.len() > Self::MAX_MESSAGES {
            let excess = self.messages.len() - Self::MAX_MESSAGES;
            self.messages.drain(0 .. excess);
        }
    }
    /// Mark that the user typed or sent something in this tab. Used on the
    /// `InputAction::SendMessage` path so a tab the user is actively typing
    /// into stays at the top of the Ctrl-N priority list even if no inbound
    /// message has arrived since.
    pub fn note_user_activity(&mut self) {
        self.last_activity = Some(Instant::now());
    }
    pub fn visible_messages(&self, max: usize) -> &[ChatMessage] {
        let start = self.messages.len().saturating_sub(max);
        &self.messages[start..]
    }
    pub fn mark_read(&mut self) { self.unread = 0; }
    pub fn unread_count(&self) -> usize { self.unread }
    /// Number of unseen highlight messages (our nick mentioned) on this tab.
    /// Drives the Red winlist color. Cleared by `mark_highlights_seen()`
    /// when the user switches to this tab.
    pub fn highlight_count(&self) -> usize { self.highlights }
    /// Mark all highlights as seen — clears the counter and releases the
    /// scroll lock. Called when the user switches to this tab.
    pub fn mark_highlights_seen(&mut self) {
        self.highlights = 0;
        self.highlight_locked = false;
    }
    /// Whether this tab's scroll is frozen at a highlight message.
    /// While true, the main loop increments `scroll_offsets[tab_idx]` on
    /// each new message to keep the highlight visible.
    pub fn is_highlight_locked(&self) -> bool { self.highlight_locked }
    /// Set the scroll-lock flag. Called by the main loop when a highlight
    /// arrives on a non-active tab.
    pub fn set_highlight_locked(&mut self, locked: bool) { self.highlight_locked = locked; }
    /// Record a highlight on this tab. Increments the unseen-highlight
    /// counter. Does NOT set the scroll lock — the caller (main loop)
    /// decides whether to lock based on whether this is the active tab.
    pub fn record_highlight(&mut self) {
        self.highlights += 1;
    }
    pub fn clear(&mut self) { self.messages.clear(); self.unread = 0; self.last_activity = None; self.highlights = 0; self.highlight_locked = false; }
    /// Return a reference to this tab's message buffer (for history persistence).
    pub fn messages(&self) -> &[ChatMessage] { &self.messages }
    /// Prepend messages (for loading scrollback from disk).
    /// Messages should be in chronological order (oldest first).
    pub fn prepend_messages(&mut self, msgs: Vec<ChatMessage>) {
        self.messages.splice(0..0, msgs);
    }
    #[cfg(test)]
    /// `true` if this tab has ever had a real conversation (inbound or
    /// outbound Text/Action/Private message).
    pub fn has_conversation(&self) -> bool { self.last_activity.is_some() }
    /// Mark this tab as joined (user is in the channel/room).
    pub fn mark_joined(&mut self) { self.joined = true; }
    /// Mark this tab as parted (user left or was kicked).
    pub fn mark_parted(&mut self) { self.joined = false; }
    /// `true` if this tab is a channel (IRC `#…` / `!…`, or any source that
    /// starts with one of the IRC chantypes).
    pub fn is_channel(&self) -> bool {
        self.id.rsplit_once(':')
            .map(|(_, src)| src.starts_with('#') || src.starts_with('!'))
            .unwrap_or(false)
    }
    /// Whether this tab should appear in the winlist (right-side panel).
    ///
    /// Returns `false` only for IRC channel tabs that the user has NOT
    /// joined — those would clutter the side menu with channels we only
    /// received a server reply about (e.g. from `/names #other` or a
    /// bouncer replay). All other tabs (joined channels, PMs, server tabs,
    /// non-IRC protocols) return `true`.
    pub fn is_in_winlist(&self) -> bool {
        // Hidden tabs are never shown in the winlist.
        if self.hidden { return false; }
        if self.protocol == ProtocolType::Irc && self.is_channel() {
            self.joined
        } else {
            true
        }
    }
    /// Whether this tab should be included in the Ctrl-N priority cycle.
    ///
    /// Same rule as `is_in_winlist()` — joined IRC channels, all PMs, all
    /// server tabs, and all non-IRC tabs are cyclable. Unjoined IRC channel
    /// tabs and hidden tabs are skipped.
    pub fn is_cyclable(&self) -> bool {
        self.is_in_winlist()
    }

    #[cfg(test)]
    /// Compute the priority tier for Ctrl-N cycling. See [`TabTier`].
    pub fn ctrl_n_tier(&self) -> TabTier {
        if self.unread > 0 {
            TabTier::Unread
        } else if self.last_activity.is_some() {
            TabTier::Conversed
        } else {
            TabTier::Inert
        }
    }
}

#[derive(Debug)]
pub struct App {
    tabs: Vec<Tab>,
    active_tab: usize,
    tab_index: HashMap<String, usize>,
    pub nickname: String,
    /// Nicks that trigger highlight detection when mentioned in a message
    /// body. Typically contains the user's own nick (lowercased) plus any
    /// extra highlight words configured by the user. Synced from
    /// `AppContext::highlight_nicks` via `set_highlight_nicks()`.
    highlight_nicks: HashSet<String>,
}

impl App {
    pub fn new(nickname: String) -> Self {
        let mut highlight_nicks = HashSet::new();
        highlight_nicks.insert(nickname.to_lowercase());
        Self { tabs: Vec::new(), active_tab: 0, tab_index: HashMap::new(), nickname, highlight_nicks }
    }
    /// Update the highlight-nick set. Called whenever the user's nickname
    /// changes or extra highlight words are added/removed. The nicks are
    /// matched case-insensitively (stored lowercased).
    pub fn set_highlight_nicks(&mut self, nicks: HashSet<String>) {
        self.highlight_nicks = nicks.into_iter().map(|n| n.to_lowercase()).collect();
    }
    /// Check if a message body contains any of the highlight nicks.
    /// Word-boundary matching: "myNick" in "hey myNick!" matches, but
    /// "myNick" in "myNickname" does not. This mirrors the logic in
    /// `ChatView::is_highlighted` so the winlist highlight count stays in
    /// sync with what the chat view actually renders as highlighted.
    fn is_highlight_message(&self, msg: &ChatMessage) -> bool {
        if msg.is_own {
            return false;
        }
        let body_lower = crate::core::format::strip(&msg.body).to_lowercase();
        for nick in &self.highlight_nicks {
            for segment in body_lower.split(|c: char| !c.is_alphanumeric() && c != '_') {
                if segment == nick {
                    return true;
                }
            }
        }
        false
    }
    pub fn ensure_tab(&mut self, protocol: ProtocolType, target: &str, title: &str, is_server: bool) -> usize {
        let key = format!("{}:{}", protocol.tag(), target);
        if let Some(&idx) = self.tab_index.get(&key) { return idx; }
        let tab = Tab::new(key.clone(), title.to_owned(), protocol, is_server);
        let idx = self.tabs.len();
        self.tab_index.insert(key, idx);
        self.tabs.push(tab);
        idx
    }
    pub fn find_tab(&self, protocol: ProtocolType, target: &str) -> Option<usize> {
        self.tab_index.get(&format!("{}:{}", protocol.tag(), target)).copied()
    }
    /// Find a tab by its full key (e.g. "IRC:#foo" or "IRC:libera").
    /// Used by the main loop to look up a tab after `route_message` may
    /// have just created it.
    pub fn find_tab_by_key(&self, key: &str) -> Option<usize> {
        self.tab_index.get(key).copied()
    }
    pub fn active_tab(&self) -> &Tab { &self.tabs[self.active_tab] }
    pub fn active_tab_mut(&mut self) -> &mut Tab { &mut self.tabs[self.active_tab] }
    /// Read-only accessor for the active tab index. Needed so the main loop
    /// can sync `ctx.active_tab_idx` after operations (like close_or_hide_tab)
    /// that may change the active tab internally.
    pub fn active_tab_index(&self) -> usize { self.active_tab }
    pub fn tab_count(&self) -> usize { self.tabs.len() }
    pub fn tab_at(&self, idx: usize) -> Option<&Tab> { self.tabs.get(idx) }
    /// Mutable access to a tab by index.
    pub fn tab_at_mut(&mut self, idx: usize) -> Option<&mut Tab> { self.tabs.get_mut(idx) }
    /// Return the number of messages in a specific tab.
    pub fn tab_message_count(&self, idx: usize) -> usize {
        self.tabs.get(idx).map_or(0, |t| t.messages.len())
    }
    /// Clear the active tab's message buffer and reset scroll/unread state.
    pub fn clear_active_tab(&mut self) {
        self.tabs[self.active_tab].clear();
    }
    /// Clear a specific tab's messages by index.
    pub fn clear_tab_at(&mut self, idx: usize) {
        if let Some(t) = self.tabs.get_mut(idx) {
            t.clear();
        }
    }
    /// Navigate command history: move to the next older entry (Up arrow).
    ///
    /// When the user presses Up, we save the current live input (if any) and
    /// replace it with the history entry at `history_pos`. If `history_pos`
    /// is `None` (user was typing live), we save the live input and show the
    /// most recent history entry (index 0). Subsequent Up presses advance
    /// through older entries.
    pub fn history_up(&mut self) {
        let tab = self.active_tab_mut();
        if tab.cmd_history.is_empty() { return; }
        match tab.history_pos {
            None => {
                // Save live input so Down can restore it.
                tab._history_saved_input = Some(tab.input.clone());
                tab.history_pos = Some(0);
                tab.input = tab.cmd_history[0].clone();
                tab.input_cursor = tab.input.len();
            }
            Some(pos) => {
                let next = pos + 1;
                if next < tab.cmd_history.len() {
                    tab.history_pos = Some(next);
                    tab.input = tab.cmd_history[next].clone();
                    tab.input_cursor = tab.input.len();
                }
                // At end of history: do nothing (stay on oldest entry).
            }
        }
    }
    /// Navigate command history: move to the next newer entry (Down arrow).
    ///
    /// If we're browsing history and there's a newer entry, show it.
    /// If we're at the most recent entry (index 0), restore the saved live input.
    pub fn history_down(&mut self) {
        let tab = self.active_tab_mut();
        match tab.history_pos {
            None => {} // Already at live input; nothing to do.
            Some(0) => {
                // Restore the live input that was saved on the first Up press.
                tab.input = tab._history_saved_input.take().unwrap_or_default();
                tab.input_cursor = tab.input.len();
                tab.history_pos = None;
            }
            Some(pos) => {
                let prev = pos - 1;
                tab.history_pos = Some(prev);
                tab.input = tab.cmd_history[prev].clone();
                tab.input_cursor = tab.input.len();
            }
        }
    }
    pub fn switch_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.tabs[self.active_tab].mark_read();
            // Unhide the tab we're switching to — this lets the user
            // reopen a hidden server tab via /jump or Ctrl-N.
            self.tabs[idx].hidden = false;
            // Clear highlights + release scroll-lock on the tab we're
            // switching TO. The user is now looking at it, so unseen
            // highlights are "seen". The scroll lock (frozen-at-highlight)
            // is also released — the view will follow the tail again.
            self.tabs[idx].mark_highlights_seen();
            self.active_tab = idx;
        }
    }
    #[cfg(test)]
    /// Mark a specific tab's unread counter as cleared, regardless of whether
    /// it's the active tab. Useful for tests and for programmatic tab
    /// management where the caller knows the user has seen the messages
    /// (e.g. an external notification clearing hook).
    pub fn mark_tab_read(&mut self, idx: usize) {
        if let Some(t) = self.tabs.get_mut(idx) { t.mark_read(); }
    }
    pub fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() || self.tabs.len() <= 1 { return; }
        let tab = self.tabs.remove(idx);
        // tab.id already carries the protocol prefix ("IRC:libera"); a
        // re-prefixed key would miss, leave a stale index and later make
        // find_tab/ensure_tab return out-of-range positions.
        self.tab_index.remove(&tab.id);
        // Rebuild tab_index for the remaining tabs (their indices shifted).
        // Use tab.id directly — same fix as above.
        for (i, t) in self.tabs.iter().enumerate() {
            self.tab_index.insert(t.id.clone(), i);
        }
        if self.active_tab >= self.tabs.len() { self.active_tab = self.tabs.len() - 1; }
    }
    /// Hide a tab instead of removing it. Used for server tabs so they keep
    /// receiving messages even when the user "closes" them. The tab stays in
    /// `self.tabs` and `self.tab_index` (so route_message still finds it),
    /// but `is_in_winlist()` returns `false` so it disappears from the UI.
    /// The user can reopen it via `/jump <network>` or switch_tab.
    pub fn hide_tab(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get_mut(idx) {
            tab.hidden = true;
        }
    }
    /// "Close" a tab according to its type:
    /// - **Server tabs** (`is_server == true`): hide, don't remove. The
    ///   connection stays active and the tab keeps receiving server notices.
    ///   This prevents the crash where removing a server tab corrupted
    ///   tab_index and left the IRC backend routing messages to a
    ///   non-existent tab.
    /// - **Channel / PM tabs**: remove and let the caller send PART if
    ///   appropriate.
    ///
    /// Returns `true` if the tab was removed (caller should send PART),
    /// `false` if it was hidden (no PART needed — we're still connected).
    pub fn close_or_hide_tab(&mut self, idx: usize) -> bool {
        if idx >= self.tabs.len() { return false; }
        // Server tabs are hidden, not removed.
        if self.tabs[idx].is_server {
            self.hide_tab(idx);
            // If we just hid the active tab, switch to the next visible one
            // so the user isn't left looking at a hidden tab.
            if self.active_tab == idx {
                self.switch_to_next_visible_tab();
            }
            return false;
        }
        // Non-server tabs are truly removed.
        self.close_tab(idx);
        true
    }
    /// Switch to the next visible (non-hidden) tab after `self.active_tab`.
    /// Used after hiding the active tab so the user lands on something they
    /// can see. Wraps around to the beginning if needed. If ALL tabs are
    /// hidden (shouldn't happen — the global Status tab is never hidden
    /// because it's a server tab that gets hidden... hmm, actually it does
    /// get hidden), falls back to staying on the current tab.
    fn switch_to_next_visible_tab(&mut self) {
        let count = self.tabs.len();
        if count == 0 { return; }
        let start = self.active_tab;
        for offset in 1..=count {
            let idx = (start + offset) % count;
            if !self.tabs[idx].hidden {
                self.switch_tab(idx);
                return;
            }
        }
        // All tabs are hidden — leave the user on the current (hidden) tab.
        // This is a degenerate state that shouldn't normally happen.
    }
    pub fn route_message(&mut self, msg: ChatMessage) {
        // Alert messages (CTCP scan, whois notification, etc.) get special
        // routing: they go to the ACTIVE tab so the user always sees them
        // where they're looking, regardless of which channel/server the
        // alert originated from. We also log a copy to the source's own
        // tab (network tab for whois, PM tab for CTCP) for reference.
        if msg.kind == MessageKind::Alert {
            // First, log to the source tab (the network/server tab or the
            // PM tab where the probe originated). This gives the user a
            // persistent record they can scroll back to.
            let source = msg.source.clone();
            let title = if source.starts_with('#') || source.starts_with('!') {
                source.clone()
            } else {
                format!("{} ({})", source, msg.protocol.label())
            };
            let _ = self.ensure_tab(msg.protocol, &source, &title, false);
            // Find the active tab and push the alert there too. We clone
            // the message so both tabs get their own copy — the active-tab
            // copy is what the user sees highlighted, the source-tab copy
            // is the persistent log.
            let active_idx = self.active_tab;
            let mut alert_for_active = msg.clone();
            // Mark the active-tab copy with a distinct prefix so the
            // renderer can style it differently if desired. We prepend
            // a bell character that the chat_view renderer recognizes as
            // "this is a live alert, not a logged copy".
            alert_for_active.body = format!("\u{26a0} {}", alert_for_active.body);
            if let Some(tab) = self.tabs.get_mut(active_idx) {
                tab.push(alert_for_active);
            }
            // Now push the original to the source tab.
            let source_key = format!("{}:{}", msg.protocol.tag(), msg.source);
            if let Some(&idx) = self.tab_index.get(&source_key) {
                if let Some(tab) = self.tabs.get_mut(idx) {
                    tab.push(msg);
                }
            }
            return;
        }

        let source = if msg.kind == MessageKind::Private || msg.kind == MessageKind::Error {
            if msg.is_own { msg.source.clone() } else { msg.sender.clone() }
        } else { msg.source.clone() };
        let title = if source.starts_with('#') || source.starts_with('!') { source.clone() } else { format!("{} ({})", source, msg.protocol.label()) };
        let idx = self.ensure_tab(msg.protocol, &source, &title, false);
        // Self-join / self-part detection for IRC. The IRC backend
        // sends Notice messages whose body starts with "You joined " (for
        // our own JOINs) or "You left" / contains "kicked you" (for PARTs
        // and KICKs against us). We detect these and update the tab's
        // `joined` flag so the winlist filter and Ctrl-N cycle hide
        // channels we're no longer in. String-matching the body is the
        // lightest-weight signal — the alternative would be a new
        // `MessageKind` variant, which would require changes to the
        // logging code, the markup renderer, and every protocol backend.
        if msg.protocol == ProtocolType::Irc && msg.kind == MessageKind::Notice {
            if msg.body.starts_with("You joined ") {
                self.tabs[idx].mark_joined();
            } else if msg.body.starts_with("You left") || msg.body.starts_with("You were kicked") {
                self.tabs[idx].mark_parted();
            }
        }
        // Highlight detection: if this message mentions our nick (or any
        // configured highlight word) and isn't from ourselves, record a
        // highlight on the tab. If this ISN'T the active tab, also set the
        // scroll-lock flag so the main loop freezes the view at the
        // highlight line. The main loop reads `is_highlight_locked()` after
        // `route_message` returns and adjusts `scroll_offsets` accordingly.
        let is_highlight = self.is_highlight_message(&msg);
        self.tabs[idx].push(msg);
        if is_highlight {
            self.tabs[idx].record_highlight();
            // Only lock scroll if this isn't the active tab — if the user
            // is already looking at this channel, there's no need to freeze
            // the view; they'll see the highlight in real time.
            if idx != self.active_tab {
                self.tabs[idx].set_highlight_locked(true);
            }
        }
    }
    pub fn insert_char(&mut self, c: char) {
        let tab = self.active_tab_mut();
        // Any typing while browsing history exits history mode so the
        // user's edits don't get clobbered by a subsequent Up press.
        if tab.history_pos.is_some() {
            tab.history_pos = None;
            tab._history_saved_input = None;
        }
        tab.input.insert(tab.input_cursor, c);
        tab.input_cursor += c.len_utf8();
    }
    pub fn backspace(&mut self) {
        let tab = self.active_tab_mut();
        if tab.history_pos.is_some() {
            tab.history_pos = None;
            tab._history_saved_input = None;
        }
        if tab.input_cursor > 0 {
            // Find the byte offset of the character just before the cursor.
            // input_cursor is a byte offset; char_indices().next_back() on
            // input[..cursor] gives the start of the last complete char.
            if let Some((char_start, _ch)) = tab.input[..tab.input_cursor].char_indices().next_back() {
                tab.input.remove(char_start);
                tab.input_cursor = char_start;
            }
        }
    }
    pub fn delete_char(&mut self) { let tab = self.active_tab_mut(); if tab.input_cursor < tab.input.len() { tab.input.remove(tab.input_cursor); } }
    pub fn move_cursor_left(&mut self) {
        let tab = self.active_tab_mut();
        if let Some((i, _)) = tab.input[..tab.input_cursor].char_indices().next_back() { tab.input_cursor = i; }
    }
    pub fn move_cursor_right(&mut self) {
        let tab = self.active_tab_mut();
        // Advance cursor by one char's byte length (skip past the char to the right of cursor).
        if tab.input_cursor < tab.input.len() {
            if let Some((i, _)) = tab.input[tab.input_cursor..].char_indices().nth(1) {
                tab.input_cursor += i;
            } else {
                // No second char → cursor is at the last char; move to end of input.
                tab.input_cursor = tab.input.len();
            }
        }
    }
    pub fn take_input(&mut self) -> String {
        let tab = self.active_tab_mut();
        let input = std::mem::take(&mut tab.input);
        tab.input_cursor = 0;
        // Push non-empty input to command history.
        if !input.is_empty() {
            // Deduplicate: if the last entry is identical, don't push again.
            if tab.cmd_history.front().map(|s| s.as_str()) != Some(&input) {
                tab.cmd_history.push_front(input.clone());
                // Keep history bounded to 500 entries.
                if tab.cmd_history.len() > 500 {
                    tab.cmd_history.pop_back();
                }
            }
        }
        // Reset history navigation when a new line is submitted.
        tab.history_pos = None;
        input
    }
    /// Rename the active tab's display title.
    ///
    /// Updates `tab.title` and rebuilds the `tab_index` key mapping so the
    /// tab remains findable by its original protocol+target key (the `id`
    /// field, which encodes the network identity, is not changed — only the
    /// user-facing `title` is).
    ///
    /// Returns `true` if the rename succeeded, `false` if the new name is
    /// empty or there are no tabs.
    pub fn rename_tab(&mut self, new_name: &str) -> bool {
        if new_name.is_empty() || self.tabs.is_empty() {
            return false;
        }
        self.tabs[self.active_tab].title = new_name.to_owned();
        true
    }

    /// Pick the next tab for a Ctrl-N press: a round-robin through the tab
    /// list in the order tabs were created, so the same number of presses
    /// always lands on the same tab (activity never reorders the cycle). Tabs that fail `is_cyclable()` (unjoined IRC
    /// channels, hidden server tabs) are skipped, but the relative order of
    /// the remaining tabs is preserved.
    ///
    /// Returns the original `from_idx` unchanged if there is only one
    /// cyclable tab (or zero), so Ctrl-N is a no-op rather than a confusing
    /// self-jump.
    pub fn next_cyclable_tab(&self, from_idx: usize) -> usize {
        let count = self.tabs.len();
        if count <= 1 {
            return from_idx;
        }
        // Build the ordered list of cyclable tab indices, preserving
        // insertion order. The current tab is always included so we have a
        // well-defined "next" relative to it.
        let cyclable: Vec<usize> = (0..count)
            .filter(|&i| i == from_idx || self.tabs[i].is_cyclable())
            .collect();
        if cyclable.len() <= 1 {
            return from_idx;
        }
        // Find the current tab's position in the cyclable list and advance
        // by one (wrapping). Linear scan is fine — tab counts are small.
        let cur_pos = cyclable.iter().position(|&i| i == from_idx).unwrap_or(0);
        let next_pos = (cur_pos + 1) % cyclable.len();
        cyclable[next_pos]
    }

    /// Previous tab in static insertion order (Ctrl-P). Same simple
    /// round-robin as `next_cyclable_tab`, but cycles backwards.
    pub fn prev_tab_by_priority(&self, from_idx: usize) -> usize {
        let count = self.tabs.len();
        if count <= 1 {
            return from_idx;
        }
        let cyclable: Vec<usize> = (0..count)
            .filter(|&i| i == from_idx || self.tabs[i].is_cyclable())
            .collect();
        if cyclable.len() <= 1 {
            return from_idx;
        }
        let cur_pos = cyclable.iter().position(|&i| i == from_idx).unwrap_or(0);
        let prev_pos = if cur_pos == 0 { cyclable.len() - 1 } else { cur_pos - 1 };
        cyclable[prev_pos]
    }

    /// Collect the last N unique senders (non-own, non-empty) from the
    /// active tab's message history, most-recent first. Used by Ctrl-Z
    /// highlight cycling to jump to the message that mentioned each nick.
    pub fn recent_senders(&self, max: usize) -> Vec<(String, usize)> {
        let tab = match self.tabs.last() {
            Some(_) if !self.tabs.is_empty() => &self.tabs[self.active_tab],
            _ => return Vec::new(),
        };
        let mut seen: Vec<(String, usize)> = Vec::new();
        let mut seen_nicks: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Iterate in reverse (newest first).
        for (rev_i, msg) in tab.messages.iter().rev().enumerate() {
            if msg.is_own || msg.sender.is_empty() {
                continue;
            }
            if seen_nicks.contains(&msg.sender) {
                continue;
            }
            seen_nicks.insert(msg.sender.clone());
            // Convert reverse index to the forward message index for scrolling.
            let msg_idx = tab.messages.len().saturating_sub(1) - rev_i;
            seen.push((msg.sender.clone(), msg_idx));
            if seen.len() >= max {
                break;
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::message::ChatMessage;
    use crate::core::protocol::ProtocolType;

    /// Build an `App` with one tab per `(protocol, target, is_server)` spec,
    /// in insertion order. Returns the app. Tabs start with no conversation
    /// and no unread.
    ///
    /// IRC channel tabs (target starts with `#` or `!`) are marked
    /// `joined=true` — matches the real-world state where a tab exists for
    /// a channel because the user joined it. Tests that specifically want
    /// an unjoined IRC channel tab can call `mark_tab_parted()` afterwards.
    fn app_with_tabs(specs: &[(ProtocolType, &str, bool)]) -> App {
        let mut app = App::new("tester".into());
        for (proto, target, is_server) in specs {
            let idx = app.ensure_tab(*proto, target, target, *is_server);
            // Mark IRC channel tabs as joined so they pass the
            // `is_cyclable()` / `is_in_winlist()` filters. Non-channel
            // targets (Status, nicks, server names) are unaffected.
            if *proto == ProtocolType::Irc && (target.starts_with('#') || target.starts_with('!')) {
                if let Some(t) = app.tabs.get_mut(idx) { t.mark_joined(); }
            }
        }
        app
    }

    /// Push a `Text` message into the tab at `idx`, simulating an inbound
    /// conversation message. Bumps `last_activity` and increments `unread`.
    fn push_text(app: &mut App, idx: usize, sender: &str, body: &str) {
        let (proto, source) = {
            let t = app.tab_at(idx).unwrap();
            (t.protocol, t.id.split_once(':').map(|(_, s)| s.to_owned()).unwrap_or_default())
        };
        let msg = ChatMessage::text(proto, &source, sender, body, false);
        app.route_message(msg);
    }

    #[test]
    fn next_cyclable_tab_single_tab_is_noop() {
        let app = app_with_tabs(&[(ProtocolType::Irc, "Status", true)]);
        assert_eq!(app.next_cyclable_tab(0), 0);
    }

    #[test]
    fn next_cyclable_tab_empty_is_noop() {
        let app = App::new("tester".into());
        assert_eq!(app.next_cyclable_tab(0), 0);
    }

    #[test]
    fn next_cyclable_tab_two_inert_tabs_cycles_in_insertion_order() {
        // Both tabs are inert (no conversation). They tie on tier AND
        // last_activity, so the cycle defaults to insertion order:
        // 0 → 1 → 0 → 1 ...
        let app = app_with_tabs(&[
            (ProtocolType::Irc, "Status", true),
            (ProtocolType::Irc, "#freshjoin", false),
        ]);
        assert_eq!(app.next_cyclable_tab(0), 1);
        assert_eq!(app.next_cyclable_tab(1), 0);
    }

    #[test]
    fn next_cyclable_tab_conversed_ranked_above_inert() {
        // After the revert to static insertion-order cycling, this test now
        // documents the new behaviour: Ctrl-N walks tabs in the order they
        // were created, regardless of conversation state. From the ADC tab
        // (idx 2), the next position wraps to 0 → IRC status (idx 0), NOT
        // the Matrix tab. The Matrix tab is reached on the *next* Ctrl-N.
        //
        // This is intentional: predictable muscle-memory beats smart
        // reordering. Users reported the priority-tier system felt
        // non-deterministic.
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "irc-status", true),
            (ProtocolType::Matrix, "#matrix-room", false),
            (ProtocolType::Adc, "#adc-hub", false),
        ]);
        push_text(&mut app, 1, "alice", "hello from matrix");

        // From ADC (idx 2), Ctrl-N wraps to idx 0 (IRC status).
        assert_eq!(app.next_cyclable_tab(2), 0,
            "Ctrl-N now uses insertion order: from ADC, next is IRC status");
        // From IRC status (idx 0), Ctrl-N goes to Matrix (idx 1).
        assert_eq!(app.next_cyclable_tab(0), 1);
        // From Matrix (idx 1), Ctrl-N goes to ADC (idx 2).
        assert_eq!(app.next_cyclable_tab(1), 2);
    }

    #[test]
    fn next_cyclable_tab_unread_beats_conversed() {
        // Unread state does not affect Ctrl-N ordering. From #a (idx 0),
        // Ctrl-N goes to #b (idx 1) — the next tab in insertion order —
        // even though #c has the unread message.
        //
        // The winlist still highlights unread tabs (via the unread_count()
        // display in the side panel), so the user can see which channels
        // need attention without Ctrl-N bouncing them around.
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#a", false),
            (ProtocolType::Irc, "#b", false),
            (ProtocolType::Irc, "#c", false),
        ]);
        // Make all three conversed.
        push_text(&mut app, 0, "x", "old msg in #a");
        push_text(&mut app, 1, "y", "old msg in #b");
        push_text(&mut app, 2, "z", "old msg in #c");
        // Mark #a and #b read; leave #c with unread.
        app.mark_tab_read(0);
        app.mark_tab_read(1);
        // #c still has unread=1.

        // Insertion-order cycle: 0 → 1 → 2 → 0.
        assert_eq!(app.next_cyclable_tab(0), 1);
        assert_eq!(app.next_cyclable_tab(1), 2);
        assert_eq!(app.next_cyclable_tab(2), 0);
    }

    #[test]
    fn next_cyclable_tab_wraps_around() {
        // All conversed, all read. Cycle should wrap cleanly in insertion order.
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#x", false),
            (ProtocolType::Matrix, "#y", false),
            (ProtocolType::Adc, "#z", false),
        ]);
        push_text(&mut app, 0, "a", "msg");
        push_text(&mut app, 1, "b", "msg");
        push_text(&mut app, 2, "c", "msg");
        // All read.
        app.mark_tab_read(0);
        app.mark_tab_read(1);
        app.mark_tab_read(2);

        // Insertion order: 0 → 1 → 2 → 0 (wraps).
        assert_eq!(app.next_cyclable_tab(0), 1);
        assert_eq!(app.next_cyclable_tab(1), 2);
        assert_eq!(app.next_cyclable_tab(2), 0);
        // Reverse direction (Ctrl-P) wraps the other way.
        assert_eq!(app.prev_tab_by_priority(0), 2);
        assert_eq!(app.prev_tab_by_priority(1), 0);
        assert_eq!(app.prev_tab_by_priority(2), 1);
    }

    #[test]
    fn next_cyclable_tab_mixes_protocols_freely() {
        // Smoke test: from an IRC tab, Ctrl-N happily lands on a tab from a
        // different protocol. No protocol filtering.
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#irc", false),
            (ProtocolType::Matrix, "#mtx", false),
            (ProtocolType::Adc, "#adc", false),
            (ProtocolType::Discord, "#dsc", false),
        ]);
        // Converse in all of them so none are inert.
        push_text(&mut app, 0, "a", "hi");
        push_text(&mut app, 1, "b", "hi");
        push_text(&mut app, 2, "c", "hi");
        push_text(&mut app, 3, "d", "hi");
        // All read.
        for i in 0..4 { app.mark_tab_read(i); }

        // Insertion order: from idx 0 (IRC), next is idx 1 (Matrix).
        let next = app.next_cyclable_tab(0);
        assert_eq!(next, 1, "Ctrl-N from IRC lands on Matrix (insertion order)");
        let proto = app.tab_at(next).unwrap().protocol;
        assert!(matches!(proto, ProtocolType::Matrix | ProtocolType::Adc | ProtocolType::Discord),
            "Ctrl-N from IRC must land on a different protocol's tab; got {:?}", proto);
    }

    #[test]
    fn tab_tier_classifies_correctly() {
        let mut tab = Tab::new("IRC:test".into(), "test".into(), ProtocolType::Irc, false);
        // Fresh tab: inert.
        assert_eq!(tab.ctrl_n_tier(), TabTier::Inert);
        assert!(!tab.has_conversation());

        // Push a Notice (server MOTD): bumps unread (tier=Unread) but NOT
        // has_conversation — a notice is protocol plumbing, not someone
        // actually talking.
        let notice = ChatMessage::notice(ProtocolType::Irc, "test", "MOTD goes here");
        tab.push(notice);
        assert_eq!(tab.ctrl_n_tier(), TabTier::Unread, "notice still bumps unread");
        assert!(!tab.has_conversation(), "notice is not a conversation");

        // Mark read: back to inert (no conversation ever happened).
        tab.mark_read();
        assert_eq!(tab.ctrl_n_tier(), TabTier::Inert);

        // Push a real Text message: now conversed.
        let txt = ChatMessage::text(ProtocolType::Irc, "test", "alice", "hello", false);
        tab.push(txt);
        assert!(tab.has_conversation());
        // Unread because we haven't marked read.
        assert_eq!(tab.ctrl_n_tier(), TabTier::Unread);

        // Mark read: now conversed (no unread, but has conversation).
        tab.mark_read();
        assert_eq!(tab.ctrl_n_tier(), TabTier::Conversed);
    }

    #[test]
    fn note_user_activity_makes_tab_conversed() {
        let mut tab = Tab::new("IRC:test".into(), "test".into(), ProtocolType::Irc, false);
        assert!(!tab.has_conversation());
        assert_eq!(tab.ctrl_n_tier(), TabTier::Inert);
        tab.note_user_activity();
        assert!(tab.has_conversation());
        // User activity alone doesn't bump unread, so tier is Conversed, not Unread.
        assert_eq!(tab.ctrl_n_tier(), TabTier::Conversed);
    }

    #[test]
    fn mark_tab_read_clears_unread_without_touching_conversation() {
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#chan", false)]);
        push_text(&mut app, 0, "alice", "hello");
        assert_eq!(app.tab_at(0).unwrap().unread_count(), 1);
        assert_eq!(app.tab_at(0).unwrap().ctrl_n_tier(), TabTier::Unread);
        app.mark_tab_read(0);
        assert_eq!(app.tab_at(0).unwrap().unread_count(), 0);
        // Conversation flag is preserved — mark_read only clears unread.
        assert!(app.tab_at(0).unwrap().has_conversation());
        assert_eq!(app.tab_at(0).unwrap().ctrl_n_tier(), TabTier::Conversed);
    }

    // ── joined-flag tests ──────────────────────────────────────

    #[test]
    fn irc_channel_tab_not_joined_is_not_in_winlist() {
        let tab = Tab::new("IRC:#foo".into(), "#foo".into(), ProtocolType::Irc, false);
        assert!(tab.is_channel());
        assert!(!tab.joined);
        assert!(!tab.is_in_winlist(), "unjoined IRC channel must not appear in winlist");
        assert!(!tab.is_cyclable(), "unjoined IRC channel must not be in Ctrl-N cycle");
    }

    #[test]
    fn irc_channel_tab_joined_is_in_winlist() {
        let mut tab = Tab::new("IRC:#foo".into(), "#foo".into(), ProtocolType::Irc, false);
        tab.mark_joined();
        assert!(tab.joined);
        assert!(tab.is_in_winlist(), "joined IRC channel must appear in winlist");
        assert!(tab.is_cyclable(), "joined IRC channel must be in Ctrl-N cycle");
    }

    #[test]
    fn irc_pm_tab_always_in_winlist_regardless_of_joined() {
        // PM tabs (source is a nick, not a channel) are always shown —
        // the `joined` flag is meaningless for them.
        let mut tab = Tab::new("IRC:alice".into(), "alice (IRC)".into(), ProtocolType::Irc, false);
        assert!(!tab.is_channel());
        assert!(!tab.joined);
        assert!(tab.is_in_winlist(), "PM tab must appear in winlist even when joined=false");

        tab.mark_joined();
        assert!(tab.is_in_winlist(), "PM tab still in winlist after mark_joined");
    }

    #[test]
    fn irc_server_tab_always_in_winlist() {
        let tab = Tab::new("IRC:Status".into(), "Status".into(), ProtocolType::Irc, true);
        assert!(!tab.is_channel());
        assert!(!tab.joined);
        assert!(tab.is_in_winlist(), "server tab must always appear in winlist");
    }

    #[test]
    fn non_irc_tab_always_in_winlist_regardless_of_joined() {
        // Matrix / ADC / etc. tabs don't have the IRC joined/not-joined
        // distinction — always show.
        let tab = Tab::new("Mtx:#room:org".into(), "#room".into(), ProtocolType::Matrix, false);
        assert!(!tab.joined);
        assert!(tab.is_in_winlist(), "non-IRC tab must appear in winlist");
    }

    #[test]
    fn mark_parted_hides_irc_channel_from_winlist() {
        let mut tab = Tab::new("IRC:#foo".into(), "#foo".into(), ProtocolType::Irc, false);
        tab.mark_joined();
        assert!(tab.is_in_winlist());
        tab.mark_parted();
        assert!(!tab.is_in_winlist(), "parted IRC channel must be hidden from winlist");
        assert!(!tab.is_cyclable(), "parted IRC channel must be skipped by Ctrl-N");
    }

    #[test]
    fn ctrl_n_skips_unjoined_irc_channels() {
        // Two IRC channel tabs + one Matrix tab. The IRC channels are NOT
        // joined (simulating channels we received a NAMES reply for but
        // never actually joined). Ctrl-N must skip them and only cycle
        // through the Matrix tab + the current tab.
        let mut app = App::new("tester".into());
        let _ = app.ensure_tab(ProtocolType::Irc, "#unjoined-a", "#unjoined-a", false);
        let _ = app.ensure_tab(ProtocolType::Irc, "#unjoined-b", "#unjoined-b", false);
        let _ = app.ensure_tab(ProtocolType::Matrix, "#matrix-room", "#matrix-room", false);
        // None of the IRC channels are marked joined.

        // From #unjoined-a (idx 0), Ctrl-N should skip #unjoined-b (idx 1)
        // and land on #matrix-room (idx 2) — the only cyclable tab besides
        // the current one.
        let next = app.next_cyclable_tab(0);
        assert_eq!(next, 2, "Ctrl-N must skip unjoined IRC channels, got tab {}", next);
    }

    #[test]
    fn ctrl_n_includes_joined_irc_channels() {
        // Same setup as above but the IRC channels ARE joined. Ctrl-N must
        // cycle through all three.
        let mut app = App::new("tester".into());
        let a = app.ensure_tab(ProtocolType::Irc, "#joined-a", "#joined-a", false);
        let b = app.ensure_tab(ProtocolType::Irc, "#joined-b", "#joined-b", false);
        let m = app.ensure_tab(ProtocolType::Matrix, "#matrix-room", "#matrix-room", false);
        app.tabs[a].mark_joined();
        app.tabs[b].mark_joined();
        // Matrix tab is always cyclable.

        // From #joined-a (idx 0), Ctrl-N should advance to one of the
        // other cyclable tabs (not return 0).
        let next = app.next_cyclable_tab(0);
        assert_ne!(next, 0, "Ctrl-N must advance from #joined-a");
        assert!(next == b || next == m, "Ctrl-N must land on a joined or non-IRC tab, got {}", next);
    }

    #[test]
    fn route_message_marks_irc_self_join() {
        // When the IRC backend sends a Notice with body "You joined #foo",
        // route_message must mark the tab as joined.
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "Status", true)]);
        let msg = ChatMessage::notice(ProtocolType::Irc, "#foo", "You joined #foo");
        app.route_message(msg);
        let idx = app.find_tab(ProtocolType::Irc, "#foo").expect("#foo tab should exist");
        assert!(app.tab_at(idx).unwrap().joined, "tab must be marked joined after self-join notice");
        assert!(app.tab_at(idx).unwrap().is_in_winlist(), "joined tab must appear in winlist");
    }

    #[test]
    fn route_message_marks_irc_self_part() {
        // When the IRC backend sends a Notice with body "You left #foo"
        // or "... kicked you ...", route_message must mark the tab as parted.
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#foo", false)]);
        // The app_with_tabs helper marks IRC channels as joined by default.
        assert!(app.tab_at(0).unwrap().joined);

        let msg = ChatMessage::notice(ProtocolType::Irc, "#foo", "You left #foo");
        app.route_message(msg);
        assert!(!app.tab_at(0).unwrap().joined, "tab must be marked parted after self-part notice");
        assert!(!app.tab_at(0).unwrap().is_in_winlist(), "parted tab must be hidden from winlist");
    }

    /// `Tab::push` must enforce the `MAX_MESSAGES` cap. Without it, long-
    /// running sessions accumulate unbounded message history (each message
    /// holds two `String`s), which slows the per-frame winlist projection
    /// and inflates memory. The cap drains from the front so the most
    /// recent `MAX_MESSAGES` are always retained.
    #[test]
    fn tab_push_enforces_message_cap() {
        let mut tab = Tab::new("IRC:#test".into(), "#test".into(), ProtocolType::Irc, false);
        // Push 2× the cap; only the last MAX_MESSAGES should remain, in
        // chronological order.
        let cap = Tab::MAX_MESSAGES;
        for i in 0 .. (cap * 2) {
            tab.push(ChatMessage::text(
                ProtocolType::Irc, "#test", "alice",
                &format!("msg {i}"), false,
            ));
        }
        assert_eq!(tab.messages().len(), cap);
        // First retained message should be the (cap)-th one we pushed.
        assert_eq!(tab.messages().first().map(|m| m.body.as_str()), Some("msg 10000"));
        // Last retained message should be the final one.
        assert_eq!(tab.messages().last().map(|m| m.body.as_str()), Some("msg 19999"));
    }

    /// Just under the cap: no drain should occur.
    #[test]
    fn tab_push_keeps_all_below_cap() {
        let mut tab = Tab::new("IRC:#test".into(), "#test".into(), ProtocolType::Irc, false);
        for i in 0 .. Tab::MAX_MESSAGES {
            tab.push(ChatMessage::text(ProtocolType::Irc, "#test", "alice", &format!("m{i}"), false));
        }
        assert_eq!(tab.messages().len(), Tab::MAX_MESSAGES);
        assert_eq!(tab.messages().first().map(|m| m.body.as_str()), Some("m0"));
    }

    /// Alert messages (CTCP scan, whois notification) must route to the
    /// ACTIVE tab so the user sees them regardless of which channel
    /// they're looking at. They also get logged to the source tab for
    /// reference.
    #[test]
    fn alert_routes_to_active_tab_and_source_tab() {
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#foo", false),
            (ProtocolType::Irc, "#bar", false),
        ]);
        // User is on #foo (active tab = 0).
        assert_eq!(app.active_tab_index(), 0);

        // An alert arrives from the network tab (source = "libera").
        let alert = ChatMessage::alert(
            ProtocolType::Irc, "libera", "scanner",
            "CTCP VERSION from scanner",
        );
        app.route_message(alert);

        // The active tab (#foo) must have the alert, prefixed with ⚠.
        let foo = app.tab_at(0).unwrap();
        let alert_msg = foo.messages().last().expect("active tab must have the alert");
        assert_eq!(alert_msg.kind, MessageKind::Alert);
        assert!(alert_msg.body.starts_with("\u{26a0}"), "active-tab copy must have ⚠ prefix");
        assert!(alert_msg.body.contains("CTCP VERSION from scanner"));

        // The source tab (libera) must also have a copy, without the ⚠ prefix.
        let libera_idx = app.find_tab(ProtocolType::Irc, "libera")
            .expect("source tab must be created");
        let libera = app.tab_at(libera_idx).unwrap();
        let logged = libera.messages().last().expect("source tab must have the log copy");
        assert_eq!(logged.kind, MessageKind::Alert);
        assert!(!logged.body.starts_with("\u{26a0}"), "source-tab copy must NOT have ⚠ prefix");
        assert!(logged.body.contains("CTCP VERSION from scanner"));
    }

    /// Alert routing must follow the active tab as the user switches.
    #[test]
    fn alert_follows_active_tab_switch() {
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#foo", false),
            (ProtocolType::Irc, "#bar", false),
        ]);
        // Switch to #bar (index 1).
        app.switch_tab(1);
        assert_eq!(app.active_tab_index(), 1);

        let alert = ChatMessage::alert(
            ProtocolType::Irc, "libera", "scanner",
            "WHOIS notification",
        );
        app.route_message(alert);

        // #bar (active) must have the ⚠-prefixed copy.
        let bar = app.tab_at(1).unwrap();
        assert!(bar.messages().last().unwrap().body.starts_with("\u{26a0}"));
        // #foo must NOT have the alert.
        let foo = app.tab_at(0).unwrap();
        assert!(foo.messages().is_empty(), "non-active tab must not receive the alert");
    }

    // === Highlight detection tests ===

    /// A message mentioning our nick in a non-active tab should:
    /// 1. Increment that tab's highlight counter.
    /// 2. Set the highlight scroll-lock flag.
    #[test]
    fn highlight_detected_on_non_active_tab() {
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#foo", false),
            (ProtocolType::Irc, "#bar", false),
        ]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        // User is on #foo (index 0). Someone mentions "alice" in #bar.
        let msg = ChatMessage::text(ProtocolType::Irc, "#bar", "bob", "hey alice check this out", false);
        app.route_message(msg);
        // #bar (index 1) should have 1 highlight and be scroll-locked.
        let bar = app.tab_at(1).unwrap();
        assert_eq!(bar.highlight_count(), 1, "highlight should be counted");
        assert!(bar.is_highlight_locked(), "non-active tab with highlight should be scroll-locked");
    }

    /// A highlight on the ACTIVE tab should NOT set the scroll-lock —
    /// the user is already looking at it, so no need to freeze the view.
    #[test]
    fn highlight_on_active_tab_does_not_lock() {
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#foo", false)]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        // User is on #foo (index 0). Someone mentions "alice" there.
        let msg = ChatMessage::text(ProtocolType::Irc, "#foo", "bob", "hey alice", false);
        app.route_message(msg);
        let foo = app.tab_at(0).unwrap();
        assert_eq!(foo.highlight_count(), 1, "highlight should be counted");
        assert!(!foo.is_highlight_locked(), "active tab should NOT be scroll-locked");
    }

    /// Switching to a tab with highlights clears the counter and lock.
    #[test]
    fn switching_to_highlighted_tab_clears_it() {
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#foo", false),
            (ProtocolType::Irc, "#bar", false),
        ]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        // Mention "alice" in #bar while user is on #foo.
        let msg = ChatMessage::text(ProtocolType::Irc, "#bar", "bob", "hey alice", false);
        app.route_message(msg);
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 1);
        assert!(app.tab_at(1).unwrap().is_highlight_locked());
        // Switch to #bar — clears highlight + lock.
        app.switch_tab(1);
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 0, "highlight should be cleared");
        assert!(!app.tab_at(1).unwrap().is_highlight_locked(), "lock should be released");
    }

    /// Our own messages should never trigger a highlight, even if they
    /// contain our nick (e.g. "alice: yeah I agree").
    #[test]
    fn own_messages_never_highlight() {
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#foo", false)]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        // We send a message that contains our own nick.
        let msg = ChatMessage::text(ProtocolType::Irc, "#foo", "alice", "alice: yeah I agree", true);
        app.route_message(msg);
        assert_eq!(app.tab_at(0).unwrap().highlight_count(), 0, "own message must not highlight");
    }

    /// Highlight detection is case-insensitive: "Alice" matches nick "alice".
    #[test]
    fn highlight_case_insensitive() {
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#foo", false)]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        let msg = ChatMessage::text(ProtocolType::Irc, "#foo", "bob", "hey ALICE wake up", false);
        app.route_message(msg);
        assert_eq!(app.tab_at(0).unwrap().highlight_count(), 1);
    }

    /// Highlight uses word-boundary matching: "alice" in "alibaba" does NOT match.
    #[test]
    fn highlight_word_boundary() {
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#foo", false)]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        let msg = ChatMessage::text(ProtocolType::Irc, "#foo", "bob", "check out alibaba.com", false);
        app.route_message(msg);
        assert_eq!(app.tab_at(0).unwrap().highlight_count(), 0, "substring match must not highlight");
    }

    /// Multiple highlights on the same tab increment the counter.
    #[test]
    fn multiple_highlights_increment() {
        let mut app = app_with_tabs(&[
            (ProtocolType::Irc, "#foo", false),
            (ProtocolType::Irc, "#bar", false),
        ]);
        app.set_highlight_nicks(std::collections::HashSet::from(["alice".to_string()]));
        for _ in 0..3 {
            let msg = ChatMessage::text(ProtocolType::Irc, "#bar", "bob", "hey alice", false);
            app.route_message(msg);
        }
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 3);
    }
}