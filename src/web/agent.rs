//! Agent sessions, file browser and git — the "workspace" part of the web UI.

use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use base64::Engine;
use futures_util::stream::{self, Stream, StreamExt};
use minijinja::context;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_stream::wrappers::BroadcastStream;

use super::{back, App, Upload, R};
use crate::store::human;
use crate::hub::default_prompt;
use crate::i18n::t;
use crate::worker::worktree_task;

const WS_TIMEOUT: Duration = Duration::from_secs(30);

// ------------------------------------------------------------ start session

#[derive(Deserialize)]
pub struct StartForm {
    worker: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    model: String,
    worktree: Option<String>,
    #[serde(default)]
    prompt: String,
    dispatcher: Option<String>,
}

pub async fn start_task_session(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<StartForm>) -> R {
    let task = app.store.task(id).await?;
    let project = app.store.project_by_id(task.project_id).await?;
    let mode = if f.mode.is_empty() { "default" } else { &f.mode };
    let s = app.hub.start_session(&f.worker, &project.slug, Some(&task), mode, &f.model, f.worktree.is_some().then_some(task.id), &f.prompt, false, "agent", &human()).await?;
    back(format!("/s/{}", s.id))
}

#[derive(Deserialize)]
pub struct GiveForm {
    session: String,
    #[serde(default)]
    note: String,
}

/// Gives a task nobody has to an agent that is already running.
pub async fn give_task(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<GiveForm>) -> R {
    app.hub.hand_over(id, &f.session, &f.note).await?;
    back(format!("/s/{}", f.session))
}

pub async fn start_project_session(State(app): State<App>, Path(slug): Path<String>, Form(f): Form<StartForm>) -> R {
    let mode = if f.mode.is_empty() { "default" } else { &f.mode };
    let (role, prompt) = if f.dispatcher.is_some() {
        ("dispatcher", crate::hub::dispatcher_prompt(&slug, &f.prompt, &f.worker))
    } else {
        ("agent", f.prompt.clone())
    };
    let s = app.hub.start_session(&f.worker, &slug, None, mode, &f.model, None, &prompt, false, role, &human()).await?;
    back(format!("/s/{}", s.id))
}

/// Data for the "start agent session" form on task/board pages.
pub async fn start_form_ctx(app: &App, slug: &str, task: Option<&crate::model::Task>) -> anyhow::Result<Value> {
    let rows = app.store.workers_for_project(slug).await?;
    // Models each machine's Claude Code offers (reported by the worker), for the model picker.
    let models: serde_json::Map<String, Value> = rows
        .iter()
        .filter_map(|w| {
            let info: Value = serde_json::from_str(&w.claude).ok()?;
            info["models"].as_array().filter(|a| !a.is_empty()).map(|a| (w.name.clone(), Value::Array(a.clone())))
        })
        .collect();
    let workers: Vec<String> = rows.into_iter().map(|w| w.name).collect();
    Ok(json!({"workers": workers, "models": models, "prompt": default_prompt(task, slug)}))
}

// --------------------------------------------------------------- workspace

#[derive(Deserialize)]
pub struct FilesQuery {
    worker: Option<String>,
    root: Option<String>,
}

/// Session page: chat + files + changes.
pub async fn session_page(State(app): State<App>, Path(id): Path<String>) -> R {
    let s = app.store.agent_session(&id).await?;
    let project = app.store.project_by_id(s.project_id).await?;
    let task = match s.task_id {
        Some(t) => app.store.task(t).await.ok(),
        None => None,
    };
    let online = app.hub.is_online(&s.worker);
    // Ended sessions: browse the worktree / repo directly.
    let root = if !matches!(s.status.as_str(), "ended" | "error") {
        format!("session:{}", s.id)
    } else {
        match worktree_task(&s.cwd) {
            Some(t) => format!("worktree:{t}"),
            None => "repo".into(),
        }
    };
    let roots = browse_roots(&app, s.project_id, &s.worker, Some((&root, &s.cwd))).await?;
    app.page(
        "workspace.html",
        context! { session => s, project, task, worker => s.worker, root, roots, online,
                   i18n => js_strings() },
    )
}

/// Link to the files of a task: the worktree its latest session works in, or else the main folder.
pub fn files_url(slug: &str, sessions: &[crate::model::AgentSession]) -> String {
    match sessions.iter().find_map(|s| worktree_task(&s.cwd).map(|t| (&s.worker, t))) {
        Some((w, t)) => format!("/p/{slug}/files?worker={w}&root=worktree:{t}"),
        None => format!("/p/{slug}/files"),
    }
}

/// Folders the file browser can show on a machine: the agent's own (session page), the main checkout, task worktrees.
async fn browse_roots(app: &App, project_id: i64, worker: &str, own: Option<(&str, &str)>) -> anyhow::Result<Vec<Value>> {
    let own_tree = own.and_then(|(_, cwd)| worktree_task(cwd));
    let mut out = vec![];
    if let (Some((root, _)), Some(task)) = (own, own_tree) {
        out.push(json!({"value": root, "label": format!("{} (task-{task})", t("ws.root_agent"))}));
    }
    // A live session in the main checkout is browsed as "session:…", but it is the same folder.
    let main = own.filter(|_| own_tree.is_none()).map_or("repo", |(root, _)| root);
    out.push(json!({"value": main, "label": t("ws.root_repo")}));
    for (cwd, title) in app.store.worktrees(project_id, worker).await? {
        if let Some(task) = worktree_task(&cwd).filter(|x| own_tree != Some(*x)) {
            let title: String = title.chars().take(50).collect();
            out.push(json!({"value": format!("worktree:{task}"), "label": format!("{title} (task-{task})")}));
        }
    }
    Ok(out)
}

/// Repository browser without an agent.
pub async fn files_page(State(app): State<App>, Path(slug): Path<String>, Query(q): Query<FilesQuery>) -> R {
    let project = app.store.project(&slug).await?;
    let workers: Vec<String> = app.store.workers_for_project(&slug).await?.into_iter().map(|w| w.name).collect();
    let worker = q.worker.filter(|w| !w.is_empty()).or_else(|| workers.first().cloned());
    let online = worker.as_deref().is_some_and(|w| app.hub.is_online(w));
    let root = q.root.filter(|r| !r.is_empty()).unwrap_or_else(repo);
    let roots = match &worker {
        Some(w) => browse_roots(&app, project.id, w, None).await?,
        None => vec![],
    };
    // A worktree of another machine (the machine was switched): back to the main folder.
    let root = if roots.iter().any(|r| r["value"] == root.as_str()) { root } else { repo() };
    app.page(
        "workspace.html",
        context! { session => Value::Null, project, task => Value::Null, worker, workers, online,
                   root, roots, i18n => js_strings() },
    )
}

/// UI strings used by workspace.js.
fn js_strings() -> Value {
    let keys = [
        "ws.send", "ws.to_bottom", "ws.question", "ws.answer", "ws.skip", "ws.other_ph", "ws.answered", "ws.skipped", "ws.open_link", "ws.done", "ws.restart", "ws.restart_ph", "ws.cancel", "ws.stop", "ws.prompt_ph", "ws.files", "ws.changes", "ws.history", "ws.filter_ph", "ws.no_changes",
        "ws.commit", "ws.commit_ph", "ws.push", "ws.unmerged", "ws.merge", "ws.merge_push", "ws.merge_confirm", "ws.merged", "ws.in_sync", "ws.refresh", "ws.attach", "ws.attached", "ws.binary", "ws.download", "ws.close_file", "ws.rendered",
        "ws.source", "ws.thinking", "ws.plan", "ws.permission", "ws.status.starting", "ws.status.idle", "ws.status.running", "ws.status.waiting",
        "ws.status.ended", "ws.status.error", "ws.turn_end", "ws.offline", "ws.select_file", "ws.too_large", "ws.truncated",
        "ws.stop_confirm", "ws.loading_older", "ws.whole_diff", "ws.copied", "ws.you", "ws.agent", "ws.copy_path",
        "ws.send_note", "ws.inbox_waiting", "ws.inbox_hook", "ws.inbox_prompt", "ws.now_on", "ws.ignored", "ws.inbox_delete", "ws.image_add", "ws.image_remove",
    ];
    let mut m = serde_json::Map::new();
    for k in keys {
        m.insert(k.into(), json!(t(k)));
    }
    Value::Object(m)
}

// --------------------------------------------------------------------- SSE

#[derive(Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    after: i64,
    /// Only the last `tail` events (older ones come from `session_history` when the user scrolls up).
    #[serde(default)]
    tail: i64,
}

/// What the chat in the browser does not use: raw tool results (a screenshot the agent looked at is in an event
/// three times) and very long outputs.
pub fn slim_event(data: &str) -> String {
    const MAX_TEXT: usize = 6000;
    let Ok(mut v) = serde_json::from_str::<Value>(data) else { return data.to_string() };
    if v["kind"] != "update" {
        return data.to_string();
    }
    let Some(u) = v.get_mut("update").and_then(Value::as_object_mut) else { return data.to_string() };
    u.remove("rawOutput");
    u.remove("_meta");
    if let Some(raw) = u.remove("rawInput") {
        if let Some(cmd) = raw["command"].as_str() {
            u.insert("rawInput".into(), json!({"command": cmd.chars().take(MAX_TEXT).collect::<String>()}));
        }
    }
    for c in u.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(text) = c["content"]["text"].as_str().filter(|t| t.len() > MAX_TEXT) {
            let cut: String = text.chars().take(MAX_TEXT).collect();
            c["content"]["text"] = json!(format!("{cut}\n…"));
        }
    }
    v.to_string()
}

fn sse(seq: i64, data: &str) -> Event {
    Event::default().id(seq.to_string()).data(slim_event(data))
}

pub async fn session_events(State(app): State<App>, Path(id): Path<String>, Query(q): Query<EventsQuery>, headers: HeaderMap) -> R {
    app.store.agent_session(&id).await?;
    // Subscribe first so nothing falls between the replay and the live stream.
    let live = app.hub.subscribe(&id);
    // A reconnecting browser says what it has already got.
    let resumed = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<i64>().ok());
    let mut head: Vec<Event> = vec![];
    let past = match resumed {
        Some(after) => app.store.session_events(&id, after).await?,
        None if q.tail > 0 => {
            let page = app.store.session_events_before(&id, i64::MAX, q.tail).await?;
            let first = page.first().map(|(s, _)| *s).unwrap_or(0);
            // The state (status, modes, models) set before the page, and where older events start.
            for data in app.store.session_status_before(&id, first).await? {
                head.push(Event::default().event("prelude").data(data));
            }
            page
        }
        None => app.store.session_events(&id, q.after).await?,
    };
    let last = past.last().map(|(s, _)| *s).unwrap_or(resumed.unwrap_or(q.after));
    // After the page: where older events start (the browser loads them when scrolled up).
    let first = (resumed.is_none() && q.tail > 0).then(|| Event::default().event("first").data(past.first().map_or(0, |(s, _)| *s).to_string()));
    let replay = stream::iter(head.into_iter().chain(past.iter().map(|(seq, data)| sse(*seq, data))).chain(first).map(Ok::<_, Infallible>).collect::<Vec<_>>());
    let live = BroadcastStream::new(live).filter_map(move |m| async move {
        match m {
            Ok((seq, data)) if seq > last => Some(Ok(sse(seq, &data))),
            _ => None,
        }
    });
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = Box::pin(replay.chain(live));
    let mut resp = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20))).into_response();
    resp.headers_mut().insert("X-Accel-Buffering", "no".parse().unwrap());
    Ok(resp)
}

/// POST /api/sessions/{id}/images: images for the next chat message (multipart). The message then names their ids and
/// the agent looks at them with `view_attachment`, so it works for a busy agent too.
pub async fn chat_images(State(app): State<App>, Path(id): Path<String>, up: Upload) -> R {
    let mut ids = Vec::new();
    for (name, data) in &up.files {
        ids.push(app.store.save_chat_image(&id, name, data).await?);
    }
    Ok(Json(json!({"ids": ids})).into_response())
}

/// POST /api/sessions/{id}/{action}  (prompt | permission | cancel | stop | mode | model)
#[derive(Deserialize)]
pub struct HistoryQuery {
    before: i64,
    #[serde(default)]
    limit: Option<i64>,
}

/// Older events of the chat, loaded when the user scrolls up.
pub async fn session_history(State(app): State<App>, Path(id): Path<String>, Query(q): Query<HistoryQuery>) -> R {
    app.store.agent_session(&id).await?;
    let page = app.store.session_events_before(&id, q.before, q.limit.unwrap_or(300).clamp(1, 2000)).await?;
    let events: Vec<Value> = page.iter().map(|(seq, data)| json!([seq, slim_event(data)])).collect();
    Ok(Json(json!({"events": events})).into_response())
}

pub async fn session_action(State(app): State<App>, Path((id, action)): Path<(String, String)>, Json(body): Json<Value>) -> R {
    if !matches!(action.as_str(), "prompt" | "permission" | "cancel" | "stop" | "mode" | "model" | "config" | "elicit" | "inbox" | "inbox_delete" | "restart") {
        return Err(anyhow::anyhow!("unknown action").into());
    }
    if action == "inbox" {
        let text = body["text"].as_str().filter(|t| !t.trim().is_empty()).ok_or_else(|| anyhow::anyhow!("empty message"))?;
        let r = app.hub.send_to_session(&id, &human(), text, body["interrupt"].as_bool().unwrap_or(false)).await?;
        return Ok(Json(r).into_response());
    }
    if action == "inbox_delete" {
        app.hub.delete_from_inbox(&id, body["id"].as_i64().ok_or_else(|| anyhow::anyhow!("missing id"))?).await?;
        return Ok(Json(json!({"ok": true})).into_response());
    }
    if action == "restart" {
        // An ended session cannot be revived: start a new one like it (same machine, task, mode, worktree).
        let s = app.store.agent_session(&id).await?;
        if !matches!(s.status.as_str(), "ended" | "error") {
            return Err(anyhow::anyhow!("session is still running").into());
        }
        // Someone already started a new one on this task (another tab, a dispatcher): go there instead.
        if let Some(t) = s.task_id {
            let live = app.store.agent_sessions(None, Some(t), 20).await?;
            if let Some(l) = live.iter().find(|l| !matches!(l.status.as_str(), "ended" | "error") && l.role == s.role && l.task_id == Some(t)) {
                return Ok(Json(json!({"id": l.id})).into_response());
            }
        }
        let project = app.store.project_by_id(s.project_id).await?;
        let task = match s.task_id {
            Some(t) => Some(app.store.task(t).await?),
            None => None,
        };
        let text = body["text"].as_str().unwrap_or("").trim().to_string();
        let prompt = if s.role == "dispatcher" {
            crate::hub::dispatcher_prompt(&project.slug, &text, &s.worker)
        } else if text.is_empty() {
            crate::hub::default_prompt(task.as_ref(), &project.slug)
        } else {
            text
        };
        // The same folder, even when the agent moved on to another task in it: its work may not be committed yet.
        let worktree = worktree_task(&s.cwd);
        let mode = body["mode"].as_str().filter(|m| !m.is_empty()).unwrap_or(if s.mode.is_empty() { "default" } else { &s.mode });
        let model = body["model"].as_str().unwrap_or("");
        let new = app
            .hub
            .start_session(&s.worker, &project.slug, task.as_ref(), mode, model, worktree, &prompt, false, &s.role, &human())
            .await?;
        return Ok(Json(json!({"id": new.id})).into_response());
    }
    let res = app.hub.session_action(&id, &action, body).await;
    if action == "stop" {
        // The worker may already be gone: end the session anyway.
        if res.is_err() {
            app.hub.session_event(&id, json!({"kind": "status", "status": "ended"})).await;
        }
        return Ok(Json(json!({"ok": true})).into_response());
    }
    Ok(Json(res?).into_response())
}

// ---------------------------------------------------------- files and git

#[derive(Deserialize)]
pub struct WsQuery {
    #[serde(default = "repo")]
    root: String,
    path: Option<String>,
    /// Set by the download link: any size, saved instead of shown.
    dl: Option<String>,
}

fn repo() -> String {
    "repo".into()
}

pub async fn ws_tree(State(app): State<App>, Path((worker, slug)): Path<(String, String)>, Query(q): Query<WsQuery>) -> R {
    let v = app.hub.request(&worker, "fs.tree", json!({"project": slug, "root": q.root}), WS_TIMEOUT).await?;
    Ok(Json(v).into_response())
}

/// Raw file bytes (for <img>, downloads and text viewing).
pub async fn ws_raw(State(app): State<App>, Path((worker, slug)): Path<(String, String)>, Query(q): Query<WsQuery>, headers: HeaderMap) -> R {
    let path = q.path.unwrap_or_default();
    let media = mime_guess::from_path(&path).first().is_some_and(|m| matches!(m.type_().as_str(), "video" | "audio"));
    if media || q.dl.is_some() {
        let ask = json!({"project": slug, "root": q.root, "path": path});
        if let Some(r) = raw_stream(&app, &worker, ask, &path, q.dl.is_some(), &headers).await? {
            return Ok(r);
        }
    }
    let v = app.hub.request(&worker, "fs.read", json!({"project": slug, "root": q.root, "path": path}), Duration::from_secs(60)).await?;
    let data = base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or(""))?;
    let binary = v["binary"].as_bool().unwrap_or(true);
    let mime = if binary { mime_guess::from_path(&path).first_or_octet_stream().essence_str().to_string() } else { "text/plain; charset=utf-8".into() };
    // Never let repo content (svg/html) run as our origin.
    let mime = if mime == "image/svg+xml" || mime.starts_with("text/html") { "text/plain; charset=utf-8".into() } else { mime };
    let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().replace('"', "")).unwrap_or_default();
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, format!("inline; filename=\"{name}\""))
        .header("X-Harnessr-Binary", if binary { "1" } else { "0" })
        .header("X-Content-Type-Options", "nosniff")
        .header("Content-Security-Policy", "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(data))?)
}

/// A file of any size read from the machine piece by piece, as fast as the browser takes it, with byte ranges so
/// videos can seek. None = the worker is too old for that.
async fn raw_stream(app: &App, worker: &str, ask: Value, path: &str, download: bool, headers: &HeaderMap) -> anyhow::Result<Option<Response>> {
    const PIECE: u64 = 512 * 1024;
    let piece = move |offset: u64, len: u64| {
        let mut p = ask.clone();
        p["offset"] = json!(offset);
        p["len"] = json!(len);
        p
    };
    let stat = app.hub.request(worker, "fs.read", piece(0, 0), Duration::from_secs(60)).await?;
    let (Some(_), Some(size)) = (stat["offset"].as_u64(), stat["size"].as_u64()) else { return Ok(None) };

    let mime = mime_guess::from_path(path).first_or_octet_stream().essence_str().to_string();
    let mime = if download { "application/octet-stream".into() } else { mime };
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().replace('"', "")).unwrap_or_default();
    let res = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, format!("{}; filename=\"{name}\"", if download { "attachment" } else { "inline" }))
        .header(header::ACCEPT_RANGES, "bytes")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::CACHE_CONTROL, "no-store")
        // nginx would otherwise pull the whole file from the machine, also when only a moment of it is watched.
        .header("X-Accel-Buffering", "no");
    let (res, start, end) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| super::byte_range(v, size)) {
        Some(Ok((a, b))) => (res.status(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{size}")), a, b + 1),
        Some(Err(())) => {
            return Ok(Some(
                Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE).header(header::CONTENT_RANGE, format!("bytes */{size}")).body(Body::empty())?,
            ))
        }
        None => (res, 0, size),
    };
    let (hub, worker) = (app.hub.clone(), worker.to_string());
    let body = futures_util::stream::try_unfold(start, move |at| {
        let (hub, worker, p) = (hub.clone(), worker.clone(), piece(at, PIECE.min(end - at)));
        async move {
            if at >= end {
                return Ok(None);
            }
            let v = hub.request(&worker, "fs.read", p, Duration::from_secs(60)).await?;
            let data = base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or(""))?;
            if data.is_empty() {
                anyhow::bail!("the file got shorter while it was read");
            }
            let next = at + data.len() as u64;
            Ok(Some((data, next)))
        }
    });
    Ok(Some(res.header(header::CONTENT_LENGTH, end - start).body(Body::from_stream(body))?))
}

pub async fn ws_git_get(State(app): State<App>, Path((worker, slug, op)): Path<(String, String, String)>, Query(q): Query<WsQuery>) -> R {
    if !matches!(op.as_str(), "status" | "diff" | "log") {
        return Err(anyhow::anyhow!("unknown git operation").into());
    }
    let v = app.hub.request(&worker, &format!("git.{op}"), json!({"project": slug, "root": q.root, "path": q.path}), WS_TIMEOUT).await?;
    Ok(Json(v).into_response())
}

pub async fn ws_git_post(State(app): State<App>, Path((worker, slug, op)): Path<(String, String, String)>, Json(mut body): Json<Value>) -> R {
    if !matches!(op.as_str(), "commit" | "push" | "pull" | "fetch" | "merge") {
        return Err(anyhow::anyhow!("unknown git operation").into());
    }
    body["project"] = json!(slug);
    let v = app.hub.request(&worker, &format!("git.{op}"), body, Duration::from_secs(120)).await?;
    Ok(Json(v).into_response())
}

#[derive(Deserialize)]
pub struct AttachBody {
    root: String,
    path: String,
    task_id: i64,
    #[serde(default)]
    caption: String,
}

/// Copies a file from the worker's checkout into the task's attachments.
pub async fn ws_attach(State(app): State<App>, Path((worker, slug)): Path<(String, String)>, Json(b): Json<AttachBody>) -> R {
    let task = app.store.task(b.task_id).await?;
    let v = app.hub.request(&worker, "fs.read", json!({"project": slug, "root": b.root, "path": b.path}), Duration::from_secs(60)).await?;
    let data = base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or(""))?;
    let name = std::path::Path::new(&b.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let body = if b.caption.is_empty() { format!("`{}`", b.path) } else { b.caption.clone() };
    let ev = app.store.event(Some(task.project_id), Some(task.id), "comment", &crate::store::human(), &body, json!({})).await?;
    let a = app.store.save_attachment(task.id, Some(ev), &name, &data, &b.caption, &crate::store::human()).await?;
    Ok(Json(json!({"attachment": a.id})).into_response())
}

pub async fn workers_api(State(app): State<App>) -> R {
    let mut v = json!(app.store.workers().await?);
    if let Some(list) = v.as_array_mut() {
        for w in list {
            let name = w["name"].as_str().unwrap_or("").to_string();
            w["rdp"] = json!(app.hub.worker_rdp(&name));
        }
    }
    Ok(Json(v).into_response())
}
