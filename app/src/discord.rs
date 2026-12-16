//! Posting a game's report picture to a Discord webhook.
//!
//! The picture is drawn by the window (`ReportExport.drawReportPng`) and comes
//! here as PNG bytes; everything on the wire happens in Rust, off the main
//! thread. The webhook URL is a secret: it is never logged, and it is
//! scrubbed out of error text before that leaves this module.
//!
//! A small ledger in the config folder (`discord_posted.json`) remembers which
//! games were posted, and which are waiting for the window to draw and send
//! them. It is a file of its own: session JSON isn't touched, because older
//! app versions drop fields they don't know.

use std::path::{Path, PathBuf};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Posted ids kept in the ledger (the oldest are forgotten beyond this).
const POSTED_KEEP: usize = 500;
/// Discord rejects a message over 2000 characters.
const CONTENT_MAX: usize = 1900;
const TIMEOUT: Duration = Duration::from_secs(20);

const HOSTS: [&str; 6] = ["discord.com", "ptb.discord.com", "canary.discord.com", "discordapp.com", "ptb.discordapp.com", "canary.discordapp.com"];

/// Accepts only a Discord webhook address and returns it trimmed. Anything
/// else is refused with a message for the settings page, so the app never
/// sends a picture to some other host.
pub fn validate_webhook(url: &str) -> Result<String, String> {
    let url = url.trim();
    let bad = || "That isn't a Discord webhook address. It looks like https://discord.com/api/webhooks/<number>/<token>.".to_string();
    let rest = url.strip_prefix("https://").ok_or_else(|| "A Discord webhook address starts with https://.".to_string())?;
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) || rest.contains('#') {
        return Err(bad());
    }
    let (host, path) = rest.split_once('/').ok_or_else(bad)?;
    if !HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return Err(format!("Only discord.com webhooks are accepted, not {host}."));
    }
    let path = path.split('?').next().unwrap_or_default();
    let mut parts = path.split('/').collect::<Vec<_>>();
    // An optional API version: /api/v10/webhooks/...
    if parts.len() == 5 && parts[1].starts_with('v') && parts[1][1..].chars().all(|c| c.is_ascii_digit()) && parts[1].len() > 1 {
        parts.remove(1);
    }
    let [api, webhooks, id, token] = parts.as_slice() else { return Err(bad()) };
    let token_ok = !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if *api != "api" || *webhooks != "webhooks" || id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) || !token_ok {
        return Err(bad());
    }
    Ok(url.to_string())
}

// ------------------------------------------------------------------ ledger

/// Games posted to Discord, and games waiting to be.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ledger {
    pub posted: Vec<String>,
    pub pending: Vec<String>,
}

impl Ledger {
    pub fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    pub fn is_posted(&self, id: &str) -> bool {
        self.posted.iter().any(|x| x == id)
    }

    /// Record a post: the game is done, and no longer waiting.
    pub fn mark_posted(&mut self, id: &str) {
        self.pending.retain(|x| x != id);
        if !self.is_posted(id) {
            self.posted.push(id.to_string());
            let extra = self.posted.len().saturating_sub(POSTED_KEEP);
            self.posted.drain(..extra);
        }
    }

    /// Queue a game for the window to post; ignored if it already was posted.
    pub fn add_pending(&mut self, id: &str) {
        if !self.is_posted(id) && !self.pending.iter().any(|x| x == id) {
            self.pending.push(id.to_string());
        }
    }
}

/// Serialises the ledger's read-modify-write (the engine and the commands
/// both change it).
static LEDGER_LOCK: Mutex<()> = Mutex::new(());
/// Games handed to the window during this run: each is tried once per run, so
/// a failed post waits for the next start instead of looping.
static ATTEMPTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn ledger_path() -> PathBuf {
    crate::platform::config_dir().join("discord_posted.json")
}

fn with_ledger<R>(f: impl FnOnce(&mut Ledger) -> R) -> R {
    let _g = LEDGER_LOCK.lock();
    let path = ledger_path();
    let mut l = Ledger::load_from(&path);
    let before = l.clone();
    let r = f(&mut l);
    if l != before {
        if let Err(e) = l.save_to(&path) {
            log::warn!("discord ledger: {e}");
        }
    }
    r
}

pub fn is_posted(id: &str) -> bool {
    with_ledger(|l| l.is_posted(id))
}

pub fn mark_posted(id: &str) {
    with_ledger(|l| l.mark_posted(id));
}

pub fn add_pending(id: &str) {
    with_ledger(|l| l.add_pending(id));
}

pub fn has_pending() -> bool {
    with_ledger(|l| l.pending.iter().any(|id| !l.is_posted(id)))
}

pub fn clear_pending() {
    with_ledger(|l| l.pending.clear());
}

/// The waiting games the window hasn't been given yet in this run (oldest
/// first). They stay in the ledger until a post succeeds.
pub fn take_pending() -> Vec<String> {
    let ids = with_ledger(|l| {
        let done: Vec<String> = l.pending.iter().filter(|id| l.is_posted(id)).cloned().collect();
        l.pending.retain(|id| !done.contains(id));
        l.pending.clone()
    });
    let mut tried = ATTEMPTED.lock();
    ids.into_iter()
        .filter(|id| {
            let fresh = !tried.contains(id);
            if fresh {
                tried.push(id.clone());
            }
            fresh
        })
        .collect()
}

/// Forget games that no longer have a report (deleted since they were queued).
pub fn drop_pending(ids: &[String]) {
    with_ledger(|l| l.pending.retain(|x| !ids.contains(x)));
}

// ------------------------------------------------------------------ wire

/// Decodes `encodeURIComponent` output (the window sends the message text in a
/// header, which can only carry ASCII).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clip_content(s: &str) -> String {
    s.chars().take(CONTENT_MAX).collect()
}

/// A file name Discord and every file system take: the session id's own
/// characters only.
fn safe_name(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect()
}

/// The multipart/form-data body of a message with one PNG attached.
pub fn multipart_body(boundary: &str, content: &str, filename: &str, png: &[u8]) -> Vec<u8> {
    let payload = serde_json::json!({ "content": clip_content(content), "allowed_mentions": { "parse": [] } });
    let mut b = Vec::with_capacity(png.len() + 512);
    b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{payload}\r\n").as_bytes());
    b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"{}\"\r\nContent-Type: image/png\r\n\r\n", safe_name(filename)).as_bytes());
    b.extend_from_slice(png);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

/// What to tell the user for a refused request.
fn error_text(status: u16, body: &str) -> String {
    let said = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| v.get("message").and_then(|m| m.as_str().map(str::to_string)));
    match (status, said) {
        (404, _) => "Discord doesn't know this webhook (404). It was probably deleted; make a new one.".into(),
        (401 | 403, _) => format!("Discord refused the webhook ({status}). Check the address."),
        (_, Some(m)) => format!("Discord said {status}: {m}"),
        _ => format!("Discord said {status}."),
    }
}

/// One POST. Returns the status and the body.
fn request(webhook: &str, content_type: &str, body: &[u8]) -> Result<(u16, String), String> {
    use ureq::tls::{TlsConfig, TlsProvider};
    let cfg = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).build())
        .build();
    let agent = ureq::Agent::new_with_config(cfg);
    let scrub = |e: String| e.replace(webhook, "<webhook>");
    let mut resp = agent.post(webhook).header("Content-Type", content_type).send(body).map_err(|e| scrub(format!("Couldn't reach Discord: {e}")))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    Ok((status, text))
}

/// Sends, and once waits out a rate limit (HTTP 429, `retry_after` seconds).
fn send(webhook: &str, content_type: &str, body: &[u8]) -> Result<(), String> {
    let mut tried = false;
    loop {
        let (status, text) = request(webhook, content_type, body)?;
        if (200..300).contains(&status) {
            return Ok(());
        }
        if status == 429 && !tried {
            tried = true;
            let wait = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v.get("retry_after").and_then(|r| r.as_f64())).unwrap_or(2.0);
            std::thread::sleep(Duration::from_secs_f64(wait.clamp(0.1, 10.0)));
            continue;
        }
        log::warn!("discord: refused with status {status}");
        return Err(error_text(status, &text));
    }
}

/// Posts the report picture. `id` names the file (`<id>.png`) and is the
/// ledger key: a success records it, whoever asked.
pub fn post_report(webhook: &str, id: &str, content: &str, png: &[u8]) -> Result<(), String> {
    let webhook = validate_webhook(webhook)?;
    if png.is_empty() {
        return Err("No picture was sent.".into());
    }
    let boundary = format!("frl-{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    let body = multipart_body(&boundary, content, &format!("{id}.png"), png);
    send(&webhook, &format!("multipart/form-data; boundary={boundary}"), &body)?;
    mark_posted(id);
    log::info!("discord: posted {id}");
    Ok(())
}

/// A text-only message, for the settings page's test button.
pub fn post_text(webhook: &str, text: &str) -> Result<(), String> {
    let webhook = validate_webhook(webhook)?;
    let body = serde_json::json!({ "content": clip_content(text), "allowed_mentions": { "parse": [] } }).to_string();
    send(&webhook, "application/json", body.as_bytes())?;
    log::info!("discord: test message posted");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "https://discord.com/api/webhooks/123456789012345678/abcDEF_-123";

    #[test]
    fn accepts_discord_webhooks() {
        assert!(validate_webhook(GOOD).is_ok());
        assert!(validate_webhook(&format!("  {GOOD}\n")).is_ok());
        assert!(validate_webhook("https://ptb.discord.com/api/webhooks/1/x").is_ok());
        assert!(validate_webhook("https://canary.discordapp.com/api/webhooks/1/x").is_ok());
        assert!(validate_webhook("https://discordapp.com/api/webhooks/1/x?thread_id=5").is_ok());
        assert!(validate_webhook("https://discord.com/api/v10/webhooks/1/x").is_ok());
    }

    #[test]
    fn refuses_everything_else() {
        for u in [
            "",
            "http://discord.com/api/webhooks/1/x",
            "https://example.com/api/webhooks/1/x",
            "https://discord.com.evil.com/api/webhooks/1/x",
            "https://evil.com/https://discord.com/api/webhooks/1/x",
            "https://discord.com@evil.com/api/webhooks/1/x",
            "https://discord.com:8443/api/webhooks/1/x",
            "https://discord.com/api/webhooks/1",
            "https://discord.com/api/webhooks/abc/x",
            "https://discord.com/api/webhooks/1/",
            "https://discord.com/api/webhooks/1/x/extra",
            "https://discord.com/channels/1/2",
            "https://discord.com/api/webhooks/1/x y",
            "https://discord.com/api/webhooks/1/x#frag",
            "https://xdiscord.com/api/webhooks/1/x",
        ] {
            assert!(validate_webhook(u).is_err(), "{u}");
        }
    }

    #[test]
    fn ledger_round_trip() {
        let dir = std::env::temp_dir().join(format!("frl_discord_{}", std::process::id()));
        let path = dir.join("discord_posted.json");
        assert_eq!(Ledger::load_from(&path), Ledger::default());
        let mut l = Ledger::default();
        l.add_pending("a");
        l.add_pending("a");
        l.add_pending("b");
        assert_eq!(l.pending, ["a", "b"]);
        l.mark_posted("a");
        l.add_pending("a");
        assert_eq!((l.posted.clone(), l.pending.clone()), (vec!["a".to_string()], vec!["b".to_string()]));
        l.save_to(&path).unwrap();
        assert_eq!(Ledger::load_from(&path), l);
        // A file with only some fields (or none) loads.
        std::fs::write(&path, r#"{"posted":["x"]}"#).unwrap();
        assert_eq!(Ledger::load_from(&path).posted, ["x"]);
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(Ledger::load_from(&path), Ledger::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn posted_list_is_capped() {
        let mut l = Ledger::default();
        for i in 0..POSTED_KEEP + 10 {
            l.mark_posted(&i.to_string());
        }
        assert_eq!(l.posted.len(), POSTED_KEEP);
        assert!(!l.is_posted("0") && l.is_posted(&(POSTED_KEEP + 9).to_string()));
    }

    #[test]
    fn multipart_has_both_parts() {
        let png = [0x89, b'P', b'N', b'G', 0, 1, 2];
        let b = multipart_body("BND", "Ranked · 1st", "2026-12-10_19-22-11.png", &png);
        let text = String::from_utf8_lossy(&b).into_owned();
        assert!(text.starts_with("--BND\r\nContent-Disposition: form-data; name=\"payload_json\""));
        assert!(text.contains("\"content\":\"Ranked · 1st\""));
        assert!(text.contains("\"allowed_mentions\":{\"parse\":[]}"));
        assert!(text.contains("name=\"files[0]\"; filename=\"2026-12-10_19-22-11.png\"\r\nContent-Type: image/png\r\n\r\n"));
        assert!(text.ends_with("\r\n--BND--\r\n"));
        assert!(b.windows(png.len()).any(|w| w == png));
    }

    #[test]
    fn file_name_and_content_are_made_safe() {
        let b = multipart_body("B", &"x".repeat(5000), "a\"b\r\nc/../d.png", &[1]);
        let text = String::from_utf8_lossy(&b).into_owned();
        assert!(text.contains("filename=\"abc..d.png\""));
        assert!(text.contains(&"x".repeat(CONTENT_MAX)) && !text.contains(&"x".repeat(CONTENT_MAX + 1)));
    }

    #[test]
    fn decodes_header_text() {
        assert_eq!(percent_decode("Ranked%20%C2%B7%20%E2%86%92%201st"), "Ranked · → 1st");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn error_text_uses_discords_message() {
        assert!(error_text(400, r#"{"message":"Cannot send an empty message","code":50006}"#).contains("Cannot send an empty message"));
        assert!(error_text(404, "").contains("deleted"));
        assert_eq!(error_text(500, "<html>"), "Discord said 500.");
    }
}
