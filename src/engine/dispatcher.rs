//! Multi-protocol dispatcher.

use crate::config::ServerEntry;
use crate::core::command::Command;
use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
// Protocol imports are gated by cargo features. Each protocol module is
// only available when its feature is enabled. IRC is always available.
use crate::protocols::irc::{self, IrcCommand, IrcConfig};
#[cfg(feature = "adc")]
use crate::protocols::adc::{self, AdcCommand, AdcConfig};
#[cfg(feature = "discord")]
use crate::protocols::discord::{self, DiscordCommand, DiscordConfig};
#[cfg(feature = "matrix")]
use crate::protocols::matrix::{self, MatrixCommand, MatrixConfig};
#[cfg(feature = "stoat")]
use crate::protocols::stoat::{self, StoatCommand, StoatConfig};
#[cfg(feature = "dcts")]
use crate::protocols::dcts::{self, DctsCommand, DctsConfig};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

pub struct ProtocolHandle { pub protocol: ProtocolType, pub cmd_tx: mpsc::Sender<ProtocolCommand> }

#[derive(Debug)]
pub enum ProtocolCommand {
    Irc(IrcCommand),
    #[cfg(feature = "adc")]
    Adc(AdcCommand),
    #[cfg(feature = "matrix")]
    Matrix(MatrixCommand),
    #[cfg(feature = "discord")]
    Discord(DiscordCommand),
    #[cfg(feature = "stoat")]
    Stoat(StoatCommand),
    #[cfg(feature = "dcts")]
    Dcts(DctsCommand),
}

#[derive(Debug, Clone)]
pub enum DispatcherEvent {
    Message(ChatMessage),
    ProtocolConnected { protocol: ProtocolType, server: String },
    ProtocolDisconnected { protocol: ProtocolType, reason: String },
    /// One of several IRC networks was left.
    NetworkDisconnected { name: String },
    /// Emitted for local/UI-only events that need to bubble up to the UI layer.
    LocalEvent { name: String, data: String },
}

pub struct Dispatcher {
    handles: Vec<ProtocolHandle>,
    msg_rx: mpsc::Receiver<ChatMessage>,
    msg_tx: mpsc::Sender<ChatMessage>,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<DispatcherEvent>,
    protocol_channels: HashMap<ProtocolType, mpsc::Sender<ProtocolCommand>>,
    nickname: String,
    /// The current tab's source (channel name, query target, etc.), updated by the UI.
    pub current_tab_source: Option<String>,
    /// The current tab's protocol, so Msg/Me/etc. route correctly.
    pub current_tab_protocol: Option<ProtocolType>,
    /// Persisted Matrix tokens (homeserver → (user_id, device_id, access_token)).
    /// Passed in at construction so connect_matrix() can use them for session resume.
    matrix_tokens: HashMap<String, (String, String, String)>,
    /// Persisted Discord session tokens (instance → (session_id, sequence)).
    discord_tokens: HashMap<String, (Option<String>, Option<u64>)>,
    /// Configured server entries (for /connect to look up TLS/SASL/etc.).
    /// populated from `NaimConfig.servers` at construction time.
    pub server_entries: Vec<ServerEntry>,
    /// SOCKS5 proxy for IRC servers that do not name their own.
    irc_proxy: String,
    /// Shared flag: when false, IRC JOIN/PART/QUIT/KICK notices are suppressed.
    /// Toggled by Ctrl-V in the UI.
    pub show_join_quit: Arc<AtomicBool>,
    /// Real name sent to IRC servers (`[global] realname`).
    realname: Option<String>,
    /// The IRC connections by network, the latest last.
    irc: Vec<(String, mpsc::Sender<ProtocolCommand>)>,
    /// The IRC network of the current window.
    current_tab_network: Option<String>,
    /// Where IRC connections report DCC transfers (the UI's transfer list).
    dcc_tx: Option<mpsc::UnboundedSender<crate::protocols::DccEvent>>,
    /// Folder for ADC downloads (`[transfers] download_dir`).
    download_dir: std::path::PathBuf,
}

impl Dispatcher {
    pub fn new(cmd_rx: mpsc::Receiver<Command>, event_tx: mpsc::Sender<DispatcherEvent>, nickname: String) -> Self {
        let (msg_tx, msg_rx) = mpsc::channel(512);
        Self {
            handles: Vec::new(),
            msg_rx,
            msg_tx,
            cmd_rx,
            event_tx,
            protocol_channels: HashMap::new(),
            nickname,
            current_tab_source: None,
            current_tab_protocol: None,
            matrix_tokens: HashMap::new(),
            discord_tokens: HashMap::new(),
            server_entries: Vec::new(),
            irc_proxy: String::new(),
            show_join_quit: Arc::new(AtomicBool::new(true)),
            dcc_tx: None,
            download_dir: crate::config::TransferConfig::default().download_path(),
            realname: None,
            irc: Vec::new(),
            current_tab_network: None,
        }
    }

    /// Set persisted Matrix tokens (call once at startup after loading from disk).
    pub fn set_matrix_tokens(&mut self, tokens: HashMap<String, (String, String, String)>) {
        self.matrix_tokens = tokens;
    }

    /// Set persisted Discord session tokens (call once at startup).
    pub fn set_discord_tokens(&mut self, tokens: HashMap<String, (Option<String>, Option<u64>)>) {
        self.discord_tokens = tokens;
    }

    /// set the configured server entries (call once at startup).
    pub fn set_server_entries(&mut self, entries: Vec<ServerEntry>) {
        self.server_entries = entries;
    }
    /// Route DCC transfer events from IRC connections made after this call.
    pub fn set_dcc_events(&mut self, tx: mpsc::UnboundedSender<crate::protocols::DccEvent>) {
        self.dcc_tx = Some(tx);
    }
    /// Real name for IRC connections made after this call.
    pub fn set_realname(&mut self, name: &str) {
        self.realname = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
    }
    /// Tell the user something in the window they are looking at, or Status.
    async fn report_error(&self, protocol: ProtocolType, text: &str) {
        let msg = ChatMessage::error(protocol, &self.current_channel(), text);
        let _ = self.event_tx.send(DispatcherEvent::Message(msg)).await;
    }
    /// SOCKS5 proxy for IRC (`irc_proxy` in the config; empty for none).
    pub fn set_irc_proxy(&mut self, proxy: &str) {
        self.irc_proxy = proxy.to_owned();
    }
    /// Folder ADC downloads are saved to.
    pub fn set_download_dir(&mut self, dir: std::path::PathBuf) {
        self.download_dir = dir;
    }
    pub fn message_sender(&self) -> mpsc::Sender<ChatMessage> { self.msg_tx.clone() }

    /// Dispatch an IRC-specific command. Guard: silently skip if IRC is not connected.
    /// Thin wrapper over `send_to_protocol` to keep the ~20 IRC command arms concise.
    async fn send_irc(&self, mut cmd: IrcCommand) {
        let named = self.take_network(&mut cmd);
        let network = named.as_ref().or(self.current_tab_network.as_ref());
        let link = match network {
            Some(n) => self.irc.iter().rfind(|(name, _)| name == n),
            None => self.irc.last(),
        };
        let sent = match link {
            Some((_, tx)) => tx.send(ProtocolCommand::Irc(cmd)).await.is_ok(),
            None => false,
        };
        if !sent {
            // Never to another network than the one meant.
            let what = network.map_or("IRC", String::as_str);
            self.report_error(ProtocolType::Irc, &format!("Not sent: {what} is not connected (see /connect)")).await;
        }
    }

    /// "#rust@oftc" names a channel and its network. Take the network off the
    /// targets of `cmd` and return it.
    fn take_network(&self, cmd: &mut IrcCommand) -> Option<String> {
        use IrcCommand as C;
        let names = || self.irc.iter().map(|(n, _)| n).chain(self.server_entries.iter()
            .filter(|e| e.protocol == ProtocolType::Irc).map(|e| &e.name));
        let mut found = None;
        let mut strip = |target: &mut String| {
            // "/join #a@oftc key"
            let (first, rest) = target.split_once(' ').map_or((target.as_str(), None), |(a, b)| (a, Some(b)));
            let hit = names().find_map(|n| {
                let bare = first.strip_suffix(n.as_str())?.strip_suffix('@')?;
                (!bare.is_empty()).then(|| (bare.to_owned(), n.clone()))
            });
            if let Some((bare, network)) = hit {
                *target = rest.map_or(bare.clone(), |r| format!("{bare} {r}"));
                found = Some(network);
            }
        };
        match cmd {
            C::Join(t) | C::Msg { target: t, .. } | C::Me { target: t, .. } | C::Mode { target: t, .. }
            | C::Whois { target: t } | C::Ctcp { target: t, .. } | C::Notice { target: t, .. }
            | C::Op { channel: t, .. } | C::Deop { channel: t, .. } | C::Kick { channel: t, .. }
            | C::Invite { channel: t, .. } | C::DccSend { nick: t, .. } => strip(t),
            C::Part(Some(t)) | C::Names(Some(t)) | C::Who { target: Some(t) } | C::List { channel: Some(t) }
            | C::Topic { channel: Some(t), .. } => strip(t),
            _ => {}
        }
        found
    }

    /// Helper: get the current channel for commands that need a channel context.
    fn current_channel(&self) -> String {
        self.current_tab_source.clone().unwrap_or_default()
    }

    pub async fn connect(&mut self, protocol: ProtocolType, server: &str) -> anyhow::Result<()> {
        match protocol {
            ProtocolType::Irc => self.connect_irc(server).await,
            #[cfg(feature = "adc")]
            ProtocolType::Adc => self.connect_adc(server).await,
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => self.connect_matrix(server).await,
            #[cfg(feature = "discord")]
            ProtocolType::Discord => self.connect_discord(server).await,
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => self.connect_stoat(server).await,
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => self.connect_dcts(server).await,
        }
    }

    /// Quit one IRC network, or all of them. Returns the names of those left.
    async fn leave_irc(&mut self, network: Option<&str>) -> Vec<String> {
        let mut left = Vec::new();
        for (name, tx) in std::mem::take(&mut self.irc) {
            if network.is_none_or(|n| n.eq_ignore_ascii_case(&name)) {
                let _ = tx.send(Self::quit_for(ProtocolType::Irc)).await;
                left.push(name);
            } else {
                self.irc.push((name, tx));
            }
        }
        left
    }

    async fn connect_irc(&mut self, server: &str) -> anyhow::Result<()> {
        // Connecting again replaces the connection.
        self.leave_irc(Some(server)).await;
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (irc_cmd_tx, irc_cmd_rx) = mpsc::channel::<IrcCommand>(64);
        // Demux: ProtocolCommand -> IrcCommand. Break when the protocol
        // backend dies so this task doesn't leak forever swallowing every
        // subsequent command silently.
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Irc(cmd)) = proto_rx.recv().await {
                if irc_cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        // The user-supplied `server` argument (e.g. "libera") is the
        // network name we want shown in the tab. The resolved `host` below
        // is the actual TCP hostname (e.g. "irc.libera.chat"). We capture
        // the network name here, before the entry-lookup block, so it's
        // preserved even when the ServerEntry's address differs.
        let network_name = server.to_owned();
        // parse server string as host[:port], default port 6697 with TLS,
        // 6667 without. If the server string matches a configured ServerEntry,
        // use its TLS/SASL/password/auto_join settings.
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let nickname = entry.as_ref().and_then(|e| e.nickname.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| self.nickname.clone());
        let username = entry.as_ref().and_then(|e| e.extra.get("username")).cloned();
        // In [servers.extra] too, where a server's other IRC options are.
        let option = |key: &str| entry.as_ref().and_then(|e| e.extra.get(key)).cloned();
        let own_proxy = entry.as_ref().and_then(|e| e.proxy.clone()).or_else(|| option("proxy"));
        // A mistake here must not end in a connection without the proxy.
        let proxy = match own_proxy.unwrap_or_else(|| self.irc_proxy.clone()).as_str() {
            "" | "none" => None,
            p => Some(p.parse::<crate::protocols::socks::Proxy>()?),
        };
        let history = entry.as_ref().and_then(|e| e.history).or_else(|| option("history")?.parse().ok()).unwrap_or(100);
        let dcc_ip = entry.as_ref().and_then(|e| e.extra.get("dcc_ip")).and_then(|s| s.parse().ok());
        let (host, port, use_tls, password, channels, client_cert, client_key,
             sasl_mechanism, sasl_username, sasl_password, sasl_client_cert, auto_reconnect) = if let Some(e) = entry {
            let (h, p) = split_host_port(&e.address, if e.tls { 6697 } else { 6667 });
            let sasl_mech = e.extra.get("sasl_mechanism")
                .map(|s| match s.to_lowercase().as_str() {
                    "plain" => irc::SaslMechanism::Plain,
                    "external" => irc::SaslMechanism::External,
                    _ => irc::SaslMechanism::Plain,
                });
            let sasl_username = e.extra.get("sasl_username").cloned();
            let sasl_password = e.extra.get("sasl_password").cloned().or_else(|| e.password.clone());
            let client_cert = e.extra.get("client_cert").cloned();
            let client_key = e.extra.get("client_key").cloned();
            let sasl_client_cert = e.extra.get("sasl_client_cert").cloned();
            (h, p, e.tls, e.password, e.auto_join, client_cert, client_key,
             sasl_mech, sasl_username, sasl_password, sasl_client_cert, e.auto_reconnect)
        } else {
            let (h, p) = split_host_port(server, 6667);
            // Heuristic: standard TLS port 6697 implies TLS; 6667 stays plain.
            let use_tls = p == 6697;
            (h, p, use_tls, None, Vec::new(), None, None, None, None, None, None, true)
        };
        // Everything from this connection carries the network's name.
        let (net_tx, mut net_rx) = mpsc::channel::<ChatMessage>(64);
        let (all, name) = (self.msg_tx.clone(), server.to_owned());
        tokio::spawn(async move {
            while let Some(m) = net_rx.recv().await {
                if all.send(m.on_network(Some(&name))).await.is_err() { break; }
            }
        });
        let config = IrcConfig {
            server: host, network_name, port, nickname, ui_nick: self.nickname.clone(),
            username, realname: self.realname.clone(), password,
            use_tls, channels,
            tx: net_tx.clone(),
            client_cert, client_key,
            sasl_mechanism, sasl_username, sasl_password,
            sasl_client_cert,
            auto_reconnect,
            transfer_tx: self.dcc_tx.clone(),
            dcc_ip,
            proxy,
            history,
            show_join_quit: self.show_join_quit.clone(),
        };
        let server_owned = server.to_owned();
        let tx = net_tx;
        tokio::spawn(async move {
            let last = match irc::run_irc(config, irc_cmd_rx).await {
                Ok(()) => { info!(%server_owned, "IRC closed"); ChatMessage::notice(ProtocolType::Irc, &server_owned, "Connection closed") }
                Err(e) => { error!(%server_owned, %e, "IRC error"); ChatMessage::error(ProtocolType::Irc, &server_owned, &format!("Connection failed: {e}")) }
            };
            let _ = tx.send(last).await;
        });
        self.irc.push((server.to_owned(), proto_tx));
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Irc, server: server.to_owned() }).await;
        Ok(())
    }

    #[cfg(feature = "adc")]
    async fn connect_adc(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (adc_cmd_tx, adc_cmd_rx) = mpsc::channel::<AdcCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Adc(cmd)) = proto_rx.recv().await {
                if adc_cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        // Look up ServerEntry for ADC-specific config (password, description).
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let (hub_host, hub_port, nickname, description, password) = if let Some(e) = &entry {
            let (h, p) = split_host_port(&e.address, 411);
            let nick = e.nickname.clone().unwrap_or_else(|| self.nickname.clone());
            let desc = e.extra.get("description").cloned();
            let pw = e.password.clone();
            (h, p, nick, desc, pw)
        } else {
            let parts: Vec<&str> = server.splitn(2, ':').collect();
            let h = parts.first().copied().unwrap_or(server).to_owned();
            let p = parts.get(1).and_then(|p| p.parse().ok()).unwrap_or(411);
            (h, p, self.nickname.clone(), None, None)
        };
        let config = AdcConfig {
            hub_host, hub_port, nickname,
            description,
            password,
            client_tag: Some(concat!("nirc-rs/", env!("CARGO_PKG_VERSION")).to_owned()),
            download_dir: self.download_dir.clone(),
            tx: self.msg_tx.clone(),
        };
        let server_owned = server.to_owned();
        let tx = self.msg_tx.clone();
        tokio::spawn(async move { if let Err(e) = adc::run_adc(config, adc_cmd_rx).await { error!(%server_owned, %e, "ADC error"); let _ = tx.send(ChatMessage::error(ProtocolType::Adc, &server_owned, &format!("Connection failed: {e}"))).await; } });
        self.protocol_channels.insert(ProtocolType::Adc, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Adc, cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Adc, server: server.to_owned() }).await;
        Ok(())
    }

    #[cfg(feature = "matrix")]
    async fn connect_matrix(&mut self, homeserver: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (matrix_cmd_tx, matrix_cmd_rx) = mpsc::channel::<MatrixCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Matrix(cmd)) = proto_rx.recv().await {
                if matrix_cmd_tx.send(cmd).await.is_err() { break; }
            }
        });

        // Look up ServerEntry for Matrix-specific config (user_id, password,
        // device_id, e2ee_passphrase, access_token, etc.) via the extra map.
        // The lookup matches either the entry's `name` (e.g. "matrix") or its
        // `address` (e.g. "https://matrix.org"), so the user can `/connect matrix`
        // or `/connect https://matrix.org` interchangeably.
        let entry = self
            .server_entries
            .iter()
            .find(|e| e.name == homeserver || e.address == homeserver)
            .cloned();
        let mut config = if let Some(ref entry) = entry {
            crate::config::matrix_config_from_entry(entry, &self.nickname, &self.msg_tx)
        } else {
            // No config entry — construct minimal config from the homeserver URL.
            // The user will need to `/matrix login` (or set an access_token) manually.
            MatrixConfig {
                homeserver: homeserver.to_owned(),
                user_id: format!(
                    "@{}:{}",
                    self.nickname,
                    homeserver
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                ),
                password: String::new(),
                device_id: None,
                device_name: Some("nirc-rs".to_owned()),
                tx: self.msg_tx.clone(),
                access_token: None,
                sso: false,
                e2ee_passphrase: None,
                data_dir: dirs::data_dir().map(|d| d.join("nirc").join("matrix")),
            }
        };

        // If no access_token in config, check our persisted token map.
        // This enables session resume across restarts without storing tokens in
        // the user's config.toml (which would be a security concern).
        if config.access_token.is_none() {
            if let Some((uid, did, tok)) = self.matrix_tokens.get(homeserver) {
                info!(%homeserver, user_id = %uid, "Using persisted Matrix token for session resume");
                config.access_token = Some(tok.clone());
                if config.device_id.is_none() && !did.is_empty() {
                    config.device_id = Some(did.clone());
                }
                if config.user_id.is_empty() || config.user_id.starts_with("@nirc:") {
                    config.user_id = uid.clone();
                }
            }
        }

        // Auto-join rooms from config entry's auto_join list.
        let auto_join_rooms: Vec<String> = entry
            .as_ref()
            .and_then(|e| if e.auto_join.is_empty() { None } else { Some(e.auto_join.clone()) })
            .unwrap_or_default();

        let server_owned = homeserver.to_owned();
        // matrix-sdk-crypto types are not `Send`, so we can't use
        // tokio::spawn (which requires Send). Instead, spawn a dedicated OS
        // thread with a current-thread tokio runtime + LocalSet.
        std::thread::Builder::new()
            .name(format!("matrix-{}", server_owned))
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        error!(%server_owned, %e, "Failed to build Matrix runtime");
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, async move {
                    match matrix::run_matrix(config, matrix_cmd_rx).await {
                        Ok(()) => info!(%server_owned, "Matrix closed"),
                        Err(e) => error!(%server_owned, %e, "Matrix error"),
                    }
                });
            })
            .map_err(|e| anyhow::anyhow!("Failed to spawn Matrix thread: {}", e))?;
        self.protocol_channels.insert(ProtocolType::Matrix, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Matrix, cmd_tx: proto_tx.clone() });

        // Send auto-join commands after the thread is running.
        for room in &auto_join_rooms {
            let _ = proto_tx.send(ProtocolCommand::Matrix(
                MatrixCommand::JoinRoom { room_id_or_alias: room.clone() }
            )).await;
        }

        let _ = self
            .event_tx
            .send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Matrix, server: homeserver.to_owned() })
            .await;
        Ok(())
    }

    /// Connect Stoat (stoat.chat or a self-hosted instance). Server entry
    /// keys: `api_base` (default the public instance), and `bot_token` or
    /// `session_token`.
    #[cfg(feature = "stoat")]
    async fn connect_stoat(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<StoatCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Stoat(cmd)) = proto_rx.recv().await {
                if cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let extra = |k: &str| entry.as_ref().and_then(|e| e.extra.get(k).cloned()).filter(|v| !v.is_empty());
        let api_base = extra("api_base").unwrap_or_else(|| stoat::DEFAULT_API_BASE.to_owned());
        let (token, bot) = match (extra("bot_token"), extra("session_token")) {
            (Some(t), _) => (t, true),
            (None, Some(t)) => (t, false),
            (None, None) => anyhow::bail!("server {server}: set bot_token or session_token for Stoat"),
        };
        let config = StoatConfig { api_base, token, bot, tx: self.msg_tx.clone() };
        let srv = server.to_owned();
        let tx = self.msg_tx.clone();
        tokio::spawn(async move { if let Err(e) = stoat::run_stoat(config, cmd_rx).await { error!(%srv, %e, "Stoat error"); let _ = tx.send(ChatMessage::error(ProtocolType::Stoat, "Status", &format!("Connection failed: {e}"))).await; } });
        self.protocol_channels.insert(ProtocolType::Stoat, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Stoat, cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Stoat, server: server.to_owned() }).await;
        Ok(())
    }

    /// Connect a DCTS server. Server entry: `address` (URL or host:port,
    /// `tls` for wss), `nickname` (display name), `password`, `auto_join`;
    /// extra keys `login_name` (default the nickname), `group` (default
    /// `0`), `register` (create the account), `member_id` and `token`.
    #[cfg(feature = "dcts")]
    async fn connect_dcts(&mut self, server: &str) -> anyhow::Result<()> {
        let entry = self
            .server_entries
            .iter()
            .find(|e| e.name == server || e.address == server)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no [[servers]] entry named {server}: DCTS needs a login name and password"))?;
        let extra = |k: &str| entry.extra.get(k).cloned().filter(|v| !v.is_empty());
        let display_name = entry.nickname.clone().unwrap_or_else(|| self.nickname.clone());
        let login_name = extra("login_name").unwrap_or_else(|| display_name.clone());
        let config = DctsConfig {
            address: entry.address.clone(),
            tls: entry.tls,
            login_name,
            password: entry.password.clone().filter(|p| !p.is_empty()).or_else(|| extra("password")),
            display_name,
            register: extra("register").is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1"),
            group: extra("group").unwrap_or_else(|| "0".to_owned()),
            member_id: extra("member_id"),
            token: extra("token"),
            auto_join: entry.auto_join.clone(),
            tx: self.msg_tx.clone(),
        };
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<DctsCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Dcts(cmd)) = proto_rx.recv().await {
                if cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        let srv = server.to_owned();
        let tx = self.msg_tx.clone();
        tokio::spawn(async move {
            match dcts::run_dcts(config, cmd_rx).await {
                Ok(()) => info!(%srv, "DCTS disconnected"),
                Err(e) => {
                    error!(%srv, %e, "DCTS error");
                    let _ = tx.send(ChatMessage::error(ProtocolType::Dcts, "Status", &e.to_string())).await;
                }
            }
        });
        self.protocol_channels.insert(ProtocolType::Dcts, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Dcts, cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Dcts, server: server.to_owned() }).await;
        Ok(())
    }

    #[cfg(feature = "discord")]
    async fn connect_discord(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (dsc_cmd_tx, dsc_cmd_rx) = mpsc::channel::<DiscordCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Discord(cmd)) = proto_rx.recv().await {
                if dsc_cmd_tx.send(cmd).await.is_err() { break; }
            }
        });

        // Look up ServerEntry for Discord-specific config.
        let entry = self.server_entries.iter()
            .find(|e| e.name == server || e.address == server).cloned();

        let api_base = entry.as_ref()
            .and_then(|e| e.extra.get("api_base").cloned())
            .unwrap_or_else(|| "https://discord.com/api/v10".to_owned());
        let bot_token = entry.as_ref()
            .and_then(|e| e.extra.get("bot_token").cloned())
            .unwrap_or_default();
        let session_id = entry.as_ref()
            .and_then(|e| e.extra.get("session_id").cloned())
            .or_else(|| self.discord_tokens.get(server).and_then(|t| t.0.clone()));
        let sequence = entry.as_ref()
            .and_then(|e| e.extra.get("sequence").and_then(|s| s.parse::<u64>().ok()))
            .or_else(|| self.discord_tokens.get(server).and_then(|t| t.1));

        let config = DiscordConfig {
            api_base,
            bot_token,
            session_id,
            sequence,
            tx: self.msg_tx.clone(),
        };

        let server_owned = server.to_owned();
        tokio::spawn(async move {
            match discord::run_discord(config, dsc_cmd_rx).await {
                Ok(()) => info!(%server_owned, "Discord disconnected"),
                Err(e) => error!(%server_owned, %e, "Discord error"),
            }
        });

        self.protocol_channels.insert(ProtocolType::Discord, proto_tx.clone());
        self.handles.push(ProtocolHandle {
            protocol: ProtocolType::Discord,
            cmd_tx: proto_tx,
        });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected {
            protocol: ProtocolType::Discord,
            server: server.to_owned(),
        }).await;
        Ok(())
    }

    async fn handle_command(&mut self, cmd: Command) {
        match cmd {
            // --- Existing commands ---
            Command::Connect { protocol, server } => {
                self.current_tab_protocol = Some(protocol);
                if let Err(e) = self.connect(protocol, &server).await {
                    self.report_error(protocol, &format!("Cannot connect to {server}: {e}")).await;
                }
            }
            Command::Disconnect { protocol } => {
                let mut protocols: Vec<ProtocolType> = match protocol {
                    Some(p) => vec![p],
                    None => self.handles.iter().map(|h| h.protocol).chain(self.irc.first().map(|_| ProtocolType::Irc)).collect(),
                };
                protocols.dedup();
                for proto in protocols {
                    if proto == ProtocolType::Irc { self.leave_irc(None).await; }
                    for h in self.handles.iter().filter(|h| h.protocol == proto) {
                        let _ = h.cmd_tx.send(Self::quit_for(proto)).await;
                    }
                    // Later commands must not go to a connection that is gone.
                    self.handles.retain(|h| h.protocol != proto);
                    self.protocol_channels.remove(&proto);
                    let _ = self.event_tx.send(DispatcherEvent::ProtocolDisconnected {
                        protocol: proto,
                        reason: "Disconnected by user".to_owned(),
                    }).await;
                }
            }
            Command::DisconnectNetwork { name } => {
                let left = self.leave_irc(Some(&name)).await;
                if left.is_empty() {
                    self.report_error(ProtocolType::Irc, &format!("Not connected to {name}")).await;
                }
                for name in left {
                    let _ = self.event_tx.send(DispatcherEvent::NetworkDisconnected { name }).await;
                }
                if self.irc.is_empty() && !self.handles.iter().any(|h| h.protocol == ProtocolType::Irc) {
                    let _ = self.event_tx.send(DispatcherEvent::ProtocolDisconnected {
                        protocol: ProtocolType::Irc, reason: "Disconnected by user".to_owned(),
                    }).await;
                }
            }
            // Done in the UI.
            Command::Network { .. } | Command::Search { .. } | Command::Art { .. } => {}
            Command::Join { channel } => {
                // Step-down dispatch: Matrix room aliases start with '!' or '#',
                // and only when the current tab is Matrix. Everything else routes
                // to IRC. Single decision point — no nested if-let.
                #[cfg(feature = "matrix")]
                let routes_to_matrix = channel.starts_with('!')
                    || (channel.starts_with('#')
                        && self.current_tab_protocol == Some(ProtocolType::Matrix));
                #[cfg(not(feature = "matrix"))]
                let routes_to_matrix = false;
                if routes_to_matrix {
                    #[cfg(feature = "matrix")]
                    {
                        self.send_to_protocol(ProtocolType::Matrix, move |_|
                            ProtocolCommand::Matrix(MatrixCommand::JoinRoom { room_id_or_alias: channel })
                        ).await;
                    }
                } else {
                    self.send_irc(IrcCommand::Join(channel)).await;
                }
            }
            Command::Part { channel } => {
                // Step-down dispatch: Matrix uses LeaveRoom with a room ID;
                // IRC uses Part with a channel name. The current tab protocol
                // selects the backend.
                #[cfg(feature = "matrix")]
                let is_matrix = self.current_tab_protocol == Some(ProtocolType::Matrix);
                #[cfg(not(feature = "matrix"))]
                let is_matrix = false;
                if is_matrix {
                    #[cfg(feature = "matrix")]
                    {
                        let room_id = self.current_channel();
                        if !room_id.is_empty() {
                            self.send_to_protocol(ProtocolType::Matrix, move |_|
                                ProtocolCommand::Matrix(MatrixCommand::LeaveRoom { room_id })
                            ).await;
                        }
                    }
                } else {
                    self.send_irc(IrcCommand::Part(channel.or_else(|| Some(self.current_channel()).filter(|c| c.starts_with('#'))))).await;
                }
            }
            Command::Msg { target, body } => {
                // Resolve protocol from tab ID prefix ("TAG:source") or current tab context.
                // Build the tag map at runtime from the enabled protocols.
                let tag_map: &[(&str, ProtocolType)] = &[
                    ("IRC", ProtocolType::Irc),
                    #[cfg(feature = "matrix")]
                    ("Mtx", ProtocolType::Matrix),
                    #[cfg(feature = "adc")]
                    ("ADC", ProtocolType::Adc),
                    #[cfg(feature = "discord")]
                    ("Dsc", ProtocolType::Discord),
                    #[cfg(feature = "stoat")]
                    ("Sto", ProtocolType::Stoat),
                    #[cfg(feature = "dcts")]
                    ("Dct", ProtocolType::Dcts),
                ];
                // Split on the first ':' to separate the protocol tag from the
                // real target. The real target is what gets sent to the protocol
                // backend (e.g. "#foo" for IRC, not "IRC:#foo"). Without this
                // strip, IRC would receive `PRIVMSG IRC:#foo :body` which the
                // server rejects as an invalid channel name.
                let (target_proto, real_target) = match target.split_once(':') {
                    Some((prefix, rest)) => {
                        let proto = tag_map.iter()
                            .find(|(t, _)| *t == prefix)
                            .map(|(_, p)| *p);
                        (proto, rest.to_owned())
                    }
                    None => (None, target.clone()),
                };
                let proto = target_proto
                    .or(self.current_tab_protocol)
                    .unwrap_or(ProtocolType::Irc);
                let target = real_target;
                let body = body.clone();
                self.send_to_protocol(proto, move |prot| match prot {
                    ProtocolType::Irc => ProtocolCommand::Irc(IrcCommand::Msg { target: target.clone(), body: body.clone() }),
                    #[cfg(feature = "matrix")]
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Msg { room_id: target.clone(), body: body.clone() }),
                    #[cfg(feature = "adc")]
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: body.clone() }),
                    #[cfg(feature = "discord")]
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                    #[cfg(feature = "stoat")]
                    ProtocolType::Stoat => ProtocolCommand::Stoat(StoatCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                    #[cfg(feature = "dcts")]
                    ProtocolType::Dcts => ProtocolCommand::Dcts(DctsCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                }).await;
            }
            Command::Me { body } => {
                // Route /me to whichever protocol owns the active tab.
                let target = self.current_channel();
                let body = body.clone();
                #[cfg(feature = "adc")]
                let nickname = self.nickname.clone();
                self.send_to_current_protocol(move |prot| match prot {
                    ProtocolType::Irc => ProtocolCommand::Irc(IrcCommand::Me { target: target.clone(), body: body.clone() }),
                    #[cfg(feature = "matrix")]
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Emote { room_id: target.clone(), body }),
                    #[cfg(feature = "discord")]
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Emote { channel_id: target.clone(), body }),
                    #[cfg(feature = "stoat")]
                    ProtocolType::Stoat => ProtocolCommand::Stoat(StoatCommand::Emote { channel_id: target.clone(), body }),
                    #[cfg(feature = "dcts")]
                    ProtocolType::Dcts => ProtocolCommand::Dcts(DctsCommand::Emote { channel_id: target.clone(), body }),
                    #[cfg(feature = "adc")]
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: format!("* {} {}", nickname, body) }),
                }).await;
            }
            Command::Names { channel } => { self.send_irc(IrcCommand::Names(channel)).await; }
            Command::Topic { channel, topic } => { self.send_irc(IrcCommand::Topic { channel, topic }).await; }
            Command::Quit { reason } => {
                // Broadcast quit to all connected protocol handles.
                // Step-down: resolve quit command per protocol via match, not enum index.
                let quit_reason = reason.unwrap_or_else(|| "User quit".to_owned());
                self.leave_irc(None).await;
                for handle in &self.handles {
                    let _ = handle.cmd_tx.send(Self::quit_for(handle.protocol)).await;
                }
                let _ = self.event_tx.send(DispatcherEvent::ProtocolDisconnected {
                    protocol: ProtocolType::Irc,
                    reason: quit_reason,
                }).await;
            }

            // --- New naim-style commands ---

            // Window management (purely local/UI events)
            Command::Jump { target } => {
                let data = target.unwrap_or_default();
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "jump".to_owned(), data }).await;
            }
            Command::JumpBack => {
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "jumpback".to_owned(), data: String::new() }).await;
            }
            Command::Close { target } => {
                // Step-down: if the target is a channel, send PART to IRC first,
                // then emit a local close event regardless. The PART is best-effort.
                let close_target = target.as_deref().unwrap_or_else(|| self.current_tab_source.as_deref().unwrap_or(""));
                if close_target.starts_with('#') {
                    self.send_irc(IrcCommand::Part(Some(close_target.to_owned()))).await;
                }
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "close".to_owned(), data: close_target.to_owned() }).await;
            }
            Command::Open { name } => {
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "open".to_owned(), data: name }).await;
            }

            // IRC channel operations
            Command::Op { nick } => {
                let channel = self.current_channel();
                if !channel.is_empty() { self.send_irc(IrcCommand::Op { channel, nick }).await; }
            }
            Command::Deop { nick } => {
                let channel = self.current_channel();
                if !channel.is_empty() { self.send_irc(IrcCommand::Deop { channel, nick }).await; }
            }
            Command::Kick { nick, reason } => {
                let channel = self.current_channel();
                if !channel.is_empty() { self.send_irc(IrcCommand::Kick { channel, nick, reason }).await; }
            }
            Command::Invite { nick, channel } => {
                let ch = channel.unwrap_or_else(|| self.current_channel());
                if !ch.is_empty() { self.send_irc(IrcCommand::Invite { nick, channel: ch }).await; }
            }
            Command::Mode { target, mode, params } => { self.send_irc(IrcCommand::Mode { target, mode, params }).await; }
            Command::Who { target } => { self.send_irc(IrcCommand::Who { target }).await; }
            Command::List { channel } => { self.send_irc(IrcCommand::List { channel }).await; }

            // IRC user operations
            Command::Nick { new_nick } => {
                if self.irc.is_empty() { self.nickname.clone_from(&new_nick); }
                self.send_irc(IrcCommand::Nick { new_nick }).await;
            }
            Command::Away { message } => { self.send_irc(IrcCommand::Away { message }).await; }
            Command::Whois { target } => { self.send_irc(IrcCommand::Whois { target }).await; }
            Command::Ctcp { target, request, message } => {
                let req = request.unwrap_or_else(|| "VERSION".to_owned());
                self.send_irc(IrcCommand::Ctcp { target, request: req, message }).await;
            }
            Command::Notice { target, message } => { self.send_irc(IrcCommand::Notice { target, message }).await; }
            Command::Raw { line } => { self.send_irc(IrcCommand::Raw { line }).await; }

            // --- operator commands ---
            Command::Oper { name, password } => { self.send_irc(IrcCommand::Oper { name, password }).await; }
            Command::Kill { nick, reason } => { self.send_irc(IrcCommand::Kill { nick, reason }).await; }
            Command::Kline { mask, duration, reason } => { self.send_irc(IrcCommand::Kline { mask, duration, reason }).await; }
            Command::Unkline { mask } => { self.send_irc(IrcCommand::Unkline { mask }).await; }
            Command::Wallops { message } => { self.send_irc(IrcCommand::Wallops { message }).await; }

            // ─── Monitor/Watch commands ──────────────────────────────
            Command::Watch { subcmd, targets } => {
                self.send_irc(IrcCommand::Monitor { subcmd, targets }).await;
            }

            // --- utility commands (handled locally in UI; dispatcher no-op) ---
            Command::Set { .. } | Command::Get { .. }
            | Command::Alias { .. } | Command::Unalias { .. }
            | Command::Bind { .. } | Command::Unbind { .. }
            | Command::Eval { .. } | Command::Source { .. }
            | Command::Load { .. } => {}

            // --- window management commands (handled locally in UI) ---
            Command::Win { .. } | Command::WinList | Command::WinNew
            | Command::WinClose { .. } | Command::WinName { .. } => {}

            // Ignore lists live in the UI; the UI filters incoming messages.
            Command::Ignore { target } => {
                let data = target.unwrap_or_default();
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "ignore".to_owned(), data }).await;
            }
            Command::Unblock { target } => {
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "unblock".to_owned(), data: target }).await;
            }

            // General
            Command::Say { message } => {
                // Route /say to the active tab's protocol. Guard: skip empty target.
                let target = self.current_channel();
                if target.is_empty() { return; }
                let msg = message.clone();
                self.send_to_current_protocol(move |prot| match prot {
                    ProtocolType::Irc => ProtocolCommand::Irc(IrcCommand::Msg { target: target.clone(), body: msg.clone() }),
                    #[cfg(feature = "matrix")]
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Msg { room_id: target.clone(), body: msg.clone() }),
                    #[cfg(feature = "adc")]
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: msg.clone() }),
                    #[cfg(feature = "discord")]
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                    #[cfg(feature = "stoat")]
                    ProtocolType::Stoat => ProtocolCommand::Stoat(StoatCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                    #[cfg(feature = "dcts")]
                    ProtocolType::Dcts => ProtocolCommand::Dcts(DctsCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                }).await;
            }
            Command::Echo { message } => {
                // Create a notice message and send through the message channel
                let source = self.current_channel();
                let _ = self.msg_tx.send(ChatMessage::notice(ProtocolType::Irc, &source, &message)).await;
            }
            Command::ClearAll => {
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "clearall".to_owned(), data: String::new() }).await;
            }
            Command::Save => {
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "save".to_owned(), data: String::new() }).await;
            }

            // UI
            Command::Winlist { visibility } => {
                let data = visibility.unwrap_or_default();
                let _ = self.event_tx.send(DispatcherEvent::LocalEvent { name: "winlist".to_owned(), data }).await;
            }

            // Connection management
            Command::NewConn { label, protocol } => {
                let proto_type = protocol.as_deref().and_then(|p| p.parse::<ProtocolType>().ok());
                if let (Some(_label), Some(pt)) = (&label, proto_type) {
                    // Emit a local event; the UI handles prompting for server details.
                    let _ = self.event_tx.send(DispatcherEvent::LocalEvent {
                        name: "newconn".to_owned(),
                        data: format!("{}:{}", pt.tag(), _label),
                    }).await;
                }
            }
            Command::Server { server, port } => {
                if let Some(server_addr) = server {
                    // If port is specified, append it; otherwise use default
                    let addr = match port {
                        Some(p) => format!("{}:{}", server_addr, p),
                        None => server_addr,
                    };
                    // Attempt to connect via IRC by default
                    if let Err(e) = self.connect(ProtocolType::Irc, &addr).await {
                        debug!(%e, "Server connect failed");
                    }
                }
            }

            // Commands that are no-ops at the dispatcher level (handled elsewhere)
            // File transfers: main validates /sendfile and /acceptfile and
            // forwards these resolved forms.
            Command::DccOffer { target, path, transfer_id } => {
                self.send_to_protocol(ProtocolType::Irc, |_| ProtocolCommand::Irc(IrcCommand::DccSend {
                    nick: target, filepath: path, transfer_id,
                })).await;
            }
            Command::AcceptFile { transfer_id, save_path } => {
                // Only the connection holding the offer acts on it.
                for (_, tx) in &self.irc {
                    let _ = tx.send(ProtocolCommand::Irc(IrcCommand::DccAccept {
                        offer_id: transfer_id.clone(), save_dir: save_path.clone(),
                    })).await;
                }
            }

            Command::Vault(_) | Command::SendFile { .. }
            | Command::ListTransfers | Command::Clear | Command::Help
            | Command::Version | Command::Info | Command::Dm { .. }
            | Command::Xfer { .. }
            | Command::PluginList | Command::PluginLoad { .. } | Command::PluginUnload { .. }
            | Command::PluginEnable { .. } | Command::PluginDisable { .. } => {}

            // Update dispatcher's tab context for correct protocol routing.
            Command::SetTabContext { protocol, source, network } => {
                self.current_tab_network = network;
                self.current_tab_protocol = Some(protocol);
                self.current_tab_source = Some(source);
            }

            // ─── Matrix protocol commands ───────────
            #[cfg(feature = "matrix")]
            Command::MatrixLogin { .. } | Command::MatrixBackfill { .. } => {
                // Still handled locally in the UI (main.rs).
            }
            #[cfg(feature = "matrix")]
            Command::MatrixVerify { user_id, device_id } => {
                self.matrix_request(
                    |resp_tx| MatrixCommand::Verify { user_id, device_id, respond_to: resp_tx },
                    "MatrixVerify",
                    |resp| match resp {
                        matrix::MatrixResponse::VerifyEmojis { user_id, device_id, emojis, .. } => {
                            let emoji_lines = emojis.iter()
                                .map(|(e, d)| format!("  {} — {}", e, d))
                                .collect::<Vec<_>>()
                                .join("\n");
                            format!(
                                "SAS verification started for {} / {}\n\
                                 Compare these emojis on both devices:\n{}\n\n\
                                 /matrix verify-confirm  — if they match\n\
                                 /matrix verify-cancel   — if they differ",
                                user_id, device_id, emoji_lines
                            )
                        }
                        matrix::MatrixResponse::Error(e) => format!("ERROR: {}", e),
                        _ => "Unexpected response type".into(),
                    },
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixVerifyConfirm | Command::MatrixVerifyCancel => {
                let matrix_cmd = match cmd {
                    Command::MatrixVerifyConfirm => MatrixCommand::VerifyConfirm,
                    Command::MatrixVerifyCancel => MatrixCommand::VerifyCancel,
                    _ => unreachable!(),
                };
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(matrix_cmd)
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixWhoami => {
                self.matrix_request(
                    |resp_tx| MatrixCommand::Whoami { respond_to: resp_tx },
                    "matrix_whoami",
                    |resp| match resp {
                        matrix::MatrixResponse::Whoami { user_id, device_id, displayname, homeserver } => {
                            let dn = displayname.map(|d| format!(" (display: {})", d)).unwrap_or_default();
                            format!("user_id={} device_id={} homeserver={}{}", user_id, device_id, homeserver, dn)
                        }
                        matrix::MatrixResponse::Error(e) => format!("ERROR: {}", e),
                        _ => "Unexpected response type".into(),
                    },
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixDevices => {
                self.matrix_request(
                    |resp_tx| MatrixCommand::Devices { respond_to: resp_tx },
                    "matrix_devices",
                    |resp| match resp {
                        matrix::MatrixResponse::Devices { devices } => {
                            if devices.is_empty() {
                                "No devices found".into()
                            } else {
                                let header = format!("{} device(s):\n", devices.len());
                                let rows = devices.iter()
                                    .map(|d| {
                                        let name = d.display_name.as_deref().unwrap_or("(unnamed)");
                                        let ip = d.last_seen_ip.as_deref().unwrap_or("-");
                                        let ts = d.last_seen_ts.as_deref().unwrap_or("-");
                                        format!("  {} | {} | IP: {} | Last seen: {}\n",
                                            d.device_id, name, ip, ts)
                                    })
                                    .collect::<String>();
                                format!("{header}{rows}")
                            }
                        }
                        matrix::MatrixResponse::Error(e) => format!("ERROR: {}", e),
                        _ => "Unexpected response type".into(),
                    },
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixReact { event_id, emoji } => {
                let room_id = self.current_channel();
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::React { room_id, event_id, emoji })
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixLogout => {
                self.send_to_protocol(ProtocolType::Matrix, |_|
                    ProtocolCommand::Matrix(MatrixCommand::Logout)
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixCreateRoom { name, alias } => {
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::CreateRoom {
                        name: name.clone(),
                        alias: alias.clone(),
                    })
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixInvite { user_id } => {
                let room_id = self.current_channel();
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::Invite {
                        room_id,
                        user_id: user_id.clone(),
                    })
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixMembers { room } => {
                let room_id = room.unwrap_or_else(|| self.current_channel());
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::Members { room_id })
                ).await;
            }
            #[cfg(feature = "matrix")]
            Command::MatrixReply { event_id, body } => {
                let room_id = self.current_channel();
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::Reply {
                        room_id,
                        event_id: event_id.clone(),
                        body: body.clone(),
                    })
                ).await;
            }

            // ─── ADC/DC++ commands ────────────────────────────
            // All ADC arms route through send_to_protocol — single dispatch point.
            // No per-arm `if let Some(tx) = ...` boilerplate.
            #[cfg(feature = "adc")]
            Command::AdcSearch { query } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::Search { query })
                ).await;
            }
            #[cfg(feature = "adc")]
            Command::AdcUsers => {
                self.send_to_protocol(ProtocolType::Adc, |_|
                    ProtocolCommand::Adc(AdcCommand::GetUsers)
                ).await;
            }
            #[cfg(feature = "adc")]
            Command::AdcBroadcast { body } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::BroadcastMsg { body })
                ).await;
            }
            #[cfg(feature = "adc")]
            Command::AdcGetFile { target_sid, path } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::GetFile { target_sid, path })
                ).await;
            }
            // Protocol-specific guild/server commands — route to the correct protocol channel.
            #[cfg(feature = "discord")]
            Command::DiscordJoin { invite } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::JoinGuild { invite_code: invite })).await;
            }
            #[cfg(feature = "discord")]
            Command::DiscordLeave { guild_id } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::LeaveGuild { guild_id })).await;
            }
            #[cfg(feature = "discord")]
            Command::DiscordMembers { guild_id } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::Members { guild_id })).await;
            }
            #[cfg(feature = "discord")]
            Command::DiscordServers => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::ListServers)).await;
            }
            #[cfg(feature = "stoat")]
            Command::StoatJoin { invite } => {
                self.send_to_protocol(ProtocolType::Stoat,
                    |_| ProtocolCommand::Stoat(StoatCommand::JoinGuild { invite_code: invite })).await;
            }
            #[cfg(feature = "stoat")]
            Command::StoatLeave { server_id } => {
                self.send_to_protocol(ProtocolType::Stoat,
                    |_| ProtocolCommand::Stoat(StoatCommand::LeaveGuild { server_id })).await;
            }
            #[cfg(feature = "stoat")]
            Command::StoatMembers { server_id } => {
                self.send_to_protocol(ProtocolType::Stoat,
                    |_| ProtocolCommand::Stoat(StoatCommand::Members { server_id })).await;
            }
            #[cfg(feature = "stoat")]
            Command::StoatServers => {
                self.send_to_protocol(ProtocolType::Stoat,
                    |_| ProtocolCommand::Stoat(StoatCommand::ListServers)).await;
            }
            #[cfg(feature = "dcts")]
            Command::DctsChannels => {
                self.send_to_protocol(ProtocolType::Dcts, |_| ProtocolCommand::Dcts(DctsCommand::ListChannels)).await;
            }
            #[cfg(feature = "dcts")]
            Command::DctsHistory { channel } => {
                self.send_to_protocol(ProtocolType::Dcts, |_| ProtocolCommand::Dcts(DctsCommand::History { channel })).await;
            }
            #[cfg(feature = "dcts")]
            Command::DctsWhoAmI => {
                self.send_to_protocol(ProtocolType::Dcts, |_| ProtocolCommand::Dcts(DctsCommand::WhoAmI)).await;
            }
            // Media commands: /url, /video, /image are handled
            // entirely in main.rs's handle_user_command (they call
            // tui::media::open_external locally and never touch the
            // network). They should never reach the dispatcher, but the
            // match must be exhaustive — explicit no-op arms document
            // that intent and silence the compiler.
            Command::Url { .. } | Command::Video { .. } | Command::Image { .. } => {
                debug!("media command reached dispatcher — should have been handled locally");
            }
        }
    }

    /// Dispatch a protocol command to the channel for `proto`.
    /// Says so if the protocol is not connected.
    async fn send_to_protocol<F>(&self, proto: ProtocolType, build_cmd: F)
    where
        F: FnOnce(ProtocolType) -> ProtocolCommand,
    {
        if proto == ProtocolType::Irc {
            // The only variant in a build with IRC alone.
            #[allow(irrefutable_let_patterns)]
            if let ProtocolCommand::Irc(cmd) = build_cmd(proto) { self.send_irc(cmd).await; }
            return;
        }
        let sent = match self.protocol_channels.get(&proto) {
            Some(tx) => tx.send(build_cmd(proto)).await.is_ok(),
            None => false,
        };
        if !sent {
            self.report_error(proto, &format!("Not sent: {} is not connected (see /connect)", proto.label())).await;
        }
    }

    /// Dispatch a protocol command to the channel for the current active tab's protocol.
    /// Defaults to IRC if no tab context is set.
    async fn send_to_current_protocol<F>(&self, build_cmd: F)
    where
        F: FnOnce(ProtocolType) -> ProtocolCommand,
    {
        let proto = self.current_tab_protocol.unwrap_or(ProtocolType::Irc);
        self.send_to_protocol(proto, build_cmd).await;
    }

    /// Issue a Matrix request that expects an async response, and emit a
    /// `LocalEvent` with the formatted result.
    ///
    /// Step-down logic (Unix philosophy: one job per function):
    ///   1. Look up the Matrix channel — early return if not connected.
    ///   2. Create a oneshot response channel.
    ///   3. Send the Matrix command (built by `build_cmd`) with `respond_to`.
    ///   4. Spawn a task that:
    ///        - awaits the oneshot response
    ///        - on `Ok`: calls `format_response` to render the data
    ///        - on `Err`: emits a standard "Matrix thread did not respond" error
    ///        - emits a `LocalEvent` with `event_name` and the rendered data
    ///
    /// The caller is responsible for handling every `MatrixResponse` variant
    /// inside `format_response`, including `MatrixResponse::Error(e)` and the
    /// catch-all `_ => "Unexpected response type"` arm.
    #[cfg(feature = "matrix")]
    async fn matrix_request<F, G>(&self, build_cmd: F, event_name: &'static str, format_response: G)
    where
        F: FnOnce(tokio::sync::oneshot::Sender<matrix::MatrixResponse>) -> MatrixCommand,
        G: FnOnce(matrix::MatrixResponse) -> String + Send + 'static,
    {
        // Step 1: resolve Matrix channel; silently skip if not connected.
        let tx = match self.protocol_channels.get(&ProtocolType::Matrix) {
            Some(tx) => tx,
            None => return,
        };
        // Step 2-3: create oneshot, send command.
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(ProtocolCommand::Matrix(build_cmd(resp_tx))).await;
        // Step 4: spawn task to await response and emit LocalEvent.
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            let data = match resp_rx.await {
                Ok(resp) => format_response(resp),
                Err(_) => "ERROR: Matrix thread did not respond (not connected?)".into(),
            };
            let _ = event_tx.send(DispatcherEvent::LocalEvent {
                name: event_name.to_owned(),
                data,
            }).await;
        });
    }

    /// Build the protocol-specific quit command for a given protocol type.
    /// Shared by Disconnect and Quit — single definition, no duplication.
    fn quit_for(p: ProtocolType) -> ProtocolCommand {
        match p {
            ProtocolType::Irc => ProtocolCommand::Irc(IrcCommand::Quit(None)),
            #[cfg(feature = "adc")]
            ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Quit),
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Quit),
            #[cfg(feature = "discord")]
            ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Quit),
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => ProtocolCommand::Stoat(StoatCommand::Quit),
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => ProtocolCommand::Dcts(DctsCommand::Quit),
        }
    }

    pub async fn run(mut self) {
        info!("Dispatcher running");
        loop {
            tokio::select! {
                msg = self.msg_rx.recv() => {
                    match msg {
                        Some(m) => {
                            // If the UI event channel is closed (UI has
                            // shut down), there's no point continuing —
                            // break instead of silently dropping every
                            // incoming message forever.
                            if self.event_tx.send(DispatcherEvent::Message(m)).await.is_err() {
                                info!("UI event channel closed — dispatcher shutting down");
                                break;
                            }
                        }
                        None => break,
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(cmd @ Command::Quit { .. }) => { self.handle_command(cmd).await; break; }
                        Some(cmd) => self.handle_command(cmd).await,
                        None => break,
                    }
                }
            }
        }
        info!("Dispatcher stopped");
    }
}

/// Split `host:port` into `(host, port)`. Returns `default_port` if no port suffix.
/// Handles IPv6 brackets `[::1]:6697` correctly.
fn split_host_port(input: &str, default_port: u16) -> (String, u16) {
    let input = input.trim();
    if input.starts_with('[') {
        // IPv6: [host]:port
        if let Some(end) = input.find(']') {
            let host = &input[1..end];
            let rest = &input[end + 1..];
            if let Some(rest) = rest.strip_prefix(':') {
                if let Ok(p) = rest.trim().parse::<u16>() {
                    return (host.to_owned(), p);
                }
            }
            return (host.to_owned(), default_port);
        }
    }
    // Plain host or host:port. We only treat the last ':' as a port separator
    // if the part before it doesn't itself contain a ':' — that way bare IPv6
    // addresses like "::1" aren't misparsed as ("::", port=1). IPv6 with port
    // must use brackets: [::1]:6697.
    if let Some(idx) = input.rfind(':') {
        let host_part = &input[..idx];
        if !host_part.contains(':') {
            let port_str = &input[idx + 1..];
            if let Ok(p) = port_str.trim().parse::<u16>() {
                return (host_part.trim().to_owned(), p);
            }
        }
    }
    (input.to_owned(), default_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_host_port_simple() {
        assert_eq!(split_host_port("irc.libera.chat:6697", 6667), ("irc.libera.chat".to_owned(), 6697));
    }

    #[test]
    fn split_host_port_default() {
        assert_eq!(split_host_port("irc.libera.chat", 6667), ("irc.libera.chat".to_owned(), 6667));
    }

    #[test]
    fn split_host_port_ipv6_bracketed() {
        assert_eq!(split_host_port("[::1]:6697", 6667), ("::1".to_owned(), 6697));
    }

    #[test]
    fn split_host_port_ipv6_no_bracket_no_port() {
        // Without brackets, can't tell if `:` is port sep or IPv6 sep — port
        // parse fails, so we return the whole thing as host with default port.
        assert_eq!(split_host_port("::1", 6667), ("::1".to_owned(), 6667));
    }
}