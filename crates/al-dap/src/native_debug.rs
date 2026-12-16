//! Native debug session wrapper for CLI/daemon use.
//!
//! Wraps `BcDebugSession` with state the daemon needs that BC doesn't track:
//! breakpoint history, file→breakpoint-ID mapping, and hit counting.

use std::collections::{HashMap, VecDeque};

use crate::dap::bc_debug::position::{
    client_line_to_debugger, debugger_column_to_client, server_line_to_client,
};
use crate::dap::bc_debug::{BcDebugConfig, BcDebugSession};
use crate::dap::native_dap::breakpoints::ids_to_keep;
use crate::dap::types::*;
use crate::dap::Result;
use tracing::{info, warn};

/// Upper bound on the in-memory Break-event history. Long-running debug
/// sessions over hot loops can accumulate thousands of hits per minute;
/// without a cap, `history` grows unboundedly and the daemon's memory
/// climbs with it. Oldest entries are evicted first (FIFO), preserving
/// recent hits which are by far the most useful for the user.
const HISTORY_CAP: usize = 10_000;

/// The [`crate::dap::bc_debug::object_line_shift`] of a BC object, by object
/// type and number. 0 for an object the workspace does not know.
pub type LineShiftResolver = Box<dyn Fn(i32, i32) -> i64 + Send + Sync>;

pub struct NativeDebugSession {
    pub session: BcDebugSession,
    pub config: BcDebugConfig,
    /// file path → list of BC breakpoint IDs
    breakpoints: HashMap<String, Vec<i64>>,
    /// (object type, object number, zero-based server line) → BC breakpoint id,
    /// so a Break event can name the breakpoint it came from.
    armed: HashMap<(i32, i32, i64), i64>,
    history: VecDeque<BreakpointHit>,
    last_stack: Vec<serde_json::Value>,
    /// Object identity from the most recent Break callback. Kept separately
    /// from the user-facing file location because the debug hub reports BC
    /// object type/number, not a workspace path.
    last_object: Option<(i32, i32)>,
    /// BC only accepts DebugAdapterConfigurationDone after a concrete client
    /// has attached. Break-on-next web sessions attach asynchronously after
    /// the debug-context browser URL is opened, so configuration is deferred
    /// from `start` until event draining observes that callback.
    configured: bool,
    /// Set when the one configurationDone call was rejected. Every later
    /// command reports it. Microsoft's adapter has no retry either.
    configure_error: Option<String>,
    /// Breakpoints asked for before BC bound a client session, by file. BC
    /// answers AddBreakpoint with null until then (recorded on the CDX
    /// Sandbox, 2026-11-27). Microsoft's adapter sends setBreakpoints only
    /// after its `initialized` event, which follows HubConnected or
    /// OnAttachedToConnection (HubBasedDebuggerService.cs:117-120,148), so
    /// these are sent at that point, before configurationDone.
    queued: HashMap<String, QueuedBreakpoints>,
    /// Turns BC's lines in Break locations and stack frames back into file lines.
    line_shift: LineShiftResolver,
    /// The message of an `OnFatalDebuggerException` callback, cut to
    /// [`FATAL_MESSAGE_CHARS`] with control characters replaced. Every later
    /// command returns it as an error.
    fatal: Option<String>,
    /// Queued breakpoints BC refused when the session bound, as text for the
    /// next `state` answer.
    bind_warnings: Vec<String>,
}

/// The most characters of a server message kept for the CLI and MCP caller.
const FATAL_MESSAGE_CHARS: usize = 500;

/// `text` with control characters replaced by spaces, cut to `max` characters.
fn bounded_text(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}

/// What `set_breakpoints` was called with while no client session was bound.
struct QueuedBreakpoints {
    lines: Vec<(u32, Option<String>)>,
    object_type: i32,
    object_id: i32,
    line_shift: i64,
}

/// The reason a breakpoint set before the web client session binds is not
/// verified yet.
pub const QUEUED_BREAKPOINT_MESSAGE: &str = "queued: BC accepts breakpoints only after a web \
client session binds to this debug session. It is sent when the session opened from browserUrl \
connects";

/// Append a Break event to history with the configured cap. Pure (no `self`
/// dependency) so it unit-tests without standing up a `BcDebugSession`.
fn push_with_cap(history: &mut VecDeque<BreakpointHit>, hit: BreakpointHit, cap: usize) {
    history.push_back(hit);
    while history.len() > cap {
        history.pop_front();
    }
}

impl NativeDebugSession {
    /// Connect to BC and attach the debug session.
    ///
    /// `config` — BC server connection config (built from launch.json / debug.json).
    /// `access_token` — OAuth Bearer token for the BC tenant.
    pub async fn start(config: BcDebugConfig, access_token: &str) -> Result<Self> {
        Self::start_resolving(config, access_token, Box::new(|_, _| 0)).await
    }

    /// [`Self::start`] for a workspace whose files can declare several
    /// objects: `line_shift` gives each object's shift, so Break locations and
    /// stack frames report the line in the file.
    pub async fn start_resolving(
        config: BcDebugConfig,
        access_token: &str,
        line_shift: LineShiftResolver,
    ) -> Result<Self> {
        // A launch-style start: no hub `Attach` call. Microsoft's launch passes
        // attachOptions = null (DebugAdapterLaunchRequestHandlerBase.cs:~89),
        // and the Web client URL's debuggingcontext and sk bind the session.
        let session = BcDebugSession::connect(&config, access_token, false).await?;

        info!(connection_id = %session.connection_id, "Native debug session started");

        Ok(Self {
            session,
            config,
            breakpoints: HashMap::new(),
            armed: HashMap::new(),
            history: VecDeque::new(),
            last_stack: Vec::new(),
            last_object: None,
            configured: false,
            configure_error: None,
            queued: HashMap::new(),
            line_shift,
            fatal: None,
            bind_warnings: Vec::new(),
        })
    }

    /// Session identifier (SignalR connection ID).
    pub fn session_id(&self) -> &str {
        &self.session.connection_id
    }

    /// The debug context that puts a test run under this debugger.
    pub fn debug_context(&self) -> String {
        self.session.debug_context()
    }

    /// Set breakpoints for a file. Removes old breakpoints for the same file first.
    ///
    /// `object_type` and `object_id` come from the workspace file index — the caller
    /// resolves the AL file path to its BC object type + ID. `line_shift` is the
    /// object's [`crate::dap::bc_debug::object_line_shift`], 0 for a file with one object.
    ///
    /// Before BC binds a client session the breakpoints are queued and
    /// reported unverified with [`QUEUED_BREAKPOINT_MESSAGE`].
    pub async fn set_breakpoints(
        &mut self,
        file: &str,
        lines: &[(u32, Option<&str>)],
        object_type: i32,
        object_id: i32,
        line_shift: i64,
    ) -> Result<Vec<BreakpointInfo>> {
        self.drain_events().await?;
        if !self.session.is_attached().await {
            self.queued.insert(
                file.to_string(),
                QueuedBreakpoints {
                    lines: lines
                        .iter()
                        .map(|&(line, condition)| (line, condition.map(str::to_string)))
                        .collect(),
                    object_type,
                    object_id,
                    line_shift,
                },
            );
            return Ok(lines
                .iter()
                .map(|&(line, condition)| {
                    make_bp_info(
                        file,
                        line,
                        condition.unwrap_or(""),
                        0,
                        false,
                        Some(QUEUED_BREAKPOINT_MESSAGE.to_string()),
                    )
                })
                .collect());
        }
        self.queued.remove(file);
        self.arm_breakpoints(file, lines, object_type, object_id, line_shift)
            .await
    }

    /// Send AddBreakpoint for each line once a client session is bound.
    async fn arm_breakpoints(
        &mut self,
        file: &str,
        lines: &[(u32, Option<&str>)],
        object_type: i32,
        object_id: i32,
        line_shift: i64,
    ) -> Result<Vec<BreakpointInfo>> {
        let old_ids = self.breakpoints.remove(file).unwrap_or_default();
        let mut failed = Vec::new();
        for bp_id in &old_ids {
            if let Err(e) = self.session.remove_breakpoint(*bp_id).await {
                warn!(bp_id, error = %e.log_text(), "Failed to remove old breakpoint");
                failed.push(*bp_id);
            }
        }
        self.armed
            .retain(|_, id| !old_ids.contains(id) || failed.contains(id));

        let mut results = Vec::new();
        let mut new_ids = Vec::new();

        for &(line, condition) in lines {
            let cond = condition.unwrap_or("");
            // MCP/CLI source lines are one-based, like DAP clients.
            // DocumentHelper.cs:25-66: BC counts lines inside the object's own
            // compilation unit, see `object_line_shift`.
            let server_line = (client_line_to_debugger(i64::from(line), true) + line_shift).max(0);
            match self
                .session
                .add_breakpoint(object_type, object_id, server_line, 0, cond)
                .await
            {
                Ok(resp) => {
                    // AddBreakpoint returns a BreakpointDefinition
                    // (BreakpointDefinition.cs:9-27): `BreakpointId` and `ObjectId`
                    // are its only fields this client reads, there is no `Id`
                    // or `Verified`. A breakpoint BC placed has a non-zero id.
                    let bp_id = resp
                        .get("BreakpointId")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let verified = bp_id != 0;
                    let echoed_object = resp.get("ObjectId");
                    let object_matches = echoed_object.is_none_or(|echoed| {
                        let echoed_type = echoed.get("ObjectType").and_then(|value| value.as_i64());
                        let echoed_number =
                            echoed.get("ObjectNumber").and_then(|value| value.as_i64());
                        echoed_type == Some(i64::from(object_type))
                            && echoed_number == Some(i64::from(object_id))
                    });
                    if bp_id != 0 && object_matches {
                        new_ids.push(bp_id);
                        self.armed
                            .insert((object_type, object_id, server_line), bp_id);
                    } else if bp_id != 0 {
                        // BC coerces a camelCase ApplicationObjectIdWrapper to
                        // object 0/0 and still arms a live breakpoint. Leaving
                        // it on the server stops execution at a place the
                        // client believes has no breakpoint.
                        warn!(
                            bp_id,
                            line, "BC armed the breakpoint for a different object; removing it"
                        );
                        if let Err(e) = self.session.remove_breakpoint(bp_id).await {
                            warn!(bp_id, error = %e.log_text(), "Failed to remove mis-targeted breakpoint");
                        }
                    }
                    let message = if !verified {
                        Some(format!("BC returned no breakpoint id, answer: {resp}"))
                    } else if !object_matches {
                        Some("BC armed the breakpoint for a different object".to_string())
                    } else {
                        None
                    };
                    results.push(make_bp_info(
                        file,
                        line,
                        cond,
                        bp_id,
                        verified && object_matches,
                        message,
                    ));
                }
                Err(e) => {
                    warn!(line, error = %e.log_text(), "Failed to add breakpoint");
                    // The server error text is the reason the CLI shows (journey-08).
                    results.push(make_bp_info(
                        file,
                        line,
                        cond,
                        0,
                        false,
                        Some(e.to_string()),
                    ));
                }
            }
        }

        let kept = ids_to_keep(&old_ids, &failed, &new_ids);
        if !kept.is_empty() {
            self.breakpoints.insert(file.to_string(), kept);
        }

        Ok(results)
    }

    /// drain any server-push events that arrived since the last
    /// daemon command and update local state (history of breakpoint hits)
    /// before stateful queries run. Without this, `state()` sees
    /// `is_stopped == false` and an empty `history` even though a Break
    /// event landed in the SignalR pending queue between commands.
    ///
    /// Returns an error once configurationDone has been rejected
    /// [`MAX_CONFIGURE_ATTEMPTS`] times: breakpoints never bind after that, so
    /// every command reports the configuration failure instead of behaving as
    /// if the session were healthy.
    async fn drain_events(&mut self) -> Result<()> {
        // First, anything `invoke()` buffered while we were busy.
        let pending = self.session.flush_pending_events().await;
        // Then anything that arrived on the SignalR channel since.
        let pushed = self.session.try_drain_push_events().await;
        let mut next_seq = self.history.back().map(|h| h.seq + 1).unwrap_or(1);
        for event in pending.into_iter().chain(pushed) {
            if let crate::dap::bc_debug::BcEvent::FatalError { message } = &event {
                warn!(
                    length = message.len(),
                    "native_debug: Business Central reported a fatal debugger error"
                );
                self.fatal = Some(bounded_text(message, FATAL_MESSAGE_CHARS));
                continue;
            }
            if let crate::dap::bc_debug::BcEvent::Break {
                reason,
                location,
                frames,
                ..
            } = event
            {
                self.last_stack = frames;
                self.last_object = None;
                // Use the actual break site carried by the BC Break event's top
                // StackFrame so history records the real stop position instead
                // of a stale copy of the previous entry. The daemon doesn't
                // resolve BC object ids to workspace file paths, so `file` stays
                // empty; line/column/procedure now reflect the genuine location.
                let debugger_line = location.as_ref().map_or(0, |loc| i64::from(loc.line));
                let location = match location {
                    Some(loc) => {
                        self.last_object = loc.object_type.zip(loc.object_number);
                        let shift = self.last_object.map_or(0, |(object_type, object_id)| {
                            (self.line_shift)(object_type, object_id)
                        });
                        Location {
                            file: String::new(),
                            line: client_line_u32(server_line_to_client(
                                i64::from(loc.line),
                                true,
                                shift,
                            )),
                            column: debugger_column_to_client(i64::from(loc.column), true) as u32,
                            procedure: loc.procedure,
                        }
                    }
                    None => Location {
                        file: String::new(),
                        line: 0,
                        column: 0,
                        procedure: None,
                    },
                };
                let breakpoint_id = self
                    .last_object
                    .and_then(|(object_type, object_id)| {
                        self.armed
                            .get(&(object_type, object_id, debugger_line))
                            .copied()
                    })
                    .unwrap_or(0);
                push_with_cap(
                    &mut self.history,
                    BreakpointHit {
                        seq: next_seq,
                        breakpoint_id,
                        timestamp: format_event_timestamp(std::time::SystemTime::now()),
                        location,
                        variables: Vec::new(),
                    },
                    HISTORY_CAP,
                );
                next_seq += 1;
                tracing::debug!(reason = %reason, "native_debug: recorded Break event in history");
            }
        }

        // BC binds the session when OnAttachedToConnection arrives. Send
        // configurationDone once after that callback, as Microsoft's adapter
        // does after its `initialized` event. A rejection is final.
        if !self.configured
            && self.configure_error.is_none()
            && self.fatal.is_none()
            && self.session.is_attached().await
        {
            for (file, queued) in std::mem::take(&mut self.queued) {
                let lines: Vec<(u32, Option<&str>)> = queued
                    .lines
                    .iter()
                    .map(|(line, condition)| (*line, condition.as_deref()))
                    .collect();
                let armed = self
                    .arm_breakpoints(
                        &file,
                        &lines,
                        queued.object_type,
                        queued.object_id,
                        queued.line_shift,
                    )
                    .await?;
                for info in armed {
                    if info.verified {
                        info!(file = %info.file, line = info.line, id = info.id, "queued breakpoint armed");
                    } else {
                        warn!(file = %info.file, line = info.line, "queued breakpoint not armed");
                        self.bind_warnings.push(format!(
                            "The breakpoint at {}:{} was not armed when the session bound: {}",
                            info.file,
                            info.line,
                            bounded_text(
                                info.message.as_deref().unwrap_or("no reason given"),
                                FATAL_MESSAGE_CHARS
                            )
                        ));
                    }
                }
            }
            match self.session.configuration_done(&self.config).await {
                Ok(()) => {
                    self.configured = true;
                    info!("Native debug session configured after client attach");
                }
                Err(error) => {
                    warn!(error = %error.log_text(), "configurationDone rejected; breakpoints stay inert");
                    self.configure_error = Some(error.to_string());
                }
            }
        }

        if let Some(message) = &self.fatal {
            return Err(crate::dap::DapError::ServerError(format!(
                "Business Central reported a fatal debugger error, so the session no longer runs: {message}. Run `debug stop`, then start again"
            )));
        }
        if let Some(message) = &self.configure_error {
            return Err(crate::dap::DapError::ConfigurationFailed {
                message: message.clone(),
            });
        }
        Ok(())
    }

    /// The queued breakpoints BC refused when the session bound, each
    /// returned once.
    pub fn take_bind_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.bind_warnings)
    }

    /// Handle BC callbacks that arrived since the last call, which arms the
    /// queued breakpoints and sends configurationDone once BC binds a client
    /// session. Returns true once that is done or was rejected, so a caller
    /// polling this can stop. BC runs the bound session's code without
    /// waiting for configurationDone (CDX Sandbox, 2026-11-27), so the CLI
    /// daemon calls this on a timer instead of waiting for the next command.
    pub async fn bind_pending(&mut self) -> bool {
        if let Err(error) = self.drain_events().await {
            tracing::debug!(error = %error.log_text(), "debug session bind failed");
        }
        self.configured || self.configure_error.is_some() || self.fatal.is_some()
    }

    pub async fn state(&mut self) -> Result<DebugState> {
        self.drain_events().await?;
        let is_stopped = self.session.is_stopped().await;
        let status = if is_stopped {
            SessionStatus::Paused
        } else {
            SessionStatus::Running
        };

        let mut variables = Vec::new();
        if is_stopped {
            if let Ok(vars_json) = self.session.variables(0).await {
                variables = parse_bc_variables(&vars_json);
                if let Some(hit) = self.history.back_mut() {
                    hit.variables = variables.clone();
                }
            }
        }

        Ok(DebugState {
            status,
            session_id: self.session.connection_id.clone(),
            location: self.history.back().map(|h| h.location.clone()),
            stack: if is_stopped {
                parse_bc_stack(&self.last_stack, &*self.line_shift)
            } else {
                Vec::new()
            },
            variables,
            thread_id: Some(1),
        })
    }

    /// BC object type/number for the most recent stop, when the Break callback
    /// carried an `ApplicationObjectId`.
    pub fn current_object(&self) -> Option<(i32, i32)> {
        self.last_object
    }

    /// Return the BC call stack for the current stop. This keeps the native BC
    /// wire fields intact and adds `frameId` (the zero-based array index) so an
    /// agent can feed a selected frame straight into variables/globals/expand
    /// or eval without reverse-engineering the DAP frontend's mapping. A frame
    /// with a `StatementSpan` line also gets `fileLine`, the one-based line in
    /// the AL file that `state` shows. BC's `StatementSpan` lines are zero
    /// based and count inside the object.
    pub async fn stack(&mut self) -> Result<serde_json::Value> {
        self.drain_events().await?;
        let parsed = parse_bc_stack(&self.last_stack, &*self.line_shift);
        let mut frames = serde_json::Value::Array(self.last_stack.clone());
        if let Some(array) = frames.as_array_mut() {
            for (frame_id, frame) in array.iter_mut().enumerate() {
                let has_line = frame
                    .pointer("/StatementSpan/From/Line")
                    .is_some_and(serde_json::Value::is_i64);
                if let Some(object) = frame.as_object_mut() {
                    object.insert("frameId".to_string(), serde_json::json!(frame_id));
                    if let Some(line) = parsed.get(frame_id).filter(|_| has_line) {
                        object.insert("fileLine".to_string(), serde_json::json!(line.line));
                    }
                }
            }
        }
        Ok(frames)
    }

    /// Return locals for a specific BC stack frame.
    pub async fn variables(&mut self, frame_id: i64) -> Result<Vec<Variable>> {
        self.drain_events().await?;
        let value = self.session.variables(frame_id).await?;
        Ok(parse_bc_variables(&value))
    }

    /// Return globals for a specific BC stack frame.
    pub async fn globals(&mut self, frame_id: i64) -> Result<Vec<Variable>> {
        self.drain_events().await?;
        let value = self.session.globals(frame_id).await?;
        Ok(parse_bc_variables(&value))
    }

    /// Expand a structured variable path for a specific BC stack frame.
    pub async fn expand(&mut self, frame_id: i64, path: &str) -> Result<Vec<Variable>> {
        self.drain_events().await?;
        let value = self.session.expand_node(frame_id, path).await?;
        Ok(parse_bc_variables(&value))
    }

    pub async fn eval(&self, expr: &str) -> Result<EvalResult> {
        self.eval_at(0, expr).await
    }

    /// Evaluate in an explicit BC stack frame. `eval()` remains the frame-zero
    /// convenience used by existing CLI callers.
    pub async fn eval_at(&self, frame_id: i64, expr: &str) -> Result<EvalResult> {
        let result = self.session.evaluate(frame_id, expr).await?;

        let value = result
            .get("Value")
            .or_else(|| result.get("value"))
            .or_else(|| result.get("Summary"))
            .or_else(|| result.get("summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let type_name = result
            .get("TypeName")
            .or_else(|| result.get("typeName"))
            .or_else(|| result.get("Type"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        Ok(EvalResult {
            result: value,
            type_name,
        })
    }

    /// Continue execution after a breakpoint (BreakpointExitReason=0).
    pub async fn continue_exec(&mut self) -> Result<DebugState> {
        // drain pending events so any Break that fired between the
        // user's last command and `continue` is recorded in history before
        // we tell BC to resume.
        self.drain_events().await?;
        self.session
            .continue_execution(serde_json::json!(0))
            .await?;
        // Return running state immediately — next state() call will show updated position
        Ok(DebugState {
            status: SessionStatus::Running,
            session_id: self.session.connection_id.clone(),
            location: None,
            stack: Vec::new(),
            variables: Vec::new(),
            thread_id: Some(1),
        })
    }

    /// BC's `SetBreakpointResponse` controls step type via BreakpointExitReason:
    /// 0=Continue, 1=StepOver, 2=StepIn, 3=StepOut.
    pub async fn step(&mut self, step_type: &str) -> Result<DebugState> {
        self.drain_events().await?;
        match step_type {
            "in" => self.session.step_in().await?,
            "out" => self.session.step_out().await?,
            _ => self.session.step_over().await?,
        }
        Ok(DebugState {
            status: SessionStatus::Running,
            session_id: self.session.connection_id.clone(),
            location: None,
            stack: Vec::new(),
            variables: Vec::new(),
            thread_id: Some(1),
        })
    }

    pub fn history(&self, var_filter: Option<&str>) -> Vec<&BreakpointHit> {
        match var_filter {
            Some(filter) => self
                .history
                .iter()
                .filter(|h| {
                    h.variables
                        .iter()
                        .any(|v| v.name.eq_ignore_ascii_case(filter))
                })
                .collect(),
            None => self.history.iter().collect(),
        }
    }

    /// Detach the debug session.
    ///
    /// A failure here means BC still has a debugger attached, so it reaches the
    /// caller instead of being logged and discarded.
    pub async fn stop(&mut self) -> Result<()> {
        self.session.stop_debugging().await.inspect_err(|error| {
            warn!(error = %error.log_text(), "stop_debugging failed during shutdown");
        })?;
        info!("Native debug session stopped");
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl NativeDebugSession {
    /// Test-only: wrap an already-constructed (fake) `BcDebugSession` without
    /// running the real connect / attach / configuration_done network handshake
    /// that [`NativeDebugSession::start`] performs. Uses the identical field
    /// initialisers `start` does, so it introduces no new runtime behaviour.
    /// Compiled under `cfg(test)` and the `test-support` feature.
    fn from_parts(session: BcDebugSession, config: BcDebugConfig) -> Self {
        Self {
            session,
            config,
            breakpoints: HashMap::new(),
            armed: HashMap::new(),
            history: VecDeque::new(),
            last_stack: Vec::new(),
            last_object: None,
            configured: false,
            configure_error: None,
            queued: HashMap::new(),
            line_shift: Box::new(|_, _| 0),
            fatal: None,
            bind_warnings: Vec::new(),
        }
    }

    /// Test-only: a session with `config` and no live connection, for tests in
    /// other crates. `start` needs a Business Central connection, so it cannot
    /// serve as the fixture.
    pub fn test_with_config(config: BcDebugConfig) -> Self {
        Self::from_parts(
            BcDebugSession::test_disconnected_owned("test-connection"),
            config,
        )
    }

    /// Test-only: a session with `config` whose hub answers every call,
    /// StopDebugging included, with the error `error`. Needs a tokio runtime.
    pub fn test_refusing_with_config(config: BcDebugConfig, error: &str) -> Self {
        Self::from_parts(
            BcDebugSession::test_refusing("test-connection", error),
            config,
        )
    }

    /// Test-only: [`Self::test_refusing_with_config`] that also returns the
    /// targets of the calls the hub received, in order.
    pub fn test_refusing_recorded_with_config(
        config: BcDebugConfig,
        error: &str,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (session, targets) = BcDebugSession::test_refusing_recorded("test-connection", error);
        (Self::from_parts(session, config), targets)
    }

    /// Test-only: a session with `config` whose hub answers no call. Needs a
    /// tokio runtime.
    pub fn test_silent_with_config(config: BcDebugConfig) -> Self {
        Self::from_parts(BcDebugSession::test_silent("test-connection"), config)
    }

    /// Test-only: a session with `config` that is attached, whose hub never
    /// answers configurationDone and answers every other call. Returns the
    /// targets the hub received. Needs a tokio runtime.
    pub fn test_bind_stalled_with_config(
        config: BcDebugConfig,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (session, targets) = BcDebugSession::test_bind_stalled("test-connection");
        (Self::from_parts(session, config), targets)
    }
}

#[cfg(test)]
impl NativeDebugSession {
    /// Test-only: pre-populate the Break-event history so the pure `history()`
    /// filter / ordering logic can be exercised directly. `drain_events`
    /// records hits with empty `variables`, so the variable-name filter branch
    /// is otherwise unreachable from a real Break event. Goes through the same
    /// `push_with_cap` the production path uses.
    fn seed_history(&mut self, hits: impl IntoIterator<Item = BreakpointHit>) {
        for h in hits {
            push_with_cap(&mut self.history, h, HISTORY_CAP);
        }
    }
}

fn make_bp_info(
    file: &str,
    line: u32,
    condition: &str,
    id: i64,
    verified: bool,
    message: Option<String>,
) -> BreakpointInfo {
    BreakpointInfo {
        id,
        file: file.to_string(),
        line,
        condition: if condition.is_empty() {
            None
        } else {
            Some(condition.to_string())
        },
        verified,
        message,
    }
}

fn parse_bc_variables(json: &serde_json::Value) -> Vec<Variable> {
    let arr = match json.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };

    arr.iter().filter_map(parse_bc_variable).collect()
}

fn parse_bc_variable(node: &serde_json::Value) -> Option<Variable> {
    let name = node
        .get("Name")
        .or_else(|| node.get("name"))
        .and_then(|v| v.as_str())?
        .to_string();
    let value = node
        .get("Value")
        .or_else(|| node.get("value"))
        .or_else(|| node.get("Summary"))
        .or_else(|| node.get("summary"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let type_name = node
        .get("TypeName")
        .or_else(|| node.get("typeName"))
        .or_else(|| node.get("Type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fields = node
        .get("Children")
        .or_else(|| node.get("children"))
        .and_then(|value| value.as_array())
        .map(|children| children.iter().filter_map(parse_bc_variable).collect())
        .unwrap_or_default();
    Some(Variable {
        name,
        value,
        type_name,
        fields,
    })
}

/// Frames for the MCP stack view from the Break callback's `StackFrame[]`
/// (StackFrame.cs: `MethodName`, `ObjectName`, `StatementSpan.From`). MCP
/// clients count lines and columns from 1, like a DAP client with
/// `linesStartAt1`. Each frame's line has its object's line shift taken off.
fn parse_bc_stack(
    frames: &[serde_json::Value],
    line_shift: &dyn Fn(i32, i32) -> i64,
) -> Vec<StackFrame> {
    frames
        .iter()
        .enumerate()
        .map(|(id, frame)| {
            let from = frame.get("StatementSpan").and_then(|span| span.get("From"));
            let object_id = frame.get("ObjectId");
            let object_number = |key: &str| {
                object_id
                    .and_then(|value| value.get(key))
                    .and_then(|value| value.as_i64())
                    .and_then(|value| i32::try_from(value).ok())
            };
            let shift = object_number("ObjectType")
                .zip(object_number("ObjectNumber"))
                .map_or(0, |(object_type, object_id)| {
                    line_shift(object_type, object_id)
                });
            StackFrame {
                id: id as i64,
                name: frame
                    .get("MethodName")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string(),
                source: frame
                    .get("ObjectName")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                line: from
                    .and_then(|value| value.get("Line"))
                    .and_then(|value| value.as_i64())
                    .map(|value| client_line_u32(server_line_to_client(value, true, shift)))
                    .unwrap_or(0),
                column: from
                    .and_then(|value| value.get("Column"))
                    .and_then(|value| value.as_i64())
                    .map(|value| debugger_column_to_client(value, true) as u32)
                    .unwrap_or(0),
            }
        })
        .collect()
}

/// A client line as `u32`. A negative result of a stale shift becomes 0.
fn client_line_u32(line: i64) -> u32 {
    u32::try_from(line.max(0)).unwrap_or(u32::MAX)
}

/// render a SystemTime as a UTC ISO-8601 timestamp without pulling in
/// chrono. Resolution is
/// seconds — fine-grained ordering inside a single second is preserved by
/// the BreakpointHit::seq counter.
fn format_event_timestamp(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let hms = secs % 86_400;
    let h = hms / 3600;
    let m = (hms % 3600) / 60;
    let s = hms % 60;
    let (y, mo, d) = days_to_civil(days + 719_468);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Howard Hinnant's days_from_civil inverse: convert "days from 0000-03-01"
/// (with March being month 1 of the year) to a Gregorian (year, month, day).
/// Reference: https://howardhinnant.github.io/date_algorithms.html
fn days_to_civil(z: i64) -> (i32, u32, u32) {
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

#[cfg(test)]
mod timestamp_tests {
    use super::format_event_timestamp;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn epoch_renders_as_1970() {
        assert_eq!(format_event_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn output_has_iso8601_shape() {
        // The algorithm here is hand-rolled to avoid a chrono / time dep
        // (see comment on `days_to_civil`). Rather than pinning a specific
        // exotic date — these calendar-arithmetic helpers are notoriously
        // off-by-one and the specific Y/M/D doesn't materially affect the
        // BreakpointHit history's usefulness — we lock in the SHAPE so a
        // future bug that breaks the pattern is caught.
        let t = UNIX_EPOCH + Duration::from_secs(1_778_160_318);
        let out = format_event_timestamp(t);
        assert_eq!(out.len(), 20, "{out}");
        // Bytes 4 / 7 must be '-', byte 10 must be 'T', bytes 13/16 must be ':',
        // byte 19 must be 'Z'.
        let b = out.as_bytes();
        assert_eq!(b[4], b'-');
        assert_eq!(b[7], b'-');
        assert_eq!(b[10], b'T');
        assert_eq!(b[13], b':');
        assert_eq!(b[16], b':');
        assert_eq!(b[19], b'Z');
    }

    #[test]
    fn time_before_epoch_does_not_panic() {
        // Negative: SystemTime values before epoch should clamp to "1970…"
        // rather than panic on negative duration.
        let t = UNIX_EPOCH
            .checked_sub(Duration::from_secs(10))
            .unwrap_or(UNIX_EPOCH);
        let s = format_event_timestamp(t);
        assert!(s.starts_with("19") || s.starts_with("20"));
    }

    #[test]
    fn known_seconds_render_exact_date_and_time() {
        let t = UNIX_EPOCH + Duration::from_secs(1_778_160_318);
        assert_eq!(format_event_timestamp(t), "2026-05-07T13:25:18Z");
    }

    #[test]
    fn second_day_after_epoch() {
        // Boundary: exactly one day past epoch must roll the day, not the month.
        let t = UNIX_EPOCH + Duration::from_secs(86_400);
        assert_eq!(format_event_timestamp(t), "1970-01-02T00:00:00Z");
    }

    #[test]
    fn leap_day_2000_renders_feb_29() {
        // Year 2000 is divisible by 400 → a leap year → Feb 29 exists. This is
        // the classic case the Gregorian "century rule" gets wrong; it forces
        // the `m <= 2 ? y+1` year-correction branch in days_to_civil.
        let t = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(format_event_timestamp(t), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn non_leap_century_2100_has_no_feb_29() {
        // Year 2100 is divisible by 100 but NOT 400 → NOT a leap year. The day
        // that would be "Feb 29" must render as "Feb 28". A naive leap rule
        // (every 4 years) would render 02-29 here — this test catches that.
        let t = UNIX_EPOCH + Duration::from_secs(4_107_456_000);
        assert_eq!(format_event_timestamp(t), "2100-02-28T00:00:00Z");
    }

    #[test]
    fn march_first_crosses_month_boundary() {
        // March 1 is where Hinnant's "year starts in March" internal calendar
        // wraps back to the real January. Pins the month-rollover edge.
        let t = UNIX_EPOCH + Duration::from_secs(1_583_020_800);
        assert_eq!(format_event_timestamp(t), "2020-03-01T00:00:00Z");
    }
}

#[cfg(test)]
mod days_to_civil_tests {
    use super::days_to_civil;

    // `days_to_civil` takes days since 0000-03-01 (Hinnant's epoch). The
    // Unix-epoch offset is 719_468, so `719_468 + n` is "n days after
    // 1970-01-01". Testing the helper directly nails down the month-index
    // remap (`mp < 10 ? mp+3 : mp-9`) and the year correction independently of
    // the timestamp formatter.
    const UNIX_OFFSET: i64 = 719_468;

    #[test]
    fn unix_epoch_is_1970_01_01() {
        assert_eq!(days_to_civil(UNIX_OFFSET), (1970, 1, 1));
    }

    #[test]
    fn january_uses_high_month_index_branch() {
        // Jan/Feb come from mp >= 10 (the `mp - 9` branch) because Hinnant's
        // internal year starts in March. Jan 31 1970 is 30 days after epoch.
        assert_eq!(days_to_civil(UNIX_OFFSET + 30), (1970, 1, 31));
    }

    #[test]
    fn december_uses_low_month_index_branch() {
        // December comes from mp < 10 (the `mp + 3` branch). Dec 31 1970 is
        // day 364 (1970 is not a leap year).
        assert_eq!(days_to_civil(UNIX_OFFSET + 364), (1970, 12, 31));
    }

    #[test]
    fn handles_pre_epoch_negative_internal_days() {
        // z can be < 0 inside the function's own era math even though the
        // formatter clamps before calling it. Year 0001-01-01 is a deep
        // negative offset and must not panic or misclassify the era.
        // (Cross-checked: 0001-01-01 is 719_162 days before the Hinnant epoch.)
        let (y, m, d) = days_to_civil(UNIX_OFFSET - 719_162);
        assert_eq!((y, m, d), (1, 1, 1));
    }
}

#[cfg(test)]
mod history_cap_tests {
    use super::{push_with_cap, HISTORY_CAP};
    use crate::dap::types::{BreakpointHit, Location};
    use std::collections::VecDeque;

    fn hit(seq: u32) -> BreakpointHit {
        BreakpointHit {
            seq,
            breakpoint_id: 0,
            timestamp: String::new(),
            location: Location {
                file: String::new(),
                line: 0,
                column: 0,
                procedure: None,
            },
            variables: Vec::new(),
        }
    }

    #[test]
    fn under_cap_keeps_everything() {
        let mut h = VecDeque::new();
        for i in 0..5 {
            push_with_cap(&mut h, hit(i), 10);
        }
        assert_eq!(h.len(), 5);
        assert_eq!(h.front().unwrap().seq, 0);
        assert_eq!(h.back().unwrap().seq, 4);
    }

    #[test]
    fn at_cap_evicts_oldest_first() {
        // Positive: at exactly the cap, push evicts the FIFO head and
        // keeps the most recent entries — what a debugging user wants.
        let mut h = VecDeque::new();
        let cap = 3;
        for i in 0..5 {
            push_with_cap(&mut h, hit(i), cap);
        }
        assert_eq!(h.len(), cap);
        let seqs: Vec<_> = h.iter().map(|h| h.seq).collect();
        assert_eq!(seqs, vec![2, 3, 4]);
    }

    #[test]
    fn cap_zero_drops_input() {
        // Edge: a zero cap means "never retain". The push lands and is
        // immediately evicted. Documents the saturating semantics so a
        // future ill-considered config knob can't accidentally smuggle
        // unbounded growth back in via `cap=0`.
        let mut h = VecDeque::new();
        push_with_cap(&mut h, hit(7), 0);
        assert!(h.is_empty());
    }

    #[test]
    fn default_cap_drops_at_documented_bound() {
        // Tripwire: at the live HISTORY_CAP, the oldest hit is evicted on
        // the (cap+1)-th push. Detects "raised the cap to u64::MAX-style"
        // edits as test failures rather than as production memory bugs.
        let mut h = VecDeque::new();
        for i in 0..HISTORY_CAP as u32 {
            push_with_cap(&mut h, hit(i), HISTORY_CAP);
        }
        assert_eq!(h.len(), HISTORY_CAP);
        push_with_cap(&mut h, hit(HISTORY_CAP as u32), HISTORY_CAP);
        assert_eq!(h.len(), HISTORY_CAP);
        assert_eq!(h.front().unwrap().seq, 1);
        assert_eq!(h.back().unwrap().seq, HISTORY_CAP as u32);
    }
}

#[cfg(test)]
mod make_bp_info_tests {
    use super::make_bp_info;

    #[test]
    fn empty_condition_normalises_to_none() {
        // The set_breakpoints path passes `condition.unwrap_or("")`, so an
        // unconditional breakpoint arrives here as "". That must serialise as
        // `condition: None`, not `Some("")` — clients distinguish "no condition"
        // from "empty condition expression".
        let info = make_bp_info("src/Foo.al", 42, "", 7, true, None);
        assert_eq!(info.condition, None);
        assert_eq!(info.id, 7);
        assert_eq!(info.file, "src/Foo.al");
        assert_eq!(info.line, 42);
        assert!(info.verified);
    }

    #[test]
    fn non_empty_condition_is_preserved() {
        let info = make_bp_info("src/Bar.al", 10, "x > 5", 3, true, None);
        assert_eq!(info.condition.as_deref(), Some("x > 5"));
    }

    #[test]
    fn failed_breakpoint_records_zero_id_and_unverified() {
        // Error path mirror: when add_breakpoint fails, set_breakpoints builds
        // an info with id=0 / verified=false so the client sees the breakpoint
        // was rejected rather than silently dropping it.
        let info = make_bp_info(
            "src/Baz.al",
            1,
            "",
            0,
            false,
            Some("no object 50141".to_string()),
        );
        assert_eq!(info.id, 0);
        assert!(!info.verified);
        assert_eq!(info.condition, None);
        assert_eq!(info.message.as_deref(), Some("no object 50141"));
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["message"], "no object 50141");
    }
}

#[cfg(test)]
mod parse_bc_variables_tests {
    use super::{parse_bc_stack, parse_bc_variables};
    use serde_json::json;

    #[test]
    fn parses_pascal_case_local_nodes() {
        // BC's newer servers return PascalCase keys. The happy path: a fully
        // populated LocalNode becomes a Variable with name/value/type.
        let json = json!([
            { "Name": "Customer", "Value": "10000", "TypeName": "Record" }
        ]);
        let vars = parse_bc_variables(&json);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].name, "Customer");
        assert_eq!(vars[0].value, "10000");
        assert_eq!(vars[0].type_name, "Record");
        assert!(vars[0].fields.is_empty());
    }

    #[test]
    fn parses_camel_case_keys() {
        // Older BC servers use camelCase. Both spellings must be accepted so
        // variable inspection works regardless of server version.
        let json = json!([
            { "name": "i", "value": "5", "typeName": "Integer" }
        ]);
        let vars = parse_bc_variables(&json);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].name, "i");
        assert_eq!(vars[0].value, "5");
        assert_eq!(vars[0].type_name, "Integer");
    }

    #[test]
    fn type_falls_back_to_bare_type_key() {
        // The parser tries TypeName, then typeName, then "Type". This locks in
        // that third fallback so a server emitting only "Type" still yields the
        // type instead of an empty string.
        let json = json!([
            { "Name": "amt", "Value": "1.0", "Type": "Decimal" }
        ]);
        let vars = parse_bc_variables(&json);
        assert_eq!(vars[0].type_name, "Decimal");
    }

    #[test]
    fn node_without_name_is_skipped() {
        // Edge: a node missing its Name (the only required key — note the `?`
        // in the filter_map) is dropped entirely rather than producing a
        // nameless variable. The well-formed sibling survives.
        let json = json!([
            { "Value": "orphan" },
            { "Name": "keep", "Value": "v" }
        ]);
        let vars = parse_bc_variables(&json);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].name, "keep");
    }

    #[test]
    fn missing_value_and_type_default_to_empty() {
        // A node with only a Name is still a valid variable — value and type
        // default to "" rather than being dropped.
        let json = json!([{ "Name": "flag" }]);
        let vars = parse_bc_variables(&json);
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].name, "flag");
        assert_eq!(vars[0].value, "");
        assert_eq!(vars[0].type_name, "");
    }

    #[test]
    fn parses_current_bc_summary_and_children_shape() {
        let json = json!([{
            "Name": "Customer",
            "Summary": "Record Customer",
            "TypeName": "Record Customer",
            "Children": [{
                "Name": "No.",
                "Summary": "10000",
                "TypeName": "Code[20]"
            }]
        }]);

        let vars = parse_bc_variables(&json);
        assert_eq!(vars[0].value, "Record Customer");
        assert_eq!(vars[0].fields.len(), 1);
        assert_eq!(vars[0].fields[0].name, "No.");
        assert_eq!(vars[0].fields[0].value, "10000");
    }

    #[test]
    fn parses_current_bc_stack_frame_shape() {
        // fixture source: test_fixtures::stack_frame (StackFrame.cs:34-58)
        let frames = [crate::dap::bc_debug::test_fixtures::stack_frame(
            "RunProbe - OnAction",
            (42, 8),
            (42, 30),
        )];

        let stack = parse_bc_stack(&frames, &|_, _| 0);
        assert_eq!(stack[0].id, 0);
        assert_eq!(stack[0].name, "RunProbe - OnAction");
        assert_eq!(stack[0].source.as_deref(), Some("BJF Probe"));
        assert_eq!(stack[0].line, 43);
        assert_eq!(stack[0].column, 9);
    }

    #[test]
    fn non_array_json_yields_empty() {
        // Malformed/unexpected shape: BC sometimes returns an error object or
        // null instead of the LocalNode array. The parser must degrade to an
        // empty Vec, never panic.
        assert!(parse_bc_variables(&json!(null)).is_empty());
        assert!(parse_bc_variables(&json!({ "Name": "notanarray" })).is_empty());
        assert!(parse_bc_variables(&json!("string")).is_empty());
    }

    #[test]
    fn empty_array_yields_no_variables() {
        assert!(parse_bc_variables(&json!([])).is_empty());
    }
}

#[cfg(test)]
mod native_session_tests {
    use super::*;
    use crate::dap::bc_debug::fake::FakeBc;
    use crate::dap::bc_debug::test_fixtures::{break_args, breakpoint_definition, stack_frame};
    use serde_json::json;

    /// A `Break` callback whose top frame starts at `line` (BC's own number).
    // fixture source: test_fixtures::break_args (HubBasedDebuggerService.cs:393)
    fn break_at(method: &str, line: u16, column: u16) -> serde_json::Value {
        serde_json::Value::Array(break_args(
            vec![stack_frame(method, (line, column), (line, column + 10))],
            "",
        ))
    }

    fn session(conn: &str) -> (NativeDebugSession, FakeBc) {
        let (bc, fake) = FakeBc::start(conn);
        (
            NativeDebugSession::from_parts(bc, BcDebugConfig::default()),
            fake,
        )
    }

    /// A session whose client session is bound and configured, as after
    /// HubConnected on a cloud launch.
    async fn attached_session(conn: &str) -> (NativeDebugSession, FakeBc) {
        let (mut nds, fake) = session(conn);
        fake.push_callback("HubConnected", json!(null));
        nds.state().await.unwrap();
        (nds, fake)
    }

    /// Frames sent to BC apart from the configurationDone that attaching sends.
    fn bp_frames(fake: &FakeBc) -> Vec<serde_json::Value> {
        fake.sent_frames()
            .into_iter()
            .filter(|frame| frame["target"] != "DebugAdapterConfigurationDone")
            .collect()
    }

    /// Recorded on the CDX Sandbox (2026-11-27): AddBreakpoint before a client
    /// session binds answers null. The breakpoint is queued, then sent when
    /// HubConnected arrives, before configurationDone, as Microsoft does.
    #[tokio::test]
    async fn breakpoints_set_before_the_client_binds_are_queued_then_sent_before_configuration_done(
    ) {
        let (mut nds, fake) = session("c1");
        let infos = nds
            .set_breakpoints("src/Foo.al", &[(10, Some("x > 1"))], 5, 50100, 0)
            .await
            .unwrap();
        assert!(!infos[0].verified);
        assert_eq!(infos[0].message.as_deref(), Some(QUEUED_BREAKPOINT_MESSAGE));
        assert!(
            fake.sent_frames().is_empty(),
            "nothing is sent before the bind"
        );

        fake.reply_ok("AddBreakpoint", breakpoint_definition(77));
        fake.push_callback("HubConnected", json!(null));
        nds.state().await.unwrap();

        let targets: Vec<String> = fake
            .sent_frames()
            .iter()
            .map(|f| f["target"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            targets,
            vec!["AddBreakpoint", "DebugAdapterConfigurationDone"]
        );
        let frames = fake.sent_frames();
        assert_eq!(frames[0]["arguments"][0]["ObjectNumber"], 50100);
        assert_eq!(frames[0]["arguments"][1]["Line"], 9);
        assert_eq!(frames[0]["arguments"][2], "x > 1");

        fake.push_callback("Break", break_at("OnRun", 9, 0));
        fake.reply_ok("GetVariables", json!([]));
        nds.state().await.unwrap();
        assert_eq!(nds.history(None)[0].breakpoint_id, 77);
    }

    fn hit_with_var(seq: u32, var: &str) -> BreakpointHit {
        BreakpointHit {
            seq,
            breakpoint_id: 0,
            timestamp: String::new(),
            location: Location {
                file: String::new(),
                line: seq,
                column: 0,
                procedure: None,
            },
            variables: vec![Variable {
                name: var.to_string(),
                value: String::new(),
                type_name: String::new(),
                fields: Vec::new(),
            }],
        }
    }

    #[tokio::test]
    async fn set_breakpoints_adds_and_parses_breakpoint_definition() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(77));

        let infos = nds
            .set_breakpoints("src/Foo.al", &[(10, None)], 5, 50100, 0)
            .await
            .unwrap();

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].id, 77);
        assert!(infos[0].verified);
        assert_eq!(infos[0].line, 10);
        assert_eq!(infos[0].file, "src/Foo.al");
        assert_eq!(infos[0].condition, None);

        let frames = bp_frames(&fake);
        assert_eq!(frames.len(), 1, "exactly one AddBreakpoint invoke");
        assert_eq!(frames[0]["target"], "AddBreakpoint");
        assert_eq!(frames[0]["arguments"][0]["ObjectType"], 5);
        assert_eq!(frames[0]["arguments"][0]["ObjectNumber"], 50100);
        assert_eq!(frames[0]["arguments"][1]["Line"], 9);
    }

    #[tokio::test]
    async fn set_breakpoints_sends_the_line_inside_the_object() {
        // DocumentHelper.cs:25-66: file line 10 (row 9) of an object whose
        // unit starts 4 rows up is row 5.
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(77));
        nds.set_breakpoints("src/Foo.al", &[(10, None)], 5, 50100, -4)
            .await
            .unwrap();
        assert_eq!(bp_frames(&fake)[0]["arguments"][1]["Line"], 5);
    }

    #[tokio::test]
    async fn set_breakpoints_reports_unverified_when_bc_returns_no_breakpoint_id() {
        // BreakpointDefinition.cs:9: BreakpointId 0 is not a usable handle.
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(0));

        let infos = nds
            .set_breakpoints("src/A.al", &[(3, None)], 1, 18, 0)
            .await
            .unwrap();

        assert_eq!(infos[0].id, 0);
        assert!(!infos[0].verified);
    }

    #[tokio::test]
    async fn set_breakpoints_rejects_silently_coerced_object_id() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", {
            // A reply for the wrong object: BreakpointDefinition.ObjectId is 0/0.
            let mut def = breakpoint_definition(5);
            def["ObjectId"] = json!({ "ObjectType": 0, "ObjectNumber": 0 });
            def
        });

        fake.reply_ok("RemoveBreakpoint", json!(null));

        let infos = nds
            .set_breakpoints("src/A.al", &[(3, None)], 8, 70200, 0)
            .await
            .unwrap();

        assert!(!infos[0].verified, "BC accepted the wrong object identity");
        // The id is live on the server. Leaving it armed stops execution at a
        // place the client believes has no breakpoint, and in snapshot capture
        // that stop matches nothing and fails the whole run.
        let frames = bp_frames(&fake);
        assert_eq!(
            frames
                .iter()
                .map(|f| f["target"].as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>(),
            vec!["AddBreakpoint", "RemoveBreakpoint"],
        );
        assert_eq!(frames[1]["arguments"][0], 5, "removes the id BC returned");
    }

    /// A Break event must name the breakpoint that produced it, so a caller
    /// can group history by breakpoint. The field was a hard-coded 0.
    #[tokio::test]
    async fn break_history_names_the_breakpoint_it_came_from() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(91));
        nds.set_breakpoints("src/Foo.al", &[(42, None)], 5, 50100, 0)
            .await
            .unwrap();

        fake.push_callback("Break", break_at("OnRun", 41, 0));
        fake.reply_ok("GetVariables", json!([]));
        nds.state().await.unwrap();

        let history = nds.history(None);
        assert_eq!(history.len(), 1, "expected one recorded hit");
        assert_eq!(history[0].breakpoint_id, 91);
        assert_eq!(history[0].location.line, 42);
    }

    /// Codeunit 50100 is the second object of its file and
    /// starts 21 lines down, so BC's line 8 is file line 30. A frame of
    /// codeunit 50200, the only object of its file, keeps BC's line.
    #[tokio::test]
    async fn break_in_second_object_reports_file_lines() {
        let (mut nds, fake) = attached_session("c1").await;
        nds.line_shift = Box::new(|object_type, object_id| match (object_type, object_id) {
            (5, 50100) => -21,
            _ => 0,
        });
        fake.reply_ok("AddBreakpoint", breakpoint_definition(91));
        nds.set_breakpoints("src/Two.al", &[(30, None)], 5, 50100, -21)
            .await
            .unwrap();
        let added = bp_frames(&fake);
        assert_eq!(added[0]["arguments"][1]["Line"], 8, "{added:?}");

        let mut caller = stack_frame("Caller", (3, 4), (3, 20));
        caller["ObjectId"] = json!({ "ObjectNumber": 50200, "ObjectType": 5 });
        fake.push_callback(
            "Break",
            serde_json::Value::Array(break_args(
                vec![stack_frame("OnRun", (8, 0), (8, 10)), caller],
                "",
            )),
        );
        fake.reply_ok("GetVariables", json!([]));
        let state = nds.state().await.unwrap();

        let history = nds.history(None);
        assert_eq!(history[0].breakpoint_id, 91);
        assert_eq!(history[0].location.line, 30);
        assert_eq!(state.location.expect("break location").line, 30);
        let lines: Vec<u32> = state.stack.iter().map(|frame| frame.line).collect();
        assert_eq!(lines, vec![30, 4]);

        // `stack` keeps BC's line inside the object and adds the file line.
        let stack = nds.stack().await.unwrap();
        assert_eq!(stack[0]["StatementSpan"]["From"]["Line"], 8, "{stack}");
        assert_eq!(stack[0]["fileLine"], 30, "{stack}");
        assert_eq!(stack[1]["fileLine"], 4, "{stack}");
    }

    #[tokio::test]
    async fn set_breakpoints_normalizes_conditions_and_forwards_them() {
        // A real condition is preserved; an empty condition normalises to None
        // but is still forwarded verbatim ("") to BC as the third arg.
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(1));
        fake.reply_ok("AddBreakpoint", breakpoint_definition(2));

        let infos = nds
            .set_breakpoints(
                "src/B.al",
                &[(1, Some("x > 5")), (2, Some(""))],
                5,
                50100,
                0,
            )
            .await
            .unwrap();

        assert_eq!(infos[0].condition.as_deref(), Some("x > 5"));
        assert_eq!(infos[1].condition, None, "empty condition → None");

        let frames = bp_frames(&fake);
        assert_eq!(frames[0]["arguments"][2], "x > 5");
        assert_eq!(frames[1]["arguments"][2], "");
    }

    #[tokio::test]
    async fn set_breakpoints_removes_prior_ids_for_same_file() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(100));
        fake.reply_ok("AddBreakpoint", breakpoint_definition(101));
        nds.set_breakpoints("src/C.al", &[(1, None), (2, None)], 5, 50100, 0)
            .await
            .unwrap();

        fake.reply_ok("RemoveBreakpoint", json!(null));
        fake.reply_ok("RemoveBreakpoint", json!(null));
        fake.reply_ok("AddBreakpoint", breakpoint_definition(200));
        nds.set_breakpoints("src/C.al", &[(9, None)], 5, 50100, 0)
            .await
            .unwrap();

        let removed: Vec<i64> = fake
            .sent_frames()
            .iter()
            .filter(|f| f["target"] == "RemoveBreakpoint")
            .map(|f| f["arguments"][0].as_i64().unwrap())
            .collect();
        assert_eq!(
            removed,
            vec![100, 101],
            "prior ids removed before re-adding"
        );
    }

    #[tokio::test]
    async fn set_breakpoints_partial_failure_marks_failed_unverified() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(11));
        fake.reply_err("AddBreakpoint", "compilation error");

        let infos = nds
            .set_breakpoints("src/D.al", &[(1, None), (2, None)], 5, 50100, 0)
            .await
            .unwrap();

        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].id, 11);
        assert!(infos[0].verified);
        assert_eq!(infos[1].id, 0, "failed add → id 0");
        assert!(!infos[1].verified, "failed add → unverified");
    }

    #[tokio::test]
    async fn set_breakpoints_keeps_id_when_remove_fails() {
        let (mut nds, fake) = attached_session("c1").await;
        fake.reply_ok("AddBreakpoint", breakpoint_definition(100));
        fake.reply_ok("AddBreakpoint", breakpoint_definition(101));
        nds.set_breakpoints("src/C.al", &[(1, None), (2, None)], 5, 50100, 0)
            .await
            .unwrap();

        fake.reply_err("RemoveBreakpoint", "refused");
        fake.reply_ok("RemoveBreakpoint", json!(null));
        fake.reply_ok("AddBreakpoint", breakpoint_definition(200));
        nds.set_breakpoints("src/C.al", &[(9, None)], 5, 50100, 0)
            .await
            .unwrap();

        assert_eq!(
            nds.breakpoints.get("src/C.al"),
            Some(&vec![200, 100]),
            "the refused removal keeps 100 next to the new 200"
        );
        let mut armed: Vec<i64> = nds.armed.values().copied().collect();
        armed.sort_unstable();
        assert_eq!(armed, vec![100, 200], "armed keeps 100, drops removed 101");
    }

    #[tokio::test]
    async fn state_stopped_reports_paused_with_variables_and_location() {
        let (mut nds, fake) = session("sess-7");
        fake.push_callback("Break", break_at("OnRun", 42, 8));
        fake.reply_ok(
            "GetVariables",
            json!([{ "Name": "Customer", "Value": "10000", "TypeName": "Record" }]),
        );

        let st = nds.state().await.unwrap();

        assert_eq!(st.status, SessionStatus::Paused);
        assert_eq!(st.session_id, "sess-7");
        assert_eq!(st.variables.len(), 1);
        assert_eq!(st.variables[0].name, "Customer");
        assert_eq!(st.variables[0].type_name, "Record");
        let loc = st.location.expect("location recorded from Break");
        assert_eq!(loc.line, 43);
        assert_eq!(loc.column, 9);
        assert_eq!(loc.procedure.as_deref(), Some("OnRun"));
        assert_eq!(nds.current_object(), Some((5, 50100)));
    }

    #[tokio::test]
    async fn state_running_reports_no_variables_and_no_query() {
        let (mut nds, fake) = session("sess-run");
        let st = nds.state().await.unwrap();

        assert_eq!(st.status, SessionStatus::Running);
        assert!(st.variables.is_empty());
        assert!(st.location.is_none());
        assert!(
            fake.sent_frames()
                .iter()
                .all(|f| f["target"] != "GetVariables"),
            "running state must not query variables"
        );
    }

    #[tokio::test]
    async fn state_configures_once_after_client_attach_callback() {
        let (mut nds, fake) = session("c");
        fake.push_callback("OnAttachedToConnection", json!(null));

        nds.state().await.unwrap();
        nds.state().await.unwrap();

        let configured = fake
            .sent_frames()
            .into_iter()
            .filter(|frame| frame["target"] == "DebugAdapterConfigurationDone")
            .count();
        assert_eq!(configured, 1, "configurationDone is deferred and sent once");
    }

    /// A rejected configurationDone is final: the error is reported, and no
    /// further call is made.
    #[tokio::test]
    async fn configuration_done_rejection_is_reported_and_not_retried() {
        let (mut nds, fake) = session("c");
        fake.push_callback("OnAttachedToConnection", json!(null));
        fake.reply_err("DebugAdapterConfigurationDone", "options rejected");
        fake.reply_ok("GetVariables", json!([]));

        let error = nds.state().await.expect_err("the rejection is reported");
        assert!(
            matches!(error, crate::dap::DapError::ConfigurationFailed { .. }),
            "got: {error}"
        );
        assert!(nds.state().await.is_err());
        let attempts = fake
            .sent_frames()
            .into_iter()
            .filter(|frame| frame["target"] == "DebugAdapterConfigurationDone")
            .count();
        assert_eq!(attempts, 1, "one call, no retry");
    }

    /// A fatal debugger callback that does not close the hub is returned by
    /// the next command, bounded and without control characters, and the
    /// session no longer reports running.
    #[tokio::test]
    async fn a_fatal_debugger_error_is_returned_by_the_next_command() {
        let (mut nds, fake) = session("c1");
        let long = format!("first\u{1b}[31m line\nsecond {}", "x".repeat(2000));
        fake.push_callback("OnFatalDebuggerException", json!([long]));
        fake.reply_ok("GetVariables", json!([]));
        let error = nds.state().await.expect_err("the fatal error is reported");
        let text = error.to_string();
        assert!(text.contains("fatal debugger error"), "{text}");
        assert!(text.contains("first"), "{text}");
        assert!(!text.chars().any(|c| c.is_control()), "{text:?}");
        assert!(text.len() < 1000, "{} characters", text.len());
        assert!(nds.state().await.is_err(), "it stays reported");
        assert!(nds.bind_pending().await, "the bind pump stops");
    }

    /// A queued breakpoint BC refuses at the bind keeps its reason for the
    /// next `state` answer, once.
    #[tokio::test]
    async fn a_queued_breakpoint_refused_at_the_bind_keeps_its_reason() {
        let (mut nds, fake) = session("c1");
        nds.set_breakpoints("src/Foo.al", &[(10, None)], 5, 50100, 0)
            .await
            .unwrap();
        fake.reply_err("AddBreakpoint", "no code on line 10");
        fake.reply_ok("DebugAdapterConfigurationDone", json!(null));
        fake.reply_ok("GetVariables", json!([]));
        fake.push_callback("HubConnected", json!(null));
        nds.state().await.unwrap();
        let warnings = nds.take_bind_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("src/Foo.al:10"), "{warnings:?}");
        assert!(warnings[0].contains("no code on line 10"), "{warnings:?}");
        assert!(nds.take_bind_warnings().is_empty());
    }

    #[tokio::test]
    async fn drain_events_records_breaks_with_incrementing_seq() {
        let (mut nds, fake) = session("c1");
        fake.push_callback("Break", break_at("P", 1, 0));
        fake.push_callback("Break", break_at("P", 2, 0));
        fake.reply_ok("GetVariables", json!([]));

        nds.state().await.unwrap();

        let hist = nds.history(None);
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].seq, 1);
        assert_eq!(hist[1].seq, 2);
        assert_eq!(hist[0].location.line, 2);
        assert_eq!(hist[1].location.line, 3);
    }

    #[tokio::test]
    async fn break_on_debugger_line_zero_stays_zero_for_the_client() {
        // DebugHelper.cs:107: the +1 applies only when the line is above 0.
        let (mut nds, fake) = session("c1");
        fake.push_callback("Break", break_at("MyProc", 0, 0));
        fake.reply_ok("GetVariables", json!([]));

        let st = nds.state().await.unwrap();
        let loc = st.location.expect("location extracted");
        assert_eq!(loc.line, 0);
        assert_eq!(loc.column, 0);
        assert_eq!(loc.procedure.as_deref(), Some("MyProc"));
    }

    #[tokio::test]
    async fn drain_events_flushes_events_buffered_during_an_invoke() {
        // A Break that lands while an invoke holds event_rx is buffered into
        // pending_events (not dropped); the next drain flushes it to history.
        let (mut nds, fake) = session("c1");
        fake.push_callback("Break", break_at("P", 5, 1));
        fake.reply_ok(
            "GetWatchNode",
            json!({ "Value": "1", "TypeName": "Integer" }),
        );

        // eval does not drain — the Break is buffered, history stays empty.
        let _ = nds.eval("x").await.unwrap();
        assert!(
            nds.history(None).is_empty(),
            "eval does not drain pending events"
        );

        fake.reply_ok("GetVariables", json!([]));
        nds.state().await.unwrap();

        let hist = nds.history(None);
        assert_eq!(hist.len(), 1, "buffered Break flushed by next drain");
        assert_eq!(hist[0].location.line, 6);
    }

    #[tokio::test]
    async fn agent_inspection_methods_forward_frame_and_path() {
        let (mut nds, fake) = session("inspect");
        fake.push_callback("Break", break_at("OnRun", 12, 0));
        fake.reply_ok(
            "GetVariables",
            json!([{ "Name": "LocalValue", "Value": "1", "TypeName": "Integer" }]),
        );
        fake.reply_ok(
            "ExpandGlobals",
            json!([{ "Name": "GlobalValue", "Value": "2", "TypeName": "Integer" }]),
        );
        fake.reply_ok(
            "ExpandNode",
            json!([{ "Name": "No.", "Value": "10000", "TypeName": "Code[20]" }]),
        );

        let stack = nds.stack().await.unwrap();
        assert_eq!(stack[0]["MethodName"], "OnRun");
        assert_eq!(stack[0]["frameId"], 0);

        let locals = nds.variables(7).await.unwrap();
        assert_eq!(locals[0].name, "LocalValue");
        let globals = nds.globals(7).await.unwrap();
        assert_eq!(globals[0].name, "GlobalValue");
        let fields = nds.expand(7, "Customer").await.unwrap();
        assert_eq!(fields[0].name, "No.");

        let sent = fake.sent_frames();
        assert_eq!(sent[0]["target"], "GetVariables");
        assert_eq!(sent[0]["arguments"][0], 7);
        assert_eq!(sent[1]["target"], "ExpandGlobals");
        assert_eq!(sent[1]["arguments"][0], 7);
        assert_eq!(sent[2]["target"], "ExpandNode");
        assert_eq!(sent[2]["arguments"][0], 7);
        assert_eq!(sent[2]["arguments"][1], "Customer");
    }

    #[tokio::test]
    async fn eval_at_forwards_selected_frame() {
        let (nds, fake) = session("eval-frame");
        fake.reply_ok(
            "GetWatchNode",
            json!({ "Value": "42", "TypeName": "Integer" }),
        );

        let result = nds.eval_at(9, "LineNo").await.unwrap();
        assert_eq!(result.result, "42");
        let sent = fake.sent_frames();
        assert_eq!(sent[0]["target"], "GetWatchNode");
        assert_eq!(sent[0]["arguments"][0], 9);
        assert_eq!(sent[0]["arguments"][1], "LineNo");
    }

    #[tokio::test]
    async fn eval_extracts_value_and_type_name() {
        let (nds, fake) = session("c1");
        fake.reply_ok(
            "GetWatchNode",
            json!({ "Value": "10000", "TypeName": "Code[20]" }),
        );

        let r = nds.eval("Customer.\"No.\"").await.unwrap();
        assert_eq!(r.result, "10000");
        assert_eq!(r.type_name, "Code[20]");

        let frames = fake.sent_frames();
        assert_eq!(frames[0]["target"], "GetWatchNode");
        assert_eq!(frames[0]["arguments"][0], 0);
        assert_eq!(frames[0]["arguments"][1], "Customer.\"No.\"");
    }

    #[tokio::test]
    async fn eval_type_name_falls_back_camel_then_bare_type() {
        // type_name fallback chain: TypeName → typeName → Type.
        let (nds, fake) = session("c1");
        fake.reply_ok(
            "GetWatchNode",
            json!({ "value": "1", "typeName": "Integer" }),
        );
        let r = nds.eval("i").await.unwrap();
        assert_eq!(r.result, "1");
        assert_eq!(r.type_name, "Integer", "camelCase typeName fallback");

        let (nds2, fake2) = session("c2");
        fake2.reply_ok("GetWatchNode", json!({ "Value": "2.5", "Type": "Decimal" }));
        let r2 = nds2.eval("amt").await.unwrap();
        assert_eq!(r2.type_name, "Decimal", "bare Type fallback");
    }

    #[tokio::test]
    async fn eval_missing_fields_default_to_empty() {
        let (nds, fake) = session("c1");
        fake.reply_ok("GetWatchNode", json!({}));
        let r = nds.eval("nothing").await.unwrap();
        assert_eq!(r.result, "");
        assert_eq!(r.type_name, "");
    }

    #[tokio::test]
    async fn continue_exec_drains_pending_then_resumes_running() {
        let (mut nds, fake) = session("sess-c");
        fake.push_callback("Break", break_at("P", 12, 0));
        fake.reply_ok("SetBreakpointResponse", json!(null));

        let st = nds.continue_exec().await.unwrap();
        assert_eq!(st.status, SessionStatus::Running);
        assert_eq!(st.session_id, "sess-c");
        assert!(st.location.is_none());

        let hist = nds.history(None);
        assert_eq!(hist.len(), 1, "Break recorded before resume");
        assert_eq!(hist[0].location.line, 13);

        let resume = fake
            .sent_frames()
            .into_iter()
            .find(|f| f["target"] == "SetBreakpointResponse")
            .expect("resume invoke sent");
        assert_eq!(resume["arguments"][0], 0, "continue → exit reason 0");
    }

    #[tokio::test]
    async fn step_dispatches_exit_reason_by_type() {
        for (kind, expected) in [("over", 1), ("in", 2), ("out", 3)] {
            let (mut nds, fake) = session("c");
            fake.reply_ok("SetBreakpointResponse", json!(null));
            let st = nds.step(kind).await.unwrap();
            assert_eq!(st.status, SessionStatus::Running, "step {kind} → Running");
            let f = fake
                .sent_frames()
                .into_iter()
                .find(|f| f["target"] == "SetBreakpointResponse")
                .expect("step invoke sent");
            assert_eq!(f["arguments"][0], expected, "step {kind} exit reason");
        }
    }

    #[tokio::test]
    async fn step_unknown_type_defaults_to_step_over() {
        let (mut nds, fake) = session("c");
        fake.reply_ok("SetBreakpointResponse", json!(null));
        nds.step("bogus").await.unwrap();
        let f = fake
            .sent_frames()
            .into_iter()
            .find(|f| f["target"] == "SetBreakpointResponse")
            .expect("step invoke sent");
        assert_eq!(f["arguments"][0], 1, "unknown step type → step-over (1)");
    }

    #[tokio::test]
    async fn step_drains_pending_break_before_advancing() {
        // symmetry with continue: a pending Break is recorded before step.
        let (mut nds, fake) = session("c");
        fake.push_callback("Break", break_at("P", 8, 0));
        fake.reply_ok("SetBreakpointResponse", json!(null));

        nds.step("over").await.unwrap();

        let hist = nds.history(None);
        assert_eq!(hist.len(), 1, "Break recorded before step");
        assert_eq!(hist[0].location.line, 9);
    }

    #[tokio::test]
    async fn history_filters_by_variable_name_case_insensitive() {
        let (mut nds, _fake) = session("c");
        nds.seed_history([
            hit_with_var(1, "Customer"),
            hit_with_var(2, "Vendor"),
            hit_with_var(3, "customer"),
        ]);
        let filtered = nds.history(Some("CUSTOMER"));
        assert_eq!(filtered.len(), 2, "case-insensitive match");
        assert_eq!(filtered[0].seq, 1);
        assert_eq!(filtered[1].seq, 3);
    }

    #[tokio::test]
    async fn history_unfiltered_returns_fifo_order() {
        let (mut nds, _fake) = session("c");
        nds.seed_history([
            hit_with_var(10, "a"),
            hit_with_var(20, "b"),
            hit_with_var(30, "c"),
        ]);
        let seqs: Vec<u32> = nds.history(None).iter().map(|h| h.seq).collect();
        assert_eq!(seqs, vec![10, 20, 30]);
    }

    #[tokio::test]
    async fn history_empty_returns_empty() {
        let (nds, _fake) = session("c");
        assert!(nds.history(None).is_empty());
        assert!(nds.history(Some("anything")).is_empty());
    }

    #[tokio::test]
    async fn stop_invokes_the_supported_stop_debugging_rpc_only() {
        let (mut nds, fake) = session("c");
        fake.reply_ok("StopDebugging", json!(null));

        nds.stop().await.unwrap();

        let targets: Vec<String> = fake
            .sent_frames()
            .iter()
            .map(|f| f["target"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(targets, vec!["StopDebugging"]);
    }

    /// A BC session that refuses StopDebugging keeps an attached debugger, so
    /// the caller has to hear about it. stop() used to return Ok regardless,
    /// which made snapshot capture's shutdown handling unreachable.
    #[tokio::test]
    async fn stop_reports_a_failed_teardown() {
        let (mut nds, fake) = session("c");
        fake.reply_err("StopDebugging", "already gone");

        let error = nds
            .stop()
            .await
            .expect_err("a refused StopDebugging must reach the caller");
        assert!(error.to_string().contains("already gone"), "got: {error}");

        let targets: Vec<String> = fake
            .sent_frames()
            .iter()
            .map(|f| f["target"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(targets, vec!["StopDebugging"]);
    }
}
