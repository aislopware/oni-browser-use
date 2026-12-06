//! MCP transport boot: the `run`/`run_pipe` entry points. The browser's
//! lifecycle (lazy launch, idle shutdown, relaunch) is `crate::host::lifecycle`,
//! shared with `obu data`.

use crate::error::Result;

use super::serve::serve;

/// Run the MCP server over stdio (WS transport). Blocks until stdin closes.
/// Chrome is NOT launched here — it starts lazily on the first tool call.
pub async fn run(host: &str, port: u16) -> Result<()> {
    serve(false, host, port).await
}

/// Serve MCP over a zero-port CDP pipe connection (S1).
/// Chrome is NOT launched here — it starts lazily on the first tool call.
/// Unix-only: Windows uses WS transport.
#[cfg(unix)]
pub async fn run_pipe() -> Result<()> {
    serve(true, "", 0).await
}
