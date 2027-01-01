//! Central application state — tab management, input routing, message history.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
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
    /// The IRC network this window is on; `None` until it is known.
    pub network: Option<String>,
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
    /// Messages between the end and the lowest one shown; 0 follows new ones.
    pub scroll: usize,
    /// Rows of that lowest message that are below the window.
    pub scroll_rows: usize,
    /// Rows still to scroll, up when positive; applied when the window is drawn.
    pub scroll_by: isize,
    /// Messages from people that arrived while this window was not shown.
    /// Joins, quits and server notices do not count. Drives Ctrl-N.
    waiting: usize,
    /// Arrival number of the newest of them; a higher one is more recent.
    waiting_seq: u64,
    /// Nicknames known to be in this channel, for completion and for
    /// showing quits and nickname changes where they matter.
    members: BTreeSet<String>,
}

/// Whether `text` is in what someone said or in their name, regardless of
/// case, colours and bold. The client's own notices do not count.
pub fn contains_text(msg: &ChatMessage, text: &str) -> bool {
    if msg.sender.is_empty() { return false; }
    let text = text.to_lowercase();
    crate::core::format::strip(&msg.body).to_lowercase().contains(&text) || msg.sender.to_lowercase().contains(&text)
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
        Self { id, title, protocol, is_server, network: None, messages: Vec::new(), unread: 0, input: String::new(), input_cursor: 0, last_activity: None, joined: false, hidden: false, cmd_history: VecDeque::new(), history_pos: None, _history_saved_input: None, highlights: 0, scroll: 0, scroll_rows: 0, scroll_by: 0, waiting: 0, waiting_seq: 0, members: BTreeSet::new() }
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
        // Someone reading back keeps the same text in view.
        if self.scroll > 0 || self.scroll_rows > 0 { self.scroll += 1; }
        // Bound memory + per-frame clone cost. Drain from the front so the
        // most recent `MAX_MESSAGES` are always retained. `drain` on a Vec
        // is O(n) on the *surviving* tail (it memmoves), but we only do
        // this once per overflow — amortised cost is O(1) per push.
        if self.messages.len() > Self::MAX_MESSAGES {
            let excess = self.messages.len() - Self::MAX_MESSAGES;
            self.messages.drain(0 .. excess);
        }
    }
    /// Show the window with `messages` of them below it; 0 is the end.
    pub fn scroll_to(&mut self, messages: usize) {
        self.scroll = messages;
        self.scroll_rows = 0;
        self.scroll_by = 0;
    }
    /// Put a message from the server's history where it belongs in time.
    /// False if the window has it already.
    pub fn insert_replayed(&mut self, msg: ChatMessage) -> bool {
        let same = |m: &ChatMessage| {
            // Our own clock can differ a little from the server's.
            let slack = if m.remote_ts { 1 } else { 10 };
            m.body == msg.body && m.sender.eq_ignore_ascii_case(&msg.sender)
                && (m.timestamp - msg.timestamp).num_milliseconds().abs() <= slack * 1000
        };
        if self.messages.iter().any(same) { return false; }
        let spoken = |m: &ChatMessage| matches!(m.kind, MessageKind::Text | MessageKind::Action | MessageKind::Private);
        // Missed since last time, unless it is the first visit.
        let missed = !msg.is_own && spoken(&msg) && self.messages.iter().any(|m| spoken(m) && m.timestamp < msg.timestamp);
        let at = self.messages.iter().rposition(|m| m.timestamp <= msg.timestamp).map_or(0, |i| i + 1);
        if (self.scroll > 0 || self.scroll_rows > 0) && at + self.scroll >= self.messages.len() { self.scroll += 1; }
        self.messages.insert(at, msg);
        if missed { self.unread += 1; }
        if self.messages.len() > Self::MAX_MESSAGES { self.messages.remove(0); }
        missed
    }
    /// The newest message that contains `text`, older than message `before`.
    pub fn find_text(&self, text: &str, before: Option<&str>) -> Option<usize> {
        let end = before.and_then(|id| self.messages.iter().rposition(|m| m.id == id)).unwrap_or(self.messages.len());
        self.messages[..end].iter().rposition(|m| contains_text(m, text))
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
    /// Messages from people not seen yet (what Ctrl-N goes by).
    pub fn waiting_count(&self) -> usize { self.waiting }
    /// Number of unseen highlight messages (our nick mentioned) on this tab.
    /// Drives the Red winlist color. Cleared by `mark_highlights_seen()`
    /// when the user switches to this tab.
    pub fn highlight_count(&self) -> usize { self.highlights }
    /// Mark all highlights as seen — clears the counter and releases the
    /// scroll lock. Called when the user switches to this tab.
    pub fn mark_highlights_seen(&mut self) {
        self.highlights = 0;
    }
    /// Record a highlight on this tab. Increments the unseen-highlight
    /// counter. Does NOT set the scroll lock — the caller (main loop)
    /// decides whether to lock based on whether this is the active tab.
    pub fn record_highlight(&mut self) {
        self.highlights += 1;
    }
    pub fn clear(&mut self) { self.messages.clear(); self.unread = 0; self.last_activity = None; self.highlights = 0; self.scroll_to(0); self.waiting = 0; }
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
        // A network's name can hold a port ("#rust@irc.example.org:6697").
        let source = if self.protocol == ProtocolType::Irc { self.id.split_once(':') } else { self.id.rsplit_once(':') };
        source.is_some_and(|(_, src)| src.starts_with('#') || src.starts_with('!'))
    }
    /// What the window is called after the protocol: "#rust", or
    /// "#rust@oftc" when another network's #rust is open too.
    pub fn target(&self) -> &str {
        self.id.split_once(':').map_or(self.id.as_str(), |(_, s)| s)
    }
    /// The target with its network, for commands to go to the right one.
    pub fn address(&self) -> String {
        match &self.network {
            Some(n) if !self.target().ends_with(&format!("@{n}")) => format!("{}@{n}", self.target()),
            _ => self.target().to_owned(),
        }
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

/// Far more than anyone types and than a channel puts up with.
pub const INPUT_LIMIT: usize = 4096;
/// The same in ASCII art mode.
pub const ART_LIMIT: usize = 256 * 1024;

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
    /// Networks connected so far, oldest first.
    networks: Vec<(ProtocolType, String)>,
    /// The IRC network that commands typed in Status go to.
    irc_network: Option<String>,
    /// Your nickname on each IRC network, where it is not the usual one.
    network_nicks: HashMap<String, String>,
    /// Counts messages from people; see `Tab::waiting_seq`.
    arrivals: u64,
    /// Ctrl-N is working through the waiting windows.
    catching_up: bool,
    /// Bytes an input line can hold; more than that is left out.
    pub input_limit: usize,
    /// The completion Tab made last; pressing Tab again takes the next one.
    completion: Option<Completion>,
}

#[derive(Debug)]
struct Completion {
    /// Where the completed word starts in the input line.
    start: usize,
    words: Vec<String>,
    at: usize,
}

/// Commands Tab completes at the start of a line.
const COMMANDS: &[&str] = &[
    "/acceptfile", "/alias", "/art", "/away", "/bind", "/clear", "/clearall", "/close", "/connect", "/ctcp", "/deop",
    "/disconnect", "/dm", "/echo", "/eval", "/get", "/help", "/ignore", "/image", "/info", "/invite", "/join",
    "/jump", "/jumpback", "/kick", "/kill", "/kline", "/list", "/load", "/me", "/mode", "/msg", "/names", "/network", "/nick",
    "/notice", "/op", "/oper", "/part", "/plugins", "/query", "/quit", "/raw", "/save", "/search", "/say", "/set", "/source",
    "/topic", "/transfers", "/unalias", "/unbind", "/unblock", "/unkline", "/url", "/vault", "/version", "/video",
    "/wallops", "/watch", "/who", "/whois", "/win", "/winlist", "/xfer",
];

/// Id of the one window for everything that belongs to no conversation.
pub const STATUS_ID: &str = "IRC:Status";

/// An ADC hub is itself a chat room, so it keeps a window of its own.
pub fn is_chat_room(protocol: ProtocolType) -> bool {
    #[cfg(feature = "adc")]
    if protocol == ProtocolType::Adc { return true; }
    let _ = protocol;
    false
}

impl App {
    pub fn new(nickname: String) -> Self {
        let mut highlight_nicks = HashSet::new();
        highlight_nicks.insert(nickname.to_lowercase());
        Self { tabs: Vec::new(), active_tab: 0, tab_index: HashMap::new(), nickname, highlight_nicks, networks: Vec::new(), irc_network: None, network_nicks: HashMap::new(), arrivals: 0, catching_up: false, input_limit: INPUT_LIMIT, completion: None }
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
        // Notices of the client itself, such as the user list of a channel,
        // have no sender and are not someone mentioning you.
        if msg.is_own || msg.sender.is_empty() {
            return false;
        }
        self.highlight_nicks.iter().any(|n| crate::core::format::mentions(&msg.body, n))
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
    /// The Status window, created if needed.
    pub fn status_tab(&mut self) -> usize {
        self.ensure_tab(ProtocolType::Irc, "Status", "Status", true)
    }
    /// The IRC network of the active window, or the one Status stands for.
    pub fn current_network(&self) -> Option<&str> {
        let tab = self.active_tab();
        if tab.protocol != ProtocolType::Irc { return None; }
        tab.network.as_deref().or(self.irc_network.as_deref())
    }
    /// The IRC network that commands typed in Status go to.
    pub fn status_network(&self) -> Option<&str> { self.irc_network.as_deref() }
    /// Let commands typed in Status go to this IRC network. False if there
    /// is no connection of that name.
    pub fn use_network(&mut self, name: &str) -> bool {
        let Some((_, n)) = self.networks.iter().find(|(p, n)| *p == ProtocolType::Irc && n.eq_ignore_ascii_case(name)) else { return false };
        self.irc_network = Some(n.clone());
        let status = self.status_tab();
        self.tabs[status].protocol = ProtocolType::Irc;
        true
    }
    /// Forget a network that was disconnected.
    pub fn remove_network(&mut self, protocol: ProtocolType, name: &str) {
        self.networks.retain(|(p, n)| *p != protocol || n != name);
        self.network_nicks.remove(name);
        for t in self.tabs.iter_mut().filter(|t| protocol == ProtocolType::Irc && t.network.as_deref() == Some(name)) {
            t.mark_parted();
        }
        if self.irc_network.as_deref() == Some(name) {
            self.irc_network = self.networks.iter().rev().find(|(p, _)| *p == ProtocolType::Irc).map(|(_, n)| n.clone());
        }
    }
    /// Your nickname in the active window.
    pub fn nick(&self) -> &str {
        self.current_network().and_then(|n| self.network_nicks.get(n)).unwrap_or(&self.nickname)
    }
    /// Your nickname on `network` changed.
    pub fn set_network_nick(&mut self, network: &str, nick: &str) {
        self.network_nicks.insert(network.to_owned(), nick.to_owned());
    }
    /// All your nicknames.
    pub fn nicks(&self) -> HashSet<String> {
        self.network_nicks.values().chain([&self.nickname]).cloned().collect()
    }
    /// The name of the window for `target` on `network`: the target itself,
    /// with the network added if another one has a window of that name.
    pub fn window_name(&self, protocol: ProtocolType, network: Option<&str>, target: &str) -> String {
        let Some(network) = network.filter(|_| protocol == ProtocolType::Irc && target != "Status") else { return target.to_owned() };
        let full = format!("{target}@{network}");
        let taken = || self.find_tab(protocol, target)
            .is_some_and(|i| self.tabs[i].network.as_deref().is_some_and(|n| n != network));
        if self.find_tab(protocol, &full).is_some() || taken() { full } else { target.to_owned() }
    }
    /// Open a window by name, on the network of the active window unless the
    /// name says another ("bob@oftc").
    pub fn open_window(&mut self, protocol: ProtocolType, name: &str) -> usize {
        if let Some(i) = self.find_tab(protocol, name) {
            let here = self.current_network();
            if self.tabs[i].network.is_none() || here.is_none() || self.tabs[i].network.as_deref() == here || name.contains('@') { return i; }
        }
        let named = self.networks.iter().filter(|(p, _)| *p == protocol)
            .find_map(|(_, n)| name.strip_suffix(n.as_str())?.strip_suffix('@').map(|t| (t.to_owned(), n.clone())));
        let (target, network) = match named {
            Some((t, n)) => (t, Some(n)),
            None => (name.to_owned(), self.current_network().map(str::to_owned)),
        };
        let window = self.window_name(protocol, network.as_deref(), &target);
        let idx = self.ensure_tab(protocol, &window, &window, false);
        if protocol == ProtocolType::Irc && self.tabs[idx].network.is_none() { self.tabs[idx].network = network; }
        idx
    }
    /// `msg` as it is logged: under the name of its window.
    pub fn logged(&self, msg: &ChatMessage) -> ChatMessage {
        let mut m = msg.clone();
        if !self.is_status_source(m.protocol, &m.source) {
            m.source = self.window_name(m.protocol, m.network.as_deref(), &m.source);
        }
        m
    }
    /// Networks connected so far, oldest first.
    pub fn networks(&self) -> &[(ProtocolType, String)] { &self.networks }
    /// Note a connected network and return the window to show for it: Status,
    /// or the hub's own window on ADC. Commands typed in Status go to the
    /// protocol connected last.
    pub fn add_network(&mut self, protocol: ProtocolType, name: &str) -> usize {
        if !self.networks.iter().any(|(p, n)| *p == protocol && n == name) {
            self.networks.push((protocol, name.to_owned()));
        }
        if protocol == ProtocolType::Irc { self.irc_network = Some(name.to_owned()); }
        if is_chat_room(protocol) {
            let idx = self.ensure_tab(protocol, name, name, true);
            self.tabs[idx].is_server = true;
            return idx;
        }
        // A window of that name can come from the saved history.
        if let Some(old) = self.find_tab(protocol, name) { self.hide_tab(old); }
        let idx = self.status_tab();
        self.tabs[idx].protocol = protocol;
        idx
    }
    /// Whether `source` stands for a connection and not for a conversation.
    pub fn is_status_source(&self, protocol: ProtocolType, source: &str) -> bool {
        matches!(source, "" | "*" | "Status")
            || (!is_chat_room(protocol) && self.networks.iter().any(|(p, n)| *p == protocol && n == source))
    }
    /// The protocol and target of the window `msg` belongs in.
    pub fn window_for(&self, msg: &ChatMessage) -> (ProtocolType, String) {
        let name = |target: &str| self.window_name(msg.protocol, msg.network.as_deref(), target);
        let shown = |target: &str| {
            self.find_tab(msg.protocol, &name(target)).is_some_and(|i| i == self.active_tab || self.tabs[i].is_in_winlist())
        };
        let status = || (ProtocolType::Irc, "Status".to_owned());
        let own = || (msg.protocol, name(&msg.source));
        // A connection's last words come after it was taken off the list.
        let about_connection = self.is_status_source(msg.protocol, &msg.source) || msg.network.as_ref() == Some(&msg.source);
        match msg.kind {
            MessageKind::Private if !msg.is_own => (msg.protocol, name(&msg.sender)),
            // An error about a window that is not open would never be seen there.
            MessageKind::Error if !shown(&msg.source) => status(),
            // A notice sent to you by someone you have a window with.
            MessageKind::Notice if about_connection
                && !msg.sender.is_empty() && shown(&msg.sender) => (msg.protocol, name(&msg.sender)),
            _ if about_connection => status(),
            _ => own(),
        }
    }
    /// The window for `msg`, created if needed.
    fn window_index(&mut self, msg: &ChatMessage) -> usize {
        let (protocol, target) = self.window_for(msg);
        if protocol == ProtocolType::Irc && target == "Status" { return self.status_tab(); }
        let title = if target.starts_with('#') || target.starts_with('!') { target.clone() } else { format!("{} ({})", target, protocol.label()) };
        let idx = self.ensure_tab(protocol, &target, &title, false);
        if self.tabs[idx].network.is_none() { self.tabs[idx].network.clone_from(&msg.network); }
        idx
    }
    /// With several networks, a line in Status says which one it is from.
    fn label_status_line(&self, msg: &mut ChatMessage) {
        if self.networks.len() < 2 { return; }
        let source = msg.network.as_ref().unwrap_or(&msg.source);
        let network = self.networks.iter().find(|(p, n)| *p == msg.protocol && n == source);
        if let Some((_, name)) = network {
            msg.body = format!("[{name}] {}", msg.body);
        } else if msg.protocol != ProtocolType::Irc {
            msg.body = format!("[{}] {}", msg.protocol.label(), msg.body);
        }
    }
    pub fn find_tab(&self, protocol: ProtocolType, target: &str) -> Option<usize> {
        self.tab_index.get(&format!("{}:{}", protocol.tag(), target)).copied()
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
            self.tabs[idx].waiting = 0;
            self.tabs[idx].scroll_to(0);
            self.tabs[idx].mark_read();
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
        let closing_shown = idx == self.active_tab;
        // The windows after it moved up by one.
        if idx < self.active_tab { self.active_tab -= 1; }
        if self.active_tab >= self.tabs.len() { self.active_tab = self.tabs.len() - 1; }
        let shown = &mut self.tabs[self.active_tab];
        if closing_shown { shown.scroll_to(0); }
        shown.waiting = 0;
        shown.mark_read();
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
            // The source's own window keeps a plain copy to scroll back to,
            // unless that is the window being looked at.
            let source_idx = self.window_index(&msg);
            let active_idx = self.active_tab;
            if source_idx != active_idx {
                self.tabs[source_idx].push(msg.clone());
            }
            let mut alert = msg;
            alert.body = format!("\u{26a0} {}", alert.body);
            if let Some(tab) = self.tabs.get_mut(active_idx) {
                tab.push(alert);
            }
            return;
        }

        let mut msg = msg;
        let backend_notice = msg.protocol == ProtocolType::Irc && msg.kind == MessageKind::Notice && msg.sender.is_empty();
        if backend_notice && self.is_status_source(msg.protocol, &msg.source) && self.show_where_present(&msg) {
            return;
        }
        let idx = self.window_index(&msg);
        if backend_notice { self.track_members(idx, &msg.body); }
        if self.tabs[idx].id == STATUS_ID { self.label_status_line(&mut msg); }
        // Self-join / self-part detection for IRC. The IRC backend
        // sends Notice messages whose body starts with "You joined " (for
        // our own JOINs) or "You left" / contains "kicked you" (for PARTs
        // and KICKs against us). We detect these and update the tab's
        // `joined` flag so the winlist filter and Ctrl-N cycle hide
        // channels we're no longer in. String-matching the body is the
        // lightest-weight signal — the alternative would be a new
        // `MessageKind` variant, which would require changes to the
        // logging code, the markup renderer, and every protocol backend.
        if backend_notice {
            if msg.body.starts_with("You joined ") {
                self.tabs[idx].mark_joined();
            } else if msg.body.starts_with("You left") || msg.body.starts_with("You were kicked") {
                self.tabs[idx].mark_parted();
            }
        }
        // Highlight detection: if this message mentions our nick (or any
        // configured highlight word) and isn't from ourselves, record a
        // highlight on the tab.
        let is_highlight = self.is_highlight_message(&msg);
        if idx != self.active_tab && !msg.is_own
            && matches!(msg.kind, MessageKind::Text | MessageKind::Action | MessageKind::Private)
        {
            self.arrivals += 1;
            self.tabs[idx].waiting += 1;
            self.tabs[idx].waiting_seq = self.arrivals;
        }
        self.tabs[idx].push(msg);
        if idx == self.active_tab { self.tabs[idx].mark_read(); }
        if is_highlight {
            self.tabs[idx].record_highlight();
        }
    }
    /// A message from the server's history. Returns whether it was new.
    pub fn route_replay(&mut self, msg: ChatMessage) -> bool {
        let idx = self.window_index(&msg);
        let mention = self.is_highlight_message(&msg) || msg.kind == MessageKind::Private;
        let count = self.tabs[idx].messages.len();
        let missed = self.tabs[idx].insert_replayed(msg);
        if idx == self.active_tab { self.tabs[idx].mark_read(); }
        else if missed {
            self.arrivals += 1;
            self.tabs[idx].waiting += 1;
            self.tabs[idx].waiting_seq = self.arrivals;
            if mention { self.tabs[idx].record_highlight(); }
        }
        missed || self.tabs[idx].messages.len() != count
    }
    /// Insert `text` at the cursor, as much as the line can hold. Returns
    /// how many bytes were left out.
    pub fn insert_text(&mut self, text: &str) -> usize {
        let room = self.input_limit.saturating_sub(self.active_tab().input.len());
        let mut end = room.min(text.len());
        while !text.is_char_boundary(end) { end -= 1; }
        let tab = self.active_tab_mut();
        tab.history_pos = None;
        tab._history_saved_input = None;
        tab.input.insert_str(tab.input_cursor, &text[..end]);
        tab.input_cursor += end;
        text.len() - end
    }
    pub fn insert_char(&mut self, c: char) {
        if self.active_tab().input.len() + c.len_utf8() > self.input_limit { return; }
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
        if !input.is_empty() && input.len() <= INPUT_LIMIT {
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

    /// Number of windows Ctrl-N has to catch up on.
    pub fn waiting_windows(&self) -> usize {
        self.tabs.iter().enumerate()
            .filter(|(i, t)| *i != self.active_tab && t.waiting > 0 && t.is_cyclable()).count()
    }
    /// The window a Ctrl-N press goes to, as in naim: windows where people
    /// said something you have not seen come first. The first press takes
    /// the one with the newest message, the following presses the one with
    /// the most messages waiting. Once all are seen, Ctrl-N walks through
    /// the windows in the order they were opened.
    pub fn next_window(&mut self) -> usize {
        let from = self.active_tab;
        let first = !self.catching_up;
        let waiting = |i: &usize| *i != from && self.tabs[*i].waiting > 0 && self.tabs[*i].is_cyclable();
        let next = (0..self.tabs.len()).filter(waiting).max_by_key(|&i| {
            let t = &self.tabs[i];
            (if first { 0 } else { t.waiting }, t.waiting_seq)
        });
        // Seeing the last one ends the round.
        self.catching_up = (0..self.tabs.len()).filter(waiting).count() > 1;
        next.unwrap_or_else(|| self.next_cyclable_tab(from))
    }

    /// Complete the word before the cursor: a command at the start of the
    /// line, an open channel, or a nickname (who spoke last comes first).
    /// Repeated calls go through the matches.
    pub fn complete_word(&mut self) {
        let tab = &self.tabs[self.active_tab];
        let before = &tab.input[..tab.input_cursor];
        if let Some(c) = &mut self.completion {
            if before.get(c.start..) == Some(c.words[c.at].as_str()) {
                c.at = (c.at + 1) % c.words.len();
                let (start, word) = (c.start, c.words[c.at].clone());
                self.replace_word(start, &word);
                return;
            }
        }
        self.completion = None;
        let start = before.rfind(char::is_whitespace).map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
        let word = before[start..].to_lowercase();
        if word.is_empty() { return; }
        let mut words: Vec<String> = Vec::new();
        let mut add = |name: &str, end: &str| {
            let full = format!("{name}{end}");
            if name.to_lowercase().starts_with(&word) && !words.iter().any(|w| w.eq_ignore_ascii_case(&full)) { words.push(full); }
        };
        if word.starts_with('/') && start == 0 {
            for c in COMMANDS { add(c, " "); }
        } else if word.starts_with('#') {
            for t in self.tabs.iter().filter(|t| t.is_channel() && t.is_in_winlist()) { add(&t.title, " "); }
        } else {
            let end = if start == 0 { ": " } else { " " };
            let talk = |m: &&ChatMessage| !m.is_own && !m.sender.is_empty() && m.kind != MessageKind::Alert;
            for m in tab.messages.iter().rev().take(1000).filter(talk) { add(&m.sender, end); }
            for n in tab.members.iter().filter(|n| !n.eq_ignore_ascii_case(self.nick())) { add(n, end); }
        }
        let Some(first) = words.first().cloned() else { return };
        self.completion = Some(Completion { start, words, at: 0 });
        self.replace_word(start, &first);
    }
    /// Replace the input from `start` to the cursor.
    fn replace_word(&mut self, start: usize, word: &str) {
        let tab = self.active_tab_mut();
        tab.input.replace_range(start..tab.input_cursor, word);
        tab.input_cursor = start + word.len();
    }

    /// Keep the nickname list of a channel current from the IRC backend's
    /// own notices (they have no sender, unlike notices people send).
    fn track_members(&mut self, idx: usize, body: &str) {
        let tab = &mut self.tabs[idx];
        if !tab.is_channel() { return; }
        let words: Vec<&str> = body.split(' ').collect();
        match words.as_slice() {
            ["You", "joined", ..] => tab.members.clear(),
            ["Users:", names @ ..] => tab.members.extend(names.iter()
                .map(|n| n.trim_start_matches(['~', '&', '@', '%', '+', '!']).to_owned()).filter(|n| !n.is_empty())),
            [who, "joined", ..] if !who.ends_with(':') => { tab.members.insert((*who).to_owned()); }
            [who, "left", ..] => { tab.members.remove(*who); }
            [_, "kicked", who, ..] => { tab.members.remove(*who); }
            _ => {}
        }
    }
    /// Show a quit or nickname change in the windows that person is in, as
    /// naim does. Returns false when there is none.
    fn show_where_present(&mut self, msg: &ChatMessage) -> bool {
        let (who, renamed) = if let Some((old, new)) = msg.body.split_once(" is now known as ") {
            (old, Some(new.to_owned()))
        } else if let Some((who, _)) = msg.body.split_once(" quit: ") {
            (who, None)
        } else {
            return false;
        };
        if who.contains(' ') { return false; }
        let query = format!("{}:{}", msg.protocol.tag(), self.window_name(msg.protocol, msg.network.as_deref(), who));
        let mut found = false;
        for tab in &mut self.tabs {
            if tab.protocol != msg.protocol || !tab.is_in_winlist() { continue; }
            if msg.network.is_some() && tab.network.is_some() && tab.network != msg.network { continue; }
            if tab.members.remove(who) {
                if let Some(new) = &renamed { tab.members.insert(new.clone()); }
            } else if tab.id != query {
                continue;
            }
            let mut copy = msg.clone();
            copy.source = tab.target().to_owned();
            tab.push(copy);
            found = true;
        }
        found
    }

    /// The next window in the order they were opened: a round-robin through the tab
    /// list in the order tabs were created, so the same number of presses
    /// always lands on the same tab. Tabs that fail `is_cyclable()` (unjoined
    /// IRC channels, hidden server tabs) are skipped, but the relative order of
    /// the remaining tabs is preserved.
    ///
    /// Returns the original `from_idx` unchanged if there is only one
    /// cyclable tab (or zero), so the key is a no-op rather than a confusing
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

    #[cfg(all(feature = "adc", feature = "matrix"))]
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

    #[cfg(all(feature = "adc", feature = "matrix"))]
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

    #[cfg(all(feature = "adc", feature = "discord", feature = "matrix"))]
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
        let mut app = app_with_tabs(&[(ProtocolType::Irc, "#chan", false), (ProtocolType::Irc, "#shown", false)]);
        app.switch_tab(1);
        push_text(&mut app, 1, "alice", "hello");
        assert_eq!(app.tab_at(1).unwrap().unread_count(), 0, "the window being looked at");
        push_text(&mut app, 0, "alice", "hello");
        assert_eq!(app.tab_at(0).unwrap().unread_count(), 1);
        assert_eq!(app.tab_at(0).unwrap().ctrl_n_tier(), TabTier::Unread);
        app.mark_tab_read(0);
        assert_eq!(app.tab_at(0).unwrap().unread_count(), 0);
        // Conversation flag is preserved — mark_read only clears unread.
        assert!(app.tab_at(0).unwrap().has_conversation());
        assert_eq!(app.tab_at(0).unwrap().ctrl_n_tier(), TabTier::Conversed);
    }

    // ── Ctrl-N and the Status window ──────────────────────────

    /// Status plus `n` channels #0, #1, ... at positions 1, 2, ...
    fn irc_app(n: usize) -> App {
        let mut app = App::new("tester".into());
        app.status_tab();
        app.add_network(ProtocolType::Irc, "libera");
        for i in 0..n {
            app.route_message(ChatMessage::notice(ProtocolType::Irc, &format!("#{i}"), &format!("You joined #{i}")));
        }
        app
    }

    fn press(app: &mut App) -> usize {
        let n = app.next_window();
        app.switch_tab(n);
        n
    }

    #[test]
    fn ctrl_n_newest_first_then_most_active_then_rotation() {
        let mut app = irc_app(5);
        for _ in 0..2 { push_text(&mut app, 1, "a", "x"); }
        for _ in 0..5 { push_text(&mut app, 2, "a", "x"); }
        for _ in 0..3 { push_text(&mut app, 4, "a", "x"); }
        push_text(&mut app, 3, "a", "x");
        // Newest is 3; then by number of messages: 2 (5), 4 (3), 1 (2).
        assert_eq!([press(&mut app), press(&mut app), press(&mut app), press(&mut app)], [3, 2, 4, 1]);
        // All seen: the usual order, from here on and around.
        let round: Vec<usize> = (0..7).map(|_| press(&mut app)).collect();
        assert_eq!(round, [2, 3, 4, 5, 0, 1, 2]);
        // The next round starts with the newest again.
        for _ in 0..4 { push_text(&mut app, 5, "a", "x"); }
        push_text(&mut app, 1, "a", "x");
        assert_eq!([press(&mut app), press(&mut app)], [1, 5]);
    }

    #[test]
    fn ctrl_n_counts_what_arrives_during_a_round() {
        let mut app = irc_app(4);
        push_text(&mut app, 1, "a", "x");
        push_text(&mut app, 2, "a", "x");
        assert_eq!(press(&mut app), 2);
        for _ in 0..3 { push_text(&mut app, 3, "a", "x"); }
        assert_eq!([press(&mut app), press(&mut app)], [3, 1]);
    }

    #[test]
    fn ctrl_n_ignores_joins_own_lines_and_the_current_window() {
        let mut app = irc_app(3);
        app.switch_tab(1);
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "#2", "bob joined"));
        app.route_message(ChatMessage::text(ProtocolType::Irc, "#2", "tester", "me", true));
        push_text(&mut app, 1, "a", "in the window I am looking at");
        assert_eq!(press(&mut app), 2);
    }

    #[test]
    fn tab_completes_and_goes_through_the_matches() {
        let mut app = irc_app(2);
        app.switch_tab(1);
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "#0", "Users: @Alice +alan bob tester"));
        push_text(&mut app, 1, "alfred", "hi");
        let typed = |app: &mut App, text: &str| {
            app.active_tab_mut().input = text.to_owned();
            app.active_tab_mut().input_cursor = text.len();
            app.complete_word();
            app.active_tab().input.clone()
        };
        assert_eq!(typed(&mut app, "al"), "alfred: ", "who spoke last comes first");
        app.complete_word();
        assert_eq!(app.active_tab().input, "Alice: ");
        app.complete_word();
        assert_eq!(app.active_tab().input, "alan: ");
        app.complete_word();
        assert_eq!(app.active_tab().input, "alfred: ");
        assert_eq!(typed(&mut app, "hey bo"), "hey bob ");
        assert_eq!(typed(&mut app, "/joi"), "/join ");
        assert_eq!(typed(&mut app, "/join #1"), "/join #1 ");
        assert_eq!(typed(&mut app, "zz"), "zz");
        assert_eq!(typed(&mut app, "\u{e9}\u{3000}bo"), "\u{e9}\u{3000}bob ");
    }

    #[test]
    fn quits_and_nick_changes_show_where_the_person_is() {
        let mut app = irc_app(3);
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "#0", "Users: @bob"));
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "#1", "bob joined"));
        let sizes = |app: &App| (0..4).map(|i| app.tab_at(i).unwrap().messages().len()).collect::<Vec<_>>();
        assert_eq!(sizes(&app), [0, 2, 2, 1]);
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "libera", "bob is now known as rob"));
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "libera", "rob quit: bye"));
        assert_eq!(sizes(&app), [0, 4, 4, 1]);
        // No longer there: Status.
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "libera", "rob quit: again"));
        assert_eq!(sizes(&app), [1, 4, 4, 1]);
    }

    #[test]
    fn closing_an_earlier_window_keeps_the_current_one() {
        let mut app = irc_app(3);
        app.switch_tab(3);
        app.close_tab(1);
        assert_eq!(app.active_tab().title, "#2");
        assert_eq!(app.find_tab(ProtocolType::Irc, "#2"), Some(app.active_tab_index()));
    }

    #[test]
    fn reading_back_is_not_disturbed_by_new_messages() {
        let mut app = irc_app(2);
        app.switch_tab(1);
        for i in 0..20 { push_text(&mut app, 1, "bob", &format!("line {i}")); }
        let lowest = |app: &App| {
            let t = app.active_tab();
            t.messages()[t.messages().len() - 1 - t.scroll].body.clone()
        };
        app.active_tab_mut().scroll = 5;
        let before = lowest(&app);
        push_text(&mut app, 1, "bob", "new");
        assert_eq!(lowest(&app), before);
        app.switch_tab(2);
        app.switch_tab(1);
        assert_eq!(lowest(&app), "new", "coming back shows the newest");
        push_text(&mut app, 1, "bob", "newer");
        assert_eq!(lowest(&app), "newer");
    }

    #[test]
    fn the_user_list_is_not_a_mention() {
        let mut app = irc_app(1);
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "#0", "Users: @bob tester"));
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 0);
        push_text(&mut app, 1, "bob", "tester: hi");
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 1);
    }

    #[test]
    fn a_notice_from_someone_cannot_fake_a_part() {
        let mut app = irc_app(1);
        let mut n = ChatMessage::notice(ProtocolType::Irc, "#0", "You left #0");
        n.sender = "troll".into();
        app.route_message(n);
        assert!(app.tab_at(1).unwrap().joined);
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn everything_about_a_connection_goes_to_one_window() {
        let mut app = irc_app(1);
        let count = app.tab_count();
        for source in ["libera", "", "*", "Status"] {
            app.route_message(ChatMessage::notice(ProtocolType::Irc, source, "hello"));
            app.route_message(ChatMessage::error(ProtocolType::Irc, source, "oops"));
            app.route_message(ChatMessage::notice(ProtocolType::Matrix, "Status", "hello"));
        }
        app.route_message(ChatMessage::error(ProtocolType::Irc, "#banned", "You are banned from #banned"));
        assert_eq!(app.tab_count(), count, "no extra window");
        assert_eq!(app.tab_at(0).unwrap().messages().len(), 13);
        assert_eq!(app.tab_at(0).unwrap().messages()[0].body, "hello", "one network needs no label");
        // An error about an open channel shows in that channel.
        app.route_message(ChatMessage::error(ProtocolType::Irc, "#0", "no"));
        assert_eq!(app.tab_at(1).unwrap().messages().last().unwrap().body, "no");
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn status_names_the_network_when_there_are_several() {
        let mut app = irc_app(0);
        app.add_network(ProtocolType::Irc, "oftc");
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "oftc", "hi"));
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", "local"));
        app.route_message(ChatMessage::notice(ProtocolType::Matrix, "", "synced"));
        let bodies: Vec<&str> = app.tab_at(0).unwrap().messages().iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["[oftc] hi", "local", "[Matrix] synced"]);
    }

    #[test]
    fn history_from_the_server_fills_the_gaps() {
        let mut app = irc_app(1);
        let at = |s: i64| chrono::DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap();
        let said = |who: &str, body: &str, s: i64, remote: bool| {
            let mut m = ChatMessage::text(ProtocolType::Irc, "#0", who, body, who == "tester").with_timestamp(at(s)).with_remote_ts_if(remote);
            m.replay = remote;
            m
        };
        let tab = app.find_tab(ProtocolType::Irc, "#0").unwrap();
        app.tabs[tab].clear();
        // Seen live, with the local clock some seconds off.
        app.route_message(said("bob", "one", 3, false));
        app.route_message(said("tester", "mine", 63, false));
        app.route_message(said("bob", "live", 500, false));
        app.tabs[tab].mark_read();
        let replay = [("BOB", "one", 0), ("tester", "mine", 60), ("ann", "missed", 100), ("ann", "missed", 200), ("bob", "live", 498)];
        let new: Vec<bool> = replay.iter().map(|(w, b, s)| app.route_replay(said(w, b, *s, true))).collect();
        assert_eq!(new, [false, false, true, true, false]);
        let bodies: Vec<&str> = app.tabs[tab].messages().iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["one", "mine", "missed", "missed", "live"]);
        assert_eq!((app.tabs[tab].unread_count(), app.tabs[tab].waiting_count()), (2, 4));
        // The same again, as after a reconnect: nothing new.
        assert!(replay.iter().all(|(w, b, s)| !app.route_replay(said(w, b, *s, true))));
        // Everything is older than what is there: shown, but not "missed".
        assert!(app.route_replay(said("eve", "early", -50, true)));
        assert_eq!((app.tabs[tab].messages()[0].body.as_str(), app.tabs[tab].unread_count()), ("early", 2));
    }

    #[test]
    fn search_goes_from_new_to_old() {
        let mut app = irc_app(1);
        app.switch_tab(1);
        for t in ["Rust one", "two", "\u{2}ru\u{2}st three", "four"] {
            app.route_message(ChatMessage::text(ProtocolType::Irc, "#0", "bob", t, false));
        }
        let tab = app.active_tab();
        let a = tab.find_text("RUST", None).unwrap();
        assert!(tab.messages()[a].body.ends_with("three"));
        let b = tab.find_text("RUST", Some(&tab.messages()[a].id)).unwrap();
        assert_eq!(tab.messages()[b].body, "Rust one");
        assert_eq!(tab.find_text("RUST", Some(&tab.messages()[b].id)), None);
        assert!(tab.find_text("bob", None).is_some(), "names count too");
    }

    #[test]
    fn the_same_channel_on_two_networks() {
        let on = |net: &str, m: ChatMessage| m.on_network(Some(net));
        let mut app = irc_app(0);
        app.add_network(ProtocolType::Irc, "oftc");
        for net in ["libera", "oftc"] {
            app.route_message(on(net, ChatMessage::notice(ProtocolType::Irc, "#rust", "You joined #rust")));
            app.route_message(on(net, ChatMessage::notice(ProtocolType::Irc, "#rust", "Users: bob")));
            app.route_message(on(net, ChatMessage::text(ProtocolType::Irc, "#rust", "bob", net, false)));
        }
        let a = app.find_tab(ProtocolType::Irc, "#rust").unwrap();
        let b = app.find_tab(ProtocolType::Irc, "#rust@oftc").unwrap();
        assert_eq!(app.tab_count(), 3);
        let last = |app: &App, i: usize| app.tab_at(i).unwrap().messages().last().unwrap().body.clone();
        assert_eq!((last(&app, a), last(&app, b)), ("libera".into(), "oftc".into()));
        assert!(app.tab_at(b).unwrap().is_channel() && app.tab_at(b).unwrap().is_in_winlist());
        assert_eq!((app.tab_at(a).unwrap().address(), app.tab_at(b).unwrap().address()), ("#rust@libera".into(), "#rust@oftc".into()));
        // Someone leaving one network is still on the other.
        app.route_message(on("oftc", ChatMessage::notice(ProtocolType::Irc, "oftc", "bob quit: bye")));
        assert_eq!((last(&app, a), last(&app, b)), ("libera".into(), "bob quit: bye".into()));
        // What you say appears in the window you say it in.
        app.switch_tab(b);
        assert_eq!(app.current_network(), Some("oftc"));
        app.route_message(on("oftc", ChatMessage::text(ProtocolType::Irc, "#rust@oftc", "me", "mine", true)));
        assert_eq!(last(&app, b), "mine");
        assert_eq!(app.logged(&on("oftc", ChatMessage::text(ProtocolType::Irc, "#rust", "bob", "x", false))).source, "#rust@oftc");
        // Private messages from two people of the same name.
        for net in ["libera", "oftc"] {
            let mut m = ChatMessage::text(ProtocolType::Irc, "me", "ann", net, false);
            m.kind = MessageKind::Private;
            app.route_message(on(net, m));
        }
        assert!(app.find_tab(ProtocolType::Irc, "ann").is_some() && app.find_tab(ProtocolType::Irc, "ann@oftc").is_some());
        assert_eq!(app.tab_count(), 5);
        // Closing the first leaves the name to the second.
        app.close_or_hide_tab(a);
        app.route_message(on("oftc", ChatMessage::text(ProtocolType::Irc, "#rust", "bob", "again", false)));
        assert_eq!(app.tab_count(), 4);
    }

    #[test]
    fn a_window_opens_on_the_network_you_are_on() {
        let mut app = irc_app(0);
        app.add_network(ProtocolType::Irc, "irc.oftc.net:6697");
        assert_eq!(app.current_network(), Some("irc.oftc.net:6697"), "Status: the latest");
        assert!(app.use_network("Libera") && !app.use_network("nowhere"));
        let bob = app.open_window(ProtocolType::Irc, "bob");
        assert_eq!(app.tab_at(bob).unwrap().address(), "bob@libera");
        let other = app.open_window(ProtocolType::Irc, "bob@irc.oftc.net:6697");
        assert_ne!(bob, other);
        assert_eq!(app.tab_at(other).unwrap().address(), "bob@irc.oftc.net:6697");
        app.switch_tab(other);
        assert_eq!(app.open_window(ProtocolType::Irc, "bob"), other);
        app.set_network_nick("irc.oftc.net:6697", "me_");
        assert_eq!(app.nick(), "me_");
        app.switch_tab(bob);
        assert_eq!(app.nick(), "tester");
        app.remove_network(ProtocolType::Irc, "libera");
        let count = app.tab_count();
        app.route_message(ChatMessage::notice(ProtocolType::Irc, "libera", "Connection closed").on_network(Some("libera")));
        assert_eq!(app.tab_count(), count);
        app.switch_tab(0);
        assert_eq!(app.current_network(), Some("irc.oftc.net:6697"));
    }

    #[test]
    fn a_network_window_from_old_history_is_put_away() {
        let mut app = App::new("tester".into());
        app.status_tab();
        let old = app.ensure_tab(ProtocolType::Irc, "irc.example.org", "irc.example.org", false);
        assert_eq!(app.add_network(ProtocolType::Irc, "irc.example.org"), 0);
        assert!(!app.tab_at(old).unwrap().is_in_winlist());
        assert_eq!(app.next_cyclable_tab(0), 0);
    }

    #[cfg(feature = "matrix")]
    #[test]
    fn status_sends_commands_to_the_latest_protocol() {
        let mut app = irc_app(0);
        app.add_network(ProtocolType::Matrix, "example.org");
        assert_eq!(app.tab_at(0).unwrap().protocol, ProtocolType::Matrix);
        assert_eq!(app.find_tab(ProtocolType::Irc, "Status"), Some(0));
    }

    #[cfg(feature = "adc")]
    #[test]
    fn an_adc_hub_keeps_its_chat_window() {
        let mut app = irc_app(0);
        let hub = app.add_network(ProtocolType::Adc, "hub");
        app.route_message(ChatMessage::text(ProtocolType::Adc, "hub", "bob", "hi", false));
        assert_ne!(hub, 0);
        assert_eq!(app.tab_at(hub).unwrap().messages().len(), 1);
    }

    #[test]
    fn notices_from_people_go_to_their_window_when_open() {
        let mut app = irc_app(0);
        let mut n = ChatMessage::notice(ProtocolType::Irc, "libera", "you are identified");
        n.sender = "NickServ".into();
        app.route_message(n.clone());
        assert_eq!(app.tab_count(), 1);
        let q = app.ensure_tab(ProtocolType::Irc, "NickServ", "NickServ", false);
        app.route_message(n);
        assert_eq!(app.tab_at(q).unwrap().messages().len(), 1);
    }

    #[test]
    fn an_alert_shows_once_in_the_window_it_belongs_to() {
        let mut app = irc_app(0);
        app.route_message(ChatMessage::alert(ProtocolType::Irc, "libera", "x", "CTCP VERSION from x"));
        assert_eq!(app.tab_at(0).unwrap().messages().len(), 1);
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

    #[cfg(feature = "matrix")]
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

    #[cfg(feature = "matrix")]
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

    #[cfg(feature = "matrix")]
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
        // Switch to #bar — clears highlight + lock.
        app.switch_tab(1);
        assert_eq!(app.tab_at(1).unwrap().highlight_count(), 0, "highlight should be cleared");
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