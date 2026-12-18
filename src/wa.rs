use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use log::{error, info, warn};
use qrcode::QrCode;
use qrcode::render::{svg, unicode};
use tokio::sync::{Mutex, RwLock, mpsc};
use whatsapp_rust::features::PresencePolicy;
use whatsapp_rust::media::{self, AudioOptions, DocumentOptions, ImageOptions, VideoOptions};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::prelude::*;
use whatsapp_rust::send::{SendOptions, SendRequest};
use whatsapp_rust::wacore::download::MediaType;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::waproto::whatsapp as wa;

use crate::config::{Config, normalize_digits};
use crate::gateway;
use crate::markdown::{chunk_text, format_whatsapp_markdown};
use crate::opencode::{OpenCodeClient, extract_assistant_reply};
use crate::state::{AppState, LoggedMessage, PendingTurn, now_unix_secs};

pub struct SendMediaRequest {
    pub target_digits: String,
    pub target_jid: String,
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mimetype: String,
    pub caption: Option<String>,
    pub as_document: bool,
    pub ptt: bool,
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct BridgeController {
    client: Arc<RwLock<Option<Arc<Client>>>>,
    app: AppState,
}

impl BridgeController {
    pub fn new(app: AppState) -> Self {
        Self {
            client: Arc::new(RwLock::new(None)),
            app,
        }
    }

    pub async fn set_client(&self, client: Arc<Client>) {
        *self.client.write().await = Some(client);
    }

    pub async fn clear_client(&self) {
        *self.client.write().await = None;
    }

    pub async fn get_client(&self) -> Option<Arc<Client>> {
        self.client.read().await.clone()
    }

    pub async fn is_ready(&self) -> bool {
        let Some(client) = self.get_client().await else {
            return false;
        };
        client.is_session_ready() && client.is_logged_in()
    }

    pub async fn send_markdown_text(
        &self,
        target_digits: &str,
        target_jid: &str,
        text: &str,
        session_id: Option<&str>,
    ) -> Result<()> {
        let client = self
            .get_client()
            .await
            .ok_or_else(|| anyhow!("WhatsApp client is not connected"))?;
        let jid: Jid = target_jid
            .parse()
            .with_context(|| format!("Invalid JID '{target_jid}'"))?;

        let formatted = format_whatsapp_markdown(text);
        if formatted.is_empty() {
            return Ok(());
        }
        for chunk in chunk_text(&formatted, 3800) {
            send_message_tracked(&client, &self.app, jid.clone(), wa::Message::text(&chunk))
                .await
                .map_err(|e| anyhow!("WhatsApp send_message failed: {e}"))?;
        }

        self.app.append_message_log(LoggedMessage {
            ts: Utc::now().to_rfc3339(),
            direction: "outbound".to_string(),
            chat_digits: target_digits.to_string(),
            sender_digits: normalize_digits(
                &client
                    .pn()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
            ),
            kind: "text".to_string(),
            text: Some(formatted),
            filename: None,
            session_id: session_id.map(String::from),
        });
        Ok(())
    }

    pub async fn send_media(&self, req: SendMediaRequest) -> Result<&'static str> {
        let client = self
            .get_client()
            .await
            .ok_or_else(|| anyhow!("WhatsApp client is not connected"))?;
        let jid: Jid = req
            .target_jid
            .parse()
            .with_context(|| format!("Invalid JID '{}'", req.target_jid))?;

        let clean_mime = req.mimetype.to_ascii_lowercase();
        let clean_caption = req
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(format_whatsapp_markdown);

        let (kind, msg): (&'static str, wa::Message) = if !req.as_document
            && clean_mime.starts_with("image/")
            && clean_mime != "image/svg+xml"
        {
            let upload = client
                .upload(req.bytes, MediaType::Image, Default::default())
                .await
                .map_err(|e| anyhow!("Image upload failed: {e}"))?;
            let mut opts = ImageOptions::default();
            opts.caption = clean_caption.clone();
            opts.mimetype = Some(clean_mime);
            ("image", media::image_message(upload, opts))
        } else if !req.as_document && clean_mime.starts_with("video/") {
            let upload = client
                .upload(req.bytes, MediaType::Video, Default::default())
                .await
                .map_err(|e| anyhow!("Video upload failed: {e}"))?;
            let mut opts = VideoOptions::default();
            opts.caption = clean_caption.clone();
            opts.mimetype = Some(clean_mime);
            ("video", media::video_message(upload, opts))
        } else if !req.as_document && clean_mime.starts_with("audio/") {
            let upload = client
                .upload(req.bytes, MediaType::Audio, Default::default())
                .await
                .map_err(|e| anyhow!("Audio upload failed: {e}"))?;
            let mut opts = AudioOptions::default();
            opts.mimetype = Some(clean_mime);
            opts.ptt = Some(req.ptt);
            ("audio", media::audio_message(upload, opts))
        } else {
            let upload = client
                .upload(req.bytes, MediaType::Document, Default::default())
                .await
                .map_err(|e| anyhow!("Document upload failed: {e}"))?;
            let mut opts = DocumentOptions::default();
            opts.mimetype = Some(clean_mime);
            opts.file_name = Some(req.filename.clone());
            opts.caption = clean_caption.clone();
            ("document", media::document_message(upload, opts))
        };

        send_message_tracked(&client, &self.app, jid, msg)
            .await
            .map_err(|e| anyhow!("WhatsApp media send failed: {e}"))?;

        self.app.append_message_log(LoggedMessage {
            ts: Utc::now().to_rfc3339(),
            direction: "outbound".to_string(),
            chat_digits: req.target_digits,
            sender_digits: normalize_digits(
                &client
                    .pn()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
            ),
            kind: kind.to_string(),
            text: clean_caption,
            filename: Some(req.filename),
            session_id: req.session_id,
        });

        Ok(kind)
    }

    pub async fn logout_and_clear(&self, app: &AppState) -> Result<()> {
        if let Some(client) = self.get_client().await {
            let report = client.logout().await;
            info!("[WA] Logout deregistration: {:?}", report.deregistration);
        }
        self.clear_client().await;
        app.clear_local_auth()?;
        Ok(())
    }

    pub async fn request_pair_code(
        &self,
        raw_phone: &str,
        custom_code: Option<String>,
    ) -> Result<String> {
        let digits = normalize_digits(raw_phone);
        if digits.len() < 7 {
            return Err(anyhow!(
                "Invalid phone number '{raw_phone}'. Include country code without '+' (e.g. 919876543210)."
            ));
        }

        let client = self
            .get_client()
            .await
            .ok_or_else(|| anyhow!("WhatsApp client is not initialized yet"))?;

        if client.is_logged_in() {
            return Err(anyhow!(
                "Bridge is already linked; logout first before requesting a pairing code"
            ));
        }

        let opts = PairCodeOptions {
            phone_number: digits.clone(),
            custom_code,
            ..Default::default()
        };

        match client.pair_with_code(opts).await {
            Ok(code) => {
                info!("[WA] Generated 8-character pair code for {digits}: {code}");
                self.app.update_status(|s| {
                    s.state = "qr".to_string();
                    s.pair_code = Some(code.clone());
                    s.last_error = None;
                });
                Ok(code)
            }
            Err(err) => {
                let msg = format!("Pair code request failed: {err}");
                warn!("[WA] {msg}");
                self.app.update_status(|s| s.last_error = Some(msg.clone()));
                Err(anyhow!(msg))
            }
        }
    }
}

async fn send_message_tracked(
    client: &Client,
    app: &AppState,
    jid: Jid,
    msg: wa::Message,
) -> Result<String> {
    let msg_id = client.generate_message_id();
    app.record_sent_id(msg_id.as_ref());
    let sent = client
        .send(
            SendRequest::new(&jid, msg)
                .with_options(SendOptions::default().with_message_id(msg_id)),
        )
        .await
        .map_err(|e| anyhow!("{e}"))?;
    Ok(sent.message_id.as_str().to_string())
}

struct ChatTask {
    chat_key: String,
    digits: String,
    reply_jid: Jid,
    text: String,
}

type ChatQueues = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<ChatTask>>>>;

pub async fn run_serve(config: Config) -> Result<()> {
    let app = AppState::load(config)?;
    app.update_status(|s| {
        s.state = "starting".to_string();
        s.qr_svg = None;
        s.qr_text = None;
        s.pair_code = None;
        s.last_error = None;
    });

    info!(
        "[BOOT] tvbox-wa-bridge starting (allowed={}, selfChat={}, groups={})",
        if app.config.allowed_users.is_empty() {
            "NONE".to_string()
        } else {
            app.config.allowed_users_sorted().join(",")
        },
        app.config.self_chat,
        app.config.groups_enabled
    );

    let controller = BridgeController::new(app.clone());
    let opencode = OpenCodeClient::new(app.config.clone());
    let started_at_unix = now_unix_secs();
    let recovered_once = Arc::new(AtomicBool::new(false));
    let chat_queues: ChatQueues = Arc::new(Mutex::new(HashMap::new()));

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(4);

    // Spawn OpenCode SSE auto-approver & form-canceller
    let oc_sse = opencode.clone();
    let app_sse = app.clone();
    tokio::spawn(async move {
        oc_sse.run_event_loop(app_sse).await;
    });

    // Spawn loopback HTTP gateway
    let gw_app = app.clone();
    let gw_ctrl = controller.clone();
    let gw_shutdown = shutdown_tx.clone();
    tokio::spawn(async move {
        if let Err(err) = gateway::run_gateway_server(gw_app, gw_ctrl, gw_shutdown).await {
            error!("[WA] HTTP gateway error: {err}");
        }
    });

    let store = SqliteStore::open(
        app.config
            .db_path()
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 DB path"))?,
    )
    .await
    .context("Failed to open WhatsApp SQLite store")?;

    let app_ev = app.clone();
    let ctrl_ev = controller.clone();
    let oc_ev = opencode.clone();
    let queues_ev = chat_queues.clone();
    let shutdown_ev = shutdown_tx.clone();
    let recovered_ev = recovered_once.clone();

    let bot = build_bot(store)
        .on_event_for(
            &[
                EventKind::PairingQrCode,
                EventKind::PairingCode,
                EventKind::PairingQrCodesExhausted,
                EventKind::PairSuccess,
                EventKind::PairError,
                EventKind::Connected,
                EventKind::Disconnected,
                EventKind::LoggedOut,
                EventKind::StreamReplaced,
                EventKind::TemporaryBan,
                EventKind::Messages,
            ],
            move |event, client| {
                let app = app_ev.clone();
                let ctrl = ctrl_ev.clone();
                let oc = oc_ev.clone();
                let queues = queues_ev.clone();
                let sd_tx = shutdown_ev.clone();
                let recovered = recovered_ev.clone();
                async move {
                    handle_serve_event(
                        &event,
                        &client,
                        &app,
                        &ctrl,
                        &oc,
                        &queues,
                        &sd_tx,
                        &recovered,
                        started_at_unix,
                    )
                    .await;
                }
            },
        )
        .build()
        .await
        .context("Failed to build WhatsApp bot")?;

    controller.set_client(bot.client()).await;
    let mut handle = bot.spawn();

    tokio::select! {
        _ = &mut handle => {
            info!("[WA] Bot loop exited");
        }
        _ = shutdown_rx.recv() => {
            info!("[WA] Shutdown requested via API/logout");
            let _ = handle.shutdown().await;
        }
        _ = whatsapp_rust::shutdown_signal() => {
            info!("[WA] Received OS signal, shutting down cleanly...");
            app.update_status(|s| {
                s.state = "stopped".to_string();
                s.qr_svg = None;
                s.qr_text = None;
                s.pair_code = None;
            });
            let _ = handle.shutdown().await;
        }
    }

    Ok(())
}

pub async fn run_login(
    config: Config,
    phone: Option<String>,
    custom_code: Option<String>,
) -> Result<()> {
    let app = AppState::load(config)?;
    let store = SqliteStore::open(
        app.config
            .db_path()
            .to_str()
            .ok_or_else(|| anyhow!("Non-UTF8 DB path"))?,
    )
    .await
    .context("Failed to open WhatsApp SQLite store")?;

    let app_ev = app.clone();
    let (done_tx, mut done_rx) = mpsc::channel::<Result<String>>(2);

    let mut builder = build_bot(store).on_event_for(
        &[
            EventKind::PairingQrCode,
            EventKind::PairingCode,
            EventKind::PairingQrCodesExhausted,
            EventKind::PairSuccess,
            EventKind::PairError,
            EventKind::Connected,
            EventKind::LoggedOut,
        ],
        move |event, client| {
            let app = app_ev.clone();
            let tx = done_tx.clone();
            async move {
                match &*event {
                    Event::PairingQrCode(qr) => {
                        render_qr_terminal_and_status(&app, &qr.code, qr.timeout.as_secs());
                    }
                    Event::PairingCode(code_ev) => {
                        println!("\n[WA] Enter this 8-character pair code on your phone:");
                        println!("     WhatsApp -> Settings -> Linked Devices -> Link a Device -> Link with phone number instead\n");
                        println!("     >>> {} <<<\n", code_ev.code);
                        app.update_status(|s| {
                            s.state = "qr".to_string();
                            s.pair_code = Some(code_ev.code.clone());
                            s.last_error = None;
                        });
                    }
                    Event::PairSuccess(info) => {
                        println!("[WA] Paired successfully as {}", info.id);
                    }
                    Event::Connected(_) => {
                        let user_str = client
                            .pn()
                            .map(|j| j.to_string())
                            .unwrap_or_else(|| "connected".to_string());
                        app.update_status(|s| {
                            s.state = "open".to_string();
                            s.connected_user = Some(user_str.clone());
                            s.qr_svg = None;
                            s.qr_text = None;
                            s.pair_code = None;
                            s.last_error = None;
                        });
                        println!("[WA] Connected as {user_str}. Saving credentials...");
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        let _ = tx.send(Ok(user_str)).await;
                    }
                    Event::PairError(err) => {
                        let _ = tx.send(Err(anyhow!("Pair error: {err:?}"))).await;
                    }
                    Event::PairingQrCodesExhausted(_) => {
                        let _ = tx.send(Err(anyhow!("QR codes timed out without scan"))).await;
                    }
                    Event::LoggedOut(info) => {
                        let _ = tx.send(Err(anyhow!("Logged out: {info:?}"))).await;
                    }
                    _ => {}
                }
            }
        },
    );

    if let Some(ref raw_phone) = phone {
        let digits = normalize_digits(raw_phone);
        if digits.is_empty() {
            anyhow::bail!("Invalid --phone number: '{raw_phone}'");
        }
        println!("[WA] Requesting 8-character pair code for {digits} (concurrent with QR)...");
        builder = builder.with_pair_code(PairCodeOptions {
            phone_number: digits,
            custom_code,
            ..Default::default()
        });
    }

    let bot = builder.build().await?;
    let handle = bot.spawn();

    let res = tokio::select! {
        r = done_rx.recv() => r.unwrap_or_else(|| Err(anyhow!("Login channel closed"))),
        _ = whatsapp_rust::shutdown_signal() => Err(anyhow!("Login cancelled by user")),
    };

    let _ = handle.shutdown().await;
    match res {
        Ok(user) => {
            println!("[WA] Login complete ({user}). You can now start or restart tvbox-wa-bridge.service.");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub async fn run_logout(config: Config) -> Result<()> {
    let app = AppState::load(config)?;

    // 1. If the daemon is running, tell it to unlink and stop cleanly first.
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!("{}/logout", app.config.bridge_api_url);
    if let Ok(resp) = http.post(&url).send().await
        && resp.status().is_success()
    {
        println!("[WA] Logged out via running daemon and cleared local credentials.");
        return Ok(());
    }

    // 2. Otherwise, connect briefly with stored DB to deregister this companion device on WhatsApp servers.
    let db = app.config.db_path();
    if db.exists() {
        println!("[WA] Daemon not running; opening stored session to unlink device on WhatsApp...");
        let store = SqliteStore::open(db.to_str().unwrap_or("whatsapp.db")).await?;
        if let Ok(bot) = build_bot(store).build().await {
            let client = bot.client();
            let handle = bot.spawn();
            let _ = tokio::time::timeout(
                Duration::from_secs(12),
                client.wait_for_session_ready(Duration::from_secs(10)),
            )
            .await;
            let report = client.logout().await;
            println!("[WA] Server unlink result: {:?}", report.deregistration);
            let _ = handle.shutdown().await;
        }
    }

    app.clear_local_auth()?;
    println!("[WA] Local auth database, sessions, and status cleared.");
    Ok(())
}

pub async fn run_status(config: Config) -> Result<()> {
    let app = AppState::load(config)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()?;

    match http
        .get(format!("{}/health", app.config.bridge_api_url))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let val: serde_json::Value = resp.json().await.unwrap_or_default();
            println!("Bridge API: RUNNING ({})", app.config.bridge_api_url);
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        _ => {
            let st = app.current_status();
            println!("Bridge API: OFFLINE ({})", app.config.bridge_api_url);
            println!(
                "Stored status: state={} connected_user={:?} updated_at={}",
                st.state, st.connected_user, st.updated_at
            );
            println!(
                "Allowed users: {}",
                app.config.allowed_users_sorted().join(", ")
            );
        }
    }

    let oc = OpenCodeClient::new(app.config.clone());
    match oc.info().await {
        Ok(info) => println!(
            "OpenCode: ONLINE v{} on {}",
            info.get("version").and_then(|v| v.as_str()).unwrap_or("?"),
            info.get("hostname").and_then(|v| v.as_str()).unwrap_or("tvbox")
        ),
        Err(err) => println!("OpenCode: UNREACHABLE ({err})"),
    }
    Ok(())
}

fn build_bot(store: SqliteStore) -> BotBuilder<
    whatsapp_rust::bot::Provided,
    whatsapp_rust::bot::Provided,
    whatsapp_rust::bot::Provided,
    whatsapp_rust::bot::Provided,
> {
    let props = DevicePropsOverride::new()
        .with_os("OpenCode-Bridge")
        .with_platform_type(wa::device_props::PlatformType::CHROME);

    Bot::builder()
        .with_backend(store)
        .skip_history_sync()
        .with_presence_policy(PresencePolicy::Manual)
        .with_device_props(props)
}

#[allow(clippy::too_many_arguments)]
async fn handle_serve_event(
    event: &Event,
    client: &Arc<Client>,
    app: &AppState,
    ctrl: &BridgeController,
    oc: &OpenCodeClient,
    queues: &ChatQueues,
    shutdown_tx: &mpsc::Sender<()>,
    recovered_once: &AtomicBool,
    started_at_unix: i64,
) {
    match event {
        Event::PairingQrCode(qr) => {
            render_qr_terminal_and_status(app, &qr.code, qr.timeout.as_secs());
        }
        Event::PairingCode(code_ev) => {
            info!("[WA] Pair code active: {}", code_ev.code);
            app.update_status(|s| {
                s.state = "qr".to_string();
                s.pair_code = Some(code_ev.code.clone());
            });
        }
        Event::PairSuccess(info) => {
            info!("[WA] Paired as {}", info.id);
        }
        Event::PairError(err) => {
            warn!("[WA] Pair error: {err:?}");
            app.update_status(|s| s.last_error = Some(format!("Pair error: {err:?}")));
        }
        Event::Connected(_) => {
            ctrl.set_client(client.clone()).await;
            let own_pn = client.pn().map(|j| normalize_digits(&j.to_string())).filter(|s| !s.is_empty());
            let own_lid = client.lid().map(|j| normalize_digits(&j.to_string())).filter(|s| !s.is_empty());
            app.sanitize_reply_jids(own_pn.as_deref(), own_lid.as_deref());

            let user_str = client
                .pn()
                .map(|j| j.to_string())
                .unwrap_or_else(|| "connected".to_string());
            info!("[WA] Connected as {user_str}");
            app.update_status(|s| {
                s.state = "open".to_string();
                s.connected_user = Some(user_str);
                s.qr_svg = None;
                s.qr_text = None;
                s.pair_code = None;
                s.last_error = None;
            });

            // Recover any OpenCode reply that finished while the bridge restarted (boot once only).
            if !recovered_once.swap(true, Ordering::AcqRel) {
                let rec_app = app.clone();
                let rec_ctrl = ctrl.clone();
                let rec_oc = oc.clone();
                tokio::spawn(async move {
                    recover_pending_turns(&rec_app, &rec_ctrl, &rec_oc).await;
                });
            }
        }
        Event::Disconnected(disc) => {
            warn!("[WA] Disconnected: {:?}", disc.reason);
            app.update_status(|s| {
                s.state = "reconnecting".to_string();
                s.last_error = Some(format!("Disconnected: {:?}", disc.reason));
            });
        }
        Event::StreamReplaced(_) => {
            warn!("[WA] Stream replaced by another connection");
            app.update_status(|s| {
                s.state = "reconnecting".to_string();
                s.last_error = Some("Stream replaced".to_string());
            });
        }
        Event::TemporaryBan(ban) => {
            error!("[WA] Temporary ban: {ban:?}");
            app.update_status(|s| {
                s.state = "error".to_string();
                s.last_error = Some(format!("Temporary ban: {ban:?}"));
            });
        }
        Event::PairingQrCodesExhausted(_) => {
            warn!("[WA] QR codes expired before scan; stopping until Login is triggered");
            app.update_status(|s| {
                s.state = "stopped".to_string();
                s.qr_svg = None;
                s.qr_text = None;
                s.pair_code = None;
                s.last_error = Some("QR code expired; click Login to generate a fresh QR.".to_string());
            });
        }
        Event::LoggedOut(info) => {
            error!("[WA] Logged out from WhatsApp: {info:?}");
            ctrl.clear_client().await;
            let _ = app.clear_local_auth();
            let _ = shutdown_tx.send(()).await;
        }
        Event::Messages(batch) => {
            for inbound in batch.iter() {
                handle_inbound_message(
                    inbound,
                    client,
                    app,
                    ctrl,
                    oc,
                    queues,
                    started_at_unix,
                )
                .await;
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_inbound_message(
    inbound: &InboundMessage,
    client: &Arc<Client>,
    app: &AppState,
    ctrl: &BridgeController,
    oc: &OpenCodeClient,
    queues: &ChatQueues,
    started_at_unix: i64,
) {
    let info = &inbound.info;
    let src = &info.source;
    let msg_id = info.id.as_str();

    if app.was_sent_by_us(msg_id) {
        return;
    }
    if src.chat.is_status_broadcast() || src.chat.is_newsletter() || info.is_status_stanza {
        return;
    }
    if src.is_group && !app.config.groups_enabled {
        return;
    }
    if src.is_from_me && !app.config.self_chat {
        return;
    }
    let msg_ts = info.timestamp.as_secs();
    if msg_ts > 0 && msg_ts < started_at_unix - 60 {
        return;
    }

    let Some(text) = extract_inbound_text(&inbound.message) else {
        return;
    };

    let own_pn = client
        .pn()
        .map(|j| normalize_digits(&j.to_string()))
        .unwrap_or_default();
    let own_lid = client
        .lid()
        .map(|j| normalize_digits(&j.to_string()))
        .unwrap_or_default();

    let chat_digits = resolve_jid_digits(client, &src.chat, src.recipient_alt.as_ref()).await;
    let sender_digits = if src.is_from_me {
        String::new()
    } else {
        let s = resolve_jid_digits(client, &src.sender, src.sender_alt.as_ref()).await;
        if s.is_empty() { chat_digits.clone() } else { s }
    };
    let recipient_digits = match src.recipient.as_ref() {
        Some(r) => Some(resolve_jid_digits(client, r, src.recipient_alt.as_ref()).await),
        None => None,
    };

    let Some(route) = classify_inbound_route(&InboundIdentity {
        is_from_me: src.is_from_me,
        is_group: src.is_group,
        own_pn: &own_pn,
        own_lid: &own_lid,
        raw_chat: &src.chat.to_string(),
        chat_digits: &chat_digits,
        sender_digits: &sender_digits,
        recipient_digits: recipient_digits.as_deref(),
        self_chat_enabled: app.config.self_chat,
        allowed_users: &app.config.allowed_users,
    }) else {
        if !src.is_from_me {
            info!(
                "[WA] Ignored unauthorized sender digits={} chat={} sender={}",
                sender_digits, src.chat, src.sender
            );
        }
        return;
    };

    let chat_key = route.chat_key;
    let effective_digits = route.effective_digits;
    if !app.check_and_mark_rate_limit(&chat_key) {
        return;
    }

    let reply_jid = src.chat.clone();
    if !src.is_group {
        app.remember_reply_jid(&effective_digits, &reply_jid.to_string());
    }
    info!(
        "[WA] Inbound from {effective_digits} (self={}, chat={}): {}",
        route.is_self_chat,
        src.chat,
        truncate(&text, 120)
    );

    app.append_message_log(LoggedMessage {
        ts: Utc::now().to_rfc3339(),
        direction: "inbound".to_string(),
        chat_digits: effective_digits.clone(),
        sender_digits: effective_digits.clone(),
        kind: "text".to_string(),
        text: Some(text.clone()),
        filename: None,
        session_id: app.get_session_for_chat(&chat_key),
    });

    enqueue_chat_task(
        queues,
        &chat_key.clone(),
        app,
        ctrl,
        oc,
        client,
        ChatTask {
            chat_key,
            digits: effective_digits,
            reply_jid,
            text,
        },
    )
    .await;
}

async fn enqueue_chat_task(
    queues: &ChatQueues,
    chat_key: &str,
    app: &AppState,
    ctrl: &BridgeController,
    oc: &OpenCodeClient,
    client: &Arc<Client>,
    task: ChatTask,
) {
    let sender = {
        let mut map = queues.lock().await;
        if let Some(tx) = map.get(chat_key)
            && !tx.is_closed()
        {
            tx.clone()
        } else {
            let (tx, mut rx) = mpsc::unbounded_channel::<ChatTask>();
            map.insert(chat_key.to_string(), tx.clone());
            let w_app = app.clone();
            let w_ctrl = ctrl.clone();
            let w_oc = oc.clone();
            let w_client = client.clone();
            tokio::spawn(async move {
                while let Some(job) = rx.recv().await {
                    process_chat_task(&w_app, &w_ctrl, &w_oc, &w_client, job).await;
                }
            });
            tx
        }
    };
    let _ = sender.send(task);
}

async fn process_chat_task(
    app: &AppState,
    ctrl: &BridgeController,
    oc: &OpenCodeClient,
    client: &Arc<Client>,
    task: ChatTask,
) {
    let reply_jid_str = task.reply_jid.to_string();
    if handle_slash_command(app, ctrl, oc, &task).await {
        return;
    }

    let _ = client.chatstate().send_composing(&task.reply_jid).await;
    let typing_client = client.clone();
    let typing_jid = task.reply_jid.clone();
    let typing_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(8));
        interval.tick().await;
        loop {
            interval.tick().await;
            let _ = typing_client.chatstate().send_composing(&typing_jid).await;
        }
    });

    let res = oc
        .run_prompt(app, &task.chat_key, &task.digits, &reply_jid_str, &task.text)
        .await;

    typing_task.abort();
    let _ = client.chatstate().send_paused(&task.reply_jid).await;

    let sid = app.get_session_for_chat(&task.chat_key);
    match res {
        Ok(reply) => {
            if let Err(err) = ctrl
                .send_markdown_text(&task.digits, &reply_jid_str, &reply, sid.as_deref())
                .await
            {
                error!("[WA] Failed sending reply to {}: {err}", task.digits);
            } else {
                info!("[WA] Outbound text to {} ({} chars)", task.digits, reply.len());
            }
            if let Some(ref s) = sid {
                app.finish_turn(s, None);
            }
        }
        Err(err) => {
            error!("[OC] Error for {}: {err}", task.digits);
            let _ = ctrl
                .send_markdown_text(
                    &task.digits,
                    &reply_jid_str,
                    &format!("Error: {err}"),
                    sid.as_deref(),
                )
                .await;
            if let Some(ref s) = sid {
                app.finish_turn(s, None);
            }
        }
    }
}

async fn handle_slash_command(
    app: &AppState,
    ctrl: &BridgeController,
    oc: &OpenCodeClient,
    task: &ChatTask,
) -> bool {
    let cmd = task
        .text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let reply_jid_str = task.reply_jid.to_string();
    let sid = app.get_session_for_chat(&task.chat_key);

    match cmd.as_str() {
        "/help" => {
            let msg = "Commands:\n/new or /clear - Start a new OpenCode session\n/status - Check OpenCode server and current session\n/help - Show this help";
            let _ = ctrl
                .send_markdown_text(&task.digits, &reply_jid_str, msg, sid.as_deref())
                .await;
            true
        }
        "/new" | "/clear" => {
            app.remove_session_for_chat(&task.chat_key);
            let _ = ctrl
                .send_markdown_text(
                    &task.digits,
                    &reply_jid_str,
                    "Started a fresh OpenCode session.",
                    None,
                )
                .await;
            true
        }
        "/status" => {
            let msg = match oc.info().await {
                Ok(info) => format!(
                    "OpenCode v{} online on {}\nChat: {}\nSession: {}",
                    info.get("version").and_then(|v| v.as_str()).unwrap_or("?"),
                    info.get("hostname").and_then(|v| v.as_str()).unwrap_or("tvbox"),
                    task.digits,
                    sid.as_deref().unwrap_or("none"),
                ),
                Err(err) => format!("OpenCode unreachable: {err}"),
            };
            let _ = ctrl
                .send_markdown_text(&task.digits, &reply_jid_str, &msg, sid.as_deref())
                .await;
            true
        }
        _ => false,
    }
}

async fn recover_pending_turns(app: &AppState, ctrl: &BridgeController, oc: &OpenCodeClient) {
    let pending: Vec<PendingTurn> = app.take_pending_turns();
    if pending.is_empty() {
        return;
    }
    info!("[OC] Checking {} pending turn(s) after startup...", pending.len());

    for turn in pending {
        // Wait briefly if session is still running after bridge restart.
        for _ in 0..30 {
            match oc.session_is_idle(&turn.session_id).await {
                Ok(Some(_outcome)) => {
                    match oc.fetch_messages(&turn.session_id, 20).await {
                        Ok(msgs) => {
                            let reply =
                                extract_assistant_reply(&msgs, turn.user_msg_id.as_deref());
                            if let Err(err) = ctrl
                                .send_markdown_text(
                                    &turn.digits,
                                    &turn.reply_jid,
                                    &format!("[Recovered reply]\n\n{reply}"),
                                    Some(&turn.session_id),
                                )
                                .await
                            {
                                warn!("[OC] Failed sending recovered reply to {}: {err}", turn.digits);
                            } else {
                                info!(
                                    "[OC] Delivered recovered reply for session {} to {}",
                                    turn.session_id, turn.digits
                                );
                            }
                        }
                        Err(err) => warn!("[OC] Recovery fetch_messages failed: {err}"),
                    }
                    app.finish_turn(&turn.session_id, turn.user_msg_id.as_deref());
                    break;
                }
                Ok(None) => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(err) => {
                    warn!("[OC] Recovery status check failed for {}: {err}", turn.session_id);
                    app.finish_turn(&turn.session_id, turn.user_msg_id.as_deref());
                    break;
                }
            }
        }
    }
}

struct InboundIdentity<'a> {
    is_from_me: bool,
    is_group: bool,
    own_pn: &'a str,
    own_lid: &'a str,
    raw_chat: &'a str,
    chat_digits: &'a str,
    sender_digits: &'a str,
    recipient_digits: Option<&'a str>,
    self_chat_enabled: bool,
    allowed_users: &'a HashSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct InboundRoute {
    effective_digits: String,
    chat_key: String,
    is_self_chat: bool,
}

fn is_self_digits(digits: &str, own_pn: &str, own_lid: &str) -> bool {
    !digits.is_empty()
        && ((!own_pn.is_empty() && digits == own_pn)
            || (!own_lid.is_empty() && digits == own_lid))
}

fn classify_inbound_route(input: &InboundIdentity<'_>) -> Option<InboundRoute> {
    let raw_chat_digits = normalize_digits(input.raw_chat);

    if input.is_from_me {
        if input.is_group || !input.self_chat_enabled {
            return None;
        }
        // Only treat an own-device message as self-chat when the destination CHAT (never sender)
        // is self. Outgoing DMs to contacts have is_from_me=true and chat=peer; ignore them.
        let chat_is_self = is_self_digits(input.chat_digits, input.own_pn, input.own_lid)
            || is_self_digits(&raw_chat_digits, input.own_pn, input.own_lid);
        if !chat_is_self {
            return None;
        }
        if let Some(rd) = input.recipient_digits.filter(|s| !s.is_empty())
            && !is_self_digits(rd, input.own_pn, input.own_lid)
        {
            return None;
        }
        let effective = if !input.own_pn.is_empty() {
            input.own_pn.to_string()
        } else {
            input.own_lid.to_string()
        };
        if effective.is_empty() {
            return None;
        }
        return Some(InboundRoute {
            chat_key: effective.clone(),
            effective_digits: effective,
            is_self_chat: true,
        });
    }

    if input.sender_digits.is_empty() || !input.allowed_users.contains(input.sender_digits) {
        return None;
    }

    // Extra guard for DMs: if chat is a PN JID (@s.whatsapp.net), its digits must match the sender.
    if !input.is_group
        && (input.raw_chat.ends_with("@s.whatsapp.net") || input.raw_chat.ends_with("@c.us"))
        && raw_chat_digits != input.sender_digits
    {
        warn!(
            "[WA] Ignoring DM with mismatched chat={} sender={}",
            input.raw_chat, input.sender_digits
        );
        return None;
    }

    let chat_key = if input.is_group {
        format!("group:{}", input.raw_chat)
    } else {
        input.sender_digits.to_string()
    };

    Some(InboundRoute {
        effective_digits: input.sender_digits.to_string(),
        chat_key,
        is_self_chat: false,
    })
}

async fn resolve_jid_digits(client: &Client, jid: &Jid, alt: Option<&Jid>) -> String {
    if let Some(a) = alt
        && a.server == whatsapp_rust::Server::Pn
    {
        let d = normalize_digits(&a.to_string());
        if !d.is_empty() {
            return d;
        }
    }
    if jid.server == whatsapp_rust::Server::Pn {
        return normalize_digits(&jid.to_string());
    }
    if jid.is_lid()
        && let Ok(Some(entry)) = client.get_lid_pn_entry(jid).await
    {
        return normalize_digits(&entry.phone_number);
    }
    normalize_digits(&jid.to_string())
}

fn extract_inbound_text(msg: &wa::Message) -> Option<String> {
    if let Some(t) = msg.text_content() {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let base = msg.get_base_message();
    let caption = base
        .image_message
        .as_option()
        .and_then(|m| m.caption.as_deref())
        .or_else(|| {
            base.video_message
                .as_option()
                .and_then(|m| m.caption.as_deref())
        })
        .or_else(|| {
            base.document_message
                .as_option()
                .and_then(|m| m.caption.as_deref())
        })?;
    let trimmed = caption.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn render_qr_terminal_and_status(app: &AppState, code: &str, timeout_secs: u64) {
    println!("\n[WA] Scan this QR code in WhatsApp -> Settings -> Linked Devices -> Link a Device (valid {timeout_secs}s):");
    let mut qr_svg = None;
    if let Ok(qr) = QrCode::new(code.as_bytes()) {
        let term = qr
            .render::<unicode::Dense1x2>()
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        println!("{term}");

        let svg_str = qr
            .render::<svg::Color>()
            .min_dimensions(240, 240)
            .dark_color(svg::Color("#000000"))
            .light_color(svg::Color("#ffffff"))
            .build();
        qr_svg = Some(svg_str);
    } else {
        println!("[WA] QR payload: {code}");
    }

    app.update_status(|s| {
        s.state = "qr".to_string();
        s.connected_user = None;
        s.qr_svg = qr_svg.clone();
        s.qr_text = Some(code.to_string());
        s.last_error = None;
    });
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_dm_to_peer_is_never_classified_as_self_chat() {
        let allowed: HashSet<String> = ["916281165645", "919392616994"]
            .into_iter()
            .map(String::from)
            .collect();

        // Outgoing DM from own account to allowed peer (LID) -> MUST be ignored (None).
        let route = classify_inbound_route(&InboundIdentity {
            is_from_me: true,
            is_group: false,
            own_pn: "916281165645",
            own_lid: "127543382396992",
            raw_chat: "192680906735851@lid",
            chat_digits: "919392616994",
            sender_digits: "916281165645",
            recipient_digits: Some("919392616994"),
            self_chat_enabled: true,
            allowed_users: &allowed,
        });
        assert_eq!(route, None);

        // Even with unresolved recipient LID, sender=own_pn must NOT leak self_chat!
        let route_unresolved = classify_inbound_route(&InboundIdentity {
            is_from_me: true,
            is_group: false,
            own_pn: "916281165645",
            own_lid: "127543382396992",
            raw_chat: "192680906735851@lid",
            chat_digits: "192680906735851",
            sender_digits: "916281165645",
            recipient_digits: Some("192680906735851"),
            self_chat_enabled: true,
            allowed_users: &allowed,
        });
        assert_eq!(route_unresolved, None);
    }

    #[test]
    fn self_note_and_peer_inbound_route_exclusively_to_own_chat_keys() {
        let allowed: HashSet<String> = ["916281165645", "919392616994"]
            .into_iter()
            .map(String::from)
            .collect();

        // Message Yourself (LID) -> canonicalizes to own_pn.
        let self_route = classify_inbound_route(&InboundIdentity {
            is_from_me: true,
            is_group: false,
            own_pn: "916281165645",
            own_lid: "127543382396992",
            raw_chat: "127543382396992@lid",
            chat_digits: "127543382396992",
            sender_digits: "",
            recipient_digits: None,
            self_chat_enabled: true,
            allowed_users: &allowed,
        })
        .unwrap();
        assert_eq!(
            self_route,
            InboundRoute {
                effective_digits: "916281165645".to_string(),
                chat_key: "916281165645".to_string(),
                is_self_chat: true,
            }
        );

        // Inbound DM from allowed peer (LID) -> peer's chat key, not self.
        let peer_route = classify_inbound_route(&InboundIdentity {
            is_from_me: false,
            is_group: false,
            own_pn: "916281165645",
            own_lid: "127543382396992",
            raw_chat: "192680906735851@lid",
            chat_digits: "919392616994",
            sender_digits: "919392616994",
            recipient_digits: None,
            self_chat_enabled: true,
            allowed_users: &allowed,
        })
        .unwrap();
        assert_eq!(
            peer_route,
            InboundRoute {
                effective_digits: "919392616994".to_string(),
                chat_key: "919392616994".to_string(),
                is_self_chat: false,
            }
        );
    }
}
