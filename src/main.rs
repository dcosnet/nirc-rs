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
mod logging;  // 0.1.2: per-channel naim-format logger (C3)
mod plugins;
mod protocols;
mod transfer;
mod tui;

use crate::config::{load_config, config_mtime};
use crate::core::history;
use crate::core::app::App;
use crate::core::command::{parse_command, Command};
use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use crate::core::vars::VarStore;
use crate::engine::dispatcher::{Dispatcher, DispatcherEvent};
use crate::engine::notify::{NotifyConfig, NotifyEngine, NotificationUrgency};
use crate::logging::{ChannelLogger, LogConfig};
use crate::plugins::{HookEvent, HookResult, PluginManager};
use crate::tui::chat_view::ChatView;
use crate::tui::console::{ConsoleAnim, ConsoleBuffer, ConsoleLayer, ConsoleOverlay};
use crate::tui::foundation::{NaimPalette, Theme, Tui, TuiEvent, poll_event};
use crate::tui::input_bar::{compile_keybindings, handle_input_key, render_input_bar, render_status_bar, render_top_status_bar, truncate_to_width, InputAction};
use crate::tui::menubar::{MenuBarState, render_menubar};
#[allow(unused_imports)]
use crate::tui::transfer_widget::TransferListWidget;
use crate::tui::winlist::WinlistWidget;
use crate::transfer::TransferManager;
use ratatui::prelude::*;
use std::collections::{HashSet, VecDeque};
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
    palette: NaimPalette,
    theme: Theme,
    config: config::NaimConfig,
    active_tab_idx: usize,
    connected_protocols: Vec<ProtocolType>,
    /// Per-tab scroll offset (lines from the bottom). 0 = following tail.
    /// A7 scroll lock: non-zero means user has scrolled up; new messages
    /// won't auto-scroll the view until user releases (PgDn to bottom).
    scroll_offsets: std::collections::HashMap<usize, usize>,
    highlight_nicks: HashSet<String>,
    notification_queue: VecDeque<String>,
    show_transfers: bool,
    /// Quake-style console animation state (replaces the old bool).
    console_anim: ConsoleAnim,
    /// Console scroll offset (lines from the bottom of the ring buffer).
    console_scroll: usize,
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
    show_join_quit: bool,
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
            if let Err(e) = std::fs::write(&path, &json) {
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
        Ok(data) => match std::fs::write(&path, &data) {
            Ok(()) => debug!(path = %path.display(), "Saved Matrix tokens to disk"),
            Err(e) => warn!(path = %path.display(), %e, "Failed to write matrix_tokens.json"),
        },
        Err(e) => warn!(%e, "Failed to serialize Matrix tokens"),
    }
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
    // 0.8.1c: Do NOT attach a fmt::layer to stdout or stderr. In raw mode
    // with the alternate screen, even stderr writes from tracing appear as
    // garbage text mixed into the TUI rendering (the terminal does not
    // separate stderr from the alt-screen buffer). All log events are still
    // captured by the ConsoleLayer (F1 overlay) for in-app viewing. Users
    // who need a persistent log file can set RUST_LOG=debug and redirect:
    //   nirc-rs 2>debug.log   (won't work — we no longer write to stderr)
    // Instead, the ConsoleLayer is the sole output; for file logging, use
    // the per-channel ChannelLogger which writes to ~/.nirc/logs/.
    tracing_subscriber::registry()
        .with(console_layer)
        .with(env_filter)
        .init();

    info!(version = env!("CARGO_PKG_VERSION"), nickname = %config.global.nickname, "nirc-rs starting");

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
        app: App::new(config.global.nickname.clone()),
        palette,
        theme: theme.clone(),
        config: config.clone(),
        active_tab_idx: 0,
        connected_protocols: Vec::new(),
        scroll_offsets: std::collections::HashMap::new(),
        highlight_nicks: { let mut s = HashSet::new(); s.insert(config.global.nickname.clone()); s },
        notification_queue: VecDeque::new(),
        show_transfers: false,
        console_anim: ConsoleAnim::Hidden,
        console_scroll: 0,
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
        show_join_quit: true,
        last_config_mtime: config_mtime(),
        last_terminal_title: String::new(),
        last_history_save: std::time::Instant::now(),
        input_throttle: crate::core::throttle::InputThrottle::default(),
    };
    ctx.app.ensure_tab(ProtocolType::Irc, "Status", "Status", true);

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
        let (proto, target) = status_target(&ctx);
        let msg = ChatMessage::notice(proto, &target, &notice);
        ctx.app.route_message(msg);
    }

    // Load scrollback history from disk.
    let loaded = history::load_all(ctx.config.appearance.max_scrollback);
    for (_tab_id, protocol, source, messages) in loaded {
        let idx = ctx.app.ensure_tab(protocol, &source, &source, false);
        if let Some(tab) = ctx.app.tab_at_mut(idx) {
            tab.prepend_messages(messages);
        }
    }

    // Dispatcher
    let (dispatcher_cmd_tx, dispatcher_cmd_rx) = mpsc::channel(64);
    let (event_tx, mut event_rx) = mpsc::channel(512);

    // Transfers
    let (msg_for_transfer_tx, _msg_for_transfer_rx) = mpsc::channel(32);
    let transfer_manager = Arc::new(TransferManager::new(msg_for_transfer_tx));
    let (_progress_tx, mut _progress_rx): (mpsc::Sender<crate::transfer::engine::TransferProgress>, _) = mpsc::channel(32);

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
        suppress_when_focused: false,
    };
    let mut notify_engine = NotifyEngine::new(&config.global.nickname, notify_config, notify_tx);

    // Plugins: load built-in (compile-time) plugins first, then scan
    // ~/.nirc/plugins/ for dynamic .so/.dylib plugins (N-3.1).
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

    // Noise identity keypair — used by ADC's encrypted C-C connections.
    // (BitChat P2P identity generation was removed in 0.10.2; the underlying
    // Noise primitive is retained because ADC's C-C connections use it.)
    let _noise_keypair = engine::crypto::NoiseKeypair::generate();
    info!(fingerprint = %_noise_keypair.fingerprint, "Noise identity key generated");

    // Spawn dispatcher with server entries (for TLS/SASL config lookup)
    let mut dispatcher = Dispatcher::new(dispatcher_cmd_rx, event_tx, config.global.nickname.clone());
    dispatcher.set_server_entries(config.servers.clone());
    // Feed persisted Matrix tokens into the dispatcher for session resume.
    dispatcher.set_matrix_tokens(ctx.matrix_tokens.clone());
    // Feed persisted Discord tokens into the dispatcher for session resume.
    dispatcher.set_discord_tokens(ctx.discord_tokens.clone());
    let _msg_sender = dispatcher.message_sender();
    tokio::spawn(async move { dispatcher.run().await; });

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
    let mut last_synced_tab_idx: usize = usize::MAX;
    let mut last_synced_tab_protocol = ProtocolType::Irc;

    info!("All subsystems initialized. Entering main loop.");

    let tick_rate = 80u64;
    let mut notification_flash: Option<std::time::Instant> = None;
    let mut last_tick = std::time::Instant::now();

    loop {
        // Compute dt for console animation.
        let now = std::time::Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f32();
        last_tick = now;
        // Tick the console animation each frame.
        ctx.console_anim = ctx.console_anim.tick(dt);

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
            //   │ ● Proto │ Nick: name │ Tab: title (N unread) │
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
                render_top_status_bar(top_area, buf, &ctx.app, &ctx.theme,
                    &ctx.connected_protocols, ctx.online_since, active_xfers,
                    xfer_summary.as_ref());
            }

            // ── Chat area ──────────────────────────────────────────────────
            if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
                let scroll = ctx.scroll_offsets.get(&ctx.active_tab_idx).copied().unwrap_or(0);
                let messages = tab.visible_messages(ctx.config.appearance.max_scrollback);
                let chat_view = ChatView::new(messages, &ctx.theme, &ctx.highlight_nicks, scroll);
                chat_view.render(Rect::new(0, chat_top, width, chat_height), buf);
            }

            // ── Window list (overlaid on right side of chat area) ─────────
            // Winlist now filters tabs via `Tab::is_in_winlist()`.
            // For IRC, this means only channels the user has actually
            // joined appear in the side menu — no more populating the
            // winlist with every channel we received a NOTICE/NAMES reply
            // about. Non-IRC protocols and non-channel IRC tabs (PMs,
            // server tab) always appear.
            //
            // `Visible` mode (the persistent toggle from F4) now
            // shows the winlist even when only 1 tab exists. Previously
            // the `tab_count() > 1` guard hid it, which made the toggle
            // feel broken on a fresh connect. `Auto` and `Hidden` still
            // require 2+ tabs so the winlist doesn't pop up uninvited on
            // the bare Status tab.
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

            if wl_visible && ctx.app.tab_count() >= winlist_min_tabs && width > 20 {
                // Filter to tabs that should appear in the winlist. The
                // active tab is always included (even if its `is_in_winlist()`
                // is false, e.g. an IRC channel we just parted but haven't
                // switched away from) so the highlight stays visible.
                let active_id = ctx.app.active_tab().id.clone();
                // Check if any VISIBLE per-network server tab exists (i.e. an
                // is_server tab whose id is NOT the global "IRC:Status"
                // console and is not hidden). If so, hide "IRC:Status" from
                // the winlist. If the network tab is hidden, show Status so
                // the user always has at least one visible tab.
                let has_network_tab = (0..ctx.app.tab_count())
                    .filter_map(|i| ctx.app.tab_at(i))
                    .any(|t| t.is_server && t.id != "IRC:Status" && !t.hidden);
                let tabs: Vec<crate::core::app::Tab> = (0..ctx.app.tab_count())
                    .filter_map(|i| ctx.app.tab_at(i).cloned())
                    .filter(|t| {
                        // Hide the global Status console when a real network
                        // tab exists. The Status tab is still alive in memory
                        // (so global notices have somewhere to go when no
                        // network tab is active), just not shown.
                        if has_network_tab && t.id == "IRC:Status" {
                            return false;
                        }
                        t.is_in_winlist() || t.id == active_id
                    })
                    .collect();
                if !tabs.is_empty() {
                    // Find the active tab's index in the FILTERED list.
                    // The WinlistWidget highlights `active_idx` — passing the
                    // unfiltered index would highlight the wrong tab or
                    // panic if it's out of bounds.
                    let filtered_active = tabs.iter().position(|t| t.id == active_id)
                        .unwrap_or(0);
                    let winlistchars = 16u16;
                    let winlistheight = 90u8;
                    let conn_name = ctx.connected_protocols.iter().next()
                        .map(|p| p.label()).unwrap_or("nirc");
                    let winlist = WinlistWidget::new(&tabs, filtered_active, &ctx.palette,
                        winlistchars, winlistheight, conn_name);
                    winlist.render(Rect::new(0, chat_top, width, chat_height), buf);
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
            if total_active > 0 && !ctx.show_transfers {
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
                    let ip_footnote = format!(" {}", local_ip_str());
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
            } else if !ctx.show_transfers {
                // No active transfers — show IP footnote on the right.
                let ip_footnote = format!(" {}", local_ip_str());
                let ip_w = ip_footnote.chars().count() as u16;
                if ip_w <= width {
                    let x = width - ip_w;
                    buf_set_string(buf, x, status_row, &ip_footnote,
                        Style::default().fg(Color::DarkGray).bg(ctx.theme.status_bg));
                }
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
        match poll_event(tick_rate)? {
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
                // NOTE: F1 now opens the menu, not the console. The console is
                // no longer directly accessible via a key binding in 0.9.0.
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

                let action = handle_input_key(key, &mut ctx.app, Some(&custom_keybindings));
                match action {
                    InputAction::None => {}
                    InputAction::SendMessage(body) => {
                        // Apply /eval / alias / variable expansion before sending.
                        let expanded = ctx.var_store.eval_full(&body);
                        let (tab_protocol, tab_id, nickname) = {
                            let tab = ctx.app.active_tab();
                            (tab.protocol, tab.id.clone(), ctx.app.nickname.clone())
                        };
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
                        if expanded.starts_with('/') {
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
                                    &mut notify_engine, &mut notification_flash, &logger).await;
                                continue;
                            }
                        }
                        // A7: user typed input — release scroll lock on the active tab.
                        ctx.scroll_offsets.insert(ctx.active_tab_idx, 0);
                        // Bump the active tab's last-activity timestamp so Ctrl-N
                        // priority ordering treats a tab the user is actively
                        // sending into as "conversed" even before the echo round-trips.
                        ctx.app.active_tab_mut().note_user_activity();

                        // ── Input throttle + line guard ───────────────────────────
                        // The user reported accidentally spamming a channel with
                        // 20+ lines. Two protections apply here:
                        //   1. Split `expanded` on newlines (paste guard) — cap
                        //      the number of lines we'll send in one submission.
                        //   2. Apply a sliding-window rate limit so a stuck key
                        //      or rapid-fire Enter can't flood the channel.
                        // See `core::throttle` for the full rationale.
                        let lines_to_send =
                            crate::core::throttle::InputThrottle::split_lines(&expanded);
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
                                    );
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
                            let echo = ChatMessage::text(tab_protocol, tab_target, &nickname, line_body, true);
                            ctx.app.route_message(echo.clone());
                            // The echo goes to the active tab, which the user is
                            // looking at — clear the unread bump so the winlist
                            // doesn't falsely show it as having new messages.
                            ctx.app.active_tab_mut().mark_read();
                            logger.log(&echo, &ctx.irc_server_hint);
                            plugin_manager.dispatch_hook(&HookEvent::MessageReceived(echo));
                            let _ = dispatcher_cmd_tx.send(Command::Msg {
                                target: tab_id.clone(),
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
                            &mut notify_engine, &mut notification_flash, &logger).await;
                    }
                    InputAction::Quit => {
                        let _ = dispatcher_cmd_tx.send(Command::Quit { reason: None }).await;
                        plugin_manager.dispatch_hook(&HookEvent::Shutdown);
                        break;
                    }
                    InputAction::NextWindow => {
                        let count = ctx.app.tab_count();
                        if count > 1 {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            let next = (ctx.active_tab_idx + 1) % count;
                            ctx.app.switch_tab(next);
                            ctx.active_tab_idx = next;
                            ctx.scroll_offsets.insert(next, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                        }
                    }
                    InputAction::PrevWindow => {
                        let count = ctx.app.tab_count();
                        if count > 1 {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            let prev = if ctx.active_tab_idx == 0 { count - 1 } else { ctx.active_tab_idx - 1 };
                            ctx.app.switch_tab(prev);
                            ctx.active_tab_idx = prev;
                            ctx.scroll_offsets.insert(prev, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                        }
                    }
                    InputAction::JumpUnread => {
                        // Ctrl-N — naim-style "next active window".
                        //
                        // Original naim behaviour, per user description:
                        //   "a ctrl-n brought the next active window regardless
                        //    of origin protocol. it also kept prior convos as
                        //    priority over non conversed channels."
                        //
                        // So instead of only jumping to a tab with unread
                        // messages (the old behaviour, which silently did
                        // nothing when nothing was unread), we now always
                        // advance to the next tab in priority order:
                        //   1. Unread tabs first (most recently active wins)
                        //   2. Tabs with prior conversation but no unread
                        //   3. Tabs with no conversation (server, fresh joins)
                        // All protocols are mixed together — Ctrl-N never
                        // stays inside the current protocol.
                        let next = ctx.app.next_tab_by_priority(ctx.active_tab_idx);
                        if next != ctx.active_tab_idx {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(next);
                            ctx.active_tab_idx = next;
                            ctx.scroll_offsets.insert(next, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                        }
                    }
                    InputAction::JumpBack => {
                        if ctx.prev_tab_idx != ctx.active_tab_idx {
                            let prev = ctx.prev_tab_idx;
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(prev);
                            ctx.active_tab_idx = prev;
                            ctx.scroll_offsets.insert(prev, 0);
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
                        ctx.show_join_quit = !ctx.show_join_quit;
                    }
                    InputAction::TabComplete => {
                        let tab = ctx.app.active_tab();
                        if tab.input.is_empty() {
                            let count = ctx.app.tab_count();
                            if count > 1 {
                                ctx.prev_tab_idx = ctx.active_tab_idx;
                                let next = (ctx.active_tab_idx + 1) % count;
                                ctx.app.switch_tab(next);
                                ctx.active_tab_idx = next;
                            }
                        }
                    }
                    InputAction::ScrollUp => {
                        // A7: scrolling up engages scroll lock (offset increases).
                        *ctx.scroll_offsets.entry(ctx.active_tab_idx).or_insert(0) += 10;
                    }
                    InputAction::ScrollDown => {
                        // A7: scrolling down decreases offset; reaching 0 releases the lock.
                        let e = ctx.scroll_offsets.entry(ctx.active_tab_idx).or_insert(0);
                        *e = e.saturating_sub(10);
                    }
                    InputAction::PrevBuffer => {
                        // Ctrl-P: previous buffer in priority order.
                        let prev = ctx.app.prev_tab_by_priority(ctx.active_tab_idx);
                        if prev != ctx.active_tab_idx {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(prev);
                            ctx.active_tab_idx = prev;
                            ctx.scroll_offsets.insert(prev, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                        }
                    }
                    InputAction::NextActiveBuffer => {
                        // Ctrl-A: next active buffer (same priority ordering as Ctrl-N).
                        let next = ctx.app.next_tab_by_priority(ctx.active_tab_idx);
                        if next != ctx.active_tab_idx {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(next);
                            ctx.active_tab_idx = next;
                            ctx.scroll_offsets.insert(next, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                        }
                    }
                    InputAction::HighlightCycle => {
                        // Ctrl-Z: cycle through recent highlight nicks, scroll to their message.
                        if ctx.highlight_senders.is_empty() {
                            ctx.highlight_senders = ctx.app.recent_senders(50);
                            ctx.highlight_cycle_idx = 0;
                        }
                        if !ctx.highlight_senders.is_empty() {
                            let (ref nick, msg_idx) = ctx.highlight_senders[ctx.highlight_cycle_idx];
                            let notice = ChatMessage::notice(
                                ctx.app.active_tab().protocol,
                                &ctx.app.active_tab().id,
                                &format!("[highlight] {}", nick),
                            );
                            ctx.app.route_message(notice);
                            if let Some(_tab) = ctx.app.tab_at(ctx.active_tab_idx) {
                                let total = ctx.app.tab_message_count(ctx.active_tab_idx);
                                let offset = total.saturating_sub(msg_idx);
                                ctx.scroll_offsets.insert(ctx.active_tab_idx, offset);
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
                        ctx.scroll_offsets.insert(ctx.active_tab_idx, 0);
                    }
                    _ => {}
                }
            }
            Some(TuiEvent::Resize(_, _)) => {}
            Some(TuiEvent::Paste(text)) => {
                for c in text.chars() { ctx.app.insert_char(c); }
            }
            Some(TuiEvent::Tick) => {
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
                    history::save_all(&ctx.app, ctx.config.appearance.max_scrollback);
                    ctx.last_history_save = std::time::Instant::now();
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
                            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                            for i in 0..ctx.app.tab_count() {
                                if let Some(tab) = ctx.app.tab_at(i) {
                                    if tab.is_server && seen.insert(tab.id.clone()) {
                                        let marker = if i == ctx.active_tab_idx { "*" } else { " " };
                                        lines.push_str(&format!("{} [{}] {} {}\n",
                                            marker, i, tab.protocol, tab.title));
                                    }
                                }
                            }
                            if seen.is_empty() {
                                lines.push_str("(no connections)\n");
                            }
                            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &lines);
                            ctx.app.route_message(msg);
                        }
                        "__internal:ctrl_n" => {
                            // Next unread window (same logic as Ctrl-N key binding).
                            let next = ctx.app.next_tab_by_priority(ctx.active_tab_idx);
                            if next != ctx.active_tab_idx {
                                ctx.prev_tab_idx = ctx.active_tab_idx;
                                ctx.app.switch_tab(next);
                                ctx.active_tab_idx = next;
                            }
                        }
                        "__internal:ctrl_l" => {
                            // Force terminal redraw — a no-op here because ratatui
                            // redraws every frame automatically.
                        }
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
                                    &mut notify_engine, &mut notification_flash, &logger).await;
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

                // Sync the active tab's protocol+source to the dispatcher
                // so /me, /join, /say, /part route to the correct protocol.
                // Only send when the tab actually changes.
                if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
                    if ctx.active_tab_idx != last_synced_tab_idx
                        || tab.protocol != last_synced_tab_protocol
                    {
                        // Extract source from tab.id ("Mtx:!room:org" → "!room:org").
                        let source = tab.id.split_once(':')
                            .map(|(_, s)| s.to_owned())
                            .unwrap_or_else(|| tab.id.clone());
                        let _ = dispatcher_cmd_tx.send(Command::SetTabContext {
                            protocol: tab.protocol,
                            source,
                        }).await;
                        last_synced_tab_idx = ctx.active_tab_idx;
                        last_synced_tab_protocol = tab.protocol;
                    }
                }

                while let Ok(event) = event_rx.try_recv() {
                    match event {
                        DispatcherEvent::Message(msg) => {
                            // Intercept Matrix token notices for persistence.
                            // The token is emitted by matrix.rs as a notice with prefix
                            // "[matrix-token]". We parse it, store it, and DON'T display
                            // the raw token to the user.
                            if msg.protocol == ProtocolType::Matrix
                                && msg.body.starts_with("[matrix-token] ")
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
                            if msg.protocol == ProtocolType::Discord
                                && msg.body.starts_with("[discord-session] ")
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

                            let hook = plugin_manager.dispatch_hook(&HookEvent::MessageReceived(msg.clone()));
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
                                            ctx.app.nickname = new_nick.to_owned();
                                        }
                                    }
                                    // per-channel logging.
                                    logger.log(&msg, &ctx.irc_server_hint);
                                    ctx.app.route_message(msg);
                                    // A7: do NOT reset scroll_offsets here — if the user has
                                    // scrolled up, new messages should NOT auto-scroll the view.
                                    // The lock is released only by user input (PgDn or typing).
                                }
                                HookResult::Consume => { debug!("Message consumed by plugin"); }
                                HookResult::Modified(modified) => {
                                    if let HookEvent::MessageReceived(m) = modified {
                                        logger.log(&m, &ctx.irc_server_hint);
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
                            // Proactively create a per-network tab so all
                            // subsequent connection notices (001 welcome,
                            // ISUPPORT dump, MOTD, disconnect/reconnect, etc.)
                            // land in ONE tab named after the network —
                            // instead of fragmenting across `<our_nick>`,
                            // `""`, and `<host>` ghost tabs.
                            //
                            // `server` here is the user-supplied network
                            // name (e.g. "libera") from Command::Connect,
                            // which the dispatcher forwarded verbatim.
                            // The IRC backend uses config.network_name
                            // (also set to this value) as the ChatMessage
                            // source for all non-channel/non-PM notices,
                            // so they'll route_message into this same tab.
                            if !server.is_empty() {
                                let idx = ctx.app.ensure_tab(protocol, server, server, true);
                                // Switch to the network tab on first connect
                                // so the user lands there immediately.
                                if ctx.active_tab_idx != idx {
                                    ctx.prev_tab_idx = ctx.active_tab_idx;
                                    ctx.app.switch_tab(idx);
                                    ctx.active_tab_idx = idx;
                                    ctx.scroll_offsets.insert(idx, 0);
                                }
                            }
                            plugin_manager.dispatch_hook(&HookEvent::ProtocolConnected { protocol, server: server.clone() });
                        }
                        DispatcherEvent::ProtocolDisconnected { protocol, reason } => {
                            ctx.connected_protocols.retain(|p| *p != protocol);
                            plugin_manager.dispatch_hook(&HookEvent::ProtocolDisconnected { protocol, reason });
                        }
                        DispatcherEvent::LocalEvent { name, data } => {
                            match name.as_str() {
                                "open_query" => {
                                    // /dm or /query: open a query window for the target.
                                    let tab = ctx.app.active_tab();
                                    let proto = tab.protocol;
                                    ctx.app.ensure_tab(proto, &data, &data, false);
                                    // Switch to the newly opened query tab.
                                    if let Some(idx) = ctx.app.find_tab(proto, &data) {
                                        ctx.prev_tab_idx = ctx.active_tab_idx;
                                        ctx.app.switch_tab(idx);
                                        ctx.active_tab_idx = idx;
                                        ctx.scroll_offsets.insert(idx, 0);
                                    }
                                }
                                _ => {
                                    // Generic local event: show as notice in Status.
                                    let proto = if name.starts_with("matrix_") { ProtocolType::Matrix } else { ProtocolType::Irc };
                                    let msg = ChatMessage::notice(proto, "Status", &format!("[{}] {}", name, data));
                                    ctx.app.route_message(msg);
                                }
                            }
                        }
                    }
                }
                while let Ok(_progress) = _progress_rx.try_recv() {}
                while let Ok(notif) = notify_rx.try_recv() {
                    let line = format!("[{}] {}", notif.title, notif.body);
                    ctx.notification_queue.push_back(line);
                    if ctx.notification_queue.len() > 50 { ctx.notification_queue.pop_front(); }
                    if matches!(notif.urgency, NotificationUrgency::Normal | NotificationUrgency::Critical) {
                        eprint!("\x07");
                    }
                }
            }
            None => {}
        }
    }

    // Save scrollback to disk on clean exit.
    history::save_all(&ctx.app, ctx.config.appearance.max_scrollback);
    // Reset terminal title on exit.
    set_terminal_title("nirc");

    // flush log files on shutdown.
    logger.flush();
    info!("nirc-rs shutting down");
    Ok(())
}

/// Handle a parsed user command from the input bar.
async fn handle_user_command(
    cmd: &Command,
    ctx: &mut AppContext,
    dispatcher_cmd_tx: &mpsc::Sender<Command>,
    transfer_manager: &Arc<TransferManager>,
    plugin_manager: &mut PluginManager,
    _notify_engine: &mut NotifyEngine,
    _notification_flash: &mut Option<std::time::Instant>,
    logger: &Arc<ChannelLogger>,
) {
    match cmd {
        Command::Clear => {
            ctx.app.clear_active_tab();
            ctx.scroll_offsets.insert(ctx.active_tab_idx, 0);
        }
        Command::ClearAll => {
            // Clear every tab's messages. We iterate by index since
            // clear_active_tab() only touches the active one.
            let count = ctx.app.tab_count();
            for i in 0..count {
                ctx.app.clear_tab_at(i);
            }
            ctx.scroll_offsets.clear();
        }
        Command::Version | Command::Info => {
            let ver = concat!("nirc-rs v", env!("CARGO_PKG_VERSION"));
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", ver);
            ctx.app.route_message(msg);
        }
        Command::Help => {
            let help_text = concat!(
                "nirc-rs 0.9.0 commands (naim-compatible):\n",
                "\n",
                "  Connection\n",
                "    /connect <proto> <server>  Connect (TLS auto if port 6697)\n",
                "    /disconnect [proto]        Disconnect\n",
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
                "    /set <var> [value]         Set/clear variable\n",
                "    /get <var>                 Print variable\n",
                "    /alias <name> <command>    Define alias ($1, $2, $* expand)\n",
                "    /unalias <name>            Remove alias\n",
                "    /bind <key> <command>      Bind key (^R, M-Tab, F5)\n",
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
                "    /jump [winname]            Jump to window / next unread\n",
                "    /jumpback                  Jump to previous window\n",
                "    /winlist [HIDDEN|VISIBLE|AUTO]\n",
                "    /save                      Save config\n",
                "    /load [path]               Reload config (default or custom path)\n",
                "    /clear /clearall           Clear windows\n",
                "    /version /info             Show client version\n",
                "    /sendfile <target> <path>  Send file (current protocol)\n",
                "    /xfer <proto> <user> [path] Send file on specific protocol\n",
                "    /transfers                 Toggle transfer panel\n",
                "    /plugins                   List plugins\n",
                "    /vault <action>            Manage identities\n",
                "    /quit                      Quit\n",
                "\n",
                "Keys: End/Home=windows, Delete=del char, Insert=scroll bottom,\n",
                "      Ctrl-N=jump unread, Ctrl-B=jump back, Ctrl-P=prev buffer,\n",
                "      Ctrl-A=next active, Ctrl-Z=highlight cycle,\n",
                "      F1=menu, F4=winlist,\n",
                "      PgUp/PgDn=scroll (locks when scrolled up),\n",
                "      Up/Down=command history, Tab=complete/next window.\n",
                "\n",
                "Markup in messages: <B>, <I>, <U>, <R>, <FONT COLOR=\"red\">\n",
                "\n",
                "Matrix (0.2.0):\n",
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
                "Discord (0.7.0):\n",
                "  /connect discord <name>    Connect (uses config for bot_token)\n",
                "  /discord join <invite>     Join a guild by invite code\n",
                "  /discord leave <guild>    Leave a guild\n",
                "  /discord members <guild>  List guild members\n",
                "  /discord servers           List joined guilds\n",
                "\n",
                "Stout (0.7.0):\n",
                "  /connect stout <name>      Connect (Discord-API-compatible)\n",
                "\n",
                "Spacebar (0.7.0):\n",
                "  /connect spacebar <name>  Connect (Discord-API-compatible)\n",
                "\n",
                "Nerimity (0.7.0):\n",
                "  /connect nerimity <name>   Connect (custom REST+WS)\n",
                "\n",
                "ADC/DC++ (0.4.0):\n",
                "  /connect adc <name>       Connect (port 411)\n",
                "  /adc search <query>      Search hub for files\n",
                "  /adc users                List users on hub\n",
                "  /adc broadcast <msg>       Broadcast to hub\n",
                "  /adc get <sid> <path>      Download file from user\n",
                "\n",
                "Media (0.10.1):\n",
                "  /url <url>                 Open URL in OS default browser\n",
                "  /video <url>               Launch video in OS default player\n",
                "  /image <url>               Attempt inline image (falls back to /url)\n",
                "\n",
                "Note: BitChat P2P support was removed in 0.10.2 pending clarity on\n",
                "      Jack Dorsey's BitChat project and the India courts situation.\n",
                "      See NOTICES.md for the full rationale.\n",
            );
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", help_text);
            ctx.app.route_message(msg);
        }
        Command::DiscordJoin { .. } | Command::DiscordLeave { .. }
        | Command::DiscordMembers { .. } | Command::DiscordServers => {
            // Forward Discord commands to dispatcher.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::StoutJoin { .. } | Command::StoutLeave { .. } | Command::StoutMembers { .. } | Command::StoutServers => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::SpacebarJoin { .. } | Command::SpacebarLeave { .. } | Command::SpacebarMembers { .. } | Command::SpacebarServers => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::NerimityJoin { .. } | Command::NerimityLeave { .. } | Command::NerimityMembers { .. } | Command::NerimityServers => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        // NOTE: BitChat command handlers removed in 0.10.2. See NOTICES.md.
        Command::PluginList => {
            let plugins = plugin_manager.list_plugins();
            if plugins.is_empty() {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status", "No plugins loaded.");
                ctx.app.route_message(msg);
            } else {
                let lines: Vec<String> = plugins.iter().map(|(name, enabled)| {
                    let status = if *enabled { "enabled" } else { "disabled" };
                    format!("  {} [{}]", name, status)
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
            ctx.show_transfers = !ctx.show_transfers;
        }
        Command::SendFile { target, path } => {
            let tab = ctx.app.active_tab();
            match transfer_manager.queue_send(tab.protocol, target, std::path::Path::new(path)) {
                Ok(id) => {
                    let msg = ChatMessage::notice(tab.protocol, target, &format!("Transfer queued: {id}"));
                    ctx.app.route_message(msg);
                }
                Err(e) => {
                    let msg = ChatMessage::error(tab.protocol, target, &format!("Send failed: {e}"));
                    ctx.app.route_message(msg);
                }
            }
        }
        Command::Xfer { protocol, target, path } => {
            // /xfer <protocol> <username> [filepath]
            match path {
                Some(filepath) => {
                    // File path given — queue the transfer directly.
                    match transfer_manager.queue_send(*protocol, &target, std::path::Path::new(&filepath)) {
                        Ok(id) => {
                            let msg = ChatMessage::notice(*protocol, &target, &format!("Transfer queued: {id}"));
                            ctx.app.route_message(msg);
                        }
                        Err(e) => {
                            let msg = ChatMessage::error(*protocol, &target, &format!("Send failed: {e}"));
                            ctx.app.route_message(msg);
                        }
                    }
                }
                None => {
                    // No file path — open a query tab for the user and prompt.
                    ctx.app.ensure_tab(*protocol, &target, &target, false);
                    if let Some(idx) = ctx.app.find_tab(*protocol, &target) {
                        ctx.prev_tab_idx = ctx.active_tab_idx;
                        ctx.app.switch_tab(idx);
                        ctx.active_tab_idx = idx;
                        ctx.scroll_offsets.insert(idx, 0);
                    }
                    let msg = ChatMessage::notice(*protocol, &target,
                        "No file specified. Usage: /xfer <protocol> <user> <filepath>\n\
                         Example: /xfer irc alice ~/share/file.tar.gz");
                    ctx.app.route_message(msg);
                }
            }
        }
        Command::AcceptFile { transfer_id, save_path } => {
            if let Some(t) = transfer_manager.get(transfer_id) {
                transfer_manager.queue_receive(
                    transfer_id.clone(), t.protocol, &t.peer, &t.filename, t.file_size,
                    std::path::Path::new(save_path),
                );
                let msg = ChatMessage::notice(t.protocol, &t.peer,
                    &format!("Transfer accepted: {} -> {}", t.filename, save_path));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::error(ProtocolType::Irc, "Status", &format!("Transfer not found: {transfer_id}"));
                ctx.app.route_message(msg);
            }
        }
        Command::Echo { message } => {
            ctx.app.route_message(ChatMessage::notice(ProtocolType::Irc, "Status", message));
        }
        Command::Open { name } => {
            let tab = ctx.app.active_tab();
            ctx.app.ensure_tab(tab.protocol, name, name, false);
        }
        Command::Dm { target, body } => {
            // Open/ensure the query tab and switch to it.
            let tab = ctx.app.active_tab();
            let proto = tab.protocol;
            let title = target.clone();
            ctx.app.ensure_tab(proto, &target, &title, false);
            if let Some(idx) = ctx.app.find_tab(proto, &target) {
                ctx.prev_tab_idx = ctx.active_tab_idx;
                ctx.app.switch_tab(idx);
                ctx.active_tab_idx = idx;
                ctx.scroll_offsets.insert(idx, 0);
            }
            // If there's a message body, echo it locally and send to dispatcher.
            if let Some(msg_body) = body {
                let tab_target = target.as_str();
                let nickname = ctx.app.nickname.clone();
                let echo = ChatMessage::text(proto, tab_target, &nickname, &msg_body, true);
                ctx.app.route_message(echo.clone());
                ctx.app.active_tab_mut().mark_read();
                logger.log(&echo, &ctx.irc_server_hint);
                // Send to the protocol for actual delivery.
                let _ = dispatcher_cmd_tx.send(Command::Msg { target: target.clone(), body: msg_body.to_string() }).await;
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
                            let removed = ctx.app.close_or_hide_tab(i);
                            // close_or_hide_tab may have switched the active
                            // tab internally (if we hid the active server tab).
                            // Sync ctx.active_tab_idx to match app.active_tab.
                            ctx.active_tab_idx = ctx.app.active_tab_index();
                            if ctx.active_tab_idx >= ctx.app.tab_count() {
                                ctx.active_tab_idx = ctx.app.tab_count() - 1;
                            }
                            // Only send PART for channel tabs that were
                            // actually removed (not hidden server tabs).
                            if removed && is_channel {
                                let part_target = tab_name.strip_prefix("IRC:")
                                    .or_else(|| tab_name.strip_prefix("Mtx:"))
                                    .unwrap_or(tab_name);
                                let _ = dispatcher_cmd_tx.send(Command::Part { channel: Some(part_target.to_owned()) }).await;
                            }
                        }
                        break;
                    }
                }
            }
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
                            ctx.scroll_offsets.insert(i, 0);
                            bump_winlist(&mut ctx.winlist_show_time, &ctx.winlist_vis);
                            break;
                        }
                    }
                }
            } else {
                let count = ctx.app.tab_count();
                let start = (ctx.active_tab_idx + 1) % count;
                for offset in 0..count {
                    let idx = (start + offset) % count;
                    if let Some(tab) = ctx.app.tab_at(idx) {
                        if tab.unread_count() > 0 {
                            ctx.prev_tab_idx = ctx.active_tab_idx;
                            ctx.app.switch_tab(idx);
                            ctx.active_tab_idx = idx;
                            ctx.scroll_offsets.insert(idx, 0);
                            break;
                        }
                    }
                }
            }
        }
        Command::JumpBack => {
            if ctx.prev_tab_idx != ctx.active_tab_idx {
                let prev = ctx.prev_tab_idx;
                ctx.prev_tab_idx = ctx.active_tab_idx;
                ctx.app.switch_tab(prev);
                ctx.active_tab_idx = prev;
                ctx.scroll_offsets.insert(prev, 0);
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
            match config::save_config(&ctx.config) {
                Ok(()) => {
                    ctx.last_config_mtime = config_mtime();
                    let path = config::config_path();
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                        &format!("Config saved to {}", path.display()));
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
        Command::Set { name, value } => {
            ctx.var_store.set_var(name, value);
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
                            // Note: we can't await here recursively (would need BoxFuture),
                            // so just forward to the dispatcher for protocol commands and
                            // let local commands be best-effort.
                            let _ = dispatcher_cmd_tx.send(cmd).await;
                            count += 1;
                        } else if !line.starts_with('/') {
                            // Plain text — treat as a /say to current window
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
                        ctx.scroll_offsets.insert(idx, 0);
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
                            lines.push_str(&format!("{} [{}] {} {}{}{}\n",
                                marker, i, tab.id, tab.title, unread,
                                if marker == "*" { "" } else { "" }));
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
                            let removed = ctx.app.close_or_hide_tab(i);
                            ctx.active_tab_idx = ctx.app.active_tab_index();
                            if ctx.active_tab_idx >= ctx.app.tab_count() {
                                ctx.active_tab_idx = ctx.app.tab_count() - 1;
                            }
                            if removed && is_channel {
                                let part_target = tab_name.strip_prefix("IRC:")
                                    .or_else(|| tab_name.strip_prefix("Mtx:"))
                                    .unwrap_or(&tab_name);
                                let _ = dispatcher_cmd_tx.send(Command::Part { channel: Some(part_target.to_owned()) }).await;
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
            } else if ctx.app.rename_tab(&name) {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    &format!("Window renamed to '{}'", name));
                ctx.app.route_message(msg);
            } else {
                let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                    "Failed to rename window (empty name or no tabs)");
                ctx.app.route_message(msg);
            }
        }

        // ─── Phase D — Matrix UI-level commands ─────────────────────
        // Protocol-level Matrix commands (Logout, CreateRoom, Invite, Members,
        // Reply) are forwarded to the dispatcher. UI-level commands (Login,
        // Whoami, Devices, Verify, Backfill, React) are handled here.
        Command::MatrixLogin { user_id, password } => {
            // For 0.2.0, Matrix login is done at connect time via /connect matrix <homeserver>.
            // This command is for re-login with a different password.
            let body = if password.is_empty() {
                "Usage: /matrix login [user_id] <password>".to_owned()
            } else {
                let uid = user_id.as_deref().unwrap_or(&ctx.app.nickname);
                format!("Matrix login requested for {}. Use /connect matrix <homeserver> to connect with config, or edit ~/.nirc/config.toml.", uid)
            };
            let msg = ChatMessage::notice(ProtocolType::Matrix, "Status", &body);
            ctx.app.route_message(msg);
        }
        Command::MatrixWhoami => {
            // Forward to dispatcher which uses a oneshot channel to
            // query the live Matrix client and return the result via LocalEvent.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::MatrixDevices => {
            // Forward to dispatcher (same oneshot pattern as Whoami).
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::MatrixVerify { user_id: _, device_id: _ } => {
            // D-3.5: Forward to dispatcher which uses oneshot channel to
            // the Matrix client for SAS verification flow.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::MatrixVerifyConfirm | Command::MatrixVerifyCancel => {
            // D-3.5: Forward confirm/cancel to the Matrix client.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::MatrixBackfill { count } => {
            let n = count.unwrap_or(50);
            let msg = ChatMessage::notice(ProtocolType::Matrix, "Status",
                &format!("Matrix backfill of {} messages — use PgUp to scroll history (lazy loading is automatic)", n));
            ctx.app.route_message(msg);
        }
        Command::MatrixReact { event_id: _, emoji: _ } => {
            // Forward to dispatcher (protocol-level handler in matrix.rs).
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        // MatrixLogout, MatrixCreateRoom, MatrixInvite, MatrixMembers, MatrixReply
        // are forwarded to the dispatcher for protocol-level handling.
        Command::MatrixLogout | Command::MatrixCreateRoom { .. }
        | Command::MatrixInvite { .. } | Command::MatrixMembers { .. }
        | Command::MatrixReply { .. } => {
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
        }
        Command::Vault(action) => {
            let notice = match action {
                crate::core::command::VaultAction::Create { password } => {
                    match crate::engine::Vault::create(password) {
                        Ok(_) => "Vault created and locked".into(),
                        Err(e) => format!("Vault create failed: {e}"),
                    }
                }
                crate::core::command::VaultAction::Unlock { password } => {
                    match crate::engine::Vault::unlock(password) {
                        Ok(vault) => {
                            let ids: Vec<String> = vault.list_id().iter().map(|i| i.name.clone()).collect();
                            let _ = vault;
                            if ids.is_empty() { "Vault unlocked (no identities stored)".into() }
                            else { format!("Vault unlocked. Identities: {}", ids.join(", ")) }
                        }
                        Err(e) => format!("Vault unlock failed: {e}"),
                    }
                }
                crate::core::command::VaultAction::Lock => "Vault locked".into(),
                crate::core::command::VaultAction::AddIdentity { name, protocol, .. } => {
                    format!("Identity '{name}' ({}) queued for vault (unlock vault first)", protocol)
                }
                crate::core::command::VaultAction::RemoveIdentity { name } => {
                    format!("Identity '{name}' removal queued (unlock vault first)")
                }
                crate::core::command::VaultAction::ListIdentities => {
                    "Unlock vault first with /vault unlock <password>".into()
                }
            };
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &notice);
            ctx.app.route_message(msg);
        }
        Command::Quit { .. } => {}
        // ── Media commands (0.10.1) ───────────────────────────────────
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
        // /image <url> — attempt inline rendering. If the terminal doesn't
        // support an inline-image protocol, fall back to /url behaviour.
        Command::Image { target } => {
            let url = target.trim().to_string();
            if url.is_empty() {
                let msg = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    "Usage: /image <url> — attempts to render the image inline in the TUI",
                );
                ctx.app.route_message(msg);
                return;
            }
            let protocol = crate::tui::media::detect_image_protocol();
            let kind = crate::tui::media::classify_url(&url);
            if kind != crate::tui::media::MediaKind::Image {
                let warn = ChatMessage::notice(
                    ProtocolType::Irc, "Status",
                    &format!("Note: {url} doesn't look like an image; trying OS handler instead"),
                );
                ctx.app.route_message(warn);
                // Fall through to external open below.
                let _ = crate::tui::media::open_external(&url);
                return;
            }
            let result = crate::tui::media::try_render_inline_image(&url, protocol);
            match result {
                crate::tui::media::ImageRenderResult::Rendered => {
                    let msg = ChatMessage::notice(
                        ProtocolType::Irc, "Status",
                        &format!("Rendered image inline: {url}"),
                    );
                    ctx.app.route_message(msg);
                }
                crate::tui::media::ImageRenderResult::Unsupported => {
                    // Inline not supported — fall back to opening externally.
                    let msg = ChatMessage::notice(
                        ProtocolType::Irc, "Status",
                        &format!(
                            "Inline image rendering not supported in this terminal ({:?}); opening externally",
                            protocol,
                        ),
                    );
                    ctx.app.route_message(msg);
                    let _ = crate::tui::media::open_external(&url);
                }
                crate::tui::media::ImageRenderResult::FetchFailed(reason) => {
                    let msg = ChatMessage::error(
                        ProtocolType::Irc, "Status",
                        &format!("Image fetch failed: {reason}"),
                    );
                    ctx.app.route_message(msg);
                }
                crate::tui::media::ImageRenderResult::TooLarge => {
                    let msg = ChatMessage::notice(
                        ProtocolType::Irc, "Status",
                        &format!("Image too large to render inline; opening externally: {url}"),
                    );
                    ctx.app.route_message(msg);
                    let _ = crate::tui::media::open_external(&url);
                }
            }
        }
        // Handle /nick locally to update the UI nickname immediately
        // (status bars read ctx.app.nickname), then forward to the dispatcher
        // for the actual IRC NICK command.
        Command::Nick { new_nick } => {
            let old_nick = ctx.app.nickname.clone();
            ctx.app.nickname = new_nick.clone();
            let msg = ChatMessage::notice(ProtocolType::Irc, "Status",
                &format!("Nick changed: {old_nick} -> {new_nick}"));
            ctx.app.route_message(msg);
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
        Command::Me { body } => {
            let (tab_protocol, tab_id, nickname) = {
                let tab = ctx.app.active_tab();
                (tab.protocol, tab.id.clone(), ctx.app.nickname.clone())
            };
            let tab_target = tab_id.split_once(':').map(|(_, t)| t).unwrap_or(&tab_id);
            // Release scroll lock + bump activity, same as SendMessage path.
            ctx.scroll_offsets.insert(ctx.active_tab_idx, 0);
            ctx.app.active_tab_mut().note_user_activity();
            let echo = ChatMessage::action(tab_protocol, tab_target, &nickname, body, true);
            ctx.app.route_message(echo.clone());
            ctx.app.active_tab_mut().mark_read();
            logger.log(&echo, &ctx.irc_server_hint);
            // Forward to dispatcher for the actual protocol send.
            let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            plugin_manager.dispatch_hook(&HookEvent::PostCommand("me"));
        }
        // Local echo for /notice. Same reasoning as /me — some servers don't
        // echo our own NOTICEs, so we mirror locally to guarantee the user
        // sees their own notice text appear in the target tab.
        Command::Notice { target, message } => {
            let nickname = ctx.app.nickname.clone();
            let tab_protocol = ctx.app.active_tab().protocol;
            // NOTICE target may be a channel or a nick. Route the echo to
            // the tab matching the target (creating it if needed) so the
            // user sees their notice in the right context.
            let echo = ChatMessage::notice(tab_protocol, target, &format!("-{nickname}- {message}"));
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
                Command::Disconnect { .. } => "disconnect",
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
                Command::Raw { .. } | Command::Quote { .. } => "raw",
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
            if plugin_manager.is_plugin_command(cmd_name) {
                if let Some(response) = plugin_manager.handle_command(cmd_name, &[]) {
                    let msg = ChatMessage::notice(ProtocolType::Irc, "Status", &response);
                    ctx.app.route_message(msg);
                }
            } else {
                let _ = dispatcher_cmd_tx.send(cmd.clone()).await;
            }
            plugin_manager.dispatch_hook(&HookEvent::PostCommand(cmd_name));
        }
    }
}

/// Set the terminal window title via OSC 0 escape sequence.
fn set_terminal_title(title: &str) {
    // OSC 0: Set window title — works in xterm, tmux, most modern terminals.
    print!("\x1b]0;{}\x07", title);
    let _ = std::io::stdout().flush();
}

/// Compute the terminal title string from the current app state.
fn compute_terminal_title(ctx: &AppContext) -> String {
    if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
        let source = tab.id.split_once(':').map(|(_, s)| s).unwrap_or(&tab.id);
        let unread = tab.unread_count();
        let proto_label = tab.protocol.label();
        if tab.is_server {
            if ctx.connected_protocols.is_empty() {
                return "nirc - offline".into();
            }
            return format!("nirc - {} [{}]", proto_label, source);
        }
        let unread_str = if unread > 0 { format!(" ({} unread)", unread) } else { String::new() };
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
/// Returns the first non-loopback IPv4 address, or "127.0.0.1" as fallback.
fn local_ip_str() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| s.connect("8.8.8.8:80").ok().map(|_| s))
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

/// Determine which (protocol, source) pair global notices should be routed to.
///
/// If the user is currently on a per-network server tab (e.g. "IRC:libera"),
/// route the notice there. Otherwise, if any server tab exists, route to the
/// first one. If no server tab exists at all (e.g. pre-connect), fall back to
/// the global "Status" console.
///
/// This collapses what used to be ~50 hardcoded `ProtocolType::Irc, "Status"`
/// notice call sites into a single helper that follows the user's context.
fn status_target(ctx: &AppContext) -> (ProtocolType, String) {
    // Prefer the active tab if it's a server tab.
    if let Some(tab) = ctx.app.tab_at(ctx.active_tab_idx) {
        if tab.is_server {
            let source = tab.id.split_once(':').map(|(_, s)| s).unwrap_or(&tab.id);
            return (tab.protocol, source.to_owned());
        }
    }
    // Fallback: first server tab that isn't the global Status console.
    for i in 0..ctx.app.tab_count() {
        if let Some(tab) = ctx.app.tab_at(i) {
            if tab.is_server && tab.id != "IRC:Status" {
                let source = tab.id.split_once(':').map(|(_, s)| s).unwrap_or(&tab.id);
                return (tab.protocol, source.to_owned());
            }
        }
    }
    // Final fallback: the global Status console.
    (ProtocolType::Irc, "Status".to_owned())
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
    ctx.config = new_config;
    ctx.palette = NaimPalette::from_theme(&config::resolve_theme(
        &ctx.config.appearance.theme,
        &ctx.config.appearance.custom_colors,
    ));
    ctx.theme = Theme::from_palette(&ctx.palette);
}