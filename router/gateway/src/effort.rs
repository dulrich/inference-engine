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

/// A `/v1/models` entry's `efforts` object: the requestable levels in canonical order, whether
/// thinking can be switched off, the listed default and (suffixed codex ids) the bare id the
/// level belongs to. Absent on an entry = semantics unknown (never an empty guess).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Efforts {
    pub levels: Vec<String>,
    pub thinking_off: bool,
    pub default: Option<String>,
    pub effort_of: Option<String>,
}

impl Efforts {
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::json!({"levels": self.levels, "thinkingOff": self.thinking_off});
        if let Some(d) = &self.default {
            v["default"] = Value::String(d.clone());
        }
        if let Some(e) = &self.effort_of {
            v["effortOf"] = Value::String(e.clone());
        }
        v
    }

    /// A peer's `efforts` object; anything malformed is `None` (treated as unknown, never a
    /// failure of the row).
    pub fn parse(v: &Value) -> Option<Efforts> {
        let o = v.as_object()?;
        let mut levels = Vec::new();
        let mut last = None;
        for l in o.get("levels")?.as_array()? {
            let l = l.as_str()?;
            let r = REQUESTABLE.iter().position(|x| *x == l)?;
            if last.is_some_and(|x| x >= r) {
                return None;
            }
            last = Some(r);
            levels.push(l.to_string());
        }
        let thinking_off = o.get("thinkingOff")?.as_bool()?;
        let default = match o.get("default") {
            None => None,
            Some(d) => Some(d.as_str().filter(|d| levels.iter().any(|l| l == d))?.into()),
        };
        let effort_of = match o.get("effortOf") {
            None => None,
            Some(e) => Some(e.as_str().filter(|e| !e.trim().is_empty())?.into()),
        };
        Some(Efforts {
            levels,
            thinking_off,
            default,
            effort_of,
        })
    }

    /// One id served by several sources: `levels` intersected (canonical order), `thinkingOff`
    /// only if both, `default` and `effortOf` kept only when both agree (and the default
    /// survives the intersection).
    pub fn merge(&self, other: &Efforts) -> Efforts {
        let levels: Vec<String> = self
            .levels
            .iter()
            .filter(|l| other.levels.contains(l))
            .cloned()
            .collect();
        let default = self
            .default
            .clone()
            .filter(|d| other.default.as_ref() == Some(d) && levels.contains(d));
        let effort_of = self
            .effort_of
            .clone()
            .filter(|e| other.effort_of.as_ref() == Some(e));
        Efforts {
            levels,
            thinking_off: self.thinking_off && other.thinking_off,
            default,
            effort_of,
        }
    }
}

/// The `efforts` of a native-messages (`claude-local`) row: the requestable levels after the
/// `row_for` fallback, keeping (canonical order) only the first level of each distinct
/// delivered row; `thinkingOff` = a `disabled` row exists. No `effortKwargs` = no levels.
pub fn local_efforts(rows: Option<&HashMap<String, Map<String, Value>>>) -> Efforts {
    let mut levels = Vec::new();
    let mut seen: Vec<&Map<String, Value>> = Vec::new();
    if let Some(rows) = rows {
        for e in ALL.into_iter().filter(|e| *e != Effort::Disabled) {
            if let Some((_, row)) = row_for(rows, e) {
                if !seen.contains(&row) {
                    seen.push(row);
                    levels.push(e.name().to_string());
                }
            }
        }
    }
    Efforts {
        levels,
        thinking_off: rows.is_some_and(|r| r.contains_key(Effort::Disabled.name())),
        default: None,
        effort_of: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(v: Value) -> HashMap<String, Map<String, Value>> {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn local_efforts_dedup_by_delivered_row() {
        // Qwen4-style: medium folds onto low, max onto xhigh.
        let q = rows(json!({
            "low": {"reasoning_effort": "low"}, "medium": {"reasoning_effort": "low"},
            "high": {"reasoning_effort": "high"}, "xhigh": {"reasoning_effort": "xhigh"},
            "max": {"reasoning_effort": "xhigh"}, "disabled": {"enable_thinking": false}}));
        let e = local_efforts(Some(&q));
        assert_eq!(e.levels, ["low", "high", "xhigh"]);
        assert!(e.thinking_off && e.default.is_none() && e.effort_of.is_none());
        // xhigh/max without rows fall back to the high row (one level), no disabled row.
        let h = rows(json!({"low": {"t": 1}, "high": {"t": 2}}));
        let e = local_efforts(Some(&h));
        assert_eq!(
            (e.levels.as_slice(), e.thinking_off),
            (&["low".to_string(), "high".to_string()][..], false)
        );
        // No effortKwargs: levels [], thinkingOff false.
        let e = local_efforts(None);
        assert_eq!(e.to_json(), json!({"levels": [], "thinkingOff": false}));
    }

    #[test]
    fn peer_efforts_parse_and_merge() {
        let a = Efforts::parse(
            &json!({"levels": ["low", "medium", "high"], "thinkingOff": true,
            "default": "medium", "effortOf": "codex-a/m"}),
        )
        .unwrap();
        for bad in [
            json!([]),
            json!({"levels": ["high", "low"], "thinkingOff": false}),
            json!({"levels": ["ultra"], "thinkingOff": false}),
            json!({"levels": ["low"]}),
            json!({"levels": ["low"], "thinkingOff": false, "default": "high"}),
            json!({"levels": ["low"], "thinkingOff": false, "effortOf": 3}),
        ] {
            assert_eq!(Efforts::parse(&bad), None, "{bad}");
        }
        // Agreement: default and effortOf kept, levels intersected, thinkingOff only if both.
        let b = Efforts::parse(
            &json!({"levels": ["medium", "high", "xhigh"], "thinkingOff": false,
            "default": "medium", "effortOf": "codex-a/m"}),
        )
        .unwrap();
        assert_eq!(
            a.merge(&b).to_json(),
            json!({"levels": ["medium", "high"], "thinkingOff": false, "default": "medium", "effortOf": "codex-a/m"})
        );
        // Disagreement: both dropped.
        let c = Efforts::parse(&json!({"levels": ["low", "medium"], "thinkingOff": true,
            "default": "low", "effortOf": "codex-b/m"}))
        .unwrap();
        assert_eq!(
            a.merge(&c).to_json(),
            json!({"levels": ["low", "medium"], "thinkingOff": true})
        );
        // An agreed default that does not survive the intersection is dropped.
        let d =
            Efforts::parse(&json!({"levels": ["high"], "thinkingOff": true, "default": "medium"}));
        assert_eq!(d, None);
        let e = Efforts::parse(
            &json!({"levels": ["low", "high"], "thinkingOff": true, "default": "high"}),
        )
        .unwrap();
        let f = Efforts::parse(
            &json!({"levels": ["high", "max"], "thinkingOff": true, "default": "max"}),
        )
        .unwrap();
        assert_eq!(e.merge(&f).default, None);
    }
}
