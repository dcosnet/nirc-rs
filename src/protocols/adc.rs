//! ADC/DC++ protocol backend.
//!
//! Implements the ADC (Direct Connect) hub client protocol:
//! - Hub login: HSUP, SID assignment, BINF with PID/CID (CID = Tiger(PID)),
//!   password via IGPA/HPAS (Tiger of password + the hub's random data)
//! - Chat: BMSG to the hub, EMSG private messages
//! - Search: BSCH with a token; DRES/URES results are matched back to it
//! - Downloads: DRCM asks an active peer to connect; its DCTM names the
//!   port; then CSUP/CINF/CGET/CSND on the client-to-client link
//! - User list from BINF/IQUI; keepalive is an empty line
//!
//! Guards between the wire and the handler: line length cap, per-user chat
//! rate limit, and peer address checks (no private, loopback or reserved
//! addresses) so a hostile hub cannot point a download at an internal host.
//!
//! Wire protocol reference: the ADC 1.0 protocol specification (ADC.html).

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use tiger::{Digest, Tiger};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

// ─── Message types ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdcMsgType {
    Broadcast,     // B — hub-to-all
    ClientClient,  // C — client-to-client (pre-SID)
    Direct,        // D — direct (hub routes to target)
    Echo,          // E — echo (hub sends copy back to sender)
    Feature,       // F — feature broadcast (hub-to-all, flagged)
    Hub,           // H — hub-to-client (no SID on hub messages)
    Info,          // I — info from hub (no SID)
    Udp,           // U — UDP
}

impl TryFrom<char> for AdcMsgType {
    type Error = ();
    fn try_from(c: char) -> Result<Self, Self::Error> {
        match c {
            'B' => Ok(Self::Broadcast),
            'C' => Ok(Self::ClientClient),
            'D' => Ok(Self::Direct),
            'E' => Ok(Self::Echo),
            'F' => Ok(Self::Feature),
            'H' => Ok(Self::Hub),
            'I' => Ok(Self::Info),
            'U' => Ok(Self::Udp),
            _ => Err(()),
        }
    }
}

impl AdcMsgType {
    /// The type letter that prefixes the command on the wire.
    pub fn letter(self) -> char {
        match self {
            Self::Broadcast => 'B', Self::ClientClient => 'C', Self::Direct => 'D', Self::Echo => 'E',
            Self::Feature => 'F', Self::Hub => 'H', Self::Info => 'I', Self::Udp => 'U',
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdcMessage {
    pub msg_type: AdcMsgType,
    pub command: String,
    pub sid: String,
    pub params: Vec<String>,
}

impl AdcMessage {
    /// Type letter plus command, as written on the wire: "ISID", "BMSG".
    pub fn key(&self) -> String {
        format!("{}{}", self.msg_type.letter(), self.command)
    }
}

// ─── Escape / unescape ──────────────────────────────────────────────────────

/// ADC escape: space, backslash, newline, CR, NUL.
pub fn adc_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            ' ' => o.push_str("\\s"),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\0' => o.push_str("\\0"),
            _ => o.push(c),
        }
    }
    o
}

/// ADC unescape: inverse of `adc_escape`.
pub fn adc_unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut ch = s.chars();
    while let Some(c) = ch.next() {
        if c == '\\' {
            match ch.next() {
                Some('s') => o.push(' '),
                Some('\\') => o.push('\\'),
                Some('n') => o.push('\n'),
                Some('r') => o.push('\r'),
                Some('0') => o.push('\0'),
                Some(x) => { o.push('\\'); o.push(x); }
                None => o.push('\\'),
            }
        } else {
            o.push(c);
        }
    }
    o
}

/// Extract an INF field value by key prefix.
///
/// ADC INF fields are concatenated as `KEYvalue` with no `=` separator,
/// e.g. `NInickname`, `DEa description`.  The key is case-sensitive per
/// the ADC spec.
pub fn inf_field(params: &[String], key: &str) -> Option<String> {
    for p in params {
        if let Some(r) = p.strip_prefix(key) {
            return Some(adc_unescape(r));
        }
    }
    None
}

// ─── Parser ─────────────────────────────────────────────────────────────────

/// Parse a single ADC protocol line into an `AdcMessage`.
///
/// Format: `<type><3-letter-cmd> [SID] <param1> <param2> ...`
/// The 4-character SID is present only on B/D/E/F/U message types.
pub fn parse_adc_message(line: &str) -> Option<AdcMessage> {
    let line = line.trim();
    if line.is_empty() { return None; }
    let bytes = line.as_bytes();
    let msg_type = AdcMsgType::try_from(bytes[0] as char).ok()?;

    // Skip any whitespace between the type char and the command (tolerates
    // malformed input like "B MSG ..." as well as the normal "BMSG ...").
    let cmd_start = bytes[1..]
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .map(|p| 1 + p)
        .unwrap_or(bytes.len());

    // Command is 3 or 4 alphabetic chars after the type prefix.
    // (ADC spec mandates 3-char commands, but we also accept 4-char
    // non-standard commands like HPING/HPONG used for hub keepalive.)
    let max_cmd_end = bytes.len().min(cmd_start + 4);
    let cmd_end = bytes[cmd_start..max_cmd_end]
        .iter()
        .position(|&b| !b.is_ascii_alphabetic())
        .map(|p| cmd_start + p)
        .unwrap_or(max_cmd_end);
    if cmd_end <= cmd_start {
        return None; // empty command
    }
    let command = std::str::from_utf8(&bytes[cmd_start..cmd_end]).ok()?;
    let rest = if bytes.len() > cmd_end { &line[cmd_end..] } else { "" }.trim_start();

    // Only B/D/E/F/U carry a routing SID; H, I, and C do not.
    let carries_sid = matches!(
        msg_type,
        AdcMsgType::Broadcast
            | AdcMsgType::Direct
            | AdcMsgType::Echo
            | AdcMsgType::Feature
            | AdcMsgType::Udp,
    );
    let (sid, params_str) =
        if carries_sid && rest.len() >= 4 && rest.as_bytes().get(4).is_none_or(|&b| b == b' ') {
            (rest[..4].to_owned(), rest[4..].trim_start())
        } else {
            (String::new(), rest)
        };
    let params: Vec<String> = if params_str.is_empty() {
        Vec::new()
    } else {
        params_str.split(' ').map(String::from).collect()
    };
    Some(AdcMessage {
        msg_type,
        command: command.to_owned(),
        sid,
        params,
    })
}

// ─── Guards ─────────────────────────────────────────────────────────────────
//
// Guard rules intercept inbound data before it reaches protocol logic.
// Each rule returns `Pass | Deny(reason)`.  The pipeline short-circuits
// on the first `Deny`, mirroring Varnish Cache's vcl_recv → vcl_backend
// flow.  Rules are plain functions — no traits, no dyn dispatch.

/// Maximum inbound line length from the hub (4 KiB cap).
const MAX_LINE_LENGTH: usize = 4096;

/// Maximum number of tracked users per hub session.
const MAX_USERS: usize = 10_000;

/// Tiger hash, as ADC uses for PID→CID and passwords.
fn tiger(parts: &[&[u8]]) -> [u8; 24] {
    let mut h = Tiger::new();
    parts.iter().for_each(|p| h.update(p));
    h.finalize().into()
}

/// This client's ADC identity: a random PID (kept in `~/.nirc/adc.pid`
/// so hubs see the same CID every session) and its CID = Tiger(PID).
struct Identity {
    pid: String,
    cid: String,
}

impl Identity {
    fn from_pid(pid: [u8; 24]) -> Self {
        Self { pid: base32_encode(&pid), cid: base32_encode(&tiger(&[&pid])) }
    }

    fn load_or_create(path: &std::path::Path) -> anyhow::Result<Self> {
        if let Some(pid) = std::fs::read_to_string(path).ok()
            .and_then(|s| base32_decode(s.trim()))
            .and_then(|b| <[u8; 24]>::try_from(b).ok())
        {
            return Ok(Self::from_pid(pid));
        }
        let mut pid = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut pid);
        if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
        std::fs::write(path, base32_encode(&pid))?;
        Ok(Self::from_pid(pid))
    }
}

/// RFC 4648 Base32 decoding (no padding); `None` on a bad character.
fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let (mut bits, mut n_bits) = (0u64, 0u32);
    for c in s.bytes() {
        let v = match c { b'A'..=b'Z' => c - b'A', b'2'..=b'7' => c - b'2' + 26, _ => return None };
        bits = (bits << 5) | v as u64;
        n_bits += 5;
        if n_bits >= 8 {
            n_bits -= 8;
            out.push((bits >> n_bits) as u8);
        }
    }
    Some(out)
}

/// RFC 4648 Base32 encoding (A-Z, 2-7, no padding).
fn base32_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut result = String::with_capacity((data.len() * 8).div_ceil(5));
    let mut bits = 0u64;
    let mut n_bits = 0u32;
    for &byte in data {
        bits = (bits << 8) | (byte as u64);
        n_bits += 8;
        while n_bits >= 5 {
            n_bits -= 5;
            let idx = ((bits >> n_bits) & 0x1F) as usize;
            result.push(ALPHABET[idx] as char);
        }
    }
    if n_bits > 0 {
        let idx = ((bits << (5 - n_bits)) & 0x1F) as usize;
        result.push(ALPHABET[idx] as char);
    }
    result
}

/// Per-sender message rate limit: at most `max_per_window` messages in
/// any `window`; the rest are dropped.
struct RateGuard {
    seen: HashMap<String, std::collections::VecDeque<Instant>>,
    window: Duration,
    max_per_window: usize,
}

impl RateGuard {
    fn new(window: Duration, max_per_window: usize) -> Self {
        Self { seen: HashMap::new(), window, max_per_window }
    }

    /// Record a message from `key`; `false` when it is over the limit.
    fn allow(&mut self, key: &str) -> bool {
        self.allow_at(key, Instant::now())
    }

    fn allow_at(&mut self, key: &str, now: Instant) -> bool {
        if self.seen.len() >= MAX_USERS && !self.seen.contains_key(key) {
            let window = self.window;
            self.seen.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
        }
        let q = self.seen.entry(key.to_owned()).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) >= self.window) {
            q.pop_front();
        }
        if q.len() >= self.max_per_window {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// Validate a peer-claimed IPv4 address.  Reject private/reserved ranges.
fn is_valid_peer_ip(ip: &str) -> bool {
    ip.parse::<std::net::IpAddr>()
        .map(|addr| {
            !addr.is_loopback()
                && !private_ip(&addr)
                && !link_local_ip(&addr)
                && !addr.is_multicast()
                && !addr.is_unspecified()
        })
        .unwrap_or(false)
}

/// Check if an IP address is in a private range (RFC 1918 + others).
/// Replaces the unstable `IpAddr::is_private()` nightly API.
fn private_ip(addr: &std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            // 10.0.0.0/8
            octets[0] == 10
                // 172.16.0.0/12
                || (octets[0] == 172 && octets[1] >= 16 && octets[1] <= 31)
                // 192.168.0.0/16
                || (octets[0] == 192 && octets[1] == 168)
                // 100.64.0.0/10 (Carrier-grade NAT)
                || (octets[0] == 100 && octets[1] >= 64 && octets[1] <= 127)
                // 198.18.0.0/15 (Benchmarking)
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        }
        std::net::IpAddr::V6(ipv6) => {
            // fc00::/7 — Unique Local Addresses
            ipv6.segments()[0] & 0xfe00 == 0xfc00
        }
    }
}

/// Check if an IP address is link-local.
/// Replaces the unstable `IpAddr::is_link_local()` nightly API.
fn link_local_ip(addr: &std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            // 169.254.0.0/16
            octets[0] == 169 && octets[1] == 254
        }
        std::net::IpAddr::V6(ipv6) => {
            // fe80::/10 — Link-Local
            let segs = ipv6.segments();
            segs[0] & 0xffc0 == 0xfe80
        }
    }
}

// ─── Download guard ─────────────────────────────────────────────────────────
//
// Before opening a C-C (client-to-client) file-transfer connection, the
// proxy guard validates the target address against the peer's known-good
// address from BINF.  This prevents SSRF attacks where a malicious hub
// injects crafted I4/U4 fields to redirect connections to internal hosts.
//
// The guard also enforces a connect timeout and a download size cap (a
// peer's CSND size is not trusted beyond it).

/// Maximum C-C connection timeout (10 seconds).
const CC_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum download size from a single C-C transfer (2 GiB).
const MAX_DOWNLOAD_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Result of the proxy guard's pre-connect validation.
enum GuardVerdict {
    /// Proceed with connection.
    Allow { address: String },
    /// Deny connection with a human-readable reason.
    Deny { reason: String },
}

/// Validate a C-C connection target against the proxy guard rules.
/// Step-down logic: each check fails fast with a specific denial reason.
fn proxy_guard_check(
    peer: Option<&TrackedUser>,
    target_sid: &str,
    file_path: &str,
) -> GuardVerdict {
    // 1. Peer must exist in the user table.
    let peer = match peer {
        Some(p) => p,
        None => return GuardVerdict::Deny {
            reason: format!("SID {target_sid} not found in user table — possible ghost SID injection"),
        },
    };

    // 2. Peer must have a validated (non-private, non-reserved) IP.
    let ip = match &peer.ip4 {
        Some(ip) => ip,
        None => return GuardVerdict::Deny {
            reason: format!(
                "Peer {} ({}) has no validated public IP — passive/NAT/sanitized",
                peer.nickname, peer.sid,
            ),
        },
    };
    // Validate the IP — reject private/reserved/loopback/link-local ranges.
    // This prevents a malicious hub from injecting BINF I4=10.x.x.x and
    // redirecting our C-C connection to an internal host (SSRF).
    if !is_valid_peer_ip(ip) {
        return GuardVerdict::Deny {
            reason: format!(
                "Peer {} ({}) IP {} is private/reserved/loopback — refusing to connect",
                peer.nickname, peer.sid, ip,
            ),
        };
    }

    // 3. Peer must have a port.
    let port = match peer.port {
        Some(p) if p > 0 => p,
        _ => return GuardVerdict::Deny {
            reason: format!("Peer {} ({}) has no valid port", peer.nickname, peer.sid),
        },
    };

    // 4. File path must not traverse directories.
    if std::path::Path::new(file_path)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return GuardVerdict::Deny {
            reason: "Path traversal detected in file request".into(),
        };
    }

    // 5. File path must not be empty.
    if file_path.trim().is_empty() {
        return GuardVerdict::Deny {
            reason: "Empty file path in C-C request".into(),
        };
    }

    // All checks passed.
    GuardVerdict::Allow {
        address: format!("{ip}:{port}"),
    }
}

// ─── Tracked user ───────────────────────────────────────────────────────────

/// Minimal user info tracked from BINF messages.
#[derive(Debug, Clone)]
struct TrackedUser {
    sid: String,
    nickname: String,
    description: Option<String>,
    share_size: Option<u64>,
    client: Option<String>,
    /// IPv4 address from BINF I4 field (e.g. "192.168.1.5").
    ip4: Option<String>,
    /// TCP port for C-C connections from BINF U4 field.
    port: Option<u16>,
}

// ─── Config ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AdcConfig {
    pub hub_host: String,
    pub hub_port: u16,
    pub nickname: String,
    pub description: Option<String>,
    pub password: Option<String>,
    /// Client identifier advertised in BINF (e.g. "nirc-rs/<version>").
    pub client_tag: Option<String>,
    /// Folder for downloaded files (`[transfers] download_dir`).
    pub download_dir: std::path::PathBuf,
    pub tx: mpsc::Sender<ChatMessage>,
}

// ─── Commands from dispatcher ───────────────────────────────────────────────

#[derive(Debug)]
pub enum AdcCommand {
    /// Send a direct (private) message to a user SID.
    Msg { target_sid: String, body: String },
    /// Send a broadcast message to the hub.
    BroadcastMsg { body: String },
    /// Search the hub for files matching the query.
    Search { query: String },
    /// Request disconnect.
    Quit,
    /// Get the list of known users (returned as a notice).
    GetUsers,
    /// Download `path` (as in the peer's file list, e.g. `/Music/a.flac`)
    /// from an active user. We send `DRCM` through the hub; the peer
    /// answers with `DCTM` naming its port, and we connect to its
    /// advertised address.
    GetFile { target_sid: String, path: String },
}

// ─── Keepalive interval ────────────────────────────────────────────────────

/// After this long without traffic an empty line keeps the hub link open.
const PING_INTERVAL: Duration = Duration::from_secs(120);
/// A DRCM request with no DCTM reply after this long is given up.
const RCM_TIMEOUT: Duration = Duration::from_secs(60);

// ─── Main loop ─────────────────────────────────────────────────────────────

/// Run the ADC hub client. Connects, authenticates, announces, and enters the
/// main read/dispatch loop.
pub async fn run_adc(config: AdcConfig, mut cmd_rx: mpsc::Receiver<AdcCommand>) -> anyhow::Result<()> {
    let AdcConfig { hub_host, hub_port, nickname, description, password, client_tag, download_dir, tx } = config;
    let pid_path = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from(".")).join(".nirc").join("adc.pid");
    let ident = Identity::load_or_create(&pid_path)?;

    let addr = format!("{hub_host}:{hub_port}");
    info!(%addr, "Connecting to ADC hub");
    let stream = TcpStream::connect(&addr).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line_buf = String::new();

    writer.write_all(b"HSUP ADBASE ADTIGR\n").await?;
    writer.flush().await?;

    let mut session = Session {
        my_sid: String::new(),
        hub_name: hub_host.clone(),
        users: HashMap::new(),
        handshake_done: false,
    };
    let mut last_activity = Instant::now();
    // Guard: per-user chat rate limit (hub messages are not limited).
    let mut msg_guard = RateGuard::new(Duration::from_secs(5), 20);
    // Search token → query; download token → (peer SID, path, asked at).
    let mut searches: HashMap<String, String> = HashMap::new();
    let mut downloads: HashMap<String, (String, String, Instant)> = HashMap::new();
    let mut next_token: u32 = 1;
    let mut token = || { next_token = next_token.wrapping_add(1); format!("{:08X}", next_token) };

    loop {
        line_buf.clear();
        tokio::select! {
            result = reader.read_line(&mut line_buf) => {
                match result {
                    Ok(0) => { info!("ADC hub disconnected"); break; }
                    Ok(_) => {
                        let line = line_buf.trim_end_matches('\n').trim_end_matches('\r');
                        if line.len() > MAX_LINE_LENGTH {
                            warn!(len = line.len(), "ADC line exceeds {}B — dropped", MAX_LINE_LENGTH);
                            continue;
                        }
                        last_activity = Instant::now();
                        let Some(msg) = parse_adc_message(line) else { continue };
                        let user_chat = matches!(msg.key().as_str(), "BMSG" | "EMSG" | "DMSG") && !msg.sid.is_empty();
                        if user_chat && !msg_guard.allow(&msg.sid) {
                            debug!(sid = %msg.sid, "ADC chat over the rate limit, dropped");
                            continue;
                        }
                        let login = Login { ident: &ident, nickname: &nickname, description: description.as_deref(),
                            password: password.as_deref(), client_tag: client_tag.as_deref() };
                        match handle_adc_message(&msg, &tx, &mut writer, &mut session, &login).await? {
                            Some(HubEvent::SearchHit { token, line }) => {
                                let query = searches.get(&token).map(String::as_str).unwrap_or("?");
                                let _ = tx.send(ChatMessage::notice(ProtocolType::Adc, &session.hub_name, &format!("[{query}] {line}"))).await;
                            }
                            Some(HubEvent::PeerReady { from_sid, port, token }) => {
                                downloads.retain(|_, (_, _, at)| at.elapsed() < RCM_TIMEOUT);
                                let Some((sid, path, _)) = downloads.remove(&token) else {
                                    debug!(%token, "DCTM for no download of ours");
                                    continue;
                                };
                                let peer = session.users.get(&sid).filter(|_| sid == from_sid);
                                let ip = match proxy_guard_check(peer, &sid, &path) {
                                    GuardVerdict::Allow { address } => address.rsplit_once(':').map(|(ip, _)| ip.to_owned()).unwrap_or(address),
                                    GuardVerdict::Deny { reason } => {
                                        let _ = tx.send(ChatMessage::error(ProtocolType::Adc, &session.hub_name, &reason)).await;
                                        continue;
                                    }
                                };
                                let nick = peer.map(|u| u.nickname.clone()).unwrap_or_default();
                                let job = Download { addr: format!("{ip}:{port}"), token, cid: ident.cid.clone(), path, nick,
                                    hub: session.hub_name.clone(), dir: download_dir.clone(), tx: tx.clone() };
                                tokio::spawn(job.run());
                            }
                            None => {}
                        }
                    }
                    Err(e) => { warn!(%e, "ADC read error"); break; }
                }
            }
            cmd = cmd_rx.recv() => {
                let my_sid = session.my_sid.clone();
                let line = match cmd {
                    None | Some(AdcCommand::Quit) => break,
                    Some(AdcCommand::Msg { target_sid, body }) => format!("EMSG {my_sid} {target_sid} {} PM{my_sid}\n", adc_escape(&body)),
                    Some(AdcCommand::BroadcastMsg { body }) => format!("BMSG {my_sid} {}\n", adc_escape(&body)),
                    Some(AdcCommand::Search { query }) => {
                        let terms: Vec<String> = query.split_whitespace().map(|w| format!("AN{}", adc_escape(w))).collect();
                        if terms.is_empty() { continue; }
                        let tok = token();
                        searches.insert(tok.clone(), query.clone());
                        if searches.len() > 64 { searches.retain(|k, _| *k >= tok); }
                        format!("BSCH {my_sid} {} TO{tok}\n", terms.join(" "))
                    }
                    Some(AdcCommand::GetUsers) => {
                        let _ = tx.send(ChatMessage::notice(ProtocolType::Adc, &session.hub_name, &session.user_list())).await;
                        continue;
                    }
                    Some(AdcCommand::GetFile { target_sid, path }) => {
                        if let GuardVerdict::Deny { reason } = proxy_guard_check(session.users.get(&target_sid), &target_sid, &path) {
                            let _ = tx.send(ChatMessage::error(ProtocolType::Adc, &session.hub_name, &reason)).await;
                            continue;
                        }
                        let tok = token();
                        downloads.insert(tok.clone(), (target_sid.clone(), path.clone(), Instant::now()));
                        let nick = session.users.get(&target_sid).map(|u| u.nickname.clone()).unwrap_or_default();
                        let _ = tx.send(ChatMessage::notice(ProtocolType::Adc, &session.hub_name,
                            &format!("Asking {nick} to connect for {path}"))).await;
                        format!("DRCM {my_sid} {target_sid} ADC/1.0 {tok}\n")
                    }
                };
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() { break; }
                last_activity = Instant::now();
            }
            _ = tokio::time::sleep_until(last_activity + PING_INTERVAL) => {
                if writer.write_all(b"\n").await.is_err() || writer.flush().await.is_err() { break; }
                last_activity = Instant::now();
            }
        }
    }
    Ok(())
}

/// Hub session state shared by the loop and the message handler.
struct Session {
    my_sid: String,
    hub_name: String,
    users: HashMap<String, TrackedUser>,
    handshake_done: bool,
}

impl Session {
    /// "SID nick (share, client) — description" per user, sorted.
    fn user_list(&self) -> String {
        let mut lines: Vec<String> = self.users.values().map(|u| {
            let facts: Vec<String> = u.share_size.map(human_bytes).into_iter().chain(u.client.clone()).collect();
            let facts = if facts.is_empty() { String::new() } else { format!(" ({})", facts.join(", ")) };
            let desc = u.description.as_deref().map(|d| format!(" — {d}")).unwrap_or_default();
            format!("  {} {}{facts}{desc}", u.sid, u.nickname)
        }).collect();
        lines.sort_by_key(|l| l.to_lowercase());
        if lines.is_empty() { format!("No users on {}", self.hub_name) }
        else { format!("Users on {} ({}):\n{}", self.hub_name, lines.len(), lines.join("\n")) }
    }
}

/// What we announce and answer with at login.
struct Login<'a> {
    ident: &'a Identity,
    nickname: &'a str,
    description: Option<&'a str>,
    password: Option<&'a str>,
    client_tag: Option<&'a str>,
}

/// Hub messages the loop acts on.
enum HubEvent {
    /// One search result line for the search with this token.
    SearchHit { token: String, line: String },
    /// A peer answered our DRCM: connect to its address on `port`.
    PeerReady { from_sid: String, port: u16, token: String },
}

/// One client-to-client download: connect, CSUP/CINF with our token,
/// CGET the whole file, read CSND and exactly that many bytes.
struct Download {
    addr: String,
    token: String,
    cid: String,
    path: String,
    nick: String,
    hub: String,
    dir: std::path::PathBuf,
    tx: mpsc::Sender<ChatMessage>,
}

impl Download {
    async fn run(self) {
        let reply = match self.fetch().await {
            Ok((dest, bytes)) => ChatMessage::notice(ProtocolType::Adc, &self.hub,
                &format!("Downloaded {} from {}: {} ({})", self.path, self.nick, dest.display(), human_bytes(bytes))),
            Err(e) => ChatMessage::error(ProtocolType::Adc, &self.hub, &format!("Download of {} from {} failed: {e}", self.path, self.nick)),
        };
        let _ = self.tx.send(reply).await;
    }

    async fn fetch(&self) -> anyhow::Result<(std::path::PathBuf, u64)> {
        use tokio::io::AsyncReadExt;
        let stream = tokio::time::timeout(CC_CONNECT_TIMEOUT, TcpStream::connect(&self.addr)).await
            .map_err(|_| anyhow::anyhow!("no connection to {} within {}s", self.addr, CC_CONNECT_TIMEOUT.as_secs()))??;
        let (rd, mut wr) = stream.into_split();
        let mut rd = BufReader::new(rd);
        let escaped = adc_escape(&self.path);
        wr.write_all(format!("CSUP ADBASE ADTIGR\nCINF ID{} TO{}\nCGET file {escaped} 0 -1\n", self.cid, self.token).as_bytes()).await?;
        wr.flush().await?;
        // Read control lines until CSND (the data follows it) or CSTA (an error).
        let size = loop {
            let mut line = String::new();
            let n = tokio::time::timeout(CC_CONNECT_TIMEOUT, rd.read_line(&mut line)).await
                .map_err(|_| anyhow::anyhow!("the peer went quiet"))??;
            anyhow::ensure!(n > 0 && line.len() <= MAX_LINE_LENGTH, "the peer closed the connection");
            let Some(msg) = parse_adc_message(line.trim_end()) else { continue };
            match msg.key().as_str() {
                "CSND" => break msg.params.get(2).and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| anyhow::anyhow!("CSND without a size"))?,
                "CSTA" if msg.params.first().is_some_and(|c| !c.starts_with('0')) => {
                    anyhow::bail!("{}", msg.params.get(1).map(|d| adc_unescape(d)).unwrap_or_else(|| "refused".into()))
                }
                _ => {}
            }
        };
        anyhow::ensure!(size <= MAX_DOWNLOAD_SIZE, "the peer offers {} (over the {} cap)", human_bytes(size), human_bytes(MAX_DOWNLOAD_SIZE));
        let name = std::path::Path::new(&self.path).file_name().and_then(|n| n.to_str())
            .and_then(crate::protocols::dcc::sanitize_filename).unwrap_or_else(|| "download".into());
        tokio::fs::create_dir_all(&self.dir).await?;
        let dest = crate::protocols::dcc::unique_path(&self.dir, &name);
        let part = crate::protocols::dcc::part_path(&dest);
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&part).await?;
        let copied = tokio::io::copy(&mut (&mut rd).take(size), &mut file).await;
        let ok = matches!(copied, Ok(n) if n == size);
        if ok { file.sync_all().await?; }
        drop(file);
        if !ok {
            let _ = tokio::fs::remove_file(&part).await;
            anyhow::bail!("the transfer stopped early ({} of {})", human_bytes(copied.unwrap_or(0)), human_bytes(size));
        }
        tokio::fs::rename(&part, &dest).await?;
        Ok((dest, size))
    }
}

// ─── Message handler ────────────────────────────────────────────────────────

/// Optional action returned from the message handler for the caller to execute
/// (e.g. caching a search result). Keeps the handler signature focused.
/// Handle a single ADC message from the hub. May write to `writer` (e.g. BINF
/// response after SID, HPAS response to GPAS).
async fn handle_adc_message(
    msg: &AdcMessage,
    tx: &mpsc::Sender<ChatMessage>,
    writer: &mut (impl AsyncWriteExt + Unpin),
    session: &mut Session,
    login: &Login<'_>,
) -> anyhow::Result<Option<HubEvent>> {
    let Session { my_sid, hub_name, users, handshake_done } = session;
    let Login { ident, nickname, description, password, client_tag } = *login;
    let key = msg.key();
    match key.as_str() {
        // ── Session setup ────────────────────────────────────────────────

        "ISID" => {
            // Hub assigns our 4-character Session ID.
            if !msg.params.is_empty() {
                *my_sid = msg.params[0].clone();
                info!(sid = %my_sid, "Received SID");

                // Immediately after SID, send BINF to announce ourselves.
                send_binf(writer, my_sid, ident, nickname, description, client_tag).await?;
                // Mark handshake done for non-password hubs.
                // Password-protected hubs will re-set this after IHAL.
                if !*handshake_done {
                    *handshake_done = true;
                }
            }
        }

        "IINF" => {
            // Hub info — extract hub name.
            if let Some(name) = inf_field(&msg.params, "NI") {
                *hub_name = name.clone();
                info!(%name, "Hub name");
                let _ = tx.send(ChatMessage::notice(
                    ProtocolType::Adc, hub_name,
                    &format!("Connected to {name}"),
                )).await;
            }
            // Check if hub requires a password (IGPA will follow).
            if let Some(_gp) = inf_field(&msg.params, "GP") {
                debug!("Hub requires password authentication (GP present)");
                // The hub will send IGPA separately; we handle it there.
            }
        }

        "IGPA" => {
            // HPAS <base32(Tiger(password ‖ random data))>; IGPA carries the
            // random data base32-encoded.
            match password {
                Some(pw) if !pw.is_empty() => {
                    let random = msg.params.first().and_then(|s| base32_decode(s)).unwrap_or_default();
                    let hash = base32_encode(&tiger(&[pw.as_bytes(), &random]));
                    writer.write_all(format!("HPAS {hash}\n").as_bytes()).await?;
                    writer.flush().await?;
                    info!("Sent HPAS (password authentication)");
                }
                _ => {
                    let _ = tx.send(ChatMessage::notice(
                        ProtocolType::Adc, hub_name,
                        "Hub requires a password but none is configured. \
                         Set `password` in the ADC server entry in config.toml.",
                    )).await;
                }
            }
        }

        "IHAL" => {
            // Hub acknowledgment of HPAS — password accepted.
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Adc, hub_name,
                "Password accepted — logged in",
            )).await;
            // Mark handshake done after successful auth.
            *handshake_done = true;
        }

        // ── Messaging ───────────────────────────────────────────────────

        "IMSG" => {
            // Hub broadcast message (from the hub itself, no SID).
            let body = msg.params.iter()
                .find(|p| !p.contains('='))
                .map(|s| adc_unescape(s))
                .unwrap_or_default();
            let sender = inf_field(&msg.params, "NI")
                .unwrap_or_else(|| "hub".into());
            let _ = tx.send(ChatMessage::text(
                ProtocolType::Adc, hub_name, &sender, &body, false,
            )).await;
        }

        "BMSG" => {
            // Broadcast message from a user.
            let body = msg.params.iter()
                .find(|p| !p.contains('='))
                .map(|s| adc_unescape(s))
                .unwrap_or_default();
            let sender = users.get(&msg.sid)
                .map(|u| u.nickname.clone())
                .unwrap_or_else(|| msg.sid.clone());
            let _ = tx.send(ChatMessage::text(
                ProtocolType::Adc, hub_name, &sender, &body, false,
            )).await;
        }

        "EMSG" | "DMSG" => {
            // Private message: `EMSG <from> <to> <text> [PM<group>]`. The
            // parser took <from> as the SID, so params are <to>, <text>, ….
            if let Some(text) = msg.params.get(1) {
                let from = &msg.sid;
                // Our own echoed copy is already shown locally.
                if from.as_str() == my_sid.as_str() { return Ok(None); }
                let sender = users.get(from)
                    .map(|u| u.nickname.clone())
                    .unwrap_or_else(|| from.clone());
                let _ = tx.send(ChatMessage {
                    id: ChatMessage::new_id(),
                    protocol: ProtocolType::Adc,
                    kind: MessageKind::Private,
                    source: sender.clone(),
                    sender,
                    body: adc_unescape(text),
                    timestamp: chrono::Utc::now(),
                    is_own: false,
                    remote_ts: false, network: None, replay: false,
                }).await;
            }
        }

        // ── User presence ───────────────────────────────────────────────

        "BINF" => {
            // User info broadcast — a user has joined or updated their info.
            let ni = inf_field(&msg.params, "NI")
                .unwrap_or_else(|| "unknown".into());
            let de = inf_field(&msg.params, "DE");
            let ss = inf_field(&msg.params, "SS").and_then(|s| s.parse::<u64>().ok());
            let cl = inf_field(&msg.params, "VE");
            let ip4 = inf_field(&msg.params, "I4");
            let port = inf_field(&msg.params, "U4").and_then(|s| s.parse::<u16>().ok());
            // Guard: validate peer-claimed IP.  Sanitize to None if invalid.
            let ip4 = ip4.filter(|ip| is_valid_peer_ip(ip));
            let is_new = !users.contains_key(&msg.sid);
            // Guard: cap user table size.
            if is_new && users.len() >= MAX_USERS {
                debug!(sid = %msg.sid, "User table full ({} users) — BINF dropped", MAX_USERS);
                return Ok(None);
            }
            users.insert(msg.sid.clone(), TrackedUser {
                sid: msg.sid.clone(),
                nickname: ni.clone(),
                description: de,
                share_size: ss,
                client: cl,
                ip4,
                port,
            });
            let msg_text = if is_new {
                let share_info = ss.map(|s| format!(" — {} shared", human_bytes(s))).unwrap_or_default();
                format!("User {ni} ({}) online{share_info}", msg.sid)
            } else {
                format!("User {ni} ({}) updated info", msg.sid)
            };
            let _ = tx.send(ChatMessage::notice(ProtocolType::Adc, hub_name, &msg_text)).await;
        }

        "BQUI" | "IQUI" => {
            // User quit.
            let ni = inf_field(&msg.params, "NI")
                .unwrap_or_else(|| msg.sid.clone());
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Adc, hub_name,
                &format!("{ni} ({}) quit", msg.sid),
            )).await;
            users.remove(&msg.sid);
        }

        // ── Search results ──────────────────────────────────────────────

        "DRES" | "URES" => {
            // One search result: `DRES <from> <to> FN<path> SI<size> TR<tth> TO<token>`.
            let path = inf_field(&msg.params, "FN").map(|p| adc_unescape(&p)).unwrap_or_default();
            if !path.is_empty() {
                let who = users.get(&msg.sid).map(|u| u.nickname.clone()).unwrap_or_else(|| msg.sid.clone());
                let size = inf_field(&msg.params, "SI").and_then(|s| s.parse::<u64>().ok())
                    .map(|s| format!(" ({})", human_bytes(s))).unwrap_or_default();
                let token = inf_field(&msg.params, "TO").unwrap_or_default();
                return Ok(Some(HubEvent::SearchHit { token, line: format!("{who} [{}]: {path}{size}", msg.sid) }));
            }
        }

        "DCTM" => {
            // Answer to our DRCM: `DCTM <from> <to> ADC/1.0 <port> <token>`.
            if let (Some(proto), Some(port), Some(token)) = (msg.params.get(1), msg.params.get(2).and_then(|p| p.parse::<u16>().ok()), msg.params.get(3)) {
                if proto.starts_with("ADC/") && port > 0 {
                    return Ok(Some(HubEvent::PeerReady { from_sid: msg.sid.clone(), port, token: token.clone() }));
                }
            }
        }

        "DSTA" | "ISTA" => {
            // Status: code 0xx is fine; anything else is shown.
            if let (Some(code), Some(desc)) = (msg.params.iter().find(|p| p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit())), msg.params.iter().rev().find(|p| p.len() != 3)) {
                if !code.starts_with('0') {
                    let _ = tx.send(ChatMessage::error(ProtocolType::Adc, hub_name, &format!("Hub: {} ({code})", adc_unescape(desc)))).await;
                }
            }
        }

        _ => {
            debug!(command = %key, "Unhandled ADC command");
        }
    }

    Ok(None)
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Send our BINF (user info broadcast) to the hub after receiving a SID.
async fn send_binf(
    writer: &mut (impl AsyncWriteExt + Unpin),
    my_sid: &str,
    ident: &Identity,
    nickname: &str,
    description: Option<&str>,
    client_tag: Option<&str>,
) -> anyhow::Result<()> {
    // ID (CID) and PD (PID, so the hub can check CID = Tiger(PID)), then
    // nickname, description and client version. No I4/U4: we are passive
    // and fetch with DRCM.
    let mut fields = format!("ID{} PD{} NI{}", ident.cid, ident.pid, adc_escape(nickname));
    if let Some(de) = description {
        fields.push_str(&format!(" DE{}", adc_escape(de)));
    }
    if let Some(ve) = client_tag {
        fields.push_str(&format!(" VE{}", adc_escape(ve)));
    } else {
        fields.push_str(&format!(" VEnirc-rs/{}", env!("CARGO_PKG_VERSION")));
    }
    let line = format!("BINF {} {}\n", my_sid, fields);
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    info!(%my_sid, %nickname, "Sent BINF (self-announcement)");
    Ok(())
}

/// Format a byte count as a human-readable string.
fn human_bytes(b: u64) -> String {
    if b >= 1_073_741_824 {
        format!("{:.2} GiB", b as f64 / 1_073_741_824.0)
    } else if b >= 1_048_576 {
        format!("{:.2} MiB", b as f64 / 1_048_576.0)
    } else if b >= 1024 {
        format!("{:.2} KiB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_roundtrip() {
        let o = "hello world\\test\nnewline\0null";
        assert_eq!(adc_unescape(&adc_escape(o)), o);
    }

    #[test]
    fn parse_bmsg() {
        let m = parse_adc_message("BMSG ABCD hello\\sworld").unwrap();
        assert_eq!(m.msg_type, AdcMsgType::Broadcast);
        assert_eq!(m.command, "MSG");
        assert_eq!(m.sid, "ABCD");
    }

    #[test]
    fn parse_binf() {
        let m = parse_adc_message("BINF ABCD IDuser NItestnick").unwrap();
        assert_eq!(m.command, "INF");
        assert_eq!(m.sid, "ABCD");
    }

    #[test]
    fn parse_isid() {
        let m = parse_adc_message("ISID ABCD").unwrap();
        assert_eq!(m.msg_type, AdcMsgType::Info);
        assert_eq!(m.command, "SID");
        assert_eq!(m.params, vec!["ABCD"]);
    }

    #[test]
    fn parse_iinf() {
        let m = parse_adc_message("IINF NIhubname").unwrap();
        assert_eq!(inf_field(&m.params, "NI"), Some("hubname".to_owned()));
    }

    #[test]
    fn inf_field_extract() {
        let p = vec![
            "IDuser".into(), "NInick".into(), "DEa\\sdescription".into(),
        ];
        assert_eq!(inf_field(&p, "NI"), Some("nick".to_owned()));
        assert_eq!(inf_field(&p, "DE"), Some("a description".to_owned()));
        assert_eq!(inf_field(&p, "XX"), None);
    }

    #[test]
    fn parse_qui() {
        let m = parse_adc_message("IQUI ABB NItestnick").unwrap();
        assert_eq!(m.command, "QUI");
    }

    #[test]
    fn parse_empty() {
        assert!(parse_adc_message("").is_none());
    }

    #[test]
    fn parse_padded() {
        let m = parse_adc_message("B MSG ABB hello").unwrap();
        assert_eq!(m.msg_type, AdcMsgType::Broadcast);
    }

    #[test]
    fn parse_emsg() {
        let m = parse_adc_message("EMSG ABCD EFGH hello\\sworld").unwrap();
        assert_eq!(m.command, "MSG");
        assert_eq!(m.sid, "ABCD");
    }

    #[test]
    fn parse_sch_result() {
        // Search result: SCH <sid> FNpath TO1234 TRabcd
        let m = parse_adc_message("BSCH ABCD FNpath/to/file.mp3 TO1234567 TRABCD1234").unwrap();
        assert_eq!(m.command, "SCH");
        assert_eq!(m.sid, "ABCD");
        assert_eq!(inf_field(&m.params, "FN"), Some("path/to/file.mp3".to_owned()));
        assert_eq!(inf_field(&m.params, "TO"), Some("1234567".to_owned()));
        assert_eq!(inf_field(&m.params, "TR"), Some("ABCD1234".to_owned()));
    }

    #[test]
    fn parse_igpa() {
        let m = parse_adc_message("IGPA ABCD").unwrap();
        assert_eq!(m.command, "GPA");
        assert_eq!(m.params, vec!["ABCD"]);
    }

    #[test]
    fn parse_ihal() {
        let m = parse_adc_message("IHAL").unwrap();
        assert_eq!(m.command, "HAL");
    }

    #[test]
    fn parse_hpong() {
        let m = parse_adc_message("HPONG").unwrap();
        assert_eq!(m.command, "PONG");
    }

    #[test]
    fn human_bytes_fmt() {
        assert_eq!(human_bytes(500), "500 B");
        assert_eq!(human_bytes(2048), "2.00 KiB");
        assert_eq!(human_bytes(5_242_880), "5.00 MiB");
        assert_eq!(human_bytes(1_073_741_824), "1.00 GiB");
    }

    #[test]
    fn proxy_guard_allows_valid_peer() {
        let peer = TrackedUser {
            sid: "ABCD".into(), nickname: "test".into(),
            description: None, share_size: None, client: None,
            ip4: Some("8.8.8.8".into()), port: Some(411),
        };
        match proxy_guard_check(Some(&peer), "ABCD", "/shared/file.txt") {
            GuardVerdict::Allow { .. } => {},
            GuardVerdict::Deny { reason } => panic!("Should allow: {reason}"),
        }
    }

    #[test]
    fn proxy_guard_denies_missing_peer() {
        match proxy_guard_check(None, "XXXX", "/file.txt") {
            GuardVerdict::Deny { .. } => {},
            GuardVerdict::Allow { .. } => panic!("Should deny unknown SID"),
        }
    }

    #[test]
    fn proxy_guard_denies_private_ip() {
        let peer = TrackedUser {
            sid: "ABCD".into(), nickname: "evil".into(),
            description: None, share_size: None, client: None,
            ip4: Some("192.168.1.1".into()), port: Some(411),
        };
        match proxy_guard_check(Some(&peer), "ABCD", "/file.txt") {
            GuardVerdict::Deny { .. } => {},
            GuardVerdict::Allow { .. } => panic!("Should deny private IP"),
        }
    }

    #[test]
    fn proxy_guard_denies_path_traversal() {
        let peer = TrackedUser {
            sid: "ABCD".into(), nickname: "evil".into(),
            description: None, share_size: None, client: None,
            ip4: Some("8.8.8.8".into()), port: Some(411),
        };
        match proxy_guard_check(Some(&peer), "ABCD", "/shared/../../../etc/passwd") {
            GuardVerdict::Deny { .. } => {},
            GuardVerdict::Allow { .. } => panic!("Should deny path traversal"),
        }
    }

    /// Tiger("") from the Tiger reference test vectors.
    #[test]
    fn tiger_matches_reference() {
        let h = tiger(&[b""]);
        let hex: String = h.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(hex, "3293AC630C13F0245F92BBB1766E16167A4E58492DDE73F3");
    }

    #[test]
    fn identity_cid_is_tiger_of_pid_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adc.pid");
        let a = Identity::load_or_create(&path).unwrap();
        assert_eq!((a.pid.len(), a.cid.len()), (39, 39));
        let pid = base32_decode(&a.pid).unwrap();
        assert_eq!(a.cid, base32_encode(&tiger(&[&pid])));
        let b = Identity::load_or_create(&path).unwrap();
        assert_eq!((a.pid, a.cid), (b.pid, b.cid));
    }

    #[test]
    fn base32_round_trips() {
        for data in [&b""[..], b"f", b"foobar", &[0xFFu8; 24]] {
            assert_eq!(base32_decode(&base32_encode(data)).unwrap(), data);
        }
        assert!(base32_decode("abc").is_none());
    }

    #[test]
    fn message_key_joins_type_and_command() {
        assert_eq!(parse_adc_message("ISID AAAB").unwrap().key(), "ISID");
        assert_eq!(parse_adc_message("DCTM AAAA BBBB ADC/1.0 4000 TOK1").unwrap().key(), "DCTM");
    }

    /// base32_encode must produce no padding for inputs whose bit-length
    /// is not a multiple of 5. 24 bytes → 192 bits → 38.4 groups →
    /// 39 chars, no `=` padding.
    #[test]
    fn base32_encode_no_padding() {
        let encoded = base32_encode(&[0u8; 24]);
        assert_eq!(encoded.len(), 39);
        assert!(!encoded.contains('='), "RFC 4648 base32 must not include padding");
    }

    #[test]
    fn rate_guard_limits_each_sender() {
        let mut g = RateGuard::new(Duration::from_secs(5), 3);
        let t0 = Instant::now();
        assert!((0..3).all(|_| g.allow_at("AAAA", t0)));
        assert!(!g.allow_at("AAAA", t0));
        assert!(g.allow_at("BBBB", t0));
        assert!(g.allow_at("AAAA", t0 + Duration::from_secs(5)));
    }
}