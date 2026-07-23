/// Core type definitions for the nirc-rs multi-protocol data terminal.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported chat protocols (Tox removed per design decision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProtocolType {
    Irc,
    Matrix,
    Adc,
    BitChat,
    Discord,
    Stout,
    Spacebar,
    Nerimity,
}

impl ProtocolType {
    /// Short 1-3 character tag for display in tight spaces (winlist, status bar)
    /// and for use as the protocol component of internal tab keys.
    ///
    /// tightened to short uppercase tags so winlist badges stay narrow
    /// when multiple protocols share the screen. Existing call sites that build
    /// tab keys via `format!("{}:{}", protocol.tag(), target)` continue to work
    /// because these keys are rebuilt at runtime and are not persisted.
    pub fn tag(self) -> &'static str {
        match self {
            ProtocolType::Irc => "IRC",
            ProtocolType::Matrix => "Mtx",
            ProtocolType::Adc => "ADC",
            ProtocolType::BitChat => "P2P",
            ProtocolType::Discord => "Dsc",
            ProtocolType::Stout => "Sto",
            ProtocolType::Spacebar => "Spc",
            ProtocolType::Nerimity => "Ner",
        }
    }

    /// Human-readable protocol name (e.g. used in the status bar, /help, etc.).
    pub fn label(self) -> &'static str {
        match self {
            ProtocolType::Irc => "IRC",
            ProtocolType::Matrix => "Matrix",
            ProtocolType::Adc => "ADC/DC++",
            ProtocolType::BitChat => "BitChat",
            ProtocolType::Discord => "Discord",
            ProtocolType::Stout => "Stout",
            ProtocolType::Spacebar => "Spacebar",
            ProtocolType::Nerimity => "Nerimity",
        }
    }

    /// Single-character badge for the winlist (when space is very tight).
    /// The glyphs loosely echo each protocol's natural sigil:
    /// - IRC channels start with `#`
    /// - Matrix room IDs/aliases use `:` as the homeserver separator
    /// - ADC hubs are commonly referenced as `+hub`
    /// - BitChat is peer-to-peer (`~` home / personal node)
    pub fn badge(self) -> &'static str {
        match self {
            ProtocolType::Irc => "#",
            ProtocolType::Matrix => ":",
            ProtocolType::Adc => "+",
            ProtocolType::BitChat => "~",
            ProtocolType::Discord => "D",
            ProtocolType::Stout => "St",
            ProtocolType::Spacebar => "S",
            ProtocolType::Nerimity => "N",
        }
    }

    /// 8-color NaimColor for protocol indicator (matches NaimPalette categories).
    /// IRC = cyan (existing), Matrix = magenta, ADC = blue, BitChat = green.
    pub fn naim_color(self) -> crate::tui::foundation::NaimColor {
        match self {
            ProtocolType::Irc => crate::tui::foundation::NaimColor::Cyan,
            ProtocolType::Matrix => crate::tui::foundation::NaimColor::Magenta,
            ProtocolType::Adc => crate::tui::foundation::NaimColor::Blue,
            ProtocolType::BitChat => crate::tui::foundation::NaimColor::Green,
            ProtocolType::Discord => crate::tui::foundation::NaimColor::White,
            ProtocolType::Stout => crate::tui::foundation::NaimColor::Yellow,
            ProtocolType::Spacebar => crate::tui::foundation::NaimColor::Red,
            ProtocolType::Nerimity => crate::tui::foundation::NaimColor::BrightMagenta,
        }
    }
}

impl fmt::Display for ProtocolType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Capability {
    EncryptedTransport,
    E2ee,
    FileTransfer,
    History,
    Presence,
    Rooms,
    P2p,
    Search,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerNode {
    pub id: String,
    pub protocol: ProtocolType,
    pub display_name: Option<String>,
    pub address: Option<String>,
    pub capabilities: Vec<Capability>,
    pub last_seen: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub enum PeerUpdate {
    Discovered(PeerNode),
    Lost(String),
    PresenceChanged { id: String, online: bool },
    CapabilitiesUpdated { id: String, caps: Vec<Capability> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_tag() {
        assert_eq!(ProtocolType::Irc.tag(), "IRC");
        assert_eq!(ProtocolType::Matrix.tag(), "Mtx");
        assert_eq!(ProtocolType::Adc.tag(), "ADC");
        assert_eq!(ProtocolType::BitChat.tag(), "P2P");
        assert_eq!(ProtocolType::Discord.tag(), "Dsc");
        assert_eq!(ProtocolType::Stout.tag(), "Sto");
        assert_eq!(ProtocolType::Spacebar.tag(), "Spc");
        assert_eq!(ProtocolType::Nerimity.tag(), "Ner");
    }

    #[test]
    fn protocol_badge() {
        assert_eq!(ProtocolType::Irc.badge(), "#");
        assert_eq!(ProtocolType::Matrix.badge(), ":");
        assert_eq!(ProtocolType::Adc.badge(), "+");
        assert_eq!(ProtocolType::BitChat.badge(), "~");
        assert_eq!(ProtocolType::Discord.badge(), "D");
        assert_eq!(ProtocolType::Stout.badge(), "St");
        assert_eq!(ProtocolType::Spacebar.badge(), "S");
        assert_eq!(ProtocolType::Nerimity.badge(), "N");
    }

    #[test]
    fn protocol_naim_color() {
        use crate::tui::foundation::NaimColor;
        assert_eq!(ProtocolType::Irc.naim_color(), NaimColor::Cyan);
        assert_eq!(ProtocolType::Matrix.naim_color(), NaimColor::Magenta);
        assert_eq!(ProtocolType::Adc.naim_color(), NaimColor::Blue);
        assert_eq!(ProtocolType::BitChat.naim_color(), NaimColor::Green);
        assert_eq!(ProtocolType::Discord.naim_color(), NaimColor::White);
        assert_eq!(ProtocolType::Stout.naim_color(), NaimColor::Yellow);
        assert_eq!(ProtocolType::Spacebar.naim_color(), NaimColor::Red);
        assert_eq!(ProtocolType::Nerimity.naim_color(), NaimColor::BrightMagenta);
    }

    #[test]
    fn protocol_label_and_display() {
        assert_eq!(ProtocolType::Irc.label(), "IRC");
        assert_eq!(ProtocolType::Matrix.label(), "Matrix");
        assert_eq!(format!("{}", ProtocolType::Adc), "ADC/DC++");
        assert_eq!(format!("{}", ProtocolType::BitChat), "BitChat");
        assert_eq!(format!("{}", ProtocolType::Discord), "Discord");
        assert_eq!(format!("{}", ProtocolType::Stout), "Stout");
        assert_eq!(format!("{}", ProtocolType::Spacebar), "Spacebar");
        assert_eq!(format!("{}", ProtocolType::Nerimity), "Nerimity");
    }
}