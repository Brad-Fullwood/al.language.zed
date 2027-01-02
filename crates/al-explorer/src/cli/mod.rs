//! CLI client for the al-lsp daemon.
//!
//! All business logic lives in the daemon. This module parses CLI arguments,
//! connects to the daemon, sends JSON-RPC requests, and formats responses for
//! human or `--json` output.

// edition 2024 turns collapsible_if into a hard error; the migrated code
// pre-dates that and the patterns are intentional for readability.
#![allow(clippy::collapsible_if)]

pub mod args;
pub mod commands;
pub mod subcommands;

pub use args::*;
pub use subcommands::*;

use std::io::Write;
use std::process::ExitCode;

use clap::CommandFactory;
use clap_complete::generate;

use commands::{build, debug, insight, lsp};

pub fn run(cli: Cli) -> ExitCode {
    if let Some(millis) = cli.request_timeout_ms() {
        commands::set_request_timeout_override(millis);
    }
    commands::set_compact_json(cli.compact);
    let fields = cli.projection_fields();
    commands::set_projection_override(cli.limit, cli.offset, fields, cli.scope.as_deref());
    let use_json = cli.json || cli.compact || !fields.is_empty();
    if matches!(cli.command, Commands::Stack { .. })
        && (cli.ask_tenant || cli.tenant.is_some() || cli.purpose.is_some())
    {
        return commands::report_error(
            "stack runs offline. Omit --tenant, --ask-tenant and --purpose.",
            use_json,
        );
    }
    if matches!(cli.command, Commands::FieldJourney { .. })
        && (cli.ask_tenant || cli.tenant.is_some() || cli.purpose.is_some())
    {
        return commands::report_error(
            "field-journey runs offline. Omit --tenant, --ask-tenant and --purpose.",
            use_json,
        );
    }
    if matches!(cli.command, Commands::PackCompiled { .. })
        && (cli.ask_tenant || cli.tenant.is_some() || cli.purpose.is_some())
    {
        return commands::report_error(
            "pack-compiled runs offline. Omit --tenant, --ask-tenant and --purpose.",
            use_json,
        );
    }
    let (tenant, purpose) = if cli.ask_tenant {
        commands::tenant_prompt::fill_in(cli.tenant, cli.purpose)
    } else {
        (cli.tenant, cli.purpose)
    };
    commands::set_caller_tenant(tenant.clone(), purpose.clone());
    // `--compact` is about how JSON is rendered, so asking for it is asking
    // for JSON. `--fields` too: the text tables have a column for every field
    // and printed `?` in each one the projection had dropped.
    let cli = Cli {
        json: use_json,
        tenant,
        purpose,
        ..cli
    };
    match cli.command {
        Commands::GenerateCompletions { shell } => {
            let mut cmd = Cli::command();
            let shell_name = format!("{shell:?}").to_ascii_lowercase();
            let mut script = Vec::new();
            generate(shell, &mut cmd, "al-explorer", &mut script);
            let script = match String::from_utf8(script) {
                Ok(script) => script,
                Err(error) => {
                    return commands::report_error(
                        &format!("generated completion script was not UTF-8: {error}"),
                        cli.json,
                    );
                }
            };
            if cli.json {
                commands::print_json(&serde_json::json!({
                    "shell": shell_name,
                    "script": script,
                }));
                ExitCode::SUCCESS
            } else {
                match std::io::stdout().lock().write_all(script.as_bytes()) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                        ExitCode::SUCCESS
                    }
                    Err(error) => commands::report_error(
                        &format!("cannot write completion script: {error}"),
                        false,
                    ),
                }
            }
        }
        Commands::Version => lsp::cmd_version(cli.json),
        Commands::ClearCache => lsp::cmd_clear_cache(cli.json),
        Commands::DaemonShutdown => lsp::cmd_daemon_shutdown(cli.json),
        Commands::Setup => lsp::cmd_setup(cli.json),
        Commands::Doctor => lsp::cmd_doctor(cli.json),
        Commands::DownloadSymbols { project, source } => {
            lsp::cmd_download_symbols(project.as_deref(), source.as_deref(), cli.json)
        }
        Commands::Search { query } => lsp::cmd_search(&query, cli.limit, cli.json),
        Commands::Object {
            kind,
            name,
            wait_for_members,
        } => lsp::cmd_object(&kind, &name, wait_for_members, cli.json),
        Commands::ById {
            kind,
            id,
            wait_for_members,
        } => lsp::cmd_by_id(&kind, id, wait_for_members, cli.json),
        Commands::Source {
            name,
            kind,
            package,
            procedure,
            trigger,
            list_procedures,
        } => lsp::cmd_source(
            &name,
            kind.as_deref(),
            package.as_deref(),
            procedure.as_deref(),
            trigger.as_deref(),
            list_procedures,
            cli.json,
        ),
        Commands::Location {
            name,
            kind,
            package,
        } => lsp::cmd_location(&name, kind.as_deref(), package.as_deref(), cli.json),
        Commands::Events { name } => lsp::cmd_events(&name, cli.json),
        Commands::Subscribers { event } => lsp::cmd_subscribers(&event, cli.json),
        Commands::EventSource { file, line } => lsp::cmd_event_source(&file, line, cli.json),
        // `composed <NAME>`, `composed <KIND> <NAME>` and `composed [KIND]
        // --name <NAME>` all reach the same two arguments. With `--name` and no
        // kind, the name takes the single-argument slot the resolver already
        // treats as a name.
        Commands::Composed {
            kind,
            name_positional,
            name,
        } => {
            let (kind, name) = match (kind, name) {
                (Some(kind), None) => (kind, name_positional),
                (Some(kind), Some(name)) => (kind, Some(name)),
                (None, Some(name)) => (name, None),
                (None, None) => unreachable!("clap requires a kind or --name"),
            };
            lsp::cmd_composed(&kind, name.as_deref(), cli.json)
        }
        Commands::Packages => lsp::cmd_packages(cli.json),
        Commands::Deps => lsp::cmd_deps(cli.json),
        Commands::Compile { project } => build::cmd_compile(project.as_deref(), cli.json),
        Commands::PackNative {
            project,
            out,
            validate,
            analyzers,
        } => build::cmd_pack_native(
            project.as_deref(),
            out.as_deref(),
            validate,
            analyzers.as_deref(),
            cli.json,
        ),
        Commands::Lint {
            file,
            all: _,
            analyzers,
        } => {
            if analyzers.is_some() {
                return commands::report_error(
                    "lint runs the native rules only and cannot run Microsoft's analyzers \
                     (earlier versions accepted --analyzers and ignored it). Microsoft's cops \
                     run under alc: use `al-explorer pack-native --validate --analyzers <list>`, \
                     or set al.codeAnalyzers and `al-explorer compile` (alc is used when found).",
                    cli.json,
                );
            }
            let targets = commands::resolve_lint_targets(&file);
            lsp::cmd_lint(&targets, cli.json)
        }
        Commands::Format {
            file,
            check,
            stdin,
            all,
        } => lsp::cmd_format(file.as_deref(), check, stdin, all, cli.json),
        Commands::Symbols { file } => lsp::cmd_symbols(&file, cli.json),
        Commands::Hover { file, line, col } => lsp::cmd_hover(&file, line, col, cli.json),
        Commands::Definition { file, line, col } => {
            lsp::cmd_position_query("definition", &file, line, col, cli.json)
        }
        Commands::Stack { file, project } => commands::stack::run(file, project, cli.json),
        Commands::FieldJourney {
            export,
            file,
            line,
            col,
            sources,
            source_dirs,
        } => commands::journey::run(&file, line, col, sources, &source_dirs, cli.json, export),
        Commands::References {
            file,
            line,
            col,
            include_package,
        } => lsp::cmd_position_query_with_package(
            "references",
            &file,
            line,
            col,
            cli.json,
            include_package.as_deref(),
        ),
        Commands::Signature { file, line, col } => {
            lsp::cmd_position_query("signatureHelp", &file, line, col, cli.json)
        }
        Commands::Completions { file, line, col } => {
            lsp::cmd_position_query("completions", &file, line, col, cli.json)
        }
        Commands::Rename {
            file,
            line,
            col,
            new_name,
            dry_run,
        } => lsp::cmd_rename(&file, line, col, &new_name, dry_run, cli.json),
        Commands::Rules => lsp::cmd_rules(cli.json),
        Commands::ErrorCodes => lsp::cmd_error_codes(cli.json),
        Commands::Builtins => lsp::cmd_builtins(cli.json),
        Commands::Folding { file } => lsp::cmd_folding(&file, cli.json),
        Commands::Tokens { file } => lsp::cmd_tokens(&file, cli.json),
        Commands::Parse { file } => lsp::cmd_parse(&file, cli.json),
        Commands::Metrics {
            file,
            all,
            threshold_cyclomatic,
            threshold_cognitive,
        } => lsp::cmd_metrics(
            file.as_deref(),
            all,
            threshold_cyclomatic,
            threshold_cognitive,
            cli.json,
        ),
        Commands::SqlScan => lsp::cmd_sql_scan(cli.json),
        Commands::Hints {
            file,
            start_line,
            end_line,
        } => lsp::cmd_hints(&file, start_line, end_line, cli.json),
        Commands::Fix {
            file,
            all: _,
            dry_run,
            rule,
        } => lsp::cmd_fix(file.as_deref(), dry_run, rule.as_deref(), cli.json),
        Commands::Permissions {
            format,
            name,
            id,
            role_id,
        } => lsp::cmd_permissions(&format, &name, id, &role_id, cli.json),
        Commands::Package => build::cmd_package(cli.json),
        Commands::PackCompiled {
            project,
            out,
            require_bytecode,
        } => build::cmd_pack_compiled(
            project.as_deref(),
            out.as_deref(),
            require_bytecode,
            cli.json,
        ),
        Commands::Publish {
            config,
            incremental,
            allow_unverified_native,
        } => build::cmd_publish(
            config.as_deref(),
            incremental,
            allow_unverified_native,
            cli.json,
        ),
        Commands::New {
            dir,
            name,
            publisher,
            template,
            runtime,
            app_id,
            environment,
        } => lsp::cmd_new(
            lsp::NewOptions {
                dir: &dir,
                name: &name,
                publisher: &publisher,
                template: &template,
                runtime: &runtime,
                app_id: app_id.as_deref(),
                tenant: cli.tenant.as_deref(),
                environment: environment.as_deref(),
            },
            cli.json,
        ),
        Commands::InitDebug => match commands::task_project_root() {
            Ok(root) => lsp::cmd_init_debug(&root, cli.json),
            Err(error) => commands::report_error(&error, cli.json),
        },
        Commands::Authenticate { cmd, device_code } => {
            lsp::cmd_authenticate(cmd.as_str(), cli.tenant.as_deref(), cli.json, device_code)
        }
        Commands::Trace { event, depth, tree } => insight::cmd_trace(&event, depth, tree, cli.json),
        Commands::Intercept => insight::cmd_intercept(cli.json),
        Commands::Entrypoints => insight::cmd_entrypoints(cli.json),
        Commands::Graph { format } => insight::cmd_graph(&format, cli.json),
        Commands::InsightStats => insight::cmd_insight_stats(cli.json),
        Commands::DeadCode { include_package } => {
            insight::cmd_dead_code(include_package.as_deref(), cli.json)
        }
        Commands::Impact { symbol, table } => insight::cmd_impact(&symbol, table, cli.json),
        Commands::SuggestEvent {
            object,
            kind,
            procedure,
            table,
            field,
            event,
        } => insight::cmd_suggest_event(object, kind, procedure, table, field, event, cli.json),
        Commands::Diag => lsp::cmd_diag(cli.json),
        Commands::Debug { subcmd } => debug::cmd_debug(&subcmd, cli.json),
        Commands::Snapshot { subcmd } => debug::cmd_snapshot(&subcmd, cli.json),
        Commands::Profile { subcmd } => debug::cmd_profile(&subcmd, cli.json),
        Commands::Xlf { subcmd } => build::cmd_xlf(&subcmd, cli.json),
        Commands::AddApplicationArea { value, dry_run } => {
            lsp::cmd_add_application_area(&value, dry_run, cli.json)
        }
        Commands::AddTooltips {
            from_table,
            dry_run,
        } => lsp::cmd_add_tooltips(&from_table, dry_run, cli.json),
        Commands::AddDataClassification { value, dry_run } => {
            lsp::cmd_add_data_classification(&value, dry_run, cli.json)
        }
        Commands::Tests => lsp::cmd_tests_discover(cli.json),
        Commands::TestRun {
            codeunit,
            name,
            method,
            zed_method,
            config,
            live,
            debug_context,
        } => {
            // Task args are shell text. Read only this task's explicit environment
            // binding so an inherited value never narrows a normal test-run.
            let method = if zed_method {
                match std::env::var("AL_ZED_TEST_METHOD") {
                    Ok(value) if !value.trim().is_empty() => Some(value),
                    _ => {
                        return commands::report_error(
                            "Run Test requires AL_ZED_TEST_METHOD",
                            use_json,
                        );
                    }
                }
            } else {
                method
            };
            lsp::cmd_test_run(
                codeunit,
                name.as_deref(),
                method.as_deref(),
                config.as_deref(),
                &live,
                debug_context.as_deref(),
                cli.json,
            )
        }
        Commands::TestCoverage => lsp::cmd_tests_coverage(cli.json),
        Commands::TestAffected { files } => lsp::cmd_test_affected(&files, cli.json),
        Commands::TestClassify => lsp::cmd_test_classify(cli.json),
        Commands::TestResults { codeunit, method } => {
            lsp::cmd_test_results(codeunit, method.as_deref(), cli.json)
        }
        Commands::TestSnapshot { subcmd } => lsp::cmd_test_snapshot(&subcmd, cli.json),
        Commands::TestMutate {
            files,
            parallel,
            timeout_ms,
            ..
        } => lsp::cmd_test_mutate(&files, parallel, timeout_ms, cli.json),
        Commands::TestRunAll {
            parallel,
            timeout_ms,
            junit_out,
            cobertura_out,
            filter,
            coverage,
            config,
            live,
            ..
        } => lsp::cmd_test_run_all(
            parallel,
            timeout_ms,
            junit_out.as_deref(),
            cobertura_out.as_deref(),
            filter.as_deref(),
            coverage,
            config.as_deref(),
            &live,
            cli.json,
        ),
        Commands::Generate {
            kind,
            id,
            name,
            table,
            page_type,
            subject,
        } => lsp::cmd_generate(
            &kind,
            id,
            &name,
            table.as_deref(),
            page_type.as_deref(),
            subject.as_deref(),
            cli.json,
        ),
        Commands::Obsolete { used } => {
            if used {
                lsp::cmd_obsolete_usages(cli.json)
            } else {
                lsp::cmd_obsolete(cli.json)
            }
        }
        Commands::PackageDiff { from, to, all } => lsp::cmd_package_diff(&from, &to, all, cli.json),
        Commands::AuditData => lsp::cmd_audit_data_classification(cli.json),
        Commands::PermissionAudit => lsp::cmd_permission_audit(cli.json),
        Commands::DepsGraph { format } => lsp::cmd_deps_graph(&format, cli.json),
        Commands::Breaking { baseline_app } => {
            lsp::cmd_breaking_changes(baseline_app.as_deref(), cli.json)
        }
        Commands::ArchLint => lsp::cmd_arch_lint(cli.json),
        Commands::NativeCheck => lsp::cmd_native_check(cli.json),
        Commands::FreeIds {
            kind,
            object,
            count,
            include_used,
        } => lsp::cmd_free_ids(
            kind.as_deref(),
            object.as_deref(),
            count,
            include_used,
            cli.json,
        ),
        Commands::Duplicates {
            min_tokens,
            min_similarity,
        } => lsp::cmd_duplicates(min_tokens, min_similarity, cli.json),
        Commands::Upgrade { baseline_app } => {
            lsp::cmd_upgrade_report(baseline_app.as_deref(), cli.json)
        }
        Commands::ProfilerHints { hotspots } => lsp::cmd_profiler_hints(&hotspots, cli.json),
        Commands::SortMembers { file, all, dry_run } => {
            lsp::cmd_sort_members(file.as_deref(), all, dry_run, cli.json)
        }
        Commands::OrganizeFiles { dry_run } => lsp::cmd_organize_files(dry_run, cli.json),
        Commands::Trust {
            project,
            show,
            revoke,
            yes,
            root,
            digest,
        } => commands::trust::cmd_trust(
            project.as_deref(),
            show,
            revoke,
            commands::trust::Unattended {
                yes,
                root: root.as_deref(),
                digest: digest.as_deref(),
            },
            cli.json,
        ),
    }
}
