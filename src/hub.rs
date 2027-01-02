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
    /// Dispatcher sessions: last project event each has been told about.
    dispatch: HashMap<String, i64>,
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
                if let Err(e) = hub.autopilot_tick().await {
                    tracing::warn!("autopilot: {e:#}");
                }
            }
        });
        let hub = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if let Err(e) = hub.dispatch_tick().await {
                    tracing::warn!("dispatch tick: {e:#}");
                }
            }
        });
        let hub = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5 * 60)).await;
            loop {
                hub.cleanup_tick().await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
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
        if hello["type"] == "control" {
            // `harnessr mcp` (another process) asking for things only the server can do: start / steer agents.
            let r = self.control(hello["agent"].as_str().unwrap_or("agent"), hello["op"].as_str().unwrap_or(""), &hello["args"]).await;
            let line = match r {
                Ok(v) => json!({"ok": true, "result": v}),
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            };
            wr.write_all(format!("{line}\n").as_bytes()).await?;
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
        // A newer build of the same binary for the worker to take (older workers ignore it).
        let mut welcome = json!({"type": "welcome", "projects": repos});
        let worker_build = hello["build"].as_u64().unwrap_or(0);
        if worker_build > 0 && worker_build < crate::selfupdate::build() && hello["platform"].as_str() == Some(crate::selfupdate::platform().as_str()) {
            if let Ok(sha) = crate::selfupdate::exe_sha() {
                welcome["update"] = json!({"build": crate::selfupdate::build(), "sha": sha});
                tracing::info!("worker {name} runs an older build: offering the update");
            }
        }
        let _ = tx.send(welcome.to_string());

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
                "claude" => {
                    let _ = self.store.worker_claude(&name, &msg["info"]).await;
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
        if let Err(e) = self.store.track_request(session, &ev).await {
            tracing::warn!("request of session {session}: {e:#}");
        }
        let kind = ev["kind"].as_str().unwrap_or("");
        match kind {
            // An ended session stays ended: a killed agent's last turn may still report "idle" afterwards.
            "status" if ev["status"] != "ended" && ev["status"] != "error"
                && self.store.agent_session(session).await.is_ok_and(|s| matches!(s.status.as_str(), "ended" | "error")) => {}
            "status" => {
                let _ = self
                    .store
                    .update_agent_session(session, ev["status"].as_str(), ev["cwd"].as_str(), ev["branch"].as_str(), ev["mode"].as_str(), ev["error"].as_str())
                    .await;
            }
            "inbox_delivered" => {
                let ids: Vec<i64> = ev["ids"].as_array().map(|a| a.iter().filter_map(|i| i.as_i64()).collect()).unwrap_or_default();
                let _ = self.store.inbox_delivered(&ids, ev["via"].as_str().unwrap_or("hook")).await;
            }
            "update" if ev["update"]["sessionUpdate"] == "current_mode_update" => {
                let _ = self.store.update_agent_session(session, None, None, None, ev["update"]["currentModeId"].as_str(), None).await;
            }
            "update" => {
                if let Some(id) = claimed_task(&ev["update"]) {
                    self.follow_claim(session, id).await;
                }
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
        if kind == "elicitation" && self.watchers(session) == 0 {
            notify::send(
                &self.store.cfg,
                &format!("Claude asks ({})", sess.worker),
                &format!("{}\n\n{}", sess.title, ev["message"].as_str().unwrap_or("")),
                &format!("{}/s/{}", self.store.cfg.base_url, sess.id),
            )
            .await;
        }
        if kind == "turn_end" && sess.auto {
            let hub = self.clone();
            tokio::spawn(async move { hub.finish_auto(sess).await });
        }
    }

    /// The session's agent claimed a task: if it is another one than before, the session moves to it.
    async fn follow_claim(self: &Arc<Self>, session: &str, task_id: i64) {
        let (Ok(s), Ok(task)) = (self.store.agent_session(session).await, self.store.task(task_id).await) else { return };
        // Trust the board, not the transcript: the claim must really be held by this machine.
        let held = task.status == "in_progress" && task.assignee.as_deref() == Some(s.worker.as_str());
        if s.task_id == Some(task_id) || s.project_id != task.project_id || s.role == "dispatcher" || !held {
            return;
        }
        if let Err(e) = self.move_session(session, &task).await {
            tracing::warn!("session {session} to #{task_id}: {e:#}");
        }
    }

    async fn move_session(&self, session: &str, task: &Task) -> Result<()> {
        self.store.move_agent_session(session, task).await?;
        let ev = json!({"kind": "task", "task_id": task.id, "title": crate::store::session_title(task)});
        if let Ok(seq) = self.store.add_session_event(session, &ev).await {
            if let Some(tx) = self.inner.lock().unwrap().sessions.get(session).cloned() {
                let _ = tx.send((seq, ev.to_string()));
            }
        }
        Ok(())
    }

    /// `worktree` = the task whose worktree to work in (normally `task` itself); None = the main checkout.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_session(
        self: &Arc<Self>,
        worker: &str,
        slug: &str,
        task: Option<&Task>,
        mode: &str,
        model: &str,
        worktree: Option<i64>,
        prompt: &str,
        auto: bool,
        role: &str,
        started_by: &str,
    ) -> Result<AgentSession> {
        if !self.is_online(worker) {
            bail!("worker '{worker}' is offline");
        }
        if !self.worker_has_project(worker, slug) {
            bail!("worker '{worker}' has no checkout of project '{slug}' (add it to its worker.toml)");
        }
        let project = self.store.project(slug).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let title = task.map(crate::store::session_title).unwrap_or_else(|| project.name.clone());
        let title = if role == "dispatcher" { format!("🧭 {title}") } else { title };
        let sess = self.store.create_agent_session(&id, worker, project.id, task.map(|t| t.id), &title, mode, auto, role, started_by).await?;
        if role == "dispatcher" {
            let last = self.store.max_event_id().await?;
            self.inner.lock().unwrap().dispatch.insert(id.clone(), last);
        }
        let params = json!({
            "session_id": id,
            "project": slug,
            // The worker only uses it to find the worktree.
            "task_id": worktree.or(task.map(|t| t.id)),
            "branch": task.map(|t| crate::mcp::branch_name(t.id, &t.title)),
            "worktree": worktree.is_some(),
            "mode": mode,
            "model": model,
            "prompt": prompt,
            "role": role,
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

    /// Live sessions of a project that can be given another task, the free ones first. `busy_on` = the task such
    /// an agent has to finish before.
    pub async fn takers(&self, project_id: i64) -> Result<Vec<Value>> {
        let mut out = vec![];
        for s in self.store.live_agent_sessions(None).await? {
            if s.project_id != project_id || s.role == "dispatcher" || s.status == "starting" || !self.is_online(&s.worker) {
                continue;
            }
            let busy_on = self.unfinished_task(&s).await;
            out.push(json!({"id": s.id, "worker": s.worker, "title": s.title, "status": s.status, "waiting": s.waiting, "updated_at": s.updated_at, "busy_on": busy_on}));
        }
        out.sort_by_key(|v| (!v["busy_on"].is_null(), v["status"] == "running", std::cmp::Reverse(v["updated_at"].as_str().unwrap_or("").to_string())));
        Ok(out)
    }

    /// The task the session's agent still has in progress.
    async fn unfinished_task(&self, s: &AgentSession) -> Option<i64> {
        let t = self.store.task(s.task_id?).await.ok()?;
        (matches!(t.status.as_str(), "in_progress" | "blocked") && t.assignee.as_deref() == Some(s.worker.as_str())).then_some(t.id)
    }

    /// The human gives a task nobody has to an agent that is already running, so it keeps what it learned on earlier tasks.
    pub async fn hand_over(&self, task_id: i64, session: &str, note: &str) -> Result<()> {
        use crate::i18n::t;
        let task = self.store.task(task_id).await?;
        let s = self.store.agent_session(session).await?;
        if matches!(s.status.as_str(), "ended" | "error" | "starting") || !self.is_online(&s.worker) {
            bail!("{}", t("give.gone"));
        }
        if !task.is_free() || s.project_id != task.project_id || s.role == "dispatcher" {
            bail!("{}", t("give.not_todo"));
        }
        let busy_on = self.unfinished_task(&s).await;
        // Held for this agent, so nobody else takes it meanwhile.
        self.store.claim(task.id, &s.worker).await?;
        // An autonomous session would be stopped when the turn it is in ends.
        self.store.set_session_auto(session, false).await?;
        let res = match self.send_to_session(session, "human", &hand_over_prompt(&task, busy_on, note), false).await {
            // A busy one moves to the task when it claims it.
            Ok(_) if busy_on.is_none() => self.move_session(session, &task).await,
            r => r.map(|_| ()),
        };
        if let Err(e) = res {
            let _ = self.store.set_session_auto(session, s.auto).await;
            let _ = self.store.release(task.id, &s.worker, &format!("could not be handed to the agent: {e:#}")).await;
            return Err(e);
        }
        let mut text = format!("🤝 {} [{}](/s/{})", t("give.told"), s.worker, s.id);
        if let Some(b) = busy_on {
            text.push_str(&format!(" ({} #{b})", t("give.after")));
        }
        if !note.trim().is_empty() {
            text.push_str(&format!("\n\n{}", note.trim()));
        }
        self.store.event(Some(task.project_id), Some(task.id), "comment", "system", &text, json!({"handed": session})).await?;
        Ok(())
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
        let Ok(sessions) = self.store.live_sessions_for_task(task_id).await else { return };
        for s in sessions {
            let text = format!("The human answered your question on task #{task_id}.\n\nQ: {question}\nA: {answer}\n\nContinue.");
            let _ = self.send_to_session(&s.id, "human", &text, false).await;
        }
    }

    // ----------------------------------------------------------------- inbox

    /// Gives a live session a message. Without `interrupt` it does not stop the agent: a busy agent gets it at
    /// its next tool call (Claude Code hook), an idle one as a new prompt.
    pub async fn send_to_session(&self, session: &str, author: &str, text: &str, interrupt: bool) -> Result<Value> {
        let s = self.store.agent_session(session).await?;
        if matches!(s.status.as_str(), "ended" | "error") {
            bail!("session {session} has ended");
        }
        let msg = self.store.inbox_add(Some(session), s.task_id, author, text).await?;
        let ev = json!({"kind": "inbox", "id": msg.id, "author": author, "text": text, "interrupt": interrupt});
        if let Ok(seq) = self.store.add_session_event(session, &ev).await {
            if let Some(tx) = self.inner.lock().unwrap().sessions.get(session).cloned() {
                let _ = tx.send((seq, ev.to_string()));
            }
        }
        let params = json!({"session_id": session, "id": msg.id, "author": author, "text": text, "interrupt": interrupt});
        let r = self.request(&s.worker, "session.inbox", params, Duration::from_secs(30)).await?;
        Ok(json!({"message_id": msg.id, "delivery": r["via"]}))
    }

    /// The human approved a task: have its work committed, merged and pushed. Told to the agent that is still there,
    /// else to a new one in the same folder on the same machine. What happened is written on the task.
    pub async fn merge_approved(self: &Arc<Self>, task_id: i64) -> Result<()> {
        let task = self.store.task(task_id).await?;
        let note = match self.start_merge(&task).await {
            Ok(n) => n,
            Err(e) => format!("⚠ {}: {e:#}", crate::i18n::t("merge.failed")),
        };
        self.store.event(Some(task.project_id), Some(task.id), "comment", "system", &note, json!({"merge": true})).await?;
        Ok(())
    }

    async fn start_merge(self: &Arc<Self>, task: &Task) -> Result<String> {
        use crate::i18n::t;
        let text = merge_prompt(task);
        if let Some(s) = self.store.live_sessions_for_task(task.id).await?.first() {
            self.send_to_session(&s.id, "human", &text, false).await?;
            return Ok(format!("🔀 {} [{}](/s/{})", t("merge.told"), s.worker, s.id));
        }
        let sessions = self.store.agent_sessions(None, Some(task.id), 20).await?;
        let Some(last) = sessions.iter().find(|s| s.role != "dispatcher" && !s.cwd.is_empty()) else {
            // Done outside harnessr sessions (Zed, terminal): whoever claimed it last gets it with its next harnessr call.
            let Some(agent) = self.store.last_claimer(task.id).await? else { bail!("{}", t("merge.nobody")) };
            self.store.inbox_add(None, Some(task.id), "human", &text).await?;
            return Ok(format!("🔀 {} {agent}", t("merge.inbox")));
        };
        let project = self.store.project_by_id(task.project_id).await?;
        let prompt = format!("{text}\n\nFirst call get_context(project=\"{}\") and get_task(task_id={}). Nobody is watching live: do only this and end your turn.", project.slug, task.id);
        let mode = if last.mode.is_empty() { "default" } else { &last.mode };
        let worktree = crate::worker::worktree_task(&last.cwd);
        // auto: the session ends by itself after the turn.
        let s = self.start_session(&last.worker, &project.slug, Some(task), mode, "", worktree, &prompt, true, "agent", "approval").await?;
        Ok(format!("🔀 {} [{}](/s/{})", t("merge.started"), s.worker, s.id))
    }

    /// The human sent a task back for rework: hand the review to the agent that is still there, else start one
    /// in the same folder on the same machine (unless the autopilot picks it up). What happened is written on the task.
    pub async fn rework_requested(self: &Arc<Self>, task_id: i64, comment: &str, files: usize) {
        let note = match self.start_rework(task_id, comment, files).await {
            Ok(Some(n)) => n,
            Ok(None) => return,
            Err(e) => format!("⚠ {}: {e:#}", crate::i18n::t("rework.failed")),
        };
        if let Ok(task) = self.store.task(task_id).await {
            let _ = self.store.event(Some(task.project_id), Some(task.id), "comment", "system", &note, json!({"rework": true})).await;
        }
    }

    async fn start_rework(self: &Arc<Self>, task_id: i64, comment: &str, files: usize) -> Result<Option<String>> {
        use crate::i18n::t;
        let task = self.store.task(task_id).await?;
        let mut text = format!(
            "The human reviewed task #{id} \"{title}\" and sent it back for rework:\n\n{comment}",
            id = task.id,
            title = task.title,
            comment = comment.trim()
        );
        if files > 0 {
            text.push_str(&format!("\n\n({files} file(s) attached to the review: see get_task / view_attachment)"));
        }
        text.push_str(&format!(
            "\n\nIt is held for you: claim_task(task_id={id}), make these changes, commit and push, then finish_task again.",
            id = task.id
        ));
        let live: Vec<AgentSession> =
            self.store.live_sessions_for_task(task.id).await?.into_iter().filter(|s| s.role != "dispatcher").collect();
        if let Some(s) = live.first() {
            // Held for this agent, so the autopilot does not hand it to another one meanwhile.
            let _ = self.store.claim(task.id, &s.worker).await;
            self.send_to_session(&s.id, "human", &text, false).await?;
            return Ok(Some(format!("↩ {} [{}](/s/{})", t("rework.told"), s.worker, s.id)));
        }
        let project = self.store.project_by_id(task.project_id).await?;
        if project.autopilot {
            // The autopilot takes To do tasks itself and reads the review in get_task.
            self.autopilot_kick();
            return Ok(None);
        }
        let sessions = self.store.agent_sessions(None, Some(task.id), 20).await?;
        let Some(last) = sessions.iter().find(|s| s.role != "dispatcher" && !s.cwd.is_empty()) else {
            // Done outside harnessr sessions (Zed, terminal): whoever claimed it last gets it with its next harnessr call.
            let Some(agent) = self.store.last_claimer(task.id).await? else { return Ok(None) };
            self.store.inbox_add(None, Some(task.id), "human", &text).await?;
            return Ok(Some(format!("↩ {} {agent}", t("rework.inbox"))));
        };
        let task = self.store.claim(task.id, &last.worker).await?;
        let prompt = format!(
            "{text}\n\nFirst call get_context(project=\"{slug}\") and get_task(task_id={id}); look at the review's image attachments with view_attachment. \
             Nobody is watching live: if a decision is unclear, ask_question and wait_for_answer. When done: finish_task, then write_handoff.",
            slug = project.slug,
            id = task.id
        );
        let mode = if last.mode.is_empty() { "default" } else { &last.mode };
        let worktree = crate::worker::worktree_task(&last.cwd);
        let s = match self.start_session(&last.worker, &project.slug, Some(&task), mode, "", worktree, &prompt, true, "agent", "rework").await {
            Ok(s) => s,
            Err(e) => {
                let _ = self.store.release(task.id, &last.worker, &format!("could not start an agent for the rework: {e:#}")).await;
                return Err(e);
            }
        };
        Ok(Some(format!("↩ {} [{}](/s/{})", t("rework.started"), s.worker, s.id)))
    }

    pub async fn cleanup_enabled(&self) -> bool {
        self.store.setting("worktree_cleanup").await.is_ok_and(|v| v.as_deref() != Some("off"))
    }

    /// Tidies the task worktrees of all online machines.
    async fn cleanup_tick(&self) {
        if !self.cleanup_enabled().await {
            return;
        }
        for w in self.store.workers().await.unwrap_or_default() {
            if self.is_online(&w.name) {
                if let Err(e) = self.cleanup_worker(&w.name).await {
                    tracing::warn!("worktree cleanup on {}: {e:#}", w.name);
                }
            }
        }
    }

    /// A worktree goes a day after its last task was finished, once its work is in the default branch; the build
    /// of one that has to stay goes after a week without a change. The worker refuses whatever would lose work.
    async fn cleanup_worker(&self, worker: &str) -> Result<()> {
        const BUILD_IDLE_SECS: i64 = 7 * 86400;
        let day_ago = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let list = match self.request(worker, "wt.list", json!({}), Duration::from_secs(600)).await {
            Err(e) if e.to_string().contains("unknown method") => return Ok(()), // an older worker
            r => r?,
        };
        for it in list["items"].as_array().into_iter().flatten() {
            let (Some(task), Some(path)) = (it["task"].as_i64(), it["path"].as_str()) else { continue };
            let (tasks, live) = self.store.worktree_tasks(worker, path, Some(task)).await?;
            if live || it["in_use"].is_string() {
                continue;
            }
            let finished = tasks.iter().all(|t| {
                matches!(t.status.as_str(), "done" | "cancelled") && t.completed_at.as_ref().unwrap_or(&t.updated_at).as_str() < day_ago.as_str()
            });
            let idle_secs = chrono::Utc::now().timestamp() - it["active"].as_i64().unwrap_or(i64::MAX / 2);
            // Its tasks were deleted: then at least a day without a change.
            let finished = finished && (!tasks.is_empty() || idle_secs >= 86400);
            let has_build = it["builds"].as_array().is_some_and(|b| !b.is_empty());
            let (method, what) = if finished && it["removable"] == true {
                ("wt.remove", "worktree")
            } else if has_build && idle_secs >= BUILD_IDLE_SECS {
                ("wt.clean", "build")
            } else {
                continue;
            };
            match self.request(worker, method, json!({"path": path, "idle_secs": BUILD_IDLE_SECS}), Duration::from_secs(1800)).await {
                Ok(r) => {
                    let mb = r["freed"].as_i64().unwrap_or(0) as f64 / 1024.0 / 1024.0;
                    let freed = if mb < 1024.0 { format!("{mb:.0} MB") } else { format!("{:.1} GB", mb / 1024.0) };
                    tracing::info!("cleanup: {what} {path} on {worker}, {freed}");
                    let project = self.store.project(it["project"].as_str().unwrap_or("")).await?;
                    let on = tasks.iter().find(|t| t.id == task).map(|t| t.id);
                    self.store
                        .event(Some(project.id), on, "comment", "system", &format!("🧹 {what} `{path}` · {worker} · −{freed}"), json!({"cleanup": what}))
                        .await?;
                }
                Err(e) => tracing::warn!("cleanup of {path} on {worker}: {e:#}"),
            }
        }
        Ok(())
    }

    /// Deletes a message the session's agent has not got yet.
    pub async fn delete_from_inbox(self: &Arc<Self>, session: &str, id: i64) -> Result<()> {
        let s = self.store.agent_session(session).await?;
        if self.store.inbox_message(session, id).await?.delivered_at.is_some() {
            bail!("{}", crate::i18n::t("ws.inbox_too_late"));
        }
        // The queue is in the worker; an ended session has none any more.
        if !matches!(s.status.as_str(), "ended" | "error") {
            let r = self.request(&s.worker, "session.inbox_drop", json!({"session_id": session, "id": id}), Duration::from_secs(15)).await;
            match r {
                Ok(r) if r["dropped"] == true => {}
                Ok(_) => bail!("{}", crate::i18n::t("ws.inbox_too_late")),
                Err(e) if e.to_string().contains("unknown method") => bail!("{}", crate::i18n::t("ws.inbox_old_worker")),
                Err(e) => return Err(e),
            }
        }
        self.store.inbox_delete(session, id).await?;
        self.session_event(session, json!({"kind": "inbox_deleted", "id": id})).await;
        Ok(())
    }

    /// A human commented on a task: tell whoever works on it, without interrupting.
    pub async fn on_task_comment(&self, task: &Task, author: &str, text: &str) {
        let text = format!("Comment on task #{} from {author}:\n{text}", task.id);
        let Ok(live) = self.store.live_sessions_for_task(task.id).await else { return };
        let mut sent = false;
        for s in &live {
            sent |= self.send_to_session(&s.id, author, &text, false).await.is_ok();
        }
        if !sent && task.assignee.is_some() {
            // An agent outside harnessr sessions (e.g. in Zed) has it: it gets it with its next harnessr call.
            let _ = self.store.inbox_add(None, Some(task.id), author, &text).await;
        }
    }

    // ------------------------------------------------------------- dispatcher

    /// Tells dispatcher sessions what happened in their project since the last tick.
    async fn dispatch_tick(&self) -> Result<()> {
        let live: Vec<AgentSession> =
            self.store.live_agent_sessions(None).await?.into_iter().filter(|s| s.role == "dispatcher").collect();
        let max = self.store.max_event_id().await?;
        {
            let mut g = self.inner.lock().unwrap();
            g.dispatch.retain(|id, _| live.iter().any(|s| &s.id == id));
            for s in &live {
                // Unknown after a server restart: start from now.
                g.dispatch.entry(s.id.clone()).or_insert(max);
            }
        }
        for s in live {
            if s.status == "starting" {
                continue;
            }
            let after = self.inner.lock().unwrap().dispatch.get(&s.id).copied().unwrap_or(max);
            let evs = self.store.project_events_after(s.project_id, after).await?;
            let Some(last) = evs.last().map(|e| e.id) else { continue };
            self.inner.lock().unwrap().dispatch.insert(s.id.clone(), last);
            let own = format!("{}-lead", s.worker);
            let lines: Vec<String> = evs.iter().filter(|e| e.author != own).map(event_line).collect();
            if lines.is_empty() {
                continue;
            }
            let text = format!("Project events since your last update:\n{}", lines.join("\n"));
            if let Err(e) = self.send_to_session(&s.id, "harnessr", &text, false).await {
                tracing::warn!("dispatcher {}: {e:#}", s.id);
            }
        }
        Ok(())
    }

    /// Requests from `harnessr mcp` (the dispatcher tools).
    async fn control(self: &Arc<Self>, agent: &str, op: &str, a: &Value) -> Result<Value> {
        let url = |id: &str| format!("{}/s/{id}", self.store.cfg.base_url);
        match op {
            "start_agent" => {
                let slug = a["project"].as_str().ok_or_else(|| anyhow!("project is required"))?;
                let task = match a["task_id"].as_i64() {
                    Some(id) => Some(self.store.task(id).await?),
                    None => None,
                };
                let worker = match a["machine"].as_str().filter(|m| !m.is_empty()) {
                    Some(m) => m.to_string(),
                    None => self.pick_worker(slug).await?,
                };
                let mut prompt = a["prompt"].as_str().filter(|p| !p.trim().is_empty()).map(String::from).unwrap_or_else(|| default_prompt(task.as_ref(), slug));
                prompt.push_str(&format!(
                    "\n\n(Started by {agent}. Messages from the human or {agent} may reach you while you work, marked 📨: take them into account and carry on. Report through harnessr: post_progress, ask_question, finish_task.)"
                ));
                let mode = a["mode"].as_str().filter(|m| !m.is_empty()).unwrap_or("bypassPermissions");
                let model = a["model"].as_str().unwrap_or("");
                let worktree = a["worktree"].as_bool().unwrap_or(true);
                let s = self.start_session(&worker, slug, task.as_ref(), mode, model, task.as_ref().filter(|_| worktree).map(|t| t.id), &prompt, false, "agent", agent).await?;
                Ok(json!({"session_id": s.id, "machine": worker, "title": s.title, "url": url(&s.id)}))
            }
            "agents" => {
                let project = match a["project"].as_str().filter(|p| !p.is_empty()) {
                    Some(p) => Some(self.store.project(p).await?.id),
                    None => None,
                };
                let mut out = Vec::new();
                for s in self.store.agent_sessions(project, None, 30).await? {
                    let live = !matches!(s.status.as_str(), "ended" | "error");
                    if !live && out.len() >= 10 {
                        continue;
                    }
                    let last = self.store.last_session_events(&s.id, 40).await.unwrap_or_default();
                    out.push(json!({
                        "session_id": s.id, "machine": s.worker, "title": s.title, "task_id": s.task_id, "status": s.status,
                        "role": s.role, "started_by": s.started_by, "updated_at": s.updated_at, "error": s.error,
                        "waiting_for_permission": s.waiting, "last_output": transcript_tail(&last, 600), "url": url(&s.id),
                    }));
                }
                Ok(Value::Array(out))
            }
            "agent_output" => {
                let id = a["session_id"].as_str().ok_or_else(|| anyhow!("session_id is required"))?;
                let s = self.store.agent_session(id).await?;
                let last = self.store.last_session_events(id, 400).await?;
                Ok(json!({"session_id": id, "status": s.status, "title": s.title, "transcript": transcript_tail(&last, 6000)}))
            }
            "message_agent" => {
                let text = a["text"].as_str().filter(|t| !t.trim().is_empty()).ok_or_else(|| anyhow!("text is required"))?;
                let interrupt = a["interrupt"].as_bool().unwrap_or(false);
                if let Some(id) = a["session_id"].as_str().filter(|s| !s.is_empty()) {
                    return self.send_to_session(id, agent, text, interrupt).await;
                }
                let task_id = a["task_id"].as_i64().ok_or_else(|| anyhow!("session_id or task_id is required"))?;
                if let Some(s) = self.store.live_sessions_for_task(task_id).await?.first() {
                    return self.send_to_session(&s.id, agent, text, interrupt).await;
                }
                let m = self.store.inbox_add(None, Some(task_id), agent, text).await?;
                Ok(json!({"message_id": m.id, "delivery": "with the next harnessr call of the agent working on the task"}))
            }
            "stop_agent" => {
                let id = a["session_id"].as_str().ok_or_else(|| anyhow!("session_id is required"))?;
                if self.session_action(id, "stop", json!({})).await.is_err() {
                    self.session_event(id, json!({"kind": "status", "status": "ended"})).await;
                }
                Ok(json!({"stopped": id}))
            }
            "machines" => {
                let slug = a["project"].as_str().unwrap_or("");
                let mut out = Vec::new();
                for w in self.store.workers().await? {
                    let busy = self.store.live_agent_sessions(Some(&w.name)).await?.len();
                    let claude: Value = serde_json::from_str(&w.claude).unwrap_or_default();
                    let models: Vec<Value> = claude["models"].as_array().into_iter().flatten().map(|m| json!(format!("{} ({})", m["id"].as_str().unwrap_or(""), m["name"].as_str().unwrap_or("")))).collect();
                    out.push(json!({"machine": w.name, "online": self.is_online(&w.name), "has_project": slug.is_empty() || self.worker_has_project(&w.name, slug), "live_sessions": busy, "claude_code": claude["version"], "models": models}));
                }
                Ok(Value::Array(out))
            }
            _ => bail!("unknown control op '{op}'"),
        }
    }

    /// The online worker with this project and the fewest live sessions.
    async fn pick_worker(&self, slug: &str) -> Result<String> {
        let names: Vec<String> = self.inner.lock().unwrap().workers.keys().cloned().collect();
        let mut best: Option<(usize, String)> = None;
        for n in names.into_iter().filter(|n| self.worker_has_project(n, slug)) {
            let busy = self.store.live_agent_sessions(Some(&n)).await?.len();
            if best.as_ref().is_none_or(|(b, _)| busy < *b) {
                best = Some((busy, n));
            }
        }
        best.map(|(_, n)| n).ok_or_else(|| anyhow!("no online machine has project '{slug}'"))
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
                    match self.start_session(&worker, &slug, Some(&task), "acceptEdits", "", Some(task.id), &prompt, true, "agent", "auto").await {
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

    /// Projects on autopilot: keep up to `autopilot_max` agents on ready To do tasks.
    pub async fn autopilot_tick(self: &Arc<Self>) -> Result<()> {
        for project in self.store.autopilot_projects().await? {
            let running = self.store.agent_sessions(Some(project.id), None, 100).await?.into_iter().filter(|s| s.auto && !matches!(s.status.as_str(), "ended" | "error")).count();
            let mut free = (project.autopilot_max as usize).saturating_sub(running);
            if free == 0 {
                continue;
            }
            for task_id in self.store.autopilot_candidates(project.id).await? {
                if free == 0 {
                    break;
                }
                let Ok(worker) = self.pick_worker(&project.slug).await else { break };
                let Ok(task) = self.store.claim(task_id, &worker).await else { continue };
                let prompt = auto_prompt(&task, &project.slug);
                match self.start_session(&worker, &project.slug, Some(&task), "bypassPermissions", "", Some(task.id), &prompt, true, "agent", "autopilot").await {
                    Ok(s) => {
                        tracing::info!("autopilot: #{} on {worker} ({})", task.id, s.id);
                        free -= 1;
                    }
                    Err(e) => {
                        let _ = self.store.release(task.id, &worker, &format!("autopilot could not start an agent: {e:#}")).await;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Starts the autopilot right away (instead of at the next 30 s tick).
    pub fn autopilot_kick(self: &Arc<Self>) {
        let hub = self.clone();
        tokio::spawn(async move {
            if let Err(e) = hub.autopilot_tick().await {
                tracing::warn!("autopilot: {e:#}");
            }
        });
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

/// First prompt of a dispatcher session (`extra` = what the human typed in the start form).
pub fn dispatcher_prompt(slug: &str, extra: &str, worker: &str) -> String {
    let extra = extra.trim();
    let default = default_prompt(None, slug);
    let task = if extra.is_empty() || extra == default.trim() { "Summarize the board in a few lines, then wait for the human.".to_string() } else { extra.to_string() };
    format!(
        "You are the dispatcher (lead) of harnessr project `{slug}`, running on {worker}. You do not implement tasks yourself: \
you plan with the human, start agents on tasks and steer them, and stay free to talk.\n\n\
Tools (harnessr MCP): get_context / list_tasks to see the board; machines to see where agents can run; \
start_agent(project, task_id, machine?, prompt?, model?) to put an agent on a task (it works on its own branch/worktree; \
model = an id the machine lists, e.g. haiku, sonnet, claude-opus-5-6 — follow the project memory or the human on which model fits which task, \
default: the machine's default); \
agents to see who runs and whether one waits for a permission; agent_output(session_id) to read what an agent did; \
message_agent(session_id or task_id, text) to tell a running agent something without interrupting it \
(interrupt=true only when it must stop now); stop_agent(session_id).\n\n\
harnessr sends you project events (comments, questions, progress, finished tasks) as 📨 messages. React when it matters: \
a human comment on a task is already delivered to the agent working on that task, so do not forward it again \
(only add what the agent cannot know); start the next task when one finishes, tell the human what needs them \
(questions, permissions, reviews). Keep replies short. Ask before starting more than 3 agents at once.\n\n{task}"
    )
}

/// One line per project event for a dispatcher.
fn event_line(e: &crate::model::Event) -> String {
    let task = e.task_id.map(|t| format!("#{t} ")).unwrap_or_default();
    let body: String = e.body.chars().take(400).collect();
    format!("- [{}] {task}{} ({}): {}", e.created_at, e.kind, e.author, body.replace('\n', " ⏎ "))
}

/// Task id from the result of a successful harnessr claim_task / claim_next call in an ACP update.
fn claimed_task(update: &Value) -> Option<i64> {
    let tool = update["_meta"]["claudeCode"]["toolName"].as_str()?;
    if !tool.starts_with("mcp__harnessr") || !(tool.ends_with("__claim_task") || tool.ends_with("__claim_next")) {
        return None;
    }
    let text = update["content"][0]["content"]["text"].as_str().or_else(|| update["_meta"]["claudeCode"]["toolResponse"][0]["text"].as_str())?;
    // Not parsed as JSON: messages for the agent may come before it and long results are cut.
    let rest = text.split_once("\"claimed\":")?.1.trim_start();
    rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_in_transcript() {
        let up = |tool: &str, text: &str| json!({"_meta": {"claudeCode": {"toolName": tool}}, "content": [{"type": "content", "content": {"type": "text", "text": text}}]});
        assert_eq!(claimed_task(&up("mcp__harnessr__claim_task", "{\n  \"claimed\": 16,\n  \"lease")), Some(16));
        assert_eq!(claimed_task(&up("mcp__harnessr__claim_next", "📨 hi\n{\"claimed\":7}")), Some(7));
        assert_eq!(claimed_task(&up("mcp__harnessr__claim_task", "Error: task #16 is waiting")), None);
        assert_eq!(claimed_task(&up("Bash", "{\"claimed\": 16}")), None);
        assert_eq!(claimed_task(&json!({"_meta": {"claudeCode": {"toolName": "mcp__harnessr__claim_task"}}, "rawInput": {"task_id": 16}})), None);
        let raw = json!({"_meta": {"claudeCode": {"toolName": "mcp__harnessr__claim_task", "toolResponse": [{"text": "{\"claimed\": 16}"}]}}});
        assert_eq!(claimed_task(&raw), Some(16));
    }
}

/// Readable tail of a session transcript: agent text, tool calls, prompts, inbox messages.
fn transcript_tail(events: &[Value], max: usize) -> String {
    let mut out = String::new();
    for e in events {
        match e["kind"].as_str().unwrap_or("") {
            // Inbox messages handed over as prompts are already listed as 📨.
            "user" if e["text"].as_str().is_some_and(|t| t.starts_with("📨 ")) => {}
            "user" => out.push_str(&format!("\n\n> {}\n", e["text"].as_str().unwrap_or(""))),
            "inbox" => out.push_str(&format!("\n📨 {}: {}\n", e["author"].as_str().unwrap_or(""), e["text"].as_str().unwrap_or(""))),
            "permission" => out.push_str(&format!("\n⚠ waiting for permission: {}\n", e["toolCall"]["title"].as_str().unwrap_or("tool"))),
            "elicitation" => out.push_str(&format!("\n❓ waiting for an answer: {}\n", e["message"].as_str().unwrap_or(""))),
            "turn_end" => out.push_str("\n— turn ended —\n"),
            "error" => out.push_str(&format!("\n✗ {}\n", e["message"].as_str().unwrap_or(""))),
            "update" => {
                let u = &e["update"];
                match u["sessionUpdate"].as_str().unwrap_or("") {
                    "agent_message_chunk" => out.push_str(u["content"]["text"].as_str().unwrap_or("")),
                    "tool_call" => out.push_str(&format!("\n🔧 {}\n", u["title"].as_str().unwrap_or("tool"))),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let chars: Vec<char> = out.trim().chars().collect();
    if chars.len() > max { format!("…{}", chars[chars.len() - max..].iter().collect::<String>()) } else { chars.into_iter().collect() }
}

/// Sends a control request to the server process (used by `harnessr mcp`).
pub async fn control(socket: &Path, agent: &str, op: &str, args: Value) -> Result<Value> {
    let stream = UnixStream::connect(socket).await.map_err(|e| anyhow!("cannot reach the harnessr server ({}): {e}", socket.display()))?;
    let (rd, mut wr) = stream.into_split();
    wr.write_all(format!("{}\n", json!({"type": "control", "agent": agent, "op": op, "args": args})).as_bytes()).await?;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(330), BufReader::new(rd).read_line(&mut line)).await??;
    let v: Value = serde_json::from_str(line.trim()).map_err(|_| anyhow!("no answer from the harnessr server"))?;
    if v["ok"].as_bool() == Some(true) {
        Ok(v["result"].clone())
    } else {
        bail!("{}", v["error"].as_str().unwrap_or("error"))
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
             5. When done: finish_task with a summary and how to verify, then write_handoff. Before finish_task everything is committed and the task branch pushed.\n\
             6. The human's approval means: merge the work into the default branch and push it (you are told when).",
            id = t.id,
            title = t.title
        ),
        None => format!("Call get_context(project=\"{slug}\") and give me a short overview of the project state, then wait for instructions."),
    }
}

/// For an agent that worked on another task of the same project before.
fn hand_over_prompt(task: &Task, busy_on: Option<i64>, note: &str) -> String {
    let first = busy_on.map(|b| format!(" First finish #{b} (finish_task), then start with this one.")).unwrap_or_default();
    let note = if note.trim().is_empty() { String::new() } else { format!("\n\nNote from the human: {}", note.trim()) };
    format!(
        "The human gives you another task: #{id} \"{title}\". Use what you already know from this session.{first}{note}\n\n\
         1. get_task(task_id={id}); look at every image attachment with view_attachment. It is held for you: claim_task(task_id={id}).\n\
         2. Stay in this folder, but keep the tasks apart: commit what is left of the earlier task on its own branch and push it. If you are in a task worktree, then git fetch and create the branch `{branch}` from the remote default branch; only if this task needs earlier work that is not merged yet, create it from that branch and say so in post_progress. In the main checkout follow the project's habits.\n\
         3. Implement it: post_progress, check criteria, commit and link_commit; screenshots for UI work; ask_question when a decision is unclear.\n\
         4. When done: everything committed, the branch pushed, finish_task with a summary and how to verify, then write_handoff.\n\
         5. Reviews and approvals of the earlier task may still reach you: switch to its branch for them, then come back.",
        id = task.id,
        title = task.title,
        branch = crate::mcp::branch_name(task.id, &task.title),
    )
}

/// What an agent does after the human approved its task.
fn merge_prompt(task: &Task) -> String {
    format!(
        "The human approved task #{id} \"{title}\". Now get its work into the default branch, without asking again:\n\
         1. Find every repository with work of this task (also linked ones outside this folder; see the linked commits and the task branch{branch}). Commit what is left of this task; leave changes that are not yours alone.\n\
         2. In each repository: git fetch, merge the remote default branch into the task branch, resolve conflicts, and run the build/tests if anything was merged in. Then push the task branch, and push it to the default branch as a fast-forward (git push origin HEAD:<default>). If that is rejected because someone pushed meanwhile, fetch, merge and try again. Never force push. Without a remote, merge locally.\n\
         3. If the main checkout on this machine is clean and on the default branch, git pull --ff-only there.\n\
         4. If it is already merged and pushed, change nothing. If a conflict needs a decision of the human or the tests fail, do not push to the default branch.\n\
         5. post_progress on #{id}: per repository what was merged and pushed (commit), or exactly what is in the way.",
        id = task.id,
        title = task.title,
        branch = if task.branch.is_empty() { String::new() } else { format!(" `{}`", task.branch) },
    )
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
