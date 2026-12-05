//! `obu data`: a second stdio server, for a host application that drives the
//! browser with a locator engine of its own (Onicode's code mode).
//!
//! `obu mcp` answers an agent with prose verdicts and five tools. `obu data`
//! answers a program: newline-delimited JSON-RPC 2.0 (protocol 1), one method
//! per primitive (`observe`, `perform`, `read`, `navigate`, `tabs.*`, …), and
//! JSON results the host decodes. The host's page matcher (one JavaScript
//! expression, loaded with `matcher.load`) runs in each tab's reader world;
//! obu resolves its element handles, checks actionability in the page, and
//! dispatches trusted input from here — never a JavaScript click.
//!
//! Requests run concurrently, one task each, so a long `observe` on a tab
//! never holds up an action on it. `$/cancelRequest {id}` ends a wait early.
//! The browser launches lazily on the first request that needs one and shuts
//! down when stdin closes (only a browser obu launched).
//!
//! Module map: `proto` (framing limits, the error shape), `serve` (the loop),
//! `session` (the browser host, tabs and matcher a request reaches), `tabs`
//! (the pages the session drives and its working tab), `matcher` (the page
//! matcher in each reader world), `observe`, `perform` (actions, reads and
//! keys), `page_ops` (navigation, screenshots, dialog policy), `obu_call`
//! (the `see`/`state`/`vision`/`eval` tools a host may still reach).

mod matcher;
mod observe;
mod obu_call;
mod page_ops;
mod perform;
mod proto;
mod serve;
mod session;
mod tabs;

pub use serve::run;

/// The wire protocol `hello` answers with; a host refuses any other.
pub const PROTOCOL: u64 = 1;
