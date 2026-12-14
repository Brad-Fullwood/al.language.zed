//! Restarts of the semantic bridge over the real .NET runtime, through the
//! workspace functions the server uses.
//!
//! Needs a Microsoft AL toolchain, as `make microsoft-contracts` describes.
//! The toolchain change test also needs `AL_SECOND_TOOL_PATH`, a folder with
//! another `Microsoft.Dynamics.Nav.CodeAnalysis.dll`. Without it the test
//! copies the first toolchain to another path.
#![cfg(feature = "semantic")]

use std::path::{Path, PathBuf};

use al_project::toolchain::AlToolchain;
use al_semantic::{AnalyzeRequest, SemanticBridge};
use al_workspace::{
    get_or_init_bridge, restart_bridge, restart_bridge_if_current, set_toolchain, Workspace,
    MAX_RESTARTS,
};
use serial_test::serial;

const PROBE: &str = "codeunit 50000 Probe\n{\n    procedure Run()\n    begin\n        MissingSymbol := 1;\n    end;\n}\n";

async fn workspace() -> Workspace {
    let ws = Workspace::new();
    let toolchain = al_project::toolchain::find_toolchain_for(None)
        .expect("set AL_EXTENSION_PATH or AL_TOOL_PATH to a Microsoft AL toolchain");
    set_toolchain(&ws, toolchain).await;
    ws.config.write().await.enable_code_analysis = true;
    ws
}

/// The error codes `bridge` reports for a source with one unknown name.
async fn probe_errors(bridge: &SemanticBridge) -> Vec<String> {
    bridge
        .analyze(AnalyzeRequest {
            file: PathBuf::from("Probe.al"),
            source: PROBE.to_string(),
            analyzers: Vec::new(),
            package_cache: PathBuf::new(),
            project_root: None,
            open_documents: Vec::new(),
        })
        .await
        .expect("the analysis answers")
        .into_iter()
        .filter(|d| d.severity == "error")
        .map(|d| d.code)
        .collect()
}

/// Analyze on the workspace's bridge, and return its generation and errors.
async fn analyze(ws: &Workspace) -> (u64, Vec<String>) {
    let guard = get_or_init_bridge(ws).await.expect("the bridge starts");
    let bridge = guard.as_ref().expect("a bridge is installed");
    (bridge.generation(), probe_errors(bridge).await)
}

#[tokio::test]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn a_restarted_bridge_repeats_the_analysis() {
    let ws = workspace().await;
    let (first, before) = analyze(&ws).await;
    assert!(before.contains(&"AL0118".to_string()), "{before:?}");

    // More restarts than the limit, each after a value that answered.
    let mut last = first;
    for _ in 0..=MAX_RESTARTS {
        restart_bridge(&ws).await.expect("the bridge restarts");
        let (generation, after) = analyze(&ws).await;
        assert_ne!(generation, last);
        assert_eq!(after, before);
        last = generation;
    }
}

#[tokio::test]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn a_late_failure_does_not_discard_the_new_bridge() {
    let ws = workspace().await;
    let (old, before) = analyze(&ws).await;
    restart_bridge_if_current(&ws, old).await.unwrap();
    let (new, _) = analyze(&ws).await;
    assert_ne!(new, old);

    restart_bridge_if_current(&ws, old).await.unwrap();
    assert_eq!(analyze(&ws).await, (new, before));
}

/// Callers analyze while another task restarts the bridge. Each one gets an
/// answer, from the old state or the new one.
#[tokio::test(flavor = "multi_thread")]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn concurrent_callers_get_answers_across_a_restart() {
    let ws = std::sync::Arc::new(workspace().await);
    let (old, before) = analyze(&ws).await;
    let callers: Vec<_> = (0..4)
        .map(|_| {
            let ws = ws.clone();
            tokio::spawn(async move {
                let mut answers = Vec::new();
                for _ in 0..3 {
                    answers.push(analyze(&ws).await);
                }
                answers
            })
        })
        .collect();
    restart_bridge_if_current(&ws, old).await.unwrap();
    for caller in callers {
        for (_, errors) in caller.await.unwrap() {
            assert_eq!(errors, before);
        }
    }
    assert_ne!(analyze(&ws).await.0, old);
}

/// Two workspaces of one process each keep their own state.
#[tokio::test]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn two_workspaces_have_their_own_bridge() {
    let (one, two) = (workspace().await, workspace().await);
    let (_, before) = analyze(&one).await;
    let (second, _) = analyze(&two).await;
    al_workspace::shutdown_bridge(&one).await;
    assert_eq!(analyze(&two).await, (second, before));
}

fn second_toolchain(first: &AlToolchain, copy_to: &Path) -> AlToolchain {
    const DLL: &str = "Microsoft.Dynamics.Nav.CodeAnalysis.dll";
    if let Some(dir) = std::env::var_os("AL_SECOND_TOOL_PATH") {
        let code_analysis = PathBuf::from(dir).join(DLL);
        assert!(code_analysis.is_file(), "{}", code_analysis.display());
        return AlToolchain {
            code_analysis,
            version: "second".to_string(),
            ..first.clone()
        };
    }
    let from = first.code_analysis.parent().expect("a folder");
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        if entry.path().extension().is_some_and(|e| e == "dll") {
            std::fs::copy(entry.path(), copy_to.join(entry.file_name())).unwrap();
        }
    }
    AlToolchain {
        code_analysis: copy_to.join(DLL),
        ..first.clone()
    }
}

#[tokio::test]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn another_toolchain_path_is_used_without_a_new_process() {
    let ws = workspace().await;
    let first = ws.toolchain.read().await.clone().unwrap();
    let (old, before) = analyze(&ws).await;
    let dir = tempfile::tempdir().unwrap();
    let second = second_toolchain(&first, dir.path());

    set_toolchain(&ws, second.clone()).await;
    {
        let guard = get_or_init_bridge(&ws).await.expect("the bridge starts");
        let bridge = guard.as_ref().unwrap();
        assert_ne!(bridge.generation(), old);
        assert!(bridge.serves(&second.code_analysis, &second.version));
        assert!(probe_errors(bridge).await.contains(&"AL0118".to_string()));
        assert!(!bridge.builtin_types().await.unwrap().is_empty());
    }

    set_toolchain(&ws, first).await;
    assert_eq!(analyze(&ws).await.1, before);
}

/// A toolchain that does not load reports why, and the next good one works in
/// the same process.
#[tokio::test]
#[serial]
#[ignore = "requires the Microsoft AL toolchain; run with --ignored"]
async fn a_toolchain_that_does_not_load_can_be_replaced() {
    let ws = workspace().await;
    let good = ws.toolchain.read().await.clone().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let code_analysis = dir.path().join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
    std::fs::write(&code_analysis, b"not an assembly").unwrap();
    set_toolchain(
        &ws,
        AlToolchain {
            code_analysis,
            ..good.clone()
        },
    )
    .await;
    for _ in 0..MAX_RESTARTS + 1 {
        assert!(get_or_init_bridge(&ws).await.is_none());
    }
    let refused = restart_bridge(&ws).await.unwrap_err().to_string();
    assert!(refused.contains("Restart the language server"), "{refused}");

    set_toolchain(&ws, good).await;
    assert!(!analyze(&ws).await.1.is_empty());
}
