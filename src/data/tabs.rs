//! The tabs one `obu data` session drives, and its working tab.
//!
//! Unlike `obu mcp`, which keeps one page and rebuilds it on `switch-tab`,
//! data mode keeps a [`Page`] per tab, attached lazily the first time a
//! request names the tab, so actions on two tabs never wait on each other.
//!
//! `active` is the session's working tab: the start tab at launch, left
//! alone by `tabs.open`, and moved to the first remaining listed tab when it
//! is closed or gone. It is obu's own record, never CDP's `attached` flag: a
//! host bridge reports `attached` only for the target one connection
//! attached to, and this session attaches several.

use std::collections::HashMap;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex};

use crate::cdp::{CdpClient, CdpSession, TargetInfo, list_page_targets};
use crate::error::{ObuError, Result};
use crate::page::{DialogInfo, DialogPolicy, Page};

use super::proto::{DataError, Dispatched};

/// One attached tab. `page` is locked only by what needs the whole page
/// (navigation, `obu.call`); matcher calls and input go through `cdp`.
pub(super) struct Tab {
    pub page: tokio::sync::Mutex<Page>,
    pub cdp: CdpSession,
    pub last_mouse: Arc<Mutex<Option<(f64, f64)>>>,
    pub dialogs: Arc<Mutex<Vec<DialogInfo>>>,
    pub policy: Arc<Mutex<Option<DialogPolicy>>>,
    /// Modifier bits held by `keyboard` `down` (Alt=1, Control=2, Meta=4,
    /// Shift=8), carried by later `down`/`up` events until released.
    pub modifiers: AtomicU8,
}

impl Tab {
    /// Data mode answers dialogs with `dismiss` until `dialog.policy` says
    /// otherwise, as Playwright does.
    fn new(page: Page) -> Arc<Self> {
        let policy = page.dialog_policy();
        *policy.lock().unwrap_or_else(|e| e.into_inner()) = Some(DialogPolicy {
            accept: false,
            prompt_text: None,
        });
        Arc::new(Self {
            cdp: page.cdp_ref().clone(),
            last_mouse: page.last_mouse(),
            dialogs: page.dialog_log(),
            policy,
            page: tokio::sync::Mutex::new(page),
            modifiers: AtomicU8::new(0),
        })
    }

    /// The tab's connection is gone (the tab closed, or the browser).
    pub(super) fn gone(&self) -> bool {
        self.cdp.is_closed()
    }

    /// The newest dialog handled since the last call, if any.
    pub(super) fn take_dialog(&self) -> Option<DialogInfo> {
        self.dialogs
            .lock()
            .map(|mut q| q.drain(..).next_back())
            .unwrap_or_default()
    }
}

#[derive(Default)]
pub(super) struct Tabs {
    base: String,
    pages: HashMap<String, Arc<Tab>>,
    active: Option<String>,
    /// The start tab of the current launch: a page to open new tabs from.
    lead: Option<Arc<Tab>>,
}

impl Tabs {
    /// A fresh launch: its start page becomes the only tab and the active one.
    pub(super) async fn reset(&mut self, page: Page) -> Result<()> {
        let id = target_id(page.cdp_ref()).await?;
        self.base = page.base().to_string();
        let tab = Tab::new(page);
        self.pages = HashMap::from([(id.clone(), tab.clone())]);
        self.active = Some(id);
        self.lead = Some(tab);
        Ok(())
    }

    /// Forget everything: the browser is gone (idle shutdown, exit).
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub(super) fn attached_active(&self) -> Option<Arc<Tab>> {
        self.active
            .as_ref()
            .and_then(|id| self.pages.get(id))
            .filter(|t| !t.gone())
            .cloned()
    }

    pub(super) fn lead(&self) -> Option<&Arc<Tab>> {
        self.lead.as_ref()
    }

    /// Whether the browser is still there: any attached tab connected, or
    /// its debug endpoint answering (every tab may have been closed).
    pub(super) async fn connection_live(&self) -> bool {
        if self.lead.is_none() {
            return false;
        }
        if self.pages.values().any(|t| !t.gone()) {
            return true;
        }
        list_page_targets(&self.base).await.is_ok()
    }

    /// The page targets this session may list and drive. On the user's own
    /// browser only the tabs obu opened there (and the working tab); on an
    /// owned browser, or behind a host bridge that already lists only this
    /// session's tabs, every page target.
    pub(super) async fn listed(&self) -> Result<Vec<TargetInfo>> {
        let all = list_page_targets(&self.base).await?;
        if !users_browser() {
            return Ok(all);
        }
        let own = crate::page::agent_tab::own_tabs(&self.base);
        Ok(all
            .into_iter()
            .filter(|t| self.active.as_deref() == Some(t.id.as_str()) || own.contains(&t.id))
            .collect())
    }

    /// Keep the working tab on a live listed tab, and drop attached tabs
    /// that are gone.
    pub(super) fn refresh(&mut self, listed: &[TargetInfo]) {
        let alive = |id: &str| listed.iter().any(|t| t.id == id);
        self.pages.retain(|id, tab| alive(id) && !tab.gone());
        if !self.active.as_deref().is_some_and(alive) {
            self.active = listed.first().map(|t| t.id.clone());
        }
    }

    /// The tab a request names, or the working tab, attached on first use.
    pub(super) async fn resolve(
        &mut self,
        tab: Option<&str>,
    ) -> std::result::Result<Arc<Tab>, DataError> {
        let wanted = tab.map(str::to_string).or_else(|| self.active.clone());
        if let Some(id) = &wanted
            && let Some(t) = self.pages.get(id)
            && !t.gone()
        {
            return Ok(t.clone());
        }
        let listed = self
            .listed()
            .await
            .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
        self.refresh(&listed);
        let id = match tab {
            Some(id) => id.to_string(),
            None => self.active.clone().ok_or_else(|| {
                DataError::new("TAB_NOT_FOUND", "no tab is open; open one with tabs.open")
            })?,
        };
        self.attach(&id, &listed).await
    }

    async fn attach(
        &mut self,
        id: &str,
        listed: &[TargetInfo],
    ) -> std::result::Result<Arc<Tab>, DataError> {
        if let Some(t) = self.pages.get(id)
            && !t.gone()
        {
            return Ok(t.clone());
        }
        let target = listed
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| DataError::tab_not_found(id))?;
        let page = async {
            let client = CdpClient::connect(target.ws_url()?).await?;
            Page::attach(CdpSession::root(client), &self.base, None).await
        }
        .await
        .map_err(|e| DataError::from_obu(&e, Dispatched::No))?;
        let tab = Tab::new(page);
        self.pages.insert(id.to_string(), tab.clone());
        Ok(tab)
    }

    /// A tab is closed: forget it, and move the working tab off it. The lead
    /// (new tabs open from it, logins are saved through it) moves to the
    /// working tab; with no tab left there is none, as after the browser went.
    pub(super) async fn forget(&mut self, id: &str, listed: &[TargetInfo]) {
        let closed = self.pages.remove(id);
        let rest: Vec<TargetInfo> = listed.iter().filter(|t| t.id != id).cloned().collect();
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        self.refresh(&rest);
        let lead_closed = match (&self.lead, &closed) {
            (Some(lead), Some(closed)) => Arc::ptr_eq(lead, closed),
            _ => false,
        };
        if lead_closed {
            self.lead = match self.active.clone() {
                Some(active) => self.attach(&active, &rest).await.ok(),
                None => None,
            };
        }
    }

    /// A live connection to send a browser-wide command (`Target.*`) on.
    pub(super) fn any_live(&self) -> Option<CdpSession> {
        self.pages
            .values()
            .find(|t| !t.gone())
            .map(|t| t.cdp.clone())
    }
}

/// The user's own browser: attached to, not launched, and reached on its own
/// debug port rather than through a host bridge's secret path.
fn users_browser() -> bool {
    crate::browser::attached_browser()
        && crate::cdp::parse_endpoint_path(std::env::var("OBU_ENDPOINT_PATH").ok().as_deref())
            .unwrap_or_default()
            .is_empty()
}

/// A page session's own target id.
async fn target_id(cdp: &CdpSession) -> Result<String> {
    let info = cdp.send("Target.getTargetInfo", None).await?;
    info.pointer("/targetInfo/targetId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ObuError::Other("Target.getTargetInfo returned no targetId".into()))
}
