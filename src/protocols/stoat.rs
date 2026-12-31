//! Stoat backend (stoat.chat, formerly Revolt; self-hosted instances too).
//!
//! - `GET <api_base>/` names the events WebSocket (`ws`).
//! - The socket (`?version=1&format=json`) is authenticated with
//!   `{"type":"Authenticate","token":…}`; the server answers `Authenticated`
//!   and then `Ready` with the users, servers and channels we can see.
//! - `{"type":"Ping","data":n}` every [`PING_EVERY`]; a missing `Pong` means
//!   the link is dead and the client reconnects.
//! - REST calls carry `X-Bot-Token` (bot accounts) or `X-Session-Token`
//!   (user sessions).
//!
//! Each channel becomes a tab labelled `#name` (`#name@server` when two
//! servers share a channel name); direct messages use the other user's name.
//! Labels map back to channel ids when sending.
//!
//! API reference: <https://developers.stoat.chat>.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info};

/// Public instance used when a server entry sets no `api_base`.
pub const DEFAULT_API_BASE: &str = "https://api.stoat.chat";
const PING_EVERY: Duration = Duration::from_secs(20);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const PROTO: ProtocolType = ProtocolType::Stoat;

/// Configuration for one Stoat account.
#[derive(Debug, Clone)]
pub struct StoatConfig {
    /// REST base, e.g. `https://api.stoat.chat`.
    pub api_base: String,
    /// Bot token or session token.
    pub token: String,
    /// True for a bot token (`X-Bot-Token`), false for a session token.
    pub bot: bool,
    pub tx: mpsc::Sender<ChatMessage>,
}

/// Commands from the dispatcher.
#[derive(Debug)]
pub enum StoatCommand {
    /// Send to a tab label or channel id.
    Msg { channel_id: String, body: String },
    /// `/me`: Stoat has no actions, so this is sent as italic text.
    Emote { channel_id: String, body: String },
    /// Join a server by invite code (user sessions only; bots are added by
    /// a server owner).
    JoinGuild { invite_code: String },
    /// Leave a server (id or name).
    LeaveGuild { server_id: String },
    /// List a server's members (id or name).
    Members { server_id: String },
    ListServers,
    Quit,
}

// ─── Directory: servers, channels, users and tab labels ───────────────

#[derive(Debug, Clone)]
struct Channel {
    name: String,
    server: Option<String>,
    private: bool,
}

#[derive(Debug, Default)]
struct Directory {
    self_id: String,
    servers: HashMap<String, String>,
    channels: HashMap<String, Channel>,
    users: HashMap<String, String>,
    /// tab label → channel id, rebuilt by [`Directory::relabel`].
    labels: HashMap<String, String>,
}

fn id_of(v: &Value) -> Option<&str> {
    v.get("_id").and_then(Value::as_str)
}

impl Directory {
    fn add_user(&mut self, u: &Value) {
        if let Some(id) = id_of(u) {
            let name = u.get("display_name").and_then(Value::as_str)
                .or_else(|| u.get("username").and_then(Value::as_str))
                .unwrap_or(id);
            self.users.insert(id.to_owned(), name.to_owned());
        }
    }

    fn add_server(&mut self, s: &Value) {
        if let (Some(id), Some(name)) = (id_of(s), s.get("name").and_then(Value::as_str)) {
            self.servers.insert(id.to_owned(), name.to_owned());
        }
    }

    /// Add a channel of any kind; voice-only and unknown kinds are skipped.
    fn add_channel(&mut self, c: &Value) {
        let Some(id) = id_of(c) else { return };
        let kind = c.get("channel_type").and_then(Value::as_str).unwrap_or("");
        let name = |key: &str| c.get(key).and_then(Value::as_str).unwrap_or(id).to_owned();
        let other_recipient = || c.get("recipients").and_then(Value::as_array)
            .and_then(|r| r.iter().filter_map(Value::as_str).find(|u| *u != self.self_id).map(str::to_owned));
        let entry = match kind {
            "TextChannel" => Channel { name: name("name"), server: c.get("server").and_then(Value::as_str).map(str::to_owned), private: false },
            "Group" => Channel { name: name("name"), server: None, private: true },
            "DirectMessage" => Channel { name: other_recipient().unwrap_or_else(|| id.to_owned()), server: None, private: true },
            "SavedMessages" => Channel { name: "Saved Notes".to_owned(), server: None, private: true },
            _ => return,
        };
        self.channels.insert(id.to_owned(), entry);
    }

    fn ingest_ready(&mut self, ready: &Value) {
        let each = |key: &str| ready.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        each("users").iter().for_each(|u| self.add_user(u));
        each("servers").iter().for_each(|s| self.add_server(s));
        each("channels").iter().for_each(|c| self.add_channel(c));
        self.relabel();
    }

    /// The tab label for a channel. Direct messages show the user's name
    /// (resolved now, since users may arrive after the channel).
    fn label(&self, id: &str) -> String {
        let Some(c) = self.channels.get(id) else { return id.to_owned() };
        if c.server.is_none() {
            return self.users.get(&c.name).cloned().unwrap_or_else(|| c.name.clone());
        }
        let clashes = self.channels.values().filter(|o| o.server.is_some() && o.name == c.name).count() > 1;
        let server = c.server.as_deref().and_then(|s| self.servers.get(s)).map(String::as_str).unwrap_or("?");
        if clashes { format!("#{}@{}", c.name, server) } else { format!("#{}", c.name) }
    }

    fn relabel(&mut self) {
        self.labels = self.channels.keys().map(|id| (self.label(id), id.clone())).collect();
    }

    /// A tab label or raw channel id → channel id.
    fn resolve(&self, target: &str) -> Option<String> {
        self.labels.get(target).cloned()
            .or_else(|| self.channels.contains_key(target).then(|| target.to_owned()))
    }

    /// A server id or (case-insensitive) name → server id.
    fn resolve_server(&self, target: &str) -> Option<String> {
        if self.servers.contains_key(target) { return Some(target.to_owned()); }
        self.servers.iter().find(|(_, n)| n.eq_ignore_ascii_case(target)).map(|(id, _)| id.clone())
    }

    /// Turn a `Message` event into a chat line; `None` for our own
    /// messages (echoed locally) and for messages without text.
    fn chat_message(&self, m: &Value) -> Option<ChatMessage> {
        let author = m.get("author").and_then(Value::as_str)?;
        let content = m.get("content").and_then(Value::as_str).filter(|c| !c.is_empty())?;
        if author == self.self_id { return None; }
        let channel = m.get("channel").and_then(Value::as_str)?;
        let sender = m.get("user").and_then(|u| u.get("display_name").or_else(|| u.get("username"))).and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.users.get(author).cloned())
            .unwrap_or_else(|| author.to_owned());
        let private = self.channels.get(channel).is_some_and(|c| c.private);
        Some(ChatMessage {
            id: id_of(m).map(str::to_owned).unwrap_or_else(ChatMessage::new_id),
            protocol: PROTO,
            kind: if private { MessageKind::Private } else { MessageKind::Text },
            source: self.label(channel),
            sender,
            body: content.to_owned(),
            timestamp: chrono::Utc::now(),
            is_own: false,
            remote_ts: false, network: None, replay: false,
        })
    }
}

// ─── REST ─────────────────────────────────────────────────────────────

struct Rest {
    http: reqwest::Client,
    base: String,
}

impl Rest {
    fn new(config: &StoatConfig) -> anyhow::Result<Self> {
        let header = if config.bot { "X-Bot-Token" } else { "X-Session-Token" };
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(header, reqwest::header::HeaderValue::from_str(&config.token)
            .map_err(|_| anyhow::anyhow!("the Stoat token contains characters a header cannot carry"))?);
        h.insert(reqwest::header::USER_AGENT, reqwest::header::HeaderValue::from_static(concat!("nirc-rs/", env!("CARGO_PKG_VERSION"))));
        let http = reqwest::Client::builder().default_headers(h).timeout(Duration::from_secs(30)).build()?;
        Ok(Self { http, base: config.api_base.trim_end_matches('/').to_owned() })
    }

    /// Send a request; one retry after a 429 (the body says how long to wait).
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        let url = format!("{}{}", self.base, path);
        for attempt in 0..2 {
            let mut req = self.http.request(method.clone(), &url);
            if let Some(b) = body { req = req.json(b); }
            let resp = req.send().await?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt == 0 {
                let wait = value.get("retry_after").and_then(Value::as_u64).unwrap_or(1000).min(30_000);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            anyhow::ensure!(status.is_success(), "{} {}: {}", status.as_u16(),
                path, value.get("type").and_then(Value::as_str).unwrap_or(text.trim()));
            return Ok(value);
        }
        anyhow::bail!("{path}: rate limited")
    }
}

// ─── Main loop ────────────────────────────────────────────────────────

/// Why one connection ended.
enum End {
    Quit,
    /// The server refused the token: reconnecting would not help.
    Refused(String),
    Lost(String),
}

/// Run the Stoat client until `/quit` or until the token is refused,
/// reconnecting with backoff when the socket drops.
pub async fn run_stoat(config: StoatConfig, mut cmd_rx: mpsc::Receiver<StoatCommand>) -> anyhow::Result<()> {
    anyhow::ensure!(!config.token.is_empty(), "no Stoat token: set bot_token (or session_token) for this server");
    let rest = Rest::new(&config)?;
    let mut backoff = Duration::from_secs(2);
    loop {
        let mut dir = Directory::default();
        let why = match connect_once(&config, &rest, &mut dir, &mut cmd_rx).await {
            Ok(End::Quit) => return Ok(()),
            Ok(End::Refused(why)) => anyhow::bail!("Stoat refused the login: {why}"),
            Ok(End::Lost(why)) => why,
            Err(e) => e.to_string(),
        };
        notice(&config.tx, &format!("Connection lost ({why}); reconnecting in {}s", backoff.as_secs())).await;
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn notice(tx: &mpsc::Sender<ChatMessage>, text: &str) {
    let _ = tx.send(ChatMessage::notice(PROTO, "Status", text)).await;
}

async fn connect_once(
    config: &StoatConfig,
    rest: &Rest,
    dir: &mut Directory,
    cmd_rx: &mut mpsc::Receiver<StoatCommand>,
) -> anyhow::Result<End> {
    let root = rest.call(reqwest::Method::GET, "/", None).await?;
    let ws = root.get("ws").and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("the API root names no events socket"))?;
    let url = format!("{ws}?version=1&format=json");
    info!(%url, "Connecting to Stoat events");
    let (socket, _) = tokio_tungstenite::connect_async(&url).await?;
    let (mut sink, mut stream) = socket.split();
    sink.send(WsMessage::Text(json!({"type": "Authenticate", "token": config.token}).to_string())).await?;

    let me = rest.call(reqwest::Method::GET, "/users/@me", None).await?;
    dir.self_id = id_of(&me).unwrap_or_default().to_owned();
    dir.add_user(&me);

    let mut ping = tokio::time::interval(PING_EVERY);
    let mut awaiting_pong = false;
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(WsMessage::Text(t))) => t,
                    Some(Ok(WsMessage::Close(_))) | None => return Ok(End::Lost("socket closed".into())),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Ok(End::Lost(e.to_string())),
                };
                let Ok(event) = serde_json::from_str::<Value>(&text) else { continue };
                let events = match event.get("type").and_then(Value::as_str) {
                    Some("Bulk") => event.get("v").and_then(Value::as_array).cloned().unwrap_or_default(),
                    _ => vec![event],
                };
                for ev in &events {
                    if let Some(end) = handle_event(ev, dir, &config.tx, &mut awaiting_pong).await {
                        return Ok(end);
                    }
                }
            }
            _ = ping.tick() => {
                if awaiting_pong { return Ok(End::Lost("no reply to ping".into())); }
                seq += 1;
                sink.send(WsMessage::Text(json!({"type": "Ping", "data": seq}).to_string())).await?;
                awaiting_pong = true;
            }
            cmd = cmd_rx.recv() => match cmd {
                None | Some(StoatCommand::Quit) => {
                    let _ = sink.close().await;
                    return Ok(End::Quit);
                }
                Some(cmd) => run_command(cmd, rest, dir, &config.tx).await,
            },
        }
    }
}

/// Apply one socket event; `Some` ends the connection.
async fn handle_event(ev: &Value, dir: &mut Directory, tx: &mpsc::Sender<ChatMessage>, awaiting_pong: &mut bool) -> Option<End> {
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "Authenticated" => debug!("Stoat authenticated"),
        "Ready" => {
            dir.ingest_ready(ev);
            notice(tx, &format!("Connected to Stoat: {} server(s), {} channel(s)", dir.servers.len(), dir.channels.len())).await;
        }
        "Pong" => *awaiting_pong = false,
        "Message" => if let Some(msg) = dir.chat_message(ev) {
            let _ = tx.send(msg).await;
        },
        "MessageUpdate" => {
            let channel = ev.get("channel").and_then(Value::as_str).unwrap_or("");
            if let Some(content) = ev.pointer("/data/content").and_then(Value::as_str) {
                let _ = tx.send(ChatMessage::notice(PROTO, &dir.label(channel), &format!("(edited) {content}"))).await;
            }
        }
        "ChannelCreate" => { dir.add_channel(ev); dir.relabel(); }
        "ChannelDelete" => {
            if let Some(id) = ev.get("id").and_then(Value::as_str) { dir.channels.remove(id); dir.relabel(); }
        }
        "ServerCreate" => {
            if let Some(server) = ev.get("server") { dir.add_server(server); }
            ev.get("channels").and_then(Value::as_array).into_iter().flatten().for_each(|c| dir.add_channel(c));
            dir.relabel();
        }
        "ServerDelete" => {
            if let Some(id) = ev.get("id").and_then(Value::as_str) {
                let name = dir.servers.remove(id).unwrap_or_else(|| id.to_owned());
                dir.channels.retain(|_, c| c.server.as_deref() != Some(id));
                dir.relabel();
                notice(tx, &format!("Left server {name}")).await;
            }
        }
        "UserUpdate" => {
            if let (Some(id), Some(name)) = (ev.get("id").and_then(Value::as_str),
                ev.pointer("/data/display_name").or_else(|| ev.pointer("/data/username")).and_then(Value::as_str)) {
                dir.users.insert(id.to_owned(), name.to_owned());
            }
        }
        "Error" => {
            let why = ev.get("error").and_then(Value::as_str).unwrap_or("unknown error").to_owned();
            return Some(End::Refused(why));
        }
        "Logout" => return Some(End::Refused("the session was logged out".into())),
        other => debug!(event = other, "Stoat event not shown"),
    }
    None
}

async fn run_command(cmd: StoatCommand, rest: &Rest, dir: &Directory, tx: &mpsc::Sender<ChatMessage>) {
    let result: anyhow::Result<Option<String>> = async {
        match cmd {
            StoatCommand::Msg { channel_id, body } => {
                send(rest, dir, &channel_id, &body).await?;
                Ok(None)
            }
            StoatCommand::Emote { channel_id, body } => {
                send(rest, dir, &channel_id, &format!("*{body}*")).await?;
                Ok(None)
            }
            StoatCommand::JoinGuild { invite_code } => {
                let joined = rest.call(reqwest::Method::POST, &format!("/invites/{}", path_part(&invite_code)?), None).await?;
                let name = joined.pointer("/server/name").and_then(Value::as_str).unwrap_or(&invite_code).to_owned();
                Ok(Some(format!("Joined {name}")))
            }
            StoatCommand::LeaveGuild { server_id } => {
                let id = dir.resolve_server(&server_id).ok_or_else(|| anyhow::anyhow!("no Stoat server called {server_id}"))?;
                rest.call(reqwest::Method::DELETE, &format!("/servers/{id}"), None).await?;
                Ok(None) // ServerDelete arrives on the socket and is announced there.
            }
            StoatCommand::Members { server_id } => {
                let id = dir.resolve_server(&server_id).ok_or_else(|| anyhow::anyhow!("no Stoat server called {server_id}"))?;
                let all = rest.call(reqwest::Method::GET, &format!("/servers/{id}/members"), None).await?;
                Ok(Some(format_members(&all)))
            }
            StoatCommand::ListServers => {
                let mut lines: Vec<String> = dir.servers.iter().map(|(id, name)| format!("  {name} ({id})")).collect();
                lines.sort();
                Ok(Some(format!("Stoat servers ({}):\n{}", lines.len(), lines.join("\n"))))
            }
            StoatCommand::Quit => Ok(None),
        }
    }.await;
    let reply = match result {
        Ok(Some(text)) => ChatMessage::notice(PROTO, "Status", &text),
        Ok(None) => return,
        Err(e) => ChatMessage::error(PROTO, "Status", &e.to_string()),
    };
    let _ = tx.send(reply).await;
}

async fn send(rest: &Rest, dir: &Directory, target: &str, content: &str) -> anyhow::Result<()> {
    let id = dir.resolve(target).ok_or_else(|| anyhow::anyhow!("no Stoat channel called {target}"))?;
    rest.call(reqwest::Method::POST, &format!("/channels/{id}/messages"), Some(&json!({"content": content}))).await?;
    Ok(())
}

/// Invite codes go into a URL path: allow only the characters they use.
fn path_part(s: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "{s:?} is not an invite code");
    Ok(s)
}

/// `GET /servers/{id}/members` → one name per line, sorted.
fn format_members(all: &Value) -> String {
    let users: HashMap<&str, &str> = all.get("users").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|u| Some((id_of(u)?, u.get("display_name").or_else(|| u.get("username")).and_then(Value::as_str)?)))
        .collect();
    let mut names: Vec<String> = all.get("members").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|m| {
            let user = m.pointer("/_id/user").and_then(Value::as_str)?;
            let base = users.get(user).copied().unwrap_or(user);
            Some(match m.get("nickname").and_then(Value::as_str) {
                Some(nick) => format!("{nick} ({base})"),
                None => base.to_owned(),
            })
        })
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    format!("Members ({}):\n  {}", names.len(), names.join("\n  "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Value {
        json!({
            "type": "Ready",
            "users": [
                {"_id": "U_ME", "username": "me"},
                {"_id": "U_BOB", "username": "bob", "display_name": "Bob"}
            ],
            "servers": [{"_id": "S1", "name": "Home"}, {"_id": "S2", "name": "Work"}],
            "channels": [
                {"_id": "C1", "channel_type": "TextChannel", "name": "general", "server": "S1"},
                {"_id": "C2", "channel_type": "TextChannel", "name": "general", "server": "S2"},
                {"_id": "C3", "channel_type": "TextChannel", "name": "random", "server": "S1"},
                {"_id": "D1", "channel_type": "DirectMessage", "active": true, "recipients": ["U_ME", "U_BOB"]},
                {"_id": "V1", "channel_type": "VoiceChannel", "name": "voice", "server": "S1"}
            ]
        })
    }

    fn dir() -> Directory {
        let mut d = Directory { self_id: "U_ME".into(), ..Default::default() };
        d.ingest_ready(&ready());
        d
    }

    #[test]
    fn labels_are_unique_and_resolve() {
        let d = dir();
        assert_eq!(d.label("C3"), "#random");
        assert_eq!(d.label("C1"), "#general@Home");
        assert_eq!(d.label("C2"), "#general@Work");
        assert_eq!(d.label("D1"), "Bob");
        assert_eq!(d.resolve("#general@Work").as_deref(), Some("C2"));
        assert_eq!(d.resolve("Bob").as_deref(), Some("D1"));
        assert_eq!(d.resolve("C3").as_deref(), Some("C3"));
        assert!(d.resolve("#general").is_none());
        assert!(!d.channels.contains_key("V1"));
    }

    #[test]
    fn messages_become_chat_lines() {
        let d = dir();
        let m = d.chat_message(&json!({"type": "Message", "_id": "M1", "channel": "C3", "author": "U_BOB", "content": "hi"})).unwrap();
        assert_eq!((m.source.as_str(), m.sender.as_str(), m.body.as_str()), ("#random", "Bob", "hi"));
        assert!(matches!(m.kind, MessageKind::Text));
        let dm = d.chat_message(&json!({"_id": "M2", "channel": "D1", "author": "U_BOB", "content": "psst"})).unwrap();
        assert!(matches!(dm.kind, MessageKind::Private));
        assert!(d.chat_message(&json!({"_id": "M3", "channel": "C3", "author": "U_ME", "content": "mine"})).is_none());
        assert!(d.chat_message(&json!({"_id": "M4", "channel": "C3", "author": "U_BOB"})).is_none());
    }

    #[test]
    fn servers_resolve_by_name() {
        let d = dir();
        assert_eq!(d.resolve_server("home").as_deref(), Some("S1"));
        assert_eq!(d.resolve_server("S2").as_deref(), Some("S2"));
        assert!(d.resolve_server("nope").is_none());
    }

    #[tokio::test]
    async fn server_delete_drops_its_channels() {
        let mut d = dir();
        let (tx, _rx) = mpsc::channel(4);
        let mut pong = false;
        assert!(handle_event(&json!({"type": "ServerDelete", "id": "S2"}), &mut d, &tx, &mut pong).await.is_none());
        assert_eq!(d.label("C1"), "#general");
        assert!(d.resolve("#general@Work").is_none());
        let end = handle_event(&json!({"type": "Error", "error": "InvalidSession"}), &mut d, &tx, &mut pong).await;
        assert!(matches!(end, Some(End::Refused(w)) if w == "InvalidSession"));
    }

    #[test]
    fn members_listing() {
        let all = json!({
            "members": [{"_id": {"server": "S1", "user": "U_BOB"}, "nickname": "bobby"}, {"_id": {"server": "S1", "user": "U_ME"}}],
            "users": [{"_id": "U_BOB", "username": "bob"}, {"_id": "U_ME", "username": "me"}]
        });
        assert_eq!(format_members(&all), "Members (2):\n  bobby (bob)\n  me");
    }

    #[test]
    fn invite_codes_are_checked() {
        assert!(path_part("Testers").is_ok());
        assert!(path_part("../users/@me").is_err());
        assert!(path_part("").is_err());
    }
}
