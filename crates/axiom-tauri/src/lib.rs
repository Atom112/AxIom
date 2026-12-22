//! Tauri v2 adapter: `AgentState` owns the runtime and per-window session ownership.
//!
//! The crate compiles without the optional `tauri` feature (no WebView dependencies). Enabling
//! `tauri` exposes the command functions that forward events through `tauri::ipc::Channel`.

pub mod state;

#[cfg(feature = "tauri")]
pub mod commands;

pub use state::{invalid_argument, profile_with_provider, AgentState};

#[cfg(feature = "tauri")]
pub use commands::*;
