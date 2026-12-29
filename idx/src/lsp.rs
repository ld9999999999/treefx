//! A small Language Server Protocol client: enough to start a server, open a file
//! and ask where a name is defined. Nothing else of the protocol is used.
//!
//! The server is a child process in its own process group, so it and anything it
//! starts (`dotnet`, build tools) can be killed together. Its memory is watched by
//! the caller through `rss_kb`.

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, RecvTimeoutError, unbounded};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

/// The server that is started for a language when none is configured.
pub fn default_command(lang: &str) -> Option<Vec<String>> {
    let c: &[&str] = match lang {
        "csharp" => &["csharp-ls"],
        "rust" => &["rust-analyzer"],
        "c" => &["clangd", "--background-index=false"],
        "odin" => &["ols"],
        _ => return None,
    };
    Some(c.iter().map(|s| s.to_string()).collect())
}

pub fn language_id(lang: &str) -> &'static str {
    match lang {
        "csharp" => "csharp",
        "rust" => "rust",
        "c" => "c",
        "odin" => "odin",
        _ => "plaintext",
    }
}

/// An error reply of the server.
#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "language server error {}: {}", self.code, self.message)
    }
}
impl std::error::Error for RpcError {}

/// The server is still loading (`ContentModified`, `ServerCancelled`, `ServerNotInitialized`).
fn is_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<RpcError>().map_or(false, |r| matches!(r.code, -32801 | -32802 | -32002))
}

/// What the server said a name refers to.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// A definition inside the repository: path relative to its root, 1-based line.
    Repo { path: String, line: u32 },
    /// A definition elsewhere (a library, generated metadata).
    External,
    /// The server does not know.
    Unknown,
}

pub struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next: i64,
    root: PathBuf,
    pub cmd: Vec<String>,
    /// The last output of the server's stderr, for error messages.
    errs: Arc<Mutex<String>>,
    /// The server (with its children) is killed if it grows past this many KiB while we wait for it; 0: no limit.
    mem_cap_kb: u64,
}

impl Client {
    /// Start `cmd` in `root` and run the initialize handshake within `init_timeout`.
    pub fn start(cmd: &[String], root: &Path, init_timeout: Duration, mem_cap_kb: u64) -> Result<Client> {
        let Some((prog, args)) = cmd.split_first() else { bail!("empty language server command") };
        let mut child = Command::new(prog)
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| anyhow!("cannot start {prog}: {e}"))?;
        // If tfx dies without cleaning up (kill -9), the server must not live on with its
        // memory: a watchdog outside the server's group kills the group once tfx is gone.
        if let Ok(mut wd) = Command::new("sh")
            .arg("-c")
            .arg("while kill -0 \"$0\" 2>/dev/null && kill -0 -- \"-$1\" 2>/dev/null; do sleep 3; done; kill -9 -- \"-$1\" 2>/dev/null")
            .arg(std::process::id().to_string())
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
        {
            let _ = std::thread::Builder::new().name("lsp-watchdog".into()).spawn(move || {
                let _ = wd.wait();
            });
        }
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let errs = Arc::new(Mutex::new(String::new()));
        if let Some(se) = child.stderr.take() {
            let errs = errs.clone();
            std::thread::Builder::new().name("lsp-stderr".into()).spawn(move || {
                for line in BufReader::new(se).lines().map_while(|l| l.ok()) {
                    let mut g = errs.lock().unwrap();
                    g.push_str(&line);
                    g.push('\n');
                    if g.len() > 2000 {
                        let cut = g.len() - 1500;
                        let cut = (cut..g.len()).find(|&i| g.is_char_boundary(i)).unwrap_or(g.len());
                        *g = g[cut..].to_string();
                    }
                }
            })?;
        }
        let (tx, rx) = unbounded();
        std::thread::Builder::new().name("lsp-reader".into()).spawn(move || read_loop(stdout, tx))?;
        let mut c = Client { child, stdin, rx, next: 1, root: root.to_path_buf(), cmd: cmd.to_vec(), errs, mem_cap_kb };
        let uri = file_uri(root);
        let init = json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()}],
            "capabilities": {
                "workspace": {"configuration": true, "workspaceFolders": true},
                "textDocument": {"definition": {"linkSupport": true}, "hover": {"contentFormat": ["markdown", "plaintext"]}, "synchronization": {"didSave": false}},
                "window": {"workDoneProgress": true},
                "experimental": {"serverStatusNotification": true}
            },
            "clientInfo": {"name": "tfx"}
        });
        c.request("initialize", init, init_timeout)?;
        c.notify("initialized", json!({}))?;
        Ok(c)
    }

    fn send(&mut self, v: Value) -> Result<()> {
        let body = serde_json::to_vec(&v)?;
        self.stdin.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())?;
        self.stdin.write_all(&body)?;
        self.stdin.flush()?;
        Ok(())
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Send a request and wait for its reply. Requests the server makes in the
    /// meantime (configuration, capability registration, progress) get an empty answer.
    pub fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let end = Instant::now() + timeout;
        loop {
            // Wait in slices so the memory cap holds while the server loads a big project.
            let left = end.saturating_duration_since(Instant::now());
            let msg = match self.rx.recv_timeout(left.min(Duration::from_secs(1))) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    if self.mem_cap_kb > 0 && self.rss_kb() > self.mem_cap_kb {
                        bail!("the language server passed the memory cap ({} MB) while it was working", self.mem_cap_kb / 1024);
                    }
                    if Instant::now() >= end {
                        bail!("{method} timed out after {}s", timeout.as_secs());
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Give the stderr reader a moment to collect the last words.
                    std::thread::sleep(Duration::from_millis(100));
                    let tail = self.errs.lock().unwrap().trim().to_string();
                    let tail: String = tail.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ");
                    bail!("the language server exited{}", if tail.is_empty() { String::new() } else { format!(": {tail}") })
                }
            };
            match (msg.get("id"), msg.get("method").and_then(|m| m.as_str())) {
                (Some(_), Some(_)) => self.answer_server_request(&msg)?,
                (Some(rid), None) if rid.as_i64() == Some(id) => {
                    if let Some(e) = msg.get("error") {
                        return Err(anyhow::Error::new(RpcError {
                            code: e["code"].as_i64().unwrap_or(0),
                            message: e["message"].as_str().unwrap_or("").to_string(),
                        }));
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
                _ => {} // a notification, or a reply to something we stopped waiting for
            }
        }
    }

    /// A request the server makes of us (configuration, capability registration, progress
    /// creation) gets an empty answer.
    fn answer_server_request(&mut self, msg: &Value) -> Result<()> {
        let Some(rid) = msg.get("id") else { return Ok(()) };
        let result = if msg.get("method").and_then(|m| m.as_str()) == Some("workspace/configuration") {
            let n = msg["params"]["items"].as_array().map_or(0, |a| a.len());
            Value::Array(vec![Value::Null; n])
        } else {
            Value::Null
        };
        self.send(json!({"jsonrpc": "2.0", "id": rid, "result": result}))
    }

    /// Wait until the server has finished loading the project, as far as it says so: it
    /// reports progress (`$/progress`) or, for rust-analyzer, `experimental/serverStatus`.
    /// Some servers answer "nothing found" while loading instead of "busy"; asking before
    /// this point gives wrong answers. A server that reports nothing is waited for briefly.
    /// Returns when it looks ready or after `max`.
    pub fn wait_ready(&mut self, max: Duration) -> Result<()> {
        let t0 = Instant::now();
        let mut active: std::collections::HashSet<String> = Default::default();
        let (mut began, mut quiescent) = (false, false);
        let mut last = Instant::now();
        loop {
            let slice = max.saturating_sub(t0.elapsed()).min(Duration::from_millis(500));
            match self.rx.recv_timeout(slice) {
                Ok(msg) => {
                    match (msg.get("id").is_some(), msg.get("method").and_then(|m| m.as_str())) {
                        (true, Some(_)) => self.answer_server_request(&msg)?,
                        (false, Some("$/progress")) => {
                            let tok = msg["params"]["token"].to_string();
                            match msg["params"]["value"]["kind"].as_str() {
                                Some("begin") => {
                                    active.insert(tok);
                                    began = true;
                                }
                                Some("end") => {
                                    active.remove(&tok);
                                }
                                _ => {}
                            }
                            last = Instant::now();
                        }
                        (false, Some("experimental/serverStatus")) => {
                            quiescent = msg["params"]["quiescent"].as_bool().unwrap_or(false);
                            last = Instant::now();
                        }
                        _ => {}
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("the language server exited while loading"),
            }
            if self.mem_cap_kb > 0 && self.rss_kb() > self.mem_cap_kb {
                bail!("the language server passed the memory cap ({} MB) while it was working", self.mem_cap_kb / 1024);
            }
            let el = t0.elapsed();
            if el >= max {
                return Ok(());
            }
            let quiet = active.is_empty() && last.elapsed() >= Duration::from_millis(1500);
            if (began || quiescent) && quiet && el >= Duration::from_secs(2) {
                return Ok(());
            }
            if !began && !quiescent && el >= Duration::from_secs(4) {
                return Ok(()); // it never said it was working
            }
        }
    }

    pub fn did_open(&mut self, path: &Path, lang: &str, text: &str) -> Result<()> {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": file_uri(path), "languageId": language_id(lang), "version": 1, "text": text}}),
        )
    }

    pub fn did_close(&mut self, path: &Path) -> Result<()> {
        self.notify("textDocument/didClose", json!({"textDocument": {"uri": file_uri(path)}}))
    }

    /// Where the name at `line` (0-based) and `character` (UTF-16 units) is defined.
    /// A server that is still loading is asked again until `patience` runs out.
    pub fn definition(&mut self, path: &Path, line: u32, character: u32, per_request: Duration, patience: Duration) -> Result<Answer> {
        let params = json!({"textDocument": {"uri": file_uri(path)}, "position": {"line": line, "character": character}});
        let end = Instant::now() + patience;
        loop {
            match self.request("textDocument/definition", params.clone(), per_request) {
                Ok(v) => return Ok(self.answer(&v)),
                Err(e) if is_busy(&e) && Instant::now() < end => std::thread::sleep(Duration::from_millis(400)),
                Err(e) => return Err(e),
            }
        }
    }

    /// The documentation the server has for the name at `line` (0-based) and `character`
    /// (UTF-16 units): its signature and doc comment, as Markdown or plain text.
    pub fn hover(&mut self, path: &Path, line: u32, character: u32, per_request: Duration, patience: Duration) -> Result<Option<String>> {
        let params = json!({"textDocument": {"uri": file_uri(path)}, "position": {"line": line, "character": character}});
        let end = Instant::now() + patience;
        loop {
            match self.request("textDocument/hover", params.clone(), per_request) {
                Ok(v) => return Ok(hover_text(&v)),
                Err(e) if is_busy(&e) && Instant::now() < end => std::thread::sleep(Duration::from_millis(400)),
                Err(e) => return Err(e),
            }
        }
    }

    fn answer(&self, v: &Value) -> Answer {
        let first = match v {
            Value::Array(a) => a.first(),
            Value::Object(_) => Some(v),
            _ => None,
        };
        let Some(loc) = first else { return Answer::Unknown };
        let uri = loc.get("uri").or_else(|| loc.get("targetUri")).and_then(|u| u.as_str());
        let range = loc.get("targetSelectionRange").or_else(|| loc.get("range"));
        let (Some(uri), Some(line)) = (uri, range.and_then(|r| r["start"]["line"].as_u64())) else { return Answer::Unknown };
        match uri_path(uri) {
            Some(p) => match p.strip_prefix(&self.root) {
                Ok(rel) => Answer::Repo { path: rel.to_string_lossy().to_string(), line: line as u32 + 1 },
                Err(_) => Answer::External,
            },
            None => Answer::External, // `csharp:/metadata/...` and the like
        }
    }

    /// Resident memory of the server and everything it started, in KiB.
    pub fn rss_kb(&self) -> u64 {
        tree_rss_kb(self.child.id())
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // The group leader is the child: kill the whole group.
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

/// The text of a hover reply: `contents` is a string, a `{language, value}`, a `{kind, value}`
/// or a list of those.
fn hover_text(v: &Value) -> Option<String> {
    fn one(c: &Value) -> Option<String> {
        match c {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => {
                let val = o.get("value")?.as_str()?;
                match o.get("language").and_then(|l| l.as_str()) {
                    Some(l) => Some(format!("```{l}\n{val}\n```")),
                    None => Some(val.to_string()),
                }
            }
            _ => None,
        }
    }
    let c = v.get("contents")?;
    let t = match c {
        Value::Array(a) => a.iter().filter_map(one).collect::<Vec<_>>().join("\n\n"),
        other => one(other)?,
    };
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn read_loop(out: impl Read, tx: crossbeam_channel::Sender<Value>) {
    let mut r = BufReader::new(out);
    loop {
        let mut len = None;
        loop {
            let mut line = String::new();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(n) = len else { continue };
        let mut body = vec![0u8; n];
        if r.read_exact(&mut body).is_err() {
            return;
        }
        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
            if tx.send(v).is_err() {
                return;
            }
        }
    }
}

/// `/proc` walk: the process, its threads' children, recursively.
fn tree_rss_kb(pid: u32) -> u64 {
    let own = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()))
        .unwrap_or(0);
    let mut kids = 0;
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            if let Ok(s) = std::fs::read_to_string(t.path().join("children")) {
                for k in s.split_whitespace().filter_map(|k| k.parse::<u32>().ok()) {
                    kids += tree_rss_kb(k);
                }
            }
        }
    }
    own + kids
}

pub fn file_uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => s.push(b as char),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

/// The path of a `file://` URI; None for any other scheme.
pub fn uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let b = rest.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).to_string()))
}

/// UTF-16 code units in the first `byte_col` bytes of `line`: the column unit of the protocol.
pub fn utf16_col(line: &str, byte_col: usize) -> u32 {
    let end = byte_col.min(line.len());
    let end = (0..=end).rev().find(|&i| line.is_char_boundary(i)).unwrap_or(0);
    line[..end].encode_utf16().count() as u32
}
