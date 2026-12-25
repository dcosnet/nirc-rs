//! IRC DCC SEND file transfers.
//!
//! The CTCP handshake is `DCC SEND <filename> <ip> <port> <size>`, where
//! `<ip>` is an IPv4 address as a 32-bit integer and `<filename>` may be
//! quoted when it contains spaces. The sender listens; the receiver connects
//! to `<ip>:<port>`, reads the file and acknowledges with the running byte
//! count as a 4-byte big-endian integer (truncated to 32 bits, as every DCC
//! client does for files over 4 GiB).
//!
//! Reverse ("passive") DCC, where the sender advertises port 0, and DCC
//! RESUME are not supported: offers using them are reported and refused.
//!
//! Both directions run as their own task and report through [`DccEvent`].
//! A receive writes to `<name>.part` and renames it once the declared size
//! has arrived; it never overwrites an existing file.

use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedSender;

/// How long an outgoing offer waits for the peer to connect.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a receive waits for the TCP connection to the sender.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long either side waits on a stalled socket before giving up.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Minimum gap between progress events for one transfer.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const CHUNK: usize = 64 * 1024;
/// Longest file name accepted from a peer, in bytes.
const MAX_NAME: usize = 200;

/// Events from DCC tasks to the transfer list in the UI.
#[derive(Debug, Clone)]
pub enum DccEvent {
    /// A peer offered a file. `id` is what `/acceptfile` takes.
    IncomingOffer { id: String, sender: String, filename: String, size: u64 },
    /// We offered a file; the peer has not connected yet.
    Offered { id: String, nick: String, addr: SocketAddr },
    /// The data connection is up.
    Started { id: String },
    Progress { id: String, bytes: u64 },
    Complete { id: String, path: PathBuf, sha256: String, bytes: u64 },
    Failed { id: String, error: String },
}

/// A parsed `DCC SEND` offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DccSendOffer {
    pub filename: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    /// Declared size; 0 when the sender did not state one.
    pub size: u64,
}

/// Parse the body of a `DCC SEND` CTCP (without the `\x01` delimiters).
///
/// Accepts quoted file names (`DCC SEND "my file.txt" 3232235777 5000 12`).
pub fn parse_dcc_send(text: &str) -> Option<DccSendOffer> {
    let text = text.trim();
    let mut words = text.splitn(3, ' ');
    let (dcc, send, rest) = (words.next()?, words.next()?, words.next()?);
    if !dcc.eq_ignore_ascii_case("DCC") || !send.eq_ignore_ascii_case("SEND") {
        return None;
    }
    let rest = rest.trim_start();
    let (filename, tail) = match rest.strip_prefix('"') {
        Some(quoted) => {
            let end = quoted.find('"')?;
            (quoted[..end].to_owned(), &quoted[end + 1..])
        }
        None => {
            let end = rest.find(' ')?;
            (rest[..end].to_owned(), &rest[end..])
        }
    };
    let mut nums = tail.split_whitespace();
    let ip = Ipv4Addr::from(nums.next()?.parse::<u32>().ok()?);
    let port = nums.next()?.parse::<u16>().ok()?;
    let size = nums.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (!filename.is_empty()).then_some(DccSendOffer { filename, ip, port, size })
}

/// The CTCP body for an outgoing offer (without the `\x01` delimiters).
pub fn format_dcc_send(filename: &str, ip: Ipv4Addr, port: u16, size: u64) -> String {
    let name = if filename.contains(' ') { format!("\"{}\"", filename.replace('"', "'")) } else { filename.to_owned() };
    format!("DCC SEND {name} {} {port} {size}", u32::from(ip))
}

/// Reduce a peer-supplied file name to a safe single path component.
///
/// Keeps the last path segment, replaces control characters, drops leading
/// dots (no hidden files, no `..`) and caps the length. `None` when nothing
/// usable is left.
pub fn sanitize_filename(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base.chars().map(|c| if c.is_control() { '_' } else { c }).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let mut out = String::new();
    for c in cleaned.chars() {
        if out.len() + c.len_utf8() > MAX_NAME { break; }
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

/// `dir/name`, or `dir/name.1`, `dir/name.2`, … before the extension,
/// whichever (with its `.part`) does not exist yet.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let free = |p: &Path| !p.exists() && !part_path(p).exists();
    let first = dir.join(name);
    if free(&first) { return first; }
    (1u32..)
        .map(|n| dir.join(format!("{stem}.{n}{ext}")))
        .find(|p| free(p))
        .unwrap_or(first)
}

pub fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Throttles progress events to one per [`PROGRESS_EVERY`].
struct Progress<'a> {
    id: &'a str,
    events: &'a UnboundedSender<DccEvent>,
    last: Instant,
}

impl Progress<'_> {
    fn tick(&mut self, bytes: u64) {
        if self.last.elapsed() >= PROGRESS_EVERY {
            self.last = Instant::now();
            let _ = self.events.send(DccEvent::Progress { id: self.id.to_owned(), bytes });
        }
    }
}

async fn idle<T>(fut: impl std::future::Future<Output = std::io::Result<T>>) -> anyhow::Result<T> {
    Ok(tokio::time::timeout(IDLE_TIMEOUT, fut).await.map_err(|_| anyhow::anyhow!("peer stalled"))??)
}

/// Receive one offered file into `dest` (a full path; see [`unique_path`]).
/// Returns the SHA-256 (hex) and byte count.
pub async fn receive(id: &str, addr: SocketAddr, size: u64, dest: &Path, events: &UnboundedSender<DccEvent>) -> anyhow::Result<(String, u64)> {
    let mut sock = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await
        .map_err(|_| anyhow::anyhow!("no answer from {addr}"))??;
    let _ = events.send(DccEvent::Started { id: id.to_owned() });
    let part = part_path(dest);
    let result = receive_into(&mut sock, id, size, &part, events).await;
    match result {
        Ok(done) => {
            tokio::fs::rename(&part, dest).await?;
            Ok(done)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(e)
        }
    }
}

async fn receive_into(sock: &mut TcpStream, id: &str, size: u64, part: &Path, events: &UnboundedSender<DccEvent>) -> anyhow::Result<(String, u64)> {
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(part).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut total: u64 = 0;
    let mut progress = Progress { id, events, last: Instant::now() };
    loop {
        if size > 0 && total == size { break; }
        let n = idle(sock.read(&mut buf)).await?;
        if n == 0 {
            anyhow::ensure!(size == 0, "connection closed after {total} of {size} bytes");
            break;
        }
        total += n as u64;
        anyhow::ensure!(size == 0 || total <= size, "peer sent more than the {size} bytes it offered");
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        // The acknowledgement is the running count, truncated to 32 bits.
        idle(sock.write_all(&(total as u32).to_be_bytes())).await?;
        progress.tick(total);
    }
    file.sync_all().await?;
    Ok((hex(&hasher.finalize()), total))
}

/// Serve one outgoing offer: wait for the peer on `listener`, then stream
/// `path`. Returns the SHA-256 (hex) and byte count.
pub async fn serve(id: &str, listener: TcpListener, path: &Path, events: &UnboundedSender<DccEvent>) -> anyhow::Result<(String, u64)> {
    let (sock, peer) = tokio::time::timeout(ACCEPT_TIMEOUT, listener.accept()).await
        .map_err(|_| anyhow::anyhow!("the peer did not connect within {}s", ACCEPT_TIMEOUT.as_secs()))??;
    // One connection per offer: stop listening as soon as the peer is in.
    drop(listener);
    tracing::debug!(%peer, %id, "DCC peer connected");
    let _ = events.send(DccEvent::Started { id: id.to_owned() });
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut sent: u64 = 0;
    let mut progress = Progress { id, events, last: Instant::now() };
    let (mut rd, mut wr) = sock.into_split();
    // Acknowledgements are read by their own task so a partly received
    // 4-byte count is never lost; the latest one is published on `acked`.
    let (ack_tx, mut acked) = tokio::sync::watch::channel(0u32);
    let reader = tokio::spawn(async move {
        let mut ack = [0u8; 4];
        while rd.read_exact(&mut ack).await.is_ok() {
            if ack_tx.send(u32::from_be_bytes(ack)).is_err() { break; }
        }
    });
    let streamed: anyhow::Result<()> = async {
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 { break; }
            hasher.update(&buf[..n]);
            idle(wr.write_all(&buf[..n])).await?;
            sent += n as u64;
            progress.tick(sent);
        }
        idle(wr.flush()).await?;
        // Wait for the final acknowledgement; a peer that hangs up after
        // reading everything (the ack task ends) also counts as done.
        let last = sent as u32;
        match tokio::time::timeout(IDLE_TIMEOUT, acked.wait_for(|a| *a == last)).await {
            Ok(_) => Ok(()),
            Err(_) => anyhow::bail!("no final acknowledgement from the peer"),
        }
    }.await;
    reader.abort();
    streamed?;
    Ok((hex(&hasher.finalize()), sent))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_and_quoted() {
        let o = parse_dcc_send("DCC SEND file.txt 2130706433 1234 5678").unwrap();
        assert_eq!(o, DccSendOffer { filename: "file.txt".into(), ip: Ipv4Addr::LOCALHOST, port: 1234, size: 5678 });
        let q = parse_dcc_send("dcc send \"my file.txt\" 2130706433 1234 9").unwrap();
        assert_eq!(q.filename, "my file.txt");
        assert_eq!(q.size, 9);
        assert_eq!(parse_dcc_send("DCC SEND file.txt 2130706433 1234").unwrap().size, 0);
    }

    #[test]
    fn parse_rejects_other_ctcp() {
        assert!(parse_dcc_send("VERSION nirc-rs").is_none());
        assert!(parse_dcc_send("DCC SEND file.txt").is_none());
        assert!(parse_dcc_send("DCC SEND \"unterminated 1 2 3").is_none());
        assert!(parse_dcc_send("DCC CHAT chat 2130706433 1234").is_none());
    }

    #[test]
    fn format_round_trips() {
        let body = format_dcc_send("a b.txt", Ipv4Addr::new(10, 0, 0, 2), 4000, 77);
        assert_eq!(body, "DCC SEND \"a b.txt\" 167772162 4000 77");
        let o = parse_dcc_send(&body).unwrap();
        assert_eq!((o.filename.as_str(), o.port, o.size), ("a b.txt", 4000, 77));
    }

    #[test]
    fn sanitize_strips_paths_and_dots() {
        assert_eq!(sanitize_filename("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_filename("C:\\x\\evil.exe").as_deref(), Some("evil.exe"));
        assert_eq!(sanitize_filename(".bashrc").as_deref(), Some("bashrc"));
        assert_eq!(sanitize_filename("a\nb").as_deref(), Some("a_b"));
        assert!(sanitize_filename("..").is_none());
        assert!(sanitize_filename("/").is_none());
        assert!(sanitize_filename(&"x".repeat(500)).unwrap().len() <= MAX_NAME);
    }

    #[test]
    fn unique_path_never_reuses() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_path(dir.path(), "f.tar.gz");
        assert_eq!(first, dir.path().join("f.tar.gz"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(unique_path(dir.path(), "f.tar.gz"), dir.path().join("f.tar.1.gz"));
        std::fs::write(part_path(&dir.path().join("f.tar.1.gz")), b"x").unwrap();
        assert_eq!(unique_path(dir.path(), "f.tar.gz"), dir.path().join("f.tar.2.gz"));
    }

    #[tokio::test]
    async fn loopback_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tx2 = tx.clone();
        let sender = tokio::spawn(async move { serve("s", listener, &src, &tx2).await });
        let dest = dir.path().join("out.bin");
        let (hash, n) = receive("r", addr, data.len() as u64, &dest, &tx).await.unwrap();
        let (shash, sn) = sender.await.unwrap().unwrap();
        assert_eq!((n, sn), (data.len() as u64, data.len() as u64));
        assert_eq!(hash, shash);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(!part_path(&dest).exists());
        drop(tx);
        let mut started = 0;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, DccEvent::Started { .. }) { started += 1; }
        }
        assert_eq!(started, 2);
    }

    #[tokio::test]
    async fn short_transfer_fails_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"only ten b").await.unwrap();
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let dest = dir.path().join("short.bin");
        let err = receive("r", addr, 100, &dest, &tx).await.unwrap_err();
        assert!(err.to_string().contains("10 of 100"), "{err}");
        assert!(!dest.exists() && !part_path(&dest).exists());
    }
}
