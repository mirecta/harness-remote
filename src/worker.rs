//! `harnessr worker`: daemon on a machine with project checkouts.
//! Keeps a link to the server over SSH and serves requests: agent sessions (ACP),
//! file browsing and git operations.

#[path = "worktrees.rs"]
mod worktrees;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::acp::Acp;
use crate::hostname;

#[derive(clap::Args, Clone, Debug)]
pub struct WorkerArgs {
    /// Config file (default ~/.config/harnessr/worker.toml).
    // Own id: `config` would collide with the global --config / $HARNESSR_CONFIG (the server config).
    #[arg(long = "worker-config", id = "worker_config")]
    config: Option<PathBuf>,
    /// Print an example config and exit.
    #[arg(long)]
    example: bool,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    name: Option<String>,
    remote: Option<String>,
    acp: Option<Vec<String>>,
    worktrees: Option<String>,
    model: Option<String>,
    rdp_port: Option<u16>,
    claude_update: Option<bool>,
    self_update: Option<bool>,
    #[serde(default)]
    projects: HashMap<String, ProjectEntry>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
enum ProjectEntry {
    Path(String),
    Full {
        path: String,
        #[serde(default)]
        auto: bool,
    },
}

#[derive(Debug, Clone)]
struct Project {
    path: PathBuf,
    auto: bool,
}

#[derive(Debug, Clone)]
struct Config {
    name: String,
    remote: String,
    /// Adapter command from the config; None = find it at every session start.
    acp: Option<Vec<String>>,
    worktrees: PathBuf,
    model: String,
    /// Local RDP port for remote desktop in the web UI: None = detect (3390, 3389), Some(0) = off.
    rdp_port: Option<u16>,
    /// Keep the native Claude Code up to date (`claude update` every few hours).
    claude_update: bool,
    /// Take newer harnessr builds from the server.
    self_update: bool,
    projects: HashMap<String, Project>,
}

const EXAMPLE: &str = r#"# ~/.config/harnessr/worker.toml
# name = "mirotower"                 # default: hostname
# remote = "ssh server harnessr"      # how to reach the harnessr server
# acp = ["npx", "-y", "@agentclientprotocol/claude-agent-acp@latest"]   # default: Zed's installed adapter, else this;
#                                    # it runs the `claude` installed on this machine, else the one bundled with the adapter
# worktrees = "~/harnessr-worktrees"  # git worktrees for task branches
# model = "default"                  # default model for new sessions (default, opus, sonnet, haiku, fable, …)
# rdp_port = 3390                    # remote desktop in the web UI (default: detect 3390, then 3389; 0 = off)
# self_update = true                 # install newer harnessr builds from the server (restarts when no agent works)
# claude_update = true               # run `claude update` every 6 hours (new models); false = leave Claude Code alone

[projects]
# slug = path of the checkout on this machine (cloned from the project's repo URL if missing)
harness-remote = "~/git/harness-remote"
# shop = { path = "~/git/eshop", auto = true }   # auto: run ⚡ tasks autonomously
"#;

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// The oldest Claude Code the adapter can drive.
const MIN_CLAUDE: [u64; 3] = [2, 1, 328];

/// The Claude Code installed on this machine, with its version. None = use the one bundled with the adapter
/// (nothing installed, or too old for the adapter).
async fn installed_claude() -> Option<(PathBuf, String)> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.push(home().join(".local/bin"));
    dirs.push(home().join(".claude/local"));
    for bin in dirs.into_iter().map(|d| d.join("claude")).filter(|b| b.is_file()) {
        let run = tokio::process::Command::new(&bin).arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true).output();
        let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), run).await else { continue };
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(version) = text.split_whitespace().next() else { continue };
        if claude_new_enough(version) {
            return Some((bin, version.to_string()));
        }
        eprintln!("{} is Claude Code {version}, too old for the adapter: skipped", bin.display());
    }
    None
}

fn claude_new_enough(version: &str) -> bool {
    version.split('.').map(|x| x.parse().ok()).collect::<Option<Vec<u64>>>().is_some_and(|v| v.len() == 3 && v[..] >= MIN_CLAUDE[..])
}

/// Zed's installed claude-agent-acp (newest version), else npx.
fn default_acp() -> Vec<String> {
    let zed = home().join(".local/share/zed/external_agents");
    // Newer Zed: self-contained binary in registry/claude-acp/v_<version>_<hash>/claude-agent-acp
    let mut bins: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(zed.join("registry/claude-acp"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ver = name.strip_prefix("v_")?.split('_').next()?.to_string();
            let v: Vec<u64> = ver.split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
            let bin = e.path().join("claude-agent-acp");
            bin.is_file().then_some((v, bin))
        })
        .collect();
    bins.sort();
    if let Some((_, bin)) = bins.pop() {
        return vec![bin.to_string_lossy().into_owned()];
    }
    // Older Zed: node package
    let mut versions: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(zed.join("claude-agent-acp"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let v: Vec<u64> = e.file_name().to_string_lossy().split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
            let entry = e.path().join("node_modules/@zed-industries/claude-agent-acp/dist/index.js");
            entry.exists().then_some((v, entry))
        })
        .collect();
    versions.sort();
    match versions.pop() {
        Some((_, entry)) => vec!["node".into(), entry.to_string_lossy().into_owned()],
        // Without Zed: the current adapter package. `@latest`, because plain npx keeps whatever it cached first.
        None => vec!["npx".into(), "-y".into(), "@agentclientprotocol/claude-agent-acp@latest".into()],
    }
}

/// ~/.config/harnessr (or $XDG_CONFIG_HOME/harnessr)
pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("harnessr")
}

/// Projects registered with `harnessr init` (machine-managed; worker.toml [projects] wins on conflicts).
pub fn registry_path() -> PathBuf {
    config_dir().join("projects.toml")
}

fn parse_projects(map: HashMap<String, ProjectEntry>) -> HashMap<String, Project> {
    map.into_iter()
        .map(|(slug, e)| {
            let (path, auto) = match e {
                ProjectEntry::Path(p) => (p, false),
                ProjectEntry::Full { path, auto } => (path, auto),
            };
            (slug, Project { path: expand(&path), auto })
        })
        .collect()
}

/// Projects from the registry + worker.toml.
fn load_projects(cfg_path: &Path) -> Result<HashMap<String, Project>> {
    let mut all = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(registry_path()) {
        let m: HashMap<String, ProjectEntry> = toml::from_str(&text).with_context(|| format!("invalid {}", registry_path().display()))?;
        all.extend(parse_projects(m));
    }
    if let Ok(text) = std::fs::read_to_string(cfg_path) {
        let f: FileConfig = toml::from_str(&text).with_context(|| format!("invalid {}", cfg_path.display()))?;
        all.extend(parse_projects(f.projects));
    }
    Ok(all)
}

/// Remote command (e.g. "ssh server harnessr") from worker.toml, for `harnessr init`.
pub fn remote_from_config() -> String {
    std::fs::read_to_string(config_dir().join("worker.toml"))
        .ok()
        .and_then(|t| toml::from_str::<FileConfig>(&t).ok())
        .and_then(|f| f.remote)
        .unwrap_or_else(|| "ssh server harnessr".into())
}

/// Adds or updates `slug = "path"` in the registry. Returns false if it was already there.
pub fn register_project(slug: &str, path: &Path) -> Result<bool> {
    let reg = registry_path();
    let mut m: std::collections::BTreeMap<String, toml::Value> =
        std::fs::read_to_string(&reg).ok().map(|t| toml::from_str(&t)).transpose().with_context(|| format!("invalid {}", reg.display()))?.unwrap_or_default();
    let p = path.to_string_lossy().to_string();
    let same = match m.get(slug) {
        Some(toml::Value::String(s)) => *s == p,
        Some(toml::Value::Table(t)) => t.get("path").and_then(|v| v.as_str()) == Some(p.as_str()),
        _ => false,
    };
    if same {
        return Ok(false);
    }
    match m.get_mut(slug) {
        Some(toml::Value::Table(t)) => {
            t.insert("path".into(), toml::Value::String(p));
        }
        _ => {
            m.insert(slug.to_string(), toml::Value::String(p));
        }
    }
    std::fs::create_dir_all(config_dir())?;
    let body = toml::to_string(&m)?;
    std::fs::write(&reg, format!("# Managed by `harnessr init` (slug = checkout path on this machine). Use worker.toml for manual entries.\n{body}"))?;
    Ok(true)
}

fn load_config(path: &Path) -> Result<Config> {
    let text = if path.exists() { std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))? } else { String::new() };
    let f: FileConfig = toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
    Ok(Config {
        name: f.name.unwrap_or_else(hostname),
        remote: f.remote.unwrap_or_else(|| "ssh server harnessr".into()),
        acp: f.acp.filter(|a| !a.is_empty()),
        worktrees: expand(&f.worktrees.unwrap_or_else(|| "~/harnessr-worktrees".into())),
        model: f.model.filter(|m| !m.is_empty()).unwrap_or_else(|| "default".into()),
        rdp_port: f.rdp_port,
        claude_update: f.claude_update.unwrap_or(true),
        self_update: f.self_update.unwrap_or(true),
        projects: load_projects(path)?,
    })
}

struct Session {
    acp: Arc<Acp>,
    acp_id: String,
    cwd: PathBuf,
    running: AtomicUsize,
    events: mpsc::UnboundedSender<Value>,
    /// Messages waiting for the agent's next tool call (taken by `harnessr inbox-hook`): (id, text).
    inbox: Mutex<Vec<(i64, String)>>,
}

struct State {
    cfg: Config,
    /// Current projects (reloaded when worker.toml / projects.toml change).
    projects: Mutex<HashMap<String, Project>>,
    out: mpsc::UnboundedSender<String>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Sessions stopped while still starting: dropped as soon as their agent is up.
    stopped: Mutex<std::collections::HashSet<String>>,
    /// Folders of sessions whose agent is not up yet.
    starting: Mutex<HashMap<String, PathBuf>>,
    /// Held while a worktree is made or removed.
    tree_lock: tokio::sync::Mutex<()>,
}

pub async fn run(args: WorkerArgs) -> Result<()> {
    if args.example {
        print!("{EXAMPLE}");
        return Ok(());
    }
    let path = args.config.unwrap_or_else(|| config_dir().join("worker.toml"));
    let cfg = load_config(&path)?;
    let claude = installed_claude().await.map(|(b, v)| format!("{} {v}", b.display())).unwrap_or_else(|| "bundled with the adapter".into());
    eprintln!("harnessr worker '{}' → {}  (claude: {claude}; adapter: {})", cfg.name, cfg.remote, cfg.acp.clone().unwrap_or_else(default_acp).join(" "));
    for (slug, p) in &cfg.projects {
        eprintln!("  {slug}: {}{}", p.path.display(), if p.auto { "  ⚡auto" } else { "" });
    }
    let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
    let inbox_sock = inbox_socket(&cfg.name);
    if cfg.projects.is_empty() {
        eprintln!("  no projects yet — run `harnessr init` in a project folder");
    }
    let projects = Mutex::new(cfg.projects.clone());
    let state = Arc::new(State { cfg, projects, out: out_tx, sessions: Mutex::new(HashMap::new()), stopped: Mutex::new(Default::default()), starting: Mutex::new(HashMap::new()), tree_lock: tokio::sync::Mutex::new(()) });
    let out_rx = Arc::new(tokio::sync::Mutex::new(out_rx));
    tokio::spawn(watch_projects(state.clone(), path.clone()));
    tokio::spawn(restart_when_updated(state.clone()));
    tokio::spawn(claude_upkeep(state.clone()));
    tokio::spawn(serve_inbox(state.clone(), inbox_sock));

    let mut backoff = 2;
    loop {
        let started = std::time::Instant::now();
        if let Err(e) = connect(&state, &out_rx).await {
            eprintln!("link: {e:#}");
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = 2;
        }
        eprintln!("link down, reconnecting in {backoff}s");
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

async fn connect(state: &Arc<State>, out_rx: &Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>) -> Result<()> {
    let parts: Vec<&str> = state.cfg.remote.split_whitespace().collect();
    let (prog, args) = parts.split_first().ok_or_else(|| anyhow!("empty remote"))?;
    let mut cmd = Command::new(prog);
    if Path::new(prog).file_name().is_some_and(|n| n == "ssh") {
        // Never prompt for a password; detect dead links.
        cmd.args(["-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3"]);
    }
    cmd.args(args);
    let mut child = cmd
        .arg("worker-link")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting ssh")?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();

    let sessions: Vec<String> = state.sessions.lock().unwrap().keys().cloned().collect();
    let projects = projects_json(state);
    let rdp = rdp_port(&state.cfg).await;
    let hello = json!({"type": "hello", "name": state.cfg.name, "hostname": hostname(), "version": crate::selfupdate::build_label(), "build": crate::selfupdate::build(), "platform": crate::selfupdate::platform(), "projects": projects, "sessions": sessions, "rdp": rdp, "home": home(), "user": username()});
    stdin.write_all(format!("{hello}\n").as_bytes()).await?;
    stdin.flush().await?;

    let rx = out_rx.clone();
    let writer = tokio::spawn(async move {
        let mut rx = rx.lock().await;
        while let Some(line) = rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut connected = false;
    // The server pings every 30 s; silence means a dead link (e.g. server restarted).
    let res: Result<()> = async {
    while let Some(line) = tokio::time::timeout(Duration::from_secs(95), lines.next_line()).await.map_err(|_| anyhow!("no ping from server for 95 s"))?? {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        match msg["type"].as_str().unwrap_or("") {
            "welcome" => {
                if !connected {
                    eprintln!("connected");
                    connected = true;
                }
                let st = state.clone();
                let update = msg["update"].clone();
                tokio::spawn(async move { clone_missing(&st, &msg["projects"]).await });
                if update.is_object() {
                    let st = state.clone();
                    tokio::spawn(async move { self_update(&st, &update).await });
                }
            }
            "ping" => {
                let _ = state.out.send(r#"{"type":"pong"}"#.into());
            }
            "request" => {
                let st = state.clone();
                tokio::spawn(async move {
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().unwrap_or("").to_string();
                    let reply = match handle(&st, &method, &msg["params"]).await {
                        Ok(data) => json!({"type": "response", "id": id, "ok": true, "data": data}),
                        Err(e) => json!({"type": "response", "id": id, "ok": false, "error": format!("{e:#}")}),
                    };
                    let _ = st.out.send(reply.to_string());
                });
            }
            _ => {}
        }
    }
    Ok(())
    }
    .await;
    writer.abort();
    let _ = child.kill().await;
    if !connected {
        bail!("server closed the link (is `harnessr` installed on the server and reachable with `{}`?)", state.cfg.remote);
    }
    res
}

fn projects_json(state: &State) -> Vec<Value> {
    let mut v: Vec<Value> = state
        .projects
        .lock()
        .unwrap()
        .iter()
        .map(|(slug, p)| json!({"slug": slug, "path": p.path, "auto": p.auto, "exists": p.path.exists()}))
        .collect();
    v.sort_by(|a, b| a["slug"].as_str().cmp(&b["slug"].as_str()));
    v
}

/// Picks up `harnessr init` / edits of worker.toml without a restart (running sessions stay alive).
async fn watch_projects(state: Arc<State>, cfg_path: PathBuf) {
    let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut last = (stamp(&cfg_path), stamp(&registry_path()));
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let now = (stamp(&cfg_path), stamp(&registry_path()));
        if now == last {
            continue;
        }
        last = now;
        match load_projects(&cfg_path) {
            Ok(p) => {
                let changed = {
                    let mut cur = state.projects.lock().unwrap();
                    let differs = cur.len() != p.len() || p.iter().any(|(k, v)| cur.get(k).is_none_or(|c| c.path != v.path || c.auto != v.auto));
                    *cur = p;
                    differs
                };
                if changed {
                    eprintln!("projects reloaded:");
                    for (slug, p) in state.projects.lock().unwrap().iter() {
                        eprintln!("  {slug}: {}{}", p.path.display(), if p.auto { "  ⚡auto" } else { "" });
                    }
                    let _ = state.out.send(json!({"type": "projects", "projects": projects_json(&state)}).to_string());
                }
            }
            Err(e) => eprintln!("projects not reloaded: {e:#}"),
        }
    }
}

/// The server has a newer build: take it (once at a time).
async fn self_update(st: &Arc<State>, update: &Value) {
    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !st.cfg.self_update || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let build = update["build"].as_u64().unwrap_or(0);
    let sha = update["sha"].as_str().unwrap_or("");
    if build > crate::selfupdate::build() && !sha.is_empty() {
        eprintln!("the server has a newer harnessr ({build}), downloading");
        if let Err(e) = crate::selfupdate::update(&st.cfg.remote, build, sha).await {
            eprintln!("self-update: {e:#}");
        }
    }
    BUSY.store(false, Ordering::SeqCst);
}

/// After `install-worker.sh --when-idle` or a self-update replaced the binary: exit (systemd starts the new one) as soon as
/// no agent is in the middle of a turn. Agents that only wait for a prompt end with it.
async fn restart_when_updated(st: Arc<State>) {
    // Only under systemd, which restarts us.
    if std::env::var_os("INVOCATION_ID").is_none() {
        return;
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        let replaced = std::fs::read_link("/proc/self/exe").map(|p| p.to_string_lossy().ends_with(" (deleted)")).unwrap_or(false);
        if !replaced {
            continue;
        }
        let busy = st.sessions.lock().unwrap().values().any(|s| s.running.load(Ordering::SeqCst) > 0) || !st.starting.lock().unwrap().is_empty();
        if !busy {
            eprintln!("a new harnessr is installed and no agent is working: restarting");
            std::process::exit(0);
        }
    }
}

/// Keeps Claude Code current, so new models show up without anyone logging in to the machine: the native
/// install only updates itself while someone uses it interactively. Reports the version and models to the server.
async fn claude_upkeep(st: Arc<State>) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        if st.cfg.claude_update && installed_claude_any().is_some() {
            match claude_update(false).await {
                Ok(log) => eprintln!("claude update: {}", log.lines().last().unwrap_or("").trim()),
                Err(e) => eprintln!("claude update failed: {e:#}"),
            }
        }
        let info = claude_info(&st).await;
        let _ = st.out.send(json!({"type": "claude", "info": info}).to_string());
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    }
}

/// A `claude auth login` waiting for the code from the web (the person signs in on their own device).
struct Login {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    out: Arc<Mutex<String>>,
}

static LOGIN: tokio::sync::Mutex<Option<Login>> = tokio::sync::Mutex::const_new(None);

fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            // CSI: up to the final letter.
            Some('[') => while let Some(c) = it.next() { if c.is_ascii_alphabetic() || c == '~' { break } },
            // OSC (e.g. hyperlinks): up to BEL or ESC \.
            Some(']') => while let Some(c) = it.next() {
                if c == '\x07' { break }
                if c == '\x1b' { it.next(); break }
            },
            _ => {}
        }
    }
    out
}

/// Starts `claude auth login` in a pseudo terminal (it needs one) and returns the sign-in URL it prints.
async fn login_start(bin: &Path) -> Result<String> {
    if let Some(mut old) = LOGIN.lock().await.take() {
        let _ = old.child.kill().await;
    }
    let mut cmd = tokio::process::Command::new("script");
    cmd.args(["-qfec", &format!("{} auth login", shq(&bin.to_string_lossy())), "/dev/null"]);
    // No browser on this machine: it prints the URL instead.
    cmd.env("BROWSER", "true").env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("CLAUDECODE") || k == "CLAUDE_CODE_ENTRYPOINT" {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting `script` (util-linux) for claude auth login")?;
    let stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let out = Arc::new(Mutex::new(String::new()));
    let buf = out.clone();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut b = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut b).await {
            if n == 0 {
                break;
            }
            buf.lock().unwrap().push_str(&String::from_utf8_lossy(&b[..n]));
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let url = loop {
        let text = strip_ansi(&out.lock().unwrap());
        if let Some(i) = text.find("https://") {
            let url: String = text[i..].chars().take_while(|c| !c.is_whitespace()).collect();
            // The whole URL is there once the prompt after it is.
            if text.contains("Paste code") || text[i..].contains('\n') {
                break url;
            }
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill().await;
            bail!("claude auth login printed no URL: {}", text.trim());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    *LOGIN.lock().await = Some(Login { child, stdin, out });
    // Nobody finished it: give up after 15 minutes.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
        if let Some(mut l) = LOGIN.lock().await.take() {
            let _ = l.child.kill().await;
        }
    });
    Ok(url)
}

/// Types the code from the sign-in page into the waiting `claude auth login`.
async fn login_code(code: &str) -> Result<String> {
    use tokio::io::AsyncWriteExt;
    let code = code.trim();
    if code.is_empty() || code.len() > 2000 || !code.chars().all(|c| c.is_ascii_graphic()) {
        bail!("that does not look like a sign-in code");
    }
    let mut l = LOGIN.lock().await.take().ok_or_else(|| anyhow!("no sign-in is waiting for a code: start it again"))?;
    let before = l.out.lock().unwrap().len();
    l.stdin.write_all(format!("{code}\r").as_bytes()).await?;
    l.stdin.flush().await?;
    let status = match tokio::time::timeout(Duration::from_secs(90), l.child.wait()).await {
        Ok(s) => s?,
        Err(_) => {
            let _ = l.child.kill().await;
            bail!("claude auth login did not finish in 90 s");
        }
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let text = strip_ansi(&l.out.lock().unwrap()[before..]);
    let text = text.replace(code, "").trim().to_string();
    if !status.success() {
        let last = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("Finishing")).last().unwrap_or("").to_string();
        bail!("sign-in failed (wrong or expired code?){}", if last.is_empty() { String::new() } else { format!(": {last}") });
    }
    Ok(text)
}

/// Any `claude` on this machine, however old (the updater fixes "too old").
fn installed_claude_any() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.insert(0, home().join(".local/bin"));
    dirs.push(home().join(".claude/local"));
    dirs.into_iter().map(|d| d.join("claude")).find(|b| b.is_file())
}

/// `claude update`; with `install`, installs the native Claude Code when there is none. Running agents keep
/// the version they started with (the updater adds a new version and moves the symlink).
async fn claude_update(install: bool) -> Result<String> {
    let mut cmd = match installed_claude_any() {
        Some(bin) => {
            let mut c = tokio::process::Command::new(bin);
            c.arg("update");
            c
        }
        None if install => {
            let mut c = tokio::process::Command::new("bash");
            c.args(["-c", "curl -fsSL https://claude.ai/install.sh | bash"]);
            c
        }
        None => bail!("Claude Code is not installed"),
    };
    // Not from inside a Claude Code session's environment.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("CLAUDECODE") || k == "CLAUDE_CODE_ENTRYPOINT" {
            cmd.env_remove(k);
        }
    }
    let run = cmd.stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(600), run).await.map_err(|_| anyhow!("update took over 10 minutes"))??;
    let log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        bail!("{}", log.trim());
    }
    Ok(log.trim().to_string())
}

/// Claude Code version on this machine and the models it offers (asked from the adapter, no prompt is sent).
async fn claude_info(st: &State) -> Value {
    let native = installed_claude().await;
    let models = match probe_models(st, native.as_ref().map(|(b, _)| b.clone())).await {
        Ok(m) => m,
        Err(e) => {
            eprintln!("could not list models: {e:#}");
            Value::Null
        }
    };
    let checked = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    json!({"version": native.map(|(_, v)| v), "models": models, "auto_update": st.cfg.claude_update, "checked": checked})
}

async fn probe_models(st: &State, claude: Option<PathBuf>) -> Result<Value> {
    let cmd = st.cfg.acp.clone().unwrap_or_else(default_acp);
    let claude = if st.cfg.acp.is_some() { None } else { claude };
    let cwd = home().join(".cache/harnessr/probe");
    std::fs::create_dir_all(&cwd)?;
    let (tx, _rx) = mpsc::unbounded_channel::<Value>();
    let acp = Acp::spawn(&cmd, claude.as_deref(), &cwd, tx).await?;
    let res = tokio::time::timeout(Duration::from_secs(90), async {
        acp.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                   "clientInfo": {"name": "harnessr", "version": env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        let new = acp.request("session/new", json!({"cwd": cwd, "mcpServers": []})).await?;
        let opt = new["configOptions"].as_array().and_then(|a| a.iter().find(|o| o["id"] == "model")).cloned().unwrap_or(Value::Null);
        let list: Vec<Value> = opt["options"].as_array().map(|o| o.iter().map(|x| json!({"id": x["value"], "name": x["name"], "description": x["description"]})).collect()).unwrap_or_default();
        anyhow::Ok(Value::Array(list))
    })
    .await;
    acp.kill().await;
    res.map_err(|_| anyhow!("adapter did not answer in 90 s"))?
}

fn username() -> String {
    std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default()
}

/// Web "add this machine": join an existing checkout at `path`, or clone the project's repo there, then
/// run `harnessr init <slug>` in it (registers it with this worker, writes .harnessr / CLAUDE.md if missing).
async fn project_add(p: &Value) -> Result<Value> {
    let slug = p["slug"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("missing slug"))?;
    let raw = p["path"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("missing path"))?;
    let path = expand(raw);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("path must be absolute (/home/… or ~/…) without ..");
    }
    let repo_url = p["repo_url"].as_str().unwrap_or("").trim();
    let mut log = String::new();
    let empty_dir = path.is_dir() && std::fs::read_dir(&path).map(|mut d| d.next().is_none()).unwrap_or(false);
    let root = if path.exists() && !empty_dir {
        if !path.is_dir() {
            bail!("{} is a file, not a folder", path.display());
        }
        let top = git(&path, &["rev-parse", "--show-toplevel"]).await.map_err(|_| anyhow!("{} exists but is not a git repository", path.display()))?;
        let root = PathBuf::from(top.trim());
        if let Some(other) = std::fs::read_to_string(root.join(".harnessr")).ok().and_then(|s| s.lines().next().map(|l| l.trim().to_string())).filter(|s| !s.is_empty() && s != slug) {
            bail!("{} belongs to harnessr project '{other}', not '{slug}'", root.display());
        }
        if !repo_url.is_empty() {
            let origin = git(&root, &["remote", "get-url", "origin"]).await.unwrap_or_default();
            if !origin.trim().is_empty() && crate::repo_key(origin.trim()) != crate::repo_key(repo_url) {
                bail!("{} is a checkout of {}, but the project's repo is {repo_url}", root.display(), origin.trim());
            }
        }
        log.push_str(&format!("✓ existing checkout {}\n", root.display()));
        root
    } else {
        if repo_url.is_empty() {
            bail!("{} does not exist and the project has no repo URL to clone (set it in Project settings)", path.display());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
        }
        git(Path::new("/"), &["clone", "--quiet", repo_url, &path.to_string_lossy()]).await?;
        log.push_str(&format!("✓ cloned {repo_url} → {}\n", path.display()));
        path
    };
    let exe = std::env::current_exe()?;
    let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
    let out = Command::new(&exe).arg("init").arg(slug).current_dir(&root).env_remove("HARNESSR_CONFIG").output().await.context("running harnessr init")?;
    log.push_str(&String::from_utf8_lossy(&out.stdout));
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        bail!("{}", log.trim());
    }
    Ok(json!({"root": root, "output": log}))
}

async fn clone_missing(state: &State, repos: &Value) {
    let projects = state.projects.lock().unwrap().clone();
    for (slug, p) in &projects {
        if p.path.exists() {
            continue;
        }
        let url = repos[slug]["repo_url"].as_str().unwrap_or("");
        if url.is_empty() {
            eprintln!("project {slug}: {} does not exist and the project has no repo URL", p.path.display());
            continue;
        }
        eprintln!("project {slug}: cloning {url} → {}", p.path.display());
        if let Some(parent) = p.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match git(Path::new("/"), &["clone", url, &p.path.to_string_lossy()]).await {
            Ok(_) => eprintln!("project {slug}: cloned"),
            Err(e) => eprintln!("project {slug}: clone failed: {e:#}"),
        }
    }
}

// ------------------------------------------------------------------ requests

async fn handle(st: &Arc<State>, method: &str, p: &Value) -> Result<Value> {
    match method {
        "session.start" => session_start(st, p).await,
        "session.prompt" => {
            let s = session(st, p)?;
            let text = p["text"].as_str().filter(|t| !t.trim().is_empty()).ok_or_else(|| anyhow!("empty prompt"))?;
            prompt(&s, text.to_string());
            Ok(json!({}))
        }
        "session.inbox" => {
            let s = session(st, p)?;
            let id = p["id"].as_i64().unwrap_or(0);
            let text = inbox_text(p["author"].as_str().unwrap_or("someone"), p["text"].as_str().unwrap_or(""));
            if p["interrupt"].as_bool() == Some(true) {
                s.acp.cancel_permissions().await;
                let _ = s.acp.notify("session/cancel", json!({"sessionId": s.acp_id})).await;
                // Let the cancelled turn end before the new prompt.
                for _ in 0..50 {
                    if s.running.load(Ordering::SeqCst) == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            if s.running.load(Ordering::SeqCst) == 0 {
                let _ = s.events.send(json!({"kind": "inbox_delivered", "ids": [id], "via": "prompt"}));
                prompt(&s, text);
                Ok(json!({"via": "prompt"}))
            } else {
                s.inbox.lock().unwrap().push((id, text));
                Ok(json!({"via": "next tool call"}))
            }
        }
        // Takes back a message the agent has not got yet.
        "session.inbox_drop" => {
            let s = session(st, p)?;
            let id = p["id"].as_i64().unwrap_or(0);
            let mut q = s.inbox.lock().unwrap();
            let before = q.len();
            q.retain(|(i, _)| *i != id);
            Ok(json!({"dropped": q.len() < before}))
        }
        "session.permission" => {
            let s = session(st, p)?;
            s.acp.resolve_permission(p["request_id"].as_str().unwrap_or(""), p["option_id"].as_str()).await?;
            Ok(json!({}))
        }
        "session.elicit" => {
            let s = session(st, p)?;
            s.acp.resolve_elicitation(p["request_id"].as_str().unwrap_or(""), p["response"].clone()).await?;
            Ok(json!({}))
        }
        "session.cancel" => {
            let s = session(st, p)?;
            s.acp.cancel_permissions().await;
            s.acp.notify("session/cancel", json!({"sessionId": s.acp_id})).await?;
            Ok(json!({}))
        }
        "session.mode" => {
            let s = session(st, p)?;
            s.acp.request("session/set_mode", json!({"sessionId": s.acp_id, "modeId": p["mode"]})).await?;
            let _ = s.events.send(json!({"kind": "status", "status": status_of(&s), "mode": p["mode"]}));
            Ok(json!({}))
        }
        "session.model" => {
            let s = session(st, p)?;
            s.acp.request("session/set_config_option", json!({"sessionId": s.acp_id, "configId": "model", "value": p["model"]})).await?;
            let _ = s.events.send(json!({"kind": "status", "status": status_of(&s), "model": p["model"]}));
            Ok(json!({}))
        }
        "session.config" => {
            // Any other select option the adapter offers (effort, fast, …).
            let s = session(st, p)?;
            let id = p["config_id"].as_str().ok_or_else(|| anyhow!("missing config_id"))?;
            s.acp.request("session/set_config_option", json!({"sessionId": s.acp_id, "configId": id, "value": p["value"]})).await?;
            let _ = s.events.send(json!({"kind": "status", "status": status_of(&s), "config_value": {"id": id, "value": p["value"]}}));
            Ok(json!({}))
        }
        "session.stop" => {
            let id = p["session_id"].as_str().unwrap_or("");
            let s = st.sessions.lock().unwrap().remove(id);
            if let Some(s) = s {
                s.acp.cancel_permissions().await;
                s.acp.kill().await;
                let _ = s.events.send(json!({"kind": "status", "status": "ended"}));
            } else {
                // Still starting: session_start drops it once the agent is up. Otherwise it is not running here
                // (failed to start, worker restarted): tell the server it has ended.
                st.stopped.lock().unwrap().insert(id.to_string());
                let _ = st.out.send(json!({"type": "event", "session": id, "event": {"kind": "status", "status": "ended"}}).to_string());
            }
            Ok(json!({}))
        }
        "fs.tree" => {
            let root = root(st, p)?;
            let main = project(st, p["project"].as_str().unwrap_or(""))?.path;
            fs_tree(&root, &main).await
        }
        "fs.read" => {
            let root = root(st, p)?;
            let rel = p["path"].as_str().unwrap_or("");
            // A worktree may link to folders of the main checkout (data that is not in git).
            let path = safe_join(&root, rel).or_else(|e| linked_into(&root, rel, &project(st, p["project"].as_str().unwrap_or(""))?.path).ok_or(e))?;
            let meta = tokio::fs::metadata(&path).await.with_context(|| format!("{}", path.display()))?;
            // A piece of a file of any size (videos, downloads). len 0 = only the size.
            if let Some(offset) = p["offset"].as_u64() {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                let len = p["len"].as_u64().unwrap_or(0).min(1024 * 1024);
                let mut data = Vec::new();
                if len > 0 {
                    let mut f = tokio::fs::File::open(&path).await?;
                    f.seek(std::io::SeekFrom::Start(offset)).await?;
                    f.take(len).read_to_end(&mut data).await?;
                }
                return Ok(json!({"size": meta.len(), "offset": offset, "data": base64::engine::general_purpose::STANDARD.encode(&data)}));
            }
            const MAX: u64 = 20 * 1024 * 1024;
            if meta.len() > MAX {
                bail!("file is too large to show ({} MB)", meta.len() / 1024 / 1024);
            }
            let data = tokio::fs::read(&path).await?;
            let binary = data.iter().take(8000).any(|b| *b == 0) || std::str::from_utf8(&data).is_err();
            Ok(json!({"size": data.len(), "binary": binary, "data": base64::engine::general_purpose::STANDARD.encode(&data)}))
        }
        "git.status" => {
            let root = root(st, p)?;
            let mut v = git_status(&root).await?;
            // A task worktree: how far its branch is from the branch checked out in the main repo.
            if let Ok(proj) = project(st, p["project"].as_str().unwrap_or("")) {
                if !same_dir(&root, &proj.path) {
                    if let Ok(base) = git(&proj.path, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
                        let base = base.trim().to_string();
                        let branch = v["branch"].as_str().unwrap_or("").to_string();
                        let unmerged = git(&root, &["rev-list", "--count", &format!("{base}..HEAD")]).await.ok().and_then(|n| n.trim().parse::<i64>().ok());
                        if branch != base && !branch.is_empty() && branch != "HEAD" {
                            v["base"] = json!(base);
                            v["unmerged"] = json!(unmerged);
                        }
                    }
                }
            }
            Ok(v)
        }
        "wt.list" => worktrees::list(st, p).await,
        "wt.remove" => worktrees::remove(st, p).await,
        "wt.clean" => worktrees::clean(st, p).await,
        "git.fetch" => {
            let root = root(st, p)?;
            let out = git(&root, &["fetch", "--prune"]).await?;
            Ok(json!({"output": if out.trim().is_empty() { "fetch: ok".to_string() } else { out }}))
        }
        "git.pull" => {
            let root = root(st, p)?;
            let out = git(&root, &["pull", "--ff-only"]).await?;
            Ok(json!({"output": out}))
        }
        "git.merge" => {
            // Merge the task branch (checked out in a worktree) into the branch of the main repo checkout.
            let root = root(st, p)?;
            let proj = project(st, p["project"].as_str().unwrap_or(""))?;
            if same_dir(&root, &proj.path) {
                bail!("this is the main checkout, there is no task branch to merge");
            }
            let branch = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).await?.trim().to_string();
            if branch == "HEAD" {
                bail!("the worktree is not on a branch");
            }
            if !git(&root, &["status", "--porcelain", "--untracked-files=no"]).await?.trim().is_empty() {
                bail!("the task branch has uncommitted changes: commit them first");
            }
            if !git(&proj.path, &["status", "--porcelain", "--untracked-files=no"]).await?.trim().is_empty() {
                bail!("the main checkout ({}) has uncommitted changes: commit or stash them on that PC first", proj.path.display());
            }
            let base = git(&proj.path, &["rev-parse", "--abbrev-ref", "HEAD"]).await?.trim().to_string();
            let msg = format!("Merge branch '{branch}' into {base}");
            let mut out = match git(&proj.path, &["merge", "--no-ff", "-m", &msg, &branch]).await {
                Ok(o) => o,
                Err(e) => {
                    let conflicts = git(&proj.path, &["diff", "--name-only", "--diff-filter=U"]).await.unwrap_or_default();
                    let _ = git(&proj.path, &["merge", "--abort"]).await;
                    if conflicts.trim().is_empty() {
                        return Err(e);
                    }
                    bail!("merge conflicts, nothing was changed (merge aborted). Conflicting files:\n{}\nResolve them on the task branch (e.g. ask the agent to merge {base} into it), then try again.", conflicts.trim());
                }
            };
            if p["push"].as_bool().unwrap_or(false) {
                out.push_str("\n");
                out.push_str(&git(&proj.path, &["push", "origin", "HEAD"]).await?);
            }
            let sha = git(&proj.path, &["rev-parse", "--short", "HEAD"]).await?.trim().to_string();
            Ok(json!({"output": out, "base": base, "branch": branch, "sha": sha}))
        }
        "git.diff" => {
            let root = root(st, p)?;
            git_diff(&root, p["path"].as_str()).await
        }
        "git.log" => {
            let root = root(st, p)?;
            let out = git(&root, &["log", "-n", "40", "--pretty=format:%H%x1f%h%x1f%an%x1f%ar%x1f%s"]).await.unwrap_or_default();
            let commits: Vec<Value> = out
                .lines()
                .map(|l| {
                    let f: Vec<&str> = l.split('\x1f').collect();
                    json!({"sha": f.first(), "short": f.get(1), "author": f.get(2), "when": f.get(3), "subject": f.get(4)})
                })
                .collect();
            Ok(json!({"commits": commits}))
        }
        "git.commit" => {
            let root = root(st, p)?;
            let msg = p["message"].as_str().filter(|m| !m.trim().is_empty()).ok_or_else(|| anyhow!("commit message is empty"))?;
            git(&root, &["add", "-A"]).await?;
            let out = git(&root, &["commit", "-m", msg]).await?;
            let sha = git(&root, &["rev-parse", "HEAD"]).await?.trim().to_string();
            Ok(json!({"output": out, "sha": sha}))
        }
        "git.push" => {
            let root = root(st, p)?;
            let out = git(&root, &["push", "-u", "origin", "HEAD"]).await?;
            Ok(json!({"output": out}))
        }
        "project.add" => project_add(p).await,
        "claude.accounts" => crate::accounts::list(st.sessions.lock().unwrap().len()),
        "claude.switch" => crate::accounts::switch(p["id"].as_str().unwrap_or("")).map(|_| json!({})),
        "claude.update" => {
            let log = claude_update(true).await?;
            let info = claude_info(st).await;
            let _ = st.out.send(json!({"type": "claude", "info": info}).to_string());
            Ok(json!({"log": log, "info": info}))
        }
        "claude.login_start" => {
            let bin = installed_claude_any().ok_or_else(|| anyhow!("Claude Code is not installed on this machine (install it above first)"))?;
            // The account in use now stays saved, to switch back to it.
            let _ = crate::accounts::list(0);
            let url = login_start(&bin).await?;
            Ok(json!({"url": url}))
        }
        "claude.login_code" => {
            let out = login_code(p["code"].as_str().unwrap_or("")).await?;
            let mut v = crate::accounts::list(st.sessions.lock().unwrap().len())?;
            v["login_output"] = json!(out);
            Ok(v)
        }
        "claude.login_cancel" => {
            if let Some(mut l) = LOGIN.lock().await.take() {
                let _ = l.child.kill().await;
            }
            Ok(json!({}))
        }
        "claude.forget" => crate::accounts::forget(p["id"].as_str().unwrap_or("")).map(|_| json!({})),
        "tunnel.open" => {
            let id = p["id"].as_str().filter(|s| s.len() >= 16 && s.chars().all(|c| c.is_ascii_alphanumeric())).ok_or_else(|| anyhow!("bad tunnel id"))?;
            // "rdp": raw bytes (native clients). "rdp-relay": the browser client, which cannot do the TLS
            // upgrade itself — this worker does it (see `rdp_relay`).
            let relay = match p["target"].as_str() {
                Some("rdp") => false,
                Some("rdp-relay") => true,
                _ => bail!("unknown tunnel target"),
            };
            let port = rdp_port(&st.cfg).await.ok_or_else(|| anyhow!("no RDP server is listening on this machine"))?;
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.with_context(|| format!("connecting to 127.0.0.1:{port}"))?;
            let _ = tcp.set_nodelay(true);
            let parts: Vec<&str> = st.cfg.remote.split_whitespace().collect();
            let (prog, args) = parts.split_first().ok_or_else(|| anyhow!("empty remote"))?;
            let mut cmd = Command::new(prog);
            if Path::new(prog).file_name().is_some_and(|n| n == "ssh") {
                cmd.args(["-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3"]);
            }
            let mut child = cmd
                .args(args)
                .args(["stream", id])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("starting the tunnel")?;
            let mut to_server = child.stdin.take().unwrap();
            let mut from_server = child.stdout.take().unwrap();
            tokio::spawn(async move {
                if relay {
                    tokio::select! {
                        r = rdp_relay(tcp, &mut from_server, &mut to_server) => if let Err(e) = r { eprintln!("rdp relay: {e:#}") },
                        _ = child.wait() => {}
                    }
                } else {
                    let (mut tr, mut tw) = tcp.into_split();
                    tokio::select! {
                        _ = tokio::io::copy(&mut tr, &mut to_server) => {}
                        _ = tokio::io::copy(&mut from_server, &mut tw) => {}
                        _ = child.wait() => {}
                    }
                }
                let _ = child.kill().await;
            });
            Ok(json!({"port": port}))
        }
        _ => bail!("unknown method {method}"),
    }
}

/// Relay for the browser RDP client (protocol: rust-rdp `rdpclient::session::run_relayed`): pass the X.224
/// request and confirm through, do the TLS handshake with the local RDP server here, send the client
/// `u32 BE length + DER certificate`, then carry the TLS plaintext both ways.
#[allow(deprecated)] // ring provider: no post-quantum key exchange, fine for a loopback connection
async fn rdp_relay<R, W>(tcp: tokio::net::TcpStream, client_rd: &mut R, client_wr: &mut W) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut tcp = tcp;
    let request = read_tpkt(client_rd).await.context("X.224 request from the browser")?;
    tcp.write_all(&request).await?;
    let confirm = read_tpkt(&mut tcp).await.context("X.224 confirm from the RDP server")?;
    client_wr.write_all(&confirm).await?;
    client_wr.flush().await?;

    let tls = tokio_rustls::TlsConnector::from(Arc::new(
        tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(tokio_rustls::rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .dangerous()
            // The server is on this machine (127.0.0.1) and its certificate is usually self-signed; CredSSP
            // binds the session to the key we hand the client.
            .with_custom_certificate_verifier(Arc::new(AnyCert))
            .with_no_client_auth(),
    ));
    let name = tokio_rustls::rustls::pki_types::ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into());
    let stream = tls.connect(name, tcp).await.context("TLS handshake with the RDP server")?;
    let cert = stream.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| c.to_vec()).ok_or_else(|| anyhow!("RDP server sent no certificate"))?;
    client_wr.write_all(&(cert.len() as u32).to_be_bytes()).await?;
    client_wr.write_all(&cert).await?;
    client_wr.flush().await?;

    let (mut sr, mut sw) = tokio::io::split(stream);
    let up = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = client_rd.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            sw.write_all(&buf[..n]).await?;
            sw.flush().await?;
        }
        anyhow::Ok(())
    };
    let down = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = sr.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            client_wr.write_all(&buf[..n]).await?;
            client_wr.flush().await?;
        }
        anyhow::Ok(())
    };
    tokio::select! { r = up => r?, r = down => r? }
    Ok(())
}

/// One TPKT packet (RFC 1006: 0x03 0x00, big-endian total length).
async fn read_tpkt<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut head = [0u8; 4];
    r.read_exact(&mut head).await?;
    if head[0] != 3 {
        bail!("not a TPKT packet");
    }
    let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
    if !(4..=4096).contains(&len) {
        bail!("bad TPKT length {len}");
    }
    let mut pkt = head.to_vec();
    pkt.resize(len, 0);
    r.read_exact(&mut pkt[4..]).await?;
    Ok(pkt)
}

#[derive(Debug)]
struct AnyCert;

#[allow(deprecated)]
impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        _: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
        _: &tokio_rustls::rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> std::result::Result<tokio_rustls::rustls::client::danger::ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        d: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> std::result::Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        tokio_rustls::rustls::crypto::verify_tls12_signature(m, c, d, &tokio_rustls::rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
        d: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> std::result::Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        tokio_rustls::rustls::crypto::verify_tls13_signature(m, c, d, &tokio_rustls::rustls::crypto::ring::default_provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        tokio_rustls::rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// The local RDP port to offer: the configured one, or the first of 3390 (rust-rdp) / 3389 that accepts connections.
async fn rdp_port(cfg: &Config) -> Option<u16> {
    let candidates: Vec<u16> = match cfg.rdp_port {
        Some(0) => return None,
        Some(p) => vec![p],
        None => vec![3390, 3389],
    };
    for port in candidates {
        let ok = tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect(("127.0.0.1", port))).await;
        if matches!(ok, Ok(Ok(_))) {
            return Some(port);
        }
    }
    None
}

fn session(st: &State, p: &Value) -> Result<Arc<Session>> {
    let id = p["session_id"].as_str().unwrap_or("");
    st.sessions.lock().unwrap().get(id).cloned().ok_or_else(|| anyhow!("session is not running on this worker"))
}

fn status_of(s: &Session) -> &'static str {
    if s.running.load(Ordering::SeqCst) > 0 { "running" } else { "idle" }
}

fn project(st: &State, slug: &str) -> Result<Project> {
    st.projects.lock().unwrap().get(slug).cloned().ok_or_else(|| anyhow!("project '{slug}' is not registered on this worker (run `harnessr init` in its folder)"))
}

/// Resolves the browse root: "repo", "session:<id>" or "worktree:<task id>".
fn root(st: &State, p: &Value) -> Result<PathBuf> {
    let slug = p["project"].as_str().unwrap_or("");
    let r = p["root"].as_str().unwrap_or("repo");
    let path = if let Some(id) = r.strip_prefix("session:") {
        st.sessions.lock().unwrap().get(id).map(|s| s.cwd.clone()).ok_or_else(|| anyhow!("session is not running on this worker"))?
    } else if let Some(task) = r.strip_prefix("worktree:") {
        let task: i64 = task.parse().context("bad task id")?;
        st.cfg.worktrees.join(slug).join(format!("task-{task}"))
    } else {
        project(st, slug)?.path.clone()
    };
    if !path.exists() {
        bail!("{} does not exist on this machine", path.display());
    }
    Ok(path)
}

/// The task a worktree folder (…/<project>/task-<id>) was made for.
pub fn worktree_task(cwd: &str) -> Option<i64> {
    cwd.rsplit('/').next()?.strip_prefix("task-")?.parse().ok()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Joins a relative path to root, refusing anything that escapes it.
fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel = Path::new(rel);
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_))) {
        bail!("invalid path");
    }
    let root = root.canonicalize()?;
    let full = root.join(rel).canonicalize().context("file not found")?;
    if !full.starts_with(&root) {
        bail!("path escapes the project");
    }
    Ok(full)
}

/// `root/rel` when symlinks lead it into the main checkout `main` (and not anywhere else).
fn linked_into(root: &Path, rel: &str, main: &Path) -> Option<PathBuf> {
    if Path::new(rel).components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let full = root.join(rel).canonicalize().ok()?;
    full.starts_with(main.canonicalize().ok()?).then_some(full)
}

// ------------------------------------------------------------------ sessions

async fn session_start(st: &Arc<State>, p: &Value) -> Result<Value> {
    let sid = p["session_id"].as_str().ok_or_else(|| anyhow!("missing session_id"))?.to_string();
    let slug = p["project"].as_str().unwrap_or("").to_string();
    let proj = project(st, &slug)?;
    if !proj.path.exists() {
        bail!("{} does not exist on {}", proj.path.display(), st.cfg.name);
    }

    // Events of this session: coalesce streamed text chunks, then forward to the server.
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    let out = st.out.clone();
    let sid2 = sid.clone();
    tokio::spawn(async move {
        let send = |ev: Value| {
            let _ = out.send(json!({"type": "event", "session": sid2, "event": ev}).to_string());
        };
        let mut buf: Option<(String, String)> = None; // (sessionUpdate kind, text)
        loop {
            let flush_at = tokio::time::sleep(Duration::from_millis(150));
            tokio::select! {
                ev = ev_rx.recv() => {
                    let Some(ev) = ev else { break };
                    let kind = ev["update"]["sessionUpdate"].as_str().unwrap_or("");
                    let chunk = ev["kind"] == "update" && matches!(kind, "agent_message_chunk" | "agent_thought_chunk") && ev["update"]["content"]["type"] == "text";
                    if chunk {
                        let text = ev["update"]["content"]["text"].as_str().unwrap_or("");
                        match &mut buf {
                            Some((k, t)) if k == kind => t.push_str(text),
                            _ => {
                                if let Some((k, t)) = buf.take() { send(chunk_event(&k, &t)); }
                                buf = Some((kind.to_string(), text.to_string()));
                            }
                        }
                    } else {
                        if let Some((k, t)) = buf.take() { send(chunk_event(&k, &t)); }
                        send(ev);
                    }
                }
                _ = flush_at, if buf.is_some() => {
                    if let Some((k, t)) = buf.take() { send(chunk_event(&k, &t)); }
                }
            }
        }
        if let Some((k, t)) = buf.take() {
            send(chunk_event(&k, &t));
        }
    });

    let res = start_inner(st, &sid, &slug, &proj, p, ev_tx.clone()).await;
    st.starting.lock().unwrap().remove(&sid);
    if let Err(e) = &res {
        let _ = ev_tx.send(json!({"kind": "status", "status": "error", "error": format!("{e:#}")}));
    }
    res
}

fn chunk_event(kind: &str, text: &str) -> Value {
    json!({"kind": "update", "update": {"sessionUpdate": kind, "content": {"type": "text", "text": text}}})
}

async fn start_inner(st: &Arc<State>, sid: &str, slug: &str, proj: &Project, p: &Value, events: mpsc::UnboundedSender<Value>) -> Result<Value> {
    let _ = events.send(json!({"kind": "status", "status": "starting"}));
    let guard = st.tree_lock.lock().await;
    let cwd = match (p["worktree"].as_bool().unwrap_or(false), p["task_id"].as_i64()) {
        (true, Some(task)) => {
            let dir = st.cfg.worktrees.join(slug).join(format!("task-{task}"));
            if !dir.exists() {
                std::fs::create_dir_all(dir.parent().unwrap())?;
                let branch = p["branch"].as_str().map(String::from).unwrap_or_else(|| format!("task/{task}"));
                let exists = git(&proj.path, &["rev-parse", "--verify", "--quiet", &branch]).await.is_ok();
                let d = dir.to_string_lossy().into_owned();
                if exists {
                    git(&proj.path, &["worktree", "add", &d, &branch]).await?;
                } else {
                    git(&proj.path, &["worktree", "add", "-b", &branch, &d]).await?;
                }
            }
            dir
        }
        _ => proj.path.clone(),
    };
    st.starting.lock().unwrap().insert(sid.to_string(), cwd.clone());
    drop(guard);
    let branch = git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await.map(|b| b.trim().to_string()).unwrap_or_default();

    // Looked up for every session: Zed and Claude Code update themselves while the worker runs.
    let (cmd, claude) = match &st.cfg.acp {
        Some(cmd) => (cmd.clone(), None),
        None => (default_acp(), installed_claude().await.map(|(bin, _)| bin)),
    };
    let acp = Acp::spawn(&cmd, claude.as_deref(), &cwd, events.clone()).await?;
    acp.request(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false, "elicitation": {"form": {}}},
               "clientInfo": {"name": "harnessr", "version": env!("CARGO_PKG_VERSION")}}),
    )
    .await?;
    let parts: Vec<String> = st.cfg.remote.split_whitespace().map(String::from).collect();
    let mut mcp_args: Vec<String> = parts[1..].to_vec();
    // A dispatcher acts under its own name, so its own events are not reported back to it.
    let agent_name = if p["role"] == "dispatcher" { format!("{}-lead", st.cfg.name) } else { st.cfg.name.clone() };
    mcp_args.extend(["mcp".into(), "--agent".into(), agent_name]);
    // Messages for the agent arrive at its next tool call, without interrupting it: a PostToolUse hook asks
    // this worker for them (flag settings; the repo's own settings are untouched).
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy().trim_end_matches(" (deleted)").to_string();
    let hook = format!("{} inbox-hook --socket {} --session {}", shq(&exe), shq(&inbox_socket(&st.cfg.name).to_string_lossy()), shq(sid));
    let meta = json!({"claudeCode": {"options": {"settings": {"hooks": {"PostToolUse": [{"matcher": "", "hooks": [{"type": "command", "command": hook, "timeout": 10}]}]}}}}});
    let new = acp
        .request(
            "session/new",
            json!({"cwd": cwd, "mcpServers": [{"name": "harnessr", "command": parts[0], "args": mcp_args, "env": []}], "_meta": meta}),
        )
        .await?;
    let acp_id = new["sessionId"].as_str().ok_or_else(|| anyhow!("agent returned no sessionId"))?.to_string();
    let modes = new["modes"].clone();
    let mut mode = modes["currentModeId"].as_str().unwrap_or("default").to_string();
    if let Some(want) = p["mode"].as_str().filter(|m| *m != mode) {
        let available = modes["availableModes"].as_array().is_some_and(|a| a.iter().any(|m| m["id"] == want));
        if available {
            acp.request("session/set_mode", json!({"sessionId": acp_id, "modeId": want})).await?;
            mode = want.to_string();
        }
    }
    // Model: always set explicitly, so a stale `model` in ~/.claude/settings.json cannot break the session.
    let mut models = json!([]);
    let mut model = String::new();
    if let Some(opt) = new["configOptions"].as_array().and_then(|a| a.iter().find(|o| o["id"] == "model")) {
        models = json!(opt["options"].as_array().map(|o| o.iter().map(|x| json!({"id": x["value"], "name": x["name"], "description": x["description"]})).collect::<Vec<_>>()).unwrap_or_default());
        model = opt["currentValue"].as_str().unwrap_or("").to_string();
        let want = p["model"].as_str().filter(|m| !m.is_empty()).unwrap_or(&st.cfg.model).to_string();
        if want != model {
            // The adapter also resolves ids it does not list (claude-opus-5-5 → opus); it answers with the model in use.
            match acp.request("session/set_config_option", json!({"sessionId": acp_id, "configId": "model", "value": want})).await {
                Ok(r) => {
                    let now = r["configOptions"].as_array().and_then(|a| a.iter().find(|o| o["id"] == "model")).and_then(|o| o["currentValue"].as_str());
                    model = now.unwrap_or(&want).to_string();
                }
                // Do not fail the session, but do not switch models silently either.
                Err(_) => {
                    let _ = events.send(json!({"kind": "error", "message": format!("Model '{want}' is not available on {}, using '{model}'.", st.cfg.name)}));
                }
            }
        }
    }
    // The rest of the adapter's select options, for pickers on the web (mode and model have their own).
    let config: Vec<Value> = new["configOptions"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|o| o["type"] == "select" && o["id"] != "mode" && o["id"] != "model")
                .map(|o| {
                    let opts: Vec<Value> = o["options"].as_array().map(|x| x.iter().map(|x| json!({"id": x["value"], "name": x["name"], "description": x["description"]})).collect()).unwrap_or_default();
                    json!({"id": o["id"], "name": o["name"], "description": o["description"], "value": o["currentValue"], "options": opts})
                })
                .collect()
        })
        .unwrap_or_default();
    let s = Arc::new(Session { acp, acp_id, cwd: cwd.clone(), running: AtomicUsize::new(0), events: events.clone(), inbox: Mutex::new(Vec::new()) });
    st.sessions.lock().unwrap().insert(sid.to_string(), s.clone());
    if st.stopped.lock().unwrap().remove(sid) {
        st.sessions.lock().unwrap().remove(sid);
        s.acp.kill().await;
        let _ = events.send(json!({"kind": "status", "status": "ended"}));
        return Ok(json!({"cwd": cwd, "branch": branch, "stopped": true}));
    }
    let _ = events.send(json!({"kind": "status", "status": "idle", "cwd": cwd, "branch": branch, "mode": mode, "modes": modes["availableModes"], "model": model, "models": models, "config": config, "agent_session_id": s.acp_id}));
    if let Some(text) = p["prompt"].as_str().filter(|t| !t.trim().is_empty()) {
        prompt(&s, text.to_string());
    }
    Ok(json!({"cwd": cwd, "branch": branch}))
}

fn prompt(s: &Arc<Session>, text: String) {
    let _ = s.events.send(json!({"kind": "user", "text": text}));
    s.running.fetch_add(1, Ordering::SeqCst);
    let _ = s.events.send(json!({"kind": "status", "status": "running"}));
    let s = s.clone();
    tokio::spawn(async move {
        let r = s.acp.request("session/prompt", json!({"sessionId": s.acp_id, "prompt": [{"type": "text", "text": text}]})).await;
        let left = s.running.fetch_sub(1, Ordering::SeqCst) - 1;
        match r {
            Ok(v) => {
                let _ = s.events.send(json!({"kind": "turn_end", "stopReason": v["stopReason"]}));
            }
            Err(e) => {
                let _ = s.events.send(json!({"kind": "error", "message": format!("{e:#}")}));
            }
        }
        if left == 0 {
            // Messages that came after the agent's last tool call: hand them over as the next prompt.
            let pending: Vec<(i64, String)> = std::mem::take(&mut *s.inbox.lock().unwrap());
            if !pending.is_empty() {
                let ids: Vec<i64> = pending.iter().map(|(i, _)| *i).collect();
                let _ = s.events.send(json!({"kind": "inbox_delivered", "ids": ids, "via": "prompt"}));
                prompt(&s, pending.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n\n"));
                return;
            }
            let _ = s.events.send(json!({"kind": "status", "status": "idle"}));
        }
    });
}

/// How a message is put in front of a working agent.
fn inbox_text(author: &str, text: &str) -> String {
    format!("📨 Message from {author} (it does not mean stop: take it into account and carry on):\n{text}")
}

/// Local socket `harnessr inbox-hook` asks for an agent session's pending messages.
fn inbox_socket(worker: &str) -> PathBuf {
    let safe: String = worker.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(config_dir);
    dir.join(format!("harnessr-inbox-{safe}.sock"))
}

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Answers `harnessr inbox-hook`: one line `{"session": id}` in, one line `{"messages": [text…]}` out.
async fn serve_inbox(st: Arc<State>, path: PathBuf) {
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("inbox socket {}: {e} (messages reach agents only between turns)", path.display());
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        let st = st.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut line = String::new();
            let mut br = tokio::io::BufReader::new(rd);
            if tokio::time::timeout(Duration::from_secs(5), tokio::io::AsyncBufReadExt::read_line(&mut br, &mut line)).await.is_err() {
                return;
            }
            let req: Value = serde_json::from_str(line.trim()).unwrap_or_default();
            let sid = req["session"].as_str().unwrap_or("");
            let s = st.sessions.lock().unwrap().get(sid).cloned();
            let msgs: Vec<(i64, String)> = s.as_ref().map(|s| std::mem::take(&mut *s.inbox.lock().unwrap())).unwrap_or_default();
            if let (Some(s), false) = (&s, msgs.is_empty()) {
                let ids: Vec<i64> = msgs.iter().map(|(i, _)| *i).collect();
                let _ = s.events.send(json!({"kind": "inbox_delivered", "ids": ids, "via": "hook"}));
            }
            let texts: Vec<String> = msgs.into_iter().map(|(_, t)| t).collect();
            let _ = tokio::io::AsyncWriteExt::write_all(&mut wr, format!("{}\n", json!({"messages": texts})).as_bytes()).await;
        });
    }
}

/// `harnessr inbox-hook`: Claude Code PostToolUse hook. Prints pending messages as additional context; never fails the tool.
pub async fn inbox_hook(socket: &Path, session: &str) {
    let mut sink = String::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut sink)).await;
    let ask = async {
        let stream = tokio::net::UnixStream::connect(socket).await?;
        let (rd, mut wr) = stream.into_split();
        tokio::io::AsyncWriteExt::write_all(&mut wr, format!("{}\n", json!({"session": session})).as_bytes()).await?;
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut tokio::io::BufReader::new(rd), &mut line).await?;
        anyhow::Ok(serde_json::from_str::<Value>(line.trim())?)
    };
    let Ok(Ok(v)) = tokio::time::timeout(Duration::from_secs(5), ask).await else { return };
    let texts: Vec<&str> = v["messages"].as_array().map(|a| a.iter().filter_map(|m| m.as_str()).collect()).unwrap_or_default();
    if texts.is_empty() {
        return;
    }
    let out = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": texts.join("\n\n")}});
    println!("{out}");
}

// ----------------------------------------------------------------------- git

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .output()
        .await
        .context("running git")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout).into_owned() } else { err.into_owned() };
        bail!("git {}: {}", args.first().unwrap_or(&""), msg.trim());
    }
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() && matches!(args.first(), Some(&"push") | Some(&"commit") | Some(&"pull") | Some(&"fetch") | Some(&"merge")) {
        s.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    Ok(s)
}

async fn fs_tree(root: &Path, main: &Path) -> Result<Value> {
    const LIMIT: usize = 30000;
    let files: Vec<String> = match git(root, &["ls-files", "-z", "-co", "--exclude-standard"]).await {
        Ok(out) => out.split('\0').filter(|s| !s.is_empty()).map(String::from).collect(),
        Err(_) => {
            // Not a git repo: plain walk without the usual heavy directories.
            let mut v = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                        continue;
                    }
                    let path = e.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if let Ok(rel) = path.strip_prefix(root) {
                        v.push(rel.to_string_lossy().into_owned());
                    }
                    if v.len() > LIMIT {
                        break;
                    }
                }
            }
            v
        }
    };
    let mut files: Vec<String> = files.into_iter().filter(|f| root.join(f).exists()).collect();
    files.sort();
    let truncated = files.len() > LIMIT;
    files.truncate(LIMIT);
    Ok(json!({"files": files, "ignored": ignored_files(root, main).await, "truncated": truncated}))
}

/// Files git ignores, so previews and generated data can be looked at too. Without build output and caches, files
/// that usually hold secrets, and at most a few hundred per folder.
async fn ignored_files(root: &Path, main: &Path) -> Vec<String> {
    const PER_ENTRY: usize = 500;
    const TOTAL: usize = 5000;
    let Ok(out) = git(root, &["ls-files", "-z", "-oi", "--exclude-standard", "--directory"]).await else { return vec![] };
    let skip = |name: &str| {
        matches!(name, ".git" | "target" | "node_modules" | "__pycache__" | "venv" | "dist" | "build")
            || name.starts_with('.')
            || [".pem", ".key", ".p12", ".pyc"].iter().any(|e| name.ends_with(e))
    };
    let mut all = Vec::new();
    for entry in out.split('\0').map(|e| e.trim_end_matches('/')).filter(|e| !e.is_empty()) {
        if entry.split('/').any(skip) {
            continue;
        }
        let (mut found, mut queue) = (Vec::new(), std::collections::VecDeque::from([entry.to_string()]));
        while let Some(rel) = queue.pop_front() {
            if found.len() >= PER_ENTRY {
                break;
            }
            let path = root.join(&rel);
            let link = path.symlink_metadata().is_ok_and(|m| m.is_symlink());
            // Follow only a link at the top into the main checkout: no loops, nothing from elsewhere.
            if link && (rel != entry || linked_into(root, &rel, main).is_none()) {
                continue;
            }
            if path.is_dir() {
                let mut names: Vec<String> = std::fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !skip(n)).collect();
                names.sort();
                queue.extend(names.into_iter().map(|n| format!("{rel}/{n}")));
            } else if path.is_file() {
                found.push(rel);
            }
        }
        all.append(&mut found);
        if all.len() >= TOTAL {
            break;
        }
    }
    all.sort();
    all
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    #[tokio::test]
    async fn ignored_files_are_listed_and_links_stay_inside() {
        let base = std::env::temp_dir().join(format!("hr-tree-{}", uuid::Uuid::new_v4()));
        let (main, wt, other) = (base.join("main"), base.join("wt"), base.join("other"));
        for d in [main.join("nahlady/16"), wt.join("target"), other.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(main.join("nahlady/16/a.png"), "x").unwrap();
        std::fs::write(other.join("secret"), "x").unwrap();
        std::fs::write(wt.join(".gitignore"), "/nahlady\n/out\n/target\n.env\n").unwrap();
        std::fs::write(wt.join(".env"), "x").unwrap();
        std::fs::write(wt.join("target/b"), "x").unwrap();
        std::os::unix::fs::symlink(main.join("nahlady"), wt.join("nahlady")).unwrap();
        std::os::unix::fs::symlink(&other, wt.join("out")).unwrap();
        git(&wt, &["init", "-q"]).await.unwrap();

        let v = fs_tree(&wt, &main).await.unwrap();
        assert_eq!(v["files"], json!([".gitignore"]));
        assert_eq!(v["ignored"], json!(["nahlady/16/a.png"]));
        assert!(safe_join(&wt, "nahlady/16/a.png").is_err());
        assert!(linked_into(&wt, "nahlady/16/a.png", &main).is_some());
        assert!(linked_into(&wt, "out/secret", &main).is_none());
        assert!(linked_into(&wt, "../other/secret", &main).is_none());
        std::fs::remove_dir_all(base).unwrap();
    }
}

async fn git_status(root: &Path) -> Result<Value> {
    let branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"]).await.map(|b| b.trim().to_string()).unwrap_or_default();
    let (mut ahead, mut behind) = (Value::Null, Value::Null);
    if let Ok(c) = git(root, &["rev-list", "--left-right", "--count", "@{u}...HEAD"]).await {
        let n: Vec<i64> = c.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if n.len() == 2 {
            behind = json!(n[0]);
            ahead = json!(n[1]);
        }
    }
    let out = git(root, &["status", "--porcelain=v1", "-uall", "-z"]).await?;
    let mut files = Vec::new();
    let mut it = out.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = it.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = entry.split_at(2);
        let path = &path[1..];
        let x = &xy[..1];
        if x == "R" || x == "C" {
            it.next(); // original path
        }
        files.push(json!({"path": path, "x": x, "y": &xy[1..]}));
    }
    Ok(json!({"branch": branch, "ahead": ahead, "behind": behind, "files": files}))
}

async fn git_diff(root: &Path, path: Option<&str>) -> Result<Value> {
    const MAX: usize = 2 * 1024 * 1024;
    let untracked = |p: &str| {
        let root = root.to_path_buf();
        let p = p.to_string();
        async move {
            let out = Command::new("git").args(["diff", "--no-index", "--", "/dev/null", &p]).current_dir(&root).output().await.ok()?;
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
    };
    let text = match path {
        Some(p) => {
            safe_join(root, p).or_else(|_| {
                // Deleted files do not exist anymore; still refuse escaping paths.
                if p.contains("..") || p.starts_with('/') { Err(anyhow!("invalid path")) } else { Ok(root.join(p)) }
            })?;
            let tracked = git(root, &["ls-files", "--error-unmatch", "--", p]).await.is_ok();
            if tracked {
                git(root, &["diff", "HEAD", "--", p]).await.unwrap_or_default()
            } else {
                untracked(p).await.unwrap_or_default()
            }
        }
        None => {
            let mut d = git(root, &["diff", "HEAD"]).await.unwrap_or_default();
            let others = git(root, &["ls-files", "-o", "--exclude-standard", "-z"]).await.unwrap_or_default();
            for f in others.split('\0').filter(|s| !s.is_empty()).take(200) {
                if d.len() > MAX {
                    break;
                }
                d.push_str(&untracked(f).await.unwrap_or_default());
            }
            d
        }
    };
    let truncated = text.len() > MAX;
    let mut text = text;
    if truncated {
        let mut cut = MAX;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    Ok(json!({"diff": text, "truncated": truncated}))
}

#[cfg(test)]
mod claude_version_tests {
    use super::claude_new_enough;

    #[test]
    fn version_check() {
        assert!(claude_new_enough("2.1.328") && claude_new_enough("2.1.347") && claude_new_enough("2.2.0") && claude_new_enough("3.0.0"));
        assert!(!claude_new_enough("2.1.83") && !claude_new_enough("1.9.999") && !claude_new_enough("") && !claude_new_enough("nonsense"));
    }
}
