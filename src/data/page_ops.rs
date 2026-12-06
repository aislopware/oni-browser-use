//! Page-level requests: navigation, screenshots, the dialog policy, and the
//! session's tabs.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::proto::{DataError, Dispatched, opt_string_param, string_param};
use super::serve::unless_cancelled;
use super::session::Session;
use crate::cdp::CdpSession;
use crate::page::{DialogPolicy, Page, WaitUntil};

/// How long a history move or reload waits for the new document.
const LOAD_WAIT: Duration = Duration::from_secs(10);

/// A cancel stops it while it waits for the tab (nothing sent) or for the
/// new document (the navigation may have started).
pub(super) async fn navigate(
    session: &Session,
    params: &Value,
    mut cancel: watch::Receiver<bool>,
) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let kind = string_param(params, "kind")?;
    let url = opt_string_param(params, "url")?;
    let until = match opt_string_param(params, "waitUntil")? {
        None => None,
        Some(name) => Some(WaitUntil::parse(name).ok_or_else(|| {
            DataError::bad_argument(format!(
                "unsupported waitUntil {name:?}; use load, domcontentloaded or commit"
            ))
        })?),
    };
    let goto = match (kind, url) {
        ("goto", Some(url)) => {
            crate::page::validate_nav_url(url)
                .map_err(|e| DataError::bad_argument(e.to_string()))?;
            Some(url)
        }
        ("goto", None) => return Err(DataError::bad_argument("`goto` needs `url`")),
        ("reload" | "back" | "forward", _) => None,
        (other, _) => {
            return Err(DataError::bad_argument(format!(
                "unsupported kind {other:?}; use goto, reload, back or forward"
            )));
        }
    };
    let tab = session.tab(tab).await?;
    let mut page = unless_cancelled(&mut cancel, Dispatched::No, async {
        Ok(tab.page.lock().await)
    })
    .await?;
    let _ = tab.take_dialog();
    let _ = page.drain_ambient();
    let moved = unless_cancelled(&mut cancel, Dispatched::Unknown, async {
        Ok(match (kind, goto) {
            // `goto` always loads, the current URL included (Playwright's
            // `page.goto` does), so it is never answered from the old document.
            (_, Some(url)) => page.navigate_forced(url, until).await.map(|_| ()),
            ("reload", _) => reload(&mut page, until).await,
            (_, None) => history(&mut page, if kind == "back" { -1 } else { 1 }, until).await,
        })
    })
    .await?;
    let dialog = tab.take_dialog();
    if let Err(e) = moved {
        let mut out = DataError::from_obu(&e, Dispatched::Unknown);
        if out.code == "DRIVER_ERROR" {
            out.code = "NAVIGATION_FAILED".into();
        }
        return Err(out);
    }
    let mut out = json!({ "url": page.model().url(), "title": page.model().title() });
    if let Some(doc) = page.doc_response() {
        if doc.status == 429 {
            let mut e = DataError::new(
                "NAVIGATION_FAILED",
                format!(
                    "{} answered HTTP 429 (Too Many Requests)",
                    page.model().url()
                ),
            )
            .dispatched(Dispatched::Unknown);
            e.status = Some(429);
            e.retry_after_ms = doc.retry_after.as_deref().and_then(retry_after_ms);
            return Err(e);
        }
        out["status"] = json!(doc.status);
    }
    if let Some(blocked) = page
        .drain_ambient()
        .iter()
        .find_map(|a| a.strip_prefix("blocked: ").map(str::to_string))
    {
        out["blocked"] = json!(blocked);
    }
    if let Some(dialog) = dialog {
        out["dialog"] = json!({ "type": dialog.kind, "message": dialog.message });
    }
    Ok(out)
}

/// A real reload (`Page.reload`): re-navigating to the URL would only move
/// within the document when it has a fragment. Without `until`, it waits
/// for DOMContentLoaded.
async fn reload(page: &mut Page, until: Option<WaitUntil>) -> crate::error::Result<()> {
    page.clear_doc_response();
    let committed = main_frame_committed(page.cdp_ref());
    page.cdp_ref().send("Page.reload", None).await?;
    let _ = committed.await;
    landed(page, until).await
}

/// Back or forward one history entry. At either end it stays put, as
/// Playwright's `goBack`/`goForward` do (they answer `null`).
async fn history(page: &mut Page, step: i64, until: Option<WaitUntil>) -> crate::error::Result<()> {
    let cdp = page.cdp_ref().clone();
    let entries = cdp.send("Page.getNavigationHistory", None).await?;
    let current = entries
        .get("currentIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let Some(entry) = entries
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|list| list.get(usize::try_from(current + step).ok()?))
        .and_then(|e| e.get("id"))
        .cloned()
    else {
        return Ok(());
    };
    page.clear_doc_response();
    let committed = main_frame_committed(&cdp);
    cdp.send(
        "Page.navigateToHistoryEntry",
        Some(json!({ "entryId": entry })),
    )
    .await?;
    let _ = committed.await;
    landed(page, until).await
}

/// After a reload or history move commits: wait for `until`, then recapture.
async fn landed(page: &mut Page, until: Option<WaitUntil>) -> crate::error::Result<()> {
    let until = until.unwrap_or(WaitUntil::DomContentLoaded);
    crate::page::wait_until(page.cdp_ref(), until, LOAD_WAIT).await?;
    page.recapture().await.map(|_| ())
}

/// Resolves when the main frame commits a new document or moves within
/// its own (subscribed now, awaited after the command is sent).
fn main_frame_committed(cdp: &CdpSession) -> impl std::future::Future<Output = bool> + use<> {
    let mut events = cdp.subscribe();
    async move {
        tokio::time::timeout(LOAD_WAIT, async {
            loop {
                match events.recv().await {
                    Ok(e) if e.method == "Page.navigatedWithinDocument" => return true,
                    Ok(e)
                        if e.method == "Page.frameNavigated"
                            && e.params.pointer("/frame/parentId").is_none() =>
                    {
                        return true;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false)
    }
}

/// `Retry-After` as milliseconds: delta seconds, or an HTTP date from now.
fn retry_after_ms(value: &str) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return (seconds.is_finite() && seconds >= 0.0).then_some((seconds * 1000.0) as u64);
    }
    let at = httpdate_secs(value)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(at.saturating_sub(now) * 1000)
}

/// An IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) as Unix seconds.
fn httpdate_secs(value: &str) -> Option<u64> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| m == month)? as i64
        + 1;
    let (day, year): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let hms: Vec<i64> = time.split(':').filter_map(|p| p.parse().ok()).collect();
    let [h, m, s] = hms.as_slice() else {
        return None;
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + m * 60 + s).ok()
}

pub(super) async fn dialog_policy(session: &Session, params: &Value) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let accept = match string_param(params, "mode")? {
        "accept" => true,
        "dismiss" => false,
        other => {
            return Err(DataError::bad_argument(format!(
                "unsupported mode {other:?}; use accept or dismiss"
            )));
        }
    };
    let prompt_text = opt_string_param(params, "promptText")?.map(str::to_string);
    let tab = session.tab(tab).await?;
    *tab.policy.lock().unwrap_or_else(|e| e.into_inner()) = Some(DialogPolicy {
        accept,
        prompt_text,
    });
    Ok(json!({}))
}

pub(super) async fn screenshot(session: &Session, params: &Value) -> Result<Value, DataError> {
    let tab = opt_string_param(params, "tab")?;
    let h = opt_string_param(params, "h")?;
    let full = params
        .get("fullPage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = std::path::PathBuf::from(string_param(params, "path")?);
    if !path.is_absolute() {
        return Err(DataError::bad_argument("`path` must be absolute"));
    }
    let (format, mime) = match string_param(params, "format")? {
        "png" => ("png", "image/png"),
        "jpeg" => ("jpeg", "image/jpeg"),
        other => {
            return Err(DataError::bad_argument(format!(
                "unsupported format {other:?}; use png or jpeg"
            )));
        }
    };
    let quality = match params.get("quality") {
        None | Some(Value::Null) => None,
        Some(q) => Some(
            q.as_u64()
                .filter(|q| *q <= 100 && format == "jpeg")
                .ok_or_else(|| DataError::bad_argument("`quality` is 0-100, for jpeg only"))?,
        ),
    };
    let max_dimension = match params.get("maxDimension") {
        None | Some(Value::Null) => None,
        Some(m) => Some(
            m.as_f64()
                .filter(|m| m.is_finite() && *m >= 1.0)
                .ok_or_else(|| DataError::bad_argument("`maxDimension` must be a number >= 1"))?,
        ),
    };
    if h.is_some() && full {
        return Err(DataError::bad_argument(
            "`h` and `fullPage` exclude each other",
        ));
    }
    let tab = session.tab(tab).await?;
    let element = match h {
        Some(h) => Some(element_box(session, &tab, h).await?),
        None => None,
    };
    let page = tab.page.lock().await;
    let _ = page.activate_if_needed().await;
    let cdp = page.cdp_ref();
    let fail = |e: crate::error::ObuError| DataError::from_obu(&e, Dispatched::No);
    let view = cdp
        .send(
            "Runtime.evaluate",
            Some(json!({
                "expression": "[scrollX, scrollY, innerWidth, innerHeight, devicePixelRatio]",
                "returnByValue": true,
            })),
        )
        .await
        .map_err(fail)?;
    let v: Vec<f64> = view
        .pointer("/result/value")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|n| n.as_f64().unwrap_or(0.0)).collect())
        .unwrap_or_default();
    let [sx, sy, vw, vh, ratio] = v.as_slice() else {
        return Err(DataError::new(
            "DRIVER_ERROR",
            "could not read the viewport",
        ));
    };
    let ratio = if *ratio > 0.0 { *ratio } else { 1.0 };
    let (clip, beyond) = if let Some([x, y, w, hgt]) = element {
        ((sx + x, sy + y, w, hgt), true)
    } else if full {
        let metrics = cdp
            .send("Page.getLayoutMetrics", None)
            .await
            .map_err(fail)?;
        let w = metrics
            .pointer("/cssContentSize/width")
            .and_then(Value::as_f64);
        let hgt = metrics
            .pointer("/cssContentSize/height")
            .and_then(Value::as_f64);
        match (w, hgt) {
            (Some(w), Some(hgt)) => ((0.0, 0.0, w, hgt), true),
            _ => ((*sx, *sy, *vw, *vh), false),
        }
    } else {
        ((*sx, *sy, *vw, *vh), false)
    };
    if clip.2 < 1.0 || clip.3 < 1.0 {
        return Err(DataError::new(
            "OUTSIDE_VIEWPORT",
            "the target has an empty box",
        ));
    }
    let scale = max_dimension
        .map(|max| (max / (clip.2.max(clip.3) * ratio)).min(1.0))
        .unwrap_or(1.0);
    let mut capture = json!({
        "format": format,
        "captureBeyondViewport": beyond,
        "clip": { "x": clip.0, "y": clip.1, "width": clip.2, "height": clip.3, "scale": scale },
    });
    if let Some(q) = quality {
        capture["quality"] = json!(q);
    }
    let shot = cdp
        .send("Page.captureScreenshot", Some(capture))
        .await
        .map_err(fail)?;
    drop(page);
    let bytes = shot
        .get("data")
        .and_then(Value::as_str)
        .and_then(crate::cli::base64_decode)
        .filter(|b| !b.is_empty())
        .ok_or_else(|| DataError::new("DRIVER_ERROR", "the screenshot came back empty"))?;
    let (width, height) = image_size(&bytes)
        .ok_or_else(|| DataError::new("DRIVER_ERROR", "the screenshot is not a PNG or JPEG"))?;
    write_file(&path, &bytes).map_err(|e| {
        DataError::new(
            "DRIVER_ERROR",
            format!("screenshot not saved to {}: {e}", path.display()),
        )
    })?;
    Ok(json!({
        "path": path.display().to_string(),
        "width": width,
        "height": height,
        "bytes": bytes.len(),
        "mimeType": mime,
    }))
}

/// The element's box in the viewport, from the page.
async fn element_box(
    session: &Session,
    tab: &super::tabs::Tab,
    h: &str,
) -> Result<[f64; 4], DataError> {
    let reply = session
        .matcher
        .call(
            &tab.cdp,
            "read",
            &json!({ "h": h, "what": "boundingBox" }),
            true,
            Duration::from_secs(15),
        )
        .await;
    let value = match reply {
        Ok(r) => super::proto::page_result(r.get("value").cloned().unwrap_or(Value::Null))?,
        Err(super::matcher::CallError::Gone) => {
            return Err(DataError::new(
                "NODE_STALE",
                "the element's document is gone",
            ));
        }
        Err(super::matcher::CallError::Data(e)) => return Err(e),
    };
    let b = value.get("value").cloned().unwrap_or(Value::Null);
    let n = |k: &str| b.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    Ok([n("x"), n("y"), n("width"), n("height")])
}

/// Written beside the target and renamed over it, so a failed write never
/// leaves half an image at `path`.
fn write_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = path.with_extension(format!("part-{}", std::process::id()));
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// Pixel size from a PNG `IHDR` or a JPEG start-of-frame marker.
fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        let be = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]));
        return Some((be(16), be(20)));
    }
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2;
    while at + 9 < bytes.len() {
        if bytes[at] != 0xFF {
            return None;
        }
        let marker = bytes[at + 1];
        let len = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        let start_of_frame =
            (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if start_of_frame {
            let h = u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]);
            let w = u16::from_be_bytes([bytes[at + 7], bytes[at + 8]]);
            return Some((u32::from(w), u32::from(h)));
        }
        at += 2 + len;
    }
    None
}

pub(super) async fn tabs_list(session: &Session) -> Result<Value, DataError> {
    let mut tabs = session.tabs().await?;
    let listed = tabs
        .listed()
        .await
        .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
    tabs.refresh(&listed);
    let active = tabs.active().map(str::to_string);
    let list: Vec<Value> = listed
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "url": t.url,
                "title": t.title,
                "active": active.as_deref() == Some(t.id.as_str()),
            })
        })
        .collect();
    Ok(json!({ "tabs": list }))
}

/// A new tab, opened blank and then navigated through its own page (so it
/// gets the same setup as any tab). The working tab stays where it was.
pub(super) async fn tabs_open(session: &Session, params: &Value) -> Result<Value, DataError> {
    let url = opt_string_param(params, "url")?
        .map(str::trim)
        .filter(|u| !u.is_empty() && !u.eq_ignore_ascii_case("about:blank"));
    if let Some(url) = url {
        crate::page::validate_nav_url(url).map_err(|e| DataError::bad_argument(e.to_string()))?;
    }
    let id = {
        let tabs = session.tabs().await?;
        let lead = tabs.lead().cloned().ok_or_else(|| {
            DataError::new(
                "BROWSER_CLOSED",
                "the browser has no page to open a tab from",
            )
        })?;
        drop(tabs);
        let page = lead.page.lock().await;
        page.open_tab_target("about:blank")
            .await
            .map_err(|e| DataError::from_obu(&e, Dispatched::No))?
    };
    if let Some(url) = url {
        let tab = session.tab(Some(&id)).await?;
        let mut page = tab.page.lock().await;
        page.navigate_forced(url, None).await.map_err(|e| {
            DataError::from_obu(&e, Dispatched::Unknown)
                .with_detail(format!("tab {id} is open; its navigation failed"))
        })?;
    }
    Ok(json!({ "id": id }))
}

pub(super) async fn tabs_close(session: &Session, params: &Value) -> Result<Value, DataError> {
    let id = string_param(params, "id")?;
    let mut tabs = session.tabs().await?;
    let listed = tabs
        .listed()
        .await
        .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
    let Some(target) = listed.iter().find(|t| t.id == id) else {
        return Err(DataError::tab_not_found(id));
    };
    let conn = match tabs.any_live() {
        Some(conn) => conn,
        None => {
            let ws = target
                .ws_url()
                .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
            let client = crate::cdp::CdpClient::connect(ws)
                .await
                .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
            CdpSession::root(client)
        }
    };
    conn.send("Target.closeTarget", Some(json!({ "targetId": id })))
        .await
        .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
    tabs.forget(id, &listed).await;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        assert_eq!(retry_after_ms("120"), Some(120_000));
        assert_eq!(retry_after_ms("1.5"), Some(1_500));
        assert_eq!(retry_after_ms("soon"), None);
        assert_eq!(
            httpdate_secs("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(retry_after_ms("Sun, 06 Nov 1994 08:49:37 GMT"), Some(0));
    }

    #[test]
    fn image_size_reads_png_and_jpeg_headers() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((640, 480)));
        // SOI, an APP0 segment of length 4, then SOF0 with 300x200.
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00,
            0xC8, 0x01, 0x2C, 0x03,
        ];
        assert_eq!(image_size(&jpeg), Some((300, 200)));
        assert_eq!(image_size(b"GIF89a"), None);
    }
}
