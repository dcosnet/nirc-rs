//! Configuration file + theme system.
//!
//! Loads/saves configuration from `$XDG_CONFIG_HOME/nirc/config.toml`
//! (`~/.config/nirc/config.toml`).
//! Supports per-protocol server presets, theme definitions, and notification settings.
//! defaults to sensible defaults if no config file exists.
//!
//! ## Matrix server entries
//!
//! Matrix servers are configured as `[[servers]]` entries with `protocol = "matrix"`.
//! The `address` field is the homeserver URL (e.g. `https://matrix.org`).
//! Matrix-specific settings go in `[servers.extra]`:
//!
//! ```toml
//! [[servers]]
//! name = "matrix"
//! protocol = "matrix"
//! address = "https://matrix.org"
//! auto_join = ["#nirc:matrix.org"]
//!
//! [servers.extra]
//! user_id = "@alice:matrix.org"          # required
//! password = "hunter2"                    # for password login
//! device_id = "NIRC-DEVICE-1"            # optional
//! device_name = "nirc-rs"                # optional, defaults to "nirc-rs"
//! access_token = "syt_abc..."            # optional, for resume without password
//! sso = "true"                            # optional: log in in the browser instead
//! e2ee_passphrase = "vault-passphrase"   # optional, defaults to "nirc-rs-default-passphrase"
//! ```
//!
//! Matrix-specific connection parameters are pulled from the `extra` map at
//! connect time by [`matrix_config_from_entry`].
//!
//! Entries whose `protocol` this build does not know are skipped at load
//! time, not treated as errors.

use crate::core::protocol::ProtocolType;
use crate::tui::foundation::Theme;
use anyhow::Context;
use ratatui::prelude::Color;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tracing::{debug, info, warn};

/// Top-level nirc-rs configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NaimConfig {
    /// Global settings.
    #[serde(default)]
    pub global: GlobalConfig,
    /// Per-protocol server connection presets.
    #[serde(default)]
    pub servers: Vec<ServerEntry>,
    /// TUI appearance.
    #[serde(default)]
    pub appearance: AppearanceConfig,
    /// Notification settings.
    #[serde(default)]
    pub notifications: NotifyConfigEntry,
    /// File transfer settings.
    #[serde(default)]
    pub transfers: TransferConfig,
    /// System security watcher (fail2ban, sshd, portsentry, nftables).
    #[serde(default)]
    pub security: SecurityConfig,
    /// Custom keybindings (key name → command).
    #[serde(default)]
    pub keybindings: HashMap<String, String>,
}

/// Configuration for the system-security watcher.
///
/// When enabled, nirc tails the configured log files and emits
/// `MessageKind::Alert` messages for security-relevant events:
/// fail2ban bans, sshd failed/successful logins, portsentry port-scan
/// alerts, and nftables/iptables firewall drops.
///
/// All alerts are routed to a dedicated "VPS" tab (and also surfaced in
/// the active tab via the standard Alert routing) so the user gets
/// passive defensive awareness without leaving their IRC client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Master switch. When false, no watchers are spawned.
    #[serde(default)]
    pub enabled: bool,
    /// Path to fail2ban.log (typically `/var/log/fail2ban.log`).
    /// Empty string = don't watch this source.
    #[serde(default)]
    pub fail2ban_log: String,
    /// Path to the auth log (typically `/var/log/auth.log` on Debian/Ubuntu,
    /// `/var/log/secure` on RHEL/CentOS). Empty = don't watch.
    #[serde(default)]
    pub auth_log: String,
    /// Path to syslog (typically `/var/log/syslog` or `/var/log/messages`).
    /// Used for portsentry and nftables/kernel firewall drops.
    /// Empty = don't watch.
    #[serde(default)]
    pub syslog_log: String,
    /// Path to Caddy's access/error log. Caddy typically logs to journald
    /// or a JSON access log file. Set this to the JSON log path if you
    /// configured `log` with a file writer in your Caddyfile.
    /// Empty = don't watch.
    #[serde(default)]
    pub caddy_log: String,
    /// Path to a Gitea-format git server log (Gitea and the servers that
    /// share its log format), typically `/var/lib/gitea/log/gitea.log`.
    /// Empty = don't watch.
    #[serde(default)]
    pub git_server_log: String,
    /// Path to nginx access/error log. Typically
    /// `/var/log/nginx/error.log` for errors and
    /// `/var/log/nginx/access.log` for access logs. We watch the error
    /// log for 5xx, SSL, and rate-limit events. Empty = don't watch.
    #[serde(default)]
    pub nginx_log: String,
    /// Path to Apache error log. Typically `/var/log/apache2/error.log`
    /// or `/var/log/httpd/error_log`. We watch for 5xx, SSL, and
    /// mod_security events. Empty = don't watch.
    #[serde(default)]
    pub apache_log: String,
    /// Path to Varnish log. Varnish logs to syslog by default; set this
    /// to a `varnishlog` output file if you've configured one. We watch
    /// for backend-health transitions and 5xx responses. Empty = don't watch.
    #[serde(default)]
    pub varnish_log: String,
    /// Path to MariaDB/MySQL error log. Typically
    /// `/var/log/mysql/error.log` or `/var/lib/mysql/<host>.err`.
    /// We watch for connection errors, crashed tables, and OOM events.
    /// Empty = don't watch.
    #[serde(default)]
    pub mariadb_log: String,
    /// Path to PostgreSQL log. Typically `/var/log/postgresql/postgresql-*.log`
    /// or `/var/lib/pgsql/data/log/postgresql-*.log`. We watch for FATAL,
    /// PANIC, and connection-limit events. Empty = don't watch.
    #[serde(default)]
    pub postgres_log: String,
    /// Path to Node.js application log. Node apps log to whatever path
    /// the app configures (PM2 uses `~/.pm2/logs/app-out.log`). We watch
    /// for uncaught exceptions, EADDRINUSE, and OOM events.
    /// Empty = don't watch.
    #[serde(default)]
    pub nodejs_log: String,
    /// Path to Laravel log. Typically `storage/logs/laravel.log` inside
    /// the Laravel project root, or `/var/www/<app>/storage/logs/laravel.log`.
    /// We watch for production errors and queue job failures.
    /// Empty = don't watch.
    #[serde(default)]
    pub laravel_log: String,
    /// Path to Bagisto log. Bagito (Laravel ecommerce) logs to
    /// `storage/logs/laravel.log` by default, but may have separate
    /// `bagisto.log` for ecommerce-specific events. We watch for
    /// exceptions, cart/order failures, and payment errors.
    /// Empty = don't watch.
    #[serde(default)]
    pub bagisto_log: String,
    /// Minimum severity to alert on: "info", "warning", or "critical".
    /// "info" = everything (including successful logins).
    /// "warning" = failed logins, port scans (default).
    /// "critical" = only bans and firewall drops.
    #[serde(default = "default_security_level")]
    pub min_level: String,
    /// Polling interval in seconds. 5s is a good balance between
    /// responsiveness and CPU cost. Log files are tailed by checking
    /// file size and reading new bytes — no inotify dependency.
    #[serde(default = "default_security_poll_interval")]
    pub poll_interval_secs: u64,
}

fn default_security_level() -> String { "warning".into() }
fn default_security_poll_interval() -> u64 { 5 }

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fail2ban_log: String::new(),
            auth_log: String::new(),
            syslog_log: String::new(),
            caddy_log: String::new(),
            git_server_log: String::new(),
            nginx_log: String::new(),
            apache_log: String::new(),
            varnish_log: String::new(),
            mariadb_log: String::new(),
            postgres_log: String::new(),
            nodejs_log: String::new(),
            laravel_log: String::new(),
            bagisto_log: String::new(),
            min_level: default_security_level(),
            poll_interval_secs: default_security_poll_interval(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalConfig {
    /// Default nickname.
    #[serde(default = "default_nick")]
    pub nickname: String,
    /// Default real name.
    #[serde(default = "default_realname")]
    pub realname: String,
    /// Log level for tracing.
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Auto-connect to servers on startup.
    #[serde(default)]
    pub auto_connect: Vec<String>,
    /// SOCKS5 proxy for IRC connections, such as "127.0.0.1:9050" for Tor.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub irc_proxy: String,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self { nickname: default_nick(), realname: default_realname(), log_level: default_log_level(), auto_connect: Vec::new(), irc_proxy: String::new() }
    }
}

fn default_nick() -> String { "nirc".into() }
fn default_realname() -> String { "nirc-rs user".into() }
fn default_log_level() -> String { "warn".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerEntry {
    /// Human-readable label.
    pub name: String,
    /// Protocol type.
    pub protocol: ProtocolType,
    /// Server address (host:port or URL).
    pub address: String,
    /// Nickname override (None = use global default).
    pub nickname: Option<String>,
    /// Password.
    pub password: Option<String>,
    /// Auto-join channels/listen address.
    #[serde(default)]
    pub auto_join: Vec<String>,
    /// TLS enabled.
    #[serde(default)]
    pub tls: bool,
    /// If true (default), automatically reconnect on disconnect with
    /// exponential backoff. Per-protocol override of the global default.
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    /// IRC: SOCKS5 proxy for this server, instead of `irc_proxy`; "none"
    /// for a direct connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// IRC: messages of server or bouncer history to load per window
    /// (default 100, 0 for none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<usize>,
    /// Extra protocol-specific fields.
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceConfig {
    /// Theme name (built-in: "default", "solarized", "gruvbox", "dracula").
    #[serde(default = "default_theme_name")]
    pub theme: String,
    /// Custom theme overrides.
    #[serde(default)]
    pub custom_colors: HashMap<String, String>,
    /// Show timestamps in chat.
    #[serde(default = "default_true")]
    pub show_timestamps: bool,
    /// 24-hour clock.
    #[serde(default = "default_true")]
    pub clock_24h: bool,
    /// Maximum scrollback messages per tab.
    #[serde(default = "default_scrollback")]
    pub max_scrollback: usize,
    /// Mouse wheel and clicks. Off leaves the mouse to the terminal.
    #[serde(default = "default_true")]
    pub mouse: bool,
    /// "24bit", "256", or "auto" for what the terminal says it can do.
    #[serde(default = "default_colors")]
    pub colors: String,
    /// IRC colours 0-15 as in mIRC: "on", "off" for the terminal's own 16,
    /// or "auto" for drawings only.
    #[serde(default = "default_colors")]
    pub mirc_colors: String,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self { theme: default_theme_name(), custom_colors: HashMap::new(), show_timestamps: true, clock_24h: true, max_scrollback: default_scrollback(), mouse: true, colors: default_colors(), mirc_colors: default_colors() }
    }
}

fn default_theme_name() -> String { "default".into() }
fn default_colors() -> String { "auto".into() }
fn default_true() -> bool { true }
fn default_scrollback() -> usize { 5000 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyConfigEntry {
    #[serde(default = "default_true")]
    pub desktop_enabled: bool,
    #[serde(default = "default_true")]
    pub bell_enabled: bool,
    #[serde(default = "default_debounce")]
    pub debounce_ms: u64,
    #[serde(default)]
    pub extra_highlight_words: Vec<String>,
}

impl Default for NotifyConfigEntry {
    fn default() -> Self { Self { desktop_enabled: true, bell_enabled: true, debounce_ms: default_debounce(), extra_highlight_words: Vec::new() } }
}

fn default_debounce() -> u64 { 2000 }

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransferConfig {
    /// Folder for received files (IRC DCC and ADC downloads); `~` is
    /// expanded. Empty means the desktop Downloads folder, else home.
    #[serde(default)]
    pub download_dir: String,
    /// IRC nicks whose DCC offers are accepted without `/acceptfile`.
    #[serde(default)]
    pub auto_accept_from: Vec<String>,
}

impl TransferConfig {
    /// The folder received files go to.
    pub fn download_path(&self) -> PathBuf {
        let dir = self.download_dir.trim();
        let home = dirs::home_dir();
        match (dir, dir.strip_prefix('~'), &home) {
            ("", _, _) => dirs::download_dir().or(home).unwrap_or_else(|| PathBuf::from(".")),
            (_, Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
            _ => PathBuf::from(dir),
        }
    }

    /// Whether DCC offers from `nick` are accepted automatically.
    pub fn auto_accepts(&self, nick: &str) -> bool {
        self.auto_accept_from.iter().any(|n| n.eq_ignore_ascii_case(nick))
    }
}

// ─── Config loading/saving ───────────────────────────────────────────────────

fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("nirc")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Return the modification time of the config file, if it exists.
pub fn config_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(config_path()).ok()?.modified().ok()
}

/// Load configuration from disk, defaulting to defaults.
///
/// This is the "auto-load" path used at startup: if a config file is
/// present at the default location ([`config_path`]), it is parsed and
/// returned. On any error (missing file, parse error, IO error) sensible
/// defaults are returned and a warning is logged.
pub fn load_config() -> NaimConfig {
    load_config_from(&config_path())
}

/// Load configuration from an explicit path, defaulting to defaults.
///
/// Used by the `/load` slash command and by [`load_config`]. Returns the
/// parsed config on success, or `NaimConfig::default()` with a warning
/// log on any error. The path is reported back to the caller via the
/// returned tuple's second element for user-facing messages.
///
/// # Returns
/// `(config, source_path_for_display, was_loaded_from_file)`
pub fn load_config_from(path: &std::path::Path) -> NaimConfig {
    if !path.exists() {
        info!("No config file found at {}, using defaults", path.display());
        return NaimConfig::default();
    }
    match std::fs::read_to_string(path) {
        Ok(content) => match toml::from_str(&content) {
            Ok(config) => {
                info!("Loaded config from {}", path.display());
                config
            }
            Err(e) => {
                warn!(%e, path = %path.display(), "Config parse error, using defaults");
                NaimConfig::default()
            }
        },
        Err(e) => {
            warn!(%e, path = %path.display(), "Config read error, using defaults");
            NaimConfig::default()
        }
    }
}

/// Try to load configuration from an explicit path, returning an error
/// result on failure instead of silently falling back to defaults.
///
/// Used by the `/load` command so that the user gets clear feedback when
/// their config file is missing or malformed. The caller is responsible
/// for displaying the error to the user.
pub fn try_load_config_from(path: &std::path::Path) -> anyhow::Result<NaimConfig> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file: {}", path.display()))?;
    let config: NaimConfig = toml::from_str(&content)
        .with_context(|| format!("failed to parse config file: {}", path.display()))?;
    Ok(config)
}

/// Save configuration to disk.
///
/// Uses a hard-link + rename strategy for atomicity:
/// 1. Write the new config to a temp file in the same directory.
/// 2. Create a hard link from the temp file to the target path.
///    On POSIX filesystems, `hard_link` is atomic when src and dst are
///    on the same filesystem — the target inode either has the old or
///    new content, never a partial write.
/// 3. Remove the temp file (the hard link keeps the data alive).
///
/// defaults to the simpler tmp-rename approach if `hard_link` fails
/// (e.g. cross-filesystem, permissions). The tmp-rename is still safe
/// on most platforms — `rename(2)` is atomic on POSIX for same-dir renames.
pub fn save_config(config: &NaimConfig) -> anyhow::Result<()> {
    let path = config_path();
    std::fs::create_dir_all(config_dir())?;
    let content = toml::to_string_pretty(config)?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &content)?;

    // Try the atomic hard-link approach first.
    if path.exists() {
        match std::fs::hard_link(&tmp, &path) {
            Ok(()) => {
                // Hard link created atomically. Remove the temp file.
                let _ = std::fs::remove_file(&tmp);
                info!("Config saved to {} (atomic hard-link)", path.display());
                return Ok(());
            }
            Err(e) => {
                debug!(%e, "hard_link failed, defaulting to rename");
            }
        }
    }

    // Fallback: rename (also atomic on POSIX for same-directory).
    std::fs::rename(&tmp, &path)?;
    info!("Config saved to {}", path.display());
    Ok(())
}

// ─── Built-in themes ─────────────────────────────────────────────────────────

/// Resolve a theme name to a `Theme` struct.
pub fn resolve_theme(name: &str, custom_overrides: &HashMap<String, String>) -> Theme {
    let mut theme = match name {
        "solarized" => Theme {
            bg: Color::Rgb(0x00, 0x2B, 0x36), fg: Color::Rgb(0x83, 0x94, 0x96),
            accent: Color::Rgb(0x26, 0x8B, 0xD2), dim_fg: Color::Rgb(0x58, 0x6E, 0x75),
            error_fg: Color::Rgb(0xDC, 0x32, 0x2F), highlight_bg: Color::Rgb(0x07, 0x36, 0x42),
            tab_active_fg: Color::Rgb(0xFD, 0xF6, 0xE3), tab_active_bg: Color::Rgb(0x58, 0x6E, 0x75),
            tab_inactive_fg: Color::Rgb(0x58, 0x6E, 0x75), input_bg: Color::Rgb(0x00, 0x2B, 0x36),
            input_border: Color::Rgb(0x26, 0x8B, 0xD2), status_bg: Color::Rgb(0x07, 0x36, 0x42),
            status_fg: Color::Rgb(0x93, 0xA1, 0xA1), notice_fg: Color::Rgb(0xB5, 0x89, 0x00),
            own_msg_fg: Color::Rgb(0x85, 0x99, 0x00), action_fg: Color::Rgb(0xD3, 0x36, 0x82),
        },
        "gruvbox" => Theme {
            bg: Color::Rgb(0x28, 0x28, 0x28), fg: Color::Rgb(0xEB, 0xDB, 0xB2),
            accent: Color::Rgb(0x83, 0xA5, 0x98), dim_fg: Color::Rgb(0x6C, 0x6C, 0x6C),
            error_fg: Color::Rgb(0xFB, 0x49, 0x34), highlight_bg: Color::Rgb(0x3C, 0x38, 0x36),
            tab_active_fg: Color::Rgb(0xEB, 0xDB, 0xB2), tab_active_bg: Color::Rgb(0x50, 0x49, 0x45),
            tab_inactive_fg: Color::Rgb(0x66, 0x5C, 0x54), input_bg: Color::Rgb(0x1D, 0x20, 0x21),
            input_border: Color::Rgb(0x83, 0xA5, 0x98), status_bg: Color::Rgb(0x3C, 0x38, 0x36),
            status_fg: Color::Rgb(0xEB, 0xDB, 0xB2), notice_fg: Color::Rgb(0xFA, 0xBD, 0x2F),
            own_msg_fg: Color::Rgb(0xB8, 0xBB, 0x26), action_fg: Color::Rgb(0xD3, 0x86, 0x9B),
        },
        "dracula" => Theme {
            bg: Color::Rgb(0x28, 0x2A, 0x36), fg: Color::Rgb(0xF8, 0xF8, 0xF2),
            accent: Color::Rgb(0x6C, 0x70, 0x86), dim_fg: Color::Rgb(0x62, 0x72, 0xA4),
            error_fg: Color::Rgb(0xFF, 0x55, 0x55), highlight_bg: Color::Rgb(0x44, 0x47, 0x5A),
            tab_active_fg: Color::Rgb(0xFF, 0x79, 0xC6), tab_active_bg: Color::Rgb(0x44, 0x47, 0x5A),
            tab_inactive_fg: Color::Rgb(0x62, 0x72, 0xA4), input_bg: Color::Rgb(0x1E, 0x1F, 0x29),
            input_border: Color::Rgb(0xBD, 0x93, 0xF9), status_bg: Color::Rgb(0x44, 0x47, 0x5A),
            status_fg: Color::Rgb(0xF8, 0xF8, 0xF2), notice_fg: Color::Rgb(0xF1, 0xFA, 0x8C),
            own_msg_fg: Color::Rgb(0x50, 0xFA, 0x7B), action_fg: Color::Rgb(0xFF, 0x79, 0xC6),
        },
        _ => Theme::default(), // "default" or unknown
    };

    // Apply custom color overrides.
    for (key, value) in custom_overrides {
        if let Ok(color) = parse_color(value) {
            if key == "bg" { theme.bg = color; }
            else if key == "fg" { theme.fg = color; }
            else if key == "accent" { theme.accent = color; }
            else if key == "error_fg" { theme.error_fg = color; }
            else if key == "notice_fg" { theme.notice_fg = color; }
            else if key == "own_msg_fg" { theme.own_msg_fg = color; }
            else if key == "action_fg" { theme.action_fg = color; }
            else if key == "tab_active_bg" { theme.tab_active_bg = color; }
            else if key == "status_bg" { theme.status_bg = color; }
            else { debug!("Unknown theme key: {key}"); }
        }
    }

    theme
}

/// Parse a color string: hex "#RRGGBB", "rgb(r,g,b)", or named color.
fn parse_color(s: &str) -> anyhow::Result<Color> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.is_ascii() {
            let r = u8::from_str_radix(&hex[0..2], 16)?;
            let g = u8::from_str_radix(&hex[2..4], 16)?;
            let b = u8::from_str_radix(&hex[4..6], 16)?;
            return Ok(Color::Rgb(r, g, b));
        }
    }
    if let Some(rest) = s.strip_prefix("rgb(").and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<&str> = rest.split(',').collect();
        if parts.len() == 3 {
            let r = parts[0].trim().parse::<u8>()?;
            let g = parts[1].trim().parse::<u8>()?;
            let b = parts[2].trim().parse::<u8>()?;
            return Ok(Color::Rgb(r, g, b));
        }
    }
    // Named terminal colors.
    match s.to_lowercase().as_str() {
        "black" => Ok(Color::Black), "red" => Ok(Color::Red), "green" => Ok(Color::Green),
        "yellow" => Ok(Color::Yellow), "blue" => Ok(Color::Blue), "magenta" => Ok(Color::Magenta),
        "cyan" => Ok(Color::Cyan), "white" => Ok(Color::White),
        "darkgray" | "darkgrey" => Ok(Color::DarkGray), "gray" | "grey" => Ok(Color::Gray),
        "lightred" => Ok(Color::LightRed), "lightgreen" => Ok(Color::LightGreen),
        "lightyellow" => Ok(Color::LightYellow), "lightblue" => Ok(Color::LightBlue),
        "lightmagenta" => Ok(Color::LightMagenta), "lightcyan" => Ok(Color::LightCyan),
        "lightgray" | "lightgrey" => Ok(Color::Indexed(252)),
        "reset" => Ok(Color::Reset),
        _ => anyhow::bail!("unknown color: {s}"),
    }
}

// ─── Matrix helpers ─────────────────────────────────────────────────────────

/// Helper to extract Matrix connection parameters from a `ServerEntry`'s `extra` map.
/// Used by the dispatcher to construct `MatrixConfig`.
///
/// Required keys (in `extra`): `user_id`. Recommended: `password`. Optional:
/// `device_id`, `device_name` (defaults to "nirc-rs"), `access_token`, `sso`,
/// `e2ee_passphrase`. Missing `user_id` is synthesized from the nickname and
/// the host portion of `address` (e.g. `@nirc:matrix.org`).
#[cfg(feature = "matrix")]
pub fn matrix_config_from_entry(
    entry: &ServerEntry,
    nickname: &str,
    msg_tx: &tokio::sync::mpsc::Sender<crate::core::message::ChatMessage>,
) -> crate::protocols::matrix::MatrixConfig {
    use crate::protocols::matrix::MatrixConfig;

    let user_id = entry
        .extra
        .get("user_id")
        .cloned()
        .unwrap_or_else(|| {
            format!(
                "@{}:{}",
                nickname,
                entry
                    .address
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
            )
        });
    let password = entry.extra.get("password").cloned().unwrap_or_default();
    let device_id = entry.extra.get("device_id").cloned();
    let device_name = entry
        .extra
        .get("device_name")
        .cloned()
        .or_else(|| Some("nirc-rs".to_owned()));
    let access_token = entry.extra.get("access_token").cloned();
    let sso = entry
        .extra
        .get("sso")
        .map(|s| s == "true" || s == "1")
        .unwrap_or(false);
    let e2ee_passphrase = entry.extra.get("e2ee_passphrase").cloned();
    let data_dir = dirs::data_dir().map(|d| d.join("nirc").join("matrix"));

    MatrixConfig {
        homeserver: entry.address.clone(),
        user_id,
        password,
        device_id,
        device_name,
        tx: msg_tx.clone(),
        access_token,
        sso,
        e2ee_passphrase,
        data_dir,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn transfer_folder_and_auto_accept() {
        let mut t = TransferConfig::default();
        assert!(!t.download_path().as_os_str().is_empty());
        t.download_dir = "/srv/in".into();
        assert_eq!(t.download_path(), PathBuf::from("/srv/in"));
        if let Some(home) = dirs::home_dir() {
            t.download_dir = "~/in".into();
            assert_eq!(t.download_path(), home.join("in"));
        }
        t.auto_accept_from = vec!["Alice".into()];
        assert!(t.auto_accepts("alice") && !t.auto_accepts("bob"));
    }
    use super::*;

    #[test]
    fn a_proxy_is_read_wherever_it_is_written() {
        let c: NaimConfig = toml::from_str("[global]\nirc_proxy = \"127.0.0.1:9050\"\n[[servers]]\nname = \"a\"\nprotocol = \"irc\"\naddress = \"a:1\"\nproxy = \"none\"\nhistory = 0\n").unwrap();
        assert_eq!(c.global.irc_proxy, "127.0.0.1:9050");
        assert_eq!((c.servers[0].proxy.as_deref(), c.servers[0].history), (Some("none"), Some(0)));
    }

    #[test]
    fn default_config_roundtrip() {
        let config = NaimConfig::default();
        let toml_str = toml::to_string(&config).unwrap();
        let parsed: NaimConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.global.nickname, "nirc");
        assert_eq!(parsed.appearance.theme, "default");
    }

    #[test]
    fn load_config_from_missing_path_returns_defaults() {
        let tmp = std::env::temp_dir().join("nirc_test_does_not_exist.toml");
        let _ = std::fs::remove_file(&tmp);
        let config = load_config_from(&tmp);
        assert_eq!(config.global.nickname, "nirc");
        assert_eq!(config.appearance.theme, "default");
    }

    #[test]
    fn load_config_from_valid_path() {
        let tmp = std::env::temp_dir().join(format!("nirc_test_valid_{}.toml", std::process::id()));
        // Note: ProtocolType uses serde's default derive-Deserialize, which
        // expects the exact variant name (e.g. "Irc", not "irc"). The
        // Lowercase is the documented form; "Irc" is what older versions saved.
        let toml_str = r#"
[global]
nickname = "testuser"
realname = "Test User"

[[servers]]
name = "libera"
protocol = "irc"
address = "irc.libera.chat:6697"
tls = true

[[servers]]
name = "old"
protocol = "Irc"
address = "irc.example.org:6697"
"#;
        std::fs::write(&tmp, toml_str).unwrap();
        let config = load_config_from(&tmp);
        assert_eq!(config.global.nickname, "testuser");
        assert_eq!(config.servers.len(), 2);
        assert!(config.servers.iter().all(|s| s.protocol == ProtocolType::Irc));
        assert_eq!(config.servers[0].name, "libera");
        assert!(config.servers[0].tls);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn load_config_from_malformed_returns_defaults() {
        let tmp = std::env::temp_dir().join(format!("nirc_test_malformed_{}.toml", std::process::id()));
        std::fs::write(&tmp, "this is not = valid = toml = at all [").unwrap();
        let config = load_config_from(&tmp);
        // Falls back to defaults on parse error.
        assert_eq!(config.global.nickname, "nirc");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn try_load_config_from_missing_path_errors() {
        let tmp = std::env::temp_dir().join("nirc_test_try_does_not_exist.toml");
        let _ = std::fs::remove_file(&tmp);
        let result = try_load_config_from(&tmp);
        assert!(result.is_err());
    }

    #[test]
    fn try_load_config_from_valid_path_ok() {
        let tmp = std::env::temp_dir().join(format!("nirc_test_try_ok_{}.toml", std::process::id()));
        std::fs::write(&tmp, "[global]\nnickname = \"alice\"\n").unwrap();
        let config = try_load_config_from(&tmp).unwrap();
        assert_eq!(config.global.nickname, "alice");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn resolve_default_theme() {
        let theme = resolve_theme("default", &HashMap::new());
        assert_eq!(theme.accent, Color::Cyan);
    }

    #[test]
    fn resolve_dracula_theme() {
        let theme = resolve_theme("dracula", &HashMap::new());
        assert_eq!(theme.bg, Color::Rgb(0x28, 0x2A, 0x36));
    }

    #[test]
    fn custom_color_override() {
        let mut overrides = HashMap::new();
        overrides.insert("accent".into(), "#FF00FF".into());
        let theme = resolve_theme("default", &overrides);
        assert_eq!(theme.accent, Color::Rgb(0xFF, 0x00, 0xFF));
    }

    #[test]
    fn parse_color_hex() {
        assert!(parse_color("#DEADBEEF").is_err());
        assert_eq!(parse_color("#FF0000").unwrap(), Color::Rgb(0xFF, 0x00, 0x00));
    }

    #[test]
    fn parse_color_rgb() {
        assert_eq!(parse_color("rgb(128,64,255)").unwrap(), Color::Rgb(128, 64, 255));
    }

    #[test]
    fn parse_color_named() {
        assert_eq!(parse_color("red").unwrap(), Color::Red);
    }

    #[test]
    fn parse_color_lightgray() {
        assert_eq!(parse_color("lightgray").unwrap(), Color::Indexed(252));
        assert_eq!(parse_color("lightgrey").unwrap(), Color::Indexed(252));
        assert_ne!(parse_color("lightgray").unwrap(), Color::Gray);
    }

    #[test]
    fn parse_color_gray_vs_lightgray() {
        assert_eq!(parse_color("gray").unwrap(), Color::Gray);
        assert_eq!(parse_color("grey").unwrap(), Color::Gray);
        assert_eq!(parse_color("darkgray").unwrap(), Color::DarkGray);
    }
}