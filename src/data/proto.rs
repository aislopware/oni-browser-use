//! The wire shapes of `obu data`: the frame cap, the error object every
//! failure travels in, and the mapping from driver errors to it.

use serde_json::{Map, Value, json};

use crate::error::ObuError;

/// One request or response line, at most.
pub(super) const FRAME_CAP: usize = 8 * 1024 * 1024;

/// Whether anything may have reached the page before the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dispatched {
    No,
    Unknown,
}

/// A failure, as `{ code: -32000, message, data: { code, dispatched, … } }`.
/// Boxed: it is the error of every request path, and most paths succeed.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DataError(Box<ErrorFields>);

/// `code` is the machine-readable `data.code` the host branches on.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ErrorFields {
    pub code: String,
    pub message: String,
    pub dispatched: Dispatched,
    pub detail: Option<String>,
    pub by: Option<String>,
    pub status: Option<i64>,
    pub retry_after_ms: Option<u64>,
    pub control_reason: Option<String>,
}

impl std::ops::Deref for DataError {
    type Target = ErrorFields;
    fn deref(&self) -> &ErrorFields {
        &self.0
    }
}

impl std::ops::DerefMut for DataError {
    fn deref_mut(&mut self) -> &mut ErrorFields {
        &mut self.0
    }
}

impl DataError {
    pub(super) fn new(code: &str, message: impl Into<String>) -> Self {
        Self(Box::new(ErrorFields {
            code: code.to_string(),
            message: message.into(),
            dispatched: Dispatched::No,
            detail: None,
            by: None,
            status: None,
            retry_after_ms: None,
            control_reason: None,
        }))
    }

    pub(super) fn bad_argument(message: impl Into<String>) -> Self {
        Self::new("BAD_ARGUMENT", message)
    }

    pub(super) fn tab_not_found(tab: &str) -> Self {
        Self::new(
            "TAB_NOT_FOUND",
            format!("no tab {tab} in this session; list them with tabs.list"),
        )
    }

    pub(super) fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub(super) fn dispatched(mut self, dispatched: Dispatched) -> Self {
        self.dispatched = dispatched;
        self
    }

    /// A driver error. A host bridge's CDP refusal (`PANEL_RESTRICTED`,
    /// `PANEL_CONTROL`) keeps the bridge's `data.code` and `controlReason`;
    /// a gone connection is `BROWSER_CLOSED`; anything else is
    /// `DRIVER_ERROR` with the driver's own message.
    pub(super) fn from_obu(e: &ObuError, dispatched: Dispatched) -> Self {
        let mut out = match e {
            ObuError::Cdp {
                data: Some(data), ..
            } if data.get("code").and_then(Value::as_str).is_some() => {
                let mut out = Self::new(
                    data.get("code").and_then(Value::as_str).unwrap_or_default(),
                    e.to_string(),
                );
                out.control_reason = data
                    .get("controlReason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                out
            }
            ObuError::Closed | ObuError::Transport(_) => {
                Self::new("BROWSER_CLOSED", format!("the browser is gone: {e}"))
            }
            _ => Self::new("DRIVER_ERROR", e.to_string()),
        };
        out.dispatched = dispatched;
        out
    }

    /// The JSON-RPC error object.
    pub(super) fn to_json(&self) -> Value {
        let mut data = Map::new();
        data.insert("code".into(), json!(self.code));
        data.insert(
            "dispatched".into(),
            json!(match self.dispatched {
                Dispatched::No => "no",
                Dispatched::Unknown => "unknown",
            }),
        );
        if let Some(detail) = &self.detail {
            data.insert("detail".into(), json!(detail));
        }
        if let Some(by) = &self.by {
            data.insert("by".into(), json!(by));
        }
        if let Some(status) = self.status {
            data.insert("status".into(), json!(status));
        }
        if let Some(ms) = self.retry_after_ms {
            data.insert("retryAfterMs".into(), json!(ms));
        }
        if let Some(reason) = &self.control_reason {
            data.insert("controlReason".into(), json!(reason));
        }
        json!({ "code": -32000, "message": self.message, "data": data })
    }
}

/// A page matcher answer: a refusal (nothing was dispatched) or a page-side
/// argument error become errors, anything else is the result. A locator the
/// matcher rejects keeps its own `BAD_LOCATOR` code: the host tells the
/// script to fix the locator, not its arguments.
pub(super) fn page_result(value: Value) -> std::result::Result<Value, DataError> {
    if let Some(error) = value.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let detail = error
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if code == "BAD_LOCATOR" {
            return Err(
                DataError::new("BAD_LOCATOR", format!("bad locator: {detail}")).with_detail(detail),
            );
        }
        return Err(DataError::bad_argument(detail).with_detail(detail));
    }
    if let Some(code) = value.get("refusal").and_then(Value::as_str) {
        let mut e = DataError::new(code, refusal_message(code));
        e.detail = value
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_string);
        e.by = value.get("by").and_then(Value::as_str).map(str::to_string);
        return Err(e);
    }
    Ok(value)
}

fn refusal_message(code: &str) -> String {
    match code {
        "NODE_STALE" => "the element is gone (stale handle); observe again".into(),
        "COVERED" => "another element covers the target's centre".into(),
        "MOVING" => "the target is still moving".into(),
        "DISABLED" => "the target is disabled".into(),
        "NOT_EDITABLE" => "the target is not editable".into(),
        "NOT_TOGGLED" => "the click did not change the checked state".into(),
        "OUTSIDE_VIEWPORT" => "the target's centre is outside the viewport".into(),
        other => format!("refused: {other}"),
    }
}

/// The response line for request `id`.
pub(super) fn response(id: Value, result: std::result::Result<Value, DataError>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e.to_json() }),
    }
}

/// A protocol-level failure (parse error, invalid request, unknown method).
pub(super) fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// A required string parameter.
pub(super) fn string_param<'a>(
    params: &'a Value,
    key: &str,
) -> std::result::Result<&'a str, DataError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| DataError::bad_argument(format!("`{key}` must be a string")))
}

/// An optional string parameter; any other present type is refused.
pub(super) fn opt_string_param<'a>(
    params: &'a Value,
    key: &str,
) -> std::result::Result<Option<&'a str>, DataError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(DataError::bad_argument(format!(
            "`{key}` must be a string when given"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bridge_refusal_keeps_its_code_and_control_reason() {
        let e = ObuError::Cdp {
            code: -32000,
            message: "held by the user".into(),
            data: Some(json!({"code": "PANEL_CONTROL", "controlReason": "humanControl"})),
        };
        let out = DataError::from_obu(&e, Dispatched::No).to_json();
        assert_eq!(out["code"], -32000);
        assert_eq!(out["data"]["code"], "PANEL_CONTROL");
        assert_eq!(out["data"]["controlReason"], "humanControl");
        assert_eq!(out["data"]["dispatched"], "no");
    }

    #[test]
    fn page_answers_map_to_refusals_and_argument_errors() {
        let covered = page_result(json!({"refusal": "COVERED", "by": "div#veil"})).unwrap_err();
        let wire = covered.to_json();
        assert_eq!(wire["data"]["code"], "COVERED");
        assert_eq!(wire["data"]["dispatched"], "no");
        assert_eq!(wire["data"]["by"], "div#veil");
        let locator =
            page_result(json!({"error": {"code": "BAD_LOCATOR", "detail": "empty"}})).unwrap_err();
        assert_eq!(locator.code, "BAD_LOCATOR");
        assert_eq!(locator.detail.as_deref(), Some("empty"));
        let argument =
            page_result(json!({"error": {"code": "BAD_ARGUMENT", "detail": "not a <select>"}}))
                .unwrap_err();
        assert_eq!(argument.code, "BAD_ARGUMENT");
        let ok = json!({"rev": "r1", "total": 0, "nodes": []});
        assert_eq!(page_result(ok.clone()).unwrap(), ok);
    }

    #[test]
    fn plain_driver_errors_are_named_as_such() {
        let closed = DataError::from_obu(&ObuError::Closed, Dispatched::Unknown).to_json();
        assert_eq!(closed["data"]["code"], "BROWSER_CLOSED");
        assert_eq!(closed["data"]["dispatched"], "unknown");
        let cdp = ObuError::Cdp {
            code: -32000,
            message: "nope".into(),
            data: None,
        };
        assert_eq!(
            DataError::from_obu(&cdp, Dispatched::No).to_json()["data"]["code"],
            "DRIVER_ERROR"
        );
    }
}
