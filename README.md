# nirc-rs

A multi-protocol terminal chat client written in Rust.

![screenshot](./nirc-rs.png)

nirc-rs puts IRC, Matrix, ADC/DC++, Discord, Stoat and DCTS in one keyboard-driven
terminal window, laid out the way naim was: a chat area, a one-line status
bar on top, a one-line input bar below, and a window list on the right. No
browser engine, no JavaScript runtime.

**Version:** 0.18.2
**License:** GPL-3.0-or-later
**Author:** Jeremy Anderson — dcos.net
**Repository:** https://github.com/dcosnet/nirc-rs

---

## Architecture

| Subsystem | Responsibility |
|-----------|---------------|
| **Protocol backends** | One module per protocol (`irc.rs`, `matrix.rs`, `adc.rs`, `discord.rs`, `stoat.rs`, `dcts.rs`), each speaking its own wire format and turning traffic into the shared `ChatMessage` type. `dcc.rs` handles IRC file transfers. |
| **Engine** | `Dispatcher` routes commands to the right connection and events back to the UI; `NotifyEngine` decides what deserves a bell or desktop notification; `Vault` keeps credentials encrypted at rest. |
| **Core** | `App` owns the windows (input line, history, scroll position, unread count per window); `Command` is every slash command the client understands; `VarStore` holds variables, aliases and key bindings. |
| **TUI** | ratatui widgets: the chat view, window list, status and input bars, F1 menu bar and the debug console. |

Each protocol is a cargo feature. All five are on by default; build a smaller
client with flags to the build script, for example `./build.sh --irc` for IRC
only or `./build.sh --irc --matrix`; `./build.sh --help` lists them.
IRC is always present: it carries the Status window and command routing.

---

## Protocols

| Protocol | Transport | What works |
|----------|-----------|------------|
| **IRC** | TLS (6697) or plain | SASL PLAIN and EXTERNAL (client certificate), IRCv3 tags, server-time, away-notify, ISUPPORT, CTCP replies, operator commands, `/raw`. File transfers over DCC SEND (see below). |
| **Matrix** | HTTPS (matrix-sdk 0.18) | Password, access-token or SSO login; Megolm end-to-end encryption with a SQLite crypto store; rooms, invites, members, replies; SAS device verification; session resume. |
| **ADC/DC++** | TCP | Hub login with a persistent client identity (CID = Tiger(PID)) and hub passwords, broadcast and private chat, user list, token-matched search results, downloads from active peers (`DRCM`/`DCTM`, then `CGET`). |
| **Discord** | Gateway WebSocket + REST | Bot accounts: IDENTIFY with the message-content intent, RESUME after reconnects, guild and channel messages, `/me`, join by invite, leave, members, server list. Channel and guild names resolve to IDs. |
| **Stoat** | WebSocket + REST (`api.stoat.chat`) | Bot or user session token; servers, channels and DMs as windows (`#name`, `#name@Server` when names clash); messages, edits, `/me`, join by invite, leave, members; ping keepalive, rate-limit retry and reconnect. |
| **DCTS** | socket.io 4 over WebSocket | Self-hosted [dcts-shipping](https://github.com/hackthedev/dcts-shipping) servers: password login with the server's SHA-256 proof of work, optional account creation, stored member id and token, text channels as windows (`#name`, `#name@Category` when names clash), history and room join for `auto_join` channels, messages (HTML on the wire, plain text here), edits, `/me`, reconnect. |

Protocol commands are namespaced (`/matrix …`, `/adc …`, `/discord …`, `/stoat …`, `/dcts …`).

Valour is not supported: its servers accept only end-to-end encrypted
messages in Valour's own key and envelope format, which only its .NET SDK
implements.

---

## Terminal interface

### Windows

Every window keeps its own message buffer, input line, cursor, command
history, scroll position and unread count.

`Ctrl-N` catches up first: it goes to the window with the newest unseen
message, then to the others by how many messages are waiting in them. Once
you have seen them all it walks through the windows in the order they were
opened, across all protocols. Only messages from people count, not joins or
server notices. The status bar shows how many windows are active.

The mouse wheel scrolls the window, or the window list when the pointer is on
it. Click a name in the list to show that window. To select text as usual,
hold `Shift` while dragging (`Option` in some macOS terminals), or type
`/set mouse off`.

nirc-rs notices when it runs in tmux, ttmux, tuiui, GNU screen or Zellij;
`/version` shows which. The mouse works in all of them without settings
there. `/help` names the keys the
multiplexer keeps for itself, such as `Ctrl-B` in tmux.

If drawings show only 8 colours in tmux, tmux takes your terminal for a plain
`xterm`. nirc-rs says so in the `Status` window when it starts. Reattach with
`tmux -T 256,RGB attach`, or put this in `~/.tmux.conf`:

    set -as terminal-features ',xterm:256:RGB'

Everything that belongs to no conversation (server messages, errors, command
output, notices from services) goes to the one `Status` window. With several
networks each line there names its network. ADC hubs keep their own window,
because the hub is the chat room. Quits and nickname changes show in the
channels the person is in.

### Several IRC networks

Be on as many IRC networks as you like. What you type goes to the network of
the window you type it in, with the nickname you have there. If two networks
have a window of the same name, the second is called `#rust@oftc`. That form
works in commands too: `/msg #rust@oftc hello`, `/join #rust@oftc`,
`/whois bob@oftc`. Commands typed in `Status` go to the network connected last;
`/network` lists the networks and `/network oftc` chooses one.

### History from servers and bouncers

Servers and bouncers with `chathistory` (soju, for example) are asked for the
last 100 messages when you join a channel, and for private messages of the last
two days. The playback of ZNC is understood as well. Old messages are put where
they belong in time, once, and cause no alerts. `history = 0` in a server's
settings turns it off.

### Searching

`/search word` goes to the newest message in the window that contains the word;
`/search` alone goes on to the next older one. The time of the message found is
shown inverted. `/search -all word` lists the matches of all windows in `Status`.

### Pasting, and ASCII art

A paste goes into the input line and is sent with Enter, at most 4 lines at
once, so that a wrong paste does not flood a channel. The input line holds
4 KiB.

`/art` switches ASCII art mode on: there is no limit on the lines, and the line
holds 256 KiB. Leading spaces, empty lines and mIRC colour codes stay as they
are, ANSI colours are removed, and a `/` or `$` in a drawing is not taken as a
command or variable. A yellow warning in the bottom right corner shows that the
mode is on and how much is still to be sent. Esc stops the sending, `/art off`
ends the mode. A server can still disconnect you for sending too much at once;
`/art 500` waits 500 milliseconds between lines.

### SOCKS5 and Tor

`irc_proxy = "127.0.0.1:9050"` under `[global]` sends every IRC connection
through a SOCKS5 proxy, here Tor; `proxy = "..."` under a `[[servers]]` entry
does so for that server, and `proxy = "none"` connects it directly. A login is
written `user:password@host:port`. The proxy looks up the server's name, so
`.onion` addresses work and no lookup happens on your side. DCC transfers are
refused on such a connection because they would go around the proxy. The setting
is for IRC only, not for the other protocols.

The window list (`F4`: Auto / Visible / Hidden) shows a protocol badge,
unread marks and the active window.

### Menu bar

`F1` opens a QBasic-style menu bar: arrows move, Enter runs, Escape closes.
Items either run a command directly or pre-fill the input line (`/connect `,
`/source `…) for you to finish. The View menu has **Redraw Screen** and
**Debug Console** (a drop-down log view; Escape closes it).

### Input

Cursor movement and deletion respect UTF-8 character boundaries; pasted
text lands at the cursor; Up/Down walk per-window history; Tab completes
nicks and commands, or moves to the next window on an empty line. A line
starting with `//` is sent as text with one slash removed, so `//help`
says "/help" in the channel. Any other unknown `/command` goes to a plugin
command of that name, or is reported as unknown — it is never sent as chat.

### Colours

The palette follows naim's colour slots. Built-in themes: `default`,
`solarized`, `gruvbox`, `dracula`; any colour can be overridden under
`[appearance.custom_colors]`.

Messages show IRC formatting (mIRC colours 0-98, hex colours, bold, italic,
underline, strikethrough, reverse) and ANSI colour sequences. ANSI art in
UTF-8 or code page 437 keeps its spacing; give it a window at least as wide
as the drawing. Logs are written without codes.

All 9,801 pairs of text and background colour work. Where the terminal takes
24-bit colour, the extended colours (16-98) and hex colours are shown exactly
as drawn; elsewhere as the nearest of 256. nirc-rs finds out by itself, but
ssh does not pass that on for every terminal: if art looks slightly off, type
`/set colors 24bit`. The basic colours 0-15 follow your terminal's theme in
ordinary text. In drawings they are shown as mIRC does, so that they blend
with the extended ones; `/set mirc_colors on` does so everywhere, `off`
nowhere. To keep either setting, put it in the config file.

---

## Security

- **Transport:** TLS through rustls with the webpki root store; plain
  connections only where a server entry says `tls = false`.
- **Identity vault:** `~/.nirc/vault.json`, AES-256-GCM with an Argon2id
  key (64 MiB, 3 passes). `/vault create` refuses to overwrite an existing
  vault. The key is zeroized when the vault is locked or dropped.
- **ADC guards:** lines over 4 KiB are dropped; chat is rate-limited per
  user (20 messages per 5 s); downloads only connect to a peer's advertised
  public address (private, loopback and reserved ranges are refused, so a
  hub cannot aim a download at your LAN); paths with `..` are refused;
  downloads are capped at 2 GiB.
- **DCC guards:** offered file names are reduced to a bare name, files are
  written to a `.part` file and renamed only when complete, and existing
  files are never overwritten (`name (1).ext`).
- **Discord and Stoat:** REST errors are reported with the server's message
  instead of being treated as success; Stoat retries a rate-limited call
  once after the `retry_after` the server gives.

---

## File transfers (IRC DCC)

```
/sendfile alice ~/share/notes.pdf     # offer a file to alice
/acceptfile 3                         # accept incoming offer 3
/acceptfile 3 ~/inbox                 # … into a chosen folder
/transfers                            # list transfers
```

nirc-rs offers files with standard `DCC SEND`: it listens on a free port,
announces it, and the peer has 120 s to connect. Your address in the offer
comes from the server entry's `dcc_ip` setting, else from the local
interface that routes outward — set `dcc_ip` to your public address when
you are behind NAT. Incoming offers appear with an id; nothing is received
until you accept, unless the sender is listed in `[transfers]
auto_accept_from`. Received files go to `[transfers] download_dir`, or the
desktop Downloads folder. Each completed transfer reports its SHA-256.

ADC downloads use `/adc get <sid> <path>` and save to the same folder.

---

## Extensibility

### Plugins

Plugins are shared libraries in `~/.nirc/plugins/` named `libnirc_*.so`
(`.dylib` on macOS), loaded at start-up. Each exports:

```rust
extern "C" fn nirc_plugin_create() -> *mut dyn nirc::plugins::Plugin;
```

A plugin can hook messages, commands, connections and shutdown, and can
register commands: a plugin that registers `greet` answers `/greet`. The
built-in URL detector is written the same way. `/plugins`, `/plugin-load`,
`/plugin-unload`, `/plugin-enable` and `/plugin-disable` manage them.

### Variables, aliases, key bindings

- **Variables** (`/set`, `/get`): expand as `$name` or `${name}` in commands
  and messages.
- **Aliases** (`/alias`, `/unalias`): command templates with `$1`, `$2`, …
  and `$*`. `/alias hi /msg $1 hello $2` makes `/hi alice there` send
  `/msg alice hello there`.
- **Key bindings** (`/bind`, `/unbind`): `^R`, `M-Tab`, `F5`, `Ctrl-W` and
  so on, mapped to a command; a bound key runs before the built-in one.

`/set`, `/alias` and `/bind` without arguments list what is defined.
`/eval <text>` expands variables and runs the result; `/source <file>` runs
a file of commands line by line (nested `/source` and `/quit` are skipped).

---

## Logging

One log file per window under `$XDG_DATA_HOME/nirc/logs/`
(`~/.local/share/nirc/logs/`), in naim's format:

```
[12:00:01] <alice> message body          (channel text)
[12:00:15] *alice* PM text               (private message)
[12:00:22] *** server notice             (system message)
[12:00:30] -nick- notice body            (notice)
[12:00:45] * nick action text            (/me)
[12:01:00] *** Error: description        (error)
[12:01:15] [FILE] filename.ext           (file transfer event)
```

A file past 10 MiB rotates to `.log.1`, `.log.2`, … Write errors are logged,
never fatal. Scrollback is also saved per window under `~/.nirc/history/`
and reloaded at start-up.

---

## Notifications

A highlight (your nick or a word in `extra_highlight_words`) or a private
message rings the terminal bell and, with `desktop_enabled = true`, shows a
desktop notification through `notify-send` (libnotify) when it is installed.
`debounce_ms` (default 2000) keeps busy channels from flooding you.

---

## Command reference

`/help` in the client prints the same list.

### Connection and session

| Command | Description |
|---------|-------------|
| `/connect <protocol> <name\|address>` | Connect to a configured server or an address |
| `/disconnect [protocol\|network]` | Close one IRC network, every connection of that protocol, or all |
| `/network [name]` | List the IRC networks, or choose the one `Status` commands go to |
| `/newconn [label] [protocol]` | New connection context |
| `/server [server] [port]` | Change server address |
| `/quit [reason]` | Disconnect everything and exit |

### Windows

| Command | Description |
|---------|-------------|
| `/jump [target]` | Switch to a named window, or the next one |
| `/jumpback` | Return to the previous window |
| `/close [target]` | Close a window (parts an IRC channel) |
| `/query <name>` (`/open`) | Open a query window |
| `/win [N]`, `/win list`, `/win new`, `/win close [name]`, `/win name <name>` | Window management |
| `/winlist [auto\|visible\|hidden]` | Window list visibility |
| `/search [-all] [text]` | Find text; without text, the next older match |
| `/art [on\|off\|ms]` | ASCII art mode: paste drawings of any size, with an optional pause between lines |
| `/clear`, `/clearall` | Clear this window, or all |

### Channels and messages

| Command | Description |
|---------|-------------|
| `/join <channel>`, `/part [channel]` | Join or leave |
| `/names`, `/topic`, `/who`, `/list` | Channel queries |
| `/op`, `/deop`, `/kick`, `/invite`, `/mode` | Channel operations |
| `/msg <target> <text>` | Private message |
| `/me <text>` | Action, on whatever protocol owns the window |
| `/notice <target> <text>`, `/ctcp <target> [request]` | IRC notice, CTCP |
| `/say <text>`, `/echo <text>` | Send text; print locally |
| `/dm <nick> [text]` | Open a query and optionally send |
| `/nick`, `/away [msg]`, `/whois` | Your identity and others' |
| `/ignore <nick>`, `/unblock <nick>` | Ignore list |
| `/watch <nick>` (`/monitor`) | Online notification |

### IRC operator

`/oper <name> <pass>`, `/kill <nick> [reason]`, `/kline <mask> [duration] [reason]`,
`/unkline <mask>`, `/wallops <text>`, `/raw <line>` (`/quote`).

### File transfers

| Command | Description |
|---------|-------------|
| `/sendfile <nick> <path>` | Offer a file over IRC DCC |
| `/xfer irc <nick> <path>` | Same, naming the protocol |
| `/acceptfile <id> [folder]` | Accept an incoming offer |
| `/transfers` | List transfers |

### Identity vault

`/vault create <password>`, `/vault unlock <password>`, `/vault lock`,
`/vault add <name> <protocol> <credentials>`, `/vault remove <name>`, `/vault list`.

### Variables and scripting

`/set [var] [value]`, `/get <var>`, `/alias [name] [command]`, `/unalias <name>`,
`/bind [key] [command]`, `/unbind <key>`, `/eval <text>`, `/source <file>`.

### Protocol commands

- **Matrix:** `/matrix login [user] <pass>`, `logout`, `create <name> [alias]`,
  `invite <user_id>`, `members [room]`, `whoami`, `devices`,
  `verify <user> [device]`, `verify-confirm`, `verify-cancel`, `reply <event_id> <text>`
- **ADC/DC++:** `/adc search <query>`, `users`, `broadcast <text>`, `get <sid> <path>`
- **Discord:** `/discord join <invite>`, `leave <guild>`, `members <guild>`, `servers`
- **Stoat:** `/stoat join <invite>`, `leave <server_id>`, `members <server_id>`, `servers`
- **DCTS:** `/dcts channels`, `history <#channel>` (join and load the latest
  messages), `whoami` (member id and token to store)
- **Media:** `/url <url>`, `/video <url>`, `/image <url>` open the link in the
  desktop's browser, video player or image viewer.

### Other

`/save`, `/load [path]`, `/help`, `/version`, `/info`, `/plugins`.

---

## Key bindings

| Key | Action |
|-----|--------|
| `Enter` | Send |
| `Backspace` / `Delete` | Delete before / after the cursor |
| `Left` / `Right` | Move the cursor |
| `Home` / `End` | Previous / next window |
| `Insert` | Scroll to the bottom |
| `Ctrl-N` | Next active window: newest, then busiest, then in order |
| `Ctrl-B` | Previous active window |
| `Ctrl-P` | Previous buffer |
| `Ctrl-A` | Same as `Ctrl-N` |
| `Ctrl-Z` | Cycle through highlights |
| `Ctrl-W` | Delete the word before the cursor |
| `Ctrl-K` | Delete to the end of the line |
| `Ctrl-U` | Clear the input line |
| `Ctrl-L` | Clear the window |
| `Ctrl-V` | Toggle join/part/quit notices |
| `Ctrl-C` | Quit |
| `Tab` / `Shift-Tab` | Complete a nick, channel or command (again for the next match), or next / previous window on an empty line |
| `F1` | Menu bar |
| `F4` | Window list visibility |
| `PgUp` / `PgDn` | Scroll (PgUp holds the view; PgDn at the bottom releases it) |
| `Up` / `Down` | Command history |

Other Ctrl keys do nothing unless bound with `/bind`. Ctrl+Alt combinations
(how terminals report AltGr) type their character.

---

## Configuration

The file is `$XDG_CONFIG_HOME/nirc/config.toml` (`~/.config/nirc/config.toml`).
It is read at start-up, re-read within 5 s whenever it changes on disk, and
written by `/save`, which also records the servers and channels you are on
so the next start reconnects to them. `/load [path]` re-reads it, or another
file, on demand; a broken file leaves the running settings untouched.

```toml
[global]
nickname = "yournick"
realname = "Your Name"
log_level = "info"              # error | warn | info | debug | trace
auto_connect = ["libera"]       # server names to connect at start-up
# irc_proxy = "127.0.0.1:9050"  # SOCKS5 proxy for IRC, such as Tor

[[servers]]
name = "libera"
protocol = "irc"                # irc | matrix | adc | discord | stoat | dcts
address = "irc.libera.chat:6697"
tls = true
auto_join = ["#rust", "#nirc"]
auto_reconnect = true
# proxy = "127.0.0.1:9050"      # SOCKS5 for this server; "none" for direct
# history = 100                 # old messages to load per window, 0 for none

[servers.extra]
sasl_mechanism = "plain"        # plain | external
sasl_username = "your-account"
sasl_password = "your-password"
# dcc_ip = "203.0.113.7"        # address put in DCC offers (behind NAT)

[appearance]
theme = "default"               # default | solarized | gruvbox | dracula
show_timestamps = true
max_scrollback = 5000
mouse = true                    # false leaves the mouse to the terminal
colors = "auto"                 # auto | 24bit | 256
mirc_colors = "auto"            # colours 0-15 as in mIRC: auto (in art) | on | off

[appearance.custom_colors]
# accent = "#FF79C6"

[notifications]
desktop_enabled = true
bell_enabled = true
debounce_ms = 2000
extra_highlight_words = ["urgent"]

[transfers]
download_dir = "~/Downloads"    # empty: the desktop Downloads folder
auto_accept_from = []           # IRC nicks whose DCC offers are accepted

[keybindings]
# "F5" = "/connect irc libera"
```

### Matrix

```toml
[[servers]]
name = "matrix"
protocol = "matrix"
address = "https://matrix.org"
auto_join = ["#nirc:matrix.org"]

[servers.extra]
user_id = "@alice:matrix.org"
password = "…"
# sso = "true"                  # log in through the browser instead
# access_token = "syt_…"        # resume a session without a password
device_name = "nirc-rs"
```

With `sso = "true"` nirc-rs opens the homeserver's login page in your
browser and waits for the redirect on a 127.0.0.1 port.

### Discord and Stoat

```toml
[[servers]]
name = "mybot"
protocol = "discord"
address = "discord.com"
[servers.extra]
bot_token = "…"

[[servers]]
name = "stoat"
protocol = "stoat"
address = "stoat.chat"
[servers.extra]
bot_token = "…"                 # or: session_token = "…" for a user account
# api_base = "https://api.stoat.chat"   # another Stoat instance
```

### DCTS

```toml
[[servers]]
name = "dcts"
protocol = "dcts"
address = "https://chat.example.org"   # or host:port with tls = true/false
nickname = "alice"                     # display name for a new account
password = "…"
auto_join = ["#general"]               # history + room join on connect
[servers.extra]
login_name = "alice"                   # default: the nickname
# register = "true"                    # create the account if missing
# group = "0"                          # channel group to load
# member_id = "…"                      # from /dcts whoami: skips the
# token = "…"                          # password login on later starts
```

DCTS servers ban an address for ten minutes after five password logins and
do not reset that count when a login succeeds. nirc-rs logs in with the
password once per run and reuses the id and token on reconnects; store
`member_id` and `token` from `/dcts whoami` to skip the password entirely.

### ADC/DC++

```toml
[[servers]]
name = "hub"
protocol = "adc"
address = "hub.example.org:411"
password = "…"                  # if the hub asks for one
[servers.extra]
description = "nirc-rs user"
```

The client keeps a random private ID in `~/.nirc/adc.pid` so hubs see the
same client identity every session.

---

## Building and installing

nirc-rs builds from source with a current stable Rust toolchain (edition
2021) and a C compiler; Matrix support links the system SQLite library.

```sh
git clone https://github.com/dcosnet/nirc-rs.git
cd nirc-rs
cargo build --release
sudo install -Dm755 target/release/nirc-rs /usr/bin/nirc-rs
```

`packaging/` holds an Arch `PKGBUILD`, an RPM spec, a `.deb` builder
(`build-deb.sh`) and a static musl build script; all install the binary as
`/usr/bin/nirc-rs` with the man page `man/man1/nirc.1`.

---

## Quick start

```sh
nirc-rs
```

```
/connect irc irc.libera.chat:6697
/join #rust
```

See [QUICKSTART.md](QUICKSTART.md) for multi-protocol setup, the vault,
file transfers and key bindings, [BLOG.md](BLOG.md) for what this release
changed, and [NOTICES.md](NOTICES.md) for why the BitChat module was
withdrawn.

---

## Contributing

```sh
cargo test
cargo clippy --all-targets
```

Bug reports and patches: https://github.com/dcosnet/nirc-rs

---

## License

nirc-rs is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE) for the full text.
