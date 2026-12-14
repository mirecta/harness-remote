//! Push notifications (ntfy and/or Telegram). Failures are logged, never fatal.

use crate::config::Config;

pub async fn send(cfg: &Config, title: &str, body: &str, link: &str) {
    let n = cfg.notify.clone();
    if n.ntfy_url.is_none() && n.telegram_bot_token.is_none() {
        return;
    }
    let (title, body, link) = (title.to_string(), body.to_string(), link.to_string());
    let res = tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(10)).build();
        if let Some(url) = &n.ntfy_url {
            let mut req = agent.post(url).set("Title", &ascii_header(&title)).set("Click", &link).set("Tags", "robot");
            if let Some(tok) = &n.ntfy_token {
                req = req.set("Authorization", &format!("Bearer {tok}"));
            }
            if let Err(e) = req.send_string(&body) {
                eprintln!("ntfy notification failed: {e}");
            }
        }
        if let (Some(tok), Some(chat)) = (&n.telegram_bot_token, &n.telegram_chat_id) {
            let url = format!("https://api.telegram.org/bot{tok}/sendMessage");
            let text = format!("{title}\n\n{body}\n\n{link}");
            if let Err(e) = agent.post(&url).send_json(serde_json::json!({"chat_id": chat, "text": text})) {
                eprintln!("telegram notification failed: {e}");
            }
        }
    })
    .await;
    if let Err(e) = res {
        eprintln!("notification task failed: {e}");
    }
}

/// HTTP header values must be ASCII; ntfy accepts RFC 2047 encoded words for anything else.
fn ascii_header(s: &str) -> String {
    use base64::Engine;
    if s.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) {
        s.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(s))
    }
}
