# nirc-rs Quick Start Guide

Get connected in under five minutes.

---

## Prerequisites

- **Rust**, a current stable toolchain (edition 2021) — from your distribution or [rustup](https://rustup.rs/):
  ```sh
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  source $HOME/.cargo/env
  ```
- **A C compiler** (gcc or clang) — the TLS crypto backend (aws-lc) is C
- **SQLite** — Matrix support stores its encryption keys in SQLite
- **TLS:** nirc-rs uses rustls with the `webpki-roots` CA bundle. **No system OpenSSL is required.**

---

## Installation

### Build from source

```sh
git clone https://github.com/dcosnet/nirc-rs.git
cd nirc-rs
cargo build --release
```

The compiled binary is at `target/release/nirc-rs`. Install it to `/usr/bin`:

```sh
sudo install -Dm755 target/release/nirc-rs /usr/bin/nirc-rs
```

### Minimal builds (protocol feature flags)

Each protocol can be individually enabled or disabled at compile time.
This lets you build a minimal binary with only the protocols you need,
reducing binary size, compile time, and attack surface.

```sh
# IRC only (smallest, fastest compile)
./build.sh --irc

# IRC + Matrix only
./build.sh --irc --matrix

# IRC + Discord only
./build.sh --irc --discord

# All protocols (default)
cargo build --release
```

Available features: `irc` (always available), `adc`, `matrix`, `discord`,
`stoat`, `dcts`. Disabling a protocol removes its module,
enum variant, command paths, and dependencies (e.g. `matrix-sdk` is only
pulled in when the `matrix` feature is enabled).

---

## First Run

Launch nirc-rs (it takes no arguments). Without a configuration file it starts with defaults; `/save` writes `~/.config/nirc/config.toml`:

```sh
nirc-rs
```

You'll see a single **Status** tab. The input bar at the bottom is where you type messages and commands. All commands begin with `/`.

---

## Connecting to IRC

### Quick connect

The fastest way to start chatting — connect to Libera Chat over TLS:

```
/connect irc irc.libera.chat:6697
```

Wait a moment for the connection to establish (check the status bar). Then join a channel:

```
/join #rust
```

A new tab appears for `#rust`. Start typing to send messages.

### SASL authentication

Many IRC networks (including Libera) require or strongly prefer SASL for registered users. Configure it in `~/.config/nirc/config.toml`:

```toml
[global]
nickname = "yournick"
realname = "Your Name"
log_level = "info"
auto_connect = ["libera"]

[[servers]]
name = "libera"
protocol = "irc"
address = "irc.libera.chat:6697"
tls = true
auto_join = ["#rust", "#nirc"]

[servers.extra]
sasl_mechanism = "plain"
sasl_username = "your-registered-nick"
sasl_password = "your-account-password"
```

With `auto_connect` set, nirc-rs connects and joins channels automatically on every startup.

### Basic IRC commands

| Command | Description | Alias |
|---------|-------------|-------|
| `/join #channel` | Join a channel | `/j` |
| `/part` | Leave the current channel | `/close` |
| `/msg nick hello` | Open a private message | `/m` |
| `/me dances` | Send an action (`* yournick dances`) | — |
| `/names` | List users in the current channel | — |
| `/topic` | Show the channel topic | — |
| `/topic New topic` | Set the channel topic (requires ops) | — |
| `/whois nick` | Look up user information | `/wi` |
| `/nick newnick` | Change your nickname | — |
| `/away [msg]` | Set or clear away status | — |
| `/notice nick msg` | Send a notice | — |
| `/ctcp nick VERSION` | Send a CTCP request | — |
| `/raw PING :test` | Send a raw IRC line | `/quote` |

---

## Connecting to ADC/DC++

### Quick connect

```
/connect adc hub.example.com:2780
```

### Configured connection

```toml
[[servers]]
name = "adc-hub"
protocol = "adc"
address = "hub.example.com:2780"
tls = false
auto_join = []
```

Then connect with:

```
/connect adc adc-hub
```

A hub password goes in the server entry's `password`. Once connected:

```
/adc users                 # who is on the hub (nick, SID, share size)
/adc search ubuntu iso     # search; results list the SID and path
/adc get ABCD /share/ubuntu.iso   # download from that user
```

Downloads go to the `[transfers] download_dir` folder.

---

## Basic Usage

### Sending messages

Type in the input bar and press `Enter`. In a channel, the message goes to everyone. In a query (private message) window, it goes to that user.

### Changing your nickname

```
/nick newnick
```

The tab title and status bar update immediately to reflect your new nick.

### Joining and leaving channels

```
/join #channel    # join
/part             # leave the current channel
/join #chan1,#chan2  # join multiple channels (IRC)
```

### Switching between windows

- `Home` / `End` — cycle through previous / next window
- `Ctrl-N` — next active window (newest message, then busiest), then in the order windows were opened
- `Ctrl-B` — jump back to the previously active window
- `Ctrl-P` — go to previous buffer
- `Ctrl-A` — same as `Ctrl-N`
- Mouse — wheel scrolls, a click on a name in the window list shows it; `Shift`+drag selects text
- `Tab` — completes a nick, channel or command; on an empty line, the next window
- `F4` — toggle the window list sidebar

### Scrolling

- `PgUp` / `PgDn` — scroll the text of the window, one page at a time
- `PgUp` locks the view (new messages won't auto-scroll)
- `Insert` — scroll to the bottom and re-enable auto-scroll

---

## Key Bindings Cheat Sheet

| Key | Action |
|-----|--------|
| `Enter` | Send message / command |
| `Backspace` | Delete char before cursor (UTF-8 safe) |
| `Delete` | Delete char after cursor |
| `Left` / `Right` | Move cursor |
| `Home` / `End` | Prev / next window |
| `Insert` | Scroll to bottom (unlock auto-scroll) |
| `Ctrl-N` | Next active window, then in order |
| `Ctrl-B` | Jump back to previous window |
| `Ctrl-P` | Previous buffer |
| `Ctrl-A` | Same as `Ctrl-N` |
| `Ctrl-Z` | Cycle through highlights |
| `Ctrl-V` | Toggle join/part/quit notices |
| `Ctrl-W` | Delete word before cursor |
| `Ctrl-K` | Delete to end of line |
| `Ctrl-U` | Clear entire input line |
| `Ctrl-L` | Clear the window (F1 → View → Redraw Screen redraws) |
| `Ctrl-C` | Quit |
| `Tab` | Complete nick/command, or next window if empty |
| `F1` | Toggle dropdown menu |
| `F4` | Toggle window list |
| `PgUp` / `PgDn` | Scroll chat |
| `Up` / `Down` | Command history |

---

## File Transfers

### Sending a file

```
/sendfile nick /path/to/file.pdf
```

Or with the protocol-specific command:

```
/xfer irc nick /path/to/file.pdf
```

### Receiving a file

When someone offers you a file, the offer appears with an id. Accept it:

```
/acceptfile <transfer-id>              # into [transfers] download_dir
/acceptfile <transfer-id> ~/inbox/     # or a folder of your choice
```

Offers from nicks in `[transfers] auto_accept_from` are accepted without
asking. Behind NAT, set `dcc_ip` in the IRC server's `[servers.extra]` to
your public address so peers can reach your offers.

### Monitoring transfers

```
/transfers
```

The top status bar shows how many transfers are running and their progress.

- Files arrive as `name.part` and are renamed only when complete.
- An existing file is never overwritten; the new one becomes `name (1).ext`.
- Each completed transfer reports the SHA-256 of what was received.

---

## Encrypted Identity Vault

Store credentials securely in an AES-256-GCM encrypted vault:

```
/vault create your-password-here
/vault unlock your-password-here
/vault add libera irc nick=yournick;pass=xxx
/vault list
/vault lock
```

The vault file is at `~/.nirc/vault.json` (AES-256-GCM, Argon2id key). Keys are wiped from RAM on lock.

---

## Logging

Per-channel logs are written under `~/.local/share/nirc/logs/`, one folder per server, in naim-compatible format:

```
[12:34:56] <alice> hello world
[12:34:58] * bob waves
[12:35:00] -services- you are now identified
```

Files rotate at 10 MiB to `.log.1`, `.log.2`, …

---

## VPS Security Watcher

nirc-rs can tail system log files and surface security events as
high-visibility alerts in a dedicated **"VPS" tab**. This gives you
passive awareness of SSH brute-force bans, port scans, and firewall
drops without leaving your IRC client.

### Enable it

Add to `~/.config/nirc/config.toml`:

```toml
[security]
enabled = true
fail2ban_log = "/var/log/fail2ban.log"
auth_log = "/var/log/auth.log"
syslog_log = "/var/log/syslog"
caddy_log = "/var/log/caddy/access.log"
git_server_log = "/var/lib/gitea/log/gitea.log"
nginx_log = "/var/log/nginx/error.log"
apache_log = "/var/log/apache2/error.log"
varnish_log = "/var/log/varnish/varnishlog.log"
mariadb_log = "/var/log/mysql/error.log"
postgres_log = "/var/log/postgresql/postgresql-15-main.log"
nodejs_log = "/var/log/myapp/app.log"
laravel_log = "/var/www/myapp/storage/logs/laravel.log"
bagisto_log = "/var/www/bagisto/storage/logs/laravel.log"
min_level = "warning"        # "info", "warning", or "critical"
poll_interval_secs = 5
```

Only configure the logs you actually have — empty/missing paths are
silently skipped.

### Permissions

On most Linux systems, log files require group `adm`:

```sh
sudo usermod -aG adm $USER
# log out and back in for the group change to take effect
```

### What you'll see

A "VPS" tab appears in your winlist. Events stream in as red-bar alerts:

```
[02:15:33] ⚠ [sshd] Failed login user=admin (1 recent) from 203.0.113.50
[02:15:34] ⚠ [sshd] Failed login user=admin (2 recent) from 203.0.113.50
[02:15:36] ⚠ [fail2ban] fail2ban Ban 203.0.113.50 jail=sshd (3 failed attempts before ban)
```

Alerts also appear in your active tab (full-width red bar) so you see
them even if you're not looking at the VPS tab.

### Sources detected

| Source | Events |
|--------|--------|
| fail2ban.log | `Ban <ip>` / `Unban <ip>` per jail |
| auth.log | sshd `Failed password`, `Accepted publickey`, `Invalid user` |
| syslog | portsentry `attackalert`, kernel `nftables: drop:`, `iptables DROP` |
| Caddy log | HTTP 5xx, 429 rate limits, TLS handshake errors, handler panics |
| Git server log (Gitea format) | `[E]`/`[F]` errors, panics, database errors, webhook failures, failed logins |
| nginx error log | `[emerg]`/`[crit]`/`[alert]`, SSL handshake failures, upstream timeouts |
| Apache error log | `[emerg]`/`[crit]`/`[alert]`, SSL errors, mod_security denials |
| Varnish log | Backend `sick` transitions, 5xx responses, fetch errors |
| MariaDB error log | Page corruption, OOM, crashed tables, aborted connections |
| PostgreSQL log | `PANIC`, `FATAL` (too many clients, auth failures), disk full |
| Node.js log | OOM crashes, uncaught exceptions, EADDRINUSE, ECONNREFUSED |
| Laravel log | `.EMERGENCY`/`.ERROR`, queue job failures |
| Bagisto log | Payment gateway errors, order failures, cart errors, cache flushes |

---

## Getting Help

Inside nirc-rs, type:

```
/help
```

This lists all available slash-commands. Press `F1` to open the menu bar.
The full reference is in [README.md](README.md) and `man nirc`.

For bug reports or contributions: https://github.com/dcosnet/nirc-rs