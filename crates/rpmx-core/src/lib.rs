//! Core library for rpmX: `v1` NDJSON event schema, distro detection, adapters, and constants.

#![forbid(unsafe_code)]

pub mod adapter;
pub mod config;
pub mod diagnostics;
pub mod distro;
pub mod events;
pub mod scheduler;
pub mod source;
pub mod state;

/// Reverse-DNS application identifier used by desktop, polkit, and Flatpak metadata.
pub const APP_ID: &str = "io.github.aka_0x4C3DD.rpmx";
