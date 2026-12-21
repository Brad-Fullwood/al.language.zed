//! The order of a debug session, without Business Central.
//!
//! The live contract test drives `al-lsp --dap` through the same client. Here
//! it runs against a replay of a synthetic snapshot and against scripted
//! adapters that put events on either side of a response.

#[path = "support/dap_client.rs"]
mod dap_client;

use std::path::Path;
use std::time::Duration;

use al_test_harness::al_lsp_binary;
use dap_client::{AdapterProcess, AnyResult, DapClient};
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};

const BUDGET: Duration = Duration::from_secs(60);
const SNAPSHOT: &str = "synthetic.zip";

fn project_with_snapshot() -> tempfile::TempDir {
    let project = tempfile::tempdir().expect("project folder");
    std::fs::write(
        project.path().join(SNAPSHOT),
        al_bc::snapshot::archive::test_support::synthetic_zip(),
    )
    .expect("write the synthetic snapshot");
    project
}

fn adapter(project: &Path) -> AdapterProcess {
    AdapterProcess::spawn(&al_lsp_binary(), project, BUDGET).expect("start al-lsp --dap")
}

fn replay_arguments(file: &str) -> Value {
    json!({
        "type": "al",
        "name": "Replay",
        "request": "launch",
        "snapshotFileName": file,
    })
}

#[tokio::test]
async fn a_replay_runs_from_launch_to_disconnect() -> AnyResult<()> {
    let project = project_with_snapshot();
    let mut session = adapter(project.path());
    let dap = &mut session.client;
    dap.initialize("dap-sequencing").await?;
    dap.start("launch", replay_arguments(SNAPSHOT)).await?;

    // The adapter names the file it shows for the recorded object.
    let snappoints = dap.event("al/updateSnappointsEvent").await?;
    let shown = &snappoints["body"]["breakpoints"][0];
    let source = shown["source"]["path"].as_str().expect("source path");
    assert!(source.ends_with("Page%42.al"), "{snappoints}");
    let line = shown["line"].as_i64().expect("0-based line") + 1;

    let ids = dap.set_breakpoints(source, &[u32::try_from(line)?]).await?;
    dap.wait_until_verified(&ids).await?;
    dap.request("configurationDone", json!({})).await?;

    let stop = dap.stopped().await?;
    assert_eq!((stop.line, stop.source.as_str()), (line, source));
    let variable = |name: &str, value: &str| vec![(name.to_string(), value.to_string())];
    assert_eq!(
        dap.scope(stop.frame, "Locals").await?,
        variable("Cust", "'C1'")
    );
    assert_eq!(
        dap.scope(stop.frame, "Globals").await?,
        variable("Rec", "'SO1'")
    );
    assert_eq!(dap.evaluate(stop.frame, "Cust").await?, "'C1'");

    dap.request("next", json!({"threadId": stop.thread}))
        .await?;
    let stop = dap.stopped().await?;
    assert_eq!((stop.line, stop.source.as_str()), (line + 1, source));

    // The archive records the breakpoint line once more.
    dap.request("continue", json!({"threadId": stop.thread}))
        .await?;
    let stop = dap.stopped().await?;
    assert_eq!((stop.line, stop.source.as_str()), (line, source));

    dap.set_breakpoints(source, &[]).await?;
    session.disconnect().await
}

#[tokio::test]
async fn initialized_is_not_sent_before_launch() -> AnyResult<()> {
    let project = project_with_snapshot();
    let mut session = adapter(project.path());
    let dap = &mut session.client;
    dap.initialize("dap-sequencing").await?;
    // The adapter writes in order, so an `initialized` sent on initialize
    // would be read before this response.
    let seq = dap.send_request("threads", json!({})).await?;
    dap.response(seq).await?;
    assert!(!dap.has_event("initialized"));
    session.disconnect().await
}

#[tokio::test]
async fn a_failed_launch_reports_the_adapters_reason() -> AnyResult<()> {
    let project = project_with_snapshot();
    let mut session = adapter(project.path());
    let dap = &mut session.client;
    dap.initialize("dap-sequencing").await?;
    let error = dap
        .start("launch", replay_arguments("absent.zip"))
        .await
        .expect_err("the snapshot does not exist")
        .to_string();
    assert!(
        error.contains("Cannot read snapshot") && error.contains("absent.zip"),
        "{error}"
    );
    session.disconnect().await
}

#[tokio::test]
async fn a_launch_does_not_publish_a_native_package_by_default() -> AnyResult<()> {
    let project = tempfile::tempdir()?;
    std::fs::write(
        project.path().join("app.json"),
        json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "name": "Launch",
            "publisher": "Test",
            "version": "1.0.0.0",
            "idRanges": [{ "from": 50100, "to": 50149 }],
        })
        .to_string(),
    )?;
    let tenant = "11111111-1111-1111-1111-111111111111";
    let registry = project.path().join("tenants.json");
    std::fs::write(
        &registry,
        json!({ "tenants": { tenant: { "name": "Test", "kind": "demo" } } }).to_string(),
    )?;
    let mut command = tokio::process::Command::new(al_lsp_binary());
    command.env("BC_TENANTS_FILE", &registry);
    command.env(
        "AL_DAP_SETTINGS_JSON",
        json!({ "useOfficialCompiler": false }).to_string(),
    );
    let mut session = AdapterProcess::start(command, project.path(), BUDGET)?;
    let dap = &mut session.client;
    dap.initialize("dap-sequencing").await?;
    let error = dap
        .start(
            "launch",
            json!({
                "request": "launch",
                "environmentType": "Sandbox",
                "environmentName": "Dev",
                "tenant": tenant,
            }),
        )
        .await
        .expect_err("only the native emitter would check the package")
        .to_string();
    assert!(error.contains("allowUnverifiedNative"), "{error}");
    assert!(!error.contains("Authentication"), "{error}");
    session.disconnect().await
}

type Scripted = DapClient<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;

async fn write_frame(stream: &mut DuplexStream, frame: &Value) -> std::io::Result<()> {
    let body = frame.to_string();
    stream
        .write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
        .await
}

/// A client whose adapter has already written `frames`. The stream end is
/// returned so that the pipe stays open.
async fn scripted(frames: &[Value]) -> (Scripted, DuplexStream) {
    let (client, mut adapter) = tokio::io::duplex(64 * 1024);
    for frame in frames {
        write_frame(&mut adapter, frame).await.expect("script");
    }
    let (reader, writer) = tokio::io::split(client);
    (
        DapClient::new(reader, writer, Duration::from_secs(5)),
        adapter,
    )
}

fn response(request_seq: i64, command: &str, body: Value) -> Value {
    json!({"type": "response", "request_seq": request_seq, "command": command, "success": true, "body": body})
}

fn event(name: &str, body: Value) -> Value {
    json!({"type": "event", "event": name, "body": body})
}

fn breakpoint(id: i64, verified: bool) -> Value {
    json!({"id": id, "verified": verified, "line": 10})
}

#[tokio::test]
async fn initialized_may_come_before_or_after_the_launch_response() -> AnyResult<()> {
    let launched = response(1, "launch", json!({}));
    let initialized = event("initialized", json!({}));
    let output = event("output", json!({"output": "Debug session started.\r\n"}));
    for frames in [
        [output.clone(), initialized.clone(), launched.clone()],
        [output, launched, initialized],
    ] {
        let (mut dap, _adapter) = scripted(&frames).await;
        dap.start("launch", json!({})).await?;
        assert_eq!(dap.output_text(), "Debug session started.\r\n");
    }
    Ok(())
}

/// The live client sends the request that binds when `initialized` does not
/// come on its own.
#[tokio::test]
async fn a_bounded_wait_leaves_a_later_event_readable() -> AnyResult<()> {
    let (mut dap, mut adapter) = scripted(&[event("output", json!({"output": "."}))]).await;
    let limit = Duration::from_millis(50);
    assert!(!dap.event_within("initialized", limit).await?);
    write_frame(&mut adapter, &event("initialized", json!({}))).await?;
    assert!(dap.event_within("initialized", limit).await?);
    dap.event("initialized").await?;
    assert_eq!(dap.output_text(), ".");
    Ok(())
}

/// Business Central can bind the session to a request that runs past the
/// breakpoint and then detach, so `terminated` comes and no stop follows.
#[tokio::test]
async fn a_session_that_ends_before_a_stop_fails_at_once() -> AnyResult<()> {
    let (mut dap, _adapter) = scripted(&[
        event("initialized", json!({})),
        event("terminated", json!({})),
    ])
    .await;
    let started = std::time::Instant::now();
    let error = dap.stopped().await.expect_err("no stop follows terminated");
    assert!(
        error
            .to_string()
            .contains("terminated) before a stopped event"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn a_queued_breakpoint_is_verified_by_its_event() -> AnyResult<()> {
    let queued = response(
        1,
        "setBreakpoints",
        json!({"breakpoints": [breakpoint(7, false), breakpoint(8, false)]}),
    );
    let verified = |id| {
        event(
            "breakpoint",
            json!({"reason": "changed", "breakpoint": breakpoint(id, true)}),
        )
    };
    for frames in [
        [queued.clone(), verified(7), verified(8)],
        // The event of the first breakpoint overtakes the response.
        [verified(7), queued, verified(8)],
    ] {
        let (mut dap, _adapter) = scripted(&frames).await;
        let ids = dap.set_breakpoints("Foo.al", &[10, 11]).await?;
        assert_eq!(ids, [7, 8]);
        dap.wait_until_verified(&ids).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_breakpoint_that_stays_queued_fails_at_the_deadline() -> AnyResult<()> {
    let (client, mut adapter) = tokio::io::duplex(64 * 1024);
    write_frame(
        &mut adapter,
        &response(
            1,
            "setBreakpoints",
            json!({"breakpoints": [breakpoint(7, false)]}),
        ),
    )
    .await?;
    // Messages keep coming, so a wait that restarts per message has no end.
    let chatter = tokio::spawn(async move {
        while write_frame(&mut adapter, &event("output", json!({"output": "."})))
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let (reader, writer) = tokio::io::split(client);
    let mut dap = DapClient::new(reader, writer, Duration::from_millis(300));
    let ids = dap.set_breakpoints("Foo.al", &[10]).await?;
    let error = tokio::time::timeout(Duration::from_secs(10), dap.wait_until_verified(&ids))
        .await
        .expect("the client stops at its own deadline")
        .expect_err("the breakpoint is not verified")
        .to_string();
    assert!(
        error.contains("deadline") && error.contains("breakpoint 7"),
        "{error}"
    );
    chatter.abort();
    Ok(())
}
