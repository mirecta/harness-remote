//! Claude accounts of a worker machine: the login Claude Code uses lives in `.credentials.json` (tokens) and
//! `.claude.json` → `oauthAccount` (who it is). Every account seen logged in is kept in
//! `~/.config/harnessr/claude-accounts/`, so the machine can be switched back and forth without logging in again.
//! Tokens never leave the machine: the server only gets names.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

fn claude_dir() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) => PathBuf::from(d),
        None => crate::worker::home().join(".claude"),
    }
}

fn credentials_path() -> PathBuf {
    claude_dir().join(".credentials.json")
}

fn config_path() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) => PathBuf::from(d).join(".claude.json"),
        None => crate::worker::home().join(".claude.json"),
    }
}

fn store_dir() -> PathBuf {
    crate::worker::config_dir().join("claude-accounts")
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Writes next to the target and renames over it, readable by the owner only.
fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = p.with_extension(format!("harnessr-{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, p).with_context(|| format!("cannot replace {}", p.display()))?;
    Ok(())
}

/// Id of an account: the same e-mail in two organisations is two accounts.
fn key(creds: &Value, who: &Value) -> Option<String> {
    let o = &creds["claudeAiOauth"];
    let acc = o["accountUuid"].as_str().or(who["accountUuid"].as_str())?;
    let org = o["organizationUuid"].as_str().or(who["organizationUuid"].as_str()).unwrap_or("");
    let k = format!("{acc}_{org}");
    k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_').then_some(k)
}

fn summary(id: &str, who: &Value, creds: &Value) -> Value {
    json!({
        "id": id,
        "email": who["emailAddress"],
        "org": who["organizationName"],
        "plan": creds["claudeAiOauth"]["subscriptionType"],
        "tier": creds["claudeAiOauth"]["rateLimitTier"],
    })
}

/// The account logged in now; saved (or refreshed: Claude Code rotates its tokens) in the store.
fn current() -> Option<(String, Value)> {
    let creds = read_json(&credentials_path())?;
    creds["claudeAiOauth"]["refreshToken"].as_str()?;
    let who = read_json(&config_path()).map(|c| c["oauthAccount"].clone()).unwrap_or(Value::Null);
    let id = key(&creds, &who)?;
    let dir = store_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{id}.json"));
    let old = read_json(&path);
    // Keep the last known identity if .claude.json lost it.
    let who = if who.is_object() { who } else { old.as_ref().map(|o| o["oauthAccount"].clone()).unwrap_or(Value::Null) };
    let entry = json!({"credentials": creds, "oauthAccount": who});
    if old.as_ref() != Some(&entry) {
        let _ = write_private(&path, entry.to_string().as_bytes());
    }
    Some((id.clone(), summary(&id, &who, &creds)))
}

pub fn list(running: usize) -> Result<Value> {
    let now = current();
    let mut saved = Vec::new();
    if let Ok(rd) = std::fs::read_dir(store_dir()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else { continue };
            let Some(v) = read_json(&e.path()) else { continue };
            let mut s = summary(id, &v["oauthAccount"], &v["credentials"]);
            s["current"] = json!(now.as_ref().map(|(c, _)| c == id).unwrap_or(false));
            saved.push(s);
        }
    }
    saved.sort_by(|a, b| a["email"].as_str().cmp(&b["email"].as_str()).then(a["org"].as_str().cmp(&b["org"].as_str())));
    Ok(json!({"current": now.map(|(_, s)| s), "accounts": saved, "running": running}))
}

pub fn switch(id: &str) -> Result<()> {
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || id.is_empty() {
        bail!("bad account id");
    }
    // Save the current one first: its tokens may have been rotated since it was last seen.
    let _ = current();
    let v = read_json(&store_dir().join(format!("{id}.json"))).ok_or_else(|| anyhow!("this account is not saved on this machine"))?;
    let creds = &v["credentials"];
    if !creds["claudeAiOauth"].is_object() {
        bail!("the saved login is damaged");
    }
    let _ = std::fs::create_dir_all(claude_dir());
    // Identity first, then tokens, both re-read just before writing (Claude Code rewrites .claude.json often).
    let cfg = config_path();
    if v["oauthAccount"].is_object() {
        if let Some(mut c) = read_json(&cfg) {
            c["oauthAccount"] = v["oauthAccount"].clone();
            write_private(&cfg, serde_json::to_vec_pretty(&c)?.as_slice())?;
        }
    }
    write_private(&credentials_path(), creds.to_string().as_bytes())?;
    Ok(())
}

pub fn forget(id: &str) -> Result<()> {
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || id.is_empty() {
        bail!("bad account id");
    }
    if current().map(|(c, _)| c == id).unwrap_or(false) {
        bail!("this account is logged in now: switch to another one first");
    }
    std::fs::remove_file(store_dir().join(format!("{id}.json"))).context("cannot remove the saved login")?;
    Ok(())
}
