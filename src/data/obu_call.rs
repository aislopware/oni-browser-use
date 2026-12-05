//! `obu.call`: the `see`, `state` and `vision` tools (and `act` for `eval`
//! only) against one tab, answered with the MCP result unchanged.
//!
//! The host decodes what a script may pass; obu holds the same line here so
//! a decode slip cannot navigate, block requests, replace the session's tabs
//! or run a plan behind the host's back.

use serde_json::{Value, json};

use super::proto::{DataError, Dispatched, opt_string_param, string_param};
use super::session::Session;

/// Why `obu.call` refuses `tool` with `args`, if it does.
fn refusal(tool: &str, args: &Value) -> Option<String> {
    let has = |key: &str| args.get(key).is_some_and(|v| !v.is_null());
    match tool {
        "see" => ["url", "block", "clear"]
            .into_iter()
            .find(|k| has(k))
            .map(|k| format!("see.{k} is not available through obu.call")),
        "vision" => has("url").then(|| "vision.url is not available through obu.call".into()),
        "act" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            if action != "eval" {
                Some(format!(
                    "act {action:?} is not available through obu.call; only eval is"
                ))
            } else {
                ["url", "block"]
                    .into_iter()
                    .find(|k| has(k))
                    .map(|k| format!("act eval with {k} is not available through obu.call"))
            }
        }
        "state" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("");
            matches!(
                op,
                "tabs" | "open-tab" | "close-tab" | "switch-tab" | "save" | "load" | "compress"
            )
            .then(|| format!("state {op:?} is not available through obu.call; use tabs.*"))
        }
        other => Some(format!(
            "tool {other:?} is not available through obu.call; use see, state, vision or act"
        )),
    }
}

pub(super) async fn obu_call(session: &Session, params: &Value) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let tool = string_param(params, "tool")?;
    let args = match params.get("args") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => return Err(DataError::bad_argument("`args` must be an object")),
    };
    if let Some(why) = refusal(tool, &args) {
        return Err(DataError::bad_argument(why));
    }
    let tab = session.tab(tab).await?;
    let mut page = tab.page.lock().await;
    let reply = crate::mcp::server::handle_tools_call(
        None,
        &json!({ "name": tool, "arguments": args }),
        &mut page,
    )
    .await
    .map_err(|e| DataError::from_obu(&e, Dispatched::Unknown))?;
    let result = reply.get("result").cloned().unwrap_or(Value::Null);
    let mut out = json!({ "content": result.get("content").cloned().unwrap_or(json!([])) });
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        out["isError"] = json!(true);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutating_and_navigating_arguments_are_refused() {
        for (tool, args) in [
            ("see", json!({"url": "https://example.com"})),
            ("see", json!({"block": "images"})),
            ("see", json!({"clear": true})),
            ("vision", json!({"url": "https://example.com"})),
            ("act", json!({"action": "click", "ref": "e1"})),
            ("act", json!({"action": "batch", "steps": []})),
            ("act", json!({"action": "paginate"})),
            (
                "act",
                json!({"action": "eval", "js": "1", "url": "https://example.com"}),
            ),
            ("act", json!({"action": "eval", "js": "1", "block": "ads"})),
            (
                "state",
                json!({"op": "open-tab", "url": "https://example.com"}),
            ),
            ("state", json!({"op": "save", "name": "s"})),
            ("state", json!({"op": "tabs"})),
            ("run", json!({"steps": []})),
        ] {
            assert!(refusal(tool, &args).is_some(), "{tool} {args}");
        }
        for (tool, args) in [
            ("see", json!({"mode": "content"})),
            ("vision", json!({"path": "/tmp/x.png"})),
            (
                "act",
                json!({"action": "eval", "js": "1", "format": "json"}),
            ),
            ("state", json!({"op": "cookies"})),
            ("state", json!({"op": "set-ls", "name": "k", "value": "v"})),
        ] {
            assert!(refusal(tool, &args).is_none(), "{tool} {args}");
        }
    }
}
