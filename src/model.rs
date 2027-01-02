use serde::Serialize;

pub const STATUSES: &[&str] = &["todo", "in_progress", "blocked", "review", "done", "cancelled"];
pub const MEMORY_KINDS: &[&str] = &["decision", "convention", "gotcha", "glossary", "note"];

pub fn status_label(s: &str) -> &'static str {
    match s {
        "todo" => "To do",
        "in_progress" => "In progress",
        "blocked" => "Blocked",
        "review" => "Review",
        "done" => "Done",
        "cancelled" => "Cancelled",
        _ => "?",
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Project {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub repo_url: String,
    pub archived: bool,
    pub created_at: String,
    pub autopilot: bool,
    pub autopilot_max: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProjectSummary {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub archived: bool,
    pub todo: i64,
    pub in_progress: i64,
    pub blocked: i64,
    pub review: i64,
    pub done: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Task {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub description: String,
    pub status: String,
    pub priority: i64,
    pub needs_review: bool,
    pub auto: bool,
    pub assignee: Option<String>,
    pub lease_until: Option<String>,
    pub branch: String,
    pub pr_url: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub work_seconds: i64,
    pub started_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub rank: f64,
}

impl Task {
    /// Not finished and nobody works on it: it can be given to an agent.
    pub fn is_free(&self) -> bool {
        matches!(self.status.as_str(), "todo" | "in_progress" | "blocked") && self.assignee.is_none()
    }
}

/// Task row enriched for list views.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TaskListItem {
    pub id: i64,
    pub project_id: i64,
    pub project_slug: String,
    pub title: String,
    pub status: String,
    pub priority: i64,
    pub assignee: Option<String>,
    pub lease_until: Option<String>,
    pub auto: bool,
    pub rank: f64,
    pub updated_at: String,
    pub criteria_total: i64,
    pub criteria_done: i64,
    pub attachments: i64,
    pub open_questions: i64,
    pub open_deps: i64,
    /// Permission requests and forms its agent waits for.
    pub waiting: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Criterion {
    pub id: i64,
    pub task_id: i64,
    pub text: String,
    pub done: bool,
    pub position: i64,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Dep {
    pub id: i64,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Event {
    pub id: i64,
    pub project_id: Option<i64>,
    pub task_id: Option<i64>,
    pub kind: String,
    pub author: String,
    pub body: String,
    pub data: String,
    pub created_at: String,
}

/// A read-only user and the ids of the projects they may see.
#[derive(Debug, Clone, Serialize)]
pub struct Viewer {
    pub id: i64,
    pub name: String,
    pub projects: Vec<i64>,
    /// Permissions per project (read is implied for every project listed): their own and their groups' together.
    pub perms: std::collections::HashMap<i64, Vec<String>>,
    /// Their own permissions (without groups).
    pub own: std::collections::HashMap<i64, Vec<String>>,
    pub groups: Vec<i64>,
    /// Has a second factor.
    pub totp: bool,
    pub last_login: Option<String>,
}

/// A group of users with permissions per project.
#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub id: i64,
    pub name: String,
    pub perms: std::collections::HashMap<i64, Vec<String>>,
    /// User ids.
    pub members: Vec<i64>,
}

/// Event row with project/task names for the activity feed.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct FeedEvent {
    pub id: i64,
    pub kind: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub task_id: Option<i64>,
    pub task_title: Option<String>,
    pub project_slug: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Attachment {
    pub id: i64,
    pub task_id: Option<i64>,
    pub event_id: Option<i64>,
    pub filename: String,
    pub mime: String,
    pub size: i64,
    pub path: String,
    pub caption: String,
    pub author: String,
    pub created_at: String,
    /// Image sent in an agent chat (then task_id is NULL).
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Question {
    pub id: i64,
    pub task_id: i64,
    pub question: String,
    pub options: String,
    pub asked_by: String,
    pub answer: Option<String>,
    pub answered_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct OpenQuestion {
    pub id: i64,
    pub task_id: i64,
    pub task_title: String,
    pub project_slug: String,
    pub question: String,
    pub options: String,
    pub asked_by: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Memory {
    pub id: i64,
    pub project_id: Option<i64>,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tags: String,
    pub status: String,
    pub superseded_by: Option<i64>,
    pub author: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Handoff {
    pub id: i64,
    pub project_id: i64,
    pub task_id: Option<i64>,
    pub author: String,
    pub summary: String,
    pub next_steps: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WorkerRow {
    pub name: String,
    pub hostname: String,
    pub version: String,
    pub projects: String,
    pub online: bool,
    pub last_seen: Option<String>,
    /// JSON from the worker: Claude Code version and models.
    pub claude: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AgentSession {
    pub id: String,
    pub worker: String,
    pub project_id: i64,
    pub task_id: Option<i64>,
    pub title: String,
    pub cwd: String,
    pub branch: String,
    pub status: String,
    pub mode: String,
    pub auto: bool,
    pub error: String,
    pub created_at: String,
    pub updated_at: String,
    pub role: String,
    pub started_by: String,
    /// The agent stands still until a human answers its permission request or form.
    pub waiting: bool,
}

/// An unanswered permission request or form; `data` is the session event that brought it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SessionRequest {
    pub request_id: String,
    pub session_id: String,
    pub data: String,
    pub created_at: String,
    pub title: String,
    pub worker: String,
    pub project_slug: String,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct InboxMessage {
    pub id: i64,
    pub session_id: Option<String>,
    pub task_id: Option<i64>,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
    pub delivered_via: String,
}

/// A done or cancelled task on the storage page.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct FinishedTask {
    pub id: i64,
    pub project: String,
    pub title: String,
    pub status: String,
    pub finished_at: String,
    pub files: i64,
    pub file_bytes: i64,
    pub chat_bytes: i64,
}
