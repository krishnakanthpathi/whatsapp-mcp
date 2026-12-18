use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::config::{Config, normalize_digits};

const MAX_MESSAGE_LOG_LINES: usize = 1000;
const SENT_ID_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BridgeStatusFile {
    pub state: String,
    #[serde(default)]
    pub connected_user: Option<String>,
    #[serde(default)]
    pub qr_svg: Option<String>,
    #[serde(default)]
    pub qr_text: Option<String>,
    #[serde(default)]
    pub pair_code: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReplyJidsFile {
    /// Kept nullable/informational for dashboard compatibility; never used for routing.
    #[serde(default, rename = "lastDigits")]
    pub last_digits: Option<String>,
    #[serde(default)]
    pub jids: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingTurn {
    pub chat_key: String,
    pub digits: String,
    pub reply_jid: String,
    pub session_id: String,
    pub user_msg_id: Option<String>,
    pub started_at_unix: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggedMessage {
    pub ts: String,
    pub direction: String,
    pub chat_digits: String,
    pub sender_digits: String,
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatSummary {
    pub chat_digits: String,
    pub jid: Option<String>,
    pub session_id: Option<String>,
    pub active_turn: bool,
    pub message_count: usize,
    pub last_ts: Option<String>,
    pub last_preview: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ResolveTargetError {
    Forbidden(String),
    Ambiguous(String),
    NotAllowed(String),
}

impl std::fmt::Display for ResolveTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Forbidden(m) | Self::Ambiguous(m) | Self::NotAllowed(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone)]
pub struct OutboundTarget {
    pub digits: String,
    pub jid: String,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    inner: Arc<RwLock<InnerState>>,
}

struct InnerState {
    status: BridgeStatusFile,
    /// chat_key (e.g. "916281165645") -> OpenCode session_id
    chat_to_session: HashMap<String, String>,
    /// OpenCode session_id -> owning chat_key
    session_to_chat: HashMap<String, String>,
    /// Session IDs that have already received the WhatsApp channel rule prompt.
    primed_sessions: HashSet<String>,
    reply_jids: HashMap<String, String>,
    pending_turns: Vec<PendingTurn>,
    /// Currently executing WhatsApp turns: session_id -> chat_digits
    active_turns: HashMap<String, String>,
    sent_ids: HashMap<String, Instant>,
    last_message_at: HashMap<String, Instant>,
}

impl AppState {
    pub fn load(config: Config) -> Result<Self> {
        fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("failed to create data_dir {}", config.data_dir.display()))?;

        let status: BridgeStatusFile = read_json_or_default(&config.status_file());
        let chat_to_session: HashMap<String, String> = read_json_or_default(&config.sessions_file());
        let mut session_to_chat = HashMap::with_capacity(chat_to_session.len());
        for (chat, sid) in &chat_to_session {
            session_to_chat.insert(sid.clone(), chat.clone());
        }
        let reply_file: ReplyJidsFile = read_json_or_default(&config.reply_jids_file());
        let pending_turns: Vec<PendingTurn> = read_json_or_default(&config.pending_turns_file());

        Ok(Self {
            config: Arc::new(config),
            inner: Arc::new(RwLock::new(InnerState {
                status,
                chat_to_session,
                session_to_chat,
                primed_sessions: HashSet::new(),
                reply_jids: reply_file.jids,
                pending_turns,
                active_turns: HashMap::new(),
                sent_ids: HashMap::new(),
                last_message_at: HashMap::new(),
            })),
        })
    }

    pub fn update_status(&self, mutate: impl FnOnce(&mut BridgeStatusFile)) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        mutate(&mut guard.status);
        guard.status.updated_at = Utc::now().to_rfc3339();
        let snapshot = guard.status.clone();
        drop(guard);
        let _ = write_json_atomic(&self.config.status_file(), &snapshot);
    }

    pub fn current_status(&self) -> BridgeStatusFile {
        self.inner
            .read()
            .map(|g| g.status.clone())
            .unwrap_or_default()
    }

    pub fn get_session_for_chat(&self, chat_key: &str) -> Option<String> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.chat_to_session.get(chat_key).cloned())
    }

    pub fn set_session_for_chat(&self, chat_key: &str, session_id: &str) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        if let Some(old_sid) = guard
            .chat_to_session
            .insert(chat_key.to_string(), session_id.to_string())
        {
            guard.session_to_chat.remove(&old_sid);
        }
        guard
            .session_to_chat
            .insert(session_id.to_string(), chat_key.to_string());
        guard.primed_sessions.insert(session_id.to_string());
        let snapshot = guard.chat_to_session.clone();
        drop(guard);
        let _ = write_json_atomic(&self.config.sessions_file(), &snapshot);
    }

    pub fn remove_session_for_chat(&self, chat_key: &str) -> Option<String> {
        let Ok(mut guard) = self.inner.write() else {
            return None;
        };
        let old = guard.chat_to_session.remove(chat_key);
        if let Some(ref sid) = old {
            guard.session_to_chat.remove(sid);
            guard.primed_sessions.remove(sid);
        }
        let snapshot = guard.chat_to_session.clone();
        drop(guard);
        let _ = write_json_atomic(&self.config.sessions_file(), &snapshot);
        old
    }

    pub fn is_bridge_session(&self, session_id: &str) -> bool {
        self.inner
            .read()
            .map(|g| g.session_to_chat.contains_key(session_id))
            .unwrap_or(false)
    }

    pub fn mark_session_primed_if_needed(&self, session_id: &str) -> bool {
        let Ok(mut guard) = self.inner.write() else {
            return false;
        };
        guard.primed_sessions.insert(session_id.to_string())
    }

    pub fn remember_reply_jid(&self, digits: &str, jid: &str) {
        if digits.is_empty() || jid.is_empty() || !is_consistent_reply_jid(digits, jid) {
            if !digits.is_empty() && !jid.is_empty() {
                log::warn!("[WA] Ignoring mismatched reply JID '{jid}' for digits '{digits}'");
            }
            return;
        }
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        let mut changed = guard.reply_jids.get(digits).map(String::as_str) != Some(jid);
        let prev_len = guard.reply_jids.len();
        guard.reply_jids.retain(|k, v| k == digits || v != jid);
        if guard.reply_jids.len() != prev_len {
            changed = true;
        }
        if !changed {
            return;
        }
        guard.reply_jids.insert(digits.to_string(), jid.to_string());
        let file = ReplyJidsFile {
            last_digits: None,
            jids: guard.reply_jids.clone(),
        };
        drop(guard);
        let _ = write_json_atomic(&self.config.reply_jids_file(), &file);
    }

    /// Removes corrupted or colliding `reply-jids.json` entries using the connected account's PN/LID.
    pub fn sanitize_reply_jids(&self, own_pn: Option<&str>, own_lid: Option<&str>) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        let own_pn = own_pn.map(normalize_digits).filter(|s| !s.is_empty());
        let own_lid = own_lid.map(normalize_digits).filter(|s| !s.is_empty());
        let before = guard.reply_jids.clone();

        guard.reply_jids.retain(|digits, jid| {
            if !is_consistent_reply_jid(digits, jid) {
                return false;
            }
            let jid_digits = normalize_digits(jid);
            let is_lid = jid.ends_with("@lid");
            if let (Some(pn), Some(lid)) = (own_pn.as_deref(), own_lid.as_deref()) {
                if digits == pn && is_lid && jid_digits != lid {
                    log::warn!("[WA] Removing poisoned self reply_jid '{jid}' for '{pn}' (expected LID '{lid}')");
                    return false;
                }
                if digits != pn && ((is_lid && jid_digits == lid) || (!is_lid && jid_digits == pn)) {
                    log::warn!("[WA] Removing self JID '{jid}' incorrectly stored under '{digits}'");
                    return false;
                }
            }
            true
        });

        let changed = guard.reply_jids != before;
        if !changed {
            return;
        }
        let file = ReplyJidsFile {
            last_digits: None,
            jids: guard.reply_jids.clone(),
        };
        drop(guard);
        let _ = write_json_atomic(&self.config.reply_jids_file(), &file);
    }

    pub fn check_and_mark_rate_limit(&self, chat_key: &str) -> bool {
        let Ok(mut guard) = self.inner.write() else {
            return false;
        };
        let now = Instant::now();
        if let Some(prev) = guard.last_message_at.get(chat_key)
            && now.duration_since(*prev).as_millis() < u128::from(self.config.rate_limit_ms)
        {
            return false;
        }
        guard.last_message_at.insert(chat_key.to_string(), now);
        true
    }

    pub fn record_sent_id(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        let now = Instant::now();
        guard
            .sent_ids
            .retain(|_, ts| now.duration_since(*ts).as_secs() <= SENT_ID_TTL_SECS);
        guard.sent_ids.insert(id.to_string(), now);
    }

    pub fn was_sent_by_us(&self, id: &str) -> bool {
        self.inner
            .read()
            .map(|g| g.sent_ids.contains_key(id))
            .unwrap_or(false)
    }

    pub fn mark_turn_active(&self, session_id: &str, digits: &str) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        guard
            .active_turns
            .insert(session_id.to_string(), digits.to_string());
    }

    pub fn begin_turn(&self, turn: PendingTurn) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        guard
            .active_turns
            .insert(turn.session_id.clone(), turn.digits.clone());
        guard
            .pending_turns
            .retain(|t| !(t.session_id == turn.session_id && t.user_msg_id == turn.user_msg_id));
        guard.pending_turns.push(turn);
        let snapshot = guard.pending_turns.clone();
        drop(guard);
        let _ = write_json_atomic(&self.config.pending_turns_file(), &snapshot);
    }

    pub fn finish_turn(&self, session_id: &str, user_msg_id: Option<&str>) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        guard.active_turns.remove(session_id);
        guard.pending_turns.retain(|t| {
            !(t.session_id == session_id
                && (user_msg_id.is_none() || t.user_msg_id.as_deref() == user_msg_id))
        });
        let snapshot = guard.pending_turns.clone();
        drop(guard);
        let _ = write_json_atomic(&self.config.pending_turns_file(), &snapshot);
    }

    pub fn take_pending_turns(&self) -> Vec<PendingTurn> {
        self.inner
            .read()
            .map(|g| g.pending_turns.clone())
            .unwrap_or_default()
    }

    pub fn active_turn_list(&self) -> Vec<(String, String)> {
        self.inner
            .read()
            .map(|g| {
                g.active_turns
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve outbound recipient with strict per-session locking and no global `lastDigits` fallback.
    pub fn resolve_outbound_target(
        &self,
        raw_to: Option<&str>,
        raw_session_id: Option<&str>,
    ) -> std::result::Result<OutboundTarget, ResolveTargetError> {
        let guard = self
            .inner
            .read()
            .map_err(|_| ResolveTargetError::Forbidden("State lock poisoned".to_string()))?;

        let requested_to = raw_to
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "last")
            .map(normalize_digits)
            .filter(|s| !s.is_empty());

        if let Some(ref digits) = requested_to
            && !self.config.allowed_users.contains(digits)
        {
            return Err(ResolveTargetError::NotAllowed(format!(
                "Recipient '{digits}' is not in WHATSAPP_ALLOWED_USERS"
            )));
        }

        let target_digits = if let Some(sid) = raw_session_id.map(str::trim).filter(|s| !s.is_empty())
        {
            if let Some(owner_chat) = guard.session_to_chat.get(sid) {
                let owner_digits = normalize_digits(owner_chat);
                if let Some(ref req_digits) = requested_to
                    && req_digits != &owner_digits
                {
                    return Err(ResolveTargetError::Forbidden(format!(
                        "Session {sid} is locked to {owner_digits}; cannot send to {req_digits}"
                    )));
                }
                owner_digits
            } else if let Some(req_digits) = requested_to {
                // Non-WhatsApp session (e.g. TUI) with explicit recipient.
                req_digits
            } else {
                return Err(ResolveTargetError::Ambiguous(format!(
                    "Session {sid} is not bound to a WhatsApp chat; pass explicit 'to'."
                )));
            }
        } else {
            // No session_id supplied: never guess from active_turns or lastDigits.
            match (requested_to, guard.active_turns.len()) {
                (Some(req_digits), 0) => req_digits,
                (Some(_), n) => {
                    return Err(ResolveTargetError::Forbidden(format!(
                        "{n} WhatsApp turn(s) active right now; pass your session_id from [WhatsApp chat=... session_id=...] alongside 'to'."
                    )));
                }
                (None, _) => {
                    return Err(ResolveTargetError::Ambiguous(
                        "session_id (or explicit 'to' when no WhatsApp turn is active) is required; pass session_id from your [WhatsApp chat=... session_id=...] header."
                            .to_string(),
                    ));
                }
            }
        };

        if !self.config.allowed_users.contains(&target_digits) {
            return Err(ResolveTargetError::NotAllowed(format!(
                "Recipient '{target_digits}' is not in WHATSAPP_ALLOWED_USERS"
            )));
        }

        let jid = guard
            .reply_jids
            .get(&target_digits)
            .cloned()
            .unwrap_or_else(|| format!("{target_digits}@s.whatsapp.net"));

        Ok(OutboundTarget {
            digits: target_digits,
            jid,
        })
    }

    pub fn append_message_log(&self, entry: LoggedMessage) {
        let path = self.config.messages_log_file();
        if let Ok(line) = serde_json::to_string(&entry) {
            if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = writeln!(file, "{line}");
            }
            trim_jsonl_if_needed(&path, MAX_MESSAGE_LOG_LINES);
        }
    }

    pub fn read_messages(&self, chat_digits: Option<&str>, limit: usize) -> Vec<LoggedMessage> {
        let filter = chat_digits.map(normalize_digits).filter(|s| !s.is_empty());
        let raw = match fs::read_to_string(self.config.messages_log_file()) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let mut items: Vec<LoggedMessage> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<LoggedMessage>(line).ok())
            .filter(|m| {
                filter
                    .as_ref()
                    .is_none_or(|d| m.chat_digits == *d || m.sender_digits == *d)
            })
            .collect();
        let keep = limit.clamp(1, 200);
        if items.len() > keep {
            items = items.split_off(items.len() - keep);
        }
        items
    }

    pub fn list_chats(&self) -> Vec<ChatSummary> {
        let msgs = self.read_messages(None, MAX_MESSAGE_LOG_LINES);
        let guard = match self.inner.read() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };

        let mut known_chats: HashSet<String> = self.config.allowed_users.clone();
        for k in guard.chat_to_session.keys() {
            known_chats.insert(normalize_digits(k));
        }
        for k in guard.reply_jids.keys() {
            known_chats.insert(normalize_digits(k));
        }
        for m in &msgs {
            if !m.chat_digits.is_empty() {
                known_chats.insert(m.chat_digits.clone());
            }
        }

        let active_set: HashSet<String> = guard.active_turns.values().cloned().collect();
        let mut out: Vec<ChatSummary> = known_chats
            .into_iter()
            .filter(|d| !d.is_empty())
            .map(|digits| {
                let mut count = 0usize;
                let mut last_ts = None;
                let mut last_preview = None;
                for m in msgs.iter().filter(|m| m.chat_digits == digits) {
                    count += 1;
                    last_ts = Some(m.ts.clone());
                    last_preview = m
                        .text
                        .as_deref()
                        .map(|t| truncate_chars(t, 80))
                        .or_else(|| m.filename.clone().map(|f| format!("[file: {f}]")));
                }
                ChatSummary {
                    jid: guard.reply_jids.get(&digits).cloned(),
                    session_id: guard.chat_to_session.get(&digits).cloned(),
                    active_turn: active_set.contains(&digits),
                    chat_digits: digits,
                    message_count: count,
                    last_ts,
                    last_preview,
                }
            })
            .collect();

        out.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(a.chat_digits.cmp(&b.chat_digits)));
        out
    }

    pub fn clear_local_auth(&self) -> Result<()> {
        for name in [
            "whatsapp.db",
            "whatsapp.db-shm",
            "whatsapp.db-wal",
            "sessions.json",
            "reply-jids.json",
            "pending-turns.json",
        ] {
            let p = self.config.data_dir.join(name);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
        }
        let auth_dir = self.config.data_dir.join("auth");
        if auth_dir.exists() {
            let _ = fs::remove_dir_all(&auth_dir);
        }
        if let Ok(mut guard) = self.inner.write() {
            guard.chat_to_session.clear();
            guard.session_to_chat.clear();
            guard.primed_sessions.clear();
            guard.reply_jids.clear();
            guard.pending_turns.clear();
            guard.active_turns.clear();
        }
        self.update_status(|s| {
            s.state = "logged_out".to_string();
            s.connected_user = None;
            s.qr_svg = None;
            s.qr_text = None;
            s.pair_code = None;
            s.last_error = None;
        });
        Ok(())
    }
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push_str("...");
    }
    out
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let json = serde_json::to_string_pretty(value)?;
    fs::write(&tmp, format!("{json}\n"))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn is_consistent_reply_jid(digits: &str, jid: &str) -> bool {
    if digits.is_empty() || jid.is_empty() {
        return false;
    }
    if jid.ends_with("@g.us") || jid.contains("@broadcast") || jid.contains("@newsletter") {
        return false;
    }
    if jid.ends_with("@s.whatsapp.net") || jid.ends_with("@c.us") {
        return normalize_digits(jid) == digits;
    }
    true
}

fn trim_jsonl_if_needed(path: &Path, max_lines: usize) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let lines: Vec<&str> = raw.lines().collect();
    if lines.len() <= max_lines + 100 {
        return;
    }
    let keep = &lines[lines.len() - max_lines..];
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    if fs::write(&tmp, format!("{}\n", keep.join("\n"))).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(dir: &Path) -> AppState {
        let cfg = Config {
            data_dir: dir.to_path_buf(),
            opencode_url: "http://127.0.0.1:49374".to_string(),
            opencode_state_file: dir.join("missing.json"),
            opencode_config_service_file: dir.join("missing2.json"),
            opencode_directory: "/tmp".to_string(),
            opencode_password: None,
            opencode_wait_timeout_ms: 1000,
            api_host: "127.0.0.1".to_string(),
            api_port: 49375,
            bridge_api_url: "http://127.0.0.1:49375".to_string(),
            allowed_users: ["916281165645", "919392616994"]
                .into_iter()
                .map(String::from)
                .collect(),
            self_chat: true,
            groups_enabled: false,
            auto_approve_permissions: true,
            rate_limit_ms: 2000,
            max_upload_bytes: 1024,
        };
        AppState::load(cfg).unwrap()
    }

    #[test]
    fn session_locking_blocks_cross_chat_send_and_ambiguity() {
        let dir = std::env::temp_dir().join(format!("wa_state_test_{}", uuid::Uuid::new_v4()));
        let st = test_state(&dir);
        st.set_session_for_chat("916281165645", "ses_owner");
        st.set_session_for_chat("919392616994", "ses_guest");
        st.remember_reply_jid("916281165645", "127543382396992@lid");
        st.remember_reply_jid("919392616994", "192680906735851@lid");

        // Never sends without active turn or explicit `to` (no lastDigits leak).
        assert!(matches!(
            st.resolve_outbound_target(None, None),
            Err(ResolveTargetError::Ambiguous(_))
        ));

        // Guest session trying to target owner is blocked.
        assert!(matches!(
            st.resolve_outbound_target(Some("916281165645"), Some("ses_guest")),
            Err(ResolveTargetError::Forbidden(_))
        ));

        // Owner session resolves strictly to owner's LID even if guest texted most recently.
        let ok = st.resolve_outbound_target(None, Some("ses_owner")).unwrap();
        assert_eq!(ok.digits, "916281165645");
        assert_eq!(ok.jid, "127543382396992@lid");

        // Single active turn without session_id is ALSO rejected (no silent hijack when turns overlap).
        st.begin_turn(PendingTurn {
            chat_key: "916281165645".to_string(),
            digits: "916281165645".to_string(),
            reply_jid: "127543382396992@lid".to_string(),
            session_id: "ses_owner".to_string(),
            user_msg_id: Some("msg_1".to_string()),
            started_at_unix: 100,
        });
        assert!(matches!(
            st.resolve_outbound_target(None, None),
            Err(ResolveTargetError::Ambiguous(_))
        ));
        assert!(matches!(
            st.resolve_outbound_target(Some("916281165645"), None),
            Err(ResolveTargetError::Forbidden(_))
        ));

        // Concurrent turns without session_id reject ambiguity rather than picking wrong user.
        st.begin_turn(PendingTurn {
            chat_key: "919392616994".to_string(),
            digits: "919392616994".to_string(),
            reply_jid: "192680906735851@lid".to_string(),
            session_id: "ses_guest".to_string(),
            user_msg_id: Some("msg_2".to_string()),
            started_at_unix: 101,
        });
        assert!(matches!(
            st.resolve_outbound_target(None, None),
            Err(ResolveTargetError::Ambiguous(_))
        ));
        // Passing explicit session_id still succeeds even with multiple concurrent active turns.
        let guest_ok = st.resolve_outbound_target(None, Some("ses_guest")).unwrap();
        assert_eq!(guest_ok.digits, "919392616994");
        assert_eq!(guest_ok.jid, "192680906735851@lid");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_and_remember_reply_jids_heal_poisoned_entries() {
        let dir = std::env::temp_dir().join(format!("wa_jid_test_{}", uuid::Uuid::new_v4()));
        let st = test_state(&dir);
        st.remember_reply_jid("916281165645", "192680906735851@lid");
        // Mismatched @s.whatsapp.net JID is rejected outright.
        st.remember_reply_jid("916281165645", "919392616994@s.whatsapp.net");
        assert_eq!(
            st.resolve_outbound_target(Some("916281165645"), None).unwrap().jid,
            "192680906735851@lid"
        );

        // Connected identity discovers own PN=916281165645, LID=127543382396992 -> removes poisoned friend LID.
        st.sanitize_reply_jids(Some("916281165645"), Some("127543382396992"));
        assert_eq!(
            st.resolve_outbound_target(Some("916281165645"), None).unwrap().jid,
            "916281165645@s.whatsapp.net"
        );

        // Moving peer LID onto owner drops duplicate under old key safely when valid.
        st.remember_reply_jid("919392616994", "192680906735851@lid");
        assert_eq!(
            st.resolve_outbound_target(Some("919392616994"), None).unwrap().jid,
            "192680906735851@lid"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
