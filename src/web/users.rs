//! Users besides the owner, with permissions per project.
//!
//! The owner may do everything. Another user's request passes [`allowed`] first: every route they may use is listed
//! there with the permission it needs and the project it belongs to. Anything not listed (settings, machines, remote
//! desktops, storage, global memory, activity, new projects…) stays the owner's, also routes added later.
//! Handlers then see the user through [`me`] to leave out what the user must not see.

use std::collections::HashMap;

use axum::http::Method;

use super::*;

/// What a user may be given in a project; read comes with every project they have.
pub const PERMS: &[&str] = &["comment", "answer", "create", "edit", "review", "memory", "agents"];

/// Presets for the settings form: (role, permissions).
pub const ROLES: &[(&str, &[&str])] = &[
    ("reader", &[]),
    ("contributor", &["comment", "answer", "create"]),
    ("approver", &["comment", "answer", "create", "edit", "review"]),
    ("operator", &["comment", "answer", "create", "edit", "review", "memory", "agents"]),
];

#[derive(Clone, Debug)]
pub struct Me {
    pub owner: bool,
    pub name: String,
    /// Project id → permissions ("read" included).
    pub perms: HashMap<i64, Vec<String>>,
}

tokio::task_local! {
    static ME: Me;
}

impl Me {
    pub fn owner() -> Me {
        Me { owner: true, name: String::new(), perms: HashMap::new() }
    }

    fn user(v: &Viewer) -> Me {
        Me { owner: false, name: v.name.clone(), perms: v.perms.clone() }
    }

    pub fn can(&self, perm: &str, project: i64) -> bool {
        self.owner || self.perms.get(&project).is_some_and(|p| perm == "read" || p.iter().any(|x| x == perm))
    }

    pub fn reads(&self, project: i64) -> bool {
        self.can("read", project)
    }

    /// Author of what this person does.
    pub fn actor(&self) -> String {
        if self.owner { crate::store::HUMAN.to_string() } else { format!("human:{}", self.name) }
    }
}

/// The person behind the current request (the owner outside requests and for API tokens).
pub fn me() -> Me {
    ME.try_with(Me::clone).unwrap_or_else(|_| Me::owner())
}

/// Runs a request as `me` (also sets the author the store signs with).
pub async fn scope(me: Me, fut: impl std::future::Future<Output = Response>) -> Response {
    let actor = me.actor();
    ME.scope(me, crate::store::ACTOR.scope(actor, fut)).await
}

/// A user's request: run it if allowed, otherwise the same "not found" as for what does not exist.
pub(super) async fn handle(app: App, v: Viewer, req: Request, next: Next) -> Response {
    let me = Me::user(&v);
    let (method, uri) = (req.method().clone(), req.uri().clone());
    match allowed(&app, &me, &method, &uri).await {
        Ok(true) => scope(me, next.run(req)).await,
        Ok(false) => denied(&app),
        Err(e) => {
            // No details: a message could tell about something the user must not see.
            tracing::warn!("user {}: {:#}", me.name, e.0);
            denied(&app)
        }
    }
}

pub(super) fn denied(app: &App) -> Response {
    let mut res = app.page("denied.html", context! {}).unwrap_or_else(|e| e.into_response());
    *res.status_mut() = StatusCode::NOT_FOUND;
    res
}

/// Where a route's project comes from.
enum Of<'a> {
    Slug(&'a str),
    Task(&'a str),
    File(&'a str),
    Session(&'a str),
    Memory(&'a str),
}

async fn allowed(app: &App, me: &Me, method: &Method, uri: &axum::http::Uri) -> R<bool> {
    let get = method == Method::GET || method == Method::HEAD;
    let post = method == Method::POST;
    let path = uri.path().to_string();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    use Of::*;
    let (perm, of) = match (parts.as_slice(), get, post) {
        // Pages that show only the user's projects (the handlers filter).
        ([""], true, _) | (["api", "attachments"], true, _) | (["api", "changes"], true, _) | (["api", "notifications"], true, _) => return Ok(true),
        (["api", "workers"], true, _) => return Ok(me.perms.values().any(|p| p.iter().any(|x| x == "agents"))),

        (["p", s], true, _) => ("read", Slug(s)),
        (["p", s, "tasks"], _, true) => ("create", Slug(s)),
        (["p", s, "sort"], _, true) => ("edit", Slug(s)),
        (["p", s, "memory"], _, _) => ("memory", Slug(s)),
        (["p", s, "autopilot" | "sessions"], _, true) => ("agents", Slug(s)),
        (["p", s, "files"], true, _) => ("agents", Slug(s)),
        (["m", id], _, _) | (["m", id, "delete"], _, true) => ("memory", Memory(id)),

        (["t", id], true, _) => ("read", Task(id)),
        (["t", id, "comment"], _, true) => ("comment", Task(id)),
        (["t", id, "answer"], _, true) => ("answer", Task(id)),
        (["t", id, "review" | "merge"], _, true) => ("review", Task(id)),
        (["t", id, "files" | "status" | "edit" | "delete" | "criteria" | "shift"], _, true) => ("edit", Task(id)),
        (["t", id, "files", _, "delete"], _, true) | (["t", id, "criteria", _, "toggle" | "delete"], _, true) => ("edit", Task(id)),
        (["t", id, "sessions" | "give"], _, true) => ("agents", Task(id)),
        (["api", "tasks", id, "move" | "delete"], _, true) => ("edit", Task(id)),

        (["files", id], true, _) | (["files", id, "view"], true, _) => ("read", File(id)),

        (["s", id], true, _) => ("agents", Session(id)),
        (["api", "sessions", id, _], _, _) => ("agents", Session(id)),
        (["api", "ws", _, s, ..], _, _) => {
            // A running session's folder: it must be one of this project.
            let root = Query::<HashMap<String, String>>::try_from_uri(uri).ok().and_then(|Query(q)| q.get("root").cloned());
            if let Some(sid) = root.as_deref().and_then(|r| r.strip_prefix("session:")) {
                let p = app.store.project(s).await?;
                if app.store.agent_session(sid).await?.project_id != p.id {
                    return Ok(false);
                }
            }
            ("agents", Slug(s))
        }
        _ => return Ok(false),
    };
    let project = match of {
        Slug(s) => app.store.project(s).await?.id,
        Task(id) => app.store.task(id.parse()?).await?.project_id,
        Session(id) => app.store.agent_session(id).await?.project_id,
        Memory(id) => match app.store.memory(id.parse()?).await?.project_id {
            Some(p) => p,
            None => return Ok(false), // global memory
        },
        File(id) => {
            let a = app.store.attachment(id.parse()?).await?;
            match (a.task_id, &a.session_id) {
                (Some(t), _) => app.store.task(t).await?.project_id,
                // Images sent in an agent chat belong to the chat.
                (None, Some(s)) => return Ok(me.can("agents", app.store.agent_session(s).await?.project_id)),
                _ => return Ok(false),
            }
        }
    };
    Ok(me.can(perm, project))
}

/// Home page of a user: their projects.
pub(super) async fn home(app: &App, me: &Me) -> R {
    let mut projects = app.store.projects(true).await?;
    projects.retain(|p| me.reads(p.id));
    let active = app.store.tasks(None, &["in_progress".into(), "review".into()]).await?.into_iter().filter(|t| me.reads(t.project_id)).collect::<Vec<_>>();
    app.page("user_home.html", context! { projects, active })
}

/// Timeline entries for whom does not work with agents: the ticket itself, not who runs where, handoffs between
/// machines or links to agent chats.
pub(super) fn shown(e: &Event) -> bool {
    e.author != "system" && ["created", "comment", "progress", "status", "question", "answer", "review", "commit"].contains(&e.kind.as_str())
}

// ------------------------------------------------- managed by the owner in Settings

/// Projects and permissions from the form: `project` = ids with access, `perm_<id>` = permissions there.
fn project_perms(up: &Upload) -> Vec<(i64, Vec<String>)> {
    let ids: Vec<i64> = up.fields.get("project").map(|v| v.iter().filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
    ids.into_iter()
        .map(|id| {
            let perms = up.fields.get(&format!("perm_{id}")).cloned().unwrap_or_default().into_iter().filter(|p| PERMS.contains(&p.as_str())).collect();
            (id, perms)
        })
        .collect()
}

pub(super) async fn create(State(app): State<App>, up: Upload) -> R {
    app.store.create_viewer(&up.get("name"), &up.get("password"), &project_perms(&up)).await?;
    back("/settings#users")
}

pub(super) async fn update(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    app.store.update_viewer(id, &up.get("password"), &project_perms(&up)).await?;
    back("/settings#users")
}

pub(super) async fn delete(State(app): State<App>, Path(id): Path<i64>) -> R {
    app.store.delete_viewer(id).await?;
    back("/settings#users")
}
