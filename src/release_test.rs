//! Unit tests for the release-selection and checksum logic in `lib.rs`.
//!
//! These cover the part of `find_or_download_binary` that decides *what* to
//! run, using synthetic files without a network or a Zed host.

use crate::{
    check_bridge_files, check_stage_files, checksums_asset, commit_release_dir, expected_sha256,
    install_release, is_safe_version, prune_release_dirs_in, read_checksum_listing,
    read_listing_from, read_stage_digests, release_tag, staging_dir_name,
};
use std::{fs, path::Path};
use zed_extension_api as zed;

#[test]
fn the_release_tag_is_v_plus_the_cargo_version() {
    assert_eq!(release_tag("0.4.0+git.aaaaaaaaaaaa.dirty"), "v0.4.0");
    assert_eq!(release_tag("0.4.0"), "v0.4.0");
}

#[test]
fn checksums_are_looked_up_by_the_archive_qualified_file_name() {
    let listing = "\
1111111111111111111111111111111111111111111111111111111111111111  al-linux-x86_64.tar.gz/al-lsp
2222222222222222222222222222222222222222222222222222222222222222  al-linux-x86_64.tar.gz/al-explorer
3333333333333333333333333333333333333333333333333333333333333333  al-windows-x86_64.zip/al-lsp.exe
";
    assert_eq!(
        expected_sha256(listing, "al-linux-x86_64.tar.gz/al-lsp"),
        Some("1111111111111111111111111111111111111111111111111111111111111111")
    );
    assert_eq!(
        expected_sha256(listing, "al-windows-x86_64.zip/al-lsp.exe"),
        Some("3333333333333333333333333333333333333333333333333333333333333333")
    );
    // The same binary name under a different archive must not match, or one
    // platform's digest would be accepted for another's download.
    assert_eq!(expected_sha256(listing, "al-lsp"), None);
    assert_eq!(
        expected_sha256(listing, "al-macos-aarch64.tar.gz/al-lsp"),
        None
    );
}

/// PowerShell writes CRLF, and `sha256sum --binary` writes ` *` as the
/// separator. Both appear in the release pipeline.
#[test]
fn checksum_parsing_accepts_crlf_and_binary_mode_separators() {
    let listing = "4444444444444444444444444444444444444444444444444444444444444444 *al-windows-x86_64.zip/al-lsp.exe\r\n";
    assert_eq!(
        expected_sha256(listing, "al-windows-x86_64.zip/al-lsp.exe"),
        Some("4444444444444444444444444444444444444444444444444444444444444444")
    );
}

#[test]
fn a_malformed_digest_is_not_accepted_as_a_checksum() {
    for listing in [
        "notahash  al-linux-x86_64.tar.gz/al-lsp\n",
        "11111111  al-linux-x86_64.tar.gz/al-lsp\n",
        "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  al-linux-x86_64.tar.gz/al-lsp\n",
        "al-linux-x86_64.tar.gz/al-lsp\n",
        "",
    ] {
        assert_eq!(
            expected_sha256(listing, "al-linux-x86_64.tar.gz/al-lsp"),
            None,
            "accepted a malformed line: {listing:?}"
        );
    }
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn bridge_listing() -> String {
    format!(
        "{}  al-linux-x86_64.tar.gz/al-lsp\n{}  al-linux-x86_64.tar.gz/bridge/AlBridge.dll\n",
        digest(b"server"),
        digest(b"bridge"),
    )
}

/// al-lsp loads the bridge into its own process, so a substituted bridge in an
/// otherwise good archive must not pass.
#[test]
fn a_changed_bridge_assembly_is_refused() {
    let files = vec![("bridge/AlBridge.dll".to_string(), b"substituted".to_vec())];
    let error = check_bridge_files(&bridge_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("a substituted bridge must be refused");
    assert!(error.contains("Checksum mismatch"), "{error}");
}

#[test]
fn a_bridge_file_the_listing_does_not_name_is_refused() {
    let files = vec![
        ("bridge/AlBridge.dll".to_string(), b"bridge".to_vec()),
        ("bridge/Extra.dll".to_string(), b"added".to_vec()),
    ];
    let error = check_bridge_files(&bridge_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("an unlisted assembly must be refused");
    assert!(error.contains("bridge/Extra.dll"), "{error}");
}

#[test]
fn a_listed_bridge_file_that_was_not_extracted_is_refused() {
    let error = check_bridge_files(&bridge_listing(), "al-linux-x86_64.tar.gz", &[])
        .expect_err("a missing bridge must be refused");
    assert!(error.contains("not extracted"), "{error}");
}

#[test]
fn the_listed_bridge_passes() {
    let files = vec![("bridge/AlBridge.dll".to_string(), b"bridge".to_vec())];
    assert_eq!(
        check_bridge_files(&bridge_listing(), "al-linux-x86_64.tar.gz", &files),
        Ok(())
    );
}

/// A listing with no `bridge/` entry cannot vouch for the bridge, so the
/// bridge is refused rather than loaded unchecked.
#[test]
fn a_listing_without_bridge_entries_is_refused() {
    let listing = format!("{}  al-linux-x86_64.tar.gz/al-lsp\n", digest(b"server"));
    let files = vec![("bridge/AlBridge.dll".to_string(), b"anything".to_vec())];
    let error = check_bridge_files(&listing, "al-linux-x86_64.tar.gz", &files)
        .expect_err("a listing without bridge entries must be refused");
    assert!(error.contains("al-linux-x86_64.tar.gz/bridge/"), "{error}");
}

fn stage_listing() -> String {
    let archive = "al-linux-x86_64.tar.gz";
    format!(
        "{}  {archive}/LICENSE\n{}  {archive}/al-explorer\n{}  {archive}/al-lsp\n{}  {archive}/bridge/AlBridge.dll\n",
        digest(b"license"),
        digest(b"explorer"),
        digest(b"server"),
        digest(b"bridge"),
    )
}

fn stage_files() -> Vec<(String, String)> {
    vec![
        ("LICENSE".to_string(), digest(b"license")),
        ("al-explorer".to_string(), digest(b"explorer")),
        ("al-lsp".to_string(), digest(b"server")),
        ("bridge/AlBridge.dll".to_string(), digest(b"bridge")),
    ]
}

#[test]
fn the_published_archive_passes_the_whole_stage_check() {
    assert_eq!(
        check_stage_files(&stage_listing(), "al-linux-x86_64.tar.gz", &stage_files()),
        Ok(())
    );
}

/// The release notes say every file of the download is checked, so a root file
/// that is not a program counts as well.
#[test]
fn a_missing_license_is_refused() {
    let mut files = stage_files();
    files.retain(|(name, _)| name != "LICENSE");
    let error = check_stage_files(&stage_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("a listed file that was not extracted must be refused");
    assert!(error.contains("LICENSE"), "{error}");
    assert!(error.contains("not extracted"), "{error}");
}

#[test]
fn a_changed_license_is_refused() {
    let mut files = stage_files();
    files[0].1 = digest(b"other terms");
    let error = check_stage_files(&stage_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("a changed root file must be refused");
    assert!(error.contains("Checksum mismatch for LICENSE"), "{error}");
}

#[test]
fn a_root_file_the_listing_does_not_name_is_refused() {
    let mut files = stage_files();
    files.push(("extra-tool".to_string(), digest(b"added")));
    let error = check_stage_files(&stage_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("an unlisted root file must be refused");
    assert!(
        error.contains("al-linux-x86_64.tar.gz/extra-tool"),
        "{error}"
    );
}

#[test]
fn a_changed_program_is_refused_by_the_whole_stage_check() {
    let mut files = stage_files();
    files[2].1 = digest(b"substituted");
    let error = check_stage_files(&stage_listing(), "al-linux-x86_64.tar.gz", &files)
        .expect_err("a changed al-lsp must be refused");
    assert!(error.contains("Checksum mismatch for al-lsp"), "{error}");
}

#[test]
fn a_stage_listing_without_bridge_entries_is_refused() {
    let listing = format!("{}  al-linux-x86_64.tar.gz/al-lsp\n", digest(b"server"));
    let files = vec![("al-lsp".to_string(), digest(b"server"))];
    let error = check_stage_files(&listing, "al-linux-x86_64.tar.gz", &files)
        .expect_err("a listing without bridge entries must be refused");
    assert!(error.contains("al-linux-x86_64.tar.gz/bridge/"), "{error}");
}

/// The walk gives paths relative to the archive root with their digests, and
/// leaves out the downloaded listing itself.
#[test]
fn the_stage_walk_hashes_every_file_and_skips_the_listing() {
    let root = scratch_dir("stage-walk");
    fs::create_dir_all(format!("{root}/bridge")).expect("the bridge directory is created");
    fs::write(format!("{root}/al-lsp"), b"server").expect("al-lsp is written");
    fs::write(format!("{root}/LICENSE"), b"license").expect("LICENSE is written");
    fs::write(format!("{root}/bridge/AlBridge.dll"), b"bridge").expect("the bridge is written");
    fs::write(format!("{root}/binary-checksums.txt"), b"listing").expect("the listing is written");
    // Larger than one read block, so the block loop is exercised.
    let large = vec![7u8; 200_000];
    fs::write(format!("{root}/al-explorer"), &large).expect("al-explorer is written");

    let mut files = read_stage_digests(&root).expect("the stage is read");
    files.sort();

    assert_eq!(
        files,
        vec![
            ("LICENSE".to_string(), digest(b"license")),
            ("al-explorer".to_string(), digest(&large)),
            ("al-lsp".to_string(), digest(b"server")),
            ("bridge/AlBridge.dll".to_string(), digest(b"bridge")),
        ]
    );
    fs::remove_dir_all(&root).expect("the scratch directory is removed");
}

#[cfg(unix)]
#[test]
fn the_stage_walk_refuses_a_link() {
    let root = scratch_dir("stage-link");
    fs::create_dir_all(&root).expect("the stage is created");
    fs::write(format!("{root}/al-lsp"), b"server").expect("al-lsp is written");
    std::os::unix::fs::symlink("/etc/hostname", format!("{root}/notes"))
        .expect("the link is created");

    let error = read_stage_digests(&root).expect_err("a link in the stage must be refused");

    assert!(error.contains("is a link"), "{error}");
    fs::remove_dir_all(&root).expect("the scratch directory is removed");
}

#[test]
fn a_release_without_binary_checksums_is_refused() {
    let release = zed::GithubRelease {
        version: "v0.5.0".to_string(),
        assets: vec![zed::GithubReleaseAsset {
            name: "al-linux-x86_64.tar.gz".to_string(),
            download_url: String::new(),
        }],
    };
    let Err(error) = checksums_asset(&release) else {
        panic!("a release without binary-checksums.txt must be refused");
    };
    assert!(error.contains("binary-checksums.txt"), "{error}");
}

#[test]
fn a_dotdot_version_is_unsafe() {
    assert!(!is_safe_version(".."));
    assert!(!is_safe_version("v1..2"));
    assert!(is_safe_version("v0.5.0"));
}

/// A scratch directory under the system temp dir, cleared before use. Each test
/// passes its own name, so parallel tests do not share a directory.
fn scratch_dir(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("al-zed-{name}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("the scratch directory can be removed");
    }
    dir.to_string_lossy().into_owned()
}

fn cached_release(name: &str) -> String {
    let root = scratch_dir(name);
    fs::create_dir_all(format!("{root}/bridge")).unwrap();
    for (path, body) in [
        ("al-lsp", "server"),
        ("al-explorer", "explorer"),
        ("bridge/AlBridge.dll", "bridge"),
        ("bridge/AlBridge.runtimeconfig.json", "config"),
        ("LICENSE", "license"),
    ] {
        fs::write(format!("{root}/{path}"), body).unwrap();
    }
    let listing = format!(
        "{}{}  al-linux-x86_64.tar.gz/bridge/AlBridge.runtimeconfig.json\n",
        stage_listing(),
        digest(b"config")
    );
    fs::write(format!("{root}/binary-checksums.txt"), listing).unwrap();
    root
}

fn reusable(dir: &str) -> bool {
    crate::AlExtension::downloaded_release(dir, zed::Os::Linux, "al-linux-x86_64.tar.gz").is_some()
}

#[test]
fn a_cache_with_a_truncated_binary_is_repaired_even_with_both_programs_present() {
    let root = cached_release("truncated-program");
    assert!(reusable(&root));
    fs::write(format!("{root}/al-lsp"), b"").unwrap();
    assert!(!reusable(&root));
    fs::write(format!("{root}/al-lsp"), b"serv").unwrap();
    assert!(!reusable(&root));
    fs::write(format!("{root}/al-lsp"), b"server").unwrap();
    fs::write(format!("{root}/al-explorer"), b"tampered").unwrap();
    assert!(!reusable(&root));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_cache_needs_the_verified_bridge_and_listing() {
    let root = cached_release("missing-bridge");
    assert!(reusable(&root));
    fs::remove_file(format!("{root}/bridge/AlBridge.dll")).unwrap();
    assert!(!reusable(&root));
    fs::write(format!("{root}/bridge/AlBridge.dll"), b"bridge").unwrap();
    fs::remove_file(format!("{root}/binary-checksums.txt")).unwrap();
    assert!(!reusable(&root));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_session_rechecks_the_cache_when_another_tool_or_the_listing_changes() {
    let root = cached_release("session-cache");
    let cached = crate::CachedRelease::snapshot(&root).unwrap();
    assert_eq!(
        cached.unchanged_path(zed::Os::Linux),
        Some(format!("{root}/al-lsp"))
    );
    assert!(crate::AlExtension::downloaded_release(
        &root,
        zed::Os::Linux,
        "al-linux-aarch64.tar.gz"
    )
    .is_none());
    fs::write(format!("{root}/al-explorer"), b"x").unwrap();
    assert!(cached.unchanged_path(zed::Os::Linux).is_none());
    fs::write(format!("{root}/al-explorer"), b"explorer").unwrap();
    let cached = crate::CachedRelease::snapshot(&root).unwrap();
    fs::write(format!("{root}/binary-checksums.txt"), b"partial").unwrap();
    assert!(cached.unchanged_path(zed::Os::Linux).is_none());
    assert!(!reusable(&root));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_repair_keeps_the_old_directory_until_a_verified_copy_can_replace_it() {
    let root = cached_release("cache-repair");
    let binary = format!("{root}/al-lsp");
    fs::write(&binary, b"damaged").unwrap();
    let offline = install_release(
        &root,
        |_| Err("offline".into()),
        reusable,
        |_, _| unreachable!(),
    );
    assert_eq!(offline.unwrap_err(), "offline");
    assert_eq!(fs::read(&binary).unwrap(), b"damaged");

    let fresh = cached_release("cache-repair-source");
    install_release(
        &root,
        |stage| {
            for entry in fs::read_dir(&fresh).unwrap() {
                let entry = entry.unwrap();
                fs::rename(entry.path(), Path::new(stage).join(entry.file_name())).unwrap();
            }
            assert!(reusable(stage));
            Ok(())
        },
        reusable,
        |_, _| unreachable!(),
    )
    .unwrap();
    assert!(reusable(&root));
    fs::remove_dir_all(format!("{root}.partial-repair")).unwrap();
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir(fresh).unwrap();
}

/// A release directory is complete when it holds both programs.
fn complete(dir: &str) -> bool {
    Path::new(&format!("{dir}/al-lsp")).is_file()
        && Path::new(&format!("{dir}/al-explorer")).is_file()
}

/// Stage a release that names its writer in both programs, pausing between
/// the two files so that two writers overlap.
fn stage_as(writer: &'static str) -> impl FnOnce(&str) -> zed::Result<()> {
    move |staging: &str| {
        fs::create_dir_all(staging).map_err(|e| e.to_string())?;
        fs::write(format!("{staging}/al-lsp"), writer).map_err(|e| e.to_string())?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::write(format!("{staging}/al-explorer"), writer).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[test]
fn two_instances_installing_the_same_release_leave_one_whole_release() {
    let root = scratch_dir("install-race");
    fs::create_dir_all(&root).unwrap();
    let version_dir = format!("{root}/al-lsp-v0.5.2");
    let partial = format!("{version_dir}.partial-interrupted");
    fs::create_dir(&partial).unwrap();
    fs::write(format!("{partial}/al-lsp"), "unfinished").unwrap();
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let installs: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|writer| {
            let start = std::sync::Arc::clone(&start);
            let version_dir = version_dir.clone();
            std::thread::spawn(move || {
                start.wait();
                install_release(&version_dir, stage_as(writer), complete, |_, _| Ok(()))
            })
        })
        .collect();
    for install in installs {
        install
            .join()
            .unwrap()
            .expect("each instance ends with a release");
    }

    let server = fs::read_to_string(format!("{version_dir}/al-lsp")).unwrap();
    let explorer = fs::read_to_string(format!("{version_dir}/al-explorer")).unwrap();
    assert_eq!(
        server, explorer,
        "both programs come from one staging directory"
    );
    assert!(!complete(&partial));
    fs::remove_dir_all(&partial).unwrap();
    let names: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["al-lsp-v0.5.2".to_string()],
        "no staging directory is left"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_complete_release_another_instance_installed_is_kept() {
    let root = scratch_dir("commit-winner");
    let staging = format!("{root}/al-lsp-v0.5.2.partial-b");
    let final_dir = format!("{root}/al-lsp-v0.5.2");
    for (dir, writer) in [(&final_dir, "winner"), (&staging, "loser")] {
        fs::create_dir_all(dir).unwrap();
        fs::write(format!("{dir}/al-lsp"), writer).unwrap();
        fs::write(format!("{dir}/al-explorer"), writer).unwrap();
    }

    commit_release_dir(&staging, &final_dir, complete).expect("the winner is adopted");
    let error = install_release(&final_dir, stage_as("loser"), complete, |_, _| {
        Err("bad winner checksum".to_string())
    })
    .unwrap_err();
    assert_eq!(error, "bad winner checksum");

    assert_eq!(
        fs::read_to_string(format!("{final_dir}/al-lsp")).unwrap(),
        "winner"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn each_install_attempt_stages_in_a_directory_of_its_own() {
    let first = staging_dir_name("al-lsp-v0.5.2");
    let second = staging_dir_name("al-lsp-v0.5.2");
    assert_ne!(first, second);
    assert!(first.starts_with("al-lsp-v0.5.2.partial-"), "{first}");
}

/// A restart during extraction leaves a staging directory behind. The prune
/// removes it once it is old, and leaves the young one another instance may
/// still be writing.
#[test]
fn the_prune_removes_old_staging_and_keeps_an_install_in_progress() {
    let root = scratch_dir("prune-staging");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
    for name in [
        "al-lsp-v0.5.2",
        "al-lsp-v0.5.1",
        "al-lsp-v0.5.2.partial-dead",
        "al-lsp-v0.5.2.partial",
        "al-lsp-v0.5.2.partial-live",
        "other",
    ] {
        fs::create_dir_all(format!("{root}/{name}")).unwrap();
    }
    for name in ["al-lsp-v0.5.2.partial-dead", "al-lsp-v0.5.2.partial"] {
        fs::File::open(format!("{root}/{name}"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    prune_release_dirs_in(&root, "al-lsp-v0.5.2");

    let mut names: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["al-lsp-v0.5.2", "al-lsp-v0.5.2.partial-live", "other"]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_interrupted_repair_can_restart_with_two_writers() {
    let root = scratch_dir("repair-restart");
    let version = format!("{root}/al-lsp-v0.5.2");
    fs::create_dir_all(&version).unwrap();
    fs::write(format!("{version}/al-lsp"), "incomplete").unwrap();
    let marker = format!("{version}.partial-repair");
    fs::create_dir(&marker).unwrap();
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for writer in ["one", "two"] {
            let version = &version;
            let ready = &ready;
            scope.spawn(move || {
                install_release(
                    version,
                    |stage| {
                        stage_as(writer)(stage)?;
                        ready.wait();
                        Ok(())
                    },
                    complete,
                    |_, winner| {
                        assert!(complete(winner));
                        Ok(())
                    },
                )
                .unwrap();
            });
        }
    });
    assert_eq!(
        fs::read_to_string(format!("{marker}/0/al-lsp")).unwrap(),
        "incomplete"
    );
    assert_eq!(fs::read_dir(&marker).unwrap().count(), 1);
    let winner = fs::read_to_string(format!("{version}/al-lsp")).unwrap();
    assert!(matches!(winner.as_str(), "one" | "two"));
    assert_eq!(
        fs::read_to_string(format!("{version}/al-explorer")).unwrap(),
        winner
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn commit_release_dir_replaces_an_old_directory() {
    let root = scratch_dir("commit-replaces");
    let staging = format!("{root}/al-lsp-v0.5.0.partial");
    let final_dir = format!("{root}/al-lsp-v0.5.0");
    fs::create_dir_all(&staging).expect("the staging directory is created");
    fs::write(format!("{staging}/al-lsp"), b"new").expect("the staged binary is written");
    fs::create_dir_all(format!("{final_dir}/old")).expect("the old release is created");

    commit_release_dir(&staging, &final_dir, complete).expect("the staged release is committed");

    assert_eq!(
        fs::read(format!("{final_dir}/al-lsp")).expect("the committed binary is read"),
        b"new"
    );
    assert!(!Path::new(&format!("{final_dir}/old")).exists());
    assert!(!Path::new(&staging).exists());
    fs::remove_dir_all(&root).expect("the scratch directory is removed");
}

#[test]
fn commit_release_dir_without_staging_keeps_the_old_directory() {
    let root = scratch_dir("commit-missing");
    let staging = format!("{root}/al-lsp-v0.5.0.partial");
    let final_dir = format!("{root}/al-lsp-v0.5.0");
    fs::create_dir_all(format!("{final_dir}/old")).expect("the old release is created");
    fs::write(format!("{final_dir}/old/al-lsp"), b"old").expect("the old binary is written");

    let error = commit_release_dir(&staging, &final_dir, complete)
        .expect_err("a missing staging directory must be refused");

    assert!(error.contains("missing"), "{error}");
    assert!(Path::new(&format!("{final_dir}/old/al-lsp")).is_file());
    fs::remove_dir_all(&root).expect("the scratch directory is removed");
}

#[test]
fn the_checksum_listing_is_read_up_to_its_limit() {
    let root = scratch_dir("listing-limit");
    fs::create_dir_all(&root).unwrap();
    let path = format!("{root}/binary-checksums.txt");
    fs::write(&path, "0123456789").unwrap();
    let path = path.as_str();
    assert_eq!(read_checksum_listing(path, 64).unwrap(), "0123456789");
    assert_eq!(read_checksum_listing(path, 10).unwrap(), "0123456789");
    let error = read_checksum_listing(path, 9).unwrap_err();
    assert!(error.starts_with("verify release: "), "{error}");
    assert!(error.contains("limit of 9 bytes"), "{error}");

    let folder = read_checksum_listing(&root, 64).unwrap_err();
    assert!(folder.contains("not a regular file"), "{folder}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_checksum_listing_that_grows_after_it_was_opened_is_refused() {
    use std::io::Write;

    let root = scratch_dir("listing-growth");
    fs::create_dir_all(&root).unwrap();
    let path = format!("{root}/binary-checksums.txt");
    fs::write(&path, "12345").unwrap();
    let file = fs::File::open(&path).unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writer.write_all(&[b'x'; 64]).unwrap();
    let error = read_listing_from(file, "listing", 16).unwrap_err();
    assert!(error.contains("limit of 16 bytes"), "{error}");
    fs::remove_dir_all(&root).unwrap();
}

/// A release host that serves the fixture release from memory. The archive
/// download writes the five stage files and then waits until both instances
/// are inside it, so the two installs overlap.
struct OverlappingHost {
    archives: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::ReleaseHost for OverlappingHost {
    fn release_by_tag(&self, _repo: &str, tag: &str) -> zed::Result<zed::GithubRelease> {
        Ok(zed::GithubRelease {
            version: tag.to_string(),
            assets: ["al-linux-x86_64.tar.gz", "binary-checksums.txt"]
                .into_iter()
                .map(|name| zed::GithubReleaseAsset {
                    name: name.to_string(),
                    download_url: format!("fixture:{name}"),
                })
                .collect(),
        })
    }

    fn download_file(
        &self,
        url: &str,
        path: &str,
        _kind: zed::DownloadedFileType,
    ) -> zed::Result<()> {
        use std::sync::atomic::Ordering;
        if url == "fixture:binary-checksums.txt" {
            let listing = format!(
                "{}{}  al-linux-x86_64.tar.gz/bridge/AlBridge.runtimeconfig.json\n",
                stage_listing(),
                digest(b"config")
            );
            return fs::write(path, listing).map_err(|e| e.to_string());
        }
        fs::create_dir_all(format!("{path}/bridge")).map_err(|e| e.to_string())?;
        for (file, body) in [
            ("al-lsp", "server"),
            ("al-explorer", "explorer"),
            ("bridge/AlBridge.dll", "bridge"),
            ("bridge/AlBridge.runtimeconfig.json", "config"),
            ("LICENSE", "license"),
        ] {
            fs::write(format!("{path}/{file}"), body).map_err(|e| e.to_string())?;
        }
        self.archives.fetch_add(1, Ordering::SeqCst);
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.archives.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < give_up {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(())
    }

    fn make_file_executable(&self, _path: &str) -> zed::Result<()> {
        Ok(())
    }
}

#[test]
fn two_extensions_downloading_the_same_release_both_get_the_whole_release() {
    let root = scratch_dir("download-race");
    fs::create_dir_all(&root).unwrap();
    let work_dir = format!("{root}/");
    let archives = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let installs: Vec<_> = (0..2)
        .map(|_| {
            let work_dir = work_dir.clone();
            let host = OverlappingHost {
                archives: archives.clone(),
            };
            std::thread::spawn(move || {
                let mut extension = crate::AlExtension {
                    cached_release: None,
                    cached_dotnet_path: None,
                };
                extension.download_matching_release(
                    &host,
                    &work_dir,
                    None,
                    zed::Os::Linux,
                    zed::Architecture::X8664,
                )
            })
        })
        .collect();
    let results: Vec<_> = installs.into_iter().map(|t| t.join().unwrap()).collect();

    let version_name = format!("al-lsp-{}", release_tag(crate::dev_binary::EXTENSION_BUILD));
    let expected = format!("{work_dir}{version_name}/al-lsp");
    assert_eq!(
        archives.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both instances downloaded the archive"
    );
    for result in &results {
        assert_eq!(result.as_deref(), Ok(expected.as_str()));
    }
    assert_eq!(fs::read_to_string(&expected).unwrap(), "server");
    assert!(reusable(&format!("{work_dir}{version_name}")));
    let mut left: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, vec![version_name], "no staging directory is left");
    let _ = fs::remove_dir_all(&root);
}
