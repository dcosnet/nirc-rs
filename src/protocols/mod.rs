// Protocol modules are conditionally compiled based on cargo features.
// This lets users build a minimal binary with only the protocols they
// need (e.g. `cargo build --no-default-features --features irc` for an
// IRC-only build). IRC is always available as the base/fallback protocol.

#[cfg(feature = "adc")]
pub mod adc;
#[cfg(feature = "discord")]
pub mod discord;
// IRC is always compiled — it's the base protocol.
pub mod irc;
pub mod dcc;
pub mod socks;
#[cfg(feature = "matrix")]
pub mod matrix;
#[cfg(feature = "stoat")]
pub mod stoat;
#[cfg(feature = "dcts")]
pub mod dcts;

// Re-exports gated by feature flags. The `#[allow(unused_imports)]` is
// kept because individual features may not use all re-exported types.
#[cfg(feature = "adc")]
#[allow(unused_imports)]
pub use adc::{AdcCommand, AdcConfig, AdcMsgType, AdcMessage, run_adc, parse_adc_message, adc_escape, adc_unescape, inf_field};
#[cfg(feature = "discord")]
#[allow(unused_imports)]
pub use discord::{DiscordCommand, DiscordConfig, run_discord};
// IRC is always available.
#[allow(unused_imports)]
pub use irc::{IrcCommand, IrcConfig, parse_irc_message, run_irc};
pub use dcc::DccEvent;
#[cfg(feature = "matrix")]
#[allow(unused_imports)]
pub use matrix::{MatrixCommand, MatrixConfig, run_matrix};
#[cfg(feature = "stoat")]
#[allow(unused_imports)]
pub use stoat::{StoatCommand, StoatConfig, run_stoat};
#[cfg(feature = "dcts")]
#[allow(unused_imports)]
pub use dcts::{DctsCommand, DctsConfig, run_dcts};