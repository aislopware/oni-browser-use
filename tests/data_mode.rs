//! `obu data` end to end: the real binary on stdio, a real headless Chrome
//! (or Chromium, or Brave) over its debug port, the host's own page matcher
//! (`tests/fixtures/oni-matcher.js`, copied from Onicode) and local pages.
//!
//! Each test starts its own browser, so the tests run in parallel without
//! sharing tabs; a gate caps how many browsers run at once. Without a
//! browser (`CHROME_PATH` or the usual install paths) the browser tests say
//! so and pass, as the rest of the suite does on a host without Chrome.
//!
//! Some tests put a recording CDP proxy between obu and the browser: it logs
//! every command obu sends, can refuse one the way Onicode's panel bridge
//! does (an error carrying `data.code`), and can serve the debug endpoint
//! under a secret path with the targets' `attached` flags removed.

#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Scratch directories, the browser gate, the browser itself
// ---------------------------------------------------------------------------

static SCRATCH: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "obu-data-{name}-{}-{}",
            std::process::id(),
            SCRATCH.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// At most this many browsers at once across the parallel tests.
const BROWSERS_AT_ONCE: usize = 3;
static GATE: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Slot;

impl Slot {
    fn take() -> Self {
        let (count, cv) = &GATE;
        let mut n = count.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= BROWSERS_AT_ONCE {
            n = cv.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (count, cv) = &GATE;
        *count.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        cv.notify_one();
    }
}

fn find_browser() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHROME_PATH").map(PathBuf::from) {
        return path.exists().then_some(path);
    }
    let fixed = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    if let Some(found) = fixed.iter().map(PathBuf::from).find(|p| p.exists()) {
        return Some(found);
    }
    let names = [
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ];
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|p| p.exists())
}

/// A headless browser on a free debug port, killed (by the pid it was
/// spawned with) when dropped.
struct Browser {
    child: Child,
    port: u16,
    _slot: Slot,
    _profile: Scratch,
}

impl Browser {
    fn start() -> Option<Self> {
        let Some(bin) = find_browser() else {
            eprintln!("data_mode: no Chrome/Chromium found (set CHROME_PATH); skipping");
            return None;
        };
        let slot = Slot::take();
        let profile = Scratch::new("profile");
        let mut child = Command::new(&bin)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--window-size=1280,900",
            ])
            .arg(format!("--user-data-dir={}", profile.0.display()))
            .arg("about:blank")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the browser");
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(rest) = line.split("ws://127.0.0.1:").nth(1) {
                    let port: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    let _ = tx.send(port.parse::<u16>().unwrap_or(0));
                }
            }
        });
        let port = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the browser never printed its debug port");
        Some(Self {
            child,
            port,
            _slot: slot,
            _profile: profile,
        })
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Local pages
// ---------------------------------------------------------------------------

/// How long the test server holds a `/slow…` request.
const SLOW: Duration = Duration::from_secs(4);

/// A tiny HTTP server for the test's pages, counting requests per path.
struct Site {
    port: u16,
    hits: Arc<Mutex<HashMap<String, usize>>>,
}

impl Site {
    fn serve(pages: &[(&str, &str)]) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let pages: Arc<HashMap<String, String>> = Arc::new(
            pages
                .iter()
                .map(|(p, b)| (p.to_string(), b.to_string()))
                .collect(),
        );
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let pages = pages.clone();
                let counted = counted.clone();
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/")
                        .to_string();
                    *counted
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(path.clone())
                        .or_default() += 1;
                    // `/429…` is rate limited, with a Retry-After of 7 s; `/slow…`
                    // answers after SLOW.
                    if path.starts_with("/slow") {
                        std::thread::sleep(SLOW);
                    }
                    let (status, extra, body) = match pages.get(&path) {
                        Some(body) if path.starts_with("/429") => {
                            ("429 Too Many Requests", "Retry-After: 7\r\n", body.clone())
                        }
                        Some(body) => ("200 OK", "", body.clone()),
                        None => ("404 Not Found", "", "<title>missing</title>".to_string()),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra}\
                         Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Self { port, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// The obu data client
// ---------------------------------------------------------------------------

fn matcher_source() -> String {
    let fixture = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oni-matcher.js"),
    )
    .unwrap();
    fixture
        .split_once('\n')
        .map(|(_, source)| source.to_string())
        .unwrap()
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

type Replies = Arc<(Mutex<HashMap<u64, Value>>, Condvar)>;

struct Obu {
    child: Child,
    stdin: Mutex<Option<ChildStdin>>,
    replies: Replies,
    next: AtomicU64,
    home: Scratch,
}

impl Obu {
    /// `obu data` with a scratch home, the agent lane and Onicode's env.
    fn spawn(args: &[&str], env: &[(&str, &str)]) -> Self {
        let home = Scratch::new("home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_obu"));
        cmd.arg("data")
            .args(args)
            .env("OBU_HOME", &home.0)
            .env("OBU_LANE", "agent")
            .env("OBU_NO_UPDATE_CHECK", "1")
            .env("OBU_NO_WARMING", "1")
            .env("OBU_NO_ACTIVATE", "1")
            .env_remove("OBU_ENDPOINT_PATH")
            .env_remove("OBU_SESSION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn obu data");
        let stdout = child.stdout.take().unwrap();
        let replies: Replies = Arc::default();
        let filed = replies.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    panic!("obu data wrote a line that is not JSON: {line}");
                };
                let id = msg["id"].as_u64().unwrap_or(0);
                let (map, cv) = &*filed;
                map.lock().unwrap().insert(id, msg);
                cv.notify_all();
            }
        });
        let stdin = child.stdin.take();
        Self {
            child,
            stdin: Mutex::new(stdin),
            replies,
            next: AtomicU64::new(1),
            home,
        }
    }

    /// Attached to `browser`'s debug port, with the matcher loaded.
    fn attached(browser: &Browser) -> Self {
        let obu = Self::spawn(&["--port", &browser.port.to_string()], &[]);
        obu.load_matcher();
        obu
    }

    fn load_matcher(&self) {
        let source = matcher_source();
        let sha = sha256_hex(&source);
        self.ok("hello", json!({ "protocol": 1 }));
        self.ok("matcher.load", json!({ "source": source, "sha256": sha }));
    }

    fn write(&self, msg: &Value) {
        let mut stdin = self.stdin.lock().unwrap();
        let stdin = stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&self, method: &str, params: Value) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn notify(&self, method: &str, params: Value) {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn wait(&self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let (map, cv) = &*self.replies;
        let mut replies = map.lock().unwrap();
        loop {
            if let Some(reply) = replies.remove(&id) {
                return reply;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "no reply to request {id} within {timeout:?}"
            );
            replies = cv.wait_timeout(replies, left).unwrap().0;
        }
    }

    /// Whether request `id` has been answered (its reply stays queued).
    fn answered(&self, id: u64) -> bool {
        self.replies.0.lock().unwrap().contains_key(&id)
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Value> {
        let reply = self.wait(self.send(method, params), Duration::from_secs(90));
        match reply.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(reply["result"].clone()),
        }
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        self.call(method, params.clone())
            .unwrap_or_else(|e| panic!("{method} {params} failed: {e}"))
    }

    fn err(&self, method: &str, params: Value) -> Value {
        match self.call(method, params.clone()) {
            Ok(result) => panic!("{method} {params} succeeded: {result}"),
            Err(error) => error,
        }
    }

    fn goto(&self, url: &str) -> Value {
        self.ok("navigate", json!({ "kind": "goto", "url": url }))
    }

    fn observe_css(&self, selector: &str) -> Value {
        self.ok(
            "observe",
            json!({ "expr": { "steps": [{ "k": "css", "selector": selector }] }, "waitMs": 0 }),
        )
    }

    /// The handle of the one element `selector` matches.
    fn handle(&self, selector: &str) -> String {
        let seen = self.observe_css(selector);
        assert_eq!(seen["total"], 1, "{selector}: {seen}");
        seen["nodes"][0]["h"].as_str().unwrap().to_string()
    }

    /// The handle of the one element `steps` match (a `contentFrame()` locator, say).
    fn handle_steps(&self, steps: Value) -> (String, Value) {
        let seen = self.ok(
            "observe",
            json!({ "expr": { "steps": steps }, "waitMs": 0 }),
        );
        assert_eq!(seen["total"], 1, "{seen}");
        let node = seen["nodes"][0].clone();
        (node["h"].as_str().unwrap().to_string(), node)
    }

    /// A value from the page's own world (`act eval`, JSON mode).
    fn eval(&self, js: &str) -> Value {
        let out = self.ok(
            "obu.call",
            json!({ "tool": "act", "args": { "action": "eval", "js": js, "format": "json" } }),
        );
        assert!(out.get("isError").is_none(), "eval {js}: {out}");
        let text = out["content"][0]["text"].as_str().unwrap_or("null");
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
    }
}

impl Drop for Obu {
    fn drop(&mut self) {
        drop(self.stdin.lock().unwrap().take());
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn data_code(error: &Value) -> &str {
    error["data"]["code"].as_str().unwrap_or("")
}

// ---------------------------------------------------------------------------
// A recording, refusing CDP proxy (a stand-in for a host bridge)
// ---------------------------------------------------------------------------

/// An error to answer one CDP method with, instead of forwarding it.
#[derive(Clone)]
struct Fault {
    method: &'static str,
    data: Value,
}

struct Proxy {
    port: u16,
    sent: Arc<Mutex<Vec<(String, Value)>>>,
    fault: Arc<Mutex<Option<Fault>>>,
}

impl Proxy {
    /// Serve `upstream`'s debug endpoint under `prefix` (empty for none),
    /// with every target's `attached` flag removed.
    fn start(upstream: u16, prefix: &'static str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let fault: Arc<Mutex<Option<Fault>>> = Arc::default();
        let (log, rule) = (sent.clone(), fault.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let (log, rule) = (log.clone(), rule.clone());
                    tokio::spawn(proxy_conn(stream, upstream, port, prefix, log, rule));
                }
            });
        });
        Self { port, sent, fault }
    }

    fn methods(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }

    fn refuse(&self, fault: Option<Fault>) {
        *self.fault.lock().unwrap() = fault;
    }
}

async fn read_head(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}

async fn http_get(port: u16, path: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    // Chrome's endpoint keeps the connection open: read what the length says.
    let head = read_head(&mut stream).await?;
    let length: usize = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await.ok()?;
    String::from_utf8(body).ok()
}

fn strip_attached(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(strip_attached),
        Value::Object(map) => {
            map.remove("attached");
        }
        _ => {}
    }
}

async fn proxy_conn(
    mut stream: tokio::net::TcpStream,
    upstream: u16,
    me: u16,
    prefix: &'static str,
    log: Arc<Mutex<Vec<(String, Value)>>>,
    rule: Arc<Mutex<Option<Fault>>>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::AsyncWriteExt;
    use tokio_tungstenite::tungstenite::Message;
    let Some(head) = read_head(&mut stream).await else {
        return;
    };
    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    let Some(path) = path.strip_prefix(prefix).map(str::to_string) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    };
    let key = head.lines().find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("sec-websocket-key")
            .then(|| value.trim().to_string())
    });
    let Some(key) = key else {
        let body = http_get(upstream, &path).await.unwrap_or_default();
        let body = body.replace(
            &format!("127.0.0.1:{upstream}/"),
            &format!("127.0.0.1:{me}{prefix}/"),
        );
        let body = match serde_json::from_str::<Value>(&body) {
            Ok(mut v) => {
                strip_attached(&mut v);
                v.to_string()
            }
            Err(_) => body,
        };
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await;
        return;
    };
    let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
    if stream
        .write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .is_err()
    {
        return;
    }
    let client = tokio_tungstenite::WebSocketStream::from_raw_socket(
        stream,
        tokio_tungstenite::tungstenite::protocol::Role::Server,
        None,
    )
    .await;
    let Ok((server, _)) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{upstream}{path}")).await
    else {
        return;
    };
    let (mut client_tx, mut client_rx) = client.split();
    let (mut server_tx, mut server_rx) = server.split();
    let (to_client, mut outbox) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = outbox.recv().await {
            if client_tx.send(m).await.is_err() {
                break;
            }
        }
    });
    let back = to_client.clone();
    let down = tokio::spawn(async move {
        while let Some(Ok(m)) = server_rx.next().await {
            if back.send(m).is_err() {
                break;
            }
        }
    });
    while let Some(Ok(m)) = client_rx.next().await {
        if let Message::Text(text) = &m
            && let Ok(request) = serde_json::from_str::<Value>(text)
        {
            let method = request["method"].as_str().unwrap_or("").to_string();
            log.lock()
                .unwrap()
                .push((method.clone(), request["params"].clone()));
            let fault = rule.lock().unwrap().clone();
            if let Some(fault) = fault.filter(|f| f.method == method) {
                let mut reply = json!({
                    "id": request["id"],
                    "error": { "code": -32000, "message": "refused by the bridge", "data": fault.data },
                });
                if let Some(sid) = request.get("sessionId") {
                    reply["sessionId"] = sid.clone();
                }
                let _ = to_client.send(Message::Text(reply.to_string().into()));
                continue;
            }
        }
        if server_tx.send(m).await.is_err() {
            break;
        }
    }
    down.abort();
    writer.abort();
}

// ---------------------------------------------------------------------------
// The cases (spec-ui §2.7)
// ---------------------------------------------------------------------------

const COVERED: &str = r#"<!doctype html><title>covered</title>
<button id="b" style="position:absolute;left:40px;top:40px;width:120px;height:40px"
  onclick="window.clicks=(window.clicks||0)+1">Save</button>
<div id="veil" style="position:fixed;inset:0;background:rgba(0,0,0,.2)"
  onclick="window.veilClicks=(window.veilClicks||0)+1"></div>"#;

#[test]
fn covered_click_refuses_without_dispatch() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", COVERED)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#b");
    let error = obu.err("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(error["code"], -32000);
    assert_eq!(data_code(&error), "COVERED", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
    assert!(
        error["data"]["by"]
            .as_str()
            .unwrap_or("")
            .contains("div#veil"),
        "{error}"
    );
    // Nothing reached the page: neither the button nor the veil over it.
    assert_eq!(obu.eval("window.clicks || 0"), json!(0));
    assert_eq!(obu.eval("window.veilClicks || 0"), json!(0));
}

#[test]
fn disabled_attribute_flip_wakes_observe() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>flip</title><button id="b" disabled>Go</button>
        <script>
          addEventListener('flip', () => setTimeout(() => {
            document.getElementById('b').removeAttribute('disabled');
            window.flippedAt = performance.now();
          }, 800));
        </script>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let before = obu.observe_css("#b");
    assert_eq!(before["nodes"][0]["disabled"], true, "{before}");
    let wait = obu.send(
        "observe",
        json!({
            "expr": { "steps": [{ "k": "css", "selector": "#b" }] },
            "sinceRev": before["rev"],
            "waitMs": 20000,
        }),
    );
    obu.eval("(dispatchEvent(new Event('flip')), true)");
    let started = Instant::now();
    let reply = obu.wait(wait, Duration::from_secs(30));
    let after = &reply["result"];
    assert!(after.get("unchanged").is_none(), "{reply}");
    assert_eq!(after["nodes"][0]["disabled"], false, "{reply}");
    assert_ne!(after["rev"], before["rev"]);
    // Woken by the attribute mutation, not by the 20 s deadline.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn moving_target_refuses() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>moving</title>
        <style>@keyframes slide { from { transform: translateX(0) } to { transform: translateX(400px) } }
        #b { position:absolute; top:60px; left:20px; width:100px; height:40px; animation: slide .6s linear infinite }</style>
        <button id="b" onclick="window.clicks=(window.clicks||0)+1">Run</button>
        <script>let x = 0; setInterval(() => { x = (x + 7) % 300;
          document.getElementById('b').style.top = (60 + x) + 'px'; }, 4);</script>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#b");
    let error = obu.err("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(data_code(&error), "MOVING", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
    assert_eq!(obu.eval("window.clicks || 0"), json!(0));
}

#[test]
fn detached_handle_is_stale() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>d</title><button id="b">Bye</button>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#b");
    obu.eval("(document.getElementById('b').remove(), true)");
    for (method, params) in [
        ("perform", json!({ "h": h, "action": "click", "args": {} })),
        ("read", json!({ "h": h, "what": "textContent" })),
    ] {
        let error = obu.err(method, params);
        assert_eq!(data_code(&error), "NODE_STALE", "{method}: {error}");
        assert_eq!(error["data"]["dispatched"], "no");
    }
}

const NAVIGATING: &str = r#"<!doctype html><title>A</title><p id="p">first</p>
<script>addEventListener('go', () => setTimeout(() => { location.href = '/b' }, 600));</script>"#;

/// Counts what the matcher would touch if it ran in the page's own world:
/// its global (a getter in its place) and the DOM entry points a locate
/// uses. The matcher's own world has a global and prototypes of its own.
const COUNTING: &str = r#"<!doctype html><title>B</title><p id="p">second</p>
<script>
  window.calls = 0;
  Object.defineProperty(window, Symbol.for('oni.m'), {
    get() { window.calls++; return undefined; }, configurable: true });
  for (const [proto, name] of [[Document.prototype, 'querySelectorAll'], [Element.prototype, 'querySelectorAll'],
      [Document.prototype, 'createTreeWalker'], [Element.prototype, 'getBoundingClientRect'],
      [Element.prototype, 'getAttribute'], [window, 'getComputedStyle']]) {
    const original = proto[name];
    proto[name] = function (...args) { window.calls++; return original.apply(this, args); };
  }
</script>"#;

#[test]
fn navigation_mid_wait_resumes_and_stales_handles() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", NAVIGATING), ("/b", COUNTING)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let first = obu.observe_css("#p");
    let old = first["nodes"][0]["h"].as_str().unwrap().to_string();
    let wait = obu.send(
        "observe",
        json!({
            "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
            "sinceRev": first["rev"],
            "waitMs": 30000,
        }),
    );
    obu.eval("(dispatchEvent(new Event('go')), true)");
    let started = Instant::now();
    let reply = obu.wait(wait, Duration::from_secs(40));
    let resumed = &reply["result"];
    assert!(
        resumed.get("unchanged").is_none(),
        "a navigation answers at once: {reply}"
    );
    assert!(started.elapsed() < Duration::from_secs(15));
    // The resumed locate ran in the new document (its matches, or none yet
    // while it was still parsing; then the next observe has them).
    let current = if resumed["total"] == 1 {
        resumed.clone()
    } else {
        obu.ok(
            "observe",
            json!({
                "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
                "sinceRev": resumed["rev"], "waitMs": 10000,
            }),
        )
    };
    assert_eq!(current["nodes"][0]["text"], "second", "{current}");
    let new = current["nodes"][0]["h"].as_str().unwrap();
    let epoch = |h: &str| h.rsplit_once(':').unwrap().0.to_string();
    assert_ne!(epoch(new), epoch(&old), "a new document is a new epoch");
    let error = obu.err("read", json!({ "h": old, "what": "textContent" }));
    assert_eq!(data_code(&error), "NODE_STALE", "{error}");
}

#[test]
fn same_url_goto_reloads() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/same", r#"<!doctype html><title>same</title><p>x</p>"#)]);
    let obu = Obu::attached(&browser);
    let first = obu.goto(&site.url("/same"));
    assert_eq!(first["status"], 200, "{first}");
    obu.goto(&site.url("/same"));
    assert_eq!(site.hits("/same"), 2, "goto to the current URL loads again");
    obu.ok("navigate", json!({ "kind": "reload" }));
    assert_eq!(site.hits("/same"), 3, "reload loads again");
}

#[test]
fn navigate_honours_wait_until() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[
        // An async script holds up `load`, not DOMContentLoaded.
        (
            "/late-load",
            r#"<!doctype html><title>start</title>
            <script>addEventListener("load", function () { document.title = "loaded"; });</script>
            <script async src="/slow-load.js"></script>"#,
        ),
        // A parser-blocking script holds up DOMContentLoaded, not the commit.
        (
            "/late-dcl",
            r#"<!doctype html><title>late</title><script src="/slow-dcl.js"></script><p>x</p>"#,
        ),
    ]);
    let obu = Obu::attached(&browser);
    let fast = SLOW - Duration::from_secs(1);
    let timed = |params: Value| {
        let started = Instant::now();
        let result = obu.ok("navigate", params);
        (result, started.elapsed())
    };
    let goto = |path: &str, until: &str| {
        timed(json!({ "kind": "goto", "url": site.url(path), "waitUntil": until }))
    };

    let (result, took) = goto("/late-load", "domcontentloaded");
    assert!(took < fast, "domcontentloaded waited for load: {took:?}");
    assert_ne!(result["title"], "loaded", "{result}");
    let (result, _) = goto("/late-load", "load");
    assert_eq!(result["title"], "loaded", "{result}");

    let (result, took) = goto("/late-dcl", "commit");
    assert!(took < fast, "commit waited for DOMContentLoaded: {took:?}");
    assert_eq!(result["url"], site.url("/late-dcl"), "{result}");
    let (_, took) = goto("/late-dcl", "domcontentloaded");
    assert!(
        took >= fast,
        "domcontentloaded answered at commit: {took:?}"
    );
    let (_, took) = timed(json!({ "kind": "reload", "waitUntil": "commit" }));
    assert!(took < fast, "reload waited past its commit: {took:?}");

    let error = obu.err(
        "navigate",
        json!({ "kind": "goto", "url": site.url("/late-load"), "waitUntil": "networkidle" }),
    );
    assert_eq!(data_code(&error), "BAD_ARGUMENT", "{error}");
}

#[test]
fn perform_reports_the_dialog_it_answered() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>dialog</title>
        <button id="b" onclick="window.answers=(window.answers||[]).concat(confirm('Sure?'))">Ask</button>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#b");
    let done = obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(
        done["dialog"],
        json!({ "type": "confirm", "message": "Sure?" }),
        "{done}"
    );
    obu.ok("dialog.policy", json!({ "mode": "accept" }));
    let done = obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(done["dialog"]["type"], "confirm", "{done}");
    // Dismissed by default, as Playwright does; then accepted by the policy.
    assert_eq!(obu.eval("window.answers"), json!([false, true]));
}

#[test]
fn navigation_429_keeps_retry_after() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/429", "<!doctype html><title>slow down</title>")]);
    let obu = Obu::attached(&browser);
    let error = obu.err(
        "navigate",
        json!({ "kind": "goto", "url": site.url("/429") }),
    );
    assert_eq!(data_code(&error), "NAVIGATION_FAILED", "{error}");
    assert_eq!(error["data"]["status"], 429);
    assert_eq!(error["data"]["retryAfterMs"], 7000);
}

#[test]
fn two_tabs_observe_concurrently() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>still</title><p id="p">still</p>"#,
    )]);
    let obu = Obu::attached(&browser);
    let one = obu.ok("tabs.open", json!({ "url": site.url("/") }))["id"].clone();
    let two = obu.ok("tabs.open", json!({ "url": site.url("/") }))["id"].clone();
    let rev = |tab: &Value| {
        obu.ok(
            "observe",
            json!({ "tab": tab, "expr": { "steps": [{ "k": "css", "selector": "#p" }] }, "waitMs": 0 }),
        )["rev"]
            .clone()
    };
    let (rev_one, rev_two) = (rev(&one), rev(&two));
    let wait = |tab: &Value, rev: &Value, ms: u64| {
        obu.send(
            "observe",
            json!({
                "tab": tab, "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
                "sinceRev": rev, "waitMs": ms,
            }),
        )
    };
    // A long wait on one tab stays open while a whole wait on the other
    // starts and ends: neither tab waits on the other.
    let long = wait(&one, &rev_one, 60000);
    let short = obu.wait(wait(&two, &rev_two, 1500), Duration::from_secs(30));
    assert_eq!(short["result"]["unchanged"], true, "{short}");
    assert!(!obu.answered(long), "the first tab's wait ended early");
    obu.notify("$/cancelRequest", json!({ "id": long }));
    let long = obu.wait(long, Duration::from_secs(10));
    assert_eq!(data_code(&long["error"]), "CANCELLED", "{long}");
}

#[test]
fn cancel_request_ends_observe() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", r#"<!doctype html><title>c</title><p id="p">p</p>"#)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let rev = obu.observe_css("#p")["rev"].clone();
    let wait = obu.send(
        "observe",
        json!({
            "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
            "sinceRev": rev, "waitMs": 60000,
        }),
    );
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    obu.notify("$/cancelRequest", json!({ "id": wait }));
    let reply = obu.wait(wait, Duration::from_secs(10));
    // A cancelled wait is not an answer about the page: never `unchanged`.
    assert!(reply.get("result").is_none(), "{reply}");
    assert_eq!(data_code(&reply["error"]), "CANCELLED", "{reply}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn matcher_invisible_to_page() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", COVERED)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let globals = "[Object.getOwnPropertyNames(window).length, \
                   Object.getOwnPropertySymbols(window).map(String)]";
    let before = obu.eval(globals);
    let h = obu.handle("#b");
    let _ = obu.call("perform", json!({ "h": h, "action": "hover", "args": {} }));
    obu.ok("read", json!({ "h": h, "what": "innerText" }));
    assert_eq!(obu.eval(globals), before, "the page's world gained globals");
    assert_eq!(
        obu.eval("typeof window[Symbol.for('oni.m')]"),
        json!("undefined")
    );
}

#[test]
fn no_runtime_enable() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let proxy = Proxy::start(browser.port, "");
    let site = Site::serve(&[("/", NAVIGATING), ("/b", COUNTING)]);
    let obu = Obu::spawn(&["--port", &proxy.port.to_string()], &[]);
    obu.load_matcher();
    obu.goto(&site.url("/"));
    let first = obu.observe_css("#p");
    let wait = obu.send(
        "observe",
        json!({
            "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
            "sinceRev": first["rev"], "waitMs": 20000,
        }),
    );
    obu.eval("(dispatchEvent(new Event('go')), true)");
    obu.wait(wait, Duration::from_secs(30));
    let h = obu.handle("#p");
    obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    let methods = proxy.methods();
    assert!(methods.iter().any(|m| m == "Runtime.callFunctionOn"));
    assert!(
        !methods.iter().any(|m| m == "Runtime.enable"),
        "Runtime.enable was sent"
    );
    let registered = proxy.sent.lock().unwrap().iter().any(|(m, p)| {
        m == "Page.addScriptToEvaluateOnNewDocument" && p.to_string().contains("oni.m")
    });
    assert!(!registered, "the matcher was registered for new documents");
}

#[test]
fn select_option_dispatches_input_and_change() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>s</title>
        <select id="s"><option value="a">Alpha</option><option value="b">Beta</option></select>
        <script>window.events = []; const s = document.getElementById('s');
          s.addEventListener('input', e => events.push(e.type + ':' + s.value));
          s.addEventListener('change', e => events.push(e.type + ':' + s.value));</script>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#s");
    let done = obu.ok(
        "perform",
        json!({ "h": h, "action": "selectOption", "args": { "values": [{ "s": "Beta" }] } }),
    );
    assert_eq!(done["readback"], json!(["b"]), "{done}");
    assert_eq!(obu.eval("window.events"), json!(["input:b", "change:b"]));
    let error = obu.err(
        "perform",
        json!({ "h": h, "action": "selectOption", "args": { "values": [{ "s": "Gamma" }] } }),
    );
    assert_eq!(data_code(&error), "BAD_ARGUMENT", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
}

#[test]
fn stale_context_never_reaches_main_world() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", NAVIGATING), ("/b", COUNTING)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let first = obu.observe_css("#p");
    let wait = obu.send(
        "observe",
        json!({
            "expr": { "steps": [{ "k": "css", "selector": "#p" }] },
            "sinceRev": first["rev"], "waitMs": 20000,
        }),
    );
    obu.eval("(dispatchEvent(new Event('go')), true)");
    let reply = obu.wait(wait, Duration::from_secs(30));
    assert!(reply.get("result").is_some(), "{reply}");
    // Several more locates in the new document, none in its own world.
    obu.observe_css("#p");
    obu.observe_css("p");
    assert_eq!(obu.eval("document.title"), json!("B"));
    assert_eq!(
        obu.eval("window.calls"),
        json!(0),
        "the matcher ran in the page's world"
    );
    assert_eq!(
        obu.eval("typeof Object.getOwnPropertyDescriptor(window, Symbol.for('oni.m')).get"),
        json!("function"),
        "the matcher was installed in the page's world"
    );
}

#[test]
fn press_focuses_target_first() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>p</title><input id="a" autofocus><input id="b">
        <script>window.keys = []; addEventListener('keydown', e => keys.push(e.target.id + ':' + e.key), true);
          document.getElementById('a').focus();</script>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    assert_eq!(obu.eval("document.activeElement.id"), json!("a"));
    let h = obu.handle("#b");
    obu.ok(
        "perform",
        json!({ "h": h, "action": "press", "args": { "key": "x" } }),
    );
    assert_eq!(obu.eval("window.keys"), json!(["b:x"]));
    assert_eq!(
        obu.eval("[document.getElementById('a').value, document.getElementById('b').value]"),
        json!(["", "x"])
    );
}

#[test]
fn obu_call_refuses_mutating_args() {
    // Refused before any browser is needed: no Chrome, nothing launched.
    let obu = Obu::spawn(&["--port", "9"], &[]);
    for (tool, args) in [
        ("see", json!({ "url": "https://example.com" })),
        ("see", json!({ "clear": true })),
        ("vision", json!({ "url": "https://example.com" })),
        ("act", json!({ "action": "click", "ref": "e1" })),
        (
            "act",
            json!({ "action": "eval", "js": "1", "url": "https://example.com" }),
        ),
        (
            "state",
            json!({ "op": "open-tab", "url": "https://example.com" }),
        ),
        ("state", json!({ "op": "save", "name": "s" })),
    ] {
        let error = obu.err("obu.call", json!({ "tool": tool, "args": args }));
        assert_eq!(data_code(&error), "BAD_ARGUMENT", "{tool} {args}: {error}");
        assert_eq!(error["data"]["dispatched"], "no");
    }
    assert_eq!(
        obu.ok("hello", json!({ "protocol": 1 }))["activeTab"],
        Value::Null
    );
}

#[test]
fn obu_call_vision_path_writes_file() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", COVERED)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let out = Scratch::new("vision");
    let path = out.0.join("shot.png");
    let result = obu.ok(
        "obu.call",
        json!({ "tool": "vision", "args": { "path": path.display().to_string() } }),
    );
    assert!(result.get("isError").is_none(), "{result}");
    let blocks = result["content"].as_array().unwrap();
    assert!(
        blocks.iter().all(|b| b["type"] != "image"),
        "no inline image when the file is written: {result}"
    );
    let bytes = std::fs::read(&path).expect("the screenshot file");
    assert!(bytes.starts_with(b"\x89PNG"), "not a PNG");
}

#[test]
fn cdp_error_data_code_is_forwarded() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let proxy = Proxy::start(browser.port, "");
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>f</title><button id="b" onclick="window.clicks=1">Go</button><input id="i">"#,
    )]);
    let obu = Obu::spawn(&["--port", &proxy.port.to_string()], &[]);
    obu.load_matcher();
    obu.goto(&site.url("/"));
    let button = obu.handle("#b");
    let input = obu.handle("#i");
    proxy.refuse(Some(Fault {
        method: "Input.dispatchMouseEvent",
        data: json!({ "code": "PANEL_CONTROL", "controlReason": "humanControl" }),
    }));
    let error = obu.err(
        "perform",
        json!({ "h": button, "action": "click", "args": {} }),
    );
    assert_eq!(error["code"], -32000);
    assert_eq!(data_code(&error), "PANEL_CONTROL", "{error}");
    assert_eq!(error["data"]["controlReason"], "humanControl");
    assert_eq!(error["data"]["dispatched"], "no");
    proxy.refuse(Some(Fault {
        method: "DOM.focus",
        data: json!({ "code": "PANEL_RESTRICTED" }),
    }));
    let error = obu.err(
        "perform",
        json!({ "h": input, "action": "press", "args": { "key": "a" } }),
    );
    assert_eq!(data_code(&error), "PANEL_RESTRICTED", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
    proxy.refuse(None);
    assert_eq!(obu.eval("window.clicks || 0"), json!(0));
}

#[test]
fn set_input_files_on_hidden_input() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>u</title>
        <input type="file" id="hidden" style="display:none">
        <div style="position:relative;width:200px;height:40px">
          <input type="file" id="under" style="position:absolute;inset:0">
          <label for="under" style="position:absolute;inset:0;background:#08f;color:#fff">Choose</label>
        </div>
        <label id="lab" for="target">Pick a file</label><input type="file" id="target">
        <button id="nf">Not a file input</button>"#,
    )]);
    let files = Scratch::new("upload");
    let file = files.0.join("note.txt");
    std::fs::write(&file, "hello upload").unwrap();
    let file = file.display().to_string();
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    for (selector, input) in [
        ("#hidden", "hidden"),
        ("#under", "under"),
        ("#lab", "target"),
    ] {
        let h = obu.handle(selector);
        let done = obu.ok(
            "perform",
            json!({ "h": h, "action": "setInputFiles", "args": { "files": [file] } }),
        );
        assert_eq!(
            done["readback"]["files"],
            json!(["note.txt"]),
            "{selector}: {done}"
        );
        assert_eq!(done["readback"]["verified"], true, "{selector}: {done}");
        assert_eq!(
            obu.eval(&format!(
                "document.getElementById('{input}').files[0] && document.getElementById('{input}').files[0].name"
            )),
            json!("note.txt"),
            "{selector}"
        );
    }
    let h = obu.handle("#nf");
    let error = obu.err(
        "perform",
        json!({ "h": h, "action": "setInputFiles", "args": { "files": [file] } }),
    );
    assert_eq!(data_code(&error), "BAD_ARGUMENT", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
}

fn tabs(obu: &Obu) -> Vec<Value> {
    obu.ok("tabs.list", json!({}))["tabs"]
        .as_array()
        .unwrap()
        .clone()
}

fn active_ids(list: &[Value]) -> Vec<String> {
    list.iter()
        .filter(|t| t["active"] == true)
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn tabs_list_marks_one_active_tab() {
    let Some(browser) = Browser::start() else {
        return;
    };
    // A bridge under a secret path that reports no `attached` flags, so
    // obu lists every page target it serves (as on Onicode's panel).
    let proxy = Proxy::start(browser.port, "/k/test");
    let site = Site::serve(&[("/", r#"<!doctype html><title>t</title><p id="p">t</p>"#)]);
    let obu = Obu::spawn(
        &["--port", &proxy.port.to_string()],
        &[("OBU_ENDPOINT_PATH", "/k/test")],
    );
    obu.load_matcher();
    let first = tabs(&obu);
    assert!(
        first.len() >= 2,
        "the browser's own tab and obu's: {first:?}"
    );
    assert!(first.iter().all(|t| t["active"].is_boolean()));
    let active = active_ids(&first);
    assert_eq!(active.len(), 1, "{first:?}");
    let start = active[0].clone();
    assert_eq!(
        obu.ok("hello", json!({ "protocol": 1 }))["activeTab"],
        json!(start)
    );
    // Attach a second tab: still one active, the start tab.
    let other = first
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .find(|id| *id != start)
        .unwrap();
    obu.ok(
        "navigate",
        json!({ "tab": other, "kind": "goto", "url": site.url("/") }),
    );
    obu.ok(
        "observe",
        json!({ "tab": other, "expr": { "steps": [{ "k": "css", "selector": "#p" }] }, "waitMs": 0 }),
    );
    assert_eq!(active_ids(&tabs(&obu)), vec![start.clone()]);
    // tabs.open leaves the working tab alone.
    let opened = obu.ok("tabs.open", json!({}))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let listed = tabs(&obu);
    assert!(listed.iter().any(|t| t["id"] == opened.as_str()));
    assert_eq!(active_ids(&listed), vec![start.clone()]);
    // Closing it moves the working tab to the first remaining tab.
    obu.ok("tabs.close", json!({ "id": start }));
    let after = tabs(&obu);
    assert!(after.iter().all(|t| t["id"] != start.as_str()), "{after:?}");
    let active = active_ids(&after);
    assert_eq!(active.len(), 1, "{after:?}");
    assert_eq!(after[0]["id"], active[0].as_str());
    let error = obu.err(
        "observe",
        json!({
            "tab": start, "expr": { "steps": [{ "k": "css", "selector": "p" }] }, "waitMs": 0,
        }),
    );
    assert_eq!(data_code(&error), "TAB_NOT_FOUND", "{error}");
}

fn find_named(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let path = e.path();
            path.file_name().is_some_and(|n| n == name)
                || (path.is_dir() && find_named(&path, name))
        })
}

#[test]
fn tabs_list_owned_browser_lists_its_tabs() {
    let Some(browser) = Browser::start() else {
        return;
    };
    // Attached to the user's own browser (its debug port, no host path):
    // only the tabs obu opened there, never the one already open.
    {
        let obu = Obu::attached(&browser);
        let own = tabs(&obu);
        assert_eq!(own.len(), 1, "only obu's start tab: {own:?}");
        assert!(
            own.iter()
                .all(|t| t["url"] != "about:blank" || t["active"] == true)
        );
        let opened = obu.ok("tabs.open", json!({}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        let own = tabs(&obu);
        assert_eq!(own.len(), 2, "{own:?}");
        assert!(own.iter().any(|t| t["id"] == opened.as_str()));
    }
    // A browser obu launched is the session's own: every tab is listed, and
    // no agent-tab.json is written for it.
    let wrapper = Scratch::new("wrapper");
    let script = wrapper.0.join("headless-browser");
    let real = find_browser().unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec '{}' --headless=new \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(browser);
    let _slot = Slot::take();
    let obu = Obu::spawn(&[], &[("CHROME_PATH", script.to_str().unwrap())]);
    obu.load_matcher();
    let first = tabs(&obu);
    assert!(!first.is_empty(), "{first:?}");
    assert_eq!(active_ids(&first).len(), 1, "{first:?}");
    let opened = obu.ok("tabs.open", json!({}))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let listed = tabs(&obu);
    assert_eq!(listed.len(), first.len() + 1, "{listed:?}");
    assert!(listed.iter().any(|t| t["id"] == opened.as_str()));
    assert!(!find_named(&obu.home.0, "agent-tab.json"));
}

#[test]
fn unknown_methods_and_bad_lines_get_json_rpc_errors() {
    let obu = Obu::spawn(&["--port", "9"], &[]);
    let error = obu.err("tabs.activate", json!({}));
    assert_eq!(error["code"], -32601, "{error}");
    let error = obu.err("matcher.load", json!({ "source": "1", "sha256": "00" }));
    assert_eq!(data_code(&error), "BAD_MATCHER", "{error}");
    // A notification gets no reply; the next request still does.
    obu.notify("$/cancelRequest", json!({ "id": 999 }));
    assert_eq!(obu.ok("hello", json!({ "protocol": 1 }))["protocol"], 1);
}

// ---------------------------------------------------------------------------
// Same-origin frames (spec-ui §2.3 "Frames"): `contentFrame()` steps
// ---------------------------------------------------------------------------

/// `#f` (same origin, `srcdoc`) at (60, 80) with a 4px border and 6px padding,
/// holding a click-counting button at (30, 20) in the frame; a veil over it.
const FRAMED: &str = r#"<!doctype html><title>framed</title><style>body{margin:0}</style>
<iframe id="f" style="position:absolute;left:60px;top:80px;width:300px;height:200px;border:4px solid #000;padding:6px"
  srcdoc="<style>body{margin:0}</style><button id='b' style='position:absolute;left:30px;top:20px;width:100px;height:40px' onclick='window.clicks=(window.clicks||0)+1'>Pay</button>"></iframe>
<div id="veil" style="position:fixed;left:0;top:0;width:500px;height:400px;background:rgba(0,0,0,.2)"
  onclick="window.veilClicks=(window.veilClicks||0)+1"></div>"#;

fn in_frame(frame: &str, then: Value) -> Value {
    json!([{ "k": "css", "selector": frame }, { "k": "frame" }, then])
}

#[test]
fn framed_target_under_a_veil_refuses_then_clicks() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", FRAMED)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let (h, node) = obu.handle_steps(in_frame("#f", json!({ "k": "css", "selector": "#b" })));
    // The box is in the top viewport: 60 + 4 + 6 + 30, 80 + 4 + 6 + 20.
    assert_eq!(node["box"], json!([100, 110, 100, 40]), "{node}");
    let error = obu.err("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(data_code(&error), "COVERED", "{error}");
    assert_eq!(error["data"]["dispatched"], "no");
    assert!(
        error["data"]["by"]
            .as_str()
            .unwrap_or("")
            .contains("div#veil"),
        "{error}"
    );
    let frame_clicks = "document.getElementById('f').contentWindow.clicks || 0";
    assert_eq!(obu.eval(frame_clicks), json!(0));
    assert_eq!(obu.eval("window.veilClicks || 0"), json!(0));
    obu.eval("(document.getElementById('veil').remove(), true)");
    obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    assert_eq!(obu.eval(frame_clicks), json!(1));
}

#[test]
fn nested_frame_target_clicks_at_its_point() {
    let Some(browser) = Browser::start() else {
        return;
    };
    // The button sits at (10, 10) in #inner, at (40, 30) in #outer, at (60, 80):
    // (110, 120) on the page. A decoy covers the frame-relative point.
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>nested</title><style>body{margin:0}</style>
        <button id="decoy" style="position:absolute;left:0;top:0;width:60px;height:80px"
          onclick="window.decoyClicks=(window.decoyClicks||0)+1">x</button>
        <iframe id="outer" style="position:absolute;left:60px;top:80px;width:300px;height:200px;border:0"
          srcdoc="<style>body{margin:0}</style><iframe id='inner' style='position:absolute;left:40px;top:30px;width:200px;height:120px;border:0'
            srcdoc='<style>body{margin:0}</style><button id=&quot;b&quot; style=&quot;position:absolute;left:10px;top:10px;width:80px;height:30px&quot; onclick=&quot;window.clicks=(window.clicks||0)+1&quot;>Go</button>'></iframe>"></iframe>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let steps = json!([
        { "k": "css", "selector": "#outer" }, { "k": "frame" },
        { "k": "css", "selector": "#inner" }, { "k": "frame" },
        { "k": "css", "selector": "#b" },
    ]);
    let (h, node) = obu.handle_steps(steps);
    assert_eq!(node["box"], json!([110, 120, 80, 30]), "{node}");
    obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    let inner =
        "document.getElementById('outer').contentDocument.getElementById('inner').contentWindow";
    assert_eq!(obu.eval(&format!("{inner}.clicks || 0")), json!(1));
    assert_eq!(obu.eval("window.decoyClicks || 0"), json!(0));
}

#[test]
fn fill_in_a_frame_input() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>fill</title>
        <iframe id="f" srcdoc="<input id='i' value='old'><script>window.events=[];
          document.getElementById('i').addEventListener('input', e => events.push(e.target.value));</script>"></iframe>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let (h, _) = obu.handle_steps(in_frame("#f", json!({ "k": "css", "selector": "#i" })));
    let done = obu.ok(
        "perform",
        json!({ "h": h, "action": "fill", "args": { "value": "new" } }),
    );
    assert_eq!(done["readback"], json!("new"), "{done}");
    let read = obu.ok("read", json!({ "h": h, "what": "inputValue" }));
    assert_eq!(read["value"], json!("new"), "{read}");
    assert_eq!(
        obu.eval("document.getElementById('f').contentWindow.events"),
        json!(["new"])
    );
}

#[test]
fn iframe_added_later_is_observed() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>later</title>
        <script>addEventListener('add', () => setTimeout(() => {
          const f = document.createElement('iframe');
          f.id = 'f';
          f.srcdoc = "<button id='b'>Late</button>";
          document.body.append(f);
        }, 600));</script>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let expr = json!({ "steps": in_frame("#f", json!({ "k": "css", "selector": "#b" })) });
    let before = obu.ok("observe", json!({ "expr": expr, "waitMs": 0 }));
    assert_eq!(before["total"], 0, "{before}");
    let wait = obu.send(
        "observe",
        json!({ "expr": expr, "sinceRev": before["rev"], "waitMs": 20000 }),
    );
    obu.eval("(dispatchEvent(new Event('add')), true)");
    let started = Instant::now();
    let reply = obu.wait(wait, Duration::from_secs(30));
    let after = &reply["result"];
    assert_eq!(after["total"], 1, "{reply}");
    assert_eq!(after["nodes"][0]["text"], "Late", "{reply}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn frame_navigation_stales_its_handles() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>nav</title><iframe id="f" srcdoc="<p id='p'>first</p>"></iframe>"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let steps = in_frame("#f", json!({ "k": "css", "selector": "#p" }));
    let (old, _) = obu.handle_steps(steps.clone());
    obu.eval(
        "new Promise(done => { const f = document.getElementById('f');
          f.addEventListener('load', () => done(true), { once: true });
          f.srcdoc = \"<p id='p'>second</p>\"; })",
    );
    let error = obu.err("read", json!({ "h": old, "what": "textContent" }));
    assert_eq!(data_code(&error), "NODE_STALE", "{error}");
    let (new, node) = obu.handle_steps(steps);
    assert_ne!(new, old);
    assert_eq!(node["text"], "second", "{node}");
}

#[test]
fn content_frame_over_a_cross_origin_frame_matches_nothing() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/inner", r#"<!doctype html><button id="b">Hi</button>"#)]);
    // `localhost` and `127.0.0.1` are different origins.
    let page = format!(
        r#"<!doctype html><title>x</title><iframe id="f" src="http://localhost:{}/inner"></iframe>"#,
        site.port
    );
    let outer = Site::serve(&[("/", page.as_str())]);
    let obu = Obu::attached(&browser);
    obu.goto(&outer.url("/"));
    let seen = obu.ok(
        "observe",
        json!({ "expr": { "steps": in_frame("#f", json!({ "k": "css", "selector": "#b" })) }, "waitMs": 0 }),
    );
    assert_eq!(seen["total"], 0, "{seen}");
}

// ---------------------------------------------------------------------------
// The final review's cases
// ---------------------------------------------------------------------------

const COUNTED: &str = r#"<button id="b" style="width:200px;height:100px"
  onclick="window.clicks=(window.clicks||0)+1">Go</button>"#;

#[test]
fn partly_shown_targets_take_the_click_inside_their_shown_part() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[
        (
            "/fold",
            &format!(
                r#"<!doctype html><title>fold</title><body style="margin:0">
                <div style="height:calc(100vh - 30px)"></div>{COUNTED}<div style="height:2000px"></div>"#
            ),
        ),
        (
            "/scroller",
            &format!(
                r#"<!doctype html><title>scroller</title><body style="margin:0">
                <div style="height:200px;overflow:auto;border:1px solid">
                <div style="height:300px"></div>{COUNTED}</div><div style="height:300px">below</div>"#
            ),
        ),
    ]);
    let obu = Obu::attached(&browser);
    for page in ["/fold", "/scroller"] {
        obu.goto(&site.url(page));
        let h = obu.handle("#b");
        obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
        assert_eq!(obu.eval("window.clicks || 0"), json!(1), "{page}");
    }
}

#[test]
fn the_press_lands_on_the_point_the_hit_test_took() {
    let Some(browser) = Browser::start() else {
        return;
    };
    // A veil over all of the button but a 4 px hole at its centre: only the
    // probed point is the button's.
    let veil = |style: &str| {
        format!(
            r#"<div style="position:absolute;background:rgba(0,0,0,.2);{style}"
            onclick="window.veilClicks=(window.veilClicks||0)+1"></div>"#
        )
    };
    let html = format!(
        r#"<!doctype html><title>hole</title><body style="margin:0">
        <button id="b" style="position:absolute;left:100px;top:100px;width:200px;height:100px"
          onclick="window.clicks=(window.clicks||0)+1">Go</button>{}{}{}{}"#,
        veil("left:100px;top:100px;width:200px;height:48px"),
        veil("left:100px;top:152px;width:200px;height:48px"),
        veil("left:100px;top:148px;width:98px;height:4px"),
        veil("left:202px;top:148px;width:98px;height:4px"),
    );
    let site = Site::serve(&[("/", &html)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    for _ in 0..8 {
        let h = obu.handle("#b");
        obu.ok("perform", json!({ "h": h, "action": "click", "args": {} }));
    }
    assert_eq!(obu.eval("window.veilClicks || 0"), json!(0));
    assert_eq!(obu.eval("window.clicks || 0"), json!(8));
}

#[test]
fn a_check_that_did_not_toggle_says_the_click_may_have_landed() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>stuck</title>
        <input id="c" type="checkbox" onclick="event.preventDefault();window.clicks=(window.clicks||0)+1">"#,
    )]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#c");
    let error = obu.err("perform", json!({ "h": h, "action": "check", "args": {} }));
    assert_eq!(data_code(&error), "NOT_TOGGLED", "{error}");
    assert_eq!(error["data"]["dispatched"], "unknown", "{error}");
    assert_eq!(obu.eval("window.clicks || 0"), json!(1));
}

#[test]
fn cancel_stops_press_sequentially_between_keys() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", r#"<!doctype html><title>t</title><input id="i">"#)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let h = obu.handle("#i");
    let typing = obu.send(
        "perform",
        json!({
            "h": h, "action": "pressSequentially",
            "args": { "text": "abcdefghij", "delay": 1000 },
        }),
    );
    std::thread::sleep(Duration::from_millis(1500));
    // A reload queued behind the typing gives up its wait for the tab.
    let reload = obu.send("navigate", json!({ "kind": "reload" }));
    std::thread::sleep(Duration::from_millis(300));
    obu.notify("$/cancelRequest", json!({ "id": reload }));
    let reply = obu.wait(reload, Duration::from_secs(5));
    assert_eq!(data_code(&reply["error"]), "CANCELLED", "{reply}");
    assert_eq!(reply["error"]["data"]["dispatched"], "no", "{reply}");
    let started = Instant::now();
    obu.notify("$/cancelRequest", json!({ "id": typing }));
    let reply = obu.wait(typing, Duration::from_secs(10));
    assert_eq!(data_code(&reply["error"]), "CANCELLED", "{reply}");
    assert_eq!(reply["error"]["data"]["dispatched"], "unknown", "{reply}");
    assert!(started.elapsed() < Duration::from_secs(2));
    let typed = obu.eval("document.getElementById('i').value");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(obu.eval("document.getElementById('i').value"), typed);
    assert!(typed.as_str().is_some_and(|t| t.len() < 10), "{typed}");
}

#[test]
fn a_locator_the_page_rejects_keeps_its_code() {
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", r#"<!doctype html><title>t</title><p>p</p>"#)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let error = obu.err(
        "observe",
        json!({ "expr": { "steps": [{ "k": "css", "selector": "p[[" }] }, "waitMs": 0 }),
    );
    assert_eq!(data_code(&error), "BAD_LOCATOR", "{error}");
}

#[cfg(unix)]
#[test]
fn logins_are_saved_after_the_first_tab_closed() {
    use std::os::unix::fs::PermissionsExt;
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[(
        "/",
        r#"<!doctype html><title>login</title>
        <script>document.cookie = "sid=kept; max-age=3600; path=/"</script>"#,
    )]);
    let wrapper = Scratch::new("wrapper");
    let script = wrapper.0.join("headless-browser");
    let real = find_browser().unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec '{}' --headless=new \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    drop(browser);
    let _slot = Slot::take();
    // A home that outlives obu: the logins are written as it shuts down.
    let home = Scratch::new("logins-home");
    {
        let obu = Obu::spawn(
            &[],
            &[
                ("CHROME_PATH", script.to_str().unwrap()),
                ("OBU_HOME", home.0.to_str().unwrap()),
            ],
        );
        obu.load_matcher();
        let start = active_ids(&tabs(&obu))[0].clone();
        let second = obu.ok("tabs.open", json!({}))["id"]
            .as_str()
            .unwrap()
            .to_string();
        obu.ok(
            "navigate",
            json!({ "tab": second, "kind": "goto", "url": site.url("/") }),
        );
        obu.ok("tabs.close", json!({ "id": start }));
        // Tabs still open from the tab that is left.
        obu.ok("tabs.open", json!({}));
    }
    let saved = std::fs::read_dir(&home.0)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("logins.json"))
        .chain([home.0.join("logins.json")])
        .find_map(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    assert!(saved.contains("kept"), "logins: {saved:?}");
}

#[cfg(unix)]
#[test]
fn screenshots_are_the_owners_alone() {
    use std::os::unix::fs::PermissionsExt;
    let Some(browser) = Browser::start() else {
        return;
    };
    let site = Site::serve(&[("/", r#"<!doctype html><title>t</title><p>p</p>"#)]);
    let obu = Obu::attached(&browser);
    obu.goto(&site.url("/"));
    let dir = Scratch::new("shots");
    let path = dir.0.join("page.png");
    obu.ok(
        "screenshot",
        json!({ "path": path.to_string_lossy(), "format": "png" }),
    );
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{mode:o}");
    let leftovers: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path() != path)
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
