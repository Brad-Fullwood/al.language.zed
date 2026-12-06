//! A command line that does not parse prints `{"error": ...}` on stdout when
//! it asks for JSON, and clap's text otherwise. Help is unchanged.

use std::process::{Command, Output};

fn al_explorer(args: &[&str]) -> Output {
    let scratch = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_al-explorer"))
        .args(args)
        .env("XDG_CONFIG_HOME", scratch.path())
        .env("XDG_DATA_HOME", scratch.path().join("data"))
        .env("XDG_STATE_HOME", scratch.path().join("state"))
        .env("XDG_RUNTIME_DIR", scratch.path())
        .output()
        .expect("al-explorer runs")
}

#[test]
fn a_usage_error_in_json_mode_prints_the_json_error() {
    for args in [
        &["--json", "no-such-command"][..],
        &["search", "--compact", "--no-such-flag"][..],
        &["--fields=id", "no-such-command"][..],
    ] {
        let output = al_explorer(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: serde_json::Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|error| panic!("{args:?}: stdout is not JSON ({error}): {stdout}"));
        let message = value["error"].as_str().expect("error text");
        assert!(message.contains("error:"), "{args:?}: {message}");
    }
}

#[test]
fn a_usage_error_in_text_mode_and_help_print_as_before() {
    let output = al_explorer(&["no-such-command"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("error:"));

    let help = al_explorer(&["--json", "--help"]);
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage"));
}
