//! `perform`, `read` and `keyboard`: strict actions on a matched element.
//!
//! The page checks the target first (resolve, scroll into view, stability,
//! enabled/editable, hit test — the matcher's `probe`); a refusal there
//! means nothing was sent. Then obu sends trusted input over CDP: the same
//! humanized mouse paths and key events `obu mcp` uses, never a JavaScript
//! click, and no fallback when the trusted path fails. Nothing settles
//! afterwards: the result says whether a main-frame navigation started
//! within 300 ms, and which dialog (if any) was answered meanwhile.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::matcher::CallError;
use super::proto::{DataError, Dispatched, opt_string_param, page_result, string_param};
use super::serve::{cancelled, unless_cancelled};
use super::session::Session;
use super::tabs::Tab;
use crate::action::input::{
    MouseClickOpts, char_to_key_code, dispatch_key, dispatch_mouse_click_opts,
    dispatch_mouse_move_bounded, key_event, named_key,
};
use crate::action::upload::{UploadCheck, readback};
use crate::cdp::CdpSession;
use crate::error::ObuError;

/// A matcher call that touches one element (probe, read, select, target).
const ELEMENT_CALL: Duration = Duration::from_secs(15);
/// How long after the input a main-frame navigation still counts as its own.
const NAVIGATION_WINDOW: Duration = Duration::from_millis(300);
/// The longest per-character delay `pressSequentially` takes.
const MAX_DELAY: Duration = Duration::from_secs(10);

/// One action's arguments, checked before anything reaches the page.
#[derive(Debug, Clone, PartialEq)]
enum Act {
    Click(MouseClickOpts),
    Hover,
    Fill(String),
    Type { text: String, delay: Duration },
    Press(String),
    Check(bool),
    Select(Vec<Value>),
    Files(Vec<String>),
    Scroll,
}

fn parse_act(action: &str, args: &Value) -> Result<Act, DataError> {
    let args = match args {
        Value::Null => &Value::Object(Default::default()),
        Value::Object(_) => args,
        _ => return Err(DataError::bad_argument("`args` must be an object")),
    };
    Ok(match action {
        "click" | "dblclick" => {
            let button = match opt_string_param(args, "button")? {
                None | Some("left") => "left",
                Some("right") => "right",
                Some("middle") => "middle",
                Some(other) => {
                    return Err(DataError::bad_argument(format!(
                        "unsupported button {other:?}; use left, right or middle"
                    )));
                }
            };
            let mut modifiers = 0u8;
            match args.get("modifiers") {
                None | Some(Value::Null) => {}
                Some(Value::Array(names)) => {
                    for name in names {
                        modifiers |= match name.as_str() {
                            Some("Alt") => 1,
                            Some("Control") => 2,
                            Some("Meta") => 4,
                            Some("Shift") => 8,
                            _ => {
                                return Err(DataError::bad_argument(format!(
                                    "unsupported modifier {name}; use Alt, Control, Meta or Shift"
                                )));
                            }
                        };
                    }
                }
                Some(_) => return Err(DataError::bad_argument("`modifiers` must be an array")),
            }
            Act::Click(MouseClickOpts {
                button,
                click_count: if action == "dblclick" { 2 } else { 1 },
                modifiers,
            })
        }
        "hover" => Act::Hover,
        "fill" => Act::Fill(string_param(args, "value")?.to_string()),
        "pressSequentially" => {
            let delay = match args.get("delay") {
                None | Some(Value::Null) => Duration::ZERO,
                Some(v) => v
                    .as_f64()
                    .filter(|ms| ms.is_finite() && *ms >= 0.0)
                    .map(|ms| Duration::from_millis(ms as u64).min(MAX_DELAY))
                    .ok_or_else(|| DataError::bad_argument("`delay` must be a number >= 0"))?,
            };
            Act::Type {
                text: string_param(args, "text")?.to_string(),
                delay,
            }
        }
        "press" => {
            let key = string_param(args, "key")?;
            if !valid_key(key) {
                return Err(DataError::bad_argument(format!("unsupported key {key:?}")));
            }
            Act::Press(key.to_string())
        }
        "check" => Act::Check(true),
        "uncheck" => Act::Check(false),
        "selectOption" => {
            let values = args
                .get("values")
                .and_then(Value::as_array)
                .ok_or_else(|| DataError::bad_argument("`values` must be an array"))?;
            for value in values {
                let plain = value.get("s").is_some_and(Value::is_string);
                let pattern = value.get("re").is_some_and(Value::is_string)
                    && value.get("flags").is_some_and(Value::is_string);
                if !plain && !pattern {
                    return Err(DataError::bad_argument(
                        "each of `values` must be {s} or {re, flags}",
                    ));
                }
            }
            Act::Select(values.clone())
        }
        "setInputFiles" => {
            let files = args
                .get("files")
                .and_then(Value::as_array)
                .ok_or_else(|| DataError::bad_argument("`files` must be an array of paths"))?;
            Act::Files(
                files
                    .iter()
                    .map(|f| {
                        f.as_str().map(str::to_string).ok_or_else(|| {
                            DataError::bad_argument("each of `files` must be a path")
                        })
                    })
                    .collect::<Result<_, _>>()?,
            )
        }
        "scrollIntoView" | "scrollUntilVisible" => Act::Scroll,
        other => {
            return Err(DataError::bad_argument(format!(
                "unsupported action {other:?}"
            )));
        }
    })
}

/// Whether `dispatch_key` can send `key`: one character, a named key, or a
/// chord of modifiers and one of those.
fn valid_key(key: &str) -> bool {
    let single = |k: &str| k.chars().count() == 1 || named_key(k).is_some();
    if single(key) {
        return true;
    }
    let mut parts: Vec<&str> = key.split('+').map(str::trim).collect();
    let Some(last) = parts.pop() else {
        return false;
    };
    !parts.is_empty()
        && single(last)
        && parts.iter().all(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "ctrl" | "control" | "alt" | "shift" | "meta" | "cmd" | "command" | "super" | "win"
            )
        })
}

/// A cancel stops it while it waits for the tab, checks the target, or
/// between typed characters; a mouse gesture, once started, ends first.
pub(super) async fn perform(
    session: &Session,
    params: &Value,
    mut cancel: watch::Receiver<bool>,
) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let h = string_param(params, "h")?;
    let action = string_param(params, "action")?;
    let act = parse_act(action, params.get("args").unwrap_or(&Value::Null))?;
    let tab = session.tab(tab).await?;
    // One action at a time per tab, with the idle hum held still.
    let page = unless_cancelled(&mut cancel, Dispatched::No, async {
        Ok(tab.page.lock().await)
    })
    .await?;
    let _busy = page.busy();
    let _ = tab.take_dialog();

    let already = unless_cancelled(&mut cancel, Dispatched::No, async {
        match &act {
            Act::Check(want) if checked(session, &tab, h).await? == *want => Ok(Some(*want)),
            _ => Ok(None),
        }
    })
    .await?;
    if let Some(want) = already {
        return Ok(json!({ "readback": want }));
    }
    let probe =
        unless_cancelled(&mut cancel, Dispatched::No, probe(session, &tab, h, action)).await?;
    if act == Act::Scroll {
        return Ok(json!({}));
    }
    let watch = NavWatch::start(&tab.cdp).await;
    let readback = dispatch(session, &tab, h, &act, &probe, &mut cancel).await?;
    let navigated = watch.navigated(NAVIGATION_WINDOW).await;
    drop(page);
    let mut out = json!({});
    if let Some(value) = readback {
        out["readback"] = value;
    }
    if navigated {
        out["navigated"] = json!(true);
    }
    if let Some(dialog) = tab.take_dialog() {
        out["dialog"] = json!({ "type": dialog.kind, "message": dialog.message });
    }
    Ok(out)
}

/// Where the page says to press, after its checks passed: the point its hit
/// test took, inside the part of the target that shows.
struct Probe {
    x: f64,
    y: f64,
}

async fn probe(session: &Session, tab: &Tab, h: &str, action: &str) -> Result<Probe, DataError> {
    let value = element_call(session, tab, "probe", json!({ "h": h, "action": action })).await?;
    let coordinate = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
    };
    match (coordinate("x"), coordinate("y")) {
        (Some(x), Some(y)) => Ok(Probe { x, y }),
        _ => Err(DataError::new(
            "BAD_MATCHER",
            "the matcher's probe returned no point",
        )),
    }
}

/// A by-value matcher call on one element. A gone document means a stale
/// handle; refusals and page errors become wire errors.
async fn element_call(
    session: &Session,
    tab: &Tab,
    method: &str,
    arg: Value,
) -> Result<Value, DataError> {
    match session
        .matcher
        .call(&tab.cdp, method, &arg, true, ELEMENT_CALL)
        .await
    {
        Ok(result) => page_result(result.get("value").cloned().unwrap_or(Value::Null)),
        Err(CallError::Gone) => Err(stale()),
        Err(CallError::Data(e)) => Err(e),
    }
}

fn stale() -> DataError {
    DataError::new(
        "NODE_STALE",
        "the element's document is gone (stale handle); observe again",
    )
}

async fn checked(session: &Session, tab: &Tab, h: &str) -> Result<bool, DataError> {
    let value = element_call(session, tab, "read", json!({ "h": h, "what": "checked" })).await?;
    value
        .get("value")
        .and_then(Value::as_bool)
        .ok_or_else(|| DataError::bad_argument("the target has no checked state"))
}

/// The element itself, as a remote object in the reader world.
async fn target(session: &Session, tab: &Tab, h: &str, purpose: &str) -> Result<String, DataError> {
    let arg = json!({ "h": h, "purpose": purpose });
    match session
        .matcher
        .call(&tab.cdp, "target", &arg, false, ELEMENT_CALL)
        .await
    {
        Ok(result) => match result.get("objectId").and_then(Value::as_str) {
            Some(id) => Ok(id.to_string()),
            None if purpose == "files" => Err(DataError::bad_argument(
                "the target is not an <input type=file> or its <label>",
            )),
            None => Err(stale()),
        },
        Err(CallError::Gone) => Err(stale()),
        Err(CallError::Data(e)) => Err(e),
    }
}

/// Step 6: the input itself. Returns the action's readback.
/// The pointer lands on the probe's point (±0.8 px), not anywhere in the box:
/// only that point passed the hit test.
async fn dispatch(
    session: &Session,
    tab: &Arc<Tab>,
    h: &str,
    act: &Act,
    probe: &Probe,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Option<Value>, DataError> {
    let cdp = &tab.cdp;
    let (x, y) = (probe.x, probe.y);
    match act {
        Act::Click(opts) => {
            mouse(tab, |cdp, lm| {
                dispatch_mouse_click_opts(cdp, x, y, lm, *opts)
            })
            .await?;
            Ok(None)
        }
        Act::Hover => {
            let mut queued = false;
            mouse(tab, |cdp, lm| async move {
                dispatch_mouse_move_bounded(cdp, (x, y), lm, None, &mut queued)
                    .await
                    .map(|_| ())
            })
            .await?;
            Ok(None)
        }
        Act::Check(want) => {
            let opts = MouseClickOpts::default();
            mouse(tab, |cdp, lm| {
                dispatch_mouse_click_opts(cdp, x, y, lm, opts)
            })
            .await?;
            let now = checked(session, tab, h)
                .await
                .map_err(|e| e.dispatched(Dispatched::Unknown))?;
            if now != *want {
                // The click was sent: the host must not take this for a
                // refusal and click again.
                return Err(DataError::new(
                    "NOT_TOGGLED",
                    "clicked, but the checked state did not change",
                )
                .with_detail("clicked; the checked state did not change")
                .dispatched(Dispatched::Unknown));
            }
            Ok(Some(json!(now)))
        }
        Act::Fill(value) => {
            focus(session, tab, h).await?;
            keys(|| select_all(cdp)).await?;
            if value.is_empty() {
                keys(|| dispatch_key(cdp, "Backspace")).await?;
            } else {
                cdp.send("Input.insertText", Some(json!({ "text": value })))
                    .await
                    .map_err(|e| after_input(&e))?;
            }
            Ok(Some(text_value(session, tab, h).await?))
        }
        Act::Type { text, delay } => {
            focus(session, tab, h).await?;
            type_chars(cdp, text, *delay, cancel).await?;
            Ok(None)
        }
        Act::Press(key) => {
            focus(session, tab, h).await?;
            keys(|| dispatch_key(cdp, key)).await?;
            Ok(None)
        }
        Act::Select(values) => {
            let value = element_call(
                session,
                tab,
                "selectOption",
                json!({ "h": h, "values": values }),
            )
            .await?;
            Ok(Some(value.get("value").cloned().unwrap_or(Value::Null)))
        }
        Act::Files(files) => {
            let input = target(session, tab, h, "files").await?;
            let release = || async {
                let _ = cdp
                    .send("Runtime.releaseObject", Some(json!({ "objectId": input })))
                    .await;
            };
            // The host confined every path already; the browser gets them as
            // `action::perform`'s upload hands them over (staged for a
            // sandboxed browser where one needs it).
            let mut sources = Vec::with_capacity(files.len());
            let mut handed = Vec::with_capacity(files.len());
            for file in files {
                let raw = std::path::Path::new(file);
                let canon = std::fs::canonicalize(raw).unwrap_or_else(|_| raw.to_path_buf());
                match crate::browser::upload_path(&canon) {
                    Ok(path) => handed.push(path.to_string_lossy().into_owned()),
                    Err(e) => {
                        release().await;
                        return Err(DataError::bad_argument(format!(
                            "cannot upload {file}: {e}"
                        )));
                    }
                }
                sources.push(canon);
            }
            // One command: it sets every file or none.
            if let Err(e) = cdp
                .send(
                    "DOM.setFileInputFiles",
                    Some(json!({ "objectId": input, "files": handed })),
                )
                .await
            {
                release().await;
                return Err(DataError::from_obu(&e, Dispatched::No));
            }
            let check = match sources.first() {
                Some(first) => readback(cdp, &input, first).await,
                None => UploadCheck::Delivered,
            };
            release().await;
            Ok(Some(upload_readback(&check, &sources)))
        }
        Act::Scroll => Ok(None),
    }
}

/// Run a mouse helper. Its first event is always a move, which records the
/// pointer's position when it lands: an error before any move landed sent
/// nothing (`dispatched: "no"`), one after may have (`"unknown"`).
async fn mouse<'a, F, Fut>(tab: &'a Tab, run: F) -> Result<(), DataError>
where
    F: FnOnce(&'a CdpSession, &'a Arc<std::sync::Mutex<Option<(f64, f64)>>>) -> Fut,
    Fut: std::future::Future<Output = crate::error::Result<()>>,
{
    let before = *tab.last_mouse.lock().unwrap_or_else(|e| e.into_inner());
    run(&tab.cdp, &tab.last_mouse).await.map_err(|e| {
        let after = *tab.last_mouse.lock().unwrap_or_else(|e| e.into_inner());
        let dispatched = if after == before {
            Dispatched::No
        } else {
            Dispatched::Unknown
        };
        DataError::from_obu(&e, dispatched)
    })
}

/// Run a key helper. A host bridge that restricts input refuses its first
/// event, so nothing was sent; any other failure may have come mid-sequence.
async fn keys<F, Fut>(run: F) -> Result<(), DataError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = crate::error::Result<()>>,
{
    run().await.map_err(|e| after_input(&e))
}

fn after_input(e: &ObuError) -> DataError {
    let out = DataError::from_obu(e, Dispatched::Unknown);
    if out.code == "PANEL_RESTRICTED" {
        out.dispatched(Dispatched::No)
    } else {
        out
    }
}

/// Focus the target (`DOM.focus`), so key events go to it. Not an input
/// event: a failure here sent nothing.
async fn focus(session: &Session, tab: &Tab, h: &str) -> Result<(), DataError> {
    let object = target(session, tab, h, "focus").await?;
    let focused = tab
        .cdp
        .send("DOM.focus", Some(json!({ "objectId": object })))
        .await;
    let _ = tab
        .cdp
        .send("Runtime.releaseObject", Some(json!({ "objectId": object })))
        .await;
    focused
        .map(|_| ())
        .map_err(|e| DataError::from_obu(&e, Dispatched::No))
}

/// Select the focused field's content: the platform's select-all chord,
/// carrying Chrome's `selectAll` editing command (which a synthesized chord
/// alone does not trigger on macOS).
async fn select_all(cdp: &CdpSession) -> crate::error::Result<()> {
    let (name, code, vk, bit) = if cfg!(target_os = "macos") {
        ("Meta", "MetaLeft", 91, 4u8)
    } else {
        ("Control", "ControlLeft", 17, 2u8)
    };
    cdp.send(
        "Input.dispatchKeyEvent",
        Some(key_event("keyDown", name, code, vk, bit, None)),
    )
    .await?;
    let mut down = key_event("rawKeyDown", "a", "KeyA", 65, bit, None);
    down["commands"] = json!(["selectAll"]);
    cdp.send("Input.dispatchKeyEvent", Some(down)).await?;
    cdp.send(
        "Input.dispatchKeyEvent",
        Some(key_event("keyUp", "a", "KeyA", 65, bit, None)),
    )
    .await?;
    cdp.send(
        "Input.dispatchKeyEvent",
        Some(key_event("keyUp", name, code, vk, 0, None)),
    )
    .await?;
    Ok(())
}

/// One key press per character: printable ASCII through `dispatch_key`
/// (Shift where the US layout needs it), newline and tab as their keys, and
/// anything else as an IME-style commit. `delay` is waited between keys.
/// A cancel stops it between keys.
async fn type_chars(
    cdp: &CdpSession,
    text: &str,
    delay: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), DataError> {
    let mut sent = false;
    let chars: Vec<char> = text.chars().collect();
    let stopped = |sent: bool| {
        DataError::new("CANCELLED", "typing was cancelled").dispatched(if sent {
            Dispatched::Unknown
        } else {
            Dispatched::No
        })
    };
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
            continue;
        }
        if *cancel.borrow() {
            return Err(stopped(sent));
        }
        let result = match ch {
            '\n' | '\r' => dispatch_key(cdp, "Enter").await,
            '\t' => dispatch_key(cdp, "Tab").await,
            c if c.is_ascii_graphic() || c == ' ' => dispatch_key(cdp, &c.to_string()).await,
            c => cdp
                .send("Input.insertText", Some(json!({ "text": c.to_string() })))
                .await
                .map(|_| ()),
        };
        if let Err(e) = result {
            return Err(if sent {
                DataError::from_obu(&e, Dispatched::Unknown)
            } else {
                after_input(&e)
            });
        }
        sent = true;
        if !delay.is_zero() && i + 1 < chars.len() {
            tokio::select! {
                biased;
                () = cancelled(cancel) => return Err(stopped(sent)),
                () = tokio::time::sleep(delay) => {}
            }
        }
    }
    Ok(())
}

/// What a field holds after `fill`: its value, or the text of a
/// contenteditable host.
async fn text_value(session: &Session, tab: &Tab, h: &str) -> Result<Value, DataError> {
    let read =
        |what: &'static str| element_call(session, tab, "read", json!({ "h": h, "what": what }));
    let value = match read("inputValue").await {
        Err(e) if e.code == "BAD_ARGUMENT" => read("innerText").await,
        other => other,
    }
    .map_err(|e| e.dispatched(Dispatched::Unknown))?;
    Ok(value.get("value").cloned().unwrap_or(Value::Null))
}

/// The upload's readback: the file names the input took, and whether the
/// first one was read back whole in the page.
fn upload_readback(check: &UploadCheck, sources: &[std::path::PathBuf]) -> Value {
    let names: Vec<String> = sources
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    match check {
        UploadCheck::Delivered => json!({ "files": names, "verified": true }),
        UploadCheck::Unverified(why) => {
            json!({ "files": names, "verified": false, "note": why })
        }
        UploadCheck::Undelivered(why) => {
            json!({ "files": names, "verified": false, "delivered": false, "note": why })
        }
    }
}

/// Watches one tab for a main-frame navigation from the moment an action
/// starts. Subscribed before the input, so a navigation that starts while it
/// is still being sent is seen too.
struct NavWatch {
    events: crate::cdp::SessionSubscription,
    main: Option<String>,
}

impl NavWatch {
    async fn start(cdp: &CdpSession) -> Self {
        let events = cdp.subscribe();
        let main = cdp
            .send("Page.getFrameTree", None)
            .await
            .ok()
            .and_then(|t| {
                t.pointer("/frameTree/frame/id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        Self { events, main }
    }

    async fn navigated(mut self, window: Duration) -> bool {
        let deadline = Instant::now() + window;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match tokio::time::timeout(left, self.events.recv()).await {
                Ok(Ok(event)) => {
                    if main_frame_navigation(&event.method, &event.params, self.main.as_deref()) {
                        return true;
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) | Err(_) => {
                    return false;
                }
            }
        }
    }
}

/// A navigation of the main frame to another document has started (or
/// committed). Same-document navigations (a hash, `pushState`) keep the
/// document, and so the handles; a link opening a new tab is not this
/// frame's.
fn main_frame_navigation(method: &str, params: &Value, main: Option<&str>) -> bool {
    let is_main = |id: Option<&str>| match (id, main) {
        (Some(id), Some(main)) => id == main,
        _ => false,
    };
    match method {
        "Page.frameRequestedNavigation" => {
            is_main(params.get("frameId").and_then(Value::as_str))
                && params
                    .get("disposition")
                    .and_then(Value::as_str)
                    .is_none_or(|d| d == "currentTab")
        }
        "Page.frameStartedNavigating" => {
            is_main(params.get("frameId").and_then(Value::as_str))
                && !params
                    .get("navigationType")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("ameDocument"))
        }
        "Page.frameStartedLoading" => is_main(params.get("frameId").and_then(Value::as_str)),
        "Page.frameNavigated" => {
            let frame = params.get("frame");
            match main {
                Some(_) => is_main(frame.and_then(|f| f.get("id")).and_then(Value::as_str)),
                None => frame.is_some_and(|f| f.get("parentId").is_none()),
            }
        }
        _ => false,
    }
}

pub(super) async fn read(session: &Session, params: &Value) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let h = string_param(params, "h")?;
    let what = string_param(params, "what")?;
    if !matches!(
        what,
        "textContent" | "innerText" | "inputValue" | "boundingBox" | "checked"
    ) {
        return Err(DataError::bad_argument(format!(
            "unsupported read {what:?}; use textContent, innerText, inputValue, boundingBox or checked"
        )));
    }
    let tab = session.tab(tab).await?;
    let value = element_call(session, &tab, "read", json!({ "h": h, "what": what })).await?;
    Ok(json!({ "value": value.get("value").cloned().unwrap_or(Value::Null) }))
}

/// `keyboard`: keys to whatever has focus, with no target.
pub(super) async fn keyboard(
    session: &Session,
    params: &Value,
    mut cancel: watch::Receiver<bool>,
) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let op = string_param(params, "op")?;
    let key = opt_string_param(params, "key")?;
    let text = opt_string_param(params, "text")?;
    let need_key = || {
        key.filter(|k| !k.is_empty())
            .ok_or_else(|| DataError::bad_argument(format!("`{op}` needs `key`")))
    };
    // Checked before the tab: a bad request never launches a browser.
    let single = match op {
        "press" => {
            let key = need_key()?;
            if !valid_key(key) {
                return Err(DataError::bad_argument(format!("unsupported key {key:?}")));
            }
            None
        }
        "down" | "up" => Some(single_key(need_key()?)?),
        "type" => {
            if text.is_none() {
                return Err(DataError::bad_argument("`type` needs `text`"));
            }
            None
        }
        other => {
            return Err(DataError::bad_argument(format!(
                "unsupported op {other:?}; use press, type, down or up"
            )));
        }
    };
    let tab = session.tab(tab).await?;
    let page = unless_cancelled(&mut cancel, Dispatched::No, async {
        Ok(tab.page.lock().await)
    })
    .await?;
    let _busy = page.busy();
    let cdp = &tab.cdp;
    match (op, single) {
        ("press", _) => keys(|| dispatch_key(cdp, key.unwrap_or_default())).await?,
        ("type", _) => {
            type_chars(cdp, text.unwrap_or_default(), Duration::ZERO, &mut cancel).await?;
        }
        (_, Some(k)) => {
            let held = tab.modifiers.load(Ordering::Relaxed);
            let down = op == "down";
            let bits = match k.modifier {
                0 => held,
                bit if down => held | bit,
                bit => held & !bit,
            };
            let kind = match (down, &k.text) {
                (false, _) => "keyUp",
                (true, Some(_)) => "keyDown",
                (true, None) => "rawKeyDown",
            };
            let event = key_event(
                kind,
                &k.key,
                &k.code,
                k.vk,
                bits,
                k.text.as_deref().filter(|_| down),
            );
            keys(|| async {
                cdp.send("Input.dispatchKeyEvent", Some(event))
                    .await
                    .map(|_| ())
            })
            .await?;
            tab.modifiers.store(bits, Ordering::Relaxed);
        }
        _ => {}
    }
    Ok(json!({}))
}

/// One key for `down`/`up`: its CDP names, and its modifier bit if it is one.
struct SingleKey {
    key: String,
    code: String,
    vk: u32,
    text: Option<String>,
    modifier: u8,
}

fn single_key(key: &str) -> Result<SingleKey, DataError> {
    let modifier = match key {
        "Alt" => Some(("AltLeft", 18, 1)),
        "Control" => Some(("ControlLeft", 17, 2)),
        "Meta" => Some(("MetaLeft", 91, 4)),
        "Shift" => Some(("ShiftLeft", 16, 8)),
        _ => None,
    };
    if let Some((code, vk, bit)) = modifier {
        return Ok(SingleKey {
            key: key.to_string(),
            code: code.to_string(),
            vk,
            text: None,
            modifier: bit,
        });
    }
    if let Some((name, code, vk)) = named_key(key) {
        let text = match name {
            "Enter" => Some("\r".to_string()),
            " " => Some(" ".to_string()),
            _ => None,
        };
        return Ok(SingleKey {
            key: name.to_string(),
            code: code.to_string(),
            vk,
            text,
            modifier: 0,
        });
    }
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let (code, vk, _) = char_to_key_code(ch);
        return Ok(SingleKey {
            key: key.to_string(),
            code,
            vk,
            text: Some(key.to_string()),
            modifier: 0,
        });
    }
    Err(DataError::bad_argument(format!(
        "unsupported key {key:?} for down/up; use one key, not a chord"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_checked_per_action() {
        assert_eq!(
            parse_act(
                "dblclick",
                &json!({"button": "right", "modifiers": ["Shift", "Alt"]})
            )
            .unwrap(),
            Act::Click(MouseClickOpts {
                button: "right",
                click_count: 2,
                modifiers: 9
            })
        );
        assert_eq!(parse_act("hover", &Value::Null).unwrap(), Act::Hover);
        for (action, args) in [
            ("click", json!({"modifiers": ["Hyper"]})),
            ("click", json!({"button": "back"})),
            ("fill", json!({})),
            ("press", json!({"key": "Control+Nope"})),
            ("selectOption", json!({"values": [{"label": "x"}]})),
            ("setInputFiles", json!({"files": [1]})),
            ("drag", json!({})),
        ] {
            assert_eq!(
                parse_act(action, &args).unwrap_err().code,
                "BAD_ARGUMENT",
                "{action} {args}"
            );
        }
        assert!(valid_key("Meta+Shift+z") && valid_key("Enter") && valid_key("+"));
        assert!(!valid_key("Hyper+a") && !valid_key("Bogus"));
    }

    #[test]
    fn only_main_frame_document_changes_count_as_navigated() {
        let main = Some("F1");
        assert!(main_frame_navigation(
            "Page.frameRequestedNavigation",
            &json!({"frameId": "F1", "disposition": "currentTab"}),
            main
        ));
        assert!(!main_frame_navigation(
            "Page.frameRequestedNavigation",
            &json!({"frameId": "F1", "disposition": "newTab"}),
            main
        ));
        assert!(!main_frame_navigation(
            "Page.frameStartedLoading",
            &json!({"frameId": "child"}),
            main
        ));
        assert!(!main_frame_navigation(
            "Page.frameStartedNavigating",
            &json!({"frameId": "F1", "navigationType": "sameDocument"}),
            main
        ));
        assert!(main_frame_navigation(
            "Page.frameNavigated",
            &json!({"frame": {"id": "F1"}}),
            main
        ));
        assert!(!main_frame_navigation(
            "Page.frameNavigated",
            &json!({"frame": {"id": "C", "parentId": "F1"}}),
            main
        ));
    }
}
