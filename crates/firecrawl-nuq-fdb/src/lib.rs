//! Native NuQ FoundationDB diagnostics and lease operations. Queue production and consumption
//! continue to use the separately configured Redis runtime.
#![forbid(unsafe_code)]

#[cfg(feature = "native")]
mod database;

#[cfg(feature = "native")]
mod groups;

#[cfg(feature = "native")]
pub use database::{ClaimedJob, Client, Error, JobSnapshot, NewStandaloneJob, Outcome};

#[cfg(feature = "native")]
pub use groups::GroupOptions;
