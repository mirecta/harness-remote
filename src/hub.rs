//! Server side of the worker link: tracks connected workers (over a unix socket that
//! `ssh server harnessr worker-link` pipes into), forwards requests to them and fans
//! agent session events out to browsers.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::model::{AgentSession, Task};
use crate::notify;
use crate::store::Store;

/// Max agent sessions a worker runs on its own for ⚡ tasks.
const MAX_AUTO_SESSIONS: usize = 1;

struct Conn {
    id: u64,
    tx: mpsc::UnboundedSender<String>,
    projects: Vec<Value>,
    /// Local RDP port the worker can tunnel to (remote desktop), if it has one.
    rdp: Option<u16>,
    /// Home directory and user the worker runs as (for paths suggested on the web).
    home: String,
    user: String,
}

/// A raw byte stream from a worker (see `Hub::open_tunnel`): read half (with bytes already buffered) and write half.
pub struct Tunnel {
    pub rd: tokio::net::unix::OwnedReadHalf,
    pub wr: tokio::net::unix::OwnedWriteHalf,
    pub leftover: Vec<u8>,
}

#[derive(Default)]
struct Inner {
    workers: HashMap<String, Conn>,
    pending: HashMap<u64, (String, oneshot::Sender<Result<Value, String>>)>,
    next_id: u64,
    sessions: HashMap<String, broadcast::Sender<(i64, String)>>,
    tunnels: HashMap<String, oneshot::Sender<Tunnel>>,
}

pub struct Hub {
    pub store: Store,
    inner: Mutex<Inner>,
}

impl Hub {
    pub fn new(store: Store) -> Arc<Self> {
        Arc::new(Self { store, inner: Mutex::new(Inner::default()) })
    }

    pub fn socket_path(store: &Store) -> std::path::PathBuf {
        store.cfg.data_dir.join("worker.sock")
    }

    /// Accepts worker connections and runs the background loops.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        self.store.all_workers_offline().await?;
        let path = Self::socket_path(&self.store);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        let hub = self.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let hub = hub.clone();
                        tokio::spawn(async move {
                            if let Err(e) = hub.serve_conn(stream).await {
                                tracing::warn!("worker connection: {e:#}");
                            }
                        });
                    }
                    Err(e) => tracing::error!("worker socket accept: {e}"),
                }
            }
        });
        let hub = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                hub.heartbeat().await;
                if let Err(e) = hub.auto_tick().await {
                    tracing::warn!("auto tick: {e:#}");
                }
            }
        });
        tracing::info!("worker socket at {}", path.display());
        Ok(())
    }

    async fn serve_conn(self: &Arc<Self>, stream: UnixStream) -> Result<()> {
        let (rd, mut wr) = stream.into_split();
        let mut br = BufReader::new(rd);
        let mut first = String::new();
        tokio::time::timeout(Duration::from_secs(30), br.read_line(&mut first)).await??;
        if first.is_empty() {
            bail!("closed before hello");
        }
        let hello: Value = serde_json::from_str(first.trim_end())?;
        if hello["type"] == "rdp-connect" {
            // `harnessr rdp-connect <worker>` (run over SSH by `harnessr rdp`): splice it with a new desktop tunnel.
            let worker = hello["worker"].as_str().unwrap_or("").to_string();
            let t = match self.open_tunnel(&worker, "rdp").await {
                Ok(t) => t,
                Err(e) => {
                    let _ = wr.write_all(format!("ERR {e:#}\n").as_bytes()).await;
                    return Ok(());
                }
            };
            wr.write_all(b"OK\n").await?;
            tracing::info!("remote desktop to {worker} opened (rdp-connect)");
            let leftover = br.buffer().to_vec();
            let mut rd = br.into_inner();
            let Tunnel { rd: mut trd, wr: mut twr, leftover: tl } = t;
            if !leftover.is_empty() {
                twr.write_all(&leftover).await?;
            }
            if !tl.is_empty() {
                wr.write_all(&tl).await?;
            }
            tokio::select! {
                _ = tokio::io::copy(&mut rd, &mut twr) => {}
                _ = tokio::io::copy(&mut trd, &mut wr) => {}
            }
            return Ok(());
        }
        if hello["type"] == "stream" {
            // `harnessr stream <id>`: the worker's end of a tunnel the server asked for.
            let id = hello["id"].as_str().unwrap_or("").to_string();
            let waiter = self.inner.lock().unwrap().tunnels.remove(&id);
            let Some(waiter) = waiter else { bail!("unknown or expired stream {id}") };
            let leftover = br.buffer().to_vec();
            let _ = waiter.send(Tunnel { rd: br.into_inner(), wr, leftover });
            return Ok(());
        }
        let mut lines = br.lines();
        if hello["type"] != "hello" {
            bail!("expected hello, got {first}");
        }
        let name = hello["name"].as_str().filter(|n| !n.is_empty()).ok_or_else(|| anyhow!("hello without name"))?.to_string();
        let projects = hello["projects"].as_array().cloned().unwrap_or_default();
        let hostname = hello["hostname"].as_str().unwrap_or("").to_string();
        let version = hello["version"].as_str().unwrap_or("").to_string();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn_id = {
            let mut g = self.inner.lock().unwrap();
            g.next_id += 1;
            let id = g.next_id;
            let rdp = hello["rdp"].as_u64().and_then(|p| u16::try_from(p).ok());
            g.workers.insert(name.clone(), Conn {
                id,
                tx: tx.clone(),
                projects: projects.clone(),
                rdp,
                home: hello["home"].as_str().unwrap_or("").to_string(),
                user: hello["user"].as_str().unwrap_or("").to_string(),
            });
            id
        };
        self.store
            .worker_online(&name, hello["hostname"].as_str().unwrap_or(""), hello["version"].as_str().unwrap_or(""), &Value::Array(projects.clone()))
            .await?;
        tracing::info!("worker {name} connected ({} projects)", projects.len());

        // Tell the worker where to clone projects it does not have yet.
        let mut repos = serde_json::Map::new();
        for p in &projects {
            if let Some(slug) = p["slug"].as_str() {
                if let Ok(proj) = self.store.project(slug).await {
                    repos.insert(slug.into(), json!({"repo_url": proj.repo_url, "name": proj.name}));
                }
            }
        }
        let _ = tx.send(json!({"type": "welcome", "projects": repos}).to_string());

        // Sessions the server thinks are alive but the worker no longer has.
        let alive: Vec<String> = hello["sessions"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        for s in self.store.live_agent_sessions(Some(&name)).await? {
            if !alive.contains(&s.id) {
                self.session_event(&s.id, json!({"kind": "status", "status": "ended", "error": "worker restarted"})).await;
            }
        }

        let writer = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if wr.write_all(line.as_bytes()).await.is_err() || wr.write_all(b"\n").await.is_err() || wr.flush().await.is_err() {
                    break;
                }
            }
        });

        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            match msg["type"].as_str().unwrap_or("") {
                "response" => {
                    let id = msg["id"].as_u64().unwrap_or(0);
                    let waiter = self.inner.lock().unwrap().pending.remove(&id);
                    if let Some((_, w)) = waiter {
                        let r = if msg["ok"].as_bool().unwrap_or(false) { Ok(msg["data"].clone()) } else { Err(msg["error"].as_str().unwrap_or("worker error").to_string()) };
                        let _ = w.send(r);
                    }
                }
                "event" => {
                    if let Some(sid) = msg["session"].as_str() {
                        let hub = self.clone();
                        let (sid, ev) = (sid.to_string(), msg["event"].clone());
                        // Keep order: handle inline.
                        hub.session_event(&sid, ev).await;
                    }
                }
                "pong" => {
                    let _ = self.store.worker_seen(&name).await;
                }
                "projects" => {
                    // `harnessr init` on the worker registered a project.
                    let projects = msg["projects"].as_array().cloned().unwrap_or_default();
                    if let Some(c) = self.inner.lock().unwrap().workers.get_mut(&name) {
                        c.projects = projects.clone();
                    }
                    let _ = self.store.worker_online(&name, &hostname, &version, &Value::Array(projects)).await;
                    tracing::info!("worker {name}: projects updated");
                }
                _ => {}
            }
        }

        writer.abort();
        let still_current = {
            let mut g = self.inner.lock().unwrap();
            let current = g.workers.get(&name).map(|c| c.id) == Some(conn_id);
            if current {
                g.workers.remove(&name);
                let ids: Vec<u64> = g.pending.iter().filter(|(_, (w, _))| *w == name).map(|(id, _)| *id).collect();
                for id in ids {
                    if let Some((_, w)) = g.pending.remove(&id) {
                        let _ = w.send(Err("worker disconnected".into()));
                    }
                }
            }
            current
        };
        if still_current {
            self.store.worker_offline(&name).await?;
            tracing::info!("worker {name} disconnected");
        }
        Ok(())
    }

    async fn heartbeat(&self) {
        let names: Vec<String> = {
            let g = self.inner.lock().unwrap();
            for c in g.workers.values() {
                let _ = c.tx.send(r#"{"type":"ping"}"#.into());
            }
            g.workers.keys().cloned().collect()
        };
        for n in names {
            let _ = self.store.worker_seen(&n).await;
        }
    }

    pub fn is_online(&self, worker: &str) -> bool {
        self.inner.lock().unwrap().workers.contains_key(worker)
    }

    /// RDP port of an online worker that offers remote desktop.
    pub fn worker_rdp(&self, worker: &str) -> Option<u16> {
        self.inner.lock().unwrap().workers.get(worker).and_then(|c| c.rdp)
    }

    /// Asks a worker to open a raw byte tunnel to a local service ("rdp") and waits until it is connected.
    pub async fn open_tunnel(&self, worker: &str, target: &str) -> Result<Tunnel> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        self.inner.lock().unwrap().tunnels.insert(id.clone(), tx);
        let r = async {
            self.request(worker, "tunnel.open", json!({"id": id, "target": target}), Duration::from_secs(20)).await?;
            tokio::time::timeout(Duration::from_secs(20), rx)
                .await
                .map_err(|_| anyhow!("worker '{worker}' did not connect the tunnel in time"))?
                .map_err(|_| anyhow!("tunnel cancelled"))
        }
        .await;
        self.inner.lock().unwrap().tunnels.remove(&id);
        r
    }

    /// (home, user) of an online worker; empty strings for workers older than this feature.
    pub fn worker_account(&self, worker: &str) -> Option<(String, String)> {
        self.inner.lock().unwrap().workers.get(worker).map(|c| (c.home.clone(), c.user.clone()))
    }

    pub fn worker_has_project(&self, worker: &str, slug: &str) -> bool {
        self.inner.lock().unwrap().workers.get(worker).is_some_and(|c| c.projects.iter().any(|p| p["slug"] == slug))
    }

    /// Sends a request to a worker and waits for its response.
    pub async fn request(&self, worker: &str, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut g = self.inner.lock().unwrap();
            g.next_id += 1;
            let id = g.next_id;
            let conn = g.workers.get(worker).ok_or_else(|| anyhow!("worker '{worker}' is offline"))?;
            conn.tx
                .send(json!({"type": "request", "id": id, "method": method, "params": params}).to_string())
                .map_err(|_| anyhow!("worker '{worker}' is disconnecting"))?;
            g.pending.insert(id, (worker.to_string(), tx));
            id
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("worker '{worker}' went away")),
            Err(_) => {
                self.inner.lock().unwrap().pending.remove(&id);
                Err(anyhow!("worker '{worker}' did not answer within {}s", timeout.as_secs()))
            }
        }
    }

    // ------------------------------------------------------------- sessions

    pub fn subscribe(&self, session: &str) -> broadcast::Receiver<(i64, String)> {
        let mut g = self.inner.lock().unwrap();
        g.sessions.entry(session.to_string()).or_insert_with(|| broadcast::channel(1024).0).subscribe()
    }

    fn watchers(&self, session: &str) -> usize {
        self.inner.lock().unwrap().sessions.get(session).map(|s| s.receiver_count()).unwrap_or(0)
    }

    /// Persists an event, applies status side effects and broadcasts it.
    pub async fn session_event(self: &Arc<Self>, session: &str, ev: Value) {
        let seq = match self.store.add_session_event(session, &ev).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("session event for {session}: {e:#}");
                return;
            }
        };
        let kind = ev["kind"].as_str().unwrap_or("");
        match kind {
            "status" => {
                let _ = self
                    .store
                    .update_agent_session(session, ev["status"].as_str(), ev["cwd"].as_str(), ev["branch"].as_str(), ev["mode"].as_str(), ev["error"].as_str())
                    .await;
            }
            "update" if ev["update"]["sessionUpdate"] == "current_mode_update" => {
                let _ = self.store.update_agent_session(session, None, None, None, ev["update"]["currentModeId"].as_str(), None).await;
            }
            _ => {}
        }
        let sender = self.inner.lock().unwrap().sessions.get(session).cloned();
        if let Some(s) = sender {
            let _ = s.send((seq, ev.to_string()));
        }

        let Ok(sess) = self.store.agent_session(session).await else { return };
        if kind == "permission" && self.watchers(session) == 0 {
            let title = ev["toolCall"]["title"].as_str().unwrap_or("tool").to_string();
            notify::send(
                &self.store.cfg,
                &format!("Agent needs permission ({})", sess.worker),
                &format!("{}\n\n{title}", sess.title),
                &format!("{}/s/{}", self.store.cfg.base_url, sess.id),
            )
            .await;
        }
        if kind == "turn_end" && sess.auto {
            let hub = self.clone();
            tokio::spawn(async move { hub.finish_auto(sess).await });
        }
    }

    pub async fn start_session(
        self: &Arc<Self>,
        worker: &str,
        slug: &str,
        task: Option<&Task>,
        mode: &str,
        model: &str,
        worktree: bool,
        prompt: &str,
        auto: bool,
    ) -> Result<AgentSession> {
        if !self.is_online(worker) {
            bail!("worker '{worker}' is offline");
        }
        if !self.worker_has_project(worker, slug) {
            bail!("worker '{worker}' has no checkout of project '{slug}' (add it to its worker.toml)");
        }
        let project = self.store.project(slug).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let title = task.map(|t| format!("#{} {}", t.id, t.title)).unwrap_or_else(|| project.name.clone());
        let sess = self.store.create_agent_session(&id, worker, project.id, task.map(|t| t.id), &title, mode, auto).await?;
        let params = json!({
            "session_id": id,
            "project": slug,
            "task_id": task.map(|t| t.id),
            "branch": task.map(|t| crate::mcp::branch_name(t.id, &t.title)),
            "worktree": worktree && task.is_some(),
            "mode": mode,
            "model": model,
            "prompt": prompt,
        });
        let hub = self.clone();
        let worker = worker.to_string();
        tokio::spawn(async move {
            if let Err(e) = hub.request(&worker, "session.start", params, Duration::from_secs(300)).await {
                hub.session_event(&id, json!({"kind": "status", "status": "error", "error": format!("{e:#}")})).await;
            }
        });
        Ok(sess)
    }

    /// Forwards a browser action (prompt, permission, cancel, stop, mode) to the session's worker.
    pub async fn session_action(&self, session: &str, action: &str, mut params: Value) -> Result<Value> {
        let s = self.store.agent_session(session).await?;
        if matches!(s.status.as_str(), "ended" | "error") {
            bail!("session has ended");
        }
        params["session_id"] = json!(session);
        self.request(&s.worker, &format!("session.{action}"), params, Duration::from_secs(30)).await
    }

    /// A question was answered on the web: pass the answer to live sessions working on the task.
    pub async fn on_answer(&self, task_id: i64, question: &str, answer: &str) {
        let Ok(sessions) = self.store.agent_sessions(None, Some(task_id), 20).await else { return };
        for s in sessions.into_iter().filter(|s| !matches!(s.status.as_str(), "ended" | "error")) {
            let text = format!("The human answered your question on task #{task_id}.\n\nQ: {question}\nA: {answer}\n\nContinue.");
            let _ = self.session_action(&s.id, "prompt", json!({"text": text})).await;
        }
    }

    // ---------------------------------------------------------------- auto

    /// Starts sessions for ⚡ tasks on workers that opted in.
    async fn auto_tick(self: &Arc<Self>) -> Result<()> {
        let workers: Vec<(String, Vec<String>)> = {
            let g = self.inner.lock().unwrap();
            g.workers
                .iter()
                .map(|(n, c)| (n.clone(), c.projects.iter().filter(|p| p["auto"].as_bool() == Some(true)).filter_map(|p| p["slug"].as_str().map(String::from)).collect()))
                .filter(|(_, p): &(String, Vec<String>)| !p.is_empty())
                .collect()
        };
        for (worker, slugs) in workers {
            let running = self.store.live_agent_sessions(Some(&worker)).await?.into_iter().filter(|s| s.auto).count();
            if running >= MAX_AUTO_SESSIONS {
                continue;
            }
            for slug in slugs {
                let Ok(project) = self.store.project(&slug).await else { continue };
                if let Some(task) = self.store.claim_next(&project, &worker, true).await? {
                    let prompt = auto_prompt(&task, &slug);
                    match self.start_session(&worker, &slug, Some(&task), "acceptEdits", "", true, &prompt, true).await {
                        Ok(s) => tracing::info!("auto session {} on {worker} for #{}", s.id, task.id),
                        Err(e) => {
                            let _ = self.store.release(task.id, &worker, &format!("could not start agent: {e:#}")).await;
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// After an autonomous turn: stop the session unless it waits for an answer.
    async fn finish_auto(&self, sess: AgentSession) {
        let Some(task_id) = sess.task_id else { return };
        let Ok(task) = self.store.task(task_id).await else { return };
        if task.status == "blocked" {
            return; // waiting for the human; on_answer will continue it
        }
        if task.status == "in_progress" && task.assignee.as_deref() == Some(sess.worker.as_str()) {
            let _ = self.store.release(task_id, &sess.worker, "autonomous session ended without finishing").await;
        }
        let _ = self.session_action(&sess.id, "stop", json!({})).await;
    }
}

pub fn default_prompt(task: Option<&Task>, slug: &str) -> String {
    match task {
        Some(t) => format!(
            "Work on task #{id} \"{title}\" of project {slug}.\n\
             1. Call get_context(project=\"{slug}\") and get_task(task_id={id}); look at every image attachment with view_attachment.\n\
             2. claim_task(task_id={id}), then implement it. Follow the project memory. Post progress, check criteria, commit and link_commit.\n\
             3. For UI work upload screenshots before finishing.\n\
             4. If a product/design decision is unclear, ask_question.\n\
             5. When done: finish_task with a summary and how to verify, then write_handoff.",
            id = t.id,
            title = t.title
        ),
        None => format!("Call get_context(project=\"{slug}\") and give me a short overview of the project state, then wait for instructions."),
    }
}

fn auto_prompt(task: &Task, slug: &str) -> String {
    format!(
        "{}\n\nYou are running autonomously: nobody is watching live. Do not wait for answers — if blocked, ask_question, write_handoff and end your turn.",
        default_prompt(Some(task), slug)
    )
}

/// `harnessr rdp-connect <worker>`: asks the server for a desktop tunnel, then pipes raw bytes over stdin/stdout.
pub async fn rdp_connect(socket: &Path, worker: &str) -> Result<()> {
    let stream = UnixStream::connect(socket).await.map_err(|e| anyhow!("cannot reach harnessr server at {}: {e}", socket.display()))?;
    let (rd, mut wr) = stream.into_split();
    wr.write_all(format!("{}\n", json!({"type": "rdp-connect", "worker": worker})).as_bytes()).await?;
    let mut br = BufReader::new(rd);
    let mut status = String::new();
    br.read_line(&mut status).await?;
    if !status.starts_with("OK") {
        bail!("{}", status.trim_start_matches("ERR ").trim());
    }
    let mut stdout = tokio::io::stdout();
    let leftover = br.buffer().to_vec();
    if !leftover.is_empty() {
        stdout.write_all(&leftover).await?;
        stdout.flush().await?;
    }
    let mut rd = br.into_inner();
    let mut stdin = tokio::io::stdin();
    tokio::select! {
        r = tokio::io::copy(&mut stdin, &mut wr) => { r?; }
        r = async { let n = tokio::io::copy(&mut rd, &mut stdout).await; stdout.flush().await?; n } => { r?; }
    }
    Ok(())
}

/// `harnessr stream <id>`: announces the stream, then pipes raw bytes between stdin/stdout and the server.
pub async fn stream_link(socket: &Path, id: &str) -> Result<()> {
    let mut stream = UnixStream::connect(socket).await.map_err(|e| anyhow!("cannot reach harnessr server at {}: {e}", socket.display()))?;
    stream.write_all(format!("{}\n", json!({"type": "stream", "id": id})).as_bytes()).await?;
    let (mut rd, mut wr) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    tokio::select! {
        r = tokio::io::copy(&mut stdin, &mut wr) => { r?; }
        r = async { let n = tokio::io::copy(&mut rd, &mut stdout).await; stdout.flush().await?; n } => { r?; }
    }
    Ok(())
}

/// `harnessr worker-link`: pipes stdin/stdout to the server's worker socket (run over SSH).
pub async fn link(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket).await.map_err(|e| anyhow!("cannot reach harnessr server at {}: {e}", socket.display()))?;
    let (mut rd, mut wr) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    tokio::select! {
        r = tokio::io::copy(&mut stdin, &mut wr) => { r?; }
        r = async { let n = tokio::io::copy(&mut rd, &mut stdout).await; stdout.flush().await?; n } => { r?; }
    }
    Ok(())
}
