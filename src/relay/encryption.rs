//! One encryption worker per connection. Every outgoing user send passes here;
//! protocol frames leave only through the private underlying backend handle.
use super::{
    backend::*,
    models::{Buffer, Line},
};
use chat_crypto::{Account, Event};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

enum Command {
    Send(String, String),
    Typing(String, TypingState),
    Shutdown,
}
pub struct EncryptedClient {
    inner: Arc<Mutex<Box<dyn BackendClient>>>,
    tx: mpsc::SyncSender<Command>,
    events: UnboundedSender<BackendEvent>,
    ctx: egui::Context,
    stopped: Arc<AtomicBool>,
}
#[derive(Clone)]
struct Target {
    network: String,
    peer: String,
    private: bool,
}
struct Worker {
    inner: Arc<Mutex<Box<dyn BackendClient>>>,
    events: UnboundedSender<BackendEvent>,
    ctx: egui::Context,
    targets: HashMap<String, Target>,
    nicks: HashMap<String, String>,
    accounts: HashMap<String, Account>,
    root: PathBuf,
    fallback_nick: String,
    wire: VecDeque<(String, String)>,
    last_wire: Instant,
}
pub(crate) fn digest(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn state_root() -> PathBuf {
    if let Some(p) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(p).join("weechat-rs/encryption");
    }
    #[cfg(target_os = "windows")]
    if let Some(p) = std::env::var_os("APPDATA") {
        return PathBuf::from(p).join("weechat-rs/encryption");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".config/weechat-rs/encryption")
}
impl EncryptedClient {
    pub fn new(
        inner: Box<dyn BackendClient>,
        mut raw: UnboundedReceiver<BackendEvent>,
        events: UnboundedSender<BackendEvent>,
        ctx: egui::Context,
        identity: &str,
        nick: String,
    ) -> Self {
        let inner = Arc::new(Mutex::new(inner));
        let (tx, rx) = mpsc::sync_channel(256);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = stopped.clone();
        let mut w = Worker {
            inner: inner.clone(),
            events: events.clone(),
            ctx: ctx.clone(),
            targets: HashMap::new(),
            nicks: HashMap::new(),
            accounts: HashMap::new(),
            root: state_root().join(digest(identity)),
            fallback_nick: nick,
            wire: VecDeque::new(),
            last_wire: Instant::now() - Duration::from_secs(1),
        };
        std::thread::Builder::new()
            .name("chat-encryption".into())
            .spawn(move || {
                let mut polled = Instant::now();
                while !worker_stopped.load(Ordering::Acquire) {
                    // Bound each drain so typing/sends and expiry cannot starve on history.
                    for _ in 0..128 {
                        match raw.try_recv() {
                            Ok(e) => w.event(e),
                            Err(_) => break,
                        }
                    }
                    if w.last_wire.elapsed() >= Duration::from_millis(750) {
                        if let Some((id, text)) = w.wire.pop_front() {
                            if w.inner.lock().unwrap().is_connected() {
                                w.inner.lock().unwrap().send_message(&id, &text);
                            }
                            w.last_wire = Instant::now();
                        }
                    }
                    if polled.elapsed() > Duration::from_secs(30) {
                        w.poll();
                        polled = Instant::now();
                    }
                    match rx.recv_timeout(Duration::from_millis(10)) {
                        Ok(Command::Send(id, text)) => w.send(&id, &text),
                        Ok(Command::Typing(id, state)) => {
                            if let Some(t) = w.targets.get(&id).cloned() {
                                // Never leak typing on protected contacts, including storage errors.
                                let allow = !t.private
                                    || w.account(&t.network).is_ok_and(|a| !a.protected(&t.peer));
                                if allow {
                                    w.inner.lock().unwrap().send_typing(&id, state);
                                }
                            }
                        }
                        Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            })
            .expect("encryption worker");
        Self {
            inner,
            tx,
            events,
            ctx,
            stopped,
        }
    }
    fn enqueue(&self, c: Command) {
        if self.tx.try_send(c).is_err() {
            let _ = self.events.send(BackendEvent::Error(
                "Encryption worker is busy or stopped; message was not sent".into(),
            ));
            self.ctx.request_repaint();
        }
    }
}
impl Drop for EncryptedClient {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.tx.try_send(Command::Shutdown);
    }
}

impl Worker {
    fn emit(&self, e: BackendEvent) {
        let _ = self.events.send(e);
        self.ctx.request_repaint();
    }
    fn info(&self, id: &str, text: &str) {
        self.emit(BackendEvent::LineAdded {
            buffer_id: id.into(),
            line: Line::new(
                format!(
                    "crypto-{}",
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
                ),
                chrono::Utc::now(),
                "=crypto=".into(),
                text.into(),
                true,
                false,
            ),
        });
    }
    fn target(&mut self, b: &Buffer) {
        self.targets.insert(
            b.id.clone(),
            Target {
                network: b.server.clone(),
                peer: b.name.clone(),
                private: b.kind == "private",
            },
        );
    }
    fn account(&mut self, network: &str) -> Result<&mut Account, String> {
        if !self.accounts.contains_key(network) {
            let nick = self
                .nicks
                .get(network)
                .cloned()
                .unwrap_or_else(|| self.fallback_nick.clone());
            let a = Account::open(self.root.join(digest(network)), nick)?;
            self.accounts.insert(network.into(), a);
        }
        Ok(self.accounts.get_mut(network).unwrap())
    }
    fn events(&mut self, id: &str, out: Vec<Event>, incoming: Option<&Line>) {
        for event in out {
            match event {
                Event::Wire { peer, text } => {
                    if !chat_crypto::valid_peer(&peer)
                        || !chat_crypto::is_frame(&text)
                        || text.len() > 300
                        || text.contains(['\r', '\n', '\0'])
                    {
                        self.info(id, "Invalid encryption output; transmission blocked");
                        continue;
                    }
                    if self.wire.len() >= 2048 {
                        self.info(
                            id,
                            "Encryption wire queue is full; reconnect to renegotiate",
                        );
                        continue;
                    }
                    self.wire
                        .push_back((id.into(), format!("/msg {peer} {text}")));
                }
                Event::Notice(text) => self.info(id, &text),
                Event::Plain { text, encrypted } => {
                    let source = incoming.map(|l| l.prefix.clone()).unwrap_or_else(|| {
                        self.targets
                            .get(id)
                            .and_then(|t| self.nicks.get(&t.network))
                            .cloned()
                            .unwrap_or_else(|| self.fallback_nick.clone())
                    });
                    let notify = incoming.is_some_and(|l| l.notify);
                    let (source, text) = if let Some(action) = text
                        .strip_prefix("\x01ACTION ")
                        .and_then(|t| t.strip_suffix('\x01'))
                    {
                        (" *".into(), format!("{source} {action}"))
                    } else {
                        (source, text)
                    };
                    let text = if encrypted {
                        format!("[encrypted] {}", super::irc::connection::irc_to_ansi(&text))
                    } else {
                        text
                    };
                    self.emit(BackendEvent::LineAdded {
                        buffer_id: id.into(),
                        line: Line::new(
                            incoming.map(|l| l.id.clone()).unwrap_or_else(|| {
                                format!(
                                    "crypto-echo-{}",
                                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
                                )
                            }),
                            incoming
                                .map(|l| l.timestamp)
                                .unwrap_or_else(chrono::Utc::now),
                            source,
                            text,
                            true,
                            incoming.is_some_and(|l| l.highlight),
                        )
                        .notifying(notify),
                    });
                }
            }
        }
    }
    fn send(&mut self, id: &str, text: &str) {
        if !self.inner.lock().unwrap().is_connected() {
            self.info(id, "Not connected; message was not sent");
            return;
        }
        let Some(mut target) = self.targets.get(id).cloned() else {
            // Until metadata arrives, never route unknown commands or private sends.
            self.info(id, "Buffer metadata is not ready; message was not sent");
            return;
        };
        let mut words = text.splitn(2, char::is_whitespace);
        let command = words.next().unwrap_or("").to_ascii_lowercase();
        let args = words.next().unwrap_or("").trim_start();
        if command == "/otr" || command == "/signal" {
            if !target.private {
                self.info(id, "Open a private conversation before using encryption");
                return;
            }
            let (op, arg) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
            let op = if op.is_empty() { "status" } else { op };
            let arg = if command == "/signal" && op == "start" {
                "signal"
            } else {
                arg.trim()
            };
            if op == "distrust" && arg.is_empty() {
                let network = target.network.clone();
                let peer = chat_crypto::fold(&target.peer);
                self.wire.retain(|(context, wire)| {
                    !(self
                        .targets
                        .get(context)
                        .is_some_and(|t| t.network == network)
                        && wire
                            .split_whitespace()
                            .nth(1)
                            .is_some_and(|nick| chat_crypto::fold(nick) == peer))
                });
            }
            let result = self
                .account(&target.network)
                .and_then(|a| a.control(&target.peer, op, arg, 300));
            match result {
                Ok(out) => self.events(id, out, None),
                Err(e) => self.info(id, &e),
            }
            return;
        }
        let mut body = text.to_string();
        let mut chat = !text.starts_with('/');
        if let Some(rest) = text.strip_prefix("//") {
            body = format!("/{rest}");
            chat = true;
        } else if command == "/me" {
            body = format!("\x01ACTION {args}\x01");
            chat = true;
        } else if matches!(command.as_str(), "/msg" | "/m" | "/query") {
            let (peer, message) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
            if peer.contains(',')
                || (!chat_crypto::valid_peer(peer) && !peer.starts_with(['#', '&', '!', '+']))
            {
                self.info(id, "Send to one valid nickname or channel at a time");
                return;
            }
            if !message.is_empty() {
                target.peer = peer.into();
                target.private = chat_crypto::valid_peer(peer);
                body = message.trim_start().into();
                chat = true;
            }
        }
        if chat && target.private {
            let result = self
                .account(&target.network)
                .and_then(|a| a.send(&target.peer, &body, 300));
            match result {
                Ok(Some(out)) => {
                    self.events(id, out, None);
                    if self
                        .targets
                        .get(id)
                        .is_some_and(|t| t.private && t.peer.eq_ignore_ascii_case(&target.peer))
                    {
                        self.events(
                            id,
                            vec![Event::Plain {
                                text: body,
                                encrypted: true,
                            }],
                            None,
                        );
                    } else {
                        self.info(id, &format!("Encrypted message sent to {}", target.peer));
                    }
                    return;
                }
                Err(e) => {
                    self.info(id, &e);
                    return;
                }
                Ok(None) => {}
            }
        }
        if text.starts_with('/') && !chat {
            let protected = self
                .account(&target.network)
                .map(|a| a.any_protected())
                .unwrap_or(true);
            if protected && !safe_command(&command, args) {
                self.info(id,"Command blocked while this network has protected contacts; use encrypted chat or /otr off explicitly");
                return;
            }
        }
        self.inner.lock().unwrap().send_message(id, text);
    }
    fn history(lines: &mut [Line]) {
        for l in lines {
            if chat_crypto::is_frame(&l.plain_message) {
                *l = Line::new(
                    l.id.clone(),
                    l.timestamp,
                    "=crypto=".into(),
                    "[Encrypted history: ciphertext cannot be replayed]".into(),
                    true,
                    false,
                );
            }
        }
    }
    fn event(&mut self, mut event: BackendEvent) {
        match &mut event {
            BackendEvent::BuffersLoaded(buffers) => {
                for b in buffers {
                    self.target(b);
                    Self::history(Arc::make_mut(&mut b.messages).make_contiguous());
                }
            }
            BackendEvent::BufferOpened(b) => {
                self.target(b);
                Self::history(Arc::make_mut(&mut b.messages).make_contiguous());
            }
            BackendEvent::LinesLoaded { lines, .. } => Self::history(lines),
            BackendEvent::HistoryResults { lines, .. } => {
                for (_, l) in lines {
                    Self::history(std::slice::from_mut(l));
                }
            }
            BackendEvent::ServerStatus { buffer_id, status } => {
                if let Some(t) = self.targets.get(buffer_id) {
                    self.nicks.insert(t.network.clone(), status.nick.clone());
                    if let Some(a) = self.accounts.get_mut(&t.network) {
                        let _ = a.set_nick(&status.nick);
                    }
                }
            }
            BackendEvent::Connected | BackendEvent::Disconnected => {
                self.accounts.clear();
                self.targets.clear();
                self.nicks.clear();
                self.wire.clear();
            }
            BackendEvent::BufferClosed { buffer_id } => {
                self.wire.retain(|(id, _)| id != buffer_id);
                if let Some(t) = self.targets.remove(buffer_id) {
                    // A multiplexed soju/ZNC network disconnects by closing all
                    // its buffers, without disconnecting the parent connection.
                    if !self
                        .targets
                        .values()
                        .any(|other| other.network == t.network)
                    {
                        self.accounts.remove(&t.network);
                        self.nicks.remove(&t.network);
                    }
                }
            }
            BackendEvent::NickRenamed {
                buffer_id,
                old_name,
                nick,
            } => {
                if let Some(t) = self.targets.get(buffer_id).cloned() {
                    if let Ok(a) = self.account(&t.network) {
                        let _ = a.rename(old_name, &nick.name);
                    }
                }
            }
            BackendEvent::LineAdded { buffer_id, line } => {
                if let Some(t) = self.targets.get(buffer_id).cloned() {
                    if t.private && chat_crypto::is_frame(&line.plain_message) {
                        let nick = self.nicks.get(&t.network).unwrap_or(&self.fallback_nick);
                        if line.plain_prefix.eq_ignore_ascii_case(nick)
                            || line.plain_prefix == "you"
                        {
                            return;
                        }
                        if chrono::Utc::now()
                            .signed_duration_since(line.timestamp)
                            .num_seconds()
                            .abs()
                            > 60
                        {
                            self.info(buffer_id, "[Stale encryption frame ignored]");
                            return;
                        }
                        let result = self
                            .account(&t.network)
                            .and_then(|a| a.receive(&t.peer, &line.plain_message, 300));
                        match result {
                            Ok(out) => self.events(buffer_id, out, Some(line)),
                            Err(e) => self.info(buffer_id, &format!("Encryption: {e}")),
                        }
                        return;
                    }
                    if t.private && line.presence.is_none() {
                        let protected = self
                            .account(&t.network)
                            .map(|a| a.protected(&t.peer))
                            .unwrap_or(true);
                        if protected {
                            let text = format!("[unencrypted] {}", line.message);
                            *line = Line::new(
                                line.id.clone(),
                                line.timestamp,
                                line.prefix.clone(),
                                text,
                                line.displayed,
                                line.highlight,
                            )
                            .notifying(line.notify);
                        }
                    }
                }
            }
            _ => {}
        }
        self.emit(event);
    }
    fn poll(&mut self) {
        // Expiry is performed by libotr's poll operation on the same owning worker.
        for a in self.accounts.values_mut() {
            let _ = a.poll();
        }
    }
}
fn safe_command(command: &str, _args: &str) -> bool {
    matches!(
        command,
        "/join"
            | "/part"
            | "/close"
            | "/query"
            | "/whois"
            | "/who"
            | "/names"
            | "/list"
            | "/topic"
            | "/mode"
            | "/kick"
            | "/ban"
            | "/unban"
            | "/away"
            | "/nick"
            | "/quit"
            | "/buffer"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake {
        sent: Arc<Mutex<Vec<(String, String)>>>,
    }
    impl BackendClient for Fake {
        fn connect(&mut self) {}
        fn disconnect(&mut self) {}
        fn is_connected(&self) -> bool {
            true
        }
        fn send_message(&self, id: &str, text: &str) {
            self.sent.lock().unwrap().push((id.into(), text.into()));
        }
        fn fetch_lines(&self, _: &str, _: usize) {}
        fn fetch_nicks(&self, _: &str) {}
        fn mark_read(&self, _: &str) {}
    }
    fn worker(
        root: PathBuf,
    ) -> (
        Worker,
        Arc<Mutex<Vec<(String, String)>>>,
        UnboundedReceiver<BackendEvent>,
    ) {
        let fake = Fake::default();
        let sent = fake.sent.clone();
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut w = Worker {
            inner: Arc::new(Mutex::new(Box::new(fake))),
            events,
            ctx: egui::Context::default(),
            targets: HashMap::new(),
            nicks: HashMap::new(),
            accounts: HashMap::new(),
            root,
            fallback_nick: "alice".into(),
            wire: VecDeque::new(),
            last_wire: Instant::now(),
        };
        w.targets.insert(
            "bob".into(),
            Target {
                network: "net".into(),
                peer: "bob".into(),
                private: true,
            },
        );
        w.targets.insert(
            "#chat".into(),
            Target {
                network: "net".into(),
                peer: "#chat".into(),
                private: false,
            },
        );
        (w, sent, rx)
    }
    #[test]
    fn protected_contacts_block_all_plaintext_send_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut w, sent, _) = worker(tmp.path().into());
        // Even a build without libotr must retain the requirement set by start.
        w.send("bob", "/otr start");
        for text in [
            "secret",
            "/me secret",
            "//secret",
            "/msg bob secret",
            "/m bob secret",
            "/query bob secret",
            "/notice bob secret",
            "/ctcp bob VERSION",
            "/raw PRIVMSG bob :secret",
            "/quote PRIVMSG bob :secret",
            "/PRIVMSG bob :secret",
            "/msg bob,carol secret",
            "/msg #chat,bob secret",
        ] {
            w.send("bob", text);
        }
        for text in [
            "/msg bob secret",
            "/query bob secret",
            "/quote PRIVMSG bob :secret",
        ] {
            w.send("#chat", text);
        }
        assert!(sent.lock().unwrap().is_empty());
        w.send("#chat", "ordinary channel chat");
        w.send("bob", "/whois bob");
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
    #[test]
    fn distrust_cancels_only_the_contacts_pending_frames_on_that_network() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut w, _, _) = worker(tmp.path().into());
        w.targets.insert(
            "other/bob".into(),
            Target {
                network: "other".into(),
                peer: "bob".into(),
                private: true,
            },
        );
        w.events(
            "bob",
            vec![Event::Wire {
                peer: "bob".into(),
                text: "?OTRv3?".into(),
            }],
            None,
        );
        w.events(
            "#chat",
            vec![Event::Wire {
                peer: "carol".into(),
                text: "?OTRv3?".into(),
            }],
            None,
        );
        w.events(
            "other/bob",
            vec![Event::Wire {
                peer: "bob".into(),
                text: "?OTRv3?".into(),
            }],
            None,
        );
        w.send("bob", "/otr distrust");
        assert_eq!(w.wire.len(), 2);
        assert!(w.wire.iter().any(|(id, _)| id == "other/bob"));
        assert!(w.wire.iter().any(|(_, text)| text == "/msg carol ?OTRv3?"));
    }

    #[test]
    fn stale_history_never_enters_a_live_session() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut w, sent, mut rx) = worker(tmp.path().into());
        let mut line = Line::new(
            "old".into(),
            chrono::Utc::now() - chrono::Duration::minutes(5),
            "bob".into(),
            "?OTRv3?".into(),
            true,
            true,
        );
        w.event(BackendEvent::LineAdded {
            buffer_id: "bob".into(),
            line: line.clone(),
        });
        assert!(w.accounts.is_empty());
        assert!(w.wire.is_empty());
        assert!(sent.lock().unwrap().is_empty());
        while rx.try_recv().is_ok() {}
        line.timestamp = chrono::Utc::now();
        let mut lines = vec![line];
        Worker::history(&mut lines);
        assert!(lines[0].plain_message.contains("cannot be replayed"));
    }
    #[test]
    fn a_multiplexed_network_disconnect_discards_pending_frames_and_releases_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut w, _, _) = worker(tmp.path().into());
        w.send("bob", "/otr start");
        w.event(BackendEvent::BufferClosed {
            buffer_id: "bob".into(),
        });
        assert!(w.wire.is_empty());
        assert!(!w.accounts.is_empty()); // The network's channel is still open.
        w.event(BackendEvent::BufferClosed {
            buffer_id: "#chat".into(),
        });
        assert!(w.accounts.is_empty());
        let a = w.account("net").unwrap();
        assert!(a.protected("bob"));
        assert!(a.send("bob", "must renegotiate", 300).is_err());
    }
}

impl BackendClient for EncryptedClient {
    fn connect(&mut self) {
        self.inner.lock().unwrap().connect()
    }
    fn disconnect(&mut self) {
        self.inner.lock().unwrap().disconnect()
    }
    fn fetch_lines(&self, buffer_id: &str, count: usize) {
        self.inner.lock().unwrap().fetch_lines(buffer_id, count)
    }
    fn fetch_nicks(&self, buffer_id: &str) {
        self.inner.lock().unwrap().fetch_nicks(buffer_id)
    }
    fn mark_read(&self, buffer_id: &str) {
        self.inner.lock().unwrap().mark_read(buffer_id)
    }
    fn is_connected(&self) -> bool {
        self.inner.lock().unwrap().is_connected()
    }
    fn refresh_buffer(&self, _buffer_id: &str) {
        self.inner.lock().unwrap().refresh_buffer(_buffer_id)
    }
    fn fetch_version(&self) {
        self.inner.lock().unwrap().fetch_version()
    }
    fn fetch_buffer_list(&self) {
        self.inner.lock().unwrap().fetch_buffer_list()
    }
    fn fetch_hotlist(&self) {
        self.inner.lock().unwrap().fetch_hotlist()
    }
    fn poll_hotlist(&self) {
        self.inner.lock().unwrap().poll_hotlist()
    }
    fn sync_subscriptions(&self) {
        self.inner.lock().unwrap().sync_subscriptions()
    }
    fn fetch_lines_before(&self, _buffer_id: &str, _before_ts: &str) {
        self.inner
            .lock()
            .unwrap()
            .fetch_lines_before(_buffer_id, _before_ts)
    }
    fn supports_search(&self) -> bool {
        self.inner.lock().unwrap().supports_search()
    }
    fn search(&self, _buffer_id: &str, _text: &str, _request: &str) {
        self.inner
            .lock()
            .unwrap()
            .search(_buffer_id, _text, _request)
    }
    fn fetch_context(&self, _buffer_id: &str, _timestamp: &str, _request: &str) {
        self.inner
            .lock()
            .unwrap()
            .fetch_context(_buffer_id, _timestamp, _request)
    }
    fn supports_completion(&self) -> bool {
        self.inner.lock().unwrap().supports_completion()
    }
    fn complete(&self, _buffer_id: &str, _text: &str, _position: usize, _tag: &str) {
        self.inner
            .lock()
            .unwrap()
            .complete(_buffer_id, _text, _position, _tag)
    }
    fn is_znc(&self) -> bool {
        self.inner.lock().unwrap().is_znc()
    }
    fn znc_networks(&self) -> Vec<ZncNetwork> {
        self.inner.lock().unwrap().znc_networks()
    }
    fn znc_command(&self, _module: &str, _text: &str) {
        self.inner.lock().unwrap().znc_command(_module, _text)
    }
    fn supports_channel_list(&self) -> bool {
        self.inner.lock().unwrap().supports_channel_list()
    }
    fn list_channels(&self, _buffer_id: &str, _min_users: u32) {
        self.inner
            .lock()
            .unwrap()
            .list_channels(_buffer_id, _min_users)
    }
    fn detects_oper(&self) -> bool {
        self.inner.lock().unwrap().detects_oper()
    }
    fn send_message(&self, id: &str, text: &str) {
        self.enqueue(Command::Send(id.into(), text.into()));
    }
    fn send_typing(&self, id: &str, state: TypingState) {
        self.enqueue(Command::Typing(id.into(), state));
    }
}
