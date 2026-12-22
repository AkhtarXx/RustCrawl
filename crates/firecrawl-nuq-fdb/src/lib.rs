//! Read-only NuQ FoundationDB diagnostics. Queue production and consumption
//! continue to use the separately configured Redis runtime.
#![forbid(unsafe_code)]

#[cfg(feature = "native")]
mod database;

#[cfg(feature = "native")]
pub use database::{Client, Error, JobSnapshot};
