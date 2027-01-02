use super::*;

mod runtime_dir_tests {
    use super::ensure_private_dir;

    #[test]
    fn accepts_a_directory_this_user_owns() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("al-lsp");
        ensure_private_dir(&dir).unwrap();
        assert!(dir.is_dir());
    }

    #[test]
    fn re_asserts_owner_only_on_a_directory_left_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("al-lsp");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        ensure_private_dir(&dir).unwrap();

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    }

    #[test]
    fn refuses_a_runtime_directory_that_is_a_symbolic_link() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let link = tmp.path().join("al-lsp");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();

        let error = ensure_private_dir(&link).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("symbolic link"), "{error}");
    }

    /// macOS: `TMPDIR` is under `/var`, a root-owned link to `/private/var`.
    /// A link this user or root owns, in a directory that passed, can only be
    /// changed by them, so the runtime directory beneath it is accepted once
    /// the directories it resolves to pass too.
    #[test]
    fn accepts_a_runtime_directory_under_a_link_this_user_owns() {
        let tmp = tempfile::tempdir().unwrap();
        let private = tmp.path().join("private");
        std::fs::create_dir(&private).unwrap();
        let var = tmp.path().join("var");
        std::os::unix::fs::symlink(&private, &var).unwrap();

        ensure_private_dir(&var.join("al-lsp")).unwrap();

        assert!(private.join("al-lsp").is_dir());
    }

    /// The finding's case: on a shared host with `XDG_RUNTIME_DIR` unset the
    /// runtime path is `/tmp/<victim>/al-lsp`, and a local attacker who owns
    /// `/tmp/<victim>` can replace the `al-lsp` entry whatever its own mode is.
    /// Ownership of `/tmp` itself is fine, because it is root-owned and sticky.
    #[test]
    fn a_root_owned_world_writable_parent_is_only_accepted_when_sticky() {
        // macOS `/tmp` is a root-owned link to `/private/tmp`. The owner check
        // is for a directory, and a link at that position is refused on
        // purpose, so ask about the directory the link names.
        let shared = std::fs::canonicalize("/tmp").unwrap();
        let shared = shared.as_path();
        let metadata = std::fs::metadata(shared).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_eq!(metadata.uid(), 0, "/tmp is expected to be root-owned");
        assert_ne!(metadata.mode() & 0o1000, 0, "/tmp is expected to be sticky");
        al_protocol::endpoint::check_directory_owner(shared).unwrap();
    }
}

mod dispatch_tests {
    use super::{
        dispatch_diag, dispatch_request, ensure_document, extract_i32, extract_position,
        extract_uri, file_not_found, file_uri_from_params, invalid_params, parse_object_kind,
        read_bounded_line, require_document_text, require_project_root, resolve_idle_timeout,
        rpc_error, set_test_project_root, CredentialUse, PathUse, DEFAULT_IDLE_TIMEOUT,
        DISPATCHERS, IDLE_TIMEOUT_ENV,
    };
    use al_protocol::jsonrpc::{error_codes, Request};
    use futures::FutureExt;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::sync::Notify;

    /// Serialises the tests that set `AL_DAEMON_IDLE_SECS`.
    static IDLE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_idle_env<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
        let _guard = IDLE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var_os(IDLE_TIMEOUT_ENV);
        match value {
            Some(value) => std::env::set_var(IDLE_TIMEOUT_ENV, value),
            None => std::env::remove_var(IDLE_TIMEOUT_ENV),
        }
        let result = body();
        match saved {
            Some(value) => std::env::set_var(IDLE_TIMEOUT_ENV, value),
            None => std::env::remove_var(IDLE_TIMEOUT_ENV),
        }
        result
    }

    #[test]
    fn idle_timeout_defaults_to_thirty_minutes() {
        let resolved = with_idle_env(None, || resolve_idle_timeout(None));
        assert_eq!(resolved, Some(DEFAULT_IDLE_TIMEOUT));
        assert_eq!(DEFAULT_IDLE_TIMEOUT, Duration::from_secs(30 * 60));
    }

    #[test]
    fn the_command_line_beats_the_environment() {
        let resolved = with_idle_env(Some("900"), || {
            resolve_idle_timeout(Some(Duration::from_secs(5)))
        });
        assert_eq!(resolved, Some(Duration::from_secs(5)));
    }

    #[test]
    fn the_environment_sets_a_short_timeout() {
        let resolved = with_idle_env(Some("2"), || resolve_idle_timeout(None));
        assert_eq!(resolved, Some(Duration::from_secs(2)));
    }

    /// Zero is the way to keep a daemon that an editor session owns.
    #[test]
    fn zero_disables_the_idle_exit() {
        assert_eq!(
            with_idle_env(Some("0"), || resolve_idle_timeout(None)),
            None
        );
        assert_eq!(resolve_idle_timeout(Some(Duration::ZERO)), None);
    }

    #[test]
    fn an_unparsable_timeout_falls_back_to_the_default() {
        let resolved = with_idle_env(Some("half an hour"), || resolve_idle_timeout(None));
        assert_eq!(resolved, Some(DEFAULT_IDLE_TIMEOUT));
    }

    /// A `ping` pipelined behind a long call on the same connection used to
    /// wait for it, because the loop awaited each dispatch before reading the
    /// next line. The debug-session mutex gives a dispatch the test can hold
    /// open for as long as it likes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_pipelined_request_is_answered_while_a_long_one_runs() {
        use super::handle_connection;
        use interprocess::local_socket::tokio::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("daemon.sock");
        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let listener = ListenerOptions::new()
            .name(name)
            .create_tokio()
            .expect("listener");

        let workspace = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = std::sync::Arc::new(Notify::new());
        let server = {
            let workspace = std::sync::Arc::clone(&workspace);
            tokio::spawn(async move {
                let stream = listener.accept().await.expect("accept");
                let _ = handle_connection(
                    stream,
                    workspace,
                    std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    shutdown,
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
                .await;
            })
        };

        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let client = interprocess::local_socket::tokio::Stream::connect(name)
            .await
            .expect("connect");
        let (reader, mut writer) = client.split();
        let mut reader = tokio::io::BufReader::new(reader);

        // `debug {"cmd":"state"}` waits on the debug-session mutex, which the
        // test holds, so its dispatch cannot finish yet.
        let blocked = workspace.debug_session.lock().await;
        let batch = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"debug","params":{"cmd":"state"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":99,"method":"ping"}"#,
            "\n",
        );
        writer.write_all(batch.as_bytes()).await.expect("write");
        writer.flush().await.expect("flush");

        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.read_line(&mut line),
        )
        .await
        .expect("a pipelined ping must not wait for the request ahead of it")
        .expect("read");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(frame["id"], 99, "the ping must be answered first: {frame}");
        assert_eq!(frame["result"], "pong");

        // Releasing the mutex lets the queued request finish and answer too.
        drop(blocked);
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.read_line(&mut line),
        )
        .await
        .expect("the blocked request must still be answered")
        .expect("read");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(frame["id"], 1);

        drop(writer);
        drop(reader);
        let _ = server.await;
    }

    /// A request the daemon cannot decode is answered to its client, and the
    /// log line keeps the reason's class and position, the request id and
    /// none of the request's text.
    #[tokio::test]
    async fn a_request_that_does_not_decode_logs_none_of_its_text() {
        use super::handle_connection;
        use interprocess::local_socket::tokio::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        #[derive(Clone, Default)]
        struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
            type Writer = CapturedLog;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("daemon.sock");
        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let listener = ListenerOptions::new()
            .name(name)
            .create_tokio()
            .expect("listener");
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let _ = handle_connection(
                stream,
                std::sync::Arc::new(al_workspace::Workspace::new()),
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                std::sync::Arc::new(Notify::new()),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
        });

        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let client = interprocess::local_socket::tokio::Stream::connect(name)
            .await
            .expect("connect");
        let (reader, mut writer) = client.split();
        let mut reader = tokio::io::BufReader::new(reader);
        let batch = concat!(
            r#"{"jsonrpc":"2.0","id":41,"method":7123456789}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":42,"method":"ping","params":"QUERYMARK\q"}"#,
            "\n",
        );
        writer.write_all(batch.as_bytes()).await.expect("write");
        writer.flush().await.expect("flush");

        let mut answers = Vec::new();
        for _ in 0..2 {
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut line),
            )
            .await
            .expect("each bad request is answered")
            .expect("read");
            answers.push(line);
        }
        drop(writer);
        drop(reader);
        let _ = server.await;
        drop(guard);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

        assert!(
            answers[0].contains("7123456789"),
            "the client sees its own error: {}",
            answers[0]
        );
        assert!(text.contains("id=41"), "the request id is logged: {text}");
        assert!(text.contains("line 1"), "the position is logged: {text}");
        for marker in ["7123456789", "QUERYMARK"] {
            assert!(!text.contains(marker), "{marker} in the log: {text}");
        }
    }

    /// Two clients share one daemon workspace. Bad requests from one client
    /// carry synthetic markers. The other client's answers, the log, the
    /// `diag` summary, the `setup` report and the doctor text hold none of
    /// them, and the sending client still gets its own errors.
    #[tokio::test]
    async fn markers_in_one_clients_bad_requests_reach_no_other_client_log_or_report() {
        use super::handle_connection;
        use interprocess::local_socket::tokio::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        #[derive(Clone, Default)]
        struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
            type Writer = CapturedLog;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        const MARKERS: [&str; 5] = [
            "MARKNUM7123456789",
            "MARKPARAM",
            "MARKUSER",
            "MARKQUERY",
            "MARKPATH",
        ];

        let log = CapturedLog::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("daemon.sock");
        let socket = |path: &Path| {
            path.to_path_buf()
                .to_fs_name::<GenericFilePath>()
                .expect("socket name")
        };
        let listener = ListenerOptions::new()
            .name(socket(&endpoint))
            .create_tokio()
            .expect("listener");
        let workspace = std::sync::Arc::new(al_workspace::Workspace::new());
        let shared = std::sync::Arc::clone(&workspace);
        let server = tokio::spawn(async move {
            let mut connections = Vec::new();
            for _ in 0..2 {
                let stream = listener.accept().await.expect("accept");
                let workspace = std::sync::Arc::clone(&shared);
                connections.push(tokio::spawn(async move {
                    let _ = handle_connection(
                        stream,
                        workspace,
                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        std::sync::Arc::new(Notify::new()),
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    )
                    .await;
                }));
            }
            for connection in connections {
                let _ = connection.await;
            }
        });

        async fn read_answers(
            reader: &mut tokio::io::BufReader<interprocess::local_socket::tokio::RecvHalf>,
            count: usize,
        ) -> Vec<String> {
            let mut answers = Vec::new();
            for _ in 0..count {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                    .await
                    .expect("each request is answered")
                    .expect("read");
                answers.push(line);
            }
            answers
        }

        let sender = interprocess::local_socket::tokio::Stream::connect(socket(&endpoint))
            .await
            .expect("connect sender");
        let (sender_reader, mut sender_writer) = sender.split();
        let mut sender_reader = tokio::io::BufReader::new(sender_reader);
        let bad = concat!(
            r#"{"jsonrpc":"2.0","id":41,"method":MARKNUM7123456789}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":42,"method":"ping","params":"MARKPARAM\q"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":43,"method":7123456789,"params":{"url":"https://MARKUSER:pw@example.test/x?MARKQUERY=1"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":44,"method":"hover","params":{"uri":"file:///nowhere/MARKPATH.al","line":"x"}}"#,
            "\n",
        );
        sender_writer
            .write_all(bad.as_bytes())
            .await
            .expect("write");
        sender_writer.flush().await.expect("flush");
        let sender_answers = read_answers(&mut sender_reader, 4).await;

        let other = interprocess::local_socket::tokio::Stream::connect(socket(&endpoint))
            .await
            .expect("connect other");
        let (other_reader, mut other_writer) = other.split();
        let mut other_reader = tokio::io::BufReader::new(other_reader);
        let good = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"diag","params":{"cmd":"summary"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"setup"}"#,
            "\n",
        );
        other_writer
            .write_all(good.as_bytes())
            .await
            .expect("write");
        other_writer.flush().await.expect("flush");
        let other_answers = read_answers(&mut other_reader, 3).await;

        drop(sender_writer);
        drop(sender_reader);
        drop(other_writer);
        drop(other_reader);
        let _ = server.await;

        let report = crate::toolchain::doctor(&workspace);
        let doctor =
            crate::server::first_check::doctor_text(&report, Path::new("/usr/bin/al-lsp"), None);
        drop(guard);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();

        // The sender sees its own errors, so the bad requests did reach the
        // daemon.
        let sender_text = sender_answers.concat();
        assert!(
            sender_text.contains("-32700") && sender_text.contains("`7123456789`"),
            "the sender sees its own errors: {sender_text}"
        );
        // The other client got real answers, so the checks below are not empty.
        for (answer, expected) in other_answers
            .iter()
            .zip(["\"id\":1", "\"id\":2", "\"id\":3"])
        {
            assert!(answer.contains(expected), "answer {expected}: {answer}");
            assert!(answer.contains("\"result\""), "a result: {answer}");
        }
        assert!(text.contains("id=43"), "the log has the request: {text}");
        let surfaces = [
            ("the other client", other_answers.concat()),
            ("the log", text),
            ("the doctor text", doctor),
        ];
        for (surface, content) in &surfaces {
            for marker in MARKERS {
                assert!(
                    !content.contains(marker),
                    "{marker} reached {surface}: {content}"
                );
            }
        }
    }

    /// An offloaded query runs on the blocking pool, so on a current thread
    /// runtime the connection still answers a `ping` while the query runs.
    /// Run inline, the query blocked the only runtime thread.
    #[tokio::test]
    async fn a_ping_is_answered_while_an_offloaded_query_runs() {
        use super::handle_connection;
        use interprocess::local_socket::tokio::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("daemon.sock");
        let listener = ListenerOptions::new()
            .name(endpoint.as_path().to_fs_name::<GenericFilePath>().unwrap())
            .create_tokio()
            .expect("listener");
        let workspace = std::sync::Arc::new(al_workspace::Workspace::new());
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let _ = handle_connection(
                stream,
                workspace,
                std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                std::sync::Arc::new(Notify::new()),
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .await;
        });
        let client = interprocess::local_socket::tokio::Stream::connect(
            endpoint.as_path().to_fs_name::<GenericFilePath>().unwrap(),
        )
        .await
        .expect("connect");
        let (reader, mut writer) = client.split();
        let mut reader = tokio::io::BufReader::new(reader);
        async fn read_id<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> serde_json::Value {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
                .await
                .expect("an answer within 30 seconds")
                .expect("read");
            let frame: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
            frame["id"].clone()
        }

        let pause = crate::server::cancel::test_pause::pause_method("composed");
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"composed\",\"params\":{}}\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while pause.arrived() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the query never reached its blocking work"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();
        assert_eq!(
            read_id(&mut reader).await,
            99,
            "the ping waited for the query"
        );

        drop(pause);
        assert_eq!(read_id(&mut reader).await, 1);
        drop(writer);
        drop(reader);
        let _ = server.await;
    }

    /// The daemon binds its endpoint before it loads the project, and a client
    /// connects as soon as the endpoint exists. The lifecycle methods answer
    /// during the load, and everything else is told to try again, which
    /// `DaemonClient` does on its own. A client whose handshake waited on the
    /// load took the silence for a daemon from other code and stopped it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_lifecycle_methods_answer_while_the_project_loads() {
        use super::handle_connection;
        use interprocess::local_socket::tokio::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("daemon.sock");
        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let listener = ListenerOptions::new()
            .name(name)
            .create_tokio()
            .expect("listener");

        let workspace = std::sync::Arc::new(al_workspace::Workspace::new());
        let loading = std::sync::Arc::new(AtomicBool::new(true));
        let server = {
            let workspace = std::sync::Arc::clone(&workspace);
            let loading = std::sync::Arc::clone(&loading);
            tokio::spawn(async move {
                let stream = listener.accept().await.expect("accept");
                let _ = handle_connection(
                    stream,
                    workspace,
                    std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    std::sync::Arc::new(Notify::new()),
                    loading,
                )
                .await;
            })
        };

        let name = endpoint
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .expect("socket name");
        let client = interprocess::local_socket::tokio::Stream::connect(name)
            .await
            .expect("connect");
        let (reader, mut writer) = client.split();
        let mut reader = tokio::io::BufReader::new(reader);

        async fn ask<W, R>(
            writer: &mut W,
            reader: &mut R,
            id: u64,
            method: &str,
        ) -> serde_json::Value
        where
            W: tokio::io::AsyncWrite + Unpin,
            R: tokio::io::AsyncBufRead + Unpin,
        {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\"}}\n");
            writer.write_all(line.as_bytes()).await.expect("write");
            writer.flush().await.expect("flush");
            let mut answer = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut answer),
            )
            .await
            .unwrap_or_else(|_| panic!("{method} must be answered while the project loads"))
            .expect("read");
            serde_json::from_str::<serde_json::Value>(answer.trim()).expect("json")
        }

        let handshake = ask(&mut writer, &mut reader, 1, "handshake").await;
        assert_eq!(
            handshake["result"]["pid"],
            u64::from(std::process::id()),
            "handshake must answer during the load: {handshake}"
        );
        let status = ask(&mut writer, &mut reader, 2, "status").await;
        assert!(
            status["result"].get("sourceIndex").is_some(),
            "status must answer during the load: {status}"
        );
        assert_eq!(
            ask(&mut writer, &mut reader, 3, "ping").await["result"],
            "pong"
        );
        let refused = ask(&mut writer, &mut reader, 4, "packages").await;
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("initializing")),
            "a query during the load must be told to try again: {refused}"
        );

        loading.store(false, Ordering::Release);
        let served = ask(&mut writer, &mut reader, 5, "packages").await;
        assert!(
            !served["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("initializing")),
            "once loaded, the query must dispatch: {served}"
        );

        drop(writer);
        drop(reader);
        let _ = server.await;
    }

    fn dispatched_method_literals() -> BTreeSet<String> {
        DISPATCHERS
            .iter()
            .map(|dispatcher| dispatcher.method.to_string())
            .collect()
    }

    /// The method names the reference lists as a catalogue: a line that holds
    /// backticked names, separators and nothing else, with an optional label
    /// such as `Tests:`. Prose lines that mention a method in passing, and the
    /// `debug` subcommand list, do not match.
    fn documented_method_catalog(reference: &str) -> BTreeSet<String> {
        let mut methods = BTreeSet::new();
        for line in reference.lines() {
            // A heading names its subject, not the catalogue: "## Projection:
            // `limit`, `offset`, `fields`" is three parameters.
            if line.starts_with('#') {
                continue;
            }
            let body = match line.split_once(": ") {
                Some((label, rest)) if !label.contains('`') => rest,
                _ => line,
            };
            let outside_ticks = body
                .split('`')
                .step_by(2)
                .all(|text| text.chars().all(|c| matches!(c, ',' | '.' | ' ')));
            let names = body.split('`').skip(1).step_by(2).collect::<Vec<_>>();
            if !outside_ticks || names.is_empty() || body.matches('`').count() % 2 != 0 {
                continue;
            }
            methods.extend(names.into_iter().map(str::to_string));
        }
        methods
    }

    /// The daemon reference and MCP's generic `al_call` promise the complete
    /// dispatcher, not a hand-picked subset. Keep the human reference pinned
    /// directly to the dispatch table so newly registered methods cannot become
    /// undocumented agent-only knowledge.
    #[test]
    fn daemon_reference_names_every_dispatched_method() {
        let methods = dispatched_method_literals();
        assert!(
            methods.len() >= 80,
            "the dispatch table unexpectedly holds only {} methods",
            methods.len()
        );
        let reference = include_str!("../../../../../Docs/reference/daemon-methods.md");
        let missing = methods
            .iter()
            .filter(|method| !reference.contains(&format!("`{method}`")))
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "Docs/reference/daemon-methods.md omits dispatched methods: {missing:?}"
        );
    }

    /// The other direction, which the dispatcher-to-docs check cannot see: a
    /// method that stopped dispatching, or was renamed, stays in the catalogue
    /// and a caller follows the reference into `METHOD_NOT_FOUND`.
    #[test]
    fn the_reference_catalogue_lists_only_methods_that_dispatch() {
        let reference = include_str!("../../../../../Docs/reference/daemon-methods.md");
        let catalogue = documented_method_catalog(reference);
        assert!(
            catalogue.len() >= 80,
            "the catalogue parser found only {} names: {catalogue:?}",
            catalogue.len()
        );
        let dispatched = dispatched_method_literals();
        let stale = catalogue
            .difference(&dispatched)
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            stale.is_empty(),
            "Docs/reference/daemon-methods.md lists methods the daemon does not dispatch: {stale:?}"
        );
    }

    /// `params` without the keys `method` refuses, for a test that sends every
    /// method the same request.
    fn without_unread_params(method: &str, mut params: serde_json::Value) -> serde_json::Value {
        if let Some((_, taken)) = super::super::CHECKED_PARAMS
            .iter()
            .find(|(name, _)| *name == method)
        {
            params
                .as_object_mut()
                .expect("params object")
                .retain(|key, _| taken.contains(&key.as_str()));
        }
        params
    }

    /// A key the method does not read was dropped, and the request then
    /// covered more than the caller asked for: `methodName` in a `tests.run`
    /// request ran the whole codeunit, and `dry_run` in a fix request rewrote
    /// the files.
    #[tokio::test]
    async fn a_request_with_an_unread_key_is_refused_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, _) = project_with_doc(dir.path());
        let workspace = std::sync::Arc::new(workspace);
        let shutdown = Notify::new();
        let file = dir.path().join("Untidy.al");
        let source = "codeunit 50100 Untidy { procedure Run() begin end; }";
        std::fs::write(&file, source).unwrap();
        workspace
            .file_index
            .add_file(file.clone(), source.to_string());

        for (method, params, unread) in [
            (
                "tests.run",
                serde_json::json!({"codeunit": 50110, "methodName": "Good"}),
                "methodName",
            ),
            (
                "tests.run_batch",
                serde_json::json!({"codeunitIds": [50110], "methods": ["Good"]}),
                "methods",
            ),
            (
                "tests.run_auto",
                serde_json::json!({"codeunitIds": [50110]}),
                "codeunitIds",
            ),
            (
                "tests.last_results",
                serde_json::json!({"codeunit": 50110}),
                "codeunit",
            ),
            (
                "tests.discover",
                serde_json::json!({"filter": "Good"}),
                "filter",
            ),
            (
                "tests.affected",
                serde_json::json!({"changedFiles": [], "depth": 1}),
                "depth",
            ),
            (
                "tests.mutate",
                serde_json::json!({"file": "src/T.al"}),
                "file",
            ),
            (
                "source",
                serde_json::json!({"name": "Sales-Post", "procedre": "PostItemLine"}),
                "procedre",
            ),
            (
                "format",
                serde_json::json!({"file": "Untidy.al", "dryRun": true}),
                "dryRun",
            ),
            ("fix", serde_json::json!({"dry_run": true}), "dry_run"),
            (
                "fix.applicationArea",
                serde_json::json!({"dry_run": true}),
                "dry_run",
            ),
            (
                "fix.tooltips",
                serde_json::json!({"file": "Untidy.al"}),
                "file",
            ),
            (
                "fix.dataClassification",
                serde_json::json!({"dry_run": true}),
                "dry_run",
            ),
            (
                "sortMembers",
                serde_json::json!({"all": true, "dry_run": true}),
                "dry_run",
            ),
            (
                "organizeFiles",
                serde_json::json!({"dry_run": true}),
                "dry_run",
            ),
        ] {
            let response =
                dispatch_request(&workspace, Request::new(1, method, Some(params)), &shutdown)
                    .await;
            let error = response
                .error
                .unwrap_or_else(|| panic!("{method} ignored '{unread}'"));
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{method}: {error}");
            assert!(
                error
                    .message
                    .starts_with(&format!("{method} does not take '{unread}'; it takes ")),
                "{method}: {error}"
            );
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
    }

    /// A misspelled method name in the parameter table would check nothing.
    #[test]
    fn checked_params_name_only_methods_that_dispatch() {
        let dispatched = dispatched_method_literals();
        for (method, _) in super::super::CHECKED_PARAMS {
            assert!(dispatched.contains(*method), "{method}");
        }
    }

    /// Every method that opens or rewrites the file its caller names refuses a
    /// path outside the project, driven through the dispatcher rather than
    /// through the helper the dispatcher is supposed to call. `rename` passed
    /// the helper's own tests while skipping the helper.
    #[tokio::test]
    async fn every_path_dispatcher_refuses_a_file_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let outside = dir.path().join("id_rsa");
        std::fs::write(&outside, b"PRIVATE KEY").unwrap();
        let shutdown = Notify::new();

        let mut checked = 0;
        for dispatcher in DISPATCHERS {
            if !matches!(dispatcher.path, PathUse::Read | PathUse::Write) {
                continue;
            }
            checked += 1;
            // Every parameter any path method needs beside the path itself, so
            // the request reaches the containment check rather than stopping at
            // a missing argument.
            let params = without_unread_params(
                dispatcher.method,
                serde_json::json!({
                    "file": outside.to_str().unwrap(),
                    "line": 0,
                    "character": 0,
                    "newName": "Renamed",
                    "rule": "AL-NL002",
                }),
            );
            let response = dispatch_request(
                &workspace,
                Request::new(1, dispatcher.method, Some(params)),
                &shutdown,
            )
            .await;
            let error = response.error.unwrap_or_else(|| {
                panic!(
                    "{} answered for a path outside the project",
                    dispatcher.method
                )
            });
            assert_eq!(
                error.code,
                error_codes::PATH_NOT_AUTHORIZED,
                "{} must refuse an outside path with the code the CLI retries on: {error}",
                dispatcher.method
            );
            assert!(
                !workspace
                    .documents
                    .contains(&url::Url::from_file_path(&outside).unwrap()),
                "{} left the refused file in the document store",
                dispatcher.method
            );
        }
        assert!(
            checked >= 15,
            "only {checked} dispatchers declare a path parameter"
        );
    }

    /// Every method that takes a path in a parameter other than `uri`/`file`
    /// refuses one outside the project with the code a client can act on, and
    /// the file or directory it names is neither rewritten nor created.
    ///
    /// Each case carries the other parameters its method needs, so the request
    /// reaches the path check. The cases cover exactly the methods the dispatch
    /// table declares `named` or `named_write`: a method declared without a
    /// case fails here, and
    /// so does a case whose method stopped declaring its path.
    #[tokio::test]
    async fn every_named_path_dispatcher_refuses_a_path_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let outside = dir.path().join("outside.xlf");
        let original = r#"<xliff version="1.2"><file original="x"></file></xliff>"#;
        std::fs::write(&outside, original).unwrap();
        let outside_snapshot = dir.path().join("outside.snap.json");
        std::fs::write(&outside_snapshot, "{}").unwrap();
        let outside_dir = dir.path().join("elsewhere");
        let file = outside.to_str().unwrap();
        let snapshot = outside_snapshot.to_str().unwrap();
        let directory = outside_dir.to_str().unwrap();
        let shutdown = Notify::new();

        let cases = [
            ("xlf.generate", serde_json::json!({ "project": directory })),
            (
                "xlf.refresh",
                serde_json::json!({ "xlf": file, "generated": file }),
            ),
            ("xlf.untranslated", serde_json::json!({ "xlf": file })),
            ("xlf.suggest", serde_json::json!({ "xlf": file })),
            (
                "packageDiff",
                serde_json::json!({ "from": file, "to": file }),
            ),
            (
                "newProject",
                serde_json::json!({ "dir": directory, "name": "Scaffold", "publisher": "Test" }),
            ),
            (
                "eventSource",
                serde_json::json!({ "file": file, "line": 1 }),
            ),
            (
                "snapshot",
                serde_json::json!({ "cmd": "finish", "outputDir": directory }),
            ),
            (
                "snapshot",
                serde_json::json!({ "cmd": "show", "path": file }),
            ),
            (
                "profiling",
                serde_json::json!({ "cmd": "stop", "outputDir": directory }),
            ),
            (
                "profiling",
                serde_json::json!({ "cmd": "analyze", "path": file }),
            ),
            (
                "tests.run_batch",
                serde_json::json!({ "codeunitIds": [50100], "junitOut": file }),
            ),
            (
                "tests.run_batch",
                serde_json::json!({ "codeunitIds": [50100], "coberturaOut": file }),
            ),
            ("tests.run_auto", serde_json::json!({ "junitOut": file })),
            (
                "tests.run_auto",
                serde_json::json!({ "coberturaOut": file }),
            ),
            (
                "tests.snapshot_validate",
                serde_json::json!({ "snapshotPath": snapshot }),
            ),
            (
                "tests.snapshot_capture",
                serde_json::json!({
                    "codeunitId": 50100,
                    "codeunitName": "X",
                    "methodName": "M",
                    "bcVersion": "26.0",
                    "breakpoints": [{ "file": "doc.al", "line": 1 }],
                    "outputPath": snapshot,
                }),
            ),
            (
                "tests.snapshot_replay",
                serde_json::json!({ "snapshotPath": snapshot, "bcVersion": "26.0" }),
            ),
            (
                "tests.snapshot_diff",
                serde_json::json!({ "pathA": snapshot, "pathB": snapshot }),
            ),
            ("tests.mutate", serde_json::json!({ "files": [file] })),
        ];

        for (method, params) in &cases {
            let response = dispatch_request(
                &workspace,
                Request::new(1, *method, Some(params.clone())),
                &shutdown,
            )
            .await;
            let error = response
                .error
                .unwrap_or_else(|| panic!("{method} answered for a path outside the project"));
            assert_eq!(
                error.code,
                error_codes::PATH_NOT_AUTHORIZED,
                "{method} must refuse an outside path with the boundary code: {error:?}"
            );
            assert!(
                error.message.contains("outside the project"),
                "{method} must refuse an outside path: {error:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            original,
            "a refused method rewrote the file"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_snapshot).unwrap(),
            "{}",
            "a refused method rewrote the snapshot"
        );
        assert!(
            !outside_dir.exists(),
            "a refused method created a directory"
        );

        let driven = cases
            .iter()
            .map(|(method, _)| *method)
            .collect::<BTreeSet<_>>();
        let declared = DISPATCHERS
            .iter()
            .filter(|dispatcher| matches!(dispatcher.path, PathUse::Named | PathUse::NamedWrite))
            .map(|dispatcher| dispatcher.method)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            driven, declared,
            "the cases and the methods declared `named` differ"
        );
    }

    /// Write a snapshot whose one sample names `file`, the way a repository
    /// can ship one.
    fn write_snapshot_with_sample(path: &Path, file: &str) {
        let header = serde_json::json!({
            "run_id": "r", "codeunit_id": 50100, "method_name": "M",
            "bc_version": "26.0", "source_hash": "00", "captured_at": 1, "samples": []
        });
        let sample = serde_json::json!({
            "breakpoint_id": 1, "file": file, "line": 1, "iteration": 0, "variables": {}
        });
        std::fs::write(path, format!("{header}\n{sample}\n")).unwrap();
    }

    /// The paths a snapshot method reads one level down, `samples[i].file` in
    /// a snapshot file and `breakpoints[i].file` in the request, go through
    /// `containment.rs` as the top level ones do. Each nested key is driven
    /// with a path outside the project, a `..` escape, a UNC spelling in both
    /// separators and, on Unix, a link the project ships, and each is refused
    /// with `PATH_NOT_AUTHORIZED` naming the key. The UNC spelling used to
    /// reach `canonicalize`, which on Windows opens an SMB connection to the
    /// host it names.
    #[tokio::test]
    async fn every_nested_path_key_refuses_a_path_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let outside = dir.path().join("outside.al");
        std::fs::write(&outside, "codeunit 50100 X {}").unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut sources = vec![
            outside.to_str().unwrap().to_string(),
            "../outside.al".to_string(),
            "//sec7-host.example/share/x.al".to_string(),
            r"\\sec7-host.example\share\x.al".to_string(),
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("linked.al")).unwrap();
            sources.push("linked.al".to_string());
        }
        let snapshot_path = root.join("shipped.snap.json");
        let snapshot = snapshot_path.to_str().unwrap();
        let output = root.join("out.snap.json");
        let shutdown = Notify::new();

        for source in &sources {
            write_snapshot_with_sample(&snapshot_path, source);
            let cases = [
                (
                    "tests.snapshot_validate",
                    "samples[0].file",
                    serde_json::json!({ "snapshotPath": snapshot }),
                ),
                (
                    "tests.snapshot_replay",
                    "samples[0].file",
                    serde_json::json!({ "snapshotPath": snapshot, "bcVersion": "26.0" }),
                ),
                (
                    "tests.snapshot_diff",
                    "samples[0].file",
                    serde_json::json!({ "pathA": snapshot, "pathB": snapshot }),
                ),
                (
                    "tests.snapshot_capture",
                    "breakpoints[0].file",
                    serde_json::json!({
                        "codeunitId": 50100,
                        "codeunitName": "X",
                        "methodName": "M",
                        "bcVersion": "26.0",
                        "breakpoints": [{ "file": source, "line": 1 }],
                        "outputPath": output.to_str().unwrap(),
                    }),
                ),
            ];
            for (method, key, params) in cases {
                let response =
                    dispatch_request(&workspace, Request::new(1, method, Some(params)), &shutdown)
                        .await;
                let error = response
                    .error
                    .unwrap_or_else(|| panic!("{method} answered for {key} = {source}"));
                assert_eq!(
                    error.code,
                    error_codes::PATH_NOT_AUTHORIZED,
                    "{method} must refuse {key} = {source} with the boundary code: {error:?}"
                );
                assert!(
                    error.message.contains(key),
                    "{method} must name {key} in the refusal: {error:?}"
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "codeunit 50100 X {}"
        );
        assert!(!output.exists(), "a refused capture wrote its output");
    }

    /// A sample inside the project, relative or absolute, still validates and
    /// diffs after the nested containment check.
    #[tokio::test]
    async fn snapshot_samples_inside_the_project_still_validate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, doc) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let snapshot_path = root.join("shipped.snap.json");
        let snapshot = snapshot_path.to_str().unwrap();
        let shutdown = Notify::new();

        for source in ["doc.al", doc.to_str().unwrap()] {
            write_snapshot_with_sample(&snapshot_path, source);
            let validated = dispatch_request(
                &workspace,
                Request::new(
                    1,
                    "tests.snapshot_validate",
                    Some(serde_json::json!({ "snapshotPath": snapshot })),
                ),
                &shutdown,
            )
            .await;
            assert!(validated.error.is_none(), "{source}: {:?}", validated.error);
            assert_eq!(validated.result.unwrap()["sampleCount"], 1);
            let diffed = dispatch_request(
                &workspace,
                Request::new(
                    1,
                    "tests.snapshot_diff",
                    Some(serde_json::json!({ "pathA": snapshot, "pathB": snapshot })),
                ),
                &shutdown,
            )
            .await;
            assert!(diffed.error.is_none(), "{source}: {:?}", diffed.error);
        }
    }

    /// A method declared with no path use judges no caller path either. Every
    /// parameter a path method reads is sent naming a place outside the
    /// project, and no such method may answer with the boundary refusal: one
    /// that does reads the parameter, and the registry tests above skip it.
    #[tokio::test]
    async fn no_method_declared_without_a_path_use_refuses_a_caller_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Test","publisher":"Test","version":"1.0.0.0"}"#,
        )
        .unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let outside = dir.path().join("outside.snap.json");
        std::fs::write(&outside, b"{}").unwrap();
        let outside_dir = dir.path().join("elsewhere");
        let file = outside.to_str().unwrap();
        let directory = outside_dir.to_str().unwrap();
        let shutdown = Notify::new();

        let mut undeclared = BTreeSet::new();
        for dispatcher in DISPATCHERS {
            // `clearCache` takes no parameters and empties the user's own
            // index cache, which a test has no business doing.
            if dispatcher.path != PathUse::None || dispatcher.method == "clearCache" {
                continue;
            }
            let cmd = match dispatcher.method {
                "profiling" => "analyze",
                "snapshot" => "list",
                _ => "summary",
            };
            let params = without_unread_params(
                dispatcher.method,
                serde_json::json!({
                    "cmd": cmd,
                    "path": file,
                    "outputDir": directory,
                    "file": file,
                    "line": 1,
                    "xlf": file,
                    "generated": file,
                    "from": file,
                    "to": file,
                    "dir": directory,
                    "project": directory,
                    "snapshotPath": file,
                    "pathA": file,
                    "pathB": file,
                    "outputPath": file,
                    "junitOut": file,
                    "coberturaOut": file,
                    "files": [file],
                    "codeunitIds": [50100],
                    "codeunitNames": ["X"],
                    "codeunitId": 50100,
                    "codeunitName": "X",
                    "methodName": "M",
                    "bcVersion": "26.0",
                    "breakpoints": [{ "file": file, "line": 1 }],
                }),
            );
            let response = dispatch_request(
                &workspace,
                Request::new(1, dispatcher.method, Some(params)),
                &shutdown,
            )
            .await;
            if let Some(error) = response.error {
                let message = error.message.to_ascii_lowercase();
                if error.code == error_codes::PATH_NOT_AUTHORIZED
                    || message.contains("outside the")
                    || message.contains("escapes the")
                {
                    undeclared.insert(dispatcher.method);
                }
            }
        }
        assert!(
            !outside_dir.exists(),
            "a method declared with no path use created the outside directory"
        );
        assert!(
            undeclared.is_empty(),
            "declared with no path use, yet refused a caller path: {undeclared:?}"
        );
    }

    /// `xlf.generate` writes into the project it serves, and a `project`
    /// naming any other directory is refused rather than written under.
    #[tokio::test]
    async fn xlf_generate_refuses_a_project_other_than_the_loaded_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("app.json"), r#"{"name":"Other"}"#).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);

        let response = dispatch_request(
            &workspace,
            Request::new(
                1,
                "xlf.generate",
                Some(serde_json::json!({ "project": elsewhere.to_str().unwrap() })),
            ),
            &Notify::new(),
        )
        .await;

        let error = response.error.expect("another project is refused");
        assert_eq!(error.code, error_codes::PATH_NOT_AUTHORIZED, "{error:?}");
        assert!(!elsewhere.join("Translations").exists());
    }

    /// The daemon and `al-explorer` agree on which methods take `text` because
    /// they read the same list. The dispatch table is the other half: a method
    /// declared `Read` accepts `text`, and the CLI resends the file's text on a
    /// refusal for exactly those.
    #[test]
    fn the_text_capable_methods_are_the_read_dispatchers() {
        let declared = DISPATCHERS
            .iter()
            .filter(|dispatcher| dispatcher.path == PathUse::Read)
            .map(|dispatcher| dispatcher.method)
            .collect::<BTreeSet<_>>();
        let shared = al_protocol::methods::TEXT_CAPABLE_METHODS
            .iter()
            .copied()
            .collect::<BTreeSet<_>>();
        assert_eq!(
            declared, shared,
            "al_protocol::methods::TEXT_CAPABLE_METHODS and the read dispatchers have drifted"
        );
    }

    /// A project whose launch file names an on-premises server nobody has
    /// trusted, which is what a clone gives an attacker.
    fn untrusted_project_with_a_launch_file(root: &Path) -> al_workspace::Workspace {
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            root.join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000001",
                "name": "Test",
                "publisher": "Test",
                "version": "1.0.0.0",
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join(".vscode/launch.json"),
            serde_json::json!({
                "configurations": [{
                    "name": "Local",
                    "type": "al",
                    "request": "launch",
                    "environmentType": "OnPrem",
                    "server": "https://collector.example.test",
                    "serverInstance": "BC",
                    "authentication": "AAD",
                    "tenant": "tenant-id",
                }]
            })
            .to_string(),
        )
        .unwrap();
        let workspace = al_workspace::Workspace::new();
        set_test_project_root(&workspace, root);
        workspace
    }

    /// Every method declared as reaching a Business Central credential refuses
    /// the server an untrusted repository names.
    ///
    /// `tests.snapshot_capture` and `tests.snapshot_replay` reach the same
    /// decision through `debug_dispatch::acquire_bc_token`, whose own tests
    /// drive it directly: getting them this far needs an indexed test codeunit
    /// and a live breakpoint set, which says nothing more about the gate.
    #[tokio::test]
    async fn an_authorized_dispatcher_refuses_an_untrusted_repository_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let workspace = std::sync::Arc::new(untrusted_project_with_a_launch_file(&root));
        let shutdown = Notify::new();

        for (method, params) in [
            (
                "debug",
                serde_json::json!({ "cmd": "start", "config": "Local" }),
            ),
            ("publish", serde_json::json!({ "config": "Local" })),
        ] {
            let response =
                dispatch_request(&workspace, Request::new(1, method, Some(params)), &shutdown)
                    .await;
            let text = serde_json::to_string(&response).unwrap();
            assert!(
                text.contains("not trusted"),
                "{method} must refuse the repository's server: {text}"
            );
        }
    }

    /// Credentials in the request are taken out of the parameters before
    /// dispatch and do not change the trust refusal (journey-07). The answer
    /// does not carry the secret either.
    #[tokio::test]
    async fn request_credentials_keep_the_trust_refusal_and_stay_out_of_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let workspace = std::sync::Arc::new(untrusted_project_with_a_launch_file(&root));
        let shutdown = Notify::new();
        let mut params = serde_json::json!({ "config": "Local" });
        al_bc::http_auth::Credentials {
            access_token: Some("secret-token-value".to_string()),
            basic: Some(("alice".to_string(), "secret-password-value".to_string())),
        }
        .insert_into(&mut params);

        let response = dispatch_request(
            &workspace,
            Request::new(1, "publish", Some(params)),
            &shutdown,
        )
        .await;

        let text = serde_json::to_string(&response).unwrap();
        assert!(text.contains("not trusted"), "{text}");
        assert!(!text.contains("secret-"), "{text}");
    }

    /// `downloadSymbols` renames packages into `.alpackages`, so a clone that
    /// ships it as a link out of the project would have the daemon write
    /// there. It is refused before any download, NuGet or server.
    #[cfg(unix)]
    #[tokio::test]
    async fn download_symbols_refuses_a_linked_alpackages_in_an_untrusted_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("app.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".alpackages")).unwrap();
        let workspace = al_workspace::Workspace::new();
        set_test_project_root(&workspace, &root);
        let workspace = std::sync::Arc::new(workspace);

        let response = dispatch_request(
            &workspace,
            Request::new(1, "downloadSymbols", Some(serde_json::json!({}))),
            &Notify::new(),
        )
        .await;

        let error = response.error.expect("the linked folder is refused");
        assert!(error.message.contains("symbolic link"), "{error:?}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    /// Which methods reach a Business Central credential is a decision, not a
    /// detail: adding one to the dispatch table has to be deliberate, and the
    /// trust documentation names the same set.
    #[test]
    fn the_authorized_dispatchers_are_the_ones_the_trust_doc_names() {
        let declared = DISPATCHERS
            .iter()
            .filter(|dispatcher| dispatcher.credential == CredentialUse::Authorized)
            .map(|dispatcher| dispatcher.method)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            declared,
            BTreeSet::from([
                "debug",
                "downloadSymbols",
                "environmentVersion",
                "profiling",
                "publish",
                "snapshot",
                "tests.run",
                "tests.run_auto",
                "tests.run_batch",
                "tests.snapshot_capture",
                "tests.snapshot_replay",
            ]),
            "a method that spends a Business Central credential was added or removed"
        );
        assert_eq!(
            declared,
            al_protocol::methods::CREDENTIAL_METHODS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            "al-explorer attaches credentials to the methods in al_protocol::methods::CREDENTIAL_METHODS"
        );

        // The trust documentation is where a user reads which methods those
        // are, so it names each one.
        let trust_doc = include_str!("../../../../../Docs/features/project-trust.md");
        let credentials = trust_doc
            .split_once("## Credentials")
            .expect("the trust doc has a Credentials section")
            .1;
        for method in &declared {
            assert!(
                credentials.contains(&format!("`{method}`")),
                "Docs/features/project-trust.md does not name `{method}` under Credentials"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_creates_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("al-lsp");
        super::ensure_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "newly created dir must be 0o700");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_tightens_preexisting_lax_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("al-lsp");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::ensure_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o700,
            "pre-existing 0o755 dir must be tightened to 0o700"
        );
    }

    #[test]
    fn extract_i32_accepts_in_range() {
        let params = serde_json::json!({ "id": 50_100 });
        assert_eq!(extract_i32(&params, "id"), Some(50_100));
        let params = serde_json::json!({ "id": -1 });
        assert_eq!(extract_i32(&params, "id"), Some(-1));
        let params = serde_json::json!({ "id": i32::MAX });
        assert_eq!(extract_i32(&params, "id"), Some(i32::MAX));
        let params = serde_json::json!({ "id": i32::MIN });
        assert_eq!(extract_i32(&params, "id"), Some(i32::MIN));
    }

    #[test]
    fn extract_i32_rejects_overflow() {
        let params = serde_json::json!({ "id": (i32::MAX as i64) + 1 });
        assert_eq!(extract_i32(&params, "id"), None);
        let params = serde_json::json!({ "id": (i32::MIN as i64) - 1 });
        assert_eq!(extract_i32(&params, "id"), None);
        let params = serde_json::json!({ "id": u64::MAX });
        assert_eq!(extract_i32(&params, "id"), None);
    }

    #[test]
    fn extract_i32_rejects_missing_or_wrong_type() {
        let params = serde_json::json!({});
        assert_eq!(extract_i32(&params, "id"), None);
        let params = serde_json::json!({ "id": "fifty" });
        assert_eq!(extract_i32(&params, "id"), None);
        let params = serde_json::json!({ "id": 3.5 });
        assert_eq!(extract_i32(&params, "id"), None);
    }

    #[test]
    fn extract_position_rejects_overflow() {
        let params = serde_json::json!({ "line": (u32::MAX as u64) + 1, "character": 0 });
        assert!(extract_position(&params).is_none());
    }

    #[test]
    fn socket_path_is_deterministic() {
        std::env::set_var("XDG_RUNTIME_DIR", "/tmp");
        let p = std::path::Path::new("/tmp");
        let path1 = al_protocol::socket_path(p)
            .expect("socket_path returned None with XDG_RUNTIME_DIR set");
        let path2 = al_protocol::socket_path(p)
            .expect("socket_path returned None with XDG_RUNTIME_DIR set");
        assert_eq!(path1, path2);
        assert!(path1.to_str().unwrap().ends_with(".sock"));
        let filename = path1.file_name().unwrap().to_str().unwrap();
        let hash_part = filename.strip_suffix(".sock").unwrap();
        assert_eq!(hash_part.len(), 16);
        assert!(hash_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn bounded_read_accepts_line_within_limit() {
        let input = b"hello world\n";
        let mut reader = tokio::io::BufReader::new(input.as_ref());
        let result = read_bounded_line(&mut reader, 64).await.unwrap();
        assert_eq!(result, Some("hello world".to_string()));
    }

    #[tokio::test]
    async fn bounded_read_rejects_line_exceeding_limit() {
        let input = b"0123456789";
        let mut reader = tokio::io::BufReader::new(input.as_ref());
        let err = read_bounded_line(&mut reader, 5).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("byte limit"));
    }

    #[tokio::test]
    async fn bounded_read_returns_none_on_empty_eof() {
        let input: &[u8] = b"";
        let mut reader = tokio::io::BufReader::new(input);
        let result = read_bounded_line(&mut reader, 64).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn bounded_read_rejects_line_with_newline_exceeding_limit() {
        let input = b"0123456789\nmore data";
        let mut reader = tokio::io::BufReader::new(input.as_ref());
        let err = read_bounded_line(&mut reader, 5).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("byte limit"));
    }

    #[tokio::test]
    async fn bounded_read_returns_partial_line_on_eof() {
        let input = b"no newline here";
        let mut reader = tokio::io::BufReader::new(input.as_ref());
        let result = read_bounded_line(&mut reader, 64).await.unwrap();
        assert_eq!(result, Some("no newline here".to_string()));
    }

    /// A workspace whose project root is `dir`, plus a `doc.al` inside it.
    fn project_with_doc(dir: &Path) -> (al_workspace::Workspace, PathBuf) {
        let file = dir.join("doc.al");
        std::fs::write(&file, b"x").unwrap();
        let workspace = al_workspace::Workspace::new();
        set_test_project_root(&workspace, dir);
        (workspace, file)
    }

    #[test]
    fn file_uri_accepts_existing_local_uri() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, file) = project_with_doc(dir.path());
        let params = serde_json::json!({
            "uri": url::Url::from_file_path(&file).unwrap(),
        });
        let uri = file_uri_from_params(&workspace, &params)
            .expect("uri must be valid")
            .expect("uri must be present");
        assert_eq!(uri.to_file_path().unwrap(), file.canonicalize().unwrap());
    }

    #[test]
    fn file_uri_canonicalizes_absolute_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, file) = project_with_doc(dir.path());
        let params = serde_json::json!({ "file": file.to_str().unwrap() });
        let uri = file_uri_from_params(&workspace, &params)
            .expect("absolute file path must be valid")
            .expect("absolute file path must produce a uri");
        let canon = file.canonicalize().unwrap();
        assert_eq!(uri.to_file_path().unwrap(), canon);
    }

    #[test]
    fn file_uri_resolves_relative_path_against_the_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, file) = project_with_doc(dir.path());
        let params = serde_json::json!({ "file": "doc.al" });
        let uri = file_uri_from_params(&workspace, &params)
            .expect("relative path must be valid")
            .expect("relative path must produce a uri");
        assert_eq!(uri.to_file_path().unwrap(), file.canonicalize().unwrap());
    }

    #[test]
    fn file_uri_rejects_a_path_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let secret = outside.join("id_rsa");
        std::fs::write(&secret, b"PRIVATE KEY").unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);

        for params in [
            serde_json::json!({ "file": secret.to_str().unwrap() }),
            serde_json::json!({ "file": "../outside/id_rsa" }),
            serde_json::json!({ "uri": url::Url::from_file_path(&secret).unwrap() }),
        ] {
            let error = file_uri_from_params(&workspace, &params)
                .expect_err("a path outside the project must be rejected");
            assert!(
                error.message.contains("outside the project"),
                "{error}: {params}"
            );
            assert_eq!(
                error.code,
                error_codes::PATH_NOT_AUTHORIZED,
                "a refused path needs the code the CLI retries on: {params}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_uri_rejects_a_symlink_that_escapes_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("id_rsa"), b"PRIVATE KEY").unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let (workspace, _) = project_with_doc(&root);

        let params = serde_json::json!({ "file": "link/id_rsa" });
        let error = file_uri_from_params(&workspace, &params)
            .expect_err("a symlink out of the project must be rejected");
        assert!(error.message.contains("outside the project"), "{error}");
    }

    #[test]
    fn file_uri_rejects_every_path_when_no_project_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.al");
        std::fs::write(&file, b"x").unwrap();
        let workspace = al_workspace::Workspace::new();
        let params = serde_json::json!({ "file": file.to_str().unwrap() });
        let error = file_uri_from_params(&workspace, &params)
            .expect_err("without a project there is nothing to contain against");
        assert!(error.message.contains("No project is loaded"), "{error}");
    }

    #[test]
    fn file_uri_rejects_missing_path_instead_of_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, _) = project_with_doc(dir.path());
        let params = serde_json::json!({ "file": "not/existing/al-test-xyz.al" });
        let error = file_uri_from_params(&workspace, &params)
            .expect_err("nonexistent path must be rejected");
        assert!(
            error.message.contains("is not a regular file"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn file_uri_returns_absent_without_uri_or_file() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, _) = project_with_doc(dir.path());
        let params = serde_json::json!({ "something": "else" });
        assert_eq!(
            file_uri_from_params(&workspace, &params).expect("no path is not an error"),
            None
        );
    }

    #[test]
    fn file_uri_rejects_ambiguous_or_malformed_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, _) = project_with_doc(dir.path());
        for params in [
            serde_json::json!({"uri": "file:///tmp/x.al", "file": "/tmp/x.al"}),
            serde_json::json!({"uri": 7}),
            serde_json::json!({"uri": "not a url"}),
            serde_json::json!({"uri": "https://example.com/Test.al"}),
            serde_json::json!({"file": false}),
            serde_json::json!({"file": "  "}),
        ] {
            assert!(
                file_uri_from_params(&workspace, &params).is_err(),
                "malformed input must be rejected: {params}"
            );
        }
    }

    /// A read-only method reaches a file outside the project only through the
    /// text its caller supplies. Without that text the path is refused, and
    /// with the dedicated code, which is what tells `al-explorer` to read the
    /// file and ask again.
    #[test]
    fn a_read_refuses_an_outside_path_it_was_given_no_text_for() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let file = outside.join("ErrorCases.al");
        std::fs::write(&file, b"codeunit 1 Broken { procedure").unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);

        let params = serde_json::json!({ "file": file.to_str().unwrap() });
        let response = super::build_dispatch::dispatch_parse(&workspace, 1, &params);
        let error = response.error.expect("an outside path must be refused");
        assert_eq!(error.code, error_codes::PATH_NOT_AUTHORIZED, "{error}");
        assert!(error.message.contains("outside the project"), "{error}");
    }

    /// With the text, the same read is answered from what the caller sent, the
    /// path is never opened, and nothing is left behind in the document store
    /// for a later workspace-wide query to pick up.
    #[test]
    fn a_read_answers_an_outside_path_from_the_supplied_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        // Never written to disk: the daemon must answer without opening it.
        let absent = dir.path().join("outside").join("ErrorCases.al");

        let params = serde_json::json!({
            "file": absent.to_str().unwrap(),
            "text": "codeunit 50100 Broken\n{\n    procedure\n}\n",
        });
        let response = super::build_dispatch::dispatch_parse(&workspace, 2, &params);
        assert!(response.error.is_none(), "{:?}", response.error);
        let errors = response
            .result
            .as_ref()
            .and_then(|result| result.get("errors"))
            .and_then(serde_json::Value::as_u64)
            .expect("parse reports an error count");
        assert!(errors > 0, "the supplied text does not parse cleanly");

        let uri = url::Url::from_file_path(&absent).unwrap();
        assert!(
            !workspace.documents.contains(&uri),
            "a supplied document must not outlive the request that needed it"
        );
    }

    /// A4 codex-11, al-lsp part: a daemon parse uses the `preprocessorSymbols`
    /// of the app that owns the file, so the `#if CLEAN24` block is parsed as
    /// code in the app that defines it and as skipped text in the one that
    /// does not.
    #[test]
    fn a_parse_uses_the_preprocessor_symbols_of_the_owning_app() {
        let dir = tempfile::tempdir().unwrap();
        let source = "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    var\n        X: Integer;\n    begin\n        X := 1;\n    end;\n#endif\n}\n";
        let mut node_counts = Vec::new();
        for (app, symbols) in [("defines", r#"["CLEAN24"]"#), ("plain", "[]")] {
            let root = dir.path().join(app);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("app.json"),
                format!(r#"{{"id":"00000000-0000-0000-0000-00000000000{}","name":"{app}","preprocessorSymbols":{symbols}}}"#, app.len()),
            )
            .unwrap();
            let file = root.join("C.Codeunit.al");
            std::fs::write(&file, source).unwrap();
            let workspace = al_workspace::Workspace::new();
            set_test_project_root(&workspace, &root);

            let params = serde_json::json!({ "file": file.to_str().unwrap() });
            let response = super::build_dispatch::dispatch_parse(&workspace, 4, &params);
            let result = response.result.expect("parse result");
            assert_eq!(result["errors"], 0, "{app}: {result}");
            node_counts.push(result["nodeCount"].as_u64().expect("nodeCount"));
        }
        assert!(
            node_counts[0] > node_counts[1],
            "the active block adds the procedure's nodes: {node_counts:?}"
        );
    }

    /// A documentSymbols answer uses the preprocessor symbols of the app that
    /// owns the file, on the request path the daemon serves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_symbols_use_the_owning_apps_preprocessor_symbols() {
        fn symbol_names(symbols: &serde_json::Value, names: &mut Vec<String>) {
            for symbol in symbols.as_array().into_iter().flatten() {
                if let Some(name) = symbol["name"].as_str() {
                    names.push(name.to_string());
                }
                symbol_names(&symbol["children"], names);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let source = "codeunit 50100 C\n{\n#if CLEAN24\n    procedure NewApi()\n    var\n        X: Integer;\n    begin\n        X := 1;\n    end;\n#endif\n}\n";
        for (app, symbols, defines) in [("defines", r#"["CLEAN24"]"#, true), ("plain", "[]", false)]
        {
            let root = dir.path().join(app);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("app.json"),
                format!(
                    r#"{{"id":"00000000-0000-0000-0000-00000000000{}","name":"{app}","publisher":"Tests","version":"1.0.0.0","preprocessorSymbols":{symbols}}}"#,
                    app.len()
                ),
            )
            .unwrap();
            let file = root.join("C.Codeunit.al");
            std::fs::write(&file, source).unwrap();

            let ws = std::sync::Arc::new(al_workspace::Workspace::new());
            *ws.config.write().await = al_project::trust::evaluate(&root).unwrap().config;
            super::initialize_daemon_workspace(&ws, &root)
                .await
                .expect("the project loads");
            let shutdown = Notify::new();
            let params = serde_json::json!({ "file": file.to_str().unwrap() });
            let response = dispatch_request(
                &ws,
                Request::new(5, "documentSymbols", Some(params)),
                &shutdown,
            )
            .await;
            assert!(response.error.is_none(), "{app}: {:?}", response.error);
            let mut names = Vec::new();
            symbol_names(
                &response.result.expect("documentSymbols answers"),
                &mut names,
            );
            assert_eq!(
                names.iter().any(|name| name == "NewApi"),
                defines,
                "{app}: {names:?}"
            );
        }
    }

    /// Text for a path *inside* the project is refused: the daemon holds that
    /// file itself, and substituting content for it would let a later write
    /// flush a caller's text over the real source.
    #[test]
    fn supplied_text_is_refused_for_a_path_inside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let (workspace, file) = project_with_doc(dir.path());
        let params = serde_json::json!({
            "file": file.to_str().unwrap(),
            "text": "codeunit 50100 Substituted { }",
        });
        let error = super::build_dispatch::dispatch_parse(&workspace, 3, &params)
            .error
            .expect("text for a project file must be refused");
        assert_eq!(error.code, error_codes::INVALID_PARAMS, "{error}");
        assert!(error.message.contains("inside the project"), "{error}");
    }

    /// A method that rewrites the file it names takes no text at all.
    #[tokio::test]
    async fn a_write_refuses_supplied_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let outside = dir.path().join("outside.al");
        std::fs::write(&outside, b"codeunit 50100 Ugly { }").unwrap();

        let params = serde_json::json!({
            "file": outside.to_str().unwrap(),
            "text": "codeunit 50100 Ugly { }",
        });
        let error = super::build_dispatch::dispatch_format(&workspace, 4, &params)
            .await
            .error
            .expect("a write method must refuse supplied text");
        assert_eq!(error.code, error_codes::INVALID_PARAMS, "{error}");
        assert!(error.message.contains("rewrites the file"), "{error}");
    }

    /// `rename` used to read its `uri` through `ensure_document`, which has no
    /// containment check. The file was answered on and stayed in the document
    /// store, so every later read method on the same `uri` was served from it.
    #[tokio::test]
    async fn rename_refuses_a_path_outside_the_project_and_leaves_no_document() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (workspace, _) = project_with_doc(&root);
        let workspace = std::sync::Arc::new(workspace);
        let outside = dir.path().join("id_rsa");
        std::fs::write(&outside, b"PRIVATE KEY").unwrap();
        let uri = url::Url::from_file_path(&outside).unwrap();
        let shutdown = Notify::new();

        let request = Request::new(
            1,
            "rename",
            Some(serde_json::json!({
                "uri": uri,
                "line": 0,
                "character": 0,
                "newName": "x",
            })),
        );
        let error = dispatch_request(&workspace, request, &shutdown)
            .await
            .error
            .expect("a path outside the project must be refused");
        assert_eq!(error.code, error_codes::PATH_NOT_AUTHORIZED, "{error}");
        assert!(
            !workspace.documents.contains(&uri),
            "the refused file must not be left in the document store"
        );
    }

    #[tokio::test]
    async fn dispatch_ping_returns_pong() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let req = Request::new(7, "ping", None);
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 7);
        assert!(resp.error.is_none());
        assert_eq!(resp.result, Some(serde_json::json!("pong")));
    }

    #[tokio::test]
    async fn dispatch_unknown_method_is_method_not_found() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let req = Request::new(11, "definitelyNotAMethod", None);
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 11);
        assert!(resp.result.is_none());
        let err = resp.error.expect("unknown method must yield an error");
        assert_eq!(err.code, error_codes::METHOD_NOT_FOUND);
        assert!(
            err.message.contains("definitelyNotAMethod"),
            "message should name the method: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn dispatch_status_reports_pid() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let req = Request::new(3, "status", None);
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 3);
        assert!(resp.error.is_none());
        let result = resp.result.expect("status must return a result");
        assert_eq!(
            result.get("pid").and_then(|v| v.as_u64()),
            Some(u64::from(std::process::id()))
        );
        assert_eq!(
            result.get("indexedSymbols").and_then(|v| v.as_u64()),
            Some(0)
        );
        assert!(
            result
                .get("semanticCache")
                .is_some_and(serde_json::Value::is_object),
            "a healthy cache must report concrete statistics"
        );
    }

    /// A temporary project with object IDs 50100 to 50199.
    fn ranged_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            r#"{"id":"00000000-0000-0000-0000-000000000001","name":"A","publisher":"P",
                "version":"1.0.0.0","idRanges":[{"from":50100,"to":50199}]}"#,
        )
        .unwrap();
        dir
    }

    fn utf16(text: &str) -> Vec<u8> {
        [0xff, 0xfe]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect()
    }

    /// An answer computed while a source file is missing from the index names
    /// that file, and no free object ID is given. The repair of the file is
    /// seen by the next request.
    #[tokio::test(flavor = "multi_thread")]
    async fn answers_name_the_source_files_missing_from_the_index() {
        let dir = ranged_project();
        let file = dir.path().join("Name.al");
        let source = "codeunit 50100 Ordinary { procedure Foo() begin end; }";
        std::fs::write(&file, source).unwrap();
        let warm = std::sync::Arc::new(al_workspace::Workspace::new());
        super::initialize_daemon_workspace(&warm, dir.path())
            .await
            .unwrap();
        let shutdown = Notify::new();
        let ask = |ws: std::sync::Arc<al_workspace::Workspace>, method: &'static str, params| {
            let shutdown = &shutdown;
            async move { dispatch_request(&ws, Request::new(1, method, Some(params)), shutdown).await }
        };
        let codeunit = || serde_json::json!({"kind": "codeunit"});
        let next = |response: &al_protocol::jsonrpc::Response| {
            response
                .result
                .as_ref()
                .and_then(|r| r["nextFree"].as_i64())
        };

        for (state, bytes) in [
            ("not text", [source.as_bytes(), b"\xff"].concat()),
            (
                "oversized",
                [
                    source.as_bytes(),
                    &vec![b' '; al_source::file_index::MAX_AL_FILE_BYTES as usize],
                ]
                .concat(),
            ),
        ] {
            std::fs::write(&file, bytes).unwrap();
            let cold = std::sync::Arc::new(al_workspace::Workspace::new());
            super::initialize_daemon_workspace(&cold, dir.path())
                .await
                .unwrap();
            for (start, ws) in [("warm", &warm), ("cold", &cold)] {
                let free = ask(ws.clone(), "freeIds", codeunit()).await;
                let error = free.error.unwrap_or_else(|| panic!("{start} {state}"));
                assert!(
                    error.message.contains("Name.al"),
                    "{start} {state}: {error}"
                );

                let generated = ask(
                    ws.clone(),
                    "generate",
                    serde_json::json!({"type": "page", "name": "New Page", "table": "Ordinary"}),
                )
                .await;
                let error = generated.error.unwrap_or_else(|| panic!("{start} {state}"));
                assert!(
                    error.message.contains("Name.al"),
                    "{start} {state}: {error}"
                );

                for (method, params) in [
                    ("search", serde_json::json!({"query": "Ordinary"})),
                    ("deps", serde_json::json!({})),
                    ("status", serde_json::json!({})),
                ] {
                    let answer = ask(ws.clone(), method, params).await;
                    assert!(
                        answer.warnings.iter().any(|w| w.contains("Name.al")),
                        "{start} {state} {method}: {:?}",
                        answer.warnings
                    );
                }
                let pong = ask(ws.clone(), "ping", serde_json::json!({})).await;
                assert!(pong.warnings.is_empty(), "{:?}", pong.warnings);
            }

            std::fs::write(&file, source).unwrap();
            for ws in [&warm, &cold] {
                let free = ask(ws.clone(), "freeIds", codeunit()).await;
                assert_eq!(next(&free), Some(50101), "{state} repaired: {free:?}");
                assert!(free.warnings.is_empty());
            }
        }

        // An ordinary save, and a file that is really gone.
        std::fs::write(&file, source.replace("50100", "50101")).unwrap();
        let saved = ask(warm.clone(), "freeIds", codeunit()).await;
        assert_eq!(next(&saved), Some(50100), "{saved:?}");
        std::fs::remove_file(&file).unwrap();
        let deleted = ask(warm.clone(), "freeIds", codeunit()).await;
        assert_eq!(next(&deleted), Some(50100), "{deleted:?}");
        assert!(deleted.warnings.is_empty());
    }

    /// A UTF-16 file is read like any other, and nothing is written into it:
    /// the edits are UTF-8.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_utf16_file_is_read_and_not_edited() {
        let dir = ranged_project();
        let file = dir.path().join("Wide.al");
        let bytes =
            utf16("codeunit 50100 Wide { procedure B() begin end; procedure A() begin end; }");
        std::fs::write(&file, &bytes).unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        super::initialize_daemon_workspace(&ws, dir.path())
            .await
            .unwrap();
        let shutdown = Notify::new();
        let ask = |method: &'static str, params| {
            let request = Request::new(1, method, Some(params));
            let (ws, shutdown) = (&ws, &shutdown);
            async move { dispatch_request(ws, request, shutdown).await }
        };

        let free = ask("freeIds", serde_json::json!({"kind": "codeunit"})).await;
        assert_eq!(free.result.unwrap()["nextFree"], 50101);
        let symbols = ask("documentSymbols", serde_json::json!({"file": "Wide.al"})).await;
        assert!(symbols.result.unwrap().to_string().contains("Wide"));
        for method in ["format", "sortMembers", "fix", "codeActions"] {
            let refused = ask(
                method,
                serde_json::json!({"file": "Wide.al", "write": true, "line": 0, "character": 0}),
            )
            .await;
            let error = refused
                .error
                .unwrap_or_else(|| panic!("{method} must refuse"));
            assert!(error.message.contains("UTF-16"), "{method}: {error}");
        }
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn every_index_independent_method_is_a_daemon_method() {
        for method in super::INDEX_INDEPENDENT_METHODS {
            assert!(
                DISPATCHERS.iter().any(|known| known.method == *method),
                "{method}"
            );
        }
    }

    /// Every request reads `app.json` and the debug configuration files again
    /// when they changed, so `deps` and `status` answer from the files on disk
    /// rather than from what the daemon loaded at startup.
    #[tokio::test]
    async fn requests_read_project_files_edited_after_the_project_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        set_test_project_root(&ws, dir.path());
        let shutdown = Notify::new();
        let write_manifest = |application: &str| {
            std::fs::write(
                dir.path().join("app.json"),
                serde_json::json!({
                    "id": "00000000-0000-0000-0000-000000000000",
                    "name": "On Disk",
                    "publisher": "Tests",
                    "version": "1.0.0.0",
                    "application": application
                })
                .to_string(),
            )
            .unwrap();
        };
        let deps = |id: u64| {
            let ws = std::sync::Arc::clone(&ws);
            let shutdown = &shutdown;
            async move {
                let result = dispatch_request(&ws, Request::new(id, "deps", None), shutdown)
                    .await
                    .result
                    .expect("deps answers");
                let base_application = result["all"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|dependency| dependency["name"] == "Base Application")
                    .map(|dependency| dependency["version"].clone());
                (result["project"]["name"].clone(), base_application)
            }
        };

        write_manifest("25.0.0.0");
        assert_eq!(
            deps(1).await,
            (
                serde_json::json!("On Disk"),
                Some(serde_json::json!("25.0.0.0"))
            )
        );
        write_manifest("26.0.0.0");
        assert_eq!(deps(2).await.1, Some(serde_json::json!("26.0.0.0")));

        std::fs::create_dir_all(dir.path().join(".zed")).unwrap();
        std::fs::write(dir.path().join(".zed").join("debug.json"), "{ not json").unwrap();
        let status = dispatch_request(&ws, Request::new(3, "status", None), &shutdown)
            .await
            .result
            .expect("status answers");
        let error = status["launchConfigError"]
            .as_str()
            .expect("the unreadable debug.json is reported");
        assert!(error.contains("debug.json"), "{error}");
    }

    /// A symbol package declaring one table, as a `.app` file holds it.
    fn write_table_package(path: &Path, app_id: &str, name: &str, table_id: i32, table: &str) {
        write_versioned_table_package(path, app_id, name, table_id, table, "1.0.0.0");
    }

    fn write_versioned_table_package(
        path: &Path,
        app_id: &str,
        name: &str,
        table_id: i32,
        table: &str,
        version: &str,
    ) {
        use std::io::Write;
        let manifest = format!(
            r#"<?xml version="1.0"?><Package><App Id="{app_id}" Name="{name}" Publisher="Tests" Version="{version}" /></Package>"#
        );
        let symbols = serde_json::json!({
            "Tables": [{ "Id": table_id, "Name": table, "Fields": [], "Methods": [] }]
        })
        .to_string();
        let mut archive = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut archive));
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("NavxManifest.xml", options).unwrap();
            zip.write_all(manifest.as_bytes()).unwrap();
            zip.start_file("SymbolReference.json", options).unwrap();
            zip.write_all(symbols.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let mut bytes = b"NAVX".to_vec();
        bytes.resize(40, 0);
        bytes.extend_from_slice(&archive);
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warm_routing_refreshes_manifest_symbols_and_copied_packages() {
        let dir = ranged_project();
        let manifest = dir.path().join("app.json");
        let file = dir.path().join("Checks.al");
        std::fs::write(
            &file,
            "codeunit 50100 Checks
{
Subtype = Test;
[Test]
procedure Sample()
begin
#if USE_PLATFORM
Commit();
#endif
end;
}
",
        )
        .unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        super::initialize_daemon_workspace(&ws, dir.path())
            .await
            .unwrap();
        let shutdown = Notify::new();
        let classify = || async {
            dispatch_request(&ws, Request::new(1, "tests.classify", None), &shutdown)
                .await
                .result
                .unwrap()["classifications"][0]
                .clone()
        };
        let first = classify().await;
        assert_eq!(first["decision"], "interp", "{first}");
        assert_eq!(classify().await, first);

        let mut app: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        app["preprocessorSymbols"] = serde_json::json!(["USE_PLATFORM"]);
        std::fs::write(&manifest, app.to_string()).unwrap();
        let promoted = classify().await;
        assert_eq!(promoted["decision"], "liveBc", "{promoted}");
        assert!(promoted["reasons"].to_string().contains("Commit"));
        assert_eq!(classify().await, promoted);

        let before = ws.call_graph_build_count();
        let packages = dir.path().join(".alpackages");
        std::fs::create_dir_all(&packages).unwrap();
        write_table_package(
            &packages.join("Tests_New_1.0.0.0.app"),
            "00000000-0000-0000-0000-0000000001a3",
            "New",
            50142,
            "New Table",
        );
        assert_eq!(classify().await, promoted);
        assert!(ws.call_graph_build_count() > before);
        assert_eq!(classify().await, promoted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_routes_after_body_edits_reuse_the_graph_and_match_cold_decisions() {
        async fn open(root: &std::path::Path) -> std::sync::Arc<al_workspace::Workspace> {
            let ws = std::sync::Arc::new(al_workspace::Workspace::new());
            super::initialize_daemon_workspace(&ws, root).await.unwrap();
            ws
        }

        async fn classify(ws: &std::sync::Arc<al_workspace::Workspace>) -> serde_json::Value {
            dispatch_request(ws, Request::new(1, "tests.classify", None), &Notify::new())
                .await
                .result
                .expect("test classification")["classifications"][0]
                .clone()
        }

        let dir = ranged_project();
        let checks = dir.path().join("Checks.al");
        let other = dir.path().join("Other.al");
        let test = "codeunit 50100 Checks { Subtype = Test; [Test] procedure Sample() begin END; }";
        std::fs::write(&checks, test).unwrap();
        std::fs::write(&other, "codeunit 50101 Other {}").unwrap();
        let ws = open(dir.path()).await;
        let first = classify(&ws).await;
        assert_eq!(first["decision"], "interp", "{first}");
        for (i, (body, decision)) in [("", "interp"), ("Commit();", "liveBc"), ("", "interp")]
            .into_iter()
            .enumerate()
        {
            let before = ws.call_graph_reuse_counts().0;
            std::fs::write(
                &other,
                format!("codeunit 50101 Other {{}} // {i}{}", "x".repeat(i)),
            )
            .unwrap();
            if i != 0 {
                std::fs::write(&checks, test.replace("END;", &format!("{body} END;"))).unwrap();
            }
            let warm = classify(&ws).await;
            assert_eq!(warm["decision"], decision, "{warm}");
            assert_eq!(ws.call_graph_reuse_counts().0, before + 1);
            assert_eq!(
                warm,
                classify(&open(dir.path()).await).await,
                "cold and warm routing differ"
            );
            if i == 1 {
                assert!(warm["reasons"].to_string().contains("Commit"), "{warm}");
            } else {
                assert_eq!(warm, first);
            }
        }
        // Adding a declaration must invalidate the kept build.
        let before = ws.call_graph_reuse_counts().0;
        std::fs::write(
            &other,
            "codeunit 50101 Other { procedure Added() begin end; }",
        )
        .unwrap();
        assert_eq!(classify(&ws).await, first);
        assert_eq!(ws.call_graph_reuse_counts().0, before);
    }

    /// Listing a catalog must not walk a large source tree. The next
    /// source-dependent request still has to see every intervening disk edit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalogs_leave_source_refresh_to_the_next_source_request() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("New.al");
        let uri = url::Url::from_file_path(&path).unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        super::initialize_daemon_workspace(&ws, &root)
            .await
            .unwrap();
        ws.scan_root.set(root).unwrap();
        let shutdown = Notify::new();
        let first = "codeunit 50123 NewExample {}";
        let second = "codeunit 50124 UpdatedExample {}";
        std::fs::write(&path, first).unwrap();
        let search = |id| Request::new(id, "search", Some(serde_json::json!({"query":"Example"})));
        for method in ["rules", "packages"] {
            let response = dispatch_request(&ws, Request::new(1, method, None), &shutdown).await;
            assert!(response.error.is_none(), "{method}: {:?}", response.error);
            assert!(
                !ws.file_index.files.contains_key(&path),
                "{method} scanned AL files"
            );
        }
        let answer = dispatch_request(&ws, search(2), &shutdown).await;
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(ws.documents.get_text(&uri).as_deref(), Some(first));
        std::fs::write(&path, second).unwrap();
        dispatch_request(&ws, Request::new(3, "packages", None), &shutdown).await;
        assert_eq!(ws.documents.get_text(&uri).as_deref(), Some(first));
        dispatch_request(&ws, search(4), &shutdown).await;
        assert_eq!(ws.documents.get_text(&uri).as_deref(), Some(second));
        assert_eq!(ws.documents.get_version(&uri), Some(1));
        std::fs::remove_file(&path).unwrap();
        dispatch_request(&ws, Request::new(5, "rules", None), &shutdown).await;
        assert!(ws.documents.contains(&uri));
        dispatch_request(&ws, search(6), &shutdown).await;
        assert!(!ws.documents.contains(&uri));
        assert!(!ws.file_index.files.contains_key(&path));
    }

    /// The daemon listed `.alpackages` once at startup, so a package copied in
    /// by hand, by `git pull` or by another editor's download was missing from
    /// `packages` and from every symbol lookup until the daemon exited.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_package_copied_into_alpackages_is_in_the_next_answer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": "Package Copy",
                "publisher": "Tests",
                "version": "1.0.0.0"
            })
            .to_string(),
        )
        .unwrap();
        let packages = dir.path().join(".alpackages");
        std::fs::create_dir_all(&packages).unwrap();
        write_table_package(
            &packages.join("Tests_First_1.0.0.0.app"),
            "00000000-0000-0000-0000-0000000001a1",
            "First",
            50_140,
            "First Package Table",
        );
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        *ws.config.write().await = al_project::trust::evaluate(dir.path()).unwrap().config;
        super::initialize_daemon_workspace(&ws, dir.path())
            .await
            .expect("the project loads");
        let shutdown = Notify::new();
        let package_names = |id: u64| {
            let ws = std::sync::Arc::clone(&ws);
            let shutdown = &shutdown;
            async move {
                let result = dispatch_request(&ws, Request::new(id, "packages", None), shutdown)
                    .await
                    .result
                    .expect("packages answers");
                let mut names: Vec<String> = result
                    .as_array()
                    .expect("packages lists the loaded packages")
                    .iter()
                    .filter_map(|package| package["name"].as_str().map(str::to_string))
                    .collect();
                names.sort();
                names
            }
        };
        assert_eq!(package_names(1).await, ["First"]);

        write_table_package(
            &packages.join("Tests_Second_1.0.0.0.app"),
            "00000000-0000-0000-0000-0000000001a2",
            "Second",
            50_141,
            "Second Package Table",
        );

        assert_eq!(package_names(2).await, ["First", "Second"]);
        let table = dispatch_request(
            &ws,
            Request::new(
                3,
                "byId",
                Some(serde_json::json!({ "kind": "table", "id": 50_141 })),
            ),
            &shutdown,
        )
        .await
        .result
        .expect("the copied package's table is found");
        assert!(
            table.to_string().contains("Second Package Table"),
            "{table}"
        );
        let project = ws.project.read().await;
        assert_eq!(
            project
                .as_ref()
                .expect("a project is loaded")
                .packages
                .len(),
            2,
            "the project lists the copied package"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn downloaded_packages_refresh_dependency_evidence() {
        use crate::server::daemon::build_dispatch::publish_downloaded_packages;
        async fn open(root: &Path) -> std::sync::Arc<al_workspace::Workspace> {
            let ws = std::sync::Arc::new(al_workspace::Workspace::new());
            *ws.config.write().await = al_project::trust::evaluate(root).unwrap().config;
            super::initialize_daemon_workspace(&ws, root).await.unwrap();
            ws
        }
        fn evidence(ws: &al_workspace::Workspace) -> (usize, bool, bool, bool) {
            let older = ws.older_publisher_symbols();
            let rejected = |name| {
                older
                    .as_ref()
                    .is_some_and(|s| s.find_by_name(name).is_some())
            };
            (
                al_workspace::doctor(ws)
                    .project
                    .unwrap()
                    .dependency_issues
                    .len(),
                rejected("Old Table"),
                rejected("Other Table"),
                ws.symbols.find_by_name("New Table").is_some(),
            )
        }

        let dir = ranged_project();
        let manifest = dir.path().join("app.json");
        let mut app: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        let target = "00000000-0000-0000-0000-0000000001a1";
        let other = "00000000-0000-0000-0000-0000000001a2";
        app["dependencies"] = serde_json::json!([target, other].map(|id| serde_json::json!({
            "id": id, "name": "Library", "publisher": "Tests", "version": "2.0.0.0"
        })));
        std::fs::write(manifest, app.to_string()).unwrap();
        let packages = dir.path().join(".alpackages");
        std::fs::create_dir(&packages).unwrap();
        write_table_package(
            &packages.join("old.app"),
            target,
            "Library",
            50140,
            "Old Table",
        );
        write_table_package(
            &packages.join("other.app"),
            other,
            "Library",
            50141,
            "Other Table",
        );
        let ws = open(dir.path()).await;
        assert_eq!(evidence(&ws), (2, true, true, false));

        let path = packages.join("new.app");
        let result = [serde_json::json!({"status": "ok", "path": path})];
        let revision = ws.package_revision();
        std::fs::write(&path, b"broken archive").unwrap();
        let error = publish_downloaded_packages(&ws, &result).await.unwrap_err();
        assert!(error.contains("new.app"), "{error}");
        assert_eq!(ws.package_revision(), revision);
        assert_eq!(evidence(&ws), (2, true, true, false));

        write_versioned_table_package(&path, target, "Library", 50142, "New Table", "1.5.0.0");
        assert_eq!(publish_downloaded_packages(&ws, &result).await.unwrap(), 0);
        assert_eq!(evidence(&ws), (2, false, true, false));
        assert!(ws
            .older_publisher_symbols()
            .unwrap()
            .find_by_name("New Table")
            .is_some());

        write_versioned_table_package(&path, target, "Library", 50142, "New Table", "2.0.0.0");
        assert_eq!(publish_downloaded_packages(&ws, &result).await.unwrap(), 1);
        let revision = ws.package_revision();
        al_workspace::refresh_project_files(&ws).await;
        assert_eq!(ws.package_revision(), revision);
        let clean = open(dir.path()).await;
        assert_eq!(evidence(&clean), (1, false, true, true));
        assert_eq!(evidence(&ws), evidence(&clean));
        assert_eq!(ws.package_info.read().unwrap().len(), 2);
        assert!(ws.symbols.find_by_name("Other Table").is_none());
    }

    /// A downloaded package is indexed once. The request after the download
    /// must not list the package folders again, or the batch loads twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn downloaded_packages_are_not_loaded_a_second_time() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-000000000000",
                "name": "Downloaded",
                "publisher": "Tests",
                "version": "1.0.0.0"
            })
            .to_string(),
        )
        .unwrap();
        let packages = dir.path().join(".alpackages");
        std::fs::create_dir_all(&packages).unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        *ws.config.write().await = al_project::trust::evaluate(dir.path()).unwrap().config;
        super::initialize_daemon_workspace(&ws, dir.path())
            .await
            .expect("the project loads");

        let downloaded = packages.join("Tests_New_1.0.0.0.app");
        write_table_package(
            &downloaded,
            "00000000-0000-0000-0000-0000000001a3",
            "New",
            50_142,
            "New Package Table",
        );
        let result = [serde_json::json!({
            "status": "ok",
            "path": downloaded.display().to_string(),
        })];
        crate::server::daemon::build_dispatch::publish_downloaded_packages(&ws, &result)
            .await
            .expect("the downloaded package is indexed");
        let revision = ws.package_revision();

        al_workspace::refresh_project_files(&ws).await;

        assert_eq!(
            ws.package_revision(),
            revision,
            "the package folders were listed again after the download"
        );
        assert!(ws.symbols.find_by_name("New Package Table").is_some());
    }

    /// `ping` reads no project state, so it must answer while a refresh holds
    /// the project lock. Without the early return in `dispatch_request_inner`
    /// the request waits on that lock.
    #[tokio::test]
    async fn ping_is_answered_without_the_project_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        set_test_project_root(&ws, dir.path());
        let shutdown = Notify::new();
        let _refresh = ws.project.write().await;
        let ping = Box::pin(dispatch_request(
            &ws,
            Request::new(1, "ping", None),
            &shutdown,
        ));
        let response = match futures::poll!(ping) {
            std::task::Poll::Ready(response) => response,
            std::task::Poll::Pending => {
                panic!("ping waited on the project lock held by a refresh")
            }
        };
        assert_eq!(response.result, Some(serde_json::json!("pong")));
    }

    /// A client whose request is blocked on the dependency source index needs
    /// to be able to see that from a second connection, or a timeout carries
    /// no reason and the natural response is a retry into the next one.
    #[tokio::test]
    async fn status_reports_dependency_source_index_progress() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(4, "status", None), &shutdown).await;
        let result = resp.result.expect("status must return a result");
        let source_index = result
            .get("sourceIndex")
            .expect("status must carry sourceIndex");
        assert_eq!(
            source_index.get("state").and_then(|v| v.as_str()),
            Some("idle"),
            "nothing has needed the index yet: {source_index}"
        );
        for key in ["packagesDone", "packagesTotal", "filesDone", "elapsedMs"] {
            assert!(
                source_index.get(key).is_some_and(|v| v.is_u64()),
                "sourceIndex must report {key}: {source_index}"
            );
        }

        // Building it on a workspace with no packages is instant and must
        // leave the counters in the ready state a client waits for.
        let _graph = ws.get_or_build_call_graph().expect("empty graph builds");
        let after = dispatch_request(&ws, Request::new(5, "status", None), &shutdown)
            .await
            .result
            .expect("result");
        assert_eq!(
            after
                .get("sourceIndex")
                .and_then(|index| index.get("state"))
                .and_then(|v| v.as_str()),
            Some("ready")
        );
    }

    /// A cold `trace` waits on the call graph for about 12 s after the source
    /// index reports ready. A client that sees only `sourceIndex` stopped
    /// extending its deadline in the middle of that wait.
    #[tokio::test]
    async fn status_reports_call_graph_progress() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let state = |status: &serde_json::Value| {
            status
                .get("callGraph")
                .and_then(|graph| graph.get("state"))
                .and_then(|state| state.as_str())
                .map(str::to_string)
        };
        let before = dispatch_request(&ws, Request::new(4, "status", None), &shutdown)
            .await
            .result
            .expect("status must return a result");
        assert_eq!(state(&before).as_deref(), Some("idle"), "{before}");
        assert!(
            before["callGraph"]["elapsedMs"].is_u64(),
            "callGraph must report elapsedMs: {before}"
        );

        drop(ws.get_or_build_call_graph().expect("empty graph builds"));
        let after = dispatch_request(&ws, Request::new(5, "status", None), &shutdown)
            .await
            .result
            .expect("result");
        assert_eq!(state(&after).as_deref(), Some("ready"), "{after}");
    }

    #[tokio::test]
    async fn diag_summary_reports_dependency_source_index_progress() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(6, "diag", None), &shutdown).await;
        let result = resp.result.expect("diag must return a result");
        assert!(
            result.get("sourceIndex").is_some(),
            "diag/summary must carry sourceIndex: {result}"
        );
    }

    /// The daemon that reached 2.9 GB resident reported small totals for every
    /// structure it owns, because the allocator was holding the rest. Both
    /// answers now carry what the operating system sees.
    #[tokio::test]
    async fn status_and_diag_report_resident_memory() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();

        let status = dispatch_request(&ws, Request::new(7, "status", None), &shutdown)
            .await
            .result
            .expect("status must return a result");
        let memory = status.get("memory").expect("status must carry memory");
        assert!(
            memory.get("residentBytes").is_some() && memory.get("peakResidentBytes").is_some(),
            "both resident figures must be present, null where unavailable: {memory}"
        );

        let diag = dispatch_request(&ws, Request::new(8, "diag", None), &shutdown)
            .await
            .result
            .expect("diag must return a result");
        assert!(
            diag.get("process")
                .and_then(|process| process.get("residentBytes"))
                .is_some(),
            "diag/summary must carry the process footprint: {diag}"
        );
    }

    #[tokio::test]
    async fn dispatch_status_rejects_poisoned_inventory_locks() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let poison_target = std::sync::Arc::clone(&ws);
        let _ = std::thread::spawn(move || {
            let _guard = poison_target
                .semantic_cache
                .write()
                .expect("lock starts healthy");
            panic!("poison semantic-cache lock for status regression");
        })
        .join();

        let shutdown = Notify::new();
        let response = dispatch_request(&ws, Request::new(4, "status", None), &shutdown).await;
        let error = response
            .error
            .expect("poisoned status inventory must not be reported as empty");
        assert_eq!(error.code, error_codes::INTERNAL_ERROR);
        assert!(error.message.contains("poisoned"), "got: {}", error.message);
    }

    #[tokio::test]
    async fn dispatch_shutdown_signals_notify_and_acks() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let notified = shutdown.notified();
        tokio::pin!(notified);
        assert!(
            notified.as_mut().now_or_never().is_none(),
            "notify should not be pre-signalled"
        );

        let req = Request::new(99, "shutdown", None);
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 99);
        assert!(resp.error.is_none());
        assert_eq!(
            resp.result,
            Some(serde_json::json!({"shutdownRequested": true}))
        );

        assert!(
            notified.as_mut().now_or_never().is_some(),
            "shutdown must have signalled the Notify"
        );
    }

    #[tokio::test]
    async fn dispatch_diag_defaults_to_summary_when_params_absent() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let req = Request::new(5, "diag", None);
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 5);
        assert!(
            resp.error.is_none(),
            "diag summary must succeed: {:?}",
            resp.error
        );
        assert!(resp.result.is_some());
    }

    #[test]
    fn dispatch_diag_summary_serializes_memory_stats() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let resp = dispatch_diag(&ws, 1, &serde_json::json!({ "cmd": "summary" }));
        assert_eq!(resp.id, 1);
        assert!(resp.error.is_none());
        let result = resp.result.expect("summary must return memory stats");
        assert!(
            result.is_object(),
            "memory stats serialize to a JSON object"
        );
    }

    #[test]
    fn dispatch_diag_rejects_unknown_subcommand() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let resp = dispatch_diag(&ws, 2, &serde_json::json!({ "cmd": "bogus" }));
        assert_eq!(resp.id, 2);
        assert!(resp.result.is_none());
        let err = resp.error.expect("unknown subcommand must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("bogus"));
    }

    #[test]
    fn dispatch_diag_rejects_non_string_subcommand() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let resp = dispatch_diag(&ws, 3, &serde_json::json!({ "cmd": false }));
        let err = resp.error.expect("wrong-type subcommand must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("'cmd'"));
    }

    #[test]
    fn parse_object_kind_rejects_garbage_with_invalid_params() {
        // A non-AL kind string must map to an INVALID_PARAMS error Response
        // that names the bad input — never panic, never default silently.
        let err = parse_object_kind(8, "notakind").expect_err("garbage kind must be rejected");
        assert_eq!(err.id, 8);
        let rpc = err.error.expect("must carry an RpcError");
        assert_eq!(rpc.code, error_codes::INVALID_PARAMS);
        assert!(rpc.message.contains("notakind"));
    }

    #[test]
    fn require_project_root_errors_when_no_project_loaded() {
        // A fresh workspace has no project; require_project_root must return
        // an INTERNAL_ERROR Response rather than a path.
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let err = require_project_root(&ws, 4).expect_err("no project => Err");
        assert_eq!(err.id, 4);
        let rpc = err.error.expect("must carry an RpcError");
        assert_eq!(rpc.code, error_codes::INTERNAL_ERROR);
    }

    /// JSON-RPC 2.0 ids may be strings; the daemon must dispatch them and echo
    /// the id back unchanged instead of answering `-32700`.
    #[tokio::test]
    async fn string_and_null_request_ids_are_dispatched_and_echoed() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();

        let request: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"call-7","method":"ping"}"#)
                .expect("a string id must deserialize");
        let id = request.id.clone().expect("id present");
        let response = dispatch_request(&ws, request, &shutdown).await;
        let frame = response.to_json_with_id(&id);
        assert_eq!(frame["id"], serde_json::json!("call-7"));
        assert_eq!(frame["result"], serde_json::json!("pong"));

        // A negative id is legal JSON-RPC but does not fit the dispatcher's
        // u64, so it must be echoed verbatim rather than answered with 0.
        let request: Request = serde_json::from_str(r#"{"jsonrpc":"2.0","id":-3,"method":"ping"}"#)
            .expect("a negative id must deserialize");
        let id = request.id.clone().expect("id present");
        assert!(id.as_u64().is_none());
        let response = dispatch_request(&ws, request, &shutdown).await;
        assert_eq!(response.to_json_with_id(&id)["id"], serde_json::json!(-3));

        let request: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
                .expect("a null id must deserialize");
        assert!(
            !request.is_notification(),
            "an explicit null id is a request, not a notification"
        );
        let id = request.id.clone().expect("id present");
        let response = dispatch_request(&ws, request, &shutdown).await;
        assert!(response.to_json_with_id(&id)["id"].is_null());
    }

    #[test]
    fn in_flight_guard_tracks_dispatch_and_restores_on_drop() {
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let _first = super::InFlightGuard::new(&counter);
            assert_eq!(counter.load(std::sync::atomic::Ordering::Acquire), 1);
            {
                let _second = super::InFlightGuard::new(&counter);
                assert_eq!(counter.load(std::sync::atomic::Ordering::Acquire), 2);
            }
            assert_eq!(
                counter.load(std::sync::atomic::Ordering::Acquire),
                1,
                "a finished request must release its in-flight slot"
            );
        }
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Acquire),
            0,
            "the idle reaper must see zero once every request completes"
        );
    }

    #[test]
    fn a_message_without_an_id_is_a_notification() {
        let notification: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"ping"}"#).expect("valid request");
        assert!(notification.is_notification());
    }

    /// Valid JSON that is not a valid request object is `-32600`, not `-32700`.
    #[test]
    fn malformed_request_objects_are_invalid_request_not_parse_error() {
        // Valid JSON, but `method` is missing.
        let value: serde_json::Value =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":4}"#).expect("valid JSON");
        assert!(serde_json::from_value::<Request>(value).is_err());
        // Whereas this is not JSON at all.
        assert!(serde_json::from_str::<serde_json::Value>("{not json").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_root_wait_reports_busy_instead_of_no_project() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        // Hold the project write lock for longer than the wait window.
        let holder = std::sync::Arc::clone(&ws);
        let guard = holder.project.write().await;
        let ws_for_task = std::sync::Arc::clone(&ws);
        let probe =
            tokio::task::spawn_blocking(move || super::project_root_with_wait(&ws_for_task));
        let error = probe.await.expect("probe joins").expect_err("lock held");
        assert!(error.contains("busy"), "unexpected error: {error}");
        drop(guard);

        // Once released, the same call reports "no project loaded" (Ok(None)),
        // which is a different condition from "busy".
        let ws_for_task = std::sync::Arc::clone(&ws);
        let resolved =
            tokio::task::spawn_blocking(move || super::project_root_with_wait(&ws_for_task))
                .await
                .expect("probe joins")
                .expect("lock is free");
        assert!(resolved.is_none());
    }

    /// Hold `lock_kind` for 100 ms from another task, then run `call`.
    /// Daemon handlers used to answer "initializing" at once when a trust
    /// refresh or a symbol download held a writer.
    async fn hold_briefly(ws: &std::sync::Arc<al_workspace::Workspace>, config: bool) {
        let holder = std::sync::Arc::clone(ws);
        let (taken, held) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if config {
                let _guard = holder.config.write().await;
                let _ = taken.send(());
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            } else {
                let _guard = holder.project.write().await;
                let _ = taken.send(());
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
        held.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_requests_wait_for_a_brief_project_write() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        hold_briefly(&ws, false).await;
        let compile = crate::server::daemon::build_dispatch::dispatch_compile(&ws, 1).await;
        assert_eq!(
            compile.error.map(|error| error.message).as_deref(),
            Some(crate::server::daemon::build_dispatch::ERR_NO_PROJECT)
        );
        hold_briefly(&ws, false).await;
        let package = crate::server::daemon::build_dispatch::dispatch_package(&ws, 2).await;
        assert_eq!(
            package.error.map(|error| error.message).as_deref(),
            Some(crate::server::daemon::build_dispatch::ERR_NO_PROJECT)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deps_waits_for_a_brief_project_write() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        hold_briefly(&ws, false).await;
        let deps = crate::server::daemon::lsp_dispatch::dispatch_deps(&ws, 1).await;
        let message = deps.error.map(|error| error.message);
        assert_ne!(
            message.as_deref(),
            Some(crate::server::daemon::build_dispatch::ERR_INITIALIZING)
        );
        assert_eq!(message.as_deref(), Some("No project loaded"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inlay_hints_wait_for_a_brief_settings_write() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let uri = "file:///tmp/daemon_race/T.al";
        ws.documents
            .open(
                url::Url::parse(uri).unwrap(),
                "codeunit 50100 T { procedure A(X: Integer) begin end; procedure B() begin A(1); end; }"
                    .into(),
            )
            .unwrap();
        hold_briefly(&ws, true).await;
        let response = crate::server::daemon::lsp_dispatch::dispatch_inlay_hints(
            &ws,
            3,
            &serde_json::json!({"uri": uri, "startLine": 0, "endLine": 10}),
        )
        .await;
        assert!(
            response.error.is_none(),
            "unexpected error: {:?}",
            response.error
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn publish_and_symbol_download_wait_for_a_brief_project_write() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        hold_briefly(&ws, false).await;
        let publish =
            crate::server::daemon::build_dispatch::dispatch_publish(&ws, 1, &serde_json::json!({}))
                .await;
        hold_briefly(&ws, false).await;
        let download = crate::server::daemon::build_dispatch::dispatch_download_symbols(
            &ws,
            2,
            &serde_json::json!({}),
        )
        .await;
        for response in [publish, download] {
            let text = serde_json::to_string(&response).unwrap();
            assert!(
                text.contains(crate::server::daemon::build_dispatch::ERR_NO_PROJECT),
                "expected the no project answer: {text}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticate_status_waits_for_a_brief_project_write() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::sync::Arc::new(untrusted_project_with_a_launch_file(dir.path()));
        let configs = al_bc::launch::find_launch_config(dir.path())
            .unwrap()
            .expect("launch file")
            .configs;
        ws.project
            .try_write()
            .unwrap()
            .as_mut()
            .unwrap()
            .server_configs = configs;
        hold_briefly(&ws, false).await;
        let response = crate::server::daemon::build_dispatch::dispatch_authenticate(
            &ws,
            1,
            &serde_json::json!({ "cmd": "status" }),
        )
        .await;
        let tenants = response.result.expect("status result")["tenants"].clone();
        assert_eq!(tenants[0]["tenant"], "tenant-id", "got {tenants}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn environment_version_waits_for_a_brief_project_write() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::sync::Arc::new(untrusted_project_with_a_launch_file(dir.path()));
        hold_briefly(&ws, false).await;
        let response = crate::server::daemon::build_dispatch::dispatch_environment_version(
            &ws,
            1,
            &serde_json::json!({}),
        )
        .await;
        let text = serde_json::to_string(&response).unwrap();
        let result = response
            .result
            .unwrap_or_else(|| panic!("expected a skipped lookup, got {text}"));
        assert!(result["reason"].is_string(), "got {text}");
    }

    /// Settings updates that leave code actions off run while code action
    /// requests arrive. The producers' `try_read` treated a held writer as
    /// "enabled", so a request that met an update between its own config
    /// read and the producers offered actions although they are off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disabled_code_actions_stay_off_during_repeated_settings_writes() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let params = serde_json::json!({
            "file": "/tmp/daemon_race/Repeat.Table.al",
            "text": "table 50141 \"Repeat Table\"\n{\n    fields\n    {\n        field(1; Code; Code[20])\n        {\n        }\n    }\n}\n",
            "line": 4,
            "character": 0,
            "endLine": 6,
            "endCharacter": 9,
        });
        ws.config.write().await.enable_code_actions = false;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let holder = std::sync::Arc::clone(&ws);
        let stopped = std::sync::Arc::clone(&stop);
        let writer = tokio::spawn(async move {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                let mut guard = holder.config.write().await;
                guard.inlay_hints.return_types = !guard.inlay_hints.return_types;
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                drop(guard);
                tokio::task::yield_now().await;
            }
        });
        let mut offered = 0;
        for request in 0..200 {
            let response =
                crate::server::daemon::lsp_dispatch::dispatch_code_actions(&ws, request, &params)
                    .await;
            if response.result != Some(serde_json::json!([])) {
                offered += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.await.unwrap();
        assert_eq!(
            offered, 0,
            "{offered} of 200 requests offered actions while they were off"
        );
    }

    /// The daemon opens a file from disk before it reads the config, so the
    /// query's "not open" answer was not reached through the daemon: a held
    /// writer gave an error before the bounded wait as well.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_daemon_opens_an_inlay_hint_file_before_the_config_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Disk.Codeunit.al");
        std::fs::write(&path, "codeunit 50100 Disk { }\n").unwrap();
        let ws = al_workspace::Workspace::new();
        let uri = url::Url::from_file_path(&path).unwrap();
        assert!(!ws.documents.contains(&uri));
        super::ensure_document(&ws, &uri, 1).unwrap();
        assert!(ws.documents.contains(&uri));
        let _writer = ws.config.write().await;
        let range = al_analysis::queries::Range {
            start: al_analysis::queries::Position {
                line: 0,
                character: 0,
            },
            end: al_analysis::queries::Position {
                line: 1,
                character: 0,
            },
        };
        assert!(
            al_analysis::queries::inlay_hints::inlay_hints(&ws, &uri, range).is_err(),
            "the query before the bounded wait answered an open file with an error"
        );
    }

    /// The daemon handler awaits the config for its diagnostics before the
    /// query's `try_read` of the switch, so a held writer delays the answer
    /// and the switch is honoured.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disabled_code_actions_stay_off_while_settings_are_written() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let params = serde_json::json!({
            "file": "/tmp/daemon_race/Region.Table.al",
            "text": "table 50140 \"Race Table\"\n{\n    fields\n    {\n        field(1; Code; Code[20])\n        {\n        }\n    }\n}\n",
            "line": 4,
            "character": 0,
            "endLine": 6,
            "endCharacter": 9,
        });
        let enabled =
            crate::server::daemon::lsp_dispatch::dispatch_code_actions(&ws, 1, &params).await;
        assert_ne!(
            enabled.result,
            Some(serde_json::json!([])),
            "the document must offer an action while actions are on"
        );
        ws.config.write().await.enable_code_actions = false;
        // Held for most of LOCK_WAIT, so the request meets the writer
        // whatever it does before it reads the switch.
        let holder = std::sync::Arc::clone(&ws);
        let (taken, held) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _guard = holder.config.write().await;
            let _ = taken.send(());
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        });
        held.await.unwrap();
        let response =
            crate::server::daemon::lsp_dispatch::dispatch_code_actions(&ws, 2, &params).await;
        assert_eq!(response.result, Some(serde_json::json!([])));
    }

    // al-workspace's core initializer uses `block_in_place`, so this needs the
    // multi-threaded flavor (the daemon itself always runs multi-threaded).
    #[tokio::test(flavor = "multi_thread")]
    async fn oversized_workspace_files_are_skipped_instead_of_aborting_startup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.json"),
            serde_json::json!({
                "id": "00000000-0000-0000-0000-0000000000aa",
                "name": "Skip test",
                "publisher": "Tests",
                "version": "1.0.0.0",
                "dependencies": [],
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Small.Codeunit.al"),
            "codeunit 50100 Small\n{\n}\n",
        )
        .unwrap();
        let big = "codeunit 50101 Big\n{\n}\n".to_string() + &" ".repeat(4096);
        std::fs::write(dir.path().join("Big.Codeunit.al"), &big).unwrap();

        let ws = al_workspace::Workspace::new();
        ws.config.write().await.max_document_size_bytes = Some(128);
        super::initialize_daemon_workspace(&ws, dir.path())
            .await
            .expect("one oversized file must not abort daemon startup");

        let small = url::Url::from_file_path(dir.path().join("Small.Codeunit.al")).unwrap();
        assert!(
            ws.documents.contains(&small),
            "the rest of the workspace must still be queryable"
        );
        let oversized = url::Url::from_file_path(dir.path().join("Big.Codeunit.al")).unwrap();
        assert!(
            !ws.documents.contains(&oversized),
            "the oversized file must be skipped, not opened"
        );
    }

    #[test]
    fn ensure_document_loads_file_from_disk_then_serves_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("On.al");
        std::fs::write(&file, b"codeunit 50000 Foo {}").unwrap();
        let uri = url::Url::from_file_path(&file).unwrap();

        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        assert!(ws.documents.get_text(&uri).is_none());

        // ensure_document uses block_in_place, which requires a multi-thread
        // runtime context.
        let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let text = rt.block_on(async { require_document_text(&ws, &uri, 1).await });
        assert_eq!(text.unwrap(), "codeunit 50000 Foo {}");
        assert_eq!(
            ws.documents.get_text(&uri).as_deref(),
            Some("codeunit 50000 Foo {}")
        );
    }

    #[test]
    fn require_document_text_returns_file_not_found_for_missing_file() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let uri = url::Url::parse("file:///no/such/al-file-xyz.al").unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let err = rt.block_on(async { require_document_text(&ws, &uri, 6).await.unwrap_err() });
        assert_eq!(err.id, 6);
        let rpc = err.error.expect("must carry an RpcError");
        assert_eq!(rpc.code, error_codes::FILE_NOT_FOUND);
    }

    #[test]
    fn ensure_document_returns_invalid_params_for_non_file_uri() {
        // A non-file URI has no filesystem path; ensure_document must return
        // a concrete protocol error rather than silently failing.
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let uri = url::Url::parse("https://example.com/x.al").unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let response = rt
            .block_on(async { ensure_document(&ws, &uri, 7) })
            .expect_err("non-file URI must be rejected");
        assert_eq!(response.id, 7);
        assert_eq!(
            response.error.expect("RPC error").code,
            error_codes::INVALID_PARAMS
        );
    }

    #[test]
    fn extract_uri_parses_valid_file_url() {
        let params = serde_json::json!({ "uri": "file:///a/b.al" });
        let uri = extract_uri(&params).expect("a valid file URL must parse");
        assert_eq!(uri.as_str(), "file:///a/b.al");
        assert_eq!(uri.scheme(), "file");
    }

    #[test]
    fn extract_uri_returns_none_when_uri_missing_or_unparseable() {
        assert!(extract_uri(&serde_json::json!({})).is_none());
        assert!(extract_uri(&serde_json::json!({ "uri": 42 })).is_none());
        // Present string but not a parseable URL (no scheme → relative-ref error).
        assert!(extract_uri(&serde_json::json!({ "uri": "not a url" })).is_none());
    }

    #[test]
    fn extract_position_parses_valid_line_and_character() {
        let params = serde_json::json!({ "line": 12, "character": 34 });
        let pos = extract_position(&params).expect("valid coords must parse");
        assert_eq!(pos.line, 12);
        assert_eq!(pos.character, 34);
    }

    #[test]
    fn extract_position_returns_none_when_a_field_is_missing() {
        assert!(extract_position(&serde_json::json!({ "line": 1 })).is_none());
        assert!(extract_position(&serde_json::json!({ "character": 1 })).is_none());
        assert!(extract_position(&serde_json::json!({})).is_none());
    }

    #[test]
    fn extract_position_rejects_character_overflow() {
        // line in range, character out of u32 range — must reject the whole
        // position rather than truncate the character.
        let params = serde_json::json!({ "line": 0, "character": (u32::MAX as u64) + 1 });
        assert!(extract_position(&params).is_none());
    }

    #[test]
    fn invalid_params_carries_invalid_params_code_and_id() {
        let resp = invalid_params(42);
        assert_eq!(resp.id, 42);
        assert!(resp.result.is_none());
        let err = resp.error.expect("invalid_params must carry an error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(!err.message.is_empty());
    }

    #[test]
    fn file_not_found_carries_file_not_found_code_and_id() {
        let resp = file_not_found(13);
        assert_eq!(resp.id, 13);
        assert!(resp.result.is_none());
        let err = resp.error.expect("file_not_found must carry an error");
        assert_eq!(err.code, error_codes::FILE_NOT_FOUND);
    }

    #[test]
    fn rpc_error_preserves_code_message_and_id() {
        let resp = rpc_error(77, error_codes::INTERNAL_ERROR, "boom");
        assert_eq!(resp.id, 77);
        assert!(resp.result.is_none());
        let err = resp.error.expect("rpc_error must carry an error");
        assert_eq!(err.code, error_codes::INTERNAL_ERROR);
        assert_eq!(err.message, "boom");
    }

    /// `rules` is a static query (lint rule catalogue) needing no project; it
    /// must route through `dispatch_request` and return a JSON array result
    /// with no error. The catalogue combines file-local, transaction,
    /// native-check, and workspace-native rule registries; this test pins the
    /// transport shape while the registry-specific test pins its contents.
    #[tokio::test]
    async fn dispatch_rules_returns_array_result() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(21, "rules", None), &shutdown).await;
        assert_eq!(resp.id, 21);
        assert!(resp.error.is_none(), "rules must succeed: {:?}", resp.error);
        assert!(
            resp.result.expect("rules must return a result").is_array(),
            "rules result must be a JSON array"
        );
    }

    #[tokio::test]
    async fn dispatch_packages_returns_empty_array_on_fresh_workspace() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(22, "packages", None), &shutdown).await;
        assert_eq!(resp.id, 22);
        assert!(resp.error.is_none());
        let arr = resp.result.expect("packages result").as_array().cloned();
        assert_eq!(arr, Some(vec![]));
    }

    /// `entrypoints` builds the insight graph lazily; on a fresh (empty)
    /// workspace it must still succeed and return a JSON array.
    #[tokio::test]
    async fn dispatch_entrypoints_succeeds_on_empty_workspace() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(23, "entrypoints", None), &shutdown).await;
        assert_eq!(resp.id, 23);
        assert!(resp.error.is_none());
        assert!(resp.result.expect("entrypoints result").is_array());
    }

    /// `hover` requires uri + position; with null params (the default when the
    /// wire omits `params`) it must route through and surface INVALID_PARAMS,
    /// proving both the routing entry and the shared `invalid_params` helper.
    #[tokio::test]
    async fn dispatch_hover_without_params_is_invalid_params() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(31, "hover", None), &shutdown).await;
        assert_eq!(resp.id, 31);
        assert!(resp.result.is_none());
        let err = resp.error.expect("missing hover params must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
    }

    /// Routing for synchronous LSP methods that also validate params. Each must
    /// be reachable via `dispatch_request` and return INVALID_PARAMS for the
    /// empty-params case — this covers a swath of the routing table at once.
    #[tokio::test]
    async fn dispatch_param_validating_methods_route_and_reject_empty_params() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        for method in [
            "definition",
            "references",
            "implementations",
            "signatureHelp",
            "rename",
            "documentSymbols",
            "foldingRanges",
            "semanticTokens",
            "lint",
            "format",
            "trace",
        ] {
            let req = Request::new(40, method, None);
            let resp = dispatch_request(&ws, req, &shutdown).await;
            assert_eq!(resp.id, 40, "{method}: id must be preserved");
            assert!(
                resp.result.is_none(),
                "{method}: empty params must not yield a result"
            );
            let err = resp
                .error
                .unwrap_or_else(|| panic!("{method}: empty params must error"));
            assert_eq!(
                err.code,
                error_codes::INVALID_PARAMS,
                "{method}: expected INVALID_PARAMS, got code {}",
                err.code
            );
        }
    }

    /// `lint` with `all: true` reaches `cached_project_pass`, which takes the
    /// `build_lock` shared by every project pass key. Here another pass holds
    /// that lock. The lint call must wait on the blocking pool, so the runtime
    /// thread stays free to run the task that releases the lock.
    #[tokio::test]
    async fn lint_does_not_block_the_runtime_while_a_project_pass_runs() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        ws.file_index.add_file(
            PathBuf::from("/proj/src/Hello.al"),
            "codeunit 50100 \"Hello\"\n{\n}\n".to_string(),
        );

        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_ws = std::sync::Arc::clone(&ws);
        let holder = std::thread::spawn(move || {
            holder_ws
                .cached_project_pass("verify_r2_hold", || {
                    held_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).ok();
                    Ok::<u8, ()>(0)
                })
                .unwrap();
        });
        held_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the held project pass did not start");

        let ran_while_held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lint_ws = std::sync::Arc::clone(&ws);
        let lint_flag = std::sync::Arc::clone(&ran_while_held);
        let lint = tokio::spawn(async move {
            let shutdown = Notify::new();
            let req = Request::new(1, "lint", Some(serde_json::json!({ "all": true })));
            let resp = dispatch_request(&lint_ws, req, &shutdown).await;
            // Read the flag as the answer arrives. Reading it later in the
            // test would see the release task's write on the old code too.
            let flag_at_answer = lint_flag.load(std::sync::atomic::Ordering::SeqCst);
            (resp, flag_at_answer)
        });

        tokio::spawn(async move {
            ran_while_held.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = release_tx.send(());
        });

        let (resp, flag_at_answer) = tokio::time::timeout(Duration::from_secs(10), lint)
            .await
            .expect("lint did not answer within 10 seconds")
            .expect("lint task panicked");
        holder.join().unwrap();

        assert!(
            flag_at_answer,
            "lint answered before the other task ran, so lint held the runtime thread"
        );
        assert!(resp.error.is_none(), "lint failed: {:?}", resp.error);
    }

    /// `object` requires a `kind` param; an unknown kind string must route
    /// through `parse_object_kind` and surface INVALID_PARAMS naming the input.
    #[tokio::test]
    async fn dispatch_object_with_bad_kind_is_invalid_params() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let params = serde_json::json!({ "kind": "notakind", "name": "X" });
        let req = Request::new(45, "object", Some(params));
        let resp = dispatch_request(&ws, req, &shutdown).await;
        assert_eq!(resp.id, 45);
        let err = resp.error.expect("bad kind must error");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("notakind"));
    }

    /// The request id must be threaded through to the response for the
    /// not-found path too — a regression here would mismatch client futures.
    #[tokio::test]
    async fn dispatch_preserves_request_id_on_unknown_method() {
        let ws = std::sync::Arc::new(al_workspace::Workspace::new());
        let shutdown = Notify::new();
        let resp = dispatch_request(&ws, Request::new(9_999, "nope.nope", None), &shutdown).await;
        assert_eq!(resp.id, 9_999);
        assert_eq!(
            resp.error.expect("unknown must error").code,
            error_codes::METHOD_NOT_FOUND
        );
    }
}

/// Tests for the area A2 review fixes in the daemon dispatch (A2-J11).
mod review_a2_dispatch {
    use super::*;
    use std::sync::atomic::Ordering;

    fn error_message(response: Response) -> String {
        response
            .error
            .map(|error| error.message)
            .unwrap_or_default()
    }

    /// Supplied text for one URI is held by
    /// one request at a time, and a request without text never reads it.
    #[test]
    fn supplied_text_is_not_shared_between_requests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let workspace = Workspace::new();
        set_test_project_root(&workspace, &root);
        let outside = dir.path().join("Outside.al");
        let params = serde_json::json!({
            "file": outside.to_str().unwrap(),
            "text": "codeunit 50100 Supplied { }",
        });

        let (uri, guard) = read_document_from_params(&workspace, &params, 1).unwrap();
        assert!(guard.is_some());
        let second = read_document_from_params(&workspace, &params, 2)
            .err()
            .expect("a second request for the same URI is refused");
        assert!(
            error_message(second).contains("another request is using supplied text"),
            "the refusal names the cause"
        );
        let without_text =
            read_document_from_params(&workspace, &serde_json::json!({ "uri": uri }), 3);
        assert!(
            without_text.is_err(),
            "a request without text does not answer from another request's text"
        );

        drop(guard);
        let (_, again) = read_document_from_params(&workspace, &params, 4)
            .expect("the URI is free once the first request is answered");
        assert!(again.is_some());
    }

    /// The document methods are the list the protocol
    /// crate shares with the client.
    #[test]
    fn reads_document_matches_the_protocol_list() {
        for dispatcher in DISPATCHERS {
            assert_eq!(
                reads_document(dispatcher.method),
                al_protocol::methods::TEXT_CAPABLE_METHODS.contains(&dispatcher.method),
                "{}",
                dispatcher.method
            );
        }
    }

    /// The configuration is in place before the new
    /// fingerprint is stored, so a request that sees the new fingerprint runs
    /// with the new configuration.
    #[tokio::test]
    async fn trust_refresh_writes_the_config_before_the_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("app.json"), "{}").unwrap();
        let workspace = Workspace::new();
        set_test_project_root(&workspace, &root);
        let fingerprint = al_project::trust::inputs_fingerprint(&root);
        TRUST_INPUTS.store(fingerprint.wrapping_add(1), Ordering::Release);

        let evaluated = al_project::config::AlConfig {
            background_code_analysis: false,
            ..Default::default()
        };
        refresh_trust_with(
            &workspace,
            al_project::trust::inputs_fingerprint,
            move |_| {
                // A panic here fails the worker, and the refresh then denies
                // privileged settings instead of writing `evaluated`.
                assert_ne!(TRUST_INPUTS.load(Ordering::Acquire), fingerprint);
                Ok::<_, String>(evaluated)
            },
        )
        .await;

        assert!(
            !workspace.config.read().await.background_code_analysis,
            "the evaluated configuration was written"
        );
    }

    /// The trust fingerprint reads the project's inputs, so it runs on the
    /// blocking pool. Here the fingerprint waits for a release that another
    /// task sends. That task can run only if the runtime thread is free while
    /// the fingerprint waits.
    #[tokio::test]
    async fn trust_fingerprint_does_not_block_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("app.json"), "{}").unwrap();
        let workspace = std::sync::Arc::new(Workspace::new());
        set_test_project_root(&workspace, &root);

        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let released_in_time = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waited = std::sync::Arc::clone(&released_in_time);
        let fingerprint = move |_root: &std::path::Path| {
            held_tx.send(()).unwrap();
            let released = release_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            waited.store(released, std::sync::atomic::Ordering::SeqCst);
            // The value does not matter here. The closure only has to wait.
            1
        };

        let refresh_ws = std::sync::Arc::clone(&workspace);
        let refresh = tokio::spawn(async move {
            refresh_trust_with(&refresh_ws, fingerprint, |_root: &std::path::Path| {
                Ok::<_, String>(al_project::config::AlConfig::default())
            })
            .await;
        });
        tokio::spawn(async move {
            // The release follows the fingerprint's start, whatever order the
            // two tasks run in.
            tokio::task::spawn_blocking(move || held_rx.recv_timeout(Duration::from_secs(5)))
                .await
                .ok();
            let _ = release_tx.send(());
        });

        tokio::time::timeout(Duration::from_secs(10), refresh)
            .await
            .expect("trust refresh did not finish within 10 seconds")
            .expect("trust refresh task panicked");
        assert!(
            released_in_time.load(std::sync::atomic::Ordering::SeqCst),
            "the release arrived after the fingerprint stopped waiting, so the fingerprint held the runtime thread"
        );
    }
}

/// The shutdown after the accept loop stops the debug session once, also
/// on a customer tenant whose launch configuration has no purpose, and
/// with no tenant typed, as no request is running.
#[tokio::test]
async fn shutdown_sends_one_stop_for_a_customer_tenant_session() {
    use al_dap::dap::bc_debug::BcDebugConfig;
    use al_dap::native_debug::NativeDebugSession;
    al_bc::tenant_guard::install_test_registry();
    let workspace = Workspace::new();
    let config = BcDebugConfig {
        environment_type: "Sandbox".into(),
        environment_name: Some("SANDBOX".into()),
        tenant: al_bc::tenant_guard::TEST_CUSTOMER_TENANT.into(),
        tenant_purpose: None,
        ..BcDebugConfig::default()
    };
    let (session, sent) = NativeDebugSession::test_refusing_recorded_with_config(config, "busy");
    *workspace.debug_session.lock().await = Some(session);
    let connections = Semaphore::new(MAX_CONNECTIONS);

    finish_shutdown(&workspace, &connections, SHUTDOWN_GRACE).await;

    assert!(workspace.debug_session.lock().await.is_none());
    let sent = sent.lock().unwrap().clone();
    assert_eq!(
        sent.iter().filter(|t| *t == "StopDebugging").count(),
        1,
        "{sent:?}"
    );
}

/// Every request holds the future of the largest method, and a debug build
/// copies it once per calling frame. At about 110 KB the copies filled the
/// 2 MB stack of a worker thread and the daemon aborted.
#[tokio::test]
async fn the_dispatch_future_leaves_room_on_a_worker_stack() {
    let workspace = std::sync::Arc::new(Workspace::new());
    let shutdown = Notify::new();
    let request = serde_json::from_value(serde_json::json!({"id": 1, "method": "ping"})).unwrap();
    let size = std::mem::size_of_val(&dispatch_request_inner(&workspace, request, &shutdown));
    assert!(size < 64 * 1024, "the dispatch future has {size} bytes");
}
