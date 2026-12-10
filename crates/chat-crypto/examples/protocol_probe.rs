//! JSON-lines probe for interoperability testing; never used by the client.
//! Run with a private identity directory and local nickname as arguments.
use chat_crypto::Account;
use serde::Deserialize;
use std::io::{self, BufRead};
#[derive(Deserialize)]
struct Request {
    op: String,
    peer: String,
    #[serde(default)]
    text: String,
}
fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    assert_eq!(
        args.len(),
        3,
        "usage: protocol_probe <private-directory> <nick>"
    );
    let mut account = Account::open(args[1].clone().into(), args[2].clone()).unwrap();
    for line in io::stdin().lock().lines() {
        let q: Request = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match q.op.as_str() {
            "receive" => account.receive(&q.peer, &q.text, 300),
            "send" => account
                .send(&q.peer, &q.text, 300)
                .map(|r| r.unwrap_or_default()),
            op => account.control(&q.peer, op, &q.text, 300),
        };
        println!("{}", serde_json::to_string(&result).unwrap());
    }
}
