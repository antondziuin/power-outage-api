#![forbid(unsafe_code)]

pub mod adapters;
pub mod auth;
pub mod config;
pub mod coordinator;

pub use adapters::{RemoteFirstDtekAddressClient, RemoteFirstFetcher, json_to_py};
pub use auth::{AuthDecision, AuthenticatedWorker, WorkerAuth, WorkerTokenEntry, sha256_hex};
pub use config::WorkerServerConfig;
pub use coordinator::{CompletedJob, DispatchOutcome, WorkerCoordinator};
