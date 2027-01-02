//! Workers run the same binary as the server. When the server has a newer build, a worker downloads it over its
//! link command (`ssh server harnessr worker-binary`), checks it and puts it in place of its own; the running worker
//! then restarts once no agent is working (see `worker::restart_when_updated`).

use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

/// Build time (unix seconds) of this binary.
pub fn build() -> u64 {
    env!("HARNESSR_BUILD").parse().unwrap_or(0)
}

/// "2027-01-02 11:49" (UTC) of this build.
pub fn build_label() -> String {
    chrono::DateTime::from_timestamp(build() as i64, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

/// Which binaries can run here: "linux-x86_64".
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// SHA-256 of this binary (read once, before it may be replaced).
pub fn exe_sha() -> Result<String> {
    static SHA: OnceLock<Result<String, String>> = OnceLock::new();
    SHA.get_or_init(|| {
        let bytes = std::fs::read(std::env::current_exe().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    })
    .clone()
    .map_err(|e| anyhow!(e))
}

/// `harnessr worker-binary`: this binary on stdout.
pub fn send_binary() -> Result<()> {
    let bytes = std::fs::read(std::env::current_exe()?)?;
    let mut out = std::io::stdout().lock();
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

/// Downloads the server's binary with the link command, checks it against `sha` and replaces this one.
pub async fn update(remote: &str, build: u64, sha: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    if exe.to_string_lossy().ends_with(" (deleted)") {
        bail!("already replaced, waiting for the restart");
    }
    let dir = exe.parent().ok_or_else(|| anyhow!("no folder"))?;
    let tmp: PathBuf = dir.join(".harnessr.download");
    let parts: Vec<&str> = remote.split_whitespace().collect();
    let (prog, args) = parts.split_first().ok_or_else(|| anyhow!("empty remote"))?;
    let mut cmd = tokio::process::Command::new(prog);
    if std::path::Path::new(prog).file_name().is_some_and(|n| n == "ssh") {
        cmd.args(["-o", "BatchMode=yes"]);
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(600), cmd.args(args).arg("worker-binary").stdin(std::process::Stdio::null()).kill_on_drop(true).output())
        .await
        .map_err(|_| anyhow!("download timed out"))?
        .context("download")?;
    if !out.status.success() {
        bail!("download failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let got = hex::encode(Sha256::digest(&out.stdout));
    if got != sha {
        bail!("downloaded binary does not match (sha {got}, expected {sha})");
    }
    std::fs::write(&tmp, &out.stdout)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    // It must start here (glibc, architecture) before it replaces a working binary.
    let check = tokio::process::Command::new(&tmp).arg("--version").stdin(std::process::Stdio::null()).output().await;
    if !check.as_ref().is_ok_and(|o| o.status.success()) {
        let _ = std::fs::remove_file(&tmp);
        bail!("the new binary does not start on this machine");
    }
    std::fs::rename(&tmp, &exe).with_context(|| format!("replacing {}", exe.display()))?;
    eprintln!("updated harnessr to the server's build {build}; restarting once no agent is working");
    Ok(())
}
