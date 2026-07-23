//! Multi-protocol dispatcher — Phase 8.

use crate::config::ServerEntry;
use crate::core::command::Command;
use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use crate::protocols::{adc::{self, AdcCommand, AdcConfig}, bitchat::{self, BitChatCommand, BitChatConfig}, discord::{self, DiscordCommand, DiscordConfig}, irc::{self, IrcCommand, IrcConfig}, matrix::{self, MatrixCommand, MatrixConfig}, stout::{self, StoutCommand, StoutConfig}, spacebar::{self, SpacebarCommand, SpacebarConfig}, nerimity::{self, NerimityCommand, NerimityConfig}};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

pub struct ProtocolHandle { pub protocol: ProtocolType, pub server: String, pub cmd_tx: mpsc::Sender<ProtocolCommand> }

#[derive(Debug)]
pub enum ProtocolCommand {
    Irc(IrcCommand),
    Adc(AdcCommand),
    Matrix(MatrixCommand),
    BitChat(BitChatCommand),
    Discord(DiscordCommand),
    Stout(StoutCommand),
    Spacebar(SpacebarCommand),
    Nerimity(NerimityCommand),
}

#[derive(Debug, Clone)]
pub enum DispatcherEvent {
    Message(ChatMessage),
    ProtocolConnected { protocol: ProtocolType, server: String },
    ProtocolDisconnected { protocol: ProtocolType, reason: String },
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
    /// Shared flag: when false, IRC JOIN/PART/QUIT/KICK notices are suppressed.
    /// Toggled by Ctrl-V in the UI.
    pub show_join_quit: Arc<AtomicBool>,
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
            show_join_quit: Arc::new(AtomicBool::new(true)),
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

    /// Set the current tab protocol (called from the UI layer).
    pub fn set_current_tab_protocol(&mut self, protocol: Option<ProtocolType>) {
        self.current_tab_protocol = protocol;
    }

    /// set the configured server entries (call once at startup).
    pub fn set_server_entries(&mut self, entries: Vec<ServerEntry>) {
        self.server_entries = entries;
    }
    pub fn message_sender(&self) -> mpsc::Sender<ChatMessage> { self.msg_tx.clone() }

    /// Set the current tab source context (called from the UI layer).
    pub fn set_current_tab_source(&mut self, source: Option<String>) {
        self.current_tab_source = source;
    }

    /// Dispatch an IRC-specific command. Guard: silently skip if IRC is not connected.
    /// Thin wrapper over `send_to_protocol` to keep the ~20 IRC command arms concise.
    async fn send_irc(&self, cmd: IrcCommand) {
        self.send_to_protocol(ProtocolType::Irc, move |_| ProtocolCommand::Irc(cmd)).await;
    }

    /// Helper: get the current channel for commands that need a channel context.
    fn current_channel(&self) -> String {
        self.current_tab_source.clone().unwrap_or_default()
    }

    pub async fn connect(&mut self, protocol: ProtocolType, server: &str) -> anyhow::Result<()> {
        match protocol {
            ProtocolType::Irc => self.connect_irc(server).await,
            ProtocolType::Adc => self.connect_adc(server).await,
            ProtocolType::Matrix => self.connect_matrix(server).await,
            ProtocolType::BitChat => self.connect_bitchat(server).await,
            ProtocolType::Discord => self.connect_discord(server).await,
            ProtocolType::Stout => self.connect_stout(server).await,
            ProtocolType::Spacebar => self.connect_spacebar(server).await,
            ProtocolType::Nerimity => self.connect_nerimity(server).await,
        }
    }

    async fn connect_irc(&mut self, server: &str) -> anyhow::Result<()> {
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
        let config = IrcConfig {
            server: host, network_name, port, nickname: self.nickname.clone(),
            username: None, realname: None, password,
            use_tls, channels,
            tx: self.msg_tx.clone(),
            client_cert, client_key,
            sasl_mechanism, sasl_username, sasl_password,
            sasl_client_cert,
            auto_reconnect,
            transfer_tx: None,
            show_join_quit: self.show_join_quit.clone(),
        };
        let server_owned = server.to_owned();
        tokio::spawn(async move { match irc::run_irc(config, irc_cmd_rx).await { Ok(()) => info!(%server_owned, "IRC closed"), Err(e) => error!(%server_owned, %e, "IRC error") } });
        self.protocol_channels.insert(ProtocolType::Irc, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Irc, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Irc, server: server.to_owned() }).await;
        Ok(())
    }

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
            client_tag: Some("nirc-rs/0.9.0".to_owned()),
            tx: self.msg_tx.clone(),
        };
        let server_owned = server.to_owned();
        tokio::spawn(async move { match adc::run_adc(config, adc_cmd_rx).await { Ok(()) => info!(%server_owned, "ADC closed"), Err(e) => error!(%server_owned, %e, "ADC error") } });
        self.protocol_channels.insert(ProtocolType::Adc, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Adc, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Adc, server: server.to_owned() }).await;
        Ok(())
    }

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
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Matrix, server: homeserver.to_owned(), cmd_tx: proto_tx.clone() });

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

    async fn connect_bitchat(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (bc_cmd_tx, bc_cmd_rx) = mpsc::channel::<BitChatCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::BitChat(cmd)) = proto_rx.recv().await {
                if bc_cmd_tx.send(cmd).await.is_err() { break; }
            }
        });

        // Look up ServerEntry for BitChat-specific config (bootstrap node).
        let entry = self.server_entries.iter()
            .find(|e| e.name == server || e.address == server).cloned();
        let listen_addr = entry.as_ref()
            .map(|e| e.address.clone())
            .unwrap_or_else(|| server.to_owned());
        let bootstrap = entry.as_ref().and_then(|e| e.extra.get("bootstrap").cloned());

        let config = BitChatConfig {
            listen_addr,
            nickname: self.nickname.clone(),
            bootstrap,
            tx: self.msg_tx.clone(),
        };
        let addr_owned = server.to_owned();
        tokio::spawn(async move { match bitchat::run_bitchat(config, bc_cmd_rx).await { Ok(()) => info!(%addr_owned, "BitChat stopped"), Err(e) => error!(%addr_owned, %e, "BitChat error") } });
        self.protocol_channels.insert(ProtocolType::BitChat, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::BitChat, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::BitChat, server: server.to_owned() }).await;
        Ok(())
    }

    /// Connect Stout (Discord-API-compatible self-hosted platform).
    async fn connect_stout(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<StoutCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Stout(cmd)) = proto_rx.recv().await {
                if cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let api_base = entry.as_ref().and_then(|e| e.extra.get("api_base").cloned()).unwrap_or_else(|| "https://stout.example.com/api".to_owned());
        let bot_token = entry.as_ref().and_then(|e| e.extra.get("bot_token").cloned()).unwrap_or_default();
        let config = StoutConfig { api_base, bot_token, session_id: None, sequence: None, tx: self.msg_tx.clone() };
        let srv = server.to_owned();
        tokio::spawn(async move { match stout::run_stout(config, cmd_rx).await { Ok(()) => info!(%srv, "Stout disconnected"), Err(e) => error!(%srv, %e, "Stout error") } });
        self.protocol_channels.insert(ProtocolType::Stout, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Stout, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Stout, server: server.to_owned() }).await;
        Ok(())
    }

    /// Connect Spacebar (Discord-API-compatible self-hosted platform).
    async fn connect_spacebar(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<SpacebarCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Spacebar(cmd)) = proto_rx.recv().await {
                if cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let api_base = entry.as_ref().and_then(|e| e.extra.get("api_base").cloned()).unwrap_or_else(|| "https://spacebar.example.com/api".to_owned());
        let bot_token = entry.as_ref().and_then(|e| e.extra.get("bot_token").cloned()).unwrap_or_default();
        let config = SpacebarConfig { api_base, bot_token, session_id: None, sequence: None, tx: self.msg_tx.clone() };
        let srv = server.to_owned();
        tokio::spawn(async move { match spacebar::run_spacebar(config, cmd_rx).await { Ok(()) => info!(%srv, "Spacebar disconnected"), Err(e) => error!(%srv, %e, "Spacebar error") } });
        self.protocol_channels.insert(ProtocolType::Spacebar, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Spacebar, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Spacebar, server: server.to_owned() }).await;
        Ok(())
    }

    /// Connect Nerimity (custom REST+WS chat platform).
    async fn connect_nerimity(&mut self, server: &str) -> anyhow::Result<()> {
        let (proto_tx, mut proto_rx) = mpsc::channel::<ProtocolCommand>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<NerimityCommand>(64);
        tokio::spawn(async move {
            while let Some(ProtocolCommand::Nerimity(cmd)) = proto_rx.recv().await {
                if cmd_tx.send(cmd).await.is_err() { break; }
            }
        });
        let entry = self.server_entries.iter().find(|e| e.name == server || e.address == server).cloned();
        let api_base = entry.as_ref().and_then(|e| e.extra.get("api_base").cloned()).unwrap_or_else(|| "https://nerimity.example.com/api".to_owned());
        let token = entry.as_ref().and_then(|e| e.extra.get("bot_token").cloned()).unwrap_or_default();
        let config = NerimityConfig { api_base, token, tx: self.msg_tx.clone() };
        let srv = server.to_owned();
        tokio::spawn(async move { match nerimity::run_nerimity(config, cmd_rx).await { Ok(()) => info!(%srv, "Nerimity disconnected"), Err(e) => error!(%srv, %e, "Nerimity error") } });
        self.protocol_channels.insert(ProtocolType::Nerimity, proto_tx.clone());
        self.handles.push(ProtocolHandle { protocol: ProtocolType::Nerimity, server: server.to_owned(), cmd_tx: proto_tx });
        let _ = self.event_tx.send(DispatcherEvent::ProtocolConnected { protocol: ProtocolType::Nerimity, server: server.to_owned() }).await;
        Ok(())
    }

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
            server: server.to_owned(),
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
                if let Err(e) = self.connect(protocol, &server).await { debug!(%e, "Connect failed"); }
            }
            Command::Disconnect { protocol } => {
                if let Some(proto) = protocol {
                    self.send_to_protocol(proto, |p| Self::quit_for(p)).await;
                    // Clean up state so the dispatcher doesn't keep routing
                    // to a dead handle. Without this, the demux task + the
                    // protocol backend task leak forever, and every subsequent
                    // command to this protocol is silently swallowed.
                    self.handles.retain(|h| h.protocol != proto);
                    self.protocol_channels.remove(&proto);
                    let _ = self.event_tx.send(DispatcherEvent::ProtocolDisconnected {
                        protocol: proto,
                        reason: "Disconnected by user".to_owned(),
                    }).await;
                }
            }
            Command::Join { channel } => {
                // Step-down dispatch: Matrix room aliases start with '!' or '#',
                // and only when the current tab is Matrix. Everything else routes
                // to IRC. Single decision point — no nested if-let.
                let routes_to_matrix = channel.starts_with('!')
                    || (channel.starts_with('#')
                        && self.current_tab_protocol == Some(ProtocolType::Matrix));
                if routes_to_matrix {
                    self.send_to_protocol(ProtocolType::Matrix, move |_|
                        ProtocolCommand::Matrix(MatrixCommand::JoinRoom { room_id_or_alias: channel })
                    ).await;
                } else {
                    self.send_to_protocol(ProtocolType::Irc, move |_|
                        ProtocolCommand::Irc(IrcCommand::Join(channel))
                    ).await;
                }
            }
            Command::Part { channel } => {
                // Step-down dispatch: Matrix uses LeaveRoom with a room ID;
                // IRC uses Part with a channel name. The current tab protocol
                // selects the backend.
                if self.current_tab_protocol == Some(ProtocolType::Matrix) {
                    let room_id = self.current_channel();
                    if !room_id.is_empty() {
                        self.send_to_protocol(ProtocolType::Matrix, move |_|
                            ProtocolCommand::Matrix(MatrixCommand::LeaveRoom { room_id })
                        ).await;
                    }
                } else {
                    self.send_to_protocol(ProtocolType::Irc, move |_|
                        ProtocolCommand::Irc(IrcCommand::Part(channel))
                    ).await;
                }
            }
            Command::Msg { target, body } => {
                // Resolve protocol from tab ID prefix ("TAG:source") or current tab context.
                // Lookup table replaces cascading if/else — single dispatch point.
                const TAG_MAP: &[(&str, ProtocolType)] = &[
                    ("IRC", ProtocolType::Irc),
                    ("Mtx", ProtocolType::Matrix),
                    ("ADC", ProtocolType::Adc),
                    ("P2P", ProtocolType::BitChat),
                    ("Dsc", ProtocolType::Discord),
                    ("Sto", ProtocolType::Stout),
                    ("Spc", ProtocolType::Spacebar),
                    ("Ner", ProtocolType::Nerimity),
                ];
                // Split on the first ':' to separate the protocol tag from the
                // real target. The real target is what gets sent to the protocol
                // backend (e.g. "#foo" for IRC, not "IRC:#foo"). Without this
                // strip, IRC would receive `PRIVMSG IRC:#foo :body` which the
                // server rejects as an invalid channel name.
                let (target_proto, real_target) = match target.split_once(':') {
                    Some((prefix, rest)) => {
                        let proto = TAG_MAP.iter()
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
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Msg { room_id: target.clone(), body: body.clone() }),
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: body.clone() }),
                    ProtocolType::BitChat => ProtocolCommand::BitChat(BitChatCommand::Chat { body: body.clone() }),
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                    ProtocolType::Stout => ProtocolCommand::Stout(StoutCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                    ProtocolType::Spacebar => ProtocolCommand::Spacebar(SpacebarCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                    ProtocolType::Nerimity => ProtocolCommand::Nerimity(NerimityCommand::Msg { channel_id: target.clone(), body: body.clone() }),
                }).await;
            }
            Command::Me { body } => {
                // Route /me to whichever protocol owns the active tab.
                let target = self.current_channel();
                let body = body.clone();
                let nickname = self.nickname.clone();
                self.send_to_current_protocol(move |prot| match prot {
                    ProtocolType::Irc => ProtocolCommand::Irc(IrcCommand::Me { target: target.clone(), body: body.clone() }),
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Emote { room_id: target.clone(), body }),
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Emote { channel_id: target.clone(), body }),
                    ProtocolType::Stout => ProtocolCommand::Stout(StoutCommand::Emote { channel_id: target.clone(), body }),
                    ProtocolType::Spacebar => ProtocolCommand::Spacebar(SpacebarCommand::Emote { channel_id: target.clone(), body }),
                    ProtocolType::Nerimity => ProtocolCommand::Nerimity(NerimityCommand::Emote { channel_id: target.clone(), body }),
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: format!("* {} {}", nickname, body) }),
                    ProtocolType::BitChat => ProtocolCommand::BitChat(BitChatCommand::Chat { body: format!("* {} {}", nickname, body) }),
                }).await;
            }
            Command::Names { channel } => { self.send_irc(IrcCommand::Names(channel)).await; }
            Command::Topic { channel, topic } => { self.send_irc(IrcCommand::Topic { channel, topic }).await; }
            Command::Quit { reason } => {
                // Broadcast quit to all connected protocol handles.
                // Step-down: resolve quit command per protocol via match, not enum index.
                let quit_reason = reason.unwrap_or_else(|| "User quit".to_owned());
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
                    self.send_to_protocol(ProtocolType::Irc, move |_|
                        ProtocolCommand::Irc(IrcCommand::Part(Some(close_target.to_owned())))
                    ).await;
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
                self.nickname = new_nick.clone();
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
            Command::Quote { line } => { self.send_irc(IrcCommand::Raw { line }).await; }

            // --- 0.1.2: B5 operator commands ---
            Command::Oper { name, password } => { self.send_irc(IrcCommand::Oper { name, password }).await; }
            Command::Kill { nick, reason } => { self.send_irc(IrcCommand::Kill { nick, reason }).await; }
            Command::Kline { mask, duration, reason } => { self.send_irc(IrcCommand::Kline { mask, duration, reason }).await; }
            Command::Unkline { mask } => { self.send_irc(IrcCommand::Unkline { mask }).await; }
            Command::Wallops { message } => { self.send_irc(IrcCommand::Wallops { message }).await; }

            // ─── Monitor/Watch commands ──────────────────────────────
            Command::Watch { subcmd, targets } => {
                self.send_irc(IrcCommand::Monitor { subcmd, targets }).await;
            }

            // --- 0.1.2: B7 utility commands (handled locally in UI; dispatcher no-op) ---
            Command::Set { .. } | Command::Get { .. }
            | Command::Alias { .. } | Command::Unalias { .. }
            | Command::Bind { .. } | Command::Unbind { .. }
            | Command::Eval { .. } | Command::Source { .. }
            | Command::Load { .. } => {}

            // --- 0.1.2: B8 window management commands (handled locally in UI) ---
            Command::Win { .. } | Command::WinList | Command::WinNew
            | Command::WinClose { .. } | Command::WinName { .. } => {}

            // Buddy/ignore — local state management; protocol integration is not yet wired.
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
                    ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Msg { room_id: target.clone(), body: msg.clone() }),
                    ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Msg { target_sid: target.clone(), body: msg.clone() }),
                    ProtocolType::BitChat => ProtocolCommand::BitChat(BitChatCommand::Chat { body: msg.clone() }),
                    ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                    ProtocolType::Stout => ProtocolCommand::Stout(StoutCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                    ProtocolType::Spacebar => ProtocolCommand::Spacebar(SpacebarCommand::Msg { channel_id: target.clone(), body: msg.clone() }),
                    ProtocolType::Nerimity => ProtocolCommand::Nerimity(NerimityCommand::Msg { channel_id: target.clone(), body: msg }),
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
            Command::Vault(_) | Command::SendFile { .. } | Command::AcceptFile { .. }
            | Command::ListTransfers | Command::Clear | Command::Help
            | Command::Version | Command::Info | Command::Dm { .. }
            | Command::Xfer { .. }
            | Command::PluginList | Command::PluginLoad { .. } | Command::PluginUnload { .. }
            | Command::PluginEnable { .. } | Command::PluginDisable { .. } => {}

            // Update dispatcher's tab context for correct protocol routing.
            Command::SetTabContext { protocol, source } => {
                self.current_tab_protocol = Some(protocol);
                self.current_tab_source = Some(source);
            }

            // ─── Phase D — Matrix protocol commands ───────────
            Command::MatrixLogin { .. } | Command::MatrixBackfill { .. } => {
                // Still handled locally in the UI (main.rs).
            }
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
                        matrix::MatrixResponse::VerifyStarted { user_id, device_id, .. } => {
                            format!("SAS verification requested for {} / {}. Waiting for acceptance...", user_id, device_id)
                        }
                        matrix::MatrixResponse::VerifyDone { user_id, device_id } => {
                            format!("SAS verification complete for {} / {}", user_id, device_id)
                        }
                        matrix::MatrixResponse::Error(e) => format!("ERROR: {}", e),
                        _ => "Unexpected response type".into(),
                    },
                ).await;
            }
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
            Command::MatrixReact { event_id, emoji } => {
                let room_id = self.current_channel();
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::React { room_id, event_id, emoji })
                ).await;
            }
            Command::MatrixLogout => {
                self.send_to_protocol(ProtocolType::Matrix, |_|
                    ProtocolCommand::Matrix(MatrixCommand::Logout)
                ).await;
            }
            Command::MatrixCreateRoom { name, alias } => {
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::CreateRoom {
                        name: name.clone(),
                        alias: alias.clone(),
                    })
                ).await;
            }
            Command::MatrixInvite { user_id } => {
                let room_id = self.current_channel();
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::Invite {
                        room_id,
                        user_id: user_id.clone(),
                    })
                ).await;
            }
            Command::MatrixMembers { room } => {
                let room_id = room.unwrap_or_else(|| self.current_channel());
                self.send_to_protocol(ProtocolType::Matrix, move |_|
                    ProtocolCommand::Matrix(MatrixCommand::Members { room_id })
                ).await;
            }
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
            Command::AdcSearch { query } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::Search { query })
                ).await;
            }
            Command::AdcUsers => {
                self.send_to_protocol(ProtocolType::Adc, |_|
                    ProtocolCommand::Adc(AdcCommand::GetUsers)
                ).await;
            }
            Command::AdcBroadcast { body } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::BroadcastMsg { body })
                ).await;
            }
            Command::AdcGetFile { target_sid, path } => {
                self.send_to_protocol(ProtocolType::Adc, move |_|
                    ProtocolCommand::Adc(AdcCommand::GetFile { target_sid, path })
                ).await;
            }
            // Protocol-specific guild/server commands — route to the correct protocol channel.
            Command::DiscordJoin { invite } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::JoinGuild { invite_code: invite })).await;
            }
            Command::DiscordLeave { guild_id } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::LeaveGuild { guild_id })).await;
            }
            Command::DiscordMembers { guild_id } => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::Members { guild_id })).await;
            }
            Command::DiscordServers => {
                self.send_to_protocol(ProtocolType::Discord,
                    |_| ProtocolCommand::Discord(DiscordCommand::ListServers)).await;
            }
            Command::StoutJoin { invite } => {
                self.send_to_protocol(ProtocolType::Stout,
                    |_| ProtocolCommand::Stout(StoutCommand::JoinGuild { invite_code: invite })).await;
            }
            Command::StoutLeave { guild_id } => {
                self.send_to_protocol(ProtocolType::Stout,
                    |_| ProtocolCommand::Stout(StoutCommand::LeaveGuild { guild_id })).await;
            }
            Command::StoutMembers { guild_id } => {
                self.send_to_protocol(ProtocolType::Stout,
                    |_| ProtocolCommand::Stout(StoutCommand::Members { guild_id })).await;
            }
            Command::StoutServers => {
                self.send_to_protocol(ProtocolType::Stout,
                    |_| ProtocolCommand::Stout(StoutCommand::ListServers)).await;
            }
            Command::SpacebarJoin { invite } => {
                self.send_to_protocol(ProtocolType::Spacebar,
                    |_| ProtocolCommand::Spacebar(SpacebarCommand::JoinGuild { invite_code: invite })).await;
            }
            Command::SpacebarLeave { guild_id } => {
                self.send_to_protocol(ProtocolType::Spacebar,
                    |_| ProtocolCommand::Spacebar(SpacebarCommand::LeaveGuild { guild_id })).await;
            }
            Command::SpacebarMembers { guild_id } => {
                self.send_to_protocol(ProtocolType::Spacebar,
                    |_| ProtocolCommand::Spacebar(SpacebarCommand::Members { guild_id })).await;
            }
            Command::SpacebarServers => {
                self.send_to_protocol(ProtocolType::Spacebar,
                    |_| ProtocolCommand::Spacebar(SpacebarCommand::ListServers)).await;
            }
            Command::NerimityJoin { invite } => {
                self.send_to_protocol(ProtocolType::Nerimity,
                    |_| ProtocolCommand::Nerimity(NerimityCommand::JoinGuild { invite_code: invite })).await;
            }
            Command::NerimityLeave { server_id } => {
                self.send_to_protocol(ProtocolType::Nerimity,
                    |_| ProtocolCommand::Nerimity(NerimityCommand::LeaveGuild { guild_id: server_id })).await;
            }
            Command::NerimityMembers { server_id } => {
                self.send_to_protocol(ProtocolType::Nerimity,
                    |_| ProtocolCommand::Nerimity(NerimityCommand::Members { guild_id: server_id })).await;
            }
            Command::NerimityServers => {
                self.send_to_protocol(ProtocolType::Nerimity,
                    |_| ProtocolCommand::Nerimity(NerimityCommand::ListServers)).await;
            }
            // ─── BitChat (P2P) commands ─────────────────────
            Command::BitChatPeers => {
                self.send_to_protocol(ProtocolType::BitChat,
                    |_| ProtocolCommand::BitChat(BitChatCommand::ListPeers)).await;
            }
            Command::BitChatDm { peer_id, body } => {
                self.send_to_protocol(ProtocolType::BitChat,
                    |_| ProtocolCommand::BitChat(BitChatCommand::Direct { peer_id, body })).await;
            }
            Command::BitChatSendFile { peer_id, path } => {
                self.send_to_protocol(ProtocolType::BitChat,
                    |_| ProtocolCommand::BitChat(BitChatCommand::SendFile { peer_id, path })).await;
            }
        }
    }

    /// Dispatch a protocol command to the channel for `proto`.
    /// Guard: silently skip if the protocol is not connected.
    async fn send_to_protocol<F>(&self, proto: ProtocolType, build_cmd: F)
    where
        F: FnOnce(ProtocolType) -> ProtocolCommand,
    {
        let tx = match self.protocol_channels.get(&proto) {
            Some(tx) => tx,
            None => return,
        };
        let _ = tx.send(build_cmd(proto)).await;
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
            ProtocolType::Adc => ProtocolCommand::Adc(AdcCommand::Quit),
            ProtocolType::Matrix => ProtocolCommand::Matrix(MatrixCommand::Quit),
            ProtocolType::BitChat => ProtocolCommand::BitChat(BitChatCommand::Quit),
            ProtocolType::Discord => ProtocolCommand::Discord(DiscordCommand::Quit),
            ProtocolType::Stout => ProtocolCommand::Stout(StoutCommand::Quit),
            ProtocolType::Spacebar => ProtocolCommand::Spacebar(SpacebarCommand::Quit),
            ProtocolType::Nerimity => ProtocolCommand::Nerimity(NerimityCommand::Quit),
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
                        Some(Command::Quit { .. }) => break,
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