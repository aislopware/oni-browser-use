//! `observe`: run the host's locator in the page, at once or as a wait.
//!
//! The wait itself runs in the page (a `MutationObserver` that includes
//! attributes, a throttled re-locate, a backstop for layout-only changes);
//! obu holds one `Runtime.callFunctionOn` open on it. A navigation destroys
//! that call's document: the call fails with the stale-context error
//! (`evaluate_strict` never answers it from the page's world, never re-runs
//! it), and `observe` resumes in the new document with the remaining wait
//! and no `sinceRev`, so it answers with the new document's matches at once.
//! The new document installs its own matcher, with a new handle epoch, so
//! every handle of the old one is stale.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::matcher::CallError;
use super::proto::{DataError, opt_string_param, page_result};
use super::session::Session;

/// The longest wait one request may ask for.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// Added to the wait for the call's own CDP deadline: the page answers at
/// `waitMs` at the latest, plus one locate.
const CALL_SLACK: Duration = Duration::from_secs(15);
/// A page that keeps navigating under the locate: give up after this many.
const MAX_RESUMES: u32 = 8;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) async fn observe(
    session: &Session,
    params: &Value,
    mut cancel: watch::Receiver<bool>,
) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let expr = params
        .get("expr")
        .filter(|e| e.get("steps").is_some_and(Value::is_array))
        .ok_or_else(|| DataError::bad_argument("`expr` must be an object with a `steps` array"))?;
    let mut since = opt_string_param(params, "sinceRev")?.map(str::to_string);
    let wait_ms = params
        .get("waitMs")
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .ok_or_else(|| DataError::bad_argument("`waitMs` must be a number >= 0"))?;
    let nearest = match params.get("nearest") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(DataError::bad_argument("`nearest` must be a boolean")),
    };
    let wait = Duration::from_millis(wait_ms as u64).min(MAX_WAIT);
    let tab = session.tab(tab).await?;
    let deadline = Instant::now() + wait;
    for _ in 0..MAX_RESUMES {
        let id = format!("obu-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let left = deadline.saturating_duration_since(Instant::now());
        let mut request = json!({ "id": id, "expr": expr, "waitMs": left.as_millis() as u64 });
        if let Some(rev) = &since {
            request["sinceRev"] = json!(rev);
        }
        if nearest {
            request["nearest"] = json!(true);
        }
        let call = session
            .matcher
            .call(&tab.cdp, "observe", &request, true, left + CALL_SLACK);
        tokio::select! {
            reply = call => match reply {
                Ok(result) => return page_result(result.get("value").cloned().unwrap_or(Value::Null)),
                Err(CallError::Gone) => {
                    since = None;
                }
                Err(CallError::Data(e)) => return Err(e),
            },
            () = cancelled(&mut cancel) => {
                let _ = session
                    .matcher
                    .call_once(&tab.cdp, "cancel", &json!({ "id": id }), true, Duration::from_secs(5))
                    .await;
                return match since {
                    Some(rev) => Ok(json!({ "rev": rev, "unchanged": true })),
                    None => Err(DataError::new("CANCELLED", "observe was cancelled")),
                };
            }
        }
    }
    Err(DataError::new(
        "NAVIGATION_FAILED",
        "the page kept navigating while it was observed",
    ))
}

/// Resolves once the request's cancel flag is set; never when the request
/// ends without one.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|c| *c).await.is_err() {
        std::future::pending::<()>().await;
    }
}
