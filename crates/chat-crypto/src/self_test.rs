//! Runs only for an explicit packaged-binary health check, using temporary keys.
use crate::{Account, Event, Result};
use std::collections::VecDeque;
fn exchange(a: &mut Account, b: &mut Account, out: Vec<Event>) -> Result<Vec<Event>> {
    let mut pending = VecDeque::from([(true, out)]);
    let mut transcript = Vec::new();
    let mut count = 0;
    while let Some((from_a, events)) = pending.pop_front() {
        for event in events {
            match event {
                Event::Wire { text, .. } => {
                    count += 1;
                    if count > 1000 {
                        return Err("Encryption self-test exceeded frame limit".into());
                    }
                    let reply = if from_a {
                        b.receive("alice", &text, 300)?
                    } else {
                        a.receive("bob", &text, 300)?
                    };
                    pending.push_back((!from_a, reply));
                }
                e => transcript.push(e),
            }
        }
    }
    Ok(transcript)
}
pub fn run() -> Result<()> {
    if !cfg!(feature = "otr") || !cfg!(feature = "signal") {
        return Err("This binary does not include both encryption engines".into());
    }
    for protocol in ["otr", "signal"] {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut a = Account::open(root.path().join("álîce"), "alice".into())?;
        let mut b = Account::open(root.path().join("bøb"), "bob".into())?;
        let out = a.control("bob", "start", protocol, 300)?;
        exchange(&mut a, &mut b, out)?;
        if a.send("bob", "must not pass verification gate", 300)
            .is_ok()
        {
            return Err("Verification gate failed".into());
        }
        for (account, peer) in [(&mut a, "bob"), (&mut b, "alice")] {
            let status = account.control(peer, "status", "", 300)?;
            if protocol == "signal" {
                account.control(peer, "trust", "", 300)?;
            } else {
                let fingerprint = status
                    .iter()
                    .filter_map(|e| {
                        if let Event::Notice(t) = e {
                            t.split("peer fingerprint: ").nth(1)
                        } else {
                            None
                        }
                    })
                    .next()
                    .ok_or("Missing peer fingerprint")?;
                account.control(peer, "verify", fingerprint, 300)?;
            }
        }
        let out = a
            .send("bob", "packaged crypto test", 300)?
            .ok_or("Encryption bypassed")?;
        if !exchange(&mut a, &mut b, out)?
            .iter()
            .any(|e| matches!(e,Event::Plain{text,encrypted:true} if text=="packaged crypto test"))
        {
            return Err("Encrypted roundtrip failed".into());
        }
        a.control("bob", "distrust", "", 300)?;
        if a.send("bob", "must remain blocked", 300).is_ok() {
            return Err("Distrust gate failed".into());
        }
    }
    Ok(())
}
