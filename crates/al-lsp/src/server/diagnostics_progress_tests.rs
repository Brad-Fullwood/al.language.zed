//! Drive the real tower-lsp request/response queue as an editor would.

use super::ProjectProgress;
use crate::server::AlLsp;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;
use tower_lsp::jsonrpc::{Error, Request, Response};
use tower_lsp::{ClientSocket, LspService};
use tower_service::Service;

async fn initialize(progress: bool) -> (LspService<AlLsp>, ClientSocket) {
    let (mut service, socket) = LspService::new(AlLsp::new);
    let init = Request::build("initialize")
        .params(json!({ "capabilities": { "window": { "workDoneProgress": progress } } }))
        .id(1)
        .finish();
    let response = service.call(init).await.unwrap().unwrap();
    assert!(response.is_ok(), "{response:?}");
    (service, socket)
}

async fn next(socket: &mut ClientSocket, method: &str) -> Request {
    let req = timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap_or_else(|_| panic!("missing {method}"))
        .unwrap();
    assert_eq!(req.method(), method);
    req
}

async fn released(service: &LspService<AlLsp>) {
    let permit = timeout(
        Duration::from_secs(5),
        service.inner().project_progress.lock(),
    )
    .await
    .expect("status reporting retained the previous pass");
    drop(permit);
}

#[tokio::test]
async fn late_editor_reply_after_analysis_never_blocks_results_or_drops_the_receiver() {
    let (service, mut socket) = initialize(true).await;
    let server = service.inner();
    let pass = ProjectProgress::begin(server);
    let create = next(&mut socket, "window/workDoneProgress/create").await;
    let token = &create.params().unwrap()["token"];

    // The editor is still busy processing messages from the previous edit.
    // Finish this pass and start several others before it replies.
    pass.end("3 findings");
    for _ in 0..32 {
        assert!(ProjectProgress::begin(server).0.is_none());
    }
    socket
        .send(Response::from_ok(create.id().unwrap().clone(), Value::Null))
        .await
        .unwrap();
    for kind in ["begin", "end"] {
        let req = next(&mut socket, "$/progress").await;
        let params = req.params().unwrap();
        assert_eq!(params["token"], *token);
        assert_eq!(params["value"]["kind"], kind);
        if kind == "end" {
            assert_eq!(params["value"]["message"], "3 findings");
        }
    }
    released(&service).await;
    assert!(ProjectProgress::begin(server).0.is_some());
}

#[tokio::test]
async fn a_rejected_create_does_not_leave_the_next_progress_indicator_stuck() {
    let (service, mut socket) = initialize(true).await;
    let server = service.inner();
    let first = ProjectProgress::begin(server);
    let rejected = next(&mut socket, "window/workDoneProgress/create").await;
    socket
        .send(Response::from_error(
            rejected.id().unwrap().clone(),
            Error::method_not_found(),
        ))
        .await
        .unwrap();
    released(&service).await;
    first.end("Done");

    let interrupted = ProjectProgress::begin(server);
    let create = next(&mut socket, "window/workDoneProgress/create").await;
    assert_ne!(create.params(), rejected.params());
    socket
        .send(Response::from_ok(create.id().unwrap().clone(), Value::Null))
        .await
        .unwrap();
    let begin = next(&mut socket, "$/progress").await;
    assert_eq!(begin.params().unwrap()["value"]["kind"], "begin");
    drop(interrupted);
    let end = next(&mut socket, "$/progress").await;
    assert_eq!(end.params().unwrap()["value"]["kind"], "end");
    assert_eq!(
        begin.params().unwrap()["token"],
        end.params().unwrap()["token"]
    );
    released(&service).await;
}

#[tokio::test]
async fn quick_passes_unsupported_editors_and_shutdown_do_not_write_progress() {
    let (disabled, _) = initialize(false).await;
    assert!(ProjectProgress::begin(disabled.inner()).0.is_none());
    let (service, mut socket) = initialize(true).await;
    ProjectProgress::begin(service.inner()).end("Instant");
    released(&service).await;
    assert!(futures::poll!(socket.next()).is_pending());

    let running = ProjectProgress::begin(service.inner());
    let create = next(&mut socket, "window/workDoneProgress/create").await;
    service.inner().session.cancel();
    drop(running);
    socket
        .send(Response::from_ok(create.id().unwrap().clone(), Value::Null))
        .await
        .unwrap();
    released(&service).await;
    assert!(futures::poll!(socket.next()).is_pending());
    assert!(ProjectProgress::begin(service.inner()).0.is_none());
}
