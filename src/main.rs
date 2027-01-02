mod accounts;
mod acp;
mod config;
mod hub;
mod i18n;
mod images;
mod mcp;
mod model;
mod notify;
mod selfupdate;
mod store;
mod web;
mod worker;

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::config::Config;
use crate::store::{NewTask, Store, HUMAN};

#[derive(Parser)]
#[command(name = "harnessr", version, about = "Shared task board + memory for AI coding agents across machines")]
struct Cli {
    /// Config file (default /etc/harnessr/config.toml)
    #[arg(long, global = true, env = "HARNESSR_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the web UI / HTTP API (behind nginx).
    Serve,
    /// MCP server on stdio. Agents run it over SSH.
    Mcp {
        /// Name of the machine/agent (shown on the board).
        #[arg(long, env = "HARNESS_AGENT")]
        agent: Option<String>,
    },
    /// Attach files to a task.
    ///
    /// Without FILES: reads one file from stdin (server side, used over SSH):
    ///   ssh server harnessr upload --task 12 --name shot.png < shot.png
    /// With FILES and --remote: client side, streams each file over SSH:
    ///   harnessr upload --remote "ssh server harnessr" --task 12 a.png b.png
    Upload {
        #[arg(long)]
        task: i64,
        /// File name when reading stdin.
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "")]
        caption: String,
        #[arg(long, env = "HARNESS_AGENT")]
        agent: Option<String>,
        /// Remote harnessr command for client mode, e.g. "ssh server harnessr".
        #[arg(long, env = "HARNESS_REMOTE")]
        remote: Option<String>,
        files: Vec<PathBuf>,
    },
    /// Set the web UI password (reads it from the terminal or stdin).
    SetPassword,
    /// Manage API tokens for the HTTP upload API.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Projects from the command line.
    Project {
        #[command(subcommand)]
        cmd: ProjectCmd,
    },
    /// Tasks from the command line (JSON output, used by the worker).
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// Write `.harnessr` (project slug) and a harnessr section in CLAUDE.md into the current directory.
    Link {
        slug: String,
        /// Only write `.harnessr`, leave CLAUDE.md alone.
        #[arg(long)]
        no_claude_md: bool,
    },
    /// Register the current folder: create the harnessr project if needed, write .harnessr + CLAUDE.md,
    /// add the folder to this machine's worker and install the slash commands. Safe to run again.
    #[command(visible_alias = "join")]
    Init {
        /// Project slug (default: from .harnessr, else the git remote / folder name)
        slug: Option<String>,
        /// Display name for a new project (default: folder name)
        #[arg(long)]
        name: Option<String>,
        /// How to reach the server (default: `remote` from worker.toml, else "ssh server harnessr")
        #[arg(long)]
        remote: Option<String>,
        /// Do not touch CLAUDE.md
        #[arg(long)]
        no_claude_md: bool,
    },
    /// Install /hssr-join, /hssr-next, /hssr-task, /hssr-done, /hssr-board, /hssr-handoff, /hssr-note as Claude Code commands (~/.claude/commands).
    Commands {
        /// Target directory (default ~/.claude/commands)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Daemon on a machine with checkouts: runs Claude Code sessions (ACP), serves files and git for the web UI.
    Worker(worker::WorkerArgs),
    /// (server side) Pipe stdin/stdout to the worker socket; workers run it over SSH.
    WorkerLink,
    /// The server's binary on stdout (workers update themselves with it).
    #[command(hide = true)]
    WorkerBinary,
    /// Claude Code hook for agent sessions a worker runs: hands over messages waiting for the agent.
    #[command(hide = true)]
    InboxHook {
        #[arg(long)]
        socket: std::path::PathBuf,
        #[arg(long)]
        session: String,
    },
    /// (server side) Raw byte tunnel for a stream the server asked a worker to open (e.g. remote desktop).
    #[command(hide = true)]
    Stream { id: String },
    /// Turn off two-factor authentication (e.g. lost phone); set it up again in the web settings.
    TotpReset,
    /// (server side) Connect stdin/stdout to a worker's remote desktop (used by `harnessr rdp`).
    #[command(hide = true)]
    RdpConnect { worker: String },
    /// Remote desktop of another PC for a local RDP client: listens on 127.0.0.1:<port> and tunnels through the server.
    Rdp {
        /// Worker name (see the web overview), e.g. "mirocube"
        worker: String,
        #[arg(long, default_value_t = 13390)]
        port: u16,
    },
}

#[derive(Subcommand)]
enum TokenCmd {
    Create { name: String },
    List,
    Revoke { id: i64 },
}

#[derive(Subcommand)]
enum ProjectCmd {
    List,
    Create {
        slug: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long, default_value = "")]
        repo: String,
    },
    /// Find the project by slug or repo URL, create it if missing; prints JSON (used by `harnessr init`).
    Ensure {
        slug: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value = "")]
        repo: String,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    List {
        #[arg(long)]
        project: String,
        #[arg(long)]
        status: Vec<String>,
    },
    Show { id: i64 },
    Create {
        #[arg(long)]
        project: String,
        title: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        priority: Option<i64>,
        #[arg(long = "criterion")]
        criteria: Vec<String>,
        #[arg(long)]
        auto: bool,
    },
    /// Claim the next ready task; prints the task JSON or `null`.
    ClaimNext {
        #[arg(long)]
        project: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        auto_only: bool,
    },
    Release {
        id: i64,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        reason: String,
    },
    /// Add token usage / cost to a task.
    Usage {
        id: i64,
        #[arg(long)]
        agent: String,
        #[arg(long, default_value_t = 0)]
        input: i64,
        #[arg(long, default_value_t = 0)]
        output: i64,
        #[arg(long, default_value_t = 0.0)]
        cost: f64,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();

    // Client-side commands that do not touch the database.
    match &cli.cmd {
        Cmd::Upload { remote: Some(remote), files, task, caption, agent, .. } if !files.is_empty() => {
            return upload_remote(remote, *task, caption, agent.as_deref(), files);
        }
        Cmd::Link { slug, no_claude_md } => {
            std::fs::write(".harnessr", format!("{slug}\n"))?;
            println!("Wrote .harnessr → {slug}");
            if !no_claude_md {
                let changed = write_claude_md(std::path::Path::new("CLAUDE.md"), slug)?;
                println!("{} CLAUDE.md (harnessr section)", if changed { "Updated" } else { "Unchanged" });
            }
            return Ok(());
        }
        Cmd::InboxHook { socket, session } => {
            worker::inbox_hook(socket, session).await;
            return Ok(());
        }
        Cmd::Worker(args) => {
            // `--config` is the server's config; silently ignoring it once made a test worker join production.
            if std::env::args().any(|a| a == "--config" || a.starts_with("--config=")) {
                anyhow::bail!("`harnessr worker` takes its config with --worker-config (--config is the server's config)");
            }
            return worker::run(args.clone()).await;
        }
        Cmd::Rdp { worker, port } => return rdp_local(worker, *port).await,
        Cmd::Init { slug, name, remote, no_claude_md } => {
            return init_project(slug.clone(), name.clone(), remote.clone(), *no_claude_md);
        }
        Cmd::Commands { dir } => {
            let dir = dir.clone().unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude/commands")
            });
            install_commands(&dir)?;
            return Ok(());
        }
        _ => {}
    }

    let cfg = Config::load(cli.config)?;
    let store = Store::open(cfg).await?;

    match cli.cmd {
        Cmd::Serve => web::serve(store).await?,
        Cmd::WorkerBinary => selfupdate::send_binary()?,
        Cmd::WorkerLink => {
            // Exit right away: a blocking stdin read would keep the runtime alive after the server hung up.
            let r = hub::link(&hub::Hub::socket_path(&store)).await;
            if let Err(e) = &r {
                eprintln!("{e:#}");
            }
            std::process::exit(if r.is_ok() { 0 } else { 1 });
        }
        Cmd::TotpReset => {
            store.totp_disable().await?;
            if store.mfa_required().await? {
                println!("The owner's second factor is removed. Two-factor is required for everyone: the next login sets up a new authenticator.");
            } else {
                println!("Two-factor authentication is off. Remote desktops stay locked until it is set up again in Settings.");
            }
        }
        Cmd::RdpConnect { worker } => {
            let r = hub::rdp_connect(&hub::Hub::socket_path(&store), &worker).await;
            if let Err(e) = &r {
                eprintln!("{e:#}");
            }
            std::process::exit(if r.is_ok() { 0 } else { 1 });
        }
        Cmd::Stream { id } => {
            let r = hub::stream_link(&hub::Hub::socket_path(&store), &id).await;
            if let Err(e) = &r {
                eprintln!("{e:#}");
            }
            std::process::exit(if r.is_ok() { 0 } else { 1 });
        }
        Cmd::Mcp { agent } => mcp::run(store, agent_name(agent)).await?,
        Cmd::Upload { task, name, caption, agent, files, .. } => {
            let agent = agent_name(agent);
            let mut items: Vec<(String, Vec<u8>)> = Vec::new();
            if files.is_empty() {
                let Some(name) = name else { bail!("--name is required when reading stdin") };
                let mut buf = Vec::new();
                std::io::stdin().read_to_end(&mut buf)?;
                if buf.is_empty() {
                    bail!("stdin is empty");
                }
                items.push((name, buf));
            } else {
                for f in &files {
                    items.push((f.file_name().unwrap_or_default().to_string_lossy().into_owned(), std::fs::read(f).with_context(|| format!("reading {}", f.display()))?));
                }
            }
            let t = store.task(task).await?;
            let names: Vec<&str> = items.iter().map(|(n, _)| n.as_str()).collect();
            let body = if caption.is_empty() { format!("Uploaded {}", names.join(", ")) } else { caption.clone() };
            let ev = store.event(Some(t.project_id), Some(task), "comment", &agent, &body, json!({})).await?;
            for (n, data) in &items {
                let a = store.save_attachment(task, Some(ev), n, data, &caption, &agent).await?;
                println!("attachment #{} {} ({} bytes) → {}/t/{}", a.id, a.filename, a.size, store.cfg.base_url, task);
            }
        }
        Cmd::SetPassword => {
            let pw = read_password()?;
            store.set_password(&pw).await?;
            println!("Password set.");
        }
        Cmd::Token { cmd } => match cmd {
            TokenCmd::Create { name } => println!("{}", store.create_api_token(&name).await?),
            TokenCmd::List => {
                for (id, name, at) in store.api_tokens().await? {
                    println!("{id}\t{name}\t{at}");
                }
            }
            TokenCmd::Revoke { id } => store.revoke_api_token(id).await?,
        },
        Cmd::Project { cmd } => match cmd {
            ProjectCmd::List => {
                for p in store.projects(true).await? {
                    println!("{}\t{}\t{}/{} done", p.slug, p.name, p.done, p.total);
                }
            }
            ProjectCmd::Create { slug, name, description, repo } => {
                let p = store.create_project(&slug, &name, &description, &repo, HUMAN).await?;
                println!("created {}", p.slug);
            }
            ProjectCmd::Ensure { slug, name, repo } => {
                let out = if let Ok(p) = store.project(&slug).await {
                    serde_json::json!({"slug": p.slug, "name": p.name, "repo_url": p.repo_url, "created": false})
                } else {
                    let mut found = None;
                    if !repo.is_empty() {
                        for s in store.projects(true).await? {
                            let p = store.project(&s.slug).await?;
                            if !p.repo_url.is_empty() && same_repo(&p.repo_url, &repo) {
                                found = Some(p);
                                break;
                            }
                        }
                    }
                    match found {
                        Some(p) => serde_json::json!({"slug": p.slug, "name": p.name, "repo_url": p.repo_url, "created": false, "matched_repo": true}),
                        None => {
                            let p = store.create_project(&slug, &name, "", &repo, HUMAN).await?;
                            serde_json::json!({"slug": p.slug, "name": p.name, "repo_url": p.repo_url, "created": true})
                        }
                    }
                };
                println!("{out}");
            }
        },
        Cmd::Task { cmd } => match cmd {
            TaskCmd::List { project, status } => {
                let p = store.project(&project).await?;
                println!("{}", serde_json::to_string_pretty(&store.tasks(Some(p.id), &status).await?)?);
            }
            TaskCmd::Show { id } => println!("{}", serde_json::to_string_pretty(&store.task_detail(id).await?)?),
            TaskCmd::Create { project, title, description, priority, criteria, auto } => {
                let p = store.project(&project).await?;
                let t = store
                    .create_task(&p, NewTask { title, description, priority, criteria, auto: Some(auto), ..Default::default() }, HUMAN)
                    .await?;
                println!("{}", t.id);
            }
            TaskCmd::ClaimNext { project, agent, auto_only } => {
                let p = store.project(&project).await?;
                let t = store.claim_next(&p, &agent, auto_only).await?;
                println!("{}", serde_json::to_string(&t)?);
            }
            TaskCmd::Release { id, agent, reason } => {
                store.release(id, &agent, &reason).await?;
            }
            TaskCmd::Usage { id, agent, input, output, cost } => store.add_usage(id, &agent, input, output, cost).await?,
        },
        Cmd::Link { .. } | Cmd::Worker(_) | Cmd::Commands { .. } | Cmd::Init { .. } | Cmd::Rdp { .. } | Cmd::InboxHook { .. } => unreachable!(),
    }
    Ok(())
}

/// "git@github.com:a/b.git", "https://github.com/a/b" → "github.com/a/b"
pub(crate) fn repo_key(url: &str) -> String {
    let mut u = url.trim().trim_end_matches('/').trim_end_matches(".git").to_lowercase();
    for p in ["https://", "http://", "ssh://", "git://"] {
        if let Some(r) = u.strip_prefix(p) {
            u = r.to_string();
        }
    }
    if let Some((user_host, path)) = u.split_once(':') {
        if !user_host.contains('/') && !path.starts_with("//") {
            u = format!("{user_host}/{path}");
        }
    }
    match u.split_once('@') {
        Some((_, r)) if !r.is_empty() => r.to_string(),
        _ => u,
    }
}

fn same_repo(a: &str, b: &str) -> bool {
    repo_key(a) == repo_key(b)
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = match c {
            'á' | 'ä' => 'a', 'č' => 'c', 'ď' => 'd', 'é' | 'ě' => 'e', 'í' => 'i', 'ĺ' | 'ľ' => 'l', 'ň' => 'n',
            'ó' | 'ô' => 'o', 'ŕ' | 'ř' => 'r', 'š' => 's', 'ť' => 't', 'ú' | 'ů' => 'u', 'ý' => 'y', 'ž' => 'z',
            c => c,
        };
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn git_out(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn init_project(slug: Option<String>, name: Option<String>, remote: Option<String>, no_claude_md: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = git_out(&cwd, &["rev-parse", "--show-toplevel"]).map(std::path::PathBuf::from).unwrap_or(cwd);
    let root = root.canonicalize().unwrap_or(root);
    let folder = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "project".into());
    let repo_url = git_out(&root, &["remote", "get-url", "origin"]).unwrap_or_default();
    let existing = std::fs::read_to_string(root.join(".harnessr")).ok().and_then(|s| s.lines().next().map(|l| l.trim().to_string())).filter(|s| !s.is_empty());
    let guessed = slug.clone().or(existing.clone()).unwrap_or_else(|| {
        let from_remote = repo_key(&repo_url).rsplit('/').next().unwrap_or("").to_string();
        slugify(if from_remote.is_empty() { &folder } else { &from_remote })
    });
    if guessed.is_empty() {
        bail!("cannot derive a project slug; pass one: harnessr init <slug>");
    }
    let name_given = name.is_some();
    let name = name.unwrap_or_else(|| folder.clone());
    let remote = remote.unwrap_or_else(worker::remote_from_config);

    // 1. server: find or create
    let mut parts = remote.split_whitespace();
    let prog = parts.next().ok_or_else(|| anyhow!("empty remote"))?;
    let base: Vec<String> = parts.map(String::from).collect();
    let is_ssh = std::path::Path::new(prog).file_name().is_some_and(|n| n == "ssh");
    let mut args = base.clone();
    let tail = ["project", "ensure", &guessed, "--name", &name, "--repo", &repo_url];
    // over ssh the arguments go through the remote shell: quote them
    args.extend(tail.iter().map(|a| if is_ssh { shell_quote(a) } else { a.to_string() }));
    let mut cmd = std::process::Command::new(prog);
    if is_ssh {
        cmd.args(["-o", "BatchMode=yes"]);
    }
    let out = cmd.args(&args).output().with_context(|| format!("cannot run `{remote}`"))?;
    if !out.status.success() {
        bail!("server: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let p: serde_json::Value = serde_json::from_slice(&out.stdout).with_context(|| format!("unexpected answer from server: {}", String::from_utf8_lossy(&out.stdout)))?;
    let slug = p["slug"].as_str().unwrap_or(&guessed).to_string();
    if p["created"] == true {
        println!("✓ project '{slug}' created on the server");
    } else if p["matched_repo"] == true {
        println!("✓ found project '{slug}' by its repo URL");
    } else {
        println!("✓ project '{slug}' exists on the server — joined");
    }
    if name_given && p["created"] != true && p["name"].as_str() != Some(name.as_str()) {
        println!("  (--name is used only for a new project; it is called \"{}\" — rename it on the web)", p["name"].as_str().unwrap_or(""));
    }

    // 2. files in the repo
    let had = existing.as_deref() == Some(slug.as_str());
    if !had {
        std::fs::write(root.join(".harnessr"), format!("{slug}\n"))?;
    }
    println!("✓ .harnessr{}", if had { " (unchanged)" } else { " written" });
    if !no_claude_md {
        let changed = write_claude_md(&root.join("CLAUDE.md"), &slug)?;
        println!("✓ CLAUDE.md harnessr section{}", if changed { " written" } else { " (unchanged)" });
    }

    // 3. this machine's worker
    let added = worker::register_project(&slug, &root)?;
    println!("✓ worker: {slug} = {}{}", root.display(), if added { "" } else { " (already registered)" });
    let active = std::process::Command::new("systemctl").args(["--user", "is-active", "--quiet", "harnessr-worker"]).status().is_ok_and(|s| s.success());
    if active {
        println!("  the running worker picks it up in a few seconds (web: ▶ Start agent, 📁 Files)");
    } else {
        println!("  worker is not running here — to use the project from the web: systemctl --user enable --now harnessr-worker");
    }

    // 4. slash commands
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if !home.join(".claude/commands/hssr-join.md").exists() {
        install_commands(&home.join(".claude/commands"))?;
    }
    println!("✓ /hssr-join /hssr-next /hssr-task /hssr-done /hssr-board /hssr-handoff /hssr-note available in Claude Code and Zed");

    // 5. Zed MCP configured?
    let zed = std::fs::read_to_string(home.join(".config/zed/settings.json")).unwrap_or_default();
    let compact: String = zed.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.contains("\"harnessr\",\"mcp\"") {
        println!(
            "! Zed has no harnessr MCP server yet — add to ~/.config/zed/settings.json:\n  \"context_servers\": {{ \"harnessr\": {{ \"command\": \"ssh\", \"args\": [\"server\", \"harnessr\", \"mcp\", \"--agent\", \"{}\"] }} }}",
            hostname()
        );
    }
    if !had || !no_claude_md {
        if let Some(st) = git_out(&root, &["status", "--porcelain", "--", ".harnessr", "CLAUDE.md"]) {
            println!("\nCommit so other machines know the project too:\n  git add .harnessr CLAUDE.md && git commit -m \"Link harnessr project\"\n({})", st.replace('\n', ", "));
        }
    }
    Ok(())
}

/// Marker that identifies command files written by harnessr (others are never overwritten).
const CMD_MARKER: &str = "<!-- harnessr-command -->";
/// Marker of command files written before the rename to harnessr.
const LEGACY_CMD_MARKER: &str = "<!-- harness-command -->";
const CMD_PROJECT: &str = "The harnessr project slug is in `.harnessr` at the repo root (if missing, find it with list_projects by the repo name).";

const COMMANDS: &[(&str, &str, &str, &str)] = &[
    ("hssr-join", "harnessr: pripoj tento priečinok k projektu (alebo ho založ)", "[slug] [--name \\\"Meno\\\"]",
     "Run `harnessr init $ARGUMENTS` in the repository root with the Bash tool (it is installed in ~/.local/bin). It joins this folder to the harnessr project — creating the project on the server if it does not exist — writes `.harnessr` and the CLAUDE.md section, and registers the folder with this machine's worker. Show me its output. If it reports new or changed `.harnessr` / `CLAUDE.md`, ask me whether to commit them. Then call get_context for the project and give me a two-line summary."),
    ("hssr-next", "harnessr: zober ďalší task z poradia a pracuj na ňom", "",
     "If you have not done so in this session, call get_context first. Then claim_next (top of the To do column), read the task with get_task and look at its image attachments with view_attachment. Work on it following the harnessr workflow: post_progress at meaningful steps, check acceptance criteria, link_commit, screenshots uploaded for UI work, and finish_task at the end. If nothing is available, tell me what is in review or blocked.\n\nExtra instructions from me (may be empty): $ARGUMENTS"),
    ("hssr-task", "harnessr: pracuj na konkrétnom tasku (/hssr-task 12)", "<číslo tasku> [poznámka]",
     "Arguments: $ARGUMENTS\nThe first argument is the task number (ignore a leading #); the rest are extra instructions. Call get_context if you have not yet, then claim_task, read it with get_task, view its image attachments, and work on it following the harnessr workflow until finish_task."),
    ("hssr-done", "harnessr: dokonči aktuálny task (súhrn, screenshoty, finish)", "[poznámka]",
     "Finish the harnessr task you are working on: make sure the acceptance criteria are checked (or explain why not), link_commit any commits, for UI/graphics work take and upload screenshots of the result, then finish_task with a summary of what changed and how to verify it.\n\nExtra notes from me (may be empty): $ARGUMENTS"),
    ("hssr-board", "harnessr: stav projektu (rozrobené, review, otázky)", "",
     "Call get_context and give me a short summary in my language: what is in progress (and on which machine), what waits for my review, what is blocked, open questions for me, the next tasks in the To do order, and the last handoff. Do not change anything."),
    ("hssr-handoff", "harnessr: končím na tomto PC – zapíš stav a odovzdaj", "[poznámka]",
     "I am leaving this machine. For every harnessr task you claimed: post_progress with the current state, link_commit for commits you made, and release_task if it is not finished. Then write_handoff (what was done, what is left, where to continue, uncommitted changes). Record lasting decisions with add_memory.\n\nExtra notes from me (may be empty): $ARGUMENTS"),
    ("hssr-autopilot", "harnessr: autopilot – agenti si sami berú tasky (on/off, počet)", "[on|off] [počet agentov]",
     "Arguments: $ARGUMENTS\nCall set_autopilot for the project: \"off\" turns it off; otherwise turn it on, with the number as max agents at once if given. With autopilot on, agents on online machines take To do tasks top first, without permission prompts, each on its own branch and worktree; finished work goes to review. Then call get_context and tell me in two or three lines what will run now (which tasks, which machines) and what is in review."),
    ("hssr-agents", "harnessr: ktorí agenti bežia a čo potrebuje mňa", "",
     "Call agents and updates for the project. Tell me briefly in my language: which agents run (machine, task, what they are doing right now), which finished or failed, and what needs me (questions, permissions, reviews). Give the web link of each session that needs me. Do not start or stop anything."),
    ("hssr-note", "harnessr: zapíš rozhodnutie / konvenciu do zdieľanej pamäte", "<text>",
     "Store this in the harnessr shared memory with add_memory. search_memory first; if it replaces an older entry use supersedes; choose a fitting kind (decision, convention, gotcha, ...). Text: $ARGUMENTS"),
];

fn install_commands(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    // Older versions used unprefixed names (/next, /join, ...): remove those, but only our own files.
    for old in ["join", "next", "task", "done", "board", "handoff", "note"] {
        let path = dir.join(format!("{old}.md"));
        if std::fs::read_to_string(&path).is_ok_and(|t| t.contains(CMD_MARKER) || t.contains(LEGACY_CMD_MARKER)) {
            std::fs::remove_file(&path)?;
            println!("removed old /{old}");
        }
    }
    for (name, desc, hint, body) in COMMANDS {
        let path = dir.join(format!("{name}.md"));
        if let Ok(old) = std::fs::read_to_string(&path) {
            if !old.contains(CMD_MARKER) && !old.contains(LEGACY_CMD_MARKER) {
                println!("skipped /{name}: {} exists and is not from harnessr", path.display());
                continue;
            }
        }
        let hint = if hint.is_empty() { String::new() } else { format!("argument-hint: \"{hint}\"\n") };
        let pre = if *name == "hssr-join" { String::new() } else { format!("{CMD_PROJECT}\n\n") };
        std::fs::write(&path, format!("---\ndescription: \"{desc}\"\n{hint}---\n{CMD_MARKER}\n{pre}{body}\n"))?;
        println!("/{name} → {}", path.display());
    }
    Ok(())
}

const CLAUDE_MD_START: &str = "<!-- harnessr:start -->";
const CLAUDE_MD_END: &str = "<!-- harnessr:end -->";

/// Inserts or replaces the marked harnessr section in CLAUDE.md. Returns whether the file changed.
fn write_claude_md(path: &std::path::Path, slug: &str) -> Result<bool> {
    let section = format!(
        r#"{CLAUDE_MD_START}
## harnessr (shared tasks and memory)

This repo is harnessr project `{slug}` (see `.harnessr`). Tasks, progress, decisions and memory live in the
`harnessr` MCP server and are shared by all machines and agents — use it, not local notes.

- Start of a session: `get_context("{slug}")`; follow its memory and the last handoff.
- "zober si ďalší task" → `claim_next`; "pracuj na #12" → `claim_task`. Work only on claimed tasks.
- While working: `post_progress`, check acceptance criteria, `link_commit`. UI/graphics work: upload screenshots
  (`ssh server harnessr upload --task <id> --name shot.png < shot.png`) before `finish_task`.
- Unsure about a product/design decision → `ask_question`, don't guess. Lasting decisions → `add_memory`.
- Leaving → `write_handoff`. Don't reorder the To do column unless asked.
- Human shortcuts: `/hssr-next`, `/hssr-task 12`, `/hssr-done`, `/hssr-board`, `/hssr-handoff`, `/hssr-note …`, `/hssr-join`.
{CLAUDE_MD_END}
"#
    );
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let new = match (old.find(CLAUDE_MD_START), old.find(CLAUDE_MD_END)) {
        (Some(a), Some(b)) if b > a => {
            let mut end = b + CLAUDE_MD_END.len();
            if old[end..].starts_with('\n') {
                end += 1;
            }
            format!("{}{}{}", &old[..a], section, &old[end..])
        }
        _ if old.trim().is_empty() => section,
        _ => format!("{}\n\n{}", old.trim_end(), section),
    };
    if new == old {
        return Ok(false);
    }
    std::fs::write(path, new)?;
    Ok(true)
}

/// Agent name: explicit flag/env, else the SSH client address, else hostname.
fn agent_name(explicit: Option<String>) -> String {
    if let Some(a) = explicit.filter(|a| !a.trim().is_empty()) {
        return a.trim().to_string();
    }
    if let Ok(c) = std::env::var("SSH_CLIENT") {
        if let Some(ip) = c.split_whitespace().next() {
            return ip.to_string();
        }
    }
    hostname()
}

pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "agent".into())
}

/// Single-quote a value for a POSIX shell (SSH passes the command line to the remote shell).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@,+".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Builds a command from a remote prefix like "ssh server harnessr" plus arguments.
/// Arguments after the ssh host are shell-quoted, because ssh joins them into a remote command line.
pub fn remote_command(remote: &str, args: &[String]) -> std::process::Command {
    let parts: Vec<&str> = remote.split_whitespace().collect();
    let mut cmd = std::process::Command::new(parts[0]);
    let is_ssh = std::path::Path::new(parts[0]).file_name().is_some_and(|n| n == "ssh");
    for p in &parts[1..] {
        cmd.arg(p);
    }
    for a in args {
        cmd.arg(if is_ssh { shell_quote(a) } else { a.clone() });
    }
    cmd
}

fn upload_remote(remote: &str, task: i64, caption: &str, agent: Option<&str>, files: &[PathBuf]) -> Result<()> {
    for f in files {
        let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut args = vec!["upload".into(), "--task".into(), task.to_string(), "--name".into(), name, "--caption".into(), caption.to_string()];
        let agent = agent.map(String::from).unwrap_or_else(hostname);
        args.extend(["--agent".into(), agent]);
        let file = std::fs::File::open(f).with_context(|| format!("opening {}", f.display()))?;
        let status = remote_command(remote, &args).stdin(file).status().context("running remote upload")?;
        if !status.success() {
            bail!("upload of {} failed ({status})", f.display());
        }
    }
    Ok(())
}

fn read_password() -> Result<String> {
    let tty = std::io::stdin().is_terminal();
    let read = |prompt: &str| -> Result<String> {
        if tty {
            eprint!("{prompt}");
            std::io::stderr().flush()?;
            let _ = std::process::Command::new("stty").arg("-echo").status();
        }
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        if tty {
            let _ = std::process::Command::new("stty").arg("echo").status();
            eprintln!();
        }
        Ok(s.trim_end_matches(['\n', '\r']).to_string())
    };
    let a = read("New password: ")?;
    if tty {
        let b = read("Repeat: ")?;
        if a != b {
            bail!("passwords do not match");
        }
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_urls_match_across_protocols() {
        assert_eq!(repo_key("git@github.com:Mirecta/Harness-Remote.git"), "github.com/mirecta/harness-remote");
        assert!(same_repo("git@github.com:mirecta/eshop.git", "https://github.com/mirecta/eshop"));
        assert!(same_repo("ssh://git@github.com/mirecta/eshop.git", "https://github.com/mirecta/eshop/"));
        assert!(!same_repo("git@github.com:mirecta/eshop.git", "git@github.com:mirecta/eshop2.git"));
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("Môj Projekt (3D)"), "moj-projekt-3d");
        assert_eq!(slugify("harness-remote"), "harness-remote");
    }

    #[test]
    fn claude_md_section_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("hcm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("CLAUDE.md");
        std::fs::write(&f, "# Mine\n\nkeep me\n").unwrap();
        assert!(write_claude_md(&f, "a").unwrap());
        assert!(!write_claude_md(&f, "a").unwrap());
        assert!(write_claude_md(&f, "b").unwrap());
        let s = std::fs::read_to_string(&f).unwrap();
        assert!(s.starts_with("# Mine\n\nkeep me\n") && s.matches(CLAUDE_MD_START).count() == 1 && s.contains("project `b`"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// `harnessr rdp <worker>`: local TCP port → `ssh server harnessr rdp-connect <worker>` per connection.
async fn rdp_local(worker: &str, port: u16) -> Result<()> {
    let remote = worker::remote_from_config();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
    println!("Remote desktop of '{worker}' on 127.0.0.1:{port} (through `{remote}`). Connect your RDP client there; Ctrl+C to stop.");
    loop {
        let (tcp, peer) = listener.accept().await?;
        let _ = tcp.set_nodelay(true);
        let parts: Vec<String> = remote.split_whitespace().map(String::from).collect();
        let worker = worker.to_string();
        tokio::spawn(async move {
            let Some((prog, args)) = parts.split_first() else { return };
            let mut cmd = tokio::process::Command::new(prog);
            if std::path::Path::new(prog).file_name().is_some_and(|n| n == "ssh") {
                cmd.args(["-o", "BatchMode=yes", "-o", "ServerAliveInterval=30"]);
            }
            let child = cmd
                .args(args)
                .args(["rdp-connect", &worker])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) => return eprintln!("{peer}: cannot start {prog}: {e}"),
            };
            eprintln!("{peer}: connected");
            let (mut to, mut from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
            let (mut tr, mut tw) = tcp.into_split();
            tokio::select! {
                _ = tokio::io::copy(&mut tr, &mut to) => {}
                _ = tokio::io::copy(&mut from, &mut tw) => {}
            }
            let _ = child.kill().await;
            eprintln!("{peer}: closed");
        });
    }
}
