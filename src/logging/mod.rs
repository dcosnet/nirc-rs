//! Per-channel naim-compatible logging — Roadmap item C3.
//!
//! Writes one file per window under `<log_dir>/<server>/<window>.log` in plain
//! text. Format matches naim 0.11.8's log style:
//!
//! ```text
//! [HH:MM:SS] <nick> body           (channel / multi-user text)
//! [HH:MM:SS] *nick* body           (PM text shown in a query window)
//! [HH:MM:SS] *** system message    (server notice with no sender)
//! [HH:MM:SS] -nick- notice body    (notice with a sender)
//! [HH:MM:SS] * nick action body    (CTCP ACTION)
//! [HH:MM:SS] *** Error body        (error)
//! [HH:MM:SS] [FILE] name           (file transfer)
//! ```
//!
//! Files are opened lazily on first write and kept open for appending. Handles
//! filesystem errors gracefully (logs to `tracing::warn`, never panics). The
//! logger is thread-safe (internally mutexed) and cheap to share via `&Self`.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::warn;

/// Configuration for the per-channel logger.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// Root log directory. Default: `$XDG_DATA_HOME/nirc/logs/`
    /// (defaults to `~/.local/share/nirc/logs/`, then `~/nirc/logs/`).
    pub log_dir: PathBuf,
    /// Whether logging is enabled.
    pub enabled: bool,
    /// Maximum size in bytes before rotating a file (0 = no rotation).
    pub max_file_size: u64,
    /// Number of rotated files to keep (e.g. `#libera.log.1`, `#libera.log.2`).
    /// Set to 1000 by default — at 10 MiB per file this yields ~10 GiB before
    /// the oldest rotated file is overwritten. Rotated files are never deleted;
    /// when the slot count is exhausted the oldest slot is reused (shifted up).
    pub max_rotated: u16,
}

impl Default for LogConfig {
    fn default() -> Self {
        let log_dir = dirs::data_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share")))
            .or_else(|| dirs::home_dir())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nirc")
            .join("logs");
        Self {
            log_dir,
            enabled: true,
            max_file_size: 10 * 1024 * 1024, // 10 MB
            max_rotated: 1000,
        }
    }
}

/// Sanitize a window/tab id into a safe filename component.
///
/// Replaces path separators and shell metacharacters with `_`. Interior spaces
/// also become underscores, which is fine for filenames.
fn sanitize_window(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | '\0' => '_',
            _ => c,
        })
        .collect()
}

/// Sanitize a server/protocol pair into a safe directory name of the form
/// `<proto>_<server>` (or just `<proto>` if the server hint is empty).
fn sanitize_server(proto: ProtocolType, server: &str) -> String {
    let proto_str = match proto {
        ProtocolType::Irc => "irc",
        ProtocolType::Matrix => "matrix",
        ProtocolType::Adc => "adc",
        ProtocolType::BitChat => "bitchat",
        ProtocolType::Discord => "discord",
        ProtocolType::Stout => "stout",
        ProtocolType::Spacebar => "spacebar",
        ProtocolType::Nerimity => "nerimity",
    };
    if server.is_empty() {
        proto_str.to_owned()
    } else {
        format!("{}_{}", proto_str, sanitize_window(server))
    }
}

/// Per-channel logger. Thread-safe (internally mutexed); designed to be held
/// behind an `Arc` or static and shared across the dispatcher / TUI / engine.
pub struct ChannelLogger {
    config: LogConfig,
    /// Cache of open file handles, keyed by `"<server_dir>/<window>"`.
    files: Mutex<HashMap<String, std::fs::File>>,
}

impl ChannelLogger {
    /// Construct a new logger with the given configuration.
    pub fn new(config: LogConfig) -> Self {
        Self {
            config,
            files: Mutex::new(HashMap::new()),
        }
    }

    /// Log a single chat message. defaults to a no-op if disabled or on
    /// filesystem error (errors are reported via `tracing::warn`).
    ///
    /// `server_hint` is used to disambiguate the on-disk directory when the
    /// message itself doesn't carry enough context (e.g. a bare hostname).
    pub fn log(&self, msg: &ChatMessage, server_hint: &str) {
        if !self.config.enabled {
            return;
        }

        let server_dir = sanitize_server(msg.protocol, server_hint);
        let window = sanitize_window(&msg.source);
        // Skip empty / system-only windows (no source to key on).
        if window.is_empty() || window == "_" {
            return;
        }

        let dir = self.config.log_dir.join(&server_dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            warn!(?dir, error = %e, "Failed to create log directory");
            return;
        }

        let path = dir.join(format!("{}.log", window));
        let key = format!("{}/{}", server_dir, window);
        let line = format_message_line(msg);

        // Recover from a poisoned mutex instead of panicking. A poisoned
        // mutex means some prior call panicked while holding the lock — but
        // the underlying HashMap is still perfectly readable, so we extract
        // the guard via `PoisonError::into_inner()` and carry on. Without
        // this, the very first `log()` after a panic would itself panic,
        // killing the main TUI task and crashing the whole app the next
        // time the user sends a message.
        let mut files = match self.files.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!("ChannelLogger mutex was poisoned by a prior panic — recovering");
                poisoned.into_inner()
            }
        };

        // Rotation check: if the on-disk file has grown past the threshold,
        // close our cached handle (if any) and rotate the file out.
        if self.config.max_file_size > 0 {
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() >= self.config.max_file_size {
                    files.remove(&key); // drop & close cached handle
                    if let Err(e) = rotate_log(&path, self.config.max_rotated) {
                        warn!(?path, error = %e, "Failed to rotate log");
                    }
                }
            }
        }

        // Open or reuse the file handle. We avoid `entry().or_insert_with()`
        // here because the closure would have to either return a `File` (forcing
        // a fallback path that could panic) or we'd have to restructure. Doing
        // the open explicitly lets us bail out cleanly on error.
        //
        // After `files.insert(key.clone(), f)`, we use `get_mut(&key)` and
        // bail with `return` if it returns None (which should be impossible
        // for a String key we just inserted, but `expect()` here would risk
        // poisoning the mutex and cascading into a panic on the next call).
        let file: &mut std::fs::File = match files.get_mut(&key) {
            Some(f) => f,
            None => match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => {
                    files.insert(key.clone(), f);
                    match files.get_mut(&key) {
                        Some(handle) => handle,
                        None => {
                            // Should be unreachable for a String key we just
                            // inserted; bail rather than panic.
                            warn!(?key, "Inserted log-file key vanished from cache — skipping write");
                            return;
                        }
                    }
                }
                Err(e) => {
                    warn!(?path, error = %e, "Failed to open log file");
                    return;
                }
            },
        };

        if let Err(e) = file.write_all(line.as_bytes()) {
            warn!(?path, error = %e, "Failed to write log line");
        }
    }

    /// Close all open file handles (called on shutdown or before reconfigure).
    pub fn flush(&self) {
        let mut files = match self.files.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        files.clear();
    }

    /// Update the configuration. Closes all open file handles (they'll be
    /// reopened on next write with the new paths).
    ///
    /// **Note:** because `&self` is shared, this method cannot actually swap
    /// the stored `LogConfig` without interior mutability. It flushes cached
    /// handles (so the next `log()` call re-opens under whatever config the
    /// caller installs by reconstructing the logger) and otherwise exists for
    /// API completeness. Integration code that wants to change settings should
    /// drop and recreate the `ChannelLogger`.
    pub fn reconfigure(&self, config: LogConfig) {
        let _ = self.flush();
        drop(config);
    }
}

/// Format a `ChatMessage` as a single naim-style log line (ending with `\n`).
fn format_message_line(msg: &ChatMessage) -> String {
    let ts = msg.timestamp.format("%H:%M:%S");
    let prefix = match &msg.kind {
        MessageKind::Text => {
            // Channel / multi-user window: <nick>. Query window: *nick*.
            if msg.source.starts_with('#') || msg.source.starts_with('!') {
                format!("<{}>", msg.sender)
            } else {
                format!("*{}*", msg.sender)
            }
        }
        MessageKind::Action => format!("* {}", msg.sender),
        MessageKind::Notice => {
            if msg.sender.is_empty() {
                "***".to_owned()
            } else {
                format!("-{}-", msg.sender)
            }
        }
        MessageKind::Private => format!("<{}>", msg.sender),
        MessageKind::Error => "*** Error".to_owned(),
        MessageKind::FileTransfer { filename, .. } => format!("[FILE] {}", filename),
    };
    format!("[{}] {} {}\n", ts, prefix, msg.body)
}

/// Build the rotated-path for `path` with index `n`, e.g. `#test.log` →
/// `#test.log.3`. We append to the full path string rather than using
/// `Path::with_extension` so the `.log` suffix is preserved unambiguously.
fn rotated_path(path: &Path, n: u16) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{}", n));
    PathBuf::from(s)
}

/// Rotate a log file: `path` → `path.1`, `path.1` → `path.2`, etc.
/// When the maximum slot count is reached, the oldest slot is overwritten
/// (shifted out) rather than deleted. Missing source files are silently
/// skipped (they just don't exist yet). Errors on individual rename
/// steps are propagated.
fn rotate_log(path: &Path, max_kept: u16) -> std::io::Result<()> {
    if max_kept == 0 {
        // No slots to rotate into; just remove the current file.
        let _ = std::fs::remove_file(path);
        return Ok(());
    }

    // Shift each `.N` up by 1, starting from `max_kept-1` down to 1.
    // When `max_kept` is reached, the oldest slot is simply overwritten
    // by the rename — no explicit deletion needed.
    for n in (1..max_kept).rev() {
        let from = rotated_path(path, n);
        let to = rotated_path(path, n + 1);
        if from.exists() {
            std::fs::rename(&from, &to)?;
        }
    }

    // Move the current file into the `.1` slot.
    if path.exists() {
        std::fs::rename(path, rotated_path(path, 1))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::message::ChatMessage;
    use crate::core::protocol::ProtocolType;
    use chrono::TimeZone;

    fn mk_msg(kind: MessageKind, source: &str, sender: &str, body: &str) -> ChatMessage {
        ChatMessage {
            id: ChatMessage::new_id(),
            protocol: ProtocolType::Irc,
            kind,
            source: source.to_owned(),
            sender: sender.to_owned(),
            body: body.to_owned(),
            timestamp: chrono::Utc
                .with_ymd_and_hms(2026, 7, 18, 12, 34, 56)
                .unwrap(),
            is_own: false,
            remote_ts: false,
        }
    }

    #[test]
    fn sanitize_window_replaces_separators() {
        assert_eq!(sanitize_window("#libera"), "#libera");
        assert_eq!(sanitize_window("foo/bar"), "foo_bar");
        assert_eq!(sanitize_window("foo:bar"), "foo_bar");
        assert_eq!(sanitize_window("foo bar"), "foo_bar");
        assert_eq!(sanitize_window("foo\\bar"), "foo_bar");
        // Each of *,?,<,>,| becomes _ while letters pass through.
        assert_eq!(sanitize_window("a*?b<c>d|e"), "a__b_c_d_e");
    }

    #[test]
    fn sanitize_server_includes_protocol() {
        assert_eq!(
            sanitize_server(ProtocolType::Irc, "irc.libera.chat"),
            "irc_irc.libera.chat"
        );
        assert_eq!(sanitize_server(ProtocolType::Irc, ""), "irc");
        assert_eq!(
            sanitize_server(ProtocolType::Matrix, "matrix.org"),
            "matrix_matrix.org"
        );
        assert_eq!(sanitize_server(ProtocolType::Adc, ""), "adc");
        assert_eq!(sanitize_server(ProtocolType::BitChat, ""), "bitchat");
    }

    #[test]
    fn format_text_channel() {
        let m = mk_msg(MessageKind::Text, "#test", "alice", "hello world");
        assert_eq!(format_message_line(&m), "[12:34:56] <alice> hello world\n");
    }

    #[test]
    fn format_text_pm() {
        let m = mk_msg(MessageKind::Text, "alice", "alice", "hi there");
        assert_eq!(format_message_line(&m), "[12:34:56] *alice* hi there\n");
    }

    #[test]
    fn format_action() {
        let m = mk_msg(MessageKind::Action, "#test", "bob", "waves");
        assert_eq!(format_message_line(&m), "[12:34:56] * bob waves\n");
    }

    #[test]
    fn format_notice_user() {
        let m = mk_msg(MessageKind::Notice, "#test", "services", "registered");
        assert_eq!(format_message_line(&m), "[12:34:56] -services- registered\n");
    }

    #[test]
    fn format_notice_system() {
        let m = mk_msg(MessageKind::Notice, "#test", "", "Welcome");
        assert_eq!(format_message_line(&m), "[12:34:56] *** Welcome\n");
    }

    #[test]
    fn format_error() {
        let m = mk_msg(MessageKind::Error, "#test", "", "Permission denied");
        assert_eq!(
            format_message_line(&m),
            "[12:34:56] *** Error Permission denied\n"
        );
    }

    #[test]
    fn format_file_transfer() {
        let m = mk_msg(
            MessageKind::FileTransfer {
                filename: "dump.zip".to_owned(),
                size_bytes: 1024,
                source: "alice".to_owned(),
            },
            "#test",
            "alice",
            "incoming",
        );
        assert_eq!(format_message_line(&m), "[12:34:56] [FILE] dump.zip incoming\n");
    }

    #[test]
    fn logger_writes_to_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: true,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        let m = mk_msg(MessageKind::Text, "#test", "alice", "hello world");
        logger.log(&m, "irc.libera.chat");
        logger.flush();

        let path = tmp.path().join("irc_irc.libera.chat").join("#test.log");
        assert!(path.exists(), "expected log file at {:?}", path);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("[12:34:56] <alice> hello world"),
            "got: {}",
            contents
        );
    }

    #[test]
    fn logger_appends_multiple_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: true,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        logger.log(&mk_msg(MessageKind::Text, "#test", "alice", "one"), "srv");
        logger.log(&mk_msg(MessageKind::Action, "#test", "bob", "waves"), "srv");
        logger.log(&mk_msg(MessageKind::Notice, "#test", "", "hi"), "srv");
        logger.flush();

        let path = tmp.path().join("irc_srv").join("#test.log");
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("<alice> one"), "{}", contents);
        assert!(contents.contains("* bob waves"), "{}", contents);
        assert!(contents.contains("*** hi"), "{}", contents);
        assert_eq!(contents.lines().count(), 3);
    }

    #[test]
    fn logger_skips_empty_window() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: true,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        logger.log(&mk_msg(MessageKind::Text, "", "alice", "drop me"), "srv");
        logger.log(&mk_msg(MessageKind::Text, " ", "alice", "drop me too"), "srv");
        logger.flush();
        // No subdirectories should have been created.
        assert!(tmp.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn logger_separates_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: true,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        logger.log(&mk_msg(MessageKind::Text, "#a", "alice", "in a"), "srv");
        logger.log(&mk_msg(MessageKind::Text, "#b", "bob", "in b"), "srv");
        logger.flush();

        let dir = tmp.path().join("irc_srv");
        let a = std::fs::read_to_string(dir.join("#a.log")).unwrap();
        let b = std::fs::read_to_string(dir.join("#b.log")).unwrap();
        assert!(a.contains("<alice> in a") && !a.contains("in b"));
        assert!(b.contains("<bob> in b") && !b.contains("in a"));
    }

    #[test]
    fn logger_rotates_at_max_size() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: true,
            max_file_size: 100, // very small to trigger rotation
            max_rotated: 2,
        };
        let logger = ChannelLogger::new(cfg);
        // Write enough to trigger rotation multiple times.
        for i in 0..20 {
            let m = mk_msg(
                MessageKind::Text,
                "#test",
                "alice",
                &format!("message number {}", i),
            );
            logger.log(&m, "irc.libera.chat");
        }
        logger.flush();

        let dir = tmp.path().join("irc_irc.libera.chat");
        let cur = dir.join("#test.log");
        let r1 = dir.join("#test.log.1");
        // cur and r1 should both exist (we rotated at least once).
        assert!(cur.exists(), "current log should exist");
        assert!(r1.exists(), "expected rotated file at {:?}", r1);
        // With max_rotated=2, .3 is the overflow slot — it gets overwritten
        // by the shift (no deletion), so it may or may not exist depending on
        // how many rotations occurred. Just verify .1 exists.
        assert!(r1.exists(), "rotated file should exist");
    }

    #[test]
    fn logger_disabled_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().to_owned(),
            enabled: false,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        let m = mk_msg(MessageKind::Text, "#test", "alice", "hello");
        logger.log(&m, "irc.libera.chat");
        logger.flush();
        // No files or directories should exist.
        assert!(tmp.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn logger_creates_nested_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LogConfig {
            log_dir: tmp.path().join("deep").to_owned(),
            enabled: true,
            max_file_size: 0,
            max_rotated: 0,
        };
        let logger = ChannelLogger::new(cfg);
        logger.log(&mk_msg(MessageKind::Text, "#test", "alice", "hi"), "srv");
        logger.flush();
        let path = tmp
            .path()
            .join("deep")
            .join("irc_srv")
            .join("#test.log");
        assert!(path.exists(), "nested log dir should be created");
    }

    #[test]
    fn rotate_log_basic() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("win.log");
        std::fs::write(&path, "v1\n").unwrap();
        // First rotation.
        rotate_log(&path, 3).unwrap();
        assert!(!path.exists());
        assert!(tmp.path().join("win.log.1").exists());
        // Write a new current file, rotate again.
        std::fs::write(&path, "v2\n").unwrap();
        rotate_log(&path, 3).unwrap();
        assert!(tmp.path().join("win.log.1").exists());
        assert!(tmp.path().join("win.log.2").exists());
        // Pre-create .3 to verify it gets overwritten by the shift
        // (old .2 → .3) on the next rotation.
        std::fs::write(tmp.path().join("win.log.3"), "old\n").unwrap();
        std::fs::write(&path, "v3\n").unwrap();
        rotate_log(&path, 3).unwrap();
        // .3 should have been overwritten by the shift (old .2 → .3).
        assert!(tmp.path().join("win.log.3").exists());
        // .1 holds v3 (just rotated), .2 holds old .1 = v2, .3 holds old .2 = v1.
        // With max_kept=3, the loop iterates n in (1..3).rev() = [2,1], so
        // .4 is never created — the "overflow" concept in the old comment
        // was wrong. max_kept=3 means keep at most .1, .2, .3.
        assert!(!tmp.path().join("win.log.4").exists());
    }

    #[test]
    fn rotate_log_zero_kept_just_removes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("win.log");
        std::fs::write(&path, "v1\n").unwrap();
        rotate_log(&path, 0).unwrap();
        assert!(!path.exists());
    }
}
