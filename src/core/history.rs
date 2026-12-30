//! Scrollback persistence -- saves/loads per-tab message history as JSONL files.
//!
//! History files live in `~/.nirc/history/`.  Each file is named
//! `<sanitised tab-id>.log` (e.g. `IRC_#nirc.log`).  The first line is a
//! comment bearing the original tab id (`# tab_id: IRC:#nirc`); subsequent
//! lines are JSON-serialised `ChatMessage` objects (one per line).

use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use std::fs;
use std::io::{BufRead, BufWriter, Write};
use std::path::PathBuf;
use tracing::{debug, warn};

fn history_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("nirc")
        .join("history")
}

fn sanitise(tab_id: &str) -> String {
    tab_id.replace([':', '/', '\\'], "_").replace('\0', "")
}

fn history_path(tab_id: &str) -> PathBuf {
    history_dir().join(format!("{}.log", sanitise(tab_id)))
}

fn ensure_dir() {
    let _ = fs::create_dir_all(history_dir());
}

pub fn save_tab(tab_id: &str, messages: &[ChatMessage], max_scrollback: usize) {
    let start = messages.len().saturating_sub(max_scrollback);
    let to_save = &messages[start..];
    if to_save.is_empty() {
        return;
    }
    ensure_dir();
    let path = history_path(tab_id);
    // Written beside the old file and then swapped in, so that a crash or a
    // full disk never costs the history that was there.
    let tmp = path.with_extension("tmp");
    match fs::File::create(&tmp) {
        Ok(file) => {
            let mut w = BufWriter::new(file);
            let _ = writeln!(w, "# tab_id: {}", tab_id);
            for msg in to_save {
                match serde_json::to_string(msg) {
                    Ok(line) => { let _ = writeln!(w, "{}", line); }
                    Err(e) => { warn!(%e, tab_id, "Failed to serialise message for history"); }
                }
            }
            if let Err(e) = w.flush().and_then(|()| fs::rename(&tmp, &path)) {
                warn!(%e, path = %path.display(), "Failed to write history file");
                let _ = fs::remove_file(&tmp);
                return;
            }
            debug!(path = %path.display(), count = to_save.len(), "Saved scrollback");
        }
        Err(e) => { warn!(%e, path = %path.display(), "Failed to create history file"); }
    }
}

pub fn load_tab(path: &std::path::Path, max_scrollback: usize) -> Option<(String, Vec<ChatMessage>)> {
    let file = fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);
    let mut lines = reader.lines();
    let header = lines.next().and_then(|r| r.ok())?;
    let tab_id = header.strip_prefix("# tab_id: ")?.to_owned();
    let mut messages: Vec<ChatMessage> = Vec::new();
    for line_result in lines {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => { warn!(%e, path = %path.display(), "Error reading history line"); continue; }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') { continue; }
        match serde_json::from_str::<ChatMessage>(trimmed) {
            Ok(msg) => messages.push(msg),
            Err(e) => { warn!(%e, path = %path.display(), "Failed to parse history line"); }
        }
    }
    if messages.len() > max_scrollback {
        let start = messages.len() - max_scrollback;
        messages = messages[start..].to_vec();
    }
    debug!(path = %path.display(), tab_id = %tab_id, count = messages.len(), "Loaded scrollback");
    Some((tab_id, messages))
}

/// Newest message saved per window, so that quiet windows are not rewritten.
pub type Saved = std::collections::HashMap<String, String>;

pub fn save_all(app: &crate::core::app::App, max_scrollback: usize, saved: &mut Saved) {
    for i in 0..app.tab_count() {
        if let Some(tab) = app.tab_at(i) {
            let Some(last) = tab.messages().last() else { continue };
            if saved.get(&tab.id) == Some(&last.id) { continue; }
            save_tab(&tab.id, tab.messages(), max_scrollback);
            saved.insert(tab.id.clone(), last.id.clone());
        }
    }
}

fn protocol_from_tag(tag: &str) -> Option<ProtocolType> {
    match tag {
        "IRC" => Some(ProtocolType::Irc),
        #[cfg(feature = "matrix")]
        "Mtx" => Some(ProtocolType::Matrix),
        #[cfg(feature = "adc")]
        "ADC" => Some(ProtocolType::Adc),
        #[cfg(feature = "discord")]
        "Dsc" => Some(ProtocolType::Discord),
        #[cfg(feature = "stoat")]
        "Sto" => Some(ProtocolType::Stoat),
        #[cfg(feature = "dcts")]
        "Dct" => Some(ProtocolType::Dcts),
        // Unknown tags (protocols this build lacks) load into the Status tab.
        _ => None,
    }
}

pub fn load_all(max_scrollback: usize) -> Vec<(String, ProtocolType, String, Vec<ChatMessage>)> {
    let dir = history_dir();
    if !dir.exists() { return Vec::new(); }
    let mut results = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().map(|ext| ext == "log").unwrap_or(false) {
                if let Some((tid, messages)) = load_tab(&path, max_scrollback) {
                    // Clone to avoid borrow conflict (split_once borrows tid).
                    let tid_clone = tid.clone();
                    if let Some((proto_tag, source)) = tid_clone.split_once(':') {
                        if let Some(protocol) = protocol_from_tag(proto_tag) {
                            results.push((tid, protocol, source.to_owned(), messages));
                        }
                    }
                }
            }
        }
    }
    results
}
