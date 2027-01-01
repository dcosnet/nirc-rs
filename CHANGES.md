# nirc-rs — Patch Summary

This file summarizes the patch batches applied to nirc-rs, newest first.

---

## 0.18.2 — Scrolling by lines

**Date:** 2027-01-01

- `PgUp` and `PgDn` scroll one page of lines; they moved by ten messages, which
  did nothing in a window with a few long ones, after `/help` for example.
- Every line can be reached, also the first lines of a message taller than the
  window.
- The mouse wheel scrolls three lines at a time.

---

## 0.18.1 — Large pastes, ASCII art mode

**Date:** 2026-12-31

- A paste of more than 1024 characters no longer blocks the keyboard. In
  terminals that do not mark pastes (GNU screen, for example) the rest of it and
  every key after it, Ctrl-C too, stayed unread until more keys were pressed.
- Such a paste is recognised and put into the input line in one go; its line
  ends do not send anything.
- The input line holds 4 KiB, and a notice says when a paste is too long for it.
- One very long line counts as the number of IRC messages it becomes, so that it
  cannot flood a channel.
- `/art`: ASCII art mode, for drawings of any size, with a warning in the corner.
  Esc stops the sending; `/art 500` waits between the lines.

---

## 0.18.0 — Several networks, history, search, proxy

**Date:** 2026-12-31

- Several IRC networks at once, each of them for reading and writing. A message
  goes to the network of its window, never to another one. Windows of the same
  name on two networks are kept apart as `#rust` and `#rust@oftc`, with their
  own logs and history. Each network has its own nickname. `/network` chooses
  where commands typed in `Status` go; `/disconnect oftc` leaves one network.
- History from servers and bouncers (`chathistory`, ZNC playback): messages
  missed while away are put in their place in time, without repeats or alerts.
- `/search text`, then `/search` for older matches; `/search -all text` for all
  windows.
- SOCKS5 proxy for IRC, also with a login and for Tor's `.onion` addresses:
  `irc_proxy` for all servers or `proxy` for one.
- Scrolling back reaches everything that is kept (`max_scrollback`), not only
  the last 500 messages.
- A server's last words after `/disconnect` go to `Status`.

---

## 0.17.0 — All the colours in tmux

**Date:** 2026-12-30

- When tmux takes the terminal for one with 8 colours, the `Status` window
  says so at start and shows how to get all colours: `tmux -T 256,RGB attach`,
  or a `terminal-features` line in `~/.tmux.conf`.

---

## 0.16.0 — Exact colours

**Date:** 2026-12-30

- IRC colours 16-98, hex colours and 24-bit ANSI colours are shown exactly on
  terminals with 24-bit colour, tmux included. On others the nearest of the
  256 colours is used; some extended colours came out much too light.
- `colors = "auto"`, `"24bit"` or `"256"` under `[appearance]`, or
  `/set colors 24bit`, for when the terminal does not say what it can do.
- Blocks of one colour blend. In drawings (block characters, background
  colours or extended colours) the colours 0-15 are the ones of mIRC, so red 4
  equals red 52. Ordinary text keeps the colours of your terminal's theme.
  `mirc_colors = "on"` or `"off"` decides it for all messages.
- Blocks are never sent as bold: many terminals brighten bold text but not
  its background. In ANSI colours, bold plus 30-37 gives the bright colour.
- Tested with all 9,801 pairs of text and background colour.

---

## 0.15.0 — Mouse, tmux and friends

**Date:** 2026-12-30

- The mouse wheel scrolls the window, the window list when the pointer is on
  it, and the debug console.
- A click on a name in the window list shows that window.
- `mouse = false` under `[appearance]`, or `/set mouse off`, leaves the mouse
  to the terminal. `Shift`+drag selects text either way.
- tmux, ttmux, tuiui, GNU screen and Zellij are recognised, also when one
  runs inside another. `/help` names the keys they keep for themselves, and
  `/version` shows where nirc-rs runs.
- The title of the terminal or pane is put back on exit.
- While you read back, new messages no longer move the text.
- Scrolling up stops at the oldest message, so scrolling down reacts at once.

---

## 0.14.0 — One Status window, active windows first

**Date:** 2026-12-30

Windows:

- `Ctrl-N` goes to the window with the newest unseen message, then to the
  ones with the most messages waiting, then through all windows in order.
  `Ctrl-A` and `/jump` without a name do the same.
- One `Status` window holds all server messages, errors and command output.
  Private messages open a window per person; they shared one named after
  your own nickname, where a reply went to yourself.
- Quits and nickname changes show in the channels the person is in.
- `Tab` completes nicknames, channels and commands. `Shift-Tab` works.
- Times are shown and logged in local time.
- The status bar counts active windows, not the lines of the current one.
- Highlights match whole names, also names with `-`, `[` and the like.
- `Ctrl-V` hides join, part and quit notices; it had no effect.
- Closing a window keeps `Ctrl-B` and scroll positions right.
- Text typed in Status is refused instead of being sent to "Status".

Connections:

- After a reconnect, all joined channels are joined again, with their keys.
- A taken nickname no longer stops the connection: another one is used until
  yours is free. A refused `/nick` leaves the name as it was.
- What cannot be sent is reported; it looked as if it had been sent.
- Long messages are split instead of being cut off by the server.
- Connecting gives up after 30 seconds and tries again. `/disconnect` works
  while waiting. Failures are shown, not only logged.
- `/join #channel key` works. `realname` and a server's own `nickname` are
  used for IRC. `/quit` says goodbye to the server.

Stability:

- Messages keep arriving while keys are pressed. Pasted lines stay one
  message each and are sent on Enter.
- After a crash the terminal is usable, and the saved history is intact.
- History is written only for windows that changed.

Building:

- `./build.sh --irc`, `--matrix`, `--discord`, `--adc`, `--stoat`, `--dcts`
  choose the clients to build in. The tests run for every choice.

---

## 0.13.0 — Colours and ANSI art

**Date:** 2026-12-30

- **IRC formatting** is shown: colours 0-98 with backgrounds, hex colours,
  bold, italic, underline, strikethrough, reverse and reset. ANSI colour
  sequences (16, 256 and RGB) work too. Any other control character or
  escape sequence is dropped.
- **ANSI art** keeps its shape: leading and repeated spaces stay, and so do
  spaces at the end of a line. Lines that are not UTF-8 are decoded as code
  page 437 (DOS art) or Windows-1252; such a line ended the connection.
- Long messages show every word. The part of the first row that the sender's
  name takes up was missing from the text.
- On IRC, text in angle brackets such as `<stdio.h>` is shown as typed.
  Markup tags stay available on the other protocols.
- A desktop notification for a long message with non-ASCII text could end
  the program; the text is cut between characters.
- A line that arrives in several parts is complete even when a command is
  sent in between.
- Logs, notifications and nick highlights use the text without codes.

---

## 0.12.0 — DCTS

**Date:** 2026-12-25

- **DCTS client** for self-hosted dcts-shipping servers (`dcts` feature,
  on by default). socket.io 4 over WebSocket with the server's ping
  timing; password login (`userLogin`), account creation with
  `register = "true"`, SHA-256 proof of work when the server asks
  (difficulty capped at 7), channel tree as windows, history and room
  join for `auto_join` channels and `/dcts history`, messages and `/me`
  (HTML escaped out, converted to text in), edit notices, server errors
  and slow-mode waits shown, reconnect with backoff. The member id and
  token are reused across reconnects and can be stored as `member_id` /
  `token` (`/dcts whoami`), because the server bans an address after five
  password logins.
- The git server log watcher reads any Gitea-format log; its setting is
  `git_server_log` and its events use the `git-server` category.
- Install instructions put the binary in `/usr/bin`; repository links
  point at github.com/dcosnet/nirc-rs.
- Tested against a stand-in server on socket.io 4.8.4 (the version DCTS
  uses): login, account creation, proof of work, history, send and the
  HTML round trip. `cargo test dcts::tests::live_server -- --ignored`
  runs the same check against a real server (`NIRC_DCTS_TEST_*`).
- **Valour not added:** it accepts only end-to-end encrypted messages in
  its own key-log and envelope format (see README).

## 0.11.0 — Stoat, IRC DCC, Working ADC

**Date:** 2026-12-25

### Protocols

- **Stoat** client written from the API: bot or session token login,
  WebSocket events with ping keepalive and reconnect, servers, channels
  and DMs as windows, messages, edits, `/me`, invites, members, rate-limit
  retry. `api_base` selects another instance.
- **Spacebar and Nerimity removed**; their modules carried no network code.
- **IRC file transfers use standard DCC SEND** (`/sendfile`, `/xfer irc`,
  `/acceptfile`). `dcc_ip` sets the address put in offers. The yamux/Noise
  transfer engine and its NAIM handshake are gone.
- **ADC works against real hubs.** Messages are matched on type letter plus
  command (`BINF`, `IGPA`, `DCTM`…); before this nothing matched. The client
  ID is Tiger(PID) with the PID kept in `~/.nirc/adc.pid`, hub passwords
  answer `IGPA` with Tiger(password ‖ data), searches carry a token and
  results are matched back to the query, private chat works, and
  `/adc get` downloads from active peers (`DRCM` → `DCTM` → `CGET`) into
  the download folder through a `.part` file, capped at 2 GiB.
- **Matrix:** device "last seen" read milliseconds as seconds; fixed.
- **Discord** and Stoat REST errors are reported with the server's message.

### Client

- `[transfers] download_dir` and `auto_accept_from` are read and used.
  `buffer_size` and `max_concurrent` did nothing and are removed (old
  configs still load).
- `[appearance] show_timestamps` is honoured.
- Desktop notifications are shown through `notify-send` when
  `desktop_enabled` is set; before this they were only queued.
- `protocol = "irc"` (lowercase, as documented) is accepted in the config;
  the capitalized form older versions saved still loads.
- `Ctrl-U` clears the line; other unbound Ctrl keys type nothing; Ctrl+Alt
  (AltGr) types its character.
- `Ctrl-N` is documented as what it does: next window in creation order.
- F1 → Connect lists Stoat.
- `/help` lists set/alias/bind listing, transfers, vault, `//text` and the
  Stoat commands.

### Docs and packaging

- README, QUICKSTART, BLOG.md and the man page written from the source.
- Packaging installs `target/release/nirc-rs` to `/usr/bin`; the `.deb`
  builder stages from `packaging/debian` and reads the version from
  Cargo.toml; dependency lists drop OpenSSL (TLS is rustls) and add SQLite.
- Shell completions removed: they completed options the program does not
  take. `flake.nix`, STATUS.md, TODO.md, BLOG_POST.md, CHANGES_0.9.1.md and
  the lowercase `quickstart.md` duplicate are retired.
- `thiserror` dropped, `tempfile` is a dev-dependency, `reqwest` builds
  only with Discord or Stoat.

---

## 0.10.2 — BitChat Module Withdrawn

**Date:** 2026-07-29

The BitChat protocol module and all of its integrations have been removed
from the codebase. See `NOTICES.md` for the full rationale.

### Why

The BitChat project (Jack Dorsey's recently-announced P2P messaging
protocol) is the subject of active litigation in the Indian courts. The
legal status of the protocol specification, the reference implementation,
and downstream reimplementations is currently unclear. Pending clarity,
we have removed the module entirely rather than ship an encumbered
protocol backend.

### Files Changed

- **Deleted:** `src/protocols/bitchat.rs`
- **`src/protocols/mod.rs`** — removed `pub mod bitchat;` and re-exports
- **`src/core/protocol.rs`** — removed `ProtocolType::BitChat` variant and
  all of its match arms in `tag()`, `label()`, `badge()`, `naim_color()`;
  updated the four protocol unit tests
- **`src/core/command.rs`** — removed `BitChatPeers`, `BitChatDm`,
  `BitChatSendFile` command variants; removed the `"bitchat" | "p2p"`
  parser arm and the `"bitchat" => ProtocolType::BitChat` FromStr arm;
  removed the `"bitchat" | "bc" | "p2p"` arm from `/xfer` protocol lookup
- **`src/engine/dispatcher.rs`** — removed `ProtocolCommand::BitChat`
  variant; removed `connect_bitchat()` method; removed BitChat dispatch
  arms in `Msg`, `Me`, `Say`, `quit_for`, and the explicit
  `BitChatPeers`/`BitChatDm`/`BitChatSendFile` handler block; removed
  BitChat from the connect dispatch and the tag-map lookup table
- **`src/tui/menubar.rs`** — removed the "Connect → BitChat…" menu entry
- **`src/tui/chat_view.rs`** — removed BitChat from the protocol color
  lookup tables (both dim-color and NaimColor)
- **`src/tui/winlist.rs`** — removed BitChat from the badge char and
  badge color lookup tables; updated the module-level doc
- **`src/core/history.rs`** — removed the `"P2P" => BitChat` tag mapping
  (old history files with this tag will be silently reassigned to Status)
- **`src/logging/mod.rs`** — removed BitChat from `sanitize_server`
  match; updated the test
- **`src/transfer/engine.rs`** — updated the integration test to use
  `ProtocolType::Adc` instead of `ProtocolType::BitChat`
- **`src/core/app.rs`** — updated the
  `next_tab_by_priority_mixes_protocols_freely` test to use
  `ProtocolType::Adc` instead of `ProtocolType::BitChat`
- **`src/config/mod.rs`** — updated the BitChat server-entries doc
  section to note the removal
- **`src/engine/crypto.rs`** — updated the module-level doc to note
  that the Noise primitive is now only used by ADC (was previously
  shared with BitChat)
- **`src/main.rs`** — renamed `_p2p_keypair` → `_noise_keypair` (still
  generated, since ADC uses it); removed the BitChat help text and
  replaced with a media-commands help section + a BitChat-removed note;
  removed the `Command::BitChatPeers | BitChatDm | BitChatSendFile`
  dispatch arm
- **`Cargo.toml`** — bumped version to 0.10.2; removed `libp2p`
  dependency (BitChat was the only consumer); removed `"p2p"` from the
  keywords list
- **`NOTICES.md`** — new file, contains the full rationale and
  re-evaluation criteria for the BitChat withdrawal
- **`README.md`, `STATUS.md`, `TODO.md`, `QUICKSTART.md`/`quickstart.md`,
  `man/man1/nirc.1`, `completions/nirc.{bash,zsh,fish}`,
  `packaging/PKGBUILD`, `packaging/nirc.spec`,
  `packaging/debian/DEBIAN/control`, `BLOG_POST.md`** — updated to
  reflect the removal and point at `NOTICES.md`

### User Impact

- **Existing configs:** Any `[[servers]]` entry with
  `protocol = "bitchat"` will be silently ignored at load time. You do
  not need to edit your config file, but you may remove the entries to
  clean it up.
- **Existing history files:** Per-tab scrollback files tagged
  `P2P:<name>` will fail to match any known protocol on load and will be
  silently assigned to the Status tab. The files themselves are not
  deleted; you can read them with a text editor if you need to recover
  the content.
- **No data loss:** Your IRC / Matrix / ADC / Discord / Stout / Spacebar
  / Nerimity history, configs, and credentials are unaffected.

### Re-evaluation Criteria

We will re-evaluate restoring the BitChat module when **all** of the
following are true:

1. The India courts case has reached a final judgement (not an interim
   order), OR the parties have publicly settled and the settlement terms
   are clear about downstream-implementation rights.
2. The BitChat reference implementation's license is unambiguous and
   permits third-party reimplementations.
3. There is at least one independent legal opinion (not from a party to
   the litigation) concluding that shipping a clean-room reimplementation
   of the protocol is safe.

Until then, the module will remain withdrawn.

---

## 0.10.1 — IRC Fixes, Throttle, Rotation Revert, URLs/Media, Bandwidth Monitor, Line Wrap

**Date:** 2026-07-28

This patch batch addresses the user-reported issues with nirc-rs 0.10.0
and adds several requested features. The changes are organized into five
phases.

### Phase 1: IRC Protocol Fixes (`src/protocols/irc.rs`, `src/main.rs`)

- **CTCP spec compliance** — Outgoing CTCP requests now use `PRIVMSG`
  (was `NOTICE`). Per the IRCv3 CTCP spec, requests must be PRIVMSG;
  only replies use NOTICE. This was why `/ctcp <nick> VERSION` was
  silently ignored by strict servers.
- **Self-targeted CTCP visible** — `/ctcp mynick VERSION` now displays
  the request in the relevant tab. Previously the entire CTCP block was
  skipped when the sender was the local nick, silently swallowing
  self-targeted queries.
- **`/away` tracking** — Added `is_away` and `away_message` fields to
  `ConnState`. The `/away [msg]` command optimistically marks the local
  state and posts a confirmation notice. Added explicit handlers for
  `RPL_NOWAWAY` (306) and `RPL_UNAWAY` (305) instead of letting them
  fall through to the generic numeric dump.
- **IRCv3 `away-notify` handler** — Added a dedicated `AWAY` command
  handler that caches the away reason per nick in `state.nick_away` and
  posts a notice. Previously the `away-notify` capability was negotiated
  but the incoming AWAY messages fell into the "Unhandled command" path.
- **`/who` hardening** — `RPL_WHOREPLY` (352) now correctly splits the
  trailing field into hopcount and realname (per RFC 1459), displays
  the here/away flag (`H`/`G`) from the flags field, marks self-entries
  with `(you)`, and has an explicit `RPL_ENDOFWHO` (315) terminator
  handler. This addresses the historical `/who <self>` crash.
- **`/me` local echo** (`src/main.rs`) — Actions are now echoed locally
  in the active tab immediately, so the user sees their action even on
  servers that don't echo own PRIVMSGs (bouncers, mock servers, etc.).
- **`/notice` local echo** (`src/main.rs`) — Same local-echo treatment
  for sent notices.

### Phase 2: Input Rate Throttle + Channel Rotation Revert

- **New module: `src/core/throttle.rs`** — `InputThrottle` struct with
  sliding-window rate limiting and per-send line cap. Returns
  `Allow { lines_sent }` or `Reject { lines_sent, dropped, reason }`.
  7 unit tests.
- **`src/main.rs`** — Wired the throttle into the `SendMessage` path.
  Input is split on newlines (paste guard), capped at 4 lines per
  submission, and rate-limited to 8 lines per 3 seconds. Rejected lines
  produce a single warning notice per burst (subsequent rejections are
  silent to avoid flooding the user's tab).
- **`src/core/app.rs`** — Reverted `next_tab_by_priority` and
  `prev_tab_by_priority` to static insertion-order cycling. The previous
  activity-tier-based reordering made Ctrl-N feel non-deterministic.
  Updated 4 existing tests to reflect the new behaviour.

### Phase 3: URL Detection + Inline Photo + External Video

- **New module: `src/tui/media.rs`** — URL detection (`detect_urls`),
  media classification (`classify_url`: image/video/other by extension),
  external launching (`open_external`: xdg-open / open / start with
  http-scheme safety check), inline-image protocol detection
  (`detect_image_protocol`: Kitty / iTerm2 / Sixel / None), and a
  `try_render_inline_image` stub that gracefully returns `Unsupported`
  for now. 20+ unit tests.
- **`src/tui/chat_view.rs`** — `render_body` now scans each text segment
  for URLs and renders them underlined in cyan. This is the foundation
  for the inline-photo and external-video features.
- **`src/core/command.rs`** — Added `Command::Url`, `Command::Video`,
  `Command::Image` variants and parsers (`/url`, `/video`, `/image`
  commands).
- **`src/main.rs`** — Added handlers for the new commands in
  `handle_user_command`. `/image` attempts inline rendering and falls
  back to external open if the terminal doesn't support it.

### Phase 4: Top-Right Bandwidth Monitor

- **`src/transfer/mod.rs`** — Added `TransferSummary` struct and
  `TransferManager::summary()` method. The summary samples each active
  transfer's `bytes_transferred` against the previous frame's sample to
  compute instantaneous bytes/sec. Tracks the top transfer by bandwidth
  (most active file). Rate-sampling state is cleaned up when transfers
  complete.
- **`src/tui/input_bar.rs`** — `render_top_status_bar_naim` and
  `render_top_status_bar` now accept an `Option<&TransferSummary>`
  parameter. When transfers are active, the static `nirc` label in the
  top-right is replaced with `↓rate ↑rate filename %`. Falls back to
  `nirc` when no transfers are active.
- **`src/main.rs`** — Calls `transfer_manager.summary()` once per frame
  and passes the result to the top status bar renderer.

### Phase 5: Line Wrapping Fix

- **`src/tui/chat_view.rs`** — Added `wrap_text(text, max_cols)` helper
  that breaks on word boundaries when possible and falls back to hard
  character breaks for words longer than the available width (e.g. long
  URLs). The `ChatView::render` method now wraps each body line to fit
  the available width instead of truncating at the right margin. 5 unit
  tests.

### New Commands

- `/url <url>` — open a URL in the OS default browser (xdg-open / open / start)
- `/video <url>` — launch a video URL in the OS default video player
- `/image <url>` — attempt inline image rendering; falls back to `/url` if
  the terminal doesn't support inline images

### Configuration

The throttle limits are currently hardcoded in `src/core/throttle.rs`:
- `MAX_LINES_PER_SEND = 4` — max lines per single input submission
- `MAX_LINES_PER_WINDOW = 8` — max lines per sliding window
- `WINDOW_SECS = 3` — sliding window duration in seconds

These will be exposed as config options in a future release (see TODO.md).

---

## What's NOT in These Patches (Deferred)

Per user direction, the following are deferred to follow-up sessions:

- **Matrix protocol production hardening** — Most complex of the group,
  gets its own session.
- **Stout / Spacebar / Nerimity full builds** — These are currently true
  stubs whose `run_*()` functions just log placeholder notices. Building
  them out to "production ready" is multiple full protocol
  implementations, each comparable in scope to the Discord backend.
- **Real inline image rendering** — The `try_render_inline_image()`
  function is a stub returning `Unsupported`. The graceful-fallback path
  (text placeholder + external open) is wired up, so this is a pure
  feature add with no risk to existing functionality. See TODO.md for
  the implementation outline.
- **Configurable throttle limits** — Currently hardcoded; will be exposed
  via `config.toml` in a future release.
