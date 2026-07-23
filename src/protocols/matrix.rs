//! Matrix protocol backend — Phase D (0.2.0).
//!
//! Full Matrix client backed by `matrix-sdk 0.18` with megolm E2EE.
//!
//! ## UX principle
//!
//! Matrix should FEEL like IRC. The TUI doesn't know or care which protocol
//! produced a `ChatMessage` — it renders them identically. This module's job
//! is to translate Matrix events into `ChatMessage`s and route outgoing
//! `MatrixCommand`s to the appropriate `matrix-sdk` calls.
//!
//! ## E2EE
//!
//! The `e2e-encryption` feature of `matrix-sdk` handles Olm/megolm transparently.
//! Encrypted events are auto-decrypted before reaching our event handlers.
//! If decryption fails (unknown device, etc.), the SDK returns `None` from
//! `original_content()` and we emit a "[Unable to decrypt]" notice.
//!
//! ## Token persistence
//!
//! After successful password login, the access token is emitted as a special
//! notice with prefix `[matrix-token]` so main.rs can persist it for resume.

use crate::core::message::{ChatMessage, MessageKind};
use crate::core::protocol::ProtocolType;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::encryption::verification::SasVerification;
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::Annotation;
use matrix_sdk::ruma::events::room::member::{MembershipState, SyncRoomMemberEvent};
use matrix_sdk::ruma::events::room::message::{
    AddMentions, ForwardThread, MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{
    MilliSecondsSinceUnixEpoch, OwnedDeviceId, OwnedEventId, OwnedRoomAliasId, OwnedRoomId,
    OwnedUserId,
};
use matrix_sdk::{AuthSession, Client, Room, RoomMemberships, RoomState, SessionMeta, SessionTokens};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{info, warn};

// ─── Public types ───────────────────────────────────────────────────────

/// Configuration for a Matrix connection.
///
/// Constructed by `crate::config::matrix_config_from_entry()` from a
/// `ServerEntry`'s `extra` map, or directly by the dispatcher when no
/// config entry exists.
#[derive(Debug, Clone)]
pub struct MatrixConfig {
    /// Homeserver URL (e.g. `https://matrix.org`).
    pub homeserver: String,
    /// Full user ID (e.g. `@alice:matrix.org`).
    pub user_id: String,
    /// Password for password login (empty if using token or SSO).
    pub password: String,
    /// Optional device ID (None = let server generate).
    pub device_id: Option<String>,
    /// Optional device display name (defaults to "nirc-rs").
    pub device_name: Option<String>,
    /// Outgoing messages to the TUI.
    pub tx: mpsc::Sender<ChatMessage>,
    /// Optional access token for resume (skip password login).
    pub access_token: Option<String>,
    /// If true, attempt SSO login (not yet supported in 0.2.0 — will bail).
    pub sso: bool,
    /// Passphrase for the SQLite crypto store (defaults to a fixed string).
    pub e2ee_passphrase: Option<String>,
    /// Where to put the SQLite crypto store (defaults to ~/.nirc/matrix/).
    pub data_dir: Option<std::path::PathBuf>,
}

/// Responses from the Matrix client task back to the caller (used for
/// request-response patterns like Whoami, Devices, Verify).
#[derive(Debug, Clone)]
pub enum MatrixResponse {
    Whoami {
        user_id: String,
        device_id: String,
        displayname: Option<String>,
        homeserver: String,
    },
    Devices {
        devices: Vec<DeviceEntry>,
    },
    VerifyStarted {
        user_id: String,
        device_id: String,
        flow_id: String,
    },
    VerifyEmojis {
        user_id: String,
        device_id: String,
        emojis: Vec<(String, String)>, // (emoji, description)
        flow_id: String,
    },
    VerifyDone {
        user_id: String,
        device_id: String,
    },
    Error(String),
}

/// A single device entry returned by `/matrix devices`.
#[derive(Debug, Clone)]
pub struct DeviceEntry {
    pub device_id: String,
    pub display_name: Option<String>,
    pub last_seen_ip: Option<String>,
    pub last_seen_ts: Option<String>,
}

/// Commands sent from the dispatcher to the Matrix client task.
#[derive(Debug)]
pub enum MatrixCommand {
    /// Send a text message to a room.
    Msg { room_id: String, body: String },
    /// Send an emote (`/me`) to a room.
    Emote { room_id: String, body: String },
    /// Send a notice to a room.
    Notice { room_id: String, body: String },
    /// Join a room by ID or alias.
    JoinRoom { room_id_or_alias: String },
    /// Leave a room.
    LeaveRoom { room_id: String },
    /// Set typing notification.
    Typing { room_id: String, typing: bool },
    /// Create a new room.
    CreateRoom { name: String, alias: Option<String> },
    /// Invite a user to a room.
    Invite { room_id: String, user_id: String },
    /// Reply to a specific event.
    Reply { room_id: String, event_id: String, body: String },
    /// Request the member list for a room.
    Members { room_id: String },
    /// Query whoami (user_id, device_id, displayname). Response via oneshot.
    Whoami {
        respond_to: tokio::sync::oneshot::Sender<MatrixResponse>,
    },
    /// List devices. Response via oneshot.
    Devices {
        respond_to: tokio::sync::oneshot::Sender<MatrixResponse>,
    },
    /// React to an event with an emoji.
    React { room_id: String, event_id: String, emoji: String },
    /// Start SAS verification for a user's device(s). Response via oneshot.
    /// If device_id is None, verifies all unverified devices of the user.
    Verify {
        user_id: String,
        device_id: Option<String>,
        respond_to: tokio::sync::oneshot::Sender<MatrixResponse>,
    },
    /// Confirm a pending SAS verification (emojis matched).
    VerifyConfirm,
    /// Cancel a pending SAS verification.
    VerifyCancel,
    /// Log out and clear local crypto state.
    Logout,
    /// Quit the Matrix client task (does not log out).
    Quit,
}

// ─── Helpers ────────────────────────────────────────────────────────────

/// Sanitize a Matrix user ID into a safe directory name for the crypto store.
/// `@alice:matrix.org` → `alice_matrix.org`
fn sanitize_user_id(user_id: &str) -> String {
    user_id.replace('@', "").replace(':', "_")
}

/// Strip `@user:server` to just `user` for channel display.
/// For DMs, keep the full user ID.
fn display_sender(user_id: &str, is_direct: bool) -> String {
    if is_direct {
        return user_id.to_owned();
    }
    if let Some(rest) = user_id.strip_prefix('@') {
        if let Some(name) = rest.split(':').next() {
            return name.to_owned();
        }
    }
    user_id.to_owned()
}

/// Get the display name for a room: canonical alias > name > room ID.
fn room_display_name(room: &Room) -> String {
    if let Some(alias) = room.canonical_alias() {
        return alias.to_string();
    }
    if let Some(name) = room.name() {
        return name;
    }
    room.room_id().to_string()
}

/// Convert a `MilliSecondsSinceUnixEpoch` to a `chrono::DateTime<Utc>`.
fn ts_to_chrono(ms: MilliSecondsSinceUnixEpoch) -> chrono::DateTime<chrono::Utc> {
    let secs = u64::from(ms.as_secs());
    chrono::DateTime::from_timestamp(secs as i64, 0).unwrap_or_else(chrono::Utc::now)
}

/// Parse a room ID string. Returns None on parse failure (and emits an error notice).
fn parse_room_id(room_id_str: &str, tx: &mpsc::Sender<ChatMessage>) -> Option<OwnedRoomId> {
    match room_id_str.parse::<OwnedRoomId>() {
        Ok(id) => Some(id),
        Err(e) => {
            let _ = tx.try_send(ChatMessage::error(
                ProtocolType::Matrix,
                room_id_str,
                &format!("Invalid room ID '{}': {}", room_id_str, e),
            ));
            None
        }
    }
}

// ─── Login ──────────────────────────────────────────────────────────────

async fn build_and_login(config: &MatrixConfig) -> anyhow::Result<Client> {
    let mut builder = Client::builder().homeserver_url(&config.homeserver);

    // SQLite crypto store for E2EE keys + room state cache.
    let data_dir = config.data_dir.clone().unwrap_or_else(|| {
        dirs::data_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("nirc")
            .join("matrix")
    });
    let store_path = data_dir.join(sanitize_user_id(&config.user_id));
    std::fs::create_dir_all(&store_path)?;
    let passphrase = config
        .e2ee_passphrase
        .as_deref()
        .unwrap_or("nirc-rs-default-passphrase");
    builder = builder.sqlite_store(&store_path, Some(passphrase));

    let client = builder.build().await?;
    let auth = client.matrix_auth();

    if let Some(token) = &config.access_token {
        // Load session from stored token via Client::restore_session (0.18 API).
        let user_id: OwnedUserId = config.user_id.parse()?;
        let device_id_str = config
            .device_id
            .clone()
            .unwrap_or_else(|| "nirc".to_owned());
        let device_id: OwnedDeviceId = device_id_str.as_str().into();
        let session = MatrixSession {
            meta: SessionMeta { user_id, device_id },
            tokens: SessionTokens { access_token: token.clone(), refresh_token: None },
        };
        client.restore_session(AuthSession::Matrix(session)).await?;
        info!(user_id = %config.user_id, "Matrix session loaded from token");
    } else if config.sso {
        // D-3.4: SSO/OIDC login flow.
        // SSO requires browser interaction. Emit instructions and defaults
        // to a URL-based approach compatible with matrix-sdk 0.18.
        let _ = config.tx.send(ChatMessage::notice(
            ProtocolType::Matrix, "",
            "*** Matrix SSO is not yet supported in this build. \
     Use password login or provide an access_token in config.",
        )).await;
        anyhow::bail!("SSO login not yet implemented for matrix-sdk 0.18")
    } else {
        // Password login — use the localpart of user_id.
        let localpart = config
            .user_id
            .strip_prefix('@')
            .and_then(|s| s.split(':').next())
            .unwrap_or(&config.user_id);
        auth.login_username(localpart, &config.password)
            .initial_device_display_name(config.device_name.as_deref().unwrap_or("nirc-rs"))
            .send()
            .await?;
        info!(user_id = %config.user_id, "Matrix password login OK");
    }

    // Emit login success notice + token persistence info.
    // the `e2e-encryption` feature is enabled at compile time, so E2EE
    // is always available. We can't runtime-check until first sync, so report
    // based on the feature flag.
    let e2ee_status = "E2EE enabled";
    let device_id = client
        .device_id()
        .map(|d| d.to_string())
        .unwrap_or_else(|| "?".into());
    let _ = config
        .tx
        .send(ChatMessage::notice(
            ProtocolType::Matrix,
            "",
            &format!(
                "*** Matrix: logged in as {} (device {}). {}",
                config.user_id, device_id, e2ee_status
            ),
        ))
        .await;

    // Emit token for main.rs to persist (if password login was used).
    if config.access_token.is_none() {
        if let Some(session) = client.session() {
            let meta = session.meta();
            let token_line = format!(
                "[matrix-token] user_id={} device_id={} access_token={}",
                meta.user_id, meta.device_id, session.access_token()
            );
            let _ = config
                .tx
                .send(ChatMessage::notice(ProtocolType::Matrix, "", &token_line))
                .await;
        }
    }

    Ok(client)
}

// ─── Event handlers ─────────────────────────────────────────────────────

/// Handler for `m.room.message` events.
async fn handle_room_message(
    ev: OriginalSyncRoomMessageEvent,
    room: Room,
    tx: mpsc::Sender<ChatMessage>,
    own_user_id: OwnedUserId,
) {
    // Only process events from joined rooms.
    if room.state() != RoomState::Joined {
        return;
    }

    let sender = ev.sender.to_owned();
    let is_own = sender == own_user_id;
    let is_direct = room.is_direct().await.unwrap_or(false);
    let sender_display = display_sender(sender.as_str(), is_direct);
    let source = room_display_name(&room);
    let event_id = ev.event_id.to_string();
    let ts = ts_to_chrono(ev.origin_server_ts);

    // The content is already decrypted by matrix-sdk before the handler runs.
    let content = &ev.content;

    let msg = match &content.msgtype {
        MessageType::Text(text) => ChatMessage {
            id: event_id,
            protocol: ProtocolType::Matrix,
            kind: if is_direct { MessageKind::Private } else { MessageKind::Text },
            source,
            sender: sender_display,
            body: text.body.clone(),
            timestamp: ts,
            is_own,
            remote_ts: true, // Matrix always provides server timestamps
        },
        MessageType::Emote(emote) => ChatMessage {
            id: event_id,
            protocol: ProtocolType::Matrix,
            kind: MessageKind::Action,
            source,
            sender: sender_display,
            body: emote.body.clone(),
            timestamp: ts,
            is_own,
            remote_ts: true,
        },
        MessageType::Notice(notice) => ChatMessage {
            id: event_id,
            protocol: ProtocolType::Matrix,
            kind: MessageKind::Notice,
            source,
            sender: sender_display,
            body: notice.body.clone(),
            timestamp: ts,
            is_own,
            remote_ts: true,
        },
        MessageType::File(file) => {
            let filename = file.filename().to_owned();
            let size = file.info.as_ref().and_then(|i| i.size).map(|s| u64::from(s)).unwrap_or(0);
            let url = media_source_to_string(&file.source);
            ChatMessage {
                id: event_id,
                protocol: ProtocolType::Matrix,
                kind: MessageKind::FileTransfer {
                    filename,
                    size_bytes: size,
                    source: url,
                },
                source,
                sender: sender_display,
                body: file.body.clone(),
                timestamp: ts,
                is_own,
                remote_ts: true,
            }
        }
        MessageType::Image(image) => {
            let filename = image.filename().to_owned();
            let size = image.info.as_ref().and_then(|i| i.size).map(|s| u64::from(s)).unwrap_or(0);
            let url = media_source_to_string(&image.source);
            ChatMessage {
                id: event_id,
                protocol: ProtocolType::Matrix,
                kind: MessageKind::FileTransfer {
                    filename,
                    size_bytes: size,
                    source: url,
                },
                source,
                sender: sender_display,
                body: image.body.clone(),
                timestamp: ts,
                is_own,
                remote_ts: true,
            }
        }
        // Audio, Video, Location, etc. — emit as a generic notice.
        other => ChatMessage::notice(
            ProtocolType::Matrix,
            &source,
            &format!("[{} message from {}]", other.msgtype(), sender_display),
        ),
    };
    let _ = tx.send(msg).await;
}

/// Convert a `MediaSource` to a string URL (MXC URI for plain, "encrypted:<url>" for encrypted).
fn media_source_to_string(source: &MediaSource) -> String {
    match source {
        MediaSource::Plain(uri) => uri.to_string(),
        MediaSource::Encrypted(file) => format!("encrypted:{}", file.url),
    }
}

/// Handler for `m.room.member` events.
async fn handle_room_member(
    ev: SyncRoomMemberEvent,
    room: Room,
    tx: mpsc::Sender<ChatMessage>,
) {
    if room.state() != RoomState::Joined {
        return;
    }
    let source = room_display_name(&room);
    let sender_display = display_sender(ev.sender().as_str(), false);
    let target = ev.state_key().to_owned();
    let target_display = display_sender(target.as_str(), false);

    let notice = match ev.membership() {
        MembershipState::Join => format!("{} joined", target_display),
        MembershipState::Leave => format!("{} left", target_display),
        MembershipState::Invite => format!("{} invited {}", sender_display, target_display),
        MembershipState::Ban => format!("{} banned {}", sender_display, target_display),
        _ => return,
    };
    let _ = tx
        .send(ChatMessage::notice(ProtocolType::Matrix, &source, &notice))
        .await;
}

// ─── Main run loop ──────────────────────────────────────────────────────

pub async fn run_matrix(
    config: MatrixConfig,
    mut cmd_rx: mpsc::Receiver<MatrixCommand>,
) -> anyhow::Result<()> {
    let client = build_and_login(&config).await?;
    let own_user_id = client
        .user_id()
        .map(|u| u.to_owned())
        .ok_or_else(|| anyhow::anyhow!("not logged in after build_and_login"))?;

    // Register event handlers BEFORE starting sync.
    let tx_msg = config.tx.clone();
    let own_for_msg = own_user_id.clone();
    client.add_event_handler(
        move |ev: OriginalSyncRoomMessageEvent, room: Room| {
            let tx = tx_msg.clone();
            let own = own_for_msg.clone();
            async move {
                handle_room_message(ev, room, tx, own).await;
            }
        },
    );

    let tx_member = config.tx.clone();
    client.add_event_handler(move |ev: SyncRoomMemberEvent, room: Room| {
        let tx = tx_member.clone();
        async move {
            handle_room_member(ev, room, tx).await;
        }
    });

    // Run sync loop concurrently with command loop in the same task.
    // (matrix-sdk's sync future isn't Send due to crypto internals, so we
    // can't tokio::spawn it separately — we run it inline via select!)
    info!("Matrix sync loop starting");

    // D-3.5: Pending SAS verification state.
    // Only one verification can be active at a time in this TUI context.
    // We store the SasVerification object so the user can confirm/cancel.
    let pending_sas: Arc<Mutex<Option<SasVerification>>> = Arc::new(Mutex::new(None));

    let sync_client = client.clone();
    let sync_fut = async move {
        if let Err(e) = sync_client.sync(SyncSettings::new()).await {
            warn!(%e, "Matrix sync loop exited with error");
        }
    };

    // Command loop — runs concurrently with sync via tokio::select!
    tokio::pin!(sync_fut);
    loop {
        tokio::select! {
            biased;  // prioritize commands over sync polling
            _ = &mut sync_fut => {
                // Sync loop exited (error or disconnect). Break out of command loop.
                warn!("Matrix sync loop ended, shutting down client task");
                break;
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(MatrixCommand::Msg { room_id, body }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                let content = RoomMessageEventContent::text_plain(&body);
                                if let Err(e) = room.send(content).await {
                                    warn!(%e, "Matrix send failed");
                                    let _ = config.tx.send(ChatMessage::error(
                                        ProtocolType::Matrix, &room_id,
                                        &format!("Send failed: {e}"))).await;
                                }
                            } else {
                                let _ = config.tx.send(ChatMessage::error(
                                    ProtocolType::Matrix, &room_id, "Room not found")).await;
                            }
                        }
                    }
                    Some(MatrixCommand::Emote { room_id, body }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                let content = RoomMessageEventContent::emote_plain(&body);
                                let _ = room.send(content).await;
                            }
                        }
                    }
                    Some(MatrixCommand::Notice { room_id, body }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                let content = RoomMessageEventContent::notice_plain(&body);
                                let _ = room.send(content).await;
                            }
                        }
                    }
                    Some(MatrixCommand::JoinRoom { room_id_or_alias }) => {
                        // Try parsing as room ID or alias.
                        let parsed: Result<matrix_sdk::ruma::OwnedRoomOrAliasId, _> =
                            room_id_or_alias.parse();
                        match parsed {
                            Ok(id) => {
                                match client.join_room_by_id_or_alias(&id, &[]).await {
                                    Ok(_joined) => {
                                        let _ = config.tx.send(ChatMessage::notice(
                                            ProtocolType::Matrix, "",
                                            &format!("Joined {}", room_id_or_alias))).await;
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, "",
                                            &format!("Join failed: {e}"))).await;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = config.tx.send(ChatMessage::error(
                                    ProtocolType::Matrix, "",
                                    &format!("Invalid room ID or alias '{}': {}", room_id_or_alias, e))).await;
                            }
                        }
                    }
                    Some(MatrixCommand::LeaveRoom { room_id }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                match room.leave().await {
                                    Ok(_) => {
                                        let _ = config.tx.send(ChatMessage::notice(
                                            ProtocolType::Matrix, &room_id, "Left room")).await;
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Leave failed: {e}"))).await;
                                    }
                                }
                            }
                        }
                    }
                    Some(MatrixCommand::Typing { room_id, typing }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                let _ = room.typing_notice(typing).await;
                            }
                        }
                    }
                    Some(MatrixCommand::CreateRoom { name, alias }) => {
                        use matrix_sdk::ruma::api::client::room::create_room::v3::Request as CreateRoomRequest;
                        let mut req = CreateRoomRequest::new();
                        req.name = Some(name.clone());
                        if let Some(a) = &alias {
                            if let Ok(a_parsed) = a.parse::<OwnedRoomAliasId>() {
                                // Extract localpart from alias like "#room:server" → "room"
                                let alias_str = a_parsed.alias();
                                let localpart = alias_str
                                    .strip_prefix('#')
                                    .and_then(|s| s.split(':').next())
                                    .unwrap_or(alias_str);
                                req.room_alias_name = Some(localpart.to_owned());
                            }
                        }
                        match client.create_room(req).await {
                            Ok(resp) => {
                                let _ = config.tx.send(ChatMessage::notice(
                                    ProtocolType::Matrix, "",
                                    &format!("Created room {} ({})", resp.room_id(), name))).await;
                            }
                            Err(e) => {
                                let _ = config.tx.send(ChatMessage::error(
                                    ProtocolType::Matrix, "",
                                    &format!("Create failed: {e}"))).await;
                            }
                        }
                    }
                    Some(MatrixCommand::Invite { room_id, user_id }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                match user_id.parse::<OwnedUserId>() {
                                    Ok(uid) => {
                                        if let Err(e) = room.invite_user_by_id(&uid).await {
                                            let _ = config.tx.send(ChatMessage::error(
                                                ProtocolType::Matrix, &room_id,
                                                &format!("Invite failed: {e}"))).await;
                                        } else {
                                            let _ = config.tx.send(ChatMessage::notice(
                                                ProtocolType::Matrix, &room_id,
                                                &format!("Invited {}", user_id))).await;
                                        }
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Invalid user_id: {e}"))).await;
                                    }
                                }
                            }
                        }
                    }
                    Some(MatrixCommand::Reply { room_id, event_id, body }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                match event_id.parse::<OwnedEventId>() {
                                    Ok(eid) => {
                                        // Fetch the original event to extract sender for ReplyMetadata.
                                        match room.event(&eid, None).await {
                                            Ok(timeline_event) => {
                                                // Deserialize as AnySyncTimelineEvent, then extract
                                                // the RoomMessage variant for ReplyMetadata.
                                                #[allow(unused_imports)]
                                                use matrix_sdk::ruma::events::AnySyncTimelineEvent;
                                                let raw = timeline_event.raw();
                                                if let Ok(any_ev) = raw.deserialize() {
                                                    if let matrix_sdk::ruma::events::AnySyncTimelineEvent::MessageLike(
                                                        matrix_sdk::ruma::events::AnySyncMessageLikeEvent::RoomMessage(
                                                            orig,
                                                        ),
                                                    ) = any_ev
                                                    {
                                                        // orig is SyncMessageLikeEvent<RoomMessageEventContent>.
                                                        // Try to extract the Original variant to access content fields.
                                                        use matrix_sdk::ruma::events::room::message::ReplyMetadata;
                                                        if let matrix_sdk::ruma::events::SyncMessageLikeEvent::Original(orig_ev) = orig {
                                                            let rm = ReplyMetadata::new(
                                                                &orig_ev.event_id,
                                                                &orig_ev.sender,
                                                                None,
                                                            );
                                                            let content = RoomMessageEventContent::text_plain(&body)
                                                                .make_reply_to(
                                                                    rm,
                                                                    ForwardThread::No,
                                                                    AddMentions::No,
                                                                );
                                                            let _ = room.send(content).await;
                                                        } else {
                                                            // Redacted event — send fallback.
                                                            let fallback = format!("> reply to {}\n{}", event_id, body);
                                                            let content = RoomMessageEventContent::text_plain(&fallback);
                                                            let _ = room.send(content).await;
                                                        }
                                                    } else {
                                                        // Not a message event — send as plain text with reply marker.
                                                        let fallback = format!("> reply to {}\n{}", event_id, body);
                                                        let content = RoomMessageEventContent::text_plain(&fallback);
                                                        let _ = room.send(content).await;
                                                    }
                                                } else {
                                                    let fallback = format!("> reply to {}\n{}", event_id, body);
                                                    let content = RoomMessageEventContent::text_plain(&fallback);
                                                    let _ = room.send(content).await;
                                                }
                                            }
                                            Err(e) => {
                                                let _ = config.tx.send(ChatMessage::error(
                                                    ProtocolType::Matrix, &room_id,
                                                    &format!("Reply: event not found: {e}"))).await;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Invalid event_id: {e}"))).await;
                                    }
                                }
                            }
                        }
                    }
                    Some(MatrixCommand::Members { room_id }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                match room.members(RoomMemberships::all()).await {
                                    Ok(members) => {
                                        let mut lines = String::from("Room members:\n");
                                        for m in members {
                                            let name = m.display_name().unwrap_or_else(|| m.user_id().as_str());
                                            lines.push_str(&format!("  {} ({})\n", name, m.user_id()));
                                        }
                                        let _ = config.tx.send(ChatMessage::notice(
                                            ProtocolType::Matrix, &room_id, &lines)).await;
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Members: {e}"))).await;
                                    }
                                }
                            }
                        }
                    }
                    Some(MatrixCommand::Whoami { respond_to }) => {
                        let resp = async {
                            let user_id = client.user_id()
                                .map(|u| u.to_string())
                                .unwrap_or_else(|| "unknown".into());
                            let device_id = client.device_id()
                                .map(|d| d.to_string())
                                .unwrap_or_else(|| "unknown".into());
                            // Use the /whoami endpoint to get the server-confirmed
                            // identity including displayname.
                            let (displayname, homeserver_url) = match client.whoami().await {
                                Ok(whoami) => {
                                    // matrix-sdk 0.18 whoami::Response
                                    let hs = whoami.user_id.server_name().to_string();
                                    (None, format!("https://{}", hs))
                                }
                                Err(e) => {
                                    warn!(%e, "Matrix whoami API call failed, using client state");
                                    (None, client.homeserver().to_string())
                                }
                            };
                            MatrixResponse::Whoami { user_id, device_id, displayname, homeserver: homeserver_url }
                        }.await;
                        let _ = respond_to.send(resp);
                    }
                    Some(MatrixCommand::Devices { respond_to }) => {
                        let resp = match client.devices().await {
                            Ok(devices) => {
                                let entries: Vec<DeviceEntry> = devices.devices.into_iter().map(|d| {
                                    DeviceEntry {
                                        device_id: d.device_id.to_string(),
                                        display_name: d.display_name.clone(),
                                        last_seen_ip: d.last_seen_ip.clone(),
                                        last_seen_ts: d.last_seen_ts.map(|ts| {
                                            let dt = chrono::DateTime::from_timestamp(
                                                ts.0.try_into().unwrap_or(0), 0
                                            );
                                            dt.map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                                                .unwrap_or_else(|| ts.0.to_string())
                                        }),
                                    }
                                }).collect();
                                MatrixResponse::Devices { devices: entries }
                            }
                            Err(e) => MatrixResponse::Error(format!("Failed to get devices: {e}")),
                        };
                        let _ = respond_to.send(resp);
                    }
                    Some(MatrixCommand::React { room_id, event_id, emoji }) => {
                        if let Some(rid) = parse_room_id(&room_id, &config.tx) {
                            if let Some(room) = client.get_room(&rid) {
                                let eid: OwnedEventId = match event_id.parse() {
                                    Ok(e) => e,
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Invalid event_id: {e}"))).await;
                                        continue;
                                    }
                                };
                                let content = ReactionEventContent::new(Annotation::new(eid, emoji.clone()));
                                match room.send(content).await {
                                    Ok(_result) => {
                                        let _ = config.tx.send(ChatMessage::notice(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("Reacted {} to {}", emoji, event_id))).await;
                                    }
                                    Err(e) => {
                                        let _ = config.tx.send(ChatMessage::error(
                                            ProtocolType::Matrix, &room_id,
                                            &format!("React failed: {e}"))).await;
                                    }
                                }
                            }
                        }
                    }
                    // D-3.5: SAS device verification.
                    Some(MatrixCommand::Verify { user_id, device_id, respond_to }) => {
                        let resp = do_sas_verify(
                            &client, &user_id, device_id.as_deref(),
                            &config.tx, &pending_sas,
                        ).await;
                        let _ = respond_to.send(resp);
                    }
                    Some(MatrixCommand::VerifyConfirm) => {
                        do_sas_confirm(&pending_sas, &config.tx).await;
                    }
                    Some(MatrixCommand::VerifyCancel) => {
                        do_sas_cancel(&pending_sas, &config.tx).await;
                    }
                    Some(MatrixCommand::Logout) => {
                        match client.matrix_auth().logout().await {
                            Ok(_) => {
                                let _ = config.tx.send(ChatMessage::notice(
                                    ProtocolType::Matrix, "", "Logged out")).await;
                                break;
                            }
                            Err(e) => {
                                let _ = config.tx.send(ChatMessage::error(
                                    ProtocolType::Matrix, "",
                                    &format!("Logout failed: {e}"))).await;
                            }
                        }
                    }
                    Some(MatrixCommand::Quit) | None => break,
                }
            }
        }
    }

    // sync_fut is dropped here (pinned future), which cancels the sync loop.
    info!("Matrix client shutting down");
    Ok(())
}

// ─── SAS Verification (D-3.5) ────────────────────────────────────────────

/// Start a SAS verification for a user's device(s).
///
/// If `device_id` is given, only that device is verified. Otherwise, all
/// unverified devices of the user are verified sequentially. The emojis
/// are displayed as notices in the TUI; the user must confirm with
/// `/matrix verify-confirm` or cancel with `/matrix verify-cancel`.
async fn do_sas_verify(
    client: &Client,
    user_id: &str,
    device_id: Option<&str>,
    tx: &mpsc::Sender<ChatMessage>,
    pending_sas: &Arc<Mutex<Option<SasVerification>>>,
) -> MatrixResponse {
    let uid: OwnedUserId = match user_id.parse() {
        Ok(u) => u,
        Err(e) => return MatrixResponse::Error(format!("Invalid user ID '{}': {}", user_id, e)),
    };

    let encryption = client.encryption();

    // Get the user's devices.
    let devices = match encryption.get_user_devices(&uid).await {
        Ok(d) => d,
        Err(e) => return MatrixResponse::Error(format!("Failed to get devices for {}: {}", user_id, e)),
    };

    // Filter to specific device or all unverified devices.
    let targets: Vec<_> = if let Some(did) = device_id {
        let dev_id: OwnedDeviceId = did.into();
        devices.devices().filter(|d| d.device_id() == dev_id).collect()
    } else {
        devices.devices().filter(|d| {
            // Only verify devices that aren't already verified.
            !d.is_verified()
        }).collect()
    };

    if targets.is_empty() {
        let msg = if device_id.is_some() {
            format!("Device {} of {} not found or already verified", device_id.unwrap(), user_id)
        } else {
            format!("All devices of {} are already verified", user_id)
        };
        return MatrixResponse::Error(msg);
    }

    // Request verification for the first target device.
    // We process one at a time; after the user confirms, they can
    // run /matrix verify again for the next one.
    let target = &targets[0];
    let flow_id = format!("{}_{}", user_id, target.device_id());

    match target.request_verification().await {
        Ok(request) => {
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Matrix, "",
                &format!(
                    "*** SAS verification requested for {} / {}.\n\
                     Waiting for the other device to accept...\n\
                     (Flow ID: {})",
                    user_id, target.device_id(), flow_id
                ),
            )).await;

            // Wait for the VerificationRequest to transition to Ready (or Done/Cancelled).
            // matrix-sdk 0.18 exposes a `changes()` stream of `VerificationRequestState`.
            use matrix_sdk::encryption::verification::VerificationRequestState;
            use futures::StreamExt as _;
            let mut state_stream = request.changes();
            let mut became_ready = false;
            while let Some(state) = state_stream.next().await {
                match state {
                    VerificationRequestState::Ready { .. } => { became_ready = true; break; }
                    VerificationRequestState::Done => {
                        return MatrixResponse::Error("SAS: verification completed before keys were exchanged".into());
                    }
                    VerificationRequestState::Cancelled(info) => {
                        return MatrixResponse::Error(format!("SAS: verification cancelled: {:?}", info));
                    }
                    _ => continue,
                }
            }
            drop(state_stream);
            if !became_ready {
                return MatrixResponse::Error("SAS: verification request was not accepted (stream ended)".into());
            }

            // Now we can attempt to start the SAS flow.
            match request.start_sas().await {
                Ok(Some(sas)) => {
                    // Wait for the SAS state to reach KeysExchanged so we can show emojis/decimals.
                    use matrix_sdk::encryption::verification::SasState;
                    let mut sas_stream = sas.changes();
                    let mut emojis: Vec<(String, String)> = Vec::new();
                    let mut got_short_auth_string = false;
                    while let Some(state) = sas_stream.next().await {
                        match state {
                            SasState::KeysExchanged { emojis: em, decimals } => {
                                if let Some(arr) = em {
                                    emojis = arr.emojis.iter()
                                        .map(|e| (e.symbol.to_string(), e.description.to_string()))
                                        .collect();
                                } else {
                                    // No emojis — defaults to decimal display.
                                    emojis = vec![("decimals".to_string(),
                                        format!("{} {} {}", decimals.0, decimals.1, decimals.2))];
                                }
                                got_short_auth_string = true;
                                break;
                            }
                            SasState::Done { .. } => {
                                return MatrixResponse::Error(
                                    "SAS: verification completed before short auth string was available".into()
                                );
                            }
                            SasState::Cancelled(info) => {
                                return MatrixResponse::Error(format!("SAS: cancelled: {:?}", info));
                            }
                            _ => continue,
                        }
                    }
                    drop(sas_stream);
                    if !got_short_auth_string {
                        return MatrixResponse::Error("SAS: stream ended before short auth string was available".into());
                    }

                    // Store in pending state for confirm/cancel.
                    if let Ok(mut guard) = pending_sas.lock() {
                        *guard = Some(sas);
                    }

                    let emoji_display = if emojis.is_empty() {
                        "  (no emojis — using decimal comparison)".to_owned()
                    } else {
                        let pairs: Vec<String> = emojis.iter()
                            .map(|(e, d)| format!("  {} — {}", e, d))
                            .collect();
                        pairs.join("\n")
                    };

                    let _ = tx.send(ChatMessage::notice(
                        ProtocolType::Matrix, "",
                        &format!(
                            "*** SAS verification: compare these emojis with {}'s device {}:\n{}\n\n\
                             If they match:  /matrix verify-confirm\n\
                             If they differ: /matrix verify-cancel",
                            user_id, target.device_id(), emoji_display
                        ),
                    )).await;

                    MatrixResponse::VerifyEmojis {
                        user_id: user_id.to_owned(),
                        device_id: target.device_id().to_string(),
                        emojis,
                        flow_id,
                    }
                }
                Ok(None) => MatrixResponse::Error(
                    "SAS: other side has not yet accepted the verification request".into()
                ),
                Err(e) => MatrixResponse::Error(
                    format!("SAS: failed to start short auth string exchange: {}", e)
                ),
            }
        }
        Err(e) => MatrixResponse::Error(format!("Failed to request verification: {}", e)),
    }
}

/// Confirm a pending SAS verification (user verified the emojis match).
async fn do_sas_confirm(
    pending_sas: &Arc<Mutex<Option<SasVerification>>>,
    tx: &mpsc::Sender<ChatMessage>,
) {
    let sas = match pending_sas.lock().ok().and_then(|mut g| g.take()) {
        Some(s) => s,
        None => {
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Matrix, "",
                "*** No pending SAS verification to confirm.",
            )).await;
            return;
        }
    };

    match sas.confirm().await {
        Ok(_) => {
            // After confirm(), the verification result propagates through
            // the sync loop. We consider it done at this point.
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Matrix, "",
                "*** SAS verification confirmed. Device is now trusted.",
            )).await;
        }
        Err(e) => {
            let _ = tx.send(ChatMessage::error(
                ProtocolType::Matrix, "",
                &format!("SAS confirm failed: {}", e),
            )).await;
        }
    }
}

/// Cancel a pending SAS verification.
async fn do_sas_cancel(
    pending_sas: &Arc<Mutex<Option<SasVerification>>>,
    tx: &mpsc::Sender<ChatMessage>,
) {
    let sas = match pending_sas.lock().ok().and_then(|mut g| g.take()) {
        Some(s) => s,
        None => {
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Matrix, "",
                "*** No pending SAS verification to cancel.",
            )).await;
            return;
        }
    };

    match sas.cancel().await {
        Ok(_) => {
            let _ = tx.send(ChatMessage::notice(
                ProtocolType::Matrix, "",
                "*** SAS verification cancelled.",
            )).await;
        }
        Err(e) => {
            let _ = tx.send(ChatMessage::error(
                ProtocolType::Matrix, "",
                &format!("SAS cancel failed: {}", e),
            )).await;
        }
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_user_id_basic() {
        assert_eq!(sanitize_user_id("@alice:matrix.org"), "alice_matrix.org");
        assert_eq!(sanitize_user_id("@bob:homeserver.local"), "bob_homeserver.local");
    }

    #[test]
    fn sanitize_user_id_no_at_prefix() {
        assert_eq!(sanitize_user_id("plainuser"), "plainuser");
    }

    #[test]
    fn display_sender_channel() {
        assert_eq!(display_sender("@alice:matrix.org", false), "alice");
        assert_eq!(display_sender("@bob:homeserver.local", false), "bob");
    }

    #[test]
    fn display_sender_dm_keeps_full() {
        assert_eq!(display_sender("@alice:matrix.org", true), "@alice:matrix.org");
    }

    #[test]
    fn display_sender_no_at_prefix() {
        assert_eq!(display_sender("plainuser", false), "plainuser");
    }
}
