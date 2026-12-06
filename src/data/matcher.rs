//! The host's page matcher: one JavaScript expression (`matcher.load`) that
//! installs `globalThis[Symbol.for("oni.m")]` in a tab's reader world, and
//! the calls into it.
//!
//! It runs only in the reader world, through
//! [`evaluate_strict`](crate::cdp::reader::evaluate_strict): never in the
//! page's own world, never re-run, never registered with
//! `addScriptToEvaluateOnNewDocument`, and no `Runtime.enable`. A document
//! gets it on first use: a call that finds the global missing evaluates the
//! source once and asks again, so every navigation installs a fresh copy
//! (and a fresh handle epoch) lazily.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::proto::{DataError, Dispatched};
use crate::cdp::CdpSession;
use crate::cdp::reader::{document_gone, evaluate_strict};

/// What a call answers when the document has no matcher yet. Not a value
/// the matcher returns: none of its methods returns a bare string.
const MISSING: &str = "\u{0}oni.m missing";

/// How long installing the bundle may take (it only defines functions).
const INSTALL_TIMEOUT: Duration = Duration::from_secs(10);

struct Bundle {
    source: String,
    /// The source compiled as one expression in some reader world. A source
    /// that does not is refused before it ever runs.
    checked: bool,
}

/// Why a matcher call did not answer.
#[derive(Debug)]
pub(super) enum CallError {
    /// The document the call ran in went away (a navigation): nothing of the
    /// call survives, and every handle of that document is stale.
    Gone,
    /// Anything else, already in wire form.
    Data(DataError),
}

impl From<DataError> for CallError {
    fn from(e: DataError) -> Self {
        Self::Data(e)
    }
}

#[derive(Default)]
pub(super) struct Matcher {
    bundle: Mutex<Option<Arc<Mutex<Bundle>>>>,
}

impl Matcher {
    /// `matcher.load`: keep the source when its digest is the one claimed.
    /// The one-expression check needs a reader world, so it runs in
    /// [`Matcher::check`] (now, when a tab is live, else on first use).
    pub(super) fn load(&self, source: &str, sha256: &str) -> Result<(), DataError> {
        let digest: String = Sha256::digest(source.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !digest.eq_ignore_ascii_case(sha256.trim()) {
            return Err(DataError::new(
                "BAD_MATCHER",
                format!("the matcher source does not match its sha256 (got {digest})"),
            ));
        }
        if source.trim().is_empty() {
            return Err(DataError::new("BAD_MATCHER", "the matcher source is empty"));
        }
        *self.bundle.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Arc::new(Mutex::new(Bundle {
                source: source.to_string(),
                checked: false,
            })));
        Ok(())
    }

    /// Forget the source (it failed its check).
    pub(super) fn unload(&self) {
        *self.bundle.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn current(&self) -> Result<Arc<Mutex<Bundle>>, DataError> {
        self.bundle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                DataError::new(
                    "BAD_MATCHER",
                    "no matcher is loaded; send matcher.load first",
                )
            })
    }

    /// Refuse a source that is not one expression, without running it: it is
    /// compiled inside two function bodies that are never called. Wrapped in
    /// both `(…)` and `[…]`, a source cannot close the wrapper early and
    /// still compile in both.
    pub(super) async fn check(&self, cdp: &CdpSession) -> Result<(), CallError> {
        let bundle = self.current()?;
        let source = {
            let b = bundle.lock().unwrap_or_else(|e| e.into_inner());
            if b.checked {
                return Ok(());
            }
            b.source.clone()
        };
        let probe = format!(
            "[function(){{return (\n{source}\n);}},function(){{return [\n{source}\n];}}].length"
        );
        let reply = evaluate_strict(cdp, &probe, false, true, INSTALL_TIMEOUT)
            .await
            .map_err(driver)?;
        if let Some(detail) = exception(&reply) {
            return Err(CallError::Data(
                DataError::new("BAD_MATCHER", "the matcher source is not one expression")
                    .with_detail(detail),
            ));
        }
        bundle.lock().unwrap_or_else(|e| e.into_inner()).checked = true;
        Ok(())
    }

    /// Call `method(arg)` on the tab's matcher, installing it first when the
    /// document has none. `by_value: false` returns the remote object (for
    /// `target`, whose element obu hands to CDP).
    pub(super) async fn call(
        &self,
        cdp: &CdpSession,
        method: &str,
        arg: &Value,
        by_value: bool,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        for attempt in 0..2 {
            let reply = self.call_once(cdp, method, arg, by_value, timeout).await?;
            if !is_missing(&reply) {
                return Ok(reply);
            }
            if attempt == 0 {
                self.install(cdp).await?;
            }
        }
        Err(CallError::Data(DataError::new(
            "BAD_MATCHER",
            "the matcher source ran but did not install globalThis[Symbol.for(\"oni.m\")]",
        )))
    }

    /// One call, never installing: `cancel` must not install a matcher into
    /// a document that never ran the request it cancels.
    pub(super) async fn call_once(
        &self,
        cdp: &CdpSession,
        method: &str,
        arg: &Value,
        by_value: bool,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let expression = format!(
            "(function(){{var m=globalThis[Symbol.for(\"oni.m\")];\
             if(m===undefined)return {missing};return m.{method}({arg});}})()",
            missing = json!(MISSING),
        );
        let reply = evaluate_strict(cdp, &expression, true, by_value, timeout)
            .await
            .map_err(driver)?;
        if let Some(detail) = exception(&reply) {
            return Err(CallError::Data(
                DataError::new("BAD_MATCHER", format!("the matcher's {method} threw"))
                    .with_detail(detail),
            ));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn install(&self, cdp: &CdpSession) -> Result<(), CallError> {
        self.check(cdp).await?;
        let source = self
            .current()?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .source
            .clone();
        let reply = evaluate_strict(cdp, &source, false, true, INSTALL_TIMEOUT)
            .await
            .map_err(driver)?;
        if let Some(detail) = exception(&reply) {
            return Err(CallError::Data(
                DataError::new("BAD_MATCHER", "the matcher source threw while installing")
                    .with_detail(detail),
            ));
        }
        Ok(())
    }
}

/// A gone document is [`CallError::Gone`]; anything else is a driver error.
fn driver(e: crate::error::ObuError) -> CallError {
    if document_gone(&e) {
        CallError::Gone
    } else {
        CallError::Data(DataError::from_obu(&e, Dispatched::No))
    }
}

fn is_missing(result: &Value) -> bool {
    result.get("type").and_then(Value::as_str) == Some("string")
        && result.get("value").and_then(Value::as_str) == Some(MISSING)
}

/// The text of a thrown exception, when the call threw.
fn exception(reply: &Value) -> Option<String> {
    let details = reply.get("exceptionDetails")?;
    Some(
        details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("exception")
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_kept_only_under_its_own_digest() {
        let m = Matcher::default();
        let source = "(function(){})()";
        let digest: String = Sha256::digest(source.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let wrong = m.load(source, &"0".repeat(64)).unwrap_err();
        assert_eq!(wrong.code, "BAD_MATCHER");
        assert!(m.current().is_err(), "a refused source is not kept");
        m.load(source, &digest).unwrap();
        assert!(m.current().is_ok());
    }

    #[test]
    fn only_the_sentinel_string_reads_as_missing() {
        assert!(is_missing(&json!({"type": "string", "value": MISSING})));
        assert!(!is_missing(
            &json!({"type": "object", "value": {"rev": "x"}})
        ));
        assert!(!is_missing(&json!({"type": "string", "value": "missing"})));
    }
}
