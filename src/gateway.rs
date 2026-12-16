use std::net::SocketAddr;
use std::path::Path;

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use log::{error, info};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::mcp::guess_mime;
use crate::state::{AppState, ResolveTargetError};
use crate::wa::{BridgeController, SendMediaRequest};

#[derive(Clone)]
struct GatewayState {
    app: AppState,
    controller: BridgeController,
    shutdown_tx: mpsc::Sender<()>,
}

#[derive(Deserialize)]
struct SendMessageBody {
    text: Option<String>,
    to: Option<String>,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct SendFileBody {
    to: Option<String>,
    session_id: Option<String>,
    filename: Option<String>,
    mimetype: Option<String>,
    data_base64: Option<String>,
    path: Option<String>,
    caption: Option<String>,
    #[serde(default)]
    as_document: bool,
    #[serde(default)]
    ptt: bool,
}

#[derive(Deserialize)]
struct MessagesQuery {
    chat: Option<String>,
    session_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct PairCodeBody {
    phone: Option<String>,
    custom_code: Option<String>,
}

pub async fn run_gateway_server(
    app: AppState,
    controller: BridgeController,
    shutdown_tx: mpsc::Sender<()>,
) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{}:{}", app.config.api_host, app.config.api_port).parse()?;
    let state = GatewayState {
        app,
        controller,
        shutdown_tx,
    };

    let router = Router::new()
        .route("/health", get(health_handler))
        .route("/status", get(status_handler))
        .route("/chats", get(chats_handler))
        .route("/messages", get(messages_handler))
        .route("/send-message", post(send_message_handler))
        .route("/send-file", post(send_file_handler))
        .route("/pair-code", post(pair_code_handler))
        .route("/logout", post(logout_handler))
        .layer(DefaultBodyLimit::max(36 * 1024 * 1024))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("[WA] Local HTTP gateway listening on http://{addr}");
    axum::serve(listener, router).await?;
    Ok(())
}

async fn health_handler(State(gw): State<GatewayState>) -> Json<Value> {
    let status = gw.app.current_status();
    let connected = gw.controller.is_ready().await;
    let active_turns: Vec<Value> = gw
        .app
        .active_turn_list()
        .into_iter()
        .map(|(sid, digits)| json!({ "session_id": sid, "digits": digits }))
        .collect();

    Json(json!({
        "ok": connected,
        "state": status.state,
        "connected_user": status.connected_user,
        "allowed_users": gw.app.config.allowed_users_sorted(),
        "self_chat": gw.app.config.self_chat,
        "groups_enabled": gw.app.config.groups_enabled,
        "active_turns": active_turns,
    }))
}

async fn status_handler(State(gw): State<GatewayState>) -> Json<Value> {
    let mut status = serde_json::to_value(gw.app.current_status()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = status.as_object_mut() {
        obj.insert("ok".to_string(), json!(gw.controller.is_ready().await));
        obj.insert(
            "allowed_users".to_string(),
            json!(gw.app.config.allowed_users_sorted()),
        );
    }
    Json(status)
}

async fn chats_handler(State(gw): State<GatewayState>) -> Json<Value> {
    Json(json!({ "chats": gw.app.list_chats() }))
}

async fn messages_handler(
    State(gw): State<GatewayState>,
    Query(q): Query<MessagesQuery>,
) -> Response {
    let filter_chat = if let Some(ref sid) = q.session_id.as_deref().filter(|s| !s.trim().is_empty())
    {
        match gw
            .app
            .resolve_outbound_target(q.chat.as_deref(), Some(sid))
        {
            Ok(target) => Some(target.digits),
            Err(err) => return resolve_error_response(err),
        }
    } else {
        q.chat
    };

    let limit = q.limit.unwrap_or(20).clamp(1, 200);
    let items = gw.app.read_messages(filter_chat.as_deref(), limit);
    Json(json!({ "messages": items })).into_response()
}

async fn send_message_handler(
    State(gw): State<GatewayState>,
    Json(body): Json<SendMessageBody>,
) -> Response {
    if !gw.controller.is_ready().await {
        let st = gw.app.current_status().state;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": format!("WhatsApp bridge is not connected (state={st})") })),
        )
            .into_response();
    }

    let text = body.text.as_deref().map(str::trim).unwrap_or("");
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "text is required" })),
        )
            .into_response();
    }

    let target = match gw
        .app
        .resolve_outbound_target(body.to.as_deref(), body.session_id.as_deref())
    {
        Ok(t) => t,
        Err(err) => return resolve_error_response(err),
    };

    match gw
        .controller
        .send_markdown_text(&target.digits, &target.jid, text, body.session_id.as_deref())
        .await
    {
        Ok(()) => {
            info!("[WA] Outbound message to {} ({} chars)", target.digits, text.len());
            Json(json!({ "ok": true, "to": target.digits, "jid": target.jid })).into_response()
        }
        Err(err) => {
            error!("[WA] send-message to {} failed: {err}", target.digits);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

async fn send_file_handler(
    State(gw): State<GatewayState>,
    Json(body): Json<SendFileBody>,
) -> Response {
    if !gw.controller.is_ready().await {
        let st = gw.app.current_status().state;
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": format!("WhatsApp bridge is not connected (state={st})") })),
        )
            .into_response();
    }

    let target = match gw
        .app
        .resolve_outbound_target(body.to.as_deref(), body.session_id.as_deref())
    {
        Ok(t) => t,
        Err(err) => return resolve_error_response(err),
    };

    let max_bytes = gw.app.config.max_upload_bytes;
    let (bytes, filename, mimetype) = if let Some(b64) = body.data_base64.as_deref().filter(|s| !s.is_empty()) {
        let Ok(decoded) = STANDARD.decode(b64) else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid data_base64" })),
            )
                .into_response();
        };
        let fname = body
            .filename
            .as_deref()
            .and_then(|f| Path::new(f).file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "attachment".to_string());
        let mime = body
            .mimetype
            .unwrap_or_else(|| guess_mime(Path::new(&fname)));
        (decoded, fname, mime)
    } else if let Some(local_path) = body.path.as_deref().filter(|s| !s.trim().is_empty()) {
        let p = Path::new(local_path);
        let Ok(bytes) = tokio::fs::read(p).await else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Cannot read file '{}'", p.display()) })),
            )
                .into_response();
        };
        let fname = body
            .filename
            .as_deref()
            .and_then(|f| Path::new(f).file_name())
            .or_else(|| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "attachment".to_string());
        let mime = body.mimetype.unwrap_or_else(|| guess_mime(p));
        (bytes, fname, mime)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Either data_base64 or path is required" })),
        )
            .into_response();
    };

    if bytes.is_empty() || bytes.len() > max_bytes {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("File must be between 1 and {max_bytes} bytes") })),
        )
            .into_response();
    }

    let req = SendMediaRequest {
        target_digits: target.digits.clone(),
        target_jid: target.jid.clone(),
        bytes,
        filename: filename.clone(),
        mimetype: mimetype.clone(),
        caption: body.caption,
        as_document: body.as_document,
        ptt: body.ptt,
        session_id: body.session_id,
    };
    let byte_len = req.bytes.len();
    match gw.controller.send_media(req).await {
        Ok(kind) => {
            info!(
                "[WA] Outbound {kind} '{filename}' ({byte_len} bytes) to {}",
                target.digits
            );
            Json(json!({
                "ok": true,
                "to": target.digits,
                "jid": target.jid,
                "kind": kind,
                "filename": filename,
                "bytes": byte_len,
            }))
            .into_response()
        }
        Err(err) => {
            error!("[WA] send-file '{filename}' to {} failed: {err}", target.digits);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

async fn pair_code_handler(
    State(gw): State<GatewayState>,
    Json(body): Json<PairCodeBody>,
) -> Response {
    let Some(phone) = body.phone.filter(|p| !p.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Field 'phone' is required (country code + number, digits only)" })),
        )
            .into_response();
    };

    match gw
        .controller
        .request_pair_code(&phone, body.custom_code)
        .await
    {
        Ok(code) => Json(json!({
            "ok": true,
            "pair_code": code,
            "status": gw.app.current_status(),
        }))
        .into_response(),
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.contains("already linked") {
                StatusCode::CONFLICT
            } else if msg.contains("Invalid phone") {
                StatusCode::BAD_REQUEST
            } else if msg.contains("not initialized") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            (status, Json(json!({ "error": msg }))).into_response()
        }
    }
}

async fn logout_handler(State(gw): State<GatewayState>) -> Response {
    match gw.controller.logout_and_clear(&gw.app).await {
        Ok(()) => {
            let _ = gw.shutdown_tx.send(()).await;
            Json(json!({ "ok": true, "state": "logged_out" })).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn resolve_error_response(err: ResolveTargetError) -> Response {
    let status = match err {
        ResolveTargetError::Forbidden(_) | ResolveTargetError::NotAllowed(_) => {
            StatusCode::FORBIDDEN
        }
        ResolveTargetError::Ambiguous(_) => StatusCode::CONFLICT,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}
