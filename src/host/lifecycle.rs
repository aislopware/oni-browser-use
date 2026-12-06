//! The browser's lifecycle for both stdio servers (`obu mcp`, `obu data`):
//! lazy launch on the first call, relaunch after a dead Chrome or a changed
//! lane, idle shutdown, the periodic login snapshot and the final teardown.
//! Moved out of `mcp/server/{boot,serve}.rs`; the MCP loop keeps only the
//! notes it writes about these events.

#[cfg(unix)]
use serde_json::json;

use crate::cdp::{CdpClient, CdpSession};
use crate::error::{ObuError, Result};
use crate::page::Page;

/// Why [`Host::ensure`] (re)launched the browser. The MCP loop words its
/// note from it; `obu data` reports none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launch {
    /// The first call of the session.
    First,
    /// The idle timer had closed the browser.
    AfterIdle,
    /// The owned browser died.
    Crashed,
    /// The lane or the launch settings changed under an owned browser,
    /// which was closed. `lane_switched` says whether the lane itself did.
    Drifted { lane_switched: bool },
    /// The same, under a browser obu only attached to: it was left running.
    Detached,
}

/// The browser one stdio server drives, and when it last did anything.
pub(crate) struct Host {
    use_pipe: bool,
    host: String,
    port: u16,
    browser: Option<crate::browser::Browser>,
    /// Fingerprint of the launch inputs the live browser started with.
    launched: u64,
    /// Set only when the idle timer actually closed Chrome.
    idle_closed: bool,
    last_activity: std::time::Instant,
    last_snapshot: std::time::Instant,
    idle_secs: u64,
}

/// What one idle tick did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tick {
    /// The owned browser exited on its own and was cleaned up.
    pub exited: bool,
    /// The idle timer closed the browser.
    pub idled: bool,
}

const SNAPSHOT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

impl Host {
    pub(crate) fn new(use_pipe: bool, host: &str, port: u16) -> Self {
        Self {
            use_pipe,
            host: host.to_string(),
            port,
            browser: None,
            launched: 0,
            idle_closed: false,
            last_activity: std::time::Instant::now(),
            last_snapshot: std::time::Instant::now(),
            idle_secs: idle_timeout_secs(),
        }
    }

    /// Make sure a browser is up for a call. `page_live` says whether the
    /// caller's page is still connected. Returns the new page and why it was
    /// launched, or `None` when the live session stays. The drift check
    /// re-reads the lane and config on every call: `rb on|off` must take
    /// effect on a long-lived session, not when its browser happens to die.
    pub(crate) async fn ensure(&mut self, page_live: bool) -> Result<Option<(Page, Launch)>> {
        let lane_switched = crate::realbrowser::refresh_lane();
        let session_live = self.browser.is_some() || page_live;
        let drifted = crate::realbrowser::session_drifted(
            session_live,
            lane_switched,
            crate::realbrowser::launch_fingerprint(),
            self.launched,
        );
        if !drifted && page_live {
            return Ok(None);
        }
        let why = if self.browser.is_some() {
            if drifted {
                eprintln!("[obu] lane/settings changed — relaunching Chrome");
            } else {
                eprintln!("[obu] browser connection lost, relaunching...");
            }
            if let Some(b) = self.browser.take() {
                shutdown_browser(b).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if drifted {
                Launch::Drifted { lane_switched }
            } else {
                Launch::Crashed
            }
        } else if drifted {
            // Attach session (never owned): the user's browser is not ours
            // to close; the launch below opens what the lane now calls for.
            eprintln!("[obu] lane/settings changed — detaching from the attached browser");
            Launch::Detached
        } else if std::mem::take(&mut self.idle_closed) {
            Launch::AfterIdle
        } else {
            eprintln!("[obu] launching Chrome (first tool call)...");
            Launch::First
        };
        let page = self.launch().await?;
        Ok(Some((page, why)))
    }

    async fn launch(&mut self) -> Result<Page> {
        let (page, browser) = launch_browser(self.use_pipe, &self.host, self.port).await?;
        self.browser = browser;
        self.launched = crate::realbrowser::launch_fingerprint();
        Ok(page)
    }

    /// A call finished: the idle timer starts over.
    pub(crate) fn touch(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    /// The periodic housekeeping between calls: reap an owned browser that
    /// exited on its own (no `<defunct>` child, `sess-<pid>` cleaned up at
    /// once), snapshot live logins every minute, and close the browser after
    /// `OBU_IDLE_TIMEOUT` of no calls. `page` is the session's page, if any,
    /// for the login snapshot.
    pub(crate) async fn tick(&mut self, page: Option<&Page>) -> Tick {
        let mut tick = Tick::default();
        if self.browser.as_mut().is_some_and(|b| b.has_exited()) {
            eprintln!("[obu] owned browser exited externally — cleaning up session");
            if let Some(b) = self.browser.take() {
                shutdown_browser(b).await;
            }
            tick.exited = true;
            return tick;
        }
        // The authoritative live cookie store (CDP), never a hot copy of the
        // on-disk profile: copying a live profile tears its SQLite.
        if self.browser.is_some() && self.last_snapshot.elapsed() >= SNAPSHOT_INTERVAL {
            if let Some(p) = page
                && !p.cdp_ref().is_closed()
            {
                snapshot_logins(p).await;
            }
            self.last_snapshot = std::time::Instant::now();
        }
        if self.idle_secs > 0
            && self.browser.is_some()
            && self.last_activity.elapsed().as_secs() > self.idle_secs
            && crate::realbrowser::should_idle_shutdown()
        {
            eprintln!(
                "[obu] idle timeout ({}s), shutting down Chrome to save memory",
                self.idle_secs
            );
            if let Some(b) = self.browser.take() {
                if let Some(p) = page {
                    snapshot_logins(p).await;
                }
                shutdown_browser(b).await;
            }
            self.idle_closed = true;
            tick.idled = true;
        }
        tick
    }

    /// The final teardown: persist live logins, then close an owned browser
    /// gracefully (flushes the session profile). A browser obu only attached
    /// to is left running.
    pub(crate) async fn shutdown(&mut self, page: Option<&Page>) {
        if let Some(b) = self.browser.take() {
            if let Some(p) = page {
                snapshot_logins(p).await;
            }
            shutdown_browser(b).await;
        }
    }
}

/// Never on the real lane: that cookie store is not ours.
async fn snapshot_logins(page: &Page) {
    if crate::realbrowser::real_lane() {
        return;
    }
    if let Err(e) = crate::logins::snapshot(page.cdp_ref()).await {
        eprintln!("[obu] login snapshot failed: {e}");
    }
}

/// Attach to the first page target over the browser-level pipe connection.
/// Creates a fresh tab when none exists (restored-session edge cases).
/// Unix-only: called by run_pipe which is also Unix-only.
#[cfg(unix)]
async fn attach_pipe(client: &CdpClient) -> Result<CdpSession> {
    let targets = client.send("Target.getTargets", None).await?;
    let empty = Vec::new();
    let infos = targets
        .get("targetInfos")
        .and_then(|t| t.as_array())
        .unwrap_or(&empty);
    let page_target = infos
        .iter()
        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .and_then(|t| t.get("targetId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let target_id = match page_target {
        Some(id) => id,
        None => {
            let mut params = json!({ "url": "about:blank" });
            if crate::page::no_activate_enabled() {
                params["background"] = json!(true);
            }
            let res = client.send("Target.createTarget", Some(params)).await?;
            res.get("targetId")
                .and_then(|v| v.as_str())
                .ok_or(ObuError::NoTarget)?
                .to_string()
        }
    };

    let res = client
        .send(
            "Target.attachToTarget",
            Some(json!({ "targetId": target_id, "flatten": true })),
        )
        .await?;
    let session_id = res
        .get("sessionId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ObuError::Other("Target.attachToTarget returned no sessionId".into()))?;
    Ok(CdpSession::child(client.clone(), session_id))
}

/// Idle timeout: Chrome is shut down after this many seconds of no tool
/// calls, freeing RAM. 0 disables. Default: 600 (10 minutes).
/// Configurable via `OBU_IDLE_TIMEOUT` env var (seconds).
pub(crate) fn idle_timeout_secs() -> u64 {
    std::env::var("OBU_IDLE_TIMEOUT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600)
}

/// Launch Chrome and create a fresh `Page`. Used for three purposes:
/// 1. Lazy init: first tool call in the MCP session.
/// 2. Self-healing: Chrome crashed, relaunch before retrying.
/// 3. Post-idle: Chrome was shut down after inactivity, relaunch on demand.
///
/// The caller is responsible for dropping the old `Browser` (if any)
/// before calling this, to kill the old Chrome process.
pub(crate) async fn launch_browser(
    use_pipe: bool,
    host: &str,
    port: u16,
) -> Result<(Page, Option<crate::browser::Browser>)> {
    // Re-read the lane at every launch: `rb on|off` (or a hand-edited
    // config) takes effect on the next launch, even inside a long-lived
    // MCP session.
    crate::realbrowser::init_lane();
    // Real-browser lane (S18): never the pipe transport (it flips
    // navigator.webdriver) and never the isolated agent browser — this lane
    // launches or attaches the user's own browser (see `launch_lane`).
    if crate::realbrowser::real_lane() && port == 0 {
        let (browser, base) = crate::browser::launch_lane().await?;
        let result = async {
            // No owned browser = attached to the user's: work in the agent's
            // own tab, never the first one (the tab they are looking at).
            let target = crate::page::session_target(&base, browser.is_none()).await?;
            let client = CdpClient::connect(target.ws_url()?).await?;
            let page = Page::attach(CdpSession::root(client), &base, None).await?;
            Ok(page)
        }
        .await;
        return match result {
            Ok(page) => Ok((page, browser)),
            Err(e) => {
                if let Some(b) = browser {
                    b.shutdown_gracefully().await;
                }
                Err(e)
            }
        };
    }
    if use_pipe {
        #[cfg(unix)]
        {
            let (browser, client) = crate::browser::Browser::launch_pipe().await?;
            crate::browser::set_attached_browser(false);
            let result = async {
                let session = attach_pipe(&client).await?;
                let page = Page::attach(session, "pipe", Some(client)).await?;
                crate::logins::restore(page.cdp_ref()).await?;
                Ok(page)
            }
            .await;
            match result {
                Ok(page) => {
                    return Ok((page, Some(browser)));
                }
                Err(e) => {
                    browser.shutdown_gracefully().await;
                    return Err(e);
                }
            }
        }
        #[cfg(not(unix))]
        {
            return Err(ObuError::Other("pipe transport is Unix-only".into()));
        }
    }

    // WS transport.
    if port == 0 {
        // Auto-launch: pick a free port.
        let browser = crate::browser::Browser::launch(0).await?;
        let base = browser.base();
        let result = async {
            let target = crate::page::session_target(&base, false).await?;
            let client = CdpClient::connect(target.ws_url()?).await?;
            let page = Page::attach(CdpSession::root(client), &base, None).await?;
            crate::logins::restore(page.cdp_ref()).await?;
            Ok(page)
        }
        .await;
        match result {
            Ok(page) => Ok((page, Some(browser))),
            Err(e) => {
                // Clean up the browser we just launched.
                browser.shutdown_gracefully().await;
                Err(e)
            }
        }
    } else {
        // Connect to an existing Chrome on the given port.
        let base = crate::cdp::endpoint_base(host, port);
        // Caller-owned and already running: the agent's own tab, never the
        // first one (the tab the user is looking at).
        let target = crate::page::session_target(&base, true).await?;
        let client = CdpClient::connect(target.ws_url()?).await?;
        let page = Page::attach(CdpSession::root(client), &base, None).await?;
        // External Chrome is caller-owned: never inject our login sidecar.
        Ok((page, None))
    }
}

/// Close owned Chrome through CDP, then offload bounded process/profile cleanup.
pub(crate) async fn shutdown_browser(b: crate::browser::Browser) {
    b.shutdown_gracefully().await;
}

/// Warm the profile on first run: navigate to a few top sites to seed
/// cache, cookies, HSTS, and browsing history. Only runs once (when
/// `~/.obu/.warmed` doesn't exist). Best-effort: failed navigations are
/// skipped, never fatal. Total time: ~4-6s.
pub(crate) async fn warm_profile(page: &mut Page) {
    let sites = [
        "https://www.google.com",
        "https://github.com",
        "https://www.wikipedia.org",
    ];
    let mut ok = 0;
    for url in &sites {
        // Navigate with a short timeout — if a site is unreachable,
        // skip it. Don't let warming block the agent's first action.
        match tokio::time::timeout(std::time::Duration::from_secs(4), page.navigate(url)).await {
            Ok(Ok(_)) => {
                ok += 1;
                // Brief pause to let cookies/cache settle.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            _ => continue, // timeout or error — skip this site
        }
    }
    if ok > 0 {
        eprintln!("[obu] profile warmed ({ok}/{} sites visited)", sites.len());
    } else {
        eprintln!("[obu] WARNING: profile warming failed (all sites unreachable)");
        crate::session_profile::SessionProfile::release_warming();
    }
}
