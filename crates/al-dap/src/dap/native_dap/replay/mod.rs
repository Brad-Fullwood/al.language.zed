//! Replay of a Business Central snapshot zip through the native adapter.
//!
//! A `launch` whose arguments carry `snapshotFileName` starts a replay in
//! place of compile, publish and attach. The zip is read with
//! `al_bc::snapshot::archive`, its sources are written read-only to a cache
//! folder, and the recorded statements are walked by [`engine::Engine`] with
//! the rules of Microsoft's adapter (continue runs to the next snappoint or
//! user breakpoint, next/stepIn/stepOut move one statement).
//!
//! The session is plain data that turns one request into the messages to
//! send, so the glue in the shared files is a lock, a call and a write loop.
//!
//! Differences from Microsoft's adapter, on purpose:
//! - `initialized` follows the `launch` response, as there is no hub to wait
//!   for. Breakpoints sent before `launch` wait in the shared pending map and
//!   are applied when the replay starts.
//! - Microsoft's host sends one more `stopped` after `terminated` because its
//!   break request is still running. That is not copied.
//! - `stopped.reason` is the DAP value `step` (the host sends `Step`).
//! - An error stop (a context that carries an exception) is reason
//!   `exception` and nothing else in the `stopped` event, and Locals ends with
//!   a `String` variable named `_ALException` holding the message. Checked
//!   against Microsoft's host on one recorded error: zip e751152d, "You
//!   cannot change Costing Method ..." in Table 27 Item, stop events, frames,
//!   scopes and variables compared for continue, next, stepIn and a breakpoint
//!   on the error line. The host lists no snappoint line for the error
//!   statement in `al/updateSnappointsEvent`, and neither do we.
//! - Timestamps are not added to `output` text.

pub mod engine;
mod frame_sources;
mod sources;

pub use self::frame_sources::PackageSourceResolver;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use al_bc::snapshot::archive::{split_scopes, ObjectType, SnapshotArchive, Variable};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::dap::Result;

use self::engine::{Engine, Landing, LineKey, Step};
use super::{
    make_event, make_response, write_dap, NativeDapState, PendingBreakpoints, ResolvedObject,
};

const THREAD_ID: i64 = 1;
const THREAD_NAME: &str = "Session Id";
/// First id the host hands out for snappoints. Kept so ids look alike.
const FIRST_BREAKPOINT_ID: i64 = 268_439_396;
const VARIABLE_BASE: i64 = 1 << 18;
const EMPTY_NODE_TEXT: &str = "Variable information is only available on snappoints.";
const NO_FRAMES_TEXT: &str =
    "No available frames have been found. Starting from the first recorded frame.\n";
const END_TEXT: &str = "No more frames are available.\n";

/// The replay slot and the folder sources are written to.
pub(crate) struct ReplayState {
    session: Arc<Mutex<Option<ReplaySession>>>,
    sources_dir: PathBuf,
}

impl ReplayState {
    pub fn new(sources_dir: PathBuf) -> Self {
        ReplayState {
            session: Arc::new(Mutex::new(None)),
            sources_dir,
        }
    }
}

impl Default for ReplayState {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join("al-lsp-snapshot-sources"))
    }
}

/// Requests the replay answers itself.
pub(super) struct Reply {
    pub messages: Vec<Value>,
    /// The client is done: leave the server loop.
    pub done: bool,
}

pub(super) type Resolver<'a> = &'a (dyn Fn(&str, i64) -> Option<ResolvedObject> + Send + Sync);

pub(super) struct ReplaySession {
    archive: SnapshotArchive,
    engine: Engine,
    /// Where each object's source was written.
    files: HashMap<(ObjectType, i32), PathBuf>,
    /// The line shift of objects shown in a workspace file that declares
    /// several. BC records lines in the object's own unit, see
    /// [`crate::dap::bc_debug::object_line_shift`].
    shifts: HashMap<(ObjectType, i32), i64>,
    sources_dir: PathBuf,
    stop: Option<Landing>,
    ended: bool,
    handles: HashMap<i64, Vec<Variable>>,
    next_handle: i64,
    ids: HashMap<LineKey, i64>,
    next_id: i64,
    /// Per file, the id the client holds for each requested line, so a row
    /// that a later `setBreakpoints` sends again keeps its id.
    client_ids: HashMap<String, HashMap<i64, i64>>,
}

fn text_event(seq: &AtomicU64, text: &str) -> Value {
    make_event(
        seq,
        "output",
        Some(json!({ "category": "console", "output": text })),
    )
}

impl ReplaySession {
    pub(super) fn new(
        archive: SnapshotArchive,
        files: HashMap<(ObjectType, i32), PathBuf>,
        sources_dir: PathBuf,
    ) -> Self {
        let engine = Engine::new(archive.method_contexts());
        let mut s = ReplaySession {
            archive,
            engine,
            files,
            shifts: HashMap::new(),
            sources_dir,
            stop: None,
            ended: false,
            handles: HashMap::new(),
            next_handle: VARIABLE_BASE,
            ids: HashMap::new(),
            next_id: FIRST_BREAKPOINT_ID,
            client_ids: HashMap::new(),
        };
        let keys: Vec<LineKey> = s.engine.snappoints().to_vec();
        for k in keys {
            s.id_of(k);
        }
        s
    }

    /// Set the line shift of objects shown in workspace files.
    pub(super) fn with_line_shifts(mut self, shifts: HashMap<(ObjectType, i32), i64>) -> Self {
        self.shifts = shifts;
        self
    }

    fn shift_of(&self, object_type: ObjectType, number: i32) -> i64 {
        self.shifts
            .get(&(object_type, number))
            .copied()
            .unwrap_or(0)
    }

    /// A recorded 0-based line of an object to the 1-based line of the file shown.
    fn client_line(&self, line: u16, object_type: ObjectType, number: i32) -> i64 {
        i64::from(line) + 1 - self.shift_of(object_type, number)
    }

    fn id_of(&mut self, key: LineKey) -> i64 {
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.ids.insert(key, id);
        id
    }

    fn source_json(&self, object_type: ObjectType, number: i32, name: &str) -> Option<Value> {
        let path = self.files.get(&(object_type, number))?;
        Some(json!({
            "name": name,
            "path": path.to_string_lossy(),
            "sourceReference": 0,
        }))
    }

    /// `al/updateSnappointsEvent`: the snappoint lines, 0-based as the host
    /// sends them, in the file shown for the object. Microsoft's service
    /// takes the object's line offset off these too (`AdjustLineNumber`).
    pub(super) fn snappoints_event(&self, seq: &AtomicU64) -> Value {
        let items: Vec<Value> = self
            .engine
            .listed_snappoints()
            .iter()
            .map(|k| {
                let t = ObjectType::from_i8(k.object_type);
                let stem = sources::file_name(t, k.number);
                let stem = stem.strip_suffix(".al").unwrap_or(&stem).to_string();
                let source = self
                    .files
                    .get(&(t, k.number))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                json!({
                    "id": self.ids.get(k).copied().unwrap_or(0),
                    "verified": true,
                    "source": {
                        "name": stem,
                        "path": source,
                        "sourceReference": 0,
                        "presentationHint": 0,
                    },
                    "line": self.client_line(k.line, t, k.number) - 1,
                    "column": 0,
                    "endLine": 0,
                    "endColumn": 0,
                })
            })
            .collect();
        make_event(
            seq,
            "al/updateSnappointsEvent",
            Some(json!({ "breakpoints": items })),
        )
    }

    /// The recorded line a 1-based client line of a file stands for: a
    /// snapshot source by its registered path, anything else through the workspace
    /// index, which also gives the object's line shift.
    fn target_of(&self, path: &str, line: i64, resolve: Resolver<'_>) -> Option<LineKey> {
        let p = Path::new(path);
        let (object_type, number, shift) = if p.starts_with(&self.sources_dir) {
            let (t, n) = sources::object_of_file_name(&p.file_name()?.to_string_lossy())?;
            // A nested copy or a differently spelled id can parse to the
            // same object without being the source shown by this replay.
            if self.files.get(&(t, n))?.as_path() != p {
                return None;
            }
            (t.as_i8(), n, 0)
        } else if let Some(r) = resolve(path, line) {
            (i8::try_from(r.object_type).ok()?, r.object_id, r.line_shift)
        } else {
            // A frame file that the workspace index does not know, such as a
            // dependency package's source.
            // Only the workspace resolver can disambiguate a shared file
            // by line. HashMap iteration order cannot select the object.
            let mut matches = self.files.iter().filter(|(_, f)| f.as_path() == p);
            let (t, n) = matches.next()?.0;
            if matches.next().is_some() {
                return None;
            }
            (t.as_i8(), *n, self.shift_of(*t, *n))
        };
        let line = u16::try_from(line.checked_sub(1)?.checked_add(shift)?).ok()?;
        Some(LineKey {
            object_type,
            number,
            line,
        })
    }

    /// Apply a `setBreakpoints` request and build its response body.
    pub(super) fn set_breakpoints(
        &mut self,
        path: &str,
        lines: &[i64],
        resolve: Resolver<'_>,
    ) -> Value {
        self.set_breakpoints_with_ids(path, lines, resolve, &[])
    }

    /// [`Self::set_breakpoints`] where row `i` takes the id `given[i]` the
    /// client already holds. A line the client sent before keeps the id it
    /// was answered with, and the lines left out are forgotten.
    fn set_breakpoints_with_ids(
        &mut self,
        path: &str,
        lines: &[i64],
        resolve: Resolver<'_>,
        given: &[i64],
    ) -> Value {
        // Each line is resolved on its own: a file can declare several
        // objects, and each object counts lines in its own unit.
        let targets: Vec<Option<LineKey>> = lines
            .iter()
            .map(|l| self.target_of(path, *l, resolve))
            .collect();
        let results = self.engine.set_user_breakpoints(path, &targets);
        let known = self.client_ids.remove(path).unwrap_or_default();
        let mut kept = HashMap::new();
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let client_id = given.get(i).or_else(|| known.get(line)).copied();
            let (verified, id) = match (results.get(i), client_id) {
                (Some(r), Some(id)) if r.verified => (true, id),
                (Some(r), None) if r.verified => (true, self.id_of(r.key)),
                (_, id) => (false, id.unwrap_or(0)),
            };
            if id != 0 {
                kept.insert(*line, id);
            }
            out.push(json!({
                "id": id,
                "verified": verified,
                "source": { "path": path, "sourceReference": 0, "presentationHint": 0 },
                "line": line,
                "column": 0,
                "endLine": 0,
                "endColumn": 0,
                "message": if targets[i].is_none() {
                    "Cannot resolve this source and line to a unique object in the snapshot."
                } else {
                    ""
                },
            }));
        }
        if !kept.is_empty() {
            self.client_ids.insert(path.to_string(), kept);
        }
        json!({ "breakpoints": out })
    }

    /// Messages for a finished move.
    fn arrive(&mut self, seq: &AtomicU64, step: Step, out: &mut Vec<Value>) {
        self.handles.clear();
        self.next_handle = VARIABLE_BASE;
        match step {
            Step::Stopped(landing) => {
                if landing.start_over {
                    out.push(text_event(seq, NO_FRAMES_TEXT));
                }
                self.stop = Some(landing);
                let mut body = json!({
                    "reason": "step",
                    "threadId": THREAD_ID,
                    "allThreadsStopped": true,
                });
                if landing.exception {
                    body["reason"] = json!("exception");
                }
                out.push(make_event(seq, "stopped", Some(body)));
            }
            Step::Ended => {
                self.stop = None;
                self.ended = true;
                out.push(text_event(seq, END_TEXT));
                out.push(make_event(
                    seq,
                    "terminated",
                    Some(json!({ "restart": false })),
                ));
            }
        }
    }

    fn run(&mut self, command: &str) -> Option<Step> {
        if self.ended {
            return None;
        }
        Some(match command {
            "configurationDone" => self.engine.start(),
            "continue" => self.engine.cont(),
            "next" => self.engine.next(),
            "stepIn" => self.engine.step_in(),
            _ => self.engine.step_out(),
        })
    }

    /// Handle one request. `None` means this request is not the replay's.
    pub(super) fn handle(
        &mut self,
        seq: &AtomicU64,
        request_seq: i64,
        command: &str,
        args: &Value,
        resolve: Resolver<'_>,
    ) -> Option<Reply> {
        let ok = |body: Option<Value>| make_response(seq, request_seq, command, true, body, None);
        let mut messages = Vec::new();
        match command {
            "configurationDone" | "continue" | "next" | "stepIn" | "stepOut" => {
                let body = (command == "continue").then(|| json!({ "allThreadsContinued": true }));
                messages.push(ok(body));
                if let Some(step) = self.run(command) {
                    self.arrive(seq, step, &mut messages);
                }
            }
            "threads" => messages.push(ok(Some(
                json!({ "threads": [{ "id": THREAD_ID, "name": THREAD_NAME }] }),
            ))),
            "stackTrace" => {
                let body = self.stack_trace(args);
                messages.push(ok(Some(body)));
            }
            "scopes" => {
                let frame = args.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                messages.push(ok(Some(scopes(frame))));
            }
            "variables" => {
                let r = args
                    .get("variablesReference")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let list = self.variables_for(r);
                let body = json!({ "variables": self.render(&list) });
                messages.push(ok(Some(body)));
            }
            "evaluate" => {
                let expr = args.get("expression").and_then(Value::as_str).unwrap_or("");
                match self.evaluate(expr.trim()) {
                    Some(v) => messages.push(ok(Some(v))),
                    None => messages.push(make_response(
                        seq,
                        request_seq,
                        command,
                        false,
                        None,
                        Some(format!("Cannot evaluate '{expr}' in a snapshot replay")),
                    )),
                }
            }
            "setBreakpoints" => {
                let path = args
                    .pointer("/source/path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let lines: Vec<i64> = match args.get("breakpoints").and_then(Value::as_array) {
                    Some(b) => b
                        .iter()
                        .filter_map(|b| b.get("line").and_then(Value::as_i64))
                        .collect(),
                    None => args
                        .get("lines")
                        .and_then(Value::as_array)
                        .map(|l| l.iter().filter_map(Value::as_i64).collect())
                        .unwrap_or_default(),
                };
                let body = self.set_breakpoints(path, &lines, resolve);
                messages.push(ok(Some(body)));
            }
            "pause" => messages.push(ok(None)),
            "disconnect" | "terminate" => {
                messages.push(ok(None));
                if !self.ended {
                    messages.push(make_event(seq, "terminated", None));
                }
                return Some(Reply {
                    messages,
                    done: true,
                });
            }
            _ => return None,
        }
        Some(Reply {
            messages,
            done: false,
        })
    }

    fn stack_trace(&self, args: &Value) -> Value {
        let Some(stop) = self.stop else {
            return json!({ "stackFrames": [], "totalFrames": 0 });
        };
        let ctx = &self.archive.method_contexts()[stop.pos.ctx];
        let lc = &ctx.line_contexts[stop.pos.line];
        let mut frames = Vec::new();
        for (i, f) in ctx.frames.iter().enumerate() {
            let (span, id, name, object_name) = if i == 0 {
                (
                    lc.statement_span,
                    f.id,
                    if f.method_name.is_empty() {
                        ctx.method_name.as_str()
                    } else {
                        f.method_name.as_str()
                    },
                    f.object_name.as_str(),
                )
            } else {
                (
                    f.statement_span,
                    f.id,
                    f.method_name.as_str(),
                    f.object_name.as_str(),
                )
            };
            let mut frame = json!({
                "id": i,
                "name": name,
                "line": self.client_line(span.from.line, id.object_type, id.number),
                "column": u32::from(span.from.column) + 1,
                "endLine": self.client_line(span.to.line, id.object_type, id.number),
                "endColumn": u32::from(span.to.column) + 1,
            });
            if let Some(src) = self.source_json(id.object_type, id.number, object_name) {
                frame["source"] = src;
            }
            frames.push(frame);
        }
        if frames.is_empty() {
            // A context without recorded frames: show the context itself.
            let span = lc.statement_span;
            let (t, n) = (ctx.id.object_type, ctx.id.number);
            let mut frame = json!({
                "id": 0,
                "name": ctx.method_name,
                "line": self.client_line(span.from.line, t, n),
                "column": u32::from(span.from.column) + 1,
                "endLine": self.client_line(span.to.line, t, n),
                "endColumn": u32::from(span.to.column) + 1,
            });
            if let Some(src) = self.source_json(ctx.id.object_type, ctx.id.number, "") {
                frame["source"] = src;
            }
            frames.push(frame);
        }
        let total = frames.len();
        let start = args
            .get("startFrame")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(total as u64) as usize;
        let levels = args.get("levels").and_then(Value::as_u64).unwrap_or(0) as usize;
        let end = if levels == 0 {
            total
        } else {
            start.saturating_add(levels).min(total)
        };
        json!({ "stackFrames": frames[start..end], "totalFrames": total })
    }

    /// Variables of a scope reference or of a child handle.
    fn variables_for(&mut self, reference: i64) -> Vec<Variable> {
        if reference >= VARIABLE_BASE {
            return self.handles.get(&reference).cloned().unwrap_or_default();
        }
        let group = reference >> 16;
        let frame = reference & 0xffff;
        let empty = || {
            vec![Variable {
                name: "EmptyNodeMessage".to_string(),
                value: EMPTY_NODE_TEXT.to_string(),
                type_name: "String".to_string(),
                ..Variable::default()
            }]
        };
        if group == 3 {
            return Vec::new();
        }
        let Some(stop) = self.stop.filter(|_| frame == 0) else {
            return empty();
        };
        let ctx = &self.archive.method_contexts()[stop.pos.ctx];
        let lc = &ctx.line_contexts[stop.pos.line];
        let message = stop
            .exception
            .then(|| ctx.exception.as_ref().map(|e| e.message.clone()))
            .flatten();
        if lc.variables.is_empty() && message.is_none() {
            return empty();
        }
        let (mut locals, globals) = split_scopes(&lc.variables);
        if let Some(m) = message {
            // The host lists the message last, after the recorded locals.
            locals.push(Variable {
                name: "_ALException".to_string(),
                value: m,
                type_name: "String".to_string(),
                ..Variable::default()
            });
        }
        if group == 1 {
            globals
        } else {
            locals
        }
    }

    /// Turn variables into DAP variables, giving the ones with children a handle.
    fn render(&mut self, list: &[Variable]) -> Vec<Value> {
        list.iter()
            .map(|v| {
                let reference = self.handle_for(v);
                let mut j = json!({
                    "name": v.name,
                    "value": v.value,
                    "variablesReference": reference,
                });
                if !v.type_name.is_empty() {
                    j["type"] = json!(v.type_name);
                }
                j
            })
            .collect()
    }

    fn handle_for(&mut self, v: &Variable) -> i64 {
        if v.children.is_empty() {
            return 0;
        }
        let r = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(r, v.children.clone());
        r
    }

    fn evaluate(&mut self, expr: &str) -> Option<Value> {
        if expr.is_empty() {
            return None;
        }
        let locals = self.variables_for(2 << 16);
        let globals = self.variables_for(1 << 16);
        let v = locals
            .iter()
            .chain(globals.iter())
            .filter(|v| v.name != "EmptyNodeMessage")
            .find(|v| v.name.eq_ignore_ascii_case(expr))?
            .clone();
        let reference = self.handle_for(&v);
        let mut j = json!({ "result": v.value, "variablesReference": reference });
        if !v.type_name.is_empty() {
            j["type"] = json!(v.type_name);
        }
        Some(j)
    }
}

/// A relative `snapshotFileName` is relative to the project root, as in
/// `.zed/debug.json`, not to the adapter's working directory.
fn snapshot_zip_path(project_root: &Path, file_name: &str) -> PathBuf {
    let path = Path::new(file_name);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    }
}

fn scopes(frame: i64) -> Value {
    let frame = frame & 0xffff;
    json!({ "scopes": [
        { "name": "Globals", "variablesReference": (1 << 16) | frame, "expensive": true },
        { "name": "Locals", "variablesReference": (2 << 16) | frame, "expensive": true },
        { "name": "Database Statistics", "variablesReference": (3 << 16) | frame, "expensive": true },
    ] })
}

impl<F, Fut, R, P, C, CompileFut, A> NativeDapState<F, R, P, C, A>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    R: Fn(&str, i64) -> Option<ResolvedObject> + Send + Sync + 'static,
    P: Fn(i32, i32) -> Option<crate::dap::native_dap::ResolvedSource> + Send + Sync + 'static,
    C: Fn(PathBuf, bool) -> CompileFut + Send + Sync + 'static,
    CompileFut: std::future::Future<Output = std::result::Result<String, String>> + Send + 'static,
    A: Fn(&Path) -> std::result::Result<Option<PathBuf>, String> + Send + Sync + 'static,
{
    /// Route a request to the active replay. `Some(done)` when the replay
    /// answered, `None` when no replay is active or the request is not its own.
    pub(super) async fn dispatch_replay<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        command: &str,
        request_seq: i64,
        arguments: &Value,
    ) -> Result<Option<bool>> {
        let mut guard = self.replay.session.lock().await;
        let Some(session) = guard.as_mut() else {
            return Ok(None);
        };
        let Some(reply) = session.handle(
            &self.seq,
            request_seq,
            command,
            arguments,
            &self.resolve_object,
        ) else {
            return Ok(None);
        };
        for m in &reply.messages {
            write_dap(out, m).await?;
        }
        if reply.done {
            *guard = None;
        }
        Ok(Some(reply.done))
    }

    /// `launch` with `snapshotFileName`: read the zip, write its sources and
    /// start a replay. No compile, publish, token or attach.
    pub(super) async fn handle_replay_launch<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
        arguments: &Value,
    ) -> Result<()> {
        let zip = snapshot_zip_path(
            Path::new(&self.project_root),
            arguments
                .get("snapshotFileName")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let archive = {
            let zip = zip.clone();
            tokio::task::spawn_blocking(move || {
                let bytes = al_bc::regular_file::read_capped(
                    &zip,
                    al_bc::bc_client::MAX_BC_BINARY_RESPONSE_BYTES,
                )?;
                let archive = SnapshotArchive::from_bytes(&bytes)?;
                Ok::<_, al_bc::snapshot::archive::ArchiveError>((
                    archive,
                    sources::folder_name(&zip, &bytes),
                ))
            })
            .await
        };
        let (archive, folder) = match archive {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                return self
                    .reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("Cannot read snapshot {}: {e}", zip.display()),
                    )
                    .await;
            }
            Err(e) => {
                return self
                    .reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("Cannot read snapshot: {e}"),
                    )
                    .await;
            }
        };
        let dir = self.replay.sources_dir.join(folder);
        let (extracted, mut notices) = match sources::write_sources(&dir, &archive).await {
            Ok(f) => f,
            Err(e) => {
                return self
                    .reply_failure(
                        out,
                        request_seq,
                        command,
                        format!("Cannot write snapshot sources to {}: {e}", dir.display()),
                    )
                    .await;
            }
        };
        // Frame order of Microsoft's host: workspace file, the zip's source,
        // a dependency package's source, none.
        let chosen = frame_sources::choose(
            &archive,
            &extracted,
            &|t, n| (self.resolve_path)(t, n),
            &*self.package_source,
            &|p| std::fs::read_to_string(p).ok(),
        );
        notices.extend(chosen.notices);
        let mut session =
            ReplaySession::new(archive, chosen.files, dir).with_line_shifts(chosen.shifts);
        // Breakpoints sent before the launch wait in the shared pending map.
        let pending = std::mem::take(&mut *self.pending_breakpoints.lock().await);
        let messages = launch_messages(
            &mut session,
            pending,
            &self.resolve_object,
            &self.seq,
            (request_seq, command),
            &notices,
        );
        *self.replay.session.lock().await = Some(session);
        for message in &messages {
            write_dap(out, message).await?;
        }
        // A replay has no hub, so `initialized` follows the launch response.
        self.send_initialized(out).await?;
        Ok(())
    }
}

/// Sets the breakpoints queued before the launch in the replay and returns
/// their rows. Each row keeps the id the queued answer gave it, as
/// `apply_pending_breakpoints` does for a live session, and the session
/// keeps that id for the row.
pub(super) fn apply_queued_breakpoints(
    session: &mut ReplaySession,
    pending: PendingBreakpoints,
    resolve: Resolver<'_>,
) -> Vec<Value> {
    let mut all_rows = Vec::new();
    for (path, queued) in pending {
        let lines: Vec<i64> = queued.iter().map(|(line, _)| *line).collect();
        let ids: Vec<i64> = queued
            .ids
            .iter()
            .map(|id| i64::try_from(*id).unwrap_or(0))
            .collect();
        let body = session.set_breakpoints_with_ids(&path, &lines, resolve, &ids);
        all_rows.extend(body["breakpoints"].as_array().cloned().unwrap_or_default());
    }
    all_rows
}

/// The messages a replay launch writes, in write order: the launch response,
/// the snappoints event, one `breakpoint` event per breakpoint queued before
/// the launch, then the notices. Sequence numbers are taken in that order.
pub(super) fn launch_messages(
    session: &mut ReplaySession,
    pending: PendingBreakpoints,
    resolve: Resolver<'_>,
    seq: &AtomicU64,
    (request_seq, command): (i64, &str),
    notices: &[String],
) -> Vec<Value> {
    let rows = apply_queued_breakpoints(session, pending, resolve);
    let mut messages = vec![make_response(seq, request_seq, command, true, None, None)];
    messages.push(session.snappoints_event(seq));
    messages.extend(rows.into_iter().map(|row| {
        make_event(
            seq,
            "breakpoint",
            Some(json!({ "reason": "changed", "breakpoint": row })),
        )
    }));
    messages.extend(notices.iter().map(|text| text_event(seq, text)));
    messages
}
