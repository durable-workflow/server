//! Signal arguments a namespace keeps by reference (Server #979).
//!
//! A signal whose arguments are above the namespace's external payload
//! threshold is admitted by reference: native verifies the referenced blob
//! and stores only the reference. The run's history keeps that reference, and
//! the worker opens it.
use super::store::PreparedControlArguments;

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
