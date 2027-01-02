//! Which of the four debug session kinds a debug configuration asks for.
//!
//! The Zed extension compiles this file too (`src/dap.rs`), so it uses only
//! `serde_json` and the same configuration gets the same answer before the
//! adapter starts and inside it.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestMode {
    /// Compile, publish and debug.
    Launch,
    /// Debug a running session.
    Attach,
    /// Replay the snapshot zip `snapshotFileName` names, without a sign-in.
    Replay,
    /// Record a snapshot.
    Capture,
}

/// The `request` a configuration names. A configuration without the field is a
/// launch.
pub fn requested_command(config: &Value) -> Result<&str, String> {
    match config.get("request") {
        None => Ok("launch"),
        Some(Value::String(request)) if request == "launch" || request == "attach" => Ok(request),
        Some(Value::String(request)) => Err(format!("unsupported request type `{request}`")),
        Some(other) => Err(format!(
            "request must be \"launch\" or \"attach\", got {other}"
        )),
    }
}

/// The session kind `config` asks for when it arrives as a `command` request.
/// Only a missing field counts as absent: a blank value, a value of another
/// type and a field of the other request kind are errors, because each of them
/// would otherwise start a live session the configuration did not ask for.
pub fn request_mode(command: &str, config: &Value) -> Result<RequestMode, String> {
    if config.get("request").is_some() {
        let named = requested_command(config)?;
        if named != command {
            return Err(format!(
                "the configuration says request `{named}` but arrived as `{command}`"
            ));
        }
    }
    let attach = command == "attach";
    let capture = match config.get("snapshot") {
        None => false,
        Some(Value::String(mode)) if mode == "capture" => true,
        Some(other) => return Err(format!("snapshot must be \"capture\", got {other}")),
    };
    let replay = match config.get("snapshotFileName") {
        None => false,
        Some(Value::String(name)) if !name.trim().is_empty() => true,
        Some(other) => {
            return Err(format!(
                "snapshotFileName must be the path of a snapshot zip, got {other}"
            ))
        }
    };
    match (attach, capture, replay) {
        (_, true, true) => Err(
            "snapshot records a snapshot and snapshotFileName replays one, so set one of them"
                .to_string(),
        ),
        (false, true, false) => {
            Err("snapshot capture is an attach request, not a launch".to_string())
        }
        (true, false, true) => {
            Err("snapshotFileName replays a snapshot and needs request `launch`".to_string())
        }
        (false, false, true) => Ok(RequestMode::Replay),
        (true, true, false) => Ok(RequestMode::Capture),
        (true, false, false) => Ok(RequestMode::Attach),
        (false, false, false) => Ok(RequestMode::Launch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Configurations that name no single session kind: the request and the
    /// word the error must hold.
    fn rejected() -> Vec<(&'static str, Value, &'static str)> {
        let mut cases = vec![
            ("launch", json!({ "snapshot": "capture" }), "attach request"),
            (
                "attach",
                json!({ "snapshotFileName": "a.zip" }),
                "needs request `launch`",
            ),
        ];
        for command in ["launch", "attach"] {
            for value in [json!(false), json!(null), json!(1), json!(""), json!(" ")] {
                cases.push((
                    command,
                    json!({ "snapshotFileName": value }),
                    "snapshotFileName must be",
                ));
                cases.push((command, json!({ "snapshot": value }), "snapshot must be"));
                cases.push((command, json!({ "request": value }), "request"));
            }
            cases.push((command, json!({ "snapshot": "Capture" }), "snapshot must"));
            cases.push((
                command,
                json!({ "snapshot": "capture", "snapshotFileName": "a.zip" }),
                "set one of them",
            ));
        }
        cases.push(("launch", json!({ "request": "attach" }), "arrived as"));
        cases
    }

    #[test]
    fn a_configuration_that_names_no_single_kind_is_rejected() {
        for (command, config, expected) in rejected() {
            let error = request_mode(command, &config)
                .expect_err(&format!("{command} {config} must be rejected"));
            assert!(error.contains(expected), "{command} {config}: {error}");
        }
    }

    #[test]
    fn each_valid_shape_gives_its_kind() {
        for (command, config, expected) in [
            ("launch", json!({}), RequestMode::Launch),
            (
                "launch",
                json!({ "request": "launch" }),
                RequestMode::Launch,
            ),
            ("attach", json!({}), RequestMode::Attach),
            (
                "launch",
                json!({ "snapshotFileName": "a.zip" }),
                RequestMode::Replay,
            ),
            (
                "attach",
                json!({ "snapshot": "capture" }),
                RequestMode::Capture,
            ),
        ] {
            assert_eq!(
                request_mode(command, &config),
                Ok(expected),
                "{command} {config}"
            );
        }
    }

    /// The JSON Schema keywords the rules below and the snapshot fields use. An
    /// unknown keyword panics, so a schema change cannot pass unread.
    fn accepts(schema: &Value, value: &Value) -> bool {
        schema
            .as_object()
            .unwrap()
            .iter()
            .all(|(keyword, rule)| match keyword.as_str() {
                "description" | "default" | "then" => true,
                "type" => match rule.as_str().unwrap() {
                    "string" => value.is_string(),
                    other => panic!("type {other} is not covered"),
                },
                "enum" => rule.as_array().unwrap().contains(value),
                "const" => rule == value,
                "pattern" => {
                    assert_eq!(rule, "\\S", "only this pattern is covered");
                    value.as_str().is_none_or(|text| !text.trim().is_empty())
                }
                "required" => rule
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|key| value.get(key.as_str().unwrap()).is_some()),
                "properties" => rule
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(key, rule)| value.get(key).is_none_or(|value| accepts(rule, value))),
                "not" => !accepts(rule, value),
                "if" => !accepts(rule, value) || accepts(&schema["then"], value),
                other => panic!("keyword {other} is not covered"),
            })
    }

    /// The editor warns on the same configurations the adapter refuses.
    #[test]
    fn the_debug_schema_agrees_with_the_mode_rules() {
        let schema: Value =
            serde_json::from_str(include_str!("../../../../debug_adapter_schemas/al.json"))
                .unwrap();
        let mut rules = schema["allOf"]
            .as_array()
            .expect("the schema has rules for the session kinds")
            .clone();
        rules.extend(
            ["request", "snapshot", "snapshotFileName"].map(
                |field| json!({ "properties": { field: schema["properties"][field].clone() } }),
            ),
        );
        let valid = |command: &str, mut config: Value| {
            let object = config.as_object_mut().unwrap();
            object.entry("request").or_insert_with(|| json!(command));
            rules.iter().all(|rule| accepts(rule, &config))
        };
        for (command, config, expected) in rejected() {
            if expected != "arrived as" {
                assert!(!valid(command, config.clone()), "{command} {config}");
            }
        }
        // Capture checks the client after the adapter has resolved the request mode.
        for config in [
            json!({ "snapshot": "capture" }),
            json!({ "snapshot": "capture", "breakOnNext": "Agent" }),
        ] {
            assert!(!valid("attach", config.clone()), "attach {config}");
        }
        for (command, config) in [
            ("launch", json!({})),
            ("attach", json!({})),
            ("launch", json!({ "snapshotFileName": "a.zip" })),
            (
                "attach",
                json!({ "snapshot": "capture", "breakOnNext": "WebClient" }),
            ),
        ] {
            assert!(valid(command, config.clone()), "{command} {config}");
        }
    }
}
