//! File transfer infrastructure — Phase 14.
//! TransferManager and FileTransfer record types.

use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use crate::engine::mux::StreamId;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;
use tokio::sync::mpsc;

pub mod engine;
#[allow(unused_imports)]
pub use engine::{TransferHeader, TransferProgress, TransferResult, format_progress_bar, receive_file, send_file};

/// Generate a new unique transfer ID.
pub fn new_transfer_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!("xfer-{:x}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos())
}

pub type TransferId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection { Send, Receive }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferState { Pending, Active, Complete, Failed, Cancelled }

#[derive(Debug, Clone)]
pub struct FileTransfer {
    pub id: TransferId, pub direction: TransferDirection, pub state: TransferState,
    pub protocol: ProtocolType, pub peer: String, pub filename: String,
    pub local_path: std::path::PathBuf, pub file_size: u64, pub bytes_transferred: u64,
    pub sha256: Option<String>, pub stream_id: Option<StreamId>,
    pub started_at: Option<DateTime<Utc>>, pub finished_at: Option<DateTime<Utc>>, pub error: Option<String>,
}

impl FileTransfer {
    pub fn new_send(protocol: ProtocolType, peer: &str, filepath: &Path, tx: &mpsc::Sender<ChatMessage>) -> anyhow::Result<(Self, TransferId)> {
        let filename = filepath.file_name().and_then(|n| n.to_str()).unwrap_or("unknown").to_owned();
        let local_path = std::fs::canonicalize(filepath)?;
        let file_size = std::fs::metadata(&local_path)?.len();
        let id = new_transfer_id();
        let transfer = Self { id: id.clone(), direction: TransferDirection::Send, state: TransferState::Pending, protocol, peer: peer.to_owned(), filename, local_path, file_size, bytes_transferred: 0, sha256: None, stream_id: None, started_at: None, finished_at: None, error: None };
        let _ = tx.try_send(ChatMessage::notice(protocol, peer, &format!("Transfer queued: {} ({}B)", transfer.filename, file_size)));
        Ok((transfer, id))
    }
    pub fn compute_hash(path: &Path) -> anyhow::Result<String> {
        let mut f = std::fs::File::open(path)?; let mut h = Sha256::new(); std::io::copy(&mut f, &mut h)?;
        Ok(format!("{:x}", h.finalize()))
    }
    pub fn progress_percent(&self) -> f64 { if self.file_size == 0 { 0.0 } else { (self.bytes_transferred as f64 / self.file_size as f64) * 100.0 } }
    pub fn progress_str(&self) -> String {
        let p = self.progress_percent(); let icon = match self.state { TransferState::Pending=>"⏳",TransferState::Active=>"▶",TransferState::Complete=>"✓",TransferState::Failed=>"✗",TransferState::Cancelled=>"⊘" };
        format!("{icon} {p:.1}% ({}/{}) {}", human_bytes(self.bytes_transferred), human_bytes(self.file_size), self.filename)
    }
    pub fn eta_secs(&self) -> Option<f64> {
        if self.state != TransferState::Active || self.bytes_transferred == 0 { return None; }
        let started = self.started_at?; let elapsed = (Utc::now() - started).num_seconds() as f64; if elapsed <= 0.0 { return None; }
        Some((self.file_size - self.bytes_transferred) as f64 / (self.bytes_transferred as f64 / elapsed))
    }
}

fn human_bytes(b: u64) -> String {
    if b >= 1_073_741_824 { format!("{:.2} GiB", b as f64 / 1_073_741_824.0) }
    else if b >= 1_048_576 { format!("{:.2} MiB", b as f64 / 1_048_576.0) }
    else if b >= 1024 { format!("{:.2} KiB", b as f64 / 1024.0) }
    else { format!("{b} B") }
}

/// Compact bandwidth + active-transfer summary suitable for the TUI's
/// top-right corner display. Computed by [`TransferManager::summary`]
/// by sampling `bytes_transferred` over time.
///
/// The summary is intended to fit in roughly 30 display columns:
///   `↓1.2MB/s ↑0.5MB/s file.zip 45%`
///
/// When there are no active transfers, all fields are zero/empty and the
/// TUI falls back to displaying the client name ("nirc") instead.
#[derive(Debug, Clone, Default)]
pub struct TransferSummary {
    /// Aggregate download rate across all active Receive transfers, in bytes/sec.
    pub total_dl_bps: f64,
    /// Aggregate upload rate across all active Send transfers, in bytes/sec.
    pub total_ul_bps: f64,
    /// Filename of the transfer currently moving the most data (highest bps).
    /// Empty when no transfers are active.
    pub top_filename: String,
    /// Progress percentage (0.0–100.0) of the top transfer.
    pub top_pct: f64,
    /// Number of active downloads (Receive direction, Active or Pending state).
    pub active_downloads: usize,
    /// Number of active uploads (Send direction, Active or Pending state).
    pub active_uploads: usize,
}

impl TransferSummary {
    /// True when there are no active transfers — caller should fall back
    /// to displaying the client name instead of the bandwidth line.
    pub fn is_empty(&self) -> bool {
        self.active_downloads == 0 && self.active_uploads == 0
    }

    /// Format the download rate as a compact human-readable string.
    /// Examples: `0 B/s`, `1.2 KiB/s`, `4.5 MiB/s`.
    pub fn fmt_dl_rate(&self) -> String {
        format!("{}/s", human_bytes(self.total_dl_bps as u64))
    }

    /// Format the upload rate as a compact human-readable string.
    pub fn fmt_ul_rate(&self) -> String {
        format!("{}/s", human_bytes(self.total_ul_bps as u64))
    }
}

pub struct TransferManager {
    transfers: DashMap<TransferId, FileTransfer>,
    tx: mpsc::Sender<ChatMessage>,
    /// Per-transfer rate sampling state: (last_bytes, last_sample_time).
    /// Used by `summary()` to compute bytes/sec by comparing the current
    /// `bytes_transferred` to the previous sample. Entries are removed
    /// when the corresponding transfer leaves the Active state.
    rate_samples: DashMap<TransferId, (u64, Instant)>,
}

// DashMap doesn't implement Clone directly; we use Arc internally in practice.
// For testing convenience, provide a method to get a handle sharing the same map.
impl TransferManager {
    pub fn new(tx: mpsc::Sender<ChatMessage>) -> Self {
        Self {
            transfers: DashMap::new(),
            tx,
            rate_samples: DashMap::new(),
        }
    }
    /// Get a clone-like handle for sharing across tasks (in real usage, wrap in Arc).
    pub fn clone_ref(&self) -> Self {
        Self {
            transfers: self.transfers.clone(),
            tx: self.tx.clone(),
            rate_samples: self.rate_samples.clone(),
        }
    }
    pub fn queue_send(&self, protocol: ProtocolType, peer: &str, filepath: &Path) -> anyhow::Result<TransferId> {
        let (transfer, id) = FileTransfer::new_send(protocol, peer, filepath, &self.tx)?;
        self.transfers.insert(id.clone(), transfer); Ok(id)
    }
    pub fn queue_receive(&self, id: TransferId, protocol: ProtocolType, peer: &str, filename: &str, size: u64, save_path: &Path) {
        let id_for_struct = id.clone();
        self.transfers.insert(id, FileTransfer { id: id_for_struct, direction: TransferDirection::Receive, state: TransferState::Pending, protocol, peer: peer.to_owned(), filename: filename.to_owned(), local_path: save_path.to_path_buf(), file_size: size, bytes_transferred: 0, sha256: None, stream_id: None, started_at: None, finished_at: None, error: None });
    }
    pub fn get(&self, id: &TransferId) -> Option<FileTransfer> { self.transfers.get(id).map(|r| r.clone()) }
    pub fn update_state(&self, id: &TransferId, state: TransferState) {
        if let Some(mut t) = self.transfers.get_mut(id) {
            t.state = state;
            if matches!(state, TransferState::Active) && t.started_at.is_none() { t.started_at = Some(Utc::now()); }
            if matches!(state, TransferState::Complete | TransferState::Failed | TransferState::Cancelled) {
                t.finished_at = Some(Utc::now());
                // Clean up rate-sampling state — we won't sample a finished
                // transfer again, and leaving stale entries would leak
                // memory on long-running sessions with many transfers.
                drop(t);
                self.rate_samples.remove(id);
            }
        }
    }
    pub fn update_progress(&self, id: &TransferId, bytes: u64) { if let Some(mut t) = self.transfers.get_mut(id) { t.bytes_transferred = bytes; } }
    pub fn cancel(&self, id: &TransferId) -> bool { self.update_state(id, TransferState::Cancelled); true }
    pub fn list_all(&self) -> Vec<FileTransfer> { self.transfers.iter().map(|r| r.clone()).collect() }
    pub fn list_active(&self) -> Vec<FileTransfer> { self.transfers.iter().filter(|r| matches!(r.value().state, TransferState::Active | TransferState::Pending)).map(|r| r.clone()).collect() }
    /// Get the top N downloads (Receive direction) sorted by progress descending.
    pub fn top_downloads(&self, n: usize) -> Vec<FileTransfer> {
        let mut dl: Vec<FileTransfer> = self.transfers.iter()
            .filter(|r| r.value().direction == TransferDirection::Receive
                && matches!(r.value().state, TransferState::Active | TransferState::Pending))
            .map(|r| r.clone())
            .collect();
        dl.sort_by(|a, b| b.bytes_transferred.cmp(&a.bytes_transferred));
        dl.truncate(n);
        dl
    }
    /// Get the top N uploads (Send direction) sorted by progress descending.
    pub fn top_uploads(&self, n: usize) -> Vec<FileTransfer> {
        let mut ul: Vec<FileTransfer> = self.transfers.iter()
            .filter(|r| r.value().direction == TransferDirection::Send
                && matches!(r.value().state, TransferState::Active | TransferState::Pending))
            .map(|r| r.clone())
            .collect();
        ul.sort_by(|a, b| b.bytes_transferred.cmp(&a.bytes_transferred));
        ul.truncate(n);
        ul
    }
    /// Get total active transfer counts (downloads, uploads).
    pub fn transfer_counts(&self) -> (usize, usize) {
        let (mut dl, mut ul) = (0usize, 0usize);
        for r in self.transfers.iter() {
            if matches!(r.value().state, TransferState::Active | TransferState::Pending) {
                match r.value().direction {
                    TransferDirection::Receive => dl += 1,
                    TransferDirection::Send => ul += 1,
                }
            }
        }
        (dl, ul)
    }
    pub fn remove(&self, id: &TransferId) -> bool {
        if let Some(t) = self.transfers.get(id) { if matches!(t.state, TransferState::Complete | TransferState::Failed | TransferState::Cancelled) { drop(t); self.transfers.remove(id); self.rate_samples.remove(id); return true; } }
        false
    }

    /// Compute a bandwidth + active-transfer summary by sampling current
    /// `bytes_transferred` against the previous sample (stored in
    /// `rate_samples`). The first call for a given transfer records its
    /// baseline and returns 0 bps; subsequent calls compute the delta
    /// over the elapsed time.
    ///
    /// This is the data source for the TUI's top-right bandwidth monitor
    /// (replacing the static "nirc" label). It's cheap to call (one
    /// DashMap iteration + one update per active transfer) and intended
    /// to be invoked once per render frame.
    pub fn summary(&self) -> TransferSummary {
        let now = Instant::now();
        let mut total_dl_bps: f64 = 0.0;
        let mut total_ul_bps: f64 = 0.0;
        let mut top_bps: f64 = 0.0;
        let mut top_filename = String::new();
        let mut top_pct: f64 = 0.0;
        let (mut dl_count, mut ul_count) = (0usize, 0usize);

        for entry in self.transfers.iter() {
            let t = entry.value();
            if !matches!(t.state, TransferState::Active | TransferState::Pending) {
                continue;
            }
            match t.direction {
                TransferDirection::Receive => dl_count += 1,
                TransferDirection::Send => ul_count += 1,
            }
            // Compute instantaneous rate from the previous sample.
            let prev = self.rate_samples.get(&t.id).map(|r| *r);
            let bps = match prev {
                Some((prev_bytes, prev_time)) => {
                    let dt = now.duration_since(prev_time).as_secs_f64();
                    if dt > 0.0 {
                        let db = t.bytes_transferred.saturating_sub(prev_bytes) as f64;
                        db / dt
                    } else {
                        0.0
                    }
                }
                None => 0.0,  // First sample — no rate yet.
            };
            // Update the sample for next time.
            self.rate_samples.insert(t.id.clone(), (t.bytes_transferred, now));
            match t.direction {
                TransferDirection::Receive => total_dl_bps += bps,
                TransferDirection::Send => total_ul_bps += bps,
            }
            // Track the top transfer by bps (most active file).
            if bps > top_bps {
                top_bps = bps;
                top_filename = t.filename.clone();
                top_pct = t.progress_percent();
            }
        }

        TransferSummary {
            total_dl_bps,
            total_ul_bps,
            top_filename,
            top_pct,
            active_downloads: dl_count,
            active_uploads: ul_count,
        }
    }
}


