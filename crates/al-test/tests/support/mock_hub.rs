//! A test runner hub on localhost that answers like Business Central 29.1.
//!
//! It knows one company and one codeunit. Each of its tests has an
//! [`Outcome`]. Method names the codeunit does not have are left out without
//! an error, and another codeunit is answered with status 2, as measured on a
//! sandbox.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

pub const COMPANY: &str = "Mock Company";
pub const CODEUNIT: i32 = 50100;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Pass,
    Fail(&'static str),
    Skip(&'static str),
    /// Starts and never ends.
    Hang,
    /// Starts, then the server drops the connection.
    Drop,
    /// The server ends the run without a word about this test.
    Unreported,
    /// Completes under a name that was not asked for.
    Renamed(&'static str),
}

type Call = (String, Vec<Value>);

#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<Vec<Call>>>);

impl Seen {
    /// The arguments of every call of `target`, in order.
    pub fn calls(&self, target: &str) -> Vec<Vec<Value>> {
        let calls = self.0.lock().unwrap();
        calls
            .iter()
            .filter(|(name, _)| name == target)
            .map(|(_, arguments)| arguments.clone())
            .collect()
    }

    /// Wait for the first call of `target`.
    #[allow(dead_code)]
    pub async fn wait_for(&self, target: &str) {
        for _ in 0..500 {
            if !self.calls(target).is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the hub got no {target}");
    }

    fn add(&self, target: &str, arguments: Vec<Value>) {
        self.0.lock().unwrap().push((target.to_string(), arguments));
    }
}

pub struct MockHub {
    pub port: u16,
    /// The hub calls, plus `negotiate`, `upgrade` and `closed`. The first two
    /// have the Cookie header as their argument, or no argument.
    pub seen: Seen,
}

impl MockHub {
    pub async fn start(tests: &'static [(&'static str, Outcome)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Seen::default();
        let calls = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, tests, calls.clone()));
            }
        });
        Self { port, seen }
    }
}

async fn serve(mut stream: TcpStream, tests: &'static [(&'static str, Outcome)], seen: Seen) {
    let mut method = [0u8; 4];
    if stream.peek(&mut method).await.is_err() {
        return;
    }
    if &method == b"POST" {
        let mut request = vec![0u8; 8192];
        let length = stream.read(&mut request).await.unwrap_or_default();
        let request = String::from_utf8_lossy(&request[..length]).into_owned();
        let cookies = request.lines().filter_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("cookie").then(|| json!(value))
        });
        seen.add("negotiate", cookies.collect());
        let body = r#"{"negotiateVersion":1,"connectionId":"c","connectionToken":"t","availableTransports":[]}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        return;
    }
    let upgrades = seen.clone();
    #[allow(clippy::result_large_err)]
    let record_cookies = move |request: &Request, response: Response| {
        let cookies = request.headers().get_all("cookie").iter();
        let cookies = cookies.map(|value| json!(value.to_str().unwrap()));
        upgrades.add("upgrade", cookies.collect());
        Ok(response)
    };
    let mut socket = tokio_tungstenite::accept_hdr_async(stream, record_cookies)
        .await
        .unwrap();
    let _handshake = socket.next().await;
    let _ = socket.send(Message::Text("{}\x1e".into())).await;

    let mut initialized = false;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        for frame in text.split('\x1e').filter(|frame| !frame.is_empty()) {
            let call: Value = serde_json::from_str(frame).unwrap();
            let Some(target) = call["target"].as_str() else {
                continue;
            };
            let arguments = call["arguments"].as_array().cloned().unwrap_or_default();
            seen.add(target, arguments.clone());
            let mut reply = Reply::default();
            match target {
                "Initialize" => {
                    initialized = [COMPANY, ""].contains(&arguments[0].as_str().unwrap());
                    if initialized {
                        reply.callback("RuntimeInitialized", json!([]));
                    } else {
                        reply.error = Some(
                            "An unexpected error occurred invoking 'Initialize' on the server.",
                        );
                    }
                }
                "RunTests" if initialized => run_tests(&arguments, tests, &mut reply),
                "RunTests" => reply.callback(
                    "LogServerMessage",
                    json!(["The test runner has not been initalized."]),
                ),
                // Answered after the run has ended, which is after the client
                // has gone.
                _ => continue,
            }
            let _ = socket
                .send(Message::Text(reply.text(&call["invocationId"]).into()))
                .await;
            if reply.drop {
                return;
            }
        }
    }
    seen.add("closed", Vec::new());
}

#[derive(Default)]
struct Reply {
    frames: String,
    error: Option<&'static str>,
    drop: bool,
    hang: bool,
}

impl Reply {
    fn callback(&mut self, target: &str, arguments: Value) {
        let frame = json!({"type": 1, "target": target, "arguments": arguments});
        self.frames += &format!("{frame}\x1e");
    }

    fn text(&self, invocation: &Value) -> String {
        if self.drop || self.hang {
            return self.frames.clone();
        }
        let mut completion = json!({"type": 3, "invocationId": invocation, "result": null});
        if let Some(error) = self.error {
            completion["error"] = error.into();
        }
        format!("{}{completion}\x1e", self.frames)
    }
}

fn run_tests(arguments: &[Value], tests: &[(&str, Outcome)], reply: &mut Reply) {
    let codeunit = &arguments[0];
    let wanted: Vec<String> = serde_json::from_value(arguments[1].clone()).unwrap();
    if *codeunit != json!(CODEUNIT) {
        let text = format!("Test codeunit with ID {codeunit} not found.");
        let names = if wanted.is_empty() {
            vec![String::new()]
        } else {
            wanted
        };
        for name in names {
            reply.callback("TestCompleted", json!([codeunit, name, 2, text, 0]));
        }
        reply.callback("TestRunCompleted", json!([null]));
        return;
    }
    for (name, outcome) in tests {
        let asked = |wanted: &String| wanted.eq_ignore_ascii_case(name);
        if !(wanted.is_empty() || wanted.iter().any(asked)) {
            continue;
        }
        if matches!(outcome, Outcome::Unreported) {
            continue;
        }
        reply.callback("TestStarted", json!([codeunit, name]));
        let (name, status, output) = match *outcome {
            Outcome::Pass => (*name, 0, ""),
            Outcome::Fail(output) => (*name, 1, output),
            Outcome::Skip(output) => (*name, 2, output),
            Outcome::Renamed(other) => (other, 0, ""),
            Outcome::Hang => {
                reply.hang = true;
                return;
            }
            Outcome::Drop => {
                reply.drop = true;
                return;
            }
            Outcome::Unreported => unreachable!(),
        };
        reply.callback("TestCompleted", json!([codeunit, name, status, output, 7]));
    }
    reply.callback("TestRunCompleted", json!([null]));
}
