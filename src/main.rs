//! Obu binary entry point.
//!
//! Process-level wiring only: logging, the exit-code contract, global flag
//! parsing, and dispatch. The command surfaces live in the library modules —
//! the CLI (daemon + nav/see/act/state/run/vision/rb/help) in
//! [`obu::cli`], the stealth audit in [`obu::audit`], the update
//! hub in [`obu::updater`], the MCP server in [`obu::mcp`]. The
//! legacy debug commands kept here (`targets`, `probe`) drive raw CDP.

use obu::Result;
use obu::cdp;
use obu::ui;

fn main() {
    // argv as the OS hands it over: std::env::args() panics on an argument
    // that is not valid UTF-8 (an upload path with a stray byte), which
    // bypassed both the exit-code and the --json contracts with exit 101.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let json_mode = raw.iter().any(|a| a == "--json");

    // Initialize structured logging; respect RUST_LOG.
    // In MCP mode, default to warn only — info logs leak to the agent's
    // TUI via stderr. RUST_LOG still overrides if explicitly set.
    let default_filter = if raw.iter().any(|a| a == "mcp" || a == "data") {
        "warn"
    } else {
        "warn,obu=info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        // Logs go to stderr: stdout is a machine contract (ONE JSON object
        // for --json, pure JSON-RPC for `mcp`).
        .with_writer(std::io::stderr)
        .init();

    let code = match utf8_args(raw).and_then(|args| run(args, json_mode)) {
        Ok(()) => 0,
        Err(e) => {
            // Errors raised before the CLI module owns the command (argv
            // decoding, global --host/--port parsing) must still honor the
            // --json contract: ONE object on stdout, never an empty read.
            // run() exits by itself once a command has been dispatched, so
            // this never doubles an object run_cli already printed.
            if json_mode {
                print_json_error(&e.to_string());
            }
            print_error(&e);
            if matches!(e, obu::ObuError::Usage(_)) {
                2
            } else {
                1
            }
        }
    };
    // See exit_immediately: a parked stdin read hangs
    // Runtime::drop after signal-driven shutdown.
    exit_immediately(code);
}

/// Exit immediately without dropping the tokio runtime.
///
/// Why: `tokio::io::stdin()` reads on a blocking-pool thread.
/// When the MCP server exits via a SIGNAL (SIGTERM from the
/// harness), the pending stdin read is still parked — and
/// `Runtime::drop` waits for all blocking tasks to finish.
/// The parked read never finishes (the harness holds the
/// pipe open) → the process hangs forever AFTER all cleanup
/// already ran. Observed live: obu survived SIGTERM by
/// minutes with Chrome long dead.
///
/// At this point every teardown step is complete (Chrome
/// killed, profile synced, session dir removed) — the only
/// remaining state is in-memory. Skipping the runtime drop
/// is safe.
fn exit_immediately(code: i32) -> ! {
    // A command a termination signal interrupted has closed its browser by
    // now: die of that signal, as obu did before it caught them, so the
    // shell or harness that sent it sees it.
    let code = obu::platform::reraise_termination_signal().unwrap_or(code);
    std::process::exit(code);
}

/// One error line: crimson/gold Noir prefix on stderr, yellow for usage
/// errors (a typo is not a failure). Keeps classic `\x1b[31m` on 16-color
/// stderr so legacy terminals and stream-isolation tests stay exact.
fn print_error(e: &obu::ObuError) {
    let msg = e.to_string();
    let (icon, styled) = if matches!(e, obu::ObuError::Usage(_)) {
        (ui::err::gold("▲"), ui::err::yellow(&msg))
    } else {
        (ui::err::bold_crimson("✖"), ui::err::red(&msg))
    };
    eprintln!("  {icon} {} {styled}", ui::err::dim("obu:"));
}

/// The `--json` failure object — the same shape run_cli prints.
fn print_json_error(text: &str) {
    println!(
        "{}",
        serde_json::json!({ "ok": false, "is_error": true, "text": text })
    );
}

/// Decode argv as UTF-8, or fail as a usage error naming the argument. Every
/// value ends up in JSON tool args, which cannot carry raw bytes anyway.
fn utf8_args(raw: Vec<std::ffi::OsString>) -> Result<Vec<String>> {
    raw.into_iter()
        .enumerate()
        .map(|(i, a)| {
            a.into_string().map_err(|a| {
                obu::ObuError::Usage(format!(
                    "argument {} is not valid UTF-8 ('{}') — obu takes UTF-8 arguments only; \
                     rename the file or pass a UTF-8 symlink to it",
                    i + 1,
                    a.to_string_lossy()
                ))
            })
        })
        .collect()
}

fn run(args: Vec<String>, json_mode: bool) -> Result<()> {
    // Parse global flags (--host/--port) anywhere before or after the command.
    // port=0 means auto-launch Chrome (find binary, pick free port, manage lifecycle).
    let mut host = String::from("127.0.0.1");
    let mut port: u16 = 0;
    // Track whether --host/--port were EXPLICITLY given, so CLI commands can
    // be told to connect to an already-running Chrome (issue #16: the parsed
    // endpoint was dropped before it reached the CLI module).
    let mut host_given = false;
    let mut port_given = false;
    let mut cmd: Option<String> = None;
    let mut help_flag = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => host = v.clone(),
                    _ => {
                        return Err(obu::ObuError::Usage(
                            "--host needs a value (e.g. --host 127.0.0.1)".into(),
                        ));
                    }
                }
                host_given = true;
            }
            "--port" => {
                i += 1;
                // Missing/invalid values are loud usage errors (exit 2). They
                // used to fall back to 0 and get silently re-injected as
                // `--port 0` — the user saw an unrelated error, or the run
                // targeted the wrong endpoint.
                let v = args.get(i).ok_or_else(|| {
                    obu::ObuError::Usage(
                        "--port needs a value (e.g. --port 9222; 0 = auto-launch)".into(),
                    )
                })?;
                port = v.parse().map_err(|_| {
                    obu::ObuError::Usage(format!("--port needs a number, got '{v}'"))
                })?;
                port_given = true;
            }
            // Only BEFORE a command is -h/--help the global switch. After
            // one it belongs to that command (kept in `positional`), so
            // `act --help` is act's help and `act type e3 x --help` asks
            // for help instead of typing — it used to print the global
            // manual for both, leaving per-command help unreachable.
            "-h" | "--help" if cmd.is_none() => {
                help_flag = true;
            }
            "-u" | "-doc" | "-v" | "--version" | "--rollback" if cmd.is_none() => {
                cmd = Some(args[i].clone());
            }
            s if cmd.is_none() && !s.starts_with('-') => {
                cmd = Some(s.to_string());
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    let cmd = cmd.unwrap_or_else(|| "help".to_string());

    // Help routing. A global -h/--help becomes `help [<cmd>]`. A -h/--help
    // after a known command the CLI module does not own (mcp, audit,
    // update, doctor, …) is answered the same way here: that command's
    // handler must never run for it (`mcp --help` would start a server,
    // `-u --help` would self-update). CLI-module commands keep the flag —
    // run_cli serves their per-command help, in its --json form too.
    // Unknown commands fall through to the unknown-command error.
    let help_after = positional.iter().any(|a| a == "-h" || a == "--help");
    let (cmd, positional) = if help_flag
        || (help_after && !is_cli_command(&cmd) && is_known_command(&cmd))
    {
        let topic = Some(cmd).filter(|c| c != "help" && obu::cli::command_help_text(c).is_some());
        let json = positional
            .iter()
            .any(|a| a == "--json")
            .then(|| "--json".to_string());
        ("help".to_string(), topic.into_iter().chain(json).collect())
    } else {
        (cmd, positional)
    };

    // S18: pick this process's lane (config + OBU_LANE env override). Every
    // surface — one-shot CLI, daemon, MCP — reads the same switch.
    obu::realbrowser::init_lane();

    // An invalid session name must never read as "no session": the command
    // would run on the tabs every unnamed command shares.
    obu::platform::parse_session(std::env::var("OBU_SESSION").ok().as_deref())
        .map_err(obu::ObuError::Usage)?;
    // Likewise a malformed endpoint prefix: dropped, the command would ask
    // the bare port for its tabs instead of the host application's bridge.
    obu::cdp::parse_endpoint_path(std::env::var("OBU_ENDPOINT_PATH").ok().as_deref())
        .map_err(obu::ObuError::Usage)?;
    // And a malformed host note: dropped, the agent would be told the
    // browser is the user's own when the host meant to say otherwise.
    obu::platform::parse_host_note(std::env::var("OBU_HOST_NOTE").ok().as_deref())
        .map_err(obu::ObuError::Usage)?;

    // Restore the default SIGPIPE for CLI-output commands so an early pipe
    // reader (`obu ... | head -1`) exits quietly instead of panicking —
    // Rust std ignores SIGPIPE, which turns EPIPE into a println! panic.
    // NOT for `daemon`/`mcp`/`data`: they must survive client disconnects
    // (their teardown still runs and their writes handle EPIPE as an error).
    #[cfg(unix)]
    {
        let effective = if help_after { "help" } else { cmd.as_str() };
        if !keeps_sigpipe_ignored(effective) {
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(obu::ObuError::other)?;

    let is_update_cmd = is_update_command(&cmd);
    let is_cli_cmd = is_cli_command(&cmd);

    // Reject unknown commands BEFORE launching Chrome. Without this,
    // `obu bogus` would launch a full Chrome+Xvfb tree just to print
    // an error.
    let is_known = is_known_command(&cmd);
    if !is_known {
        let suggestion = obu::cli::suggest_command(&cmd)
            .map(|s| format!(" — did you mean `{s}`?"))
            .unwrap_or_default();
        if json_mode {
            print_json_error(&format!(
                "unknown command `{cmd}`{suggestion} (run `obu help` for the command list)"
            ));
        }
        eprintln!(
            "  {} unknown command `{cmd}`{}",
            ui::err::red("✗"),
            if suggestion.is_empty() {
                String::new()
            } else {
                ui::err::gold(&suggestion)
            }
        );
        eprintln!(
            "    {} {}",
            ui::err::gold("›"),
            ui::err::dim("run `obu help` for the command list")
        );
        std::process::exit(2);
    }

    // S1 (default flipped 2026-09-26): the MCP server drives Chrome over
    // WebSocket by DEFAULT. The pipe transport enables Chrome's automation
    // flag, so `navigator.webdriver` reads `true` there and the only way to
    // hide it is a JS mask that lie engines catch (measured: CreepJS
    // `webDriverIsOn` + 33% headless; `Emulation.setAutomationOverride` does
    // NOT clear it — accepted, no effect). WS keeps the native `false` with
    // zero patches — the same lane the CLI daemon uses. `OBU_TRANSPORT=pipe`
    // opts back into the zero-port transport.
    // CLI one-shot commands always use WS since they depend on HTTP target
    // discovery. Windows uses WS (pipe fds 3/4 don't exist on Windows).
    let use_pipe = port == 0
        && cmd == "mcp"
        && std::env::var("OBU_TRANSPORT")
            .map(|v| v == "pipe")
            .unwrap_or(false)
        && cfg!(unix);

    // Auto-launch Chrome if port is 0 (default). When --port is explicitly
    // given, connect to the existing Chrome instance on that port.
    // MCP mode uses lazy launch (Chrome starts on first tool call), so
    // we skip the upfront launch for `mcp`. One-shot CLI commands
    // (probe, see, act, etc.) still launch Chrome here as before.
    // Pipe mode launches its own Chrome inside cmd_mcp_pipe.
    // Update hub commands skip Chrome entirely.
    // `mcp` and `data` launch lazily, on their first request.
    let is_stdio = is_stdio_server(&cmd);
    let launches_here = port == 0 && !use_pipe && !is_update_cmd && !is_stdio && !is_cli_cmd;
    // The browser launched here is owned in-process: listen for termination
    // signals from before the launch on (see `with_browser_guard`).
    let mut signal = launches_here.then(|| {
        let _rt = rt.enter();
        obu::platform::TerminationSignal::listen()
    });
    // `signal` listens exactly when the browser is launched here.
    let mut browser = match signal.as_mut() {
        Some(signal) => Some(rt.block_on(signal.during_launch(obu::browser::Browser::launch(0)))?),
        None => None,
    };
    let base = if launches_here {
        browser.as_ref().unwrap().base()
    } else {
        obu::cdp::endpoint_base(&host, port)
    };

    let result = match cmd.as_str() {
        "probe" => rt.block_on(with_browser_guard(&mut browser, &mut signal, || {
            cmd_probe(&base)
        })),
        "targets" => rt.block_on(with_browser_guard(&mut browser, &mut signal, || {
            cmd_targets(&base)
        })),
        // `version` prints the TOOL version — no Chrome launch needed.
        // (It used to spawn a full Chrome + Xvfb just to read /json/version,
        // then exit without dropping it: one orphaned browser per call.)
        "version" => {
            println!("obu {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // CLI commands go through the new CLI module.
        "nav" | "see" | "act" | "state" | "run" | "vision" | "daemon" | "stop" | "help" | "rb"
        | "realbrowser" | "audio" | "hermes" => {
            let mut cli_args: Vec<String> = std::iter::once(cmd.clone())
                .chain(positional.iter().cloned())
                .collect();
            // Forward explicit --host/--port so CLI tool commands (state,
            // see, act, run, nav, vision) connect to that already-running
            // Chrome instead of the daemon / a freshly launched instance.
            // Without this, `state --port 9222` silently ignored the port.
            if host_given {
                cli_args.push("--host".to_string());
                cli_args.push(host.clone());
            }
            if port_given {
                cli_args.push("--port".to_string());
                cli_args.push(port.to_string());
            }
            rt.block_on(obu::cli::run_cli(&cli_args))
        }
        // Update hub commands (no Chrome needed).
        "update" | "-u" => rt.block_on(obu::updater::run("update", &positional)),
        "doctor" | "-doc" => rt.block_on(obu::updater::run("doctor", &positional)),
        "rollback" | "--rollback" => rt.block_on(obu::updater::run("rollback", &positional)),
        "-v" | "--version" => rt.block_on(obu::updater::run("version", &positional)),
        "mcp" if use_pipe => rt.block_on(cmd_mcp_pipe()),
        "mcp" => rt.block_on(cmd_mcp(&host, port)),
        "data" => rt.block_on(obu::data::run(&host, port)),
        "audit" => rt.block_on(with_browser_guard(&mut browser, &mut signal, || {
            obu::audit::run_audit(&base)
        })),
        _ => {
            // Unknown command: NEVER launch a browser (it used to!), and
            // exit 2 as a usage error (see the exit-code contract in cli.rs).
            Err(obu::ObuError::Usage(format!("unknown command: {cmd}")))
        }
    };
    // Exit HERE, before `rt` drops: the MCP server reads
    // stdin on a blocking-pool thread, and after a
    // signal-driven shutdown that read stays parked —
    // Runtime::drop waits for it forever. All teardown is
    // complete at this point; skip the runtime drop.
    match result {
        Ok(()) => exit_immediately(0),
        Err(e) => {
            print_error(&e);
            exit_immediately(if matches!(e, obu::ObuError::Usage(_)) {
                2
            } else {
                1
            });
        }
    }
}

/// Update hub commands don't need Chrome. Handled before any launch.
fn is_update_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "update"
            | "-u"
            | "doctor"
            | "-doc"
            | "rollback"
            | "--rollback"
            | "-v"
            | "--version"
            | "version"
    )
}

/// CLI commands go through the CLI module (own Chrome management).
fn is_cli_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "nav"
            | "see"
            | "act"
            | "state"
            | "run"
            | "vision"
            | "daemon"
            | "stop"
            | "help"
            | "rb"
            | "realbrowser"
            | "audio"
            | "hermes"
    )
}

/// Legacy debug commands that need a launched browser. They share the
/// same guard discipline as the CLI: the browser is ALWAYS shut down,
/// even on error — `exit_immediately` skips destructors, so a browser left
/// alive on the stack would leak Chrome + Xvfb on every invocation
/// (observed: `obu version` orphaned a full Chrome tree per call).
fn is_debug_command(cmd: &str) -> bool {
    matches!(cmd, "probe" | "targets" | "audit")
}

fn is_known_command(cmd: &str) -> bool {
    is_update_command(cmd) || is_cli_command(cmd) || is_debug_command(cmd) || is_stdio_server(cmd)
}

/// The stdio servers: `mcp` (agents) and `data` (a host's locator engine).
/// Both launch Chrome lazily, on their first request, never at startup.
fn is_stdio_server(cmd: &str) -> bool {
    matches!(cmd, "mcp" | "data")
}

/// Commands that keep Rust's ignored SIGPIPE: long-lived servers whose
/// client may go away mid-write.
#[cfg(unix)]
fn keeps_sigpipe_ignored(cmd: &str) -> bool {
    cmd == "daemon" || is_stdio_server(cmd)
}

/// Run a legacy debug command (probe/targets/audit) and ALWAYS shut the
/// browser down afterward — including on error. `exit_immediately` skips
/// destructors, so without this guard every debug command orphans its
/// Chrome + Xvfb tree.
///
/// The same goes for Ctrl-C, SIGTERM and SIGHUP: with `signal` listening
/// (it does whenever the browser was launched here) they end the command,
/// not the process, until the browser is closed (`exit_immediately` then
/// re-raises the signal). Dying on the default action would never close
/// Chrome, which runs in its own process group.
async fn with_browser_guard<F, Fut>(
    browser: &mut Option<obu::browser::Browser>,
    signal: &mut Option<obu::platform::TerminationSignal>,
    run: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let result = match signal {
        Some(signal) => signal.interruptible(run()).await,
        None => run().await,
    };
    if let Some(b) = browser.take() {
        b.shutdown_gracefully().await;
    }
    result
}

async fn cmd_targets(base: &str) -> Result<()> {
    let targets = cdp::list_targets(base).await?;
    if targets.is_empty() {
        println!("no targets");
        return Ok(());
    }
    println!("{:<24} {:<8} {:<6} URL", "ID", "TYPE", "ATT");
    for t in targets {
        println!(
            "{:<24} {:<8} {:<6} {}",
            t.id,
            t.kind,
            if t.attached { "yes" } else { "no" },
            t.url,
        );
    }
    Ok(())
}

async fn cmd_probe(base: &str) -> Result<()> {
    println!("→ probing {base}");
    let v = cdp::version(base).await?;
    println!("  browser: {} (protocol {})", v.browser, v.protocol_version);

    let targets = cdp::list_targets(base).await?;
    let pages: Vec<_> = targets.iter().filter(|t| t.is_page()).collect();
    println!(
        "  targets: {} total, {} page(s)",
        targets.len(),
        pages.len()
    );

    let Some(page) = pages.iter().find(|t| t.web_socket_debugger_url.is_some()) else {
        println!("  no page target with a WebSocket URL — nothing to drive");
        return Ok(());
    };

    println!("  → connecting to page {}", page.id);
    let client = cdp::CdpClient::connect(page.ws_url()?).await?;

    // Enable the domains we'll need for the Live Page Model, proving the
    // full request/response loop works against a real browser.
    client.enable("Page").await?;
    client.enable("Runtime").await?;
    client.enable("DOM").await?;
    println!("  ✓ enabled Page / Runtime / DOM");

    // A trivial command round-trip: ask for the current frame tree root URL.
    let tree = client.send("Page.getFrameTree", None).await?;
    let url = tree
        .get("frameTree")
        .and_then(|ft| ft.get("frame"))
        .and_then(|f| f.get("url"))
        .and_then(|u| u.as_str())
        .unwrap_or("(unknown)");
    println!("  ✓ current frame: {url}");

    println!("→ probe OK");
    Ok(())
}

async fn cmd_mcp(host: &str, port: u16) -> Result<()> {
    use obu::mcp;
    mcp::run(host, port).await
}

/// The default MCP path (S1): launch Chrome with CDP over pipe fds — no
/// debugging port exists for page JavaScript to probe.
/// Unix-only: Windows uses WS transport.
#[cfg(unix)]
async fn cmd_mcp_pipe() -> Result<()> {
    obu::mcp::run_pipe().await
}

/// Windows stub: pipe transport is Unix-only. This is never called
/// (use_pipe is always false on Windows) but the compiler needs the
/// symbol to resolve.
#[cfg(not(unix))]
async fn cmd_mcp_pipe() -> Result<()> {
    Err(obu::error::ObuError::Other(
        "pipe transport is Unix-only".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_is_a_lazy_stdio_server_beside_mcp() {
        assert!(is_known_command("data"));
        // Not the CLI arm: that would hand it to `obu::cli::run_cli`.
        assert!(!is_cli_command("data"));
        assert!(!is_update_command("data") && !is_debug_command("data"));
        // Excluded from the eager launch, like `mcp`.
        assert!(is_stdio_server("data") && is_stdio_server("mcp"));
        assert!(!is_stdio_server("see"));
    }

    #[cfg(unix)]
    #[test]
    fn data_keeps_sigpipe_ignored() {
        assert!(keeps_sigpipe_ignored("data"));
        assert!(keeps_sigpipe_ignored("mcp") && keeps_sigpipe_ignored("daemon"));
        assert!(!keeps_sigpipe_ignored("see"));
    }
}
