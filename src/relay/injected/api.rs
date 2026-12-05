//! Transport for Injected's public API (`/api/v1`): JSON calls over HTTPS and the
//! server-sent event stream. Calls run in lanes, one at a time each, so lines sent to
//! IRC keep their order. A lane waits out a 429 and tries the same call again.
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// Every event the session handles. `raw` has to be asked for by name: the channel
/// list, ELIST and bare `/topic` are read from it.
pub(super) const EVENTS: &str = "message,notice,join,part,quit,kick,nick,topic,mode,invite,typing,read-state,connection-state,channels-sync,user-list,channel-info,whois,error,ctcp,motd,raw";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Method {
    Get,
    Post,
    Put,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LaneKind {
    /// Reads, and read-state updates, which aren't sent to IRC.
    Read,
    /// Anything that ends up on IRC, in the order it was asked for.
    Irc,
}

#[derive(Debug)]
pub(super) struct Call<T> {
    pub lane: LaneKind,
    pub method: Method,
    /// Path segments after `/api/v1`, each escaped on its own.
    pub path: Vec<String>,
    pub query: Vec<(&'static str, String)>,
    pub body: Option<Value>,
    /// Asked for by the user, so it goes ahead of background loading.
    pub urgent: bool,
    pub tag: T,
}

#[derive(Debug, PartialEq)]
pub(super) enum ApiError {
    /// An error answer, with Injected's stable error code when it sent one.
    Status { status: u16, code: String },
    Network,
    Body,
}
impl ApiError {
    pub fn code(&self) -> &str {
        match self {
            ApiError::Status { code, .. } => code,
            _ => "",
        }
    }
}

/// The URL of `path` under `/api/v1` on `base`.
pub(super) fn endpoint(base: &url::Url, path: &[String], query: &[(&'static str, String)]) -> url::Url {
    let mut url = base.clone();
    url.set_query(None);
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.clear().push("api").push("v1");
        segments.extend(path);
    }
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query.iter().map(|(k, v)| (*k, v.as_str())));
    }
    url
}

fn seconds(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// What one call came back with: its JSON, or why not, and how long to wait before
/// the next call when the token's budget for this minute is used up.
async fn send_once(
    client: &reqwest::Client,
    base: &url::Url,
    token: &str,
    method: Method,
    path: &[String],
    query: &[(&'static str, String)],
    body: Option<&Value>,
) -> (Result<Value, ApiError>, Option<Duration>) {
    let url = endpoint(base, path, query);
    let mut builder = match method {
        Method::Get => client.get(url),
        Method::Post => client.post(url),
        Method::Put => client.put(url),
    }
    .bearer_auth(token)
    .header(reqwest::header::ACCEPT, "application/json");
    if let Some(body) = body {
        builder = builder
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let Ok(response) = builder.send().await else {
        return (Err(ApiError::Network), None);
    };
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let wait = match status {
        429 => Some(seconds(&headers, "retry-after").unwrap_or(5)),
        _ if seconds(&headers, "x-ratelimit-remaining") == Some(0) => seconds(&headers, "x-ratelimit-reset"),
        _ => None,
    }
    .map(|s| Duration::from_secs(s.clamp(1, 60)));
    // History is the largest answer, and well under this.
    let bytes = match super::read_capped(response, 16 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return (Err(ApiError::Body), wait),
    };
    let json: Option<Value> = serde_json::from_slice(&bytes).ok();
    if !(200..300).contains(&status) {
        // Only the stable code is kept. The sentence beside it could quote a line
        // the user sent, and that could hold a password.
        let code = json.as_ref().and_then(|v| v["code"].as_str()).unwrap_or("").to_owned();
        return (Err(ApiError::Status { status, code }), wait);
    }
    (json.ok_or(ApiError::Body), wait)
}

/// One call, tried again after a 429 up to four times. The second value is a pause
/// to take before the next call.
pub(super) async fn send(
    client: &reqwest::Client,
    base: &url::Url,
    token: &str,
    method: Method,
    path: &[String],
    query: &[(&'static str, String)],
    body: Option<&Value>,
) -> (Result<Value, ApiError>, Option<Duration>) {
    let mut attempt = 0;
    loop {
        let (result, wait) = send_once(client, base, token, method, path, query, body).await;
        let limited = matches!(&result, Err(ApiError::Status { status: 429, .. }));
        if !limited || attempt == 4 {
            return (result, wait);
        }
        attempt += 1;
        tokio::time::sleep(wait.unwrap_or(Duration::from_secs(5))).await;
    }
}

/// A lane's two queues and the task that empties them.
pub(super) struct Lane<T> {
    urgent: mpsc::UnboundedSender<Call<T>>,
    background: mpsc::UnboundedSender<Call<T>>,
    task: tokio::task::JoinHandle<()>,
}
impl<T: Send + 'static> Lane<T> {
    pub fn spawn(
        client: reqwest::Client,
        base: url::Url,
        token: Arc<str>,
        results: mpsc::UnboundedSender<(T, Result<Value, ApiError>)>,
    ) -> Self {
        let (urgent, mut urgent_rx) = mpsc::unbounded_channel::<Call<T>>();
        let (background, mut background_rx) = mpsc::unbounded_channel::<Call<T>>();
        let task = tokio::spawn(async move {
            loop {
                let call = tokio::select! {
                    biased;
                    Some(call) = urgent_rx.recv() => call,
                    Some(call) = background_rx.recv() => call,
                    else => return,
                };
                let (result, wait) = send(&client, &base, &token, call.method, &call.path, &call.query, call.body.as_ref()).await;
                if results.send((call.tag, result)).is_err() {
                    return;
                }
                if let Some(wait) = wait {
                    tokio::time::sleep(wait).await;
                }
            }
        });
        Self { urgent, background, task }
    }
    pub fn push(&self, call: Call<T>) {
        let queue = if call.urgent { &self.urgent } else { &self.background };
        let _ = queue.send(call);
    }
}
impl<T> Drop for Lane<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Splits a `text/event-stream` body into events as its bytes come in. Bytes are
/// kept until a whole line is there, so a chunk may end inside a UTF-8 character.
#[derive(Default)]
pub(super) struct SseParser {
    buffer: Vec<u8>,
    event: String,
    data: String,
}
/// A line, or an event's data, longer than this ends the stream.
const SSE_MAX: usize = 8 * 1024 * 1024;

impl SseParser {
    /// The `(event, data)` pairs completed by `chunk`.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<(String, String)>, ()> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(end) = self.buffer[start..].iter().position(|&b| b == b'\n').map(|i| start + i) {
            let mut line = &self.buffer[start..end];
            start = end + 1;
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            let line = String::from_utf8_lossy(line);
            if line.is_empty() {
                // A blank line ends the event. Without data there is nothing to hand on.
                let event = std::mem::take(&mut self.event);
                if !self.data.is_empty() {
                    let name = if event.is_empty() { "message".to_owned() } else { event };
                    events.push((name, std::mem::take(&mut self.data)));
                }
                continue;
            }
            if line.starts_with(':') {
                continue; // a keep-alive
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_ref(), ""),
            };
            match field {
                "event" => self.event = value.to_owned(),
                "data" => {
                    if !self.data.is_empty() {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                }
                _ => {}
            }
        }
        self.buffer.drain(..start);
        if self.buffer.len() > SSE_MAX || self.data.len() > SSE_MAX {
            return Err(());
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_survive_any_chunking() {
        let body = "event: ready\r\ndata: {\"time\":1}\r\n\r\n: keep-alive\n\nevent: message\ndata: {\"message\":\"héllo\"}\n\n";
        let whole = SseParser::default().feed(body.as_bytes()).unwrap();
        assert_eq!(whole, vec![
            ("ready".to_owned(), "{\"time\":1}".to_owned()),
            ("message".to_owned(), "{\"message\":\"héllo\"}".to_owned()),
        ]);
        // One byte at a time splits the é between two chunks.
        let mut parser = SseParser::default();
        let mut bytewise = Vec::new();
        for b in body.as_bytes() {
            bytewise.extend(parser.feed(&[*b]).unwrap());
        }
        assert_eq!(bytewise, whole);
    }

    #[test]
    fn multi_line_data_is_joined_and_unnamed_events_are_messages() {
        let events = SseParser::default().feed(b"data: a\ndata:b\n\nevent: x\n\n").unwrap();
        assert_eq!(events, vec![("message".to_owned(), "a\nb".to_owned())]);
    }

    #[test]
    fn endpoints_escape_each_segment() {
        let base = url::Url::parse("https://injected-irc.com").unwrap();
        let url = endpoint(&base, &["networks".into(), "a/b".into(), "members".into()], &[("channel", "#rust".into())]);
        assert_eq!(url.as_str(), "https://injected-irc.com/api/v1/networks/a%2Fb/members?channel=%23rust");
    }
}
