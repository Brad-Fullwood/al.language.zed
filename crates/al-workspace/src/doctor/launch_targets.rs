//! Compare the choices in each editor without choosing a launch configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use al_dap::dap::bc_debug::BcDebugConfig;
use al_dap::dap::config::{
    active_launch_files, onprem_origin, setting_segment, DebugConfigFile, EnvironmentType,
};
use al_dap::dap::request_mode::{request_mode, requested_command, RequestMode};

const ZED: &str = ".zed/debug.json";
const VSCODE: &str = ".vscode/launch.json";

// Keep values local. Only fixed field names and counts belong in the report.
// Labels and file order cannot identify pairs. Different entries can even
// point to the same target. Sort by endpoint before optional fields.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    kind: String,
    server: Option<String>,
    name: String,
    tenant: Option<String>,
    company: Option<String>,
}

fn known(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && !value.contains("${") && !value.starts_with('<'))
        .then(|| value.to_ascii_lowercase())
}

type Choices = BTreeMap<(&'static str, bool), BTreeSet<Target>>;

fn choices(file: &DebugConfigFile) -> Result<Choices, ()> {
    let mut choices = Choices::new();
    for entry in &file.configs {
        let args = &entry.debug_args;
        let command = requested_command(args).map_err(|_| ())?;
        let request = match request_mode(command, args).map_err(|_| ())? {
            RequestMode::Launch => "launch",
            RequestMode::Attach => "attach",
            RequestMode::Replay | RequestMode::Capture => continue,
        };
        let cfg = BcDebugConfig::from_dap_args(args);
        if !cfg.validation_errors.is_empty() {
            return Err(());
        }
        let on_prem = entry.environment_type == EnvironmentType::OnPrem;
        let (server, name) = if on_prem {
            let server = cfg.server.as_deref().unwrap_or("http://localhost");
            if server.contains("${") {
                return Err(());
            }
            let origin = onprem_origin(server, Some(cfg.port), cfg.port).ok_or(())?;
            (Some(origin), cfg.server_instance.as_deref().unwrap_or("BC"))
        } else {
            (None, cfg.environment_name.as_deref().unwrap_or("sandbox"))
        };
        let target = Target {
            kind: cfg.environment_type.to_ascii_lowercase(),
            server,
            name: setting_segment("target", &known(name).ok_or(())?).map_err(|_| ())?,
            tenant: known(&cfg.tenant).filter(|tenant| on_prem || tenant != "default"),
            company: if request == "launch" && cfg.launch_browser {
                cfg.startup_company.as_deref().and_then(known)
            } else {
                None
            },
        };
        choices
            .entry((request, on_prem))
            .or_default()
            .insert(target);
    }
    Ok(choices)
}

fn differences(a: &Target, b: &Target) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if a.kind != b.kind {
        fields.push("environmentType");
    }
    if a.tenant.is_some() && b.tenant.is_some() && a.tenant != b.tenant {
        fields.push("tenant");
    }
    if a.server != b.server {
        fields.push("server or port");
    }
    if a.name != b.name {
        fields.push(if a.server.is_some() {
            "serverInstance"
        } else {
            "environmentName"
        });
    }
    if a.company.is_some() && b.company.is_some() && a.company != b.company {
        fields.push("startupCompany");
    }
    fields
}

pub(super) fn compare(root: &Path) -> Vec<String> {
    // find_launch_config deliberately selects one editor. active_launch_files reads
    // both independently and retains errors even when the other file worked.
    let mut notes = Vec::new();
    let mut editors = [None, None];
    for file in active_launch_files(root) {
        let path = match &file {
            Ok(file) => &file.path,
            Err(error) => &error.path,
        };
        let (index, source) = if path.ends_with(ZED) {
            (0, ZED)
        } else {
            (1, VSCODE)
        };
        match file.as_ref().ok().and_then(|file| choices(file).ok()) {
            Some(targets) => editors[index] = Some(targets),
            None => notes.push(format!(
                "Cannot read AL targets in {source}. Check the launch configuration."
            )),
        }
    }
    let [Some(zed), Some(vscode)] = editors else {
        return notes;
    };
    // The scaffolder includes on-premises examples only in Zed. Compare each
    // request and deployment separately, unless the only choices are opposite.
    for (&(request, on_prem), left) in &zed {
        let Some(right) = vscode.get(&(request, on_prem)) else {
            if !zed.contains_key(&(request, !on_prem)) && vscode.contains_key(&(request, !on_prem))
            {
                notes.push(format!(
                    "{ZED} and {VSCODE} offer different {request} targets: cloud and on-premises."
                ));
            }
            continue;
        };
        let kind = if on_prem { "on-premises" } else { "cloud" };
        if left.len() > 1 || right.len() > 1 {
            if left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(a, b)| differences(a, b).is_empty())
            {
                continue;
            }
            // Set intersection is exact only when every choice specifies
            // the same fields. An unknown company or tenant can match several.
            let fields = |t: &Target| (t.tenant.is_some(), t.company.is_some());
            let mut coverage = left.iter().chain(right).map(fields);
            let shared = match coverage.next() {
                Some(first) if coverage.all(|item| item == first) => {
                    format!(", {} shared", left.intersection(right).count())
                }
                _ => String::new(),
            };
            notes.push(format!(
                "Multiple {kind} {request} targets: {} in {ZED}, {} in {VSCODE}{shared}. Check the selected configuration in each editor.",
                left.len(), right.len()
            ));
        } else if let (Some(a), Some(b)) = (left.first(), right.first()) {
            let fields = differences(a, b);
            if !fields.is_empty() {
                notes.push(format!(
                    "{ZED} and {VSCODE} differ for {kind} {request}: {}.",
                    fields.join(", ")
                ));
            }
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn compare_files(zed: &str, vscode: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in [(ZED, zed), (VSCODE, vscode)] {
            if !content.is_empty() {
                let path = dir.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
        }
        compare(dir.path())
    }

    const LAUNCH: &str =
        r#"[{"adapter":"al","environmentType":"Sandbox","label":"Private label"}]"#;
    const OTHER: &str = r#"{"configurations":[{"type":"al","environmentType":"Sandbox","environmentName":"Other"}]}"#;

    #[test]
    fn absent_unrelated_disabled_and_replay_entries_do_not_compete() {
        for zed in [
            "",
            "[]",
            r#"[{"adapter":"other","environmentType":"Production"}]"#,
            r#"[{"adapter":"al","disabled":true,"environmentType":"Sandbox"}]"#,
            r#"[{"adapter":"al","enabled":false,"environmentType":"Sandbox"}]"#,
            r#"[{"adapter":"al","snapshotFileName":"replay.zip"}]"#,
            r#"[{"adapter":"al","request":"attach","environmentType":"Sandbox"}]"#,
        ] {
            assert!(compare_files(zed, OTHER).is_empty(), "{zed}");
        }
        assert!(compare_files(LAUNCH, "").is_empty());
    }

    #[test]
    fn inactive_entries_cannot_hide_an_active_mismatch() {
        for extra in [
            r#"{"adapter":"al","disabled":true}"#,
            r#"{"adapter":"al","enabled":false,"port":"invalid"}"#,
            r#"{"adapter":"other","environmentType":"development"}"#,
        ] {
            let zed = format!(
                r#"[ // unrelated or disabled
                {extra}, {{"adapter":"al","environmentType":"Sandbox"}},
            ]"#
            );
            let vscode = format!(
                r#"{{"configurations":[
                {}, {{"type":"al","environmentType":"Sandbox","environmentName":"Other"}}
            ]}}"#,
                extra.replace("adapter", "type")
            );
            let expected = [
                ".zed/debug.json and .vscode/launch.json differ for cloud launch: environmentName.",
            ];
            assert_eq!(compare_files(&zed, OTHER), expected);
            assert_eq!(compare_files(LAUNCH, &vscode), expected);
        }
    }

    #[test]
    fn malformed_active_entries_still_prevent_comparison() {
        let zed = r#"[{"adapter":"al","environmentType":"Sandbox"},{"adapter":"al"}]"#;
        let vscode = r#"{"configurations":[{"type":"al","environmentType":"Sandbox"},
            {"type":"al","environmentType":"private value"}]}"#;
        assert_eq!(
            compare_files(zed, OTHER),
            ["Cannot read AL targets in .zed/debug.json. Check the launch configuration."]
        );
        assert_eq!(
            compare_files(LAUNCH, vscode),
            ["Cannot read AL targets in .vscode/launch.json. Check the launch configuration."]
        );
    }

    #[test]
    fn multiple_targets_compare_only_known_optional_fields() {
        let zed = r#"[
            {"adapter":"al","environmentType":"Sandbox","environmentName":"East","startupCompany":"Private A"},
            {"adapter":"al","environmentType":"Sandbox","environmentName":"West","startupCompany":"Private B"}
        ]"#;
        let vscode = r#"{"configurations":[
            {"type":"al","environmentType":"Sandbox","environmentName":"West"},
            {"type":"al","environmentType":"Sandbox","environmentName":"East"}
        ]}"#;
        assert!(compare_files(zed, vscode).is_empty());
        let tenants = zed
            .replace("startupCompany", "tenant")
            .replace("Private A", "z.example")
            .replace("Private B", "a.example");
        assert!(compare_files(&tenants, vscode).is_empty());
        let partial = compare_files(zed, &vscode.replace("East", "North"));
        assert_eq!(partial.len(), 1);
        assert!(!partial[0].contains("shared"));
        assert!(!partial[0].contains("Private"));
        let known = vscode.replace(r#""East""#, r#""East","startupCompany":"Private C""#);
        assert_eq!(compare_files(zed, &known), partial);
    }

    #[test]
    fn field_names_only_even_with_private_values() {
        let notes = compare_files(
            r#"[{"adapter":"al","environmentType":"Sandbox","tenant":"private.example",
                "label":"private label","startupCompany":"North West","accessToken":"private value"}]"#,
            r#"{"configurations":[{"type":"al","name":"private name","environmentType":"Production",
                "tenant":"other.example","startupCompany":"North East","environmentName":"Other"}]}"#,
        );
        assert_eq!(notes, [".zed/debug.json and .vscode/launch.json differ for cloud launch: environmentType, tenant, environmentName, startupCompany."]);
    }

    #[test]
    fn default_sandbox_and_unknown_or_unused_company_do_not_warn() {
        let explicit = r#"{"configurations":[{"type":"al","environmentType":"sandbox",
            "environmentName":" SandBox ","startupCompany":"North West","tenant":"private.example"}]}"#;
        assert!(compare_files(LAUNCH, explicit).is_empty());
        let disabled = r#"[{"adapter":"al","environmentType":"Sandbox","startupCompany":"Other","launchBrowser":false}]"#;
        assert!(compare_files(disabled, explicit).is_empty());
    }

    #[test]
    fn reordered_choices_and_duplicate_labels_are_not_pairs() {
        let zed = r#"[ // JSONC
            {"adapter":"al","environmentType":"Sandbox","environmentName":"Other"},
            {"adapter":"al","environmentType":"Sandbox","environmentName":"With spaces"},
            {"adapter":"al","environmentType":"Sandbox","environmentName":"Other","label":"Alias"}
        ]"#;
        let matching = r#"{"configurations":[
            {"type":"al","environmentType":"Sandbox","environmentName":"With spaces","name":"Renamed"},
            {"type":"al","environmentType":"Sandbox","environmentName":"Other"}
        ]}"#;
        assert!(compare_files(zed, matching).is_empty());
        let notes = compare_files(zed, OTHER);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("2 in .zed/debug.json, 1 in .vscode/launch.json, 1 shared"));
        assert!(!notes[0].contains("differ"));
    }

    #[test]
    fn cloud_and_on_premises_are_distinct_when_neither_editor_offers_both() {
        let zed = r#"[{"adapter":"al","environmentType":"OnPrem","server":"private.example"}]"#;
        assert_eq!(compare_files(zed, OTHER), [
            ".zed/debug.json and .vscode/launch.json offer different launch targets: cloud and on-premises."
        ]);
    }

    #[test]
    fn attach_uses_the_effective_on_premises_server_and_instance() {
        let zed = r#"[{"adapter":"al","request":"attach","environmentType":"OnPrem",
            "server":"server.example:7050","startupCompany":"Ignored"}]"#;
        let vscode = r#"{"configurations":[{"type":"al","request":"attach","environmentType":"onprem",
            "server":"https://SERVER.example","port":7050,"serverInstance":"BC","startupCompany":"Other"}]}"#;
        assert!(compare_files(zed, vscode).is_empty());
        let changed = vscode
            .replace("7050", "7051")
            .replace("\"BC\"", "\"Other\"");
        let notes = compare_files(zed, &changed);
        assert_eq!(notes, [".zed/debug.json and .vscode/launch.json differ for on-premises attach: server or port, serverInstance."]);
    }

    #[test]
    fn malformed_files_name_only_the_source_even_without_a_peer() {
        for bad in [
            "{not json",
            r#"[{"adapter":"al","environmentType":"private value"}]"#,
            r#"[{"adapter":"al","environmentType":"Sandbox","request":"private value"}]"#,
            r#"[{"adapter":"al","environmentType":"Sandbox","startupCompany":12}]"#,
        ] {
            assert_eq!(
                compare_files(bad, OTHER),
                ["Cannot read AL targets in .zed/debug.json. Check the launch configuration."]
            );
        }
        assert_eq!(
            compare_files("", "{"),
            ["Cannot read AL targets in .vscode/launch.json. Check the launch configuration."]
        );
        assert_eq!(compare_files("{", "{").len(), 2);
    }
}
