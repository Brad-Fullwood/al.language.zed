//! How long a connect waits for a daemon that is being started.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

/// Milliseconds one daemon gets to open its endpoint.
pub const START_TIMEOUT_ENV: &str = "AL_DAEMON_START_TIMEOUT_MS";

const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the process that starts a daemon renews its lock file, well
/// inside `STALE_LOCK_AGE`.
const LOCK_RENEWAL: Duration = Duration::from_secs(5);

/// A positive number of milliseconds from the environment.
pub(super) fn millis_from_env(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
}

/// The time one connect may take: the allowance for a daemon to start, and the
/// caller's own limit on the whole connect when it has one.
#[derive(Clone, Copy)]
pub(super) struct ConnectBudget {
    allowance: Duration,
    deadline: Option<Instant>,
}

impl ConnectBudget {
    /// `limit` is what the caller gives the whole connect, counted from now.
    pub(super) fn new(limit: Option<Duration>) -> Self {
        Self::with_allowance(
            millis_from_env(START_TIMEOUT_ENV).unwrap_or(DEFAULT_START_TIMEOUT),
            limit,
        )
    }

    pub(super) fn with_allowance(allowance: Duration, limit: Option<Duration>) -> Self {
        Self {
            allowance,
            // A limit past what the clock can hold is no limit.
            deadline: limit.and_then(|limit| Instant::now().checked_add(limit)),
        }
    }

    /// `wanted`, or what is left of the caller's limit when that is less.
    pub(super) fn cap(&self, wanted: Duration) -> Duration {
        match self.deadline {
            Some(deadline) => wanted.min(deadline.saturating_duration_since(Instant::now())),
            None => wanted,
        }
    }

    /// Start the clock for one daemon.
    pub(super) fn start_wait(&self) -> StartWait {
        let now = Instant::now();
        let limit = self.cap(self.allowance);
        StartWait {
            started: now,
            limit,
            cut_short: limit < self.allowance,
            renewed: now,
        }
    }
}

/// The wait for one daemon to open its endpoint.
pub(super) struct StartWait {
    started: Instant,
    limit: Duration,
    /// The caller's limit ends this wait before the allowance does.
    cut_short: bool,
    renewed: Instant,
}

impl StartWait {
    pub(super) fn is_over(&self) -> bool {
        self.started.elapsed() >= self.limit
    }

    /// Keep the lock file of this start from reading as one left by a process
    /// that died, however long the allowance is.
    pub(super) fn renew_lock(&mut self, lock_path: &Path) {
        if self.renewed.elapsed() < LOCK_RENEWAL {
            return;
        }
        self.renewed = Instant::now();
        if let Ok(lock) = std::fs::OpenOptions::new().write(true).open(lock_path) {
            let _ = lock.set_modified(SystemTime::now());
        }
    }

    /// The error for a wait that ended without an endpoint. `outcome` says
    /// what became of the daemon.
    pub(super) fn timed_out(&self, endpoint: &Path, outcome: &str) -> String {
        let advice = if self.cut_short {
            "The time limit of the command (--timeout-ms or AL_REQUEST_TIMEOUT_MS) ended the wait."
                .to_string()
        } else {
            format!("Raise {START_TIMEOUT_ENV} to wait longer.")
        };
        format!(
            "The al-lsp daemon had not opened its endpoint {} after {:.1}s. {outcome} {advice} Its \
             log is {}",
            endpoint.display(),
            self.started.elapsed().as_secs_f64(),
            al_types::log_path::log_path().display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_of_the_caller_bounds_every_part_of_the_connect() {
        let budget =
            ConnectBudget::with_allowance(Duration::from_secs(60), Some(Duration::from_millis(40)));
        assert!(budget.cap(Duration::from_secs(10)) <= Duration::from_millis(40));
        let wait = budget.start_wait();
        assert!(wait.cut_short && !wait.is_over());
        std::thread::sleep(Duration::from_millis(50));
        assert!(wait.is_over());
        assert_eq!(budget.cap(Duration::from_secs(10)), Duration::ZERO);
        // A second daemon of the same connect gets no new time.
        assert!(budget.start_wait().is_over());
    }

    #[test]
    fn without_a_limit_each_daemon_gets_the_whole_allowance() {
        let budget = ConnectBudget::with_allowance(Duration::from_secs(60), None);
        assert_eq!(
            budget.cap(Duration::from_secs(1000)),
            Duration::from_secs(1000)
        );
        assert!(!budget.start_wait().cut_short);
        assert!(
            !ConnectBudget::with_allowance(Duration::from_secs(1), Some(Duration::MAX))
                .start_wait()
                .cut_short
        );
    }

    #[test]
    fn a_renewed_lock_is_new_again_and_a_missing_one_stays_missing() {
        let dir = std::env::temp_dir().join(format!("al-lock-renewal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create a directory");
        let lock = dir.join("start.lock");
        std::fs::write(&lock, "pid=1").expect("write the lock");
        let old = SystemTime::now() - Duration::from_secs(25);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&lock)
            .and_then(|file| file.set_modified(old))
            .expect("age the lock");

        let mut wait = ConnectBudget::with_allowance(Duration::from_secs(60), None).start_wait();
        wait.renewed -= LOCK_RENEWAL;
        wait.renew_lock(&lock);
        let age = std::fs::metadata(&lock)
            .and_then(|meta| meta.modified())
            .expect("read the lock time")
            .elapsed()
            .expect("the lock is not from the future");
        assert!(age < Duration::from_secs(5), "{age:?}");

        std::fs::remove_file(&lock).expect("remove the lock");
        wait.renewed -= LOCK_RENEWAL;
        wait.renew_lock(&lock);
        assert!(!lock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
