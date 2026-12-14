//! XLIFF translation-file dispatchers.

use super::super::containment;
use super::super::{blocking, require_project_root, rpc_error};
use super::serialized_response;
use al_protocol::jsonrpc::Response;
use al_workspace::Workspace;

/// Read an `.xlf` file with the size cap applied to the bytes read.
///
/// The cap used to be `metadata().len()`, which is 0 for a character device,
/// so a device path made `read_to_string` grow without bound. Only a regular
/// file is read, and never more than one byte past the cap.
fn read_xlf_capped(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let limit = al_analysis::xliff::MAX_XLF_FILE_BYTES;
    // `open` on a FIFO with no writer blocks, so the path is checked before it
    // is opened. The handle is checked again below, because the path can be
    // replaced between the two calls.
    let not_regular = || format!("{} is not a regular file", path.display());
    if !std::fs::metadata(path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?
        .is_file()
    {
        return Err(not_regular());
    }
    let file =
        std::fs::File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let is_file = file
        .metadata()
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?
        .is_file();
    if !is_file {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "{} exceeds the {limit} byte .xlf size limit, refusing to parse",
            path.display()
        ));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Err(format!(
            "{} is UTF-16, and only UTF-8 .xlf files are read",
            path.display()
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("Cannot read {}: {e}", path.display()))
}

/// Parse an `.xlf` file, or the `INVALID_PARAMS` response that names it.
fn parse_xlf(
    id: u64,
    path: &std::path::Path,
    content: &str,
) -> Result<std::collections::HashMap<String, al_analysis::xliff::TranslationUnit>, Box<Response>> {
    al_analysis::xliff::parse_xliff(content).map_err(|error| {
        Box::new(rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            &format!("Cannot parse {}: {error}", path.display()),
        ))
    })
}

pub(in crate::server::daemon) async fn dispatch_xlf_generate(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    // The daemon serves one project and writes its `Translations` directory.
    // `project` is accepted only when it names that project, since it used to
    // let a caller write a generated file under any absolute path.
    let project_root = match require_project_root(workspace, id) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if let Some(requested) = params.get("project").and_then(|v| v.as_str()) {
        // The boundary check comes first, because it refuses a UNC path before
        // any filesystem call, and `canonicalize` on one makes Windows open an
        // SMB connection to the host it names.
        let requested_root = match containment::resolve_param_within_project(
            workspace,
            "project",
            std::path::Path::new(requested),
        ) {
            Ok(path) => path,
            Err(rejection) => return rejection.into_response(id),
        };
        let same = project_root
            .canonicalize()
            .is_ok_and(|root| root == requested_root);
        if !same {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::PATH_NOT_AUTHORIZED,
                &format!(
                    "'project' names '{}', and this daemon serves the project at '{}'",
                    containment::display_path(std::path::Path::new(requested)),
                    containment::display_path(&project_root)
                ),
            );
        }
    }

    match al_analysis::xliff::build_xliff(workspace, &project_root) {
        Ok(Some((path, count))) => Response {
            id,
            result: Some(serde_json::json!({
                "path": path.to_string_lossy().as_ref(),
                "units": count,
            })),
            error: None,
            ..Default::default()
        },
        Ok(None) => Response {
            id,
            result: Some(serde_json::json!({
                "path": null,
                "units": 0,
                "message": "No translatable texts found (check features.TranslationFile in app.json)",
            })),
            error: None,
            ..Default::default()
        },
        Err(e) => rpc_error(id, -32000, &format!("xlf-build failed: {e}")),
    }
}
/// Pick the generated `*.g.xlf` base file from a Translations directory.
///
/// `read_dir` yields entries in OS order, so taking the first match made the
/// refresh base arbitrary whenever a directory held more than one `.g.xlf`.
/// Sort by file name and take the first, so repeated refreshes agree; warn when
/// the choice was ambiguous.
///
/// The file named for the app.json name (`preferred`) wins when it exists. An
/// older extension version wrote `<name without spaces>.g.xlf`, and a project
/// can hold both after an upgrade.
fn pick_generated_xlf(
    dir: &std::path::Path,
    preferred: Option<&str>,
) -> Option<std::path::PathBuf> {
    if let Some(preferred) = preferred {
        let path = dir.join(preferred);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .to_lowercase()
                .ends_with(".g.xlf")
        })
        .map(|entry| entry.path())
        .collect();
    candidates.sort();
    if candidates.len() > 1 {
        tracing::warn!(
            directory = %dir.display(),
            candidates = candidates.len(),
            chosen = %candidates[0].display(),
            "xlf refresh: multiple generated .g.xlf files found; pass 'generated' to choose explicitly"
        );
    }
    candidates.into_iter().next()
}

/// Read the `original="…"` attribute of an XLIFF file header.
///
/// That attribute names the *app*, not the locale. Deriving it from the
/// language file's stem rewrote it to e.g. `de-DE` on every refresh.
fn xliff_original_attribute(content: &str) -> Option<String> {
    let start = content.find("original=\"")? + "original=\"".len();
    let rest = &content[start..];
    let end = rest.find('"')?;
    let value = xml_unescape(&rest[..end]);
    (!value.trim().is_empty()).then_some(value)
}

/// Undo the escaping `generate_xliff` applies to attribute values.
fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The app name for the refreshed file: the language file's own `original`
/// when it has one, else the generated file's, else the generated file's stem
/// (`MyApp.g.xlf` → `MyApp`).
fn refreshed_app_name(
    lang_content: &str,
    gen_content: &str,
    generated_path: &std::path::Path,
) -> String {
    xliff_original_attribute(lang_content)
        .or_else(|| xliff_original_attribute(gen_content))
        .or_else(|| {
            generated_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| {
                    name.trim_end_matches(".xlf")
                        .trim_end_matches(".g")
                        .to_string()
                })
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "App".to_string())
}

/// Write `contents` to `path` atomically (temp file in the same directory +
/// rename), so a crash or full disk cannot destroy a hand-maintained
/// translation file — the same discipline `native_compile` uses.
fn write_atomically(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(".al-xlf-")
        .suffix(".tmp")
        .tempfile_in(directory)?;
    use std::io::Write;
    temp.write_all(contents.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// The culture a language file translates into. The file's own
/// `target-language` wins; failing that, the last dotted part of its name,
/// since AL tooling names them `<App>.<culture>.xlf` (`Bench.fr-FR.xlf`).
/// Taking the whole stem wrote `target-language="Bench.fr-FR"`, which is no
/// culture, and Business Central ignored the translation.
fn xlf_target_language(xlf_path: &std::path::Path, content: &str) -> String {
    if let Some(declared) = declared_target_language(content) {
        return declared;
    }
    xlf_path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix(".xlf"))
        .filter(|s| !s.is_empty() && !s.ends_with(".g"))
        .map(|stem| stem.rsplit('.').next().unwrap_or(stem))
        .unwrap_or("en-US")
        .to_string()
}

/// The `target-language` attribute of the first `<file>` element.
fn declared_target_language(content: &str) -> Option<String> {
    let file = &content[content.find("<file")?..];
    let file = &file[..file.find('>')?];
    let value = file.split_once("target-language=\"")?.1;
    let value = value.split_once('"')?.0.trim();
    (!value.is_empty()).then(|| value.to_string())
}
pub(in crate::server::daemon) async fn dispatch_xlf_refresh(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let xlf_path = match params.get("xlf").and_then(|v| v.as_str()) {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                "Missing 'xlf' param",
            );
        }
    };
    if !xlf_path.is_absolute() {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            "'xlf' must be an absolute path",
        );
    }
    // The refresh replaces this file, so it resolves under the project root
    // only, and it has to be a language file: the package folders a trusted
    // project reads from may sit outside the project and hold any file.
    let xlf_path =
        match containment::resolve_write_param_within_project(workspace, "xlf", &xlf_path) {
            Ok(path) => path,
            Err(rejection) => return rejection.into_response(id),
        };
    if !xlf_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xlf"))
    {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            &format!(
                "'xlf' must name a .xlf file, and '{}' does not",
                containment::display_path(&xlf_path)
            ),
        );
    }

    let preferred_name = require_project_root(workspace, id)
        .ok()
        .and_then(|root| al_analysis::xliff::project_generated_xlf_name(&root));
    let generated_path = if let Some(g) = params.get("generated").and_then(|v| v.as_str()) {
        std::path::PathBuf::from(g)
    } else {
        xlf_path
            .parent()
            .and_then(|dir| blocking(|| pick_generated_xlf(dir, preferred_name.as_deref())))
            .unwrap_or_else(|| xlf_path.with_extension("g.xlf"))
    };
    let generated_path =
        match containment::resolve_param_within_project(workspace, "generated", &generated_path) {
            Ok(path) => path,
            Err(rejection) => return rejection.into_response(id),
        };
    if generated_path == xlf_path {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            &format!(
                "'xlf' must name a language file, and '{}' is the generated file",
                containment::display_path(&xlf_path)
            ),
        );
    }

    let (gen_content, lang_content) = match blocking(|| {
        Ok::<_, String>((
            read_xlf_capped(&generated_path)?,
            read_xlf_capped(&xlf_path)?,
        ))
    }) {
        Ok(contents) => contents,
        Err(message) => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                &message,
            );
        }
    };

    use al_analysis::xliff::RefreshError;
    if let Err(error) = al_analysis::xliff::check_refresh_inputs(&gen_content, &lang_content) {
        let (path, rejection) = match &error {
            RefreshError::Generated(rejection) => (&generated_path, rejection),
            RefreshError::Language(rejection) => (&xlf_path, rejection),
        };
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            &format!(
                "Cannot refresh {}, nothing was written: {}: {rejection}",
                xlf_path.display(),
                path.display()
            ),
        );
    }
    let gen_units_map = match parse_xlf(id, &generated_path, &gen_content) {
        Ok(units) => units,
        Err(response) => return *response,
    };
    // `parse_xliff` returns a HashMap, whose iteration order is randomised per
    // process. Feeding that straight into `refresh_xliff` made every refresh
    // rewrite the language file in a different unit order — huge spurious VCS
    // diffs. Sort by trans-unit id so the output is byte-stable.
    let mut gen_units: Vec<al_analysis::xliff::TranslationUnit> =
        gen_units_map.into_values().collect();
    gen_units.sort_by(|left, right| left.id.cmp(&right.id));
    let lang_units = match parse_xlf(id, &xlf_path, &lang_content) {
        Ok(units) => units,
        Err(response) => return *response,
    };

    let (mut updated_units, mut refresh_result) =
        al_analysis::xliff::refresh_xliff(&gen_units, &lang_units);
    // Obsolete units are appended by `refresh_xliff` in HashMap order; keep them
    // last (they are no longer generated) but order them deterministically too.
    let obsolete: std::collections::HashSet<&str> =
        refresh_result.removed.iter().map(String::as_str).collect();
    updated_units.sort_by(|left, right| {
        (obsolete.contains(left.id.as_str()), &left.id)
            .cmp(&(obsolete.contains(right.id.as_str()), &right.id))
    });
    refresh_result.removed.sort();

    // The `original` attribute names the app; deriving it from the language
    // file's stem overwrote it with the locale (`de-DE`) on every refresh.
    let app_name = refreshed_app_name(&lang_content, &gen_content, &generated_path);
    // Derive the target language from the language-specific filename
    // (e.g. `de-DE.xlf` -> `de-DE`). The generated `.g.xlf` is always en-US,
    // so the language file's target-language must reflect its own locale.
    let target_lang = xlf_target_language(&xlf_path, &lang_content);
    let new_xlf =
        al_analysis::xliff::generate_xliff(&app_name, "en-US", &target_lang, &updated_units);
    // Atomic replace: the user's hand-maintained translation file must survive a
    // crash or a full disk mid-write.
    if let Err(e) = blocking(|| write_atomically(&xlf_path, &new_xlf)) {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INTERNAL_ERROR,
            &format!("Cannot write {}: {e}", xlf_path.display()),
        );
    }

    serialized_response(id, &refresh_result, "XLIFF refresh result")
}
pub(in crate::server::daemon) fn dispatch_xlf_untranslated(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let xlf_path = match params.get("xlf").and_then(|v| v.as_str()) {
        Some(p) => p,
        None => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                "Missing 'xlf' param",
            );
        }
    };
    if !std::path::Path::new(xlf_path).is_absolute() {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            "'xlf' must be an absolute path",
        );
    }
    let xlf_path = match containment::resolve_param_within_project(
        workspace,
        "xlf",
        std::path::Path::new(xlf_path),
    ) {
        Ok(path) => path,
        Err(rejection) => return rejection.into_response(id),
    };
    let xlf_content = match blocking(|| read_xlf_capped(&xlf_path)) {
        Ok(c) => c,
        Err(message) => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                &message,
            );
        }
    };
    let units_map = match parse_xlf(id, &xlf_path, &xlf_content) {
        Ok(units) => units,
        Err(response) => return *response,
    };
    let all_units: Vec<al_analysis::xliff::TranslationUnit> = units_map.into_values().collect();
    let untranslated = al_analysis::xliff::find_untranslated(&all_units);
    let items: Vec<serde_json::Value> = untranslated
        .iter()
        .map(|u| {
            serde_json::json!({
                "id": u.id,
                "source": u.source,
                "objectType": u.object_type,
                "objectId": u.object_id,
                "objectName": u.object_name,
            })
        })
        .collect();
    let count = items.len();
    Response {
        id,
        result: Some(serde_json::json!({ "untranslated": items, "count": count })),
        error: None,
        ..Default::default()
    }
}
pub(in crate::server::daemon) async fn dispatch_xlf_suggest(
    workspace: &Workspace,
    id: u64,
    params: &serde_json::Value,
) -> Response {
    let xlf_path = match params.get("xlf").and_then(|v| v.as_str()) {
        Some(p) => p,
        None => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                "Missing 'xlf' param",
            );
        }
    };
    if !std::path::Path::new(xlf_path).is_absolute() {
        return rpc_error(
            id,
            al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
            "'xlf' must be an absolute path",
        );
    }

    let xlf_path = match containment::resolve_param_within_project(
        workspace,
        "xlf",
        std::path::Path::new(xlf_path),
    ) {
        Ok(path) => path,
        Err(rejection) => return rejection.into_response(id),
    };
    let xlf_content = match blocking(|| read_xlf_capped(&xlf_path)) {
        Ok(c) => c,
        Err(message) => {
            return rpc_error(
                id,
                al_protocol::jsonrpc::error_codes::INVALID_PARAMS,
                &message,
            );
        }
    };

    let units_map = match parse_xlf(id, &xlf_path, &xlf_content) {
        Ok(units) => units,
        Err(response) => return *response,
    };
    let all_units: Vec<al_analysis::xliff::TranslationUnit> = units_map.into_values().collect();
    let untranslated = al_analysis::xliff::find_untranslated(&all_units);
    // Mine this file's translated units as a translation memory so
    // suggestions prefer existing project translations (tm-exact/tm-fuzzy) over
    // bare symbol-name matching. `from_units` filters to trustworthy pairs.
    let memory: Vec<&al_analysis::xliff::TranslationUnit> = all_units.iter().collect();
    let suggestions = al_analysis::xliff::suggest_translations(workspace, &untranslated, &memory);

    #[derive(serde::Serialize)]
    struct SuggestionResponse<'a> {
        suggestions: &'a [al_analysis::xliff::TranslationSuggestion],
        count: usize,
    }

    serialized_response(
        id,
        &SuggestionResponse {
            suggestions: &suggestions,
            count: suggestions.len(),
        },
        "XLIFF suggestions",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_protocol::jsonrpc::error_codes;
    use al_workspace::Workspace;

    fn empty_ws() -> Workspace {
        Workspace::new()
    }

    #[test]
    fn xlf_target_language_extracts_locale_from_filename() {
        // A language-specific file carries its locale in the filename; the
        // refreshed XLIFF's target-language must reflect it, not a hardcode.
        assert_eq!(
            xlf_target_language(std::path::Path::new("/p/Translations/de-DE.xlf"), ""),
            "de-DE"
        );
        assert_eq!(
            xlf_target_language(std::path::Path::new("fr-FR.xlf"), ""),
            "fr-FR"
        );
    }

    /// `<App>.<culture>.xlf` is how AL tooling names language files, and the
    /// file says its culture itself.
    #[test]
    fn xlf_target_language_reads_the_file_then_the_last_name_part() {
        assert_eq!(
            xlf_target_language(std::path::Path::new("Bench.fr-FR.xlf"), ""),
            "fr-FR"
        );
        let declared = "<?xml version=\"1.0\"?>\n<xliff>\n  <file datatype=\"xml\" source-language=\"en-US\" target-language=\"da-DK\" original=\"Bench\">";
        assert_eq!(
            xlf_target_language(std::path::Path::new("Bench.Danish.xlf"), declared),
            "da-DK"
        );
    }

    #[test]
    fn xlf_target_language_falls_back_for_generated_or_unusable_names() {
        // The generated base file (*.g.xlf) and anything we can't parse fall
        // back to en-US rather than emitting a bogus target-language.
        assert_eq!(
            xlf_target_language(std::path::Path::new("MyApp.g.xlf"), ""),
            "en-US"
        );
        assert_eq!(
            xlf_target_language(std::path::Path::new("notxlf.txt"), ""),
            "en-US"
        );
    }

    #[test]
    fn xlf_untranslated_missing_param_is_invalid_params() {
        let resp = dispatch_xlf_untranslated(&empty_ws(), 1, &serde_json::json!({}));
        assert_eq!(resp.error.expect("err").code, error_codes::INVALID_PARAMS);
    }

    #[test]
    fn xlf_untranslated_rejects_relative_path() {
        let resp = dispatch_xlf_untranslated(
            &empty_ws(),
            2,
            &serde_json::json!({ "xlf": "rel/de-DE.xlf" }),
        );
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("absolute"));
    }

    #[tokio::test]
    async fn xlf_suggest_rejects_relative_path() {
        let ws = empty_ws();
        let resp = dispatch_xlf_suggest(&ws, 1, &serde_json::json!({ "xlf": "rel.xlf" })).await;
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("absolute"));
    }

    fn xliff_doc(app: &str, target_lang: &str, units: &[(&str, &str, Option<&str>)]) -> String {
        let mut body = String::new();
        for (id, source, target) in units {
            body.push_str(&format!(
                "        <trans-unit id=\"{id}\" size-unit=\"char\" translate=\"yes\" xml:space=\"preserve\">\n          <source xml:space=\"preserve\">{source}</source>\n"
            ));
            match target {
                Some(text) => body.push_str(&format!(
                    "          <target state=\"translated\" xml:space=\"preserve\">{text}</target>\n"
                )),
                None => body.push_str("          <target state=\"new\" xml:space=\"preserve\"/>\n"),
            }
            body.push_str("        </trans-unit>\n");
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<xliff version=\"1.2\" xmlns=\"urn:oasis:names:tc:xliff:document:1.2\">\n  <file datatype=\"xml\" source-language=\"en-US\" target-language=\"{target_lang}\" original=\"{app}\">\n    <body>\n      <group id=\"{app}\">\n{body}      </group>\n    </body>\n  </file>\n</xliff>\n"
        )
    }

    #[test]
    fn generated_base_pick_is_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["Zeta.g.xlf", "Alpha.g.xlf", "Middle.g.xlf", "de-DE.xlf"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let first = pick_generated_xlf(dir.path(), None).expect("a generated base exists");
        assert_eq!(first.file_name().unwrap(), "Alpha.g.xlf");
        // Repeated calls must agree regardless of read_dir order.
        for _ in 0..5 {
            assert_eq!(pick_generated_xlf(dir.path(), None).unwrap(), first);
        }
    }

    #[test]
    fn generated_base_pick_prefers_the_file_named_for_the_app() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["Alpha.g.xlf", "My App.g.xlf"] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let picked = pick_generated_xlf(dir.path(), Some("My App.g.xlf")).unwrap();
        assert_eq!(picked.file_name().unwrap(), "My App.g.xlf");
        // Without the preferred file the sorted first one is used.
        let fallback = pick_generated_xlf(dir.path(), Some("Other.g.xlf")).unwrap();
        assert_eq!(fallback.file_name().unwrap(), "Alpha.g.xlf");
    }

    #[test]
    fn app_name_comes_from_the_original_attribute_not_the_locale() {
        let lang = xliff_doc("My Test App", "de-DE", &[]);
        let generated = xliff_doc("My Test App", "en-US", &[]);
        assert_eq!(
            refreshed_app_name(&lang, &generated, std::path::Path::new("/p/MyApp.g.xlf")),
            "My Test App"
        );
        // No `original` anywhere: fall back to the generated file's stem, never
        // the language file's locale.
        assert_eq!(
            refreshed_app_name("", "", std::path::Path::new("/p/MyApp.g.xlf")),
            "MyApp"
        );
    }

    #[test]
    fn original_attribute_is_unescaped() {
        let doc = xliff_doc("Fabrikam &amp; Co", "de-DE", &[]);
        assert_eq!(
            xliff_original_attribute(&doc).as_deref(),
            Some("Fabrikam & Co")
        );
    }

    #[test]
    fn atomic_write_replaces_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("de-DE.xlf");
        std::fs::write(&target, "old").unwrap();
        write_atomically(&target, "new contents").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new contents");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "atomic write left temp files behind");
    }

    #[tokio::test]
    async fn refresh_output_is_stable_and_preserves_the_app_name() {
        let ws = empty_ws();
        let dir = tempfile::tempdir().unwrap();
        crate::server::daemon::set_test_project_root(&ws, dir.path());
        let generated = dir.path().join("My Test App.g.xlf");
        let language = dir.path().join("de-DE.xlf");
        // Enough units that a randomised HashMap order would almost certainly
        // differ between two runs.
        let units: Vec<(&str, &str, Option<&str>)> = vec![
            ("Table 1 - Field 1 - Property Caption", "Alpha", None),
            ("Table 1 - Field 2 - Property Caption", "Bravo", None),
            ("Table 1 - Field 3 - Property Caption", "Charlie", None),
            ("Table 2 - Field 1 - Property Caption", "Delta", None),
            ("Table 2 - Field 2 - Property Caption", "Echo", None),
            ("Table 3 - Field 1 - Property Caption", "Foxtrot", None),
        ];
        std::fs::write(&generated, xliff_doc("My Test App", "en-US", &units)).unwrap();
        let mut lang_units = units.clone();
        // An obsolete unit that no longer exists in the generated base.
        lang_units.push(("Table 9 - Field 9 - Property Caption", "Gone", Some("Weg")));
        std::fs::write(&language, xliff_doc("My Test App", "de-DE", &lang_units)).unwrap();

        let params = serde_json::json!({ "xlf": language.to_str().unwrap() });
        let response = dispatch_xlf_refresh(&ws, 1, &params).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let first = std::fs::read_to_string(&language).unwrap();

        assert!(
            first.contains("original=\"My Test App\""),
            "the app name must survive refresh, not be replaced by the locale: {first}"
        );
        assert!(
            !first.contains("original=\"de-DE\""),
            "the locale must not be written as the app name: {first}"
        );
        assert!(
            first.contains("target-language=\"de-DE\""),
            "target language still comes from the file name: {first}"
        );

        // Re-running the refresh must reproduce the file byte for byte.
        let response = dispatch_xlf_refresh(&ws, 2, &params).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let second = std::fs::read_to_string(&language).unwrap();
        assert_eq!(
            first, second,
            "refresh output must be deterministic across runs"
        );

        // Units are emitted in id order with obsolete entries last.
        let ids: Vec<&str> = first
            .lines()
            .filter_map(|line| line.trim().strip_prefix("<trans-unit id=\""))
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let mut expected: Vec<&str> = units.iter().map(|(id, _, _)| *id).collect();
        expected.sort();
        expected.push("Table 9 - Field 9 - Property Caption");
        assert_eq!(ids, expected);
    }

    /// A character device reports a length of 0, which passed the old size
    /// check and then grew `read_to_string` without bound.
    #[cfg(unix)]
    #[test]
    fn read_xlf_capped_refuses_anything_but_a_regular_file() {
        let error = read_xlf_capped(std::path::Path::new("/dev/zero")).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn read_xlf_capped_reads_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("de-DE.xlf");
        std::fs::write(&path, "<xliff/>").unwrap();
        assert_eq!(read_xlf_capped(&path).unwrap(), "<xliff/>");
    }

    const COMPACT_LANGUAGE_FILE: &str = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?><xliff version="1.2" xmlns="urn:oasis:names:tc:xliff:document:1.2">"#,
        r#"<file datatype="xml" source-language="en-US" target-language="de-DE" original="App"><body><group id="body">"#,
        r#"<trans-unit id="Table 1 - Property Caption"><source>Open</source><target state="final">Öffnen</target></trans-unit>"#,
        r#"</group></body></file></xliff>"#,
    );

    #[tokio::test]
    async fn refresh_keeps_targets_of_a_compact_language_file() {
        let ws = empty_ws();
        let dir = tempfile::tempdir().unwrap();
        crate::server::daemon::set_test_project_root(&ws, dir.path());
        let generated = dir.path().join("App.g.xlf");
        std::fs::write(
            &generated,
            xliff_doc(
                "App",
                "en-US",
                &[("Table 1 - Property Caption", "Open", None)],
            ),
        )
        .unwrap();
        let language = dir.path().join("de-DE.xlf");
        std::fs::write(&language, COMPACT_LANGUAGE_FILE).unwrap();

        let params = serde_json::json!({
            "xlf": language.to_str().unwrap(),
            "generated": generated.to_str().unwrap(),
        });
        let response = dispatch_xlf_refresh(&ws, 1, &params).await;
        assert!(response.error.is_none(), "{:?}", response.error);
        let refreshed = std::fs::read_to_string(&language).unwrap();
        assert!(
            refreshed.contains(r#"<target state="final" xml:space="preserve">Öffnen</target>"#),
            "{refreshed}"
        );
    }

    /// Refresh `language` in a project with `generated`. Returns the response
    /// and the language file afterwards.
    async fn refresh_files(
        generated: &[u8],
        name: &str,
        language: &[u8],
    ) -> (al_protocol::jsonrpc::Response, Vec<u8>) {
        let ws = empty_ws();
        let dir = tempfile::tempdir().unwrap();
        crate::server::daemon::set_test_project_root(&ws, dir.path());
        std::fs::write(dir.path().join("App.g.xlf"), generated).unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, language).unwrap();
        let params = serde_json::json!({ "xlf": path.to_str().unwrap() });
        let response = dispatch_xlf_refresh(&ws, 1, &params).await;
        (response, std::fs::read(&path).unwrap())
    }

    #[tokio::test]
    async fn refresh_writes_nothing_when_an_input_is_refused() {
        let good = xliff_doc("App", "de-DE", &[("T1", "Open", Some("Auf"))]);
        let generated = xliff_doc("App", "en-US", &[("T1", "Open", None)]);
        let twice = [("T1", "Open", Some("Auf")), ("T1", "Open", None)];
        let utf16: Vec<u8> = std::iter::once(0xFEFF)
            .chain(good.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        for (generated, language, file, reason) in [
            (
                generated.clone(),
                xliff_doc("App", "de-DE", &twice).into_bytes(),
                "de-DE.xlf",
                "duplicate-unit-id",
            ),
            (
                generated.clone(),
                b"<unrelated/>".to_vec(),
                "de-DE.xlf",
                "not-xliff",
            ),
            (
                generated.clone(),
                good.replace("</target>", "").into_bytes(),
                "de-DE.xlf",
                "malformed-xml",
            ),
            (generated, utf16, "de-DE.xlf", "UTF-16"),
            (
                "<unrelated/>".to_string(),
                good.clone().into_bytes(),
                "App.g.xlf",
                "not-xliff",
            ),
            (
                xliff_doc("App", "en-US", &[("T1", "Open", None)])
                    .replace("<source xml:space=\"preserve\">Open</source>", ""),
                good.into_bytes(),
                "App.g.xlf",
                "missing-source",
            ),
        ] {
            let (response, after) =
                refresh_files(generated.as_bytes(), "de-DE.xlf", &language).await;
            let error = response.error.expect(reason);
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{error:?}");
            assert!(error.message.contains(reason), "{error:?}");
            assert!(error.message.contains(file), "{error:?}");
            assert_eq!(after, language, "{reason}");
        }
    }

    #[tokio::test]
    async fn refresh_refuses_the_generated_file_itself() {
        let ws = empty_ws();
        let dir = tempfile::tempdir().unwrap();
        crate::server::daemon::set_test_project_root(&ws, dir.path());
        let path = dir.path().join("App.g.xlf");
        std::fs::write(&path, xliff_doc("App", "en-US", &[])).unwrap();
        let params = serde_json::json!({ "xlf": path.to_str().unwrap() });
        let error = dispatch_xlf_refresh(&ws, 1, &params).await.error.unwrap();
        assert!(error.message.contains("is the generated file"), "{error:?}");
    }

    /// `open` on a FIFO with no writer blocks. The read must refuse the path
    /// without opening it.
    #[cfg(unix)]
    #[test]
    fn read_xlf_capped_refuses_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("de-DE.xlf");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "mkfifo failed");
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = sender.send(read_xlf_capped(&path));
        });
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("read_xlf_capped blocked on a FIFO");
        let error = result.unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[tokio::test]
    async fn xlf_refresh_missing_param_is_invalid_params() {
        let ws = empty_ws();
        let resp = dispatch_xlf_refresh(&ws, 1, &serde_json::json!({})).await;
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("xlf"));
    }

    /// The refresh replaces the file `xlf` names with generated XLIFF, so a
    /// project file of any other kind is refused and keeps its bytes, and so
    /// is a `.xlf` link to one.
    #[tokio::test]
    async fn xlf_refresh_refuses_a_file_that_is_not_xliff() {
        let ws = empty_ws();
        let dir = tempfile::tempdir().unwrap();
        crate::server::daemon::set_test_project_root(&ws, dir.path());
        let generated = dir.path().join("App.g.xlf");
        std::fs::write(
            &generated,
            xliff_doc("App", "en-US", &[("T1", "Hello", None)]),
        )
        .unwrap();
        let readme = dir.path().join("README.md");
        std::fs::write(&readme, "# App").unwrap();
        let mut names = vec![readme.clone()];
        #[cfg(unix)]
        {
            let link = dir.path().join("de-DE.xlf");
            std::os::unix::fs::symlink(&readme, &link).unwrap();
            names.push(link);
        }

        for xlf in names {
            let params = serde_json::json!({
                "xlf": xlf.to_str().unwrap(),
                "generated": generated.to_str().unwrap(),
            });
            let error = dispatch_xlf_refresh(&ws, 1, &params)
                .await
                .error
                .unwrap_or_else(|| panic!("{} was refreshed", xlf.display()));
            assert_eq!(error.code, error_codes::INVALID_PARAMS, "{error:?}");
            assert!(error.message.contains(".xlf file"), "{error:?}");
        }
        assert_eq!(std::fs::read_to_string(&readme).unwrap(), "# App");
    }

    #[tokio::test]
    async fn xlf_refresh_rejects_relative_path() {
        let ws = empty_ws();
        let resp =
            dispatch_xlf_refresh(&ws, 2, &serde_json::json!({ "xlf": "Translations/de.xlf" }))
                .await;
        let err = resp.error.expect("err");
        assert_eq!(err.code, error_codes::INVALID_PARAMS);
        assert!(err.message.contains("absolute"));
    }
}
