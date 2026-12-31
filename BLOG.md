# nirc-rs 0.17.0 — six chat networks, one naim-style terminal

*Jeremy Anderson · dcos.net · GPL-3.0-or-later*

naim had the right idea about chat in a terminal: one status line on top,
one input line at the bottom, a window list down the side, and keys that
never make you reach for a mouse. nirc-rs keeps that layout and puts
today's networks behind it — IRC, Matrix, ADC/DC++, Discord, Stoat and DCTS —
in a single Rust binary with no browser engine and no JavaScript runtime.

## 0.17.0: all the colours in tmux

tmux cuts drawings down to 8 colours when it takes the terminal for a plain
`xterm`. nirc-rs notices this when it starts and shows the setting that gives
the colours back.

## 0.16.0: the artist's colours

Art in the extended mIRC colours is shown in exactly the shades it was drawn
in, on every terminal with 24-bit colour, and in the nearest ones elsewhere.
The sixteen basic colours join in where a message is a drawing, so blocks
that should blend do.

## 0.15.0: the mouse

The wheel scrolls back through a window, and a click on a name in the window
list shows that window. What you are reading stays in place while new
messages arrive.

## 0.14.0: catching up, and staying connected

`Ctrl-N` takes you to the newest message, then to the busiest windows, and
goes back to walking through them in order once you have seen everything.
All server chatter lives in one Status window. When a connection drops,
nirc-rs comes back under your nickname and in every channel you had joined,
and tells you when something you typed could not be sent.

## 0.13.0: colours and ANSI art

Channels full of colour now look the way they were drawn: mIRC colours,
hex colours, bold, italic and the rest, plus ANSI colour sequences. Art
keeps its spacing, and lines in the old DOS character set are decoded.
Escape sequences that are not colours never reach your terminal, and logs
stay plain text.

## 0.12.0: DCTS

DCTS is a self-hosted chat server you run yourself. nirc-rs now speaks
its socket.io protocol: it logs in with your password, solves the
server's proof-of-work challenge, can create the account on first
connect, lists the text channels as windows and loads history for the
ones you auto-join. The server bans an address after five password
logins, so nirc-rs logs in once and keeps the session token for
reconnects; `/dcts whoami` shows it so you can store it.

Valour was on the list too, but its servers only accept end-to-end
encrypted messages in Valour's own format, which only its .NET SDK
speaks today. It stays out until that changes.

## What 0.11.0 is about

This release is about the protocols working against the real thing rather
than looking like they do.

**ADC talks to real hubs.** The client now has a stable identity: a random
private ID kept in `~/.nirc/adc.pid`, with the client ID hubs see derived
from it by Tiger hash, as ADC specifies. Hub passwords are answered the
way hubs expect, searches carry a token so results land against the right
query, private messages work, and `/adc get <sid> <path>` downloads from
active peers into your download folder. Downloads only ever connect to a
peer's public address, so a hub cannot aim one at your LAN.

**IRC file transfers are standard DCC.** `/sendfile alice notes.pdf`
offers a file with plain `DCC SEND`, which every IRC client understands.
Incoming offers wait for `/acceptfile`, unless the sender is in your
`auto_accept_from` list; files arrive as `.part` and are renamed only when
complete, never over an existing file, with a SHA-256 for each transfer.

**Stoat is a real client.** Bot or user session tokens, servers, channels
and DMs as windows, edits, `/me`, invites and member lists, with ping
keepalive, reconnects and rate-limit handling. Spacebar and Nerimity,
which never had network code, are gone.

**The small things work.** Variables and aliases expand in every command
(`/alias hi /msg $1 hello $greeting`). Desktop notifications go through
`notify-send`. `show_timestamps`, `download_dir` and `auto_accept_from`
do what they say. `Ctrl-U` clears the line, AltGr types its character, and
`Ctrl-N` finds the active windows first.

## Getting it

```sh
git clone https://github.com/dcosnet/nirc-rs.git
cd nirc-rs
cargo build --release
./target/release/nirc-rs
```

You need a Rust toolchain, a C compiler and SQLite (for Matrix encryption
keys). Each protocol is a cargo feature, so
`./build.sh --irc --matrix` gives
you just those two. [QUICKSTART.md](QUICKSTART.md) walks through IRC with
SASL, ADC, the vault and file transfers; [README.md](README.md) has every
command and setting.
