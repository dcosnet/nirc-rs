//! TUI subsystem — naim-style rendering.
//!
//! Modules:
//! - `foundation`: Terminal wrapper, events, NaimColor/NaimPalette/NaimStyle, Theme
//! - `host`: Detects tmux, ttmux, tuiui, screen and Zellij, and what differs there
//! - `chat_view`: Chat message rendering with naim formatting + HTML-like markup (A4)
//! - `input_bar`: Bare input bar, status bar, naim key bindings
//! - `winlist`: Naim-style right-side window list panel
//! - `console`: Quake-style sliding debug console
//! - `media`: URL detection and opening links with the desktop handler
//! - `menubar`: F1 dropdown menu bar

pub mod foundation;
pub mod host;
pub mod chat_view;
pub mod input_bar;
pub mod winlist;
pub mod console;
pub mod menubar;  // F1 dropdown menu bar
pub mod media;

// Re-export all public types for convenience.
#[allow(unused_imports)]
pub use foundation::{NaimColor, NaimPalette, NaimStyle, Theme, Tui, TuiEvent, EventReader};
#[allow(unused_imports)]
pub use winlist::{WinlistEntry, WinlistWidget};
#[allow(unused_imports)]
pub use chat_view::ChatView;
#[allow(unused_imports)]
pub use input_bar::{handle_input_key, render_input_bar, render_status_bar, render_top_status_bar, InputAction};
#[allow(unused_imports)]
pub use console::{ConsoleBuffer, ConsoleLayer, ConsoleOverlay, ConsoleAnim, ConsoleEntry, CONSOLE_RING_CAPACITY};
#[allow(unused_imports)]
pub use media::{detect_urls, classify_url, open_external, MediaKind, UrlSpan};