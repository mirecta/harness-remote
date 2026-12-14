//! Autonomous worker: runs on a machine that has the repo checked out.
//! Loop: claim an `auto` task over SSH → git worktree → `claude -p` with the harness MCP → clean up.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::{hostname, remote_command};

#[derive(clap::Args, Clone, Debug)]
pub struct WorkerArgs {
    /// Project slug (default: first line of .harness in --repo).
    #[arg(long)]
    project: Option<String>,
    /// Git repository to work in.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// How to reach the harness binary.
    #[arg(long, env = "HARNESS_REMOTE", default_value = "ssh server harness")]
    remote: String,
    /// Agent name (default: <hostname>-worker).
    #[arg(long)]
    agent: Option<String>,
    /// Directory for git worktrees (default: <repo>/../<repo-name>-worktrees).
    #[arg(long)]
    worktrees: Option<PathBuf>,
    /// Branch new task branches start from.
    #[arg(long, default_value = "HEAD")]
    base: String,
    /// Process at most one task and exit.
    #[arg(long)]
    once: bool,
    /// Seconds between polls when there is nothing to do.
    #[arg(long, default_value_t = 120)]
    interval: u64,
    /// Claude Code binary.
    #[arg(long, default_value = "claude")]
    claude: String,
    /// Permission mode passed to claude (acceptEdits, bypassPermissions, …).
    /// With acceptEdits, allow the commands it needs in the repo's .claude/settings.json.
    #[arg(long, default_value = "acceptEdits")]
    permission_mode: String,
    /// Extra arguments for claude (repeatable).
    #[arg(long = "claude-arg")]
    claude_args: Vec<String>,
}

pub async fn run(args: WorkerArgs) -> Result<()> {
    let repo = std::fs::canonicalize(&args.repo).with_context(|| format!("repo {}", args.repo.display()))?;
    let project = match &args.project {
        Some(p) => p.clone(),
        None => std::fs::read_to_string(repo.join(".harness"))
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
            .filter(|s| !s.is_empty())
            .context("no --project given and no .harness file in the repo")?,
    };
    let agent = args.agent.clone().unwrap_or_else(|| format!("{}-worker", hostname()));
    let worktrees = args.worktrees.clone().unwrap_or_else(|| {
        let name = repo.file_name().unwrap_or_default().to_string_lossy().into_owned();
        repo.parent().unwrap_or(Path::new("/tmp")).join(format!("{name}-worktrees"))
    });
    eprintln!("worker {agent}: project {project}, repo {}, worktrees {}", repo.display(), worktrees.display());

    loop {
        let out = remote(&args.remote, &["task", "claim-next", "--project", &project, "--agent", &agent, "--auto-only"])?;
        let task: Value = serde_json::from_str(out.trim()).with_context(|| format!("unexpected claim output: {out}"))?;
        if task.is_null() {
            if args.once {
                eprintln!("nothing to do");
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(args.interval)).await;
            continue;
        }
        let id = task["id"].as_i64().context("task without id")?;
        let title = task["title"].as_str().unwrap_or("").to_string();
        eprintln!("→ claimed #{id} {title}");

        if let Err(e) = work_on(&args, &repo, &worktrees, &project, &agent, id, &title) {
            eprintln!("task #{id} failed: {e:#}");
            let _ = remote(&args.remote, &["task", "release", &id.to_string(), "--agent", &agent, "--reason", &format!("worker error: {e:#}")]);
        }
        if args.once {
            return Ok(());
        }
    }
}

fn work_on(args: &WorkerArgs, repo: &Path, worktrees: &Path, project: &str, agent: &str, id: i64, title: &str) -> Result<()> {
    let branch = crate::mcp::branch_name(id, title);
    let dir = worktrees.join(format!("task-{id}"));
    std::fs::create_dir_all(worktrees)?;
    if !dir.exists() {
        let exists = Command::new("git").arg("-C").arg(repo).args(["rev-parse", "--verify", "--quiet", &branch]).output()?.status.success();
        let mut git = Command::new("git");
        git.arg("-C").arg(repo).args(["worktree", "add"]);
        if exists {
            git.arg(&dir).arg(&branch);
        } else {
            git.arg("-b").arg(&branch).arg(&dir).arg(&args.base);
        }
        let st = git.status()?;
        if !st.success() {
            bail!("git worktree add failed");
        }
    }

    let parts: Vec<&str> = args.remote.split_whitespace().collect();
    let mut mcp_args: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();
    mcp_args.extend(["mcp".into(), "--agent".into(), agent.into()]);
    let mcp_config = json!({"mcpServers": {"harness": {"command": parts[0], "args": mcp_args}}}).to_string();

    let prompt = format!(
        "You are an autonomous worker agent ({agent}) working without a human present.\n\
         Project: {project}. Your task is #{id} \"{title}\"; it is already claimed for you and you are in a git worktree on branch {branch}.\n\
         1. Call get_context(project=\"{project}\") and get_task(task_id={id}); view every image attachment.\n\
         2. Implement the task. Follow the project memory (decisions, conventions, gotchas). Post progress, check criteria, commit on this branch and link_commit.\n\
         3. For UI work take screenshots and upload them: {remote} upload --task {id} --name shot.png --caption \"...\" < shot.png\n\
         4. If you need a human decision: ask_question, then write_handoff and stop (do not wait).\n\
         5. When done: finish_task with a summary and how to verify, then write_handoff.\n\
         Record new lasting decisions/gotchas with add_memory.",
        remote = args.remote
    );

    let mut cmd = Command::new(&args.claude);
    cmd.current_dir(&dir)
        .args(["-p", &prompt, "--output-format", "json", "--permission-mode", &args.permission_mode, "--mcp-config", &mcp_config])
        .args(&args.claude_args);
    eprintln!("  running {} in {}", args.claude, dir.display());
    let out = cmd.output().context("starting claude")?;
    if !out.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    }

    // Record usage reported by claude's JSON result.
    if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
        let u = &v["usage"];
        let input = u["input_tokens"].as_i64().unwrap_or(0) + u["cache_read_input_tokens"].as_i64().unwrap_or(0) + u["cache_creation_input_tokens"].as_i64().unwrap_or(0);
        let output = u["output_tokens"].as_i64().unwrap_or(0);
        let cost = v["total_cost_usd"].as_f64().unwrap_or(0.0);
        let _ = remote(
            &args.remote,
            &["task", "usage", &id.to_string(), "--agent", agent, "--input", &input.to_string(), "--output", &output.to_string(), "--cost", &cost.to_string()],
        );
        if let Some(r) = v["result"].as_str() {
            eprintln!("  claude: {}", r.chars().take(400).collect::<String>());
        }
    }

    // If the session ended while still holding the task, give it back.
    let detail: Value = serde_json::from_str(&remote(&args.remote, &["task", "show", &id.to_string()])?)?;
    let t = &detail["task"];
    if t["status"] == "in_progress" && t["assignee"] == agent {
        remote(&args.remote, &["task", "release", &id.to_string(), "--agent", agent, "--reason", "worker session ended without finishing"])?;
        eprintln!("  #{id} released (not finished)");
    } else {
        eprintln!("  #{id} → {}", t["status"].as_str().unwrap_or("?"));
    }
    Ok(())
}

fn remote(remote: &str, args: &[&str]) -> Result<String> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = remote_command(remote, &args).output().with_context(|| format!("running {remote}"))?;
    if !out.status.success() {
        bail!("{remote} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
