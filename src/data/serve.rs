//! The `obu data` loop: newline-delimited JSON-RPC 2.0 on stdio, one task
//! per request, responses written in completion order by one writer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::proto::{DataError, Dispatched, FRAME_CAP, response, rpc_error, string_param};
use super::session::Session;
use super::{PROTOCOL, observe, obu_call, page_ops, perform};
use crate::error::Result;
use crate::platform::ShutdownSignals;

/// Requests in flight, by id (its JSON text), each with its cancel flag.
type Inflight = Arc<Mutex<HashMap<String, watch::Sender<bool>>>>;

/// Serve until stdin closes, stdout fails or a termination signal arrives,
/// then close the browser if obu launched it.
pub async fn run(host: &str, port: u16) -> Result<()> {
    let mut signals = ShutdownSignals::new(true);
    let session = Arc::new(Session::new(host, port));
    let inflight: Inflight = Arc::default();
    let mut tasks = JoinSet::new();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let (gone_tx, mut gone_rx) = watch::channel(false);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = out_rx.recv().await {
            let mut line = serde_json::to_vec(&frame).unwrap_or_default();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                let _ = gone_tx.send(true);
                break;
            }
        }
    });
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut input = Vec::new();
    let mut idle = tokio::time::interval(std::time::Duration::from_secs(15));
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            _ = signals.recv() => {
                eprintln!("[obu] termination signal — shutting down");
                break;
            }
            _ = gone_rx.wait_for(|gone| *gone) => break,
            Some(_) = tasks.join_next() => {}
            _ = idle.tick() => {
                if inflight.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    session.tick().await;
                }
            }
            read = crate::framing::read_until_limited(&mut reader, b'\n', &mut input, FRAME_CAP) => {
                match read {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                        input.clear();
                        if skip_line(&mut reader).await.is_err() {
                            break;
                        }
                        let _ = out_tx.send(rpc_error(Value::Null, -32600, "request exceeds 8 MiB"));
                        continue;
                    }
                    Err(e) => {
                        eprintln!("[obu] stdin read error: {e}");
                        break;
                    }
                }
                let line = std::mem::take(&mut input);
                if let Some(reply) = accept(&line, &session, &inflight, &out_tx, &mut tasks) {
                    let _ = out_tx.send(reply);
                }
            }
        }
    }

    for flag in inflight.lock().unwrap_or_else(|e| e.into_inner()).values() {
        let _ = flag.send(true);
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    session.shutdown().await;
    drop(out_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer).await;
    Ok(())
}

/// Drop the rest of an oversized line.
async fn skip_line<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        let end = available.iter().position(|&b| b == b'\n');
        let count = end.map_or(available.len(), |i| i + 1);
        reader.consume(count);
        if end.is_some() {
            return Ok(());
        }
    }
}

/// Parse one line and start its request. Returns an immediate reply for a
/// line that is not a request.
fn accept(
    line: &[u8],
    session: &Arc<Session>,
    inflight: &Inflight,
    out: &mpsc::UnboundedSender<Value>,
    tasks: &mut JoinSet<()>,
) -> Option<Value> {
    let text = match std::str::from_utf8(line) {
        Ok(text) => text.trim(),
        Err(e) => {
            return Some(rpc_error(
                Value::Null,
                -32700,
                format!("Parse error: invalid UTF-8: {e}"),
            ));
        }
    };
    if text.is_empty() {
        return None;
    }
    let msg: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Some(rpc_error(Value::Null, -32700, format!("Parse error: {e}"))),
    };
    let id = msg.get("id").cloned().filter(|id| !id.is_null());
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    };
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let Some(id) = id else {
        // A notification: only a cancel means anything.
        if method == "$/cancelRequest"
            && let Some(target) = params.get("id")
            && let Some(flag) = inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&target.to_string())
        {
            let _ = flag.send(true);
        }
        return None;
    };
    if !KNOWN.contains(&method) {
        return Some(rpc_error(id, -32601, format!("Method not found: {method}")));
    }
    let key = id.to_string();
    let (flag, cancel) = watch::channel(false);
    inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone(), flag);
    let session = session.clone();
    let inflight = inflight.clone();
    let out = out.clone();
    let method = method.to_string();
    tasks.spawn(async move {
        let result = handle(&session, &method, &params, cancel).await;
        session.touch().await;
        inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        let _ = out.send(response(id, result));
    });
    None
}

const KNOWN: &[&str] = &[
    "hello",
    "matcher.load",
    "observe",
    "perform",
    "read",
    "keyboard",
    "navigate",
    "tabs.list",
    "tabs.open",
    "tabs.close",
    "dialog.policy",
    "screenshot",
    "obu.call",
];

async fn handle(
    session: &Session,
    method: &str,
    params: &Value,
    cancel: watch::Receiver<bool>,
) -> std::result::Result<Value, DataError> {
    if *cancel.borrow() {
        return Err(DataError::new("CANCELLED", "cancelled before it started"));
    }
    match method {
        "hello" => Ok(json!({
            "protocol": PROTOCOL,
            "obu": env!("CARGO_PKG_VERSION"),
            "lane": if crate::realbrowser::real_lane() { "real" } else { "agent" },
            "activeTab": session.active_tab().await,
        })),
        "matcher.load" => {
            session.matcher.load(
                string_param(params, "source")?,
                string_param(params, "sha256")?,
            )?;
            // With a tab already attached, a source that is not one
            // expression is refused now; otherwise at its first use.
            if let Some(tab) = session.attached_tab().await
                && let Err(super::matcher::CallError::Data(e)) =
                    session.matcher.check(&tab.cdp).await
            {
                session.matcher.unload();
                return Err(e);
            }
            Ok(json!({}))
        }
        "observe" => observe::observe(session, params, cancel).await,
        "perform" => perform::perform(session, params, cancel).await,
        "read" => perform::read(session, params).await,
        "keyboard" => perform::keyboard(session, params, cancel).await,
        "navigate" => page_ops::navigate(session, params, cancel).await,
        "tabs.list" => page_ops::tabs_list(session).await,
        "tabs.open" => page_ops::tabs_open(session, params).await,
        "tabs.close" => page_ops::tabs_close(session, params).await,
        "dialog.policy" => page_ops::dialog_policy(session, params).await,
        "screenshot" => page_ops::screenshot(session, params).await,
        "obu.call" => obu_call::obu_call(session, params).await,
        _ => Err(DataError::bad_argument(format!("unknown method {method}"))),
    }
}

/// Resolves once the request's cancel flag is set; never when the request
/// ends without one.
pub(super) async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|c| *c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// `work`, unless the request is cancelled first: then `CANCELLED`, with
/// `dispatched` saying whether input may have reached the page before.
/// Only for waits that are safe to drop: never between a press and its
/// release.
pub(super) async fn unless_cancelled<T>(
    cancel: &mut watch::Receiver<bool>,
    dispatched: Dispatched,
    work: impl std::future::Future<Output = std::result::Result<T, DataError>>,
) -> std::result::Result<T, DataError> {
    tokio::select! {
        biased;
        () = cancelled(cancel) => {
            Err(DataError::new("CANCELLED", "the request was cancelled").dispatched(dispatched))
        }
        out = work => out,
    }
}
