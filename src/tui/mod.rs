//! TUI subsystem — naim-style rendering.
//!
//! Modules:
//! - `foundation`: Terminal wrapper, events, NaimColor/NaimPalette/NaimStyle, Theme
//! - `chat_view`: Chat message rendering with naim formatting + HTML-like markup (A4)
//! - `input_bar`: Bare input bar, status bar, naim key bindings
//! - `transfer_widget`: File transfer progress display
//! - `winlist`: Naim-style right-side window list panel
//! - `console`: Quake-style sliding debug console (A8, 0.1.2)
//! - `media`: URL detection, inline photo rendering, external video launching (0.10.1)
//! - `menubar`: F1 dropdown menu bar

pub mod foundation;
pub mod chat_view;
pub mod input_bar;
pub mod transfer_widget;
pub mod winlist;
pub mod console;  // 0.1.2: A8 Quake-style console
pub mod menubar;  // F1 dropdown menu bar
pub mod media;    // 0.10.1: URL detection + inline photo + external video

// Re-export all public types for convenience.
#[allow(unused_imports)]
pub use foundation::{NaimColor, NaimPalette, NaimStyle, Theme, Tui, TuiEvent, poll_event};
#[allow(unused_imports)]
pub use winlist::WinlistWidget;
#[allow(unused_imports)]
pub use chat_view::{ChatView, render_tab_bar};
#[allow(unused_imports)]
pub use transfer_widget::{TransferListWidget, render_transfer_status};
#[allow(unused_imports)]
pub use input_bar::{handle_input_key, render_input_bar, render_status_bar, render_top_status_bar, InputAction};
#[allow(unused_imports)]
pub use console::{ConsoleBuffer, ConsoleLayer, ConsoleOverlay, ConsoleAnim, ConsoleEntry, CONSOLE_RING_CAPACITY};
#[allow(unused_imports)]
pub use media::{detect_urls, classify_url, open_external, ImageProtocolSupport, MediaKind, UrlSpan};