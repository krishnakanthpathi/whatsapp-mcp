use std::fs;
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use log::{debug, info, warn};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::config::Config;
use crate::state::AppState;

const FORM_CANCEL_MSG: &str =
    "Interactive forms are unavailable on WhatsApp. Ask your question in plain text instead.";

pub const WA_CHANNEL_PREAMBLE: &str = concat!(
    "[WhatsApp channel rule: You are replying in WhatsApp text. NEVER generate PNG/image screenshots or install packages just to render a table or list. ",
    "For tables, format them as compact Markdown tables (under 45 chars total row width using short column names/abbreviations like 4.2M or 270K) or short bullet lines. ",
    "Only call whatsapp_send_file when the user explicitly asks for an actual file. ",
    "Always pass the exact session_id from your [WhatsApp chat=... session_id=...] prompt header when calling ANY WhatsApp tool so replies/files never leak or block when another user sends a message.]"
);

#[derive(Clone)]
pub struct OpenCodeClient {
    config: std::sync::Arc<Config>,
    http: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct OpenCodeError {
    pub status: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for OpenCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OpenCodeError {}

impl OpenCodeClient {
    pub fn new(config: std::sync::Arc<Config>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, http }
    }

    pub fn load_target(&self) -> (String, String) {
        let state_json: Option<Value> = fs::read_to_string(&self.config.opencode_state_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let cfg_json: Option<Value> = fs::read_to_string(&self.config.opencode_config_service_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());

        let url = state_json
            .as_ref()
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.config.opencode_url)
            .trim_end_matches('/')
            .to_string();

        let password = state_json
            .as_ref()
            .and_then(|v| v.get("password"))
            .and_then(|v| v.as_str())
            .map(String::from)
            .or_else(|| {
                cfg_json
                    .as_ref()
                    .and_then(|v| v.get("password"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .or_else(|| self.config.opencode_password.clone())
            .unwrap_or_default();

        (url, password)
    }

    fn auth_header(password: &str) -> Option<String> {
        if password.is_empty() {
            None
        } else {
            let token = STANDARD.encode(format!("opencode:{password}"));
            Some(format!("Basic {token}"))
        }
    }

    pub async fn request(
        &self,
        method: reqwest::Method,
        api_path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> std::result::Result<Option<Value>, OpenCodeError> {
        let (base_url, password) = self.load_target();
        let mut req = self
            .http
            .request(method.clone(), format!("{base_url}{api_path}"))
            .header(ACCEPT, "application/json")
            .timeout(timeout);

        if let Some(auth) = Self::auth_header(&password) {
            req = req.header(AUTHORIZATION, auth);
        }
        if let Some(json_body) = body {
            req = req
                .header(CONTENT_TYPE, "application/json")
                .json(&json_body);
        }

        let resp = req.send().await.map_err(|e| OpenCodeError {
            status: None,
            message: format!("OpenCode {method} {api_path} failed: {e}"),
        })?;
        let status = resp.status();
        if status.as_u16() == 204 {
            return Ok(None);
        }
        let raw = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = raw.chars().take(300).collect();
            return Err(OpenCodeError {
                status: Some(status.as_u16()),
                message: format!("OpenCode {method} {api_path} -> {}: {snippet}", status.as_u16()),
            });
        }
        if raw.trim().is_empty() {
            Ok(None)
        } else {
            let parsed = serde_json::from_str(&raw).map_err(|e| OpenCodeError {
                status: Some(status.as_u16()),
                message: format!("Invalid OpenCode JSON from {api_path}: {e}"),
            })?;
            Ok(Some(parsed))
        }
    }

    pub async fn info(&self) -> Result<Value> {
        self.request(
            reqwest::Method::GET,
            "/api/info",
            None,
            Duration::from_secs(10),
        )
        .await?
        .ok_or_else(|| anyhow!("Empty /api/info response"))
    }

    pub async fn create_session(&self, sender_digits: &str) -> Result<String> {
        let mut permissions = vec![json!({
            "action": "question",
            "resource": "*",
            "effect": "deny",
        })];
        if self.config.auto_approve_permissions {
            permissions.insert(
                0,
                json!({
                    "action": "*",
                    "resource": "*",
                    "effect": "allow",
                }),
            );
        }

        let body = json!({
            "title": format!("WhatsApp {sender_digits}"),
            "location": { "directory": self.config.opencode_directory },
            "permissions": permissions,
        });

        let res = self
            .request(
                reqwest::Method::POST,
                "/api/session",
                Some(body),
                Duration::from_secs(20),
            )
            .await?
            .ok_or_else(|| anyhow!("Empty session create response"))?;

        let sid = res
            .pointer("/data/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("OpenCode session create did not return an ID"))?;
        Ok(sid.to_string())
    }

    pub async fn set_session_env(&self, sid: &str, sender_digits: &str) {
        let body = json!({
            "variables": {
                "WA_CHAT_DIGITS": sender_digits,
                "WA_SESSION_ID": sid,
            }
        });
        let _ = self
            .request(
                reqwest::Method::PUT,
                &format!("/api/session/{sid}/environment"),
                Some(body),
                Duration::from_secs(10),
            )
            .await;
    }

    pub async fn cancel_pending_forms(&self, sid: &str) {
        let Ok(Some(res)) = self
            .request(
                reqwest::Method::GET,
                &format!("/api/session/{sid}/form"),
                None,
                Duration::from_secs(10),
            )
            .await
        else {
            return;
        };

        let Some(forms) = res.get("data").and_then(|v| v.as_array()) else {
            return;
        };
        let encoded = urlencoding_component(FORM_CANCEL_MSG);
        for form in forms {
            if let Some(fid) = form.get("id").and_then(|v| v.as_str()) {
                let _ = self
                    .request(
                        reqwest::Method::DELETE,
                        &format!("/api/session/{sid}/form/{fid}?message={encoded}"),
                        None,
                        Duration::from_secs(10),
                    )
                    .await;
            }
        }
    }

    pub async fn send_prompt(&self, sid: &str, text: &str) -> std::result::Result<Option<String>, OpenCodeError> {
        let res = self
            .request(
                reqwest::Method::POST,
                &format!("/api/session/{sid}/prompt"),
                Some(json!({ "text": text })),
                Duration::from_secs(30),
            )
            .await?;
        Ok(res
            .as_ref()
            .and_then(|v| v.pointer("/data/id"))
            .and_then(|v| v.as_str())
            .map(String::from))
    }

    pub async fn wait_session(&self, sid: &str) -> Result<()> {
        let timeout = Duration::from_millis(self.config.opencode_wait_timeout_ms);
        self.request(
            reqwest::Method::POST,
            &format!("/api/experimental/session/{sid}/wait"),
            None,
            timeout,
        )
        .await
        .map(|_| ())
        .map_err(|e| anyhow!("{e}"))
    }

    pub async fn fetch_messages(&self, sid: &str, limit: usize) -> Result<Vec<Value>> {
        let res = self
            .request(
                reqwest::Method::GET,
                &format!("/api/session/{sid}/message?limit={limit}&order=desc"),
                None,
                Duration::from_secs(20),
            )
            .await?
            .unwrap_or(Value::Null);
        Ok(res
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn session_is_idle(&self, sid: &str) -> Result<Option<String>> {
        let res = self
            .request(
                reqwest::Method::GET,
                &format!("/api/session/{sid}"),
                None,
                Duration::from_secs(10),
            )
            .await?;
        let data = res
            .as_ref()
            .and_then(|v| v.get("data"))
            .or(res.as_ref());
        let busy = data
            .and_then(|d| d.pointer("/time/busy"))
            .and_then(|v| v.as_i64());
        let idle = data
            .and_then(|d| d.pointer("/time/idle"))
            .and_then(|v| v.as_i64());
        if let (Some(b), Some(i)) = (busy, idle)
            && b > i
        {
            return Ok(None);
        }
        Ok(data
            .and_then(|d| d.get("outcome"))
            .and_then(|v| v.as_str())
            .map(String::from)
            .or_else(|| Some("idle".to_string())))
    }

    /// Run a WhatsApp user turn in OpenCode, binding session context + persisting recovery state.
    pub async fn run_prompt(
        &self,
        state: &AppState,
        chat_key: &str,
        sender_digits: &str,
        reply_jid: &str,
        text: &str,
    ) -> Result<String> {
        let (mut sid, mut needs_preamble) = match state.get_session_for_chat(chat_key) {
            Some(existing) => {
                self.cancel_pending_forms(&existing).await;
                let first_this_boot = state.mark_session_primed_if_needed(&existing);
                (existing, first_this_boot)
            }
            None => {
                let created = self.create_session(sender_digits).await?;
                state.set_session_for_chat(chat_key, &created);
                self.set_session_env(&created, sender_digits).await;
                info!("[OC] created session {created} for {chat_key}");
                (created, true)
            }
        };

        state.mark_turn_active(&sid, sender_digits);
        let mut effective_text = build_turn_prompt(sender_digits, &sid, text, needs_preamble);
        let user_msg_id = match self.send_prompt(&sid, &effective_text).await {
            Ok(id) => id,
            Err(err) if err.status == Some(404) => {
                state.finish_turn(&sid, None);
                sid = self.create_session(sender_digits).await?;
                state.set_session_for_chat(chat_key, &sid);
                self.set_session_env(&sid, sender_digits).await;
                state.mark_turn_active(&sid, sender_digits);
                info!("[OC] recreated session {sid} for {chat_key} after 404");
                needs_preamble = true;
                effective_text = build_turn_prompt(sender_digits, &sid, text, needs_preamble);
                match self.send_prompt(&sid, &effective_text).await {
                    Ok(id) => id,
                    Err(e) => {
                        state.finish_turn(&sid, None);
                        return Err(anyhow!("Failed to send prompt after session recreate: {e}"));
                    }
                }
            }
            Err(err) => {
                state.finish_turn(&sid, None);
                return Err(anyhow!("{err}"));
            }
        };

        state.begin_turn(crate::state::PendingTurn {
            chat_key: chat_key.to_string(),
            digits: sender_digits.to_string(),
            reply_jid: reply_jid.to_string(),
            session_id: sid.clone(),
            user_msg_id: user_msg_id.clone(),
            started_at_unix: crate::state::now_unix_secs(),
        });

        let wait_res = self.wait_session(&sid).await;
        if let Err(err) = wait_res {
            return Err(err);
        }

        let msgs = self.fetch_messages(&sid, 20).await?;
        let reply = extract_assistant_reply(&msgs, user_msg_id.as_deref());
        Ok(reply)
    }

    pub async fn run_event_loop(&self, state: AppState) {
        if !self.config.auto_approve_permissions {
            return;
        }
        let mut backoff_ms = 2000u64;
        loop {
            match self.stream_events(&state, &mut backoff_ms).await {
                Ok(()) => debug!("[OC] SSE stream ended normally; reconnecting"),
                Err(err) => warn!("[OC] event stream disconnected ({err}); retrying in {backoff_ms}ms"),
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(30_000);
        }
    }

    async fn stream_events(&self, state: &AppState, backoff_ms: &mut u64) -> Result<()> {
        let (base_url, password) = self.load_target();
        let mut req = self
            .http
            .get(format!("{base_url}/api/event"))
            .header(ACCEPT, "text/event-stream");
        if let Some(auth) = Self::auth_header(&password) {
            req = req.header(AUTHORIZATION, auth);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("SSE HTTP {}", resp.status()));
        }
        *backoff_ms = 2000;

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(idx) = buf.find("\n\n") {
                let frame = buf[..idx].to_string();
                buf.drain(..idx + 2);
                self.handle_sse_frame(state, &frame);
            }
        }
        Ok(())
    }

    fn handle_sse_frame(&self, state: &AppState, frame: &str) {
        for line in frame.lines() {
            let Some(raw_json) = line.strip_prefix("data:") else {
                continue;
            };
            let trimmed = raw_json.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(evt) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let kind = evt.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if kind == "permission.asked" {
                let Some(perm_id) = evt.pointer("/data/id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(sid) = evt.pointer("/data/sessionID").and_then(|v| v.as_str()) else {
                    continue;
                };
                if state.is_bridge_session(sid) {
                    let action = evt
                        .pointer("/data/action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?");
                    info!("[OC] auto-approving permission {perm_id} ({action}) for {sid}");
                    let oc = self.clone();
                    let sid_owned = sid.to_string();
                    let perm_owned = perm_id.to_string();
                    tokio::spawn(async move {
                        if let Err(e) = oc
                            .request(
                                reqwest::Method::POST,
                                &format!("/api/session/{sid_owned}/permission/{perm_owned}/reply"),
                                Some(json!({ "decision": "always" })),
                                Duration::from_secs(10),
                            )
                            .await
                        {
                            warn!("[OC] permission reply failed: {e}");
                        }
                    });
                }
            } else if kind == "form.created" {
                let Some(form_id) = evt.pointer("/data/form/id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(sid) = evt.pointer("/data/form/sessionID").and_then(|v| v.as_str()) else {
                    continue;
                };
                if state.is_bridge_session(sid) {
                    info!("[OC] cancelling interactive form {form_id} for {sid}");
                    let oc = self.clone();
                    let sid_owned = sid.to_string();
                    let form_owned = form_id.to_string();
                    tokio::spawn(async move {
                        let encoded = urlencoding_component(FORM_CANCEL_MSG);
                        let _ = oc
                            .request(
                                reqwest::Method::DELETE,
                                &format!("/api/session/{sid_owned}/form/{form_owned}?message={encoded}"),
                                None,
                                Duration::from_secs(10),
                            )
                            .await;
                    });
                }
            }
        }
    }
}

fn build_turn_prompt(sender_digits: &str, sid: &str, text: &str, include_preamble: bool) -> String {
    if include_preamble {
        format!("{WA_CHANNEL_PREAMBLE}\n[WhatsApp chat={sender_digits} session_id={sid}]\n\n{text}")
    } else {
        format!("[WhatsApp chat={sender_digits} session_id={sid}]\n{text}")
    }
}

pub fn extract_assistant_reply(messages: &[Value], user_msg_id: Option<&str>) -> String {
    if messages.is_empty() {
        return "No messages returned from OpenCode.".to_string();
    }
    let slice = match user_msg_id {
        Some(uid) => match messages
            .iter()
            .position(|m| m.get("id").and_then(|v| v.as_str()) == Some(uid))
        {
            Some(idx) => &messages[..idx],
            None => &messages[..messages.len().min(10)],
        },
        None => &messages[..messages.len().min(10)],
    };

    let mut text_chunks = Vec::new();
    let mut outcome: Option<&str> = None;
    let mut err_detail: Option<String> = None;

    for msg in slice.iter().rev() {
        match msg.get("type").and_then(|v| v.as_str()) {
            Some("assistant") => {
                if let Some(parts) = msg.get("content").and_then(|v| v.as_array()) {
                    for part in parts {
                        if part.get("type").and_then(|v| v.as_str()) == Some("text")
                            && let Some(t) = part.get("text").and_then(|v| v.as_str())
                        {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                text_chunks.push(trimmed.to_string());
                            }
                        }
                    }
                }
                if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                    err_detail = Some(err.to_string());
                }
            }
            Some("idle") => {
                outcome = msg.get("outcome").and_then(|v| v.as_str());
                if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                    err_detail = Some(err.to_string());
                }
            }
            _ => {}
        }
    }

    if !text_chunks.is_empty() {
        return text_chunks.join("\n\n");
    }
    if let Some(detail) = err_detail {
        return format!("OpenCode error: {detail}");
    }
    if let Some(out) = outcome
        && out != "succeeded"
    {
        return format!("OpenCode finished with status: {out}");
    }
    "Done (no text output).".to_string()
}

fn urlencoding_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_reply_collects_text_after_user_msg() {
        let msgs = vec![
            json!({ "id": "idle_1", "type": "idle", "outcome": "succeeded" }),
            json!({
                "id": "asst_1",
                "type": "assistant",
                "content": [{ "type": "text", "text": "Hello from OpenCode" }]
            }),
            json!({ "id": "user_1", "type": "user", "text": "hi" }),
        ];
        assert_eq!(
            extract_assistant_reply(&msgs, Some("user_1")),
            "Hello from OpenCode"
        );
    }
}
