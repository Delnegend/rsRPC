// These items are shared within the crate, while the server module remains private.
#![allow(clippy::redundant_pub_crate)]

/// Routes presence and other events to subscribed Discord clients.
pub(crate) mod client_connector;
/// Receives and translates game state updates.
pub(crate) mod gsi;
/// Shared packet framing and message handling for local IPC.
pub(crate) mod ipc_utils;
/// Matches running processes against activity definitions.
pub(crate) mod process;
/// Shared helpers for the server transports.
pub(crate) mod utils;
/// Accepts activity messages from WebSocket clients.
pub(crate) mod websocket;

/// Named pipe transport for Windows.
#[cfg(target_os = "windows")]
pub(crate) mod ipc_win;

/// Domain socket transport for Unix-like systems.
#[cfg(not(target_os = "windows"))]
pub(crate) mod ipc_unix;
/// Selects the Windows IPC implementation.
#[cfg(target_os = "windows")]
mod platform {
    pub(crate) use super::ipc_win as ipc;
}

/// Selects the Unix IPC implementation.
#[cfg(not(target_os = "windows"))]
mod platform {
    pub(crate) use super::ipc_unix as ipc;
}

pub(crate) use platform::ipc;
