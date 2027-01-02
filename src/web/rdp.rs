//! Remote desktop: a WebSocket that carries the raw RDP byte stream between the browser
//! and a worker's local RDP server (through a tunnel the worker opens over SSH on demand).

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use minijinja::context;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{back, cookie_token, settings_render, App, R};
use crate::hub::Tunnel;
use crate::i18n::t;

/// How long a passed second factor unlocks remote desktops in this browser.
pub(super) const MFA_MINUTES: i64 = 12 * 60;
/// Wrong codes allowed per 5 minutes (all browsers together).
const MFA_MAX_FAILURES: usize = 5;

async fn mfa_ok(app: &App, headers: &HeaderMap) -> bool {
    match cookie_token(headers) {
        Some(tok) => app.store.totp_enabled().await.unwrap_or(false) && app.store.session_mfa_ok(&tok).await.unwrap_or(false),
        None => false,
    }
}

/// Counts recent failures of an account ("owner", "user:<id>"); Err when too many to try again now.
pub(super) fn mfa_brake_for(app: &App, account: &str, failed: bool) -> Result<(), String> {
    let mut all = app.mfa_failures.lock().unwrap();
    let cutoff = std::time::Instant::now() - std::time::Duration::from_secs(300);
    all.retain(|_, g| {
        g.retain(|t| *t > cutoff);
        !g.is_empty()
    });
    let g = all.entry(account.to_string()).or_default();
    if failed {
        g.push(std::time::Instant::now());
    }
    if g.len() >= MFA_MAX_FAILURES {
        return Err(t("mfa.too_many"));
    }
    Ok(())
}

fn mfa_brake(app: &App, failed: bool) -> Result<(), String> {
    mfa_brake_for(app, "owner", failed)
}

// ------------------------------------------------------------- Claude accounts

/// Claude accounts saved on a worker (names only; the logins stay on the machine).
pub async fn claude_accounts(State(app): State<App>, Path(worker): Path<String>) -> R {
    let v = app.hub.request(&worker, "claude.accounts", serde_json::json!({}), std::time::Duration::from_secs(20)).await?;
    Ok(axum::Json(v).into_response())
}

#[derive(Deserialize)]
pub struct AccountAction {
    action: String,
    #[serde(default)]
    id: String,
    /// Sign-in code from the Claude page (action "login_code").
    #[serde(default)]
    code: String,
}

pub async fn claude_account_action(State(app): State<App>, Path(worker): Path<String>, axum::Json(b): axum::Json<AccountAction>) -> R {
    // Signing in: the worker runs `claude auth login`, the person opens its URL on any device and sends back the code.
    let login = match b.action.as_str() {
        "login_start" => Some(("claude.login_start", serde_json::json!({}), 40)),
        "login_code" => Some(("claude.login_code", serde_json::json!({"code": b.code}), 120)),
        "login_cancel" => Some(("claude.login_cancel", serde_json::json!({}), 20)),
        _ => None,
    };
    if let Some((method, params, secs)) = login {
        let v = app.hub.request(&worker, method, params, std::time::Duration::from_secs(secs)).await?;
        return Ok(axum::Json(v).into_response());
    }
    let method = match b.action.as_str() {
        "switch" => "claude.switch",
        "forget" => "claude.forget",
        _ => return Ok((StatusCode::BAD_REQUEST, "unknown action").into_response()),
    };
    app.hub.request(&worker, method, serde_json::json!({"id": b.id}), std::time::Duration::from_secs(20)).await?;
    let v = app.hub.request(&worker, "claude.accounts", serde_json::json!({}), std::time::Duration::from_secs(20)).await?;
    Ok(axum::Json(v).into_response())
}

/// Runs `claude update` on a worker (installs Claude Code if missing); the worker reports the new version.
pub async fn claude_update(State(app): State<App>, Path(worker): Path<String>) -> R {
    let v = app.hub.request(&worker, "claude.update", serde_json::json!({}), std::time::Duration::from_secs(660)).await?;
    Ok(axum::Json(v).into_response())
}

/// Newest model of each family ("Opus 5.6", "Sonnet 5.6", …) from the names Claude Code lists.
fn newest_models(models: &serde_json::Value) -> Vec<String> {
    let mut best: Vec<(String, Vec<u64>, String)> = Vec::new();
    for m in models.as_array().into_iter().flatten() {
        let name = m["name"].as_str().unwrap_or("");
        let Some((family, ver)) = name.rsplit_once(' ') else { continue };
        let Some(v) = ver.split('.').map(|x| x.parse().ok()).collect::<Option<Vec<u64>>>() else { continue };
        match best.iter_mut().find(|b| b.0 == family) {
            Some(b) if b.1 < v => *b = (family.into(), v, name.into()),
            Some(_) => {}
            None => best.push((family.into(), v, name.into())),
        }
    }
    best.into_iter().map(|b| b.2).collect()
}

// ------------------------------------------------------------- pages

pub async fn desktops_page(State(app): State<App>, headers: HeaderMap) -> R {
    let mut workers = serde_json::json!(app.store.workers().await?);
    if let Some(list) = workers.as_array_mut() {
        for w in list {
            let name = w["name"].as_str().unwrap_or("").to_string();
            w["rdp"] = serde_json::json!(app.hub.worker_rdp(&name));
            w["claude"] = serde_json::from_str(w["claude"].as_str().unwrap_or("{}")).unwrap_or_default();
            w["newest"] = serde_json::json!(newest_models(&w["claude"]["models"]));
        }
    }
    let totp_on = app.store.totp_enabled().await?;
    let unlocked = mfa_ok(&app, &headers).await;
    let server_version = crate::selfupdate::build_label();
    app.page("desktops.html", context! { workers, totp_on, unlocked, server_version })
}

pub async fn desktop_page(State(app): State<App>, Path(worker): Path<String>, headers: HeaderMap) -> R {
    if !app.store.totp_enabled().await? {
        return back("/desktops");
    }
    if !mfa_ok(&app, &headers).await {
        return back(format!("/mfa?next=/desktops/{}", worker));
    }
    let rdp = app.hub.worker_rdp(&worker);
    let user = app.hub.worker_account(&worker).map(|(_, u)| u).unwrap_or_default();
    app.page("desktop.html", context! { worker, rdp, user })
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

fn safe_next(next: Option<String>) -> String {
    next.filter(|n| n.starts_with('/') && !n.starts_with("//")).unwrap_or_else(|| "/desktops".into())
}

pub async fn mfa_page(State(app): State<App>, Query(q): Query<NextQuery>) -> R {
    if !app.store.totp_enabled().await? {
        return back("/desktops");
    }
    app.page("mfa.html", context! { next => safe_next(q.next), error => "" })
}

#[derive(Deserialize)]
pub struct CodeForm {
    code: String,
    next: Option<String>,
}

pub async fn mfa_submit(State(app): State<App>, headers: HeaderMap, Form(f): Form<CodeForm>) -> R {
    let next = safe_next(f.next.clone());
    let Some(tok) = cookie_token(&headers) else { return back("/login") };
    if let Err(e) = mfa_brake(&app, false) {
        return app.page("mfa.html", context! { next, error => e });
    }
    if app.store.totp_verify(&f.code).await? {
        app.store.set_session_mfa(&tok, MFA_MINUTES).await?;
        tracing::info!("second factor passed");
        return Ok(Redirect::to(&next).into_response());
    }
    tracing::warn!("wrong second-factor code");
    let error = mfa_brake(&app, true).err().unwrap_or_else(|| t("mfa.wrong"));
    app.page("mfa.html", context! { next, error })
}

// ------------------------------------------------- settings: enable / disable

pub async fn totp_start(State(app): State<App>) -> R {
    if app.store.totp_enabled().await? {
        return back("/settings#totp");
    }
    app.store.totp_begin().await?;
    back("/settings#totp")
}

pub async fn totp_confirm(State(app): State<App>, headers: HeaderMap, Form(f): Form<CodeForm>) -> R {
    if let Err(e) = mfa_brake(&app, false) {
        return settings_render(&app, "", Some(e)).await;
    }
    if app.store.totp_confirm(&f.code).await? {
        if let Some(tok) = cookie_token(&headers) {
            app.store.set_session_mfa(&tok, MFA_MINUTES).await?;
        }
        tracing::info!("second factor enabled");
        return back("/settings#totp");
    }
    let e = mfa_brake(&app, true).err().unwrap_or_else(|| t("mfa.wrong"));
    settings_render(&app, "", Some(e)).await
}

pub async fn totp_disable(State(app): State<App>, Form(f): Form<CodeForm>) -> R {
    if let Err(e) = mfa_brake(&app, false) {
        return settings_render(&app, "", Some(e)).await;
    }
    if app.store.totp_verify(&f.code).await? {
        app.store.totp_disable().await?;
        tracing::warn!("second factor disabled");
        return back("/settings#totp");
    }
    let e = mfa_brake(&app, true).err().unwrap_or_else(|| t("mfa.wrong"));
    settings_render(&app, "", Some(e)).await
}

/// Browsers send the page origin with a WebSocket handshake; refuse other sites (the login cookie
/// would otherwise let any page open a desktop connection).
fn same_origin(headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let Some(origin) = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) else { return false };
    let origin_host = origin.split_once("://").map(|(_, h)| h).unwrap_or(origin);
    !host.is_empty() && origin_host.eq_ignore_ascii_case(host)
}

#[derive(Deserialize)]
pub struct RdpQuery {
    /// Set by the browser client: the worker does the RDP TLS upgrade (see `worker::rdp_relay`).
    relay: Option<String>,
}

pub async fn rdp_ws(
    State(app): State<App>,
    Path(worker): Path<String>,
    Query(q): Query<RdpQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "bad origin").into_response();
    }
    // Only a browser session that passed the second factor (API tokens never reach desktops).
    if !mfa_ok(&app, &headers).await {
        return (StatusCode::FORBIDDEN, "second factor required").into_response();
    }
    if app.hub.worker_rdp(&worker).is_none() {
        return (StatusCode::NOT_FOUND, format!("worker '{worker}' is offline or has no remote desktop")).into_response();
    }
    let target = if q.relay.is_some() { "rdp-relay" } else { "rdp" };
    let tunnel = match app.hub.open_tunnel(&worker, target).await {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
    };
    tracing::info!("remote desktop to {worker} opened");
    ws.max_message_size(16 * 1024 * 1024).on_upgrade(move |socket| async move {
        pump(socket, tunnel).await;
        tracing::info!("remote desktop to {worker} closed");
    })
}

/// Copies bytes both ways until either side closes. Browser → worker: binary messages; worker → browser: binary messages.
async fn pump(socket: WebSocket, t: Tunnel) {
    let (mut sink, mut stream) = futures_util::StreamExt::split(socket);
    let Tunnel { mut rd, mut wr, leftover } = t;
    let down = async {
        use futures_util::SinkExt;
        if !leftover.is_empty() && sink.send(Message::Binary(leftover.into())).await.is_err() {
            return;
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sink.close().await;
    };
    let up = async {
        while let Some(Ok(msg)) = futures_util::StreamExt::next(&mut stream).await {
            let data = match msg {
                Message::Binary(b) => b,
                Message::Close(_) => break,
                _ => continue,
            };
            if wr.write_all(&data).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    };
    tokio::select! {
        _ = down => {}
        _ = up => {}
    }
}
