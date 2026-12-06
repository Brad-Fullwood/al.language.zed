//! The check that the AL extension and this `al-lsp` come from the same build.
//!
//! The Zed extension passes `--extension-build <version>+git.<commit>[.dirty]`
//! on every launch it builds. After `make install` the extension runs
//! `dev/al-lsp`. Without that it runs the release download for its version.
//! A stale `al-lsp` used to run silently against a newer extension. Here the
//! binary compares version and commit with its own (the version only for a
//! release download) and records one warning on a mismatch. No flag (an older extension, another editor) means no check.
//! Unknown flags are ignored by the argument scan in `bin/al-lsp.rs`, so an
//! older `al-lsp` started with this flag still starts.

use std::path::Path;
use std::sync::OnceLock;

use al_protocol::identity::BuildIdentity;

/// The launch flag the extension passes.
pub const FLAG: &str = "--extension-build";

/// The value following [`FLAG`] in `args`, if any.
pub fn flag_value(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|arg| arg == FLAG)?;
    args.get(at + 1)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

/// `args` without every [`FLAG`] and the value after it. A [`FLAG`] at the
/// end has no value and is dropped alone. Other arguments keep their order.
pub fn without_flag(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == FLAG {
            rest.next();
        } else {
            kept.push(arg.clone());
        }
    }
    kept
}

/// The arguments `--official-lsp` forwards to the official server: `args`
/// without the extension build pair, `--official-lsp` and `--stdio`.
pub fn official_lsp_forward_args(args: &[String]) -> Vec<String> {
    without_flag(args)
        .into_iter()
        .filter(|a| a.as_str() != "--official-lsp" && a.as_str() != "--stdio")
        .collect()
}

/// An extension build stamp split into its parts.
#[derive(Debug, PartialEq, Eq)]
struct Stamp<'a> {
    version: &'a str,
    commit: Option<&'a str>,
}

/// `0.4.0+git.1a2b3c4d5e6f.dirty` -> version `0.4.0`, commit `1a2b3c4d5e6f`.
/// A stamp without `+git.` (built outside git) has no commit.
fn parse_extension_stamp(stamp: &str) -> Stamp<'_> {
    let (version, rest) = stamp.split_once('+').unwrap_or((stamp, ""));
    let commit = rest
        .strip_prefix("git.")
        .map(|tail| tail.split('.').next().unwrap_or(tail))
        .filter(|commit| !commit.is_empty());
    Stamp { version, commit }
}

/// This binary's commit from its build tag: `git:<commit>` or
/// `git:<commit>-dirty+bin:<hash>`. `None` for `bin:<hash>`.
fn own_commit(build: &str) -> Option<&str> {
    let tail = build.strip_prefix("git:")?;
    let end = tail.find(['-', '+']).unwrap_or(tail.len());
    Some(&tail[..end]).filter(|commit| !commit.is_empty())
}

/// The directory name prefix of a release download: the extension unpacks
/// release `v<version>` into `al-lsp-v<version>` in its work directory
/// (`RELEASE_DIR_PREFIX` plus the tag in `src/lib.rs` of the extension).
pub const RELEASE_DIR_PREFIX: &str = "al-lsp-v";

/// The repository a user clones a release tag from.
const REPO_URL: &str = "https://github.com/Brad-Fullwood/al.language.zed";

/// Whether `exe` sits in a release download directory.
fn is_release_download(exe: &Path) -> bool {
    exe.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(RELEASE_DIR_PREFIX))
}

/// The warning to show when `args` carry an extension stamp that differs from
/// `own`. `None` when they agree or there is no flag. A release download is
/// built from the tag while the extension is built from whatever the clone has
/// checked out, so for it only the version is compared. Elsewhere the commit is
/// compared too. The dirty marker is not compared: the commit is what moves
/// between builds.
pub fn mismatch_message(args: &[String], own: &BuildIdentity, exe: &Path) -> Option<String> {
    mismatch_message_on(args, own, exe, cfg!(windows))
}

/// [`mismatch_message`] for a given platform. `make install` does not run on
/// Windows, so the Windows text names a release tag clone instead.
fn mismatch_message_on(
    args: &[String],
    own: &BuildIdentity,
    exe: &Path,
    windows: bool,
) -> Option<String> {
    let stamp = flag_value(args)?;
    let ext = parse_extension_stamp(stamp);
    let release = is_release_download(exe);
    let commit_differs = match (ext.commit, own_commit(&own.build)) {
        (Some(ext_commit), Some(own_commit)) => !release && ext_commit != own_commit,
        _ => false,
    };
    if ext.version == own.version && !commit_differs {
        return None;
    }
    let head = format!(
        "al-lsp {} ({}) at {} does not match the AL extension {stamp}.",
        own.version,
        own.build,
        exe.display()
    );
    let clone_tag = |version: &str| {
        format!(
            "`git clone --recurse-submodules --branch v{version} {REPO_URL}`, then run \
             `zed: install dev extension` in Zed and choose that clone"
        )
    };
    Some(if release {
        format!(
            "{head} It is the release download. Install the extension from the release \
             tag of this al-lsp: {}.",
            clone_tag(&own.version)
        )
    } else if windows {
        format!(
            "{head} `make install` does not run on Windows. Delete {} and restart the \
             language server so the extension downloads its release, with the extension \
             cloned from that release tag: {}.",
            exe.display(),
            clone_tag(ext.version)
        )
    } else {
        format!(
            "{head} Click Rebuild on the AL extension in Zed's Extensions panel (or run \
             `zed: install dev extension` and choose the clone), then run `make install` \
             in the extension repo so both come from the same commit (uninstalling the \
             extension in Zed wipes its work directory, so run `make install` afterward). \
             To use the release download instead, delete {} and restart the language server.",
            exe.display()
        )
    })
}

static STARTUP_WARNING: OnceLock<String> = OnceLock::new();

/// Remember the warning so `initialized` can show it to the editor once.
pub fn set_startup_warning(message: String) {
    let _ = STARTUP_WARNING.set(message);
}

/// The warning recorded at start, if any.
pub fn startup_warning() -> Option<&'static str> {
    STARTUP_WARNING.get().map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own() -> BuildIdentity {
        BuildIdentity {
            version: "0.4.0".to_string(),
            build: "git:aaaaaaaaaaaa".to_string(),
        }
    }

    fn check(stamp: Option<&str>, own: &BuildIdentity) -> Option<String> {
        check_at(stamp, own, "/home/u/.local/bin/al-lsp", false)
    }

    fn check_at(
        stamp: Option<&str>,
        own: &BuildIdentity,
        exe: &str,
        windows: bool,
    ) -> Option<String> {
        let mut args = vec!["--stdio".to_string()];
        if let Some(stamp) = stamp {
            args.extend([FLAG.to_string(), stamp.to_string()]);
        }
        mismatch_message_on(&args, own, Path::new(exe), windows)
    }

    const RELEASE_EXE: &str = "/home/u/.local/share/zed/extensions/work/al/al-lsp-v0.4.0/al-lsp";

    #[test]
    fn a_release_download_compares_the_version_only() {
        assert_eq!(
            check_at(Some("0.4.0+git.bbbbbbbbbbbb"), &own(), RELEASE_EXE, false),
            None
        );
        assert_eq!(
            check_at(Some("0.4.0+git.bbbbbbbbbbbb"), &own(), RELEASE_EXE, true),
            None
        );
    }

    #[test]
    fn a_release_download_at_another_version_names_the_tag_clone() {
        for windows in [false, true] {
            let message = check_at(Some("0.5.0+git.aaaaaaaaaaaa"), &own(), RELEASE_EXE, windows)
                .expect("mismatch");
            assert!(
                message.contains("git clone --recurse-submodules --branch v0.4.0 "),
                "{message}"
            );
            assert!(message.contains("zed: install dev extension"), "{message}");
            assert!(!message.contains("make install"), "{message}");
        }
    }

    #[test]
    fn the_dev_route_on_windows_names_no_make_install() {
        let exe = "C:/Users/u/AppData/Local/Zed/extensions/work/al/dev/al-lsp.exe";
        let message =
            check_at(Some("0.4.0+git.bbbbbbbbbbbb"), &own(), exe, true).expect("mismatch");
        assert!(!message.contains("Run `make install`"), "{message}");
        assert!(message.contains("does not run on Windows"), "{message}");
        assert!(message.contains(&format!("Delete {exe} ")), "{message}");
        assert!(
            message.contains("git clone --recurse-submodules --branch v0.4.0 "),
            "{message}"
        );
    }

    #[test]
    fn equal_version_and_commit_is_silent() {
        assert_eq!(check(Some("0.4.0+git.aaaaaaaaaaaa"), &own()), None);
        assert_eq!(check(Some("0.4.0+git.aaaaaaaaaaaa.dirty"), &own()), None);
    }

    #[test]
    fn a_different_version_warns_with_both_builds_and_the_path() {
        let message = check(Some("0.5.0+git.aaaaaaaaaaaa"), &own()).expect("mismatch");
        assert!(message.contains("0.4.0 (git:aaaaaaaaaaaa)"), "{message}");
        assert!(message.contains("/home/u/.local/bin/al-lsp"), "{message}");
        assert!(message.contains("0.5.0+git.aaaaaaaaaaaa"), "{message}");
        assert!(message.contains("make install"), "{message}");
        assert!(message.contains("zed: install dev extension"), "{message}");
        assert!(
            message.find("zed: install dev extension") < message.find("make install"),
            "dev extension install must be named before make install: {message}"
        );
        assert!(!message.contains("PATH"), "{message}");
        assert!(
            message.contains("delete /home/u/.local/bin/al-lsp "),
            "{message}"
        );
    }

    #[test]
    fn a_different_commit_warns_at_the_same_version() {
        assert!(check(Some("0.4.0+git.bbbbbbbbbbbb"), &own()).is_some());
        let dirty_own = BuildIdentity {
            version: "0.4.0".to_string(),
            build: "git:aaaaaaaaaaaa-dirty+bin:00ff".to_string(),
        };
        assert_eq!(check(Some("0.4.0+git.aaaaaaaaaaaa"), &dirty_own), None);
        assert!(check(Some("0.4.0+git.bbbbbbbbbbbb"), &dirty_own).is_some());
    }

    #[test]
    fn no_flag_or_no_commit_to_compare_is_silent() {
        assert_eq!(check(None, &own()), None);
        assert_eq!(check(Some("0.4.0"), &own()), None);
        let binary_only = BuildIdentity {
            version: "0.4.0".to_string(),
            build: "bin:00ff".to_string(),
        };
        assert_eq!(check(Some("0.4.0+git.aaaaaaaaaaaa"), &binary_only), None);
    }

    #[test]
    fn a_flag_without_a_value_is_ignored() {
        let args = vec![FLAG.to_string()];
        assert_eq!(flag_value(&args), None);
    }

    #[test]
    fn without_flag_drops_the_extension_build_pair() {
        let args =
            ["--official-lsp", "--extension-build", "0.5.0+git.a", "--x"].map(str::to_string);
        assert_eq!(without_flag(&args), ["--official-lsp", "--x"]);
    }

    #[test]
    fn without_flag_keeps_args_without_the_flag() {
        let args = ["--stdio"].map(str::to_string);
        assert_eq!(without_flag(&args), ["--stdio"]);
    }

    #[test]
    fn official_lsp_forward_args_drops_the_extension_build_pair_and_mode_flags() {
        let args = [
            "--official-lsp",
            "--stdio",
            "--extension-build",
            "0.5.0+git.abc",
            "--x",
        ]
        .map(str::to_string);
        assert_eq!(official_lsp_forward_args(&args), ["--x"]);
    }

    #[test]
    fn official_lsp_forward_args_keeps_other_args() {
        let args = ["--official-lsp", "--y", "1"].map(str::to_string);
        assert_eq!(official_lsp_forward_args(&args), ["--y", "1"]);
    }
}
