//! What one `obu data` process owns: the browser host, its tabs and the page
//! matcher. Lock order is `host` then `tabs`, never the reverse.

use std::sync::Arc;

use super::matcher::Matcher;
use super::proto::{DataError, Dispatched};
use super::tabs::{Tab, Tabs};
use crate::error::ObuError;
use crate::host::lifecycle::Host;

pub(super) struct Session {
    host: tokio::sync::Mutex<Host>,
    tabs: tokio::sync::Mutex<Tabs>,
    pub matcher: Matcher,
}

impl Session {
    /// Data mode always uses the WebSocket transport (`OBU_TRANSPORT=pipe`
    /// stays `obu mcp`'s).
    pub(super) fn new(host: &str, port: u16) -> Self {
        Self {
            host: tokio::sync::Mutex::new(Host::new(false, host, port)),
            tabs: tokio::sync::Mutex::new(Tabs::default()),
            matcher: Matcher::default(),
        }
    }

    /// Launch the browser on first use, or again after it died, idled out or
    /// the lane changed; then hold the tabs.
    pub(super) async fn tabs(&self) -> Result<tokio::sync::MutexGuard<'_, Tabs>, DataError> {
        let mut host = self.host.lock().await;
        let mut tabs = self.tabs.lock().await;
        let live = tabs.connection_live().await;
        match host.ensure(live).await {
            Ok(Some((page, _why))) => {
                tabs.clear();
                tabs.reset(page)
                    .await
                    .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
            }
            Ok(None) => {}
            Err(e) => return Err(launch_error(&e)),
        }
        host.touch();
        Ok(tabs)
    }

    /// The tab a request names, or the working tab.
    pub(super) async fn tab(&self, tab: Option<&str>) -> Result<Arc<Tab>, DataError> {
        self.tabs().await?.resolve(tab).await
    }

    /// The working tab when it is attached and connected; never launches.
    pub(super) async fn attached_tab(&self) -> Option<Arc<Tab>> {
        self.tabs.lock().await.attached_active()
    }

    /// The working tab, without launching anything (`hello`).
    pub(super) async fn active_tab(&self) -> Option<String> {
        self.tabs.lock().await.active().map(str::to_string)
    }

    /// A request finished: the idle timer starts over.
    pub(super) async fn touch(&self) {
        self.host.lock().await.touch();
    }

    /// Between requests: reap a browser that exited, snapshot logins, close
    /// the browser after the idle timeout. Skipped while a request runs.
    pub(super) async fn tick(&self) {
        let mut host = self.host.lock().await;
        let mut tabs = self.tabs.lock().await;
        let lead = tabs.lead().cloned();
        let guard = lead.as_ref().and_then(|t| t.page.try_lock().ok());
        let tick = host.tick(guard.as_deref()).await;
        drop(guard);
        if tick.exited || tick.idled {
            tabs.clear();
        }
    }

    /// stdin closed or a signal: persist logins, close a browser obu
    /// launched, leave an attached one running.
    pub(super) async fn shutdown(&self) {
        let mut host = self.host.lock().await;
        let mut tabs = self.tabs.lock().await;
        let lead = tabs.lead().cloned();
        let guard = lead.as_ref().and_then(|t| t.page.try_lock().ok());
        host.shutdown(guard.as_deref()).await;
        drop(guard);
        tabs.clear();
    }
}

/// A launch that failed. A refused WebSocket handshake (HTTP 403) is the
/// browser's remote-debugging consent declined; anything else means no
/// browser to drive.
fn launch_error(e: &ObuError) -> DataError {
    if let ObuError::Transport(message) = e
        && message.contains("403")
    {
        return DataError::new(
            "CONSENT_DECLINED",
            format!("the browser refused the debugging connection: {message}"),
        );
    }
    DataError::new(
        "BROWSER_CLOSED",
        format!("could not start or reach the browser: {e}"),
    )
    .with_detail(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_handshake_is_consent_declined() {
        let refused = ObuError::Transport("HTTP error: 403 Forbidden".into());
        assert_eq!(launch_error(&refused).code, "CONSENT_DECLINED");
        let other = ObuError::Other("no Chrome found".into());
        assert_eq!(launch_error(&other).code, "BROWSER_CLOSED");
    }
}
