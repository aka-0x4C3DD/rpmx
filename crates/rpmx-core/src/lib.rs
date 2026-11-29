//! Core library for rpmX: `v1` NDJSON event schema, exit codes, and shared constants.

pub mod events;

/// Reverse-DNS application identifier used by desktop, polkit, and Flatpak metadata.
pub const APP_ID: &str = "io.github.aka_0x4C3DD.rpmx";
