//! Multi-source package providers (`SourceProvider`) routed via `config.toml`.

#[cfg(feature = "provider-flatpak")]
mod flatpak;

#[cfg(feature = "provider-flatpak")]
pub use flatpak::FlatpakProvider;

use crate::adapter::{
    ActionOutcome, BackendError, DistroAdapter, HistoryRecord, ListFilter, MutatingOp,
    PackageDetails, PackageSummary, RepoSource,
};

/// Uniform source provider contract for native and Phase 2+ sources (Flatpak, COPR, OBS, ...).
pub trait SourceProvider {
    /// Canonical lowercase provider identifier (`"native"`, `"flatpak"`, ...).
    fn id(&self) -> &'static str;

    /// Returns `true` when applying `op` requires root/`pkexec` privilege elevation.
    fn requires_elevation_for(&self, op: &MutatingOp) -> bool;

    /// Searches packages exposed by this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] when the underlying source fails.
    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError>;

    /// Inspects metadata for a package or app identifier.
    ///
    /// # Errors
    /// Returns [`BackendError::NotFound`] or [`BackendError`] on failure.
    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError>;

    /// Lists installed packages or available updates in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError>;

    /// Lists configured repositories or remotes in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError>;

    /// Lists transaction/operation history in this source.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure or unsupported operation.
    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError>;

    /// Plans a mutating operation without mutating state.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;

    /// Applies a mutating operation.
    ///
    /// # Errors
    /// Returns [`BackendError`] on failure.
    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError>;
}

/// Exposes any [`DistroAdapter`] through the uniform [`SourceProvider`] interface.
pub struct NativeSourceProvider<'a>(pub &'a dyn DistroAdapter);

impl SourceProvider for NativeSourceProvider<'_> {
    fn id(&self) -> &'static str {
        "native"
    }

    fn requires_elevation_for(&self, _op: &MutatingOp) -> bool {
        true
    }

    fn search(&self, query: &str) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.search(query)
    }

    fn info(&self, pkg: &str) -> Result<PackageDetails, BackendError> {
        self.0.info(pkg)
    }

    fn list(&self, filter: ListFilter) -> Result<Vec<PackageSummary>, BackendError> {
        self.0.list(filter)
    }

    fn sources_list(&self) -> Result<Vec<RepoSource>, BackendError> {
        self.0.sources_list()
    }

    fn history(&self) -> Result<Vec<HistoryRecord>, BackendError> {
        self.0.history()
    }

    fn plan(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        self.0.plan(op)
    }

    fn apply(&self, op: &MutatingOp) -> Result<ActionOutcome, BackendError> {
        self.0.apply(op)
    }
}
