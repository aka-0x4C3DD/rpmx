//! `rpmx-gui` headless view-models, AppStream/icon catalog, CLI host bridge, and Relm4 UI.

#![forbid(unsafe_code)]

#[path = "infra/bridge.rs"]
pub mod bridge;
#[path = "infra/catalog/mod.rs"]
pub mod catalog;
#[path = "state/model.rs"]
pub mod model;
#[path = "infra/systemd.rs"]
pub mod systemd;
#[cfg(feature = "gtk")]
pub mod ui;
