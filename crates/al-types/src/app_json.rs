//! Typed reading of `app.json`, shared by the workspace index, the native
//! package build, ID allocation and translation.

/// The `preprocessorSymbols` of a parsed `app.json`, in declared order and
/// with their declared case. alc compares symbols case-sensitively.
pub fn preprocessor_symbols(app: &serde_json::Value) -> Vec<String> {
    app.get("preprocessorSymbols")
        .and_then(|value| value.as_array())
        .map(|symbols| {
            symbols
                .iter()
                .filter_map(|symbol| symbol.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}
