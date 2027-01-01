//! nirc-rs — Multi-Protocol Data Terminal
//!
//! Multi-protocol terminal chat client.
//! Layout matches original naim: chat area (LINES-2 rows) + status bar (1 row)
//! + input bar (1 row), with a right-side window list overlaid on the chat area.
//!
//! Usage: nirc-rs [config-path]
//!   If no config path is given, loads from ~/.nirc/config.toml.

#![deny(unsafe_code)]

mod config;
mod core;
mod engine;
mod logging;  // per-channel naim-format logger
mod plugins;
mod protocols;
mod system;   // system-security watcher (fail2ban/sshd/nftables)
mod transfer;
mod tui;

use crate::config::{load_config, config_mtime};
use crate::core::history;
use crate::core::app::App;
use crate::core::command::{parse_command, Command};
use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use crate::core::vars::VarStore;
use crate::engine::dispatcher::{Dispatcher, DispatcherEvent};
use crate::engine::notify::{NotifyConfig, NotifyEngine, NotificationUrgency};
use crate::logging::{ChannelLogger, LogConfig};
use crate::plugins::{HookEvent, HookResult, PluginManager};
use crate::tui::chat_view::ChatView;
use crate::tui::console::{ConsoleAnim, ConsoleBuffer, ConsoleLayer, ConsoleOverlay};
use crate::tui::foundation::{NaimPalette, Theme, Tui, TuiEvent, EventReader};
use crate::tui::input_bar::{compile_keybindings, handle_input_key, parse_key_binding, render_input_bar, render_status_bar, render_top_status_bar, truncate_to_width, InputAction, TopBarInfo};
use crate::tui::menubar::{MenuBarState, render_menubar};
#[allow(unused_imports)]
use crate::tui::winlist::{WinlistEntry, WinlistWidget};
use crate::transfer::TransferManager;
use ratatui::prelude::*;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::mpsc;
use std::io::Write as _;
use tracing::{debug, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

/// Winlist visibility states (matches naim's /winlist command).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinlistVis { Auto, Visible, Hidden }

/// Application context shared across subsystems.
struct AppContext {
    app: App,
    /// Clear the terminal before the next frame (menu: Redraw Screen).
    force_redraw: bool,
    /// The identity vault while unlocked (`/vault unlock` … `/vault lock`).
    vault: Option<crate::engine::Vault>,
    palette: NaimPalette,
    theme: Theme,
    config: config::NaimConfig,
    active_tab_idx: usize,
    connected_protocols: Vec<ProtocolType>,
    /// Where the window list was drawn, and the window on each of its rows.
    winlist_area: Rect,
    winlist_rows: Vec<usize>,
    /// The first entry the list shows now.
    winlist_first: Option<usize>,
    /// First entry of the window list after turning the wheel on it, valid
    /// while the window with this id is shown.
    winlist_top: Option<(String, usize)>,
    highlight_nicks: HashSet<String>,
    /// What `/search` looked for and the id of the message it found.
    search: Option<(String, String)>,
    /// Quake-style console animation state.
    console_anim: ConsoleAnim,
    /// Console scroll offset (lines from the bottom of the ring buffer).
    console_scroll: usize,
    /// Rows of the chat area, as last drawn: one page for PgUp/PgDn.
    chat_rows: u16,
    winlist_vis: WinlistVis,
    winlist_show_time: Option<std::time::Instant>,
    prev_tab_idx: usize,
    online_since: Option<std::time::Instant>,
    /// User variable/alias/binding store (B7 utility commands).
    var_store: VarStore,
    /// Active IRC server hint (used by per-channel logger).
    irc_server_hint: String,
    /// Persisted Matrix access tokens, keyed by homeserver URL.
    /// Used to resume sessions without re-entering password.
    matrix_tokens: std::collections::HashMap<String, (String, String, String)>,  // (user_id, device_id, access_token)
    /// Persisted Discord session tokens, keyed by instance name.
    /// (session_id, sequence)
    discord_tokens: std::collections::HashMap<String, (Option<String>, Option<u64>)>,
    /// F1 dropdown menu bar state.
    menubar: MenuBarState,
    /// Cached highlight senders for Ctrl-Z cycling, rebuilt on each press.
    highlight_senders: Vec<(String, usize)>,
    highlight_cycle_idx: usize,
    /// Transfer ticker index — cycles through active transfers in footer.
    xfer_ticker_idx: usize,
    /// Transfer ticker tick timer.
    xfer_ticker_timer: std::time::Instant,
    /// Show join/quit/part/kick notifications (toggled by Ctrl-V).
    show_join_quit: Arc<std::sync::atomic::AtomicBool>,
    /// See `history::save_all`.
    saved_history: history::Saved,
    /// Config hot-reload: last known mtime of config.toml.
    last_config_mtime: Option<std::time::SystemTime>,
    /// Terminal title cache to avoid redundant OSC writes.
    last_terminal_title: String,
    /// History save timer.
    last_history_save: std::time::Instant,
    /// Input rate throttle — prevents accidental spam (paste, stuck key).
    /// Caps per-send line count and applies a sliding-window rate limit.
    /// See `core::throttle` for config and rationale.
    input_throttle: crate::core::throttle::InputThrottle,
    /// ASCII art mode (`/art`): pastes keep their shape and have no limit.
    art_mode: bool,
    /// Pause between the lines of a drawing.
    art_delay: std::time::Duration,
    /// What is still to be sent of a drawing.
    art: ArtQueue,
    /// When a paste was last too long for the input line.
    paste_cut: Option<std::time::Instant>,
    /// Cached local IP string for the footer, refreshed every 60 s by the
    /// config-watcher task. `local_ip_str()` costs five syscalls, too many
    /// to repeat on every frame for a value that rarely changes.
    cached_local_ip: String,
    /// When the cached local IP was last refreshed.
    cached_local_ip_at: std::time::Instant,
    /// Live session connection state, tracked so `/save` can persist it.
    ///
    /// Maps `(protocol, network_name) → (address, joined_channels)`.
    /// Populated from three sources:
    ///   - `DispatcherEvent::ProtocolConnected { protocol, server }` adds
    ///     the server key (address is pulled from the matching `ServerEntry`
    ///     if present, else from the server name itself).
    ///   - IRC "You joined #foo" notices (detected in `route_message` via
    ///     body-prefix matching) add `#foo` to the corresponding server's
    ///     channel list. We attribute the channel to the *most recently
    ///     connected* IRC server — this is correct for the common
    ///     single-IRC-server case and degrades gracefully for multi-server
    ///     (the channel still gets saved, just under the first server).
    ///   - IRC "You left #foo" / "You were kicked" notices remove the
    ///     channel from the server's list.
    ///   - `DispatcherEvent::ProtocolDisconnected` removes the server entry.
    ///
    /// This is the data `/save` consults to write `auto_connect` and
    /// `auto_join` back to disk — without it, `/save` only persisted the
    /// startup config and interactive `/connect` + `/join` work was lost
    /// on restart.
    session_state: std::collections::HashMap<(ProtocolType, String), SessionServerState>,
}

/// The lines of a drawing on their way out.
#[derive(Default)]
struct ArtQueue {
    lines: std::collections::VecDeque<ArtLine>,
    /// Lines in all, for the display.
    total: usize,
    last: Option<std::time::Instant>,
}

struct ArtLine {
    /// Window it is echoed in, and what it is sent to.
    tab_id: String,
    protocol: ProtocolType,
    source: String,
    network: Option<String>,
    send_to: String,
    nick: String,
    body: String,
}

/// Send what the dispatcher takes right now. Never waits, so that the keys
/// keep working and Esc can stop it.
fn send_art(ctx: &mut AppContext, tx: &mpsc::Sender<Command>, logger: &ChannelLogger, plugins: &mut PluginManager) {
    while !ctx.art.lines.is_empty() {
        if ctx.art.last.is_some_and(|t| t.elapsed() < ctx.art_delay) { return; }
        let Ok(slot) = tx.try_reserve() else { return };
        let Some(line) = ctx.art.lines.pop_front() else { return };
        ctx.art.last = Some(std::time::Instant::now());
        let echo = ChatMessage::text(line.protocol, &line.source, &line.nick, &line.body, true).on_network(line.network.as_deref());
        ctx.app.route_message(echo.clone());
        if ctx.app.active_tab().id == line.tab_id { ctx.app.active_tab_mut().mark_read(); }
        logger.log(&echo, echo.network.as_deref().unwrap_or(&ctx.irc_server_hint));
        plugins.dispatch_hook(&HookEvent::MessageReceived(echo));
        slot.send(Command::Msg { target: line.send_to, body: line.body });
    }
    ctx.art.total = 0;
}

/// Live per-server session state, used to sync `/save` with what's
/// actually connected. Kept in `AppContext::session_state`.
#[derive(Debug, Clone, Default)]
struct SessionServerState {
    /// The address we connected to (host:port or URL). May be empty if we
    /// never resolved a `ServerEntry` for this connection (e.g. ad-hoc
    /// `/connect irc.libera.chat` without a config entry).
    address: String,
    /// Whether TLS is in use. Best-effort — defaults to `true` for port
    /// 6697, `false` otherwise, mirroring the dispatcher's heuristic.
    tls: bool,
    /// Channels the user has actively joined on this server. Populated from
    /// IRC "You joined" notices and depopulated from "You left" / kick
    /// notices. Order is insertion order (first-joined first), which matches
    /// how the user expects the `auto_join` list to read in the config file.
    joined_channels: Vec<String>,
    /// Other protocol-specific settings that should round-trip through
    /// `/save`. Currently unused for IRC; reserved for Matrix/Discord
    /// token persistence (which already goes through separate JSON files
    /// but could be consolidated here in the future).
    extra: std::collections::HashMap<String, String>,
}

/// Load persisted Matrix tokens from `~/.nirc/matrix_tokens.json`.
/// Returns a map of homeserver_url → (user_id, device_id, access_token).
fn load_matrix_tokens() -> std::collections::HashMap<String, (String, String, String)> {
    let path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("nirc")
        .join("matrix_tokens.json");
    if !path.exists() {
        return std::collections::HashMap::new();
    }
    match std::fs::read_to_string(&path) {
        Ok(data) => match serde_json::from_str::<std::collections::HashMap<String, (String, String, String)>>(&data) {
            Ok(tokens) => {
                info!(path = %path.display(), count = tokens.len(), "Loaded Matrix tokens from disk");
                tokens
            }
            Err(e) => {
                warn!(path = %path.display(), %e, "Failed to parse matrix_tokens.json");
                std::collections::HashMap::new()
            }
        },
        Err(e) => {
            warn!(path = %path.display(), %e, "Failed to read matrix_tokens.json");
            std::collections::HashMap::new()
        }
    }
}

/// Load persisted Discord session tokens from `~/.nirc/discord_tokens.json`.
/// Returns a map of instance_name → (session_id, sequence).
fn load_discord_tokens() -> std::collections::HashMap<String, (Option<String>, Option<u64>)> {
    let path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("nirc")
        .join("discord_tokens.json");
    if let Ok(data) = std::fs::read_to_string(&path) {
        match serde_json::from_str::<std::collections::HashMap<String, (Option<String>, Option<u64>)>>(&data) {
            Ok(map) => {
                info!("Loaded {} Discord token(s) from {}", map.len(), path.display());
                return map;
            }
            Err(e) => warn!("Failed to parse {}: {}", path.display(), e),
        }
    }
    std::collections::HashMap::new()
}

/// Persist Discord session tokens to `~/.nirc/discord_tokens.json`.
fn save_discord_tokens(tokens: &std::collections::HashMap<String, (Option<String>, Option<u64>)>) {
    let path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("nirc")
        .join("discord_tokens.json");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string(tokens) {
        Ok(json) => {
            // SECURITY: write with 0600 permissions (owner-only read/write)
            // because the file contains session tokens that grant account
            // access. The default std::fs::write uses 0644 which is
            // world-readable on multi-user systems.
            if let Err(e) = write_secret_file(&path, json.as_bytes()) {
                warn!("Failed to write {}: {}", path.display(), e);
            }
        }
        Err(e) => warn!("Failed to serialize Discord tokens: {}", e),
    }
}

/// Persist Matrix tokens to `~/.nirc/matrix_tokens.json`.
/// Called after a successful password login when the Matrix thread emits
/// a `[matrix-token]` notice.
fn save_matrix_tokens(tokens: &std::collections::HashMap<String, (String, String, String)>) {
    let dir = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("nirc");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("matrix_tokens.json");
    match serde_json::to_string_pretty(tokens) {
        Ok(data) => {
            // SECURITY: write with 0600 permissions (owner-only read/write)
            // because the file contains Matrix access tokens that grant
            // full account access. The default std::fs::write uses 0644.
            if let Err(e) = write_secret_file(&path, data.as_bytes()) {
                warn!(path = %path.display(), %e, "Failed to write matrix_tokens.json");
            } else {
                debug!(path = %path.display(), "Saved Matrix tokens to disk");
            }
        }
        Err(e) => warn!(%e, "Failed to serialize Matrix tokens"),
    }
}

/// Write a file containing secrets with restrictive permissions (0600).
/// On Unix, this creates the file owner-only-readable. On non-Unix, it
/// falls back to a plain write (permissions are managed differently).
/// We use a temp-file + rename pattern for atomicity, matching the
/// config-save approach.
fn write_secret_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Write directly with 0600 mode. If the file already exists with
        // wider permissions, we need to explicitly restrict it after
        // writing — OpenOptions::mode only applies to newly-created files.
        let tmp = path.with_extension("tmp");
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(data)?;
            f.flush()?;
        }
        // Rename atomically replaces the target.
        std::fs::rename(&tmp, path)?;
        // Also explicitly set permissions on the final path in case it
        // already existed with wider perms (rename preserves the target's
        // existing permissions on some platforms).
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = load_config();

    // Tracing subscriber with the Quake console layer attached.
    // Console ring buffer is shared with the TUI renderer.
    let console_buffer = ConsoleBuffer::new();
    let console_layer = ConsoleLayer::new(console_buffer.clone())
        .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
            // Capture everything from nirc-rs itself + selected subsystems.
            metadata.target().starts_with("nirc_rs")
                || metadata.target().starts_with("nirc")
                || metadata.target().starts_with("irc")
        }));

    let log_level = &config.global.log_level;
    let env_filter = EnvFilter::new(log_level).add_directive("nirc_rs=debug".parse()?);
    // Do NOT attach a fmt::layer to stdout or stderr. In raw mode
    // with the alternate screen, even stderr writes from tracing appear as
    // garbage text mixed into the TUI rendering (the terminal does not
    // separate stderr from the alt-screen buffer). All log events are still
    // captured by the ConsoleLayer (F1 overlay) for in-app viewing. Users
    // who need a persistent log should not redirect stderr (nothing is
    // written there); the ConsoleLayer is the sole output; for file logging, use
    // the per-channel ChannelLogger which writes to ~/.nirc/logs/.
    tracing_subscriber::registry()
        .with(console_layer)
        .with(env_filter)
        .init();

    info!(version = env!("CARGO_PKG_VERSION"), nickname = %config.global.nickname, "nirc-rs starting");

    let host = tui::host::Host::detect();
    info!(host = host.name(), "running in");
    let mut tui = Tui::init()?;
    let palette = NaimPalette::default();
    let theme = Theme::from_palette(&palette);

    // Per-channel naim-format logger (replaces LogPlugin).
    let log_config = LogConfig {
        enabled: true,
        ..LogConfig::default()
    };
    let logger = Arc::new(ChannelLogger::new(log_config));

    let mut ctx = AppContext {
        force_redraw: false,
        vault: None,
        app: App::new(config.global.nickname.clone()),
        palette,
        theme: theme.clone(),
        config: config.clone(),
        active_tab_idx: 0,
        connected_protocols: Vec::new(),
        winlist_area: Rect::ZERO,
        winlist_rows: Vec::new(),
        winlist_first: None,
        winlist_top: None,
        search: None,
        highlight_nicks: { let mut s = HashSet::new(); s.insert(config.global.nickname.clone()); s },
        console_anim: ConsoleAnim::Hidden,
        console_scroll: 0,
        chat_rows: 0,
        winlist_vis: WinlistVis::Visible,
        winlist_show_time: Some(std::time::Instant::now()),
        prev_tab_idx: 0,
        online_since: None,
        var_store: VarStore::new(),
        irc_server_hint: String::new(),
        // Load persisted Matrix tokens from disk for session resume.
        matrix_tokens: load_matrix_tokens(),
        // Load persisted Discord session tokens from disk.
        discord_tokens: load_discord_tokens(),
        menubar: MenuBarState::new(),
        highlight_senders: Vec::new(),
        highlight_cycle_idx: 0,
        xfer_ticker_idx: 0,
        xfer_ticker_timer: std::time::Instant::now(),
        show_join_quit: Arc::new(true.into()),
        saved_history: history::Saved::new(),
        last_config_mtime: config_mtime(),
        last_terminal_title: String::new(),
        last_history_save: std::time::Instant::now(),
        input_throttle: crate::core::throttle::InputThrottle::default(),
        art_mode: false,
        art_delay: std::time::Duration::ZERO,
        art: ArtQueue::default(),
        paste_cut: None,
        cached_local_ip: local_ip_str(),
        cached_local_ip_at: std::time::Instant::now(),
        session_state: std::collections::HashMap::new(),
    };
    ctx.app.status_tab();
    // Sync highlight nicks to App so route_message can detect mentions.
    ctx.app.set_highlight_nicks(ctx.highlight_nicks.clone());

    // Auto-load feature: announce on the Status tab where the config was
    // (or wasn't) loaded from at startup. This gives the user an explicit
    // confirmation that their saved config was picked up, rather than
    // silently starting with defaults.
    //
    // The config itself was already loaded by `load_config()` at the top
    // of `main()`. We're only posting the user-facing notice here.
    {
        let cfg_path = config::config_path();
        let notice = if cfg_path.exists() {
            format!(
                "Config auto-loaded from {} (nickname: {}, theme: {})",
                cfg_path.display(),
                ctx.config.global.nickname,
                ctx.config.appearance.theme,
            )
        } else {
            format!(
                "No config found at {}. Using defaults. Use /save to persist a config.",
                cfg_path.display(),
            )
        };
        ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &notice));
    }

    // Load scrollback history from disk.
    let loaded = history::load_all(ctx.config.appearance.max_scrollback);
    for (_tab_id, protocol, source, messages) in loaded {
        if is_connection_history(&ctx.config, protocol, &source) { continue; }
        let idx = ctx.app.ensure_tab(protocol, &source, &source, false);
        if let Some(tab) = ctx.app.tab_at_mut(idx) {
            tab.network = messages.iter().rev().find_map(|m| m.network.clone());
            tab.prepend_messages(messages);
        }
    }

    // Dispatcher
    let (dispatcher_cmd_tx, dispatcher_cmd_rx) = mpsc::channel(64);
    let (event_tx, mut event_rx) = mpsc::channel(512);

    // Transfers: IRC DCC tasks report here; the main loop keeps the list current.
    let transfer_manager = Arc::new(TransferManager::new());
    let (dcc_tx, mut dcc_rx) = mpsc::unbounded_channel::<protocols::DccEvent>();

    // Config file hot-reload watcher (checks mtime every 5 seconds).
    let (config_reload_tx, mut config_reload_rx) = mpsc::channel::<()>(4);
    tokio::spawn(async move {
        let mut last_mtime = config_mtime();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let current = config_mtime();
            if current != last_mtime {
                last_mtime = current;
                let _ = config_reload_tx.send(()).await;
            }
        }
    });

    // Notifications
    let (notify_tx, mut notify_rx) = mpsc::channel(32);
    let notify_config = NotifyConfig {
        desktop_enabled: config.notifications.desktop_enabled,
        bell_enabled: config.notifications.bell_enabled,
        debounce_ms: config.notifications.debounce_ms,
        extra_highlight_words: config.notifications.extra_highlight_words.clone(),
        protocol_filter: Vec::new(),
        max_body_length: 200,
    };
    let mut notify_engine = NotifyEngine::new(&config.global.nickname, notify_config, notify_tx);

    // Plugins: load built-in (compile-time) plugins first, then scan
    // ~/.nirc/plugins/ for dynamic .so/.dylib plugins .
    let mut plugin_manager = PluginManager::new();
    plugin_manager.register(Box::new(plugins::UrlDetectorPlugin));
    let dyn_loaded = plugin_manager.load_from_dir();
    if dyn_loaded > 0 {
        info!(count = dyn_loaded, "Dynamically loaded plugins from ~/.nirc/plugins/");
    }

    // Pre-compile custom keybindings from config.
    let custom_keybindings = compile_keybindings(&config.keybindings);
    if !custom_keybindings.is_empty() {
        info!(count = custom_keybindings.len(), "Custom keybindings loaded from config");
    }

    // Spawn dispatcher with server entries (for TLS/SASL config lookup)
    let mut dispatcher = Dispatcher::new(dispatcher_cmd_rx, event_tx, config.global.nickname.clone());
    dispatcher.set_server_entries(config.servers.clone());
    dispatcher.set_irc_proxy(&config.global.irc_proxy);
    dispatcher.set_dcc_events(dcc_tx);
    dispatcher.set_realname(&config.global.realname);
    ctx.show_join_quit = dispatcher.show_join_quit.clone();
    dispatcher.set_download_dir(config.transfers.download_path());
    // Feed persisted Matrix tokens into the dispatcher for session resume.
    dispatcher.set_matrix_tokens(ctx.matrix_tokens.clone());
    // Feed persisted Discord tokens into the dispatcher for session resume.
    dispatcher.set_discord_tokens(ctx.discord_tokens.clone());
    let msg_sender = dispatcher.message_sender();
    tokio::spawn(async move { dispatcher.run().await; });

    // System-security watcher: tails fail2ban.log / auth.log / syslog
    // and emits Alert messages for SSH bans, port scans, firewall drops.
    // Disabled by default — the user opts in via [security] in config.toml.
    // Alerts route to a dedicated "VPS" tab + the active tab.
    {
        let sec_config = system::WatcherConfig::from_config(&config.security);
        if sec_config.enabled {
            info!("Starting system-security watcher");
            // Proactively create the VPS tab so it appears in the winlist
            // immediately, rather than only when the first alert arrives.
            // The tab is a non-server tab (so it doesn't get the network-tab
            // treatment) and starts with a brief "watching" notice.
            let vps_idx = ctx.app.ensure_tab(ProtocolType::Irc, "VPS", "VPS Alerts", false);
            if let Some(tab) = ctx.app.tab_at_mut(vps_idx) {
                tab.push(ChatMessage::notice(
                    ProtocolType::Irc, "VPS",
                    "Security watcher started. Monitoring for fail2ban bans, SSH events, port scans, firewall drops, Caddy/nginx/Apache/Varnish errors, MariaDB/PostgreSQL failures, and Node.js/Laravel/Bagisto app errors.",
                ));
                tab.mark_joined();
            }
            system::spawn(sec_config, msg_sender.clone());
        } else {
            debug!("Security watcher disabled by config");
        }
    }
    // msg_sender is dropped here — the security watchers hold their own clones.

    // Autoconnect: iterate `config.global.auto_connect` and issue a
    // `Command::Connect` for each entry. Each entry should be a server name
    // (or address) matching a `[[servers]]` entry in the config — we look up
    // the protocol from `config.servers` (defaulting to IRC if not found).
    // The dispatcher's `connect_irc` will then look up the matching
    // `ServerEntry`, copy its `auto_join` channels into `IrcConfig.channels`,
    // and the IRC backend will JOIN them after registration completes.
    for name in &config.global.auto_connect {
        let proto = config.servers.iter()
            .find(|s| &s.name == name || &s.address == name)
            .map(|s| s.protocol)
            .unwrap_or(ProtocolType::Irc);
        info!(server = %name, protocol = ?proto, "Auto-connecting to server from config");
        let _ = dispatcher_cmd_tx.send(Command::Connect {
            protocol: proto,
            server: name.clone(),
        }).await;
    }

    // Track last-synced tab context to avoid spamming SetTabContext.
    let mut last_synced_tab = String::new();
    let mut last_synced_network: Option<String> = None;
    let mut last_synced_tab_protocol = ProtocolType::Irc;

    info!("All subsystems initialized. Entering main loop.");

    // 200 ms tick (5 fps). Plenty for a chat client — the only animation is
    // the Quake console slide (150 ms) and the transfer ticker (3 s cycle).
    // The previous 80 ms tick (12.5 fps) doubled the per-frame cost of every
    // render-path operation (winlist projection, ChatView message slice, IP
    // footnote, etc.) for no visible benefit. If the user enables the
    // console overlay its slide completes in 200 ms either way.
    let mut reader = EventReader::default();
    let tick_rate = 200u64;
    let mut notification_flash: Option<std::time::Instant> = None;
    let mut last_tick = std::time::Instant::now();
    let mut last_work = std::time::Instant::now();
    let host_exact_colors = tui::host::Host::detect().exact_colors();
    if let Some(note) = tui::host::Host::detect().color_note() {
        ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &note));
    }

    loop {
        // Compute dt for console animation.
        let now = std::time::Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f32();
        last_tick = now;
        // Tick the console animation each frame.
        ctx.console_anim = ctx.console_anim.tick(dt);

        tui.set_mouse(ctx.config.appearance.mouse)?;
        if std::mem::take(&mut ctx.force_redraw) {
            let _ = tui.clear();
        }
        tui.draw(|frame| {
            // ratatui 0.29: Frame has no .clear(). Fill the entire buffer
            // with empty cells to prevent stale artifacts on tab switches.
            let size = frame.area();
            {
                let buf = frame.buffer_mut();
                for y in 0..size.height {
                    for x in 0..size.width {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            cell.reset();
                        }
                    }
                }
            }

            if size.height < 5 || size.width < 20 {
                let msg = ratatui::widgets::Paragraph::new("Terminal too small (need at least 20x5)")
                    .style(Style::default().fg(Color::Red));
                msg.render(size, frame.buffer_mut());
                return;
            }

            let buf = frame.buffer_mut();
            let height = size.height;
            let width = size.width;

            // naim-faithful layout (modernized to Unicode):
            //   ┌──────────────────────────────────────────────┐
            //   │ TOP status bar (1 row)                       │  ← new
            //   │ HH:MM:SS │ nick │ [◆ window] │ ● Proto [Up]  │
            //   ├──────────────────────────────────────────────┤
            //   │                                              │
            //   │ Chat area (LINES-3 rows)                     │
            //   │   (with right-side overlaid winlist)         │
            //   │                                              │
            //   ├──────────────────────────────────────────────┤
            //   │ BOTTOM status bar (1 row)                    │
            //   │ ● Proto │ Nick: name │ Tab: title (N active) │
            //   ├──────────────────────────────────────────────┤
            //   │ Input bar (1 row)                            │
            //   └──────────────────────────────────────────────┘
            //
            // Classic naim used a top status line carrying time/nick/window/
            // connection context, and a bottom input line that echoed the same
            // context as a prompt. We mirror that here: the top bar carries
            // the full context (time + nick + window + protocol + uptime +
            // transfer count + client name); the bottom bar is a slimmer
            // secondary indicator just above the bare input line.
            //
            // Layout heights: top_status=1, bottom_status=1, input=1 →
            // chat_height = LINES - 3. The early `height < 5` guard at the
            // top of this draw closure guarantees chat_height >= 2.
            let top_status_row = 0u16;
            let status_row = height - 2;
            let input_row = height - 1;
            let chat_top = 1u16;
            let chat_height = height - 3;

            // ── TOP status bar (naim-style, modernized with Unicode) ─────
            // When menu bar is active, it replaces the top status bar.
            if ctx.menubar.active {
                render_menubar(Rect::new(0, top_status_row, width, 1), buf, &ctx.menubar, &ctx.palette, &ctx.app);
                // If a dropdown is open, render it overlaying the chat area.
                if ctx.menubar.open_dropdown.is_some() {
                    let dd_area = Rect::new(0, top_status_row, width, height.saturating_sub(2));
                    render_menubar(dd_area, buf, &ctx.menubar, &ctx.palette, &ctx.app);
                }
            } else {
                let top_area = Rect::new(0, top_status_row, width, 1);
                let active_xfers = transfer_manager.list_active().len();
                // Compute the bandwidth summary once per frame. This samples
                // each active transfer's bytes_transferred against the
                // previous frame's sample to compute instantaneous rate.
                // The summary is None when there are no active transfers,
                // which makes the top-right corner fall back to "nirc".
                let xfer_summary = if active_xfers > 0 {
                    Some(transfer_manager.summary())
                } else {
                    None
                };
                render_top_status_bar(top_area, buf, &ctx.app, &ctx.theme, &TopBarInfo {
                    connected: &ctx.connected_protocols,
                    online_since: ctx.online_since,
                    active_transfer_count: active_xfers,
                    xfer_summary: xfer_summary.as_ref(),
                });
            }

            // ── Chat area ──────────────────────────────────────────────────
            let chat_area = Rect::new(0, chat_top, width, chat_height);
            if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
                let at = (tab.scroll, tab.scroll_rows);
                let by = tab.scroll_by;
                let messages = tab.visible_messages(ctx.config.appearance.max_scrollback);
                let colors = core::format::ColorMode {
                    exact: match ctx.config.appearance.colors.as_str() {
                        "24bit" => true,
                        "256" => false,
                        _ => host_exact_colors,
                    },
                    mirc: match ctx.config.appearance.mirc_colors.as_str() {
                        "on" => Some(true),
                        "off" => Some(false),
                        _ => None,
                    },
                };
                let view = |at: (usize, usize)| ChatView::new(messages, &ctx.theme, &ctx.highlight_nicks, at.0)
                    .rows_below(at.1)
                    .timestamps(ctx.config.appearance.show_timestamps)
                    .colors(colors)
                    .found(ctx.search.as_ref().map(|(_, id)| id.as_str()));
                // Stop at the oldest message.
                let at = if at == (0, 0) && by <= 0 { at } else { view(at).scrolled(chat_area, by) };
                view(at).render(chat_area, buf);
                let tab = ctx.app.active_tab_mut();
                (tab.scroll, tab.scroll_rows, tab.scroll_by) = (at.0, at.1, 0);
                ctx.chat_rows = chat_area.height;
            }

            // ── Window list (overlaid on right side of chat area) ─────────
            // Winlist now filters tabs via `Tab::is_in_winlist()`.
            // For IRC, this means only channels the user has actually
            // joined appear in the side menu — no more populating the
            // winlist with every channel we received a NOTICE/NAMES reply
            // about. Non-IRC protocols and non-channel IRC tabs (PMs,
            // server tab) always appear.
            //
            // `Visible` mode (the persistent F4 toggle) shows the winlist
            // even with a single tab; `Auto` and `Hidden` need 2+ tabs so
            // it does not pop up uninvited on the bare Status tab.
            let wl_visible = match ctx.winlist_vis {
                WinlistVis::Visible => true,
                WinlistVis::Hidden => false,
                WinlistVis::Auto => ctx.winlist_show_time
                    .map(|t| t.elapsed().as_secs() < 3).unwrap_or(false),
            };
            let winlist_min_tabs = match ctx.winlist_vis {
                WinlistVis::Visible => 1,   // show even with just the Status tab
                _ => 2,                     // Auto/Hidden require 2+ tabs
            };

            ctx.winlist_area = Rect::ZERO;
            ctx.winlist_rows.clear();
            if wl_visible && ctx.app.tab_count() >= winlist_min_tabs && width > 20 {
                // Filter to tabs that should appear in the winlist. The
                // active tab is always included (even if its `is_in_winlist()`
                // is false, e.g. an IRC channel we just parted but haven't
                // switched away from) so the highlight stays visible.
                let active_id = ctx.app.active_tab().id.clone();
                // Project borrowed tabs into lightweight WinlistEntry values.
                // This avoids deep-cloning every Tab (and its entire Vec<
                // ChatMessage> message history) on every frame — the old
                // `.cloned()` here was the single biggest CPU hog on long-
                // running sessions, easily eating 50% CPU at 12.5 fps once
                // each tab had thousands of messages.
                let (listed, entries): (Vec<usize>, Vec<WinlistEntry<'_>>) = (0..ctx.app.tab_count())
                    .filter_map(|i| ctx.app.tab_at(i).map(|t| (i, t)))
                    .filter(|(_, t)| t.is_in_winlist() || t.id == active_id)
                    .map(|(i, t)| (i, WinlistEntry::from_tab(t)))
                    .unzip();
                if !entries.is_empty() {
                    // Find the active tab's index in the FILTERED list.
                    // The WinlistWidget highlights `active_idx` — passing the
                    // unfiltered index would highlight the wrong tab or
                    // panic if it's out of bounds.
                    let filtered_active = entries.iter().position(|e| e.id == active_id)
                        .unwrap_or(0);
                    let winlistchars = 16u16;
                    let winlistheight = 90u8;
                    let conn_name = ctx.connected_protocols.first()
                        .map(|p| p.label()).unwrap_or("nirc");
                    let winlist = WinlistWidget::new(&entries, filtered_active, &ctx.palette,
                        winlistchars, winlistheight, conn_name)
                        .top_entry(ctx.winlist_top.as_ref().filter(|(id, _)| *id == active_id).map(|(_, top)| *top));
                    if let Some((covered, shown)) = winlist.layout(chat_area) {
                        // The wheel cannot go past the ends of the list.
                        if let Some((_, top)) = &mut ctx.winlist_top { *top = shown.start; }
                        ctx.winlist_area = covered;
                        ctx.winlist_first = Some(shown.start);
                        ctx.winlist_rows.extend_from_slice(&listed[shown]);
                    }
                    winlist.render(chat_area, buf);
                }
            }

            // ── BOTTOM status bar (slim summary, just above input) ───────
            let status_area = Rect::new(0, status_row, width, 1);
            render_status_bar(status_area, buf, &ctx.app, &ctx.theme, &ctx.connected_protocols);

            // Transfer ticker on bottom status bar (right side).
            // Cycles through top 3 downloads, top 3 uploads every 3 seconds.
            // Shows a ticker-style rotating status with direction arrows and
            // progress. Appends local IP as a footnote when space allows.
            let (dl_count, ul_count) = transfer_manager.transfer_counts();
            let total_active = dl_count + ul_count;
            if total_active > 0 {
                // Advance ticker every 3 seconds.
                if ctx.xfer_ticker_timer.elapsed().as_secs() >= 3 {
                    ctx.xfer_ticker_idx = (ctx.xfer_ticker_idx + 1) % (total_active.max(1));
                    ctx.xfer_ticker_timer = std::time::Instant::now();
                }
                // Build merged list: top 3 DLs then top 3 ULs.
                // Iterator chains replace explicit for-loops with push.
                // FileTransfer::progress_percent() centralises the size>0 guard.
                let pct_of = |t: &crate::transfer::FileTransfer| t.progress_percent() as usize;
                let ticker_items: Vec<String> = transfer_manager
                    .top_downloads(3)
                    .into_iter()
                    .map(|t| format!("\u{2193}{} {}%", truncate_to_width(&t.filename, 12), pct_of(&t)))
                    .chain(
                        transfer_manager
                            .top_uploads(3)
                            .into_iter()
                            .map(|t| format!("\u{2191}{} {}%", truncate_to_width(&t.filename, 12), pct_of(&t)))
                    )
                    .collect();
                // Pick the current ticker item (cycle through).
                if !ticker_items.is_empty() {
                    let idx = ctx.xfer_ticker_idx % ticker_items.len();
                    let ticker_text = ticker_items[idx].clone();
                    let xfer_label = format!(" {} ", ticker_text);
                    let xfer_w = xfer_label.chars().count() as u16;
                    // Right-align on the status bar, leaving room for IP footnote.
                    let ip_footnote = format!(" {}", ctx.cached_local_ip);
                    let ip_w = ip_footnote.chars().count() as u16;
                    let total_w = xfer_w + ip_w;
                    if total_w <= width {
                        let xfer_x = width - total_w;
                        buf_set_string(buf, xfer_x, status_row, &xfer_label,
                            Style::default().fg(ctx.theme.accent).bg(ctx.theme.status_bg));
                        // IP footnote in dim style.
                        buf_set_string(buf, width - ip_w, status_row, &ip_footnote,
                            Style::default().fg(Color::DarkGray).bg(ctx.theme.status_bg));
                    } else if xfer_w <= width {
                        // Not enough room for IP — just show the ticker.
                        let xfer_x = width - xfer_w;
                        buf_set_string(buf, xfer_x, status_row, &xfer_label,
                            Style::default().fg(ctx.theme.accent).bg(ctx.theme.status_bg));
                    }
                }
            } else {
                // No active transfers — show IP footnote on the right.
                let ip_footnote = format!(" {}", ctx.cached_local_ip);
                let ip_w = ip_footnote.chars().count() as u16;
                if ip_w <= width {
                    let x = width - ip_w;
                    buf_set_string(buf, x, status_row, &ip_footnote,
                        Style::default().fg(Color::DarkGray).bg(ctx.theme.status_bg));
                }
            }

            // ── ASCII art mode: a warning in the corner ──────────────────
            if ctx.art_mode || !ctx.art.lines.is_empty() {
                let label = match ctx.art.lines.len() {
                    0 => " \u{26a0} ASCII ART MODE \u{b7} paste limit off \u{b7} /art off ".to_owned(),
                    n => format!(" \u{26a0} ASCII ART MODE \u{b7} sending {}/{} \u{b7} Esc stops ", ctx.art.total.saturating_sub(n), ctx.art.total),
                };
                let short = " \u{26a0} ASCII ART ".to_owned();
                let label = if label.chars().count() as u16 <= width { label } else { short };
                let x = width.saturating_sub(label.chars().count() as u16);
                buf_set_string(buf, x, status_row, &label,
                    Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD));
            }

            // ── Input bar (bare, no prompt — naim style) ──────────────────
            let input_area = Rect::new(0, input_row, width, 1);
            render_input_bar(input_area, buf, &ctx.app, &ctx.theme);

            // ── Quake-style console overlay (A8) ───────────────────
            if ctx.console_anim.is_visible() {
                let overlay = ConsoleOverlay::new(&console_buffer, &ctx.palette, ctx.console_anim)
                    .with_max_height(0.6)
                    .with_scroll(ctx.console_scroll);
                overlay.render(Rect::new(0, chat_top, width, chat_height), buf);
            }

            // Notification flash timeout
            if let Some(flash_time) = notification_flash {
                if flash_time.elapsed() >= std::time::Duration::from_millis(1500) {
                    notification_flash = None;
                }
            }
        })?;

        // ── Poll events ───────────────────────────────────────────────────
        // Sync the active tab's protocol+source to the dispatcher
        // so /me, /join, /say, /part route to the correct protocol.
        // Only send when the tab actually changes.
        if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
            let network = ctx.app.current_network().map(str::to_owned);
            if tab.id != last_synced_tab
                || tab.protocol != last_synced_tab_protocol
                || network != last_synced_network
            {
                // Extract source from tab.id ("Mtx:!room:org" → "!room:org").
                // Status is no target: commands that need one do nothing.
                let source = if tab.id == crate::core::app::STATUS_ID { String::new() } else {
                    tab.target().to_owned()
                };
                let _ = dispatcher_cmd_tx.send(Command::SetTabContext {
                    protocol: tab.protocol,
                    source,
                    network: network.clone(),
                }).await;
                last_synced_network = network;
                last_synced_tab.clone_from(&tab.id);
                last_synced_tab_protocol = tab.protocol;
            }
        }

        // Typing or holding a key must not keep messages from arriving.
        let tick = std::time::Duration::from_millis(tick_rate);
        // A drawing with a short pause between its lines sets the pace.
        let tick = if ctx.art.lines.is_empty() || ctx.art_delay.is_zero() { tick } else { tick.min(ctx.art_delay) };
        let due = tick.saturating_sub(last_work.elapsed());
        let event = if due.is_zero() { Some(TuiEvent::Tick) } else { reader.next(due.as_millis().max(1) as u64)? };
        if matches!(event, Some(TuiEvent::Tick)) { last_work = std::time::Instant::now(); }
        match event {
            Some(TuiEvent::Key(key)) if key.code == crossterm::event::KeyCode::Esc && !ctx.art.lines.is_empty() => {
                let left = ctx.art.lines.len();
                let line = ctx.art.lines.front().map(|l| (l.protocol, l.source.clone(), l.network.clone()));
                ctx.art = ArtQueue::default();
                if let Some((protocol, source, network)) = line {
                    ctx.app.route_message(ChatMessage::notice(protocol, &source,
                        &format!("Stopped; {left} lines of the drawing were not sent")).on_network(network.as_deref()));
                }
            }
            Some(TuiEvent::Key(key)) => {
                // Menu bar intercepts ALL keys when active.
                if ctx.menubar.active {
                    use crossterm::event::KeyCode;
                    match key.code {
                        KeyCode::Esc | KeyCode::F(1) => {
                            ctx.menubar.close();
                            continue;
                        }
                        KeyCode::Left => { ctx.menubar.move_left(); continue; }
                        KeyCode::Right => { ctx.menubar.move_right(); continue; }
                        KeyCode::Down => { ctx.menubar.move_down(); continue; }
                        KeyCode::Up => { ctx.menubar.move_up(); continue; }
                        KeyCode::Enter => { ctx.menubar.select(); continue; }
                        _ => { ctx.menubar.close(); } // any other key closes menu
                    }
                    // Fall through: process any pending menu actions below.
                }

                // When console is visible, intercept F1/Escape/PgUp/PgDn for console.
                // The console opens from View > Debug Console; F1 or Esc closes it.
                if ctx.console_anim.is_visible() {
                    use crossterm::event::KeyCode;
                    match key.code {
                        KeyCode::F(1) | KeyCode::Esc => {
                            ctx.console_anim = ctx.console_anim.hide();
                            ctx.console_scroll = 0;
                            continue;
                        }
                        KeyCode::PageUp => {
                            ctx.console_scroll = ctx.console_scroll.saturating_add(10)
                                .min(console_buffer.len());
                            continue;
                        }
                        KeyCode::PageDown => {
                            ctx.console_scroll = ctx.console_scroll.saturating_sub(10);
                            continue;
                        }
                        _ => {}  // fall through to normal input handling
                    }
                }

                // Keys bound at runtime with /bind run their command as if typed.
                let runtime_binding = ctx.var_store.list_bindings().into_iter()
                    .find(|(name, _)| parse_key_binding(name).is_some_and(|k| k.code == key.code && k.modifiers == key.modifiers))
                    .map(|(_, command)| command);
                let action = match runtime_binding {
                    Some(command) => InputAction::SendMessage(command),
                    None => handle_input_key(key, &mut ctx.app, Some(&custom_keybindings)),
                };
                match action {
                    InputAction::None => {}
                    InputAction::SendMessage(body) => {
                        // In a drawing a / or $ is only a stroke of it.
                        let art = ctx.art_mode && body.contains('\n');
                        // Apply /eval / alias / variable expansion before sending.
                        let expanded = if art { body.clone() } else { ctx.var_store.eval_full(&body) };
                        let (tab_protocol, tab_id, nickname) = {
                            let tab = ctx.app.active_tab();
                            (tab.protocol, tab.id.clone(), ctx.app.nick().to_owned())
                        };
                        let tab_network = ctx.app.active_tab().network.clone();
                        let send_to = format!("{}:{}", tab_protocol.tag(), ctx.app.active_tab().address());
                        // Extract just the target part from the tab id for the
                        // echo message source. Tab id is "PROTO:target" (e.g.
                        // "IRC:#sourcemage"); ChatMessage source must be just the
                        // target so route_message doesn't create a ghost tab
                        // with a doubled prefix ("IRC:IRC:#sourcemage").
                        let tab_target = tab_id.split_once(':').map(|(_, t)| t).unwrap_or(&tab_id);
                        if ctx.online_since.is_none() {
                            ctx.online_since = Some(std::time::Instant::now());
                        }
                        // If expansion produced a slash command, route as command.
                        if !art && expanded.starts_with('/') {
                            // A command is one line, also when it was pasted.
                            let expanded = expanded.replace('\n', " ");
                            if let Some(cmd) = parse_command(&expanded) {
                                if matches!(&cmd, Command::Quit { .. }) {
                                    let _ = dispatcher_cmd_tx.send(Command::Quit { reason: None }).await;
                                    plugin_manager.dispatch_hook(&HookEvent::Shutdown);
                                    break;
                                }
                                let hook_result = plugin_manager.dispatch_hook(&HookEvent::PreCommand(cmd.clone()));
                                if matches!(hook_result, HookResult::Consume) {
                                    debug!("Command consumed by plugin");
                                    continue;
                                }
                                handle_user_command(&cmd, &mut ctx, &dispatcher_cmd_tx,
                                    &transfer_manager, &mut plugin_manager,
                                    &mut notify_engine, &logger).await;
                                continue;
                            }
                            // `//text` sends the literal "/text"; any other
                            // unknown command goes to a plugin or is refused,
                            // never sent as chat (a mistyped /msg must not
                            // leak its text into the channel).
                            if !expanded.starts_with("//") {
                                let reply = run_plugin_command(&mut plugin_manager, &expanded);
                                ctx.app.route_message(reply);
                                continue;
                            }
                        }
                        let expanded = expanded.strip_prefix('/').filter(|_| !art && expanded.starts_with("//")).map(str::to_owned).unwrap_or(expanded);
                        if refuse_status_text(&mut ctx.app) { continue; }
                        // User typed input — release scroll lock on the active tab.
                        ctx.app.active_tab_mut().scroll_to(0);
                        // Bump the active tab's last-activity timestamp so Ctrl-N
                        // priority ordering treats a tab the user is actively
                        // sending into as "conversed" even before the echo round-trips.
                        ctx.app.active_tab_mut().note_user_activity();

                        if art {
                            let lines = crate::core::throttle::InputThrottle::art_lines(&expanded);
                            if ctx.art.lines.is_empty() { ctx.art.total = 0; }
                            ctx.art.total += lines.len();
                            ctx.art.lines.extend(lines.into_iter().map(|body| ArtLine {
                                tab_id: tab_id.clone(), protocol: tab_protocol, source: tab_target.to_owned(),
                                network: tab_network.clone(), send_to: send_to.clone(), nick: nickname.clone(), body,
                            }));
                            send_art(&mut ctx, &dispatcher_cmd_tx, &logger, &mut plugin_manager);
                            continue;
                        }

                        // ── Input throttle + line guard ───────────────────────────
                        // Guards against accidentally spamming a channel with
                        // 20+ lines. Two protections apply here:
                        //   1. Split `expanded` on newlines (paste guard) — cap
                        //      the number of lines we'll send in one submission.
                        //   2. Apply a sliding-window rate limit so a stuck key
                        //      or rapid-fire Enter can't flood the channel.
                        // See `core::throttle` for the full rationale.
                        let lines_to_send =
                            crate::core::throttle::InputThrottle::split_lines(&expanded);
                        // IRC sends a long line as several messages.
                        let lines_to_send = if tab_protocol == ProtocolType::Irc {
                            crate::core::throttle::InputThrottle::cut_lines(lines_to_send, 400)
                        } else { lines_to_send };
                        if lines_to_send.is_empty() {
                            // Input was empty after trimming (e.g. just whitespace
                            // or a single newline) — silently drop, same as the
                            // empty-input case above.
                            continue;
                        }
                        let now = std::time::Instant::now();
                        let allowed_count = match ctx.input_throttle.check(lines_to_send.len(), now) {
                            crate::core::throttle::ThrottleDecision::Allow { lines_sent } => lines_sent,
                            crate::core::throttle::ThrottleDecision::Reject { lines_sent, dropped, reason } => {
                                if !reason.is_empty() {
                                    let warn = ChatMessage::notice(
                                        tab_protocol, tab_target, &reason,
                                    ).on_network(tab_network.as_deref());
                                    ctx.app.route_message(warn);
                                }
                                debug!(
                                    requested = lines_to_send.len(),
                                    allowed = lines_sent,
                                    dropped,
                                    "input throttled",
                                );
                                lines_sent
                            }
                        };
                        if allowed_count == 0 {
                            // All lines were rejected. Skip the send entirely —
                            // the user can re-try once the window slides.
                            continue;
                        }
                        // Send each allowed line as a separate message. Each
                        // line gets its own local echo + dispatcher forward.
                        // The original single-line fast path is preserved when
                        // `allowed_count == 1` (the overwhelmingly common case).
                        for line_body in lines_to_send.iter().take(allowed_count) {
                            let echo = ChatMessage::text(tab_protocol, tab_target, &nickname, line_body, true).on_network(tab_network.as_deref());
                            ctx.app.route_message(echo.clone());
                            // The echo goes to the active tab, which the user is
                            // looking at — clear the unread bump so the winlist
                            // doesn't falsely show it as having new messages.
                            ctx.app.active_tab_mut().mark_read();
                            logger.log(&echo, echo.network.as_deref().unwrap_or(&ctx.irc_server_hint));
                            plugin_manager.dispatch_hook(&HookEvent::MessageReceived(echo));
                            let _ = dispatcher_cmd_tx.send(Command::Msg {
                                target: send_to.clone(),
                                body: line_body.clone(),
                            }).await;
                        }
                    }
                    InputAction::Command(cmd) => {
                        let hook_result = plugin_manager.dispatch_hook(&HookEvent::PreCommand(cmd.clone()));
                        if matches!(hook_result, HookResult::Consume) {
                            debug!("Command consumed by plugin");
                            continue;
                        }
                        handle_user_command(&cmd, &mut ctx, &dispatcher_cmd_tx,
                            &transfer_manager, &mut plugin_manager,
                            &mut notify_engine, &logger).await;
                    }
                    InputAction::Quit => {
                        let _ = dispatcher_cmd_tx.send(Command::Quit { reason: None }).await;
                        plugin_manager.dispatch_hook(&HookEvent::Shutdown);
                        break;
                    }
                    InputAction::NextWindow => {
                        let next = ctx.app.next_cyclable_tab(ctx.active_tab_idx);
                        show_window(&mut ctx, next);
                    }
                    InputAction::PrevWindowTab if !ctx.app.active_tab().input.is_empty() => {}
                    InputAction::PrevWindow | InputAction::PrevWindowTab => {
                        let prev = ctx.app.prev_tab_by_priority(ctx.active_tab_idx);
                        show_window(&mut ctx, prev);
                    }
                    InputAction::JumpUnread | InputAction::NextActiveBuffer => {
                        // Ctrl-N, Ctrl-A: waiting windows first, then in order.
                        let next = ctx.app.next_window();
                        show_window(&mut ctx, next);
                    }
                    InputAction::JumpBack => {
                        if ctx.prev_tab_idx != ctx.active_tab_idx {
                            let prev = ctx.prev_tab_idx;
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(prev);
                            ctx.active_tab_idx = prev;
                        }
                    }
                    InputAction::ToggleMenu => {
                        ctx.menubar.toggle();
                    }
                    InputAction::CycleWinlist => {
                        ctx.winlist_vis = match ctx.winlist_vis {
                            WinlistVis::Auto => WinlistVis::Visible,
                            WinlistVis::Visible => WinlistVis::Hidden,
                            WinlistVis::Hidden => WinlistVis::Auto,
                        };
                    }
                    InputAction::ToggleJoinQuit => {
                        let shown = !ctx.show_join_quit.fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
                        ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status",
                            if shown { "Join, part and quit notices are shown" } else { "Join, part and quit notices are hidden" }));
                    }
                    InputAction::TabComplete => {
                        if ctx.app.active_tab().input.is_empty() {
                            let next = ctx.app.next_cyclable_tab(ctx.active_tab_idx);
                            show_window(&mut ctx, next);
                        } else {
                            ctx.app.complete_word();
                        }
                    }
                    // A page, less two rows to read on from.
                    InputAction::ScrollUp => ctx.app.active_tab_mut().scroll_by += ctx.chat_rows.saturating_sub(2).max(1) as isize,
                    InputAction::ScrollDown => ctx.app.active_tab_mut().scroll_by -= ctx.chat_rows.saturating_sub(2).max(1) as isize,
                    InputAction::PrevBuffer => {
                        let prev = ctx.app.prev_tab_by_priority(ctx.active_tab_idx);
                        show_window(&mut ctx, prev);
                    }
                    InputAction::HighlightCycle => {
                        // Ctrl-Z: cycle through recent highlight nicks, scroll to their message.
                        if ctx.highlight_senders.is_empty() {
                            ctx.highlight_senders = ctx.app.recent_senders(50);
                            ctx.highlight_cycle_idx = 0;
                        }
                        if !ctx.highlight_senders.is_empty() {
                            let (ref nick, msg_idx) = ctx.highlight_senders[ctx.highlight_cycle_idx];
                            let id = ctx.app.active_tab().id.clone();
                            let notice = ChatMessage::notice(
                                ctx.app.active_tab().protocol,
                                id.split_once(':').map_or(id.as_str(), |(_, target)| target),
                                &format!("[highlight] {}", nick),
                            );
                            ctx.app.route_message(notice);
                            if let Some(_tab) = ctx.app.tab_at(ctx.active_tab_idx) {
                                let total = ctx.app.tab_message_count(ctx.active_tab_idx);
                                let offset = total.saturating_sub(msg_idx);
                                ctx.app.active_tab_mut().scroll_to(offset);
                            }
                            ctx.highlight_cycle_idx = (ctx.highlight_cycle_idx + 1) % ctx.highlight_senders.len();
                        }
                    }
                    InputAction::DeleteChar => {
                        // Del key: delete the character at the cursor position.
                        ctx.app.delete_char();
                    }
                    InputAction::ScrollToBottom => {
                        // Ins key: scroll to bottom (release scroll lock).
                        ctx.app.active_tab_mut().scroll_to(0);
                    }
                }
            }
            Some(TuiEvent::Resize) => {}
            // The menu and the console lie over the windows.
            Some(TuiEvent::Click(..)) if ctx.menubar.active => ctx.menubar.close(),
            Some(TuiEvent::Wheel { .. }) if ctx.menubar.active => {}
            Some(TuiEvent::Wheel { up, .. }) if ctx.console_anim.is_visible() => {
                ctx.console_scroll = if up { (ctx.console_scroll + 3).min(console_buffer.len()) } else { ctx.console_scroll.saturating_sub(3) };
            }
            Some(TuiEvent::Click(..)) if ctx.console_anim.is_visible() => {}
            Some(TuiEvent::Click(x, y)) => {
                // The first row of the list is its header.
                if ctx.winlist_area.contains((x, y).into()) && y > ctx.winlist_area.y {
                    if let Some(&idx) = ctx.winlist_rows.get((y - ctx.winlist_area.y - 1) as usize) {
                        // Leave the list as it is, so that the next name
                        // stays where the pointer is.
                        let top = ctx.app.tab_at(idx).map(|t| t.id.clone()).zip(ctx.winlist_first);
                        show_window(&mut ctx, idx);
                        ctx.winlist_top = top;
                    }
                }
            }
            Some(TuiEvent::Wheel { up, at }) if ctx.winlist_area.contains(at.into()) => {
                if let Some(first) = ctx.winlist_first {
                    let top = if up { first.saturating_sub(3) } else { first + 3 };
                    ctx.winlist_top = Some((ctx.app.active_tab().id.clone(), top));
                    bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                }
            }
            Some(TuiEvent::Wheel { up, .. }) => {
                ctx.app.active_tab_mut().scroll_by += if up { 3 } else { -3 };
            }
            Some(TuiEvent::Paste(text)) => {
                // Lines stay apart; Enter sends them one by one.
                let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
                // A drawing keeps its colour codes.
                let keep = |c: char| !c.is_control() || c == '\n'
                    || (ctx.art_mode && matches!(c, '\x02' | '\x03' | '\x04' | '\x0f' | '\x11' | '\x16' | '\x1b' | '\x1d' | '\x1e' | '\x1f'));
                let text: String = text.trim_end_matches('\n').chars().filter(|c| keep(*c)).collect();
                if ctx.app.insert_text(&text) > 0 {
                    // Once for each paste, which can arrive in parts.
                    let again = ctx.paste_cut.is_some_and(|t| t.elapsed().as_secs() < 2);
                    ctx.paste_cut = Some(std::time::Instant::now());
                    if !again {
                        let tab = ctx.app.active_tab();
                        let (protocol, target, network) = (tab.protocol, tab.target().to_owned(), tab.network.clone());
                        let note = format!("That paste is too long: only the first {} KiB are in the input line.{}",
                            ctx.app.input_limit / 1024, if ctx.art_mode { "" } else { " For large ASCII art: /art" });
                        ctx.app.route_message(ChatMessage::notice(protocol, &target, &note).on_network(network.as_deref()));
                    }
                }
            }
            Some(TuiEvent::Tick) => {
                send_art(&mut ctx, &dispatcher_cmd_tx, &logger, &mut plugin_manager);
                // Config hot-reload: check if config file changed.
                while config_reload_rx.try_recv().is_ok() {
                    let new_config = load_config();
                    info!(theme = %new_config.appearance.theme, scrollback = new_config.appearance.max_scrollback, "Config hot-reloaded");
                    apply_loaded_config(&mut ctx, new_config);
                    ctx.last_config_mtime = config_mtime();
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                        &format!("Config reloaded from {}", config::config_path().display()));
                    ctx.app.route_message(msg);
                }

                // Update terminal title when active tab changes.
                let new_title = compute_terminal_title(&ctx);
                if new_title != ctx.last_terminal_title {
                    set_terminal_title(&new_title);
                    ctx.last_terminal_title = new_title;
                }

                // Periodic scrollback save (every 30 seconds).
                if ctx.last_history_save.elapsed() >= std::time::Duration::from_secs(30) {
                    history::save_all(&ctx.app, ctx.config.appearance.max_scrollback, &mut ctx.saved_history);
                    ctx.last_history_save = std::time::Instant::now();
                }

                // Refresh cached local IP every 60s. The footer renders this
                // every frame; doing the socket/bind/connect/getsockname/close
                // syscall dance per-frame was a measurable CPU contributor.
                // 60s is plenty — the IP essentially never changes mid-session.
                if ctx.cached_local_ip_at.elapsed() >= std::time::Duration::from_secs(60) {
                    ctx.cached_local_ip = local_ip_str();
                    ctx.cached_local_ip_at = std::time::Instant::now();
                }

                // Process any pending menu bar actions.
                while let Some(action_str) = ctx.menubar.pop_action() {
                    match action_str.as_str() {
                        "/quit" => {
                            let _ = dispatcher_cmd_tx.send(Command::Quit { reason: None }).await;
                            plugin_manager.dispatch_hook(&HookEvent::Shutdown);
                            // will break on next loop iteration
                        }
                        "__server_list" => {
                            // List connected servers across all tabs.
                            let mut lines = String::from("Connected servers:\n");
                            for (protocol, name) in ctx.app.networks() {
                                lines.push_str(&format!("  {protocol} {name}\n"));
                            }
                            if ctx.app.networks().is_empty() {
                                lines.push_str("(no connections)\n");
                            }
                            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &lines);
                            ctx.app.route_message(msg);
                        }
                        "__internal:ctrl_n" => {
                            let next = ctx.app.next_window();
                            show_window(&mut ctx, next);
                        }
                        "__internal:redraw" => ctx.force_redraw = true,
                        "__internal:console" => ctx.console_anim = ctx.console_anim.toggle(),
                        s if s.starts_with("__prompt:") => {
                            // Inject a command prefix into the input bar for the user
                            // to complete. e.g. "__prompt:/join " → input becomes "/join "
                            let prefix = s.strip_prefix("__prompt:").unwrap_or("");
                            ctx.app.active_tab_mut().input = prefix.to_owned();
                            ctx.app.active_tab_mut().input_cursor = prefix.len();
                        }
                        _ => {
                            // Feed the action as a command. If it needs arguments that
                            // are missing, parse_command returns None — in that case
                            // inject the command into the input bar for the user to complete.
                            let cmd_str = if action_str.starts_with('/') {
                                action_str.clone()
                            } else {
                                format!("/{}", action_str)
                            };
                            if let Some(cmd) = parse_command(&cmd_str) {
                                handle_user_command(&cmd, &mut ctx, &dispatcher_cmd_tx,
                                    &transfer_manager, &mut plugin_manager,
                                    &mut notify_engine, &logger).await;
                            } else {
                                // parse_command failed (likely missing required args).
                                // Inject into input bar so the user can complete it.
                                let prompt = format!("{} ", cmd_str);
                                ctx.app.active_tab_mut().input = prompt.clone();
                                ctx.app.active_tab_mut().input_cursor = prompt.len();
                            }
                        }
                    }
                }

                while let Ok(event) = event_rx.try_recv() {
                    match event {
                        DispatcherEvent::Message(msg) => {
                            // Intercept Matrix token notices for persistence.
                            // The token is emitted by matrix.rs as a notice with prefix
                            // "[matrix-token]". We parse it, store it, and DON'T display
                            // the raw token to the user.
                            #[cfg(feature = "matrix")]
                            let from_matrix = msg.protocol == ProtocolType::Matrix;
                            #[cfg(not(feature = "matrix"))]
                            let from_matrix = false;
                            if from_matrix && msg.body.starts_with("[matrix-token] ")
                            {
                                let token_line = msg.body.strip_prefix("[matrix-token] ").unwrap_or("");
                                // Parse: user_id=@alice:matrix.org device_id=ABCD access_token=syt_...
                                let mut user_id = String::new();
                                let mut device_id = String::new();
                                let mut access_token = String::new();
                                for part in token_line.split_whitespace() {
                                    if let Some(v) = part.strip_prefix("user_id=") { user_id = v.to_owned(); }
                                    else if let Some(v) = part.strip_prefix("device_id=") { device_id = v.to_owned(); }
                                    else if let Some(v) = part.strip_prefix("access_token=") { access_token = v.to_owned(); }
                                }
                                if !access_token.is_empty() {
                                    ctx.matrix_tokens.insert(ctx.irc_server_hint.clone(), (user_id, device_id, access_token));
                                    // Persist to disk so tokens survive restarts.
                                    save_matrix_tokens(&ctx.matrix_tokens);
                                    debug!("Matrix token persisted for {}", ctx.irc_server_hint);
                                }
                                // Don't route the token to the TUI — it's sensitive.
                                continue;
                            }

                            // Intercept Discord session notices for persistence.
                            #[cfg(feature = "discord")]
                            let from_discord = msg.protocol == ProtocolType::Discord;
                            #[cfg(not(feature = "discord"))]
                            let from_discord = false;
                            if from_discord && msg.body.starts_with("[discord-session] ")
                            {
                                let line = msg.body.strip_prefix("[discord-session] ").unwrap_or("");
                                let mut session_id: Option<String> = None;
                                for part in line.split_whitespace() {
                                    if let Some(v) = part.strip_prefix("session_id=") { session_id = Some(v.to_owned()); }
                                }
                                if session_id.is_some() {
                                    // Parse optional sequence from [discord-session] line.
                                    let mut seq: Option<u64> = None;
                                    for part in line.split_whitespace() {
                                        if let Some(v) = part.strip_prefix("sequence=") {
                                            seq = v.parse::<u64>().ok();
                                        }
                                    }
                                    ctx.discord_tokens.insert(ctx.irc_server_hint.clone(), (session_id, seq));
                                    save_discord_tokens(&ctx.discord_tokens);
                                    debug!("Discord session persisted for {}", ctx.irc_server_hint);
                                }
                                continue;
                            }

                            // From the server's history: no alerts, and nothing
                            // a plugin should answer now.
                            if msg.replay {
                                let hint = msg.network.clone().unwrap_or_else(|| ctx.irc_server_hint.clone());
                                let logged = ctx.app.logged(&msg);
                                if ctx.app.route_replay(msg) { logger.log(&logged, &hint); }
                                continue;
                            }

                            let hook = plugin_manager.dispatch_hook(&HookEvent::MessageReceived(msg.clone()));
                            // A plugin's reply shows on Status; the message itself still goes through.
                            if let HookResult::Response(text) = &hook {
                                ctx.app.route_message(ChatMessage::notice(msg.protocol, "Status", text));
                            }
                            match hook {
                                HookResult::Pass | HookResult::Response(_) => {
                                    if notify_engine.on_message(&msg) {
                                        notification_flash = Some(std::time::Instant::now());
                                    }
                                    // Detect IRC server NICK confirmation to
                                    // keep ctx.app.nickname in sync (handles server-forced
                                    // nick changes or rejections).
                                    if msg.protocol == ProtocolType::Irc
                                        && msg.body.starts_with("You are now known as ")
                                    {
                                        if let Some(new_nick) = msg.body.strip_prefix("You are now known as ") {
                                            match &msg.network {
                                                Some(n) => ctx.app.set_network_nick(n, new_nick),
                                                None => ctx.app.nickname = new_nick.to_owned(),
                                            }
                                            sync_nicks(&mut ctx, &mut notify_engine);
                                        }
                                    }
                                    // Track joined/parted IRC channels in
                                    // `session_state` so `/save` can persist
                                    // them. The IRC backend phrases our own
                                    // JOIN/PART/KICK as "You joined #foo",
                                    // "You left #foo", "You were kicked from
                                    // #foo by X" — we parse the channel name
                                    // out of the body.
                                    let hint = msg.network.clone().unwrap_or_else(|| ctx.irc_server_hint.clone());
                                    if msg.protocol == ProtocolType::Irc && msg.kind == MessageKind::Notice {
                                        track_irc_channel_change(&mut ctx.session_state, &msg.body, &hint);
                                    }
                                    // per-channel logging.
                                    logger.log(&ctx.app.logged(&msg), &hint);
                                    ctx.app.route_message(msg);
                                }
                                HookResult::Consume => { debug!("Message consumed by plugin"); }
                                HookResult::Modified(modified) => {
                                    if let HookEvent::MessageReceived(m) = modified {
                                        let hint = m.network.clone().unwrap_or_else(|| ctx.irc_server_hint.clone());
                                        // Apply the same channel tracking to
                                        // plugin-modified messages.
                                        if m.protocol == ProtocolType::Irc && m.kind == MessageKind::Notice {
                                            track_irc_channel_change(&mut ctx.session_state, &m.body, &hint);
                                        }
                                        logger.log(&ctx.app.logged(&m), &hint);
                                        ctx.app.route_message(m);
                                    }
                                }
                            }
                        }
                        DispatcherEvent::ProtocolConnected { protocol, ref server } => {
                            if !ctx.connected_protocols.contains(&protocol) {
                                ctx.connected_protocols.push(protocol);
                            }
                            // Remember the server hint for the logger and token keying.
                            // update for both IRC and Matrix (was IRC-only).
                            if !server.is_empty() {
                                ctx.irc_server_hint = server.clone();
                            }
                            if ctx.online_since.is_none() {
                                ctx.online_since = Some(std::time::Instant::now());
                            }
                            // Track live session state so `/save` can persist
                            // the connection. We look up the matching
                            // `ServerEntry` from the startup config to copy
                            // its address/TLS/extra fields — that way ad-hoc
                            // `/connect irc.libera.chat` (no config entry)
                            // still saves with a usable address, and a
                            // `/connect libera` (matches a config entry)
                            // preserves the entry's TLS/SASL settings.
                            if !server.is_empty() {
                                let entry = ctx.config.servers.iter()
                                    .find(|e| &e.name == server || &e.address == server)
                                    .cloned();
                                let state = ctx.session_state
                                    .entry((protocol, server.clone()))
                                    .or_default();
                                if let Some(e) = &entry {
                                    if state.address.is_empty() {
                                        state.address = e.address.clone();
                                    }
                                    state.tls = e.tls;
                                    // Preserve SASL/extra settings from the
                                    // config entry so they round-trip. We
                                    // don't merge — we take the config's
                                    // extras verbatim, since they may contain
                                    // secrets (sasl_password, bot_token) we
                                    // never want to lose from a `/save`.
                                    if state.extra.is_empty() {
                                        state.extra = e.extra.clone();
                                    }
                                } else if state.address.is_empty() {
                                    // Ad-hoc connect with no config entry —
                                    // use the server name as the address.
                                    state.address = server.clone();
                                    // Heuristic: standard TLS port 6697
                                    // implies TLS, matching the dispatcher.
                                    state.tls = server.ends_with(":6697")
                                        || (protocol == ProtocolType::Irc
                                            && !server.contains(':')
                                            && cfg!(target_os = "linux"));
                                }
                            }
                            // Server messages of every network share the Status
                            // window (an ADC hub has its own). Show it.
                            if !server.is_empty() {
                                let idx = ctx.app.add_network(protocol, server);
                                show_window(&mut ctx, idx);
                            }
                            plugin_manager.dispatch_hook(&HookEvent::ProtocolConnected { protocol, server: server.clone() });
                        }
                        DispatcherEvent::NetworkDisconnected { ref name } => {
                            ctx.session_state.remove(&(ProtocolType::Irc, name.clone()));
                            ctx.app.remove_network(ProtocolType::Irc, name);
                        }
                        DispatcherEvent::ProtocolDisconnected { protocol, ref reason } => {
                            ctx.art.lines.retain(|l| l.protocol != protocol);
                            ctx.connected_protocols.retain(|p| *p != protocol);
                            // Remove all session-state entries for this
                            // protocol (a protocol disconnect drops every
                            // server on that protocol — for IRC that's
                            // typically just one). We keep the entry around
                            // if `reason` suggests a transient reconnect
                            // (auto_reconnect path), so a brief disconnect
                            // doesn't wipe the channel list before the
                            // reconnect completes. Heuristic: if reason
                            // contains "Disconnected by user" we wipe;
                            // otherwise (server-side disconnect, ping
                            // timeout) we keep the state for the reconnect.
                            let is_user_initiated = reason.contains("Disconnected by user");
                            if is_user_initiated {
                                let keys_to_remove: Vec<_> = ctx.session_state.keys()
                                    .filter(|(p, _)| *p == protocol)
                                    .cloned()
                                    .collect();
                                for key in keys_to_remove {
                                    ctx.app.remove_network(protocol, &key.1);
                                    ctx.session_state.remove(&key);
                                }
                            }
                            plugin_manager.dispatch_hook(&HookEvent::ProtocolDisconnected { protocol, reason: reason.clone() });
                        }
                        DispatcherEvent::LocalEvent { name, data } => {
                            match name.as_str() {
                                "open_query" => {
                                    // /dm or /query: open a query window for the target.
                                    let tab = ctx.app.active_tab();
                                    let proto = tab.protocol;
                                    let idx = ctx.app.open_window(proto, &data);
                                    show_window(&mut ctx, idx);
                                }
                                _ => {
                                    // Generic local event: show as notice in Status.
                                    #[cfg(feature = "matrix")]
                                    let proto = if name.starts_with("matrix_") { ProtocolType::Matrix } else { ProtocolType::Irc };
                                    #[cfg(not(feature = "matrix"))]
                                    let proto = ProtocolType::Irc;
                                    let msg = ChatMessage::notice(proto, "Status", &format!("[{}] {}", name, data));
                                    ctx.app.route_message(msg);
                                }
                            }
                        }
                    }
                }
                while let Ok(ev) = dcc_rx.try_recv() {
                    let auto = match &ev {
                        protocols::DccEvent::IncomingOffer { id, sender, .. } if ctx.config.transfers.auto_accepts(sender) => Some(id.clone()),
                        _ => None,
                    };
                    if let Some(msg) = apply_dcc_event(&transfer_manager, ev) {
                        ctx.app.route_message(msg);
                    }
                    if let Some(id) = auto {
                        accept_file(&mut ctx, &dispatcher_cmd_tx, &transfer_manager, &id, "").await;
                    }
                }
                while let Ok(notif) = notify_rx.try_recv() {
                    if matches!(notif.urgency, NotificationUrgency::Normal | NotificationUrgency::Critical) {
                        eprint!("\x07");
                    }
                    desktop_notify(&notif);
                }
            }
            None => {}
        }
    }

    // Save scrollback to disk on clean exit.
    history::save_all(&ctx.app, ctx.config.appearance.max_scrollback, &mut ctx.saved_history);
    // Let the goodbye reach the servers.
    if !ctx.connected_protocols.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    // flush log files on shutdown.
    logger.flush();
    info!("nirc-rs shutting down");
    Ok(())
}

/// A slash command no built-in knows: run it through the plugin that
/// registered it (checking its minimum argument count), or say it is unknown.
fn run_plugin_command(plugins: &mut PluginManager, line: &str) -> ChatMessage {
    let mut words = line.trim_start_matches('/').split_whitespace();
    let name = words.next().unwrap_or("").to_lowercase();
    let args: Vec<String> = words.map(str::to_owned).collect();
    let status = |text: &str| ChatMessage::notice(ProtocolType::Irc, "Status", text);
    match plugins.command_spec(&name) {
        None => ChatMessage::error(ProtocolType::Irc, "Status", &format!("Unknown command /{name} (see /help; use //{name} to send it as text)")),
        Some(spec) if args.len() < spec.min_args => status(&format!("Usage: /{name}: {}", spec.help)),
        Some(_) => match plugins.handle_command(&name, &args) {
            Some(reply) => status(&reply),
            None => status(&format!("/{name}: no reply from its plugin")),
        },
    }
}

/// "Title (n):" followed by one "name<sep>value" line per entry.
fn listing(title: &str, entries: Vec<(String, String)>, sep: &str) -> String {
    if entries.is_empty() {
        return format!("{title}: none");
    }
    let lines: Vec<String> = entries.iter().map(|(k, v)| format!("  {k}{sep}{v}")).collect();
    format!("{title} ({}):\n{}", entries.len(), lines.join("\n"))
}

/// `~` and `~/...` expanded against the home directory.
fn expand_home(path: &str) -> std::path::PathBuf {
    match (path.strip_prefix('~'), dirs::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => std::path::PathBuf::from(path),
    }
}

/// `/sendfile` and `/xfer`: add the file to the transfer list and have the
/// IRC connection offer it over DCC. Other protocols have no file transfer.
async fn offer_file(
    ctx: &mut AppContext,
    dispatcher_cmd_tx: &mpsc::Sender<Command>,
    transfer_manager: &Arc<TransferManager>,
    proto: ProtocolType,
    target: &str,
    path: &str,
) {
    let msg = if proto != ProtocolType::Irc {
        ChatMessage::error(proto, target, &format!("File transfer works over IRC (DCC); {proto} has no file transfer in nirc-rs"))
    } else {
        match transfer_manager.queue_send(proto, target, &expand_home(path)) {
            Ok(id) => {
                let t = transfer_manager.get(&id);
                let (name, size, full) = t.map(|t| (t.filename, t.file_size, t.local_path.display().to_string())).unwrap_or_default();
                let _ = dispatcher_cmd_tx.send(Command::DccOffer { target: target.to_owned(), path: full, transfer_id: id.clone() }).await;
                ChatMessage::notice(proto, target, &format!("{id}: offering {name} ({size} bytes) to {target}"))
            }
            Err(e) => ChatMessage::error(proto, target, &format!("Cannot send {path}: {e}")),
        }
    };
    ctx.app.route_message(msg);
}

/// `/acceptfile <id> [folder]`: check the offer and the folder, then hand
/// the accept to the IRC connections. The folder defaults to the user's
/// download folder, else the home folder.
async fn accept_file(
    ctx: &mut AppContext,
    dispatcher_cmd_tx: &mpsc::Sender<Command>,
    transfer_manager: &Arc<TransferManager>,
    id: &str,
    folder: &str,
) {
    let pending = transfer_manager.get(&id.to_owned())
        .filter(|t| t.direction == transfer::TransferDirection::Receive && t.state == transfer::TransferState::Pending);
    let dir = if folder.is_empty() {
        ctx.config.transfers.download_path()
    } else {
        expand_home(folder)
    };
    let msg = match pending {
        None => ChatMessage::error(ProtocolType::Irc, "Status", &format!("No pending incoming transfer {id} (see /transfers)")),
        Some(_) if !dir.is_dir() => ChatMessage::error(ProtocolType::Irc, "Status", &format!("{} is not a folder", dir.display())),
        Some(t) => {
            let _ = dispatcher_cmd_tx.send(Command::AcceptFile { transfer_id: id.to_owned(), save_path: dir.display().to_string() }).await;
            ChatMessage::notice(t.protocol, &t.peer, &format!("{id}: receiving {} from {} into {}", t.filename, t.peer, dir.display()))
        }
    };
    ctx.app.route_message(msg);
}

/// Apply one DCC event to the transfer list; returns the notice to show, if any.
fn apply_dcc_event(tm: &TransferManager, ev: protocols::DccEvent) -> Option<ChatMessage> {
    use protocols::DccEvent as E;
    let peer_of = |id: &String| tm.get(id).map(|t| t.peer).unwrap_or_else(|| "Status".to_owned());
    match ev {
        // The IRC connection already showed the offer with its id.
        E::IncomingOffer { id, sender, filename, size, .. } => {
            tm.queue_receive(id, ProtocolType::Irc, &sender, &filename, size);
            None
        }
        E::Offered { id, nick, addr, .. } => Some(ChatMessage::notice(ProtocolType::Irc, &nick, &format!(
            "{id}: listening on {addr}; {nick} has {}s to accept", protocols::dcc::ACCEPT_TIMEOUT.as_secs()))),
        E::Started { id } => { tm.update_state(&id, transfer::TransferState::Active); None }
        E::Progress { id, bytes, .. } => { tm.update_progress(&id, bytes); None }
        E::Complete { id, path, sha256, bytes } => {
            tm.complete(&id, &path, &sha256, bytes);
            Some(ChatMessage::notice(ProtocolType::Irc, &peer_of(&id), &format!(
                "{id}: done, {bytes} bytes, {} (sha256 {sha256})", path.display())))
        }
        E::Failed { id, error } => {
            tm.fail(&id, &error);
            Some(ChatMessage::error(ProtocolType::Irc, &peer_of(&id), &format!("{id}: transfer failed: {error}")))
        }
    }
}

/// Show a desktop notification through `notify-send` (libnotify), when it
/// is installed. Title and body go as arguments, never through a shell.
fn desktop_notify(n: &crate::engine::notify::Notification) {
    let urgency = match n.urgency {
        NotificationUrgency::Low => "low",
        NotificationUrgency::Normal => "normal",
        NotificationUrgency::Critical => "critical",
    };
    let child = tokio::process::Command::new("notify-send")
        .args(["--app-name=nirc-rs", "-u", urgency, "--", &n.title, &n.body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        // Reap it in the background so it never lingers as a zombie.
        Ok(mut c) => { tokio::spawn(async move { let _ = c.wait().await; }); }
        Err(e) => tracing::debug!(%e, "notify-send unavailable"),
    }
}

/// Handle a parsed user command from the input bar.
async fn handle_user_command(
    cmd: &Command,
    ctx: &mut AppContext,
    dispatcher_cmd_tx: &mpsc::Sender<Command>,
    transfer_manager: &Arc<TransferManager>,
    plugin_manager: &mut PluginManager,
    notify_engine: &mut NotifyEngine,
    logger: &Arc<ChannelLogger>,
) {
    match cmd {
        Command::Clear => {
            ctx.app.clear_active_tab();
            ctx.app.active_tab_mut().scroll_to(0);
        }
        Command::ClearAll => {
            // Clear every tab's messages. We iterate by index since
            // clear_active_tab() only touches the active one.
            let count = ctx.app.tab_count();
            for i in 0..count {
                ctx.app.clear_tab_at(i);
            }
        }
        Command::Version | Command::Info => {
            let ver = format!("nirc-rs v{}, running in {}", env!("CARGO_PKG_VERSION"), tui::host::Host::detect().name());
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &ver);
            ctx.app.route_message(msg);
        }
        Command::Help => {
            let help_text = concat!(
                "nirc-rs ", env!("CARGO_PKG_VERSION"), " commands (naim-compatible):\n",
                "\n",
                "  Connection\n",
                "    /connect <proto> <server>  Connect (TLS auto if port 6697)\n",
                "    /disconnect [proto|network] Disconnect\n",
                "    /search [-all] [text]      Find text; again for the next older match\n",
                "    /art [on|off|ms]           ASCII art mode: paste drawings of any size\n",
                "    /network [name]            IRC network that Status commands go to\n",
                "    /server <server> [port]    Switch server\n",
                "\n",
                "  Channel\n",
                "    /join <channel> [key]      /j alias\n",
                "    /part [channel]            /close alias\n",
                "    /names [channel]           List users\n",
                "    /topic [channel] [topic]   Get/set topic\n",
                "    /mode <target> <mode> [p]  Set mode\n",
                "    /op /deop /kick /invite    Channel ops\n",
                "    /who /list                 Info queries\n",
                "\n",
                "  Messaging\n",
                "    /msg <target> <text>       /m alias\n",
                "    /dm <nick> [text]         Open PM / send DM (/query /q alias)\n",
                "    /me <action>               CTCP ACTION\n",
                "    /notice <target> <text>    NOTICE\n",
                "    /ctcp <target> [req]       CTCP query\n",
                "    /say <text>                Send to current window\n",
                "    /query <nick> /open        Open PM window (/q alias)\n",
                "\n",
                "  User\n",
                "    /nick <newnick>            Change nick\n",
                "    /away [message]            Set/unset away\n",
                "    /whois <target>            /wi alias\n",
                "    /raw <line>                /quote alias\n",
                "\n",
                "  Operator\n",
                "    /oper <name> <pass>        Become IRC operator\n",
                "    /kill <nick> [reason]      Force-disconnect user\n",
                "    /kline <mask> [dur] [rsn]  Set K-line\n",
                "    /unkline <mask>            Remove K-line\n",
                "    /wallops <message>         /wall alias\n",
                "\n",
                "  Utility\n",
                "    /set [var] [value]         Set/clear variable (bare: list all)\n",
                "    /get <var>                 Print variable\n",
                "    /alias [name] [command]    Define alias ($1, $2, $* expand; bare: list)\n",
                "    /unalias <name>            Remove alias\n",
                "    /bind [key] [command]      Bind key (^R, M-Tab, F5; bare: list)\n",
                "    /unbind <key>              Remove binding\n",
                "    /eval <text>               Expand $vars and re-evaluate\n",
                "    /source <file>             Load command file\n",
                "\n",
                "  Window\n",
                "    /win [N]                   Switch to window N\n",
                "    /win list                  List all windows\n",
                "    /win new                   Create new window\n",
                "    /win close [name]          Close window\n",
                "    /win name <newname>        Rename current window\n",
                "\n",
                "  Other\n",
                "    /echo <text>               Display text\n",
                "    /jump [winname]            Jump to window / next active (like Ctrl-N)\n",
                "    /jumpback                  Jump to previous window\n",
                "    /winlist [HIDDEN|VISIBLE|AUTO]\n",
                "    /save                      Save config\n",
                "    /load [path]               Reload config (default or custom path)\n",
                "    /clear /clearall           Clear windows\n",
                "    /version /info             Show client version\n",
                "    /sendfile <nick> <path>    Offer a file over IRC DCC\n",
                "    /xfer irc <nick> <path>    Same, naming the protocol\n",
                "    /acceptfile <id> [folder]  Accept an incoming DCC offer\n",
                "    /transfers                 List file transfers\n",
                "    /plugins                   List plugins\n",
                "    /vault create|unlock <pw>  Encrypted identity vault;\n",
                "    /vault add <name> <proto> <cred> | remove <name> | list | lock\n",
                "    //text                     Send text that starts with /\n",
                "    /quit                      Quit\n",
                "\n",
                "Keys: End/Home=windows, Delete=del char, Insert=scroll bottom,\n",
                "      Ctrl-N=next active window (newest, then busiest), then in order,\n",
                "      Ctrl-B=jump back, Ctrl-P=prev buffer,\n",
                "      Ctrl-A=next active, Ctrl-Z=highlight cycle,\n",
                "      F1=menu, F4=winlist,\n",
                "      PgUp/PgDn=scroll (locks when scrolled up),\n",
                "Mouse: wheel=scroll, click a name in the window list to show it.\n",
                "      Shift+drag selects text; /set mouse off gives the mouse back.\n",
                "      Up/Down=command history, Tab=complete/next window.\n",
                "\n",
                "Colours: IRC and ANSI colour codes are shown on every protocol.\n",
                "      /set colors 24bit|256|auto; /set mirc_colors on|off|auto (auto: in art).\n",
                "Markup (not on IRC): <B>, <I>, <U>, <R>, <FONT COLOR=\"red\">\n",
                "\n",
                "Matrix:\n",
                "  /connect matrix <homeserver>  Connect (uses config for user/pass/SASL)\n",
                "  /matrix login [user] <pass>   Re-login with different credentials\n",
                "  /matrix logout                Log out and clear crypto state\n",
                "  /matrix create <name> [alias] Create a new room\n",
                "  /matrix invite <user_id>      Invite user to current room\n",
                "  /matrix members [room]        List room members\n",
                "  /matrix whoami                Show current user/device\n",
                "  /matrix devices               List all your devices\n",
                "  /matrix verify <user> [dev]   Start SAS device verification\n",
                "  /matrix verify-confirm        Confirm pending SAS (emojis match)\n",
                "  /matrix verify-cancel         Cancel pending SAS verification\n",
                "  /matrix reply <event_id> <t>  Reply to a specific event\n",
                "  E2EE (megolm) is automatic for encrypted rooms.\n",
                "\n",
                "Discord:\n",
                "  /connect discord <name>    Connect (uses config for bot_token)\n",
                "  /discord join <invite>     Join a guild by invite code\n",
                "  /discord leave <guild>    Leave a guild\n",
                "  /discord members <guild>  List guild members\n",
                "  /discord servers           List joined guilds\n",
                "\n",
                "Stoat:\n",
                "  /connect stoat <name>      Connect (bot_token or session_token)\n",
                "  /stoat join <invite>       Join a server by invite code\n",
                "  /stoat leave <server_id>   Leave a server\n",
                "  /stoat members <server_id> List server members\n",
                "  /stoat servers             List joined servers\n",
                "\n",
                "DCTS:\n",
                "  /connect dcts <name>       Connect (login_name + password, or member_id + token)\n",
                "  /dcts channels             List text channels\n",
                "  /dcts history <#channel>   Join a channel and load its latest messages\n",
                "  /dcts whoami               Show the member id and token to store\n",
                "\n",
                "ADC/DC++:\n",
                "  /connect adc <name>       Connect (port 411)\n",
                "  /adc search <query>      Search hub for files\n",
                "  /adc users                List users on hub\n",
                "  /adc broadcast <msg>       Broadcast to hub\n",
                "  /adc get <sid> <path>      Download file from user\n",
                "\n",
                "Media:\n",
                "  /url <url>                 Open URL in OS default browser\n",
                "  /video <url>               Launch video in OS default player\n",
                "  /image <url>               Open an image in the desktop viewer\n",
            );
            let help_text = match tui::host::Host::detect().key_note() {
                Some(note) => format!("{help_text}\nKeys here: {note}\n"),
                None => help_text.to_owned(),
            };
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &help_text);
            ctx.app.route_message(msg);
        }
        #[cfg(feature = "discord")]
        Command::DiscordJoin { .. } | Command::DiscordLeave { .. }
        | Command::DiscordMembers { .. } | Command::DiscordServers => {
            // Forward Discord commands to dispatcher.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "stoat")]
        Command::StoatJoin { .. } | Command::StoatLeave { .. } | Command::StoatMembers { .. } | Command::StoatServers => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "dcts")]
        Command::DctsChannels | Command::DctsHistory { .. } | Command::DctsWhoAmI => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::PluginList => {
            let plugins = plugin_manager.list_plugins();
            if plugins.is_empty() {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status", "No plugins loaded.");
                ctx.app.route_message(msg);
            } else {
                let lines: Vec<String> = plugins.iter().map(|(name, enabled, meta)| {
                    let status = if *enabled { "enabled" } else { "disabled" };
                    let by = if meta.author.is_empty() { String::new() } else { format!(" by {}", meta.author) };
                    format!("  {} {} [{}]{}: {}", name, meta.version, status, by, meta.description)
                }).collect();
                let text = format!("Plugins ({}):\n{}", plugins.len(), lines.join("\n"));
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &text);
                ctx.app.route_message(msg);
            }
        }
        Command::PluginLoad { name } => {
            // Try to load from plugin directory.
            let plugin_dir = plugin_manager.plugin_dir();
            let path = plugin_dir.join(format!("libnirc_{}.so", name));
            if path.exists() {
                match plugin_manager.load_plugin_from_path(&path) {
                    Ok(()) => {
                        let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                            &format!("Plugin '{}' loaded successfully.", name));
                        ctx.app.route_message(msg);
                    }
                    Err(e) => {
                        let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                            &format!("Failed to load plugin '{}': {}", name, e));
                        ctx.app.route_message(msg);
                    }
                }
            } else {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' not found in {}.", name, plugin_dir.display()));
                ctx.app.route_message(msg);
            }
        }
        Command::PluginUnload { name } => {
            if plugin_manager.unregister(name) {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' unloaded.", name));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' not found.", name));
                ctx.app.route_message(msg);
            }
        }
        Command::PluginEnable { name } => {
            if plugin_manager.set_enabled(name, true) {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' enabled.", name));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' not found.", name));
                ctx.app.route_message(msg);
            }
        }
        Command::PluginDisable { name } => {
            if plugin_manager.set_enabled(name, false) {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' disabled.", name));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                    &format!("Plugin '{}' not found.", name));
                ctx.app.route_message(msg);
            }
        }
        Command::ListTransfers => {
            let all = transfer_manager.list_all();
            let text = if all.is_empty() {
                "No file transfers".to_owned()
            } else {
                let lines: Vec<String> = all.iter().map(|t| {
                    let arrow = match t.direction { transfer::TransferDirection::Send => "\u{2191}", transfer::TransferDirection::Receive => "\u{2193}" };
                    let eta = t.eta_secs().map(|s| format!(" eta {}:{:02}", s as u64 / 60, s as u64 % 60)).unwrap_or_default();
                    let why = t.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default();
                    format!("  {} {arrow} {} {}{eta}{why}", t.id, t.peer, t.progress_str())
                }).collect();
                format!("File transfers ({}):\n{}", all.len(), lines.join("\n"))
            };
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &text));
        }
        Command::SendFile { target, path } => {
            let proto = ctx.app.active_tab().protocol;
            offer_file(ctx, dispatcher_cmd_tx, transfer_manager, proto, target, path).await;
        }
        Command::Xfer { protocol, target, path } => {
            // /xfer <protocol> <username> [filepath]
            match path {
                Some(filepath) => {
                    offer_file(ctx, dispatcher_cmd_tx, transfer_manager, *protocol, target, filepath).await;
                }
                None => {
                    // No file path — open a query tab for the user and prompt.
                    let idx = ctx.app.open_window(*protocol, target);
                    show_window(ctx, idx);
                    let shown = ctx.app.active_tab().target().to_owned();
                    let msg = ChatMessage::notice(*protocol, &shown,
                        "No file specified. Usage: /xfer <protocol> <user> <filepath>\n\
                         Example: /xfer irc alice ~/share/file.tar.gz");
                    ctx.app.route_message(msg);
                }
            }
        }
        Command::AcceptFile { transfer_id, save_path } => {
            accept_file(ctx, dispatcher_cmd_tx, transfer_manager, transfer_id, save_path).await;
        }
        Command::Echo { message } => {
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", message));
        }
        Command::Open { name } => {
            let protocol = ctx.app.active_tab().protocol;
            ctx.app.open_window(protocol, name);
        }
        Command::Dm { target, body } => {
            // Open/ensure the query tab and switch to it.
            let proto = ctx.app.active_tab().protocol;
            let idx = ctx.app.open_window(proto, target);
            show_window(ctx, idx);
            // If there's a message body, echo it locally and send to dispatcher.
            if let Some(msg_body) = body {
                let tab = ctx.app.active_tab();
                let echo = ChatMessage::text(proto, tab.target(), ctx.app.nick(), msg_body, true).on_network(tab.network.as_deref());
                let send_to = tab.address();
                ctx.app.route_message(echo.clone());
                ctx.app.active_tab_mut().mark_read();
                logger.log(&echo, echo.network.as_deref().unwrap_or(&ctx.irc_server_hint));
                // Send to the protocol for actual delivery.
                let _ = dispatcher_cmd_tx.send(Command::Msg { target: send_to, body: msg_body.to_string() }).await;
            }
        }
        Command::Close { target } => {
            let active_id = ctx.app.active_tab().id.clone();
            let tab_name = target.as_deref().unwrap_or(&active_id);
            let count = ctx.app.tab_count();
            for i in 0..count {
                if let Some(tab) = ctx.app.tab_at(i) {
                    if tab.id == tab_name || tab.title == tab_name {
                        if count > 1 {
                            // Server tabs are hidden (not removed) so they
                            // keep receiving messages. Channel/PM tabs are
                            // removed, and for channels we send PART.
                            let is_channel = tab.is_channel();
                            let part_target = tab.address();
                            let removed = close_window(ctx, i);
                            // Only send PART for channel tabs that were
                            // actually removed (not hidden server tabs).
                            if removed && is_channel {
                                let _ = dispatcher_cmd_tx.send(Command::Part { channel: Some(part_target) }).await;
                            }
                        }
                        break;
                    }
                }
            }
        }
        Command::Art { arg } => {
            let on = match arg.as_deref() {
                None => Some(!ctx.art_mode),
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(ms) => ms.parse::<u64>().ok().filter(|ms| *ms <= 10_000).map(|ms| {
                    ctx.art_delay = std::time::Duration::from_millis(ms);
                    true
                }),
            };
            if arg.is_none() || matches!(arg.as_deref(), Some("on" | "off")) { ctx.art_delay = std::time::Duration::ZERO; }
            let answer = match on {
                None => "Usage: /art [on|off|<milliseconds between lines, up to 10000>]".to_owned(),
                Some(on) => {
                    ctx.art_mode = on;
                    ctx.app.input_limit = if on { crate::core::app::ART_LIMIT } else { crate::core::app::INPUT_LIMIT };
                    if on {
                        format!("ASCII art mode is on: paste a drawing and press Enter, Esc stops the sending. There is no paste limit{}. \
                            A server can still disconnect you for sending too much at once; /art 500 waits half a second between lines.",
                            if ctx.art_delay.is_zero() { String::new() } else { format!(", and {} ms between lines", ctx.art_delay.as_millis()) })
                    } else { "ASCII art mode is off; pastes are limited again".to_owned() }
                }
            };
            let tab = ctx.app.active_tab();
            let (protocol, target, network) = (tab.protocol, tab.target().to_owned(), tab.network.clone());
            ctx.app.route_message(ChatMessage::notice(protocol, &target, &answer).on_network(network.as_deref()));
        }
        Command::Search { all: true, text } if !text.is_empty() => {
            const SHOWN: usize = 50;
            let mut hits: Vec<(String, ChatMessage)> = Vec::new();
            for i in 0..ctx.app.tab_count() {
                let Some(tab) = ctx.app.tab_at(i).filter(|t| t.id != crate::core::app::STATUS_ID) else { continue };
                hits.extend(tab.messages().iter().filter(|m| crate::core::app::contains_text(m, text))
                    .map(|m| (tab.target().to_owned(), m.clone())));
            }
            hits.sort_by_key(|(_, m)| m.timestamp);
            let mut out = format!("{} matches for \"{text}\"{}", hits.len(), if hits.len() > SHOWN { ", the latest 50:" } else { ":" });
            for (window, m) in &hits[hits.len().saturating_sub(SHOWN)..] {
                let when = m.timestamp.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
                let body = crate::core::format::strip(&m.body).replace('\n', " ");
                out.push_str(&format!("\n{when} {window} <{}> {body}", m.sender));
            }
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &out));
            let status = ctx.app.status_tab();
            show_window(ctx, status);
        }
        Command::Search { text, .. } => {
            let last = ctx.search.take();
            let same = text.is_empty() || last.as_ref().is_some_and(|(t, _)| t == text);
            let text = if text.is_empty() { last.as_ref().map(|(t, _)| t.clone()).unwrap_or_default() } else { text.clone() };
            let tab = ctx.app.active_tab();
            let (tab_protocol, tab_target, tab_network) = (tab.protocol, tab.target().to_owned(), tab.network.clone());
            // Nothing found further up: start again at the bottom.
            let before = last.as_ref().filter(|(_, id)| same && tab.messages().iter().any(|m| m.id == *id)).map(|(_, id)| id.as_str());
            let hit = if text.is_empty() { None } else { tab.find_text(&text, before) };
            let answer = match hit {
                Some(i) => {
                    let id = tab.messages()[i].id.clone();
                    // Leave a few later messages below it.
                    let scroll = (tab.messages().len() - 1 - i).saturating_sub(3);
                    ctx.app.active_tab_mut().scroll_to(scroll);
                    ctx.search = Some((text, id));
                    None
                }
                None if text.is_empty() => Some("Usage: /search [-all] <text>; then /search for the next older match".to_owned()),
                None if before.is_some() => Some(format!("No older match for \"{text}\" in this window")),
                None => Some(format!("\"{text}\" is not in this window (/search -all looks in every window)")),
            };
            if let Some(a) = answer {
                let msg = ChatMessage::notice(tab_protocol, &tab_target, &a).on_network(tab_network.as_deref());
                ctx.app.route_message(msg);
                // The next search starts at the newest message again.
                ctx.app.active_tab_mut().scroll_to(0);
            }
        }
        Command::Network { name } => {
            let text = match name {
                Some(n) if ctx.app.use_network(n) => format!("Commands typed here now go to {}.", ctx.app.current_network().unwrap_or(n)),
                Some(n) => format!("Not connected to {n}. See /network for the list."),
                None => {
                    let mut t = String::from("IRC networks:");
                    let status = ctx.app.status_network().map(str::to_owned);
                    for (_, n) in ctx.app.networks().iter().filter(|(p, _)| *p == ProtocolType::Irc) {
                        let mark = if status.as_ref() == Some(n) { "  (commands typed in Status go here)" } else { "" };
                        t.push_str(&format!("\n  {n}{mark}"));
                    }
                    t
                }
            };
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &text));
        }
        Command::Jump { target } => {
            if let Some(name) = target {
                let count = ctx.app.tab_count();
                for i in 0..count {
                    if let Some(tab) = ctx.app.tab_at(i) {
                        if tab.id == *name || tab.title == *name {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(i);
                            ctx.active_tab_idx = i;
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                            break;
                        }
                    }
                }
            } else {
                let next = ctx.app.next_window();
                show_window(ctx, next);
            }
        }
        Command::JumpBack => {
            if ctx.prev_tab_idx != ctx.active_tab_idx {
                let prev = ctx.prev_tab_idx;
                ctx.prev_tab_idx = ctx.active_tab_idx;
                ctx.app.switch_tab(prev);
                ctx.active_tab_idx = prev;
            }
        }
        Command::Winlist { visibility } => {
            ctx.winlist_vis = match visibility.as_deref() {
                Some("HIDDEN") => WinlistVis::Hidden,
                Some("VISIBLE") => WinlistVis::Visible,
                _ => WinlistVis::Auto,
            };
            if ctx.winlist_vis == WinlistVis::Visible {
                ctx.winlist_show_time = Some(std::time::Instant::now());
            } else if ctx.winlist_vis == WinlistVis::Hidden {
                ctx.winlist_show_time = None;
            }
        }
        Command::Ignore { target } => {
            if let Some(name) = target {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Ignoring {}", name));
                ctx.app.route_message(msg);
            }
        }
        Command::Save => {
            // Persist the current in-memory config to the default config
            // path (`~/.config/nirc/config.toml` on Linux). The save is
            // atomic (temp-file + hard-link/rename), so a crash mid-write
            // will never leave a corrupt config on disk.
            //
            // CRITICAL: Before writing, sync the live session state
            // (currently-connected servers + joined channels) back into
            // `ctx.config`. Without this, `/save` only wrote the startup
            // config — interactive `/connect` and `/join` work was lost,
            // so the next launch wouldn't auto-connect or auto-join.
            // `sync_config_from_session` updates `config.servers[].auto_join`
            // and `config.global.auto_connect` from `ctx.session_state`,
            // which is tracked from `ProtocolConnected`/`Disconnected` events
            // and IRC "You joined"/"You left" notices.
            let server_count = ctx.session_state.len();
            let channel_count: usize = ctx.session_state.values()
                .map(|s| s.joined_channels.len()).sum();
            sync_config_from_session(&mut ctx.config, &ctx.session_state);
            match config::save_config(&ctx.config) {
                Ok(()) => {
                    ctx.last_config_mtime = config_mtime();
                    let path = config::config_path();
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                        &format!("Config saved to {} ({} server{}, {} channel{})",
                            path.display(),
                            server_count,
                            if server_count == 1 { "" } else { "s" },
                            channel_count,
                            if channel_count == 1 { "" } else { "s" }));
                    ctx.app.route_message(msg);
                }
                Err(e) => {
                    let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                        &format!("Failed to save config: {}", e));
                    ctx.app.route_message(msg);
                }
            }
        }
        Command::Load { path } => {
            // /load [path] — reload configuration from disk.
            //
            // With no argument: reloads from the default config location
            // (`~/.config/nirc/config.toml`). This is the most common case
            // and pairs naturally with `/save` — edit the file in your
            // editor, then `/load` to pick up the changes.
            //
            // With a path argument: loads from that file instead. The path
            // supports `~/` expansion. This is useful for testing config
            // variants without overwriting the main config, or for
            // switching between profiles.
            //
            // On success: the new config replaces the current one, the
            // theme/palette are re-resolved, and a confirmation notice is
            // shown in the Status tab. The mtime cache is refreshed so the
            // hot-reload watcher doesn't immediately re-trigger.
            //
            // On failure (file missing, parse error): an error notice is
            // shown and the current config is left untouched.
            let (loaded_config, source_path_display) = if let Some(p) = path {
                let expanded = shellexpand_path(p);
                let path_buf = std::path::PathBuf::from(&expanded);
                match config::try_load_config_from(&path_buf) {
                    Ok(c) => (c, path_buf.display().to_string()),
                    Err(e) => {
                        let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                            &format!("Failed to load config from {}: {}", path_buf.display(), e));
                        ctx.app.route_message(msg);
                        return;
                    }
                }
            } else {
                let default_path = config::config_path();
                if !default_path.exists() {
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                        &format!("No config file at default location: {}. Using defaults.",
                            default_path.display()));
                    // Still apply defaults so the user gets a known state.
                    let defaults = config::NaimConfig::default();
                    apply_loaded_config(ctx, defaults);
                    ctx.last_config_mtime = config_mtime();
                    ctx.app.route_message(msg);
                    return;
                }
                match config::try_load_config_from(&default_path) {
                    Ok(c) => (c, default_path.display().to_string()),
                    Err(e) => {
                        let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                            &format!("Failed to load config from {}: {}", default_path.display(), e));
                        ctx.app.route_message(msg);
                        return;
                    }
                }
            };
            apply_loaded_config(ctx, loaded_config);
            ctx.last_config_mtime = config_mtime();
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                &format!("Config loaded from {}", source_path_display));
            ctx.app.route_message(msg);
        }

        // ─── B7 utility commands (variables, aliases, bindings) ──────
        Command::Set { name, .. } if name.is_empty() => {
            let list = listing("Variables", ctx.var_store.list_vars(), " = ");
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &list));
        }
        Command::Set { name, value } => {
            ctx.var_store.set_var(name, value);
            let on = !matches!(value.as_str(), "" | "off" | "0" | "no" | "false");
            match name.as_str() {
                "mouse" => ctx.config.appearance.mouse = on || value.is_empty(),
                "colors" => ctx.config.appearance.colors = value.clone(),
                "mirc_colors" => ctx.config.appearance.mirc_colors = value.clone(),
                _ => {}
            }
            let msg = if value.is_empty() {
                ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Cleared variable: {}", name))
            } else {
                ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Set variable: {} = {}", name, value))
            };
            ctx.app.route_message(msg);
        }
        Command::Get { name } => {
            let msg = match ctx.var_store.get_var(name) {
                Some(val) => ChatMessage::notice(ProtocolType::Irc, "Status", &format!("{} = {}", name, val)),
                None => ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Variable not set: {}", name)),
            };
            ctx.app.route_message(msg);
        }
        Command::Alias { name, .. } if name.is_empty() => {
            let list = listing("Aliases", ctx.var_store.list_aliases(), " -> ");
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &list));
        }
        Command::Alias { name, command } => {
            if command.is_empty() {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status", "Usage: /alias <name> <command>");
                ctx.app.route_message(msg);
            } else {
                ctx.var_store.set_alias(name, command);
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Alias defined: {} -> {}", name, command));
                ctx.app.route_message(msg);
            }
        }
        Command::Unalias { name } => {
            let removed = ctx.var_store.remove_alias(name);
            let msg = if removed {
                ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Alias removed: {}", name))
            } else {
                ChatMessage::error(ProtocolType::Irc, "Status", &format!("No such alias: {}", name))
            };
            ctx.app.route_message(msg);
        }
        Command::Bind { key, .. } if key.is_empty() => {
            let list = listing("Key bindings", ctx.var_store.list_bindings(), " -> ");
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", &list));
        }
        Command::Bind { key, command } => {
            if command.is_empty() {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status", "Usage: /bind <key> <command>");
                ctx.app.route_message(msg);
            } else {
                ctx.var_store.set_binding(key, command);
                let normalized = crate::core::vars::normalize_key_name(key);
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Bound {} ({}) -> {}", key, normalized, command));
                ctx.app.route_message(msg);
            }
        }
        Command::Unbind { key } => {
            let removed = ctx.var_store.remove_binding(key);
            let msg = if removed {
                ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Binding removed: {}", key))
            } else {
                ChatMessage::error(ProtocolType::Irc, "Status", &format!("No such binding: {}", key))
            };
            ctx.app.route_message(msg);
        }
        Command::Eval { text } => {
            let expanded = ctx.var_store.eval(text);
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Eval: {}", expanded));
            ctx.app.route_message(msg);
        }
        Command::Source { file } => {
            // Read the file and execute each non-empty, non-comment line as a command.
            let expanded_path = shellexpand_path(file);
            match std::fs::read_to_string(&expanded_path) {
                Ok(contents) => {
                    let mut count = 0;
                    for line in contents.lines() {
                        let line = line.trim();
                        if line.is_empty() || line.starts_with('#') { continue; }
                        if let Some(cmd) = parse_command(line) {
                            // Each line runs exactly as if typed; a sourced
                            // file may not source another (no loops).
                            if matches!(cmd, Command::Source { .. } | Command::Quit { .. }) {
                                ctx.app.route_message(ChatMessage::error(ProtocolType::Irc, "Status",
                                    &format!("{expanded_path}: skipped {line:?} (not allowed in a sourced file)")));
                                continue;
                            }
                            Box::pin(handle_user_command(&cmd, ctx, dispatcher_cmd_tx, transfer_manager,
                                plugin_manager, notify_engine, logger)).await;
                            count += 1;
                        } else if !line.starts_with('/') {
                            // Plain text — treat as a /say to current window
                            if refuse_status_text(&mut ctx.app) { continue; }
                            let _ = dispatcher_cmd_tx.send(Command::Say { message: line.to_owned() }).await;
                            count += 1;
                        }
                    }
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                        &format!("Sourced {} commands from {}", count, expanded_path));
                    ctx.app.route_message(msg);
                }
                Err(e) => {
                    let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                        &format!("Failed to read {}: {}", expanded_path, e));
                    ctx.app.route_message(msg);
                }
            }
        }

        // ─── B8 window management commands ───────────────────────────
        Command::Win { index } => {
            match index {
                Some(idx) => {
                    let idx = *idx;
                    let count = ctx.app.tab_count();
                    if idx < count {
                        ctx.prev_tab_idx = ctx.active_tab_idx;
                        ctx.app.switch_tab(idx);
                        ctx.active_tab_idx = idx;
                        bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                    } else {
                        let msg = ChatMessage::error(ProtocolType::Irc, "Status",
                            &format!("Window index {} out of range (0-{})", idx, count.saturating_sub(1)));
                        ctx.app.route_message(msg);
                    }
                }
                None => {
                    // No arg — list windows
                    let mut lines = String::from("Windows:\n");
                    for i in 0..ctx.app.tab_count() {
                        if let Some(tab) = ctx.app.tab_at(i) {
                            let marker = if i == ctx.active_tab_idx { "*" } else { " " };
                            let unread = if tab.unread_count() > 0 {
                                format!(" ({})", tab.unread_count())
                            } else { String::new() };
                            lines.push_str(&format!("{} [{}] {} {}{}\n",
                                marker, i, tab.id, tab.title, unread));
                        }
                    }
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &lines);
                    ctx.app.route_message(msg);
                }
            }
        }
        Command::WinList => {
            let mut lines = String::from("Windows:\n");
            for i in 0..ctx.app.tab_count() {
                if let Some(tab) = ctx.app.tab_at(i) {
                    let marker = if i == ctx.active_tab_idx { "*" } else { " " };
                    let unread = if tab.unread_count() > 0 {
                        format!(" ({})", tab.unread_count())
                    } else { String::new() };
                    lines.push_str(&format!("{} [{}] {} {}{}\n", marker, i, tab.id, tab.title, unread));
                }
            }
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &lines);
            ctx.app.route_message(msg);
        }
        Command::WinNew => {
            // Create a new empty window with an auto-generated name.
            let n = ctx.app.tab_count();
            let name = format!("window{}", n);
            let proto = ctx.app.tab_at(0).map(|t| t.protocol).unwrap_or(ProtocolType::Irc);
            ctx.app.ensure_tab(proto, &name, &name, false);
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &format!("New window: {}", name));
            ctx.app.route_message(msg);
        }
        Command::WinClose { target } => {
            // Reuse the existing Close handler.
            let active_id = ctx.app.active_tab().id.clone();
            let tab_name = target.as_deref().unwrap_or(&active_id).to_owned();
            let count = ctx.app.tab_count();
            for i in 0..count {
                if let Some(tab) = ctx.app.tab_at(i) {
                    if tab.id == tab_name || tab.title == tab_name {
                        if count > 1 {
                            // Server tabs are hidden, not removed.
                            let is_channel = tab.is_channel();
                            let part_target = tab.address();
                            let removed = close_window(ctx, i);
                            if removed && is_channel {
                                let _ = dispatcher_cmd_tx.send(Command::Part { channel: Some(part_target) }).await;
                            }
                        }
                        break;
                    }
                }
            }
        }
        Command::WinName { name } => {
            if name.is_empty() {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    "Usage: /win name <newname>");
                ctx.app.route_message(msg);
            } else if ctx.app.rename_tab(name) {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Window renamed to '{}'", name));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    "Failed to rename window (empty name or no tabs)");
                ctx.app.route_message(msg);
            }
        }

        // ─── Matrix UI-level commands ─────────────────────
        // Protocol-level Matrix commands (Logout, CreateRoom, Invite, Members,
        // Reply) are forwarded to the dispatcher. UI-level commands (Login,
        // Whoami, Devices, Verify, Backfill, React) are handled here.
        #[cfg(feature = "matrix")]
        Command::MatrixLogin { user_id, password } => {
            // Matrix logs in at /connect matrix <homeserver>; this re-logs in
            // with a different password.
            let body = if password.is_empty() {
                "Usage: /matrix login [user_id] <password>".to_owned()
            } else {
                let uid = user_id.as_deref().unwrap_or(&ctx.app.nickname);
                format!("Matrix login requested for {}. Use /connect matrix <homeserver> to connect with config, or edit ~/.nirc/config.toml.", uid)
            };
            let msg = ChatMessage::notice(ProtocolType::Matrix, "Status", &body);
            ctx.app.route_message(msg);
        }
        #[cfg(feature = "matrix")]
        Command::MatrixWhoami => {
            // Forward to dispatcher which uses a oneshot channel to
            // query the live Matrix client and return the result via LocalEvent.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "matrix")]
        Command::MatrixDevices => {
            // Forward to dispatcher (same oneshot pattern as Whoami).
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "matrix")]
        Command::MatrixVerify { user_id: _, device_id: _ } => {
            // D-3.5: Forward to dispatcher which uses oneshot channel to
            // the Matrix client for SAS verification flow.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "matrix")]
        Command::MatrixVerifyConfirm | Command::MatrixVerifyCancel => {
            // D-3.5: Forward confirm/cancel to the Matrix client.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        #[cfg(feature = "matrix")]
        Command::MatrixBackfill { count } => {
            let n = count.unwrap_or(50);
            let msg = ChatMessage::notice(ProtocolType::Matrix, "Status",
                &format!("Matrix backfill of {} messages — use PgUp to scroll history (lazy loading is automatic)", n));
            ctx.app.route_message(msg);
        }
        #[cfg(feature = "matrix")]
        Command::MatrixReact { event_id: _, emoji: _ } => {
            // Forward to dispatcher (protocol-level handler in matrix.rs).
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        // MatrixLogout, MatrixCreateRoom, MatrixInvite, MatrixMembers, MatrixReply
        // are forwarded to the dispatcher for protocol-level handling.
        #[cfg(feature = "matrix")]
        Command::MatrixLogout | Command::MatrixCreateRoom { .. }
        | Command::MatrixInvite { .. } | Command::MatrixMembers { .. }
        | Command::MatrixReply { .. } => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::Vault(action) => {
            use crate::core::command::VaultAction as V;
            let notice = match (action, ctx.vault.as_mut()) {
                (V::Create { password }, _) if password.is_empty() => "Usage: /vault create <password>".into(),
                (V::Create { password }, _) => match crate::engine::Vault::create(password) {
                    Ok(vault) => { ctx.vault = Some(vault); "Vault created and unlocked".into() }
                    Err(e) => format!("Vault create failed: {e}"),
                },
                (V::Unlock { password }, _) => match crate::engine::Vault::unlock(password) {
                    Ok(vault) => {
                        let n = vault.list_id().len();
                        ctx.vault = Some(vault);
                        format!("Vault unlocked ({n} identit{})", if n == 1 { "y" } else { "ies" })
                    }
                    Err(e) => format!("Vault unlock failed: {e}"),
                },
                // Dropping the vault wipes its key from memory.
                (V::Lock, _) => if ctx.vault.take().is_some() { "Vault locked".into() } else { "Vault is not unlocked".into() },
                (V::AddIdentity { .. } | V::RemoveIdentity { .. } | V::ListIdentities, None) => "Unlock the vault first: /vault unlock <password>".into(),
                (V::AddIdentity { name, protocol, credentials }, Some(vault)) => {
                    let id = crate::engine::vault::Identity { name: name.clone(), protocol: protocol.to_string(), credentials: credentials.clone(), created_at: chrono::Utc::now() };
                    match vault.add_identity(id) {
                        Ok(()) => format!("Identity '{name}' ({protocol}) stored"),
                        Err(e) => format!("Could not store '{name}': {e}"),
                    }
                }
                (V::RemoveIdentity { name }, Some(vault)) => match vault.remove_identity(name) {
                    Ok(true) => format!("Identity '{name}' removed"),
                    Ok(false) => format!("No identity called '{name}'"),
                    Err(e) => format!("Could not remove '{name}': {e}"),
                },
                (V::ListIdentities, Some(vault)) => {
                    let names: Vec<String> = vault.list_id().iter().map(|i| format!("  {} ({})", i.name, i.protocol)).collect();
                    if names.is_empty() { "Vault is empty".into() } else { format!("Identities ({}):\n{}", names.len(), names.join("\n")) }
                }
            };
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &notice);
            ctx.app.route_message(msg);
        }
        Command::Quit { .. } => {}
        // ── Media commands ───────────────────────────────────
        // /url <url> — open in OS default browser via xdg-open / open / start.
        Command::Url { target } => {
            let url = target.trim().to_string();
            if url.is_empty() {
                let msg = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    "Usage: /url <url> — opens the URL in your OS default browser",
                );
                ctx.app.route_message(msg);
                return;
            }
            match crate::tui::media::open_external(&url) {
                Ok(()) => {
                    let msg = ChatMessage::notice(
                        ProtocolType::Irc, "Status",
                        &format!("Opened URL externally: {url}"),
                    );
                    ctx.app.route_message(msg);
                }
                Err(e) => {
                    let msg = ChatMessage::error(
                        ProtocolType::Irc, "Status",
                        &format!("Failed to open URL: {e}"),
                    );
                    ctx.app.route_message(msg);
                }
            }
        }
        // /video <url> — same as /url but conceptually for video. The OS
        // picks the right player based on the URL's file extension or
        // mime-type handler. We just call open_external (which calls
        // xdg-open / open / start) and the OS takes care of the rest.
        Command::Video { target } => {
            let url = target.trim().to_string();
            if url.is_empty() {
                let msg = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    "Usage: /video <url> — opens the video in your OS default player",
                );
                ctx.app.route_message(msg);
                return;
            }
            // Classify the URL — if it doesn't look like a video, warn but
            // still attempt to open (the OS may know better).
            let kind = crate::tui::media::classify_url(&url);
            if kind != crate::tui::media::MediaKind::Video {
                let warn = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    &format!("Note: {url} doesn't look like a video file; trying OS handler anyway"),
                );
                ctx.app.route_message(warn);
            }
            match crate::tui::media::open_external(&url) {
                Ok(()) => {
                    let msg = ChatMessage::notice(
                        ProtocolType::Irc, "Status",
                        &format!("Launched video externally: {url}"),
                    );
                    ctx.app.route_message(msg);
                }
                Err(e) => {
                    let msg = ChatMessage::error(
                        ProtocolType::Irc, "Status",
                        &format!("Failed to launch video: {e}"),
                    );
                    ctx.app.route_message(msg);
                }
            }
        }
        // /image <url>: open in the desktop's image viewer.
        Command::Image { target } => {
            let url = target.trim().to_string();
            if url.is_empty() {
                let msg = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    "Usage: /image <url>: open an image in the desktop image viewer",
                );
                ctx.app.route_message(msg);
                return;
            }
            // The terminal view is text only; images open in the desktop's viewer.
            let kind = crate::tui::media::classify_url(&url);
            let msg = match crate::tui::media::open_external(&url) {
                Ok(()) if kind == crate::tui::media::MediaKind::Image => ChatMessage::notice(ProtocolType::Irc, "Status", &format!("Opened image: {url}")),
                Ok(()) => ChatMessage::notice(ProtocolType::Irc, "Status", &format!("{url} does not look like an image; opened it with the default handler")),
                Err(e) => ChatMessage::error(ProtocolType::Irc, "Status", &format!("Cannot open {url}: {e}")),
            };
            ctx.app.route_message(msg);
        }
        // Handle /nick locally to update the UI nickname immediately
        // (status bars read ctx.app.nickname), then forward to the dispatcher
        // for the actual IRC NICK command.
        Command::Nick { new_nick } => {
            // Connected: the server confirms the change or refuses it.
            if !ctx.connected_protocols.contains(&ProtocolType::Irc) {
                let old_nick = ctx.app.nickname.clone();
                ctx.app.nickname = new_nick.clone();
                notify_engine.set_nick(new_nick);
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Nick changed: {old_nick} -> {new_nick}"));
                ctx.app.route_message(msg);
            }
            // Forward to dispatcher for the actual protocol NICK command.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            plugin_manager.dispatch_hook(&HookEvent::PostCommand("nick"));
        }
        // Local echo for /me (CTCP ACTION). The IRC backend sends
        // `PRIVMSG target :\x01ACTION body\x01`, and the server usually echoes
        // it back to the channel so the action shows up. But many servers
        // (especially bouncers, mock servers, or servers with echo-message
        // disabled) do NOT echo our own PRIVMSGs — in which case the user
        // types `/me dances` and sees nothing. We echo locally so the user
        // always gets visual confirmation. The server's echo (if any) is
        // deduplicated by is_own=true on the inbound path — the TUI doesn't
        // double-render because both messages land in the same tab with the
        // same sender/body, and the user perceives them as one entry.
        Command::Me { .. } | Command::Say { .. } if refuse_status_text(&mut ctx.app) => {}
        Command::Me { body } => {
            let (tab_protocol, tab_id, nickname) = {
                let tab = ctx.app.active_tab();
                (tab.protocol, tab.id.clone(), ctx.app.nick().to_owned())
            };
            let tab_target = tab_id.split_once(':').map(|(_, t)| t).unwrap_or(&tab_id);
            // Release scroll lock + bump activity, same as SendMessage path.
            ctx.app.active_tab_mut().scroll_to(0);
            ctx.app.active_tab_mut().note_user_activity();
            let echo = ChatMessage::action(tab_protocol, tab_target, &nickname, body, true).on_network(ctx.app.active_tab().network.as_deref());
            ctx.app.route_message(echo.clone());
            ctx.app.active_tab_mut().mark_read();
            logger.log(&echo, echo.network.as_deref().unwrap_or(&ctx.irc_server_hint));
            // Forward to dispatcher for the actual protocol send.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            plugin_manager.dispatch_hook(&HookEvent::PostCommand("me"));
        }
        // Local echo for /notice. Same reasoning as /me — some servers don't
        // echo our own NOTICEs, so we mirror locally to guarantee the user
        // sees their own notice text appear in the target tab.
        Command::Notice { target, message } => {
            let nickname = ctx.app.nick().to_owned();
            let tab_protocol = ctx.app.active_tab().protocol;
            // NOTICE target may be a channel or a nick. Route the echo to
            // the tab matching the target (creating it if needed) so the
            // user sees their notice in the right context.
            let echo = ChatMessage::notice(tab_protocol, target, &format!("-{nickname}- {message}")).on_network(ctx.app.current_network());
            // We can't easily set sender on ChatMessage::notice (it's empty),
            // so the body carries the sender prefix inline — which matches the
            // TUI's `-Nick- body` rendering for user notices anyway.
            ctx.app.route_message(echo);
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            plugin_manager.dispatch_hook(&HookEvent::PostCommand("notice"));
        }
        _ => {
            let cmd_name = match cmd {
                Command::Connect { .. } => "connect",
                Command::Disconnect { .. } | Command::DisconnectNetwork { .. } => "disconnect",
                Command::Join { .. } => "join",
                Command::Part { .. } => "part",
                Command::Msg { .. } => "msg",
                Command::Me { .. } => "me",
                Command::Names { .. } => "names",
                Command::Topic { .. } => "topic",
                Command::Op { .. } => "op",
                Command::Deop { .. } => "deop",
                Command::Kick { .. } => "kick",
                Command::Invite { .. } => "invite",
                Command::Mode { .. } => "mode",
                Command::Who { .. } => "who",
                Command::List { .. } => "list",
                Command::Away { .. } => "away",
                Command::Whois { .. } => "whois",
                Command::Ctcp { .. } => "ctcp",
                Command::Notice { .. } => "notice",
                Command::Raw { .. } => "raw",
                Command::Server { .. } => "server",
                Command::NewConn { .. } => "newconn",
                Command::Say { .. } => "say",
                Command::Unblock { .. } => "unblock",
                _ => {
                    let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
                    plugin_manager.dispatch_hook(&HookEvent::PostCommand("dispatched"));
                    return;
                }
            };
            // Built-in commands always run; plugins see them through hooks.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            plugin_manager.dispatch_hook(&HookEvent::PostCommand(cmd_name));
        }
    }
}

/// Set the terminal window title via OSC 0 escape sequence.
fn set_terminal_title(title: &str) {
    // OSC 0: Set window title — works in xterm, tmux, most modern terminals.
    // Names come from the network: nothing in them may act on the terminal.
    print!("\x1b]0;{}\x07", crate::core::format::strip(title));
    let _ = std::io::stdout().flush();
}

/// Compute the terminal title string from the current app state.
fn compute_terminal_title(ctx: &AppContext) -> String {
    if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
        let source = tab.id.split_once(':').map(|(_, s)| s).unwrap_or(&tab.id);
        let waiting = ctx.app.waiting_windows();
        let proto_label = tab.protocol.label();
        if tab.is_server {
            if ctx.connected_protocols.is_empty() {
                return "nirc - offline".into();
            }
            let name = if tab.id == crate::core::app::STATUS_ID && !ctx.irc_server_hint.is_empty() { &ctx.irc_server_hint } else { source };
            return format!("nirc - {} [{}]", proto_label, name);
        }
        let unread_str = if waiting > 0 { format!(" ({waiting} active)") } else { String::new() };
        format!("nirc - {} {}{}", proto_label, source, unread_str)
    } else {
        "nirc - offline".into()
    }
}

fn bump_winlist(show_time: &mut Option<std::time::Instant>, vis: &WinlistVis) {
    if *vis == WinlistVis::Auto { *show_time = Some(std::time::Instant::now()); }
}

fn buf_set_string(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, s: &str, style: Style) {
    if x < buf.area.width && y < buf.area.height { buf.set_string(x, y, s, style); }
}

/// Get the local machine's IP address as a string for the footer.
/// The address of the interface holding the default route, or "127.0.0.1".
/// A UDP connect only consults the routing table; no packet is sent, and
/// the target is a documentation address (RFC 5737).
fn local_ip_str() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| s.connect("192.0.2.1:9").ok().map(|_| s))
        .and_then(|s| s.local_addr().ok())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Expand a leading `~` in a path to the user's home directory.
/// Used by `/source <file>` and other commands that take filesystem paths.
fn shellexpand_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().to_string();
        }
    }
    path.to_owned()
}

/// Highlight every nickname in use, whichever network it is on.
fn sync_nicks(ctx: &mut AppContext, notify: &mut NotifyEngine) {
    ctx.highlight_nicks = ctx.app.nicks();
    ctx.app.set_highlight_nicks(ctx.highlight_nicks.clone());
    let nick = ctx.app.nickname.clone();
    notify.set_nicks(&nick, ctx.highlight_nicks.iter());
}

/// Show window `idx`, following new messages.
fn show_window(ctx: &mut AppContext, idx: usize) {
    if idx == ctx.active_tab_idx { return; }
    ctx.prev_tab_idx = ctx.active_tab_idx;
    ctx.app.switch_tab(idx);
    ctx.active_tab_idx = idx;
    bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
}

/// Close window `idx`, or hide it if it belongs to a connection. Returns
/// whether it was closed; the windows after it then move up by one.
fn close_window(ctx: &mut AppContext, idx: usize) -> bool {
    let closed = ctx.app.close_or_hide_tab(idx);
    if closed {
        let moved = |i: usize| if i > idx { i - 1 } else { i };
        ctx.prev_tab_idx = moved(ctx.prev_tab_idx).min(ctx.app.tab_count() - 1);
    }
    ctx.active_tab_idx = ctx.app.active_tab_index();
    closed
}

/// Text typed in the Status window has no one to go to. Say so, and report
/// whether that was the case.
fn refuse_status_text(app: &mut App) -> bool {
    if app.active_tab().id != crate::core::app::STATUS_ID { return false; }
    app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status",
        "Not sent: this is the Status window. Use /msg <nick> <text>, or change to a channel (Ctrl-N)."));
    true
}

/// Saved history that is not a conversation: server messages of the networks
/// in the config, or windows without a name. Not opened again at startup.
fn is_connection_history(config: &config::NaimConfig, protocol: ProtocolType, source: &str) -> bool {
    matches!(source, "" | "*")
        || (protocol == ProtocolType::Irc && source.eq_ignore_ascii_case(&config.global.nickname))
        || (!crate::core::app::is_chat_room(protocol)
            && config.servers.iter().any(|e| e.protocol == protocol && (e.name == source || e.address == source)))
}

/// Apply a freshly-loaded `NaimConfig` to the application context.
///
/// This is the single source of truth for "what happens when the config
/// changes at runtime". It is called from three places:
///
/// 1. **Startup auto-load** — once during `main()` initialization, after
///    `load_config()` reads `~/.config/nirc/config.toml`.
/// 2. **Hot-reload** — when the mtime watcher notices the config file
///    changed on disk.
/// 3. **`/load` command** — when the user explicitly asks to reload the
///    config from the default location or a custom path.
///
/// Updates applied:
/// - `ctx.config` is replaced wholesale.
/// - The nickname in the highlight set is updated if it changed.
/// - `ctx.app.nickname` is updated if it changed.
/// - Theme and palette are re-resolved from the new appearance settings.
///
/// Does NOT update `ctx.last_config_mtime` — the caller is responsible
/// for that, since for `/load <custom-path>` the default-path mtime is
/// irrelevant.
fn apply_loaded_config(ctx: &mut AppContext, new_config: config::NaimConfig) {
    if new_config.global.nickname != ctx.config.global.nickname {
        ctx.highlight_nicks.remove(&ctx.config.global.nickname);
        ctx.highlight_nicks.insert(new_config.global.nickname.clone());
        ctx.app.nickname = new_config.global.nickname.clone();
    }
    // Sync highlight nicks to App so route_message can detect mentions.
    ctx.app.set_highlight_nicks(ctx.highlight_nicks.clone());
    ctx.config = new_config;
    ctx.palette = NaimPalette::from_theme(&config::resolve_theme(
        &ctx.config.appearance.theme,
        &ctx.config.appearance.custom_colors,
    ));
    ctx.theme = Theme::from_palette(&ctx.palette);
}

/// Update `session_state` in response to an IRC self-join/part/kick notice.
///
/// The IRC backend phrases our own JOIN/PART/KICK events as:
///   - "You joined #foo"            (plain JOIN)
///   - "You joined #foo (account: X)" (extended-join JOIN)
///   - "You left #foo"              (PART, no reason)
///   - "You left #foo (reason)"     (PART with reason)
///   - "You were kicked from #foo by X"        (KICK, no reason)
///   - "You were kicked from #foo by X (reason)" (KICK with reason)
///
/// We parse the channel name out of the body and add/remove it from the
/// server's `joined_channels` list. The server is identified by
/// `irc_server_hint` — the most recently connected IRC server — which is
/// correct for the common single-IRC-server case.
fn track_irc_channel_change(
    session_state: &mut std::collections::HashMap<(ProtocolType, String), SessionServerState>,
    body: &str,
    irc_server_hint: &str,
) {
    // Extract channel name. IRC channels start with '#', '&', '!', or '+'.
    // We find the first whitespace-delimited token that starts with one of
    // these characters — that's the channel name. The token may have a
    // trailing ')' if extended-join formatted it as "#foo (account: X)" —
    // we strip trailing punctuation.
    let channel = body.split_whitespace().find(|tok| {
        tok.starts_with('#') || tok.starts_with('&') || tok.starts_with('!') || tok.starts_with('+')
    }).map(|tok| tok.trim_end_matches('(').trim_end_matches(')').to_owned());
    let Some(channel) = channel else { return };

    let is_join = body.starts_with("You joined ");
    let is_part = body.starts_with("You left ");
    let is_kick = body.starts_with("You were kicked from ");
    if !is_join && !is_part && !is_kick {
        return;
    }

    // Attribute to the hinted server. If no hint is set yet (shouldn't
    // happen, but be defensive), there's nothing we can do — bail.
    if irc_server_hint.is_empty() {
        return;
    }
    let key = (ProtocolType::Irc, irc_server_hint.to_owned());
    let state = session_state.entry(key).or_default();

    if is_join {
        // Avoid duplicates — a re-join after a kick shouldn't double the entry.
        if !state.joined_channels.iter().any(|c| c.eq_ignore_ascii_case(&channel)) {
            state.joined_channels.push(channel);
        }
    } else {
        // PART or KICK — remove the channel (case-insensitive match, since
        // some servers normalize channel case).
        state.joined_channels.retain(|c| !c.eq_ignore_ascii_case(&channel));
    }
}

/// Sync live session state back into the in-memory config so `/save` writes
/// a config that will reproduce the current session on next launch.
///
/// `ctx.config` holds the file as loaded at startup; the servers and
/// channels added with `/connect` and `/join` live only in `session_state`.
/// For each live server this finds or creates the matching `ServerEntry`
/// (by `name` or `address`), copies `address`, `tls`, `extra` and
/// `auto_join` from the session, and lists it in `global.auto_connect`.
/// Servers no longer connected are dropped from `auto_connect`.
///   3. Leave any `ServerEntry` that has NO matching session_state entry
///      alone — it might be a config-only entry the user wants to keep for
///      manual `/connect` later. We only touch `auto_connect`, not the
///      entry itself, in that case.
///
/// This produces a config where `auto_connect = ["libera"]` and
/// `[[servers]] name = "libera" auto_join = ["#foo", "#bar"]` — exactly
/// what's needed for the next launch to reproduce this session.
fn sync_config_from_session(
    config: &mut config::NaimConfig,
    session_state: &std::collections::HashMap<(ProtocolType, String), SessionServerState>,
) {
    // Build the new auto_connect list from live session state, preserving
    // the startup order for entries that were already there.
    let mut new_auto_connect: Vec<String> = Vec::new();
    // First, keep existing auto_connect entries that are still connected.
    for name in &config.global.auto_connect {
        if session_state.keys().any(|(_, n)| n == name)
            && !new_auto_connect.iter().any(|n| n == name) {
                new_auto_connect.push(name.clone());
            }
    }
    // Then append newly-connected servers in connection order. We can't
    // recover the exact connection order from a HashMap, so we sort
    // alphabetically for stable output.
    let mut new_servers: Vec<String> = session_state.keys()
        .filter(|(_, n)| !config.global.auto_connect.iter().any(|ac| ac == n))
        .map(|(_, n)| n.clone())
        .collect();
    new_servers.sort();
    for name in new_servers {
        if !new_auto_connect.contains(&name) {
            new_auto_connect.push(name);
        }
    }
    config.global.auto_connect = new_auto_connect;

    // Now update each server entry from session state.
    for ((protocol, server_name), state) in session_state {
        // Find or create the ServerEntry.
        let idx = config.servers.iter().position(|e| {
            &e.name == server_name || &e.address == server_name || e.address == state.address
        });
        let entry = if let Some(i) = idx {
            &mut config.servers[i]
        } else {
            // Create a new entry. We only reach here for ad-hoc `/connect`
            // commands that had no matching config entry.
            config.servers.push(config::ServerEntry {
                name: server_name.clone(),
                protocol: *protocol,
                address: state.address.clone(),
                nickname: None,
                password: None,
                auto_join: Vec::new(),
                tls: state.tls,
                auto_reconnect: true,
                proxy: None, history: None, extra: state.extra.clone(),
            });
            let last = config.servers.len() - 1;
            &mut config.servers[last]
        };

        // Update address/tls/extra from live state if the live state has
        // better info (e.g. the entry was created ad-hoc and we now know
        // the resolved address).
        if entry.address.is_empty() || entry.address == *server_name {
            entry.address = state.address.clone();
        }
        entry.tls = state.tls;
        // Merge extra: keep existing keys, add new ones from session state.
        for (k, v) in &state.extra {
            entry.extra.entry(k.clone()).or_insert_with(|| v.clone());
        }
        // Update the joined channels list. We sort for stable output so
        // repeated `/save`s don't churn the file with re-ordered lists.
        let mut channels = state.joined_channels.clone();
        channels.sort();
        // Dedup case-insensitively — defensive, in case the same channel
        // arrived with different casing (some servers normalize).
        let mut seen = std::collections::HashSet::new();
        channels.retain(|c| seen.insert(c.to_ascii_lowercase()));
        entry.auto_join = channels;
        // Ensure the entry's protocol is set correctly (in case the user
        // reconnected with a different protocol to the same name).
        entry.protocol = *protocol;
    }

    // For server entries that are in the config but NOT in session_state
    // (user disconnected), clear their auto_join (since we're not in those
    // channels anymore) and remove them from auto_connect. We keep the
    // entry itself so the user can `/connect <name>` again without
    // re-entering the address.
    for entry in &mut config.servers {
        let in_session = session_state.get(&(entry.protocol, entry.name.clone())).is_some()
            || session_state.values().any(|s| s.address == entry.address);
        if !in_session {
            entry.auto_join.clear();
        }
    }
    // Remove disconnected servers from auto_connect (already handled above
    // by only adding connected ones, but be explicit for clarity).
    config.global.auto_connect.retain(|name| {
        session_state.keys().any(|(_, n)| n == name)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NaimConfig, ServerEntry, GlobalConfig};

    /// `/save` with no live session state should leave `auto_connect` empty
    /// and not add any server entries. This is the "fresh start" case.
    #[test]
    fn sync_config_no_session_state_clears_auto_connect() {
        let mut config = NaimConfig {
            global: GlobalConfig { auto_connect: vec!["oldlibera".into()], ..GlobalConfig::default() },
            servers: vec![ServerEntry {
                name: "oldlibera".into(),
                protocol: ProtocolType::Irc,
                address: "irc.libera.chat:6697".into(),
                nickname: None, password: None,
                auto_join: vec!["#old".into()],
                tls: true, auto_reconnect: true, proxy: None, history: None, extra: Default::default(),
            }],
            ..NaimConfig::default()
        };
        let session = std::collections::HashMap::new();
        sync_config_from_session(&mut config, &session);
        assert!(config.global.auto_connect.is_empty(),
            "disconnected servers must not be in auto_connect");
        // The server entry itself is preserved (so the user can reconnect
        // manually), but its auto_join is cleared (we're not in those channels).
        assert_eq!(config.servers.len(), 1);
        assert!(config.servers[0].auto_join.is_empty(),
            "disconnected server's auto_join must be cleared");
    }

    /// `/save` with one connected IRC server + 2 joined channels should
    /// populate `auto_connect = ["libera"]` and the server entry's
    /// `auto_join = ["#foo", "#bar"]`.
    #[test]
    fn sync_config_one_server_two_channels() {
        let mut config = NaimConfig::default();
        let mut session = std::collections::HashMap::new();
        session.insert(
            (ProtocolType::Irc, "libera".into()),
            SessionServerState {
                address: "irc.libera.chat:6697".into(),
                tls: true,
                joined_channels: vec!["#foo".into(), "#bar".into()],
                extra: Default::default(),
            },
        );
        sync_config_from_session(&mut config, &session);
        assert_eq!(config.global.auto_connect, vec!["libera"]);
        assert_eq!(config.servers.len(), 1);
        let entry = &config.servers[0];
        assert_eq!(entry.name, "libera");
        assert_eq!(entry.address, "irc.libera.chat:6697");
        assert!(entry.tls);
        // Channels are sorted for stable output.
        assert_eq!(entry.auto_join, vec!["#bar", "#foo"]);
    }

    /// `/save` with an ad-hoc `/connect` (no pre-existing ServerEntry) should
    /// create a new ServerEntry from the session state.
    #[test]
    fn sync_config_creates_entry_for_ad_hoc_connect() {
        let mut config = NaimConfig::default();
        let mut session = std::collections::HashMap::new();
        session.insert(
            (ProtocolType::Irc, "irc.efnet.org".into()),
            SessionServerState {
                address: "irc.efnet.org:6667".into(),
                tls: false,
                joined_channels: vec!["#test".into()],
                extra: Default::default(),
            },
        );
        sync_config_from_session(&mut config, &session);
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].name, "irc.efnet.org");
        assert_eq!(config.servers[0].address, "irc.efnet.org:6667");
        assert!(!config.servers[0].tls);
        assert_eq!(config.servers[0].auto_join, vec!["#test"]);
    }

    /// `/save` should preserve SASL/extra settings from the existing
    /// ServerEntry — we must not lose credentials on save.
    #[test]
    fn sync_config_preserves_sasl_extra() {
        let mut extra = std::collections::HashMap::new();
        extra.insert("sasl_username".into(), "alice".into());
        extra.insert("sasl_password".into(), "secret".into());
        extra.insert("sasl_mechanism".into(), "plain".into());
        let mut config = NaimConfig {
            servers: vec![ServerEntry {
                name: "libera".into(),
                protocol: ProtocolType::Irc,
                address: "irc.libera.chat:6697".into(),
                nickname: None, password: None,
                auto_join: vec![],
                tls: true, auto_reconnect: true,
                proxy: None, history: None, extra: extra.clone(),
            }],
            ..NaimConfig::default()
        };
        let mut session = std::collections::HashMap::new();
        session.insert(
            (ProtocolType::Irc, "libera".into()),
            SessionServerState {
                address: "irc.libera.chat:6697".into(),
                tls: true,
                joined_channels: vec!["#foo".into()],
                extra: std::collections::HashMap::new(), // session has no extras
            },
        );
        sync_config_from_session(&mut config, &session);
        // SASL extras must survive the save.
        assert_eq!(config.servers[0].extra.get("sasl_username"), Some(&"alice".to_string()));
        assert_eq!(config.servers[0].extra.get("sasl_password"), Some(&"secret".to_string()));
        assert_eq!(config.servers[0].extra.get("sasl_mechanism"), Some(&"plain".to_string()));
        // And the joined channel must be added.
        assert_eq!(config.servers[0].auto_join, vec!["#foo"]);
    }

    /// `track_irc_channel_change` should add channels on "You joined" and
    /// remove them on "You left" / "You were kicked".
    #[test]
    fn track_join_and_part() {
        let mut session = std::collections::HashMap::new();
        // Join #foo
        track_irc_channel_change(&mut session, "You joined #foo", "libera");
        assert_eq!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels,
            vec!["#foo".to_string()]
        );
        // Join #bar
        track_irc_channel_change(&mut session, "You joined #bar", "libera");
        assert_eq!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels,
            vec!["#foo".to_string(), "#bar".to_string()]
        );
        // Leave #foo
        track_irc_channel_change(&mut session, "You left #foo", "libera");
        assert_eq!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels,
            vec!["#bar".to_string()]
        );
        // Kicked from #bar
        track_irc_channel_change(&mut session, "You were kicked from #bar by op", "libera");
        assert!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels.is_empty()
        );
    }

    /// Extended-join format "You joined #foo (account: alice)" must parse.
    #[test]
    fn track_extended_join_format() {
        let mut session = std::collections::HashMap::new();
        track_irc_channel_change(&mut session, "You joined #foo (account: alice)", "libera");
        assert_eq!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels,
            vec!["#foo".to_string()]
        );
    }

    /// "You left #foo (reason)" must parse the channel, not include the reason.
    #[test]
    fn track_part_with_reason() {
        let mut session = std::collections::HashMap::new();
        track_irc_channel_change(&mut session, "You joined #foo", "libera");
        track_irc_channel_change(&mut session, "You left #foo (bye)", "libera");
        assert!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels.is_empty()
        );
    }

    /// Non-self join/part notices ("alice joined") must be ignored — we
    /// only track OUR OWN joins/parts.
    #[test]
    fn track_ignores_other_users_join() {
        let mut session = std::collections::HashMap::new();
        track_irc_channel_change(&mut session, "alice joined", "libera");
        track_irc_channel_change(&mut session, "bob left", "libera");
        // No session state should have been created.
        assert!(session.is_empty());
    }

    /// Re-joining a channel we're already in shouldn't duplicate the entry.
    #[test]
    fn track_join_dedup() {
        let mut session = std::collections::HashMap::new();
        track_irc_channel_change(&mut session, "You joined #foo", "libera");
        track_irc_channel_change(&mut session, "You joined #foo", "libera");
        track_irc_channel_change(&mut session, "You joined #FOO", "libera"); // case-insensitive
        assert_eq!(
            session.get(&(ProtocolType::Irc, "libera".into())).unwrap().joined_channels.len(),
            1
        );
    }
}