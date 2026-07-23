//! Yamux multiplexing layer — Phase 9.

use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use tracing::{debug, error, info};
use yamux::{Connection, Mode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelType {
    Protocol,
    FileTransfer,
    Control,
}

#[derive(Debug)]
pub enum MuxCommand {
    OpenStream {
        channel_type: ChannelType,
        reply: oneshot::Sender<anyhow::Result<MuxStreamHandle>>,
    },
    CloseStream { stream_id: StreamId },
    Shutdown,
}

/// A handle to an individual multiplexed stream.
///
/// The inner stream is a [`tokio_util::compat::Compat`] wrapper around
/// [`yamux::Stream`], providing `tokio::io` traits.
#[derive(Debug)]
pub struct MuxStreamHandle {
    pub stream_id: StreamId,
    pub channel_type: ChannelType,
    pub stream: Arc<Mutex<tokio_util::compat::Compat<yamux::Stream>>>,
}

impl MuxStreamHandle {
    pub async fn read_data(&self, buf: &mut Vec<u8>) -> anyhow::Result<usize> {
        use tokio::io::AsyncReadExt;
        let mut stream = self.stream.lock().await;
        buf.clear();
        let mut tmp = [0u8; 8192];
        let n = stream.read(&mut tmp).await?;
        buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }
    pub async fn write_data(&self, data: &[u8]) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut stream = self.stream.lock().await;
        stream.write_all(data).await?;
        stream.flush().await?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct MuxConfig {
    pub remote_addr: String,
    pub max_frame_size: usize,
    pub window_size: u32,
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            remote_addr: "127.0.0.1:0".to_owned(),
            max_frame_size: 65536,
            window_size: 262144,
        }
    }
}

pub async fn create_mux_session(config: MuxConfig) -> anyhow::Result<mpsc::Sender<MuxCommand>> {
    let tcp = TcpStream::connect(&config.remote_addr).await?;
    let yamux_config = yamux::Config::default();
    // TcpStream implements tokio::io; .compat() converts to futures::io for yamux.
    let conn: Connection<_> = Connection::new(tcp.compat(), yamux_config, Mode::Client);
    let conn = Arc::new(Mutex::new(conn));
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<MuxCommand>(32);
    info!(addr = %config.remote_addr, "Yamux session established");
    tokio::spawn(async move {
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(MuxCommand::OpenStream { channel_type, reply }) => {
                            let result = {
                                let mut c = conn.lock().await;
                                futures::future::poll_fn(|cx| c.poll_new_outbound(cx))
                                    .await
                                    .map_err(|e| anyhow::anyhow!("open_stream: {e}"))
                            };
                            match result {
                                Ok(stream) => {
                                    let sid = StreamId(stream.id().val());
                                    debug!(?channel_type, ?sid, "Opened mux stream");
                                    let _ = reply.send(Ok(MuxStreamHandle {
                                        stream_id: sid,
                                        channel_type,
                                        stream: Arc::new(Mutex::new(stream.compat())),
                                    }));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                        Some(MuxCommand::CloseStream { stream_id }) => {
                            debug!(?stream_id, "Close stream");
                        }
                        Some(MuxCommand::Shutdown) | None => {
                            info!("Yamux session shutting down");
                            break;
                        }
                    }
                }
            }
        }
    });
    Ok(cmd_tx)
}

pub async fn create_mux_listener(listen_addr: &str) -> anyhow::Result<mpsc::Sender<MuxCommand>> {
    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    info!(%listen_addr, "Yamux listener started");
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<MuxCommand>(32);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accept = listener.accept() => {
                    match accept {
                        Ok((tcp, addr)) => {
                            info!(%addr, "New yamux connection");
                            let cfg = yamux::Config::default();
                            let mut conn: Connection<_> =
                                Connection::new(tcp.compat(), cfg, Mode::Server);
                            tokio::spawn(async move {
                                loop {
                                    match futures::future::poll_fn(|cx| conn.poll_next_inbound(cx)).await {
                                        Some(Ok(_stream)) => {
                                            debug!("Accepted mux stream");
                                        }
                                        Some(Err(e)) => {
                                            error!(%e, "Accept error");
                                            break;
                                        }
                                        None => {
                                            info!("Yamux connection closed");
                                            break;
                                        }
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            error!(%e, "Listen error");
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(MuxCommand::Shutdown) | None => {
                            info!("Yamux listener shutting down");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    });
    Ok(cmd_tx)
}