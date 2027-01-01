//! Interpreter backend — runs AL test procedures through the pure-Rust
//! tree-walking interpreter.
//!
//! `InterpMode` implements `TestSession`. For each method of the
//! [`TestSelection`] it:
//!  1. Takes the codeunit's declaration from the selection.
//!  2. Finds the procedure body node in the cached parse tree.
//!  3. Builds a `CallFrame` and runs `eval_stmt` over the body.
//!  4. Maps the resulting `Eval` to a `TestMethodResult`.
//!  5. Streams events through the caller-provided `mpsc::Sender<TestEvent>`.
//!
//! Codeunits run on blocking threads, at most as many at once as the run's
//! [`ActiveUnits`] allow. Each test has a timeout, and the run ends when the
//! receiver of the events is gone.

use al_syntax::IdentifierText;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::warn;
use tree_sitter::{Node, Tree};

use crate::error::TestRunnerError;
use crate::result::{TestCodeunitResult, TestFailureKind, TestMethodResult, TestStatus};
use crate::selection::{undeclared_method, SelectedCodeunit, TestSelection};
use crate::session::{ActiveUnits, RunOptions, TestEvent, TestId, TestSession};
use al_analysis::queries::tests::{TestCodeunit, TestProcedure};
use al_runtime::interpreter::coverage::{Coverage, DynamicCoverageReport};
use al_runtime::interpreter::dispatch::{DispatchCtx, DispatchMode, TestHandlers};
use al_runtime::interpreter::eval_stmt::eval_stmt;
use al_runtime::interpreter::scope::{CallFrame, Eval, ScopeStack};
use al_runtime::interpreter::value::{ERROR_TYPE_TIMEOUT, ERROR_TYPE_UNSUPPORTED};
use al_workspace::Workspace;

/// Interpreter backend: runs test procedures without a live BC server.
///
/// Runs either pure-logic tests or record-backed tests, depending on the
/// [`DispatchMode`] selected at construction time. Platform-dependent tests
/// (HTTP, UI, reports, transactions, and similar) must still be routed to
/// `LiveBcMode`.
///
/// ## Dynamic coverage
///
/// Construct with [`InterpMode::with_coverage`] to additionally collect
/// *dynamic* statement/branch coverage while the tests run (the default
/// [`InterpMode::new`] leaves it off — static call-graph coverage via
/// `al-analysis` is unaffected either way). After a [`TestSession::run`] call,
/// read the aggregated, per-file report via [`InterpMode::coverage_report`].
pub struct InterpMode {
    pub workspace: Arc<Workspace>,
    /// Interpreter capability boundary for this backend instance. Keeping the
    /// mode on the session (rather than inferring it while evaluating calls)
    /// makes the router's decision enforceable at runtime.
    dispatch_mode: DispatchMode,
    /// When `true`, each test runs with an interpreter coverage collector and
    /// its hits are merged into `coverage`. Off by default (zero-cost).
    collect_coverage: bool,
    /// Aggregated dynamic coverage across every test in the run. Shared with
    /// the per-codeunit worker tasks (which may run on blocking threads).
    coverage: Arc<Mutex<Coverage>>,
    /// The ceiling this session shares with others. `None` gives each run one
    /// of its own from its options.
    units: Option<ActiveUnits>,
}

impl InterpMode {
    /// Construct a backend without dynamic coverage. Static coverage is
    /// produced separately.
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self {
            workspace,
            dispatch_mode: DispatchMode::PureLogic,
            collect_coverage: false,
            coverage: Arc::new(Mutex::new(Coverage::new())),
            units: None,
        }
    }

    /// Construct the executable `InterpRecord` backend. Record variables use
    /// an isolated in-memory store for each test method; no Business Central
    /// server is contacted.
    pub fn with_records(workspace: Arc<Workspace>) -> Self {
        Self {
            workspace,
            dispatch_mode: DispatchMode::WithRecords,
            collect_coverage: false,
            coverage: Arc::new(Mutex::new(Coverage::new())),
            units: None,
        }
    }

    /// Construct a backend in "dynamic coverage" mode: runs tests *and* records
    /// which source lines and branches each executes. Read the result with
    /// [`InterpMode::coverage_report`] after `run` completes.
    pub fn with_coverage(workspace: Arc<Workspace>) -> Self {
        Self {
            workspace,
            dispatch_mode: DispatchMode::PureLogic,
            collect_coverage: true,
            coverage: Arc::new(Mutex::new(Coverage::new())),
            units: None,
        }
    }

    /// Construct the record-backed interpreter with dynamic coverage enabled.
    pub fn with_records_and_coverage(workspace: Arc<Workspace>) -> Self {
        Self {
            workspace,
            dispatch_mode: DispatchMode::WithRecords,
            collect_coverage: true,
            coverage: Arc::new(Mutex::new(Coverage::new())),
            units: None,
        }
    }

    /// Count this session's codeunits against `units`, which other sessions of
    /// the same request hold too.
    pub fn sharing(mut self, units: &ActiveUnits) -> Self {
        self.units = Some(units.clone());
        self
    }

    /// Capability boundary enforced by this session.
    pub fn dispatch_mode(&self) -> DispatchMode {
        self.dispatch_mode
    }

    /// True when this backend is collecting dynamic coverage.
    pub fn collects_coverage(&self) -> bool {
        self.collect_coverage
    }

    /// The aggregated per-file dynamic-coverage report gathered during the last
    /// `run`. Empty when coverage collection is disabled or `run` has not been
    /// called.
    pub fn coverage_report(&self) -> Result<DynamicCoverageReport, TestRunnerError> {
        self.coverage
            .lock()
            .map_err(|_| {
                TestRunnerError::WorkerFailed(
                    "interpreter coverage accumulator lock is poisoned".to_string(),
                )
            })
            .map(|coverage| coverage.report())
    }
}

impl TestSession for InterpMode {
    async fn run(
        &self,
        tests: TestSelection,
        opts: RunOptions,
        tx: mpsc::Sender<TestEvent>,
    ) -> Result<(), TestRunnerError> {
        if tests.is_empty() {
            send_event(
                &tx,
                TestEvent::SessionComplete {
                    total: 0,
                    passed: 0,
                    failed: 0,
                    skipped: 0,
                },
            )
            .await?;
            return Ok(());
        }

        let timeout_dur = Duration::from_millis(opts.timeout_ms.unwrap_or(30_000));

        let units = self
            .units
            .clone()
            .unwrap_or_else(|| ActiveUnits::new(&opts));
        let tests = Arc::new(tests);
        let mut all_summaries: Vec<TestCodeunitResult> = Vec::new();
        let mut running: JoinSet<Result<TestCodeunitResult, TestRunnerError>> = JoinSet::new();

        for index in 0..tests.codeunits().len() {
            let unit = units.enter().await?;
            while let Some(finished) = running.try_join_next() {
                all_summaries.push(finished.map_err(worker_join_error)??);
            }
            let tests = Arc::clone(&tests);
            let workspace = Arc::clone(&self.workspace);
            let coverage = Arc::clone(&self.coverage);
            let collect_coverage = self.collect_coverage;
            let dispatch_mode = self.dispatch_mode;
            let tx = tx.clone();
            running.spawn_blocking(move || {
                let _unit = unit;
                run_codeunit_interp(
                    &workspace,
                    &tests.codeunits()[index],
                    timeout_dur,
                    dispatch_mode,
                    collect_coverage,
                    &coverage,
                    &tx,
                )
            });
        }
        while let Some(finished) = running.join_next().await {
            all_summaries.push(finished.map_err(worker_join_error)??);
        }

        let total: usize = all_summaries.iter().map(|s| s.total).sum();
        let passed: usize = all_summaries.iter().map(|s| s.passed).sum();
        let failed: usize = all_summaries.iter().map(|s| s.failed).sum();
        let skipped: usize = all_summaries.iter().map(|s| s.skipped).sum();
        send_event(
            &tx,
            TestEvent::SessionComplete {
                total,
                passed,
                failed,
                skipped,
            },
        )
        .await?;

        Ok(())
    }
}

fn worker_join_error(error: tokio::task::JoinError) -> TestRunnerError {
    TestRunnerError::WorkerFailed(if error.is_panic() {
        format!("interpreter worker panicked: {error}")
    } else if error.is_cancelled() {
        format!("interpreter worker was cancelled: {error}")
    } else {
        error.to_string()
    })
}

/// Run one codeunit and send each event as it happens. A closed channel ends
/// the run, also in the middle of a test.
fn run_codeunit_interp(
    workspace: &Arc<Workspace>,
    codeunit: &SelectedCodeunit,
    timeout_dur: Duration,
    dispatch_mode: DispatchMode,
    collect_coverage: bool,
    coverage: &Arc<Mutex<Coverage>>,
    tx: &mpsc::Sender<TestEvent>,
) -> Result<TestCodeunitResult, TestRunnerError> {
    let send = |event| tx.blocking_send(event).map_err(channel_closed);
    let mut method_results: Vec<TestMethodResult> = Vec::new();
    let codeunit_id = codeunit.codeunit_id;
    // The interpreter uses this name as the current object of the call frame,
    // so an unqualified call to a sibling procedure resolves only under the
    // declared name, which the selection carries.
    let codeunit_name = codeunit.codeunit_name.as_str();

    // Each watched thread owns the index until it returns. A timed-out or
    // panicking thread cannot block the next method from building a fresh one.
    let mut cached = None;
    for id in codeunit.targets() {
        // A codeunit the workspace does not declare has no method list, and
        // its one failure carries the codeunit's name.
        let proc_name = id
            .method_name
            .as_deref()
            .unwrap_or(codeunit_name)
            .to_string();
        send(TestEvent::CaseStarted { id: id.clone() })?;

        // Do not leak stateful test-library stubs between test methods.
        al_runtime::stubs::reset_thread_local_state();

        let start = Instant::now();
        let body = {
            let workspace = Arc::clone(workspace);
            let cu = codeunit.discovered.clone();
            let target = id.clone();
            let mut index = cached.take();
            move |cancel| {
                let outcome = run_procedure_interp(
                    &workspace,
                    cu.as_deref(),
                    &target,
                    &mut index,
                    Limits {
                        timeout: timeout_dur,
                        cancel,
                    },
                    dispatch_mode,
                    collect_coverage,
                );
                (outcome, index)
            }
        };
        let (result, test_coverage) =
            match run_watched(timeout_dur + DEADLINE_GRACE, || tx.is_closed(), body)? {
                Watched::Abandoned => return Err(channel_closed(())),
                Watched::Finished((outcome, index)) => {
                    cached = index;
                    outcome
                }
                // A panic fails this test and the run goes on with the next one,
                // so the results of the tests before it are kept.
                Watched::Panicked(panic) => (
                    Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                        message: format!(
                        "the interpreter panicked running '{codeunit_name}.{proc_name}': {panic}"
                    ),
                        error_type: None,
                        source: None,
                        code: None,
                    }),
                    None,
                ),
                Watched::Overran => (
                    Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                        message: format!(
                            "the test was still running {} ms after its {} ms deadline, so the \
                         runner stopped waiting for it",
                            DEADLINE_GRACE.as_millis(),
                            timeout_dur.as_millis()
                        ),
                        error_type: Some(ERROR_TYPE_TIMEOUT.to_string()),
                        source: None,
                        code: None,
                    }),
                    None,
                ),
            };
        let duration_ms = start.elapsed().as_millis() as u64;

        // Merge this test's dynamic coverage into the run-wide aggregate (gap
        // Only present when coverage collection is enabled.
        if let Some(test_cov) = test_coverage {
            coverage
                .lock()
                .map_err(|_| {
                    TestRunnerError::WorkerFailed(
                        "interpreter coverage accumulator lock is poisoned".to_string(),
                    )
                })?
                .merge(&test_cov);
        }

        let method_result = TestMethodResult {
            name: proc_name.clone(),
            status: match &result {
                Eval::Normal(_) | Eval::Exit(_) => TestStatus::Pass,
                // The runtime reached a construct with no recorded server
                // result: the test is not run locally, and its error names
                // the construct.
                Eval::Error(e) if e.error_type.as_deref() == Some(ERROR_TYPE_UNSUPPORTED) => {
                    TestStatus::Skip
                }
                // A break/continue that unwound out of the whole test body
                // escaped all loops, which is a runtime error, so the test fails.
                Eval::Error(_) | Eval::Break | Eval::Continue => TestStatus::Fail,
            },
            error: match &result {
                Eval::Error(e) => Some(e.message.clone()),
                Eval::Break => Some("break statement not inside a loop".to_string()),
                Eval::Continue => Some("continue statement not inside a loop".to_string()),
                _ => None,
            },
            duration_ms: Some(duration_ms),
            // The interpreter ran the body, so a failure is the AL code's, unless the deadline stopped it.
            failure_kind: match &result {
                Eval::Error(e) if e.error_type.as_deref() == Some(ERROR_TYPE_TIMEOUT) => {
                    Some(TestFailureKind::Timeout)
                }
                _ => None,
            },
        };
        method_results.push(method_result.clone());
        send(TestEvent::CaseResult {
            id,
            result: method_result,
        })?;
    }

    let summary =
        TestCodeunitResult::from_methods(codeunit_name.to_string(), codeunit_id, method_results);
    send(TestEvent::SuiteComplete {
        codeunit_id,
        summary: summary.clone(),
    })?;

    Ok(summary)
}

/// How long past its deadline a test may run before the runner stops waiting
/// for it. The interpreter checks the deadline at each loop iteration, so a
/// test past it stops at the next one. This is time for one long step without
/// a loop, such as an operation on a large text, to end.
const DEADLINE_GRACE: Duration = Duration::from_secs(5);

/// How the thread that ran one test's AL body ended.
enum Watched<T> {
    Finished(T),
    /// The body panicked, with the panic message.
    Panicked(String),
    /// Still running when [`run_watched`] stopped waiting.
    Overran,
    /// Still running when nobody was left to read the result.
    Abandoned,
}

/// How often [`run_watched`] asks whether the result is still wanted.
const ABANDONED_POLL: Duration = Duration::from_millis(100);

/// Run `body` on a thread with the interpreter's stack and wait up to `limit`
/// for it to end, or until `abandoned` says that nobody reads the result.
///
/// tokio's blocking threads have 2 MiB stacks, which held the interpreter's
/// call depth to 48 frames, so the AL body gets a thread whose stack the
/// depth caps are sized against. `body` gets a cancel flag, which is raised
/// when the wait ends before it. The interpreter reads it at each loop iteration and
/// at each element a comparison or a list search visits, so a test stuck in
/// one long statement ends soon after. Rust has no way to stop a thread, so
/// a thread still running is left running and is never joined, and a test
/// stuck in a step that does not read the flag keeps its thread until it
/// ends or the process exits.
fn run_watched<T: Send + 'static>(
    limit: Duration,
    abandoned: impl Fn() -> bool,
    body: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
) -> Result<Watched<T>, TestRunnerError> {
    let (done, finished) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let body_cancel = Arc::clone(&cancel);
    let thread = std::thread::Builder::new()
        .stack_size(al_runtime::interpreter::dispatch::INTERP_STACK_BYTES)
        .spawn(move || {
            let _ = done.send(body(body_cancel));
        })
        .map_err(|error| {
            TestRunnerError::WorkerFailed(format!(
                "could not start the interpreter thread: {error}"
            ))
        })?;
    let started = Instant::now();
    let outcome = loop {
        let left = limit.saturating_sub(started.elapsed());
        match finished.recv_timeout(left.min(ABANDONED_POLL)) {
            Err(RecvTimeoutError::Timeout) if abandoned() => {
                cancel.store(true, Ordering::Relaxed);
                return Ok(Watched::Abandoned);
            }
            Err(RecvTimeoutError::Timeout) if started.elapsed() < limit => {}
            outcome => break outcome,
        }
    };
    match outcome {
        Ok(outcome) => {
            let _ = thread.join();
            Ok(Watched::Finished(outcome))
        }
        // The body panicked, which dropped the sender without a value.
        Err(RecvTimeoutError::Disconnected) => {
            let message = match thread.join() {
                Err(payload) => panic_message(payload.as_ref()),
                Ok(()) => "the thread ended without a result".to_string(),
            };
            Ok(Watched::Panicked(message))
        }
        Err(RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::Relaxed);
            Ok(Watched::Overran)
        }
    }
}

/// The text of a panic payload: the `&str` or `String` that `panic!` was
/// given, or a fixed text for any other payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "a panic without a message".to_string()
    }
}

/// A test procedure of this name panics in the runner, so a unit test can
/// check what a panic does to the run.
#[cfg(test)]
const PANICKING_TEST_PROCEDURE: &str = "RunnerHookPanics";

/// What stops one test's AL body: its deadline, and the cancel flag
/// [`run_watched`] raises when it stops waiting.
struct Limits {
    timeout: Duration,
    cancel: Arc<AtomicBool>,
}

/// Run one test procedure. Returns its `Eval` result plus, when
/// `collect_coverage` is set, the dynamic statement/branch coverage it produced
/// The coverage `Option` is `None` when collection is disabled, keeping the
/// static-only path zero-cost and unchanged.
fn run_procedure_interp(
    workspace: &Workspace,
    cu: Option<&TestCodeunit>,
    target: &TestId,
    cached: &mut Option<CodeunitIndex>,
    limits: Limits,
    dispatch_mode: DispatchMode,
    collect_coverage: bool,
) -> (Eval, Option<Coverage>) {
    let codeunit_name = target.codeunit_name.as_str();
    let proc_name = target.method_name.as_deref().unwrap_or(codeunit_name);
    #[cfg(test)]
    if proc_name == PANICKING_TEST_PROCEDURE {
        panic!("the runner test hook panicked");
    }
    let cu = match cu {
        Some(c) => c,
        None => {
            return (
                Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                    message: format!("codeunit '{codeunit_name}' not found in workspace"),
                    error_type: None,
                    source: None,
                    code: None,
                }),
                None,
            );
        }
    };

    let path = std::path::Path::new(&cu.file);
    let Some(parse) = workspace.file_index.cached_parse_entry(path) else {
        return (
            Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                message: format!("could not parse file for codeunit '{codeunit_name}'"),
                error_type: None,
                source: None,
                code: None,
            }),
            None,
        );
    };

    let index = match cached {
        Some(index) if Arc::ptr_eq(&index.parse, &parse) => index,
        _ => cached.insert(CodeunitIndex::read(cu, parse)),
    };
    let (test, test_handlers) = match configured_handlers(cu, index, proc_name) {
        Ok(handlers) => handlers,
        Err(message) => {
            return (
                Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                    message,
                    error_type: Some("UnsupportedLocalTestHandler".to_string()),
                    source: None,
                    code: None,
                }),
                None,
            );
        }
    };

    let proc_source: Arc<dyn al_types::ProcedureSource> = workspace.file_index.clone();
    // Thread the timeout down to the interpreter so a runaway
    // `while true do …` test fails with a clear "deadline exceeded" error
    // instead of pinning the spawned blocking thread until the daemon
    // shuts down.
    let mut ctx = DispatchCtx {
        mode: dispatch_mode,
        deadline: Some(std::time::Instant::now() + limits.timeout),
        // Attach a dynamic-coverage collector only when requested,
        // seeded with this codeunit's file so its statements attribute there.
        coverage: collect_coverage.then(|| {
            let mut cov = Coverage::new();
            cov.set_current_file(&cu.file);
            cov
        }),
        test_handlers,
        ..DispatchCtx::new_pure(proc_source)
    };
    ctx.set_cancel(limits.cancel);

    // One context (especially one record store and deadline) spans the full BC
    // lifecycle for this test method. Cleanup always runs, including after a
    // failing initializer or test body.
    let mut stack = ScopeStack::new();
    let mut globals = CallFrame::new(codeunit_name, "<globals>");
    index.bind_globals(&mut globals);
    stack.push(globals);
    let mut result = Eval::Normal(al_runtime::interpreter::value::Value::Null);
    for initializer in &cu.test_initializers {
        let lifecycle = eval_named_procedure(
            index,
            codeunit_name,
            &initializer.name,
            &mut stack,
            &mut ctx,
        );
        if !eval_succeeded(&lifecycle) {
            result = lifecycle;
            break;
        }
    }
    if eval_succeeded(&result) {
        result = eval_named_procedure(index, codeunit_name, proc_name, &mut stack, &mut ctx);
    }
    // BC fails a test whose `[HandlerFunctions]` handler never ran. A body that
    // already failed keeps its own error.
    if eval_succeeded(&result) {
        let missing = unexecuted_handlers(test, &ctx.handlers_called);
        if !missing.is_empty() {
            result = Eval::Error(al_runtime::interpreter::value::ErrorInfo {
                message: format!(
                    "The following UI handlers were not executed: {}",
                    missing.join(", ")
                ),
                error_type: None,
                source: None,
                code: None,
            });
        }
    }
    for cleanup in &cu.test_cleanups {
        let lifecycle =
            eval_named_procedure(index, codeunit_name, &cleanup.name, &mut stack, &mut ctx);
        if eval_succeeded(&result) && !eval_succeeded(&lifecycle) {
            result = lifecycle;
        }
    }
    (ctx.finish_test(result), ctx.coverage)
}

fn eval_succeeded(result: &Eval) -> bool {
    matches!(result, Eval::Normal(_) | Eval::Exit(_))
}

/// The `[HandlerFunctions]` names of the test that never ran, in declaration
/// order. `called` holds lowercased names.
fn unexecuted_handlers(test: &TestProcedure, called: &HashSet<String>) -> Vec<String> {
    test.handler_functions
        .iter()
        .filter(|name| !called.contains(&name.identifier_key()))
        .cloned()
        .collect()
}

fn configured_handlers<'a>(
    cu: &'a TestCodeunit,
    index: &CodeunitIndex,
    proc_name: &str,
) -> Result<(&'a TestProcedure, TestHandlers), String> {
    let codeunit_name = &cu.name;
    let mut handlers = TestHandlers::default();
    let Some(&position) = index.tests.get(&proc_name.identifier_key()) else {
        return Err(undeclared_method(proc_name, codeunit_name));
    };
    let test = &cu.tests[position];
    for handler_name in &test.handler_functions {
        let Some(matched) = index.handler_kinds.get(&handler_name.identifier_key()) else {
            return Err(format!(
                "configured handler procedure '{handler_name}' was not found in '{codeunit_name}'"
            ));
        };
        let [kind] = matched.as_slice() else {
            return Err(format!(
                "configured handler '{handler_name}' in '{codeunit_name}' must declare exactly one supported local handler attribute; found {}",
                matched.len()
            ));
        };
        let target = match *kind {
            "MessageHandler" => &mut handlers.message,
            "ConfirmHandler" => &mut handlers.confirm,
            "StrMenuHandler" => &mut handlers.str_menu,
            "HyperlinkHandler" => &mut handlers.hyperlink,
            _ => unreachable!("matched from the fixed supported handler set"),
        };
        if target.is_some() {
            return Err(format!(
                "test '{proc_name}' configures more than one {kind} in '{codeunit_name}'"
            ));
        }
        *target = Some((codeunit_name.to_string(), handler_name.clone()));
    }
    Ok((test, handlers))
}

fn procedure_has_attribute(node: Node<'_>, source: &[u8], wanted: &str) -> bool {
    let matches = |attribute: Node<'_>| {
        attribute.utf8_text(source).ok().is_some_and(|text| {
            let name = text
                .trim()
                .trim_start_matches('[')
                .split(['(', ';', ']'])
                .next()
                .unwrap_or("")
                .trim();
            name.is_identifier(wanted)
        })
    };
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), "attribute" | "attribute_list") && matches(child))
    {
        return true;
    }
    let mut sibling = node.prev_sibling();
    while let Some(child) = sibling {
        match child.kind() {
            "attribute" | "attribute_list" if matches(child) => return true,
            "attribute" | "attribute_list" | "comment" => {}
            _ => break,
        }
        sibling = child.prev_sibling();
    }
    false
}

fn eval_named_procedure(
    index: &CodeunitIndex,
    codeunit_name: &str,
    proc_name: &str,
    stack: &mut ScopeStack,
    ctx: &mut DispatchCtx,
) -> Eval {
    let source = index.parse.0.as_bytes();
    let Some(proc_node) = index.procedure(proc_name) else {
        return Eval::Error(al_runtime::interpreter::value::ErrorInfo {
            message: format!("procedure '{proc_name}' not found in '{codeunit_name}'"),
            error_type: None,
            source: None,
            code: None,
        });
    };
    let Some(body) = procedure_body(proc_node) else {
        return Eval::Error(al_runtime::interpreter::value::ErrorInfo {
            message: format!("procedure '{proc_name}' in '{codeunit_name}' has no body"),
            error_type: None,
            source: None,
            code: None,
        });
    };
    let mut frame = CallFrame::new(codeunit_name, proc_name);
    al_runtime::interpreter::dispatch::bind_procedure_locals(proc_node, source, &mut frame);
    stack.push(frame);
    let result = eval_stmt(body, source, stack, ctx);
    stack.pop();
    result
}

/// Byte ranges refer to the immutable parse kept with them. Test positions
/// refer to the selection's fixed list for this codeunit run.
struct CodeunitIndex {
    parse: Arc<(String, Tree)>,
    tests: HashMap<String, usize>,
    procedures: HashMap<String, Range<usize>>,
    globals: Vec<Range<usize>>,
    handler_kinds: HashMap<String, Vec<&'static str>>,
}

impl CodeunitIndex {
    fn read(cu: &TestCodeunit, parse: Arc<(String, Tree)>) -> Self {
        let source = parse.0.as_bytes();
        let root = parse.1.root_node();
        let object =
            al_runtime::interpreter::dispatch::object_declaration_named(root, source, &cu.name)
                .unwrap_or(root);
        let mut tests = HashMap::with_capacity(cu.tests.len());
        let mut handler_names = HashSet::new();
        for (position, test) in cu.tests.iter().enumerate() {
            tests.entry(test.name.identifier_key()).or_insert(position);
            handler_names.extend(
                test.handler_functions
                    .iter()
                    .map(|name| name.identifier_key()),
            );
        }

        // The general syntax walker also visits procedure bodies. We only need
        // declarations, in the same last-to-first order as the old lookup.
        let mut procedures = HashMap::with_capacity(cu.tests.len());
        let mut globals = Vec::new();
        let mut handler_kinds = HashMap::new();
        let mut pending = vec![object];
        while let Some(node) = pending.pop() {
            let mut cursor = node.walk();
            match node.kind() {
                "procedure_declaration" => {
                    let name = node.child_by_field_name("name").or_else(|| {
                        node.named_children(&mut cursor).find(|child| {
                            matches!(child.kind(), "identifier" | "quoted_identifier")
                        })
                    });
                    if let Some(name) = name.and_then(|n| n.utf8_text(source).ok()) {
                        let key = name.unquote_identifier().identifier_key();
                        if handler_names.remove(&key) {
                            let kinds = [
                                "MessageHandler",
                                "ConfirmHandler",
                                "StrMenuHandler",
                                "HyperlinkHandler",
                            ]
                            .into_iter()
                            .filter(|kind| procedure_has_attribute(node, source, kind))
                            .collect();
                            handler_kinds.insert(key.clone(), kinds);
                        }
                        procedures.entry(key).or_insert_with(|| node.byte_range());
                    }
                }
                "object_var_section" => globals.push(node.byte_range()),
                "trigger_declaration" => {}
                _ => pending.extend(node.named_children(&mut cursor)),
            }
        }
        Self {
            parse,
            tests,
            procedures,
            globals,
            handler_kinds,
        }
    }

    fn declaration(&self, range: &Range<usize>, kind: &str) -> Option<Node<'_>> {
        let mut node = self
            .parse
            .1
            .root_node()
            .named_descendant_for_byte_range(range.start, range.end)?;
        while node.kind() != kind {
            node = node.parent()?;
        }
        Some(node)
    }

    fn procedure(&self, name: &str) -> Option<Node<'_>> {
        self.declaration(
            self.procedures.get(&name.identifier_key())?,
            "procedure_declaration",
        )
    }

    fn bind_globals(&self, frame: &mut CallFrame) {
        // A cloned frame could share a mutable List or Dictionary between tests.
        for range in &self.globals {
            if let Some(section) = self.declaration(range, "object_var_section") {
                al_runtime::interpreter::dispatch::bind_object_globals(
                    section,
                    self.parse.0.as_bytes(),
                    frame,
                );
            }
        }
    }
}

/// The `begin_end_block` body of a `procedure_declaration`, if present.
fn procedure_body<'a>(proc_node: Node<'a>) -> Option<Node<'a>> {
    for i in 0..proc_node.named_child_count() {
        if let Some(child) = proc_node.named_child(i) {
            if child.kind() == "begin_end_block" {
                return Some(child);
            }
        }
    }
    None
}

async fn send_event(tx: &mpsc::Sender<TestEvent>, event: TestEvent) -> Result<(), TestRunnerError> {
    tx.send(event).await.map_err(channel_closed)
}

fn channel_closed<T>(_: T) -> TestRunnerError {
    warn!("interpreter test event channel closed; aborting run");
    TestRunnerError::ChannelClosed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::RunOptions;
    use tokio::sync::mpsc;

    fn make_session() -> InterpMode {
        InterpMode::new(Arc::new(Workspace::new()))
    }

    /// What the dispatcher does with a request: match it with the workspace.
    fn select(session: &InterpMode, tests: &[TestId], filter: Option<&str>) -> TestSelection {
        let discovered: Vec<_> = al_analysis::queries::tests::discover_tests(&session.workspace)
            .expect("discovery")
            .into_iter()
            .map(Arc::new)
            .collect();
        TestSelection::resolve(tests, &discovered, filter).expect("selection")
    }

    async fn collect_events(
        session: &InterpMode,
        tests: Vec<TestId>,
        opts: RunOptions,
    ) -> Vec<TestEvent> {
        collect_selected_events(session, select(session, &tests, None), opts).await
    }

    async fn collect_selected_events(
        session: &InterpMode,
        tests: TestSelection,
        opts: RunOptions,
    ) -> Vec<TestEvent> {
        let (tx, mut rx) = mpsc::channel(256);
        session
            .run(tests, opts, tx)
            .await
            .expect("run must succeed");
        let mut events = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            events.push(evt);
        }
        events
    }

    /// 1-based line number of the first source line containing `needle`.
    fn line_of(src: &str, needle: &str) -> u32 {
        src.lines()
            .position(|l| l.contains(needle))
            .map(|i| i as u32 + 1)
            .unwrap_or_else(|| panic!("needle {needle:?} not found in source"))
    }

    #[test]
    fn coverage_report_rejects_poisoned_accumulator() {
        let session = InterpMode::with_coverage(Arc::new(Workspace::new()));
        let poison_target = Arc::clone(&session.coverage);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.lock().unwrap();
            panic!("poison coverage accumulator for test");
        })
        .join();

        let error = session.coverage_report().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("coverage accumulator lock is poisoned"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn dynamic_mode_reports_executed_lines_and_branches() {
        let source = r#"codeunit 50110 "Cov Tests"
{
    Subtype = Test;

    [Test]
    procedure TestBranch()
    var
        x: Integer;
    begin
        x := 1;
        if x = 1 then
            x := 100
        else
            x := 200;
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/CovTests.al");
        workspace
            .file_index
            .add_file(path.clone(), source.to_string());

        let session = InterpMode::with_coverage(Arc::new(workspace));
        assert!(session.collects_coverage());

        let tests = vec![TestId {
            codeunit_id: 50110,
            codeunit_name: "Cov Tests".to_string(),
            method_name: Some("TestBranch".to_string()),
        }];

        let events = collect_events(&session, tests, RunOptions::default()).await;

        let passed = events.iter().any(|e| {
            matches!(e, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        });
        assert!(passed, "TestBranch should pass; events: {events:?}");

        let report = session.coverage_report().unwrap();
        assert_eq!(report.files.len(), 1, "exactly one file should be reported");
        let file = &report.files[0];

        let taken = line_of(source, "x := 100");
        let untaken = line_of(source, "x := 200");
        let if_line = line_of(source, "if x = 1");

        assert!(
            file.executed_lines.contains(&taken),
            "taken branch (x := 100) must be in the report; got {:?}",
            file.executed_lines
        );
        assert!(
            !file.executed_lines.contains(&untaken),
            "not-taken branch (x := 200) must NOT be in the report; got {:?}",
            file.executed_lines
        );

        let branch = file
            .branches
            .iter()
            .find(|b| b.line == if_line)
            .expect("if branch decision recorded");
        assert_eq!(branch.then_taken, 1);
        assert_eq!(branch.else_taken, 0);
    }

    #[tokio::test]
    async fn record_mode_executes_workspace_table_operations_and_pure_mode_rejects_them() {
        let table_source = r#"table 50130 "Native Entry"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Amount; Integer) { }
    }
    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}
"#;
        let test_source = r#"codeunit 50131 "Record Runtime Tests"
{
    Subtype = Test;

    [Test]
    procedure InsertAndRead()
    var
        Entry: Record "Native Entry";
    begin
        Entry.Init();
        Entry."No." := 'A';
        Entry.Amount := 42;
        Entry.Insert();
        Entry.Reset();
        if Entry.Count() <> 1 then
            Error('expected one record');
        if not Entry.Get('A') then
            Error('record not found');
        if Entry.Amount <> 42 then
            Error('amount was %1', Entry.Amount);
    end;
}
"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/NativeEntry.Table.al"),
            table_source.to_string(),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/RecordRuntimeTests.Codeunit.al"),
            test_source.to_string(),
        );
        let workspace = Arc::new(workspace);
        let target = TestId {
            codeunit_id: 50131,
            codeunit_name: "Record Runtime Tests".to_string(),
            method_name: Some("InsertAndRead".to_string()),
        };

        let record_events = collect_events(
            &InterpMode::with_records(Arc::clone(&workspace)),
            vec![target.clone()],
            RunOptions::default(),
        )
        .await;
        assert!(record_events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "record-backed interpreter should pass: {record_events:?}");

        let pure_events = collect_events(
            &InterpMode::new(workspace),
            vec![target],
            RunOptions::default(),
        )
        .await;
        assert!(
            pure_events.iter().any(|event| {
                matches!(event, TestEvent::CaseResult { result, .. }
                if result.status == TestStatus::Skip
                    && result.error.as_deref().is_some_and(|e| e.contains("pure-logic")))
            }),
            "pure interpreter must report a record operation as not run locally: {pure_events:?}"
        );
    }

    /// A setup table and its card page share a name. With the page indexed
    /// first, the runtime found the page and failed every record operation
    /// on the table.
    #[tokio::test]
    async fn table_that_shares_its_name_with_a_page_indexed_first_runs_locally() {
        let page_source = r#"page 50132 "My Setup"
{
    SourceTable = "My Setup";
}
"#;
        let table_source = r#"table 50132 "My Setup"
{
    fields
    {
        field(1; "Primary Key"; Code[10]) { }
        field(2; Stamp; Text[30]) { }
    }
    keys
    {
        key(PK; "Primary Key") { }
    }

    trigger OnInsert()
    begin
        Stamp := 'inserted';
    end;
}
"#;
        let test_source = r#"codeunit 50133 "Setup Tests"
{
    Subtype = Test;

    [Test]
    procedure InsertRunsTrigger()
    var
        Setup: Record "My Setup";
    begin
        Setup.Init();
        Setup.Insert(true);
        Setup.FindFirst();
        if Setup.Stamp <> 'inserted' then
            Error('stamp was %1', Setup.Stamp);
    end;
}
"#;
        let workspace = Workspace::new();
        for (path, source) in [
            ("/tmp/MySetup.Page.al", page_source),
            ("/tmp/MySetup.Table.al", table_source),
            ("/tmp/SetupTests.Codeunit.al", test_source),
        ] {
            workspace
                .file_index
                .add_file(std::path::PathBuf::from(path), source.to_string());
        }
        let events = collect_events(
            &InterpMode::with_records(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50133,
                codeunit_name: "Setup Tests".to_string(),
                method_name: Some("InsertRunsTrigger".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(
            events.iter().any(|event| {
                matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
            }),
            "the table's record operations must run: {events:?}"
        );
    }

    #[tokio::test]
    async fn uninitialized_local_uses_default_value() {
        let source = r#"codeunit 50120 "Uninit Tests"
{
    Subtype = Test;

    [Test]
    procedure ReadsUnassignedLocal()
    var
        t: Text;
        u: Text;
    begin
        u := 'x' + t + 'y';
        if u <> 'xy' then
            Error('expected xy');
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/UninitTests.al");
        workspace.file_index.add_file(path, source.to_string());

        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50120,
            codeunit_name: "Uninit Tests".to_string(),
            method_name: Some("ReadsUnassignedLocal".to_string()),
        }];

        let events = collect_events(&session, tests, RunOptions::default()).await;
        let passed = events.iter().any(|e| {
            matches!(e, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        });
        assert!(
            passed,
            "reading a zero-initialized local must pass, not error; events: {events:?}"
        );
    }

    #[tokio::test]
    async fn static_mode_collects_no_dynamic_coverage() {
        let source = r#"codeunit 50111 "Plain Tests"
{
    Subtype = Test;

    [Test]
    procedure TestPlain()
    var
        x: Integer;
    begin
        x := 1;
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/PlainTests.al");
        workspace
            .file_index
            .add_file(path.clone(), source.to_string());

        let session = make_session(); // InterpMode::new — static mode
        assert!(!session.collects_coverage());

        let tests = vec![TestId {
            codeunit_id: 50111,
            codeunit_name: "Plain Tests".to_string(),
            method_name: Some("TestPlain".to_string()),
        }];

        let _events = collect_events(&session, tests, RunOptions::default()).await;

        assert!(
            session.coverage_report().unwrap().is_empty(),
            "static mode must not produce dynamic coverage"
        );
    }

    /// `al-explorer test-run <id>` sends no `codeunitName`, so the daemon fills
    /// the field with the ID as a string. The interpreter used that string as
    /// the current object of the call frame, and an unqualified call to a
    /// sibling procedure then failed with `object '50144' not found in
    /// workspace`. The discovered codeunit carries the real name.
    #[tokio::test]
    async fn numeric_codeunit_name_still_resolves_sibling_calls() {
        let source = r#"codeunit 50144 "Sibling Tests"
{
    Subtype = Test;

    [Test]
    procedure TestCallsSibling()
    var
        Total: Integer;
    begin
        Total := AddOne(1);
        if Total <> 2 then
            Error('sibling call returned %1', Total);
    end;

    local procedure AddOne(Input: Integer): Integer
    begin
        exit(Input + 1);
    end;
}
"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/SiblingTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50144,
                // What `tests/run` substitutes when the caller gave only an ID.
                codeunit_name: "50144".to_string(),
                method_name: Some("TestCallsSibling".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        let result = events
            .iter()
            .find_map(|event| match event {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .expect("a case result");
        assert_eq!(
            result.status,
            TestStatus::Pass,
            "sibling call must resolve through the indexed object name: {:?}",
            result.error
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                TestEvent::SuiteComplete { summary, .. } if summary.name == "Sibling Tests"
            )),
            "the summary must report the indexed name, not the ID: {events:?}"
        );
    }

    #[tokio::test]
    async fn empty_tests_emits_only_session_complete() {
        let session = make_session();
        let events = collect_events(&session, vec![], RunOptions::default()).await;
        assert_eq!(
            events.len(),
            1,
            "expected exactly 1 event (SessionComplete), got {}",
            events.len()
        );
        match &events[0] {
            TestEvent::SessionComplete {
                total,
                passed,
                failed,
                skipped,
            } => {
                assert_eq!(*total, 0);
                assert_eq!(*passed, 0);
                assert_eq!(*failed, 0);
                assert_eq!(*skipped, 0);
            }
            other => panic!("expected SessionComplete, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn whole_codeunit_filter_expands_and_runs_only_matching_methods() {
        let source = r#"codeunit 50111 "Filtered Tests"
{
    Subtype = Test;

    [Test]
    procedure KeepThis()
    begin
    end;

    [Test]
    procedure SkipThisFailure()
    begin
        Error('filter did not exclude this method');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/FilteredTests.Codeunit.al"),
            source.to_string(),
        );
        let session = InterpMode::new(Arc::new(workspace));
        let whole = [TestId {
            codeunit_id: 50111,
            codeunit_name: "Filtered Tests".to_string(),
            method_name: None,
        }];
        let events = collect_selected_events(
            &session,
            select(&session, &whole, Some("Keep*")),
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                TestEvent::CaseResult { id, result }
                    if id.method_name.as_deref() == Some("KeepThis")
                        && result.status == TestStatus::Pass
            )
        }));
        assert!(!events.iter().any(|event| {
            matches!(
                event,
                TestEvent::CaseResult { id, .. }
                    if id.method_name.as_deref() == Some("SkipThisFailure")
            )
        }));
        assert!(
            events.iter().any(|event| {
                matches!(
                    event,
                    TestEvent::SessionComplete {
                        total: 1,
                        passed: 1,
                        failed: 0,
                        ..
                    }
                )
            }),
            "filtered totals must describe only the selected method: {events:?}"
        );
    }

    #[tokio::test]
    async fn unknown_codeunit_emits_fail_and_session_complete() {
        let session = make_session();
        let tests = vec![TestId {
            codeunit_id: 99999,
            codeunit_name: "NonExistentCU".to_string(),
            method_name: Some("TestProc".to_string()),
        }];
        let events = collect_events(&session, tests, RunOptions::default()).await;
        let last = events.last().expect("must have at least one event");
        assert!(
            matches!(last, TestEvent::SessionComplete { .. }),
            "last event must be SessionComplete; got {:?}",
            last
        );
        let fail_result = events.iter().find(|e| matches!(e, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Fail));
        assert!(
            fail_result.is_some(),
            "expected a Fail CaseResult for unknown codeunit"
        );
    }

    #[tokio::test]
    async fn library_assert_fixture_passes_in_interpreter() {
        let source = r#"codeunit 50101 "My Assert Tests"
{
    Subtype = Test;

    [Test]
    procedure TestAssertEqual()
    var
        Assert: Codeunit "Library Assert";
    begin
        Assert.AreEqual(1, 1, '');
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/TestAssertFixture.al");
        workspace
            .file_index
            .add_file(path.clone(), source.to_string());

        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50101,
            codeunit_name: "My Assert Tests".to_string(),
            method_name: Some("TestAssertEqual".to_string()),
        }];

        let (tx, mut rx) = mpsc::channel(256);
        session
            .run(select(&session, &tests, None), RunOptions::default(), tx)
            .await
            .expect("run must succeed");

        let mut events = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            events.push(evt);
        }

        let results: Vec<&TestMethodResult> = events
            .iter()
            .filter_map(|e| match e {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "expected one CaseResult, got {events:?}");
        assert_eq!(
            results[0].status,
            TestStatus::Pass,
            "Assert.AreEqual(1, 1, '') should pass; error: {:?}",
            results[0].error
        );
    }

    #[tokio::test]
    async fn duplicate_test_ids_deduplicated() {
        let source = r#"codeunit 50103 "Dup Tests"
{
    Subtype = Test;

    [Test]
    procedure TestPasses()
    begin
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/DupTests.al");
        workspace
            .file_index
            .add_file(path.clone(), source.to_string());

        let session = InterpMode::new(Arc::new(workspace));
        let one = TestId {
            codeunit_id: 50103,
            codeunit_name: "Dup Tests".to_string(),
            method_name: Some("TestPasses".to_string()),
        };
        let tests = vec![one.clone(), one];

        let events = collect_events(&session, tests, RunOptions::default()).await;

        let case_results = events
            .iter()
            .filter(|e| matches!(e, TestEvent::CaseResult { .. }))
            .count();
        assert_eq!(
            case_results, 1,
            "duplicate TestId must yield one CaseResult, got {events:?}"
        );

        match events.last() {
            Some(TestEvent::SessionComplete { total, .. }) => {
                assert_eq!(*total, 1, "total must not be inflated by the duplicate");
            }
            other => panic!("expected SessionComplete last, got {other:?}"),
        }
    }

    /// `count` codeunits from 50200 on, each with the tests First and Second,
    /// which run `body`.
    fn codeunits(count: i32, body: &str) -> (Arc<Workspace>, Vec<TestId>) {
        let workspace = Workspace::new();
        let mut tests = Vec::new();
        for codeunit_id in 50200..50200 + count {
            let codeunit_name = format!("Unit {codeunit_id}");
            let method = |name: &str| {
                format!(
                    "    [Test]\n    procedure {name}()\n    var\n        I: Integer;\n    \
                     begin\n        {body}\n    end;\n"
                )
            };
            workspace.file_index.add_file(
                std::path::PathBuf::from(format!("/tmp/Unit{codeunit_id}.Codeunit.al")),
                format!(
                    "codeunit {codeunit_id} \"{codeunit_name}\"\n{{\n    Subtype = Test;\n\n{}\n{}}}\n",
                    method("First"),
                    method("Second")
                ),
            );
            tests.push(TestId {
                codeunit_id,
                codeunit_name,
                method_name: None,
            });
        }
        (Arc::new(workspace), tests)
    }

    #[tokio::test]
    async fn codeunit_tests_share_syntax_but_start_with_fresh_globals() {
        let session = make_session();
        let source = r#"codeunit 50200 "Unit 50200"
{
    Subtype = Test;
    var
        Numbers: List of [Integer];

    [TestInitialize]
    procedure Setup()
    begin
        if Numbers.Count() <> 0 then Error('previous test leaked its list');
        Numbers.Add(1);
    end;

    [Test]
    procedure "First ""case"""() begin Numbers.Add(2); end;

    [Test]
    procedure Second() begin Numbers.Add(3); end;

    [TestCleanup]
    procedure Cleanup()
    begin
        if Numbers.Count() <> 2 then Error('missing initialized or test value');
    end;
}"#;
        let index = &session.workspace.file_index;
        index.add_file("/tmp/FreshGlobals.al".into(), source.to_string());
        let unit = TestId {
            codeunit_id: 50200,
            codeunit_name: "Unit 50200".to_string(),
            method_name: None,
        };
        let selected = select(&session, &[unit], None);
        let before = index.text_copies();
        let events = collect_selected_events(&session, selected, RunOptions::default()).await;
        assert!(
            matches!(
                events.last(),
                Some(TestEvent::SessionComplete {
                    total: 2,
                    passed: 2,
                    ..
                })
            ),
            "{events:?}"
        );
        assert_eq!(index.text_copies() - before, 0);
    }

    #[tokio::test]
    async fn an_edit_between_tests_replaces_the_procedure_and_handler_ranges() {
        let session = InterpMode::with_coverage(Arc::new(Workspace::new()));
        let path = std::path::PathBuf::from("/tmp/EditedTests.al");
        let source = r#"codeunit 50201 "Edited Tests"
{
    Subtype = Test;
    [Test] procedure First() begin end;
    [Test] procedure Middle() begin end;
    [Test]
    [HandlerFunctions('showmessage')]
    procedure LastCase() begin Error('old body'); end;

    [ConfirmHandler]
    procedure ShowMessage(Msg: Text[1024]) begin end;
}
codeunit 50202 Other
{
    procedure LastCase() begin Error('wrong object'); end;
}"#;
        let edited = format!("// shifted ranges\n{source}")
            .replace("Error('old body')", "Message('edited body')")
            .replace("[ConfirmHandler]", "[MessageHandler]");
        let edited_line = line_of(&edited, "Message('edited body')");
        let index = &session.workspace.file_index;
        index.add_file(path.clone(), source.to_string());
        let unit = TestId {
            codeunit_id: 50201,
            codeunit_name: "Edited Tests".to_string(),
            method_name: None,
        };
        let selected = select(&session, &[unit], None);
        // With one slot, Middle cannot send both its events and start LastCase
        // until we read again after the edit.
        let (tx, mut rx) = mpsc::channel(1);
        let run = session.run(selected, RunOptions::default(), tx);
        let observe = async {
            let mut results = Vec::new();
            while let Some(event) = rx.recv().await {
                if let TestEvent::CaseResult { result, .. } = event {
                    if result.name == "First" {
                        index.add_file(path.clone(), edited.clone());
                    }
                    results.push(result);
                }
            }
            results
        };
        let (outcome, results) = tokio::join!(run, observe);
        outcome.expect("run");
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(
            results.iter().all(|r| r.status == TestStatus::Pass),
            "{results:?}"
        );
        let report = session.coverage_report().expect("coverage");
        assert_eq!(report.files.len(), 1);
        assert!(
            report.files[0].executed_lines.contains(&edited_line),
            "{report:?}"
        );
    }

    /// Long enough that the runs of all permitted codeunits overlap.
    const BUSY: &str = "while I < 3000 do I += 1;";

    #[tokio::test]
    async fn a_parallel_run_keeps_to_its_ceiling_and_reports_the_same() {
        let (workspace, tests) = codeunits(10, BUSY);
        let mut reports = Vec::new();
        for (parallel, max_parallel, expected) in [
            (false, None, 1),
            (false, Some(3), 1),
            (true, Some(0), 1),
            (true, Some(1), 1),
            (true, Some(2), 2),
            (true, None, crate::session::DEFAULT_MAX_PARALLEL),
        ] {
            let opts = RunOptions {
                parallel,
                max_parallel,
                ..RunOptions::default()
            };
            let units = ActiveUnits::new(&opts);
            let session = InterpMode::with_coverage(Arc::clone(&workspace)).sharing(&units);
            let events = collect_events(&session, tests.clone(), opts).await;
            assert_eq!(
                units.peak(),
                expected,
                "parallel {parallel}, max {max_parallel:?}"
            );
            // Codeunits overlap, and the events of one keep their order.
            for test in &tests {
                let of_unit: Vec<String> = events
                    .iter()
                    .filter_map(|event| match event {
                        TestEvent::CaseStarted { id } if id.codeunit_id == test.codeunit_id => {
                            Some(format!("start {}", id.method_name.as_deref().unwrap()))
                        }
                        TestEvent::CaseResult { id, result }
                            if id.codeunit_id == test.codeunit_id =>
                        {
                            Some(format!("{:?} {}", result.status, result.name))
                        }
                        TestEvent::SuiteComplete {
                            codeunit_id,
                            summary,
                        } if *codeunit_id == test.codeunit_id => {
                            Some(format!("complete {}", summary.passed))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    of_unit,
                    [
                        "start First",
                        "Pass First",
                        "start Second",
                        "Pass Second",
                        "complete 2"
                    ]
                );
            }
            assert!(
                matches!(
                    events.last(),
                    Some(TestEvent::SessionComplete {
                        total: 20,
                        passed: 20,
                        failed: 0,
                        skipped: 0
                    })
                ),
                "{:?}",
                events.last()
            );
            reports.push(format!("{:?}", session.coverage_report().unwrap()));
        }
        assert!(reports[0].contains("Unit50200"), "{}", reports[0]);
        assert!(reports.iter().all(|report| *report == reports[0]));
    }

    #[tokio::test]
    async fn two_sessions_of_one_request_share_the_ceiling() {
        let (workspace, tests) = codeunits(8, BUSY);
        let (logic_tests, record_tests) = tests.split_at(4);
        for (max_parallel, expected) in [(1, 1), (3, 3)] {
            let opts = RunOptions {
                parallel: true,
                max_parallel: Some(max_parallel),
                ..RunOptions::default()
            };
            let units = ActiveUnits::new(&opts);
            let logic = InterpMode::new(Arc::clone(&workspace)).sharing(&units);
            let records = InterpMode::with_records(Arc::clone(&workspace)).sharing(&units);
            tokio::join!(
                collect_events(&logic, logic_tests.to_vec(), opts.clone()),
                collect_events(&records, record_tests.to_vec(), opts.clone()),
            );
            assert_eq!(units.peak(), expected);
        }
    }

    /// Codeunit after codeunit of endless tests with a deadline of a minute
    /// each, and a reader that leaves at the first event.
    #[tokio::test]
    async fn a_run_nobody_reads_ends_in_the_middle_of_its_tests() {
        let (workspace, tests) = codeunits(6, "while true do I := 1;");
        let opts = RunOptions {
            parallel: true,
            max_parallel: Some(2),
            timeout_ms: Some(60_000),
            ..RunOptions::default()
        };
        let units = ActiveUnits::new(&opts);
        let session = InterpMode::new(workspace).sharing(&units);
        let (tx, mut rx) = mpsc::channel(1);
        let selection = select(&session, &tests, None);
        let start = Instant::now();
        let (ended, ()) = tokio::join!(session.run(selection, opts, tx), async move {
            let first = rx.recv().await;
            assert!(matches!(first, Some(TestEvent::CaseStarted { .. })));
        });
        assert!(
            matches!(ended, Err(TestRunnerError::ChannelClosed)),
            "{ended:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn a_test_past_its_deadline_frees_its_place_for_the_next_codeunit() {
        let (workspace, mut tests) = codeunits(3, "if true then exit;");
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/Endless.Codeunit.al"),
            "codeunit 50190 Endless\n{\n    Subtype = Test;\n\n    [Test]\n    procedure Never()\n    \
             begin\n        while true do;\n    end;\n}\n"
                .to_string(),
        );
        tests.insert(
            0,
            TestId {
                codeunit_id: 50190,
                codeunit_name: "Endless".to_string(),
                method_name: None,
            },
        );
        let opts = RunOptions {
            parallel: true,
            max_parallel: Some(1),
            timeout_ms: Some(200),
            ..RunOptions::default()
        };
        let events = collect_events(&InterpMode::new(workspace), tests, opts).await;
        let failures: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                TestEvent::CaseResult { result, .. } if result.status == TestStatus::Fail => {
                    Some((result.name.as_str(), result.failure_kind))
                }
                _ => None,
            })
            .collect();
        assert_eq!(failures, [("Never", Some(TestFailureKind::Timeout))]);
        assert!(
            matches!(
                events.last(),
                Some(TestEvent::SessionComplete {
                    total: 7,
                    passed: 6,
                    failed: 1,
                    skipped: 0
                })
            ),
            "{:?}",
            events.last()
        );
    }

    /// A body stuck in one step, here parked for good, is reported once the
    /// limit passes, and its thread is left behind.
    #[test]
    fn run_watched_stops_waiting_for_a_stuck_body() {
        let start = Instant::now();
        let watched = run_watched(
            Duration::from_millis(100),
            || false,
            |_| loop {
                std::thread::park();
            },
        )
        .expect("start the thread");
        assert!(matches!(watched, Watched::Overran));
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    /// The runner left a test stuck in one statement running at full speed
    /// after it stopped waiting (R13-RT-4). It now raises the cancel flag the
    /// body reads.
    #[test]
    fn run_watched_raises_the_cancel_flag_when_it_stops_waiting() {
        let (stopped, seen) = std::sync::mpsc::channel();
        let watched = run_watched(
            Duration::from_millis(100),
            || false,
            move |cancel| {
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = stopped.send(());
            },
        )
        .expect("start the thread");
        assert!(matches!(watched, Watched::Overran));
        seen.recv_timeout(Duration::from_secs(10))
            .expect("the body sees the cancel flag");
    }

    #[test]
    fn run_watched_returns_what_the_body_returns_or_that_it_panicked() {
        let watched =
            run_watched(Duration::from_secs(60), || false, |_| 7).expect("start the thread");
        assert!(matches!(watched, Watched::Finished(7)));
        let watched = run_watched(
            Duration::from_secs(60),
            || false,
            |_| -> u8 { panic!("body panics") },
        )
        .expect("start the thread");
        assert!(matches!(&watched, Watched::Panicked(message) if message == "body panics"));
    }

    /// Three tests where the second panics in the runner. The run reports all
    /// three: the first and third pass, and the second fails with the panic
    /// message.
    #[tokio::test]
    async fn a_panicking_test_fails_and_the_run_continues() {
        let source = r#"codeunit 50112 "Panic Tests"
{
    Subtype = Test;

    [Test]
    procedure First()
    begin
    end;

    [Test]
    procedure RunnerHookPanics()
    begin
    end;

    [Test]
    procedure Third()
    begin
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/PanicTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50112,
                codeunit_name: "Panic Tests".to_string(),
                method_name: None,
            }],
            RunOptions::default(),
        )
        .await;
        let results: Vec<(String, TestStatus, Option<String>)> = events
            .iter()
            .filter_map(|event| match event {
                TestEvent::CaseResult { id, result } => Some((
                    id.method_name.clone().unwrap_or_default(),
                    result.status.clone(),
                    result.error.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 3, "{events:?}");
        assert_eq!(results[0].0, "First");
        assert_eq!(results[0].1, TestStatus::Pass);
        assert_eq!(results[1].0, PANICKING_TEST_PROCEDURE);
        assert_eq!(results[1].1, TestStatus::Fail);
        assert_eq!(
            results[1].2.as_deref(),
            Some(
                "the interpreter panicked running 'Panic Tests.RunnerHookPanics': \
                 the runner test hook panicked"
            )
        );
        assert_eq!(results[2].0, "Third");
        assert_eq!(results[2].1, TestStatus::Pass);
    }

    /// `B.Contains(N)` with `A.Add(B); B.Add(A); N.Add(E)` compares a copy of
    /// `B`'s elements, so it takes the lock once, and the runner stops waiting
    /// at the deadline plus [`DEADLINE_GRACE`].
    #[tokio::test]
    async fn a_test_searching_a_list_in_a_cycle_ends_within_its_deadline() {
        let source = r#"codeunit 50392 "Cycle Tests"
{
    Subtype = Test;

    [Test]
    procedure ContainsInACycle()
    var
        A: List of [Integer];
        B: List of [Integer];
        N: List of [Integer];
        E: List of [Integer];
    begin
        A.Add(B);
        B.Add(A);
        N.Add(E);
        if B.Contains(N) then
            Error('B does not hold N');
    end;
}
"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/CycleTests.al"),
            source.to_string(),
        );
        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50392,
            codeunit_name: "Cycle Tests".to_string(),
            method_name: Some("ContainsInACycle".to_string()),
        }];
        let opts = RunOptions {
            timeout_ms: Some(200),
            ..RunOptions::default()
        };
        let start = Instant::now();
        let events = collect_events(&session, tests, opts).await;
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );
        let result = events
            .iter()
            .find_map(|event| match event {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .expect("a case result");
        assert_eq!(result.status, TestStatus::Pass, "{:?}", result.error);
    }

    #[tokio::test]
    async fn failing_assert_are_equal_emits_fail_with_expected_in_error() {
        let source = r#"codeunit 50102 "Fail Tests"
{
    Subtype = Test;

    [Test]
    procedure TestExpectedFail()
    var
        Assert: Codeunit "Library Assert";
    begin
        Assert.AreEqual(1, 2, 'expected');
    end;
}
"#;
        let workspace = Workspace::new();
        let path = std::path::PathBuf::from("/tmp/FailTests.al");
        workspace
            .file_index
            .add_file(path.clone(), source.to_string());

        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50102,
            codeunit_name: "Fail Tests".to_string(),
            method_name: Some("TestExpectedFail".to_string()),
        }];

        let (tx, mut rx) = mpsc::channel(256);
        session
            .run(select(&session, &tests, None), RunOptions::default(), tx)
            .await
            .expect("run must succeed");

        let mut events = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            events.push(evt);
        }

        let results: Vec<&TestMethodResult> = events
            .iter()
            .filter_map(|e| match e {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "expected one CaseResult, got {events:?}");
        assert_eq!(
            results[0].status,
            TestStatus::Fail,
            "expected Fail status; got {:?}",
            results[0]
        );
        let error = results[0].error.as_deref().unwrap_or_default();
        assert!(
            error.contains("expected"),
            "the Assert message should reach the error; got {error:?}"
        );
    }

    #[tokio::test]
    async fn deadline_in_asserterror_fails_as_timeout() {
        let source = r#"codeunit 50150 "Deadline Tests"
{
    Subtype = Test;

    [Test]
    procedure Spins()
    begin
        asserterror Loop();
    end;

    local procedure Loop()
    begin
        while true do;
    end;
}
"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/DeadlineTests.al"),
            source.to_string(),
        );
        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50150,
            codeunit_name: "Deadline Tests".to_string(),
            method_name: Some("Spins".to_string()),
        }];
        let opts = RunOptions {
            timeout_ms: Some(50),
            ..RunOptions::default()
        };
        let events = collect_events(&session, tests, opts).await;
        let results: Vec<&TestMethodResult> = events
            .iter()
            .filter_map(|e| match e {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "expected one CaseResult, got {events:?}");
        let result = results[0];
        assert_eq!(result.status, TestStatus::Fail, "{result:?}");
        assert_eq!(
            result.failure_kind,
            Some(TestFailureKind::Timeout),
            "{result:?}"
        );

        // asserterror must not catch the deadline, so the JUnit entry is an error, not a failure.
        let codeunit = TestCodeunitResult::from_methods(
            "Deadline Tests".to_string(),
            50150,
            vec![result.clone()],
        );
        let mut xml = Vec::new();
        crate::output::write_junit(&[codeunit], &mut xml).expect("write JUnit");
        let xml = String::from_utf8(xml).expect("JUnit output is UTF-8");
        assert!(xml.contains("<error"), "{xml}");
        assert!(xml.contains(r#"type="Timeout""#), "{xml}");
    }

    #[tokio::test]
    async fn unflushed_duplicate_fails_the_test_at_completion() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/Buffered.Table.al"),
            r#"table 50140 Buffered {
                fields { field(1; Id; Integer) { } }
                keys { key(PK; Id) { } }
            }"#
            .to_string(),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/BufferedTests.Codeunit.al"),
            r#"codeunit 50141 "Buffered Tests" {
                Subtype = Test;
                [Test]
                procedure Duplicate()
                var R: Record Buffered;
                begin
                    R.Id := 1;
                    R.Insert();
                    R.Insert();
                end;
            }"#
            .to_string(),
        );
        let events = collect_events(
            &InterpMode::with_records(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50141,
                codeunit_name: "Buffered Tests".into(),
                method_name: Some("Duplicate".into()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| matches!(event, TestEvent::CaseResult { result, .. }
            if result.status == TestStatus::Fail && result.error.as_deref().is_some_and(|e| e.contains("already exists")))), "{events:?}");
    }

    #[tokio::test]
    async fn test_initialize_shares_record_context_with_test_body() {
        let table = r#"table 50140 "Lifecycle Entry"
{
    fields { field(1; "No."; Code[20]) { } }
    keys { key(PK; "No.") { } }
}"#;
        let tests_source = r#"codeunit 50141 "Lifecycle Tests"
{
    Subtype = Test;
    var
        Initialized: Boolean;

    [TestInitialize]
    procedure SetUp()
    var Entry: Record "Lifecycle Entry";
    begin
        Initialized := true;
        Entry."No." := 'INIT';
        Entry.Insert();
    end;

    [Test]
    procedure SeesInitializedRecord()
    var Entry: Record "Lifecycle Entry";
    begin
        if not Initialized then
            Error('initializer global was not visible');
        if not Entry.Get('INIT') then
            Error('initializer record was not visible');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/LifecycleEntry.Table.al"),
            table.to_string(),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/LifecycleTests.Codeunit.al"),
            tests_source.to_string(),
        );
        let session = InterpMode::with_records(Arc::new(workspace));
        let events = collect_events(
            &session,
            vec![TestId {
                codeunit_id: 50141,
                codeunit_name: "Lifecycle Tests".to_string(),
                method_name: Some("SeesInitializedRecord".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "initializer and test must share the record store: {events:?}");
    }

    #[tokio::test]
    async fn test_cleanup_runs_and_its_failure_is_reported() {
        let source = r#"codeunit 50142 "Cleanup Tests"
{
    Subtype = Test;
    [Test]
    procedure BodyPasses() begin end;

    [TestCleanup]
    procedure TearDown()
    begin
        Error('cleanup executed');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/CleanupTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50142,
                codeunit_name: "Cleanup Tests".to_string(),
                method_name: Some("BodyPasses".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. }
                if result.status == TestStatus::Fail
                    && result.error.as_deref().is_some_and(|error| error.contains("cleanup executed")))
        }), "cleanup failure must fail the test: {events:?}");
    }

    #[tokio::test]
    async fn message_and_confirm_handlers_execute_locally() {
        let source = r#"codeunit 50143 "Handler Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('HandleMessage,HandleConfirm')]
    procedure Dialogs()
    begin
        Message('Hello %1', 'world');
        if not Confirm('Proceed?') then
            Error('confirm handler did not reply true');
    end;

    [MessageHandler]
    procedure HandleMessage(MessageText: Text[1024])
    begin
        if MessageText <> 'Hello world' then
            Error('wrong message: %1', MessageText);
    end;

    [ConfirmHandler]
    procedure HandleConfirm(Question: Text[1024]; var Reply: Boolean)
    begin
        if Question <> 'Proceed?' then
            Error('wrong question: %1', Question);
        Reply := true;
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/HandlerTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50143,
                codeunit_name: "Handler Tests".to_string(),
                method_name: Some("Dialogs".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "dialog handlers should execute and validate calls: {events:?}");
    }

    #[tokio::test]
    async fn unhandled_dialog_fails_instead_of_becoming_a_noop() {
        let source = r#"codeunit 50145 "Unhandled Dialog Tests"
{
    Subtype = Test;

    [Test]
    procedure OpensMessage()
    begin
        Message('must not disappear');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/UnhandledDialogTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50145,
                codeunit_name: "Unhandled Dialog Tests".to_string(),
                method_name: Some("OpensMessage".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(
            events.iter().any(|event| {
                matches!(
                    event,
                    TestEvent::CaseResult { result, .. }
                        if result.status == TestStatus::Fail
                            && result.error.as_deref().is_some_and(|error| error.contains("MessageHandler"))
                )
            }),
            "unhandled dialog must fail explicitly: {events:?}"
        );
    }

    #[tokio::test]
    async fn configured_handler_without_supported_attribute_fails_closed() {
        let source = r#"codeunit 50146 "Invalid Handler Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('NotAHandler')]
    procedure Dialogs()
    begin
        Message('must not disappear');
    end;

    procedure NotAHandler(MessageText: Text[1024])
    begin
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/InvalidHandlerTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50146,
                codeunit_name: "Invalid Handler Tests".to_string(),
                method_name: Some("Dialogs".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(
            events.iter().any(|event| {
                matches!(
                    event,
                    TestEvent::CaseResult { result, .. }
                        if result.status == TestStatus::Fail
                            && result.error.as_deref().is_some_and(|error| error.contains("exactly one supported"))
                )
            }),
            "invalid handler must fail explicitly: {events:?}"
        );
    }

    #[tokio::test]
    async fn strmenu_and_hyperlink_handlers_execute_locally() {
        let source = r#"codeunit 50144 "Deterministic Handler Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('HandleMenu,HandleLink')]
    procedure DeterministicDialogs()
    var
        Choice: Integer;
    begin
        Choice := StrMenu('First,Second', 1, 'Pick one');
        if Choice <> 2 then
            Error('menu handler did not select the second item');
        Hyperlink('https://example.test/item');
    end;

    [StrMenuHandler]
    procedure HandleMenu(MenuOptions: Text[1024]; var Choice: Integer; Instruction: Text[1024])
    begin
        if MenuOptions <> 'First,Second' then
            Error('wrong options: %1', MenuOptions);
        if Instruction <> 'Pick one' then
            Error('wrong instruction: %1', Instruction);
        Choice := 2;
    end;

    [HyperlinkHandler]
    procedure HandleLink(Link: Text[1024])
    begin
        if Link <> 'https://example.test/item' then
            Error('wrong link: %1', Link);
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/DeterministicHandlerTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50144,
                codeunit_name: "Deterministic Handler Tests".to_string(),
                method_name: Some("DeterministicDialogs".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "deterministic handlers should execute and write back Choice: {events:?}");
    }

    #[tokio::test]
    async fn confirm_default_is_not_a_placeholder_value() {
        let source = r#"codeunit 50146 "Default Reply Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('HandleConfirm')]
    procedure DefaultReply()
    var
        Answer: Boolean;
    begin
        Answer := Confirm('Delete %1?', true, 'DOC-001');
    end;

    [ConfirmHandler]
    procedure HandleConfirm(Question: Text[1024]; var Reply: Boolean)
    begin
        if Question <> 'Delete %1?' then
            Error('wrong question: %1', Question);
        if not Reply then
            Error('Reply did not start at the Default argument');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/DefaultReplyTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50146,
                codeunit_name: "Default Reply Tests".to_string(),
                method_name: Some("DefaultReply".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "Reply should start at the Default argument and the question should be unformatted: {events:?}");
    }

    #[tokio::test]
    async fn unused_handler_fails_the_test() {
        let source = r#"codeunit 50148 "Unused Handler Tests"
{
    Subtype = Test;

    [Test]
    [HandlerFunctions('HandleMessage')]
    procedure NoMessage()
    begin
    end;

    [MessageHandler]
    procedure HandleMessage(Msg: Text[1024])
    begin
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/UnusedHandlerTests.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50148,
                codeunit_name: "Unused Handler Tests".to_string(),
                method_name: Some("NoMessage".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(
            events.iter().any(|event| {
                matches!(event, TestEvent::CaseResult { result, .. }
                if result.status == TestStatus::Fail
                    && result.error.as_deref()
                        == Some("The following UI handlers were not executed: HandleMessage"))
            }),
            "an unused handler must fail the test with BC's message: {events:?}"
        );
    }

    #[tokio::test]
    async fn variable_storage_dequeue_writes_back() {
        let source = r#"codeunit 50147 "Variable Storage Round Trip"
{
    Subtype = Test;

    [Test]
    procedure RoundTrip()
    var
        LibraryVariableStorage: Codeunit "Library - Variable Storage";
        Assert: Codeunit "Library Assert";
        Result: Variant;
    begin
        LibraryVariableStorage.Enqueue('ABC');
        LibraryVariableStorage.Dequeue(Result);
        Assert.AreEqual('ABC', Result, '');
    end;
}"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/VariableStorageRoundTrip.Codeunit.al"),
            source.to_string(),
        );
        let events = collect_events(
            &InterpMode::new(Arc::new(workspace)),
            vec![TestId {
                codeunit_id: 50147,
                codeunit_name: "Variable Storage Round Trip".to_string(),
                method_name: Some("RoundTrip".to_string()),
            }],
            RunOptions::default(),
        )
        .await;
        assert!(events.iter().any(|event| {
            matches!(event, TestEvent::CaseResult { result, .. } if result.status == TestStatus::Pass)
        }), "Dequeue must write the value back to its var argument: {events:?}");
    }

    /// The declared Text length is known (maxstrlen.text). The later
    /// millisecond component has no measured unit code in Duration format 2.
    #[tokio::test]
    async fn a_gap_is_reported_as_not_run_locally() {
        let source = r#"codeunit 50102 "Gap Tests"
{
    Subtype = Test;

    [Test]
    procedure ReadsMaxStrLen()
    var
        T: Text;
        I: Integer;
        D: Duration;
    begin
        I := MaxStrLen(T);
        if I <> 2147483647 then
            Error('Wrong capacity for unbounded Text');
        D := 5400001;
        T := Format(D, 0, 2);
    end;
}
"#;
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/GapTests.al"),
            source.to_string(),
        );
        let session = InterpMode::new(Arc::new(workspace));
        let tests = vec![TestId {
            codeunit_id: 50102,
            codeunit_name: "Gap Tests".to_string(),
            method_name: Some("ReadsMaxStrLen".to_string()),
        }];
        let events = collect_events(&session, tests, RunOptions::default()).await;
        let result = events
            .iter()
            .find_map(|event| match event {
                TestEvent::CaseResult { result, .. } => Some(result),
                _ => None,
            })
            .expect("one result");
        assert_eq!(result.status, TestStatus::Skip, "{result:?}");
        assert!(
            result.error.as_deref().is_some_and(|error| error
                .starts_with("Not supported by the local runtime: ")
                && error.contains("standard format 2 of a Duration")),
            "{result:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                TestEvent::SessionComplete {
                    passed: 0,
                    failed: 0,
                    skipped: 1,
                    ..
                }
            )),
            "{events:?}"
        );
    }
}
