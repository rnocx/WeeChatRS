pub mod event_handler;

use crate::relay::backend::{BackendClient, BackendEvent, Lag};
use crate::relay::models::*;
use egui::Context as EguiContext;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async_tls_with_config, Connector,
    tungstenite::client::IntoClientRequest,
    tungstenite::protocol::Message,
};
use url::Url;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU8, Ordering}};
use std::time::Duration;

// ── Internal command channel ──────────────────────────────────────────────────

enum ClientCommand {
    Text(String),
    /// Ask for the buffer list. Asks that come close together are one request.
    FetchBufferList,
    Disconnect,
}

/// The buffer list is asked for at most this often: every buffer event asks, and a
/// network that WeeChat reconnects sends several per channel.
const BUFFER_LIST_EVERY: Duration = Duration::from_millis(500);

/// `fut`'s output, or None if the UI asks to disconnect first. Used while there is no
/// connection, so Disconnect isn't stuck behind a connect attempt or a retry delay;
/// requests need a connection and are dropped.
async fn unless_disconnected<T>(
    cmd_rx: &mut mpsc::UnboundedReceiver<ClientCommand>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return Some(out),
            cmd = cmd_rx.recv() => if matches!(cmd, None | Some(ClientCommand::Disconnect)) { return None },
        }
    }
}

// ── Config (cheaply cloneable, passed into the reconnect loop) ────────────────

#[derive(Clone)]
pub struct WeeChatConfig {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub use_ssl: bool,
    pub accept_invalid_certs: bool,
    /// When set, poll this local port until it accepts a TCP connection before
    /// attempting the WebSocket handshake (used to wait for SSH tunnel readiness).
    pub tunnel_port: Option<u16>,
    pub auto_reconnect: bool,
    /// A TOTP code for the first attempt, when the relay has
    /// `relay.network.totp_secret` set. A code lasts only ~30 s, so a reconnect
    /// goes without it and the relay's answer brings up the prompt again.
    pub totp: Option<String>,
}

/// WeeChat takes a frame with an empty payload for a pong and never answers it,
/// so the pings carry a few bytes.
const PING_PAYLOAD: &[u8] = b"wrs";

/// What a refused WebSocket upgrade says about TOTP: Some(false) when the relay
/// wants a code we didn't send, Some(true) when it refused the one we sent.
/// WeeChat answers 401 with `{"error":"Missing TOTP"}` or `{"error":"Invalid TOTP"}`.
fn totp_refusal(status: u16, body: Option<&[u8]>) -> Option<bool> {
    if status != 401 { return None; }
    let body: serde_json::Value = serde_json::from_slice(body?).ok()?;
    match body.get("error")?.as_str()? {
        "Missing TOTP" => Some(false),
        "Invalid TOTP" => Some(true),
        _ => None,
    }
}

/// The WebSocket address of a relay from the host field and the port field. The
/// host may carry a scheme (ignored: SSL decides), a port of its own (used instead of
/// the port field) and a path, for a relay a reverse proxy serves under one:
/// `example.com/weechat` gives `wss://example.com:9001/weechat/api`.
fn relay_url(host: &str, port: u16, use_ssl: bool) -> Result<String, String> {
    let host = host.trim();
    let rest = host.find("://").map_or(host, |i| &host[i + 3..]);
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let path = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    // A bare IPv6 address needs brackets in a URL.
    let authority = if authority.matches(':').count() > 1 && !authority.starts_with('[') {
        format!("[{authority}]")
    } else {
        authority.to_string()
    };
    if authority.is_empty() {
        return Err("The relay's host is empty.".to_string());
    }
    let has_port = authority.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let scheme = if use_ssl { "wss" } else { "ws" };
    let url = if has_port {
        format!("{scheme}://{authority}{path}/api")
    } else {
        format!("{scheme}://{authority}:{port}{path}/api")
    };
    match Url::parse(&url) {
        Ok(parsed) if parsed.host_str().is_some() => Ok(url),
        Ok(_) => Err(format!("\"{host}\" has no host name in it.")),
        Err(e) => Err(format!("\"{host}\" isn't a valid relay address: {e}")),
    }
}

// ── Client ────────────────────────────────────────────────────────────────────

pub struct WeeChatClient {
    config: Arc<WeeChatConfig>,
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    ctx: EguiContext,
    /// Channel to send commands into the running connection task.
    cmd_tx: mpsc::UnboundedSender<ClientCommand>,
    /// Tracks whether the task has signalled Connected at least once.
    connected: Arc<AtomicBool>,
    /// 0: probing, 1: native OTR config present, 2: unavailable.
    native_otr: Arc<AtomicU8>,
}

impl WeeChatClient {
    pub fn new(
        config: WeeChatConfig,
        event_tx: mpsc::UnboundedSender<BackendEvent>,
        ctx: EguiContext,
    ) -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();
        Self {
            config: Arc::new(config),
            event_tx,
            ctx,
            cmd_tx,
            connected: Arc::new(AtomicBool::new(false)),
            native_otr: Arc::new(AtomicU8::new(0)),
        }
    }

    /// Send a WeeChat relay API request directly.
    pub fn send_api(
        &self,
        request: &str,
        id: Option<&str>,
        body: Option<serde_json::Value>,
    ) {
        let mut payload = json!({ "request": request });
        if let Some(id) = id {
            payload["request_id"] = json!(id);
        }
        if let Some(body) = body {
            payload["body"] = body;
        }
        if let Ok(json) = serde_json::to_string(&payload) {
            let _ = self.cmd_tx.send(ClientCommand::Text(json));
        }
    }
}

/// One line of input for WeeChat: line breaks in it would be read as further commands.
fn one_line(text: &str) -> String {
    text.chars().map(|c| if matches!(c, '\r' | '\n' | '\0') { ' ' } else { c }).collect()
}

impl Drop for WeeChatClient {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(ClientCommand::Disconnect);
    }
}

impl BackendClient for WeeChatClient {
    fn connect(&mut self) {
        // A connection this client already has ends when its sender is replaced.
        let _ = self.cmd_tx.send(ClientCommand::Disconnect);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();
        self.cmd_tx = cmd_tx;

        let config = Arc::clone(&self.config);
        let event_tx = self.event_tx.clone();
        let ctx = self.ctx.clone();
        let connected = Arc::clone(&self.connected);
        let native_otr = Arc::clone(&self.native_otr);
        native_otr.store(0, Ordering::Relaxed);

        macro_rules! send {
            ($ev:expr) => {{
                let _ = event_tx.send($ev);
                ctx.request_repaint();
            }};
        }

        let url_str = match relay_url(&config.host, config.port, config.use_ssl) {
            Ok(url) => url,
            Err(e) => {
                send!(BackendEvent::Error(e));
                return;
            }
        };

        tokio::spawn(async move {
            let mut totp = config.totp.clone().filter(|c| !c.is_empty());
            let mut backoff = Duration::from_secs(1);
            let max_backoff = Duration::from_secs(30);
            // Await outside a connection; a Disconnect meanwhile ends the task.
            macro_rules! wait {
                ($fut:expr) => {
                    match unless_disconnected(&mut cmd_rx, $fut).await {
                        Some(out) => out,
                        None => {
                            connected.store(false, Ordering::Relaxed);
                            send!(BackendEvent::Disconnected);
                            return;
                        }
                    }
                };
            }

            loop {
                // If connecting through an SSH tunnel, wait until the local
                // forwarded port is listening before attempting the WebSocket
                // handshake. We probe by trying to *bind* to the port: if that
                // fails with AddrInUse, ssh's listener is up. We must NOT
                // connect to the tunnel port here — doing so causes ssh to
                // forward the probe to the relay, producing a spurious
                // "Handshake not finished" error on the next real attempt.
                if let Some(tport) = config.tunnel_port {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    loop {
                        let listening = std::net::TcpListener::bind(("127.0.0.1", tport))
                            .is_err(); // EADDRINUSE → something is already listening
                        if listening { break; }
                        if tokio::time::Instant::now() >= deadline {
                            send!(BackendEvent::Error("SSH tunnel did not become ready within 15 s".to_string()));
                            break;
                        }
                        wait!(tokio::time::sleep(Duration::from_millis(500)));
                    }
                }

                let url = match Url::parse(&url_str) {
                    Ok(u) => u,
                    Err(e) => {
                        send!(BackendEvent::Error(format!("Invalid URL: {}", e)));
                        return;
                    }
                };

                let auth_string = format!("plain:{}", config.password);
                let base64_auth = URL_SAFE_NO_PAD.encode(auth_string.as_bytes());
                let auth_protocol = format!(
                    "api.weechat, base64url.bearer.authorization.weechat.{}",
                    base64_auth
                );

                let mut request = match url.into_client_request() {
                    Ok(r) => r,
                    Err(e) => {
                        send!(BackendEvent::Error(format!("Request error: {}", e)));
                        return;
                    }
                };

                // A fixed Origin, the same direct or through an SSH tunnel, so one
                // relay.network.websocket_allowed_origins rule covers every connection.
                let origin = "weechatrs://app";
                let basic_auth = format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(auth_string.as_bytes())
                );
                let header_result: Result<(), String> = (|| {
                    let origin_v = origin.parse().map_err(|e: http::header::InvalidHeaderValue|
                        format!("invalid Origin header (bad host?): {}", e))?;
                    let auth_proto_v = auth_protocol.parse().map_err(|e: http::header::InvalidHeaderValue|
                        format!("invalid Sec-WebSocket-Protocol header: {}", e))?;
                    let basic_v = basic_auth.parse().map_err(|e: http::header::InvalidHeaderValue|
                        format!("invalid Authorization header: {}", e))?;
                    request.headers_mut().insert("Origin", origin_v);
                    request.headers_mut().insert("Sec-WebSocket-Protocol", auth_proto_v);
                    request.headers_mut().insert("Authorization", basic_v);
                    // Used once: see WeeChatConfig::totp.
                    if let Some(code) = totp.take() {
                        let totp_v = code.parse().map_err(|e: http::header::InvalidHeaderValue|
                            format!("invalid TOTP code: {}", e))?;
                        request.headers_mut().insert("x-weechat-totp", totp_v);
                    }
                    Ok(())
                })();
                if let Err(e) = header_result {
                    send!(BackendEvent::AuthError(format!("Connection setup failed: {}", e)));
                    return;
                }

                let connector = if config.use_ssl {
                    native_tls::TlsConnector::builder()
                        .danger_accept_invalid_certs(config.accept_invalid_certs)
                        .build()
                        .ok()
                        .map(Connector::NativeTls)
                } else {
                    None
                };

                match wait!(connect_async_tls_with_config(request, None, false, connector)) {
                    Ok((ws_stream, _)) => {
                        native_otr.store(0, Ordering::Relaxed);
                        connected.store(true, Ordering::Relaxed);
                        send!(BackendEvent::Connected);
                        backoff = Duration::from_secs(1);

                        let (mut ws_tx, mut ws_rx) = ws_stream.split();
                        let mut clean = false;
                        let mut last_received = std::time::Instant::now();

                        // Check for a dead connection every 60 s: one that has been silent
                        // for 5 minutes is dropped. A quiet relay is pinged below, so its
                        // pong keeps a live connection from looking dead.
                        let mut idle_check = tokio::time::interval(Duration::from_secs(60));
                        idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        idle_check.tick().await; // skip the immediate first tick

                        // The relay's own lag, for the core buffer: a WebSocket ping every
                        // 30 s, timed to its pong.
                        let mut lag_check = tokio::time::interval_at(
                            tokio::time::Instant::now() + Duration::from_secs(2),
                            Duration::from_secs(30),
                        );
                        lag_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        let mut lag_ping: Option<std::time::Instant> = None;
                        // When the buffer list is next asked for, and when it last was.
                        let mut list_due: Option<tokio::time::Instant> = None;
                        let mut last_list = tokio::time::Instant::now() - BUFFER_LIST_EVERY;
                        // Watchdog for a connection that died without telling us (network
                        // outage, wake from sleep). The wall clock keeps running while the
                        // machine sleeps; tokio's and `Instant`'s monotonic clock does not.
                        let mut watchdog = tokio::time::interval(Duration::from_secs(5));
                        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        let mut last_wall = std::time::SystemTime::now();

                        loop {
                            tokio::select! {
                                Some(msg) = ws_rx.next() => match msg {
                                    Ok(Message::Text(text)) => {
                                        last_received = std::time::Instant::now();
                                        // RUST_LOG=weechat_rs::relay::weechat=trace shows what the relay
                                        // sends. It holds message text.
                                        log::trace!("received {}", text.chars().take(600).collect::<String>());
                                        if let Ok(resp) = serde_json::from_str::<WeeChatResponse>(&text) {
                                            if resp.request_id.as_deref()==Some("_native_otr") {
                                                let available=resp.code==Some(200) && resp.body.as_ref().and_then(|b|b.get("name")).and_then(|n|n.as_str())==Some("otr.look.bar_prefix");
                                                native_otr.store(if available {1}else{2},Ordering::Relaxed);
                                                send!(BackendEvent::ConnLog(if available {"Native WeeChat OTR detected; /otr is handled on WeeChat".into()}else{"Native WeeChat OTR unavailable; load the development branch's otr plugin".into()}));
                                                continue;
                                            }
                                            // WeeChatResponse → BackendEvent translation happens
                                            // inside event_handler (still on WeeChatApp).
                                            // For now we tunnel the raw response through a
                                            // temporary variant; Phase 3 removes this.
                                            let _ = event_tx.send(BackendEvent::_WeeChat(resp));
                                            ctx.request_repaint();
                                        }
                                    }
                                    Ok(Message::Ping(data)) => {
                                        last_received = std::time::Instant::now();
                                        let _ = ws_tx.send(Message::Pong(data)).await;
                                    }
                                    Ok(Message::Pong(_)) => {
                                        last_received = std::time::Instant::now();
                                        if let Some(sent) = lag_ping.take() {
                                            send!(BackendEvent::Lag { buffer_id: None, lag: Lag::Measured(sent.elapsed()) });
                                        }
                                    }
                                    Ok(Message::Close(_)) => {
                                        connected.store(false, Ordering::Relaxed);
                                        send!(BackendEvent::Disconnected);
                                        break;
                                    }
                                    Err(e) => {
                                        connected.store(false, Ordering::Relaxed);
                                        send!(BackendEvent::Error(format!("Read error: {}", e)));
                                        break;
                                    }
                                    _ => {}
                                },
                                cmd = cmd_rx.recv() => match cmd {
                                    Some(ClientCommand::FetchBufferList) => {
                                        if list_due.is_none() {
                                            list_due = Some((last_list + BUFFER_LIST_EVERY).max(tokio::time::Instant::now()));
                                        }
                                    }
                                    Some(ClientCommand::Text(t)) => {
                                        if let Err(e) = ws_tx.send(Message::Text(t)).await {
                                            send!(BackendEvent::Error(format!("Send error: {}", e)));
                                            break;
                                        }
                                    }
                                    // The client was dropped (a new connection took its
                                    // place): the same as being asked to disconnect.
                                    None | Some(ClientCommand::Disconnect) => {
                                        let _ = ws_tx.send(Message::Close(None)).await;
                                        connected.store(false, Ordering::Relaxed);
                                        send!(BackendEvent::Disconnected);
                                        clean = true;
                                        break;
                                    }
                                },
                                _ = tokio::time::sleep_until(list_due.unwrap_or_else(tokio::time::Instant::now)), if list_due.is_some() => {
                                    list_due = None;
                                    last_list = tokio::time::Instant::now();
                                    let request = r#"{"request":"GET /api/buffers","request_id":"_list_buffers"}"#;
                                    if let Err(e) = ws_tx.send(Message::Text(request.to_string())).await {
                                        send!(BackendEvent::Error(format!("Send error: {}", e)));
                                        break;
                                    }
                                }
                                _ = lag_check.tick(), if lag_ping.is_none() => {
                                    let now = std::time::Instant::now();
                                    if let Err(e) = ws_tx.send(Message::Ping(PING_PAYLOAD.to_vec())).await {
                                        send!(BackendEvent::Error(format!("Send error: {}", e)));
                                        break;
                                    }
                                    lag_ping = Some(now);
                                    send!(BackendEvent::Lag { buffer_id: None, lag: Lag::Waiting(now) });
                                }
                                _ = watchdog.tick() => {
                                    // A clock set forward by more than 20 s (by hand, or an NTP
                                    // step) looks the same and costs one needless reconnect.
                                    let now = std::time::SystemTime::now();
                                    let slept = now.duration_since(last_wall)
                                        .is_ok_and(|d| d > Duration::from_secs(20));
                                    last_wall = now;
                                    // A ping nothing has answered, and nothing else has been
                                    // received since: the peer is gone.
                                    let ping_stuck = lag_ping.is_some_and(|sent| {
                                        sent.elapsed() > Duration::from_secs(20) && last_received < sent
                                    });
                                    if slept || ping_stuck {
                                        connected.store(false, Ordering::Relaxed);
                                        // Error rather than Disconnected: the latter resets the
                                        // selected buffer. Connected re-fetches the buffers.
                                        send!(BackendEvent::Error(if slept {
                                            "Connection lost (wake from sleep)".to_string()
                                        } else {
                                            "Connection lost (no reply to ping)".to_string()
                                        }));
                                        break;
                                    }
                                }
                                _ = idle_check.tick() => {
                                    if last_received.elapsed() > Duration::from_secs(300) {
                                        // No data from server in 5 min — connection is dead
                                        connected.store(false, Ordering::Relaxed);
                                        send!(BackendEvent::Disconnected);
                                        break;
                                    }
                                    // A quiet relay sends nothing; its pong keeps a live
                                    // connection from looking dead above.
                                    if last_received.elapsed() >= Duration::from_secs(55) {
                                        if let Err(e) = ws_tx.send(Message::Ping(PING_PAYLOAD.to_vec())).await {
                                            send!(BackendEvent::Error(format!("Send error: {}", e)));
                                            break;
                                        }
                                    }
                                }
                            }
                        }

                        // However it ended: a failed send leaves this set.
                        connected.store(false, Ordering::Relaxed);
                        if clean { return; }
                    }
                    Err(e) => {
                        connected.store(false, Ordering::Relaxed);
                        // tungstenite returns Error::Http(resp) on a non-101 handshake response.
                        // Status 401/403 mean wrong password / forbidden — retrying won't help.
                        if let tokio_tungstenite::tungstenite::Error::Http(resp) = &e {
                            if let Some(invalid) = totp_refusal(resp.status().as_u16(), resp.body().as_deref()) {
                                send!(BackendEvent::TotpRequired { invalid });
                                return;
                            }
                        }
                        let is_auth_failure = match &e {
                            tokio_tungstenite::tungstenite::Error::Http(resp) => {
                                let s = resp.status().as_u16();
                                s == 401 || s == 403
                            }
                            _ => false,
                        };
                        let msg = format!("Connection failed: {}", e);
                        if is_auth_failure {
                            send!(BackendEvent::AuthError(msg));
                            return;
                        } else {
                            send!(BackendEvent::Error(msg));
                        }
                    }
                }

                if !config.auto_reconnect { return; }
                wait!(tokio::time::sleep(backoff));
                backoff = (backoff * 2).min(max_backoff);
            }
        });
    }

    fn disconnect(&mut self) {
        let _ = self.cmd_tx.send(ClientCommand::Disconnect);
    }

    fn send_message(&self, buffer_id: &str, text: &str) {
        let Ok(id) = buffer_id.parse::<i64>() else { return };
        if text.split_whitespace().next().is_some_and(|c|c.eq_ignore_ascii_case("/otr") || c.eq_ignore_ascii_case("/signal")) {
            let words=text.split_whitespace().map(str::to_ascii_lowercase).collect::<Vec<_>>();
            let error=if words.first().is_some_and(|w|w=="/signal") || words==["/otr","start","signal"] {
                Some("Signal runs locally on IRC, soju and Injected connections; WeeChat relay delegates OTR to WeeChat")
            }else {match self.native_otr.load(Ordering::Relaxed) {
                1=>None,
                0=>Some("Native OTR capability is still being checked; retry shortly"),
                _=>Some("Native OTR is unavailable. Use WeeChat main development with the otr plugin loaded"),
            }};
            if let Some(error)=error {
                let _=self.event_tx.send(BackendEvent::LineAdded{buffer_id:buffer_id.into(),line:Line::new(String::new(),chrono::Utc::now(),"=crypto=".into(),error.into(),true,false)});self.ctx.request_repaint();return;
            }
        }
        if !self.is_connected() {
            // It would be dropped while the connection is retried: say so in the log.
            let shown=if chat_crypto::is_sensitive_command(text) {"[SMP authentication command]".into()}else{one_line(text).chars().take(80).collect::<String>()};
            let _ = self.event_tx.send(BackendEvent::ConnLog(format!("Not connected, so this was not sent: {}", shown)));
            self.ctx.request_repaint();
            return;
        }
        self.send_api(
            "POST /api/input",
            None,
            Some(json!({ "buffer_id": id, "command": one_line(text) })),
        );
    }

    /// `filtered=between` (WeeChat 5.0) counts only lines /filter leaves visible and
    /// still sends the hidden ones between them. A busy channel full of joins then
    /// gets `count` real lines, and "Show filtered lines" keeps working. Older relays
    /// ignore the parameter and count every line.
    fn fetch_lines(&self, buffer_id: &str, count: usize) {
        self.send_api(
            &format!("GET /api/buffers/{}/lines?lines=-{}&filtered=between", buffer_id, count),
            Some(&format!("_buffer_lines:{}", buffer_id)),
            None,
        );
    }

    fn supports_completion(&self) -> bool { true }

    // WeeChat's /list fills its own list buffer, whose rows the app reads.
    fn supports_channel_list(&self) -> bool { true }

    fn list_channels(&self, buffer_id: &str, _min_users: u32) {
        self.send_message(buffer_id, "/list");
    }

    fn complete(&self, buffer_id: &str, text: &str, position: usize, tag: &str) {
        let Ok(id) = buffer_id.parse::<i64>() else { return };
        self.send_api(
            "POST /api/completion",
            Some(&format!("_completion:{}", tag)),
            Some(json!({
                "buffer_id": id,
                "command": text,
                "position": position,
            })),
        );
    }

    fn fetch_nicks(&self, buffer_id: &str) {
        self.send_api(
            &format!("GET /api/buffers/{}/nicks", buffer_id),
            Some(&format!("_nicks:{}", buffer_id)),
            None,
        );
    }

    fn mark_read(&self, buffer_id: &str) {
        // The relay has no read endpoint, so this goes through the input command. It
        // clears the hotlist entry at once and also updates last_read_line_ufr.
        if let Ok(id) = buffer_id.parse::<i64>() {
            self.send_api(
                "POST /api/input",
                None,
                Some(serde_json::json!({
                    "buffer_id": id,
                    "command": "/buffer set hotlist -1"
                })),
            );
        }
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    fn refresh_buffer(&self, buffer_id: &str) {
        self.send_api(
            &format!("GET /api/buffers/{}", buffer_id),
            Some(&format!("_buffer_info:{}", buffer_id)),
            None,
        );
    }

    fn fetch_buffer_list(&self) {
        let _ = self.cmd_tx.send(ClientCommand::FetchBufferList);
    }

    fn fetch_version(&self) {
        self.send_api("GET /api/version", Some("_version"), None);
        self.native_otr.store(0,Ordering::Relaxed);
        self.send_api("GET /api/options/otr.look.bar_prefix",Some("_native_otr"),None);
    }

    fn fetch_hotlist(&self) {
        self.send_api("GET /api/hotlist", Some("_hotlist"), None);
    }

    fn poll_hotlist(&self) {
        self.send_api("GET /api/hotlist", Some("_hotlist_poll"), None);
    }

    fn sync_subscriptions(&self) {
        self.send_api(
            "POST /api/sync",
            None,
            // Nicklist events are on by default in every relay version, but the
            // nicklist depends on them, so they're asked for by name.
            Some(serde_json::json!({"colors": "ansi", "nicks": true, "input": false, "typing": true})),
        );
    }

    /// `POST /api/typing` (relay API 0.7.0, which for now is only in WeeChat's
    /// development branch). WeeChat only passes it on to IRC when its own typing
    /// options are on. The app only calls it on a relay that reported 0.7.0.
    fn send_typing(&self, buffer_id: &str, state: crate::relay::backend::TypingState) {
        let Ok(id) = buffer_id.parse::<i64>() else { return };
        self.send_api(
            "POST /api/typing",
            None,
            Some(json!({ "buffer_id": id, "state": state.as_str() })),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_smp_commands_never_log_the_secret() {
        let config=WeeChatConfig{host:"127.0.0.1".into(),port:9001,password:String::new(),use_ssl:false,accept_invalid_certs:false,tunnel_port:None,auto_reconnect:false,totp:None};
        let(tx,mut rx)=mpsc::unbounded_channel();
        let client=WeeChatClient::new(config,tx,EguiContext::default());
        client.native_otr.store(1,Ordering::Relaxed);
        client.send_message("42","/otr smp ask \"question\" never-log-this-secret");
        let BackendEvent::ConnLog(text)=rx.try_recv().unwrap() else {panic!("missing connection notice")};
        assert!(text.contains("[SMP authentication command]"));
        assert!(!text.contains("never-log-this-secret"));
    }

    #[tokio::test]
    async fn native_otr_is_probed_before_commands_are_delegated() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request,Response};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port=listener.local_addr().unwrap().port();
        let server=tokio::spawn(async move {
            let(sock,_)=listener.accept().await.unwrap();
            let mut ws=tokio_tungstenite::accept_hdr_async(sock,|_:&Request,mut response:Response| {
                response.headers_mut().insert("Sec-WebSocket-Protocol","api.weechat".parse().unwrap());Ok(response)
            }).await.unwrap();
            while let Some(Ok(message))=ws.next().await {
                match message {
                    Message::Text(text)=>{
                        let q:serde_json::Value=serde_json::from_str(&text).unwrap();
                        if q["request_id"]=="_native_otr" {
                            assert_eq!(q["request"],"GET /api/options/otr.look.bar_prefix");
                            ws.send(Message::Text(json!({"request_id":"_native_otr","code":200,"body":{"name":"otr.look.bar_prefix","value":"OTR:"}}).to_string())).await.unwrap();
                        } else if q["request"]=="POST /api/input" {return q["body"]["command"].as_str().unwrap().to_string()}
                    }
                    Message::Ping(p)=>{ws.send(Message::Pong(p)).await.unwrap();}
                    _=>{},
                }
            }
            panic!("No native OTR command received")
        });
        let config=WeeChatConfig{host:"127.0.0.1".into(),port,password:"x".into(),use_ssl:false,accept_invalid_certs:false,tunnel_port:None,auto_reconnect:false,totp:None};
        let(tx,mut rx)=mpsc::unbounded_channel();let mut client=WeeChatClient::new(config,tx,EguiContext::default());
        client.connect();
        tokio::time::timeout(Duration::from_secs(5),async {
            while !matches!(rx.recv().await,Some(BackendEvent::Connected)) {}
            client.send_message("42","/otr start");
            assert!(matches!(rx.recv().await,Some(BackendEvent::LineAdded{..})));
            client.fetch_version();
            loop {if matches!(rx.recv().await,Some(BackendEvent::ConnLog(ref text)) if text.starts_with("Native WeeChat OTR detected")){break}}
            client.send_message("42","/otr start");
            assert_eq!(server.await.unwrap(),"/otr start");
        }).await.unwrap();
        client.disconnect();
    }

    #[test]
    fn the_relay_url_keeps_a_path_and_an_own_port() {
        assert_eq!(relay_url("example.com", 9001, true).unwrap(), "wss://example.com:9001/api");
        assert_eq!(relay_url(" 192.168.1.5 ", 9000, false).unwrap(), "ws://192.168.1.5:9000/api");
        assert_eq!(relay_url("https://example.com", 443, true).unwrap(), "wss://example.com:443/api");
        assert_eq!(relay_url("example.com/weechat", 9001, true).unwrap(), "wss://example.com:9001/weechat/api");
        assert_eq!(relay_url("wss://example.com/a/b/?x=1", 9001, false).unwrap(), "ws://example.com:9001/a/b/api");
        assert_eq!(relay_url("example.com:8443/weechat", 9001, true).unwrap(), "wss://example.com:8443/weechat/api");
        assert_eq!(relay_url("::1", 9001, false).unwrap(), "ws://[::1]:9001/api");
        assert_eq!(relay_url("[::1]:9002", 9001, false).unwrap(), "ws://[::1]:9002/api");
        assert!(relay_url("", 9001, true).is_err());
        assert!(relay_url("https:///only/a/path", 9001, true).is_err());
        assert!(relay_url("bad host", 9001, true).is_err());
    }

    /// Disconnect while the relay can't be reached: it stops at once instead of
    /// waiting out the retry delay, and doesn't try again.
    #[tokio::test]
    async fn disconnect_stops_a_failing_connection() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = WeeChatConfig {
            host: "127.0.0.1".into(), port, password: "x".into(), use_ssl: false,
            accept_invalid_certs: false, tunnel_port: None, auto_reconnect: true, totp: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut client = WeeChatClient::new(config, tx, EguiContext::default());
        client.connect();
        assert!(matches!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await, Ok(Some(BackendEvent::Error(_)))));

        client.disconnect();
        let started = std::time::Instant::now();
        assert!(matches!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await, Ok(Some(BackendEvent::Disconnected))));
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        // The task has ended: the channel closes with nothing more sent.
        assert!(matches!(tokio::time::timeout(Duration::from_secs(3), rx.recv()).await, Ok(None) | Err(_)));
    }

    /// A relay with TOTP on: the code goes out as x-weechat-totp, and its refusal
    /// comes back as TotpRequired instead of a password error or a retry.
    #[tokio::test]
    async fn totp_code_sent_and_refusal_reported() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let body = r#"{"error":"Invalid TOTP"}"#;
            sock.write_all(format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(), body).as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).to_lowercase()
        });
        let config = WeeChatConfig {
            host: "127.0.0.1".into(), port, password: "x".into(), use_ssl: false,
            accept_invalid_certs: false, tunnel_port: None, auto_reconnect: true,
            totp: Some("123456".into()),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut client = WeeChatClient::new(config, tx, EguiContext::default());
        client.connect();
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(matches!(ev, Ok(Some(BackendEvent::TotpRequired { invalid: true }))), "{:?}", ev);
        assert!(server.await.unwrap().contains("x-weechat-totp: 123456"));
    }

    #[test]
    fn totp_refusal_reads_weechat_errors() {
        assert_eq!(totp_refusal(401, Some(br#"{"error":"Missing TOTP"}"#)), Some(false));
        assert_eq!(totp_refusal(401, Some(br#"{"error":"Invalid TOTP"}"#)), Some(true));
        assert_eq!(totp_refusal(401, Some(br#"{"error":"Invalid password"}"#)), None);
        assert_eq!(totp_refusal(403, Some(br#"{"error":"Missing TOTP"}"#)), None);
        assert_eq!(totp_refusal(401, None), None);
    }
}
