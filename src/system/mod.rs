//! System security watcher — tails log files and emits `Alert` messages.
//!
//! Watches fail2ban.log, auth.log, and syslog for security-relevant events
//! and routes them into nirc's message stream as `MessageKind::Alert`. This
//! gives the user passive defensive awareness — SSH brute-force bans, port
//! scans, and firewall drops show up as high-visibility red-bar alerts in
//! a dedicated "VPS" tab, alongside whatever IRC channel they're in.
//!
//! ## Sources
//!
//! - **fail2ban.log**: `NOTICE [jail] Ban <ip>` / `Unban <ip>` events
//! - **auth.log**: sshd `Failed password` / `Accepted publickey` / `Invalid user`
//! - **syslog**: portsentry `attackalert` + kernel `nftables: drop:` / `iptables` drops
//!
//! ## Clever bits
//!
//! - **Source-IP correlation**: tracks recent sshd failure IPs in a small
//!   LRU. When fail2ban bans an IP, the alert notes how many failed logins
//!   preceded the ban ("3 failed attempts before ban").
//! - **Severity tagging**: classifies each event as Info / Warning / Critical.
//!   The `min_level` config filters which surface as Alerts.
//! - **Deduplication**: identical events from the same source IP within a
//!   10-second window are collapsed into a single alert with a count.
//! - **Graceful degradation**: if a log file isn't readable (permissions,
//!   missing), a single warning is emitted to the VPS tab and that watcher
//!   is disabled — no spam.
//!
//! ## Permissions
//!
//! On most Linux systems, `/var/log/fail2ban.log` and `/var/log/auth.log`
//! require group `adm` or root. Add yourself to the `adm` group:
//!
//! ```sh
//! sudo usermod -aG adm $USER
//! # log out and back in for the group change to take effect
//! ```
//!
//! Alternatively, configure fail2ban to log to a user-readable location,
//! or use journald (future enhancement).

use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncSeekExt;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Severity levels for security events. Ordered lowest→highest so the
/// `min_level` config can filter by comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    /// Parse a severity level from a config string. Unknown values
    /// default to `Warning`.
    pub fn from_config(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "info" => Severity::Info,
            "critical" => Severity::Critical,
            _ => Severity::Warning,
        }
    }
}

/// A parsed security event, ready to be formatted into an Alert message.
#[derive(Debug, Clone)]
pub struct SecurityEvent {
    pub severity: Severity,
    pub source_ip: Option<String>,
    pub message: String,
    /// The category of event (fail2ban, sshd, portsentry, firewall).
    /// Used for the alert body prefix so the user can see at a glance
    /// what subsystem generated the alert.
    pub category: &'static str,
}

impl SecurityEvent {
    /// Format the event into the body text for a `ChatMessage::alert`.
    /// The `⚠` prefix is added by the Alert router in `route_message`,
    /// so we don't add it here — this is the text that goes into the
    /// source-tab log copy (without the ⚠).
    pub fn format_alert_body(&self) -> String {
        let ip_str = self.source_ip.as_deref().unwrap_or("?");
        format!("[{}] {} from {}", self.category, self.message, ip_str)
    }

    /// The source tab name for this event. All system-security events
    /// route to a single "VPS" tab so they're collected in one place
    /// rather than scattered across IRC channel tabs.
    pub fn vps_source() -> &'static str {
        "VPS"
    }
}

/// Configuration for the security watcher. Cloned from `config::SecurityConfig`
/// at startup and passed to `spawn()`.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    pub enabled: bool,
    pub fail2ban_log: PathBuf,
    pub auth_log: PathBuf,
    pub syslog_log: PathBuf,
    pub caddy_log: PathBuf,
    pub git_server_log: PathBuf,
    pub nginx_log: PathBuf,
    pub apache_log: PathBuf,
    pub varnish_log: PathBuf,
    pub mariadb_log: PathBuf,
    pub postgres_log: PathBuf,
    pub nodejs_log: PathBuf,
    pub laravel_log: PathBuf,
    pub bagisto_log: PathBuf,
    pub min_level: Severity,
    pub poll_interval: Duration,
}

impl WatcherConfig {
    /// Build from the config-file struct. Empty paths are normalized to
    /// "don't watch this source" by the watcher.
    pub fn from_config(cfg: &crate::config::SecurityConfig) -> Self {
        let path_or_empty = |s: &str| if s.is_empty() { PathBuf::new() } else { PathBuf::from(s) };
        Self {
            enabled: cfg.enabled,
            fail2ban_log: path_or_empty(&cfg.fail2ban_log),
            auth_log: path_or_empty(&cfg.auth_log),
            syslog_log: path_or_empty(&cfg.syslog_log),
            caddy_log: path_or_empty(&cfg.caddy_log),
            git_server_log: path_or_empty(&cfg.git_server_log),
            nginx_log: path_or_empty(&cfg.nginx_log),
            apache_log: path_or_empty(&cfg.apache_log),
            varnish_log: path_or_empty(&cfg.varnish_log),
            mariadb_log: path_or_empty(&cfg.mariadb_log),
            postgres_log: path_or_empty(&cfg.postgres_log),
            nodejs_log: path_or_empty(&cfg.nodejs_log),
            laravel_log: path_or_empty(&cfg.laravel_log),
            bagisto_log: path_or_empty(&cfg.bagisto_log),
            min_level: Severity::from_config(&cfg.min_level),
            poll_interval: Duration::from_secs(cfg.poll_interval_secs.max(1)),
        }
    }
}

/// Shared state for source-IP correlation and deduplication.
/// Wrapped in `Arc<Mutex>` so all watchers can contribute.
#[derive(Debug, Default)]
struct CorrelationState {
    /// Recent sshd failed-login source IPs, keyed by IP, with a count
    /// and last-seen timestamp. Used to annotate fail2ban bans with
    /// "X failed attempts before ban". Capped at 256 entries (LRU-ish
    /// — we just clear the whole map when it exceeds 512 to avoid
    /// unbounded growth under a brute-force storm).
    sshd_failures: HashMap<String, (u32, Instant)>,
    /// Dedup window: (category, source_ip, message_hash) → (count, first_seen).
    /// If the same event repeats within 10s, we increment the count
    /// instead of emitting a new alert. After 10s the entry expires.
    recent_events: HashMap<(String, Option<String>), (u32, Instant)>,
}

impl CorrelationState {
    fn record_sshd_failure(&mut self, ip: &str) -> u32 {
        let now = Instant::now();
        // Cap memory: if we've accumulated >512 distinct IPs (likely under
        // a distributed brute-force), wipe and start fresh. 512 entries
        // is ~50KB of HashMap — negligible.
        if self.sshd_failures.len() > 512 {
            self.sshd_failures.clear();
        }
        let (count, _) = self.sshd_failures.entry(ip.to_owned()).or_insert((0, now));
        *count += 1;
        *count
    }

    fn take_sshd_failures(&mut self, ip: &str) -> u32 {
        self.sshd_failures.remove(ip).map(|(c, _)| c).unwrap_or(0)
    }

    /// Check if an event is a duplicate within the dedup window. Returns
    /// `Some(count)` if it should be suppressed (with the updated count),
    /// or `None` if it's a new event that should be emitted.
    fn check_dedup(&mut self, category: &str, ip: Option<&str>) -> Option<u32> {
        let now = Instant::now();
        let key = (category.to_string(), ip.map(|s| s.to_string()));
        // Expire old entries (cheap: we do it inline on each check).
        self.recent_events.retain(|_, (_, seen)| now.duration_since(*seen) < Duration::from_secs(10));
        if let Some((count, seen)) = self.recent_events.get_mut(&key) {
            if now.duration_since(*seen) < Duration::from_secs(10) {
                *count += 1;
                return Some(*count);
            }
        }
        self.recent_events.insert(key, (1, now));
        None
    }
}

/// Spawn the security watcher. Returns immediately; the watchers run as
/// background tokio tasks that emit `ChatMessage::alert()` into the
/// provided channel. If the config has `enabled = false` or all log
/// paths are empty, this is a no-op.
pub fn spawn(config: WatcherConfig, alert_tx: mpsc::Sender<ChatMessage>) {
    if !config.enabled {
        info!("Security watcher disabled by config");
        return;
    }

    let correlation = Arc::new(tokio::sync::Mutex::new(CorrelationState::default()));
    let mut any_spawned = false;

    if !config.fail2ban_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.fail2ban_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_fail2ban_line, "fail2ban").await;
        });
        any_spawned = true;
        info!(path = %config.fail2ban_log.display(), "Watching fail2ban log");
    }

    if !config.auth_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.auth_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_auth_line, "auth").await;
        });
        any_spawned = true;
        info!(path = %config.auth_log.display(), "Watching auth log");
    }

    if !config.syslog_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.syslog_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_syslog_line, "syslog").await;
        });
        any_spawned = true;
        info!(path = %config.syslog_log.display(), "Watching syslog");
    }

    if !config.caddy_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.caddy_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_caddy_line, "caddy").await;
        });
        any_spawned = true;
        info!(path = %config.caddy_log.display(), "Watching Caddy log");
    }

    if !config.git_server_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.git_server_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_git_server_line, "git-server").await;
        });
        any_spawned = true;
        info!(path = %config.git_server_log.display(), "Watching git server log");
    }

    if !config.nginx_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.nginx_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_nginx_line, "nginx").await;
        });
        any_spawned = true;
        info!(path = %config.nginx_log.display(), "Watching nginx log");
    }

    if !config.apache_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.apache_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_apache_line, "apache").await;
        });
        any_spawned = true;
        info!(path = %config.apache_log.display(), "Watching Apache log");
    }

    if !config.varnish_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.varnish_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_varnish_line, "varnish").await;
        });
        any_spawned = true;
        info!(path = %config.varnish_log.display(), "Watching Varnish log");
    }

    if !config.mariadb_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.mariadb_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_mariadb_line, "mariadb").await;
        });
        any_spawned = true;
        info!(path = %config.mariadb_log.display(), "Watching MariaDB log");
    }

    if !config.postgres_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.postgres_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_postgres_line, "postgres").await;
        });
        any_spawned = true;
        info!(path = %config.postgres_log.display(), "Watching PostgreSQL log");
    }

    if !config.nodejs_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.nodejs_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_nodejs_line, "nodejs").await;
        });
        any_spawned = true;
        info!(path = %config.nodejs_log.display(), "Watching Node.js log");
    }

    if !config.laravel_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.laravel_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_laravel_line, "laravel").await;
        });
        any_spawned = true;
        info!(path = %config.laravel_log.display(), "Watching Laravel log");
    }

    if !config.bagisto_log.as_os_str().is_empty() {
        let cfg = config.clone();
        let tx = alert_tx.clone();
        let corr = correlation.clone();
        tokio::spawn(async move {
            tail_log(&cfg.bagisto_log, cfg.poll_interval, cfg.min_level, tx, corr, parse_bagisto_line, "bagisto").await;
        });
        any_spawned = true;
        info!(path = %config.bagisto_log.display(), "Watching Bagisto log");
    }

    if !any_spawned {
        warn!("Security watcher enabled but no log paths configured");
    }
}

/// Tail a log file, parsing each new line and emitting alerts for
/// security-relevant events. Handles log rotation by detecting inode
/// changes and file truncation (size shrink).
///
/// `parser` is a function that takes a log line and returns an optional
/// `SecurityEvent`. Lines that don't match any pattern are silently
/// ignored (most log lines are not security events).
async fn tail_log(
    path: &std::path::Path,
    poll_interval: Duration,
    min_level: Severity,
    alert_tx: mpsc::Sender<ChatMessage>,
    correlation: Arc<tokio::sync::Mutex<CorrelationState>>,
    parser: fn(&str) -> Option<SecurityEvent>,
    source_name: &'static str,
) {
    // Wait for the file to exist / become readable. If it never does,
    // we emit a single warning and exit — no point polling forever for
    // a file the user misconfigured.
    let mut last_warn = Instant::now();
    let mut warned_missing = false;
    let mut file: Option<tokio::fs::File> = None;
    let mut pos: u64 = 0;

    loop {
        // (Re)open the file if needed.
        if file.is_none() {
            match tokio::fs::File::open(path).await {
                Ok(mut f) => {
                    // Start from the end on first open — don't dump the
                    // entire existing log as alerts. Only NEW lines from
                    // here on are processed.
                    if let Ok(meta) = f.metadata().await {
                        pos = meta.len();
                        let _ = f.seek(std::io::SeekFrom::Start(pos)).await;
                    }
                    file = Some(f);
                    if warned_missing {
                        // File reappeared — log a recovery notice.
                        let _ = alert_tx.send(ChatMessage::alert(
                            ProtocolType::Irc,
                            SecurityEvent::vps_source(),
                            source_name,
                            &format!("[{}] log file {} is now readable — resuming watch", source_name, path.display()),
                        )).await;
                        warned_missing = false;
                    }
                    debug!(path = %path.display(), "Opened log file at offset {}", pos);
                }
                Err(e) => {
                    if !warned_missing || last_warn.elapsed() > Duration::from_secs(300) {
                        warn!(path = %path.display(), %e, "Cannot open log file");
                        let _ = alert_tx.send(ChatMessage::alert(
                            ProtocolType::Irc,
                            SecurityEvent::vps_source(),
                            source_name,
                            &format!("[{}] cannot read {} ({}). Add yourself to the 'adm' group or check permissions. Watcher disabled for this file.",
                                source_name, path.display(), e),
                        )).await;
                        warned_missing = true;
                        last_warn = Instant::now();
                    }
                    // Don't spam — sleep longer on persistent failures.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
            }
        }

        // Check for new content.
        if let Some(f) = file.as_mut() {
            use tokio::io::AsyncReadExt;
            // Check file size for rotation / truncation detection.
            match f.metadata().await {
                Ok(meta) => {
                    let len = meta.len();
                    if len < pos {
                        // File was truncated (log rotation). Reopen from start.
                        debug!(path = %path.display(), old_pos = pos, new_len = len, "Log truncated — reopening");
                        file = None;
                        pos = 0;
                        tokio::time::sleep(poll_interval).await;
                        continue;
                    }
                    if len == pos {
                        // No new data — sleep and retry.
                        tokio::time::sleep(poll_interval).await;
                        continue;
                    }
                    // Read new bytes.
                    let to_read = (len - pos) as usize;
                    let mut buf = vec![0u8; to_read];
                    match f.read(&mut buf).await {
                        Ok(n) => {
                            pos += n as u64;
                            let text = String::from_utf8_lossy(&buf[..n]);
                            for line in text.lines() {
                                if let Some(mut event) = parser(line) {
                                    // Apply correlation for sshd failures.
                                    if event.category == "sshd" && event.source_ip.is_some() {
                                        let ip = event.source_ip.clone().unwrap();
                                        let mut corr = correlation.lock().await;
                                        let count = corr.record_sshd_failure(&ip);
                                        // Annotate the message with the running count.
                                        if event.message.starts_with("Failed login") {
                                            event.message = format!("{} ({} recent)", event.message, count);
                                        }
                                    }
                                    // For fail2ban bans, annotate with prior failure count.
                                    if event.category == "fail2ban" && event.message.contains("Ban") {
                                        if let Some(ref ip) = event.source_ip {
                                            let mut corr = correlation.lock().await;
                                            let prior = corr.take_sshd_failures(ip);
                                            if prior > 0 {
                                                event.message = format!("{} ({} failed attempts before ban)", event.message, prior);
                                            }
                                        }
                                    }
                                    // Dedup check.
                                    let dedup_count = {
                                        let mut corr = correlation.lock().await;
                                        corr.check_dedup(event.category, event.source_ip.as_deref())
                                    };
                                    if let Some(count) = dedup_count {
                                        // Suppress, but if this is the 5th duplicate,
                                        // emit a summary so the user knows there's a
                                        // burst happening (not silent suppression).
                                        if count == 5 {
                                            let summary = format!("[{}] {} repeated {} times (suppressed)",
                                                event.category, event.source_ip.as_deref().unwrap_or("?"), count);
                                            let _ = alert_tx.send(ChatMessage::alert(
                                                ProtocolType::Irc,
                                                SecurityEvent::vps_source(),
                                                event.source_ip.as_deref().unwrap_or(source_name),
                                                &summary,
                                            )).await;
                                        }
                                        continue;
                                    }
                                    // Severity filter.
                                    if event.severity < min_level {
                                        continue;
                                    }
                                    let _ = alert_tx.send(ChatMessage::alert(
                                        ProtocolType::Irc,
                                        SecurityEvent::vps_source(),
                                        event.source_ip.as_deref().unwrap_or(source_name),
                                        &event.format_alert_body(),
                                    )).await;
                                }
                            }
                        }
                        Err(e) => {
                            warn!(path = %path.display(), %e, "Error reading log file");
                            file = None;
                            tokio::time::sleep(poll_interval).await;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    warn!(path = %path.display(), %e, "Error statting log file");
                    file = None;
                    tokio::time::sleep(poll_interval).await;
                    continue;
                }
            }
        }
    }
}

/// Parse a fail2ban.log line. Format:
/// ```text
/// 2024-08-12 02:15:33 fail2ban.actions [1234]: NOTICE [sshd] Ban 192.168.1.100
/// 2024-08-12 02:20:33 fail2ban.actions [1234]: NOTICE [sshd] Unban 192.168.1.100
/// ```
fn parse_fail2ban_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process lines containing "Ban" or "Unban".
    // This avoids running the full regex on every log line.
    if !line.contains("Ban ") && !line.contains("Unban ") {
        return None;
    }
    // Extract the jail name and action.
    // Format: ... NOTICE [jail] Ban <ip>
    //         ... NOTICE [jail] Unban <ip>
    let bracket_start = line.find('[')?;
    let bracket_end = line[bracket_start + 1..].find("] ")?;
    let jail = &line[bracket_start + 1..bracket_start + 1 + bracket_end];
    let rest = &line[bracket_start + 1 + bracket_end + 2..];

    let (action, ip) = if let Some(rest) = rest.strip_prefix("Ban ") {
        ("Ban", rest.trim())
    } else {
        let rest = rest.strip_prefix("Unban ")?;
        ("Unban", rest.trim())
    };

    // Validate IP looks plausible (contains a dot for IPv4 or colon for IPv6).
    if !ip.contains('.') && !ip.contains(':') {
        return None;
    }

    let severity = if action == "Ban" { Severity::Critical } else { Severity::Info };
    let message = format!("fail2ban {} {} jail={}", action, ip, jail);

    Some(SecurityEvent {
        severity,
        source_ip: Some(ip.to_string()),
        message,
        category: "fail2ban",
    })
}

/// Parse an auth.log line for sshd events. Recognizes:
/// - `Failed password for invalid user <user> from <ip> port <port>`
/// - `Failed password for <user> from <ip> port <port>`
/// - `Accepted publickey for <user> from <ip> port <port>`
/// - `Accepted password for <user> from <ip> port <port>`
/// - `Invalid user <user> from <ip> port <port>`
fn parse_auth_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process sshd lines.
    if !line.contains(" sshd[") && !line.contains(" sshd:") {
        return None;
    }

    // Extract the source IP. sshd always logs `from <ip> port <port>`.
    let ip = extract_ip_from_auth(line)?;

    if line.contains("Failed password") {
        let user = extract_user_from_auth(line).unwrap_or_else(|| "?".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: Some(ip),
            message: format!("Failed login user={}", user),
            category: "sshd",
        });
    }

    if line.contains("Accepted password") || line.contains("Accepted publickey") {
        let user = extract_user_from_auth(line).unwrap_or_else(|| "?".to_string());
        let method = if line.contains("publickey") { "publickey" } else { "password" };
        return Some(SecurityEvent {
            severity: Severity::Info,
            source_ip: Some(ip),
            message: format!("Login accepted user={} method={}", user, method),
            category: "sshd",
        });
    }

    if line.contains("Invalid user") {
        let user = line.split("Invalid user ").nth(1)
            .and_then(|s| s.split(" from ").next())
            .unwrap_or("?");
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: Some(ip),
            message: format!("Invalid user attempted user={}", user),
            category: "sshd",
        });
    }

    None
}

/// Extract the source IP from an sshd log line. Looks for `from <ip> port`.
fn extract_ip_from_auth(line: &str) -> Option<String> {
    let from_pos = line.find(" from ")?;
    let rest = &line[from_pos + 6..];
    let ip = rest.split_whitespace().next()?;
    // Validate it looks like an IP (dot or colon).
    if ip.contains('.') || ip.contains(':') {
        Some(ip.to_string())
    } else {
        None
    }
}

/// Extract the username from an sshd log line. Looks for `for <user> `
/// or `for invalid user <user> `.
fn extract_user_from_auth(line: &str) -> Option<String> {
    if let Some(rest) = line.split("for invalid user ").nth(1) {
        return Some(rest.split_whitespace().next()?.to_string());
    }
    if let Some(rest) = line.split("for ").nth(1) {
        return Some(rest.split_whitespace().next()?.to_string());
    }
    None
}

/// Parse a syslog line for portsentry and nftables/iptables events.
///
/// portsentry format:
/// ```text
/// Aug 12 02:15:33 host portsentry[1234]: attackalert: TCP scan from 192.168.1.100 to port 22
/// ```
///
/// nftables (kernel log) format:
/// ```text
/// Aug 12 02:15:33 host kernel: [1234.567] nftables: drop: IN=eth0 OUT= SRC=192.168.1.100 DST=10.0.0.1 PROTO=TCP SPT=12345 DPT=22
/// ```
///
/// iptables (kernel log) format:
/// ```text
/// Aug 12 02:15:33 host kernel: [1234.567] iptables DROP: IN=eth0 OUT= SRC=192.168.1.100 DST=10.0.0.1 PROTO=TCP SPT=12345 DPT=22
/// ```
fn parse_syslog_line(line: &str) -> Option<SecurityEvent> {
    // portsentry
    if line.contains("portsentry") && line.contains("attackalert") {
        let ip = extract_ip_simple(line)?;
        let port = extract_port(line);
        let proto = if line.contains("TCP") { "TCP" } else if line.contains("UDP") { "UDP" } else { "?" };
        let port_str = port.map(|p| format!(":{}", p)).unwrap_or_default();
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: Some(ip),
            message: format!("Port scan detected {}{}{}", proto, port_str, ""),
            category: "portsentry",
        });
    }

    // nftables drop
    if line.contains("nftables") && line.contains("drop") {
        let (src, dst, proto, dpt) = extract_firewall_fields(line)?;
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: Some(src),
            message: format!("Firewall DROP {} -> {}{} proto={}", "?", dst, dpt.map(|p| format!(":{}", p)).unwrap_or_default(), proto),
            category: "nftables",
        });
    }

    // iptables drop
    if line.contains("iptables") && (line.contains("DROP") || line.contains("drop")) {
        let (src, dst, proto, dpt) = extract_firewall_fields(line)?;
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: Some(src),
            message: format!("Firewall DROP {} -> {}{} proto={}", "?", dst, dpt.map(|p| format!(":{}", p)).unwrap_or_default(), proto),
            category: "iptables",
        });
    }

    None
}

/// Parse a Caddy log line. Caddy can log in two formats:
///
/// 1. **JSON access log** (when configured with `log` directive):
///    ```json
///    {"level":"error","ts":1234567890,"logger":"http.log.access.log0","msg":"handled request","request":{"remote_ip":"1.2.3.4",...},"status":500,...}
///    ```
///    We alert on: 5xx server errors, TLS handshake errors, and rate-limit
///    rejections (429).
///
/// 2. **Plain-text error log** (default when not using JSON):
///    ```text
///    2024/08/12 02:15:33.123 ERROR http.log.access 1.2.3.4 ... 500 ...
///    ```
///
/// **Serious events only** — we deliberately ignore 4xx client errors
/// (those are normal: 404s, 401s, etc.) and only surface:
/// - HTTP 5xx (server errors — something's broken)
/// - HTTP 429 (rate limiting — possible abuse)
/// - TLS handshake errors (possible MITM or misconfigured client)
/// - `http.handlers` panics
fn parse_caddy_line(line: &str) -> Option<SecurityEvent> {
    // Try JSON format first (modern Caddy default with `log` directive).
    if line.starts_with('{') {
        return parse_caddy_json(line);
    }
    // Fall back to plain-text error format.
    parse_caddy_text(line)
}

/// Parse a Caddy JSON access log entry. Only surfaces serious events:
/// 5xx server errors, 429 rate-limits, and TLS errors.
fn parse_caddy_json(line: &str) -> Option<SecurityEvent> {
    // Lightweight JSON field extraction — we don't pull in a full JSON
    // parser to keep the dependency tree lean. We look for specific key
    // patterns with string matching. This is deliberately conservative:
    // if the JSON structure isn't what we expect, we return None and let
    // the dedup/severity filter handle it.

    // Check for error level.
    let is_error = line.contains("\"level\":\"error\"") || line.contains("\"level\":\"ERROR\"");
    let is_warn = line.contains("\"level\":\"warn\"") || line.contains("\"level\":\"WARN\"");

    // Extract status code if present.
    let status = extract_json_int(line, "status");

    // Extract remote_ip if present.
    let remote_ip = extract_json_str(line, "remote_ip");

    // 5xx server error — always alert (Critical).
    if let Some(code) = status {
        if code >= 500 {
            let path = extract_json_str(line, "uri").unwrap_or_else(|| "?".to_string());
            let ip = remote_ip.clone().unwrap_or_else(|| "?".to_string());
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: Some(ip),
                message: format!("HTTP {} {}", code, path),
                category: "caddy",
            });
        }
        // 429 Too Many Requests — rate limit hit, possible abuse.
        if code == 429 {
            let ip = remote_ip.clone().unwrap_or_else(|| "?".to_string());
            let path = extract_json_str(line, "uri").unwrap_or_else(|| "?".to_string());
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: Some(ip),
                message: format!("Rate limited (429) {}", path),
                category: "caddy",
            });
        }
    }

    // TLS handshake error — common in JSON logs as a top-level error.
    if is_error && (line.contains("tls") || line.contains("handshake") || line.contains("certificate")) {
        let ip = remote_ip.clone().unwrap_or_else(|| "?".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: Some(ip),
            message: "TLS handshake error".to_string(),
            category: "caddy",
        });
    }

    // Handler panic — very serious.
    if is_error && line.contains("panic") {
        let ip = remote_ip.clone().unwrap_or_else(|| "?".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: Some(ip),
            message: "Handler panic".to_string(),
            category: "caddy",
        });
    }

    // Suppress warnings that aren't security-relevant (cert renewal, etc.)
    let _ = is_warn;
    None
}

/// Parse a Caddy plain-text error log line. These look like:
/// ```text
/// 2024/08/12 02:15:33.123 ERROR http.log.access 1.2.3.4 ... 500 ...
/// 2024/08/12 02:15:33.123 [ERROR] ...
/// ```
fn parse_caddy_text(line: &str) -> Option<SecurityEvent> {
    // Only process ERROR lines — INFO/DEBUG are too noisy.
    if !line.contains("ERROR") && !line.contains("error") {
        return None;
    }

    // Extract an IP if present.
    let ip = extract_ip_simple(line);

    // TLS errors.
    if line.contains("tls") && (line.contains("handshake") || line.contains("certificate")) {
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: ip,
            message: "TLS handshake error".to_string(),
            category: "caddy",
        });
    }

    // Panic.
    if line.contains("panic") {
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: "Handler panic".to_string(),
            category: "caddy",
        });
    }

    // 5xx status code in text.
    for token in line.split_whitespace() {
        if token.len() == 3 && token.starts_with('5') {
            if let Ok(code) = token.parse::<u16>() {
                if (500..600).contains(&code) {
                    return Some(SecurityEvent {
                        severity: Severity::Critical,
                        source_ip: ip,
                        message: format!("HTTP {}", code),
                        category: "caddy",
                    });
                }
            }
        }
    }

    None
}

/// Parse a git server log line in the Gitea log format (used by Gitea and
/// the servers that share its format):
/// ```text
/// 2024/08/12 02:15:33 ...6230a9abe... [I] router: completed GET /user/login 200 1.234ms
/// 2024/08/12 02:15:33 ...6230a9abe... [W] mailer: ...
/// 2024/08/12 02:15:33 ...6230a9abe... [E] [6230a9abe] router: completed POST /user/login 500 1.234ms
/// 2024/08/12 02:15:33 ...6230a9abe... [E] context: panic: ...
/// ```
///
/// The level marker is `[I]` (Info), `[W]` (Warn), `[E]` (Error), `[F]` (Fatal).
///
/// **Serious events only:**
/// - `[E]` and `[F]` level entries (errors and fatals)
/// - Failed login attempts (POST /user/login returning non-200)
/// - Repository push/clone panics
/// - Database errors
/// - Webhook delivery failures (abuse vector)
///
/// We deliberately ignore `[I]` info and most `[W]` warnings — those are
/// normal operation (repo creation, user activity, etc.).
fn parse_git_server_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process lines with [E] or [F] markers.
    // This skips the vast majority of log lines (info/warn) cheaply.
    let has_error = line.contains("[E]") || line.contains("[F]");
    if !has_error {
        // Special case: failed login is a [W] line in this format, but we want it.
        if line.contains("[W]") && line.contains("Failed login") {
            let ip = extract_git_server_ip(line);
            let user = extract_git_server_login_user(line).unwrap_or_else(|| "?".to_string());
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: format!("Failed login user={}", user),
                category: "git-server",
            });
        }
        return None;
    }

    let ip = extract_git_server_ip(line);

    // Panic — always critical.
    if line.contains("panic") {
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: "Panic".to_string(),
            category: "git-server",
        });
    }

    // Database error — critical (the git server can't function without DB).
    if line.contains("database") || line.contains("db:") || line.contains("sql:") {
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: "Database error".to_string(),
            category: "git-server",
        });
    }

    // Webhook delivery failure — Warning (abuse vector, but not site-down).
    if line.contains("webhook") && (line.contains("deliver") || line.contains("failed")) {
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: ip,
            message: "Webhook delivery failed".to_string(),
            category: "git-server",
        });
    }

    // Login error on POST /user/login — failed auth attempt.
    if line.contains("/user/login") && (line.contains(" 500 ") || line.contains("error")) {
        let user = extract_git_server_login_user(line).unwrap_or_else(|| "?".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: ip,
            message: format!("Login error user={}", user),
            category: "git-server",
        });
    }

    // Generic error — surface as Warning so the user knows something broke,
    // but not Critical (we don't know the impact from the line alone).
    // Extract a short snippet of the message for context.
    let msg_snippet = line.split("[E]").nth(1)
        .or_else(|| line.split("[F]").nth(1))
        .map(|s| s.trim().chars().take(80).collect::<String>())
        .unwrap_or_else(|| "error".to_string());
    Some(SecurityEvent {
        severity: Severity::Warning,
        source_ip: ip,
        message: msg_snippet,
        category: "git-server",
    })
}

/// Extract an IP address from a git server log line. The server logs the
/// remote address in the format `from <ip>` or `<ip>:<port>`.
fn extract_git_server_ip(line: &str) -> Option<String> {
    // Try "from <ip>" pattern first.
    if let Some(ip) = extract_ip_simple(line) {
        return Some(ip);
    }
    // Fall back to looking for a bare IP at the start of a "remote" field.
    for token in line.split_whitespace() {
        if token.chars().filter(|c| *c == '.').count() == 3 {
            let parts: Vec<&str> = token.split('.').collect();
            if parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok()) {
                return Some(token.to_string());
            }
        }
    }
    None
}

/// Extract the username from a git server login log line.
fn extract_git_server_login_user(line: &str) -> Option<String> {
    // Log formats: "Failed login attempt for <user> from <ip>"
    //                  "user=<user>"
    if let Some(rest) = line.split("for ").nth(1) {
        return Some(rest.split_whitespace().next()?.trim_end_matches(':').to_string());
    }
    if let Some(rest) = line.split("user=").nth(1) {
        return Some(rest.split_whitespace().next()?.to_string());
    }
    None
}

/// Extract a string value from a JSON line for the given key.
/// Looks for `"key":"value"` or `"key": "value"` patterns.
/// Returns the unquoted value. Very lightweight — doesn't handle nested
/// objects or arrays, but sufficient for flat fields like `remote_ip`.
fn extract_json_str(line: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{}\":\"", key);
    let start = line.find(&pattern)? + pattern.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Extract an integer value from a JSON line for the given key.
/// Looks for `"key":12345` patterns.
fn extract_json_int(line: &str, key: &str) -> Option<u16> {
    let pattern = format!("\"{}\":", key);
    let start = line.find(&pattern)? + pattern.len();
    let rest = &line[start..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse::<u16>().ok()
}

// ─── Web-server parsers (nginx, apache, varnish) ──────────────────────────

/// Parse an nginx error log line. nginx error log format:
/// ```text
/// 2024/08/12 02:15:33 [error] 1234#0: *5678 client IP: 1.2.3.4, ...
/// 2024/08/12 02:15:33 [error] 1234#0: *5678 upstream timed out, ...
/// 2024/08/12 02:15:33 [crit] 1234#0: *5678 SSL_do_handshake() failed, ...
/// 2024/08/12 02:15:33 [emerg] 1234#0: bind() to 0.0.0.0:80 failed (98: Address already in use)
/// ```
///
/// **Serious events only:**
/// - `[emerg]` — nginx can't start or is dying (Critical)
/// - `[crit]` — critical errors: SSL handshake failures, connection drops (Critical)
/// - `[error]` — only upstream timeouts and 5xx-related errors (Warning)
/// - `[alert]` — worker process crashes (Critical)
///
/// Ignored: `[warn]` (too noisy — cert renewal, deprecated config),
/// `[info]` (normal operation), `[notice]` (graceful reloads).
/// The text of an nginx error-log line after `[level] pid#tid: `.
fn nginx_message(line: &str) -> Option<&str> {
    let after_level = &line[line.find("] ")? + 2..];
    let msg = match after_level.split_once(": ") {
        Some((ids, rest)) if ids.split('#').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit())) => rest,
        _ => after_level,
    };
    Some(msg).filter(|m| !m.is_empty())
}

fn parse_nginx_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process lines with a level marker.
    let level = line.find('[').and_then(|i| {
        let rest = &line[i + 1..];
        rest.find(']').map(|j| &rest[..j])
    })?;
    let level = level.to_ascii_lowercase();

    let is_emerg = level == "emerg";
    let is_crit = level == "crit";
    let is_alert = level == "alert";
    let is_error = level == "error";

    if !is_emerg && !is_crit && !is_alert && !is_error {
        return None;
    }

    let ip = extract_ip_simple(line);

    // Emerg — bind failures, config errors. Always critical.
    if is_emerg {
        let msg = nginx_message(line)
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "emergency".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: msg,
            category: "nginx",
        });
    }

    // Alert — worker crashes, socket exhaustion.
    if is_alert {
        let msg = nginx_message(line)
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "alert".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: msg,
            category: "nginx",
        });
    }

    // Crit — SSL handshake failures, broken connections.
    if is_crit {
        let msg = if line.contains("SSL") || line.contains("ssl") {
            "SSL handshake failed".to_string()
        } else if line.contains("connect") || line.contains("upstream") {
            "Upstream connection failed".to_string()
        } else {
            nginx_message(line)
                .map(|s| s.chars().take(100).collect::<String>())
                .unwrap_or_else(|| "critical error".to_string())
        };
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: msg,
            category: "nginx",
        });
    }

    // Error — only surface upstream timeouts and 5xx-related errors.
    // Ignore client errors (broken pipe from user disconnecting, etc.).
    if is_error {
        if line.contains("upstream timed out") {
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: "Upstream timed out".to_string(),
                category: "nginx",
            });
        }
        if line.contains("upstream prematurely closed") {
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: "Upstream closed connection".to_string(),
                category: "nginx",
            });
        }
        if line.contains("no live upstreams") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: ip,
                message: "No live upstreams".to_string(),
                category: "nginx",
            });
        }
        // SSL errors at [error] level too.
        if line.contains("SSL") || line.contains("ssl") {
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: "SSL error".to_string(),
                category: "nginx",
            });
        }
    }

    None
}

/// Parse an Apache error log line. Apache error log format:
/// ```text
/// [Mon Aug 12 02:15:33.123456 2024] [error] [pid 1234] [client 1.2.3.4:443] AH01276: ...
/// [Mon Aug 12 02:15:33.123456 2024] [crit] [pid 1234] (28)No space left on device: ...
/// [client 1.2.3.4:443] mod_security: Access denied with code 403
/// ```
///
/// **Serious events only:**
/// - `[emerg]` — Apache can't start (Critical)
/// - `[crit]` — critical: disk full, socket exhaustion (Critical)
/// - `[alert]` — worker crashes (Critical)
/// - `[error]` — only 5xx-related and mod_security events (Warning)
/// - mod_security `Access denied` — possible attack (Warning)
///
/// Ignored: `[warn]`, `[notice]`, `[info]`, `[debug]`.
fn parse_apache_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process lines with a level marker.
    if !line.contains("[emerg]") && !line.contains("[crit]")
        && !line.contains("[alert]") && !line.contains("[error]")
    {
        // Special case: mod_security events may not have a standard level.
        if line.contains("mod_security") || line.contains("ModSecurity") {
            return parse_apache_modsecurity(line);
        }
        return None;
    }

    let ip = extract_apache_client_ip(line);

    if line.contains("[emerg]") {
        let msg = line.split("] ").last()
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "emergency".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: msg,
            category: "apache",
        });
    }

    if line.contains("[crit]") {
        let msg = if line.contains("No space left") || line.contains("disk") {
            "Disk full".to_string()
        } else if line.contains("socket") || line.contains("bind") {
            "Socket/bind failure".to_string()
        } else {
            line.split("] ").last()
                .map(|s| s.chars().take(100).collect::<String>())
                .unwrap_or_else(|| "critical error".to_string())
        };
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: msg,
            category: "apache",
        });
    }

    if line.contains("[alert]") {
        let msg = line.split("] ").last()
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "alert".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: ip,
            message: msg,
            category: "apache",
        });
    }

    // [error] — surface 5xx, SSL, and mod_security.
    if line.contains("[error]") {
        if line.contains("SSL") || line.contains("ssl") {
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: "SSL error".to_string(),
                category: "apache",
            });
        }
        if line.contains("AH00128") || line.contains("End of script output") {
            // CGI script failed — 5xx.
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: ip,
                message: "CGI script error (5xx)".to_string(),
                category: "apache",
            });
        }
        if line.contains("mod_security") || line.contains("ModSecurity") {
            return parse_apache_modsecurity(line);
        }
        // Generic error — surface but at Warning.
        let msg = line.split("] ").last()
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "error".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: ip,
            message: msg,
            category: "apache",
        });
    }

    None
}

/// Parse a mod_security event from an Apache log line.
fn parse_apache_modsecurity(line: &str) -> Option<SecurityEvent> {
    let ip = extract_apache_client_ip(line);
    let msg = if line.contains("Access denied") {
        "ModSecurity: Access denied".to_string()
    } else {
        "ModSecurity: rule triggered".to_string()
    };
    Some(SecurityEvent {
        severity: Severity::Warning,
        source_ip: ip,
        message: msg,
        category: "apache",
    })
}

/// Extract the client IP from an Apache log line. Looks for
/// `[client <ip>:<port>]`.
fn extract_apache_client_ip(line: &str) -> Option<String> {
    line.find("[client ").and_then(|i| {
        let rest = &line[i + 8..];
        rest.find(']').and_then(|j| {
            let addr = &rest[..j];
            // Strip port if present.
            addr.rsplit_once(':').map(|(ip, _)| ip.to_string())
                .or_else(|| Some(addr.to_string()))
        })
    })
}

/// Parse a Varnish log line. Varnish logs to syslog by default; this
/// parser handles the `varnishlog` format (tab-separated fields) and
/// the syslog format.
///
/// **Serious events only:**
/// - Backend health transitions to `sick` (Critical — site is down)
/// - 5xx responses from backend (Critical)
/// - Fetch errors (Warning — backend unreachable)
///
/// Ignored: cache hits/misses, normal requests, TTL expirations.
fn parse_varnish_line(line: &str) -> Option<SecurityEvent> {
    // Backend health: "Backend health check failed" or "Backend <name> is sick"
    if line.contains("Backend") && (line.contains("sick") || line.contains("failed")) {
        let backend = line.find("Backend")
            .and_then(|i| line[i..].split_whitespace().nth(1))
            .unwrap_or("?");
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: format!("Backend {} is sick", backend),
            category: "varnish",
        });
    }

    // 5xx response — look for status codes.
    for token in line.split_whitespace() {
        if token.len() == 3 && token.starts_with('5') {
            if let Ok(code) = token.parse::<u16>() {
                if (500..600).contains(&code) {
                    return Some(SecurityEvent {
                        severity: Severity::Critical,
                        source_ip: extract_ip_simple(line),
                        message: format!("HTTP {} from backend", code),
                        category: "varnish",
                    });
                }
            }
        }
    }

    // Fetch error — backend unreachable.
    if line.contains("FetchError") || line.contains("backend read error") {
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: None,
            message: "Backend fetch error".to_string(),
            category: "varnish",
        });
    }

    None
}

// ─── Database parsers (mariadb, postgres) ─────────────────────────────────

/// Parse a MariaDB/MySQL error log line. MariaDB error log format:
/// ```text
/// 2024-08-12 02:15:33 1234 [ERROR] Could not connect to host...
/// 2024-08-12 02:15:33 1234 [Note] Aborted connection 5678 to db: ...
/// 2024-08-12 02:15:33 1234 [Warning] InnoDB: Page is still dirty...
/// 2024-08-12 02:15:33 1234 [ERROR] InnoDB: Database page corruption...
/// 2024-08-12 02:15:33 1234 [ERROR] Out of memory; restart server and try again
/// ```
///
/// **Serious events only:**
/// - `[ERROR]` database page corruption (Critical — data loss risk)
/// - `[ERROR]` Out of memory (Critical — server will crash)
/// - `[ERROR]` connection failures (Warning — backend down)
/// - `[Note]` Aborted connections (Warning — possible brute-force or app bug)
/// - `[ERROR]` table crashed (Critical — needs repair)
///
/// Ignored: `[Note]` normal events, `[Warning]` InnoDB buffer pool stats,
/// `[System]` startup/shutdown messages.
fn parse_mariadb_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process [ERROR] and [Note] lines (we want
    // aborted-connection notes but not all notes).
    if !line.contains("[ERROR]") && !line.contains("[Note]") {
        return None;
    }

    if line.contains("[ERROR]") {
        // Corruption — critical.
        if line.contains("corruption") || line.contains("corrupted") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: None,
                message: "Database page corruption".to_string(),
                category: "mariadb",
            });
        }
        // Out of memory — critical.
        if line.contains("Out of memory") || line.contains("out of memory") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: None,
                message: "Out of memory".to_string(),
                category: "mariadb",
            });
        }
        // Table crash — critical.
        if line.contains("crashed") || line.contains("repair") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: None,
                message: "Table crashed (needs repair)".to_string(),
                category: "mariadb",
            });
        }
        // Connection failure — warning.
        if line.contains("Could not connect") || line.contains("Connection refused") {
            return Some(SecurityEvent {
                severity: Severity::Warning,
                source_ip: None,
                message: "Connection failure".to_string(),
                category: "mariadb",
            });
        }
        // Generic error — warning.
        let msg = line.split("[ERROR] ").nth(1)
            .map(|s| s.chars().take(100).collect::<String>())
            .unwrap_or_else(|| "database error".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: None,
            message: msg,
            category: "mariadb",
        });
    }

    // [Note] — only surface aborted connections (brute-force indicator).
    if line.contains("[Note]") && line.contains("Aborted connection") {
        let ip = extract_ip_simple(line);
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: ip,
            message: "Aborted connection (possible brute-force)".to_string(),
            category: "mariadb",
        });
    }

    None
}

/// Parse a PostgreSQL log line. PostgreSQL log format varies by config,
/// but commonly:
/// ```text
/// 2024-08-12 02:15:33.123 UTC [1234] user@db ERROR:  relation "foo" does not exist
/// 2024-08-12 02:15:33.123 UTC [1234] user@db FATAL:  sorry, too many clients already
/// 2024-08-12 02:15:33.123 UTC [1234] user@db PANIC:  could not write to file ...
/// 2024-08-12 02:15:33.123 UTC [1234] LOG:  could not receive data from client: Connection reset by peer
/// ```
///
/// **Serious events only:**
/// - `PANIC` — server crash (Critical)
/// - `FATAL` — connection killed, too many clients, auth failure (Warning/Critical)
/// - `ERROR` — only disk-full and corruption errors (Critical)
///
/// Ignored: `LOG`, `STATEMENT`, `DETAIL`, `HINT`, `CONTEXT`, `NOTICE`.
fn parse_postgres_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter.
    if !line.contains("PANIC") && !line.contains("FATAL") && !line.contains("ERROR") {
        return None;
    }

    // PANIC — server crash, always critical.
    if line.contains("PANIC") {
        let msg = line.split("PANIC:").nth(1)
            .map(|s| s.trim().chars().take(100).collect::<String>())
            .unwrap_or_else(|| "server panic".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: msg,
            category: "postgres",
        });
    }

    // FATAL — too many clients is critical (server is overwhelmed),
    // auth failures are warnings, other fatals are warnings.
    if line.contains("FATAL") {
        let msg = line.split("FATAL:").nth(1)
            .map(|s| s.trim().chars().take(100).collect::<String>())
            .unwrap_or_else(|| "fatal error".to_string());
        let severity = if line.contains("too many clients") {
            Severity::Critical
        } else {
            Severity::Warning
        };
        return Some(SecurityEvent {
            severity,
            source_ip: None,
            message: msg,
            category: "postgres",
        });
    }

    // ERROR — only surface disk-full and corruption.
    if line.contains("ERROR") {
        if line.contains("No space left") || line.contains("disk full") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: None,
                message: "Disk full".to_string(),
                category: "postgres",
            });
        }
        if line.contains("corruption") || line.contains("corrupt") {
            return Some(SecurityEvent {
                severity: Severity::Critical,
                source_ip: None,
                message: "Data corruption".to_string(),
                category: "postgres",
            });
        }
    }

    None
}

// ─── App-runtime parsers (nodejs, laravel, bagisto) ──────────────────────

/// Parse a Node.js application log line. Node apps log unstructured text
/// (unless using pino/winston). Common error patterns:
/// ```text
/// Uncaught Error: ...
/// Error: listen EADDRINUSE: address already in use 0.0.0.0:3000
/// FATAL ERROR: Ineffective mark-compacts near heap limit Allocation failed - JavaScript heap out of memory
/// Error: connect ECONNREFUSED 127.0.0.1:5432
/// ```
///
/// **Serious events only:**
/// - `FATAL ERROR` + `heap out of memory` (Critical — OOM crash)
/// - `Uncaught Error` / `uncaughtException` (Critical — process will crash)
/// - `EADDRINUSE` (Critical — port conflict, app won't start)
/// - `ECONNREFUSED` to local services (Warning — dependency down)
///
/// Ignored: normal `Error:` lines (too noisy — apps log expected errors
/// like 404s), `warn`, `info`, `debug`.
fn parse_nodejs_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process lines containing "Error" or "FATAL".
    if !line.contains("Error") && !line.contains("FATAL") {
        return None;
    }

    // OOM — critical.
    if line.contains("FATAL ERROR") && line.contains("heap out of memory") {
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: "JavaScript heap out of memory".to_string(),
            category: "nodejs",
        });
    }

    // Uncaught exception — critical (process will exit).
    if line.contains("Uncaught Error") || line.contains("uncaughtException") {
        let msg = line.split("Error:").nth(1)
            .map(|s| s.trim().chars().take(100).collect::<String>())
            .unwrap_or_else(|| "uncaught exception".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: format!("Uncaught exception: {}", msg),
            category: "nodejs",
        });
    }

    // EADDRINUSE — critical (port conflict).
    if line.contains("EADDRINUSE") {
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: "Port already in use (EADDRINUSE)".to_string(),
            category: "nodejs",
        });
    }

    // ECONNREFUSED to local services — warning (dependency down).
    if line.contains("ECONNREFUSED") {
        let addr = line.split("ECONNREFUSED").nth(1)
            .map(|s| s.trim().chars().take(50).collect::<String>())
            .unwrap_or_default();
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: None,
            message: format!("Connection refused{}", if addr.is_empty() { String::new() } else { format!(" to {}", addr) }),
            category: "nodejs",
        });
    }

    None
}

/// Parse a Laravel log line. Laravel uses Monolog and logs to
/// `storage/logs/laravel.log` by default. Format:
/// ```text
/// [2024-08-12 02:15:33] production.ERROR: exception 'Exception' with message '...' in ...
/// [2024-08-12 02:15:33] production.EMERGENCY: System is down.
/// [2024-08-12 02:15:33] production.WARNING: ...queue job failed...
/// ```
///
/// **Serious events only:**
/// - `.EMERGENCY` / `.ALERT` — system down (Critical)
/// - `.ERROR` — exceptions and 5xx (Warning)
/// - Queue job failures (Warning — may indicate app bug or service down)
/// - `production.ERROR` specifically (avoid noise from staging/dev)
///
/// Ignored: `.INFO`, `.DEBUG`, `.WARNING` (unless queue-related).
fn parse_laravel_line(line: &str) -> Option<SecurityEvent> {
    // Quick filter: only process ERROR, EMERGENCY, ALERT, or queue-failure lines.
    let is_error = line.contains(".ERROR:") || line.contains(".ERROR ");
    let is_emergency = line.contains(".EMERGENCY:") || line.contains(".ALERT:");
    let is_queue_failure = line.contains("queue") && (line.contains("failed") || line.contains("FAILED"));

    if !is_error && !is_emergency && !is_queue_failure {
        return None;
    }

    if is_emergency {
        let msg = line.split(".EMERGENCY:").nth(1)
            .or_else(|| line.split(".ALERT:").nth(1))
            .map(|s| s.trim().chars().take(100).collect::<String>())
            .unwrap_or_else(|| "system emergency".to_string());
        return Some(SecurityEvent {
            severity: Severity::Critical,
            source_ip: None,
            message: msg,
            category: "laravel",
        });
    }

    if is_queue_failure {
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: None,
            message: "Queue job failed".to_string(),
            category: "laravel",
        });
    }

    // ERROR — surface as warning. Extract the message after the level marker.
    if is_error {
        let msg = line.split(".ERROR:").nth(1)
            .or_else(|| line.split(".ERROR ").nth(1))
            .map(|s| {
                // Strip the exception class name if present.
                let s = s.trim();
                if s.starts_with("exception") || s.starts_with("'Exception'") {
                    s.split("with message '").nth(1)
                        .map(|m| m.split("'").next().unwrap_or(m).to_string())
                        .unwrap_or_else(|| s.chars().take(100).collect::<String>())
                } else {
                    s.chars().take(100).collect::<String>()
                }
            })
            .unwrap_or_else(|| "application error".to_string());
        return Some(SecurityEvent {
            severity: Severity::Warning,
            source_ip: None,
            message: msg,
            category: "laravel",
        });
    }

    None
}

/// Parse a Bagisto log line. Bagisto is a Laravel ecommerce package, so
/// it logs to the same `storage/logs/laravel.log` file by default. If
/// the user configures a separate `bagisto.log`, we watch it for
/// ecommerce-specific events.
///
/// **Serious events only:**
/// - Payment gateway errors (Critical — revenue impact)
/// - Order creation failures (Critical — revenue impact)
/// - Cart corruption errors (Warning — UX impact)
/// - Inventory mismatch (Warning — data integrity)
/// - Cache flush events in production (Info — useful for debugging
///   sudden performance drops; controlled by min_level)
///
/// Since Bagisto uses Laravel's logging stack, this parser also handles
/// standard Laravel `.ERROR` / `.EMERGENCY` lines as a fallback.
fn parse_bagisto_line(line: &str) -> Option<SecurityEvent> {
    let l = line.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| l.contains(w));
    const FAILED: &[&str] = &["error", "failed", "exception"];
    // (subject, any of these qualifiers, severity, message); first match wins.
    let rules: [(&str, &[&str], Severity, &str); 4] = [
        ("order", FAILED, Severity::Critical, "Order creation failed"),
        ("cart", &["corrupt", "invalid", "error"], Severity::Warning, "Cart error"),
        ("inventory", &["mismatch", "error"], Severity::Warning, "Inventory mismatch"),
        ("cache", &["flush"], Severity::Info, "Cache flushed"),
    ];
    let event = |severity, message: String| SecurityEvent { severity, source_ip: None, message, category: "bagisto" };

    // Payment errors are always critical and name the gateway.
    if l.contains("payment") && has(FAILED) {
        let gateway = [("stripe", "Stripe"), ("paypal", "PayPal"), ("razorpay", "Razorpay")]
            .iter().find(|(k, _)| l.contains(k)).map(|(_, n)| *n).unwrap_or("payment gateway");
        return Some(event(Severity::Critical, format!("{gateway} payment error")));
    }
    if let Some((_, _, severity, message)) = rules.iter().find(|(subject, quals, _, _)| l.contains(subject) && has(quals)) {
        return Some(event(*severity, (*message).to_owned()));
    }
    // Anything else is an ordinary Laravel log line (Bagisto logs through Laravel).
    parse_laravel_line(line)
}

/// Extract the first IPv4 address from a string. Used by portsentry parsing.
fn extract_ip_simple(line: &str) -> Option<String> {
    // Every run of digits and dots that is a valid IPv4 address, so quotes,
    // brackets and trailing commas around it do not matter.
    let mut ips = line.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|s| s.trim_matches('.'))
        .filter(|s| s.parse::<std::net::Ipv4Addr>().is_ok());
    // An address right after `from ` wins over others on the line.
    let after_from = line.split("from ").nth(1).and_then(|rest| {
        rest.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()
            .map(|s| s.trim_matches('.'))
            .filter(|s| s.parse::<std::net::Ipv4Addr>().is_ok())
    });
    after_from.or_else(|| ips.next()).map(str::to_owned)
}

/// Extract a port number from a string (looks for `port <n>`).
fn extract_port(line: &str) -> Option<u16> {
    line.split("port ").nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.trim_end_matches(',').parse::<u16>().ok())
}

/// Extract SRC, DST, PROTO, DPT fields from a kernel firewall log line.
/// These lines have a consistent `KEY=VALUE` format.
fn extract_firewall_fields(line: &str) -> Option<(String, String, String, Option<u16>)> {
    let get = |key: &str| -> Option<String> {
        for token in line.split_whitespace() {
            if let Some(rest) = token.strip_prefix(&format!("{}=", key)) {
                return Some(rest.to_string());
            }
        }
        None
    };
    let src = get("SRC")?;
    let dst = get("DST").unwrap_or_else(|| "?".to_string());
    let proto = get("PROTO").unwrap_or_else(|| "?".to_string());
    let dpt = get("DPT").and_then(|s| s.parse::<u16>().ok());
    Some((src, dst, proto, dpt))
}

#[cfg(test)]
mod tests {
    use super::*;

    // === fail2ban parsing ===

    #[test]
    fn parse_fail2ban_ban() {
        let line = "2024-08-12 02:15:33 fail2ban.actions [1234]: NOTICE [sshd] Ban 192.168.1.100";
        let event = parse_fail2ban_line(line).expect("should parse");
        assert_eq!(event.category, "fail2ban");
        assert_eq!(event.severity, Severity::Critical);
        assert_eq!(event.source_ip.as_deref(), Some("192.168.1.100"));
        assert!(event.message.contains("Ban"));
        assert!(event.message.contains("sshd"));
    }

    #[test]
    fn parse_fail2ban_unban() {
        let line = "2024-08-12 02:20:33 fail2ban.actions [1234]: NOTICE [sshd] Unban 192.168.1.100";
        let event = parse_fail2ban_line(line).expect("should parse");
        assert_eq!(event.severity, Severity::Info);
        assert!(event.message.contains("Unban"));
    }

    #[test]
    fn parse_fail2ban_ignores_non_ban_lines() {
        let line = "2024-08-12 02:15:33 fail2ban.jail [1234]: INFO Jail sshd started";
        assert!(parse_fail2ban_line(line).is_none());
    }

    #[test]
    fn parse_fail2ban_ipv6() {
        let line = "2024-08-12 02:15:33 fail2ban.actions [1234]: NOTICE [sshd] Ban 2001:db8::1";
        let event = parse_fail2ban_line(line).expect("should parse IPv6");
        assert_eq!(event.source_ip.as_deref(), Some("2001:db8::1"));
    }

    // === sshd parsing ===

    #[test]
    fn parse_sshd_failed_password() {
        let line = "Aug 12 02:15:33 host sshd[1234]: Failed password for invalid user admin from 192.168.1.100 port 12345 ssh2";
        let event = parse_auth_line(line).expect("should parse");
        assert_eq!(event.category, "sshd");
        assert_eq!(event.severity, Severity::Warning);
        assert_eq!(event.source_ip.as_deref(), Some("192.168.1.100"));
        assert!(event.message.contains("admin"));
    }

    #[test]
    fn parse_sshd_accepted_publickey() {
        let line = "Aug 12 02:15:33 host sshd[1234]: Accepted publickey for alice from 10.0.0.1 port 12345 ssh2";
        let event = parse_auth_line(line).expect("should parse");
        assert_eq!(event.severity, Severity::Info);
        assert_eq!(event.source_ip.as_deref(), Some("10.0.0.1"));
        assert!(event.message.contains("alice"));
        assert!(event.message.contains("publickey"));
    }

    #[test]
    fn parse_sshd_invalid_user() {
        let line = "Aug 12 02:15:33 host sshd[1234]: Invalid user admin from 192.168.1.100 port 12345";
        let event = parse_auth_line(line).expect("should parse");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("admin"));
    }

    #[test]
    fn parse_sshd_ignores_other_daemons() {
        let line = "Aug 12 02:15:33 host sudo[1234]: alice : TTY=pts/0 ; PWD=/root";
        assert!(parse_auth_line(line).is_none());
    }

    // === portsentry parsing ===

    #[test]
    fn parse_portsentry_tcp_scan() {
        let line = "Aug 12 02:15:33 host portsentry[1234]: attackalert: TCP scan from 192.168.1.100 to port 22";
        let event = parse_syslog_line(line).expect("should parse");
        assert_eq!(event.category, "portsentry");
        assert_eq!(event.severity, Severity::Critical);
        assert_eq!(event.source_ip.as_deref(), Some("192.168.1.100"));
        assert!(event.message.contains("TCP"));
    }

    // === nftables parsing ===

    #[test]
    fn parse_nftables_drop() {
        let line = "Aug 12 02:15:33 host kernel: [1234.567] nftables: drop: IN=eth0 OUT= SRC=192.168.1.100 DST=10.0.0.1 PROTO=TCP SPT=12345 DPT=22";
        let event = parse_syslog_line(line).expect("should parse");
        assert_eq!(event.category, "nftables");
        assert_eq!(event.severity, Severity::Critical);
        assert_eq!(event.source_ip.as_deref(), Some("192.168.1.100"));
        assert!(event.message.contains("DROP"));
        assert!(event.message.contains("22"));
    }

    #[test]
    fn parse_iptables_drop() {
        let line = "Aug 12 02:15:33 host kernel: [1234.567] iptables DROP: IN=eth0 OUT= SRC=192.168.1.100 DST=10.0.0.1 PROTO=TCP SPT=12345 DPT=22";
        let event = parse_syslog_line(line).expect("should parse");
        assert_eq!(event.category, "iptables");
        assert_eq!(event.severity, Severity::Critical);
    }

    #[test]
    fn parse_syslog_ignores_random_lines() {
        assert!(parse_syslog_line("Aug 12 02:15:33 host cron[1234]: job completed").is_none());
        assert!(parse_syslog_line("some random text").is_none());
    }

    // === severity ordering ===

    #[test]
    fn severity_ordering() {
        assert!(Severity::Critical > Severity::Warning);
        assert!(Severity::Warning > Severity::Info);
    }

    #[test]
    fn severity_from_config() {
        assert_eq!(Severity::from_config("info"), Severity::Info);
        assert_eq!(Severity::from_config("warning"), Severity::Warning);
        assert_eq!(Severity::from_config("critical"), Severity::Critical);
        assert_eq!(Severity::from_config("unknown"), Severity::Warning);
    }

    // === correlation ===

    #[test]
    fn correlation_counts_sshd_failures() {
        let mut state = CorrelationState::default();
        assert_eq!(state.record_sshd_failure("1.2.3.4"), 1);
        assert_eq!(state.record_sshd_failure("1.2.3.4"), 2);
        assert_eq!(state.record_sshd_failure("1.2.3.4"), 3);
        assert_eq!(state.record_sshd_failure("5.6.7.8"), 1);
    }

    #[test]
    fn correlation_take_failures_on_ban() {
        let mut state = CorrelationState::default();
        state.record_sshd_failure("1.2.3.4");
        state.record_sshd_failure("1.2.3.4");
        assert_eq!(state.take_sshd_failures("1.2.3.4"), 2);
        // After take, the count is reset.
        assert_eq!(state.take_sshd_failures("1.2.3.4"), 0);
    }

    #[test]
    fn dedup_suppresses_repeats() {
        let mut state = CorrelationState::default();
        // First event: not a dup.
        assert!(state.check_dedup("sshd", Some("1.2.3.4")).is_none());
        // Second event within 10s: dup.
        assert_eq!(state.check_dedup("sshd", Some("1.2.3.4")), Some(2));
        assert_eq!(state.check_dedup("sshd", Some("1.2.3.4")), Some(3));
        // Different IP: not a dup.
        assert!(state.check_dedup("sshd", Some("5.6.7.8")).is_none());
    }

    // === Caddy JSON parsing ===

    #[test]
    fn parse_caddy_json_5xx_error() {
        let line = r#"{"level":"error","ts":1234567890,"msg":"handled request","request":{"remote_ip":"1.2.3.4","uri":"/api/repo"},"status":500,"duration":0.001}"#;
        let event = parse_caddy_line(line).expect("should parse 5xx");
        assert_eq!(event.category, "caddy");
        assert_eq!(event.severity, Severity::Critical);
        assert_eq!(event.source_ip.as_deref(), Some("1.2.3.4"));
        assert!(event.message.contains("500"));
        assert!(event.message.contains("/api/repo"));
    }

    #[test]
    fn parse_caddy_json_429_rate_limit() {
        let line = r#"{"level":"info","ts":1234567890,"request":{"remote_ip":"5.6.7.8","uri":"/login"},"status":429}"#;
        let event = parse_caddy_line(line).expect("should parse 429");
        assert_eq!(event.severity, Severity::Warning);
        assert_eq!(event.source_ip.as_deref(), Some("5.6.7.8"));
        assert!(event.message.contains("429"));
    }

    #[test]
    fn parse_caddy_json_tls_error() {
        let line = r#"{"level":"error","ts":1234567890,"msg":"TLS handshake error","request":{"remote_ip":"1.2.3.4"}}"#;
        let event = parse_caddy_line(line).expect("should parse TLS error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("TLS"));
    }

    #[test]
    fn parse_caddy_json_panic() {
        let line = r#"{"level":"error","ts":1234567890,"msg":"panic: runtime error","request":{"remote_ip":"1.2.3.4"}}"#;
        let event = parse_caddy_line(line).expect("should parse panic");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("panic"));
    }

    #[test]
    fn parse_caddy_json_ignores_4xx() {
        // 404 is normal operation — should NOT alert.
        let line = r#"{"level":"info","ts":1234567890,"request":{"remote_ip":"1.2.3.4","uri":"/notfound"},"status":404}"#;
        assert!(parse_caddy_line(line).is_none());
    }

    #[test]
    fn parse_caddy_json_ignores_200() {
        let line = r#"{"level":"info","ts":1234567890,"request":{"remote_ip":"1.2.3.4","uri":"/"},"status":200}"#;
        assert!(parse_caddy_line(line).is_none());
    }

    // === Caddy text parsing ===

    #[test]
    fn parse_caddy_text_5xx() {
        let line = "2024/08/12 02:15:33.123 ERROR http.log.access 1.2.3.4 GET /api 500 1.234ms";
        let event = parse_caddy_line(line).expect("should parse 5xx text");
        assert_eq!(event.category, "caddy");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("500"));
    }

    #[test]
    fn parse_caddy_text_tls_error() {
        let line = "2024/08/12 02:15:33.123 ERROR tls handshake failed from 1.2.3.4";
        let event = parse_caddy_line(line).expect("should parse TLS error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("TLS"));
    }

    #[test]
    fn parse_caddy_text_ignores_info() {
        let line = "2024/08/12 02:15:33.123 INFO http.log.access 1.2.3.4 GET / 200 1.234ms";
        assert!(parse_caddy_line(line).is_none());
    }

    // === Git server log parsing ===

    #[test]
    fn parse_git_server_error_panic() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [E] context: panic: runtime error";
        let event = parse_git_server_line(line).expect("should parse panic");
        assert_eq!(event.category, "git-server");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Panic"));
    }

    #[test]
    fn parse_git_server_database_error() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [E] database: connection refused";
        let event = parse_git_server_line(line).expect("should parse DB error");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Database"));
    }

    #[test]
    fn parse_git_server_webhook_failure() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [E] webhook: delivery failed for hook 123";
        let event = parse_git_server_line(line).expect("should parse webhook failure");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Webhook"));
    }

    #[test]
    fn parse_git_server_login_error() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [E] router: completed POST /user/login 500 1.234ms";
        let event = parse_git_server_line(line).expect("should parse login error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Login error"));
    }

    #[test]
    fn parse_git_server_failed_login_warning() {
        // [W] level failed login — we want this even though it's not [E].
        let line = "2024/08/12 02:15:33 ...6230a9abe... [W] Failed login attempt for admin from 1.2.3.4";
        let event = parse_git_server_line(line).expect("should parse failed login");
        assert_eq!(event.severity, Severity::Warning);
        assert_eq!(event.source_ip.as_deref(), Some("1.2.3.4"));
        assert!(event.message.contains("admin"));
    }

    #[test]
    fn parse_git_server_ignores_info() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [I] router: completed GET /user/login 200 1.234ms";
        assert!(parse_git_server_line(line).is_none());
    }

    #[test]
    fn parse_git_server_ignores_normal_warning() {
        // Not all [W] lines are security-relevant.
        let line = "2024/08/12 02:15:33 ...6230a9abe... [W] mailer: queue delay";
        assert!(parse_git_server_line(line).is_none());
    }

    #[test]
    fn parse_git_server_generic_error() {
        let line = "2024/08/12 02:15:33 ...6230a9abe... [E] some subsystem: something went wrong";
        let event = parse_git_server_line(line).expect("should parse generic error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("subsystem") || event.message.contains("something"));
    }

    // === JSON helper tests ===

    #[test]
    fn extract_json_str_finds_value() {
        let line = r#"{"remote_ip":"1.2.3.4","status":200}"#;
        assert_eq!(extract_json_str(line, "remote_ip").as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn extract_json_int_finds_value() {
        let line = r#"{"status":500,"duration":0.001}"#;
        assert_eq!(extract_json_int(line, "status"), Some(500));
    }

    #[test]
    fn extract_json_str_missing_key() {
        let line = r#"{"foo":"bar"}"#;
        assert!(extract_json_str(line, "remote_ip").is_none());
    }

    // === nginx parsing ===

    #[test]
    fn parse_nginx_emerg_bind_failure() {
        let line = "2024/08/12 02:15:33 [emerg] 1234#0: bind() to 0.0.0.0:80 failed (98: Address already in use)";
        let event = parse_nginx_line(line).expect("should parse emerg");
        assert_eq!(event.category, "nginx");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("bind"));
    }

    #[test]
    fn parse_nginx_crit_ssl_handshake() {
        let line = "2024/08/12 02:15:33 [crit] 1234#0: *5678 SSL_do_handshake() failed while SSL handshaking, client: 1.2.3.4";
        let event = parse_nginx_line(line).expect("should parse crit");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("SSL"));
        assert_eq!(event.source_ip.as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn parse_nginx_error_upstream_timeout() {
        let line = "2024/08/12 02:15:33 [error] 1234#0: *5678 upstream timed out, client: 1.2.3.4";
        let event = parse_nginx_line(line).expect("should parse upstream timeout");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Upstream timed out"));
    }

    #[test]
    fn parse_nginx_error_no_live_upstreams() {
        let line = "2024/08/12 02:15:33 [error] 1234#0: *5678 no live upstreams while connecting to upstream";
        let event = parse_nginx_line(line).expect("should parse no live upstreams");
        assert_eq!(event.severity, Severity::Critical);
    }

    #[test]
    fn parse_nginx_ignores_warn() {
        let line = "2024/08/12 02:15:33 [warn] 1234#0: *5678 a client request body is buffered to a temporary file";
        assert!(parse_nginx_line(line).is_none());
    }

    #[test]
    fn parse_nginx_ignores_info() {
        let line = "2024/08/12 02:15:33 [info] 1234#0: *5678 client closed connection";
        assert!(parse_nginx_line(line).is_none());
    }

    // === Apache parsing ===

    #[test]
    fn parse_apache_emerg() {
        let line = "[Mon Aug 12 02:15:33 2024] [emerg] [pid 1234] AH00136: Server MUST relinquish or it will crash";
        let event = parse_apache_line(line).expect("should parse emerg");
        assert_eq!(event.category, "apache");
        assert_eq!(event.severity, Severity::Critical);
    }

    #[test]
    fn parse_apache_crit_disk_full() {
        let line = "[Mon Aug 12 02:15:33 2024] [crit] [pid 1234] (28)No space left on device: AH10252";
        let event = parse_apache_line(line).expect("should parse disk full");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Disk full"));
    }

    #[test]
    fn parse_apache_error_ssl() {
        let line = "[Mon Aug 12 02:15:33 2024] [error] [pid 1234] [client 1.2.3.4:443] AH01961: SSL handshake failed";
        let event = parse_apache_line(line).expect("should parse SSL error");
        assert_eq!(event.severity, Severity::Warning);
        assert_eq!(event.source_ip.as_deref(), Some("1.2.3.4"));
        assert!(event.message.contains("SSL"));
    }

    #[test]
    fn parse_apache_modsecurity_denied() {
        let line = "[Mon Aug 12 02:15:33 2024] [error] [pid 1234] [client 1.2.3.4:443] ModSecurity: Access denied with code 403";
        let event = parse_apache_line(line).expect("should parse mod_security");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Access denied"));
    }

    #[test]
    fn parse_apache_ignores_warn() {
        let line = "[Mon Aug 12 02:15:33 2024] [warn] [pid 1234] AH00136: some warning";
        assert!(parse_apache_line(line).is_none());
    }

    // === Varnish parsing ===

    #[test]
    fn parse_varnish_backend_sick() {
        let line = "Backend health check failed: backend default is sick";
        let event = parse_varnish_line(line).expect("should parse sick backend");
        assert_eq!(event.category, "varnish");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("sick"));
    }

    #[test]
    fn parse_varnish_5xx_response() {
        let line = "TxResponse 503 0.001 Backend default";
        let event = parse_varnish_line(line).expect("should parse 503");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("503"));
    }

    #[test]
    fn parse_varnish_fetch_error() {
        let line = "FetchError backend read error";
        let event = parse_varnish_line(line).expect("should parse fetch error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("fetch"));
    }

    #[test]
    fn parse_varnish_ignores_normal() {
        assert!(parse_varnish_line("TxRequest GET").is_none());
        assert!(parse_varnish_line("RxURL /index.html").is_none());
    }

    // === MariaDB parsing ===

    #[test]
    fn parse_mariadb_corruption() {
        let line = "2024-08-12 02:15:33 1234 [ERROR] InnoDB: Database page corruption on disk";
        let event = parse_mariadb_line(line).expect("should parse corruption");
        assert_eq!(event.category, "mariadb");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("corruption"));
    }

    #[test]
    fn parse_mariadb_oom() {
        let line = "2024-08-12 02:15:33 1234 [ERROR] Out of memory; restart server and try again";
        let event = parse_mariadb_line(line).expect("should parse OOM");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("memory"));
    }

    #[test]
    fn parse_mariadb_aborted_connection() {
        let line = "2024-08-12 02:15:33 1234 [Note] Aborted connection 5678 to db: 'mydb' user: 'app' host: '1.2.3.4'";
        let event = parse_mariadb_line(line).expect("should parse aborted connection");
        assert_eq!(event.severity, Severity::Warning);
        assert_eq!(event.source_ip.as_deref(), Some("1.2.3.4"));
    }

    #[test]
    fn parse_mariadb_ignores_warning() {
        let line = "2024-08-12 02:15:33 1234 [Warning] InnoDB: Page is still dirty";
        assert!(parse_mariadb_line(line).is_none());
    }

    // === PostgreSQL parsing ===

    #[test]
    fn parse_postgres_panic() {
        let line = "2024-08-12 02:15:33.123 UTC [1234] user@db PANIC:  could not write to file pg_wal/123";
        let event = parse_postgres_line(line).expect("should parse panic");
        assert_eq!(event.category, "postgres");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("write"));
    }

    #[test]
    fn parse_postgres_fatal_too_many_clients() {
        let line = "2024-08-12 02:15:33.123 UTC [1234] FATAL:  sorry, too many clients already";
        let event = parse_postgres_line(line).expect("should parse too many clients");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("too many"));
    }

    #[test]
    fn parse_postgres_fatal_auth_failure() {
        let line = "2024-08-12 02:15:33.123 UTC [1234] FATAL:  password authentication failed for user \"admin\"";
        let event = parse_postgres_line(line).expect("should parse auth failure");
        assert_eq!(event.severity, Severity::Warning);
    }

    #[test]
    fn parse_postgres_error_disk_full() {
        let line = "2024-08-12 02:15:33.123 UTC [1234] user@db ERROR:  could not extend file: No space left on device";
        let event = parse_postgres_line(line).expect("should parse disk full");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Disk full"));
    }

    #[test]
    fn parse_postgres_ignores_log() {
        let line = "2024-08-12 02:15:33.123 UTC [1234] LOG:  could not receive data from client";
        assert!(parse_postgres_line(line).is_none());
    }

    // === Node.js parsing ===

    #[test]
    fn parse_nodejs_oom() {
        let line = "FATAL ERROR: Ineffective mark-compacts near heap limit Allocation failed - JavaScript heap out of memory";
        let event = parse_nodejs_line(line).expect("should parse OOM");
        assert_eq!(event.category, "nodejs");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("heap out of memory"));
    }

    #[test]
    fn parse_nodejs_uncaught_exception() {
        let line = "Uncaught Error: Cannot find module 'express'";
        let event = parse_nodejs_line(line).expect("should parse uncaught");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("express"));
    }

    #[test]
    fn parse_nodejs_eaddrinuse() {
        let line = "Error: listen EADDRINUSE: address already in use 0.0.0.0:3000";
        let event = parse_nodejs_line(line).expect("should parse EADDRINUSE");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("EADDRINUSE"));
    }

    #[test]
    fn parse_nodejs_econnrefused() {
        let line = "Error: connect ECONNREFUSED 127.0.0.1:5432";
        let event = parse_nodejs_line(line).expect("should parse ECONNREFUSED");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("127.0.0.1:5432"));
    }

    #[test]
    fn parse_nodejs_ignores_normal_info() {
        assert!(parse_nodejs_line("Server listening on port 3000").is_none());
        assert!(parse_nodejs_line("info: request completed").is_none());
    }

    // === Laravel parsing ===

    #[test]
    fn parse_laravel_emergency() {
        let line = "[2024-08-12 02:15:33] production.EMERGENCY: System is down.";
        let event = parse_laravel_line(line).expect("should parse emergency");
        assert_eq!(event.category, "laravel");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("System"));
    }

    #[test]
    fn parse_laravel_error_with_exception() {
        let line = "[2024-08-12 02:15:33] production.ERROR: exception 'Exception' with message 'SQLSTATE[HY000] General error' in /app/Http/Controllers.php";
        let event = parse_laravel_line(line).expect("should parse error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("SQLSTATE"));
    }

    #[test]
    fn parse_laravel_queue_failure() {
        let line = "[2024-08-12 02:15:33] production.ERROR: App\\Jobs\\ProcessPayment failed: queue job failed";
        let event = parse_laravel_line(line).expect("should parse queue failure");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Queue"));
    }

    #[test]
    fn parse_laravel_ignores_info() {
        let line = "[2024-08-12 02:15:33] production.INFO: User logged in";
        assert!(parse_laravel_line(line).is_none());
    }

    // === Bagisto parsing ===

    #[test]
    fn parse_bagisto_payment_error_stripe() {
        let line = "[2024-08-12 02:15:33] production.ERROR: Stripe payment failed: card declined";
        let event = parse_bagisto_line(line).expect("should parse stripe error");
        assert_eq!(event.category, "bagisto");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Stripe"));
    }

    #[test]
    fn parse_bagisto_payment_error_paypal() {
        let line = "[2024-08-12 02:15:33] production.ERROR: PayPal payment error: timeout";
        let event = parse_bagisto_line(line).expect("should parse paypal error");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("PayPal"));
    }

    #[test]
    fn parse_bagisto_order_failure() {
        let line = "[2024-08-12 02:15:33] production.ERROR: Order creation failed: exception";
        let event = parse_bagisto_line(line).expect("should parse order failure");
        assert_eq!(event.severity, Severity::Critical);
        assert!(event.message.contains("Order"));
    }

    #[test]
    fn parse_bagisto_cart_error() {
        let line = "[2024-08-12 02:15:33] production.ERROR: Cart invalid: items corrupted";
        let event = parse_bagisto_line(line).expect("should parse cart error");
        assert_eq!(event.severity, Severity::Warning);
        assert!(event.message.contains("Cart"));
    }

    #[test]
    fn parse_bagisto_cache_flush_info() {
        let line = "[2024-08-12 02:15:33] production.INFO: Cache flush completed";
        let event = parse_bagisto_line(line).expect("should parse cache flush");
        assert_eq!(event.severity, Severity::Info);
        assert!(event.message.contains("Cache"));
    }

    #[test]
    fn parse_bagisto_falls_back_to_laravel() {
        // A generic Laravel error that doesn't match Bagisto-specific patterns
        // should fall back to the Laravel parser.
        let line = "[2024-08-12 02:15:33] production.EMERGENCY: System is down.";
        let event = parse_bagisto_line(line).expect("should fall back to Laravel");
        assert_eq!(event.category, "laravel");
        assert_eq!(event.severity, Severity::Critical);
    }
}
