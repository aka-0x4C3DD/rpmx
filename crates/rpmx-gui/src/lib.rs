//! `rpmx-gui` headless view-models, AppStream/icon catalog, CLI host bridge, and Relm4 UI.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod catalog;
pub mod model;
pub mod systemd;
#[cfg(feature = "gtk")]
pub mod ui;
