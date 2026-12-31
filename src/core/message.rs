//! Normalised chat message — protocol-agnostic representation.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    Text,
    Action,
    Notice,
    Private,
    FileTransfer { filename: String, size_bytes: u64, source: String },
    Error,
    /// High-visibility security/probe alert (CTCP VERSION scan, whois
    /// notification, etc.). Routed to the **active tab** regardless of
    /// source so the user always sees it where they're looking, plus
    /// logged to the network/server tab for reference. Rendered bold +
    /// high-contrast in the chat view.
    Alert,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub protocol: crate::core::protocol::ProtocolType,
    pub kind: MessageKind,
    pub source: String,
    pub sender: String,
    pub body: String,
    pub timestamp: DateTime<Utc>,
    pub is_own: bool,
    /// `true` if the timestamp was provided by the remote server (e.g. IRCv3
    /// `server-time`, Matrix `origin_server_ts`) rather than the local clock.
    /// The TUI uses this to render the timestamp in a distinct style so the
    /// user can see which messages have server-confirmed times.
    #[serde(default)]
    pub remote_ts: bool,
    /// The IRC network it belongs to. Names such as `#rust` exist on many.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Sent again by the server from its history, not said just now.
    #[serde(skip)]
    pub replay: bool,
}

impl ChatMessage {
    pub fn new_id() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        format!("{nanos:x}")
    }

    pub fn text(protocol: crate::core::protocol::ProtocolType, source: &str, sender: &str, body: &str, is_own: bool) -> Self {
        Self { id: Self::new_id(), protocol, kind: MessageKind::Text, source: source.to_owned(), sender: sender.to_owned(), body: body.to_owned(), timestamp: Utc::now(), is_own, remote_ts: false, network: None, replay: false }
    }

    pub fn action(protocol: crate::core::protocol::ProtocolType, source: &str, sender: &str, body: &str, is_own: bool) -> Self {
        Self { id: Self::new_id(), protocol, kind: MessageKind::Action, source: source.to_owned(), sender: sender.to_owned(), body: body.to_owned(), timestamp: Utc::now(), is_own, remote_ts: false, network: None, replay: false }
    }

    pub fn notice(protocol: crate::core::protocol::ProtocolType, source: &str, body: &str) -> Self {
        Self { id: Self::new_id(), protocol, kind: MessageKind::Notice, source: source.to_owned(), sender: String::new(), body: body.to_owned(), timestamp: Utc::now(), is_own: false, remote_ts: false, network: None, replay: false }
    }

    pub fn error(protocol: crate::core::protocol::ProtocolType, source: &str, body: &str) -> Self {
        Self { id: Self::new_id(), protocol, kind: MessageKind::Error, source: source.to_owned(), sender: String::new(), body: body.to_owned(), timestamp: Utc::now(), is_own: false, remote_ts: false, network: None, replay: false }
    }

    /// High-visibility security/probe alert. Routed to the active tab by
    /// `App::route_message` so the user always sees it where they're
    /// looking. Rendered bold + high-contrast in the chat view.
    pub fn alert(protocol: crate::core::protocol::ProtocolType, source: &str, sender: &str, body: &str) -> Self {
        Self { id: Self::new_id(), protocol, kind: MessageKind::Alert, source: source.to_owned(), sender: sender.to_owned(), body: body.to_owned(), timestamp: Utc::now(), is_own: false, remote_ts: false, network: None, replay: false }
    }

    /// Say which IRC network the message belongs to.
    pub fn on_network(mut self, network: Option<&str>) -> Self {
        self.network = network.map(str::to_owned);
        self
    }

    /// Override the timestamp (used by IRCv3 server-time, Matrix event
    /// origin_server_ts, etc.). Returns `self` for chaining.
    pub fn with_timestamp(mut self, ts: DateTime<Utc>) -> Self {
        self.timestamp = ts;
        self
    }

    /// Conditionally mark the message as having a remote timestamp.
    pub fn with_remote_ts_if(mut self, flag: bool) -> Self {
        self.remote_ts = flag;
        self
    }
}