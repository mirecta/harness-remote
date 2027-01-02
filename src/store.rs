//! All persistence and business rules. MCP, web and CLI only call into this.

use std::collections::HashMap;
use std::str::FromStr;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::model::*;
use crate::notify;

pub const HUMAN: &str = "human";

tokio::task_local! {
    /// The person behind the current web request: "human" = the owner, "human:<name>" = another user.
    pub static ACTOR: String;
}

/// Author for what a person does (the owner outside web requests: CLI, tokens).
pub fn human() -> String {
    ACTOR.try_with(|a| a.clone()).unwrap_or_else(|_| HUMAN.to_string())
}

pub fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn totp(secret_b32: &str, label: &str) -> Result<totp_rs::TOTP> {
    let bytes = totp_rs::Secret::Encoded(secret_b32.to_string()).to_bytes().map_err(|e| anyhow!("bad TOTP secret: {e:?}"))?;
    totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, bytes, Some("harnessr".into()), label.into()).map_err(|e| anyhow!("{e}"))
}

/// The 30 s window `code` belongs to: the previous, current or next one, but never one up to `last` (already used).
fn totp_match(secret: &str, code: &str, last: u64) -> Result<Option<u64>> {
    let code: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if code.len() != 6 {
        return Ok(None);
    }
    let t = totp(secret, "")?;
    let step = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() / 30;
    Ok([step - 1, step, step + 1].into_iter().find(|&s| s > last && t.generate(s * 30) == code))
}

fn in_minutes(m: i64) -> String {
    (Utc::now() + Duration::minutes(m)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn hash_password(password: &str) -> Result<String> {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    if password.len() < 8 {
        bail!("password must have at least 8 characters");
    }
    let salt = SaltString::generate(&mut OsRng);
    Ok(argon2::Argon2::default().hash_password(password.as_bytes(), &salt).map_err(|e| anyhow!("{e}"))?.to_string())
}

fn password_matches(password: &str, hash: &str) -> Result<bool> {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    let parsed = PasswordHash::new(hash).map_err(|e| anyhow!("{e}"))?;
    Ok(argon2::Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
}

pub fn random_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// Adds the time since `started_at` to `work_seconds` and clears `started_at`.
const STOP_CLOCK: &str = "work_seconds = work_seconds + COALESCE(CAST((julianday('now') - julianday(started_at)) * 86400 AS INTEGER), 0), started_at = NULL";

/// SQL condition: the task (aliased `tasks`) has no unfinished dependencies.
const DEPS_DONE: &str = "NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks t2 ON t2.id = d.depends_on WHERE d.task_id = tasks.id AND t2.status NOT IN ('done','cancelled'))";

#[derive(Debug, Default, Clone)]
pub struct NewTask {
    pub title: String,
    pub description: String,
    pub priority: Option<i64>,
    pub needs_review: Option<bool>,
    pub auto: Option<bool>,
    pub criteria: Vec<String>,
    pub depends_on: Vec<i64>,
}

#[derive(Debug, Default, Clone)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub priority: Option<i64>,
    pub needs_review: Option<bool>,
    pub auto: Option<bool>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub add_criteria: Vec<String>,
    pub add_depends_on: Vec<i64>,
    pub remove_depends_on: Vec<i64>,
}

/// Ended sessions `s` that worked on task ?1 and nothing else.
const ONLY_ON_TASK: &str = "s.status IN ('ended','error') AND s.task_id = ?1
    AND NOT EXISTS (SELECT 1 FROM session_tasks o WHERE o.session_id = s.id AND o.task_id != ?1)";

/// How long the activity feed goes back.
const ACTIVITY_MINUTES: i64 = 24 * 60;

/// Lease (minutes) a task gets when the human answers the agent's question.
const ANSWER_LEASE_MINUTES: i64 = 8 * 60;

#[derive(Clone)]

pub struct Store {
    pub pool: SqlitePool,
    pub cfg: Config,
}

pub fn session_title(task: &Task) -> String {
    format!("#{} {}", task.id, task.title)
}

impl Store {
    pub async fn open(cfg: Config) -> Result<Self> {
        std::fs::create_dir_all(cfg.files_dir())
            .with_context(|| format!("creating {}", cfg.files_dir().display()))?;
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", cfg.db_path().display()))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(10))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new().max_connections(8).connect_with(opts).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool, cfg })
    }

    // ------------------------------------------------------------------ events

    pub async fn event(
        &self,
        project_id: Option<i64>,
        task_id: Option<i64>,
        kind: &str,
        author: &str,
        body: &str,
        data: Value,
    ) -> Result<i64> {
        let id = sqlx::query("INSERT INTO events (project_id, task_id, kind, author, body, data) VALUES (?,?,?,?,?,?)")
            .bind(project_id)
            .bind(task_id)
            .bind(kind)
            .bind(author)
            .bind(body)
            .bind(data.to_string())
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        if let Some(t) = task_id {
            sqlx::query("UPDATE tasks SET updated_at = ? WHERE id = ?")
                .bind(now())
                .bind(t)
                .execute(&self.pool)
                .await?;
        }
        Ok(id)
    }

    async fn task_event(&self, task: &Task, kind: &str, author: &str, body: &str, data: Value) -> Result<i64> {
        self.event(Some(task.project_id), Some(task.id), kind, author, body, data).await
    }

    pub async fn task_events(&self, task_id: i64) -> Result<Vec<Event>> {
        Ok(sqlx::query_as("SELECT * FROM events WHERE task_id = ? ORDER BY id")
            .bind(task_id)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn feed(&self, project_id: Option<i64>, limit: i64) -> Result<Vec<FeedEvent>> {
        Ok(sqlx::query_as(
            "SELECT e.id, e.kind, e.author, e.body, e.created_at, e.task_id, t.title AS task_title, p.slug AS project_slug
             FROM events e LEFT JOIN tasks t ON t.id = e.task_id LEFT JOIN projects p ON p.id = e.project_id
             WHERE (?1 IS NULL OR e.project_id = ?1) AND e.kind != 'reorder' AND e.created_at >= ?3 ORDER BY e.id DESC LIMIT ?2",
        )
        .bind(project_id)
        .bind(limit)
        .bind(in_minutes(-ACTIVITY_MINUTES))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Forgets old activity. What belongs to a task (comments, progress, reviews, commits, answers) is its history,
    /// which agents read: it stays until the task is deleted; only a finished task loses its moves and edits.
    pub async fn purge_activity(&self) -> Result<u64> {
        // Not the newest one: ids must keep growing (agents remember the last one they have seen).
        Ok(sqlx::query(
            "DELETE FROM events WHERE created_at < ? AND id < (SELECT MAX(id) FROM events)
               AND (task_id IS NULL OR (kind IN ('status','edited','release','reorder')
                    AND task_id IN (SELECT id FROM tasks WHERE status IN ('done','cancelled'))))",
        )
        .bind(in_minutes(-ACTIVITY_MINUTES))
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Monotonic "something changed" marker for UI auto-refresh.
    pub async fn last_event_id(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events").fetch_one(&self.pool).await?)
    }

    /// Change marker for one page: the last event of a task or a project (ignoring progress chatter on boards),
    /// plus the agent sessions' state so the board's session list stays current.
    pub async fn change_marker(&self, task: Option<i64>, project: Option<&str>) -> Result<String> {
        if let Some(t) = task {
            let e: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events WHERE task_id = ?").bind(t).fetch_one(&self.pool).await?;
            let s: String = sqlx::query_scalar(
                "SELECT COALESCE(GROUP_CONCAT(id || status || waiting || COALESCE(task_id, ''), ','), '') FROM (SELECT id, status, task_id, EXISTS (SELECT 1 FROM session_requests r WHERE r.session_id = agent_sessions.id) AS waiting FROM agent_sessions
                 WHERE id IN (SELECT session_id FROM session_tasks WHERE task_id = ?) ORDER BY id)",
            )
            .bind(t)
            .fetch_one(&self.pool)
            .await?;
            return Ok(format!("t{e}|{s}"));
        }
        if let Some(slug) = project {
            let p = self.project(slug).await?;
            let e: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events WHERE project_id = ? AND kind NOT IN ('progress','reorder')")
                .bind(p.id)
                .fetch_one(&self.pool)
                .await?;
            let s: String = sqlx::query_scalar(
                "SELECT COALESCE(GROUP_CONCAT(id || status || waiting || COALESCE(task_id, ''), ','), '') FROM (SELECT id, status, task_id, EXISTS (SELECT 1 FROM session_requests r WHERE r.session_id = agent_sessions.id) AS waiting FROM agent_sessions WHERE project_id = ? AND status NOT IN ('ended','error') ORDER BY id)",
            )
            .bind(p.id)
            .fetch_one(&self.pool)
            .await?;
            return Ok(format!("p{e}|{s}"));
        }
        let waiting: String = sqlx::query_scalar("SELECT COALESCE(GROUP_CONCAT(request_id), '') FROM session_requests").fetch_one(&self.pool).await?;
        Ok(format!("g{}|{waiting}", self.last_event_id().await?))
    }

    // ---------------------------------------------------------------- projects

    pub async fn projects(&self, include_archived: bool) -> Result<Vec<ProjectSummary>> {
        Ok(sqlx::query_as(
            "SELECT p.id, p.slug, p.name, p.description, p.archived,
               COALESCE(SUM(t.status = 'todo'), 0) AS todo,
               COALESCE(SUM(t.status = 'in_progress'), 0) AS in_progress,
               COALESCE(SUM(t.status = 'blocked'), 0) AS blocked,
               COALESCE(SUM(t.status = 'review'), 0) AS review,
               COALESCE(SUM(t.status = 'done'), 0) AS done,
               COALESCE(SUM(t.status != 'cancelled'), 0) AS total
             FROM projects p LEFT JOIN tasks t ON t.project_id = p.id
             WHERE (?1 OR p.archived = 0)
             GROUP BY p.id ORDER BY p.archived, p.name",
        )
        .bind(include_archived)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn project(&self, slug: &str) -> Result<Project> {
        sqlx::query_as("SELECT * FROM projects WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("project '{slug}' does not exist (use create_project or list_projects)"))
    }

    pub async fn project_by_id(&self, id: i64) -> Result<Project> {
        sqlx::query_as("SELECT * FROM projects WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("project #{id} does not exist"))
    }

    pub async fn create_project(&self, slug: &str, name: &str, description: &str, repo_url: &str, author: &str) -> Result<Project> {
        let slug = slug.trim().to_lowercase();
        if slug.is_empty() || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') {
            bail!("project slug must be non-empty and contain only a-z, 0-9, '-', '_' or '.'");
        }
        let name = if name.trim().is_empty() { slug.as_str() } else { name.trim() };
        let id = sqlx::query("INSERT INTO projects (slug, name, description, repo_url) VALUES (?,?,?,?)")
            .bind(&slug)
            .bind(name)
            .bind(description)
            .bind(repo_url)
            .execute(&self.pool)
            .await
            .map_err(|e| anyhow!("cannot create project '{slug}': {e}"))?
            .last_insert_rowid();
        self.event(Some(id), None, "created", author, &format!("Project {name} created"), json!({})).await?;
        self.project_by_id(id).await
    }

    /// Deletes a project with all its tasks, chats, memory and files. Refused while an agent of it is running.
    pub async fn delete_project(&self, id: i64) -> Result<()> {
        let live: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_sessions WHERE project_id = ? AND status NOT IN ('ended','error')")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        if live > 0 {
            bail!("{live} agent(s) of this project are still running: end them first");
        }
        let files: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT path, task_id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE project_id = ?1)
               OR session_id IN (SELECT id FROM agent_sessions WHERE project_id = ?1)",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        sqlx::query("DELETE FROM projects WHERE id = ?").bind(id).execute(&self.pool).await?;
        let mut dirs = std::collections::HashSet::new();
        for (p, _) in &files {
            self.remove_file(p).await;
            if let Some(d) = std::path::Path::new(p).parent().filter(|d| !d.as_os_str().is_empty()) {
                dirs.insert(d.to_path_buf());
            }
        }
        for d in dirs {
            let _ = tokio::fs::remove_dir(self.cfg.files_dir().join(d)).await; // only when empty
        }
        Ok(())
    }

    pub async fn update_project(&self, id: i64, name: &str, description: &str, repo_url: &str, archived: bool) -> Result<()> {
        sqlx::query("UPDATE projects SET name = ?, description = ?, repo_url = ?, archived = ? WHERE id = ?")
            .bind(name)
            .bind(description)
            .bind(repo_url)
            .bind(archived)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------------- tasks

    /// Returns expired claims to `todo`. Called opportunistically and by the server loop.
    pub async fn expire_leases(&self) -> Result<()> {
        let expired: Vec<(i64, i64)> = sqlx::query_as(&format!(
            "UPDATE tasks SET status = 'todo', assignee = NULL, lease_until = NULL, {STOP_CLOCK}
             WHERE status = 'in_progress' AND lease_until IS NOT NULL AND lease_until < ?
             RETURNING id, project_id"
        ))
        .bind(now())
        .fetch_all(&self.pool)
        .await?;
        for (id, project_id) in expired {
            self.event(Some(project_id), Some(id), "release", "system", "Lease expired (no heartbeat), task returned to To do", json!({}))
                .await?;
        }
        Ok(())
    }

    pub async fn task(&self, id: i64) -> Result<Task> {
        sqlx::query_as("SELECT * FROM tasks WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("task #{id} does not exist"))
    }

    pub async fn tasks(&self, project_id: Option<i64>, statuses: &[String]) -> Result<Vec<TaskListItem>> {
        self.expire_leases().await?;
        let rows: Vec<TaskListItem> = sqlx::query_as(&format!(
            "SELECT t.id, t.project_id, p.slug AS project_slug, t.title, t.status, t.priority, t.assignee, t.lease_until,
               t.auto, t.rank, t.updated_at,
               (SELECT COUNT(*) FROM criteria c WHERE c.task_id = t.id) AS criteria_total,
               (SELECT COUNT(*) FROM criteria c WHERE c.task_id = t.id AND c.done) AS criteria_done,
               (SELECT COUNT(*) FROM attachments a WHERE a.task_id = t.id) AS attachments,
               (SELECT COUNT(*) FROM questions q WHERE q.task_id = t.id AND q.answer IS NULL) AS open_questions,
               (SELECT COUNT(*) FROM task_deps d JOIN tasks t2 ON t2.id = d.depends_on
                  WHERE d.task_id = t.id AND t2.status NOT IN ('done','cancelled')) AS open_deps,
               (SELECT COUNT(*) FROM session_requests r JOIN agent_sessions s ON s.id = r.session_id
                  WHERE s.task_id = t.id AND s.status NOT IN ('ended','error')) AS waiting
             FROM tasks t JOIN projects p ON p.id = t.project_id
             WHERE (?1 IS NULL OR t.project_id = ?1)
             ORDER BY t.rank, t.id"
        ))
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(if statuses.is_empty() { rows } else { rows.into_iter().filter(|t| statuses.contains(&t.status)).collect() })
    }

    pub async fn create_task(&self, project: &Project, t: NewTask, author: &str) -> Result<Task> {
        if t.title.trim().is_empty() {
            bail!("task title must not be empty");
        }
        let priority = t.priority.unwrap_or(2).clamp(0, 3);
        let rank = self.rank_for_new(project.id, priority).await?;
        let id = sqlx::query("INSERT INTO tasks (project_id, title, description, priority, needs_review, auto, rank) VALUES (?,?,?,?,?,?,?)")
            .bind(project.id)
            .bind(t.title.trim())
            .bind(&t.description)
            .bind(priority)
            .bind(t.needs_review.unwrap_or(true))
            .bind(t.auto.unwrap_or(false))
            .bind(rank)
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        for c in &t.criteria {
            self.add_criterion(id, c).await?;
        }
        for d in &t.depends_on {
            self.add_dep(id, *d).await?;
        }
        let task = self.task(id).await?;
        self.task_event(&task, "created", author, &format!("Task created: {}", task.title), json!({})).await?;
        Ok(task)
    }

    /// New tasks go to the To do column just above the first task with a lower priority.
    async fn rank_for_new(&self, project_id: i64, priority: i64) -> Result<f64> {
        let todo: Vec<(f64, i64)> = sqlx::query_as("SELECT rank, priority FROM tasks WHERE project_id = ? AND status = 'todo' ORDER BY rank, id")
            .bind(project_id)
            .fetch_all(&self.pool)
            .await?;
        let max: Option<f64> = sqlx::query_scalar("SELECT MAX(rank) FROM tasks WHERE project_id = ?").bind(project_id).fetch_one(&self.pool).await?;
        Ok(match todo.iter().position(|(_, p)| *p > priority) {
            Some(0) => todo[0].0 - 1000.0,
            Some(i) => (todo[i - 1].0 + todo[i].0) / 2.0,
            None => max.unwrap_or(0.0) + 1000.0,
        })
    }

    /// Moves a task: optionally to another status column, placed right before `before`
    /// (or at the end of the column when `before` is None).
    pub async fn move_task(&self, id: i64, status: Option<&str>, before: Option<i64>, author: &str) -> Result<Task> {
        let task = self.task(id).await?;
        let status = status.unwrap_or(&task.status).to_string();
        if status != task.status {
            self.set_status(id, &status, author, "").await?;
        }
        let col: Vec<(i64, f64)> = sqlx::query_as("SELECT id, rank FROM tasks WHERE project_id = ? AND status = ? AND id != ? ORDER BY rank, id")
            .bind(task.project_id)
            .bind(&status)
            .bind(id)
            .fetch_all(&self.pool)
            .await?;
        let idx = before.and_then(|b| col.iter().position(|(i, _)| *i == b));
        let rank = match idx {
            Some(0) => col[0].1 - 1000.0,
            Some(i) => (col[i - 1].1 + col[i].1) / 2.0,
            None => col.last().map(|(_, r)| r + 1000.0).unwrap_or(task.rank),
        };
        sqlx::query("UPDATE tasks SET rank = ? WHERE id = ?").bind(rank).bind(id).execute(&self.pool).await?;
        // Renumber when ranks get too close (after many moves between the same neighbours).
        let tight: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tasks a JOIN tasks b ON a.project_id = b.project_id AND a.id < b.id AND abs(a.rank - b.rank) < 0.001 WHERE a.project_id = ?",
        )
        .bind(task.project_id)
        .fetch_one(&self.pool)
        .await?;
        if tight > 0 {
            sqlx::query(
                "UPDATE tasks SET rank = (SELECT 1000.0 * COUNT(*) FROM tasks t2 WHERE t2.project_id = tasks.project_id
                   AND (t2.rank < tasks.rank OR (t2.rank = tasks.rank AND t2.id <= tasks.id))) WHERE project_id = ?",
            )
            .bind(task.project_id)
            .execute(&self.pool)
            .await?;
        }
        self.event(Some(task.project_id), None, "reorder", author, "", json!({"task": id})).await?;
        self.task(id).await
    }

    /// Moves a task one step up/down or to the top/bottom of its column.
    pub async fn shift_task(&self, id: i64, direction: &str, author: &str) -> Result<Task> {
        let task = self.task(id).await?;
        let col: Vec<i64> = sqlx::query_scalar("SELECT id FROM tasks WHERE project_id = ? AND status = ? ORDER BY rank, id")
            .bind(task.project_id)
            .bind(&task.status)
            .fetch_all(&self.pool)
            .await?;
        let Some(pos) = col.iter().position(|i| *i == id) else { return Ok(task) };
        let last = col.len() - 1;
        // `before` = the task we will sit right in front of; None = end of column.
        let before = match direction {
            "top" if pos > 0 => Some(col[0]),
            "up" if pos > 0 => Some(col[pos - 1]),
            "down" if pos < last => col.get(pos + 2).copied(),
            "bottom" if pos < last => None,
            _ => return Ok(task),
        };
        self.move_task(id, None, before, author).await
    }

    /// Re-ranks the To do column by priority (stable within the same priority).
    pub async fn sort_todo_by_priority(&self, project_id: i64) -> Result<()> {
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM tasks WHERE project_id = ? AND status = 'todo' ORDER BY priority, rank, id")
            .bind(project_id)
            .fetch_all(&self.pool)
            .await?;
        let base: f64 = sqlx::query_scalar("SELECT COALESCE(MIN(rank), 0) FROM tasks WHERE project_id = ? AND status = 'todo'")
            .bind(project_id)
            .fetch_one(&self.pool)
            .await?;
        for (i, id) in ids.iter().enumerate() {
            sqlx::query("UPDATE tasks SET rank = ? WHERE id = ?").bind(base + 1000.0 * i as f64).bind(id).execute(&self.pool).await?;
        }
        self.event(Some(project_id), None, "reorder", &human(), "To do sorted by priority", json!({})).await?;
        Ok(())
    }

    pub async fn update_task(&self, id: i64, p: TaskPatch, author: &str) -> Result<Task> {
        let cur = self.task(id).await?;
        let mut changed = Vec::new();
        macro_rules! set {
            ($field:ident, $col:literal) => {
                if let Some(v) = p.$field.clone() {
                    sqlx::query(concat!("UPDATE tasks SET ", $col, " = ? WHERE id = ?")).bind(v).bind(id).execute(&self.pool).await?;
                    changed.push($col);
                }
            };
        }
        set!(title, "title");
        set!(description, "description");
        if let Some(pr) = p.priority {
            sqlx::query("UPDATE tasks SET priority = ? WHERE id = ?").bind(pr.clamp(0, 3)).bind(id).execute(&self.pool).await?;
            changed.push("priority");
        }
        set!(needs_review, "needs_review");
        set!(auto, "auto");
        set!(branch, "branch");
        set!(pr_url, "pr_url");
        for c in &p.add_criteria {
            self.add_criterion(id, c).await?;
            changed.push("criteria");
        }
        for d in &p.add_depends_on {
            self.add_dep(id, *d).await?;
            changed.push("dependencies");
        }
        for d in &p.remove_depends_on {
            sqlx::query("DELETE FROM task_deps WHERE task_id = ? AND depends_on = ?").bind(id).bind(d).execute(&self.pool).await?;
            changed.push("dependencies");
        }
        changed.dedup();
        if !changed.is_empty() {
            self.task_event(&cur, "edited", author, &format!("Edited: {}", changed.join(", ")), json!({})).await?;
        }
        self.task(id).await
    }

    /// Manual status change (web UI or agent override).
    pub async fn set_status(&self, id: i64, status: &str, author: &str, note: &str) -> Result<Task> {
        if !STATUSES.contains(&status) {
            bail!("unknown status '{status}', expected one of {}", STATUSES.join(", "));
        }
        let task = self.task(id).await?;
        let clear_lease = matches!(status, "todo" | "review" | "done" | "cancelled");
        sqlx::query(&format!(
            "UPDATE tasks SET status = ?1,
               completed_at = CASE WHEN ?1 = 'done' THEN ?2 ELSE NULL END,
               assignee = CASE WHEN ?3 THEN NULL ELSE assignee END,
               lease_until = CASE WHEN ?3 THEN NULL ELSE lease_until END,
               {STOP_CLOCK}
             WHERE id = ?4"
        ))
        .bind(status)
        .bind(now())
        .bind(clear_lease)
        .bind(id)
        .execute(&self.pool)
        .await?;
        let mut body = format!("{} → {}", status_label(&task.status), status_label(status));
        if !note.trim().is_empty() {
            body.push_str("\n\n");
            body.push_str(note.trim());
        }
        self.task_event(&task, "status", author, &body, json!({"from": task.status, "to": status})).await?;
        self.task(id).await
    }

    pub async fn criteria(&self, task_id: i64) -> Result<Vec<Criterion>> {
        Ok(sqlx::query_as("SELECT * FROM criteria WHERE task_id = ? ORDER BY position, id")
            .bind(task_id)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn add_criterion(&self, task_id: i64, text: &str) -> Result<i64> {
        if text.trim().is_empty() {
            bail!("criterion text must not be empty");
        }
        Ok(sqlx::query("INSERT INTO criteria (task_id, text, position) VALUES (?, ?, (SELECT COALESCE(MAX(position),0)+1 FROM criteria WHERE task_id = ?))")
            .bind(task_id)
            .bind(text.trim())
            .bind(task_id)
            .execute(&self.pool)
            .await?
            .last_insert_rowid())
    }

    pub async fn set_criterion(&self, task_id: i64, criterion_id: i64, done: bool, author: &str) -> Result<()> {
        let c: Criterion = sqlx::query_as("SELECT * FROM criteria WHERE id = ? AND task_id = ?")
            .bind(criterion_id)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("criterion #{criterion_id} does not belong to task #{task_id}"))?;
        if c.done == done {
            return Ok(());
        }
        sqlx::query("UPDATE criteria SET done = ? WHERE id = ?").bind(done).bind(criterion_id).execute(&self.pool).await?;
        let task = self.task(task_id).await?;
        let mark = if done { "☑" } else { "☐" };
        self.task_event(&task, "progress", author, &format!("{mark} {}", c.text), json!({"criterion": criterion_id, "done": done}))
            .await?;
        Ok(())
    }

    pub async fn delete_criterion(&self, task_id: i64, criterion_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM criteria WHERE id = ? AND task_id = ?").bind(criterion_id).bind(task_id).execute(&self.pool).await?;
        Ok(())
    }

    async fn add_dep(&self, task_id: i64, depends_on: i64) -> Result<()> {
        if task_id == depends_on {
            bail!("a task cannot depend on itself");
        }
        let a = self.task(task_id).await?;
        let b = self.task(depends_on).await?;
        if a.project_id != b.project_id {
            bail!("dependency #{depends_on} is in a different project");
        }
        // Reject cycles: does `depends_on` (transitively) depend on `task_id`?
        let cycle: i64 = sqlx::query_scalar(
            "WITH RECURSIVE up(id) AS (SELECT ?1 UNION SELECT d.depends_on FROM task_deps d JOIN up ON d.task_id = up.id)
             SELECT COUNT(*) FROM up WHERE id = ?2",
        )
        .bind(depends_on)
        .bind(task_id)
        .fetch_one(&self.pool)
        .await?;
        if cycle > 0 {
            bail!("dependency #{task_id} → #{depends_on} would create a cycle");
        }
        sqlx::query("INSERT OR IGNORE INTO task_deps (task_id, depends_on) VALUES (?,?)")
            .bind(task_id)
            .bind(depends_on)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn deps(&self, task_id: i64) -> Result<Vec<Dep>> {
        Ok(sqlx::query_as("SELECT t.id, t.title, t.status FROM task_deps d JOIN tasks t ON t.id = d.depends_on WHERE d.task_id = ? ORDER BY t.id")
            .bind(task_id)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn dependents(&self, task_id: i64) -> Result<Vec<Dep>> {
        Ok(sqlx::query_as("SELECT t.id, t.title, t.status FROM task_deps d JOIN tasks t ON t.id = d.task_id WHERE d.depends_on = ? ORDER BY t.id")
            .bind(task_id)
            .fetch_all(&self.pool)
            .await?)
    }

    // ------------------------------------------------------------ claim / lease

    pub async fn claim(&self, id: i64, agent: &str) -> Result<Task> {
        self.expire_leases().await?;
        let lease = in_minutes(self.cfg.lease_minutes);
        let n = sqlx::query(&format!(
            "UPDATE tasks SET status = 'in_progress', assignee = ?1, lease_until = ?2,
               started_at = COALESCE(started_at, ?3), updated_at = ?3
             WHERE id = ?4 AND (status = 'todo' OR (status IN ('in_progress','blocked') AND (assignee = ?1 OR assignee IS NULL))) AND {DEPS_DONE}"
        ))
        .bind(agent)
        .bind(&lease)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        let task = self.task(id).await?;
        if n == 0 {
            let open: Vec<String> = self
                .deps(id)
                .await?
                .into_iter()
                .filter(|d| d.status != "done" && d.status != "cancelled")
                .map(|d| format!("#{} {} ({})", d.id, d.title, d.status))
                .collect();
            if !open.is_empty() {
                bail!("task #{id} is waiting on unfinished dependencies: {}", open.join("; "));
            }
            bail!(
                "task #{id} cannot be claimed: status is '{}'{}",
                task.status,
                task.assignee.as_ref().map(|a| format!(", held by {a} until {}", task.lease_until.clone().unwrap_or_default())).unwrap_or_default()
            );
        }
        self.task_event(&task, "claim", agent, &format!("Claimed by {agent}"), json!({})).await?;
        Ok(task)
    }

    /// Claims the most important ready task in a project.
    pub async fn claim_next(&self, project: &Project, agent: &str, auto_only: bool) -> Result<Option<Task>> {
        self.expire_leases().await?;
        // Interactive agents skip ⚡ tasks while a worker is online to run them.
        let skip_auto = !auto_only && self.auto_reserved(project).await?;
        let ids: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT id FROM tasks WHERE project_id = ? AND status = 'todo' AND (? = 0 OR auto = 1) AND (? = 0 OR auto = 0) AND {DEPS_DONE} ORDER BY rank, id"
        ))
        .bind(project.id)
        .bind(auto_only)
        .bind(skip_auto)
        .fetch_all(&self.pool)
        .await?;
        for id in ids {
            if let Ok(t) = self.claim(id, agent).await {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    pub async fn set_autopilot(&self, project_id: i64, on: bool, max: i64) -> Result<()> {
        sqlx::query("UPDATE projects SET autopilot = ?, autopilot_max = ? WHERE id = ?")
            .bind(on)
            .bind(max.clamp(1, 10))
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn autopilot_projects(&self) -> Result<Vec<Project>> {
        Ok(sqlx::query_as("SELECT * FROM projects WHERE autopilot = 1 AND archived = 0").fetch_all(&self.pool).await?)
    }

    /// Ready To do tasks for the autopilot, in board order. A task is skipped after two autopilot runs that did not
    /// finish it, until the human touches it again (comment, edit, review, answer…), so a failing task cannot loop.
    pub async fn autopilot_candidates(&self, project_id: i64) -> Result<Vec<i64>> {
        Ok(sqlx::query_scalar(&format!(
            "SELECT id FROM tasks WHERE project_id = ? AND status = 'todo' AND {DEPS_DONE}
               AND (SELECT COUNT(*) FROM agent_sessions s JOIN session_tasks st ON st.session_id = s.id WHERE st.task_id = tasks.id AND s.started_by = 'autopilot'
                      AND s.created_at >= COALESCE((SELECT MAX(e.created_at) FROM events e WHERE e.task_id = tasks.id AND (e.author = 'human' OR e.author LIKE 'human:%')), '')) < 2
             ORDER BY rank, id"
        ))
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Extends the lease when `agent` holds the task. Silently does nothing otherwise.
    pub async fn heartbeat(&self, id: i64, agent: &str) -> Result<()> {
        sqlx::query("UPDATE tasks SET lease_until = ? WHERE id = ? AND assignee = ? AND status IN ('in_progress','blocked')")
            .bind(in_minutes(self.cfg.lease_minutes))
            .bind(id)
            .bind(agent)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn release(&self, id: i64, agent: &str, reason: &str) -> Result<Task> {
        let task = self.task(id).await?;
        if task.assignee.as_deref() != Some(agent) {
            bail!("task #{id} is not held by {agent}");
        }
        sqlx::query(&format!("UPDATE tasks SET status = 'todo', assignee = NULL, lease_until = NULL, {STOP_CLOCK} WHERE id = ?"))
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.task_event(&task, "release", agent, &format!("Released: {reason}"), json!({})).await?;
        self.task(id).await
    }

    /// Agent says the work is finished: goes to review (or straight to done).
    pub async fn finish(&self, id: i64, agent: &str, summary: &str) -> Result<Task> {
        let task = self.task(id).await?;
        if !matches!(task.status.as_str(), "in_progress" | "blocked" | "todo") {
            bail!("task #{id} is '{}' and cannot be finished", task.status);
        }
        let open: Vec<String> = self.criteria(id).await?.into_iter().filter(|c| !c.done).map(|c| format!("#{} {}", c.id, c.text)).collect();
        if !open.is_empty() {
            bail!(
                "these acceptance criteria are not checked yet: {}. Check them with check_criterion, or ask the human with ask_question if one should be dropped.",
                open.join("; ")
            );
        }
        let target = if task.needs_review { "review" } else { "done" };
        self.task_event(&task, "progress", agent, summary, json!({"final": true})).await?;
        let task = self.set_status(id, target, agent, "").await?;
        if target == "review" {
            let p = self.project_by_id(task.project_id).await?;
            notify::send(
                &self.cfg,
                &format!("Review: {} #{}", p.slug, task.id),
                &format!("{}\n\n{}", task.title, summary),
                &format!("{}/t/{}", self.cfg.base_url, task.id),
            )
            .await;
        }
        Ok(task)
    }

    /// Human review: approve → done, otherwise back to todo with feedback.
    pub async fn review(&self, id: i64, approve: bool, comment: &str) -> Result<(Task, i64)> {
        let task = self.task(id).await?;
        let (kind_body, target) = if approve {
            (format!("✅ Approved{}", if comment.trim().is_empty() { String::new() } else { format!("\n\n{}", comment.trim()) }), "done")
        } else {
            (format!("↩ Changes requested\n\n{}", comment.trim()), "todo")
        };
        let ev = self.task_event(&task, "review", &human(), &kind_body, json!({"approved": approve})).await?;
        let task = self.set_status(id, target, &human(), "").await?;
        Ok((task, ev))
    }

    // ------------------------------------------------------------- questions

    pub async fn ask(&self, task_id: i64, agent: &str, question: &str, options: &[String]) -> Result<Question> {
        let task = self.task(task_id).await?;
        let qid = sqlx::query("INSERT INTO questions (task_id, question, options, asked_by) VALUES (?,?,?,?)")
            .bind(task_id)
            .bind(question)
            .bind(serde_json::to_string(options)?)
            .bind(agent)
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        sqlx::query("UPDATE tasks SET status = 'blocked' WHERE id = ? AND status IN ('todo','in_progress')")
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        self.task_event(&task, "question", agent, question, json!({"question_id": qid, "options": options})).await?;
        let p = self.project_by_id(task.project_id).await?;
        let mut body = format!("{}\n\n{}", task.title, question);
        if !options.is_empty() {
            body.push_str(&format!("\n\nOptions: {}", options.join(" / ")));
        }
        notify::send(&self.cfg, &format!("Question: {} #{}", p.slug, task.id), &body, &format!("{}/t/{}", self.cfg.base_url, task.id)).await;
        self.question(qid).await
    }

    pub async fn question(&self, id: i64) -> Result<Question> {
        sqlx::query_as("SELECT * FROM questions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("question #{id} does not exist"))
    }

    pub async fn task_questions(&self, task_id: i64) -> Result<Vec<Question>> {
        Ok(sqlx::query_as("SELECT * FROM questions WHERE task_id = ? ORDER BY id").bind(task_id).fetch_all(&self.pool).await?)
    }

    pub async fn open_questions(&self) -> Result<Vec<OpenQuestion>> {
        Ok(sqlx::query_as(
            "SELECT q.id, q.task_id, t.title AS task_title, p.slug AS project_slug, q.question, q.options, q.asked_by, q.created_at
             FROM questions q JOIN tasks t ON t.id = q.task_id JOIN projects p ON p.id = t.project_id
             WHERE q.answer IS NULL ORDER BY q.id",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn answer(&self, question_id: i64, answer: &str) -> Result<i64> {
        let q = self.question(question_id).await?;
        if answer.trim().is_empty() {
            bail!("answer must not be empty");
        }
        sqlx::query("UPDATE questions SET answer = ?, answered_at = ? WHERE id = ?")
            .bind(answer.trim())
            .bind(now())
            .bind(question_id)
            .execute(&self.pool)
            .await?;
        let task = self.task(q.task_id).await?;
        let ev = self
            .task_event(&task, "answer", &human(), &format!("**Q:** {}\n\n**A:** {}", q.question, answer.trim()), json!({"question_id": question_id}))
            .await?;
        // Unblock when no other question is pending.
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM questions WHERE task_id = ? AND answer IS NULL")
            .bind(task.id)
            .fetch_one(&self.pool)
            .await?;
        if pending == 0 && task.status == "blocked" {
            let to = if task.assignee.is_some() { "in_progress" } else { "todo" };
            // The agent may have stopped waiting long ago: give it hours to come back after the answer,
            // instead of the normal lease, so the task does not fall back to To do meanwhile.
            let lease = in_minutes(self.cfg.lease_minutes.max(ANSWER_LEASE_MINUTES));
            sqlx::query("UPDATE tasks SET status = ?, lease_until = CASE WHEN ? = 'in_progress' THEN ? ELSE lease_until END WHERE id = ?")
                .bind(to)
                .bind(to)
                .bind(lease)
                .bind(task.id)
                .execute(&self.pool)
                .await?;
        }
        Ok(ev)
    }

    // ----------------------------------------------------------- attachments

    pub async fn save_attachment(
        &self,
        task_id: i64,
        event_id: Option<i64>,
        filename: &str,
        bytes: &[u8],
        caption: &str,
        author: &str,
    ) -> Result<Attachment> {
        self.task(task_id).await?;
        let filename = sanitize_filename(filename);
        let mime = mime_guess::from_path(&filename).first_or_octet_stream().essence_str().to_string();
        let ext = std::path::Path::new(&filename).extension().and_then(|e| e.to_str()).unwrap_or("bin").to_lowercase();
        let rel = format!("{task_id}/{}.{ext}", uuid::Uuid::new_v4());
        let abs = self.cfg.files_dir().join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap())?;
        tokio::fs::write(&abs, bytes).await.with_context(|| format!("writing {}", abs.display()))?;
        let id = sqlx::query("INSERT INTO attachments (task_id, event_id, filename, mime, size, path, caption, author) VALUES (?,?,?,?,?,?,?,?)")
            .bind(task_id)
            .bind(event_id)
            .bind(&filename)
            .bind(&mime)
            .bind(bytes.len() as i64)
            .bind(&rel)
            .bind(caption)
            .bind(author)
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        self.attachment(id).await
    }

    /// Keeps an image sent in an agent chat. It goes away with the session.
    pub async fn save_chat_image(&self, session: &str, filename: &str, bytes: &[u8]) -> Result<i64> {
        self.agent_session(session).await?;
        let filename = sanitize_filename(filename);
        let mime = mime_guess::from_path(&filename).first_or_octet_stream().essence_str().to_string();
        if !mime.starts_with("image/") || mime == "image/svg+xml" {
            bail!("{filename}: not an image");
        }
        // What the agent could not look at is better refused now.
        let (copy, max) = (bytes.to_vec(), self.cfg.agent_image_max_px);
        tokio::task::spawn_blocking(move || crate::images::for_agent(&copy, max)).await?.with_context(|| filename.clone())?;
        let ext = std::path::Path::new(&filename).extension().and_then(|e| e.to_str()).unwrap_or("bin").to_lowercase();
        let rel = format!("chat/{}.{ext}", uuid::Uuid::new_v4());
        let abs = self.cfg.files_dir().join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap())?;
        tokio::fs::write(&abs, bytes).await.with_context(|| format!("writing {}", abs.display()))?;
        Ok(sqlx::query("INSERT INTO attachments (session_id, filename, mime, size, path, author) VALUES (?,?,?,?,?,?)")
            .bind(session)
            .bind(&filename)
            .bind(&mime)
            .bind(bytes.len() as i64)
            .bind(&rel)
            .bind(human())
            .execute(&self.pool)
            .await?
            .last_insert_rowid())
    }

    pub async fn attachment(&self, id: i64) -> Result<Attachment> {
        sqlx::query_as("SELECT * FROM attachments WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("attachment #{id} does not exist"))
    }

    pub async fn attachments(&self, task_id: i64) -> Result<Vec<Attachment>> {
        Ok(sqlx::query_as("SELECT * FROM attachments WHERE task_id = ? ORDER BY id").bind(task_id).fetch_all(&self.pool).await?)
    }

    /// Removes an attachment of a task (file + row) and logs it in the timeline.
    pub async fn delete_attachment(&self, task_id: i64, id: i64, author: &str) -> Result<()> {
        let a = self.attachment(id).await?;
        if a.task_id != Some(task_id) {
            bail!("attachment #{id} does not belong to task #{task_id}");
        }
        sqlx::query("DELETE FROM attachments WHERE id = ?").bind(id).execute(&self.pool).await?;
        self.remove_file(&a.path).await;
        let task = self.task(task_id).await?;
        self.event(Some(task.project_id), Some(task_id), "comment", author, &format!("🗑 {}", a.filename), json!({"deleted_attachment": id})).await?;
        Ok(())
    }

    /// Deletes a task with its criteria, questions, events and attached files; logs it on the project.
    pub async fn delete_task(&self, id: i64, author: &str) -> Result<Task> {
        let task = self.task(id).await?;
        let paths: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT path FROM attachments WHERE task_id = ?1 OR session_id IN (SELECT s.id FROM agent_sessions s WHERE {ONLY_ON_TASK})"
        ))
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        // Chats of agents that worked on nothing else go with it.
        sqlx::query(&format!("DELETE FROM agent_sessions WHERE id IN (SELECT s.id FROM agent_sessions s WHERE {ONLY_ON_TASK})")).bind(id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM tasks WHERE id = ?").bind(id).execute(&self.pool).await?;
        for p in paths {
            self.remove_file(&p).await;
        }
        let _ = tokio::fs::remove_dir(self.cfg.files_dir().join(id.to_string())).await; // only when empty
        self.event(Some(task.project_id), None, "comment", author, &format!("🗑 #{} {}", task.id, task.title), json!({"deleted_task": id}))
            .await?;
        Ok(task)
    }

    /// Done and cancelled tasks with the space they take on the server, biggest first.
    pub async fn finished_tasks(&self) -> Result<Vec<FinishedTask>> {
        Ok(sqlx::query_as(&format!(
            "WITH chat AS (SELECT session_id, SUM(n) AS n FROM
                 (SELECT session_id, OCTET_LENGTH(data) AS n FROM session_events UNION ALL SELECT session_id, size FROM attachments WHERE session_id IS NOT NULL)
               GROUP BY session_id)
             SELECT t.id, p.slug AS project, t.title, t.status, COALESCE(t.completed_at, t.updated_at) AS finished_at,
               (SELECT COUNT(*) FROM attachments a WHERE a.task_id = t.id) AS files,
               (SELECT COALESCE(SUM(a.size), 0) FROM attachments a WHERE a.task_id = t.id) AS file_bytes,
               (SELECT COALESCE(SUM(c.n), 0) FROM agent_sessions s JOIN chat c ON c.session_id = s.id WHERE {}) AS chat_bytes
             FROM tasks t JOIN projects p ON p.id = t.project_id WHERE t.status IN ('done','cancelled')
             ORDER BY file_bytes + chat_bytes DESC, t.id",
            ONLY_ON_TASK.replace("?1", "t.id")
        ))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Finished, and no agent is on it (merging it, say).
    async fn is_finished(&self, id: i64) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1 AND status IN ('done','cancelled'))
               AND NOT EXISTS (SELECT 1 FROM agent_sessions WHERE task_id = ?1 AND status NOT IN ('ended','error'))",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Bulk delete: false = skipped (reopened meanwhile, or an agent is on it).
    pub async fn delete_finished_task(&self, id: i64, author: &str) -> Result<bool> {
        if !self.is_finished(id).await? {
            return Ok(false);
        }
        self.delete_task(id, author).await?;
        Ok(true)
    }

    /// Deletes all files of a finished task; its texts stay.
    pub async fn delete_task_files(&self, id: i64, author: &str) -> Result<bool> {
        if !self.is_finished(id).await? {
            return Ok(false);
        }
        let gone: Vec<(String, i64)> = sqlx::query_as("DELETE FROM attachments WHERE task_id = ? RETURNING path, size").bind(id).fetch_all(&self.pool).await?;
        if gone.is_empty() {
            return Ok(true);
        }
        for (p, _) in &gone {
            self.remove_file(p).await;
        }
        let task = self.task(id).await?;
        let mb = gone.iter().map(|(_, n)| n).sum::<i64>() as f64 / 1024.0 / 1024.0;
        self.event(Some(task.project_id), Some(id), "comment", author, &format!("🗑 {}× 📎 · {mb:.1} MB", gone.len()), json!({"deleted_files": gone.len()})).await?;
        Ok(true)
    }

    /// Tasks agents worked on in a worktree (and the one it was made for), and whether an agent is there now.
    pub async fn worktree_tasks(&self, worker: &str, path: &str, task: Option<i64>) -> Result<(Vec<Task>, bool)> {
        let tasks = sqlx::query_as(
            "SELECT * FROM tasks WHERE id = ?3 OR id IN
               (SELECT st.task_id FROM session_tasks st JOIN agent_sessions s ON s.id = st.session_id WHERE s.worker = ?1 AND s.cwd = ?2) ORDER BY id",
        )
        .bind(worker)
        .bind(path)
        .bind(task)
        .fetch_all(&self.pool)
        .await?;
        // A starting session has no folder yet: count it by its task.
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM agent_sessions WHERE worker = ?1 AND status NOT IN ('ended','error') AND (cwd = ?2 OR (cwd = '' AND task_id = ?3)))",
        )
        .bind(worker)
        .bind(path)
        .bind(task)
        .fetch_one(&self.pool)
        .await?;
        Ok((tasks, live))
    }

    pub async fn read_attachment(&self, a: &Attachment) -> Result<Vec<u8>> {
        Ok(tokio::fs::read(self.attachment_path(a)).await?)
    }

    pub fn attachment_path(&self, a: &Attachment) -> std::path::PathBuf {
        self.cfg.files_dir().join(&a.path)
    }

    /// Small preview of an image attachment, made on first use and kept next to the file.
    /// `kind`: "thumb" (small, on the page) or "view" (screen size, in the image viewer).
    pub fn thumb_path(&self, a: &Attachment, kind: &str) -> std::path::PathBuf {
        self.cfg.files_dir().join(format!("{}.{kind}", a.path))
    }

    /// Removes a stored file and its preview.
    async fn remove_file(&self, path: &str) {
        let full = self.cfg.files_dir().join(path);
        let _ = tokio::fs::remove_file(&full).await;
        let _ = tokio::fs::remove_file(format!("{}.thumb", full.display())).await;
        let _ = tokio::fs::remove_file(format!("{}.view", full.display())).await;
    }

    // ---------------------------------------------------------------- memory

    pub async fn memories(&self, project_id: Option<i64>, include_global: bool, include_inactive: bool) -> Result<Vec<Memory>> {
        Ok(sqlx::query_as(
            "SELECT * FROM memories
             WHERE ((?1 IS NULL AND project_id IS NULL) OR project_id = ?1 OR (?2 AND project_id IS NULL))
               AND (?3 OR status = 'active')
             ORDER BY CASE kind WHEN 'decision' THEN 0 WHEN 'convention' THEN 1 WHEN 'gotcha' THEN 2 WHEN 'glossary' THEN 3 ELSE 4 END, id",
        )
        .bind(project_id)
        .bind(include_global)
        .bind(include_inactive)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn search_memory(&self, project_id: Option<i64>, query: &str, kind: Option<&str>) -> Result<Vec<Memory>> {
        let all = self.memories(project_id, true, true).await?;
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        Ok(all
            .into_iter()
            .filter(|m| kind.map_or(true, |k| m.kind == k))
            .filter(|m| {
                let hay = format!("{} {} {}", m.title, m.body, m.tags).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .collect())
    }

    pub async fn memory(&self, id: i64) -> Result<Memory> {
        sqlx::query_as("SELECT * FROM memories WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("memory #{id} does not exist"))
    }

    pub async fn add_memory(
        &self,
        project_id: Option<i64>,
        kind: &str,
        title: &str,
        body: &str,
        tags: &str,
        author: &str,
        supersedes: Option<i64>,
    ) -> Result<Memory> {
        if !MEMORY_KINDS.contains(&kind) {
            bail!("unknown memory kind '{kind}', expected one of {}", MEMORY_KINDS.join(", "));
        }
        if title.trim().is_empty() {
            bail!("memory title must not be empty");
        }
        let id = sqlx::query("INSERT INTO memories (project_id, kind, title, body, tags, author) VALUES (?,?,?,?,?,?)")
            .bind(project_id)
            .bind(kind)
            .bind(title.trim())
            .bind(body)
            .bind(tags)
            .bind(author)
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        if let Some(old) = supersedes {
            self.memory(old).await?;
            sqlx::query("UPDATE memories SET status = 'superseded', superseded_by = ?, updated_at = ? WHERE id = ?")
                .bind(id)
                .bind(now())
                .bind(old)
                .execute(&self.pool)
                .await?;
        }
        let scope = if project_id.is_some() { "" } else { " (global)" };
        let note = supersedes.map(|o| format!(", supersedes #{o}")).unwrap_or_default();
        self.event(project_id, None, "memory", author, &format!("New {kind}{scope}: {}{note}", title.trim()), json!({"memory_id": id}))
            .await?;
        self.memory(id).await
    }

    pub async fn update_memory(&self, id: i64, title: &str, body: &str, tags: &str, status: &str, author: &str) -> Result<Memory> {
        let m = self.memory(id).await?;
        if !matches!(status, "active" | "superseded" | "archived") {
            bail!("memory status must be active, superseded or archived");
        }
        sqlx::query("UPDATE memories SET title = ?, body = ?, tags = ?, status = ?, updated_at = ? WHERE id = ?")
            .bind(title)
            .bind(body)
            .bind(tags)
            .bind(status)
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.event(m.project_id, None, "memory", author, &format!("Updated {}: {}", m.kind, title), json!({"memory_id": id})).await?;
        self.memory(id).await
    }

    pub async fn delete_memory(&self, id: i64, author: &str) -> Result<Memory> {
        let m = self.memory(id).await?;
        let mut tx = self.pool.begin().await?;
        // Entries it replaced stay replaced.
        sqlx::query("UPDATE memories SET superseded_by = NULL WHERE superseded_by = ?").bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM memories WHERE id = ?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.event(m.project_id, None, "memory", author, &format!("🗑 {}: {}", m.kind, m.title), json!({"deleted_memory": id})).await?;
        Ok(m)
    }

    // -------------------------------------------------------------- handoffs

    pub async fn add_handoff(&self, project: &Project, task_id: Option<i64>, author: &str, summary: &str, next_steps: &str) -> Result<Handoff> {
        let id = sqlx::query("INSERT INTO handoffs (project_id, task_id, author, summary, next_steps) VALUES (?,?,?,?,?)")
            .bind(project.id)
            .bind(task_id)
            .bind(author)
            .bind(summary)
            .bind(next_steps)
            .execute(&self.pool)
            .await?
            .last_insert_rowid();
        let body = if next_steps.trim().is_empty() { summary.to_string() } else { format!("{summary}\n\n**Next:** {next_steps}") };
        self.event(Some(project.id), task_id, "handoff", author, &body, json!({"handoff_id": id})).await?;
        Ok(sqlx::query_as("SELECT * FROM handoffs WHERE id = ?").bind(id).fetch_one(&self.pool).await?)
    }

    pub async fn handoffs(&self, project_id: i64, limit: i64) -> Result<Vec<Handoff>> {
        Ok(sqlx::query_as("SELECT * FROM handoffs WHERE project_id = ? ORDER BY id DESC LIMIT ?")
            .bind(project_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?)
    }

    // --------------------------------------------------------- git and usage

    pub async fn link_commit(&self, task_id: i64, author: &str, sha: &str, message: &str, branch: Option<&str>, url: Option<&str>) -> Result<()> {
        let task = self.task(task_id).await?;
        if let Some(b) = branch.filter(|b| !b.is_empty()) {
            sqlx::query("UPDATE tasks SET branch = ? WHERE id = ?").bind(b).bind(task_id).execute(&self.pool).await?;
        }
        let short: String = sha.chars().take(10).collect();
        self.task_event(&task, "commit", author, &format!("`{short}` {message}"), json!({"sha": sha, "branch": branch, "url": url})).await?;
        Ok(())
    }

    pub async fn add_usage(&self, task_id: i64, author: &str, input: i64, output: i64, cost: f64) -> Result<()> {
        let task = self.task(task_id).await?;
        sqlx::query("UPDATE tasks SET input_tokens = input_tokens + ?, output_tokens = output_tokens + ?, cost_usd = cost_usd + ? WHERE id = ?")
            .bind(input)
            .bind(output)
            .bind(cost)
            .bind(task_id)
            .execute(&self.pool)
            .await?;
        self.task_event(&task, "usage", author, &format!("Usage: {input} in / {output} out tokens, ${cost:.4}"), json!({})).await?;
        Ok(())
    }

    // ------------------------------------------------------------ agent view

    /// Everything an agent needs at the start of a session, as JSON.
    pub async fn context(&self, project: &Project, agent: &str) -> Result<Value> {
        let tasks = self.tasks(Some(project.id), &[]).await?;
        let mine: Vec<&TaskListItem> = tasks.iter().filter(|t| t.assignee.as_deref() == Some(agent)).collect();
        let ready: Vec<&TaskListItem> = tasks.iter().filter(|t| t.status == "todo" && t.open_deps == 0).take(15).collect();
        let blocked: Vec<&TaskListItem> = tasks.iter().filter(|t| t.status == "blocked").collect();
        let in_review: Vec<&TaskListItem> = tasks.iter().filter(|t| t.status == "review").collect();
        let others: Vec<&TaskListItem> =
            tasks.iter().filter(|t| t.status == "in_progress" && t.assignee.as_deref() != Some(agent)).collect();
        let memory = self.memories(Some(project.id), true, false).await?;
        let handoffs = self.handoffs(project.id, 3).await?;
        // Recently answered questions and review feedback the agent may not have seen.
        let feedback: Vec<FeedEvent> = self
            .feed(Some(project.id), 40)
            .await?
            .into_iter()
            .filter(|e| e.kind == "answer" || e.kind == "review")
            .take(8)
            .collect();
        let brief = |t: &&TaskListItem| {
            json!({"id": t.id, "title": t.title, "status": t.status, "priority": t.priority, "assignee": t.assignee,
                   "criteria": format!("{}/{}", t.criteria_done, t.criteria_total), "attachments": t.attachments,
                   "open_questions": t.open_questions})
        };
        Ok(json!({
            "agent": agent,
            "project": {"slug": project.slug, "name": project.name, "description": project.description, "repo_url": project.repo_url},
            "web": format!("{}/p/{}", self.cfg.base_url, project.slug),
            "memory": memory.iter().map(|m| json!({"id": m.id, "kind": m.kind, "scope": if m.project_id.is_some() {"project"} else {"global"},
                "title": m.title, "body": m.body, "tags": m.tags})).collect::<Vec<_>>(),
            "last_handoffs": handoffs,
            "my_tasks": mine.iter().map(brief).collect::<Vec<_>>(),
            "ready_tasks": ready.iter().map(brief).collect::<Vec<_>>(),
            "blocked_tasks": blocked.iter().map(brief).collect::<Vec<_>>(),
            "in_review": in_review.iter().map(brief).collect::<Vec<_>>(),
            "held_by_other_agents": others.iter().map(brief).collect::<Vec<_>>(),
            "recent_human_feedback": feedback,
        }))
    }

    pub async fn task_detail(&self, id: i64) -> Result<Value> {
        let task = self.task(id).await?;
        let project = self.project_by_id(task.project_id).await?;
        Ok(json!({
            "task": task,
            "project": project.slug,
            "web": format!("{}/t/{}", self.cfg.base_url, id),
            "criteria": self.criteria(id).await?,
            "depends_on": self.deps(id).await?,
            "blocks": self.dependents(id).await?,
            "questions": self.task_questions(id).await?,
            "attachments": self.attachments(id).await?.into_iter().map(|a| json!({
                "id": a.id, "filename": a.filename, "mime": a.mime, "size": a.size, "caption": a.caption,
                "author": a.author, "created_at": a.created_at, "event_id": a.event_id})).collect::<Vec<_>>(),
            "timeline": self.task_events(id).await?.into_iter().map(|e| json!({
                "id": e.id, "kind": e.kind, "author": e.author, "body": e.body, "at": e.created_at})).collect::<Vec<_>>(),
        }))
    }

    // --------------------------------------------------------------- workers

    pub async fn worker_online(&self, name: &str, hostname: &str, version: &str, projects: &Value) -> Result<()> {
        sqlx::query(
            "INSERT INTO workers (name, hostname, version, projects, online, last_seen) VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(name) DO UPDATE SET hostname = ?2, version = ?3, projects = ?4, online = 1, last_seen = ?5",
        )
        .bind(name)
        .bind(hostname)
        .bind(version)
        .bind(projects.to_string())
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn worker_claude(&self, name: &str, info: &Value) -> Result<()> {
        sqlx::query("UPDATE workers SET claude = ? WHERE name = ?").bind(info.to_string()).bind(name).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn worker_seen(&self, name: &str) -> Result<()> {
        sqlx::query("UPDATE workers SET last_seen = ? WHERE name = ?").bind(now()).bind(name).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn worker_offline(&self, name: &str) -> Result<()> {
        sqlx::query("UPDATE workers SET online = 0 WHERE name = ?").bind(name).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn all_workers_offline(&self) -> Result<()> {
        sqlx::query("UPDATE workers SET online = 0").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn workers(&self) -> Result<Vec<WorkerRow>> {
        Ok(sqlx::query_as("SELECT * FROM workers ORDER BY online DESC, name").fetch_all(&self.pool).await?)
    }

    /// Online workers that have the project checked out.
    /// Worktree folders sessions of a project have used on a machine, with the latest session's title; newest first.
    pub async fn worktrees(&self, project_id: i64, worker: &str) -> Result<Vec<(String, String)>> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT cwd, title, MAX(created_at) AS last FROM agent_sessions
             WHERE project_id = ? AND worker = ? AND cwd LIKE '%/task-%' GROUP BY cwd ORDER BY last DESC LIMIT 40",
        )
        .bind(project_id)
        .bind(worker)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(cwd, title, _)| (cwd, title)).collect())
    }

    pub async fn workers_for_project(&self, slug: &str) -> Result<Vec<WorkerRow>> {
        Ok(sqlx::query_as(
            "SELECT * FROM workers w WHERE online = 1 AND EXISTS
               (SELECT 1 FROM json_each(w.projects) j WHERE json_extract(j.value, '$.slug') = ?) ORDER BY name",
        )
        .bind(slug)
        .fetch_all(&self.pool)
        .await?)
    }

    /// True when an online worker runs ⚡ tasks of this project, so interactive agents leave them alone.
    pub async fn auto_reserved(&self, project: &Project) -> Result<bool> {
        let cutoff = (Utc::now() - Duration::minutes(3)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM workers w, json_each(w.projects) j
             WHERE w.online = 1 AND w.last_seen > ? AND json_extract(j.value, '$.slug') = ? AND json_extract(j.value, '$.auto')",
        )
        .bind(cutoff)
        .bind(&project.slug)
        .fetch_one(&self.pool)
        .await?;
        Ok(n > 0)
    }

    // -------------------------------------------------------- agent sessions

    #[allow(clippy::too_many_arguments)]
    pub async fn create_agent_session(
        &self,
        id: &str,
        worker: &str,
        project_id: i64,
        task_id: Option<i64>,
        title: &str,
        mode: &str,
        auto: bool,
        role: &str,
        started_by: &str,
    ) -> Result<AgentSession> {
        sqlx::query("INSERT INTO agent_sessions (id, worker, project_id, task_id, title, mode, auto, role, started_by) VALUES (?,?,?,?,?,?,?,?,?)")
            .bind(id)
            .bind(worker)
            .bind(project_id)
            .bind(task_id)
            .bind(title)
            .bind(mode)
            .bind(auto)
            .bind(role)
            .bind(started_by)
            .execute(&self.pool)
            .await?;
        if let Some(t) = task_id {
            self.link_session_task(id, t).await?;
        }
        self.agent_session(id).await
    }

    async fn link_session_task(&self, session: &str, task: i64) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO session_tasks (session_id, task_id) VALUES (?,?)").bind(session).bind(task).execute(&self.pool).await?;
        Ok(())
    }

    /// The session's agent went on to another task. The session stays listed on the earlier ones too.
    pub async fn move_agent_session(&self, id: &str, task: &Task) -> Result<()> {
        self.link_session_task(id, task.id).await?;
        sqlx::query("UPDATE agent_sessions SET task_id = ?, title = ?, updated_at = ? WHERE id = ?")
            .bind(task.id)
            .bind(session_title(task))
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_session_auto(&self, id: &str, auto: bool) -> Result<()> {
        sqlx::query("UPDATE agent_sessions SET auto = ? WHERE id = ?").bind(auto).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    // ----------------------------------------------------------------- inbox

    pub async fn inbox_add(&self, session_id: Option<&str>, task_id: Option<i64>, author: &str, body: &str) -> Result<InboxMessage> {
        Ok(sqlx::query_as("INSERT INTO inbox (session_id, task_id, author, body) VALUES (?,?,?,?) RETURNING *")
            .bind(session_id)
            .bind(task_id)
            .bind(author)
            .bind(body)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn inbox_message(&self, session_id: &str, id: i64) -> Result<InboxMessage> {
        sqlx::query_as("SELECT * FROM inbox WHERE id = ? AND session_id = ?")
            .bind(id)
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("message {id} does not exist"))
    }

    /// Removes an undelivered message, also from the session's transcript.
    pub async fn inbox_delete(&self, session_id: &str, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM inbox WHERE id = ? AND session_id = ? AND delivered_at IS NULL").bind(id).bind(session_id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM session_events WHERE session_id = ? AND json_extract(data, '$.kind') = 'inbox' AND json_extract(data, '$.id') = ?")
            .bind(session_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The agent that claimed the task last.
    pub async fn last_claimer(&self, task_id: i64) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT author FROM events WHERE task_id = ? AND kind = 'claim' ORDER BY id DESC LIMIT 1").bind(task_id).fetch_optional(&self.pool).await?)
    }

    pub async fn inbox_pending_for_task(&self, task_id: i64) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM inbox i LEFT JOIN agent_sessions s ON s.id = i.session_id
             WHERE i.task_id = ? AND i.delivered_at IS NULL AND (i.session_id IS NULL OR s.status NOT IN ('ended','error'))",
        ).bind(task_id).fetch_one(&self.pool).await?)
    }

    pub async fn inbox_delivered(&self, ids: &[i64], via: &str) -> Result<()> {
        for id in ids {
            sqlx::query("UPDATE inbox SET delivered_at = ?, delivered_via = ? WHERE id = ? AND delivered_at IS NULL")
                .bind(now())
                .bind(via)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    /// Undelivered task-targeted messages (no live session took them) for tasks `agent` has claimed; marks them delivered.
    pub async fn inbox_take_for_agent(&self, agent: &str, task_id: Option<i64>) -> Result<Vec<InboxMessage>> {
        let msgs: Vec<InboxMessage> = sqlx::query_as(
            "SELECT i.* FROM inbox i JOIN tasks t ON t.id = i.task_id
             WHERE i.delivered_at IS NULL AND i.session_id IS NULL AND (t.assignee = ?1 OR i.task_id = ?2
               OR (t.status = 'done' AND ?1 = (SELECT e.author FROM events e WHERE e.task_id = t.id AND e.kind = 'claim' ORDER BY e.id DESC LIMIT 1))) ORDER BY i.id",
        )
        .bind(agent)
        .bind(task_id)
        .fetch_all(&self.pool)
        .await?;
        let ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
        self.inbox_delivered(&ids, &format!("mcp:{agent}")).await?;
        Ok(msgs)
    }

    /// Project events after the agent's cursor (at most `limit`), advancing the cursor. First call: only the last few.
    pub async fn events_since_cursor(&self, agent: &str, project_id: i64, limit: i64) -> Result<Vec<Event>> {
        let cursor: Option<i64> = sqlx::query_scalar("SELECT last_id FROM event_cursors WHERE agent = ? AND project_id = ?")
            .bind(agent)
            .bind(project_id)
            .fetch_optional(&self.pool)
            .await?;
        let mut evs: Vec<Event> = match cursor {
            Some(c) => sqlx::query_as(
                "SELECT * FROM events WHERE project_id = ? AND id > ? AND kind NOT IN ('reorder') ORDER BY id LIMIT ?",
            )
            .bind(project_id)
            .bind(c)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?,
            None => {
                let mut v: Vec<Event> = sqlx::query_as(
                    "SELECT * FROM events WHERE project_id = ? AND kind NOT IN ('reorder') ORDER BY id DESC LIMIT 10",
                )
                .bind(project_id)
                .fetch_all(&self.pool)
                .await?;
                v.reverse();
                v
            }
        };
        let last = match evs.last() {
            Some(e) => e.id,
            None if cursor.is_some() => return Ok(evs),
            None => sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events").fetch_one(&self.pool).await?,
        };
        sqlx::query("INSERT INTO event_cursors (agent, project_id, last_id) VALUES (?,?,?) ON CONFLICT(agent, project_id) DO UPDATE SET last_id = excluded.last_id")
            .bind(agent)
            .bind(project_id)
            .bind(last)
            .execute(&self.pool)
            .await?;
        evs.retain(|e| e.kind != "reorder");
        Ok(evs)
    }

    pub async fn max_event_id(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM events").fetch_one(&self.pool).await?)
    }

    /// Project events with id > `after` (for dispatcher sessions).
    pub async fn project_events_after(&self, project_id: i64, after: i64) -> Result<Vec<Event>> {
        Ok(sqlx::query_as("SELECT * FROM events WHERE project_id = ? AND id > ? AND kind != 'reorder' ORDER BY id LIMIT 50")
            .bind(project_id)
            .bind(after)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn agent_session(&self, id: &str) -> Result<AgentSession> {
        sqlx::query_as("SELECT *, EXISTS (SELECT 1 FROM session_requests r WHERE r.session_id = agent_sessions.id) AS waiting FROM agent_sessions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| anyhow!("session {id} does not exist"))
    }

    pub async fn update_agent_session(&self, id: &str, status: Option<&str>, cwd: Option<&str>, branch: Option<&str>, mode: Option<&str>, error: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE agent_sessions SET status = COALESCE(?, status), cwd = COALESCE(?, cwd), branch = COALESCE(?, branch),
               mode = COALESCE(?, mode), error = COALESCE(?, error), updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(cwd)
        .bind(branch)
        .bind(mode)
        .bind(error)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Live sessions first. With `task_id`: every session that has worked on the task, those on it right now first.
    pub async fn agent_sessions(&self, project_id: Option<i64>, task_id: Option<i64>, limit: i64) -> Result<Vec<AgentSession>> {
        Ok(sqlx::query_as(
            "SELECT *, EXISTS (SELECT 1 FROM session_requests r WHERE r.session_id = agent_sessions.id) AS waiting FROM agent_sessions WHERE (?1 IS NULL OR project_id = ?1) AND (?2 IS NULL OR id IN (SELECT session_id FROM session_tasks WHERE task_id = ?2))
             ORDER BY CASE WHEN status IN ('ended','error') THEN 1 ELSE 0 END, CASE WHEN ?2 IS NULL OR task_id = ?2 THEN 0 ELSE 1 END, created_at DESC LIMIT ?3",
        )
        .bind(project_id)
        .bind(task_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Live sessions to tell about a task: those on it now, or else those that worked on it and have since moved on.
    pub async fn live_sessions_for_task(&self, task_id: i64) -> Result<Vec<AgentSession>> {
        let mut live = self.agent_sessions(None, Some(task_id), 20).await?;
        live.retain(|s| !matches!(s.status.as_str(), "ended" | "error"));
        if live.iter().any(|s| s.task_id == Some(task_id)) {
            live.retain(|s| s.task_id == Some(task_id));
        }
        Ok(live)
    }

    pub async fn live_agent_sessions(&self, worker: Option<&str>) -> Result<Vec<AgentSession>> {
        Ok(sqlx::query_as("SELECT *, EXISTS (SELECT 1 FROM session_requests r WHERE r.session_id = agent_sessions.id) AS waiting FROM agent_sessions WHERE status NOT IN ('ended','error') AND (?1 IS NULL OR worker = ?1)")
            .bind(worker)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn add_session_event(&self, session_id: &str, data: &Value) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "INSERT INTO session_events (session_id, seq, data)
             VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM session_events WHERE session_id = ?1), ?2) RETURNING seq",
        )
        .bind(session_id)
        .bind(data.to_string())
        .fetch_one(&self.pool)
        .await?)
    }

    /// Keeps the list of unanswered permission requests and forms up to date with a session's events.
    pub async fn track_request(&self, session_id: &str, ev: &Value) -> Result<()> {
        let id = ev["request_id"].as_str();
        match (ev["kind"].as_str().unwrap_or(""), id) {
            ("permission" | "elicitation", Some(id)) => {
                sqlx::query("INSERT OR REPLACE INTO session_requests (request_id, session_id, data) VALUES (?, ?, ?)")
                    .bind(id)
                    .bind(session_id)
                    .bind(ev.to_string())
                    .execute(&self.pool)
                    .await?;
            }
            ("permission_resolved" | "elicitation_resolved", Some(id)) => {
                sqlx::query("DELETE FROM session_requests WHERE request_id = ?").bind(id).execute(&self.pool).await?;
            }
            // Nothing can be pending any more.
            ("turn_end", _) => {
                sqlx::query("DELETE FROM session_requests WHERE session_id = ?").bind(session_id).execute(&self.pool).await?;
            }
            ("status", _) if matches!(ev["status"].as_str(), Some("idle" | "ended" | "error")) => {
                sqlx::query("DELETE FROM session_requests WHERE session_id = ?").bind(session_id).execute(&self.pool).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// What agents wait for: permission requests and forms, oldest first.
    pub async fn open_requests(&self) -> Result<Vec<SessionRequest>> {
        Ok(sqlx::query_as(
            "SELECT r.request_id, r.session_id, r.data, r.created_at, s.title, s.worker, p.slug AS project_slug
             FROM session_requests r JOIN agent_sessions s ON s.id = r.session_id JOIN projects p ON p.id = s.project_id
             WHERE s.status NOT IN ('ended','error') ORDER BY r.created_at",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The last `n` transcript events of a session, oldest first.
    pub async fn last_session_events(&self, session_id: &str, n: i64) -> Result<Vec<Value>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT data FROM session_events WHERE session_id = ? ORDER BY seq DESC LIMIT ?")
            .bind(session_id)
            .bind(n)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().rev().filter_map(|(d,)| serde_json::from_str(&d).ok()).collect())
    }

    /// The `limit` events just before `before`, oldest first.
    pub async fn session_events_before(&self, session_id: &str, before: i64, limit: i64) -> Result<Vec<(i64, String)>> {
        let mut rows: Vec<(i64, String)> = sqlx::query_as("SELECT seq, data FROM session_events WHERE session_id = ? AND seq < ? ORDER BY seq DESC LIMIT ?")
            .bind(session_id)
            .bind(before)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        rows.reverse();
        Ok(rows)
    }

    /// Status events before `before` (they carry the session's modes, models and options).
    pub async fn session_status_before(&self, session_id: &str, before: i64) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT data FROM session_events WHERE session_id = ? AND seq < ? AND json_extract(data, '$.kind') = 'status' ORDER BY seq")
            .bind(session_id)
            .bind(before)
            .fetch_all(&self.pool)
            .await?)
    }

    pub async fn session_events(&self, session_id: &str, after: i64) -> Result<Vec<(i64, String)>> {
        Ok(sqlx::query_as("SELECT seq, data FROM session_events WHERE session_id = ? AND seq > ? ORDER BY seq")
            .bind(session_id)
            .bind(after)
            .fetch_all(&self.pool)
            .await?)
    }

    // ------------------------------------------------------------------ auth

    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(key).fetch_optional(&self.pool).await?)
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_password(&self, password: &str) -> Result<()> {
        self.set_setting("password_hash", &hash_password(password)?).await?;
        // Log out all existing sessions.
        sqlx::query("DELETE FROM web_sessions").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn check_password(&self, password: &str) -> Result<bool> {
        let Some(stored) = self.setting("password_hash").await? else { return Ok(false) };
        password_matches(password, &stored)
    }

    /// Logs in the owner (`viewer` None) or a read-only user.
    /// `mfa`: logged in with a second factor.
    pub async fn create_session(&self, viewer: Option<i64>, mfa: bool) -> Result<String> {
        let token = random_token();
        sqlx::query("INSERT INTO web_sessions (token_hash, expires_at, viewer_id, mfa_login) VALUES (?, ?, ?, ?)")
            .bind(sha256_hex(&token))
            .bind(in_minutes(60 * 24 * 30))
            .bind(viewer)
            .bind(mfa)
            .execute(&self.pool)
            .await?;
        if let Some(id) = viewer {
            sqlx::query("UPDATE viewers SET last_login = ? WHERE id = ?").bind(now()).bind(id).execute(&self.pool).await?;
        }
        sqlx::query("DELETE FROM web_sessions WHERE expires_at < ?").bind(now()).execute(&self.pool).await?;
        Ok(token)
    }

    /// Whether this is a session of the owner (read-only users: [`Self::session_viewer`]).
    pub async fn session_valid(&self, token: &str) -> Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions WHERE token_hash = ? AND expires_at > ? AND viewer_id IS NULL")
            .bind(sha256_hex(token))
            .bind(now())
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    // ---------------------------------------------------- users and groups

    pub async fn viewers(&self) -> Result<Vec<Viewer>> {
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM viewers ORDER BY name").fetch_all(&self.pool).await?;
        let mut out = Vec::new();
        for id in ids {
            out.push(self.viewer(id).await?);
        }
        Ok(out)
    }

    fn parse_perms(rows: Vec<(i64, String)>) -> HashMap<i64, Vec<String>> {
        rows.into_iter().map(|(p, perms)| (p, perms.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect())).collect()
    }

    /// A user with their own permissions, their groups and what both give together.
    pub async fn viewer(&self, id: i64) -> Result<Viewer> {
        let (name, totp, last_login): (String, bool, Option<String>) =
            sqlx::query_as("SELECT name, totp_secret <> '', last_login FROM viewers WHERE id = ?").bind(id).fetch_one(&self.pool).await?;
        let own = Self::parse_perms(sqlx::query_as("SELECT project_id, perms FROM viewer_projects WHERE viewer_id = ?").bind(id).fetch_all(&self.pool).await?);
        let groups: Vec<i64> = sqlx::query_scalar("SELECT group_id FROM group_members WHERE viewer_id = ?").bind(id).fetch_all(&self.pool).await?;
        let from_groups: Vec<(i64, String)> = sqlx::query_as(
            "SELECT gp.project_id, gp.perms FROM group_projects gp JOIN group_members m ON m.group_id = gp.group_id WHERE m.viewer_id = ?",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        let mut perms = own.clone();
        for (p, list) in from_groups.into_iter().map(|(p, s)| (p, s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect::<Vec<_>>())) {
            let e = perms.entry(p).or_default();
            for x in list {
                if !e.contains(&x) {
                    e.push(x);
                }
            }
        }
        let mut projects: Vec<i64> = perms.keys().copied().collect();
        projects.sort();
        Ok(Viewer { id, name, projects, perms, own, groups, totp, last_login })
    }

    pub async fn viewer_id(&self, name: &str) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT id FROM viewers WHERE name = ?").bind(name).fetch_one(&self.pool).await?)
    }

    /// The user of this browser session, with the projects and permissions they have right now.
    pub async fn session_viewer(&self, token: &str) -> Result<Option<Viewer>> {
        let id: Option<i64> = sqlx::query_scalar("SELECT viewer_id FROM web_sessions WHERE token_hash = ? AND expires_at > ? AND viewer_id IS NOT NULL")
            .bind(sha256_hex(token))
            .bind(now())
            .fetch_optional(&self.pool)
            .await?;
        match id {
            Some(id) => Ok(Some(self.viewer(id).await?)),
            None => Ok(None),
        }
    }

    pub async fn check_viewer(&self, name: &str, password: &str) -> Result<Option<i64>> {
        let row: Option<(i64, String)> = sqlx::query_as("SELECT id, password_hash FROM viewers WHERE name = ?").bind(name).fetch_optional(&self.pool).await?;
        let Some((id, hash)) = row else {
            // Take as long as for a name that exists.
            let _ = hash_password("no such user");
            return Ok(None);
        };
        Ok(password_matches(password, &hash)?.then_some(id))
    }

    fn check_name(name: &str) -> Result<&str> {
        let name = name.trim();
        if name.is_empty() {
            bail!("name is empty");
        }
        // A user's actions are signed "human:<name>".
        if name.contains(|c: char| c == ':' || c.is_control()) {
            bail!("name must not contain ':'");
        }
        Ok(name)
    }

    fn taken(e: sqlx::Error) -> anyhow::Error {
        match &e {
            sqlx::Error::Database(d) if d.is_unique_violation() => anyhow!(crate::i18n::t("view.name_taken")),
            _ => e.into(),
        }
    }

    /// `projects`: (project id, permissions) — read is implied.
    pub async fn create_viewer(&self, name: &str, password: &str, projects: &[(i64, Vec<String>)], groups: &[i64]) -> Result<i64> {
        let name = Self::check_name(name)?;
        let hash = hash_password(password)?;
        let mut tx = self.pool.begin().await?;
        let id = sqlx::query("INSERT INTO viewers (name, password_hash) VALUES (?, ?)").bind(name).bind(hash).execute(&mut *tx).await.map_err(Self::taken)?.last_insert_rowid();
        Self::set_perms(&mut tx, "viewer_projects", "viewer_id", id, projects).await?;
        Self::set_user_groups(&mut tx, id, groups).await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn set_perms(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, table: &str, col: &str, id: i64, projects: &[(i64, Vec<String>)]) -> Result<()> {
        sqlx::query(&format!("DELETE FROM {table} WHERE {col} = ?")).bind(id).execute(&mut **tx).await?;
        for (p, perms) in projects {
            let mut perms: Vec<&str> = perms.iter().map(String::as_str).collect();
            if !perms.contains(&"read") {
                perms.insert(0, "read");
            }
            sqlx::query(&format!("INSERT OR IGNORE INTO {table} ({col}, project_id, perms) VALUES (?, ?, ?)"))
                .bind(id)
                .bind(p)
                .bind(perms.join(","))
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    async fn set_user_groups(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, id: i64, groups: &[i64]) -> Result<()> {
        sqlx::query("DELETE FROM group_members WHERE viewer_id = ?").bind(id).execute(&mut **tx).await?;
        for g in groups {
            sqlx::query("INSERT OR IGNORE INTO group_members (group_id, viewer_id) SELECT id, ? FROM user_groups WHERE id = ?").bind(id).bind(g).execute(&mut **tx).await?;
        }
        Ok(())
    }

    pub async fn update_viewer(&self, id: i64, password: &str, projects: &[(i64, Vec<String>)], groups: &[i64]) -> Result<()> {
        let hash = if password.is_empty() { None } else { Some(hash_password(password)?) };
        let mut tx = self.pool.begin().await?;
        if let Some(hash) = hash {
            sqlx::query("UPDATE viewers SET password_hash = ? WHERE id = ?").bind(hash).bind(id).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM web_sessions WHERE viewer_id = ?").bind(id).execute(&mut *tx).await?;
        }
        Self::set_perms(&mut tx, "viewer_projects", "viewer_id", id, projects).await?;
        Self::set_user_groups(&mut tx, id, groups).await?;
        tx.commit().await?;
        Ok(())
    }

    /// A user changes their own password (the current one must match); their other sessions end.
    pub async fn change_viewer_password(&self, id: i64, current: &str, new: &str, keep_token: &str) -> Result<bool> {
        let hash: String = sqlx::query_scalar("SELECT password_hash FROM viewers WHERE id = ?").bind(id).fetch_one(&self.pool).await?;
        if !password_matches(current, &hash)? {
            return Ok(false);
        }
        sqlx::query("UPDATE viewers SET password_hash = ? WHERE id = ?").bind(hash_password(new)?).bind(id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM web_sessions WHERE viewer_id = ? AND token_hash <> ?").bind(id).bind(sha256_hex(keep_token)).execute(&self.pool).await?;
        Ok(true)
    }

    /// Their sessions and group memberships go with them (foreign keys).
    pub async fn delete_viewer(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM viewers WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn groups(&self) -> Result<Vec<Group>> {
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM user_groups ORDER BY name").fetch_all(&self.pool).await?;
        let mut out = Vec::new();
        for (id, name) in rows {
            let perms = Self::parse_perms(sqlx::query_as("SELECT project_id, perms FROM group_projects WHERE group_id = ?").bind(id).fetch_all(&self.pool).await?);
            let members: Vec<i64> = sqlx::query_scalar("SELECT viewer_id FROM group_members WHERE group_id = ?").bind(id).fetch_all(&self.pool).await?;
            out.push(Group { id, name, perms, members });
        }
        Ok(out)
    }

    pub async fn save_group(&self, id: Option<i64>, name: &str, projects: &[(i64, Vec<String>)], members: &[i64]) -> Result<i64> {
        let name = Self::check_name(name)?;
        let mut tx = self.pool.begin().await?;
        let id = match id {
            Some(id) => {
                sqlx::query("UPDATE user_groups SET name = ? WHERE id = ?").bind(name).bind(id).execute(&mut *tx).await.map_err(Self::taken)?;
                id
            }
            None => sqlx::query("INSERT INTO user_groups (name) VALUES (?)").bind(name).execute(&mut *tx).await.map_err(Self::taken)?.last_insert_rowid(),
        };
        Self::set_perms(&mut tx, "group_projects", "group_id", id, projects).await?;
        sqlx::query("DELETE FROM group_members WHERE group_id = ?").bind(id).execute(&mut *tx).await?;
        for v in members {
            sqlx::query("INSERT OR IGNORE INTO group_members (group_id, viewer_id) SELECT ?, id FROM viewers WHERE id = ?").bind(id).bind(v).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    pub async fn delete_group(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM user_groups WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }

    // ---------------------------------------------------- second factor (TOTP)
    //
    // An account is the owner (`None`) or a user (`Some(id)`). The owner's secret lives in settings, a user's in
    // their row.

    /// Whether everyone must log in with a second factor.
    pub async fn mfa_required(&self) -> Result<bool> {
        Ok(self.setting("mfa_required").await?.as_deref() == Some("1"))
    }

    pub async fn set_mfa_required(&self, on: bool) -> Result<()> {
        self.set_setting("mfa_required", if on { "1" } else { "" }).await
    }

    /// Whether this session was opened with a second factor.
    pub async fn session_mfa_login(&self, token: &str) -> Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions WHERE token_hash = ? AND mfa_login = 1").bind(sha256_hex(token)).fetch_one(&self.pool).await?;
        Ok(n > 0)
    }

    pub async fn set_session_mfa_login(&self, token: &str) -> Result<()> {
        sqlx::query("UPDATE web_sessions SET mfa_login = 1 WHERE token_hash = ?").bind(sha256_hex(token)).execute(&self.pool).await?;
        Ok(())
    }

    /// Whether this browser session passed the second factor recently (remote desktops, the owner only).
    pub async fn session_mfa_ok(&self, token: &str) -> Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions WHERE token_hash = ? AND expires_at > ?2 AND mfa_until > ?2 AND viewer_id IS NULL")
            .bind(sha256_hex(token))
            .bind(now())
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    pub async fn set_session_mfa(&self, token: &str, minutes: i64) -> Result<()> {
        sqlx::query("UPDATE web_sessions SET mfa_until = ? WHERE token_hash = ?").bind(in_minutes(minutes)).bind(sha256_hex(token)).execute(&self.pool).await?;
        Ok(())
    }

    /// The owner has a second factor.
    pub async fn totp_enabled(&self) -> Result<bool> {
        self.account_totp(None).await
    }

    pub async fn account_totp(&self, account: Option<i64>) -> Result<bool> {
        Ok(!self.account_secret(account).await?.is_empty())
    }

    async fn account_secret(&self, account: Option<i64>) -> Result<String> {
        Ok(match account {
            None => self.setting("totp_secret").await?.unwrap_or_default(),
            Some(id) => sqlx::query_scalar("SELECT totp_secret FROM viewers WHERE id = ?").bind(id).fetch_optional(&self.pool).await?.unwrap_or_default(),
        })
    }

    async fn account_last_step(&self, account: Option<i64>) -> Result<u64> {
        Ok(match account {
            None => self.setting("totp_last_step").await?.and_then(|s| s.parse().ok()).unwrap_or(0),
            Some(id) => sqlx::query_scalar::<_, i64>("SELECT totp_last FROM viewers WHERE id = ?").bind(id).fetch_optional(&self.pool).await?.unwrap_or(0) as u64,
        })
    }

    async fn set_account_totp(&self, account: Option<i64>, secret: &str, step: u64) -> Result<()> {
        match account {
            None => {
                self.set_setting("totp_secret", secret).await?;
                self.set_setting("totp_last_step", &step.to_string()).await?;
            }
            Some(id) => {
                sqlx::query("UPDATE viewers SET totp_secret = ?, totp_last = ? WHERE id = ?").bind(secret).bind(step as i64).bind(id).execute(&self.pool).await?;
            }
        }
        Ok(())
    }

    /// A new secret for setting up an authenticator app: (secret base32, otpauth URL, QR PNG base64).
    pub fn totp_new(label: &str) -> Result<(String, String, String)> {
        let secret = totp_rs::Secret::generate_secret().to_encoded().to_string();
        Self::totp_show(&secret, label)
    }

    pub fn totp_show(secret: &str, label: &str) -> Result<(String, String, String)> {
        let t = totp(secret, label)?;
        Ok((secret.to_string(), t.get_url(), t.get_qr_base64().map_err(|e| anyhow!("{e}"))?))
    }

    /// Starts enabling the owner's TOTP (Settings): a new secret waiting for its first code.
    pub async fn totp_begin(&self) -> Result<(String, String, String)> {
        let s = Self::totp_new("owner")?;
        self.set_setting("totp_pending", &s.0).await?;
        Ok(s)
    }

    pub async fn totp_pending(&self) -> Result<Option<(String, String, String)>> {
        let Some(secret) = self.setting("totp_pending").await?.filter(|s| !s.is_empty()) else { return Ok(None) };
        Ok(Some(Self::totp_show(&secret, "owner")?))
    }

    /// Finishes enabling the owner's TOTP when `code` matches the pending secret.
    pub async fn totp_confirm(&self, code: &str) -> Result<bool> {
        let Some(secret) = self.setting("totp_pending").await?.filter(|s| !s.is_empty()) else { return Ok(false) };
        if !self.account_totp_setup(None, &secret, code).await? {
            return Ok(false);
        }
        self.set_setting("totp_pending", "").await?;
        Ok(true)
    }

    /// Sets an account's secret when `code` from the new authenticator matches it.
    pub async fn account_totp_setup(&self, account: Option<i64>, secret: &str, code: &str) -> Result<bool> {
        match totp_match(secret, code, 0)? {
            Some(step) => {
                self.set_account_totp(account, secret, step).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Verifies the owner's code.
    pub async fn totp_verify(&self, code: &str) -> Result<bool> {
        self.account_totp_verify(None, code).await
    }

    /// Verifies a code against the account's secret (each code works only once).
    pub async fn account_totp_verify(&self, account: Option<i64>, code: &str) -> Result<bool> {
        let secret = self.account_secret(account).await?;
        if secret.is_empty() {
            return Ok(false);
        }
        match totp_match(&secret, code, self.account_last_step(account).await?)? {
            Some(step) => {
                self.set_account_totp(account, &secret, step).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Turns off the owner's second factor (remote desktops lock until it is set up again).
    pub async fn totp_disable(&self) -> Result<()> {
        self.set_setting("totp_secret", "").await?;
        self.set_setting("totp_pending", "").await?;
        sqlx::query("UPDATE web_sessions SET mfa_until = NULL").execute(&self.pool).await?;
        Ok(())
    }

    /// Removes a user's second factor (lost phone); with two-factor required they set up a new one at the next login.
    pub async fn viewer_totp_reset(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE viewers SET totp_secret = '', totp_last = 0 WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn delete_session(&self, token: &str) -> Result<()> {
        sqlx::query("DELETE FROM web_sessions WHERE token_hash = ?").bind(sha256_hex(token)).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn create_api_token(&self, name: &str) -> Result<String> {
        let token = format!("hrn_{}", random_token());
        sqlx::query("INSERT INTO api_tokens (name, token_hash) VALUES (?, ?)").bind(name).bind(sha256_hex(&token)).execute(&self.pool).await?;
        Ok(token)
    }

    pub async fn api_token_name(&self, token: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT name FROM api_tokens WHERE token_hash = ?").bind(sha256_hex(token)).fetch_optional(&self.pool).await?)
    }

    pub async fn api_tokens(&self) -> Result<Vec<(i64, String, String)>> {
        Ok(sqlx::query_as("SELECT id, name, created_at FROM api_tokens ORDER BY id").fetch_all(&self.pool).await?)
    }

    pub async fn revoke_api_token(&self, id: i64) -> Result<()> {
        sqlx::query("DELETE FROM api_tokens WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file");
    let clean: String = base.chars().map(|c| if c.is_alphanumeric() || "._- ".contains(c) { c } else { '_' }).collect();
    let clean = clean.trim_matches(['.', ' ']).to_string();
    if clean.is_empty() { "file".into() } else { clean.chars().take(120).collect() }
}
