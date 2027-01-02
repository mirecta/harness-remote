//! Web UI (server-rendered) and a small upload API.

mod agent;
mod rdp;
mod storage;
mod render;
mod users;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use minijinja::context;
use serde::Deserialize;
use serde_json::json;

use crate::i18n::{self, t};
use crate::model::*;
use crate::store::{human, NewTask, Store, TaskPatch};

#[derive(Clone)]
pub struct App {
    store: Store,
    hub: Arc<crate::hub::Hub>,
    tpl: Arc<minijinja::Environment<'static>>,
    /// Recent wrong second-factor codes (brute-force brake).
    mfa_failures: Arc<std::sync::Mutex<HashMap<String, Vec<std::time::Instant>>>>,
    /// Logins that passed the password and wait for the second factor, by the hash of their cookie.
    pending_logins: Arc<std::sync::Mutex<HashMap<String, PendingLogin>>>,
    /// Secrets of users setting up two-factor on their account page, by user id.
    totp_setups: Arc<std::sync::Mutex<HashMap<i64, String>>>,
    /// "Add project to machine" jobs, key "slug/worker" → {state, output}.
    machine_jobs: Arc<std::sync::Mutex<HashMap<String, serde_json::Value>>>,
}

const COOKIE: &str = "harnessr_session";
/// A login between the password and the second factor.
const PRE_COOKIE: &str = "harnessr_pre";

#[derive(Clone)]
struct PendingLogin {
    /// None = the owner.
    viewer: Option<i64>,
    name: String,
    next: String,
    /// A new secret when the account has no second factor yet and must set one up now.
    setup: Option<String>,
    until: std::time::Instant,
    tries: u32,
}

pub async fn serve(store: Store) -> anyhow::Result<()> {
    // Hash the binary workers will be offered now, before a deploy may replace the file.
    let _ = crate::selfupdate::exe_sha();
    let hub = crate::hub::Hub::new(store.clone());
    hub.start().await?;
    let app = App { tpl: Arc::new(render::environment(&store.cfg)), store: store.clone(), hub, mfa_failures: Default::default(), machine_jobs: Default::default(), pending_logins: Default::default(), totp_setups: Default::default() };

    // Expire leases in the background even when nobody looks.
    let bg = store.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = bg.expire_leases().await {
                tracing::warn!("expire_leases: {e:#}");
            }
            if let Err(e) = bg.purge_activity().await {
                tracing::warn!("purge_activity: {e:#}");
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });

    let protected = Router::new()
        .route("/", get(dashboard))
        .route("/projects", post(create_project))
        .route("/p/{slug}", get(board))
        .route("/p/{slug}/tasks", post(create_task))
        .route("/p/{slug}/edit", post(edit_project))
        .route("/p/{slug}/delete", post(delete_project))
        .route("/p/{slug}/memory", get(project_memory).post(add_project_memory))
        .route("/memory", get(global_memory).post(add_global_memory))
        .route("/m/{id}", get(memory_edit).post(memory_save))
        .route("/m/{id}/delete", post(memory_delete))
        .route("/activity", get(activity))
        .route("/t/{id}", get(task_page))
        .route("/t/{id}/comment", post(task_comment))
        .route("/t/{id}/files", post(task_files))
        .route("/t/{id}/files/{aid}/delete", post(task_file_delete))
        .route("/t/{id}/status", post(task_status))
        .route("/t/{id}/review", post(task_review))
        .route("/t/{id}/merge", post(task_merge))
        .route("/t/{id}/answer", post(task_answer))
        .route("/t/{id}/edit", post(task_edit))
        .route("/t/{id}/delete", post(task_delete))
        .route("/t/{id}/criteria", post(criterion_add))
        .route("/t/{id}/criteria/{cid}/toggle", post(criterion_toggle))
        .route("/t/{id}/criteria/{cid}/delete", post(criterion_delete))
        .route("/files/{id}", get(file))
        .route("/files/{id}/view", get(|State(app): State<App>, Path(id): Path<i64>| async move { md_view(&app, id).await }))
        .route("/api/notifications", get(notifications))
        .route("/storage", get(storage::page))
        .route("/storage/tasks", post(storage::tasks))
        .route("/storage/auto", post(storage::auto))
        .route("/api/storage/{worker}", get(storage::machine))
        .route("/api/storage/{worker}/{op}", post(storage::machine_action))
        .route("/settings", get(settings))
        .route("/settings/password", post(change_password))
        .route("/settings/tokens", post(create_token))
        .route("/settings/tokens/{id}/revoke", post(revoke_token))
        .route("/users", get(users::page).post(users::create))
        .route("/users/mfa", post(users::mfa_required))
        .route("/users/{id}", post(users::update))
        .route("/users/{id}/delete", post(users::delete))
        .route("/users/{id}/mfa-reset", post(users::mfa_reset))
        .route("/groups", post(users::group_create))
        .route("/groups/{id}", post(users::group_update))
        .route("/groups/{id}/delete", post(users::group_delete))
        .route("/account", get(users::account))
        .route("/account/password", post(users::account_password))
        .route("/account/totp-start", post(users::account_totp_start))
        .route("/account/totp-confirm", post(users::account_totp_confirm))
        .route("/account/totp-disable", post(users::account_totp_disable))
        .route("/api/changes", get(changes))
        .route("/api/attachments", get(|State(app): State<App>, Query(q): Query<HashMap<String, String>>| async move { attachments_info(&app, &q).await }))
        .route("/api/tasks/{id}/move", post(api_move))
        .route("/api/tasks/{id}/delete", post(api_delete))
        .route("/t/{id}/shift", post(task_shift))
        .route("/p/{slug}/sort", post(sort_by_priority))
        .route("/p/{slug}/autopilot", post(autopilot_set))
        .route("/api/tasks/{id}/attachments", post(api_upload))
        .route("/t/{id}/sessions", post(agent::start_task_session))
        .route("/t/{id}/give", post(agent::give_task))
        .route("/p/{slug}/sessions", post(agent::start_project_session))
        .route("/p/{slug}/files", get(agent::files_page))
        .route("/p/{slug}/machines", post(machine_add))
        .route("/p/{slug}/machines/{worker}", get(machine_job))
        .route("/s/{id}", get(agent::session_page))
        .route("/api/sessions/{id}/events", get(agent::session_events))
        .route("/api/sessions/{id}/history", get(agent::session_history))
        .route("/api/sessions/{id}/images", post(agent::chat_images))
        .route("/api/sessions/{id}/{action}", post(agent::session_action))
        .route("/api/ws/{worker}/{slug}/tree", get(agent::ws_tree))
        .route("/api/ws/{worker}/{slug}/raw", get(agent::ws_raw))
        .route("/api/ws/{worker}/{slug}/git/{op}", get(agent::ws_git_get).post(agent::ws_git_post))
        .route("/api/ws/{worker}/{slug}/attach", post(agent::ws_attach))
        .route("/api/workers", get(agent::workers_api))
        .route("/api/rdp/{worker}", get(rdp::rdp_ws))
        .route("/desktops", get(rdp::desktops_page))
        .route("/desktops/{worker}", get(rdp::desktop_page))
        .route("/desktops/{worker}/claude", get(rdp::claude_accounts).post(rdp::claude_account_action))
        .route("/desktops/{worker}/claude-update", post(rdp::claude_update))
        .route("/mfa", get(rdp::mfa_page).post(rdp::mfa_submit))
        .route("/settings/totp/start", post(rdp::totp_start))
        .route("/settings/totp/confirm", post(rdp::totp_confirm))
        .route("/settings/totp/disable", post(rdp::totp_disable))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_auth));

    let router = Router::new()
        .merge(protected)
        .route("/login", get(login_page).post(login))
        .route("/login/2fa", get(login_mfa_page).post(login_mfa))
        .route("/logout", post(logout))
        .route("/lang/{code}", get(set_lang))
        .route("/static/{*file}", get(static_file))
        .layer(middleware::from_fn(with_lang))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(app);

    let listener = tokio::net::TcpListener::bind(&store.cfg.bind).await?;
    tracing::info!("web UI listening on http://{}", store.cfg.bind);
    axum::serve(listener, router).await?;
    Ok(())
}

// ------------------------------------------------------------------- static

/// Version of the embedded static files (hash of their content), appended as ?v= to their URLs.
pub fn asset_version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for part in [
            include_bytes!("../../static/app.css").as_slice(),
            include_bytes!("../../static/app.js").as_slice(),
            include_bytes!("../../static/workspace.js").as_slice(),
            include_bytes!("../../static/rdp/desktop.js").as_slice(),
            include_bytes!("../../static/rdp/rdp_web.js").as_slice(),
            include_bytes!("../../static/rdp/rdp_web_bg.wasm").as_slice(),
        ] {
            h.update(part);
        }
        hex::encode(&h.finalize()[..6])
    })
}

async fn static_file(Path(file): Path<String>) -> Response {
    macro_rules! files {
        ($($name:literal => $mime:literal),* $(,)?) => {
            match file.as_str() {
                $( $name => Some(($mime, include_bytes!(concat!("../../static/", $name)).as_slice())), )*
                _ => None,
            }
        };
    }
    let found = files!(
        "app.css" => "text/css",
        "app.js" => "text/javascript",
        "workspace.js" => "text/javascript",
        "vendor/highlight.min.js" => "text/javascript",
        "vendor/glsl.min.js" => "text/javascript",
        "vendor/marked.min.js" => "text/javascript",
        "vendor/purify.min.js" => "text/javascript",
        "vendor/mermaid.min.js" => "text/javascript",
        // Browser RDP client, built from rust-rdp/web-client (see deploy/update-rdp-web.sh).
        "rdp/desktop.js" => "text/javascript",
        "rdp/rdp_web.js" => "text/javascript",
        "rdp/rdp_web_bg.wasm" => "application/wasm",
    );
    match found {
        // URLs carry ?v=<content hash>, so the browser may keep them for long.
        Some((mime, data)) => ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "public, max-age=31536000, immutable")], data).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

// ------------------------------------------------------------------- errors

pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        AppError(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let msg = format!("{:#}", self.0);
        let html = format!(
            "<!doctype html><meta charset=utf-8><link rel=stylesheet href=/static/app.css><main class=narrow><h1>{}</h1><p class=error>{}</p><p><a href=\"javascript:history.back()\">← {}</a></p></main>",
            t("common.error"),
            minijinja::HtmlEscape(&msg),
            t("common.back")
        );
        (StatusCode::BAD_REQUEST, Html(html)).into_response()
    }
}

pub(crate) type R<T = Response> = Result<T, AppError>;

impl App {
    pub(crate) fn page(&self, name: &str, ctx: minijinja::Value) -> R {
        let t = self.tpl.get_template(name)?;
        Ok(Html(t.render(ctx)?).into_response())
    }
}

pub(crate) fn back(to: impl AsRef<str>) -> R {
    Ok(Redirect::to(to.as_ref()).into_response())
}

// ----------------------------------------------------------------- language

const LANG_COOKIE: &str = "harnessr_lang";

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

/// Picks the UI language (cookie → Accept-Language → default) for the whole request.
async fn with_lang(req: Request, next: Next) -> Response {
    let h = req.headers();
    let lang = cookie(h, LANG_COOKIE)
        .and_then(|c| i18n::normalize(&c))
        .or_else(|| h.get(header::ACCEPT_LANGUAGE).and_then(|v| v.to_str().ok()).and_then(i18n::from_accept_language))
        .unwrap_or(i18n::DEFAULT);
    i18n::LANG.scope(lang, next.run(req)).await
}

async fn set_lang(Path(code): Path<String>, headers: HeaderMap) -> Response {
    let lang = i18n::normalize(&code).unwrap_or(i18n::DEFAULT);
    // Go back to the page we came from (same origin only).
    let back = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.splitn(4, '/').nth(3).map(|p| format!("/{p}")))
        .unwrap_or_else(|| "/".into());
    ([(header::SET_COOKIE, format!("{LANG_COOKIE}={lang}; Path=/; Max-Age=31536000; SameSite=Lax"))], Redirect::to(&back)).into_response()
}

// --------------------------------------------------------------------- auth

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    cookie(headers, COOKIE)
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ").map(|s| s.trim().to_string())
}

async fn require_auth(State(app): State<App>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if let Some(tok) = cookie_token(headers) {
        // Sessions opened without a second factor end once it is required for everyone.
        if app.store.mfa_required().await.unwrap_or(false) && !app.store.session_mfa_login(&tok).await.unwrap_or(false) {
            let _ = app.store.delete_session(&tok).await;
        } else if app.store.session_valid(&tok).await.unwrap_or(false) {
            return users::scope(users::Me::owner(), next.run(req)).await;
        }
        // Other users get only the routes their permissions allow (see users.rs).
        if let Ok(Some(v)) = app.store.session_viewer(&tok).await {
            return users::handle(app, v, req, next).await;
        }
    }
    if req.uri().path().starts_with("/api/") || req.uri().path().starts_with("/files/") {
        if let Some(tok) = bearer(headers) {
            if let Ok(Some(_)) = app.store.api_token_name(&tok).await {
                return users::scope(users::Me::owner(), next.run(req)).await;
            }
        }
        if req.uri().path().starts_with("/api/") {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
    }
    let next_url = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
    Redirect::to(&format!("/login?next={}", urlencode(&next_url))).into_response()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_./".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[derive(Deserialize)]
struct LoginQuery {
    next: Option<String>,
}

async fn login_page(State(app): State<App>, Query(q): Query<LoginQuery>) -> R {
    let has_password = app.store.setting("password_hash").await?.is_some();
    app.page("login.html", context! { next => q.next.unwrap_or_else(|| "/".into()), has_password, error => "" })
}

#[derive(Deserialize)]
struct LoginForm {
    /// Empty = the owner, otherwise a read-only user.
    #[serde(default)]
    name: String,
    password: String,
    next: Option<String>,
}

async fn login(State(app): State<App>, Form(f): Form<LoginForm>) -> R {
    // Constant-ish delay against brute force.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let name = f.name.trim();
    let viewer = if name.is_empty() { None } else { app.store.check_viewer(name, &f.password).await? };
    if viewer.is_none() && (!name.is_empty() || !app.store.check_password(&f.password).await?) {
        let error = t(if name.is_empty() { "login.wrong" } else { "login.wrong_viewer" });
        let has_password = app.store.setting("password_hash").await?.is_some();
        return app.page("login.html", context! { next => f.next, has_password, name, error });
    }
    let next = f.next.filter(|n| n.starts_with('/') && !n.starts_with("//")).unwrap_or_else(|| "/".into());
    let has_totp = app.store.account_totp(viewer).await?;
    if !has_totp && !app.store.mfa_required().await? {
        return session_response(&app, viewer, false, &next).await;
    }
    // The second factor comes on its own page; until then the browser holds only a short-lived pending login.
    let setup = if has_totp { None } else { Some(crate::store::Store::totp_new(if name.is_empty() { "owner" } else { name })?.0) };
    let pre = crate::store::random_token();
    let pending = PendingLogin {
        viewer,
        name: if name.is_empty() { "owner".into() } else { name.to_string() },
        next,
        setup,
        until: std::time::Instant::now() + std::time::Duration::from_secs(600),
        tries: 0,
    };
    {
        let mut all = app.pending_logins.lock().unwrap();
        all.retain(|_, p| p.until > std::time::Instant::now());
        all.insert(crate::store::sha256_hex(&pre), pending);
    }
    Ok(([(header::SET_COOKIE, format!("{PRE_COOKIE}={pre}; Path=/login; HttpOnly; SameSite=Lax; Max-Age=600{}", secure_attr(&app)))], Redirect::to("/login/2fa")).into_response())
}

fn secure_attr(app: &App) -> &'static str {
    if app.store.cfg.base_url.starts_with("https://") { "; Secure" } else { "" }
}

async fn session_response(app: &App, viewer: Option<i64>, mfa: bool, next: &str) -> R {
    let token = app.store.create_session(viewer, mfa).await?;
    if mfa && viewer.is_none() {
        // The owner just gave a code: remote desktops are unlocked as after /mfa.
        app.store.set_session_mfa(&token, rdp::MFA_MINUTES).await?;
    }
    let secure = secure_attr(app);
    let mut res = Redirect::to(next).into_response();
    let h = res.headers_mut();
    h.append(header::SET_COOKIE, format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000{secure}").parse()?);
    h.append(header::SET_COOKIE, format!("{PRE_COOKIE}=; Path=/login; Max-Age=0").parse()?);
    Ok(res)
}

fn pending_login(app: &App, headers: &HeaderMap) -> Option<(String, PendingLogin)> {
    let key = crate::store::sha256_hex(&cookie(headers, PRE_COOKIE)?);
    let p = app.pending_logins.lock().unwrap().get(&key).cloned()?;
    (p.until > std::time::Instant::now()).then_some((key, p))
}

async fn login_mfa_render(app: &App, p: &PendingLogin, error: &str) -> R {
    let (secret, qr) = match &p.setup {
        Some(s) => {
            let (secret, _, qr) = crate::store::Store::totp_show(s, &p.name)?;
            (secret, qr)
        }
        None => Default::default(),
    };
    app.page("login_mfa.html", context! { name => p.name, setup => p.setup.is_some(), secret, qr, error })
}

async fn login_mfa_page(State(app): State<App>, headers: HeaderMap) -> R {
    let Some((_, p)) = pending_login(&app, &headers) else { return back("/login") };
    login_mfa_render(&app, &p, "").await
}

#[derive(Deserialize)]
struct CodeOnly {
    code: String,
}

async fn login_mfa(State(app): State<App>, headers: HeaderMap, Form(f): Form<CodeOnly>) -> R {
    let Some((key, p)) = pending_login(&app, &headers) else { return back("/login") };
    let account = p.viewer.map(|id| format!("user:{id}")).unwrap_or_else(|| "owner".into());
    if let Err(e) = rdp::mfa_brake_for(&app, &account, false) {
        return login_mfa_render(&app, &p, &e).await;
    }
    let ok = match &p.setup {
        Some(secret) => app.store.account_totp_setup(p.viewer, secret, &f.code).await?,
        None => app.store.account_totp_verify(p.viewer, &f.code).await?,
    };
    if ok {
        app.pending_logins.lock().unwrap().remove(&key);
        tracing::info!("login with second factor: {}{}", p.name, if p.setup.is_some() { " (set up now)" } else { "" });
        return session_response(&app, p.viewer, true, &p.next).await;
    }
    tracing::warn!("wrong second-factor code at login: {}", p.name);
    let error = rdp::mfa_brake_for(&app, &account, true).err().unwrap_or_else(|| t("mfa.wrong"));
    // A pending login gets a few tries, then the password is asked again.
    let left = {
        let mut all = app.pending_logins.lock().unwrap();
        match all.get_mut(&key) {
            Some(x) if x.tries < 4 => {
                x.tries += 1;
                true
            }
            _ => {
                all.remove(&key);
                false
            }
        }
    };
    if !left {
        return back("/login");
    }
    login_mfa_render(&app, &p, &error).await
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> R {
    if let Some(t) = cookie_token(&headers) {
        app.store.delete_session(&t).await?;
    }
    Ok(([(header::SET_COOKIE, format!("{COOKIE}=; Path=/; Max-Age=0"))], Redirect::to("/login")).into_response())
}

// ---------------------------------------------------------------- multipart

/// A parsed multipart form: text fields and uploaded files.
struct Upload {
    fields: HashMap<String, Vec<String>>,
    files: Vec<(String, Vec<u8>)>,
}

impl Upload {
    fn get(&self, k: &str) -> String {
        self.fields.get(k).and_then(|v| v.first()).cloned().unwrap_or_default()
    }
    fn checked(&self, k: &str) -> bool {
        self.fields.contains_key(k)
    }
}

impl<S: Send + Sync> FromRequest<S> for Upload {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let mut mp = Multipart::from_request(req, state).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut fields: HashMap<String, Vec<String>> = HashMap::new();
        let mut files = Vec::new();
        while let Some(field) = mp.next_field().await.map_err(|e| anyhow::anyhow!("{e}"))? {
            let name = field.name().unwrap_or("").to_string();
            match field.file_name().map(String::from) {
                Some(fname) => {
                    let data = field.bytes().await.map_err(|e| anyhow::anyhow!("{e}"))?;
                    if !fname.is_empty() && !data.is_empty() {
                        files.push((fname, data.to_vec()));
                    }
                }
                None => {
                    let text = field.text().await.map_err(|e| anyhow::anyhow!("{e}"))?;
                    fields.entry(name).or_default().push(text);
                }
            }
        }
        Ok(Upload { fields, files })
    }
}

async fn save_files(app: &App, task_id: i64, event_id: Option<i64>, files: &[(String, Vec<u8>)], caption: &str) -> anyhow::Result<Vec<Attachment>> {
    let mut out = Vec::new();
    for (name, data) in files {
        out.push(app.store.save_attachment(task_id, event_id, name, data, caption, &human()).await?);
    }
    Ok(out)
}

fn parse_ids(s: &str) -> Vec<i64> {
    s.split(|c: char| c == ',' || c.is_whitespace()).filter_map(|x| x.trim().trim_start_matches('#').parse().ok()).collect()
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(|l| l.trim().trim_start_matches("- ").trim_start_matches("[ ]").trim().to_string()).filter(|l| !l.is_empty()).collect()
}

// -------------------------------------------------------------------- pages

/// The bell in the header: open questions and tasks to review, as an HTML fragment.
async fn notifications(State(app): State<App>) -> R {
    let me = users::me();
    // Only what this person can act on.
    let ids: HashMap<String, i64> = app.store.projects(true).await?.into_iter().map(|p| (p.slug, p.id)).collect();
    let can = |perm: &str, slug: &str| ids.get(slug).is_some_and(|id| me.can(perm, *id));
    let mut questions = app.store.open_questions().await?;
    questions.retain(|q| can("answer", &q.project_slug));
    let mut review = app.store.tasks(None, &["review".into()]).await?;
    review.retain(|t| me.can("review", t.project_id));
    let requests: Vec<_> = app
        .store
        .open_requests()
        .await?
        .into_iter()
        .filter(|r| can("agents", &r.project_slug))
        .map(|r| {
            let ev: serde_json::Value = serde_json::from_str(&r.data).unwrap_or_default();
            let tool = &ev["toolCall"];
            let what = match tool["rawInput"]["command"].as_str() {
                Some(c) => format!("$ {c}"),
                None => tool["title"].as_str().or(ev["message"].as_str()).unwrap_or("").to_string(),
            };
            json!({"r": r, "permission": ev["kind"] == "permission", "what": what, "options": ev["options"]})
        })
        .collect();
    app.page("notifications.html", context! { questions, review, requests })
}

async fn dashboard(State(app): State<App>) -> R {
    let me = users::me();
    if !me.owner {
        return users::home(&app, &me).await;
    }
    let s = &app.store;
    let projects = s.projects(true).await?;
    let active = s.tasks(None, &["in_progress".into()]).await?;
    let feed = s.feed(None, 25).await?;
    let workers = s.workers().await?;
    let sessions = s.live_agent_sessions(None).await?;
    app.page("dashboard.html", context! { projects, active, feed, workers, sessions })
}

#[derive(Deserialize)]
struct ProjectForm {
    slug: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    repo_url: String,
    archived: Option<String>,
}

async fn create_project(State(app): State<App>, Form(f): Form<ProjectForm>) -> R {
    let p = app.store.create_project(&f.slug, &f.name, &f.description, &f.repo_url, &human()).await?;
    back(format!("/p/{}", p.slug))
}

async fn edit_project(State(app): State<App>, Path(slug): Path<String>, Form(f): Form<ProjectForm>) -> R {
    let p = app.store.project(&slug).await?;
    app.store.update_project(p.id, &f.name, &f.description, &f.repo_url, f.archived.is_some()).await?;
    back(format!("/p/{slug}"))
}

#[derive(Deserialize)]
struct DeleteProjectForm {
    #[serde(default)]
    confirm: String,
}

async fn delete_project(State(app): State<App>, Path(slug): Path<String>, Form(f): Form<DeleteProjectForm>) -> R {
    let p = app.store.project(&slug).await?;
    if f.confirm.trim() != p.slug {
        return Err(anyhow::anyhow!("{}", t("board.delete_mismatch")).into());
    }
    app.store.delete_project(p.id).await?;
    back("/")
}

#[derive(Deserialize)]
struct BoardQuery {
    all_done: Option<String>,
}

/// Columns of a board (only the latest finished tasks unless `all_done`), number of finished tasks and of all not cancelled.
fn board_columns(tasks: &[TaskListItem], all_done: bool) -> (Vec<serde_json::Value>, usize, usize) {
    let mut columns = Vec::new();
    for st in ["todo", "in_progress", "blocked", "review", "done"] {
        let mut items: Vec<&TaskListItem> = tasks.iter().filter(|t| t.status == st).collect();
        let total = items.len();
        if st == "done" {
            items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            if !all_done {
                items.truncate(15);
            }
        }
        columns.push(json!({"status": st, "label": t(&format!("st.{st}")), "tasks": items, "total": total}));
    }
    let done = tasks.iter().filter(|t| t.status == "done").count();
    let counted = tasks.iter().filter(|t| t.status != "cancelled").count();
    (columns, done, counted)
}

async fn board(State(app): State<App>, Path(slug): Path<String>, Query(q): Query<BoardQuery>) -> R {
    let s = &app.store;
    let project = s.project(&slug).await?;
    let tasks = s.tasks(Some(project.id), &[]).await?;
    let (columns, done, counted) = board_columns(&tasks, q.all_done.is_some());
    let cancelled = tasks.iter().filter(|t| t.status == "cancelled").count();
    let handoffs = s.handoffs(project.id, 1).await?;
    let open: Vec<&TaskListItem> = tasks.iter().filter(|t| t.status != "done" && t.status != "cancelled").collect();
    // Agents, machines and handoffs only for whom may work with agents here.
    let me = users::me();
    let agents = me.can("agents", project.id);
    let sessions = if agents { s.agent_sessions(Some(project.id), None, 8).await? } else { vec![] };
    let start = if agents { agent::start_form_ctx(&app, &project.slug, None).await? } else { json!({"workers": []}) };
    let machines = if me.owner { machines_ctx(&app, &project).await? } else { vec![] };
    let takers = if agents { app.hub.takers(project.id).await? } else { Default::default() };
    let handoff = if agents { handoffs.into_iter().next() } else { None };
    app.page(
        "board.html",
        context! { project, columns, cancelled, handoff, open_tasks => open, done, counted, all_done => q.all_done.is_some(),
                   sessions, start, machines, takers },
    )
}

/// Every known machine with this project's checkout path, or a suggested path to add it.
async fn machines_ctx(app: &App, project: &Project) -> anyhow::Result<Vec<serde_json::Value>> {
    let folder = {
        let k = crate::repo_key(&project.repo_url);
        let last = k.rsplit('/').next().unwrap_or("").to_string();
        if last.is_empty() { project.slug.clone() } else { last }
    };
    let mut out = Vec::new();
    for w in app.store.workers().await? {
        let projects: Vec<serde_json::Value> = serde_json::from_str(&w.projects).unwrap_or_default();
        let path = projects.iter().find(|p| p["slug"] == project.slug.as_str()).and_then(|p| p["path"].as_str()).map(String::from);
        let online = app.hub.is_online(&w.name);
        let (home, user) = app.hub.worker_account(&w.name).unwrap_or_default();
        let suggest = if home.is_empty() { format!("~/git/{folder}") } else { format!("{}/git/{folder}", home.trim_end_matches('/')) };
        let job = app.machine_jobs.lock().unwrap().get(&format!("{}/{}", project.slug, w.name)).cloned();
        out.push(json!({"name": w.name, "hostname": w.hostname, "online": online, "path": path, "user": user, "suggest": suggest, "job": job}));
    }
    Ok(out)
}

#[derive(Deserialize)]
struct MachineAdd {
    worker: String,
    path: String,
}

/// Starts joining / cloning the project on a machine; the browser polls `machine_job` (a clone can take minutes).
async fn machine_add(State(app): State<App>, Path(slug): Path<String>, Json(b): Json<MachineAdd>) -> R {
    let project = app.store.project(&slug).await?;
    if !app.hub.is_online(&b.worker) {
        return Err(anyhow::anyhow!("{}", t("mach.offline")).into());
    }
    let key = format!("{slug}/{}", b.worker);
    {
        let mut jobs = app.machine_jobs.lock().unwrap();
        if jobs.get(&key).is_some_and(|j| j["state"] == "running") {
            return Ok(Json(jobs[&key].clone()).into_response());
        }
        jobs.insert(key.clone(), json!({"state": "running", "path": b.path}));
    }
    let a = app.clone();
    tokio::spawn(async move {
        let params = json!({"slug": project.slug, "path": b.path, "repo_url": project.repo_url});
        let res = a.hub.request(&b.worker, "project.add", params, std::time::Duration::from_secs(30 * 60)).await;
        let job = match res {
            Ok(v) => {
                let _ = a.store.event(Some(project.id), None, "comment", &crate::store::human(),
                    &format!("{} {}: {}", t("mach.added_event"), b.worker, v["root"].as_str().unwrap_or(&b.path)), json!({})).await;
                json!({"state": "ok", "output": v["output"]})
            }
            Err(e) => json!({"state": "error", "output": format!("{e:#}")}),
        };
        a.machine_jobs.lock().unwrap().insert(key, job);
    });
    Ok(Json(json!({"state": "running"})).into_response())
}

async fn machine_job(State(app): State<App>, Path((slug, worker)): Path<(String, String)>) -> R {
    let job = app.machine_jobs.lock().unwrap().get(&format!("{slug}/{worker}")).cloned().unwrap_or(json!({"state": "none"}));
    Ok(Json(job).into_response())
}

async fn create_task(State(app): State<App>, Path(slug): Path<String>, up: Upload) -> R {
    let s = &app.store;
    let project = s.project(&slug).await?;
    let task = s
        .create_task(
            &project,
            NewTask {
                title: up.get("title"),
                description: up.get("description"),
                priority: up.get("priority").parse().ok(),
                needs_review: Some(up.checked("needs_review")),
                auto: Some(up.checked("auto")),
                criteria: lines(&up.get("criteria")),
                depends_on: parse_ids(&up.get("depends_on")),
            },
            &human(),
        )
        .await?;
    if !up.files.is_empty() {
        let ev = s.event(Some(project.id), Some(task.id), "comment", &human(), &t("task.files_for_task"), json!({})).await?;
        save_files(&app, task.id, Some(ev), &up.files, "").await?;
    }
    back(format!("/p/{}", project.slug))
}

async fn task_page(State(app): State<App>, Path(id): Path<i64>) -> R {
    let s = &app.store;
    s.expire_leases().await?;
    let task = s.task(id).await?;
    let project = s.project_by_id(task.project_id).await?;
    let criteria = s.criteria(id).await?;
    let me = users::me();
    let agents = me.can("agents", project.id);
    // Links to tasks of other projects would give away their names.
    let mut deps = s.deps(id).await?;
    let mut blocks = s.dependents(id).await?;
    if !me.owner {
        let readable: std::collections::HashSet<i64> = s.projects(true).await?.into_iter().filter(|p| me.reads(p.id)).map(|p| p.id).collect();
        let mut keep = Vec::new();
        for d in deps {
            if readable.contains(&s.task(d.id).await?.project_id) {
                keep.push(d);
            }
        }
        deps = keep;
        let mut keep = Vec::new();
        for d in blocks {
            if readable.contains(&s.task(d.id).await?.project_id) {
                keep.push(d);
            }
        }
        blocks = keep;
    }
    let questions = s.task_questions(id).await?;
    let attachments = s.attachments(id).await?;
    let events = s.task_events(id).await?;
    // Attachments grouped under the timeline event they were posted with.
    let timeline: Vec<_> = events
        .iter()
        .filter(|e| agents || users::shown(e))
        .map(|e| {
            let files: Vec<&Attachment> = attachments.iter().filter(|a| a.event_id == Some(e.id)).collect();
            json!({"event": e, "files": files})
        })
        .collect();
    let loose: Vec<&Attachment> = attachments.iter().filter(|a| a.event_id.is_none()).collect();
    let open_questions: Vec<&Question> = questions.iter().filter(|q| q.answer.is_none()).collect();
    let done_criteria = criteria.iter().filter(|c| c.done).count();
    let sessions = if agents { s.agent_sessions(None, Some(id), 10).await? } else { vec![] };
    let start = if agents { agent::start_form_ctx(&app, &project.slug, Some(&task)).await? } else { json!({"workers": []}) };
    let files_url = agent::files_url(&project.slug, &sessions);
    let takers = if task.is_free() && agents { Some(app.hub.takers(project.id).await?) } else { None };
    app.page(
        "task.html",
        context! { task, project, criteria, done_criteria, deps, blocks, open_questions, attachments, timeline, loose,
                   statuses => STATUSES, branch_hint => crate::mcp::branch_name(id, ""), sessions, start, files_url, takers },
    )
}

async fn task_comment(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    let s = &app.store;
    let task = s.task(id).await?;
    let body = up.get("body");
    if body.trim().is_empty() && up.files.is_empty() {
        return back(format!("/t/{id}"));
    }
    let ev = s.event(Some(task.project_id), Some(id), "comment", &human(), &body, json!({})).await?;
    save_files(&app, id, Some(ev), &up.files, "").await?;
    let mut note = body.trim().to_string();
    if !up.files.is_empty() {
        note.push_str(&format!("\n({} file(s) attached to the comment: see get_task / view_attachment)", up.files.len()));
    }
    let hub = app.hub.clone();
    let who = human();
    tokio::spawn(async move { hub.on_task_comment(&task, &who, &note).await });
    back(format!("/t/{id}#e{ev}"))
}

/// Images / files added from the "Images" section of the task page (no comment text).
async fn task_files(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    let task = app.store.task(id).await?;
    if up.files.is_empty() {
        return back(format!("/t/{id}#images"));
    }
    let ev = app.store.event(Some(task.project_id), Some(id), "comment", &human(), &t("task.files_added"), json!({})).await?;
    save_files(&app, id, Some(ev), &up.files, "").await?;
    back(format!("/t/{id}#images"))
}

#[derive(Deserialize)]
struct AutopilotForm {
    on: Option<String>,
    max: Option<i64>,
}

async fn autopilot_set(State(app): State<App>, Path(slug): Path<String>, Form(f): Form<AutopilotForm>) -> R {
    let p = app.store.project(&slug).await?;
    let on = f.on.is_some();
    app.store.set_autopilot(p.id, on, f.max.unwrap_or(p.autopilot_max)).await?;
    let text = if on { format!("{} (max {})", t("auto.on_event"), f.max.unwrap_or(p.autopilot_max)) } else { t("auto.off_event") };
    app.store.event(Some(p.id), None, "comment", &human(), &text, json!({"autopilot": on})).await?;
    if on {
        app.hub.autopilot_kick();
    }
    back(format!("/p/{slug}"))
}

async fn task_delete(State(app): State<App>, Path(id): Path<i64>) -> R {
    let task = app.store.delete_task(id, &human()).await?;
    let project = app.store.project_by_id(task.project_id).await?;
    back(format!("/p/{}", project.slug))
}

async fn task_file_delete(State(app): State<App>, Path((id, aid)): Path<(i64, i64)>, Query(q): Query<HashMap<String, String>>) -> R {
    app.store.delete_attachment(id, aid, &human()).await?;
    // Deleted in the timeline: stay at that entry.
    let at = q.get("event").and_then(|e| e.parse::<i64>().ok()).map_or("images".to_string(), |e| format!("e{e}"));
    back(format!("/t/{id}#{at}"))
}

#[derive(Deserialize)]
struct StatusForm {
    status: String,
    #[serde(default)]
    note: String,
}

async fn task_status(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<StatusForm>) -> R {
    let was = app.store.task(id).await?.status;
    app.store.set_status(id, &f.status, &human(), &f.note).await?;
    if was == "review" && f.status == "done" {
        app.hub.merge_approved(id).await?;
    }
    back(format!("/t/{id}"))
}

async fn task_review(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    let approve = up.get("decision") == "approve";
    let comment = up.get("comment");
    if !approve && comment.trim().is_empty() && up.files.is_empty() {
        return Err(anyhow::anyhow!(t("err.changes_need_comment")).into());
    }
    let (_, ev) = app.store.review(id, approve, &comment).await?;
    save_files(&app, id, Some(ev), &up.files, "").await?;
    if approve && up.checked("merge") {
        app.hub.merge_approved(id).await?;
    }
    if !approve {
        let hub = app.hub.clone();
        let files = up.files.len();
        // A new task does not inherit the language of the request.
        let lang = i18n::current();
        tokio::spawn(i18n::LANG.scope(lang, async move { hub.rework_requested(id, &comment, files).await }));
    }
    back(format!("/t/{id}"))
}

/// "Merge and push" on a finished task.
async fn task_merge(State(app): State<App>, Path(id): Path<i64>) -> R {
    app.hub.merge_approved(id).await?;
    back(format!("/t/{id}"))
}

#[derive(Deserialize)]
struct AnswerForm {
    question_id: i64,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    choice: String,
}

async fn task_answer(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<AnswerForm>) -> R {
    let q = app.store.question(f.question_id).await?;
    if q.task_id != id {
        return Err(anyhow::anyhow!("question does not belong to this task").into());
    }
    let answer = if f.choice.trim().is_empty() { f.answer.trim() } else { f.choice.trim() };
    if answer.is_empty() {
        return back(format!("/t/{id}"));
    }
    app.store.answer(f.question_id, answer).await?;
    app.hub.on_answer(id, &q.question, answer).await;
    back(format!("/t/{id}"))
}

async fn task_edit(State(app): State<App>, Path(id): Path<i64>, up: Upload) -> R {
    let s = &app.store;
    let cur_deps: Vec<i64> = s.deps(id).await?.into_iter().map(|d| d.id).collect();
    let want = parse_ids(&up.get("depends_on"));
    s.update_task(
        id,
        TaskPatch {
            title: Some(up.get("title")),
            description: Some(up.get("description")),
            priority: up.get("priority").parse().ok(),
            needs_review: Some(up.checked("needs_review")),
            auto: Some(up.checked("auto")),
            branch: Some(up.get("branch")),
            pr_url: Some(up.get("pr_url")),
            add_criteria: vec![],
            add_depends_on: want.iter().filter(|d| !cur_deps.contains(d)).copied().collect(),
            remove_depends_on: cur_deps.iter().filter(|d| !want.contains(d)).copied().collect(),
        },
        &human(),
    )
    .await?;
    if !up.files.is_empty() {
        let task = s.task(id).await?;
        let ev = s.event(Some(task.project_id), Some(id), "comment", &human(), &t("task.files_added"), json!({})).await?;
        save_files(&app, id, Some(ev), &up.files, "").await?;
    }
    back(format!("/t/{id}"))
}

#[derive(Deserialize)]
struct CriterionForm {
    text: String,
}

async fn criterion_add(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<CriterionForm>) -> R {
    for l in lines(&f.text) {
        app.store.add_criterion(id, &l).await?;
    }
    back(format!("/t/{id}"))
}

async fn criterion_toggle(State(app): State<App>, Path((id, cid)): Path<(i64, i64)>) -> R {
    let c = app.store.criteria(id).await?.into_iter().find(|c| c.id == cid).ok_or_else(|| anyhow::anyhow!("no such criterion"))?;
    app.store.set_criterion(id, cid, !c.done, &human()).await?;
    back(format!("/t/{id}"))
}

async fn criterion_delete(State(app): State<App>, Path((id, cid)): Path<(i64, i64)>) -> R {
    app.store.delete_criterion(id, cid).await?;
    back(format!("/t/{id}"))
}

async fn file(State(app): State<App>, Path(id): Path<i64>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap) -> R {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let a = app.store.attachment(id).await?;
    let kind = if q.contains_key("thumb") { Some(("thumb", 800)) } else if q.contains_key("view") { Some(("view", 1920)) } else { None };
    if let (Some((kind, px)), true) = (kind, a.mime.starts_with("image/") && a.mime != "image/svg+xml") {
        if let Some(r) = thumb(&app, &a, kind, px).await {
            return Ok(r);
        }
    }
    let mut f = tokio::fs::File::open(app.store.attachment_path(&a)).await?;
    let size = f.metadata().await?.len();
    // SVG and HTML could run scripts on our origin: serve them as downloads.
    let shown = a.mime.starts_with("image/") && a.mime != "image/svg+xml"
        || a.mime.starts_with("video/")
        || a.mime.starts_with("audio/")
        || a.mime == "application/pdf"
        || a.mime.starts_with("text/plain");
    let inline = shown && !q.contains_key("dl");
    // Plain ASCII name for old clients, the real one (diacritics) percent-encoded.
    let ascii: String = a.filename.chars().map(|c| if c.is_ascii_graphic() && !"\"\\".contains(c) || c == ' ' { c } else { '_' }).collect();
    let utf8: String = a.filename.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let disp = format!("{}; filename=\"{ascii}\"; filename*=UTF-8''{utf8}", if inline { "inline" } else { "attachment" });
    let res = Response::builder()
        .header(header::CONTENT_TYPE, &a.mime)
        .header(header::CONTENT_DISPOSITION, disp)
        // Attachment ids are never reused and files never change: cache for good.
        .header(header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .header(header::ACCEPT_RANGES, "bytes")
        .header("X-Content-Type-Options", "nosniff");
    // Players need ranges to seek (and Safari to play at all).
    let (res, start, len) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| byte_range(v, size)) {
        Some(Ok((start, end))) => {
            let res = res.status(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            (res, start, end - start + 1)
        }
        Some(Err(())) => {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())?)
        }
        None => (res, 0, size),
    };
    f.seek(std::io::SeekFrom::Start(start)).await?;
    // Stream it: videos are too big to load into memory for every request.
    let body = futures_util::stream::try_unfold(f.take(len), |mut f| async move {
        let mut buf = vec![0; 64 * 1024];
        let n = f.read(&mut buf).await?;
        buf.truncate(n);
        Ok::<_, std::io::Error>((n > 0).then_some((buf, f)))
    });
    Ok(res.header(header::CONTENT_LENGTH, len).body(Body::from_stream(body))?)
}

/// Names and sizes of attachments an agent refers to ("príloha #1234"): `?ids=1,2,3`.
/// Users get only attachments of tasks in their projects.
pub(crate) async fn attachments_info(app: &App, q: &HashMap<String, String>) -> R {
    let me = users::me();
    let mut out = Vec::new();
    for id in q.get("ids").map(String::as_str).unwrap_or("").split(',').filter_map(|s| s.trim().parse::<i64>().ok()).take(50) {
        let Ok(a) = app.store.attachment(id).await else { continue };
        if !me.owner {
            let Some(t) = a.task_id else { continue };
            match app.store.task(t).await {
                Ok(t) if me.reads(t.project_id) => {}
                _ => continue,
            }
        }
        out.push(serde_json::json!({"id": a.id, "filename": a.filename, "size": a.size, "mime": a.mime, "task_id": a.task_id, "md": is_markdown(&a)}));
    }
    Ok(axum::Json(out).into_response())
}

/// Is this attachment a Markdown document (shown rendered on its own page)?
pub(crate) fn is_markdown(a: &crate::model::Attachment) -> bool {
    let f = a.filename.to_lowercase();
    a.mime == "text/markdown" || f.ends_with(".md") || f.ends_with(".markdown")
}

/// A Markdown attachment rendered (with Mermaid diagrams); pictures it names by file name come from the same task.
pub(crate) async fn md_view(app: &App, id: i64) -> R {
    let a = app.store.attachment(id).await?;
    if !is_markdown(&a) || a.size > 5 * 1024 * 1024 {
        return Ok(Redirect::to(&format!("/files/{id}")).into_response());
    }
    let text = String::from_utf8_lossy(&tokio::fs::read(app.store.attachment_path(&a)).await?).into_owned();
    let (task, files) = match a.task_id {
        Some(t) => (Some(app.store.task(t).await?), app.store.attachments(t).await?),
        None => (None, vec![]),
    };
    let files: std::collections::HashMap<String, i64> = files.iter().map(|f| (f.filename.clone(), f.id)).collect();
    let data = serde_json::json!({"text": text, "files": files}).to_string().replace("</", "<\\/");
    app.page("md_view.html", context! { a, task, data })
}

/// Serves the cached preview of an image, making it first. None = use the original.
async fn thumb(app: &App, a: &crate::model::Attachment, kind: &str, px: u32) -> Option<Response> {
    let path = app.store.thumb_path(a, kind);
    let data = match tokio::fs::read(&path).await {
        Ok(d) => d,
        Err(_) => {
            let orig = app.store.attachment_path(a);
            let made = tokio::task::spawn_blocking(move || std::fs::read(orig).ok().map(|b| crate::images::thumbnail(&b, px))).await.ok()??;
            // None = the original is small already (or not decodable): remember that with an empty file.
            let data = made.map(|m| m.0).unwrap_or_default();
            let _ = tokio::fs::write(&path, &data).await;
            data
        }
    };
    if data.is_empty() {
        return None;
    }
    let mime = if data.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" };
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(data))
        .ok()
}

/// First and last byte of a single `Range: bytes=…`. None = ignore the header and send everything, Err = out of bounds.
fn byte_range(v: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let (from, to) = v.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if from.is_empty() {
        let n: u64 = to.parse().ok()?;
        if n == 0 {
            return Some(Err(()));
        }
        (size.saturating_sub(n), size.saturating_sub(1))
    } else {
        let start: u64 = from.parse().ok()?;
        let end = if to.is_empty() { u64::MAX } else { to.parse().ok()? };
        if end < start {
            return None;
        }
        (start, end.min(size.saturating_sub(1)))
    };
    Some(if start < size { Ok((start, end)) } else { Err(()) })
}

#[cfg(test)]
mod tests {
    use super::byte_range;

    #[test]
    fn byte_ranges() {
        assert_eq!(byte_range("bytes=0-", 100), Some(Ok((0, 99))));
        assert_eq!(byte_range("bytes=10-19", 100), Some(Ok((10, 19))));
        assert_eq!(byte_range("bytes=90-500", 100), Some(Ok((90, 99))));
        assert_eq!(byte_range("bytes=-10", 100), Some(Ok((90, 99))));
        assert_eq!(byte_range("bytes=100-", 100), Some(Err(())));
        assert_eq!(byte_range("bytes=0-", 0), Some(Err(())));
        assert_eq!(byte_range("bytes=0-1,5-6", 100), None);
        assert_eq!(byte_range("bytes=9-3", 100), None);
    }
}

// ------------------------------------------------------------------- memory

#[derive(Deserialize)]
struct MemoryQuery {
    q: Option<String>,
    kind: Option<String>,
    inactive: Option<String>,
}

async fn memory_page(app: &App, project: Option<Project>, q: MemoryQuery) -> R {
    let s = &app.store;
    let pid = project.as_ref().map(|p| p.id);
    let query = q.q.clone().unwrap_or_default();
    let kind = q.kind.clone().filter(|k| !k.is_empty());
    let mut items = if query.trim().is_empty() && kind.is_none() {
        s.memories(pid, project.is_some(), q.inactive.is_some()).await?
    } else {
        s.search_memory(pid, &query, kind.as_deref()).await?
    };
    if q.inactive.is_none() {
        items.retain(|m| m.status == "active");
    }
    // Users see the project's own memory, not the global one (it is about all projects).
    if !users::me().owner {
        items.retain(|m| m.project_id.is_some() && m.project_id == pid);
    }
    app.page(
        "memory.html",
        context! { project, items, q => query, kind, inactive => q.inactive.is_some(), kinds => MEMORY_KINDS },
    )
}

async fn project_memory(State(app): State<App>, Path(slug): Path<String>, Query(q): Query<MemoryQuery>) -> R {
    let p = app.store.project(&slug).await?;
    memory_page(&app, Some(p), q).await
}

async fn global_memory(State(app): State<App>, Query(q): Query<MemoryQuery>) -> R {
    memory_page(&app, None, q).await
}

#[derive(Deserialize)]
struct MemoryForm {
    kind: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    supersedes: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

async fn add_project_memory(State(app): State<App>, Path(slug): Path<String>, Form(f): Form<MemoryForm>) -> R {
    let p = app.store.project(&slug).await?;
    let owner = users::me().owner;
    let pid = if f.scope.as_deref() == Some("global") && owner { None } else { Some(p.id) };
    let mut sup: Option<i64> = f.supersedes.as_deref().and_then(|s| s.trim().trim_start_matches('#').parse().ok());
    // A user may replace only memory of this project.
    if let (false, Some(id)) = (owner, sup) {
        if app.store.memory(id).await.ok().and_then(|m| m.project_id) != Some(p.id) {
            sup = None;
        }
    }
    app.store.add_memory(pid, &f.kind, &f.title, &f.body, &f.tags, &human(), sup).await?;
    back(format!("/p/{slug}/memory"))
}

async fn add_global_memory(State(app): State<App>, Form(f): Form<MemoryForm>) -> R {
    let sup = f.supersedes.as_deref().and_then(|s| s.trim().trim_start_matches('#').parse().ok());
    app.store.add_memory(None, &f.kind, &f.title, &f.body, &f.tags, &human(), sup).await?;
    back("/memory")
}

async fn memory_edit(State(app): State<App>, Path(id): Path<i64>) -> R {
    let m = app.store.memory(id).await?;
    let project = match m.project_id {
        Some(pid) => Some(app.store.project_by_id(pid).await?),
        None => None,
    };
    app.page("memory_edit.html", context! { m, project, kinds => MEMORY_KINDS })
}

async fn memory_save(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<MemoryForm>) -> R {
    let m = app.store.update_memory(id, &f.title, &f.body, &f.tags, f.status.as_deref().unwrap_or("active"), &human()).await?;
    memory_list(&app, &m).await
}

async fn memory_delete(State(app): State<App>, Path(id): Path<i64>) -> R {
    let m = app.store.delete_memory(id, &human()).await?;
    memory_list(&app, &m).await
}

/// Back to the list a memory is (or was) in.
async fn memory_list(app: &App, m: &crate::model::Memory) -> R {
    match m.project_id {
        Some(pid) => back(format!("/p/{}/memory", app.store.project_by_id(pid).await?.slug)),
        None => back("/memory"),
    }
}

// ------------------------------------------------------------ activity etc.

#[derive(Deserialize)]
struct ActivityQuery {
    project: Option<String>,
}

async fn activity(State(app): State<App>, Query(q): Query<ActivityQuery>) -> R {
    let project = match q.project.filter(|p| !p.is_empty()) {
        Some(slug) => Some(app.store.project(&slug).await?),
        None => None,
    };
    let feed = app.store.feed(project.as_ref().map(|p| p.id), 300).await?;
    app.page("activity.html", context! { feed, project })
}

async fn settings(State(app): State<App>) -> R {
    settings_render(&app, "", None).await
}

/// Settings page; `totp_error` is shown next to the second-factor form.
pub(crate) async fn settings_render(app: &App, new_token: &str, totp_error: Option<String>) -> R {
    let tokens = app.store.api_tokens().await?;
    let cfg = &app.store.cfg;
    let totp_on = app.store.totp_enabled().await?;
    let pending = if totp_on { None } else { app.store.totp_pending().await? };
    let (totp_secret, totp_qr) = pending.map(|(s, _, q)| (s, q)).unwrap_or_default();
    app.page(
        "settings.html",
        context! { tokens, ssh => cfg.ssh_command, base_url => cfg.base_url, new_token,
                   ntfy => cfg.notify.ntfy_url.is_some(), telegram => cfg.notify.telegram_bot_token.is_some(),
                   totp_on, totp_secret, totp_qr, totp_error },
    )
}

#[derive(Deserialize)]
struct PasswordForm {
    current: String,
    new: String,
}

async fn change_password(State(app): State<App>, Form(f): Form<PasswordForm>) -> R {
    if !app.store.check_password(&f.current).await? {
        return Err(anyhow::anyhow!(t("err.wrong_current_password")).into());
    }
    app.store.set_password(&f.new).await?;
    back("/login")
}

#[derive(Deserialize)]
struct TokenForm {
    name: String,
}

async fn create_token(State(app): State<App>, Form(f): Form<TokenForm>) -> R {
    let token = app.store.create_api_token(f.name.trim()).await?;
    settings_render(&app, &token, None).await
}

async fn revoke_token(State(app): State<App>, Path(id): Path<i64>) -> R {
    app.store.revoke_api_token(id).await?;
    back("/settings")
}

#[derive(Deserialize)]
struct MoveBody {
    status: Option<String>,
    /// Place the task right before this one; null = end of the column.
    before: Option<i64>,
}

/// Drag & drop on the board.
async fn api_move(State(app): State<App>, Path(id): Path<i64>, Json(b): Json<MoveBody>) -> R {
    let was = app.store.task(id).await?.status;
    let t = app.store.move_task(id, b.status.as_deref(), b.before, &human()).await?;
    if was == "review" && t.status == "done" {
        app.hub.merge_approved(id).await?;
    }
    Ok(Json(json!({"id": t.id, "status": t.status, "rank": t.rank})).into_response())
}

/// ✕ on a finished card of the board.
async fn api_delete(State(app): State<App>, Path(id): Path<i64>) -> R {
    if !app.store.delete_finished_task(id, &human()).await? {
        return Err(anyhow::anyhow!(t("err.delete_busy")).into());
    }
    Ok(Json(json!({"deleted": id})).into_response())
}

#[derive(Deserialize)]
struct ShiftForm {
    direction: String,
}

async fn task_shift(State(app): State<App>, Path(id): Path<i64>, Form(f): Form<ShiftForm>) -> R {
    app.store.shift_task(id, &f.direction, &human()).await?;
    back(format!("/t/{id}"))
}

async fn sort_by_priority(State(app): State<App>, Path(slug): Path<String>) -> R {
    let p = app.store.project(&slug).await?;
    app.store.sort_todo_by_priority(p.id).await?;
    back(format!("/p/{slug}"))
}

#[derive(Deserialize)]
struct ChangesQuery {
    task: Option<i64>,
    project: Option<String>,
}

async fn changes(State(app): State<App>, Query(q): Query<ChangesQuery>) -> R {
    let me = users::me();
    if me.owner {
        return Ok(Json(json!({"last": app.store.change_marker(q.task, q.project.as_deref()).await?})).into_response());
    }
    // Markers are hashed for users: they contain ids of agent sessions.
    let mut mark = String::new();
    if let Some(id) = q.task {
        if !me.reads(app.store.task(id).await?.project_id) {
            return Ok(users::denied(&app));
        }
        mark = app.store.change_marker(Some(id), None).await?;
    } else if let Some(slug) = q.project {
        if !me.reads(app.store.project(&slug).await?.id) {
            return Ok(users::denied(&app));
        }
        mark = app.store.change_marker(None, Some(&slug)).await?;
    } else {
        for p in app.store.projects(true).await?.iter().filter(|p| me.reads(p.id)) {
            mark += &app.store.change_marker(None, Some(&p.slug)).await?;
        }
    }
    Ok(Json(json!({"last": crate::store::sha256_hex(&mark)})).into_response())
}

/// POST /api/tasks/{id}/attachments  (multipart: file(s), caption, author)
async fn api_upload(State(app): State<App>, Path(id): Path<i64>, headers: HeaderMap, up: Upload) -> R {
    let s = &app.store;
    let task = s.task(id).await?;
    let author = match bearer(&headers) {
        Some(t) => s.api_token_name(&t).await?.unwrap_or_else(|| human()),
        None => human(),
    };
    let author = if up.get("author").is_empty() { author } else { up.get("author") };
    let caption = up.get("caption");
    let names: Vec<&str> = up.files.iter().map(|(n, _)| n.as_str()).collect();
    let ev = s
        .event(Some(task.project_id), Some(id), "comment", &author, &if caption.is_empty() { format!("Uploaded {}", names.join(", ")) } else { caption.clone() }, json!({}))
        .await?;
    let mut ids = Vec::new();
    for (name, data) in &up.files {
        ids.push(s.save_attachment(id, Some(ev), name, data, &caption, &author).await?.id);
    }
    Ok(Json(json!({"attachments": ids})).into_response())
}
