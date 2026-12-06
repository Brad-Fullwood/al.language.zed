//! Snapshot debugger sessions remembered between commands.
//!
//! An attach returns a debugging context and an affinity cookie that the
//! status and finish calls need. Zed's capture, the CLI and the MCP tool can
//! start and finish one session in different processes, so each session is a
//! small JSON file in the user's local data directory. The access token is
//! never stored: every call gets a fresh one from the OAuth cache.
//!
//! The store is separate from `~/.local/state/bc-snapshot`, which belongs to
//! the Python `bc-snapshot` tool.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::bc_client::is_guid;

/// Environment variable that moves the store, for tests and portable setups.
pub const SESSION_DIR_ENV: &str = "AL_SNAPSHOT_SESSION_DIR";

/// `lastStatus` of a record written before the attach request is sent. The
/// attach answer replaces it.
pub const ATTACHING_STATUS: &str = "Attaching";

/// The lock of one context, held while a command reads, merges and saves its
/// record. Dropping it releases the lock.
#[derive(Debug)]
pub struct ContextLock {
    _file: std::fs::File,
}

/// One snappoint as it was sent to the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnappointRecord {
    pub object_type: i32,
    pub object_id: i32,
    /// 0-based, as on the wire.
    pub line0: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

/// What a later status or finish call needs to reach the same session, plus
/// what `list` shows. Times are seconds since the Unix epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub debugging_context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_cookie: Option<String>,
    /// The attach kind text the server answered, for example `UserSession`.
    pub attach_kind: String,
    pub created_at: u64,
    /// The project whose debug configuration named the target. A later call
    /// re-reads and re-authorises that configuration instead of trusting this
    /// file for the target.
    pub project_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_name: Option<String>,
    pub tenant: String,
    pub environment_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_instance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_port: Option<u16>,
    /// `WebServiceClient`, `WebClient`, `Background` or `ClientService`.
    pub client_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// -1 when the session was not chosen by id.
    pub session_id: i64,
    /// `SnapPoint` or `Full`.
    pub verbosity: String,
    pub snappoints: Vec<SnappointRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status_at: Option<u64>,
    /// When a status call first answered `Started`. The server drops a
    /// started session that is not finished within 10 minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zip_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// `Sampling` or `Instrumentation` when the session was attached for
    /// profiling (ExecutionContext 2). `None` for a snapshot session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl SessionRecord {
    /// Record a status answer, keeping the first time the session was seen
    /// as started.
    pub fn note_status(&mut self, status: &str, now: u64) {
        if status.eq_ignore_ascii_case("Started") && self.started_at.is_none() {
            self.started_at = Some(now);
        }
        self.last_status = Some(status.to_string());
        self.last_status_at = Some(now);
    }

    /// Seconds since the session was first seen as started.
    pub fn seconds_since_started(&self, now: u64) -> Option<u64> {
        self.started_at.map(|started| now.saturating_sub(started))
    }
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The folder of session files.
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$AL_SNAPSHOT_SESSION_DIR`, else `al-lsp/snapshot-sessions` under the
    /// user's local data directory. `None` when the platform has neither.
    pub fn default_location() -> Option<Self> {
        if let Some(dir) = std::env::var_os(SESSION_DIR_ENV).filter(|v| !v.is_empty()) {
            return Some(Self::at(dir));
        }
        dirs::data_local_dir().map(|d| Self::at(d.join("al-lsp").join("snapshot-sessions")))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create the store folder private to the user, as [`SessionStore::save`]
    /// does before it writes.
    pub fn ensure_dir(&self) -> std::io::Result<()> {
        create_private_dir(&self.dir)
    }

    fn path_for(&self, context: &str) -> std::io::Result<PathBuf> {
        if !is_guid(context) || context.trim() != context {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("'{context}' is not a debugging context GUID"),
            ));
        }
        Ok(self
            .dir
            .join(format!("{}.json", context.to_ascii_lowercase())))
    }

    /// Take the lock of `context`, waiting at most `wait` for a holder in
    /// this or another process to release it. A timeout is an error of kind
    /// `WouldBlock`.
    ///
    /// The lock is `File::try_lock` on `<store dir>/.<context>.lock`, a lock
    /// of the open file, so two threads of one process exclude each other
    /// as two processes do. The lock file stays after the release: removing
    /// it would let a waiter that opened the old file and a new caller hold
    /// two different locks.
    pub async fn lock_context(
        &self,
        context: &str,
        wait: std::time::Duration,
    ) -> std::io::Result<ContextLock> {
        let path = self.path_for(context)?.with_extension("lock");
        let path = path.with_file_name(format!(
            ".{}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("lock")
        ));
        create_private_dir(&self.dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(&path)?;
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(ContextLock { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!("another command holds the lock of context {context}"),
                    ))
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// Where `finish` keeps a zip it could not save: `<store dir>/<context>.zip`.
    pub fn recovery_path(&self, context: &str) -> std::io::Result<PathBuf> {
        Ok(self.path_for(context)?.with_extension("zip"))
    }

    /// Write the record, replacing an earlier one for the same context.
    ///
    /// The write goes through `output_file::write_no_follow_blocking`. Each
    /// save uses its own temporary name, and the rename replaces a link at the
    /// target instead of following it.
    pub fn save(&self, record: &SessionRecord) -> std::io::Result<PathBuf> {
        let target = self.path_for(&record.debugging_context)?;
        create_private_dir(&self.dir)?;
        let json = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
        crate::output_file::write_no_follow_blocking(&target, &json)?;
        Ok(target)
    }

    pub fn load(&self, context: &str) -> std::io::Result<Option<SessionRecord>> {
        let path = self.path_for(context)?;
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Every readable record, newest first. Files that do not parse are
    /// skipped with a warning.
    pub fn list(&self) -> std::io::Result<Vec<SessionRecord>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut records = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let Some(stem) = path
                .extension()
                .filter(|ext| *ext == "json")
                .and_then(|_| path.file_stem())
                .and_then(|stem| stem.to_str())
            else {
                continue;
            };
            match self.load(stem) {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!("skipping snapshot session file {}: {error}", path.display())
                }
            }
        }
        records.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.debugging_context.cmp(&b.debugging_context))
        });
        Ok(records)
    }

    /// The newest snapshot session. Profiling sessions are left out, they have
    /// their own [`SessionStore::latest_profile`].
    pub fn latest(&self) -> std::io::Result<Option<SessionRecord>> {
        Ok(self.list()?.into_iter().find(|r| r.profile.is_none()))
    }

    /// The newest profiling session.
    pub fn latest_profile(&self) -> std::io::Result<Option<SessionRecord>> {
        Ok(self.list()?.into_iter().find(|r| r.profile.is_some()))
    }

    /// Remove a record. `false` when there was none.
    pub fn remove(&self, context: &str) -> std::io::Result<bool> {
        match std::fs::remove_file(self.path_for(context)?) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// The store folder, private to the user. On Unix it is 0700 also when an
/// earlier run left it at another mode, and a link or a folder another user
/// can replace is refused (`al_types::private_dir::ensure_private_dir`).
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        al_types::private_dir::ensure_private_dir(dir, "the snapshot session store")
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX_A: &str = "ed75bfc5-a198-4fe6-ad81-54b95d34965a";
    const CTX_B: &str = "00389080-795c-4c2e-9d6e-6f1b0f6a2b11";

    #[tokio::test]
    async fn a_context_lock_excludes_a_second_holder_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path().join("sessions"));
        let wait = std::time::Duration::from_millis(100);
        let held = store.lock_context(CTX_A, wait).await.unwrap();
        let error = store.lock_context(CTX_A, wait).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        // Another context is not locked.
        store.lock_context(CTX_B, wait).await.unwrap();
        drop(held);
        store.lock_context(CTX_A, wait).await.unwrap();
    }

    /// Environment variable that makes `hold_lock_child` hold a lock:
    /// `<store dir>|<context>|<folder for the signal files>`.
    const HOLD_LOCK_ENV: &str = "AL_TEST_HOLD_SNAPSHOT_LOCK";

    /// Run by `a_context_lock_excludes_another_process` in a second process.
    /// Without the variable it does nothing.
    #[tokio::test]
    async fn hold_lock_child() {
        let Ok(spec) = std::env::var(HOLD_LOCK_ENV) else {
            return;
        };
        let parts: Vec<&str> = spec.split('|').collect();
        let store = SessionStore::at(parts[0]);
        let signals = Path::new(parts[2]);
        let _held = store
            .lock_context(parts[1], std::time::Duration::from_secs(30))
            .await
            .unwrap();
        std::fs::write(signals.join("held"), b"").unwrap();
        for _ in 0..1200 {
            if signals.join("release").exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_context_lock_excludes_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("sessions");
        let signals = dir.path().join("signals");
        std::fs::create_dir_all(&signals).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "snapshot::state::tests::hold_lock_child",
                "--test-threads=1",
            ])
            .env(
                HOLD_LOCK_ENV,
                format!("{}|{CTX_A}|{}", store_dir.display(), signals.display()),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..1200 {
            if signals.join("held").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            signals.join("held").exists(),
            "the second process took no lock"
        );
        let store = SessionStore::at(&store_dir);
        let error = store
            .lock_context(CTX_A, std::time::Duration::from_millis(100))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        std::fs::write(signals.join("release"), b"").unwrap();
        assert!(child.wait().unwrap().success());
        store
            .lock_context(CTX_A, std::time::Duration::from_secs(30))
            .await
            .unwrap();
    }

    fn record(context: &str, created_at: u64) -> SessionRecord {
        SessionRecord {
            debugging_context: context.to_string(),
            affinity_cookie: Some("abcdefghij0123456789AB%3D%3D".to_string()),
            attach_kind: "UserSession".to_string(),
            created_at,
            project_root: PathBuf::from("/work/app"),
            configuration_name: Some("Sandbox".to_string()),
            tenant: "11111111-2222-3333-4444-555555555555".to_string(),
            environment_type: "Sandbox".to_string(),
            environment_name: Some("Sandbox".to_string()),
            server: None,
            server_instance: None,
            snapshot_port: None,
            client_type: "WebClient".to_string(),
            user_id: None,
            session_id: -1,
            verbosity: "Full".to_string(),
            snappoints: vec![SnappointRecord {
                object_type: 8,
                object_id: 42,
                line0: 2569,
                condition: None,
            }],
            last_status: None,
            last_status_at: None,
            started_at: None,
            zip_path: None,
            finished_at: None,
            profile: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_makes_an_existing_store_folder_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("sessions");
        std::fs::create_dir(&store_dir).unwrap();
        std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        SessionStore::at(&store_dir)
            .save(&record(CTX_A, 1))
            .unwrap();
        let mode = std::fs::metadata(&store_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "mode is {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_a_store_folder_that_is_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(SessionStore::at(&link).save(&record(CTX_A, 1)).is_err());
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
    }

    #[test]
    fn save_load_list_and_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path().join("sessions"));
        assert!(store.list().unwrap().is_empty());
        store.save(&record(CTX_A, 10)).unwrap();
        store.save(&record(CTX_B, 20)).unwrap();

        assert_eq!(store.load(CTX_A).unwrap(), Some(record(CTX_A, 10)));
        let listed: Vec<_> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.debugging_context)
            .collect();
        assert_eq!(listed, [CTX_B, CTX_A]);
        assert_eq!(store.latest().unwrap().unwrap().debugging_context, CTX_B);

        assert!(store.remove(CTX_B).unwrap());
        assert!(!store.remove(CTX_B).unwrap());
        assert_eq!(store.load(CTX_B).unwrap(), None);
    }

    #[test]
    fn save_replaces_an_earlier_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path());
        let mut r = record(CTX_A, 10);
        store.save(&r).unwrap();
        r.note_status("Started", 100);
        r.note_status("Started", 160);
        store.save(&r).unwrap();
        let back = store.load(CTX_A).unwrap().unwrap();
        assert_eq!(back.started_at, Some(100));
        assert_eq!(back.last_status_at, Some(160));
        assert_eq!(back.seconds_since_started(700), Some(600));
    }

    #[test]
    fn a_context_that_is_not_a_guid_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path());
        for bad in [
            "../evil",
            "",
            "not-a-guid",
            " ed75bfc5-a198-4fe6-ad81-54b95d34965a",
        ] {
            assert!(store.load(bad).is_err(), "{bad:?}");
            assert!(store.save(&record(bad, 1)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_file_never_holds_a_token_field_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path());
        let path = store.save(&record(CTX_A, 1)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.to_ascii_lowercase().contains("token"), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_replaces_a_planted_link_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path().join("sessions"));
        std::fs::create_dir_all(store.dir()).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, store.dir().join(format!("{CTX_A}.json"))).unwrap();
        store.save(&record(CTX_A, 1)).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(store.load(CTX_A).unwrap(), Some(record(CTX_A, 1)));
    }

    #[test]
    fn list_skips_files_that_do_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::at(dir.path());
        store.save(&record(CTX_A, 1)).unwrap();
        std::fs::write(dir.path().join(format!("{CTX_B}.json")), "{").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].debugging_context, CTX_A);
    }

    #[test]
    fn concurrent_saves_of_one_record_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SessionStore::at(dir.path()));
        let rec = record(CTX_A, 10);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let store = std::sync::Arc::clone(&store);
                let rec = rec.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        store.save(&rec).expect("save");
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(store.load(CTX_A).unwrap().is_some());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );
    }
}
