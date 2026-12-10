//! Irkki ?SIG1 framing. Bounded and timed independently for every peer.
use crate::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::RngCore;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
const MAX: usize = 48_000;
struct Assembly {
    at: Instant,
    parts: Vec<Option<String>>,
    size: usize,
}
#[derive(Default)]
pub(crate) struct Joiner {
    pending: HashMap<(String, String), Assembly>,
}
pub(crate) fn frames(kind: u8, payload: &[u8], budget: usize) -> Result<Vec<String>> {
    let body = format!("{}{}", kind as char, STANDARD.encode(payload));
    let chunk = budget
        .checked_sub(25)
        .filter(|n| *n >= 16)
        .ok_or("IRC line budget too small")?;
    let total = body.len().div_ceil(chunk);
    if body.len() > MAX || total > 255 {
        return Err("Signal message too long".into());
    }
    let mut id = [0; 3];
    rand::rngs::OsRng.fill_bytes(&mut id);
    let id = format!("{:02x}{:02x}{:02x}", id[0], id[1], id[2]);
    Ok(body
        .as_bytes()
        .chunks(chunk)
        .enumerate()
        .map(|(i, p)| {
            format!(
                "?SIG1|{id}|{}|{total}|{}",
                i + 1,
                std::str::from_utf8(p).unwrap()
            )
        })
        .collect())
}
impl Joiner {
    pub fn push(&mut self, peer: &str, text: &str, now: Instant) -> Result<Option<(u8, Vec<u8>)>> {
        self.pending
            .retain(|_, a| now.duration_since(a.at) < Duration::from_secs(120));
        let parts = text.splitn(5, '|').collect::<Vec<_>>();
        if parts.len() != 5
            || parts[0] != "?SIG1"
            || parts[1].len() != 6
            || !parts[1].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Malformed Signal frame".into());
        }
        let n = parts[2]
            .parse::<usize>()
            .map_err(|_| "Invalid Signal fragment number")?;
        let total = parts[3]
            .parse::<usize>()
            .map_err(|_| "Invalid Signal fragment count")?;
        let chunk = parts[4];
        if n == 0
            || n > total
            || total > 255
            || chunk.is_empty()
            || chunk.len() > 600
            || !chunk
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
        {
            return Err("Invalid Signal fragment".into());
        }
        let key = (peer.to_string(), parts[1].to_string());
        if !self.pending.contains_key(&key)
            && (self.pending.len() >= 128
                || self.pending.keys().filter(|(p, _)| p == peer).count() >= 4)
        {
            return Err("Signal assembly limit reached".into());
        }
        let a = self.pending.entry(key.clone()).or_insert_with(|| Assembly {
            at: now,
            parts: vec![None; total],
            size: 0,
        });
        if a.parts.len() != total {
            self.pending.remove(&key);
            return Err("Conflicting Signal fragment count".into());
        }
        if let Some(old) = &a.parts[n - 1] {
            if old == chunk {
                return Ok(None);
            }
            self.pending.remove(&key);
            return Err("Conflicting Signal fragment".into());
        }
        a.size += chunk.len();
        if a.size > MAX {
            self.pending.remove(&key);
            return Err("Signal assembly too large".into());
        }
        a.parts[n - 1] = Some(chunk.to_string());
        if a.parts.iter().any(Option::is_none) {
            return Ok(None);
        }
        let a = self.pending.remove(&key).unwrap();
        let body = a.parts.into_iter().map(Option::unwrap).collect::<String>();
        let kind = body.as_bytes()[0];
        if !b"QBFM".contains(&kind) {
            return Err("Unknown Signal packet type".into());
        }
        let data = STANDARD
            .decode(&body[1..])
            .map_err(|_| "Invalid Signal base64")?;
        Ok(Some((kind, data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_roundtrip_out_of_order() {
        let payload = vec![42; 3000];
        let mut frames = frames(b'B', &payload, 300).unwrap();
        assert!(frames.iter().all(|f| f.len() <= 300));
        frames.reverse();
        let mut j = Joiner::default();
        let mut result = None;
        for f in frames {
            result = j.push("alice", &f, Instant::now()).unwrap();
        }
        assert_eq!(result, Some((b'B', payload)));
    }
    #[test]
    fn rejects_bad_indices_and_conflicts() {
        let mut j = Joiner::default();
        let now = Instant::now();
        assert!(j.push("a", "?SIG1|abcdef|0|1|Q", now).is_err());
        assert!(j.push("a", "?SIG1|abcdef|1|256|Q", now).is_err());
        assert!(j.push("a", "?SIG1|abcdef|1|2|Q", now).unwrap().is_none());
        assert!(j.push("a", "?SIG1|abcdef|1|2|B", now).is_err());
    }
}
