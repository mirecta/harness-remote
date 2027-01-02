//! "Storage": what takes space on the server (finished tasks) and on the machines (worktrees, builds).

use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::{Form, Json};
use minijinja::context;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use super::{back, App, R};
use crate::i18n::t;
use crate::store::human;

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    project: String,
    #[serde(default)]
    days: i64,
    #[serde(default)]
    skipped: i64,
}

pub async fn page(State(app): State<App>, Query(q): Query<PageQuery>) -> R {
    let mut tasks = app.store.finished_tasks().await?;
    let mut projects: Vec<String> = tasks.iter().map(|x| x.project.clone()).collect();
    projects.sort();
    projects.dedup();
    let since = (chrono::Utc::now() - chrono::Duration::days(q.days.clamp(0, 3650))).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    tasks.retain(|x| (q.project.is_empty() || x.project == q.project) && (q.days <= 0 || x.finished_at < since));
    let files: i64 = tasks.iter().map(|x| x.file_bytes).sum();
    let chats: i64 = tasks.iter().map(|x| x.chat_bytes).sum();
    let machines: Vec<Value> =
        app.store.workers().await?.into_iter().map(|w| json!({"name": w.name, "online": app.hub.is_online(&w.name)})).collect();
    let auto = app.hub.cleanup_enabled().await;
    app.page(
        "storage.html",
        context! { tasks, projects, project => q.project, days => q.days, files, chats, machines, auto, skipped => q.skipped },
    )
}

/// Bulk actions on the ticked finished tasks. The form repeats `id`, so it is read by hand.
pub async fn tasks(State(app): State<App>, Form(f): Form<Vec<(String, String)>>) -> R {
    let get = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or("");
    let ids: Vec<i64> = f.iter().filter(|(n, _)| n == "id").filter_map(|(_, v)| v.parse().ok()).collect();
    let mut skipped = 0;
    for id in ids {
        let done = match get("action") {
            "files" => app.store.delete_task_files(id, &human()).await?,
            "tasks" => app.store.delete_finished_task(id, &human()).await?,
            _ => false,
        };
        skipped += i64::from(!done);
    }
    let days: i64 = get("days").parse().unwrap_or(0);
    let project: String = get("project").chars().filter(|c| c.is_alphanumeric() || "-_.".contains(*c)).collect();
    back(format!("/storage?project={project}&days={days}&skipped={skipped}"))
}

#[derive(Deserialize)]
pub struct AutoForm {
    on: Option<String>,
}

pub async fn auto(State(app): State<App>, Form(f): Form<AutoForm>) -> R {
    app.store.set_setting("worktree_cleanup", if f.on.is_some() { "on" } else { "off" }).await?;
    back("/storage#machines")
}

fn old_worker(e: anyhow::Error) -> anyhow::Error {
    if e.to_string().contains("unknown method") { anyhow::anyhow!(t("stor.old_worker")) } else { e }
}

pub async fn machine(State(app): State<App>, Path(worker): Path<String>) -> R {
    let mut v = app.hub.request(&worker, "wt.list", json!({"sizes": true}), Duration::from_secs(600)).await.map_err(old_worker)?;
    for it in v["items"].as_array_mut().into_iter().flatten() {
        if it["kind"] != "worktree" {
            continue;
        }
        let path = it["path"].as_str().unwrap_or("").to_string();
        let (tasks, live) = app.store.worktree_tasks(&worker, &path, it["task"].as_i64()).await?;
        // Why it is still here, and what removing it would lose.
        let mut keep: Vec<String> = Vec::new();
        let mut lose: Vec<String> = Vec::new();
        let dirty = it["dirty"].as_i64().unwrap_or(0);
        if dirty > 0 {
            lose.push(format!("{}: {dirty}", t("stor.dirty")));
        }
        let extra: Vec<&str> = it["extra"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        if !extra.is_empty() {
            lose.push(format!("{}: {}", t("stor.extra"), extra.join(", ")));
        }
        if let Some(e) = it["error"].as_str().filter(|e| !e.is_empty()) {
            lose.push(e.to_string());
        }
        keep.extend(lose.iter().cloned());
        if it["merged"] != true {
            keep.push(t("stor.unmerged"));
        }
        if live {
            keep.push(t("stor.live"));
        } else if let Some(who) = it["in_use"].as_str() {
            keep.push(format!("{}: {who}", t("stor.in_use")));
        }
        let open: Vec<String> = tasks.iter().filter(|x| !matches!(x.status.as_str(), "done" | "cancelled")).map(|x| format!("#{}", x.id)).collect();
        if !open.is_empty() {
            keep.push(format!("{} {}", t("stor.open_tasks"), open.join(", ")));
        }
        it["tasks"] = json!(tasks.iter().map(|x| json!({"id": x.id, "title": x.title})).collect::<Vec<_>>());
        it["busy"] = json!(live || it["in_use"].is_string());
        it["keep"] = json!(keep);
        it["lose"] = json!(lose);
    }
    Ok(Json(v).into_response())
}

#[derive(Deserialize)]
pub struct ActionBody {
    path: String,
    #[serde(default)]
    force: bool,
}

pub async fn machine_action(State(app): State<App>, Path((worker, op)): Path<(String, String)>, Json(b): Json<ActionBody>) -> R {
    let method = match op.as_str() {
        "remove" => "wt.remove",
        "clean" => "wt.clean",
        _ => return Err(anyhow::anyhow!("unknown action").into()),
    };
    // A session that is just starting is known here before the worker has its folder.
    let live = app.store.live_agent_sessions(Some(&worker)).await?;
    if live.iter().any(|s| s.cwd == b.path) {
        return Err(anyhow::anyhow!(t("stor.live")).into());
    }
    let r = app.hub.request(&worker, method, json!({"path": b.path, "force": b.force}), Duration::from_secs(1800)).await.map_err(old_worker)?;
    Ok(Json(r).into_response())
}
