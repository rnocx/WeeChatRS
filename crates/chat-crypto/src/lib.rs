//! IRC private-message encryption integration. Cryptography is provided by libotr
//! and, with `signal`, Signal's pinned Rust implementation. No network or UI access.
#[cfg(any(feature = "signal", test))]
mod framing;
pub mod self_test;
#[cfg(feature = "otr")]
mod otr;
#[cfg(feature = "signal")]
mod signal;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    Wire { peer: String, text: String },
    Plain { text: String, encrypted: bool },
    Notice(String),
}
pub fn is_frame(text: &str) -> bool {
    text.starts_with("?OTR") || text.starts_with("?SIG1|")
}
/// Shared by UI history and backend logs; never retain an SMP answer as input history.
pub fn is_sensitive_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    words
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("/otr") || s.eq_ignore_ascii_case("/signal"))
        && words.next().is_some_and(|s| s.eq_ignore_ascii_case("smp"))
        && words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("ask") || s.eq_ignore_ascii_case("respond"))
}
pub fn fold(peer: &str) -> String {
    peer.to_ascii_lowercase()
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
pub fn valid_peer(peer: &str) -> bool {
    !peer.is_empty()
        && peer.len() <= 64
        && peer.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_alphabetic()
                || b"[]\\`_^{|}".contains(&b)
                || i > 0 && (b.is_ascii_digit() || b == b'-')
        })
}

/// File permissions are checked before reading; corruption never enables plaintext.
pub(crate) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !m.is_file() || m.len() > 16 * 1024 * 1024 {
        return Err("Invalid encryption state file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o077 != 0 {
            return Err("Encryption state must be private (0600)".into());
        }
    }
    fs::read(path).map(Some).map_err(|e| e.to_string())
}
pub(crate) fn write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or("state has no parent directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    tmp.write_all(data)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    tmp.persist(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
enum Protocol {
    Otr,
    Signal,
}

/// One stable profile + network identity. Only its owning worker accesses it.
pub struct Account {
    dir: PathBuf,
    #[cfg(any(feature = "otr", feature = "signal"))]
    nick: String,
    policy: BTreeMap<String, Protocol>,
    _lock: File,
    #[cfg(feature = "otr")]
    otr: Option<otr::Otr>,
    #[cfg(feature = "signal")]
    signal: Option<signal::Signal>,
}
impl Account {
    pub fn open(dir: PathBuf, _nick: String) -> Result<Self> {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
            if !m.is_dir() || m.file_type().is_symlink() {
                return Err("Invalid encryption directory".into());
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let lock_path = dir.join("account.lock");
        if fs::symlink_metadata(&lock_path).is_ok() {
            read(&lock_path)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(lock_path).map_err(|e| e.to_string())?;
        lock.try_lock_exclusive()
            .map_err(|_| "Encryption identity is already in use")?;
        let policy = match read(&dir.join("policy.json"))? {
            Some(b) => serde_json::from_slice(&b).map_err(|e| e.to_string())?,
            None => BTreeMap::new(),
        };
        for name in ["keys", "fingerprints", "instags"] {
            read(&dir.join(name))?;
        }
        Ok(Self {
            dir,
            #[cfg(any(feature = "otr", feature = "signal"))]
            nick: _nick,
            policy,
            _lock: lock,
            #[cfg(feature = "otr")]
            otr: None,
            #[cfg(feature = "signal")]
            signal: None,
        })
    }
    pub fn protected(&self, peer: &str) -> bool {
        self.policy.contains_key(&fold(peer))
    }
    pub fn set_nick(&mut self, nick: &str) -> Result<()> {
        #[cfg(any(feature = "otr", feature = "signal"))]
        {
            self.nick = nick.to_ascii_lowercase();
        }
        #[cfg(feature = "otr")]
        if let Some(o) = &mut self.otr {
            o.run("nick", "", nick, 300)?;
        }
        #[cfg(feature = "signal")]
        if let Some(s) = &mut self.signal {
            s.set_nick(nick);
        }
        let _ = nick;
        Ok(())
    }
    pub fn any_protected(&self) -> bool {
        !self.policy.is_empty()
    }
    /// Nick changes inherit the plaintext guard, never session keys or trust.
    pub fn rename(&mut self, old: &str, new: &str) -> Result<()> {
        if let Some(p) = self.policy.get(&fold(old)).copied() {
            self.require(new, p)?;
        }
        Ok(())
    }
    pub fn poll(&mut self) -> Result<()> {
        #[cfg(feature = "otr")]
        if let Some(o) = &mut self.otr {
            let _ = o.run("poll", "", "", 300)?;
        }
        Ok(())
    }
    fn save_policy(&self) -> Result<()> {
        write(
            &self.dir.join("policy.json"),
            &serde_json::to_vec(&self.policy).map_err(|e| e.to_string())?,
        )
    }
    fn require(&mut self, peer: &str, protocol: Protocol) -> Result<()> {
        let key = fold(peer);
        if self.policy.get(&key).is_some_and(|p| *p != protocol) {
            return Err("Use /otr off before changing encryption protocol".into());
        }
        if self.policy.len() >= 512 && !self.policy.contains_key(&key) {
            return Err("Encryption contact limit reached".into());
        }
        // Keep the in-memory guard even when persistence fails.
        self.policy.insert(key, protocol);
        self.save_policy()
    }
    pub fn control(
        &mut self,
        peer: &str,
        op: &str,
        arg: &str,
        budget: usize,
    ) -> Result<Vec<Event>> {
        if !valid_peer(peer) {
            return Err("Encryption requires a private nickname conversation".into());
        }
        let protocol = if op == "start" {
            match arg {
                "signal" => Protocol::Signal,
                "otr" => Protocol::Otr,
                "" => self
                    .policy
                    .get(&fold(peer))
                    .copied()
                    .unwrap_or(Protocol::Otr),
                _ => return Err("Use /otr start [otr|signal]".into()),
            }
        } else {
            self.policy
                .get(&fold(peer))
                .copied()
                .unwrap_or(Protocol::Otr)
        };
        if op == "start" {
            self.require(peer, protocol)?;
        }
        if !matches!(
            op,
            "start"
                | "status"
                | "verify"
                | "trust"
                | "distrust"
                | "smp"
                | "stop"
                | "finish"
                | "off"
        ) {
            return Err(
                "Use /otr start [signal], status, verify <fingerprint>, trust, distrust, smp ask/respond/abort, stop, or off".into(),
            );
        }
        // stop/finish end the session but retain the persistent plaintext guard.
        if op == "distrust" && !arg.is_empty() {
            return Err("Use /otr distrust without arguments".into());
        }
        let smp = if op == "smp" {
            if protocol != Protocol::Otr {
                return Err(
                    "SMP is available only for OTR. Verify Signal by comparing safety numbers"
                        .into(),
                );
            }
            Some(parse_smp(arg)?)
        } else {
            None
        };
        let native_op = match op {
            "off" | "finish" => "stop",
            _ if smp.is_some() => smp.as_ref().unwrap().0,
            x => x,
        };
        let available = match protocol {
            Protocol::Otr => cfg!(feature = "otr"),
            Protocol::Signal => cfg!(feature = "signal"),
        };
        let mut out = if op == "off" && !available {
            Vec::new()
        } else {
            self.run(
                protocol,
                native_op,
                peer,
                if op == "start" {
                    ""
                } else if let Some((_, text)) = &smp {
                    text
                } else {
                    arg
                },
                budget,
            )?
        };
        if op == "off" {
            #[cfg(feature = "signal")]
            if protocol == Protocol::Signal {
                if let Some(s) = &mut self.signal {
                    s.forget(&peer.to_ascii_lowercase())?;
                }
            }
            let old = self.policy.remove(&fold(peer));
            if let Err(e) = self.save_policy() {
                if let Some(p) = old {
                    self.policy.insert(fold(peer), p);
                }
                return Err(e);
            }
            out.push(Event::Notice(
                "Encryption disabled explicitly; plaintext is allowed".into(),
            ));
        }
        Ok(out)
    }
    /// None means ordinary plaintext is permitted. Errors must never fall back.
    pub fn send(&mut self, peer: &str, text: &str, budget: usize) -> Result<Option<Vec<Event>>> {
        let Some(p) = self.policy.get(&fold(peer)).copied() else {
            return Ok(None);
        };
        if !valid_peer(peer) || text.len() > 8000 || text.contains(['\r', '\n', '\0']) {
            return Err("Invalid encrypted message".into());
        }
        self.run(p, "send", peer, text, budget).map(Some)
    }
    pub fn receive(&mut self, peer: &str, text: &str, budget: usize) -> Result<Vec<Event>> {
        if !valid_peer(peer) {
            return Err("Invalid encryption peer".into());
        }
        if !is_frame(text) {
            return Ok(vec![Event::Plain {
                text: text.into(),
                encrypted: false,
            }]);
        }
        if text.starts_with("?OTR Error") {
            return Ok(vec![Event::Notice(
                "Peer reported an OTR error; plaintext remains blocked".into(),
            )]);
        }
        let p = if text.starts_with("?SIG1|") {
            Protocol::Signal
        } else {
            Protocol::Otr
        };
        self.require(peer, p)?;
        self.run(p, "receive", peer, text, budget)
    }
    fn run(
        &mut self,
        protocol: Protocol,
        op: &str,
        peer: &str,
        text: &str,
        budget: usize,
    ) -> Result<Vec<Event>> {
        let peer = peer.to_ascii_lowercase();
        match protocol {
            Protocol::Otr => {
                #[cfg(feature = "otr")]
                {
                    if self.otr.is_none() {
                        self.otr = Some(otr::Otr::new(&self.dir, &self.nick)?);
                    }
                    let o = self.otr.as_mut().unwrap();
                    if op == "trust" {
                        return Err(
                            "Compare the fingerprint, then use /otr verify <full fingerprint>"
                                .into(),
                        );
                    }
                    let compact = text
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect::<String>()
                        .to_ascii_uppercase();
                    o.run(
                        op,
                        &peer,
                        if op == "verify" { &compact } else { text },
                        budget,
                    )
                }
                #[cfg(not(feature = "otr"))]
                {
                    let _ = (op, peer, text, budget);
                    Err("OTRv3 is unavailable in this build".into())
                }
            }
            Protocol::Signal => {
                #[cfg(feature = "signal")]
                {
                    if self.signal.is_none() {
                        self.signal = Some(signal::Signal::open(
                            self.dir.join("signal.json"),
                            self.nick.clone(),
                        )?);
                    }
                    self.signal.as_mut().unwrap().run(op, &peer, text, budget)
                }
                #[cfg(not(feature = "signal"))]
                Err("Signal is unavailable; build with the e2ee-signal feature".into())
            }
        }
    }
}

/// Command syntax keeps questions explicit and preserves multi-word secrets.
fn parse_smp(arg: &str) -> Result<(&'static str, String)> {
    if arg.len() > 8192 || arg.contains(['\r', '\n', '\0']) {
        return Err("Invalid SMP arguments".into());
    }
    let (action, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
    let rest = rest.trim();
    fn quoted(text: &str) -> Result<(String, &str)> {
        let quote = text.chars().next().ok_or("Missing SMP secret")?;
        let mut out = String::new();
        let mut escaped = false;
        for (i, ch) in text.char_indices().skip(1) {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                return Ok((out, &text[i + ch.len_utf8()..]));
            } else {
                out.push(ch);
            }
        }
        Err("Unclosed quote in SMP arguments".into())
    }
    fn secret(text: &str) -> Result<String> {
        let value = if text.starts_with(['\'', '"']) {
            let (value, tail) = quoted(text)?;
            if !tail.trim().is_empty() {
                return Err("Unexpected text after quoted SMP secret".into());
            }
            value
        } else {
            text.into()
        };
        if value.is_empty() || value.len() > 4096 {
            return Err("SMP secret must contain 1–4096 bytes".into());
        }
        Ok(value)
    }
    match action {
        "ask"=>{
            if rest.starts_with(['\'','"']) {
                let(first,tail)=quoted(rest)?;
                if !tail.is_empty() && !tail.starts_with(char::is_whitespace){return Err("Separate the SMP question and secret with a space".into());}
                if !tail.trim().is_empty() {
                    if first.is_empty() || first.len()>500 {return Err("SMP question must contain 1–500 bytes".into());}
                    return Ok(("smp-ask",format!("{}\n{}",first,secret(tail.trim())?)));
                }
            }
            Ok(("smp-ask",format!("\n{}",secret(rest)?)))
        }
        "respond"=>Ok(("smp-respond",secret(rest)?)),
        "abort" if rest.is_empty()=>Ok(("smp-abort",String::new())),
        _=>Err("Use /otr smp ask [\"question\"] <secret>, /otr smp respond <secret>, or /otr smp abort".into()),
    }
}

#[cfg(test)]
mod authentication_command_tests {
    use super::*;
    #[test]
    fn smp_commands_preserve_secrets_and_reject_ambiguous_or_multiline_input() {
        assert_eq!(
            parse_smp("ask a shared secret").unwrap(),
            ("smp-ask", "\na shared secret".into())
        );
        assert_eq!(
            parse_smp(r#"ask "A question?" "secret with spaces""#).unwrap(),
            ("smp-ask", "A question?\nsecret with spaces".into())
        );
        assert_eq!(
            parse_smp(r#"respond " secret with spaces ""#).unwrap(),
            ("smp-respond", " secret with spaces ".into())
        );
        for invalid in [
            "ask",
            "respond",
            "ask \"unterminated",
            "abort secret",
            "ask \"question\"secret",
            "ask secret\n/otr off",
            "respond bad\0secret",
        ] {
            assert!(parse_smp(invalid).is_err(), "{invalid:?}");
        }
    }
    #[test]
    fn sensitive_commands_are_recognized_for_history_and_log_redaction() {
        for text in [
            "/otr smp ask password",
            " /OTR SMP RESPOND secret with spaces ",
            "/signal smp ask secret",
        ] {
            assert!(is_sensitive_command(text));
        }
        for text in [
            "/otr status",
            "/otr smp abort",
            "/otr distrust",
            "a normal chat line",
            "//otr smp ask literal chat",
        ] {
            assert!(!is_sensitive_command(text));
        }
    }
}
