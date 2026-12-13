//! The one effort model: the closed level set, its named views, and the one row-lookup rule
//! ("the exact row, else `high` for `xhigh`/`max`"). Validation (`config`, `catalog`, `policy`)
//! and the runtime translation (`local_leg`) read the same enum, so they cannot drift.

use serde_json::{Map, Value};
use std::collections::HashMap;

/// One effort level: the five requestable levels plus `disabled` (`thinking.type: disabled`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Disabled,
}

/// Every level, in order: the keys an `effortKwargs` row may name and the levels an
/// `output_config` map must carry.
pub const ALL: [Effort; 6] = [
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
    Effort::Disabled,
];

/// The names of `ALL`, in order.
pub const NAMES: [&str; 6] = {
    let mut out = [""; 6];
    let mut i = 0;
    while i < ALL.len() {
        out[i] = ALL[i].name();
        i += 1;
    }
    out
};

/// The requestable view: the five levels a caller or label may ask for (`disabled` is not a
/// level a label requests; it is `thinking.type`). Also the native backend's
/// `reasoning_effort` vocabulary (Strata `qwen4_dialect.py` `EFFORT`).
pub const REQUESTABLE: &[&str] = NAMES.split_at(5).0;

impl Effort {
    pub const fn name(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
            Effort::Disabled => "disabled",
        }
    }

    /// `xhigh` and `max` fall back to the `high` row when they have none of their own.
    pub const fn falls_back_to_high(self) -> bool {
        matches!(self, Effort::Xhigh | Effort::Max)
    }

    /// Exact (case-sensitive) parse over `ALL`.
    pub fn parse(s: &str) -> Option<Effort> {
        ALL.into_iter().find(|e| e.name() == s)
    }

    /// Exact (case-sensitive) parse over the requestable view.
    pub fn parse_requestable(s: &str) -> Option<Effort> {
        Effort::parse(s).filter(|e| *e != Effort::Disabled)
    }
}

/// The row delivered for `effort` and the level it actually is: the exact row, else (`xhigh`
/// and `max` only) the `high` row, else none.
pub fn row_for(
    levels: &HashMap<String, Map<String, Value>>,
    effort: Effort,
) -> Option<(Effort, &Map<String, Value>)> {
    match levels.get(effort.name()) {
        Some(r) => Some((effort, r)),
        None if effort.falls_back_to_high() => {
            levels.get(Effort::High.name()).map(|r| (Effort::High, r))
        }
        None => None,
    }
}

/// The body's `thinking.type` is `disabled` (trimmed, case-insensitive).
pub fn thinking_disabled(body: &Value) -> bool {
    body.get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case(Effort::Disabled.name()))
}
