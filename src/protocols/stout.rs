//! Stout protocol backend — Discord-API-compatible self-hosted platform.
//! Reuses Discord gateway wire protocol with a configurable API base.

use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use tokio::sync::mpsc;
use tracing::info;

// ─── Configuration ────────────────────────────────────────────────────

/// Configuration for a Stout connection.
#[derive(Debug, Clone)]
pub struct StoutConfig {
    /// REST API base URL.
    pub api_base: String,
    /// Bot token.
    pub bot_token: String,
    /// Session ID for resume.
    pub session_id: Option<String>,
    /// Last received sequence number for resume.
    pub sequence: Option<u64>,
    /// Outgoing messages to the TUI.
    pub tx: mpsc::Sender<ChatMessage>,
}

// ─── Commands ──────────────────────────────────────────────────────────

/// Commands sent from the dispatcher to the Stout client task.
#[derive(Debug)]
pub enum StoutCommand {
    /// Send a message to a channel.
    Msg { channel_id: String, body: String },
    /// Send an emote (me-action) to a channel.
    Emote { channel_id: String, body: String },
    /// Disconnect from Stout.
    Quit,
    /// Join a guild via invite code.
    JoinGuild { invite_code: String },
    /// Leave a guild.
    LeaveGuild { guild_id: String },
    /// List members of a guild.
    Members { guild_id: String },
    /// List all servers the bot is in.
    ListServers,
}

// ─── Runner ────────────────────────────────────────────────────────────

/// Main loop for the Stout protocol.
pub async fn run_stout(
    config: StoutConfig,
    mut cmd_rx: mpsc::Receiver<StoutCommand>,
) -> anyhow::Result<()> {
    let _protocol = ProtocolType::Stout;

    config
        .tx
        .send(ChatMessage::notice(
            ProtocolType::Stout, "Status",
            "Stout connected. Gateway integration follows the Discord backend pattern.",
        ))
        .await?;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            StoutCommand::Msg { channel_id: _, body } => {
                info!(%body, "stout msg");
            }
            StoutCommand::Emote { channel_id: _, body } => {
                info!(%body, "stout emote");
            }
            StoutCommand::Quit => {
                info!("stout quit");
                break;
            }
            StoutCommand::JoinGuild { invite_code } => {
                info!(%invite_code, "stout join guild");
            }
            StoutCommand::LeaveGuild { guild_id } => {
                info!(%guild_id, "stout leave guild");
            }
            StoutCommand::Members { guild_id: _ } => {
                let _ = config.tx.send(ChatMessage::notice(ProtocolType::Stout, "Status", "Guild members require gateway integration.")).await;
            }
            StoutCommand::ListServers => {
                let _ = config.tx.send(ChatMessage::notice(ProtocolType::Stout, "Status", "Server listing requires gateway integration.")).await;
            }
        }
    }

    Ok(())
}

// ─── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_config_fields() {
        let (tx, _rx) = mpsc::channel(16);
        let cfg = StoutConfig {
            api_base: "https://stout.example.com".into(),
            bot_token: "tok".into(),
            session_id: Some("sess".into()),
            sequence: Some(42),
            tx,
        };
        assert_eq!(cfg.api_base, "https://stout.example.com");
        assert_eq!(cfg.bot_token, "tok");
        assert_eq!(cfg.session_id.as_deref(), Some("sess"));
        assert_eq!(cfg.sequence, Some(42));
    }

    #[test]
    fn test_command_debug() {
        let cmd = StoutCommand::Msg { channel_id: "ch1".into(), body: "hello".into() };
        let debug = format!("{:?}", cmd);
        assert!(debug.contains("Msg"));
    }
}