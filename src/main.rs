mod config;
mod i18n;
mod images;
mod mcp;
mod model;
mod notify;
mod store;
mod web;
mod worker;

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::config::Config;
use crate::store::{NewTask, Store, HUMAN};

#[derive(Parser)]
#[command(name = "harness", version, about = "Shared task board + memory for AI coding agents across machines")]
struct Cli {
    /// Config file (default /etc/harness/config.toml)
    #[arg(long, global = true, env = "HARNESS_CONFIG")]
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
    ///   ssh server harness upload --task 12 --name shot.png < shot.png
    /// With FILES and --remote: client side, streams each file over SSH:
    ///   harness upload --remote "ssh server harness" --task 12 a.png b.png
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
        /// Remote harness command for client mode, e.g. "ssh server harness".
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
    /// Write `.harness` (project slug) into the current directory.
    Link { slug: String },
    /// Autonomous worker: claims `auto` tasks and runs `claude -p` on them in git worktrees.
    Worker(worker::WorkerArgs),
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
        Cmd::Link { slug } => {
            std::fs::write(".harness", format!("{slug}\n"))?;
            println!("Wrote .harness → {slug}");
            return Ok(());
        }
        Cmd::Worker(args) => return worker::run(args.clone()).await,
        _ => {}
    }

    let cfg = Config::load(cli.config)?;
    let store = Store::open(cfg).await?;

    match cli.cmd {
        Cmd::Serve => web::serve(store).await?,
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
        Cmd::Link { .. } | Cmd::Worker(_) => unreachable!(),
    }
    Ok(())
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

/// Builds a command from a remote prefix like "ssh server harness" plus arguments.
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
