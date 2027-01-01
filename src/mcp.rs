//! MCP server over stdio (newline-delimited JSON-RPC 2.0).
//! Agents start it through SSH: `ssh server harnessr mcp --agent <machine>`.

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::images;
use crate::store::{NewTask, Store, TaskPatch};

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub async fn run(store: Store, agent: String) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    // All output goes through one writer task: requests run concurrently (wait_for_answer can block
    // for hours) and send their responses and progress notifications whenever they are ready.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            if write(&mut out, &v).await.is_err() {
                break;
            }
        }
    });
    let server = std::sync::Arc::new(Server { store, agent, out: tx.clone() });
    let inflight: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>>> = Default::default();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}}));
                continue;
            }
        };
        let batch = match msg {
            Value::Array(items) => items,
            other => vec![other],
        };
        for m in batch {
            // The client gave up on a request (e.g. the user pressed stop): abort it.
            if m.get("method").and_then(Value::as_str) == Some("notifications/cancelled") {
                if let Some(rid) = m.pointer("/params/requestId") {
                    if let Some(h) = inflight.lock().unwrap().remove(&rid.to_string()) {
                        h.abort();
                    }
                }
                continue;
            }
            let key = m.get("id").map(|v| v.to_string());
            let (server, tx, inflight2) = (server.clone(), tx.clone(), inflight.clone());
            let k2 = key.clone();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
            let task = tokio::spawn(async move {
                let _ = ready_rx.await;
                if let Some(resp) = server.handle(m).await {
                    let _ = tx.send(resp);
                }
                if let Some(k) = k2 {
                    inflight2.lock().unwrap().remove(&k);
                }
            });
            if let Some(k) = key {
                inflight.lock().unwrap().insert(k, task.abort_handle());
            }
            let _ = ready_tx.send(());
        }
    }
    // stdin closed: give quick requests a moment to finish, abort long waits, then exit.
    drop(tx);
    drop(server);
    for _ in 0..100 {
        if inflight.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let pending: Vec<_> = inflight.lock().unwrap().drain().map(|(_, h)| h).collect();
    for h in pending {
        h.abort();
    }
    let _ = writer.await;
    Ok(())
}

async fn write(out: &mut tokio::io::Stdout, v: &Value) -> Result<()> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    out.write_all(s.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

struct Server {
    store: Store,
    agent: String,
    out: tokio::sync::mpsc::UnboundedSender<Value>,
}

impl Server {
    async fn handle(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        // Notifications and responses (no method or no id) need no reply.
        let id = id?;
        if method.is_empty() {
            return None;
        }
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => Ok(self.call(&params).await),
            "resources/list" => Ok(json!({"resources": []})),
            "prompts/list" => Ok(json!({"prompts": prompts()})),
            "prompts/get" => prompt_get(&params),
            _ => Err(json!({"code": -32601, "message": format!("method not found: {method}")})),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc":"2.0","id":id,"result":r}),
            Err(e) => json!({"jsonrpc":"2.0","id":id,"error":e}),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSIONS[0]);
        let version = if PROTOCOL_VERSIONS.contains(&requested) { requested } else { PROTOCOL_VERSIONS[0] };
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}, "prompts": {"listChanged": false}},
            "serverInfo": {"name": "harnessr", "version": env!("CARGO_PKG_VERSION")},
            "instructions": instructions(&self.store.cfg.ssh_command, &self.agent),
        })
    }

    async fn call(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
        if let (Some(tok), Some(o)) = (params.pointer("/_meta/progressToken"), args.as_object_mut()) {
            o.insert("__progress".into(), tok.clone());
        }
        if let Some(t) = args.get("task_id").and_then(Value::as_i64) {
            let _ = self.store.heartbeat(t, &self.agent).await;
        }
        let mut r = match self.dispatch(name, &args).await {
            Ok(Reply::Json(v)) => json!({"content":[{"type":"text","text":serde_json::to_string_pretty(&v).unwrap_or_default()}],"isError":false}),
            Ok(Reply::Text(t)) => json!({"content":[{"type":"text","text":t}],"isError":false}),
            Ok(Reply::Content(c)) => json!({"content":c,"isError":false}),
            Err(e) => json!({"content":[{"type":"text","text":format!("Error: {e:#}")}],"isError":true}),
        };
        // Messages for this agent's tasks that no live session took (e.g. it runs in Zed): hand them over now.
        let task = args.get("task_id").and_then(Value::as_i64);
        if let Ok(msgs) = self.store.inbox_take_for_agent(&self.agent, task).await {
            if !msgs.is_empty() {
                let text = msgs
                    .iter()
                    .map(|m| format!("📨 Message from {} (task #{}; it does not mean stop: take it into account and carry on):\n{}", m.author, m.task_id.unwrap_or(0), m.body))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if let Some(c) = r["content"].as_array_mut() {
                    c.push(json!({"type": "text", "text": text}));
                }
            }
        }
        r
    }

    async fn control(&self, op: &str, args: Value) -> Result<Reply> {
        let socket = crate::hub::Hub::socket_path(&self.store);
        Ok(Reply::Json(crate::hub::control(&socket, &self.agent, op, args).await?))
    }

    async fn dispatch(&self, name: &str, a: &Value) -> Result<Reply> {
        let s = &self.store;
        let me = self.agent.as_str();
        Ok(match name {
            "get_context" => {
                let p = s.project(&req_str(a, "project")?).await?;
                let mut ctx = s.context(&p, me).await?;
                let agents: Vec<Value> = s
                    .agent_sessions(Some(p.id), None, 50)
                    .await?
                    .into_iter()
                    .filter(|x| !matches!(x.status.as_str(), "ended" | "error"))
                    .map(|x| json!({"session_id": x.id, "machine": x.worker, "title": x.title, "task_id": x.task_id, "status": x.status, "started_by": x.started_by}))
                    .collect();
                if let Some(o) = ctx.as_object_mut() {
                    o.insert("autopilot".into(), json!({"on": p.autopilot, "max_agents": p.autopilot_max}));
                    o.insert("running_agents".into(), json!(agents));
                }
                Reply::Json(ctx)
            }
            "list_projects" => Reply::Json(json!(s.projects(opt_bool(a, "include_archived").unwrap_or(false)).await?)),
            "create_project" => {
                let p = s
                    .create_project(&req_str(a, "slug")?, &opt_str(a, "name").unwrap_or_default(), &opt_str(a, "description").unwrap_or_default(), &opt_str(a, "repo_url").unwrap_or_default(), me)
                    .await?;
                Reply::Json(json!(p))
            }
            "list_tasks" => {
                let p = s.project(&req_str(a, "project")?).await?;
                Reply::Json(json!(s.tasks(Some(p.id), &vec_str(a, "status")).await?))
            }
            "get_task" => Reply::Json(s.task_detail(req_i64(a, "task_id")?).await?),
            "create_task" => {
                let p = s.project(&req_str(a, "project")?).await?;
                let t = s
                    .create_task(
                        &p,
                        NewTask {
                            title: req_str(a, "title")?,
                            description: opt_str(a, "description").unwrap_or_default(),
                            priority: opt_i64(a, "priority"),
                            needs_review: opt_bool(a, "needs_review"),
                            auto: opt_bool(a, "auto"),
                            criteria: vec_str(a, "criteria"),
                            depends_on: vec_i64(a, "depends_on"),
                        },
                        me,
                    )
                    .await?;
                Reply::Json(json!({"created": t.id, "title": t.title, "web": format!("{}/t/{}", s.cfg.base_url, t.id)}))
            }
            "update_task" => {
                let id = req_i64(a, "task_id")?;
                s.update_task(
                    id,
                    TaskPatch {
                        title: opt_str(a, "title"),
                        description: opt_str(a, "description"),
                        priority: opt_i64(a, "priority"),
                        needs_review: opt_bool(a, "needs_review"),
                        auto: opt_bool(a, "auto"),
                        branch: opt_str(a, "branch"),
                        pr_url: opt_str(a, "pr_url"),
                        add_criteria: vec_str(a, "add_criteria"),
                        add_depends_on: vec_i64(a, "add_depends_on"),
                        remove_depends_on: vec_i64(a, "remove_depends_on"),
                    },
                    me,
                )
                .await?;
                Reply::Json(s.task_detail(id).await?)
            }
            "claim_task" => {
                let t = s.claim(req_i64(a, "task_id")?, me).await?;
                Reply::Json(json!({"claimed": t.id, "lease_until": t.lease_until, "suggested_branch": branch_name(t.id, &t.title), "task": s.task_detail(t.id).await?}))
            }
            "claim_next" => {
                let p = s.project(&req_str(a, "project")?).await?;
                match s.claim_next(&p, me, false).await? {
                    Some(t) => Reply::Json(json!({"claimed": t.id, "lease_until": t.lease_until, "suggested_branch": branch_name(t.id, &t.title), "task": s.task_detail(t.id).await?})),
                    None => Reply::Text("No ready task in this project (everything is done, held by someone, blocked or waiting on dependencies).".into()),
                }
            }
            "post_progress" => {
                let id = req_i64(a, "task_id")?;
                for c in vec_i64(a, "check_criteria") {
                    s.set_criterion(id, c, true, me).await?;
                }
                let msg = req_str(a, "message")?;
                let t = s.task(id).await?;
                s.event(Some(t.project_id), Some(id), "progress", me, &msg, json!({})).await?;
                Reply::Text(format!("Progress recorded on #{id}."))
            }
            "check_criterion" => {
                let id = req_i64(a, "task_id")?;
                s.set_criterion(id, req_i64(a, "criterion_id")?, opt_bool(a, "done").unwrap_or(true), me).await?;
                Reply::Json(json!(s.criteria(id).await?))
            }
            "ask_question" => {
                let q = s.ask(req_i64(a, "task_id")?, me, &req_str(a, "question")?, &vec_str(a, "options")).await?;
                Reply::Text(format!(
                    "Question #{} sent{} and the task is now 'blocked'. Continue with other work that does not depend on the answer, \
                     or, when nothing else is left, call wait_for_answer with task_id: it blocks (up to hours) until the human answers. Do not end your turn just to wait.",
                    q.id,
                    self.notified()
                ))
            }
            "start_agent" | "agents" | "agent_output" | "message_agent" | "stop_agent" | "machines" => {
                let mut args = a.clone();
                if let Some(o) = args.as_object_mut() {
                    o.remove("__progress");
                }
                return self.control(name, args).await;
            }
            "set_autopilot" => {
                let p = s.project(&req_str(a, "project")?).await?;
                let on = opt_bool(a, "on").unwrap_or(true);
                let max = opt_i64(a, "max_agents").unwrap_or(p.autopilot_max);
                s.set_autopilot(p.id, on, max).await?;
                let text = if on { format!("🤖 Autopilot on (max {max})") } else { "🤖 Autopilot off".to_string() };
                s.event(Some(p.id), None, "comment", me, &text, json!({"autopilot": on})).await?;
                Reply::Text(format!("{text}. {}", if on { "Agents start within 30 seconds on online machines that have the project." } else { "Running agents finish their tasks; no new ones start." }))
            }
            "updates" => {
                let p = s.project(&req_str(a, "project")?).await?;
                let evs = s.events_since_cursor(me, p.id, 100).await?;
                let lines: Vec<String> = evs
                    .iter()
                    .filter(|e| e.author != me)
                    .map(|e| {
                        let task = e.task_id.map(|t| format!("#{t} ")).unwrap_or_default();
                        let body: String = e.body.chars().take(400).collect();
                        format!("- [{}] {task}{} ({}): {}", e.created_at, e.kind, e.author, body.replace('\n', " ⏎ "))
                    })
                    .collect();
                Reply::Text(if lines.is_empty() { "Nothing new.".into() } else { lines.join("\n") })
            }
            "wait_for_answer" => {
                let id = req_i64(a, "task_id")?;
                // Default: wait up to 8 hours. The human may be away; blocking is cheap (no tokens).
                let timeout = opt_i64(a, "timeout_seconds").unwrap_or(8 * 3600).clamp(5, 12 * 3600);
                let start = std::time::Instant::now();
                let deadline = start + std::time::Duration::from_secs(timeout as u64);
                let progress = a.get("__progress").cloned();
                let mut tick = 0u64;
                loop {
                    let pending: Vec<_> = s.task_questions(id).await?.into_iter().filter(|q| q.answer.is_none()).collect();
                    if pending.is_empty() {
                        let qs = s.task_questions(id).await?;
                        break Reply::Json(json!({"all_answered": true, "questions": qs}));
                    }
                    if s.inbox_pending_for_task(id).await? > 0 {
                        break Reply::Json(json!({"all_answered": false, "pending": pending,
                            "hint": "A 📨 message for you arrived meanwhile (it is attached to this reply or follows it). Read it, act on it, then wait again if needed."}));
                    }
                    if std::time::Instant::now() >= deadline {
                        break Reply::Json(json!({"all_answered": false, "pending": pending,
                            "hint": "Still unanswered. Do other work or call wait_for_answer again."}));
                    }
                    let _ = s.heartbeat(id, me).await;
                    tick += 1;
                    // Every 30 s: a progress notification keeps the client and the SSH connection alive.
                    if let (Some(tok), true) = (&progress, tick % 6 == 0) {
                        let waited = start.elapsed().as_secs();
                        let _ = self.out.send(json!({"jsonrpc":"2.0","method":"notifications/progress","params":{
                            "progressToken": tok, "progress": waited, "total": timeout,
                            "message": format!("waiting for the human's answer ({} min)", waited / 60)}}));
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
            "finish_task" => {
                let t = s.finish(req_i64(a, "task_id")?, me, &req_str(a, "summary")?).await?;
                Reply::Text(if t.status == "review" {
                    format!("Task #{} is now waiting for human review{}. If anything of it is not committed or its branch not pushed yet, do that now. Merge it into the default branch once the human approves.", t.id, self.notified())
                } else {
                    format!("Task #{} is done.", t.id)
                })
            }
            "release_task" => {
                let t = s.release(req_i64(a, "task_id")?, me, &req_str(a, "reason")?).await?;
                Reply::Text(format!("Task #{} released back to To do.", t.id))
            }
            "set_status" => {
                let t = s.set_status(req_i64(a, "task_id")?, &req_str(a, "status")?, me, &opt_str(a, "note").unwrap_or_default()).await?;
                let merge = if t.status == "done" { " If its work is not in the default branch yet, merge and push it now (every repository you touched, no force push) and post_progress the result." } else { "" };
                Reply::Text(format!("Task #{} is now '{}'.{merge}", t.id, t.status))
            }
            "move_task" => {
                let id = req_i64(a, "task_id")?;
                let t = match (opt_str(a, "position"), opt_i64(a, "before_task_id")) {
                    (_, Some(before)) => s.move_task(id, opt_str(a, "status").as_deref(), Some(before), me).await?,
                    (Some(pos), None) => s.shift_task(id, &pos, me).await?,
                    (None, None) => bail!("give position (top, up, down, bottom) or before_task_id"),
                };
                Reply::Text(format!("Task #{} moved ({}).", t.id, t.status))
            }
            "add_comment" => {
                let id = req_i64(a, "task_id")?;
                let t = s.task(id).await?;
                s.event(Some(t.project_id), Some(id), "comment", me, &req_str(a, "body")?, json!({})).await?;
                Reply::Text("Comment added.".into())
            }
            "view_attachment" => self.view_attachment(req_i64(a, "attachment_id")?).await?,
            "attach_text" => {
                let id = req_i64(a, "task_id")?;
                let t = s.task(id).await?;
                let caption = opt_str(a, "caption").unwrap_or_default();
                let filename = req_str(a, "filename")?;
                let ev = s.event(Some(t.project_id), Some(id), "comment", me, &format!("Attached `{filename}`{}", if caption.is_empty() { String::new() } else { format!(": {caption}") }), json!({})).await?;
                let att = s.save_attachment(id, Some(ev), &filename, req_str(a, "content")?.as_bytes(), &caption, me).await?;
                Reply::Text(format!("Attached as #{}.", att.id))
            }
            "search_memory" => {
                let pid = match opt_str(a, "project") {
                    Some(slug) => Some(s.project(&slug).await?.id),
                    None => None,
                };
                Reply::Json(json!(s.search_memory(pid, &opt_str(a, "query").unwrap_or_default(), opt_str(a, "kind").as_deref()).await?))
            }
            "add_memory" => {
                let pid = match opt_str(a, "project") {
                    Some(slug) => Some(s.project(&slug).await?.id),
                    None => None,
                };
                let m = s
                    .add_memory(pid, &req_str(a, "kind")?, &req_str(a, "title")?, &req_str(a, "body")?, &opt_str(a, "tags").unwrap_or_default(), me, opt_i64(a, "supersedes"))
                    .await?;
                Reply::Text(format!("Saved {} #{}.", m.kind, m.id))
            }
            "update_memory" => {
                let m = s.memory(req_i64(a, "memory_id")?).await?;
                let m = s
                    .update_memory(
                        m.id,
                        &opt_str(a, "title").unwrap_or(m.title.clone()),
                        &opt_str(a, "body").unwrap_or(m.body.clone()),
                        &opt_str(a, "tags").unwrap_or(m.tags.clone()),
                        &opt_str(a, "status").unwrap_or(m.status.clone()),
                        me,
                    )
                    .await?;
                Reply::Json(json!(m))
            }
            "write_handoff" => {
                let p = s.project(&req_str(a, "project")?).await?;
                s.add_handoff(&p, opt_i64(a, "task_id"), me, &req_str(a, "summary")?, &opt_str(a, "next_steps").unwrap_or_default()).await?;
                Reply::Text("Handoff saved. The next session on any machine will see it in get_context.".into())
            }
            "link_commit" => {
                s.link_commit(req_i64(a, "task_id")?, me, &req_str(a, "sha")?, &req_str(a, "message")?, opt_str(a, "branch").as_deref(), opt_str(a, "url").as_deref())
                    .await?;
                Reply::Text("Commit linked.".into())
            }
            "report_usage" => {
                s.add_usage(req_i64(a, "task_id")?, me, opt_i64(a, "input_tokens").unwrap_or(0), opt_i64(a, "output_tokens").unwrap_or(0), a.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0))
                    .await?;
                Reply::Text("Usage recorded.".into())
            }
            _ => bail!("unknown tool '{name}'"),
        })
    }

    fn notified(&self) -> &'static str {
        let n = &self.store.cfg.notify;
        if n.ntfy_url.is_some() || n.telegram_bot_token.is_some() { " (the human got a push notification)" } else { "" }
    }

    async fn view_attachment(&self, id: i64) -> Result<Reply> {
        let att = self.store.attachment(id).await?;
        let bytes = self.store.read_attachment(&att).await?;
        let header = format!(
            "Attachment #{} `{}` ({}, {} bytes) by {} at {}{}",
            att.id,
            att.filename,
            att.mime,
            att.size,
            att.author,
            att.created_at,
            if att.caption.is_empty() { String::new() } else { format!("\nCaption: {}", att.caption) }
        );
        if att.mime.starts_with("image/") && att.mime != "image/svg+xml" {
            let max = self.store.cfg.agent_image_max_px;
            let (data, mime) = tokio::task::spawn_blocking(move || images::for_agent(&bytes, max)).await??;
            return Ok(Reply::Content(vec![
                json!({"type":"text","text":header}),
                json!({"type":"image","data":base64::engine::general_purpose::STANDARD.encode(data),"mimeType":mime}),
            ]));
        }
        if bytes.len() <= 256 * 1024 {
            if let Ok(text) = String::from_utf8(bytes) {
                return Ok(Reply::Text(format!("{header}\n\n{text}")));
            }
        }
        Ok(Reply::Text(format!("{header}\n\n(binary file, not shown; download it from {}/files/{})", self.store.cfg.base_url, att.id)))
    }
}

enum Reply {
    Json(Value),
    Text(String),
    Content(Vec<Value>),
}

pub fn branch_name(id: i64, title: &str) -> String {
    let mut slug = String::new();
    for c in title.to_lowercase().chars() {
        let c = match c {
            'á' | 'ä' => 'a',
            'č' => 'c',
            'ď' => 'd',
            'é' | 'ě' => 'e',
            'í' => 'i',
            'ľ' | 'ĺ' => 'l',
            'ň' => 'n',
            'ó' | 'ô' => 'o',
            'ŕ' | 'ř' => 'r',
            'š' => 's',
            'ť' => 't',
            'ú' | 'ů' => 'u',
            'ý' => 'y',
            'ž' => 'z',
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_matches('-').chars().take(40).collect();
    format!("task/{id}-{}", slug.trim_end_matches('-'))
}

// ---------------------------------------------------------------- arg helpers

fn req_str(a: &Value, k: &str) -> Result<String> {
    opt_str(a, k).filter(|s| !s.trim().is_empty()).ok_or_else(|| anyhow!("missing required argument '{k}'"))
}
fn opt_str(a: &Value, k: &str) -> Option<String> {
    a.get(k).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}
fn req_i64(a: &Value, k: &str) -> Result<i64> {
    opt_i64(a, k).ok_or_else(|| anyhow!("missing or invalid integer argument '{k}'"))
}
fn opt_i64(a: &Value, k: &str) -> Option<i64> {
    a.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().trim_start_matches('#').parse().ok())))
}
fn opt_bool(a: &Value, k: &str) -> Option<bool> {
    a.get(k).and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
}
fn vec_str(a: &Value, k: &str) -> Vec<String> {
    match a.get(k) {
        Some(Value::Array(v)) => v.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => vec![],
    }
}
fn vec_i64(a: &Value, k: &str) -> Vec<i64> {
    match a.get(k) {
        Some(Value::Array(v)) => v.iter().filter_map(|x| x.as_i64()).collect(),
        Some(Value::Number(n)) => n.as_i64().into_iter().collect(),
        _ => vec![],
    }
}

// ----------------------------------------------------------- tool definitions

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({"name": name, "description": description,
           "inputSchema": {"type": "object", "properties": props, "required": required}})
}

fn tools() -> Vec<Value> {
    let project = json!({"type":"string","description":"Project slug"});
    let task_id = json!({"type":"integer","description":"Task id (the number shown as #id)"});
    vec![
        tool("get_context", "Start of every session: project memory (decisions, conventions, gotchas), last handoffs, your tasks, ready tasks, recent human feedback.", json!({"project": project}), &["project"]),
        tool("list_projects", "List projects with task counts.", json!({"include_archived":{"type":"boolean"}}), &[]),
        tool("create_project", "Create a project. Only when the human asked for it or confirmed.", json!({"slug":{"type":"string"},"name":{"type":"string"},"description":{"type":"string"},"repo_url":{"type":"string"}}), &["slug"]),
        tool("list_tasks", "List tasks of a project in board order (To do order = the human's priority), optionally filtered by status.", json!({"project": project, "status":{"type":"array","items":{"type":"string","enum":["todo","in_progress","blocked","review","done","cancelled"]}}}), &["project"]),
        tool("get_task", "Full task: description, acceptance criteria, dependencies, questions and answers, attachments (images!), timeline incl. human review feedback.", json!({"task_id": task_id}), &["task_id"]),
        tool("create_task", "Create a task. priority 0=urgent 1=high 2=normal 3=low. criteria = acceptance criteria checklist.", json!({"project": project, "title":{"type":"string"}, "description":{"type":"string","description":"Markdown"}, "priority":{"type":"integer","minimum":0,"maximum":3}, "criteria":{"type":"array","items":{"type":"string"}}, "depends_on":{"type":"array","items":{"type":"integer"}}, "needs_review":{"type":"boolean","description":"Default true: finishing sends it to human review"}, "auto":{"type":"boolean","description":"May be picked up by an autonomous worker"}}), &["project","title"]),
        tool("update_task", "Edit a task: title, description, priority, add criteria, dependencies, git branch / PR url.", json!({"task_id": task_id, "title":{"type":"string"}, "description":{"type":"string"}, "priority":{"type":"integer"}, "add_criteria":{"type":"array","items":{"type":"string"}}, "add_depends_on":{"type":"array","items":{"type":"integer"}}, "remove_depends_on":{"type":"array","items":{"type":"integer"}}, "branch":{"type":"string"}, "pr_url":{"type":"string"}, "needs_review":{"type":"boolean"}, "auto":{"type":"boolean"}}), &["task_id"]),
        tool("claim_task", "Take a task before working on it (sets it In progress with a lease). Any tool call with this task_id renews the lease.", json!({"task_id": task_id}), &["task_id"]),
        tool("claim_next", "Claim the most important ready task of the project.", json!({"project": project}), &["project"]),
        tool("post_progress", "Record progress on a task the human can follow; optionally check off criteria ids.", json!({"task_id": task_id, "message":{"type":"string","description":"Markdown"}, "check_criteria":{"type":"array","items":{"type":"integer"}}}), &["task_id","message"]),
        tool("check_criterion", "Check (or uncheck with done=false) an acceptance criterion.", json!({"task_id": task_id, "criterion_id":{"type":"integer"}, "done":{"type":"boolean"}}), &["task_id","criterion_id"]),
        tool("ask_question", "Ask the human a question; they get a push notification and the task becomes blocked until answered.", json!({"task_id": task_id, "question":{"type":"string"}, "options":{"type":"array","items":{"type":"string"},"description":"Optional suggested answers"}}), &["task_id","question"]),
        tool("wait_for_answer", "Block until all questions on the task are answered (default up to 8 hours; timeout_seconds max 43200). The human answers on the web, often much later, so prefer waiting over ending your turn.", json!({"task_id": task_id, "timeout_seconds":{"type":"integer"}}), &["task_id"]),
        tool("finish_task", "Work is done: all criteria must be checked. Moves the task to human review (or done). Attach screenshots first for UI work.", json!({"task_id": task_id, "summary":{"type":"string","description":"What was done, how, how to verify (markdown)"}}), &["task_id","summary"]),
        tool("release_task", "Give a task back (cannot or should not continue).", json!({"task_id": task_id, "reason":{"type":"string"}}), &["task_id","reason"]),
        tool("set_status", "Force a status (e.g. cancelled). Prefer claim/finish/release.", json!({"task_id": task_id, "status":{"type":"string","enum":["todo","in_progress","blocked","review","done","cancelled"]}, "note":{"type":"string"}}), &["task_id","status"]),
        tool("move_task", "Reorder a task within its board column (the To do order is the human's priority; claim_next takes the top). Only reorder when the human asked for it or when planning a set of new tasks.", json!({"task_id": task_id, "position":{"type":"string","enum":["top","up","down","bottom"]}, "before_task_id":{"type":"integer","description":"Place directly before this task instead"}}), &["task_id"]),
        tool("add_comment", "Plain comment on a task.", json!({"task_id": task_id, "body":{"type":"string"}}), &["task_id","body"]),
        tool("view_attachment", "Look at an attachment (images are returned as images you can see, text files as text).", json!({"attachment_id":{"type":"integer"}}), &["attachment_id"]),
        tool("attach_text", "Attach a small generated text file (svg, md, log, json) to a task. For images/binary files use the upload command over SSH (see instructions).", json!({"task_id": task_id, "filename":{"type":"string"}, "content":{"type":"string"}, "caption":{"type":"string"}}), &["task_id","filename","content"]),
        tool("search_memory", "Search shared memory (decisions, conventions, gotchas, glossary, notes) of a project plus global memory.", json!({"query":{"type":"string"}, "project": project, "kind":{"type":"string","enum":["decision","convention","gotcha","glossary","note"]}}), &[]),
        tool("add_memory", "Save durable knowledge for all future sessions on all machines. decision = what was chosen, why, alternatives rejected. Omit project for global memory (applies to all projects).", json!({"kind":{"type":"string","enum":["decision","convention","gotcha","glossary","note"]}, "title":{"type":"string"}, "body":{"type":"string","description":"Markdown"}, "tags":{"type":"string","description":"comma separated"}, "project": project, "supersedes":{"type":"integer","description":"id of the memory this replaces"}}), &["kind","title","body"]),
        tool("update_memory", "Edit a memory entry or set its status (active, superseded, archived).", json!({"memory_id":{"type":"integer"}, "title":{"type":"string"}, "body":{"type":"string"}, "tags":{"type":"string"}, "status":{"type":"string","enum":["active","superseded","archived"]}}), &["memory_id"]),
        tool("write_handoff", "End of session: where you stopped and what is next, so a session on another machine can continue.", json!({"project": project, "summary":{"type":"string"}, "next_steps":{"type":"string"}, "task_id": task_id}), &["project","summary"]),
        tool("link_commit", "Link a git commit (and branch) to a task.", json!({"task_id": task_id, "sha":{"type":"string"}, "message":{"type":"string"}, "branch":{"type":"string"}, "url":{"type":"string"}}), &["task_id","sha","message"]),
        tool("updates", "What happened in the project since you last asked (comments, questions, progress, finished tasks, agent activity). As a dispatcher call it at the start of every reply to the human.", json!({"project": project}), &["project"]),
        tool("set_autopilot", "Turn the project's autopilot on or off. On: the server keeps up to max_agents agents working on To do tasks (top first) on online machines, without permission prompts, each in its own worktree; finished work goes to review. Only when the human asks.", json!({"project": project, "on":{"type":"boolean"}, "max_agents":{"type":"integer","minimum":1,"maximum":10}}), &["project","on"]),
        tool("machines", "Machines (workers) that can run agents: online, has the project checked out, live sessions, Claude Code version and the models it offers (ids for start_agent's model).", json!({"project": project}), &[]),
        tool("start_agent", "Dispatcher: start a Claude Code agent on a machine to work on a task (own branch + git worktree). Returns at once with the session id; the agent reports through harnessr. Ask the human before starting more than 3.", json!({"project": project, "task_id": task_id, "machine":{"type":"string","description":"Worker name; default: the online one with the project and the fewest sessions"}, "prompt":{"type":"string","description":"Instructions; default: claim the task, work on it, finish it"}, "mode":{"type":"string","enum":["default","acceptEdits","plan","bypassPermissions"],"description":"Permission mode, default bypassPermissions (no prompts; the agent works in its own worktree)"}, "model":{"type":"string","description":"opus, fable, sonnet, haiku (newest of each) or a version, e.g. claude-opus-5-6, claude-opus-5, claude-sonnet-5-6; default: the machine's default"}, "worktree":{"type":"boolean","description":"Default true"}}), &["project"]),
        tool("agents", "Dispatcher: agent sessions (live first) with status, whether one waits for a permission, the tail of its output and its web link.", json!({"project": project}), &[]),
        tool("agent_output", "Dispatcher: the recent transcript of an agent session (its messages, tool calls, prompts).", json!({"session_id":{"type":"string"}}), &["session_id"]),
        tool("message_agent", "Tell a running agent something without stopping it: it gets the message at its next tool call (or as a new prompt when idle). Target a session, or a task (whoever works on it, also in Zed). interrupt=true cancels its current step first.", json!({"session_id":{"type":"string"}, "task_id": task_id, "text":{"type":"string"}, "interrupt":{"type":"boolean"}}), &["text"]),
        tool("stop_agent", "Dispatcher: end an agent session.", json!({"session_id":{"type":"string"}}), &["session_id"]),
        tool("report_usage", "Add token usage / cost spent on a task (if known).", json!({"task_id": task_id, "input_tokens":{"type":"integer"}, "output_tokens":{"type":"integer"}, "cost_usd":{"type":"number"}}), &["task_id"]),
    ]
}

fn instructions(ssh: &str, agent: &str) -> String {
    format!(
        r#"harnessr = shared task board + memory across all of the user's machines. You are agent "{agent}".

Project: the slug is in the file `.harnessr` at the repo root (first line). If missing, call list_projects and match the repo directory name; if nothing matches, ask the user before create_project.

Workflow:
1. At the start of a session call get_context(project). Follow its memory (decisions, conventions, gotchas) and read the last handoff and recent human feedback.
2. Before working on a task, claim_task (or claim_next, which takes the top of the To do column — the human orders that column by priority). Read it with get_task; look at every image attachment with view_attachment (mockups, references, review screenshots).
3. While working: post_progress at meaningful steps, check acceptance criteria as you meet them, link_commit for commits (suggested branch task/<id>-<slug>). Your lease lasts a limited time and is renewed by any call with the task_id.
4. Unsure about a product/design decision? ask_question instead of guessing, then continue with work that does not depend on the answer; when nothing is left, call wait_for_answer (it blocks for up to hours until the human answers on the web) instead of ending your turn.
5. UI / graphics work: take screenshots of the result and upload them (see below) before finish_task, so the human can review visually.
6. Commit everything and push the task branch, then finish_task with a summary (what, how to verify). Review feedback comes back as a 'review' event and the task returns to todo. Approval by the human (on the web, or in the chat with you) means the work belongs in the default branch: merge and push it in every repository you touched, without asking again and without force pushing, and post_progress the result.
7. Record lasting decisions/conventions/gotchas with add_memory (search_memory first to avoid duplicates; use supersedes when one changes).
8. Before the session ends, write_handoff.

Messages marked 📨 (from the human or a dispatcher) can arrive with any tool result while you work. They do not mean stop: take them into account and carry on.

Other agents: get_context shows whether the project's autopilot is on and which agents are running. With autopilot on, To do tasks are picked up by agents automatically: do not start agents for them and do not claim them yourself unless the human asks. You may also hand work to agents on your own when it helps (several independent tasks, long work while you keep talking with the human) — no special request from the human needed: create or pick the task and start_agent; you then stay free to talk. While agents are running, call updates(project) at the start of each reply and tell the human what needs them (questions, reviews, finished tasks, failures). Pass the human's remarks about an agent's work to it with message_agent (a human comment on a task already reaches the agent on it).

The human often writes Slovak/Czech shorthand: "zober (si) ďalší task" / "vezmi další task" = claim_next and work on it; "pracuj na #12" / "zober #12" = claim_task 12; "čo je rozrobené?" / "stav" = get_context and summarize; "zapíš si / zapamätaj si" = add_memory; "končím" / "odovzdaj" = post_progress + write_handoff (release tasks you will not continue). Never reorder the To do column unless asked.

Uploading images or files from your machine (run in your shell, one file per command; stdin is streamed over SSH):
  {ssh} upload --task <id> --name shot.png --caption "what it shows" < path/to/shot.png
It prints the attachment id. Use it for screenshots of UI work, before/after images, generated assets."#
    )
}

// ------------------------------------------------------------------ prompts
// Exposed as slash commands, e.g. /mcp__harness__next in Claude Code.

fn prompts() -> Value {
    let task = json!([{"name": "task_id", "description": "Task number, e.g. 12", "required": true}]);
    let text = json!([{"name": "text", "description": "What to remember", "required": true}]);
    json!([
        {"name": "next", "title": "Take the next task", "description": "Claim the top task of the To do column and work on it"},
        {"name": "task", "title": "Work on a task", "description": "Claim a specific task and work on it", "arguments": task},
        {"name": "status", "title": "Project status", "description": "Summarize what is in progress, in review, blocked and waiting for answers"},
        {"name": "handoff", "title": "Wrap up", "description": "Report progress, link commits and write a handoff before leaving"},
        {"name": "remember", "title": "Remember", "description": "Store a decision / convention / gotcha in the shared memory", "arguments": text},
    ])
}

fn prompt_get(params: &Value) -> Result<Value, Value> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let arg = |k: &str| params.get("arguments").and_then(|a| a.get(k)).and_then(Value::as_str).unwrap_or("").trim().trim_start_matches('#').to_string();
    const PROJECT: &str = "The project slug is in `.harnessr` at the repo root.";
    let (desc, text) = match name {
        "next" => ("Take the next task", format!("{PROJECT} If you have not done so in this session, call get_context first. Then call claim_next, read the task with get_task and look at its image attachments with view_attachment. Work on it following the harnessr workflow (post_progress, acceptance criteria, screenshots for UI work) and finish with finish_task. If nothing is available, tell me what is in review or blocked.")),
        "task" => {
            let id = arg("task_id");
            if id.is_empty() {
                return Err(json!({"code": -32602, "message": "task_id is required"}));
            }
            ("Work on a task", format!("{PROJECT} Work on harnessr task #{id}: call get_context if you have not yet, then claim_task {id}, read it with get_task and view its image attachments. Follow the harnessr workflow and finish with finish_task."))
        }
        "status" => ("Project status", format!("{PROJECT} Call get_context and give me a short summary: what is in progress (and by which machine), what waits for my review, what is blocked, open questions for me, and the last handoff. Do not change anything.")),
        "handoff" => ("Wrap up", format!("{PROJECT} I am leaving this machine. For every task you claimed: post_progress with the current state, link_commit for commits you made, and release_task if it is not finished. Then write_handoff (what was done, what is left, where to continue). Record lasting decisions with add_memory.")),
        "remember" => {
            let t = params.get("arguments").and_then(|a| a.get("text")).and_then(Value::as_str).unwrap_or("").trim().to_string();
            ("Remember", format!("{PROJECT} Store this in the harnessr memory with add_memory (search_memory first; if it replaces an older entry use supersedes, pick a fitting kind): {t}"))
        }
        _ => return Err(json!({"code": -32602, "message": format!("unknown prompt: {name}")})),
    };
    Ok(json!({"description": desc, "messages": [{"role": "user", "content": {"type": "text", "text": text}}]}))
}
