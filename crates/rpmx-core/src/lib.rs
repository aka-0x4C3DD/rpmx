//! Core library for rpmX: `v1` NDJSON event schema, distro detection, adapters, and constants.

#![forbid(unsafe_code)]

pub mod adapter;
#[path = "platform/config.rs"]
pub mod config;
#[path = "platform/diagnostics.rs"]
pub mod diagnostics;
#[path = "platform/distro.rs"]
pub mod distro;
#[path = "contracts/events.rs"]
pub mod events;
#[path = "runtime/scheduler.rs"]
pub mod scheduler;
pub mod source;
#[path = "platform/state.rs"]
pub mod state;

/// Reverse-DNS application identifier used by desktop, polkit, and Flatpak metadata.
pub const APP_ID: &str = "io.github.aka_0x4C3DD.rpmx";
