//! NuQ FoundationDB queue core and native diagnostics.
//!
//! The `core` feature (default) compiles the portable transactional admission,
//! promotion, group and sweeper logic against the [`tx::Tx`] abstraction and
//! runs on every platform. The `native` feature adds the FoundationDB client
//! adapter, external-slot transactions and the diagnostic executable.
#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)]

pub mod groups;
pub mod ops;
pub mod queue;
pub mod sweeper;
pub mod tx;

#[cfg(feature = "native")]
mod database;
#[cfg(feature = "native")]
mod slots;

#[cfg(feature = "native")]
pub use database::{
  ClaimedJob, Client, Error, JobSnapshot, NewStandaloneJob, Outcome, is_fdb_configured,
};
#[cfg(feature = "native")]
pub use groups::GroupOptions;

pub use groups::{GroupSummary, create_group_core};
pub use ops::OpsCtx;
pub use queue::{
  ClaimedJobView, EnqueuedJob, Gate, GroupNumericStats, JobOptions, JobView, KeyGate, NewJob,
  OutcomeKind, QueueConfig,
};
pub use sweeper::SweepStats;
pub use tx::{Error as CoreError, MockTx, Tx, TxContext};

#[cfg(test)]
mod tests;
