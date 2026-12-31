//! SemanticBridge lifecycle orchestration over the `Workspace` hub.
//!
//! Owns the bridge initialization, lazy startup, crash detection + restart
//! (max 3 attempts), and shutdown. The bridge is stored in `Workspace.semantic`.
//! The bridge/cache *types* live in the `al-semantic` crate; this lifecycle
//! glue lives in the al-workspace hub crate because it operates on `Workspace`.
//!
//! All callers (LSP handlers, daemon dispatchers, DAP) go through these
//! functions to get a single shared bridge instance.

use std::sync::atomic::Ordering;

use al_semantic::{BuiltinType, SemanticBridge, SemanticCache};
use tokio::sync::RwLockReadGuard;

use crate::{Workspace, WorkspaceStateError};

/// Acquire a write guard for state that the caller is about to replace from a
/// complete external payload. A poisoned value is reset before it can be read.
fn write_replaceable_state<'a, T: Default>(
    lock: &'a std::sync::RwLock<T>,
    component: &'static str,
) -> (std::sync::RwLockWriteGuard<'a, T>, bool) {
    match lock.write() {
        Ok(guard) => (guard, false),
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = T::default();
            lock.clear_poison();
            tracing::warn!(
                component,
                "discarded poisoned semantic state before full replacement"
            );
            (guard, true)
        }
    }
}

/// Store builtins in the workspace and build the semantic cache.
///
/// This should be called whenever builtins are loaded (from disk cache or bridge).
/// Both write locks are held simultaneously to make the update atomic — no reader
/// can observe one written without the other. A double-check on `builtins_guard`
/// prevents a second concurrent caller from overwriting a just-written value.
pub fn set_builtins(workspace: &Workspace, builtins: Vec<BuiltinType>, version: &str) {
    let (mut builtins_guard, builtins_repaired) =
        write_replaceable_state(&workspace.builtins, "builtins");
    let (mut cache_guard, cache_repaired) =
        write_replaceable_state(&workspace.semantic_cache, "semantic_cache");
    if !builtins_repaired
        && !cache_repaired
        && !builtins_guard.is_empty()
        && !cache_guard.is_stale(version)
    {
        return; // Another concurrent caller already populated with matching version — skip.
    }
    if !builtins_guard.is_empty() {
        tracing::info!(
            old_version = %cache_guard.version(),
            new_version = %version,
            "Toolchain version changed — replacing stale builtins"
        );
    }
    let cache = SemanticCache::build(&builtins, version.to_string());
    *builtins_guard = std::sync::Arc::new(builtins);
    *cache_guard = cache;
}

/// Ensure the workspace's error-code catalog is populated from the semantic
/// bridge (lazily initializing the bridge if a toolchain is present).
///
/// Idempotent and cheap on the hot path: returns immediately if the catalog is
/// already loaded. Used by both the LSP server and the daemon dispatchers
/// (`errorCodes` RPC) so the CLI surface reflects the bridge when ALTool is
/// available instead of always reporting an empty list. Errors are logged, not
/// surfaced — there is no LSP client on the daemon path.
pub async fn ensure_error_codes_loaded(workspace: &Workspace) {
    if !workspace.error_codes.is_empty() {
        return;
    }
    if let Some(guard) = get_or_init_bridge(workspace).await {
        if let Some(bridge) = guard.as_ref() {
            match bridge.error_codes().await {
                Ok(codes) => {
                    // Held while the catalog is stored, so a toolchain change
                    // clears it afterwards.
                    let selected = workspace.toolchain.read().await;
                    if !serves(bridge, selected.as_ref()) {
                        return;
                    }
                    tracing::info!(count = codes.len(), "Loaded error codes via bridge");
                    for ec in codes {
                        workspace.error_codes.insert(ec.code.clone(), ec);
                    }
                }
                Err(error) => tracing::warn!(%error, "Failed to load error codes via bridge"),
            }
        }
    }
}

/// Ensure the workspace's built-in type catalog is populated from the semantic
/// bridge (lazily initializing the bridge if a toolchain is present).
///
/// Idempotent; see [`ensure_error_codes_loaded`]. Backs the `builtinTypes` RPC.
pub async fn ensure_builtins_loaded(workspace: &Workspace) -> Result<(), WorkspaceStateError> {
    let poisoned = match workspace.builtins.read() {
        Ok(builtins) if !builtins.is_empty() => return Ok(()),
        Ok(_) => None,
        Err(_) => Some(WorkspaceStateError::poisoned("builtins")),
    };
    match fetch_builtins(workspace).await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, "Failed to load built-in types via bridge"),
    }
    if let Some(error) = poisoned {
        return Err(error);
    }
    Ok(())
}

/// Read the built-in types from the bridge into the workspace. False when no
/// bridge is available. The bridge read guard ends with this call, so a caller
/// can notify the user about an error without holding up a restart.
pub async fn fetch_builtins(workspace: &Workspace) -> Result<bool, al_semantic::SemanticError> {
    let Some(guard) = get_or_init_bridge(workspace).await else {
        return Ok(false);
    };
    let Some(bridge) = guard.as_ref() else {
        return Ok(false);
    };
    fetch_from_bridge(workspace, bridge).await
}

/// Start at most one bridge for a diagnostics pass. On a cold start, prime
/// built-ins before the compiler occupies the bridge so hover and completion
/// can use the catalogue while it works. Do not reacquire a read lock while
/// holding one: a queued restart would wait for us to release the first one.
pub async fn analysis_bridge(
    workspace: &Workspace,
) -> Option<RwLockReadGuard<'_, Option<SemanticBridge>>> {
    let guard = get_or_init_bridge(workspace).await?;
    let bridge = guard.as_ref()?;
    let loaded = workspace
        .builtins
        .read()
        .is_ok_and(|types| !types.is_empty());
    if !loaded {
        if let Err(error) = fetch_from_bridge(workspace, bridge).await {
            tracing::warn!(%error, "Failed to load built-in types before analysis");
        }
    }
    Some(guard)
}

async fn fetch_from_bridge(
    workspace: &Workspace,
    bridge: &SemanticBridge,
) -> Result<bool, al_semantic::SemanticError> {
    let types = match bridge.builtin_types().await {
        // The editor can answer from the native workspace while diagnostics
        // have the bridge. Leave the catalogue empty so the next request retries.
        Err(error) if error.is_temporarily_unavailable() => return Ok(false),
        result => result?,
    };
    // Held while the catalog is stored, so a toolchain change clears it
    // afterwards.
    let selected = workspace.toolchain.read().await;
    if serves(bridge, selected.as_ref()) {
        tracing::info!(count = types.len(), "Loaded built-in types via bridge");
        set_builtins(workspace, types, bridge.version());
    }
    Ok(true)
}

pub const MAX_RESTARTS: u32 = 3;

/// Select the AL toolchain of the workspace. When it differs from the one in
/// use, the catalogs read from the old one are dropped and a bridge that could
/// not start may be tried again. The bridge itself is replaced by the next
/// [`get_or_init_bridge`], so this does not wait for a running analysis.
pub async fn set_toolchain(workspace: &Workspace, toolchain: al_project::toolchain::AlToolchain) {
    let mut current = workspace.toolchain.write().await;
    // The first installed compiler also replaces an offline editor catalog.
    let changed = current.as_ref().is_none_or(|old| {
        old.code_analysis != toolchain.code_analysis || old.version != toolchain.version
    });
    if changed {
        tracing::info!(version = %toolchain.version, "AL toolchain changed");
        workspace.error_codes.clear();
        {
            let mut builtins = write_replaceable_state(&workspace.builtins, "builtins").0;
            let mut cache = write_replaceable_state(&workspace.semantic_cache, "semantic_cache").0;
            *builtins = std::sync::Arc::default();
            *cache = SemanticCache::default();
        }
        workspace.bridge_restart_count.store(0, Ordering::Relaxed);
        workspace
            .semantic_init_failure_reported
            .store(false, Ordering::Relaxed);
    }
    *current = Some(toolchain);
}

/// Whether `bridge` analyzes with the `selected` toolchain. With none selected
/// the bridge in use stays.
fn serves(bridge: &SemanticBridge, selected: Option<&al_project::toolchain::AlToolchain>) -> bool {
    selected.is_none_or(|tc| bridge.serves(&tc.code_analysis, &tc.version))
}

/// The installed bridge when it analyzes with the selected toolchain.
async fn current_bridge(
    workspace: &Workspace,
) -> Option<RwLockReadGuard<'_, Option<SemanticBridge>>> {
    let guard = workspace.semantic.read().await;
    let current = match guard.as_ref() {
        Some(bridge) => serves(bridge, workspace.toolchain.read().await.as_ref()),
        None => false,
    };
    current.then_some(guard)
}

/// Whether a new bridge value can cure `error`. The runtime is loaded once per
/// process, so a new value calls the same runtime: a call that passed its
/// limit keeps running in it, and a restart after a timeout would only count
/// as a success and hide a runtime that never answers. A poisoned host lock or
/// a host that failed to start belongs to one value and a new one replaces it.
/// A runtime that can not serve a bridge any more needs a new process.
pub fn restart_can_help(error: &al_semantic::SemanticError) -> bool {
    matches!(
        error,
        al_semantic::SemanticError::Poisoned | al_semantic::SemanticError::HostInit(_)
    )
}

/// Shared CLR init logic: spawn_blocking SemanticBridge::new, re-acquire the write
/// lock, triple-check, and insert. Returns the bridge on success.
///
/// Callers must drop any write lock they hold before calling this, and must
/// have already performed a double-check (lock → is_some → drop) to avoid
/// redundant inits.
async fn init_bridge_inner(
    workspace: &Workspace,
    toolchain: al_project::toolchain::AlToolchain,
) -> Result<(), al_project::errors::AlError> {
    use al_project::errors::AlError;

    let ca_path = toolchain.code_analysis.clone();
    let version = toolchain.version.clone();

    #[cfg(test)]
    let bridge_result = match workspace.bridge_factory.get() {
        Some(factory) => Ok(factory().map(|bridge| bridge.with_code_analysis(&ca_path))),
        None => tokio::task::spawn_blocking(move || SemanticBridge::new(&ca_path, &version)).await,
    };
    #[cfg(not(test))]
    let bridge_result =
        tokio::task::spawn_blocking(move || SemanticBridge::new(&ca_path, &version)).await;

    let mut write_guard = workspace.semantic.write().await;

    // Triple-check: another task may have init'd while we were in spawn_blocking.
    if write_guard.is_some() {
        return Ok(());
    }

    match bridge_result {
        Ok(Ok(bridge)) => {
            *write_guard = Some(bridge);
            Ok(())
        }
        Ok(Err(e)) => Err(e.into()),
        Err(e) => {
            tracing::warn!(error = %e, "Semantic bridge init task panicked");
            Err(AlError::BridgePanicked)
        }
    }
}

/// Get the semantic bridge, initializing it lazily if needed.
///
/// Callers hold the returned read guard across their bridge call, which keeps
/// the bridge alive for it. Drop the guard before calling this function again,
/// or `restart_bridge*`, from the same task: tokio's `RwLock` is fair, so a
/// second read queues behind a waiting restart or shutdown writer, and that
/// writer waits for the first read to end.
///
/// Returns None if:
/// - No toolchain is available
/// - Bridge init fails
/// - Max restarts exceeded
pub async fn get_or_init_bridge(
    workspace: &Workspace,
) -> Option<RwLockReadGuard<'_, Option<SemanticBridge>>> {
    if !workspace.config.read().await.enable_code_analysis {
        tracing::trace!("Semantic bridge disabled by al.enableCodeAnalysis");
        return None;
    }

    if let Some(guard) = current_bridge(workspace).await {
        return Some(guard);
    }

    // Held across the CLR init below, so concurrent callers start one bridge.
    let _lifecycle_guard = workspace.semantic_lifecycle_lock.lock().await;

    // Another caller may have initialized while this task waited for the
    // lifecycle lock.
    if let Some(guard) = current_bridge(workspace).await {
        return Some(guard);
    }

    if workspace.bridge_restart_count.load(Ordering::Relaxed) >= MAX_RESTARTS {
        tracing::warn!(
            "Bridge restart limit ({}) reached, not re-initializing",
            MAX_RESTARTS
        );
        return None;
    }

    let toolchain = workspace.toolchain.read().await.clone()?;
    // A bridge for another toolchain goes first. Installing one takes the
    // lifecycle lock held here, so no other task can have installed this one.
    drop(workspace.semantic.write().await.take());

    match init_bridge_inner(workspace, toolchain).await {
        Ok(()) => {
            tracing::info!("Semantic bridge initialized");
            workspace.bridge_restart_count.store(0, Ordering::Relaxed);
            workspace
                .semantic_init_failure_reported
                .store(false, Ordering::Relaxed);
            Some(workspace.semantic.read().await)
        }
        Err(e) => {
            let attempts = workspace
                .bridge_restart_count
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            tracing::warn!(error = %e, "Failed to initialize semantic bridge");
            if !workspace
                .semantic_init_failure_reported
                .swap(true, Ordering::Relaxed)
            {
                if let Some(sink) = workspace.notify_sink.get() {
                    sink(&format!(
                        "AL semantic bridge failed to initialize (attempt {attempts}/{MAX_RESTARTS}): {e}"
                    ));
                }
            } else if attempts == MAX_RESTARTS {
                if let Some(sink) = workspace.notify_sink.get() {
                    sink(&format!(
                        "AL semantic bridge failed to initialize {MAX_RESTARTS} times: {e}. \
                         Semantic analysis is off until you restart the language server or \
                         select another AL toolchain."
                    ));
                }
            }
            None
        }
    }
}

/// Restart the bridge after a crash or error.
///
/// Increments the restart counter and re-initializes. Returns Err if
/// the restart limit has been reached or no toolchain is available.
/// The counter is only incremented after all early-return checks pass,
/// so `NoToolchain` errors and concurrent-restore early returns do not
/// consume restart slots.
pub async fn restart_bridge(workspace: &Workspace) -> Result<(), al_project::errors::AlError> {
    restart_bridge_inner(workspace, None).await
}

/// Restart only if the failed caller still refers to the active generation.
/// A late timeout/error from an old blocking call must not tear down a newer,
/// healthy bridge installed by another task.
pub async fn restart_bridge_if_current(
    workspace: &Workspace,
    failed_generation: u64,
) -> Result<(), al_project::errors::AlError> {
    restart_bridge_inner(workspace, Some(failed_generation)).await
}

async fn restart_bridge_inner(
    workspace: &Workspace,
    expected_generation: Option<u64>,
) -> Result<(), al_project::errors::AlError> {
    use al_project::errors::AlError;

    let _lifecycle_guard = workspace.semantic_lifecycle_lock.lock().await;

    if let Some(expected) = expected_generation {
        let current = workspace.semantic.read().await;
        if current.as_ref().map(SemanticBridge::generation) != Some(expected) {
            tracing::debug!(
                expected,
                "Ignoring failure from a stale semantic bridge generation"
            );
            return Ok(());
        }
    }

    // The timeout stamp and the call gate are shared by every bridge value of
    // the process, so the new value sees a call the old one left running.
    {
        let old = workspace.semantic.write().await.take();
        // Restarts count toward the limit until a value answers a call, so a
        // host that fails on every call trips the limit.
        if old.as_ref().is_some_and(SemanticBridge::answered) {
            workspace.bridge_restart_count.store(0, Ordering::Relaxed);
        }
        // Releases the old analysis state. The runtime keeps running, and a
        // call the old value left in it does not hold the release up.
        drop(old);
    }

    // Between take() above and re-acquiring the write lock below, another
    // task could start its own init via get_or_init_bridge. This race is safe:
    // the triple-check inside init_bridge_inner prevents overwriting a bridge that
    // was just restored. Worst case is a redundant CLR init (resource waste, not
    // a correctness bug).

    let toolchain = workspace
        .toolchain
        .read()
        .await
        .clone()
        .ok_or(AlError::NoToolchain)?;

    let write_guard = workspace.semantic.write().await;

    // Double-check: another task may have re-initialized between our take() and this lock.
    // Return Ok without burning a restart slot — the bridge is already healthy.
    if write_guard.is_some() {
        return Ok(());
    }

    // All early-return checks passed — now consume a restart slot.
    let count = workspace
        .bridge_restart_count
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    if count > MAX_RESTARTS {
        return Err(AlError::BridgeRestartLimitExceeded {
            attempts: count,
            max: MAX_RESTARTS,
        });
    }

    tracing::info!(attempt = count, "Restarting semantic bridge");

    // Release write lock before the shared init helper takes over
    drop(write_guard);

    match init_bridge_inner(workspace, toolchain).await {
        Ok(()) => {
            tracing::info!(attempt = count, "Semantic bridge restarted");
            // The count is reset when this value answers a call (above, at
            // the next restart), not here: a value that starts and then fails
            // every call would otherwise restart for ever.
            workspace
                .semantic_init_failure_reported
                .store(false, Ordering::Relaxed);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Shut down the bridge, releasing its analysis state. The .NET runtime
/// stays loaded until the process ends.
pub async fn shutdown_bridge(workspace: &Workspace) {
    let _lifecycle_guard = workspace.semantic_lifecycle_lock.lock().await;
    drop(workspace.semantic.write().await.take());
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_semantic::{BuiltinMethod, MethodParameter};
    use std::path::PathBuf;

    fn sample_builtins() -> Vec<BuiltinType> {
        vec![
            BuiltinType {
                name: "Text".to_string(),
                methods: vec![
                    BuiltinMethod {
                        is_static: false,
                        on_prem_only: false,
                        deprecated_since: None,
                        name: "StrLen".to_string(),
                        parameters: vec![],
                        return_type: Some("Integer".to_string()),
                        documentation: "Returns length".to_string(),
                    },
                    BuiltinMethod {
                        is_static: false,
                        on_prem_only: false,
                        deprecated_since: None,
                        name: "CopyStr".to_string(),
                        parameters: vec![
                            MethodParameter {
                                name: "Position".to_string(),
                                type_name: "Integer".to_string(),
                                is_var: false,
                                ..Default::default()
                            },
                            MethodParameter {
                                name: "Length".to_string(),
                                type_name: "Integer".to_string(),
                                is_var: false,
                                ..Default::default()
                            },
                        ],
                        return_type: Some("Text".to_string()),
                        documentation: "Copies substring".to_string(),
                    },
                ],
                enum_values: vec![],
            },
            BuiltinType {
                name: "Record".to_string(),
                methods: vec![BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "FindFirst".to_string(),
                    parameters: vec![],
                    return_type: Some("Boolean".to_string()),
                    documentation: "Finds first record".to_string(),
                }],
                enum_values: vec![],
            },
            BuiltinType {
                name: "Integer".to_string(),
                methods: vec![],
                enum_values: vec![],
            },
        ]
    }

    #[test]
    fn cache_build_indexes_by_name() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        assert_eq!(cache.len(), 3);
        assert!(!cache.is_empty());
        assert_eq!(cache.version(), "1.0.0");
    }

    #[test]
    fn cache_get_type_case_insensitive() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        assert!(cache.get_type("text").is_some());
        assert!(cache.get_type("Text").is_some());
        assert!(cache.get_type("TEXT").is_some());
        assert!(cache.get_type("record").is_some());
        assert!(cache.get_type("nonexistent").is_none());
    }

    #[test]
    fn cache_get_type_returns_correct_data() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let text = cache.get_type("Text").unwrap();
        assert_eq!(text.name, "Text");
        assert_eq!(text.methods.len(), 2);
        assert_eq!(text.methods[0].name, "StrLen");
    }

    #[test]
    fn cache_get_method_case_insensitive() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        assert!(cache.get_method("Text", "strlen").is_some());
        assert!(cache.get_method("text", "StrLen").is_some());
        assert!(cache.get_method("TEXT", "STRLEN").is_some());
        assert!(cache.get_method("Text", "nonexistent").is_none());
        assert!(cache.get_method("nonexistent", "StrLen").is_none());
    }

    #[test]
    fn cache_get_method_returns_correct_data() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let method = cache.get_method("Text", "CopyStr").unwrap();
        assert_eq!(method.name, "CopyStr");
        assert_eq!(method.parameters.len(), 2);
        assert_eq!(method.return_type.as_deref(), Some("Text"));
    }

    #[test]
    fn cache_stats_track_hits_and_misses() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());

        assert_eq!(cache.stats(), (0, 0));

        cache.get_type("Text");
        assert_eq!(cache.stats(), (1, 0));

        cache.get_type("nonexistent");
        assert_eq!(cache.stats(), (1, 1));

        cache.get_method("Text", "StrLen");
        assert_eq!(cache.stats(), (2, 1));

        cache.get_method("Text", "nonexistent");
        assert_eq!(cache.stats(), (2, 2));

        cache.get_method("nonexistent", "StrLen");
        assert_eq!(cache.stats(), (2, 3));
    }

    #[test]
    fn cache_is_stale_detects_version_mismatch() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        assert!(!cache.is_stale("1.0.0"));
        assert!(cache.is_stale("2.0.0"));
    }

    #[test]
    fn empty_cache_is_stale() {
        let cache = SemanticCache::new();
        assert!(cache.is_empty());
        assert!(cache.is_stale("1.0.0"));
    }

    #[test]
    fn cache_type_without_methods() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let integer = cache.get_type("Integer").unwrap();
        assert_eq!(integer.name, "Integer");
        assert!(integer.methods.is_empty());

        assert!(cache.get_method("Integer", "anything").is_none());
    }

    #[tokio::test]
    async fn get_or_init_no_toolchain_returns_none() {
        let ws = Workspace::new();
        let result = get_or_init_bridge(&ws).await;
        assert!(result.is_none(), "No toolchain → bridge should be None");
    }

    #[tokio::test]
    async fn get_or_init_respects_enable_code_analysis() {
        use al_project::toolchain::{AlToolchain, AnalyzerPaths};

        let ws = Workspace::new();
        ws.config.write().await.enable_code_analysis = false;
        *ws.toolchain.write().await = Some(AlToolchain {
            alc: "/definitely/missing/alc.dll".into(),
            aldoc: None,
            code_analysis: "/definitely/missing/CodeAnalysis.dll".into(),
            analyzers: AnalyzerPaths {
                code_cop: PathBuf::new(),
                app_source_cop: PathBuf::new(),
                ui_cop: PathBuf::new(),
                per_tenant_cop: PathBuf::new(),
                common: PathBuf::new(),
                custom: Vec::new(),
            },
            dotnet_root: PathBuf::new(),
            version: "disabled-test".to_string(),
        });

        assert!(get_or_init_bridge(&ws).await.is_none());
        assert_eq!(
            ws.bridge_restart_count.load(Ordering::Relaxed),
            0,
            "a disabled bridge must not consume initialization attempts"
        );
    }

    #[tokio::test]
    async fn shutdown_clears_bridge() {
        let ws = Workspace::new();
        assert!(ws.semantic.read().await.is_none());
        shutdown_bridge(&ws).await;
        assert!(ws.semantic.read().await.is_none());
    }

    /// Locks in the invariant that `shutdown_bridge` actually replaces the
    /// stored `Some(_)` with `None` (regardless of whether the inner value's
    /// Drop chain has observable side effects in this build configuration).
    #[tokio::test]
    async fn shutdown_replaces_some_with_none() {
        let ws = Workspace::new();
        assert!(ws.semantic.read().await.is_none());
        shutdown_bridge(&ws).await;
        assert!(ws.semantic.read().await.is_none());
        shutdown_bridge(&ws).await;
        assert!(ws.semantic.read().await.is_none());
    }

    #[tokio::test]
    async fn restart_limit_enforced() {
        use al_project::errors::AlError;
        use al_project::toolchain::AlToolchain;

        let ws = Workspace::new();

        // A toolchain must be present so the function reaches the counter check —
        // NoToolchain is returned before the counter is ever incremented.
        let dummy_toolchain = AlToolchain {
            alc: "/dev/null".into(),
            aldoc: None,
            code_analysis: "/dev/null".into(),
            analyzers: al_project::toolchain::AnalyzerPaths {
                code_cop: "/dev/null".into(),
                app_source_cop: "/dev/null".into(),
                ui_cop: "/dev/null".into(),
                per_tenant_cop: "/dev/null".into(),
                common: "/dev/null".into(),
                custom: vec![],
            },
            dotnet_root: "/dev/null".into(),
            version: "99.0.0".to_string(),
        };
        *ws.toolchain.write().await = Some(dummy_toolchain);

        ws.bridge_restart_count
            .store(MAX_RESTARTS, Ordering::Relaxed);

        let result = restart_bridge(&ws).await;
        assert!(result.is_err());
        assert!(
            matches!(
                result.unwrap_err(),
                AlError::BridgeRestartLimitExceeded { .. }
            ),
            "Should be BridgeRestartLimitExceeded"
        );
    }

    #[tokio::test]
    async fn restart_count_no_increment_without_toolchain() {
        let ws = Workspace::new();

        assert_eq!(ws.bridge_restart_count.load(Ordering::Relaxed), 0);
        let _ = restart_bridge(&ws).await;
        assert_eq!(
            ws.bridge_restart_count.load(Ordering::Relaxed),
            0,
            "NoToolchain early return must not consume a restart slot"
        );
    }

    #[tokio::test]
    async fn get_or_init_blocked_after_restart_limit() {
        let ws = Workspace::new();

        ws.bridge_restart_count
            .store(MAX_RESTARTS + 1, Ordering::Relaxed);

        let result = get_or_init_bridge(&ws).await;
        assert!(result.is_none());
    }

    #[test]
    fn find_methods_by_name_returns_all_overloads_across_types() {
        let builtins = vec![
            BuiltinType {
                name: "Alpha".to_string(),
                methods: vec![BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "Compute".to_string(),
                    parameters: vec![],
                    return_type: Some("Integer".to_string()),
                    documentation: String::new(),
                }],
                enum_values: vec![],
            },
            BuiltinType {
                name: "Beta".to_string(),
                methods: vec![BuiltinMethod {
                    is_static: false,
                    on_prem_only: false,
                    deprecated_since: None,
                    name: "Compute".to_string(),
                    parameters: vec![],
                    return_type: Some("Decimal".to_string()),
                    documentation: String::new(),
                }],
                enum_values: vec![],
            },
        ];
        let cache = SemanticCache::build(&builtins, "1.0.0".to_string());

        let mut found = cache.find_methods_by_name("compute");
        assert_eq!(found.len(), 2, "both types' Compute must be returned");
        // Sort for a deterministic assertion (HashMap iteration order is unspecified).
        found.sort_by(|a, b| a.0.cmp(b.0));
        assert_eq!(found[0].0, "Alpha");
        assert_eq!(found[0].1.return_type.as_deref(), Some("Integer"));
        assert_eq!(found[1].0, "Beta");
        assert_eq!(found[1].1.return_type.as_deref(), Some("Decimal"));
    }

    #[test]
    fn find_methods_by_name_case_insensitive_and_returns_original_type_name() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let found = cache.find_methods_by_name("STRLEN");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "Text");
        assert_eq!(found[0].1.name, "StrLen");
    }

    #[test]
    fn find_methods_by_name_unknown_returns_empty_and_counts_miss() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let (h0, m0) = cache.stats();
        let found = cache.find_methods_by_name("DoesNotExist");
        assert!(found.is_empty());
        let (h1, m1) = cache.stats();
        assert_eq!(h1, h0, "unknown method must not register a hit");
        assert_eq!(m1, m0 + 1, "unknown method must register exactly one miss");
    }

    #[test]
    fn find_methods_by_name_hit_increments_hit_counter() {
        let cache = SemanticCache::build(&sample_builtins(), "1.0.0".to_string());
        let (h0, m0) = cache.stats();
        let found = cache.find_methods_by_name("FindFirst");
        assert_eq!(found.len(), 1);
        let (h1, m1) = cache.stats();
        assert_eq!(h1, h0 + 1, "found method must register exactly one hit");
        assert_eq!(m1, m0, "found method must not register a miss");
    }

    #[test]
    fn default_cache_is_empty_and_stale() {
        let cache = SemanticCache::default();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.version(), "");
        assert!(cache.is_stale("anything"));
    }

    #[test]
    fn set_builtins_populates_workspace_and_cache() {
        let ws = Workspace::new();
        assert!(ws.builtins.read().unwrap().is_empty());
        assert!(ws.semantic_cache.read().unwrap().is_empty());

        set_builtins(&ws, sample_builtins(), "1.0.0");

        let builtins = ws.builtins.read().unwrap();
        assert_eq!(builtins.len(), 3);
        let cache = ws.semantic_cache.read().unwrap();
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.version(), "1.0.0");
        assert!(cache.get_type("Text").is_some());
    }

    #[test]
    fn set_builtins_discards_poisoned_state_before_full_replacement() {
        let ws = std::sync::Arc::new(Workspace::new());
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _builtins = poison_target.builtins.write().unwrap();
            let _cache = poison_target.semantic_cache.write().unwrap();
            panic!("poison semantic state for test");
        })
        .join();

        set_builtins(&ws, sample_builtins(), "1.0.0");

        assert!(!ws.builtins.is_poisoned());
        assert!(!ws.semantic_cache.is_poisoned());
        assert_eq!(ws.builtins.read().unwrap().len(), 3);
        assert_eq!(ws.semantic_cache.read().unwrap().version(), "1.0.0");
    }

    #[tokio::test]
    async fn ensure_builtins_reports_poison_when_no_fresh_payload_is_available() {
        let ws = std::sync::Arc::new(Workspace::new());
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _builtins = poison_target.builtins.write().unwrap();
            panic!("poison builtins for test");
        })
        .join();

        let error = ensure_builtins_loaded(&ws).await.unwrap_err();
        assert_eq!(
            error,
            WorkspaceStateError::Poisoned {
                component: "builtins"
            }
        );
    }

    #[test]
    fn set_builtins_skips_when_already_populated_same_version() {
        let ws = Workspace::new();
        set_builtins(&ws, sample_builtins(), "1.0.0");

        // A second call with the SAME version and a DIFFERENT (smaller) payload
        // must be skipped — the concurrent double-check keeps the first write.
        let single = vec![BuiltinType {
            name: "OnlyOne".to_string(),
            methods: vec![],
            enum_values: vec![],
        }];
        set_builtins(&ws, single, "1.0.0");

        let cache = ws.semantic_cache.read().unwrap();
        assert_eq!(
            cache.len(),
            3,
            "matching-version re-population must be skipped"
        );
        assert!(cache.get_type("Text").is_some());
        assert!(
            cache.get_type("OnlyOne").is_none(),
            "the skipped payload must not have been applied"
        );
    }

    #[test]
    fn set_builtins_replaces_when_version_changes() {
        let ws = Workspace::new();
        set_builtins(&ws, sample_builtins(), "1.0.0");

        let v2 = vec![BuiltinType {
            name: "BrandNew".to_string(),
            methods: vec![],
            enum_values: vec![],
        }];
        set_builtins(&ws, v2, "2.0.0");

        let builtins = ws.builtins.read().unwrap();
        assert_eq!(builtins.len(), 1, "stale builtins must be replaced");
        let cache = ws.semantic_cache.read().unwrap();
        assert_eq!(cache.version(), "2.0.0");
        assert!(cache.get_type("BrandNew").is_some());
        assert!(
            cache.get_type("Text").is_none(),
            "old builtins must be gone after version change"
        );
    }

    #[test]
    fn set_builtins_into_empty_workspace_accepts_empty_payload() {
        // An empty payload on a fresh workspace: builtins stay empty, but the
        // cache version is updated to reflect the toolchain that was probed.
        let ws = Workspace::new();
        set_builtins(&ws, vec![], "1.0.0");
        let builtins = ws.builtins.read().unwrap();
        assert!(builtins.is_empty());
        let cache = ws.semantic_cache.read().unwrap();
        assert_eq!(cache.version(), "1.0.0");
        assert!(cache.is_empty());
    }

    mod restart_limit {
        use super::*;
        use al_project::errors::AlError;
        use al_semantic::{BridgeHost, SemanticError};

        /// A host that fails every call, as one whose lock was poisoned.
        struct FailingHost;

        impl BridgeHost for FailingHost {
            fn call(
                &mut self,
                _method: &str,
                _params: serde_json::Value,
            ) -> Result<serde_json::Value, SemanticError> {
                Err(SemanticError::Poisoned)
            }
        }

        /// A host that answers every call.
        struct AnsweringHost;

        impl BridgeHost for AnsweringHost {
            fn call(
                &mut self,
                _method: &str,
                _params: serde_json::Value,
            ) -> Result<serde_json::Value, SemanticError> {
                Ok(serde_json::json!({"status": "ok", "initialized": true}))
            }
        }

        fn toolchain(code_analysis: &str) -> al_project::toolchain::AlToolchain {
            al_project::toolchain::AlToolchain {
                alc: "/dev/null".into(),
                aldoc: None,
                code_analysis: code_analysis.into(),
                analyzers: al_project::toolchain::AnalyzerPaths {
                    code_cop: "/dev/null".into(),
                    app_source_cop: "/dev/null".into(),
                    ui_cop: "/dev/null".into(),
                    per_tenant_cop: "/dev/null".into(),
                    common: "/dev/null".into(),
                    custom: vec![],
                },
                dotnet_root: "/dev/null".into(),
                version: "99.0.0".to_string(),
            }
        }

        async fn generation(ws: &Workspace) -> u64 {
            let guard = get_or_init_bridge(ws).await.expect("a bridge starts");
            guard.as_ref().expect("a bridge is installed").generation()
        }

        async fn workspace_with(answers: bool) -> Workspace {
            let ws = Workspace::new();
            set_toolchain(&ws, toolchain("/dev/null")).await;
            let _ = ws.bridge_factory.set(Box::new(move || {
                let host: Box<dyn BridgeHost> = if answers {
                    Box::new(AnsweringHost)
                } else {
                    Box::new(FailingHost)
                };
                Ok(SemanticBridge::with_host(
                    host,
                    "99.0.0",
                    std::sync::Arc::default(),
                ))
            }));
            drop(
                get_or_init_bridge(&ws)
                    .await
                    .expect("the fake bridge starts"),
            );
            ws
        }

        /// One call on the installed bridge, then a restart for its
        /// generation, as the semantic passes do after a failed call.
        async fn call_then_restart(ws: &Workspace) -> Result<(), AlError> {
            let generation = {
                let guard = ws.semantic.read().await;
                let bridge = guard.as_ref().expect("a bridge is installed");
                let _ = bridge.ping().await;
                bridge.generation()
            };
            restart_bridge_if_current(ws, generation).await
        }

        /// Each restart used to reset the count once the new value started,
        /// so a host that fails every call restarted for ever.
        #[tokio::test]
        async fn restarts_with_no_answered_call_trip_the_limit() {
            let ws = workspace_with(false).await;
            for attempt in 1..=MAX_RESTARTS {
                call_then_restart(&ws)
                    .await
                    .unwrap_or_else(|e| panic!("restart {attempt}: {e}"));
            }
            let err = call_then_restart(&ws).await.unwrap_err();
            assert!(
                matches!(err, AlError::BridgeRestartLimitExceeded { .. }),
                "{err}"
            );
        }

        /// A value that answered a call resets the count, so restarts far
        /// apart do not use up the limit.
        #[tokio::test]
        async fn an_answered_call_resets_the_restart_count() {
            let ws = workspace_with(true).await;
            for attempt in 1..=MAX_RESTARTS + 2 {
                call_then_restart(&ws)
                    .await
                    .unwrap_or_else(|e| panic!("restart {attempt}: {e}"));
            }
            assert_eq!(ws.bridge_restart_count.load(Ordering::Relaxed), 1);
        }

        #[tokio::test]
        async fn concurrent_callers_share_one_bridge() {
            let ws = std::sync::Arc::new(workspace_with(true).await);
            shutdown_bridge(&ws).await;
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    let ws = ws.clone();
                    tokio::spawn(async move { generation(&ws).await })
                })
                .collect();
            let mut seen = std::collections::HashSet::new();
            for caller in callers {
                seen.insert(caller.await.unwrap());
            }
            assert_eq!(seen.len(), 1, "{seen:?}");
        }

        #[tokio::test]
        async fn a_late_failure_keeps_the_newer_bridge() {
            let ws = workspace_with(true).await;
            let old = generation(&ws).await;
            restart_bridge_if_current(&ws, old).await.unwrap();
            let new = generation(&ws).await;
            assert_ne!(old, new);
            restart_bridge_if_current(&ws, old).await.unwrap();
            assert_eq!(generation(&ws).await, new);
            assert_eq!(ws.bridge_restart_count.load(Ordering::Relaxed), 1);
        }

        #[tokio::test]
        async fn another_toolchain_replaces_the_bridge_and_its_catalogs() {
            let ws = workspace_with(true).await;
            let old = generation(&ws).await;
            ws.error_codes.insert(
                "AL0001".into(),
                al_semantic::ErrorCodeInfo {
                    code: "AL0001".into(),
                    message: "old text".into(),
                    severity: "error".into(),
                },
            );
            ws.bridge_restart_count
                .store(MAX_RESTARTS, Ordering::Relaxed);

            set_toolchain(&ws, toolchain("/dev/null")).await;
            assert_eq!(generation(&ws).await, old, "the same toolchain is kept");
            assert_eq!(ws.error_codes.len(), 1);

            set_toolchain(&ws, toolchain("/dev/zero")).await;
            assert!(ws.error_codes.is_empty());
            let new = generation(&ws).await;
            assert_ne!(old, new, "the other toolchain gets its own bridge");
            assert_eq!(generation(&ws).await, new);
        }

        /// The user reads that it stays off, once, and how to get it back.
        #[tokio::test]
        async fn a_bridge_that_does_not_start_says_what_to_do() {
            let ws = Workspace::new();
            set_toolchain(&ws, toolchain("/dev/null")).await;
            let _ = ws.bridge_factory.set(Box::new(|| {
                Err(SemanticError::HostInit("no runtime".to_string()))
            }));
            let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let sink = messages.clone();
            let _ = ws.notify_sink.set(std::sync::Arc::new(move |text: &str| {
                sink.lock().unwrap().push(text.to_string());
            }));
            for _ in 0..MAX_RESTARTS + 2 {
                assert!(get_or_init_bridge(&ws).await.is_none());
            }
            let messages = messages.lock().unwrap();
            assert_eq!(messages.len(), 2, "{messages:?}");
            assert!(messages[1].contains("restart the language server"));
        }

        /// A timeout leaves the call running in the runtime, which a new
        /// bridge value calls too, so it does not restart.
        #[test]
        fn a_timeout_does_not_restart_the_bridge() {
            assert!(!restart_can_help(&SemanticError::Timeout(
                std::time::Duration::from_secs(30)
            )));
            assert!(restart_can_help(&SemanticError::Poisoned));
            assert!(restart_can_help(&SemanticError::HostInit(String::new())));
            assert!(!restart_can_help(&SemanticError::NeedsNewProcess(
                String::new()
            )));
        }
    }
}
