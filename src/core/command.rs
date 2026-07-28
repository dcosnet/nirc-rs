/// User-facing slash-command parser.

use crate::core::protocol::ProtocolType;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultAction {
    Create { password: String },
    Unlock { password: String },
    Lock,
    AddIdentity { name: String, protocol: ProtocolType, credentials: String },
    RemoveIdentity { name: String },
    ListIdentities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    // --- Existing (keep as-is) ---
    Connect { protocol: ProtocolType, server: String },
    Disconnect { protocol: Option<ProtocolType> },
    Join { channel: String },
    Part { channel: Option<String> },
    Msg { target: String, body: String },
    Me { body: String },
    Names { channel: Option<String> },
    Topic { channel: Option<String>, topic: Option<String> },
    Quit { reason: Option<String> },
    Vault(VaultAction),
    SendFile { target: String, path: String },
    /// `/xfer <protocol> <username> [filepath]` — send file to a user on a
    /// specific protocol, optionally specifying the file path upfront.
    Xfer { protocol: ProtocolType, target: String, path: Option<String> },
    AcceptFile { transfer_id: String, save_path: String },
    ListTransfers,
    Clear,
    Help,
    /// `/version` — show client version.
    Version,
    /// `/info` — show client version and build info.
    Info,
    /// `/dm <nick> [message]` — open/query a user and optionally send a message.
    Dm { target: String, body: Option<String> },

    // --- New naim-style commands ---
    // Window management
    Jump { target: Option<String> },        // /jump [winname] — go to window or next unread
    JumpBack,                               // /jumpback — go to previous window
    Close { target: Option<String> },       // /close [winname] — close window/part channel
    Open { name: String },                  // /open <name> — open query window

    // IRC channel operations
    Op { nick: String },                    // /op <nick>
    Deop { nick: String },                  // /deop <nick>
    Kick { nick: String, reason: Option<String> },  // /kick <nick> [reason]
    Invite { nick: String, channel: Option<String> }, // /invite <nick> [channel]
    Mode { target: String, mode: String, params: Vec<String> }, // /mode <target> <mode> [params]
    Who { target: Option<String> },         // /who [target]
    List { channel: Option<String> },       // /list [channel]

    // IRC user operations
    Nick { new_nick: String },              // /nick <newnick>
    Away { message: Option<String> },       // /away [message]
    Whois { target: String },               // /whois <target>
    Ctcp { target: String, request: Option<String>, message: Option<String> }, // /ctcp <target> [request] [message]
    Notice { target: String, message: String }, // /notice <target> <message>
    Raw { line: String },                   // /raw <line> — send raw IRC line
    Quote { line: String },                 // /quote <line> — alias for /raw

    // Buddy/ignore
    Ignore { target: Option<String> },      // /ignore [target] — toggle ignore
    Unblock { target: String },             // /unblock <target>

    // General
    Say { message: String },                // /say <message> — send to current window
    Echo { message: String },               // /echo <message> — display text
    ClearAll,                               // /clearall
    Save,                                   // /save
    /// `/load [path]` — reload configuration from disk.
    /// If no path is given, loads from the default config location
    /// (e.g. `~/.config/nirc/config.toml` on Linux). Useful for picking
    /// up manual edits to the config file without restarting the client,
    /// or for loading a config snapshot saved with `/save`.
    Load { path: Option<String> },

    // UI
    Winlist { visibility: Option<String> }, // /winlist [HIDDEN|VISIBLE|AUTO]

    // Connection management
    NewConn { label: Option<String>, protocol: Option<String> }, // /newconn [label] [protocol]
    Server { server: Option<String>, port: Option<u16> }, // /server [server] [port]

    // ─── B5 operator commands ────────────────────────────────────────
    /// `/oper <name> <password>` — become IRC operator.
    Oper { name: String, password: String },
    /// `/kill <nick> [reason]` — force-disconnect a user from the server.
    Kill { nick: String, reason: Option<String> },
    /// `/kline <mask> [duration] [reason]` — set a K-line ban.
    /// `duration` is a free-form string like "1h30m" (server-specific).
    Kline { mask: String, duration: Option<String>, reason: Option<String> },
    /// `/unkline <mask>` — remove a K-line ban.
    Unkline { mask: String },
    /// `/wallops <message>` — send a message to all operators.
    Wallops { message: String },

    // ─── Monitor (watch list) commands ─────────────────────────────
    /// `/watch + <nick>` — add nick to watch list.
    /// `/watch - <nick>` — remove nick from watch list.
    /// `/watch l` — list watched nicks.
    Watch { subcmd: String, targets: Vec<String> },

    // ─── B7 utility commands ─────────────────────────────────────────
    /// `/set <var> [value]` — set a user variable (empty value clears it).
    Set { name: String, value: String },
    /// `/get <var>` — print a user variable's value.
    Get { name: String },
    /// `/alias <name> <command...>` — define an alias. `command` may use $1, $2, $*.
    Alias { name: String, command: String },
    /// `/unalias <name>` — remove an alias.
    Unalias { name: String },
    /// `/bind <key> <command...>` — bind a key (e.g. ^R, M-Tab, F5) to a command.
    Bind { key: String, command: String },
    /// `/unbind <key>` — remove a key binding.
    Unbind { key: String },
    /// `/eval <text...>` — expand $vars and re-evaluate as a command.
    Eval { text: String },
    /// `/source <file>` — load and execute a file of commands.
    Source { file: String },

    // ─── B8 window management commands ───────────────────────────────
    /// `/win [N]` — switch to window N, or list windows if no arg.
    Win { index: Option<usize> },
    /// `/win list` — explicit list windows command.
    WinList,
    /// `/win new` — create a new empty window.
    WinNew,
    /// `/win close [name]` — close window by name or current.
    WinClose { target: Option<String> },
    /// `/win name <newname>` — rename current window.
    WinName { name: String },

    // ─── Phase D — Matrix protocol commands ────────────────────────
    /// `/matrix login <user_id> <password>` — password login to current homeserver.
    /// If user_id is omitted, uses the configured user_id from the matching ServerEntry.
    MatrixLogin { user_id: Option<String>, password: String },
    /// `/matrix logout` — log out and clear local crypto state.
    MatrixLogout,
    /// `/matrix create <name> [alias]` — create a new room.
    MatrixCreateRoom { name: String, alias: Option<String> },
    /// `/matrix invite <user_id>` — invite user to current room.
    MatrixInvite { user_id: String },
    /// `/matrix members [room]` — list members of current or specified room.
    MatrixMembers { room: Option<String> },
    /// `/matrix whoami` — show current user ID and device ID.
    MatrixWhoami,
    /// `/matrix verify <user_id> [device_id]` — start SAS verification.
    /// If device_id is omitted, verifies all devices of the user.
    MatrixVerify { user_id: String, device_id: Option<String> },
    /// `/matrix verify-confirm` — confirm a pending SAS verification.
    MatrixVerifyConfirm,
    /// `/matrix verify-cancel` — cancel a pending SAS verification.
    MatrixVerifyCancel,
    /// `/matrix devices` — list our own devices.
    MatrixDevices,
    /// `/matrix backfill [count]` — backfill messages for current room.
    /// Default count: 50.
    MatrixBackfill { count: Option<u32> },
    /// `/matrix react <event_id> <emoji>` — react to a message.
    /// Note: requires getting event_id from somewhere (e.g. /matrix last-event).
    /// The UX for selecting target messages is under active design.
    MatrixReact { event_id: String, emoji: String },
    /// `/matrix reply <event_id> <text>` — reply to a specific event.
    MatrixReply { event_id: String, body: String },

    // ─── Phase E — ADC/DC++ commands ─────────────────────────────
    /// `/adc search <query>` — search the ADC hub for files.
    AdcSearch { query: String },
    /// `/adc users` — list users currently on the ADC hub.
    AdcUsers,
    /// `/adc broadcast <message>` — send a broadcast message to the hub.
    AdcBroadcast { body: String },
    /// `/adc get <sid> <path>` — download a file from an ADC user.
    AdcGetFile { target_sid: String, path: String },

    // ─── Media commands (0.10.1) ───────────────────────────────────
    /// `/url <url>` — open a URL in the OS default browser/handler.
    /// Refuses non-http/https/ftp schemes for safety. Useful for opening
    /// links that the user can't click directly in the TUI.
    Url { target: String },
    /// `/video <url>` — launch a video URL in the OS's default video player.
    /// Uses `xdg-open` on Linux, `open` on macOS, `start` on Windows. The
    /// player opens in a separate window; the TUI keeps running. Refuses
    /// non-http/https/ftp schemes.
    Video { target: String },
    /// `/image <url>` — attempt to render an image URL inline in the TUI.
    /// If the terminal doesn't support an inline-image protocol (Kitty /
    /// iTerm2 / Sixel), falls back to opening the URL externally (same as
    /// `/url`). The image is fetched via HTTP and rendered at the next
    /// prompt line.
    Image { target: String },

    // ─── Phase I — Discord commands ──────────────────────
    /// `/discord join <invite>` — join a guild by invite code.
    DiscordJoin { invite: String },
    /// `/discord leave <guild_id>` — leave a guild.
    DiscordLeave { guild_id: String },
    /// `/discord members <guild_id>` — list guild members.
    DiscordMembers { guild_id: String },
    /// `/discord servers` — list joined guilds.
    DiscordServers,

    // ─── Stout commands (Discord-API-compatible) ──────────
    StoutJoin { invite: String },
    StoutLeave { guild_id: String },
    StoutMembers { guild_id: String },
    StoutServers,

    // ─── Spacebar commands (Discord-API-compatible) ──────
    SpacebarJoin { invite: String },
    SpacebarLeave { guild_id: String },
    SpacebarMembers { guild_id: String },
    SpacebarServers,

    // ─── Nerimity commands (custom REST+WS) ──────────────
    NerimityJoin { invite: String },
    NerimityLeave { server_id: String },
    NerimityMembers { server_id: String },
    NerimityServers,

    // ─── Phase F — BitChat (P2P) commands ────────────────────
    /// `/bitchat peers` — list discovered P2P peers.
    BitChatPeers,
    /// `/bitchat dm <peer_id> <message>` — send a direct message.
    BitChatDm { peer_id: String, body: String },
    /// `/bitchat send <peer_id> <path>` — send a file via P2P.
    BitChatSendFile { peer_id: String, path: String },

    // ─── N-3.1: Plugin management commands ────────────────────────────
    /// `/plugins` — list loaded plugins.
    PluginList,
    /// `/plugin-load <name>` — load a plugin by name.
    PluginLoad { name: String },
    /// `/plugin-unload <name>` — unload a plugin by name.
    PluginUnload { name: String },
    /// `/plugin-enable <name>` — enable a plugin.
    PluginEnable { name: String },
    /// `/plugin-disable <name>` — disable a plugin.
    PluginDisable { name: String },

    // ─── Internal context command ──────────────────────────────
    /// Not user-facing. Sent by the UI to update the dispatcher's current
    /// tab context (protocol + source) so commands like /me, /join, /say
    /// route to the correct protocol.
    #[doc(hidden)]
    SetTabContext { protocol: ProtocolType, source: String },
}

pub fn parse_command(input: &str) -> Option<Command> {
    let input = input.trim();
    if !input.starts_with('/') { return None; }
    let without_slash = &input[1..];
    let (cmd, rest) = match split_word(without_slash) {
        Some(pair) => pair,
        None => (without_slash.trim(), ""),
    };
    let args = tokenize_quoted(rest);
    match cmd.to_lowercase().as_str() {
        // Connection
        "connect" => {
            let proto_str = args.first()?;
            let server = args.get(1)?;
            Some(Command::Connect { protocol: ProtocolType::from_str(proto_str).ok()?, server: server.clone() })
        }
        "disconnect" => Some(Command::Disconnect { protocol: args.first().and_then(|s| ProtocolType::from_str(s).ok()) }),
        "newconn" => Some(Command::NewConn { label: args.first().cloned(), protocol: args.get(1).cloned() }),
        "server" => Some(Command::Server {
            server: args.first().cloned(),
            port: args.get(1).and_then(|s| s.parse().ok()),
        }),

        // Channel operations
        "join" | "j" => Some(Command::Join { channel: args.first()?.clone() }),
        "part" | "endwin" => Some(Command::Close { target: args.first().cloned() }),
        "names" | "buddylist" => Some(Command::Names { channel: args.first().cloned() }),
        "topic" => Some(Command::Topic { channel: args.first().cloned(), topic: args.get(1).cloned() }),
        "op" => Some(Command::Op { nick: args.first()?.clone() }),
        "deop" => Some(Command::Deop { nick: args.first()?.clone() }),
        "kick" => Some(Command::Kick { nick: args.first()?.clone(), reason: args.get(1).cloned() }),
        "invite" => Some(Command::Invite { nick: args.first()?.clone(), channel: args.get(1).cloned() }),
        "mode" => {
            let target = args.first()?.clone();
            let mode = args.get(1)?.clone();
            let params: Vec<String> = args.iter().skip(2).cloned().collect();
            Some(Command::Mode { target, mode, params })
        }
        "who" => Some(Command::Who { target: args.first().cloned() }),
        "list" => Some(Command::List { channel: args.first().cloned() }),

        // Messaging
        "msg" | "m" | "im" => {
            let target = args.first()?.clone();
            let body = if args.len() > 1 { args[1..].join(" ") } else { String::new() };
            Some(Command::Msg { target, body })
        }
        "query" | "q" | "window" | "open" => Some(Command::Open { name: args.first()?.clone() }),
        "me" => Some(Command::Me { body: args.join(" ") }),
        "say" => Some(Command::Say { message: args.join(" ") }),
        "notice" => Some(Command::Notice { target: args.first()?.clone(), message: args.get(1).cloned().unwrap_or_default() }),
        "ctcp" => Some(Command::Ctcp {
            target: args.first()?.clone(),
            request: args.get(1).cloned(),
            message: args.get(2).cloned(),
        }),

        // User operations
        "nick" => Some(Command::Nick { new_nick: args.first()?.clone() }),
        "away" => Some(Command::Away { message: if args.is_empty() { None } else { Some(args.join(" ")) } }),
        "whois" | "wi" => Some(Command::Whois { target: args.first()?.clone() }),
        "raw" | "quote" => Some(Command::Raw { line: args.join(" ") }),

        // Buddy/ignore
        "ignore" => Some(Command::Ignore { target: args.first().cloned() }),
        "unblock" => Some(Command::Unblock { target: args.first()?.clone() }),

        // Window management
        "jump" => Some(Command::Jump { target: args.first().cloned() }),
        "jumpback" => Some(Command::JumpBack),
        "close" => Some(Command::Close { target: args.first().cloned() }),

        // General
        "quit" | "exit" => Some(Command::Quit { reason: args.first().cloned() }),
        "echo" => Some(Command::Echo { message: args.join(" ") }),
        "clear" => Some(Command::Clear),
        "clearall" => Some(Command::ClearAll),
        "save" => Some(Command::Save),
        "load" => Some(Command::Load { path: args.first().cloned() }),
        "help" | "about" => Some(Command::Help),
        "version" | "ver" => Some(Command::Version),
        "info" => Some(Command::Info),
        "dm" => {
            let target = args.first().cloned().unwrap_or_default();
            let body = if args.len() > 1 { Some(args[1..].join(" ")) } else { None };
            Some(Command::Dm { target, body })
        }
        "winlist" => Some(Command::Winlist { visibility: args.first().cloned() }),

        // File transfer
        "vault" => {
            let action = args.first()?.to_lowercase();
            match action.as_str() {
                "create" => Some(Command::Vault(VaultAction::Create { password: args.get(1).cloned().unwrap_or_default() })),
                "unlock" => Some(Command::Vault(VaultAction::Unlock { password: args.get(1).cloned().unwrap_or_default() })),
                "lock" => Some(Command::Vault(VaultAction::Lock)),
                "add" => {
                    let name = args.get(1)?.clone();
                    let protocol = ProtocolType::from_str(args.get(2)?).ok()?;
                    Some(Command::Vault(VaultAction::AddIdentity { name, protocol, credentials: args.get(3).cloned().unwrap_or_default() }))
                }
                "remove" => Some(Command::Vault(VaultAction::RemoveIdentity { name: args.get(1)?.clone() })),
                "list" => Some(Command::Vault(VaultAction::ListIdentities)),
                _ => None,
            }
        }
        "sendfile" | "dcc-send" => Some(Command::SendFile { target: args.first()?.clone(), path: args.get(1)?.clone() }),
        "acceptfile" => Some(Command::AcceptFile { transfer_id: args.first()?.clone(), save_path: args.get(1).cloned().unwrap_or_else(|| ".".to_owned()) }),
        "xfer" => {
            // /xfer <protocol> <username> [filepath]
            let proto_str = args.first()?.to_ascii_lowercase();
            let proto = match proto_str.as_str() {
                "irc" => ProtocolType::Irc,
                "matrix" | "mtx" => ProtocolType::Matrix,
                "discord" | "dc" => ProtocolType::Discord,
                "adc" => ProtocolType::Adc,
                "bitchat" | "bc" | "p2p" => ProtocolType::BitChat,
                "stout" => ProtocolType::Stout,
                "spacebar" | "sb" => ProtocolType::Spacebar,
                "nerimity" | "nm" => ProtocolType::Nerimity,
                _ => return None,
            };
            let target = args.get(1)?.clone();
            let path = args.get(2).cloned();
            Some(Command::Xfer { protocol: proto, target, path })
        }
        "transfers" | "downloads" => Some(Command::ListTransfers),

        // ─── B5 operator commands ────────────────────────────────────
        "oper" => Some(Command::Oper {
            name: args.first()?.clone(),
            password: args.get(1).cloned().unwrap_or_default(),
        }),
        "kill" => Some(Command::Kill {
            nick: args.first()?.clone(),
            reason: args.get(1).map(|_r| args[1..].join(" ")),
        }),
        "kline" => {
            // /kline <mask> [duration] [reason...]
            let mask = args.first()?.clone();
            let (duration, reason) = if args.len() >= 3 {
                // Second arg is duration, rest is reason
                (Some(args[1].clone()), Some(args[2..].join(" ")))
            } else if args.len() == 2 {
                // Ambiguous: could be duration or reason. Heuristic: if it
                // looks like a duration (starts with digit and contains
                // time-unit letters), treat as duration; else reason.
                let s = &args[1];
                let is_duration = s.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
                    && s.chars().all(|c| c.is_ascii_digit() || "smhdw".contains(c));
                if is_duration {
                    (Some(s.clone()), None)
                } else {
                    (None, Some(s.clone()))
                }
            } else {
                (None, None)
            };
            Some(Command::Kline { mask, duration, reason })
        }
        "unkline" => Some(Command::Unkline { mask: args.first()?.clone() }),
        "wallops" | "wall" => Some(Command::Wallops { message: args.join(" ") }),

        // ─── Monitor (watch list) ──────────────────────────────────
        "watch" | "monitor" => {
            // /watch + <nick1,nick2>  or  /watch - <nick1,nick2>  or  /watch l
            let subcmd = args.first().map(|s| s.as_str()).unwrap_or("l");
            let targets: Vec<String> = if subcmd == "+" || subcmd == "-" {
                // The rest after the +/- sign are the nicks
                if args.len() > 1 {
                    args[1..].join(" ").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            Some(Command::Watch {
                subcmd: subcmd.to_string(),
                targets,
            })
        }

        // ─── B7 utility commands ─────────────────────────────────────
        "set" => Some(Command::Set {
            name: args.first()?.clone(),
            value: args.get(1).map(|_v| args[1..].join(" ")).unwrap_or_default(),
        }),
        "get" => Some(Command::Get { name: args.first()?.clone() }),
        "alias" => Some(Command::Alias {
            name: args.first()?.clone(),
            command: args.get(1).map(|_c| args[1..].join(" ")).unwrap_or_default(),
        }),
        "unalias" => Some(Command::Unalias { name: args.first()?.clone() }),
        "bind" => Some(Command::Bind {
            key: args.first()?.clone(),
            command: args.get(1).map(|_c| args[1..].join(" ")).unwrap_or_default(),
        }),
        "unbind" => Some(Command::Unbind { key: args.first()?.clone() }),
        "eval" => Some(Command::Eval { text: args.join(" ") }),
        "source" => Some(Command::Source { file: args.first()?.clone() }),

        // ─── B8 window management commands ───────────────────────────
        // /win [N | list | new | close [name] | name <newname>]
        // NOTE: "window" is intentionally NOT an alias here — it remains an
        // alias for /query / /open (see earlier match arm) (alternate alias)
        "win" => {
            match args.first().map(|s| s.as_str()) {
                None => Some(Command::Win { index: None }),
                Some("list") => Some(Command::WinList),
                Some("new") => Some(Command::WinNew),
                Some("close") | Some("endwin") => Some(Command::WinClose { target: args.get(1).cloned() }),
                Some("name") => Some(Command::WinName { name: args.get(1).cloned().unwrap_or_default() }),
                Some(n) => match n.parse::<usize>() {
                    Ok(idx) => Some(Command::Win { index: Some(idx) }),
                    Err(_) => Some(Command::Win { index: None }),  // unknown subcommand; treat as no-op
                },
            }
        }

        // ─── Phase D — Matrix protocol commands ─────────────────────
        // NOTE: "m" is intentionally NOT an alias here — it remains an alias
        // for /msg (see earlier match arm). Users must type the full /matrix.
        "matrix" => {
            match args.first().map(|s| s.as_str()) {
                Some("login") => {
                    // /matrix login [user_id] <password>
                    // Heuristic: if there are 2+ args, first is user_id, rest is password.
                    // If only 1 arg, it's the password (user_id from config).
                    let rest: Vec<String> = args[1..].to_vec();
                    if rest.len() >= 2 {
                        Some(Command::MatrixLogin {
                            user_id: Some(rest[0].clone()),
                            password: rest[1..].join(" "),
                        })
                    } else if rest.len() == 1 {
                        Some(Command::MatrixLogin {
                            user_id: None,
                            password: rest[0].clone(),
                        })
                    } else {
                        None  // /matrix login with no args — show usage
                    }
                }
                Some("logout") => Some(Command::MatrixLogout),
                Some("create") => {
                    let name = args.get(1)?.clone();
                    let alias = args.get(2).cloned();
                    Some(Command::MatrixCreateRoom { name, alias })
                }
                Some("invite") => {
                    let user_id = args.get(1)?.clone();
                    Some(Command::MatrixInvite { user_id })
                }
                Some("members") | Some("who") => {
                    Some(Command::MatrixMembers { room: args.get(1).cloned() })
                }
                Some("whoami") => Some(Command::MatrixWhoami),
                Some("verify") => {
                    // /matrix verify-confirm or /matrix verify-cancel
                    if let Some(sub) = args.get(1).map(|s| s.to_lowercase()) {
                        match sub.as_str() {
                            "confirm" => Some(Command::MatrixVerifyConfirm),
                            "cancel" => Some(Command::MatrixVerifyCancel),
                            _ => {
                                // /matrix verify <user_id> [device_id]
                                let user_id = args.get(1)?.clone();
                                let device_id = args.get(2).cloned();
                                Some(Command::MatrixVerify { user_id, device_id })
                            }
                        }
                    } else {
                        None // need at least user_id
                    }
                }
                Some("devices") => Some(Command::MatrixDevices),
                Some("backfill") => {
                    let count = args.get(1).and_then(|s| s.parse::<u32>().ok());
                    Some(Command::MatrixBackfill { count })
                }
                Some("react") => {
                    let event_id = args.get(1)?.clone();
                    let emoji = args.get(2)?.clone();
                    Some(Command::MatrixReact { event_id, emoji })
                }
                Some("reply") => {
                    let event_id = args.get(1)?.clone();
                    let body = args.get(2).map(|_| args[2..].join(" ")).unwrap_or_default();
                    Some(Command::MatrixReply { event_id, body })
                }
                _ => None,  // unknown /matrix subcommand
            }
        }

        // ─── ADC/DC++ commands ────────────────────────────────
        "adc" | "dc" | "dc++" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("search") => {
                    let query = args[1..].join(" ");
                    if query.is_empty() { None?; }
                    Some(Command::AdcSearch { query })
                }
                Some("users") => Some(Command::AdcUsers),
                Some("broadcast") | Some("bcast") | Some("hubmsg") => {
                    let body = args[1..].join(" ");
                    if body.is_empty() { None?; }
                    Some(Command::AdcBroadcast { body })
                }
                Some("get") | Some("download") | Some("dl") => {
                    // /adc get <sid> <file_path>
                    let sid = args.get(1)?;
                    let path = if args.len() > 2 { args[2..].join(" ") } else { None? };
                    if sid.is_empty() || path.is_empty() { None?; }
                    Some(Command::AdcGetFile { target_sid: sid.clone(), path })
                }
                _ => None,
            }
        }

        // ─── Discord commands ───────────────────────────
        "discord" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("join") => {
                    let invite = args.get(1)?.clone();
                    Some(Command::DiscordJoin { invite })
                }
                Some("leave") => {
                    let guild_id = args.get(1)?.clone();
                    Some(Command::DiscordLeave { guild_id })
                }
                Some("members") => {
                    let guild_id = args.get(1)?.clone();
                    Some(Command::DiscordMembers { guild_id })
                }
                Some("servers") | Some("guilds") | Some("list") => Some(Command::DiscordServers),
                _ => None,
            }
        }

        // ─── Stout, Spacebar, Nerimity commands ──────────
        "stout" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("join") => Some(Command::StoutJoin { invite: args.get(1)?.clone() }),
                Some("leave") => Some(Command::StoutLeave { guild_id: args.get(1)?.clone() }),
                Some("members") => Some(Command::StoutMembers { guild_id: args.get(1)?.clone() }),
                Some("servers") | Some("guilds") | Some("list") => Some(Command::StoutServers),
                _ => None,
            }
        }
        "spacebar" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("join") => Some(Command::SpacebarJoin { invite: args.get(1)?.clone() }),
                Some("leave") => Some(Command::SpacebarLeave { guild_id: args.get(1)?.clone() }),
                Some("members") => Some(Command::SpacebarMembers { guild_id: args.get(1)?.clone() }),
                Some("servers") | Some("guilds") | Some("list") => Some(Command::SpacebarServers),
                _ => None,
            }
        }
        "nerimity" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("join") => Some(Command::NerimityJoin { invite: args.get(1)?.clone() }),
                Some("leave") => Some(Command::NerimityLeave { server_id: args.get(1)?.clone() }),
                Some("members") => Some(Command::NerimityMembers { server_id: args.get(1)?.clone() }),
                Some("servers") | Some("list") => Some(Command::NerimityServers),
                _ => None,
            }
        }

        // ─── BitChat (P2P) commands ────────────────────────
        "bitchat" | "p2p" => {
            let sub = args.first().map(|s| s.to_lowercase());
            match sub.as_deref() {
                Some("peers") | Some("list") => Some(Command::BitChatPeers),
                Some("dm") | Some("msg") => {
                    let peer_id = args.get(1)?.clone();
                    let body = if args.len() > 2 { args[2..].join(" ") } else { None? };
                    Some(Command::BitChatDm { peer_id, body })
                }
                Some("send") | Some("sendfile") | Some("file") => {
                    let peer_id = args.get(1)?.clone();
                    let path = args.get(2)?.clone();
                    Some(Command::BitChatSendFile { peer_id, path })
                }
                _ => None,
            }
        }

        // ─── N-3.1: Plugin management commands ────────────────────────
        "plugins" | "plugin-list" => Some(Command::PluginList),
        "plugin-load" => Some(Command::PluginLoad { name: args.first()?.clone() }),
        "plugin-unload" => Some(Command::PluginUnload { name: args.first()?.clone() }),
        "plugin-enable" => Some(Command::PluginEnable { name: args.first()?.clone() }),
        "plugin-disable" => Some(Command::PluginDisable { name: args.first()?.clone() }),

        // ─── Media commands (0.10.1) ───────────────────────────────────
        // /url <url>     — open in OS default browser
        // /video <url>   — open in OS default video player
        // /image <url>   — attempt inline rendering, fall back to /url
        // All three accept a single URL argument. The URL is taken as the
        // full remainder of the input (so spaces in URLs are preserved,
        // though URLs shouldn't contain unencoded spaces anyway).
        "url" | "open" | "browse" => Some(Command::Url { target: args.join(" ") }),
        "video" | "play" => Some(Command::Video { target: args.join(" ") }),
        "image" | "img" | "photo" => Some(Command::Image { target: args.join(" ") }),

        _ => None,
    }
}

fn split_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let end = s.find(|c: char| c.is_whitespace())?;
    Some((&s[..end], s[end..].trim_start()))
}

fn tokenize_quoted(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() { chars.next(); continue; }
        if c == '"' || c == '\'' {
            let quote = chars.next().unwrap();
            let mut buf = String::new();
            while let Some(&ch) = chars.peek() {
                if ch == quote { chars.next(); break; }
                if ch == '\\' { chars.next(); if let Some(&e) = chars.peek() { buf.push(e); chars.next(); } }
                else { buf.push(chars.next().unwrap()); }
            }
            tokens.push(buf);
        } else {
            let mut buf = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() { break; }
                buf.push(chars.next().unwrap());
            }
            tokens.push(buf);
        }
    }
    tokens
}

impl FromStr for ProtocolType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "irc" => Ok(ProtocolType::Irc),
            "matrix" => Ok(ProtocolType::Matrix),
            "adc" | "dc" | "dc++" => Ok(ProtocolType::Adc),
            "bitchat" => Ok(ProtocolType::BitChat),
            "discord" => Ok(ProtocolType::Discord),
            "stout" => Ok(ProtocolType::Stout),
            "spacebar" => Ok(ProtocolType::Spacebar),
            "nerimity" => Ok(ProtocolType::Nerimity),
            other => Err(format!("unknown protocol: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // === Existing tests (kept as-is) ===
    #[test] fn parse_connect() { assert_eq!(parse_command("/connect irc irc.libera.chat").unwrap(), Command::Connect { protocol: ProtocolType::Irc, server: "irc.libera.chat".to_owned() }); }
    #[test] fn parse_join() { assert_eq!(parse_command("/join #nirc").unwrap(), Command::Join { channel: "#nirc".to_owned() }); }
    #[test] fn parse_msg_quoted() { assert_eq!(parse_command(r##"/msg "#channel" hello world"##).unwrap(), Command::Msg { target: "#channel".to_owned(), body: "hello world".to_owned() }); }
    #[test] fn parse_me() { assert_eq!(parse_command("/me dances").unwrap(), Command::Me { body: "dances".to_owned() }); }
    #[test] fn parse_vault_create() { assert_eq!(parse_command("/vault create hunter2").unwrap(), Command::Vault(VaultAction::Create { password: "hunter2".to_owned() })); }
    #[test] fn parse_sendfile() { assert_eq!(parse_command("/sendfile user file.tar.gz").unwrap(), Command::SendFile { target: "user".to_owned(), path: "file.tar.gz".to_owned() }); }
    #[test] fn not_a_command() { assert!(parse_command("hello world").is_none()); }
    #[test] fn unknown_command() { assert!(parse_command("/foobar").is_none()); }

    // === New command tests ===

    // Alias tests
    #[test] fn parse_join_alias_j() { assert_eq!(parse_command("/j #test").unwrap(), Command::Join { channel: "#test".to_owned() }); }
    #[test] fn parse_query_alias_q() { assert_eq!(parse_command("/q someone").unwrap(), Command::Open { name: "someone".to_owned() }); }
    #[test] fn parse_query_alias_query() { assert_eq!(parse_command("/query someone").unwrap(), Command::Open { name: "someone".to_owned() }); }
    #[test] fn parse_msg_alias_m() { assert_eq!(parse_command("/m someone hello").unwrap(), Command::Msg { target: "someone".to_owned(), body: "hello".to_owned() }); }
    #[test] fn parse_msg_alias_im() { assert_eq!(parse_command("/im someone hello").unwrap(), Command::Msg { target: "someone".to_owned(), body: "hello".to_owned() }); }
    #[test] fn parse_whois_alias_wi() { assert_eq!(parse_command("/wi someone").unwrap(), Command::Whois { target: "someone".to_owned() }); }
    #[test] fn parse_close_alias_endwin() { assert_eq!(parse_command("/endwin").unwrap(), Command::Close { target: None }); }
    #[test] fn parse_close_alias_endwin_target() { assert_eq!(parse_command("/endwin #test").unwrap(), Command::Close { target: Some("#test".to_owned()) }); }
    #[test] fn parse_about_alias() { assert_eq!(parse_command("/about").unwrap(), Command::Help); }
    #[test] fn parse_exit_alias() { assert_eq!(parse_command("/exit").unwrap(), Command::Quit { reason: None }); }
    #[test] fn parse_exit_alias_reason() { assert_eq!(parse_command("/exit bye").unwrap(), Command::Quit { reason: Some("bye".to_owned()) }); }
    #[test] fn parse_window_alias() { assert_eq!(parse_command("/window someone").unwrap(), Command::Open { name: "someone".to_owned() }); }
    #[test] fn parse_buddylist_alias() { assert_eq!(parse_command("/buddylist #test").unwrap(), Command::Names { channel: Some("#test".to_owned()) }); }

    // Window management
    #[test] fn parse_jump_no_arg() { assert_eq!(parse_command("/jump").unwrap(), Command::Jump { target: None }); }
    #[test] fn parse_jump_with_target() { assert_eq!(parse_command("/jump #test").unwrap(), Command::Jump { target: Some("#test".to_owned()) }); }
    #[test] fn parse_jumpback() { assert_eq!(parse_command("/jumpback").unwrap(), Command::JumpBack); }
    #[test] fn parse_close_no_arg() { assert_eq!(parse_command("/close").unwrap(), Command::Close { target: None }); }
    #[test] fn parse_close_with_target() { assert_eq!(parse_command("/close #test").unwrap(), Command::Close { target: Some("#test".to_owned()) }); }
    #[test] fn parse_open() { assert_eq!(parse_command("/open someone").unwrap(), Command::Open { name: "someone".to_owned() }); }

    // Channel operations
    #[test] fn parse_op() { assert_eq!(parse_command("/op nick").unwrap(), Command::Op { nick: "nick".to_owned() }); }
    #[test] fn parse_deop() { assert_eq!(parse_command("/deop nick").unwrap(), Command::Deop { nick: "nick".to_owned() }); }
    #[test] fn parse_kick_no_reason() { assert_eq!(parse_command("/kick nick").unwrap(), Command::Kick { nick: "nick".to_owned(), reason: None }); }
    #[test] fn parse_kick_with_reason() { assert_eq!(parse_command("/kick nick spamming").unwrap(), Command::Kick { nick: "nick".to_owned(), reason: Some("spamming".to_owned()) }); }
    #[test] fn parse_invite_no_channel() { assert_eq!(parse_command("/invite nick").unwrap(), Command::Invite { nick: "nick".to_owned(), channel: None }); }
    #[test] fn parse_invite_with_channel() { assert_eq!(parse_command("/invite nick #test").unwrap(), Command::Invite { nick: "nick".to_owned(), channel: Some("#test".to_owned()) }); }
    #[test] fn parse_mode_simple() { assert_eq!(parse_command("/mode #test +o nick").unwrap(), Command::Mode { target: "#test".to_owned(), mode: "+o".to_owned(), params: vec!["nick".to_owned()] }); }
    #[test] fn parse_mode_no_params() { assert_eq!(parse_command("/mode #test +i").unwrap(), Command::Mode { target: "#test".to_owned(), mode: "+i".to_owned(), params: vec![] }); }
    #[test] fn parse_mode_ban() { assert_eq!(parse_command("/mode #test +b *!*@badhost").unwrap(), Command::Mode { target: "#test".to_owned(), mode: "+b".to_owned(), params: vec!["*!*@badhost".to_owned()] }); }
    #[test] fn parse_who_no_arg() { assert_eq!(parse_command("/who").unwrap(), Command::Who { target: None }); }
    #[test] fn parse_who_with_target() { assert_eq!(parse_command("/who #test").unwrap(), Command::Who { target: Some("#test".to_owned()) }); }
    #[test] fn parse_list_no_arg() { assert_eq!(parse_command("/list").unwrap(), Command::List { channel: None }); }
    #[test] fn parse_list_with_channel() { assert_eq!(parse_command("/list #test").unwrap(), Command::List { channel: Some("#test".to_owned()) }); }

    // User operations
    #[test] fn parse_nick() { assert_eq!(parse_command("/nick newname").unwrap(), Command::Nick { new_nick: "newname".to_owned() }); }
    #[test] fn parse_away_no_msg() { assert_eq!(parse_command("/away").unwrap(), Command::Away { message: None }); }
    #[test] fn parse_away_with_msg() { assert_eq!(parse_command("/away lunch").unwrap(), Command::Away { message: Some("lunch".to_owned()) }); }
    #[test] fn parse_whois() { assert_eq!(parse_command("/whois someone").unwrap(), Command::Whois { target: "someone".to_owned() }); }
    #[test] fn parse_ctcp_minimal() { assert_eq!(parse_command("/ctcp someone").unwrap(), Command::Ctcp { target: "someone".to_owned(), request: None, message: None }); }
    #[test] fn parse_ctcp_with_request() { assert_eq!(parse_command("/ctcp someone VERSION").unwrap(), Command::Ctcp { target: "someone".to_owned(), request: Some("VERSION".to_owned()), message: None }); }
    #[test] fn parse_ctcp_full() { assert_eq!(parse_command("/ctcp someone PING 12345").unwrap(), Command::Ctcp { target: "someone".to_owned(), request: Some("PING".to_owned()), message: Some("12345".to_owned()) }); }
    #[test] fn parse_notice() { assert_eq!(parse_command("/notice someone hello").unwrap(), Command::Notice { target: "someone".to_owned(), message: "hello".to_owned() }); }
    #[test] fn parse_raw() { assert_eq!(parse_command("/raw PRIVMSG #test :hi").unwrap(), Command::Raw { line: "PRIVMSG #test :hi".to_owned() }); }
    #[test] fn parse_quote() { assert_eq!(parse_command("/quote WHOIS someone").unwrap(), Command::Raw { line: "WHOIS someone".to_owned() }); }

    // Buddy/ignore
    #[test] fn parse_ignore_no_arg() { assert_eq!(parse_command("/ignore").unwrap(), Command::Ignore { target: None }); }
    #[test] fn parse_ignore_with_target() { assert_eq!(parse_command("/ignore someone").unwrap(), Command::Ignore { target: Some("someone".to_owned()) }); }
    #[test] fn parse_unblock() { assert_eq!(parse_command("/unblock someone").unwrap(), Command::Unblock { target: "someone".to_owned() }); }

    // General
    #[test] fn parse_say() { assert_eq!(parse_command("/say hello world").unwrap(), Command::Say { message: "hello world".to_owned() }); }
    #[test] fn parse_echo() { assert_eq!(parse_command("/echo this is text").unwrap(), Command::Echo { message: "this is text".to_owned() }); }
    #[test] fn parse_clearall() { assert_eq!(parse_command("/clearall").unwrap(), Command::ClearAll); }
    #[test] fn parse_save() { assert_eq!(parse_command("/save").unwrap(), Command::Save); }
    #[test] fn parse_load_no_arg() {
        assert_eq!(parse_command("/load").unwrap(),
            Command::Load { path: None });
    }
    #[test] fn parse_load_with_path() {
        assert_eq!(parse_command("/load ~/custom-nirc.toml").unwrap(),
            Command::Load { path: Some("~/custom-nirc.toml".to_owned()) });
    }
    #[test] fn parse_load_quoted_path() {
        assert_eq!(parse_command(r#"/load "/path/with spaces.toml""#).unwrap(),
            Command::Load { path: Some("/path/with spaces.toml".to_owned()) });
    }

    // UI
    #[test] fn parse_winlist_no_arg() { assert_eq!(parse_command("/winlist").unwrap(), Command::Winlist { visibility: None }); }
    #[test] fn parse_winlist_hidden() { assert_eq!(parse_command("/winlist HIDDEN").unwrap(), Command::Winlist { visibility: Some("HIDDEN".to_owned()) }); }

    // Connection management
    #[test] fn parse_newconn_no_args() { assert_eq!(parse_command("/newconn").unwrap(), Command::NewConn { label: None, protocol: None }); }
    #[test] fn parse_newconn_label_only() { assert_eq!(parse_command("/newconn mylabel").unwrap(), Command::NewConn { label: Some("mylabel".to_owned()), protocol: None }); }
    #[test] fn parse_newconn_full() { assert_eq!(parse_command("/newconn mylabel irc").unwrap(), Command::NewConn { label: Some("mylabel".to_owned()), protocol: Some("irc".to_owned()) }); }
    #[test] fn parse_server_no_args() { assert_eq!(parse_command("/server").unwrap(), Command::Server { server: None, port: None }); }
    #[test] fn parse_server_host_only() { assert_eq!(parse_command("/server irc.example.com").unwrap(), Command::Server { server: Some("irc.example.com".to_owned()), port: None }); }
    #[test] fn parse_server_full() { assert_eq!(parse_command("/server irc.example.com 6697").unwrap(), Command::Server { server: Some("irc.example.com".to_owned()), port: Some(6697) }); }

    // Edge cases
    #[test] fn parse_away_multiple_words() { assert_eq!(parse_command("/away gone for lunch").unwrap(), Command::Away { message: Some("gone for lunch".to_owned()) }); }
    #[test] fn parse_raw_multiple_tokens() { assert_eq!(parse_command("/raw MODE #test +o nick").unwrap(), Command::Raw { line: "MODE #test +o nick".to_owned() }); }
    #[test] fn parse_say_single_word() { assert_eq!(parse_command("/say hi").unwrap(), Command::Say { message: "hi".to_owned() }); }
    #[test] fn parse_echo_no_args() { assert_eq!(parse_command("/echo").unwrap(), Command::Echo { message: String::new() }); }

    // ─── B5 operator command tests ───────────────────────────────────
    #[test]
    fn parse_oper() {
        assert_eq!(parse_command("/oper admin secretpass").unwrap(),
            Command::Oper { name: "admin".to_owned(), password: "secretpass".to_owned() });
    }
    #[test]
    fn parse_kill_no_reason() {
        assert_eq!(parse_command("/kill badnick").unwrap(),
            Command::Kill { nick: "badnick".to_owned(), reason: None });
    }
    #[test]
    fn parse_kill_with_reason() {
        assert_eq!(parse_command("/kill badnick flooding the channel").unwrap(),
            Command::Kill { nick: "badnick".to_owned(), reason: Some("flooding the channel".to_owned()) });
    }
    #[test]
    fn parse_kline_mask_only() {
        assert_eq!(parse_command("/kline *!*@badhost").unwrap(),
            Command::Kline { mask: "*!*@badhost".to_owned(), duration: None, reason: None });
    }
    #[test]
    fn parse_kline_with_duration() {
        assert_eq!(parse_command("/kline *!*@badhost 1h").unwrap(),
            Command::Kline { mask: "*!*@badhost".to_owned(), duration: Some("1h".to_owned()), reason: None });
    }
    #[test]
    fn parse_kline_full() {
        assert_eq!(parse_command("/kline *!*@badhost 24h stop spamming").unwrap(),
            Command::Kline { mask: "*!*@badhost".to_owned(), duration: Some("24h".to_owned()), reason: Some("stop spamming".to_owned()) });
    }
    #[test]
    fn parse_kline_with_reason_only() {
        assert_eq!(parse_command("/kline *!*@badhost abuse").unwrap(),
            Command::Kline { mask: "*!*@badhost".to_owned(), duration: None, reason: Some("abuse".to_owned()) });
    }
    #[test]
    fn parse_unkline() {
        assert_eq!(parse_command("/unkline *!*@badhost").unwrap(),
            Command::Unkline { mask: "*!*@badhost".to_owned() });
    }
    #[test]
    fn parse_wallops() {
        assert_eq!(parse_command("/wallops maintenance at 3am").unwrap(),
            Command::Wallops { message: "maintenance at 3am".to_owned() });
    }
    #[test]
    fn parse_wallops_alias_wall() {
        assert_eq!(parse_command("/wall test message").unwrap(),
            Command::Wallops { message: "test message".to_owned() });
    }

    // ─── B7 utility command tests ────────────────────────────────────
    #[test]
    fn parse_set_simple() {
        assert_eq!(parse_command("/set nick alice").unwrap(),
            Command::Set { name: "nick".to_owned(), value: "alice".to_owned() });
    }
    #[test]
    fn parse_set_multi_word_value() {
        assert_eq!(parse_command("/set away_msg gone for lunch").unwrap(),
            Command::Set { name: "away_msg".to_owned(), value: "gone for lunch".to_owned() });
    }
    #[test]
    fn parse_set_clears_when_no_value() {
        assert_eq!(parse_command("/set nick").unwrap(),
            Command::Set { name: "nick".to_owned(), value: String::new() });
    }
    #[test]
    fn parse_get() {
        assert_eq!(parse_command("/get nick").unwrap(),
            Command::Get { name: "nick".to_owned() });
    }
    #[test]
    fn parse_alias() {
        assert_eq!(parse_command("/alias hi /msg #test hi").unwrap(),
            Command::Alias { name: "hi".to_owned(), command: "/msg #test hi".to_owned() });
    }
    #[test]
    fn parse_unalias() {
        assert_eq!(parse_command("/unalias hi").unwrap(),
            Command::Unalias { name: "hi".to_owned() });
    }
    #[test]
    fn parse_bind() {
        assert_eq!(parse_command("/bind ^R /clear").unwrap(),
            Command::Bind { key: "^R".to_owned(), command: "/clear".to_owned() });
    }
    #[test]
    fn parse_unbind() {
        assert_eq!(parse_command("/unbind ^R").unwrap(),
            Command::Unbind { key: "^R".to_owned() });
    }
    #[test]
    fn parse_eval() {
        assert_eq!(parse_command("/eval Hello $nick").unwrap(),
            Command::Eval { text: "Hello $nick".to_owned() });
    }
    #[test]
    fn parse_source() {
        assert_eq!(parse_command("/source ~/.nirc/startup.nrc").unwrap(),
            Command::Source { file: "~/.nirc/startup.nrc".to_owned() });
    }

    // ─── B8 window management command tests ──────────────────────────
    #[test]
    fn parse_win_no_arg() {
        assert_eq!(parse_command("/win").unwrap(),
            Command::Win { index: None });
    }
    #[test]
    fn parse_win_with_index() {
        assert_eq!(parse_command("/win 3").unwrap(),
            Command::Win { index: Some(3) });
    }
    #[test]
    fn parse_win_list() {
        assert_eq!(parse_command("/win list").unwrap(),
            Command::WinList);
    }
    #[test]
    fn parse_win_new() {
        assert_eq!(parse_command("/win new").unwrap(),
            Command::WinNew);
    }
    #[test]
    fn parse_win_close_no_target() {
        assert_eq!(parse_command("/win close").unwrap(),
            Command::WinClose { target: None });
    }
    #[test]
    fn parse_win_close_with_target() {
        assert_eq!(parse_command("/win close #test").unwrap(),
            Command::WinClose { target: Some("#test".to_owned()) });
    }
    #[test]
    fn parse_win_name() {
        assert_eq!(parse_command("/win name mywindow").unwrap(),
            Command::WinName { name: "mywindow".to_owned() });
    }

    // ─── Phase D — Matrix command tests ─────────────────────────────
    #[test]
    fn parse_matrix_login_full() {
        assert_eq!(parse_command("/matrix login @alice:matrix.org hunter2").unwrap(),
            Command::MatrixLogin {
                user_id: Some("@alice:matrix.org".to_owned()),
                password: "hunter2".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_login_password_only() {
        assert_eq!(parse_command("/matrix login hunter2").unwrap(),
            Command::MatrixLogin {
                user_id: None,
                password: "hunter2".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_login_multi_word_password() {
        assert_eq!(parse_command("/matrix login @alice:matrix.org my secret password").unwrap(),
            Command::MatrixLogin {
                user_id: Some("@alice:matrix.org".to_owned()),
                password: "my secret password".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_logout() {
        assert_eq!(parse_command("/matrix logout").unwrap(),
            Command::MatrixLogout);
    }
    #[test]
    fn parse_matrix_create() {
        assert_eq!(parse_command("/matrix create My Room").unwrap(),
            Command::MatrixCreateRoom {
                name: "My".to_owned(),
                alias: Some("Room".to_owned()),
            });
    }
    #[test]
    fn parse_matrix_create_name_only() {
        assert_eq!(parse_command("/matrix create TestRoom").unwrap(),
            Command::MatrixCreateRoom {
                name: "TestRoom".to_owned(),
                alias: None,
            });
    }
    #[test]
    fn parse_matrix_invite() {
        assert_eq!(parse_command("/matrix invite @bob:matrix.org").unwrap(),
            Command::MatrixInvite {
                user_id: "@bob:matrix.org".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_members_no_arg() {
        assert_eq!(parse_command("/matrix members").unwrap(),
            Command::MatrixMembers { room: None });
    }
    #[test]
    fn parse_matrix_members_with_room() {
        assert_eq!(parse_command("/matrix members #test:matrix.org").unwrap(),
            Command::MatrixMembers { room: Some("#test:matrix.org".to_owned()) });
    }
    #[test]
    fn parse_matrix_who_alias() {
        assert_eq!(parse_command("/matrix who").unwrap(),
            Command::MatrixMembers { room: None });
    }
    #[test]
    fn parse_matrix_whoami() {
        assert_eq!(parse_command("/matrix whoami").unwrap(),
            Command::MatrixWhoami);
    }
    #[test]
    fn parse_matrix_verify_user_only() {
        assert_eq!(parse_command("/matrix verify @bob:matrix.org").unwrap(),
            Command::MatrixVerify {
                user_id: "@bob:matrix.org".to_owned(),
                device_id: None,
            });
    }
    #[test]
    fn parse_matrix_verify_full() {
        assert_eq!(parse_command("/matrix verify @bob:matrix.org DEVICEID").unwrap(),
            Command::MatrixVerify {
                user_id: "@bob:matrix.org".to_owned(),
                device_id: Some("DEVICEID".to_owned()),
            });
    }
    #[test]
    fn parse_matrix_devices() {
        assert_eq!(parse_command("/matrix devices").unwrap(),
            Command::MatrixDevices);
    }
    #[test]
    fn parse_matrix_backfill_no_arg() {
        assert_eq!(parse_command("/matrix backfill").unwrap(),
            Command::MatrixBackfill { count: None });
    }
    #[test]
    fn parse_matrix_backfill_with_count() {
        assert_eq!(parse_command("/matrix backfill 100").unwrap(),
            Command::MatrixBackfill { count: Some(100) });
    }
    #[test]
    fn parse_matrix_react() {
        assert_eq!(parse_command("/matrix react $event123 👍").unwrap(),
            Command::MatrixReact {
                event_id: "$event123".to_owned(),
                emoji: "👍".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_reply() {
        assert_eq!(parse_command("/matrix reply $event123 hello there").unwrap(),
            Command::MatrixReply {
                event_id: "$event123".to_owned(),
                body: "hello there".to_owned(),
            });
    }
    #[test]
    fn parse_matrix_unknown_subcommand() {
        assert!(parse_command("/matrix frobnicate").is_none());
    }
    #[test]
    fn parse_matrix_no_subcommand() {
        assert!(parse_command("/matrix").is_none());
    }

    // ─── ADC command tests ─────────────────────────────────────
    #[test]
    fn parse_adc_search() {
        assert_eq!(parse_command("/adc search mp3 rock").unwrap(),
            Command::AdcSearch { query: "mp3 rock".to_owned() });
        // alias: /dc
        assert_eq!(parse_command("/dc search flac").unwrap(),
            Command::AdcSearch { query: "flac".to_owned() });
    }
    #[test]
    fn parse_adc_search_no_query() {
        assert!(parse_command("/adc search").is_none());
    }
    #[test]
    fn parse_adc_users() {
        assert_eq!(parse_command("/adc users").unwrap(), Command::AdcUsers);
    }
    #[test]
    fn parse_adc_broadcast() {
        assert_eq!(parse_command("/adc broadcast hello everyone").unwrap(),
            Command::AdcBroadcast { body: "hello everyone".to_owned() });
        // alias: /dc bcast
        assert_eq!(parse_command("/dc bcast test msg").unwrap(),
            Command::AdcBroadcast { body: "test msg".to_owned() });
        // alias: /dc hubmsg
        assert_eq!(parse_command("/dc++ hubmsg hi").unwrap(),
            Command::AdcBroadcast { body: "hi".to_owned() });
    }
    #[test]
    fn parse_adc_broadcast_no_body() {
        assert!(parse_command("/adc broadcast").is_none());
    }
    #[test]
    fn parse_adc_unknown() {
        assert!(parse_command("/adc frobnicate").is_none());
    }
}