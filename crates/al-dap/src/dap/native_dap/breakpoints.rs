//! setBreakpoints, and the two paths a breakpoint can take to BC.
//!
//! A client sends breakpoints before launch completes, so they are queued per
//! source path and replaced wholesale, which mirrors BC's own full-replace
//! semantics. Once a session exists the queue drains and each row is
//! re-verified with a `breakpoint` event.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::dap::bc_debug::position::client_line_to_debugger;
use crate::dap::bc_debug::BcDebugSession;
use crate::dap::Result;

use super::{
    make_event, write_dap, BpRequest, NativeDapState, PendingBreakpoints, PendingSource,
    ResolvedObject,
};

/// The id the client sees for a verified breakpoint. BC's own ids are 64-bit
/// values that can be negative or above 2^53 (CDX Sandbox, 2026-11-27:
/// -1489521033646964736 and 8590952301680656384), which a client that reads
/// DAP integers as unsigned or as JavaScript numbers cannot hold. BC's id
/// stays in the adapter for RemoveBreakpoint.
static NEXT_CLIENT_BREAKPOINT_ID: AtomicU64 = AtomicU64::new(1);

fn next_client_breakpoint_id() -> u64 {
    NEXT_CLIENT_BREAKPOINT_ID.fetch_add(1, Ordering::Relaxed)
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
    pub(super) async fn handle_set_breakpoints<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        out: &mut W,
        request_seq: i64,
        command: &str,
        arguments: &serde_json::Value,
    ) -> Result<()> {
        let source_path = arguments
            .get("source")
            .and_then(|s| s.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let bp_requests = arguments
            .get("breakpoints")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let parsed = parse_bp_requests(&bp_requests);

        // Clone the Arc<BcDebugSession> while holding the session mutex,
        // then drop the guard immediately so no mutex is held across
        // the async breakpoint operations below (prevents deadlock).
        let session_arc = self.session.lock().await.clone();

        let result_bps = if let Some(s) = session_arc {
            let mut results = self
                .apply_breakpoints_to_session(&s, &source_path, &parsed)
                .await;
            // Every row gets an id, so a later session can report on it.
            let ids: Vec<u64> = results
                .iter_mut()
                .map(|bp| {
                    bp["id"].as_u64().unwrap_or_else(|| {
                        let id = next_client_breakpoint_id();
                        bp["id"] = serde_json::json!(id);
                        id
                    })
                })
                .collect();
            self.remember_breakpoints(
                &source_path,
                PendingSource {
                    requests: parsed,
                    ids,
                },
            )
            .await;
            results
        } else {
            // DAP clients (Zed included) send `setBreakpoints` during the
            // configuration phase — right after `initialized`, well before
            // `launch`/`attach` creates a session. Losing these would mean
            // every breakpoint set before launch silently never fires.
            // Queue them (replacing whatever was queued for this source
            // before) and answer unverified-pending rather than permanently
            // failed; `apply_pending_breakpoints` re-applies and re-verifies
            // them once a session exists.
            let queued = PendingSource {
                ids: parsed.iter().map(|_| next_client_breakpoint_id()).collect(),
                requests: parsed,
            };
            let answer = queued
                .iter()
                .zip(&queued.ids)
                .map(|((line, _), id)| {
                    serde_json::json!({
                        "id": id,
                        "verified": false,
                        "line": line,
                        "message": "Debug session not started yet; breakpoint will be verified once the session starts",
                    })
                })
                .collect();
            self.pending_breakpoints
                .lock()
                .await
                .insert(source_path.clone(), queued);
            answer
        };

        self.reply_body(
            out,
            request_seq,
            command,
            serde_json::json!({"breakpoints": result_bps}),
        )
        .await?;
        Ok(())
    }

    /// Add/replace the full breakpoint set for one source against a *live*
    /// BC session: remove any previously-tracked ids for that source, add
    /// the requested ones, and return each request's DAP `Breakpoint`
    /// result. Shared by `setBreakpoints` (session already exists) and
    /// `apply_pending_breakpoints` (session just started, applying requests
    /// queued while there was none).
    ///
    /// Each breakpoint is set on the object `resolve_object` finds for its
    /// line: a file can declare a table and then a codeunit, and BC routes a
    /// breakpoint by object type and ID.
    pub(super) async fn apply_breakpoints_to_session(
        &self,
        session: &BcDebugSession,
        source_path: &str,
        bp_requests: &[BpRequest],
    ) -> Vec<serde_json::Value> {
        let mut result_bps = Vec::new();

        // Hold the breakpoints lock for the ENTIRE remove → add → store
        // cycle so two concurrent setBreakpoints calls on the same
        // source_path serialise correctly. Without this hold-across-
        // await (tokio::sync::Mutex makes that safe), both callers
        // would read the same `old_ids`, both remove the same set on
        // BC, both add fresh breakpoints, and one caller's `new_ids`
        // would overwrite the other in the map — leaving the BC
        // server's bp set as the union of both adds but the local map
        // tracking only one half and orphaning the rest.
        let mut bps = self.breakpoints.lock().await;
        let old_ids: Vec<i64> = bps.remove(source_path).unwrap_or_default();
        let mut failed = Vec::new();
        for &id in &old_ids {
            if let Err(e) = session.remove_breakpoint(id).await {
                tracing::warn!(
                    breakpoint_id = id,
                    error = %e.log_text(),
                    "DAP setBreakpoints: removing prior breakpoint failed; \
                     keeping its id tracked for this file"
                );
                failed.push(id);
            }
        }

        let mut new_ids = Vec::new();
        for (line, condition) in bp_requests {
            let Some(object) = (self.resolve_object)(source_path, *line) else {
                result_bps.push(unresolved_object_breakpoint(source_path, *line));
                continue;
            };
            // Position.Create (Position.cs:92-100): subtract 1 only for a
            // one-based client.
            // DocumentHelper.cs:25-66: BC counts lines inside the object's own
            // compilation unit, see `object_line_shift`.
            let server_line = (client_line_to_debugger(*line, self.client_base.lines_start_at_1())
                + object.line_shift)
                .max(0);

            match session
                .add_breakpoint(
                    object.object_type,
                    object.object_id,
                    server_line,
                    0,
                    condition,
                )
                .await
            {
                Ok(result) => {
                    // BC's add_breakpoint can return Ok(Value::Null) or a
                    // payload without an Id field (bc_debug.rs:945). A
                    // breakpoint id of 0 is not a usable handle: we could
                    // neither remove it on a later setBreakpoints nor honour
                    // a "verified: true" claim. Treat a missing/zero id as a
                    // failure rather than recording an orphaned breakpoint.
                    match extract_breakpoint_id(&result) {
                        Some(bp_id) => {
                            new_ids.push(bp_id);
                            result_bps.push(serde_json::json!({
                                "id": next_client_breakpoint_id(),
                                "verified": true,
                                "line": line,
                            }));
                        }
                        None => {
                            tracing::warn!(
                                line = line,
                                keys = ?result
                                    .as_object()
                                    .map(|map| map.keys().cloned().collect::<Vec<_>>()),
                                "DAP setBreakpoints: BC accepted the breakpoint \
                                         but returned no usable id; not tracking it"
                            );
                            result_bps.push(serde_json::json!({
                                        "verified": false,
                                        "line": line,
                                        "message": "Breakpoint created but ID could not be extracted from BC response",
                                    }));
                        }
                    }
                }
                Err(e) => {
                    result_bps.push(serde_json::json!({
                        "verified": false,
                        "line": line,
                        "message": e.to_string(),
                    }));
                }
            }
        }
        bps.insert(
            source_path.to_string(),
            ids_to_keep(&old_ids, &failed, &new_ids),
        );
        drop(bps);
        result_bps
    }

    /// Keep the request armed for a source, see `known_breakpoints`.
    async fn remember_breakpoints(&self, source_path: &str, requests: PendingSource) {
        self.known_breakpoints
            .lock()
            .await
            .insert(source_path.to_string(), requests);
    }

    /// Re-apply `setBreakpoints` requests that were queued while no debug
    /// session existed yet (see `handle_set_breakpoints`). Called once after
    /// `launch`/`attach` establishes a session: resolves each queued
    /// source's AL object, adds the breakpoints on BC via the same path
    /// live `setBreakpoints` uses, and emits a `breakpoint` event per
    /// breakpoint so the client updates its initially-unverified rows. Each
    /// event carries the id the queued response gave that row.
    pub(super) async fn apply_pending_breakpoints<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        session: &BcDebugSession,
        out: &mut W,
    ) -> Result<()> {
        let pending: PendingBreakpoints = {
            let mut guard = self.pending_breakpoints.lock().await;
            std::mem::take(&mut *guard)
        };

        for (source_path, queued) in pending {
            let mut result_bps = self
                .apply_breakpoints_to_session(session, &source_path, &queued)
                .await;
            queued.keep_client_ids(&mut result_bps);
            self.remember_breakpoints(&source_path, queued).await;

            for mut bp in result_bps {
                bp["source"] = serde_json::json!({ "path": &source_path });
                write_dap(
                    out,
                    &make_event(
                        &self.seq,
                        "breakpoint",
                        Some(serde_json::json!({
                            "reason": "changed",
                            "breakpoint": bp,
                        })),
                    ),
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// IDs to track for a file after `setBreakpoints`. An ID whose removal BC
/// refused stays tracked, so the next request tries to remove it again.
pub(crate) fn ids_to_keep(old: &[i64], failed: &[i64], new: &[i64]) -> Vec<i64> {
    let mut kept = new.to_vec();
    for id in failed {
        if old.contains(id) && !kept.contains(id) {
            kept.push(*id);
        }
    }
    kept
}

/// Pull a usable breakpoint id out of BC's `AddBreakpoint` response.
///
/// Current BC returns `BreakpointId`; older variants used `Id`/`id`. BC may
/// also answer with `Value::Null` or a payload lacking any usable ID
/// (see `bc_debug::add_breakpoint`). An id of `0` is not a valid handle — we
/// could neither later remove it nor truthfully report `verified: true` — so a
/// missing or zero id maps to `None`.
fn extract_breakpoint_id(result: &serde_json::Value) -> Option<i64> {
    // BreakpointDefinition.BreakpointId (BreakpointDefinition.cs:9-11) is the
    // only id field of the AddBreakpoint reply.
    result
        .get("BreakpointId")
        .and_then(|v| v.as_i64())
        .filter(|&id| id != 0)
}

/// Parse a `setBreakpoints` request's raw `breakpoints` array into
/// `(line, condition)` pairs — the minimal data needed to (re)apply them
/// against a BC session, whether immediately or after queuing.
fn parse_bp_requests(bp_requests: &[serde_json::Value]) -> Vec<BpRequest> {
    bp_requests
        .iter()
        .map(|bp| {
            let line = bp.get("line").and_then(|v| v.as_i64()).unwrap_or(1);
            let condition = bp
                .get("condition")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            (line, condition)
        })
        .collect()
}

/// The DAP `Breakpoint` result for a line the workspace index could not
/// resolve to an AL object.
fn unresolved_object_breakpoint(source_path: &str, line: i64) -> serde_json::Value {
    serde_json::json!({
        "verified": false, "line": line,
        "message": format!("Could not resolve AL object from workspace index for: {source_path}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use tokio::sync::{watch, Mutex};

    use crate::dap::framing::read_dap_body;

    use super::super::test_support::*;
    use super::super::{bc_object_type, VariableHandleStore};

    #[test]
    fn ids_to_keep_keeps_failed_removals() {
        assert_eq!(ids_to_keep(&[1, 2], &[2], &[7]), vec![7, 2]);
        assert_eq!(ids_to_keep(&[1], &[], &[5]), vec![5]);
        assert_eq!(
            ids_to_keep(&[1], &[9], &[5]),
            vec![5],
            "not in old: dropped"
        );
    }

    #[test]
    fn extract_breakpoint_id_reads_breakpoint_definition() {
        // fixture source: test_fixtures::breakpoint_definition (BreakpointDefinition.cs:9)
        assert_eq!(
            extract_breakpoint_id(&crate::dap::bc_debug::test_fixtures::breakpoint_definition(
                99
            )),
            Some(99)
        );
    }

    #[test]
    fn extract_breakpoint_id_rejects_null_missing_and_zero() {
        // A null response, a payload without an id, and an explicit zero are
        // all unusable handles — recording them would orphan breakpoints on BC
        // and let us falsely report verified: true.
        assert_eq!(extract_breakpoint_id(&serde_json::Value::Null), None);
        assert_eq!(
            extract_breakpoint_id(&serde_json::json!({ "Other": 1 })),
            None
        );
        assert_eq!(
            extract_breakpoint_id(&crate::dap::bc_debug::test_fixtures::breakpoint_definition(
                0
            )),
            None
        );
        assert_eq!(
            extract_breakpoint_id(&serde_json::json!({ "id": 7, "Id": 7, "breakpointId": 7 })),
            None,
            "only BreakpointId is a field of BreakpointDefinition"
        );
    }

    #[tokio::test]
    async fn set_breakpoints_without_session_reports_unverified() {
        // Breakpoints set before launch/attach (DAP configuration phase)
        // must not be answered as permanently failed — they're queued and
        // will be verified once a session starts (see
        // `set_breakpoints_without_session_are_queued_for_later_verification`).
        let (_, frames) = run_request(
            "setBreakpoints",
            serde_json::json!({
                "source": {"path": "/proj/src/Foo.al"},
                "breakpoints": [{"line": 10}, {"line": 20}],
            }),
        )
        .await;
        let bps = frames[0]["body"]["breakpoints"]
            .as_array()
            .expect("breakpoints array");
        assert_eq!(bps.len(), 2);
        for bp in bps {
            assert_eq!(bp["verified"], false);
            assert!(
                bp["id"].as_u64().is_some(),
                "an adapter id for the row: {bp:?}"
            );
            assert_eq!(
                bp["message"],
                "Debug session not started yet; breakpoint will be verified once the session starts"
            );
        }
    }

    #[tokio::test]
    async fn set_breakpoints_without_session_are_queued_and_reverified_on_launch() {
        // Regression for the pre-session setBreakpoints finding: breakpoints
        // set during DAP configuration (before launch/attach) must be
        // queued, not lost, and re-applied/re-verified once a session
        // starts.
        let (cancel_tx, cancel_rx) = watch::channel(0u64);
        let (dap_event_tx, _dap_event_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        std::mem::forget(_dap_event_rx);
        let state: TestState = NativeDapState {
            seq: Arc::new(AtomicU64::new(1)),
            session: Arc::new(Mutex::new(None)),
            debug_config: Arc::new(Mutex::new(None)),
            breakpoints: Arc::new(Mutex::new(HashMap::new())),
            pending_breakpoints: Arc::new(Mutex::new(HashMap::new())),
            known_breakpoints: Arc::default(),
            configured: Arc::new(Mutex::new(false)),
            client_base: Arc::default(),
            variable_handles: Arc::new(Mutex::new(VariableHandleStore::default())),
            cancel_tx,
            cancel_rx,
            dap_event_tx,
            project_root: "/proj".to_string(),
            authorize_target: allow_every_target(),
            acquire_token: Arc::new(no_token),
            resolve_object: resolve_foo_al,
            resolve_path: |_: i32, _: i32| -> Option<crate::dap::native_dap::ResolvedSource> {
                None
            },
            package_source: std::sync::Arc::new(|_, _| None),
            compile: no_compile,
            find_app: |_| Ok(None),
            replay: Default::default(),
            capture: Default::default(),
        };

        // 1. setBreakpoints arrives before any session exists.
        let (_, frames) = run_request_on(
            &state,
            "setBreakpoints",
            serde_json::json!({
                "source": {"path": "/proj/src/Foo.al"},
                "breakpoints": [{"line": 10}, {"line": 20, "condition": "X > 1"}],
            }),
        )
        .await;
        let bps = frames[0]["body"]["breakpoints"].as_array().unwrap();
        assert_eq!(bps.len(), 2);
        assert!(bps.iter().all(|bp| bp["verified"] == false));
        let queued_ids: Vec<u64> = bps
            .iter()
            .map(|bp| bp["id"].as_u64().expect("queued row id"))
            .collect();
        assert_eq!(
            state
                .pending_breakpoints
                .lock()
                .await
                .get("/proj/src/Foo.al")
                .map(|queued| queued.to_vec()),
            Some(vec![(10, String::new()), (20, "X > 1".to_string())]),
            "queued exactly the requested (line, condition) pairs"
        );

        // 2. A session "starts" — drive `apply_pending_breakpoints` directly,
        // exactly as `handle_launch_attach` does right after connect/attach
        // succeed, against a fake BC hub.
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        fake.reply_ok(
            "AddBreakpoint",
            crate::dap::bc_debug::test_fixtures::breakpoint_definition(501),
        );
        fake.reply_ok(
            "AddBreakpoint",
            // An id BC returned on the CDX Sandbox: negative.
            crate::dap::bc_debug::test_fixtures::breakpoint_definition(-1489521033646964736),
        );

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        state
            .apply_pending_breakpoints(&session, &mut client)
            .await
            .expect("apply_pending_breakpoints must not error");
        use tokio::io::AsyncWriteExt;
        client.shutdown().await.unwrap();
        drop(client);
        let mut reader = tokio::io::BufReader::new(server);
        let mut events: Vec<serde_json::Value> = Vec::new();
        while let Ok(body) = read_dap_body(&mut reader).await {
            events.push(serde_json::from_slice(&body).expect("valid JSON frame"));
        }

        assert_eq!(
            events.len(),
            2,
            "one breakpoint event per queued breakpoint: {events:?}"
        );
        for event in &events {
            assert_eq!(event["event"], "breakpoint");
            assert_eq!(event["body"]["reason"], "changed");
            assert_eq!(event["body"]["breakpoint"]["verified"], true);
            assert_eq!(
                event["body"]["breakpoint"]["source"]["path"],
                "/proj/src/Foo.al"
            );
        }
        let lines: Vec<i64> = events
            .iter()
            .map(|e| e["body"]["breakpoint"]["line"].as_i64().unwrap())
            .collect();
        assert_eq!(lines, vec![10, 20], "verification events preserve order");
        let ids: Vec<u64> = events
            .iter()
            .map(|e| e["body"]["breakpoint"]["id"].as_u64().expect("unsigned id"))
            .collect();
        assert!(ids[0] > 0 && ids[1] > ids[0], "small adapter ids: {ids:?}");
        assert_eq!(
            ids, queued_ids,
            "each event updates the row the queued response created"
        );

        // The pending queue is drained and the newly-added BC ids are now
        // tracked under `breakpoints` for future replace/remove.
        assert!(state.pending_breakpoints.lock().await.is_empty());
        assert_eq!(
            state
                .breakpoints
                .lock()
                .await
                .get("/proj/src/Foo.al")
                .cloned(),
            Some(vec![501, -1489521033646964736])
        );
    }

    /// `/proj/src/Posting.al` declares a table on lines 1 to 3 and a
    /// codeunit from line 5. BC counts the codeunit's lines from its own
    /// compilation unit, 4 lines up (`object_line_shift`).
    fn resolve_posting_al(path: &str, line: i64) -> Option<ResolvedObject> {
        if path != "/proj/src/Posting.al" {
            return None;
        }
        Some(if line < 5 {
            ResolvedObject {
                object_type: bc_object_type::TABLE,
                object_id: 50200,
                line_shift: 0,
            }
        } else {
            ResolvedObject {
                object_type: bc_object_type::CODEUNIT,
                object_id: 50100,
                line_shift: -4,
            }
        })
    }

    /// Every breakpoint of a file was set on the object the file's path
    /// resolved to, so a breakpoint in a codeunit declared after a table went
    /// to the table.
    #[tokio::test]
    async fn set_breakpoints_sets_each_line_on_the_object_around_it() {
        let mut state = test_state();
        state.resolve_object = resolve_posting_al;
        let (session, fake) = crate::dap::bc_debug::fake::FakeBc::start("conn-1");
        fake.reply_ok(
            "AddBreakpoint",
            crate::dap::bc_debug::test_fixtures::breakpoint_definition(601),
        );
        fake.reply_ok(
            "AddBreakpoint",
            crate::dap::bc_debug::test_fixtures::breakpoint_definition(602),
        );
        *state.session.lock().await = Some(Arc::new(session));

        let (_, frames) = run_request_on(
            &state,
            "setBreakpoints",
            serde_json::json!({
                "source": {"path": "/proj/src/Posting.al"},
                "breakpoints": [{"line": 2}, {"line": 8}],
            }),
        )
        .await;
        let bps = frames[0]["body"]["breakpoints"].as_array().unwrap();
        assert!(bps.iter().all(|bp| bp["verified"] == true), "{bps:?}");

        let objects: Vec<(i64, i64, i64)> = fake
            .sent_frames()
            .iter()
            .filter(|frame| frame["target"] == "AddBreakpoint")
            .map(|frame| {
                (
                    frame["arguments"][0]["ObjectType"].as_i64().unwrap(),
                    frame["arguments"][0]["ObjectNumber"].as_i64().unwrap(),
                    frame["arguments"][1]["Line"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            objects,
            [
                (i64::from(bc_object_type::TABLE), 50200, 1),
                (i64::from(bc_object_type::CODEUNIT), 50100, 3),
            ]
        );
        assert_eq!(
            state
                .breakpoints
                .lock()
                .await
                .get("/proj/src/Posting.al")
                .cloned(),
            Some(vec![601, 602])
        );
    }

    #[tokio::test]
    async fn set_breakpoints_without_session_unresolvable_object_is_still_queued() {
        // A source path the workspace index can't resolve yet (e.g. still
        // indexing) must still queue rather than drop the request — it may
        // resolve by the time the session starts.
        let state = test_state(); // resolve_object always returns None
        let (_, frames) = run_request_on(
            &state,
            "setBreakpoints",
            serde_json::json!({
                "source": {"path": "/proj/src/Unresolvable.al"},
                "breakpoints": [{"line": 5}],
            }),
        )
        .await;
        assert_eq!(frames[0]["body"]["breakpoints"][0]["verified"], false);
        assert_eq!(
            state
                .pending_breakpoints
                .lock()
                .await
                .get("/proj/src/Unresolvable.al")
                .map(|queued| queued.to_vec()),
            Some(vec![(5, String::new())])
        );
    }
}
