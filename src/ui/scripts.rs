//! WeeChat's script manager (`/script`) shown as a table.
//!
//! It works like the fset panel. While the panel is open the app sets
//! `script.look.columns` to a template of raw, separator-delimited fields, so each
//! line of the buffer reads back as one script with all its details. The user's own
//! columns are read first (through WeeChat's completion of `/set`) and put back once
//! the panel has been closed for a while.
//!
//! Actions name the script (`/script load go.py`). Moving WeeChat's cursor to it
//! would let a list that changes underneath send the action to another script.

use std::collections::{BTreeSet, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use egui::text::LayoutJob;
use egui::{Align2, Color32, FontFamily, FontId, Rect, RichText, ScrollArea, Sense, Stroke, TextEdit, TextFormat};
use regex::Regex;
use crate::relay::models::Line;
use crate::ui::app::WeeChatApp;
use crate::ui::fset::FsetColors;
use crate::ui::icons;

/// Full name of the script manager's buffer.
pub const SCRIPT_BUFFER: &str = "script.scripts";

/// Whether a buffer's full name (`{connection}/{weechat name}`) is the script manager's.
pub fn is_script_buffer(full_name: &str) -> bool {
    full_name.rsplit_once('/').map_or(full_name, |(_, name)| name) == SCRIPT_BUFFER
}

/// Separates the fields of the panel's columns (U+241E, never in a script's details).
const SEP: char = '\u{241E}';
/// Starts each line in the panel's columns.
const MARKER: &str = "\u{241E}wrs\u{241E}";
/// The columns, in order: name, file, language, status, loaded version, version,
/// author, license, tags, requirements, lowest and highest WeeChat, description.
/// The description goes last, so a separator in it would only cut it short.
const FIELDS: &[&str] = &["%N", "%n", "%l", "%s", "%V", "%v", "%a", "%L", "%t", "%r", "%w", "%W", "%d"];

const COLUMNS_OPTION: &str = "script.look.columns";

/// Template for `script.look.columns`.
pub fn machine_columns() -> &'static str {
    static FORMAT: OnceLock<String> = OnceLock::new();
    FORMAT.get_or_init(|| format!("{MARKER}{}", FIELDS.join(&SEP.to_string())))
}

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Script {
    pub name: String,
    /// Name with its extension (`go.py`), which `/script` commands take.
    pub file: String,
    pub language: String,
    pub popular: bool,
    pub installed: bool,
    pub autoload: bool,
    pub held: bool,
    pub running: bool,
    /// The catalogue has a newer version than the one installed.
    pub obsolete: bool,
    /// Installed, and unknown to the catalogue.
    pub unknown: bool,
    pub version_loaded: String,
    pub version: String,
    pub author: String,
    pub license: String,
    pub tags: String,
    pub requirements: String,
    pub min_weechat: String,
    pub max_weechat: String,
    pub description: String,
}

impl Script {
    /// The parts of a script an action changes, to tell when WeeChat has carried it out.
    fn state(&self) -> (bool, bool, bool, bool, bool, String) {
        (self.installed, self.autoload, self.held, self.running, self.obsolete, self.version_loaded.clone())
    }

    fn matches(&self, words: &[String]) -> bool {
        words.iter().all(|w| {
            [&self.file, &self.description, &self.tags, &self.author, &self.language]
                .iter()
                .any(|field| field.to_lowercase().contains(w.as_str()))
        })
    }
}

/// One line of the buffer in the panel's columns, as plain text.
pub fn parse_line(plain: &str) -> Option<Script> {
    let rest = &plain[plain.find(MARKER)? + MARKER.len()..];
    let f: Vec<&str> = rest.splitn(FIELDS.len(), SEP).map(str::trim).collect();
    if f.len() < FIELDS.len() || f[1].is_empty() {
        return None;
    }
    // The status column has one letter per flag. The letters are the same in every
    // language, so each one is looked for anywhere in the column.
    let status = f[3];
    Some(Script {
        name: f[0].to_string(),
        file: f[1].to_string(),
        language: f[2].to_string(),
        popular: status.contains('*'),
        installed: status.contains('i'),
        autoload: status.contains('a'),
        held: status.contains('H'),
        running: status.contains('r'),
        obsolete: status.contains('N'),
        unknown: status.contains('?'),
        version_loaded: f[4].to_string(),
        version: f[5].to_string(),
        author: f[6].to_string(),
        license: f[7].to_string(),
        tags: f[8].to_string(),
        requirements: f[9].to_string(),
        min_weechat: f[10].to_string(),
        max_weechat: f[11].to_string(),
        description: f[12].to_string(),
    })
}

/// Scripts in the buffer, in WeeChat's order (installed, then popular, then by name).
pub fn parse_buffer(lines: &VecDeque<Line>) -> Vec<Script> {
    lines.iter().filter_map(|l| parse_line(&l.plain_message)).collect()
}

/// Scripts shown and in the catalogue, from the title's "12/325". The words around
/// the numbers are translated, the numbers aren't. WeeChat's details view has none.
pub fn list_count(title: &str) -> Option<(usize, usize)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:^|\D)(\d+)/(\d+)(?:\D|$)").unwrap());
    let caps = re.captures(title)?;
    Some((caps[1].parse().ok()?, caps[2].parse().ok()?))
}

/// The user's columns to put back, read from the first item WeeChat completes for
/// `/set script.look.columns `. That item is the value already quoted, so it goes
/// straight after `/set`. None means the default, which is also what a template of
/// ours gets when a session ended without putting the user's back.
pub fn saved_columns(completed: &str) -> Option<String> {
    if completed.contains(MARKER) || completed.is_empty() {
        return None;
    }
    Some(if completed.starts_with('"') { completed.to_string() } else { format!("\"{completed}\"") })
}

fn restore_command(saved: &Option<String>) -> String {
    match saved {
        Some(value) => format!("/mute /set {COLUMNS_OPTION} {value}"),
        None => format!("/mute /unset {COLUMNS_OPTION}"),
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub enum ScriptSession {
    #[default]
    Idle,
    /// The panel's columns are in use. `saved` is None (the default) until the user's
    /// value is read (`known`).
    Active {
        buffer_id: String,
        conn: String,
        saved: Option<String>,
        known: bool,
        /// When the user switched away. The columns are put back after `RESTORE_AFTER`.
        left_at: Option<Instant>,
    },
}

/// How long the panel's columns stay after leaving the buffer, so coming back doesn't
/// make WeeChat redraw every line twice more.
const RESTORE_AFTER: Duration = Duration::from_secs(120);

/// While WeeChat redraws the list (a clear, then a line at a time) a shrinking list
/// is held back until the buffer has been quiet this long.
const REDRAW_SETTLE: Duration = Duration::from_millis(300);

/// An action waits this long for WeeChat to show its effect before the buttons come
/// back anyway. A download can take a while, and a refused action changes nothing.
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);

const QUERY_COLUMNS: &str = "script:columns";
const QUERY_DOWNLOADS: &str = "script:downloads";

/// Plugins whose messages in the core buffer are about scripts.
const FEEDBACK_PREFIXES: &[&str] = &[
    "script:", "python:", "perl:", "ruby:", "lua:", "tcl:", "guile:", "javascript:", "php:",
];

struct PendingRestore {
    conn: String,
    buffer_id: String,
    saved: Option<String>,
}

struct ParsedCache {
    buffer_id: String,
    revision: u64,
    len: usize,
    scripts: Vec<Script>,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Show {
    #[default]
    All,
    Installed,
    Loaded,
    Updates,
    Popular,
}

/// An action that needs a yes first.
#[derive(Clone)]
enum Confirm {
    Install { file: String, update: bool },
    Remove { file: String },
}

/// An action sent to WeeChat and not yet seen in the list.
struct Busy {
    file: String,
    before: (bool, bool, bool, bool, bool, String),
    at: Instant,
}

#[derive(Default)]
pub struct ScriptState {
    pub session: ScriptSession,
    pending_restore: Option<PendingRestore>,
    /// Bumped whenever the relay touches the script buffer, which invalidates the parse cache.
    pub revision: u64,
    cache: Option<ParsedCache>,
    seen_revision: u64,
    changed_at: Option<Instant>,
    filter: String,
    show: Show,
    language: Option<String>,
    /// Selected script's file name, shown in the details pane.
    selected: Option<String>,
    confirm: Option<Confirm>,
    busy: Option<Busy>,
    /// The core buffer's newest line id when the last action was sent. WeeChat's
    /// replies are the script lines after it.
    feedback_after: Option<(String, i64)>,
    /// Set when `/script` was typed on a connection whose download setting is still
    /// to be read. Holds the connection and the buffer the command was typed in.
    check_downloads: Option<(String, String, Instant)>,
    /// Downloads are off on this connection, so the user is asked about turning them on.
    downloads_prompt: Option<(String, String)>,
}

impl ScriptState {
    /// Parsed scripts of the buffer, parsed again only when it changed.
    fn scripts(&mut self, ctx: &egui::Context, buffer_id: &str, lines: &VecDeque<Line>) -> &[Script] {
        if self.seen_revision != self.revision {
            self.seen_revision = self.revision;
            self.changed_at = Some(Instant::now());
        }
        let fresh = self.cache.as_ref().is_some_and(|c| {
            c.buffer_id == buffer_id && c.revision == self.revision && c.len == lines.len()
        });
        if !fresh {
            let scripts = parse_buffer(lines);
            let shrinking = self.cache.as_ref()
                .is_some_and(|c| c.buffer_id == buffer_id && scripts.len() < c.scripts.len());
            let busy = self.changed_at.is_some_and(|at| at.elapsed() < REDRAW_SETTLE);
            if shrinking && busy {
                // WeeChat is mid-redraw. Keep the current rows and look again once it settles.
                ctx.request_repaint_after(REDRAW_SETTLE);
                return &self.cache.as_ref().unwrap().scripts;
            }
            self.cache = Some(ParsedCache {
                buffer_id: buffer_id.to_string(),
                revision: self.revision,
                len: lines.len(),
                scripts,
            });
        }
        &self.cache.as_ref().unwrap().scripts
    }
}

// ---------------------------------------------------------------------------
// Session: switching the columns while the panel is open
// ---------------------------------------------------------------------------

impl WeeChatApp {
    /// Whether the selected buffer is shown as the script panel.
    pub(crate) fn shows_script_panel(&self) -> bool {
        matches!(&self.script_state.session, ScriptSession::Active { buffer_id, .. }
            if self.selected_buffer_id.as_deref() == Some(buffer_id.as_str()))
    }

    /// Switch to the panel's columns while a script buffer is shown on a WeeChat
    /// connection, and put the user's back once it no longer is.
    pub(crate) fn update_script_session(&mut self, ctx: &egui::Context) {
        self.check_script_downloads();

        let closing = ctx.input(|i| i.viewport().close_requested());
        let want = self.selected_buffer_id.clone()
            .filter(|_| !closing)
            .filter(|id| self.buffer_by_id(id).is_some_and(|b| is_script_buffer(&b.full_name)))
            .and_then(|id| {
                let conn = self.connections.iter().find(|c| id.starts_with(&format!("{}/", c.prefix)))?;
                (conn.client.supports_completion() && conn.client.is_connected())
                    .then(|| (id.clone(), conn.prefix.clone()))
            });

        if let ScriptSession::Active { buffer_id, conn, .. } = &self.script_state.session {
            let here = want.as_ref().is_some_and(|(id, _)| id == buffer_id);
            let still_open = self.buffer_by_id(buffer_id).is_some()
                && self.connections.iter().any(|c| &c.prefix == conn && c.client.is_connected());
            // Showing another connection's script buffer needs the columns there instead.
            let other = want.is_some() && !here;
            if let ScriptSession::Active { left_at, .. } = &mut self.script_state.session {
                if here {
                    *left_at = None;
                } else {
                    let left = *left_at.get_or_insert_with(Instant::now);
                    if closing || !still_open || other || left.elapsed() >= RESTORE_AFTER {
                        if let ScriptSession::Active { buffer_id, conn, saved, .. } = std::mem::take(&mut self.script_state.session) {
                            self.script_state.pending_restore = Some(PendingRestore { conn, buffer_id, saved });
                        }
                    } else {
                        ctx.request_repaint_after(RESTORE_AFTER.saturating_sub(left.elapsed()));
                    }
                }
            }
        }

        if let Some(restore) = self.script_state.pending_restore.take() {
            if !self.send_conn_commands(&restore.conn, &restore.buffer_id, &[restore_command(&restore.saved)]) {
                // Not connected. Try again once it is.
                self.script_state.pending_restore = Some(restore);
            }
        }

        match &mut self.script_state.session {
            ScriptSession::Idle => {
                let Some((buffer_id, conn)) = want else { return };
                self.completion_replies.remove(&format!("{conn}|{QUERY_COLUMNS}"));
                let Some((client, raw_id)) = self.client_for_buffer(&buffer_id) else { return };
                // WeeChat answers requests in order. The completion reports the columns
                // from before the switch, and the lines come back in the new ones.
                let text = format!("/set {COLUMNS_OPTION} ");
                client.complete(&raw_id, &text, text.chars().count(), QUERY_COLUMNS);
                client.send_message(&raw_id, &format!("/mute /set {COLUMNS_OPTION} \"{}\"", machine_columns()));
                client.fetch_lines(&raw_id, crate::ui::app::MAX_STORED_LINES);
                self.script_state.session = ScriptSession::Active { buffer_id, conn, saved: None, known: false, left_at: None };
            }
            ScriptSession::Active { conn, saved, known: known @ false, .. } => {
                let key = format!("{conn}|{QUERY_COLUMNS}");
                if let Some(reply) = self.completion_replies.remove(&key) {
                    // A failed read keeps the default for the restore.
                    if let (true, Some(value)) = (reply.ok, reply.list.first()) {
                        *saved = saved_columns(value);
                    }
                    *known = true;
                }
            }
            _ => {}
        }
    }

    /// Put the user's columns back right away, as the app quits. True if anything was sent.
    pub(crate) fn restore_script_columns_now(&mut self) -> bool {
        let restore = match std::mem::take(&mut self.script_state.session) {
            ScriptSession::Active { buffer_id, conn, saved, .. } => Some(PendingRestore { conn, buffer_id, saved }),
            ScriptSession::Idle => self.script_state.pending_restore.take(),
        };
        restore.is_some_and(|r| self.send_conn_commands(&r.conn, &r.buffer_id, &[restore_command(&r.saved)]))
    }

    /// `/script` was typed: show the buffer, and find out whether downloads are on.
    /// With them off WeeChat opens no buffer and only prints a hint in the core buffer.
    pub(crate) fn opened_script_manager(&mut self, buffer_id: &str) {
        let prefix = buffer_id.split('/').next().unwrap_or("").to_string();
        let existing = self.buffers.iter()
            .find(|b| b.id.starts_with(&format!("{prefix}/")) && is_script_buffer(&b.full_name))
            .map(|b| b.id.clone());
        if let Some(id) = existing {
            self.select_buffer(id);
            return;
        }
        self.pending_buffer_switch = Some(SCRIPT_BUFFER.to_string());
        self.completion_replies.remove(&format!("{prefix}|{QUERY_DOWNLOADS}"));
        let Some((client, raw_id)) = self.client_for_buffer(buffer_id).filter(|(c, _)| c.supports_completion()) else { return };
        let text = "/set script.scripts.download_enabled ";
        client.complete(&raw_id, text, text.chars().count(), QUERY_DOWNLOADS);
        self.script_state.check_downloads = Some((prefix, buffer_id.to_string(), Instant::now()));
    }

    fn check_script_downloads(&mut self) {
        let Some((conn, buffer_id, at)) = self.script_state.check_downloads.clone() else { return };
        let key = format!("{conn}|{QUERY_DOWNLOADS}");
        let Some(reply) = self.completion_replies.remove(&key) else {
            if at.elapsed() > Duration::from_secs(10) {
                self.script_state.check_downloads = None;
            }
            return;
        };
        self.script_state.check_downloads = None;
        // A boolean's completion lists its current value first.
        let off = reply.ok && reply.list.first().is_some_and(|v| v == "off");
        let opened = self.buffers.iter().any(|b| b.id.starts_with(&format!("{conn}/")) && is_script_buffer(&b.full_name));
        if off && !opened {
            self.script_state.downloads_prompt = Some((conn, buffer_id));
        }
    }

    /// The question about turning on script downloads.
    pub(crate) fn show_script_downloads_prompt(&mut self, ctx: &egui::Context) {
        let Some((_, buffer_id)) = self.script_state.downloads_prompt.clone() else { return };
        let mut enable = false;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("script_downloads")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new("Script downloads are off").strong());
            ui.add_space(6.0);
            ui.label("WeeChat lists scripts from the catalogue on weechat.org, and this WeeChat has downloads turned off, as it does out of the box.");
            ui.add_space(4.0);
            ui.label("Turning them on lets WeeChat fetch the catalogue now and the scripts you choose to install later. It's a WeeChat setting, so every client of this WeeChat gets it.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                enable = ui.button("Turn on downloads").clicked();
                close = ui.button("Not now").clicked();
            });
        });
        if enable {
            self.script_state.downloads_prompt = None;
            if let Some((client, raw_id)) = self.client_for_buffer(&buffer_id) {
                client.send_message(&raw_id, "/script enable");
                client.send_message(&raw_id, "/script");
                client.fetch_buffer_list();
            }
            self.pending_buffer_switch = Some(SCRIPT_BUFFER.to_string());
        } else if close || modal.should_close() {
            self.script_state.downloads_prompt = None;
        }
    }

    /// WeeChat's replies to the last action, which are the script plugins' lines in
    /// the core buffer since it was sent.
    fn script_feedback(&self, conn: &str) -> Vec<String> {
        let Some((fb_conn, after)) = &self.script_state.feedback_after else { return Vec::new() };
        if fb_conn != conn {
            return Vec::new();
        }
        let Some(core) = self.core_buffer(conn) else { return Vec::new() };
        core.messages.iter()
            .filter(|l| l.id.parse::<i64>().is_ok_and(|id| id > *after))
            .map(|l| l.plain_message.trim())
            .filter(|m| FEEDBACK_PREFIXES.iter().any(|p| m.starts_with(p)))
            .map(str::to_string)
            .collect()
    }

    fn core_buffer(&self, conn: &str) -> Option<&crate::relay::models::Buffer> {
        let prefix = format!("{conn}/");
        self.buffers.iter().find(|b| b.id.starts_with(&prefix) && b.full_name.ends_with("/core.weechat"))
    }

    /// Show the panel for the selected script buffer.
    pub(crate) fn draw_script_panel(&mut self, ui: &mut egui::Ui, buffer_id: &str, colors: &FsetColors) {
        let Some(buffer) = self.buffer_by_id(buffer_id) else { return };
        let lines = buffer.messages.clone();
        let title = buffer.topic.clone();
        let conn = buffer_id.split('/').next().unwrap_or("").to_string();
        let feedback = self.script_feedback(&conn);
        let commands = show_script_panel(ui, buffer_id, &lines, &title, &mut self.script_state, self.font_size, colors, &feedback);
        if commands.is_empty() {
            return;
        }
        let newest = self.core_buffer(&conn)
            .and_then(|b| b.messages.back())
            .and_then(|l| l.id.parse::<i64>().ok())
            .unwrap_or(i64::MIN);
        self.script_state.feedback_after = Some((conn, newest));
        if let Some((client, raw_id)) = self.client_for_buffer(buffer_id) {
            for command in &commands {
                client.send_message(&raw_id, command);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Panel renderer
// ---------------------------------------------------------------------------

const GREEN: Color32 = Color32::from_rgb(90, 180, 110);
const ORANGE: Color32 = Color32::from_rgb(230, 150, 50);

/// Render the panel. Returns the commands to send to the script buffer.
#[allow(clippy::too_many_arguments)]
pub fn show_script_panel(
    ui: &mut egui::Ui,
    buffer_id: &str,
    lines: &VecDeque<Line>,
    title: &str,
    state: &mut ScriptState,
    font_size: f32,
    colors: &FsetColors,
    feedback: &[String],
) -> Vec<String> {
    let mut commands = Vec::new();
    let plain_title: String = crate::ui::ansi::ANSIParser::parse(title).iter().map(|s| s.text.as_str()).collect();
    let font_id = FontId::new(font_size, crate::ui::fonts::chat_family());
    let small_id = FontId::new((font_size - 2.0).max(10.0), FontFamily::Proportional);
    let row_height = font_size + 10.0;
    let side = 16.0;

    // WeeChat's own details view, opened by "View source" here or by another client.
    // Its lines are shown as they are, with a way back to the list.
    if list_count(&plain_title).is_none() && !lines.is_empty() && !lines.iter().any(|l| l.plain_message.contains(MARKER)) {
        egui::Frame::NONE.inner_margin(egui::Margin { left: 16, right: 16, top: 8, bottom: 4 }).show(ui, |ui| {
            if ui.button(format!("{} Back to the list", icons::ARROW_U_UP_LEFT)).clicked() {
                commands.push("/script show".to_string());
            }
        });
        ScrollArea::both().id_salt("script_details").auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::NONE.inner_margin(egui::Margin::symmetric(16, 4)).show(ui, |ui| {
                for line in lines {
                    ui.label(RichText::new(&line.plain_message).font(font_id.clone()).color(colors.text));
                }
            });
        });
        return commands;
    }

    if let Some(busy) = &state.busy {
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        if busy.at.elapsed() > ACTION_TIMEOUT {
            state.busy = None;
        }
    }

    let all = state.scripts(ui.ctx(), buffer_id, lines).to_vec();
    if let Some(busy) = &state.busy {
        let done = all.iter().find(|s| s.file == busy.file).is_none_or(|s| s.state() != busy.before);
        if done {
            state.busy = None;
        }
    }
    let languages: BTreeSet<String> = all.iter().map(|s| s.language.clone()).filter(|l| !l.is_empty()).collect();

    // -----------------------------------------------------------------------
    // Toolbar: filter, what to show, language, catalogue refresh
    // -----------------------------------------------------------------------
    egui::Frame::NONE.inner_margin(egui::Margin { left: 16, right: 16, top: 8, bottom: 4 }).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(icons::MAGNIFYING_GLASS).color(colors.muted));
            ui.add(TextEdit::singleline(&mut state.filter)
                .hint_text("Filter: name, description, tag, author")
                .desired_width((ui.available_width() * 0.35).clamp(160.0, 360.0)));
            ui.add_space(6.0);
            for (show, label, hint) in [
                (Show::All, "All", "Every script in the catalogue"),
                (Show::Installed, "Installed", "Scripts on your WeeChat"),
                (Show::Loaded, "Loaded", "Scripts running now"),
                (Show::Updates, "Updates", "Installed scripts with a newer version in the catalogue"),
                (Show::Popular, "Popular", "Scripts weechat.org marks as popular"),
            ] {
                if ui.selectable_label(state.show == show, RichText::new(label).small()).on_hover_text(hint).clicked() {
                    state.show = show;
                }
            }
            egui::ComboBox::from_id_salt("script_language")
                .selected_text(RichText::new(state.language.as_deref().unwrap_or("All languages")).small())
                .show_ui(ui, |ui| {
                    if ui.selectable_label(state.language.is_none(), "All languages").clicked() {
                        state.language = None;
                    }
                    for language in &languages {
                        if ui.selectable_label(state.language.as_deref() == Some(language.as_str()), language).clicked() {
                            state.language = Some(language.clone());
                        }
                    }
                });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(RichText::new(format!("{} Refresh catalogue", icons::ARROW_COUNTER_CLOCKWISE)).small())
                    .on_hover_text("Download the script list from weechat.org again")
                    .clicked()
                {
                    commands.push("/script update".to_string());
                }
            });
        });
    });

    let words: Vec<String> = state.filter.split_whitespace().map(str::to_lowercase).collect();
    let scripts: Vec<&Script> = all.iter()
        .filter(|s| match state.show {
            Show::All => true,
            Show::Installed => s.installed,
            Show::Loaded => s.running,
            Show::Updates => s.obsolete,
            Show::Popular => s.popular,
        })
        .filter(|s| state.language.as_ref().is_none_or(|l| *l == s.language))
        .filter(|s| s.matches(&words))
        .collect();

    let selected = state.selected.as_ref().and_then(|f| all.iter().find(|s| &s.file == f)).cloned();
    let details_height = if selected.is_some() { font_size * 6.0 + 96.0 } else { 0.0 };
    let table_height = (ui.available_height() - details_height).max(row_height * 3.0);

    let avail = (ui.available_width() - side * 2.0).max(420.0);
    let col_status = 92.0;
    let col_name = (avail * 0.22).clamp(130.0, 240.0);
    let col_version = 110.0;
    let col_language = 80.0;
    let col_description = (avail - col_status - col_name - col_version - col_language - 30.0).max(120.0);

    // Header
    {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::hover());
        let mut x = rect.left() + side + 6.0;
        for (label, width) in [("Status", col_status), ("Script", col_name), ("Version", col_version), ("Language", col_language), ("Description", col_description)] {
            ui.painter().text(egui::pos2(x, rect.center().y), Align2::LEFT_CENTER, label, small_id.clone(), colors.muted);
            x += width + 6.0;
        }
        ui.painter().hline(rect.x_range().shrink(side), rect.bottom(), Stroke::new(1.0, colors.border));

        let installed = all.iter().filter(|s| s.installed).count();
        let updates = all.iter().filter(|s| s.obsolete).count();
        let mut counts = LayoutJob::default();
        let fmt = |color| TextFormat::simple(small_id.clone(), color);
        let total = all.len();
        let shown = if scripts.len() == total { format!("{total} scripts") } else { format!("{} of {total} scripts", scripts.len()) };
        counts.append(&shown, 0.0, fmt(colors.muted));
        if installed > 0 {
            counts.append(&format!(" · {installed} installed"), 0.0, fmt(colors.muted));
        }
        if updates > 0 {
            counts.append(" · ", 0.0, fmt(colors.muted));
            counts.append(&format!("{updates} to update"), 0.0, fmt(ORANGE));
        }
        let galley = ui.painter().layout_job(counts);
        let pos = egui::pos2(rect.right() - side - galley.size().x, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(pos, galley, colors.muted);
    }

    if scripts.is_empty() {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            let text = if all.is_empty() { "Loading scripts…" } else { "No scripts match" };
            ui.label(RichText::new(text).color(colors.muted));
        });
    } else {
        ScrollArea::vertical()
            .id_salt("script_table")
            .auto_shrink([false, false])
            .max_height(table_height)
            .show_rows(ui, row_height, scripts.len(), |ui, range| {
                for script in &scripts[range] {
                    let (row_rect, row_resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::click());
                    let is_selected = state.selected.as_deref() == Some(script.file.as_str());
                    let inner = row_rect.shrink2(egui::vec2(side, 0.0));
                    if is_selected {
                        ui.painter().rect_filled(inner, 4.0, colors.accent.gamma_multiply(0.16));
                    } else if row_resp.hovered() {
                        ui.painter().rect_filled(inner, 4.0, colors.text.gamma_multiply(0.05));
                    }
                    if row_resp.clicked() {
                        state.selected = if is_selected { None } else { Some(script.file.clone()) };
                    }

                    let mut x = inner.left() + 6.0;
                    let mut cell = |width: f32| {
                        let r = Rect::from_min_size(egui::pos2(x, row_rect.top()), egui::vec2(width, row_height));
                        x += width + 6.0;
                        r
                    };
                    let status_rect = cell(col_status);
                    let name_rect = cell(col_name);
                    let version_rect = cell(col_version);
                    let language_rect = cell(col_language);
                    let description_rect = cell(col_description);

                    let (status, status_color) = status_label(script, colors);
                    paint_text(ui, status_rect, status, small_id.clone(), status_color);
                    let name = if script.popular { format!("{} ★", script.file) } else { script.file.clone() };
                    paint_text(ui, name_rect, &name, font_id.clone(), if script.installed { colors.text } else { colors.text.gamma_multiply(0.8) });
                    paint_text(ui, version_rect, &version_text(script), small_id.clone(), if script.obsolete { ORANGE } else { colors.muted });
                    paint_text(ui, language_rect, &script.language, small_id.clone(), colors.muted);
                    paint_text(ui, description_rect, &script.description, small_id.clone(), colors.muted);
                }
            });
    }

    if let Some(script) = selected {
        details_pane(ui, &script, state, &font_id, colors, feedback, &mut commands);
    }

    if let Some(confirm) = state.confirm.clone() {
        let (title, text, button, file, command) = match &confirm {
            Confirm::Install { file, update: false } => (
                format!("Install {file}?"),
                "WeeChat downloads the script from weechat.org to your WeeChat's machine. Depending on its autoload setting, the script may start right away.",
                "Install",
                file.clone(),
                format!("/script install {file}"),
            ),
            Confirm::Install { file, update: true } => (
                format!("Update {file}?"),
                "WeeChat downloads the catalogue's copy and replaces the installed file, local edits included. A loaded script is reloaded.",
                "Update",
                file.clone(),
                format!("/script install {file}"),
            ),
            Confirm::Remove { file } => (
                format!("Remove {file}?"),
                "WeeChat unloads the script and deletes its file from your WeeChat's machine.",
                "Remove",
                file.clone(),
                format!("/script remove {file}"),
            ),
        };
        let mut yes = false;
        let mut no = false;
        let modal = egui::Modal::new(egui::Id::unique("script_confirm")).show(ui.ctx(), |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new(title).strong());
            ui.add_space(6.0);
            ui.label(text);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                yes = ui.button(button).clicked();
                no = ui.button("Cancel").clicked();
            });
        });
        if yes {
            state.confirm = None;
            start_action(state, &all, &file);
            commands.push(command);
        } else if no || modal.should_close() {
            state.confirm = None;
        }
    }

    commands
}

/// The status column shows the one state that matters most.
fn status_label(script: &Script, colors: &FsetColors) -> (&'static str, Color32) {
    if script.obsolete {
        ("update", ORANGE)
    } else if script.running {
        ("loaded", GREEN)
    } else if script.held {
        ("held", colors.muted)
    } else if script.unknown {
        ("not in catalogue", colors.muted)
    } else if script.installed {
        ("installed", colors.accent)
    } else {
        ("", colors.muted)
    }
}

/// "3.1 → 3.2" while a newer version waits, else the one version that matters.
fn version_text(script: &Script) -> String {
    match (script.version_loaded.as_str(), script.version.as_str()) {
        (loaded, latest) if !loaded.is_empty() && !latest.is_empty() && loaded != latest => format!("{loaded} → {latest}"),
        (loaded, _) if !loaded.is_empty() => loaded.to_string(),
        (_, latest) => latest.to_string(),
    }
}

/// Remember the script's state before an action, to see when it took effect.
fn start_action(state: &mut ScriptState, all: &[Script], file: &str) {
    if let Some(script) = all.iter().find(|s| s.file == file) {
        state.busy = Some(Busy { file: file.to_string(), before: script.state(), at: Instant::now() });
    }
}

fn details_pane(
    ui: &mut egui::Ui,
    script: &Script,
    state: &mut ScriptState,
    font_id: &FontId,
    colors: &FsetColors,
    feedback: &[String],
    commands: &mut Vec<String>,
) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().hline(rect.x_range().shrink(16.0), rect.top(), Stroke::new(1.0, colors.border));
    let busy = state.busy.as_ref().is_some_and(|b| b.file == script.file);
    egui::Frame::NONE.inner_margin(egui::Margin { left: 16, right: 16, top: 8, bottom: 8 }).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&script.file).font(font_id.clone()).strong().color(colors.text));
            let version = version_text(script);
            if !version.is_empty() {
                ui.label(RichText::new(version).small().color(if script.obsolete { ORANGE } else { colors.muted }));
            }
            let (status, color) = status_label(script, colors);
            if !status.is_empty() {
                ui.label(RichText::new(status).small().color(color));
            }
            if busy {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new(RichText::new(icons::X).color(colors.muted)).frame(false)).on_hover_text("Close").clicked() {
                    state.selected = None;
                }
            });
        });
        let description = if script.description.is_empty() { "No description." } else { script.description.as_str() };
        ui.add(egui::Label::new(RichText::new(description).color(colors.muted)).truncate()).on_hover_text(description);

        let mut facts: Vec<String> = Vec::new();
        if !script.author.is_empty() { facts.push(format!("by {}", script.author)); }
        if !script.license.is_empty() { facts.push(script.license.clone()); }
        if !script.tags.is_empty() { facts.push(format!("tags: {}", script.tags)); }
        if !script.requirements.is_empty() { facts.push(format!("needs {}", script.requirements)); }
        match (script.min_weechat.as_str(), script.max_weechat.as_str()) {
            ("", "") => {}
            (min, "") => facts.push(format!("WeeChat {min} or later")),
            ("", max) => facts.push(format!("WeeChat up to {max}")),
            (min, max) => facts.push(format!("WeeChat {min} to {max}")),
        }
        if !facts.is_empty() {
            ui.add(egui::Label::new(RichText::new(facts.join(" · ")).small().color(colors.muted)).truncate());
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                let file = &script.file;
                let mut act = |state: &mut ScriptState, command: String| {
                    state.busy = Some(Busy { file: file.clone(), before: script.state(), at: Instant::now() });
                    commands.push(command);
                };
                if !script.installed {
                    if ui.button("Install…").clicked() {
                        state.confirm = Some(Confirm::Install { file: file.clone(), update: false });
                    }
                } else {
                    if script.running {
                        if ui.button("Unload").clicked() {
                            act(state, format!("/script unload {file}"));
                        }
                        if ui.button("Reload").clicked() {
                            act(state, format!("/script reload {file}"));
                        }
                    } else if ui.button("Load").clicked() {
                        act(state, format!("/script load {file}"));
                    }
                    let mut autoload = script.autoload;
                    if ui.checkbox(&mut autoload, "Load at startup").changed() {
                        act(state, format!("/script toggleautoload {file}"));
                    }
                    let mut held = script.held;
                    if ui.checkbox(&mut held, "Hold").on_hover_text("A held script is never updated or removed").changed() {
                        act(state, format!("/script hold {file}"));
                    }
                    if script.obsolete {
                        let update = ui.add_enabled(!script.held, egui::Button::new(RichText::new("Update…").color(ORANGE)))
                            .on_disabled_hover_text("Held scripts aren't updated. Unhold it first.");
                        if update.clicked() {
                            state.confirm = Some(Confirm::Install { file: file.clone(), update: true });
                        }
                    }
                    let remove = ui.add_enabled(!script.held, egui::Button::new("Remove…"))
                        .on_disabled_hover_text("Held scripts can't be removed. Unhold it first.");
                    if remove.clicked() {
                        state.confirm = Some(Confirm::Remove { file: file.clone() });
                    }
                }
                if ui.button("View source").on_hover_text("WeeChat's own page for the script, with its source").clicked() {
                    commands.push(format!("/script show {file}"));
                }
            });
        });

        // WeeChat answers in the core buffer, so show what it said about the last action.
        for line in feedback.iter().rev().take(3).rev() {
            ui.add(egui::Label::new(RichText::new(line).small().color(colors.muted)).truncate());
        }
    });
}

/// Paint one line of text, cut with an ellipsis to fit `rect`.
fn paint_text(ui: &egui::Ui, rect: Rect, text: &str, font: FontId, color: Color32) {
    let mut job = LayoutJob::single_section(text.to_string(), TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping { max_width: rect.width(), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    let galley = ui.painter().layout_job(job);
    let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Script> {
        include_str!("testdata/script_lines.txt")
            .lines()
            .filter_map(|raw| {
                let plain: String = crate::ui::ansi::ANSIParser::parse(raw).iter().map(|s| s.text.as_str()).collect();
                parse_line(&plain)
            })
            .collect()
    }

    #[test]
    fn real_lines_parse_with_their_colours() {
        let scripts = sample();
        assert_eq!(scripts.len(), 4);
        let autosort = &scripts[0];
        assert_eq!(autosort.file, "autosort.py");
        assert_eq!(autosort.name, "autosort");
        assert_eq!(autosort.language, "python");
        assert_eq!(autosort.version, "3.10");
        assert_eq!(autosort.author, "Maarten de Vries");
        assert!(autosort.popular && !autosort.installed);
        assert!(autosort.description.starts_with("Automatically keep buffers"));
        assert_eq!(autosort.min_weechat, "0.3.0");

        let go = scripts.iter().find(|s| s.file == "go.py").unwrap();
        assert!(go.installed && go.held && !go.running && !go.autoload);
        assert_eq!(go.version_loaded, "");

        let jabber = scripts.iter().find(|s| s.file == "jabber.py").unwrap();
        assert_eq!(jabber.requirements, "python_xmpp");
    }

    #[test]
    fn status_letters_set_their_flags() {
        let line = format!("{MARKER}x{SEP}x.py{SEP}python{SEP}*iaHrN{SEP}1.0{SEP}1.1{SEP}{SEP}{SEP}{SEP}{SEP}{SEP}{SEP}desc");
        let s = parse_line(&line).unwrap();
        assert!(s.popular && s.installed && s.autoload && s.held && s.running && s.obsolete && !s.unknown);
        assert_eq!(version_text(&s), "1.0 → 1.1");
        assert_eq!(s.description, "desc");
    }

    #[test]
    fn other_lines_are_not_scripts() {
        assert!(parse_line("*ia r  go.py   3.1.1 | Quick jump to buffers.").is_none());
        assert!(parse_line(&format!("{MARKER}too{SEP}few")).is_none());
    }

    #[test]
    fn count_comes_from_the_title_digits() {
        assert_eq!(list_count("325/325 scripts | Filter: *"), Some((325, 325)));
        assert_eq!(list_count("12/325 Skripte | Filter: irc"), Some((12, 325)));
        assert_eq!(list_count("Alt+key/input: v=back to list d=jump to diff"), None);
    }

    #[test]
    fn columns_are_put_back_as_read() {
        assert_eq!(saved_columns("\"%s %n | %d \\\"q\\\" | %t\""), Some("\"%s %n | %d \\\"q\\\" | %t\"".to_string()));
        assert_eq!(restore_command(&saved_columns("\"%s %n\"")), "/mute /set script.look.columns \"%s %n\"");
        // Our own template means an earlier session never put the user's back.
        assert_eq!(saved_columns(&format!("\"{}\"", machine_columns())), None);
        assert_eq!(restore_command(&None), "/mute /unset script.look.columns");
    }

    #[test]
    fn filter_words_all_have_to_match() {
        let scripts = sample();
        let words = |s: &str| s.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
        let hits = |w: &str| scripts.iter().filter(|s| s.matches(&words(w))).map(|s| s.file.as_str()).collect::<Vec<_>>();
        assert_eq!(hits("highlight"), ["highmon.pl"]);
        assert_eq!(hits("flashcode xmpp"), ["jabber.py"]);
        assert_eq!(hits("BUFFER py3").len(), 2);
    }
}
