//! Optional namespace ceilings for fresh workflow starts.
use axum::http::StatusCode;
use serde_json::{Value, json};

use super::{Result, refuse, start_request::MAX_TIMEOUT_SECONDS};

pub(super) const EXECUTION_FIELD: &str = "max_workflow_execution_timeout_seconds";
pub(super) const RUN_FIELD: &str = "max_workflow_run_timeout_seconds";
pub(super) const RECEIPT_FIELD: &str = "workflow_timeout_limits";

pub(super) fn attach_receipt(output: &mut Value, receipt: Option<&Value>) {
    if let Some(receipt) = receipt {
        output[RECEIPT_FIELD] = receipt.clone();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Limits {
    pub(super) execution: Option<i64>,
    pub(super) run: Option<i64>,
}

impl Limits {
    pub(super) fn apply(self, requested: Self) -> (Self, Option<Value>) {
        let effective = Self {
            execution: bounded(requested.execution, self.execution),
            run: bounded(requested.run, self.run),
        };
        let mut evidence = serde_json::Map::new();
        if let Some(limit) = self.execution {
            evidence.insert("execution".into(), choice(requested.execution, limit, effective.execution));
        }
        if let Some(limit) = self.run {
            evidence.insert("run".into(), choice(requested.run, limit, effective.run));
        }
        let receipt = (!evidence.is_empty()).then_some(Value::Object(evidence));
        (effective, receipt)
    }
}

fn bounded(requested: Option<i64>, limit: Option<i64>) -> Option<i64> {
    match (requested, limit) {
        (Some(requested), Some(limit)) => Some(requested.min(limit)),
        _ => requested.or(limit),
    }
}

fn choice(requested: Option<i64>, limit: i64, effective: Option<i64>) -> Value {
    json!({
        "requested_seconds": requested,
        "maximum_seconds": limit,
        "effective_seconds": effective,
        "clamped": requested.is_some_and(|seconds| seconds > limit),
    })
}

#[derive(Clone, Copy)]
pub(super) struct Update {
    execution: Option<Option<i64>>,
    run: Option<Option<i64>>,
}

impl Update {
    pub(super) fn parse(body: &Value) -> Result<Self> {
        Ok(Self {
            execution: requested(body, EXECUTION_FIELD)?,
            run: requested(body, RUN_FIELD)?,
        })
    }

    pub(super) fn resolve(self, stored: Limits) -> Option<Limits> {
        if self.execution.is_none() && self.run.is_none() {
            return None;
        }
        Some(Limits {
            execution: self.execution.unwrap_or(stored.execution),
            run: self.run.unwrap_or(stored.run),
        })
    }
}

fn requested(body: &Value, field: &str) -> Result<Option<Option<i64>>> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => value
            .as_i64()
            .filter(|seconds| (1..=MAX_TIMEOUT_SECONDS).contains(seconds))
            .map(|seconds| Some(Some(seconds)))
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_namespace_definition")),
    }
}
