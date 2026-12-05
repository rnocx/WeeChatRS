//! Tells the user when a newer release is out on GitHub. It fetches the latest
//! release's number, link and notes. GitHub sees the request come from your IP
//! address with this app's version in the User-Agent, and nothing more is sent.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius};
use serde::Deserialize;

use crate::ui::app::WeeChatApp;
use crate::ui::icons;

const REPO: &str = "rnocx/WeeChatRS";

/// Time between checks while the app stays open.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// A failed check is tried again sooner than a day later.
pub const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// How long after startup the first check runs, so it doesn't compete with connecting.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);

/// The green of the toolbar button and the settings tag.
pub const UPDATE_GREEN: Color32 = Color32::from_rgb(60, 180, 90);

const NOTES_LINES: usize = 6;
const NOTES_LINE_CHARS: usize = 90;

/// Whether the platform's store takes care of updates: Flatpak, and the Microsoft
/// Store (MSIX). Those builds don't check, and don't show the settings for it.
pub fn updates_managed_elsewhere() -> bool {
    std::env::var_os("FLATPAK_ID").is_some() || crate::ui::notify::is_packaged()
}

/// What a check found, as far as the UI is concerned.
#[derive(Debug, Clone, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Failed(String),
}

/// What comes back from a background check: whether it looked at pre-releases too
/// (a result for the other setting is dropped), and the release or why not.
pub type UpdateEvent = (bool, Result<Release, String>);

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// The version without the leading `v`, as shown to the user.
    pub version: String,
    pub url: String,
    pub published: Option<chrono::DateTime<chrono::Utc>>,
    pub body: String,
    pub prerelease: bool,
}

impl Release {
    /// Newer than the version this build is.
    pub fn is_newer(&self) -> bool {
        is_newer_than(&self.version, env!("CARGO_PKG_VERSION"))
    }

    /// "today" or the day it came out, for the popup.
    pub fn released_text(&self) -> Option<String> {
        let published = self.published?.with_timezone(&chrono::Local).date_naive();
        Some(if published == chrono::Local::now().date_naive() {
            "today".to_string()
        } else {
            published.format("%b %-d, %Y").to_string()
        })
    }

    /// Open the release page in the browser. Only GitHub's own addresses are opened.
    pub fn open(&self, ctx: &egui::Context) {
        if self.url.starts_with("https://github.com/") {
            ctx.open_url(egui::OpenUrl::new_tab(self.url.clone()));
        }
    }

    /// The first lines of the release notes, plain.
    pub fn notes(&self) -> Vec<String> {
        notes_lines(&self.body)
    }
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
}

impl From<ApiRelease> for Release {
    fn from(r: ApiRelease) -> Self {
        Release {
            version: r.tag_name.trim().trim_start_matches(['v', 'V']).to_string(),
            url: r.html_url,
            published: r.published_at
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.with_timezone(&chrono::Utc)),
            body: r.body.unwrap_or_default(),
            prerelease: r.prerelease,
        }
    }
}

/// Asks GitHub for the newest release: the latest stable one, or with
/// `prereleases` the newest that isn't a draft.
pub async fn fetch_latest(prereleases: bool) -> Result<Release, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("WeeChatRS/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let url = if prereleases {
        format!("https://api.github.com/repos/{REPO}/releases?per_page=10")
    } else {
        format!("https://api.github.com/repos/{REPO}/releases/latest")
    };
    let resp = client.get(&url)
        .header("Accept", "application/vnd.github+json")
        .send().await
        .map_err(|e| if e.is_timeout() { "GitHub took too long to answer".to_string() } else { "No connection to GitHub".to_string() })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            403 | 429 => "GitHub says too many requests, try again later".to_string(),
            404 => "No release found".to_string(),
            code => format!("GitHub answered {code}"),
        });
    }
    let bytes = resp.bytes().await.map_err(|_| "The answer from GitHub was cut off".to_string())?;
    let bad = |_| "GitHub's answer wasn't what we expected".to_string();
    if prereleases {
        let list: Vec<ApiRelease> = serde_json::from_slice(&bytes).map_err(bad)?;
        list.into_iter().find(|r| !r.draft).map(Release::from).ok_or_else(|| "No release found".to_string())
    } else {
        serde_json::from_slice::<ApiRelease>(&bytes).map(Release::from).map_err(bad)
    }
}

/// A version number: major, minor and patch, and a pre-release tag if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    nums: (u64, u64, u64),
    pre: Option<String>,
}

impl Version {
    /// Reads `v0.9.7`, `0.9.7` and `0.9.7-rc1`. A build suffix after `+` is dropped.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches(['v', 'V']);
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_string()).filter(|p| !p.is_empty())),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut next = || -> Option<u64> {
            match parts.next() {
                Some(p) => p.parse().ok(),
                None => Some(0),
            }
        };
        let nums = (next()?, next()?, next()?);
        if parts.next().is_some() || core.is_empty() {
            return None;
        }
        Some(Self { nums, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.nums.cmp(&other.nums).then_with(|| match (&self.pre, &other.pre) {
            (None, None) => Ordering::Equal,
            // A pre-release comes before the release it leads up to.
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => a.cmp(b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Whether `candidate` is strictly newer than `current`. A version that can't be
/// read is never newer.
fn is_newer_than(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

/// Up to six non-empty lines of release notes with the markdown marks taken off,
/// each cut short.
fn notes_lines(body: &str) -> Vec<String> {
    body.lines()
        .map(|line| {
            let line = line.trim().trim_start_matches(['#', '-', '*', '>']).replace(['`'], "").replace("**", "").replace("__", "");
            line.trim().to_string()
        })
        .filter(|line| !line.is_empty() && !line.chars().all(|c| matches!(c, '-' | '*' | '_' | '=')))
        .take(NOTES_LINES)
        .map(|line| {
            if line.chars().count() > NOTES_LINE_CHARS {
                let cut: String = line.chars().take(NOTES_LINE_CHARS - 1).collect();
                format!("{}…", cut.trim_end())
            } else {
                line
            }
        })
        .collect()
}

impl WeeChatApp {
    /// Checking is on, and this build isn't one a store updates.
    pub(crate) fn updates_enabled(&self) -> bool {
        self.update_check && !updates_managed_elsewhere()
    }

    /// The newer release to tell the user about, unless they skipped it.
    pub(crate) fn available_update(&self) -> Option<&Release> {
        if !self.updates_enabled() {
            return None;
        }
        match &self.update_state {
            UpdateState::Available(r) if self.update_skipped.as_deref() != Some(r.version.as_str()) => Some(r),
            _ => None,
        }
    }

    /// Look on GitHub in the background; the answer arrives on `update_rx`.
    pub(crate) fn start_update_check(&mut self, ctx: &egui::Context) {
        if matches!(self.update_state, UpdateState::Checking) {
            return;
        }
        self.update_state = UpdateState::Checking;
        self.update_next_check = Some(Instant::now() + CHECK_EVERY);
        let (tx, ctx, prereleases) = (self.update_tx.clone(), ctx.clone(), self.update_prereleases);
        tokio::spawn(async move {
            let result = fetch_latest(prereleases).await;
            let _ = tx.send((prereleases, result));
            ctx.request_repaint();
        });
    }

    /// Take in a finished check, and start the next one when it's due.
    pub(crate) fn poll_updates(&mut self, ctx: &egui::Context) {
        while let Ok((prereleases, result)) = self.update_rx.try_recv() {
            let now = Instant::now();
            if prereleases != self.update_prereleases {
                // Asked for the other kind while this one ran: look again.
                self.update_state = UpdateState::Idle;
                self.update_next_check = Some(now);
                continue;
            }
            self.update_checked_at = Some(now);
            self.update_state = match result {
                Ok(release) if release.is_newer() => UpdateState::Available(release),
                Ok(_) => UpdateState::UpToDate,
                Err(reason) => {
                    log::info!("update check failed: {reason}");
                    self.update_next_check = Some(now + RETRY_AFTER);
                    UpdateState::Failed(reason)
                }
            };
            ctx.request_repaint();
        }
        if !self.updates_enabled() {
            self.update_next_check = None;
            return;
        }
        if matches!(self.update_state, UpdateState::Checking) {
            return;
        }
        let now = Instant::now();
        let due = *self.update_next_check.get_or_insert(now + FIRST_CHECK_DELAY);
        if now >= due {
            self.start_update_check(ctx);
        } else {
            ctx.request_repaint_after(due - now);
        }
    }

    /// Hide the offered version from here on.
    pub(crate) fn skip_update(&mut self, version: &str) {
        self.update_skipped = Some(version.to_string());
        self.update_popup_open = false;
    }

    /// The toolbar button, or None when there's nothing to offer. Returns where it
    /// is so the card can hang under it.
    pub(crate) fn update_pill(&mut self, ui: &mut egui::Ui) -> Option<egui::Rect> {
        if !self.update_toolbar_button {
            return None;
        }
        let version = self.available_update()?.version.clone();
        let green = UPDATE_GREEN;
        let label = egui::RichText::new(format!("{} {}", icons::ARROW_UP, version)).size(12.0).color(green);
        let button = egui::Button::new(label)
            .fill(green.linear_multiply(0.12))
            .stroke(egui::Stroke::new(1.0, green))
            .corner_radius(CornerRadius::same(9));
        let res = ui.add(button).on_hover_text("Update available");
        if res.clicked() {
            self.update_popup_open = !self.update_popup_open;
        }
        Some(res.rect)
    }

    /// The card under the toolbar button: what's new, and what to do about it.
    pub(crate) fn update_popup(&mut self, ctx: &egui::Context, anchor: Option<egui::Rect>) {
        let (Some(anchor), Some(release)) = (anchor, self.available_update().cloned()) else {
            self.update_popup_open = false;
            return;
        };
        if !self.update_popup_open {
            return;
        }
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut skip = false;
        let when = release.released_text().map(|w| format!(" · released {w}")).unwrap_or_default();
        let area = egui::Area::new(egui::Id::unique("update_popup"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(anchor.right_bottom() + egui::vec2(0.0, 4.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(300.0);
                    ui.label(egui::RichText::new("Update available").strong());
                    ui.label(egui::RichText::new(format!("{} → {}{}", env!("CARGO_PKG_VERSION"), release.version, when))
                        .small().color(ui.visuals().weak_text_color()));
                    let notes = release.notes();
                    if !notes.is_empty() {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("What's new").strong().small());
                        for line in &notes {
                            ui.label(egui::RichText::new(format!("• {line}")).small());
                        }
                    }
                    if ui.link(egui::RichText::new("Full release notes").small()).clicked() {
                        release.open(ctx);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Open release page").clicked() {
                            release.open(ctx);
                        }
                        if ui.button("Later").clicked() {
                            close = true;
                        }
                        if ui.button("Skip this version").clicked() {
                            skip = true;
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("Checks GitHub releases once a day. Turn it off in Settings › General.")
                        .small().color(ui.visuals().weak_text_color()));
                });
            });
        // The click that opened the card also lands outside it, on the button.
        let on_button = ctx.input(|i| i.pointer.interact_pos()).is_some_and(|p| anchor.contains(p));
        if area.response.clicked_elsewhere() && !on_button {
            close = true;
        }
        if skip {
            self.skip_update(&release.version);
        } else if close {
            self.update_popup_open = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_version_numbers() {
        assert_eq!(Version::parse("v0.9.7").unwrap().nums, (0, 9, 7));
        assert_eq!(Version::parse("1.2").unwrap().nums, (1, 2, 0));
        let rc = Version::parse("0.9.7-rc1").unwrap();
        assert_eq!((rc.nums, rc.pre.as_deref()), ((0, 9, 7), Some("rc1")));
        assert_eq!(Version::parse("1.0.0+build5").unwrap().pre, None);
        assert!(Version::parse("").is_none());
        assert!(Version::parse("nightly").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer_than("v0.9.7", "0.9.6"));
        assert!(is_newer_than("0.10.0", "0.9.9"));
        assert!(!is_newer_than("0.9.6", "0.9.6"));
        assert!(!is_newer_than("0.9.5", "0.9.6"));
        // A pre-release sorts below its release, and above the one before.
        assert!(!is_newer_than("0.9.7-rc1", "0.9.7"));
        assert!(is_newer_than("0.9.7", "0.9.7-rc1"));
        assert!(is_newer_than("0.9.7-rc1", "0.9.6"));
        assert!(is_newer_than("0.9.7-rc2", "0.9.7-rc1"));
        assert!(!is_newer_than("garbage", "0.9.6"));
    }

    #[test]
    fn cleans_release_notes() {
        let body = "## What's new\n\n- Added `/foo` command\n* **Fixed** a crash\n---\n> quoted\n";
        assert_eq!(notes_lines(body), ["What's new", "Added /foo command", "Fixed a crash", "quoted"]);
        let many = (1..=10).map(|n| format!("- line {n}")).collect::<Vec<_>>().join("\n");
        assert_eq!(notes_lines(&many).len(), 6);
        let long = format!("- {}", "x".repeat(200));
        let line = &notes_lines(&long)[0];
        assert_eq!(line.chars().count(), 90);
        assert!(line.ends_with('…'));
        assert!(notes_lines("").is_empty());
    }

    #[test]
    fn reads_a_github_release() {
        let json = r#"{"tag_name":"v0.9.7","html_url":"https://github.com/x/y/releases/tag/v0.9.7",
            "published_at":"2026-11-20T10:00:00Z","body":null,"prerelease":false,"draft":false,"id":5}"#;
        let release: Release = serde_json::from_str::<ApiRelease>(json).unwrap().into();
        assert_eq!(release.version, "0.9.7");
        assert!(release.published.is_some());
        assert!(release.body.is_empty());
    }
}
