use chrono::{NaiveDateTime, Utc};
use minijinja::{Environment, Value};
use pulldown_cmark::{html, Event, Options, Parser};

use crate::config::Config;
use crate::i18n::{self, t};

pub fn environment(cfg: &Config) -> Environment<'static> {
    let mut env = Environment::new();
    macro_rules! tpl {
        ($($name:literal),*) => { $( env.add_template($name, include_str!(concat!("../../templates/", $name))).expect($name); )* };
    }
    tpl!(
        "base.html",
        "macros.html",
        "login.html",
        "dashboard.html",
        "board.html",
        "task.html",
        "memory.html",
        "memory_edit.html",
        "activity.html",
        "settings.html", "storage.html", "notifications.html",
        "desktops.html",
        "desktop.html",
        "mfa.html",
        "feed.html",
        "workspace.html",
        "user_home.html", "denied.html", "md_view.html", "users.html", "login_mfa.html", "account.html"
    );
    env.add_global("base_url", cfg.base_url.clone());
    env.add_global("asset_v", super::asset_version());
    env.add_global("ssh_command", cfg.ssh_command.clone());
    env.add_function("t", |key: String, kwargs: minijinja::value::Kwargs| -> Result<String, minijinja::Error> {
        let mut out = t(&key);
        for k in kwargs.args() {
            let v: Value = kwargs.get(k)?;
            out = out.replace(&format!("{{{k}}}"), &v.to_string());
        }
        Ok(out)
    });
    env.add_function("lang", || i18n::current().to_string());
    // The person viewing: owner or a user with permissions per project (see users.rs).
    env.add_function("is_owner", || super::users::me().owner);
    env.add_function("can", |perm: String, project: i64| super::users::me().can(&perm, project));
    env.add_function("actor", || super::users::me().actor());
    env.add_global("langs", Value::from_serialize(i18n::LANGS));
    env.add_filter("markdown", |s: String| Value::from_safe_string(markdown(&s)));
    env.add_filter("truncate", |s: String, n: Option<usize>| {
        let n = n.unwrap_or(80);
        if s.chars().count() <= n { s } else { format!("{}…", s.chars().take(n).collect::<String>().trim_end()) }
    });
    env.add_filter("ago", |s: Option<String>| s.map(|s| ago(&s)).unwrap_or_default());
    env.add_filter("status_label", |s: String| t(&format!("st.{s}")));
    env.add_filter("filesize", |n: i64| filesize(n));
    env.add_filter("duration", |n: i64| duration(n));
    env.add_filter("prio", |n: i64| t(&format!("prio.{}", n.clamp(0, 3))));
    env.add_filter("kind_label", |s: String| t(&format!("mk.{s}")));
    env.add_filter("ev_label", |s: String| t(&format!("ev.{s}")));
    env.add_filter("mstatus", |s: String| t(&format!("ms.{s}")));
    env.add_filter("hue", |s: String| s.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360);
    env.add_filter("initials", |s: String| {
        let parts: Vec<&str> = s.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).collect();
        let txt: String = match parts.as_slice() {
            [a, b, ..] => a.chars().take(1).chain(b.chars().take(1)).collect(),
            [a] => a.chars().take(2).collect(),
            [] => "?".into(),
        };
        txt.to_uppercase()
    });
    env.add_filter("is_agent", |s: String| s != "human" && !s.starts_with("human:") && s != "system");
    env.add_filter("fromjson", |s: String| serde_json::from_str::<serde_json::Value>(&s).map(Value::from_serialize).unwrap_or(Value::UNDEFINED));
    env
}

/// Markdown → HTML with raw HTML disabled (rendered as text).
pub fn markdown(src: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(src, opts).map(|ev| match ev {
        Event::Html(h) | Event::InlineHtml(h) => Event::Text(h),
        e => e,
    });
    let mut out = String::new();
    html::push_html(&mut out, parser);
    out
}

fn ago(ts: &str) -> String {
    let Ok(when) = NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%SZ") else { return ts.to_string() };
    let secs = (Utc::now().naive_utc() - when).num_seconds();
    let (n, unit) = match secs.abs() {
        s if s < 60 => return if secs >= 0 { t("time.now") } else { t("time.soon") },
        s if s < 3600 => (s / 60, "min".to_string()),
        s if s < 86400 => (s / 3600, "h".to_string()),
        s if s < 86400 * 30 => (s / 86400, t("time.d")),
        _ => return when.format("%-d.%-m.%Y").to_string(),
    };
    t(if secs >= 0 { "time.ago" } else { "time.in" }).replace("{n}", &n.to_string()).replace("{u}", &unit)
}

fn filesize(n: i64) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1024 * 1024 => format!("{:.0} kB", n as f64 / 1024.0),
        n if n < 1024 * 1024 * 1024 => format!("{:.1} MB", n as f64 / 1024.0 / 1024.0),
        n => format!("{:.1} GB", n as f64 / 1024.0 / 1024.0 / 1024.0),
    }
}

fn duration(s: i64) -> String {
    match s {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}
