//! Shared error type for overlay setup and rendering.

use std::fmt;

#[derive(Debug)]
pub enum OverlayError {
    /// Win32/COM failure.
    Win(windows::core::Error),
    /// Invariant violation, with context.
    Msg(String),
}

impl fmt::Display for OverlayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Win(err) => write!(f, "WinAPI error: {err}"),
            Self::Msg(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for OverlayError {}

impl From<windows::core::Error> for OverlayError {
    fn from(err: windows::core::Error) -> Self {
        Self::Win(err)
    }
}
