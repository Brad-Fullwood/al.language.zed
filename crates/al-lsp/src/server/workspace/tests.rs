use super::*;
use al_project::errors::DiscoveryError;
use serde_json::json;

fn missing_compiler() -> DiscoveryError {
    DiscoveryError::AlToolNotInstalled {
        install_cmd: String::new(),
    }
}

fn inaccessible_tool_store() -> DiscoveryError {
    DiscoveryError::ToolchainDirectory {
        path: ".dotnet/tools/.store".into(),
        source: std::io::ErrorKind::PermissionDenied.into(),
    }
}

#[tokio::test]
async fn offline_signatures_require_confirmed_absence_on_every_reindex() {
    let workspace = Workspace::new();
    refresh_offline_builtins(&workspace, &missing_compiler()).await;
    assert!(!workspace.builtins.read().unwrap().is_empty());
    assert!(!workspace.semantic_cache.read().unwrap().is_empty());

    refresh_offline_builtins(&workspace, &inaccessible_tool_store()).await;
    assert!(workspace.builtins.read().unwrap().is_empty());
    {
        let cache = workspace.semantic_cache.read().unwrap();
        assert!(cache.is_empty());
        assert!(cache.version().is_empty());
        assert!(cache.get_method("TableClass", "SetRange").is_none());
    }

    refresh_offline_builtins(&workspace, &missing_compiler()).await;
    let cache = workspace.semantic_cache.read().unwrap();
    assert!(cache.get_method("TableClass", "SetRange").is_some());
}

#[tokio::test]
async fn offline_signatures_yield_to_the_first_installed_compiler() {
    use al_project::toolchain::{AlToolchain, AnalyzerPaths};

    let workspace = Workspace::new();
    refresh_offline_builtins(&workspace, &missing_compiler()).await;
    assert!(workspace.toolchain.read().await.is_none());
    assert!(workspace.semantic.read().await.is_none());
    assert!(workspace.error_codes.is_empty());
    {
        let cache = workspace.semantic_cache.read().unwrap();
        assert!(cache.get_method("TextClass", "Split").is_some());
        assert!(cache.get_method("TableClass", "SetRange").is_some());
    }

    let compiler = AlToolchain {
        alc: "alc.dll".into(),
        aldoc: None,
        code_analysis: "Microsoft.Dynamics.Nav.CodeAnalysis.dll".into(),
        analyzers: AnalyzerPaths {
            code_cop: Default::default(),
            app_source_cop: Default::default(),
            ui_cop: Default::default(),
            per_tenant_cop: Default::default(),
            common: Default::default(),
            custom: Vec::new(),
        },
        dotnet_root: Default::default(),
        version: "0.0.0.0".to_string(),
    };
    al_workspace::set_toolchain(&workspace, compiler).await;
    assert!(workspace.builtins.read().unwrap().is_empty());
    // A slower discovery that found no compiler must not repopulate it.
    refresh_offline_builtins(&workspace, &missing_compiler()).await;
    assert!(workspace.semantic_cache.read().unwrap().is_empty());
    assert!(workspace.builtins.read().unwrap().is_empty());

    // An inconclusive result racing with installed signatures cannot erase them.
    let (_, types) = crate::semantic::cache::offline_builtins().unwrap();
    crate::semantic::set_builtins(&workspace, types, "0.0.0.0");
    refresh_offline_builtins(&workspace, &inaccessible_tool_store()).await;
    let cache = workspace.semantic_cache.read().unwrap();
    assert_eq!(cache.version(), "0.0.0.0");
    assert!(cache.get_method("TextClass", "Split").is_some());
}

fn write_manifest_app(path: &std::path::Path, id: &str, version: &str) {
    use std::io::Write;

    let mut bytes = Vec::from(&b"NAVX"[..]);
    bytes.resize(40, 0);
    let mut zip_bytes = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("NavxManifest.xml", options).unwrap();
        write!(
            zip,
            r#"<Package><App Id="{id}" Name="Dependency" Publisher="Test" Version="{version}" /></Package>"#
        )
        .unwrap();
        zip.finish().unwrap();
    }
    bytes.extend_from_slice(&zip_bytes);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn strip_line_comments() {
    let input = r#"{
  // This is a comment
  "key": "value"
}"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["key"], "value");
}

#[test]
fn strip_block_comments() {
    let input = r#"{
  /* block comment */
  "key": "value"
}"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["key"], "value");
}

#[test]
fn preserve_url_in_string() {
    let input = r#"{"url": "https://example.com"}"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["url"], "https://example.com");
}

#[test]
fn preserve_comment_like_string() {
    let input = r#"{"note": "// not a comment"}"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["note"], "// not a comment");
}

#[test]
fn strip_crlf_line_comments() {
    let input = "{\r\n  // comment\r\n  \"key\": \"value\"\r\n}";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["key"], "value");
}

#[test]
fn trailing_comma_in_object_is_tolerated() {
    // Zed permits this; serde_json alone rejects it ("trailing comma").
    let input = r#"{ "a": 1, "b": 2, }"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
    assert_eq!(parsed["b"], 2);
}

#[test]
fn trailing_comma_in_array_is_tolerated() {
    let input = r#"{ "xs": [1, 2, 3,] }"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["xs"], json!([1, 2, 3]));
}

#[test]
fn trailing_comma_before_nested_close_like_real_zed_settings() {
    // Reproduces the reported failure: a trailing comma after the last key
    // of a nested object (the `theme` block in a real Zed settings.json).
    let input = "{\n  \"ui_font_size\": 16,\n  \"theme\": {\n    \"mode\": \"dark\",\n    \"dark\": \"Business Central Dark\",\n  },\n}";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["ui_font_size"], 16);
    assert_eq!(parsed["theme"]["dark"], "Business Central Dark");
}

#[test]
fn multibyte_utf8_survives_trailing_comma_strip() {
    // Regression: the previous in-module `strip_trailing_commas` cast each
    // byte to `char`, corrupting multi-byte UTF-8 (e.g. emoji in a theme
    // name or comment) whenever the settings had a trailing comma.
    let input = r#"{ "name": "Test 😀", "accent": "café", "value": 1, }"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["name"], "Test 😀");
    assert_eq!(parsed["accent"], "café");
    assert_eq!(parsed["value"], 1);
}

#[test]
fn comma_inside_string_is_not_stripped() {
    let input = r#"{ "list": "a, b, c", "n": 1 }"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["list"], "a, b, c");
    assert_eq!(parsed["n"], 1);
}

#[test]
fn comments_and_trailing_commas_together() {
    let input = "{\n  // leading\n  \"a\": 1, // inline\n  \"b\": [1, 2,], /* block */\n}";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
    assert_eq!(parsed["b"], json!([1, 2]));
}

#[test]
fn deep_merge_preserves_base_keys() {
    let base = json!({"a": 1, "b": 2});
    let overrides = json!({"c": 3});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["a"], 1);
    assert_eq!(merged["b"], 2);
    assert_eq!(merged["c"], 3);
}

#[test]
fn deep_merge_recurses_objects() {
    let base = json!({"lsp": {"other": {"enabled": true}}});
    let overrides = json!({"lsp": {"al-lsp": {"settings": {}}}});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["lsp"]["other"]["enabled"], true);
    assert!(merged["lsp"]["al-lsp"].is_object());
}

#[test]
fn fill_missing_keeps_user_non_objects() {
    let base = json!({"theme": "dark"});
    let overrides = json!({"theme": "light"});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["theme"], "dark");
}

#[test]
fn fill_missing_keeps_user_arrays() {
    let base = json!({"items": [1, 2]});
    let overrides = json!({"items": [3, 4, 5]});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["items"], json!([1, 2]));
}

#[test]
fn recommended_settings_has_al_lsp_section() {
    let settings = recommended_al_settings();
    assert!(settings["lsp"]["al-lsp"]["settings"].is_object());
    assert!(settings["languages"]["AL"].is_object());
}

fn manifest(
    id: &str,
    version: &str,
    dependencies: &[(&str, &str)],
) -> al_symbols::manifest::NavxManifest {
    al_symbols::manifest::NavxManifest {
        app_id: id.to_string(),
        name: format!("App {id}"),
        publisher: "Tests".to_string(),
        version: version.to_string(),
        brief: String::new(),
        dependencies: dependencies
            .iter()
            .map(
                |(dep_id, min_version)| al_symbols::manifest::ManifestDependency {
                    app_id: dep_id.to_string(),
                    name: format!("App {dep_id}"),
                    publisher: "Tests".to_string(),
                    min_version: min_version.to_string(),
                },
            )
            .collect(),
        preprocessor_symbols: Vec::new(),
    }
}

#[test]
fn transitive_dependencies_of_downloaded_packages_are_queued() {
    let downloaded = vec![manifest("A", "1.0.0.0", &[("B", "2.0.0.0")])];
    let available = vec![manifest("A", "1.0.0.0", &[("B", "2.0.0.0")])];
    let mut visited: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
    let next = next_transitive_dependencies(&downloaded, &available, &mut visited);
    assert_eq!(
        next.len(),
        1,
        "B is declared by A and not present: {next:?}"
    );
    assert_eq!(next[0].id, "B");
    assert_eq!(next[0].version, "2.0.0.0");
    assert!(
        visited.contains("b"),
        "the queued dependency must be marked visited"
    );
}

#[test]
fn already_satisfied_or_visited_dependencies_are_not_requeued() {
    let downloaded = vec![manifest(
        "A",
        "1.0.0.0",
        &[("B", "2.0.0.0"), ("C", "1.0.0.0")],
    )];
    // B is already on disk at a new-enough version; C was requested before.
    let available = vec![manifest("B", "2.5.0.0", &[])];
    let mut visited: std::collections::HashSet<String> =
        ["a".to_string(), "c".to_string()].into_iter().collect();
    let next = next_transitive_dependencies(&downloaded, &available, &mut visited);
    assert!(next.is_empty(), "nothing new to download: {next:?}");
}

#[test]
fn an_older_available_package_still_queues_the_dependency() {
    let downloaded = vec![manifest("A", "1.0.0.0", &[("B", "3.0.0.0")])];
    let available = vec![manifest("B", "2.0.0.0", &[])];
    let mut visited: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
    let next = next_transitive_dependencies(&downloaded, &available, &mut visited);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].id, "B");
}

#[test]
fn a_dependency_cycle_terminates_via_the_visited_set() {
    // A depends on B, B depends back on A.
    let mut visited: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
    let first = next_transitive_dependencies(
        &[manifest("A", "1.0.0.0", &[("B", "1.0.0.0")])],
        &[],
        &mut visited,
    );
    assert_eq!(first.len(), 1);
    let second = next_transitive_dependencies(
        &[manifest("B", "1.0.0.0", &[("A", "1.0.0.0")])],
        &[],
        &mut visited,
    );
    assert!(
        second.is_empty(),
        "the cycle must not requeue A: {second:?}"
    );
}

#[test]
fn transitive_depth_cap_is_bounded() {
    assert!(
        (1..=16).contains(&MAX_TRANSITIVE_DEPENDENCY_DEPTH),
        "the depth cap must stay a small bound"
    );
}

#[test]
fn unreadable_manifests_are_skipped_rather_than_failing_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let bogus = dir.path().join("not-an-app.app");
    std::fs::write(&bogus, b"definitely not a NAVX package").unwrap();
    assert!(read_manifests(&[bogus]).is_empty());
}

#[test]
fn download_source_display_names() {
    assert_eq!(DownloadSource::Server.display_name(), "BC server");
    assert_eq!(DownloadSource::NuGet.display_name(), "NuGet");
}

#[test]
fn missing_symbol_prompt_does_not_promise_a_newer_preview_will_match() {
    let dependency = al_project::project::AppDependency {
        id: "app-a".into(),
        name: "Freight Rates".into(),
        publisher: "Orchard".into(),
        version: "2.3-preview".into(),
    };
    let mut package = al_symbols::model::SymbolPackage {
        internals_visible_to: Vec::new(),
        app_id: dependency.id.clone(),
        name: dependency.name.clone(),
        publisher: dependency.publisher.clone(),
        version: "2.4.0.0".into(),
        objects: vec![],
        object_count: 0,
    };
    let missing = missing_dependencies(
        std::slice::from_ref(&dependency),
        std::slice::from_ref(&package),
    );
    assert_eq!(missing.len(), 1);
    package.version = "2.3-PREVIEW".into();
    assert!(package.satisfies_dependency(&dependency));
    assert_eq!(
        missing_symbol_prompt(&missing),
        "AL project has 1 missing symbol package. app.json requests Freight Rates 2.3-preview. Download now?"
    );
}

#[test]
fn missing_symbol_prompt_limits_manifest_text_to_the_first_dependency() {
    let first = al_project::project::AppDependency {
        id: "app-a".into(),
        name: format!("Freight\n{}", "é".repeat(200)),
        publisher: "Orchard".into(),
        version: "2.3.0.0\r".into(),
    };
    let second = al_project::project::AppDependency {
        id: "app-b".into(),
        name: "Other package".into(),
        ..first.clone()
    };
    let message = missing_symbol_prompt(&[first, second]);
    assert!(message
        .starts_with("AL project has 2 missing symbol packages. app.json requests Freight\\n"));
    assert!(message.ends_with("… 2.3.0.0\\r. Download now?"));
    assert!(!message.contains("Other package"));
    assert_eq!(message.lines().count(), 1);
}

#[test]
fn dependency_check_does_not_treat_one_cached_package_as_all_dependencies() {
    let dependencies = vec![
        al_project::project::AppDependency {
            id: "app-a".into(),
            name: "A".into(),
            publisher: "P".into(),
            version: "1.0.0.0".into(),
        },
        al_project::project::AppDependency {
            id: "app-b".into(),
            name: "B".into(),
            publisher: "P".into(),
            version: "1.0.0.0".into(),
        },
    ];
    let packages = vec![al_symbols::model::SymbolPackage {
        internals_visible_to: Vec::new(),
        app_id: "APP-A".into(),
        name: "A".into(),
        publisher: "P".into(),
        version: "1.2.0.0".into(),
        objects: vec![],
        object_count: 0,
    }];

    let missing = missing_dependencies(&dependencies, &packages);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].id, "app-b");
}

#[test]
fn dependency_check_requires_minimum_version() {
    assert!(al_symbols::model::version_at_least(
        "27.4.10.0",
        "27.3.999.0"
    ));
    assert!(al_symbols::model::version_at_least("27.3", "27.3.0.0"));
    assert!(!al_symbols::model::version_at_least(
        "26.9.999.0",
        "27.0.0.0"
    ));
    assert!(!al_symbols::model::version_at_least("preview", "27.0.0.0"));
    assert!(al_symbols::model::version_at_least("preview", "PREVIEW"));
}

#[test]
fn path_dependency_check_uses_manifest_identity_and_minimum_version() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("misleading-filename.app");
    write_manifest_app(&package, "wanted-id", "2.1.0.0");
    let dependencies = vec![
        al_project::project::AppDependency {
            id: "WANTED-ID".into(),
            name: "Dependency".into(),
            publisher: "Test".into(),
            version: "2.0.0.0".into(),
        },
        al_project::project::AppDependency {
            id: "other-id".into(),
            name: "Other".into(),
            publisher: "Test".into(),
            version: "1.0.0.0".into(),
        },
    ];

    let missing = missing_dependencies_in_paths(&dependencies, &[package]).unwrap();

    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].id, "other-id");
}

#[test]
fn path_dependency_check_rejects_unreadable_package_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("broken.app");
    std::fs::write(&package, b"not a package").unwrap();

    let error = missing_dependencies_in_paths(&[], &[package]).unwrap_err();

    assert!(error.contains("could not be read"));
    assert!(error.contains("broken.app"));
}

/// (`al.nugetFeeds` / `al.useOnlyCustomFeeds` parity):
/// custom feeds take priority; defaults are appended unless the
/// only-custom flag is set.
#[test]
fn effective_feeds_honor_custom_and_only_flags() {
    let mut cfg = al_project::config::AlConfig::default();
    let feeds = effective_nuget_feeds(&cfg);
    assert_eq!(feeds.len(), 5, "the five public Microsoft feeds");

    cfg.nuget_feeds = vec![al_project::config::NuGetFeedConfig {
        name: "corp".into(),
        url: "https://nuget.corp.example/v3/index.json".into(),
    }];
    let feeds = effective_nuget_feeds(&cfg);
    assert_eq!(feeds.len(), 6);
    assert!(
        !feeds[0].microsoft_source,
        "a custom feed is asked for symbols IDs"
    );
    assert_eq!(
        feeds[0].index_url,
        "https://nuget.corp.example/v3/index.json"
    );

    cfg.use_only_custom_feeds = true;
    let feeds = effective_nuget_feeds(&cfg);
    assert_eq!(feeds.len(), 1);
    assert_eq!(feeds[0].name, "corp");
}

#[test]
fn a_cleartext_feed_on_the_local_network_is_dropped() {
    let cfg = al_project::config::AlConfig {
        nuget_feeds: vec![
            al_project::config::NuGetFeedConfig {
                name: "internal".into(),
                url: "http://10.0.0.5:8081/v3/index.json".into(),
            },
            al_project::config::NuGetFeedConfig {
                name: "local".into(),
                url: "http://127.0.0.1:8081/v3/index.json".into(),
            },
        ],
        use_only_custom_feeds: true,
        ..al_project::config::AlConfig::default()
    };

    let feeds = effective_nuget_feeds(&cfg);

    assert_eq!(feeds.len(), 1, "{feeds:?}");
    assert_eq!(feeds[0].name, "local");
}

#[test]
fn map_nuget_feeds_preserves_index_urls_and_kinds_in_order() {
    let feeds = vec![
        al_project::project::NuGetFeed {
            name: "first".to_string(),
            index_url: "https://a.example/index.json".to_string(),
            microsoft_source: true,
        },
        al_project::project::NuGetFeed {
            name: "second".to_string(),
            index_url: "https://b.example/index.json".to_string(),
            microsoft_source: false,
        },
    ];
    let mapped = map_nuget_feeds(&feeds);
    assert_eq!(mapped.len(), 2);
    // The `name` field is dropped.
    assert_eq!(mapped[0].index_url, "https://a.example/index.json");
    assert_eq!(mapped[1].index_url, "https://b.example/index.json");
    assert!(mapped[0].microsoft_source && !mapped[1].microsoft_source);
}

#[test]
fn map_nuget_feeds_empty_yields_empty() {
    let mapped = map_nuget_feeds(&[]);
    assert!(mapped.is_empty());
}

#[test]
fn ensure_parent_dir_creates_missing_parents() {
    let tmp = std::env::temp_dir().join(format!("al-ws-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let target = tmp.join("nested").join("deep").join("file.txt");
    ensure_parent_dir(&target).unwrap();
    assert!(target.parent().unwrap().is_dir());
    std::fs::write(&target, b"ok").unwrap();
    assert!(target.exists());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn ensure_parent_dir_handles_path_without_parent() {
    // A bare relative file name has parent == "" — create_dir_all("") is Ok.
    let p = Path::new("just_a_name");
    assert!(ensure_parent_dir(p).is_ok());
}

#[test]
fn log_source_availability_handles_empty_and_missing_files() {
    // Empty package list: no-op, no panic.
    log_source_availability(&[]);
    // Non-existent and malformed package paths are logged as inspection
    // errors rather than being misclassified as source-less packages.
    log_source_availability(&[PathBuf::from("/nonexistent/Some.App.app")]);
    // Path with no file stem must fall back to "unknown" without panic.
    log_source_availability(&[PathBuf::from("/")]);
}

/// RAII guard that snapshots and restores process env vars used by the
/// path helpers, so these serial tests don't leak state into one another.
struct EnvGuard {
    keys: Vec<(&'static str, Option<String>)>,
}
impl EnvGuard {
    fn new(keys: &[&'static str]) -> Self {
        let snapshot = keys.iter().map(|&k| (k, std::env::var(k).ok())).collect();
        Self { keys: snapshot }
    }
    fn set(&self, key: &str, val: &Path) {
        std::env::set_var(key, val);
    }
    fn remove(&self, key: &str) {
        std::env::remove_var(key);
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.keys {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn sentinel_path_uses_xdg_data_home() {
    let guard = EnvGuard::new(&["XDG_DATA_HOME", "HOME"]);
    let base = std::env::temp_dir().join("al-xdg-data");
    guard.set("XDG_DATA_HOME", &base);
    let p = sentinel_path().expect("path should resolve from XDG_DATA_HOME");
    assert_eq!(p, base.join("al-lsp").join(".settings-prompt-shown"));
}

#[test]
#[serial_test::serial]
fn sentinel_path_falls_back_to_home() {
    let guard = EnvGuard::new(&["XDG_DATA_HOME", "HOME"]);
    guard.remove("XDG_DATA_HOME");
    let home = std::env::temp_dir().join("al-home");
    guard.set("HOME", &home);
    let p = sentinel_path().expect("path should resolve from HOME fallback");
    assert_eq!(
        p,
        home.join(".local/share")
            .join("al-lsp")
            .join(".settings-prompt-shown")
    );
}

#[test]
#[serial_test::serial]
fn sentinel_path_none_without_env() {
    let guard = EnvGuard::new(&["XDG_DATA_HOME", "HOME"]);
    guard.remove("XDG_DATA_HOME");
    guard.remove("HOME");
    assert!(sentinel_path().is_none());
}

#[test]
#[serial_test::serial]
fn settings_prompt_round_trip_via_sentinel() {
    let guard = EnvGuard::new(&["XDG_DATA_HOME", "HOME"]);
    let base = std::env::temp_dir().join(format!("al-sentinel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_DATA_HOME", &base);
    assert!(!settings_prompt_shown());
    mark_settings_prompt_shown();
    assert!(settings_prompt_shown());
    assert!(sentinel_path().unwrap().exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(target_os = "linux")]
fn write_zed_settings(guard: &EnvGuard, contents: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "al-zedcfg-{}-{}",
        std::process::id(),
        // unique-ish per call so cases don't collide
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_CONFIG_HOME", &base);
    let path = zed_settings_path().unwrap();
    ensure_parent_dir(&path).unwrap();
    std::fs::write(&path, contents).unwrap();
    base
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_true_when_both_sections_present() {
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = write_zed_settings(
        &guard,
        r#"{
            "lsp": { "al-lsp": { "settings": {} } },
            "languages": { "AL": { "language_servers": ["al-lsp"] } }
        }"#,
    );
    assert!(zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_false_when_language_server_missing() {
    // Has the lsp.al-lsp block, but language_servers is empty: must be false
    // (the documented guard against "present but broken" settings).
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = write_zed_settings(
        &guard,
        r#"{
            "lsp": { "al-lsp": { "settings": {} } },
            "languages": { "AL": { "language_servers": [] } }
        }"#,
    );
    assert!(!zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_false_when_no_lsp_section() {
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    // Mentions "al-lsp" only in language_servers, so the early text check
    // passes, but lsp.al-lsp is absent → false.
    let base = write_zed_settings(
        &guard,
        r#"{ "languages": { "AL": { "language_servers": ["al-lsp"] } } }"#,
    );
    assert!(!zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_false_when_file_missing() {
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = std::env::temp_dir().join(format!("al-zedcfg-missing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_CONFIG_HOME", &base);
    assert!(!zed_has_al_settings());
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn apply_recommended_settings_creates_and_merges() {
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = std::env::temp_dir().join(format!("al-apply-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_CONFIG_HOME", &base);
    let path = zed_settings_path().unwrap();
    // Pre-existing user setting that must survive the merge.
    ensure_parent_dir(&path).unwrap();
    std::fs::write(&path, r#"{ "ui_font_size": 18, "theme": "Custom" }"#).unwrap();

    apply_recommended_settings().unwrap();

    let written = std::fs::read_to_string(&path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(v["languages"]["AL"]["language_servers"][0], "al-lsp");
    assert!(v["lsp"]["al-lsp"]["settings"].is_object());
    assert_eq!(v["ui_font_size"], 18);
    assert_eq!(v["theme"], "Custom");
    // The just-written file is itself recognized as having AL settings.
    assert!(zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn block_comment_preserves_following_keys() {
    let input = "{\n  \"a\": 1,\n  /* this\n     spans\n     lines */\n  \"b\": 2\n}";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
    assert_eq!(parsed["b"], 2);
}

#[test]
fn unterminated_block_comment_does_not_panic_and_strips_to_eof() {
    // Hits the `None => break` arm of the block-comment loop: the comment
    // runs to EOF without a closing `*/`. The content up to the comment is
    // still valid JSON, so the value before it must parse.
    let input = "{ \"a\": 1 } /* dangling comment never closed";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
}

#[test]
fn escaped_quote_inside_string_is_not_treated_as_string_end() {
    // Hits the `escape_next` path: a backslash-escaped quote must not close
    // the JSON string, so the `//` that follows stays inside the string and
    // is NOT stripped as a comment.
    let input = r#"{ "path": "C:\\dir\"// still in string", "n": 1 }"#;
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["path"], r#"C:\dir"// still in string"#);
    assert_eq!(parsed["n"], 1);
}

#[test]
fn lone_slash_not_a_comment_is_an_error_not_silently_dropped() {
    // A bare `/` that is neither `//` nor `/*` must be preserved (pushed),
    // which then makes the JSON invalid — proving it was NOT swallowed.
    let input = r#"{ "a": 1 / 2 }"#;
    assert!(strip_jsonc_comments_and_parse(input).is_err());
}

#[test]
fn malformed_json_after_stripping_returns_err() {
    // Comment stripping succeeds but the residue is not valid JSON.
    let input = "{ // comment\n  not valid json here\n}";
    assert!(strip_jsonc_comments_and_parse(input).is_err());
}

#[test]
fn fill_missing_keeps_base_scalar_over_object() {
    // base has a scalar where the override has an object: the base scalar stays.
    let base = json!({"al-lsp": "scalar"});
    let overrides = json!({"al-lsp": {"settings": {"x": 1}}});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["al-lsp"], "scalar");
}

#[test]
fn fill_missing_keeps_base_object_over_scalar() {
    // Inverse: base has an object, override has a scalar. The base object stays.
    let base = json!({"al-lsp": {"settings": {"x": 1}}});
    let overrides = json!({"al-lsp": "scalar"});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert!(merged["al-lsp"].is_object());
    assert_eq!(merged["al-lsp"]["settings"]["x"], 1);
}

#[test]
fn deep_merge_recurses_three_levels_deep() {
    let base = json!({"a": {"b": {"keep": 1}}});
    let overrides = json!({"a": {"b": {"add": 2}}});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["a"]["b"]["keep"], 1);
    assert_eq!(merged["a"]["b"]["add"], 2);
}

#[test]
fn recommended_settings_registers_al_lsp_language_server() {
    let s = recommended_al_settings();
    let servers = s["languages"]["AL"]["language_servers"]
        .as_array()
        .expect("language_servers must be an array");
    assert!(
        servers.iter().any(|v| v.as_str() == Some("al-lsp")),
        "recommended settings must register the al-lsp language server"
    );
    // The al debugger and code-analysis flag are also part of the contract.
    assert_eq!(s["languages"]["AL"]["debuggers"][0], "al");
    assert_eq!(
        s["lsp"]["al-lsp"]["settings"]["al.enableCodeAnalysis"],
        true
    );
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_false_when_text_lacks_al_lsp_marker() {
    // The fast `!content.contains("al-lsp")` early-out: a settings file with
    // no mention of al-lsp at all returns false without parsing.
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = write_zed_settings(&guard, r#"{ "ui_font_size": 14 }"#);
    assert!(!zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_false_when_jsonc_is_malformed() {
    // Contains "al-lsp" (passes the text gate) but the JSON is broken, so
    // strip_jsonc_comments_and_parse errors → the function returns false.
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = write_zed_settings(&guard, r#"{ "lsp": { "al-lsp": broken }"#);
    assert!(!zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn zed_has_al_settings_tolerates_comments_around_real_settings() {
    // JSONC comments must be stripped before the structural check, so a
    // commented but valid AL settings file is still recognized as valid.
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = write_zed_settings(
        &guard,
        "{\n  // language server config\n  \"lsp\": { \"al-lsp\": { \"settings\": {} } },\n  \"languages\": { \"AL\": { \"language_servers\": [\"al-lsp\"] } },\n}",
    );
    assert!(zed_has_al_settings());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn apply_recommended_settings_creates_file_when_absent() {
    // Exercises the `else { json!({}) }` branch: no settings file exists yet.
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = std::env::temp_dir().join(format!("al-apply-fresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_CONFIG_HOME", &base);
    let path = zed_settings_path().unwrap();
    assert!(!path.exists(), "precondition: file must not exist");

    apply_recommended_settings().unwrap();

    assert!(path.exists(), "apply must create the settings file");
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(v["languages"]["AL"]["language_servers"][0], "al-lsp");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[serial_test::serial]
#[cfg(target_os = "linux")]
fn apply_recommended_settings_parses_existing_jsonc_with_comments() {
    // Exercises the JSONC read+strip branch of apply: the existing file has
    // comments and a trailing comma (legal in Zed) that must survive the
    // read-merge-write round-trip.
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let base = std::env::temp_dir().join(format!("al-apply-jsonc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    guard.set("XDG_CONFIG_HOME", &base);
    let path = zed_settings_path().unwrap();
    ensure_parent_dir(&path).unwrap();
    std::fs::write(
        &path,
        "{\n  // my editor prefs\n  \"ui_font_size\": 20,\n  \"theme\": \"Solarized\",\n}",
    )
    .unwrap();

    apply_recommended_settings().unwrap();

    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(v["ui_font_size"], 20);
    assert_eq!(v["theme"], "Solarized");
    assert!(v["lsp"]["al-lsp"]["settings"].is_object());
    let _ = std::fs::remove_dir_all(&base);
}

/// Build an `AlServer` (with a real tower-lsp `Client`) for in-process tests.
/// `LspService::new` wires a live client without spawning the LSP transport.
fn test_server() -> tower_lsp::LspService<crate::server::AlLsp> {
    let (service, _socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    service
}

#[tokio::test]
async fn malformed_project_is_returned_as_failed_initialization_state() {
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(root.path().join("app.json"), "{not json").expect("malformed manifest");
    let service = test_server();
    let server = service.inner();
    let state = server.workspace_init_state.clone();
    let result = initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(root.path()).expect("workspace URI")),
        Some(state.clone()),
        None,
        &server.init_controls,
    )
    .await;

    let error = result.expect_err("malformed app.json must fail initialization");
    state.send_replace(WorkspaceInitState::Failed(error.to_string()));
    assert!(matches!(
        state.borrow().clone(),
        WorkspaceInitState::Failed(message)
            if message.contains("app.json") || message.contains("JSON")
    ));
    assert_eq!(server.workspace.file_index.len(), 0);
    assert!(server.workspace.project.read().await.is_none());
}

/// The editor protocol has no warning field on a result, so the user is told
/// in a message, once for each change of the missing files.
#[tokio::test(flavor = "multi_thread")]
async fn files_missing_from_the_index_are_named_once_to_the_user() {
    use tower_lsp::lsp_types::{DidChangeWatchedFilesParams, FileChangeType, FileEvent};
    use tower_lsp::LanguageServer;

    let directory = tempfile::tempdir().expect("temporary workspace");
    // The temporary folder of macOS is a symbolic link. An editor names the
    // folder and its files by one spelling.
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Gaps","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    let bad = root.join("Bad.al");
    std::fs::write(&bad, b"codeunit 50101 Bad { } // \xff").unwrap();

    let (service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    let messages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&messages);
    let socket_task = tokio::spawn(async move {
        while let Some(request) = futures::StreamExt::next(&mut socket).await {
            if request.method() == "window/showMessage" {
                let text = request.params().unwrap()["message"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if text.contains("source index is incomplete") {
                    seen.lock().unwrap().push(text);
                }
            }
        }
    });
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(&root).unwrap());
    initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(&root).unwrap()),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    )
    .await
    .unwrap();
    let changed = || async {
        server
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent::new(
                    Url::from_file_path(&bad).unwrap(),
                    FileChangeType::CHANGED,
                )],
            })
            .await;
    };
    let shown = |count: usize| {
        let messages = Arc::clone(&messages);
        async move {
            for _ in 0..250 {
                if messages.lock().unwrap().len() >= count {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            messages.lock().unwrap().clone()
        }
    };

    let first = shown(1).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains("Bad.al"), "{first:?}");

    // The same gap again says nothing. The repair clears it, so the next
    // break is told again.
    changed().await;
    std::fs::write(&bad, "codeunit 50101 Bad { }").unwrap();
    changed().await;
    assert!(server.workspace.file_index.is_complete());
    assert!(server
        .workspace
        .file_index
        .find_by_object_name("Bad")
        .is_some());
    std::fs::write(&bad, b"codeunit 50101 Bad { } // \xff").unwrap();
    changed().await;
    assert!(!server.workspace.file_index.is_complete());
    assert!(server
        .workspace
        .file_index
        .find_by_object_name("Bad")
        .is_none());
    let second = shown(2).await;
    assert_eq!(second.len(), 2, "{second:?}");
    socket_task.abort();
}

/// A watched change after a failed start builds the index again, so the repair
/// of the cause needs no restart of the server.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_change_repairs_a_failed_start() {
    use tower_lsp::lsp_types::{
        DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
        FileChangeType, FileEvent, TextDocumentIdentifier, TextDocumentItem,
    };
    use tower_lsp::LanguageServer;

    let root = tempfile::tempdir().expect("temporary workspace");
    let manifest = root.path().canonicalize().unwrap().join("app.json");
    std::fs::write(&manifest, "{not json").unwrap();
    std::fs::write(root.path().join("Found.al"), "codeunit 50100 Found { }").unwrap();
    let (service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(root.path()).unwrap());
    server
        .workspace_init_state
        .send_replace(WorkspaceInitState::Failed("app.json is broken".to_string()));

    let mut tabs = Vec::new();
    for i in 0..2 {
        let path = manifest.with_file_name(format!("Clean{i}.al"));
        let text = format!("codeunit 5011{i} Clean{i} {{ }}");
        std::fs::write(&path, &text).unwrap();
        let uri = Url::from_file_path(path).unwrap();
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "al".into(), 1, text),
            })
            .await;
        tabs.push(uri);
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    server.init_controls.before_publish.set(tx).unwrap();

    std::fs::write(
        &manifest,
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Fixed","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    server
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(
                Url::from_file_path(&manifest).unwrap(),
                FileChangeType::CHANGED,
            )],
        })
        .await;

    let mut recovery = server.reindex_task.lock().await.take().unwrap();
    let mut attempts = 0;
    loop {
        let resume = tokio::select! {
            result = &mut recovery => { result.unwrap(); break; },
            pause = rx.recv() => pause.unwrap(),
        };
        attempts += 1;
        assert!(attempts <= 3);
        if let Some(uri) = tabs.pop() {
            server
                .did_close(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier::new(uri),
                })
                .await;
        }
        resume.send(()).unwrap();
    }
    assert_eq!(attempts, 3);
    assert!(matches!(
        *server.workspace_init_state.borrow(),
        WorkspaceInitState::Ready
    ));
    assert!(server
        .workspace
        .file_index
        .find_by_object_name("Found")
        .is_some());
}

/// A started server over a project of `files` codeunits `C0.al`, `C1.al`, ...
async fn watched_project(
    files: usize,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    tower_lsp::LspService<crate::server::AlLsp>,
) {
    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Watch","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    for i in 0..files {
        std::fs::write(root.join(format!("C{i}.al")), watched_source(i, "First")).unwrap();
    }
    let (service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    tokio::spawn(async move { while futures::StreamExt::next(&mut socket).await.is_some() {} });
    let server = service.inner();
    *server.root_uri.write().await = Some(Url::from_directory_path(&root).unwrap());
    initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(&root).unwrap()),
        Some(server.workspace_init_state.clone()),
        None,
        &server.init_controls,
    )
    .await
    .unwrap();
    (directory, root, service)
}

fn watched_source(i: usize, procedure: &str) -> String {
    format!(
        "codeunit {} C{i}\n{{\n    procedure {procedure}()\n    begin\n    end;\n}}\n",
        50100 + i
    )
}

fn watched_event(
    path: &std::path::Path,
    typ: tower_lsp::lsp_types::FileChangeType,
) -> tower_lsp::lsp_types::DidChangeWatchedFilesParams {
    tower_lsp::lsp_types::DidChangeWatchedFilesParams {
        changes: vec![tower_lsp::lsp_types::FileEvent::new(
            Url::from_file_path(path).unwrap(),
            typ,
        )],
    }
}

fn indexed_text(server: &crate::server::AlLsp, path: &std::path::Path) -> Option<String> {
    server
        .workspace
        .file_index
        .get_cached_parse(path)
        .map(|(text, _)| text)
}

/// Wait until `count` watched batches stopped at the pause.
async fn arrived(pause: &crate::server::cancel::test_pause::PauseGuard, count: usize) {
    for _ in 0..500 {
        if pause.arrived() >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{} of {count} batches arrived", pause.arrived());
}

/// A batch reads the disk without the generation lock: a request can take
/// the read side while the batch reads, and the batch publishes after.
/// Files whose text is already indexed change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_batch_reads_without_holding_requests() {
    use crate::server::cancel::test_pause::pause_workspace;
    use tower_lsp::lsp_types::{DidChangeWatchedFilesParams, FileChangeType, FileEvent};
    use tower_lsp::LanguageServer;

    let (_directory, root, service) = watched_project(20).await;
    let server = service.inner();
    let all = |root: &std::path::Path| DidChangeWatchedFilesParams {
        changes: (0..20)
            .map(|i| {
                FileEvent::new(
                    Url::from_file_path(root.join(format!("C{i}.al"))).unwrap(),
                    FileChangeType::CHANGED,
                )
            })
            .collect(),
    };

    let revision = server.workspace.generation_revision();
    server.did_change_watched_files(all(&root)).await;
    assert_eq!(
        server.workspace.generation_revision(),
        revision,
        "an unchanged batch published"
    );

    for i in 0..20 {
        std::fs::write(root.join(format!("C{i}.al")), watched_source(i, "Second")).unwrap();
    }
    let pause = pause_workspace(&server.workspace);
    let watch = server.did_change_watched_files(all(&root));
    let check = async {
        arrived(&pause, 1).await;
        assert!(
            server.workspace.generation_lock.try_read().is_ok(),
            "the batch held the generation lock while it read"
        );
        assert!(indexed_text(server, &root.join("C3.al"))
            .unwrap()
            .contains("First"));
        drop(pause);
    };
    tokio::join!(watch, check);
    for i in 0..20 {
        assert!(indexed_text(server, &root.join(format!("C{i}.al")))
            .unwrap()
            .contains("Second"));
    }
    assert_eq!(
        server
            .workspace
            .file_index
            .lookup_procedures("Second")
            .map_or(0, |found| found.len()),
        20
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_watched_batch_cannot_publish_and_a_retry_updates_diagnostics() {
    use crate::server::cancel::test_pause::pause_workspace;
    use tower_lsp::lsp_types::{FileChangeType, WorkspaceDiagnosticParams};
    use tower_lsp::LanguageServer;
    let (_directory, root, service) = watched_project(1).await;
    let server = service.inner();
    let path = root.join("C0.al");
    std::fs::write(
        &path,
        watched_source(0, "Broken").replace("Broken()", "Broken("),
    )
    .unwrap();
    let mut events = watched_event(&path, FileChangeType::DELETED);
    events
        .changes
        .extend(watched_event(&path, FileChangeType::CREATED).changes);
    let pause = pause_workspace(&server.workspace);
    tokio::select! {
        () = server.did_change_watched_files(events.clone()) => panic!("batch did not pause"),
        () = arrived(&pause, 1) => {}
    }
    assert!(server.watched.lock().unwrap().1.is_empty());
    drop(pause);
    assert!(indexed_text(server, &path).unwrap().contains("First"));
    let reports = || async {
        let result = server
            .workspace_diagnostic(WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: vec![],
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();
        let response = serde_json::to_value(result).unwrap();
        response["items"].as_array().unwrap().iter().any(|report| {
            report["uri"] == Url::from_file_path(&path).unwrap().as_str()
                && !report["items"].as_array().unwrap().is_empty()
        })
    };
    server.did_change_watched_files(events.clone()).await;
    assert!(reports().await);
    std::fs::write(&path, watched_source(0, "Fixed")).unwrap();
    server.did_change_watched_files(events).await;
    assert!(!reports().await);
}

/// One batch with several events for the same path reads each path once and
/// applies the last event for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_batch_reads_each_path_once_and_keeps_its_last_event() {
    use crate::server::cancel::test_pause::pause_workspace;
    use tower_lsp::lsp_types::{DidChangeWatchedFilesParams, FileChangeType, FileEvent};
    use tower_lsp::LanguageServer;

    let (_directory, root, service) = watched_project(3).await;
    let server = service.inner();
    let saved = root.join("C0.al");
    let removed = root.join("C1.al");
    let back = root.join("C2.al");
    std::fs::write(&saved, watched_source(0, "SaveOne")).unwrap();
    std::fs::write(&saved, watched_source(0, "SaveTwo")).unwrap();
    std::fs::remove_file(&removed).unwrap();
    std::fs::write(&back, watched_source(2, "Back")).unwrap();
    let event =
        |path: &std::path::Path, typ| FileEvent::new(Url::from_file_path(path).unwrap(), typ);
    let params = DidChangeWatchedFilesParams {
        changes: vec![
            event(&saved, FileChangeType::CHANGED),
            event(&removed, FileChangeType::CREATED),
            event(&back, FileChangeType::DELETED),
            event(&saved, FileChangeType::CHANGED),
            event(&removed, FileChangeType::DELETED),
            event(&back, FileChangeType::CHANGED),
        ],
    };

    let pause = pause_workspace(&server.workspace);
    let steps = async {
        arrived(&pause, 1).await;
        let staged = pause.noted();
        drop(pause);
        staged
    };
    let (staged, ()) = tokio::join!(steps, server.did_change_watched_files(params));

    assert_eq!(staged, 3, "six events for three paths");
    assert!(indexed_text(server, &saved).unwrap().contains("SaveTwo"));
    assert_eq!(indexed_text(server, &removed), None);
    assert!(indexed_text(server, &back).unwrap().contains("Back"));
    assert!(server.watched.lock().unwrap().1.is_empty());
}

/// Two saves of one file, a delete and recreate, and an open during the
/// batch: the newest disk text or the buffer is what the index holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_batch_publishes_only_current_reads() {
    use crate::server::cancel::test_pause::pause_workspace;
    use tower_lsp::lsp_types::{
        DidOpenTextDocumentParams, FileChangeType, HoverParams, TextDocumentIdentifier,
        TextDocumentItem, TextDocumentPositionParams,
    };
    use tower_lsp::LanguageServer;

    let (_directory, root, service) = watched_project(3).await;
    let server = service.inner();
    let saved = root.join("C0.al");
    let recreated = root.join("C1.al");
    let opened = root.join("C2.al");
    let gates: Vec<tokio::sync::Notify> = (0..5).map(|_| tokio::sync::Notify::new()).collect();
    let batch = |gate: usize, path: std::path::PathBuf, typ: FileChangeType| {
        let gates = &gates;
        async move {
            gates[gate].notified().await;
            server
                .did_change_watched_files(watched_event(&path, typ))
                .await
        }
    };
    let buffer = watched_source(2, "InBuffer");
    let pause = pause_workspace(&server.workspace);
    let steps = async {
        // Two saves: the first batch reads the first save, the second the
        // newer one.
        std::fs::write(&saved, watched_source(0, "SaveOne")).unwrap();
        gates[0].notify_one();
        arrived(&pause, 1).await;
        std::fs::write(&saved, watched_source(0, "SaveTwo")).unwrap();
        gates[1].notify_one();
        // A delete, then the file is back with new text.
        std::fs::remove_file(&recreated).unwrap();
        gates[2].notify_one();
        arrived(&pause, 3).await;
        std::fs::write(&recreated, watched_source(1, "Recreated")).unwrap();
        gates[3].notify_one();
        // A file saved on disk and opened with other text while the batch
        // reads.
        std::fs::write(&opened, watched_source(2, "OnDisk")).unwrap();
        gates[4].notify_one();
        arrived(&pause, 5).await;
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(
                    Url::from_file_path(&opened).unwrap(),
                    "al".to_string(),
                    1,
                    buffer.clone(),
                ),
            })
            .await;
        drop(pause);
    };
    tokio::join!(
        steps,
        batch(0, saved.clone(), FileChangeType::CHANGED),
        batch(1, saved.clone(), FileChangeType::CHANGED),
        batch(2, recreated.clone(), FileChangeType::DELETED),
        batch(3, recreated.clone(), FileChangeType::CREATED),
        batch(4, opened.clone(), FileChangeType::CHANGED),
    );

    assert!(indexed_text(server, &saved).unwrap().contains("SaveTwo"));
    assert!(indexed_text(server, &recreated)
        .unwrap()
        .contains("Recreated"));
    assert_eq!(indexed_text(server, &opened).unwrap(), buffer);
    assert!(server.watched.lock().unwrap().1.is_empty());
    // A hover after the batches reads the buffer.
    let hover = server
        .hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams::new(
                TextDocumentIdentifier::new(Url::from_file_path(&opened).unwrap()),
                tower_lsp::lsp_types::Position::new(2, 16),
            ),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap();
    assert!(
        format!("{hover:?}").contains("InBuffer"),
        "hover: {hover:?}"
    );
}

/// Hold only the package stage. Whether the editor gets diagnostics must
/// not depend on the speed of the disk or of the test machine.
#[tokio::test]
async fn closed_file_reports_arrive_while_packages_are_still_loading() {
    use al_analysis::queries::pass_rows::pass_work;
    use futures::StreamExt;
    use tower_service::Service;

    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    std::fs::write(
        root.join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Cold","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    std::fs::create_dir(root.join(".alpackages")).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/fixtures/representative.app"),
        root.join(".alpackages/Representative.app"),
    )
    .unwrap();
    let active = root.join("Active.al");
    let closed = root.join("Closed.al");
    std::fs::write(
        &active,
        "codeunit 50100 Active { procedure F() begin exit(; end; }",
    )
    .unwrap();
    std::fs::write(
        &closed,
        "table 50101 Closed { fields { field(1; Number; Integer) { } } }",
    )
    .unwrap();

    let (mut service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .unwrap();
    let request = tower_lsp::jsonrpc::Request::build("initialize")
        .params(json!({ "capabilities": {} }))
        .id(1)
        .finish();
    assert!(service.call(request).await.unwrap().unwrap().is_ok());
    let server = service.inner();
    let workspace = &server.workspace;
    {
        let mut config = workspace.config.write().await;
        config.diagnostics_scope = al_project::config::DiagnosticsScope::Project;
        config.enable_code_analysis = false;
    }
    workspace
        .documents
        .open_with_client_version(
            Url::from_file_path(active).unwrap(),
            "codeunit 50100 Active { }".to_string(),
            0,
        )
        .unwrap();
    let startup = server.startup_pass(Arc::new(tokio::sync::watch::channel(None).0));
    let before = pass_work(workspace);
    let controls = &server.init_controls;
    // Tokio's mutex queues in FIFO order. Queue the source scan, then our
    // guard. The symbol worker can acquire the lock only after we release it.
    let first = controls.index_build.lock().await;
    let staging = stage_workspace_indexes(
        workspace,
        Some(&root),
        controls,
        &server.client,
        &None,
        Some((&startup, 0)),
    );
    tokio::pin!(staging);
    assert!(futures::poll!(&mut staging).is_pending());
    let hold = controls.index_build.lock();
    tokio::pin!(hold);
    assert!(futures::poll!(&mut hold).is_pending());
    drop(first);
    let packages = tokio::select! {
        guard = &mut hold => guard,
        _ = &mut staging => panic!("symbol load bypassed the guard"),
    };
    let report = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                _ = &mut staging => panic!("symbol load bypassed the guard"),
                Some(message) = socket.next() => {
                    if message.method() == "textDocument/publishDiagnostics" {
                        return message;
                    }
                }
            }
        }
    })
    .await
    .expect("the first closed-file report waited for dependencies");
    let params = report.params().unwrap();
    assert_eq!(
        params["uri"],
        Url::from_file_path(&closed).unwrap().as_str()
    );
    assert!(params["version"].is_null());
    assert_eq!(params["diagnostics"][0]["code"], "AL-NL002");
    assert!(
        workspace.file_index.files.is_empty(),
        "a partial index leaked"
    );
    assert!(server.semantic_diagnostic_cache.lock().await.is_empty());
    let early = pass_work(workspace) - before;
    assert_eq!(early.bound, 0);
    assert_eq!(early.effects, 0);

    drop(packages);
    let (project, indexes) = staging.await.unwrap().unwrap();
    assert_eq!(indexes.loaded_packages.len(), 1);
    assert!(
        publish_complete_generation(workspace, controls, 0, indexes, project)
            .await
            .is_some()
    );
    let files = al_analysis::queries::diagnostics::project_snapshot(workspace).unwrap();
    let config = workspace.config.read().await.clone();
    let before = pass_work(workspace);
    al_analysis::queries::diagnostics::file_diagnostics_of(workspace, files, &config).unwrap();
    // Only the active file's overlay can require a second walk.
    assert_eq!((pass_work(workspace) - before).syntax, 1);
}

/// One unreadable `.app` is skipped and the rest loads.
#[tokio::test]
async fn unreadable_package_is_skipped_and_initialization_succeeds() {
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(
        root.path().join("app.json"),
        r#"{
            "id":"00000000-0000-0000-0000-000000000001",
            "name":"Replacement",
            "publisher":"Test",
            "version":"1.0.0.0"
        }"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("Replacement.al"),
        r#"codeunit 50101 Replacement { }"#,
    )
    .unwrap();
    std::fs::create_dir(root.path().join(".alpackages")).unwrap();
    std::fs::write(root.path().join(".alpackages/x.app"), b"").unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/fixtures/representative.app"),
        root.path().join(".alpackages/Representative.app"),
    )
    .unwrap();

    let service = test_server();
    let server = service.inner();
    let state = server.workspace_init_state.clone();
    let result = initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(root.path()).expect("workspace URI")),
        Some(state.clone()),
        None,
        &server.init_controls,
    )
    .await;

    assert!(
        result.is_ok(),
        "a zero byte package must not fail: {result:?}"
    );
    assert!(matches!(*state.borrow(), WorkspaceInitState::Ready));
    assert!(
        server
            .workspace
            .file_index
            .find_by_object_name("Replacement")
            .is_some(),
        "the project sources are indexed"
    );
    assert!(
        !server.workspace.symbols.is_empty(),
        "the readable package is indexed"
    );
}

/// An unanswered settings prompt does not hold back initialization.
#[tokio::test(flavor = "multi_thread")]
async fn unanswered_settings_prompt_does_not_hold_back_initialization() {
    let (service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    let methods = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&methods);
    // Record every request the server sends. No request is answered.
    let socket_task = tokio::spawn(async move {
        while let Some(request) = futures::StreamExt::next(&mut socket).await {
            seen.lock().unwrap().push(request.method().to_string());
        }
    });

    let server = service.inner();
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(
        root.path().join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Lens","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    // Another test may remove it first, so the result is ignored.
    let _ = std::fs::remove_file(unit_test_sentinel());
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        initialize_workspace(
            Arc::clone(&server.workspace),
            server.client.clone(),
            Some(Url::from_directory_path(root.path()).expect("workspace URI")),
            Some(server.workspace_init_state.clone()),
            None,
            &server.init_controls,
        ),
    )
    .await;
    assert!(
        matches!(result, Ok(Ok(()))),
        "initialization waited for the settings prompt: {result:?}"
    );

    let mut sent = false;
    for _ in 0..250 {
        if methods
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "window/showMessageRequest")
        {
            sent = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        sent,
        "the settings prompt was not sent: {:?}",
        methods.lock().unwrap()
    );

    socket_task.abort();
    drop(service);
}

/// An unanswered symbol download prompt does not hold back the project
/// diagnostics or the startup compiler pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_download_prompt_does_not_hold_back_project_diagnostics() {
    use tower_service::Service;
    let (mut service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .unwrap();
    let request = tower_lsp::jsonrpc::Request::build("initialize")
        .params(json!({ "capabilities": {} }))
        .id(1)
        .finish();
    let response = service.call(request).await.unwrap().unwrap();
    assert!(response.is_ok(), "{response:?}");
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(
        root.path().join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Prompted","publisher":"Test","version":"1.0.0.0",
            "dependencies":[{"id":"00000000-0000-0000-0000-0000000000aa","name":"Absent","publisher":"Test","version":"1.0.0.0"}]}"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("Broken.Codeunit.al"),
        "codeunit 50141 Broken\n{\n    procedure Run(\n    begin\n    end;\n}\n",
    )
    .unwrap();

    let server = service.inner();
    server.workspace.config.write().await.diagnostics_scope =
        al_project::config::DiagnosticsScope::Project;
    let (start_pass, pass_may_start) = tokio::sync::watch::channel(None);
    let mut state = server.diagnostic_publication_state();
    let (_restored, restored_rx) = tokio::sync::oneshot::channel();
    state.startup = Some((server.startup_pass(Arc::new(start_pass)), restored_rx));
    let workspace = Arc::clone(&server.workspace);
    let client = server.client.clone();
    let init_state = server.workspace_init_state.clone();
    let controls = server.init_controls.clone();
    let uri = Url::from_directory_path(root.path()).expect("workspace URI");
    let init = tokio::spawn(async move {
        initialize_workspace(
            workspace,
            client,
            Some(uri),
            Some(init_state),
            Some(state),
            &controls,
        )
        .await
        .unwrap();
    });
    *server.init_task.lock().await = Some(init);

    // Catch the actual missing-symbols prompt. An unrelated prompt about
    // settings also uses showMessageRequest and can arrive first.
    let prompt = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let mut published = false;
        let mut download = None;
        loop {
            let message = futures::StreamExt::next(&mut socket).await.unwrap();
            let Some(params) = message.params() else {
                continue;
            };
            match message.method() {
                "textDocument/publishDiagnostics"
                    if params["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.ends_with("Broken.Codeunit.al")) =>
                {
                    published = true;
                }
                "window/showMessageRequest"
                    if params["message"]
                        .as_str()
                        .is_some_and(|text| text.contains("missing symbol package")) =>
                {
                    download = message.id().cloned();
                }
                _ => {}
            }
            if let (true, Some(id)) = (published, &download) {
                break id.clone();
            }
        }
    })
    .await
    .expect("expected project diagnostics and a missing-symbols prompt");
    assert_eq!(
        *pass_may_start.borrow(),
        Some(true),
        "the startup compiler pass may not start while the prompt is open"
    );

    // Zed may dismiss the prompt after receiving the shutdown response.
    // The initialization task is aborted, but the request must still have
    // a live receiver when the editor replies.
    let shutdown = tower_lsp::jsonrpc::Request::build("shutdown")
        .id(2)
        .finish();
    let response = service.call(shutdown).await.unwrap().unwrap();
    assert!(response.is_ok(), "{response:?}");
    use futures::SinkExt;
    socket
        .send(tower_lsp::jsonrpc::Response::from_ok(
            prompt,
            serde_json::Value::Null,
        ))
        .await
        .unwrap();
}

/// Two servers in one process each send their own settings prompt.
#[tokio::test(flavor = "multi_thread")]
async fn two_servers_each_send_their_own_prompt() {
    let _ = std::fs::remove_file(unit_test_sentinel());
    let (service_a, mut socket_a) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    let (service_b, mut socket_b) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    let methods_a = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let methods_b = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    // Record every request each server sends. No request is answered.
    let seen_a = Arc::clone(&methods_a);
    let recorder_a = tokio::spawn(async move {
        while let Some(request) = futures::StreamExt::next(&mut socket_a).await {
            seen_a.lock().unwrap().push(request.method().to_string());
        }
    });
    let seen_b = Arc::clone(&methods_b);
    let recorder_b = tokio::spawn(async move {
        while let Some(request) = futures::StreamExt::next(&mut socket_b).await {
            seen_b.lock().unwrap().push(request.method().to_string());
        }
    });

    let root_a = tempfile::tempdir().expect("temporary workspace");
    let root_b = tempfile::tempdir().expect("temporary workspace");
    let manifest = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Lens","publisher":"Test","version":"1.0.0.0"}"#;
    std::fs::write(root_a.path().join("app.json"), manifest).unwrap();
    std::fs::write(root_b.path().join("app.json"), manifest).unwrap();

    let server_a = service_a.inner();
    let server_b = service_b.inner();
    for (server, root) in [(server_a, &root_a), (server_b, &root_b)] {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            initialize_workspace(
                Arc::clone(&server.workspace),
                server.client.clone(),
                Some(Url::from_directory_path(root.path()).expect("workspace URI")),
                Some(server.workspace_init_state.clone()),
                None,
                &server.init_controls,
            ),
        )
        .await;
        assert!(
            matches!(result, Ok(Ok(()))),
            "initialization waited for the settings prompt: {result:?}"
        );
    }

    for (name, methods) in [("first", &methods_a), ("second", &methods_b)] {
        let mut sent = false;
        for _ in 0..250 {
            if methods
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "window/showMessageRequest")
            {
                sent = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            sent,
            "the {name} server did not send its settings prompt: {:?}",
            methods.lock().unwrap()
        );
    }

    recorder_a.abort();
    recorder_b.abort();
    drop(service_a);
    drop(service_b);
}

#[tokio::test]
async fn opening_an_indexed_file_only_reuses_an_exact_match() {
    use tower_lsp::LanguageServer;

    let (_dir, root, service) = watched_project(2).await;
    let server = service.inner();
    let ws = &server.workspace;
    for (i, name) in [(0, "First"), (1, "Restored")] {
        let path = root.join(format!("C{i}.al"));
        let uri = Url::from_file_path(&path).unwrap();
        let text = watched_source(i, name);
        let indexed = ws.file_index.cached_parse_entry(&path).unwrap();
        let revision = ws.generation_revision();
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(uri.clone(), "al".into(), 7, text.clone()),
            })
            .await;

        let current = ws.file_index.cached_parse_entry(&path).unwrap();
        assert_eq!(Arc::ptr_eq(&indexed, &current), i == 0);
        assert_eq!(current.0, text);
        assert!(ws.generation_revision() > revision);
        let (buffer, version) = ws.documents.get_text_and_client_version(&uri).unwrap();
        assert_eq!(version, 7);
        assert_eq!(*buffer, text);
        let tree = ws
            .documents
            .get_cached_tree(&uri)
            .expect("warm editor tree");
        assert_eq!(tree.root_node().to_sexp(), current.1.root_node().to_sexp());
    }
}

#[tokio::test]
async fn reindex_drops_pre_download_errors_before_the_native_fallback() {
    use futures::StreamExt;
    use tokio::time::{timeout, Duration};
    use tower_service::Service;

    let (mut service, mut socket) = tower_lsp::LspService::new(crate::server::AlLsp::new);
    futures::future::poll_fn(|cx| service.poll_ready(cx))
        .await
        .unwrap();
    let request = tower_lsp::jsonrpc::Request::build("initialize")
        .params(json!({ "capabilities": {} }))
        .id(1)
        .finish();
    assert!(service.call(request).await.unwrap().unwrap().is_ok());
    let server = Arc::new(AlServer::new(service.inner().client.clone()));
    {
        let mut config = server.workspace.config.write().await;
        config.diagnostics_scope = al_project::config::DiagnosticsScope::Project;
        config.enable_code_analysis = true;
        config.background_code_analysis = true;
    }
    let mut state = server.diagnostic_publication_state();
    state.reindex = Arc::downgrade(&server);
    let uri = Url::parse("file:///Caller.al").unwrap();
    let text = "codeunit 50100 Caller { }";
    server
        .workspace
        .documents
        .open_with_client_version(uri.clone(), text.to_owned(), 1)
        .unwrap();
    al_workspace::on_document_change(&server.workspace, &uri, text);
    state.semantic_cache.lock().await.insert(
        uri.clone(),
        diagnostics::CachedSemanticDiagnostics {
            diagnostics: vec![Diagnostic {
                code: Some(NumberOrString::String("AL0132".into())),
                message: "Missing field".into(),
                ..Default::default()
            }],
            compiled_buffer: None,
            deferred: None,
        },
    );

    // Fill the client channel and stop reading. The first pass has merged
    // AL0132 but cannot record this URI until the notification goes out.
    let running = server.project_semantic_running.lock().await;
    // A cold dependency index would schedule a second, unrelated publish.
    server
        .workspace
        .get_or_build_dependency_source_index()
        .unwrap();
    server.client.log_message(MessageType::LOG, "hold").await;
    let first = tokio::spawn({
        let server = Arc::clone(&server);
        async move { diagnostics::publish_workspace_diagnostics(&server).await }
    });
    let limit = Duration::from_secs(10);
    timeout(limit, async {
        while server.workspace.diagnostic_publication.try_lock().is_ok() {
            assert!(!first.is_finished(), "first send did not block");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(state.published_uris.lock().await.is_empty());
    let refresh = publish_after_symbol_refresh(&server.workspace, &server.client, &state);
    tokio::pin!(refresh);
    assert!(futures::poll!(&mut refresh).is_pending());
    assert!(state.semantic_cache.lock().await.contains_key(&uri));

    assert_eq!(socket.next().await.unwrap().method(), "window/logMessage");
    let report = timeout(limit, socket.next()).await.unwrap().unwrap();
    assert_eq!(report.params().unwrap()["diagnostics"][0]["code"], "AL0132");
    timeout(limit, first).await.unwrap().unwrap();
    timeout(limit, refresh).await.unwrap();
    assert!(server.project_semantic_task.lock().await.is_some());
    assert!(state.published_uris.lock().await.contains(&uri));
    assert!(state.semantic_cache.lock().await.is_empty());

    // Keep the retry behind the compiler permit. Even if it never succeeds,
    // the scheduled native preview alone must withdraw the obsolete error.
    let clear = timeout(limit, socket.next()).await.unwrap().unwrap();
    assert_eq!(clear.method(), "textDocument/publishDiagnostics");
    assert_eq!(clear.params().unwrap()["uri"], uri.as_str());
    assert_eq!(clear.params().unwrap()["diagnostics"], json!([]));
    drop(running);
}

#[tokio::test]
async fn sibling_apps_share_one_source_index_but_keep_the_selected_project() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for (i, folder) in [
        "B",
        "A",
        ".hidden",
        "node_modules",
        "other/nested",
        "broken",
        "loose",
    ]
    .iter()
    .enumerate()
    {
        let app = root.join(folder);
        std::fs::create_dir_all(&app).unwrap();
        let manifest = json!({
            "id": format!("00000000-0000-0000-0000-{i:012}"),
            "name": folder, "publisher": "Test", "version": "1.0.0.0"
        });
        match *folder {
            "loose" => (),
            "broken" => std::fs::write(app.join("app.json"), "{").unwrap(),
            _ => std::fs::write(app.join("app.json"), manifest.to_string()).unwrap(),
        }
        std::fs::write(
            app.join("File.al"),
            format!("codeunit {} App{i} {{ }}", 50100 + i),
        )
        .unwrap();
    }
    std::fs::write(root.join("Loose.al"), "codeunit 50200 Loose { }").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("A"), root.join("Alias")).unwrap();

    let selected = al_project::project::find_project(root).unwrap().root;
    let service = test_server();
    let server = service.inner();
    let scan = || async {
        initialize_workspace(
            Arc::clone(&server.workspace),
            server.client.clone(),
            Some(Url::from_directory_path(root).unwrap()),
            None,
            None,
            &server.init_controls,
        )
        .await
        .unwrap();
        assert_eq!(
            server.workspace.project.read().await.as_ref().unwrap().root,
            selected
        );
        let mut names: Vec<_> = handle_workspace_symbol(&server.workspace, "")
            .unwrap()
            .into_iter()
            .map(|symbol| symbol.name)
            .collect();
        names.sort();
        names
    };
    assert_eq!(scan().await, ["App0", "App1"]);
    server
        .workspace
        .documents
        .open(
            Url::from_file_path(root.join("B/File.al")).unwrap(),
            "codeunit 50100 Unsaved { }".to_string(),
        )
        .unwrap();
    assert_eq!(scan().await, ["App1", "Unsaved"]);
}

#[derive(Clone, Copy)]
enum DiskEvent {
    Watch,
    Close,
    WatchAgain,
}

/// Stop just before each commit, so a real watcher or close publishes after
/// the scan read the file. No filesystem timing or large filler app needed.
async fn race_reindex(event: DiskEvent, delete: bool) {
    use tower_lsp::LanguageServer;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let alpha = root.join("Alpha");
    let beta = root.join("Beta");
    std::fs::create_dir(&alpha).unwrap();
    std::fs::create_dir(&beta).unwrap();
    let manifest = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Alpha","publisher":"Test","version":"1.0.0.0"}"#;
    std::fs::write(alpha.join("app.json"), manifest).unwrap();
    let path = alpha.join("Route.al");
    let other = beta.join("Other.al");
    let original = "codeunit 50100 Original { }";
    let saved = "codeunit 50100 Saved { }";
    let dirty = "codeunit 50101 Dirty { }";
    std::fs::write(&path, original).unwrap();
    std::fs::write(&other, "codeunit 50101 Disk { }").unwrap();

    let service = test_server();
    let server = service.inner();
    let workspace = &server.workspace;
    let controls = &server.init_controls;
    let root_uri = Url::from_directory_path(&alpha).unwrap();
    *server.root_uri.write().await = Some(root_uri.clone());
    controls
        .source_folders
        .set(vec![alpha, beta].into())
        .unwrap();
    let scan = || {
        initialize_workspace(
            Arc::clone(workspace),
            server.client.clone(),
            Some(root_uri.clone()),
            Some(server.workspace_init_state.clone()),
            None,
            controls,
        )
    };
    scan().await.unwrap();
    let index = &workspace.file_index;
    assert!(index.holds_text(&path, original));
    let uri = Url::from_file_path(&path).unwrap();
    if matches!(event, DiskEvent::Close) {
        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem::new(
                    uri.clone(),
                    "al".into(),
                    1,
                    "codeunit 50100 Buffer { }".into(),
                ),
            })
            .await;
    }

    let watched = |typ| {
        server.did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(uri.clone(), typ)],
        })
    };
    let expected = (!delete).then_some(saved);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    controls.before_publish.set(tx).unwrap();
    let reindex = scan();
    tokio::pin!(reindex);
    let mut attempts = 0;
    let result = loop {
        let resume = tokio::select! {
            result = &mut reindex => break result,
            pause = rx.recv() => pause.unwrap(),
        };
        attempts += 1;
        assert!(attempts <= 2, "a busy disk must not keep the scan running");
        if attempts == 1 {
            let kind = if delete {
                std::fs::remove_file(&path).unwrap();
                FileChangeType::DELETED
            } else {
                std::fs::write(&path, saved).unwrap();
                FileChangeType::CHANGED
            };
            if matches!(event, DiskEvent::Close) {
                server
                    .did_close(DidCloseTextDocumentParams {
                        text_document: TextDocumentIdentifier::new(uri.clone()),
                    })
                    .await;
            } else {
                watched(kind).await;
            }
            assert_eq!(index.get_content(&path).as_deref(), expected);
        } else {
            assert_eq!(
                index.get_content(&path).as_deref(),
                expected,
                "stale scan became visible"
            );
            if matches!(event, DiskEvent::WatchAgain) {
                std::fs::remove_file(&path).unwrap();
                watched(FileChangeType::DELETED).await;
                assert!(index.get_content(&path).is_none());
            } else {
                // An editor update on the retry must win without a third scan.
                server
                    .did_open(DidOpenTextDocumentParams {
                        text_document: TextDocumentItem::new(
                            Url::from_file_path(&other).unwrap(),
                            "al".into(),
                            1,
                            dirty.into(),
                        ),
                    })
                    .await;
            }
        }
        resume.send(()).unwrap();
    };
    assert_eq!(attempts, 2);
    if matches!(event, DiskEvent::WatchAgain) {
        assert!(result.unwrap_err().to_string().contains("al.reindex"));
        assert!(index.get_content(&path).is_none());
    } else {
        result.unwrap();
        assert_eq!(index.get_content(&path).as_deref(), expected);
        assert!(index.holds_text(&other, dirty));
    }
}

#[tokio::test]
async fn reindex_disk_race_keeps_watched_edit_and_latest_overlay() {
    race_reindex(DiskEvent::Watch, false).await;
}

#[tokio::test]
async fn reindex_disk_race_keeps_deletion_when_retry_also_conflicts() {
    race_reindex(DiskEvent::WatchAgain, false).await;
}

#[tokio::test]
async fn reindex_disk_race_keeps_save_followed_by_close() {
    race_reindex(DiskEvent::Close, false).await;
}

#[tokio::test]
async fn reindex_disk_race_keeps_watched_deletion() {
    race_reindex(DiskEvent::Watch, true).await;
}

#[tokio::test]
async fn reindex_disk_race_keeps_deletion_on_close() {
    race_reindex(DiskEvent::Close, true).await;
}

#[tokio::test]
async fn successful_reindex_reapplies_unsaved_open_documents_at_commit() {
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(
        root.path().join("app.json"),
        r#"{
            "id":"00000000-0000-0000-0000-000000000001",
            "name":"OpenBuffer",
            "publisher":"Test",
            "version":"1.0.0.0"
        }"#,
    )
    .unwrap();
    let path = root.path().join("OpenBuffer.al");
    std::fs::write(&path, r#"codeunit 50100 "Saved Name" { }"#).unwrap();

    let service = test_server();
    let server = service.inner();
    let uri = Url::from_file_path(&path).unwrap();
    let unsaved = r#"codeunit 50100 "Unsaved Name" { }"#;
    server
        .workspace
        .documents
        .open(uri.clone(), unsaved.to_string())
        .unwrap();

    initialize_workspace(
        Arc::clone(&server.workspace),
        server.client.clone(),
        Some(Url::from_directory_path(root.path()).expect("workspace URI")),
        None,
        None,
        &server.init_controls,
    )
    .await
    .expect("valid generation");

    assert_eq!(
        server.workspace.file_index.get_content(&path).as_deref(),
        Some(unsaved)
    );
    assert_eq!(
        server
            .workspace
            .file_index
            .object_info
            .get(&path)
            .map(|info| info.name.clone())
            .as_deref(),
        Some("Unsaved Name")
    );
}

#[tokio::test]
async fn handle_workspace_symbol_empty_workspace_returns_none() {
    let service = test_server();
    let server = service.inner();
    // No files indexed → no symbols → None (not an empty Vec).
    assert!(handle_workspace_symbol(&server.workspace, "anything").is_none());
}

#[tokio::test]
async fn handle_workspace_symbol_returns_top_level_objects() {
    let service = test_server();
    let server = service.inner();
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/CustomerCard.al"),
        r#"page 50100 "Customer Card" { }"#.to_string(),
    );
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/VendorCard.al"),
        r#"page 50101 "Vendor Card" { }"#.to_string(),
    );

    let results = handle_workspace_symbol(&server.workspace, "Customer")
        .expect("a matching object must yield Some results");
    assert_eq!(results.len(), 1, "only the Customer object matches");
    let sym = &results[0];
    assert_eq!(sym.name, "Customer Card");
    assert_eq!(sym.kind, SymbolKind::OBJECT);
    assert_eq!(sym.container_name.as_deref(), Some("page"));
    assert!(sym.location.uri.as_str().ends_with("CustomerCard.al"));
}

#[tokio::test]
async fn handle_workspace_symbol_includes_child_procedures() {
    let service = test_server();
    let server = service.inner();
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/MathUtil.al"),
        "codeunit 50100 \"Math Util\"\n{\n    procedure AddNumbers(a: Integer): Integer\n    begin\n    end;\n}\n".to_string(),
    );

    // Querying the procedure name must surface the child symbol, not just
    // the top-level object.
    let results = handle_workspace_symbol(&server.workspace, "AddNumbers")
        .expect("procedure query must return Some");
    assert!(
        results.iter().any(|s| s.name == "AddNumbers"),
        "child procedure AddNumbers must appear in the results: {:?}",
        results.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn handle_workspace_symbol_no_match_returns_none() {
    let service = test_server();
    let server = service.inner();
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/CustomerCard.al"),
        r#"page 50100 "Customer Card" { }"#.to_string(),
    );
    assert!(handle_workspace_symbol(&server.workspace, "ZZZ_no_such_symbol").is_none());
}

#[tokio::test]
async fn handle_workspace_symbol_child_has_method_kind_and_container() {
    // The child-results branch must (a) map the transport-agnostic symbol
    // kind to the LSP kind (a procedure → FUNCTION, NOT the OBJECT kind used
    // for top-level objects) and (b) carry the parent object name as a
    // non-empty container_name → Some(...).
    let service = test_server();
    let server = service.inner();
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/MathUtil.al"),
        "codeunit 50100 \"Math Util\"\n{\n    procedure AddNumbers(a: Integer): Integer\n    begin\n    end;\n}\n".to_string(),
    );

    let results = handle_workspace_symbol(&server.workspace, "AddNumbers")
        .expect("procedure query must return Some");
    let child = results
        .iter()
        .find(|s| s.name == "AddNumbers")
        .expect("AddNumbers child must be present");
    assert_eq!(child.kind, SymbolKind::FUNCTION);
    assert_ne!(child.kind, SymbolKind::OBJECT);
    assert_eq!(child.container_name.as_deref(), Some("Math Util"));
}

#[tokio::test]
async fn handle_workspace_symbol_empty_query_returns_objects_and_children() {
    // An empty query matches everything: the result set must contain BOTH
    // the top-level object (OBJECT kind) and its child procedure (METHOD).
    let service = test_server();
    let server = service.inner();
    server.workspace.file_index.add_file(
        std::path::PathBuf::from("/proj/MathUtil.al"),
        "codeunit 50100 \"Math Util\"\n{\n    procedure AddNumbers(a: Integer): Integer\n    begin\n    end;\n}\n".to_string(),
    );

    let results = handle_workspace_symbol(&server.workspace, "")
        .expect("empty query must return all symbols");
    assert!(
        results
            .iter()
            .any(|s| s.name == "Math Util" && s.kind == SymbolKind::OBJECT),
        "top-level object must be present for empty query"
    );
    assert!(
        results
            .iter()
            .any(|s| s.name == "AddNumbers" && s.kind == SymbolKind::FUNCTION),
        "child procedure must be present for empty query"
    );
}

#[test]
fn block_comment_terminated_exactly_at_eof_after_star() {
    // Hits the block-comment loop arm where `*` is seen but the stream ends
    // before the closing `/` (peek() == None). The earlier object stays
    // parseable; the dangling `/*...*` is stripped without panic.
    let input = "{ \"a\": 1 } /* trailing star then eof *";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
}

#[test]
fn block_comment_with_crlf_preserves_line_count_and_following_keys() {
    // A block comment spanning CRLF lines: the loop's `Some('\n')` arm pushes
    // a newline to preserve line numbers. The keys around it survive.
    let input = "{\r\n  \"a\": 1,\r\n  /* multi\r\n     line\r\n     comment */\r\n  \"b\": 2\r\n}";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
    assert_eq!(parsed["b"], 2);
}

#[test]
fn line_comment_at_eof_without_newline_is_stripped() {
    // A `//` line comment that runs to EOF with no terminating newline must
    // be fully consumed, leaving the preceding object parseable.
    let input = "{ \"a\": 1 } // trailing line comment, no newline";
    let parsed = strip_jsonc_comments_and_parse(input).unwrap();
    assert_eq!(parsed["a"], 1);
}

#[test]
fn deep_merge_inserts_override_key_absent_in_base() {
    // A nested object key present in the override but absent in the base is
    // inserted wholesale.
    let base = json!({"lsp": {"existing": 1}});
    let overrides = json!({"lsp": {"al-lsp": {"settings": {"x": 5}}}});
    let merged = fill_missing(&base, &overrides, &mut Vec::new(), &mut Vec::new());
    assert_eq!(merged["lsp"]["al-lsp"]["settings"]["x"], 5);
    assert_eq!(merged["lsp"]["existing"], 1);
}

#[test]
fn deep_merge_into_empty_base_yields_overrides() {
    let merged = fill_missing(
        &json!({}),
        &recommended_al_settings(),
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert!(merged["lsp"]["al-lsp"]["settings"].is_object());
    assert_eq!(merged["languages"]["AL"]["language_servers"][0], "al-lsp");
}

/// `refresh_current_symbol_generation` used to retry whenever
/// `generation_revision` moved, which every keystroke bumps, so on a
/// project where staging outlasts the typing gaps it never published.
/// Document edits must not restart it.
#[tokio::test]
async fn symbol_staging_converges_while_documents_are_edited() {
    let workspace = Workspace::new();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".alpackages")).unwrap();
    *workspace.project.write().await = Some(al_project::project::AlProject {
        root: root.path().to_path_buf(),
        app_json: al_project::project::AppManifest {
            id: "test".to_string(),
            name: "Test".to_string(),
            publisher: "Test".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: Vec::new(),
            application: None,
            platform: None,
            runtime: None,
        },
        packages_dir: root.path().join(".alpackages"),
        packages: Vec::new(),
        server_configs: Vec::new(),
        launch_config_error: None,
    });

    let uri = url::Url::parse("file:///proj/Foo.Codeunit.al").unwrap();
    workspace
        .documents
        .open(uri.clone(), "codeunit 50100 Foo\n{\n}\n".to_string())
        .unwrap();

    let packages_before = workspace.package_revision();
    // Simulate the keystrokes that arrive while staging runs.
    for _ in 0..50 {
        let text = workspace.documents.get_text(&uri).unwrap();
        al_workspace::on_document_change(&workspace, &uri, &text);
    }
    assert_eq!(
        workspace.package_revision(),
        packages_before,
        "document edits must not move the package generation"
    );

    let (loaded, _symbols, _failures) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        refresh_current_symbol_generation(&workspace, &InitControls::default()),
    )
    .await
    .expect("staging must converge, not retry forever")
    .expect("staging succeeds for an empty package set");
    assert_eq!(loaded, 0);
    assert!(workspace.package_revision() > packages_before);
}

/// `al.reindex` aborts the previous reindex task. Publication used to await
/// the project lock between swapping the file and symbol indexes and
/// swapping the project, so a cancel landing there left the indexes ahead
/// of the project with the revision never bumped. Publication must be
/// all-or-nothing under cancellation.
#[tokio::test]
async fn an_aborted_publication_never_leaves_a_half_swapped_generation() {
    let workspace = std::sync::Arc::new(Workspace::new());
    let root = tempfile::tempdir().unwrap();
    let project = al_project::project::AlProject {
        root: root.path().to_path_buf(),
        app_json: al_project::project::AppManifest {
            id: "test".to_string(),
            name: "Test".to_string(),
            publisher: "Test".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: Vec::new(),
            application: None,
            platform: None,
            runtime: None,
        },
        packages_dir: root.path().join(".alpackages"),
        packages: Vec::new(),
        server_configs: Vec::new(),
        launch_config_error: None,
    };

    // A reader holding the project lock is what the publication used to
    // await on, which is where the abort landed.
    let reader = workspace.project.read().await;

    let staged_files = al_source::file_index::FileIndex::new();
    staged_files.add_file(
        root.path().join("Staged.Codeunit.al"),
        "codeunit 50100 Staged\n{\n}\n".to_string(),
    );
    let staged_symbols = al_symbols::SymbolIndex::new();
    let publisher = tokio::spawn({
        let workspace = std::sync::Arc::clone(&workspace);
        async move {
            let _ = publish_complete_generation(
                &workspace,
                &InitControls::default(),
                0,
                StagedIndexes {
                    package_files: None,
                    staged_files,
                    staged_symbols,
                    loaded_packages: Vec::new(),
                    failures: Vec::new(),
                },
                Some(project),
            )
            .await;
        }
    });

    tokio::task::yield_now().await;
    publisher.abort();
    let _ = publisher.await;
    drop(reader);

    assert_eq!(
        workspace.generation_revision(),
        0,
        "an aborted publication must not be observable"
    );
    assert!(
        workspace.project.read().await.is_none(),
        "the project must not be replaced without the indexes"
    );
    assert_eq!(
        workspace.file_index.files.len(),
        0,
        "the file index must not be replaced without the project"
    );
}

/// A clone can commit `.alpackages` as a link to a directory outside the
/// project. The daemon's `downloadSymbols` refused to download into it, but
/// the editor's own download (the startup prompt and the download commands)
/// passed the unresolved folder to the NuGet and server clients, which
/// renamed the packages into the link's target.
#[cfg(unix)]
#[tokio::test]
async fn the_editor_download_refuses_a_linked_alpackages_in_an_untrusted_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".alpackages")).unwrap();
    let dependency = al_project::project::AppDependency {
        id: "63ca2fa4-4f03-4f2b-a480-172fef340d3f".to_string(),
        name: "System Application".to_string(),
        publisher: "Microsoft".to_string(),
        version: "25.0.0.0".to_string(),
    };
    let project = al_project::project::AlProject {
        root: root.clone(),
        app_json: al_project::project::AppManifest {
            id: "test".to_string(),
            name: "Test".to_string(),
            publisher: "Test".to_string(),
            version: "1.0.0.0".to_string(),
            dependencies: vec![dependency.clone()],
            application: None,
            platform: None,
            runtime: None,
        },
        packages_dir: root.join(".alpackages"),
        packages: Vec::new(),
        server_configs: Vec::new(),
        launch_config_error: None,
    };
    let service = test_server();
    let server = service.inner();
    {
        // No feed, so a download that is not refused fails offline.
        let mut config = server.workspace.config.write().await;
        config.nuget_feeds.clear();
        config.use_only_custom_feeds = true;
    }

    for source in [DownloadSource::NuGet, DownloadSource::Server] {
        let batch = download_dependency_closure(
            &server.workspace,
            &project,
            source,
            &server.client,
            None,
            std::slice::from_ref(&dependency),
            None,
        )
        .await;
        assert!(batch.paths.is_empty(), "{source:?}: {:?}", batch.paths);
        assert!(
            batch
                .failures
                .iter()
                .any(|failure| failure.contains("symbolic link")),
            "{source:?}: {:?}",
            batch.failures
        );
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert!(refuse_symbol_download_into(&project.root, &project.packages_dir).is_some());
}

/// Unit tests keep the source summary store and the settings prompt sentinel
/// out of the user data directory.
#[test]
fn unit_tests_keep_summaries_out_of_the_user_data_dir() {
    let tempdir = tempfile::tempdir().unwrap();
    let cache = crate::server::daemon::summary_cache_for(tempdir.path())
        .expect("unit tests get a summary cache");
    assert!(
        cache
            .dir()
            .starts_with(crate::server::daemon::unit_test_data_dir()),
        "{}",
        cache.dir().display()
    );

    let _ = std::fs::remove_file(unit_test_sentinel());
    assert!(settings_prompt_needed());
}

/// `al.reindex` aborts the running reindex task, but its blocking scan runs
/// on. The scan holds the build lock until it returns, so a second reindex
/// cannot start its scan beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_reindex_waits_for_the_first_scan() {
    let root = tempfile::tempdir().expect("temporary workspace");
    std::fs::write(
        root.path().join("app.json"),
        r#"{"id":"00000000-0000-0000-0000-000000000001","name":"Twice","publisher":"Test","version":"1.0.0.0"}"#,
    )
    .unwrap();
    std::fs::write(root.path().join("A.al"), "codeunit 50100 A { }").unwrap();
    let service = test_server();
    let server = service.inner();
    let hold = Arc::new(std::sync::Barrier::new(2));
    *server.init_controls.scan_hold.lock().unwrap() = Some(Arc::clone(&hold));
    let start = || {
        let workspace = Arc::clone(&server.workspace);
        let client = server.client.clone();
        let controls = Arc::clone(&server.init_controls);
        let uri = Url::from_directory_path(root.path()).expect("workspace URI");
        tokio::spawn(async move {
            initialize_workspace(workspace, client, Some(uri), None, None, &controls).await
        })
    };
    let barrier_wait = |hold: &Arc<std::sync::Barrier>| {
        let hold = Arc::clone(hold);
        tokio::task::spawn_blocking(move || {
            hold.wait();
        })
    };

    let first = start();
    barrier_wait(&hold).await.unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    assert!(
        server.init_controls.index_build.try_lock().is_err(),
        "the aborted reindex let go of the build lock while its scan runs"
    );

    *server.init_controls.scan_hold.lock().unwrap() = None;
    let second = start();
    barrier_wait(&hold).await.unwrap();
    second.await.unwrap().expect("the second reindex succeeds");
    assert_eq!(
        server
            .init_controls
            .scans_started
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}
