//! Read-only accounts: people who see the tasks and attachments of chosen projects and nothing else.
//!
//! A viewer's request never reaches the owner's routes: `require_auth` hands it to [`handle`], which knows only the
//! few pages below. Anything new in the app therefore stays closed to viewers until it is added here.

use axum::http::Method;

use super::*;

pub(super) async fn handle(app: App, viewer: Viewer, req: Request) -> Response {
    match route(&app, &viewer, req).await {
        Ok(Some(res)) => res,
        Ok(None) => denied(&app),
        Err(e) => {
            // No details: a message could tell about something the viewer must not see.
            tracing::warn!("viewer {}: {:#}", viewer.name, e.0);
            denied(&app)
        }
    }
}

/// The same answer for what does not exist and what is not allowed.
fn denied(app: &App) -> Response {
    let mut res = app.page("viewer_denied.html", context! {}).unwrap_or_else(|e| e.into_response());
    *res.status_mut() = StatusCode::NOT_FOUND;
    res
}

async fn route(app: &App, viewer: &Viewer, req: Request) -> R<Option<Response>> {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return Ok(None);
    }
    let path = req.uri().path().to_string();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    match parts.as_slice() {
        [""] => home(app, viewer).await.map(Some),
        ["p", slug] => {
            let Some(p) = project(app, viewer, slug).await? else { return Ok(None) };
            let Query(q) = Query::<BoardQuery>::try_from_uri(req.uri())?;
            board(app, viewer, p, q.all_done.is_some()).await.map(Some)
        }
        ["t", id] => {
            let Ok(id) = id.parse() else { return Ok(None) };
            let Some(t) = task(app, viewer, id).await? else { return Ok(None) };
            task_page(app, viewer, t).await.map(Some)
        }
        ["files", id] => {
            let Ok(id) = id.parse() else { return Ok(None) };
            let Some(task_id) = app.store.attachment(id).await?.task_id else { return Ok(None) };
            if task(app, viewer, task_id).await?.is_none() {
                return Ok(None);
            }
            let q = Query::try_from_uri(req.uri())?;
            file(State(app.clone()), Path(id), q, req.headers().clone()).await.map(Some)
        }
        ["files", id, "view"] => {
            let Ok(id) = id.parse() else { return Ok(None) };
            let Some(task_id) = app.store.attachment(id).await?.task_id else { return Ok(None) };
            if task(app, viewer, task_id).await?.is_none() {
                return Ok(None);
            }
            md_view(app, id, true).await.map(Some)
        }
        ["api", "attachments"] => {
            let Query(q) = Query::<HashMap<String, String>>::try_from_uri(req.uri())?;
            attachments_info(app, &q, Some(&viewer.projects)).await.map(Some)
        }
        ["api", "changes"] => {
            let Query(q) = Query::<ChangesQuery>::try_from_uri(req.uri())?;
            changes(app, viewer, q).await
        }
        _ => Ok(None),
    }
}

async fn project(app: &App, viewer: &Viewer, slug: &str) -> R<Option<Project>> {
    let p = app.store.project(slug).await?;
    Ok(viewer.projects.contains(&p.id).then_some(p))
}

async fn task(app: &App, viewer: &Viewer, id: i64) -> R<Option<Task>> {
    let t = app.store.task(id).await?;
    Ok(viewer.projects.contains(&t.project_id).then_some(t))
}

async fn home(app: &App, viewer: &Viewer) -> R {
    let mut projects = app.store.projects(true).await?;
    projects.retain(|p| viewer.projects.contains(&p.id));
    app.page("viewer_home.html", context! { viewer => viewer.name, projects })
}

async fn board(app: &App, viewer: &Viewer, project: Project, all_done: bool) -> R {
    let tasks = app.store.tasks(Some(project.id), &[]).await?;
    let (columns, done, counted) = board_columns(&tasks, all_done);
    app.page("viewer_board.html", context! { viewer => viewer.name, project => json!({"slug": project.slug, "name": project.name}), columns, done, counted })
}

async fn task_page(app: &App, viewer: &Viewer, task: Task) -> R {
    let s = &app.store;
    let project = s.project_by_id(task.project_id).await?;
    let criteria = s.criteria(task.id).await?;
    let done_criteria = criteria.iter().filter(|c| c.done).count();
    let attachments = s.attachments(task.id).await?;
    let events = s.task_events(task.id).await?;
    let timeline: Vec<_> = events
        .iter()
        .filter(|e| shown(e))
        .map(|e| json!({"event": e, "files": attachments.iter().filter(|a| a.event_id == Some(e.id)).collect::<Vec<_>>()}))
        .collect();
    // Links to tasks of other projects would give away their names.
    let mut deps = Vec::new();
    for d in s.deps(task.id).await? {
        if self::task(app, viewer, d.id).await?.is_some() {
            deps.push(d);
        }
    }
    app.page(
        "viewer_task.html",
        context! { viewer => viewer.name, task, project => json!({"slug": project.slug, "name": project.name}), criteria, done_criteria, attachments, timeline, deps },
    )
}

/// What belongs to the ticket itself; not who runs where, handoffs between machines, or links to agent chats.
fn shown(e: &Event) -> bool {
    e.author != "system" && ["created", "comment", "progress", "status", "question", "answer", "review", "commit"].contains(&e.kind.as_str())
}

/// Markers for the live refresh, hashed because they contain ids of agent sessions.
async fn changes(app: &App, viewer: &Viewer, q: ChangesQuery) -> R<Option<Response>> {
    let mut mark = String::new();
    if let Some(id) = q.task {
        if task(app, viewer, id).await?.is_none() {
            return Ok(None);
        }
        mark = app.store.change_marker(Some(id), None).await?;
    } else if let Some(slug) = q.project {
        if project(app, viewer, &slug).await?.is_none() {
            return Ok(None);
        }
        mark = app.store.change_marker(None, Some(&slug)).await?;
    } else {
        for p in app.store.projects(true).await?.iter().filter(|p| viewer.projects.contains(&p.id)) {
            mark += &app.store.change_marker(None, Some(&p.slug)).await?;
        }
    }
    Ok(Some(Json(json!({"last": crate::store::sha256_hex(&mark)})).into_response()))
}

// ------------------------------------------------- managed by the owner in Settings

fn project_ids(up: &Upload) -> Vec<i64> {
    up.fields.get("project").map(|v| v.iter().filter_map(|x| x.parse().ok()).collect()).unwrap_or_default()
}

pub(super) async fn create(State(app): State<App>, up: Upload) -> R {
    app.store.create_viewer(&up.get("name"), &up.get("password"), &project_ids(&up)).await?;
    back("/settings#viewers")
}

pub(super) async fn update(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    app.store.update_viewer(id, &up.get("password"), &project_ids(&up)).await?;
    back("/settings#viewers")
}

pub(super) async fn delete(State(app): State<App>, Path(id): Path<i64>) -> R {
    app.store.delete_viewer(id).await?;
    back("/settings#viewers")
}
