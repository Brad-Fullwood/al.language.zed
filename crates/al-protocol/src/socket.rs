use std::path::{Path, PathBuf};

/// FNV-1a 64-bit hash — stable across Rust compiler versions.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;
    let mut hash = OFFSET;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Compute the deterministic local IPC endpoint for a project root.
///
/// The project path is canonicalized before hashing so that symlinks and
/// relative paths resolve to the same endpoint. On Unix the result is
/// `$XDG_RUNTIME_DIR/al-lsp/<hash>.sock` (with the platform fallbacks described
/// by `runtime_dir`); on Windows it is a named-pipe path of the form
/// `\\.\pipe\al-lsp-<user-scope-hash>-<project-hash>`.
///
/// If `XDG_RUNTIME_DIR` is unset, falls back (in order) to `/run/user/<uid>`
/// on Linux, `$TMPDIR` on macOS, and a per-user subdirectory of the system
/// temp dir everywhere else. An overlong runtime path is compacted beneath the
/// system temp directory with a stable scope hash so Unix `sockaddr_un`
/// pathname limits cannot turn daemon startup into an opaque timeout. Returns
/// `None` only if no usable endpoint can be formed (see `runtime_dir`).
pub fn socket_path(project_root: &Path) -> Option<PathBuf> {
    socket_path_with_runtime_dir(project_root, runtime_dir()?)
}

/// Like `socket_path` but accepts an explicit runtime directory.
/// Useful for testing without modifying environment variables.
pub fn socket_path_with_runtime_dir(
    project_root: &Path,
    runtime_dir: impl AsRef<str>,
) -> Option<PathBuf> {
    // Canonical paths keep aliases on one daemon. For a path that does not yet
    // exist, hash an absolute path so the socket can never resolve relative to
    // an attacker-controlled working directory.
    let canonical = project_root.canonicalize().unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|cwd| cwd.join(project_root))
            .unwrap_or_else(|_| project_root.to_path_buf())
    });
    let hash = format!("{:016x}", fnv1a64(canonical.as_os_str().as_encoded_bytes()));
    #[cfg(windows)]
    {
        // A per-user runtime directory is folded into the pipe name so two
        // users opening the same checkout do not contend for one daemon.
        // Named pipes are kernel objects, not filesystem entries, so the
        // runtime directory itself is never created or traversed here.
        let scope_hash = fnv1a64(runtime_dir.as_ref().as_bytes());
        Some(PathBuf::from(format!(
            r"\\.\pipe\al-lsp-{scope_hash:016x}-{hash}"
        )))
    }
    #[cfg(not(windows))]
    {
        let runtime_dir = runtime_dir.as_ref();
        let candidate = PathBuf::from(format!("{}/al-lsp/{}.sock", runtime_dir, hash));
        if unix_socket_path_fits(&candidate) {
            return Some(candidate);
        }

        // `sun_path` is only 104 bytes on the smallest supported Unix target
        // (macOS; Linux provides 108). Keep the caller's isolation boundary by
        // hashing the original runtime directory into a compact, owner-only
        // path. The daemon reasserts mode 0700 on the endpoint directory.
        let scope_hash = fnv1a64(runtime_dir.as_bytes());
        let compact = std::env::temp_dir()
            .join(format!("al-lsp-{scope_hash:016x}"))
            .join("al-lsp")
            .join(format!("{hash}.sock"));
        unix_socket_path_fits(&compact).then_some(compact)
    }
}

#[cfg(not(windows))]
fn unix_socket_path_fits(path: &Path) -> bool {
    // macOS has `sun_path[104]` and requires room for the trailing NUL.
    const MAX_PATH_BYTES: usize = 103;
    path.as_os_str().as_encoded_bytes().len() <= MAX_PATH_BYTES
}

/// The per-user directory the daemon endpoints and the handshake secret live
/// in, or `None` when no runtime directory can be determined.
///
/// The secret is per user rather than per project, so both sides agree on it
/// even when an overlong runtime path pushed one project's socket into the
/// compacted fallback.
#[must_use]
pub fn runtime_al_lsp_dir() -> Option<PathBuf> {
    Some(PathBuf::from(runtime_dir()?).join("al-lsp"))
}

/// Filesystem lock used to serialize daemon auto-start for one project.
///
/// The IPC endpoint itself is not a filesystem path on Windows, so the lock
/// always lives beneath the per-user runtime directory there.
pub(crate) fn spawn_lock_path(project_root: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let canonical = project_root.canonicalize().unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|cwd| cwd.join(project_root))
                .unwrap_or_else(|_| project_root.to_path_buf())
        });
        let hash = fnv1a64(canonical.as_os_str().as_encoded_bytes());
        Some(
            PathBuf::from(runtime_dir()?)
                .join("al-lsp")
                .join(format!("{hash:016x}.lock")),
        )
    }
    #[cfg(not(windows))]
    {
        Some(socket_path(project_root)?.with_extension("lock"))
    }
}

/// Resolve the runtime directory: prefer `XDG_RUNTIME_DIR` on Unix, fall back
/// on Linux to `/run/user/<uid>` read from `/proc/self/status` (avoids calling
/// `getuid()` via FFI), use `$TMPDIR` on macOS, and use `%LOCALAPPDATA%`/`%TEMP%`
/// on Windows. Returns `None` only if none of these can be determined at all.
fn runtime_dir() -> Option<String> {
    runtime_dir_from(std::env::var("XDG_RUNTIME_DIR").ok())
}

/// [`runtime_dir`] with the value of `XDG_RUNTIME_DIR` passed in, so tests
/// need not change the process environment.
fn runtime_dir_from(xdg_runtime_dir: Option<String>) -> Option<String> {
    #[cfg(unix)]
    if let Some(dir) = xdg_runtime_dir {
        return Some(dir);
    }
    #[cfg(not(unix))]
    let _ = xdg_runtime_dir;
    platform_runtime_dir()
}

/// Linux: `/run/user/<uid>`, with the uid read from `/proc/self/status`
/// (avoids calling `getuid()` via FFI).
#[cfg(target_os = "linux")]
fn platform_runtime_dir() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        // "Uid:\t<ruid>\t<euid>\t<suid>\t<fsuid>"
        if let Some(rest) = line.strip_prefix("Uid:") {
            let uid = rest.split_whitespace().next()?;
            let _: u64 = uid.parse().ok()?;
            return Some(format!("/run/user/{uid}"));
        }
    }
    None
}

/// Non-Linux platforms. macOS: the OS already provisions a private, per-user,
/// per-session temp directory in `$TMPDIR` (e.g. `/var/folders/xx/yyyy/T/`) —
/// the closest equivalent to Linux's `/run/user/<uid>`. `XDG_RUNTIME_DIR` is a
/// Linux/freedesktop convention that's normally unset on macOS, so relying on
/// it alone made the daemon (and everything routed through it — al-explorer,
/// MCP, Zed daemon-backed tasks) fail outright on macOS.
///
/// Last-resort fallback (any other Unix, or macOS without `$TMPDIR` set): a
/// per-user subdirectory of the system temp dir, so unrelated users on a
/// shared host don't collide on the same path. `ensure_private_dir`
/// (daemon/mod.rs) still re-asserts 0o700 on the final `al-lsp` directory and
/// fails loudly if it's owned by someone else, so this doesn't weaken the
/// single-owner guarantee even if the temp dir itself is world-writable.
#[cfg(not(target_os = "linux"))]
fn platform_runtime_dir() -> Option<String> {
    #[cfg(target_os = "macos")]
    if let Ok(dir) = std::env::var("TMPDIR") {
        let trimmed = dir.trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("TEMP")) {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir).display().to_string());
        }
    }

    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()?;
    if user.is_empty() {
        return None;
    }
    Some(format!("{}/{user}", std::env::temp_dir().display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a64_stable_known_value() {
        assert_eq!(fnv1a64(b"hello"), 0xa430d84680aabd0b);
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
    }

    #[test]
    fn runtime_dir_falls_back_without_xdg_runtime_dir() {
        assert!(
            runtime_dir_from(None).is_some(),
            "runtime_dir_from(None) must resolve a fallback when XDG_RUNTIME_DIR is unset"
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_prefers_xdg_runtime_dir() {
        assert_eq!(runtime_dir_from(Some("/x".into())), Some("/x".into()));
    }

    #[test]
    fn socket_path_is_deterministic() {
        let p = Path::new("/tmp");
        let path1 = socket_path_with_runtime_dir(p, "/tmp")
            .expect("socket_path_with_runtime_dir returned None");
        let path2 = socket_path_with_runtime_dir(p, "/tmp")
            .expect("socket_path_with_runtime_dir returned None");
        assert_eq!(path1, path2);
        #[cfg(not(windows))]
        assert!(path1.to_str().expect("valid UTF-8").ends_with(".sock"));
        #[cfg(windows)]
        assert!(path1
            .to_str()
            .expect("valid UTF-8")
            .starts_with(r"\\.\pipe\al-lsp-"));
        #[cfg(not(windows))]
        {
            let filename = path1
                .file_name()
                .expect("has filename")
                .to_str()
                .expect("valid UTF-8");
            let hash_part = filename.strip_suffix(".sock").expect("ends with .sock");
            assert_eq!(hash_part.len(), 16);
            assert!(hash_part.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn socket_path_different_runtime_dirs_differ() {
        let p = Path::new("/tmp");
        let path_a = socket_path_with_runtime_dir(p, "/run/user/1000").expect("returns Some");
        let path_b = socket_path_with_runtime_dir(p, "/run/user/1001").expect("returns Some");
        assert_ne!(path_a, path_b);
        #[cfg(not(windows))]
        {
            assert!(path_a.starts_with("/run/user/1000/al-lsp/"));
            assert!(path_b.starts_with("/run/user/1001/al-lsp/"));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn socket_path_compacts_overlong_runtime_directory_without_losing_scope() {
        let long_a = format!("/tmp/{}/runtime", "a".repeat(160));
        let long_b = format!("/tmp/{}/runtime", "b".repeat(160));
        let path_a =
            socket_path_with_runtime_dir(Path::new("/tmp/project"), &long_a).expect("compact path");
        let path_b =
            socket_path_with_runtime_dir(Path::new("/tmp/project"), &long_b).expect("compact path");

        assert!(unix_socket_path_fits(&path_a), "{}", path_a.display());
        assert!(unix_socket_path_fits(&path_b), "{}", path_b.display());
        assert_ne!(
            path_a, path_b,
            "runtime isolation scope must affect fallback"
        );
        assert!(
            !path_a.starts_with(&long_a),
            "overlong runtime path must be compacted"
        );
    }
}
