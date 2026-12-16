//! The retry policy both HTTP download paths follow.

use std::time::Duration;

/// An HTTP attempt has five minutes. One command, including all dependency
/// waves, package locks, fallback feeds and retry sleeps, has ten.
pub const DOWNLOAD_LIMIT: Duration = Duration::from_secs(600);
pub(crate) const ATTEMPT_LIMIT: Duration = Duration::from_secs(300);

tokio::task_local! {
    static DEADLINE: tokio::time::Instant;
}

/// Share one absolute deadline down to the file rename. A timeout around a
/// single request would start the clock again for each dependency and retry.
pub async fn within_download_deadline<F: std::future::Future>(
    deadline: tokio::time::Instant,
    work: F,
) -> std::io::Result<F::Output> {
    let deadline = DEADLINE
        .try_with(|outer| deadline.min(*outer))
        .unwrap_or(deadline);
    if tokio::time::Instant::now() >= deadline {
        return Err(expired());
    }
    tokio::time::timeout_at(deadline, DEADLINE.scope(deadline, work))
        .await
        .map_err(|_| expired())
}

fn expired() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "symbol download command timed out",
    )
}

pub(crate) fn check_deadline() -> std::io::Result<()> {
    if DEADLINE
        .try_with(|end| tokio::time::Instant::now() >= *end)
        .unwrap_or(false)
    {
        return Err(expired());
    }
    Ok(())
}

/// Dropping a pending HTTP body skips async error handlers. Own the temporary
/// name from creation, so cancellation removes it too. A detached tokio::fs
/// create or rename could otherwise complete after its caller left.
pub(crate) struct PartialFile<'a>(pub &'a std::path::Path);

impl<'a> PartialFile<'a> {
    pub(crate) fn create(path: &'a std::path::Path) -> std::io::Result<(Self, tokio::fs::File)> {
        let file = std::fs::File::create_new(path)?;
        Ok((Self(path), tokio::fs::File::from_std(file)))
    }
}

impl Drop for PartialFile<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// Longest a server may push a retry out. A `Retry-After` beyond this, or a
/// backoff that grows past it, is clamped: a congestion signal must not stall
/// symbol download indefinitely.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Statuses worth retrying: rate limiting and the transient gateway failures.
/// Anything else is the server's answer, not a hiccup.
pub(crate) fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// How long to wait before `attempt`'s retry, `attempt` counting from zero.
///
/// The server's `Retry-After` wins when it sends a parseable one; otherwise
/// the wait doubles from 200ms per attempt. Either way it is capped at
/// [`MAX_RETRY_DELAY`].
pub(crate) fn retry_delay(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_millis(200 * (1u64 << attempt.min(16))))
        .min(MAX_RETRY_DELAY)
}

#[cfg(test)]
mod tests {
    use super::{is_retryable_status, retry_delay, MAX_RETRY_DELAY};
    use std::time::Duration;

    fn headers_with(retry_after: Option<&str>) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(value) = retry_after {
            headers.insert(
                reqwest::header::RETRY_AFTER,
                value.parse().expect("header value"),
            );
        }
        headers
    }

    #[test]
    fn only_rate_limiting_and_gateway_failures_are_retried() {
        for status in [429, 502, 503, 504] {
            assert!(is_retryable_status(status), "{status}");
        }
        for status in [200, 301, 400, 401, 403, 404, 500, 501] {
            assert!(!is_retryable_status(status), "{status}");
        }
    }

    #[test]
    fn backoff_doubles_from_two_hundred_milliseconds() {
        let headers = headers_with(None);
        assert_eq!(retry_delay(&headers, 0), Duration::from_millis(200));
        assert_eq!(retry_delay(&headers, 1), Duration::from_millis(400));
        assert_eq!(retry_delay(&headers, 2), Duration::from_millis(800));
    }

    #[test]
    fn a_parseable_retry_after_header_wins() {
        assert_eq!(
            retry_delay(&headers_with(Some("7")), 0),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn an_unparseable_retry_after_header_falls_back_to_the_backoff() {
        // HTTP also allows a date here, which this parser does not read.
        assert_eq!(
            retry_delay(&headers_with(Some("Wed, 21 Oct 2026 07:28:00 GMT")), 1),
            Duration::from_millis(400)
        );
    }

    #[test]
    fn neither_the_header_nor_the_backoff_can_exceed_the_cap() {
        assert_eq!(
            retry_delay(&headers_with(Some("86400")), 0),
            MAX_RETRY_DELAY
        );
        assert_eq!(retry_delay(&headers_with(None), 30), MAX_RETRY_DELAY);
    }
}
