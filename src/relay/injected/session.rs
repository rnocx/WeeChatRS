//! One session with Injected's public API: the event stream in, REST calls out.
//! `State` turns events and answers into what the UI shows, and queues the calls it
//! needs. `session` runs the stream and the lanes that make those calls.
use super::{
    api::{self, ApiError, Call, LaneKind, Method},
    Command, InjectedConfig,
};
use crate::relay::irc::connection::{ctcp, ctcp_query_text, ctcp_reply_text, expand_irc_command, irc_to_ansi, list_command, nick_color_ansi, topic_set_by};
use crate::relay::{
    presence,
    backend::{BackendEvent, ServerStatus, TypingState},
    models::{Buffer, BufferActivity, Line, ListedChannel, Nick, PresenceKind},
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;

type Tx = mpsc::UnboundedSender<BackendEvent>;
fn emit(tx: &Tx, ctx: &egui::Context, event: BackendEvent) {
    let _ = tx.send(event);
    ctx.request_repaint();
}
fn string<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
fn casefold(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            '[' => '{',
            ']' => '}',
            '\\' => '|',
            '^' => '~',
            c => c,
        })
        .collect()
}
fn buffer_id(server: &str, target: &str) -> String {
    json!([server, casefold(target)]).to_string()
}
fn split_buffer(id: &str) -> Option<(String, String)> {
    let pair: [String; 2] = serde_json::from_str(id).ok()?;
    Some((pair[0].clone(), pair[1].clone()))
}
fn timestamp(v: &Value) -> Option<DateTime<Utc>> {
    v.as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .or_else(|| {
            v.as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
        })
}
/// A join, part, quit, kick or nick change as the IRC backend shows it: a presence
/// line, which "show filtered lines" hides. `v` is a live event or a stored history
/// entry (which also has `type` and a ready-made `text`); `kind` is its type. Other
/// history entries that aren't messages (topic, mode, …) become a `--` notice.
/// None for messages.
fn event_line(v: &Value, kind: &str, channel: &str) -> Option<Line> {
    let ts = timestamp(&v["timestamp"]).unwrap_or_else(Utc::now);
    let nick = string(v, "nick");
    let channel = Some(string(v, "channel")).filter(|c| !c.is_empty()).unwrap_or(channel);
    // Stored entries have the reason only in their text: "bob has quit (reason)".
    let reason = [string(v, "reason"), string(v, "kickReason")]
        .into_iter()
        .find(|r| !r.is_empty())
        .map(str::to_owned)
        .or_else(|| string(v, "text").split_once('(').map(|(_, r)| r.trim_end().trim_end_matches(')').to_owned()))
        .unwrap_or_default();
    let reason = irc_to_ansi(&reason);
    let ((prefix, text), who, presence_kind) = match kind {
        "privmsg" | "action" | "notice" | "" => return None,
        "join" => {
            let (ident, host) = (string(v, "ident"), string(v, "hostname"));
            let from = if ident.is_empty() || host.is_empty() { String::new() } else { format!("{}@{}", ident, host) };
            (presence::join(nick, &from, channel), nick, PresenceKind::Join)
        }
        "part" => (presence::part(nick, channel, &reason), nick, PresenceKind::Part),
        "quit" => (presence::quit(nick, &reason), nick, PresenceKind::Quit),
        "kick" => {
            let kicked = Some(string(v, "kicked")).filter(|k| !k.is_empty()).unwrap_or(string(v, "kickedNick"));
            (presence::kick(kicked, channel, nick, &reason), kicked, PresenceKind::Kick)
        }
        "nick" => {
            let old = Some(string(v, "oldNick")).filter(|o| !o.is_empty()).unwrap_or(nick);
            (presence::nick_change(old, string(v, "newNick")), old, PresenceKind::Nick(string(v, "newNick").to_string()))
        }
        _ => {
            let text = string(v, "text");
            if text.is_empty() { return None; }
            let id = json!([kind, ts.timestamp_millis(), nick, text]).to_string();
            return Some(Line::new(id, ts, "--".into(), irc_to_ansi(text), true, false));
        }
    };
    // Live events carry no message ID; an ID from the event itself lets the same
    // event from history count as already shown.
    let id = json!([kind, ts.timestamp_millis(), casefold(who)]).to_string();
    Some(Line::new(id, ts, prefix, text, false, false).with_presence(presence_kind, who))
}
/// A channel's modes from a channel-info event (the server's 324 reply), as `+nt`.
/// Injected sends `"modes": "+pmtnl 71"`; only the letters are kept, never a key or
/// other argument. The channel-info of its creation time (329) has empty modes and
/// says nothing about them.
fn channel_info_modes(v: &Value) -> Option<String> {
    let raw = match (&v["raw_modes"], &v["modes"]) {
        (Value::String(raw), _) => raw.clone(),
        (_, Value::Array(list)) => list.iter().filter_map(|m| m["mode"].as_str().or(m.as_str())).collect(),
        (_, Value::String(raw)) => raw.split_whitespace().next()?.to_string(),
        _ => return None,
    };
    let mut letters: Vec<char> = raw.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    letters.sort_unstable();
    letters.dedup();
    Some(if letters.is_empty() { String::new() } else { format!("+{}", letters.into_iter().collect::<String>()) })
}

fn nick(v: &Value) -> Nick {
    Nick {
        name: string(v, "nick").into(),
        prefix: string(v, "prefix").into(),
        color_ansi: nick_color_ansi(string(v, "nick")),
        away: v["away"].as_bool().unwrap_or(false),
    }
}

/// Longest message text the API takes in one call, in UTF-8 bytes.
const TEXT_MAX: usize = 400;
/// Longest raw line the API takes.
const RAW_MAX: usize = 510;
/// Calls queued or running at once; more are refused.
const INFLIGHT_MAX: usize = 256;
/// How long after a mode change its channel is read again.
const MODE_SETTLE: Duration = Duration::from_secs(2);

fn is_channel(target: &str) -> bool {
    target.starts_with(['#', '&', '!', '+'])
}

/// `text` in pieces of at most `max` bytes, cut at a space when one is near the end
/// of a piece, and never inside a character.
fn pieces(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(space) = rest[..cut].rfind(' ').filter(|&i| i > cut / 2) {
            cut = space + 1;
        }
        out.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    if !rest.is_empty() || out.is_empty() {
        out.push(rest);
    }
    out
}

/// What a call was for, handed back with its answer.
#[derive(Debug)]
pub(super) enum Request {
    /// A network's channels with their topics and modes. `initial` closes the
    /// buffers of channels no longer in the list.
    Channels { server: String, initial: bool },
    ReadState { server: String },
    History { id: String, older: bool },
    Members { id: String },
    /// A message we sent and already show.
    Echo,
    Read { id: String },
    /// Join, part, raw and the like: their outcome comes as events.
    Action,
    /// `GET /me`, timed for the lag display.
    Ping { sent: std::time::Instant },
}

/// Words for a refused call. Injected's own message isn't shown: it could quote the
/// line that was sent, and that could hold a password.
fn failure_text(request: &Request, error: &ApiError) -> &'static str {
    match (request, error.code()) {
        (_, "not_connected") => "That network isn't connected to IRC. Use /connect in its server buffer.",
        (_, "insufficient_scope") => "The Injected API token lacks the scope for that. /connect, /reconnect and /disconnect need the manage scope.",
        (_, "plan_limit") => "Your Injected plan doesn't allow that.",
        (_, "rate_limited") => "Injected's rate limit was reached. Wait a minute and try again.",
        (_, "already_connected") => "That network is already connected.",
        (_, "bouncer_enabled") => "Injected refused that because the network has its bouncer turned on.",
        (_, "worker_error") => "Injected couldn't reach its IRC worker. Try again shortly.",
        (_, "not_found") => "Injected doesn't know that network or conversation.",
        (Request::Echo, _) => "Injected rejected a message you sent, so it was not delivered. Its line stays in the buffer.",
        (Request::History { .. }, _) => "Injected could not load the history of that buffer.",
        (_, _) if matches!(error, ApiError::Network) => "Could not reach Injected.",
        _ => "Injected rejected the request.",
    }
}

pub(super) struct State {
    tx: Tx,
    ctx: egui::Context,
    servers: HashMap<String, Value>,
    nicks: HashMap<String, String>,
    buffers: HashMap<String, (String, String)>,
    members: HashMap<String, Vec<Nick>>,
    /// Channel buffers whose topic we asked for with a bare /topic; the replies come
    /// as raw events and are printed there.
    topic_queries: HashSet<String>,
    /// Servers whose channel list we asked for, with what has come in so far.
    listing: HashMap<String, Vec<ListedChannel>>,
    /// Each server's ISUPPORT ELIST, when its raw 005 came through.
    elist: HashMap<String, String>,
    seen: HashSet<(String, String)>,
    seen_order: VecDeque<(String, String)>,
    local_echoes: VecDeque<(String, String, String, i64)>,
    latest: HashMap<String, i64>,
    read_lines: HashMap<String, VecDeque<(i64, bool)>>,
    /// The read state last sent per buffer, so a sync that changes nothing sends nothing.
    read_state: HashMap<String, (BufferActivity, u32, i64)>,
    /// Each buffer's read marker in ms, as Injected keeps it.
    lastseen: HashMap<String, i64>,
    history_inflight: HashSet<String>,
    /// Buffers whose latest history has been asked for. Live events keep them
    /// current, so switching to one doesn't fetch it again.
    history_loaded: HashSet<String>,
    /// Where older history starts, per buffer: Injected's cursor, or None when
    /// there is nothing older.
    cursors: HashMap<String, Option<String>>,
    /// Member lists and channel lists already asked for, so a burst of mode
    /// changes asks once.
    refreshing: HashSet<String>,
    /// Channels whose modes changed, and since when. Read again a little later, so a
    /// burst of changes costs one refresh.
    mode_changed: HashMap<String, tokio::time::Instant>,
    pub(super) out: VecDeque<Call<Request>>,
    inflight: usize,
    sequence: u64,
}
impl State {
    pub(super) fn new(tx: Tx, ctx: egui::Context, networks: Vec<Value>) -> Self {
        let mut state = Self {
            tx,
            ctx,
            servers: HashMap::new(),
            nicks: HashMap::new(),
            buffers: HashMap::new(),
            members: HashMap::new(),
            topic_queries: HashSet::new(),
            listing: HashMap::new(),
            elist: HashMap::new(),
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            local_echoes: VecDeque::new(),
            latest: HashMap::new(),
            read_lines: HashMap::new(),
            read_state: HashMap::new(),
            lastseen: HashMap::new(),
            history_inflight: HashSet::new(),
            history_loaded: HashSet::new(),
            cursors: HashMap::new(),
            refreshing: HashSet::new(),
            mode_changed: HashMap::new(),
            out: VecDeque::new(),
            inflight: 0,
            sequence: 0,
        };
        for v in networks {
            if let Some(id) = v["id"].as_str().filter(|s| !s.is_empty()) {
                let nick = Some(string(&v["state"], "nickname")).filter(|n| !n.is_empty()).unwrap_or(string(&v, "nickname"));
                state.nicks.insert(id.into(), nick.into());
                state.servers.insert(id.into(), v);
            }
        }
        state
    }
    fn emit(&self, e: BackendEvent) {
        // RUST_LOG=weechat_rs::relay::injected=debug shows what reaches the UI, and when.
        if log::log_enabled!(log::Level::Debug) {
            let text = format!("{:?}", e);
            log::debug!("event: {}", text.chars().take(200).collect::<String>());
        }
        emit(&self.tx, &self.ctx, e);
    }
    /// Queue a call. False when too many are waiting already.
    #[allow(clippy::too_many_arguments)]
    fn call(&mut self, lane: LaneKind, method: Method, path: &[&str], query: Vec<(&'static str, String)>, body: Option<Value>, urgent: bool, tag: Request) -> bool {
        if self.inflight >= INFLIGHT_MAX {
            // Background loading that doesn't fit is left for when the buffer is opened.
            if urgent {
                self.emit(BackendEvent::Error("Injected has too many pending requests; try again shortly.".into()));
            }
            return false;
        }
        self.inflight += 1;
        self.out.push_back(Call {
            lane,
            method,
            path: path.iter().map(|s| s.to_string()).collect(),
            query,
            body,
            urgent,
            tag,
        });
        true
    }
    fn get(&mut self, path: &[&str], query: Vec<(&'static str, String)>, urgent: bool, tag: Request) -> bool {
        self.call(LaneKind::Read, Method::Get, path, query, None, urgent, tag)
    }
    /// `POST /networks/{server}/{action}`, which goes to IRC.
    fn post(&mut self, server: &str, action: &str, body: Option<Value>, tag: Request) -> bool {
        self.call(LaneKind::Irc, Method::Post, &["networks", server, action], vec![], body, true, tag)
    }
    fn raw(&mut self, server: &str, line: String) {
        if line.len() > RAW_MAX {
            self.emit(BackendEvent::Error("That command is too long for one IRC line.".into()));
            return;
        }
        self.post(server, "raw", Some(json!({"line":line})), Request::Action);
    }
    /// A line of our own in the network's server buffer.
    fn status_line(&mut self, server: &str, text: String) {
        let id = self.open(server, "@status");
        self.sequence += 1;
        let line = Line::new(format!("info-{}", self.sequence), Utc::now(), "--".into(), text, true, false);
        self.emit(BackendEvent::LineAdded { buffer_id: id, line });
    }

    fn open(&mut self, server: &str, target: &str) -> String {
        let id = buffer_id(server, target);
        if self.buffers.contains_key(&id) {
            return id;
        }
        let kind = if target == "@status" {
            "server"
        } else if is_channel(target) {
            "channel"
        } else {
            "private"
        };
        let label = self
            .servers
            .get(server)
            .map(|v| string(v, "name"))
            .filter(|s| !s.is_empty())
            .unwrap_or(server);
        let name = if target == "@status" { label } else { target };
        let b = Buffer {
            id: id.clone(),
            number: self.buffers.len() as i32 + 1,
            name: name.into(),
            full_name: format!("injected.{}.{}", server, target),
            plugin: "irc".into(),
            kind: kind.into(),
            server: label.into(),
            messages: Arc::new(VecDeque::new()),
            nicks: Arc::new(Vec::new()),
            activity: BufferActivity::None,
            unread_count: 0,
            last_read_id: None,
            last_markread_ts: self.lastseen.get(&id).copied().and_then(DateTime::from_timestamp_millis),
            topic: String::new(),
            modes: String::new(),
            hidden: false,
            muted: false,
            notify: Default::default(),
            has_nicklist: kind == "channel",
            visit_start_marker_id: None,
        };
        self.buffers
            .insert(id.clone(), (server.into(), target.into()));
        self.emit(BackendEvent::BufferOpened(b));
        id
    }
    /// The stream is open: show the networks and load what the stream won't send
    /// again. Events aren't replayed, and channels-sync only comes when a network
    /// connects, so channels already joined are read over REST.
    pub(super) fn ready(&mut self) {
        self.emit(BackendEvent::Connected);
        let mut servers: Vec<_> = self.servers.iter().map(|(id, v)| (id.clone(), string(&v["state"], "status").to_owned())).collect();
        servers.sort();
        for (server, status) in servers {
            self.open(&server, "@status");
            self.report_nick(&server);
            match status.as_str() {
                "connected" => {
                    self.get(&["networks", &server, "read-state"], vec![], false, Request::ReadState { server: server.clone() });
                    self.get(&["networks", &server, "channels"], vec![], false, Request::Channels { server: server.clone(), initial: true });
                }
                "disconnected" => self.status_line(&server, "Network disconnected. Use /connect here to connect it.".into()),
                "" => {}
                status => self.status_line(&server, format!("Network {status}")),
            }
        }
        self.emit(BackendEvent::ConnLog("Connected to Injected's API. Your saved networks are loaded; use /connect in a network's server buffer if it is offline.".into()));
    }
    /// Every second: refresh the channels whose modes settled.
    pub(super) fn tick(&mut self, now: tokio::time::Instant) {
        let due: Vec<String> = self.mode_changed.iter().filter(|(_, since)| now - **since >= MODE_SETTLE).map(|(id, _)| id.clone()).collect();
        for id in due {
            self.mode_changed.remove(&id);
            if let Some((server, _)) = self.buffers.get(&id).cloned() {
                self.members(&id, false);
                self.refresh_channels(&server);
            }
        }
    }
    pub(super) fn ping(&mut self) {
        let sent = std::time::Instant::now();
        if self.get(&["me"], vec![], true, Request::Ping { sent }) {
            self.emit(BackendEvent::Lag { buffer_id: None, lag: crate::relay::backend::Lag::Waiting(sent) });
        }
    }
    /// The newest history of `id`, or with `older` what comes before what's shown.
    fn history(&mut self, id: &str, count: usize, older: bool, urgent: bool) {
        // The UI calls fetch_lines right after fetch_lines_before. Coalesce that pair
        // rather than asking for overlapping history.
        if self.history_inflight.contains(id) {
            return;
        }
        let Some((server, target)) = self.buffers.get(id).cloned().or_else(|| split_buffer(id))
        else {
            return;
        };
        let mut query = vec![("target", target), ("limit", count.clamp(1, 500).to_string())];
        match self.cursors.get(id).filter(|_| older) {
            // Nothing older: end the loading at once.
            Some(None) => {
                self.emit(BackendEvent::LinesLoaded { buffer_id: id.into(), lines: vec![], is_prepend: true });
                return;
            }
            Some(Some(cursor)) => query.push(("before", cursor.clone())),
            None => {}
        }
        if self.get(&["networks", &server, "messages"], query, urgent, Request::History { id: id.into(), older }) {
            if !older {
                self.history_loaded.insert(id.into());
            }
            self.history_inflight.insert(id.into());
        }
    }
    /// A channel's member list, once at a time.
    fn members(&mut self, id: &str, urgent: bool) {
        let Some((server, target)) = self.buffers.get(id).cloned() else { return };
        if !is_channel(&target) || !self.refreshing.insert(format!("members {id}")) {
            return;
        }
        if !self.get(&["networks", &server, "members"], vec![("channel", target)], urgent, Request::Members { id: id.into() }) {
            self.refreshing.remove(&format!("members {id}"));
        }
    }
    /// A network's channels again, for their modes.
    fn refresh_channels(&mut self, server: &str) {
        if !self.refreshing.insert(format!("channels {server}")) {
            return;
        }
        if !self.get(&["networks", server, "channels"], vec![], false, Request::Channels { server: server.into(), initial: false }) {
            self.refreshing.remove(&format!("channels {server}"));
        }
    }
    fn line(&mut self, id: &str, v: &Value, history: bool) -> Line {
        if history {
            let channel = self.buffers.get(id).map(|b| b.1.clone()).unwrap_or_default();
            if let Some(line) = event_line(v, string(v, "type"), &channel) {
                return line;
            }
        }
        self.sequence += 1;
        let ts = timestamp(&v["timestamp"]).unwrap_or_else(Utc::now);
        let who = string(v, "nick");
        let text = if history {
            string(v, "text")
        } else {
            string(v, "message")
        };
        let action = v["isAction"].as_bool() == Some(true) || string(v, "type") == "action";
        let text = if action {
            format!(
                "{}{}\x1B[0m {}",
                nick_color_ansi(who),
                who,
                irc_to_ansi(text)
            )
        } else {
            irc_to_ansi(text)
        };
        let prefix = if action {
            "*".to_owned()
        } else {
            format!("{}{}\x1B[0m", nick_color_ansi(who), who)
        };
        let server = self.buffers.get(id).map(|p| p.0.as_str()).unwrap_or("");
        let own = self.nicks.get(server).map(String::as_str).unwrap_or("");
        let highlight = !own.is_empty()
            && casefold(who) != casefold(own)
            && text
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric() && !"_-[]{}\\`^|".contains(c))
                .any(|s| casefold(s) == casefold(own));
        // Live messages carry no ID and history has numeric ones, so the same message
        // is known by its time, sender and text, live or from history.
        let ident = json!([ts.timestamp_millis(), casefold(who), text]).to_string();
        Line::new(ident, ts, prefix, text, true, highlight)
    }
    /// The line for a live join, part, quit, kick or nick change in buffer `id`.
    fn presence(&mut self, id: &str, kind: &str, v: &Value) {
        let channel = self.buffers.get(id).map(|b| b.1.clone()).unwrap_or_default();
        if let Some(line) = event_line(v, kind, &channel) {
            if self.remember(id, &line) {
                self.emit(BackendEvent::LineAdded { buffer_id: id.into(), line });
            }
        }
    }
    fn is_member(&self, id: &str, who: &str) -> bool {
        self.members.get(id).is_some_and(|m| m.iter().any(|n| casefold(&n.name) == casefold(who)))
    }
    fn remember(&mut self, id: &str, line: &Line) -> bool {
        self.record(id, line, true)
    }
    /// Remember a line, and say whether it's new. With `echoes`, a line that one we
    /// sent already shows isn't; our own sends pass false, so sending the same
    /// text twice shows it twice.
    fn record(&mut self, id: &str, line: &Line, echoes: bool) -> bool {
        let key = (id.into(), line.id.clone());
        if !self.seen.insert(key.clone()) {
            return false;
        }
        self.seen_order.push_back(key);
        while self.seen_order.len() > 20_000 {
            if let Some(key) = self.seen_order.pop_front() {
                self.seen.remove(&key);
            }
        }
        let ts = line.timestamp.timestamp_millis();
        self.latest
            .entry(id.into())
            .and_modify(|v| *v = (*v).max(ts))
            .or_insert(ts);
        if let Some(i) = self.local_echoes.iter().position(|(b, n, t, when)| {
            echoes && b == id && n == &line.prefix && t == &line.message && ts.abs_diff(*when) <= 5000
        }) {
            self.local_echoes.remove(i);
            return false;
        }
        let records = self.read_lines.entry(id.into()).or_default();
        records.push_back((ts, line.notify));
        while records.len() > 2000 {
            records.pop_front();
        }
        true
    }
    /// The answer to a call this state queued.
    pub(super) fn reply(&mut self, request: Request, result: Result<Value, ApiError>) {
        self.inflight = self.inflight.saturating_sub(1);
        match &request {
            Request::Members { id } => { self.refreshing.remove(&format!("members {id}")); }
            Request::Channels { server, initial: false } => { self.refreshing.remove(&format!("channels {server}")); }
            _ => {}
        }
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                match request {
                    // Lag isn't measured this time; the next ping tries again.
                    Request::Ping { .. } => return,
                    Request::History { id, older } => {
                        self.history_inflight.remove(&id);
                        self.history_loaded.remove(&id);
                        self.emit(BackendEvent::LinesLoaded { buffer_id: id, lines: vec![], is_prepend: true });
                        self.emit(BackendEvent::Error(failure_text(&Request::History { id: String::new(), older }, &error).into()));
                    }
                    request => self.emit(BackendEvent::Error(failure_text(&request, &error).into())),
                }
                return;
            }
        };
        match request {
            Request::History { id, older } => {
                self.history_inflight.remove(&id);
                // The newest page again (after a reconnect) keeps where paging back got to.
                if older || !self.cursors.contains_key(&id) {
                    self.cursors.insert(id.clone(), value["nextBefore"].as_str().map(str::to_owned));
                }
                let mut lines = Vec::new();
                if let Some(messages) = value["messages"].as_array() {
                    for message in messages {
                        let line = self.line(&id, message, true);
                        if self.remember(&id, &line) {
                            lines.push(line);
                        }
                    }
                }
                lines.sort_by_key(|l| l.timestamp);
                self.emit(BackendEvent::LinesLoaded {
                    buffer_id: id,
                    lines,
                    is_prepend: true,
                });
            }
            Request::Channels { server, initial } => {
                let Some(channels) = value["channels"].as_array() else { return };
                let mut current = HashSet::new();
                for channel in channels {
                    let name = string(channel, "name");
                    if name.is_empty() {
                        continue;
                    }
                    let id = self.open(&server, name);
                    current.insert(id.clone());
                    if let Some(topic) = channel["topic"].as_str() {
                        self.emit(BackendEvent::TopicChanged { buffer_id: id.clone(), topic: irc_to_ansi(topic) });
                    }
                    if let Some(modes) = channel_info_modes(channel) {
                        self.emit(BackendEvent::ModesChanged { buffer_id: id.clone(), modes });
                    }
                    if initial {
                        if !self.history_loaded.contains(&id) {
                            self.history(&id, 100, false, false);
                        }
                        if self.members.get(&id).is_none_or(|m| m.is_empty()) {
                            self.members(&id, false);
                        }
                    }
                }
                if initial {
                    let stale: Vec<_> = self.buffers.iter().filter(|(id, (s, t))| s == &server && is_channel(t) && !current.contains(*id)).map(|(id, _)| id.clone()).collect();
                    for id in stale {
                        self.close(&id);
                    }
                }
            }
            Request::Members { id } => {
                if self.buffers.contains_key(&id) {
                    if let Some(members) = value["members"].as_array() {
                        self.users(&id, members);
                    }
                }
            }
            Request::ReadState { server } => {
                if let Some(entries) = value["readState"].as_array() {
                    for entry in entries {
                        self.mark_seen(&server, string(entry, "target"), &entry["lastReadTimestamp"]);
                    }
                }
                self.refresh_activity();
            }
            Request::Read { id } => {
                if let Some((server, target)) = self.buffers.get(&id).cloned() {
                    self.mark_seen(&server, &target, &value["lastReadTimestamp"]);
                    self.refresh_activity();
                }
            }
            Request::Ping { sent } => {
                self.emit(BackendEvent::Lag { buffer_id: None, lag: crate::relay::backend::Lag::Measured(sent.elapsed()) });
            }
            // Shown when sent, and the server's copy of it was dropped as a duplicate.
            Request::Echo | Request::Action => {}
        }
    }
    /// A read marker from Injected. Markers only move forward.
    fn mark_seen(&mut self, server: &str, target: &str, ts: &Value) {
        let Some(ts) = ts.as_i64() else { return };
        if target.is_empty() {
            return;
        }
        let id = buffer_id(server, target);
        let old = self.lastseen.get(&id).copied().unwrap_or(0);
        self.lastseen.insert(id, ts.max(old));
    }
    /// Each buffer's unread count and activity against its read marker, sent to the
    /// UI where it changed.
    fn refresh_activity(&mut self) {
        let mut changes = Vec::new();
        for id in self.buffers.keys() {
            let Some(ts) = self.lastseen.get(id).copied() else { continue };
            let (unread, highlight) = self
                .read_lines
                .get(id)
                .map(|lines| {
                    lines
                        .iter()
                        .filter(|(when, _)| *when > ts)
                        .fold((0u32, false), |(count, hl), (_, is_hl)| (count + 1, hl || *is_hl))
                })
                .unwrap_or((0, false));
            let activity = if highlight {
                BufferActivity::Highlight
            } else if unread > 0 {
                BufferActivity::Message
            } else {
                BufferActivity::None
            };
            let state = (activity, unread, ts);
            if self.read_state.get(id) != Some(&state) {
                changes.push((id.clone(), state));
            }
        }
        for (id, state) in changes {
            self.read_state.insert(id.clone(), state);
            self.emit(BackendEvent::ActivityChanged {
                buffer_id: id,
                activity: state.0,
                unread_count: state.1,
                markread_ts: DateTime::from_timestamp_millis(state.2),
            });
        }
    }
    /// Our nick on `server`, for the menus.
    fn report_nick(&self, server: &str) {
        let nick = self.nicks.get(server).cloned().unwrap_or_default();
        let oper = self.servers.get(server).and_then(|v| v["state"]["isOper"].as_bool()).unwrap_or(false);
        self.emit(BackendEvent::ServerStatus { buffer_id: buffer_id(server, "@status"), status: ServerStatus { nick, oper, ..Default::default() } });
    }
    fn send_chat(&mut self, server: &str, target: &str, text: &str, action: bool) {
        let id = self.open(server, target);
        let who = self.nicks.get(server).cloned().unwrap_or_default();
        // The API takes up to 400 bytes a message; longer text goes as several.
        let now = Utc::now().timestamp_millis();
        for (n, piece) in pieces(text, TEXT_MAX).into_iter().enumerate() {
            if piece.is_empty() {
                continue;
            }
            // A millisecond apart, so two equal pieces aren't taken for one line.
            let line = self.line(&id, &json!({"nick":who,"message":piece,"isAction":action,"timestamp":now + n as i64}), false);
            // Show it now. The server's copy of it is dropped when it arrives, whether
            // that is before or after the answer to the call.
            if self.record(&id, &line, false) {
                let now = line.timestamp.timestamp_millis();
                self.local_echoes.retain(|(_, _, _, when)| now.abs_diff(*when) < 120_000);
                self.local_echoes.push_back((id.clone(), line.prefix.clone(), line.message.clone(), now));
                while self.local_echoes.len() > 256 {
                    self.local_echoes.pop_front();
                }
                self.emit(BackendEvent::LineAdded { buffer_id: id.clone(), line });
            }
            let kind = if action { "action" } else { "message" };
            self.post(server, "messages", Some(json!({"target":target,"text":piece,"type":kind})), Request::Echo);
        }
    }
    fn send(&mut self, id: &str, text: &str) {
        let Some((server, target)) = self.buffers.get(id).cloned() else {
            return;
        };
        if text.contains(['\r', '\n', '\0']) {
            self.emit(BackendEvent::Error("Send one IRC line at a time.".into()));
            return;
        }
        if !text.starts_with('/') || text.starts_with("//") {
            if target == "@status" {
                self.emit(BackendEvent::Error(
                    "Select a channel or private conversation to send a message.".into(),
                ));
                return;
            }
            self.send_chat(&server, &target, text.strip_prefix('/').filter(|_| text.starts_with("//")).unwrap_or(text), false);
            return;
        }
        let (command, args) = text[1..].split_once(' ').unwrap_or((&text[1..], ""));
        let args = args.trim();
        let (first, rest) = args.split_once(' ').unwrap_or((args, ""));
        match command.to_ascii_lowercase().as_str() {
            "me" | "action" if !args.is_empty() && target != "@status" => self.send_chat(&server, &target, args, true),
            "msg" | "privmsg" if !first.is_empty() && !rest.is_empty() => self.send_chat(&server, first, rest, false),
            "query" if !first.is_empty() => { self.open(&server, first); if !rest.is_empty() { self.send_chat(&server, first, rest, false); } },
            "join" | "j" if !first.is_empty() => {
                let mut body = json!({"channel":first});
                if !rest.is_empty() { body["key"] = json!(rest); }
                self.post(&server, "join", Some(body), Request::Action);
            }
            "part" | "leave" => {
                let (channel, reason) = if is_channel(first) { (first, rest) } else { (target.as_str(), args) };
                if channel != "@status" {
                    let mut body = json!({"channel":channel});
                    if !reason.is_empty() { body["reason"] = json!(reason); }
                    self.post(&server, "part", Some(body), Request::Action);
                }
            }
            "close" if !is_channel(&target) && target != "@status" => { self.buffers.remove(id); self.emit(BackendEvent::BufferClosed { buffer_id: id.into() }); }
            "buffer" if args == "hide" || args == "unhide" => {
                self.emit(BackendEvent::BufferHidden { buffer_id: id.into(), hidden: args == "hide" });
            }
            "close" if is_channel(&target) => { self.post(&server, "part", Some(json!({"channel":target})), Request::Action); }
            "connect" => { self.post(&server, "connect", None, Request::Action); }
            "reconnect" => { self.post(&server, "reconnect", None, Request::Action); }
            "disconnect" | "quit" => { self.post(&server, "disconnect", None, Request::Action); }
            "nick" if !args.is_empty() => { self.post(&server, "nick", Some(json!({"nick":first})), Request::Action); }
            "topic" if !args.is_empty() && target != "@status" => { self.post(&server, "topic", Some(json!({"channel":target,"topic":args})), Request::Action); }
            "topic" if is_channel(&target) => {
                self.topic_queries.insert(id.to_string());
                self.raw(&server, format!("TOPIC {target}"));
            }
            "whois" if !first.is_empty() => self.raw(&server, format!("WHOIS {first}")),
            "away" => { self.post(&server, "away", Some(json!({"message":args})), Request::Action); }
            "raw" | "quote" if !args.is_empty() => self.raw(&server, args.to_owned()),
            "ctcp" if !first.is_empty() && !rest.is_empty() => {
                if let Some(wire) = expand_irc_command(&target, text) {
                    if let Some((kind, args)) = wire.split_once(" :").and_then(|(_, query)| ctcp(query)) {
                        let text = ctcp_query_text(first, &kind, args);
                        self.status_line(&server, text);
                    }
                    self.raw(&server, wire);
                }
            }
            // Anything else goes to the server as a raw line, as on the IRC backend:
            // /kick, /mode, /op, /invite, /notice, /who, /oper, /spamfilter and so on.
            _ => {
                let wire = expand_irc_command(&target, text).unwrap_or_else(|| text[1..].to_string());
                self.raw(&server, wire);
            }
        }
    }
    pub(super) fn command(&mut self, command: Command) {
        match command {
            Command::Send(id, text) => self.send(&id, &text),
            Command::List(id, min_users) => {
                let Some((server, _)) = self.buffers.get(&id).cloned() else { return };
                let line = list_command(self.elist.get(&server).map_or("", String::as_str), min_users);
                self.listing.insert(server.clone(), Vec::new());
                self.raw(&server, line);
            }
            // From the UI on every switch to a buffer: only what isn't there yet.
            // Fetching it again brought back lines and a nick list already shown.
            Command::History(id, count, older) => {
                if older || !self.history_loaded.contains(&id) {
                    self.history(&id, count, older, true);
                }
            }
            Command::Nicks(id) => {
                if self.members.get(&id).is_none_or(|m| m.is_empty()) {
                    self.members(&id, true);
                }
            }
            Command::Read(id) => {
                let Some((server, target)) = self.buffers.get(&id).cloned() else { return };
                let Some(ts) = self.latest.get(&id).copied() else { return };
                if self.lastseen.get(&id).is_some_and(|seen| *seen >= ts) {
                    return;
                }
                self.lastseen.insert(id.clone(), ts);
                self.call(LaneKind::Read, Method::Put, &["networks", &server, "read-state"], vec![], Some(json!({"target":target,"lastReadTimestamp":ts})), false, Request::Read { id });
            }
            Command::Disconnect => {}
        }
    }
    pub(super) fn event(&mut self, name: &str, v: Value) {
        // RUST_LOG=weechat_rs::relay::injected=trace shows what Injected sends, to see
        // the shape of events this doesn't handle yet. It holds message text.
        if log::log_enabled!(log::Level::Trace) {
            let text = v.to_string();
            log::trace!("received {name}: {}", text.chars().take(400).collect::<String>());
        }
        let server = string(&v, "serverId").to_owned();
        if server.is_empty() {
            return;
        }
        match name {
            "connection-state" => {
                let who = string(&v, "nickname");
                if !who.is_empty() { self.nicks.insert(server.clone(), who.into()); }
                if let (Some(network), Some(oper)) = (self.servers.get_mut(&server), v["isOper"].as_bool()) {
                    network["state"]["isOper"] = json!(oper);
                }
                self.open(&server, "@status");
                self.report_nick(&server);
                let status = string(&v, "status");
                let error = if v["error"].is_string() { " (server reported an error)" } else { "" };
                self.status_line(&server, format!("Network {status}{error}"));
            }
            "typing" => {
                let (nick, target) = (string(&v, "nick"), string(&v, "target"));
                let ours = self.nicks.get(&server).is_some_and(|n| casefold(n) == casefold(nick));
                if nick.is_empty() || target.is_empty() || ours { return; }
                // A channel's own buffer, or for a private message the sender's.
                let conversation = if is_channel(target) { target } else { nick };
                // Anything but "active" means they stopped, as in the official client.
                let state = if string(&v, "state") == "active" { TypingState::Active } else { TypingState::Done };
                self.emit(BackendEvent::Typing { buffer_id: buffer_id(&server, conversation), nick: nick.into(), state });
            }
            "read-state" => {
                self.mark_seen(&server, string(&v, "target"), &v["lastReadTimestamp"]);
                self.refresh_activity();
            }
            // The server's own lines: the channel list we asked for, ELIST, and the
            // replies to a bare /topic.
            "raw" => {
                // Injected omits encryption frames from ordinary message events.
                // Recover them from the raw IRC event, keeping protocol processing
                // on the common encryption worker. Normal messages use their event.
                if let Some(msg)=crate::relay::irc::parser::IrcMessage::parse(string(&v,"line")) {
                    if msg.command=="PRIVMSG" {
                        if let (Some(target),Some(text),Some(who))=(msg.param(0),msg.param(1),msg.nick()) {
                            if chat_crypto::is_frame(text) {
                                let own=self.nicks.get(&server).cloned().unwrap_or_default();
                                if !own.is_empty() && casefold(target)==casefold(&own) && casefold(who)!=casefold(&own) {
                                    let id=self.open(&server,who);
                                    let stamp=v.get("timestamp").cloned().or_else(||msg.tag("time").map(|s|json!(s))).unwrap_or_else(||json!(Utc::now().timestamp_millis()));
                                    let line=self.line(&id,&json!({"nick":who,"message":text,"timestamp":stamp}),false).notifying(true);
                                    self.emit(BackendEvent::LineAdded{buffer_id:id,line});
                                }
                                return;
                            }
                        }
                    }
                }
                let params: Vec<&str> = v["params"].as_array().map(|p| p.iter().filter_map(Value::as_str).map(str::trim_end).collect()).unwrap_or_default();
                let command = string(&v, "command");
                if command == "005" {
                    if let Some(filters) = params.iter().find_map(|t| t.strip_prefix("ELIST=")) {
                        self.elist.insert(server.clone(), filters.to_ascii_uppercase());
                    }
                }
                if let Some(batch) = self.listing.get_mut(&server) {
                    let done = match command {
                        "322" => {
                            batch.push(ListedChannel {
                                name: params.get(1).unwrap_or(&"").to_string(),
                                users: params.get(2).and_then(|n| n.parse().ok()).unwrap_or(0),
                                topic: irc_to_ansi(params.get(3).unwrap_or(&"")),
                            });
                            None
                        }
                        "323" => Some(None),
                        "263" | "416" => Some(Some(params.last().unwrap_or(&"").to_string())),
                        _ => None,
                    };
                    if done.is_some() || batch.len() >= 500 {
                        let channels = std::mem::take(batch);
                        if done.is_some() { self.listing.remove(&server); }
                        let status = buffer_id(&server, "@status");
                        self.emit(BackendEvent::ChannelList { buffer_id: status, channels, done: done.is_some(), error: done.flatten() });
                    }
                    if matches!(command, "321" | "322" | "323" | "263" | "416") { return; }
                }
                let Some(channel) = params.get(1) else { return };
                let id = buffer_id(&server, channel);
                if !self.topic_queries.contains(&id) { return; }
                let text = match command {
                    "332" => Some(format!("Topic for {} is \"{}\x1B[0m\"", channel, irc_to_ansi(params.get(2).unwrap_or(&"")))),
                    "333" => { self.topic_queries.remove(&id); topic_set_by(params.get(2).unwrap_or(&""), params.get(3).unwrap_or(&"")) }
                    "331" => { self.topic_queries.remove(&id); Some(format!("No topic set for {}", channel)) }
                    _ => None,
                };
                if let Some(text) = text {
                    self.sequence += 1;
                    self.emit(BackendEvent::LineAdded { buffer_id: id, line: Line::new(format!("topic-{}", self.sequence), Utc::now(), "--".into(), text, true, false) });
                }
            }
            // When a network has just connected: its channels, topics and members.
            "channels-sync" => {
                if let Some(channels) = v["channels"].as_array() {
                    // Read markers first, so unread counts are right when history comes.
                    self.get(&["networks", &server, "read-state"], vec![], false, Request::ReadState { server: server.clone() });
                    let mut current = HashSet::new();
                    for channel in channels.iter().filter_map(Value::as_str) {
                        let id = self.open(&server, channel); current.insert(id.clone());
                        let lower = channel.to_lowercase();
                        match v["users"][&lower].as_array().or_else(|| v["users"][channel].as_array()) {
                            Some(users) => self.users(&id, users),
                            None => self.members(&id, false),
                        }
                        if let Some(topic) = v["topics"][&lower]["topic"].as_str() { self.emit(BackendEvent::TopicChanged { buffer_id: id.clone(), topic: irc_to_ansi(topic) }); }
                        self.history(&id, 100, false, false);
                    }
                    let stale: Vec<_> = self.buffers.iter().filter(|(id, (s, t))| s == &server && is_channel(t) && !current.contains(*id)).map(|(id, _)| id.clone()).collect();
                    for id in stale { self.close(&id); }
                    // The modes, which the sync may not carry.
                    self.refresh_channels(&server);
                }
            }
            "message" | "notice" => {
                // The raw event is authoritative for protocol traffic: otherwise a
                // server emitting both would advance a ratchet twice.
                if chat_crypto::is_frame(string(&v,"message")) {return;}
                let notice = name == "notice";
                let target = string(&v, if notice { "target" } else { "channel" });
                let who = string(&v, "nick");
                let own = self.nicks.get(&server).cloned().unwrap_or_default();
                // CTCP replies and requests go to the server buffer, as on IRC; requests
                // aren't answered from here. Ours, echoed back, were shown when sent.
                if let Some((kind, args)) = ctcp(string(&v, "message")) {
                    if casefold(who) != casefold(&own) && v["self"].as_bool() != Some(true) {
                        let text = if notice { ctcp_reply_text(who, &kind, args, Utc::now()) } else { format!("CTCP requested by {who}: {kind}") };
                        self.status_line(&server, text);
                    }
                    return;
                }
                // Sent to us by someone else: a private message, which notifies.
                let private = !own.is_empty() && casefold(target) == casefold(&own) && casefold(who) != casefold(&own);
                let target = if !own.is_empty() && casefold(target) == casefold(&own) { who } else { target };
                let target = if target.is_empty() { "@status" } else { target };
                let id = self.open(&server, target);
                let mut line = self.line(&id, &v, false).notifying(private);
                // Our own line back from Injected. Sends can wait out a rate limit, so it
                // may come long after it was shown, and it's matched by its text alone.
                if v["self"].as_bool() == Some(true) {
                    if let Some(i) = self.local_echoes.iter().position(|(b, n, t, _)| b == &id && n == &line.prefix && t == &line.message) {
                        self.local_echoes.remove(i);
                        return;
                    }
                }
                if notice { line = Line::new(line.id, line.timestamp, format!("-{}-", line.prefix), line.message, line.displayed, line.highlight).notifying(line.notify); }
                if self.remember(&id, &line) { self.emit(BackendEvent::LineAdded { buffer_id: id, line }); }
            }
            // Injected sends CTCP as its own event, its kind in `type` and repeated at the
            // start of `message`: a reply to our /ctcp (`isReply`), or someone's request.
            "ctcp" => {
                let who = string(&v, "nick");
                let own = self.nicks.get(&server).cloned().unwrap_or_default();
                let kind = string(&v, "type").to_ascii_uppercase();
                if kind.is_empty() || kind == "ACTION" || casefold(who) == casefold(&own) { return; }
                let message = string(&v, "message");
                let args = message.get(..kind.len()).filter(|k| k.eq_ignore_ascii_case(&kind)).map_or(message, |_| &message[kind.len()..]).trim();
                let text = if v["isReply"].as_bool().unwrap_or(false) {
                    ctcp_reply_text(who, &kind, args, Utc::now())
                } else {
                    format!("CTCP requested by {who}: {kind}")
                };
                self.status_line(&server, text);
            }
            "user-list" => {
                let channel = string(&v, "channel");
                if !channel.is_empty() {
                    let id = self.open(&server, channel);
                    if let Some(users) = v["users"].as_array() { self.users(&id, users); }
                }
            }
            "channel-info" | "topic" => {
                let channel = string(&v, "channel");
                if !channel.is_empty() {
                    let id = self.open(&server, channel);
                    if let Some(topic) = v["topic"].as_str() { self.emit(BackendEvent::TopicChanged { buffer_id: id.clone(), topic: irc_to_ansi(topic) }); }
                    if name == "channel-info" {
                        if let Some(modes) = channel_info_modes(&v) { self.emit(BackendEvent::ModesChanged { buffer_id: id, modes }); }
                    }
                }
            }
            "join" => {
                let channel = string(&v, "channel");
                if channel.is_empty() { return; }
                let id = self.open(&server, channel);
                let new = nick(&v);
                let members = self.members.entry(id.clone()).or_default();
                if !members.iter().any(|n| casefold(&n.name) == casefold(&new.name)) { members.push(new.clone()); }
                self.emit(BackendEvent::NickAdded { buffer_id: id.clone(), nick: new });
                let own = self.nicks.get(&server).cloned().unwrap_or_default();
                if !own.is_empty() && casefold(string(&v, "nick")) == casefold(&own) {
                    self.history(&id, 100, false, true);
                    self.members(&id, true);
                } else {
                    self.presence(&id, "join", &v);
                }
            }
            "part" | "kick" => {
                let who = string(&v, if name == "kick" { "kicked" } else { "nick" });
                let id = buffer_id(&server, string(&v, "channel"));
                if self.nicks.get(&server).map(|n| casefold(n) == casefold(who)).unwrap_or(false) { self.close(&id); }
                else { self.presence(&id, name, &v); self.remove_nick(&id, who); }
            }
            "quit" => {
                let who = string(&v, "nick");
                let ids: Vec<_> = self.buffers.iter().filter(|(_, (s, _))| s == &server).map(|(id, _)| id.clone()).collect();
                for id in ids {
                    // In the channels they were in, as the IRC backend does.
                    if self.is_member(&id, who) { self.presence(&id, "quit", &v); }
                    self.remove_nick(&id, who);
                }
            }
            "nick" => {
                let old = string(&v, "oldNick"); let new = string(&v, "newNick");
                if self.nicks.get(&server).map(|n| casefold(n) == casefold(old)).unwrap_or(false) { self.nicks.insert(server.clone(), new.into()); self.report_nick(&server); }
                let ids: Vec<_> = self.buffers.iter().filter(|(_, (s, _))| s == &server).map(|(id, _)| id.clone()).collect();
                for id in ids {
                    let mut renamed = false;
                    if let Some(users) = self.members.get_mut(&id) {
                        if let Some(user) = users.iter_mut().find(|n| casefold(&n.name) == casefold(old)) { user.name = new.into(); let users = users.clone(); renamed = true; self.emit(BackendEvent::NicklistLoaded { buffer_id: id.clone(), nicks: users }); }
                    }
                    if renamed { self.presence(&id, "nick", &v); }
                }
            }
            "mode" => {
                // Injected names the channel `target` (a nick for our user modes).
                let channel = Some(string(&v, "channel")).filter(|c| !c.is_empty())
                    .or_else(|| Some(string(&v, "target")).filter(|t| is_channel(t)))
                    .unwrap_or_default();
                if !channel.is_empty() {
                    // Prefixes and channel modes are read again rather than worked out here.
                    self.mode_changed.entry(buffer_id(&server, channel)).or_insert_with(tokio::time::Instant::now);
                }
            }
            "invite" => {
                let (who, channel) = (string(&v, "nick"), string(&v, "channel"));
                if !who.is_empty() && !channel.is_empty() {
                    self.status_line(&server, format!("{who} invites you to {channel}. /join {channel} to accept."));
                }
            }
            "whois" => {
                let mut fields = vec![format!("{} [{}@{}]", string(&v, "nick"), string(&v, "ident"), string(&v, "hostname"))];
                for key in ["realname", "server", "account", "away"] {
                    if let Some(value) = v[key].as_str().filter(|v| !v.is_empty()) { fields.push(format!("{}: {}", key, value)); }
                }
                if let Some(channels) = v["channels"].as_array() {
                    fields.push(format!("channels: {}", channels.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")));
                }
                self.status_line(&server, fields.join(" | "));
            }
            "error" => {
                let about = [string(&v, "channel"), string(&v, "nick")].into_iter().find(|s| !s.is_empty()).map(|s| format!(" about {s}")).unwrap_or_default();
                self.emit(BackendEvent::Error(format!("Injected reported an IRC error{about}. The network's server buffer may say more.")));
            }
            "motd" => {
                let text = string(&v, "motd").to_owned();
                self.status_line(&server, text);
            }
            _ => {}
        }
    }
    fn users(&mut self, id: &str, users: &[Value]) {
        let nicks: Vec<_> = users
            .iter()
            .map(nick)
            .filter(|n| !n.name.is_empty())
            .collect();
        self.members.insert(id.into(), nicks.clone());
        self.emit(BackendEvent::NicklistLoaded {
            buffer_id: id.into(),
            nicks,
        });
    }
    fn remove_nick(&mut self, id: &str, who: &str) {
        if let Some(m) = self.members.get_mut(id) {
            m.retain(|n| casefold(&n.name) != casefold(who));
        }
        self.emit(BackendEvent::NickRemoved {
            buffer_id: id.into(),
            nick_name: who.into(),
        });
    }
    fn close(&mut self, id: &str) {
        self.buffers.remove(id);
        self.history_loaded.remove(id);
        self.members.remove(id);
        self.latest.remove(id);
        self.read_lines.remove(id);
        self.read_state.remove(id);
        self.history_inflight.remove(id);
        self.cursors.remove(id);
        self.mode_changed.remove(id);
        self.seen.retain(|(buffer, _)| buffer != id);
        self.seen_order.retain(|(buffer, _)| buffer != id);
        self.local_echoes.retain(|(buffer, _, _, _)| buffer != id);
        self.emit(BackendEvent::BufferClosed {
            buffer_id: id.into(),
        });
    }
}

#[derive(Debug)]
enum Failure {
    Stop,
    Auth,
    /// The token works but lacks the read or send scope.
    Scope,
    Other(&'static str),
}

fn origin(config: &InjectedConfig) -> Result<url::Url, Failure> {
    // Tokens may only travel over TLS, except to a local development server.
    if !config.use_ssl && !matches!(config.host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return Err(Failure::Other("Injected requires TLS for a remote server."));
    }
    let mut url = url::Url::parse("https://localhost").unwrap();
    url.set_scheme(if config.use_ssl { "https" } else { "http" })
        .unwrap();
    url.set_host(Some(&config.host))
        .map_err(|_| Failure::Other("Invalid Injected host."))?;
    url.set_port(Some(config.port))
        .map_err(|_| Failure::Other("Invalid Injected port."))?;
    Ok(url)
}

/// A call made before the session starts, with its errors as a reason to stop.
async fn fetch(client: &reqwest::Client, base: &url::Url, token: &str, path: &[&str]) -> Result<Value, Failure> {
    let path: Vec<String> = path.iter().map(|s| s.to_string()).collect();
    match api::send(client, base, token, Method::Get, &path, &[], None).await.0 {
        Ok(value) => Ok(value),
        Err(ApiError::Status { status: 401, .. }) => Err(Failure::Auth),
        Err(error) if error.code() == "insufficient_scope" => Err(Failure::Scope),
        Err(error) if error.code() == "plan_limit" => Err(Failure::Other("Your Injected plan doesn't include API access.")),
        Err(ApiError::Network) => Err(Failure::Other("Could not reach the Injected API.")),
        Err(_) => Err(Failure::Other("The Injected API returned an unsuccessful response.")),
    }
}

/// Commands kept for until the stream is open; more than this are dropped.
const WAITING_MAX: usize = 200;
/// Injected sends a keep-alive every 25 seconds; this long without one, the stream
/// is taken as gone.
const STREAM_IDLE: Duration = Duration::from_secs(70);
const LAG_EVERY: Duration = Duration::from_secs(60);

async fn session(
    config: &InjectedConfig,
    tx: Tx,
    ctx: egui::Context,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    connected: &AtomicBool,
) -> Result<(), Failure> {
    let token: Arc<str> = config.token.trim().into();
    if token.is_empty() {
        return Err(Failure::Auth);
    }
    let base = origin(config)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Failure::Other("Could not initialize the Injected HTTP client."))?;
    // The stream runs for hours, so it has no overall timeout; STREAM_IDLE stands in.
    let stream_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Failure::Other("Could not initialize the Injected HTTP client."))?;

    let networks = tokio::select! {
        result = async {
            let me = fetch(&client, &base, &token, &["me"]).await?;
            let scopes: Vec<&str> = me["token"]["scopes"].as_array().map(|s| s.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            if !scopes.contains(&"read") || !scopes.contains(&"send") {
                return Err(Failure::Scope);
            }
            fetch(&client, &base, &token, &["networks"]).await
        } => result?,
        _ = rx.recv() => return Err(Failure::Stop),
    };
    let networks = networks["networks"]
        .as_array()
        .ok_or(Failure::Other("Injected returned an invalid network list."))?
        .clone();

    let url = api::endpoint(&base, &["events".into()], &[("events", api::EVENTS.into())]);
    let open = stream_client.get(url).bearer_auth(&*token).header(reqwest::header::ACCEPT, "text/event-stream").send();
    let mut stream = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(20), open) => result
            .map_err(|_| Failure::Other("Injected's event stream didn't start."))?
            .map_err(|_| Failure::Other("Could not open Injected's event stream."))?,
        _ = rx.recv() => return Err(Failure::Stop),
    };
    let status = stream.status().as_u16();
    if !(200..300).contains(&status) {
        let body = tokio::time::timeout(Duration::from_secs(5), super::read_capped(stream, 64 * 1024)).await.ok().and_then(Result::ok).unwrap_or_default();
        let code = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["code"].as_str().map(str::to_owned)).unwrap_or_default();
        return Err(match (status, code.as_str()) {
            (401, _) => Failure::Auth,
            (_, "insufficient_scope") => Failure::Scope,
            (_, "plan_limit") => Failure::Other("Your Injected plan doesn't include API access."),
            (429, _) => Failure::Other("Injected allows five open event streams per API token. Close another client that uses this token, or give it a token of its own."),
            _ => Failure::Other("Injected refused to open its event stream."),
        });
    }

    let (results_tx, mut results) = mpsc::unbounded_channel();
    let reads = api::Lane::spawn(client.clone(), base.clone(), token.clone(), results_tx.clone());
    let irc = api::Lane::spawn(client, base, token, results_tx);
    let mut state = State::new(tx, ctx, networks);
    let mut parser = api::SseParser::default();
    let mut ready = false;
    // What the UI asked for before the stream was open; run once it is.
    let mut waiting: Vec<Command> = Vec::new();
    let started = tokio::time::Instant::now();
    let mut last_data = started;
    let mut next_ping = started + Duration::from_secs(10);
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    loop {
        while let Some(call) = state.out.pop_front() {
            match call.lane {
                LaneKind::Read => reads.push(call),
                LaneKind::Irc => irc.push(call),
            }
        }
        tokio::select! {
            command = rx.recv() => match command {
                None | Some(Command::Disconnect) => return Err(Failure::Stop),
                Some(command) if ready => state.command(command),
                Some(command) => if waiting.len() < WAITING_MAX { waiting.push(command) },
            },
            chunk = stream.chunk() => match chunk {
                Ok(Some(bytes)) => {
                    last_data = tokio::time::Instant::now();
                    let events = parser.feed(&bytes).map_err(|_| Failure::Other("Injected sent an event too large to read."))?;
                    for (name, data) in events {
                        if name == "ready" {
                            if !ready {
                                ready = true;
                                connected.store(true, Ordering::Relaxed);
                                state.ready();
                                for command in waiting.drain(..) {
                                    state.command(command);
                                }
                            }
                        } else if ready {
                            // Unknown fields and events may appear at any time; a payload
                            // that isn't JSON is skipped the same way.
                            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                                state.event(&name, value);
                            }
                        }
                    }
                }
                Ok(None) => return Err(Failure::Other("Injected closed the event stream.")),
                Err(_) => return Err(Failure::Other("Injected's event stream failed.")),
            },
            Some((request, result)) = results.recv() => {
                // A token revoked meanwhile; trying again won't help.
                if matches!(result, Err(ApiError::Status { status: 401, .. })) {
                    return Err(Failure::Auth);
                }
                state.reply(request, result);
            }
            _ = timer.tick() => {
                let now = tokio::time::Instant::now();
                if !ready && now - started > Duration::from_secs(20) {
                    return Err(Failure::Other("Injected's event stream didn't start."));
                }
                if now - last_data > STREAM_IDLE {
                    return Err(Failure::Other("Injected's event stream went quiet."));
                }
                state.tick(now);
                if ready && now >= next_ping {
                    next_ping = now + LAG_EVERY;
                    state.ping();
                }
            }
        }
    }
}

pub(super) fn spawn(
    config: Arc<InjectedConfig>,
    tx: Tx,
    ctx: egui::Context,
    mut rx: mpsc::UnboundedReceiver<Command>,
    connected: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut delay = 1;
        loop {
            let result = session(&config, tx.clone(), ctx.clone(), &mut rx, &connected).await;
            let was_connected = connected.swap(false, Ordering::Relaxed);
            if was_connected {
                emit(&tx, &ctx, BackendEvent::Disconnected);
                delay = 1;
            }
            match result {
                Err(Failure::Stop) => break,
                Err(Failure::Auth) => {
                    emit(&tx, &ctx, BackendEvent::AuthError("Injected rejected the API token, or there is none. Create one on injected-irc.com under Account settings → API tokens, with the read and send scopes, and put it in this connection.".into()));
                    break;
                }
                Err(Failure::Scope) => {
                    emit(&tx, &ctx, BackendEvent::AuthError("This Injected API token lacks the read or send scope. Create a token with both (and manage, for /connect and /disconnect) under Account settings → API tokens.".into()));
                    break;
                }
                Err(Failure::Other(message)) => {
                    emit(&tx, &ctx, BackendEvent::Error(message.into()))
                }
                Ok(()) => {}
            }
            if !config.auto_reconnect {
                break;
            }
            emit(
                &tx,
                &ctx,
                BackendEvent::ConnLog(format!("Reconnecting to Injected in {} seconds…", delay)),
            );
            let sleep = tokio::time::sleep(Duration::from_secs(delay));
            tokio::pin!(sleep);
            loop {
                tokio::select! {_=&mut sleep=>break,command=rx.recv()=>match command {None | Some(Command::Disconnect)=>return,_=>{}}}
            }
            delay = (delay * 2).min(60);
        }
        connected.store(false, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encryption_frames_use_raw_events_once_and_only_when_addressed_to_us() {
        let(mut s,mut rx)=state();drain(&mut rx);
        let stamp=Utc::now().timestamp_millis();
        s.event("raw",json!({"serverId":"net","line":":bob!b@h PRIVMSG alice :?OTRv3?","timestamp":stamp}));
        let events=drain(&mut rx);
        assert_eq!(events.iter().filter(|e|matches!(e,BackendEvent::LineAdded{line,..} if line.plain_message=="?OTRv3?")).count(),1);
        s.event("message",json!({"serverId":"net","nick":"bob","channel":"alice","message":"?OTRv3?","timestamp":stamp}));
        s.event("raw",json!({"serverId":"net","line":":bob!b@h PRIVMSG #chat :?OTRv3?","timestamp":stamp}));
        assert!(!drain(&mut rx).iter().any(|e|matches!(e,BackendEvent::LineAdded{line,..} if line.plain_message=="?OTRv3?")));
    }
    fn state() -> (State, mpsc::UnboundedReceiver<BackendEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            State::new(
                tx,
                egui::Context::default(),
                vec![json!({"id":"net","name":"Libera","nickname":"alice"})],
            ),
            rx,
        )
    }
    fn drain(rx: &mut mpsc::UnboundedReceiver<BackendEvent>) -> Vec<BackendEvent> {
        let mut out = vec![];
        while let Ok(e) = rx.try_recv() {
            out.push(e);
        }
        out
    }
    /// The last call queued, as `METHOD /path?query body`, to check with contains.
    fn last(s: &State) -> String {
        describe(s.out.back().unwrap())
    }
    fn describe(c: &Call<Request>) -> String {
        let query: Vec<String> = c.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{:?} /{}?{} {}", c.method, c.path.join("/"), query.join("&"), c.body.clone().unwrap_or(Value::Null))
    }
    /// Answer the newest queued call whose path ends in `segment`.
    fn answer(s: &mut State, segment: &str, result: Result<Value, ApiError>) {
        let i = s.out.iter().rposition(|c| c.path.last().map(String::as_str) == Some(segment)).expect("no such call");
        let call = s.out.remove(i).unwrap();
        s.reply(call.tag, result);
    }

    #[test]
    fn long_text_is_cut_at_spaces_and_never_inside_a_character() {
        assert_eq!(pieces("short", 400), ["short"]);
        let words = "word ".repeat(100);
        let cut = pieces(&words, 400);
        assert!(cut.iter().all(|p| p.len() <= 400 && (p.ends_with(' ') || p.ends_with('d'))));
        assert_eq!(cut.concat(), words);
        let wide = "é".repeat(300);
        let cut = pieces(&wide, 400);
        assert!(cut.iter().all(|p| p.len() <= 400));
        assert_eq!(cut.concat(), wide);
    }

    #[test]
    fn messages_history_and_nicklist_use_the_active_theme_palette() {
        use crate::ui::{
            ansi::{ANSIParser, AnsiColor},
            theme::{AppTheme, ThemeColor},
        };
        let (mut s, _rx) = state();
        let id = s.open("net", "#rust");
        let value = json!({"nick":"bob","message":"\u{0002}bold\u{0002} \u{0003}04red","timestamp":1700000000000i64});
        let line = s.line(&id, &value, false);
        assert_eq!(line.plain_prefix, "bob");
        assert_eq!(line.plain_message, "bold red");
        assert!(line.parsed_message.iter().any(|part| part.style.bold));
        let style = line
            .parsed_prefix
            .iter()
            .find(|part| part.text == "bob")
            .unwrap()
            .style;
        let AnsiColor::Indexed(slot) = style.fg else {
            panic!("Nick should use a theme palette slot");
        };
        let mut first = AppTheme::default();
        first.ansi[slot as usize] = ThemeColor { r: 0.1, g: 0.2, b: 0.3 };
        let mut second = first.clone();
        second.ansi[slot as usize] = ThemeColor { r: 0.9, g: 0.8, b: 0.7 };
        assert_ne!(
            style.to_format(egui::FontId::default(), &first).color,
            style.to_format(egui::FontId::default(), &second).color
        );
        let member = nick(&json!({"nick":"bob","prefix":"@"}));
        let member_style = ANSIParser::parse(&format!("{}bob", member.color_ansi))[0].style;
        assert_eq!(member_style.fg, style.fg);
        let history = s.line(&id, &json!({"nick":"bob","text":"hi","timestamp":1700000000000i64}), true);
        assert_eq!(history.parsed_prefix[0].style.fg, style.fg);
    }

    #[test]
    fn a_connected_network_loads_its_channels_read_state_members_and_history() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut s = State::new(tx, egui::Context::default(), vec![
            json!({"id":"net","name":"Libera","nickname":"alice","state":{"status":"connected","nickname":"alice_","isOper":true}}),
            json!({"id":"off","name":"Off","nickname":"alice","state":{"status":"disconnected"}}),
        ]);
        s.ready();
        // Read state first, so unread counts are right when history comes.
        let calls: Vec<String> = s.out.iter().map(describe).collect();
        assert_eq!(calls, ["Get /networks/net/read-state? null", "Get /networks/net/channels? null"]);
        let events = drain(&mut rx);
        assert!(events.iter().any(|e| matches!(e, BackendEvent::ServerStatus { status, .. } if status.nick == "alice_" && status.oper)));
        assert!(events.iter().any(|e| matches!(e, BackendEvent::LineAdded { line, .. } if line.message.contains("disconnected") && line.message.contains("/connect"))));
        answer(&mut s, "read-state", Ok(json!({"readState":[{"target":"#Rust","lastReadTimestamp":1700000000000i64}]})));
        answer(&mut s, "channels", Ok(json!({"channels":[{"name":"#Rust","topic":"Welcome","modes":"+nt","memberCount":2}]})));
        let events = drain(&mut rx);
        assert!(events.iter().any(|e| matches!(e, BackendEvent::BufferOpened(b) if b.name == "#Rust" && b.server == "Libera" && b.last_markread_ts.is_some())));
        assert!(events.iter().any(|e| matches!(e, BackendEvent::TopicChanged { topic, .. } if topic == "Welcome")));
        assert!(events.iter().any(|e| matches!(e, BackendEvent::ModesChanged { modes, .. } if modes == "+nt")));
        let calls: Vec<String> = s.out.iter().map(describe).collect();
        assert_eq!(calls, ["Get /networks/net/messages?target=#Rust&limit=100 null", "Get /networks/net/members?channel=#Rust null"]);
        assert!(s.out.iter().all(|c| !c.urgent), "background loading doesn't jump the queue");
        answer(&mut s, "members", Ok(json!({"channel":"#Rust","members":[{"nick":"bob","prefix":"@","modes":["o"]}]})));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::NicklistLoaded { nicks, .. } if nicks[0].name == "bob" && nicks[0].prefix == "@")));
    }

    #[test]
    fn history_is_deduplicated_and_older_pages_follow_the_cursor() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        s.command(Command::History(id.clone(), 100, false));
        assert!(s.out.back().unwrap().urgent);
        let payload = json!({"messages":[{"id":1,"nick":"bob","text":"hi alice","type":"privmsg","timestamp":1700000000000i64}],"nextBefore":"c1"});
        answer(&mut s, "messages", Ok(payload.clone()));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::LinesLoaded { lines, .. } if lines.len() == 1 && lines[0].highlight)));
        // Loading older lines and the latest at once asks once, with the cursor.
        s.command(Command::History(id.clone(), 100, true));
        s.command(Command::History(id.clone(), 100, false));
        assert_eq!(s.out.len(), 1);
        assert!(last(&s).contains("before=c1"), "{}", last(&s));
        answer(&mut s, "messages", Ok(json!({"messages":payload["messages"],"nextBefore":null})));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::LinesLoaded { lines, .. } if lines.is_empty())));
        // The start of history: nothing more is asked for.
        s.command(Command::History(id.clone(), 100, true));
        assert!(s.out.is_empty());
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::LinesLoaded { lines, .. } if lines.is_empty())));
        // The same message live isn't added again.
        s.event("message", json!({"serverId":"net","channel":"#RUST","nick":"bob","message":"hi alice","timestamp":1700000000000i64}));
        assert!(!drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::LineAdded { .. })));
    }

    #[test]
    fn dms_are_routed_by_our_nick_and_membership_updates() {
        let (mut s, mut rx) = state();
        s.event("connection-state", json!({"serverId":"net","status":"connected","nickname":"alice_"}));
        s.event("message", json!({"serverId":"net","channel":"ALICE_","nick":"bob","message":"private","timestamp":1700000000000i64}));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::BufferOpened(b) if b.kind == "private" && b.name == "bob")));
        s.event("user-list", json!({"serverId":"net","channel":"#rust","users":[{"nick":"bob"},{"nick":"alice_"}]}));
        s.event("nick", json!({"serverId":"net","oldNick":"bob","newNick":"bob_"}));
        assert_eq!(s.members[&buffer_id("net", "#rust")][0].name, "bob_");
        s.event("quit", json!({"serverId":"net","nick":"bob_"}));
        assert_eq!(s.members[&buffer_id("net", "#rust")].len(), 1);
        s.event("kick", json!({"serverId":"net","channel":"#rust","kicked":"alice_"}));
        assert!(!s.buffers.contains_key(&buffer_id("net", "#rust")));
    }

    #[test]
    fn joins_parts_quits_are_filtered_lines_live_and_from_history() {
        let (mut s, mut rx) = state();
        s.event("connection-state", json!({"serverId":"net","status":"connected","nickname":"alice"}));
        s.event("user-list", json!({"serverId":"net","channel":"#rust","users":[{"nick":"alice"},{"nick":"bob"}]}));
        s.event("user-list", json!({"serverId":"net","channel":"#go","users":[{"nick":"alice"}]}));
        drain(&mut rx);
        let ts = 1700000000000i64;
        for (name, v) in [
            ("join", json!({"channel":"#rust","nick":"carol","ident":"c","hostname":"host","timestamp":ts})),
            ("part", json!({"channel":"#rust","nick":"carol","reason":"bye","timestamp":ts + 1})),
            ("nick", json!({"oldNick":"bob","newNick":"bobby","timestamp":ts + 2})),
            ("kick", json!({"channel":"#rust","nick":"alice","kicked":"bobby","reason":"spam","timestamp":ts + 3})),
            ("join", json!({"channel":"#rust","nick":"dave","timestamp":ts + 4})),
            ("quit", json!({"nick":"dave","reason":"Ping timeout","timestamp":ts + 5})),
        ] {
            let mut v = v;
            v["serverId"] = json!("net");
            s.event(name, v);
        }
        let rust = buffer_id("net", "#rust");
        let lines: Vec<(String, String, String, bool)> = drain(&mut rx).into_iter().filter_map(|e| match e {
            BackendEvent::LineAdded { buffer_id, line } => Some((buffer_id, line.plain_prefix, line.plain_message, line.displayed)),
            _ => None,
        }).collect();
        let presence = |prefix: &str, text: &str| (rust.clone(), prefix.to_string(), text.to_string(), false);
        assert_eq!(lines, vec![
            presence("-->", "carol (c@host) has joined #rust"),
            presence("<--", "carol has left #rust (bye)"),
            presence("--", "bob is now known as bobby"),
            presence("<--", "bobby was kicked from #rust by alice (spam)"),
            presence("-->", "dave has joined #rust"),
            presence("<--", "dave has quit (Ping timeout)"),
        ]);

        // History as Injected stores it: a type and a ready-made text.
        s.history(&rust, 100, false, true);
        answer(&mut s, "messages", Ok(json!({"messages":[
            {"id":1,"type":"part","nick":"carol","text":"carol has left #rust (bye)","timestamp":ts + 1},
            {"id":2,"type":"quit","nick":"erin","ident":"e","hostname":"h","text":"erin has quit (Quit: later)","timestamp":ts - 5},
            {"id":3,"type":"topic","nick":"alice","text":"alice changed the topic to: hi","timestamp":ts - 4},
            {"id":4,"type":"privmsg","nick":"bob","text":"hello","timestamp":ts - 3},
        ],"nextBefore":null})));
        let loaded: Vec<(String, String, bool)> = drain(&mut rx).into_iter().find_map(|e| match e {
            BackendEvent::LinesLoaded { lines, .. } => Some(lines.into_iter().map(|l| (l.plain_prefix, l.plain_message, l.displayed)).collect()),
            _ => None,
        }).unwrap();
        assert_eq!(loaded, vec![
            ("<--".to_string(), "erin has quit (Quit: later)".to_string(), false),
            ("--".to_string(), "alice changed the topic to: hi".to_string(), true),
            ("bob".to_string(), "hello".to_string(), true),
        ]);
    }

    #[test]
    fn switching_to_a_loaded_buffer_fetches_nothing() {
        let (mut s, mut rx) = state();
        s.event("user-list", json!({"serverId":"net","channel":"#lrh","users":[{"nick":"alice"},{"nick":"bob"}]}));
        let id = buffer_id("net", "#lrh");
        s.history(&id, 100, false, true);
        answer(&mut s, "messages", Ok(json!({"messages":[],"nextBefore":null})));
        drain(&mut rx);
        s.command(Command::History(id.clone(), 50, false));
        s.command(Command::Nicks(id.clone()));
        assert!(s.out.is_empty(), "nothing goes to the server");
    }

    #[test]
    fn mode_bursts_read_members_and_channels_once() {
        let (mut s, _rx) = state();
        s.open("net", "#rust");
        for _ in 0..5 {
            s.event("mode", json!({"serverId":"net","nick":"bob","target":"#rust","modes":"+o","params":["carol"]}));
        }
        assert!(s.out.is_empty(), "waits for the burst to settle");
        s.tick(tokio::time::Instant::now());
        assert!(s.out.is_empty());
        s.tick(tokio::time::Instant::now() + MODE_SETTLE);
        let calls: Vec<String> = s.out.iter().map(describe).collect();
        assert_eq!(calls, ["Get /networks/net/members?channel=#rust null", "Get /networks/net/channels? null"]);
        answer(&mut s, "members", Ok(json!({"members":[]})));
        s.event("mode", json!({"serverId":"net","nick":"bob","target":"#rust","modes":"-o","params":["carol"]}));
        s.tick(tokio::time::Instant::now() + MODE_SETTLE);
        assert_eq!(s.out.len(), 2, "members again, and the channel list still waiting");
    }

    #[test]
    fn read_markers_go_up_by_put_and_come_back_as_activity() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"bob","message":"hi alice","timestamp":1700000001000i64}));
        s.event("read-state", json!({"serverId":"net","target":"#RUST","lastReadTimestamp":1700000000000i64}));
        let activity = drain(&mut rx).into_iter().find(|e| matches!(e, BackendEvent::ActivityChanged { .. })).unwrap();
        assert!(matches!(activity, BackendEvent::ActivityChanged { activity: BufferActivity::Highlight, unread_count: 1, .. }));
        // An older marker doesn't move it back, and the same one again says nothing.
        s.event("read-state", json!({"serverId":"net","target":"#rust","lastReadTimestamp":1}));
        assert!(!drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::ActivityChanged { .. })));
        s.command(Command::Read(id.clone()));
        assert_eq!(last(&s), r##"Put /networks/net/read-state? {"lastReadTimestamp":1700000001000,"target":"#rust"}"##);
        // Read already: no second call.
        s.command(Command::Read(id.clone()));
        assert_eq!(s.out.len(), 1);
        answer(&mut s, "read-state", Ok(json!({"ok":true,"target":"#rust","lastReadTimestamp":1700000001000i64})));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::ActivityChanged { activity: BufferActivity::None, unread_count: 0, .. })));
    }

    #[test]
    fn a_sent_message_shows_at_once_and_a_rejection_is_reported_without_server_text() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        drain(&mut rx);
        let shown = |rx: &mut mpsc::UnboundedReceiver<BackendEvent>, text: &str| {
            drain(rx).iter().filter(|e| matches!(e, BackendEvent::LineAdded { line, .. } if line.plain_prefix == "alice" && line.message == text)).count()
        };
        s.send(&id, "hello");
        assert_eq!(last(&s), r##"Post /networks/net/messages? {"target":"#rust","text":"hello","type":"message"}"##);
        assert_eq!(s.out.back().unwrap().lane, LaneKind::Irc);
        assert_eq!(shown(&mut rx, "hello"), 1);
        answer(&mut s, "messages", Err(ApiError::Status { status: 400, code: "invalid_request".into() }));
        let events = drain(&mut rx);
        assert!(!events.iter().any(|e| matches!(e, BackendEvent::LineAdded { .. })));
        assert!(events.iter().any(|e| matches!(e, BackendEvent::Error(m) if m.contains("not delivered"))));
        s.send(&id, "offline");
        answer(&mut s, "messages", Err(ApiError::Status { status: 409, code: "not_connected".into() }));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::Error(m) if m.contains("/connect"))));
        s.send(&id, "bad\r\nPRIVMSG #else :oops");
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::Error(_))));
        // Long text goes as several messages, each shown.
        s.out.clear();
        s.send(&id, &"x".repeat(900));
        assert_eq!(s.out.len(), 3);
        assert_eq!(drain(&mut rx).iter().filter(|e| matches!(e, BackendEvent::LineAdded { .. })).count(), 3);
        s.send(&id, "/me waves");
        assert!(last(&s).contains(r#""type":"action""#));
    }

    #[test]
    fn the_server_copy_of_a_shown_message_is_dropped_before_or_after_the_answer() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        drain(&mut rx);
        let lines = |rx: &mut mpsc::UnboundedReceiver<BackendEvent>| drain(rx).iter().filter(|e| matches!(e, BackendEvent::LineAdded { .. })).count();
        let ts = Utc::now().timestamp_millis();
        s.send(&id, "one");
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"one","timestamp":ts,"self":true}));
        answer(&mut s, "messages", Ok(json!({"ok":true,"timestamp":ts})));
        assert_eq!(lines(&mut rx), 1);
        s.send(&id, "two");
        answer(&mut s, "messages", Ok(json!({"ok":true,"timestamp":ts})));
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"two","timestamp":ts,"self":true}));
        assert_eq!(lines(&mut rx), 1);
        s.send(&id, "same");
        std::thread::sleep(Duration::from_millis(3));
        s.send(&id, "same");
        for n in 0..3 {
            s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"same","timestamp":ts + 1000 + n}));
        }
        assert_eq!(lines(&mut rx), 3);
    }

    #[test]
    fn our_own_line_held_back_by_a_rate_limit_shows_once() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        drain(&mut rx);
        s.send(&id, "x");
        let late = Utc::now().timestamp_millis() + 30_000;
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"x","timestamp":late,"self":true}));
        assert_eq!(drain(&mut rx).iter().filter(|e| matches!(e, BackendEvent::LineAdded { .. })).count(), 1);
        // The same text sent from another client is shown.
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"x","timestamp":late + 1,"self":true}));
        assert_eq!(drain(&mut rx).iter().filter(|e| matches!(e, BackendEvent::LineAdded { .. })).count(), 1);
    }

    #[test]
    fn commands_map_to_their_endpoints() {
        assert_ne!(buffer_id("a:b", "c"), buffer_id("a", "b:c"));
        let (mut s, _rx) = state();
        let status = s.open("net", "@status");
        let rust = s.open("net", "#rust");
        let sent = |s: &mut State, id: &str, text: &str| {
            s.command(Command::Send(id.into(), text.into()));
            last(s)
        };
        assert_eq!(sent(&mut s, &status, "/connect"), "Post /networks/net/connect? null");
        assert_eq!(sent(&mut s, &status, "/reconnect"), "Post /networks/net/reconnect? null");
        assert_eq!(sent(&mut s, &status, "/disconnect"), "Post /networks/net/disconnect? null");
        assert_eq!(sent(&mut s, &status, "/join #go key"), r##"Post /networks/net/join? {"channel":"#go","key":"key"}"##);
        assert_eq!(sent(&mut s, &rust, "/part bye"), r##"Post /networks/net/part? {"channel":"#rust","reason":"bye"}"##);
        assert_eq!(sent(&mut s, &rust, "/nick al"), r#"Post /networks/net/nick? {"nick":"al"}"#);
        assert_eq!(sent(&mut s, &rust, "/topic new one"), r##"Post /networks/net/topic? {"channel":"#rust","topic":"new one"}"##);
        assert_eq!(sent(&mut s, &rust, "/away lunch"), r#"Post /networks/net/away? {"message":"lunch"}"#);
        assert_eq!(sent(&mut s, &rust, "/whois bob"), r#"Post /networks/net/raw? {"line":"WHOIS bob"}"#);
        assert_eq!(sent(&mut s, &rust, "/kick bob flooding"), r##"Post /networks/net/raw? {"line":"KICK #rust bob :flooding"}"##);
        assert_eq!(sent(&mut s, &rust, "/op bob"), r##"Post /networks/net/raw? {"line":"MODE #rust +o bob"}"##);
        assert_eq!(sent(&mut s, &rust, "/mode #rust +m"), r##"Post /networks/net/raw? {"line":"mode #rust +m"}"##);
        assert_eq!(sent(&mut s, &rust, "/notice bob hi"), r#"Post /networks/net/raw? {"line":"notice bob hi"}"#);
        let config = InjectedConfig {
            host: "example.com".into(),
            port: 80,
            token: "secret".into(),
            use_ssl: false,
            auto_reconnect: false,
        };
        assert!(origin(&config).is_err());
    }

    #[test]
    fn a_missing_scope_is_named() {
        let (mut s, mut rx) = state();
        let status = s.open("net", "@status");
        s.command(Command::Send(status, "/connect".into()));
        answer(&mut s, "connect", Err(ApiError::Status { status: 403, code: "insufficient_scope".into() }));
        assert!(drain(&mut rx).iter().any(|e| matches!(e, BackendEvent::Error(m) if m.contains("manage scope"))));
    }

    #[test]
    fn closing_then_rejoining_restores_history_and_echo_races_do_not_duplicate() {
        let (mut s, mut rx) = state();
        let id = s.open("net", "#rust");
        let message = json!({"nick":"bob","message":"hello","timestamp":1700000000000i64});
        let line = s.line(&id, &message, false);
        assert!(s.remember(&id, &line));
        s.close(&id);
        s.open("net", "#rust");
        assert!(s.remember(&id, &line));
        drain(&mut rx);
        s.send(&id, "racing echo");
        let ts = Utc::now().timestamp_millis();
        s.event("message", json!({"serverId":"net","channel":"#rust","nick":"alice","message":"racing echo","timestamp":ts,"self":true}));
        answer(&mut s, "messages", Ok(json!({"ok":true})));
        assert_eq!(drain(&mut rx).into_iter().filter(|e| matches!(e, BackendEvent::LineAdded { .. })).count(), 1);
    }

    #[test]
    fn channel_info_gives_the_mode_letters() {
        assert_eq!(channel_info_modes(&json!({"channel":"#a","raw_modes":"+ntk","raw_params":["key"]})).as_deref(), Some("+knt"));
        assert_eq!(channel_info_modes(&json!({"channel":"#a","modes":[{"mode":"+t","param":null},{"mode":"+n"}]})).as_deref(), Some("+nt"));
        assert_eq!(channel_info_modes(&json!({"channel":"#a","modes":"+s"})).as_deref(), Some("+s"));
        assert_eq!(channel_info_modes(&json!({"channel":"#a","topic":"hi"})), None);
        assert_eq!(channel_info_modes(&json!({"channel":"#DNSK","modes":"+pmtnl 71\r\n"})).as_deref(), Some("+lmnpt"));
        assert_eq!(channel_info_modes(&json!({"channel":"#DNSK","modes":""})), None);
    }

    #[test]
    fn bare_topic_prints_the_topic_and_who_set_it() {
        let (mut s, mut rx) = state();
        s.event("channels-sync", json!({"serverId":"net","channels":["#DNSK"]}));
        drain(&mut rx);
        let id = buffer_id("net", "#dnsk");
        s.command(Command::Send(id.clone(), "/topic".into()));
        assert_eq!(last(&s), r##"Post /networks/net/raw? {"line":"TOPIC #DNSK"}"##);
        for (command, params) in [
            ("332", json!(["rnocx", "#DNSK", "Hello world\r\n"])),
            ("333", json!(["rnocx", "#DNSK", "dnsk!dnsk@dnsk.dj", "1787280656\r\n"])),
            ("333", json!(["rnocx", "#DNSK", "again!a@b", "1"])),
        ] {
            s.event("raw", json!({"serverId":"net","command":command,"params":params}));
        }
        let printed: Vec<String> = drain(&mut rx).into_iter().filter_map(|e| match e {
            BackendEvent::LineAdded { buffer_id, line } if buffer_id == id => Some(line.message),
            _ => None,
        }).collect();
        assert_eq!(printed.len(), 2, "{printed:?}");
        assert_eq!(printed[0], "Topic for #DNSK is \"Hello world\x1B[0m\"");
        assert!(printed[1].starts_with("Topic set by dnsk (dnsk@dnsk.dj) on "));
    }

    #[test]
    fn channel_list_is_asked_raw_and_collected_from_raw_replies() {
        let (mut s, mut rx) = state();
        s.event("raw", json!({"serverId":"net","command":"005","params":["alice","ELIST=CMNTU","are supported"]}));
        let status = s.open("net", "@status");
        drain(&mut rx);
        s.command(Command::List(status.clone(), 10));
        assert!(last(&s).contains(r#""line":"LIST >9""#), "{}", last(&s));
        for (command, params) in [
            ("321", json!(["alice","Channel","Users Name"])),
            ("322", json!(["alice","#rust","842","The Rust language\r\n"])),
            ("322", json!(["alice","#linux","1412",""])),
            ("323", json!(["alice","End of /LIST"])),
        ] {
            s.event("raw", json!({"serverId":"net","command":command,"params":params}));
        }
        let lists: Vec<(String, Vec<String>, bool)> = drain(&mut rx).into_iter().filter_map(|e| match e {
            BackendEvent::ChannelList { buffer_id, channels, done, .. } => Some((buffer_id, channels.into_iter().map(|c| c.name).collect(), done)),
            _ => None,
        }).collect();
        assert_eq!(lists, [(status, vec!["#rust".to_string(), "#linux".to_string()], true)]);
    }

    #[test]
    fn typing_comes_in_as_events() {
        let (mut s, mut rx) = state();
        s.event("connection-state", json!({"serverId":"net","status":"connected","nickname":"alice"}));
        s.event("channels-sync", json!({"serverId":"net","channels":["#rust"]}));
        drain(&mut rx);
        let typing = |rx: &mut mpsc::UnboundedReceiver<BackendEvent>| -> Vec<(String, String, TypingState)> {
            drain(rx).into_iter().filter_map(|e| match e {
                BackendEvent::Typing { buffer_id, nick, state } => Some((buffer_id, nick, state)),
                _ => None,
            }).collect()
        };
        s.event("typing", json!({"serverId":"net","nick":"Bob","target":"#Rust","state":"active"}));
        assert_eq!(typing(&mut rx), [(buffer_id("net", "#rust"), "Bob".into(), TypingState::Active)]);
        s.event("typing", json!({"serverId":"net","nick":"Bob","target":"alice","state":"done"}));
        assert_eq!(typing(&mut rx), [(buffer_id("net", "bob"), "Bob".into(), TypingState::Done)]);
        s.event("typing", json!({"serverId":"net","nick":"alice","target":"#rust","state":"active"}));
        assert!(typing(&mut rx).is_empty());
    }

    #[test]
    fn ctcp_is_sent_raw_and_its_reply_shows_in_the_server_buffer() {
        let (mut s, mut rx) = state();
        s.event("channels-sync", json!({"serverId":"net","channels":["#rust"]}));
        drain(&mut rx);
        s.command(Command::Send(buffer_id("net", "#rust"), "/ctcp bob version".into()));
        assert!(last(&s).contains(r#""line":"PRIVMSG bob :\u0001VERSION\u0001""#), "{}", last(&s));
        s.event("raw", json!({"serverId":"net","command":"NOTICE","params":["alice","\u{1}VERSION irssi 1.4\u{1}\r\n"]}));
        s.event("ctcp", json!({"serverId":"net","isReply":true,"message":"VERSION irssi 1.4","nick":"bob","target":"alice","timestamp":1793679147361i64,"type":"VERSION"}));
        let sent = (Utc::now().timestamp_millis() - 120).to_string();
        s.event("ctcp", json!({"serverId":"net","isReply":true,"message":format!("PING {sent}"),"nick":"bob","target":"alice","type":"PING"}));
        s.event("ctcp", json!({"serverId":"net","isReply":false,"message":"VERSION","nick":"carol","target":"alice","type":"VERSION"}));
        let status = buffer_id("net", "@status");
        let printed: Vec<String> = drain(&mut rx).into_iter().filter_map(|e| match e {
            BackendEvent::LineAdded { buffer_id, line } if buffer_id == status => Some(line.message),
            BackendEvent::BufferOpened(b) if b.name == "bob" => Some("opened bob".into()),
            _ => None,
        }).collect();
        assert_eq!(printed.len(), 4, "{printed:?}");
        assert_eq!(printed[..2], ["CTCP query to bob: VERSION", "CTCP reply from bob: VERSION irssi 1.4"]);
        assert!(printed[2].starts_with("CTCP reply from bob: PING 0.1"), "{printed:?}");
        assert_eq!(printed[3], "CTCP requested by carol: VERSION");
    }

    // A small HTTP server for the session: JSON answers, and an event stream that
    // stays open until the client goes.
    mod mock {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpStream;

        pub struct Request {
            pub head: String,
            pub body: String,
        }
        pub async fn read(stream: &mut BufReader<TcpStream>) -> Request {
            let mut head = String::new();
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            Request { head, body: String::from_utf8(body).unwrap() }
        }
        pub async fn json(stream: &mut BufReader<TcpStream>, status: &str, body: &str) {
            let reply = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn mock_service_streams_events_loads_history_sends_and_closes() {
        use tokio::io::{AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let accept = || async { BufReader::new(listener.accept().await.unwrap().0) };
            let mut c = accept().await;
            let r = mock::read(&mut c).await;
            assert!(r.head.starts_with("GET /api/v1/me HTTP/1.1"), "{}", r.head);
            assert!(r.head.to_lowercase().contains("authorization: bearer inj_pat_test"));
            mock::json(&mut c, "200 OK", r#"{"id":1,"username":"alice","token":{"scopes":["read","send"]}}"#).await;
            let mut c = accept().await;
            assert!(mock::read(&mut c).await.head.starts_with("GET /api/v1/networks HTTP/1.1"));
            mock::json(&mut c, "200 OK", r#"{"networks":[{"id":"net","name":"Test","nickname":"alice","state":{"status":"disconnected"}}]}"#).await;
            // The stream, its first event split inside a character.
            let mut events = accept().await;
            let r = mock::read(&mut events).await;
            assert!(r.head.starts_with("GET /api/v1/events?events=message%2C"), "{}", r.head);
            assert!(r.head.contains("raw"));
            let stream = events.get_mut();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n").await.unwrap();
            stream.write_all(b"event: ready\ndata: {\"time\":1}\n\n: keep-alive\n\n").await.unwrap();
            let sync = "event: channels-sync\ndata: {\"serverId\":\"net\",\"channels\":[\"#rust\"],\"users\":{\"#rust\":[{\"nick\":\"bøb\"}]}}\n\n".as_bytes();
            let split = sync.iter().position(|&b| b == 0xC3).unwrap() + 1;
            stream.write_all(&sync[..split]).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            stream.write_all(&sync[split..]).await.unwrap();
            // Read markers, history for the channel, then the channel list for its modes.
            let mut c = accept().await;
            assert!(mock::read(&mut c).await.head.starts_with("GET /api/v1/networks/net/read-state "));
            mock::json(&mut c, "200 OK", r##"{"readState":[{"target":"#rust","lastReadTimestamp":1}]}"##).await;
            let mut c = accept().await;
            let r = mock::read(&mut c).await;
            assert!(r.head.starts_with("GET /api/v1/networks/net/messages?target=%23rust&limit=100 "), "{}", r.head);
            mock::json(&mut c, "200 OK", r#"{"messages":[{"id":1,"type":"privmsg","nick":"bob","text":"hello","timestamp":1700000000000}],"nextBefore":null}"#).await;
            let mut c = accept().await;
            assert!(mock::read(&mut c).await.head.starts_with("GET /api/v1/networks/net/channels "));
            mock::json(&mut c, "200 OK", r##"{"channels":[{"name":"#rust","modes":"+nt"}]}"##).await;
            let mut c = accept().await;
            let r = mock::read(&mut c).await;
            assert!(r.head.starts_with("POST /api/v1/networks/net/messages "), "{}", r.head);
            assert_eq!(r.body, r##"{"target":"#rust","text":"world","type":"message"}"##);
            mock::json(&mut c, "200 OK", r#"{"ok":true,"timestamp":1700000001000}"#).await;
            // The stream stays open until the client closes it; nothing is sent to
            // disconnect the network.
            let mut rest = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut events, &mut rest).await;
        });
        let config = InjectedConfig {
            host: "127.0.0.1".into(),
            port,
            token: "inj_pat_test".into(),
            use_ssl: false,
            auto_reconnect: false,
        };
        let (tx, mut events) = mpsc::unbounded_channel();
        let (commands, mut rx) = mpsc::unbounded_channel();
        let connected = Arc::new(AtomicBool::new(false));
        let c = connected.clone();
        let task = tokio::spawn(async move {
            session(&config, tx, egui::Context::default(), &mut rx, &c).await
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut saw_connected = false;
            let mut saw_members = false;
            loop {
                match events.recv().await.unwrap() {
                    BackendEvent::Connected => saw_connected = true,
                    BackendEvent::NicklistLoaded { nicks, .. } => saw_members = nicks[0].name == "bøb",
                    BackendEvent::LinesLoaded { lines, .. } if !lines.is_empty() => {
                        assert!(saw_connected && saw_members);
                        assert_eq!(lines[0].message, "hello");
                        break;
                    }
                    _ => {}
                }
            }
            loop {
                if let BackendEvent::ModesChanged { modes, .. } = events.recv().await.unwrap() {
                    assert_eq!(modes, "+nt");
                    break;
                }
            }
            commands.send(Command::Send(buffer_id("net", "#rust"), "world".into())).unwrap();
            loop {
                if let BackendEvent::LineAdded { line, .. } = events.recv().await.unwrap() {
                    assert_eq!(line.message, "world");
                    break;
                }
            }
            // Give the send time to reach the server before closing.
            tokio::time::sleep(Duration::from_millis(200)).await;
            commands.send(Command::Disconnect).unwrap();
            assert!(matches!(task.await.unwrap(), Err(Failure::Stop)));
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    async fn refused(status: &str, body: &'static str) -> BackendEvent {
        use tokio::io::BufReader;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = status.to_owned();
        let server = tokio::spawn(async move {
            let mut c = BufReader::new(listener.accept().await.unwrap().0);
            mock::read(&mut c).await;
            mock::json(&mut c, &status, body).await;
        });
        let config = Arc::new(InjectedConfig {
            host: "127.0.0.1".into(),
            port,
            token: "inj_pat_old".into(),
            use_ssl: false,
            auto_reconnect: true,
        });
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_commands, rx) = mpsc::unbounded_channel();
        let connected = Arc::new(AtomicBool::new(false));
        spawn(config, tx, egui::Context::default(), rx, connected.clone());
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        assert!(!connected.load(Ordering::Relaxed));
        // No reconnect after an auth error.
        assert!(tokio::time::timeout(Duration::from_secs(1), events.recv()).await.unwrap().is_none());
        server.await.unwrap();
        event
    }

    #[tokio::test]
    async fn a_rejected_token_stops_without_reconnect() {
        let event = refused("401 Unauthorized", r#"{"error":"Invalid token","code":"invalid_token"}"#).await;
        assert!(matches!(event, BackendEvent::AuthError(m) if m.contains("API tokens")));
    }

    #[tokio::test]
    async fn a_token_without_send_scope_is_refused_by_name() {
        let event = refused("200 OK", r#"{"id":1,"username":"alice","token":{"scopes":["read"]}}"#).await;
        assert!(matches!(event, BackendEvent::AuthError(m) if m.contains("send scope")));
    }
}
