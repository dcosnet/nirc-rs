//! Core type definitions for the nirc-rs multi-protocol data terminal.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Supported chat protocols.
///
/// Each variant is conditionally compiled based on the corresponding cargo
/// feature flag (`irc`, `adc`, `matrix`, `discord`, `stoat`, `dcts`). IRC is always available as the base protocol. When a
/// protocol is disabled at compile time, its variant is absent from this
/// enum, and all match arms referencing it are gated out by `#[cfg]`.
///
/// In config files and history the names are lowercase (`protocol = "irc"`);
/// the capitalized forms older versions wrote are accepted too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolType {
    #[serde(alias = "Irc")]
    Irc,
    #[cfg(feature = "matrix")]
    #[serde(alias = "Matrix")]
    Matrix,
    #[cfg(feature = "adc")]
    #[serde(alias = "Adc", alias = "dc")]
    Adc,
    #[cfg(feature = "discord")]
    #[serde(alias = "Discord")]
    Discord,
    #[cfg(feature = "stoat")]
    #[serde(alias = "Stoat", alias = "stout")]
    Stoat,
    #[cfg(feature = "dcts")]
    #[serde(alias = "DCTS", alias = "Dcts")]
    Dcts,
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
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => "Mtx",
            #[cfg(feature = "adc")]
            ProtocolType::Adc => "ADC",
            #[cfg(feature = "discord")]
            ProtocolType::Discord => "Dsc",
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => "Sto",
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => "Dct",
        }
    }

    /// Human-readable protocol name (e.g. used in the status bar, /help, etc.).
    pub fn label(self) -> &'static str {
        match self {
            ProtocolType::Irc => "IRC",
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => "Matrix",
            #[cfg(feature = "adc")]
            ProtocolType::Adc => "ADC/DC++",
            #[cfg(feature = "discord")]
            ProtocolType::Discord => "Discord",
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => "Stoat",
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => "DCTS",
        }
    }

    /// Single-letter protocol badge shown beside each winlist entry.
    pub fn badge(self) -> &'static str {
        match self {
            ProtocolType::Irc => "I",
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => "M",
            #[cfg(feature = "adc")]
            ProtocolType::Adc => "A",
            #[cfg(feature = "discord")]
            ProtocolType::Discord => "D",
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => "S",
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => "C",
        }
    }

    /// 8-color NaimColor for protocol indicator (matches NaimPalette categories).
    /// IRC = cyan, Matrix = magenta, ADC = blue.
    pub fn naim_color(self) -> crate::tui::foundation::NaimColor {
        match self {
            ProtocolType::Irc => crate::tui::foundation::NaimColor::Cyan,
            #[cfg(feature = "matrix")]
            ProtocolType::Matrix => crate::tui::foundation::NaimColor::Magenta,
            #[cfg(feature = "adc")]
            ProtocolType::Adc => crate::tui::foundation::NaimColor::Blue,
            #[cfg(feature = "discord")]
            ProtocolType::Discord => crate::tui::foundation::NaimColor::White,
            #[cfg(feature = "stoat")]
            ProtocolType::Stoat => crate::tui::foundation::NaimColor::Yellow,
            #[cfg(feature = "dcts")]
            ProtocolType::Dcts => crate::tui::foundation::NaimColor::Green,
        }
    }
}

impl fmt::Display for ProtocolType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_tag() {
        assert_eq!(ProtocolType::Irc.tag(), "IRC");
        #[cfg(feature = "matrix")]
        assert_eq!(ProtocolType::Matrix.tag(), "Mtx");
        #[cfg(feature = "adc")]
        assert_eq!(ProtocolType::Adc.tag(), "ADC");
        #[cfg(feature = "discord")]
        assert_eq!(ProtocolType::Discord.tag(), "Dsc");
        #[cfg(feature = "stoat")]
        assert_eq!(ProtocolType::Stoat.tag(), "Sto");
        #[cfg(feature = "dcts")]
        assert_eq!(ProtocolType::Dcts.tag(), "Dct");
    }

    #[test]
    fn protocol_badge() {
        assert_eq!(ProtocolType::Irc.badge(), "I");
        #[cfg(feature = "matrix")]
        assert_eq!(ProtocolType::Matrix.badge(), "M");
        #[cfg(feature = "adc")]
        assert_eq!(ProtocolType::Adc.badge(), "A");
        #[cfg(feature = "discord")]
        assert_eq!(ProtocolType::Discord.badge(), "D");
        #[cfg(feature = "stoat")]
        assert_eq!(ProtocolType::Stoat.badge(), "S");
        #[cfg(feature = "dcts")]
        assert_eq!(ProtocolType::Dcts.badge(), "C");
    }

    #[test]
    fn protocol_naim_color() {
        use crate::tui::foundation::NaimColor;
        assert_eq!(ProtocolType::Irc.naim_color(), NaimColor::Cyan);
        #[cfg(feature = "matrix")]
        assert_eq!(ProtocolType::Matrix.naim_color(), NaimColor::Magenta);
        #[cfg(feature = "adc")]
        assert_eq!(ProtocolType::Adc.naim_color(), NaimColor::Blue);
        #[cfg(feature = "discord")]
        assert_eq!(ProtocolType::Discord.naim_color(), NaimColor::White);
        #[cfg(feature = "stoat")]
        assert_eq!(ProtocolType::Stoat.naim_color(), NaimColor::Yellow);
        #[cfg(feature = "dcts")]
        assert_eq!(ProtocolType::Dcts.naim_color(), NaimColor::Green);
    }

    #[test]
    fn protocol_label_and_display() {
        assert_eq!(ProtocolType::Irc.label(), "IRC");
        #[cfg(feature = "matrix")]
        assert_eq!(ProtocolType::Matrix.label(), "Matrix");
        #[cfg(feature = "adc")]
        assert_eq!(format!("{}", ProtocolType::Adc), "ADC/DC++");
        #[cfg(feature = "discord")]
        assert_eq!(format!("{}", ProtocolType::Discord), "Discord");
        #[cfg(feature = "stoat")]
        assert_eq!(format!("{}", ProtocolType::Stoat), "Stoat");
        #[cfg(feature = "dcts")]
        assert_eq!(format!("{}", ProtocolType::Dcts), "DCTS");
    }
}