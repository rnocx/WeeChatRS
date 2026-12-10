use chat_crypto::{Account, Event};
use std::collections::VecDeque;

fn pump(a: &mut Account, b: &mut Account, events: Vec<Event>) -> Vec<Event> {
    pump_from(a, b, true, events)
}
fn pump_from(a: &mut Account, b: &mut Account, from_a: bool, events: Vec<Event>) -> Vec<Event> {
    let mut queue = VecDeque::from([(from_a, events)]);
    let mut transcript = Vec::new();
    let mut count = 0;
    while let Some((from_a, out)) = queue.pop_front() {
        for e in out {
            match e {
                Event::Wire { peer: _, text } => {
                    assert!(text.len() <= 300);
                    count += 1;
                    assert!(count < 1000, "handshake loop");
                    let result = if from_a {
                        b.receive("alice", &text, 300)
                    } else {
                        a.receive("bob", &text, 300)
                    }
                    .unwrap();
                    queue.push_back((!from_a, result));
                }
                e => transcript.push(e),
            }
        }
    }
    transcript
}

#[cfg(feature = "otr")]
fn otr_pair(path: &std::path::Path) -> (Account, Account) {
    let mut a = Account::open(path.join("a"), "alice".into()).unwrap();
    let mut b = Account::open(path.join("b"), "bob".into()).unwrap();
    let out = a.control("bob", "start", "otr", 300).unwrap();
    pump(&mut a, &mut b, out);
    (a, b)
}

#[cfg(feature = "otr")]
#[test]
fn smp_shared_secret_authenticates_both_peers_and_distrust_persists() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut a, mut b) = otr_pair(tmp.path());
    assert!(a.control("bob", "smp", "respond unsolicited", 300).is_err());
    let out = a
        .control("bob", "smp", "ask our shared secret", 300)
        .unwrap();
    assert!(a.control("bob", "smp", "ask another secret", 300).is_err());
    let request = pump(&mut a, &mut b, out);
    assert!(notices(&request).contains("respond"));
    let out = b
        .control("alice", "smp", "respond our shared secret", 300)
        .unwrap();
    let transcript = pump_from(&mut a, &mut b, false, out);
    assert!(notices(&transcript).contains("SMP authentication succeeded"));
    let out = a.send("bob", "SMP verified", 300).unwrap().unwrap();
    pump(&mut a, &mut b, out);
    assert!(b.send("alice", "also verified", 300).is_ok());
    a.control("bob", "distrust", "", 300).unwrap();
    assert!(a.protected("bob"));
    assert!(a.send("bob", "blocked", 300).is_err());
    drop(a);
    drop(b);
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    let mut b = Account::open(tmp.path().join("b"), "bob".into()).unwrap();
    let out = a.control("bob", "start", "otr", 300).unwrap();
    pump(&mut a, &mut b, out);
    assert!(a.send("bob", "still distrusted", 300).is_err());
}

#[cfg(feature = "otr")]
#[test]
fn smp_question_authenticates_only_the_answerer() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut a, mut b) = otr_pair(tmp.path());
    let out = a
        .control(
            "bob",
            "smp",
            r#"ask "Where did we meet?" "the old library""#,
            300,
        )
        .unwrap();
    let request = pump(&mut a, &mut b, out);
    assert!(notices(&request).contains("Where did we meet?"));
    let out = b
        .control("alice", "smp", "respond the old library", 300)
        .unwrap();
    pump_from(&mut a, &mut b, false, out);
    assert!(a.send("bob", "authenticated Bob", 300).is_ok());
    assert!(b.send("alice", "Alice not yet authenticated", 300).is_err());
    let out = b
        .control(
            "alice",
            "smp",
            r#"ask "Which library?" "the old library""#,
            300,
        )
        .unwrap();
    pump_from(&mut a, &mut b, false, out);
    let out = a
        .control("bob", "smp", "respond the old library", 300)
        .unwrap();
    pump(&mut a, &mut b, out);
    assert!(b.send("alice", "now authenticated", 300).is_ok());
}

#[cfg(feature = "otr")]
#[test]
fn smp_mismatch_abort_and_distrust_cannot_authorize_sends() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut a, mut b) = otr_pair(tmp.path());
    let out = a.control("bob", "smp", "ask first secret", 300).unwrap();
    pump(&mut a, &mut b, out);
    let out = b
        .control("alice", "smp", "respond wrong secret", 300)
        .unwrap();
    let transcript = pump_from(&mut a, &mut b, false, out);
    assert!(notices(&transcript).contains("did not match"));
    assert!(a.send("bob", "blocked", 300).is_err());
    assert!(b.send("alice", "blocked", 300).is_err());
    let out = a.control("bob", "smp", "ask retry", 300).unwrap();
    pump(&mut a, &mut b, out);
    let out = b.control("alice", "smp", "abort", 300).unwrap();
    pump_from(&mut a, &mut b, false, out);
    assert!(b.control("alice", "smp", "respond retry", 300).is_err());
    let out = a.control("bob", "smp", "ask retry", 300).unwrap();
    pump(&mut a, &mut b, out);
    // Hold the answer in flight, then revoke trust and abort the native state.
    let late = b.control("alice", "smp", "respond retry", 300).unwrap();
    let abort = a.control("bob", "distrust", "", 300).unwrap();
    pump_from(&mut a, &mut b, false, late);
    pump(&mut a, &mut b, abort);
    assert!(a.send("bob", "late SMP must not trust", 300).is_err());
}
fn notices(out: &[Event]) -> String {
    out.iter()
        .filter_map(|e| {
            if let Event::Notice(t) = e {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(feature = "otr")]
#[test]
fn otr_v3_verification_encryption_disconnect_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    let mut b = Account::open(tmp.path().join("b"), "bob".into()).unwrap();
    let out = a.control("bob", "start", "otr", 300).unwrap();
    pump(&mut a, &mut b, out);
    assert!(a.protected("BOB"));
    assert!(a.send("bob", "secret", 300).is_err());
    for (account, peer) in [(&mut a, "bob"), (&mut b, "alice")] {
        let out = account.control(peer, "status", "", 300).unwrap();
        let status = notices(&out);
        let fp = status.split("peer fingerprint: ").nth(1).unwrap_or("");
        let fp = fp
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .take(40)
            .collect::<String>();
        if fp.len() != 40 {
            panic!("fingerprint missing in status: {status}")
        }
        account.control(peer, "verify", &fp, 300).unwrap();
    }
    let out = a.send("bob", "private hello", 300).unwrap().unwrap();
    assert!(out
        .iter()
        .all(|e| !matches!(e,Event::Wire{text,..} if text.contains("private hello"))));
    let transcript = pump(&mut a, &mut b, out);
    assert!(transcript
        .iter()
        .any(|e| matches!(e,Event::Plain{text,encrypted:true} if text=="private hello")));
    drop(a);
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    assert!(a.protected("bob"));
    assert!(a.send("bob", "no fallback", 300).is_err());
    a.control("bob", "off", "", 300).unwrap();
    assert!(a.send("bob", "plain", 300).unwrap().is_none());
}

#[cfg(feature = "signal")]
#[test]
fn signal_distrust_keeps_session_and_identity_but_revokes_persistent_verification() {
    let tmp = tempfile::tempdir().unwrap();
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    let mut b = Account::open(tmp.path().join("b"), "bob".into()).unwrap();
    let out = a.control("bob", "start", "signal", 300).unwrap();
    pump(&mut a, &mut b, out);
    let before = notices(&a.control("bob", "status", "", 300).unwrap());
    a.control("bob", "trust", "", 300).unwrap();
    assert!(a.send("bob", "verified", 300).is_ok());
    assert!(a
        .control("bob", "smp", "ask secret", 300)
        .unwrap_err()
        .contains("only for OTR"));
    a.control("bob", "distrust", "", 300).unwrap();
    assert!(a.protected("bob"));
    assert!(a.send("bob", "blocked", 300).is_err());
    assert!(a.control("bob", "trust", "", 300).is_err());
    drop(a);
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    assert!(a.send("bob", "still blocked after restart", 300).is_err());
    let after = notices(&a.control("bob", "status", "", 300).unwrap());
    assert_eq!(
        before.split("Safety number: ").nth(1),
        after.split("Safety number: ").nth(1)
    );
    a.control("bob", "trust", "", 300).unwrap();
    let out = a.send("bob", "verified again", 300).unwrap().unwrap();
    assert!(pump(&mut a, &mut b, out)
        .iter()
        .any(|e| matches!(e,Event::Plain{text,encrypted:true} if text=="verified again")));
}

#[cfg(feature = "signal")]
#[test]
fn signal_verification_ratchet_restart_and_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    let mut b = Account::open(tmp.path().join("b"), "bob".into()).unwrap();
    let out = a.control("bob", "start", "signal", 300).unwrap();
    pump(&mut a, &mut b, out);
    assert!(a.send("bob", "secret", 300).is_err());
    let sa = notices(&a.control("bob", "status", "", 300).unwrap());
    let sb = notices(&b.control("alice", "status", "", 300).unwrap());
    assert_eq!(
        sa.split("Safety number: ").nth(1),
        sb.split("Safety number: ").nth(1)
    );
    a.control("bob", "trust", "", 300).unwrap();
    b.control("alice", "trust", "", 300).unwrap();
    let encrypted = a.send("bob", "secret", 300).unwrap().unwrap();
    let replay = encrypted.clone();
    let result = pump(&mut a, &mut b, encrypted);
    assert!(result
        .iter()
        .any(|e| matches!(e,Event::Plain{text,encrypted:true} if text=="secret")));
    let mut rejected = false;
    for event in replay {
        if let Event::Wire { text, .. } = event {
            if b.receive("alice", &text, 300).is_err() {
                rejected = true
            }
        }
    }
    assert!(rejected);
    drop(a);
    drop(b);
    let mut a = Account::open(tmp.path().join("a"), "alice".into()).unwrap();
    let mut b = Account::open(tmp.path().join("b"), "bob".into()).unwrap();
    let encrypted = a.send("bob", "after restart", 300).unwrap().unwrap();
    let result = pump(&mut a, &mut b, encrypted);
    assert!(result
        .iter()
        .any(|e| matches!(e,Event::Plain{text,encrypted:true} if text=="after restart")));
    b.control("alice", "off", "", 300).unwrap();
    drop(b);
    let mut imposter = Account::open(tmp.path().join("imposter"), "bob".into()).unwrap();
    // A changed identity cannot replace the established one silently.
    let out = imposter.control("alice", "start", "signal", 300).unwrap();
    let mut failed = false;
    for e in out {
        if let Event::Wire { text, .. } = e {
            let reply = a.receive("bob", &text, 300).unwrap();
            for r in reply {
                if let Event::Wire { text, .. } = r {
                    let follow = imposter.receive("alice", &text, 300).unwrap();
                    for f in follow {
                        if let Event::Wire { text, .. } = f {
                            if a.receive("bob", &text, 300).is_err() {
                                failed = true
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(failed);
}

#[test]
fn exclusive_identity_and_corrupt_policy_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account");
    let a = Account::open(path.clone(), "a".into()).unwrap();
    assert!(Account::open(path.clone(), "a".into()).is_err());
    drop(a);
    std::fs::write(path.join("policy.json"), b"broken").unwrap();
    assert!(Account::open(path, "a".into()).is_err());
}

#[cfg(not(feature = "otr"))]
#[test]
fn missing_engine_keeps_guard_but_allows_explicit_off() {
    let tmp = tempfile::tempdir().unwrap();
    let mut a = Account::open(tmp.path().join("account"), "alice".into()).unwrap();
    assert!(a.control("bob", "start", "otr", 300).is_err());
    assert!(a.protected("bob"));
    assert!(a.send("bob", "secret", 300).is_err());
    a.control("bob", "off", "", 300).unwrap();
    assert!(a.send("bob", "plain", 300).unwrap().is_none());
}
