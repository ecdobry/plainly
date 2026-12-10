//! A one-shot HTTP server on localhost that stands in for a System One decisions endpoint in
//! tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;

use serde_json::{Value, json};

use crate::judge::{Endpoint, Key, builtin_questions};

/// The model name every stub client sends.
pub const STUB_MODEL: &str = "stub-model";

/// Serves one HTTP request with `status` and `body`. Returns the base URL and a handle that
/// yields the request line and headers, and the JSON body, the server received.
pub fn serve_once(status: u16, body: String) -> (String, thread::JoinHandle<(String, Value)>) {
    let (base, handle) = serve(vec![(status, body)]);
    (base, thread::spawn(move || handle.join().unwrap().remove(0)))
}

/// Serves one request for each `(status, body)` reply, in order, then stops listening.
pub fn serve(replies: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<(String, Value)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        replies.into_iter().map(|(status, body)| answer(&listener, status, &body)).collect()
    });
    (base, handle)
}

fn answer(listener: &TcpListener, status: u16, body: &str) -> (String, Value) {
    let (stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut sent = vec![0; length];
    reader.read_exact(&mut sent).unwrap();
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    (&stream).write_all(reply.as_bytes()).unwrap();
    (head, serde_json::from_slice(&sent).unwrap())
}

/// A System One reply that gives every built-in question the same violation probability.
pub fn answering(probability: f64) -> String {
    let rules: Vec<String> = builtin_questions().into_iter().map(|q| q.rule).collect();
    answering_for(probability, &rules)
}

/// A System One reply that gives each of `rules` the same violation probability.
pub fn answering_for(probability: f64, rules: &[String]) -> String {
    let answers: serde_json::Map<String, Value> = rules
        .iter()
        .map(|rule| {
            let choice = if probability >= 0.5 { "violation" } else { "clear" };
            let probabilities = json!({ "violation": probability, "clear": 1.0 - probability });
            let answer =
                json!({ "type": "choice", "choice": choice, "probabilities": probabilities });
            (rule.clone(), answer)
        })
        .collect();
    json!({ "answers": answers, "usage": { "input_tokens": 40, "output_tokens": 4 } }).to_string()
}

/// A base URL on localhost where nothing listens, so every connection is refused.
pub fn refusing() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// A client for the stub at `base`, with a fixed key.
pub fn stub_client(base: &str, key: &str) -> Endpoint {
    let url = format!("{base}/decisions/v1/systemone");
    Endpoint::new(url, STUB_MODEL.into(), Key::Fixed(key.into()))
}
