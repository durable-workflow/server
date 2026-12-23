//! Conditions whose signals and updates count in the order they were received.
use serde_json::Value;

pub(super) const CONDITION_INPUT_ORDER_FIELD: &str = "condition_wait_input_order";
pub(super) const DURABLE_RECEIPT_ORDER: &str = "durable_receipt_order";

pub(super) fn uses_condition_input_order(payload: &Value) -> bool {
    payload[CONDITION_INPUT_ORDER_FIELD] == DURABLE_RECEIPT_ORDER
}

pub(super) fn supports_condition_input_order(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == CONDITION_INPUT_ORDER_FIELD))
}
