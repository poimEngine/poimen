//! Renderer-independent terminal state backed by `alacritty_terminal` and `vte` (ADR-0009).

mod screen;

pub use screen::{
    Color, FLAG_BOLD, FLAG_DIM, FLAG_INVERSE, FLAG_ITALIC, FLAG_STRIKEOUT, FLAG_UNDERLINE,
    PreparedHistory, Row, Run, Screen, Snapshot, Style,
};
