//! claudeterm core: everything a terminal emulator does except draw pixels.
//!
//! - [`parser`]: bytes to actions (DEC ANSI state machine, UTF-8, OSC/DCS/APC)
//! - [`term`]: actions to screen state (grid, scrollback + reflow, modes, replies)
//! - [`pty`]: spawn a shell on a pseudo-terminal
//!
//! Roadmap: parser ✓ · screen model ✓ · PTY + headless replay ✓ · Metal/AppKit app (next)
pub mod cell;
pub mod parser;
pub mod pty;
pub mod term;

pub use cell::{Cell, Color, Row};
pub use term::{Event, Term};

#[cfg(test)]
mod tests;
