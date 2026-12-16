//! Minimal ACP (Agent Client Protocol) client: runs an agent adapter such as
//! `claude-agent-acp` as a child process and talks JSON-RPC over its stdio.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

pub type Events = mpsc::UnboundedSender<Value>;

pub struct Acp {
    stdin: tokio::sync::Mutex<ChildStdin>,
    child: tokio::sync::Mutex<Child>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, Value>>>>,
    /// Permission requests waiting for the human: our key → JSON-RPC id of the agent's request.
    permissions: Mutex<HashMap<String, Value>>,
    /// Forms for the human (AskUserQuestion with one or more questions): our key → JSON-RPC id.
    elicitations: Mutex<HashMap<String, Value>>,
    next_id: AtomicI64,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    events: Events,
    /// The adapter leads its own process group, which `claude` and the commands it runs inherit.
    pgid: Option<u32>,
}

impl Acp {
    /// `claude`: the Claude Code binary the adapter should run (None = its own).
    pub async fn spawn(cmd: &[String], claude: Option<&Path>, cwd: &Path, events: Events) -> Result<Arc<Self>> {
        let (prog, args) = cmd.split_first().ok_or_else(|| anyhow!("empty ACP command"))?;
        let mut command = Command::new(prog);
        // A worker started from inside another Claude Code session must not leak its
        // session variables into the agent (it would refuse to start / attach to the parent).
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy();
            if k == "CLAUDECODE" || k == "AI_AGENT" || k.starts_with("CLAUDE_CODE_") || k == "CLAUDE_PID" || k == "CLAUDE_AGENT_SDK_VERSION" || k == "CLAUDE_EFFORT" {
                command.env_remove(k.as_ref());
            }
        }
        if let Some(bin) = claude {
            command.env("CLAUDE_CODE_EXECUTABLE", bin);
        }
        let mut child = command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Own process group: stopping a session must also stop `claude` and whatever it is running,
            // not only the adapter (an orphaned agent once kept working on a task after it was stopped).
            .process_group(0)
            .spawn()
            .map_err(|e| anyhow!("cannot start agent '{}': {e}", cmd.join(" ")))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let pgid = child.id();
        let acp = Arc::new(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            child: tokio::sync::Mutex::new(child),
            pending: Mutex::new(HashMap::new()),
            permissions: Mutex::new(HashMap::new()),
            elicitations: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            events,
            pgid,
        });

        let tail = acp.stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!("agent stderr: {l}");
                let mut t = tail.lock().unwrap();
                t.push_back(l);
                if t.len() > 40 {
                    t.pop_front();
                }
            }
        });

        let me = acp.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                me.dispatch(msg).await;
            }
            // Agent process is gone: take down anything it left running.
            if let Some(g) = me.pgid {
                kill_tree(g).await;
            }
            for (_, w) in me.pending.lock().unwrap().drain() {
                let _ = w.send(Err(json!({"message": "agent process exited"})));
            }
            let _ = me.events.send(json!({"kind": "status", "status": "ended", "error": me.stderr_tail()}));
        });
        Ok(acp)
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().unwrap().iter().rev().take(8).rev().cloned().collect::<Vec<_>>().join("\n")
    }

    async fn dispatch(&self, msg: Value) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        match (method, id) {
            // Response to one of our requests.
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else { return };
                if let Some(w) = self.pending.lock().unwrap().remove(&id) {
                    let r = match msg.get("error") {
                        Some(e) => Err(e.clone()),
                        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = w.send(r);
                }
            }
            // Notification.
            (Some("session/update"), None) => {
                let update = msg["params"]["update"].clone();
                // We echo user prompts ourselves.
                if update["sessionUpdate"] != "user_message_chunk" {
                    let _ = self.events.send(json!({"kind": "update", "update": update}));
                }
            }
            (Some(_), None) => {}
            // Request from the agent.
            (Some(m), Some(id)) => match m {
                "session/request_permission" => {
                    let key = uuid::Uuid::new_v4().to_string();
                    self.permissions.lock().unwrap().insert(key.clone(), id);
                    let p = &msg["params"];
                    let _ = self.events.send(json!({"kind": "permission", "request_id": key, "toolCall": p["toolCall"], "options": p["options"]}));
                }
                "elicitation/create" => {
                    let key = uuid::Uuid::new_v4().to_string();
                    self.elicitations.lock().unwrap().insert(key.clone(), id);
                    let p = &msg["params"];
                    let _ = self.events.send(json!({"kind": "elicitation", "request_id": key, "mode": p["mode"], "message": p["message"],
                        "schema": p["requestedSchema"], "url": p["url"], "toolCallId": p["toolCallId"]}));
                }
                _ => {
                    let _ = self.write(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("client does not support {m}")}})).await;
                }
            },
            (None, None) => {}
        }
    }

    async fn write(&self, v: &Value) -> Result<()> {
        let mut s = serde_json::to_string(v)?;
        s.push('\n');
        let mut w = self.stdin.lock().await;
        w.write_all(s.as_bytes()).await?;
        w.flush().await?;
        Ok(())
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        match rx.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                let msg = e["message"].as_str().unwrap_or("agent error");
                let data = e.get("data").map(|d| format!(" ({d})")).unwrap_or_default();
                let tail = self.stderr_tail();
                bail!("{method}: {msg}{data}{}", if tail.is_empty() { String::new() } else { format!("\n{tail}") })
            }
            Err(_) => bail!("{method}: agent process exited\n{}", self.stderr_tail()),
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    /// Answers a permission request with the chosen option (None = cancelled).
    pub async fn resolve_permission(&self, key: &str, option: Option<&str>) -> Result<()> {
        let id = self.permissions.lock().unwrap().remove(key).ok_or_else(|| anyhow!("permission request is no longer pending"))?;
        let outcome = match option {
            Some(o) => json!({"outcome": "selected", "optionId": o}),
            None => json!({"outcome": "cancelled"}),
        };
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})).await?;
        let _ = self.events.send(json!({"kind": "permission_resolved", "request_id": key, "optionId": option}));
        Ok(())
    }

    /// Answers a form: `response` is `{"action": "accept", "content": {…}}`, `{"action": "decline"}` or `{"action": "cancel"}`.
    pub async fn resolve_elicitation(&self, key: &str, response: Value) -> Result<()> {
        let id = self.elicitations.lock().unwrap().remove(key).ok_or_else(|| anyhow!("question is no longer pending"))?;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": response})).await?;
        let _ = self.events.send(json!({"kind": "elicitation_resolved", "request_id": key, "response": response}));
        Ok(())
    }

    pub async fn cancel_permissions(&self) {
        let keys: Vec<String> = self.permissions.lock().unwrap().keys().cloned().collect();
        for k in keys {
            let _ = self.resolve_permission(&k, None).await;
        }
        let keys: Vec<String> = self.elicitations.lock().unwrap().keys().cloned().collect();
        for k in keys {
            let _ = self.resolve_elicitation(&k, json!({"action": "cancel"})).await;
        }
    }

    pub async fn kill(&self) {
        if let Some(g) = self.pgid {
            kill_tree(g).await;
        }
        let _ = self.child.lock().await.kill().await;
    }
}

/// Stops a process group and every descendant of its leader (also ones that started their own group or session):
/// SIGTERM, then SIGKILL for whatever is left after two seconds.
async fn kill_tree(pgid: u32) {
    let pids = descendants(pgid);
    let signal = |sig: &str, pids: &[u32]| {
        let mut args = vec![sig.to_string(), "--".to_string(), format!("-{pgid}")];
        args.extend(pids.iter().map(|p| p.to_string()));
        let _ = std::process::Command::new("kill").args(&args).stdout(Stdio::null()).stderr(Stdio::null()).status();
    };
    signal("-TERM", &pids);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    signal("-KILL", &pids);
}

/// All descendants of `root` (from /proc; empty where there is no /proc).
fn descendants(root: u32) -> Vec<u32> {
    let mut parent: Vec<(u32, u32)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            // "pid (comm) state ppid …" — comm may contain spaces, so split after the last ')'.
            let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
            if let Some(ppid) = rest.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) {
                parent.push((pid, ppid));
            }
        }
    }
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for (c, _) in parent.iter().filter(|(_, pp)| *pp == p) {
            out.push(*c);
            frontier.push(*c);
        }
    }
    out
}
