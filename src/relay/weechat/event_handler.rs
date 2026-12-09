use crate::relay::backend::BackendEvent;
use crate::relay::models::*;
use crate::ui::app::{WeeChatApp, INITIAL_LINES, MAX_STORED_LINES};
use chrono::{Utc, DateTime, Local};
use serde_json::Value;
use std::sync::{Arc, OnceLock};

static ANSI_RE: OnceLock<regex::Regex> = OnceLock::new();

fn ansi_re() -> &'static regex::Regex {
    ANSI_RE.get_or_init(|| regex::Regex::new(r"\x1B\[[0-9;]*[A-Za-z]").unwrap())
}


impl WeeChatApp {
    pub(crate) fn handle_event(&mut self, conn_prefix: &str, event: BackendEvent) {
        match event {
            BackendEvent::Connected => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.lag.clear();
                    conn.link_lag = Default::default();
                    conn.relay_api = None;
                    conn.is_connecting = false;
                    conn.connecting_pending = false;
                    conn.auth_error = None;
                    conn.status = "Connected".to_string();
                    match conn.backend_type {
                        crate::ui::app::BackendType::WeeChat => {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  WebSocket handshake complete", ts));
                            let ts2 = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Sending credentials via Sec-WebSocket-Protocol bearer token", ts2));
                            let ts3 = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Authentication accepted by relay", ts3));
                            let ts4 = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  → GET /api/buffers", ts4));
                            let ts5 = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  → POST /api/sync  {{colors: ansi, input: false}}", ts5));
                        }
                        crate::ui::app::BackendType::Injected => {
                            conn.connection_log.push_back("Injected Socket.IO session authenticated".into());
                        }
                        crate::ui::app::BackendType::Soju => {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  IRC registration complete (CAP/NICK/USER)", ts));
                        }
                    }
                    let ts = chrono::Local::now().format("%H:%M").to_string();
                    conn.connection_log.push_back(format!("[{}]  Connected", ts));
                    if conn.connection_log.len() > 500 { conn.connection_log.pop_front(); }
                }
                // Remove stale buffers for this connection then re-fetch
                let pfx = format!("{}/", conn_prefix);
                self.buffers.retain(|b| !b.id.starts_with(&pfx));
                self.rebuild_buffer_idx();
                // Clear suppression set so the fresh hotlist can apply unread counts correctly
                self.cleared_buffer_ids.retain(|id| !id.starts_with(&pfx));
                self.pending_weechat_lines.retain(|id, _| !id.starts_with(&pfx));
                // Fetch buffer list and sync subscriptions on connected connection
                let conn_prefix_owned = conn_prefix.to_string();
                if let Some(conn) = self.connections.iter().find(|c| c.prefix == conn_prefix_owned) {
                    conn.client.fetch_version();
                    conn.client.fetch_buffer_list();
                    conn.client.sync_subscriptions();
                }
                if !self.show_connection_log {
                    self.connection_log_unread = true;
                }
            }
            BackendEvent::Disconnected => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.server_status.clear();
                    self.pending_echoes.clear_connection(conn_prefix);
                    conn.lag.clear();
                    conn.link_lag = Default::default();
                    conn.is_connecting = false;
                    if conn.connecting_pending {
                        conn.connecting_pending = false;
                        conn.auth_error = Some("Connection closed before auth completed — check your password and relay settings.".to_string());
                        let ts = chrono::Local::now().format("%H:%M").to_string();
                        conn.connection_log.push_back(format!("[{}]  WebSocket closed by server before authentication completed", ts));
                        let ts2 = chrono::Local::now().format("%H:%M").to_string();
                        conn.connection_log.push_back(format!("[{}]  Check: relay password, relay plugin loaded, port correct", ts2));
                        conn.status = String::new();
                        if conn.connection_log.len() > 500 { conn.connection_log.pop_front(); }
                    } else {
                        conn.status = "Disconnected".to_string();
                        if conn.auto_reconnect {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Disconnected — auto-reconnect is ON, will retry", ts));
                        } else {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Disconnected", ts));
                        }
                        if conn.connection_log.len() > 500 { conn.connection_log.pop_front(); }
                    }
                }
                // Remove buffers for this connection
                let pfx = format!("{}/", conn_prefix);
                self.pending_weechat_lines.retain(|id, _| !id.starts_with(&pfx));
                self.buffers.retain(|b| !b.id.starts_with(&pfx));
                self.rebuild_buffer_idx();
                if let Some(sel) = &self.selected_buffer_id {
                    if sel.starts_with(&pfx) {
                        self.selected_buffer_id = self.buffers.first().map(|b| b.id.clone());
                    }
                }
                // Remove non-auto-reconnect connections
                let should_remove = self.connections.iter()
                    .find(|c| c.prefix == conn_prefix)
                    .map(|c| !c.auto_reconnect && c.auth_error.is_none())
                    .unwrap_or(false);
                if should_remove {
                    // Keep the handle but mark disconnected so UI shows status
                }
                if !self.show_connection_log {
                    self.connection_log_unread = true;
                }
            }
            BackendEvent::ChannelList { buffer_id, channels, done, error } => {
                self.channel_list_received(&format!("{}/{}", conn_prefix, buffer_id), channels, done, error);
            }
            BackendEvent::TotpRequired { invalid } => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.is_connecting = false;
                    conn.connecting_pending = false;
                    conn.status = "Waiting for TOTP code".into();
                    conn.auth_error = None;
                }
                self.log_conn_for(conn_prefix, if invalid {
                    "Relay refused the TOTP code"
                } else {
                    "Relay asks for a TOTP code (relay.network.totp_secret is set)"
                });
                self.open_totp_prompt(conn_prefix, invalid);
            }
            BackendEvent::TunnelFailed(e) => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.client.disconnect();
                    conn.is_connecting = false;
                    conn.connecting_pending = false;
                    conn.status = "SSH tunnel failed".into();
                    conn.auth_error = Some(e.clone());
                }
                self.log_conn_for(conn_prefix, e);
            }
            BackendEvent::AuthError(e) if self.connections.iter().any(|c| c.prefix == conn_prefix && c.backend_type == crate::ui::app::BackendType::Injected) => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.is_connecting = false;
                    conn.connecting_pending = false;
                    conn.status = "Authentication failed".into();
                    conn.auth_error = Some(e.clone());
                }
                self.log_conn_for(conn_prefix, e);
            }
            BackendEvent::AuthError(e) | BackendEvent::Error(e) => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    if conn.connecting_pending {
                        let is_auth = e.contains("401") || e.contains("403")
                            || e.to_lowercase().contains("unauthorized")
                            || e.to_lowercase().contains("forbidden");
                        // WeeChat answers a refused Origin with 403, before it checks the password.
                        let hint = if e.contains("403") {
                            "Relay refused the connection: allow the origin weechatrs://app in relay.network.websocket_allowed_origins"
                        } else {
                            "Wrong password or relay not configured to accept this connection"
                        };
                        conn.connecting_pending = false;
                        if is_auth {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Auth error: {}", ts, e));
                            conn.connection_log.push_back(format!("[{}]  {}", ts, hint));
                        } else {
                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            conn.connection_log.push_back(format!("[{}]  Connection error: {}", ts, e));
                        }
                        conn.auth_error = Some(if is_auth {
                            format!("{}.", hint)
                        } else {
                            format!("Connection failed: {}", e)
                        });
                        conn.status = String::new();
                        if conn.connection_log.len() > 500 { conn.connection_log.pop_front(); }
                    } else {
                        let ts = chrono::Local::now().format("%H:%M").to_string();
                        conn.connection_log.push_back(format!("[{}]  Error: {}", ts, e));
                        conn.status = format!("Error: {}", e);
                        if conn.connection_log.len() > 500 { conn.connection_log.pop_front(); }
                    }
                }
                if !self.show_connection_log {
                    self.connection_log_unread = true;
                }
            }
            BackendEvent::ConnLog(msg) => {
                self.log_conn_for(conn_prefix, msg);
            }
            BackendEvent::_WeeChat(resp) => {
                self.process_response(conn_prefix, resp);
            }
            BackendEvent::BufferOpened(mut buf) => {
                let full_id = format!("{}/{}", conn_prefix, buf.id);
                let full_full_name = format!("{}/{}", conn_prefix, buf.full_name);
                buf.id = full_id.clone();
                buf.full_name = full_full_name;
                self.apply_local_read_marker(conn_prefix, &mut buf);
                // WeeChat sends its own hidden flag; the other backends' buffers get the
                // hidden and muted state the app saved for them.
                if self.connections.iter().any(|c| c.prefix == conn_prefix && c.backend_type != crate::ui::app::BackendType::WeeChat) {
                    let key = crate::ui::app::local_buffer_key(conn_prefix, &buf);
                    buf.hidden = self.hidden_buffer_keys.contains(&key);
                    buf.muted = self.muted_buffer_names.contains(&key);
                    buf.notify = self.buffer_notify.get(&key).copied().unwrap_or_default();
                }
                if self.buffer_idx_of(&full_id).is_none() {
                    // Keep a network's buffers together: after the last buffer of its group,
                    // or for a new group after the connection's last buffer. A soju login's
                    // networks join channels in any order.
                    let pfx = format!("{}/", conn_prefix);
                    let same_conn = |b: &Buffer| b.id.starts_with(&pfx);
                    let in_group = self.buffers.iter()
                        .rposition(|b| same_conn(b) && !buf.server.is_empty() && b.server == buf.server);
                    // A new group goes before the connection's first group numbered after it.
                    let before_later_group = || self.buffers.iter().position(|b| {
                        same_conn(b) && b.kind == "server" && b.server != buf.server && b.number > buf.number
                    });
                    let pos = in_group.map(|i| i + 1)
                        .or_else(|| if buf.kind == "server" { before_later_group() } else { None })
                        .or_else(|| self.buffers.iter().rposition(same_conn).map(|i| i + 1))
                        .unwrap_or(self.buffers.len());
                    self.buffers.insert(pos, buf);
                    self.apply_saved_order_for(conn_prefix);
                    self.rebuild_buffer_idx();
                }
                // Auto-select when nothing is currently selected (e.g. first buffer on connect).
                if self.selected_buffer_id.is_none() {
                    self.select_buffer(full_id.clone());
                }
                // Resolve a pending /join or /query switch
                if let Some(target) = self.pending_buffer_switch.take() {
                    if let Some(found) = self.buffers.iter().find(|b|
                        b.name == target
                        || b.id == target
                        || b.full_name.ends_with(&target)
                    ) {
                        let id = found.id.clone();
                        self.select_buffer(id);
                    } else {
                        self.pending_buffer_switch = Some(target);
                    }
                }
            }
            BackendEvent::BufferClosed { buffer_id } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                self.buffers.retain(|b| b.id != full_id);
                self.smart_filters.remove(&full_id);
                self.rebuild_buffer_idx();
                if self.selected_buffer_id.as_deref() == Some(&full_id) {
                    self.selected_buffer_id = self.buffers.first().map(|b| b.id.clone());
                }
            }
            BackendEvent::BuffersLoaded(bufs) => {
                // Prefix all buffer ids from this connection, then replace those buffers
                let pfx = format!("{}/", conn_prefix);
                self.buffers.retain(|b| !b.id.starts_with(&pfx));
                for mut buf in bufs {
                    buf.id = format!("{}/{}", conn_prefix, buf.id);
                    buf.full_name = format!("{}/{}", conn_prefix, buf.full_name);
                    self.buffers.push(buf);
                }
                self.rebuild_buffer_idx();
            }
            BackendEvent::LineAdded { buffer_id, mut line } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                let from_us = self.apply_line_rules(conn_prefix, &full_id, &mut line);
                let reveal = self.smart_filter_line(conn_prefix, &full_id, &mut line);
                let is_selected = self.selected_buffer_id.as_deref() == Some(full_id.as_str());
                if line.notify {
                    log::info!(
                        "LineAdded highlight={} buffer={} selected={} displayed={}",
                        line.highlight, full_id, is_selected, line.displayed
                    );
                }
                let mut should_notify = false;
                let mut buf_name = String::new();
                let mut notify_prefix = String::new();
                let mut notify_message = String::new();
                let mut new_mention = false;
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    new_mention = line.highlight && line.displayed && !from_us && !is_selected && !buf.muted;
                    let notifies = line.notify || (buf.notify == NotifyLevel::All && !from_us && crate::ui::app::is_chat_prefix(&line.plain_prefix));
                    if !is_selected && !buf.muted && line.displayed && line.presence.is_none() && (notifies || buf.notify != NotifyLevel::Mentions) {
                        if notifies {
                            buf.activity = crate::relay::models::BufferActivity::Highlight;
                            should_notify = true;
                            buf_name = buf.name.clone();
                            notify_prefix = line.prefix.clone();
                            notify_message = line.message.clone();
                        } else if buf.activity != crate::relay::models::BufferActivity::Highlight {
                            buf.activity = crate::relay::models::BufferActivity::Message;
                        }
                        buf.unread_count = buf.unread_count.saturating_add(1);
                    }
                    // A nick that speaks brings back its own join.
                    if let Some(id) = reveal {
                        if let Some(join) = Arc::make_mut(&mut buf.messages).iter_mut().rev().find(|l| l.id == id) {
                            join.displayed = true;
                        }
                    }
                    Arc::make_mut(&mut buf.messages).push_back(line);
                    if buf.messages.len() > MAX_STORED_LINES {
                        Arc::make_mut(&mut buf.messages).pop_front();
                    }
                }
                if new_mention {
                    self.count_mention(&full_id);
                }
                if should_notify {
                    self.notify_highlight(&full_id, &buf_name, &notify_prefix, &notify_message);
                }
            }
            BackendEvent::NicklistLoaded { buffer_id, nicks } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.set_nicks(nicks);
                }
            }
            BackendEvent::NickAdded { buffer_id, nick } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.add_nick(nick);
                }
            }
            BackendEvent::NickRemoved { buffer_id, nick_name } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    Arc::make_mut(&mut buf.nicks).retain(|n| !n.name.eq_ignore_ascii_case(&nick_name));
                }
            }
            BackendEvent::NickRenamed { buffer_id, old_name, nick } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.rename_nick(&old_name, nick);
                }
            }
            BackendEvent::NickAwayChanged { buffer_id, nick_name, away } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    if let Some(nick) = Arc::make_mut(&mut buf.nicks).iter_mut().find(|n| n.name.eq_ignore_ascii_case(&nick_name)) {
                        nick.away = away;
                    }
                }
            }
            BackendEvent::TopicChanged { buffer_id, topic } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.topic = topic;
                }
            }
            BackendEvent::ModesChanged { buffer_id, modes } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.modes = modes;
                }
            }
            BackendEvent::ActivityChanged { buffer_id, activity, unread_count, markread_ts } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                // The buffer on screen is being read, whatever the server's read position
                // says: an unread count there would come and go in the buffer list.
                let is_selected = self.selected_buffer_id.as_deref() == Some(full_id.as_str());
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    if !is_selected {
                        buf.activity = activity;
                        buf.unread_count = unread_count;
                    }
                    if let Some(ts) = markread_ts {
                        buf.last_markread_ts = Some(ts);
                    }
                }
            }
            BackendEvent::LinesLoaded { buffer_id, mut lines, is_prepend } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                // History is replayed through a smart filter of its own, in order.
                let mut smart = crate::relay::smartfilter::SmartFilter::default();
                let mut reveals = Vec::new();
                for line in lines.iter_mut() {
                    self.apply_line_rules(conn_prefix, &full_id, line);
                    reveals.extend(self.smart_filter_with(&mut smart, conn_prefix, &full_id, line));
                }
                for id in reveals {
                    if let Some(join) = lines.iter_mut().find(|l| l.id == id) {
                        join.displayed = true;
                    }
                }
                let is_selected = self.selected_buffer_id.as_deref() == Some(full_id.as_str());
                let is_load_more = self.loading_more_buffer_id.as_deref() == Some(full_id.as_str());
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    // Update activity for on-connect chathistory replay, but not for
                    // user-triggered "load more" requests (those are explicitly old history).
                    // For prepended history, only count lines newer than the soju read marker.
                    if !is_selected && !buf.muted && !is_load_more {
                        let read_cutoff = if is_prepend { buf.last_markread_ts } else { None };
                        for line in &lines {
                            if !line.displayed { continue; }
                            if let Some(cutoff) = read_cutoff {
                                if line.timestamp <= cutoff { continue; }
                            }
                            if line.notify {
                                buf.activity = crate::relay::models::BufferActivity::Highlight;
                                buf.unread_count = buf.unread_count.saturating_add(1);
                            } else if buf.notify == NotifyLevel::Mentions {
                                continue;
                            } else if buf.activity != crate::relay::models::BufferActivity::Highlight {
                                buf.activity = crate::relay::models::BufferActivity::Message;
                                buf.unread_count = buf.unread_count.saturating_add(1);
                            }
                        }
                    }
                    if is_prepend {
                        for line in lines.into_iter().rev() {
                            Arc::make_mut(&mut buf.messages).push_front(line);
                        }
                        while buf.messages.len() > MAX_STORED_LINES {
                            Arc::make_mut(&mut buf.messages).pop_back();
                        }
                    } else {
                        for line in lines {
                            Arc::make_mut(&mut buf.messages).push_back(line);
                        }
                        while buf.messages.len() > MAX_STORED_LINES {
                            Arc::make_mut(&mut buf.messages).pop_front();
                        }
                    }
                }
                if is_load_more {
                    self.loading_more_buffer_id = None;
                }
            }
            BackendEvent::HistoryResults { request, lines, error } => {
                self.on_history_results(conn_prefix, &request, lines, error);
            }
            BackendEvent::BouncerReply { command, lines } => {
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.znc_reply = Some((command, lines));
                }
            }
            BackendEvent::ServerStatus { buffer_id, status } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                let Some(server) = self.buffer_by_id(&full_id).map(|b| b.server.clone()) else { return };
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    conn.server_status.insert(server, status);
                }
            }
            BackendEvent::Typing { buffer_id, nick, state } => {
                self.typing_seen(format!("{}/{}", conn_prefix, buffer_id), nick, state);
            }
            BackendEvent::Lag { buffer_id, lag } => {
                let server = match buffer_id {
                    Some(id) => match self.buffer_by_id(&format!("{}/{}", conn_prefix, id)) {
                        Some(b) => Some(b.server.clone()),
                        None => return,
                    },
                    None => None,
                };
                if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                    match server {
                        Some(server) => conn.lag.entry(server).or_default().apply(lag),
                        None => conn.link_lag.apply(lag),
                    }
                }
            }
            BackendEvent::BufferHidden { buffer_id, hidden } => {
                let full_id = format!("{}/{}", conn_prefix, buffer_id);
                if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                    buf.hidden = hidden;
                }
            }
        }
    }

    pub(crate) fn process_response(&mut self, conn_prefix: &str, resp: WeeChatResponse) {
        // The fset and script panels parse their buffer again only when something touched it.
        let touched_raw_id = resp.buffer_id.map(|i| i.to_string()).or_else(|| {
            resp.request_id.as_deref().and_then(|id| id.strip_prefix("_buffer_lines:")).map(str::to_string)
        });
        if let Some(raw_id) = touched_raw_id {
            let full_id = format!("{}/{}", conn_prefix, raw_id);
            if let Some(b) = self.buffer_by_id(&full_id) {
                if crate::ui::fset::is_fset_buffer(&b.full_name) {
                    self.fset_state.revision = self.fset_state.revision.wrapping_add(1);
                } else if crate::ui::scripts::is_script_buffer(&b.full_name) {
                    self.script_state.revision = self.script_state.revision.wrapping_add(1);
                }
            }
        }

        if let Some(id) = &resp.request_id {
            if let Some(tag) = id.strip_prefix("_completion:") {
                let reply = Self::parse_completion(&resp);
                self.completion_replies.insert(format!("{}|{}", conn_prefix, tag), reply);
                return;
            }
            if id == "_list_buffers" {
                self.handle_buffer_list(conn_prefix, resp);
                return;
            } else if id == "_version" {
                self.handle_version(conn_prefix, &resp);
                return;
            } else if id == "_hotlist" || id == "_hotlist_poll" {
                self.handle_hotlist(conn_prefix, resp);
                return;
            } else if let Some(rest) = id.strip_prefix("_buffer_lines:") {
                let buffer_id = rest.to_string();
                self.handle_buffer_lines(conn_prefix, &buffer_id, resp);
                return;
            } else if let Some(rest) = id.strip_prefix("_nicks:") {
                let buffer_id = rest.to_string();
                self.handle_nick_list(conn_prefix, &buffer_id, resp);
                return;
            } else if let Some(rest) = id.strip_prefix("_buffer_info:") {
                let buffer_id = rest.to_string();
                self.handle_buffer_info(conn_prefix, &buffer_id, resp);
                return;
            }
        }

        if let Some(event) = &resp.event_name {
            match event.as_str() {
                "buffer_line_added" => self.handle_line_added(conn_prefix, resp),
                "buffer_line_data_changed" => self.handle_line_changed(conn_prefix, resp),
                // WeeChat 5.0: the last line of a free buffer (fset, the script manager)
                // was deleted. The body is that line, and its id is its y.
                "buffer_line_removed" => {
                    let line_id = resp.body.as_ref().and_then(|b| b.get("id")).and_then(Self::parse_id);
                    if let (Some(raw_id), Some(line_id)) = (resp.buffer_id, line_id) {
                        if let Some(buffer) = self.buffer_by_id_mut(&format!("{}/{}", conn_prefix, raw_id)) {
                            if let Some(pos) = buffer.messages.iter().position(|m| m.id == line_id) {
                                Arc::make_mut(&mut buffer.messages).remove(pos);
                            }
                        }
                    }
                }
                // Relay API 0.7.0 (WeeChat's development branch): a nick's typing state,
                // or everyone's cleared in a buffer.
                "typing_nick_changed" | "typing_buffer_reset" => match parse_typing_event(&resp) {
                    Some(TypingChange::Nick { buffer_id, nick, state }) => {
                        self.typing_seen(format!("{}/{}", conn_prefix, buffer_id), nick, state);
                    }
                    Some(TypingChange::Reset { buffer_id }) => {
                        self.typing.remove(&format!("{}/{}", conn_prefix, buffer_id));
                    }
                    None => {}
                },
                "buffer_hidden" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                            buf.hidden = true;
                        }
                    }
                }
                "buffer_unhidden" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                            buf.hidden = false;
                        }
                    }
                }
                // The body is the buffer, with its new title.
                "buffer_title_changed" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let title = resp.body.as_ref().and_then(|b| b.get("title")).and_then(|v| v.as_str()).unwrap_or("");
                        self.weechat_list_title(&format!("{}/{}", conn_prefix, raw_id), title);
                    }
                    self.handle_buffer_event(conn_prefix, &resp);
                }
                // The body is the buffer, with its new modes.
                "buffer_modes_changed" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(modes) = resp.body.as_ref().and_then(|b| b.get("modes")).and_then(|v| v.as_str()) {
                            if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                                buf.modes = modes.to_string();
                            }
                        }
                    }
                }
                "nicklist_nick_added" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(nick) = resp.body.as_ref().and_then(|b| b.as_object()).and_then(Self::parse_nick_obj) {
                            if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                                buf.add_nick(nick);
                            }
                        }
                    }
                }
                "nicklist_nick_removing" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(name) = resp.body.as_ref().and_then(|b| b.get("name")).and_then(|v| v.as_str()) {
                            if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                                Arc::make_mut(&mut buf.nicks).retain(|n| n.name != name);
                            }
                        }
                    }
                }
                "nicklist_nick_changed" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        if let Some(updated) = resp.body.as_ref().and_then(|b| b.as_object()).and_then(Self::parse_nick_obj) {
                            if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                                buf.upsert_nick(updated);
                            }
                        }
                    }
                }
                "buffer_cleared" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        self.weechat_list_cleared(&full_id);
                        if let Some(buf) = self.buffer_by_id_mut(&full_id) {
                            Arc::make_mut(&mut buf.messages).clear();
                            buf.last_read_id = None;
                            buf.visit_start_marker_id = None;
                        }
                    }
                }
                "quit" => self.log_conn_for(conn_prefix, "WeeChat quit"),
                "upgrade" => {
                    self.log_conn_for(conn_prefix, "WeeChat is upgrading — waiting for reload…");
                }
                "upgrade_ended" => {
                    if let Some(conn) = self.connections.iter().find(|c| c.prefix == conn_prefix) {
                        conn.client.fetch_buffer_list();
                    }
                    self.log_conn_for(conn_prefix, "WeeChat upgrade complete — re-synced");
                }
                "buffer_localvar_added" | "buffer_localvar_changed" | "buffer_localvar_removed"
                    if self.weechat_lag_only(conn_prefix, &resp) => {}
                // Each of these carries the whole buffer, so only that buffer changes.
                // WeeChat sends `buffer_moved` for every buffer it renumbers, so the
                // order stays right when one is opened or moved.
                "buffer_opened" | "buffer_renamed" | "buffer_moved"
                | "buffer_merged" | "buffer_unmerged" | "buffer_type_changed"
                | "buffer_localvar_added" | "buffer_localvar_changed"
                | "buffer_localvar_removed" => self.handle_buffer_event(conn_prefix, &resp),
                "buffer_closed" => self.handle_buffer_closed(conn_prefix, &resp),
                // Relay API 0.7.0 sends this when /filter changes in WeeChat. The lines
                // we hold have stale `displayed` flags and are fetched again.
                "buffer_lines_filtered" => {
                    if let Some(raw_id) = resp.buffer_id.map(|i| i.to_string()) {
                        let full_id = format!("{}/{}", conn_prefix, raw_id);
                        let loaded = self.buffer_by_id(&full_id).map_or(0, |b| b.messages.len());
                        if loaded > 0 {
                            if let Some(conn) = self.connections.iter().find(|c| c.prefix == conn_prefix) {
                                conn.client.fetch_lines(&raw_id, loaded.max(INITIAL_LINES));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn has_tag(obj: &serde_json::Map<String, Value>, tag: &str) -> bool {
        match obj.get("tags") {
            Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(tag)),
            Some(Value::String(s)) => s.split(',').any(|t| t.trim() == tag),
            _ => false,
        }
    }

    fn parse_id(v: &Value) -> Option<String> {
        v.as_i64().map(|i| i.to_string())
            .or_else(|| v.as_f64().map(|f| (f as i64).to_string()))
            .or_else(|| v.as_str().map(|s| s.to_string()))
    }

    fn parse_completion(resp: &WeeChatResponse) -> crate::relay::models::CompletionReply {
        let mut reply = crate::relay::models::CompletionReply::default();
        let Some(obj) = resp.body.as_ref().and_then(|b| b.as_object()) else { return reply };
        if resp.code.is_some_and(|c| c >= 400) {
            return reply;
        }
        reply.ok = true;
        reply.context = obj.get("context").and_then(|v| v.as_str()).unwrap_or("null").to_string();
        reply.base_word = obj.get("base_word").and_then(|v| v.as_str()).unwrap_or("").to_string();
        reply.position_replace = obj.get("position_replace").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        reply.add_space = obj.get("add_space").and_then(|v| v.as_bool()).unwrap_or(false);
        reply.list = obj.get("list").and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        reply
    }

    fn body_as_vec(resp: &WeeChatResponse) -> Vec<&Value> {
        match &resp.body {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(obj) => vec![obj],
            None => vec![],
        }
    }

    fn parse_date(val: Option<&Value>) -> DateTime<Utc> {
        if let Some(s) = val.and_then(|v| v.as_str()) {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return dt.with_timezone(&Utc);
            }
            if let Ok(secs) = s.parse::<i64>() {
                if let Some(dt) = DateTime::from_timestamp(secs, 0) {
                    return dt;
                }
            }
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
                return chrono::TimeZone::from_local_datetime(&Local, &dt)
                    .single()
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(Utc::now);
            }
        }
        Utc::now()
    }

    /// The buffer's plugin name. API v2 puts it in `local_variables.plugin`; a top-level
    /// `plugin` field is used if present.
    fn buffer_plugin(obj: &serde_json::Map<String, Value>) -> &str {
        obj.get("plugin").and_then(|v| v.as_str())
            .or_else(|| obj.get("local_variables").and_then(|v| v.get("plugin")).and_then(|v| v.as_str()))
            .unwrap_or("")
    }

    fn extract_metadata(
        obj: &serde_json::Map<String, Value>,
        topic: &mut String,
        modes: &mut String,
        kind: &mut String,
        server: &mut String,
        full_name: &str,
        plugin: &str,
    ) {
        let plugin = if plugin.is_empty() { Self::buffer_plugin(obj) } else { plugin };
        *kind = "unknown".to_string();
        *server = "orphans".to_string();

        // Only the main WeeChat buffer is the core header. Other buffers can also report
        // plugin "core" (e.g. highmon, `/buffer add` buffers); they're children of it.
        if full_name == "weechat" || full_name == "core.weechat" || full_name.ends_with(".core.weechat") {
            *kind = "core".to_string();
            *server = "!00_core".to_string();
            return;
        }

        if let Some(vars) = obj.get("local_variables").and_then(|v| v.as_object()) {
            if let Some(t) = vars.get("topic").and_then(|v| v.as_str()) { *topic = t.to_string(); }
            if let Some(k) = vars.get("type").and_then(|v| v.as_str()) { *kind = k.to_string(); }
            if let Some(s) = vars.get("server").and_then(|v| v.as_str()) { *server = s.to_string().to_lowercase(); }
        }

        // A channel's modes are the buffer's own property (WeeChat 4.3 and later).
        if let Some(m) = obj.get("modes").and_then(|v| v.as_str()) { *modes = m.to_string(); }

        if topic.is_empty() {
            if let Some(t) = obj.get("title").and_then(|v| v.as_str()) { *topic = t.to_string(); }
            else if let Some(t) = obj.get("topic").and_then(|v| v.as_str()) { *topic = t.to_string(); }
            else if let Some(t) = obj.get("topic_string").and_then(|v| v.as_str()) { *topic = t.to_string(); }
        }

        if plugin == "irc" {
            let parts: Vec<&str> = full_name.split('.').collect();
            if parts.len() >= 2 {
                let net_candidate = if parts[1] == "server" && parts.len() >= 3 {
                    if *kind == "unknown" { *kind = "server".to_string(); }
                    parts[2]
                } else {
                    parts[1]
                };
                if *server == "orphans" {
                    *server = net_candidate.to_string().to_lowercase();
                }
            }
            if *kind == "unknown" {
                if parts.len() <= 2 || (parts.len() == 3 && parts[1] == "server") { *kind = "server".to_string(); }
                else { *kind = "channel".to_string(); }
            }
        } else {
            // Non-IRC buffers only form their own network group when they say so
            // (server var + type server/channel/private, e.g. a Matrix plugin). Everything
            // else (fset, highmon, xfer, scripts…) is a child of the core buffer.
            let own_network = *server != "orphans"
                && matches!(kind.as_str(), "server" | "channel" | "private");
            if !own_network {
                *server = "!00_core".to_string();
                if *kind != "channel" && *kind != "private" { *kind = "plugin".to_string(); }
            }
        }
    }

    fn sort_buffers(buffers: &mut [Buffer]) {
        buffers.sort_by(|a, b| {
            if a.server != b.server {
                return a.server.cmp(&b.server);
            }

            let a_is_root = a.kind == "core" || a.kind == "server";
            let b_is_root = b.kind == "core" || b.kind == "server";

            if a_is_root && !b_is_root { return std::cmp::Ordering::Less; }
            if b_is_root && !a_is_root { return std::cmp::Ordering::Greater; }

            a.number.cmp(&b.number)
        });
    }

    /// Takes the lag from a local variable event on an IRC server buffer, and says
    /// whether that was all that changed, so the buffer list needn't be fetched again.
    fn weechat_lag_only(&mut self, conn_prefix: &str, resp: &WeeChatResponse) -> bool {
        let (Some(id), Some(vars)) = (
            resp.buffer_id,
            resp.body.as_ref().and_then(|b| b.get("local_variables")).and_then(|v| v.as_object()),
        ) else { return false };
        let is_server = vars.get("plugin").and_then(|v| v.as_str()) == Some("irc")
            && vars.get("type").and_then(|v| v.as_str()) == Some("server");
        if let (true, Some(server)) = (is_server, vars.get("server").and_then(|v| v.as_str())) {
            let lag = crate::ui::lag::weechat_lag(vars, std::time::Instant::now());
            if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
                conn.lag.entry(server.to_lowercase()).or_default().apply(lag);
            }
        }
        let rest = crate::ui::lag::vars_without_lag(vars);
        let full_id = format!("{}/{}", conn_prefix, id);
        if self.weechat_localvars.get(&full_id) == Some(&rest) {
            return true;
        }
        self.weechat_localvars.insert(full_id, rest);
        false
    }

    fn handle_buffer_list(&mut self, conn_prefix: &str, resp: WeeChatResponse) {
        let body = Self::body_as_vec(&resp);
        let mut status = BufferStatus::default();
        let new_conn_buffers: Vec<Buffer> = body.iter()
            .filter_map(|val| val.as_object())
            .filter_map(|obj| self.parse_buffer_obj(conn_prefix, obj, &mut status))
            .collect();
        self.apply_buffer_status(conn_prefix, status);
        self.apply_conn_buffers(conn_prefix, new_conn_buffers, true);
    }

    /// Handles a buffer event that carries the whole buffer, such as opened, renamed,
    /// moved or a changed local variable. Only that buffer is replaced or added, and
    /// the list isn't fetched again.
    fn handle_buffer_event(&mut self, conn_prefix: &str, resp: &WeeChatResponse) {
        let Some(obj) = resp.body.as_ref().and_then(|b| b.as_object()) else { return };
        let pfx = format!("{}/", conn_prefix);
        // Nothing to patch until the first list is in. That list holds this buffer.
        if !self.buffers.iter().any(|b| b.id.starts_with(&pfx)) {
            return;
        }
        let mut status = BufferStatus::default();
        let Some(updated) = self.parse_buffer_obj(conn_prefix, obj, &mut status) else { return };
        self.apply_buffer_status(conn_prefix, status);
        let mut conn_buffers: Vec<Buffer> = self.buffers.iter()
            .filter(|b| b.id.starts_with(&pfx) && b.id != updated.id)
            .cloned()
            .collect();
        conn_buffers.push(updated);
        self.apply_conn_buffers(conn_prefix, conn_buffers, false);
    }

    /// `buffer_closed` carries only the buffer id. The buffer is dropped from the list.
    fn handle_buffer_closed(&mut self, conn_prefix: &str, resp: &WeeChatResponse) {
        let Some(raw_id) = resp.buffer_id else { return };
        let full_id = format!("{}/{}", conn_prefix, raw_id);
        if self.buffer_idx_of(&full_id).is_none() {
            return;
        }
        let pfx = format!("{}/", conn_prefix);
        let conn_buffers: Vec<Buffer> = self.buffers.iter()
            .filter(|b| b.id.starts_with(&pfx) && b.id != full_id)
            .cloned()
            .collect();
        self.weechat_localvars.remove(&full_id);
        self.typing.remove(&full_id);
        self.apply_conn_buffers(conn_prefix, conn_buffers, false);
    }

    /// Our nick and the lag per IRC server, read from the buffers' local variables.
    fn apply_buffer_status(&mut self, conn_prefix: &str, status: BufferStatus) {
        if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
            for (server, nick) in status.own_nicks {
                conn.server_status.entry(server).or_default().nick = nick;
            }
            for (server, lag) in status.lags {
                conn.lag.entry(server).or_default().apply(lag);
            }
        }
    }

    /// Turns a buffer object from the relay into the app's buffer. Lines, nicks and
    /// unread state the app already holds for it are kept.
    fn parse_buffer_obj(&mut self, conn_prefix: &str, obj: &serde_json::Map<String, Value>, status: &mut BufferStatus) -> Option<Buffer> {
        let now = std::time::Instant::now();
        let raw_id = obj.get("id").and_then(Self::parse_id)?;

        let number = obj.get("number").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        let name = obj.get("short_name").and_then(|v| v.as_str())
            .or_else(|| obj.get("name").and_then(|v| v.as_str()))
            .unwrap_or("unknown").to_string();
        let raw_full_name = obj.get("name").and_then(|v| v.as_str()).unwrap_or(&name).to_string();
        let plugin = Self::buffer_plugin(obj).to_string();
        let hidden = obj.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
        let has_nicklist = obj.get("nicklist").and_then(|v| v.as_bool()).unwrap_or(true);
        let relay_last_read_id = obj.get("last_read_line_id").and_then(Self::parse_id)
            .or_else(|| obj.get("last_read_line").and_then(|v| v.as_object()).and_then(|o| o.get("id")).and_then(Self::parse_id));

        let full_id = format!("{}/{}", conn_prefix, raw_id);
        let full_full_name = format!("{}/{}", conn_prefix, raw_full_name);

        let mut topic = String::new();
        let mut modes = String::new();
        let mut kind = String::new();
        let mut server = String::new();

        let mut messages = Arc::default();
        let mut nicks = Arc::default();
        let mut activity = BufferActivity::None;
        let mut unread_count = 0u32;
        let mut last_read_id = None;
        let mut visit_start_marker_id = None;
        let mut last_markread_ts = None;

        // A reconnect drops the connection's buffers before the first list comes in,
        // so `existing` is found on a later list or a buffer event. Keep the unread
        // divider then, or the chat jumps.
        if let Some(existing) = self.buffer_by_id(&full_id) {
            messages = existing.messages.clone();
            nicks = existing.nicks.clone();
            activity = existing.activity;
            unread_count = existing.unread_count;
            last_read_id = existing.last_read_id.clone();
            visit_start_marker_id = existing.visit_start_marker_id.clone();
            last_markread_ts = existing.last_markread_ts;
        }
        let muted = self.muted_buffer_names.contains(&full_full_name);
        let full_name_key = full_full_name.clone();
        if relay_last_read_id.is_some() {
            last_read_id = relay_last_read_id.clone();
        }

        // Use raw_full_name (without prefix) for metadata extraction
        Self::extract_metadata(obj, &mut topic, &mut modes, &mut kind, &mut server, &raw_full_name, &plugin);

        if let Some(nick) = obj.get("local_variables").and_then(|v| v.get("nick")).and_then(|v| v.as_str()) {
            if plugin == "irc" && !nick.is_empty() { status.own_nicks.push((server.clone(), nick.to_string())); }
        }
        if let Some(vars) = obj.get("local_variables").and_then(|v| v.as_object()) {
            self.weechat_localvars.insert(full_id.clone(), crate::ui::lag::vars_without_lag(vars));
            if plugin == "irc" && kind == "server" {
                status.lags.push((server.clone(), crate::ui::lag::weechat_lag(vars, now)));
            }
        }

        // Core and server buffers never have a usable nicklist regardless of
        // what the relay reports (unwrap_or(true) above can over-report).
        let effective_nicklist = has_nicklist
            && kind != "core"
            && kind != "server";

        Some(Buffer {
            id: full_id,
            number,
            name,
            full_name: full_full_name,
            plugin,
            kind,
            server,
            messages,
            nicks,
            activity,
            unread_count,
            last_read_id,
            topic,
            modes,
            hidden,
            muted,
            notify: self.buffer_notify.get(&full_name_key).copied().unwrap_or_default(),
            has_nicklist: effective_nicklist,
            visit_start_marker_id,
            last_markread_ts,
        })
    }

    /// Makes `new_conn_buffers` this connection's buffers. They get sorted and put in
    /// the user's order, and if the open buffer is gone its neighbour is opened.
    /// `whole_list` marks a full `GET /api/buffers` reply. Only that one asks for the
    /// hotlist afterwards.
    fn apply_conn_buffers(&mut self, conn_prefix: &str, mut new_conn_buffers: Vec<Buffer>, whole_list: bool) {
        if !new_conn_buffers.is_empty() {
            // The first list after connecting is logged. Later ones follow buffer
            // events, which come in dozens when WeeChat reconnects a network.
            let first_list = whole_list && {
                let pfx = format!("{}/", conn_prefix);
                !self.buffers.iter().any(|b| b.id.starts_with(&pfx))
            };
            let network_count = {
                let mut seen = std::collections::HashSet::new();
                new_conn_buffers.iter().filter(|b| b.kind != "core").for_each(|b| { seen.insert(&b.server); });
                seen.len()
            };
            if first_list {
                self.log_conn_for(conn_prefix, format!(
                    "← GET /api/buffers  {} buffers, {} network(s)",
                    new_conn_buffers.len(), network_count
                ));
            }
            Self::sort_buffers(&mut new_conn_buffers);

            // Remove old buffers for this connection, then add new ones
            let pfx = format!("{}/", conn_prefix);
            // Where the open buffer is, in case the new list has dropped it.
            let selected_pos = self.selected_buffer_id.as_ref()
                .filter(|id| id.starts_with(&pfx))
                .and_then(|id| self.buffers.iter().position(|b| &b.id == id));
            self.buffers.retain(|b| !b.id.starts_with(&pfx));
            self.buffers.extend(new_conn_buffers);

            // Re-apply user's custom ordering
            if !self.buffer_order.is_empty() {
                apply_buffer_order(&mut self.buffers, &self.buffer_order, |b| b.id.clone());
            }

            // When multiple connections are present, group all buffers by connection prefix
            // so each connection's buffers appear together in the sidebar.
            let conn_count = {
                let mut seen = std::collections::HashSet::new();
                for b in &self.buffers {
                    if let Some(p) = b.id.split('/').next() { seen.insert(p.to_string()); }
                }
                seen.len()
            };
            if conn_count > 1 {
                self.buffers.sort_by(|a, b| {
                    let pa = a.id.split('/').next().unwrap_or("");
                    let pb = b.id.split('/').next().unwrap_or("");
                    pa.cmp(pb)
                });
            }
            self.rebuild_buffer_idx();

            // The open buffer was closed in WeeChat: the nearest one left takes its place.
            if let (Some(pos), Some(id)) = (selected_pos, self.selected_buffer_id.clone()) {
                if !self.buffer_idx.contains_key(&id) {
                    let nearest = nearest_left(&self.buffers, &pfx, pos);
                    // Not through select_buffer's "leaving": the old buffer is gone.
                    self.selected_buffer_id = None;
                    if let Some(next) = nearest {
                        self.select_buffer(next);
                    }
                }
            }

            if let Some(target) = self.pending_buffer_switch.take() {
                // The buffer of that name: its short name, or the last part of its full
                // name (`irc.libera.#chan`). Not any name that merely ends the same way.
                let named = |b: &Buffer| b.name.eq_ignore_ascii_case(&target)
                    || b.full_name.len() > target.len()
                        && b.full_name.is_char_boundary(b.full_name.len() - target.len())
                        && b.full_name[b.full_name.len() - target.len()..].eq_ignore_ascii_case(&target)
                        && b.full_name[..b.full_name.len() - target.len()].ends_with(['.', '/']);
                if let Some(found) = self.buffers.iter().find(|b| b.id.starts_with(&format!("{conn_prefix}/")) && named(b)) {
                    let id = found.id.clone();
                    self.select_buffer(id);
                } else {
                    self.pending_buffer_switch = Some(target);
                }
            }

            if self.selected_buffer_id.is_none() {
                if let Some(first) = self.buffers.first() {
                    let id = first.id.clone();
                    self.select_buffer(id);
                }
            }

            // Lines that came in before their buffer was listed.
            self.replay_pending_lines(conn_prefix);

            if first_list {
                self.log_conn_for(conn_prefix, "→ GET /api/hotlist");
            }
            if let Some(conn) = self.connections.iter().find(|c| c.prefix == conn_prefix).filter(|_| whole_list) {
                if first_list {
                    conn.client.fetch_hotlist();
                } else {
                    conn.client.poll_hotlist();
                }
            }
        }
        // Whatever is left belongs to buffers the list does not have.
        let pfx = format!("{}/", conn_prefix);
        self.pending_weechat_lines.retain(|id, _| !id.starts_with(&pfx));
    }

    /// `GET /api/version`: logged, and kept so features newer than the relay are
    /// left out.
    fn handle_version(&mut self, conn_prefix: &str, resp: &WeeChatResponse) {
        let Some(body) = resp.body.as_ref() else { return };
        let text = |key: &str| body.get(key).and_then(|v| v.as_str()).unwrap_or("?").to_string();
        let api = body.get("relay_api_version_number").and_then(|v| v.as_u64()).map(|n| n as u32);
        self.log_conn_for(conn_prefix, format!(
            "WeeChat {}, relay API {}", text("weechat_version"), text("relay_api_version")
        ));
        if let Some(conn) = self.connections.iter_mut().find(|c| c.prefix == conn_prefix) {
            conn.relay_api = api;
        }
    }

    fn handle_hotlist(&mut self, conn_prefix: &str, resp: WeeChatResponse) {
        let body = Self::body_as_vec(&resp);
        let is_initial = resp.request_id.as_deref() == Some("_hotlist");
        // The whole hotlist, not one entry of it from an event.
        let whole = is_initial || resp.request_id.as_deref() == Some("_hotlist_poll");
        let mut listed = std::collections::HashSet::new();
        let entry_count = body.len();
        if is_initial {
            self.log_conn_for(conn_prefix, format!("← GET /api/hotlist  {} active entr{}", entry_count, if entry_count == 1 { "y" } else { "ies" }));
        }
        for val in body {
            if let Some(obj) = val.as_object() {
                let raw_buffer_id = obj.get("buffer_id").and_then(Self::parse_id);
                let priority = obj.get("priority")
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                    .unwrap_or(0);

                if let Some(raw_buffer_id) = raw_buffer_id {
                    let buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
                    listed.insert(buffer_id.clone());
                    if self.selected_buffer_id.as_deref() == Some(&buffer_id) {
                        continue;
                    }
                    if self.buffers.iter().any(|b| b.id == buffer_id && (b.muted || crate::ui::fset::is_fset_buffer(&b.full_name) || crate::ui::scripts::is_script_buffer(&b.full_name))) {
                        continue;
                    }
                    if self.cleared_buffer_ids.contains(&buffer_id) {
                        continue;
                    }
                    if let Some(buffer) = self.buffer_by_id_mut(&buffer_id) {
                        let Some(mapped) = hotlist_activity(priority, buffer.notify) else { continue };
                        buffer.activity = buffer.activity.max(mapped);
                        if let Some(count_arr) = obj.get("count").and_then(|v| v.as_array()) {
                            let n = |i: usize| count_arr.get(i).and_then(|v| v.as_i64()).unwrap_or(0).max(0);
                            let total = if buffer.notify == NotifyLevel::Mentions {
                                n(2) + n(3)
                            } else {
                                n(1) + n(2) + n(3)
                            };
                            buffer.unread_count = buffer.unread_count.max(total.min(u32::MAX as i64) as u32);
                        }
                    }
                }
            }
        }
        if whole {
            self.hotlist_listed(conn_prefix, listed);
        }
    }

    fn handle_buffer_lines(&mut self, conn_prefix: &str, raw_buffer_id: &str, resp: WeeChatResponse) {
        let full_buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
        let body = Self::body_as_vec(&resp);
        let lines: Vec<Line> = body.iter().filter_map(|val| {
            let obj = val.as_object()?;
            let displayed = obj.get("displayed").and_then(|v| v.as_bool()).unwrap_or(true);
            let id = obj.get("id").and_then(Self::parse_id)
                .unwrap_or_else(|| "unknown".to_string());
            let prefix = obj.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
            let message = obj.get("message").and_then(|v| v.as_str()).unwrap_or("");
            let timestamp = Self::parse_date(obj.get("date"));
            let highlight = obj.get("highlight").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(Line::new(id, timestamp, prefix.to_string(), message.to_string(), displayed, highlight))
        }).collect();

        let mut log_entry: Option<String> = None;
        let is_load_more = self.loading_more_buffer_id.as_deref() == Some(&full_buffer_id);
        let is_selected = self.selected_buffer_id.as_deref() == Some(&full_buffer_id);
        if let Some(idx) = self.buffer_idx_of(&full_buffer_id) {
            let buffer = &mut self.buffers[idx];
            let mut deque: std::collections::VecDeque<Line> = lines.into();
            if deque.len() > MAX_STORED_LINES {
                let excess = deque.len() - MAX_STORED_LINES;
                deque.drain(0..excess);
            }
            let line_count = deque.len();
            log_entry = Some(format!(
                "← GET /api/buffers/{}/lines  {} lines{}  [#{}]",
                raw_buffer_id, line_count,
                if is_load_more { " (load more)" } else { "" },
                buffer.name
            ));
            buffer.messages = Arc::new(deque);
            if is_selected {
                // Anchor the unread divider before advancing last_read_id.
                // Handles the case where the buffer was already active at reconnect
                // (select_buffer never re-fires), so the marker is still None here.
                if buffer.visit_start_marker_id.is_none() {
                    buffer.visit_start_marker_id = buffer.last_read_id.clone();
                }
                if let Some(last) = buffer.messages.back() {
                    buffer.last_read_id = Some(last.id.clone());
                }
            } else if buffer.last_read_id.is_none() {
                if let Some(last) = buffer.messages.back() {
                    buffer.last_read_id = Some(last.id.clone());
                }
            }
        }
        if is_load_more {
            self.loading_more_buffer_id = None;
        }
        if let Some(entry) = log_entry {
            self.log_conn_for(conn_prefix, entry);
        }
    }

    fn handle_buffer_info(&mut self, conn_prefix: &str, raw_buffer_id: &str, resp: WeeChatResponse) {
        let full_buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
        let body = Self::body_as_vec(&resp);
        for val in body {
            if let Some(obj) = val.as_object() {
                if let Some(buffer) = self.buffer_by_id_mut(&full_buffer_id) {
                    // Strip prefix from full_name for metadata extraction
                    let pfx = format!("{}/", conn_prefix);
                    let raw_full_name = buffer.full_name.strip_prefix(&pfx).unwrap_or(&buffer.full_name).to_string();
                    let plugin = buffer.plugin.clone();
                    Self::extract_metadata(obj, &mut buffer.topic, &mut buffer.modes, &mut buffer.kind, &mut buffer.server, &raw_full_name, &plugin);
                }
            }
        }
    }

    fn handle_nick_list(&mut self, conn_prefix: &str, raw_buffer_id: &str, resp: WeeChatResponse) {
        let full_buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
        if let Some(body) = &resp.body {
            let mut nicks = Vec::new();
            self.extract_nicks(body, &mut nicks);
            if let Some(buffer) = self.buffer_by_id_mut(&full_buffer_id) {
                buffer.set_nicks(nicks);
            }
        }
    }

    fn parse_nick_obj(obj: &serde_json::Map<String, Value>) -> Option<Nick> {
        let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() { return None; }
        let prefix = obj.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
        let color = obj.get("color").and_then(|v| v.as_str()).unwrap_or("");
        let color_ansi = if color.is_empty() {
            obj.get("color_name").and_then(|v| v.as_str()).unwrap_or("").to_string()
        } else {
            color.to_string()
        };
        Some(Nick { name: name.to_string(), prefix: prefix.to_string(), color_ansi, away: false })
    }

    fn extract_nicks(&self, val: &Value, nicks: &mut Vec<Nick>) {
        if let Some(obj) = val.as_object() {
            if let Some(Value::Array(nick_arr)) = obj.get("nicks") {
                for n in nick_arr {
                    if let Some(no) = n.as_object() {
                        if let Some(nick) = Self::parse_nick_obj(no) {
                            nicks.push(nick);
                        }
                    }
                }
            }
            if let Some(Value::Array(groups)) = obj.get("groups") {
                for g in groups {
                    self.extract_nicks(g, nicks);
                }
            }
        }
    }

    /// The app's own rules for a line from IRC, soju, ZNC or Injected: an ignored
    /// nick's line is filtered (shown only with Show filtered lines), and a highlight
    /// word makes it a highlight. True when we sent it.
    pub(crate) fn apply_line_rules(&self, conn_prefix: &str, buffer_id: &str, line: &mut Line) -> bool {
        if !crate::ui::app::is_chat_prefix(&line.plain_prefix) {
            return false;
        }
        let Some(server) = self.buffer_by_id(buffer_id).map(|b| b.server.clone()) else { return false };
        let Some(nick) = crate::ui::app::prefix_nick(line).map(|(n, _)| n.to_string()) else { return false };
        let ours = self.connections.iter().find(|c| c.prefix == conn_prefix)
            .and_then(|c| c.server_status.get(&server))
            .is_some_and(|s| s.nick.eq_ignore_ascii_case(&nick));
        if ours {
            return true;
        }
        if crate::ui::ignore::is_ignored(&self.ignores, &format!("{}|{}", conn_prefix, server), &nick) {
            line.displayed = false;
        } else if !line.highlight && crate::ui::ignore::mentions_any(&line.plain_message_lower, &self.highlight_words) {
            line.highlight = true;
            line.notify = true;
        }
        false
    }

    /// The smart filter for IRC, soju, ZNC and Injected: a join, part, quit or nick
    /// change shows only for a nick that spoke lately. Returns the id of an earlier
    /// join line to show. WeeChat filters on its server.
    pub(crate) fn smart_filter_line(&mut self, conn_prefix: &str, buffer_id: &str, line: &mut Line) -> Option<String> {
        if !self.smart_filter {
            return None;
        }
        let mut smart = self.smart_filters.remove(buffer_id).unwrap_or_default();
        let reveal = self.smart_filter_with(&mut smart, conn_prefix, buffer_id, line);
        self.smart_filters.insert(buffer_id.to_string(), smart);
        reveal
    }

    fn smart_filter_with(&self, smart: &mut crate::relay::smartfilter::SmartFilter, conn_prefix: &str, buffer_id: &str, line: &mut Line) -> Option<String> {
        if !self.smart_filter
            || self.connections.iter().any(|c| c.prefix == conn_prefix && c.backend_type == crate::ui::app::BackendType::WeeChat)
        {
            return None;
        }
        let ours = line.presence.as_ref().is_some_and(|p| {
            let server = self.buffer_by_id(buffer_id).map(|b| b.server.clone()).unwrap_or_default();
            self.connections.iter().find(|c| c.prefix == conn_prefix)
                .and_then(|c| c.server_status.get(&server))
                .is_some_and(|s| s.nick.eq_ignore_ascii_case(&p.nick))
        });
        smart.apply(line, ours, chrono::Duration::minutes(self.smart_filter_minutes as i64))
    }

    /// Hide or show the loaded lines of IRC, soju, ZNC and Injected buffers after the
    /// ignore list changed. Those backends' lines are otherwise always displayed.
    pub(crate) fn reapply_ignores(&mut self) {
        let prefixes: Vec<String> = self.connections.iter()
            .filter(|c| c.backend_type != crate::ui::app::BackendType::WeeChat)
            .map(|c| c.prefix.clone())
            .collect();
        let ignores = self.ignores.clone();
        for buf in self.buffers.iter_mut() {
            let Some(prefix) = prefixes.iter().find(|p| buf.id.starts_with(&format!("{}/", p))) else { continue };
            let network = format!("{}|{}", prefix, buf.server);
            let hide = |line: &Line| crate::ui::app::is_chat_prefix(&line.plain_prefix)
                && crate::ui::app::prefix_nick(line).is_some_and(|(nick, _)| crate::ui::ignore::is_ignored(&ignores, &network, nick));
            if buf.messages.iter().any(|l| l.displayed == hide(l)) {
                for line in Arc::make_mut(&mut buf.messages).iter_mut() {
                    line.displayed = !hide(line);
                }
            }
        }
    }

    /// Fire a highlight notification for `buffer_id` (full prefixed id) with a
    /// per-buffer 3-second cooldown. Also requests user-attention so the dock
    /// bounces / taskbar flashes. Used by both the WeeChat and IRC backends.
    /// Title format:
    ///   - channel highlight: `<channel> — <sender>`
    ///   - private message:  `<sender>` (no channel prefix)
    pub(crate) fn notify_highlight(
        &mut self,
        buffer_id: &str,
        buffer_name: &str,
        prefix: &str,
        message: &str,
    ) {
        let now = std::time::Instant::now();
        let cooldown = std::time::Duration::from_secs(3);
        let suppress = self
            .last_notif_at
            .get(buffer_id)
            .map(|last| now.duration_since(*last) < cooldown)
            .unwrap_or(false);
        if suppress {
            return;
        }
        self.last_notif_at.insert(buffer_id.to_string(), now);
        self.request_attention = true;

        let sender = Self::strip_ansi(prefix);
        // A long message is cut: a notification shows a few lines at most.
        let body: String = Self::strip_ansi(message).chars().take(300).collect();

        // Channel buffers in IRC start with #/&/!, WeeChat passes the same. If
        // the buffer name looks like a channel, prefix the title with it; for
        // PMs (or core/server buffers) just use the sender.
        let is_channel_like = buffer_name.starts_with('#')
            || buffer_name.starts_with('&')
            || buffer_name.starts_with('!');
        let title = if is_channel_like && !sender.is_empty() {
            format!("{} — {}", buffer_name, sender)
        } else if sender.is_empty() {
            buffer_name.to_string()
        } else {
            sender
        };

        crate::ui::notify::show(crate::ui::notify::Notification {
            app_name: "WeeChatRS".to_string(),
            title,
            body,
        });
    }

/// IRC, soju, ZNC and Injected buffers arrive one by one; each time, the
    /// connection's buffers take the order the user gave them, kept by `local_buffer_key`.
    fn apply_saved_order_for(&mut self, conn_prefix: &str) {
        if self.buffer_order.is_empty()
            || !self.connections.iter().any(|c| c.prefix == conn_prefix && c.backend_type != crate::ui::app::BackendType::WeeChat)
        {
            return;
        }
        let pfx = format!("{}/", conn_prefix);
        let (Some(first), Some(last)) = (
            self.buffers.iter().position(|b| b.id.starts_with(&pfx)),
            self.buffers.iter().rposition(|b| b.id.starts_with(&pfx)),
        ) else { return };
        apply_buffer_order(&mut self.buffers[first..=last], &self.buffer_order, |b| crate::ui::app::local_buffer_key(conn_prefix, b));
    }

        pub(crate) fn strip_ansi(text: &str) -> String {
        ansi_re().replace_all(text, "").to_string()
    }

    fn handle_line_added(&mut self, conn_prefix: &str, resp: WeeChatResponse) {
        let body = Self::body_as_vec(&resp);
        for val in body {
            if let Some(obj) = val.as_object() {
                let raw_buffer_id = resp.buffer_id.map(|i| i.to_string())
                    .or_else(|| obj.get("buffer_id").and_then(Self::parse_id));
                // A new buffer's first line can beat the buffer list: keep it until the list is in.
                if let Some(raw) = &raw_buffer_id {
                    let buffer_id = format!("{}/{}", conn_prefix, raw);
                    if self.buffer_idx_of(&buffer_id).is_none() {
                        let held = self.pending_weechat_lines.entry(buffer_id).or_default();
                        if held.len() < PENDING_LINES_PER_BUFFER {
                            held.push(val.clone());
                        }
                        continue;
                    }
                }
                self.handle_line_obj(conn_prefix, resp.buffer_id, obj);
            }
        }
    }

    /// Plays the lines held for buffers that were unknown when they arrived.
    fn replay_pending_lines(&mut self, conn_prefix: &str) {
        let pfx = format!("{}/", conn_prefix);
        let ids: Vec<String> = self.pending_weechat_lines.keys()
            .filter(|id| id.starts_with(&pfx) && self.buffer_idx_of(id).is_some())
            .cloned()
            .collect();
        for id in ids {
            let raw = id[pfx.len()..].parse::<i64>().ok();
            for val in self.pending_weechat_lines.remove(&id).unwrap_or_default() {
                if let Some(obj) = val.as_object() {
                    self.handle_line_obj(conn_prefix, raw, obj);
                }
            }
        }
    }

    fn handle_line_obj(&mut self, conn_prefix: &str, resp_buffer_id: Option<i64>, obj: &serde_json::Map<String, Value>) {
        let displayed = obj.get("displayed").and_then(|v| v.as_bool()).unwrap_or(true);
        let raw_buffer_id = resp_buffer_id.map(|i| i.to_string())
            .or_else(|| obj.get("buffer_id").and_then(Self::parse_id));

        let is_highlight = obj.get("highlight").and_then(|v| v.as_bool()).unwrap_or(false);
        let notify_level = obj.get("notify_level")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0);
        let is_self_msg = Self::has_tag(obj, "self_msg");
        let is_notify_none = Self::has_tag(obj, "notify_none");
        let is_join_part = Self::has_tag(obj, "irc_join")
            || Self::has_tag(obj, "irc_part")
            || Self::has_tag(obj, "irc_quit");

        let Some(raw_buffer_id) = raw_buffer_id else { return };
        let buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
        let prefix = obj.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
        let message = obj.get("message").and_then(|v| v.as_str()).unwrap_or("");
        let id = obj.get("id").and_then(Self::parse_id)
            .unwrap_or_else(|| Utc::now().timestamp_nanos_opt().unwrap_or(0).to_string());
        let timestamp = Self::parse_date(obj.get("date"));

        let line = Line::new(id, timestamp, prefix.to_string(), message.to_string(), displayed, is_highlight);
        self.weechat_list_row(&buffer_id, message);

        let is_selected = self.selected_buffer_id.as_deref() == Some(&buffer_id);
        let mut notify_data: Option<(String, String, String)> = None;
        let mut new_mention = false;
        // Our own message coming back: it takes the place of the local line.
        if is_self_msg {
            if let Some(idx) = self.buffer_idx_of(&buffer_id) {
                let buffer = &mut self.buffers[idx];
                if self.pending_echoes.reconcile(&buffer_id, Arc::make_mut(&mut buffer.messages), &line) {
                    if is_selected { buffer.last_read_id = Some(line.id.clone()); }
                    return;
                }
            }
        }
        if let Some(idx) = self.buffer_idx_of(&buffer_id) {
            let buffer = &mut self.buffers[idx];
            if let Some(pos) = buffer.messages.iter().rposition(|m| m.id == line.id) {
                // Buffers with free content (fset, highmon…) reprint a line at the
                // same y, which reuses its id: replace the old text.
                if buffer.messages[pos].message != line.message || buffer.messages[pos].prefix != line.prefix {
                    Arc::make_mut(&mut buffer.messages)[pos] = line.clone();
                }
            } else {
                Arc::make_mut(&mut buffer.messages).push_back(line.clone());
                if buffer.messages.len() > MAX_STORED_LINES {
                    Arc::make_mut(&mut buffer.messages).pop_front();
                }
                new_mention = is_highlight && displayed && !is_self_msg && !is_selected
                    && !buffer.muted && buffer.name != "highmon"
                    && !crate::ui::app::is_highmon_buffer(&buffer.full_name);

                if is_selected {
                    buffer.last_read_id = Some(line.id.clone());
                } else if crate::ui::fset::is_fset_buffer(&buffer.full_name) || crate::ui::scripts::is_script_buffer(&buffer.full_name) {
                    // fset and the script manager redraw themselves a line at a time,
                    // so there's nothing to read.
                } else if displayed && !buffer.muted && !is_notify_none && !is_self_msg {
                    if let Some((activity, notifies)) = weechat_line_activity(notify_level, is_highlight, buffer.notify) {
                        if !is_join_part {
                            buffer.unread_count = buffer.unread_count.saturating_add(1);
                        }

                        if activity > buffer.activity {
                            buffer.activity = activity;
                            self.cleared_buffer_ids.remove(&buffer_id);
                        }

                        if notifies {
                            notify_data = Some((
                                buffer.name.clone(),
                                prefix.to_string(),
                                message.to_string(),
                            ));
                        }
                    }
                }
            }
        }
        if is_selected {
            self.read_sync_soon();
        }
        if new_mention {
            self.count_mention(&buffer_id);
        }
        if let Some((name, p, m)) = notify_data {
            self.notify_highlight(&buffer_id, &name, &p, &m);
        }
    }

    fn handle_line_changed(&mut self, conn_prefix: &str, resp: WeeChatResponse) {
        let body = Self::body_as_vec(&resp);
        for val in body {
            if let Some(obj) = val.as_object() {
                let raw_buffer_id = resp.buffer_id.map(|i| i.to_string())
                    .or_else(|| obj.get("buffer_id").and_then(Self::parse_id));
                let line_id = obj.get("id").and_then(Self::parse_id);
                let displayed = obj.get("displayed").and_then(|v| v.as_bool()).unwrap_or(true);

                if let (Some(raw_buffer_id), Some(line_id)) = (raw_buffer_id, line_id) {
                    let buffer_id = format!("{}/{}", conn_prefix, raw_buffer_id);
                    if let Some(buffer) = self.buffer_by_id_mut(&buffer_id) {
                        let new_text = obj.get("message").and_then(|v| v.as_str()).map(|message| {
                            (obj.get("prefix").and_then(|v| v.as_str()).unwrap_or("").to_string(), message.to_string())
                        });
                        if let Some(line) = Arc::make_mut(&mut buffer.messages).iter_mut().find(|m| m.id == line_id) {
                            line.displayed = displayed;
                            // Free-content buffers (fset) rewrite a line in place.
                            if let Some((prefix, message)) = new_text {
                                if line.message != message || line.prefix != prefix {
                                    *line = Line::new(line.id.clone(), line.timestamp, prefix, message, displayed, line.highlight).notifying(line.notify);
                                }
                            }
                        } else if displayed {
                            let prefix = obj.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
                            let message = obj.get("message").and_then(|v| v.as_str()).unwrap_or("");
                            let timestamp = Self::parse_date(obj.get("date"));
                            Arc::make_mut(&mut buffer.messages).push_back(Line::new(line_id, timestamp, prefix.to_string(), message.to_string(), displayed, false));
                            if buffer.messages.len() > MAX_STORED_LINES {
                                Arc::make_mut(&mut buffer.messages).pop_front();
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Re-apply the user's saved buffer order. Groups follow the saved position of their
/// header (server/core row); children always stay directly under their own group's
/// header, and a saved position only orders them within that group. That way a buffer
/// whose group changed (e.g. a plugin buffer moved under core) can't end up stranded
/// between other networks.
/// Sorts buffers into the user's saved order, `order` holding each buffer's `key`:
/// the id for WeeChat, `local_buffer_key` for the other connections, whose ids
/// don't last from one session to the next. Groups keep their channels under them,
/// and buffers the order doesn't know go after the known ones.
pub(crate) fn apply_buffer_order(buffers: &mut [Buffer], order: &[String], key: impl Fn(&Buffer) -> String) {
    let max_order = order.len();
    let position: std::collections::HashMap<&str, usize> = order.iter().enumerate()
        .rev()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let is_root = |b: &Buffer| b.kind == "server" || b.kind == "core";

    // A group is a server on one connection: two connections can share a network name,
    // and every WeeChat connection has a core group.
    let group_key = |b: &Buffer| (b.id.split_once('/').map_or("", |(conn, _)| conn).to_string(), b.server.clone());
    // Earliest saved position of each group's header.
    let mut header_pos: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    for b in buffers.iter().filter(|b| is_root(b)) {
        if let Some(&pos) = position.get(key(b).as_str()) {
            header_pos.entry(group_key(b)).and_modify(|p| *p = (*p).min(pos)).or_insert(pos);
        }
    }

    // Groups the order doesn't know keep their place among themselves.
    let mut first_seen: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    for (i, b) in buffers.iter().enumerate() {
        first_seen.entry(group_key(b)).or_insert(i);
    }

    buffers.sort_by_cached_key(|b| {
        // The core group (WeeChat buffer + plugin buffers) is always first, like buffer 1.
        let g = group_key(b);
        let group = if b.server == "!00_core" {
            0
        } else {
            1 + header_pos.get(&g).copied().unwrap_or(max_order + first_seen[&g])
        };
        let within = if is_root(b) {
            0
        } else {
            1 + position.get(key(b).as_str()).copied()
                .unwrap_or(max_order + b.number.max(0) as usize)
        };
        (group, g, within)
    });
}

/// The buffer of a connection (ids starting with `pfx`) closest to where a closed
/// one was in the list.
/// Each IRC server's nick and lag, read from the buffers' local variables and
/// applied to the connection in one go.
#[derive(Default)]
struct BufferStatus {
    /// Our nick per server.
    own_nicks: Vec<(String, String)>,
    /// Each server's lag, from its server buffer.
    lags: Vec<(String, crate::relay::backend::Lag)>,
}

fn nearest_left(buffers: &[Buffer], pfx: &str, pos: usize) -> Option<String> {
    buffers.iter().enumerate()
        .filter(|(_, b)| b.id.starts_with(pfx))
        .min_by_key(|(i, _)| i.abs_diff(pos))
        .map(|(_, b)| b.id.clone())
}

/// Most lines held for one buffer that the list has not shown yet.
const PENDING_LINES_PER_BUFFER: usize = 200;

/// How a new line counts for its buffer, from WeeChat's notify level (-1 none, 0 low,
/// 1 message, 2 private, 3 highlight). Returns the activity and whether it notifies,
/// or None when the buffer only wants mentions and this is not one.
fn weechat_line_activity(notify_level: i64, is_highlight: bool, level: NotifyLevel) -> Option<(BufferActivity, bool)> {
    let private_or_more = notify_level >= 2;
    if level == NotifyLevel::Mentions && !is_highlight && !private_or_more {
        return None;
    }
    let notifies = is_highlight || private_or_more
        || (level == NotifyLevel::All && notify_level >= 1);
    let activity = if notifies {
        BufferActivity::Highlight
    } else if notify_level == 1 {
        BufferActivity::Message
    } else {
        BufferActivity::Metadata
    };
    Some((activity, notifies))
}

/// What a hotlist entry's priority says about a buffer, or None to leave it alone.
/// The caller keeps the higher of this and what the buffer already shows.
fn hotlist_activity(priority: i64, level: NotifyLevel) -> Option<BufferActivity> {
    if priority >= 2 {
        return Some(BufferActivity::Highlight);
    }
    if level == NotifyLevel::Mentions {
        return None;
    }
    if level == NotifyLevel::All && priority >= 1 {
        return Some(BufferActivity::Highlight);
    }
    Some(if priority == 1 { BufferActivity::Message } else { BufferActivity::Metadata })
}

/// What a typing event from the relay says, once parsed.
#[derive(Debug, PartialEq)]
enum TypingChange {
    Nick { buffer_id: String, nick: String, state: crate::relay::backend::TypingState },
    Reset { buffer_id: String },
}

/// Reads `typing_nick_changed` (body with "nick" and "state") and
/// `typing_buffer_reset` (no body). Anything else, or a malformed one, is None.
fn parse_typing_event(resp: &WeeChatResponse) -> Option<TypingChange> {
    let buffer_id = resp.buffer_id?.to_string();
    match resp.event_name.as_deref()? {
        "typing_nick_changed" => {
            let body = resp.body.as_ref()?;
            let nick = body.get("nick")?.as_str()?.to_string();
            let state = crate::relay::backend::TypingState::parse(body.get("state")?.as_str()?)?;
            Some(TypingChange::Nick { buffer_id, nick, state })
        }
        "typing_buffer_reset" => Some(TypingChange::Reset { buffer_id }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_activity_follows_weechat_notify_levels() {
        use NotifyLevel::*;
        assert_eq!(weechat_line_activity(1, false, Default), Some((BufferActivity::Message, false)));
        assert_eq!(weechat_line_activity(2, false, Default), Some((BufferActivity::Highlight, true)));
        assert_eq!(weechat_line_activity(3, true, Default), Some((BufferActivity::Highlight, true)));
        assert_eq!(weechat_line_activity(0, false, Default), Some((BufferActivity::Metadata, false)));
        assert_eq!(weechat_line_activity(1, true, Default), Some((BufferActivity::Highlight, true)));
    }

    #[test]
    fn line_activity_mentions_drops_plain_messages() {
        use NotifyLevel::*;
        assert_eq!(weechat_line_activity(1, false, Mentions), None);
        assert_eq!(weechat_line_activity(0, false, Mentions), None);
        assert_eq!(weechat_line_activity(2, false, Mentions), Some((BufferActivity::Highlight, true)));
        assert_eq!(weechat_line_activity(1, true, Mentions), Some((BufferActivity::Highlight, true)));
    }

    #[test]
    fn line_activity_all_raises_messages() {
        use NotifyLevel::*;
        assert_eq!(weechat_line_activity(1, false, All), Some((BufferActivity::Highlight, true)));
        assert_eq!(weechat_line_activity(0, false, All), Some((BufferActivity::Metadata, false)));
    }

    #[test]
    fn hotlist_priority_maps_with_the_notify_level() {
        use NotifyLevel::*;
        assert_eq!(hotlist_activity(3, Default), Some(BufferActivity::Highlight));
        assert_eq!(hotlist_activity(2, Default), Some(BufferActivity::Highlight));
        assert_eq!(hotlist_activity(1, Default), Some(BufferActivity::Message));
        assert_eq!(hotlist_activity(0, Default), Some(BufferActivity::Metadata));
        assert_eq!(hotlist_activity(1, All), Some(BufferActivity::Highlight));
        assert_eq!(hotlist_activity(0, All), Some(BufferActivity::Metadata));
        assert_eq!(hotlist_activity(1, Mentions), None);
        assert_eq!(hotlist_activity(0, Mentions), None);
        assert_eq!(hotlist_activity(2, Mentions), Some(BufferActivity::Highlight));
    }

    #[test]
    fn hotlist_merge_never_lowers_activity() {
        let mapped = hotlist_activity(1, NotifyLevel::Default).unwrap();
        assert_eq!(BufferActivity::Highlight.max(mapped), BufferActivity::Highlight);
        assert_eq!(BufferActivity::None.max(mapped), BufferActivity::Message);
    }

    fn typing_resp(event: &str, buffer_id: Option<i64>, body: Option<Value>) -> WeeChatResponse {
        WeeChatResponse {
            request_id: None,
            event_name: Some(event.into()),
            code: None,
            message: None,
            body_type: None,
            buffer_id,
            body,
        }
    }

    #[test]
    fn typing_nick_changed_names_the_nick_and_state() {
        use crate::relay::backend::TypingState;
        let body = serde_json::json!({ "nick": "alice", "state": "active" });
        let resp = typing_resp("typing_nick_changed", Some(7), Some(body));
        assert_eq!(
            parse_typing_event(&resp),
            Some(TypingChange::Nick { buffer_id: "7".into(), nick: "alice".into(), state: TypingState::Active })
        );
        let body = serde_json::json!({ "nick": "alice", "state": "paused" });
        let resp = typing_resp("typing_nick_changed", Some(7), Some(body));
        assert!(matches!(parse_typing_event(&resp), Some(TypingChange::Nick { state: TypingState::Paused, .. })));
    }

    #[test]
    fn typing_buffer_reset_clears_the_buffer() {
        let resp = typing_resp("typing_buffer_reset", Some(7), None);
        assert_eq!(parse_typing_event(&resp), Some(TypingChange::Reset { buffer_id: "7".into() }));
    }

    #[test]
    fn malformed_or_old_typing_events_are_ignored() {
        let body = serde_json::json!({ "nick": "alice", "state": "active" });
        assert_eq!(parse_typing_event(&typing_resp("typing_nick_changed", None, Some(body.clone()))), None);
        assert_eq!(parse_typing_event(&typing_resp("typing_nick_changed", Some(7), None)), None);
        let bad = serde_json::json!({ "nick": "alice", "state": "dancing" });
        assert_eq!(parse_typing_event(&typing_resp("typing_nick_changed", Some(7), Some(bad))), None);
        // WeeChat's internal signal names are not what the relay sends.
        assert_eq!(parse_typing_event(&typing_resp("typing_set_nick", Some(7), Some(body))), None);
    }

    fn meta(full_name: &str, plugin: &str, local_vars: Value) -> (String, String) {
        let obj = serde_json::json!({ "local_variables": local_vars });
        let (mut topic, mut modes, mut kind, mut server) = Default::default();
        WeeChatApp::extract_metadata(obj.as_object().unwrap(), &mut topic, &mut modes, &mut kind, &mut server, full_name, plugin);
        (kind, server)
    }

    #[test]
    fn plugin_buffers_without_server_join_core_group() {
        assert_eq!(meta("fset.fset", "fset", serde_json::json!({})), ("plugin".into(), "!00_core".into()));
        assert_eq!(meta("perl.highmon", "perl", serde_json::json!({ "type": "free" })), ("plugin".into(), "!00_core".into()));
    }

    #[test]
    fn plugin_name_is_read_from_local_variables() {
        // API v2 shape: no top-level "plugin", it lives in local_variables.
        assert_eq!(meta("fset.fset", "", serde_json::json!({ "plugin": "fset", "name": "fset" })), ("plugin".into(), "!00_core".into()));
        assert_eq!(meta("perl.highmon", "", serde_json::json!({ "plugin": "perl", "type": "free" })), ("plugin".into(), "!00_core".into()));
        assert_eq!(meta("irc.libera.#rust", "", serde_json::json!({ "plugin": "irc", "type": "channel", "server": "libera" })), ("channel".into(), "libera".into()));
    }

    #[test]
    fn buffers_with_no_plugin_or_network_join_core_group() {
        assert_eq!(meta("highmon", "", serde_json::json!({})), ("plugin".into(), "!00_core".into()));
    }

    #[test]
    fn core_and_irc_buffers_keep_their_groups() {
        assert_eq!(meta("core.weechat", "core", serde_json::json!({})), ("core".into(), "!00_core".into()));
        assert_eq!(meta("irc.server.libera", "irc", serde_json::json!({ "type": "server", "server": "libera" })), ("server".into(), "libera".into()));
        assert_eq!(meta("irc.libera.#rust", "irc", serde_json::json!({ "type": "channel", "server": "libera" })), ("channel".into(), "libera".into()));
    }

    #[test]
    fn plugin_networks_keep_their_own_group() {
        assert_eq!(meta("matrix.server.home", "matrix", serde_json::json!({ "type": "server", "server": "home" })), ("server".into(), "home".into()));
        assert_eq!(meta("matrix.home.room", "matrix", serde_json::json!({ "type": "channel", "server": "home" })), ("channel".into(), "home".into()));
    }

    #[test]
    fn non_core_buffers_reporting_plugin_core_are_children() {
        // highmon can report plugin "core" and a server var without a type.
        assert_eq!(meta("core.highmon", "", serde_json::json!({ "plugin": "core", "name": "highmon" })), ("plugin".into(), "!00_core".into()));
        assert_eq!(meta("perl.highmon", "perl", serde_json::json!({ "server": "highmon" })), ("plugin".into(), "!00_core".into()));
        assert_eq!(meta("core.weechat", "", serde_json::json!({ "plugin": "core", "name": "weechat" })), ("core".into(), "!00_core".into()));
    }

    #[test]
    fn core_group_is_always_first() {
        let order: Vec<String> = ["nixsec", "#a", "supernets", "core", "highmon"].iter().map(|s| s.to_string()).collect();
        let mut buffers = vec![
            buf("nixsec", "server", "nixsec", 2), buf("#a", "channel", "nixsec", 3),
            buf("supernets", "server", "supernets", 4), buf("core", "core", "!00_core", 1),
            buf("highmon", "plugin", "!00_core", 5),
        ];
        apply_buffer_order(&mut buffers, &order, |b| b.id.clone());
        let ids: Vec<&str> = buffers.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["core", "highmon", "nixsec", "#a", "supernets"]);
    }

    #[test]
    fn a_closed_buffer_is_replaced_by_its_neighbour_on_the_same_connection() {
        let list = [buf("a/1", "server", "x", 1), buf("a/2", "channel", "x", 2), buf("b/1", "server", "y", 3), buf("b/3", "channel", "y", 4)];
        // Position 2 held a closed buffer of "b": its neighbour in the list is next.
        assert_eq!(nearest_left(&list, "b/", 2).as_deref(), Some("b/1"));
        assert_eq!(nearest_left(&list, "b/", 9).as_deref(), Some("b/3"));
        assert_eq!(nearest_left(&list, "a/", 3).as_deref(), Some("a/2"));
        assert_eq!(nearest_left(&list, "c/", 0), None);
    }

    fn buf(id: &str, kind: &str, server: &str, number: i32) -> Buffer {
        Buffer {
            id: id.into(), number, name: id.into(), full_name: id.into(), plugin: String::new(),
            kind: kind.into(), server: server.into(), messages: Default::default(), nicks: Default::default(),
            activity: BufferActivity::None, unread_count: 0, last_read_id: None, last_markread_ts: None,
            topic: String::new(), modes: String::new(), hidden: false, muted: false, notify: Default::default(), has_nicklist: false,
            visit_start_marker_id: None,
        }
    }

    #[test]
    fn irc_buffers_take_their_saved_order_by_name() {
        // Saved by name: oftc before libera, and #go before #rust.
        let key = |b: &Buffer| crate::ui::app::local_buffer_key("irc", b);
        let mut buffers = vec![
            buf("irc/1", "server", "libera", 1), buf("irc/2", "channel", "libera", 2), buf("irc/3", "channel", "libera", 3),
            buf("irc/4", "server", "oftc", 4), buf("irc/5", "channel", "oftc", 5),
            buf("irc/6", "server", "newnet", 6), buf("irc/7", "server", "another", 7),
        ];
        for (b, name) in buffers.iter_mut().zip(["libera", "#rust", "#go", "oftc", "#debian", "newnet", "another"]) {
            b.name = name.into();
        }
        let order: Vec<String> = ["irc|oftc|oftc", "irc|oftc|#debian", "irc|libera|libera", "irc|libera|#go", "irc|libera|#rust"]
            .iter().map(|s| s.to_string()).collect();
        apply_buffer_order(&mut buffers, &order, key);
        let names: Vec<&str> = buffers.iter().map(|b| b.name.as_str()).collect();
        // Networks the order doesn't know stay in the order they came.
        assert_eq!(names, ["oftc", "#debian", "libera", "#go", "#rust", "newnet", "another"]);
    }

    #[test]
    fn saved_order_keeps_connections_with_the_same_network_apart() {
        let order: Vec<String> = ["b/libera", "b/#w", "a/libera", "a/#r"].iter().map(|s| s.to_string()).collect();
        let mut buffers = vec![
            buf("a/libera", "server", "libera", 1), buf("a/#r", "channel", "libera", 2),
            buf("b/libera", "server", "libera", 1), buf("b/#w", "channel", "libera", 2),
        ];
        apply_buffer_order(&mut buffers, &order, |b| b.id.clone());
        let ids: Vec<&str> = buffers.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["b/libera", "b/#w", "a/libera", "a/#r"]);
    }

    #[test]
    fn saved_order_keeps_children_under_their_header() {
        // Saved order from before the fix: fset/highmon were stranded between networks.
        let order: Vec<String> = ["core", "nixsec", "#a", "myam", "#b", "highmon", "fset", "supernets"]
            .iter().map(|s| s.to_string()).collect();
        let mut buffers = vec![
            buf("supernets", "server", "supernets", 9), buf("#b", "channel", "myam", 6),
            buf("fset", "plugin", "!00_core", 8), buf("nixsec", "server", "nixsec", 2),
            buf("highmon", "plugin", "!00_core", 7), buf("core", "core", "!00_core", 1),
            buf("myam", "server", "myam", 5), buf("#a", "channel", "nixsec", 3),
            buf("newnet", "server", "newnet", 10), buf("#new", "channel", "nixsec", 4),
        ];
        apply_buffer_order(&mut buffers, &order, |b| b.id.clone());
        let ids: Vec<&str> = buffers.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["core", "highmon", "fset", "nixsec", "#a", "#new", "myam", "#b", "supernets", "newnet"]);
    }
}
