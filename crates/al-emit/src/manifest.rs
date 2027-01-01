//! `NavxManifest.xml` generator: derives the package manifest from `app.json`.
//!
//! Structure + attribute casing match alc 17.x output (verified by inspecting a
//! compiled `.app`). Note alc's own casing quirk, reproduced here: `ShowMyCode`
//! uses `True`/`False` (PascalCase) while `ResourceExposurePolicy` flags use
//! `true`/`false` (lowercase).

pub use al_types::app_json::{Dependency, InternalsVisibleTo, ResourceExposurePolicy};

use al_types::app_json::{AppJson, Problem, ProblemKind};

const NAVX_NS: &str = "http://schemas.microsoft.com/navx/2015/manifest";

/// App features alc recognises, in the order it writes them: ascending
/// `CompilerFeatures` enum value, because `CompilerFeaturesExtensions.GetFlags`
/// walks `Enum.GetValues`. Names and values are from `GetCompilerFeature` and
/// `CompilerFeatures` in Microsoft.Dynamics.Nav.CodeAnalysis.dll 18.0.43.1464.
/// `app.json` names match case-insensitively, unknown names and repeats are
/// dropped, and the manifest writes the upper-case name.
const COMPILER_FEATURES: &[&str] = &[
    "LCGTRANSLATIONFILE",            // 0x2
    "TRANSLATIONFILE",               // 0x4
    "PERSONALIZATION",               // 0x10
    "GENERATECAPTIONS",              // 0x20
    "ALLTRANSLATIONITEMS",           // 0x40
    "EXCLUDEGENERATEDTRANSLATIONS",  // 0x80
    "CONFIGURATION",                 // 0x100
    "NOIMPLICITWITH",                // 0x200
    "GENERATELOCKEDTRANSLATIONS",    // 0x400
    "NOPROMOTEDACTIONPROPERTIES",    // 0x800
    "EMITASYNCCODE",                 // 0x1000
    "ENABLEINCLIENTDESIGNERPREVIEW", // 0x2000
    "EMITINLINESCOPE",               // 0x4000
    "SKIPNONEXECUTABLEOBJECTS",      // 0x8000
    "FULLNAMESPACESCOPE",            // 0x10000
    "TRANSLATIONSWITHNAMESPACES",    // 0x20000
];

/// Inputs for `NavxManifest.xml`.
#[derive(Debug, Clone)]
pub struct AppManifest {
    pub app: AppJson,
    /// `<Features>` entries: upper-case names from `COMPILER_FEATURES`, in alc's order.
    pub features: Vec<String>,
    /// `<Build CompilerVersion="…">`, the producing compiler's version.
    pub compiler_version: String,
    /// `<Build Timestamp="…">`, the ISO-8601 build time of the caller, which
    /// keeps the package bytes reproducible.
    pub build_timestamp: String,
}

impl AppManifest {
    /// Build from a parsed `app.json` value. Fields with a wrong value get
    /// alc's default, so a caller that writes a package looks at the problems
    /// of [`AppJson::read`] first and uses [`Self::new`].
    pub fn from_app_json(
        app: &serde_json::Value,
        compiler_version: &str,
        build_timestamp: &str,
    ) -> Self {
        Self::new(AppJson::read(app).0, compiler_version, build_timestamp)
    }

    pub fn new(app: AppJson, compiler_version: &str, build_timestamp: &str) -> Self {
        let features = COMPILER_FEATURES
            .iter()
            .filter(|known| {
                app.features
                    .iter()
                    .any(|name| name.trim().to_uppercase() == **known)
            })
            .map(|known| known.to_string())
            .collect();
        AppManifest {
            app,
            features,
            compiler_version: compiler_version.to_string(),
            build_timestamp: build_timestamp.to_string(),
        }
    }

    /// Render the `NavxManifest.xml` document. alc emits this part 2-space
    /// indented with no XML prolog and no trailing newline.
    pub fn to_navx_xml(&self) -> String {
        let e = xml_escape_attr;
        let app = &self.app;
        let mut x = String::new();
        x.push_str(&format!("<Package xmlns=\"{NAVX_NS}\">\n"));
        // alc leaves these attributes out when app.json does not set them. It
        // writes the others, such as Brief, with an empty value.
        let opt_attr = |name: &str, val: &str| {
            if val.is_empty() {
                String::new()
            } else {
                format!(" {name}=\"{}\"", e(val))
            }
        };
        x.push_str(&format!(
            "  <App Id=\"{}\" Name=\"{}\" Publisher=\"{}\" Brief=\"{}\" Description=\"{}\" \
             Version=\"{}\" CompatibilityId=\"0.0.0.0\" PrivacyStatement=\"{}\" EULA=\"{}\" \
             Help=\"{}\" HelpBaseUrl=\"{}\"{} Url=\"{}\" Logo=\"{}\"{}{}{} \
             Runtime=\"{}\" Target=\"{}\" ShowMyCode=\"{}\"{}{}{} />\n",
            e(&app.id),
            e(&app.name),
            e(&app.publisher),
            e(&app.brief),
            e(&app.description),
            e(&app.version),
            e(&app.privacy_statement),
            e(&app.eula),
            e(&app.help),
            e(&app.help_base_url),
            opt_attr("ContextSensitiveHelpUrl", &app.context_sensitive_help_url),
            e(&app.url),
            e(&app.logo),
            opt_attr("Platform", &app.platform),
            opt_attr("Application", &app.application),
            opt_attr("Test", &app.test),
            e(&app.runtime),
            app.target.name(),
            if app.show_my_code { "True" } else { "False" },
            if app.propagate_dependencies {
                " PropagateDependencies=\"True\""
            } else {
                ""
            },
            opt_attr("ApplicationInsightsKey", &app.application_insights_key),
            opt_attr(
                "ApplicationInsightsConnectionString",
                &app.application_insights_connection_string
            ),
        ));

        // alc writes an app without ranges as the range of every ID.
        let every_id = [(1, i64::from(i32::MAX))];
        let id_ranges = match app.id_ranges.as_slice() {
            [] => &every_id,
            declared => declared,
        };
        x.push_str("  <IdRanges>\n");
        for (from, to) in id_ranges {
            x.push_str(&format!(
                "    <IdRange MinObjectId=\"{from}\" MaxObjectId=\"{to}\" />\n"
            ));
        }
        x.push_str("  </IdRanges>\n");

        if app.dependencies.is_empty() {
            x.push_str("  <Dependencies />\n");
        } else {
            x.push_str("  <Dependencies>\n");
            for d in &app.dependencies {
                x.push_str(&format!(
                    "    <Dependency Id=\"{}\" Name=\"{}\" Publisher=\"{}\" MinVersion=\"{}\" CompatibilityId=\"0.0.0.0\" />\n",
                    e(&d.id),
                    e(&d.name),
                    e(&d.publisher),
                    e(&d.version),
                ));
            }
            x.push_str("  </Dependencies>\n");
        }

        if app.internals_visible_to.is_empty() {
            x.push_str("  <InternalsVisibleTo />\n");
        } else {
            x.push_str("  <InternalsVisibleTo>\n");
            for m in &app.internals_visible_to {
                x.push_str(&format!(
                    "    <Module Id=\"{}\" Name=\"{}\" Publisher=\"{}\" />\n",
                    e(&m.id),
                    e(&m.name),
                    e(&m.publisher),
                ));
            }
            x.push_str("  </InternalsVisibleTo>\n");
        }
        named_list(
            &mut x,
            "ScreenShots",
            "ScreenShot",
            "Path",
            &app.screenshots,
        );
        named_list(
            &mut x,
            "SupportedLocales",
            "SupportedLocale",
            "Local",
            &app.supported_locales,
        );
        if self.features.is_empty() {
            x.push_str("  <Features />\n");
        } else {
            x.push_str("  <Features>\n");
            for feature in &self.features {
                x.push_str(&format!("    <Feature>{}</Feature>\n", e(feature)));
            }
            x.push_str("  </Features>\n");
        }
        named_list(
            &mut x,
            "PreprocessorSymbols",
            "PreprocessorSymbol",
            "Name",
            &app.preprocessor_symbols,
        );
        named_list(
            &mut x,
            "SuppressWarnings",
            "SuppressWarning",
            "Name",
            &app.suppress_warnings,
        );

        let rep = &app.resource_exposure_policy;
        if rep.declared {
            x.push_str(&format!(
                "  <ResourceExposurePolicy AllowDebugging=\"{}\" AllowDownloadingSource=\"{}\" \
                 IncludeSourceInSymbolFile=\"{}\"{} />\n",
                rep.allow_debugging,
                rep.allow_downloading_source,
                rep.include_source_in_symbol_file,
                if app.runtime_is_at_least(10, 0) {
                    format!(" ApplyToDevExtension=\"{}\"", rep.apply_to_dev_extension)
                } else {
                    String::new()
                },
            ));
        } else {
            x.push_str("  <ResourceExposurePolicy />\n");
        }

        named_list(
            &mut x,
            "KeyVaultUrls",
            "KeyVaultUrl",
            "Name",
            &app.key_vault_urls,
        );
        x.push_str(&format!(
            "  <Source{}{} />\n",
            opt_attr("RepositoryUrl", &app.source_repository_url),
            opt_attr("Commit", &app.source_commit),
        ));
        x.push_str(&format!(
            "  <Build{}{} Timestamp=\"{}\" CompilerVersion=\"{}\" />\n",
            opt_attr("By", &app.build_by),
            opt_attr("Url", &app.build_url),
            e(&self.build_timestamp),
            e(&self.compiler_version),
        ));
        named_list(
            &mut x,
            "AlternateIds",
            "AlternateId",
            "Name",
            &app.alternate_ids,
        );
        x.push_str("</Package>");
        x
    }
}

/// The features of `app` that change alc's translation files and not the ones
/// this crate writes, each with a warning.
pub(crate) fn unsupported_features(app: &AppJson) -> Vec<Problem> {
    // The compiled backend has no source object set to check.
    translation_warnings(app, &[])
}

pub(crate) fn translation_warnings(app: &AppJson, objects: &[crate::EmitObject]) -> Vec<Problem> {
    let named = |known: &str| {
        app.features
            .iter()
            .find(|name| name.trim().eq_ignore_ascii_case(known))
    };
    // Keep ALN0109 for object kinds outside the measured GenerateCaptions fixture.
    use al_symbols::model::ObjectKind;
    let verified = !objects.is_empty()
        && objects.iter().all(|object| {
            matches!(
                object.entry.kind,
                ObjectKind::Table
                    | ObjectKind::Page
                    | ObjectKind::Report
                    | ObjectKind::Query
                    | ObjectKind::XmlPort
                    | ObjectKind::Enum
                    | ObjectKind::Codeunit
            )
        });
    let with_file = match named("TranslationFile") {
        Some(_) if verified => ["AllTranslationItems"].as_slice(),
        Some(_) => ["GenerateCaptions", "AllTranslationItems"].as_slice(),
        None => &[],
    };
    ["LcgTranslationFile", "TranslationsWithNamespaces"]
        .iter()
        .chain(with_file)
        .filter_map(|known| named(known))
        .map(|name| Problem {
            path: "features".to_string(),
            kind: ProblemKind::Warning,
            code: "ALN0109",
            message: if name.trim().eq_ignore_ascii_case("GenerateCaptions") {
                format!("The native build has not verified '{name}' for every object kind in this project. The generated translation file may differ from alc.")
            } else {
                format!(
                    "The native build does not apply the feature '{name}'. The translation files in the package differ from the ones alc writes."
                )
            },
        })
        .collect()
}

/// `<list><item attribute="value" /></list>`, or `<list />` when empty, the
/// shape alc writes for its lists of single values.
fn named_list(out: &mut String, list: &str, item: &str, attribute: &str, values: &[String]) {
    if values.is_empty() {
        out.push_str(&format!("  <{list} />\n"));
        return;
    }
    out.push_str(&format!("  <{list}>\n"));
    for value in values {
        out.push_str(&format!(
            "    <{item} {attribute}=\"{}\" />\n",
            xml_escape_attr(value)
        ));
    }
    out.push_str(&format!("  </{list}>\n"));
}

/// `s` as .NET's `XmlWriter` writes it in a quoted attribute. It leaves an
/// apostrophe as it is.
pub(super) fn xml_escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape a string for use in XML element text content (no quote escaping).
pub(super) fn xml_escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::manifest::parse_manifest;

    fn sample() -> AppManifest {
        AppManifest::from_app_json(
            &serde_json::json!({
                "id": "aaaaaaaa-1111-2222-3333-444444444444",
                "name": "Min App",
                "publisher": "Spike",
                "version": "1.0.0.0",
                "platform": "26.0.0.0",
                "application": "26.5.0.0",
                "runtime": "14.0",
                "target": "Cloud",
                "idRanges": [{ "from": 50100, "to": 50149 }],
                "dependencies": []
            }),
            "17.0.34.45391",
            "2026-06-15T20:58:33.0000000Z",
        )
    }

    #[test]
    fn round_trips_through_our_manifest_parser() {
        // The XML we generate must parse with the same reader that reads alc's
        // manifests, recovering the identifying metadata.
        let xml = sample().to_navx_xml();
        let m = parse_manifest(xml.as_bytes()).expect("generated manifest must parse");
        assert_eq!(m.app_id, "aaaaaaaa-1111-2222-3333-444444444444");
        assert_eq!(m.name, "Min App");
        assert_eq!(m.publisher, "Spike");
        assert_eq!(m.version, "1.0.0.0");
    }

    /// Input and expected list are alc 18.0.43.1464's real behaviour for this
    /// `features` array: it wrote exactly these four `<Feature>` entries.
    #[test]
    fn features_follow_alcs_names_and_order() {
        let manifest = AppManifest::from_app_json(
            &serde_json::json!({
                "id": "aaaaaaaa-1111-2222-3333-444444444444",
                "name": "Min App",
                "publisher": "Spike",
                "version": "1.0.0.0",
                "features": ["NoImplicitWith", "TranslationFile", "GenerateCaptions",
                             "NoPromotedActionProperties", "bogus", "NoImplicitWith"],
            }),
            "1.0",
            "2026-01-01T00:00:00",
        );
        let xml = manifest.to_navx_xml();
        assert!(xml.contains(
            "  <Features>\n    <Feature>TRANSLATIONFILE</Feature>\n    \
             <Feature>GENERATECAPTIONS</Feature>\n    <Feature>NOIMPLICITWITH</Feature>\n    \
             <Feature>NOPROMOTEDACTIONPROPERTIES</Feature>\n  </Features>\n"
        ));
        assert!(sample().to_navx_xml().contains("  <Features />\n"));
    }

    /// alc needs the package of the test application for this field, so the
    /// cases that compare with alc do not have it.
    #[test]
    fn the_test_application_follows_the_application() {
        let mut manifest = sample();
        manifest.app.application = "14.0.0.0".to_string();
        manifest.app.test = "14.1.0.0".to_string();
        assert!(manifest
            .to_navx_xml()
            .contains(" Application=\"14.0.0.0\" Test=\"14.1.0.0\" Runtime="));
    }

    #[test]
    fn id_ranges_and_target_default() {
        let xml = sample().to_navx_xml();
        assert!(xml.contains("<IdRange MinObjectId=\"50100\" MaxObjectId=\"50149\" />"));
        assert!(xml.contains("Target=\"Cloud\""));
        assert!(xml.contains("ShowMyCode=\"False\""));
        assert!(xml.contains("<ResourceExposurePolicy />"));
        assert!(xml.contains("<Dependencies />"));
    }

    /// Build a manifest from `sample()`'s app.json plus a `resourceExposurePolicy`.
    fn with_policy(policy: serde_json::Value) -> AppManifest {
        AppManifest::from_app_json(
            &serde_json::json!({
                "id": "aaaaaaaa-1111-2222-3333-444444444444",
                "name": "Min App", "publisher": "Spike", "version": "1.0.0.0",
                "runtime": "15.0", "target": "Cloud",
                "idRanges": [{ "from": 50100, "to": 50149 }],
                "resourceExposurePolicy": policy,
            }),
            "17.0.34.45391",
            "2026-06-15T20:58:33.0000000Z",
        )
    }

    #[test]
    fn resource_exposure_policy_reads_every_documented_key() {
        // Pinned against alc 17.0.34.45391 output for the same app.json: all
        // four attributes, in this order, whenever the object is declared.
        // `includeSourceInSymbolFile` used to be read under the name
        // `includeSourceInPackageFile`, which no app.json writes, so the flag
        // the developer set was dropped from the package.
        let xml = with_policy(serde_json::json!({
            "applyToDevExtension": true,
            "allowDebugging": true,
            "allowDownloadingSource": false,
            "includeSourceInSymbolFile": true,
        }))
        .to_navx_xml();
        assert!(
            xml.contains(
                "<ResourceExposurePolicy AllowDebugging=\"true\" AllowDownloadingSource=\"false\" \
                 IncludeSourceInSymbolFile=\"true\" ApplyToDevExtension=\"true\" />"
            ),
            "{xml}"
        );
    }

    #[test]
    fn resource_exposure_policy_defaults_unset_keys_to_false() {
        let xml = with_policy(serde_json::json!({ "allowDebugging": true })).to_navx_xml();
        assert!(
            xml.contains(
                "<ResourceExposurePolicy AllowDebugging=\"true\" AllowDownloadingSource=\"false\" \
                 IncludeSourceInSymbolFile=\"false\" ApplyToDevExtension=\"false\" />"
            ),
            "{xml}"
        );
        let empty = with_policy(serde_json::json!({})).to_navx_xml();
        assert!(
            empty.contains("<ResourceExposurePolicy AllowDebugging=\"false\""),
            "a declared but empty policy still writes all four attributes:\n{empty}"
        );
    }

    #[test]
    fn every_schema_resource_exposure_policy_key_reaches_the_manifest() {
        // schemas/app.json is what the editor validates against, so a key it
        // offers that the emitter ignores is a setting silently dropped.
        let schema: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schemas/app.json"
        )))
        .expect("schemas/app.json parses");
        let keys = schema["properties"]["resourceExposurePolicy"]["properties"]
            .as_object()
            .expect("resourceExposurePolicy declares properties");
        assert!(!keys.is_empty());
        for key in keys.keys() {
            let xml = with_policy(serde_json::json!({ key.as_str(): true })).to_navx_xml();
            let attribute = format!("{}{}=\"true\"", key[..1].to_uppercase(), &key[1..]);
            assert!(
                xml.contains(&attribute),
                "schemas/app.json key {key} never reaches the manifest as {attribute}:\n{xml}"
            );
        }
    }

    #[test]
    fn escapes_special_characters_in_attributes() {
        let mut m = sample();
        m.app.publisher = "A & B <Co>".to_string();
        let xml = m.to_navx_xml();
        assert!(xml.contains("Publisher=\"A &amp; B &lt;Co&gt;\""));
        // Still parses.
        let parsed = parse_manifest(xml.as_bytes()).unwrap();
        assert_eq!(parsed.publisher, "A & B <Co>");
    }
}
