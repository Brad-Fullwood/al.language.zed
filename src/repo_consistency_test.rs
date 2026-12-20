//! Consistency guards for binary resolution, packaging, and settings.
//!
//! The release step of `find_or_download_binary` calls
//! `zed::github_release_by_tag_name(GITHUB_REPO, &tag)`. If `GITHUB_REPO` does
//! not name the repository that publishes the release assets, the GitHub API
//! returns "repository not found". A fresh install has no on-disk copy, so the
//! language server never spawns.
//!
//! The tests pin release lookup to the manifest so code and packaging cannot
//! drift independently.

use crate::{release_unavailable_message, GITHUB_REPO};
use std::path::Path;

/// Extract the `owner/repo` slug from a `https://github.com/owner/repo[.git]`
/// URL, trimming a trailing `.git` and any trailing slash.
fn github_slug_from_url(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| url.trim().strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

#[test]
fn github_repo_matches_extension_toml() {
    let manifest = include_str!("../extension.toml");

    let repo_url = manifest
        .lines()
        .find_map(|line| {
            let line = line.trim();
            let value = line.strip_prefix("repository")?.trim_start();
            let value = value.strip_prefix('=')?.trim();
            Some(value.trim_matches('"').to_string())
        })
        .expect("extension.toml must declare a `repository = \"…\"` field");

    let slug = github_slug_from_url(&repo_url)
        .unwrap_or_else(|| panic!("extension.toml repository is not a github.com URL: {repo_url}"));

    assert_eq!(
        GITHUB_REPO, slug,
        "GITHUB_REPO ({GITHUB_REPO}) must match extension.toml repository slug ({slug}); \
         a mismatch makes github_release_by_tag_name() fail and the LSP never downloads for new users"
    );
}

/// The release pipeline now ships a Windows `al-lsp` build, so the extension
/// must NOT fail fast on Windows any more. Guard against the old fail-fast
/// branch being reintroduced — its return string is distinctive.
///
/// Why this matters: both native binaries and all transports are supported on
/// Windows. Re-adding the fail-fast would block every Windows new user from
/// ever spawning the language server.
#[test]
fn no_windows_fail_fast_in_binary_resolution() {
    let src = include_str!("lib.rs");
    assert!(
        !src.contains("binaries are not currently published for Windows"),
        "src/lib.rs reintroduced the Windows fail-fast branch; al-lsp ships on \
         Windows now (al-windows-x86_64.zip) — Windows must use the normal \
         download path, not an early Err()"
    );
}

/// The per-OS release asset names hard-coded in `src/lib.rs` must match the
/// asset names the release workflow actually produces. `release.yml` derives
/// each asset from its matrix `artifact_name` (e.g. `linux-x86_64`) plus an
/// extension (`.tar.gz` on Unix, `.zip` on Windows), prefixed with `al-`.
///
/// If these drift, `find_or_download_binary` looks for an asset that the
/// release never uploaded and a new user's server never downloads. This pins
/// code ↔ pipeline together (the task's explicit requirement).
#[test]
fn release_asset_names_match_workflow() {
    let lib = include_str!("lib.rs");
    let workflow = include_str!("../.github/workflows/release.yml");

    let expected = [
        ("al-linux-x86_64.tar.gz", "linux-x86_64"),
        ("al-linux-aarch64.tar.gz", "linux-aarch64"),
        ("al-macos-x86_64.tar.gz", "macos-x86_64"),
        ("al-macos-aarch64.tar.gz", "macos-aarch64"),
        ("al-windows-x86_64.zip", "windows-x86_64"),
    ];

    for (asset, artifact) in expected {
        let (os_tok, rest) = artifact.split_once('-').unwrap();
        let arch_tok = rest;
        assert!(
            lib.contains(&format!("\"{os_tok}\"")) || lib.contains(os_tok),
            "src/lib.rs does not reference OS token `{os_tok}` for asset {asset}"
        );
        assert!(
            lib.contains(&format!("\"{arch_tok}\"")),
            "src/lib.rs does not reference arch token `{arch_tok}` for asset {asset}"
        );
        let ext = if asset.ends_with(".zip") {
            ".zip"
        } else {
            ".tar.gz"
        };
        assert!(
            lib.contains(&format!("al-{os_tok}-{{arch_name}}{ext}")) || lib.contains(asset),
            "src/lib.rs does not build asset name `{asset}`"
        );

        assert!(
            workflow.contains(&format!("artifact_name: {artifact}")),
            "release.yml has no matrix `artifact_name: {artifact}` to produce {asset}"
        );
    }

    // The Windows entry must build and package al-explorer alongside al-lsp.
    assert!(
        workflow.contains("x86_64-pc-windows-msvc"),
        "release.yml must include the Windows target so al-windows-x86_64.zip is built"
    );
    assert!(
        workflow.contains("Copy-Item \"$binDir/al-explorer.exe\" $stage"),
        "release.yml must package al-explorer.exe in the Windows archive"
    );
    assert!(
        workflow.contains("- name: Build al-explorer binary (native)")
            && workflow.contains("if: \"!matrix.cross\""),
        "release.yml must build al-explorer on every native target, including Windows"
    );
}

/// Current Zed instantiates Rust extensions as WebAssembly components. The
/// `wasm32-wasip1` target produces a core module that builds successfully but
/// is rejected by Zed before any LSP/DAP/MCP adapter code can run.
#[test]
fn extension_builds_and_releases_a_wasm_component() {
    let makefile = include_str!("../Makefile");
    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    let drive = include_str!("../crates/al-test-harness/editor-e2e/drive.sh");

    for (name, source) in [
        ("Makefile", makefile),
        ("CI workflow", ci),
        ("release workflow", release),
    ] {
        assert!(
            source.contains("wasm32-wasip2"),
            "{name} must build the Zed extension as a WASI Preview 2 component"
        );
        assert!(
            !source.contains("wasm32-wasip1"),
            "{name} still builds the unloadable WASI Preview 1 core module"
        );
    }
    assert!(
        makefile.contains("check-zed-wasm-component.sh")
            && ci.contains("check-zed-wasm-component.sh")
            && release.contains("check-zed-wasm-component.sh"),
        "local, CI, and release builds must reject a non-component artifact"
    );
    assert!(
        drive.contains("check-zed-wasm-component.sh"),
        "the editor harness must reject a stale core-module extension.wasm before launching Zed"
    );
}

/// Gallery installs download `al-lsp` into the extension work directory, which
/// is not part of the user's shell PATH. LSP, DAP, and MCP therefore have to
/// share the path-returning resolver; a bare context-server command would work
/// only in developer checkouts that ran `make install`.
#[test]
fn mcp_and_dap_do_not_depend_on_path_installed_sidecars() {
    let lib = include_str!("lib.rs");
    let dap = include_str!("dap.rs");
    let manifest = include_str!("../extension.toml");

    assert!(
        lib.contains("self.find_or_download_binary(None, None)?")
            && !lib.contains("worktree.which(\"al-lsp\")"),
        "MCP context_server_command must use the same resolved/downloaded al-lsp path as LSP/DAP"
    );
    assert!(
        !manifest.contains("Spawns `al-lsp mcp` from PATH")
            && !manifest.contains("PATH (`make install`)"),
        "extension.toml still promises a developer-only PATH contract for MCP"
    );
    assert!(
        !dap.contains("command: \"al-explorer\""),
        "generated debug scenarios must not add a PATH-dependent al-explorer build task"
    );
}

/// Windows support is only credible if CI runs the real daemon/client path on
/// a Windows host. A cross-compile alone cannot catch named-pipe runtime bugs.
#[test]
fn windows_ci_exercises_named_pipe_daemon_end_to_end() {
    let workflow = include_str!("../.github/workflows/ci.yml");
    assert!(
        workflow.contains("windows-native:"),
        "ci.yml must retain a native Windows job"
    );
    assert!(
        workflow.contains("cargo build -p al-lsp -p al-explorer"),
        "Windows CI must build both native binaries"
    );
    assert!(
        workflow.contains("cargo test -p al-test-harness --test cli_smoke --test extension_smoke"),
        "Windows CI must run the daemon auto-start and CLI round-trip smoke tests"
    );
}

/// `actions/checkout` persists the job token in `.git/config` unless explicitly
/// disabled. Every workflow subsequently runs repository code, build scripts,
/// or shell commands, so no checkout step may leave that credential behind.
#[test]
fn every_checkout_discards_persisted_credentials() {
    let workflows = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut checkout_count = 0usize;

    for entry in std::fs::read_dir(&workflows).expect("read .github/workflows") {
        let path = entry.expect("workflow directory entry").path();
        if !matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let lines: Vec<&str> = source.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if !line.trim().starts_with("uses: actions/checkout@") {
                continue;
            }
            checkout_count += 1;
            let step_indent = line.len() - line.trim_start().len();
            let block_end = lines[index + 1..]
                .iter()
                .position(|candidate| {
                    let indent = candidate.len() - candidate.trim_start().len();
                    indent < step_indent
                        || (indent == step_indent && candidate.trim_start().starts_with("- "))
                })
                .map_or(lines.len(), |offset| index + 1 + offset);
            let block = &lines[index..block_end];
            assert!(
                block
                    .iter()
                    .any(|candidate| candidate.trim() == "persist-credentials: false"),
                "{}:{} must set persist-credentials: false on actions/checkout",
                path.display(),
                index + 1
            );
        }
    }

    assert!(
        checkout_count > 0,
        "no actions/checkout steps were found; the guard is not exercising a workflow"
    );
}

/// Every workflow job names its own limit with a job level `timeout-minutes`.
/// Without one, a hung runner keeps the job for GitHub's six-hour default.
#[test]
fn every_workflow_job_has_a_timeout() {
    let workflows = [
        ("ci.yml", include_str!("../.github/workflows/ci.yml")),
        (
            "release.yml",
            include_str!("../.github/workflows/release.yml"),
        ),
        (
            "verify-generated-assets.yml",
            include_str!("../.github/workflows/verify-generated-assets.yml"),
        ),
    ];

    for (file, source) in workflows {
        let lines: Vec<&str> = source.lines().collect();
        let jobs_at = lines
            .iter()
            .position(|line| *line == "jobs:")
            .unwrap_or_else(|| panic!("{file} has no top level `jobs:` key"));
        let section_end = lines[jobs_at + 1..]
            .iter()
            .position(|line| is_top_level_key(line))
            .map_or(lines.len(), |offset| jobs_at + 1 + offset);
        let starts: Vec<(usize, &str)> = (jobs_at + 1..section_end)
            .filter_map(|index| job_key(lines[index]).map(|job| (index, job)))
            .collect();
        assert!(
            !starts.is_empty(),
            "{file} has no jobs under `jobs:`, so the timeout check would pass without checking"
        );

        for (position, &(start, job)) in starts.iter().enumerate() {
            let end = starts
                .get(position + 1)
                .map_or(section_end, |&(next, _)| next);
            assert!(
                lines[start + 1..end]
                    .iter()
                    .any(|line| line.starts_with("    timeout-minutes:")),
                "{file}: job `{job}` has no job level `timeout-minutes:` (4 spaces) before the next job"
            );
        }
    }
}

/// A line that opens a top level key: no indent, not a comment.
fn is_top_level_key(line: &str) -> bool {
    !line.is_empty() && !line.starts_with([' ', '#'])
}

/// The name of a job key at two spaces of indent, such as `  cargo-deny:`.
fn job_key(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("  ")?;
    if rest.starts_with(' ') {
        return None;
    }
    let (name, after) = rest.split_once(':')?;
    let is_identifier = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (is_identifier && (after.is_empty() || after.starts_with(' '))).then_some(name)
}

#[test]
fn github_repo_is_owner_slash_repo() {
    assert!(
        !GITHUB_REPO.contains("://"),
        "GITHUB_REPO must be an owner/repo slug, not a URL: {GITHUB_REPO}"
    );
    let parts: Vec<&str> = GITHUB_REPO.split('/').collect();
    assert_eq!(
        parts.len(),
        2,
        "GITHUB_REPO must be exactly owner/repo: {GITHUB_REPO}"
    );
    assert!(
        !parts[0].is_empty() && !parts[1].is_empty(),
        "GITHUB_REPO owner and repo segments must be non-empty: {GITHUB_REPO}"
    );
}

/// A release that cannot be used produces one error that names the tag, the
/// cause and both ways out. It must not offer `binary.path`, which the
/// extension ignores (see `settings::resolve_server_launch`).
#[test]
fn an_unusable_release_names_the_version_and_both_routes() {
    let msg = release_unavailable_message("v0.4.0", "no releases found", false);
    assert!(
        msg.contains("v0.4.0") && msg.contains("no releases found"),
        "{msg}"
    );
    assert!(msg.contains("make install"), "{msg}");
    assert!(
        msg.contains(&format!("https://github.com/{GITHUB_REPO}/releases")),
        "{msg}"
    );
    assert!(!msg.contains("\"path\": \""), "{msg}");
}

/// On Windows `make install` stops at once, so the text names a clone of a
/// published tag. It must not send the user to the tag that just failed.
#[test]
fn an_unusable_release_on_windows_names_a_published_tag_clone() {
    let msg = release_unavailable_message("v0.4.0", "no releases found", true);
    assert!(
        msg.contains("v0.4.0") && msg.contains("no releases found"),
        "{msg}"
    );
    assert!(!msg.contains("make install` in"), "{msg}");
    assert!(msg.contains("does not run on Windows"), "{msg}");
    assert!(
        msg.contains("git clone --recurse-submodules --branch <that tag>"),
        "{msg}"
    );
    assert!(!msg.contains("--branch v0.4.0"), "{msg}");
    assert!(
        msg.contains(&format!("https://github.com/{GITHUB_REPO}/releases")),
        "{msg}"
    );
}

/// al-lsp recognises a release download by the directory the extension
/// unpacks it into. Both sides must name the same directory.
#[test]
fn al_lsp_knows_the_release_download_directory() {
    let dir = format!(
        "{}{}",
        crate::RELEASE_DIR_PREFIX,
        crate::release_tag("0.4.0+git.a")
    );
    assert_eq!(dir, "al-lsp-v0.4.0");
    let al_lsp = include_str!("../crates/al-lsp/src/extension_build.rs");
    assert!(
        al_lsp.contains("pub const RELEASE_DIR_PREFIX: &str = \"al-lsp-v\";"),
        "crates/al-lsp/src/extension_build.rs must name the `al-lsp-v` release directory"
    );
}

/// Committed code must always target a released extension API.
///
/// Unreleased APIs (git `main`) load only on Dev/Nightly Zed; on Stable/Preview
/// the extension silently fails to load and `al-lsp` never spawns. This trap
/// shipped four separate times. The registry also rejects unreleased APIs, so
/// any committed git/branch dep blocks publication outright. Local experiments
/// against git main are fine (`scripts/use-api.sh dev`) — but `use-api.sh stable`
/// must be run before committing, and this test is the enforcement.
#[test]
fn committed_api_target_is_released() {
    let cargo = include_str!("../Cargo.toml");
    let manifest = include_str!("../extension.toml");

    let api_line = cargo
        .lines()
        .find(|l| l.trim_start().starts_with("zed_extension_api"))
        .expect("Cargo.toml must declare zed_extension_api");

    assert!(
        !api_line.contains("git") && !api_line.contains("branch"),
        "Cargo.toml pins zed_extension_api to a git branch — that is an UNRELEASED API: \
         it silently fails to load on Stable Zed and is rejected by the extension registry. \
         Run scripts/use-api.sh stable before committing. Offending line: {api_line}"
    );

    let dep_version = api_line
        .split('"')
        .nth(1)
        .expect("zed_extension_api dep must be a quoted registry version");
    assert!(
        dep_version.starts_with("0.7"),
        "zed_extension_api must target the latest RELEASED line (0.7.x); got {dep_version}. \
         If 0.8.x has been released to crates.io, update this test alongside the bump."
    );

    let lib_version = manifest
        .lines()
        .skip_while(|l| l.trim() != "[lib]")
        .find_map(|l| {
            l.trim().strip_prefix("version").map(|v| {
                v.trim_start_matches([' ', '=', '"'])
                    .trim_end_matches('"')
                    .to_string()
            })
        })
        .expect("extension.toml must declare a [lib] version");
    assert!(
        lib_version.starts_with("0.7"),
        "extension.toml [lib] version ({lib_version}) must match the released API line (0.7.x) \
         declared in Cargo.toml ({dep_version}); a mismatch breaks extension loading"
    );
}

/// The `use-api.sh` helper's `stable` mode must hand out the latest RELEASED
/// API, not a stale one — it sat at 0.6.0 (which predates DAP support) long
/// after 0.7.0 shipped, making "stable" look like it cost the debugger.
#[test]
fn use_api_helper_stable_targets_latest_released() {
    let script = include_str!("../scripts/use-api.sh");
    assert!(
        script.contains("STABLE_VER=\"0.7.0\""),
        "scripts/use-api.sh STABLE_VER must be 0.7.0 (the latest released API with full \
         DAP/locator support); 0.6.0 lacks the debugger surface"
    );
}

/// Channel-coupling guard (dormant while the committed state targets a released
/// API; fires only on local `use-api.sh dev` working trees). If anyone flips to
/// the unreleased API, the trap documentation must still exist so a Stable-Zed
/// user can self-diagnose the silent load failure.
#[test]
fn unreleased_api_channel_requirement_is_documented() {
    let cargo = include_str!("../Cargo.toml");
    let manifest = include_str!("../extension.toml");

    let api_line = cargo
        .lines()
        .find(|l| l.trim_start().starts_with("zed_extension_api"))
        .expect("Cargo.toml must declare zed_extension_api");

    let targets_unreleased =
        api_line.contains("git") || api_line.contains("branch") || api_line.contains("0.8");

    if targets_unreleased {
        // The [lib] version in extension.toml should advertise the unreleased line.
        let lib_version = manifest
            .lines()
            .skip_while(|l| l.trim() != "[lib]")
            .find_map(|l| {
                l.trim()
                    .strip_prefix("version")
                    .map(|v| v.trim_start_matches([' ', '=', '"']).to_string())
            });
        if let Some(v) = lib_version {
            assert!(
                v.starts_with("0.8") || v.starts_with("0.9"),
                "Cargo.toml targets the unreleased API but extension.toml [lib] version is {v:?}; keep them aligned"
            );
        }

        // The trap MUST stay documented so a Stable-Zed user can self-diagnose.
        // The standalone TROUBLESHOOTING.md was intentionally removed, so the
        // in-repo documentation of record is now the `API CHANNEL` block kept
        // next to the zed_extension_api dependency in Cargo.toml itself.
        assert!(
            cargo.contains("API CHANNEL")
                && cargo.contains("development builds of Zed")
                && cargo.contains("Dev/Nightly"),
            "Cargo.toml must keep the API CHANNEL warning (quoting Zed's \
             'development builds of Zed' error and the Dev/Nightly requirement) \
             next to the zed_extension_api dep, since the extension silently fails \
             to load on Stable Zed when pinned to an unreleased API"
        );
    }
}

// Settings-schema completeness guards.
//
// schemas/settings.json is the published source of truth for the AL settings
// block — it backs settings.json autocomplete/validation (on API ≥ 0.8, via
// `al_settings_schema`) and the docs table. It MUST list exactly the settings
// the server actually reads: list a key the server ignores and autocomplete
// suggests dead settings; omit a key the server reads and users get no help for
// settings that matter. These tests pin schema ↔ code together so it cannot
// silently drift.

/// Convert a Rust `snake_case` field name to the `camelCase` key serde emits
/// (`AlConfig` derives `#[serde(rename_all = "camelCase")]`).
fn snake_to_camel(s: &str) -> String {
    let mut out = String::new();
    let mut upper_next = false;
    for ch in s.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.extend(ch.to_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// The `camelCase` field names of `AlConfig`, parsed from al-project's `config.rs`
/// source — the authoritative list of settings the server reads. Parsed from
/// source (not imported) because this WASM extension crate does not depend on
/// al-project.
fn al_config_camel_fields() -> Vec<String> {
    let src = include_str!("../crates/al-project/src/config.rs");
    rust_struct_camel_fields(src, "AlConfig")
}

fn rust_struct_camel_fields(src: &str, struct_name: &str) -> Vec<String> {
    let marker = format!("pub struct {struct_name} {{");
    let start = src
        .find(&marker)
        .unwrap_or_else(|| panic!("config.rs must define `{marker}`"));
    let body = &src[start..];
    let end = body
        .find("\n}")
        .unwrap_or_else(|| panic!("{struct_name} must have a closing brace"));
    body[..end]
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            // Field lines look like `pub field_name: Type,`. The struct header,
            // comments, and attributes are skipped (no `pub …:` shape).
            let rest = line.strip_prefix("pub ")?;
            let name = rest.split(':').next()?.trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                Some(snake_to_camel(name))
            } else {
                None
            }
        })
        .collect()
}

/// The `al.*` keys `schemas/settings.json` is expected to declare: one per
/// `AlConfig` field, with structured settings expanded into their nested leaf keys and
/// the extension-only launch settings (`useOfficialLsp`, `useOfficialDap`, and
/// `dotnetPath`, resolved in `settings.rs`, not `AlConfig` fields) added.
fn expected_schema_keys() -> std::collections::BTreeSet<String> {
    let config_src = include_str!("../crates/al-project/src/config.rs");
    let mut keys = std::collections::BTreeSet::new();
    for field in al_config_camel_fields() {
        let nested_struct = match field.as_str() {
            "formatting" => Some("FormattingConfig"),
            "inlayHints" => Some("InlayHintConfig"),
            _ => None,
        };
        if let Some(nested_struct) = nested_struct {
            for child in rust_struct_camel_fields(config_src, nested_struct) {
                keys.insert(format!("al.{field}.{child}"));
            }
            continue;
        }
        // `codeAnalyzersSet` records whether `al.codeAnalyzers` was present in
        // the settings file. It is state, not a setting a user writes.
        if field == "codeAnalyzersSet" {
            continue;
        }
        keys.insert(format!("al.{field}"));
    }
    keys.insert("al.useOfficialLsp".to_string());
    keys.insert("al.useOfficialDap".to_string());
    keys.insert("al.dotnetPath".to_string());
    keys
}

fn settings_schema_property_keys() -> std::collections::BTreeSet<String> {
    let schema: serde_json::Value = serde_json::from_str(include_str!("../schemas/settings.json"))
        .expect("schemas/settings.json must be valid JSON");
    schema
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("settings schema must have a `properties` object")
        .keys()
        .cloned()
        .collect()
}

#[test]
fn settings_schema_covers_every_config_field() {
    let expected = expected_schema_keys();
    let actual = settings_schema_property_keys();

    let missing: Vec<_> = expected.difference(&actual).collect();
    let extra: Vec<_> = actual.difference(&expected).collect();

    assert!(
        missing.is_empty(),
        "schemas/settings.json is MISSING keys the server reads (add them so users get \
         autocomplete/validation): {missing:?}"
    );
    assert!(
        extra.is_empty(),
        "schemas/settings.json declares keys the server does NOT read (remove them or wire \
         them up — they mislead autocomplete): {extra:?}"
    );
}

/// All shipped JSON Schemas must be valid JSON declaring draft-07. They ship to
/// users (settings autocomplete + the `json.schemas` project-file associations),
/// so a malformed schema is a user-visible break.
#[test]
fn all_shipped_schemas_are_valid_json() {
    let schemas = [
        ("settings.json", include_str!("../schemas/settings.json")),
        ("app.json", include_str!("../schemas/app.json")),
        ("ruleset.json", include_str!("../schemas/ruleset.json")),
        ("alarch.json", include_str!("../schemas/alarch.json")),
        (
            "appsourcecop.json",
            include_str!("../schemas/appsourcecop.json"),
        ),
        ("migration.json", include_str!("../schemas/migration.json")),
    ];
    for (name, content) in schemas {
        let value: serde_json::Value = serde_json::from_str(content)
            .unwrap_or_else(|e| panic!("schemas/{name} is not valid JSON: {e}"));
        let schema_url = value
            .get("$schema")
            .and_then(|s| s.as_str())
            .unwrap_or_else(|| panic!("schemas/{name} must declare a $schema"));
        assert!(
            schema_url.contains("draft-07"),
            "schemas/{name} must declare draft-07 (got {schema_url})"
        );
    }
}

/// `debug_adapter_schemas/al.json` ships to users the same way `schemas/*.json`
/// does (settings/launch-config autocomplete), but previously declared no
/// `$schema` at all and so was exempt from `all_shipped_schemas_are_valid_json`
/// above — nothing pinned its dialect. Give it the same guarantee.
#[test]
fn debug_adapter_schema_declares_draft_07() {
    let content = include_str!("../debug_adapter_schemas/al.json");
    let value: serde_json::Value =
        serde_json::from_str(content).expect("debug_adapter_schemas/al.json is not valid JSON");
    let schema_url = value
        .get("$schema")
        .and_then(|s| s.as_str())
        .expect("debug_adapter_schemas/al.json must declare a $schema");
    assert!(
        schema_url.contains("draft-07"),
        "debug_adapter_schemas/al.json must declare draft-07 (got {schema_url})"
    );
}

/// The embedded settings schema (returned to Zed on API ≥ 0.8, and the source
/// of truth for the parity test) must parse into an object with `properties`.
/// Also exercises `crate::al_settings_schema` on the 0.7 build, where the schema
/// methods themselves are compiled out.
#[test]
fn al_settings_schema_parses() {
    let schema = crate::al_settings_schema().expect("embedded settings schema must parse");
    assert!(
        schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some(),
        "embedded settings schema must have a `properties` object"
    );
}

/// Debug snippets are user-facing launch configurations. Every property they
/// insert must be accepted by the shipped debug schema; otherwise completion
/// creates a configuration that validation immediately rejects.
#[test]
fn debug_snippet_fields_are_declared_by_debug_schema() {
    let snippets: serde_json::Value = serde_json::from_str(include_str!("../snippets/json.json"))
        .expect("snippets/json.json must be valid JSON");
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../debug_adapter_schemas/al.json"))
            .expect("debug adapter schema must be valid JSON");
    let schema_keys = schema["properties"]
        .as_object()
        .expect("debug adapter schema must expose properties")
        .keys()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();

    for (snippet_name, snippet) in snippets
        .as_object()
        .expect("snippets/json.json must contain a snippet object")
    {
        let body = snippet["body"]
            .as_array()
            .unwrap_or_else(|| panic!("debug snippet {snippet_name:?} must have a body array"));
        for line in body.iter().filter_map(serde_json::Value::as_str) {
            let trimmed = line.trim_start();
            let Some(after_quote) = trimmed.strip_prefix('"') else {
                continue;
            };
            let Some((field, _)) = after_quote.split_once('"') else {
                continue;
            };
            assert!(
                schema_keys.contains(field),
                "debug snippet {snippet_name:?} emits field {field:?}, but \
                 debug_adapter_schemas/al.json does not declare it"
            );
        }
    }
}

/// A cloud debug snippet that names a Sandbox or Production environment must
/// also carry a tenant, or the launch configuration cannot target it.
#[test]
fn cloud_debug_snippets_carry_a_tenant() {
    let snippets: serde_json::Value = serde_json::from_str(include_str!("../snippets/json.json"))
        .expect("snippets/json.json must be valid JSON");
    let mut checked = 0;
    for (snippet_name, snippet) in snippets
        .as_object()
        .expect("snippets/json.json must contain a snippet object")
    {
        let body = snippet["body"]
            .as_array()
            .unwrap_or_else(|| panic!("snippet {snippet_name:?} must have a body array"));
        let text = body
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        if !(text.contains("Sandbox") || text.contains("Production")) {
            continue;
        }
        checked += 1;
        assert!(
            text.contains("\"tenant\""),
            "cloud debug snippet {snippet_name:?} names an environment but has no tenant"
        );
    }
    assert!(checked > 0, "no cloud debug snippets were checked");
}

/// README.md describes the language package's task list in prose. The tasks
/// were removed and later restored (commit 3bc8a90e), and one of the two
/// passages that describe them was left saying the package ships none, so a
/// reader who stopped at the first section concluded the tasks did not exist.
/// A count in the prose went stale the same way when a task was added, so the
/// docs name the file and give no count.
#[test]
fn docs_name_the_shipped_task_file_and_give_no_task_count() {
    let readme = include_str!("../README.md");
    let tasks: serde_json::Value = serde_json::from_str(include_str!("../languages/al/tasks.json"))
        .expect("languages/al/tasks.json must be valid JSON");
    let tasks = tasks
        .as_array()
        .expect("languages/al/tasks.json must be a task array");

    assert!(
        !tasks.is_empty(),
        "languages/al/tasks.json is empty, so every README passage describing \
         the shipped tasks needs rewriting"
    );
    let claim = "ships the tasks in `languages/al/tasks.json`";
    assert!(readme.contains(claim), "README.md does not say {claim:?}");
    for (name, text) in [
        ("README.md", readme),
        ("ROADMAP.md", include_str!("../ROADMAP.md")),
        (
            "Docs/features/cli-and-tui.md",
            include_str!("../Docs/features/cli-and-tui.md"),
        ),
        (
            "Docs/gaps-and-future-work.md",
            include_str!("../Docs/gaps-and-future-work.md"),
        ),
    ] {
        let words: Vec<&str> = text.split_whitespace().collect();
        for window in words.windows(3) {
            let counted = window[0].chars().all(|c| c.is_ascii_digit())
                && (window[1].starts_with("tasks")
                    || (matches!(window[1], "static" | "shipped")
                        && window[2].starts_with("tasks")));
            assert!(
                !counted,
                "{name} gives a task count ({:?}). Name `languages/al/tasks.json` \
                 instead, so the text does not drift from the file.",
                window.join(" ")
            );
        }
    }

    // Every task runs `al-explorer`, which is why the README tells the reader
    // to put it on PATH. A task with another command would make that advice
    // wrong for at least one entry.
    for task in tasks {
        let command = task["command"]
            .as_str()
            .expect("every task must declare a string command");
        assert_eq!(
            command, "al-explorer",
            "README.md states every shipped task runs al-explorer; task \
             {:?} runs {command:?}",
            task["label"]
        );
    }

    assert!(
        !readme.contains("does not ship static shell tasks"),
        "README.md still claims the installed language package ships no static \
         shell tasks, which contradicts the {} tasks in languages/al/tasks.json",
        tasks.len()
    );
}

/// The release publishes build provenance, and the docs say plainly that the
/// checksums are not a signature.
///
/// Both halves matter. Without the workflow step there is nothing to verify;
/// without the wording a reader takes `binary-checksums.txt` for authenticity,
/// which it is not, because the digests travel on the same release as the
/// archives and the extension holds no key.
///
/// What the extension does verify is pinned by
/// `binaries_are_verified_before_they_are_made_executable`. This test used to
/// add `assert!(!lib.contains("signature"))`, which forbade the word anywhere
/// in `src/lib.rs`, including in a comment explaining that no signature is
/// checked. It constrained prose rather than behaviour.
#[test]
fn release_provenance_is_published_and_described_honestly() {
    let workflow = include_str!("../.github/workflows/release.yml");
    let limitations = include_str!("../Docs/current-limitations.md");

    assert!(
        workflow.contains("actions/attest-build-provenance@"),
        "release.yml must attest the release assets"
    );
    assert!(
        workflow.contains("subject-checksums: artifacts/checksums.txt"),
        "the attestation must cover the assets checksums.txt lists"
    );
    for permission in ["id-token: write", "attestations: write"] {
        assert!(
            workflow.contains(permission),
            "the release job needs {permission} to sign a provenance statement"
        );
    }
    assert!(
        workflow.contains("attest-build-provenance@4d101475d8b20a2381f78447822ac1eab6504dd8"),
        "third-party actions are pinned to a commit SHA, not a tag"
    );

    assert!(
        limitations.contains("gh attestation verify"),
        "Docs/current-limitations.md must tell a reader how to verify provenance"
    );
    assert!(
        limitations.contains("It does not show who produced it."),
        "Docs/current-limitations.md must say what the checksum does not cover"
    );
}

/// The extension refuses to run a downloaded binary whose digest does not
/// match the release's `binary-checksums.txt`. That asset only exists because
/// `release.yml` builds and uploads it, so the two must move together: a
/// rename on either side turns the integrity check into a silent no-op (the
/// asset looks absent, which is how pre-2026 releases are handled).
#[test]
fn binary_checksum_asset_is_produced_by_the_release_workflow() {
    let lib = include_str!("lib.rs");
    let workflow = include_str!("../.github/workflows/release.yml");

    assert!(
        lib.contains("const BINARY_CHECKSUMS_ASSET: &str = \"binary-checksums.txt\""),
        "src/lib.rs must name the per-binary checksum asset it verifies against"
    );
    assert!(
        workflow.contains("binary-checksums.txt"),
        "release.yml must produce binary-checksums.txt, or src/lib.rs would \
         find no asset and skip the integrity check on every release"
    );
    assert!(
        workflow.contains("artifacts/binary-checksums.txt"),
        "release.yml must upload binary-checksums.txt as a release asset; \
         building it without uploading leaves the check unreachable"
    );
    // Every staged file, not the two executables alone: al-lsp loads
    // `bridge/AlBridge.dll` and its neighbours into its own process.
    for leg in [
        "find . -type f",
        "Get-ChildItem -Path $stage -Recurse -File",
    ] {
        assert!(
            workflow.contains(leg),
            "release.yml must hash every staged file on every platform \
             (missing: {leg:?})"
        );
    }

    // The keys the extension looks up are `<asset>/<path>`. Both packaging
    // legs must write that shape, or every lookup misses and the download is
    // rejected as uncovered.
    assert!(
        workflow.contains(r#"sed "s|  |  $OUT.tar.gz/|""#),
        "the Unix packaging step must key digests by <archive>/<path>"
    );
    assert!(
        workflow.contains(r#""$hash  $archive/$relative""#),
        "the Windows packaging step must key digests by <archive>/<path>"
    );
    assert!(
        lib.contains("check_bridge_files("),
        "src/lib.rs must check the extracted bridge against the same list"
    );

    // The attestation's subjects come from checksums.txt, and the extension
    // verifies against binary-checksums.txt, so that file has to be in there:
    // otherwise the attested list covers the archives nothing hashes and
    // leaves out the digest list that decides whether a binary runs.
    assert!(
        workflow.contains("sha256sum binary-checksums.txt >> checksums.txt"),
        "release.yml must record binary-checksums.txt in checksums.txt, which \
         is what the build attestation covers"
    );
}

/// The integrity check must run before anything is made executable. Reversing
/// the order would leave a rejected binary executable on disk.
#[test]
fn binaries_are_verified_before_they_are_made_executable() {
    let lib = include_str!("lib.rs");
    let verify = lib
        .find("Self::verify_extracted_binaries(")
        .expect("find_or_download_binary must verify the extracted binaries");
    let make_executable = lib
        .find("host.make_file_executable(path)")
        .expect("find_or_download_binary must make the binaries executable");
    assert!(
        verify < make_executable,
        "src/lib.rs calls make_file_executable before verify_extracted_binaries, \
         so a binary whose digest does not match is made executable anyway"
    );
}

/// The staged release moves into place only after its binaries are executable.
/// Moving it first would install binaries that were never made executable.
#[test]
fn the_release_is_committed_after_it_is_made_executable() {
    let lib = include_str!("lib.rs");
    let (_, stage) = lib
        .split_once("let stage = |staging_dir:")
        .expect("download_matching_release must stage the release");
    let (stage, install) = stage
        .split_once("install_release(")
        .expect("download_matching_release must install the staged release");
    assert!(stage.contains("host.make_file_executable(path)"));
    assert!(install.trim_start().starts_with("&version_dir,"));
    assert!(install
        .split(',')
        .nth(1)
        .is_some_and(|arg| arg.trim() == "stage"));
    let helper = lib.split_once("fn install_release(").unwrap().1;
    let helper = helper.split_once("\n}").unwrap().0;
    assert!(
        helper
            .split_whitespace()
            .collect::<String>()
            .contains("stage(&staging).and_then(|()|commit_release_dir(&staging,"),
        "install_release must commit only after the staging callback succeeds"
    );
}

/// The extension, the root crate and `al-lsp` ship together, so their versions
/// are one number. A mismatch would make every `--extension-build` check warn.
#[test]
fn extension_and_al_lsp_versions_are_equal() {
    fn package_version(manifest: &str) -> String {
        manifest
            .lines()
            .skip_while(|line| line.trim() != "[package]")
            .skip(1)
            .take_while(|line| !line.trim().starts_with('['))
            .find_map(|line| {
                line.trim().strip_prefix("version").map(|rest| {
                    rest.trim_start_matches([' ', '=', '"'])
                        .trim_end_matches('"')
                        .to_string()
                })
            })
            .expect("manifest declares a package version")
    }
    let extension_toml = include_str!("../extension.toml")
        .lines()
        .find_map(|line| {
            line.strip_prefix("version = \"")
                .map(|rest| rest.trim_end_matches('"').to_string())
        })
        .expect("extension.toml declares a version");
    let root = package_version(include_str!("../Cargo.toml"));
    let lsp = package_version(include_str!("../crates/al-lsp/Cargo.toml"));
    assert_eq!(
        (extension_toml.as_str(), root.as_str()),
        (lsp.as_str(), lsp.as_str()),
        "extension.toml, root Cargo.toml and crates/al-lsp/Cargo.toml versions must be equal"
    );
}

/// The release dry-run recipe echoes `--- k/N` for each step, and
/// `Docs/testing-guide.md` section 7 lists the same steps. This fails when a
/// step is added or removed in only one of them.
#[test]
fn release_dryrun_steps_match_the_testing_guide() {
    fn step_marker(line: &str) -> Option<(usize, usize)> {
        let rest = line.split("--- ").nth(1)?;
        let (k, rest) = rest.split_once('/')?;
        let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
        Some((k.parse().ok()?, n.parse().ok()?))
    }

    let makefile = include_str!("../Makefile");
    let mut in_recipe = false;
    let mut markers = Vec::new();
    for line in makefile.lines() {
        if line.starts_with("release-dryrun:") {
            in_recipe = true;
        } else if in_recipe && !line.is_empty() && !line.starts_with('\t') && !line.starts_with('#')
        {
            break;
        } else if in_recipe {
            markers.extend(step_marker(line));
        }
    }
    assert!(
        !markers.is_empty(),
        "release-dryrun has no `--- k/N` step echoes"
    );
    let total = markers[0].1;
    assert!(total > 0, "release-dryrun declares zero steps");
    assert!(
        markers.iter().all(|&(_, n)| n == total),
        "release-dryrun step echoes disagree on the total: {markers:?}"
    );
    let numbers: Vec<usize> = markers.iter().map(|&(k, _)| k).collect();
    let expected: Vec<usize> = (1..=total).collect();
    assert_eq!(
        numbers, expected,
        "release-dryrun echoes steps {numbers:?}, expected 1 to {total} in order"
    );

    let guide = include_str!("../Docs/testing-guide.md");
    let mut lines = guide.lines();
    assert!(
        lines
            .by_ref()
            .any(|line| line.trim_end() == "## 7. Release dry-run"),
        "Docs/testing-guide.md has no `## 7. Release dry-run` heading"
    );
    let items = lines
        .take_while(|line| !line.starts_with("## "))
        .filter(|line| {
            line.split_once('.')
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    assert_eq!(
        items, total,
        "Docs/testing-guide.md section 7 lists {items} numbered steps, but release-dryrun runs {total}"
    );
}

/// The lines of job `job` in a workflow, from its key to the next job key.
fn job_lines<'a>(source: &'a str, job: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = source.lines().collect();
    let start = lines
        .iter()
        .position(|line| job_key(line) == Some(job))
        .unwrap_or_else(|| panic!("no job `{job}`"));
    let end = lines[start + 1..]
        .iter()
        .position(|line| job_key(line).is_some() || is_top_level_key(line))
        .map_or(lines.len(), |offset| start + 1 + offset);
    lines[start..end].to_vec()
}

/// The numbers in the value of a `timeout-minutes:` line, comment excluded.
/// A matrix expression such as `${{ cond && 90 || 45 }}` gives both.
fn timeout_minutes(line: &str) -> Vec<u64> {
    let value = line.split_once("timeout-minutes:").map_or("", |(_, v)| v);
    let value = value.split('#').next().unwrap_or("");
    value
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// release.yml builds `x86_64-apple-darwin` on a macOS runner, so the dev
/// semantic build must too.
#[test]
fn semantic_other_os_builds_the_x86_64_macos_target() {
    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    assert!(release.contains("target: x86_64-apple-darwin"));
    let job = job_lines(ci, "semantic-other-os").join("\n");
    assert!(
        job.contains("target: x86_64-apple-darwin"),
        "semantic-other-os has no x86_64-apple-darwin leg"
    );
    assert!(
        job.contains("${{ matrix.target || 'host' }}-cargo-"),
        "each semantic-other-os leg needs its own cache key, with the target before `cargo-`"
    );
}

/// The build script runs inside the cross image, so every `cross build` step
/// passes the commit in, and the commit is recorded with the 12 characters the
/// extension stamp uses.
#[test]
fn every_cross_build_passes_the_commit() {
    for (file, source) in [
        ("ci.yml", include_str!("../.github/workflows/ci.yml")),
        (
            "release.yml",
            include_str!("../.github/workflows/release.yml"),
        ),
    ] {
        assert!(
            source.contains(
                r#"echo "AL_BUILD_HASH=$(git rev-parse --short=12 HEAD)" >> "$GITHUB_ENV""#
            ),
            "{file} does not record AL_BUILD_HASH"
        );
        let lines: Vec<&str> = source.lines().collect();
        let builds: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].contains("run: cross build "))
            .collect();
        assert!(!builds.is_empty(), "{file} has no cross build step");
        for at in builds {
            let step_start = (0..at)
                .rev()
                .find(|&i| lines[i].trim_start().starts_with("- name:"))
                .unwrap_or_else(|| panic!("{file}:{} has no step name", at + 1));
            assert!(
                lines[step_start..at]
                    .iter()
                    .any(|line| line.contains("CROSS_CONTAINER_OPTS:")
                        && line.contains("-e AL_BUILD_HASH")),
                "{file}:{}: the cross build does not pass AL_BUILD_HASH into the container",
                at + 1
            );
        }
    }
}

/// The release preflight waits CI_TIMEOUT_SECONDS for the CI run. The wait must
/// outlast the longest ci.yml job limit, and the preflight job must outlast the wait.
#[test]
fn release_ci_wait_outlasts_every_ci_job() {
    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    let longest_ci_minutes = ci
        .lines()
        .filter(|line| line.starts_with("    timeout-minutes:"))
        .flat_map(timeout_minutes)
        .max()
        .expect("ci.yml has job timeouts");
    let wait_seconds: u64 = release
        .lines()
        .find_map(|line| line.trim().strip_prefix("CI_TIMEOUT_SECONDS:"))
        .map(|value| value.trim().trim_matches('"').parse().expect("a number"))
        .expect("release.yml sets CI_TIMEOUT_SECONDS");
    // A maintainer who runs `check-release-hygiene.sh --require-ci` locally gets the
    // script's default, so it must outlast the same jobs.
    let script_default_seconds: u64 = include_str!("../scripts/check-release-hygiene.sh")
        .lines()
        .find_map(|line| line.strip_prefix("CI_TIMEOUT_SECONDS=\"${CI_TIMEOUT_SECONDS:-"))
        .and_then(|rest| rest.strip_suffix("}\""))
        .map(|value| value.parse().expect("a number"))
        .expect("check-release-hygiene.sh sets a CI_TIMEOUT_SECONDS default");
    let preflight_minutes = job_lines(release, "release-preflight")
        .iter()
        .find(|line| line.starts_with("    timeout-minutes:"))
        .map(|line| timeout_minutes(line)[0])
        .expect("release-preflight has a timeout");
    assert!(
        wait_seconds > longest_ci_minutes * 60,
        "CI_TIMEOUT_SECONDS {wait_seconds} must exceed the longest ci.yml job limit ({longest_ci_minutes} min)"
    );
    assert!(
        script_default_seconds > longest_ci_minutes * 60,
        "the CI_TIMEOUT_SECONDS default {script_default_seconds} in check-release-hygiene.sh must exceed the longest ci.yml job limit ({longest_ci_minutes} min)"
    );
    assert!(
        preflight_minutes * 60 > wait_seconds,
        "release-preflight limit {preflight_minutes} min must outlast the CI wait ({wait_seconds} s)"
    );
}

/// The release status file of the current version records the live BC
/// contract's step counts, or lists the contract as not run on the tag.
/// `scripts/check-release-hygiene.sh` runs the same check.
#[test]
fn the_release_status_records_the_live_contract_result() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("scripts/check-live-contract-evidence.sh");
    let check = |file: &Path, version: &str| {
        let output = std::process::Command::new("bash")
            .arg(&script)
            .arg(file)
            .arg(version)
            .output()
            .expect("bash runs the check");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };

    let version = env!("CARGO_PKG_VERSION");
    let findings = root.join("Docs/campaign/findings");
    let suffix = format!("-v{version}.json");
    let current: Vec<_> = std::fs::read_dir(&findings)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("release-status-") && name.ends_with(&suffix))
        })
        .collect();
    for file in &current {
        let (passed, text) = check(file, version);
        assert!(passed, "{}: {text}", file.display());
    }

    let scratch =
        std::env::temp_dir().join(format!("live-contract-evidence-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    for (name, published, expected) in [
        (
            "counts",
            r#"{"tag":"v9.9.9","liveContract":{"passed":3,"skipped":1,"failed":0}}"#,
            Some("3 passed, 1 skipped, 0 failed"),
        ),
        (
            "unverified",
            r#"{"tag":"v9.9.9","unverifiedOnTag":["liveContract"]}"#,
            Some("not run on the tag"),
        ),
        (
            "neither",
            r#"{"tag":"v9.9.9","unverifiedOnTag":["galleryLifecycle"]}"#,
            None,
        ),
        (
            "both",
            r#"{"tag":"v9.9.9","liveContract":{"passed":3,"skipped":0,"failed":0},"unverifiedOnTag":["liveContract"]}"#,
            None,
        ),
        (
            "text count",
            r#"{"tag":"v9.9.9","liveContract":{"passed":"3","skipped":0,"failed":0}}"#,
            None,
        ),
        (
            "missing count",
            r#"{"tag":"v9.9.9","liveContract":{"passed":3,"failed":0}}"#,
            None,
        ),
        (
            "other tag",
            r#"{"tag":"v9.9.8","liveContract":{"passed":3,"skipped":0,"failed":0}}"#,
            None,
        ),
    ] {
        let file = scratch.join(format!("{}.json", name.replace(' ', "-")));
        std::fs::write(
            &file,
            format!(r#"{{"asOf":"2026-12-20","published":{published}}}"#),
        )
        .unwrap();
        let (passed, text) = check(&file, "9.9.9");
        match expected {
            Some(line) => assert!(passed && text.contains(line), "{name}: {text}"),
            None => assert!(!passed, "{name} passed: {text}"),
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);

    let hygiene = include_str!("../scripts/check-release-hygiene.sh");
    assert!(
        hygiene.contains("\ncheck_live_contract_evidence\n"),
        "check-release-hygiene.sh does not run check_live_contract_evidence"
    );
}
