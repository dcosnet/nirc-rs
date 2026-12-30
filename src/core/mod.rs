pub mod app;
pub mod command;
pub mod format;
pub mod history;
pub mod message;
pub mod protocol;
pub mod throttle;  // input rate throttle + line guard
pub mod vars;  // variables, aliases, bindings

#[allow(unused_imports)]
pub use app::{App, Tab};
#[allow(unused_imports)]
pub use throttle::{InputThrottle, ThrottleDecision, MAX_LINES_PER_SEND, MAX_LINES_PER_WINDOW, WINDOW_SECS};