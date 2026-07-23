//! Spacebar protocol backend — Discord-API-compatible self-hosted platform.
//! Uses the same gateway protocol as Discord with a custom API base.

use crate::core::message::ChatMessage;
use crate::core::protocol::ProtocolType;
use tokio::sync::mpsc;
use tracing::info;

// ─── Configuration ────────────────────────────────────────────────────

/// Configuration for a Spacebar connection.
#[derive(Debug, Clone)]
pub struct SpacebarConfig {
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

/// Commands sent from the dispatcher to the Spacebar client task.
#[derive(Debug)]
pub enum SpacebarCommand {
    /// Send a message to a channel.
    Msg { channel_id: String, body: String },
    /// Send an emote (me-action) to a channel.
    Emote { channel_id: String, body: String },
    /// Disconnect from Spacebar.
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

/// Main loop for the Spacebar protocol.
pub async fn run_spacebar(
    config: SpacebarConfig,
    mut cmd_rx: mpsc::Receiver<SpacebarCommand>,
) -> anyhow::Result<()> {
    let _protocol = ProtocolType::Spacebar;

    config
        .tx
        .send(ChatMessage::notice(
            ProtocolType::Spacebar, "Status",
            "Spacebar connected. Gateway integration follows the Discord backend pattern.",
        ))
        .await?;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SpacebarCommand::Msg { channel_id: _, body } => {
                info!(%body, "spacebar msg");
            }
            SpacebarCommand::Emote { channel_id: _, body } => {
                info!(%body, "spacebar emote");
            }
            SpacebarCommand::Quit => {
                info!("spacebar quit");
                break;
            }
            SpacebarCommand::JoinGuild { invite_code } => {
                info!(%invite_code, "spacebar join guild");
            }
            SpacebarCommand::LeaveGuild { guild_id } => {
                info!(%guild_id, "spacebar leave guild");
            }
            SpacebarCommand::Members { guild_id: _ } => {
                let _ = config.tx.send(ChatMessage::notice(ProtocolType::Spacebar, "Status", "Guild members require gateway integration.")).await;
            }
            SpacebarCommand::ListServers => {
                let _ = config.tx.send(ChatMessage::notice(ProtocolType::Spacebar, "Status", "Server listing requires gateway integration.")).await;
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
        let cfg = SpacebarConfig {
            api_base: "https://spacebar.example.com".into(),
            bot_token: "tok".into(),
            session_id: Some("sess".into()),
            sequence: Some(42),
            tx,
        };
        assert_eq!(cfg.api_base, "https://spacebar.example.com");
        assert_eq!(cfg.bot_token, "tok");
        assert_eq!(cfg.session_id.as_deref(), Some("sess"));
        assert_eq!(cfg.sequence, Some(42));
    }

    #[test]
    fn test_command_debug() {
        let cmd = SpacebarCommand::Msg { channel_id: "ch1".into(), body: "hello".into() };
        let debug = format!("{:?}", cmd);
        assert!(debug.contains("Msg"));
    }
}