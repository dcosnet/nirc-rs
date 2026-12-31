//! DCTS backend (self-hosted servers running github.com/hackthedev/dcts-shipping).
//!
//! DCTS speaks socket.io v4; nirc-rs uses its WebSocket transport directly
//! (`<server>/socket.io/?EIO=4&transport=websocket`):
//!
//! - Engine.IO frames: `0{…}` open (with `pingInterval`/`pingTimeout`),
//!   `2` ping (answered `3`), `1` close, `4…` a socket.io packet.
//! - socket.io packets (default namespace): `0` connect, `1` disconnect,
//!   `2[event,data]` an event, `2<id>[event,data]` an event that wants an
//!   acknowledgement, `3<id>[reply]` an acknowledgement, `4{…}` connect error.
//!
//! Login: `userLogin {loginName, password}` returns the stored member (id and
//! token), then `userConnected {id, token, …}` opens the session. A new
//! account is created only when the server entry sets `register = "true"`
//! (`userConnected` with `onboarding: true` and the password). The server
//! may demand proof of work at any point (`powChallenge {challenge,
//! difficulty}`): the answer is the first decimal counter whose
//! `sha256(challenge + counter)` starts with `difficulty` zero hex digits,
//! sent as `verifyPow`.
//!
//! The server counts password logins per IP and bans the address for ten
//! minutes after five, without resetting the count on success. The id and
//! token are therefore kept across reconnects, and `/dcts whoami` shows
//! them so they can be stored as `member_id` and `token` in the config.
//!
//! Channels come from `getChannelTree` and become tabs labelled `#name`
//! (`#name@Category` when two categories share a name). New messages arrive
//! as `messageCreate` for every channel; history (`getChatlog`) and room
//! membership (`setRoom`, needed for edit events) are requested only for
//! the server entry's `auto_join` channels, to stay inside the server's
//! per-IP rate limit. Message bodies are HTML on the wire and plain text
//! in nirc-rs.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info};

const PROTO: ProtocolType = ProtocolType::Dcts;
const MAX_BACKOFF: Duration = Duration::from_secs(120);
/// Highest proof-of-work difficulty (zero hex digits) we will grind; the
/// server default is 4. Each step costs sixteen times the work.
const MAX_POW_DIFFICULTY: u32 = 7;
/// Used until the server's open frame says otherwise (socket.io defaults).
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(25);
const DEFAULT_PING_TIMEOUT: Duration = Duration::from_secs(20);

/// Configuration for one DCTS account.
#[derive(Debug, Clone)]
pub struct DctsConfig {
    /// Server URL (`https://chat.example.org`, `http://host:2052`) or
    /// `host:port` (then `tls` picks ws or wss).
    pub address: String,
    pub tls: bool,
    pub login_name: String,
    pub password: Option<String>,
    /// Display name for a new account.
    pub display_name: String,
    /// Create the account when the server does not know `login_name`.
    pub register: bool,
    /// Group whose channel tree is loaded (DCTS's default group is `0`).
    pub group: String,
    /// Stored identity: skips the password login when both are set.
    pub member_id: Option<String>,
    pub token: Option<String>,
    /// Channels to join and load history for (`#name` or channel id).
    pub auto_join: Vec<String>,
    pub tx: mpsc::Sender<ChatMessage>,
}

/// Commands from the dispatcher.
#[derive(Debug)]
pub enum DctsCommand {
    /// Send to a tab label or channel id.
    Msg { channel_id: String, body: String },
    /// `/me`: DCTS has no actions, so this is sent as italic text.
    Emote { channel_id: String, body: String },
    /// Load the latest messages of a channel and join its room.
    History { channel: String },
    ListChannels,
    WhoAmI,
    Quit,
}

// ─── Engine.IO / socket.io framing ────────────────────────────────────

#[derive(Debug, PartialEq)]
enum Frame {
    Open(Value),
    Close,
    Ping,
    Pong,
    Connected,
    Disconnected,
    ConnectError(Value),
    Event { name: String, data: Value, ack: Option<u64> },
    Ack { id: u64, data: Value },
    /// Binary packets, other namespaces, noise.
    Ignored,
}

fn parse_frame(text: &str) -> Frame {
    let mut chars = text.chars();
    match chars.next() {
        Some('0') => Frame::Open(serde_json::from_str(chars.as_str()).unwrap_or(Value::Null)),
        Some('1') => Frame::Close,
        Some('2') => Frame::Ping,
        Some('3') => Frame::Pong,
        Some('4') => parse_packet(chars.as_str()),
        _ => Frame::Ignored,
    }
}

/// A socket.io packet (the part after Engine.IO's `4`).
fn parse_packet(p: &str) -> Frame {
    let Some(kind) = p.chars().next() else { return Frame::Ignored };
    let rest = &p[1..];
    // Packets for another namespace start with "/nsp,".
    if rest.starts_with('/') {
        return Frame::Ignored;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let id = rest[..digits].parse::<u64>().ok();
    let body = &rest[digits..];
    match kind {
        '0' => Frame::Connected,
        '1' => Frame::Disconnected,
        '4' => Frame::ConnectError(serde_json::from_str(body).unwrap_or(Value::Null)),
        '2' => {
            let Ok(Value::Array(mut items)) = serde_json::from_str::<Value>(body) else { return Frame::Ignored };
            if items.is_empty() {
                return Frame::Ignored;
            }
            let Value::String(name) = items.remove(0) else { return Frame::Ignored };
            let data = items.into_iter().next().unwrap_or(Value::Null);
            Frame::Event { name, data, ack: id }
        }
        '3' => {
            let Some(id) = id else { return Frame::Ignored };
            let data = match serde_json::from_str::<Value>(body) {
                Ok(Value::Array(items)) => items.into_iter().next().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            Frame::Ack { id, data }
        }
        _ => Frame::Ignored,
    }
}

/// `42[name,data]` or, with an ack id, `42<id>[name,data]`.
fn encode_event(name: &str, data: &Value, ack: Option<u64>) -> String {
    let id = ack.map(|n| n.to_string()).unwrap_or_default();
    format!("42{id}{}", json!([name, data]))
}

/// The socket.io WebSocket URL for a server address.
fn socket_url(address: &str, tls: bool) -> anyhow::Result<String> {
    let address = address.trim();
    anyhow::ensure!(!address.is_empty(), "no DCTS server address");
    let (scheme, rest) = if let Some(r) = address.strip_prefix("https://") {
        ("wss", r)
    } else if let Some(r) = address.strip_prefix("http://") {
        ("ws", r)
    } else if let Some(r) = address.strip_prefix("wss://") {
        ("wss", r)
    } else if let Some(r) = address.strip_prefix("ws://") {
        ("ws", r)
    } else {
        (if tls { "wss" } else { "ws" }, address)
    };
    let rest = rest.trim_end_matches('/');
    anyhow::ensure!(
        !rest.is_empty() && !rest.starts_with('/') && !rest.contains("://") && !rest.contains(char::is_whitespace),
        "{address:?} is not a server address"
    );
    Ok(format!("{scheme}://{rest}/socket.io/?EIO=4&transport=websocket"))
}

// ─── Proof of work ────────────────────────────────────────────────────

/// The first decimal counter whose `sha256(challenge + counter)` has
/// `difficulty` leading zero hex digits.
fn solve_pow(challenge: &str, difficulty: u32) -> String {
    let full = (difficulty / 2) as usize;
    let half = difficulty % 2 == 1;
    let mut counter: u64 = 0;
    loop {
        let candidate = counter.to_string();
        let digest = Sha256::new().chain_update(challenge.as_bytes()).chain_update(candidate.as_bytes()).finalize();
        if digest[..full].iter().all(|b| *b == 0) && (!half || digest[full] >> 4 == 0) {
            return candidate;
        }
        counter += 1;
    }
}

// ─── HTML ↔ text ──────────────────────────────────────────────────────

/// DCTS message bodies are HTML: drop tags (line breaks and block ends
/// become spaces), decode entities, collapse whitespace.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let Some(gt) = rest[lt..].find('>') else {
            out.push_str(&rest[lt..]);
            rest = "";
            break;
        };
        let tag = rest[lt + 1..lt + gt].trim_start_matches('/').to_ascii_lowercase();
        let name: String = tag.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if matches!(name.as_str(), "br" | "p" | "div" | "li" | "tr" | "blockquote" | "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
            out.push(' ');
        }
        rest = &rest[lt + gt + 1..];
    }
    out.push_str(rest);
    decode_entities(&out).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let decoded = after.find(';').filter(|semi| *semi <= 10).and_then(|semi| {
            let entity = &after[..semi];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => {
                    let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        entity.strip_prefix('#').and_then(|d| d.parse::<u32>().ok())
                    };
                    code.and_then(char::from_u32)
                }
            };
            ch.map(|c| (c, semi))
        });
        match decoded {
            Some((c, semi)) => {
                out.push(c);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Plain text → HTML text content.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

// ─── Directory: channels and tab labels ───────────────────────────────

/// Ids and numbers arrive as either JSON strings or numbers.
fn id_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct Channel {
    name: String,
    group: String,
    category: String,
    category_name: String,
}

#[derive(Debug, Default)]
struct Directory {
    self_id: String,
    channels: HashMap<String, Channel>,
    labels: HashMap<String, String>,
}

impl Directory {
    /// Read a `getChannelTree` reply's `data`: groups → categories →
    /// `channel` (text channels only).
    fn ingest_tree(&mut self, data: &Value) {
        let empty = Map::new();
        let obj = |v: Option<&Value>| v.and_then(Value::as_object).unwrap_or(&empty).clone();
        for (gid, group) in obj(data.get("groups")) {
            for (cid, category) in obj(group.get("categories")) {
                let category_name = category.pointer("/info/name").and_then(Value::as_str).unwrap_or(&cid).to_owned();
                for (key, ch) in obj(category.get("channel")) {
                    let kind = ch.get("type").and_then(Value::as_str).unwrap_or("text");
                    if kind != "text" {
                        continue;
                    }
                    let id = id_str(ch.get("id")).unwrap_or(key);
                    let name = ch.get("name").and_then(Value::as_str).unwrap_or(&id).to_owned();
                    let group = id_str(ch.get("group")).unwrap_or_else(|| gid.clone());
                    self.channels.insert(id, Channel { name, group, category: cid.clone(), category_name: category_name.clone() });
                }
            }
        }
        self.relabel();
    }

    fn label(&self, id: &str) -> String {
        let Some(c) = self.channels.get(id) else { return id.to_owned() };
        let clashes = self.channels.values().filter(|o| o.name == c.name).count() > 1;
        if clashes { format!("#{}@{}", c.name, c.category_name) } else { format!("#{}", c.name) }
    }

    fn relabel(&mut self) {
        self.labels = self.channels.keys().map(|id| (self.label(id), id.clone())).collect();
    }

    /// A tab label, `#name`/`name` (when unique) or a raw id → channel id.
    fn resolve(&self, target: &str) -> Option<String> {
        if let Some(id) = self.labels.get(target) {
            return Some(id.clone());
        }
        if self.channels.contains_key(target) {
            return Some(target.to_owned());
        }
        let bare = target.trim_start_matches('#');
        let mut named = self.channels.iter().filter(|(_, c)| c.name == bare);
        match (named.next(), named.next()) {
            (Some((id, _)), None) => Some(id.clone()),
            _ => None,
        }
    }

    /// A `messageCreate` payload or chat-log entry → a chat line. `None` for
    /// live copies of our own messages (they are echoed locally) and for
    /// messages without text.
    fn chat_message(&self, m: &Value, from_history: bool) -> Option<ChatMessage> {
        let channel = id_str(m.get("channel")).or_else(|| id_str(m.get("room")))?;
        let author = m.get("author");
        let author_id = id_str(author.and_then(|a| a.get("id"))).unwrap_or_default();
        let own = !self.self_id.is_empty() && author_id == self.self_id;
        if own && !from_history {
            return None;
        }
        let body = html_to_text(m.get("message").and_then(Value::as_str).unwrap_or(""));
        if body.is_empty() {
            return None;
        }
        let sender = author
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| if author_id.is_empty() { "server".to_owned() } else { author_id.clone() });
        let remote = m.get("timestamp").and_then(Value::as_i64).and_then(chrono::DateTime::from_timestamp_millis);
        Some(ChatMessage {
            id: id_str(m.get("messageId")).unwrap_or_else(ChatMessage::new_id),
            protocol: PROTO,
            kind: MessageKind::Text,
            source: self.label(&channel),
            sender,
            body,
            timestamp: remote.unwrap_or_else(chrono::Utc::now),
            is_own: own,
            remote_ts: from_history && remote.is_some(), network: None, replay: false,
        })
    }
}

// ─── Session ──────────────────────────────────────────────────────────

/// Identity kept across reconnects so the password login runs once.
#[derive(Debug, Default, Clone)]
struct Identity {
    id: Option<String>,
    token: Option<String>,
}

/// What an acknowledgement answers.
#[derive(Debug)]
enum Pending {
    Login,
    Register,
    Connect,
    Tree,
    History(String),
    Send(String),
    Pow,
}

enum End {
    Quit,
    /// The server refused us: reconnecting would not help.
    Refused(String),
    Lost(String),
}

/// A fresh 12-digit member id (DCTS ids are 12 characters).
fn new_member_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let mut id = rng.gen_range(1..=9u8).to_string();
    for _ in 0..11 {
        id.push(char::from(b'0' + rng.gen_range(0..=9u8)));
    }
    id
}

/// The `error` field of a reply, when it is a non-empty string.
fn reply_error(reply: &Value) -> Option<String> {
    reply.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()).map(|e| {
        match reply.get("msg").and_then(Value::as_str).filter(|m| !m.is_empty() && *m != e) {
            Some(msg) => format!("{e}: {}", html_to_text(msg)),
            None => e.to_owned(),
        }
    })
}

struct Conn<'a> {
    config: &'a DctsConfig,
    ident: &'a mut Identity,
    dir: Directory,
    sink: futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        WsMessage,
    >,
    next_ack: u64,
    pending: HashMap<u64, Pending>,
}

impl Conn<'_> {
    async fn emit(&mut self, name: &str, data: Value, pending: Option<Pending>) -> anyhow::Result<()> {
        let ack = pending.map(|p| {
            self.next_ack += 1;
            self.pending.insert(self.next_ack, p);
            self.next_ack
        });
        self.sink.send(WsMessage::Text(encode_event(name, &data, ack))).await?;
        Ok(())
    }

    fn id(&self) -> String {
        self.ident.id.clone().unwrap_or_default()
    }

    fn token(&self) -> String {
        self.ident.token.clone().unwrap_or_default()
    }

    async fn notice(&self, text: &str) {
        let _ = self.config.tx.send(ChatMessage::notice(PROTO, "Status", text)).await;
    }

    async fn error(&self, text: &str) {
        let _ = self.config.tx.send(ChatMessage::error(PROTO, "Status", text)).await;
    }

    /// After the socket.io connect: log in with the stored identity or the password.
    async fn start_login(&mut self) -> anyhow::Result<Option<End>> {
        if self.ident.id.is_some() && self.ident.token.is_some() {
            self.send_user_connected().await?;
            return Ok(None);
        }
        let Some(password) = self.config.password.clone() else {
            return Ok(Some(End::Refused("set password (or member_id and token) for this DCTS server".into())));
        };
        self.emit("userLogin", json!({"loginName": self.config.login_name, "password": password}), Some(Pending::Login)).await?;
        Ok(None)
    }

    async fn send_user_connected(&mut self) -> anyhow::Result<()> {
        let data = json!({
            "id": self.id(),
            "token": self.token(),
            "loginName": self.config.login_name,
            "name": self.config.display_name,
        });
        self.emit("userConnected", data, Some(Pending::Connect)).await
    }

    async fn register(&mut self) -> anyhow::Result<()> {
        let id = new_member_id();
        self.ident.id = Some(id.clone());
        self.ident.token = None;
        let data = json!({
            "id": id,
            "loginName": self.config.login_name,
            "password": self.config.password.clone().unwrap_or_default(),
            "name": self.config.display_name,
            "status": "",
            "aboutme": "",
            "icon": "",
            "banner": "",
            "onboarding": true,
        });
        self.emit("userConnected", data, Some(Pending::Register)).await
    }

    async fn handle_ack(&mut self, pending: Pending, reply: Value) -> anyhow::Result<Option<End>> {
        match pending {
            Pending::Login => {
                if let Some(err) = reply_error(&reply) {
                    if err.starts_with("Account not found") && self.config.register {
                        self.notice(&format!("Creating account {} on this server", self.config.login_name)).await;
                        self.register().await?;
                        return Ok(None);
                    }
                    return Ok(Some(End::Refused(err)));
                }
                let member = reply.get("member").cloned().unwrap_or(Value::Null);
                self.ident.id = id_str(member.get("id"));
                self.ident.token = id_str(member.get("token"));
                if self.ident.id.is_none() || self.ident.token.is_none() {
                    return Ok(Some(End::Refused(
                        "the login reply carried no member id and token; set member_id and token for this server".into(),
                    )));
                }
                self.send_user_connected().await?;
            }
            Pending::Register | Pending::Connect => {
                if reply.get("keyAuth").and_then(Value::as_bool) == Some(true) {
                    return Ok(Some(End::Refused("the server asks for public-key login, which nirc-rs does not do".into())));
                }
                if let Some(err) = reply_error(&reply) {
                    let hint = if err.starts_with("Onboarding not completed") {
                        format!("{err} (set register = \"true\" to create the account)")
                    } else {
                        err
                    };
                    return Ok(Some(End::Refused(hint)));
                }
                if let Some(token) = id_str(reply.get("token")) {
                    self.ident.token = Some(token);
                }
                if let Some(id) = id_str(reply.get("id")) {
                    self.ident.id = Some(id);
                }
                self.dir.self_id = self.id();
                if matches!(pending, Pending::Register) {
                    self.notice("Account created. /dcts whoami shows the member id and token to keep in the config.").await;
                }
                let data = json!({"id": self.id(), "token": self.token(), "group": self.config.group});
                self.emit("getChannelTree", data, Some(Pending::Tree)).await?;
            }
            Pending::Tree => {
                if let Some(err) = reply_error(&reply) {
                    self.error(&format!("channel list: {err}")).await;
                    return Ok(None);
                }
                self.dir.ingest_tree(reply.get("data").unwrap_or(&Value::Null));
                let host = self.config.address.clone();
                self.notice(&format!("Connected to DCTS {host}: {} text channel(s)", self.dir.channels.len())).await;
                for target in self.config.auto_join.clone() {
                    match self.dir.resolve(&target) {
                        Some(id) => self.open_channel(&id).await?,
                        None => self.error(&format!("auto_join: no DCTS channel called {target}")).await,
                    }
                }
            }
            Pending::History(channel) => {
                if let Some(err) = reply_error(&reply) {
                    self.error(&format!("{}: {err}", self.dir.label(&channel))).await;
                    return Ok(None);
                }
                let mut lines: Vec<ChatMessage> = reply
                    .get("data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|m| self.dir.chat_message(m, true))
                    .collect();
                lines.sort_by_key(|m| m.timestamp);
                for line in lines {
                    let _ = self.config.tx.send(line).await;
                }
            }
            Pending::Send(label) => {
                if let Some(err) = reply_error(&reply) {
                    let wait = reply.get("slowmode").and_then(Value::as_u64).map(|ms| format!(" (wait {}s)", ms.div_ceil(1000)));
                    self.error(&format!("{label}: not sent: {err}{}", wait.unwrap_or_default())).await;
                }
            }
            Pending::Pow => {
                if reply.get("type").and_then(Value::as_str) == Some("error") {
                    return Ok(Some(End::Refused(reply_error(&reply).unwrap_or_else(|| "proof of work rejected".into()))));
                }
            }
        }
        Ok(None)
    }

    /// Join a channel's room and load its latest messages.
    async fn open_channel(&mut self, id: &str) -> anyhow::Result<()> {
        let (member, token) = (self.id(), self.token());
        self.emit("setRoom", json!({"id": member, "token": token, "room": id}), None).await?;
        self.emit("getChatlog", json!({"id": member, "token": token, "channelId": id, "index": -1}), Some(Pending::History(id.to_owned())))
            .await
    }

    async fn handle_event(&mut self, name: &str, data: Value) -> anyhow::Result<Option<End>> {
        match name {
            "messageCreate" => {
                if let Some(msg) = self.dir.chat_message(&data, false) {
                    let _ = self.config.tx.send(msg).await;
                }
            }
            "messageEdited" => {
                if let Some(mut msg) = self.dir.chat_message(&data, false) {
                    msg.kind = MessageKind::Notice;
                    msg.body = format!("(edited) {}: {}", msg.sender, msg.body);
                    let _ = self.config.tx.send(msg).await;
                }
            }
            "powChallenge" => {
                let challenge = data.get("challenge").and_then(Value::as_str).unwrap_or("").to_owned();
                let difficulty = data.get("difficulty").and_then(Value::as_u64).unwrap_or(4) as u32;
                if challenge.is_empty() {
                    return Ok(Some(End::Refused("empty proof-of-work challenge".into())));
                }
                if difficulty > MAX_POW_DIFFICULTY {
                    return Ok(Some(End::Refused(format!("proof-of-work difficulty {difficulty} is above {MAX_POW_DIFFICULTY}"))));
                }
                let c = challenge.clone();
                let solution = tokio::task::spawn_blocking(move || solve_pow(&c, difficulty)).await?;
                debug!(difficulty, "DCTS proof of work solved");
                self.emit("verifyPow", json!({"challenge": challenge, "solution": solution}), Some(Pending::Pow)).await?;
            }
            "powAccepted" => debug!("DCTS proof of work accepted"),
            "modalMessage" => {
                let text = data
                    .get("msg")
                    .or_else(|| data.get("text"))
                    .and_then(Value::as_str)
                    .map(html_to_text)
                    .unwrap_or_else(|| data.to_string());
                self.notice(&text).await;
            }
            "doAccountOnboarding" if !self.config.register => {
                return Ok(Some(End::Refused(format!(
                    "{} has no account on this server; set register = \"true\" to create it",
                    self.config.login_name
                ))));
            }
            other => debug!(event = other, "DCTS event not shown"),
        }
        Ok(None)
    }

    async fn run_command(&mut self, cmd: DctsCommand) -> anyhow::Result<()> {
        match cmd {
            DctsCommand::Msg { channel_id, body } => self.send(&channel_id, &html_escape(&body)).await?,
            DctsCommand::Emote { channel_id, body } => self.send(&channel_id, &format!("<i>{}</i>", html_escape(&body))).await?,
            DctsCommand::History { channel } => match self.dir.resolve(&channel) {
                Some(id) => self.open_channel(&id).await?,
                None => self.error(&format!("no DCTS channel called {channel}")).await,
            },
            DctsCommand::ListChannels => {
                let mut lines: Vec<String> = self
                    .dir
                    .channels
                    .iter()
                    .map(|(id, c)| format!("  {} ({}, id {id})", self.dir.label(id), c.category_name))
                    .collect();
                lines.sort();
                self.notice(&format!("DCTS channels ({}):\n{}", lines.len(), lines.join("\n"))).await;
            }
            DctsCommand::WhoAmI => {
                self.notice(&format!(
                    "DCTS {} as {}: member_id = \"{}\", token = \"{}\" (store both in [servers.extra] to skip password logins)",
                    self.config.address,
                    self.config.login_name,
                    self.id(),
                    self.token()
                ))
                .await;
            }
            DctsCommand::Quit => {}
        }
        Ok(())
    }

    async fn send(&mut self, target: &str, html: &str) -> anyhow::Result<()> {
        let Some(id) = self.dir.resolve(target) else {
            self.error(&format!("no DCTS channel called {target}")).await;
            return Ok(());
        };
        let Some(c) = self.dir.channels.get(&id).cloned() else { return Ok(()) };
        let data = json!({
            "token": self.token(),
            "author": {"id": self.id()},
            "message": html,
            "group": c.group,
            "category": c.category,
            "channel": id,
        });
        let label = self.dir.label(&id);
        self.emit("messageSend", data, Some(Pending::Send(label))).await
    }
}

/// Run the DCTS client until `/quit` or until the server refuses the
/// login, reconnecting with backoff when the connection drops.
pub async fn run_dcts(config: DctsConfig, mut cmd_rx: mpsc::Receiver<DctsCommand>) -> anyhow::Result<()> {
    let url = socket_url(&config.address, config.tls)?;
    let mut ident = Identity { id: config.member_id.clone(), token: config.token.clone() };
    let mut backoff = Duration::from_secs(5);
    loop {
        let why = match connect_once(&config, &url, &mut ident, &mut cmd_rx).await {
            Ok(End::Quit) => return Ok(()),
            Ok(End::Refused(why)) => anyhow::bail!("DCTS refused the login: {why}"),
            Ok(End::Lost(why)) => why,
            Err(e) => e.to_string(),
        };
        let _ = config
            .tx
            .send(ChatMessage::notice(PROTO, "Status", &format!("Connection lost ({why}); reconnecting in {}s", backoff.as_secs())))
            .await;
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn connect_once(
    config: &DctsConfig,
    url: &str,
    ident: &mut Identity,
    cmd_rx: &mut mpsc::Receiver<DctsCommand>,
) -> anyhow::Result<End> {
    info!(%url, "Connecting to DCTS");
    let (socket, _) = tokio_tungstenite::connect_async(url).await?;
    let (sink, mut stream) = socket.split();
    let mut conn = Conn { config, ident, dir: Directory::default(), sink, next_ack: 0, pending: HashMap::new() };

    let mut ping_interval = DEFAULT_PING_INTERVAL;
    let mut ping_timeout = DEFAULT_PING_TIMEOUT;
    let mut last_ping = Instant::now();
    let mut watchdog = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(WsMessage::Text(t))) => t,
                    Some(Ok(WsMessage::Close(_))) | None => return Ok(End::Lost("socket closed".into())),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Ok(End::Lost(e.to_string())),
                };
                let end = match parse_frame(&text) {
                    Frame::Open(open) => {
                        let ms = |k: &str| open.get(k).and_then(Value::as_u64).map(Duration::from_millis);
                        ping_interval = ms("pingInterval").unwrap_or(ping_interval);
                        ping_timeout = ms("pingTimeout").unwrap_or(ping_timeout);
                        last_ping = Instant::now();
                        conn.sink.send(WsMessage::Text("40".into())).await?;
                        None
                    }
                    Frame::Ping => {
                        last_ping = Instant::now();
                        conn.sink.send(WsMessage::Text("3".into())).await?;
                        None
                    }
                    Frame::Connected => conn.start_login().await?,
                    Frame::ConnectError(e) => Some(End::Refused(
                        e.get("message").and_then(Value::as_str).unwrap_or("connection refused").to_owned(),
                    )),
                    Frame::Disconnected => Some(End::Lost("the server closed the session".into())),
                    Frame::Close => Some(End::Lost("the server closed the connection".into())),
                    Frame::Event { name, data, .. } => conn.handle_event(&name, data).await?,
                    Frame::Ack { id, data } => match conn.pending.remove(&id) {
                        Some(p) => conn.handle_ack(p, data).await?,
                        None => None,
                    },
                    Frame::Pong | Frame::Ignored => None,
                };
                if let Some(end) = end {
                    let _ = conn.sink.close().await;
                    return Ok(end);
                }
            }
            _ = watchdog.tick() => {
                if last_ping.elapsed() > ping_interval + ping_timeout {
                    return Ok(End::Lost("no ping from the server".into()));
                }
            }
            cmd = cmd_rx.recv() => match cmd {
                None | Some(DctsCommand::Quit) => {
                    let _ = conn.sink.send(WsMessage::Text("41".into())).await;
                    let _ = conn.sink.close().await;
                    return Ok(End::Quit);
                }
                Some(cmd) => conn.run_command(cmd).await?,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_parse() {
        assert!(matches!(parse_frame(r#"0{"sid":"a","pingInterval":25000,"pingTimeout":60000}"#), Frame::Open(v) if v["pingInterval"] == 25000));
        assert_eq!(parse_frame("2"), Frame::Ping);
        assert_eq!(parse_frame(r#"40{"sid":"x"}"#), Frame::Connected);
        assert_eq!(
            parse_frame(r#"42["messageCreate",{"message":"hi"}]"#),
            Frame::Event { name: "messageCreate".into(), data: json!({"message": "hi"}), ack: None }
        );
        assert_eq!(
            parse_frame(r#"4217["ask",1]"#),
            Frame::Event { name: "ask".into(), data: json!(1), ack: Some(17) }
        );
        assert_eq!(parse_frame(r#"433[{"error":null}]"#), Frame::Ack { id: 3, data: json!({"error": null}) });
        assert!(matches!(parse_frame(r#"44{"message":"nope"}"#), Frame::ConnectError(v) if v["message"] == "nope"));
        assert_eq!(parse_frame(r#"42/admin,["x",1]"#), Frame::Ignored);
        assert_eq!(parse_frame("451-[\"bin\",{}]"), Frame::Ignored);
        assert_eq!(parse_frame(""), Frame::Ignored);
    }

    #[test]
    fn events_encode() {
        assert_eq!(encode_event("setRoom", &json!({"room": "5"}), None), r#"42["setRoom",{"room":"5"}]"#);
        assert_eq!(encode_event("getChatlog", &json!(1), Some(9)), r#"429["getChatlog",1]"#);
        // What we encode, we parse back.
        let wire = encode_event("messageSend", &json!({"message": "a&b"}), Some(12));
        assert_eq!(parse_frame(&wire), Frame::Event { name: "messageSend".into(), data: json!({"message": "a&b"}), ack: Some(12) });
    }

    #[test]
    fn socket_urls() {
        let tail = "/socket.io/?EIO=4&transport=websocket";
        assert_eq!(socket_url("https://chat.example.org/", false).unwrap(), format!("wss://chat.example.org{tail}"));
        assert_eq!(socket_url("http://10.0.0.5:2052", true).unwrap(), format!("ws://10.0.0.5:2052{tail}"));
        assert_eq!(socket_url("chat.example.org:2052", true).unwrap(), format!("wss://chat.example.org:2052{tail}"));
        assert_eq!(socket_url("chat.example.org", false).unwrap(), format!("ws://chat.example.org{tail}"));
        assert!(socket_url("", false).is_err());
        assert!(socket_url("https://", false).is_err());
        assert!(socket_url("ftp://host", false).is_err());
        assert_eq!(socket_url("https://example.org/chat/", false).unwrap(), format!("wss://example.org/chat{tail}"));
    }

    #[test]
    fn proof_of_work_meets_the_difficulty() {
        for difficulty in 1..=4 {
            let solution = solve_pow("abc123", difficulty);
            let hex: String = Sha256::digest(format!("abc123{solution}")).iter().map(|b| format!("{b:02x}")).collect();
            assert!(hex.starts_with(&"0".repeat(difficulty as usize)), "{difficulty}: {hex}");
        }
        // The first solution, not just any solution.
        let s: u64 = solve_pow("x", 2).parse().unwrap();
        for n in 0..s {
            let hex: String = Sha256::digest(format!("x{n}")).iter().map(|b| format!("{b:02x}")).collect();
            assert!(!hex.starts_with("00"));
        }
    }

    #[test]
    fn html_round_trip() {
        assert_eq!(html_to_text("hello <b>world</b><br>next&nbsp;line &amp; &lt;tag&gt; &#39;q&#x27;"), "hello world next line & <tag> 'q'");
        assert_eq!(html_to_text("<p>a</p><p>b</p>"), "a b");
        assert_eq!(html_to_text("5 < 6 &bogus; & done"), "5 < 6 &bogus; & done");
        assert_eq!(html_escape(r#"<script>&"'"#), "&lt;script&gt;&amp;&quot;&#39;");
        assert_eq!(html_to_text(&html_escape("a < b && c")), "a < b && c");
    }

    fn tree() -> Value {
        json!({
            "groups": {"0": {"info": {"name": "Home"}, "categories": {
                "1": {"info": {"name": "Talk"}, "channel": {
                    "10": {"id": 10, "name": "general", "type": "text", "group": "0"},
                    "11": {"id": 11, "name": "lobby", "type": "voice"},
                    "12": {"id": 12, "name": "random", "type": "text"}
                }},
                "2": {"info": {"name": "Dev"}, "channel": {
                    "20": {"id": 20, "name": "general", "type": "text"}
                }}
            }}}
        })
    }

    fn dir() -> Directory {
        let mut d = Directory { self_id: "111111111111".into(), ..Default::default() };
        d.ingest_tree(&tree());
        d
    }

    #[test]
    fn channel_tree_labels() {
        let d = dir();
        assert_eq!(d.channels.len(), 3, "voice channels are not tabs");
        assert_eq!(d.label("12"), "#random");
        assert_eq!(d.label("10"), "#general@Talk");
        assert_eq!(d.label("20"), "#general@Dev");
        assert_eq!(d.resolve("#general@Dev").as_deref(), Some("20"));
        assert_eq!(d.resolve("random").as_deref(), Some("12"));
        assert_eq!(d.resolve("12").as_deref(), Some("12"));
        assert!(d.resolve("#general").is_none(), "ambiguous names do not resolve");
        let c = &d.channels["10"];
        assert_eq!((c.group.as_str(), c.category.as_str()), ("0", "1"));
    }

    #[test]
    fn messages_become_chat_lines() {
        let d = dir();
        let live = json!({"message": "<p>hi &amp; bye</p>", "timestamp": 1766620800000i64, "messageId": "m1",
            "room": "12", "channel": 12, "author": {"id": "222222222222", "name": "bob"}});
        let m = d.chat_message(&live, false).unwrap();
        assert_eq!((m.source.as_str(), m.sender.as_str(), m.body.as_str(), m.id.as_str()), ("#random", "bob", "hi & bye", "m1"));
        assert!(!m.remote_ts && !m.is_own);

        let own = json!({"message": "mine", "channel": "12", "author": {"id": "111111111111", "name": "me"}, "timestamp": 1766620800000i64});
        assert!(d.chat_message(&own, false).is_none(), "live echoes of our own lines are dropped");
        let hist = d.chat_message(&own, true).unwrap();
        assert!(hist.is_own && hist.remote_ts);
        assert_eq!(hist.timestamp.timestamp_millis(), 1766620800000);

        assert!(d.chat_message(&json!({"message": "<br>", "channel": "12", "author": {"id": "2"}}), false).is_none());
        let system = d.chat_message(&json!({"message": "joined", "room": "12"}), false).unwrap();
        assert_eq!(system.sender, "server");
    }

    #[test]
    fn reply_errors() {
        assert_eq!(reply_error(&json!({"error": null})), None);
        assert_eq!(reply_error(&json!({"error": "denied"})).as_deref(), Some("denied"));
        assert_eq!(
            reply_error(&json!({"error": "Invalid login", "msg": "Wrong <b>token</b>"})).as_deref(),
            Some("Invalid login: Wrong token")
        );
    }

    /// Against a running server: `NIRC_DCTS_TEST_URL=http://127.0.0.1:2052
    /// NIRC_DCTS_TEST_LOGIN=alice NIRC_DCTS_TEST_PASSWORD=… NIRC_DCTS_TEST_CHANNEL=#random
    /// cargo test dcts::tests::live_server -- --ignored`. Logs in (solving
    /// proof of work when asked), loads the channel's history, sends one
    /// message and waits for the server to accept it.
    #[tokio::test]
    #[ignore = "needs a DCTS server (NIRC_DCTS_TEST_URL)"]
    async fn live_server() {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let Some(address) = env("NIRC_DCTS_TEST_URL") else { return };
        let channel = env("NIRC_DCTS_TEST_CHANNEL").unwrap_or_else(|| "#general".into());
        let (tx, mut rx) = mpsc::channel(256);
        let config = DctsConfig {
            address,
            tls: false,
            login_name: env("NIRC_DCTS_TEST_LOGIN").unwrap_or_else(|| "nirc-test".into()),
            password: env("NIRC_DCTS_TEST_PASSWORD"),
            display_name: env("NIRC_DCTS_TEST_LOGIN").unwrap_or_else(|| "nirc-test".into()),
            register: env("NIRC_DCTS_TEST_REGISTER").is_some(),
            group: "0".into(),
            member_id: None,
            token: None,
            auto_join: vec![channel.clone()],
            tx,
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let client = tokio::spawn(run_dcts(config, cmd_rx));
        let mut seen = Vec::new();
        let mut wait_for = async |what: &str, pred: &dyn Fn(&ChatMessage) -> bool, seen: &mut Vec<String>| {
            let deadline = tokio::time::sleep(Duration::from_secs(20));
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    m = rx.recv() => {
                        let m = m.unwrap_or_else(|| panic!("client stopped before {what}; saw {seen:?}"));
                        seen.push(format!("[{}] {}: {}", m.source, m.sender, m.body));
                        assert!(!matches!(m.kind, MessageKind::Error), "error before {what}: {seen:?}");
                        if pred(&m) { return m; }
                    }
                    _ = &mut deadline => panic!("timed out waiting for {what}; saw {seen:?}"),
                }
            }
        };
        wait_for("the connect notice", &|m| m.body.starts_with("Connected to DCTS"), &mut seen).await;
        let label = channel.clone();
        let history = wait_for("history", &|m| m.remote_ts && m.source == label, &mut seen).await;
        assert!(!history.body.is_empty());
        let marker = format!("nirc-rs test <{}> & done", std::process::id());
        cmd_tx.send(DctsCommand::Msg { channel_id: channel.clone(), body: marker.clone() }).await.unwrap();
        if let Some(reply) = env("NIRC_DCTS_TEST_EXPECT_REPLY") {
            let want = format!("{reply}{marker}");
            wait_for("the reply", &|m| m.body == want, &mut seen).await;
        }
        cmd_tx.send(DctsCommand::WhoAmI).await.unwrap();
        wait_for("whoami", &|m| m.body.contains("member_id = \"") && !m.body.contains("member_id = \"\""), &mut seen).await;
        cmd_tx.send(DctsCommand::Quit).await.unwrap();
        client.await.unwrap().unwrap();
        eprintln!("{}", seen.join("\n"));
    }

    #[test]
    fn member_ids_are_twelve_digits() {
        for _ in 0..50 {
            let id = new_member_id();
            assert_eq!(id.len(), 12);
            assert!(id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0'));
        }
    }
}
