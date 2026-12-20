//! One clock per command. The transport starts it before admission and MCP
//! starts it at dispatch. Retries and output staging inherit the same end.
use std::time::Duration;

use al_protocol::jsonrpc::{error_codes, Request, Response};
use tokio::time::Instant;

tokio::task_local! {
    static END: Instant;
}

pub(super) fn current() -> Option<Instant> {
    END.try_with(|end| *end).ok()
}

/// Run `work` with `end` as the command clock, without the timeout [`run`]
/// adds, so a test can reach a deadline check inside the work.
#[cfg(test)]
pub(super) async fn with_end<F: std::future::Future>(end: Instant, work: F) -> F::Output {
    END.scope(end, work).await
}

pub(super) fn for_request(request: &Request) -> Option<Instant> {
    let limit = match request.method.as_str() {
        "downloadSymbols" => al_symbols::DOWNLOAD_LIMIT,
        "compile" | "package" => al_compile::COMMAND_LIMIT,
        "tests.run" | "tests.run_batch" | "tests.run_auto" => Duration::from_secs(3600),
        "tests.snapshot_capture" | "tests.snapshot_replay" => {
            let ms = request
                .params
                .as_ref()
                .and_then(|params| params.get("timeoutMs"))
                .and_then(serde_json::Value::as_u64)
                .filter(|ms| *ms <= 3_600_000)
                .unwrap_or(300_000);
            Duration::from_millis(ms)
        }
        _ => return None,
    };
    Some(Instant::now() + limit)
}

pub(super) async fn run(
    end: Option<Instant>,
    id: u64,
    method: &str,
    work: impl std::future::Future<Output = Response>,
) -> Response {
    let Some(end) = end else { return work.await };
    let expired = || {
        Response::error(
            id,
            error_codes::REQUEST_CANCELLED,
            format!("{method} command timed out"),
        )
    };
    if Instant::now() >= end {
        return expired();
    }
    if super::build_dispatch::client_has_left() {
        return Response::error(
            id,
            error_codes::REQUEST_CANCELLED,
            "client disconnected before dispatch",
        );
    }
    let command = END.scope(end, work);
    let bounded = async {
        if method == "downloadSymbols" {
            al_symbols::within_download_deadline(end, command)
                .await
                .unwrap_or_else(|_| expired())
        } else {
            tokio::time::timeout_at(end, command)
                .await
                .unwrap_or_else(|_| expired())
        }
    };
    tokio::select! {
        biased;
        // The snapshot backend also observes disconnect so it can detach.
        result = bounded => result,
        () = super::build_dispatch::client_gone() =>
            Response::error(id, error_codes::REQUEST_CANCELLED, format!("{method} client disconnected")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_that_expired_in_the_queue_never_starts() {
        let request = Request::new(
            1,
            "tests.snapshot_capture",
            Some(serde_json::json!({"timeoutMs": 5})),
        );
        let end = for_request(&request);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let response = run(end, 1, &request.method, async {
            panic!("started after deadline")
        })
        .await;
        assert_eq!(response.error.unwrap().code, error_codes::REQUEST_CANCELLED);
    }

    #[tokio::test]
    async fn a_disconnected_command_drops_its_staged_output() {
        use super::super::{build_dispatch::for_client, containment::stage_outputs};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("capture.json");
        std::fs::write(&path, "old").unwrap();
        let target = al_bc::output_set::OutputTarget {
            param: "outputPath",
            path: path.clone(),
        };
        let (left, gone) = tokio::sync::watch::channel(false);
        let work = async {
            let staged = stage_outputs(&root, vec![(target, b"new".to_vec())])
                .await
                .unwrap();
            left.send_replace(true);
            tokio::time::sleep(Duration::from_secs(5)).await;
            staged.commit().await.unwrap();
            Response::null(1)
        };
        let response = for_client(
            gone,
            run(
                Some(Instant::now() + Duration::from_secs(10)),
                1,
                "tests.snapshot_capture",
                work,
            ),
        )
        .await;
        assert_eq!(response.error.unwrap().code, error_codes::REQUEST_CANCELLED);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }
}
