use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub opencode_url: String,
    pub opencode_state_file: PathBuf,
    pub opencode_config_service_file: PathBuf,
    pub opencode_directory: String,
    pub opencode_password: Option<String>,
    pub opencode_wait_timeout_ms: u64,
    pub api_host: String,
    pub api_port: u16,
    pub bridge_api_url: String,
    pub allowed_users: HashSet<String>,
    pub self_chat: bool,
    pub groups_enabled: bool,
    pub auto_approve_permissions: bool,
    pub rate_limit_ms: u64,
    pub max_upload_bytes: usize,
}

impl Config {
    /// Load configuration from environment variables and, when present, fall back to
    /// the standard systemd EnvironmentFile (`~/.config/opencode-wa.env`).
    pub fn load() -> Self {
        load_env_file_if_present(&default_env_file());

        let home = env::var("HOME").unwrap_or_else(|_| "/home/kk".to_string());
        let data_dir = env_path("WA_DATA_DIR")
            .unwrap_or_else(|| PathBuf::from(format!("{home}/.local/share/opencode-whatsapp")));

        let opencode_url = env::var("OPENCODE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:49374".to_string())
            .trim_end_matches('/')
            .to_string();

        let opencode_state_file = env_path("OPENCODE_STATE_FILE")
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from(format!("{home}/.local/state/opencode/service.json")));
        let opencode_config_service_file = env_path("OPENCODE_CONFIG_SERVICE_FILE")
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from(format!("{home}/.config/opencode/service.json")));
        let opencode_directory = env::var("OPENCODE_DIRECTORY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| home.clone());
        let opencode_password = env::var("OPENCODE_SERVER_PASSWORD")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let api_host = env::var("WA_API_HOST")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let api_port = env::var("WA_API_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(49375);
        let bridge_api_url = env::var("WA_BRIDGE_API_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("http://{api_host}:{api_port}"))
            .trim_end_matches('/')
            .to_string();

        let allowed_users = env::var("WHATSAPP_ALLOWED_USERS")
            .unwrap_or_default()
            .split(',')
            .map(normalize_digits)
            .filter(|d| !d.is_empty())
            .collect();

        Self {
            data_dir,
            opencode_url,
            opencode_state_file,
            opencode_config_service_file,
            opencode_directory,
            opencode_password,
            opencode_wait_timeout_ms: parse_u64_env("OPENCODE_WAIT_TIMEOUT_MS", 300_000),
            api_host,
            api_port,
            bridge_api_url,
            allowed_users,
            self_chat: parse_bool_env("WHATSAPP_SELF_CHAT", false),
            groups_enabled: parse_bool_env("GROUPS_ENABLED", false),
            auto_approve_permissions: parse_bool_env("AUTO_APPROVE_PERMISSIONS", true),
            rate_limit_ms: parse_u64_env("RATE_LIMIT_MS", 2000),
            max_upload_bytes: 25 * 1024 * 1024,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("whatsapp.db")
    }

    pub fn status_file(&self) -> PathBuf {
        self.data_dir.join("status.json")
    }

    pub fn sessions_file(&self) -> PathBuf {
        self.data_dir.join("sessions.json")
    }

    pub fn reply_jids_file(&self) -> PathBuf {
        self.data_dir.join("reply-jids.json")
    }

    pub fn pending_turns_file(&self) -> PathBuf {
        self.data_dir.join("pending-turns.json")
    }

    pub fn messages_log_file(&self) -> PathBuf {
        self.data_dir.join("messages.jsonl")
    }

    pub fn allowed_users_sorted(&self) -> Vec<String> {
        let mut out: Vec<String> = self.allowed_users.iter().cloned().collect();
        out.sort();
        out
    }
}

pub fn normalize_digits(raw: &str) -> String {
    let bare = raw.split('@').next().unwrap_or("");
    let user_part = bare.split(':').next().unwrap_or("");
    user_part.chars().filter(|c| c.is_ascii_digit()).collect()
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn default_env_file() -> PathBuf {
    if let Ok(explicit) = env::var("WA_ENV_FILE")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/home/kk".to_string());
    PathBuf::from(format!("{home}/.config/opencode-wa.env"))
}

fn load_env_file_if_present(path: &Path) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() && env::var_os(key).is_none() {
            // SAFETY: Single-threaded CLI startup before spawning worker tasks.
            unsafe {
                env::set_var(key, val);
            }
        }
    }
}

fn parse_bool_env(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(val) => {
            let v = val.trim().to_ascii_lowercase();
            if v.is_empty() {
                default
            } else {
                matches!(v.as_str(), "1" | "true" | "yes" | "on")
            }
        }
        Err(_) => default,
    }
}

fn parse_u64_env(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_digits_strips_jid_device_and_plus() {
        assert_eq!(normalize_digits("+91 93926-16994"), "919392616994");
        assert_eq!(
            normalize_digits("916281165645:70@s.whatsapp.net"),
            "916281165645"
        );
        assert_eq!(normalize_digits("192680906735851@lid"), "192680906735851");
        assert_eq!(normalize_digits(""), "");
    }
}
