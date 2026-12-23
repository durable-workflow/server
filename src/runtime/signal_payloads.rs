//! Signal arguments a namespace keeps by reference (Server #979).
//!
//! A signal whose arguments are above the namespace's external payload
//! threshold is admitted by reference: native verifies the referenced blob
//! and stores only the reference. The run's history keeps that reference, and
//! the worker opens it.
use super::store::PreparedControlArguments;
use super::refuse;
use axum::http::StatusCode;
use serde_json::Value;

/// An admitted signal's arguments. Native can normalize plain values, while
/// an authenticated payload belongs to the caller and worker.
pub(super) enum PreparedSignal {
    Plain(PreparedControlArguments),
    Protected { arguments: String, identity: String },
}

impl PreparedSignal {
    pub(super) fn arguments(&self) -> &str {
        match self {
            Self::Plain(prepared) => &prepared.arguments,
            Self::Protected { arguments, .. } => arguments,
        }
    }

    pub(super) fn command(&self) -> &str {
        match self {
            Self::Plain(prepared) => &prepared.command,
            Self::Protected { arguments, .. } => arguments,
        }
    }

    pub(super) fn digest(&self, operation: &str, name: &str, run: Option<&str>) -> String {
        match self {
            Self::Plain(prepared) => super::command_intent::digest(operation, name, &prepared.values, run),
            Self::Protected { identity, .. } => super::command_intent::protected_digest(operation, name, &[identity], run),
        }
    }
}

/// The unchanged target and contract a worker has to validate. A provisional
/// start reserves its run ID for both attempts of the same atomic intake.
#[derive(Debug, PartialEq, Eq)]
pub struct ProtectedSignalValidation {
    pub(super) run_id: String,
    pub(super) workflow_type: String,
    pub(super) task_queue: String,
    pub(super) compatibility: Option<String>,
    pub(super) fingerprint: Option<String>,
    pub(super) contract: Value,
}

pub(super) fn stale_validation() -> super::RuntimeError {
    refuse(StatusCode::CONFLICT, "protected_signal_validation_stale")
}
