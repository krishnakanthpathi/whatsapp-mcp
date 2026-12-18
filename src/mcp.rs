use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::config::Config;

const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

pub fn mcp_tools_schema() -> Vec<Value> {
    vec![
        json!({
            "name": "whatsapp_send_file",
            "description": "Send a local file (image, audio, video, PDF, document, etc.) over WhatsApp via tvbox-wa-bridge. Pass session_id (and/or explicit to) so files stay locked to the caller's own chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path to the local file on tvbox to send."
                    },
                    "caption": {
                        "type": "string",
                        "description": "Optional caption text shown with the file."
                    },
                    "to": {
                        "type": "string",
                        "description": "Recipient phone number in international format without + (must be in WHATSAPP_ALLOWED_USERS)."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "REQUIRED during a WhatsApp session: copy exact OpenCode session ID (ses_...) from your [WhatsApp chat=... session_id=...] prompt header to lock files strictly to that chat."
                    },
                    "as_document": {
                        "type": "boolean",
                        "description": "Set true to force sending media as a raw file attachment instead of preview."
                    },
                    "ptt": {
                        "type": "boolean",
                        "description": "Set true when sending an audio file as a WhatsApp voice note."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_send_message",
            "description": "Send a WhatsApp text message via tvbox-wa-bridge. Pass session_id (and/or explicit to) so replies stay locked to the caller's own chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Message text to send."
                    },
                    "to": {
                        "type": "string",
                        "description": "Allowed recipient phone number without +."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "REQUIRED during a WhatsApp session: copy exact OpenCode session ID (ses_...) from your [WhatsApp chat=... session_id=...] prompt header to lock messages strictly to that chat."
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_status",
            "description": "Check WhatsApp bridge connection state, linked phone user, active turns, and allowed recipient numbers.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_list_chats",
            "description": "List known allowed WhatsApp chats, bound OpenCode session IDs, and last logged message previews.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "whatsapp_read_messages",
            "description": "Read recent inbound/outbound WhatsApp bridge message logs, optionally filtered by chat phone digits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chat": {
                        "type": "string",
                        "description": "Optional phone number digits without + to filter messages for."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "OpenCode session ID (ses_...) to lock message reads to that session's chat."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Maximum number of recent messages to return (default 20)."
                    }
                },
                "additionalProperties": false
            }
        }),
    ]
}

pub fn run_stdio_mcp(config: &Config) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    let base_url = config.bridge_api_url.clone();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(msg_id) = msg.get("id").cloned().filter(|v| !v.is_null()) else {
            continue;
        };

        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2024-11-05");
                json!({
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "protocolVersion": proto,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "whatsapp", "version": env!("CARGO_PKG_VERSION") }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": msg_id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": { "tools": mcp_tools_schema() }
            }),
            "tools/call" => {
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let tool_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let call_result = runtime.block_on(handle_tool_call(
                    &http,
                    &base_url,
                    tool_name,
                    &tool_args,
                ));
                let result = match call_result {
                    Ok(val) => json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() }],
                        "isError": false
                    }),
                    Err(err) => json!({
                        "content": [{ "type": "text", "text": format!("Error: {err}") }],
                        "isError": true
                    }),
                };
                json!({ "jsonrpc": "2.0", "id": msg_id, "result": result })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": msg_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}

async fn handle_tool_call(
    http: &reqwest::Client,
    base_url: &str,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let default_sid = env::var("WA_SESSION_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let session_id = args
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or(default_sid);

    match name {
        "whatsapp_status" => bridge_req(http, reqwest::Method::GET, base_url, "/health", None, 10).await,
        "whatsapp_list_chats" => bridge_req(http, reqwest::Method::GET, base_url, "/chats", None, 10).await,
        "whatsapp_read_messages" => {
            let chat = args.get("chat").and_then(|v| v.as_str()).unwrap_or("").trim();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).clamp(1, 200);
            let mut query = format!("/messages?limit={limit}");
            if !chat.is_empty() {
                query.push_str(&format!("&chat={chat}"));
            }
            if let Some(ref sid) = session_id {
                query.push_str(&format!("&session_id={sid}"));
            }
            bridge_req(http, reqwest::Method::GET, base_url, &query, None, 10).await
        }
        "whatsapp_send_message" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("text is required"))?;
            let payload = json!({
                "to": args.get("to").cloned().unwrap_or(Value::Null),
                "session_id": session_id,
                "text": text,
            });
            bridge_req(http, reqwest::Method::POST, base_url, "/send-message", Some(payload), 45).await
        }
        "whatsapp_send_file" => {
            let raw_path = args
                .get("path")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("path is required"))?;
            let expanded = expand_tilde(raw_path);
            let canonical = std::fs::canonicalize(&expanded)
                .map_err(|e| anyhow::anyhow!("File not found '{}': {e}", expanded.display()))?;
            let meta = std::fs::metadata(&canonical)?;
            if !meta.is_file() {
                anyhow::bail!("Not a file: {}", canonical.display());
            }
            let size = meta.len() as usize;
            if size == 0 || size > MAX_FILE_BYTES {
                anyhow::bail!("File size {size} bytes must be between 1 and {MAX_FILE_BYTES} bytes");
            }
            let filename = canonical
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "attachment".to_string());
            let mimetype = guess_mime(&canonical);
            let bytes = tokio::fs::read(&canonical).await?;
            let payload = json!({
                "to": args.get("to").cloned().unwrap_or(Value::Null),
                "session_id": session_id,
                "filename": filename,
                "mimetype": mimetype,
                "data_base64": STANDARD.encode(&bytes),
                "caption": args.get("caption").cloned().unwrap_or(Value::Null),
                "as_document": args.get("as_document").and_then(|v| v.as_bool()).unwrap_or(false),
                "ptt": args.get("ptt").and_then(|v| v.as_bool()).unwrap_or(false),
            });
            bridge_req(http, reqwest::Method::POST, base_url, "/send-file", Some(payload), 60).await
        }
        _ => Err(anyhow::anyhow!("Unknown tool: {name}")),
    }
}

async fn bridge_req(
    http: &reqwest::Client,
    method: reqwest::Method,
    base_url: &str,
    path: &str,
    payload: Option<Value>,
    timeout_secs: u64,
) -> Result<Value> {
    let mut req = http
        .request(method, format!("{base_url}{path}"))
        .timeout(Duration::from_secs(timeout_secs));
    if let Some(body) = payload {
        req = req.json(&body);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("WhatsApp bridge unreachable at {base_url}: {e}"))?;
    let status = resp.status();
    let raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("Bridge HTTP {}: {raw}", status.as_u16());
    }
    if raw.trim().is_empty() {
        Ok(json!({}))
    } else {
        Ok(serde_json::from_str(&raw)?)
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

pub fn guess_mime(path: &std::path::Path) -> String {
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    match ext.as_str() {
        ".md" => return "text/markdown".to_string(),
        ".csv" => return "text/csv".to_string(),
        ".json" => return "application/json".to_string(),
        ".log" => return "text/plain".to_string(),
        ".ogg" | ".opus" => return "audio/ogg".to_string(),
        ".m4a" => return "audio/mp4".to_string(),
        ".mp3" => return "audio/mpeg".to_string(),
        ".wav" => return "audio/wav".to_string(),
        ".webp" => return "image/webp".to_string(),
        ".png" => return "image/png".to_string(),
        ".jpg" | ".jpeg" => return "image/jpeg".to_string(),
        ".mp4" => return "video/mp4".to_string(),
        ".pdf" => return "application/pdf".to_string(),
        ".zip" => return "application/zip".to_string(),
        _ => {}
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_includes_all_five_tools() {
        let names: Vec<&str> = mcp_tools_schema()
            .into_iter()
            .filter_map(|v| v.get("name").and_then(|n| n.as_str()).map(ToString::to_string))
            .collect::<Vec<_>>()
            .leak()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            names,
            vec![
                "whatsapp_send_file",
                "whatsapp_send_message",
                "whatsapp_status",
                "whatsapp_list_chats",
                "whatsapp_read_messages",
            ]
        );
    }

    #[test]
    fn guess_mime_handles_audio_and_docs() {
        assert_eq!(guess_mime(std::path::Path::new("song.m4a")), "audio/mp4");
        assert_eq!(guess_mime(std::path::Path::new("voice.opus")), "audio/ogg");
        assert_eq!(guess_mime(std::path::Path::new("notes.md")), "text/markdown");
    }
}
