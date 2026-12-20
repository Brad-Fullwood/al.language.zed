//! A Debug Adapter Protocol client for the harness tests.
//!
//! The adapter decides when it sends `initialized`: a live launch sends it
//! when Business Central reports the debugger attached, a replay sends it
//! after the launch response. So the client sends `launch` or `attach` right
//! after the `initialize` response and takes the response and the events in
//! whatever order they arrive. Every wait shares one deadline.

// Each test binary that includes this module uses part of it.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{timeout_at, Instant};

pub type AnyResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn failure(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    std::io::Error::other(message.into()).into()
}

pub struct DapClient<R, W> {
    reader: BufReader<R>,
    writer: W,
    /// Messages read while waiting for another one, in arrival order.
    pending: VecDeque<Value>,
    next_seq: i64,
    deadline: Instant,
    /// The last verification state each breakpoint id was given, from the
    /// `setBreakpoints` responses and the `breakpoint` events.
    breakpoints: BTreeMap<i64, bool>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> DapClient<R, W> {
    /// `budget` is the time for everything the client does, from now.
    pub fn new(reader: R, writer: W, budget: Duration) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            pending: VecDeque::new(),
            next_seq: 1,
            deadline: Instant::now() + budget,
            breakpoints: BTreeMap::new(),
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Replace the deadline, for example to keep time for cleanup.
    pub fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    pub async fn send_request(&mut self, command: &str, arguments: Value) -> AnyResult<i64> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let body = serde_json::to_vec(&json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        }))?;
        let write = async {
            self.writer
                .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
                .await?;
            self.writer.write_all(&body).await?;
            self.writer.flush().await
        };
        timeout_at(self.deadline, write)
            .await
            .map_err(|_| failure(format!("the deadline passed while sending DAP {command}")))??;
        Ok(seq)
    }

    async fn read_frame(&mut self, waiting_for: &str) -> AnyResult<Value> {
        const MAX_HEADER_BYTES: usize = 16 * 1024;
        const MAX_BODY_BYTES: usize = 20 * 1024 * 1024;
        let read = async {
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8; 1];
                self.reader.read_exact(&mut byte).await?;
                header.push(byte[0]);
                if header.len() > MAX_HEADER_BYTES {
                    return Err(failure("DAP message header exceeded 16 KiB"));
                }
            }
            let length = std::str::from_utf8(&header)?
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .ok_or_else(|| failure("DAP message omitted Content-Length"))?;
            if length > MAX_BODY_BYTES {
                return Err(failure("DAP message body exceeded 20 MiB"));
            }
            let mut body = vec![0u8; length];
            self.reader.read_exact(&mut body).await?;
            Ok(serde_json::from_slice::<Value>(&body)?)
        };
        let message = timeout_at(self.deadline, read).await.map_err(|_| {
            failure(format!(
                "the deadline passed while waiting for {waiting_for}. Messages read: {}",
                self.describe_pending()
            ))
        })??;
        self.note_breakpoints(&message);
        Ok(message)
    }

    fn describe_pending(&self) -> String {
        self.pending
            .iter()
            .map(|message| match message["type"].as_str() {
                Some("event") => format!("event {}", message["event"]),
                _ => format!(
                    "{} {} success={}",
                    message["type"], message["command"], message["success"]
                ),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Record the verification state of every breakpoint a message reports.
    /// An event can overtake the response that queued the same breakpoint, so
    /// `verified: false` in a response does not undo an event.
    fn note_breakpoints(&mut self, message: &Value) {
        if message["type"] == "event" && message["event"] == "breakpoint" {
            let row = &message["body"]["breakpoint"];
            if let (Some(id), Some(verified)) = (row["id"].as_i64(), row["verified"].as_bool()) {
                self.breakpoints.insert(id, verified);
            }
        } else if message["type"] == "response" && message["command"] == "setBreakpoints" {
            for row in message["body"]["breakpoints"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if let Some(id) = row["id"].as_i64() {
                    let verified = row["verified"] == true;
                    *self.breakpoints.entry(id).or_default() |= verified;
                }
            }
        }
    }

    /// Take the first message that matches, from the ones already read or
    /// from the stream. Other messages are kept for later calls.
    async fn take(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> AnyResult<Value> {
        if let Some(index) = self.pending.iter().position(&matches) {
            return Ok(self.pending.remove(index).expect("pending message"));
        }
        loop {
            let message = self.read_frame(what).await?;
            if matches(&message) {
                return Ok(message);
            }
            self.pending.push_back(message);
        }
    }

    pub async fn response(&mut self, request_seq: i64) -> AnyResult<Value> {
        self.take(
            &format!("the response to request {request_seq}"),
            |message| message["type"] == "response" && message["request_seq"] == request_seq,
        )
        .await
    }

    pub async fn event(&mut self, name: &str) -> AnyResult<Value> {
        self.take(&format!("the {name} event"), |message| {
            message["type"] == "event" && message["event"] == name
        })
        .await
    }

    /// Whether an event with this name was read and not taken yet.
    pub fn has_event(&self, name: &str) -> bool {
        self.pending
            .iter()
            .any(|message| message["type"] == "event" && message["event"] == name)
    }

    /// Wait for an event for at most `limit`. `false` when it did not come.
    /// The event stays available to [`Self::event`].
    pub async fn event_within(&mut self, name: &str, limit: Duration) -> AnyResult<bool> {
        let deadline = self.deadline;
        self.deadline = deadline.min(Instant::now() + limit);
        while !self.has_event(name) && Instant::now() < self.deadline {
            // A read stopped in the middle of a frame loses its start, so the
            // limit applies to the first byte and the frame is read whole.
            match timeout_at(self.deadline, self.reader.fill_buf()).await {
                Err(_) => break,
                Ok(Err(error)) => {
                    self.deadline = deadline;
                    return Err(error.into());
                }
                Ok(Ok(_)) => {}
            }
            let limited = std::mem::replace(&mut self.deadline, deadline);
            let message = self.read_frame(&format!("the {name} event")).await?;
            self.pending.push_back(message);
            self.deadline = limited;
        }
        self.deadline = deadline;
        Ok(self.has_event(name))
    }

    /// Send a request and return its response, or the adapter's message when
    /// it failed.
    pub async fn request(&mut self, command: &str, arguments: Value) -> AnyResult<Value> {
        let seq = self.send_request(command, arguments).await?;
        let response = self.response(seq).await?;
        if response["success"] != true {
            return Err(failure(format!(
                "DAP {command} failed: {}",
                response["message"].as_str().unwrap_or("<no message>")
            )));
        }
        Ok(response)
    }

    /// `initialize`, checked against the capabilities the AL adapter offers.
    /// It does not wait for `initialized`, which comes after launch or attach.
    pub async fn initialize(&mut self, client_id: &str) -> AnyResult<Value> {
        let response = self
            .request(
                "initialize",
                json!({
                    "adapterID": "al",
                    "clientID": client_id,
                    "linesStartAt1": true,
                    "columnsStartAt1": true,
                    "pathFormat": "path",
                }),
            )
            .await?;
        if response["body"]["supportsConfigurationDoneRequest"] != true
            || response["body"]["supportsConditionalBreakpoints"] != true
        {
            return Err(failure(format!(
                "DAP initialize capabilities are incomplete: {response}"
            )));
        }
        Ok(response)
    }

    /// Send `launch` or `attach` and wait for its response and for
    /// `initialized`, whichever comes first.
    pub async fn start(&mut self, command: &str, arguments: Value) -> AnyResult<Value> {
        let response = self.request(command, arguments).await?;
        self.event("initialized").await?;
        Ok(response)
    }

    /// Set the breakpoints of one source file and return their ids.
    pub async fn set_breakpoints(&mut self, source: &str, lines: &[u32]) -> AnyResult<Vec<i64>> {
        let response = self
            .request(
                "setBreakpoints",
                json!({
                    "source": {"path": source},
                    "breakpoints": lines.iter().map(|line| json!({"line": line})).collect::<Vec<_>>(),
                    "sourceModified": false,
                }),
            )
            .await?;
        let rows = response["body"]["breakpoints"]
            .as_array()
            .filter(|rows| rows.len() == lines.len())
            .ok_or_else(|| {
                failure(format!(
                    "setBreakpoints answered for the wrong number of lines: {response}"
                ))
            })?;
        rows.iter()
            .map(|row| {
                row["id"].as_i64().ok_or_else(|| {
                    failure(format!(
                        "a breakpoint without an id cannot be tracked: {row}"
                    ))
                })
            })
            .collect()
    }

    /// Wait until every breakpoint is verified. The adapter may queue a
    /// breakpoint, answer `verified: false` and report the verification in a
    /// later `breakpoint` event.
    pub async fn wait_until_verified(&mut self, ids: &[i64]) -> AnyResult<()> {
        while let Some(id) = ids
            .iter()
            .find(|id| self.breakpoints.get(id) != Some(&true))
        {
            let message = self
                .read_frame(&format!("breakpoint {id} to be verified"))
                .await?;
            self.pending.push_back(message);
        }
        Ok(())
    }

    /// The text of the `output` events read so far.
    pub fn output_text(&self) -> String {
        self.pending
            .iter()
            .filter(|message| message["type"] == "event" && message["event"] == "output")
            .filter_map(|message| message["body"]["output"].as_str())
            .collect()
    }

    /// Wait for the next stop and read where it is.
    /// Wait for `stopped`. A `terminated` event read first fails at once, since
    /// no stop follows it.
    pub async fn stopped(&mut self) -> AnyResult<Stop> {
        let event = self
            .take("the stopped event", |message| {
                message["type"] == "event"
                    && (message["event"] == "stopped" || message["event"] == "terminated")
            })
            .await?;
        if event["event"] == "terminated" {
            return Err(failure(
                "the session ended (terminated) before a stopped event",
            ));
        }
        let thread = event["body"]["threadId"]
            .as_i64()
            .ok_or_else(|| failure(format!("the stopped event has no threadId: {event}")))?;
        let threads = self.request("threads", json!({})).await?;
        if !threads["body"]["threads"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == thread))
        {
            return Err(failure(format!(
                "threads does not list the stopped thread {thread}: {threads}"
            )));
        }
        let stack = self
            .request("stackTrace", json!({"threadId": thread}))
            .await?;
        let top = stack["body"]["stackFrames"][0].clone();
        let frame = top["id"]
            .as_i64()
            .ok_or_else(|| failure(format!("the stack trace has no top frame: {stack}")))?;
        Ok(Stop {
            reason: event["body"]["reason"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            thread,
            frame,
            line: top["line"].as_i64().unwrap_or_default(),
            source: top["source"]["path"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        })
    }

    /// The variables of one scope of a frame, as (name, value).
    pub async fn scope(&mut self, frame: i64, name: &str) -> AnyResult<Vec<(String, String)>> {
        let scopes = self.request("scopes", json!({"frameId": frame})).await?;
        let reference = scopes["body"]["scopes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|scope| {
                scope["name"]
                    .as_str()
                    .is_some_and(|scope| scope.eq_ignore_ascii_case(name))
            })
            .and_then(|scope| scope["variablesReference"].as_i64())
            .ok_or_else(|| failure(format!("the frame has no {name} scope: {scopes}")))?;
        let variables = self
            .request("variables", json!({"variablesReference": reference}))
            .await?;
        Ok(variables["body"]["variables"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| {
                (
                    row["name"].as_str().unwrap_or_default().to_string(),
                    row["value"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect())
    }

    pub async fn evaluate(&mut self, frame: i64, expression: &str) -> AnyResult<String> {
        let answer = self
            .request(
                "evaluate",
                json!({"expression": expression, "frameId": frame, "context": "watch"}),
            )
            .await?;
        answer["body"]["result"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| failure(format!("evaluate returned no result: {answer}")))
    }
}

/// Where execution stopped.
#[derive(Debug, Clone)]
pub struct Stop {
    pub reason: String,
    pub thread: i64,
    pub frame: i64,
    pub line: i64,
    pub source: String,
}

/// `al-lsp --dap` and a client on its pipes. Dropping it kills the process.
pub struct AdapterProcess {
    child: Child,
    pub client: DapClient<ChildStdout, ChildStdin>,
}

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// The adapter's stderr: appended at debug level for al-dap to the file named
/// by `AL_TEST_DAP_LOG`, or dropped when it is not set.
fn adapter_log() -> std::io::Result<Stdio> {
    match std::env::var_os("AL_TEST_DAP_LOG") {
        Some(path) => Ok(std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .into()),
        None => Ok(Stdio::null()),
    }
}

impl AdapterProcess {
    pub fn spawn(al_lsp: &Path, project: &Path, budget: Duration) -> AnyResult<Self> {
        Self::start(Command::new(al_lsp), project, budget)
    }

    /// Start the adapter from `command`, which names al-lsp and its environment.
    pub fn start(mut command: Command, project: &Path, budget: Duration) -> AnyResult<Self> {
        if std::env::var_os("AL_TEST_DAP_LOG").is_some() {
            command.env("RUST_LOG", "info,al_dap=debug");
        }
        let mut child = command
            .arg("--dap")
            .current_dir(project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(adapter_log()?)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Ok(Self {
            child,
            client: DapClient::new(stdout, stdin, budget),
        })
    }

    /// `disconnect`, then wait for the adapter to exit.
    pub async fn disconnect(mut self) -> AnyResult<()> {
        self.client
            .request("disconnect", json!({"terminateDebuggee": false}))
            .await?;
        let status = timeout_at(self.client.deadline, self.child.wait())
            .await
            .map_err(|_| failure("the DAP process did not exit after disconnect"))??;
        if !status.success() {
            return Err(failure(format!("the DAP process exited with {status}")));
        }
        Ok(())
    }
}
