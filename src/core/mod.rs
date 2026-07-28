pub mod app;
pub mod command;
pub mod history;
pub mod message;
pub mod protocol;
pub mod throttle;  // 0.10.1: input rate throttle + line guard
pub mod vars;  // 0.1.2: B7 utility commands — variables, aliases, bindings

#[allow(unused_imports)]
pub use app::{App, InputMode, Tab, TabTier};
#[allow(unused_imports)]
pub use throttle::{InputThrottle, ThrottleDecision, MAX_LINES_PER_SEND, MAX_LINES_PER_WINDOW, WINDOW_SECS};