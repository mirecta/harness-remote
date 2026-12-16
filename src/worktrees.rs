//! Disk space of a worker's machine: task worktrees and build folders, what can be removed and removing it.
//! The server decides when (see `Hub::cleanup_tick`), this side refuses whatever would lose work.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::process::Command;

use super::{git, worktree_task, State};

/// One folder the worker knows about. Only these can be removed or cleaned.
#[derive(Default, Clone)]
struct Entry {
    /// worktree | main (a project's checkout) | other (a folder next to a project with a build in it)
    kind: &'static str,
    project: String,
    path: PathBuf,
    /// The checkout the worktree belongs to.
    repo: PathBuf,
    /// Made by this worker for a task (the automatic cleanup touches only these).
    task: Option<i64>,
    branch: String,
    dirty: usize,
    /// Files outside git that a build would not bring back.
    extra: Vec<String>,
    merged: bool,
    builds: Vec<PathBuf>,
    error: String,
}

impl Entry {
    fn removable(&self) -> Result<()> {
        if !self.error.is_empty() {
            bail!("{}", self.error);
        }
        if self.dirty > 0 {
            bail!("{} uncommitted changes", self.dirty);
        }
        if !self.extra.is_empty() {
            bail!("files that are not in git: {}", self.extra.join(", "));
        }
        if !self.merged {
            bail!("not merged into the default branch");
        }
        Ok(())
    }
}

/// A folder tools fill again by themselves (cargo's target, node_modules, caches).
fn rebuildable(p: &Path) -> bool {
    let real_dir = p.symlink_metadata().is_ok_and(|m| m.is_dir());
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    real_dir && (matches!(name.as_str(), "node_modules" | "__pycache__") || (p.join("CACHEDIR.TAG").is_file() && !p.join("pyvenv.cfg").exists()))
}

/// Ignored things nobody misses: links (their target stays) and Claude Code's local permissions.
fn disposable(p: &Path) -> bool {
    if p.symlink_metadata().is_ok_and(|m| m.is_symlink()) || p.ends_with(".claude/settings.local.json") {
        return true;
    }
    p.ends_with(".claude")
        && std::fs::read_dir(p).is_ok_and(|d| d.flatten().all(|e| e.file_name() == "settings.local.json"))
}

/// Fills in what git says about a checkout.
async fn inspect(e: &mut Entry) {
    let out = match git(&e.path, &["--no-optional-locks", "status", "--porcelain", "-z", "--ignored"]).await {
        Ok(o) => o,
        Err(err) => {
            e.error = format!("{err:#}");
            return;
        }
    };
    let mut parts = out.split('\0');
    while let Some(item) = parts.next() {
        let (Some(code), Some(rel)) = (item.get(..2), item.get(3..)) else { continue };
        if code != "!!" {
            e.dirty += 1;
            if code.contains(['R', 'C']) {
                parts.next(); // the old name
            }
            continue;
        }
        let p = e.path.join(rel.trim_end_matches('/'));
        if rebuildable(&p) {
            e.builds.push(p);
        } else if !disposable(&p) {
            e.extra.push(rel.to_string());
        }
    }
    if e.kind == "worktree" {
        e.merged = merged(e).await;
    }
}

/// Is everything committed here in the default branch on the remote (without a remote: in the main checkout)?
async fn merged(e: &Entry) -> bool {
    let mut base = "HEAD".to_string();
    let mut at = &e.repo;
    let head = match git(&e.path, &["rev-parse", "HEAD"]).await {
        Ok(h) => h.trim().to_string(),
        Err(_) => return false,
    };
    if git(&e.path, &["remote", "get-url", "origin"]).await.is_ok() {
        at = &e.path;
        base.clear();
        if let Ok(r) = git(&e.path, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]).await {
            base = r.trim().to_string();
        }
        for b in ["refs/remotes/origin/main", "refs/remotes/origin/master"] {
            if base.is_empty() && git(&e.path, &["rev-parse", "--verify", "--quiet", b]).await.is_ok() {
                base = b.to_string();
            }
        }
        if base.is_empty() {
            return false;
        }
    }
    git(at, &["merge-base", "--is-ancestor", &head, &base]).await.is_ok()
}

/// Everything on this machine, without sizes.
async fn scan(st: &State, fetch: bool) -> Vec<Entry> {
    let projects: Vec<(String, PathBuf)> = {
        let g = st.projects.lock().unwrap();
        let mut v: Vec<_> = g.iter().filter(|(_, p)| p.path.exists()).map(|(s, p)| (s.clone(), p.path.canonicalize().unwrap_or(p.path.clone()))).collect();
        v.sort();
        v
    };
    let mut seen: HashSet<PathBuf> = projects.iter().map(|(_, p)| p.clone()).collect();
    let worktrees = st.cfg.worktrees.canonicalize().unwrap_or(st.cfg.worktrees.clone());
    let mut out = Vec::new();
    for (slug, main) in &projects {
        let list = git(main, &["worktree", "list", "--porcelain"]).await.unwrap_or_default();
        let mut trees = Vec::new();
        // The first one is the main checkout.
        for block in list.split("\n\n").skip(1) {
            let field = |k: &str| block.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
            let Some(path) = field("worktree ").map(PathBuf::from).and_then(|p| p.canonicalize().ok()) else { continue };
            if !seen.insert(path.clone()) {
                continue;
            }
            let ours = path.parent() == Some(worktrees.join(slug).as_path());
            trees.push(Entry {
                kind: "worktree",
                project: slug.clone(),
                repo: main.clone(),
                task: worktree_task(&path.to_string_lossy()).filter(|_| ours),
                branch: field("branch refs/heads/").unwrap_or_default(),
                path,
                ..Default::default()
            });
        }
        if fetch && !trees.is_empty() {
            // Offline: the last known state of the remote is good enough (it can only be older).
            let _ = tokio::time::timeout(Duration::from_secs(40), git(main, &["fetch", "--quiet", "origin"])).await;
        }
        let mut own = Entry { kind: "main", project: slug.clone(), repo: main.clone(), path: main.clone(), ..Default::default() };
        inspect(&mut own).await;
        out.push(own);
        for mut t in trees {
            inspect(&mut t).await;
            out.push(t);
        }
    }
    // Cargo projects next to the registered ones: only their build folder is of interest.
    let parents: HashSet<PathBuf> = projects.iter().filter_map(|(_, p)| p.parent().map(Path::to_path_buf)).collect();
    for parent in parents {
        for d in std::fs::read_dir(&parent).into_iter().flatten().flatten() {
            let p = d.path();
            if !d.file_type().is_ok_and(|t| t.is_dir()) || seen.contains(&p) || !rebuildable(&p.join("target")) {
                continue;
            }
            out.push(Entry { kind: "other", path: p.clone(), repo: p.clone(), builds: vec![p.join("target")], ..Default::default() });
        }
    }
    out
}

/// What uses the folder right now: an agent session or a running program. None = free.
fn in_use(st: &State, e: &Entry) -> Option<String> {
    let inside = |p: &Path| p.canonicalize().unwrap_or(p.to_path_buf()).starts_with(&e.path);
    if st.sessions.lock().unwrap().values().any(|s| inside(&s.cwd)) || st.starting.lock().unwrap().values().any(|p| inside(p)) {
        return Some("agent".into());
    }
    for proc in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let dir = proc.path();
        // Programs of other users cannot be read; they have no business here.
        let Ok(exe) = std::fs::read_link(dir.join("exe")) else { continue };
        let cwd = std::fs::read_link(dir.join("cwd")).unwrap_or_default();
        let name = std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim().to_string();
        let builds = matches!(name.as_str(), "cargo" | "rustc" | "node" | "npm" | "trunk" | "bacon");
        // In a main checkout a shell or an editor does not matter, only what is built or run there.
        if exe.starts_with(&e.path) || (cwd.starts_with(&e.path) && (e.kind == "worktree" || builds)) {
            return Some(name);
        }
    }
    None
}

async fn du(p: &Path) -> i64 {
    let out = Command::new("du").args(["-sB1", "--"]).arg(p).stderr(std::process::Stdio::null()).output().await;
    out.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next().and_then(|n| n.parse().ok())).unwrap_or(0)
}

async fn builds_size(e: &Entry) -> i64 {
    let mut n = 0;
    for b in &e.builds {
        n += du(b).await;
    }
    n
}

/// Last time something was built, committed or edited there (unix seconds).
async fn active(e: &Entry) -> i64 {
    let mut paths = vec![e.path.clone()];
    if let Ok(g) = git(&e.path, &["rev-parse", "--absolute-git-dir"]).await {
        paths.push(Path::new(g.trim()).join("logs/HEAD"));
    }
    for b in &e.builds {
        for d in std::fs::read_dir(b).into_iter().flatten().flatten() {
            paths.push(d.path());
            if d.file_type().is_ok_and(|t| t.is_dir()) {
                paths.extend(std::fs::read_dir(d.path()).into_iter().flatten().flatten().map(|x| x.path()));
            }
        }
    }
    if let Ok(changed) = git(&e.path, &["ls-files", "-z", "-mo", "--exclude-standard"]).await {
        paths.extend(changed.split('\0').filter(|s| !s.is_empty()).map(|f| e.path.join(f)));
    }
    paths.iter().filter_map(|p| p.symlink_metadata().ok()).map(|m| m.mtime()).max().unwrap_or(0)
}

pub async fn list(st: &Arc<State>, p: &Value) -> Result<Value> {
    let sizes = p["sizes"].as_bool().unwrap_or(false);
    let mut out = Vec::new();
    for e in scan(st, true).await {
        if e.kind != "worktree" && e.builds.is_empty() {
            continue;
        }
        let (size, build) = if sizes { (if e.kind == "worktree" { du(&e.path).await } else { 0 }, builds_size(&e).await) } else { (0, 0) };
        out.push(json!({
            "kind": e.kind, "project": e.project, "path": e.path, "task": e.task, "branch": e.branch, "dirty": e.dirty,
            "extra": e.extra.iter().take(20).collect::<Vec<_>>(), "extra_count": e.extra.len(), "merged": e.merged, "error": e.error,
            "builds": e.builds.iter().filter_map(|b| b.strip_prefix(&e.path).ok()).collect::<Vec<_>>(),
            "removable": e.kind == "worktree" && e.removable().is_ok(),
            "size": size, "build_size": build, "in_use": in_use(st, &e),
            "active": if e.kind == "worktree" { active(&e).await } else { 0 },
        }));
    }
    Ok(json!({"items": out}))
}

async fn find(st: &State, p: &Value) -> Result<Entry> {
    let path = PathBuf::from(p["path"].as_str().unwrap_or(""));
    let e = scan(st, false).await.into_iter().find(|e| e.path == path).ok_or_else(|| anyhow!("{} is not a worktree or project folder here", path.display()))?;
    if let Some(who) = in_use(st, &e) {
        bail!("{} is in use ({who})", e.path.display());
    }
    Ok(e)
}

async fn delete_builds(e: &Entry) -> Result<()> {
    for b in e.builds.clone() {
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&b).with_context(|| format!("deleting {}", b.display()))).await??;
    }
    Ok(())
}

/// Removes a worktree; its branch stays. `force` = the human has seen what is uncommitted or unmerged.
pub async fn remove(st: &Arc<State>, p: &Value) -> Result<Value> {
    let _guard = st.tree_lock.lock().await;
    let e = find(st, p).await?;
    if e.kind != "worktree" {
        bail!("{} is not a worktree", e.path.display());
    }
    let force = p["force"].as_bool().unwrap_or(false);
    if !force {
        e.removable()?;
    }
    if e.branch.is_empty() && !e.merged {
        bail!("its commits are on no branch and would be lost: create a branch there first");
    }
    let freed = du(&e.path).await;
    delete_builds(&e).await?;
    let path = e.path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    git(&e.repo, &args).await?;
    Ok(json!({"freed": freed}))
}

/// Deletes only the build folders. `idle_secs` = not if something happened there more recently.
pub async fn clean(st: &Arc<State>, p: &Value) -> Result<Value> {
    let _guard = st.tree_lock.lock().await;
    let e = find(st, p).await?;
    if let Some(idle) = p["idle_secs"].as_i64() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
        if now - active(&e).await < idle {
            bail!("used recently");
        }
    }
    let freed = builds_size(&e).await;
    delete_builds(&e).await?;
    Ok(json!({"freed": freed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, cmd: &str) {
        let ok = std::process::Command::new("bash").args(["-ec", cmd]).current_dir(dir).output().unwrap();
        assert!(ok.status.success(), "{cmd}: {}", String::from_utf8_lossy(&ok.stderr));
    }

    #[tokio::test]
    async fn only_merged_clean_worktrees_are_removable() {
        let tmp = std::env::temp_dir().join(format!("harnessr-wt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = tmp.canonicalize().unwrap();
        sh(&tmp, "git init -q -b main --bare origin.git; git clone -q origin.git repo 2>/dev/null; cd repo; git checkout -q -b main 2>/dev/null || true
            git config user.email t@example.com; git config user.name t
            printf 'target\\n.env\\n.claude\\nlink\\n' > .gitignore; git add .; git commit -qm one; git push -q origin main; git worktree add -q -b task/1 ../task-1
            cd ../task-1; mkdir -p target/debug .claude; echo x > target/CACHEDIR.TAG; echo '{}' > .claude/settings.local.json; ln -s /etc link");
        let look = || async {
            let mut e = Entry { kind: "worktree", path: tmp.join("task-1"), repo: tmp.join("repo"), branch: "task/1".into(), ..Default::default() };
            inspect(&mut e).await;
            e
        };
        let e = look().await;
        assert!(e.removable().is_ok(), "{:?}", e.removable());
        assert_eq!(e.builds, vec![tmp.join("task-1/target")]);

        sh(&tmp, "echo KEY=1 > task-1/.env");
        assert_eq!(look().await.extra, vec![".env"]);
        sh(&tmp, "rm task-1/.env; echo a > task-1/a");
        assert_eq!(look().await.dirty, 1);
        sh(&tmp, "cd task-1; git add a; git commit -qm two");
        assert!(look().await.removable().unwrap_err().to_string().contains("not merged"));
        // Pushed as a task branch only: still not merged. In main on the remote: done.
        sh(&tmp, "cd task-1; git push -q origin task/1");
        assert!(!look().await.merged);
        sh(&tmp, "cd task-1; git push -q origin HEAD:main");
        assert!(look().await.removable().is_ok());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
